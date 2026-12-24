//! Zero-recompile declarative CLI adapter loaded from `harnesses.json`
//! (supports plugging in tools like `opencode`, `aider`, `qwen-code`, etc.).

use crate::error::{ErrorKind, RichError};
use crate::harness::discovery::{find_binary, home_dir};
use crate::harness::{HarnessAdapter, ParseState, RunRequest, WorkMode};
use crate::sandbox::CommandSpec;
use crate::stream::read_config;
use serde_json::Value;
use std::env;
use std::path::{Path, PathBuf};

pub struct CustomCliAdapter {
    id: String,
    binary_name: String,
    strengths: String,
    args_template: Vec<String>,
    resume_args: Option<Vec<String>>,
    plan_flags: Vec<String>,
    write_flags: Vec<String>,
    full_flags: Vec<String>,
    prompt_via_stdin: bool,
    json_result_field: Option<String>,
}

pub fn load_custom_adapters() -> Vec<CustomCliAdapter> {
    let path = env::var_os("EXT_MODELS_HARNESSES_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            home_dir().join(".gemini/config/plugins/external-model-subagents/harnesses.json")
        });
    load_from_path(&path)
}

pub fn load_from_path(path: &Path) -> Vec<CustomCliAdapter> {
    let warn = |reason: &str| {
        eprintln!(
            "{}",
            RichError::new(
                ErrorKind::InvalidInput,
                format!("{}: {reason}", path.display())
            )
        )
    };
    let raw = match read_config(path) {
        Ok(raw) => raw,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && env::var_os("EXT_MODELS_HARNESSES_FILE").is_none() =>
        {
            return Vec::new()
        }
        Err(e) => {
            warn(&e.to_string());
            return Vec::new();
        }
    };
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            warn(&e.to_string());
            return Vec::new();
        }
    };
    let Some(arr) = val.as_array().or_else(|| {
        let obj = val.as_object()?;
        obj.keys()
            .all(|k| matches!(k.as_str(), "harnesses" | "$schema"))
            .then(|| val["harnesses"].as_array())
            .flatten()
    }) else {
        warn("expected a harnesses array");
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let adapter = parse_adapter(item);
            if adapter.is_none() {
                warn(&format!("invalid harnesses[{i}] fields or id"));
            }
            adapter
        })
        .collect()
}

fn parse_adapter(item: &Value) -> Option<CustomCliAdapter> {
    if !item.as_object()?.keys().all(|k| {
        matches!(
            k.as_str(),
            "$schema"
                | "id"
                | "binary"
                | "strengths"
                | "args"
                | "resume_args"
                | "plan_flags"
                | "write_flags"
                | "full_flags"
                | "prompt_via_stdin"
                | "json_result_field"
        )
    }) {
        return None;
    }
    let id = item["id"].as_str()?;
    let binary = item["binary"].as_str()?.trim();
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        || binary.is_empty()
    {
        return None;
    }
    let strings = |key: &str| match item.get(key) {
        None => Some(Vec::new()),
        Some(value) => value
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect(),
    };
    let args_template = strings("args")?;
    let resume_args = match item.get("resume_args") {
        Some(_) => Some(strings("resume_args")?),
        None => None,
    };
    for template in args_template.iter().chain(resume_args.iter().flatten()) {
        if template.starts_with("{?") {
            let (key, flag) = condition(template)?;
            if !matches!(key, "model" | "effort" | "session_id") || flag.is_empty() {
                return None;
            }
        }
    }
    Some(CustomCliAdapter {
        id: super::catalog::canonical_harness_id(id),
        binary_name: binary.into(),
        strengths: item
            .get("strengths")
            .map_or(Some("Custom external CLI harness"), Value::as_str)?
            .into(),
        args_template,
        resume_args,
        plan_flags: strings("plan_flags")?,
        write_flags: strings("write_flags")?,
        full_flags: strings("full_flags")?,
        prompt_via_stdin: item
            .get("prompt_via_stdin")
            .map_or(Some(true), Value::as_bool)?,
        json_result_field: match item.get("json_result_field") {
            Some(v) => Some(v.as_str()?.into()),
            None => None,
        },
    })
}

fn condition(template: &str) -> Option<(&str, &str)> {
    template
        .strip_prefix("{?")?
        .strip_suffix('}')?
        .split_once(':')
}

impl HarnessAdapter for CustomCliAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn strengths(&self) -> &str {
        &self.strengths
    }

    fn is_available(&self) -> bool {
        find_binary(&self.binary_name, None).is_some()
    }

    fn binary_display(&self) -> String {
        find_binary(&self.binary_name, None)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("{} (not found)", self.binary_name))
    }

    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let mode_flags = match req.mode {
            WorkMode::Plan => &self.plan_flags,
            WorkMode::Write => &self.write_flags,
            WorkMode::Full => &self.full_flags,
        };

        let mut prompt = String::new();
        if let Some(ref patch) = req.worker_system_patch {
            prompt.push_str(patch);
            prompt.push_str("\n\n");
        }
        prompt.push_str(&req.effective_prompt);

        let mut args = Vec::new();
        args.extend(mode_flags.iter().cloned());

        let mut used_prompt_placeholder = false;
        let cwd = req.cwd.to_string_lossy();
        let model = req.model.as_deref().map(str::trim);
        let effort = req.effort.as_deref().map(str::trim);
        let optional = |key: &str| match key {
            "model" => model,
            "effort" => effort,
            "session_id" => req.session_id.as_deref().filter(|s| !s.is_empty()),
            _ => None,
        };
        let active = optional("session_id")
            .and(self.resume_args.as_ref())
            .unwrap_or(&self.args_template);
        let mut used_model = false;
        let mut used_effort = false;
        let mut templates = active.iter().peekable();
        while let Some(tpl) = templates.next() {
            let absent = |value: &str| match value {
                "{model}" => model.is_none(),
                "{effort}" => effort.is_none(),
                _ => false,
            };
            if tpl.starts_with('-')
                && !tpl.contains(['=', '{'])
                && templates.next_if(|next| absent(next)).is_some()
            {
                continue;
            }
            if tpl.starts_with('-') && tpl.split_once('=').is_some_and(|(_, value)| absent(value)) {
                continue;
            }
            let tpl = if let Some((key, flag)) = condition(tpl) {
                let Some(value) = optional(key) else { continue };
                if !flag.contains('{') {
                    used_model |= key == "model";
                    used_effort |= key == "effort";
                    args.push(flag.into());
                    args.push(value.into());
                    continue;
                }
                flag
            } else {
                tpl
            };
            let mut expanded = String::new();
            for chunk in tpl.split_inclusive('}') {
                let Some((prefix, key)) = chunk.strip_suffix('}').and_then(|s| s.rsplit_once('{'))
                else {
                    expanded.push_str(chunk);
                    continue;
                };
                let value = match key {
                    "cwd" => cwd.as_ref(),
                    "model" | "effort" | "session_id" => {
                        used_model |= key == "model";
                        used_effort |= key == "effort";
                        optional(key).unwrap_or("")
                    }
                    "prompt" => {
                        used_prompt_placeholder = true;
                        &prompt
                    }
                    _ => {
                        expanded.push_str(chunk);
                        continue;
                    }
                };
                expanded.push_str(prefix);
                expanded.push_str(value);
            }
            if !expanded.is_empty() {
                args.push(expanded);
            }
        }

        for (key, value, used) in [
            ("model", model, used_model),
            ("effort", effort, used_effort),
        ] {
            if value.is_some_and(|s| s.is_empty() || !used) {
                return Err(format!(
                    "custom harness '{}': unsupported {key} in active template or empty value",
                    self.id
                ));
            }
        }
        if self.id == "doubao" {
            if !matches!(
                effort,
                None | Some("none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
            ) {
                return Err("doubao: unsupported effort".into());
            }
            // Inspect templates, never the expanded user prompt.
            if active.iter().any(|s| s == "-p")
                && !mode_flags.iter().chain(active).any(|s| {
                    matches!(s.as_str(), "--json" | "--output-format")
                        || s.starts_with("--output-format=")
                })
            {
                args.splice(0..0, ["--output-format".into(), "stream-json".into()]);
            }
        }
        let bin = find_binary(&self.binary_name, None)
            .ok_or_else(|| format!("custom harness binary '{}' not found", self.binary_name))?;
        let stdin_data = if self.prompt_via_stdin && !used_prompt_placeholder {
            Some(prompt)
        } else {
            if !used_prompt_placeholder {
                args.push(prompt);
            }
            None
        };

        Ok(CommandSpec {
            program: bin,
            args,
            envs: Vec::new(),
            env_remove: Vec::new(),
            stdin_data,
            cwd: req.cwd.clone(),
            output_file: None,
            temp_files: Vec::new(),
        })
    }

    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        {
            let trimmed = line.trim();
            if self.id == "doubao" && trimmed.starts_with("[cli-chat]") {
                return;
            }
            if trimmed.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    crate::usage::set_openai_or_generic_usage(&mut state.usage, &v);
                    if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                        state.session_id = Some(sid.to_string());
                    }
                    let result = self
                        .json_result_field
                        .as_ref()
                        .and_then(|f| v.get(f))
                        .and_then(Value::as_str);
                    let failed =
                        v["is_error"] == true || v["subtype"] == "error" || !v["error"].is_null();
                    if !failed {
                        report_frame(&v, result.is_some(), state);
                    }
                    if self.id == "doubao" {
                        if failed {
                            state.adapter_error(&v["error"]);
                            return;
                        }
                        let text = match v["type"].as_str() {
                            Some("assistant") => super::message_content(&v),
                            Some("result") => v["result"]["content"]
                                .as_str()
                                .or(v["result"].as_str())
                                .map(String::from),
                            _ => None,
                        };
                        if let Some(txt) = text.filter(|s| !s.is_empty()) {
                            state.note_output();
                            state.observe(crate::turn::UiEvent::ReplyReplace(&txt));
                            state.record_result(&txt);
                        }
                        return;
                    }
                    if let Some(txt) = result {
                        if !txt.is_empty() {
                            state.note_output();
                        }
                        state.observe(crate::turn::UiEvent::ReplyReplace(txt));
                        state.record_result(txt);
                        return;
                    }
                    if self.json_result_field.is_some() && v["error"].is_object() {
                        state.adapter_error(&v["error"]);
                        return;
                    }
                    if self.json_result_field.is_some()
                        && (v.get("usage").is_some() || v.get("stats").is_some())
                    {
                        return;
                    }
                }
            }
        }
        if !line.trim().is_empty() {
            state.note_output();
        }
        state.emit(crate::events::AgentEvent::Log { text: line.into() });
        state.raw_tail.push_line(line);
    }
}

/// Only output envelopes carry runtime settings. Ignore echoed requests and tool inputs.
pub(super) fn report_frame(v: &Value, result: bool, state: &mut ParseState) {
    let nested = match v["type"].as_str() {
        Some("assistant") => &v["message"],
        Some("result") => &v["result"],
        Some("system") => &Value::Null,
        Some("stream_event") if v["event"]["type"] == "message_start" => &v["event"]["message"],
        None if result || v["role"] == "assistant" || v["message"]["role"] == "assistant" => {
            &v["message"]
        }
        _ => return,
    };
    for item in [v, nested] {
        let model = item["model"].as_str().or(item["model_id"].as_str());
        let effort = super::cli_config::reported_effort(item);
        if model.is_some() || effort.is_some() {
            state.report_config(model, effort);
        }
    }
}
