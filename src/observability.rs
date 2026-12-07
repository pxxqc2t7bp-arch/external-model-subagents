//! Opt-in append-only logging; configuration is frozen on the first event.
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

struct Config {
    file: Mutex<File>,
    level: u8,
    json: bool,
}
static CONFIG: OnceLock<Option<Config>> = OnceLock::new();

fn rank(level: &str) -> Option<u8> {
    match level {
        "error" => Some(0),
        "warn" => Some(1),
        "info" => Some(2),
        "debug" => Some(3),
        _ => None,
    }
}
fn setting(name: &str, default: &str) -> Result<String, std::env::VarError> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        result => result,
    }
}
fn config() -> Option<&'static Config> {
    CONFIG
        .get_or_init(|| {
            let path = std::env::var_os("EXT_MODELS_LOG_FILE")?;
            let load = || -> Result<Config, Box<dyn std::error::Error>> {
                let level = rank(&setting("EXT_MODELS_LOG_LEVEL", "info")?)
                    .ok_or("EXT_MODELS_LOG_LEVEL must be error|warn|info|debug")?;
                let json = match setting("EXT_MODELS_LOG_FORMAT", "human")?.as_str() {
                    "human" => false,
                    "json" => true,
                    _ => return Err("EXT_MODELS_LOG_FORMAT must be human|json".into()),
                };
                let mut options = OpenOptions::new();
                options.create(true).append(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = options.open(&path)?;
                if !file.metadata()?.is_file() {
                    return Err("log path must be a regular file".into());
                }
                Ok(Config {
                    file: Mutex::new(file),
                    level,
                    json,
                })
            };
            match load() {
                Ok(config) => Some(config),
                Err(err) => {
                    eprintln!("observability configuration: {err}");
                    None
                }
            }
        })
        .as_ref()
}

/// Fields are evaluated only for enabled events. Records over 8 KiB are rejected on stderr.
pub fn event(level: &str, event: &str, fields: impl FnOnce() -> Value) {
    if let Some(config) = enabled(level) {
        append(config, level, event, &fields());
    }
}

#[inline(never)]
fn enabled(level: &str) -> Option<&'static Config> {
    let config = config()?;
    let Some(priority) = rank(level) else {
        eprintln!("observability: invalid event level {level:?}");
        return None;
    };
    (priority <= config.level).then_some(config)
}

fn append(config: &Config, level: &str, event: &str, fields: &Value) {
    if let Err(err) = write_record(config, level, event, fields) {
        eprintln!("observability append: {err}");
    }
}

#[inline(never)]
fn write_record(
    config: &Config,
    level: &str,
    event: &str,
    fields: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let mut buffer = Cursor::new([0u8; 8192]);
    if config.json {
        write!(
            buffer,
            "{{\"timestamp_ms\":{timestamp},\"level\":\"{level}\",\"event\":"
        )?;
    } else {
        write!(buffer, "{timestamp} {level} ")?;
    }
    serde_json::to_writer(&mut buffer, event)?;
    buffer.write_all(if config.json { b",\"fields\":" } else { b" " })?;
    crate::protocol::write_json(&mut buffer, fields)?;
    buffer.write_all(if config.json { b"}\n" } else { b"\n" })?;
    let length = buffer.position() as usize;
    config
        .file
        .lock()
        .map_err(|_| "log file lock poisoned")?
        .write_all(&buffer.get_ref()[..length])?;
    Ok(())
}
