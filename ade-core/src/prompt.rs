//! Dual-mode Tab completion and manual one-shot prompt enhancement.
//! Mode A is entirely local; mode B only assembles redacted prompts for an opt-in caller.

use crate::repo_map::RepoMapIndex;
use crate::{CompletionItem, CompletionKind, RepoSymbol};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub const AI_COMPLETION_DEBOUNCE_MS: u64 = 600;
pub const AI_COMPLETION_TIMEOUT_MS: u64 = 1_500;
pub const REMOTE_ENHANCE_TIMEOUT_MS: u64 = 8_000;

const SLASH_COMMANDS: [(&str, &str); 6] = [
    ("/quick", "Run a focused quick task"),
    ("/plan", "Create an implementation plan"),
    ("/enhance", "Enhance the current prompt once"),
    ("/verify", "Run verification and summarize evidence"),
    ("/clear", "Clear the current draft"),
    ("/map", "Show the ranked repository map"),
];

#[derive(Clone, Debug)]
struct CompletionEntry {
    text: String,
    key: String,
}

#[derive(Clone, Debug, Default)]
pub struct LocalCompletionIndex {
    files: Vec<CompletionEntry>,
    dirs: Vec<CompletionEntry>,
    symbols: Vec<RepoSymbol>,
    symbol_keys: Vec<String>,
    roles: Vec<CompletionEntry>,
}

impl LocalCompletionIndex {
    pub fn from_repo_map(index: &RepoMapIndex, roles: &[String]) -> Self {
        Self::from_parts(
            index.files.keys().cloned().collect(),
            index
                .files
                .values()
                .flat_map(|file| file.symbols.iter().cloned())
                .collect(),
            roles.to_vec(),
        )
    }

    pub fn from_parts(
        files: Vec<String>,
        mut symbols: Vec<RepoSymbol>,
        roles: Vec<String>,
    ) -> Self {
        let mut directories = BTreeSet::new();
        let files = files
            .into_iter()
            .map(|path| {
                let path = normalize_path(&path);
                let mut parent = path.as_str();
                while let Some((dir, _)) = parent.rsplit_once('/') {
                    directories.insert(dir.to_string());
                    parent = dir;
                }
                entry(path)
            })
            .collect();
        let dirs = directories.into_iter().map(entry).collect();
        symbols.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line))
        });
        let symbol_keys = symbols
            .iter()
            .map(|symbol| symbol.name.to_lowercase())
            .collect();
        Self {
            files,
            dirs,
            symbols,
            symbol_keys,
            roles: roles.into_iter().map(entry).collect(),
        }
    }
}

fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn entry(text: String) -> CompletionEntry {
    let key = text.to_lowercase();
    CompletionEntry { text, key }
}

#[derive(Clone, Copy)]
enum CandidateSource {
    File,
    Dir,
    Symbol,
    Role,
}

struct ScoredCandidate {
    score: u32,
    source: CandidateSource,
    index: usize,
}

fn source_order(source: CandidateSource) -> u8 {
    match source {
        CandidateSource::Role => 0,
        CandidateSource::File => 1,
        CandidateSource::Dir => 2,
        CandidateSource::Symbol => 3,
    }
}

fn compare_candidates(a: &ScoredCandidate, b: &ScoredCandidate) -> std::cmp::Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| source_order(a.source).cmp(&source_order(b.source)))
        .then_with(|| a.index.cmp(&b.index))
}

/// Complete `@` references, slash commands, or common engineering intent templates.
/// Matching uses pre-normalized keys and allocates result strings only for returned items.
pub fn complete_local(
    draft: &str,
    cursor: usize,
    index: &LocalCompletionIndex,
    limit: usize,
) -> Vec<CompletionItem> {
    if limit == 0 {
        return Vec::new();
    }
    let before = before_cursor(draft, cursor);
    if let Some(prefix) = trigger_prefix(before, '@') {
        return complete_mentions(prefix, index, limit);
    }
    if let Some(prefix) = trigger_prefix(before, '/') {
        return complete_commands(prefix, limit);
    }
    complete_templates(draft, limit)
}

fn before_cursor(draft: &str, cursor: usize) -> &str {
    let mut cursor = cursor.min(draft.len());
    while !draft.is_char_boundary(cursor) {
        cursor -= 1;
    }
    &draft[..cursor]
}

fn trigger_prefix(before: &str, trigger: char) -> Option<&str> {
    let start = before.rfind(trigger)?;
    if start > 0 {
        let previous = before[..start].chars().next_back()?;
        if !previous.is_whitespace() {
            return None;
        }
    }
    let prefix = &before[start + trigger.len_utf8()..];
    (!prefix.chars().any(char::is_whitespace)).then_some(prefix)
}

fn complete_mentions(
    prefix: &str,
    index: &LocalCompletionIndex,
    limit: usize,
) -> Vec<CompletionItem> {
    let prefix = prefix.to_lowercase();
    let mut scored = Vec::new();
    for (source, entries) in [
        (CandidateSource::Role, &index.roles),
        (CandidateSource::File, &index.files),
        (CandidateSource::Dir, &index.dirs),
    ] {
        for (position, candidate) in entries.iter().enumerate() {
            let score = if matches!(source, CandidateSource::File | CandidateSource::Dir)
                && prefix.contains('/')
            {
                candidate
                    .key
                    .starts_with(&prefix)
                    .then(|| 2_000u32.saturating_sub(candidate.key.len() as u32))
            } else {
                match_score(&candidate.key, &prefix)
            };
            if let Some(score) = score {
                scored.push(ScoredCandidate {
                    score,
                    source,
                    index: position,
                });
            }
        }
    }
    for (position, key) in index.symbol_keys.iter().enumerate() {
        if let Some(score) = match_score(key, &prefix) {
            scored.push(ScoredCandidate {
                score: score.saturating_add(20),
                source: CandidateSource::Symbol,
                index: position,
            });
        }
    }
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit - 1, compare_candidates);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(compare_candidates);
    scored
        .into_iter()
        .map(|candidate| match candidate.source {
            CandidateSource::Role => {
                let text = &index.roles[candidate.index].text;
                completion(
                    format!("@{text}"),
                    format!("@{text}"),
                    CompletionKind::Role,
                    Some("Room role".into()),
                    candidate.score,
                )
            }
            CandidateSource::File => {
                let text = &index.files[candidate.index].text;
                completion(
                    format!("@{text}"),
                    format!("@{text}"),
                    CompletionKind::File,
                    Some("Repository file".into()),
                    candidate.score,
                )
            }
            CandidateSource::Dir => {
                let text = &index.dirs[candidate.index].text;
                completion(
                    format!("@{text}/"),
                    format!("@{text}/"),
                    CompletionKind::Dir,
                    Some("Repository directory".into()),
                    candidate.score,
                )
            }
            CandidateSource::Symbol => {
                let symbol = &index.symbols[candidate.index];
                completion(
                    format!("@{}", symbol.name),
                    format!("@{}", symbol.name),
                    CompletionKind::Symbol,
                    Some(format!("{}:{} · {}", symbol.path, symbol.line, symbol.kind)),
                    candidate.score,
                )
            }
        })
        .collect()
}

fn completion(
    label: String,
    insert_text: String,
    kind: CompletionKind,
    detail: Option<String>,
    score: u32,
) -> CompletionItem {
    CompletionItem {
        label,
        insert_text,
        kind,
        detail,
        score,
    }
}

fn match_score(key: &str, prefix: &str) -> Option<u32> {
    if prefix.is_empty() {
        return Some(100);
    }
    if key.starts_with(prefix) {
        return Some(2_000u32.saturating_sub(key.len() as u32));
    }
    let basename = key.rsplit('/').next().unwrap_or(key);
    if basename.starts_with(prefix) {
        return Some(1_800u32.saturating_sub(basename.len() as u32));
    }
    subsequence_score(key, prefix)
}

fn subsequence_score(key: &str, prefix: &str) -> Option<u32> {
    let mut wanted = prefix.bytes();
    let mut next = wanted.next();
    let mut first = None;
    for (position, byte) in key.bytes().enumerate() {
        if next == Some(byte) {
            if first.is_none() {
                first = Some(position);
            }
            next = wanted.next();
            if next.is_none() {
                let span = position.saturating_sub(first.unwrap_or(position)) as u32;
                return Some(800u32.saturating_sub(span).saturating_sub(key.len() as u32 / 4));
            }
        }
    }
    None
}

fn complete_commands(prefix: &str, limit: usize) -> Vec<CompletionItem> {
    let prefix = prefix.to_ascii_lowercase();
    let mut items: Vec<CompletionItem> = SLASH_COMMANDS
        .iter()
        .filter_map(|(command, detail)| {
            let name = &command[1..];
            match_score(name, &prefix).map(|score| {
                completion(
                    (*command).into(),
                    (*command).into(),
                    CompletionKind::Command,
                    Some((*detail).into()),
                    score,
                )
            })
        })
        .collect();
    items.sort_unstable_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    items.truncate(limit);
    items
}

fn complete_templates(draft: &str, limit: usize) -> Vec<CompletionItem> {
    let normalized = draft.trim_start().to_ascii_lowercase();
    let templates = [
        ("fix ", "fix <observed behavior>; expected <behavior>; add a regression test and run the focused test command"),
        ("refactor ", "refactor <module> to <target structure>; preserve behavior and run existing tests"),
        ("test ", "test <behavior> in <module>; cover success, failure, and boundary cases"),
        ("review ", "review <files or diff> for correctness, regressions, and missing tests; report concrete findings"),
        ("explain ", "explain <symbol or module>, its data flow, dependencies, and relevant invariants"),
    ];
    templates
        .iter()
        .filter(|(intent, _)| normalized.starts_with(intent))
        .take(limit)
        .map(|(_, template)| {
            completion(
                (*template).into(),
                (*template).into(),
                CompletionKind::Template,
                Some("Local engineering prompt template".into()),
                100,
            )
        })
        .collect()
}

pub fn is_sensitive_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || name == "id_rsa"
        || name == "id_ed25519"
        || normalized.contains("secret")
        || normalized.contains("credential")
}

/// Redact configured secrets and common credential shapes without a regex engine.
pub fn redact_for_remote(text: &str, extra_secrets: &[String]) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut cursor = 0usize;
    let mut count = 0usize;
    while cursor < bytes.len() {
        let mut matched_end = None;
        for secret in extra_secrets {
            if !secret.is_empty() && bytes[cursor..].starts_with(secret.as_bytes()) {
                matched_end = Some(cursor + secret.len());
                break;
            }
        }
        if matched_end.is_none() {
            matched_end = credential_end(bytes, cursor);
        }
        if let Some(end) = matched_end {
            output.push_str(&text[copied_until..cursor]);
            output.push_str("[REDACTED]");
            copied_until = end;
            cursor = end;
            count += 1;
        } else {
            cursor += 1;
        }
    }
    if count == 0 {
        return (text.to_string(), 0);
    }
    output.push_str(&text[copied_until..]);
    (output, count)
}

fn credential_end(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = &bytes[start..];
    if rest.starts_with(b"sk-") {
        let len = rest[3..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        return (len >= 12).then_some(start + 3 + len);
    }
    if rest.starts_with(b"AKIA") {
        let len = rest[4..]
            .iter()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            .count();
        return (len >= 16).then_some(start + 4 + 16);
    }
    if rest.starts_with(b"ghp_") {
        let len = rest[4..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        return (len >= 16).then_some(start + 4 + len);
    }
    if rest.starts_with(b"Bearer ") {
        let len = rest[7..].iter().take_while(|b| !b.is_ascii_whitespace()).count();
        return (len > 0).then_some(start + 7 + len);
    }
    if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        return None;
    }
    for key in [b"api_key".as_slice(), b"password".as_slice(), b"token".as_slice()] {
        if rest.len() > key.len() + 1
            && rest[..key.len()].eq_ignore_ascii_case(key)
            && rest[key.len()] == b'='
        {
            let value_start = key.len() + 1;
            let len = rest[value_start..]
                .iter()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'&' | b';' | b','))
                .count();
            return (len > 0).then_some(start + value_start + len);
        }
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AiGhostContext {
    pub draft: String,
    pub cursor: usize,
    pub active_file: Option<String>,
    pub selection: Option<String>,
    pub repo_map_slice: Option<String>,
    pub recent_room_messages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactedRemotePrompt {
    pub system_prompt: String,
    pub user_prompt: String,
    pub redactions_applied: usize,
    pub excluded_paths: Vec<String>,
    pub timeout_ms: u64,
}

struct PreparedContext {
    draft: String,
    cursor: usize,
    active_file: Option<String>,
    selection: Option<String>,
    repo_map_slice: Option<String>,
    recent_room_messages: Vec<String>,
    redactions: usize,
    excluded_paths: Vec<String>,
}

fn prepare_context(ctx: &AiGhostContext, extra_secrets: &[String]) -> PreparedContext {
    let mut redactions = 0;
    let mut excluded_paths = Vec::new();
    let active_is_sensitive = ctx
        .active_file
        .as_deref()
        .is_some_and(is_sensitive_path);
    if active_is_sensitive {
        if let Some(path) = &ctx.active_file {
            excluded_paths.push(path.clone());
        }
    }
    let active_file = if active_is_sensitive {
        None
    } else {
        ctx.active_file.clone()
    };
    let selection = if active_is_sensitive {
        None
    } else {
        ctx.selection.as_ref().map(|selection| {
            let (text, hits) = redact_for_remote(selection, extra_secrets);
            redactions += hits;
            text
        })
    };
    let original_cursor = before_cursor(&ctx.draft, ctx.cursor).len();
    let (draft_before, before_hits) =
        redact_for_remote(&ctx.draft[..original_cursor], extra_secrets);
    let (draft_after, after_hits) =
        redact_for_remote(&ctx.draft[original_cursor..], extra_secrets);
    redactions += before_hits + after_hits;
    let redacted_cursor = draft_before.len();
    let draft = format!("{draft_before}{draft_after}");
    let repo_map_slice = ctx.repo_map_slice.as_ref().map(|slice| {
        let mut kept = String::new();
        for line in slice.lines() {
            let sensitive = line.split_whitespace().find_map(|token| {
                let path = token.trim_matches(|c: char| "#-`:[](){}".contains(c));
                is_sensitive_path(path).then(|| path.to_string())
            });
            if let Some(path) = sensitive {
                excluded_paths.push(path);
            } else {
                kept.push_str(line);
                kept.push('\n');
            }
        }
        let (text, hits) = redact_for_remote(&kept, extra_secrets);
        redactions += hits;
        text
    });
    let recent_room_messages = ctx
        .recent_room_messages
        .iter()
        .map(|message| {
            let (text, hits) = redact_for_remote(message, extra_secrets);
            redactions += hits;
            text
        })
        .collect();
    excluded_paths.sort();
    excluded_paths.dedup();
    PreparedContext {
        draft,
        cursor: redacted_cursor,
        active_file,
        selection,
        repo_map_slice,
        recent_room_messages,
        redactions,
        excluded_paths,
    }
}

pub fn build_ai_completion_prompt(
    ctx: &AiGhostContext,
    extra_secrets: &[String],
) -> RedactedRemotePrompt {
    let prepared = prepare_context(ctx, extra_secrets);
    let before = before_cursor(&prepared.draft, prepared.cursor);
    let after = prepared.draft.get(before.len()..).unwrap_or("");
    let mut user = format!(
        "Continue the draft at <cursor>. Return only one short plain-text continuation.\nDraft: {before}<cursor>{after}\n"
    );
    if let Some(path) = prepared.active_file {
        user.push_str(&format!("Active file: {path}\n"));
    }
    if let Some(selection) = prepared.selection {
        user.push_str(&format!("Selection:\n{selection}\n"));
    }
    if let Some(slice) = prepared.repo_map_slice {
        user.push_str(&format!("Project map:\n{slice}\n"));
    }
    if !prepared.recent_room_messages.is_empty() {
        user.push_str("Recent room context:\n");
        for message in prepared.recent_room_messages.iter().rev().take(5).rev() {
            user.push_str(&format!("- {message}\n"));
        }
    }
    RedactedRemotePrompt {
        system_prompt: "You complete software-engineering drafts inline. Preserve the author's intent and project terminology. Output only concise ghost text: no Markdown fences, explanations, or repeated draft prefix.".into(),
        user_prompt: user,
        redactions_applied: prepared.redactions,
        excluded_paths: prepared.excluded_paths,
        timeout_ms: AI_COMPLETION_TIMEOUT_MS,
    }
}

pub fn sanitize_ghost_text(draft_before_cursor: &str, raw_completion: &str) -> Option<String> {
    let without_fences = raw_completion
        .lines()
        .filter(|line| !line.trim_start().starts_with("```"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut text = without_fences.trim().to_string();
    for prefix in [
        draft_before_cursor.trim(),
        draft_before_cursor.lines().next_back().unwrap_or("").trim(),
    ] {
        if !prefix.is_empty() && text.starts_with(prefix) {
            text = text[prefix.len()..].trim_start().to_string();
        }
    }
    let mut single_paragraph = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !single_paragraph.is_empty() {
                single_paragraph.push(' ');
            }
            single_paragraph.push(character);
            pending_space = false;
        }
        if single_paragraph.chars().count() >= 240 {
            break;
        }
    }
    (!single_paragraph.is_empty()).then_some(single_paragraph)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnhancedPrompt {
    pub mode: String,
    pub original: String,
    pub enhanced: String,
    pub redactions_applied: usize,
    pub excluded_paths: Vec<String>,
    pub fallback_used: bool,
}

impl EnhancedPrompt {
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "original": self.original,
            "enhanced": self.enhanced,
            "redactions_applied": self.redactions_applied,
            "excluded_paths": self.excluded_paths,
            "fallback_used": self.fallback_used,
        })
    }
}

pub fn enhance_local(
    draft: &str,
    active_file: Option<&str>,
    repo_slice: Option<&str>,
) -> EnhancedPrompt {
    let scope = active_file.unwrap_or("Identify the smallest relevant modules from the repository map.");
    let mut enhanced = format!(
        "Goal\n{}\n\nScope\n- Primary file or area: {scope}\n- Keep changes limited to modules required by the goal.\n\nConstraints\n- Follow existing project conventions and public contracts.\n- Do not add dependencies or unrelated refactors.\n- Preserve existing behavior except where the goal requires a change.\n\nAcceptance commands\n- Run the focused tests for changed modules.\n- Run the repository's required lint and full test checks.\n- Report commands, exit codes, and any unverified cases.\n",
        draft.trim()
    );
    if let Some(slice) = repo_slice {
        enhanced.push_str("\nRepository context\n");
        enhanced.push_str(slice);
        enhanced.push('\n');
    }
    EnhancedPrompt {
        mode: "local".into(),
        original: draft.to_string(),
        enhanced,
        redactions_applied: 0,
        excluded_paths: Vec::new(),
        fallback_used: false,
    }
}

pub fn build_remote_enhance_prompt(
    ctx: &AiGhostContext,
    extra_secrets: &[String],
) -> RedactedRemotePrompt {
    let prepared = prepare_context(ctx, extra_secrets);
    let mut user = format!("Improve this engineering prompt without solving the task:\n{}\n", prepared.draft);
    if let Some(path) = prepared.active_file {
        user.push_str(&format!("Active file: {path}\n"));
    }
    if let Some(selection) = prepared.selection {
        user.push_str(&format!("Selection:\n{selection}\n"));
    }
    if let Some(slice) = prepared.repo_map_slice {
        user.push_str(&format!("Project map:\n{slice}\n"));
    }
    if !prepared.recent_room_messages.is_empty() {
        user.push_str("Recent room context:\n");
        for message in prepared.recent_room_messages.iter().rev().take(5).rev() {
            user.push_str(&format!("- {message}\n"));
        }
    }
    RedactedRemotePrompt {
        system_prompt: "Rewrite the user's draft as a precise one-shot software-engineering prompt. Organize goal, scope, constraints, and acceptance commands. Preserve intent, omit secrets, and return only the improved prompt.".into(),
        user_prompt: user,
        redactions_applied: prepared.redactions,
        excluded_paths: prepared.excluded_paths,
        timeout_ms: REMOTE_ENHANCE_TIMEOUT_MS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolTier;
    use std::time::Instant;

    #[test]
    fn sensitive_paths_and_common_credentials_are_redacted() {
        assert!(is_sensitive_path("config/.env.production"));
        assert!(is_sensitive_path("keys/server.pem"));
        assert!(is_sensitive_path("src/client_credentials.json"));
        assert!(!is_sensitive_path("src/environment.rs"));
        let input = "sk-abcdefghijkl AKIA1234567890ABCDEF ghp_abcdefghijklmnop Bearer abc.def api_key=xyz password=hello token=tok extra";
        let (redacted, hits) = redact_for_remote(input, &["extra".into()]);
        assert_eq!(hits, 8);
        assert!(!redacted.contains("abcdefghijkl"));
        assert!(!redacted.contains("AKIA"));
        assert!(!redacted.contains("xyz"));
        assert!(!redacted.contains("extra"));
        assert_eq!(redacted.matches("[REDACTED]").count(), 8);
    }

    #[test]
    fn ten_thousand_file_completion_meets_local_latency_budget() {
        let files = (0..10_000)
            .map(|index| format!("src/module/file_{index:05}.rs"))
            .collect();
        let index = LocalCompletionIndex::from_parts(files, Vec::new(), vec!["reviewer".into()]);
        let draft = "@src/module/file_09999";
        let started = Instant::now();
        let items = complete_local(draft, draft.len(), &index, 5);
        let elapsed = started.elapsed();
        assert_eq!(items[0].insert_text, "@src/module/file_09999.rs");
        assert!(elapsed.as_millis() < 5, "local completion took {elapsed:?}");
        let broad_started = Instant::now();
        let broad = complete_local("@file_", 6, &index, 5);
        let broad_elapsed = broad_started.elapsed();
        assert_eq!(broad.len(), 5);
        assert!(
            broad_elapsed.as_millis() < 5,
            "broad local completion took {broad_elapsed:?}"
        );
        assert_eq!(complete_local("/en", 3, &index, 2)[0].label, "/enhance");
        assert_eq!(complete_local("fix ", 4, &index, 2)[0].kind, CompletionKind::Template);
    }

    #[test]
    fn remote_prompts_exclude_sensitive_selection_and_redact_context() {
        let ctx = AiGhostContext {
            draft: "fix token=abc".into(),
            cursor: 13,
            active_file: Some(".env.local".into()),
            selection: Some("private selection".into()),
            repo_map_slice: Some("## src/lib.rs\n## keys/server.pem\n".into()),
            recent_room_messages: vec!["use sk-abcdefghijkl".into()],
        };
        let prompt = build_ai_completion_prompt(&ctx, &[]);
        assert_eq!(prompt.timeout_ms, AI_COMPLETION_TIMEOUT_MS);
        assert!(prompt.redactions_applied >= 2);
        assert!(!prompt.user_prompt.contains("private selection"));
        assert!(!prompt.user_prompt.contains("server.pem"));
        assert!(!prompt.user_prompt.contains("abcdefghijkl"));
        assert!(prompt.user_prompt.contains("Draft: fix [REDACTED]<cursor>"));
        assert!(prompt.excluded_paths.contains(&".env.local".into()));
        let enhanced = build_remote_enhance_prompt(&ctx, &[]);
        assert_eq!(enhanced.timeout_ms, REMOTE_ENHANCE_TIMEOUT_MS);
    }

    #[test]
    fn ghost_text_and_local_enhancement_are_bounded_and_structured() {
        let ghost = sanitize_ghost_text(
            "fix the parser",
            "```text\nfix the parser and add a regression test\n```",
        );
        assert_eq!(ghost.as_deref(), Some("and add a regression test"));
        let enhanced = enhance_local("fix parser", Some("src/parser.rs"), Some("## src/parser.rs"));
        assert_eq!(enhanced.mode, "local");
        assert!(enhanced.enhanced.contains("Goal"));
        assert!(enhanced.enhanced.contains("Acceptance commands"));
        assert_eq!(enhanced.to_json()["fallback_used"], false);
    }

    #[test]
    fn symbol_completion_uses_repo_symbols() {
        let index = LocalCompletionIndex::from_parts(
            vec!["src/a.rs".into()],
            vec![RepoSymbol {
                name: "parse_config".into(),
                kind: "function".into(),
                path: "src/a.rs".into(),
                line: 3,
                end_line: 4,
                signature: "fn parse_config()".into(),
                tier: SymbolTier::Lex,
            }],
            Vec::new(),
        );
        let items = complete_local("@parse", 6, &index, 3);
        assert!(items.iter().any(|item| item.label == "@parse_config"));
    }
}
