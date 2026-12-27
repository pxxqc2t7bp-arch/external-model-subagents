//! Shared domain contracts and pure-`std` utilities for the Embedded ADE.
//!
//! Zero private model names, zero internal gateway ports, and zero third-party
//! crates beyond `serde_json` (+ Unix `libc`).

pub mod prompt;
pub mod repo_map;
pub mod room;
pub mod store;
pub mod workflow;

use serde_json::{json, Value};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdeErrorKind {
    InvalidInput,
    Conflict,
    NotFound,
    Forbidden,
    ScopeViolation,
    BudgetExceeded,
    Io,
    Internal,
}

impl AdeErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
            Self::NotFound => "not_found",
            Self::Forbidden => "forbidden",
            Self::ScopeViolation => "scope_violation",
            Self::BudgetExceeded => "budget_exceeded",
            Self::Io => "io",
            Self::Internal => "internal",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdeError {
    pub kind: AdeErrorKind,
    pub message: String,
    pub suggestion: Option<String>,
}

impl AdeError {
    pub fn new(kind: AdeErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            suggestion: None,
        }
    }

    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        let s = suggestion.into();
        if !s.trim().is_empty() {
            self.suggestion = Some(s);
        }
        self
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "message": self.message,
            "suggestion": self.suggestion,
        })
    }
}

impl fmt::Display for AdeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind.as_str(), self.message)?;
        if let Some(ref hint) = self.suggestion {
            write!(f, " ({hint})")?;
        }
        Ok(())
    }
}

impl std::error::Error for AdeError {}

pub type AdeResult<T> = Result<T, AdeError>;

/// Progressive 3-tier execution triage: Chat (0-overhead), Quick (1-step fast lane), Plan (CAS-gated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionTier {
    Chat,
    Quick,
    Plan,
}

impl ExecutionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Quick => "quick",
            Self::Plan => "plan",
        }
    }

    pub fn parse(raw: &str) -> AdeResult<Self> {
        match raw {
            "chat" => Ok(Self::Chat),
            "quick" => Ok(Self::Quick),
            "plan" => Ok(Self::Plan),
            _ => Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                format!("unknown execution tier: {raw}"),
            )),
        }
    }
}

/// Path boundary contract supporting allowlist, high-risk denylist, and monotonic child convergence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopePolicy {
    pub allowed_paths: Vec<String>,
    pub protected_paths: Vec<String>,
    pub enforce: bool,
}

impl ScopePolicy {
    pub fn to_json(&self) -> Value {
        json!({
            "allowed_paths": self.allowed_paths,
            "protected_paths": self.protected_paths,
            "enforce": self.enforce,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            allowed_paths: json_string_vec(v.get("allowed_paths")),
            protected_paths: json_string_vec(v.get("protected_paths")),
            enforce: v.get("enforce").and_then(Value::as_bool).unwrap_or(true),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
}

impl FileStat {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "additions": self.additions,
            "deletions": self.deletions,
        })
    }

    pub fn from_json(v: &Value) -> AdeResult<Self> {
        let path = v
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| AdeError::new(AdeErrorKind::InvalidInput, "missing file stat path"))?
            .to_string();
        Ok(Self {
            path,
            additions: v.get("additions").and_then(Value::as_u64).unwrap_or(0) as u32,
            deletions: v.get("deletions").and_then(Value::as_u64).unwrap_or(0) as u32,
        })
    }
}

/// Five-element deterministic verification card produced at 0 LLM tokens by default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceCard {
    pub todo_id: String,
    pub plan_rev: u64,
    pub base_tree_oid: String,
    pub changed_files_stat: Vec<FileStat>,
    pub executed_command: String,
    pub exit_code: i32,
    pub output_tail: String,
    pub patch_sha256: String,
    pub open_risks_and_untested: Vec<String>,
    pub verified_at_ms: u64,
}

impl EvidenceCard {
    pub fn passed(&self) -> bool {
        self.exit_code == 0
    }

    pub fn to_json(&self) -> Value {
        json!({
            "todo_id": self.todo_id,
            "plan_rev": self.plan_rev,
            "base_tree_oid": self.base_tree_oid,
            "changed_files_stat": self.changed_files_stat.iter().map(FileStat::to_json).collect::<Vec<_>>(),
            "executed_command": self.executed_command,
            "exit_code": self.exit_code,
            "output_tail": self.output_tail,
            "patch_sha256": self.patch_sha256,
            "open_risks_and_untested": self.open_risks_and_untested,
            "verified_at_ms": self.verified_at_ms,
        })
    }

    pub fn from_json(v: &Value) -> AdeResult<Self> {
        let str_field = |k: &str| -> AdeResult<String> {
            v.get(k)
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| {
                    AdeError::new(AdeErrorKind::InvalidInput, format!("missing evidence.{k}"))
                })
        };
        let mut stats = Vec::new();
        if let Some(arr) = v.get("changed_files_stat").and_then(Value::as_array) {
            for item in arr {
                stats.push(FileStat::from_json(item)?);
            }
        }
        Ok(Self {
            todo_id: str_field("todo_id")?,
            plan_rev: v.get("plan_rev").and_then(Value::as_u64).unwrap_or(0),
            base_tree_oid: str_field("base_tree_oid")?,
            changed_files_stat: stats,
            executed_command: str_field("executed_command")?,
            exit_code: v.get("exit_code").and_then(Value::as_i64).unwrap_or(-1) as i32,
            output_tail: v
                .get("output_tail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            patch_sha256: str_field("patch_sha256")?,
            open_risks_and_untested: json_string_vec(v.get("open_risks_and_untested")),
            verified_at_ms: v.get("verified_at_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// Explicit native `session_id` binding for incremental resume; never guesses `last`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionBinding {
    pub bound_session_id: Option<String>,
    pub session_epoch: u64,
    pub attached_external: bool,
    pub last_cleared_at_ms: Option<u64>,
}

impl SessionBinding {
    pub fn clear(&mut self, now_ms: u64) {
        self.bound_session_id = None;
        self.attached_external = false;
        self.session_epoch = self.session_epoch.saturating_add(1);
        self.last_cleared_at_ms = Some(now_ms);
    }

    pub fn bind(&mut self, session_id: String, attached_external: bool) -> AdeResult<()> {
        let trimmed = session_id.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("last") {
            return Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                "session_id must be an explicit non-empty ID and never 'last'",
            ));
        }
        self.bound_session_id = Some(trimmed.to_string());
        self.attached_external = attached_external;
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "bound_session_id": self.bound_session_id,
            "session_epoch": self.session_epoch,
            "attached_external": self.attached_external,
            "last_cleared_at_ms": self.last_cleared_at_ms,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            bound_session_id: v
                .get("bound_session_id")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            session_epoch: v.get("session_epoch").and_then(Value::as_u64).unwrap_or(0),
            attached_external: v
                .get("attached_external")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            last_cleared_at_ms: v.get("last_cleared_at_ms").and_then(Value::as_u64),
        }
    }
}

/// Dual-mode Tab completion toggle (persisted in `ui-preferences`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionMode {
    /// Mode A (default): 100% local, 0 LLM tokens, < 5ms SLO.
    Local,
    /// Mode B (opt-in): project-aware AI ghost text with 600ms debounce, abort, redaction & 1.5s fallback.
    AiAssist,
}

impl CompletionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::AiAssist => "ai_assist",
        }
    }

    pub fn parse(raw: &str) -> AdeResult<Self> {
        match raw {
            "local" => Ok(Self::Local),
            "ai_assist" => Ok(Self::AiAssist),
            _ => Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                format!("unknown completion mode: {raw}"),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    File,
    Dir,
    Symbol,
    Role,
    Command,
    Template,
    GhostText,
}

impl CompletionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Symbol => "symbol",
            Self::Role => "role",
            Self::Command => "command",
            Self::Template => "template",
            Self::GhostText => "ghost_text",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub insert_text: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub score: u32,
}

impl CompletionItem {
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "insert_text": self.insert_text,
            "kind": self.kind.as_str(),
            "detail": self.detail,
            "score": self.score,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolTier {
    Lsp,
    Ast,
    Lex,
}

impl SymbolTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lsp => "lsp",
            Self::Ast => "ast",
            Self::Lex => "lex",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "lsp" => Self::Lsp,
            "ast" => Self::Ast,
            _ => Self::Lex,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSymbol {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub line: u32,
    pub end_line: u32,
    pub signature: String,
    pub tier: SymbolTier,
}

impl RepoSymbol {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "kind": self.kind,
            "path": self.path,
            "line": self.line,
            "end_line": self.end_line,
            "signature": self.signature,
            "tier": self.tier.as_str(),
        })
    }

    pub fn from_json(v: &Value) -> AdeResult<Self> {
        let s = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let name = s("name");
        let path = s("path");
        if name.is_empty() || path.is_empty() {
            return Err(AdeError::new(
                AdeErrorKind::InvalidInput,
                "symbol requires non-empty name and path",
            ));
        }
        Ok(Self {
            name,
            kind: s("kind"),
            path,
            line: v.get("line").and_then(Value::as_u64).unwrap_or(1) as u32,
            end_line: v.get("end_line").and_then(Value::as_u64).unwrap_or(1) as u32,
            signature: s("signature"),
            tier: SymbolTier::parse(v.get("tier").and_then(Value::as_str).unwrap_or("lex")),
        })
    }
}

pub fn json_string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pure-`std` SHA-256 hex digest (FIPS 180-4) for patch, plan, and file content integrity.
pub fn sha256_hex(data: &[u8]) -> String {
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
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut buf = data.to_vec();
    buf.push(0x80);
    while (buf.len() % 64) != 56 {
        buf.push(0);
    }
    buf.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in buf.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_abc() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn session_binding_rejects_last_and_increments_epoch_on_clear() {
        let mut binding = SessionBinding::default();
        assert!(binding.bind("last".into(), false).is_err());
        binding.bind("sess_123".into(), true).unwrap();
        assert_eq!(binding.bound_session_id.as_deref(), Some("sess_123"));
        binding.clear(1_700_000_000);
        assert_eq!(binding.bound_session_id, None);
        assert_eq!(binding.session_epoch, 1);
    }
}
