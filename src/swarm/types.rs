//! Boundary-validated Swarm types (`SwarmSpec`, `SwarmAgent`, `Decision`, `Vote`, `SwarmMessage`).
//!
//! Graph validation happens once in [`SwarmSpec::from_args`];
//! downstream `swarm::*` modules trust these structs without redundant checks.

use crate::delegation::{
    is_delegatable_harness, is_forbidden_leaf_mcp, is_valid_leaf_mcp_syntax, MAX_LEAF_MCPS,
};
use crate::error::{ErrorKind, RichError};
use crate::harness::catalog::canonical_harness_id;
use crate::harness::{DispatchTarget, WorkMode};
use serde_json::Value;

fn invalid_input(msg: impl Into<String>) -> RichError {
    RichError::new(ErrorKind::InvalidInput, msg)
}

fn opt_trimmed_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Debug)]
pub struct SwarmAgent {
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub role: String,
    pub capabilities: Vec<String>,
    pub weight: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationRule {
    NonEmpty,
    JsonValid,
    Contains(String),
    MinChars(usize),
}

#[derive(Clone, Debug)]
pub struct SwarmStage {
    pub name: String,
    pub agent: SwarmAgent,
    pub input_template: Option<String>,
    pub validations: Vec<ValidationRule>,
    pub continue_on_error: bool,
}

#[derive(Clone, Debug)]
pub struct DebateSpec {
    pub proposer: SwarmAgent,
    pub challenger: SwarmAgent,
    pub judge: SwarmAgent,
    pub rounds: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrchestratorLeafSpec {
    pub route: Vec<String>,
    pub mcps: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct OrchestratorSpec {
    pub planner: SwarmAgent,
    pub executor: SwarmAgent,
    pub leaf: Option<OrchestratorLeafSpec>,
    pub max_replans: usize,
    pub carry_patch: bool,
    pub policy_overrides: Value,
}

pub(crate) const DAG_LIMIT: usize = 8;

#[derive(Clone, Debug)]
pub struct DagNode {
    pub(crate) id: String,
    pub(crate) parents: u8,
    pub(crate) role: String,
    pub(crate) target: DispatchTarget,
    pub(crate) template: Option<String>,
}

#[derive(Clone, Debug)]
pub enum SwarmSpec {
    Panel {
        agents: Vec<SwarmAgent>,
        consensus_threshold: f32,
        parallel: bool,
    },
    Pipeline {
        stages: Vec<SwarmStage>,
    },
    Debate(Box<DebateSpec>),
    Dag {
        nodes: Vec<DagNode>,
    },
    Orchestrator(Box<OrchestratorSpec>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Reject,
    NeedsChanges,
    Abstain,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::Reject => "REJECT",
            Self::NeedsChanges => "NEEDS_CHANGES",
            Self::Abstain => "ABSTAIN",
        }
    }

    pub fn parse_token(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "APPROVE" | "APPROVED" | "PASS" | "LGTM" => Some(Self::Approve),
            "REJECT" | "REJECTED" | "FAIL" | "BLOCK" => Some(Self::Reject),
            "NEEDS_CHANGES" | "NEED_CHANGES" | "CHANGES_REQUESTED" | "REVISE" => {
                Some(Self::NeedsChanges)
            }
            "ABSTAIN" | "NEUTRAL" => Some(Self::Abstain),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Vote {
    pub agent_id: String,
    pub role: String,
    pub decision: Decision,
    pub confidence: f32,
    pub weight: f32,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub struct ConsensusResult {
    pub decision: Decision,
    pub reached: bool,
    pub approval_ratio: f32,
    pub threshold: f32,
    pub confidence: f32,
    pub votes: Vec<Vote>,
    pub reasoning_summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "P0",
            Self::High => "P1",
            Self::Medium => "P2",
            Self::Low => "P3",
            Self::Info => "INFO",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub author: String,
    pub severity: Severity,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub enum Destination {
    Agent(String),
    Broadcast,
}

#[derive(Clone, Debug)]
pub enum MessagePayload {
    TaskProposal { task: String, vote_id: String },
    VoteCast(Vote),
    ShareFinding(Finding),
    StageHandoff { stage: String, call_id: String },
}

#[derive(Clone, Debug)]
pub struct SwarmMessage {
    pub from: String,
    pub to: Destination,
    pub payload: MessagePayload,
    pub correlation_id: Option<String>,
}

impl SwarmSpec {
    /// Parse optional `swarm` or `swarm_mode` field at the request boundary.
    pub fn from_args(args: &Value) -> Result<Option<Self>, RichError> {
        let Some(raw) = args.get("swarm").or_else(|| args.get("swarm_mode")) else {
            return Ok(None);
        };
        if raw.is_null() {
            return Ok(None);
        }
        let ty = raw
            .get("type")
            .or_else(|| raw.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        match ty.as_str() {
            "" | "single" => Ok(None),
            "panel" | "collaborative" => {
                let arr = raw
                    .get("agents")
                    .or_else(|| raw.get("panel"))
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        invalid_input("swarm panel requires an `agents` array").with_suggestion(
                            "Pass `\"agents\": [{\"harness\": \"codex\", \"role\": \"reviewer\"}, ...]`",
                        )
                    })?;
                if arr.is_empty() || arr.len() > 6 {
                    return Err(invalid_input(format!(
                        "swarm panel supports 1..=6 agents (got {})",
                        arr.len()
                    )));
                }
                let agents = arr
                    .iter()
                    .enumerate()
                    .map(|(i, item)| parse_agent(item, &format!("panel_{}", i + 1)))
                    .collect::<Result<Vec<_>, _>>()?;
                let threshold = raw
                    .get("consensus_threshold")
                    .or_else(|| raw.get("threshold"))
                    .and_then(Value::as_f64)
                    .map(|v| (v as f32).clamp(0.1, 1.0))
                    .unwrap_or(0.66);
                let parallel = raw
                    .get("parallel_execution")
                    .or_else(|| raw.get("parallel"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                Ok(Some(Self::Panel {
                    agents,
                    consensus_threshold: threshold,
                    parallel,
                }))
            }
            "pipeline" => {
                let arr = raw
                    .get("stages")
                    .and_then(Value::as_array)
                    .ok_or_else(|| invalid_input("swarm pipeline requires a `stages` array"))?;
                if arr.is_empty() || arr.len() > 6 {
                    return Err(invalid_input(format!(
                        "swarm pipeline supports 1..=6 stages (got {})",
                        arr.len()
                    )));
                }
                let mut stages = Vec::with_capacity(arr.len());
                for (i, st) in arr.iter().enumerate() {
                    let name = opt_trimmed_str(st, "name")
                        .map_or_else(|| format!("stage_{}", i + 1), str::to_owned);
                    let agent = parse_agent(st.get("agent").unwrap_or(st), &name)?;
                    let input_template = opt_trimmed_str(st, "input_template")
                        .or_else(|| opt_trimmed_str(st, "prompt"))
                        .map(str::to_owned);
                    stages.push(SwarmStage {
                        name,
                        agent,
                        input_template,
                        validations: parse_validations(st.get("output_validation"))?,
                        continue_on_error: st
                            .get("continue_on_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    });
                }
                Ok(Some(Self::Pipeline { stages }))
            }
            "dag" => Ok(Some(Self::Dag {
                nodes: parse_dag(&raw["nodes"])?,
            })),
            "debate" => {
                let req_agent = |role: &str| {
                    let val = raw
                        .get(role)
                        .ok_or_else(|| invalid_input(format!("swarm debate requires `{role}`")))?;
                    parse_agent(val, role)
                };
                let rounds = raw
                    .get("rounds")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(1, 4))
                    .unwrap_or(2);
                Ok(Some(Self::Debate(Box::new(DebateSpec {
                    proposer: req_agent("proposer")?,
                    challenger: req_agent("challenger")?,
                    judge: req_agent("judge")?,
                    rounds,
                }))))
            }
            "orchestrator" => Ok(Some(Self::Orchestrator(Box::new(parse_orchestrator(
                args, raw,
            )?)))),
            other => Err(
                invalid_input(format!("unknown swarm mode '{other}'")).with_suggestion(
                    "Supported swarm modes: 'panel', 'pipeline', 'debate', 'dag', 'orchestrator'",
                ),
            ),
        }
    }
}

fn parse_dag(raw: &Value) -> Result<Vec<DagNode>, RichError> {
    let rows = raw
        .as_array()
        .filter(|rows| (1..=DAG_LIMIT).contains(&rows.len()))
        .ok_or_else(|| invalid_input("dag requires 1..=8 nodes"))?;
    let mut nodes = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| {
                (1..=32).contains(&id.len())
                    && id.bytes().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || matches!(byte, b'_' | b'-')
                    })
            })
            .ok_or_else(|| invalid_input("dag id must match [a-z0-9_-]{1,32}"))?;
        if nodes.iter().any(|node: &DagNode| node.id == id) {
            return Err(invalid_input("duplicate dag id"));
        }
        let route = row
            .get("agent")
            .unwrap_or(row)
            .as_object()
            .ok_or_else(|| invalid_input("dag agent must be an object"))?;
        let field = |key: &str| {
            route
                .get(key)
                .map(|value| {
                    value
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| invalid_input("dag agent fields must be nonempty strings"))
                })
                .transpose()
        };
        let mode = row
            .get("mode")
            .map(|value| match value.as_str() {
                Some("plan") => Ok(WorkMode::Plan),
                Some("write") => Ok(WorkMode::Write),
                Some("full") => Ok(WorkMode::Full),
                _ => Err(invalid_input("dag mode must be plan, write or full")),
            })
            .transpose()?;
        let worktree = row
            .get("worktree")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| invalid_input("dag worktree must be boolean"))
            })
            .transpose()?;
        let template = row
            .get("input_template")
            .or_else(|| row.get("prompt"))
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .ok_or_else(|| invalid_input("dag prompt must be a string"))
            })
            .transpose()?;
        nodes.push(DagNode {
            id: id.into(),
            parents: 0,
            role: field("role")?.unwrap_or(id).into(),
            target: DispatchTarget {
                harness: field("harness")?.map(canonical_harness_id),
                provider: field("provider")?.map(String::from),
                model: field("model")?.map(String::from),
                effort: field("effort")?.map(String::from),
                service_tier: field("service_tier")?.map(String::from),
                validations: row
                    .get("output_validation")
                    .map(|rules| parse_validations(Some(rules)))
                    .transpose()?
                    .unwrap_or_default(),
                mode,
                worktree,
                task_name: None,
                prompt_override: None,
                policy: None,
                delegate_to: None,
                leaf_mcps: None,
                seed_patch: None,
            },
            template,
        });
    }
    for (index, row) in rows.iter().enumerate() {
        let Some(deps) = row.get("depends_on") else {
            continue;
        };
        for dep in deps
            .as_array()
            .ok_or_else(|| invalid_input("depends_on must be a string array"))?
        {
            let parent = nodes
                .iter()
                .position(|node| dep.as_str() == Some(&node.id))
                .ok_or_else(|| invalid_input("unknown depends_on reference"))?;
            if parent == index {
                return Err(invalid_input("dag self dependency"));
            }
            let bit = 1 << parent;
            if nodes[index].parents & bit != 0 {
                return Err(invalid_input("duplicate depends_on reference"));
            }
            nodes[index].parents |= bit;
        }
    }
    let mut done = 0u8;
    for _ in rows {
        let next = nodes
            .iter()
            .enumerate()
            .position(|(index, node)| done & (1 << index) == 0 && node.parents & !done == 0)
            .ok_or_else(|| invalid_input("cycle in dag"))?;
        done |= 1 << next;
    }
    Ok(nodes)
}

fn parse_agent(v: &Value, default_role: &str) -> Result<SwarmAgent, RichError> {
    if !v.is_object() {
        return Err(invalid_input(format!(
            "swarm agent '{default_role}' must be a JSON object"
        )));
    }
    let mut capabilities = Vec::new();
    if let Some(spec) = opt_trimmed_str(v, "specialization") {
        capabilities.push(spec.to_owned());
    }
    if let Some(arr) = v.get("capabilities").and_then(Value::as_array) {
        for t in arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !capabilities.iter().any(|x| x == t) {
                capabilities.push(t.to_owned());
            }
        }
    }
    Ok(SwarmAgent {
        harness: opt_trimmed_str(v, "harness")
            .filter(|s| !s.eq_ignore_ascii_case("auto"))
            .map(canonical_harness_id),
        provider: opt_trimmed_str(v, "provider").map(String::from),
        model: opt_trimmed_str(v, "model").map(String::from),
        effort: opt_trimmed_str(v, "effort").map(String::from),
        role: opt_trimmed_str(v, "role")
            .unwrap_or(default_role)
            .to_owned(),
        capabilities,
        weight: v
            .get("weight")
            .and_then(Value::as_f64)
            .map(|w| (w as f32).clamp(0.1, 10.0))
            .unwrap_or(1.0),
    })
}

fn parse_validations(raw: Option<&Value>) -> Result<Vec<ValidationRule>, RichError> {
    let Some(raw) = raw else {
        return Ok(vec![ValidationRule::NonEmpty]);
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| invalid_input("output_validation must be an array"))?;
    let mut rules = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            rules.push(parse_rule_name(s, None)?);
        } else {
            let ty = item
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_input("validation rule requires a type"))?;
            rules.push(parse_rule_name(ty, Some(item))?);
        }
    }
    if rules.is_empty() {
        rules.push(ValidationRule::NonEmpty);
    }
    Ok(rules)
}

fn parse_rule_name(ty: &str, obj: Option<&Value>) -> Result<ValidationRule, RichError> {
    match ty.trim().to_ascii_lowercase().as_str() {
        "non_empty" | "nonempty" => Ok(ValidationRule::NonEmpty),
        "json_valid" | "json" => Ok(ValidationRule::JsonValid),
        "contains" | "contains_keyword" => {
            let kw = obj
                .and_then(|o| o.get("value").or_else(|| o.get("keyword")))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    invalid_input("validation rule 'contains' requires non-empty `value`")
                })?;
            Ok(ValidationRule::Contains(kw.to_owned()))
        }
        "min_length" | "min_chars" => {
            let n = obj
                .and_then(|o| o.get("value").or_else(|| o.get("min")))
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            Ok(ValidationRule::MinChars(n))
        }
        other => Err(
            invalid_input(format!("unsupported validation rule '{other}'"))
                .with_suggestion("Supported rules: non_empty, json_valid, contains, min_length"),
        ),
    }
}

fn parse_orchestrator(args: &Value, raw: &Value) -> Result<OrchestratorSpec, RichError> {
    let req_agent = |role: &str| {
        let val = raw
            .get(role)
            .ok_or_else(|| invalid_input(format!("swarm orchestrator requires `{role}`")))?;
        parse_agent(val, role)
    };
    let planner = req_agent("planner")?;
    let executor = req_agent("executor")?;
    let leaf = match raw.get("leaf") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_orchestrator_leaf(v)?),
    };
    let max_replans = match raw.get("max_replans") {
        None | Some(Value::Null) => 2,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                invalid_input("orchestrator `max_replans` must be an integer in 0..=3")
            })?;
            if n > 3 {
                return Err(invalid_input(format!(
                    "orchestrator `max_replans` supports 0..=3 (got {n})"
                )));
            }
            n as usize
        }
    };
    let carry_patch = match raw.get("carry_patch") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| invalid_input("orchestrator `carry_patch` must be a boolean"))?,
    };

    let mut overrides = serde_json::Map::new();
    for key in ["scope_mode", "verify_profile", "handoff_include_patch"] {
        if let Some(v) = args.get(key) {
            overrides.insert(key.to_owned(), v.clone());
        }
        if let Some(v) = raw.get(key) {
            overrides.insert(key.to_owned(), v.clone());
        }
    }
    let as_str_vec = |val: &Value| -> Option<Vec<String>> {
        val.as_array()?
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect()
    };
    let merged_paths = match (args.get("allowed_paths"), raw.get("allowed_paths")) {
        (Some(p_val), Some(c_val)) => match (as_str_vec(p_val), as_str_vec(c_val)) {
            (Some(p), Some(c)) => {
                let narrowed =
                    super::distill::narrow_allowed_paths(Some(&p), Some(&c))?.unwrap_or(c);
                Some(Value::Array(
                    narrowed.into_iter().map(Value::String).collect(),
                ))
            }
            (None, _) => Some(p_val.clone()),
            (_, None) => Some(c_val.clone()),
        },
        (Some(v), None) | (None, Some(v)) => Some(v.clone()),
        (None, None) => None,
    };
    if let Some(paths) = merged_paths {
        overrides.insert("allowed_paths".into(), paths);
    }

    Ok(OrchestratorSpec {
        planner,
        executor,
        leaf,
        max_replans,
        carry_patch,
        policy_overrides: Value::Object(overrides),
    })
}

fn parse_leaf_harness(raw: &str) -> Result<String, RichError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_input(
            "orchestrator leaf harness must be a non-empty string",
        ));
    }
    let canon = canonical_harness_id(trimmed);
    if !is_delegatable_harness(&canon) {
        return Err(invalid_input(format!(
            "orchestrator leaf supports 'codex', 'claude', or 'freehand' (got '{trimmed}')"
        )));
    }
    Ok(canon)
}

fn parse_orchestrator_leaf(raw: &Value) -> Result<OrchestratorLeafSpec, RichError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| invalid_input("orchestrator `leaf` must be a JSON object"))?;

    let route = if let Some(route_val) = obj.get("route") {
        let arr = route_val
            .as_array()
            .ok_or_else(|| invalid_input("orchestrator `leaf.route` must be a string array"))?;
        if arr.is_empty() || arr.len() > MAX_LEAF_MCPS {
            return Err(invalid_input(format!(
                "orchestrator `leaf.route` supports 1..={MAX_LEAF_MCPS} entries (got {})",
                arr.len()
            )));
        }
        arr.iter()
            .map(|item| {
                item.as_str()
                    .ok_or_else(|| {
                        invalid_input("orchestrator `leaf.route` entries must be strings")
                    })
                    .and_then(parse_leaf_harness)
            })
            .collect::<Result<Vec<_>, _>>()?
    } else if let Some(h_val) = obj.get("harness") {
        let s = h_val
            .as_str()
            .ok_or_else(|| invalid_input("orchestrator `leaf.harness` must be a string"))?;
        vec![parse_leaf_harness(s)?]
    } else {
        return Err(invalid_input(
            "orchestrator `leaf` requires `route` or `harness`",
        ));
    };

    let mcps = match obj.get("mcps") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                invalid_input("orchestrator `leaf.mcps` must be an array of MCP names")
            })?;
            if arr.len() > MAX_LEAF_MCPS {
                return Err(invalid_input(format!(
                    "orchestrator `leaf.mcps` supports 0..={MAX_LEAF_MCPS} entries (got {})",
                    arr.len()
                )));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    invalid_input("orchestrator `leaf.mcps` entries must be strings")
                })?;
                if !is_valid_leaf_mcp_syntax(s) || s.chars().any(char::is_whitespace) {
                    return Err(invalid_input(format!(
                        "orchestrator `leaf.mcps` entry '{s}' must be non-empty without whitespace"
                    )));
                }
                if is_forbidden_leaf_mcp(s) {
                    return Err(invalid_input(format!(
                        "orchestrator `leaf.mcps` forbids recursive self-mount '{s}'"
                    )));
                }
                if !out.iter().any(|existing| existing == s) {
                    out.push(s.to_owned());
                }
            }
            out
        }
    };

    Ok(OrchestratorLeafSpec { route, mcps })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn orchestrator_spec_parses_valid_config_and_rejects_bad_replans_or_self_mcps() {
        let parsed = SwarmSpec::from_args(&json!({
            "allowed_paths": ["src"],
            "swarm": {
                "type": "orchestrator",
                "planner": { "harness": "claude", "model": "opus", "role": "architect" },
                "executor": { "harness": "codex", "effort": "high", "role": "implementer" },
                "leaf": { "route": ["claude-code", "codex"], "mcps": ["chrome-devtools"] },
                "max_replans": 3,
                "carry_patch": true,
                "allowed_paths": ["src/swarm"]
            }
        }))
        .unwrap()
        .expect("expected Some(SwarmSpec::Orchestrator)");

        match parsed {
            SwarmSpec::Orchestrator(spec) => {
                assert_eq!(spec.planner.harness.as_deref(), Some("claude"));
                assert_eq!(spec.executor.harness.as_deref(), Some("codex"));
                assert_eq!(spec.max_replans, 3);
                assert!(spec.carry_patch);
                let leaf = spec.leaf.expect("expected leaf spec");
                assert_eq!(leaf.route, vec!["claude", "codex"]);
                assert_eq!(leaf.mcps, vec!["chrome-devtools"]);
                assert_eq!(spec.policy_overrides["allowed_paths"], json!(["src/swarm"]));
            }
            other => panic!("expected Orchestrator variant, got {other:?}"),
        }

        // Single-harness leaf shorthand (`{"harness": "freehand"}`) and default max_replans=2
        let shorthand = SwarmSpec::from_args(&json!({
            "swarm": {
                "type": "orchestrator",
                "planner": { "harness": "codex" },
                "executor": { "harness": "codex" },
                "leaf": { "harness": "freehand" }
            }
        }))
        .unwrap()
        .unwrap();
        match shorthand {
            SwarmSpec::Orchestrator(spec) => {
                assert_eq!(spec.max_replans, 2);
                assert!(!spec.carry_patch);
                assert_eq!(spec.leaf.unwrap().route, vec!["freehand"]);
            }
            other => panic!("expected Orchestrator variant, got {other:?}"),
        }

        // max_replans > 3 must fail hard
        let bad_replans = SwarmSpec::from_args(&json!({
            "swarm": {
                "type": "orchestrator",
                "planner": { "harness": "codex" },
                "executor": { "harness": "codex" },
                "max_replans": 4
            }
        }))
        .unwrap_err();
        assert_eq!(bad_replans.kind, ErrorKind::InvalidInput);

        // Recursive self-MCPs ("ext-models-mcp" / "hub", case-insensitive) and whitespace MCPs must fail hard
        for forbidden_mcp in [
            "ext-models-mcp",
            "EXT-MODELS-MCP",
            "hub",
            "HUB",
            "bad mcp",
            "",
        ] {
            let err = SwarmSpec::from_args(&json!({
                "swarm": {
                    "type": "orchestrator",
                    "planner": { "harness": "codex" },
                    "executor": { "harness": "codex" },
                    "leaf": { "harness": "claude", "mcps": [forbidden_mcp] }
                }
            }))
            .unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput, "mcp '{forbidden_mcp}'");
        }

        // Unsupported leaf harness must fail hard
        let bad_leaf_harness = SwarmSpec::from_args(&json!({
            "swarm": {
                "type": "orchestrator",
                "planner": { "harness": "codex" },
                "executor": { "harness": "codex" },
                "leaf": { "harness": "deepseek" }
            }
        }))
        .unwrap_err();
        assert_eq!(bad_leaf_harness.kind, ErrorKind::InvalidInput);
    }
}
