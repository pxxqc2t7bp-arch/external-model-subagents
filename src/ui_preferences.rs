//! User-scoped monitor preferences. Never store task data in this file.
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

fn directory() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".config/ext-models-mcp"))
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "missing home"))
}

fn valid(key: &str, value: &Value) -> bool {
    match key {
        "language" => matches!(value.as_str(), Some("system" | "en" | "zh-CN")),
        "theme" => matches!(value.as_str(), Some("system" | "dark" | "light")),
        "collapsed" => value.is_boolean(),
        "sidebarPercent" => value.as_f64().is_some_and(|v| (5.0..=75.0).contains(&v)),
        "fontPercent" => value
            .as_u64()
            .is_some_and(|v| (90..=140).contains(&v) && v % 10 == 0),
        _ => false,
    }
}

fn load(dir: &Path) -> io::Result<Value> {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = match opts.read(true).open(dir.join("ui-preferences.json")) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e),
    };
    let mut data: Value = serde_json::from_reader(file.take(4096)).unwrap_or_default();
    if let Some(map) = data.as_object_mut() {
        map.retain(|k, v| valid(k, v));
        Ok(data)
    } else {
        Ok(json!({}))
    }
}

pub(crate) fn read() -> io::Result<Value> {
    load(&directory()?)
}

pub(crate) fn save(patch: Value) -> io::Result<Value> {
    update(&directory()?, patch)
}

fn update(dir: &Path, patch: Value) -> io::Result<Value> {
    let invalid = || io::Error::new(ErrorKind::InvalidInput, "invalid preference");
    let patch = patch.as_object().ok_or_else(invalid)?;
    if patch.is_empty() || !patch.iter().all(|(k, v)| valid(k, v)) {
        return Err(invalid());
    }
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(dir)?;
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    // Several sidecar processes may edit different fields concurrently.
    let lock = opts
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("ui-preferences.lock"))?;
    lock.lock()?;
    let mut data = load(dir)?;
    for (key, value) in patch {
        data[key] = value.clone();
    }
    let tmp = dir.join("ui-preferences.tmp");
    // A crashed writer may have left an incomplete temporary file.
    if let Err(e) = fs::remove_file(&tmp) {
        if e.kind() != ErrorKind::NotFound {
            return Err(e);
        }
    }
    let mut file = opts.create_new(true).write(true).open(&tmp)?;
    file.write_all(&serde_json::to_vec(&data)?)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join("ui-preferences.json"))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preferences_keep_only_valid_fields_and_merge_partial_updates() {
        let d = std::env::temp_dir().join(format!("monitor-prefs-test-{}", std::process::id()));
        fs::create_dir(&d).unwrap();
        assert_eq!(load(&d).unwrap(), json!({}));
        fs::write(
            d.join("ui-preferences.json"),
            br#"{"language":"en","theme":"bad","draft":"private"}"#,
        )
        .unwrap();
        assert_eq!(load(&d).unwrap(), json!({"language":"en"}));
        let expected = json!({"language":"en","theme":"dark","collapsed":true,"fontPercent":120,"sidebarPercent":32.5});
        update(&d, json!({"theme":"dark","collapsed":true})).unwrap();
        assert_eq!(
            update(&d, json!({"fontPercent":120,"sidebarPercent":32.5})).unwrap(),
            expected
        );
        for patch in [
            json!({"theme":"light","task":"hidden"}),
            json!({"fontPercent":0}),
            json!({"collapsed":1}),
            json!({"sidebarPercent":99}),
        ] {
            assert!(update(&d, patch).is_err());
        }
        assert_eq!(load(&d).unwrap(), expected);
        fs::remove_dir_all(d).unwrap();
    }
}
