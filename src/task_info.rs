//! Monitor metadata lives alongside the journal. The first line is a bounded JSON
//! header so listing runs never needs to deserialize the prompt. The rest is UTF-8.
use crate::events::Journal;
use crate::stream;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

const HEADER: usize = 1024;
const PROMPT: usize = 512 * 1024; // MCP request limit
const START_EVENT: usize = 16 * 1024;
const MASK: &str = "[REDACTED]";

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "invalid task record")
}

pub(crate) fn validate_name(name: &str) -> io::Result<String> {
    if name.trim().is_empty()
        || name.chars().count() > 80
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid task_name"));
    }
    Ok(redact(name.trim()).chars().take(80).collect())
}

pub(crate) fn summary(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let part = stream::truncate_chars(word, 200 - out.len());
        out.push_str(part);
        if part.len() != word.len() || out.len() == 200 {
            break;
        }
    }
    out.trim_end().to_owned()
}

fn directory(id: &str) -> io::Result<PathBuf> {
    if !stream::valid_call_id(id) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid call_id"));
    }
    let dir = stream::artifact_dir()?;
    #[cfg(unix)]
    let meta = fs::symlink_metadata(&dir)?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    #[cfg(unix)]
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "unsafe task directory",
        ));
    }
    Ok(dir)
}

fn open_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid());
    }
    let file = opts.read(true).open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    #[cfg(not(unix))]
    if !meta.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(invalid());
    }
    Ok(file)
}

pub(crate) fn create_journal(id: &str, secrets: std::sync::Arc<[String]>) -> io::Result<Journal> {
    let dir = directory(id)?;
    // Reserve even against a dangling symlink, before the existing Journal opens
    // with truncate. Only a newly reserved ID can discard orphaned metadata.
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600);
    opts.write(true)
        .create_new(true)
        .open(dir.join(format!("{id}.events.jsonl")))?;
    let metadata = dir.join(format!("{id}.task-info"));
    if let Ok(meta) = fs::symlink_metadata(&metadata) {
        if meta.is_file() {
            fs::remove_file(metadata)?;
        }
    }
    Journal::with_secrets(id, secrets)
}

fn first_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(invalid());
    }
    Ok(line)
}

struct Record {
    journal: File,
    path: PathBuf,
    key: String,
    started_ms: u64,
    name: String,
    text: String,
    complete: bool,
}

impl Record {
    fn open(id: &str) -> io::Result<Self> {
        let dir = directory(id)?;
        let journal = open_file(&dir.join(format!("{id}.events.jsonl")))?;
        let meta = journal.metadata()?;
        let line = first_line(&mut BufReader::new(&journal), START_EVENT)?;
        let first: Value = serde_json::from_slice(&line).map_err(|_| invalid())?;
        if first["type"] != "started" {
            return Err(invalid());
        }
        // Neither file length nor mtime is stable while the worker appends.
        let birth = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        // Fixed FNV-1a for persistence across Rust upgrades. This is an
        // additional check for in-place rewrites, not an authentication token.
        let fingerprint = id
            .bytes()
            .chain(line.iter().copied())
            .fold(0xcbf29ce484222325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        #[cfg(unix)]
        let file_id = (meta.dev(), meta.ino());
        #[cfg(not(unix))]
        let file_id = (0u64, 0u64);
        let key = format!(
            "{:x}-{:x}-{:x}-{fingerprint:x}",
            file_id.0,
            file_id.1,
            birth.unwrap_or_default().as_nanos()
        );
        Ok(Self {
            journal,
            path: dir.join(format!("{id}.task-info")),
            key,
            started_ms: birth.unwrap_or_default().as_millis() as u64,
            name: String::new(),
            text: summary(&redact(first["task"].as_str().unwrap_or_default())),
            complete: false,
        })
    }

    fn load(&mut self, with_text: bool) -> io::Result<()> {
        let file = match open_file(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let len = file.metadata()?.len();
        let mut reader = BufReader::with_capacity(HEADER + 1, file);
        let line = first_line(&mut reader, HEADER)?;
        let header: Value = serde_json::from_slice(&line).map_err(|_| invalid())?;
        if header["run_key"] != self.key {
            return Ok(());
        }
        let bytes = header["bytes"].as_u64().ok_or_else(invalid)?;
        if bytes > PROMPT as u64 || len != line.len() as u64 + 1 + bytes {
            return Err(invalid());
        }
        let name = header["task_name"].as_str().ok_or_else(invalid)?;
        let started = header["started_ms"].as_u64().ok_or_else(invalid)?;
        if with_text {
            let mut text = String::with_capacity(bytes as usize);
            reader.take(bytes).read_to_string(&mut text)?;
            if text.len() != bytes as usize {
                return Err(invalid());
            }
            self.text = text;
            self.complete = header["complete"] == true;
        }
        if !name.is_empty() {
            self.name = validate_name(name)?;
        }
        self.started_ms = started;
        Ok(())
    }

    fn write(&self, id: &str) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let tmp = self.path.with_extension(format!(
            "task-info.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.write(true).create_new(true).open(&tmp)?;
        let result = (|| {
            let text = stream::truncate_chars(&self.text, PROMPT);
            let header = json!({"task_name":self.name, "run_key":self.key, "started_ms":self.started_ms,
                "bytes":text.len(), "complete":self.complete && text.len() == self.text.len()});
            writeln!(file, "{header}")?;
            file.write_all(text.as_bytes())?;
            // A retired run must never overwrite the new occupant's metadata.
            if Self::open(id)?.key != self.key {
                return Err(stale());
            }
            fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

fn stale() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "stale run_key")
}

pub(crate) fn save(
    id: &str,
    started_ms: u64,
    name: &str,
    text: impl Into<String>,
) -> io::Result<()> {
    let mut record = Record::open(id)?;
    record.journal.try_lock()?;
    // A monitor can rename the started event before registration finishes.
    record.load(false)?;
    record.started_ms = started_ms;
    if record.name.is_empty() {
        record.name = name.into();
    }
    record.text = text.into();
    record.complete = true;
    record.write(id)
}

pub(crate) fn enrich(id: &str, run: &mut Value) {
    if let Some(task) = run["task"].as_str() {
        run["task"] = summary(&redact(task)).into();
    }
    run["task_name"] = "".into();
    run["run_key"] = "".into();
    run["started_ms"] = run["updated_ms"]
        .as_u64()
        .unwrap_or_default()
        .saturating_sub(run["duration_ms"].as_u64().unwrap_or_default())
        .into();
    if let Ok(mut record) = Record::open(id) {
        let _ = record.load(false);
        run["task_name"] = record.name.into();
        run["run_key"] = record.key.into();
        if record.started_ms != 0 {
            run["started_ms"] = record.started_ms.into();
        }
    }
}

pub(crate) fn description(id: &str) -> io::Result<Value> {
    let mut record = Record::open(id)?;
    record.load(true)?;
    Ok(json!({"text":record.text, "complete":record.complete, "run_key":record.key}))
}

pub(crate) fn rename(id: &str, run_key: &str, name: &str) -> io::Result<Value> {
    let name = validate_name(name)?;
    let mut record = Record::open(id)?;
    if run_key != record.key {
        return Err(stale());
    }
    record.journal.try_lock()?;
    record.load(true)?;
    record.name = name;
    record.write(id)?;
    Ok(json!({"task_name":record.name, "run_key":record.key}))
}

// Redact before shortening, including the summary persisted in the started event.
// Never put the expanded worker prompt (attachments, handoffs, system rules) here.
pub(crate) fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut private_key = false;
    let mut pending = false;
    for line in text.split_inclusive('\n') {
        let lower = line.to_ascii_lowercase();
        if private_key || (lower.contains("-----begin ") && lower.contains("private key-----")) {
            if !private_key {
                out.push_str(MASK);
            }
            private_key = !lower.contains("-----end ");
            if !private_key && line.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        let mut pos = 0;
        while pos < line.len() {
            let rest = &line[pos..];
            if pending {
                let value = rest.trim_start();
                out.push_str(&rest[..rest.len() - value.len()]);
                if value.is_empty() {
                    break;
                }
                let size = secret_len(value);
                let scheme = &value[..size];
                pending =
                    scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic");
                out.push_str(MASK);
                pos += rest.len() - value.len() + size;
                continue;
            }
            let c = rest.chars().next().unwrap();
            if !c.is_alphanumeric() && c != '_' && c != '-' {
                out.push(c);
                pos += c.len_utf8();
                continue;
            }
            let n = rest
                .find(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
                .unwrap_or(rest.len());
            let word = &lower[pos..pos + n];
            let tail = &rest[n..];
            if [
                "sk-",
                "sk_",
                "ghp_",
                "gho_",
                "ghs_",
                "github_pat_",
                "glpat-",
                "xoxb-",
                "xoxp-",
                "akia",
                "asia",
                "aiza",
                "npm_",
                "hf_",
            ]
            .iter()
            .any(|prefix| word.starts_with(prefix) && word.len() >= 8)
                || (word.starts_with("eyj") && tail.starts_with('.'))
                || (tail.starts_with("://")
                    && tail[3..]
                        .split(['/', ' ', '\n'])
                        .next()
                        .is_some_and(|host| host.contains('@')))
            {
                out.push_str(MASK);
                pos += secret_len(rest);
                continue;
            }
            out.push_str(&rest[..n]);
            pos += n;
            let sep = tail
                .trim_start_matches(['"', '\'', '`'])
                .trim_start_matches([' ', '\t']);
            let assigned = sep.starts_with(['=', ':', '：']);
            let is_key = [
                "token",
                "password",
                "passwd",
                "pwd",
                "secret",
                "secret_key",
                "secret-key",
                "secretkey",
                "api_key",
                "api-key",
                "apikey",
                "access_key",
                "access_key_id",
                "accesskeyid",
                "accesskey",
                "private_key",
                "signature",
                "authorization",
                "cookie",
                "密钥",
                "密码",
                "令牌",
                "口令",
            ]
            .iter()
            .any(|key| word.ends_with(key))
                || matches!(word, "key" | "auth" | "sig");
            let bearer = word == "bearer" && tail.starts_with(char::is_whitespace);
            if (is_key
                && (assigned || (word.starts_with("--") && tail.starts_with(char::is_whitespace))))
                || bearer
            {
                let value = if assigned {
                    &sep[sep.chars().next().unwrap().len_utf8()..]
                } else {
                    tail
                };
                out.push_str(&tail[..tail.len() - value.len()]);
                pos += tail.len() - value.len();
                if (word.ends_with("authorization") || word.ends_with("cookie"))
                    && !value.trim().is_empty()
                {
                    out.push_str(MASK);
                    if value.ends_with('\n') {
                        out.push('\n');
                    }
                    break;
                }
                pending = true;
            }
        }
    }
    out
}

fn secret_len(value: &str) -> usize {
    if let Some(quote @ ('"' | '\'' | '`')) = value.chars().next() {
        let mut escaped = false;
        for (i, c) in value.char_indices().skip(1) {
            if !escaped && c == quote {
                return i + 1;
            }
            escaped = !escaped && c == '\\';
        }
        return value.trim_end_matches(['\r', '\n']).len();
    }
    value.find(char::is_whitespace).unwrap_or(value.len())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    // Every fixture reserves its own synthetic journal. No scanning or sweeping.
    struct Fixture {
        id: String,
        log: PathBuf,
        info: PathBuf,
    }

    impl Fixture {
        fn new(task: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = format!(
                "test_task_{}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let dir = directory(&id).unwrap();
            let log = dir.join(format!("{id}.events.jsonl"));
            let info = dir.join(format!("{id}.task-info"));
            let mut file = File::create_new(&log).unwrap();
            writeln!(file, "{}", json!({"type":"started","seq":1,"task":task})).unwrap();
            Self { id, log, info }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.info);
            let _ = fs::remove_file(&self.log);
        }
    }

    #[test]
    fn redacts_before_compacting_or_naming() {
        let input =
            "检查 OPENAI_API_KEY=hidden1 完成\nAuthorization: Bearer hidden2\nBearer hidden3\n\
            {\"password\": \"hidden4 has spaces\"}\n--token 'hidden5'\n密码：hidden6\n\
            https://user:hidden7@example.invalid/path\nCookie: a=hidden8; b=hidden9\n\
            -----BEGIN RSA PRIVATE KEY-----\nhidden10\n-----END RSA PRIVATE KEY-----\n\
            sk-proj-hidden11 ghp_hidden12\nauth=Bearer hidden13\nSECRET_KEY=hidden14\n最后一行";
        let safe = redact(input);
        assert!(!safe.contains("hidden"), "{safe}");
        assert!(safe.contains("完成"));
        assert!(safe.ends_with("最后一行"));
        assert!(!summary(&safe).contains("hidden"));
        assert!(!validate_name("token=hidden").unwrap().contains("hidden"));
        for name in ["", " ", "a\nb", "b\0", &"名".repeat(81)] {
            assert!(validate_name(name).is_err());
        }
        let normal = "Review src/task_info.rs\n\n  保留  \t 全文，检查 token usage。";
        assert_eq!(redact(normal), normal);
        assert!(summary(&"任".repeat(100)).len() <= 200);
    }

    #[test]
    fn description_survives_append_and_rename_without_touching_log() {
        let prompt = redact(&format!("token=hidden\n{}\n  结尾", "内容".repeat(500)));
        let f = Fixture::new(&summary(&prompt));
        save(&f.id, 123, "任务", &prompt).unwrap();
        assert_eq!(fs::metadata(&f.info).unwrap().mode() & 0o777, 0o600);
        assert!(!fs::read_to_string(&f.info).unwrap().contains("hidden"));
        let mut row = json!({"task":summary(&prompt),"updated_ms":456});
        enrich(&f.id, &mut row);
        assert_eq!(row["task_name"], "任务");
        assert_eq!(row["started_ms"], 123);
        assert_eq!(row["updated_ms"], 456);
        let key = row["run_key"].as_str().unwrap().to_owned();
        writeln!(
            OpenOptions::new().append(true).open(&f.log).unwrap(),
            "{}",
            json!({"type":"status"})
        )
        .unwrap();
        let mtime = fs::metadata(&f.log).unwrap().modified().unwrap();
        assert_eq!(
            rename(&f.id, &key, "  新名字 ").unwrap(),
            json!({"task_name":"新名字","run_key":key})
        );
        assert_eq!(fs::metadata(&f.log).unwrap().modified().unwrap(), mtime);
        let desc = description(&f.id).unwrap();
        assert_eq!(desc, json!({"text":prompt,"complete":true,"run_key":key}));
        enrich(&f.id, &mut row);
        assert_eq!(row["task_name"], "新名字");
        assert_eq!(row["run_key"], key);
        assert!(rename(&f.id, "", "拒绝").is_err());
    }

    #[test]
    fn early_rename_survives_registration() {
        let f = Fixture::new("summary");
        let desc = description(&f.id).unwrap();
        let key = desc["run_key"].as_str().unwrap();
        rename(&f.id, key, "user choice").unwrap();
        save(&f.id, 123, "dispatch default", "full description").unwrap();
        let mut row = json!({"task":"summary"});
        enrich(&f.id, &mut row);
        assert_eq!(row["task_name"], "user choice");
        assert_eq!(row["started_ms"], 123);
        assert_eq!(
            description(&f.id).unwrap(),
            json!({"text":"full description", "complete":true, "run_key":key})
        );
    }

    #[test]
    fn old_summary_stays_incomplete_and_stale_metadata_is_ignored() {
        let f = Fixture::new("first");
        save(&f.id, 123, "first", "private previous prompt").unwrap();
        let old = description(&f.id).unwrap();
        let task = "legacy password=hidden";
        fs::write(
            &f.log,
            format!("{}\n", json!({"type":"started","task":task})),
        )
        .unwrap();
        let new = description(&f.id).unwrap();
        assert_ne!(old["run_key"], new["run_key"]);
        assert_eq!(new["complete"], false);
        assert_eq!(new["text"], "legacy password=[REDACTED]");
        assert!(rename(&f.id, old["run_key"].as_str().unwrap(), "bad").is_err());
        let mut row = json!({"task":task});
        enrich(&f.id, &mut row);
        assert_eq!(row["task_name"], "");
        assert_eq!(row["task"], new["text"]);
        fs::remove_file(&f.info).unwrap();
        rename(&f.id, new["run_key"].as_str().unwrap(), "legacy").unwrap();
        assert_eq!(description(&f.id).unwrap(), new);
        enrich(&f.id, &mut row);
        assert_eq!(row["task_name"], "legacy");
    }

    #[test]
    fn refuses_links_paths_and_excess_data() {
        for id in ["", "../x", "x/y", "a.b", &"a".repeat(1024)] {
            assert_eq!(description(id).unwrap_err().kind(), ErrorKind::InvalidInput);
        }
        let f = Fixture::new("safe");
        let key = description(&f.id).unwrap();
        symlink(&f.log, &f.info).unwrap();
        assert!(description(&f.id).is_err());
        assert!(rename(&f.id, key["run_key"].as_str().unwrap(), "new").is_err());
        fs::remove_file(&f.info).unwrap();
        fs::hard_link(&f.log, &f.info).unwrap();
        assert!(description(&f.id).is_err());
        fs::remove_file(&f.info).unwrap();
        save(&f.id, 1, "x", "字".repeat(PROMPT / 3 + 1)).unwrap();
        let long = description(&f.id).unwrap();
        assert_eq!(long["complete"], false);
        assert!(long["text"].as_str().unwrap().len() <= PROMPT);
        OpenOptions::new()
            .write(true)
            .open(&f.info)
            .unwrap()
            .set_len(1 << 28)
            .unwrap();
        assert!(description(&f.id).is_err());
        fs::write(&f.log, vec![b'a'; START_EVENT + 2]).unwrap();
        assert!(description(&f.id).is_err());
        fs::remove_file(&f.log).unwrap();
        symlink(&f.info, &f.log).unwrap();
        assert!(description(&f.id).is_err());
        assert!(create_journal(&f.id, std::sync::Arc::from([])).is_err());
    }

    #[test]
    fn reuse_reserves_new_log_and_only_clears_orphan_metadata() {
        let f = Fixture::new("old task");
        save(&f.id, 1, "old", "old text").unwrap();
        let old = description(&f.id).unwrap();
        assert!(create_journal(&f.id, std::sync::Arc::from([])).is_err());
        assert_eq!(description(&f.id).unwrap(), old);
        let _old_inode = File::open(&f.log).unwrap();
        let same = fs::read(&f.log).unwrap();
        fs::remove_file(&f.log).unwrap();
        drop(create_journal(&f.id, std::sync::Arc::from([])).unwrap());
        assert!(!f.info.exists());
        fs::write(&f.log, same).unwrap();
        assert_ne!(description(&f.id).unwrap()["run_key"], old["run_key"]);
        assert!(rename(&f.id, old["run_key"].as_str().unwrap(), "bad").is_err());
    }

    #[test]
    fn dispatch_schema_matches_fixture() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/tools-list-no-ui.json")).unwrap();
        assert_eq!(fixture["result"]["tools"], crate::protocol::tools_schema());
    }
}
