//! Heap-bounded in-process Swarm subsystem (`types`, `registry`, `context`, `consensus`,
//! `panel`, `pipeline`, `debate`, `dag`, `distill`, `orchestrator`).

pub mod consensus;
pub mod context;
mod dag;
pub mod debate;
pub mod distill;
pub mod orchestrator;
pub mod panel;
pub mod pipeline;
pub mod registry;
pub mod types;

use crate::harness::{DispatchEnv, DispatchTarget};
use crate::swarm::types::{SwarmAgent, SwarmSpec};

pub fn agent_to_target(agent: &SwarmAgent) -> DispatchTarget {
    DispatchTarget {
        mode: None,
        worktree: None,
        harness: agent.harness.clone(),
        provider: agent.provider.clone(),
        model: agent.model.clone(),
        effort: agent.effort.clone(),
        service_tier: None,
        task_name: None,
        prompt_override: None,
        policy: None,
        validations: Vec::new(),
        delegate_to: None,
        leaf_mcps: None,
        seed_patch: None,
    }
}

pub fn execute_swarm(
    spec: SwarmSpec,
    task: &str,
    handoff_from: Option<&str>,
    env: &DispatchEnv,
    total_max_chars: usize,
) -> (bool, String, String) {
    let (kind, stage, total) = match &spec {
        SwarmSpec::Panel { agents, .. } => (
            Some(crate::metrics::SwarmKind::Panel),
            "swarm_panel",
            agents.len() as u64,
        ),
        SwarmSpec::Pipeline { stages } => (
            Some(crate::metrics::SwarmKind::Pipeline),
            "swarm_pipeline",
            stages.len() as u64,
        ),
        SwarmSpec::Dag { nodes } => (None, "swarm_dag", nodes.len() as u64),
        // Opening proposal, challenge/response pairs, then the judge.
        SwarmSpec::Debate(spec) => (
            Some(crate::metrics::SwarmKind::Debate),
            "swarm_debate",
            (2 * spec.rounds + 2) as u64,
        ),
        SwarmSpec::Orchestrator(spec) => (
            Some(crate::metrics::SwarmKind::Orchestrator),
            "swarm_orchestrator",
            (2 * spec.max_replans + 2) as u64,
        ),
    };
    if let Some(progress) = &env.progress {
        progress.set_stage(stage, total);
    }
    if let Some(kind) = kind {
        crate::metrics::swarm_started(kind);
    }
    let name = kind.map_or("dag", |kind| kind.as_str());
    crate::observability::event(
        "info",
        "swarm_started",
        || serde_json::json!({ "kind": name, "total": total }),
    );
    let result = match spec {
        SwarmSpec::Panel {
            agents,
            consensus_threshold,
            parallel,
        } => panel::execute_panel(
            &agents,
            consensus_threshold,
            parallel,
            task,
            handoff_from,
            env,
            total_max_chars,
        ),
        SwarmSpec::Pipeline { stages } => {
            pipeline::execute_pipeline(stages, task, handoff_from, env, total_max_chars)
        }
        SwarmSpec::Debate(debate_spec) => {
            debate::execute_debate(&debate_spec, task, handoff_from, env, total_max_chars)
        }
        SwarmSpec::Dag { nodes } => dag::execute(nodes, task, handoff_from, env, total_max_chars),
        SwarmSpec::Orchestrator(orch_spec) => {
            orchestrator::execute_orchestrator(&orch_spec, task, handoff_from, env, total_max_chars)
        }
    };
    if let Some(kind) = kind {
        crate::metrics::swarm_finished(kind, result.0);
    }
    crate::observability::event(
        if result.0 { "warn" } else { "info" },
        "swarm_finished",
        || serde_json::json!({ "kind": name, "failed": result.0 }),
    );
    result
}
