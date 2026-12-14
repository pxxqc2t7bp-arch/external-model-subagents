#![cfg(unix)]

use ext_models_mcp::{stream, ui_server};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Repo {
    home: PathBuf,
    root: PathBuf,
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

impl Repo {
    fn new(tag: &str, script: &str) -> Self {
        let home = PathBuf::from(format!("/tmp/p1-{}-{tag}", std::process::id()));
        let root = home.join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/old"), "original\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "fixture"]);
        git(&root, &["config", "user.email", "fixture@localhost"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        let repo = Self { home, root };
        repo.worker(script);
        repo
    }
    fn worker(&self, script: &str) {
        fs::write(self.home.join("workers"), json!({"harnesses":[{"id":"worker","binary":"/bin/sh","args":["-ec",format!("{script}\ncat >/dev/null\nprintf '%s\\n' '{{\"reply\":\"ok\"}}'")],"json_result_field":"reply"}]}).to_string()).unwrap();
    }
    fn profile(&self, spec: Value) {
        fs::write(
            self.home.join("profiles"),
            json!({"profiles":{"check":spec}}).to_string(),
        )
        .unwrap();
    }
    fn command(&self, flags: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
        cmd.current_dir(&self.root)
            .env("HOME", &self.home)
            .env("TMPDIR", &self.home)
            .env("EXT_MODELS_HARNESSES_FILE", self.home.join("workers"))
            .env(
                "EXT_MODELS_VERIFY_PROFILES_FILE",
                self.home.join("profiles"),
            )
            .env("EXT_MODELS_USAGE_FILE", "off")
            .env_remove("EXT_MODELS_NESTED_DEPTH")
            .env("ANTIGRAVITY_DELIVERY_TEST", "private")
            .args(["run", "-q", "-H", "worker"])
            .args(flags)
            .arg("task");
        cmd
    }
    fn run(&self, flags: &[&str], success: bool) -> String {
        let out = self.command(flags).output().unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
    fn artifact(&self, id: &str, suffix: &str) -> PathBuf {
        self.home.join("ext-models").join(format!("{id}.{suffix}"))
    }
    fn receipt(&self, stdout: &str) -> Value {
        let id = stdout
            .split_once("[id=")
            .unwrap_or_else(|| panic!("{stdout}"))
            .1
            .split_whitespace()
            .next()
            .unwrap();
        let load = |suffix| fs::read(self.artifact(id, suffix)).unwrap();
        let manifest: Value = serde_json::from_slice(&load("patch.json")).unwrap();
        assert_eq!(manifest["call_id"], id);
        let event: Value = serde_json::from_slice(
            load("events.jsonl")
                .trim_ascii_end()
                .rsplit(|&b| b == b'\n')
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(event["delivery_state"], manifest["delivery_state"]);
        let snapshot: Value = fs::read_dir(self.home.join("ext-models"))
            .unwrap()
            .filter_map(|f| {
                let path = f.unwrap().path();
                if !path.to_str().unwrap().ends_with("-s0.json") {
                    return None;
                }
                let slot: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                (slot["call_id"] == id).then_some(slot)
            })
            .next()
            .unwrap();
        assert_eq!(snapshot["delivery_state"], manifest["delivery_state"]);
        assert_eq!(snapshot["execution_state"], event["execution_state"]);
        manifest
    }
}
impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn dirty_baseline_committed_binary_and_cross_scope_rename() {
    let repo = Repo::new("rename", "test \"$(cat src/old)\" = unstaged; test -f untracked; git mv src/old outside; printf '\\000\\001\\377' > src/bin; printf 'worker\\n' > 'src/tab\tand\nnewline'; git add -A; git commit -qm worker");
    let old = repo.root.join("src/old");
    fs::write(&old, "staged\n").unwrap();
    git(&repo.root, &["add", "src/old"]);
    fs::write(&old, "unstaged\n").unwrap();
    fs::write(repo.root.join("untracked"), "local").unwrap();
    let index = fs::read(repo.root.join(".git/index")).unwrap();
    let head = git(&repo.root, &["rev-parse", "HEAD"]);
    repo.profile(json!({"allowed_repo_roots":[repo.root],"argv":["/usr/bin/true"]}));
    for (mode, state) in [("enforce", "rejected"), ("warn", "passed")] {
        let stdout = repo.run(
            &[
                "-w",
                "--allowed-paths",
                r#"["src/"]"#,
                "--scope-mode",
                mode,
                "--verify-profile",
                "check",
            ],
            mode == "warn",
        );
        assert!(
            stdout.contains(&format!("execution=completed | delivery={state}"))
                && stdout.contains("scope warning"),
            "{stdout}"
        );
        let m = repo.receipt(&stdout);
        assert_eq!(
            m["changed_files"],
            json!(["outside", "src/bin", "src/old", "src/tab\tand\nnewline"])
        );
        assert_eq!(m["out_of_scope_files"], json!(["outside"]));
        assert_eq!(m["delivery_state"], state);
        assert_eq!(
            m["verify"]["status"],
            if mode == "warn" { "passed" } else { "skipped" }
        );
        assert_ne!(m["baseline_tree"], m["result_tree"]);
        let id = m["call_id"].as_str().unwrap();
        let patch = repo.artifact(id, "patch");
        for file in [&patch, &repo.artifact(id, "patch.json")] {
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let data = fs::read_to_string(&patch).unwrap();
        assert!(data.contains("GIT binary patch"));
        assert!(!data.contains("untracked"));
        let sha = Command::new("shasum")
            .args(["-a", "256"])
            .arg(&patch)
            .output()
            .unwrap();
        assert!(sha.status.success());
        assert_eq!(
            m["patch_sha256"],
            std::str::from_utf8(&sha.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
        );
        assert_eq!(fs::read(repo.root.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(&old).unwrap(), b"unstaged\n");
        assert_eq!(fs::read(repo.root.join("untracked")).unwrap(), b"local");
        for file in ["outside", "src/bin", "src/tab\tand\nnewline"] {
            assert!(!repo.root.join(file).exists());
        }
        assert_eq!(git(&repo.root, &["rev-parse", "HEAD"]), head);
    }
}

#[test]
fn empty_patch_and_truncated_inventory() {
    let repo = Repo::new("names", ":");
    let empty = repo.receipt(&repo.run(&["-w", "--allowed-paths", "[]"], true));
    assert_eq!(empty["delivery_state"], "passed");
    assert_eq!(empty["changed_files"], json!([]));
    assert_eq!(empty["baseline_tree"], empty["result_tree"]);
    assert_eq!(
        empty["patch_sha256"],
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    repo.worker(
        "n=0; while [ $n -lt 360 ]; do touch \"src/$(printf '%0200d' $n)\"; n=$((n+1)); done",
    );
    let m = repo.receipt(&repo.run(&["-w", "--allowed-paths", r#"["src"]"#], false));
    assert_eq!(m["delivery_state"], "inconclusive");
    assert!(m["changed_files"].as_array().unwrap().len() < 360);
}

#[test]
fn invalid_requests_never_spawn_workers() {
    let repo = Repo::new("invalid", "touch \"$HOME/spawned\"");
    repo.profile(json!({"allowed_repo_roots":[repo.root.join("src")],"argv":["/usr/bin/true"]}));
    for flags in [
        vec!["--allowed-paths", "[]"],
        vec!["--verify-profile", "check"],
        vec!["-w", "--verify-profile", "check"],
        vec![
            "-w",
            "--targets",
            r#"[{"harness":"worker"},{"verify_profile":"check"}]"#,
        ],
        vec!["-w", "--scope-mode", "loose"],
    ] {
        repo.run(&flags, false);
    }
    for bad in ["..", "src/../escape", "/absolute", "", "a\0b"] {
        repo.run(&["-w", "--allowed-paths", &json!([bad]).to_string()], false);
    }
    for spec in [
        json!({"argv":[]}),
        json!({"argv":["true"],"timeout_ms":600001}),
        json!({"argv":["true"],"env":{"BAD":123}}),
    ] {
        let mut spec = spec;
        spec["allowed_repo_roots"] = json!([repo.root]);
        repo.profile(spec);
        repo.run(&["-w", "--verify-profile", "check"], false);
    }
    repo.profile(json!({"allowed_repo_roots":[repo.root],"argv":["true"]}));
    fs::rename(repo.home.join("profiles"), repo.root.join("profiles")).unwrap();
    std::os::unix::fs::symlink(repo.root.join("profiles"), repo.home.join("profiles")).unwrap();
    repo.run(&["-w", "--verify-profile", "check"], false);
    assert!(!repo.home.join("spawned").exists());
}

#[test]
fn fixed_verifier_argv_env_tail_and_failure_modes() {
    let repo = Repo::new("verifier", "echo worker > src/edit");
    let literal = "$(touch injected); *";
    let pass = r#"test "$1" = '$(touch injected); *'; test -z "${ANTIGRAVITY_DELIVERY_TEST+x}"; test "$EXT_MODELS_NESTED_DEPTH" = 1; n=0; while [ $n -lt 240 ]; do printf '%s' "$VERIFY_API_KEY" >&2; n=$((n+1)); done"#;
    for (script, state, status, code) in [
        (pass, "passed", "passed", Some(0)),
        ("exit 23", "rejected", "failed", Some(23)),
        ("exec sleep 10", "inconclusive", "timeout", None),
        ("sleep 10 &", "inconclusive", "output_still_open", Some(0)),
        (
            "echo verifier > src/edit",
            "inconclusive",
            "passed",
            Some(0),
        ),
    ] {
        repo.profile(json!({"argv":["/bin/sh","-ec",script,"checker",literal],"allowed_repo_roots":[repo.root],"timeout_ms":if status=="timeout" {100} else {5000},"env":{"VERIFY_API_KEY":"private-fixture-secret"}}));
        let m = repo.receipt(&repo.run(&["-w", "--verify-profile", "check"], state == "passed"));
        let verify = &m["verify"];
        assert_eq!(m["delivery_state"], state);
        assert_eq!(verify["status"], status);
        assert_eq!(verify["exit_code"], json!(code));
        assert!(verify["duration_ms"].is_u64());
        assert_eq!(
            verify["verifier_mutated_tree"],
            script.contains("echo verifier")
        );
        let tail = verify["output_tail"].as_str().unwrap();
        assert!(tail.len() <= 4096 && !tail.contains("fixture-secret"));
        if script == pass {
            assert!(tail.contains("[redacted]"));
        }
        let patch =
            fs::read_to_string(repo.artifact(m["call_id"].as_str().unwrap(), "patch")).unwrap();
        assert!(patch.contains("+worker") && !patch.contains("+verifier"));
    }
}

#[test]
fn cancellation_during_verification_is_not_a_pass() {
    let repo = Repo::new("cancel", ":");
    repo.profile(json!({"allowed_repo_roots":[repo.root],"argv":["/bin/sh","-ec","touch \"$HOME/ready\"; exec sleep 15"]}));
    let child = repo
        .command(&["-w", "--verify-profile", "check"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !repo.home.join("ready").exists() {
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let Output { stdout, status, .. } = child.wait_with_output().unwrap();
    assert!(!status.success());
    let m = repo.receipt(std::str::from_utf8(&stdout).unwrap());
    assert_eq!(m["verify"]["status"], "cancelled");
    assert_eq!(m["delivery_state"], "inconclusive");
}

#[test]
fn cli_handoff_only_delivers_diff_when_requested() {
    let repo = Repo::new("cli-handoff", "echo phase1-handoff-marker > src/new");
    let manifest = repo.receipt(&repo.run(&["-w", "--allowed-paths", r#"["src"]"#], true));
    let id = manifest["call_id"].as_str().unwrap();
    repo.worker(r#"cat > "$HOME/prompt""#);
    for include in [false, true] {
        let mut flags = vec!["--handoff", id];
        if include {
            flags.push("--handoff-include-patch");
        }
        repo.run(&flags, true);
        let prompt = fs::read_to_string(repo.home.join("prompt")).unwrap();
        assert!(prompt.contains(&format!("{id}.patch")) && prompt.contains("1 file changed"));
        assert_eq!(prompt.contains("+phase1-handoff-marker"), include);
    }
}

#[test]
fn handoff_and_sidecar_limit_patch_disclosure() {
    let id = stream::next_call_id();
    let data = "+worker-line\n".repeat(25000);
    let patch = stream::write_artifact_bytes(&format!("{id}.patch"), data.as_bytes()).unwrap();
    let manifest=stream::write_artifact_bytes(&format!("{id}.patch.json"),br#"{"delivery_state":"rejected","diff_stat":"1 file changed","out_of_scope_files":["outside"]}"#).unwrap();
    let head = stream::read_handoff(&id, 300, false).unwrap();
    assert!(
        head.contains("rejected")
            && head.contains("1 file changed")
            && head.contains(patch.to_str().unwrap())
            && !head.contains("+worker-line")
    );
    let with_diff = stream::read_handoff(&id, 300, true).unwrap();
    assert!(with_diff.contains("+worker-line") && with_diff.len() <= 300);
    let server = ui_server::bind(0).unwrap();
    let addr = server.local_addr().unwrap();
    thread::spawn(move || server.serve().unwrap());
    for (origin, status) in [
        (format!("http://{addr}"), 200),
        ("https://other.example".into(), 403),
    ] {
        let mut conn = TcpStream::connect(addr).unwrap();
        write!(conn,"GET /api/runs/{id}/diff HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nConnection: close\r\n\r\n").unwrap();
        let mut raw = String::new();
        conn.read_to_string(&mut raw).unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status}")),
            "{headers}"
        );
        if status == 200 {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["truncated"], true);
            assert_eq!(v["diff"].as_str().unwrap().len(), 256 * 1024);
            assert_eq!(v["manifest"]["out_of_scope_count"], 1);
        }
    }
    fs::remove_file(patch).unwrap();
    fs::remove_file(manifest).unwrap();
}
