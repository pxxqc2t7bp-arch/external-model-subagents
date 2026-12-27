use crate::store::{AdeStore, VersionedEnvelope};
use crate::{
    json_string_vec, now_ms, sha256_hex, AdeError, AdeErrorKind, AdeResult, EvidenceCard,
    ExecutionTier, ScopePolicy,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const WORKFLOW_FILE: &str = "workflow.json";
const DEFAULT_FIX_ATTEMPTS: u32 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TodoStatus {
    #[default]
    Pending,
    Ready,
    Claimed,
    Verifying,
    Done,
    Failed,
    Cancelled,
    Blocked,
    Interrupted,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Claimed => "claimed",
            Self::Verifying => "verifying",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn parse(raw: &str) -> AdeResult<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "ready" => Ok(Self::Ready),
            "claimed" => Ok(Self::Claimed),
            "verifying" => Ok(Self::Verifying),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "blocked" => Ok(Self::Blocked),
            "interrupted" => Ok(Self::Interrupted),
            _ => Err(invalid(format!("unknown todo status: {raw}"))),
        }
    }

    fn running(self) -> bool {
        matches!(self, Self::Claimed | Self::Verifying)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub scope: ScopePolicy,
    pub verify_command: Option<String>,
    pub status: TodoStatus,
    pub worker_pid: Option<u32>,
    pub claim_generation: u64,
    pub session_id: Option<String>,
    pub patch_path: Option<String>,
    pub evidence: Option<EvidenceCard>,
    pub fix_attempts: u32,
    pub max_fix_attempts: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl Default for QuickTask {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            prompt: String::new(),
            scope: ScopePolicy::default(),
            verify_command: None,
            status: TodoStatus::Pending,
            worker_pid: None,
            claim_generation: 0,
            session_id: None,
            patch_path: None,
            evidence: None,
            fix_attempts: 0,
            max_fix_attempts: DEFAULT_FIX_ATTEMPTS,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }
}

impl QuickTask {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "prompt": self.prompt, "scope": self.scope.to_json(),
            "verify_command": self.verify_command, "status": self.status.as_str(),
            "worker_pid": self.worker_pid, "claim_generation": self.claim_generation,
            "session_id": self.session_id, "patch_path": self.patch_path,
            "evidence": self.evidence.as_ref().map(EvidenceCard::to_json), "fix_attempts": self.fix_attempts,
            "max_fix_attempts": self.max_fix_attempts, "created_at_ms": self.created_at_ms,
            "updated_at_ms": self.updated_at_ms,
        })
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            id: required_str(value, "id")?.to_owned(),
            title: required_str(value, "title")?.to_owned(),
            prompt: required_str(value, "prompt")?.to_owned(),
            scope: ScopePolicy::from_json(&value["scope"]),
            verify_command: optional_str(value, "verify_command")?,
            status: TodoStatus::parse(required_str(value, "status")?)?,
            worker_pid: optional_u32(value, "worker_pid")?,
            claim_generation: claim_generation(value)?,
            session_id: optional_str(value, "session_id")?,
            patch_path: optional_str(value, "patch_path")?,
            evidence: optional_json(value, "evidence", EvidenceCard::from_json)?,
            fix_attempts: optional_u32(value, "fix_attempts")?.unwrap_or(0),
            max_fix_attempts: optional_u32(value, "max_fix_attempts")?
                .unwrap_or(DEFAULT_FIX_ATTEMPTS),
            created_at_ms: required_u64(value, "created_at_ms")?,
            updated_at_ms: required_u64(value, "updated_at_ms")?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanApproval {
    pub approved_plan_sha256: String,
    pub base_tree_oid: Option<String>,
    pub approved_by: String,
    pub approved_at_ms: u64,
}

impl PlanApproval {
    fn to_json(&self) -> Value {
        json!({
            "approved_plan_sha256": self.approved_plan_sha256, "approved_by": self.approved_by,
            "approved_at_ms": self.approved_at_ms, "base_tree_oid": self.base_tree_oid,
        })
    }

    fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            approved_plan_sha256: required_str(value, "approved_plan_sha256")?.to_owned(),
            base_tree_oid: optional_str(value, "base_tree_oid")?,
            approved_by: required_str(value, "approved_by")?.to_owned(),
            approved_at_ms: required_u64(value, "approved_at_ms")?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoItem {
    pub id: String,
    pub title: String,
    pub description: String,
    pub depends_on: Vec<String>,
    pub scope: ScopePolicy,
    pub verify_command: Option<String>,
    pub status: TodoStatus,
    pub claimed_by: Option<String>,
    pub worker_pid: Option<u32>,
    pub session_id: Option<String>,
    pub fix_attempts: u32,
    pub patch_path: Option<String>,
    pub evidence: Option<EvidenceCard>,
    pub open_risks: Vec<String>,
}

impl TodoItem {
    fn definition_json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "description": self.description,
            "depends_on": self.depends_on, "scope": self.scope.to_json(), "verify_command": self.verify_command,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = self.definition_json();
        value["status"] = json!(self.status.as_str());
        value["claimed_by"] = json!(self.claimed_by);
        value["worker_pid"] = json!(self.worker_pid);
        value["session_id"] = json!(self.session_id);
        value["fix_attempts"] = json!(self.fix_attempts);
        value["patch_path"] = json!(self.patch_path);
        value["evidence"] = json!(self.evidence.as_ref().map(EvidenceCard::to_json));
        value["open_risks"] = json!(self.open_risks);
        value
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            id: required_str(value, "id")?.to_owned(),
            title: required_str(value, "title")?.to_owned(),
            description: required_str(value, "description")?.to_owned(),
            depends_on: if value.get("depends_on").is_some() {
                json_items(value, "depends_on", |item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("depends_on entries must be strings"))
                })?
            } else {
                Vec::new()
            },
            scope: ScopePolicy::from_json(&value["scope"]),
            verify_command: optional_str(value, "verify_command")?,
            status: TodoStatus::parse(required_str(value, "status")?)?,
            claimed_by: optional_str(value, "claimed_by")?,
            worker_pid: optional_u32(value, "worker_pid")?,
            session_id: optional_str(value, "session_id")?,
            fix_attempts: optional_u32(value, "fix_attempts")?.unwrap_or(0),
            patch_path: optional_str(value, "patch_path")?,
            evidence: optional_json(value, "evidence", EvidenceCard::from_json)?,
            open_risks: json_string_vec(value.get("open_risks")),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdePlan {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub rev: u64,
    pub plan_sha256: String,
    pub approval: Option<PlanApproval>,
    pub root_scope: ScopePolicy,
    pub todos: Vec<TodoItem>,
    pub max_fix_attempts: u32,
}

impl Default for AdePlan {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            goal: String::new(),
            rev: 0,
            plan_sha256: String::new(),
            approval: None,
            root_scope: ScopePolicy::default(),
            todos: Vec::new(),
            max_fix_attempts: DEFAULT_FIX_ATTEMPTS,
        }
    }
}

impl AdePlan {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "goal": self.goal, "rev": self.rev,
            "plan_sha256": self.plan_sha256, "approval": self.approval.as_ref().map(PlanApproval::to_json),
            "root_scope": self.root_scope.to_json(), "todos": self.todos.iter().map(TodoItem::to_json).collect::<Vec<_>>(),
            "max_fix_attempts": self.max_fix_attempts,
        })
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        Ok(Self {
            id: required_str(value, "id")?.to_owned(),
            title: required_str(value, "title")?.to_owned(),
            goal: required_str(value, "goal")?.to_owned(),
            rev: required_u64(value, "rev")?,
            plan_sha256: required_str(value, "plan_sha256")?.to_owned(),
            approval: optional_json(value, "approval", PlanApproval::from_json)?,
            root_scope: ScopePolicy::from_json(&value["root_scope"]),
            todos: json_items(value, "todos", TodoItem::from_json)?,
            max_fix_attempts: optional_u32(value, "max_fix_attempts")?
                .unwrap_or(DEFAULT_FIX_ATTEMPTS),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowState {
    pub active_tier: ExecutionTier,
    pub quick_tasks: Vec<QuickTask>,
    pub plan: Option<AdePlan>,
    todo_claim_generations: HashMap<String, u64>,
}

impl Default for WorkflowState {
    fn default() -> Self {
        Self {
            active_tier: ExecutionTier::Chat,
            quick_tasks: Vec::new(),
            plan: None,
            todo_claim_generations: HashMap::new(),
        }
    }
}

impl WorkflowState {
    pub fn to_json(&self) -> Value {
        let mut plan = self.plan.as_ref().map_or(Value::Null, AdePlan::to_json);
        if let Some(todos) = plan.get_mut("todos").and_then(Value::as_array_mut) {
            for todo in todos {
                let generation = self.todo_claim_generation(todo["id"].as_str().expect("todo ID"));
                todo["claim_generation"] = generation.into();
            }
        }
        json!({
            "active_tier": self.active_tier.as_str(),
            "quick_tasks": self.quick_tasks.iter().map(QuickTask::to_json).collect::<Vec<_>>(),
            "plan": plan,
        })
    }

    pub fn from_json(value: &Value) -> AdeResult<Self> {
        let plan = optional_json(value, "plan", AdePlan::from_json)?;
        let mut todo_claim_generations = HashMap::new();
        if let Some(plan) = &plan {
            let todos = value["plan"]["todos"].as_array().expect("parsed todos");
            for (item, todo) in todos.iter().zip(&plan.todos) {
                let generation = claim_generation(item)?;
                if generation != 0 {
                    todo_claim_generations.insert(todo.id.clone(), generation);
                }
            }
        }
        Ok(Self {
            active_tier: ExecutionTier::parse(required_str(value, "active_tier")?)?,
            quick_tasks: json_items(value, "quick_tasks", QuickTask::from_json)?,
            plan,
            todo_claim_generations,
        })
    }

    pub fn todo_claim_generation(&self, id: &str) -> u64 {
        self.todo_claim_generations.get(id).copied().unwrap_or(0)
    }

    pub fn update(
        store: &AdeStore,
        expected_rev: Option<u64>,
        request_id: Option<&str>,
        change: impl FnOnce(&mut Self) -> AdeResult<()>,
    ) -> AdeResult<VersionedEnvelope> {
        store.cas_update(WORKFLOW_FILE, expected_rev, request_id, |payload| {
            let mut state = if payload.is_null() {
                Self::default()
            } else {
                Self::from_json(&payload)?
            };
            change(&mut state)?;
            Ok(state.to_json())
        })
    }

    pub fn upsert_plan(&mut self, mut plan: AdePlan, workspace_root: &Path) -> AdeResult<()> {
        for todo in &plan.todos {
            validate_task_id(&todo.id)?;
            validate_verify_command(todo.verify_command.as_deref())?;
        }
        let graph = PlanGraph::new(&plan.todos)?;
        let order = graph.topological_order()?;
        let case_insensitive = is_case_insensitive_fs(workspace_root);
        let root = canonical_root(workspace_root)?;
        let scopes = plan
            .todos
            .iter()
            .map(|todo| {
                validate_child_convergence(&plan.root_scope, &todo.scope, case_insensitive)?;
                resolved_scope(&root, &todo.scope, case_insensitive)
            })
            .collect::<AdeResult<Vec<_>>>()?;
        for (position, &index) in order.iter().enumerate() {
            let ancestors = graph.ancestors(index);
            for &other in &order[..position] {
                if !ancestors.contains(&other)
                    && normalized_paths_overlap(&scopes[index], &scopes[other])
                {
                    return Err(scope_error(format!(
                        "parallel todo paths overlap: {} and {}",
                        plan.todos[index].id, plan.todos[other].id
                    )));
                }
            }
        }

        plan.plan_sha256 = compute_plan_sha256(&plan);
        match &self.plan {
            Some(previous) if compute_plan_sha256(previous) == plan.plan_sha256 => {
                if previous.plan_sha256 != plan.plan_sha256 {
                    let previous = self.plan_mut()?;
                    previous.plan_sha256 = plan.plan_sha256;
                    previous.approval = None;
                }
                self.active_tier = ExecutionTier::Plan;
                return Ok(());
            }
            Some(previous) => {
                plan.rev = previous
                    .rev
                    .checked_add(1)
                    .ok_or_else(|| conflict("plan revision exhausted"))?;
                plan.approval = None;
            }
            None => {
                plan.rev = plan.rev.max(1);
                plan.approval = None;
            }
        }
        graph.refresh_dependencies(&mut plan.todos, &order);
        self.todo_claim_generations
            .retain(|id, _| plan.todos.iter().any(|todo| todo.id == *id));
        self.plan = Some(plan);
        self.active_tier = ExecutionTier::Plan;
        Ok(())
    }

    pub fn approve_plan(
        &mut self,
        approver: &str,
        now: u64,
        base_tree_oid: &str,
    ) -> AdeResult<String> {
        if approver.trim().is_empty() {
            return Err(invalid("approver must be non-empty"));
        }
        let plan = self.plan_mut()?;
        for todo in &plan.todos {
            validate_verify_command(todo.verify_command.as_deref())?;
        }
        let hash = compute_plan_sha256(plan);
        if plan.plan_sha256 != hash {
            let legacy = plan_definition(plan);
            let legacy = sha256_hex(legacy.to_string().as_bytes());
            if plan.plan_sha256 != legacy {
                return Err(conflict("plan definition changed before approval"));
            }
            plan.plan_sha256.clone_from(&hash);
        }
        plan.approval = Some(PlanApproval {
            approved_plan_sha256: hash.clone(),
            base_tree_oid: Some(base_tree_oid.to_owned()),
            approved_by: approver.to_owned(),
            approved_at_ms: now,
        });
        Ok(hash)
    }

    pub fn claim_todo(
        &mut self,
        todo_id: &str,
        worker_id: &str,
        worker_pid: Option<u32>,
        workspace_root: &Path,
    ) -> AdeResult<()> {
        let generation = next_claim_generation(self.todo_claim_generation(todo_id))?;
        let plan = self.plan_mut()?;
        if !is_plan_approved(plan) {
            return Err(AdeError::new(
                AdeErrorKind::Forbidden,
                "current plan requires approval",
            ));
        }
        let index = todo_index(plan, todo_id)?;
        let todo = &plan.todos[index];
        if !matches!(todo.status, TodoStatus::Ready | TodoStatus::Interrupted)
            || todo.depends_on.iter().any(|id| {
                !plan
                    .todos
                    .iter()
                    .any(|dependency| dependency.id == *id && dependency.status == TodoStatus::Done)
            })
        {
            return Err(conflict(format!("todo {todo_id} is not ready")));
        }
        let case_insensitive = is_case_insensitive_fs(workspace_root);
        let root = canonical_root(workspace_root)?;
        let scope = resolved_scope(&root, &todo.scope, case_insensitive)?;
        for other in plan.todos.iter().filter(|other| other.status.running()) {
            let other_scope = resolved_scope(&root, &other.scope, case_insensitive)?;
            if normalized_paths_overlap(&scope, &other_scope) {
                return Err(conflict(format!(
                    "todo {todo_id} overlaps running todo {}",
                    other.id
                )));
            }
        }
        let todo = &mut plan.todos[index];
        todo.status = TodoStatus::Claimed;
        todo.claimed_by = Some(worker_id.to_owned());
        todo.worker_pid = worker_pid;
        self.todo_claim_generations
            .insert(todo_id.to_owned(), generation);
        Ok(())
    }

    pub fn record_evidence(
        &mut self,
        target_id: &str,
        card: EvidenceCard,
        workspace_root: &Path,
        is_quick: bool,
        expected_generation: u64,
    ) -> AdeResult<TodoStatus> {
        if card.todo_id != target_id {
            return Err(invalid("evidence targets a different task"));
        }
        let paths: Vec<_> = card
            .changed_files_stat
            .iter()
            .map(|file| file.path.clone())
            .collect();
        let case_insensitive = is_case_insensitive_fs(workspace_root);
        if is_quick {
            let task = self.quick_mut(target_id)?;
            if task.claim_generation != expected_generation {
                return Err(conflict("task was claimed again during verification"));
            }
            check_verifiable(task.status)?;
            validate_delivery_paths(workspace_root, &task.scope, &paths, case_insensitive)?;
            task.status = evidence_status(&card, &mut task.fix_attempts, task.max_fix_attempts);
            task.worker_pid = None;
            task.updated_at_ms = now_ms();
            task.evidence = Some(card);
            return Ok(task.status);
        }

        if self.todo_claim_generation(target_id) != expected_generation {
            return Err(conflict("todo was claimed again during verification"));
        }
        let plan = self.plan_mut()?;
        if card.plan_rev != plan.rev {
            return Err(conflict(
                "evidence was produced for a different plan revision",
            ));
        }
        let index = todo_index(plan, target_id)?;
        let todo = &plan.todos[index];
        if !is_plan_approved(plan) || !todo.status.running() {
            return Err(conflict("evidence requires an approved and claimed todo"));
        }
        if plan
            .approval
            .as_ref()
            .and_then(|approval| approval.base_tree_oid.as_deref())
            != Some(card.base_tree_oid.as_str())
        {
            return Err(conflict(
                "evidence was produced for a different approved tree",
            ));
        }
        validate_delivery_paths(workspace_root, &todo.scope, &paths, case_insensitive)?;
        validate_delivery_paths(workspace_root, &plan.root_scope, &paths, case_insensitive)?;
        let graph = PlanGraph::new(&plan.todos)?;
        let order = graph.topological_order()?;
        let todo = &mut plan.todos[index];
        todo.status = evidence_status(&card, &mut todo.fix_attempts, plan.max_fix_attempts);
        todo.worker_pid = None;
        todo.open_risks.clone_from(&card.open_risks_and_untested);
        todo.evidence = Some(card);
        let status = todo.status;
        graph.refresh_dependencies(&mut plan.todos, &order);
        Ok(status)
    }

    pub fn fail_todo(&mut self, id: &str) -> AdeResult<()> {
        let plan = self.plan_mut()?;
        let index = todo_index(plan, id)?;
        let graph = PlanGraph::new(&plan.todos)?;
        let order = graph.topological_order()?;
        plan.todos[index].status = TodoStatus::Failed;
        plan.todos[index].worker_pid = None;
        graph.refresh_dependencies(&mut plan.todos, &order);
        Ok(())
    }

    pub fn cancel_task(&mut self, target_id: &str, is_quick: bool) -> AdeResult<()> {
        if is_quick {
            let task = self.quick_mut(target_id)?;
            cancel(&mut task.status)?;
            task.worker_pid = None;
            task.updated_at_ms = now_ms();
        } else {
            let plan = self.plan_mut()?;
            let index = todo_index(plan, target_id)?;
            let graph = PlanGraph::new(&plan.todos)?;
            let order = graph.topological_order()?;
            cancel(&mut plan.todos[index].status)?;
            plan.todos[index].worker_pid = None;
            graph.refresh_dependencies(&mut plan.todos, &order);
        }
        Ok(())
    }

    pub fn reconcile_orphans(&mut self, is_alive: impl Fn(u32) -> bool) -> Vec<String> {
        let mut interrupted = Vec::new();
        for task in &mut self.quick_tasks {
            if task.status.running() && task.worker_pid.is_some_and(|pid| !is_alive(pid)) {
                task.status = TodoStatus::Interrupted;
                task.worker_pid = None;
                task.updated_at_ms = now_ms();
                interrupted.push(task.id.clone());
            }
        }
        if let Some(plan) = &mut self.plan {
            for todo in &mut plan.todos {
                if todo.status.running() && todo.worker_pid.is_some_and(|pid| !is_alive(pid)) {
                    todo.status = TodoStatus::Interrupted;
                    todo.worker_pid = None;
                    interrupted.push(todo.id.clone());
                }
            }
        }
        interrupted
    }

    fn plan_mut(&mut self) -> AdeResult<&mut AdePlan> {
        self.plan
            .as_mut()
            .ok_or_else(|| not_found("no active plan"))
    }

    fn quick_mut(&mut self, id: &str) -> AdeResult<&mut QuickTask> {
        self.quick_tasks
            .iter_mut()
            .find(|task| task.id == id)
            .ok_or_else(|| not_found(format!("unknown quick task: {id}")))
    }
}

pub fn compute_plan_sha256(plan: &AdePlan) -> String {
    let mut definition = plan_definition(plan);
    definition["id"] = json!(plan.id);
    definition["max_fix_attempts"] = plan.max_fix_attempts.into();
    sha256_hex(definition.to_string().as_bytes())
}

fn plan_definition(plan: &AdePlan) -> Value {
    json!({
        "title": plan.title, "goal": plan.goal, "root_scope": plan.root_scope.to_json(),
        "todos": plan.todos.iter().map(TodoItem::definition_json).collect::<Vec<_>>(),
    })
}

pub fn is_plan_approved(plan: &AdePlan) -> bool {
    plan.approval.as_ref().is_some_and(|approval| {
        approval.approved_plan_sha256 == plan.plan_sha256
            && approval.base_tree_oid.is_some()
            && plan.plan_sha256 == compute_plan_sha256(plan)
    })
}

fn evidence_status(card: &EvidenceCard, attempts: &mut u32, max_attempts: u32) -> TodoStatus {
    if card.passed() {
        return TodoStatus::Done;
    }
    *attempts = attempts.saturating_add(1);
    if *attempts >= max_attempts {
        TodoStatus::Failed
    } else {
        TodoStatus::Ready
    }
}

fn check_verifiable(status: TodoStatus) -> AdeResult<()> {
    if status.running() || status == TodoStatus::Ready {
        Ok(())
    } else {
        Err(conflict("task cannot accept evidence in its current state"))
    }
}

fn cancel(status: &mut TodoStatus) -> AdeResult<()> {
    if matches!(status, TodoStatus::Done | TodoStatus::Failed) {
        return Err(conflict("completed task cannot be cancelled"));
    }
    *status = TodoStatus::Cancelled;
    Ok(())
}

fn todo_index(plan: &AdePlan, id: &str) -> AdeResult<usize> {
    plan.todos
        .iter()
        .position(|todo| todo.id == id)
        .ok_or_else(|| not_found(format!("unknown todo: {id}")))
}

struct PlanGraph {
    dependencies: Vec<Vec<usize>>,
}

impl PlanGraph {
    fn new(todos: &[TodoItem]) -> AdeResult<Self> {
        let mut indices = HashMap::with_capacity(todos.len());
        for (index, todo) in todos.iter().enumerate() {
            if indices.insert(todo.id.as_str(), index).is_some() {
                return Err(invalid(format!("duplicate todo ID: {}", todo.id)));
            }
        }
        let dependencies = todos
            .iter()
            .map(|todo| {
                todo.depends_on
                    .iter()
                    .map(|id| {
                        indices.get(id.as_str()).copied().ok_or_else(|| {
                            invalid(format!("todo {} depends on unknown todo {id}", todo.id))
                        })
                    })
                    .collect::<AdeResult<_>>()
            })
            .collect::<AdeResult<_>>()?;
        Ok(Self { dependencies })
    }

    fn topological_order(&self) -> AdeResult<Vec<usize>> {
        let mut visited = vec![false; self.dependencies.len()];
        let mut order = Vec::with_capacity(visited.len());
        let mut stack = Vec::new();
        let mut active = HashSet::new();
        for root in 0..visited.len() {
            stack.push((root, false));
            while let Some((index, exiting)) = stack.pop() {
                if exiting {
                    active.remove(&index);
                    visited[index] = true;
                    order.push(index);
                } else if !visited[index] {
                    if !active.insert(index) {
                        return Err(invalid("todo dependencies contain a cycle"));
                    }
                    stack.push((index, true));
                    stack.extend(
                        self.dependencies[index]
                            .iter()
                            .map(|&dependency| (dependency, false)),
                    );
                }
            }
        }
        Ok(order)
    }

    fn ancestors(&self, index: usize) -> HashSet<usize> {
        let mut ancestors = HashSet::new();
        let mut stack = self.dependencies[index].clone();
        while let Some(dependency) = stack.pop() {
            if ancestors.insert(dependency) {
                stack.extend(&self.dependencies[dependency]);
            }
        }
        ancestors
    }

    fn refresh_dependencies(&self, todos: &mut [TodoItem], order: &[usize]) {
        for &index in order {
            match todos[index].status {
                TodoStatus::Done | TodoStatus::Failed | TodoStatus::Cancelled => continue,
                _ => {}
            }
            let dependencies = &self.dependencies[index];
            if dependencies.iter().any(|&dependency| {
                matches!(
                    todos[dependency].status,
                    TodoStatus::Failed | TodoStatus::Cancelled | TodoStatus::Blocked
                )
            }) {
                todos[index].status = TodoStatus::Blocked;
                todos[index].worker_pid = None;
            } else if matches!(
                todos[index].status,
                TodoStatus::Pending | TodoStatus::Ready | TodoStatus::Blocked
            ) {
                todos[index].status = if dependencies
                    .iter()
                    .all(|&dependency| todos[dependency].status == TodoStatus::Done)
                {
                    TodoStatus::Ready
                } else {
                    TodoStatus::Pending
                };
            }
        }
    }
}

pub fn validate_task_id(id: &str) -> AdeResult<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid(
            "expected an ID containing only letters, digits, hyphens or underscores",
        ));
    }
    Ok(())
}

pub fn validate_verify_command(command: Option<&str>) -> AdeResult<()> {
    if command.is_some_and(|cmd| cmd.trim().is_empty()) {
        return Err(invalid("verify_command must be non-empty"));
    }
    Ok(())
}

fn claim_generation(value: &Value) -> AdeResult<u64> {
    Ok(optional_json(value, "claim_generation", |generation| {
        generation
            .as_u64()
            .ok_or_else(|| invalid("invalid claim_generation"))
    })?
    .unwrap_or(0))
}

pub fn next_claim_generation(generation: u64) -> AdeResult<u64> {
    generation
        .checked_add(1)
        .ok_or_else(|| conflict("claim generation exhausted"))
}

fn invalid(message: impl Into<String>) -> AdeError {
    AdeError::new(AdeErrorKind::InvalidInput, message)
}

fn conflict(message: impl Into<String>) -> AdeError {
    AdeError::new(AdeErrorKind::Conflict, message)
}

fn not_found(message: impl Into<String>) -> AdeError {
    AdeError::new(AdeErrorKind::NotFound, message)
}

fn scope_error(message: impl Into<String>) -> AdeError {
    AdeError::new(AdeErrorKind::ScopeViolation, message)
}

pub(crate) fn required_str<'a>(value: &'a Value, field: &str) -> AdeResult<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| invalid(format!("expected string field {field}")))
}

pub(crate) fn required_u64(value: &Value, field: &str) -> AdeResult<u64> {
    value[field]
        .as_u64()
        .ok_or_else(|| invalid(format!("expected unsigned integer field {field}")))
}

pub(crate) fn optional_json<T>(
    value: &Value,
    field: &str,
    parse: impl FnOnce(&Value) -> AdeResult<T>,
) -> AdeResult<Option<T>> {
    value
        .get(field)
        .filter(|field| !field.is_null())
        .map(parse)
        .transpose()
}

pub(crate) fn optional_str(value: &Value, field: &str) -> AdeResult<Option<String>> {
    optional_json(value, field, |value| {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("expected string field {field}")))
    })
}

pub(crate) fn optional_u32(value: &Value, field: &str) -> AdeResult<Option<u32>> {
    optional_json(value, field, |value| {
        value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| invalid(format!("expected 32-bit unsigned integer field {field}")))
    })
}

pub(crate) fn json_items<T>(
    value: &Value,
    field: &str,
    parse: impl FnMut(&Value) -> AdeResult<T>,
) -> AdeResult<Vec<T>> {
    value[field]
        .as_array()
        .ok_or_else(|| invalid(format!("expected array field {field}")))?
        .iter()
        .map(parse)
        .collect()
}

pub fn is_case_insensitive_fs(dir: &Path) -> bool {
    fn alternate(path: &Path) -> Option<PathBuf> {
        let name = path.file_name()?.to_str()?;
        let (index, letter) = name.char_indices().find(|(_, c)| c.is_ascii_alphabetic())?;
        let mut alternate = name.to_owned();
        alternate.replace_range(index..index + 1, &((letter as u8 ^ 32) as char).to_string());
        Some(path.with_file_name(alternate))
    }

    fn compare(path: &Path) -> Option<bool> {
        let alternate = alternate(path)?;
        #[cfg(unix)]
        let original = fs::symlink_metadata(path).ok()?;
        let _changed = match fs::symlink_metadata(&alternate) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(original.dev() == _changed.dev() && original.ino() == _changed.ino())
        }
        #[cfg(not(unix))]
        {
            Some(path.canonicalize().ok()? == alternate.canonicalize().ok()?)
        }
    }

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.take(16).flatten() {
            if let Some(insensitive) = compare(&entry.path()) {
                return insensitive;
            }
        }
    }
    dir.canonicalize()
        .ok()
        .and_then(|path| path.ancestors().find_map(compare))
        .unwrap_or(cfg!(windows))
}

fn normalized_path(raw: &str) -> AdeResult<String> {
    if raw.is_empty() || raw.starts_with(['/', '\\']) || raw.contains(['\0', ':']) {
        return Err(scope_error(format!("invalid relative path: {raw}")));
    }
    #[cfg(not(windows))]
    if raw.contains('\\') {
        return Err(scope_error(format!("ambiguous path: {raw}")));
    }
    let mut path = String::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => continue,
            ".." => return Err(scope_error(format!("parent traversal in path: {raw}"))),
            #[cfg(windows)]
            part if part.ends_with(['.', ' ']) => {
                return Err(scope_error(format!("ambiguous path: {raw}")))
            }
            _ => {}
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(part);
    }
    Ok(path)
}

fn fold(path: String, case_insensitive: bool) -> String {
    if case_insensitive {
        path.to_lowercase()
    } else {
        path
    }
}

fn contains_path(parent: &str, child: &str) -> bool {
    parent.is_empty()
        || parent == child
        || child
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn overlap(a: &str, b: &str) -> bool {
    contains_path(a, b) || contains_path(b, a)
}

pub fn paths_overlap(a: &[String], b: &[String], case_insensitive: bool) -> bool {
    let normalized = |paths: &[String]| {
        paths
            .iter()
            .filter_map(|path| normalized_path(path).ok())
            .map(|path| fold(path, case_insensitive))
            .collect::<Vec<_>>()
    };
    normalized_paths_overlap(&normalized(a), &normalized(b))
}

fn normalized_paths_overlap(a: &[String], b: &[String]) -> bool {
    a.iter()
        .any(|left| b.iter().any(|right| overlap(left, right)))
}

fn policy_paths(paths: &[String], case_insensitive: bool) -> AdeResult<Vec<String>> {
    paths
        .iter()
        .map(|raw| normalized_path(raw).map(|path| fold(path, case_insensitive)))
        .collect()
}

fn effective_allowlist(policy: &ScopePolicy, case_insensitive: bool) -> AdeResult<Vec<String>> {
    if policy.allowed_paths.is_empty() && !policy.enforce {
        return Ok(vec![String::new()]);
    }
    policy_paths(&policy.allowed_paths, case_insensitive)
}

pub fn validate_child_convergence(
    parent: &ScopePolicy,
    child: &ScopePolicy,
    case_insensitive: bool,
) -> AdeResult<()> {
    let parent_allowed = effective_allowlist(parent, case_insensitive)?;
    let child_allowed = effective_allowlist(child, case_insensitive)?;
    let parent_protected = policy_paths(&parent.protected_paths, case_insensitive)?;
    let child_protected = policy_paths(&child.protected_paths, case_insensitive)?;
    for allowed in &child_allowed {
        if !parent_allowed
            .iter()
            .any(|parent| contains_path(parent, allowed))
        {
            return Err(scope_error(format!(
                "child scope extends outside its parent: {allowed}"
            )));
        }
        for protected in &parent_protected {
            let intersection = if contains_path(allowed, protected) {
                protected
            } else if contains_path(protected, allowed) {
                allowed
            } else {
                continue;
            };
            if !child_protected
                .iter()
                .any(|child| contains_path(child, intersection))
            {
                return Err(scope_error(format!(
                    "child scope omits parent protection: {protected}"
                )));
            }
        }
    }
    Ok(())
}

fn canonical_root(workspace_root: &Path) -> AdeResult<PathBuf> {
    workspace_root.canonicalize().map_err(|error| {
        scope_error(format!(
            "cannot resolve workspace {}: {error}",
            workspace_root.display()
        ))
    })
}

fn resolved_relative(root: &Path, rel: &str, case_insensitive: bool) -> AdeResult<String> {
    let mut resolved = root.to_owned();
    let mut components = rel.split('/').filter(|part| !part.is_empty());
    while let Some(part) = components.next() {
        resolved.push(part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                resolved = resolved.canonicalize().map_err(|error| {
                    scope_error(format!(
                        "cannot resolve symlink {}: {error}",
                        resolved.display()
                    ))
                })?;
                relative_inside(root, &resolved, case_insensitive)?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                resolved.extend(components);
                break;
            }
            Err(error) => {
                return Err(scope_error(format!(
                    "cannot inspect {}: {error}",
                    resolved.display()
                )))
            }
        }
    }
    relative_inside(root, &resolved, case_insensitive)
}

fn relative_inside(root: &Path, absolute: &Path, case_insensitive: bool) -> AdeResult<String> {
    let outside = || {
        scope_error(format!(
            "path escapes the workspace: {}",
            absolute.display()
        ))
    };
    let components = absolute
        .strip_prefix(root)
        .map_err(|_| outside())?
        .components();
    let relative = components
        .map(|component| match component {
            Component::Normal(part) => part.to_str().ok_or_else(outside),
            _ => Err(outside()),
        })
        .collect::<AdeResult<Vec<_>>>()?
        .join("/");
    Ok(fold(relative, case_insensitive))
}

fn resolved_scope(
    root: &Path,
    policy: &ScopePolicy,
    case_insensitive: bool,
) -> AdeResult<Vec<String>> {
    let mut paths = effective_allowlist(policy, case_insensitive)?;
    for raw in &policy.allowed_paths {
        let relative = normalized_path(raw)?;
        let resolved = resolved_relative(root, &relative, case_insensitive)?;
        if !paths.contains(&resolved) {
            paths.push(resolved);
        }
    }
    Ok(paths)
}

pub fn validate_delivery_paths(
    workspace_root: &Path,
    policy: &ScopePolicy,
    rel_paths: &[String],
    case_insensitive: bool,
) -> AdeResult<()> {
    let root = canonical_root(workspace_root)?;
    let allowed = effective_allowlist(policy, case_insensitive)?;
    let mut protected = policy_paths(&policy.protected_paths, case_insensitive)?;
    for raw in &policy.protected_paths {
        let alias = resolved_relative(&root, &normalized_path(raw)?, case_insensitive)?;
        if !protected.contains(&alias) {
            protected.push(alias);
        }
    }
    for raw in rel_paths {
        let relative = normalized_path(raw)?;
        if relative.is_empty() {
            return Err(scope_error(format!(
                "expected a path within the workspace: {raw}"
            )));
        }
        let resolved = resolved_relative(&root, &relative, case_insensitive)?;
        for path in [&fold(relative, case_insensitive), &resolved] {
            if protected.iter().any(|protected| overlap(protected, path)) {
                return Err(scope_error(format!(
                    "delivery touches a protected path: {raw}"
                )));
            }
            if !allowed.iter().any(|allowed| contains_path(allowed, path)) {
                return Err(scope_error(format!(
                    "delivery extends outside the allowed paths: {raw}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::TestDir;

    fn policy(allowed: &[&str], protected: &[&str]) -> ScopePolicy {
        ScopePolicy {
            allowed_paths: allowed.iter().map(|path| (*path).to_owned()).collect(),
            protected_paths: protected.iter().map(|path| (*path).to_owned()).collect(),
            enforce: true,
        }
    }

    fn plan() -> AdePlan {
        AdePlan {
            root_scope: policy(&["src"], &[]),
            todos: ["one", "two", "three"]
                .into_iter()
                .enumerate()
                .map(|(index, id)| TodoItem {
                    id: id.into(),
                    depends_on: ["one", "two"]
                        .get(..index)
                        .unwrap()
                        .last()
                        .map(|id| vec![(*id).to_owned()])
                        .unwrap_or_else(Vec::new),
                    scope: policy(&["src"], &[]),
                    ..TodoItem::default()
                })
                .collect(),
            ..AdePlan::default()
        }
    }

    fn card(exit_code: i32) -> EvidenceCard {
        EvidenceCard {
            todo_id: "one".into(),
            plan_rev: 1,
            base_tree_oid: "base".into(),
            changed_files_stat: Vec::new(),
            executed_command: "check".into(),
            exit_code,
            output_tail: String::new(),
            patch_sha256: "patch".into(),
            open_risks_and_untested: Vec::new(),
            verified_at_ms: 0,
        }
    }

    #[test]
    fn plan_rejects_cycles_missing_dependencies_and_parallel_overlap() {
        let root = TestDir::new();
        let mut state = WorkflowState::default();
        let mut cyclic = plan();
        cyclic.todos[0].depends_on.push("three".into());
        assert_eq!(
            state.upsert_plan(cyclic, &root.0).unwrap_err().kind,
            AdeErrorKind::InvalidInput
        );
        let mut unresolved = plan();
        unresolved.todos[0].depends_on.push("missing".into());
        assert_eq!(
            state.upsert_plan(unresolved, &root.0).unwrap_err().kind,
            AdeErrorKind::InvalidInput
        );
        let mut parallel = plan();
        parallel.todos[1].depends_on.clear();
        assert_eq!(
            state.upsert_plan(parallel, &root.0).unwrap_err().kind,
            AdeErrorKind::ScopeViolation
        );
    }

    #[test]
    fn approval_follows_definition_and_survives_a_state_roundtrip() {
        let root = TestDir::new();
        let mut state = WorkflowState::default();
        state.upsert_plan(plan(), &root.0).unwrap();
        state.approve_plan("human", 1, "base").unwrap();
        state
            .claim_todo("one", "worker", Some(42), &root.0)
            .unwrap();
        let restored = WorkflowState::from_json(&state.to_json()).unwrap();
        assert_eq!(state, restored);
        assert!(is_plan_approved(restored.plan.as_ref().unwrap()));
        let mut edited = plan();
        edited.todos[0].description = "edited".into();
        state.upsert_plan(edited, &root.0).unwrap();
        let new_plan = state.plan.as_ref().unwrap();
        assert_eq!(new_plan.rev, 2);
        assert!(new_plan.approval.is_none());
        assert_eq!(
            state
                .claim_todo("one", "worker", None, &root.0)
                .unwrap_err()
                .kind,
            AdeErrorKind::Forbidden
        );
        assert_eq!(
            state
                .record_evidence("one", card(0), &root.0, false, 1)
                .unwrap_err()
                .kind,
            AdeErrorKind::Conflict
        );
    }

    #[test]
    fn evidence_releases_dependencies_or_blocks_them_after_the_retry_limit() {
        let root = TestDir::new();
        for exit_code in [0, 1] {
            let mut state = WorkflowState::default();
            state.upsert_plan(plan(), &root.0).unwrap();
            state.approve_plan("human", 1, "base").unwrap();
            state.claim_todo("one", "worker", None, &root.0).unwrap();
            let status = state
                .record_evidence("one", card(exit_code), &root.0, false, 1)
                .unwrap();
            if exit_code == 0 {
                assert_eq!(status, TodoStatus::Done);
                assert_eq!(state.plan.unwrap().todos[1].status, TodoStatus::Ready);
            } else {
                assert_eq!(status, TodoStatus::Ready);
                state.claim_todo("one", "worker", None, &root.0).unwrap();
                assert_eq!(
                    state
                        .record_evidence("one", card(1), &root.0, false, 2)
                        .unwrap(),
                    TodoStatus::Failed
                );
                assert!(state.plan.unwrap().todos[1..]
                    .iter()
                    .all(|todo| todo.status == TodoStatus::Blocked));
            }
        }
    }

    #[test]
    fn scope_enforces_prefixes_case_and_protection() {
        let root = TestDir::new();
        let parent = policy(&["Src"], &["Src/Key"]);
        assert!(validate_child_convergence(&parent, &policy(&["src/work"], &[]), true).is_ok());
        assert!(validate_child_convergence(&parent, &policy(&["src"], &[]), true).is_err());
        assert!(validate_child_convergence(
            &parent,
            &policy(&["src", "tests"], &["src/key"]),
            true
        )
        .is_err());
        assert!(validate_child_convergence(&parent, &policy(&["src"], &["src/key"]), true).is_ok());
        assert!(paths_overlap(
            &["Src".into()],
            &["src/main.rs".into()],
            true
        ));
        assert!(!paths_overlap(
            &["Src".into()],
            &["src/main.rs".into()],
            false
        ));
        assert!(!paths_overlap(&["src".into()], &["src2".into()], true));
        assert!(validate_delivery_paths(&root.0, &parent, &["src/new".into()], true).is_ok());
        for path in [
            "SRC/KEY",
            "src2/file",
            "src/../file",
            "/src/file",
            "src/\0file",
        ] {
            assert_eq!(
                validate_delivery_paths(&root.0, &parent, &[path.into()], true)
                    .unwrap_err()
                    .kind,
                AdeErrorKind::ScopeViolation
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn scope_rejects_symlink_escape_and_protected_targets() {
        use std::os::unix::fs::symlink;
        let root = TestDir::new();
        let outside = TestDir::new();
        fs::create_dir(root.0.join("secret")).unwrap();
        symlink(&outside.0, root.0.join("outside")).unwrap();
        symlink("secret", root.0.join("alias")).unwrap();
        let scope = policy(&["."], &["secret"]);
        for path in ["outside/nonexistent/file", "alias/new-file"] {
            assert_eq!(
                validate_delivery_paths(&root.0, &scope, &[path.into()], false)
                    .unwrap_err()
                    .kind,
                AdeErrorKind::ScopeViolation
            );
        }
    }
}
