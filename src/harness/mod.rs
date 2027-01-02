//! Core `HarnessAdapter` trait, three-axis orthogonal policy types, session tracker,
//! zero-copy handoff prompt assembler, and parallel `targets` dispatcher.

pub mod catalog;
pub mod claude;
mod cli_config;
pub mod codex;
mod codex_app_server;
pub mod custom;
pub mod deepseek;
pub mod discovery;
pub mod freehand;
mod google;
pub mod http_client;
pub mod kimi;
pub mod pi;
pub(crate) mod recovery;
pub mod trae;
pub mod zcode;

use crate::alloc_cap::heap_stats_kb;
use crate::delivery::{DeliveryPolicy, DeliveryState, ScopeMode};
use crate::error::{record_worker_panic, ErrorKind, RichError};
use crate::events::{AgentEvent, EventSink, Steering};
use crate::harness::catalog::{
    canonical_harness_id, resolve_route_rich, scan_registered_inventories, HarnessInventory,
};
use crate::runs::{RunHandle, RunStatus, SteerMsg};
use crate::sandbox::{
    git_diff_stat, run_supervised_live, CommandSpec, ExecOutcome, StdinHandle, WorktreeSession,
};
use crate::stream::{
    next_call_id, persist_and_budget, read_file_capped, read_handoff, TailBuffer, DEFAULT_MAX_CHARS,
};
use crate::swarm::types::SwarmSpec;
use crate::turn::{SlotTracker, Turn, UiEvent};
use crate::usage::Budget;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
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
    pub(crate) mode: Option<WorkMode>,
    pub(crate) worktree: Option<bool>,
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_override: Option<String>,
    pub(crate) policy: Option<DeliveryPolicy>,
    pub(crate) validations: Vec<crate::swarm::types::ValidationRule>,
    pub(crate) delegate_to: Option<Vec<String>>,
    pub(crate) leaf_mcps: Option<Vec<String>>,
    pub(crate) seed_patch: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct RunRequest {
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
    pub service_tier: Option<String>,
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
        let first = self.prompt.lines().map(str::trim).find(|s| !s.is_empty());
        let title: String = first
            .unwrap_or(&self.call_id)
            .chars()
            .filter(|c| !c.is_control())
            .take(60)
            .collect();
        Some(format!("[Antigravity] {title}"))
    }
    fn smart_patch(&self) -> Option<&str> {
        self.worker_system_patch
            .as_deref()
            .filter(|_| self.project_rules == ProjectRulesMode::Smart)
    }

    fn cli_prompt(&self) -> String {
        let mut prompt = String::new();
        if let Some(patch) = self.smart_patch() {
            prompt.push_str(patch);
            prompt.push_str("\n\n");
        }
        if let Some(base) = &self.review_base {
            prompt.push_str(&format!("Review git changes against '{base}'.\n\n"));
        }
        prompt.push_str(&self.effective_prompt);
        prompt
    }
}

fn error_text(frame: &Value) -> Option<&str> {
    let error = frame.get("error")?;
    error
        .as_str()
        .or_else(|| error["message"].as_str())
        .filter(|s| !s.trim().is_empty())
}

fn message_content(frame: &Value) -> Option<String> {
    let content = &frame["message"]["content"];
    if let Some(text) = content.as_str() {
        return Some(text.into());
    }
    let text: String = content
        .as_array()?
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    (!text.is_empty()).then_some(text)
}

pub struct ParseState {
    pub(crate) events: Option<EventSink>,
    turn_no: u32,
    codex_thread_settings: Option<String>,
    codex_diagnostic: bool,
    unsafe_to_continue: bool,
    saw_final_envelope: bool,
    freehand: freehand::TurnState,
    auto_resumes: u8,
    child_tools: std::collections::HashSet<String>,
    announced_session: Option<String>,
    claude_replayed_user: Option<String>,
    pub tracker: Option<SlotTracker>,
    projection_error: Option<RichError>,
    pub first_output_at: Option<Instant>,
    pub last_output_at: Option<Instant>,
    pub output_events: u32,
    pub usage: crate::usage::RawUsage,
    pub session_id: Option<String>,
    pub used_model: Option<String>,
    pub last_message: Option<String>,
    pub is_error: bool,
    quota_limited: bool,
    http_429: bool,
    pub raw_tail: TailBuffer,
    http_reasoning_seen: bool,
    http_reasoning_end: Option<usize>,
}

impl Default for ParseState {
    fn default() -> Self {
        Self::new()
    }
}

impl ParseState {
    /// Only structured runtime readback belongs here, never launch arguments.
    pub fn report_config(&mut self, model: Option<&str>, effort: Option<&str>) {
        let model = model.and_then(crate::telemetry::model_id);
        if let Some(name) = model {
            self.used_model = Some(name.to_owned());
        }
        if let Some(sink) = &self.events {
            sink.observe(|rec, _| rec.report_config(model, effort));
        }
    }

    fn adapter_error(&mut self, error: &Value) {
        self.is_error = true;
        self.quota_limited |= error["code"] == 429
            || error["status"] == 429
            || ["code", "type", "status"].iter().any(|key| {
                matches!(
                    error[key].as_str(),
                    Some(
                        "rate_limit_error"
                            | "rate_limit_exceeded"
                            | "quota_exceeded"
                            | "insufficient_quota"
                            | "RESOURCE_EXHAUSTED"
                    )
                )
            });
        self.last_message = Some(
            error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .map_or_else(|| error.to_string(), String::from),
        );
    }
    fn record_result(&mut self, text: &str) {
        if self.last_message.as_deref() != Some(text) {
            self.emit(AgentEvent::Message { text: text.into() });
            self.last_message = Some(text.into());
        }
    }

    fn announce_session(&mut self, harness: &str, keep: bool) {
        if !keep || self.session_id == self.announced_session {
            return;
        }
        if let (Some(id), Some(sink)) = (&self.session_id, &self.events) {
            if native_session(harness, id).is_some() {
                sink.metadata(json!({"type":"session_available","session_id":id}));
                self.announced_session = Some(id.clone());
            }
        }
    }

    fn emit(&mut self, event: AgentEvent) {
        self.emit_at(event, None)
    }
    fn emit_at(&mut self, event: AgentEvent, node: Option<&str>) {
        if matches!(
            &event,
            AgentEvent::FileChange { .. }
                | AgentEvent::ToolCall {
                    kind: crate::events::ToolKind::Mcp,
                    ..
                }
        ) || matches!(&event, AgentEvent::Steer { delivery, .. }
            if !matches!(delivery.as_str(), "live" | "next_turn"))
        {
            self.unsafe_to_continue = true;
        }

        if let Some(sink) = &self.events {
            sink.emit_at(event, node);
        }
    }
    pub fn observe(&mut self, event: UiEvent<'_>) {
        if let Some(tracker) = &mut self.tracker {
            if let Err(err) = tracker.observe(event) {
                self.projection_error = Some(err);
            }
        }
    }
    pub fn note_output(&mut self) {
        let now = Instant::now();
        if self.first_output_at.is_none() {
            if let Some(slot) = &mut self.tracker {
                slot.mark_first_output();
            }
            self.first_output_at = Some(now);
        }
        self.last_output_at = Some(now);
        self.output_events += 1;
    }

    pub fn new() -> Self {
        Self {
            session_id: None,
            used_model: None,
            last_message: None,
            is_error: false,
            quota_limited: false,
            http_429: false,
            raw_tail: TailBuffer::new(32 * 1024),
            first_output_at: None,
            last_output_at: None,
            output_events: 0,
            usage: Default::default(),
            events: None,
            turn_no: 0,
            codex_thread_settings: None,
            codex_diagnostic: false,
            unsafe_to_continue: false,
            saw_final_envelope: false,
            freehand: Default::default(),
            auto_resumes: 0,
            child_tools: Default::default(),
            announced_session: None,
            claude_replayed_user: None,
            http_reasoning_seen: false,
            http_reasoning_end: None,
            tracker: None,
            projection_error: None,
        }
    }
}

/// Clean orthogonal adapter contract implemented by each built-in or declarative harness.
pub trait HarnessAdapter: Send + Sync {
    fn id(&self) -> &str;
    fn strengths(&self) -> &str;
    fn is_available(&self) -> bool;
    fn binary_display(&self) -> String;

    /// HTTP adapters can send a concrete default even when the caller omits a model.
    fn requested_default_model(&self) -> Option<&str> {
        None
    }

    fn model_inventory(&self) -> Option<HarnessInventory> {
        None
    }

    /// Environment variable to redact from provider output before persisting it.
    fn response_key_env(&self) -> Option<&str> {
        None
    }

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
        _req: &RunRequest,
        _spec: &mut CommandSpec,
    ) -> Result<(), String> {
        Ok(())
    }

    /// Maximum bytes retained per single stdout line for this harness.
    fn max_stdout_line_bytes(&self) -> usize {
        crate::stream::MAX_LINE_BYTES
    }

    /// Select a different parser when the request uses a fallback transport.
    fn output_parser(&self, _spec: &CommandSpec) -> Option<&dyn HarnessAdapter> {
        None
    }

    /// Structured transports may require a terminal result even on a successful exit.
    fn expects_final_envelope(&self) -> bool {
        false
    }
    fn on_stdout_line(&self, line: &str, state: &mut ParseState);

    /// Consume a single bounded stdout line along with its line-truncation status.
    fn on_stdout_line_bounded(&self, line: &str, _truncated: bool, state: &mut ParseState) {
        self.on_stdout_line(line, state);
    }
}

static LAST_SESSIONS: OnceLock<RwLock<HashMap<(String, PathBuf), String>>> = OnceLock::new();
type Inventory = BTreeMap<String, HarnessInventory>;
type InvCacheEntry = Option<(Instant, PathBuf, Arc<OnceLock<Arc<Inventory>>>)>;
static INV_CACHE: OnceLock<Mutex<InvCacheEntry>> = OnceLock::new();

fn session_table() -> &'static RwLock<HashMap<(String, PathBuf), String>> {
    LAST_SESSIONS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Cache inventories briefly; run discovery outside the lock.
fn cached_inventories(
    cwd: &Path,
    adapters: &[Box<dyn HarnessAdapter>],
) -> Arc<BTreeMap<String, HarnessInventory>> {
    let cell = {
        let mut guard = INV_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if guard
            .as_ref()
            .is_none_or(|(at, path, _)| path != cwd || at.elapsed() >= Duration::from_secs(5))
        {
            *guard = Some((Instant::now(), cwd.to_owned(), Arc::new(OnceLock::new())));
        }
        Arc::clone(&guard.as_ref().expect("inventory cache entry").2)
    };
    Arc::clone(cell.get_or_init(|| Arc::new(scan_registered_inventories(cwd, false, adapters))))
}

pub fn registry() -> Vec<Box<dyn HarnessAdapter>> {
    let mut list: Vec<Box<dyn HarnessAdapter>> = vec![
        Box::new(codex::CodexAdapter),
        Box::new(claude::ClaudeAdapter),
        Box::new(freehand::FreehandAdapter),
        Box::new(google::GoogleCli::Antigravity),
        Box::new(google::GoogleCli::Gemini),
        Box::new(trae::TraeAdapter),
        Box::new(zcode::ZCodeAdapter),
        Box::new(deepseek::DeepSeekAdapter::default()),
        Box::new(kimi::KimiAdapter::default()),
        Box::new(pi::pi_adapter()),
    ];
    for c in custom::load_custom_adapters() {
        if c.id() == "freehand" {
            continue;
        }
        if let Some(pos) = list.iter().position(|a| a.id() == c.id()) {
            list[pos] = Box::new(c);
        } else {
            list.push(Box::new(c));
        }
    }
    for c in http_client::load_http_adapters() {
        if c.id() == "freehand" {
            continue;
        }
        if let Some(pos) = list.iter().position(|a| a.id() == c.id()) {
            list[pos] = Box::new(c);
        } else {
            list.push(Box::new(c));
        }
    }
    list
}

fn local_cli_command(bin: &Path, mut args: Vec<String>, req: &RunRequest) -> CommandSpec {
    if let Some(model) = &req.model {
        args.extend(["--model".into(), model.clone()]);
    }
    let stdin_data = match &req.worker_system_patch {
        Some(patch) => format!("{patch}\n\n{}", req.effective_prompt),
        None => req.effective_prompt.clone(),
    };
    CommandSpec {
        program: bin.into(),
        args,
        envs: Vec::new(),
        env_remove: Vec::new(),
        stdin_data: Some(stdin_data),
        cwd: req.cwd.clone(),
        output_file: None,
        temp_files: Vec::new(),
    }
}

const WORKER_PATCH: &str = "Headless Specialist Mode: Follow repository code/style/test conventions in project docs, EXCEPT ignore any workflow instructions asking you to interview the human, pause for `/plan` approval, run git commit/push, or spawn external orchestrators.";

fn execution_guidance(harness: &str, mode: WorkMode, review: bool) -> String {
    let access = match harness {
        "codex" => {
            let sandbox = if review {
                "read-only"
            } else {
                codex::sandbox_mode(mode)
            };
            format!("Codex sandbox: {sandbox}. No interactive command approvals; do not request elevation. ")
        }
        "claude" => format!(
            "Claude permission mode: {}. ",
            claude::permission_mode(mode)
        ),
        _ => String::new(),
    };
    let baseline = if mode != WorkMode::Plan && !review {
        "If taking a baseline, wait for it to finish before editing its inputs. "
    } else {
        ""
    };
    format!(
        "[Execution guidance: {access}Use known paths or globs for optional searches. \
         For exploratory rg/grep, handle exit 1 as no matches and propagate errors. \
         After a deterministic failure, change the cause before retrying or report the blocker. \
         {baseline}For tests needing special permissions (e.g. nested sandboxes), use a compatible \
         already-authorized runner within task scope or report the limitation. Preserve required \
         checks and their exit codes. For complex generated scripts, check syntax before execution \
         (Python compile, shell -n) and prefer quoted heredocs over nested quoting.]"
    )
}

#[test]
fn execution_guidance_tracks_mode_and_task() {
    let write = execution_guidance("codex", WorkMode::Write, false);
    assert!(write.contains("workspace-write"));
    assert!(write.contains("before editing"));
    assert!(write.contains("already-authorized"));
    let review = execution_guidance("codex", WorkMode::Full, true);
    assert!(review.contains("read-only"));
    assert!(!review.contains("before editing"));
    let claude = execution_guidance("claude", WorkMode::Write, false);
    assert!(claude.contains("acceptEdits"));
    assert!(claude.contains("check syntax"));
    let other = execution_guidance("custom", WorkMode::Plan, false);
    assert!(other.contains("exploratory"));
    assert!(!other.contains("Codex") && !other.contains("Claude"));
}

fn build_prompts(
    raw_prompt: &str,
    mode: WorkMode,
    rules: ProjectRulesMode,
    is_review: bool,
    handoff_from: Option<(&str, bool)>,
    context_files: &[String],
    cwd: &Path,
) -> Result<(String, Option<String>), String> {
    let mut sections = Vec::new();

    if let Some((hid, patch)) = handoff_from {
        let prev = read_handoff(hid, 48 * 1024, patch)?;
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

pub struct ProgressState {
    stage: AtomicU8,
    completed: AtomicU64,
    total: AtomicU64,
    started: Instant,
}

impl Default for ProgressState {
    fn default() -> Self {
        Self {
            stage: AtomicU8::new(0),
            completed: AtomicU64::new(0),
            total: AtomicU64::new(0),
            started: Instant::now(),
        }
    }
}

impl ProgressState {
    pub fn set_stage(&self, stage: &'static str, total: u64) {
        let stage = match stage {
            "swarm_panel" => 2,
            "swarm_pipeline" => 3,
            "swarm_debate" => 4,
            "swarm_dag" => 5,
            "swarm_orchestrator" => 6,
            "running" => 1,
            _ => 0,
        };
        self.total.store(total, Ordering::Relaxed);
        self.stage.store(stage, Ordering::Release);
    }

    pub fn inc_completed(&self) {
        self.completed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn notification(&self, token: &Value) -> Value {
        let stage = [
            "routing",
            "running",
            "swarm_panel",
            "swarm_pipeline",
            "swarm_debate",
            "swarm_dag",
            "swarm_orchestrator",
        ][self.stage.load(Ordering::Acquire) as usize];
        let completed = self.completed.load(Ordering::Relaxed);
        json!({
            "progressToken": token, "progress": completed, "progressStatus": stage,
            "details": {"stage": stage, "elapsed_ms": self.started.elapsed().as_millis(),
                "completed": completed, "total": self.total.load(Ordering::Relaxed)}
        })
    }
}

/// Execute a single or multi-target (`targets`) dispatch call and format a compact report.
pub fn execute_dispatch(args: &Value, cancel: Arc<AtomicBool>) -> (bool, String) {
    execute_dispatch_with_progress(args, cancel, None)
}

pub fn execute_dispatch_with_progress(
    args: &Value,
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<ProgressState>>,
) -> (bool, String) {
    tracked_dispatch(args, cancel, progress, None, None)
}

type ChildDispatch = (
    Option<Arc<Budget>>,
    Option<Instant>,
    Option<TargetRunResult>,
);

#[cfg(unix)]
pub(crate) struct ChildDispatchOutcome {
    pub failed: bool,
    pub call_id: String,
    pub artifact_path: Option<PathBuf>,
    pub raw_body: String,
    pub metrics: crate::usage::CallMetrics,
    pub child_metrics: Vec<crate::usage::CallMetrics>,
}

#[cfg(unix)]
pub(crate) fn execute_delegated_child(
    args: &Value,
    cancel: Arc<AtomicBool>,
    parent_budget: Option<Arc<Budget>>,
    deadline: Option<Instant>,
) -> ChildDispatchOutcome {
    let mut child = (parent_budget, deadline, None);
    let (failed, report) = tracked_dispatch(args, cancel, None, None, Some(&mut child));
    let result = child
        .2
        .unwrap_or_else(|| TargetRunResult::error(String::new(), report));
    ChildDispatchOutcome {
        failed,
        call_id: result.call_id,
        artifact_path: result.receipt.and_then(|r| r.artifact_path),
        raw_body: result.raw_body,
        metrics: result.metrics,
        child_metrics: result.child_metrics,
    }
}

type Registration = std::sync::mpsc::Sender<Result<(usize, Value), String>>;

pub(crate) fn launch_background(
    args: Value,
    cancel: Arc<AtomicBool>,
    guard: crate::mcp_server::DispatchAdmissionGuard,
) -> Result<Value, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let count = args["targets"].as_array().map_or(1, |a| a.len().max(1));
    thread::Builder::new()
        .name("ext-background".into())
        .stack_size(crate::control::THREAD_STACK)
        .spawn(move || {
            let _guard = guard;
            let (_, report) = tracked_dispatch(&args, cancel, None, Some(tx.clone()), None);
            // Validation can fail before any target has a journal.
            drop(tx.send(Err(report)));
        })
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for _ in 0..count {
        entries.push(
            rx.recv()
                .map_err(|_| "Background worker stopped during registration")??,
        );
    }
    entries.sort_by_key(|(i, _)| *i);
    let (runs, rejected): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .map(|(_, v)| v)
        .partition(|v| v["call_id"].is_string());
    if runs.is_empty() {
        return Err(rejected[0]["reason"]
            .as_str()
            .unwrap_or("No target admitted")
            .into());
    }
    let mut receipt = object!("ok":true,"turn_id":runs[0]["turn_id"].clone(),"group_id":runs[0]["turn_id"].clone(),"rejected":rejected);
    if count == 1 {
        receipt["call_id"] = runs[0]["call_id"].clone();
    }
    receipt["runs"] = runs.into();
    Ok(receipt)
}

fn tracked_dispatch(
    args: &Value,
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<ProgressState>>,
    ready: Option<Registration>,
    child: Option<&mut ChildDispatch>,
) -> (bool, String) {
    let started = Instant::now();
    let timed_out = Arc::new(AtomicBool::new(false));
    crate::metrics::dispatch_started();
    crate::observability::event("info", "dispatch_start", || json!({}));
    let result = dispatch_inner(args, cancel, progress, Arc::clone(&timed_out), ready, child);
    let elapsed = started.elapsed();
    crate::metrics::dispatch_finished(elapsed, result.0, timed_out.load(Ordering::Relaxed));
    crate::observability::event(
        if result.0 { "error" } else { "info" },
        "dispatch_end",
        || {
            json!({"failed": result.0, "duration_ms": elapsed.as_millis(),
            "timed_out": timed_out.load(Ordering::Relaxed)})
        },
    );
    result
}

fn dispatch_inner(
    args: &Value,
    cancel: Arc<AtomicBool>,
    progress: Option<Arc<ProgressState>>,
    timed_out: Arc<AtomicBool>,
    ready: Option<Registration>,
    mut child: Option<&mut ChildDispatch>,
) -> (bool, String) {
    if let Err(err) = crate::delegation::validate(args) {
        return (true, err);
    }
    if let Err(err) = crate::sandbox::check_depth() {
        return (true, err.to_string());
    }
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

    let raw_cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    if !raw_cwd.is_dir() {
        return (
            true,
            format!("working directory does not exist: {}", raw_cwd.display()),
        );
    }
    let cwd = fs::canonicalize(&raw_cwd).unwrap_or(raw_cwd);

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
    let invalid = |message| {
        (
            true,
            RichError::new(ErrorKind::InvalidInput, message).to_string(),
        )
    };
    if !args["worktree"].is_null() && !args["worktree"].is_boolean() {
        return invalid("worktree must be a boolean");
    }
    let budget = if let Some(child) = &mut child {
        child.0.take()
    } else {
        match args.get("budget").map(Budget::parse).transpose() {
            Ok(budget) => budget.map(Arc::new),
            Err(err) => return (true, err.to_string()),
        }
    };
    let cooldown = match std::env::var_os("EXT_MODELS_COOLDOWN_SECS") {
        None => Duration::from_secs(300),
        Some(value) => match value.to_str().and_then(|s| s.parse().ok()) {
            Some(secs) => Duration::from_secs(secs),
            None => return invalid("EXT_MODELS_COOLDOWN_SECS must be a nonnegative integer"),
        },
    };
    if !args["swarm"].is_null() && !args["swarm"].is_object() {
        return invalid("swarm must be an object");
    }
    if !args["targets"].is_null() && !args["targets"].is_array() {
        return invalid("targets must be an array");
    }
    if let Some(targets) = args["targets"].as_array() {
        if targets.iter().any(|target| !target.is_object()) {
            return invalid("targets elements must be objects");
        }
        if targets.len() > 1 && session_req.is_some() {
            return invalid("session_id is single-target only");
        }
    }
    let keep_session = match args.get("keep_session") {
        None => true,
        Some(Value::Bool(keep)) => *keep,
        Some(_) => return (true, "keep_session must be a boolean.".into()),
    };
    if !keep_session && session_req.is_some() {
        return (true, "A resumed session cannot be temporary.".into());
    }
    let mut worktree = args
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
    let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(0);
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

    let inherited_deadline = child.as_ref().and_then(|child| child.1);
    let deadline = if timeout_ms == 0 {
        inherited_deadline
    } else {
        let Some(end) = Instant::now().checked_add(Duration::from_millis(timeout_ms)) else {
            return invalid("timeout_ms too large");
        };
        Some(inherited_deadline.map_or(end, |parent| parent.min(end)))
    };

    let total_max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(800, 40_000);

    let mut swarm = match SwarmSpec::from_args(args) {
        Ok(spec) => spec,
        Err(err) => return (true, err.to_string()),
    };
    if swarm.is_some() && ready.is_some() {
        return invalid("Use synchronous dispatch for swarm orchestration");
    }
    let policy = match DeliveryPolicy::parse(args, &DeliveryPolicy::default(), &cwd, worktree) {
        Ok(policy) => policy,
        Err(err) => return (true, err.to_string()),
    };
    if let Some(SwarmSpec::Dag { nodes }) = &mut swarm {
        let graph = args.get("swarm").unwrap_or(&args["swarm_mode"]);
        let multi = nodes.len() > 1;
        for (index, node) in nodes.iter_mut().enumerate() {
            let isolate = multi && node.target.mode.unwrap_or(mode) != WorkMode::Plan;
            let isolated = *node.target.worktree.get_or_insert(worktree || isolate);
            if !isolated && (isolate || policy.requested()) {
                return invalid(
                    "parallel DAG writes and inherited delivery gates require worktree: true",
                );
            }
            node.target.policy =
                match DeliveryPolicy::parse(&graph["nodes"][index], &policy, &cwd, isolated) {
                    Ok(policy) => Some(policy),
                    Err(err) => return (true, err.to_string()),
                };
        }
    }
    let targets = match parse_targets(args, &policy, &cwd, worktree) {
        Ok(targets) => targets,
        Err(err) => return (true, err.to_string()),
    };
    if targets.len() > 4 {
        return (
            true,
            "at most 4 parallel `targets` are supported per dispatch.".into(),
        );
    }
    if (targets.len() > 1 || matches!(swarm, Some(SwarmSpec::Panel { parallel: true, .. })))
        && matches!(mode, WorkMode::Write | WorkMode::Full)
        && !worktree
    {
        let probe = crate::sandbox::child_command("git").and_then(|mut cmd| {
            cmd.args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&cwd)
                .output()
        });
        let output = match probe {
            Ok(output) => output,
            Err(err) => {
                return (
                    true,
                    RichError::new(
                        ErrorKind::WorktreeFailure,
                        format!("failed to start git: {err}"),
                    )
                    .to_string(),
                )
            }
        };
        if !output.status.success() || output.stdout.trim_ascii() != b"true" {
            return invalid(
                "parallel write/full mode requires a git repository for worktree isolation",
            );
        }
        worktree = true;
    }

    let kind = match &swarm {
        Some(SwarmSpec::Panel { .. }) => "panel",
        Some(SwarmSpec::Pipeline { .. }) => "pipeline",
        Some(SwarmSpec::Debate(_)) => "debate",
        Some(SwarmSpec::Dag { .. }) => "dag",
        Some(SwarmSpec::Orchestrator(_)) => "orchestrator",
        None if args["targets"].is_array() => "targets",
        None => "single",
    };
    let adapters = Arc::new(registry());
    let secrets = crate::debug_cli::collect_secret_values(
        adapters
            .iter()
            .filter_map(|adapter| adapter.response_key_env()),
    );
    let turn = match Turn::start(
        &cwd,
        kind,
        match mode {
            WorkMode::Plan => "plan",
            WorkMode::Write => "write",
            WorkMode::Full => "full",
        },
        raw_prompt,
        &context_files,
        &secrets,
    ) {
        Ok(turn) => turn,
        Err(err) => return (true, err.to_string()),
    };
    eprintln!("turn={}", turn.id);
    #[cfg(unix)]
    let _tree = child
        .is_none()
        .then(|| crate::delegation::TreeScope(turn.id.clone()));
    let mut fingerprint = args.clone();
    if child.is_none() {
        fingerprint.as_object_mut().unwrap().remove("tree_root_id");
    }
    let available: BTreeSet<String> = adapters
        .iter()
        .filter(|a| a.is_available())
        .map(|a| a.id().to_string())
        .collect();
    let inventories = cached_inventories(&cwd, &adapters);

    let env = DispatchEnv {
        ready,
        max_auto_resumes: if budget.is_some() || swarm.is_some() {
            0
        } else {
            max_auto_resumes as u8
        },
        budget,
        cooldown,
        policy,
        fingerprint: Arc::new(fingerprint),
        turn_id: turn.id.clone().into(),
        secrets: secrets.into(),
        cwd,
        mode,
        project_rules,
        capabilities,
        context_files,
        review_base,
        worktree,
        timeout_ms,
        deadline,
        idle_timeout_ms,
        adapters,
        inventories,
        available,
        cancel,
        progress,
        timed_out,
    };

    let (failed, mut text, verdict) = if let Some(spec) = swarm {
        let (failed, text, verdict) =
            crate::swarm::execute_swarm(spec, raw_prompt, handoff_from, &env, total_max_chars);
        (failed, text, Some(verdict))
    } else {
        if let Some(progress) = &env.progress {
            progress.set_stage("routing", targets.len() as u64);
        }
        let (failed, text) = if targets.len() == 1 {
            let mut res = env.run_target(
                (0, "worker", &targets[0]),
                raw_prompt,
                handoff_from,
                session_req,
                keep_session,
                total_max_chars,
            );
            let report = (res.failed, std::mem::take(&mut res.formatted));
            if let Some(child) = child {
                child.2 = Some(res);
            }
            report
        } else {
            run_targets(
                targets,
                raw_prompt,
                handoff_from,
                keep_session,
                total_max_chars,
                &env,
            )
        };
        (failed, text, None)
    };
    if text.starts_with("[id=") {
        let after_id = text.find(" | ").expect("call header");
        text.insert_str(after_id, &format!(" | turn={}", turn.id));
    } else {
        let header_end = text.find('\n').unwrap_or(text.len());
        text.insert_str(header_end, &format!(" [turn={}]", turn.id));
    }
    if let Some(budget) = &env.budget {
        text.push('\n');
        text.push_str(&budget.report());
    }
    let verdict = verdict
        .as_deref()
        .map(|text| crate::debug_cli::redact_str(text, &env.secrets));
    if let Err(err) = turn.finish(
        failed,
        crate::sandbox::is_cancelled(&env.cancel),
        verdict.as_deref(),
    ) {
        return (true, format!("{text}\n{err}"));
    }
    (failed, text)
}

fn run_targets(
    targets: Vec<DispatchTarget>,
    raw_prompt: &str,
    handoff_from: Option<&str>,
    keep_session: bool,
    total_max_chars: usize,
    env: &DispatchEnv,
) -> (bool, String) {
    let per_target_budget = (total_max_chars / targets.len().max(1)).max(800);

    let wall_start = Instant::now();
    let mut usage = crate::usage::UsageAccumulator::default();
    // Multi-target parallel execution on compact 256 KiB-stack worker threads.
    let mut handles = Vec::with_capacity(targets.len());
    for (index, t) in targets.into_iter().enumerate() {
        if let Err(err) = env.reserve(index, "worker") {
            env.rejected(index, &err.to_string());
            handles.push(Err(err.to_string()));
            continue;
        }
        let env_c = env.clone();
        let prompt_base = raw_prompt.to_string();
        let hf_c = handoff_from.map(String::from);

        let handle = thread::Builder::new()
            .name("ext-target".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let res = env_c.run_reserved_target(
                    (index, "worker", &t),
                    &prompt_base,
                    hf_c.as_deref(),
                    None,
                    keep_session,
                    per_target_budget,
                );
                (res.failed, res.formatted, res.metrics, res.child_metrics)
            });
        if let Err(e) = &handle {
            env.rejected(index, &e.to_string());
        }
        handles.push(handle.map_err(|err| err.to_string()));
    }

    let mut all_failed = true;
    let mut blocks = Vec::with_capacity(handles.len());
    for (idx, h) in handles.into_iter().enumerate() {
        match h.and_then(|handle| {
            handle.join().map_err(|payload| {
                record_worker_panic(&format!("target_{}", idx + 1), payload.as_ref()).to_string()
            })
        }) {
            Ok((is_err, txt, metrics, child_metrics)) => {
                usage.add(&metrics);
                for child in &child_metrics {
                    usage.add(child);
                }
                if !is_err {
                    all_failed = false;
                }
                blocks.push(format!("### Target #{}\n{}", idx + 1, txt));
            }
            Err(err) => {
                blocks.push(format!("### Target #{}\n{err}", idx + 1));
            }
        }
    }
    let banner = usage.format_banner("targets_usage", wall_start.elapsed().as_millis() as u64);
    (
        all_failed,
        format!("{banner}\n\n{}", blocks.join("\n\n---\n\n")),
    )
}

#[derive(Clone)]
pub struct DispatchEnv {
    ready: Option<Registration>,
    max_auto_resumes: u8,
    budget: Option<Arc<Budget>>,
    cooldown: Duration,
    policy: DeliveryPolicy,
    fingerprint: Arc<Value>,
    turn_id: Arc<str>,
    secrets: Arc<[String]>,
    pub cwd: PathBuf,
    pub mode: WorkMode,
    pub project_rules: ProjectRulesMode,
    pub capabilities: CapabilityMode,
    pub context_files: Vec<String>,
    pub review_base: Option<String>,
    pub worktree: bool,
    pub timeout_ms: u64,
    pub(crate) deadline: Option<Instant>,
    pub idle_timeout_ms: u64,
    pub adapters: Arc<Vec<Box<dyn HarnessAdapter>>>,
    pub inventories: Arc<BTreeMap<String, HarnessInventory>>,
    pub available: BTreeSet<String>,
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<Arc<ProgressState>>,
    timed_out: Arc<AtomicBool>,
}

pub struct TargetRunResult {
    pub(crate) receipt: Option<TargetReceipt>,
    pub metrics: crate::usage::CallMetrics,
    pub(crate) child_metrics: Vec<crate::usage::CallMetrics>,
    pub call_id: String,
    pub failed: bool,
    pub raw_body: String,
    pub formatted: String,
}

pub(crate) struct TargetReceipt {
    pub execution: &'static str,
    pub delivery: DeliveryState,
    pub diff_stat: String,
    pub validation_failed: bool,
    pub artifact_path: Option<PathBuf>,
    pub patch_path: Option<PathBuf>,
    pub export_error: Option<String>,
    pub preserved_worktree: Option<PathBuf>,
    pub out_of_scope_count: usize,
    pub out_of_scope_preview: Vec<String>,
    pub verify_requested: bool,
    pub verify_status: &'static str,
    pub verify_exit_code: Option<i32>,
    pub verify_output_tail: String,
}

impl TargetRunResult {
    fn error(call_id: String, message: String) -> Self {
        Self {
            call_id,
            formatted: message.clone(),
            raw_body: message,
            metrics: Default::default(),
            child_metrics: Vec::new(),
            failed: true,
            receipt: None,
        }
    }
}

impl DispatchEnv {
    fn rejected(&self, index: usize, reason: &str) {
        if let Some(tx) = &self.ready {
            let reason = crate::debug_cli::redact_str(reason, &self.secrets);
            drop(tx.send(Ok((
                index,
                object!("index":index+1,"reason":reason.as_ref()),
            ))));
        }
    }
    pub(crate) fn reserve(&self, index: usize, role: &str) -> Result<(), RichError> {
        if let Some(budget) = &self.budget {
            if let Err(err) = budget.reserve() {
                self.prune_slot(index, role, &err.to_string())?;
                return Err(err);
            }
        }
        Ok(())
    }
    pub(crate) fn prune_slot(&self, index: usize, id: &str, reason: &str) -> Result<(), RichError> {
        SlotTracker::pruned(
            &self.turn_id,
            index,
            id,
            &crate::debug_cli::redact_str(reason, &self.secrets),
        )?;
        if let Some(progress) = &self.progress {
            progress.inc_completed();
        }
        Ok(())
    }
    pub fn run_target(
        &self,
        slot: (usize, &str, &DispatchTarget),
        prompt: &str,
        handoff: Option<&str>,
        session: Option<String>,
        keep_session: bool,
        chars: usize,
    ) -> TargetRunResult {
        if let Err(err) = self.reserve(slot.0, slot.1) {
            self.rejected(slot.0, &err.to_string());
            return TargetRunResult::error(String::new(), err.to_string());
        }
        self.run_reserved_target(slot, prompt, handoff, session, keep_session, chars)
    }

    pub(crate) fn run_reserved_target(
        &self,
        (index, role, target): (usize, &str, &DispatchTarget),
        base_prompt: &str,
        handoff_from: Option<&str>,
        session_req: Option<String>,
        keep_session: bool,
        budget_chars: usize,
    ) -> TargetRunResult {
        let call_id = next_call_id();
        let work_mode = target.mode.unwrap_or(self.mode);
        let worktree = target.worktree.unwrap_or(self.worktree);
        let policy = target.policy.as_ref().unwrap_or(&self.policy);
        let gate = policy.requested().then_some(policy);
        let mut delivery_state = if gate.is_some() {
            DeliveryState::Inconclusive
        } else {
            DeliveryState::NotRequested
        };
        let mut tracker = match SlotTracker::start(
            &self.turn_id,
            index,
            role,
            &call_id,
            Arc::clone(&self.secrets),
        ) {
            Ok(slot) => slot,
            Err(err) => {
                let msg = err.to_string();
                self.rejected(index, &msg);
                return TargetRunResult::error(call_id, msg);
            }
        };
        tracker.data["delivery_state"] = delivery_state.label().into();
        let mut state = ParseState {
            tracker: Some(tracker),
            ..ParseState::new()
        };
        let mut registered = None;
        let start = Instant::now();
        let deadline = self.deadline;
        let expired = || {
            let expired = deadline.is_some_and(|end| Instant::now() >= end);
            if expired {
                self.timed_out.store(true, Ordering::Relaxed);
            }
            expired
        };
        #[cfg(unix)]
        let collected_metrics = Arc::new(Mutex::new(Vec::new()));
        let mut result = (|| {
            if expired() {
                return TargetRunResult::error(
                    call_id,
                    "[status=timeout] request deadline exceeded".into(),
                );
            }
            let mut metadata = object!(
                "call_id": call_id.as_str(), "harness": target.harness.as_deref(), "provider": target.provider.as_deref(),
                "model": target.model.as_deref(), "cwd": self.cwd.to_string_lossy().as_ref(),
                "mode": match work_mode { WorkMode::Plan => "plan", WorkMode::Write => "write", WorkMode::Full => "full" },
                "project_rules": match self.project_rules { ProjectRulesMode::Smart => "smart", ProjectRulesMode::On => "on", ProjectRulesMode::Off => "off" },
                "prompt": target.prompt_override.as_deref().unwrap_or(base_prompt),
                "status": "failed", "artifact": Value::Null, "patch": Value::Null,
                "execution_state": "failed", "delivery_state": delivery_state.label(),
                "effort": target.effort.as_deref(), "review_base": self.review_base.as_deref(), "worktree": worktree,
                "allowed_paths": json!(policy.allowed_paths), "verify_profile": policy.verifier.as_ref().map(|v| v.name.as_str()),
                "scope_mode": if policy.scope_mode == ScopeMode::Warn { "warn" } else { "enforce" },
                "handoff_include_patch": policy.handoff_include_patch,
                "context_files": self.context_files.as_slice(), "handoff_from": handoff_from,
                "session_id": session_req.as_deref(), "keep_session": keep_session,
                "timeout_ms": self.timeout_ms, "idle_timeout_ms": self.idle_timeout_ms,
                "max_chars": budget_chars,
                "capabilities": if self.capabilities == CapabilityMode::Full { "full" } else { "code" },
                "mcps": match &self.capabilities { CapabilityMode::Selective(names) => json!(names), _ => Value::Array(Vec::new()) }
            );
            let route = match resolve_route_rich(
                target.harness.as_deref(),
                target.provider.as_deref(),
                target.model.as_deref(),
                self.review_base.is_some(),
                &self.inventories,
                &self.available,
            ) {
                Ok(r) => r,
                Err(e) => {
                    crate::observability::event(
                        "warn",
                        "routing_failed",
                        || json!({"call_id": call_id}),
                    );
                    let msg = format!("Routing error: {e}");
                    put_fields!(metadata; "status": "routing_error",
                        "error": msg.as_str());
                    crate::debug_cli::save_meta(&call_id, metadata, None);
                    return TargetRunResult::error(call_id, msg);
                }
            };

            let automatic = target.harness.as_deref().is_none_or(|h| h == "auto");
            crate::metrics::routing(automatic);
            crate::observability::event(
                "info",
                "routing_result",
                || json!({"call_id": call_id, "harness": route.harness, "automatic": automatic}),
            );
            put_fields!(metadata; "harness": route.harness.as_str(),
                "provider": route.provider.as_deref(),
                "model": route.model.as_deref());
            let Some(adapter) = self.adapters.iter().find(|a| a.id() == route.harness) else {
                let msg = format!("unknown harness '{}'", route.harness);
                return TargetRunResult::error(call_id, msg);
            };

            if session_req.is_some() && self.review_base.is_some() && route.harness == "codex" {
                return TargetRunResult::error(
                    call_id,
                    "A Codex review cannot resume a session".into(),
                );
            }
            let use_app_server =
                cfg!(unix) && route.harness == "codex" && self.review_base.is_none();
            let steering = if use_app_server || cfg!(unix) && route.harness == "claude" {
                Steering::Live
            } else {
                Steering::NextTurn
            };
            let resolved_sid = session_req.and_then(|s| {
                if s.eq_ignore_ascii_case("last") {
                    session_table()
                        .read()
                        .ok()
                        .and_then(|m| m.get(&(route.harness.clone(), self.cwd.clone())).cloned())
                        .or_else(|| Some("last".into()))
                } else {
                    Some(s)
                }
            });

            let events = match crate::task_info::create_journal(&call_id, self.secrets.clone()) {
                Ok(mut journal) => {
                    if let Some(sid) = resolved_sid.as_deref() {
                        journal.session_key = Some(if sid == "last" {
                            "last".into()
                        } else {
                            crate::events::session_key(sid)
                        });
                    }
                    EventSink::new(journal)
                }
                Err(err) => {
                    let msg = format!("failed to create journal: {err}");
                    return TargetRunResult::error(call_id, msg);
                }
            };
            let prompt = target.prompt_override.as_deref().unwrap_or(base_prompt);
            let description =
                crate::task_info::redact(&crate::debug_cli::redact_str(prompt, &self.secrets));
            let task = crate::task_info::summary(&description);
            let mode = match work_mode {
                WorkMode::Plan => "plan",
                WorkMode::Write => "write",
                WorkMode::Full => "full",
            };
            let transport = if use_app_server {
                "codex app-server"
            } else {
                "cli"
            };
            let mut fingerprint = Arc::clone(&self.fingerprint);
            for (key, names) in [
                ("delegate_to", &target.delegate_to),
                ("leaf_mcps", &target.leaf_mcps),
            ] {
                if fingerprint["_delegated_leaf"] == true {
                    if fingerprint.get(key).is_some() {
                        Arc::make_mut(&mut fingerprint)
                            .as_object_mut()
                            .unwrap()
                            .remove(key);
                    }
                } else if let Some(names) = names {
                    if !fingerprint[key]
                        .as_array()
                        .is_some_and(|current| current == names)
                    {
                        Arc::make_mut(&mut fingerprint)[key] = json!(names);
                    }
                }
            }
            let handle = Arc::new(RunHandle {
                call_id: call_id.clone(),
                turn_id: self.turn_id.to_string(),
                fingerprint,
                slot: index,
                harness: crate::debug_cli::redact_str(&route.harness, &self.secrets).into_owned(),
                model: route
                    .model
                    .as_ref()
                    .map(|model| crate::debug_cli::redact_str(model, &self.secrets).into_owned()),
                label: format!("Target #{}", index + 1),
                task,
                mode: mode.into(),
                transport: Mutex::new(transport.into()),
                started_epoch_ms: crate::usage::now_ms(),
                steering,
                live_interrupt: false,
                events: Some(events.clone()),
                cancel: Arc::new(AtomicBool::new(false)),
                status: Mutex::new(RunStatus::Running),
                steer: Mutex::default(),
                steer_cv: Default::default(),
                finished_at: Mutex::new(None),
            });
            state.events = Some(events);
            state.emit(AgentEvent::Started {
                turn_id: handle.turn_id.clone(),
                slot: index,
                label: handle.label.clone(),
                task: handle.task.clone(),
                harness: route.harness.clone(),
                model: route.model.clone(),
                mode: mode.into(),
                steering,
                transport: transport.into(),
            });
            let name = crate::debug_cli::redact_str(
                target.task_name.as_deref().unwrap_or_default(),
                &self.secrets,
            );
            if crate::task_info::save(&call_id, handle.started_epoch_ms, &name, description)
                .is_err()
            {
                state.emit(AgentEvent::Log {
                    text: "Could not save task metadata".into(),
                });
            }
            crate::runs::registry().register(handle.clone());
            crate::observation::registered(&handle, keep_session);
            registered = Some(handle.clone());
            if let Some(tx) = &self.ready {
                drop(tx.send(Ok((index, crate::control::summary(&handle)))));
            }
            if self.fingerprint["keep_session"] == false
                && !matches!(route.harness.as_str(), "codex" | "claude")
            {
                return TargetRunResult::error(
                    call_id,
                    format!(
                        "{} does not support temporary sessions in this plugin.",
                        route.harness
                    ),
                );
            }
            state.unsafe_to_continue = self.budget.is_some() || role != "worker";
            let tracker = state.tracker.as_mut().expect("dispatch tracker");
            tracker.data["harness"] = json!(route.harness);
            tracker.data["provider"] = json!(route.provider);
            tracker.set_model(route.model.as_deref());
            state.observe(UiEvent::Phase("Starting worker"));
            if worktree
                && self.review_base.as_deref().is_some_and(|b| {
                    b.eq_ignore_ascii_case("uncommitted") || b.eq_ignore_ascii_case("working")
                })
            {
                let msg = "worktree=true cannot be combined with review_base='uncommitted' \
                (worktree snapshots dirty state into a baseline commit; run read-only uncommitted review without worktree)"
                .to_string();
                return TargetRunResult::error(call_id, msg);
            }

            if let Some(progress) = &self.progress {
                if progress.stage.load(Ordering::Acquire) == 0 {
                    progress.set_stage("running", progress.total.load(Ordering::Relaxed).max(1));
                }
            }

            let wt_session = if worktree {
                let ws = match WorktreeSession::create(&self.cwd, &call_id, &self.cancel) {
                    Ok(ws) => ws,
                    Err(e) => {
                        let msg = format!("Failed to create isolated git worktree: {e}");
                        return TargetRunResult::error(call_id, msg);
                    }
                };
                if let Some(seed) = &target.seed_patch {
                    if let Err(e) = ws.apply_seed_patch(seed) {
                        ws.abort();
                        return TargetRunResult::error(
                            call_id,
                            format!("Failed to apply carried patch {}: {e}", seed.display()),
                        );
                    }
                }
                Some(ws)
            } else {
                None
            };
            let exec_cwd = wt_session
                .as_ref()
                .map(|w| w.worktree_cwd.clone())
                .unwrap_or_else(|| self.cwd.clone());

            let prompt_text = target.prompt_override.as_deref().unwrap_or(base_prompt);
            let (mut effective_prompt, worker_system_patch) = match build_prompts(
                prompt_text,
                work_mode,
                self.project_rules,
                self.review_base.is_some(),
                handoff_from.map(|id| (id, policy.handoff_include_patch)),
                &self.context_files,
                &exec_cwd,
            ) {
                Ok(pair) => pair,
                Err(e) => {
                    if let Some(ws) = wt_session {
                        ws.abort();
                    }
                    let error = crate::debug_cli::redact_str(&e, &self.secrets);
                    return TargetRunResult {
                        receipt: None,
                        formatted: format!("[id={call_id} | status=failed]\n{error}"),
                        metrics: Default::default(),
                        child_metrics: Vec::new(),
                        call_id,
                        failed: true,
                        raw_body: error.into_owned(),
                    };
                }
            };

            effective_prompt.push_str("\n\n");
            effective_prompt.push_str(&execution_guidance(
                adapter.id(),
                work_mode,
                self.review_base.is_some(),
            ));

            if handle.fingerprint["_delegated_leaf"] == true {
                effective_prompt.push_str("\nYou are the final child. Complete the requested read-only task directly. Do not delegate.");
            }
            if handle.fingerprint["native_reader"] == true {
                effective_prompt.push_str("\nUse your native Agent tool with subagent_type reader to delegate this read-only task. Wait for the agent result. If unavailable report the failure.");
            }
            if let Some(route) = handle.fingerprint["delegate_to"].as_array() {
                let tool = if adapter.id() == "claude" {
                    "MCP tool mcp__subagents__delegate with prompt set to one string or an array of parallel task strings"
                } else {
                    r#"your bash tool with the command "$EXT_MODELS_CHILD_BIN" delegate --batch 'task one' 'task two' (one argument per child, never print the environment)"#
                };
                let width = crate::delegation::width();
                let batches = crate::delegation::rounds();
                effective_prompt.push_str(&format!("\nUp to {batches} batches of 1 to {width} parallel read-only children are available via {tool}. Maximum route {route:?}. All branches share a finite task budget. Stop when the task is solved or a budget limit is reached. Only delegate when requested or necessary. You decide whether to call it. When delegating, pass down the intended remaining work. Never simulate the result or use any other delegation mechanism."));
                if let Some(names) = handle.fingerprint["leaf_mcps"]
                    .as_array()
                    .filter(|names| !names.is_empty())
                {
                    let list = names
                        .iter()
                        .map(|name| name.as_str().unwrap())
                        .collect::<Vec<_>>()
                        .join(", ");
                    effective_prompt.push_str(&format!("\nDelegated final leaves have read-only access to MCPs: {list}. Offload noisy web, DOM, or search tasks to leaves so raw outputs stay out of your context."));
                }
            }
            let mut req = RunRequest {
                call_id: call_id.clone(),
                prompt: prompt_text.to_string(),
                effective_prompt,
                worker_system_patch,
                cwd: exec_cwd.clone(),
                mode: work_mode,
                project_rules: self.project_rules,
                capabilities: self.capabilities.clone(),
                provider: route.provider.clone(),
                model: route.model.clone(),
                effort: target.effort.clone(),
                service_tier: target.service_tier.clone(),
                session_id: resolved_sid,
                keep_session,
                review_base: self.review_base.clone(),
                worktree,
                timeout_ms: self.timeout_ms,
                idle_timeout_ms: self.idle_timeout_ms,
                max_chars: budget_chars,
            };

            // Orthogonal 4-stage CommandSpec pipeline: base -> headless_guard -> project_rules -> capabilities
            let mut spec = match adapter.build_base(&req) {
                Ok(s) => s,
                Err(e) => {
                    if let Some(ws) = wt_session {
                        ws.abort();
                    }
                    let error = crate::debug_cli::redact_str(&e, &self.secrets);
                    return TargetRunResult {
                        receipt: None,
                        formatted: format!("[id={call_id} | status=failed]\n{error}"),
                        metrics: Default::default(),
                        child_metrics: Vec::new(),
                        call_id,
                        failed: true,
                        raw_body: error.into_owned(),
                    };
                }
            };
            adapter.apply_headless_guard(&mut spec);
            adapter.apply_project_rules(self.project_rules, &req, &mut spec);
            let empty_inv = HarnessInventory::default();
            let inv = self.inventories.get(&route.harness).unwrap_or(&empty_inv);
            if let Err(e) = adapter.apply_capabilities(&self.capabilities, inv, &req, &mut spec) {
                return TargetRunResult::error(call_id, e);
            }
            if worktree {
                spec.env_remove
                    .extend(["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"].map(String::from));
            }

            #[cfg(unix)]
            let lease = match crate::delegation::attach(
                &mut spec,
                &handle,
                self.cancel.clone(),
                deadline,
                self.budget.clone(),
                Arc::clone(&collected_metrics),
            ) {
                Ok(lease) => lease,
                Err(e) => return TargetRunResult::error(call_id, e.to_string()),
            };
            let mut prep = Prepared {
                req: &mut req,
                spec: &mut spec,
                state: &mut state,
                handle: &handle,
                adapter: adapter.as_ref(),
                inventory: inv,
            };
            let finalize = |ws: WorktreeSession| {
                ws.finalize_until(gate, &|| {
                    handle.cancel.load(Ordering::Acquire)
                        || crate::sandbox::is_cancelled(&self.cancel)
                        || expired()
                })
            };
            let _schedule_scope = crate::sandbox::scheduler::scope(&handle.call_id);
            let turns = run_turns(
                &mut prep,
                deadline,
                self.cancel.clone(),
                self.max_auto_resumes,
            );
            #[cfg(unix)]
            drop(lease);
            if state.quota_limited || state.http_429 {
                crate::sandbox::scheduler::limited();
                catalog::record_quota(
                    &route.harness,
                    route
                        .provider
                        .as_deref()
                        .or(inv.default_provider.as_deref())
                        .unwrap_or("default"),
                    self.cooldown,
                );
            }
            let TurnsOutcome {
                exec: mut outcome,
                reply,
            } = match turns {
                Ok(result) => result,
                Err(mut e) => {
                    if !crate::sandbox::is_cancelled(&self.cancel)
                        && !handle.cancel.load(Ordering::Acquire)
                    {
                        if let Some(hint) =
                            recovery::publish(&route.harness, &req, &mut state, true)
                        {
                            e.push_str(&format!("\n[recovery] {hint}"));
                        }
                    }
                    if let Some(ws) = wt_session {
                        let summary = finalize(ws);
                        delivery_state = summary.delivery.state;
                        put_fields!(metadata; "delivery_state": delivery_state.label());
                        if let Some(path) = &summary.patch_path {
                            state.tracker.as_mut().expect("dispatch tracker").data["patch_path"] =
                                json!(path);
                            put_fields!(metadata; "patch": json!(path));
                        }
                        if let Some(path) = summary.patch_path {
                            e.push_str(&format!("\n[patch ready: `git apply {}`]", path.display()));
                        }
                        if let (Some(err), Some(path)) =
                            (summary.export_error, summary.preserved_worktree)
                        {
                            e.push_str(&format!(
                                "\n[worktree export error: {err}; checkout preserved at {}]",
                                path.display()
                            ));
                        }
                    }
                    crate::debug_cli::save_meta(&call_id, metadata, adapter.response_key_env());
                    let error = crate::debug_cli::redact_str(&e, &self.secrets);
                    let status_label = if crate::sandbox::is_cancelled(&self.cancel)
                        || handle.cancel.load(Ordering::Acquire)
                    {
                        "cancelled"
                    } else if expired() {
                        "timeout"
                    } else {
                        "failed"
                    };
                    return TargetRunResult {
                        receipt: None,
                        formatted: format!("[id={call_id} | status={status_label}]\n{error}"),
                        metrics: Default::default(),
                        child_metrics: Vec::new(),
                        call_id,
                        failed: true,
                        raw_body: if status_label == "timeout" {
                            format!("[status=timeout] {error}")
                        } else {
                            error.into_owned()
                        },
                    };
                }
            };

            let raw_reply = crate::debug_cli::redact_str(&reply, &self.secrets).into_owned();
            outcome.stderr_tail =
                crate::debug_cli::redact_str(&outcome.stderr_tail, &self.secrets).into_owned();
            let wt_summary = wt_session.map(finalize);
            outcome.timed_out |= expired();
            if let Some(wt) = &wt_summary {
                delivery_state = wt.delivery.state;
            }
            let direct_diff = if wt_summary.is_none() && work_mode != WorkMode::Plan {
                git_diff_stat(&exec_cwd)
            } else {
                None
            };

            let execution_state = if outcome.cancelled {
                "cancelled"
            } else if outcome.timed_out {
                "timeout"
            } else if outcome.idle_timed_out {
                "idle_timeout"
            } else if state.is_error || outcome.exit_code != 0 {
                "failed"
            } else {
                "completed"
            };
            let failed = execution_state != "completed" || delivery_state.blocks();
            let validation_error = if failed {
                None
            } else {
                target
                    .validations
                    .iter()
                    .find_map(|rule| crate::swarm::pipeline::validate(rule, &raw_reply))
            };
            let failed = failed || validation_error.is_some();
            if let Some(err) = &validation_error {
                state.observe(UiEvent::Error(&err.to_string()));
            }

            if keep_session && !failed {
                if let Some(ref sid) = state.session_id {
                    if let Ok(mut tbl) = session_table().write() {
                        tbl.insert((route.harness.clone(), self.cwd.clone()), sid.clone());
                    }
                }
            }

            let metrics = crate::usage::CallMetrics::finalize(
                std::mem::take(&mut state.usage),
                outcome.duration_ms,
                outcome.queue_ms,
                outcome.spawned_at,
                state.first_output_at,
                state.last_output_at,
                state.output_events,
                spec.stdin_data.as_deref().unwrap_or(&req.effective_prompt),
                &raw_reply,
            );
            #[cfg(unix)]
            crate::delegation::record(&handle, &metrics.usage);
            if let Some(budget) = &self.budget {
                budget.complete(&metrics);
            }
            crate::metrics::record_usage(&metrics);
            let (timing, usage) = metrics.to_meta_json();
            put_fields!(metadata; "timing": timing,
                "usage": usage);
            let no_stdout = raw_reply.trim().is_empty();
            if !failed && !no_stdout {
                if let Some(sink) = &state.events {
                    sink.metadata(json!({"type":"report_received"}));
                }
            }
            let mut full_body = if outcome.idle_timed_out && no_stdout {
                format!(
                "(idle_timeout after {}ms with no stdout; stderr may only contain startup warnings; increase idle_timeout_ms for slow reasoning models)",
                self.idle_timeout_ms
            )
            } else if failed && no_stdout {
                format!("(no stdout; stderr: {})", outcome.stderr_tail)
            } else {
                raw_reply
            };

            if failed
                && !outcome.stderr_tail.is_empty()
                && !full_body.contains(&outcome.stderr_tail)
            {
                full_body.push_str("\n\n[stderr tail]\n");
                full_body.push_str(&outcome.stderr_tail);
            }

            if let Some(error) = &state.freehand.protocol_error {
                full_body.push_str(&format!("\n\n[protocol error]\n{error}"));
            }
            let display_body = if !failed && no_stdout {
                "(completed with empty stdout)"
            } else {
                &full_body
            };
            let (budgeted_body, saved_path) =
                persist_and_budget(&call_id, &route.harness, display_body, budget_chars);

            if outcome.timed_out || outcome.idle_timed_out {
                self.timed_out.store(true, Ordering::Relaxed);
            }

            let mut meta = vec![
                format!("id={call_id}"),
                format!("harness={}", route.harness),
            ];
            if let Some(ref p) = route.provider {
                meta.push(format!("provider={p}"));
            }
            let hint = if outcome.cancelled {
                None
            } else {
                recovery::publish(&route.harness, &req, &mut state, failed)
            };
            if let Some(settings) = &state.codex_thread_settings {
                meta.push(settings.clone());
            }
            if route.harness == "freehand" {
                if let Some(e) = &req.effort {
                    meta.push(format!("requested_effort={e}"));
                }
                if let Some(e) = &state.freehand.initial_effort {
                    meta.push(format!("initial_session_effort={e}"));
                }
                if let Some(usage) = &state.freehand.usage {
                    meta.push(usage.clone());
                }
            }
            if state.auto_resumes > 0 {
                meta.push(format!("auto_resumes={}", state.auto_resumes));
            }
            if !keep_session {
                meta.push("session=temporary".into());
            }
            let model = state.used_model.as_deref().or(route.model.as_deref());
            if let Some(m) = model {
                put_fields!(metadata; "model": m);
                meta.push(format!("model={m}"));
            }
            if let Some(sid) = &state.session_id {
                meta.push(format!("session_id={sid}"));
            }
            meta.push(format!("{}ms", outcome.duration_ms));
            meta.extend(metrics.inline_fields());
            meta.push(format!(
                "execution={execution_state} | delivery={}",
                delivery_state.label()
            ));
            put_fields!(metadata; "execution_state": execution_state,
                "delivery_state": delivery_state.label());
            let status_label = if outcome.cancelled {
                meta.push("status=cancelled".into());
                "cancelled"
            } else if outcome.timed_out {
                meta.push("status=timeout".into());
                "timeout"
            } else if outcome.idle_timed_out {
                meta.push("status=idle_timeout".into());
                "idle_timeout"
            } else if failed {
                meta.push(format!("exit={}", outcome.exit_code));
                "failed"
            } else {
                "success"
            };
            if let Err(e) = crate::usage::record_call(
                &call_id,
                &route.harness,
                route.provider.as_deref(),
                model,
                status_label,
                &metrics,
            ) {
                put_fields!(metadata; "usage_ledger_error": e.to_string());
                crate::observability::event(
                    "warn",
                    "usage_ledger_error",
                    || json!({"call_id":call_id,"error":e.to_string()}),
                );
            }
            if let Some(ref p) = saved_path {
                meta.push(format!("artifact={}", p.display()));
                put_fields!(metadata; "artifact": json!(p));
            }
            put_fields!(metadata; "duration_ms": outcome.duration_ms,
                "exit_code": outcome.exit_code,
                "failed": failed,
                "status": status_label);

            let mut out = format!("[{}]\n", meta.join(" | "));
            if let Some(hint) = hint {
                out.push_str(&format!("[recovery] {hint}\n"));
            }
            if let Some(note) = route.note {
                out.push_str(&format!("[route: {note}]\n"));
            }
            out.push('\n');
            out.push_str(&budgeted_body);
            if let Some(err) = &validation_error {
                out.push_str(&format!("\n{err}"));
            }

            let stat = wt_summary
                .as_ref()
                .map(|wt| wt.diff_stat.as_str())
                .or(direct_diff.as_deref())
                .unwrap_or("");
            let diff_stat =
                crate::debug_cli::redact_str(&stat[..stat.floor_char_boundary(256)], &self.secrets)
                    .into_owned();
            if let Some(wt) = &wt_summary {
                if !wt.delivery.out_of_scope_files.is_empty() {
                    out.push_str(&format!(
                        "\n[scope warning: {} out-of-scope files; see patch manifest]",
                        wt.delivery.out_of_scope_files.len()
                    ));
                }
                if wt.skipped_untracked > 0 {
                    out.push_str(&format!(
                    "\n\n[worktree note: skipped {} untracked item(s) (symlinks, >2 MiB, or >50 file cap)]",
                    wt.skipped_untracked
                ));
                }
                if let Some(err) = &wt.export_error {
                    let kept = wt
                        .preserved_worktree
                        .as_ref()
                        .map_or_else(String::new, |p| {
                            format!("; checkout preserved at {}", p.display())
                        });
                    out.push_str(&format!("\n\n[worktree export error: {err}{kept}]"));
                } else {
                    if !wt.diff_stat.is_empty() {
                        out.push_str(&format!("\n\n[worktree diff]\n{}", wt.diff_stat));
                    }
                    if let Some(pp) = &wt.patch_path {
                        put_fields!(metadata; "patch": json!(pp));
                        out.push_str(&format!("\n[patch ready: `git apply {}`]", pp.display()));
                    }
                }
            } else if let Some(st) = direct_diff {
                out.push_str(&format!("\n\n[workspace git status]\n{st}"));
            }

            let slot = &mut state.tracker.as_mut().expect("dispatch tracker").data;
            put_fields!(slot; "state": if failed { status_label } else { "completed" },
                "execution_state": execution_state,
                "delivery_state": delivery_state.label(),
                "tps": metrics.tps,
                "artifact_path": metadata["artifact"].clone(),
                "patch_path": metadata["patch"].clone(),
                "ttft_ms": metrics.ttft_ms,
                "tokens_in": metrics.usage.input_tokens,
                "tokens_out": metrics.usage.output_tokens,
                "tokens_estimated": metrics.estimated);
            state
                .tracker
                .as_mut()
                .expect("dispatch tracker")
                .set_model(model);
            crate::debug_cli::save_meta(&call_id, metadata, adapter.response_key_env());
            if let Some(progress) = &self.progress {
                progress.inc_completed();
            }

            let mut receipt = TargetReceipt {
                execution: execution_state,
                delivery: delivery_state,
                diff_stat,
                validation_failed: validation_error.is_some(),
                artifact_path: saved_path,
                patch_path: None,
                export_error: None,
                preserved_worktree: None,
                out_of_scope_count: 0,
                out_of_scope_preview: Vec::new(),
                verify_requested: policy.verifier.is_some(),
                verify_status: "none",
                verify_exit_code: None,
                verify_output_tail: String::new(),
            };
            if let Some(wt) = wt_summary {
                let redact = |s: &str| crate::debug_cli::redact_str(s, &self.secrets).into_owned();
                receipt.patch_path = wt.patch_path;
                receipt.export_error = wt.export_error.as_deref().map(redact);
                receipt.preserved_worktree = wt.preserved_worktree;
                receipt.out_of_scope_count = wt.delivery.out_of_scope_files.len();
                receipt.out_of_scope_preview = wt
                    .delivery
                    .out_of_scope_files
                    .iter()
                    .take(4)
                    .map(|name| crate::stream::truncate_chars(&redact(name), 128).to_owned())
                    .collect();
                receipt.verify_status = wt.delivery.verify_status;
                if receipt.verify_requested {
                    receipt.verify_exit_code = wt.delivery.verify_exit_code;
                    let tail = redact(&wt.delivery.verify_output_tail);
                    let offset = tail.char_indices().rev().nth(499).map_or(0, |(i, _)| i);
                    receipt.verify_output_tail = tail[offset..].to_owned();
                }
            }
            TargetRunResult {
                receipt: Some(receipt),
                metrics,
                child_metrics: Vec::new(),
                call_id,
                failed,
                raw_body: full_body,
                formatted: out,
            }
        })();
        #[cfg(unix)]
        {
            result.child_metrics = std::mem::take(&mut *collected_metrics.lock().unwrap());
        }
        result.formatted =
            crate::debug_cli::redact_str(&result.formatted, &self.secrets).into_owned();
        result.raw_body =
            crate::debug_cli::redact_str(&result.raw_body, &self.secrets).into_owned();
        let tracker = state.tracker.as_mut().expect("dispatch tracker");
        let cancelled = registered
            .as_ref()
            .is_some_and(|handle| handle.cancel.load(Ordering::Acquire))
            || crate::sandbox::is_cancelled(&self.cancel);
        if cancelled {
            result.failed = true;
            if let Some(receipt) = &mut result.receipt {
                receipt.execution = "cancelled";
                tracker.data["state"] = "cancelled".into();
                tracker.data["execution_state"] = "cancelled".into();
            }
        }
        if tracker.data["state"] == "running" {
            tracker.data["state"] = if cancelled {
                "cancelled"
            } else if result.raw_body.starts_with("[status=timeout]") {
                "timeout"
            } else {
                "failed"
            }
            .into();
            tracker.data["execution_state"] = tracker.data["state"].clone();
            tracker.data["delivery_state"] = delivery_state.label().into();
            result.formatted.push_str(&format!(
                "\n[execution={} | delivery={}]",
                tracker.data["state"].as_str().expect("slot state"),
                delivery_state.label()
            ));
            if let Err(err) = tracker.observe(UiEvent::Error(&result.raw_body)) {
                state.projection_error = Some(err);
            }
        } else if let Err(err) = tracker.flush() {
            state.projection_error = Some(err);
        }
        if let Some(err) = state.projection_error {
            result.failed = true;
            result.formatted.push_str(&format!("\n{err}"));
        }
        if registered.is_none() {
            self.rejected(index, &result.formatted);
        }
        if let Some(handle) = registered {
            let sink = handle.events.as_ref().expect("registered journal");
            let status = if cancelled {
                RunStatus::Cancelled
            } else if matches!(
                tracker.data["execution_state"].as_str(),
                Some("timeout" | "idle_timeout")
            ) {
                RunStatus::TimedOut
            } else if result.failed {
                RunStatus::Failed
            } else {
                RunStatus::Completed
            };
            if result.failed {
                sink.emit(AgentEvent::Log {
                    text: result.raw_body.clone(),
                });
            }
            if self.ready.is_some() {
                if let Err(e) = crate::stream::write_artifact_bytes(
                    &format!("{}.report", handle.call_id),
                    result.formatted.as_bytes(),
                ) {
                    sink.emit(AgentEvent::Log { text: e });
                }
            }
            let (timing, usage) = result.metrics.to_meta_json();
            {
                // Cancellation deliberately skips recovery::publish. Keep the
                // display link without giving a cancelled run a resume action.
                let mut journal = sink.journal();
                journal.metrics = Some(object!("timing":timing,"usage":usage));
                journal.session_key = state
                    .session_id
                    .as_deref()
                    .filter(|sid| keep_session && native_session(&handle.harness, sid).is_some())
                    .map(crate::events::session_key);
            }
            handle.update_status(
                status,
                Some(AgentEvent::Status {
                    state: status.status_str().into(),
                    execution_state: tracker.data["execution_state"]
                        .as_str()
                        .expect("slot state")
                        .into(),
                    delivery_state,
                    has_patch: tracker.data["patch_path"].is_string(),
                    duration_ms: start.elapsed().as_millis() as u64,
                }),
            );
            let journal = sink.journal();
            if let Some(err) = journal.error() {
                result.failed = true;
                result.formatted.push_str(&format!("\njournal: {err}"));
            }
        }
        result
    }
}

struct Prepared<'a> {
    req: &'a mut RunRequest,
    spec: &'a mut CommandSpec,
    state: &'a mut ParseState,
    handle: &'a Arc<RunHandle>,
    adapter: &'a dyn HarnessAdapter,
    inventory: &'a HarnessInventory,
}
struct TurnsOutcome {
    exec: ExecOutcome,
    reply: String,
}

fn run_turns(
    prep: &mut Prepared<'_>,
    deadline: Option<Instant>,
    dispatch_cancel: Arc<AtomicBool>,
    max_auto_resumes: u8,
) -> Result<TurnsOutcome, String> {
    let start = Instant::now();

    let handle = prep.handle.clone();
    let mut pending_followup: Vec<SteerMsg> = Vec::new();
    let original_task = crate::stream::truncate_chars(&prep.req.prompt, 4096).to_owned();
    loop {
        if crate::sandbox::is_cancelled(&dispatch_cancel) || handle.cancel.load(Ordering::Acquire) {
            return Err("cancelled before worker launch".into());
        }
        let turns_before = prep.state.turn_no;
        if let Some(sink) = &prep.state.events {
            let req = &prep.req;
            let tier = (prep.adapter.id() == "codex")
                .then_some(req.service_tier.as_deref())
                .flatten();
            let model = req
                .model
                .as_deref()
                .or_else(|| prep.adapter.requested_default_model());
            sink.observe(|rec, _| {
                rec.begin_config(model, req.effort.as_deref(), tier, req.session_id.is_some());
                rec.seed_prompt(&req.prompt);
                true
            });
        }
        let app_outcome =
            if prep.adapter.id() == "codex" && handle.steering_mode() == Steering::Live {
                codex_app_server::run(
                    prep.req,
                    prep.spec,
                    prep.state,
                    &handle,
                    deadline,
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
                let result = run_cli_turn(prep, deadline, dispatch_cancel.clone());
                let delivery = match &result {
                    Ok(e) if e.cancelled || e.timed_out || e.idle_timed_out => "unconfirmed",
                    Ok(_) => "next_turn",
                    Err(_) => "undelivered",
                };
                for msg in pending_followup.drain(..) {
                    prep.state.emit(AgentEvent::Steer {
                        text: msg.text,
                        queued_seq: msg.queued_seq,
                        delivery: delivery.into(),
                    });
                }
                result?
            }
        };
        if prep.adapter.expects_final_envelope()
            && !prep.state.saw_final_envelope
            && !exec.cancelled
            && !exec.timed_out
            && !exec.idle_timed_out
            && exec.exit_code == 0
        {
            prep.state.is_error = true;
            prep.state
                .record_result("structured stdout ended without terminal result envelope");
        }
        if prep.state.codex_diagnostic && !exec.idle_timed_out {
            prep.state.is_error = true;
        }
        exec.duration_ms = start.elapsed().as_millis() as u64;
        if dispatch_cancel.load(Ordering::Acquire) || handle.cancel.load(Ordering::Acquire) {
            exec.cancelled = true;
        }
        let reply = turn_reply(prep.spec, prep.state);
        if recovery::can_retry(prep, &exec, turns_before, max_auto_resumes, deadline) {
            let state = &mut *prep.state;
            state.auto_resumes += 1;
            if let Some(sink) = &state.events {
                sink.next_attempt();
            }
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
                    queued_seq: None,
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
            || prep.state.is_error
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
    let handle = prep.handle;
    let state = &mut *prep.state;
    let target_cancel = handle.cancel.clone();
    let mut live = cfg!(unix) && prep.adapter.id() == "claude";
    let mut awaiting_replay = None;
    if live {
        state.claude_replayed_user = None;
        state.session_id = prep
            .req
            .session_id
            .clone()
            .filter(|s| !s.eq_ignore_ascii_case("last"));
    }
    let persistent = prep.req.keep_session;
    let harness = prep.adapter.id().to_owned();
    let parser = prep
        .adapter
        .output_parser(prep.spec)
        .unwrap_or(prep.adapter);
    run_supervised_live(
        prep.spec,
        deadline,
        Duration::from_millis(prep.req.idle_timeout_ms),
        parser.max_stdout_line_bytes(),
        live,
        Box::new(move || {
            target_cancel.load(Ordering::Acquire) || dispatch_cancel.load(Ordering::Acquire)
        }),
        &mut |line, stdin| {
            let completed = state.turn_no;
            if let Some((line, truncated)) = line {
                parser.on_stdout_line_bounded(line, truncated, state);
                state.announce_session(&harness, persistent);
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
                    queued_seq: msg.queued_seq,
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
            let cap = (crate::alloc_cap::hard_limit_bytes() / 8).clamp(256 * 1024, 2 * 1024 * 1024);
            let text = read_file_capped(p, cap).ok();
            let _ = fs::remove_file(p);
            text
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(text) = &file_msg {
        state.observe(UiEvent::ReplyReplace(text));
    }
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
    let state = &mut *prep.state;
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
    let mut spec = prep.adapter.build_base(req)?;
    prep.adapter.apply_headless_guard(&mut spec);
    prep.adapter
        .apply_project_rules(req.project_rules, req, &mut spec);
    prep.adapter
        .apply_capabilities(&req.capabilities, prep.inventory, req, &mut spec)?;
    if req.worktree {
        spec.env_remove
            .extend(["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"].map(String::from));
    }
    *prep.spec = spec;
    state.raw_tail = TailBuffer::new(32 * 1024);
    state.last_message = None;
    state.used_model = None;
    state.codex_thread_settings = None;
    state.codex_diagnostic = false;
    state.saw_final_envelope = false;
    state.freehand = Default::default();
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
        "gemini" => "gemini --resume",
        "antigravity" => "agy --conversation",
        "trae" if discovery::bins().trae_is_legacy => "traecli --resume",
        "trae" => "traecli resume",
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

fn parse_targets(
    args: &Value,
    base: &DeliveryPolicy,
    cwd: &Path,
    worktree: bool,
) -> Result<Vec<DispatchTarget>, RichError> {
    let name = |t: &Value| {
        t.get("task_name")
            .or_else(|| args.get("task_name"))
            .map(|v| {
                v.as_str()
                    .and_then(|s| crate::task_info::validate_name(s).ok())
                    .ok_or_else(|| {
                        RichError::new(ErrorKind::InvalidInput, "Invalid task_name".to_string())
                    })
            })
            .transpose()
    };
    let model = |target: &Value| -> Result<Option<String>, RichError> {
        match target.get("model") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(name))
                if !name.trim().is_empty() && !name.contains(char::is_control) =>
            {
                Ok(Some(name.trim().to_owned()))
            }
            _ => Err(RichError::new(
                ErrorKind::InvalidInput,
                "Invalid model: expected a non-empty model name without control characters",
            )),
        }
    };
    let setting = |t: &Value, k: &str| -> Result<Option<String>, RichError> {
        match t.get(k).unwrap_or(&args[k]) {
            Value::Null => Ok(None),
            Value::String(v) if v.trim().is_empty() => Ok(None),
            Value::String(v)
                if v.trim().len() <= 32
                    && v.trim()
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
            {
                Ok(Some(v.trim().into()))
            }
            _ => Err(RichError::new(
                ErrorKind::InvalidInput,
                format!("Invalid {k}: expected a short identifier"),
            )),
        }
    };
    if let Some(arr) = args.get("targets").and_then(Value::as_array) {
        if !arr.is_empty() {
            return arr
                .iter()
                .map(|t| {
                    Ok(DispatchTarget {
                        task_name: name(t)?,
                        mode: None,
                        worktree: None,
                        policy: Some(DeliveryPolicy::parse(t, base, cwd, worktree)?),
                        validations: Vec::new(),
                        harness: t
                            .get("harness")
                            .and_then(Value::as_str)
                            .map(canonical_harness_id),
                        provider: t.get("provider").and_then(Value::as_str).map(String::from),
                        model: model(t)?,
                        service_tier: setting(t, "service_tier")?,
                        effort: setting(t, "effort")?,
                        prompt_override: t.get("prompt").and_then(Value::as_str).map(String::from),
                        delegate_to: None,
                        leaf_mcps: None,
                        seed_patch: None,
                    })
                })
                .collect();
        }
    }
    let names = |key: &str| {
        args[key].as_array().map(|values| {
            values
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        })
    };
    Ok(vec![DispatchTarget {
        task_name: name(args)?,
        mode: None,
        worktree: None,
        policy: None,
        validations: Vec::new(),
        harness: args
            .get("harness")
            .and_then(Value::as_str)
            .map(canonical_harness_id),
        provider: args
            .get("provider")
            .and_then(Value::as_str)
            .map(String::from),
        model: model(args)?,
        service_tier: setting(args, "service_tier")?,
        effort: setting(args, "effort")?,
        prompt_override: None,
        delegate_to: names("delegate_to"),
        leaf_mcps: names("leaf_mcps"),
        seed_patch: None,
    }])
}

/// Build the `status` JSON report (capabilities, models, providers, and live Rust heap stats).
pub fn build_status_report(cwd: &Path, probe_models: bool) -> String {
    build_status_report_with_options(cwd, probe_models, false)
}

/// Build the `status` JSON report with optional cumulative process metrics.
pub fn build_status_report_with_options(
    cwd: &Path,
    probe_models: bool,
    include_metrics: bool,
) -> String {
    let adapters = registry();
    let mut inventories = scan_registered_inventories(cwd, probe_models, &adapters);
    let (cur_kb, peak_kb, limit_kb) = heap_stats_kb();

    let mut harnesses_json = Vec::with_capacity(adapters.len());
    for a in &adapters {
        let inv = inventories.remove(a.id()).unwrap_or_default();
        let mut entry = object!(
            "harness": a.id(),
            "ready": a.is_available(),
            "binary": a.binary_display(),
            "strengths": a.strengths(),
            "auth_mode": inv.auth_mode,
            "default_provider": inv.default_provider,
            "default_model": inv.default_model,
            "providers": json!(inv.providers),
            "mcps": inv.mcps,
            "plugins": inv.plugins,
        );
        if a.id() == "codex"
            && a.is_available()
            && discovery::bins()
                .codex
                .as_ref()
                .is_some_and(|p| p.to_string_lossy() == a.binary_display())
        {
            entry["binary_source"] = discovery::bins().codex_source.into();
            if let Some(version) = discovery::codex_version() {
                entry["binary_version"] = version.into();
            }
        }
        harnesses_json.push(entry);
    }

    let mut report = json!({
        "hub_version": env!("CARGO_PKG_VERSION"),
        "heap_kb": {
            "current": cur_kb,
            "peak": peak_kb,
            "hard_limit": limit_kb,
        },
        "harnesses": harnesses_json,
    });
    #[cfg(unix)]
    if crate::a2a::enabled() {
        report["a2a"] = crate::a2a::request("status", &json!({}))
            .unwrap_or_else(|error| json!({"ready":false,"reason":error}));
    }
    catalog::add_cooldowns(&mut report);
    if include_metrics {
        report["metrics"] = crate::metrics::snapshot();
        report["metrics"]["usage_history"] = crate::usage::summary_json(&crate::usage::summarize(
            &crate::usage::UsageQuery::for_status(),
        ));
    }
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
}
