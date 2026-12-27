//! Layer 1: cross-process CAS concurrency, SIGKILL JSONL tail healing,
//! orphan worker reconciliation, and idempotent replay.

#[cfg(unix)]
use ade_core::{
    store::pid_alive,
    workflow::{AdePlan, QuickTask, TodoItem},
    ScopePolicy,
};
use ade_core::{
    store::AdeStore,
    workflow::{TodoStatus, WorkflowState, WORKFLOW_FILE},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "ade-lane-t-{label}-{}-{}-{}",
            std::process::id(),
            ade_core::now_ms(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=ADE Test", "-c", "user.email=ade@test.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn temp_git_repo(label: &str) -> TempDir {
    let dir = TempDir::new(label);
    git(dir.path(), &["init", "--quiet"]);
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "pub fn seed() {}\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "seed"]);
    dir
}

#[cfg(unix)]
fn scope(allowed: &[&str]) -> ScopePolicy {
    ScopePolicy {
        allowed_paths: allowed.iter().map(|s| (*s).to_owned()).collect(),
        protected_paths: Vec::new(),
        enforce: true,
    }
}

fn plan_json() -> Value {
    json!({
        "id": "plan-1",
        "title": "Concurrent claim plan",
        "goal": "Exercise cross-process CAS claim",
        "root_scope": {"allowed_paths": ["src"], "protected_paths": [], "enforce": true},
        "todos": [{
            "id": "t1",
            "title": "Only ready todo",
            "description": "Claim me",
            "depends_on": [],
            "scope": {"allowed_paths": ["src"], "protected_paths": [], "enforce": true},
            "verify_command": "true"
        }]
    })
}

fn ade_cli(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .arg("ade")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn six_processes_race_to_claim_one_ready_todo_exactly_one_wins() {
    let repo = temp_git_repo("cas-claim");
    let cwd = repo.path().to_str().unwrap();
    let plan = plan_json().to_string();

    let (code, stdout, stderr) = ade_cli(&["plan", "upsert", "--cwd", cwd, "--plan", &plan]);
    assert_eq!(code, 0, "plan upsert failed: {stderr}");
    let upserted: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(upserted["plan"]["todos"][0]["status"], "ready");

    let (code, stdout, stderr) = ade_cli(&["plan", "approve", "--cwd", cwd, "--approved-by", "human"]);
    assert_eq!(code, 0, "plan approve failed: {stderr}");
    let approved: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(approved["plan"]["approved"], true);

    let barrier_dir = TempDir::new("cas-barrier");
    let barrier = barrier_dir.path().join("go");
    let bin = env!("CARGO_BIN_EXE_ext-models-mcp");

    let mut children = Vec::new();
    let mut ready_files = Vec::new();
    for index in 0..6 {
        let ready = barrier_dir.path().join(format!("ready-{index}"));
        ready_files.push(ready.clone());
        let child = Command::new("sh")
            .arg("-c")
            .arg(
                "touch \"$0\"; while [ ! -f \"$1\" ]; do :; done; shift 1; exec \"$@\"",
            )
            .arg(&ready)
            .arg(&barrier)
            .arg(bin)
            .args([
                "ade",
                "todo",
                "claim",
                "--cwd",
                cwd,
                "--todo-id",
                "t1",
                "--worker-id",
                &format!("worker-{index}"),
                "--request-id",
                &format!("claim-req-{index}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push((index, child));
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while ready_files.iter().any(|path| !path.exists()) {
        assert!(Instant::now() < deadline, "children did not reach barrier");
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::write(&barrier, b"go").unwrap();

    let mut winners = Vec::new();
    let mut losers = 0;
    for (index, child) in children {
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.success() {
            let value: Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|err| panic!("winner {index} emitted invalid JSON: {err}: {stdout}"));
            assert_eq!(value["todo_id"], "t1");
            winners.push(index);
        } else {
            assert!(
                stderr.contains("conflict") || stderr.contains("not ready"),
                "loser {index} should fail with CAS/conflict, got: {stderr}"
            );
            losers += 1;
        }
    }
    assert_eq!(winners.len(), 1, "exactly one process must win: {winners:?}");
    assert_eq!(losers, 5);

    let store = AdeStore::open(repo.path()).unwrap();
    let envelope = store.read_versioned(WORKFLOW_FILE).unwrap().unwrap();
    let state = WorkflowState::from_json(&envelope.payload).unwrap();
    let todo = &state.plan.as_ref().unwrap().todos[0];
    assert_eq!(todo.status, TodoStatus::Claimed);
    assert_eq!(todo.claimed_by.as_deref(), Some(format!("worker-{}", winners[0]).as_str()));
    assert_eq!(envelope.rev, 3, "upsert + approve + exactly one claim");
}

#[cfg(unix)]
#[test]
fn sigkill_truncated_jsonl_tail_self_heals_and_keeps_monotonic_seq() {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::ExitStatusExt;

    let dir = TempDir::new("jsonl-heal");
    let store = AdeStore::from_dir(dir.path().join("store")).unwrap();
    let name = "room-events.jsonl";

    let (seq1, first, dup) = store
        .append_jsonl(name, Some("c1"), |_| json!({"kind": "human", "text": "one"}))
        .unwrap();
    assert_eq!(seq1, 1);
    assert!(!dup);
    let (seq2, second, _) = store
        .append_jsonl(name, Some("c2"), |_| json!({"kind": "agent", "text": "two"}))
        .unwrap();
    assert_eq!(seq2, 2);

    let path = store.ade_dir.join(name);
    // A real child process writes a half-finished JSON line and is then SIGKILLed mid-write.
    let partial = "{\"seq\":3,\"kind\":\"human\",\"text\":\"trunc";
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("printf '%s' \"$1\" >> \"$2\"; kill -9 $$")
        .arg("sh")
        .arg(partial)
        .arg(&path)
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "child must die from real SIGKILL");
    let before = fs::read(&path).unwrap();
    assert!(before.ends_with(partial.as_bytes()));

    let events = store.read_jsonl_resilient(name, 0).unwrap();
    assert_eq!(events, vec![first.clone(), second.clone()]);
    // The corrupt tail must be truncated from disk.
    let repaired = fs::read(&path).unwrap();
    assert!(!repaired.ends_with(partial.as_bytes()));
    assert_eq!(repaired.len(), before.len() - partial.len());

    // A complete line of invalid JSON at EOF is also healed.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(b"{not-json}\n").unwrap();
    file.flush().unwrap();
    let events = store.read_jsonl_resilient(name, 1).unwrap();
    assert_eq!(events, vec![second.clone()]);

    // Subsequent append continues monotonic seq after the last valid event.
    let (seq3, third, _) = store
        .append_jsonl(name, Some("c3"), |_| json!({"kind": "human", "text": "three"}))
        .unwrap();
    assert_eq!(seq3, 3);
    let all = store.read_jsonl_resilient(name, 0).unwrap();
    assert_eq!(all, vec![first.clone(), second, third.clone()]);
    // Idempotent replay by client_msg_id still sees historical entries after healing.
    assert_eq!(
        store
            .append_jsonl(name, Some("c1"), |_| panic!("duplicate must not append"))
            .unwrap(),
        (1, first, true)
    );
    assert_eq!(store.read_jsonl_resilient(name, 2).unwrap(), vec![third]);
}

#[cfg(unix)]
#[test]
fn orphan_worker_pid_sigkill_reconciles_to_interrupted_and_preserves_session_id() {
    let repo = temp_git_repo("orphan");
    let store = AdeStore::open(repo.path()).unwrap();

    let mut worker = Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = worker.id();
    assert!(pid_alive(pid), "worker must be alive before kill");
    worker.kill().unwrap(); // SIGKILL on Unix
    worker.wait().unwrap();
    assert!(!pid_alive(pid), "worker must be dead after SIGKILL + wait");

    let mut state = WorkflowState::default();
    state.quick_tasks.push(QuickTask {
        id: "quick-orphan".into(),
        title: "Orphan quick".into(),
        prompt: "do work".into(),
        scope: scope(&["src"]),
        verify_command: Some("true".into()),
        status: TodoStatus::Claimed,
        worker_pid: Some(pid),
        session_id: Some("sess-quick-explicit".into()),
        created_at_ms: 1,
        updated_at_ms: 1,
        ..QuickTask::default()
    });
    let mut plan = AdePlan {
        id: "plan-orphan".into(),
        title: "Orphan plan".into(),
        goal: "goal".into(),
        rev: 1,
        plan_sha256: "seed".into(),
        approval: None,
        root_scope: scope(&["src"]),
        todos: vec![TodoItem {
            id: "todo-orphan".into(),
            title: "Orphan todo".into(),
            description: "work".into(),
            depends_on: Vec::new(),
            scope: scope(&["src"]),
            verify_command: Some("true".into()),
            status: TodoStatus::Verifying,
            claimed_by: Some("worker-a".into()),
            worker_pid: Some(pid),
            session_id: Some("sess-todo-explicit".into()),
            fix_attempts: 0,
            patch_path: None,
            evidence: None,
            open_risks: Vec::new(),
        }],
        max_fix_attempts: 2,
    };
    // Keep the in-memory helper check consistent with what we persist.
    let direct = state.reconcile_orphans(pid_alive);
    assert_eq!(direct, vec!["quick-orphan".to_string()]);
    assert_eq!(state.quick_tasks[0].status, TodoStatus::Interrupted);
    assert_eq!(
        state.quick_tasks[0].session_id.as_deref(),
        Some("sess-quick-explicit")
    );
    // Now persist the pre-reconcile running state and let the CLI reconcile it.
    plan.plan_sha256 = ade_core::workflow::compute_plan_sha256(&plan);
    let mut persisted = WorkflowState::default();
    persisted.quick_tasks.push(QuickTask {
        id: "quick-orphan".into(),
        title: "Orphan quick".into(),
        prompt: "do work".into(),
        scope: scope(&["src"]),
        verify_command: Some("true".into()),
        status: TodoStatus::Claimed,
        worker_pid: Some(pid),
        session_id: Some("sess-quick-explicit".into()),
        created_at_ms: 1,
        updated_at_ms: 1,
        ..QuickTask::default()
    });
    persisted.plan = Some(plan);
    store
        .cas_update(WORKFLOW_FILE, None, None, |_| Ok(persisted.to_json()))
        .unwrap();

    let (code, stdout, stderr) = ade_cli(&["plan", "show", "--cwd", repo.path().to_str().unwrap()]);
    assert_eq!(code, 0, "plan show failed: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(shown["quick_tasks"][0]["status"], "interrupted");
    assert_eq!(shown["quick_tasks"][0]["session_id"], "sess-quick-explicit");
    assert!(shown["quick_tasks"][0]["worker_pid"].is_null());
    assert_eq!(shown["plan"]["todos"][0]["status"], "interrupted");
    assert_eq!(shown["plan"]["todos"][0]["session_id"], "sess-todo-explicit");
    assert!(shown["plan"]["todos"][0]["worker_pid"].is_null());

    // Persisted state is updated on disk as well.
    let stored = store.read_versioned(WORKFLOW_FILE).unwrap().unwrap();
    let restored = WorkflowState::from_json(&stored.payload).unwrap();
    assert_eq!(restored.quick_tasks[0].status, TodoStatus::Interrupted);
    assert_eq!(
        restored.plan.as_ref().unwrap().todos[0].status,
        TodoStatus::Interrupted
    );
    assert_eq!(
        restored.plan.as_ref().unwrap().todos[0]
            .session_id
            .as_deref(),
        Some("sess-todo-explicit")
    );
}

#[test]
fn idempotent_replay_executes_mutation_once_and_increments_rev_once() {
    let dir = TempDir::new("replay");
    let store = AdeStore::from_dir(dir.path().join("store")).unwrap();
    let name = "state.json";
    let calls = AtomicUsize::new(0);

    let first = store
        .cas_update(name, None, Some("req-idempotent"), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"count": 1}))
        })
        .unwrap();
    assert_eq!(first.rev, 1);
    for _ in 0..2 {
        let replay = store
            .cas_update(name, None, Some("req-idempotent"), |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                panic!("mutator must not run for replayed request_id")
            })
            .unwrap();
        assert_eq!(replay, first);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(first.payload, json!({"count": 1}));
    assert_eq!(
        first.recent_request_ids,
        vec!["req-idempotent".to_string()]
    );

    let persisted = store.read_versioned(name).unwrap().unwrap();
    assert_eq!(persisted.rev, 1);
    assert_eq!(persisted.payload, json!({"count": 1}));

    // A different request_id still observes CAS expected_rev protection.
    let stale = store
        .cas_update(name, Some(0), Some("req-new"), |_| panic!("stale rev must not mutate"))
        .unwrap_err();
    assert_eq!(stale.kind, ade_core::AdeErrorKind::Conflict);
    let next = store
        .cas_update(name, Some(1), Some("req-new"), |value| {
            Ok(json!({"count": value["count"].as_u64().unwrap() + 1}))
        })
        .unwrap();
    assert_eq!(next.rev, 2);
    assert_eq!(next.payload, json!({"count": 2}));
}
