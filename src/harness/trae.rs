//! Trae Next (`exec`) and legacy coco (`-p --output-format stream-json`) adapter.

use super::cli_config::{explicit_choices, reported_effort};
use crate::harness::catalog::HarnessInventory;
use crate::harness::codex::{build_exec, parse_exec_event, CodexAdapter};
use crate::harness::discovery::bins;
use crate::harness::{
    CapabilityMode, HarnessAdapter, ParseState, ProjectRulesMode, RunRequest, WorkMode,
};
use crate::sandbox::CommandSpec;
use serde_json::Value;
use std::path::Path;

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

        let help = cli_help(&bin, &["--help"])?;
        if flag(&help, "exec") {
            // Keep v3 review, resume, provider, output file and stdin handling.
            let flags = exec_settings(&bin, req, &help)?;
            let mut base = req.clone();
            base.model = None;
            base.effort = None;
            let mut spec = build_exec(bin, self.id(), &base)?;
            spec.args.splice(1..1, flags);
            return Ok(spec);
        }
        if !flag(&help, "--output-format") || !flag(&help, "--permission-mode") {
            return Err("Trae: unsupported CLI, cannot enforce permissions".into());
        }
        let mut args = legacy_args(req, &help)?;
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
        if spec.args.first().is_some_and(|a| a == "exec") {
            CodexAdapter.apply_headless_guard(spec);
        }
    }

    fn apply_project_rules(
        &self,
        rules: ProjectRulesMode,
        req: &RunRequest,
        spec: &mut CommandSpec,
    ) {
        if spec.args.first().is_some_and(|a| a == "exec") {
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
        if spec.args.first().is_some_and(|a| a == "exec") {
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
        if v["parent_tool_use_id"].is_null() && v["parentToolUseId"].is_null() {
            let report = match ty {
                "system" | "thread.started" | "turn.started" | "turn.completed" | "result" => {
                    Some(&v)
                }
                "assistant" => Some(&v["message"]),
                _ => None,
            };
            if let Some(report) = report {
                state.report_config(
                    report["model"].as_str(),
                    reported_effort(report).or_else(|| reported_effort(&v)),
                );
            }
        }
        if ty == "assistant" {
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

// Bound both time and output. Probes never receive the task or run an agent.
fn probe(bin: &Path, args: &[&str]) -> Result<(i32, String, String), String> {
    let spec = CommandSpec {
        program: bin.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: std::env::current_dir().map_err(|e| e.to_string())?,
        envs: vec![],
        env_remove: vec![],
        stdin_data: None,
        temp_files: Vec::new(),
        output_file: None,
    };
    let mut output = String::new();
    let mut overflow = false;
    let timeout = std::time::Duration::from_secs(5);
    let result = crate::sandbox::run_supervised(
        &spec,
        timeout,
        timeout,
        Default::default(),
        |line, truncated| {
            overflow |= truncated || output.len() + line.len() > 1024 * 1024;
            if !overflow {
                output.push_str(line);
                output.push('\n');
            }
        },
    )?;
    if result.timed_out || result.idle_timed_out || overflow {
        return Err(format!("Trae: could not verify {}", args.join(" ")));
    }
    Ok((result.exit_code, output, result.stderr_tail))
}

fn cli_help(bin: &Path, args: &[&str]) -> Result<String, String> {
    let (code, out, err) = probe(bin, args)?;
    if code != 0 {
        return Err(format!("Trae: failed to inspect {}", args.join(" ")));
    }
    Ok(if out.trim().is_empty() { err } else { out })
}

fn flag(help: &str, name: &str) -> bool {
    help.split_whitespace()
        .any(|token| token.trim_end_matches(',') == name)
}

// Restrict values only when this option has its own explicit Clap choices.
fn check_choices(help: &str, option: &str, value: &str) -> Result<(), String> {
    let mut lines = help.lines().skip_while(|line| !flag(line, option));
    let Some(first) = lines.next() else {
        return Ok(());
    };
    // Some launchers print multiple options on one line.
    let section = std::iter::once(first)
        .chain(lines.take_while(|line| !line.trim_start().starts_with('-')))
        .flat_map(str::split_whitespace)
        .skip_while(|token| token.trim_end_matches(',') != option)
        .collect::<Vec<_>>()
        .join(" ");
    let description = section.split(" --").next().unwrap_or_default();
    if let Some(choices) = explicit_choices(description, option) {
        if !choices
            .split([',', '|'])
            .any(|choice| choice.trim().trim_matches(['\'', '"']) == value)
        {
            return Err(format!(
                "Trae: unsupported {option} '{value}', expected {choices}"
            ));
        }
    }
    Ok(())
}

fn legacy_args(req: &RunRequest, help: &str) -> Result<Vec<String>, String> {
    if req.effort.is_some() && !flag(help, "--effort") {
        return Err("Trae legacy CLI does not support effort".into());
    }
    if req.model.is_some() && !flag(help, "--model") && !flag(help, "-c") && !flag(help, "--config")
    {
        return Err("Trae legacy CLI does not support model overrides".into());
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

    if let Some(m) = &req.model {
        if flag(help, "--model") {
            check_choices(help, "--model", m)?;
            args.extend(["--model".into(), m.clone()]);
        } else {
            let config = if flag(help, "-c") { "-c" } else { "--config" };
            args.extend([config.into(), format!("model.name={m}")]);
        }
    }
    if let Some(level) = &req.effort {
        let level = level.to_ascii_lowercase();
        check_choices(help, "--effort", &level)?;
        args.extend(["--effort".into(), level]);
    }
    if let Some(ref sid) = req.session_id {
        if sid.eq_ignore_ascii_case("last") {
            args.push("--resume=AUTO".into());
        } else {
            args.extend(["--resume".into(), sid.clone()]);
        }
    }

    Ok(args)
}

fn exec_settings(bin: &Path, req: &RunRequest, root_help: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let help = cli_help(bin, &["exec", "--help"])?;
    if !flag(&help, "--json") || !flag(&help, "--sandbox") {
        return Err("Trae exec requires --json and --sandbox".into());
    }
    let sandbox = match req.mode {
        WorkMode::Plan => "read-only",
        WorkMode::Write => "workspace-write",
        WorkMode::Full => "danger-full-access",
    };
    if req.review_base.is_none() {
        check_choices(&help, "--sandbox", sandbox)?;
    }
    if req.session_id.is_some() && !flag(&help, "resume") {
        return Err("Trae exec does not support resume".into());
    }
    if let Some(model) = &req.model {
        let option = if flag(&help, "--model") {
            "--model"
        } else if flag(&help, "-m") {
            "-m"
        } else {
            return Err("Trae exec does not support --model".into());
        };
        if model.starts_with('-') || model.trim().is_empty() {
            return Err("Invalid Trae model".into());
        }
        check_choices(&help, option, model)?;
        args.extend([option.into(), model.clone()]);
    }
    if let Some(effort) = &req.effort {
        let effort = effort.trim().to_ascii_lowercase();
        if effort.is_empty()
            || !effort
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err("Invalid Trae effort".into());
        }
        if flag(&help, "--effort") {
            check_choices(&help, "--effort", &effort)?;
            args.extend(["--effort".into(), effort]);
        } else {
            let config = if flag(&help, "-c") {
                "-c"
            } else if flag(&help, "--config") {
                "--config"
            } else {
                return Err("Trae exec does not support effort overrides".into());
            };
            // Unknown TOML keys can be silently ignored. A negative type test on
            // the read-only features command verifies the key without a turn.
            if !help.contains("model_reasoning_effort") {
                if !flag(root_help, "features") {
                    return Err("Trae: cannot verify model_reasoning_effort support".into());
                }
                let (code, _, err) = probe(
                    bin,
                    &[config, "model_reasoning_effort=[1]", "features", "list"],
                )?;
                if code == 0
                    || !err.contains("model_reasoning_effort")
                    || !err.contains("expected a string")
                {
                    return Err("Trae: cannot verify model_reasoning_effort support".into());
                }
            }
            args.extend([
                config.into(),
                format!("model_reasoning_effort=\"{effort}\""),
            ]);
        }
    }
    Ok(args)
}
