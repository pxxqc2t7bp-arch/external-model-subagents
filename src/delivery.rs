//! Worker delivery policy and the private patch receipt.

use crate::error::{ErrorKind, RichError};
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScopeMode {
    #[default]
    Enforce,
    Warn,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeliveryState {
    #[default]
    NotRequested,
    Passed,
    Rejected,
    Inconclusive,
}

impl DeliveryState {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::Passed => "passed",
            Self::Rejected => "rejected",
            Self::Inconclusive => "inconclusive",
        }
    }
    pub fn blocks(self) -> bool {
        matches!(self, Self::Rejected | Self::Inconclusive)
    }
}

#[derive(Clone, Debug)]
pub struct TrustedVerifier {
    pub name: String,
    pub(crate) argv: Vec<String>,
    pub(crate) timeout: Duration,
    pub(crate) env: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct DeliveryPolicy {
    pub(crate) handoff_include_patch: bool,
    pub allowed_paths: Option<Vec<String>>,
    pub scope_mode: ScopeMode,
    pub verifier: Option<TrustedVerifier>,
}

fn invalid(message: impl ToString) -> RichError {
    RichError::new(ErrorKind::InvalidInput, message.to_string())
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|v| v.as_str().filter(|s| !s.contains('\0')).map(str::to_owned))
        .collect()
}

impl DeliveryPolicy {
    pub(crate) fn parse(
        args: &Value,
        base: &Self,
        cwd: &Path,
        worktree: bool,
    ) -> Result<Self, RichError> {
        let mut policy = base.clone();
        if let Some(value) = args.get("handoff_include_patch") {
            policy.handoff_include_patch = value
                .as_bool()
                .ok_or_else(|| invalid("handoff_include_patch must be a boolean"))?;
        }
        if let Some(value) = args.get("scope_mode") {
            policy.scope_mode = match value.as_str() {
                Some("enforce") => ScopeMode::Enforce,
                Some("warn") => ScopeMode::Warn,
                _ => return Err(invalid("scope_mode must be enforce or warn")),
            };
        }
        if !worktree
            && (args.get("allowed_paths").is_some() || args.get("verify_profile").is_some())
        {
            return Err(invalid("delivery requires worktree: true"));
        }
        if let Some(value) = args.get("allowed_paths") {
            let mut paths =
                strings(value).ok_or_else(|| invalid("allowed_paths must be an array of paths"))?;
            for path in &mut paths {
                let clean = path.strip_suffix('/').unwrap_or(path);
                if Path::new(clean).is_absolute()
                    || clean.split('/').any(|part| matches!(part, "" | "." | ".."))
                    || Path::new(clean)
                        .components()
                        .any(|c| !matches!(c, std::path::Component::Normal(_)))
                {
                    return Err(invalid(
                        "allowed_paths requires literal repository-relative paths",
                    ));
                }
                path.truncate(clean.len());
            }
            policy.allowed_paths = Some(paths);
        }
        if let Some(value) = args.get("verify_profile") {
            let name = value
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| invalid("verify_profile requires a profile name"))?;
            let repo = crate::sandbox::repository_root(cwd).map_err(invalid)?;
            policy.verifier = Some(TrustedVerifier::load(name, &repo)?);
        }
        Ok(policy)
    }
    pub(crate) fn requested(&self) -> bool {
        self.allowed_paths.is_some() || self.verifier.is_some()
    }
}

impl TrustedVerifier {
    fn load(name: &str, repo: &Path) -> Result<Self, RichError> {
        let file = match env::var_os("EXT_MODELS_VERIFY_PROFILES_FILE") {
            Some(file) => PathBuf::from(file),
            None => PathBuf::from(
                env::var_os("HOME")
                    .or_else(|| env::var_os("USERPROFILE"))
                    .ok_or_else(|| invalid("no home for verify-profiles.json"))?,
            )
            .join(".gemini/config/plugins/external-model-subagents/verify-profiles.json"),
        };
        let file = fs::canonicalize(file).map_err(invalid)?;
        if file.starts_with(repo) {
            return Err(invalid(
                "verify profiles must be outside the target repository",
            ));
        }
        let profiles: Value =
            serde_json::from_str(&crate::stream::read_config(&file).map_err(invalid)?)
                .map_err(invalid)?;
        let entry = profiles
            .get("profiles")
            .unwrap_or(&profiles)
            .get(name)
            .ok_or_else(|| invalid("unknown verify_profile"))?;
        let mut allowed = false;
        for root in strings(&entry["allowed_repo_roots"])
            .ok_or_else(|| invalid("missing allowed_repo_roots"))?
        {
            if !Path::new(&root).is_absolute() {
                return Err(invalid("allowed_repo_roots must be absolute"));
            }
            allowed |= repo.starts_with(fs::canonicalize(root).map_err(invalid)?);
        }
        if !allowed {
            return Err(invalid("repository not authorized by verify_profile"));
        }
        let argv = strings(&entry["argv"])
            .filter(|argv| argv.first().is_some_and(|s| !s.trim().is_empty()))
            .ok_or_else(|| invalid("verify profile requires fixed nonempty argv"))?;
        let timeout = match entry.get("timeout_ms") {
            None => 180_000,
            Some(n) => n
                .as_u64()
                .filter(|n| (1..=600_000).contains(n))
                .ok_or_else(|| invalid("timeout_ms must be 1..600000"))?,
        };
        let mut env = Vec::new();
        if let Some(vars) = entry.get("env") {
            for (key, value) in vars
                .as_object()
                .ok_or_else(|| invalid("env must be an object"))?
            {
                let value = value
                    .as_str()
                    .filter(|v| !v.contains('\0') && !key.is_empty() && !key.contains(['\0', '=']))
                    .ok_or_else(|| invalid("invalid verifier env"))?;
                env.push((key.clone(), value.into()));
            }
        }
        Ok(Self {
            name: name.into(),
            argv,
            timeout: Duration::from_millis(timeout),
            env,
        })
    }
}

#[derive(Debug, Default)]
pub struct DeliveryReport {
    pub state: DeliveryState,
    pub changed_files: Vec<String>,
    pub out_of_scope_files: Vec<String>,
    pub verify_exit_code: Option<i32>,
    pub verify_duration_ms: Option<u64>,
    pub verify_output_tail: String,
    pub verifier_mutated_tree: bool,
    pub verify_status: &'static str,
}

impl DeliveryReport {
    pub(crate) fn inventory(
        &mut self,
        data: &[u8],
        truncated: bool,
        policy: Option<&DeliveryPolicy>,
    ) {
        let mut fields = data.split_inclusive(|&byte| byte == 0);
        let mut complete = !truncated;
        while fields.next().is_some() {
            let Some(path) = fields.next().and_then(|s| s.strip_suffix(&[0])) else {
                complete = false;
                break;
            };
            let path = String::from_utf8_lossy(path);
            complete &= matches!(path, std::borrow::Cow::Borrowed(_));
            if let Some(allowed) = policy.and_then(|p| p.allowed_paths.as_ref()) {
                if !allowed.iter().any(|prefix| {
                    path == prefix.as_str()
                        || path
                            .strip_prefix(prefix)
                            .is_some_and(|s| s.starts_with('/'))
                }) {
                    self.out_of_scope_files.push(path.to_string());
                }
            }
            self.changed_files.push(path.into_owned());
        }
        self.state = if !complete {
            DeliveryState::Inconclusive
        } else if let Some(policy) = policy {
            if policy.scope_mode == ScopeMode::Enforce && !self.out_of_scope_files.is_empty() {
                DeliveryState::Rejected
            } else {
                DeliveryState::Passed
            }
        } else {
            DeliveryState::NotRequested
        };
    }
    pub(crate) fn verify_json(&self, verifier: Option<&TrustedVerifier>) -> Value {
        verifier.map_or(Value::Null, |v| object!("profile": v.name.as_str(), "status": self.verify_status,"exit_code":self.verify_exit_code,"duration_ms":self.verify_duration_ms,"output_tail":self.verify_output_tail.as_str(),"verifier_mutated_tree":self.verifier_mutated_tree))
    }
}

pub(crate) struct PatchManifest<'a> {
    pub call_id: &'a str,
    pub repo_root: &'a Path,
    pub baseline_tree: &'a str,
    pub result_tree: &'a str,
    pub patch_sha256: &'a str,
    pub diff_stat: &'a str,
    pub report: &'a DeliveryReport,
    pub verifier: Option<&'a TrustedVerifier>,
}
impl PatchManifest<'_> {
    pub fn write(self) -> Result<(), String> {
        use std::io::{BufWriter, Write};
        let report = self.report;
        let header = object!("call_id":self.call_id,"repo_root":self.repo_root.to_string_lossy().as_ref(),"baseline_tree":self.baseline_tree,"result_tree":self.result_tree,"patch_sha256":self.patch_sha256,"delivery_state":report.state.label(),"diff_stat":self.diff_stat,"verify":report.verify_json(self.verifier),"out_of_scope_count":report.out_of_scope_files.len(),"out_of_scope_preview":report.out_of_scope_files.iter().take(8).map(|s| crate::stream::truncate_chars(s,256)).collect::<Vec<_>>());
        let (_, file) =
            crate::stream::open_artifact_writer(&format!("{}.patch.json", self.call_id))?;
        let mut writer = BufWriter::new(file);
        let header = header.to_string();
        (|| -> std::io::Result<()> {
            writer.write_all(&header.as_bytes()[..header.len() - 1])?;
            writer.write_all(b",\n\"changed_files\":")?;
            serde_json::to_writer(&mut writer, &report.changed_files)?;
            writer.write_all(b",\"out_of_scope_files\":")?;
            serde_json::to_writer(&mut writer, &report.out_of_scope_files)?;
            writer.write_all(b"}\n")?;
            writer.flush()
        })()
        .map_err(|err| err.to_string())
    }
}

pub(crate) struct Sha256 {
    hash: [u32; 8],
    block: [u8; 64],
    length: u64,
}
impl Sha256 {
    pub(crate) fn copy(
        reader: &mut dyn std::io::Read,
        writer: &mut dyn std::io::Write,
    ) -> std::io::Result<String> {
        let mut hash = Self::new();
        let mut buffer = [0; 8192];
        loop {
            let size = reader.read(&mut buffer)?;
            if size == 0 {
                return Ok(hash.finish());
            }
            writer.write_all(&buffer[..size])?;
            hash.update(&buffer[..size]);
        }
    }
    pub(crate) fn new() -> Self {
        Self {
            hash: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0; 64],
            length: 0,
        }
    }
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            let offset = self.length as usize % 64;
            let count = input.len().min(64 - offset);
            self.block[offset..offset + count].copy_from_slice(&input[..count]);
            self.length += count as u64;
            input = &input[count..];
            if offset + count == 64 {
                self.compress();
            }
        }
    }
    pub(crate) fn finish(mut self) -> String {
        use std::fmt::Write;
        let bits = self.length.wrapping_mul(8).to_be_bytes();
        self.update(&[128]);
        self.update(&[0; 64][..(56usize.wrapping_sub(self.length as usize) % 64)]);
        self.update(&bits);
        let mut hex = String::with_capacity(64);
        for word in self.hash {
            write!(hex, "{word:08x}").expect("String writer");
        }
        hex
    }
    fn compress(&mut self) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut words = [0u32; 64];
        for (slot, bytes) in words.iter_mut().zip(self.block.chunks_exact(4)) {
            *slot = u32::from_be_bytes(bytes.try_into().unwrap());
        }
        for index in 16..64 {
            let x = words[index - 15];
            let y = words[index - 2];
            words[index] = words[index - 16]
                .wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3))
                .wrapping_add(words[index - 7])
                .wrapping_add(y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10));
        }
        let mut state = self.hash;
        for (word, k) in words.into_iter().zip(K) {
            let [a, b, c, d, e, f, g, h] = state;
            let first = h
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(k)
                .wrapping_add(word);
            let second = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                .wrapping_add((a & b) ^ (a & c) ^ (b & c));
            state = [
                first.wrapping_add(second),
                a,
                b,
                c,
                d.wrapping_add(first),
                e,
                f,
                g,
            ];
        }
        for (slot, word) in self.hash.iter_mut().zip(state) {
            *slot = slot.wrapping_add(word);
        }
    }
}
