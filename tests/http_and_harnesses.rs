#![cfg(unix)]

use ext_models_mcp::harness::HarnessAdapter;
use ext_models_mcp::stream::next_call_id;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

// Each hub process discovers only its fixture binaries for the requested harness.
// NUL separators preserve argument boundaries even for multi-line prompts.
struct Fixture {
    dir: PathBuf,
}

const RECORD: &str = r#"
printf '%s\0' "$@" > argv
cat > stdin
cat response
"#;

const TRAE: &str = r#"
case "$1" in
    --version) echo probe >> versions; cat version; exit ;;
    models) test "$2" = --json; echo probe >> probes; cat models; exit ;;
esac
printf '%s\0' "$@" > argv
cat > stdin
while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ] && [ -f last ]; then cat last > "$2"; fi
    shift
done
cat response
"#;

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ext-harness-{}", next_call_id()));
        fs::create_dir(&dir).unwrap();
        let f = Self { dir };
        f.script("TRAE_BIN", TRAE);
        f.write("version", "traecli 0.217.0");
        f
    }

    fn write(&self, name: &str, data: &str) {
        fs::write(self.dir.join(name), data).unwrap();
    }

    fn script(&self, name: &str, body: &str) {
        self.write(name, &format!("#!/bin/sh\nset -eu\n{body}\n"));
        fs::set_permissions(self.dir.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn command(&self, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env_clear()
            .current_dir(&self.dir)
            .env("HOME", &self.dir)
            .env("TMPDIR", &self.dir)
            .env("PATH", "/usr/bin:/bin");
        if let Some(cap) = std::env::var_os("EXT_MODELS_MAX_HEAP_MB") {
            cmd.env("EXT_MODELS_MAX_HEAP_MB", cap);
        }
        for key in [
            "TRAE_BIN",
            "ZCODE_BIN",
            "CLAUDE_BIN",
            "KIMI_BIN",
            "DEEPSEEK_BIN",
            "CURL_BIN",
        ] {
            let path = self.dir.join(key);
            if path.exists() {
                cmd.env(key, path);
            }
        }
        cmd
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = self.command(Path::new(env!("CARGO_BIN_EXE_ext-models-mcp")));
        cmd.args(args);
        cmd
    }

    fn run(&self, harness: &str, args: &[&str], success: bool) -> String {
        checked(self.cli(&["run", "-H", harness]).args(args), success)
    }

    fn argv(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("argv"))
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn checked(cmd: &mut Command, success: bool) -> String {
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.success(),
        success,
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

fn has_args(argv: &[String], expected: &[&str]) -> bool {
    argv.windows(expected.len()).any(|w| w == expected)
}

#[test]
fn custom_http_anthropic_sse_and_http_error_status_and_redaction() {
    let f = Fixture::new();
    f.script("CURL_BIN", RECORD);
    f.write(
        "http.json",
        &json!({"harnesses": [{
            "id": "anth_gw", "endpoint": "https://example.com/v1/messages",
            "api_key_env": "TEST_ANTH_KEY", "default_model": "claude-custom-1",
            "models": ["claude-custom-1"], "response_format": "anthropic_sse"
        }]})
        .to_string(),
    );
    let run = |args: &[&str], success| {
        checked(
            f.cli(&["run"])
                .args(args)
                .env("EXT_MODELS_HTTP_HARNESSES_FILE", f.dir.join("http.json"))
                .env("TEST_ANTH_KEY", "sk-anth-leak-123"),
            success,
        )
    };
    f.write(
        "response",
        r#"event: content_block_delta
data: {"type":"content_block_delta","delta":{"text":"Hello "}}

event: content_block_delta
data: {"type":"content_block_delta","delta":{"text":"Anthropic"}}

__HTTP_STATUS__:200"#,
    );
    assert!(run(&["-m", "claude-custom-1", "hi"], true).ends_with("Hello Anthropic\n"));
    f.write(
        "response",
        "data: {\"error\":{\"message\":\"bad key sk-anth-leak-123\"}}\n\n__HTTP_STATUS__:401",
    );
    let out = run(&["-H", "anth_gw", "hi"], false);
    assert!(
        out.contains("bad key [redacted]") && !out.contains("sk-anth-leak-123"),
        "{out}"
    );
}

#[test]
fn http_stream_reports_truncation_and_reserves_space_for_content() {
    use ext_models_mcp::harness::{pi::pi_adapter, HarnessAdapter, ParseState};
    let adapter = pi_adapter();
    let mut state = ParseState::new();
    adapter.on_stdout_line_bounded("data: {\"choices\":", true, &mut state);
    assert!(state.is_error && state.last_message.unwrap().contains("truncated"));

    let mut state = ParseState::new();
    let line = format!(
        "data: {}",
        json!({"choices": [{"delta": {"reasoning_content": "界".repeat(3000)}}]})
    );
    for _ in 0..40 {
        adapter.on_stdout_line(&line, &mut state);
    }
    adapter.on_stdout_line(
        r#"data: {"choices":[{"delta":{"content":"final answer"}}]}"#,
        &mut state,
    );
    let message = state.last_message.unwrap();
    assert!(message.ends_with("\n</reasoning>\n\nfinal answer"));
    assert!(message.len() <= 128 * 1024 + "final answer".len());
}

#[test]
fn trae_next_exec_flags_notices_output_file_and_fatal_errors() {
    let f = Fixture::new();
    f.write("response", r#"{"type":"thread.started","thread_id":"thread-next"}
{"type":"item.completed","item":{"type":"agent_message","text":"message reply"}}
{"type":"item.completed","item":{"type":"error","message":"App credential files are protected..."}}"#);
    let args = [
        "--rules", "off", "-m", "review", "-P", "my\"gw", "--effort", "high", "inspect",
    ];
    let out = f.run("trae", &args, true);
    assert!(
        out.contains("session_id=thread-next") && out.ends_with("message reply\n"),
        "{out}"
    );
    let argv = f.argv();
    assert_eq!(argv[0], "exec");
    assert_eq!(argv.last().unwrap(), "-");
    for flags in [
        &["-s", "read-only"][..],
        &["-m", "review"],
        &["-c", r#"model_provider="my\"gw""#],
        &["-c", r#"model_reasoning_effort="high""#],
        &["--skip-git-repo-check", "--ephemeral", "--json"],
        &[
            "--disable",
            "hooks",
            "--disable",
            "memories",
            "-c",
            "notify=[]",
        ],
        &["-c", "mcp_servers.computer-use.enabled=false"],
        &["-c", "mcp_servers.unified-computer-use.enabled=false"],
        &["-c", "mcp_servers.external-model-subagents.enabled=false"],
        &["-c", "mcp_servers.ext-models-mcp.enabled=false"],
        &["-c", "project_doc_max_bytes=0"],
        &["-c", "mcp_servers={}"],
        &["-c", "plugins={}"],
    ] {
        assert!(has_args(&argv, flags), "{flags:?} in {argv:?}");
    }
    assert!(f.read("stdin").starts_with("inspect"));
    assert_eq!(f.read("versions").lines().count(), 1);

    f.write("last", "file reply");
    let out = f.run("trae", &args, true);
    assert!(out.ends_with("file reply\n"), "{out}");
    let argv = f.argv();
    let path = Path::new(&argv[argv.iter().position(|a| a == "-o").unwrap() + 1]);
    assert!(path.ends_with(format!(
        "{}-trae-last.txt",
        out.split("id=").nth(1).unwrap().split(' ').next().unwrap()
    )));
    assert!(!path.exists());

    fs::remove_file(f.dir.join("last")).unwrap();
    for frame in [
        r#"{"type":"turn.failed","error":{"message":"turn rejected"}}"#,
        r#"{"type":"error","message":"turn rejected"}"#,
    ] {
        f.write("response", frame);
        assert!(f.run("trae", &args, false).ends_with("turn rejected\n"));
    }
}

#[test]
fn trae_next_review_resume_and_capability_filters() {
    let f = Fixture::new();
    f.write(
        "response",
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}"#,
    );
    fs::create_dir(f.dir.join(".trae")).unwrap();
    f.write(".trae/traecli.toml", "[mcp_servers.keep]\n[mcp_servers.drop]\n[mcp_servers.external-model-subagents-local]\n[plugins.keep]\n[plugins.\"drop.plugin\"]\n");
    f.run(
        "trae",
        &["--review", "main", "--mcp", "keep", "inspect"],
        true,
    );
    let argv = f.argv();
    assert!(argv.ends_with(&["review".into(), "-".into()]));
    assert!(!argv
        .iter()
        .any(|a| a == "-s" || a == "--base" || a.contains(".keep.")));
    for flag in [
        r#"mcp_servers."external-model-subagents-local".enabled=false"#,
        "mcp_servers.drop.enabled=false",
        r#"plugins."drop.plugin".enabled=false"#,
    ] {
        assert!(has_args(&argv, &["-c", flag]), "{argv:?}");
    }
    let stdin = f.read("stdin");
    assert!(
        stdin.starts_with("Review Scope:")
            && stdin.contains("base 'main'")
            && stdin.contains("inspect")
    );
    for (base, tail) in [
        ("uncommitted", vec!["review", "--uncommitted"]),
        ("main", vec!["review", "--base", "main"]),
    ] {
        f.run("trae", &["--review", base], true);
        assert_eq!(
            f.argv()
                .iter()
                .rev()
                .take(tail.len())
                .rev()
                .collect::<Vec<_>>(),
            tail
        );
        assert!(f.read("stdin").is_empty());
    }
    assert!(f
        .run("trae", &["-w", "--review", "uncommitted"], false)
        .contains("cannot be combined"));
    for (sid, arg, mode, sandbox) in [
        ("last", "--last", "write", "workspace-write"),
        ("explicit", "explicit", "full", "danger-full-access"),
    ] {
        f.run(
            "trae",
            &[
                "--session",
                sid,
                "--mode",
                mode,
                "--caps",
                "full",
                "continue",
            ],
            true,
        );
        let argv = f.argv();
        assert!(has_args(&argv, &["-s", sandbox]) && has_args(&argv, &["resume", arg, "-"]));
        assert!(!argv
            .iter()
            .any(|a| a == "--ephemeral" || a.contains("drop") || a == "plugins={}"));
        assert!(f.read("stdin").starts_with("Headless Specialist Mode"));
    }
    assert!(f
        .run("trae", &["--session", "-bad", "continue"], false)
        .contains("invalid session_id"));
    f.run("trae", &["--keep-session", "new"], true);
    let argv = f.argv();
    assert!(!has_args(&argv, &["--ephemeral"]));
    assert!(has_args(
        &argv,
        &["-c", r#"plugins."drop.plugin".enabled=false"#]
    ));
    assert!(has_args(&argv, &["-c", "plugins={}"]));
}

#[test]
fn trae_legacy_uses_coco_flags_and_preserves_result_errors() {
    let f = Fixture::new();
    f.write("version", "CoCo version 0.121.1");
    f.write(
        "response",
        r#"{"type":"system","session_id":"legacy-sid","model":"actual"}
{"type":"assistant","message":{"content":"interim"}}
{"type":"result","result":"legacy reply"}"#,
    );
    for (mode, perm, caps, wait, session) in [
        ("plan", "plan", "code", "0", "last"),
        ("write", "default", "full", "8", "specific"),
        ("full", "bypass_permissions", "full", "8", "specific"),
    ] {
        let out = f.run(
            "trae",
            &[
                "--mode",
                mode,
                "--caps",
                caps,
                "--session",
                session,
                "--timeout-ms",
                "42000",
                "-m",
                "my-model",
                "inspect",
            ],
            true,
        );
        assert!(
            out.contains("session_id=legacy-sid")
                && out.contains("model=actual")
                && out.ends_with("legacy reply\n")
        );
        let argv = f.argv();
        assert!(has_args(
            &argv,
            &[
                "-p",
                "--output-format",
                "stream-json",
                "--permission-mode",
                perm
            ]
        ));
        assert!(has_args(
            &argv,
            &["--query-timeout", "42s", "-c", "model.name=my-model"]
        ));
        assert!(has_args(&argv, &["--mcp-init-wait-seconds", wait, "--"]));
        if session == "last" {
            assert!(has_args(&argv, &["--resume=AUTO"]));
        } else {
            assert!(has_args(&argv, &["--resume", session]));
        }
        assert!(argv.last().unwrap().contains("inspect") && f.read("stdin").is_empty());
    }
    f.write("response", r#"{"type":"result","subtype":"error_during_execution","is_error":true,"error":{"message":"model old not found"}}"#);
    assert!(f
        .run("trae", &["inspect"], false)
        .ends_with("model old not found\n"));
}

#[test]
fn trae_catalog_reprobes_empty_cache_and_routes_using_config_names() {
    let f = Fixture::new();
    f.script("CLAUDE_BIN", RECORD);
    f.write(
        "response",
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}"#,
    );
    f.write("models", "[]");
    f.write("traecli.toml", "model = \"default\"\n[plugins.repo]\n");
    let status = || {
        let out = checked(f.cli(&["status", "--probe"]).env("TRAE_HOME", &f.dir), true);
        let report: Value = serde_json::from_str(&out).unwrap();
        report["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["harness"] == "trae")
            .unwrap()
            .clone()
    };
    assert!(status()["default_model"].is_null());
    let cache = f.dir.join("ext-models/trae-models-cache.json");
    assert!(!cache.exists());
    fs::write(&cache, "[]").unwrap();
    f.write("models", r#"[{"name":"GPT-6.2-Sol","config_name":"gpt-6.2-sol","provider":"trae"},{"name":"Seed-2.1-Pro-0915","config_name":"Doubao-Seed-2.1-Pro","provider":"trae"}]"#);
    let trae = status();
    assert_eq!(trae["plugins"], json!(["repo"]));
    assert!(trae["providers"]["trae"]
        .as_array()
        .unwrap()
        .contains(&json!("Doubao-Seed-2.1-Pro")));
    assert_eq!(trae, status());
    assert_eq!(f.read("probes").lines().count(), 2);
    f.run("trae", &["-m", "gpt-6-2-sol", "inspect"], true);
    let argv = f.argv();
    assert!(argv
        .windows(2)
        .any(|w| w[0] == "-m" && w[1] == "gpt-6.2-sol"));
    f.run("trae", &["-m", "Doubao-Seed-2.1-Pro", "inspect"], true);
    assert!(has_args(&f.argv(), &["-m", "Doubao-Seed-2.1-Pro"]));

    f.write(
        "overrides.json",
        r#"{"claude":{"gateway":["claude-gpt-6-2-sol"]}}"#,
    );
    let out = checked(
        f.cli(&["run", "-H", "trae", "-m", "claude-gpt-6-2-sol", "inspect"])
            .env("EXT_MODELS_CATALOG_FILE", f.dir.join("overrides.json")),
        false,
    );
    for expected in [
        "[routing_mismatch]",
        "model 'claude-gpt-6-2-sol' is not available in 'trae' catalog",
        "harness='claude', provider='gateway', model='claude-gpt-6-2-sol'",
        "Available on trae:",
        "Doubao-Seed-2.1-Pro",
    ] {
        assert!(out.contains(expected), "{out}");
    }
}

#[test]
fn zcode_uses_supported_flags_and_parses_pretty_and_compact_json() {
    let f = Fixture::new();
    f.script("ZCODE_BIN", RECORD);
    f.write("response", "booting\n{\n  \"sessionId\": \"zc-session\",\n  \"response\": \"PONG\",\n  \"stats\": {\n    \"tokens\": 2\n  }\n}");
    for (mode, mapped) in [("plan", "plan"), ("write", "edit"), ("full", "yolo")] {
        let out = f.run("zcode", &["--mode", mode, "-m", "manual", "ping"], true);
        assert!(
            out.ends_with("PONG\n") && out.contains("session_id=zc-session"),
            "{out}"
        );
        let argv = f.argv();
        assert!(has_args(&argv, &["--mode", mapped]) && has_args(&argv, &["--no-browser"]));
        assert!(!argv
            .iter()
            .any(|a| matches!(a.as_str(), "--model" | "--ephemeral" | "--no-browser-state")));
    }
    for frame in [r#"{"is_error":true,"result":"zcode failed","session_id":"z-err"}"#,
                  "{\n  \"error\": {\n    \"message\": \"zcode failed\"\n  },\n  \"session_id\": \"z-err\"\n}"] {
        f.write("response", frame);
        let out = f.run("zcode", &["ping"], false);
        assert!(out.ends_with("zcode failed\n") && out.contains("session_id=z-err"), "{out}");
    }
}

#[test]
fn kimi_plan_requires_http_credentials_or_a_worktree() {
    let f = Fixture::new();
    f.script("KIMI_BIN", RECORD);
    f.script(
        "CURL_BIN",
        &format!(
            r#"test -z "${{KIMI_API_KEY+x}}${{MOONSHOT_API_KEY+x}}"
{RECORD}"#
        ),
    );
    let out = f.run("kimi", &["--mode", "plan", "inspect"], false);
    assert!(out.contains("Kimi plan mode requires an API key and curl, or worktree=true because kimi -p forces auto-approval"), "{out}");
    assert!(!f.dir.join("argv").exists());

    f.write("response", SSE);
    let out = checked(
        f.cli(&["run", "-H", "kimi", "--mode", "plan", "inspect"])
            .env("KIMI_API_KEY", "secret-primary")
            .env("MOONSHOT_API_KEY", "secret-secondary"),
        true,
    );
    assert!(out.ends_with("Final Answer\n"), "{out}");
    assert!(f
        .read("stdin")
        .contains("Authorization: Bearer secret-primary"));
    assert!(!f.read("argv").contains("secret-"));
}

#[test]
fn kimi_cli_uses_prompt_mode_and_preserves_assistant_reply_and_session() {
    let f = Fixture::new();
    f.script("KIMI_BIN", RECORD);
    f.script("CURL_BIN", "exit 77");
    for (mode, sid, response, expected) in [
        (
            "write",
            "last",
            r#"{"role":"meta","type":"system.version","version":"0.38.0"}
{"role":"assistant","content":"assistant reply"}
{"role":"meta","type":"session.resume_hint","session_id":"s-resume","content":"To resume this session: kimi -r s-resume"}"#,
            "assistant reply",
        ),
        (
            "full",
            "other",
            r#"{"session_id":"s","result":"from JSON"}"#,
            "from JSON",
        ),
        ("write", "other", "plain text reply", "plain text reply"),
        (
            "full",
            "other",
            r#"{"message":{"content":"nested reply"}}"#,
            "nested reply",
        ),
    ] {
        f.write("response", response);
        let out = checked(
            f.cli(&[
                "run",
                "-H",
                "kimi",
                "--mode",
                mode,
                "--review",
                "main",
                "--session",
                sid,
                "-m",
                "kimi-k2-5",
                "inspect",
            ])
            .env("KIMI_API_KEY", "fixture-key"),
            true,
        );
        assert!(out.ends_with(&format!("{expected}\n")), "{out}");
        if sid == "last" {
            assert!(out.contains("session_id=s-resume"), "{out}");
        }
        let argv = f.argv();
        assert_eq!(argv[0], "-p");
        assert!(
            argv[1].starts_with("Headless Specialist Mode")
                && argv[1].contains("Review git changes against 'main'.\n\ninspect")
        );
        assert_eq!(
            &argv[2..6],
            ["--output-format", "stream-json", "-m", "kimi-k2-5"]
        );
        if sid == "last" {
            assert_eq!(&argv[6..], ["-c"]);
        } else {
            assert_eq!(&argv[6..], ["-S", sid]);
        }
        assert!(f.read("stdin").is_empty());
    }
    f.write(
        "response",
        r#"{"is_error":true,"error":{"message":"kimi failed"}}"#,
    );
    assert!(f
        .run("kimi", &["--mode", "write", "inspect"], false)
        .ends_with("kimi failed\n"));
}

#[test]
fn deepseek_cli_passes_model_and_stdin_prompt() {
    let f = Fixture::new();
    f.script("DEEPSEEK_BIN", RECORD);
    f.write("response", "DeepSeek CLI reply");
    assert!(f
        .run("deepseek", &["-m", "deepseek-chat", "solve"], true)
        .ends_with("DeepSeek CLI reply\n"));
    assert_eq!(f.argv(), ["chat", "--model", "deepseek-chat"]);
    assert!(f.read("stdin").contains("solve"));
}

#[test]
fn claude_reports_string_and_nested_result_errors() {
    let f = Fixture::new();
    f.script("CLAUDE_BIN", RECORD);
    for err in [
        json!("gateway rejected model"),
        json!({"message":"gateway rejected model"}),
    ] {
        f.write(
            "response",
            &json!({"type":"result","is_error":true,"error":err}).to_string(),
        );
        assert!(f
            .run("claude", &["solve"], false)
            .ends_with("gateway rejected model\n"));
    }
}

#[test]
fn pi_dispatch_streams_sse_and_redacts_401_in_reply_and_artifact() {
    let f = Fixture::new();
    f.script(
        "CURL_BIN",
        &format!("test -z \"${{PI_API_KEY+x}}\"\n{RECORD}"),
    );
    let dispatch = |success| {
        checked(
            f.cli(&["run", "-H", "pi", "synthesize"])
                .env("PI_API_KEY", "secret-pi-fixture"),
            success,
        )
    };
    f.write(
        "response",
        r#"data: {"choices":[{"delta":{"content":"two "}}]}

data: {"choices":[{"delta":{"content":"chunks"}}]}

data: [DONE]

__HTTP_STATUS__:200"#,
    );
    assert!(dispatch(true).ends_with("two chunks\n"));
    assert!(f
        .read("stdin")
        .contains("Authorization: Bearer secret-pi-fixture"));
    assert!(!f.read("argv").contains("secret-pi-fixture"));

    f.write(
        "response",
        "data: {\"error\":{\"message\":\"unauthorized secret-pi-fixture\"}}\n\n__HTTP_STATUS__:401",
    );
    let out = dispatch(false);
    assert!(
        out.ends_with("unauthorized [redacted]\n") && !out.contains("secret-pi-fixture"),
        "{out}"
    );
    let artifact = out
        .split_once("artifact=")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    assert_eq!(
        fs::read_to_string(artifact).unwrap(),
        "unauthorized [redacted]"
    );
}

const SSE: &str = r#"data: {"choices":[{"delta":{"reasoning_content":"step1 "}}]}
data: {"choices":[{"delta":{"reasoning_content":"step2"}}]}
data: {"choices":[{"delta":{"content":"Final "}}]}
data: {"choices":[{"delta":{"content":"Answer"}}]}
data: [DONE]

__HTTP_STATUS__:200"#;

#[test]
fn deepseek_and_kimi_http_fallbacks_stream_sse_and_isolate_credentials() {
    use ext_models_mcp::harness::{deepseek::DeepSeekAdapter, kimi::KimiAdapter};
    const NAME: &str = "deepseek_and_kimi_http_fallbacks_stream_sse_and_isolate_credentials";

    // Inject the outcome of binary discovery in a separate process. This exercises
    // the no-CLI path even on machines with a system-wide DeepSeek or Kimi installation.
    if let Ok(harness) = std::env::var("HTTP_FALLBACK_FIXTURE") {
        ext_models_mcp::alloc_cap::init_from_env();
        match harness.as_str() {
            "deepseek" => check_http_stream(&DeepSeekAdapter::new(None)),
            "kimi" => check_http_stream(&KimiAdapter::new(None)),
            other => panic!("unexpected fixture {other}"),
        }
        return;
    }

    let f = Fixture::new();
    f.script(
        "CURL_BIN",
        &format!(
            r#"test -z "${{DEEPSEEK_API_KEY+x}}${{KIMI_API_KEY+x}}${{MOONSHOT_API_KEY+x}}"
{RECORD}"#
        ),
    );
    f.write("response", SSE);
    for (harness, key) in [("deepseek", "DEEPSEEK_API_KEY"), ("kimi", "KIMI_API_KEY")] {
        let env = |cmd: &mut Command| {
            cmd.env(key, "secret-primary");
            if harness == "kimi" {
                cmd.env("MOONSHOT_API_KEY", "secret-secondary");
            }
        };
        let mut child = f.command(&std::env::current_exe().unwrap());
        child
            .args(["--exact", NAME])
            .env("HTTP_FALLBACK_FIXTURE", harness);
        env(&mut child);
        checked(&mut child, true);
        assert!(f
            .read("stdin")
            .contains("Authorization: Bearer secret-primary"));
        assert!(!f.read("argv").contains("secret-"));

        let mut status = f.cli(&["status"]);
        env(&mut status);
        let status = checked(&mut status, true);
        assert!(!status.contains("secret-"));
        let report: Value = serde_json::from_str(&status).unwrap();
        let entry = report["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["harness"] == harness)
            .unwrap();
        assert_eq!(entry["ready"], true);
        if entry["auth_mode"] == "api_key" {
            let mut run = f.cli(&["run", "-H", harness, "solve"]);
            env(&mut run);
            assert!(checked(&mut run, true)
                .ends_with("<reasoning>\nstep1 step2\n</reasoning>\n\nFinal Answer\n"));
        }
    }
}

fn check_http_stream(adapter: &dyn HarnessAdapter) {
    use ext_models_mcp::harness::{
        CapabilityMode, ParseState, ProjectRulesMode, RunRequest, WorkMode,
    };
    use std::time::Duration;
    let req = RunRequest {
        call_id: next_call_id(),
        prompt: "hi".into(),
        effective_prompt: "hi".into(),
        worker_system_patch: None,
        cwd: std::env::current_dir().unwrap(),
        mode: WorkMode::Plan,
        project_rules: ProjectRulesMode::Off,
        capabilities: CapabilityMode::Code,
        provider: None,
        model: None,
        effort: None,
        session_id: None,
        keep_session: false,
        review_base: None,
        worktree: false,
        timeout_ms: 5000,
        idle_timeout_ms: 5000,
        max_chars: 1000,
    };
    let spec = adapter.build_base(&req).unwrap();
    let parser = match adapter.id() {
        "kimi" => adapter
            .output_parser(&spec)
            .expect("Kimi curl needs the HTTP parser"),
        _ => adapter,
    };
    let mut state = ParseState::new();
    let timeout = Duration::from_secs(5);
    let outcome = ext_models_mcp::sandbox::run_supervised(
        &spec,
        timeout,
        timeout,
        Arc::new(AtomicBool::new(false)),
        |line, truncated| parser.on_stdout_line_bounded(line, truncated, &mut state),
    )
    .unwrap();
    assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr_tail);
    assert!(!state.is_error);
    assert_eq!(
        state.last_message.as_deref(),
        Some("<reasoning>\nstep1 step2\n</reasoning>\n\nFinal Answer")
    );
}
