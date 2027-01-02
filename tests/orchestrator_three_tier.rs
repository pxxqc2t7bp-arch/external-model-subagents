#![cfg(unix)]

use ext_models_mcp::stream::next_call_id;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

// The planner reads plain stdin. Claude receives one JSON request per turn.
const WORKER: &str = r#"#!/bin/sh
set -eu
dir=$(dirname "$0")
scenario=$(cat "$dir/scenario")
if [ "$1" = planner ]; then
  if [ -f "$dir/plan.prompt" ]; then
    echo replan >> "$dir/trace"
    cat > "$dir/replan.prompt"
    if [ "$scenario" = friction ]; then
      echo 'ORCHESTRATOR_DIRECT_ANSWER: Just update the schema.'
      exit 0
    fi
    echo 'ORCHESTRATOR_PLAN: {"summary":"repair helper","steps":["define helper fn"],"allowed_paths":["src"]}'
    exit 0
  fi
  echo plan >> "$dir/trace"
  cat > "$dir/plan.prompt"
  case "$scenario" in
    timeout) sleep "$(cat "$dir/delay")"; echo 'ORCHESTRATOR_PLAN: {"steps":["edit src"]}' ;;
    long)
      awk 'BEGIN {
        printf "ORCHESTRATOR_PLAN: {\"steps\":[\"start "
        for (i=0; i<10000; i++) printf "界"
        print "hidden step tail\"],\"allowed_paths\":[\"src\"]}"
      }' ;;
    direct) echo 'ORCHESTRATOR_DIRECT_ANSWER: Pure architecture answer.' ;;
    expand) echo 'ORCHESTRATOR_PLAN: {"summary":"expand","steps":["edit scripts"],"allowed_paths":["src","scripts"]}' ;;
    *) echo 'ORCHESTRATOR_PLAN: {"summary":"edit src","steps":["update src/lib.rs"],"allowed_paths":["src"],"replan_triggers":["test failure"]}' ;;
  esac
  exit 0
fi
IFS= read -r request
case "$request" in
  *'fetch dom'*)
    echo leaf >> "$dir/trace"
    pwd -P > "$dir/leaf.cwd"
    if [ "$scenario" = rounds ]; then
      echo '{"type":"result","result":"LEAF_SUMMARY: done","usage":{"input_tokens":11,"output_tokens":7}}'
      exit 0
    fi
    awk 'BEGIN {
      printf "{\"type\":\"result\",\"result\":\""
      for (i=0; i<7000; i++) printf "<div>junk</div>"
      print "\\nLEAF_SUMMARY: button selector is #submit\"}"
    }'
    exit 0 ;;
esac
echo executor >> "$dir/trace"
pwd -P > "$dir/executor.cwd"
echo 'pub fn helper() {}' > src/lib.rs
case "$scenario" in
  friction|long)
    if [ ! -f "$dir/replan.prompt" ]; then
      echo '{"type":"result","result":"ORCHESTRATOR_STATUS: FRICTION: need schema update"}'
      exit 0
    fi ;;
  missing) echo '{"type":"result","result":"Still working"}'; exit 0 ;;
  blocked) echo '{"type":"result","result":"ORCHESTRATOR_STATUS: BLOCKED: missing credentials"}'; exit 0 ;;
  timeout) sleep "$(cat "$dir/delay")" ;;
  cancel) sleep 12 ;;
  rounds)
    if ! "$EXT_MODELS_CHILD_BIN" delegate 'fetch dom' > "$dir/reply"; then
      echo '{"type":"result","result":"ORCHESTRATOR_STATUS: BLOCKED: delegate failed","usage":{"input_tokens":3,"output_tokens":2}}'
      exit 0
    fi
    grep -Fxq done "$dir/reply"
    if [ ! -f "$dir/replan.prompt" ]; then
      echo '{"type":"result","result":"ORCHESTRATOR_STATUS: FRICTION: retry","usage":{"input_tokens":3,"output_tokens":2}}'
      exit 0
    fi ;;
  carry)
    if [ ! -f "$dir/replan.prompt" ]; then
      echo 'pub fn first() {}' > src/part1.rs
      awk 'BEGIN {
        printf "{\"type\":\"result\",\"result\":\""
        for (i=0; i<4096; i++) printf "RAW_DIAGNOSTIC_"
        print "\\nORCHESTRATOR_STATUS: FRICTION: add second part\"}"
      }'
      exit 0
    fi
    printf '%s\n' "$request" > "$dir/revised.prompt"
    grep -Fxq 'pub fn first() {}' src/part1.rs
    echo 'pub fn second() {}' > src/part2.rs ;;
  dom)
    "$EXT_MODELS_CHILD_BIN" delegate 'fetch dom' > "$dir/reply"
    grep -Fxq 'button selector is #submit' "$dir/reply" ;;
  recover|exhaust)
    if [ "$scenario" = exhaust ] || [ ! -f "$dir/replan.prompt" ]; then
      echo 'pub fn broken() { helper(); }' > src/lib.rs
      awk 'BEGIN {
        printf "{\"type\":\"result\",\"result\":\"compiler diagnostics:\\n"
        for (i=0; i<5000; i++) {
          if (i==2500) printf "PRIVATE_BUILD_MIDDLE"
          printf "unresolved helper at line %d\\n", i
        }
        print "ORCHESTRATOR_STATUS: FRICTION: missing helper fn\"}"
      }'
      exit 0
    fi
    printf '%s\n' "$request" > "$dir/revised.prompt" ;;
  outside) echo forbidden > README.md ;;
esac
echo '{"type":"result","result":"ORCHESTRATOR_STATUS: COMPLETED","usage":{"input_tokens":3,"output_tokens":2}}'
"#;

const VERIFY: &str = r#"#!/bin/sh
set -eu
echo verify >> "$1"
if ! grep -Fxq 'pub fn helper() {}' src/lib.rs; then
  echo 'check failed: helper absent' >&2
  exit 1
fi
"#;

struct Fixture(PathBuf);

impl Fixture {
    fn new(scenario: &str) -> Self {
        let dir = std::env::temp_dir().join(next_call_id());
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
        fs::write(dir.join("scenario"), scenario).unwrap();
        let worker = dir.join("claude");
        fs::write(&worker, WORKER).unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("verify.sh"), VERIFY).unwrap();
        let profiles = json!({"profiles":{"check":{
            "allowed_repo_roots":[repo], "argv":["/bin/sh",dir.join("verify.sh"),dir.join("trace")]
        }}});
        fs::write(dir.join("verify-profiles.json"), profiles.to_string()).unwrap();
        let config = json!({"harnesses":[{
            "id":"architect", "binary":"/bin/sh", "args":[worker,"planner"], "prompt_via_stdin":true
        }]});
        fs::write(dir.join("config.json"), config.to_string()).unwrap();
        let fixture = Self(dir);
        fixture.git(&["init", "-q"]);
        fixture.git(&["add", "src/lib.rs"]);
        fixture.git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-qm",
            "seed",
        ]);
        fixture
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(self.0.join("repo"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    fn swarm(&self, max_replans: usize) -> Value {
        let mut swarm = json!({
            "type":"orchestrator", "planner":{"harness":"architect"},
            "executor":{"harness":"claude"}, "max_replans":max_replans,
            "scope_mode":"enforce", "verify_profile":"check"
        });
        let scenario = self.read("scenario");
        if scenario == "dom" {
            swarm["leaf"] = json!({"route":["claude"],"mcps":["chrome-devtools"]});
        } else if scenario == "rounds" {
            swarm["leaf"] = json!({"route":["claude"]});
        } else if scenario == "carry" {
            swarm["carry_patch"] = json!(true);
        }
        // Only the planner excludes README.md in the out-of-scope write case.
        swarm["allowed_paths"] = if scenario == "outside" {
            json!(["src", "README.md"])
        } else {
            json!(["src"])
        };
        swarm
    }

    fn binary(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
        cmd.current_dir(self.0.join("repo"))
            .env("HOME", &self.0)
            .env("TMPDIR", &self.0)
            .env("CLAUDE_BIN", self.0.join("claude"))
            .env("EXT_MODELS_HARNESSES_FILE", self.0.join("config.json"))
            .env(
                "EXT_MODELS_VERIFY_PROFILES_FILE",
                self.0.join("verify-profiles.json"),
            )
            .env("EXT_MODELS_USAGE_FILE", "off")
            .env("EXT_MODELS_MONITOR", "off")
            .env_remove("EXT_MODELS_NESTED_DEPTH")
            .env("EXT_MODELS_MAX_DEPTH", "2");
        cmd
    }

    fn command(&self, max_replans: usize) -> Command {
        self.command_with_timeout(max_replans, "15000")
    }

    fn command_with_timeout(&self, max_replans: usize, timeout_ms: &str) -> Command {
        let mut cmd = self.binary();
        cmd.args([
            "run",
            "-q",
            "-w",
            "--rules",
            "off",
            "--timeout-ms",
            timeout_ms,
            "--swarm",
            &self.swarm(max_replans).to_string(),
        ]);
        cmd
    }

    fn run(&self, cmd: &mut Command, success: bool, trace: &str) -> String {
        let out = cmd.arg("test task").output().unwrap();
        let report = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.code().is_some());
        assert_eq!(
            out.status.success(),
            success,
            "{report}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(report.contains("[swarm=orchestrator]"), "{report}");
        assert_eq!(self.read("trace"), trace, "{report}");
        assert_eq!(self.read("repo/src/lib.rs"), "pub fn original() {}\n");
        assert!(!self.0.join("repo/README.md").exists());
        report
    }

    fn dispatch(&self, cmd: &mut Command, starts: usize, cancel: bool) -> (bool, String) {
        let mut child = cmd
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"dispatch", "_meta":{"progressToken":"test-progress"},
            "arguments":{"mode":"write","capabilities":"code","background":false,
                "swarm":self.swarm(1),"prompt":"test task","cwd":self.0.join("repo"),
                "project_rules":"off","timeout_ms":15000,"budget":{"max_starts":starts}}
        }});
        writeln!(input, "{request}").unwrap();
        let mut result = None;
        let mut stopped = !cancel;
        let mut sent = None;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if msg["id"] == 1 {
                result = Some(msg);
                if sent.is_none() {
                    break;
                }
            } else if msg["id"] == 2 {
                assert_eq!(
                    msg["result"]["structuredContent"]["cancellation_requested"], true,
                    "{msg}"
                );
                stopped = true;
            } else if cancel
                && sent.is_none()
                && msg["method"] == "notifications/progress"
                && self.0.join("executor.cwd").exists()
            {
                let params = &msg["params"];
                assert_eq!(params["progressToken"], "test-progress");
                assert_eq!(params["progressStatus"], "swarm_orchestrator");
                let cwd = self.read("executor.cwd");
                let id = cwd.trim().rsplit_once("/wt-").unwrap().1;
                let stop = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"manage_run","arguments":{"action":"cancel","call_id":id}
                }});
                sent = Some(Instant::now());
                writeln!(input, "{stop}").unwrap();
            }
            if result.is_some() && stopped {
                break;
            }
        }
        drop(input);
        assert!(child.wait().unwrap().success());
        let msg = result.unwrap();
        if cancel {
            assert!(stopped, "no cancellation after progress: {msg}");
            assert!(sent.unwrap().elapsed() < Duration::from_secs(5));
        }
        let report = msg["result"]["content"][0]["text"].as_str().unwrap();
        (
            msg["result"]["isError"].as_bool().unwrap(),
            report.to_owned(),
        )
    }

    fn check_patch(&self, report: &str) -> String {
        let last = report.rsplit_once("[1. pointers]").unwrap().1;
        for field in [
            "execution=completed | delivery=passed",
            "verify_exit=0",
            "[4. status] COMPLETED",
        ] {
            assert!(last.contains(field), "{report}");
        }
        let patch = last
            .split_once(" | patch=")
            .unwrap()
            .1
            .split_once(" | ")
            .unwrap()
            .0;
        assert!(patch.ends_with(".patch"), "{patch}");
        let diff = fs::read_to_string(patch).unwrap();
        assert!(diff.contains("+pub fn helper() {}"), "{diff}");
        self.git(&["apply", "--check", patch]);
        diff
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn orchestrator_direct_answer_skips_executor() {
    let f = Fixture::new("direct");
    let report = f.run(&mut f.command(1), true, "plan\n");
    assert!(report.contains("Pure architecture answer."), "{report}");
}

#[test]
fn direct_answer_with_cli_allowed_paths() {
    let f = Fixture::new("direct");
    let mut cmd = f.command(1);
    cmd.args(["--allowed-paths", r#"["src"]"#]);
    let report = f.run(&mut cmd, true, "plan\n");
    assert!(report.contains("Pure architecture answer."), "{report}");
}

fn run_dom(capped: bool) {
    let f = Fixture::new("dom");
    let mut cmd = f.command(0);
    if capped {
        cmd.env("EXT_MODELS_MAX_HEAP_MB", "4");
    }
    let report = f.run(&mut cmd, true, "plan\nexecutor\nleaf\nverify\n");
    assert_eq!(f.read("executor.cwd"), f.read("leaf.cwd"));
    assert_ne!(
        Path::new(f.read("executor.cwd").trim()),
        f.0.join("repo").canonicalize().unwrap()
    );
    let reply = f.read("reply");
    assert!(reply.len() < 1024 && !reply.contains("<div>"));
    let (header, body) = reply.split_once('\n').unwrap();
    assert_eq!(body.trim(), "button selector is #submit");
    let path = header
        .split_once(" | artifact=")
        .unwrap()
        .1
        .strip_suffix(']')
        .unwrap();
    assert_eq!(
        fs::read_to_string(path)
            .unwrap()
            .matches("<div>junk</div>")
            .count(),
        7000
    );
    assert!(!report.contains("<div>"));
    f.check_patch(&report);
}

#[test]
fn orchestrator_three_tier_leaf_dom_isolation_and_clean_patch() {
    run_dom(false);
}

#[test]
fn orchestrator_survives_four_megabyte_heap_cap() {
    run_dom(true);
}

const TWO_ATTEMPTS: &str = "plan\nexecutor\nverify\nreplan\nexecutor\nverify\n";

#[test]
fn friction_alone_replans_but_a_direct_answer_cannot_resolve_it() {
    let f = Fixture::new("friction");
    let report = f.run(&mut f.command(1), false, "plan\nexecutor\nverify\nreplan\n");
    assert!(report.contains("verify_exit=0"), "{report}");
    assert!(
        report.contains("[4. status] FRICTION: need schema update"),
        "{report}"
    );
    assert!(report.contains("Just update the schema."), "{report}");
}

#[test]
fn missing_status_fails_even_if_verification_passes() {
    let f = Fixture::new("missing");
    let report = f.run(&mut f.command(0), false, "plan\nexecutor\nverify\n");
    assert!(
        report.contains("execution=completed") && report.contains("verify_exit=0"),
        "{report}"
    );
    assert!(report.contains("[4. status] MISSING_STATUS"), "{report}");
}

#[test]
fn blocked_stops_without_spending_replans() {
    let f = Fixture::new("blocked");
    let report = f.run(&mut f.command(2), false, "plan\nexecutor\nverify\n");
    assert!(
        report.contains("[4. status] BLOCKED: missing credentials"),
        "{report}"
    );
}

#[test]
fn long_plan_leaves_room_for_the_friction_receipt() {
    let f = Fixture::new("long");
    f.run(&mut f.command(1), true, TWO_ATTEMPTS);
    let prompt = f.read("replan.prompt");
    assert!(
        prompt.chars().count() <= 6000,
        "{} chars",
        prompt.chars().count()
    );
    assert!(prompt.contains("start 界") && !prompt.contains("hidden step tail"));
    assert!(prompt.contains("[4. status] FRICTION: need schema update"));
}

#[test]
fn carry_patch_restores_files_without_copying_raw_diagnostics() {
    let f = Fixture::new("carry");
    let report = f.run(&mut f.command(1), true, TWO_ATTEMPTS);
    assert!(report.contains("RAW_DIAGNOSTIC_"), "{report}");
    assert!(!f.read("revised.prompt").contains("RAW_DIAGNOSTIC_"));
    let diff = f.check_patch(&report);
    for (name, addition) in [("part1", "first"), ("part2", "second")] {
        assert!(diff.contains(&format!("+++ b/src/{name}.rs")), "{diff}");
        assert!(
            diff.contains(&format!("+pub fn {addition}() {{}}")),
            "{diff}"
        );
        assert!(!f.0.join(format!("repo/src/{name}.rs")).exists());
    }
}

#[test]
fn orchestrator_progress_and_target_cancellation_stop_before_replanning() {
    let f = Fixture::new("cancel");
    let (failed, report) = f.dispatch(&mut f.binary(), 4, true);
    assert!(failed && report.contains("execution=cancelled"), "{report}");
    assert_eq!(f.read("trace"), "plan\nexecutor\n");
}

fn two_rounds(nodes: usize, starts: usize, rejection: Option<&str>) {
    let f = Fixture::new("rounds");
    let mut cmd = f.binary();
    cmd.env("EXT_MODELS_MAX_JOBS", "1")
        .env("EXT_MODELS_MAX_PROCESSES", "3")
        .env("EXT_MODELS_TREE_NODES", nodes.to_string());
    let (failed, report) = f.dispatch(&mut cmd, starts, false);
    assert_eq!(failed, rejection.is_some(), "{report}");
    let leaf = if failed { "" } else { "leaf\n" };
    assert_eq!(
        f.read("trace"),
        format!("plan\nexecutor\nleaf\nverify\nreplan\nexecutor\n{leaf}verify\n"),
        "{report}"
    );
    if let Some(reason) = rejection {
        let reply = f.read("reply");
        assert!(reply.contains(reason), "{reply}");
    } else {
        f.check_patch(&report);
    }
    let calls = if failed { 5 } else { 6 };
    assert!(
        report.contains(&format!("[swarm_usage: calls={calls} |")),
        "{report}"
    );
    assert!(
        report.contains(&format!("[budget: starts_reserved={calls} |")),
        "{report}"
    );
    // Only the two planner calls use estimates. Each executor reports 5 tokens and each leaf 18.
    let number = |prefix: &str, suffix: &str| -> u64 {
        report
            .split_once(prefix)
            .unwrap()
            .1
            .split_once(suffix)
            .unwrap()
            .0
            .parse()
            .unwrap()
    };
    let tokens = number("used_tokens=", " ");
    let estimated = number("estimated=", " ");
    assert_eq!(tokens, estimated + 2 * 5 + (calls - 4) * 18, "{report}");
    assert!(
        report.contains(&format!("/{tokens}total | est=2]")),
        "{report}"
    );
}

#[test]
fn one_slot_accounts_for_both_leaves_across_replans() {
    two_rounds(4, 6, None);
}

#[test]
fn second_leaf_hits_shared_tree_limit() {
    two_rounds(3, 6, Some("tree node limit"));
}

#[test]
fn second_leaf_hits_request_start_limit() {
    two_rounds(4, 5, Some("budget.max_starts=5 exhausted"));
}

#[test]
fn planner_and_executor_share_one_deadline() {
    let f = Fixture::new("timeout");
    fs::write(f.0.join("delay"), "1.1").unwrap();
    let report = f.run(
        &mut f.command_with_timeout(1, "1800"),
        false,
        "plan\nexecutor\n",
    );
    assert!(report.contains("execution=timeout"), "{report}");
}

#[test]
fn cumulative_timeout_at_five_seconds() {
    let f = Fixture::new("timeout");
    fs::write(f.0.join("delay"), "2.75").unwrap();
    let report = f.run(
        &mut f.command_with_timeout(1, "5000"),
        false,
        "plan\nexecutor\n",
    );
    assert!(report.contains("execution=timeout"), "{report}");
}

#[test]
fn orchestrator_friction_triggers_distilled_replan_and_recovers() {
    run_recovery(false);
}

#[test]
fn large_diagnostics_recover_under_four_megabyte_heap_cap() {
    run_recovery(true);
}

fn run_recovery(capped: bool) {
    let f = Fixture::new("recover");
    let mut cmd = f.command(1);
    if capped {
        cmd.env("EXT_MODELS_MAX_HEAP_MB", "4");
    }
    let report = f.run(&mut cmd, true, TWO_ATTEMPTS);
    let prompt = f.read("replan.prompt");
    assert!(prompt.len() < 8192, "{} bytes", prompt.len());
    assert!(!prompt.contains("PRIVATE_BUILD_MIDDLE"));
    for field in [
        "[1. pointers] call_id=",
        ".patch | artifact=",
        "[2. changes] diff_stat=1 file changed",
        "[3. verification]",
        "verify_exit=1",
        "verify_tail=check failed: helper absent",
        "[4. status] FRICTION: missing helper fn",
        "[5. conclusion] compiler diagnostics:",
    ] {
        assert!(prompt.contains(field), "missing {field} in {prompt}");
    }
    let path = prompt
        .split_once(".patch | artifact=")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    let raw = fs::read_to_string(path).unwrap();
    assert!(raw.len() >= 150 * 1024 && raw.contains("PRIVATE_BUILD_MIDDLE"));
    assert!(f.read("revised.prompt").contains("define helper fn"));
    f.check_patch(&report);
}

#[test]
fn orchestrator_stops_at_max_replans_and_blocks_scope_escalation() {
    let f = Fixture::new("exhaust");
    let report = f.run(&mut f.command(1), false, TWO_ATTEMPTS);
    assert_eq!(report.matches("verify_exit=1").count(), 2, "{report}");

    let f = Fixture::new("expand");
    let report = f.run(&mut f.command(1), false, "plan\n");
    assert!(
        report.contains("'scripts' escapes parent allowed_paths"),
        "{report}"
    );

    let f = Fixture::new("outside");
    let report = f.run(&mut f.command(0), false, "plan\nexecutor\n");
    assert!(report.contains("out_of_scope=1 [README.md]"), "{report}");
    assert!(
        report.contains("execution=completed | delivery=rejected"),
        "{report}"
    );
}
