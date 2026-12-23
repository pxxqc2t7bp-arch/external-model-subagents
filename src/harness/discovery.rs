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
    let dirs = candidate_bin_dirs();
    let codex = discover_codex_bin(&dirs);
    let claude = find_binary("claude", Some("CLAUDE_BIN"));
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
        claude,
        trae,
        trae_is_legacy,
        zcode_script,
        zcode_standalone,
        node,
    }
}

/// Bound both the line reader and the total output retained from a discovery probe.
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
    let real_name = real.file_name().and_then(|s| s.to_str()).unwrap_or("");
    // Ignore multi-call version-manager shims (e.g. mise, volta-shim) whose canonical target is not codex.
    if !real_name.to_ascii_lowercase().starts_with("codex") {
        return None;
    }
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

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum PrePart {
    Num(u64),
    Alpha(String),
}

/// Semver key where stable releases (`pre.is_empty()`) sort above prereleases of the same core version.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SemverKey {
    major: u64,
    minor: u64,
    patch: u64,
    is_stable: bool,
    pre: Vec<PrePart>,
}

impl Ord for SemverKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch, self.is_stable)
            .cmp(&(other.major, other.minor, other.patch, other.is_stable))
            .then_with(|| self.pre.cmp(&other.pre))
    }
}

impl PartialOrd for SemverKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_codex_semver(version_text: &str) -> Option<SemverKey> {
    if !version_text.to_ascii_lowercase().contains("codex") {
        return None;
    }
    parse_semver(version_text)
}

fn parse_semver(version_text: &str) -> Option<SemverKey> {
    for raw in version_text.split_whitespace() {
        let token = raw.trim_start_matches('v').trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let (core, pre_str) = match token.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (token, None),
        };
        let mut nums = core.split('.');
        let major = nums.next()?.parse::<u64>().ok();
        let minor = nums.next().and_then(|s| s.parse::<u64>().ok());
        let patch = nums.next().and_then(|s| s.parse::<u64>().ok());
        if let (Some(major), Some(minor), Some(patch)) = (major, minor, patch) {
            if nums.next().is_none() {
                let pre = pre_str
                    .map(|p| {
                        p.split('.')
                            .map(|part| match part.parse::<u64>() {
                                Ok(n) => PrePart::Num(n),
                                Err(_) => PrePart::Alpha(part.to_ascii_lowercase()),
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                return Some(SemverKey {
                    major,
                    minor,
                    patch,
                    is_stable: pre.is_empty(),
                    pre,
                });
            }
        }
    }
    None
}

fn bundled_codex_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = home_dir();
        let rels = [
            "ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
            "Codex.app/Contents/Resources/codex",
        ];
        let mut out = Vec::with_capacity(rels.len() * 2);
        for rel in rels {
            out.push(PathBuf::from("/Applications").join(rel));
            out.push(home.join("Applications").join(rel));
        }
        out
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

fn discover_codex_bin(dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(override_bin) = env::var_os("CODEX_BIN").map(PathBuf::from).filter(|p| is_executable(p)) {
        let abs = std::path::absolute(&override_bin).unwrap_or(override_bin);
        return Some(unwrap_native_codex(&abs).unwrap_or(abs));
    }

    let mut candidates = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_candidate = |path: PathBuf| {
        if !is_executable(&path) {
            return;
        }
        let abs = std::path::absolute(&path).unwrap_or(path);
        let unwrapped = unwrap_native_codex(&abs).unwrap_or(abs);
        let dedup_key = fs::canonicalize(&unwrapped).unwrap_or_else(|_| unwrapped.clone());
        if seen.insert(dedup_key) {
            candidates.push(unwrapped);
        }
    };

    for dir in dirs {
        push_candidate(dir.join("codex"));
    }
    for path in bundled_codex_candidates() {
        push_candidate(path);
    }

    if candidates.len() <= 1 {
        return candidates.into_iter().next();
    }

    let mut best: Option<(Option<SemverKey>, PathBuf)> = None;
    for bin in candidates {
        let ver = probe_output(&bin, &["--version"], 256).and_then(|out| parse_codex_semver(&out));
        let replace = match &best {
            None => true,
            Some((best_ver, _)) => ver > *best_ver,
        };
        if replace {
            best = Some((ver, bin));
        }
    }
    best.map(|(_, bin)| bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ranks_newer_codex_and_prerelease_numerically() {
        let old = parse_codex_semver("codex-cli 0.149.1\n").unwrap();
        let alpha2 = parse_codex_semver("codex-cli 0.176.0-alpha.2").unwrap();
        let alpha10 = parse_codex_semver("codex-cli 0.176.0-alpha.10").unwrap();
        let stable = parse_codex_semver("codex-cli 0.176.0").unwrap();
        assert!(alpha2 > old);
        assert!(alpha10 > alpha2);
        assert!(stable > alpha10);
        assert_eq!(parse_codex_semver("2026.8.5 macos-arm64"), None);
    }
}
