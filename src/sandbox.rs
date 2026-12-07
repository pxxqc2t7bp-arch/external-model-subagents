//! Process-group supervisor (total + idle timeout, cancellation, stderr drain, concurrency cap)
//! and dirty-aware isolated Git worktree manager.

use crate::stream::{
    artifact_dir, open_artifact_writer, read_bounded_line, TailBuffer, MAX_LINE_BYTES,
};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::io::{BufReader, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{ChildStdin, ChildStdout};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
static CLI_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
pub fn install_cli_signal_handlers() -> std::io::Result<()> {
    extern "C" fn handler(signal: i32) {
        CLI_SIGNAL.store(signal, Ordering::Relaxed);
    }
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}
#[cfg(not(unix))]
pub fn install_cli_signal_handlers() -> std::io::Result<()> {
    Ok(())
}
#[cfg(unix)]
pub fn cli_signal_received() -> Option<i32> {
    let signo = CLI_SIGNAL.load(Ordering::Relaxed);
    (signo != 0).then_some(signo)
}
#[cfg(not(unix))]
pub fn cli_signal_received() -> Option<i32> {
    None
}
pub fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire) || cli_signal_received().is_some()
}

fn env_depth(name: &str) -> io::Result<u32> {
    match std::env::var(name) {
        Ok(value) => value.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid {name}: expected nonnegative integer"),
            )
        }),
        Err(std::env::VarError::NotPresent) => Ok(0),
        Err(err) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name}: {err}"),
        )),
    }
}
pub(crate) fn check_depth() -> Result<(), crate::error::RichError> {
    use crate::error::{ErrorKind::InvalidInput, RichError};
    let depth = env_depth("EXT_MODELS_NESTED_DEPTH")
        .map_err(|e| RichError::new(InvalidInput, e.to_string()))?;
    let max = env_depth("EXT_MODELS_MAX_DEPTH")
        .map_err(|e| RichError::new(InvalidInput, e.to_string()))?;
    if depth > max {
        return Err(RichError::new(InvalidInput,format!("nested dispatch blocked: EXT_MODELS_NESTED_DEPTH={depth} exceeds EXT_MODELS_MAX_DEPTH={max}")));
    }
    Ok(())
}
fn host_only(key: &std::ffi::OsStr) -> bool {
    let key = key.as_encoded_bytes();
    key.get(..12)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ANTIGRAVITY_"))
        || key.eq_ignore_ascii_case(b"AGY_REQUIRE_AUTHENTICATED_UI_BOOTSTRAP")
}
pub(crate) fn child_command(program: impl AsRef<std::ffi::OsStr>) -> io::Result<Command> {
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if host_only(&key) {
            cmd.env_remove(key);
        }
    }
    let depth = u64::from(env_depth("EXT_MODELS_NESTED_DEPTH")?) + 1;
    cmd.env("EXT_MODELS_NESTED_DEPTH", depth.to_string());
    Ok(cmd)
}
const SMALL_STACK: usize = 256 * 1024;
const STDERR_CAP: usize = 4 * 1024;

#[cfg(unix)]
mod sys {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    pub fn configure_group(cmd: &mut Command) {
        cmd.process_group(0);
    }

    pub fn terminate_process_group(pid: u32) {
        let Ok(pgid) = i32::try_from(pid) else {
            return;
        };
        if pgid <= 0 {
            return;
        }
        // SAFETY: `pgid` was created with `process_group(0)` so `-pgid` targets only our child group.
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGTERM);
        }
        for _ in 0..25 {
            if unsafe { libc::kill(-pgid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return;
            }
            thread::sleep(Duration::from_millis(80));
        }
        kill_group(pid);
    }

    pub fn kill_group(pid: u32) {
        // The child is the process group leader established by configure_group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }

    pub fn bytes_to_path_buf(bytes: &[u8]) -> PathBuf {
        PathBuf::from(OsStr::from_bytes(bytes))
    }
}

#[cfg(not(unix))]
mod sys {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    pub fn configure_group(_cmd: &mut Command) {}

    pub fn terminate_process_group(pid: u32) {
        if pid == 0 {
            return;
        }
        let Ok(mut command) = super::child_command("taskkill") else {
            return;
        };
        let _ = command
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn kill_group(pid: u32) {
        terminate_process_group(pid);
    }

    pub fn bytes_to_path_buf(bytes: &[u8]) -> PathBuf {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Global concurrency semaphore limiting simultaneous external CLI child processes.
pub struct JobPermit;

static JOB_STATE: OnceLock<(Mutex<usize>, Condvar, usize)> = OnceLock::new();

fn job_limiter() -> &'static (Mutex<usize>, Condvar, usize) {
    JOB_STATE.get_or_init(|| {
        let max_jobs = std::env::var("EXT_MODELS_MAX_JOBS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 12);
        (Mutex::new(0), Condvar::new(), max_jobs)
    })
}

fn check_pending(cancel: bool, deadline: Option<Instant>) -> Result<(), String> {
    if cancel {
        return Err("[status=cancelled] request cancelled before spawn".into());
    }
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err("[status=timeout] request timed out before spawn".into());
    }
    Ok(())
}

pub fn acquire_job_permit(
    cancel: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<JobPermit, String> {
    permit_until(&|| is_cancelled(cancel), deadline)
}

fn permit_until(
    cancelled: &dyn Fn() -> bool,
    deadline: Option<Instant>,
) -> Result<JobPermit, String> {
    let (lock, cvar, max_jobs) = job_limiter();
    let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        check_pending(cancelled(), deadline)?;
        if *active < *max_jobs {
            *active += 1;
            return Ok(JobPermit);
        }
        let poll = Duration::from_millis(80);
        let wait = deadline.map_or(poll, |end| {
            poll.min(end.saturating_duration_since(Instant::now()))
        });
        (active, _) = cvar
            .wait_timeout(active, wait)
            .unwrap_or_else(|e| e.into_inner());
    }
}

impl Drop for JobPermit {
    fn drop(&mut self) {
        let (lock, cvar, _) = job_limiter();
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        cvar.notify_one();
    }
}

/// The worker owns the write side of a live subprocess. Nonblocking writes let it
/// continue draining stdout even if both OS pipes fill at the same time.
pub struct StdinHandle {
    pipe: Option<ChildStdin>,
    pending: Vec<u8>,
    offset: usize,
    closing: bool,
    bytes_written: u64,
    receipts: VecDeque<WriteReceipt>,
}

struct WriteReceipt {
    end: u64,
    notify: Box<dyn FnOnce(bool)>,
}

impl StdinHandle {
    fn new(pipe: Option<ChildStdin>) -> Result<Self, String> {
        #[cfg(unix)]
        if let Some(stdin) = &pipe {
            let fd = stdin.as_raw_fd();
            // SAFETY: fd is borrowed from a live ChildStdin for both calls.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(format!(
                    "setting live stdin nonblocking: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        Ok(Self {
            pipe,
            pending: Vec::new(),
            offset: 0,
            closing: false,
            bytes_written: 0,
            receipts: VecDeque::new(),
        })
    }

    /// Enqueue one already-framed message and immediately write as much as the pipe accepts.
    pub fn send(&mut self, frame: &str) -> Result<(), String> {
        if self.closing || self.pipe.is_none() {
            return Err("live stdin is closed".into());
        }
        // A child that stops reading must not collect an unbounded stream of steers.
        if !self.pending.is_empty() && self.pending.len() - self.offset + frame.len() > 1024 * 1024
        {
            return Err("live stdin buffer is full".into());
        }
        if self.offset > 0 {
            self.pending.drain(..self.offset);
            self.offset = 0;
        }
        self.pending.extend_from_slice(frame.as_bytes());
        self.flush_pending()
    }

    /// Report whether the complete frame most recently submitted reached the OS pipe.
    pub(crate) fn when_written(&mut self, notify: impl FnOnce(bool) + 'static) {
        let remaining = self.pending.len() - self.offset;
        if remaining == 0 {
            notify(true);
        } else {
            self.receipts.push_back(WriteReceipt {
                end: self.bytes_written + remaining as u64,
                notify: Box::new(notify),
            });
        }
    }

    fn flush_pending(&mut self) -> Result<(), String> {
        if let Some(pipe) = &mut self.pipe {
            while self.offset < self.pending.len() {
                match pipe.write(&self.pending[self.offset..]) {
                    Ok(0) => return Err("live stdin write returned zero bytes".into()),
                    Ok(n) => {
                        self.offset += n;
                        self.bytes_written += n as u64;
                        while self
                            .receipts
                            .front()
                            .is_some_and(|r| r.end <= self.bytes_written)
                        {
                            let receipt = self.receipts.pop_front().unwrap();
                            (receipt.notify)(true);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("writing live stdin: {e}")),
                }
            }
            self.pending.clear();
            self.offset = 0;
            if self.closing {
                self.pipe.take();
            }
        }
        Ok(())
    }

    /// Deliver EOF after all previously accepted bytes.
    pub fn close(&mut self) {
        self.closing = true;
        if self.pending.is_empty() {
            self.pipe.take();
        }
    }
}

impl Drop for StdinHandle {
    fn drop(&mut self) {
        for receipt in self.receipts.drain(..) {
            (receipt.notify)(false);
        }
    }
}

#[derive(Debug)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub stdin_data: Option<String>,
    pub cwd: PathBuf,
    pub output_file: Option<PathBuf>,
    pub temp_files: Vec<PathBuf>,
}

impl Drop for CommandSpec {
    fn drop(&mut self) {
        for path in &self.temp_files {
            let _ = fs::remove_file(path);
        }
    }
}

type LiveTick<'a> = dyn FnMut(Option<(&str, bool)>, &mut StdinHandle) -> Result<(), String> + 'a;

fn read_live(
    stdout: ChildStdout,
    mut input: StdinHandle,
    line_cap: usize,
    tick: &mut LiveTick<'_>,
) -> Result<(), String> {
    let (write, read) = mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("ext-stdout".into())
        .stack_size(SMALL_STACK)
        .spawn(move || -> io::Result<()> {
            let mut stdout = BufReader::with_capacity(8192, stdout);
            let mut scratch = Vec::with_capacity(4096);
            while let Some(line) = read_bounded_line(&mut stdout, &mut scratch, line_cap)? {
                if write.send(line).is_err() {
                    break;
                }
            }
            Ok(())
        })
        .map_err(|e| format!("stdout thread error: {e}"))?;
    loop {
        input.flush_pending()?;
        match read.recv_timeout(Duration::from_millis(25)) {
            Ok((line, truncated)) => tick(Some((&line, truncated)), &mut input)?,
            Err(RecvTimeoutError::Timeout) => tick(None, &mut input)?,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    reader
        .join()
        .map_err(|_| "stdout reader panicked".to_owned())?
        .map_err(|e| format!("reading child stdout: {e}"))?;
    // A process can close stdout while it still consumes previously accepted
    // input. Finish those writes before dropping its stdin.
    while !input.pending.is_empty() {
        input.flush_pending()?;
        if !input.pending.is_empty() {
            thread::sleep(Duration::from_millis(25));
        }
    }
    Ok(())
}

struct ReapChild(std::process::Child);

impl Drop for ReapChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ChildGuard {
    pid: u32,
    finished: Arc<AtomicBool>,
    watchdog: Option<thread::JoinHandle<()>>,
    waiter: Option<thread::JoinHandle<Result<ExitStatus, std::io::Error>>>,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.finished.swap(true, Ordering::AcqRel) {
            sys::kill_group(self.pid);
        }
        if let Some(handle) = self.watchdog.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.waiter.take() {
            let _ = handle.join();
        }
    }
}

pub struct ExecOutcome {
    pub spawned_at: Instant,
    pub queue_ms: u64,
    pub exit_code: i32,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub cancelled: bool,
    pub stderr_tail: String,
    pub duration_ms: u64,
}

/// Spawn `spec` in its own Unix process group (`setpgid(0, 0)`), feed stdin, drain stderr on a
/// bounded thread, stream stdout line-by-line into `on_line`, and guarantee `-SIGTERM -> -SIGKILL`
/// cleanup on total timeout, idle timeout, or cancellation.
pub fn run_supervised<F>(
    spec: &CommandSpec,
    total_timeout: Duration,
    idle_timeout: Duration,
    cancel: Arc<AtomicBool>,
    on_line: F,
) -> Result<ExecOutcome, String>
where
    F: FnMut(&str, bool),
{
    run_supervised_bounded(
        spec,
        Instant::now() + total_timeout,
        idle_timeout,
        MAX_LINE_BYTES,
        cancel,
        on_line,
    )
}

/// Like [`run_supervised`], with a configurable per-line stdout byte cap.
pub fn run_supervised_bounded<F>(
    spec: &CommandSpec,
    deadline: Instant,
    idle_timeout: Duration,
    max_stdout_line_bytes: usize,
    cancel: Arc<AtomicBool>,
    mut on_line: F,
) -> Result<ExecOutcome, String>
where
    F: FnMut(&str, bool),
{
    run_supervised_live(
        spec,
        deadline,
        idle_timeout,
        max_stdout_line_bytes,
        false,
        Box::new(move || is_cancelled(&cancel)),
        &mut |line, _| {
            if let Some((line, trunc)) = line {
                on_line(line, trunc);
            }
            Ok(())
        },
    )
}
pub(crate) fn run_supervised_live(
    spec: &CommandSpec,
    deadline: Instant,
    idle_timeout: Duration,
    max_stdout_line_bytes: usize,
    live: bool,
    cancelled: Box<dyn Fn() -> bool + Send>,
    tick: &mut LiveTick<'_>,
) -> Result<ExecOutcome, String> {
    let call_entry = Instant::now();
    let _permit = permit_until(&cancelled, Some(deadline))?;
    let start = Instant::now();
    let queue_ms = start.duration_since(call_entry).as_millis() as u64;

    let mut cmd = child_command(&spec.program).map_err(|e| e.to_string())?;
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(if spec.stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::configure_group(&mut cmd);

    for k in &spec.env_remove {
        if !k.eq_ignore_ascii_case("EXT_MODELS_NESTED_DEPTH") {
            cmd.env_remove(k);
        }
    }
    for (k, v) in &spec.envs {
        if !host_only(k.as_ref()) && !k.eq_ignore_ascii_case("EXT_MODELS_NESTED_DEPTH") {
            cmd.env(k, v);
        }
    }

    check_pending(cancelled(), Some(deadline))?;
    let mut owner = ReapChild(
        cmd.spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", spec.program.display()))?,
    );
    let child = &mut owner.0;
    let pid = child.id();
    let mut guard = ChildGuard {
        pid,
        finished: Arc::new(AtomicBool::new(false)),
        watchdog: None,
        waiter: None,
    };

    let mut input = StdinHandle::new(if live { child.stdin.take() } else { None })?;
    if live {
        if let Some(first) = &spec.stdin_data {
            input.send(first)?;
        }
    } else if let (Some(mut sin), Some(payload)) = (child.stdin.take(), spec.stdin_data.clone()) {
        thread::Builder::new()
            .name("ext-stdin".into())
            .stack_size(SMALL_STACK)
            .spawn(move || {
                if let Err(e) = sin.write_all(payload.as_bytes()) {
                    if e.kind() != std::io::ErrorKind::BrokenPipe {
                        eprintln!("child stdin write failed: {e}");
                    }
                }
                // Dropping `sin` immediately closes pipe EOF so CLI starts working.
            })
            .map_err(|e| format!("stdin thread error: {e}"))?;
    }

    let timed_out = Arc::new(AtomicBool::new(false));
    let idle_timed_out = Arc::new(AtomicBool::new(false));
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let main_exited = Arc::new(AtomicBool::new(false));

    // Drain stderr continuously to prevent pipe buffer deadlock.
    let stderr_pipe = child.stderr.take().ok_or("missing child stderr")?;
    let stdout_pipe = child.stdout.take().ok_or("missing child stdout")?;
    let act_err = Arc::clone(&last_activity_ms);
    let stderr_handle = thread::Builder::new()
        .name("ext-stderr".into())
        .stack_size(SMALL_STACK)
        .spawn(move || {
            let mut reader = BufReader::with_capacity(4096, stderr_pipe);
            let mut scratch = Vec::with_capacity(1024);
            let mut tail = TailBuffer::new(STDERR_CAP);
            while let Some((line, _)) = read_bounded_line(&mut reader, &mut scratch, 8192)? {
                act_err.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                tail.push_line(&line);
            }
            Ok::<_, std::io::Error>(tail.as_str().to_string())
        })
        .map_err(|e| format!("stderr thread error: {e}"))?;

    let exited_wait = Arc::clone(&main_exited);
    guard.waiter = Some(
        thread::Builder::new()
            .name("ext-wait".into())
            .stack_size(SMALL_STACK)
            .spawn(move || {
                let status = owner.0.wait();
                exited_wait.store(true, Ordering::Release);
                sys::terminate_process_group(pid);
                status
            })
            .map_err(|e| format!("wait thread error: {e}"))?,
    );

    // Watchdog thread enforcing cancel, total_timeout, and idle_timeout.
    let fin_wd = Arc::clone(&guard.finished);
    let to_wd = Arc::clone(&timed_out);
    let idle_wd = Arc::clone(&idle_timed_out);
    let can_wd = Arc::clone(&was_cancelled);
    let act_wd = Arc::clone(&last_activity_ms);
    let exited_wd = Arc::clone(&main_exited);
    guard.watchdog = Some(
        thread::Builder::new()
            .name("ext-watchdog".into())
            .stack_size(SMALL_STACK)
            .spawn(move || {
                let idle_ms = idle_timeout.as_millis() as u64;
                while !fin_wd.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(80));
                    if fin_wd.load(Ordering::Acquire) {
                        break;
                    }
                    if exited_wd.load(Ordering::Acquire) {
                        break;
                    }
                    let elapsed = start.elapsed().as_millis() as u64;
                    let last_act = act_wd.load(Ordering::Relaxed);
                    if cancelled() || cli_signal_received().is_some() {
                        can_wd.store(true, Ordering::Release);
                        sys::terminate_process_group(pid);
                        break;
                    }
                    if Instant::now() >= deadline {
                        to_wd.store(true, Ordering::Release);
                        sys::terminate_process_group(pid);
                        break;
                    }
                    if idle_ms > 0 && elapsed.saturating_sub(last_act) >= idle_ms {
                        idle_wd.store(true, Ordering::Release);
                        sys::terminate_process_group(pid);
                        break;
                    }
                }
            })
            .map_err(|e| format!("watchdog thread error: {e}"))?,
    );

    // Read stdout line-by-line on the current worker thread with bounded scratch.
    let line_cap = max_stdout_line_bytes.max(1024);
    if live {
        read_live(stdout_pipe, input, line_cap, &mut |line, stdin| {
            if line.is_some() {
                last_activity_ms.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            tick(line, stdin)
        })?;
    } else {
        let mut stdout_reader = BufReader::with_capacity(8192, stdout_pipe);
        let mut scratch = Vec::with_capacity(4096);
        while let Some((line, trunc)) =
            read_bounded_line(&mut stdout_reader, &mut scratch, line_cap)
                .map_err(|e| format!("stdout read error: {e}"))?
        {
            last_activity_ms.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            tick(Some((&line, trunc)), &mut input)?;
        }
    }

    let status = guard
        .waiter
        .take()
        .ok_or("missing wait thread")?
        .join()
        .map_err(|_| "wait thread panicked")?
        .map_err(|e| format!("wait error: {e}"))?;
    let stderr_tail = stderr_handle
        .join()
        .map_err(|_| "stderr thread panicked")?
        .map_err(|e| format!("stderr read error: {e}"))?;
    guard.finished.store(true, Ordering::Release);
    if let Some(watchdog) = guard.watchdog.take() {
        watchdog.join().map_err(|_| "watchdog thread panicked")?;
    }

    Ok(ExecOutcome {
        spawned_at: start,
        queue_ms,
        exit_code: status.code().unwrap_or(-1),
        timed_out: timed_out.load(Ordering::Acquire),
        idle_timed_out: idle_timed_out.load(Ordering::Acquire),
        cancelled: was_cancelled.load(Ordering::Acquire),
        stderr_tail,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

/// Isolated Git worktree carrying uncommitted tracked & untracked changes from the main repo.
pub struct WorktreeSession {
    pub repo_root: PathBuf,
    pub worktree_cwd: PathBuf,
    wt_root: PathBuf,
    baseline_tree: String,
    call_id: String,
    skipped_untracked: usize,
    cleaned: bool,
}

pub struct WorktreeSummary {
    pub diff_stat: String,
    pub patch_path: Option<PathBuf>,
    pub export_error: Option<String>,
    pub preserved_worktree: Option<PathBuf>,
    pub skipped_untracked: usize,
}

impl WorktreeSession {
    pub fn create(cwd: &Path, call_id: &str, cancel: &AtomicBool) -> Result<Self, String> {
        let canon_cwd = fs::canonicalize(cwd)
            .map_err(|e| format!("failed to canonicalize cwd {}: {e}", cwd.display()))?;
        let mut root_bytes = run_git_bytes(&canon_cwd, &["rev-parse", "--show-toplevel"])?;
        while matches!(root_bytes.last(), Some(b'\n' | b'\r')) {
            root_bytes.pop();
        }
        let raw_root = sys::bytes_to_path_buf(&root_bytes);
        let repo_root = fs::canonicalize(&raw_root).map_err(|e| {
            format!(
                "failed to canonicalize git repository root {}: {e}",
                raw_root.display()
            )
        })?;
        let rel_sub = canon_cwd
            .strip_prefix(&repo_root)
            .map_err(|_| {
                format!(
                    "cwd {} is outside git repository {}",
                    canon_cwd.display(),
                    repo_root.display()
                )
            })?
            .to_path_buf();
        if rel_sub
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(format!(
                "invalid relative subdirectory '{}' for worktree",
                rel_sub.display()
            ));
        }

        // Snapshot tracked staged + unstaged modifications using a private temporary index copy so
        // the source `.git/index` is never mutated or locked (`0` byte-for-byte side effects).
        let base_ref = snapshot_tracked_without_touching_index(&repo_root, call_id)?;

        let raw_wt_root = artifact_dir()
            .map_err(|e| e.to_string())?
            .join(format!("wt-{call_id}"));
        if fs::symlink_metadata(&raw_wt_root).is_ok() {
            return Err(format!(
                "worktree target path already exists: {}",
                raw_wt_root.display()
            ));
        }
        let wt_str = raw_wt_root.to_string_lossy().into_owned();
        check_pending(is_cancelled(cancel), None)?;
        run_git(
            &repo_root,
            &["worktree", "add", "--detach", &wt_str, &base_ref],
        )?;
        let wt_root = fs::canonicalize(&raw_wt_root).unwrap_or(raw_wt_root);

        let mut session = Self {
            repo_root,
            wt_root,
            worktree_cwd: PathBuf::new(),
            baseline_tree: String::new(),
            call_id: call_id.to_string(),
            skipped_untracked: 0,
            cleaned: false,
        };
        // Copy up to 50 untracked non-ignored regular files (<= 2 MiB each) using bounded
        // NUL-delimited raw paths (`-z`) so huge untracked trees never spike heap memory.
        let (mut untracked_raw, extra_nuls, untracked_capped) = run_git_bytes_capped(
            &session.repo_root,
            &["ls-files", "-z", "--others", "--exclude-standard"],
            128 * 1024,
        )?;
        let mut skipped_untracked = if untracked_capped {
            if let Some(last_nul) = untracked_raw.iter().rposition(|&b| b == 0) {
                let tail_has_partial = last_nul + 1 < untracked_raw.len();
                untracked_raw.truncate(last_nul + 1);
                extra_nuls.max(usize::from(tail_has_partial))
            } else {
                untracked_raw.clear();
                extra_nuls.max(1)
            }
        } else {
            0
        };
        let mut copied_count = 0usize;
        for entry in untracked_raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            check_pending(is_cancelled(cancel), None)?;
            let rel_buf = sys::bytes_to_path_buf(entry);
            let rel = rel_buf.as_path();
            if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
                skipped_untracked += 1;
                continue;
            }
            if copied_count >= 50 {
                skipped_untracked += 1;
                continue;
            }
            let src = session.repo_root.join(rel);
            let Ok(meta) = fs::symlink_metadata(&src) else {
                skipped_untracked += 1;
                continue;
            };
            if meta.file_type().is_symlink()
                || !meta.file_type().is_file()
                || meta.len() > 2 * 1024 * 1024
            {
                skipped_untracked += 1;
                continue;
            }
            let dst = session.wt_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
            }
            fs::copy(&src, &dst)
                .map_err(|e| format!("failed to copy untracked {}: {e}", rel.display()))?;
            copied_count += 1;
        }

        // Snapshot pre-existing untracked files on detached HEAD so final patch contains ONLY worker edits.
        if copied_count > 0 {
            run_git(&session.wt_root, &["add", "-A"])?;
            run_git(
                &session.wt_root,
                &[
                    "-c",
                    "user.name=ext-models",
                    "-c",
                    "user.email=ext@localhost",
                    "commit",
                    "-q",
                    "--no-verify",
                    "--no-gpg-sign",
                    "-m",
                    "ext-models-baseline",
                ],
            )?;
        }

        // Capture immutable baseline tree OID so even worker `git commit`s are included in final patch.
        let baseline_tree = run_git(&session.wt_root, &["write-tree"])?
            .trim()
            .to_string();
        if baseline_tree.is_empty() {
            return Err("failed to record worktree baseline tree OID".into());
        }

        let candidate_cwd = session.wt_root.join(&rel_sub);
        if !candidate_cwd.exists() {
            fs::create_dir_all(&candidate_cwd).map_err(|e| {
                format!(
                    "failed to create worktree subdirectory {}: {e}",
                    candidate_cwd.display()
                )
            })?;
        }
        let worktree_cwd = fs::canonicalize(&candidate_cwd).map_err(|e| {
            format!(
                "failed to canonicalize worktree cwd {}: {e}",
                candidate_cwd.display()
            )
        })?;
        if !worktree_cwd.starts_with(&session.wt_root) {
            return Err(format!(
                "worktree cwd {} escaped worktree root {}",
                worktree_cwd.display(),
                session.wt_root.display()
            ));
        }
        session.baseline_tree = baseline_tree;
        session.worktree_cwd = worktree_cwd;
        session.skipped_untracked = skipped_untracked;
        Ok(session)
    }

    /// Tear down an unused worktree when request preparation fails before spawning the worker.
    pub fn abort(mut self) {
        self.cleaned = true;
        cleanup_worktree(&self.repo_root, &self.wt_root);
    }

    /// Export lossless binary/commit-aware unified diff patch vs original baseline tree in O(1) RAM.
    /// If staging, diffing, or writing the patch fails, preserves `wt_root` on disk so zero work is lost.
    pub fn finalize(mut self) -> WorktreeSummary {
        let export_res = (|| -> Result<(String, Option<PathBuf>), String> {
            run_git(&self.wt_root, &["add", "-A"])?;
            let stat = run_git_capped(
                &self.wt_root,
                &[
                    "diff",
                    "--no-color",
                    "--cached",
                    "--stat",
                    "--no-ext-diff",
                    &self.baseline_tree,
                ],
                64 * 1024,
            )?
            .trim()
            .to_string();
            let patch_path = stream_git_diff_to_artifact(
                &self.wt_root,
                &self.baseline_tree,
                &format!("{}.patch", self.call_id),
            )?;
            Ok((stat, patch_path))
        })();

        self.cleaned = true;
        match export_res {
            Ok((diff_stat, patch_path)) => {
                cleanup_worktree(&self.repo_root, &self.wt_root);
                WorktreeSummary {
                    diff_stat,
                    patch_path,
                    export_error: None,
                    preserved_worktree: None,
                    skipped_untracked: self.skipped_untracked,
                }
            }
            Err(err) => WorktreeSummary {
                diff_stat: String::new(),
                patch_path: None,
                export_error: Some(err),
                preserved_worktree: Some(self.wt_root.clone()),
                skipped_untracked: self.skipped_untracked,
            },
        }
    }
}

impl Drop for WorktreeSession {
    fn drop(&mut self) {
        if !self.cleaned {
            cleanup_worktree(&self.repo_root, &self.wt_root);
            self.cleaned = true;
        }
    }
}

fn snapshot_tracked_without_touching_index(
    repo_root: &Path,
    call_id: &str,
) -> Result<String, String> {
    let head_oid = run_git(repo_root, &["rev-parse", "--verify", "HEAD"])
        .map_err(|e| format!("repository has no commits yet (HEAD is unborn); create an initial commit before using worktree=true: {e}"))?
        .trim()
        .to_string();
    let head_tree = run_git(repo_root, &["rev-parse", "--verify", "HEAD^{tree}"])?
        .trim()
        .to_string();

    let mut idx_bytes = run_git_bytes(repo_root, &["rev-parse", "--git-path", "index"])?;
    while matches!(idx_bytes.last(), Some(b'\n' | b'\r')) {
        idx_bytes.pop();
    }
    let idx_rel = sys::bytes_to_path_buf(&idx_bytes);
    let src_index = if idx_rel.is_absolute() {
        idx_rel.to_path_buf()
    } else {
        repo_root.join(idx_rel)
    };

    let tmp_index = artifact_dir()
        .map_err(|e| e.to_string())?
        .join(format!("idx-{call_id}"));
    let _ = fs::remove_file(&tmp_index);
    if src_index.is_file() {
        fs::copy(&src_index, &tmp_index)
            .map_err(|e| format!("failed to copy git index for snapshot: {e}"))?;
    }

    let snap_res = (|| -> Result<String, String> {
        run_git_with_index(repo_root, &tmp_index, &["add", "-u"])?;
        let tree_oid = run_git_with_index(repo_root, &tmp_index, &["write-tree"])?
            .trim()
            .to_string();
        if tree_oid == head_tree {
            return Ok(head_oid);
        }
        let commit_oid = run_git(
            repo_root,
            &[
                "-c",
                "user.name=ext-models",
                "-c",
                "user.email=ext@localhost",
                "commit-tree",
                &tree_oid,
                "-p",
                &head_oid,
                "-m",
                "ext-models-tracked-snapshot",
            ],
        )?
        .trim()
        .to_string();
        Ok(commit_oid)
    })();

    let _ = fs::remove_file(&tmp_index);
    snap_res
}

fn run_git_with_index(cwd: &Path, index_file: &Path, args: &[&str]) -> Result<String, String> {
    let out = child_command("git")
        .map_err(|e| e.to_string())?
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_INDEX_FILE", index_file)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git {:?} failed to start: {e}", args))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {:?} exited {}: {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn cleanup_worktree(repo_root: &Path, wt_root: &Path) {
    let wt_str = wt_root.to_string_lossy().into_owned();
    let _ = run_git(repo_root, &["worktree", "remove", "--force", &wt_str]);
    let _ = fs::remove_dir_all(wt_root);
}

pub fn git_diff_stat(cwd: &Path) -> Option<String> {
    let out = run_git_capped(cwd, &["status", "--short"], 16 * 1024).ok()?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        let lines: Vec<&str> = trimmed.lines().take(25).collect();
        Some(lines.join("\n"))
    }
}

fn stream_git_diff_to_artifact(
    cwd: &Path,
    baseline_tree: &str,
    filename: &str,
) -> Result<Option<PathBuf>, String> {
    let mut owner = ReapChild(
        child_command("git")
            .map_err(|e| e.to_string())?
            .args(["-c", "core.hooksPath=/dev/null"])
            .args([
                "diff",
                "--no-color",
                "--cached",
                "--binary",
                "--full-index",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                baseline_tree,
            ])
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git diff failed to start: {e}"))?,
    );
    let child = &mut owner.0;

    let stderr_pipe = child.stderr.take().ok_or("missing git diff stderr")?;
    let err_handle = thread::Builder::new()
        .name("ext-git-err".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut err_buf = Vec::with_capacity(1024);
            let _ = stderr_pipe.take(4096).read_to_end(&mut err_buf);
            String::from_utf8_lossy(&err_buf).trim().to_string()
        })
        .map_err(|e| format!("git stderr thread failed: {e}"))?;

    let mut stdout_pipe = child.stdout.take().ok_or("missing git diff stdout")?;
    let mut chunk = [0u8; 8192];
    let mut out_file: Option<(PathBuf, fs::File)> = None;
    let mut stream_err: Option<String> = None;

    loop {
        match stdout_pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out_file.is_none() {
                    match open_artifact_writer(filename) {
                        Ok(pair) => out_file = Some(pair),
                        Err(e) => {
                            stream_err = Some(e);
                            let _ = child.kill();
                            break;
                        }
                    }
                }
                if let Some((ref path, ref mut f)) = out_file {
                    if let Err(e) = f.write_all(&chunk[..n]) {
                        stream_err =
                            Some(format!("failed to write artifact {}: {e}", path.display()));
                        let _ = child.kill();
                        break;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                stream_err = Some(format!("failed reading git diff stdout: {e}"));
                let _ = child.kill();
                break;
            }
        }
    }
    drop(stdout_pipe);

    let status = child
        .wait()
        .map_err(|e| format!("git diff wait failed: {e}"))?;
    let stderr_msg = err_handle.join().unwrap_or_default();

    if let Some(err) = stream_err {
        if let Some((ref p, _)) = out_file {
            let _ = fs::remove_file(p);
        }
        return Err(err);
    }
    if !status.success() {
        if let Some((ref p, _)) = out_file {
            let _ = fs::remove_file(p);
        }
        return Err(format!("git diff exited {status}: {stderr_msg}"));
    }
    if let Some((path, mut f)) = out_file {
        f.flush()
            .map_err(|e| format!("failed to flush artifact {}: {e}", path.display()))?;
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn run_git_capped(cwd: &Path, args: &[&str], max_bytes: usize) -> Result<String, String> {
    let (bytes, _, _) = run_git_bytes_capped(cwd, args, max_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes_capped(
    cwd: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(Vec<u8>, usize, bool), String> {
    let mut owner = ReapChild(
        child_command("git")
            .map_err(|e| e.to_string())?
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("git {:?} failed to start: {e}", args))?,
    );
    let child = &mut owner.0;

    let stderr_pipe = child.stderr.take().ok_or("missing git stderr")?;
    let err_handle = thread::Builder::new()
        .name("ext-git-err".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut err_buf = Vec::with_capacity(1024);
            let _ = stderr_pipe.take(4096).read_to_end(&mut err_buf);
            String::from_utf8_lossy(&err_buf).trim().to_string()
        })
        .map_err(|e| format!("git stderr thread failed: {e}"))?;

    let stdout_pipe = child.stdout.take().ok_or("missing git stdout")?;
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut limited = stdout_pipe.take((max_bytes as u64).saturating_add(1));
    let _ = limited.read_to_end(&mut buf);
    let was_capped = buf.len() > max_bytes;
    let mut drained_nuls = 0usize;
    if was_capped {
        if buf[max_bytes] == 0 {
            drained_nuls += 1;
        }
        buf.truncate(max_bytes);
    }
    // Drain any remainder in O(1) memory (counting NUL terminators) so git doesn't SIGPIPE.
    let mut rest = limited.into_inner();
    let mut sink = [0u8; 4096];
    while let Ok(n) = rest.read(&mut sink) {
        if n == 0 {
            break;
        }
        drained_nuls += sink[..n].iter().filter(|&&b| b == 0).count();
    }
    drop(rest);

    let status = child
        .wait()
        .map_err(|e| format!("git {:?} wait failed: {e}", args))?;
    let stderr_msg = err_handle.join().unwrap_or_default();
    if status.success() {
        Ok((buf, drained_nuls, was_capped))
    } else {
        Err(format!("git {:?} exited {status}: {stderr_msg}", args))
    }
}

fn run_git_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = child_command("git")
        .map_err(|e| e.to_string())?
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git {:?} failed to start: {e}", args))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {:?} exited {}: {}",
            args,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = run_git_bytes(cwd, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
