//! Optional durable broker. A private Unix socket keeps the network stack out
//! of ordinary stdio hosts and lets multiple MCP/CLI processes share tasks.
use serde_json::{json, Value};
use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn directory() -> PathBuf {
    env::var_os("EXT_MODELS_A2A_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::harness::discovery::home_dir().join(".config/ext-models-mcp/a2a"))
}

pub fn enabled() -> bool {
    directory().join("hub.sock").exists()
}

pub fn requested(args: &Value) -> bool {
    [
        "binding",
        "wake",
        "context_id",
        "backup",
        "failover_ms",
        "message_id",
    ]
    .iter()
    .any(|key| args.get(key).is_some())
        || args["targets"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|t| t.get("binding").is_some()))
}

pub fn request(action: &str, args: &Value) -> Result<Value, String> {
    let mut socket = UnixStream::connect(directory().join("hub.sock"))
        .map_err(|e| format!("Start ext-models a2a serve first: {e}"))?;
    let timeout = Some(Duration::from_secs(25));
    socket
        .set_read_timeout(timeout)
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(timeout)
        .map_err(|e| e.to_string())?;
    let controller = env::var("EXT_MODELS_CONTROLLER").unwrap_or_else(|_| "local".into());
    let data = json!({"controller":controller,"action":action,"args":args});
    serde_json::to_writer(&mut socket, &data).map_err(|e| e.to_string())?;
    socket.write_all(b"\n").map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    socket
        .take(1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let result: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("Broker response: {e}"))?;
    if result["ok"] != true {
        return Err(result["reason"]
            .as_str()
            .unwrap_or("Broker unavailable")
            .into());
    }
    Ok(result)
}

const SERVICE: &str = concat!(
    include_str!("protocol.py"),
    "\n",
    include_str!("acp.py"),
    "\n",
    include_str!("broker.py"),
    "\n",
    include_str!("server.py")
);

const USAGE: &str = "Usage: ext-models a2a serve|status|list|disconnect|connect|dispatch <JSON|->|manage <JSON|->|report <JSON|->";

pub fn cli(args: &[String]) -> Result<Value, String> {
    match args {
        [cmd] if cmd == "serve" => {
            let binary = env::current_exe().map_err(|e| e.to_string())?;
            let err = Command::new("python3")
                .args(["-I", "-c", SERVICE])
                .arg(binary)
                .arg(directory())
                .exec();
            Err(format!(
                "Python 3.11+ and aiohttp are needed for a2a serve: {err}"
            ))
        }
        [cmd] if matches!(cmd.as_str(), "list" | "status" | "disconnect" | "connect") => {
            request(cmd, &json!({}))
        }
        [cmd, body] if matches!(cmd.as_str(), "dispatch" | "report" | "manage") => {
            let v = if body == "-" {
                serde_json::from_reader(std::io::stdin().take(512 * 1024))
            } else {
                serde_json::from_str(body)
            }
            .map_err(|e| e.to_string())?;
            request(cmd, &v)
        }
        _ => Err(USAGE.into()),
    }
}
