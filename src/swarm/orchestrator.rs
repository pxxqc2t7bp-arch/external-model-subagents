//! In-turn dual-model Orchestrator state machine (read-only Planner + isolated Worktree Executor
//! with optional Unix read-only Leaf delegation and zero-pollution friction re-planning).

use crate::delegation::ephemeral_keep_session;
use crate::delivery::DeliveryPolicy;
use crate::harness::{DispatchEnv, TargetRunResult, WorkMode};
use crate::sandbox::is_cancelled;
use crate::swarm::agent_to_target;
use crate::swarm::distill::{
    build_distilled_receipt, distill_chars, narrow_allowed_paths, parse_plan_contract, take_chars,
    ExecStatus, PlanContract,
};
use crate::swarm::types::OrchestratorSpec;
use crate::usage::UsageAccumulator;
use std::fmt::Write;
use std::path::PathBuf;
use std::time::Instant;

const MAX_STEPS_TEXT_CHARS: usize = 1_600;
const MAX_REPLAN_TASK_CHARS: usize = 1_600;
const MAX_REPLAN_PROMPT_CHARS: usize = 6_000;

fn finish(
    failed: bool,
    usage: &UsageAccumulator,
    wall_start: Instant,
    body: &str,
    reason: impl Into<String>,
) -> (bool, String, String) {
    let banner = usage.format_banner("swarm_usage", wall_start.elapsed().as_millis() as u64);
    (
        failed,
        format!("[swarm=orchestrator]\n{banner}{body}"),
        reason.into(),
    )
}

fn record_target_usage(usage: &mut UsageAccumulator, res: &TargetRunResult) {
    usage.add(&res.metrics);
    for cm in &res.child_metrics {
        usage.add(cm);
    }
}

fn terminal_abort_reason(res: &TargetRunResult, env: &DispatchEnv) -> Option<&'static str> {
    let exec = res.receipt.as_ref().map(|r| r.execution);
    if exec == Some("cancelled")
        || is_cancelled(&env.cancel)
        || (exec.is_none()
            && (res.formatted.contains(" | status=cancelled]")
                || res.formatted.contains("\n[execution=cancelled | ")))
    {
        return Some("cancelled");
    }
    if exec == Some("timeout")
        || res.raw_body.starts_with("[status=timeout]")
        || (exec.is_none()
            && (res.formatted.contains(" | status=timeout]")
                || res.formatted.contains("\n[execution=timeout | ")))
    {
        return Some("timed out");
    }
    None
}

fn format_plan_steps(plan: &PlanContract) -> String {
    if plan.steps.is_empty() {
        return take_chars(&format!("1. {}", plan.summary), MAX_STEPS_TEXT_CHARS);
    }
    let mut out = String::new();
    for (idx, step) in plan.steps.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = write!(out, "{}. {step}", idx + 1);
        if out.chars().count() >= MAX_STEPS_TEXT_CHARS {
            return take_chars(&out, MAX_STEPS_TEXT_CHARS);
        }
    }
    out
}

struct ReplanPromptCtx<'a> {
    role: &'a str,
    attempt: usize,
    max_replans: usize,
    scope_hint: &'a str,
    task: &'a str,
    plan_summary: &'a str,
    steps_text: &'a str,
    receipt_card: &'a str,
}

fn build_replan_prompt(ctx: &ReplanPromptCtx<'_>) -> String {
    let prefix = format!(
        "You are {} (read-only Re-planner, revision {}/{}).\n\
         The previous Executor attempt did not complete cleanly. Diagnose the distilled receipt below \
         and produce a revised `ORCHESTRATOR_PLAN:` followed by a single JSON object:\n\
         {{\"summary\":\"...\",\"steps\":[\"...\"],\"allowed_paths\":[\"...\"],\"replan_triggers\":[\"...\"]}}{}\n\n\
         ### Original Task\n",
        ctx.role, ctx.attempt, ctx.max_replans, ctx.scope_hint
    );
    let suffix = format!(
        "\n\n### Previous Plan Summary\n{}\n\n\
         ### Previous Steps\n{}\n\n\
         ### Distilled Executor Receipt\n{}",
        ctx.plan_summary, ctx.steps_text, ctx.receipt_card
    );
    let fixed_chars = prefix.chars().count() + suffix.chars().count();
    let task_cap = MAX_REPLAN_PROMPT_CHARS
        .saturating_sub(fixed_chars)
        .min(MAX_REPLAN_TASK_CHARS);
    let bounded_task = distill_chars(ctx.task, task_cap);
    take_chars(
        &format!("{prefix}{bounded_task}{suffix}"),
        MAX_REPLAN_PROMPT_CHARS,
    )
}

pub fn execute_orchestrator(
    spec: &OrchestratorSpec,
    task: &str,
    handoff_from: Option<&str>,
    env: &DispatchEnv,
    total_max_chars: usize,
) -> (bool, String, String) {
    let wall_start = Instant::now();
    let mut usage = UsageAccumulator::default();
    let per_budget = (total_max_chars / (2 * spec.max_replans + 2)).max(1200);
    let mut report = String::new();

    let base_policy = match DeliveryPolicy::parse(
        &spec.policy_overrides,
        &DeliveryPolicy::default(),
        &env.cwd,
        true,
    ) {
        Ok(policy) => policy,
        Err(err) => {
            let _ = write!(report, "\n\n### Policy Error\n{err}");
            return finish(true, &usage, wall_start, &report, "invalid delivery policy");
        }
    };

    if is_cancelled(&env.cancel) {
        return finish(
            true,
            &usage,
            wall_start,
            "\n\nCancelled before planner",
            "cancelled",
        );
    }

    let mut planner_target = agent_to_target(&spec.planner);
    planner_target.mode = Some(WorkMode::Plan);
    planner_target.worktree = Some(false);
    planner_target.policy = Some(DeliveryPolicy::default());
    let planner_keep = ephemeral_keep_session(spec.planner.harness.as_deref());

    let scope_hint = base_policy.allowed_paths.as_ref().map_or_else(String::new, |paths| {
        format!(
            "\nParent allowed_paths constraint (`allowed_paths` in your plan MUST be a subset of these paths): {paths:?}"
        )
    });

    let planner_prompt = format!(
        "You are {} (read-only Planner). Inspect and plan without modifying any files.\n\
         - If this task is purely a question, explanation, or code review requiring zero file changes, \
         begin your first line with `ORCHESTRATOR_DIRECT_ANSWER:` followed by your complete answer.\n\
         - Otherwise, output `ORCHESTRATOR_PLAN:` followed by a single JSON object:\n\
         {{\"summary\":\"...\",\"steps\":[\"...\"],\"allowed_paths\":[\"...\"],\"replan_triggers\":[\"...\"]}}{scope_hint}\n\n\
         Task:\n{task}",
        spec.planner.role
    );

    crate::observability::event(
        "info",
        "swarm_orchestrator_planner_started",
        || serde_json::json!({ "max_replans": spec.max_replans }),
    );

    let planner_res = env.run_target(
        (0, "planner", &planner_target),
        &planner_prompt,
        handoff_from,
        None,
        planner_keep,
        per_budget,
    );
    record_target_usage(&mut usage, &planner_res);
    let _ = write!(report, "\n\n### Planner\n{}", planner_res.formatted);

    if let Some(abort) = terminal_abort_reason(&planner_res, env) {
        return finish(true, &usage, wall_start, &report, abort);
    }
    if planner_res.failed {
        return finish(true, &usage, wall_start, &report, "planner failed");
    }

    let mut plan = parse_plan_contract(&planner_res.raw_body);
    if plan.direct_answer.is_some() {
        return finish(
            false,
            &usage,
            wall_start,
            &report,
            "direct answer (0 executor runs)",
        );
    }

    let mut prev_patch_path: Option<PathBuf> = None;
    let exec_keep = ephemeral_keep_session(spec.executor.harness.as_deref());

    for attempt in 0..=spec.max_replans {
        if is_cancelled(&env.cancel) {
            return finish(true, &usage, wall_start, &report, "cancelled");
        }

        let narrowed = match narrow_allowed_paths(
            base_policy.allowed_paths.as_deref(),
            plan.allowed_paths.as_deref(),
        ) {
            Ok(paths) => paths,
            Err(err) => {
                let _ = write!(
                    report,
                    "\n\n### Scope Violation (attempt {})\n{err}",
                    attempt + 1
                );
                return finish(true, &usage, wall_start, &report, "plan scope violation");
            }
        };

        let effective_policy = DeliveryPolicy {
            allowed_paths: narrowed,
            ..base_policy.clone()
        };
        let scope_note = effective_policy
            .allowed_paths
            .as_ref()
            .map_or_else(String::new, |paths| {
                format!("\nAllowed write paths (strictly enforced): {paths:?}")
            });
        let triggers_note = if plan.replan_triggers.is_empty() {
            String::new()
        } else {
            format!("\nRe-plan triggers: {:?}", plan.replan_triggers)
        };

        let mut exec_target = agent_to_target(&spec.executor);
        exec_target.mode = Some(WorkMode::Write);
        exec_target.worktree = Some(true);
        exec_target.policy = Some(effective_policy);
        if let Some(leaf) = spec.leaf.as_ref().filter(|_| cfg!(unix)) {
            exec_target.delegate_to = Some(leaf.route.clone());
            exec_target.leaf_mcps = (!leaf.mcps.is_empty()).then(|| leaf.mcps.clone());
        }
        let seeded_note = if attempt > 0 && spec.carry_patch {
            exec_target.seed_patch = prev_patch_path.take();
            if exec_target.seed_patch.is_some() {
                "\nNote: Your isolated worktree has been pre-seeded with the patch from the previous attempt; inspect current git diff before editing."
            } else {
                ""
            }
        } else {
            ""
        };

        let steps_text = format_plan_steps(&plan);
        let exec_prompt = format!(
            "You are {} (isolated Worktree Executor, attempt {}/{}).\n\
             Execute the approved plan cleanly and verify your changes.{scope_note}{triggers_note}{seeded_note}\n\n\
             ### Task\n{task}\n\n\
             ### Plan Summary\n{}\n\n\
             ### Steps\n{steps_text}\n\n\
             ### Status Protocol\n\
             End your response with exactly one standalone status line:\n\
             - `ORCHESTRATOR_STATUS: COMPLETED` when implementation and verification succeed;\n\
             - `ORCHESTRATOR_STATUS: FRICTION: <one-line reason>` if a plan assumption fails, an interface conflicts, or verification fails repeatedly and needs re-planning;\n\
             - `ORCHESTRATOR_STATUS: BLOCKED: <one-line reason>` only for unrecoverable external blockers (e.g. missing credentials/permissions).",
            spec.executor.role,
            attempt + 1,
            spec.max_replans + 1,
            plan.summary,
        );

        let exec_role = format!("executor_{}", attempt + 1);
        crate::observability::event(
            "info",
            "swarm_orchestrator_executor_started",
            || serde_json::json!({ "attempt": attempt + 1 }),
        );
        let exec_res = env.run_target(
            (attempt * 2 + 1, &exec_role, &exec_target),
            &exec_prompt,
            (attempt == 0).then_some(handoff_from).flatten(),
            None,
            exec_keep,
            per_budget,
        );
        record_target_usage(&mut usage, &exec_res);

        let receipt = build_distilled_receipt(&exec_res, 1800);
        let _ = write!(
            report,
            "\n\n### Executor (attempt {})\n{}",
            attempt + 1,
            receipt.formatted_card
        );
        if exec_res.receipt.is_none() {
            let _ = write!(report, "\n{}", exec_res.formatted);
        }

        if let Some(abort) = terminal_abort_reason(&exec_res, env) {
            return finish(true, &usage, wall_start, &report, abort);
        }
        if !exec_res.failed
            && !receipt.delivery_blocks
            && matches!(receipt.status, ExecStatus::Completed)
        {
            return finish(
                false,
                &usage,
                wall_start,
                &report,
                format!("completed on executor attempt {}", attempt + 1),
            );
        }
        if let ExecStatus::Blocked(reason) = &receipt.status {
            return finish(
                true,
                &usage,
                wall_start,
                &report,
                format!("executor blocked: {reason}"),
            );
        }
        if attempt == spec.max_replans {
            return finish(
                true,
                &usage,
                wall_start,
                &report,
                format!(
                    "exhausted max_replans ({}) on executor attempt {}",
                    spec.max_replans,
                    attempt + 1
                ),
            );
        }

        let DistilledReceiptParts {
            patch_path,
            formatted_card,
        } = DistilledReceiptParts {
            patch_path: receipt.patch_path,
            formatted_card: receipt.formatted_card,
        };
        if spec.carry_patch {
            prev_patch_path = patch_path.filter(|p| p.is_file());
        }

        // Bounded friction re-plan: feed ONLY bounded original task, prior plan outline, and distilled receipt card.
        let replan_prompt = build_replan_prompt(&ReplanPromptCtx {
            role: &spec.planner.role,
            attempt: attempt + 1,
            max_replans: spec.max_replans,
            scope_hint: &scope_hint,
            task,
            plan_summary: &plan.summary,
            steps_text: &steps_text,
            receipt_card: &formatted_card,
        });

        let replan_role = format!("replanner_{}", attempt + 1);
        crate::observability::event(
            "info",
            "swarm_orchestrator_replanner_started",
            || serde_json::json!({ "attempt": attempt + 1 }),
        );
        let replan_res = env.run_target(
            (attempt * 2 + 2, &replan_role, &planner_target),
            &replan_prompt,
            None,
            None,
            planner_keep,
            per_budget,
        );
        record_target_usage(&mut usage, &replan_res);
        let _ = write!(
            report,
            "\n\n### Re-planner (attempt {})\n{}",
            attempt + 1,
            replan_res.formatted
        );

        if let Some(abort) = terminal_abort_reason(&replan_res, env) {
            return finish(true, &usage, wall_start, &report, abort);
        }
        if replan_res.failed {
            return finish(
                true,
                &usage,
                wall_start,
                &report,
                format!("replanner failed on attempt {}", attempt + 1),
            );
        }

        let next_plan = parse_plan_contract(&replan_res.raw_body);
        if next_plan.direct_answer.is_some() || next_plan.steps.is_empty() {
            return finish(
                true,
                &usage,
                wall_start,
                &report,
                format!(
                    "replanner returned direct answer instead of revised plan on attempt {}",
                    attempt + 1
                ),
            );
        }
        plan = next_plan;
    }

    finish(
        true,
        &usage,
        wall_start,
        &report,
        "orchestrator loop terminated without completion",
    )
}

struct DistilledReceiptParts {
    patch_path: Option<PathBuf>,
    formatted_card: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_plan_steps_and_replan_prompt_enforce_hard_char_caps() {
        let plan = PlanContract {
            direct_answer: None,
            steps: (0..12)
                .map(|i| format!("Step {i}: {}", "A".repeat(230)))
                .collect(),
            allowed_paths: Some(vec!["src/swarm".into()]),
            replan_triggers: vec!["compile error".into()],
            summary: "B".repeat(400),
        };
        let steps_text = format_plan_steps(&plan);
        assert!(steps_text.chars().count() <= MAX_STEPS_TEXT_CHARS);

        let huge_task = format!("TASK_START {} TASK_END", "Z".repeat(20_000));
        let receipt_card = format!(
            "[1. pointers] call_id=c1\n[5. conclusion] {}",
            "R".repeat(1700)
        );
        let replan = build_replan_prompt(&ReplanPromptCtx {
            role: "architect",
            attempt: 1,
            max_replans: 2,
            scope_hint: "\nParent allowed_paths constraint: [\"src/swarm\"]",
            task: &huge_task,
            plan_summary: &plan.summary,
            steps_text: &steps_text,
            receipt_card: &receipt_card,
        });
        assert!(
            replan.chars().count() <= MAX_REPLAN_PROMPT_CHARS,
            "replan chars {} > {}",
            replan.chars().count(),
            MAX_REPLAN_PROMPT_CHARS
        );
        assert!(replan.contains("TASK_START"));
        assert!(replan.contains("TASK_END"));
        assert!(replan.ends_with(&receipt_card));
    }
}
