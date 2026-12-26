//! A single-use, parent-bound channel. The worker supplies a task only.
//! Routing, directory, deadline, depth and parent identity live in the host.
use crate::{runs::RunHandle, sandbox::CommandSpec};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::{
    fs::DirBuilderExt,
    net::{UnixListener, UnixStream},
};
use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const CHANNEL: &str = "EXT_MODELS_CHILD_CHANNEL";
const BIN: &str = "EXT_MODELS_CHILD_BIN";
const MAX: usize = 8192;
pub(crate) fn validate(args: &Value) -> Result<(), String> {
    if args.get("native_reader").is_some_and(|v| !v.is_boolean()) {
        return Err("native_reader must be boolean".into());
    }
    let native = args["native_reader"] == true;
    if native && (args["harness"] != "claude" || args.get("delegate_to").is_some()) {
        return Err("native_reader requires Claude without a delegated route".into());
    }
    let native_route = json!(["claude"]);
    let Some(route) = args
        .get("delegate_to")
        .or_else(|| native.then_some(&native_route))
    else {
        return Ok(());
    };
    let steps = route.as_array().ok_or("delegate_to must be an array")?;
    let limit = env::var("EXT_MODELS_MAX_DEPTH")
        .map_or(Ok(2), |n| n.parse::<usize>())
        .map_err(|_| "invalid depth limit")?;
    let inherited = env::var("EXT_MODELS_NESTED_DEPTH")
        .map_or(Ok(0), |n| n.parse::<usize>())
        .map_err(|_| "invalid nested depth")?;
    let limit = limit.saturating_sub(inherited);
    let jobs = env::var("EXT_MODELS_MAX_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(1, 12);
    if !cfg!(unix)
        || steps.is_empty()
        || steps.len() > limit.min(2)
        || steps.len() >= jobs
        || !steps
            .iter()
            .chain(std::iter::once(&args["harness"]))
            .all(|v| matches!(v.as_str(), Some("claude" | "freehand")))
    {
        return Err(
            "delegate_to requires 1–2 Claude/Freehand hops within depth and job limits on Unix"
                .into(),
        );
    }
    if args["mode"] != "plan"
        || args["capabilities"] != "code"
        || args["keep_session"] == false
        || args["worktree"] == true
        || [
            "targets",
            "budget",
            "swarm",
            "mcps",
            "review_base",
            "verify_profile",
            "allowed_paths",
            "session_id",
            "resume",
            "handoff_from",
        ]
        .iter()
        .any(|k| args.get(k).is_some())
    {
        return Err("delegation requires a single fresh plan task, capabilities=code, no budget, handoff or worktree".into());
    }
    Ok(())
}

pub(crate) struct Lease {
    stop: Arc<AtomicBool>,
    path: PathBuf,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::fs::remove_file(self.path.join("pipe"));
        let _ = std::fs::remove_dir(&self.path);
    }
}
#[cfg(unix)]
pub(crate) fn attach(
    spec: &mut CommandSpec,
    parent: &Arc<RunHandle>,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> io::Result<Option<Lease>> {
    if parent.harness == "claude" && parent.fingerprint["_delegated_leaf"] == true {
        spec.args.extend(["--tools".into(), "Read".into()]);
        return Ok(None);
    }
    // A dedicated Claude task has no general-purpose command or write tool.
    // Deny all non-allowlisted requests without prompting, including other agents.
    if parent.harness == "claude"
        && (parent.fingerprint["native_reader"] == true
            || parent.fingerprint.get("delegate_to").is_some())
    {
        let mode = spec
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .ok_or_else(|| io::Error::other("missing Claude permission mode"))?;
        spec.args[mode + 1] = "dontAsk".into();
        if parent.fingerprint["native_reader"] == true {
            let agents = json!({"reader":{"description":"Read a local file to answer a read-only request","prompt":"Read only the specified local file. Return the requested information. Do not delegate.","tools":["Read"]}});
            spec.args.extend([
                "--tools".into(),
                "Agent,Read".into(),
                "--agents".into(),
                agents.to_string(),
                "--allowedTools".into(),
                "Agent(reader)".into(),
                "Read".into(),
            ]);
            return Ok(None);
        }
        spec.args.extend(["--tools".into(), "".into()]);
    }
    let Some(route) = parent.fingerprint["delegate_to"].as_array() else {
        return Ok(None);
    };
    let mut seed = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
    let path = PathBuf::from(format!("/tmp/ems-{:032x}", u128::from_le_bytes(seed)));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let lease = Lease {
        stop: stop.clone(),
        path,
    };
    let socket = lease.path.join("pipe");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let exe = env::current_exe()?;
    spec.envs
        .push((CHANNEL.into(), socket.to_string_lossy().into_owned()));
    spec.envs
        .push((BIN.into(), exe.to_string_lossy().into_owned()));
    if parent.harness == "claude" {
        let config = json!({"mcpServers":{"subagents":{"command":exe,"args":["delegate-mcp"]}}});
        spec.args.extend([
            "--mcp-config".into(),
            config.to_string(),
            "--allowedTools".into(),
            "mcp__subagents__delegate".into(),
        ]);
    }
    let route = route.clone();
    let parent = parent.clone();
    let cwd = spec.cwd.clone();
    let end = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(180));
    let serve = move || {
        let stopped = || {
            stop.load(Ordering::Acquire)
                || parent.cancel.load(Ordering::Acquire)
                || crate::sandbox::is_cancelled(&cancel)
                || Instant::now() >= end
        };
        while !stopped() {
            let mut stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(40));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let mut line = String::new();
            if BufReader::new(&stream)
                .take((MAX * 2) as u64)
                .read_line(&mut line)
                .is_err()
            {
                continue;
            }
            let Ok(task) = serde_json::from_str::<String>(&line) else {
                continue;
            };
            if task.trim().is_empty() || task.len() > MAX || stopped() {
                continue;
            }
            let remaining = end.saturating_duration_since(Instant::now());
            let mut args = json!({
                "mode":"plan", "capabilities":"code", "prompt":task, "cwd":cwd,
                "harness":route[0], "timeout_ms":remaining.as_millis().max(1) as u64,
                "_delegated_leaf":route.len()==1, "parent_call_id":parent.call_id,
                "max_chars":4096, "max_auto_resumes":0
            });
            if route.len() > 1 {
                args["delegate_to"] = Value::Array(route[1..].to_vec())
            }
            let child_stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let flag = child_stop.clone();
            let task = thread::Builder::new()
                .name("delegated-worker".into())
                .spawn(move || {
                    let result = match crate::mcp_server::try_admit_dispatch(&args) {
                        Ok(_guard) => crate::harness::execute_dispatch(&args, flag),
                        Err(e) => (true, e),
                    };
                    let _ = tx.send(result);
                });
            if task.is_err() {
                break;
            }
            while !stopped() {
                match rx.recv_timeout(Duration::from_millis(75)) {
                    Ok((failed, text)) => {
                        let text = crate::task_info::redact(&text);
                        let _ = writeln!(stream, "{}", json!({"failed":failed,"text":text}));
                        return;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                }
            }
            child_stop.store(true, Ordering::Release);
            break;
        }
    };
    thread::Builder::new()
        .name("delegate-once".into())
        .spawn(serve)?;
    Ok(Some(lease))
}

#[cfg(unix)]
fn invoke(prompt: &str) -> io::Result<Value> {
    if prompt.trim().is_empty() || prompt.len() > MAX {
        return Err(io::Error::other("invalid child task"));
    }
    let path = env::var_os(CHANNEL).ok_or_else(|| io::Error::other("no active delegation"))?;
    let mut s = UnixStream::connect(path)?;
    writeln!(s, "{}", json!(prompt))?;
    let mut line = String::new();
    BufReader::new(s).take(65536).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}
#[cfg(unix)]
pub fn client(mcp: bool, args: &[String]) -> io::Result<bool> {
    if !mcp {
        let v = invoke(&args.join(" "))?;
        println!("{}", v["text"].as_str().unwrap_or_default());
        return Ok(v["failed"] == false);
    }
    for l in io::stdin().lock().lines() {
        let r: Value = serde_json::from_str(&l?)?;
        let Some(id) = r.get("id") else { continue };
        let result = match r["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"subagents","version":"1"}})
            }
            Some("ping") => json!({}),
            Some("tools/list") => {
                json!({"tools":[{"name":"delegate","description":"Run one pre-authorized read-only child agent in this workspace and wait for its answer.","inputSchema":{"type":"object","properties":{"prompt":{"type":"string","maxLength":MAX}},"required":["prompt"],"additionalProperties":false}}]})
            }
            Some("tools/call") if r["params"]["name"] == "delegate" => {
                let v = invoke(
                    r["params"]["arguments"]["prompt"]
                        .as_str()
                        .unwrap_or_default(),
                )
                .unwrap_or_else(
                    |_| json!({"failed":true,"text":"Delegation unavailable or already used"}),
                );
                json!({"isError":v["failed"],"content":[{"type":"text","text":v["text"]}]})
            }
            _ => {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Not found"}})
                );
                continue;
            }
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
    }
    Ok(true)
}
