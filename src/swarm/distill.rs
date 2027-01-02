//! Cross-tier distillation contracts, monotonic path-scope narrowing, and zero-pollution receipts.

use crate::error::{ErrorKind, RichError};
use crate::harness::TargetRunResult;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

const DISTILL_MARKER: &str = "\n...[distilled; full raw output saved to artifact]...\n";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanContract {
    pub direct_answer: Option<String>,
    pub steps: Vec<String>,
    pub allowed_paths: Option<Vec<String>>,
    pub replan_triggers: Vec<String>,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Completed,
    Friction(String),
    Blocked(String),
    MissingOrInvalid(String),
}

impl ExecStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Completed => "COMPLETED".into(),
            Self::Friction(reason) => format!("FRICTION: {reason}"),
            Self::Blocked(reason) => format!("BLOCKED: {reason}"),
            Self::MissingOrInvalid(detail) => format!("MISSING_STATUS: {detail}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DistilledReceipt {
    pub call_id: String,
    pub status: ExecStatus,
    pub delivery_blocks: bool,
    pub patch_path: Option<PathBuf>,
    pub artifact_path: Option<PathBuf>,
    pub formatted_card: String,
}

fn prefix_chars(s: &str, max_chars: usize) -> &str {
    s.char_indices()
        .nth(max_chars)
        .map_or(s, |(idx, _)| &s[..idx])
}

pub(crate) fn take_chars(s: &str, max_chars: usize) -> String {
    prefix_chars(s, max_chars).to_owned()
}

fn split_budget(cap: usize) -> Option<(usize, usize)> {
    let avail = cap.checked_sub(DISTILL_MARKER.len())?;
    (avail > 16).then(|| {
        let head = (cap * 60 / 100).min((avail * 2) / 3);
        (head, (cap * 30 / 100).min(avail - head))
    })
}

pub(crate) fn distill_chars(text: &str, cap: usize) -> String {
    let trimmed = text.trim();
    let total_chars = trimmed.chars().count();
    if total_chars <= cap {
        return trimmed.to_owned();
    }
    let Some((head_n, tail_n)) = split_budget(cap) else {
        return take_chars(trimmed, cap);
    };
    let head = prefix_chars(trimmed, head_n);
    let tail_start = trimmed
        .char_indices()
        .nth(total_chars.saturating_sub(tail_n))
        .map_or(0, |(i, _)| i);
    format!("{head}{DISTILL_MARKER}{}", &trimmed[tail_start..])
}

fn extract_marker_tail<'a>(mut rest: &'a str, marker: &str) -> Option<&'a str> {
    loop {
        let line_start = rest.trim_start_matches(|c: char| c != '\n' && c.is_whitespace());
        if let Some(after) = line_start.strip_prefix(marker) {
            let extracted = after.trim();
            if !extracted.is_empty() {
                return Some(extracted);
            }
        }
        rest = &rest[rest.find('\n')? + 1..];
    }
}

/// Bounded leaf output summary with optional artifact pointer.
pub fn distill_leaf_output(
    call_id: Option<&str>,
    artifact_path: Option<&Path>,
    raw: &str,
    max_chars: usize,
) -> String {
    let source = extract_marker_tail(raw, "LEAF_SUMMARY:").unwrap_or_else(|| raw.trim());
    let body = distill_chars(source, max_chars.max(128));
    match (call_id, artifact_path) {
        (Some(id), Some(path)) => format!("[leaf_id={id} | artifact={}]\n{body}", path.display()),
        (Some(id), None) => format!("[leaf_id={id}]\n{body}"),
        (None, Some(path)) => format!("[artifact={}]\n{body}", path.display()),
        (None, None) => body,
    }
}

fn is_plan_object(v: &Value) -> bool {
    v.as_object().is_some_and(|m| {
        [
            "direct_answer",
            "steps",
            "allowed_paths",
            "replan_triggers",
            "summary",
        ]
        .iter()
        .any(|k| m.contains_key(*k))
    })
}

fn parse_first_plan_object(text: &str) -> Option<Value> {
    text.match_indices('{').take(16).find_map(|(idx, _)| {
        serde_json::Deserializer::from_str(&text[idx..])
            .into_iter::<Value>()
            .next()
            .and_then(Result::ok)
            .filter(is_plan_object)
    })
}

fn extract_plan_json(raw: &str) -> Option<Value> {
    extract_marker_tail(raw, "ORCHESTRATOR_PLAN:")
        .and_then(extract_fenced_or_inline_json)
        .or_else(|| extract_fenced_or_inline_json(raw))
}

fn extract_fenced_or_inline_json(text: &str) -> Option<Value> {
    let mut rest = text;
    while let Some(open) = rest.find("```") {
        let after_ticks = &rest[open + 3..];
        let body_rest = &after_ticks[after_ticks.find('\n').map_or(0, |i| i + 1)..];
        let Some(close) = body_rest.find("```") else {
            break;
        };
        if let Some(val) = parse_first_plan_object(body_rest[..close].trim()) {
            return Some(val);
        }
        rest = &body_rest[close + 3..];
    }
    parse_first_plan_object(text)
}

fn parse_markdown_list_item(line: &str) -> Option<&str> {
    let t = line.trim();
    if let Some(item) = t
        .strip_prefix("- ")
        .or_else(|| t.strip_prefix("* "))
        .or_else(|| t.strip_prefix("+ "))
    {
        let item = item.trim();
        return (!item.is_empty()).then_some(item);
    }
    let digits_end = t.bytes().take_while(u8::is_ascii_digit).count();
    let after = (digits_end > 0).then(|| &t[digits_end..])?;
    let item = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?
        .trim();
    (!item.is_empty()).then_some(item)
}

fn extract_markdown_steps(raw: &str) -> Vec<String> {
    raw.lines()
        .filter_map(parse_markdown_list_item)
        .take(12)
        .map(|s| take_chars(s, 240))
        .collect()
}

fn capped_str_list(
    map: &serde_json::Map<String, Value>,
    key: &str,
    limit: usize,
    char_cap: usize,
) -> Vec<String> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(limit)
                .map(|s| take_chars(s, char_cap))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse Planner output into a structured [`PlanContract`], supporting direct answers,
/// `ORCHESTRATOR_PLAN:` / fenced JSON objects, and Markdown list fallbacks.
pub fn parse_plan_contract(raw: &str) -> PlanContract {
    if let Some(ans) = extract_marker_tail(raw, "ORCHESTRATOR_DIRECT_ANSWER:") {
        return PlanContract {
            summary: take_chars(ans, 400),
            direct_answer: Some(ans.to_owned()),
            ..Default::default()
        };
    }

    if let Some(val) = extract_plan_json(raw) {
        let map = val.as_object().expect("validated plan object");
        let direct_answer = map
            .get("direct_answer")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut steps = capped_str_list(map, "steps", 12, 240);
        if steps.is_empty() && direct_answer.is_none() {
            steps = extract_markdown_steps(raw);
        }
        let allowed_paths = match map.get("allowed_paths") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => Some(
                arr.iter()
                    .map(|v| {
                        v.as_str()
                            .map_or_else(|| "\0invalid_allowed_path_type".into(), str::to_owned)
                    })
                    .collect(),
            ),
            Some(_) => Some(vec!["\0invalid_allowed_paths_field".into()]),
        };
        let replan_triggers = capped_str_list(map, "replan_triggers", 8, 160);
        let summary = take_chars(
            map.get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(direct_answer.as_deref())
                .or_else(|| steps.first().map(String::as_str))
                .unwrap_or_else(|| raw.trim()),
            400,
        );
        return PlanContract {
            direct_answer,
            steps,
            allowed_paths,
            replan_triggers,
            summary,
        };
    }

    let mut steps = extract_markdown_steps(raw);
    let trimmed = raw.trim();
    let summary = steps
        .first()
        .map_or_else(|| take_chars(trimmed, 400), |s| take_chars(s, 400));
    if steps.is_empty() && !trimmed.is_empty() {
        steps.push(take_chars(&summary, 240));
    }
    PlanContract {
        steps,
        summary,
        ..Default::default()
    }
}

fn sanitize_rel_path(raw: &str) -> Result<String, RichError> {
    let clean = raw.strip_suffix('/').unwrap_or(raw);
    if clean.is_empty()
        || clean.contains('\0')
        || clean.split('/').any(|part| matches!(part, "" | "." | ".."))
        || Path::new(clean)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(RichError::new(
            ErrorKind::InvalidInput,
            format!("invalid allowed_paths entry '{raw}': expected clean relative path"),
        ));
    }
    Ok(clean.to_owned())
}

/// Monotonically narrow `allowed_paths`: `child` entries are sanitized and must each lie within
/// (equal to or strict subpath of) at least one `parent` entry when both are `Some`.
pub fn narrow_allowed_paths(
    parent: Option<&[String]>,
    child: Option<&[String]>,
) -> Result<Option<Vec<String>>, RichError> {
    let Some(child_raw) = child else {
        return Ok(parent.map(|p| p.to_vec()));
    };
    let mut cleaned = Vec::with_capacity(child_raw.len());
    for entry in child_raw {
        let c = sanitize_rel_path(entry)?;
        if !cleaned.contains(&c) {
            cleaned.push(c);
        }
    }
    let Some(parent_paths) = parent else {
        return Ok(Some(cleaned));
    };
    for c in &cleaned {
        let covered = parent_paths.iter().any(|p| {
            let p = p.strip_suffix('/').unwrap_or(p.as_str());
            c == p || c.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
        });
        if !covered {
            return Err(RichError::new(
                ErrorKind::InvalidInput,
                format!(
                    "plan allowed_paths entry '{c}' escapes parent allowed_paths {parent_paths:?}"
                ),
            ));
        }
    }
    Ok(Some(cleaned))
}

fn strip_status_keyword<'a>(rest: &'a str, kw: &str) -> Option<&'a str> {
    let tail = rest
        .get(..kw.len())
        .filter(|head| head.eq_ignore_ascii_case(kw))
        .map(|_| &rest[kw.len()..])?;
    if tail.is_empty()
        || tail
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || matches!(c, ':' | '-'))
    {
        Some(
            tail.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-'))
                .trim(),
        )
    } else {
        None
    }
}

/// Extract [`ExecStatus`] from Executor output lines (`ORCHESTRATOR_STATUS: ...`).
pub fn parse_exec_status(raw: &str) -> ExecStatus {
    for line in raw.lines().rev() {
        let Some(rest) = line.trim().strip_prefix("ORCHESTRATOR_STATUS:") else {
            continue;
        };
        let rest = rest.trim();
        if strip_status_keyword(rest, "COMPLETED").is_some() {
            return ExecStatus::Completed;
        }
        if let Some(r) = strip_status_keyword(rest, "FRICTION") {
            let reason = if r.is_empty() {
                "unspecified friction"
            } else {
                r
            };
            return ExecStatus::Friction(take_chars(reason, 300));
        }
        if let Some(r) = strip_status_keyword(rest, "BLOCKED") {
            let reason = if r.is_empty() {
                "unspecified blocker"
            } else {
                r
            };
            return ExecStatus::Blocked(take_chars(reason, 300));
        }
        return ExecStatus::MissingOrInvalid(format!(
            "unrecognized status '{}'",
            prefix_chars(rest, 120)
        ));
    }
    ExecStatus::MissingOrInvalid("missing ORCHESTRATOR_STATUS line".into())
}

fn is_status_line(line: &str) -> bool {
    line.trim_start().starts_with("ORCHESTRATOR_STATUS:")
}

fn trim_non_status_slice(mut s: &str) -> &str {
    while let Some(rest) = s.trim_start().strip_prefix("ORCHESTRATOR_STATUS:") {
        s = rest.find('\n').map_or("", |nl| &rest[nl + 1..]);
    }
    s = s.trim_start();
    while !s.is_empty() {
        s = s.trim_end();
        let start = s.rfind('\n').map_or(0, |i| i + 1);
        if !is_status_line(&s[start..]) {
            break;
        }
        s = &s[..start];
    }
    s
}

/// Extract a bounded conclusion from arbitrarily large `raw` output in `O(1)` extra heap memory,
/// prioritizing `LEAF_SUMMARY:` when present and skipping `ORCHESTRATOR_STATUS:` lines.
pub fn distill_conclusion_streaming(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let s = extract_marker_tail(raw, "LEAF_SUMMARY:")
        .map(trim_non_status_slice)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trim_non_status_slice(raw));
    if s.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(max_chars.min(2048));
    let mut count = 0usize;
    let mut overflow = false;
    let mut first_line = true;
    'head: for line in s.lines().filter(|l| !is_status_line(l)) {
        if !first_line {
            if count == max_chars {
                overflow = true;
                break;
            }
            out.push('\n');
            count += 1;
        }
        first_line = false;
        for ch in line.chars() {
            if count == max_chars {
                overflow = true;
                break 'head;
            }
            out.push(ch);
            count += 1;
        }
    }
    if !overflow {
        return out;
    }

    let Some((head_n, tail_n)) = split_budget(max_chars) else {
        return out;
    };
    out.truncate(prefix_chars(&out, head_n).len());
    out.push_str(DISTILL_MARKER);

    if tail_n > 0 {
        let mut tail_rev = Vec::with_capacity(tail_n);
        let mut first_rev = true;
        'tail: for line in s.lines().rev().filter(|l| !is_status_line(l)) {
            if !first_rev {
                if tail_rev.len() == tail_n {
                    break;
                }
                tail_rev.push('\n');
            }
            first_rev = false;
            for ch in line.chars().rev() {
                if tail_rev.len() == tail_n {
                    break 'tail;
                }
                tail_rev.push(ch);
            }
        }
        out.extend(tail_rev.into_iter().rev());
    }
    out
}

struct VerifyMeta {
    status: String,
    exit: Option<i64>,
    tail: String,
    oos_count: u64,
    oos_preview: String,
    manifest_corrupt: bool,
}

impl Default for VerifyMeta {
    fn default() -> Self {
        Self {
            status: "none".into(),
            exit: None,
            tail: String::new(),
            oos_count: 0,
            oos_preview: String::new(),
            manifest_corrupt: false,
        }
    }
}

fn clean_inline(s: &str, cap: usize, sep: &str) -> String {
    prefix_chars(s.trim(), cap).replace('\n', sep)
}

fn disp_path(p: Option<&Path>) -> String {
    p.map_or_else(|| "none".into(), |p| p.display().to_string())
}

fn or_none(s: &str) -> &str {
    if s.is_empty() {
        "none"
    } else {
        s
    }
}

fn apply_disk_manifest(meta: &mut VerifyMeta, call_id: &str) {
    if call_id.is_empty() {
        return;
    }
    let Ok(dir) = crate::stream::artifact_dir() else {
        return;
    };
    let manifest_path = dir.join(format!("{call_id}.patch.json"));
    if manifest_path.symlink_metadata().is_err() {
        return;
    }
    let Ok(Some(summary)) = crate::stream::patch_summary(&manifest_path) else {
        meta.status = "manifest_error".into();
        meta.manifest_corrupt = true;
        return;
    };
    if !summary.is_object() {
        meta.status = "manifest_error".into();
        meta.manifest_corrupt = true;
        return;
    }
    meta.oos_count = summary["out_of_scope_count"].as_u64().unwrap_or(0);
    if let Some(arr) = summary["out_of_scope_preview"].as_array() {
        let items: Vec<&str> = arr.iter().filter_map(Value::as_str).take(4).collect();
        if !items.is_empty() {
            meta.oos_preview = items.join(", ");
        }
    }
    let verify = &summary["verify"];
    if !verify.is_object() {
        return;
    }
    if let Some(st) = verify["status"].as_str().filter(|s| !s.is_empty()) {
        meta.status = st.to_owned();
    }
    meta.exit = verify["exit_code"].as_i64();
    if let Some(tail) = verify["output_tail"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        meta.tail = clean_inline(tail, 500, " ⏎ ");
    }
}

/// Build a bounded 5-element evidence card from [`TargetRunResult`] and its `{call_id}.patch.json` manifest.
pub fn build_distilled_receipt(res: &TargetRunResult, max_chars: usize) -> DistilledReceipt {
    let status = parse_exec_status(&res.raw_body);
    let mut meta = VerifyMeta::default();
    let mut try_disk_manifest = true;
    let mut export_error: Option<&str> = None;
    let mut preserved_worktree: Option<&Path> = None;

    let (execution, delivery_label, diff_stat, validation_failed, artifact_path, patch_path) =
        match &res.receipt {
            Some(r) => {
                meta.oos_count = r.out_of_scope_count as u64;
                if !r.out_of_scope_preview.is_empty() {
                    meta.oos_preview = r
                        .out_of_scope_preview
                        .iter()
                        .take(4)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ");
                }
                if !r.verify_status.is_empty() {
                    meta.status = r.verify_status.to_owned();
                }
                meta.exit = r.verify_exit_code.map(i64::from);
                if !r.verify_output_tail.trim().is_empty() {
                    meta.tail = clean_inline(&r.verify_output_tail, 500, " ⏎ ");
                }
                export_error = r.export_error.as_deref();
                preserved_worktree = r.preserved_worktree.as_deref();
                try_disk_manifest =
                    r.verify_status == "none" && !r.verify_requested && r.out_of_scope_count == 0;
                (
                    r.execution,
                    r.delivery.label(),
                    r.diff_stat.replace('\n', "; "),
                    r.validation_failed,
                    r.artifact_path.clone(),
                    r.patch_path.clone(),
                )
            }
            None => (
                if res.failed { "failed" } else { "completed" },
                "not_requested",
                String::new(),
                false,
                None,
                None,
            ),
        };

    if try_disk_manifest {
        apply_disk_manifest(&mut meta, &res.call_id);
    }

    let verify_failed = meta.exit.is_some_and(|code| code != 0)
        || matches!(
            meta.status.as_str(),
            "failed" | "timeout" | "error" | "manifest_error"
        );
    let delivery_blocks = res
        .receipt
        .as_ref()
        .is_some_and(|r| r.delivery.blocks() || r.validation_failed)
        || verify_failed
        || meta.manifest_corrupt
        || export_error.is_some();

    let oos_disp = if meta.oos_preview.is_empty() {
        meta.oos_count.to_string()
    } else {
        format!("{} [{}]", meta.oos_count, meta.oos_preview)
    };
    let export_disp = match (export_error, preserved_worktree) {
        (Some(err), wt) => format!(
            " | export_error={} | preserved_worktree={}",
            clean_inline(err, 240, " "),
            disp_path(wt)
        ),
        (None, Some(wt)) => format!(" | preserved_worktree={}", wt.display()),
        (None, None) => String::new(),
    };
    let exit_disp = meta.exit.map_or_else(|| "none".into(), |c| c.to_string());

    let mut card = format!(
        "[1. pointers] call_id={} | patch={} | artifact={}\n\
         [2. changes] diff_stat={} | out_of_scope={oos_disp}{export_disp}\n\
         [3. verification] execution={execution} | delivery={delivery_label} | validation_failed={validation_failed} | verify_status={} | verify_exit={exit_disp} | verify_tail={}\n\
         [4. status] {}\n\
         [5. conclusion] ",
        res.call_id,
        disp_path(patch_path.as_deref()),
        disp_path(artifact_path.as_deref()),
        or_none(&diff_stat),
        meta.status,
        or_none(&meta.tail),
        status.label(),
    );

    if let Some(rem) = max_chars.checked_sub(card.chars().count()) {
        card.push_str(&distill_conclusion_streaming(&res.raw_body, rem));
    }
    card.truncate(prefix_chars(&card, max_chars).len());

    DistilledReceipt {
        call_id: res.call_id.clone(),
        status,
        delivery_blocks,
        patch_path,
        artifact_path,
        formatted_card: card,
    }
}

/// Summarize an upstream DAG node's [`TargetRunResult`] into a single-line receipt header
/// plus bounded distilled body.
pub fn summarize_target_result(res: &TargetRunResult, max_chars: usize) -> String {
    let cap = max_chars.max(64);
    let body = if let Some(summary) = extract_marker_tail(&res.raw_body, "LEAF_SUMMARY:") {
        let distilled = distill_chars(summary, cap);
        crate::stream::truncate_chars(&distilled, cap).to_owned()
    } else if res.raw_body.lines().next().is_some_and(|l| l.len() >= cap) {
        crate::stream::truncate_chars(&res.raw_body, cap).to_owned()
    } else {
        let distilled = distill_chars(&res.raw_body, cap);
        crate::stream::truncate_chars(&distilled, cap).to_owned()
    };

    let Some(receipt) = &res.receipt else {
        return format!("call_id={} {body}", res.call_id);
    };
    format!(
        "call_id={} execution={} delivery_state={} diff_stat={}\n{body}",
        res.call_id,
        receipt.execution,
        receipt.delivery.label(),
        receipt.diff_stat.replace('\n', "; "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::DeliveryState;
    use crate::harness::TargetReceipt;
    use crate::usage::CallMetrics;
    use std::fmt::Write;

    fn base_receipt() -> TargetReceipt {
        TargetReceipt {
            execution: "completed",
            delivery: DeliveryState::Passed,
            diff_stat: "1 file changed".into(),
            validation_failed: false,
            artifact_path: None,
            patch_path: None,
            export_error: None,
            preserved_worktree: None,
            out_of_scope_count: 0,
            out_of_scope_preview: Vec::new(),
            verify_requested: false,
            verify_status: "none",
            verify_exit_code: None,
            verify_output_tail: String::new(),
        }
    }

    fn sample_result(
        call_id: impl Into<String>,
        failed: bool,
        raw_body: impl Into<String>,
        receipt: TargetReceipt,
    ) -> TargetRunResult {
        TargetRunResult {
            receipt: Some(receipt),
            metrics: CallMetrics::default(),
            child_metrics: Vec::new(),
            call_id: call_id.into(),
            failed,
            raw_body: raw_body.into(),
            formatted: String::new(),
        }
    }

    #[test]
    fn parse_plan_contract_direct_answer_fenced_json_and_markdown_fallback() {
        let direct = parse_plan_contract(
            "  ORCHESTRATOR_DIRECT_ANSWER: The module is pure std and needs no edits.\nExtra line.",
        );
        assert_eq!(
            direct.direct_answer.as_deref(),
            Some("The module is pure std and needs no edits.\nExtra line.")
        );
        assert!(direct.steps.is_empty());

        let fenced = parse_plan_contract(
            "Analysis complete.\n```json\n{\n  \"summary\": \"Update distill module\",\n  \"steps\": [\"Add PlanContract\", \"Wire orchestrator\"],\n  \"allowed_paths\": [\"src/swarm\"],\n  \"replan_triggers\": [\"compile error\"]\n}\n```\nTrailing notes.",
        );
        assert!(fenced.direct_answer.is_none());
        assert_eq!(fenced.summary, "Update distill module");
        assert_eq!(fenced.steps, vec!["Add PlanContract", "Wire orchestrator"]);
        assert_eq!(fenced.allowed_paths, Some(vec!["src/swarm".to_string()]));
        assert_eq!(fenced.replan_triggers, vec!["compile error"]);

        let json_direct = parse_plan_contract(
            "ORCHESTRATOR_PLAN: {\"direct_answer\": \"No file mutations needed\", \"summary\": \"Read-only answer\"}",
        );
        assert_eq!(
            json_direct.direct_answer.as_deref(),
            Some("No file mutations needed")
        );

        let mut md = String::from("Plan overview:\n");
        for i in 1..=15 {
            let _ = writeln!(md, "{i}. Step item {i}");
        }
        let fallback = parse_plan_contract(&md);
        assert!(fallback.direct_answer.is_none());
        assert_eq!(fallback.steps.len(), 12);
        assert_eq!(fallback.steps[0], "Step item 1");
        assert_eq!(fallback.steps[11], "Step item 12");
        assert!(fallback.allowed_paths.is_none());
    }

    #[test]
    fn narrow_allowed_paths_enforces_monotonic_subpaths_and_rejects_escapes() {
        let parent = vec!["src/swarm".to_string(), "tests".to_string()];

        let narrowed = narrow_allowed_paths(
            Some(&parent),
            Some(&["src/swarm/distill.rs".to_string(), "src/swarm/".to_string()]),
        )
        .unwrap();
        assert_eq!(
            narrowed,
            Some(vec![
                "src/swarm/distill.rs".to_string(),
                "src/swarm".to_string()
            ])
        );

        assert_eq!(
            narrow_allowed_paths(Some(&parent), None).unwrap(),
            Some(parent.clone())
        );

        for illegal in ["src/harness/mod.rs", "src/swarm_extra/x.rs", "Cargo.toml"] {
            let err =
                narrow_allowed_paths(Some(&parent), Some(&[illegal.to_string()])).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }

        for escape in [
            "../secret.txt",
            "src/swarm/../../etc/passwd",
            "./src/swarm",
            "/etc/passwd",
            "",
        ] {
            let err = narrow_allowed_paths(None, Some(&[escape.to_string()])).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn distill_leaf_output_compresses_100kb_dom_preserving_pointers_and_bounds() {
        let mut dom = String::from("<html><head><title>START_ANCHOR</title></head><body>");
        while dom.len() < 102_400 {
            dom.push_str("<div class=\"noise\"><span>verbose dom payload</span></div>");
        }
        dom.push_str("<footer>END_ANCHOR</footer></body></html>");

        let max_chars = 1200;
        let artifact = Path::new("/tmp/ext-models/c99_1-leaf.md");
        let out = distill_leaf_output(Some("c99_1"), Some(artifact), &dom, max_chars);

        let expected_header = "[leaf_id=c99_1 | artifact=/tmp/ext-models/c99_1-leaf.md]\n";
        assert!(out.starts_with(expected_header), "{out}");
        assert!(
            out.chars().count() <= max_chars + expected_header.chars().count(),
            "distilled chars {} exceeded budget {}",
            out.chars().count(),
            max_chars + expected_header.chars().count()
        );
        assert!(out.contains("START_ANCHOR"), "missing head anchor");
        assert!(out.contains("END_ANCHOR"), "missing tail anchor");
        assert!(out.contains("...[distilled; full raw output saved to artifact]..."));

        let with_marker = format!("{dom}\n  LEAF_SUMMARY: Concise leaf answer 42");
        let concise = distill_leaf_output(Some("c99_2"), None, &with_marker, 500);
        assert_eq!(concise, "[leaf_id=c99_2]\nConcise leaf answer 42");
    }

    #[test]
    fn exec_status_parses_completed_friction_and_blocked() {
        assert_eq!(
            parse_exec_status("work done\nORCHESTRATOR_STATUS: COMPLETED\n"),
            ExecStatus::Completed
        );
        assert_eq!(
            parse_exec_status("work done\nORCHESTRATOR_STATUS: COMPLETED: all tests green"),
            ExecStatus::Completed
        );
        assert_eq!(
            parse_exec_status("hit issue\nORCHESTRATOR_STATUS: FRICTION: trait bound mismatch"),
            ExecStatus::Friction("trait bound mismatch".into())
        );
        assert_eq!(
            parse_exec_status("ORCHESTRATOR_STATUS: BLOCKED: missing external credentials"),
            ExecStatus::Blocked("missing external credentials".into())
        );
        assert_eq!(
            parse_exec_status("no marker line"),
            ExecStatus::MissingOrInvalid("missing ORCHESTRATOR_STATUS line".into())
        );
        let unknown = parse_exec_status("ORCHESTRATOR_STATUS: COMPLETED_PARTIAL");
        assert_eq!(
            unknown,
            ExecStatus::MissingOrInvalid("unrecognized status 'COMPLETED_PARTIAL'".into())
        );
        assert_eq!(
            unknown.label(),
            "MISSING_STATUS: unrecognized status 'COMPLETED_PARTIAL'"
        );
    }

    #[test]
    fn parse_plan_contract_caps_step_trigger_and_summary_lengths() {
        let payload = serde_json::json!({
            "summary": "S".repeat(600),
            "steps": vec!["X".repeat(350); 16],
            "replan_triggers": vec!["T".repeat(250); 12],
        });
        let contract = parse_plan_contract(&format!("ORCHESTRATOR_PLAN: {payload}"));
        assert_eq!(contract.summary.chars().count(), 400);
        assert_eq!(contract.steps.len(), 12);
        assert!(contract.steps.iter().all(|s| s.chars().count() == 240));
        assert_eq!(contract.replan_triggers.len(), 8);
        assert!(contract
            .replan_triggers
            .iter()
            .all(|t| t.chars().count() == 160));
    }

    #[test]
    fn distill_conclusion_streaming_bounds_200kb_input_and_strips_status() {
        let mut huge = String::from("HEAD_ANCHOR_0\n");
        while huge.len() < 210_000 {
            huge.push_str("diagnostic line with compiler details and stack trace context\n");
        }
        huge.push_str("TAIL_ANCHOR_999\nORCHESTRATOR_STATUS: FRICTION: compile failed\n");

        let out = distill_conclusion_streaming(&huge, 1200);
        assert!(out.chars().count() <= 1200, "len={}", out.chars().count());
        assert!(out.starts_with("HEAD_ANCHOR_0"));
        assert!(out.ends_with("TAIL_ANCHOR_999"), "{out}");
        assert!(!out.contains("ORCHESTRATOR_STATUS:"));
        assert!(out.contains("...[distilled; full raw output saved to artifact]..."));

        let with_leaf = format!(
            "{huge}\nLEAF_SUMMARY: {}\nORCHESTRATOR_STATUS: COMPLETED\n",
            "L".repeat(2500)
        );
        let leaf_out = distill_conclusion_streaming(&with_leaf, 800);
        assert!(leaf_out.chars().count() <= 800);
        assert!(!leaf_out.contains("HEAD_ANCHOR_0"));
        assert!(!leaf_out.contains("ORCHESTRATOR_STATUS:"));
        assert!(leaf_out.starts_with("LLLL"));
    }

    #[test]
    fn build_distilled_receipt_flags_corrupt_manifest_and_surfaces_export_errors() {
        let corrupt_cid = format!("cdistill_corrupt_{}", std::process::id());
        let corrupt_file = crate::stream::write_artifact_bytes(
            &format!("{corrupt_cid}.patch.json"),
            b"{broken json manifest",
        )
        .unwrap();
        let corrupt_res = sample_result(
            corrupt_cid,
            false,
            "ORCHESTRATOR_STATUS: COMPLETED",
            base_receipt(),
        );
        let corrupt_receipt = build_distilled_receipt(&corrupt_res, 900);
        let _ = std::fs::remove_file(corrupt_file);
        assert!(corrupt_receipt.delivery_blocks);
        assert!(
            corrupt_receipt
                .formatted_card
                .contains("verify_status=manifest_error"),
            "{}",
            corrupt_receipt.formatted_card
        );

        let export_res = sample_result(
            "cexport_mem",
            true,
            "finished work\nORCHESTRATOR_STATUS: COMPLETED",
            TargetReceipt {
                delivery: DeliveryState::Inconclusive,
                diff_stat: "2 files changed".into(),
                artifact_path: Some(PathBuf::from("/tmp/ext-models/exec.md")),
                export_error: Some("No space left on device".into()),
                preserved_worktree: Some(PathBuf::from("/tmp/ext-models/wt-preserved-42")),
                out_of_scope_count: 1,
                out_of_scope_preview: vec!["scripts/x.sh".into()],
                verify_requested: true,
                verify_status: "passed",
                verify_exit_code: Some(0),
                verify_output_tail: "test result: ok".into(),
                ..base_receipt()
            },
        );
        let export_receipt = build_distilled_receipt(&export_res, 1200);
        assert!(export_receipt.delivery_blocks);
        assert!(export_receipt
            .formatted_card
            .contains("export_error=No space left on device"));
        assert!(export_receipt
            .formatted_card
            .contains("preserved_worktree=/tmp/ext-models/wt-preserved-42"));
        assert!(export_receipt
            .formatted_card
            .contains("out_of_scope=1 [scripts/x.sh]"));
        assert!(export_receipt
            .formatted_card
            .contains("verify_status=passed | verify_exit=0"));
    }

    #[test]
    fn build_distilled_receipt_reads_patch_manifest_and_enforces_budget() {
        let cid = format!("cdistill_test_{}", std::process::id());
        let manifest_json = serde_json::json!({
            "call_id": cid,
            "delivery_state": "passed",
            "diff_stat": "1 file changed, 4 insertions(+)",
            "verify": {
                "profile": "cargo-check",
                "status": "failed",
                "exit_code": 101,
                "output_tail": "error[E0308]: mismatched types"
            },
            "out_of_scope_count": 1,
            "out_of_scope_preview": ["Cargo.lock"]
        });
        let manifest_file = crate::stream::write_artifact_bytes(
            &format!("{cid}.patch.json"),
            manifest_json.to_string().as_bytes(),
        )
        .unwrap();

        let res = sample_result(
            cid,
            false,
            format!(
                "Implemented changes.\n{}\nORCHESTRATOR_STATUS: FRICTION: type mismatch in test",
                "verbose log line\n".repeat(200)
            ),
            TargetReceipt {
                diff_stat: "1 file changed, 4 insertions(+)".into(),
                artifact_path: Some(PathBuf::from("/tmp/ext-models/art.md")),
                patch_path: Some(PathBuf::from("/tmp/ext-models/art.patch")),
                ..base_receipt()
            },
        );

        let receipt = build_distilled_receipt(&res, 900);
        let _ = std::fs::remove_file(manifest_file);

        assert!(
            receipt.delivery_blocks,
            "nonzero verify_exit must set delivery_blocks"
        );
        assert_eq!(
            receipt.status,
            ExecStatus::Friction("type mismatch in test".into())
        );
        assert!(receipt.formatted_card.chars().count() <= 900);
        assert!(receipt.formatted_card.contains("verify_exit=101"));
        assert!(receipt
            .formatted_card
            .contains("error[E0308]: mismatched types"));
        assert!(receipt.formatted_card.contains("Cargo.lock"));
    }
}
