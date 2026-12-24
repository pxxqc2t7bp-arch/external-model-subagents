use super::catalog::HarnessInventory;
use super::discovery::find_binary;
use super::http_client::{HttpFormat, HttpHarnessAdapter};
use super::{HarnessAdapter, ParseState, RunRequest, WorkMode};
use crate::sandbox::CommandSpec;
use serde_json::Value;
use std::{env, path::PathBuf};

pub struct KimiAdapter {
    bin: Option<PathBuf>,
    http: HttpHarnessAdapter,
}

impl Default for KimiAdapter {
    fn default() -> Self {
        Self::new(find_binary("kimi", Some("KIMI_BIN")).or_else(|| find_binary("kimi-cli", None)))
    }
}

impl KimiAdapter {
    pub fn new(bin: Option<PathBuf>) -> Self {
        Self {
            bin,
            http: HttpHarnessAdapter {
                id: "kimi".into(),
                strengths: "Long-context repository comprehension and multi-file analysis".into(),
                endpoint: env::var("KIMI_BASE_URL")
                    .unwrap_or_else(|_| "https://api.moonshot.cn/v1/chat/completions".into()),
                api_key_env: "KIMI_API_KEY".into(),
                default_model: "kimi-k2.5".into(),
                models: vec![
                    "kimi-k3".into(),
                    "kimi-k3.1-pro".into(),
                    "kimi-k3.2-flash".into(),
                ],
                format: HttpFormat::OpenAiSse,
                include_usage: false,
                extra_headers: Vec::new(),
            },
        }
    }
}

impl HarnessAdapter for KimiAdapter {
    fn id(&self) -> &str {
        &self.http.id
    }
    fn strengths(&self) -> &str {
        &self.http.strengths
    }
    fn is_available(&self) -> bool {
        self.bin.is_some()
            || (self.response_key_env().is_some()
                && find_binary("curl", Some("CURL_BIN")).is_some())
    }
    fn binary_display(&self) -> String {
        self.bin
            .as_ref()
            .map_or_else(|| self.http.binary_display(), |p| p.display().to_string())
    }
    fn model_inventory(&self) -> Option<HarnessInventory> {
        Some(
            self.http
                .inventory(if self.bin.is_some() { "cli" } else { "api_key" }),
        )
    }
    fn requested_default_model(&self) -> Option<&str> {
        self.bin
            .is_none()
            .then_some(self.http.default_model.as_str())
    }
    fn response_key_env(&self) -> Option<&str> {
        [self.http.api_key_env.as_str(), "MOONSHOT_API_KEY"]
            .into_iter()
            .find(|name| env::var_os(name).is_some_and(|v| !v.is_empty()))
    }
    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        let key_env = self.response_key_env();
        let plan_http = req.mode == WorkMode::Plan
            && key_env.is_some()
            && find_binary("curl", Some("CURL_BIN")).is_some();
        let Some(bin) = self.bin.as_ref().filter(|_| !plan_http) else {
            let mut spec = self
                .http
                .build_request(req, key_env.unwrap_or(&self.http.api_key_env))?;
            spec.env_remove = vec!["KIMI_API_KEY".into(), "MOONSHOT_API_KEY".into()];
            return Ok(spec);
        };
        if req.effort.is_some() {
            return Err("kimi CLI: unsupported effort".into());
        }
        if req.mode == WorkMode::Plan && !req.worktree {
            return Err("Kimi plan mode requires an API key and curl, or worktree=true because kimi -p forces auto-approval".into());
        }
        let mut args = vec![
            "-p".into(),
            req.cli_prompt(),
            "--output-format".into(),
            "stream-json".into(),
        ];
        if let Some(model) = &req.model {
            args.extend(["-m".into(), model.clone()]);
        }
        if let Some(sid) = &req.session_id {
            if sid.eq_ignore_ascii_case("last") {
                args.push("-c".into());
            } else {
                args.extend(["-S".into(), sid.clone()]);
            }
        }
        Ok(CommandSpec {
            program: bin.clone(),
            args,
            envs: Vec::new(),
            env_remove: Vec::new(),
            stdin_data: None,
            cwd: req.cwd.clone(),
            output_file: None,
            temp_files: Vec::new(),
        })
    }
    fn output_parser(&self, spec: &CommandSpec) -> Option<&dyn HarnessAdapter> {
        (spec.args.first().is_some_and(|arg| arg == "-q")).then_some(&self.http)
    }
    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        self.on_stdout_line_bounded(line, false, state);
    }

    fn on_stdout_line_bounded(&self, line: &str, truncated: bool, state: &mut ParseState) {
        if self.bin.is_none() {
            self.http.on_stdout_line_bounded(line, truncated, state);
            return;
        }
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            if !trimmed.is_empty() {
                state.note_output();
            }
            state.emit(crate::events::AgentEvent::Log { text: line.into() });
            state.raw_tail.push_line(line);
            return;
        }
        if truncated {
            state.is_error = true;
            state.last_message =
                Some("Kimi JSON output exceeded the line cap and was truncated".into());
            return;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            crate::usage::set_openai_or_generic_usage(&mut state.usage, &v);
            if let Some(id) = v["session_id"].as_str() {
                state.session_id = Some(id.into());
            }
            state.is_error |= v["is_error"] == true || !v["error"].is_null();
            if !state.is_error && v["subtype"] != "error" {
                super::custom::report_frame(
                    &v,
                    v["result"].is_string() || v["response"].is_string(),
                    state,
                );
            }
            let text = ["result", "response", "text"]
                .iter()
                .find_map(|key| v[key].as_str().filter(|s| !s.is_empty()))
                .or_else(|| {
                    v["content"]
                        .as_str()
                        .filter(|s| !s.is_empty() && v["role"].as_str() == Some("assistant"))
                })
                .map(String::from)
                .or_else(|| super::message_content(&v));
            if let Some(text) = text {
                if !state.is_error
                    && [v["role"].as_str(), v["message"]["role"].as_str()]
                        .into_iter()
                        .flatten()
                        .all(|role| role == "assistant")
                {
                    state.note_output();
                    state.observe(crate::turn::UiEvent::ReplyReplace(&text));
                }
                state.record_result(&text);
            } else if let Some(error) = super::error_text(&v) {
                state.last_message = Some(error.into());
            }
        }
    }
}
