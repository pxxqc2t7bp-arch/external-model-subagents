//! Workspace ADE entry points shared by CLI, MCP and the loopback daemon.
use ade_core::{
    now_ms,
    store::{atomic_write_json, pid_alive, AdeStore, StoreLock, VersionedEnvelope},
    workflow::{
        is_case_insensitive_fs, next_claim_generation, validate_delivery_paths, validate_task_id,
        validate_verify_command, WorkflowState, WORKFLOW_FILE,
    },
    AdeError, AdeErrorKind as Kind, AdeResult, EvidenceCard, FileStat, ScopePolicy,
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};

const PATCH_LIMIT: usize = 256 * 1024;
const TAIL_LIMIT: usize = 4096;
const WORKER_STACK: usize = 256 * 1024;

fn io_error(error: impl std::fmt::Display) -> AdeError {
    AdeError::new(Kind::Io, error.to_string())
}

fn invalid(message: impl Into<String>) -> AdeError {
    AdeError::new(Kind::InvalidInput, message)
}

fn conflict(message: impl Into<String>) -> AdeError {
    AdeError::new(Kind::Conflict, message)
}

fn required<'a>(args: &'a Value, field: &str) -> AdeResult<&'a str> {
    args[field]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("{field} must be a non-empty string")))
}

fn workspace(cwd: &Path) -> AdeResult<PathBuf> {
    crate::sandbox::repository_root(cwd).map_err(io_error)
}

fn git(root: &Path, args: &[&str], cap: usize) -> AdeResult<String> {
    crate::sandbox::run_git_capped(root, args, cap).map_err(io_error)
}

fn tree(root: &Path) -> AdeResult<String> {
    Ok(git(root, &["rev-parse", "--verify", "HEAD^{tree}"], 128)?
        .trim_end()
        .to_owned())
}

fn read_patch(path: &Path) -> AdeResult<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(PATCH_LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(io_error)?;
    if bytes.len() > PATCH_LIMIT {
        return Err(AdeError::new(Kind::BudgetExceeded, "patch exceeds 256 KiB"));
    }
    Ok(bytes)
}

struct Patch {
    bytes: Vec<u8>,
    sha: String,
    stats: Vec<FileStat>,
    index: crate::sandbox::PrivateIndex,
}

impl Patch {
    fn read(root: &Path, path: &Path) -> AdeResult<Self> {
        let bytes = read_patch(path)?;
        let sha = ade_core::sha256_hex(&bytes);
        Self::parse(root, bytes, sha)
    }

    fn parse(root: &Path, bytes: Vec<u8>, sha: String) -> AdeResult<Self> {
        let index = crate::sandbox::PrivateIndex::new().map_err(io_error)?;
        let staged = index.dir.join("input.patch");
        write_bytes(&staged, &bytes)?;
        let staged = staged
            .to_str()
            .ok_or_else(|| invalid("patch path must be UTF-8"))?;
        let mut stats = Vec::new();
        if !bytes.is_empty() {
            if bytes.split(|byte| *byte == b'\n').any(|line| {
                [b"120000".as_slice(), b"160000"].iter().any(|mode| {
                    [
                        b"new file mode ".as_slice(),
                        b"new mode ",
                        b"deleted file mode ",
                        b"old mode ",
                    ]
                    .iter()
                    .any(|prefix| line.strip_prefix(*prefix) == Some(*mode))
                        || (line.starts_with(b"index ")
                            && line.ends_with(mode)
                            && line.get(line.len() - mode.len() - 1) == Some(&b' '))
                })
            }) {
                return Err(AdeError::new(
                    Kind::ScopeViolation,
                    "patch contains a symlink or submodule",
                ));
            }
            let output = git(
                root,
                &["apply", "--numstat", "-z", "--", staged],
                PATCH_LIMIT + 1,
            )
            .map_err(|error| invalid(error.message))?;
            stats = file_stats(&output)?;
            if bytes
                .split(|byte| *byte == b'\n')
                .any(|line| line.starts_with(b"rename from ") || line.starts_with(b"copy from "))
            {
                let reversed = git(
                    root,
                    &["apply", "--reverse", "--numstat", "-z", "--", staged],
                    PATCH_LIMIT + 1,
                )
                .map_err(|error| invalid(error.message))?;
                let reversed = file_stats(&reversed)?;
                if reversed.len() != stats.len() {
                    return Err(invalid("forward and reverse patch statistics disagree"));
                }
                let mut sources = Vec::new();
                for (file, source) in stats.iter_mut().zip(reversed.into_iter().rev()) {
                    if file.path != source.path {
                        sources.push(FileStat {
                            path: source.path,
                            additions: 0,
                            deletions: file.deletions,
                        });
                        file.deletions = 0;
                    }
                }
                stats.extend(sources);
                stats.sort_by(|a, b| a.path.cmp(&b.path));
                if stats.windows(2).any(|pair| pair[0].path == pair[1].path) {
                    return Err(invalid("repeated rename or copy paths in patch"));
                }
            }
        }
        Ok(Self {
            bytes,
            sha,
            stats,
            index,
        })
    }

    fn paths(&self) -> Vec<String> {
        self.stats.iter().map(|file| file.path.clone()).collect()
    }

    fn apply(&self, root: &Path, check: bool) -> AdeResult<()> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let staged = self.index.dir.join("input.patch");
        let mut args = vec!["apply", "--whitespace=nowarn"];
        if check {
            args.push("--check");
        }
        args.extend(["--", staged.to_str().expect("validated staging path")]);
        git(root, &args, 1024)
            .map(|_| ())
            .map_err(|err| conflict(err.message))
    }
}

fn file_stats(output: &str) -> AdeResult<Vec<FileStat>> {
    if output.len() > PATCH_LIMIT || !output.ends_with('\0') {
        return Err(invalid("invalid or oversized patch file statistics"));
    }
    let mut stats = Vec::new();
    for row in output.trim_end_matches('\0').split('\0') {
        let mut fields = row.splitn(3, '\t');
        let count = |field: Option<&str>| match field {
            Some("-") => Ok(0),
            Some(value) => value
                .parse::<u32>()
                .map_err(|_| invalid("invalid patch line count")),
            None => Err(invalid("missing patch line count")),
        };
        let additions = count(fields.next())?;
        let deletions = count(fields.next())?;
        let path = fields
            .next()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| invalid("missing patch file path"))?;
        if path.contains('\u{fffd}') {
            return Err(invalid("non-UTF-8 patch file path"));
        }
        stats.push(FileStat {
            path: path.into(),
            additions,
            deletions,
        });
    }
    let distinct = stats
        .iter()
        .map(|file| file.path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if distinct.len() != stats.len() {
        return Err(invalid("duplicate patch file path"));
    }
    Ok(stats)
}

fn check_scope(root: &Path, scope: &ScopePolicy, paths: &[String]) -> AdeResult<()> {
    let insensitive = is_case_insensitive_fs(root);
    if insensitive {
        let folded = paths
            .iter()
            .map(|path| path.to_lowercase())
            .collect::<std::collections::BTreeSet<_>>();
        if folded.len() != paths.len() {
            return Err(AdeError::new(
                Kind::ScopeViolation,
                "patch paths alias on a case-insensitive filesystem",
            ));
        }
    }
    validate_delivery_paths(root, scope, paths, insensitive)
}

fn tail_push(tail: &mut Vec<u8>, bytes: &[u8]) {
    let bytes = &bytes[bytes.len().saturating_sub(TAIL_LIMIT)..];
    let excess = (tail.len() + bytes.len()).saturating_sub(TAIL_LIMIT);
    tail.drain(..excess);
    tail.extend_from_slice(bytes);
}

fn output_tail(tail: &[u8]) -> String {
    let output = String::from_utf8_lossy(tail);
    output[output.ceil_char_boundary(output.len().saturating_sub(TAIL_LIMIT))..].into()
}

#[cfg(unix)]
fn verify_pipe() -> io::Result<(io::PipeReader, io::PipeWriter)> {
    use std::os::fd::AsRawFd;
    let (pipe, writer) = io::pipe()?;
    // SAFETY: the pipe owns this descriptor throughout the verification.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((pipe, writer))
}

#[cfg(windows)]
fn read_verify_pipe(pipe: &mut io::PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    use std::{ffi::c_void, os::windows::io::AsRawHandle, ptr::null_mut};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            handle: *mut c_void,
            buffer: *mut c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            remaining: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    // SAFETY: the pipe handle stays open and PeekNamedPipe writes only to available.
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    } == 0
    {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(err)
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let len = buffer.len().min(available as usize);
    pipe.read(&mut buffer[..len])
}

fn command_tail(root: &Path, command: &str) -> AdeResult<(i32, String)> {
    use std::process::Stdio;
    let deadline = Instant::now() + Duration::from_secs(120);
    let _permit = crate::sandbox::acquire_job_permit(&AtomicBool::new(false), Some(deadline))
        .map_err(io_error)?;
    #[cfg(unix)]
    let (mut pipe, writer) = verify_pipe().map_err(io_error)?;
    #[cfg(not(unix))]
    let (mut pipe, writer) = io::pipe().map_err(io_error)?;
    let (program, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut cmd = crate::sandbox::child_command(program).map_err(io_error)?;
    cmd.args([flag, command])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(writer.try_clone().map_err(io_error)?)
        .stderr(writer);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000200);
    }
    let mut child = cmd.spawn().map_err(io_error)?;
    drop(cmd);
    let mut tail = Vec::with_capacity(TAIL_LIMIT);
    let result = (|| -> io::Result<i32> {
        let mut buffer = [0; TAIL_LIMIT];
        loop {
            if Instant::now() >= deadline {
                tail_push(&mut tail, b"\nverification timed out");
                return Ok(124);
            }
            let exit = child.try_wait()?;
            #[cfg(windows)]
            let read = read_verify_pipe(&mut pipe, &mut buffer);
            #[cfg(not(windows))]
            let read = pipe.read(&mut buffer);
            match read {
                Ok(0) => (),
                Ok(count) => {
                    tail_push(&mut tail, &buffer[..count]);
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => (),
                Err(err) => return Err(err),
            }
            if let Some(exit) = exit {
                return Ok(exit.code().unwrap_or(-1));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    #[cfg(unix)]
    {
        // SAFETY: process_group(0) created a group private to this child.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    }
    #[cfg(windows)]
    if child.try_wait().map_err(io_error)?.is_none() {
        let exited = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|exit| exit.success());
        if !exited {
            child.kill().map_err(io_error)?;
        }
    }
    child.wait().map_err(io_error)?;
    Ok((result.map_err(io_error)?, output_tail(&tail)))
}

/// Execute the task's frozen command without invoking a model.
#[allow(clippy::too_many_arguments)]
pub fn run_deterministic_verify(
    workspace_root: &Path,
    target_id: &str,
    plan_rev: u64,
    base_tree_oid: &str,
    scope: &ScopePolicy,
    verify_command: &str,
    patch_path: &Path,
    open_risks: Vec<String>,
) -> AdeResult<EvidenceCard> {
    validate_verify_command(Some(verify_command))?;
    let patch = Patch::read(workspace_root, patch_path)?;
    check_scope(workspace_root, scope, &patch.paths())?;
    let (exit_code, output_tail) = command_tail(workspace_root, verify_command)?;
    Ok(EvidenceCard {
        todo_id: target_id.into(),
        plan_rev,
        base_tree_oid: base_tree_oid.into(),
        changed_files_stat: patch.stats,
        executed_command: verify_command.into(),
        exit_code,
        output_tail,
        patch_sha256: patch.sha,
        open_risks_and_untested: open_risks,
        verified_at_ms: now_ms(),
    })
}

fn workflow(store: &AdeStore) -> AdeResult<(u64, WorkflowState)> {
    let Some(envelope) = store.read_versioned(WORKFLOW_FILE)? else {
        return Ok((0, WorkflowState::default()));
    };
    Ok((envelope.rev, WorkflowState::from_json(&envelope.payload)?))
}

fn workflow_projection(store: &AdeStore) -> AdeResult<(u64, WorkflowState)> {
    let (rev, mut state) = workflow(store)?;
    state.reconcile_orphans(pid_alive);
    Ok((rev, state))
}

pub(crate) fn reconcile_workspace(cwd: &Path) -> AdeResult<()> {
    let store = AdeStore::open(cwd)?;
    reconcile_workflow(&store)?;
    for entry in fs::read_dir(&store.ade_dir).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("job-") && name.ends_with(".json"))
        {
            job_status(&store, &entry.path(), true)?;
        }
    }
    Ok(())
}

fn reconcile_workflow(store: &AdeStore) -> AdeResult<()> {
    let (rev, mut state) = workflow(store)?;
    if !state.reconcile_orphans(pid_alive).is_empty() {
        match WorkflowState::update(store, Some(rev), None, |current| {
            current.reconcile_orphans(pid_alive);
            Ok(())
        }) {
            Ok(_) => (),
            Err(err) if err.kind == Kind::Conflict => (),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

struct Task<'a> {
    scope: &'a ScopePolicy,
    rev: u64,
    claim_generation: u64,
    status: TodoStatus,
    worker_pid: Option<u32>,
    session_id: Option<&'a str>,
    root_scope: Option<&'a ScopePolicy>,
    patch_path: Option<&'a str>,
    evidence: Option<&'a EvidenceCard>,
    verify: Option<&'a str>,
    requirement: &'a str,
    open_risks: &'a [String],
}

fn task<'a>(state: &'a WorkflowState, id: &str, quick: bool) -> AdeResult<Task<'a>> {
    let missing = || AdeError::new(Kind::NotFound, format!("unknown task {id}"));
    if quick {
        let item = state
            .quick_tasks
            .iter()
            .find(|item| item.id == id)
            .ok_or_else(missing)?;
        return Ok(Task {
            scope: &item.scope,
            rev: 0,
            claim_generation: item.claim_generation,
            status: item.status,
            worker_pid: item.worker_pid,
            session_id: item.session_id.as_deref(),
            root_scope: None,
            patch_path: item.patch_path.as_deref(),
            evidence: item.evidence.as_ref(),
            verify: item.verify_command.as_deref(),
            requirement: &item.prompt,
            open_risks: &[],
        });
    }
    let plan = state.plan.as_ref().ok_or_else(missing)?;
    let item = plan
        .todos
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(missing)?;
    Ok(Task {
        scope: &item.scope,
        rev: plan.rev,
        claim_generation: state.todo_claim_generation(id),
        status: item.status,
        worker_pid: item.worker_pid,
        session_id: item.session_id.as_deref(),
        root_scope: Some(&plan.root_scope),
        patch_path: item.patch_path.as_deref(),
        evidence: item.evidence.as_ref(),
        verify: item.verify_command.as_deref(),
        requirement: &item.description,
        open_risks: &item.open_risks,
    })
}

impl Task<'_> {
    fn checked_patch(&self, root: &Path, expected: &str) -> AdeResult<Patch> {
        let card = self
            .evidence
            .ok_or_else(|| conflict("task has no recorded evidence"))?;
        let path = self
            .patch_path
            .ok_or_else(|| conflict("task has no recorded patch"))?;
        let bytes = read_patch(&root.join(path))?;
        let sha = ade_core::sha256_hex(&bytes);
        if sha != expected || sha != card.patch_sha256 || card.plan_rev != self.rev {
            return Err(conflict(
                "patch digest or plan revision differs from recorded evidence",
            ));
        }
        let patch = Patch::parse(root, bytes, sha)?;
        self.check_paths(root, &patch.paths())?;
        Ok(patch)
    }

    fn check_paths(&self, root: &Path, paths: &[String]) -> AdeResult<()> {
        check_scope(root, self.scope, paths)?;
        if let Some(scope) = self.root_scope {
            check_scope(root, scope, paths)?;
        }
        Ok(())
    }
}

fn safe_id(id: &str) -> AdeResult<&str> {
    validate_task_id(id)?;
    Ok(id)
}

fn new_file(path: &Path) -> AdeResult<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(io_error)
}

fn write_bytes(path: &Path, bytes: &[u8]) -> AdeResult<()> {
    let mut out = new_file(path)?;
    out.write_all(bytes)
        .and_then(|()| out.sync_all())
        .map_err(io_error)
}

fn object(path: &Path) -> AdeResult<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(err)),
    }
}

fn file_metadata(path: &Path) -> AdeResult<Option<fs::Metadata>> {
    match object(path)? {
        Some(meta) if !meta.is_file() => Err(AdeError::new(
            Kind::ScopeViolation,
            format!("expected a regular file: {}", path.display()),
        )),
        meta => Ok(meta),
    }
}

fn copy_file(source: &Path, dest: &Path) -> AdeResult<()> {
    let mut input = File::open(source).map_err(io_error)?;
    let mut output = new_file(dest)?;
    io::copy(&mut input, &mut output).map_err(io_error)?;
    output
        .set_permissions(input.metadata().map_err(io_error)?.permissions())
        .map_err(io_error)?;
    output.sync_all().map_err(io_error)
}

fn target_stamp(path: &Path) -> AdeResult<Option<FileStamp>> {
    file_metadata(path)?
        .map(|meta| {
            #[cfg(unix)]
            use std::os::unix::fs::MetadataExt;
            Ok(FileStamp {
                len: meta.len(),
                modified: meta.modified().map_err(io_error)?,
                permissions: meta.permissions(),
                #[cfg(unix)]
                identity: [meta.dev(), meta.ino()],
                #[cfg(unix)]
                changed: [meta.ctime(), meta.ctime_nsec()],
            })
        })
        .transpose()
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
    permissions: fs::Permissions,
    #[cfg(unix)]
    identity: [u64; 2],
    #[cfg(unix)]
    changed: [i64; 2],
}

fn backup_root(store: &AdeStore) -> AdeResult<AdeStore> {
    AdeStore::from_dir(store.ade_dir.join("backups"))
}

fn safe_parents(root: &Path, rel: &Path) -> AdeResult<Vec<PathBuf>> {
    let mut missing = Vec::new();
    let mut parent = root.to_path_buf();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        parent.push(part);
        match object(&parent)? {
            Some(meta) if meta.is_dir() => (),
            Some(_) => {
                return Err(AdeError::new(
                    Kind::ScopeViolation,
                    format!("patch parent is not a directory: {}", parent.display()),
                ))
            }
            None => missing.push(
                parent
                    .strip_prefix(root)
                    .expect("workspace path")
                    .to_owned(),
            ),
        }
    }
    Ok(missing)
}

fn file_sha256(path: &Path) -> AdeResult<Option<String>> {
    if file_metadata(path)?.is_none() {
        return Ok(None);
    }
    let mut file = File::open(path).map_err(io_error)?;
    crate::delivery::Sha256::copy(&mut file, &mut io::sink())
        .map(Some)
        .map_err(io_error)
}

fn backup_file(dir: &Path, index: usize) -> PathBuf {
    dir.join("files").join(format!("{index}.bak"))
}

fn restore(root: &Path, dir: &Path, manifest: &Value, guard: bool) -> AdeResult<()> {
    let entries = manifest["files"]
        .as_array()
        .ok_or_else(|| invalid("missing backup files"))?;
    let dirs = manifest["created_dirs"]
        .as_array()
        .ok_or_else(|| invalid("missing backup directories"))?;
    let paths = entries
        .iter()
        .map(|entry| required(entry, "path").map(str::to_owned))
        .collect::<AdeResult<Vec<_>>>()?;
    let created_dirs = dirs
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("invalid backup directory"))
        })
        .collect::<AdeResult<Vec<_>>>()?;
    let scope = ScopePolicy {
        protected_paths: vec![".git".into()],
        ..ScopePolicy::default()
    };
    check_scope(root, &scope, &paths)?;
    check_scope(root, &scope, &created_dirs)?;
    safe_parents(dir, Path::new("files/file.bak"))?;
    for (idx, (entry, path)) in entries.iter().zip(&paths).enumerate() {
        if !entry["existed"].is_boolean() {
            return Err(invalid("missing backup file existence"));
        }
        safe_parents(root, Path::new(path))?;
        let target = root.join(path);
        if guard {
            let expected = entry
                .get("post_sha256")
                .ok_or_else(|| conflict("backup has no post-apply digest"))?;
            if !(expected.is_null() || expected.is_string()) {
                return Err(invalid("invalid backup digest"));
            }
            if file_sha256(&target)?.as_deref() != expected.as_str() {
                return Err(conflict(format!("target changed since apply: {path}")));
            }
        } else {
            file_metadata(&target)?;
        }
        if entry["existed"] == true && file_metadata(&backup_file(dir, idx))?.is_none() {
            return Err(conflict(format!("backup file missing for {path}")));
        }
    }
    for path in &created_dirs {
        safe_parents(root, &Path::new(path).join("file"))?;
    }

    for (idx, (entry, path)) in entries.iter().zip(paths).enumerate() {
        let target = root.join(path);
        if entry["existed"] == true {
            let source = backup_file(dir, idx);
            fs::create_dir_all(target.parent().expect("workspace file")).map_err(io_error)?;
            let temp =
                target.with_file_name(format!(".ade-{}.restore", crate::stream::next_call_id()));
            let result = copy_file(&source, &temp)
                .and_then(|()| fs::rename(&temp, &target).map_err(io_error));
            if result.is_err() && temp.exists() {
                fs::remove_file(&temp).map_err(io_error)?;
            }
            result?;
        } else {
            match fs::remove_file(&target) {
                Ok(()) => (),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(err) => return Err(io_error(err)),
            }
        }
    }
    for path in created_dirs.iter().rev() {
        match fs::remove_dir(root.join(path)) {
            Ok(()) => (),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(err) => return Err(io_error(err)),
        }
    }
    Ok(())
}

pub fn apply_patch_transaction(
    workspace_root: &Path,
    task_id: &str,
    expected_patch_sha256: &str,
    is_quick: bool,
) -> AdeResult<Value> {
    let task_id = safe_id(task_id)?;
    let root = workspace_root.canonicalize().map_err(io_error)?;
    let workspace_root = root.as_path();
    let store = AdeStore::open(workspace_root)?;
    let backups = backup_root(&store)?;
    let (revision, state) = workflow(&store)?;
    let task = task(&state, task_id, is_quick)?;
    let patch = task.checked_patch(workspace_root, expected_patch_sha256)?;
    let card = task.evidence.expect("checked patch has evidence");
    if !card.passed() {
        return Err(conflict("patch requires passing evidence"));
    }
    validate_verify_command(Some(&card.executed_command))?;
    let base = &card.base_tree_oid;
    if !is_quick {
        let plan = state.plan.as_ref().expect("todo plan");
        if !is_plan_approved(plan)
            || plan
                .approval
                .as_ref()
                .and_then(|approval| approval.base_tree_oid.as_ref())
                != Some(base)
        {
            return Err(conflict("patch requires approval for its base tree"));
        }
    }
    if tree(workspace_root)? != *base {
        return Err(conflict("HEAD tree differs from verified baseline"));
    }
    check_scope(
        workspace_root,
        &ScopePolicy {
            protected_paths: vec![".git".into()],
            ..ScopePolicy::default()
        },
        &patch.paths(),
    )?;
    patch.apply(workspace_root, true)?;

    let backup_id = format!(
        "{task_id}-{revision}-{}-{}",
        now_ms(),
        crate::stream::next_call_id()
    );
    let dir = backups.ade_dir.join(&backup_id);
    let staging = backups.ade_dir.join(format!(".stage-{backup_id}"));
    fs::create_dir(&staging).map_err(io_error)?;
    let result = (|| {
        fs::create_dir(staging.join("files")).map_err(io_error)?;
        let mut dirs = std::collections::BTreeSet::new();
        let mut entries = Vec::new();
        let mut stamps = Vec::new();
        for (idx, file) in patch.stats.iter().enumerate() {
            dirs.extend(safe_parents(workspace_root, Path::new(&file.path))?);
            let target = workspace_root.join(&file.path);
            let stamp = target_stamp(&target)?;
            let existed = stamp.is_some();
            if existed {
                copy_file(&target, &backup_file(&staging, idx))?;
            }
            let dirty = git(
                workspace_root,
                &[
                    "--no-optional-locks",
                    "--literal-pathspecs",
                    "status",
                    "--porcelain",
                    "-z",
                    "--untracked-files=all",
                    "--",
                    &file.path,
                ],
                1,
            )?;
            if !dirty.is_empty() {
                return Err(conflict(format!(
                    "target has uncommitted changes: {}",
                    file.path
                )));
            }
            entries.push(json!({"path":file.path,"existed":existed}));
            stamps.push(stamp);
        }
        let mut manifest = json!({
            "backup_id":backup_id,"task_id":task_id,"patch_sha256":patch.sha,
            "workspace":workspace_root,"files":entries,"created_dirs":dirs,"state":"prepared"
        });
        atomic_write_json(&staging.join("manifest.json"), &manifest)?;

        let _backup_lock = StoreLock::acquire(&backups.ade_dir)?;
        let workflow_lock = StoreLock::acquire(&store.ade_dir)?;
        if store
            .read_versioned(WORKFLOW_FILE)?
            .map_or(0, |env| env.rev)
            != revision
        {
            return Err(conflict("workflow changed while preparing the patch"));
        }
        if tree(workspace_root)? != *base {
            return Err(conflict("HEAD tree differs from verified baseline"));
        }
        let mut missing_dirs = std::collections::BTreeSet::new();
        for (file, stamp) in patch.stats.iter().zip(stamps) {
            missing_dirs.extend(safe_parents(workspace_root, Path::new(&file.path))?);
            if target_stamp(&workspace_root.join(&file.path))? != stamp {
                return Err(conflict(format!(
                    "target changed during apply: {}",
                    file.path
                )));
            }
        }
        if missing_dirs != dirs {
            return Err(conflict("target directories changed during apply"));
        }
        fs::rename(&staging, &dir).map_err(io_error)?;
        let manifest_path = dir.join("manifest.json");
        let written = patch.apply(workspace_root, false);
        drop(workflow_lock);
        let applied = written.and_then(|()| {
            let entries = manifest["files"].as_array_mut().expect("backup files");
            for (entry, file) in entries.iter_mut().zip(&patch.stats) {
                entry["post_sha256"] = json!(file_sha256(&workspace_root.join(&file.path))?);
            }
            manifest["state"] = "applied".into();
            atomic_write_json(&manifest_path, &manifest)
        });
        if let Err(err) = applied {
            restore(workspace_root, &dir, &manifest, false).map_err(|restore| {
                io_error(format!(
                    "{err}; recovery from {backup_id} failed: {restore}"
                ))
            })?;
            manifest["state"] = "rolled_back".into();
            atomic_write_json(&manifest_path, &manifest)?;
            return Err(err);
        }
        Ok(())
    })();
    if result.is_err() && staging.exists() {
        fs::remove_dir_all(&staging).map_err(io_error)?;
    }
    result?;
    Ok(json!({"task_id":task_id,"backup_id":backup_id,"patch_sha256":patch.sha,"applied":true}))
}

pub fn rollback_patch_transaction(
    workspace_root: &Path,
    task_id: &str,
    backup_id: &str,
) -> AdeResult<Value> {
    rollback_patch(workspace_root, task_id, Some(backup_id), None)
}

fn rollback_patch(
    workspace_root: &Path,
    task_id: &str,
    backup_id: Option<&str>,
    sha: Option<&str>,
) -> AdeResult<Value> {
    safe_id(task_id)?;
    let root = workspace_root.canonicalize().map_err(io_error)?;
    let workspace_root = root.as_path();
    let backups = backup_root(&AdeStore::open(workspace_root)?)?;
    let _lock = StoreLock::acquire(&backups.ade_dir)?;
    let prefix = format!("{task_id}-");
    let backup_id = if let Some(id) = backup_id {
        id.to_owned()
    } else {
        let sha = sha.ok_or_else(|| invalid("backup_id or patch_sha256 is required"))?;
        let mut newest = None;
        for result in fs::read_dir(&backups.ade_dir).map_err(io_error)? {
            let entry = result.map_err(io_error)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(order) = name.strip_prefix(&prefix).and_then(backup_order) else {
                continue;
            };
            if newest.as_ref().is_some_and(|(seen, _)| *seen >= order) {
                continue;
            }
            let manifest = read_json(&entry.path().join("manifest.json"))?;
            if manifest["task_id"] == task_id
                && manifest["patch_sha256"] == sha
                && manifest["workspace"].as_str().map(Path::new) == Some(workspace_root)
            {
                newest = Some((order, name.to_owned()));
            }
        }
        newest
            .map(|(_, name)| name)
            .ok_or_else(|| AdeError::new(Kind::NotFound, "no backup matches this patch"))?
    };
    if backup_id
        .strip_prefix(task_id)
        .and_then(|suffix| suffix.strip_prefix('-'))
        .and_then(backup_order)
        .is_none()
    {
        return Err(invalid("invalid backup ID for task"));
    }
    let dir = backups.ade_dir.join(&backup_id);
    let path = dir.join("manifest.json");
    let mut manifest: Value = read_json(&path)?;
    if manifest["task_id"] != task_id
        || manifest["backup_id"] != backup_id
        || manifest["workspace"].as_str().map(Path::new) != Some(workspace_root)
    {
        return Err(conflict("backup belongs to a different task or worktree"));
    }
    if manifest["state"] != "rolled_back" {
        restore(workspace_root, &dir, &manifest, true)?;
        manifest["state"] = "rolled_back".into();
        atomic_write_json(&path, &manifest)?;
    }
    Ok(json!({"task_id":task_id,"backup_id":backup_id,"rolled_back":true}))
}

fn backup_order(suffix: &str) -> Option<(u64, u64, u32, u64)> {
    if let Ok(rev) = suffix.parse() {
        return Some((rev, 0, 0, 0));
    }
    let (rev, rest) = suffix.split_once('-')?;
    let (timestamp, call) = rest.split_once("-c")?;
    let (pid, sequence) = call.split_once('_')?;
    Some((
        rev.parse().ok()?,
        timestamp.parse().ok()?,
        pid.parse().ok()?,
        sequence.parse().ok()?,
    ))
}

fn read_json(path: &Path) -> AdeResult<Value> {
    let file = File::open(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            AdeError::new(Kind::NotFound, format!("{} not found", path.display()))
        } else {
            io_error(err)
        }
    })?;
    serde_json::from_reader(file.take(512 * 1024)).map_err(io_error)
}

fn csv(value: &Value) -> Vec<String> {
    if let Some(text) = value.as_str() {
        return text
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    ade_core::json_string_vec(Some(value))
}

fn head(root: &Path) -> AdeResult<String> {
    Ok(git(root, &["rev-parse", "--verify", "HEAD"], 128)?
        .trim_end()
        .to_owned())
}

const OVERLAY_FILE: &str = "map-overlay.json";

fn map_index(
    root: &Path,
    store: &AdeStore,
    args: &Value,
) -> AdeResult<ade_core::repo_map::RepoMapIndex> {
    use ade_core::repo_map::{
        langs::{extract_for_lang, Lang},
        FileEntry, RepoMapIndex,
    };
    let oid = head(root)?;
    let focus = csv(&args["focus"]);
    let query = args["query"]
        .as_str()
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);
    let tracked = git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        48 * 1024,
    )?;
    let overlay = store
        .read_versioned(OVERLAY_FILE)?
        .map_or(Value::Null, |env| env.payload);
    let overlay = if overlay["head_oid"] == oid {
        overlay
    } else {
        Value::Null
    };
    let mut graph = RepoMapIndex::from_json(&json!({"head_oid":oid,"edges":overlay["edges"]}))?;
    let unsaved = overlay["files"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, file)| file["unsaved"] == true)
        .map(|(path, _)| path.as_str());
    let mut paths: Vec<_> = tracked
        .split_terminator('\0')
        .chain(unsaved)
        .filter(|path| {
            Lang::from_path(path).is_some() && !ade_core::prompt::is_sensitive_path(path)
        })
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths.sort_unstable_by_key(|path| {
        (
            !focus
                .iter()
                .any(|item| *path == item || path.starts_with(&format!("{item}/"))),
            !query
                .as_ref()
                .is_some_and(|q| path.to_lowercase().contains(q)),
        )
    });

    let mut files = std::collections::BTreeMap::new();
    let mut disk_paths = Vec::new();
    for path in paths.into_iter().take(48) {
        let absolute = root.join(path);
        let mut source = None;
        if object(&absolute)?.is_some_and(|meta| meta.is_file() && meta.len() <= 32 * 1024) {
            let absolute = absolute.canonicalize().map_err(io_error)?;
            if absolute.starts_with(root) {
                let mut bytes = Vec::new();
                File::open(absolute)
                    .and_then(|f| f.take(32 * 1024 + 1).read_to_end(&mut bytes))
                    .map_err(io_error)?;
                if let Ok(text) = String::from_utf8(bytes) {
                    source = Some(text);
                    disk_paths.push(path);
                }
            }
        }
        let digest = source
            .as_ref()
            .map(|text| ade_core::sha256_hex(text.as_bytes()));
        let lsp = &overlay["files"][path];
        let document_digest = lsp["content_sha256"].as_str();
        let (digest, doc_version, tier, mut symbols) = if let Some(digest) = document_digest
            .filter(|expected| lsp["unsaved"] == true || Some(*expected) == digest.as_deref())
        {
            let symbols = lsp["symbols"]
                .as_array()
                .into_iter()
                .flatten()
                .take(24)
                .map(ade_core::RepoSymbol::from_json)
                .collect::<AdeResult<Vec<_>>>()?;
            (
                digest.to_owned(),
                lsp["doc_version"].as_i64().unwrap_or(0),
                ade_core::SymbolTier::Lsp,
                symbols,
            )
        } else if let (Some(source), Some(digest)) = (source, digest) {
            let lang = Lang::from_path(path).expect("supported source path");
            (
                digest,
                0,
                ade_core::SymbolTier::Lex,
                extract_for_lang(lang, path, &source),
            )
        } else {
            continue;
        };
        symbols.truncate(24);
        files.insert(
            path.to_owned(),
            FileEntry {
                path: path.into(),
                content_sha256: digest,
                doc_version,
                tier,
                symbols,
                rank: 0.0,
            },
        );
    }
    let names: Vec<_> = files.keys().cloned().collect();
    // Resolve imports only against the files in the bounded snapshot.
    for path in disk_paths {
        let mut source = String::new();
        File::open(root.join(path))
            .and_then(|file| file.take(32 * 1024).read_to_string(&mut source))
            .map_err(io_error)?;
        graph
            .edges
            .extend(ade_core::repo_map::imports::parse_imports(
                path, &source, &names,
            ));
    }
    graph.files = files;
    Ok(graph)
}

fn revision(bytes: &[u8]) -> u64 {
    let digest = ade_core::sha256_hex(bytes);
    u64::from_str_radix(&digest[..13], 16).expect("hex digest")
}

fn snapshot(value: Value, rev: u64, since: Option<u64>) -> Value {
    if since == Some(rev) {
        json!({"rev":rev,"unchanged":true})
    } else {
        let mut value = value;
        value["rev"] = rev.into();
        value
    }
}

fn map_snapshot(root: &Path, store: &AdeStore, args: &Value) -> AdeResult<Value> {
    let index = map_index(root, store, args)?;
    let slice = index.render_slice(
        args["budget"].as_u64().unwrap_or(600) as usize,
        &csv(&args["focus"]),
        args["query"].as_str(),
    );
    let symbols: Vec<_> = slice
        .files
        .iter()
        .flat_map(|file| file.symbols.iter())
        .take(100)
        .map(ade_core::RepoSymbol::to_json)
        .collect();
    let paths: Vec<_> = slice.files.iter().map(|file| json!({
        "path":file.path,"tier":file.tier.as_str(),"rank":file.rank,
        "symbols":file.symbols.iter().map(ade_core::RepoSymbol::to_json).collect::<Vec<_>>(),
    })).collect();
    let value = json!({
        "head_oid":slice.head_oid,"token_budget":slice.token_budget,"estimated_tokens":slice.estimated_tokens,
        "rendered":slice.rendered,"files":paths,"symbols":symbols
    });
    let rev = revision(&serde_json::to_vec(&value).map_err(io_error)?);
    Ok(snapshot(value, rev, args["since_rev"].as_u64()))
}

use ade_core::{
    prompt::{self, AiGhostContext, LocalCompletionIndex, RedactedRemotePrompt},
    room::{RoomEvent, RoomState, WakeupDirective},
    workflow::{is_plan_approved, AdePlan, QuickTask, TodoStatus},
    ExecutionTier,
};

const DEFAULT_ROOM: &str = "workspace";
const PREFERENCES: &str = "ui-preferences.json";

fn preferences(store: &AdeStore) -> AdeResult<Value> {
    match read_json(&store.ade_dir.join(PREFERENCES)) {
        Ok(value) => Ok(value),
        Err(error) if error.kind == Kind::NotFound => {
            Ok(json!({"completion_mode":"local","active_tier":"quick"}))
        }
        Err(error) => Err(error),
    }
}

fn save_preferences(store: &AdeStore, args: &Value) -> AdeResult<Value> {
    let _lock = StoreLock::acquire(&store.ade_dir)?;
    let mut value = preferences(store)?;
    if let Some(mode) = args.get("completion_mode") {
        value["completion_mode"] = ade_core::CompletionMode::parse(
            mode.as_str()
                .ok_or_else(|| invalid("completion_mode must be a string"))?,
        )?
        .as_str()
        .into();
    }
    if let Some(tier) = args
        .get("active_tier")
        .or_else(|| args.get("workflow_mode"))
        .or_else(|| args.get("mode"))
    {
        value["active_tier"] = ExecutionTier::parse(
            tier.as_str()
                .ok_or_else(|| invalid("active_tier must be a string"))?,
        )?
        .as_str()
        .into();
    }
    for key in [
        "harness",
        "model",
        "provider",
        "theme",
        "ai_completion_model",
    ] {
        if let Some(setting) = args.get(key) {
            if !setting.is_string() && !setting.is_null() {
                return Err(invalid(format!("{key} must be a string or null")));
            }
            value[key] = setting.clone();
        }
    }
    atomic_write_json(&store.ade_dir.join(PREFERENCES), &value)?;
    Ok(value)
}

struct Catalog {
    ids: Vec<String>,
    listing: Value,
}

fn catalog(root: &Path) -> Catalog {
    let inventory = crate::harness::catalog::scan_inventories(root, false);
    let mut ids = Vec::new();
    let mut entries = Vec::new();
    for adapter in crate::harness::registry()
        .into_iter()
        .filter(|a| a.is_available())
    {
        let id = adapter.id();
        let inv = inventory.get(id);
        let models: std::collections::BTreeSet<_> = inv
            .into_iter()
            .flat_map(|inv| {
                inv.providers
                    .values()
                    .flatten()
                    .chain(inv.default_model.iter())
            })
            .collect();
        ids.push(id.to_owned());
        entries.push(json!({
            "id":id,"harness":id,"ready":true,"models":models,
            "default_model":inv.and_then(|inv| inv.default_model.as_deref()),
            "default_provider":inv.and_then(|inv| inv.default_provider.as_deref()),
            "providers":inv.map(|inv| &inv.providers),"model_efforts":inv.map(|inv| &inv.model_efforts),
        }));
    }
    Catalog {
        ids,
        listing: Value::Array(entries),
    }
}

fn room_id(args: &Value) -> AdeResult<&str> {
    safe_id(args["room_id"].as_str().unwrap_or(DEFAULT_ROOM))
}

fn room_events(
    store: &AdeStore,
    id: &str,
    since: u64,
    latest: bool,
    through: Option<u64>,
) -> AdeResult<Vec<RoomEvent>> {
    let digest = ade_core::sha256_hex(id.as_bytes());
    let path = store.ade_dir.join(format!("room-{digest}.jsonl"));
    if file_metadata(&path)?.is_none() {
        return Ok(Vec::new());
    }
    let mut file = io::BufReader::new(File::open(path).map_err(io_error)?);
    let mut events = std::collections::VecDeque::new();
    let mut bytes = 0;
    let mut line = Vec::new();
    while file
        .by_ref()
        .take(128 * 1024)
        .read_until(b'\n', &mut line)
        .map_err(io_error)?
        != 0
    {
        if !line.ends_with(b"\n") {
            if line.len() == 128 * 1024 {
                return Err(AdeError::new(
                    Kind::BudgetExceeded,
                    "room event exceeds 128 KiB",
                ));
            }
            break;
        }
        let value = crate::protocol::read_json(&line).map_err(io_error)?;
        let event = RoomEvent::from_json(&value)?;
        if through.is_some_and(|seq| event.seq > seq) {
            break;
        }
        if event.seq > since {
            if !latest && since != 0 && (events.len() == 32 || bytes + line.len() > 128 * 1024) {
                break;
            }
            bytes += line.len();
            events.push_back((line.len(), event));
            while events.len() > 32 || bytes > 128 * 1024 {
                bytes -= events.pop_front().expect("room window contains an event").0;
            }
        }
        line.clear();
    }
    Ok(events.into_iter().map(|(_, event)| event).collect())
}

fn room_data(room: &RoomState, events: &[RoomEvent]) -> Value {
    let participants: Vec<_> = room
        .participants
        .iter()
        .map(|entry| {
            let mut value = entry.session.to_json();
            value["role"] = json!(entry.role);
            value["harness"] = json!(entry.harness);
            value["model"] = json!(entry.model);
            value["session"] = entry.session.to_json();
            value["last_seen_seq"] = entry.last_seen_seq.into();
            value["mode"] = match entry.mode {
                ade_core::room::ParticipantMode::ManagedRole => "managed_role",
                ade_core::room::ParticipantMode::AttachedSession => "attached_session",
            }
            .into();
            value
        })
        .collect();
    let messages: Vec<_> = events
        .iter()
        .map(|event| {
            let mut value = event.to_json();
            value["id"] = json!(event.msg_id);
            value["root_message_id"] = json!(event.root_msg_id);
            value["role"] = json!(event.sender);
            value["timestamp"] = json!(event.timestamp_ms);
            value
        })
        .collect();
    json!({
        "room_id":room.room_id,"default_role":room.default_role,"participants":participants,
        "messages":messages,"events":messages,"seq":events.last().map_or(0, |event| event.seq)
    })
}

fn review_file(store: &AdeStore, id: &str, plan_rev: u64, digest: &str) -> PathBuf {
    let key = ade_core::sha256_hex(format!("{id}:{plan_rev}:{digest}").as_bytes());
    store.ade_dir.join(format!("review-{key}.json"))
}

fn collect_reviews(store: &AdeStore, payload: &mut Value) -> AdeResult<()> {
    for item in payload.as_array_mut().into_iter().flatten() {
        if let (Some(id), Some(plan_rev), Some(sha)) = (
            item["id"].as_str(),
            item["evidence"]["plan_rev"].as_u64(),
            item["evidence"]["patch_sha256"].as_str(),
        ) {
            match read_json(&review_file(store, id, plan_rev, sha)) {
                Ok(review) => item["evidence"]["blind_review"] = review,
                Err(err) if err.kind == Kind::NotFound => (),
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

fn decorate_workflow(store: &AdeStore, state: &WorkflowState) -> AdeResult<Value> {
    let mut payload = state.to_json();
    collect_reviews(store, &mut payload["quick_tasks"])?;
    if let Some(plan) = &state.plan {
        payload["plan"]["content"] = plan.goal.clone().into();
        let approved = is_plan_approved(plan);
        payload["plan"]["approved"] = approved.into();
        payload["plan"]["approved_rev"] = if approved {
            plan.rev.into()
        } else {
            Value::Null
        };
        collect_reviews(store, &mut payload["plan"]["todos"])?;
    }
    Ok(payload)
}

fn workflow_data(store: &AdeStore, state: &WorkflowState) -> AdeResult<Value> {
    let payload = decorate_workflow(store, state)?;
    Ok(
        json!({"plan":payload["plan"],"quick_tasks":payload["quick_tasks"],
        "workflow_mode":state.active_tier.as_str(),"workflow":payload}),
    )
}

fn trim_quick_history(payload: &mut Value) -> AdeResult<()> {
    const MAX_TASKS: usize = 32;
    const MAX_BYTES: usize = 64 * 1024;
    if let Some(tasks) = payload["quick_tasks"].as_array_mut() {
        let mut count = 0;
        let mut remaining = MAX_BYTES;
        for task in tasks.iter().rev().take(MAX_TASKS) {
            let bytes = serde_json::to_vec(task).map_err(io_error)?.len();
            let Some(left) = remaining.checked_sub(bytes) else {
                break;
            };
            remaining = left;
            count += 1;
        }
        tasks.drain(..tasks.len() - count);
    }
    Ok(())
}

fn plan_snapshot(store: &AdeStore, since: Option<u64>) -> AdeResult<Value> {
    let (rev, mut state) = if let Some(mut envelope) = store.read_versioned(WORKFLOW_FILE)? {
        if since == Some(envelope.rev) {
            return Ok(snapshot(Value::Null, envelope.rev, since));
        }
        trim_quick_history(&mut envelope.payload)?;
        (envelope.rev, WorkflowState::from_json(&envelope.payload)?)
    } else {
        (0, WorkflowState::default())
    };
    state.reconcile_orphans(pid_alive);
    let mut workflow = decorate_workflow(store, &state)?;
    trim_quick_history(&mut workflow)?;
    let quick_tasks = workflow
        .as_object_mut()
        .expect("workflow object")
        .remove("quick_tasks")
        .expect("quick task history");
    Ok(snapshot(
        json!({
            "plan":workflow["plan"],"quick_tasks":quick_tasks,
            "workflow_mode":state.active_tier.as_str(),"workflow":workflow
        }),
        rev,
        since,
    ))
}

fn room_snapshot(store: &AdeStore, args: &Value, ids: &[String]) -> AdeResult<Value> {
    let id = room_id(args)?;
    let room = match RoomState::open(store, id, ids) {
        Err(err) if ids.is_empty() && err.kind == Kind::InvalidInput => {
            return Ok(snapshot(
                json!({"room_id":id,"participants":[],"events":[],"seq":0}),
                0,
                args["since_rev"].as_u64(),
            ));
        }
        other => other?,
    };
    let since = args["since_seq"].as_u64().unwrap_or(0);
    let events = room_events(store, id, since, false, None)?;
    let mut value = room_data(&room, &events);
    value["seq"] = events.last().map_or(since, |event| event.seq).into();
    let rev = revision(&serde_json::to_vec(&value).map_err(io_error)?);
    Ok(snapshot(value, rev, args["since_rev"].as_u64()))
}

fn workflow_change(
    store: &AdeStore,
    args: &Value,
    change: impl FnOnce(&mut WorkflowState) -> AdeResult<()>,
) -> AdeResult<VersionedEnvelope> {
    WorkflowState::update(
        store,
        args["expected_rev"].as_u64(),
        args["request_id"].as_str(),
        change,
    )
}

fn patch_args(args: &Value) -> AdeResult<(&str, bool)> {
    let id = args["task_id"]
        .as_str()
        .or_else(|| args["todo_id"].as_str())
        .or_else(|| args["id"].as_str())
        .ok_or_else(|| invalid("task_id or todo_id is required"))?;
    Ok((
        safe_id(id)?,
        args["is_quick"]
            .as_bool()
            .unwrap_or_else(|| id.starts_with("quick-")),
    ))
}

fn plan_input(args: &Value) -> AdeResult<AdePlan> {
    let mut plan = args.get("plan").unwrap_or(args).clone();
    if !plan.is_object() {
        return Err(invalid("plan must be an object"));
    }
    plan["rev"] = 0.into();
    plan["plan_sha256"] = "".into();
    plan["approval"] = Value::Null;
    if let Some(items) = plan["todos"].as_array_mut() {
        for item in items {
            if !item.is_object() {
                return Err(invalid("todo must be an object"));
            }
            item["status"] = "pending".into();
            for field in [
                "claimed_by",
                "worker_pid",
                "session_id",
                "patch_path",
                "evidence",
                "fix_attempts",
                "claim_generation",
                "open_risks",
            ] {
                item.as_object_mut().expect("todo object").remove(field);
            }
        }
    }
    AdePlan::from_json(&plan)
}

struct VerifyTree {
    root: PathBuf,
    _scratch: crate::sandbox::PrivateIndex,
    path: PathBuf,
}

impl VerifyTree {
    fn new(root: &Path, commit: &str) -> AdeResult<Self> {
        let scratch = crate::sandbox::PrivateIndex::new().map_err(io_error)?;
        let path = scratch.dir.join("worktree");
        git(
            root,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path.to_str()
                    .ok_or_else(|| invalid("worktree path must be UTF-8"))?,
                commit,
            ],
            4096,
        )?;
        Ok(Self {
            root: root.into(),
            _scratch: scratch,
            path,
        })
    }
}

impl Drop for VerifyTree {
    fn drop(&mut self) {
        if let Err(err) = git(
            &self.root,
            &[
                "worktree",
                "remove",
                "--force",
                self.path.to_str().expect("validated worktree path"),
            ],
            4096,
        ) {
            eprintln!("ADE worktree cleanup: {err}");
        }
    }
}

fn verify_task(root: &Path, store: &AdeStore, args: &Value) -> AdeResult<Value> {
    verify_task_for_claim(root, store, args, None)
}

fn verify_task_for_claim(
    root: &Path,
    store: &AdeStore,
    args: &Value,
    lease: Option<(u64, u64)>,
) -> AdeResult<Value> {
    let (id, quick) = patch_args(args)?;
    let (_, state) = workflow_projection(store)?;
    let task = task(&state, id, quick)?;
    if lease.is_some_and(|lease| lease != (task.rev, task.claim_generation)) {
        return Err(conflict("task was claimed again before verification"));
    }
    let command = task
        .verify
        .ok_or_else(|| invalid("task has no frozen verification command"))?;
    validate_verify_command(Some(command))?;
    if args["verify_command"]
        .as_str()
        .is_some_and(|sent| sent != command)
    {
        return Err(conflict(
            "verification command differs from the frozen command",
        ));
    }
    let approved_base = if quick {
        None
    } else {
        let plan = state.plan.as_ref().expect("todo plan");
        if !is_plan_approved(plan) {
            return Err(conflict("verification requires an approved plan"));
        }
        plan.approval
            .as_ref()
            .and_then(|approval| approval.base_tree_oid.as_deref())
    };
    if !(matches!(task.status, TodoStatus::Claimed | TodoStatus::Verifying)
        || quick && task.status == TodoStatus::Ready)
    {
        return Err(conflict("task is not ready for verification"));
    }
    let source = args["patch_path"]
        .as_str()
        .or(task.patch_path)
        .ok_or_else(|| invalid("patch_path is required"))?;
    let patch = Patch::read(root, &root.join(source))?;
    task.check_paths(root, &patch.paths())?;
    let commit = head(root)?;
    let worktree = VerifyTree::new(root, &commit)?;
    let base = tree(&worktree.path)?;
    if approved_base.is_some_and(|oid| oid != base)
        || args["base_tree_oid"]
            .as_str()
            .is_some_and(|oid| oid != base)
    {
        return Err(conflict("base tree differs from the checkout"));
    }
    patch.apply(&worktree.path, false)?;
    git(&worktree.path, &["add", "-N", "--all"], 1024)?;
    let verified_patch = patch.index.dir.join("input.patch");
    let evidence = run_deterministic_verify(
        &worktree.path,
        id,
        task.rev,
        &base,
        task.scope,
        command,
        &verified_patch,
        args.get("open_risks_and_untested")
            .or_else(|| args.get("open_risks"))
            .map_or_else(|| task.open_risks.to_vec(), csv),
    )?;
    let patch_name = format!("patch-{}-{}.patch", id, crate::stream::next_call_id());
    let durable_patch = store.ade_dir.join(patch_name);
    write_bytes(&durable_patch, &patch.bytes)?;
    let durable_path = durable_patch
        .to_str()
        .ok_or_else(|| invalid("patch path must be UTF-8"))?;
    let mut recorded = None;
    let update = workflow_change(store, args, |current| {
        let current_task = crate::ade::task(current, id, quick)?;
        if current_task.rev != task.rev
            || current_task.verify != Some(command)
            || (!quick
                && current
                    .plan
                    .as_ref()
                    .and_then(|plan| plan.approval.as_ref())
                    .and_then(|approval| approval.base_tree_oid.as_deref())
                    != approved_base)
        {
            return Err(conflict("task changed during verification"));
        }
        recorded = Some(current.record_evidence(
            id,
            evidence.clone(),
            root,
            quick,
            task.claim_generation,
        )?);
        if quick {
            current
                .quick_tasks
                .iter_mut()
                .find(|item| item.id == id)
                .expect("quick target")
                .patch_path = Some(durable_path.into());
        } else {
            current
                .plan
                .as_mut()
                .expect("todo plan")
                .todos
                .iter_mut()
                .find(|item| item.id == id)
                .expect("todo target")
                .patch_path = Some(durable_path.into());
        }
        Ok(())
    });
    if update.is_err() || recorded.is_none() {
        fs::remove_file(&durable_patch).map_err(io_error)?;
    }
    let envelope = update?;
    if let Some(status) = recorded {
        Ok(
            json!({"task_id":id,"rev":envelope.rev,"status":status.as_str(),"evidence":evidence.to_json()}),
        )
    } else {
        let replay = WorkflowState::from_json(&envelope.payload)?;
        let evidence = crate::ade::task(&replay, id, quick)?
            .evidence
            .ok_or_else(|| conflict("verification request was already used"))?;
        Ok(json!({"task_id":id,"rev":envelope.rev,"evidence":evidence.to_json()}))
    }
}

fn patch_preview(root: &Path, store: &AdeStore, args: &Value) -> AdeResult<Value> {
    let (id, quick) = patch_args(args)?;
    let (_, state) = workflow(store)?;
    let task = task(&state, id, quick)?;
    let expected = required(args, "patch_sha256")?;
    let patch = task.checked_patch(root, expected)?;
    let diff = String::from_utf8_lossy(&patch.bytes);
    Ok(
        json!({"task_id":id,"patch_sha256":patch.sha,"patch":diff, "patch_lossy":matches!(diff, std::borrow::Cow::Owned(_)),
        "changed_files_stat":patch.stats.iter().map(FileStat::to_json).collect::<Vec<_>>()}),
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Host {
    Daemon,
    Offline,
}

fn run_model(
    root: &Path,
    args: &Value,
    text: &str,
    mode: &str,
    timeout_ms: u64,
    keep_session: bool,
    cancel: Arc<AtomicBool>,
) -> AdeResult<(String, Option<String>)> {
    let mut request = json!({
        "cwd":root,"prompt":text,"mode":mode,"worktree":false,"timeout_ms":timeout_ms,
        "max_chars":6000,"keep_session":keep_session
    });
    for key in [
        "harness",
        "provider",
        "model",
        "effort",
        "session_id",
        "project_rules",
    ] {
        if let Some(field) = args.get(key).filter(|value| !value.is_null()) {
            request[key] = field.clone();
        }
    }
    let _guard = crate::mcp_server::try_admit_dispatch(&request).map_err(conflict)?;
    let (failed, report) = crate::harness::execute_dispatch(&request, cancel);
    if failed {
        return Err(io_error(report));
    }
    let sid = report
        .lines()
        .next()
        .and_then(|line| line.strip_prefix('['))
        .and_then(|line| line.strip_suffix(']'))
        .and_then(|line| {
            line.split(" | ")
                .find_map(|field| field.strip_prefix("session_id="))
        })
        .map(str::to_owned);
    let body = report
        .split_once("\n\n")
        .map_or(report.as_str(), |(_, body)| body);
    Ok((body.trim().into(), sid))
}

fn isolated_model(
    root: &Path,
    mut args: Value,
    text: &str,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
) -> AdeResult<String> {
    args.as_object_mut()
        .expect("model arguments")
        .remove("session_id");
    args["project_rules"] = "off".into();
    // Resolve workspace configuration before running with an empty working directory.
    let catalog = crate::harness::catalog::scan_inventories(root, false);
    let ready = crate::harness::registry()
        .into_iter()
        .filter(|adapter| adapter.is_available())
        .map(|adapter| adapter.id().to_owned())
        .collect();
    let selection = crate::harness::catalog::resolve_route(
        args["harness"].as_str(),
        args["provider"].as_str(),
        args["model"].as_str(),
        false,
        &catalog,
        &ready,
    )
    .map_err(io_error)?;
    args["harness"] = selection.harness.into();
    args["provider"] = json!(selection.provider);
    args["model"] = json!(selection.model);
    let scratch = crate::sandbox::PrivateIndex::new().map_err(io_error)?;
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    if remaining == 0 {
        return Err(conflict("model request timed out before launch"));
    }
    run_model(&scratch.dir, &args, text, "plan", remaining, false, cancel).map(|(text, _)| text)
}

fn remote_prompt(root: &Path, args: &Value, prompt: &RedactedRemotePrompt) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let deadline = Instant::now() + Duration::from_millis(prompt.timeout_ms);
    let root = root.to_path_buf();
    let args = args.clone();
    let text = format!("{}\n\n{}", prompt.system_prompt, prompt.user_prompt);
    let slot = match WorkerSlot::acquire() {
        Ok(slot) => slot,
        Err(err) => {
            eprintln!("ADE prompt worker: {err}");
            return None;
        }
    };
    if let Err(err) = std::thread::Builder::new()
        .name("ade-prompt".into())
        .stack_size(WORKER_STACK)
        .spawn(move || {
            let _slot = slot;
            drop(tx.send(isolated_model(&root, args, &text, deadline, worker_cancel)));
        })
    {
        eprintln!("ADE prompt worker: {err}");
        return None;
    }
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok(text)) if !text.is_empty() => Some(text),
        Ok(Ok(_)) => None,
        Ok(Err(err)) => {
            eprintln!("ADE remote prompt: {err}");
            None
        }
        Err(_) => {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            None
        }
    }
}

fn prompt_action(root: &Path, store: &AdeStore, action: &str, args: &Value) -> AdeResult<Value> {
    let draft = args["draft"]
        .as_str()
        .or_else(|| args["prompt"].as_str())
        .unwrap_or("");
    let default_cursor = args["prefix"].as_str().map_or(draft.len(), str::len);
    let cursor =
        (args["cursor"].as_u64().unwrap_or(default_cursor as u64) as usize).min(draft.len());
    let cursor = draft.floor_char_boundary(cursor);
    let stored = preferences(store)?;
    let mode = match args["mode"].as_str().or_else(|| args["strategy"].as_str()) {
        Some("quick" | "plan") if action == "prompt_complete" => {
            stored["completion_mode"].as_str().unwrap_or("local")
        }
        Some("local_template") if action == "prompt_enhance" => "local",
        Some("remote_redacted") if action == "prompt_enhance" => "remote",
        Some(mode) => mode,
        None => "local",
    };
    let active_file = args["active_file"].as_str();
    let map_slice = args["repo_map_slice"].as_str();
    let complete = action == "prompt_complete";
    let mut routing = args.clone();
    if routing["model"].is_null() {
        routing["model"] = stored["ai_completion_model"].clone();
    }
    if complete {
        ade_core::CompletionMode::parse(mode)?;
    } else if !matches!(mode, "local" | "remote") {
        return Err(invalid("enhancement mode must be local or remote"));
    }
    let ctx = AiGhostContext {
        draft: draft.into(),
        cursor,
        active_file: active_file.map(str::to_owned),
        selection: args["selection"].as_str().map(str::to_owned),
        repo_map_slice: map_slice.map(str::to_owned),
        recent_room_messages: csv(&args["recent_room_messages"]),
    };
    if complete {
        let mut input = json!({"focus":args["focus"]});
        if let Some(at) = draft[..cursor].rfind('@') {
            let prefix = &draft[at + 1..cursor];
            if !prefix.contains(char::is_whitespace) {
                input["query"] = prefix.into();
            }
        }
        let index = map_index(root, store, &input)?;
        let ids = catalog(root).ids;
        let roles = if ids.is_empty() {
            Vec::new()
        } else {
            RoomState::open(store, room_id(args)?, &ids)?
                .participants
                .into_iter()
                .map(|entry| entry.role)
                .collect()
        };
        let entries = LocalCompletionIndex::from_repo_map(&index, &roles);
        let limit = args["limit"].as_u64().unwrap_or(12).clamp(1, 40) as usize;
        let items = prompt::complete_local(draft, cursor, &entries, limit);
        let ghost = if mode == "ai_assist" {
            let secrets = crate::debug_cli::collect_secret_values([]);
            let request = prompt::build_ai_completion_prompt(&ctx, &secrets);
            remote_prompt(root, &routing, &request)
                .and_then(|text| prompt::sanitize_ghost_text(&draft[..cursor], &text))
        } else {
            None
        };
        return Ok(json!({
            "mode":if ghost.is_some() {"ai_assist"} else {"local"},
            "items":items.iter().map(ade_core::CompletionItem::to_json).collect::<Vec<_>>(),
            "ghost_text":ghost,"llm_calls":usize::from(mode == "ai_assist"),
            "fallback_used":mode == "ai_assist" && ghost.is_none()
        }));
    }
    let mut enhanced = prompt::enhance_local(draft, active_file, map_slice);
    if mode == "remote" {
        let secrets = crate::debug_cli::collect_secret_values([]);
        let request = prompt::build_remote_enhance_prompt(&ctx, &secrets);
        enhanced.redactions_applied = request.redactions_applied;
        enhanced.excluded_paths.clone_from(&request.excluded_paths);
        if let Some(result) = remote_prompt(root, &routing, &request) {
            enhanced.mode = "remote".into();
            enhanced.enhanced = result;
        } else {
            enhanced.fallback_used = true;
        }
    }
    Ok(enhanced.to_json())
}

fn aliased_str<'a>(args: &'a Value, keys: &[&str]) -> AdeResult<&'a str> {
    let key = keys
        .iter()
        .find(|key| args.get(**key).is_some())
        .unwrap_or(&keys[0]);
    required(args, key)
}

fn check_overlay_size(overlay: &Value) -> AdeResult<()> {
    if serde_json::to_vec(overlay).map_err(io_error)?.len() > 128 * 1024 {
        return Err(AdeError::new(
            Kind::BudgetExceeded,
            "LSP overlay exceeds 128 KiB",
        ));
    }
    Ok(())
}

fn overlay_update(root: &Path, store: &AdeStore, action: &str, args: &Value) -> AdeResult<Value> {
    let head = head(root)?;
    if args["head_oid"].as_str().is_some_and(|oid| oid != head) {
        return Err(conflict("LSP event belongs to a stale HEAD"));
    }
    let envelope = store.cas_update(
        OVERLAY_FILE,
        None,
        args["request_id"].as_str(),
        |mut old| {
            if old["head_oid"] != head || args["event"] == "head_changed" {
                old = json!({"head_oid":head,"files":{},"edges":[]});
            }
            if action == "map_lsp_refs" {
                let edges = args["edges"]
                    .as_array()
                    .or_else(|| args["refs"].as_array())
                    .or_else(|| args["references"].as_array())
                    .ok_or_else(|| invalid("edges must be an array"))?;
                if edges.len() > 256 {
                    return Err(AdeError::new(
                        Kind::BudgetExceeded,
                        "too many LSP references",
                    ));
                }
                let edges = edges.iter().map(|edge| {
                    let from = aliased_str(edge, &["from_file", "from_path"])?;
                    let to = aliased_str(edge, &["to_file", "to_path"])?;
                    Ok(json!({"from_file":from,"to_file":to,"kind":edge["kind"].as_str().unwrap_or("reference")}))
                }).collect::<AdeResult<Vec<_>>>()?;
                old["edges"] = edges.into();
                check_overlay_size(&old)?;
                return Ok(old);
            }
            let files = old["files"]
                .as_object_mut()
                .ok_or_else(|| invalid("invalid saved LSP overlay"))?;
            let path_from = |keys: &[&str]| -> AdeResult<&str> {
                let path = aliased_str(args, keys)?;
                if !Path::new(path)
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    || path.contains(['\\', ':'])
                {
                    return Err(invalid("expected a repo-relative LSP path"));
                }
                Ok(path)
            };
            match required(args, "event")? {
                "head_changed" => (),
                "delete" => {
                    files.remove(path_from(&["path"])?);
                }
                event @ ("rename" | "upsert") => {
                    let rename = event == "rename";
                    let path = if rename {
                        path_from(&["new_path", "to_path", "path"])?
                    } else {
                        path_from(&["path"])?
                    };
                    let old_path = if rename {
                        Some(path_from(&["old_path", "from_path"])?)
                    } else {
                        None
                    };
                    if rename && args["symbols"].is_null() {
                        if let Some(mut item) = files.remove(old_path.expect("rename source")) {
                            for symbol in item["symbols"].as_array_mut().into_iter().flatten() {
                                symbol["path"] = path.into();
                            }
                            files.insert(path.into(), item);
                        }
                        check_overlay_size(&old)?;
                        return Ok(old);
                    }
                    if let Some(old_path) = old_path {
                        files.remove(old_path);
                        if args["content_sha256"] == "" {
                            check_overlay_size(&old)?;
                            return Ok(old);
                        }
                    }
                    let digest = required(args, "content_sha256")?;
                    let version = args["doc_version"]
                        .as_i64()
                        .ok_or_else(|| invalid("doc_version is required"))?;
                    let epoch = args.get("open_epoch").map(|epoch| {
                        epoch.as_u64().ok_or_else(|| invalid("open_epoch must be an unsigned integer"))
                    }).transpose()?;
                    if let Some(item) = files.get(path) {
                        let old_epoch = item["open_epoch"].as_u64().unwrap_or(0);
                        let epoch = epoch.unwrap_or(old_epoch);
                        if epoch < old_epoch || (epoch == old_epoch
                            && item["doc_version"].as_i64().is_some_and(|old| old > version))
                        {
                            return Err(conflict("stale LSP document version"));
                        }
                    }
                    let epoch = epoch.or_else(|| files.get(path).and_then(|item| item["open_epoch"].as_u64()));
                    let symbols = args["symbols"]
                        .as_array()
                        .ok_or_else(|| invalid("symbols must be an array"))?;
                    let symbols = symbols
                        .iter()
                        .take(24)
                        .map(|item| {
                            let mut symbol = ade_core::RepoSymbol::from_json(item)?;
                            symbol.path = path.into();
                            symbol.tier = ade_core::SymbolTier::Lsp;
                            Ok(symbol.to_json())
                        })
                        .collect::<AdeResult<Vec<_>>>()?;
                    if files.len() >= 48 && !files.contains_key(path) {
                        let first = files.keys().next().expect("nonempty overlay").clone();
                        files.remove(&first);
                    }
                    files.insert(
                        path.into(),
                        json!({"content_sha256":digest,"doc_version":version,"open_epoch":epoch,"symbols":symbols,"unsaved":args["unsaved"] == true}),
                    );
                }
                _ => return Err(invalid("unknown LSP event")),
            }
            check_overlay_size(&old)?;
            Ok(old)
        },
    )?;
    Ok(json!({"rev":envelope.rev,"head_oid":head}))
}

fn wakeup_json(wakeup: &WakeupDirective) -> Value {
    json!({"role":wakeup.role,"harness":wakeup.harness,"model":wakeup.model,
        "session_id":wakeup.session_id,"session_epoch":wakeup.session_epoch,
        "run_token":wakeup.run_token,"root_msg_id":wakeup.root_msg_id,
        "incremental_from_seq":wakeup.incremental_from_seq})
}

fn wakeup_job(root: &Path, store: &AdeStore, args: &Value) -> AdeResult<Value> {
    let ids = catalog(root).ids;
    let id = room_id(args)?;
    let role = required(args, "role")?;
    let root_msg = required(args, "root_msg_id")?;
    let mut room = RoomState::open(store, id, &ids)?;
    let epoch = args["session_epoch"]
        .as_u64()
        .ok_or_else(|| invalid("session_epoch is required"))?;
    let bound_session = args["session_id"].as_str();
    let matches_session = |entry: &ade_core::room::Participant| {
        entry.role == role
            && entry.session.session_epoch == epoch
            && entry.session.bound_session_id.as_deref() == bound_session
    };
    if !room.participants.iter().any(matches_session) {
        return Err(conflict("room session changed before wakeup"));
    }
    let events = room_events(
        store,
        id,
        args["incremental_from_seq"].as_u64().unwrap_or(0),
        true,
        args["trigger_seq"].as_u64(),
    )?;
    let context_events = if bound_session.is_some() {
        &events[..]
    } else {
        &events[events.len().saturating_sub(8)..]
    };
    let mut context = String::new();
    for event in context_events {
        context.push_str(&format!(
            "{}: {}\n",
            event.sender,
            &event.content[..event.content.floor_char_boundary(4096)]
        ));
    }
    let text = format!("You are @{role} in workspace room {id}. Answer the latest human request.\nHandoff token: {}\n\n{context}",
        required(args, "run_token")?);
    let (reply, session) = run_model(
        root,
        args,
        &text,
        "plan",
        120_000,
        true,
        Arc::new(AtomicBool::new(false)),
    )?;
    RoomState::update_sessions(store, id, &ids, None, None, |current| {
        if !current.participants.iter().any(matches_session) {
            return Err(conflict(
                "room session changed while the worker was running",
            ));
        }
        if bound_session.is_none() {
            if let Some(session) = session {
                current.bind_role_session(role, session)?;
            }
        }
        current.mark_role_seen(role, events.last().map_or(0, |event| event.seq));
        Ok(())
    })?;
    let tokens_used =
        crate::usage::estimate_tokens(&text).saturating_add(crate::usage::estimate_tokens(&reply));
    let event = room.post_agent_message(store, role, root_msg, &reply, tokens_used)?;
    Ok(event.to_json())
}

static WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct WorkerSlot;

impl WorkerSlot {
    fn acquire() -> AdeResult<Self> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut count = WORKERS.load(Relaxed);
        while count < 8 {
            match WORKERS.compare_exchange_weak(count, count + 1, Relaxed, Relaxed) {
                Ok(_) => return Ok(Self),
                Err(actual) => count = actual,
            }
        }
        Err(AdeError::new(
            Kind::BudgetExceeded,
            "all ADE worker slots are in use",
        ))
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn job_file(store: &AdeStore, id: &str) -> PathBuf {
    store.ade_dir.join(format!("job-{id}.json"))
}

fn job_status(store: &AdeStore, path: &Path, persist: bool) -> AdeResult<Value> {
    let orphaned = |value: &Value| {
        value["state"] == "running"
            && value["pid"]
                .as_u64()
                .is_some_and(|pid| !pid_alive(pid as u32))
    };
    let mut value = read_json(path)?;
    if orphaned(&value) {
        let _lock = StoreLock::acquire(&store.ade_dir)?;
        value = read_json(path)?;
        if orphaned(&value) {
            value["state"] = "interrupted".into();
            if persist {
                atomic_write_json(path, &value)?;
            }
        }
    }
    Ok(value)
}

fn run_job(root: &Path, store: &AdeStore, id: &str, job: &Value) -> AdeResult<()> {
    let path = job_file(store, id);
    let pid = std::process::id();
    {
        let _lock = StoreLock::acquire(&store.ade_dir)?;
        if read_json(&path)?["state"] != "queued" {
            return Err(conflict("worker job was already started"));
        }
        atomic_write_json(&path, &json!({"state":"running","pid":pid,"job":job}))?;
    }
    let result = match required(job, "kind")? {
        "edit" => edit_job(root, store, job),
        "wakeup" => wakeup_job(root, store, job),
        "review" => review_job(root, store, job),
        _ => Err(invalid("unknown worker job")),
    };
    let _lock = StoreLock::acquire(&store.ade_dir)?;
    atomic_write_json(
        &path,
        &match result {
            Ok(result) => json!({"state":"done","job":job,"result":result}),
            Err(error) => json!({"state":"failed","job":job,"error":error.to_json()}),
        },
    )
}

fn launch(root: &Path, store: &AdeStore, job: Value, host: Host) -> AdeResult<String> {
    let slot = matches!(host, Host::Daemon)
        .then(WorkerSlot::acquire)
        .transpose()?;
    let id = crate::stream::next_call_id();
    let path = job_file(store, &id);
    atomic_write_json(&path, &json!({"state":"queued","job":job}))?;
    let start = match host {
        Host::Daemon => {
            let root = root.to_owned();
            let store = store.clone();
            let id = id.clone();
            std::thread::Builder::new()
                .name("ade-worker".into())
                .stack_size(WORKER_STACK)
                .spawn(move || {
                    let _slot = slot;
                    if let Err(err) = run_job(&root, &store, &id, &job) {
                        eprintln!("ADE worker {id}: {err}");
                    }
                })
                .map(drop)
        }
        Host::Offline => (|| {
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args(["ade", "--detached-worker", &id, "--cwd"])
                .arg(root)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // SAFETY: setsid is async-signal-safe and changes only the child.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    });
                }
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x00000008 | 0x00000200);
            }
            let mut child = cmd.spawn()?;
            std::thread::Builder::new()
                .name("ade-reap".into())
                .stack_size(WORKER_STACK)
                .spawn(move || {
                    if let Err(err) = child.wait() {
                        eprintln!("ADE worker wait: {err}");
                    }
                })
                .map(drop)
        })(),
    };
    if let Err(error) = start {
        atomic_write_json(&path, &json!({"state":"failed","error":error.to_string()}))?;
        return Err(io_error(error));
    }
    Ok(id)
}

fn export_edit(root: &Path, dest: &Path) -> AdeResult<()> {
    git(root, &["add", "-A"], 4096)?;
    let mut command = crate::sandbox::child_command("git").map_err(io_error)?;
    let output = new_file(dest)?;
    let exit = command
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
            "--",
        ])
        .stdout(output.try_clone().map_err(io_error)?)
        .status()
        .map_err(io_error)?;
    output.sync_all().map_err(io_error)?;
    if !exit.success() {
        return Err(io_error(format!("git diff exited with {exit}")));
    }
    if output.metadata().map_err(io_error)?.len() > PATCH_LIMIT as u64 {
        return Err(AdeError::new(Kind::BudgetExceeded, "patch exceeds 256 KiB"));
    }
    Ok(())
}

fn claim_quick(item: &mut QuickTask, pid: Option<u32>) -> AdeResult<()> {
    if !matches!(item.status, TodoStatus::Ready | TodoStatus::Interrupted) {
        return Err(conflict("quick task is not ready"));
    }
    item.claim_generation = next_claim_generation(item.claim_generation)?;
    item.status = TodoStatus::Claimed;
    item.worker_pid = pid;
    item.updated_at_ms = now_ms();
    Ok(())
}

fn checked_claim(
    state: &WorkflowState,
    id: &str,
    quick: bool,
    lease: (u64, u64),
    pid: Option<u32>,
) -> AdeResult<()> {
    let task = task(state, id, quick)?;
    if lease != (task.rev, task.claim_generation)
        || task.worker_pid != pid
        || !matches!(task.status, TodoStatus::Claimed | TodoStatus::Verifying)
    {
        return Err(conflict("task worker claim changed"));
    }
    Ok(())
}

fn edit_failed(
    store: &AdeStore,
    id: &str,
    quick: bool,
    lease: (u64, u64),
    pid: Option<u32>,
) -> AdeResult<()> {
    WorkflowState::update(store, None, None, |state| {
        match checked_claim(state, id, quick, lease, pid) {
            Err(err) if matches!(err.kind, Kind::Conflict | Kind::NotFound) => return Ok(()),
            result => result?,
        }
        if quick {
            let item = state
                .quick_tasks
                .iter_mut()
                .find(|item| item.id == id)
                .expect("quick target");
            item.status = TodoStatus::Failed;
            item.worker_pid = None;
            item.updated_at_ms = now_ms();
        } else {
            state.fail_todo(id)?;
        }
        Ok(())
    })?;
    Ok(())
}

fn edit_job(root: &Path, store: &AdeStore, job: &Value) -> AdeResult<Value> {
    let (id, quick) = patch_args(job)?;
    let pid = Some(std::process::id());
    let leased = WorkflowState::update(store, None, None, |state| {
        if let Some(generation) = job["claim_generation"].as_u64() {
            let rev = job["plan_rev"].as_u64().expect("queued plan revision");
            let launcher = job["claim_pid"].as_u64().map(|pid| pid as u32);
            checked_claim(state, id, quick, (rev, generation), launcher)?;
            if quick {
                let item = state
                    .quick_tasks
                    .iter_mut()
                    .find(|item| item.id == id)
                    .expect("quick target");
                item.worker_pid = pid;
            } else {
                let plan = state.plan.as_mut().expect("todo plan");
                if !is_plan_approved(plan) {
                    return Err(conflict("current plan requires approval"));
                }
                let item = plan
                    .todos
                    .iter_mut()
                    .find(|item| item.id == id)
                    .expect("todo target");
                item.worker_pid = pid;
            }
        } else {
            let item = state
                .quick_tasks
                .iter_mut()
                .find(|item| item.id == id)
                .ok_or_else(|| AdeError::new(Kind::NotFound, "unknown quick task"))?;
            claim_quick(item, pid)?;
        }
        Ok(())
    })?;
    let state = WorkflowState::from_json(&leased.payload)?;
    let task = task(&state, id, quick)?;
    let lease = (task.rev, task.claim_generation);
    let result = (|| {
        let failed = AdeStore::from_dir(store.ade_dir.join("failed-patches"))?;
        let path = failed.ade_dir.join(format!(
            "{id}-{}-{}.patch",
            now_ms(),
            crate::stream::next_call_id()
        ));
        let commit = head(root)?;
        let checkout = VerifyTree::new(root, &commit)?;
        let base = tree(&checkout.path)?;
        if !quick
            && state
                .plan
                .as_ref()
                .and_then(|plan| plan.approval.as_ref())
                .and_then(|approval| approval.base_tree_oid.as_deref())
                != Some(base.as_str())
        {
            return Err(conflict("checkout differs from the approved baseline"));
        }
        let text = format!(
            "{}

Edit only within this workspace scope: {}.",
            task.requirement,
            task.scope.to_json()
        );
        let mut args = job.clone();
        args["session_id"] = json!(task.session_id);
        let (_, sid) = run_model(
            &checkout.path,
            &args,
            &text,
            "write",
            600_000,
            true,
            Arc::new(AtomicBool::new(false)),
        )?;
        let verified = (|| {
            let exported = export_edit(&checkout.path, &path);
            WorkflowState::update(store, None, None, |state| {
                checked_claim(state, id, quick, lease, pid)?;
                if quick {
                    let item = state
                        .quick_tasks
                        .iter_mut()
                        .find(|item| item.id == id)
                        .expect("quick target");
                    if sid.is_some() {
                        item.session_id = sid;
                    }
                    item.status = TodoStatus::Verifying;
                } else {
                    let plan = state.plan.as_mut().expect("todo plan");
                    let item = plan
                        .todos
                        .iter_mut()
                        .find(|item| item.id == id)
                        .expect("todo target");
                    if sid.is_some() {
                        item.session_id = sid;
                    }
                    item.status = TodoStatus::Verifying;
                }
                Ok(())
            })?;
            exported?;
            verify_task_for_claim(
                root,
                store,
                &json!({"task_id":id,"is_quick":quick,"patch_path":path,"base_tree_oid":base}),
                Some(lease),
            )
        })();
        match verified {
            Ok(value) => {
                fs::remove_file(&path).map_err(io_error)?;
                Ok(value)
            }
            Err(err) => {
                if object(&path)?.is_none() {
                    write_bytes(&path, err.message.as_bytes())?;
                }
                Err(AdeError::new(
                    err.kind,
                    format!("{}; saved edit recovery at {}", err.message, path.display()),
                ))
            }
        }
    })();
    if result.is_err() {
        edit_failed(store, id, quick, lease, pid)?;
    }
    result
}

fn review_job(root: &Path, store: &AdeStore, args: &Value) -> AdeResult<Value> {
    let (id, quick) = patch_args(args)?;
    let (_, state) = workflow(store)?;
    let task = task(&state, id, quick)?;
    let evidence = task
        .evidence
        .ok_or_else(|| conflict("blind review requires recorded evidence"))?;
    if args["plan_rev"].as_u64() != Some(evidence.plan_rev) {
        return Err(conflict(
            "blind review belongs to a different plan revision",
        ));
    }
    let patch = task.checked_patch(root, required(args, "patch_sha256")?)?;
    let diff = String::from_utf8_lossy(&patch.bytes);
    let text = ade_core::room::build_blind_review_prompt(task.requirement, &diff, evidence);
    let reply = isolated_model(
        root,
        args.clone(),
        &text,
        Instant::now() + Duration::from_secs(120),
        Arc::new(AtomicBool::new(false)),
    )?;
    let result = json!({"task_id":id,"plan_rev":evidence.plan_rev,"patch_sha256":evidence.patch_sha256,"review":reply});
    WorkflowState::update(store, None, None, |current| {
        let target = crate::ade::task(current, id, quick)?;
        if target.rev != evidence.plan_rev
            || target
                .evidence
                .is_none_or(|card| card.patch_sha256 != evidence.patch_sha256)
        {
            return Err(conflict("task evidence changed during blind review"));
        }
        atomic_write_json(
            &review_file(store, id, evidence.plan_rev, &evidence.patch_sha256),
            &result,
        )
    })?;
    Ok(result)
}

fn quick_start(root: &Path, store: &AdeStore, args: &Value, host: Host) -> AdeResult<Value> {
    let prompt = required(args, "prompt")?;
    let id = format!("quick-{}", crate::stream::next_call_id());
    let scope = ScopePolicy {
        allowed_paths: csv(&args["allowed_paths"]),
        protected_paths: csv(&args["protected_paths"]),
        enforce: args
            .get("allowed_paths")
            .is_some_and(|paths| !csv(paths).is_empty()),
    };
    let verify = args["verify_command"]
        .as_str()
        .or_else(|| args["verify"].as_str())
        .unwrap_or("git diff HEAD --check");
    validate_verify_command(Some(verify))?;
    let session_id = explicit_session(&args["session_id"])?;
    let task = QuickTask {
        id: id.clone(),
        session_id,
        title: args["title"]
            .as_str()
            .unwrap_or(prompt.lines().next().expect("prompt"))
            .chars()
            .take(120)
            .collect(),
        prompt: prompt.into(),
        scope,
        verify_command: Some(verify.into()),
        status: TodoStatus::Ready,
        created_at_ms: now_ms(),
        updated_at_ms: now_ms(),
        ..QuickTask::default()
    };
    let mut created = false;
    let envelope = workflow_change(store, args, |state| {
        state.active_tier = ExecutionTier::Quick;
        state.quick_tasks.push(task);
        created = true;
        Ok(())
    })?;
    if !created {
        let existing = WorkflowState::from_json(&envelope.payload)?;
        return Ok(json!({"rev":envelope.rev,"workflow":existing.to_json(),"duplicate":true}));
    }
    let mut job = args.clone();
    job["kind"] = "edit".into();
    job["claim_generation"] = Value::Null;
    job["task_id"] = id.clone().into();
    job["is_quick"] = true.into();
    let started = launch(root, store, job, host);
    if started.is_err() {
        WorkflowState::update(store, None, None, |state| {
            if let Some(item) = state
                .quick_tasks
                .iter_mut()
                .find(|item| item.id == id && item.status == TodoStatus::Ready)
            {
                item.status = TodoStatus::Failed;
                item.updated_at_ms = now_ms();
            }
            Ok(())
        })?;
    }
    Ok(json!({"task_id":id,"job_id":started?,"status":"ready","rev":envelope.rev}))
}

fn explicit_session(session: &Value) -> AdeResult<Option<String>> {
    if session.is_null() {
        return Ok(None);
    }
    let id = session
        .as_str()
        .ok_or_else(|| invalid("session_id must be a string"))?;
    let mut binding = ade_core::SessionBinding::default();
    binding.bind(id.into(), false)?;
    Ok(binding.bound_session_id)
}

fn claim_task(root: &Path, store: &AdeStore, args: &Value, host: Host) -> AdeResult<Value> {
    let (id, _) = patch_args(args)?;
    let quick = args["is_quick"] == true;
    let run = args["run"] == true;
    let pid = args["worker_pid"]
        .as_u64()
        .map(u32::try_from)
        .transpose()
        .map_err(|_| invalid("worker_pid is out of range"))?;
    let mut claimed = false;
    let envelope = workflow_change(store, args, |state| {
        state.reconcile_orphans(pid_alive);
        let previous = task(state, id, quick)?;
        let mut bound = explicit_session(&args["session_id"])?;
        if bound.is_none() {
            bound = explicit_session(&json!(previous.session_id))?;
        }
        let pid = if run { Some(std::process::id()) } else { pid };
        if quick {
            let item = state
                .quick_tasks
                .iter_mut()
                .find(|item| item.id == id)
                .expect("quick target");
            claim_quick(item, pid)?;
            item.session_id = bound;
        } else {
            state.claim_todo(
                id,
                args["worker_id"]
                    .as_str()
                    .unwrap_or(if run { "ade" } else { "human" }),
                pid,
                root,
            )?;
            let plan = state.plan.as_mut().expect("todo plan");
            let item = plan
                .todos
                .iter_mut()
                .find(|item| item.id == id)
                .expect("todo target");
            item.session_id = bound;
        }
        claimed = true;
        Ok(())
    })?;
    if run && claimed {
        let state = WorkflowState::from_json(&envelope.payload)?;
        let task = task(&state, id, quick)?;
        let mut job = args.clone();
        job["kind"] = "edit".into();
        job["is_quick"] = quick.into();
        job["session_id"] = json!(task.session_id);
        job["claim_generation"] = task.claim_generation.into();
        job["claim_pid"] = json!(task.worker_pid);
        job["plan_rev"] = task.rev.into();
        let started = launch(root, store, job, host);
        if started.is_err() {
            edit_failed(
                store,
                id,
                quick,
                (task.rev, task.claim_generation),
                task.worker_pid,
            )?;
        }
        return Ok(json!({"todo_id":id,"job_id":started?,"status":"queued","rev":envelope.rev}));
    }
    Ok(json!({"todo_id":id,"rev":envelope.rev,"workflow":envelope.payload,"duplicate":!claimed}))
}

fn room_action(
    root: &Path,
    store: &AdeStore,
    action: &str,
    args: &Value,
    host: Host,
) -> AdeResult<Value> {
    let ids = catalog(root).ids;
    let id = room_id(args)?;
    let mut room = RoomState::open(store, id, &ids)?;
    match action {
        "room_attach" | "room_clear" => {
            let envelope = RoomState::update_sessions(
                store,
                id,
                &ids,
                args["expected_rev"].as_u64(),
                args["request_id"].as_str(),
                |room| {
                    if action == "room_attach" {
                        let role = args["role"]
                            .as_str()
                            .unwrap_or(&room.default_role)
                            .to_owned();
                        let harness = args["harness"]
                            .as_str()
                            .or_else(|| {
                                room.participants
                                    .iter()
                                    .find(|entry| entry.role == role)
                                    .map(|entry| entry.harness.as_str())
                            })
                            .or_else(|| ids.first().map(String::as_str))
                            .ok_or_else(|| invalid("harness is required"))?;
                        if !ids.iter().any(|id| id == harness) {
                            return Err(invalid("harness is not available"));
                        }
                        room.attach_external_session(
                            &role,
                            harness.into(),
                            args["model"].as_str().map(str::to_owned),
                            required(args, "session_id")?.into(),
                        )
                    } else {
                        if let Some(role) = args["role"].as_str() {
                            room.clear_role_session(role, now_ms())?;
                        } else {
                            room.clear_all_sessions(now_ms());
                        }
                        Ok(())
                    }
                },
            )?;
            let mut result = envelope.payload;
            result["rev"] = envelope.rev.into();
            result["room_id"] = id.into();
            Ok(result)
        }
        "room_handoff" => {
            let wake = room.request_structured_handoff(
                required(args, "run_token")?,
                required(args, "from_role")?,
                required(args, "to_role")?,
            )?;
            let mut value = wakeup_json(&wake);
            value["room_id"] = id.into();
            value["kind"] = "wakeup".into();
            let job_id = launch(root, store, value.clone(), host)?;
            value["job_id"] = job_id.into();
            Ok(value)
        }
        "room_post" | "room_wakeup" => {
            let content = if action == "room_post" {
                args["content"]
                    .as_str()
                    .or_else(|| args["message"].as_str())
                    .or_else(|| args["text"].as_str())
                    .ok_or_else(|| invalid("content is required"))?
                    .to_owned()
            } else {
                let role = required(args, "role")?;
                if !room.participants.iter().any(|entry| entry.role == role) {
                    return Err(invalid("unknown room role"));
                }
                if let Some(msg_id) = args["msg_id"]
                    .as_str()
                    .or_else(|| args["message_id"].as_str())
                {
                    let after = msg_id
                        .strip_prefix("msg-")
                        .and_then(|seq| seq.parse::<u64>().ok())
                        .map_or(0, |seq| seq.saturating_sub(1));
                    let events = room_events(store, id, after, false, None)?;
                    if !events.iter().any(|event| {
                        event.msg_id == msg_id
                            && event
                                .suggested_mentions
                                .iter()
                                .any(|mention| mention == role)
                    }) {
                        return Err(invalid("role was not suggested by this message"));
                    }
                }
                format!("@{role} Please respond to the preceding room discussion.")
            };
            if content.trim().is_empty() || content.len() > 16 * 1024 {
                return Err(invalid("room message must contain 1 to 16 KiB of text"));
            }
            let (event, wakeups) = room.post_human_message(
                store,
                &content,
                args["client_msg_id"]
                    .as_str()
                    .or_else(|| args["request_id"].as_str()),
                args["allow_broadcast_all"] == true,
            )?;
            let mut scheduled = Vec::new();
            for wake in &wakeups {
                let mut value = wakeup_json(wake);
                value["trigger_seq"] = event.seq.into();
                value["room_id"] = id.into();
                value["kind"] = "wakeup".into();
                let job_id = launch(root, store, value.clone(), host)?;
                value["job_id"] = job_id.into();
                scheduled.push(value);
            }
            Ok(json!({"event":event.to_json(),"wakeups":scheduled,"seq":event.seq}))
        }
        _ => Err(invalid("unknown room action")),
    }
}

fn execute(root: &Path, action: &str, args: &Value, host: Host) -> AdeResult<Value> {
    if !args.is_object() {
        return Err(invalid("ADE arguments must be an object"));
    }
    let store = AdeStore::open(root)?;
    match action {
        "ade_map" => map_snapshot(root, &store, args),
        "ade_plan" => {
            let (rev, state) = workflow_projection(&store)?;
            Ok(snapshot(
                workflow_data(&store, &state)?,
                rev,
                args["since_rev"].as_u64(),
            ))
        }
        "ade_room" => room_snapshot(&store, args, &catalog(root).ids),
        "state" | "bootstrap" => {
            let (workflow_rev, state) = workflow_projection(&store)?;
            let discovered = catalog(root);
            let room = room_snapshot(&store, &json!({"room_id":room_id(args)?}), &discovered.ids)?;
            let mut value = workflow_data(&store, &state)?;
            value["workflow_rev"] = workflow_rev.into();
            value["room"] = room;
            value["head_oid"] = head(root)?.into();
            value["preferences"] = preferences(&store)?;
            value["workflow_mode"] = value["preferences"]["active_tier"].clone();
            let rev = revision(&serde_json::to_vec(&value).map_err(io_error)?);
            if action == "bootstrap" {
                let models: std::collections::BTreeSet<_> = discovered
                    .listing
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|entry| entry["models"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .collect();
                value["models"] = json!(models);
                value["harnesses"] = discovered.listing;
                value["single_harness_mode"] = (discovered.ids.len() <= 1).into();
            }
            Ok(snapshot(value, rev, args["since_rev"].as_u64()))
        }
        "preferences_get" => preferences(&store),
        "preferences_save" => save_preferences(&store, args),
        "map_lsp_sync" | "map_lsp_refs" => overlay_update(root, &store, action, args),
        "quick" => quick_start(root, &store, args, host),
        "plan_upsert" | "plan_approve" => {
            let plan = (action == "plan_upsert")
                .then(|| plan_input(args))
                .transpose()?;
            let base_tree = (action == "plan_approve").then(|| tree(root)).transpose()?;
            let editor = action == "plan_approve" && args.get("plan_id").is_some();
            let store_rev = if editor {
                None
            } else {
                args["expected_rev"].as_u64()
            };
            let envelope =
                WorkflowState::update(&store, store_rev, args["request_id"].as_str(), |state| {
                    if let Some(plan) = plan {
                        return state.upsert_plan(plan, root);
                    }
                    if let Some(plan) = state.plan.as_ref() {
                        let plan_rev = args["expected_plan_rev"].as_u64().or_else(|| {
                            if editor {
                                args["expected_rev"].as_u64()
                            } else {
                                None
                            }
                        });
                        if plan_rev.is_some_and(|rev| rev != plan.rev)
                            || args["plan_id"].as_str().is_some_and(|id| id != plan.id)
                            || args["plan_sha256"]
                                .as_str()
                                .is_some_and(|hash| hash != plan.plan_sha256)
                        {
                            return Err(conflict("plan changed before approval"));
                        }
                        if let Some(content) = args["content"]
                            .as_str()
                            .filter(|content| *content != plan.goal)
                        {
                            let mut next = plan.clone();
                            next.goal = content.into();
                            for todo in &mut next.todos {
                                todo.status = TodoStatus::Pending;
                                todo.claimed_by = None;
                                todo.worker_pid = None;
                                todo.session_id = None;
                                todo.patch_path = None;
                                todo.evidence = None;
                                todo.fix_attempts = 0;
                            }
                            state.upsert_plan(next, root)?;
                        }
                    }
                    state
                        .approve_plan(
                            args["approved_by"]
                                .as_str()
                                .or_else(|| args["approver"].as_str())
                                .unwrap_or("human"),
                            now_ms(),
                            base_tree.as_deref().expect("approval base tree"),
                        )
                        .map(drop)
                })?;
            let mut result = workflow_data(&store, &WorkflowState::from_json(&envelope.payload)?)?;
            result["rev"] = envelope.rev.into();
            Ok(result)
        }
        "todo_claim" => claim_task(root, &store, args, host),
        "todo_verify" => verify_task(root, &store, args),
        "blind_review" => {
            let (id, quick) = patch_args(args)?;
            let (_, state) = workflow(&store)?;
            let evidence = task(&state, id, quick)?
                .evidence
                .ok_or_else(|| conflict("blind review requires recorded evidence"))?;
            if args["patch_sha256"]
                .as_str()
                .is_some_and(|sha| sha != evidence.patch_sha256)
            {
                return Err(conflict("blind review requested for a different patch"));
            }
            let mut job = args.clone();
            job["patch_sha256"] = evidence.patch_sha256.clone().into();
            job["plan_rev"] = evidence.plan_rev.into();
            job["kind"] = "review".into();
            job.as_object_mut()
                .expect("job arguments")
                .remove("session_id");
            if job["harness"].is_null() {
                let ids = catalog(root).ids;
                let room = RoomState::open(&store, room_id(args)?, &ids)?;
                if let Some(reviewer) = room
                    .participants
                    .iter()
                    .find(|entry| entry.role == "reviewer")
                {
                    job["harness"] = reviewer.harness.clone().into();
                    job["model"] = json!(reviewer.model);
                }
            }
            let job_id = launch(root, &store, job, host)?;
            Ok(json!({"task_id":id,"job_id":job_id}))
        }
        "room_post" | "room_clear" | "room_attach" | "room_handoff" | "room_wakeup" => {
            room_action(root, &store, action, args, host)
        }
        "patch_preview" => patch_preview(root, &store, args),
        "patch_apply" => {
            let (id, quick) = patch_args(args)?;
            let digest = args["expected_patch_sha256"]
                .as_str()
                .or_else(|| args["patch_sha256"].as_str())
                .ok_or_else(|| invalid("patch_sha256 is required"))?;
            apply_patch_transaction(root, id, digest, quick)
        }
        "patch_rollback" => {
            let (id, _) = patch_args(args)?;
            if let Some(backup) = args["backup_id"].as_str() {
                rollback_patch_transaction(root, id, backup)
            } else {
                rollback_patch(root, id, None, args["patch_sha256"].as_str())
            }
        }
        "prompt_complete" | "prompt_enhance" => prompt_action(root, &store, action, args),
        "job" => {
            let id = safe_id(required(args, "job_id")?)?;
            job_status(&store, &job_file(&store, id), false)
        }
        _ => Err(invalid(format!("unknown ADE action: {action}"))),
    }
}

pub(crate) fn mcp_status(args: &Value) -> AdeResult<Value> {
    let root = workspace(Path::new(args["cwd"].as_str().unwrap_or(".")))?;
    let view = required(args, "view")?;
    if view == "ade_plan" {
        return plan_snapshot(&AdeStore::open(&root)?, args["since_rev"].as_u64());
    }
    execute(&root, view, args, Host::Offline)
}

pub(crate) fn mcp_dispatch(args: &Value) -> AdeResult<Value> {
    if ["manage_run", "swarm", "targets", "binding"]
        .iter()
        .any(|key| args.get(*key).is_some())
    {
        return Err(invalid(
            "ade is mutually exclusive with manage_run, swarm, targets and binding",
        ));
    }
    let mut request = args["ade"].clone();
    let action = required(&request, "action")?.to_owned();
    if !matches!(
        action.as_str(),
        "quick"
            | "plan_upsert"
            | "plan_approve"
            | "todo_claim"
            | "todo_verify"
            | "room_post"
            | "room_handoff"
            | "room_clear"
            | "room_attach"
            | "blind_review"
            | "patch_apply"
            | "patch_rollback"
    ) {
        return Err(invalid("unknown ADE dispatch action"));
    }
    for key in [
        "prompt",
        "allowed_paths",
        "harness",
        "provider",
        "model",
        "effort",
        "session_id",
    ] {
        if request.get(key).is_none() {
            if let Some(value) = args.get(key) {
                request[key] = value.clone();
            }
        }
    }
    let cwd = args["cwd"]
        .as_str()
        .or_else(|| request["cwd"].as_str())
        .unwrap_or(".");
    let root = workspace(Path::new(cwd))?;
    execute(&root, &action, &request, Host::Offline)
}

pub(crate) fn http(
    cwd: &Path,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> AdeResult<Value> {
    let action = match (method, path) {
        ("GET" | "HEAD", "bootstrap") => "bootstrap",
        ("GET" | "HEAD", "preferences") => "preferences_get",
        ("GET" | "HEAD", "state") => "state",
        ("GET" | "HEAD", "map") => "ade_map",
        ("GET" | "HEAD", "room") => "ade_room",
        ("GET" | "HEAD", "job") => "job",
        ("GET" | "HEAD", "patch/preview") => "patch_preview",
        ("POST", "preferences") => "preferences_save",
        ("POST", "map/lsp-sync") => "map_lsp_sync",
        ("POST", "map/lsp-refs") => "map_lsp_refs",
        ("POST", "room/message") => "room_post",
        ("POST", "room/handoff") => "room_handoff",
        ("POST", "room/wakeup") => "room_wakeup",
        ("POST", "room/clear") => "room_clear",
        ("POST", "room/attach") => "room_attach",
        ("POST", "quick") => "quick",
        ("POST", "plan") => "plan_upsert",
        ("POST", "plan/approve") => "plan_approve",
        ("POST", "todo/claim") => "todo_claim",
        ("POST", "todo/verify") => "todo_verify",
        ("POST", "todo/blind-review") => "blind_review",
        ("POST", "patch/apply") => "patch_apply",
        ("POST", "patch/rollback") => "patch_rollback",
        ("POST", "prompt/complete") => "prompt_complete",
        ("POST", "prompt/enhance") => "prompt_enhance",
        _ => return Err(AdeError::new(Kind::NotFound, "unknown ADE route")),
    };
    let args = if method == "POST" && !body.is_empty() {
        crate::protocol::read_json(body).map_err(|err| invalid(err.to_string()))?
    } else {
        query_args(query)?
    };
    let root = workspace(cwd)?;
    execute(&root, action, &args, Host::Daemon)
}

fn decode_query(raw: &str) -> AdeResult<String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    let hex = |b: u8| (b as char).to_digit(16).map(|n| n as u8);
    while let Some(byte) = bytes.next() {
        match byte {
            b'+' => out.push(b' '),
            b'%' => {
                let a = bytes
                    .next()
                    .and_then(hex)
                    .ok_or_else(|| invalid("invalid percent escape"))?;
                let b = bytes
                    .next()
                    .and_then(hex)
                    .ok_or_else(|| invalid("invalid percent escape"))?;
                out.push((a << 4) | b);
            }
            _ => out.push(byte),
        }
    }
    String::from_utf8(out).map_err(|_| invalid("query must be UTF-8"))
}

fn query_args(query: &str) -> AdeResult<Value> {
    let mut args = serde_json::Map::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, raw) = pair
            .split_once('=')
            .ok_or_else(|| invalid("query parameter needs a value"))?;
        let key = decode_query(key)?;
        let value = decode_query(raw)?;
        args.insert(key.clone(), parameter(&key, &value, false)?);
    }
    Ok(Value::Object(args))
}

fn parameter(key: &str, value: &str, allow_plan_file: bool) -> AdeResult<Value> {
    match key {
        "budget" | "since_rev" | "since_seq" | "cursor" | "limit" | "expected_rev"
        | "worker_pid" => value
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| invalid(format!("{key} must be an integer"))),
        "is_quick" => value
            .parse::<bool>()
            .map(Value::from)
            .map_err(|_| invalid("is_quick must be a boolean")),
        "plan" if allow_plan_file => {
            let text = if let Some(path) = value.strip_prefix('@') {
                read_json(Path::new(path))?
            } else {
                serde_json::from_str(value)
                    .map_err(|err| invalid(format!("invalid plan JSON: {err}")))?
            };
            Ok(text)
        }
        _ => Ok(value.into()),
    }
}

fn install_skills(cwd: &Path, args: &Value) -> AdeResult<Value> {
    let host = args["host"].as_str().unwrap_or("all");
    if !matches!(host, "antigravity" | "claude" | "codex" | "all") {
        return Err(invalid("host must be antigravity, claude, codex or all"));
    }
    let rel = Path::new("skills/ade-workspace/SKILL.md");
    let content = include_bytes!("../skills/ade-workspace/SKILL.md");
    let mut installed = Vec::new();
    for (name, dir) in [
        ("claude", cwd.join(".claude").join(rel)),
        ("codex", cwd.join(".agents").join(rel)),
        (
            "antigravity",
            std::env::var_os("ANTIGRAVITY_PLUGIN_DIR")
                .map_or_else(
                    || cwd.join(".gemini/antigravity/plugins/ade-workspace"),
                    PathBuf::from,
                )
                .join(rel),
        ),
    ] {
        if host == "all" || host == name {
            fs::create_dir_all(dir.parent().expect("skill directory")).map_err(io_error)?;
            let temp = dir.with_file_name(format!(".ade-{}.tmp", crate::stream::next_call_id()));
            write_bytes(&temp, content)?;
            fs::rename(&temp, &dir).map_err(io_error)?;
            installed.push(dir);
        }
    }
    Ok(json!({"installed":installed}))
}

pub fn cli(args: &[String]) -> i32 {
    match cli_result(args) {
        Ok(value) => {
            if args.first().is_some_and(|arg| arg == "map")
                && !args.iter().any(|arg| arg == "--json")
            {
                if let Some(rendered) = value["rendered"].as_str() {
                    print!("{rendered}");
                } else {
                    println!("{value}");
                }
            } else {
                println!("{value}");
            }
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn cli_result(args: &[String]) -> AdeResult<Value> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(invalid(
            "usage: ade <map|room|quick|plan|todo|prompt|patch|skills|run|job>",
        ));
    };
    let sub = args.get(1).map(String::as_str);
    let (action, skip) = match (command, sub) {
        ("map", _) => ("ade_map", 1),
        ("room", Some("status")) => ("ade_room", 2),
        ("room", Some("post")) => ("room_post", 2),
        ("room", Some("handoff")) => ("room_handoff", 2),
        ("room", Some("clear")) => ("room_clear", 2),
        ("room", Some("attach")) => ("room_attach", 2),
        ("room", Some("wakeup")) => ("room_wakeup", 2),
        ("quick" | "run", _) => ("quick", 1),
        ("plan", Some("show")) => ("ade_plan", 2),
        ("plan", Some("upsert")) => ("plan_upsert", 2),
        ("plan", Some("approve")) => ("plan_approve", 2),
        ("todo", Some("claim")) => ("todo_claim", 2),
        ("todo", Some("verify")) => ("todo_verify", 2),
        ("todo", Some("blind-review")) => ("blind_review", 2),
        ("prompt", Some("complete")) => ("prompt_complete", 2),
        ("prompt", Some("enhance")) => ("prompt_enhance", 2),
        ("patch", Some("preview")) => ("patch_preview", 2),
        ("patch", Some("apply")) => ("patch_apply", 2),
        ("patch", Some("rollback")) => ("patch_rollback", 2),
        ("skills", Some("install")) => ("skills_install", 2),
        ("job", _) => ("job", 1),
        ("--detached-worker", Some(_)) => ("detached_worker", 2),
        _ => return Err(invalid("unknown ADE subcommand")),
    };
    let mut input = json!({});
    let mut rest = args[skip..].iter();
    while let Some(flag) = rest.next() {
        let key = match flag.as_str() {
            "--json" => continue,
            "--run" | "--is-quick" | "--allow-broadcast-all" => {
                input[flag[2..].replace('-', "_")] = true.into();
                continue;
            }
            "--session" => "session_id".into(),
            "--session-id" | "--session_id" if action == "room_attach" => {
                return Err(invalid("room attach requires --session <id>"))
            }
            _ => flag
                .strip_prefix("--")
                .ok_or_else(|| invalid(format!("unexpected argument {flag}")))?
                .replace('-', "_"),
        };
        if !matches!(
            key.as_str(),
            "cwd"
                | "budget"
                | "focus"
                | "query"
                | "prompt"
                | "title"
                | "allowed_paths"
                | "protected_paths"
                | "verify"
                | "verify_command"
                | "mode"
                | "draft"
                | "cursor"
                | "active_file"
                | "selection"
                | "limit"
                | "harness"
                | "model"
                | "provider"
                | "effort"
                | "room_id"
                | "role"
                | "session_id"
                | "since_seq"
                | "since_rev"
                | "content"
                | "message"
                | "client_msg_id"
                | "run_token"
                | "from_role"
                | "to_role"
                | "msg_id"
                | "plan"
                | "approver"
                | "approved_by"
                | "plan_sha256"
                | "task_id"
                | "todo_id"
                | "id"
                | "worker_id"
                | "worker_pid"
                | "patch_path"
                | "patch_sha256"
                | "backup_id"
                | "base_tree_oid"
                | "open_risks_and_untested"
                | "open_risks"
                | "expected_rev"
                | "request_id"
                | "host"
                | "job_id"
        ) {
            return Err(invalid(format!("unknown option {flag}")));
        }
        let value = rest
            .next()
            .ok_or_else(|| invalid(format!("missing value for {flag}")))?;
        input[&key] = parameter(&key, value, true)?;
    }
    let cwd = Path::new(input["cwd"].as_str().unwrap_or("."));
    if action == "skills_install" {
        return install_skills(&cwd.canonicalize().map_err(io_error)?, &input);
    }
    let root = workspace(cwd)?;
    if action == "detached_worker" {
        let id = safe_id(sub.expect("detached worker ID"))?;
        let store = AdeStore::open(&root)?;
        let path = job_file(&store, id);
        let job = read_json(&path)?;
        run_job(&root, &store, id, &job["job"])?;
        return Ok(json!({"job_id":id}));
    }
    if action == "ade_plan" {
        reconcile_workflow(&AdeStore::open(&root)?)?;
    }
    execute(&root, action, &input, Host::Offline)
}
