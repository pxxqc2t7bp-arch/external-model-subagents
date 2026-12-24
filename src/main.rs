//! `ext-models-mcp` entrypoint:
//! - `ext-models-mcp [mcp]`         : Run heap-bounded stdio MCP server (default)
//! - `ext-models-mcp status ...`    : Print discovered harnesses, providers, models, MCPs, and heap usage
//! - `ext-models-mcp run ...`       : Direct headless CLI runner (ideal for async background jobs)
//! - `ext-models watch <call_id>`   : Replay and follow a target's event journal

use ext_models_mcp::alloc_cap;
use ext_models_mcp::events::follow_events;
use ext_models_mcp::harness::{build_status_report, execute_dispatch};
use ext_models_mcp::mcp_server::serve_stdio;
use serde_json::{json, Map, Value};
use std::env;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn main() {
    alloc_cap::init_from_env();
    let args: Vec<String> = env::args().skip(1).collect();

    let code = match args.first().map(String::as_str) {
        None | Some("mcp") => serve_stdio(),
        Some("status") => cmd_status(&args[1..]),
        Some("run") => cmd_run(&args[1..]),
        Some("manage") => cmd_manage(&args[1..]),
        Some("ui") => cmd_ui(&args[1..]),
        Some("watch") => cmd_watch(&args[1..]),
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
            eprintln!("Usage: ext-models manage '<manage_run JSON>' (or - for stdin)");
            return 2;
        }
    };
    let Ok(args) = serde_json::from_str::<Value>(&raw) else {
        eprintln!("Expected a manage_run JSON object.");
        return 2;
    };
    let resume = args["action"] == "resume";
    let _ctl = resume.then(ext_models_mcp::control::start_server);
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
    let _ctl = ext_models_mcp::control::start_server();
    let port = match args {
        [] => env::var("ANTIGRAVITY_SIDECAR_WEB_PORT").ok(),
        [flag, port] if flag == "--port" => Some(port.clone()),
        _ => {
            eprintln!("Usage: ext-models-mcp ui [--port <N>]");
            return 2;
        }
    };
    match port.as_deref().unwrap_or("0").parse() {
        Ok(port) => ext_models_mcp::ui_server::serve(port),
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

fn write_event(out: &mut impl Write, event: &Value) -> io::Result<()> {
    let field = |key: &str| event[key].as_str().unwrap_or("");
    let kind = field("type");
    let mut detail = match kind {
        "monitor" => return Ok(()),
        "thinking" if field("text").trim().is_empty() => return Ok(()),
        "started" | "transport" => ["harness", "model", "mode", "transport", "steering"]
            .into_iter()
            .filter_map(|key| event[key].as_str().map(|value| format!("{key}={value}")))
            .collect::<Vec<_>>()
            .join(" "),
        "thinking" | "message" | "log" => field("text").into(),
        "tool_call" => format!(
            "{} [{}] {} {}",
            field("id"),
            field("kind"),
            field("title"),
            field("detail")
        ),
        "tool_result" => format!(
            "{} {} {}",
            field("id"),
            if event["ok"] == true { "ok" } else { "failed" },
            field("summary")
        ),
        "file_change" => format!("{} {}", field("change"), field("path")),
        "steer" => format!("{} {}", field("delivery"), field("text")),
        "turn" => format!("{} {}", event["turn"], field("state")),
        "session" => field("resume").into(),
        "status" => format!("{} ({}ms)", field("state"), event["duration_ms"]),
        _ => event.to_string(),
    };
    detail.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    let ms = event["t"].as_u64().unwrap_or_default();
    writeln!(out, "[{ms}ms] {kind} {}", detail.trim_end())?;
    out.flush()
}

fn cmd_status(args: &[String]) -> i32 {
    let mut probe = false;
    let mut cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--probe" | "--models" => probe = true,
            "--cwd" if i + 1 < args.len() => {
                cwd = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    println!("{}", build_status_report(&cwd, probe));
    0
}

fn cmd_run(args: &[String]) -> i32 {
    let _ctl = ext_models_mcp::control::start_server();
    let mut obj = Map::new();
    let mut mcps: Vec<Value> = Vec::new();
    let mut context_files: Vec<Value> = Vec::new();
    let mut positional_prompt: Vec<String> = Vec::new();
    let mut quiet = false;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = args.get(i + 1);
        match flag {
            "--harness" | "-H" if next.is_some() => {
                obj.insert("harness".into(), json!(next.unwrap()));
                i += 1;
            }
            "--provider" | "-P" if next.is_some() => {
                obj.insert("provider".into(), json!(next.unwrap()));
                i += 1;
            }
            "--model" | "-m" if next.is_some() => {
                obj.insert("model".into(), json!(next.unwrap()));
                i += 1;
            }
            "--quiet" | "-q" => quiet = true,
            "--service-tier" | "--effort" | "--task-name"
                if next.is_none_or(|s| s.starts_with('-')) =>
            {
                eprintln!("{flag} requires a value.");
                return 2;
            }
            "--service-tier" if next.is_some() => {
                obj.insert("service_tier".into(), json!(next.unwrap()));
                i += 1;
            }
            "--effort" if next.is_some() => {
                obj.insert("effort".into(), json!(next.unwrap()));
                i += 1;
            }
            "--task-name" => {
                obj.insert("task_name".into(), json!(next.unwrap()));
                i += 1;
            }
            "--cwd" | "-C" if next.is_some() => {
                obj.insert("cwd".into(), json!(next.unwrap()));
                i += 1;
            }
            "--mode" if next.is_some() => {
                obj.insert("mode".into(), json!(next.unwrap()));
                i += 1;
            }
            "--rules" | "--project-rules" if next.is_some() => {
                obj.insert("project_rules".into(), json!(next.unwrap()));
                i += 1;
            }
            "--caps" | "--capabilities" if next.is_some() => {
                obj.insert("capabilities".into(), json!(next.unwrap()));
                i += 1;
            }
            "--mcp" if next.is_some() => {
                mcps.push(json!(next.unwrap()));
                i += 1;
            }
            "--file" if next.is_some() => {
                context_files.push(json!(next.unwrap()));
                i += 1;
            }
            "--handoff" if next.is_some() => {
                obj.insert("handoff_from".into(), json!(next.unwrap()));
                i += 1;
            }
            "--review" if next.is_some() => {
                obj.insert("review_base".into(), json!(next.unwrap()));
                i += 1;
            }
            "--session" | "--resume" if next.is_some() => {
                obj.insert("session_id".into(), json!(next.unwrap()));
                i += 1;
            }
            "--keep-session" | "--ephemeral" => {
                obj.insert("keep_session".into(), json!(flag == "--keep-session"));
            }
            "--worktree" | "-w" => {
                obj.insert("worktree".into(), json!(true));
            }
            "--timeout-ms" | "--idle-timeout-ms" | "--max-auto-resumes" => {
                let Some(n) = next.and_then(|s| s.parse::<u64>().ok()) else {
                    eprintln!("{flag} requires a nonnegative integer.");
                    return 2;
                };
                obj.insert(flag[2..].replace('-', "_"), json!(n));
                i += 1;
            }
            "--max-chars" if next.is_some() => {
                if let Ok(n) = next.unwrap().parse::<u64>() {
                    obj.insert("max_chars".into(), json!(n));
                }
                i += 1;
            }
            "--" => {
                positional_prompt.extend_from_slice(&args[i + 1..]);
                break;
            }
            "-h" | "--help" => {
                print_help();
                return 0;
            }
            other => positional_prompt.push(other.to_string()),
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
        let mut buf = String::new();
        let _ = io::stdin().take(256 * 1024).read_to_string(&mut buf);
        buf
    } else {
        joined
    };
    obj.insert("prompt".into(), json!(prompt));

    let cancel = Arc::new(AtomicBool::new(false));
    ext_models_mcp::events::set_stderr_mirror(!quiet);
    let (is_err, out) = execute_dispatch(&Value::Object(obj), cancel);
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
           ext-models-mcp [mcp]                       Start stdio MCP server\n  \
           ext-models-mcp ui [--port <N>]             Start the local sidecar dashboard\n  \
           ext-models-mcp status [--probe] [--cwd D]  Inspect harnesses, providers, models & heap\n  \
           ext-models-mcp run [OPTIONS] [PROMPT|-]    Run a task directly (reads stdin if '-')\n  \
           ext-models watch <call_id>                 Follow a target's transcript until it ends\n  \
           ext-models manage <JSON|->                 manage_run: list, inspect, steer, cancel, resume, result\n\n\
         RUN OPTIONS:\n  \
           -H, --harness <codex|claude|freehand|trae|zcode|auto>\n  \
           -P, --provider <id>       Provider override (e.g. 'openai' vs 'litellm')\n  \
           -m, --model <id>          Model ID or shorthand\n  \
           --task-name <name>        Monitor display name (1–80 characters)\n  \
           -q, --quiet               Suppress live progress on stderr\n  \
           --effort <level>          Model-specific reasoning level (e.g. xhigh, max, ultra, persistent)\n  \
           --service-tier <fast|priority|default>  Codex Fast maps to priority\n  \
           -C, --cwd <dir>           Target project directory\n  \
           --mode <plan|write|full>  Permission mode (default: plan)\n  \
           --rules <smart|on|off>    Project AGENTS.md/CLAUDE.md policy (default: smart)\n  \
           --caps <code|full>        External capability profile (default: code)\n  \
           --mcp <name>              Mount specific MCP server (repeatable)\n  \
           -w, --worktree            Execute inside isolated dirty-aware git worktree\n  \
           --review <base|uncommitted>\n  \
           --handoff <call_id>       Zero-copy pipe previous call artifact\n  \
           --session <id|last>       Resume session\n  \
           --keep-session            Persist session on disk (default)\n  \
           --ephemeral               New Codex or Claude session without native history\n  \
           --timeout-ms <ms>         Hard wall timeout (0 = unlimited, default: 0)\n  \
           --idle-timeout-ms <ms>    Inactivity timeout (0 = disabled, default: 600000)\n  \
           --max-auto-resumes <0..2> Resume eligible read-only Codex idle timeouts (default: 2)",
        env!("CARGO_PKG_VERSION")
    );
}
