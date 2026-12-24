//! Per-call token accounting and bounded local history.
use crate::error::{ErrorKind, RichError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Default, Debug)]
pub struct RawUsage {
    pub has_native: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: Option<f64>,
    pub api_duration_ms: Option<u64>,
}

pub fn absorb_codex_turn_usage(raw: &mut RawUsage, v: &Value) {
    for (key, dest) in [
        ("input_tokens", &mut raw.input_tokens),
        ("cached_input_tokens", &mut raw.cached_tokens),
        ("output_tokens", &mut raw.output_tokens),
        ("reasoning_output_tokens", &mut raw.reasoning_tokens),
    ] {
        if let Some(n) = v["usage"][key].as_u64() {
            *dest += n;
            raw.has_native = true;
        }
    }
    raw.total_tokens = raw.input_tokens + raw.output_tokens;
}

pub fn set_anthropic_usage(raw: &mut RawUsage, v: &Value) {
    if let Some(cost) = v["total_cost_usd"].as_f64() {
        raw.cost_usd = Some(cost);
    }
    if let Some(ms) = v["duration_api_ms"].as_u64() {
        raw.api_duration_ms = Some(ms);
    }
    let u = v.get("usage").unwrap_or(&v["message"]["usage"]);
    let inputs = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .map(|k| u[k].as_u64());
    if inputs.iter().any(Option::is_some) {
        raw.input_tokens = inputs.into_iter().flatten().sum();
        raw.has_native = true;
    }
    if let Some(n) = inputs[1] {
        raw.cached_tokens = n;
    }
    if let Some(n) = u["output_tokens"].as_u64() {
        raw.output_tokens = n;
        raw.has_native = true;
    }
}

pub fn set_openai_or_generic_usage(raw: &mut RawUsage, v: &Value) {
    let u = v.get("usage").unwrap_or(&v["stats"]);
    let number = |keys: &[&str]| keys.iter().find_map(|k| u[k].as_u64());
    for (n, dest) in [
        (
            number(&["prompt_tokens", "input_tokens", "inputTokens"]),
            &mut raw.input_tokens,
        ),
        (
            number(&["completion_tokens", "output_tokens", "outputTokens"]),
            &mut raw.output_tokens,
        ),
        (
            number(&["total_tokens", "totalTokens", "tokens"]),
            &mut raw.total_tokens,
        ),
        (
            u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| number(&["prompt_cache_hit_tokens", "cached_input_tokens"])),
            &mut raw.cached_tokens,
        ),
        (
            u["completion_tokens_details"]["reasoning_tokens"].as_u64(),
            &mut raw.reasoning_tokens,
        ),
    ] {
        if let Some(n) = n {
            *dest = n;
            raw.has_native = true;
        }
    }
}

/// Running estimate without retaining text or rounding each streamed chunk.
#[derive(Default)]
pub(crate) struct TokenEstimate {
    ascii: u64,
    other: u64,
}

impl TokenEstimate {
    pub(crate) fn add(&mut self, text: &str) {
        for c in text.chars() {
            if c.is_ascii() {
                self.ascii += 1;
            } else {
                self.other += 1;
            }
        }
    }

    pub(crate) fn tokens(&self) -> u64 {
        self.ascii.div_ceil(4) + (self.other * 3).div_ceil(2)
    }
}

pub fn estimate_tokens(text: &str) -> u64 {
    let mut count = TokenEstimate::default();
    count.add(text);
    count.tokens()
}

#[derive(Default, Debug)]
pub struct CallMetrics {
    pub usage: RawUsage,
    pub estimated: bool,
    pub duration_ms: u64,
    pub queue_ms: u64,
    pub ttft_ms: Option<u64>,
    pub decode_ms: u64,
    pub tpot_ms: Option<f64>,
    pub tps: Option<f64>,
}
impl CallMetrics {
    #[allow(clippy::too_many_arguments)]
    pub fn finalize(
        mut raw: RawUsage,
        duration_ms: u64,
        queue_ms: u64,
        spawned_at: Instant,
        first_output_at: Option<Instant>,
        last_output_at: Option<Instant>,
        output_events: u32,
        input_text: &str,
        output_text: &str,
    ) -> Self {
        let estimated = !raw.has_native;
        if estimated {
            raw.input_tokens = estimate_tokens(input_text);
            raw.output_tokens = estimate_tokens(output_text);
        }
        let out = raw.output_tokens;
        let sum = raw.input_tokens.saturating_add(out);
        raw.total_tokens = if estimated {
            sum
        } else {
            raw.total_tokens.max(sum)
        };
        let ttft_ms =
            first_output_at.map(|t| t.saturating_duration_since(spawned_at).as_millis() as u64);
        let decode_ms = first_output_at.zip(last_output_at).map_or(0, |(a, b)| {
            b.saturating_duration_since(a).as_millis() as u64
        });
        let (tpot_ms, tps) = if output_events <= 1 || decode_ms == 0 {
            let ms = raw.api_duration_ms.unwrap_or(duration_ms).max(1);
            (None, (out > 0).then_some(out as f64 * 1000.0 / ms as f64))
        } else if out > 1 {
            (
                Some(decode_ms as f64 / (out - 1) as f64),
                Some((out - 1) as f64 * 1000.0 / decode_ms as f64),
            )
        } else {
            (None, None)
        };
        Self {
            usage: raw,
            estimated,
            duration_ms,
            queue_ms,
            ttft_ms,
            decode_ms,
            tpot_ms,
            tps,
        }
    }
    pub fn inline_fields(&self) -> Vec<String> {
        let mut fields = Vec::new();
        if let Some(ms) = self.ttft_ms {
            fields.push(format!("ttft={ms}ms"));
        }
        if let Some(ms) = self.tpot_ms {
            fields.push(format!("tpot={ms:.1}ms"));
        }
        if let Some(rate) = self.tps {
            fields.push(format!("{rate:.1}tok/s"));
        }
        let u = &self.usage;
        fields.push(
            if u.input_tokens == 0 && u.output_tokens == 0 && u.total_tokens > 0 {
                format!("tok={}total", u.total_tokens)
            } else if self.estimated {
                format!("tok=~{}in/~{}out(est)", u.input_tokens, u.output_tokens)
            } else {
                let mut s = format!("tok={}in/{}out", u.input_tokens, u.output_tokens);
                if u.cached_tokens > 0 {
                    s.push_str(&format!("({}cached)", u.cached_tokens));
                }
                s
            },
        );
        fields
    }
    pub fn to_meta_json(&self) -> (Value, Value) {
        let u = &self.usage;
        (
            object!("duration_ms":self.duration_ms,"queue_ms":self.queue_ms,"ttft_ms":self.ttft_ms,
            "decode_ms":self.decode_ms,"tpot_ms":self.tpot_ms,"tps":self.tps,"api_duration_ms":u.api_duration_ms),
            object!("estimated":self.estimated,"input_tokens":u.input_tokens,"output_tokens":u.output_tokens,
            "total_tokens":u.total_tokens,"cached_tokens":u.cached_tokens,"reasoning_tokens":u.reasoning_tokens,"cost_usd":u.cost_usd),
        )
    }
}

pub struct Budget {
    max_starts: u32,
    soft_total_tokens: Option<u64>,
    starts: AtomicU32,
    tokens: Mutex<(u64, u64)>, // completed total, estimated subset
}

impl Budget {
    pub fn parse(value: &Value) -> Result<Self, RichError> {
        let invalid = |msg| RichError::new(ErrorKind::InvalidInput, msg);
        let fields = value
            .as_object()
            .ok_or_else(|| invalid("budget must be an object"))?;
        let mut max_starts = u32::MAX;
        let mut soft_total_tokens = None;
        for (key, value) in fields {
            match key.as_str() {
                "max_starts" => {
                    max_starts = value
                        .as_u64()
                        .and_then(|n| n.try_into().ok())
                        .ok_or_else(|| invalid("budget.max_starts must be a u32"))?
                }
                "soft_total_tokens" => {
                    soft_total_tokens = Some(
                        value
                            .as_u64()
                            .ok_or_else(|| invalid("budget.soft_total_tokens must be a u64"))?,
                    )
                }
                _ => return Err(invalid("unknown budget field")),
            }
        }
        Ok(Self {
            max_starts,
            soft_total_tokens,
            starts: AtomicU32::new(0),
            tokens: Mutex::default(),
        })
    }

    pub fn reserve(&self) -> Result<(), RichError> {
        let spent = self
            .soft_total_tokens
            .map(|limit| (self.tokens.lock().unwrap(), limit));
        if let Some((tokens, limit)) = &spent {
            if tokens.0 >= *limit {
                return Err(RichError::new(
                    ErrorKind::ExecutionFailed,
                    format!(
                        "budget.soft_total_tokens={limit} reached (used={})",
                        tokens.0
                    ),
                ));
            }
        }
        self.starts
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.max_starts).then(|| n + 1)
            })
            .map(|_| ())
            .map_err(|_| {
                RichError::new(
                    ErrorKind::ExecutionFailed,
                    format!("budget.max_starts={} exhausted", self.max_starts),
                )
            })
    }

    pub fn complete(&self, metrics: &CallMetrics) {
        let mut tokens = self.tokens.lock().unwrap();
        let count = metrics.usage.total_tokens;
        tokens.0 = tokens.0.saturating_add(count);
        if metrics.estimated {
            tokens.1 = tokens.1.saturating_add(count);
        }
    }

    pub fn report(&self) -> String {
        let (used, estimated) = *self.tokens.lock().unwrap();
        format!(
            "[budget: starts_reserved={} | used_tokens={used} | estimated={estimated} ({:.1}%)]",
            self.starts.load(Ordering::Relaxed),
            100.0 * estimated as f64 / used.max(1) as f64
        )
    }
}

#[derive(Default)]
pub struct UsageAccumulator {
    calls: u64,
    in_tok: u64,
    out_tok: u64,
    tot_tok: u64,
    cache_tok: u64,
    estimated: u64,
}
impl UsageAccumulator {
    pub fn add(&mut self, m: &CallMetrics) {
        self.calls += 1;
        self.in_tok = self.in_tok.saturating_add(m.usage.input_tokens);
        self.out_tok = self.out_tok.saturating_add(m.usage.output_tokens);
        self.tot_tok = self.tot_tok.saturating_add(m.usage.total_tokens);
        self.cache_tok = self.cache_tok.saturating_add(m.usage.cached_tokens);
        self.estimated += u64::from(m.estimated);
    }
    pub fn format_banner(&self, prefix: &str, wall_ms: u64) -> String {
        let est = if self.estimated > 0 {
            format!(" | est={}", self.estimated)
        } else {
            String::new()
        };
        format!(
            "[{prefix}: calls={} | wall={wall_ms}ms | tok={}in/{}out/{}total{est}]",
            self.calls, self.in_tok, self.out_tok, self.tot_tok
        )
    }
}

fn ledger_path() -> Option<PathBuf> {
    match std::env::var_os("EXT_MODELS_USAGE_FILE") {
        Some(p) if p.is_empty() || p == "off" => None,
        Some(p) => Some(p.into()),
        None => Some(
            crate::harness::discovery::home_dir()
                .join(".gemini/config/plugins/external-model-subagents/usage.jsonl"),
        ),
    }
}
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_millis() as u64
}
static LEDGER: Mutex<()> = Mutex::new(());

pub fn record_call(
    call_id: &str,
    harness: &str,
    provider: Option<&str>,
    model: Option<&str>,
    status: &str,
    m: &CallMetrics,
) -> io::Result<()> {
    let Some(path) = ledger_path() else {
        return Ok(());
    };
    let mut dirs = DirBuilder::new();
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        dirs.mode(0o700);
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dirs.recursive(true).create(parent)?;
    }
    let _guard = LEDGER
        .lock()
        .map_err(|_| io::Error::other("usage ledger lock poisoned"))?;
    let mut file = opts
        .clone()
        .append(true)
        .read(true)
        .create(true)
        .open(&path)?;
    let (timing, usage) = m.to_meta_json();
    let row = json!({"ts_ms":now_ms(),"call_id":call_id,"harness":harness,"provider":provider,"model":model,"status":status,"timing":timing,"usage":usage});
    file.write_all(format!("{row}\n").as_bytes())?;
    let len = file.metadata()?.len();
    if len > 1024 * 1024 {
        file.seek(SeekFrom::Start(len - 512 * 1024))?;
        let mut reader = BufReader::new(file);
        reader.skip_until(b'\n')?;
        let mut temp_name = path.as_os_str().to_owned();
        temp_name.push(format!(".{}.tmp", std::process::id()));
        let temp_path = PathBuf::from(temp_name);
        let mut temp = opts.write(true).create_new(true).open(&temp_path)?;
        let result = (|| {
            io::copy(&mut reader, &mut temp)?;
            fs::rename(&temp_path, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp_path);
        }
        result?;
    }
    Ok(())
}

pub struct UsageQuery {
    pub harness: Option<String>,
    pub model: Option<String>,
    pub since_ms: Option<u64>,
    pub last: usize,
}
impl UsageQuery {
    pub fn for_status() -> Self {
        Self {
            harness: None,
            model: None,
            since_ms: None,
            last: 5,
        }
    }
}
pub fn parse_since(s: &str) -> Result<Option<u64>, String> {
    if s == "all" {
        return Ok(None);
    }
    let (digits, scale) = [("m", 60_000), ("h", 3_600_000), ("d", 86_400_000)]
        .into_iter()
        .find_map(|(suffix, scale)| s.strip_suffix(suffix).map(|n| (n, scale)))
        .ok_or("expected Nm, Nh, Nd or all")?;
    let age = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or("invalid usage interval")?;
    Ok(Some(now_ms().saturating_sub(age)))
}

#[derive(Default)]
struct Mean {
    sum: f64,
    count: u64,
}
impl Mean {
    fn add(&mut self, n: f64) {
        self.sum += n;
        self.count += 1;
    }
    fn avg(&self) -> Option<f64> {
        (self.count > 0).then_some(self.sum / self.count as f64)
    }
}
#[derive(Default)]
struct Latency {
    mean: Mean,
    samples: Vec<u64>,
}
impl Latency {
    fn add(&mut self, ms: u64) {
        if self.samples.len() < 256 {
            self.samples.push(ms);
        } else {
            self.samples[self.mean.count as usize % 256] = ms;
        }
        self.mean.add(ms as f64);
    }
    fn stats(&self) -> Value {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let pct = |p: usize| samples.get((samples.len() * p).div_ceil(100usize).saturating_sub(1));
        json!({"avg":self.mean.avg(),"p50":pct(50usize),"p95":pct(95usize)})
    }
}
#[derive(Default)]
struct GroupStats {
    tokens: UsageAccumulator,
    ok_calls: u64,
    reason_tok: u64,
    cost_usd: f64,
    duration: Latency,
    ttft: Latency,
    tpot: Mean,
    tps: Mean,
}
impl GroupStats {
    fn add(&mut self, m: &CallMetrics, ok: bool) {
        self.tokens.add(m);
        self.ok_calls += u64::from(ok);
        self.reason_tok += m.usage.reasoning_tokens;
        self.cost_usd += m.usage.cost_usd.unwrap_or(0.0);
        self.duration.add(m.duration_ms);
        if let Some(ms) = m.ttft_ms {
            self.ttft.add(ms);
        }
        if let Some(ms) = m.tpot_ms {
            self.tpot.add(ms);
        }
        if let Some(rate) = m.tps {
            self.tps.add(rate);
        }
    }
}
#[derive(Default)]
pub struct UsageSummary {
    global: GroupStats,
    groups: BTreeMap<(String, String), GroupStats>,
    recent: VecDeque<Value>,
    error: Option<String>,
}
pub fn summarize(query: &UsageQuery) -> UsageSummary {
    let mut s = UsageSummary::default();
    let Some(path) = ledger_path() else { return s };
    let result = (|| -> io::Result<()> {
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let last = query.last.min(50);
        let needle = query.model.as_ref().map(|m| m.to_ascii_lowercase());
        while let Some((line, truncated)) =
            crate::stream::read_bounded_line(&mut reader, &mut buf, 8192)?
        {
            if truncated {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(h) = row["harness"].as_str() else {
                continue;
            };
            let model = row["model"].as_str().unwrap_or("");
            if query.harness.as_deref().is_some_and(|v| v != h)
                || needle
                    .as_ref()
                    .is_some_and(|n| !model.to_ascii_lowercase().contains(n))
                || query
                    .since_ms
                    .is_some_and(|v| row["ts_ms"].as_u64().is_none_or(|ts| ts < v))
            {
                continue;
            }
            let (u, t) = (&row["usage"], &row["timing"]);
            let (Some(total_tokens), Some(duration_ms)) =
                (u["total_tokens"].as_u64(), t["duration_ms"].as_u64())
            else {
                continue;
            };
            let count = |k: &str| u[k].as_u64().unwrap_or(0);
            let usage = RawUsage {
                total_tokens,
                input_tokens: count("input_tokens"),
                output_tokens: count("output_tokens"),
                cached_tokens: count("cached_tokens"),
                reasoning_tokens: count("reasoning_tokens"),
                cost_usd: u["cost_usd"].as_f64(),
                ..RawUsage::default()
            };
            let m = CallMetrics {
                usage,
                duration_ms,
                estimated: u["estimated"] == true,
                ttft_ms: t["ttft_ms"].as_u64(),
                tpot_ms: t["tpot_ms"].as_f64(),
                tps: t["tps"].as_f64(),
                ..CallMetrics::default()
            };
            let ok = row["status"] == "success";
            s.global.add(&m, ok);
            let key = (h.to_owned(), model.to_owned());
            if s.groups.len() < 64 || s.groups.contains_key(&key) {
                s.groups.entry(key).or_default().add(&m, ok);
            }
            if last > 0 {
                if s.recent.len() == last {
                    s.recent.pop_front();
                }
                s.recent.push_back(row);
            }
        }
        Ok(())
    })();
    s.error = result.err().map(|e| e.to_string());
    s
}
pub fn summary_json(s: &UsageSummary) -> Value {
    let groups: Vec<_> = s.groups.iter().map(|((h,m),g)| {
        let t = &g.tokens;
        object!("harness":h.as_str(),"model":m.as_str(),"calls":t.calls,"ok_pct":100.0*g.ok_calls as f64/t.calls as f64,
            "in_tok":t.in_tok,"out_tok":t.out_tok,"cache_tok":t.cache_tok,"total_tok":t.tot_tok,
            "avg_ms":g.duration.mean.avg(),"avg_ttft_ms":g.ttft.mean.avg(),"avg_tpot_ms":g.tpot.avg(),"avg_tps":g.tps.avg(),"cost_usd":g.cost_usd)
    }).collect();
    let g = &s.global;
    let t = &g.tokens;
    json!({"calls":t.calls,"ok_calls":g.ok_calls,"est_calls":t.estimated,"tokens":{"in":t.in_tok,"out":t.out_tok,"total":t.tot_tok,
        "cached":t.cache_tok,"reasoning":g.reason_tok},"cost_usd":g.cost_usd,"duration_ms":g.duration.stats(),"ttft_ms":g.ttft.stats(),
        "avg_tpot_ms":g.tpot.avg(),"avg_tps":g.tps.avg(),"groups":groups,"recent":s.recent,"error":s.error})
}
fn columns<const N: usize>(report: &mut String, header: [&str; N], rows: Vec<[String; N]>) {
    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|r| r[i].chars().count())
            .fold(header[i].len(), usize::max)
    });
    for row in std::iter::once(header.map(String::from)).chain(rows) {
        report.push('\n');
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == N {
                report.push_str(cell);
            } else {
                report.push_str(&format!("{cell:<width$}  ", width = widths[i]));
            }
        }
    }
}
pub fn render_table(s: &UsageSummary) -> String {
    let num = |v: Option<f64>| v.map_or_else(|| "-".into(), |n| format!("{n:.1}"));
    let latency = |v: &Latency| v.stats();
    let triple = |v: Value| ["avg", "p50", "p95"].map(|k| num(v[k].as_f64())).join("/");
    let mark = |estimated| if estimated { "~" } else { "" };
    let g = &s.global;
    let t = &g.tokens;
    let e = mark(t.estimated > 0);
    let mut text = format!("Calls: {} ({} ok, {} failed, {} est)\nWall time (avg/p50/p95): {} ms\nTokens: {e}{} in / {e}{} out / {} cached / {} reasoning / {e}{} total\nTTFT (avg/p50/p95): {} ms | Avg TPOT: {} ms | Avg TPS: {}",
        t.calls,g.ok_calls,t.calls-g.ok_calls,t.estimated,triple(latency(&g.duration)),t.in_tok,t.out_tok,t.cache_tok,g.reason_tok,t.tot_tok,
        triple(latency(&g.ttft)),num(g.tpot.avg()),num(g.tps.avg()));
    if g.cost_usd > 0.0 {
        text.push_str(&format!("\nTotal cost: ${:.6}", g.cost_usd));
    }
    text.push('\n');
    columns(
        &mut text,
        [
            "HARNESS", "MODEL", "CALLS", "OK%", "IN_TOK", "OUT_TOK", "CACHE", "AVG_MS", "TTFT_MS",
            "TPOT_MS", "TPS",
        ],
        s.groups
            .iter()
            .map(|((h, m), g)| {
                let t = &g.tokens;
                let e = mark(t.estimated > 0);
                [
                    h.clone(),
                    if m.is_empty() { "-".into() } else { m.clone() },
                    t.calls.to_string(),
                    format!("{:.1}", 100.0 * g.ok_calls as f64 / t.calls as f64),
                    format!("{e}{}", t.in_tok),
                    format!("{e}{}", t.out_tok),
                    t.cache_tok.to_string(),
                    num(g.duration.mean.avg()),
                    num(g.ttft.mean.avg()),
                    num(g.tpot.avg()),
                    num(g.tps.avg()),
                ]
            })
            .collect(),
    );
    if !s.recent.is_empty() {
        text.push_str("\n\nRecent calls");
        columns(
            &mut text,
            [
                "ID", "HARNESS", "MODEL", "STATUS", "DUR", "TTFT", "TPOT", "TPS", "TOKENS",
            ],
            s.recent
                .iter()
                .map(|r| {
                    let label = |k: &str| r[k].as_str().unwrap_or("-").to_owned();
                    let (t, u) = (&r["timing"], &r["usage"]);
                    [
                        label("call_id"),
                        label("harness"),
                        label("model"),
                        label("status"),
                        format!("{}ms", t["duration_ms"]),
                        t["ttft_ms"]
                            .as_u64()
                            .map_or_else(|| "-".into(), |ms| format!("{ms}ms")),
                        num(t["tpot_ms"].as_f64()),
                        num(t["tps"].as_f64()),
                        format!("{}{}", mark(u["estimated"] == true), u["total_tokens"]),
                    ]
                })
                .collect(),
        );
    }
    if let Some(e) = &s.error {
        text.push_str(&format!("\nUsage history error: {e}"));
    }
    text
}
