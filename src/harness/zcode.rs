//! ZCode CLI adapter (`zcode -p` standalone binary or `node zcode.cjs -p`).

use super::cli_config::{config_args, reported_effort};
use crate::harness::catalog::HarnessInventory;
use crate::harness::discovery::{bins, home_dir};
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use serde_json::Value;
use std::env;
use std::path::PathBuf;

pub struct ZCodeAdapter;

impl HarnessAdapter for ZCodeAdapter {
    fn id(&self) -> &str {
        "zcode"
    }

    fn strengths(&self) -> &str {
        "Multi-provider GLM / Claude / Ark / DeepSeek headless coding & analysis"
    }

    fn is_available(&self) -> bool {
        let b = bins();
        b.zcode_standalone.is_some() || (b.zcode_script.is_some() && b.node.is_some())
    }

    fn binary_display(&self) -> String {
        let b = bins();
        if let Some(ref p) = b.zcode_standalone {
            p.display().to_string()
        } else if let Some(ref s) = b.zcode_script {
            s.display().to_string()
        } else {
            "(not found)".into()
        }
    }

    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let b = bins();
        let (program, mut args) = if let Some(ref bin) = b.zcode_standalone {
            (bin.clone(), Vec::new())
        } else if let (Some(ref node), Some(ref script)) = (&b.node, &b.zcode_script) {
            (node.clone(), vec![script.to_string_lossy().into_owned()])
        } else {
            return Err("zcode CLI not found".into());
        };

        let flags = config_args("zcode", &program, &args, req)?;
        let mode = match req.mode {
            WorkMode::Plan => "plan",
            WorkMode::Write => "edit",
            WorkMode::Full => "yolo",
        };

        args.extend([
            "-p".into(),
            req.cli_prompt(),
            "--mode".into(),
            mode.into(),
            "--cwd".into(),
            req.cwd.to_string_lossy().into_owned(),
            "--no-color".into(),
        ]);
        args.extend(flags);

        if let Some(ref sid) = req.session_id {
            if sid.eq_ignore_ascii_case("last") {
                args.push("-c".into());
            } else {
                args.extend(["--resume".into(), sid.clone()]);
            }
        }

        let mut envs = Vec::new();
        let builtin = env::var_os("ZCODE_BUILTIN_PROVIDER_CONFIG_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(
                    "/Applications/ZCode.app/Contents/Resources/config/provider/zcode-builtin.json",
                )
            });
        if builtin.is_file() {
            envs.push((
                "ZCODE_BUILTIN_PROVIDER_CONFIG_FILE".into(),
                builtin.to_string_lossy().into_owned(),
            ));
        }
        let personal = env::var_os("ZCODE_PERSONAL_PROVIDER_CONFIG_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".zcode/v2/provider_config.json"));
        if personal.is_file() {
            envs.push((
                "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE".into(),
                personal.to_string_lossy().into_owned(),
            ));
        }

        Ok(CommandSpec {
            program,
            args,
            envs,
            env_remove: Vec::new(),
            stdin_data: None,
            cwd: req.cwd.clone(),
            output_file: None,
            temp_files: Vec::new(),
        })
    }

    fn apply_headless_guard(&self, spec: &mut CommandSpec) {
        spec.args.extend([
            "--no-browser".into(),
            "--workflow-mode".into(),
            "disabled".into(),
            "--agent-always-background".into(),
            "off".into(),
        ]);
    }

    fn apply_project_rules(
        &self,
        rules: ProjectRulesMode,
        _req: &RunRequest,
        spec: &mut CommandSpec,
    ) {
        if rules == ProjectRulesMode::Off {
            spec.envs
                .push(("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into()));
        }
    }

    fn apply_capabilities(
        &self,
        caps: &CapabilityMode,
        _inv: &HarnessInventory,
        _req: &RunRequest,
        spec: &mut CommandSpec,
    ) -> Result<(), String> {
        if matches!(caps, CapabilityMode::Code) {
            spec.args.extend(["--toolsearch-mode".into(), "off".into()]);
        }
        Ok(())
    }

    fn on_stdout_line_bounded(&self, line: &str, truncated: bool, state: &mut ParseState) {
        if !truncated {
            self.on_stdout_line(line, state);
        }
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        let trimmed = line.trim();
        // Keep compact stream envelopes (including tool inputs) out of the raw tail.
        if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
            state.raw_tail.push_contiguous_line(line.trim_end());
        }
        let json = if trimmed.starts_with('{') && trimmed.ends_with('}') {
            trimmed
        } else if trimmed == "}" {
            // Preserve indentation so nested objects cannot hide the outer opening brace.
            let tail = state.raw_tail.as_str();
            tail.rfind("\n{\n").map_or(tail, |i| &tail[i + 1..])
        } else {
            return;
        };
        match serde_json::from_str::<Value>(json) {
            Ok(v) => {
                // Stream payloads also carry prompt text and tool results. Consume
                // only the runtime's model request metadata, never log a raw payload.
                if let Some(payload) = v.get("payload") {
                    if v["type"] == "session.updated"
                        && payload["messageCount"].is_u64()
                        && v["parentToolUseId"].is_null()
                        && v["parent_tool_use_id"].is_null()
                        && state
                            .session_id
                            .as_deref()
                            .is_none_or(|id| v["sessionId"] == id)
                    {
                        state.report_config(payload["modelId"].as_str(), reported_effort(payload));
                    }
                    return;
                }
                if v["parent_tool_use_id"].is_null() && v["parentToolUseId"].is_null() {
                    let report = match v["type"].as_str() {
                        Some("system") if v["subtype"].is_null() || v["subtype"] == "init" => {
                            Some(&v)
                        }
                        Some("assistant") => Some(&v["message"]),
                        Some("result") => Some(&v),
                        None if v["response"].is_string() || v["result"].is_string() => Some(&v),
                        _ => None,
                    };
                    if let Some(report) = report {
                        let model = report["model"]
                            .as_str()
                            .or_else(|| report["modelId"].as_str());
                        state.report_config(
                            model,
                            reported_effort(report).or_else(|| reported_effort(&v)),
                        );
                    }
                }
                crate::usage::set_openai_or_generic_usage(&mut state.usage, &v);
                if let Some(id) = v["sessionId"].as_str().or_else(|| v["session_id"].as_str()) {
                    state.session_id = Some(id.into());
                }
                let response = v["response"].as_str().or_else(|| v["result"].as_str());
                state.is_error |= v["is_error"] == true || !v["error"].is_null();
                if let Some(text) = super::error_text(&v).or(response) {
                    if !state.is_error && !text.is_empty() {
                        state.note_output();
                    }
                    state.observe(if state.is_error {
                        crate::turn::UiEvent::Error(text)
                    } else {
                        crate::turn::UiEvent::ReplyReplace(text)
                    });
                    state.record_result(text);
                } else if !v["error"].is_null() {
                    state.last_message = Some(v["error"].to_string());
                }
            }
            // A nested closing brace arrives before the outer frame is complete.
            Err(e) if line.starts_with('}') => {
                state.is_error = true;
                state.last_message = Some(format!(
                    "Incomplete ZCode JSON in the bounded output buffer: {e}"
                ));
            }
            Err(_) => {}
        }
    }
}
