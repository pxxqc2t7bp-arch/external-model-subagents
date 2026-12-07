#![cfg(unix)]

use ext_models_mcp::stream::next_call_id;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(next_call_id());
        fs::create_dir_all(root.join("repo")).unwrap();
        let script = root.join("worker.sh");
        fs::write(&script, r#"set -eu
dir=$(dirname "$0")
printf '%s\n' "$1" >> "$dir/trace"
cat > "$dir/$1.prompt"
case "$1" in
    broken) echo execution-error; exit 7;;
    writer) echo patch-only-marker > forbidden.txt;;
    big) awk 'BEGIN {for(i=0;i<5000;i++) printf "界"; print "END-OF-BODY"}';;
    wait) touch "$dir/ready"; while [ ! -f "$dir/release" ]; do sleep .01; done;;
    b|c) if [ -f "$dir/barrier" ]; then touch "$dir/$1.started"; while [ ! -f "$dir/b.started" ] || [ ! -f "$dir/c.started" ]; do sleep .01; done; fi;;
esac
printf 'reply-%s\n' "$1"
"#).unwrap();
        let names = ["a", "b", "c", "d", "writer", "big", "wait", "broken"];
        let harnesses: Vec<_> = names.iter().map(|name| json!({"id":name,"binary":"/bin/sh","args":[script,name],"prompt_via_stdin":true})).collect();
        fs::write(
            root.join("config.json"),
            json!({"harnesses":harnesses}).to_string(),
        )
        .unwrap();
        Self(root)
    }

    fn cmd(&self, nodes: Value) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
        cmd.current_dir(self.0.join("repo"))
            .env("EXT_MODELS_MAX_DEPTH", "1")
            .env(
                "EXT_MODELS_VERIFY_PROFILES_FILE",
                self.0.join("profiles.json"),
            )
            .env("EXT_MODELS_HARNESSES_FILE", self.0.join("config.json"))
            .env("EXT_MODELS_MAX_JOBS", "2")
            .env("EXT_MODELS_USAGE_FILE", "off")
            .args([
                "run",
                "-q",
                "--rules",
                "off",
                "--timeout-ms",
                "7000",
                "--swarm",
                &json!({"type":"dag","nodes":nodes}).to_string(),
                "test task",
            ]);
        cmd
    }

    fn run(&self, nodes: Value, success: bool) -> String {
        let out = self.cmd(nodes).output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn diamond_fan_in_runs_once_after_both_parents() {
    let f = Fixture::new();
    fs::write(f.0.join("barrier"), "").unwrap();
    f.run(json!([
        {"id":"d","agent":{"harness":"d","role":"reviewer"},"input_template":"Review {task}: {context.c}","depends_on":["b","c"]},
        {"id":"b","harness":"b","depends_on":["a"]}, {"id":"c","harness":"c","depends_on":["a"]}, {"id":"a","harness":"a"}
    ]), true);
    let trace = f.read("trace");
    assert!(
        matches!(trace.as_str(), "a\nb\nc\nd\n" | "a\nc\nb\nd\n"),
        "{trace}"
    );
    let prompt = f.read("d.prompt");
    for needle in [
        "You are reviewer",
        "Review test task",
        "reply-b",
        "reply-c",
        "diff_stat=",
    ] {
        assert!(prompt.contains(needle), "{prompt}");
    }
    assert_eq!(prompt.matches("call_id=").count(), 2);
    assert!(!prompt.contains("reply-a"));
}

#[test]
fn eight_ready_nodes_dispatch_in_input_order_at_limit_one() {
    let fixture = Fixture::new();
    let names = ["d", "b", "a", "c", "a", "c", "d", "b"];
    let nodes = names
        .iter()
        .enumerate()
        .map(|(index, name)| json!({"id":format!("n{index}"),"harness":name}))
        .collect::<Vec<_>>();
    let out = fixture
        .cmd(json!(nodes))
        .env("EXT_MODELS_MAX_JOBS", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(fixture.read("trace").lines().collect::<Vec<_>>(), names);
}

#[test]
fn bad_graphs_are_rejected_before_any_worker_starts() {
    let f = Fixture::new();
    let oversized: Vec<_> = (0..9)
        .map(|i| json!({"id":i.to_string(),"harness":"a"}))
        .collect();
    for (mut nodes, reason) in [
        (json!([]), "1..=8"),
        (json!(oversized), "1..=8"),
        (
            json!([{"id":"a","depends_on":["b"]},{"id":"b","depends_on":["a"]}]),
            "cycle",
        ),
        (json!([{"id":"a","depends_on":["a"]}]), "self"),
        (json!([{"id":"a","depends_on":["missing"]}]), "unknown"),
        (json!([{"id":"a"},{"id":"a"}]), "duplicate"),
        (json!([{"id":"A"}]), "[a-z0-9_-]"),
        (json!([{"id":"a","depends_on":"b"}]), "array"),
        (json!([{"id":"a","output_validation":false}]), "array"),
    ] {
        if nodes.as_array().unwrap().len() < 8 && !nodes.as_array().unwrap().is_empty() {
            nodes
                .as_array_mut()
                .unwrap()
                .insert(0, json!({"id":"ready","harness":"a"}));
        }
        for node in nodes.as_array_mut().unwrap() {
            node["harness"] = "a".into();
        }
        let report = f.run(nodes, false);
        assert!(report.contains(reason), "{report}");
        assert!(!f.0.join("trace").exists());
    }
}

#[test]
fn execution_and_validation_failures_prune_only_descendants() {
    let f = Fixture::new();
    for (parent, reason) in [
        (json!({"id":"root","harness":"broken"}), "execution=failed"),
        (
            json!({"id":"root","harness":"a","output_validation":["json_valid"]}),
            "output_validation failed",
        ),
    ] {
        let report = f.run(json!([{"id":"c","harness":"c","depends_on":["b"]},{"id":"b","harness":"b","depends_on":["root"]},parent,{"id":"d","harness":"d"}]), false);
        for needle in [
            "b: pruned",
            "c: pruned",
            "upstream root:",
            reason,
            "d: done",
        ] {
            assert!(report.contains(needle), "{report}");
        }
        assert!(!f.0.join("b.prompt").exists() && !f.0.join("c.prompt").exists());
    }
}

#[test]
fn delivery_gate_blocks_only_its_branch_and_never_injects_a_patch() {
    let f = Fixture::new();
    let repo = f.0.join("repo");
    assert!(Command::new("git")
        .current_dir(&repo)
        .args(["init", "-q"])
        .status()
        .unwrap()
        .success());
    let mut git = Command::new("git")
        .current_dir(&repo)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    git.stdin
        .take()
        .unwrap()
        .write_all(b"commit HEAD\ncommitter Test <test@invalid> 1 +0000\ndata 4\nseed\n\n")
        .unwrap();
    assert!(git.wait().unwrap().success());
    fs::write(
        f.0.join("profiles.json"),
        json!({"unavailable":{"argv":["/no/such/verifier"],"allowed_repo_roots":[repo]}})
            .to_string(),
    )
    .unwrap();
    let report = f.run(
        json!([{"id":"root","harness":"writer","mode":"write","verify_profile":"unavailable"},
        {"id":"b","harness":"b","depends_on":["root"]},{"id":"d","harness":"d"}]),
        false,
    );
    assert!(
        report.contains("delivery_state=inconclusive")
            && report.contains("b: pruned")
            && report.contains("d: done"),
        "{report}"
    );
    for (allowed, passed) in [("src", false), ("forbidden.txt", true)] {
        let report = f.run(json!([{ "id":"root", "harness":"writer", "mode":"write", "worktree":true,"allowed_paths":[allowed] },
            {"id":"b","depends_on":["root"],"harness":"b"},{"id":"d","harness":"d"}]), passed);
        assert!(
            report.contains("d: done") && !repo.join("forbidden.txt").exists(),
            "{report}"
        );
        if passed {
            let prompt = f.read("b.prompt");
            assert!(
                prompt.contains("delivery_state=passed")
                    && prompt.contains("diff_stat=1 file changed")
                    && !prompt.contains("patch-only-marker"),
                "{prompt}"
            );
        } else {
            assert!(
                report.contains("b: pruned") && report.contains("delivery_state=rejected"),
                "{report}"
            );
            assert!(!f.0.join("b.prompt").exists());
        }
    }
}

#[test]
fn large_multibyte_reply_is_bounded_per_edge() {
    let f = Fixture::new();
    f.run(json!([{"id":"big","harness":"big"},{"id":"d","harness":"d","prompt":"{task} {prev_output} {context.big} {context.big}","depends_on":["big"]}]), true);
    let prompt = f.read("d.prompt");
    assert!(prompt.contains("not been automatically merged"));
    assert!(!prompt.contains("END-OF-BODY"));
    assert_eq!(prompt.matches('界').count(), 1024 / 3);
    assert!(prompt.len() < 2048, "{} bytes", prompt.len());
}

#[test]
fn cancellation_at_parent_exit_never_starts_child() {
    let f = Fixture::new();
    let mut child = f
        .cmd(json!([{"id":"wait","harness":"wait"},{"id":"d","harness":"d","depends_on":["wait"]}]))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.0.join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "parent did not reach exit barrier"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    fs::write(f.0.join("release"), "").unwrap();
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "DAG did not drain on cancellation"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("d: pruned"));
    assert_eq!(f.read("trace"), "wait\n");
}
