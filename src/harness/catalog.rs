//! Provider-aware model catalog & capability scanner + strict version-preserving router.
//!
//! Designed for open-source portability across:
//! - Official subscriptions (OpenAI OAuth, Anthropic Max OAuth)
//! - Enterprise/custom Model Gateways (LiteLLM, OneAPI, OpenRouter, Bedrock, Vertex)
//! - Zero secret leakage: never reads or emits API keys, tokens, or private URLs.

use crate::error::{ErrorKind, RichError};
use crate::harness::discovery::{bins, home_dir, probe_output};
use crate::stream::{artifact_dir, read_config, write_artifact_bytes};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Default)]
pub struct Cooldowns(Vec<(String, String, Duration)>);

impl Cooldowns {
    pub fn record_at(&mut self, harness: &str, provider: &str, now: Duration, ttl: Duration) {
        self.0.retain(|(h, p, end)| {
            *end > now && !(h == harness && p.eq_ignore_ascii_case(provider))
        });
        if ttl.is_zero() {
            return;
        }
        if self.0.len() == 32 {
            let (index, _) = self
                .0
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| entry.2)
                .unwrap();
            self.0.remove(index);
        }
        self.0
            .push((harness.into(), provider.into(), now.saturating_add(ttl)));
    }

    pub fn active_at(&self, now: Duration) -> impl Iterator<Item = (&str, &str, u64)> {
        self.0
            .iter()
            .filter(move |entry| entry.2 > now)
            .map(move |(h, p, end)| {
                let left = *end - now;
                (
                    h.as_str(),
                    p.as_str(),
                    left.as_secs()
                        .saturating_add(u64::from(left.subsec_nanos() != 0)),
                )
            })
    }
}

static COOLDOWNS: Mutex<Cooldowns> = Mutex::new(Cooldowns(Vec::new()));
fn clock() -> Duration {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed()
}

pub(super) fn record_quota(harness: &str, provider: &str, ttl: Duration) {
    COOLDOWNS
        .lock()
        .unwrap()
        .record_at(harness, provider, clock(), ttl);
}

pub(crate) fn add_cooldowns(report: &mut Value) {
    let entries: Vec<_> = COOLDOWNS
        .lock()
        .unwrap()
        .active_at(clock())
        .map(|(h, p, left)| object!("harness": h, "provider": p, "remaining_secs": left))
        .collect();
    if !entries.is_empty() {
        report["cooldowns"] = Value::Array(entries);
    }
}

#[derive(Clone, Debug, Default)]
pub struct HarnessInventory {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub model_efforts: BTreeMap<String, Vec<String>>,
    pub auth_mode: String,
    /// `provider_id -> list of known model IDs` (empty list means pass-through gateway).
    pub providers: BTreeMap<String, Vec<String>>,
    pub mcps: Vec<String>,
    pub blocked_mcps: Vec<String>,
    pub plugins: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ResolvedRoute {
    pub harness: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub note: Option<String>,
}

pub fn scan_inventories(cwd: &Path, probe_trae: bool) -> BTreeMap<String, HarnessInventory> {
    scan_registered_inventories(cwd, probe_trae, &super::registry())
}

pub(super) fn scan_registered_inventories(
    cwd: &Path,
    probe_trae: bool,
    adapters: &[Box<dyn super::HarnessAdapter>],
) -> BTreeMap<String, HarnessInventory> {
    let mut map = BTreeMap::new();
    map.insert("codex".into(), scan_codex());
    map.insert("freehand".into(), super::freehand::inventory());
    map.insert("claude".into(), scan_claude(cwd));
    map.insert("trae".into(), scan_trae(probe_trae));
    map.insert("zcode".into(), scan_zcode());
    for adapter in adapters {
        if let Some(inv) = adapter.model_inventory() {
            map.insert(adapter.id().into(), inv);
        }
    }
    apply_user_model_overrides(&mut map);
    map
}

/// Resolve `(harness, provider, model)` with strict version preservation (never silently
/// downgrading e.g. `5.4-pro` -> `5.2-pro`, and never routing `opus` to a gateway-only
/// Claude instance that doesn't serve Opus).
pub fn resolve_route(
    requested_harness: Option<&str>,
    requested_provider: Option<&str>,
    requested_model: Option<&str>,
    is_review: bool,
    inventories: &BTreeMap<String, HarnessInventory>,
    available_harnesses: &BTreeSet<String>,
) -> Result<ResolvedRoute, String> {
    resolve_route_rich(
        requested_harness,
        requested_provider,
        requested_model,
        is_review,
        inventories,
        available_harnesses,
    )
    .map_err(|e| e.to_string())
}

pub fn resolve_route_rich(
    requested_harness: Option<&str>,
    requested_provider: Option<&str>,
    requested_model: Option<&str>,
    is_review: bool,
    inventories: &BTreeMap<String, HarnessInventory>,
    available_harnesses: &BTreeSet<String>,
) -> Result<ResolvedRoute, RichError> {
    let norm_harness = requested_harness
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(canonical_harness_id);

    if let Some(ref h) = norm_harness {
        if !available_harnesses.contains(h) {
            return Err(RichError::new(
                ErrorKind::HarnessUnavailable,
                format!("harness '{h}' is not installed or ready on this machine"),
            )
            .with_suggestion(format!("Available harnesses: {:?}", available_harnesses)));
        }
    }

    // Support `<provider>/<model>` shorthand when `<provider>` matches a configured provider.
    let (mut prov_opt, mut model_opt) = (
        requested_provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        requested_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
    );

    // Gateway model IDs can include a provider prefix.
    if norm_harness.as_deref() == Some("freehand") {
        return Ok(ResolvedRoute {
            harness: "freehand".into(),
            provider: prov_opt,
            model: model_opt,
            note: None,
        });
    }
    if prov_opt.is_none() {
        if let Some(ref raw_m) = model_opt {
            if let Some((lhs, rhs)) = raw_m.split_once('/') {
                let known_prov = inventories
                    .iter()
                    .any(|(id, inv)| id != "freehand" && inv.providers.contains_key(lhs))
                    || lhs.eq_ignore_ascii_case("openai");
                let direct_match = available_harnesses
                    .iter()
                    .filter(|h| {
                        norm_harness
                            .as_ref()
                            .map_or(h.as_str() != "zcode", |target| target == *h)
                    })
                    .filter_map(|h| inventories.get(h))
                    .flat_map(|inv| inv.providers.values().flatten())
                    .any(|model| model.eq_ignore_ascii_case(raw_m));
                if !direct_match && known_prov && !rhs.is_empty() {
                    prov_opt = Some(lhs.to_string());
                    model_opt = Some(rhs.to_string());
                }
            }
        }
    }

    let table = norm_harness.is_none().then(|| COOLDOWNS.lock().unwrap());
    let now = clock();
    let mut blocked = BTreeSet::new();
    let mut eligible = |h: &str, provider: &str| {
        if let Some((_, p, left)) = table.as_ref().and_then(|table| {
            table
                .active_at(now)
                .find(|(id, p, _)| *id == h && p.eq_ignore_ascii_case(provider))
        }) {
            blocked.insert(format!("{h}/{p} ({left}s)"));
            return false;
        }
        true
    };
    let cooling = |items: BTreeSet<String>| {
        RichError::new(
            ErrorKind::HarnessUnavailable,
            format!(
                "all eligible auto routes are cooling down: {}",
                items.into_iter().collect::<Vec<_>>().join(", ")
            ),
        )
    };

    // Case 1: No specific model requested -> pick requested harness or best default harness.
    let Some(query_model) = model_opt else {
        let h = if let Some(h) = norm_harness {
            h
        } else {
            let order = [
                "codex", "claude", "trae", "zcode", "deepseek", "kimi", "pi", "freehand",
            ];
            let selected = order
                .into_iter()
                .chain(available_harnesses.iter().map(String::as_str))
                .find(|id| {
                    if !available_harnesses.contains(*id) {
                        return false;
                    }
                    let inventory = inventories.get(*id);
                    let default = inventory.and_then(|inv| inv.default_provider.as_deref());
                    match prov_opt.as_deref() {
                        Some(provider) => {
                            inventory.is_some_and(|inv| {
                                inv.providers
                                    .keys()
                                    .any(|p| p.eq_ignore_ascii_case(provider))
                            }) && eligible(id, provider)
                        }
                        None => eligible(id, default.unwrap_or("default")),
                    }
                });
            match selected {
                Some(id) => id.into(),
                None if !blocked.is_empty() => return Err(cooling(blocked)),
                None => {
                    return Err(RichError::new(
                        ErrorKind::HarnessUnavailable,
                        "no ready harness for auto route",
                    ))
                }
            }
        };
        return Ok(ResolvedRoute {
            harness: h,
            provider: prov_opt,
            model: None,
            note: None,
        });
    };

    // Case 2: Harness explicitly specified -> resolve inside that harness or pass through safely.
    if let Some(h) = norm_harness {
        let Some(inv) = inventories.get(&h) else {
            return Ok(ResolvedRoute {
                harness: h,
                provider: prov_opt,
                model: Some(query_model),
                note: None,
            });
        };
        if let Some((matched_prov, matched_model)) =
            match_in_inventory(inv, prov_opt.as_deref(), &query_model, &mut |_| true)
        {
            let model = if prov_opt.is_some() || h == "freehand" {
                query_model
            } else {
                matched_model
            };
            let final_prov = prov_opt.or_else(|| {
                if inv.default_provider.as_deref() != Some(matched_prov.as_str()) && h == "codex" {
                    Some(matched_prov)
                } else {
                    None
                }
            });
            return Ok(ResolvedRoute {
                harness: h,
                provider: final_prov,
                model: Some(model),
                note: None,
            });
        }

        // Check if user hit a dangerous cross-version mismatch INSIDE the targeted provider scope.
        if let Some(near_miss) = find_version_mismatch_hint(&query_model, prov_opt.as_deref(), inv)
        {
            let exact_elsewhere =
                find_exact_across_all(&query_model, inventories, available_harnesses);
            let hint = exact_elsewhere
                .map(|(eh, ep, em)| {
                    format!("Exact match available on harness='{eh}', provider='{ep}', model='{em}'")
                })
                .unwrap_or_else(|| {
                    format!("Specify an explicit gateway provider on '{h}' if '{query_model}' is uncached")
                });
            return Err(RichError::new(
                ErrorKind::RoutingMismatch,
                format!(
                    "model '{query_model}' is not in '{h}' catalog (closest version mismatch: '{near_miss}' — refusing silent version downgrade)"
                ),
            )
            .with_suggestion(hint));
        }

        if h == "trae" && inv.providers.values().any(|models| !models.is_empty()) {
            let mut hint = String::new();
            if let Some((eh, ep, em)) =
                find_exact_across_all(&query_model, inventories, available_harnesses)
            {
                hint.push_str(&format!("Exact match available on harness='{eh}', provider='{ep}', model='{em}' (or omit harness to auto-route). "));
            }
            hint.push_str("Available on trae: ");
            hint.push_str(
                &inv.providers
                    .values()
                    .flatten()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            return Err(RichError::new(
                ErrorKind::RoutingMismatch,
                format!("model '{query_model}' is not available in 'trae' catalog"),
            )
            .with_suggestion(hint));
        }

        // Pass through verbatim for uncached enterprise gateways (LiteLLM / OneAPI / new releases).
        return Ok(ResolvedRoute {
            harness: h,
            provider: prov_opt,
            model: Some(query_model),
            note: Some("pass-through (uncached model id)".into()),
        });
    }

    // Case 3: `harness` omitted / "auto" -> search across all ready harnesses.
    let mut candidates: Vec<(String, String, String, i32)> = Vec::new();
    for h in available_harnesses {
        if h == "zcode" {
            continue;
        }
        if let Some(inv) = inventories.get(h) {
            if let Some((mp, mm)) =
                match_in_inventory(inv, prov_opt.as_deref(), &query_model, &mut |provider| {
                    let effective = prov_opt.as_deref().unwrap_or_else(|| {
                        if h == "codex" {
                            provider
                        } else {
                            inv.default_provider.as_deref().unwrap_or("default")
                        }
                    });
                    eligible(h, effective)
                })
            {
                let mut score = score_candidate(h, &mm, &query_model, is_review);
                if inv.default_provider.as_deref() == Some(mp.as_str()) {
                    score += 5;
                }
                let pos = candidates.partition_point(|candidate| candidate.3 >= score);
                candidates.insert(pos, (h.clone(), mp, mm, score));
            }
        }
    }

    if let Some((best_h, best_p, best_m, _)) = candidates.first() {
        let others: Vec<String> = candidates
            .iter()
            .skip(1)
            .map(|(h, _, m, _)| format!("{h}:{m}"))
            .collect();
        let inv = inventories.get(best_h);
        let need_prov_override = best_h == "codex"
            && inv.and_then(|i| i.default_provider.as_deref()) != Some(best_p.as_str());
        let final_prov = prov_opt.or_else(|| need_prov_override.then(|| best_p.clone()));
        let note = if others.is_empty() {
            Some(format!("auto-routed -> {best_h} ({best_m})"))
        } else {
            Some(format!(
                "auto-routed -> {best_h} ({best_m}); also in [{}]",
                others.join(", ")
            ))
        };
        return Ok(ResolvedRoute {
            harness: best_h.clone(),
            provider: final_prov,
            model: Some(best_m.clone()),
            note,
        });
    }

    if !blocked.is_empty() {
        return Err(cooling(blocked));
    }
    let near_misses: Vec<String> = available_harnesses
        .iter()
        .filter(|h| h.as_str() != "zcode")
        .filter_map(|h| {
            inventories.get(h).and_then(|inv| {
                find_version_mismatch_hint(&query_model, prov_opt.as_deref(), inv)
                    .map(|near| format!("{h}:{near}"))
            })
        })
        .collect();
    let mut suggestion = if near_misses.is_empty() {
        String::new()
    } else {
        format!(
            "Refusing silent version downgrade to [{}]. ",
            near_misses.join(", ")
        )
    };
    if query_model.to_ascii_lowercase().contains("gpt")
        && available_harnesses.iter().any(|h| h == "codex")
    {
        suggestion.push_str("For uncached GPT gateway models, pass harness='codex' (with provider if needed) or register them in models.json. ");
    } else {
        suggestion.push_str(&format!(
            "Specify `harness` explicitly (available: {:?}) to pass '{query_model}' through to a gateway",
            available_harnesses
        ));
    }

    Err(RichError::new(
        ErrorKind::RoutingMismatch,
        format!("could not auto-route model '{query_model}' across local catalogs"),
    )
    .with_suggestion(suggestion))
}

pub fn canonical_harness_id(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "codex" | "codex-gpt" | "gpt" | "openai" => "codex".into(),
        "claude" | "claude-code" | "claude_code" => "claude".into(),
        "freehand" | "freehand-cli" | "freehand_ai" | "freehand-ai" => "freehand".into(),
        "trae" | "traecli" | "trae-agent" => "trae".into(),
        "zcode" | "zcode-agent" => "zcode".into(),
        "deepseek-cli" => "deepseek".into(),
        "kimi-cli" => "kimi".into(),
        "inflection" => "pi".into(),
        other => other.to_string(),
    }
}

// --- Version-preserving token matcher ---

const CHANNEL_PREFIXES: &[&str] = &[
    "claude",
    "openai",
    "anthropic",
    "gateway",
    "proxy",
    "ark",
    "byteplus",
    "standard",
    "coding",
    "agent",
    "plan",
    "doubao",
    "ferry",
];

fn split_version_and_words(s: &str) -> (Vec<String>, Vec<String>, bool) {
    let lower = s.to_ascii_lowercase();
    let wants_max = lower.contains("max") || lower.contains("[1m]") || lower.contains("1m");
    let clean = lower.replace("[1m]", " ");
    let mut nums = Vec::new();
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut cur_is_digit: Option<bool> = None;

    for ch in clean.chars() {
        if ch.is_ascii_alphanumeric() {
            let is_d = ch.is_ascii_digit();
            if cur_is_digit == Some(is_d) || cur_is_digit.is_none() {
                cur.push(ch);
                cur_is_digit = Some(is_d);
            } else {
                push_tok(&mut nums, &mut words, &cur, cur_is_digit.unwrap_or(false));
                cur.clear();
                cur.push(ch);
                cur_is_digit = Some(is_d);
            }
        } else if !cur.is_empty() {
            push_tok(&mut nums, &mut words, &cur, cur_is_digit.unwrap_or(false));
            cur.clear();
            cur_is_digit = None;
        }
    }
    if !cur.is_empty() {
        push_tok(&mut nums, &mut words, &cur, cur_is_digit.unwrap_or(false));
    }
    (nums, words, wants_max)
}

fn push_tok(nums: &mut Vec<String>, words: &mut Vec<String>, tok: &str, is_digit: bool) {
    if is_digit {
        nums.push(tok.to_string());
    } else if tok != "max" {
        words.push(tok.to_string());
    }
}

fn match_in_inventory(
    inv: &HarnessInventory,
    prov_filter: Option<&str>,
    query: &str,
    eligible: &mut dyn FnMut(&str) -> bool,
) -> Option<(String, String)> {
    let q_lower = query.to_ascii_lowercase();
    let (q_nums, q_words, q_max) = split_version_and_words(query);
    let mut best: Option<(String, String, i32)> = None;

    for (prov, models) in &inv.providers {
        if let Some(pf) = prov_filter {
            if !prov.eq_ignore_ascii_case(pf) {
                continue;
            }
        }
        let (_, prov_words, _) = split_version_and_words(prov);
        for m in models {
            if m.eq_ignore_ascii_case(&q_lower) {
                if eligible(prov) {
                    return Some((prov.clone(), m.clone()));
                }
                break;
            }
            let (m_nums, m_words, m_max) = split_version_and_words(m);
            // Strict version rule: if query specifies numbers (e.g. [5, 4]), candidate MUST match them exactly!
            if !q_nums.is_empty() && m_nums != q_nums {
                continue;
            }
            if q_words.is_empty() {
                continue;
            }
            let stripped_m_words: Vec<&str> = m_words
                .iter()
                .map(String::as_str)
                .filter(|w| {
                    !CHANNEL_PREFIXES.contains(w)
                        && *w != "gpt"
                        && !prov_words.iter().any(|pw| pw == *w)
                })
                .collect();
            let all_q_present = q_words.iter().all(|qw| m_words.iter().any(|mw| mw == qw));
            if !all_q_present {
                continue;
            }
            // Prevent bare "gpt" from matching random models unless variant matches.
            let extra_core = stripped_m_words
                .iter()
                .filter(|w| !q_words.iter().any(|qw| qw == **w))
                .count();
            if extra_core > 0 && q_nums.is_empty() {
                continue;
            }
            if !eligible(prov) {
                break;
            }

            let mut score = 100 - (extra_core as i32 * 10);
            if q_max == m_max {
                score += 20;
            } else if m_max && !q_max {
                score -= 15;
            }
            // When query omitted version numbers (e.g. "sonnet"), prefer newer version numbers (4.6 > 4.5).
            if q_nums.is_empty() {
                let ver_bonus: i32 = m_nums
                    .iter()
                    .enumerate()
                    .map(|(i, n)| n.parse::<i32>().unwrap_or(0) * if i == 0 { 10 } else { 1 })
                    .sum();
                score += ver_bonus;
            }
            if best.as_ref().is_none_or(|b| score > b.2) {
                best = Some((prov.clone(), m.clone(), score));
            }
        }
    }
    best.map(|(p, m, _)| (p, m))
}

fn find_version_mismatch_hint(
    query: &str,
    prov_filter: Option<&str>,
    inv: &HarnessInventory,
) -> Option<String> {
    let (q_nums, q_words, _) = split_version_and_words(query);
    if q_nums.is_empty() || q_words.is_empty() {
        return None;
    }
    let distinctive: Vec<&String> = q_words
        .iter()
        .filter(|w| *w != "gpt" && !CHANNEL_PREFIXES.contains(&w.as_str()))
        .collect();
    if distinctive.is_empty() {
        return None;
    }
    for (prov, models) in &inv.providers {
        if let Some(pf) = prov_filter {
            if !prov.eq_ignore_ascii_case(pf) {
                continue;
            }
        }
        for m in models {
            let (m_nums, m_words, _) = split_version_and_words(m);
            if m_nums != q_nums && distinctive.iter().all(|dw| m_words.contains(dw)) {
                return Some(m.clone());
            }
        }
    }
    None
}

fn find_exact_across_all(
    query: &str,
    inventories: &BTreeMap<String, HarnessInventory>,
    available: &BTreeSet<String>,
) -> Option<(String, String, String)> {
    for h in available {
        if let Some(inv) = inventories.get(h) {
            if let Some((p, m)) = match_in_inventory(inv, None, query, &mut |_| true) {
                return Some((h.clone(), p, m));
            }
        }
    }
    None
}

fn score_candidate(harness: &str, model_id: &str, query: &str, is_review: bool) -> i32 {
    let mut s = 50;
    if model_id.eq_ignore_ascii_case(query) {
        s += 30;
    }
    let ml = model_id.to_ascii_lowercase();
    if is_review && harness == "codex" {
        s += 25;
    }
    if (ml.starts_with("gpt-") || ml.contains("-gpt-")) && harness == "codex" {
        s += 15;
    } else if ml.starts_with("claude-opus") || ml.starts_with("claude-sonnet") || ml == "opus" {
        if harness == "claude" {
            s += 15;
        }
    } else if (ml.contains("seed") || ml.contains("kimi")) && harness == "trae" {
        s += 10;
    } else if (harness == "deepseek" && ml.contains("deepseek"))
        || (harness == "kimi" && (ml.contains("kimi") || ml.contains("moonshot")))
    {
        s += 15;
    }
    let (m_nums, _, _) = split_version_and_words(model_id);
    let ver_bonus: i32 = m_nums
        .iter()
        .enumerate()
        .map(|(i, n)| n.parse::<i32>().unwrap_or(0) * if i == 0 { 5 } else { 1 })
        .sum();
    s + ver_bonus
}

// --- Per-harness local non-secret configuration scanners ---

fn scan_codex() -> HarnessInventory {
    let mut inv = HarnessInventory {
        auth_mode: "none".into(),
        ..Default::default()
    };
    let codex_home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".codex"));

    // Check auth.json presence & non-secret mode without exposing tokens/keys.
    let mut has_openai_auth = env::var_os("OPENAI_API_KEY").is_some();
    if let Ok(raw) = fs::read_to_string(codex_home.join("auth.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let has_tok = v.get("tokens").is_some_and(|t| !t.is_null());
            let has_key = v
                .get("OPENAI_API_KEY")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if has_tok || has_key {
                has_openai_auth = true;
                inv.auth_mode = if has_tok {
                    "oauth".into()
                } else {
                    "api_key".into()
                };
            }
        }
    }
    if has_openai_auth {
        inv.providers.entry("openai".into()).or_default();
    }

    let mut catalog_json: Option<PathBuf> = None;
    if let Ok(toml_text) = read_config(&codex_home.join("config.toml")) {
        parse_codex_toml(&toml_text, &mut inv, &mut catalog_json);
    }

    let active_prov = inv
        .default_provider
        .clone()
        .unwrap_or_else(|| "openai".into());
    if inv.default_provider.is_some() && inv.auth_mode == "none" {
        inv.auth_mode = "custom_provider".into();
    }

    let mut active_models = BTreeSet::new();
    if let Some(ref dm) = inv.default_model {
        active_models.insert(dm.clone());
    }
    if let Some(cat_path) = &catalog_json {
        collect_catalog(cat_path, &mut active_models, Some(&mut inv));
    }

    let mut oauth_models = BTreeSet::new();
    collect_catalog(&codex_home.join("models_cache.json"), &mut oauth_models, (catalog_json.is_none() && active_prov == "openai").then_some(&mut inv));
    if has_openai_auth {
        let oa = inv.providers.entry("openai".into()).or_default();
        for m in &oauth_models {
            if !oa.contains(m) {
                oa.push(m.clone());
            }
        }
    }
    if active_prov == "openai" {
        active_models.extend(oauth_models);
    }

    let entry = inv.providers.entry(active_prov).or_default();
    for m in active_models {
        if !entry.contains(&m) {
            entry.push(m);
        }
    }
    inv
}

fn parse_codex_toml(text: &str, inv: &mut HarnessInventory, catalog_json: &mut Option<PathBuf>) {
    let mut section = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = section.strip_prefix("model_providers.") {
                let prov = unquote_toml_seg(rest);
                if !prov.contains('.') && !prov.is_empty() {
                    inv.providers.entry(prov).or_default();
                }
            } else if let Some(rest) = section.strip_prefix("mcp_servers.") {
                let mcp = unquote_toml_seg(rest);
                let names = if is_poison_mcp(&mcp) {
                    &mut inv.blocked_mcps
                } else {
                    &mut inv.mcps
                };
                if !names.contains(&mcp) {
                    names.push(mcp);
                }
            } else if let Some(rest) = section.strip_prefix("plugins.") {
                let plug = unquote_toml_seg(rest);
                if !inv.plugins.contains(&plug) {
                    inv.plugins.push(plug);
                }
            }
            continue;
        }
        if section.is_empty() {
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                let val = unquote_toml_val(v);
                match key {
                    "model_provider" if !val.is_empty() => inv.default_provider = Some(val),
                    "model" if !val.is_empty() => inv.default_model = Some(val),
                    "model_catalog_json" if !val.is_empty() => {
                        *catalog_json = Some(PathBuf::from(val))
                    }
                    _ => {}
                }
            }
        }
    }
}

fn scan_claude(cwd: &Path) -> HarnessInventory {
    let mut inv = HarnessInventory {
        auth_mode: "subscription_or_env".into(),
        ..Default::default()
    };
    let claude_dir = claude_config_dir();

    let mut custom_gateway = env::var_os("ANTHROPIC_BASE_URL").is_some();
    let mut models = BTreeSet::new();

    for (global_settings, v) in claude_configs(&claude_dir, cwd) {
        if let Some(servers) = v["mcpServers"].as_object() {
            for name in servers.keys() {
                if !inv.mcps.contains(name) {
                    inv.mcps.push(name.clone());
                }
            }
        }
        if global_settings {
            if let Some(m) = v.get("model").and_then(Value::as_str) {
                inv.default_model = Some(m.to_string());
                models.insert(m.to_string());
            }
            if let Some(env_obj) = v.get("env").and_then(Value::as_object) {
                if env_obj
                    .get("ANTHROPIC_BASE_URL")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    custom_gateway = true;
                }
                for k in [
                    "ANTHROPIC_MODEL",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                    "ANTHROPIC_SMALL_FAST_MODEL",
                ] {
                    if let Some(m) = env_obj.get(k).and_then(Value::as_str) {
                        if !m.is_empty() {
                            models.insert(m.to_string());
                        }
                    }
                }
            }
        }
    }

    if custom_gateway {
        inv.auth_mode = "gateway".into();
        inv.default_provider = Some("gateway".into());
        collect_json_model_slugs(&claude_dir.join("cache/gateway-models.json"), &mut models);
        inv.providers
            .insert("gateway".into(), models.into_iter().collect());
    } else {
        inv.default_provider = Some("anthropic".into());
        for alias in ["opus", "sonnet", "haiku"] {
            models.insert(alias.to_string());
        }
        inv.providers
            .insert("anthropic".into(), models.into_iter().collect());
    }

    inv
}

fn claude_config_dir() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".claude"))
}

fn claude_configs(claude_dir: &Path, cwd: &Path) -> impl Iterator<Item = (bool, Value)> {
    [
        claude_dir.join("settings.json"),
        home_dir().join(".claude.json"),
        cwd.join(".claude/settings.json"),
        cwd.join(".claude/settings.local.json"),
        cwd.join(".mcp.json"),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(index, path)| {
        let raw = read_config(&path).ok()?;
        let mut config: Value = serde_json::from_str(&raw).ok()?;
        if let Some(servers) = config.get_mut("mcpServers").and_then(Value::as_object_mut) {
            servers.retain(|name, _| !is_poison_mcp(name));
        }
        Some((index == 0, config))
    })
}

/// Merge the allowed MCP definitions in increasing order of local precedence.
pub fn build_claude_mcp_config(cwd: &Path, filter: Option<&[String]>) -> String {
    let mut merged = serde_json::Map::new();
    for (_, mut config) in claude_configs(&claude_config_dir(), cwd) {
        if let Some(Value::Object(servers)) = config.get_mut("mcpServers").map(Value::take) {
            merged.extend(servers.into_iter().filter(|(name, _)| {
                filter.is_none_or(|allowed| allowed.iter().any(|a| a.eq_ignore_ascii_case(name)))
            }));
        }
    }
    serde_json::json!({ "mcpServers": merged }).to_string()
}

fn scan_zcode() -> HarnessInventory {
    let mut inv = HarnessInventory {
        auth_mode: "provider_config".into(),
        default_provider: Some("zcode".into()),
        ..Default::default()
    };
    let personal = env::var_os("ZCODE_PERSONAL_PROVIDER_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".zcode/v2/provider_config.json"));
    let builtin = env::var_os("ZCODE_BUILTIN_PROVIDER_CONFIG_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(
                "/Applications/ZCode.app/Contents/Resources/config/provider/zcode-builtin.json",
            )
        });

    let mut models = BTreeSet::new();
    collect_json_model_slugs(&personal, &mut models);
    collect_json_model_slugs(&builtin, &mut models);
    inv.providers
        .insert("zcode".into(), models.into_iter().collect());
    inv
}

fn scan_trae(probe_cli: bool) -> HarnessInventory {
    let mut inv = HarnessInventory {
        auth_mode: "cli".into(),
        default_provider: Some("trae".into()),
        ..Default::default()
    };
    let home = home_dir();
    let mut dirs = vec![home.join(".trae-cn"), home.join(".trae")];
    dirs.extend(
        ["TRAE_CONFIG_DIR", "TRAE_HOME"]
            .iter()
            .filter_map(env::var_os)
            .map(PathBuf::from),
    );
    let mut catalog_json = None;
    for d in dirs {
        if let Ok(toml) = read_config(&d.join("traecli.toml")) {
            let previous_model = inv.default_model.take();
            let mut path = None;
            parse_codex_toml(&toml, &mut inv, &mut path);
            if let Some(path) = path {
                catalog_json = Some(d.join(path));
            }
            if inv.default_model.as_deref().is_none_or(|m| m == "default") {
                inv.default_model = previous_model;
            }
        }
        if let Ok(raw) = fs::read_to_string(d.join("mcp.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = v.get("mcpServers").and_then(Value::as_object) {
                    for k in obj.keys() {
                        let names = if is_poison_mcp(k) {
                            &mut inv.blocked_mcps
                        } else {
                            &mut inv.mcps
                        };
                        if !names.contains(k) {
                            names.push(k.clone());
                        }
                    }
                }
            }
        }
        if let Ok(raw) = fs::read_to_string(d.join("plugin-config.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = v.get("plugins").and_then(Value::as_object) {
                    for k in obj.keys() {
                        if !inv.plugins.contains(k) {
                            inv.plugins.push(k.clone());
                        }
                    }
                }
            }
        }
    }

    let mut models = BTreeSet::new();
    let cache_file = artifact_dir()
        .ok()
        .map(|d| d.join("trae-models-cache.json"));
    let cache_fresh = cache_file
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < Duration::from_secs(3600));

    if cache_fresh || !probe_cli {
        if let Some(ref p) = cache_file {
            collect_json_model_slugs(p, &mut models);
        }
    }
    if probe_cli && models.is_empty() {
        if let Some(raw) = bins()
            .trae
            .as_ref()
            .and_then(|bin| probe_output(bin, &["models", "--json"], 256 * 1024))
        {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                extract_model_ids_recursive(&val, &mut models, 0);
                if !models.is_empty() {
                    if let Err(e) = write_artifact_bytes("trae-models-cache.json", raw.as_bytes()) {
                        eprintln!("{e}");
                    }
                }
            }
        }
    }
    if let Some(path) = catalog_json {
        collect_json_model_slugs(&path, &mut models);
    }
    if inv.default_model.is_none() {
        inv.default_model = models
            .iter()
            .find(|m| m.contains("Code"))
            .or_else(|| models.first())
            .cloned();
    }
    let provider = inv.default_provider.as_deref().unwrap_or("trae");
    inv.providers
        .insert(provider.into(), models.into_iter().collect());
    inv
}

fn apply_user_model_overrides(map: &mut BTreeMap<String, HarnessInventory>) {
    let explicit = env::var_os("EXT_MODELS_CATALOG_FILE");
    let custom_path = explicit.as_ref().map(PathBuf::from).unwrap_or_else(|| {
        home_dir().join(".gemini/config/plugins/external-model-subagents/models.json")
    });
    let warn = |error: &dyn std::fmt::Display| {
        eprintln!(
            "{}",
            RichError::new(
                ErrorKind::InvalidInput,
                format!(
                    "invalid catalog {} (expected {{harness: {{provider: [models]}}}}): {error}",
                    custom_path.display()
                )
            )
        );
    };
    let raw = match read_config(&custom_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => return,
        Err(e) => {
            warn(&e);
            return;
        }
    };
    type Overrides = BTreeMap<String, BTreeMap<String, Vec<String>>>;
    let overrides = match serde_json::from_str::<Overrides>(&raw) {
        Ok(entries) => entries,
        Err(e) => {
            warn(&e);
            return;
        }
    };
    for (harness, providers) in overrides {
        let inv = map.entry(canonical_harness_id(&harness)).or_default();
        for (provider, models) in providers {
            let entry = inv.providers.entry(provider).or_default();
            for model in models {
                if !entry.contains(&model) {
                    entry.push(model);
                }
            }
        }
    }
}

pub fn is_poison_mcp(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("external-model-subagents")
        || lower == "ext-models-mcp"
        || lower == "computer-use"
        || lower == "unified-computer-use"
}

fn collect_efforts(catalog: &Value, inv: &mut HarnessInventory) {
    for model in catalog["models"].as_array().into_iter().flatten() {
        let (Some(id), Some(levels)) = (
            model["slug"].as_str(),
            model["supported_reasoning_levels"].as_array(),
        ) else {
            continue;
        };
        let names: Option<Vec<_>> = levels.iter()
            .map(|level| level["effort"].as_str().map(str::to_owned))
            .collect();
        if let Some(names) = names {
            inv.model_efforts.insert(id.to_owned(), names);
        }
    }
}

fn collect_json_model_slugs(path: &Path, out: &mut BTreeSet<String>) {
    collect_catalog(path,out,None);
}
fn collect_catalog(path: &Path, out: &mut BTreeSet<String>, inv: Option<&mut HarnessInventory>) {
    if crate::alloc_cap::is_near_soft_limit() {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    // Skip pathological multi-MB cache files that could spike JSON DOM memory under low heap caps.
    if meta.len() > 768 * 1024 {
        return;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    if let Some(inv) = inv { collect_efforts(&val, inv); }
    extract_model_ids_recursive(&val, out, 0);
}

fn extract_model_ids_recursive(v: &Value, out: &mut BTreeSet<String>, depth: usize) {
    if depth > 6 {
        return;
    }
    match v {
        Value::Array(arr) => {
            for item in arr {
                extract_model_ids_recursive(item, out, depth + 1);
            }
        }
        Value::Object(obj) => {
            // Heuristic: objects representing a model entry have slug / modelId / id alongside display or context fields,
            // or live directly inside a `models` array.
            for key in ["slug", "modelId", "config_name"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    if looks_like_model_id(s) {
                        out.insert(s.to_string());
                    }
                }
            }
            if depth >= 1 {
                for key in ["id", "model", "name"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str) {
                        // When the display name differs only in case, send the CLI its config ID.
                        if key == "name"
                            && obj
                                .get("config_name")
                                .and_then(Value::as_str)
                                .is_some_and(|id| id.eq_ignore_ascii_case(s))
                        {
                            continue;
                        }
                        if looks_like_model_id(s)
                            && (obj.contains_key("contextWindow")
                                || obj.contains_key("maxTokens")
                                || obj.contains_key("provider")
                                || obj.contains_key("owned_by")
                                || obj.contains_key("display_name")
                                || obj.contains_key("description")
                                || obj.get("object").and_then(Value::as_str) == Some("model")
                                || obj.get("type").and_then(Value::as_str) == Some("model"))
                        {
                            out.insert(s.to_string());
                        }
                    }
                }
            }
            for (k, child) in obj {
                if matches!(k.as_str(), "models" | "data") {
                    if let Value::Array(arr) = child {
                        for item in arr {
                            if let Value::String(s) = item {
                                if looks_like_model_id(s) {
                                    out.insert(s.clone());
                                }
                            }
                        }
                    }
                }
                if matches!(k.as_str(), "models" | "data") || depth < 3 {
                    extract_model_ids_recursive(child, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn looks_like_model_id(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 80
        && !t.contains(' ')
        && !t.starts_with("http")
        && !t.starts_with('/')
}

fn unquote_toml_seg(s: &str) -> String {
    if let Some(quote @ ('"' | '\'')) = s.chars().next() {
        if let Some((segment, _)) = s[1..].split_once(quote) {
            return segment.to_string();
        }
    }
    let first = s.split('.').next().unwrap_or(s).trim();
    first.trim_matches('"').trim_matches('\'').to_string()
}

fn unquote_toml_val(s: &str) -> String {
    let before_comment = s.split('#').next().unwrap_or(s).trim();
    before_comment
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}
