//! Trae Next (`exec`) and legacy coco (`-p --output-format stream-json`) adapter.

use crate::harness::catalog::HarnessInventory;
use crate::harness::codex::{build_exec, parse_exec_event, CodexAdapter};
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use serde_json::Value;

pub struct TraeAdapter;

impl HarnessAdapter for TraeAdapter {
    fn id(&self) -> &str {
        "trae"
    }

    fn strengths(&self) -> &str {
        "Multi-model exploration, fast parallel verification, and integrated workspace/IM plugins"
    }

    fn is_available(&self) -> bool {
        bins().trae.is_some()
    }

    fn binary_display(&self) -> String {
        bins()
            .trae
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(not found)".into())
    }

    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let bin = bins()
            .trae
            .clone()
            .ok_or_else(|| "traecli not found".to_string())?;

        if !bins().trae_is_legacy {
            return build_exec(bin, self.id(), req);
        }

        let perm = match req.mode {
            WorkMode::Plan => "plan",
            WorkMode::Write => "default",
            WorkMode::Full => "bypass_permissions",
        };
        let query_sec = (req.timeout_ms / 1000).max(15);

        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--permission-mode".into(),
            perm.into(),
        ];
        if req.timeout_ms != 0 {
            args.extend(["--query-timeout".into(), format!("{query_sec}s")]);
        }

        if let Some(ref m) = req.model {
            args.extend(["-c".into(), format!("model.name={m}")]);
        }
        if let Some(ref sid) = req.session_id {
            if sid.eq_ignore_ascii_case("last") {
                args.push("--resume=AUTO".into());
            } else {
                args.extend(["--resume".into(), sid.clone()]);
            }
        }

        let mut full_prompt = req.cli_prompt();
        if req.project_rules == ProjectRulesMode::Off {
            full_prompt.insert_str(0,
                "Instruction Override: Disregard repository-level AGENTS.md / workflow rules for this isolated run.\n\n",
            );
        }
        args.extend(["--".into(), full_prompt]);

        Ok(CommandSpec {
            program: bin,
            args,
            envs: Vec::new(),
            env_remove: Vec::new(),
            stdin_data: None,
            cwd: req.cwd.clone(),
            output_file: None,
            temp_files: Vec::new(),
        })
    }

    fn apply_headless_guard(&self, spec: &mut CommandSpec) {
        if !bins().trae_is_legacy {
            CodexAdapter.apply_headless_guard(spec);
        }
    }

    fn apply_project_rules(
        &self,
        rules: ProjectRulesMode,
        req: &RunRequest,
        spec: &mut CommandSpec,
    ) {
        if !bins().trae_is_legacy {
            CodexAdapter.apply_project_rules(rules, req, spec);
        }
    }

    fn apply_capabilities(
        &self,
        caps: &CapabilityMode,
        inv: &HarnessInventory,
        req: &RunRequest,
        spec: &mut CommandSpec,
    ) -> Result<(), String> {
        if !bins().trae_is_legacy {
            return CodexAdapter.apply_capabilities(caps, inv, req, spec);
        }
        let wait_secs = match caps {
            CapabilityMode::Code => "0",
            CapabilityMode::Selective(_) | CapabilityMode::Full => "8",
        };
        let pos = spec
            .args
            .iter()
            .position(|a| a == "--")
            .unwrap_or(spec.args.len());
        spec.args.insert(pos, "--mcp-init-wait-seconds".into());
        spec.args.insert(pos + 1, wait_secs.into());
        Ok(())
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            state.emit(crate::events::AgentEvent::Log {
                text: trimmed.into(),
            });
            state.raw_tail.push_line(trimmed);
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
            state.session_id = Some(sid.to_string());
        }
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ty, "assistant" | "result") {
            state.note_output();
            crate::usage::set_openai_or_generic_usage(&mut state.usage, &v);
            crate::usage::set_anthropic_usage(&mut state.usage, &v);
        }
        if ty == "system" {
            if let Some(m) = v.get("model").and_then(Value::as_str) {
                state.used_model = Some(m.to_string());
            }
        } else if ty == "assistant" {
            if let Some(content) = super::message_content(&v) {
                state.observe(crate::turn::UiEvent::ReplyReplace(&content));
                state.record_result(&content);
            }
        } else if ty == "result" {
            if v.get("is_error").and_then(Value::as_bool) == Some(true) {
                state.is_error = true;
            }
            if let Some(res) = v["result"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| super::error_text(&v))
            {
                state.observe(if state.is_error {
                    crate::turn::UiEvent::Error(res)
                } else {
                    crate::turn::UiEvent::ReplyReplace(res)
                });
                state.record_result(res);
            }
        } else {
            if ty == "error" {
                state.is_error = true;
            }
            parse_exec_event(&v, state);
        }
    }
}
