use crate::{now_ms, sha256_hex, AdeError, AdeErrorKind, AdeResult, SCHEMA_VERSION};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command};
use std::sync::atomic::{AtomicU64, Ordering};

const REQUEST_LIMIT: usize = 256;
const JSONL_LINE_LIMIT: usize = 512 * 1024;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn io_error(path: &Path, error: impl std::fmt::Display) -> AdeError {
    AdeError::new(AdeErrorKind::Io, format!("{}: {error}", path.display()))
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing a symlink",
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    reject_symlink(path)?;

    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected file mode 0o600",
            ));
        }
    }
    Ok(file)
}

fn private_dir(path: &Path) -> AdeResult<()> {
    #[cfg(unix)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error(path, error)),
    }
    let meta = fs::symlink_metadata(path).map_err(|error| io_error(path, error))?;
    if !meta.is_dir() {
        return Err(io_error(path, "expected a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o777 != 0o700 {
            return Err(io_error(path, "expected directory mode 0o700"));
        }
    }
    Ok(())
}

pub fn resolve_ade_dir(workspace_root: &Path) -> AdeResult<PathBuf> {
    let root = workspace_root
        .canonicalize()
        .map_err(|error| io_error(workspace_root, error))?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["rev-parse", "--git-common-dir"])
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .map_err(|error| io_error(&root, error))?;
    let dir = if output.status.success() {
        let raw = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        #[cfg(unix)]
        let common = {
            use std::os::unix::ffi::OsStrExt;
            Path::new(std::ffi::OsStr::from_bytes(raw))
        };
        #[cfg(not(unix))]
        let common = Path::new(
            std::str::from_utf8(raw.strip_suffix(b"\r").unwrap_or(raw))
                .map_err(|error| io_error(&root, error))?,
        );
        root.join(common)
            .canonicalize()
            .map_err(|error| io_error(&root, error))?
            .join("ade")
    } else if output.stderr.starts_with(b"fatal: not a git repository") {
        let parent = std::env::temp_dir().join("ext-models-ade");
        private_dir(&parent)?;
        parent.join(&sha256_hex(root.as_os_str().as_encoded_bytes())[..16])
    } else {
        return Err(io_error(
            &root,
            String::from_utf8_lossy(&output.stderr).trim(),
        ));
    };
    private_dir(&dir)?;
    Ok(dir)
}

pub struct StoreLock {
    _file: File,
    #[cfg(not(any(unix, windows)))]
    path: PathBuf,
}

impl StoreLock {
    pub fn acquire(ade_dir: &Path) -> AdeResult<Self> {
        let path = ade_dir.join("store.lock");
        Self::lock(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                AdeError::new(AdeErrorKind::Conflict, "store is locked by another process")
            } else {
                io_error(&path, error)
            }
        })
    }

    #[cfg(unix)]
    fn lock(path: &Path) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = open_file(
            path,
            OpenOptions::new().write(true).create(true).truncate(false),
        )?;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self { _file: file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    #[cfg(windows)]
    fn lock(path: &Path) -> io::Result<Self> {
        use std::ffi::c_void;
        use std::io::Read;
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                handle: *mut c_void,
                class: i32,
                info: *const c_void,
                size: u32,
            ) -> i32;
        }

        const DELETE: u32 = 0x0001_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_DISPOSITION_INFO: i32 = 4;
        loop {
            let mut file = match open_file(
                path,
                OpenOptions::new()
                    .access_mode(GENERIC_WRITE | DELETE)
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_DELETE_ON_CLOSE),
            ) {
                Ok(mut file) => {
                    writeln!(file, "{}", process::id())?;
                    return Ok(Self { _file: file });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    match open_file(
                        path,
                        OpenOptions::new()
                            .access_mode(GENERIC_READ | DELETE)
                            .share_mode(0),
                    ) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) if error.raw_os_error() == Some(32) => {
                            return Err(io::ErrorKind::WouldBlock.into());
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) if error.raw_os_error() == Some(32) => {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                Err(error) => return Err(error),
            };
            let mut owner = String::new();
            (&mut file).take(32).read_to_string(&mut owner)?;
            if owner.trim().parse::<u32>().is_ok_and(pid_alive) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            // Mark the same file for deletion while its handle still excludes other owners.
            let delete = 1u8;
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FILE_DISPOSITION_INFO,
                    (&delete as *const u8).cast(),
                    1,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn lock(path: &Path) -> io::Result<Self> {
        let mut file = open_file(path, OpenOptions::new().write(true).create_new(true))?;
        let lock = Self {
            _file: file.try_clone()?,
            path: path.to_path_buf(),
        };
        writeln!(file, "{}", process::id())?;
        Ok(lock)
    }
}

#[cfg(not(any(unix, windows)))]
impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        pid > 0
            && pid <= i32::MAX as u32
            && (unsafe { libc::kill(pid as i32, 0) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if pid == 0 {
            return false;
        }
        let handle = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        if handle.is_null() {
            return io::Error::last_os_error().raw_os_error() != Some(87);
        }
        let alive = unsafe { WaitForSingleObject(handle, 0) } != 0;
        unsafe { CloseHandle(handle) };
        alive
    }
    #[cfg(not(any(unix, windows)))]
    {
        pid != 0
    }
}

pub fn atomic_write_json(path: &Path, value: &Value) -> AdeResult<()> {
    reject_symlink(path).map_err(|error| io_error(path, error))?;
    let temp = path.with_file_name(format!(
        ".ade-{}-{}-{}.tmp",
        process::id(),
        now_ms(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = open_file(&temp, OpenOptions::new().write(true).create_new(true))
        .map_err(|error| io_error(&temp, error))?;
    let result = (|| {
        serde_json::to_writer(&mut file, value).map_err(|error| io_error(&temp, error))?;
        file.sync_all().map_err(|error| io_error(&temp, error))?;
        drop(file);
        fs::rename(&temp, path).map_err(|error| io_error(path, error))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionedEnvelope {
    pub schema_version: u32,
    pub rev: u64,
    pub updated_at_ms: u64,
    pub recent_request_ids: Vec<String>,
    pub payload: Value,
}

impl VersionedEnvelope {
    fn from_json(path: &Path, mut value: Value) -> AdeResult<Self> {
        if value["schema_version"].as_u64() != Some(u64::from(SCHEMA_VERSION)) {
            return Err(AdeError::new(
                AdeErrorKind::Conflict,
                format!("{}: unsupported schema version", path.display()),
            ));
        }
        let invalid = || io_error(path, "invalid versioned envelope");
        let ids = value["recent_request_ids"].as_array().ok_or_else(invalid)?;
        let recent_request_ids = ids
            .iter()
            .skip(ids.len().saturating_sub(REQUEST_LIMIT))
            .map(|id| id.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect::<AdeResult<_>>()?;
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            rev: value["rev"].as_u64().ok_or_else(invalid)?,
            updated_at_ms: value["updated_at_ms"].as_u64().ok_or_else(invalid)?,
            recent_request_ids,
            payload: value.get_mut("payload").ok_or_else(invalid)?.take(),
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "schema_version": self.schema_version, "rev": self.rev,
            "updated_at_ms": self.updated_at_ms, "recent_request_ids": self.recent_request_ids,
            "payload": self.payload,
        })
    }
}

#[derive(Clone, Debug)]
pub struct AdeStore {
    pub ade_dir: PathBuf,
}

impl AdeStore {
    pub fn open(workspace_root: &Path) -> AdeResult<Self> {
        Ok(Self {
            ade_dir: resolve_ade_dir(workspace_root)?,
        })
    }

    pub fn from_dir(ade_dir: PathBuf) -> AdeResult<Self> {
        private_dir(&ade_dir)?;
        let ade_dir = ade_dir
            .canonicalize()
            .map_err(|error| io_error(&ade_dir, error))?;
        Ok(Self { ade_dir })
    }

    fn path(&self, name: &str) -> AdeResult<PathBuf> {
        let mut components = Path::new(name).components();
        if name.contains(['/', '\\', '\0'])
            || !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
            || name.eq_ignore_ascii_case("store.lock")
        {
            return Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                "invalid store file name",
            ));
        }
        Ok(self.ade_dir.join(name))
    }

    pub fn read_versioned(&self, name: &str) -> AdeResult<Option<VersionedEnvelope>> {
        read_envelope(&self.path(name)?)
    }

    /// The mutator runs under the store lock and must not block on external work.
    pub fn cas_update<F>(
        &self,
        name: &str,
        expected_rev: Option<u64>,
        request_id: Option<&str>,
        mutator: F,
    ) -> AdeResult<VersionedEnvelope>
    where
        F: FnOnce(Value) -> AdeResult<Value>,
    {
        let path = self.path(name)?;
        let _lock = StoreLock::acquire(&self.ade_dir)?;
        let mut envelope = read_envelope(&path)?.unwrap_or(VersionedEnvelope {
            schema_version: SCHEMA_VERSION,
            rev: 0,
            updated_at_ms: 0,
            recent_request_ids: Vec::new(),
            payload: Value::Null,
        });
        if request_id.is_some_and(|id| envelope.recent_request_ids.iter().any(|seen| seen == id)) {
            return Ok(envelope);
        }
        if expected_rev.is_some_and(|rev| rev != envelope.rev) {
            return Err(AdeError::new(
                AdeErrorKind::Conflict,
                format!("current revision is {}", envelope.rev),
            ));
        }
        envelope.rev = next_sequence(envelope.rev)?;
        envelope.payload = mutator(envelope.payload)?;
        envelope.updated_at_ms = now_ms();
        if let Some(id) = request_id {
            if envelope.recent_request_ids.len() == REQUEST_LIMIT {
                envelope.recent_request_ids.remove(0);
            }
            envelope.recent_request_ids.push(id.to_owned());
        }
        atomic_write_json(&path, &envelope.to_json())?;
        Ok(envelope)
    }

    pub fn append_jsonl(
        &self,
        name: &str,
        client_msg_id: Option<&str>,
        build_entry: impl FnOnce(u64) -> Value,
    ) -> AdeResult<(u64, Value, bool)> {
        let path = self.path(name)?;
        let _lock = StoreLock::acquire(&self.ade_dir)?;
        let mut file = open_file(
            &path,
            OpenOptions::new().read(true).append(true).create(true),
        )
        .map_err(|error| io_error(&path, error))?;
        let mut duplicate = None;
        let last_seq = repair_jsonl_tail(&path, &mut file, |seq, value| {
            if client_msg_id.is_some_and(|id| value["client_msg_id"].as_str() == Some(id)) {
                duplicate = Some((seq, value, true));
            }
        })?;
        if let Some(entry) = duplicate {
            return Ok(entry);
        }
        let seq = next_sequence(last_seq)?;
        let mut entry = build_entry(seq);
        let fields = entry.as_object_mut().ok_or_else(|| {
            AdeError::new(AdeErrorKind::InvalidInput, "JSONL entry must be an object")
        })?;
        fields.insert("seq".into(), seq.into());
        fields.insert("client_msg_id".into(), json!(client_msg_id));
        let mut line = serde_json::to_vec(&entry).map_err(|error| io_error(&path, error))?;
        if line.len() >= JSONL_LINE_LIMIT {
            return Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                "JSONL entry exceeds 512 KiB",
            ));
        }
        line.push(b'\n');
        file.write_all(&line)
            .and_then(|()| file.sync_all())
            .map_err(|error| io_error(&path, error))?;
        Ok((seq, entry, false))
    }

    pub fn read_jsonl_resilient(&self, name: &str, since_seq: u64) -> AdeResult<Vec<Value>> {
        let path = self.path(name)?;
        let _lock = StoreLock::acquire(&self.ade_dir)?;
        let mut file = match open_file(&path, OpenOptions::new().read(true).write(true)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(&path, error)),
        };
        let mut entries = Vec::new();
        repair_jsonl_tail(&path, &mut file, |seq, value| {
            if seq > since_seq {
                entries.push(value);
            }
        })?;
        Ok(entries)
    }
}

fn read_envelope(path: &Path) -> AdeResult<Option<VersionedEnvelope>> {
    let file = match open_file(path, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(path, error)),
    };
    let value =
        serde_json::from_reader(BufReader::new(file)).map_err(|error| io_error(path, error))?;
    VersionedEnvelope::from_json(path, value).map(Some)
}

fn next_sequence(seq: u64) -> AdeResult<u64> {
    seq.checked_add(1)
        .ok_or_else(|| AdeError::new(AdeErrorKind::Conflict, "sequence exhausted"))
}

fn repair_jsonl_tail(
    path: &Path,
    file: &mut File,
    mut visit: impl FnMut(u64, Value),
) -> AdeResult<u64> {
    use std::io::Read;
    let len = file
        .metadata()
        .map_err(|error| io_error(path, error))?
        .len();
    file.seek(SeekFrom::Start(0))
        .map_err(|error| io_error(path, error))?;
    let mut reader = BufReader::new(&mut *file);
    let mut line = Vec::new();
    let mut offset = 0;
    let mut last_seq = 0;
    loop {
        line.clear();
        let bytes = reader
            .by_ref()
            .take(JSONL_LINE_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|error| io_error(path, error))?;
        if bytes == 0 {
            break;
        }
        if bytes > JSONL_LINE_LIMIT {
            return Err(io_error(path, "JSONL record exceeds 512 KiB"));
        }
        if line.ends_with(b"\n") {
            if let Ok(value) = serde_json::from_slice::<Value>(&line) {
                if let Some(seq) = value["seq"].as_u64().filter(|&seq| seq > last_seq) {
                    offset += bytes as u64;
                    last_seq = seq;
                    visit(seq, value);
                    continue;
                }
            }
        }
        if offset + bytes as u64 != len {
            return Err(io_error(
                path,
                "corrupt JSONL record before the end of the file",
            ));
        }
        file.set_len(offset)
            .and_then(|()| file.sync_all())
            .map_err(|error| io_error(path, error))?;
        break;
    }
    Ok(last_seq)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct TestDir(pub PathBuf);

    impl TestDir {
        pub(crate) fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ade-test-{}-{}-{}",
                process::id(),
                now_ms(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            private_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cas_conflict_and_idempotency() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let name = "state.json";
        let first = store
            .cas_update(name, Some(0), Some("request"), |_| Ok(json!(true)))
            .unwrap();
        assert_eq!(first.rev, 1);
        assert_eq!(
            store
                .cas_update(name, Some(0), Some("request"), |_| panic!("duplicate"))
                .unwrap(),
            first
        );
        assert_eq!(
            store
                .cas_update(name, Some(0), None, |_| panic!("stale"))
                .unwrap_err()
                .kind,
            AdeErrorKind::Conflict
        );
        assert_eq!(store.read_versioned(name).unwrap(), Some(first));
    }

    #[cfg(unix)]
    #[test]
    fn cas_updates_serialize_across_processes() {
        const CHILD_DIR: &str = "ADE_TEST_CAS_CHILD_DIR";
        const TEST_NAME: &str = "store::tests::cas_updates_serialize_across_processes";
        if let Some(path) = std::env::var_os(CHILD_DIR) {
            let store = AdeStore::from_dir(path.into()).unwrap();
            for _ in 0..16 {
                store
                    .cas_update("count.json", None, None, |value| {
                        Ok(json!(value.as_u64().unwrap_or(0) + 1))
                    })
                    .unwrap();
            }
            return;
        }
        let dir = TestDir::new();
        let exe = std::env::current_exe().unwrap();
        let mut children: Vec<_> = (0..2)
            .map(|_| {
                Command::new(&exe)
                    .args(["--exact", TEST_NAME])
                    .env(CHILD_DIR, &dir.0)
                    .stdout(process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in &mut children {
            assert!(child.wait().unwrap().success());
        }
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let envelope = store.read_versioned("count.json").unwrap().unwrap();
        assert_eq!(envelope.rev, 32);
        assert_eq!(envelope.payload, json!(32));
    }

    #[test]
    fn git_worktree_resolves_the_common_store_without_status_changes() {
        let fixture = TestDir::new();
        let workspace = fixture.0.join("repo");
        let worktree = fixture.0.join("worktree");
        fs::create_dir(&worktree).unwrap();
        let git = |root: &Path, args: &[&str]| {
            let result = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            result.stdout
        };
        git(&fixture.0, &["init", "--quiet", "repo"]);
        let head = workspace.join(".git").join("HEAD");
        let metadata = workspace.join(".git").join("worktrees").join("lane");
        fs::create_dir_all(&metadata).unwrap();
        fs::copy(head, metadata.join("HEAD")).unwrap();
        fs::write(metadata.join("commondir"), "../..\n").unwrap();
        fs::write(
            metadata.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", metadata.display()),
        )
        .unwrap();
        let store = AdeStore::open(&workspace).unwrap();
        assert_eq!(store.ade_dir, AdeStore::open(&worktree).unwrap().ade_dir);
        assert!(git(&workspace, &["status", "--porcelain"]).is_empty());
        assert!(git(&worktree, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn jsonl_repairs_tail_before_read_and_append() {
        let dir = TestDir::new();
        let store = AdeStore::from_dir(dir.0.clone()).unwrap();
        let name = "messages.jsonl";
        let (seq, first, _) = store
            .append_jsonl(name, Some("one"), |_| json!({}))
            .unwrap();
        assert_eq!(seq, 1);
        let mut file = OpenOptions::new()
            .append(true)
            .open(dir.0.join(name))
            .unwrap();
        file.write_all(b"{\"seq\":2}").unwrap();
        assert_eq!(
            store.read_jsonl_resilient(name, 0).unwrap(),
            vec![first.clone()]
        );
        file.write_all(b"{bad}\n").unwrap();
        assert_eq!(
            store
                .append_jsonl(name, Some("one"), |_| panic!("duplicate"))
                .unwrap(),
            (1, first, true)
        );
        assert_eq!(store.append_jsonl(name, None, |_| json!({})).unwrap().0, 2);
        assert_eq!(store.read_jsonl_resilient(name, 1).unwrap().len(), 1);
    }
}
