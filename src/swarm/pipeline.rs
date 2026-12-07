use crate::sandbox::is_cancelled;
use std::borrow::Cow;

use serde_json::Value;

use super::agent_to_target;
use super::context::SwarmContext;
use super::types::{SwarmStage, ValidationRule};
use crate::error::{ErrorKind, RichError};
use crate::harness::DispatchEnv;
use crate::usage::UsageAccumulator;
use std::time::Instant;

pub fn execute_pipeline(
    stages: Vec<SwarmStage>,
    task: &str,
    handoff_from: Option<&str>,
    env: &DispatchEnv,
    total_max_chars: usize,
) -> (bool, String, String) {
    let wall_start = Instant::now();
    let mut usage = UsageAccumulator::default();
    let ctx = SwarmContext::new();
    let per_budget = (total_max_chars / stages.len()).max(800);
    let mut report = String::new();
    let mut prev_output = String::new();
    let mut passed = 0;
    let mut all_failed = true;
    let stage_count = stages.len();
    for (i, stage) in stages.into_iter().enumerate() {
        report.push_str(&format!("\n\n### Stage {}: {}\n", i + 1, stage.name));
        if is_cancelled(&env.cancel) {
            crate::observability::event(
                "warn",
                "swarm_pipeline_cancelled",
                || serde_json::json!({ "stage": i + 1 }),
            );
            let err = RichError::new(ErrorKind::ExecutionFailed, "Pipeline cancelled");
            report.push_str(&err.to_string());
            all_failed = true;
            break;
        }
        crate::observability::event(
            "info",
            "swarm_pipeline_stage_started",
            || serde_json::json!({ "stage": i + 1, "continue_on_error": stage.continue_on_error }),
        );
        let prompt = match &stage.input_template {
            Some(tpl) => Cow::Owned(ctx.render_template(tpl, task, &prev_output)),
            None if i == 0 => Cow::Borrowed(task),
            None => Cow::Owned(format!(
                "{task}\n\n### Previous stage output\n{prev_output}"
            )),
        };
        let mut target = agent_to_target(&stage.agent);
        target.validations = stage.validations;
        let res = env.run_target(
            (i, &stage.name, &target),
            &format!("You are {}.\n\n{prompt}", stage.agent.role),
            if i == 0 { handoff_from } else { None },
            None,
            false,
            per_budget,
        );
        usage.add(&res.metrics);
        report.push_str(&res.formatted);
        crate::observability::event(
            if res.failed { "warn" } else { "info" },
            "swarm_pipeline_stage_finished",
            || {
                serde_json::json!({
                    "stage": i + 1,
                    "failed": res.failed,
                    "continuing_on_error": res.failed && stage.continue_on_error,
                })
            },
        );
        if res.failed {
            if !stage.continue_on_error {
                report.push_str("\n\nError: Stage execution failed");
                all_failed = true;
                break;
            }
            report.push_str("\n\nWarning: Stage execution failed; continuing pipeline");
        } else {
            passed += 1;
            all_failed = false;
            ctx.set_note(stage.name.clone(), res.raw_body.clone());
            ctx.record_stage_handoff(stage.name.clone(), res.call_id);
        }
        prev_output = res.raw_body;
    }
    let banner = usage.format_banner("swarm_usage", wall_start.elapsed().as_millis() as u64);
    report.insert_str(0, &format!("[swarm=pipeline]\n{banner}"));
    (
        all_failed,
        report,
        format!("{passed}/{stage_count} stages passed"),
    )
}

pub(crate) fn validate(rule: &ValidationRule, output: &str) -> Option<RichError> {
    let valid = match rule {
        ValidationRule::NonEmpty => !output.trim().is_empty(),
        ValidationRule::JsonValid => serde_json::from_str::<Value>(output).is_ok(),
        ValidationRule::Contains(text) => output.contains(text.as_str()),
        ValidationRule::MinChars(min) => output.chars().count() >= *min,
    };
    (!valid).then(|| {
        RichError::new(
            ErrorKind::ExecutionFailed,
            format!("Output validation failed: {rule:?}"),
        )
    })
}
