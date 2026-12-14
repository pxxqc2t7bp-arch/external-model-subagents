use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

// Keep stdin open during requests, just as an MCP host does. Bound read waits so
// a blocked stdio loop fails the test even while a long poll is outstanding.
pub struct Server {
    pub child: Child,
    lines: Receiver<String>,
    pending: BTreeMap<u32, Value>,
}

impl Server {
    pub fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).unwrap() == 0 || tx.send(line).is_err() {
                break;
            }
        });
        Self {
            child,
            lines,
            pending: BTreeMap::new(),
        }
    }

    pub fn send(&mut self, id: u32, method: &str, params: Value) {
        let request = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(self.child.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    pub fn tool(&mut self, id: u32, name: &str, arguments: Value) {
        self.send(
            id,
            "tools/call",
            json!({"name":name, "arguments":arguments}),
        );
    }

    pub fn next_line(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(5))
            .expect("missing RPC response")
    }

    pub fn result(&mut self, id: u32) -> Value {
        loop {
            if let Some(value) = self.pending.remove(&id) {
                return value;
            }
            let mut msg: Value = serde_json::from_str(&self.next_line()).unwrap();
            let Some(incoming) = msg["id"].as_u64() else {
                continue;
            };
            let incoming = u32::try_from(incoming).unwrap();
            assert!(msg["result"].is_object(), "unexpected RPC response: {msg}");
            self.pending.insert(incoming, msg["result"].take());
        }
    }

    pub fn app_result(&mut self, id: u32) -> Value {
        let result = self.result(id);
        let structured = &result["structuredContent"];
        assert!(structured.is_object(), "{result}");
        assert_eq!(
            result["content"],
            json!([{"type":"text", "text":structured.to_string()}])
        );
        structured.clone()
    }

    pub fn dispatch_and_attach(&mut self, dispatch: Value) -> Value {
        self.tool(2, "dispatch", dispatch.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.tool(3, "run_attach", json!({"arguments":dispatch}));
            let result = self.app_result(3);
            if result["group_id"].is_string() {
                return result;
            }
            assert_eq!(result, json!({"runs":[]}));
            assert!(
                Instant::now() < deadline,
                "dispatch did not register: {:?}",
                self.pending
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

pub fn server_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
    command.env_remove("EXT_MODELS_MCP_UI");
    command
}

pub fn fixture_cli(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\nif [ \"${{1:-}}\" = --version ]; then echo fixture-1.0; exit 0; fi\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}
