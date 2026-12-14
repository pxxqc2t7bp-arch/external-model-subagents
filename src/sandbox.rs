//! Process-group supervisor (total + idle timeout, cancellation, stderr drain, concurrency cap)
//! and dirty-aware isolated Git worktree manager.

use crate::stream::{artifact_dir, read_bounded_line, write_artifact, TailBuffer, MAX_LINE_BYTES};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const SMALL_STACK: usize = 256 * 1024;
const STDERR_CAP: usize = 4 * 1024;
pub(crate) const PROCESS_GROUP_GRACE: Duration = Duration::from_secs(2);

/// Global concurrency semaphore limiting simultaneous external CLI child processes.
pub struct JobPermit;

static JOB_STATE: OnceLock<(Mutex<usize>, Condvar, usize)> = OnceLock::new();

fn job_limiter() -> &'static (Mutex<usize>, Condvar, usize) {
    JOB_STATE.get_or_init(|| {
        let max_jobs = std::env::var("EXT_MODELS_MAX_JOBS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 8);
        (Mutex::new(0), Condvar::new(), max_jobs)
    })
}

/// Wait for an external process slot.
pub fn acquire_job_permit() -> JobPermit {
    acquire_job_permit_until(|| false).expect("uncancellable permit request")
}

fn acquire_job_permit_until(cancelled: impl Fn() -> bool) -> Option<JobPermit> {
    let (lock, cvar, max_jobs) = job_limiter();
    let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if cancelled() {
            return None;
        }
        if *active < *max_jobs {
            *active += 1;
            return Some(JobPermit);
        }
        (active, _) = cvar
            .wait_timeout(active, Duration::from_millis(80))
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

#[derive(Clone, Debug)]
pub enum Stdin {
    Closed,
    Once(String),
    /// Initial protocol frame. Subsequent frames use the same pipe.
    Live(String),
}

/// The worker owns the write side of a live subprocess. Nonblocking writes let it
/// continue draining stdout even if both OS pipes fill at the same time.
pub struct StdinHandle {
    pipe: Option<ChildStdin>,
    pending: Vec<u8>,
    offset: usize,
    closing: bool,
    wrote_bytes: bool,
    bytes_written: u64,
    receipts: VecDeque<WriteReceipt>,
}

struct WriteReceipt {
    end: u64,
    notify: Box<dyn FnOnce(bool)>,
}

impl StdinHandle {
    fn new(pipe: Option<ChildStdin>) -> Result<Self, String> {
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
            wrote_bytes: false,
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
                        self.wrote_bytes = true;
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

#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub stdin: Stdin,
    pub cwd: PathBuf,
    pub output_file: Option<PathBuf>,
}

pub struct ExecOutcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub cancelled: bool,
    pub stderr_tail: String,
    pub duration_ms: u64,
    pub stdin_error: Option<String>,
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
    run_supervised_until(
        spec,
        total_timeout,
        idle_timeout,
        move || cancel.load(Ordering::Acquire),
        on_line,
    )
}

pub(crate) fn run_supervised_until<F>(
    spec: &CommandSpec,
    total_timeout: Duration,
    idle_timeout: Duration,
    cancelled: impl Fn() -> bool + Send + 'static,
    mut on_line: F,
) -> Result<ExecOutcome, String>
where
    F: FnMut(&str, bool),
{
    run_supervised_live(
        spec,
        Some(total_timeout),
        idle_timeout,
        cancelled,
        |line, input| {
            if let Some((line, truncated)) = line {
                on_line(line, truncated);
            }
            input.close();
            Ok(())
        },
    )
}

pub(crate) fn run_supervised_live(
    spec: &CommandSpec,
    total_timeout: Option<Duration>,
    idle_timeout: Duration,
    cancelled: impl Fn() -> bool + Send + 'static,
    mut on_event: impl FnMut(Option<(&str, bool)>, &mut StdinHandle) -> Result<(), String>,
) -> Result<ExecOutcome, String> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(match spec.stdin {
            Stdin::Closed => Stdio::null(),
            _ => Stdio::piped(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    for k in &spec.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.envs {
        cmd.env(k, v);
    }

    let start = Instant::now();
    let Some(_permit) = acquire_job_permit_until(|| {
        cancelled() || total_timeout.is_some_and(|limit| start.elapsed() >= limit)
    }) else {
        let was_cancelled = cancelled();
        return Ok(ExecOutcome {
            exit_code: -1,
            timed_out: !was_cancelled,
            idle_timed_out: false,
            cancelled: was_cancelled,
            stderr_tail: String::new(),
            duration_ms: start.elapsed().as_millis() as u64,
            stdin_error: None,
        });
    };
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", spec.program.display()))?;
    let pgid = child.id() as i32;

    let stdin_handle = if let Stdin::Once(payload) = &spec.stdin {
        let mut sin = child.stdin.take().expect("piped stdin");
        let payload = payload.clone();
        Some(
            thread::Builder::new()
                .name("ext-stdin".into())
                .stack_size(SMALL_STACK)
                .spawn(move || -> Result<(), String> {
                    sin.write_all(payload.as_bytes())
                        .and_then(|_| sin.flush())
                        .map_err(|e| format!("writing child stdin: {e}"))
                    // Dropping `sin` immediately closes pipe EOF so CLI starts working.
                })
                .map_err(|e| format!("stdin thread error: {e}"))?,
        )
    } else {
        None
    };

    let cleanup = Arc::new(Once::new());
    let timed_out = Arc::new(AtomicBool::new(false));
    let idle_timed_out = Arc::new(AtomicBool::new(false));
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let last_activity_ms = Arc::new(AtomicU64::new(start.elapsed().as_millis() as u64));

    // Drain stderr continuously to prevent pipe buffer deadlock.
    let stderr_pipe = child.stderr.take().ok_or("missing child stderr")?;
    let act_err = Arc::clone(&last_activity_ms);
    let stderr_handle = thread::Builder::new()
        .name("ext-stderr".into())
        .stack_size(SMALL_STACK)
        .spawn(move || {
            let mut reader = BufReader::with_capacity(4096, stderr_pipe);
            let mut scratch = Vec::with_capacity(1024);
            let mut tail = TailBuffer::new(STDERR_CAP);
            while let Ok(Some((line, _))) = read_bounded_line(&mut reader, &mut scratch, 8192) {
                act_err.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                tail.push_line(&line);
            }
            tail.as_str().to_string()
        })
        .map_err(|e| format!("stderr thread error: {e}"))?;

    // Watchdog thread enforcing cancel, total_timeout, and idle_timeout.
    let wd_cleanup = Arc::clone(&cleanup);
    let to_wd = Arc::clone(&timed_out);
    let idle_wd = Arc::clone(&idle_timed_out);
    let can_wd = Arc::clone(&was_cancelled);
    let act_wd = Arc::clone(&last_activity_ms);
    let watchdog = thread::Builder::new()
        .name("ext-watchdog".into())
        .stack_size(SMALL_STACK)
        .spawn(move || {
            let total_ms = total_timeout.map(|d| d.as_millis() as u64);
            let idle_ms = idle_timeout.as_millis() as u64;
            while !wd_cleanup.is_completed() {
                thread::sleep(Duration::from_millis(80));
                if wd_cleanup.is_completed() {
                    break;
                }
                let elapsed = start.elapsed().as_millis() as u64;
                let last_act = act_wd.load(Ordering::Relaxed);
                let reason = if cancelled() {
                    &can_wd
                } else if total_ms.is_some_and(|limit| elapsed >= limit) {
                    &to_wd
                } else if idle_ms > 0 && elapsed.saturating_sub(last_act) >= idle_ms {
                    &idle_wd
                } else {
                    continue;
                };
                wd_cleanup.call_once(|| {
                    reason.store(true, Ordering::Release);
                    terminate_process_group(pgid);
                });
                break;
            }
        })
        .map_err(|e| format!("watchdog thread error: {e}"))?;

    // One-shot CLIs can read stdout directly. Interactive protocols also need
    // wakeups to deliver queued instructions while the child is silent.
    let stdout_pipe = child.stdout.take().ok_or("missing child stdout")?;
    let input_pipe = child.stdin.take();
    let io_result = (|| {
        let mut input = StdinHandle::new(input_pipe)?;
        let mut tick = |line: Option<(&str, bool)>, input: &mut StdinHandle| {
            let result = on_event(line, input);
            if std::mem::take(&mut input.wrote_bytes) || line.is_some() {
                last_activity_ms.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            result
        };
        if let Stdin::Live(initial) = &spec.stdin {
            input.send(initial)?;
            return read_live(stdout_pipe, input, tick);
        }
        let mut reader = BufReader::with_capacity(8192, stdout_pipe);
        let mut scratch = Vec::with_capacity(4096);
        while let Some((line, trunc)) = read_bounded_line(&mut reader, &mut scratch, MAX_LINE_BYTES)
            .map_err(|e| format!("reading child stdout: {e}"))?
        {
            tick(Some((&line, trunc)), &mut input)?;
        }
        Ok(())
    })();
    if io_result.is_err() {
        // A rejected frame or broken protocol must release the child and the job slot.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }

    let status = child.wait();
    // The leader can exit while grandchildren still own the output pipes.
    cleanup.call_once(|| terminate_process_group(pgid));
    let _ = watchdog.join();
    let stderr_tail = stderr_handle.join().unwrap_or_default();
    let stdin_error = stdin_handle.and_then(|h| match h.join() {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(_) => Some("stdin writer panicked".to_string()),
    });
    let status = status.map_err(|e| format!("wait error: {e}"))?;
    let terminated = was_cancelled.load(Ordering::Acquire)
        || timed_out.load(Ordering::Acquire)
        || idle_timed_out.load(Ordering::Acquire);
    if !terminated {
        io_result?;
    }

    Ok(ExecOutcome {
        exit_code: status.code().unwrap_or(-1),
        timed_out: timed_out.load(Ordering::Acquire),
        idle_timed_out: idle_timed_out.load(Ordering::Acquire),
        cancelled: was_cancelled.load(Ordering::Acquire),
        stderr_tail,
        duration_ms: start.elapsed().as_millis() as u64,
        stdin_error: if terminated { None } else { stdin_error },
    })
}

fn read_live(
    stdout: ChildStdout,
    mut input: StdinHandle,
    mut tick: impl FnMut(Option<(&str, bool)>, &mut StdinHandle) -> Result<(), String>,
) -> Result<(), String> {
    let (write, read) = mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("ext-stdout".into())
        .stack_size(SMALL_STACK)
        .spawn(move || -> io::Result<()> {
            let mut stdout = BufReader::with_capacity(8192, stdout);
            let mut scratch = Vec::with_capacity(4096);
            while let Some(line) = read_bounded_line(&mut stdout, &mut scratch, MAX_LINE_BYTES)? {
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

fn terminate_process_group(pgid: i32) {
    // SAFETY: process_group(0) created this group with the child's PID.
    if pgid <= 0 || unsafe { libc::kill(-pgid, libc::SIGTERM) } != 0 {
        return;
    }
    let deadline = Instant::now() + PROCESS_GROUP_GRACE;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(80));
        // A signal of zero checks whether any member of the group remains.
        if unsafe { libc::kill(-pgid, 0) } != 0 {
            return;
        }
    }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Isolated Git worktree carrying uncommitted tracked & untracked changes from the main repo.
pub struct WorktreeSession {
    pub repo_root: PathBuf,
    pub worktree_cwd: PathBuf,
    wt_root: PathBuf,
    call_id: String,
}

pub struct WorktreeSummary {
    pub diff_stat: String,
    pub patch_path: Option<PathBuf>,
}

impl WorktreeSession {
    pub fn create(cwd: &Path, call_id: &str) -> Result<Self, String> {
        let root_out = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
        let repo_root = PathBuf::from(root_out.trim());
        let rel_sub = cwd.strip_prefix(&repo_root).unwrap_or(Path::new(""));

        // Snapshot tracked uncommitted modifications without mutating main index or stash stack.
        let stash_oid = run_git(&repo_root, &["stash", "create"]).unwrap_or_default();
        let base_ref = if stash_oid.trim().is_empty() {
            "HEAD".to_string()
        } else {
            stash_oid.trim().to_string()
        };

        let wt_root = artifact_dir()
            .map_err(|e| e.to_string())?
            .join(format!("wt-{call_id}"));
        if wt_root.exists() {
            let _ = fs::remove_dir_all(&wt_root);
        }
        let wt_str = wt_root.to_string_lossy().into_owned();
        run_git(
            &repo_root,
            &["worktree", "add", "--detach", &wt_str, &base_ref],
        )?;

        // Copy up to 50 untracked non-ignored files (< 2 MiB each) so newly added files exist too.
        let mut copied_untracked = false;
        if let Ok(untracked) = run_git(&repo_root, &["ls-files", "--others", "--exclude-standard"])
        {
            for rel in untracked.lines().take(50) {
                let src = repo_root.join(rel);
                if let Ok(meta) = fs::metadata(&src) {
                    if meta.is_file() && meta.len() <= 2 * 1024 * 1024 {
                        let dst = wt_root.join(rel);
                        if let Some(parent) = dst.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if fs::copy(&src, &dst).is_ok() {
                            copied_untracked = true;
                        }
                    }
                }
            }
        }
        // Snapshot pre-existing untracked files on detached HEAD so final patch contains ONLY worker edits.
        if copied_untracked {
            let _ = run_git(&wt_root, &["add", "-A"]);
            let _ = run_git(
                &wt_root,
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
            );
        }

        let worktree_cwd = wt_root.join(rel_sub);
        Ok(Self {
            repo_root,
            worktree_cwd,
            wt_root,
            call_id: call_id.to_string(),
        })
    }

    /// Export unified diff patch vs original base and remove temporary worktree directory.
    pub fn finalize(self) -> WorktreeSummary {
        let _ = run_git(&self.wt_root, &["add", "-A"]);
        let stat = run_git(&self.wt_root, &["diff", "--cached", "--stat"])
            .unwrap_or_default()
            .trim()
            .to_string();
        let patch = run_git(&self.wt_root, &["diff", "--cached"]).unwrap_or_default();
        let patch_path = if !patch.trim().is_empty() {
            write_artifact(&format!("{}.patch", self.call_id), &patch)
        } else {
            None
        };
        let wt_str = self.wt_root.to_string_lossy().into_owned();
        let _ = run_git(&self.repo_root, &["worktree", "remove", "--force", &wt_str]);
        let _ = fs::remove_dir_all(&self.wt_root);
        WorktreeSummary {
            diff_stat: stat,
            patch_path,
        }
    }
}

pub fn git_diff_stat(cwd: &Path) -> Option<String> {
    let out = run_git(cwd, &["status", "--short"]).ok()?;
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        let lines: Vec<&str> = trimmed.lines().take(25).collect();
        Some(lines.join("\n"))
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    #[test]
    fn cancellation_escalates_after_group_leader_exits_with_stderr_still_open() {
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "(trap '' TERM; echo ready; exec 1>&-; sleep 4; echo survived >&2) & wait".into(),
            ],
            envs: vec![],
            env_remove: vec![],
            stdin: Stdin::Closed,
            cwd: ".".into(),
            output_file: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = run_supervised(
            &spec,
            Duration::from_secs(8),
            Duration::ZERO,
            cancel.clone(),
            |line, _| {
                if line == "ready" {
                    cancel.store(true, Ordering::Release);
                }
            },
        )
        .unwrap();
        assert!(outcome.cancelled);
        assert!(
            !outcome.stderr_tail.contains("survived"),
            "descendant kept stderr open for {}ms",
            outcome.duration_ms
        );
    }

    #[test]
    fn live_delivery_is_confirmed_only_after_the_complete_frame_is_written() {
        let (write, _unread) = UnixStream::pair().unwrap();
        let mut input = StdinHandle::new(Some(OwnedFd::from(write).into())).unwrap();
        let (send, receive) = mpsc::channel();
        input.send("first\n").unwrap();
        let sent = send.clone();
        input.when_written(move |written| sent.send(written).unwrap());
        assert!(receive.try_recv().unwrap());

        let frame = "x".repeat(8192);
        while input.pending.is_empty() {
            input.send(&frame).unwrap();
        }
        input.when_written(move |written| send.send(written).unwrap());
        assert!(receive.try_recv().is_err());
        drop(input);
        assert!(!receive.try_recv().unwrap());
    }

    #[test]
    fn live_stdin_flushes_all_frames_before_eof_while_child_writes() {
        // Both directions exceed pipe capacity before the child starts reading.
        let initial = "x".repeat(384 * 1024);
        let expected = initial.len() + 5;
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "i=0; while [ $i -lt 5000 ]; do echo filling-stdout-before-reading-stdin; i=$((i+1)); done; wc -c".into()],
            envs: vec![],
            env_remove: vec![],
            stdin: Stdin::Live(initial),
            cwd: ".".into(),
            output_file: None,
        };
        let mut count = None;
        let (notify, receipt) = mpsc::channel();
        let mut sent = false;
        let outcome = run_supervised_live(
            &spec,
            Some(Duration::from_secs(5)),
            Duration::from_secs(5),
            || false,
            |line, input| {
                if !sent {
                    input.send("tail\n")?;
                    let notify = notify.clone();
                    input.when_written(move |written| notify.send(written).unwrap());
                    input.close();
                    sent = true;
                }
                if let Some((line, _)) = line {
                    if let Ok(bytes) = line.trim().parse::<usize>() {
                        count = Some(bytes);
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(count, Some(expected));
        assert!(receipt.try_recv().unwrap());
    }

    #[test]
    fn expiry_and_cancellation_while_waiting_for_a_slot_skip_spawn() {
        let permits: Vec<_> = (0..job_limiter().2).map(|_| acquire_job_permit()).collect();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let (checked, waiting) = mpsc::sync_channel(1);
        let (send, receive) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        let spec = CommandSpec {
            program: PathBuf::new(), // Any attempted spawn would fail.
            args: vec![],
            envs: vec![],
            env_remove: vec![],
            stdin: Stdin::Closed,
            cwd: ".".into(),
            output_file: None,
        };
        let worker = thread::spawn(move || {
            let result = run_supervised_until(
                &spec,
                timeout,
                timeout,
                move || {
                    let cancelled = flag.load(Ordering::Acquire);
                    let _ = checked.try_send(());
                    cancelled
                },
                |_, _| {},
            );
            let _ = send.send(result);
            let expired = run_supervised_until(
                &spec,
                Duration::from_millis(20),
                timeout,
                || false,
                |_, _| {},
            );
            let _ = send.send(expired);
        });
        waiting.recv_timeout(timeout).unwrap();
        cancel.store(true, Ordering::Release);
        assert!(receive.recv_timeout(timeout).unwrap().unwrap().cancelled);
        let expired = receive.recv_timeout(timeout).unwrap().unwrap();
        assert!(expired.timed_out && !expired.cancelled);
        drop(permits);
        worker.join().unwrap();
    }
}
