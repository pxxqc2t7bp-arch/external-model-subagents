//! Local applicability check for a worker's private patch receipt.

use crate::delivery::Sha256;
use crate::error::{ErrorKind, RichError};
use crate::sandbox::{
    repository_root, run_git_capped, snapshot_tracked_without_touching_index, PrivateIndex,
};
use crate::stream::{
    artifact_dir, patch_file, read_bounded_line, read_input, truncate_chars, valid_call_id,
};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::Path;
use std::process::Stdio;

pub const USAGE: &str =
    "ext-models-mcp preview <call_id> [--target <ref> | --against-working-tree] [--json]";
const DETAIL_LIMIT: usize = 4096;

#[derive(Clone, Copy)]
enum Target<'a> {
    Commit(&'a str),
    WorkingTree,
}

struct Request<'a> {
    id: &'a str,
    target: Target<'a>,
    json: bool,
}

fn parse(args: &[String]) -> Result<Request<'_>, RichError> {
    let invalid = |msg| RichError::new(ErrorKind::InvalidInput, msg);
    let mut args = args.iter().map(String::as_str);
    let id = args
        .next()
        .filter(|id| valid_call_id(id))
        .ok_or_else(|| invalid("expected a valid call_id"))?;
    let mut target = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg {
            "--json" if !json => json = true,
            "--against-working-tree" if target.is_none() => target = Some(Target::WorkingTree),
            "--target" if target.is_none() => {
                let name = args
                    .next()
                    .filter(|name| {
                        !name.is_empty()
                            && !name.starts_with('-')
                            && !name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                    })
                    .ok_or_else(|| invalid("invalid --target ref"))?;
                target = Some(Target::Commit(name));
            }
            _ => return Err(invalid(USAGE)),
        }
    }
    Ok(Request {
        id,
        target: target.unwrap_or(Target::Commit("HEAD")),
        json,
    })
}

pub fn run(args: &[String]) -> i32 {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let request = match parse(args) {
        Ok(request) => request,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let (kind, name) = match request.target {
        Target::Commit(name) => ("commit", Some(name)),
        Target::WorkingTree => ("working_tree_snapshot", None),
    };
    let mut report = object!("call_id":request.id, "status":"unknown", "target_kind":kind, "target_ref":name,
        "target_oid":Value::Null, "working_tree_dirty":Value::Null, "patch_sha256":Value::Null,
        "delivery_state":Value::Null, "conflict_files":Vec::<String>::new(), "detail":"");
    let code = match check(&request, &mut report) {
        Ok(true) => {
            report["status"] = "applies".into();
            0
        }
        Ok(false) => {
            report["status"] = "conflict".into();
            1
        }
        Err(err) => {
            report["detail"] = truncate_chars(&err.to_string(), DETAIL_LIMIT).into();
            2
        }
    };
    if request.json {
        println!("{report}");
    } else {
        for key in [
            "call_id",
            "status",
            "target_kind",
            "target_ref",
            "target_oid",
            "working_tree_dirty",
            "patch_sha256",
            "delivery_state",
            "conflict_files",
            "detail",
        ] {
            let value = &report[key];
            match value.as_str() {
                Some(text) => println!("{key}: {text}"),
                None => println!("{key}: {value}"),
            }
        }
    }
    code
}

fn check(request: &Request<'_>, report: &mut Value) -> io::Result<bool> {
    let dir = artifact_dir()?;
    let open = |suffix| {
        patch_file(&dir.join(format!("{}.{suffix}", request.id)))
            .map_err(|err| io::Error::other(format!("{suffix} artifact: {err}")))
    };
    let manifest = read_input(open("patch.json")?)
        .and_then(|text| crate::protocol::read_json(text.as_bytes()))
        .map_err(|err| io::Error::other(format!("invalid patch manifest: {err}")))?;
    let field = |name: &str| {
        manifest[name]
            .as_str()
            .ok_or_else(|| io::Error::other(format!("invalid manifest field {name}")))
    };
    let root = Path::new(field("repo_root")?);
    let sha = field("patch_sha256")?;
    let state = field("delivery_state")?;
    if field("call_id")? != request.id
        || !root.is_absolute()
        || !matches!(
            state,
            "not_requested" | "passed" | "rejected" | "inconclusive"
        )
    {
        return Err(io::Error::other(
            "invalid patch manifest identity, repo_root or delivery_state",
        ));
    }
    report["delivery_state"] = state.into();
    let mut patch = open("patch")?;
    let mut index = PrivateIndex::new()?;
    let verified_patch = index.dir.join("verified.patch");
    let mut copy = File::create(&verified_patch)?;
    let actual = Sha256::copy(&mut patch, &mut copy)?;
    let empty = copy.metadata()?.len() == 0;
    drop(copy);
    let matches = actual == sha;
    report["patch_sha256"] = actual.into();
    if !matches {
        return Err(io::Error::other("patch SHA-256 mismatch with manifest"));
    }

    let repo = repository_root(root).map_err(io::Error::other)?;
    if repo != fs::canonicalize(root)? {
        return Err(io::Error::other(
            "manifest repo_root is no longer a repository root",
        ));
    }
    let dirty = run_git_capped(
        &repo,
        &[
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
        1,
    )
    .map_err(io::Error::other)?;
    report["working_tree_dirty"] = (!dirty.is_empty()).into();
    let tree = match request.target {
        Target::Commit(name) => {
            let oid = index
                .run(
                    &repo,
                    &["rev-parse", "--verify", &format!("{name}^{{commit}}")],
                )
                .map_err(io::Error::other)?;
            let tree = format!("{oid}^{{tree}}");
            report["target_oid"] = oid.into();
            tree
        }
        Target::WorkingTree => {
            index.isolate_objects(&repo).map_err(io::Error::other)?;
            let tree =
                snapshot_tracked_without_touching_index(&repo, &index).map_err(io::Error::other)?;
            report["target_oid"] = tree.as_str().into();
            tree
        }
    };
    index
        .run(&repo, &["read-tree", &tree])
        .map_err(io::Error::other)?;
    if empty {
        report["detail"] = "empty patch".into();
        return Ok(true);
    }
    let mut cmd = index
        .command(
            &repo,
            &["apply", "--cached", "--check", "--whitespace=nowarn", "--"],
        )
        .map_err(io::Error::other)?;
    let mut child = cmd
        .arg(verified_patch)
        .env("LC_ALL", "C")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().expect("piped stderr");
    let diagnostics = apply_diagnostics(stderr);
    let exit = child.wait()?;
    let (files, detail) = diagnostics?;
    if exit.success() {
        return Ok(true);
    }
    if exit.code() != Some(1) || files.is_empty() {
        return Err(io::Error::other(format!("git apply {exit}: {detail}")));
    }
    report["conflict_files"] = files.into();
    report["detail"] = detail.into();
    Ok(false)
}

fn apply_diagnostics(stderr: impl io::Read) -> io::Result<(Vec<String>, String)> {
    let mut reader = BufReader::new(stderr);
    let mut scratch = Vec::new();
    let mut detail = String::new();
    let mut files = Vec::new();
    while let Some((line, clipped)) = read_bounded_line(&mut reader, &mut scratch, DETAIL_LIMIT)? {
        if !detail.is_empty() && detail.len() < DETAIL_LIMIT {
            detail.push('\n');
        }
        detail.push_str(truncate_chars(&line, DETAIL_LIMIT - detail.len()));
        if !clipped && files.len() < 32 {
            if let Some(path) = line.strip_prefix("error: ").and_then(conflict_path) {
                if !files.iter().any(|file| file == path) {
                    files.push(path.to_owned());
                }
            }
        }
    }
    Ok((files, detail))
}

fn conflict_path(message: &str) -> Option<&str> {
    for suffix in [
        ": patch does not apply",
        ": does not exist in index",
        ": already exists in index",
        ": does not match index",
        ": wrong type",
    ] {
        if let Some(path) = message.strip_suffix(suffix) {
            return Some(path);
        }
    }
    message
        .strip_prefix("the patch applies to '")?
        .strip_suffix("), which does not match the current contents.")?
        .rsplit_once("' (")
        .map(|(path, _)| path)
}
