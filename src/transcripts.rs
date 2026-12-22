//! Agent transcripts (M5): what each conversation used (tokens, estimated cost, how full
//! its context is) and searching what was said. Claude Code writes every conversation to
//! `~/.claude/projects/<folder>/<id>.jsonl`; Codex to `~/.codex/sessions/.../*.jsonl`.
//! keeptty only reads these files.
//!
//! Costs are estimates at Anthropic's list API prices (per million tokens, cached
//! 2026-11-03). On a Claude subscription nothing is billed per token; the figure shows
//! what the same work would cost on the API. Codex usage is shown in tokens only.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// $ per million tokens: input, output, cache read. Cache writes cost 1.25x input (5-minute
/// cache) or 2x input (1-hour cache).
fn price(model: &str) -> Option<(f64, f64, f64)> {
    let m = model.to_ascii_lowercase();
    let has = |s: &str| m.contains(s);
    let p = if has("fable-5-2") || has("mythos-5-2") {
        (8.0, 40.0, 0.20)
    } else if has("fable-5") || has("mythos-5") {
        (10.0, 50.0, 1.0)
    } else if has("opus-5-5") {
        (4.0, 20.0, 0.20)
    } else if has("opus-5") || has("opus-4-8") || has("opus-4-7") || has("opus-4-6") || has("opus-4-5") {
        (5.0, 25.0, 0.5)
    } else if has("opus-4") || has("opus-3") {
        (15.0, 75.0, 1.5)
    } else if has("sonnet-5-5") {
        (2.0, 10.0, 0.10)
    } else if has("sonnet-5") {
        (2.0, 10.0, 0.2)
    } else if has("sonnet-4") || has("sonnet-3") {
        (3.0, 15.0, 0.3)
    } else if has("haiku-5-5") {
        (0.10, 0.50, 0.01)
    } else if has("haiku-4-5") {
        (1.0, 5.0, 0.1)
    } else if has("haiku-3-5") {
        (0.8, 4.0, 0.08)
    } else {
        return None;
    };
    Some(p)
}

/// The context window Claude Code works with for a model. 4.x models run at 200K unless
/// a conversation was seen using more.
fn window(model: &str, seen: u64) -> u64 {
    let m = model.to_ascii_lowercase();
    let big = m.contains("[1m]") || m.contains("-5") || m.contains("fable") || m.contains("mythos");
    if big && !m.contains("haiku-4") || seen > 200_000 {
        1_000_000
    } else {
        200_000
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Totals {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub usd: f64,
    /// Some usage came from a model keeptty has no price for.
    pub unpriced: bool,
}

impl Totals {
    fn add(&mut self, o: &Totals) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
        self.usd += o.usd;
        self.unpriced |= o.unpriced;
    }
}

fn claude_totals(model: &str, u: &Value) -> Totals {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let mut t = Totals {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_write: n("cache_creation_input_tokens"),
        cache_read: n("cache_read_input_tokens"),
        ..Default::default()
    };
    match price(model) {
        Some((pi, po, pr)) => {
            let w1h = u["cache_creation"]["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0).min(t.cache_write);
            let w5m = t.cache_write - w1h;
            t.usd = (t.input as f64 * pi + t.output as f64 * po + w5m as f64 * pi * 1.25 + w1h as f64 * pi * 2.0 + t.cache_read as f64 * pr) / 1e6;
        }
        None => t.unpriced = model != "<synthetic>",
    }
    t
}

/// One conversation's usage.
#[derive(Clone, Debug, Default)]
pub struct Convo {
    pub kind: &'static str,
    pub id: String,
    pub cwd: String,
    pub model: String,
    /// Tokens in the context at the last answer, and the window it fills.
    pub ctx: u64,
    pub window: u64,
    pub total: Totals,
    pub last_ms: u64,
}

impl Convo {
    pub fn ctx_pct(&self) -> u64 {
        if self.window == 0 {
            0
        } else {
            (self.ctx * 100 / self.window).min(100)
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct Summary {
    /// Per agent kind ("claude", "codex"): since local midnight, and in the last 5 hours.
    pub today: BTreeMap<&'static str, Totals>,
    pub last5h: BTreeMap<&'static str, Totals>,
    pub today_by_model: BTreeMap<String, Totals>,
    pub convos: HashMap<String, Convo>,
}

impl Summary {
    pub fn today_usd(&self) -> f64 {
        self.today.values().map(|t| t.usd).sum()
    }
}

#[derive(Default)]
struct FileScan {
    offset: u64,
    kind: &'static str,
    id: String,
    cwd: String,
    /// Claude: message id -> (time, model, usage). Codex: one entry per token_count event.
    msgs: HashMap<String, (u64, String, Totals)>,
    model: String,
    ctx: u64,
    ctx_window: u64,
    last_ms: u64,
    codex_prev: Totals,
}

/// Reads transcripts incrementally: each call only parses what was appended since.
#[derive(Default)]
pub struct Scanner {
    files: HashMap<PathBuf, FileScan>,
}

pub fn claude_root() -> PathBuf {
    PathBuf::from(crate::shell::home()).join(".claude/projects")
}

pub fn codex_root() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(crate::shell::home()).join(".codex")).join("sessions")
}

/// Transcript files changed since `since` (unix ms), with their kind.
fn files(since: u64) -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    fn walk(d: &Path, depth: u32, since: u64, kind: &'static str, out: &mut Vec<(PathBuf, &'static str)>) {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                if depth < 4 {
                    walk(&p, depth + 1, since, kind, out);
                }
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                let mt = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                if mt >= since {
                    out.push((p, kind));
                }
            }
        }
    }
    walk(&claude_root(), 0, since, "claude", &mut out);
    walk(&codex_root(), 0, since, "codex", &mut out);
    out
}

/// "2026-12-21T17:12:59.641Z" -> unix ms.
pub fn iso_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, n: usize| s.get(a..a + n)?.parse::<i32>().ok();
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = num(0, 4)? - 1900;
    tm.tm_mon = num(5, 2)? - 1;
    tm.tm_mday = num(8, 2)?;
    tm.tm_hour = num(11, 2)?;
    tm.tm_min = num(14, 2)?;
    tm.tm_sec = num(17, 2)?;
    let secs = unsafe { libc::timegm(&mut tm) };
    let frac = s.get(19..).and_then(|r| r.strip_prefix('.')).map(|r| r.chars().take_while(|c| c.is_ascii_digit()).take(3).collect::<String>());
    let ms = frac.map(|f| format!("{f:0<3}").parse::<u64>().unwrap_or(0)).unwrap_or(0);
    (secs >= 0).then(|| secs as u64 * 1000 + ms)
}

impl Scanner {
    pub fn scan(&mut self, now: u64) -> Summary {
        let midnight = crate::history::parse_when("today", now).unwrap_or(now);
        let since = midnight.min(now.saturating_sub(5 * 3_600_000));
        for (path, kind) in files(since) {
            let st = self.files.entry(path.clone()).or_insert_with(|| FileScan { kind, ..Default::default() });
            read_new(&path, st);
        }
        let mut sum = Summary::default();
        for st in self.files.values() {
            if st.id.is_empty() {
                continue;
            }
            let mut total = Totals::default();
            for (ms, model, t) in st.msgs.values() {
                total.add(t);
                if *ms >= midnight {
                    sum.today.entry(st.kind).or_default().add(t);
                    sum.today_by_model.entry(model.clone()).or_default().add(t);
                }
                if *ms >= now.saturating_sub(5 * 3_600_000) {
                    sum.last5h.entry(st.kind).or_default().add(t);
                }
            }
            let c = Convo {
                kind: st.kind,
                id: st.id.clone(),
                cwd: st.cwd.clone(),
                model: st.model.clone(),
                ctx: st.ctx,
                window: if st.ctx_window > 0 { st.ctx_window } else { window(&st.model, st.ctx) },
                total,
                last_ms: st.last_ms,
            };
            // A conversation can span files (subagents); keep the newest view of each id.
            match sum.convos.get_mut(&st.id) {
                Some(old) if old.last_ms >= c.last_ms => old.total.add(&c.total),
                Some(old) => {
                    let t = old.total;
                    *old = c;
                    old.total.add(&t);
                }
                None => {
                    sum.convos.insert(st.id.clone(), c);
                }
            }
        }
        sum
    }
}

fn read_new(path: &Path, st: &mut FileScan) {
    let Ok(mut f) = fs::File::open(path) else { return };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < st.offset {
        *st = FileScan { kind: st.kind, ..Default::default() };
    }
    if len == st.offset || f.seek(SeekFrom::Start(st.offset)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return;
    }
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else { return };
    st.offset += end as u64 + 1;
    if st.id.is_empty() && st.kind == "claude" {
        st.id = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    }
    for line in buf[..end].split(|&b| b == b'\n') {
        if st.kind == "claude" && !contains(line, b"\"usage\"") && !st.cwd.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        let ms = v["timestamp"].as_str().and_then(iso_ms).unwrap_or(0);
        if st.kind == "claude" {
            if st.cwd.is_empty() {
                if let Some(c) = v["cwd"].as_str() {
                    st.cwd = c.to_string();
                }
            }
            if let Some(sid) = v["sessionId"].as_str() {
                st.id = sid.to_string();
            }
            let m = &v["message"];
            let (Some(id), Some(model)) = (m["id"].as_str(), m["model"].as_str()) else { continue };
            if m["usage"].is_null() || model == "<synthetic>" {
                continue;
            }
            let t = claude_totals(model, &m["usage"]);
            let keep = st.msgs.get(id).is_none_or(|old| old.2.output <= t.output);
            if keep {
                st.msgs.insert(id.to_string(), (ms, model.to_string(), t));
            }
            // Side conversations (subagents) don't fill the main context.
            if v["isSidechain"].as_bool() != Some(true) {
                st.model = model.to_string();
                st.ctx = t.input + t.cache_read + t.cache_write;
                st.last_ms = st.last_ms.max(ms);
            }
        } else {
            let p = &v["payload"];
            match (v["type"].as_str(), p["type"].as_str()) {
                (Some("session_meta"), _) => {
                    st.id = p["id"].as_str().unwrap_or_default().to_string();
                    st.cwd = p["cwd"].as_str().unwrap_or_default().to_string();
                }
                (Some("turn_context"), _) => {
                    if let Some(m) = p["model"].as_str() {
                        st.model = m.to_string();
                    }
                }
                (Some("event_msg"), Some("token_count")) => {
                    let tu = &p["info"]["total_token_usage"];
                    let n = |k: &str| tu[k].as_u64().unwrap_or(0);
                    let cached = n("cached_input_tokens");
                    let cum = Totals { input: n("input_tokens").saturating_sub(cached), output: n("output_tokens"), cache_read: cached, ..Default::default() };
                    let d = Totals {
                        input: cum.input.saturating_sub(st.codex_prev.input),
                        output: cum.output.saturating_sub(st.codex_prev.output),
                        cache_read: cum.cache_read.saturating_sub(st.codex_prev.cache_read),
                        ..Default::default()
                    };
                    st.codex_prev = cum;
                    let k = format!("{}", st.msgs.len());
                    st.msgs.insert(k, (ms, st.model.clone(), d));
                    let last = &p["info"]["last_token_usage"];
                    st.ctx = last["input_tokens"].as_u64().unwrap_or(0);
                    st.ctx_window = p["info"]["model_context_window"].as_u64().unwrap_or(0);
                    st.last_ms = st.last_ms.max(ms);
                }
                _ => {}
            }
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// ASCII case-insensitive (or exact, for queries with capitals) byte search.
fn contains_q(hay: &[u8], q: &[u8], exact: bool) -> bool {
    if q.is_empty() || hay.len() < q.len() {
        return false;
    }
    let f = q[0].to_ascii_lowercase();
    for i in 0..=hay.len() - q.len() {
        let c = hay[i];
        if (if exact { c == q[0] } else { c.to_ascii_lowercase() == f })
            && (if exact { &hay[i..i + q.len()] == q } else { hay[i..i + q.len()].eq_ignore_ascii_case(q) })
        {
            return true;
        }
    }
    false
}

// ---------- search ----------

#[derive(Clone, Debug)]
pub struct THit {
    pub kind: &'static str,
    pub session: String,
    pub cwd: String,
    pub ms: u64,
    pub role: String,
    pub text: String,
}

impl THit {
    /// The command that reopens this conversation.
    pub fn resume_cmd(&self) -> String {
        match self.kind {
            "codex" => format!("codex resume {}", self.session),
            _ => format!("claude --resume {}", self.session),
        }
    }
}

fn texts(content: &Value) -> Vec<String> {
    match content {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter(|b| matches!(b["type"].as_str(), Some("text" | "input_text" | "output_text")))
            .filter_map(|b| b["text"].as_str().map(String::from))
            .collect(),
        _ => vec![],
    }
}

/// A short piece of `text` around the first match of `q`.
pub fn snippet(text: &str, q: &str, width: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
    let Some(b) = crate::history::find_ci(&flat, q) else { return flat.chars().take(width).collect() };
    let at = flat[..b].chars().count();
    let start = at.saturating_sub(width / 3);
    let s: String = flat.chars().skip(start).take(width).collect();
    format!("{}{}{}", if start > 0 { "…" } else { "" }, s.trim(), if flat.chars().count() > start + width { "…" } else { "" })
}

/// Messages (yours and the agents') containing `q`, newest first.
pub fn search(q: &str, since: u64, limit: usize) -> Vec<THit> {
    let exact = q.chars().any(|c| c.is_uppercase());
    // JSON escapes these, so the raw-line prefilter can't be used for them.
    let prefilter = q.is_ascii() && !q.contains(['"', '\\']);
    let mut hits = Vec::new();
    for (path, kind) in files(since) {
        let Ok(data) = fs::read(&path) else { continue };
        let mut session = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let mut cwd = String::new();
        for line in data.split(|&b| b == b'\n') {
            let meta = kind == "codex" && contains(line, b"\"session_meta\"");
            if !meta && prefilter && !contains_q(line, q.as_bytes(), exact) {
                continue;
            }
            let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
            if meta {
                session = v["payload"]["id"].as_str().unwrap_or_default().to_string();
                cwd = v["payload"]["cwd"].as_str().unwrap_or_default().to_string();
                continue;
            }
            let (role, content) = if kind == "claude" {
                if let Some(s) = v["sessionId"].as_str() {
                    session = s.to_string();
                }
                if let Some(c) = v["cwd"].as_str() {
                    cwd = c.to_string();
                }
                (v["message"]["role"].as_str().unwrap_or("").to_string(), &v["message"]["content"])
            } else {
                if v["payload"]["type"].as_str() != Some("message") {
                    continue;
                }
                (v["payload"]["role"].as_str().unwrap_or("").to_string(), &v["payload"]["content"])
            };
            if role != "user" && role != "assistant" {
                continue;
            }
            for t in texts(content) {
                if crate::history::find_ci(&t, q).is_some() {
                    hits.push(THit {
                        kind,
                        session: session.clone(),
                        cwd: cwd.clone(),
                        ms: v["timestamp"].as_str().and_then(iso_ms).unwrap_or(0),
                        role: role.clone(),
                        text: snippet(&t, q, 160),
                    });
                    break;
                }
            }
        }
    }
    hits.sort_by(|a, b| b.ms.cmp(&a.ms));
    hits.truncate(limit);
    hits
}

pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub fn fmt_usd(t: &Totals) -> String {
    if t.usd == 0.0 && t.unpriced {
        "?".into()
    } else {
        format!("${:.2}{}", t.usd, if t.unpriced { "+?" } else { "" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_and_times() {
        let u = serde_json::json!({"input_tokens": 1000, "output_tokens": 1000, "cache_creation_input_tokens": 1_000_000, "cache_read_input_tokens": 1_000_000,
            "cache_creation": {"ephemeral_1h_input_tokens": 0}});
        let t = claude_totals("claude-sonnet-4-6", &u);
        // 0.003 + 0.015 + 3.75 + 0.30
        assert!((t.usd - 4.068).abs() < 1e-9, "{}", t.usd);
        assert!(claude_totals("some-new-model", &u).unpriced);
        assert_eq!(iso_ms("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(window("claude-opus-4-6", 10), 200_000);
        assert_eq!(window("claude-opus-5-5", 10), 1_000_000);
        assert!(contains_q(b"Hello World", b"world", false));
        assert!(!contains_q(b"Hello World", b"World!", true));
        assert_eq!(snippet("a b c the migration ran", "migration", 14), "…the migration…");
    }
}
