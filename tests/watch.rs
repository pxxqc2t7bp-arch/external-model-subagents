use ext_models_mcp::events::{AgentEvent, Journal};
use ext_models_mcp::stream::next_call_id;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

struct Watch(Child);

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn watch_follows_complete_records_across_partial_writes() {
    let id = next_call_id();
    let mut journal = Journal::create(&id).unwrap();
    journal.append(&AgentEvent::Message {
        text: "first".into(),
    });
    let mut watch = Watch(
        Command::new(env!("CARGO_BIN_EXE_ext-models"))
            .args(["watch", &id])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = watch.0.stdout.take().unwrap();
    let (send, recv) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let wait = Duration::from_secs(5);
    assert!(recv.recv_timeout(wait).unwrap().ends_with("message first"));
    let mut writer = OpenOptions::new()
        .append(true)
        .open(journal.path())
        .unwrap();
    let record =
        "{\"seq\":2,\"t\":10,\"type\":\"steer\",\"delivery\":\"live\",\"text\":\"检查\"}\n";
    let split = record.find('检').unwrap() + 1;
    writer.write_all(&record.as_bytes()[..split]).unwrap();
    assert_eq!(
        recv.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    writer.write_all(&record.as_bytes()[split..]).unwrap();
    assert_eq!(recv.recv_timeout(wait).unwrap(), "[10ms] steer live 检查");
    writeln!(
        writer,
        "{}",
        serde_json::json!({"seq":3,"t":12,"type":"status","state":"cancelled","duration_ms":12})
    )
    .unwrap();
    assert_eq!(
        recv.recv_timeout(wait).unwrap(),
        "[12ms] status cancelled (12ms)"
    );
    assert_eq!(
        recv.recv_timeout(wait),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    reader.join().unwrap();
    assert!(watch.0.wait().unwrap().success());
    fs::remove_file(journal.path()).unwrap();
}

#[test]
fn watch_reports_missing_journals_and_usage_errors() {
    let bin = env!("CARGO_BIN_EXE_ext-models-mcp");
    let id = next_call_id();
    let missing = Command::new(bin).args(["watch", &id]).output().unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains(&id));
    let usage = Command::new(bin).arg("watch").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&usage.stderr).contains("watch <call_id>"));
}
