use crate::runs;
pub use crate::turn::pid_alive;
use serde_json::Value;
pub(crate) const THREAD_STACK: usize = 256 * 1024;

fn parse_pid(text: &str) -> Option<u32> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse()
        .ok()
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
}

pub fn parse_call_pid(call_id: &str) -> Option<u32> {
    let (pid, seq) = call_id.strip_prefix('c')?.split_once('_')?;
    if seq.is_empty() || !seq.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    parse_pid(pid)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use crate::{mcp_server::app_tools, stream::artifact_dir};
    use serde_json::json;
    use std::fs::{self, Permissions};
    use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
    use std::os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    };
    use std::path::{Path, PathBuf};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::thread;
    use std::time::Duration;

    const LINE_BYTES: u64 = 64 * 1024;
    const TIMEOUT: Duration = Duration::from_secs(2);
    pub struct ControlGuard {
        path: PathBuf,
        stopped: Arc<AtomicBool>,
    }

    impl Drop for ControlGuard {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            let _ = fs::remove_file(&self.path);
        }
    }

    pub fn start_server() -> io::Result<ControlGuard> {
        let path = artifact_dir()?.join(format!("ctl-{}.sock", std::process::id()));
        match fs::remove_file(&path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => (),
        }
        let listener = UnixListener::bind(&path)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let guard = ControlGuard {
            path,
            stopped: stopped.clone(),
        };
        fs::set_permissions(&guard.path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        thread::Builder::new()
            .stack_size(THREAD_STACK)
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if let Err(error) = handle(stream) {
                                eprintln!("control connection: {error}");
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15))
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;
        Ok(guard)
    }

    fn read_json(stream: &UnixStream) -> io::Result<Value> {
        let mut line = Vec::new();
        BufReader::new(stream)
            .take(LINE_BYTES)
            .read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected JSON line of at most 64 KiB",
            ));
        }
        crate::protocol::read_json(&line)
    }

    fn write_json(stream: &UnixStream, value: &Value) -> io::Result<()> {
        let mut writer = BufWriter::new(stream);
        crate::protocol::write_json(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()
    }

    fn handle(stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let result = read_json(&stream).map_err(|err| err.to_string()).and_then(|req| match req["op"].as_str() {
        Some("list") => Ok(json!({"ok":true, "runs":runs::registry().list().iter().map(|run| summary(run)).collect::<Vec<_>>()})),
        Some("steer") => app_tools::steer(&req),
        Some("cancel") => app_tools::cancel(&req),
        _ => Err("unknown control operation".into()),
    });
        write_json(
            &stream,
            &result.unwrap_or_else(|reason| json!({"ok":false, "reason":reason})),
        )
    }

    fn exchange(path: &Path, req: &Value) -> io::Result<Value> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        write_json(&stream, req)?;
        read_json(&stream)
    }

    pub fn list_active_runs() -> Vec<Value> {
        let mut runs = Vec::new();
        let Ok(entries) = artifact_dir().and_then(fs::read_dir) else {
            return runs;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|name| name.strip_prefix("ctl-")?.strip_suffix(".sock"))
                .and_then(parse_pid)
            else {
                continue;
            };
            match exchange(&entry.path(), &json!({"op":"list"})) {
                Ok(mut response) => {
                    if let Some(batch) = response["runs"].as_array_mut() {
                        runs.append(batch);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused && !pid_alive(pid) => {
                    let _ = fs::remove_file(entry.path());
                }
                _ => (),
            }
        }
        runs
    }

    pub fn forward_control(call_id: &str, req: &Value) -> Result<Value, String> {
        let pid = parse_call_pid(call_id).ok_or("call ID has no owner PID")?;
        artifact_dir()
            .and_then(|dir| exchange(&dir.join(format!("ctl-{pid}.sock")), req))
            .map_err(|err| err.to_string())
    }
}
#[cfg(not(unix))]
mod platform {
    use serde_json::Value;
    pub struct ControlGuard;
    pub fn start_server() -> std::io::Result<ControlGuard> {
        Ok(ControlGuard)
    }
    pub fn list_active_runs() -> Vec<Value> {
        Vec::new()
    }
    pub fn forward_control(_: &str, _: &Value) -> Result<Value, String> {
        Err("read-only journal mode".into())
    }
}
pub use platform::*;

pub(crate) fn summary(run: &runs::RunHandle) -> Value {
    let status = *run.status.lock().unwrap_or_else(|err| err.into_inner());
    let (seq, elapsed, duration) = run
        .events
        .as_ref()
        .map(|sink| {
            let journal = sink.journal();
            (journal.seq(), journal.last_event_ms, journal.duration_ms)
        })
        .unwrap_or_default();
    let steering = run.steering_mode();
    object!("call_id":run.call_id.as_str(), "group_id":run.turn_id.as_str(),"turn_id":run.turn_id.as_str(),"slot":run.slot, "label":run.label.as_str(), "task":run.task.as_str(),
        "harness":run.harness.as_str(), "model":run.model.as_deref(), "mode":run.mode.as_str(),
        "transport": run.transport.lock().unwrap_or_else(|err| err.into_inner()).as_str(), "steering":steering.as_str(),
        "live_interrupt":run.live_interrupt, "status":status.status_str(), "controllable":status == runs::RunStatus::Running,
        "seq":seq, "updated_ms":run.started_epoch_ms + elapsed, "duration_ms":duration)
}

pub(crate) fn find_run(id: &str) -> Option<Value> {
    if let Some(run) = runs::registry().get(id) {
        return Some(summary(&run));
    }
    let mut reply = forward_control(id, &object!("op":"list")).ok()?;
    reply["runs"]
        .as_array_mut()?
        .iter_mut()
        .find(|run| run["call_id"] == id)
        .map(Value::take)
}
