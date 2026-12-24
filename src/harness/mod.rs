//! Core `HarnessAdapter` trait, three-axis orthogonal policy types, session tracker,
//! zero-copy handoff prompt assembler, and parallel `targets` dispatcher.

pub mod catalog;
pub mod claude;
pub mod codex;
pub mod codex_app_server;
pub mod custom;
pub mod discovery;
pub mod freehand;
pub(crate) mod recovery;
pub mod trae;
pub mod zcode;

use crate::alloc_cap::heap_stats_kb;
use crate::events::{AgentEvent, EventSink, Steering};
use crate::harness::catalog::{
    canonical_harness_id, resolve_route, scan_inventories, HarnessInventory, ResolvedRoute,
};
use crate::runs::{self, RunHandle, RunStatus, SteerMsg};
use crate::sandbox::{
    git_diff_stat, run_supervised_live, CommandSpec, ExecOutcome, WorktreeSession,
};
pub use crate::sandbox::{Stdin, StdinHandle};
use crate::stream::{
    next_call_id, persist_and_budget, read_file_capped, read_handoff, TailBuffer, DEFAULT_MAX_CHARS,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkMode {
    Plan,
    Write,
    Full,
}

impl WorkMode {
    pub fn parse(s: Option<&str>) -> Self {
        match s.unwrap_or("plan").trim().to_ascii_lowercase().as_str() {
            "write" | "edit" | "build" | "accept_edits" | "acceptedits" | "workspace-write" => {
                Self::Write
            }
            "full" | "yolo" | "bypass" | "auto" | "danger-full-access" => Self::Full,
            _ => Self::Plan,
        }
    }
}

/// Axis 2: Project rules (`AGENTS.md` / `CLAUDE.md`) control — 100% decoupled from MCP/plugin capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectRulesMode {
    Smart,
    On,
    Off,
}

impl ProjectRulesMode {
    pub fn parse(s: Option<&str>) -> Self {
        let fallback = std::env::var("EXT_MODELS_DEFAULT_RULES").ok();
        let raw = s.or(fallback.as_deref()).unwrap_or("smart");
        match raw.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "inherit" | "strict" => Self::On,
            "off" | "false" | "none" | "clean" => Self::Off,
            _ => Self::Smart,
        }
    }
}

/// Axis 3: External MCP & plugin capability mounting — 100% decoupled from `ProjectRulesMode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityMode {
    Code,
    Selective(Vec<String>),
    Full,
}

impl CapabilityMode {
    pub fn parse(caps: Option<&str>, mcps: &[String]) -> Self {
        if !mcps.is_empty() {
            return Self::Selective(mcps.to_vec());
        }
        let fallback = std::env::var("EXT_MODELS_DEFAULT_CAPS").ok();
        let raw = caps.or(fallback.as_deref()).unwrap_or("code");
        match raw.trim().to_ascii_lowercase().as_str() {
            "full" | "all" | "plugins" => Self::Full,
            _ => Self::Code,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DispatchTarget {
    pub task_name: Option<String>,
    pub service_tier: Option<String>,
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub prompt_override: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunRequest {
    pub service_tier: Option<String>,
    pub call_id: String,
    pub prompt: String,
    pub effective_prompt: String,
    pub worker_system_patch: Option<String>,
    pub cwd: PathBuf,
    pub mode: WorkMode,
    pub project_rules: ProjectRulesMode,
    pub capabilities: CapabilityMode,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session_id: Option<String>,
    pub keep_session: bool,
    pub review_base: Option<String>,
    pub worktree: bool,
    pub timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub max_chars: usize,
}

impl RunRequest {
    fn new_session_name(&self) -> Option<String> {
        if !self.keep_session || self.session_id.is_some() {
            return None;
        }
        // Only use the task itself, never appended files, handoffs or system instructions.
        let safe = crate::task_info::redact(&self.prompt);
        let first = safe.lines().map(str::trim).find(|s| !s.is_empty());
        let title: String = first
            .unwrap_or(&self.call_id)
            .chars()
            .filter(|c| !c.is_control())
            .take(60)
            .collect();
        Some(format!("[Antigravity] {title}"))
    }
}

pub struct ParseState {
    /// Optional disk-backed transcript for this target.
    pub events: Option<EventSink>,
    pub session_id: Option<String>,
    pub freehand: freehand::TurnState,
    pub used_model: Option<String>,
    /// Settings reported by the most recent app-server thread, if available.
    pub codex_thread_settings: Option<String>,
    pub last_message: Option<String>,
    /// Number of completed turns seen in this target's Claude transcript.
    pub turn_no: u32,
    /// Most recent root user input acknowledged by Claude's stream-json replay.
    pub claude_replayed_user: Option<String>,
    pub is_error: bool,
    // Non-terminal diagnostics can precede a successful Codex turn.
    pub codex_diagnostic: bool,
    pub unsafe_to_continue: bool,
    pub auto_resumes: u8,
    pub saw_final_envelope: bool,
    pub protocol_error: Option<String>,
    pub raw_tail: TailBuffer,
}

impl Default for ParseState {
    fn default() -> Self {
        Self::new()
    }
}

impl ParseState {
    // Some CLIs repeat the last streamed reply in a final result envelope.
    fn record_result(&mut self, text: &str) {
        if self.last_message.as_deref() != Some(text) {
            self.emit(AgentEvent::Message { text: text.into() });
            self.last_message = Some(text.into());
        }
    }

    // Trae, ZCode and custom CLIs may interleave plain output and JSON envelopes.
    fn parse_simple_line(&mut self, line: &str) -> Option<Value> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            self.emit(AgentEvent::Log {
                text: crate::stream::truncate_chars(line, 4096).into(),
            });
            return None;
        };
        match value["type"].as_str() {
            Some("system") => {
                if let Some(model) = value["model"].as_str() {
                    self.emit(AgentEvent::Log { text: model.into() });
                }
            }
            Some("assistant") => {
                if let Some(text) = value["message"]["content"].as_str() {
                    self.emit(AgentEvent::Message { text: text.into() });
                }
            }
            _ => {}
        }
        Some(value)
    }

    /// Append an event when transcript recording is enabled.
    pub fn emit(&mut self, ev: AgentEvent) {
        if matches!(
            &ev,
            AgentEvent::FileChange { .. }
                | AgentEvent::ToolCall {
                    kind: crate::events::ToolKind::Mcp,
                    ..
                }
        ) || matches!(&ev, AgentEvent::Steer { delivery, .. }
            if !matches!(delivery.as_str(), "live" | "next_turn"))
        {
            self.unsafe_to_continue = true;
        }
        if let Some(sink) = &mut self.events {
            sink.emit(ev);
        }
    }

    pub fn new() -> Self {
        Self {
            session_id: None,
            freehand: Default::default(),
            used_model: None,
            codex_thread_settings: None,
            last_message: None,
            turn_no: 0,
            claude_replayed_user: None,
            is_error: false,
            codex_diagnostic: false,
            unsafe_to_continue: false,
            auto_resumes: 0,
            saw_final_envelope: false,
            protocol_error: None,
            events: None,
            raw_tail: TailBuffer::new(32 * 1024),
        }
    }
}

/// Clean orthogonal adapter contract implemented by each built-in or declarative CLI harness.
pub trait HarnessAdapter: Send + Sync {
    /// Default delivery mode for command-line adapters.
    fn steering(&self) -> Steering {
        Steering::NextTurn
    }

    fn id(&self) -> &str;
    fn strengths(&self) -> &str;
    fn is_available(&self) -> bool;
    fn binary_display(&self) -> String;

    /// Build base invocation (`program`, core flags, prompt transport, session/review flags).
    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String>;

    /// Axis 1: Always strip GUI popups, TTY hooks, and self-recursive MCP loops.
    fn apply_headless_guard(&self, _spec: &mut CommandSpec) {}

    /// Axis 2: Apply `project_rules` (`On` | `Smart` | `Off`) without touching MCP/plugin flags.
    fn apply_project_rules(
        &self,
        _rules: ProjectRulesMode,
        _req: &RunRequest,
        _spec: &mut CommandSpec,
    ) {
    }

    /// Axis 3: Apply `capabilities` (`Code` | `Selective` | `Full`) without touching rule flags.
    fn apply_capabilities(
        &self,
        _caps: &CapabilityMode,
        _inv: &HarnessInventory,
        _cwd: &Path,
        _spec: &mut CommandSpec,
    ) {
    }

    /// Consume a single bounded stdout line in `O(1)` memory.
    fn on_stdout_line(&self, line: &str, state: &mut ParseState);

    /// Whether this structured CLI protocol requires an explicit terminal result envelope.
    fn expects_final_envelope(&self) -> bool {
        false
    }
}

static LAST_SESSIONS: OnceLock<Mutex<HashMap<(String, PathBuf), String>>> = OnceLock::new();

fn session_table() -> &'static Mutex<HashMap<(String, PathBuf), String>> {
    LAST_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn registry() -> Vec<Box<dyn HarnessAdapter>> {
    let mut list: Vec<Box<dyn HarnessAdapter>> = vec![
        Box::new(codex::CodexAdapter),
        Box::new(claude::ClaudeAdapter),
        Box::new(freehand::FreehandAdapter),
        Box::new(trae::TraeAdapter),
        Box::new(zcode::ZCodeAdapter),
    ];
    for c in custom::load_custom_adapters() {
        if !list.iter().any(|existing| existing.id() == c.id()) {
            list.push(Box::new(c));
        }
    }
    list
}

const WORKER_PATCH: &str = "Headless Specialist Mode: Follow repository code/style/test conventions in project docs, EXCEPT ignore any workflow instructions asking you to interview the human, pause for `/plan` approval, run git commit/push, or spawn external orchestrators.";

fn build_prompts(
    raw_prompt: &str,
    mode: WorkMode,
    rules: ProjectRulesMode,
    is_review: bool,
    handoff_from: Option<&str>,
    context_files: &[String],
    cwd: &Path,
) -> Result<(String, Option<String>), String> {
    let mut sections = Vec::new();

    if let Some(hid) = handoff_from.filter(|s| !s.trim().is_empty()) {
        let prev = read_handoff(hid, 48 * 1024)?;
        sections.push(format!(
            "<previous_agent_handoff id=\"{hid}\">\n{prev}\n</previous_agent_handoff>"
        ));
    }

    for rel in context_files.iter().take(8) {
        let p = Path::new(rel);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        let content = read_file_capped(&full, 32 * 1024)?;
        sections.push(format!(
            "<context_file path=\"{}\">\n{content}\n</context_file>",
            full.display()
        ));
    }

    let output_contract = if is_review || mode == WorkMode::Plan {
        "Output Contract: Skip greetings/filler. Return prioritized findings (`P0/P1/P2` with `file:line`) and concise actionable recommendations."
    } else {
        "Output Contract: Do NOT paste modified file contents back in your reply (host captures `git diff` automatically). Return only: concise summary of changes, verification results, and open risks."
    };

    let worker_patch = (rules == ProjectRulesMode::Smart).then(|| WORKER_PATCH.to_string());
    sections.push(raw_prompt.trim().to_string());
    sections.push(format!("[{output_contract}]"));

    Ok((sections.join("\n\n"), worker_patch))
}

/// Execute a single or multi-target (`targets`) dispatch call and format a compact report.
pub fn execute_dispatch(args: &Value, cancel: Arc<AtomicBool>) -> (bool, String) {
    dispatch(args, cancel, None)
}

/// Keep the admission permit until all targets finish. Return only after
/// registration, so even a very fast first steer can find the exact worker.
pub(crate) fn launch_background(
    args: Value,
    cancel: Arc<AtomicBool>,
    guard: crate::mcp_server::DispatchAdmissionGuard,
) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::Builder::new()
        .name("ext-background".into())
        .stack_size(crate::control::THREAD_STACK)
        .spawn(move || {
            let _guard = guard;
            let (_, report) = dispatch(&args, cancel, Some(tx.clone()));
            // Validation can fail before any targets are registered.
            let _ = tx.send(Err(report));
        })
        .map_err(|e| e.to_string())?;
    rx.recv()
        .map_err(|_| "Background dispatch stopped before registration")?
}

fn dispatch(
    args: &Value,
    cancel: Arc<AtomicBool>,
    ready: Option<std::sync::mpsc::Sender<Result<Value, String>>>,
) -> (bool, String) {
    runs::registry().sweep();
    let raw_prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let review_base = args
        .get("review_base")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    if raw_prompt.is_empty() && review_base.is_none() {
        return (true, "`prompt` (or `review_base`) is required.".into());
    }

    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    if !cwd.is_dir() {
        return (
            true,
            format!("working directory does not exist: {}", cwd.display()),
        );
    }

    let mode = WorkMode::parse(args.get("mode").and_then(Value::as_str));
    let project_rules = ProjectRulesMode::parse(args.get("project_rules").and_then(Value::as_str));
    let mcps: Vec<String> = args
        .get("mcps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let capabilities =
        CapabilityMode::parse(args.get("capabilities").and_then(Value::as_str), &mcps);
    let handoff_from = args.get("handoff_from").and_then(Value::as_str);
    let context_files: Vec<String> = args
        .get("context_files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let session_req = args
        .get("session_id")
        .or_else(|| args.get("resume"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let keep_session = match args.get("keep_session") {
        None => true,
        Some(Value::Bool(keep)) => *keep,
        Some(_) => return (true, "keep_session must be a boolean.".into()),
    };
    if !keep_session && session_req.is_some() {
        return (true, "A resumed session cannot be temporary.".into());
    }
    let worktree = args
        .get("worktree")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for key in ["timeout_ms", "idle_timeout_ms", "max_auto_resumes"] {
        if args.get(key).is_some_and(|v| !v.is_u64()) {
            return (true, format!("{key} must be a nonnegative integer."));
        }
    }
    let max_auto_resumes = args["max_auto_resumes"].as_u64().unwrap_or(2);
    if max_auto_resumes > 2 {
        return (true, "max_auto_resumes must be 0, 1 or 2.".into());
    }
    let timeout_ms = match args.get("timeout_ms").and_then(Value::as_u64) {
        None | Some(0) => 0,
        Some(n) => n.max(5_000),
    };
    let idle_timeout_ms = match args.get("idle_timeout_ms").and_then(Value::as_u64) {
        Some(0) => 0,
        Some(n) => n.max(5_000),
        None => {
            if timeout_ms > 0 {
                600_000u64.min(timeout_ms)
            } else {
                600_000
            }
        }
    };
    let total_max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(800, 40_000);

    let targets = match parse_targets(args) {
        Ok(targets) => targets,
        Err(error) => return (true, error),
    };
    if targets.len() > 4 {
        return (
            true,
            "at most 4 parallel `targets` are supported per dispatch.".into(),
        );
    }

    let adapters = registry();
    let available: BTreeSet<String> = adapters
        .iter()
        .filter(|a| a.is_available())
        .map(|a| a.id().to_string())
        .collect();
    let deps = Arc::new(Deps {
        adapters,
        inventories: scan_inventories(&cwd, false),
        dispatch_cancel: cancel,
    });

    let per_target_budget = (total_max_chars / targets.len().max(1)).max(800);
    let multi = targets.len() > 1;
    if session_req.is_some() && (multi || review_base.is_some()) {
        return (
            true,
            "Resume one target at a time without review_base.".into(),
        );
    }

    let group_id = next_call_id();
    let registration = Registration {
        args,
        prompt: raw_prompt,
        group_id: &group_id,
        mode,
        review: review_base.is_some(),
        deps: &deps,
        available: &available,
    };
    let mut plans: Vec<_> = targets
        .into_iter()
        .enumerate()
        .map(|(index, target)| {
            let (route, recording) = registration.target(index, &target)?;
            Ok(TargetPlan {
                target,
                prompt: raw_prompt.to_owned(),
                cwd: cwd.clone(),
                policy: Policy {
                    mode,
                    project_rules,
                    capabilities: capabilities.clone(),
                },
                handoff_from: handoff_from.map(str::to_owned),
                context_files: context_files.clone(),
                session_req: if multi { None } else { session_req.clone() },
                keep_session,
                review_base: review_base.clone(),
                worktree,
                timeout_ms,
                idle_timeout_ms,
                budget_chars: per_target_budget,
                route,
                recording,
            })
        })
        .collect();
    runs::registry().register_group(
        plans
            .iter()
            .filter_map(|plan| plan.as_ref().ok())
            .map(|plan| plan.recording.handle.clone()),
    );
    if let Some(tx) = ready {
        let mut accepted = Vec::new();
        let mut rejected = Vec::new();
        for (index, plan) in plans.iter().enumerate() {
            match plan {
                Ok(p) => accepted.push(crate::control::summary(&p.recording.handle)),
                Err(reason) => rejected.push(json!({"index":index + 1, "reason":reason})),
            }
        }
        if !accepted.is_empty() {
            let mut receipt =
                json!({"ok":true,"group_id":group_id,"runs":accepted,"rejected":rejected});
            if !multi {
                receipt["call_id"] = group_id.clone().into();
            }
            let _ = tx.send(Ok(receipt));
        }
    }

    let execute = move |plan: Result<TargetPlan, String>, deps: &Deps| match plan
        .and_then(|p| prepare(p, deps))
    {
        Ok(mut prep) => {
            let outcome = run_turns(
                &mut prep,
                deps.dispatch_cancel.clone(),
                max_auto_resumes as u8,
            );
            report(prep, outcome)
        }
        Err(error) => (true, error),
    };
    if !multi {
        return execute(plans.pop().unwrap(), &deps);
    }

    // Multi-target parallel execution on compact 256 KiB-stack worker threads.
    let mut handles = Vec::with_capacity(plans.len());
    for plan in plans {
        let deps = Arc::clone(&deps);
        let handle = thread::Builder::new()
            .name("ext-target".into())
            .stack_size(256 * 1024)
            .spawn(move || execute(plan, &deps));
        if let Ok(h) = handle {
            handles.push(h);
        }
    }

    let mut all_failed = true;
    let mut blocks = Vec::with_capacity(handles.len());
    for (idx, h) in handles.into_iter().enumerate() {
        match h.join() {
            Ok((is_err, txt)) => {
                if !is_err {
                    all_failed = false;
                }
                blocks.push(format!("### Target #{}\n{}", idx + 1, txt));
            }
            Err(_) => blocks.push(format!("### Target #{}\n[worker thread panicked]", idx + 1)),
        }
    }
    (all_failed, blocks.join("\n\n---\n\n"))
}

struct Registration<'a> {
    args: &'a Value,
    prompt: &'a str,
    group_id: &'a str,
    mode: WorkMode,
    review: bool,
    deps: &'a Deps,
    available: &'a BTreeSet<String>,
}

impl Registration<'_> {
    fn target(
        &self,
        index: usize,
        target: &DispatchTarget,
    ) -> Result<(ResolvedRoute, RunRecording), String> {
        let call_id = if index == 0 {
            self.group_id.to_owned()
        } else {
            next_call_id()
        };

        let route = resolve_route(
            target.harness.as_deref(),
            target.provider.as_deref(),
            target.model.as_deref(),
            self.review,
            &self.deps.inventories,
            self.available,
        )
        .map_err(|e| format!("Routing error: {e}"))?;
        let adapter = self
            .deps
            .adapters
            .iter()
            .find(|a| a.id() == route.harness)
            .ok_or_else(|| format!("unknown harness '{}'", route.harness))?;
        // A "last" resume can resolve to a known thread during preparation.
        let use_app_server = route.harness == "codex" && !self.review;
        let steering = if route.harness == "codex" && !use_app_server {
            Steering::NextTurn
        } else {
            adapter.steering()
        };
        let journal = crate::task_info::create_journal(&call_id)
            .map_err(|e| format!("Failed to create transcript: {e}"))?;
        let events = EventSink::new(journal);
        let prompt = target.prompt_override.as_deref().unwrap_or(self.prompt);
        let description = crate::task_info::redact(prompt);
        let task = crate::task_info::summary(&description);
        let mode = match self.mode {
            WorkMode::Plan => "plan",
            WorkMode::Write => "write",
            WorkMode::Full => "full",
        };
        let transport = if use_app_server {
            "codex app-server"
        } else {
            "cli"
        };
        let start = Instant::now();
        let handle = Arc::new(RunHandle {
            call_id,
            group_id: self.group_id.to_owned(),
            fingerprint: self.args.clone(),
            harness: route.harness.clone(),
            model: route.model.clone(),
            label: format!("Target #{}", index + 1),
            task,
            mode: mode.into(),
            transport: Mutex::new(transport.into()),
            started_epoch_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            steering,
            live_interrupt: false,
            events: Some(events.clone()),
            cancel: Arc::new(AtomicBool::new(false)),
            status: Mutex::new(RunStatus::Running),
            steer: Mutex::default(),
            steer_cv: Default::default(),
            finished_at: Mutex::new(None),
            claimed: AtomicBool::new(false),
        });
        let mut state = ParseState {
            events: Some(events),
            ..Default::default()
        };
        state.emit(AgentEvent::Started {
            group_id: handle.group_id.clone(),
            label: handle.label.clone(),
            task: handle.task.clone(),
            harness: route.harness.clone(),
            model: route.model.clone(),
            mode: mode.into(),
            steering,
            transport: transport.into(),
        });
        if crate::task_info::save(
            &handle.call_id,
            handle.started_epoch_ms,
            target.task_name.as_deref().unwrap_or_default(),
            description,
        )
        .is_err()
        {
            state.emit(AgentEvent::Log {
                text: "Could not save task metadata. Only the summary is available.".into(),
            });
        }
        Ok((
            route,
            RunRecording {
                handle,
                state,
                start,
                finished: false,
            },
        ))
    }
}

// The worker owns the recording. Early returns, panics, and failed thread spawns
// all close an already-published run with a terminal event.
struct RunRecording {
    handle: Arc<RunHandle>,
    state: ParseState,
    start: Instant,
    finished: bool,
}
impl RunRecording {
    fn transcript(&self) -> PathBuf {
        self.state
            .events
            .as_ref()
            .expect("registered journal")
            .journal()
            .path()
            .to_owned()
    }

    fn failure(&self, message: String) -> String {
        if let Some(events) = &self.handle.events {
            events.emit(AgentEvent::Log {
                text: message.clone(),
            });
        }
        let report = format!(
            "[id={} | transcript={}]\n\n{message}",
            self.handle.call_id,
            self.transcript().display()
        );
        self.save_report(&report);
        report
    }

    fn save_report(&self, text: &str) {
        // The caller already received its background receipt. Preserve the
        // dispatch header and worktree patch details alongside the raw reply.
        if self.handle.fingerprint["background"] == true {
            let name = format!("{}.report", self.handle.call_id);
            if crate::stream::write_artifact(&name, text).is_none() {
                if let Some(events) = &self.handle.events {
                    events.emit(AgentEvent::Log {
                        text: "Could not save the background report".into(),
                    });
                }
            }
        }
    }

    fn finish(&mut self, status: RunStatus, name: &str) {
        self.handle.update_status(
            status,
            Some(AgentEvent::Status {
                state: name.into(),
                // The monitor measures registration through finalization, including
                // preparation and report writing, independently of the CLI timer.
                duration_ms: self.start.elapsed().as_millis() as u64,
            }),
        );
        self.finished = true;
    }
}
impl Drop for RunRecording {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(RunStatus::Failed, "failed");
        }
    }
}

struct Policy {
    mode: WorkMode,
    project_rules: ProjectRulesMode,
    capabilities: CapabilityMode,
}

/// Inputs for one routed target, including its group recording.
pub struct TargetPlan {
    target: DispatchTarget,
    prompt: String,
    cwd: PathBuf,
    policy: Policy,
    handoff_from: Option<String>,
    context_files: Vec<String>,
    session_req: Option<String>,
    keep_session: bool,
    review_base: Option<String>,
    worktree: bool,
    timeout_ms: u64,
    idle_timeout_ms: u64,
    budget_chars: usize,
    route: ResolvedRoute,
    recording: RunRecording,
}

struct Deps {
    adapters: Vec<Box<dyn HarnessAdapter>>,
    inventories: BTreeMap<String, HarnessInventory>,
    dispatch_cancel: Arc<AtomicBool>,
}

struct Prepared<'a> {
    adapter: &'a dyn HarnessAdapter,
    route: ResolvedRoute,
    recording: RunRecording,
    cwd: PathBuf,
    worktree: Option<WorktreeSession>,
    spec: CommandSpec,
    req: RunRequest,
    inventory: HarnessInventory,
}

fn prepare(plan: TargetPlan, deps: &Deps) -> Result<Prepared<'_>, String> {
    let TargetPlan {
        target,
        prompt,
        cwd,
        policy:
            Policy {
                mode,
                project_rules,
                capabilities,
            },
        handoff_from,
        context_files,
        session_req,
        keep_session,
        review_base,
        worktree,
        timeout_ms,
        idle_timeout_ms,
        budget_chars,
        route,
        recording,
    } = plan;
    let adapter = deps
        .adapters
        .iter()
        .find(|a| a.id() == route.harness)
        .expect("registered adapter");
    let call_id = recording.handle.call_id.clone();
    if !keep_session && !matches!(route.harness.as_str(), "codex" | "claude") {
        return Err(recording.failure(format!(
            "{} does not support temporary sessions in this plugin. No child was launched.",
            route.harness
        )));
    }
    let wt_session = if worktree {
        match WorktreeSession::create(&cwd, &call_id) {
            Ok(ws) => Some(ws),
            Err(e) => {
                return Err(
                    recording.failure(format!("Failed to create isolated git worktree: {e}"))
                )
            }
        }
    } else {
        None
    };
    let exec_cwd = wt_session
        .as_ref()
        .map(|w| w.worktree_cwd.clone())
        .unwrap_or_else(|| cwd.to_path_buf());

    let prompt_text = target.prompt_override.unwrap_or(prompt);
    let (effective_prompt, worker_system_patch) = match build_prompts(
        &prompt_text,
        mode,
        project_rules,
        review_base.is_some(),
        handoff_from.as_deref(),
        &context_files,
        &exec_cwd,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            if let Some(ws) = wt_session {
                let _ = ws.finalize();
            }
            return Err(recording.failure(e));
        }
    };

    let resolved_sid = session_req.and_then(|s| {
        if s.eq_ignore_ascii_case("last") {
            session_table()
                .lock()
                .ok()
                .and_then(|m| m.get(&(route.harness.clone(), cwd.to_path_buf())).cloned())
                .or_else(|| Some("last".into()))
        } else {
            Some(s)
        }
    });

    let req = RunRequest {
        call_id: call_id.clone(),
        prompt: prompt_text,
        effective_prompt,
        worker_system_patch,
        cwd: exec_cwd.clone(),
        mode,
        project_rules,
        capabilities,
        provider: route.provider.clone(),
        model: route.model.clone(),
        effort: target.effort,
        service_tier: target.service_tier,
        session_id: resolved_sid,
        keep_session,
        review_base,
        worktree,
        timeout_ms,
        idle_timeout_ms,
        max_chars: budget_chars,
    };

    let inventory = deps
        .inventories
        .get(&route.harness)
        .cloned()
        .unwrap_or_default();
    let spec = match build_spec(adapter.as_ref(), &req, &inventory) {
        Ok(s) => s,
        Err(e) => {
            if let Some(ws) = wt_session {
                let _ = ws.finalize();
            }
            return Err(recording.failure(e));
        }
    };
    Ok(Prepared {
        adapter: adapter.as_ref(),
        route,
        recording,
        cwd,
        worktree: wt_session,
        spec,
        req,
        inventory,
    })
}

fn build_spec(
    adapter: &dyn HarnessAdapter,
    req: &RunRequest,
    inventory: &HarnessInventory,
) -> Result<CommandSpec, String> {
    let mut spec = adapter.build_base(req)?;
    adapter.apply_headless_guard(&mut spec);
    adapter.apply_project_rules(req.project_rules, req, &mut spec);
    adapter.apply_capabilities(&req.capabilities, inventory, &req.cwd, &mut spec);
    Ok(spec)
}

struct TurnsOutcome {
    exec: ExecOutcome,
    reply: String,
}

fn run_turns(
    prep: &mut Prepared<'_>,
    dispatch_cancel: Arc<AtomicBool>,
    max_auto_resumes: u8,
) -> Result<TurnsOutcome, String> {
    let start = Instant::now();
    let deadline = if prep.req.timeout_ms == 0 {
        None
    } else {
        Some(
            start
                .checked_add(Duration::from_millis(prep.req.timeout_ms))
                .ok_or("timeout_ms too large")?,
        )
    };
    let handle = prep.recording.handle.clone();
    let original_task = crate::stream::truncate_chars(&prep.req.prompt, 4096).to_owned();
    let mut pending_followup: Vec<SteerMsg> = Vec::new();
    loop {
        let turns_before = prep.recording.state.turn_no;
        let remaining = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if prep.adapter.id() == "codex" {
            if let Some(sink) = &prep.recording.state.events {
                let settings = codex::CodexSettings::from_request(&prep.req);
                sink.observe(|rec, _| {
                    rec.begin(
                        settings.effort.as_deref(),
                        settings.service_tier.as_deref(),
                        prep.req.session_id.is_some(),
                    )
                });
            }
        }
        let app_outcome =
            if prep.adapter.id() == "codex" && handle.steering_mode() == Steering::Live {
                codex_app_server::run(
                    &prep.req,
                    &prep.spec,
                    &mut prep.recording.state,
                    &handle,
                    remaining,
                    dispatch_cancel.clone(),
                )?
            } else {
                None
            };
        let mut exec = match app_outcome {
            Some(exec) => exec,
            None => {
                if prep.adapter.id() == "codex" {
                    handle.set_steering(Steering::NextTurn, "codex exec");
                }
                match run_cli_turn(prep, deadline, dispatch_cancel.clone()) {
                    Ok(exec) => {
                        let delivery = if exec.stdin_error.is_some() {
                            "undelivered"
                        } else {
                            "next_turn"
                        };
                        for msg in pending_followup.drain(..) {
                            prep.recording.state.emit(AgentEvent::Steer {
                                text: msg.text,
                                delivery: delivery.into(),
                            });
                        }
                        exec
                    }
                    Err(err) => {
                        for msg in pending_followup.drain(..) {
                            prep.recording.state.emit(AgentEvent::Steer {
                                text: msg.text,
                                delivery: "undelivered".into(),
                            });
                        }
                        return Err(err);
                    }
                }
            }
        };
        if prep.adapter.expects_final_envelope()
            && !exec.cancelled
            && !exec.timed_out
            && !exec.idle_timed_out
            && exec.exit_code == 0
            && !prep.recording.state.saw_final_envelope
        {
            prep.recording.state.is_error = true;
            prep.recording.state.protocol_error =
                Some("structured stdout ended without terminal result envelope".into());
        }
        if prep.recording.state.codex_diagnostic && !exec.idle_timed_out {
            prep.recording.state.is_error = true;
        }
        exec.duration_ms = start.elapsed().as_millis() as u64;
        if dispatch_cancel.load(Ordering::Acquire) || handle.cancel.load(Ordering::Acquire) {
            exec.cancelled = true;
        }
        let reply = turn_reply(&prep.spec, &mut prep.recording.state);
        if recovery::can_retry(prep, &exec, turns_before, max_auto_resumes, deadline) {
            let state = &mut prep.recording.state;
            state.auto_resumes += 1;
            let attempt = state.auto_resumes;
            let sid = state.session_id.as_deref().unwrap();
            state.emit(AgentEvent::Log {
                text: format!(
                    "idle_timeout: resuming Codex session {sid} ({attempt}/{max_auto_resumes})"
                ),
            });
            prepare_followup(
                prep,
                "",
                "",
                &[SteerMsg {
                    text: recovery::CONTINUE.into(),
                    interrupt: false,
                }],
            )?;
            continue;
        }
        if exec.cancelled
            || exec.timed_out
            || exec.idle_timed_out
            || exec.exit_code != 0
            || exec.stdin_error.is_some()
            || prep.recording.state.is_error
        {
            return Ok(TurnsOutcome { exec, reply });
        }
        let followup = handle.next_steers();
        if followup.is_empty() {
            return Ok(TurnsOutcome { exec, reply });
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            handle.restore_steers(followup);
            exec.timed_out = true;
            return Ok(TurnsOutcome { exec, reply });
        }
        prepare_followup(prep, &original_task, &reply, &followup)
            .inspect_err(|_| handle.restore_steers(followup.clone()))?;
        pending_followup = followup;
    }
}

fn run_cli_turn(
    prep: &mut Prepared<'_>,
    deadline: Option<Instant>,
    dispatch_cancel: Arc<AtomicBool>,
) -> Result<ExecOutcome, String> {
    let handle = &prep.recording.handle;
    let state = &mut prep.recording.state;
    let target_cancel = handle.cancel.clone();
    let mut live = matches!(prep.spec.stdin, Stdin::Live(_));
    let mut awaiting_replay = None;
    if live {
        state.claude_replayed_user = None;
        state.session_id = prep
            .req
            .session_id
            .clone()
            .filter(|s| !s.eq_ignore_ascii_case("last"));
    }
    run_supervised_live(
        &prep.spec,
        deadline.map(|d| d.saturating_duration_since(Instant::now())),
        Duration::from_millis(prep.req.idle_timeout_ms),
        move || target_cancel.load(Ordering::Acquire) || dispatch_cancel.load(Ordering::Acquire),
        |line, stdin| {
            let completed = state.turn_no;
            if let Some((line, _)) = line {
                prep.adapter.on_stdout_line(line, state);
            }
            if live {
                let finished = state.turn_no > completed;
                if state.claude_replayed_user == awaiting_replay {
                    awaiting_replay = None;
                }
                // A result can belong to an earlier input while Claude is
                // preparing the next turn. Wait for its user replay before
                // treating a result as final. Older streams omit replays.
                let legacy_end = finished && state.claude_replayed_user.is_none();
                let caught_up = finished && awaiting_replay.is_none();
                let messages = if legacy_end {
                    handle.close_steering()
                } else if caught_up {
                    handle.next_steers()
                } else {
                    handle.take_steers()
                };
                let close = legacy_end || (caught_up && messages.is_empty());
                let session = state
                    .session_id
                    .as_deref()
                    .or(prep.req.session_id.as_deref());
                if let Some(id) = deliver_steer(handle, session, stdin, messages)? {
                    awaiting_replay = Some(id);
                }
                if close {
                    stdin.close();
                    live = false;
                }
            }
            Ok(())
        },
    )
}

/// Write each accepted instruction to the active Claude process in arrival order.
fn deliver_steer(
    handle: &RunHandle,
    session: Option<&str>,
    stdin: &mut StdinHandle,
    messages: Vec<SteerMsg>,
) -> Result<Option<String>, String> {
    let mut latest = None;
    let mut pending = messages.into_iter();
    while let Some(msg) = pending.next() {
        match claude::user_frame(&msg.text, session).and_then(|frame| {
            stdin.send(&frame.line)?;
            Ok(frame.uuid)
        }) {
            Ok(id) => latest = Some(id),
            Err(error) => {
                handle.restore_steers(std::iter::once(msg).chain(pending).collect());
                return Err(error);
            }
        }
        if let Some(events) = handle.events.clone() {
            stdin.when_written(move |written| {
                events.emit(AgentEvent::Steer {
                    text: msg.text,
                    delivery: if written { "live" } else { "undelivered" }.into(),
                });
            });
        }
    }
    Ok(latest)
}

fn turn_reply(spec: &CommandSpec, state: &mut ParseState) -> String {
    // The exec CLI's output file contains its complete last message.
    let file_msg = spec
        .output_file
        .as_ref()
        .and_then(|p| {
            let text = fs::read_to_string(p).ok();
            let _ = fs::remove_file(p);
            text
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    file_msg
        .or_else(|| state.last_message.take())
        .unwrap_or_else(|| state.raw_tail.as_str().to_string())
}

fn prepare_followup(
    prep: &mut Prepared<'_>,
    original_task: &str,
    reply: &str,
    messages: &[SteerMsg],
) -> Result<(), String> {
    let req = &mut prep.req;
    let state = &mut prep.recording.state;
    if req.keep_session {
        if let Some(session) = &state.session_id {
            req.session_id = Some(session.clone());
        }
    }
    req.review_base = None;
    req.prompt = messages
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    req.effective_prompt = if req.session_id.is_some() {
        req.prompt.clone()
    } else {
        format!(
            "Previous task:\n{original_task}\n\nPrevious reply:\n{}\n\nUser follow-up:\n{}",
            crate::stream::truncate_chars(reply, 16 * 1024),
            req.prompt
        )
    };
    prep.spec = build_spec(prep.adapter, req, &prep.inventory)?;
    state.raw_tail = TailBuffer::new(32 * 1024);
    state.codex_thread_settings = None;
    state.freehand = Default::default();
    state.last_message = None;
    state.saw_final_envelope = false;
    state.codex_diagnostic = false;
    state.protocol_error = None;
    Ok(())
}

// Only fixed command prefixes and a single inert CLI argument may reach the clipboard.
fn native_session(harness: &str, sid: &str) -> Option<AgentEvent> {
    if sid.len() > 128
        || sid.eq_ignore_ascii_case("last")
        || !sid.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !sid
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return None;
    }
    let prefix = match harness {
        "codex" => "codex resume",
        "claude" => "claude --resume",
        "freehand" => "freehand --resume",
        "trae" => "traecli --resume",
        "zcode"
            if discovery::bins().zcode_standalone.is_none()
                && discovery::bins().zcode_script.as_deref()
                    == Some(Path::new(
                        "/Applications/ZCode.app/Contents/Resources/glm/zcode.cjs",
                    )) =>
        {
            "node /Applications/ZCode.app/Contents/Resources/glm/zcode.cjs --resume"
        }
        "zcode" => "zcode --resume",
        _ => return None,
    };
    Some(AgentEvent::Session {
        session_id: sid.to_owned(),
        resume: format!("{prefix} {sid}"),
        continuation: None,
    })
}

fn report(prep: Prepared<'_>, outcome: Result<TurnsOutcome, String>) -> (bool, String) {
    let Prepared {
        route,
        mut recording,
        cwd,
        worktree,
        req,
        ..
    } = prep;
    let call_id = &recording.handle.call_id;
    let TurnsOutcome {
        exec: outcome,
        reply: raw_reply,
    } = match outcome {
        Ok(turn) => turn,
        Err(error) => {
            let mut msg = error;
            if let Some(hint) = recovery::publish(&route.harness, &req, &mut recording.state, true)
            {
                msg.push_str(&format!("\n[recovery] {hint}"));
            }
            if let Some(ws) = worktree {
                let _ = ws.finalize();
            }
            return (true, recording.failure(msg));
        }
    };
    let state = &mut recording.state;
    if let Some(sid) = state.session_id.as_ref().filter(|_| req.keep_session) {
        if let Ok(mut tbl) = session_table().lock() {
            tbl.insert((route.harness.clone(), cwd.to_path_buf()), sid.clone());
        }
    }

    let wt_summary = worktree.map(|ws| ws.finalize());
    let direct_diff = if wt_summary.is_none() && req.mode != WorkMode::Plan {
        git_diff_stat(&cwd)
    } else {
        None
    };

    let failed = outcome.cancelled
        || outcome.timed_out
        || outcome.idle_timed_out
        || outcome.stdin_error.is_some()
        || state.is_error
        || outcome.exit_code != 0;

    // Some CLIs report startup and authentication errors only on stderr.
    if failed && !outcome.cancelled && !outcome.stderr_tail.trim().is_empty() {
        state.emit(AgentEvent::Log {
            text: outcome.stderr_tail.clone(),
        });
    }
    let mut full_body = if raw_reply.trim().is_empty() {
        if failed {
            format!("(no stdout; stderr: {})", outcome.stderr_tail)
        } else {
            "(completed with empty stdout)".to_string()
        }
    } else {
        raw_reply
    };

    if let Some(ref proto_err) = state.protocol_error {
        full_body.push_str(&format!("\n\n[protocol error]\n{proto_err}"));
    }
    if let Some(ref sin_err) = outcome.stdin_error {
        full_body.push_str(&format!("\n\n[stdin error]\n{sin_err}"));
    }
    if failed && !outcome.stderr_tail.is_empty() && !full_body.contains(&outcome.stderr_tail) {
        full_body.push_str("\n\n[stderr tail]\n");
        full_body.push_str(&outcome.stderr_tail);
    }

    let (budgeted_body, saved_path) =
        persist_and_budget(call_id, &route.harness, &full_body, req.max_chars);

    let mut meta = vec![
        format!("id={call_id}"),
        format!("harness={}", route.harness),
    ];
    if let Some(ref p) = route.provider {
        meta.push(format!("provider={p}"));
    }
    if let Some(m) = state.used_model.take().or(route.model) {
        meta.push(format!("model={m}"));
    }
    if let Some(settings) = state.codex_thread_settings.take() {
        meta.push(format!("Codex thread {settings}"));
    } else if route.harness == "codex" && (req.effort.is_some() || req.service_tier.is_some()) {
        meta.push("Codex settings unverified".into());
    }
    if route.harness == "freehand" {
        if let Some(e) = &req.effort {
            meta.push(format!("requested_effort={e}"));
        }
        if let Some(e) = &state.freehand.initial_effort {
            meta.push(format!("initial_session_effort={e}"));
        }
    }
    if let Some(usage) = &state.freehand.usage {
        meta.push(usage.clone());
    }
    if state.auto_resumes > 0 {
        meta.push(format!("auto_resumes={}", state.auto_resumes));
    }
    if let Some(sid) = &state.session_id {
        meta.push(format!("session_id={sid}"));
    }
    let recovery_hint = if outcome.cancelled {
        None
    } else {
        recovery::publish(&route.harness, &req, state, failed)
    };
    if !req.keep_session {
        meta.push("session=temporary".into());
    }
    meta.push(format!("{}ms", outcome.duration_ms));
    if outcome.cancelled {
        meta.push("status=cancelled".into());
    } else if outcome.timed_out {
        meta.push("status=timeout".into());
    } else if outcome.idle_timed_out {
        meta.push("status=idle_timeout".into());
    } else if failed {
        meta.push("status=failed".into());
        meta.push(format!("exit={}", outcome.exit_code));
    }
    if let Some(ref p) = saved_path {
        meta.push(format!("artifact={}", p.display()));
    }

    meta.push(format!("transcript={}", recording.transcript().display()));
    let mut out = format!("[{}]\n", meta.join(" | "));
    if let Some(hint) = recovery_hint {
        out.push_str(&format!("[recovery] {hint}\n"));
    }
    if let Some(note) = route.note {
        out.push_str(&format!("[route: {note}]\n"));
    }
    out.push('\n');
    out.push_str(&budgeted_body);

    if let Some(wt) = wt_summary {
        if !wt.diff_stat.is_empty() {
            out.push_str(&format!("\n\n[worktree diff]\n{}", wt.diff_stat));
        }
        if let Some(pp) = wt.patch_path {
            out.push_str(&format!("\n[patch ready: `git apply {}`]", pp.display()));
        }
    } else if let Some(st) = direct_diff {
        out.push_str(&format!("\n\n[workspace git status]\n{st}"));
    }

    let status = if outcome.cancelled {
        RunStatus::Cancelled
    } else if outcome.timed_out || outcome.idle_timed_out {
        RunStatus::TimedOut
    } else if failed {
        RunStatus::Failed
    } else {
        RunStatus::Completed
    };
    recording.save_report(&out);
    recording.finish(status, status.status_str());
    if let Some(error) = recording.state.events.as_ref().unwrap().journal().error() {
        out.push_str(&format!("\n[transcript write failed: {error}]"));
    }
    (failed, out)
}

fn parse_targets(args: &Value) -> Result<Vec<DispatchTarget>, String> {
    let name = |value: &Value| {
        value
            .as_str()
            .and_then(|s| crate::task_info::validate_name(s).ok())
            .ok_or_else(|| {
                "Invalid `task_name`: expected 1–80 visible characters on one line.".to_owned()
            })
    };
    let default_name = args.get("task_name").map(name).transpose()?;
    let parse = |target: &Value, multi: bool| {
        let setting = |key: &str| -> Result<Option<String>, String> {
            let Some(value) = target.get(key).or_else(|| args.get(key)) else {
                return Ok(None);
            };
            if value.is_null() {
                return Ok(None);
            }
            let id = value.as_str().unwrap_or_default().trim();
            if !(1..=32).contains(&id.len())
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(format!("Invalid `{key}`: expected a short identifier."));
            }
            Ok(Some(id.to_owned()))
        };
        Ok(DispatchTarget {
            task_name: if multi {
                target
                    .get("task_name")
                    .map(name)
                    .transpose()?
                    .or_else(|| default_name.clone())
            } else {
                default_name.clone()
            },
            harness: target
                .get("harness")
                .and_then(Value::as_str)
                .map(canonical_harness_id),
            provider: target
                .get("provider")
                .and_then(Value::as_str)
                .map(String::from),
            model: target
                .get("model")
                .and_then(Value::as_str)
                .map(String::from),
            effort: setting("effort")?,
            service_tier: setting("service_tier")?,
            prompt_override: if multi {
                target
                    .get("prompt")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(String::from)
            } else {
                None
            },
        })
    };
    match args.get("targets").and_then(Value::as_array) {
        Some(items) if !items.is_empty() => items.iter().map(|t| parse(t, true)).collect(),
        _ => Ok(vec![parse(args, false)?]),
    }
}

#[test]
fn task_names_are_independent_of_prompts() {
    let args = json!({"task_name":" 总任务 ", "prompt":"base", "targets":[
        {"task_name":"子任务", "prompt":"override"}, {"prompt":"  "}
    ]});
    let targets = parse_targets(&args).unwrap();
    assert_eq!(targets[0].task_name.as_deref(), Some("子任务"));
    assert_eq!(targets[0].prompt_override.as_deref(), Some("override"));
    assert_eq!(targets[1].task_name.as_deref(), Some("总任务"));
    assert_eq!(targets[1].prompt_override, None);
    assert!(parse_targets(&json!({"targets":[{"task_name":123}]})).is_err());
    assert!(parse_targets(&json!({"task_name":" \n "})).is_err());
    assert!(parse_targets(&json!({})).unwrap()[0].task_name.is_none());
}

#[test]
fn task_info_registration_only_saves_the_selected_prompt() {
    let prompt = format!("API_KEY=fake-secret\n{}\n尾行", "目标".repeat(120));
    let args = json!({"task_name":"默认", "prompt":"other", "handoff_from":"unused",
        "targets":[{"harness":"codex", "task_name":"独立名称", "prompt":prompt}]});
    let target = parse_targets(&args).unwrap().remove(0);
    let id = format!("test_{}", next_call_id());
    let deps = Deps {
        adapters: vec![Box::new(codex::CodexAdapter)],
        inventories: BTreeMap::new(),
        dispatch_cancel: Arc::new(AtomicBool::new(false)),
    };
    let registration = Registration {
        args: &args,
        prompt: "other",
        group_id: &id,
        mode: WorkMode::Plan,
        review: false,
        deps: &deps,
        available: &BTreeSet::from(["codex".to_owned()]),
    };
    let (_, recording) = registration.target(0, &target).unwrap();
    let mut row = crate::control::summary(&recording.handle);
    crate::task_info::enrich(&id, &mut row);
    assert_eq!(row["task_name"], "独立名称");
    assert_eq!(row["started_ms"], recording.handle.started_epoch_ms);
    assert_eq!(target.prompt_override.as_deref(), Some(prompt.as_str()));
    let log = recording.transcript();
    drop(recording);
    let desc = crate::task_info::description(&id).unwrap();
    assert_eq!(desc["text"], prompt.replace("fake-secret", "[REDACTED]"));
    assert_eq!(desc["run_key"], row["run_key"]);
    assert_eq!(desc["complete"], true);
    let events = fs::read_to_string(&log).unwrap();
    assert!(!events.contains("fake-secret") && !events.contains("尾行"));
    fs::remove_file(log.with_file_name(format!("{id}.task-info"))).unwrap();
    fs::remove_file(log).unwrap();
}

#[test]
fn malformed_settings_do_not_silently_fall_back_to_defaults() {
    for (key, value) in [("effort", "max\""), ("service_tier", "fast!")] {
        let args = json!({"targets":[{"harness":"codex", (key):value}]});
        assert!(parse_targets(&args).unwrap_err().contains(key));
    }
}

/// Build the `status` JSON report (capabilities, models, providers, and live Rust heap stats).
pub fn build_status_report(cwd: &Path, probe_models: bool) -> String {
    let adapters = registry();
    let inventories = scan_inventories(cwd, probe_models);
    let (cur_kb, peak_kb, limit_kb) = heap_stats_kb();

    let mut harnesses_json = Vec::with_capacity(adapters.len());
    for a in &adapters {
        let inv = inventories.get(a.id()).cloned().unwrap_or_default();
        harnesses_json.push(json!({
            "harness": a.id(),
            "ready": a.is_available(),
            "binary": a.binary_display(),
            "strengths": a.strengths(),
            "auth_mode": inv.auth_mode,
            "default_provider": inv.default_provider,
            "default_model": inv.default_model,
            "providers": inv.providers,
            "mcps": inv.mcps,
            "plugins": inv.plugins,
        }));
    }

    let report = json!({
        "hub_version": env!("CARGO_PKG_VERSION"),
        "heap_kb": {
            "current": cur_kb,
            "peak": peak_kb,
            "hard_limit": limit_kb,
        },
        "harnesses": harnesses_json,
    });
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
}
