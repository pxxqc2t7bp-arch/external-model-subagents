//! Process-group supervisor (total + idle timeout, cancellation, stderr drain, concurrency cap)
//! and dirty-aware isolated Git worktree manager.

use crate::delivery::{
    DeliveryPolicy, DeliveryReport, DeliveryState, ScopeMode, Sha256, TrustedVerifier,
};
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

#[cfg(unix)]
fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl StdinHandle {
    fn new(pipe: Option<ChildStdin>) -> Result<Self, String> {
        #[cfg(unix)]
        if let Some(stdin) = &pipe {
            nonblocking(stdin).map_err(|err| format!("setting live stdin nonblocking: {err}"))?;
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
        Some(deadline),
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
    deadline: Option<Instant>,
    idle_timeout: Duration,
    max_stdout_line_bytes: usize,
    live: bool,
    cancelled: Box<dyn Fn() -> bool + Send>,
    tick: &mut LiveTick<'_>,
) -> Result<ExecOutcome, String> {
    let call_entry = Instant::now();
    let _permit = permit_until(&cancelled, deadline)?;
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

    check_pending(cancelled(), deadline)?;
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
    let mut writer = None;
    if live {
        if let Some(first) = &spec.stdin_data {
            input.send(first)?;
        }
    } else if let (Some(mut sin), Some(payload)) = (child.stdin.take(), spec.stdin_data.clone()) {
        writer = Some(
            thread::Builder::new()
                .name("ext-stdin".into())
                .stack_size(SMALL_STACK)
                .spawn(move || sin.write_all(payload.as_bytes()).and_then(|_| sin.flush()))
                .map_err(|e| format!("stdin thread error: {e}"))?,
        );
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
                    if deadline.is_some_and(|d| Instant::now() >= d) {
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

    if let Some(writer) = writer {
        let written = writer.join().map_err(|_| "stdin writer panicked")?;
        if !was_cancelled.load(Ordering::Acquire)
            && !timed_out.load(Ordering::Acquire)
            && !idle_timed_out.load(Ordering::Acquire)
        {
            written.map_err(|e| format!("writing child stdin: {e}"))?;
        }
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
    pub delivery: DeliveryReport,
    pub diff_stat: String,
    pub patch_path: Option<PathBuf>,
    pub export_error: Option<String>,
    pub preserved_worktree: Option<PathBuf>,
    pub skipped_untracked: usize,
}

pub(crate) fn repository_root(cwd: &Path) -> Result<PathBuf, String> {
    let bytes = run_git_bytes(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = sys::bytes_to_path_buf(bytes.strip_suffix(b"\n").unwrap_or(&bytes));
    fs::canonicalize(root).map_err(|err| err.to_string())
}

impl WorktreeSession {
    pub fn create(cwd: &Path, call_id: &str, cancel: &AtomicBool) -> Result<Self, String> {
        let canon_cwd = fs::canonicalize(cwd)
            .map_err(|e| format!("failed to canonicalize cwd {}: {e}", cwd.display()))?;
        let repo_root = repository_root(&canon_cwd)?;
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
        let base_ref = snapshot_commit(&repo_root)?;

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
    pub fn finalize(self, policy: Option<&DeliveryPolicy>, cancel: &AtomicBool) -> WorktreeSummary {
        self.finalize_until(policy, &|| is_cancelled(cancel))
    }

    pub(crate) fn finalize_until(
        mut self,
        policy: Option<&DeliveryPolicy>,
        cancelled: &dyn Fn() -> bool,
    ) -> WorktreeSummary {
        let mut delivery = DeliveryReport {
            verify_status: "skipped",
            ..Default::default()
        };
        let export_res = (|| -> Result<(String, PathBuf), String> {
            let stage = || {
                run_git(&self.wt_root, &["add", "-A"])?;
                run_git(&self.wt_root, &["write-tree"]).map(|oid| oid.trim_end().to_owned())
            };
            let tree = stage()?;
            match run_git_bytes_capped(
                &self.wt_root,
                &[
                    "diff",
                    "--cached",
                    "--name-status",
                    "--no-relative",
                    "--no-ext-diff",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "-z",
                    &self.baseline_tree,
                    "--",
                ],
                64 * 1024,
            ) {
                Ok((names, _, truncated)) => delivery.inventory(&names, truncated, policy),
                Err(err) => {
                    eprintln!("file inventory: {err}");
                    delivery.state = DeliveryState::Inconclusive;
                }
            }
            let verifier = policy.and_then(|p| p.verifier.as_ref());
            if let Some(verifier) = verifier.filter(|_| {
                policy.is_some_and(|p| p.scope_mode == ScopeMode::Warn)
                    || delivery.out_of_scope_files.is_empty()
            }) {
                run_verifier(verifier, &self.wt_root, cancelled, &mut delivery);
                match stage() {
                    Ok(after) if after == tree => (),
                    other => {
                        match other {
                            Ok(_) => delivery.verifier_mutated_tree = true,
                            Err(err) => {
                                delivery.verify_status = "tree_check_failed";
                                eprintln!("{err}");
                            }
                        }
                        delivery.state = DeliveryState::Inconclusive;
                        if let Err(err) = run_git(&self.wt_root, &["read-tree", "--reset", &tree]) {
                            eprintln!("restore worker index: {err}");
                        }
                    }
                }
            }
            let stat = run_git_capped(
                &self.wt_root,
                &[
                    "diff",
                    "--no-color",
                    "--shortstat",
                    "--no-relative",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "--no-ext-diff",
                    &self.baseline_tree,
                    &tree,
                    "--",
                ],
                64 * 1024,
            )
            .map_or_else(
                |err| {
                    delivery.state = DeliveryState::Inconclusive;
                    format!("stat unavailable: {err}")
                },
                |stat| stat.trim().to_owned(),
            );
            let (patch_path, sha) = stream_git_diff_to_artifact(
                &self.wt_root,
                &self.baseline_tree,
                &tree,
                &format!("{}.patch", self.call_id),
            )?;
            if policy.is_some() && cancelled() {
                delivery.state = DeliveryState::Inconclusive;
            }
            crate::delivery::PatchManifest {
                call_id: &self.call_id,
                repo_root: &self.repo_root,
                baseline_tree: &self.baseline_tree,
                result_tree: &tree,
                patch_sha256: &sha,
                diff_stat: &stat,
                report: &delivery,
                verifier,
            }
            .write()?;
            Ok((stat, patch_path))
        })();

        self.cleaned = true;
        match export_res {
            Ok((diff_stat, patch_path)) => {
                cleanup_worktree(&self.repo_root, &self.wt_root);
                WorktreeSummary {
                    delivery,
                    diff_stat,
                    patch_path: Some(patch_path),
                    export_error: None,
                    preserved_worktree: None,
                    skipped_untracked: self.skipped_untracked,
                }
            }
            Err(err) => {
                delivery.state = DeliveryState::Inconclusive;
                WorktreeSummary {
                    delivery,
                    diff_stat: String::new(),
                    patch_path: None,
                    export_error: Some(err),
                    preserved_worktree: Some(self.wt_root.clone()),
                    skipped_untracked: self.skipped_untracked,
                }
            }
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

fn read_verifier_pipe(pipe: &mut io::PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    #[cfg(windows)]
    {
        use std::{ffi::c_void, os::windows::io::AsRawHandle, ptr::null_mut};
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn PeekNamedPipe(
                handle: *mut c_void,
                buffer: *mut c_void,
                size: u32,
                read: *mut u32,
                available: *mut u32,
                remaining: *mut u32,
            ) -> i32;
        }
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::BrokenPipe {
                Ok(0)
            } else {
                Err(err)
            };
        }
        if available == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
    }
    pipe.read(buffer)
}

fn run_verifier(
    profile: &TrustedVerifier,
    cwd: &Path,
    cancelled: &dyn Fn() -> bool,
    report: &mut DeliveryReport,
) {
    let start = Instant::now();
    let deadline = start + profile.timeout;
    let mut secrets = crate::debug_cli::collect_secret_values([]);
    secrets.extend(
        profile
            .env
            .iter()
            .filter(|(key, value)| crate::debug_cli::secret_key(key) && !value.is_empty())
            .map(|(_, value)| value.clone()),
    );
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    let capacity = STDERR_CAP + secrets.first().map_or(0, String::len);
    let (mut output, mut truncated) = (Vec::new(), false);
    let result = (|| -> Result<(&'static str, Option<i32>), String> {
        let _permit = permit_until(cancelled, Some(deadline))?;
        let mut cmd = child_command(&profile.argv[0]).map_err(|err| err.to_string())?;
        let (mut reader, writer) = io::pipe().map_err(|err| err.to_string())?;
        #[cfg(unix)]
        nonblocking(&reader).map_err(|err| err.to_string())?;
        cmd.args(&profile.argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(writer.try_clone().map_err(|err| err.to_string())?)
            .stderr(writer);
        for (key, value) in &profile.env {
            if !host_only(key.as_ref()) && !key.eq_ignore_ascii_case("EXT_MODELS_NESTED_DEPTH") {
                cmd.env(key, value);
            }
        }
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE");
        sys::configure_group(&mut cmd);
        let mut owner = ReapChild(cmd.spawn().map_err(|err| err.to_string())?);
        drop(cmd);
        let pid = owner.0.id();
        let mut chunk = [0; STDERR_CAP];
        let status = loop {
            if cancelled() {
                break Ok(("cancelled", None));
            }
            if Instant::now() >= deadline {
                break Ok(("timeout", None));
            }
            let exit = match owner.0.try_wait() {
                Ok(exit) => exit,
                Err(err) => break Err(err.to_string()),
            };
            match read_verifier_pipe(&mut reader, &mut chunk) {
                Ok(0) => {
                    if let Some(exit) = exit {
                        break Ok((
                            if exit.success() { "passed" } else { "failed" },
                            exit.code(),
                        ));
                    }
                }
                Ok(size) => {
                    let discard = (output.len() + size).saturating_sub(capacity);
                    truncated |= discard != 0;
                    output.drain(..discard);
                    output.extend_from_slice(&chunk[..size]);
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(exit) = exit {
                        break Ok(("output_still_open", exit.code()));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(err.to_string()),
            }
            thread::sleep(Duration::from_millis(15));
        };
        sys::kill_group(pid);
        owner.0.wait().map_err(|err| err.to_string())?;
        status
    })();
    let (status, code) = match result {
        Ok(status) => status,
        Err(err) => {
            output.extend_from_slice(err.as_bytes());
            (
                if cancelled() {
                    "cancelled"
                } else if Instant::now() >= deadline {
                    "timeout"
                } else {
                    "error"
                },
                None,
            )
        }
    };
    report.verify_exit_code = code;
    report.verify_duration_ms = Some(start.elapsed().as_millis() as u64);
    report.verify_status = status;
    let text = String::from_utf8_lossy(&output);
    let text = crate::debug_cli::redact_str(&text, &secrets);
    let partial = if truncated { capacity - STDERR_CAP } else { 0 };
    let start = text
        .len()
        .saturating_sub(STDERR_CAP)
        .max(partial.min(text.len()));
    report.verify_output_tail = text[text.ceil_char_boundary(start)..].into();
    match status {
        "passed" => (),
        "failed" if report.state != DeliveryState::Inconclusive => {
            report.state = DeliveryState::Rejected
        }
        _ => report.state = DeliveryState::Inconclusive,
    }
}

fn snapshot_commit(repo_root: &Path) -> Result<String, String> {
    let head_oid = run_git(repo_root, &["rev-parse", "--verify", "HEAD"])
        .map_err(|e| format!("repository has no commits yet (HEAD is unborn); create an initial commit before using worktree=true: {e}"))?
        .trim()
        .to_string();
    let head_tree = run_git(
        repo_root,
        &["rev-parse", "--verify", &format!("{head_oid}^{{tree}}")],
    )?
    .trim()
    .to_string();
    let index = PrivateIndex::new().map_err(|err| err.to_string())?;
    let tree = snapshot_tracked_without_touching_index(repo_root, &index)?;
    if tree == head_tree {
        return Ok(head_oid);
    }
    run_git(
        repo_root,
        &[
            "-c",
            "user.name=ext-models",
            "-c",
            "user.email=ext@localhost",
            "commit-tree",
            &tree,
            "-p",
            &head_oid,
            "-m",
            "ext-models-tracked-snapshot",
        ],
    )
    .map(|oid| oid.trim_end().to_owned())
}

pub(crate) struct PrivateIndex {
    pub(crate) dir: PathBuf,
    alternates: Option<std::ffi::OsString>,
}

impl PrivateIndex {
    pub(crate) fn new() -> io::Result<Self> {
        let dir = artifact_dir()?.join(format!("idx-{}", crate::stream::next_call_id()));
        fs::create_dir(&dir)?;
        Ok(Self {
            dir,
            alternates: None,
        })
    }

    pub(crate) fn isolate_objects(&mut self, repo: &Path) -> Result<(), String> {
        let objects = git_path(repo, "objects")?;
        self.alternates = Some(std::env::join_paths([objects]).map_err(|err| err.to_string())?);
        fs::create_dir(self.dir.join("objects")).map_err(|err| err.to_string())
    }

    pub(crate) fn command(&self, repo: &Path, args: &[&str]) -> Result<Command, String> {
        let mut cmd = git_command(
            repo,
            &["-c", "core.splitIndex=false", "-c", "core.fsmonitor=false"],
        )?;
        cmd.args(args).env("GIT_INDEX_FILE", self.dir.join("index"));
        if let Some(alternates) = &self.alternates {
            cmd.env("GIT_OBJECT_DIRECTORY", self.dir.join("objects"))
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates);
        }
        Ok(cmd)
    }

    pub(crate) fn run(&self, repo: &Path, args: &[&str]) -> Result<String, String> {
        git_output(self.command(repo, args)?, args)
            .map(|bytes| String::from_utf8_lossy(&bytes).trim_end().to_owned())
    }
}

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn git_path(repo: &Path, name: &str) -> Result<PathBuf, String> {
    let bytes = run_git_bytes(repo, &["rev-parse", "--git-path", name])?;
    Ok(repo.join(sys::bytes_to_path_buf(
        bytes.strip_suffix(b"\n").unwrap_or(&bytes),
    )))
}

pub(crate) fn snapshot_tracked_without_touching_index(
    repo: &Path,
    index: &PrivateIndex,
) -> Result<String, String> {
    match fs::copy(git_path(repo, "index")?, index.dir.join("index")) {
        Ok(_) => (),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(format!("copy repository index: {err}")),
    }
    index.run(repo, &["add", "-u"])?;
    index.run(repo, &["write-tree"])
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

fn git_command(cwd: &Path, args: &[&str]) -> Result<Command, String> {
    let mut command = child_command("git").map_err(|err| err.to_string())?;
    command
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null());
    Ok(command)
}

fn stream_git_diff_to_artifact(
    cwd: &Path,
    baseline_tree: &str,
    result_tree: &str,
    filename: &str,
) -> Result<(PathBuf, String), String> {
    let (path, mut file) = open_artifact_writer(filename)?;
    let result = (|| -> io::Result<String> {
        let mut command = git_command(
            cwd,
            &[
                "diff",
                "--no-color",
                "--binary",
                "--full-index",
                "--no-relative",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                baseline_tree,
                result_tree,
                "--",
            ],
        )
        .map_err(io::Error::other)?;
        let mut child = ReapChild(command.stdout(Stdio::piped()).spawn()?);
        let mut pipe = child.0.stdout.take().expect("piped stdout");
        let sha = Sha256::copy(&mut pipe, &mut file)?;
        let status = child.0.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!("git diff exited {status}")));
        }
        file.flush()?;
        Ok(sha)
    })();
    match result {
        Ok(sha) => Ok((path, sha)),
        Err(err) => {
            drop(file);
            let _ = fs::remove_file(path);
            Err(err.to_string())
        }
    }
}

pub(crate) fn run_git_capped(
    cwd: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<String, String> {
    let (bytes, _, _) = run_git_bytes_capped(cwd, args, max_bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes_capped(
    cwd: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(Vec<u8>, usize, bool), String> {
    let mut owner = ReapChild(
        git_command(cwd, args)?
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| err.to_string())?,
    );
    let child = &mut owner.0;
    let stdout_pipe = child.stdout.take().ok_or("missing git stdout")?;
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut limited = stdout_pipe.take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|err| err.to_string())?;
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
    loop {
        let n = rest.read(&mut sink).map_err(|err| err.to_string())?;
        if n == 0 {
            break;
        }
        drained_nuls += sink[..n].iter().filter(|&&b| b == 0).count();
    }
    drop(rest);

    let status = child
        .wait()
        .map_err(|e| format!("git {:?} wait failed: {e}", args))?;
    if status.success() {
        Ok((buf, drained_nuls, was_capped))
    } else {
        Err(format!("git {:?} exited {status}", args))
    }
}

fn run_git_bytes(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_output(git_command(cwd, args)?, args)
}

fn git_output(mut cmd: Command, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = cmd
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
