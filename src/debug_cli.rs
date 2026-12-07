//! Bounded call diagnostics (`debug` / `trace`) and safe call `replay`.

use crate::error::{ErrorKind, RichError};
use crate::harness::execute_dispatch;
use crate::stream::{artifact_dir, read_file_capped, write_artifact_bytes};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io::{ErrorKind as IoErrorKind, Read};
use std::path::Path;
use std::sync::{atomic::AtomicBool, Arc};

fn failure(message: impl Into<String>) -> RichError {
    RichError::new(ErrorKind::ExecutionFailed, message).with_suggestion(
        "Check artifact retention/permissions and harness configuration; rerun to regenerate missing artifacts.",
    )
}

pub fn redact_str<'a>(text: &'a str, secrets: &[String]) -> Cow<'a, str> {
    let mut output = Cow::Borrowed(text);
    for secret in secrets {
        if output.contains(secret) {
            output = Cow::Owned(output.replace(secret, "[redacted]"));
        }
    }
    output
}

pub(crate) fn redact_secret(value: &mut Value, secrets: &[String]) -> bool {
    match value {
        Value::String(text) => {
            if let Cow::Owned(cleaned) = redact_str(text, secrets) {
                *text = cleaned;
                true
            } else {
                false
            }
        }
        Value::Array(items) => {
            let mut hit = false;
            for v in items {
                hit |= redact_secret(v, secrets);
            }
            hit
        }
        Value::Object(fields) => {
            let mut hit = false;
            for v in fields.values_mut() {
                hit |= redact_secret(v, secrets);
            }
            hit
        }
        _ => false,
    }
}

pub(crate) fn secret_key(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["API_KEY", "_TOKEN", "_SECRET", "PASSWORD"]
        .iter()
        .any(|&tag| upper.contains(tag))
}
pub fn collect_secret_values<'a>(extra_env: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut secrets: Vec<_> = extra_env
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .filter(|key| !key.is_empty())
        .collect();
    for (name, value) in std::env::vars_os() {
        let name_str = name.to_string_lossy();
        if secret_key(&name_str) {
            if let Some(secret) = value.to_str().filter(|s| s.len() >= 8) {
                secrets.push(secret.to_owned());
            }
        }
    }
    secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    secrets
}

pub fn save_meta(call_id: &str, mut meta: Value, key_env: Option<&str>) {
    let redacted = redact_secret(&mut meta, &collect_secret_values(key_env));
    meta["redacted"] = Value::Bool(redacted);
    match serde_json::to_vec(&meta)
        .map_err(|e| e.to_string())
        .and_then(|bytes| write_artifact_bytes(&format!("{call_id}-meta.json"), &bytes).map(|_| ()))
    {
        Ok(()) => {}
        Err(err) => eprintln!("debug_cli: failed to persist metadata for {call_id}: {err}"),
    }
}

/// Execute `debug`, `trace`, or `replay` for `call_id`.
pub fn run(command: &str, call_id: &str) -> (bool, String) {
    let result = (|| -> Result<(bool, String), RichError> {
        if call_id.is_empty()
            || call_id.len() > 128
            || !call_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(RichError::new(
                ErrorKind::InvalidInput,
                "call_id must be 1..128 ASCII letters, digits, underscores, or hyphens",
            ));
        }
        let dir = artifact_dir().map_err(|e| failure(e.to_string()))?;
        let raw = read_file_capped(&dir.join(format!("{call_id}-meta.json")), 768 * 1024)
            .map_err(failure)?;
        let mut meta: Map<String, Value> = serde_json::from_str(&raw)
            .map_err(|e| failure(format!("Invalid metadata for '{call_id}': {e}")))?;

        if command == "replay" {
            if meta.get("redacted").and_then(Value::as_bool) == Some(true) {
                return Err(RichError::new(
                    ErrorKind::InvalidInput,
                    "Replay refused because prompt/arguments contained a live secret that was redacted.",
                )
                .with_suggestion("Re-run with credentials passed via environment variables instead of inline text."));
            }
            let mut args = Map::new();
            for key in [
                "prompt",
                "harness",
                "provider",
                "model",
                "effort",
                "cwd",
                "mode",
                "project_rules",
                "capabilities",
                "mcps",
                "context_files",
                "handoff_from",
                "handoff_include_patch",
                "verify_profile",
                "scope_mode",
                "allowed_paths",
                "review_base",
                "session_id",
                "keep_session",
                "worktree",
                "timeout_ms",
                "idle_timeout_ms",
                "max_chars",
            ] {
                if let Some(v) = meta.remove(key) {
                    if !v.is_null() {
                        args.insert(key.into(), v);
                    }
                }
            }
            return Ok(execute_dispatch(
                &Value::Object(args),
                Arc::new(AtomicBool::new(false)),
            ));
        }

        let status = meta
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let dur = meta.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
        let mut report = format!("Call ID: {call_id}\nStatus: {status}\nDuration: {dur}ms\n");
        let timing = meta.get("timing").unwrap_or(&Value::Null);
        let usage = meta.get("usage").unwrap_or(&Value::Null);
        if timing.is_object() || usage.is_object() {
            let metric = |v: &Value, unit: &str| match v {
                Value::Number(n) if n.is_f64() => format!("{:.1}{unit}", n.as_f64().unwrap()),
                Value::Number(n) => format!("{n}{unit}"),
                _ => "-".into(),
            };
            report.push_str(&format!(
                "Timing: total={} | queue={} | ttft={} | tpot={} | tps={}",
                metric(&timing["duration_ms"], "ms"),
                metric(&timing["queue_ms"], "ms"),
                metric(&timing["ttft_ms"], "ms"),
                metric(&timing["tpot_ms"], "ms"),
                metric(&timing["tps"], " tok/s")
            ));
            if let Some(api) = timing["api_duration_ms"].as_u64() {
                report.push_str(&format!(" | api={api}ms"));
            }
            let source = match usage["estimated"].as_bool() {
                Some(true) => "estimated",
                Some(false) => "native",
                None => "-",
            };
            report.push_str(&format!(
                "\nTokens: in={} | out={} | total={} | cached={} | reasoning={} ({source})",
                metric(&usage["input_tokens"], ""),
                metric(&usage["output_tokens"], ""),
                metric(&usage["total_tokens"], ""),
                metric(&usage["cached_tokens"], ""),
                metric(&usage["reasoning_tokens"], "")
            ));
            if let Some(cost) = usage["cost_usd"].as_f64() {
                report.push_str(&format!(" | cost=${cost:.6}"));
            }
            report.push('\n');
        }
        report.push_str(&format!(
            "Metadata:\n{}\n",
            serde_json::to_string_pretty(&meta).map_err(|e| failure(e.to_string()))?
        ));

        if let Some(path) = meta.get("artifact").and_then(Value::as_str) {
            report.push_str("\nOutput artifact (up to 32 KiB):\n");
            match read_file_capped(Path::new(path), 32 * 1024) {
                Ok(text) => report.push_str(&text),
                Err(e) => report.push_str(&format!("(unavailable: {e})")),
            }
        }

        match std::fs::File::open(dir.join(format!("{call_id}-panic.log"))) {
            Ok(file) => {
                let mut panic_buf = Vec::with_capacity(4096);
                let _ = file.take(32 * 1024).read_to_end(&mut panic_buf);
                report.push_str("\n\nPanic log:\n");
                report.push_str(&String::from_utf8_lossy(&panic_buf));
            }
            Err(e) if e.kind() == IoErrorKind::NotFound => {}
            Err(e) => report.push_str(&format!("\n\nPanic log error: {e}")),
        }
        Ok((false, report))
    })();
    result.unwrap_or_else(|e| (true, e.to_string()))
}
