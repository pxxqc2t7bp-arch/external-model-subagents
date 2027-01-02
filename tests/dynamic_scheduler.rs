#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

#[test]
fn write_worktree_parent_spawns_readonly_ephemeral_leaf_with_mcps() {
    let dom = format!("DOM_START\n{}\nDOM_END", "<div>junk</div>".repeat(7000));
    let body = run_worktree_leaf(true, &dom);
    assert!(
        body.contains("DOM_START") && body.contains("DOM_END"),
        "{body}"
    );
}

#[test]
fn explicit_leaf_summary_replaces_raw_dom_without_extra_mcps() {
    let dom = format!(
        "{}\nLEAF_SUMMARY: selector is #submit",
        "<div>junk</div>".repeat(7000)
    );
    assert_eq!(run_worktree_leaf(false, &dom).trim(), "selector is #submit");
}

#[test]
fn leaf_summary_between_two_large_dom_fragments_survives_delegation() {
    let padding = |tag: &str| tag.repeat((50 * 1024usize).div_ceil(tag.len()));
    let dom = format!(
        "{}\nLEAF_SUMMARY: middle answer 42\n{}",
        padding("<div>before</div>"),
        padding("<div>after</div>"),
    );
    let body = run_worktree_leaf(false, &dom);
    assert_eq!(body.lines().next(), Some("middle answer 42"));
    assert!(!body.contains("<div>before</div>"));
}

// A real parent and child CLI process use the Unix bridge. With a single
// execution slot the parent must park, and the two leaves must serialize.
#[test]
fn one_slot_two_rounds_and_shared_budget() {
    run("nodes", "EXT_MODELS_TREE_NODES", "4", "tree node limit");
}
#[test]
fn completed_usage_stops_later_rounds() {
    run("tokens", "EXT_MODELS_TREE_TOKENS", "1", "tree token limit");
}
#[test]
fn unknown_cost_blocks_further_spending() {
    run("cost", "EXT_MODELS_TREE_USD", "1", "tree cost limit");
}
fn run(label: &str, key: &str, value: &str, reason: &str) {
    let dir = std::env::temp_dir().join(format!("dynamic-{label}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let bin = dir.join("claude");
    fs::write(
        &bin,
        r#"#!/bin/sh
set -eu
IFS= read -r request
if [ -n "${EXT_MODELS_CHILD_CHANNEL:-}" ]; then
  "$EXT_MODELS_CHILD_BIN" delegate --batch first second >round1
  if [ -f allow_second ]; then "$EXT_MODELS_CHILD_BIN" delegate third >round2; fi
  if "$EXT_MODELS_CHILD_BIN" delegate fourth >round3; then exit 17; fi
  grep -q -f reason round3
  echo '{"type":"result","result":"all rounds checked"}'
else
  mkdir exclusive
  sleep 0.15
  echo leaf >> count
  rmdir exclusive
  echo '{"type":"result","result":"leaf done"}'
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("reason"), reason).unwrap();
    if label == "nodes" {
        fs::write(dir.join("allow_second"), "").unwrap();
    }
    let text = dispatch(&dir, &dir, key, value, json!({"mode":"plan"}));
    assert!(text.contains("all rounds checked"), "{text}");
    assert_eq!(
        fs::read_to_string(dir.join("count"))
            .unwrap()
            .lines()
            .count(),
        if label == "nodes" { 3 } else { 2 }
    );
    fs::remove_dir_all(dir).unwrap();
}

fn dispatch(dir: &Path, cwd: &Path, key: &str, value: &str, mut args: Value) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"))
        .current_dir(cwd)
        .arg("mcp")
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("CLAUDE_BIN", dir.join("claude"))
        .env_remove("EXT_MODELS_NESTED_DEPTH")
        .env("EXT_MODELS_USAGE_FILE", "off")
        .env("EXT_MODELS_MAX_JOBS", "1")
        .env("EXT_MODELS_MAX_PROCESSES", "2")
        .env_remove("EXT_MODELS_TREE_TOKENS")
        .env_remove("EXT_MODELS_TREE_USD")
        .env("EXT_MODELS_TREE_NODES", "4")
        .env(key, value)
        .env("EXT_MODELS_MAX_BATCHES", "4")
        .env("EXT_MODELS_MAX_DEPTH", "1")
        .env("EXT_MODELS_MONITOR", "off")
        .env("EXT_MODELS_MCP_UI", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    args.as_object_mut().unwrap().extend(
        json!({
            "capabilities":"code","harness":"claude","delegate_to":["claude"],
            "prompt":"scheduler test","cwd":cwd,"timeout_ms":10000,"background":false
        })
        .as_object()
        .unwrap()
        .to_owned(),
    );
    let req = json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":"dispatch","arguments":args}});
    writeln!(child.stdin.as_mut().unwrap(), "{req}").unwrap();
    let mut text = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut text)
        .unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success(), "{text}");
    let response: Value = serde_json::from_str(&text).unwrap();
    assert_ne!(response["result"]["isError"], true, "{text}");
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{text}"))
        .into()
}

fn run_worktree_leaf(with_mcps: bool, dom: &str) -> String {
    let dir = std::env::temp_dir().join(ext_models_mcp::stream::next_call_id());
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    fs::write(repo.join("seed.txt"), "original\n").unwrap();
    git(&["add", "seed.txt"]);
    git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-qm",
        "seed",
    ]);

    let server = json!({"command":"npx","args":["-y","chrome-devtools-mcp@latest"]});
    fs::write(
        dir.join(".claude.json"),
        json!({"mcpServers":{"chrome-devtools":server}}).to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("result"),
        json!({"type":"result","result":dom}).to_string(),
    )
    .unwrap();
    let bin = dir.join("claude");
    fs::write(
        &bin,
        r#"#!/bin/sh
set -eu
IFS= read -r request
dir=$(dirname "$0")
role=leaf
if [ -n "${EXT_MODELS_CHILD_CHANNEL:-}" ]; then role=parent; fi
printf '%s\n' "$@" > "$dir/$role.args"
while [ "$#" -gt 0 ]; do
  if [ "$1" = --mcp-config ]; then
    shift
    case "$1" in
      '{'*) ;; # Inline definitions are already in the argument list.
      *) cat "$1" >> "$dir/$role.config" ;;
    esac
  fi
  shift
done
pwd -P > "$dir/$role.cwd"
printf '%s\n' "${EXT_MODELS_CHILD_CHANNEL:-}" "${EXT_MODELS_CHILD_BIN:-}" > "$dir/$role.env"
if [ "$role" = parent ]; then
  echo edited > seed.txt
  "$EXT_MODELS_CHILD_BIN" delegate "fetch dom" > "$dir/reply"
  echo '{"type":"result","result":"parent done"}'
else
  test "$(cat seed.txt)" = edited
  cat "$dir/result"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let mut args = json!({"mode":"write","worktree":true});
    if with_mcps {
        args["leaf_mcps"] = json!(["chrome-devtools"]);
    }
    let report = dispatch(&dir, &repo, "EXT_MODELS_TREE_NODES", "4", args);
    assert!(report.contains("parent done"), "{report}");
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(read("repo/seed.txt"), "original\n");
    assert_ne!(
        read("parent.cwd").trim(),
        repo.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(read("parent.cwd"), read("leaf.cwd"));
    assert!(read("parent.env").lines().all(|v| !v.is_empty()));
    assert_eq!(read("leaf.env"), "\n\n");
    let parent = read("parent.args");
    let leaf = read("leaf.args");
    assert!(!parent.contains("chrome-devtools"), "{parent}");
    if dir.join("parent.config").exists() {
        assert!(!read("parent.config").contains("chrome-devtools"));
    }
    assert!(
        leaf.lines().any(|arg| arg == "--no-session-persistence"),
        "{leaf}"
    );
    assert!(!leaf.contains("bypassPermissions"), "{leaf}");
    if with_mcps {
        let config: Value = serde_json::from_str(&read("leaf.config")).unwrap();
        assert_eq!(config["mcpServers"]["chrome-devtools"], server, "{config}");
        assert!(leaf.contains("--permission-mode\ndontAsk\n"), "{leaf}");
        assert!(
            leaf.contains(
                "--tools\nRead,Glob,Grep\n--allowedTools\nRead\nGlob\nGrep\nmcp__chrome-devtools\n"
            ),
            "{leaf}"
        );
    } else {
        assert!(
            leaf.contains("--tools\nRead\n") && !leaf.contains("mcp__"),
            "{leaf}"
        );
    }

    let reply = read("reply");
    assert!(reply.len() < 5 * 1024, "{} bytes", reply.len());
    let (header, body) = reply.split_once('\n').unwrap();
    let (id, path) = header
        .strip_prefix("[leaf_id=")
        .unwrap()
        .strip_suffix(']')
        .unwrap()
        .split_once(" | artifact=")
        .unwrap();
    assert!(!id.is_empty() && path.contains(id), "{header}");
    assert_eq!(fs::read_to_string(path).unwrap().trim(), dom);
    let patch = report
        .split_once("[patch ready: `git apply ")
        .unwrap()
        .1
        .split_once("`]")
        .unwrap()
        .0;
    assert!(patch.ends_with(".patch") && fs::read_to_string(patch).unwrap().contains("+edited"));
    git(&["apply", "--check", patch]);
    fs::remove_dir_all(dir).unwrap();
    body.to_owned()
}
