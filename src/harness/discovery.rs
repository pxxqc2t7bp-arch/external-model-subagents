//! Cross-platform (macOS + Linux) binary discovery for external CLI harnesses without
//! hardcoded user paths or version numbers.

use crate::sandbox::{run_supervised_bounded, CommandSpec};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct DiscoveredBins {
    pub codex: Option<PathBuf>,
    pub codex_source: &'static str,
    pub freehand: Option<PathBuf>,
    pub claude: Option<PathBuf>,
    pub trae: Option<PathBuf>,
    pub trae_is_legacy: bool,
    pub zcode_script: Option<PathBuf>,
    pub zcode_standalone: Option<PathBuf>,
    pub node: Option<PathBuf>,
}

static BINS: OnceLock<DiscoveredBins> = OnceLock::new();

pub fn bins() -> &'static DiscoveredBins {
    BINS.get_or_init(scan_all)
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
}

pub fn find_binary(name: &str, env_override: Option<&str>) -> Option<PathBuf> {
    let override_bin = env_override.and_then(env::var_os).map(PathBuf::from);
    find_binary_in(name, override_bin.as_deref(), &candidate_bin_dirs())
}

pub fn find_binary_in(
    name: &str,
    override_bin: Option<&Path>,
    dirs: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(path) = override_bin.filter(|p| is_executable(p)) {
        return std::path::absolute(path).ok();
    }
    if Path::new(name).components().count() > 1 && is_executable(Path::new(name)) {
        return std::path::absolute(name).ok();
    }
    for dir in dirs {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return std::path::absolute(candidate).ok();
        }
        #[cfg(windows)]
        if Path::new(name).extension().is_none() {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{name}.{ext}"));
                if is_executable(&with_ext) {
                    return std::path::absolute(with_ext).ok();
                }
            }
        }
    }
    None
}

fn scan_all() -> DiscoveredBins {
    let codex_raw = find_binary("codex", Some("CODEX_BIN"));
    let mut codex_source =
        if env::var_os("CODEX_BIN").is_some_and(|path| is_executable(Path::new(&path))) {
            "env:CODEX_BIN"
        } else {
            "search_path"
        };
    let codex = codex_raw.map(|p| {
        let resolved = unwrap_native_codex(&p).unwrap_or_else(|| p.clone());
        if resolved != p
            && resolved
                .components()
                .any(|part| part.as_os_str() == "vendor")
        {
            codex_source = "npm_vendor";
        }
        resolved
    });
    let claude = find_binary("claude", Some("CLAUDE_BIN"));
    let dirs = candidate_bin_dirs();
    let trae_override = env::var_os("TRAE_BIN").map(PathBuf::from);
    let trae = find_binary_in("traecli", trae_override.as_deref(), &dirs).or_else(|| {
        ["traex", "trae-cli", "trae", "trae-agent"]
            .iter()
            .find_map(|name| find_binary_in(name, None, &dirs))
    });
    let trae_is_legacy = trae
        .as_ref()
        .and_then(|bin| probe_output(bin, &["--version"], 4096))
        .is_some_and(|version| version.to_ascii_lowercase().contains("coco"));
    let node = find_binary("node", Some("NODE_BIN"));

    let zcode_standalone = find_binary("zcode", Some("ZCODE_BIN"));
    let zcode_script = env::var_os("ZCODE_SCRIPT")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let mac_app = PathBuf::from("/Applications/ZCode.app/Contents/Resources/glm/zcode.cjs");
            mac_app.is_file().then_some(mac_app)
        });

    DiscoveredBins {
        codex,
        codex_source,
        freehand: find_binary("freehand", Some("FREEHAND_BIN")),
        claude,
        trae,
        trae_is_legacy,
        zcode_script,
        zcode_standalone,
        node,
    }
}

/// Bound both the line reader and the total output retained from a discovery probe.
pub(super) fn codex_version() -> Option<&'static str> {
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let bin = bins().codex.as_ref()?;
            let output = probe_output(bin, &["--version"], 1024)?;
            let version = output.lines().next()?.trim();
            (!version.is_empty() && version.len() <= 128 && !version.contains(char::is_control))
                .then(|| version.to_owned())
        })
        .as_deref()
}

pub(super) fn probe_output(bin: &Path, args: &[&str], cap: usize) -> Option<String> {
    let spec = CommandSpec {
        program: bin.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: ".".into(),
        envs: Vec::new(),
        env_remove: Vec::new(),
        stdin_data: None,
        output_file: None,
        temp_files: Vec::new(),
    };
    let mut output = String::new();
    let mut oversized = false;
    let result = run_supervised_bounded(
        &spec,
        Instant::now() + Duration::from_secs(30),
        Duration::from_secs(10),
        cap,
        Arc::new(AtomicBool::new(false)),
        |line, truncated| {
            oversized |= truncated || output.len() + line.len() + 1 > cap;
            if !oversized {
                output.push_str(line);
                output.push('\n');
            }
        },
    );
    match result {
        Ok(run) if run.exit_code == 0 && !run.timed_out && !run.idle_timed_out && !oversized => {
            Some(output)
        }
        Ok(run) => {
            eprintln!(
                "{} {args:?} probe failed (exit {}, oversized={oversized})",
                bin.display(),
                run.exit_code
            );
            None
        }
        Err(err) => {
            eprintln!("{} {args:?} probe failed: {err}", bin.display());
            None
        }
    }
}

/// When `codex` points to an npm Node wrapper script, locate the bundled native Rust binary
/// directly (`@openai/codex-*/vendor/*/bin/codex`) to save ~40 MB RAM and Node startup latency.
fn unwrap_native_codex(wrapper: &Path) -> Option<PathBuf> {
    let real = fs::canonicalize(wrapper).ok()?;
    // If already a large native Mach-O / ELF binary (> 1 MiB), use it directly.
    if fs::metadata(&real).ok()?.len() > 1024 * 1024 {
        return Some(real);
    }
    // Typical layout: <prefix>/lib/node_modules/@openai/codex/bin/codex.js
    let pkg_root = real.parent()?.parent()?;
    let nm = pkg_root.join("node_modules").join("@openai");
    for entry in fs::read_dir(&nm).ok()?.flatten() {
        let fname = entry.file_name();
        if fname.to_string_lossy().starts_with("codex-") {
            let vendor = entry.path().join("vendor");
            if let Ok(targets) = fs::read_dir(vendor) {
                for t in targets.flatten() {
                    let native = t.path().join("bin").join("codex");
                    if is_executable(&native) {
                        return Some(native);
                    }
                }
            }
        }
    }
    None
}

fn candidate_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(24);
    if let Some(path_var) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path_var));
    }
    let home = home_dir();
    dirs.push(home.join(".local/bin"));
    dirs.push(home.join(".local/share/mise/shims"));
    dirs.push(home.join(".volta/bin"));
    dirs.push(home.join(".bun/bin"));
    dirs.push(home.join(".cargo/bin"));

    // Scan versioned Node manager directories sorted newest-first.
    collect_versioned_bins(
        &home.join(".local/share/mise/installs/node"),
        "bin",
        &mut dirs,
    );
    collect_versioned_bins(&home.join(".nvm/versions/node"), "bin", &mut dirs);
    collect_versioned_bins(
        &home.join(".local/share/fnm/node-versions"),
        "installation/bin",
        &mut dirs,
    );

    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.push(PathBuf::from("/usr/bin"));
    dirs
}

fn collect_versioned_bins(root: &Path, sub: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut versions = Vec::with_capacity(5);
    for path in entries.flatten().map(|entry| entry.path()) {
        let pos = versions.partition_point(|other| other > &path);
        if pos < 4 {
            versions.insert(pos, path);
            versions.truncate(4);
        }
    }
    for v in versions {
        let bin = v.join(sub);
        if bin.is_dir() {
            out.push(bin);
        }
    }
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}
