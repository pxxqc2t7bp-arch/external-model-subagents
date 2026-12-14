#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(contents(&path));
        } else {
            let data = fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            result.insert(path, data);
        }
    }
    result
}

struct Repo {
    home: PathBuf,
    root: PathBuf,
    id: String,
}

impl Repo {
    fn new(script: &str) -> Self {
        let home = std::env::temp_dir().join(ext_models_mcp::stream::next_call_id());
        fs::create_dir(&home).unwrap();
        let root = home.join("test repo");
        fs::create_dir(&root).unwrap();
        let mut repo = Self {
            home,
            root,
            id: String::new(),
        };
        repo.git(&["init", "-q"]);
        // The no-write assertion snapshots .git too. Keep background maintenance
        // from creating and removing a lock during the directory walk.
        repo.git(&["config", "maintenance.auto", "false"]);
        repo.git(&["config", "gc.auto", "0"]);
        repo.git(&["config", "user.name", "Tester"]);
        repo.git(&["config", "user.email", "test@localhost"]);
        fs::write(repo.root.join("target file"), "base\n").unwrap();
        fs::write(repo.root.join("binary"), [0, 1, 2]).unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "base"]);
        let config = repo.home.join("workers.json");
        fs::write(&config, json!({"harnesses":[{"id":"worker","binary":"/bin/sh","args":["-ec",format!("cat >/dev/null; {script}; echo '{{\"reply\":\"ok\"}}'")],"json_result_field":"reply"}]}).to_string()).unwrap();
        let text = success(
            repo.cli()
                .env("EXT_MODELS_HARNESSES_FILE", config)
                .args(["run", "-q", "-w", "-H", "worker", "task"])
                .output()
                .unwrap(),
        );
        repo.id = text
            .split_once("[id=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .into();
        repo
    }
    fn git(&self, args: &[&str]) -> String {
        success(
            Command::new("git")
                .current_dir(&self.root)
                .env("GIT_TRACE2_EVENT", "0")
                .env("HOME", &self.home)
                .args(args)
                .output()
                .unwrap(),
        )
    }
    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ext-models-mcp"));
        cmd.current_dir(&self.root)
            .env("GIT_TRACE2_EVENT", "0")
            .env("HOME", &self.home)
            .env("TMPDIR", &self.home)
            .env("EXT_MODELS_USAGE_FILE", "off")
            .env_remove("EXT_MODELS_NESTED_DEPTH");
        cmd
    }
    fn artifact(&self, suffix: &str) -> PathBuf {
        self.home
            .join("ext-models")
            .join(format!("{}.{suffix}", self.id))
    }
    fn preview(&self, args: &[&str], status: &str) -> Value {
        let before = contents(&self.root);
        let output = self
            .cli()
            .args(["preview", &self.id, "--json"])
            .args(args)
            .output()
            .unwrap();
        let report: Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(report["status"], status, "{report}");
        assert_eq!(
            output.status.code(),
            Some(match status {
                "applies" => 0,
                "conflict" => 1,
                "unknown" => 2,
                _ => unreachable!(),
            })
        );
        assert_eq!(report["call_id"], self.id);
        for key in [
            "target_kind",
            "target_ref",
            "target_oid",
            "working_tree_dirty",
            "patch_sha256",
            "delivery_state",
            "conflict_files",
            "detail",
        ] {
            assert!(report.get(key).is_some(), "missing {key}: {report}");
        }
        assert_eq!(before, contents(&self.root));
        assert!(!fs::read_dir(self.home.join("ext-models"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("idx-")));
        report
    }
}
impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn pins_commits_and_checks_tracked_snapshot_without_writes() {
    let repo = Repo::new("echo worker > 'target file'");
    let head = repo.git(&["rev-parse", "HEAD"]);
    let first = repo.preview(&[], "applies");
    assert_eq!(first["target_kind"], "commit");
    assert_eq!(first["target_ref"], "HEAD");
    assert_eq!(first["target_oid"], head);
    assert_eq!(first["working_tree_dirty"], false);
    assert_eq!(first["delivery_state"], "not_requested");
    let manifest: Value =
        serde_json::from_slice(&fs::read(repo.artifact("patch.json")).unwrap()).unwrap();
    assert_eq!(first["patch_sha256"], manifest["patch_sha256"]);

    fs::write(repo.root.join("untracked"), "local").unwrap();
    let snapshot = ["--against-working-tree"];
    let untracked = repo.preview(&snapshot, "applies");
    assert_eq!(
        untracked["target_oid"],
        repo.git(&["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(untracked["working_tree_dirty"], true);
    fs::write(repo.root.join("addition"), "staged").unwrap();
    repo.git(&["add", "addition"]);
    let staged = repo.preview(&snapshot, "applies");
    assert_eq!(staged["target_kind"], "working_tree_snapshot");
    assert!(staged["target_ref"].is_null());
    assert_eq!(staged["target_oid"], repo.git(&["write-tree"]));
    fs::write(repo.root.join("target file"), "incompatible\n").unwrap();
    let dirty = repo.preview(&[], "applies");
    assert_eq!(dirty["working_tree_dirty"], true);
    assert_eq!(dirty["target_oid"], head);
    let conflict = repo.preview(&snapshot, "conflict");
    assert_ne!(conflict["target_oid"], staged["target_oid"]);
    assert_eq!(conflict["conflict_files"], json!(["target file"]));
    repo.git(&["commit", "-qam", "diverge"]);
    let updated = repo.preview(&[], "conflict");
    assert_eq!(updated["target_oid"], repo.git(&["rev-parse", "HEAD"]));
    assert_ne!(updated["target_oid"], head);
    assert_eq!(updated["conflict_files"], json!(["target file"]));
    let previous = repo.preview(&["--target", "HEAD~1"], "applies");
    assert_eq!(previous["target_ref"], "HEAD~1");
    assert_eq!(previous["target_oid"], head);
    let human = repo.cli().args(["preview", &repo.id]).output().unwrap();
    assert_eq!(human.status.code(), Some(1));
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("conflict") && text.contains("target file") && text.contains("HEAD"));
}

#[test]
fn binary_patch_and_empty_patch() {
    let repo = Repo::new(r"printf '\000\377\032' > binary");
    assert!(fs::read_to_string(repo.artifact("patch"))
        .unwrap()
        .contains("GIT binary patch"));
    repo.preview(&[], "applies");
    fs::write(repo.root.join("binary"), [0, 9]).unwrap();
    let conflict = repo.preview(&["--against-working-tree"], "conflict");
    assert_eq!(conflict["conflict_files"], json!(["binary"]));
    let empty = Repo::new(":");
    assert_eq!(fs::metadata(empty.artifact("patch")).unwrap().len(), 0);
    empty.preview(&[], "applies");
    empty.preview(&["--target", "no-such-ref"], "unknown");
}

#[test]
fn rejects_bad_inputs_and_reports_unknown_causes() {
    let repo = Repo::new("echo worker > 'target file'");
    let help = success(repo.cli().arg("--help").output().unwrap());
    assert!(help.contains("preview <call_id>"));
    for args in [
        vec!["../patch"],
        vec![&repo.id, "--target", "-x"],
        vec![&repo.id, "--target", "bad ref"],
        vec![&repo.id, "--target", "x\u{7}"],
        vec![&repo.id, "--against-working-tree", "--target", "HEAD"],
    ] {
        let output = repo.cli().arg("preview").args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(!output.stderr.is_empty());
    }
    let unknown = |args: &[&str], fragment: &str| {
        let report = repo.preview(args, "unknown");
        assert!(
            report["detail"].as_str().unwrap().contains(fragment),
            "{report}"
        );
    };
    unknown(&["--target", "missing-ref"], "missing-ref");
    let no_git = repo
        .cli()
        .env("PATH", &repo.home)
        .args(["preview", &repo.id, "--json"])
        .output()
        .unwrap();
    assert_eq!(no_git.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&no_git.stdout).unwrap();
    assert_eq!(report["status"], "unknown");
    assert!(report["detail"]
        .as_str()
        .unwrap()
        .contains("failed to start"));
    let patch = repo.artifact("patch");
    let manifest = repo.artifact("patch.json");
    let original = fs::read(&manifest).unwrap();
    fs::write(&manifest, &original[..original.len() - 2]).unwrap();
    unknown(&[], "invalid patch manifest");
    fs::remove_file(&manifest).unwrap();
    unknown(&[], "patch.json artifact");
    fs::write(&manifest, original).unwrap();
    fs::write(&patch, "tampered").unwrap();
    unknown(&[], "SHA-256 mismatch");
    fs::remove_file(&patch).unwrap();
    unknown(&[], "patch artifact");
    symlink(repo.root.join("binary"), &patch).unwrap();
    unknown(&[], "patch artifact");
    fs::remove_file(&patch).unwrap();
    fs::write(&patch, "expired").unwrap();
    fs::File::open(&patch)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    unknown(&[], "patch artifact");
}
