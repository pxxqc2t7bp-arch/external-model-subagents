use super::catalog::HarnessInventory;
use super::discovery::find_binary;
use super::http_client::{HttpFormat, HttpHarnessAdapter};
use super::{local_cli_command, HarnessAdapter, ParseState, RunRequest};
use crate::sandbox::CommandSpec;
use std::{env, path::PathBuf};

pub struct DeepSeekAdapter {
    bin: Option<PathBuf>,
    http: HttpHarnessAdapter,
}

impl Default for DeepSeekAdapter {
    fn default() -> Self {
        Self::new(
            find_binary("deepseek", Some("DEEPSEEK_BIN"))
                .or_else(|| find_binary("deepseek-cli", None)),
        )
    }
}

impl DeepSeekAdapter {
    pub fn new(bin: Option<PathBuf>) -> Self {
        Self {
            bin,
            http: HttpHarnessAdapter {
                id: "deepseek".into(),
                strengths: "DeepSeek reasoning, math, and algorithm synthesis".into(),
                endpoint: env::var("DEEPSEEK_BASE_URL")
                    .unwrap_or_else(|_| "https://api.deepseek.com/chat/completions".into()),
                api_key_env: "DEEPSEEK_API_KEY".into(),
                default_model: "deepseek-flash".into(),
                models: vec![
                    "deepseek-v4-flash".into(),
                    "deepseek-v4-flash-vision-exp".into(),
                    "deepseek-v4-pro".into(),
                ],
                format: HttpFormat::OpenAiSse,
                include_usage: false,
                extra_headers: Vec::new(),
            },
        }
    }
}

impl HarnessAdapter for DeepSeekAdapter {
    fn id(&self) -> &str {
        &self.http.id
    }
    fn strengths(&self) -> &str {
        &self.http.strengths
    }
    fn is_available(&self) -> bool {
        self.bin.is_some() || self.http.is_available()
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
        self.http.response_key_env()
    }
    fn build_base(&self, req: &RunRequest) -> Result<CommandSpec, String> {
        match &self.bin {
            Some(_) if req.effort.is_some() => Err("deepseek chat CLI: unsupported effort".into()),
            Some(bin) => Ok(local_cli_command(bin, vec!["chat".into()], req)),
            None => self.http.build_base(req),
        }
    }
    fn on_stdout_line(&self, line: &str, state: &mut ParseState) {
        self.on_stdout_line_bounded(line, false, state);
    }
    fn on_stdout_line_bounded(&self, line: &str, truncated: bool, state: &mut ParseState) {
        if self.bin.is_some() {
            if let Ok(v) = serde_json::from_str(line) {
                let v: serde_json::Value = v;
                if !truncated
                    && v["error"].is_null()
                    && v["is_error"] != true
                    && v["subtype"] != "error"
                {
                    super::custom::report_frame(
                        &v,
                        v["choices"].is_array()
                            || v["result"].is_string()
                            || v["usage"].is_object(),
                        state,
                    );
                }
                crate::usage::set_openai_or_generic_usage(&mut state.usage, &v);
                if v.get("usage").is_none() && v.get("stats").is_none()
                    || v.get("choices").is_some()
                {
                    state.note_output();
                }
            } else if !line.trim().is_empty() {
                state.note_output();
            }
            state.emit(crate::events::AgentEvent::Log { text: line.into() });
            state.raw_tail.push_line(line);
        } else {
            self.http.on_stdout_line_bounded(line, truncated, state);
        }
    }
}
