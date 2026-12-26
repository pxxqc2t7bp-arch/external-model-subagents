//! Explicit Google CLI routes. One structured invocation per turn.
use super::{
    discovery::find_binary, native_session, CapabilityMode, HarnessAdapter, ParseState,
    ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq)]
pub enum GoogleCli {
    Antigravity,
    Gemini,
}

impl GoogleCli {
    fn binary(&self) -> Option<PathBuf> {
        match self {
            Self::Antigravity => find_binary("agy", Some("EXT_MODELS_AGY_BIN")),
            Self::Gemini => find_binary("gemini", Some("EXT_MODELS_GEMINI_BIN")),
        }
    }
}

impl HarnessAdapter for GoogleCli {
    fn id(&self) -> &str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Gemini => "gemini",
        }
    }
    fn strengths(&self) -> &str {
        "Headless CLI, structured output, native conversation resume and next-turn steering"
    }
    fn is_available(&self) -> bool {
        self.binary().is_some()
    }
    fn binary_display(&self) -> String {
        self.binary()
            .map_or_else(|| "(not found)".into(), |p| p.display().to_string())
    }
    fn model_inventory(&self) -> Option<super::catalog::HarnessInventory> {
        Some(super::catalog::HarnessInventory {
            auth_mode: "Google CLI (unverified)".into(),
            ..Default::default()
        })
    }
    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        if req.review_base.is_some()
            || req.provider.is_some()
            || req.service_tier.is_some()
            || req.project_rules == ProjectRulesMode::Off
            || matches!(req.capabilities, CapabilityMode::Selective(_))
        {
            return Err("Google CLI does not implement review_base, provider override, service tier, rules=off or selective MCPs".into());
        }
        let agy = *self == Self::Antigravity;
        let mut args = vec!["--output-format".into(), "stream-json".into()];
        let prompt = match &req.worker_system_patch {
            Some(patch) => format!("{patch}\n{}", req.effective_prompt),
            None => req.effective_prompt.clone(),
        };
        let mode = match (agy, req.mode) {
            (_, WorkMode::Plan) => "plan",
            (true, _) => "accept-edits",
            (false, _) => "auto_edit",
        };
        let stdin = if agy {
            args.extend([
                "--no-server".into(),
                "--mode".into(),
                mode.into(),
                "--input-format".into(),
                "stream-json".into(),
            ]);
            if req.capabilities == CapabilityMode::Code {
                args.extend([
                    "--settings".into(),
                    r#"{"permissions":{"deny":["mcp(*)"]}}"#.into(),
                ]);
            }
            let frame = json!({"event":"user","message":{"content":prompt}});
            format!("{frame}\n")
        } else {
            args.extend([
                "--approval-mode".into(),
                mode.into(),
                "--prompt".into(),
                "Read the task from standard input.".into(),
            ]);
            if req.capabilities == CapabilityMode::Code {
                args.extend([
                    "--allowed-mcp-server-names".into(),
                    "ext-models-none".into(),
                ]);
            }
            prompt
        };
        if let Some(model) = &req.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &req.effort {
            if !agy {
                return Err("Gemini CLI has no effort flag".into());
            }
            args.extend(["--effort".into(), effort.clone()]);
        }
        if let Some(id) = &req.session_id {
            native_session(self.id(), id).ok_or("Supply an exact Google CLI session ID")?;
            args.extend([
                if agy { "--conversation" } else { "--resume" }.into(),
                id.clone(),
            ]);
        }
        Ok(CommandSpec {
            program: self.binary().ok_or("Google CLI unavailable")?,
            args,
            stdin_data: Some(stdin),
            temp_files: vec![],
            cwd: req.cwd.clone(),
            envs: vec![],
            env_remove: vec![],
            output_file: None,
        })
    }

    fn expects_final_envelope(&self) -> bool {
        true
    }

    fn on_stdout_line_bounded(&self, line: &str, truncated: bool, state: &mut ParseState) {
        if truncated {
            state.is_error = true;
        } else {
            self.on_stdout_line(line, state);
        }
    }
    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let agy = *self == Self::Antigravity;
        let kind = v[if agy { "event" } else { "type" }].as_str();
        let data = if agy && kind == Some("result") {
            &v["result"]
        } else {
            &v
        };
        let id = data[if agy { "conversation_id" } else { "session_id" }].as_str();
        if let Some(id) = id.filter(|id| state.session_id.as_deref() != Some(id)) {
            if let Some(event) = native_session(self.id(), id) {
                state.session_id = Some(id.into());
                state.emit(event);
            }
        }
        match kind {
            Some("init") => state.report_config(data["model"].as_str(), None),
            Some("message") if !agy && data["role"] == "assistant" => {
                if let Some(delta) = data["content"].as_str() {
                    let buf = state.last_message.get_or_insert_with(String::new);
                    if buf.len() + delta.len() <= 256 * 1024 {
                        buf.push_str(delta);
                    } else {
                        state.is_error = true;
                    }
                }
            }
            Some("result") => {
                state.saw_final_envelope = true;
                let success = data["status"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("success"));
                if !success {
                    state.is_error = true;
                    state.record_result(
                        data["error"]
                            .as_str()
                            .or_else(|| data["error"]["message"].as_str())
                            .unwrap_or("Google CLI returned a failure"),
                    );
                } else if agy {
                    state.record_result(data["response"].as_str().unwrap_or(""));
                } else {
                    let text = state.last_message.take().unwrap_or_default();
                    state.record_result(&text);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_concatenates_assistant_chunks_and_ignores_tool_results() {
        let mut state = ParseState::new();
        for line in [
            r#"{"type":"init","session_id":"demo-1","model":"gemini-test"}"#,
            r#"{"type":"message","role":"user","content":"do not echo"}"#,
            r#"{"type":"tool_result","content":"tool output"}"#,
            r#"{"type":"message","role":"assistant","content":"first "}"#,
            r#"{"type":"message","role":"assistant","content":"second"}"#,
            r#"{"type":"result","status":"success"}"#,
        ] {
            GoogleCli::Gemini.on_stdout_line(line, &mut state);
        }
        assert!(state.saw_final_envelope && !state.is_error);
        assert_eq!(state.session_id.as_deref(), Some("demo-1"));
        assert_eq!(state.last_message.as_deref(), Some("first second"));
    }

    #[test]
    fn agy_result_is_authoritative() {
        let mut state = ParseState::new();
        GoogleCli::Antigravity.on_stdout_line(
            r#"{"event":"result","result":{"conversation_id":"session-3","status":"ERROR","error":"blocked"}}"#,
            &mut state,
        );
        assert!(state.saw_final_envelope && state.is_error);
        assert_eq!(state.session_id.as_deref(), Some("session-3"));
        assert_eq!(state.last_message.as_deref(), Some("blocked"));
    }
}
