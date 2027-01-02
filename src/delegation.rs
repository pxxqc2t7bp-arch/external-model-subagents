//! A multi-round, parent-bound channel. The worker supplies a task only.
//! Routing, directory, deadline, depth and parent identity live in the host.
#[cfg(unix)]
use crate::{
    harness::ChildDispatchOutcome, runs::RunHandle, sandbox::CommandSpec, usage::CallMetrics,
};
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
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
const CHANNEL: &str = "EXT_MODELS_CHILD_CHANNEL";
#[cfg(unix)]
const BIN: &str = "EXT_MODELS_CHILD_BIN";
#[cfg(unix)]
const MAX: usize = 65536;
fn setting(key: &str, default: usize, max: usize) -> usize {
    env::var(key)
        .ok()
        .map_or(default, |v| v.parse::<usize>().unwrap_or(0).min(max))
}
fn nodes() -> usize {
    setting("EXT_MODELS_TREE_NODES", 256, 4096)
}
pub(crate) const MAX_LEAF_MCPS: usize = 8;

pub(crate) fn is_delegatable_harness(name: &str) -> bool {
    matches!(name, "codex" | "claude" | "freehand")
}

pub(crate) fn is_valid_leaf_mcp_syntax(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.contains(char::is_control)
}

pub(crate) fn is_forbidden_leaf_mcp(name: &str) -> bool {
    name.eq_ignore_ascii_case("ext-models-mcp") || name.eq_ignore_ascii_case("hub")
}

pub(crate) fn ephemeral_keep_session(harness: Option<&str>) -> bool {
    !matches!(harness, Some("codex" | "claude"))
}

pub(crate) fn rounds() -> usize {
    setting("EXT_MODELS_MAX_BATCHES", 4, 64)
}

#[cfg(unix)]
mod budget {
    use super::*;
    use std::{collections::HashMap, sync::LazyLock};
    pub(super) type Shared = Arc<Mutex<Usage>>;
    static TREES: LazyLock<Mutex<HashMap<String, Shared>>> = LazyLock::new(Default::default);
    #[derive(Default)]
    pub(super) struct Usage {
        pub starts: usize,
        tokens: u64,
        cost: f64,
        unknown: bool,
    }
    pub(super) fn bind(key: &str, root: bool) -> io::Result<Shared> {
        let mut map = TREES.lock().unwrap();
        if let Some(tree) = map.get(key) {
            // Batches reserve their children before starting them. Only retries need another slot.
            if root {
                tree.lock().unwrap().reserve(1).map_err(io::Error::other)?;
            }
            return Ok(Arc::clone(tree));
        }
        let tree = Arc::new(Mutex::new(Usage {
            starts: 1,
            ..Default::default()
        }));
        map.insert(key.into(), Arc::clone(&tree));
        Ok(tree)
    }
    pub(super) fn unbind(id: &str) {
        TREES.lock().unwrap().remove(id);
    }
    pub(super) fn record(key: &str, u: &crate::usage::RawUsage) {
        let Some(tree) = TREES.lock().unwrap().get(key).cloned() else {
            return;
        };
        let mut used = tree.lock().unwrap();
        used.tokens = used.tokens.saturating_add(
            u.total_tokens
                .max(u.input_tokens.saturating_add(u.output_tokens)),
        );
        if let Some(cost) = u.cost_usd.filter(|x| x.is_finite() && *x >= 0.0) {
            used.cost += cost;
        } else {
            used.unknown = true;
        }
    }
    impl Usage {
        pub(super) fn reserve(&mut self, count: usize) -> Result<(), &'static str> {
            if self.starts + count > nodes() {
                return Err("tree node limit");
            }
            if self.tokens >= setting("EXT_MODELS_TREE_TOKENS", usize::MAX, usize::MAX) as u64 {
                return Err("tree token limit");
            }
            if let Ok(v) = env::var("EXT_MODELS_TREE_USD") {
                let cap = v.parse::<f64>().unwrap_or(0.0);
                if self.unknown || !cap.is_finite() || self.cost >= cap {
                    return Err("tree cost limit or unavailable cost");
                }
            }
            self.starts += count;
            Ok(())
        }
    }
}
#[cfg(unix)]
pub(crate) struct TreeScope(pub(crate) String);

#[cfg(unix)]
impl Drop for TreeScope {
    fn drop(&mut self) {
        budget::unbind(&self.0);
    }
}

#[cfg(unix)]
fn tree_key(parent: &RunHandle) -> &str {
    parent.fingerprint["tree_root_id"]
        .as_str()
        .unwrap_or(&parent.turn_id)
}

#[cfg(unix)]
pub(crate) fn record(parent: &RunHandle, u: &crate::usage::RawUsage) {
    if parent.fingerprint.get("tree_root_id").is_some()
        || parent.fingerprint["delegate_to"].is_array()
    {
        budget::record(tree_key(parent), u);
    }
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
    map.remove("_delegated_leaf");
    if !cfg!(unix)
        || AUTO.get() != Some(&true)
        || env::var("EXT_MODELS_DELEGATION").as_deref() == Ok("off")
        || args.get("native_reader").is_some()
        || args.get("delegate_to").is_some()
        || args.get("leaf_mcps").is_some()
        || args["capabilities"] != "code"
        || !fresh_plan(args)
        || args.get("scope_mode").is_some()
        || args["handoff_include_patch"] == true
        || !matches!(args["harness"].as_str(), Some("freehand" | "claude"))
    {
        return;
    }
    let bins = crate::harness::discovery::bins();
    let mut next = args["harness"].as_str().unwrap();
    let mut route = Vec::new();
    for _ in 0..32 {
        next = match (next, bins.claude.is_some(), bins.freehand.is_some()) {
            ("claude", _, true) | (_, false, true) => "freehand",
            (_, true, _) => "claude",
            _ => break,
        };
        route.push(Value::String(next.into()));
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

pub(crate) fn width() -> usize {
    setting("EXT_MODELS_FANOUT", 8, 64)
}

fn fresh_plan(args: &Value) -> bool {
    args["mode"] == "plan"
        && args["keep_session"] != false
        && args["worktree"] != true
        && ["budget", "verify_profile", "allowed_paths", "handoff_from"]
            .iter()
            .all(|k| args.get(k).is_none())
}

pub(crate) fn validate(args: &Value) -> Result<(), String> {
    if let Some(mcps) = args.get("leaf_mcps") {
        if args.get("delegate_to").is_none() {
            return Err("leaf_mcps requires delegate_to".into());
        }
        let names = mcps.as_array().ok_or("leaf_mcps must be a string array")?;
        if names.len() > MAX_LEAF_MCPS
            || !names.iter().all(|v| {
                v.as_str()
                    .is_some_and(|n| is_valid_leaf_mcp_syntax(n) && !is_forbidden_leaf_mcp(n))
            })
        {
            return Err("leaf_mcps accepts up to 8 nonempty server names without outer whitespace or control characters, excluding ext-models-mcp and hub".into());
        }
    }
    if args.get("native_reader").is_some_and(|v| !v.is_boolean()) {
        return Err("native_reader must be boolean".into());
    }
    let native = args["native_reader"] == true;
    if native
        && (args["harness"] != "claude" || args.get("delegate_to").is_some() || !fresh_plan(args))
    {
        return Err("native_reader requires a fresh Claude plan without a delegated route".into());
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
        .map_or(Ok(8), |n| n.parse::<usize>())
        .map_err(|_| "invalid depth limit")?;
    let inherited = env::var("EXT_MODELS_NESTED_DEPTH")
        .map_or(Ok(0), |n| n.parse::<usize>())
        .map_err(|_| "invalid nested depth")?;
    let limit = limit.saturating_sub(inherited);

    if !cfg!(unix)
        || steps.is_empty()
        || steps.len() > limit.min(32)
        || steps.len() >= nodes()
        || rounds() == 0
        || width() == 0
        || !steps
            .iter()
            .chain(std::iter::once(&args["harness"]))
            .all(|v| v.as_str().is_some_and(is_delegatable_harness))
    {
        return Err(
            "delegate_to requires 1–32 Codex/Claude/Freehand hops within depth and job limits on Unix"
                .into(),
        );
    }
    if !matches!(args["mode"].as_str(), Some("plan" | "write"))
        || args["capabilities"] != "code"
        || [
            "targets",
            "swarm",
            "mcps",
            "review_base",
            "session_id",
            "resume",
        ]
        .iter()
        .any(|k| args.get(k).is_some())
    {
        return Err("delegation requires a single fresh plan or write task with capabilities=code and no parent mcps or review_base".into());
    }
    Ok(())
}

#[cfg(unix)]
fn child_args(parent: &Value) -> Value {
    let route = parent["delegate_to"].as_array().unwrap();
    let rest = &route[1..];
    let is_leaf = rest.is_empty();
    let child_harness = route[0].as_str().unwrap_or("claude");
    let child_keep_session = ephemeral_keep_session(Some(child_harness));
    let mut args = json!({
        "mode":"plan", "capabilities":"code", "worktree":false, "max_auto_resumes":0,
        "harness":child_harness, "keep_session":child_keep_session, "_delegated_leaf":is_leaf
    });
    if !is_leaf {
        args["delegate_to"] = Value::Array(rest.to_vec());
    }
    if let Some(names) = parent["leaf_mcps"]
        .as_array()
        .filter(|names| !is_leaf || !names.is_empty())
    {
        args[if is_leaf { "mcps" } else { "leaf_mcps" }] = Value::Array(names.clone());
    }
    args
}

#[cfg(unix)]
fn child_reply(
    outcome: ChildDispatchOutcome,
    collected: &Mutex<Vec<CallMetrics>>,
    per_child_max_chars: usize,
) -> (bool, String) {
    let summary = crate::swarm::distill::distill_leaf_output(
        (!outcome.call_id.is_empty()).then_some(outcome.call_id.as_str()),
        outcome.artifact_path.as_deref(),
        &outcome.raw_body,
        per_child_max_chars,
    );
    if !outcome.call_id.is_empty() {
        let mut metrics = collected.lock().unwrap();
        metrics.push(outcome.metrics);
        metrics.extend(outcome.child_metrics);
    }
    (outcome.failed, summary)
}

#[cfg(unix)]
pub(crate) struct Lease {
    stop: Arc<AtomicBool>,
    path: PathBuf,
    server: Option<thread::JoinHandle<()>>,
}
#[cfg(unix)]
impl Drop for Lease {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(server) = self.server.take() {
            if let Err(panic) = server.join() {
                crate::error::record_worker_panic("delegate-batch", panic.as_ref());
            }
        }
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
    parent_budget: Option<Arc<crate::usage::Budget>>,
    collected_metrics: Arc<Mutex<Vec<CallMetrics>>>,
) -> io::Result<Option<Lease>> {
    let leaf = parent.fingerprint["_delegated_leaf"] == true;
    let native = parent.fingerprint["native_reader"] == true;
    let route = parent.fingerprint["delegate_to"].as_array();
    if parent.harness == "claude" && (leaf || native || (parent.mode == "plan" && route.is_some()))
    {
        let mcps = parent.fingerprint["mcps"]
            .as_array()
            .filter(|names| leaf && !names.is_empty());
        if leaf && mcps.is_none() {
            spec.args.extend(["--tools".into(), "Read".into()]);
            return Ok(None);
        }
        let mode = spec
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .ok_or_else(|| io::Error::other("missing Claude permission mode"))?;
        spec.args[mode + 1] = "dontAsk".into();
        if native {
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
        if let Some(names) = mcps {
            spec.args
                .extend(["--allowedTools", "Read", "Glob", "Grep"].map(String::from));
            spec.args.extend(
                names
                    .iter()
                    .map(|name| format!("mcp__{}", name.as_str().unwrap())),
            );
        }
    }
    if leaf || route.is_none() {
        return Ok(None);
    }
    let mut seed = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
    let path = PathBuf::from(format!("/tmp/ems-{:032x}", u128::from_le_bytes(seed)));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut lease = Lease {
        stop: stop.clone(),
        server: None,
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
    let parent = parent.clone();
    let cwd = spec.cwd.clone();
    let end = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(180));
    let tree = budget::bind(
        tree_key(&parent),
        parent.fingerprint.get("tree_root_id").is_none(),
    )?;
    let key = socket.to_string_lossy().into_owned();
    let serve = move || {
        let mut batches = 0;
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
            if stopped() {
                break;
            }
            let rejection = if count == 0
                || count > width()
                || tasks.iter().any(|t| t.trim().is_empty() || t.len() > 8192)
                || line.len() > MAX
            {
                Some("invalid delegation batch or fanout exceeded")
            } else if crate::alloc_cap::is_near_soft_limit() {
                Some("server heap pressure, batch not started")
            } else if batches >= rounds() {
                Some("batch limit")
            } else if !crate::sandbox::scheduler::park(&key) {
                Some("no spare child process capacity")
            } else {
                let rejected = tree.lock().unwrap().reserve(count).err();
                if rejected.is_some() && !crate::sandbox::scheduler::resume(&key, stopped) {
                    break;
                }
                rejected
            };
            if let Some(reason) = rejection {
                let _ = writeln!(stream, "{}", json!({"failed":true,"text":reason}));
                continue;
            }
            batches += 1;
            let per_child_max_chars = (8192 / count).clamp(800, 2400);
            let child_stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::channel();
            let mut results = vec![(true, "Child unavailable".to_string()); count];
            for (index, task) in tasks.into_iter().enumerate() {
                let remaining = end.saturating_duration_since(Instant::now());
                let mut args = child_args(&parent.fingerprint);
                args["prompt"] = task.into();
                args["cwd"] = json!(cwd);
                args["timeout_ms"] = (remaining.as_millis().max(1) as u64).into();
                args["parent_call_id"] = json!(parent.call_id);
                args["tree_root_id"] = tree_key(&parent).into();
                args["max_chars"] = (8192 / count).clamp(800, 4096).into();
                let admission = match crate::mcp_server::admit_child(&args) {
                    Ok(guard) => guard,
                    Err(e) => {
                        results[index].1 = e;
                        continue;
                    }
                };
                let flag = child_stop.clone();
                let sender = tx.clone();
                let budget = parent_budget.clone();
                let collected = Arc::clone(&collected_metrics);
                if let Err(e) = thread::Builder::new()
                    .name("delegated-worker".into())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let _guard = admission;
                        let outcome =
                            crate::harness::execute_delegated_child(&args, flag, budget, Some(end));
                        let reply = child_reply(outcome, &collected, per_child_max_chars);
                        drop(sender.send((index, reply)));
                    })
                {
                    results[index].1 = e.to_string();
                }
            }
            drop(tx);
            while !stopped() {
                match rx.recv_timeout(Duration::from_millis(75)) {
                    Ok((i, result)) => results[i] = result,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                }
            }
            child_stop.store(true, Ordering::Release);
            // Wait for cancelled workers to finish recording usage before returning to the parent.
            for _ in rx {}
            if !crate::sandbox::scheduler::resume(&key, stopped) {
                break;
            }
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
            if writeln!(stream, "{}", json!({"failed":failed,"text":text})).is_err() {
                break;
            }
        }
    };
    lease.server = Some(
        thread::Builder::new()
            .name("delegate-batch".into())
            .stack_size(256 * 1024)
            .spawn(serve)?,
    );
    Ok(Some(lease))
}

#[cfg(unix)]
fn invoke(prompts: &[String]) -> io::Result<Value> {
    let line = serde_json::to_string(prompts)?;
    if prompts.is_empty() || prompts.iter().any(|p| p.trim().is_empty()) || line.len() >= MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid child task",
        ));
    }
    let path = env::var_os(CHANNEL).ok_or_else(|| io::Error::other("no active delegation"))?;
    let mut s = UnixStream::connect(path)?;
    writeln!(s, "{line}")?;
    let mut line = String::new();
    BufReader::new(s).take(2097152).read_line(&mut line)?;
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
                json!({"tools":[{"name":"delegate","description":"Delegate a batch. Send one task string or an array of parallel read-only tasks.","inputSchema":{"type":"object","properties":{"prompt":{"oneOf":[{"type":"string","maxLength":8192},{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":width()}]}},"required":["prompt"],"additionalProperties":false}}]})
            }
            Some("tools/call") if r["params"]["name"] == "delegate" => {
                let input = &r["params"]["arguments"]["prompt"];
                let prompts: Vec<String> = if let Some(single) = input.as_str() {
                    vec![single.to_owned()]
                } else {
                    input
                        .as_array()
                        .and_then(|arr| arr.iter().map(|v| v.as_str().map(str::to_owned)).collect())
                        .unwrap_or_default()
                };
                let v = invoke(&prompts).unwrap_or_else(|e|{
                    let message=if e.kind()==io::ErrorKind::InvalidInput{
                        "Set prompt to a nonempty string or an array of nonempty strings, not objects."
                    }else{"Delegation channel unavailable or expired"};
                    json!({"failed":true,"text":message})
                });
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn parent() -> Value {
        json!({"harness":"codex", "mode":"write", "capabilities":"code", "worktree":true,
            "delegate_to":["codex"], "leaf_mcps":["search"], "keep_session":false})
    }

    #[test]
    fn write_parent_can_delegate_from_worktree() {
        let mut args = parent();
        validate(&args).unwrap();
        args["leaf_mcps"] = json!([]);
        validate(&args).unwrap();
        args["mode"] = json!("full");
        assert!(validate(&args).is_err());
    }

    #[test]
    fn leaf_mcps_require_an_explicit_route() {
        let args = json!({"leaf_mcps":[]});
        assert_eq!(
            validate(&args).unwrap_err(),
            "leaf_mcps requires delegate_to"
        );
    }

    #[test]
    fn reject_recursive_or_invalid_leaf_mcps() {
        let mut args = parent();
        for names in [
            json!(["ext-models-mcp"]),
            json!(["HUB"]),
            json!(["Ext-Models-MCP"]),
            json!([""]),
            json!([" search"]),
            json!(["a\nb"]),
            json!([1]),
            json!("search"),
            json!(vec!["search"; 9]),
        ] {
            args["leaf_mcps"] = names;
            assert!(validate(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn only_final_children_mount_mcps() {
        let mut root = parent();
        root["delegate_to"] = json!(["codex", "claude"]);
        let child = child_args(&root);
        assert_eq!(child["delegate_to"], json!(["claude"]));
        assert!(child.get("mcps").is_none());
        let leaf = child_args(&child);
        assert_eq!(leaf["mcps"], root["leaf_mcps"]);
        assert!(leaf.get("delegate_to").is_none() && leaf.get("leaf_mcps").is_none());
        for args in [&child, &leaf] {
            assert_eq!(args["mode"], "plan");
            assert_eq!(args["capabilities"], "code");
            assert_eq!(args["worktree"], false);
            assert_eq!(args["keep_session"], false);
        }
        let freehand = child_args(&json!({"delegate_to":["freehand"], "leaf_mcps":[]}));
        assert_eq!(freehand["keep_session"], true);
        assert!(freehand.get("mcps").is_none());
    }

    #[test]
    fn middle_summary_and_descendant_usage_survive_the_reply_limit() {
        let padding = "x".repeat(50_000);
        let collected = Mutex::new(Vec::new());
        let mut outcome = ChildDispatchOutcome {
            failed: false,
            call_id: "leaf".into(),
            artifact_path: Some("/tmp/leaf.txt".into()),
            raw_body: format!("{padding}\nLEAF_SUMMARY: selector is #submit\n{padding}"),
            metrics: CallMetrics::default(),
            child_metrics: vec![CallMetrics::default()],
        };
        outcome.metrics.usage.total_tokens = 13;
        outcome.child_metrics[0].usage.total_tokens = 21;
        let (failed, reply) = child_reply(outcome, &collected, 800);
        assert!(!failed);
        let (header, body) = reply.split_once('\n').unwrap();
        assert_eq!(header, "[leaf_id=leaf | artifact=/tmp/leaf.txt]");
        assert_eq!(body.lines().next(), Some("selector is #submit"));
        assert!(
            body.chars().count() <= 800,
            "{} chars",
            body.chars().count()
        );
        let metrics = collected.into_inner().unwrap();
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].usage.total_tokens, 13);
        assert_eq!(metrics[1].usage.total_tokens, 21);
    }

    #[test]
    fn tree_budget_survives_executor_retries_until_scope_ends() {
        let key = "delegation-retry-test";
        let scope = TreeScope(key.into());
        let first = budget::bind(key, true).unwrap();
        first.lock().unwrap().reserve(2).unwrap();
        let batch = budget::bind(key, false).unwrap();
        assert_eq!(batch.lock().unwrap().starts, 3);
        drop(batch);
        drop(first);
        let retry = budget::bind(key, true).unwrap();
        assert_eq!(retry.lock().unwrap().starts, 4);
        drop(scope);
        let _new_scope = TreeScope(key.into());
        assert_eq!(budget::bind(key, true).unwrap().lock().unwrap().starts, 1);
    }
}
