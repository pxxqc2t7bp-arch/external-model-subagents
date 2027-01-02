// `ext-models-mcp` entrypoint:
// - `ext-models-mcp [mcp]`         : Run heap-bounded stdio MCP server (default)
// - `ext-models-mcp status ...`    : Print discovered harnesses, providers, models, MCPs, and heap usage
// - `ext-models-mcp run ...`       : Direct headless CLI runner (ideal for async background jobs)

use ext_models_mcp::harness::{build_status_report_with_options, execute_dispatch};
use ext_models_mcp::mcp_server::serve_stdio;
use ext_models_mcp::stream::{read_config, read_input};
use ext_models_mcp::{alloc_cap, events::follow_events};
use ext_models_mcp::{debug_cli, usage};
use serde_json::{json, Map, Value};
use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn main() {
    alloc_cap::init_from_env();
    ext_models_mcp::metrics::init();
    let args: Vec<String> = env::args().skip(1).collect();

    let code = match args.first().map(String::as_str) {
        None | Some("mcp") => serve_stdio(),
        #[cfg(unix)]
        Some(cmd @ ("delegate" | "delegate-mcp")) => {
            match ext_models_mcp::delegation::client(cmd == "delegate-mcp", &args[1..]) {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(_) => {
                    eprintln!("Child delegation unavailable or already used");
                    1
                }
            }
        }
        #[cfg(unix)]
        Some("a2a") => match ext_models_mcp::a2a::cli(&args[1..]) {
            Ok(value) => {
                println!("{value}");
                0
            }
            Err(reason) => {
                eprintln!("{reason}");
                1
            }
        },
        Some("status") => cmd_status(&args[1..]),
        Some("manage") => cmd_manage(&args[1..]),
        Some("ui") => cmd_ui(&args[1..]),
        Some("ade") => ext_models_mcp::ade::cli(&args[1..]),
        Some("watch") => cmd_watch(&args[1..]),
        Some("preview") => ext_models_mcp::preview::run(&args[1..]),
        Some("stats") => cmd_stats(&args[1..]),
        Some("run") => {
            let code = cmd_run(&args[1..]);
            ext_models_mcp::sandbox::cli_signal_received().map_or(code, |signo| 128 + signo)
        }
        Some(cmd @ ("debug" | "trace" | "replay")) => cmd_debug_or_replay(cmd, &args[1..]),
        Some("-h") | Some("--help") | Some("help") => {
            print_help();
            0
        }
        Some("-V") | Some("--version") | Some("version") => {
            println!("ext-models-mcp {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some(other) => {
            eprintln!("Unknown subcommand '{other}'. Run `ext-models-mcp --help`.");
            2
        }
    };
    process::exit(code);
}

fn cmd_debug_or_replay(cmd: &str, args: &[String]) -> i32 {
    let Some(call_id) = args.first() else {
        eprintln!("Usage: ext-models-mcp {cmd} <call_id>");
        return 2;
    };
    let (is_err, out) = debug_cli::run(cmd, call_id);
    println!("{out}");
    if is_err {
        1
    } else {
        0
    }
}

fn cmd_manage(args: &[String]) -> i32 {
    let raw = match args {
        [s] if s == "-" => {
            let mut text = String::new();
            if io::stdin().take(65537).read_to_string(&mut text).is_err() || text.len() > 65536 {
                eprintln!("Expected up to 64 KiB of JSON on stdin.");
                return 2;
            }
            text
        }
        [s] if !s.starts_with('-') => s.clone(),
        _ => {
            eprintln!("Usage: ext-models-mcp manage '<manage_run JSON>' (or - for stdin)");
            return 2;
        }
    };
    let Ok(args) = serde_json::from_str::<Value>(&raw) else {
        eprintln!("Expected a manage_run JSON object.");
        return 2;
    };
    let resume = args["action"] == "resume";
    let _ctl = match resume
        .then(ext_models_mcp::control::start_server)
        .transpose()
    {
        Ok(g) => g,
        Err(e) => {
            eprintln!("control socket: {e}");
            return 1;
        }
    };
    match ext_models_mcp::management::manage(&args, &AtomicBool::new(false)) {
        Ok(reply) => {
            println!("{reply}");
            // A CLI process owns its resumed worker until the run is finished.
            if resume {
                let id = reply["call_id"].as_str().unwrap();
                if let Some(run) = ext_models_mcp::runs::registry().get(id) {
                    use ext_models_mcp::runs::RunStatus;
                    loop {
                        let status = *run.status.lock().unwrap_or_else(|e| e.into_inner());
                        if status != RunStatus::Running {
                            return i32::from(status != RunStatus::Completed);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
                return 1;
            }
            0
        }
        Err(reason) => {
            println!("{}", json!({"ok":false,"reason":reason}));
            1
        }
    }
}

fn cmd_ui(args: &[String]) -> i32 {
    let _ctl = match ext_models_mcp::control::start_server() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("control socket: {e}");
            return 1;
        }
    };

    let mut port = env::var("ANTIGRAVITY_SIDECAR_WEB_PORT").ok();
    let mut cwd = PathBuf::from(".");
    let mut handshake = false;
    let mut flags = args.iter();
    while let Some(flag) = flags.next() {
        match (flag.as_str(), flags.as_slice().first()) {
            ("--port", Some(_)) => port = flags.next().cloned(),
            ("--cwd", Some(_)) => cwd = PathBuf::from(flags.next().expect("UI cwd")),
            ("--ade-handshake", _) => handshake = true,
            _ => {
                eprintln!("Usage: ext-models-mcp ui [--port <N>] [--cwd <dir>] [--ade-handshake]");
                return 2;
            }
        }
    }
    match port.as_deref().unwrap_or("0").parse() {
        Ok(port) => ext_models_mcp::ui_server::serve_workspace(port, &cwd, handshake),
        Err(_) => {
            eprintln!("ui port must be an integer from 0 to 65535");
            2
        }
    }
}

fn cmd_watch(args: &[String]) -> i32 {
    let [call_id] = args else {
        eprintln!("Usage: ext-models watch <call_id>");
        return 2;
    };
    if matches!(call_id.as_str(), "--help" | "-h") {
        println!("Usage: ext-models watch <call_id>");
        return 0;
    }
    let mut out = io::stdout().lock();
    match follow_events(call_id, |event| write_event(&mut out, event)) {
        Ok(()) => 0,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(err) => {
            eprintln!("Cannot watch {call_id:?}: {err}");
            1
        }
    }
}

use ext_models_mcp::events::write_event;

fn cmd_status(args: &[String]) -> i32 {
    let mut probe = false;
    let mut metrics = false;
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--probe" | "--models" => probe = true,
            "--metrics" => metrics = true,
            "--cwd" if i + 1 < args.len() => {
                cwd = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    println!("{}", build_status_report_with_options(&cwd, probe, metrics));
    0
}

const STATS_HELP: &str = "ext-models-mcp stats [-H H] [-m M] [--since 24h|7d|all] [-n N] [--json]";

fn cmd_stats(args: &[String]) -> i32 {
    let mut query = usage::UsageQuery {
        harness: None,
        model: None,
        since_ms: None,
        last: 10,
    };
    let mut json = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
                .ok_or_else(|| format!("Missing value for {flag}"))
        };
        let result = match flag {
            "-H" | "--harness" => value().map(|v| query.harness = Some(v.to_owned())),
            "-m" | "--model" => value().map(|v| query.model = Some(v.to_owned())),
            "--since" => value()
                .and_then(usage::parse_since)
                .map(|v| query.since_ms = v),
            "-n" | "--last" => value()
                .and_then(|v| v.parse().map_err(|_| format!("Invalid count: {v}")))
                .map(|n| query.last = n),
            "--json" => {
                json = true;
                continue;
            }
            "-h" | "--help" => {
                println!("{STATS_HELP}");
                return 0;
            }
            _ => Err(format!("Unknown stats option: {flag}")),
        };
        if let Err(error) = result {
            eprintln!("{error}");
            return 2;
        }
    }
    let summary = usage::summarize(&query);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&usage::summary_json(&summary)).expect("JSON value")
        );
    } else {
        println!("{}", usage::render_table(&summary));
    }
    0
}

fn json_argument(value: &str) -> Result<Value, String> {
    let file;
    let raw = if value.trim_start().starts_with(['{', '[']) {
        value
    } else {
        file = read_config(Path::new(value)).map_err(|err| format!("{value}: {err}"))?;
        &file
    };
    serde_json::from_str(raw).map_err(|err| err.to_string())
}

fn cmd_run(args: &[String]) -> i32 {
    let mut obj = Map::new();
    let mut mcps: Vec<Value> = Vec::new();
    let mut context_files: Vec<Value> = Vec::new();
    let mut quiet = false;
    let mut positional_prompt: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let key = match flag {
            "--harness" | "-H" => "harness",
            "--provider" | "-P" => "provider",
            "--model" | "-m" => "model",
            #[cfg(unix)]
            "--binding" => "binding",
            #[cfg(unix)]
            "--wake" => "wake",
            #[cfg(unix)]
            "--backup" => "backup",
            #[cfg(unix)]
            "--context-id" => "context_id",
            #[cfg(unix)]
            "--failover-ms" => "failover_ms",
            "-q" | "--quiet" => {
                quiet = true;
                i += 1;
                continue;
            }
            "--service-tier" => "service_tier",
            "--task-name" => "task_name",
            "--effort" => "effort",
            "--cwd" | "-C" => "cwd",
            "--mode" => "mode",
            "--rules" | "--project-rules" => "project_rules",
            "--caps" | "--capabilities" => "capabilities",
            "--mcp" => "mcps",
            "--file" => "context_files",
            "--scope-mode" => "scope_mode",
            "--verify-profile" => "verify_profile",
            "--allowed-paths" => "allowed_paths",
            "--handoff" => "handoff_from",
            "--review" => "review_base",
            "--session" | "--resume" => "session_id",
            "--swarm" => "swarm",
            "--targets" => "targets",
            "--ephemeral" => {
                obj.insert("keep_session".into(), false.into());
                i += 1;
                continue;
            }
            "--max-auto-resumes" => "max_auto_resumes",
            "--timeout-ms" => "timeout_ms",
            "--idle-timeout-ms" => "idle_timeout_ms",
            "--max-chars" => "max_chars",
            "--keep-session" | "--worktree" | "-w" | "--handoff-include-patch" => {
                let key = if flag == "--handoff-include-patch" {
                    "handoff_include_patch"
                } else if flag == "--keep-session" {
                    "keep_session"
                } else {
                    "worktree"
                };
                obj.insert(key.into(), json!(true));
                i += 1;
                continue;
            }
            "--" => {
                positional_prompt.extend_from_slice(&args[i + 1..]);
                break;
            }
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            other if other.starts_with("--") => {
                eprintln!("Unknown run option '{other}'");
                return 2;
            }
            other => {
                positional_prompt.push(other.to_string());
                i += 1;
                continue;
            }
        };
        i += 1;
        let Some(value) = args.get(i).filter(|v| {
            !v.is_empty()
                && !v.starts_with("--")
                && !matches!(v.as_str(), "-H" | "-P" | "-C" | "-m" | "-w" | "-h")
        }) else {
            eprintln!("Missing value for {flag}");
            return 2;
        };
        match key {
            "mcps" => mcps.push(json!(value)),
            "context_files" => context_files.push(json!(value)),
            "timeout_ms" | "idle_timeout_ms" | "max_auto_resumes" | "max_chars" => {
                let Ok(n) = value.parse::<u64>() else {
                    eprintln!("{flag} requires an unsigned integer, got '{value}'");
                    return 2;
                };
                obj.insert(key.into(), json!(n));
            }
            "swarm" | "targets" | "allowed_paths" => match json_argument(value) {
                Ok(parsed) => {
                    obj.insert(key.into(), parsed);
                }
                Err(err) => {
                    eprintln!("Invalid {flag} JSON: {err}");
                    return 2;
                }
            },
            _ => {
                obj.insert(key.into(), json!(value));
            }
        }
        i += 1;
    }

    if !mcps.is_empty() {
        obj.insert("mcps".into(), Value::Array(mcps));
    }
    if !context_files.is_empty() {
        obj.insert("context_files".into(), Value::Array(context_files));
    }

    let joined = positional_prompt.join(" ");
    let prompt = if (joined.is_empty() || joined == "-") && !io::stdin().is_terminal() {
        match read_input(io::stdin().lock()) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("Failed to read prompt from stdin: {e}");
                return 2;
            }
        }
    } else {
        joined
    };
    obj.insert("prompt".into(), json!(prompt));

    let _control = match ext_models_mcp::control::start_server() {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("control socket: {err}");
            return 1;
        }
    };
    ext_models_mcp::events::set_stderr_mirror(!quiet);
    let cancel = Arc::new(AtomicBool::new(false));
    if let Err(err) = ext_models_mcp::sandbox::install_cli_signal_handlers() {
        eprintln!("signal handlers: {err}");
        return 1;
    }
    let request = Value::Object(obj);
    #[cfg(unix)]
    if ext_models_mcp::a2a::requested(&request) {
        return match ext_models_mcp::a2a::request("dispatch", &request) {
            Ok(receipt) => {
                println!("{receipt}");
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    let (is_err, out) = execute_dispatch(&request, cancel);

    println!("{out}");
    if is_err {
        1
    } else {
        0
    }
}

fn print_help() {
    println!(
        "ext-models-mcp {} — Heap-bounded Rust MCP hub for external CLI coding harnesses\n\n\
         USAGE:\n  \
           ext-models-mcp [mcp]                                  Start stdio MCP server\n  \
           ext-models-mcp status [--probe] [--metrics] [--cwd D] Inspect harnesses, models, metrics & heap\n  \
           ext-models-mcp ui [--port N] [--cwd D] [--ade-handshake] | watch <call_id>\n  \
           ext-models-mcp ade <subcommand>                        Workspace ADE commands\n  \
           {STATS_HELP}\n  \
           {preview_help}\n  \
           ext-models-mcp run [OPTIONS] [PROMPT|-]               Run a task directly (reads stdin if '-')\n  \
           ext-models-mcp manage <JSON|->                        List, inspect, steer, cancel, resume or read results\n  \
           ext-models-mcp debug|trace|replay <call_id>           Inspect or replay a previous dispatch\n\n\
         RUN OPTIONS:\n  \
           -H, --harness <id|auto>   Built-in (e.g. freehand) or configured harness ID\n  \
           -P, --provider <id>       Provider override (e.g. 'openai' vs 'litellm')\n  \
           --binding <name>          Submit to a configured Unix A2A broker\n  \
           -m, --model <id>          Model ID or shorthand\n  \
           --file <path>             Attach a context file (repeatable)\n  \
           --timeout-ms <ms>         Total timeout (0 = unlimited, default)\n  \
           --idle-timeout-ms <ms>    Idle timeout (default 600000, 0 = off)\n  \
           --max-chars <n>           Inline output character budget\n  \
           --task-name <name>                   Monitor display name\n  \
           --effort <low|medium|high|xhigh|max>  Reasoning effort\n  \
           --service-tier <fast|default>         Codex service tier\n  \
           -q, --quiet                          Disable stderr progress\n  \
           -C, --cwd <dir>           Target project directory\n  \
           --mode <plan|write|full>  Permission mode (default: plan)\n  \
           --rules <smart|on|off>    Project AGENTS.md/CLAUDE.md policy (default: smart)\n  \
           --caps <code|full>        External capability profile (default: code)\n  \
           --mcp <name>              Mount specific MCP server (repeatable)\n  \
           -w, --worktree            Execute inside isolated dirty-aware git worktree\n  \
           --targets <json|file>     Execute parallel targets\n  \
           --swarm <json|file>       Execute structured Swarm ('panel'|'pipeline'|'debate'|'dag'|'orchestrator')\n  \
           --review <base|uncommitted>\n  \
           --allowed-paths <json>    Worktree scope (literal repo-relative paths)\n  \
           --scope-mode <mode>       enforce (default) or warn\n  \
           --verify-profile <name>   Trusted worktree verifier\n  \
           --handoff-include-patch   Attach patch content within handoff budget\n  \
           --handoff <call_id>       Zero-copy pipe previous call artifact\n  \
           --session <id|last>       Resume session\n  \
           --keep-session            Persist session on disk (default)\n  \
           --ephemeral               New temporary Codex or Claude session\n  \
           --max-auto-resumes <0..2> Codex idle continuations (default 2)",
        env!("CARGO_PKG_VERSION"), preview_help = ext_models_mcp::preview::USAGE
    );
}
