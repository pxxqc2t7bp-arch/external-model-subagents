//! A single-use, parent-bound channel. The worker supplies a task only.
//! Routing, directory, deadline, depth and parent identity live in the host.
#[cfg(unix)]
use crate::{runs::RunHandle, sandbox::CommandSpec};
use serde_json::{json, Value};
use std::env;
#[cfg(unix)]
use std::os::unix::{
    fs::DirBuilderExt,
    net::{UnixListener, UnixStream},
};
#[cfg(unix)]
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
const CHANNEL: &str = "EXT_MODELS_CHILD_CHANNEL";
#[cfg(unix)]
const BIN: &str = "EXT_MODELS_CHILD_BIN";
#[cfg(unix)]
const MAX: usize = 8192;
fn job_limit() -> usize {
    env::var("EXT_MODELS_MAX_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(1, 12)
}

static AUTO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub(crate) fn initialize(params: &Value) {
    let caps = &params["capabilities"]["experimental"]["subagentMonitor"];
    let supported = caps["crossProcessDelegation"].as_bool().unwrap_or_else(|| {
        (caps["tracksToCompletion"] == true && caps["collectsResults"] == true)
            || matches!(
                params["clientInfo"]["name"].as_str(),
                Some("claude-code" | "Claude Code" | "freehand" | "codex-mcp-client")
            )
    });
    let _ = AUTO.set(supported);
}

pub(crate) fn configure(args: &mut Value) {
    let map = args.as_object_mut().unwrap();
    map.remove("_child_slots");
    if !cfg!(unix)
        || AUTO.get() != Some(&true)
        || env::var("EXT_MODELS_DELEGATION").as_deref() == Ok("off")
        || args.get("native_reader").is_some()
        || args.get("delegate_to").is_some()
        || args["mode"] != "plan"
        || args["capabilities"] != "code"
        || !matches!(args["harness"].as_str(), Some("freehand" | "claude"))
    {
        return;
    }
    let bins = crate::harness::discovery::bins();
    let mut next = args["harness"].as_str().unwrap().to_string();
    let mut route = Vec::new();
    for _ in 0..6 {
        next = match (
            next.as_str(),
            bins.claude.is_some(),
            bins.freehand.is_some(),
        ) {
            ("claude", _, true) | (_, false, true) => "freehand",
            (_, true, _) => "claude",
            _ => break,
        }
        .into();
        route.push(Value::String(next.clone()));
        args["delegate_to"] = Value::Array(route.clone());
        if validate(args).is_err() {
            route.pop();
            break;
        }
    }
    if route.is_empty() {
        args.as_object_mut().unwrap().remove("delegate_to");
    } else {
        args["delegate_to"] = Value::Array(route);
    }
}

pub(crate) fn width(args: &Value) -> usize {
    let slots = args["_child_slots"]
        .as_u64()
        .map_or(job_limit() - 1, |v| v as usize);
    slots.min(4)
}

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
        .map_or(Ok(6), |n| n.parse::<usize>())
        .map_err(|_| "invalid depth limit")?;
    let inherited = env::var("EXT_MODELS_NESTED_DEPTH")
        .map_or(Ok(0), |n| n.parse::<usize>())
        .map_err(|_| "invalid nested depth")?;
    let limit = limit.saturating_sub(inherited);
    let jobs = job_limit();
    if !cfg!(unix)
        || steps.is_empty()
        || steps.len() > limit.min(6)
        || steps.len() >= jobs
        || !steps
            .iter()
            .chain(std::iter::once(&args["harness"]))
            .all(|v| matches!(v.as_str(), Some("claude" | "freehand")))
    {
        return Err(
            "delegate_to requires 1–6 Claude/Freehand hops within depth and job limits on Unix"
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

#[cfg(unix)]
pub(crate) struct Lease {
    stop: Arc<AtomicBool>,
    path: PathBuf,
}
#[cfg(unix)]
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
        spec.args
            .extend(["--tools".into(), "Read,Glob,Grep".into()]);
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
            let Ok(tasks) = serde_json::from_str::<Vec<String>>(&line) else {
                continue;
            };
            let count = tasks.len();
            if count == 0
                || count > width(&parent.fingerprint)
                || tasks.iter().any(|t| t.trim().is_empty())
                || line.len() > MAX
                || stopped()
            {
                continue;
            }
            let slots = parent.fingerprint["_child_slots"]
                .as_u64()
                .map_or(job_limit() - 1, |v| v as usize);
            let child_stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::channel();
            for (index, task) in tasks.into_iter().enumerate() {
                let allotment = slots / count + usize::from(index < slots % count);
                let rest = &route[1..route.len().min(allotment)];
                let remaining = end.saturating_duration_since(Instant::now());
                let mut args = json!({
                    "mode":"plan","capabilities":"code","prompt":task,"cwd":cwd,
                    "harness":route[0],"timeout_ms":remaining.as_millis().max(1) as u64,
                    "_delegated_leaf":rest.is_empty(),"parent_call_id":parent.call_id,
                    "_child_slots":allotment-1, "max_chars":4096,"max_auto_resumes":0
                });
                if !rest.is_empty() {
                    args["delegate_to"] = Value::Array(rest.to_vec());
                }
                let flag = child_stop.clone();
                let sender = tx.clone();
                let _worker = thread::Builder::new()
                    .name("delegated-worker".into())
                    .spawn(move || {
                        let result = match crate::mcp_server::try_admit_dispatch(&args) {
                            Ok(_guard) => crate::harness::execute_dispatch(&args, flag),
                            Err(e) => (true, e),
                        };
                        let _ = sender.send((index, result));
                    });
            }
            drop(tx);
            let mut results = vec![(true, "Child unavailable".to_string()); count];
            while !stopped() {
                match rx.recv_timeout(Duration::from_millis(75)) {
                    Ok((i, result)) => results[i] = result,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                }
            }
            child_stop.store(true, Ordering::Release);
            let failed = results.iter().any(|r| r.0);
            let text = results
                .into_iter()
                .enumerate()
                .map(|(i, (err, t))| {
                    let safe = crate::task_info::redact(&t);
                    if count == 1 {
                        safe
                    } else {
                        format!(
                            "Child {} [{}]\n{}",
                            i + 1,
                            if err { "failed" } else { "ok" },
                            safe
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let _ = writeln!(stream, "{}", json!({"failed":failed,"text":text}));
            return;
        }
    };
    thread::Builder::new()
        .name("delegate-batch".into())
        .spawn(serve)?;
    Ok(Some(lease))
}

#[cfg(unix)]
fn invoke(prompts: &[String]) -> io::Result<Value> {
    let line = serde_json::to_string(prompts)?;
    if prompts.is_empty() || prompts.iter().any(|p| p.trim().is_empty()) || line.len() >= MAX {
        return Err(io::Error::other("invalid child task"));
    }
    let path = env::var_os(CHANNEL).ok_or_else(|| io::Error::other("no active delegation"))?;
    let mut s = UnixStream::connect(path)?;
    writeln!(s, "{line}")?;
    let mut line = String::new();
    BufReader::new(s).take(262144).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}
#[cfg(unix)]
pub fn client(mcp: bool, args: &[String]) -> io::Result<bool> {
    if !mcp {
        let v = if args.first().is_some_and(|a| a == "--batch") {
            invoke(&args[1..])?
        } else {
            invoke(&[args.join(" ")])?
        };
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
                json!({"tools":[{"name":"delegate","description":"Delegate once. Send one task string or an array of parallel read-only tasks.","inputSchema":{"type":"object","properties":{"prompt":{"oneOf":[{"type":"string","maxLength":MAX},{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":4}]}},"required":["prompt"],"additionalProperties":false}}]})
            }
            Some("tools/call") if r["params"]["name"] == "delegate" => {
                let input = &r["params"]["arguments"]["prompt"];
                let prompts = if let Some(single) = input.as_str() {
                    vec![single.to_string()]
                } else {
                    serde_json::from_value(input.clone()).unwrap_or_default()
                };
                let v = invoke(&prompts).unwrap_or_else(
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
