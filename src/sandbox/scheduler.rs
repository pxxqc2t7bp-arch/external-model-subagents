//! FIFO admission for supervised processes. A parked parent still owns a
//! process slot. It must reacquire an execution slot before receiving a reply.
use super::check_pending;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

fn setting(key: &str, fallback: usize, max: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(fallback)
        .clamp(1, max)
}

struct State {
    ceiling: usize,
    physical: usize,
    floor: usize,
    target: usize,
    live: usize,
    owners: HashSet<String>,
    parked: HashSet<String>,
    queue: VecDeque<u64>,
    waiting: HashMap<u64, String>,
    calls: HashMap<String, String>,
    next: u64,
    sample: Instant,
    cooldown: Instant,
}
impl State {
    fn new(ceiling: usize, physical: usize) -> Self {
        let now = Instant::now();
        Self {
            ceiling,
            physical,
            floor: setting("EXT_MODELS_MIN_JOBS", 3, ceiling),
            target: ceiling,
            live: 0,
            owners: HashSet::new(),
            parked: HashSet::new(),
            queue: VecDeque::new(),
            waiting: HashMap::new(),
            calls: HashMap::new(),
            next: 0,
            sample: now,
            cooldown: now,
        }
    }
    fn adjust(&mut self, now: Instant, pressure: bool) {
        if pressure {
            self.target = (self.target / 2).max(self.floor).min(self.target);
            self.cooldown = now + Duration::from_secs(10);
        } else if now >= self.cooldown {
            self.target = (self.target + 1).min(self.ceiling);
        }
        self.sample = now + Duration::from_secs(2);
    }
    fn ready(&self, resuming: bool) -> bool {
        self.live - self.parked.len() < self.target && (resuming || self.live < self.physical)
    }
    #[cfg(unix)]
    fn park(&mut self, key: &str) -> bool {
        self.owners.contains(key)
            && self.parked.len() + 1 < self.physical
            && self.parked.insert(key.to_owned())
    }
}

fn pressure() -> bool {
    if std::env::var("EXT_MODELS_ADAPTIVE").as_deref() == Ok("off") {
        return false;
    }
    if crate::alloc_cap::is_near_soft_limit() {
        return true;
    }
    #[cfg(unix)]
    {
        let mut load = 0.0;
        // SAFETY: one writable double for a single load sample.
        if unsafe { libc::getloadavg(&mut load, 1) } == 1
            && load > 1.5 * std::thread::available_parallelism().map_or(1, usize::from) as f64
        {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
        let kb = |key: &str| {
            s.lines().find_map(|l| {
                l.strip_prefix(key)?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        };
        if let (Some(total), Some(free)) = (kb("MemTotal:"), kb("MemAvailable:")) {
            return free < total / 10;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut level = 0i32;
        let mut len = std::mem::size_of_val(&level);
        // SAFETY: read-only sysctl, with exact output buffer length.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut level as *mut i32).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && level > 1 {
            return true;
        }
    }
    false
}
static POOL: LazyLock<(Mutex<State>, Condvar)> = LazyLock::new(|| {
    let jobs = setting("EXT_MODELS_MAX_JOBS", 16, 128);
    let physical = setting("EXT_MODELS_MAX_PROCESSES", jobs + 8, 160);
    (
        Mutex::new(State::new(jobs.min(physical), physical)),
        Condvar::new(),
    )
});

thread_local! {static CALL:std::cell::RefCell<Option<String>>=const{std::cell::RefCell::new(None)};}
pub(crate) struct Scope(Option<String>);
impl Drop for Scope {
    fn drop(&mut self) {
        CALL.replace(self.0.take());
    }
}
pub(crate) fn scope(id: &str) -> Scope {
    Scope(CALL.replace(Some(id.into())))
}

pub(crate) fn annotate(snapshot: &mut serde_json::Value) {
    let Some(nodes) = snapshot["nodes"].as_array_mut() else {
        return;
    };
    let s = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
    let mut queued = 0;
    let mut waiting = 0;
    for node in nodes {
        if node["id"] != node["call_id"] || node["status"] != "running" {
            continue;
        }
        let Some(id) = node["call_id"].as_str() else {
            continue;
        };
        if s.waiting.values().any(|c| c == id) {
            node["status"] = "queued".into();
            queued += 1;
        } else if s
            .parked
            .iter()
            .any(|key| s.calls.get(key).is_some_and(|c| c == id))
        {
            node["status"] = "waiting-children".into();
            waiting += 1;
        }
    }
    snapshot["scheduler"] = serde_json::json!({"target":s.target,"ceiling":s.ceiling,"queued":queued,"waiting":waiting});
}

pub struct JobPermit(Option<String>);
impl Drop for JobPermit {
    fn drop(&mut self) {
        let mut s = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = &self.0 {
            s.calls.remove(key);
            s.owners.remove(key);
            s.parked.remove(key);
        }
        s.live -= 1;
        POOL.1.notify_all();
    }
}
pub(crate) fn limited() {
    let mut s = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
    let target = (s.target / 2).max(1);
    s.adjust(Instant::now(), true);
    s.target = target;
}
#[cfg(unix)]
pub(crate) fn park(key: &str) -> bool {
    let parked = POOL.0.lock().unwrap_or_else(|e| e.into_inner()).park(key);
    POOL.1.notify_all();
    parked
}
#[cfg(unix)]
pub(crate) fn resume(key: &str, stopped: impl Fn() -> bool) -> bool {
    let mut s = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
    while s.parked.contains(key) && !stopped() {
        if s.ready(true) {
            s.parked.remove(key);
            return true;
        }
        s = POOL
            .1
            .wait_timeout(s, Duration::from_millis(80))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    false
}
pub(super) fn acquire(
    cancelled: &dyn Fn() -> bool,
    deadline: Option<Instant>,
    key: Option<&str>,
) -> Result<JobPermit, String> {
    let mut s = POOL.0.lock().unwrap_or_else(|e| e.into_inner());
    let ticket = s.next;
    s.next += 1;
    s.queue.push_back(ticket);
    let call = CALL.with_borrow(Clone::clone);
    if let Some(id) = &call {
        s.waiting.insert(ticket, id.clone());
    }
    loop {
        if let Err(e) = check_pending(cancelled(), deadline) {
            s.waiting.remove(&ticket);
            s.queue.retain(|&id| id != ticket);
            POOL.1.notify_all();
            return Err(e);
        }
        let now = Instant::now();
        if now >= s.sample {
            s.adjust(now, pressure());
        }
        if s.queue.front() == Some(&ticket) && s.ready(false) {
            s.queue.pop_front();
            s.waiting.remove(&ticket);
            s.live += 1;
            if let Some(k) = key {
                if let Some(id) = call {
                    s.calls.insert(k.into(), id);
                }
                s.owners.insert(k.into());
            }
            POOL.1.notify_all();
            return Ok(JobPermit(key.map(String::from)));
        }
        s = POOL
            .1
            .wait_timeout(s, Duration::from_millis(80))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pressure_has_cooldown_and_recovers_gradually() {
        let mut s = State::new(8, 12);
        s.floor = 1;
        let t = Instant::now();
        s.adjust(t, true);
        assert_eq!(s.target, 4);
        s.adjust(t, false);
        assert_eq!(s.target, 4);
        s.adjust(t + Duration::from_secs(11), false);
        assert_eq!(s.target, 5);
    }
    #[test]
    fn resource_floor_never_increases_a_throttled_target() {
        let mut s = State::new(8, 12);
        s.floor = 3;
        let now = Instant::now();
        s.adjust(now, true);
        s.adjust(now, true);
        assert_eq!(s.target, 3);
        s.target = 1;
        s.adjust(now, true);
        assert_eq!(s.target, 1);
    }
    #[cfg(unix)]
    #[test]
    fn last_process_cannot_park() {
        let mut s = State::new(1, 2);
        s.live = 1;
        s.owners.insert("a".into());
        assert!(s.park("a"));
        assert!(s.ready(false));
        s.live += 1;
        s.owners.insert("b".into());
        assert!(!s.park("b"));
        assert!(!s.ready(false));
    }
}
