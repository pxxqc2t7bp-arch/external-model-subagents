#![cfg(unix)]

mod support;
use ext_models_mcp::{
    stream::next_call_id,
    usage::{record_call, CallMetrics},
};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("usage-{}", next_call_id()));
        fs::create_dir(&dir).unwrap();
        let f = Self(dir);
        f.script(
            "mock",
            r#"case "${1:-}" in app-server) exit 1;; esac
case " $* " in
  *' --input-format stream-json '*) IFS= read -r frame; printf '%s\n' "$frame" > stdin;;
  *) cat > stdin;;
esac
cat response"#,
        );
        let http = ["openai", "anthropic"].map(|id| json!({
            "id": format!("mock-{id}"), "response_format": format!("{id}_sse"), "default_model": "configured",
            "endpoint": "https://example.invalid/", "api_key_env": "MOCK_KEY", "include_usage": true
        }));
        f.write("http.json", &json!({"harnesses": http}).to_string());
        f.write(
            "cli.json",
            &json!({"harnesses": [{
                "id":"plain", "binary":f.0.join("mock"), "args":[], "prompt_via_stdin":true
            }]})
            .to_string(),
        );
        f
    }
    fn write(&self, name: &str, data: &str) {
        fs::write(self.0.join(name), data).unwrap();
    }

    fn script(&self, name: &str, body: &str) {
        self.write(name, &format!("#!/bin/sh\nset -eu\n{body}\n"));
        fs::set_permissions(self.0.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fn cli(&self, args: &[&str]) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
        cmd.env_clear()
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("MOCK_KEY", "test-only-key")
            .env("EXT_MODELS_USAGE_FILE", self.0.join("usage.jsonl"))
            .env("EXT_MODELS_MAX_HEAP_MB", "4")
            .env("EXT_MODELS_HARNESSES_FILE", self.0.join("cli.json"))
            .env("EXT_MODELS_HTTP_HARNESSES_FILE", self.0.join("http.json"));
        for binary in ["CODEX_BIN", "CLAUDE_BIN", "ZCODE_BIN", "CURL_BIN"] {
            cmd.env(binary, self.0.join("mock"));
        }
        let out = cmd.args(args).output().unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    }
    fn dispatch(&self, harness: &str, response: &str) -> (String, Value) {
        self.write("response", response);
        let out = self.cli(&["run", "-H", harness, "--rules", "off", "hi"]);
        let row = BufReader::new(File::open(self.0.join("usage.jsonl")).unwrap())
            .lines()
            .last()
            .unwrap()
            .unwrap();
        let row: Value = serde_json::from_str(&row).unwrap();
        assert_eq!(row["harness"], harness);
        assert_eq!(row["status"], "success");
        assert!(
            out.starts_with(&format!("[id={} |", row["call_id"].as_str().unwrap())),
            "{out}"
        );
        (out, row)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const CLAUDE: &str = r#"{"type":"result","result":"ok","usage":{"input_tokens":9,"cache_read_input_tokens":4,"cache_creation_input_tokens":3,"output_tokens":6},"total_cost_usd":0.0123,"duration_api_ms":20}"#;

fn native(row: &Value, expected: [u64; 5]) {
    let usage = &row["usage"];
    assert_eq!(usage["estimated"], false);
    for (key, n) in [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ]
    .into_iter()
    .zip(expected)
    {
        assert_eq!(usage[key], n, "{key} in {row}");
    }
}

#[test]
fn native_usage_extraction_across_adapters() {
    let f = Fixture::new();
    let (_, row) = f.dispatch("codex", r#"{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}
{"type":"turn.completed","usage":{"input_tokens":13,"cached_input_tokens":4,"output_tokens":7,"reasoning_output_tokens":2}}"#);
    native(&row, [13, 7, 20, 4, 2]);
    let (_, row) = f.dispatch("claude", CLAUDE);
    native(&row, [16, 6, 22, 4, 0]);
    assert_eq!(row["usage"]["cost_usd"], 0.0123);
    assert_eq!(row["timing"]["api_duration_ms"], 20);
    let debug = f.cli(&["debug", row["call_id"].as_str().unwrap()]);
    assert!(
        debug.contains("tps=300.0 tok/s | api=20ms") && debug.contains("(native) | cost=$0.012300"),
        "{debug}"
    );
    let (_, row) = f.dispatch("mock-openai", r#"data: {"model":"served","choices":[{"delta":{"content":"ok"}}]}
data: {"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":8,"total_tokens":19,"completion_tokens_details":{"reasoning_tokens":3}}}

__HTTP_STATUS__:200"#);
    let stdin = fs::read_to_string(f.0.join("stdin")).unwrap();
    let data = stdin
        .lines()
        .find_map(|line| line.strip_prefix("data = "))
        .unwrap();
    let body: String = serde_json::from_str(data).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["stream_options"]["include_usage"],
        true
    );
    assert_eq!(row["model"], "served");
    native(&row, [11, 8, 19, 0, 3]);
    let (out, row) = f.dispatch("mock-anthropic", r#"data: {"type":"message_start","message":{"model":"actual","usage":{"input_tokens":12,"cache_read_input_tokens":2,"output_tokens":1}}}
data: {"type":"content_block_delta","delta":{"text":"reply"}}
data: {"type":"message_delta","usage":{"output_tokens":7}}

__HTTP_STATUS__:200"#);
    assert!(out.ends_with("reply\n"), "{out}");
    assert_eq!(row["model"], "actual");
    native(&row, [14, 7, 21, 2, 0]);
    let (_, row) = f.dispatch("zcode", r#"{"response":"ok","stats":{"tokens":49}}"#);
    native(&row, [0, 0, 49, 0, 0]);
}

#[test]
fn streaming_ttft_tpot_tps_and_estimated_fallback() {
    let f = Fixture::new();
    f.script(
        "mock",
        r#"cat >/dev/null
sleep 0.06
for delay in 0.025 0.025 0; do
    echo 'data: {"choices":[{"delta":{"content":"abc"}}]}'
    sleep "$delay"
done
echo 'data: {"usage":{"completion_tokens":21}}'
echo '__HTTP_STATUS__:200'"#,
    );
    let (out, row) = f.dispatch("mock-openai", "");
    let timing = &row["timing"];
    native(&row, [0, 21, 21, 0, 0]);
    assert!(timing["ttft_ms"].as_u64().unwrap() >= 40, "{timing}");
    assert!(timing["tpot_ms"].as_f64().unwrap() > 0.0 && timing["tps"].as_f64().unwrap() > 0.0);
    let header = out.lines().next().unwrap();
    for field in ["ttft=", "tpot=", "tok/s", "tok="] {
        assert!(header.contains(field), "{header}");
    }
    let artifact = header
        .strip_suffix(']')
        .unwrap()
        .rsplit(" | ")
        .next()
        .unwrap();
    assert!(std::path::Path::new(artifact.strip_prefix("artifact=").unwrap()).is_file());

    let debug = f.cli(&["debug", row["call_id"].as_str().unwrap()]);
    assert!(debug.lines().any(|l| l.starts_with("Timing: ")), "{debug}");
    assert!(
        debug
            .lines()
            .any(|l| l.starts_with("Tokens: ") && l.contains("(native)")),
        "{debug}"
    );
    f.script("mock", "cat > /dev/null\necho 'one frame'");
    let (out, row) = f.dispatch("plain", "");
    let header = out.lines().next().unwrap();
    assert!(
        header.contains("tok=~") && header.contains("(est)"),
        "{header}"
    );
    assert_eq!(row["usage"]["estimated"], true);
    let debug = f.cli(&["debug", row["call_id"].as_str().unwrap()]);
    let (_, metadata) = debug.split_once("Metadata:\n").unwrap();
    let meta = serde_json::Deserializer::from_str(metadata)
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(meta["timing"].get("tpot_ms"), Some(&Value::Null));
}

#[test]
fn ledger_rotation_stats_and_status_under_4mb_heap() {
    let f = Fixture::new();
    let path = f.0.join("usage.jsonl");
    let mut writer = BufWriter::new(File::create(&path).unwrap());
    let mut seed = json!({"harness":"plain","model":"","status":"success","ts_ms":0,
        "call_id":"seed","usage":{"estimated":true,"total_tokens":3,"input_tokens":1,"output_tokens":2},
        "timing":{"duration_ms":7},"padding":"x".repeat(3000)});
    let line = format!("{seed}\n");
    for _ in 0..=(1024 * 1024 / line.len()) {
        writer.write_all(line.as_bytes()).unwrap();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for (id, harness, model, ts) in [
        ("old", "other", "match", 0),
        ("wrong", "other", "else", now),
        ("excluded", "plain", "match", now),
        ("first", "other", "match", now),
        ("second", "other", "match", now),
        ("third", "other", "match", now),
        ("fourth", "other", "match", now),
    ] {
        seed["call_id"] = json!(id);
        seed["harness"] = json!(harness);
        seed["model"] = json!(model);
        seed["ts_ms"] = json!(ts);
        writeln!(writer, "{seed}").unwrap();
    }
    writer.into_inner().unwrap();
    assert!(path.metadata().unwrap().len() > 1024 * 1024);
    let _env = support::EnvVar::set("EXT_MODELS_USAGE_FILE", &path);
    let mut metrics = CallMetrics {
        duration_ms: 20,
        ttft_ms: Some(7),
        ..Default::default()
    };
    metrics.usage.cached_tokens = 4;
    record_call("appended", "claude", None, None, "success", &metrics).unwrap();
    let size = path.metadata().unwrap().len();
    assert!(size > 200 * 1024 && size < 700 * 1024, "{size}");
    let count = BufReader::new(File::open(path).unwrap())
        .lines()
        .inspect(|line| {
            serde_json::from_str::<Value>(line.as_ref().unwrap()).unwrap();
        })
        .count();
    let table = f.cli(&["stats"]);
    let tokens = table.lines().find(|l| l.starts_with("Tokens:")).unwrap();
    assert_eq!(tokens.matches('~').count(), 3);
    assert!(tokens.contains("4 cached / 0 reasoning"), "{tokens}");
    let group = table
        .lines()
        .map(str::split_whitespace)
        .find(|r| r.clone().next() == Some("plain"))
        .unwrap()
        .collect::<Vec<_>>();
    assert_eq!((group[1], group[6]), ("-", "0"));
    let recent_cols = |id: &str| {
        table
            .lines()
            .map(str::split_whitespace)
            .find(|r| r.clone().next() == Some(id))
            .unwrap()
            .collect::<Vec<_>>()
    };
    assert_eq!(&recent_cols("fourth")[4..6], ["7ms", "-"]);
    assert_eq!(&recent_cols("appended")[4..6], ["20ms", "7ms"]);
    let stats: Value = serde_json::from_str(&f.cli(&[
        "stats",
        "--harness",
        "other",
        "--model",
        "MATCH",
        "--since",
        "24h",
        "--last",
        "3",
        "--json",
    ]))
    .unwrap();
    assert_eq!(stats["calls"], 4);
    assert_eq!(stats["tokens"]["total"], 12);
    let ids: Vec<_> = stats["recent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["call_id"])
        .collect();
    assert_eq!(ids, ["second", "third", "fourth"]);
    let status: Value = serde_json::from_str(&f.cli(&["status", "--metrics"])).unwrap();
    assert_eq!(status["metrics"]["usage_history"]["calls"], count);
}
