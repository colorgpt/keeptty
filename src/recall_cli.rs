//! `keeptty search`, `keeptty history`, `keeptty replay`, `keeptty export` and `keeptty usage` (M5).
//! They read the history archive and the agents' transcripts directly, in this process,
//! so a big search never slows the daemon (or the panes) down. The daemon is only asked
//! which panes are live.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::history::{self, Live, Meta, Player};
use crate::paths::{self, Paths};
use crate::persist::now_ms;
use crate::transcripts::{self, fmt_tokens, fmt_usd, Totals};

fn opt(args: &[String], names: &[&str]) -> Option<String> {
    args.iter().position(|a| names.contains(&a.as_str())).and_then(|i| args.get(i + 1)).cloned()
}

fn flag(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|a| names.contains(&a.as_str()))
}

/// Words that aren't options or option values.
fn words(args: &[String], with_value: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if with_value.contains(&a.as_str()) {
            skip = true;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 && a != "--" {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn tilde(path: &str) -> String {
    let home = crate::shell::home();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// A live pane, as the daemon reports it.
struct LivePane {
    id: u32,
    uid: String,
    live: Live,
    meta: Meta,
    session_id: Option<String>,
}

/// Live panes from the daemon, or (with no daemon) the panes saved for the next start.
fn live_panes(p: &Paths) -> Vec<LivePane> {
    let mut out = Vec::new();
    if let Ok(Some(text)) = crate::client::query(&["json"]) {
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        for (id, pv) in v["panes"].as_object().into_iter().flatten() {
            let Ok(id) = id.parse::<u32>() else { continue };
            if pv["no_history"].as_bool() == Some(true) {
                continue;
            }
            let (Some(uid), Some(gen)) = (pv["uid"].as_str(), pv["journal_gen"].as_u64()) else { continue };
            let agent = pv["agent"]["kind"].as_str().map(String::from);
            let session_id = pv["agent"]["session_id"].as_str().map(String::from);
            let meta = Meta {
                uid: uid.into(),
                id,
                cwd: pv["cwd"].as_str().unwrap_or("").into(),
                title: pv["title"].as_str().unwrap_or("").into(),
                label: pv["label"].as_str().map(String::from),
                agent,
                ..Default::default()
            };
            let live = Live::new(uid.into(), id, gen as u32, p.panes.clone());
            out.push(LivePane { id, uid: uid.into(), live, meta, session_id });
        }
        return out;
    }
    let Ok(b) = crate::crypt::read(&p.state) else { return out };
    let Ok(st) = serde_json::from_slice::<crate::persist::SavedState>(&b) else { return out };
    for (id, sp) in &st.panes {
        let Ok(id) = id.parse::<u32>() else { continue };
        if sp.uid.is_empty() || sp.no_history {
            continue;
        }
        let Some(gen) = newest_gen(&p.panes, id) else { continue };
        let meta = Meta { uid: sp.uid.clone(), id, cwd: sp.cwd.clone(), title: sp.title.clone(), label: sp.label.clone(), ..Default::default() };
        let live = Live::new(sp.uid.clone(), id, gen, p.panes.clone());
        out.push(LivePane { id, uid: sp.uid.clone(), live, meta, session_id: None });
    }
    out
}

fn newest_gen(dir: &Path, id: u32) -> Option<u32> {
    let prefix = format!("{id}-");
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.strip_prefix(&prefix)?.strip_suffix(".jnl")?.parse::<u32>().ok()
        })
        .max()
}

/// The live panes, for a command that reads their history. The newest text of `only` (or of
/// all) is read here; when this returns, the archive has everything older.
fn panes_with_text(p: &Paths, only: Option<&str>) -> Vec<LivePane> {
    let live = live_panes(p);
    for l in live.iter().filter(|l| only.is_none_or(|t| t == l.uid || t.trim_start_matches('%') == l.id.to_string())) {
        l.live.load();
    }
    crate::client::settle();
    live
}

/// `-t`, or the pane this runs in.
fn this_pane(args: &[String]) -> Option<String> {
    opt(args, &["-t"]).or_else(|| std::env::var("KEEPTTY_PANE").ok())
}

/// `-t %3` (a live pane, else the newest closed pane that was %3) or a history id.
fn resolve(p: &Paths, live: &[LivePane], t: Option<&str>) -> Result<(String, Option<Live>, String)> {
    let t = match t {
        Some(t) => t.to_string(),
        None => match std::env::var("KEEPTTY_PANE") {
            Ok(id) => id,
            Err(_) => bail!("which pane? use -t %3 (see `keeptty history`)"),
        },
    };
    if let Some(n) = t.strip_prefix('%').and_then(|n| n.parse::<u32>().ok()) {
        if let Some(l) = live.iter().find(|l| l.id == n) {
            return Ok((l.uid.clone(), Some(l.live.clone()), l.meta.name()));
        }
        if let Some(m) = history::all_meta(&p.home).into_iter().find(|m| m.id == n) {
            return Ok((m.uid.clone(), None, format!("{} (closed)", m.name())));
        }
        bail!("no pane %{n} now or in the history");
    }
    if let Some(l) = live.iter().find(|l| l.uid == t) {
        return Ok((l.uid.clone(), Some(l.live.clone()), l.meta.name()));
    }
    if let Some(m) = history::all_meta(&p.home).into_iter().find(|m| m.uid == t) {
        return Ok((m.uid.clone(), None, m.name()));
    }
    bail!("no pane {t} now or in the history (see `keeptty history`)")
}

fn when(args: &[String], names: &[&str], now: u64) -> Result<Option<u64>> {
    match opt(args, names) {
        None => Ok(None),
        Some(s) => match history::parse_when(&s, now) {
            Some(t) => Ok(Some(t)),
            None => bail!("can't read the time {s:?} (try 14:02, 14:02:31, 2026-12-20 09:15, -10m, 2h, today)"),
        },
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let rest = &args[1..];
    match args[0].as_str() {
        "search" | "grep" => search(rest),
        "history" => list(rest),
        "replay" => replay(rest),
        "export" => export(rest),
        "usage" => usage(rest),
        _ => Ok(2),
    }
}

/// `keeptty search <text> [-t %3] [--since 2h] [--panes | --convos] [-n 40] [--json]`
fn search(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let now = now_ms();
    let q = words(args, &["-t", "--since", "-n"]).join(" ");
    if q.trim().is_empty() {
        bail!("usage: keeptty search <text> [-t %pane] [--since 2h] [--panes | --convos] [-n 40]");
    }
    let since = when(args, &["--since"], now)?.unwrap_or(0);
    let limit: usize = opt(args, &["-n"]).and_then(|n| n.parse().ok()).unwrap_or(40);
    let live = panes_with_text(&p, opt(args, &["-t"]).as_deref());
    let only = match opt(args, &["-t"]) {
        Some(t) => Some(resolve(&p, &live, Some(&t))?.0),
        None => None,
    };
    let want_panes = !flag(args, &["--convos"]);
    let want_convos = !flag(args, &["--panes"]) && only.is_none();
    let lives: Vec<Live> = live.iter().map(|l| l.live.clone()).collect();
    let hits = if want_panes { history::search(&p.home, &q, only.as_deref(), since, &lives, limit) } else { vec![] };
    let convos = if want_convos { transcripts::search(&q, since.max(now.saturating_sub(30 * 86_400_000)), limit) } else { vec![] };
    let mut names: HashMap<String, (String, Option<u32>)> = live.iter().map(|l| (l.uid.clone(), (l.meta.name(), Some(l.id)))).collect();
    for m in history::all_meta(&p.home) {
        names.entry(m.uid.clone()).or_insert_with(|| (format!("{} (closed)", m.name()), None));
    }
    if flag(args, &["--json"]) {
        let v = json!({
            "panes": hits.iter().map(|h| json!({ "uid": h.uid, "pane": names.get(&h.uid).map(|n| n.0.clone()), "ms": h.ms, "text": h.text })).collect::<Vec<_>>(),
            "conversations": convos.iter().map(|c| json!({ "agent": c.kind, "session": c.session, "cwd": c.cwd, "ms": c.ms, "role": c.role, "text": c.text, "resume": c.resume_cmd() })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(if hits.is_empty() && convos.is_empty() { 1 } else { 0 });
    }
    if !hits.is_empty() {
        println!("In panes ({}):", hits.len());
        for h in &hits {
            let (name, _) = names.get(&h.uid).cloned().unwrap_or((h.uid.clone(), None));
            println!("  {:>12}  {:<26}  {}", history::fmt_when(h.ms, now), clip(&name, 26), clip(&h.text, 110));
        }
        let h = &hits[0];
        let target = match names.get(&h.uid) {
            Some((_, Some(id))) => format!("%{id}"),
            _ => h.uid.clone(),
        };
        println!("  see the screen then: keeptty replay -t {target} --at {}", hms_full(h.ms));
    }
    if !convos.is_empty() {
        if !hits.is_empty() {
            println!();
        }
        println!("In conversations ({}):", convos.len());
        let mut last_session = String::new();
        for c in &convos {
            let who = if c.role == "user" { "you" } else { "agent" };
            println!("  {:>12}  {:<6} {:<5} {:<20}  {}", history::fmt_when(c.ms, now), c.kind, who, clip(&tilde(&c.cwd), 20), clip(&c.text, 100));
            if c.session != last_session {
                last_session = c.session.clone();
            }
        }
        let c = &convos[0];
        println!("  reopen the newest: cd {} && {}", shell_quote(&c.cwd), c.resume_cmd());
    }
    if hits.is_empty() && convos.is_empty() {
        println!("nothing found for {q:?}");
        return Ok(1);
    }
    Ok(0)
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-~".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// "2026-12-21 14:02:31" (local), which `--at` reads back.
fn hms_full(ms: u64) -> String {
    unsafe {
        let t = (ms / 1000) as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("'{}-{:02}-{:02} {:02}:{:02}:{:02}'", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

fn dir_bytes(d: &Path) -> u64 {
    fs::read_dir(d).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
}

/// `keeptty history [--json] | keeptty history --clear [-t %3]`
fn list(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let now = now_ms();
    let root = history::root(&p.home);
    if flag(args, &["--clear"]) {
        return clear(&p, args);
    }
    if let Some(onoff) = args.first().filter(|a| *a == "off" || *a == "on") {
        // "Don't keep history for this pane" (or keep it again).
        let mut q: Vec<String> = vec!["history-keep".into(), onoff.clone()];
        if let Some(t) = opt(args, &["-t"]) {
            q.push("-t".into());
            q.push(t);
        }
        let msg = serde_json::json!({ "op": "cmd", "version": crate::proto::VERSION, "args": q });
        let (code, out) = crate::client::request(&msg, false)?;
        println!("{out}");
        return Ok(code);
    }
    let live = panes_with_text(&p, None);
    let mut rows: Vec<(u64, u64, String, String, String, u64)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for l in &live {
        let segs = history::segments(&p.home, &l.uid, Some(&l.live));
        let (first, last) = (segs.first().map(|s| s.start).unwrap_or(0), segs.last().map(|s| s.end).unwrap_or(0));
        let size = dir_bytes(&root.join(&l.uid));
        rows.push((last, first, format!("%{}", l.id), l.meta.name(), "live".into(), size));
        seen.insert(l.uid.clone());
    }
    for m in history::all_meta(&p.home) {
        if seen.contains(&m.uid) {
            continue;
        }
        let size = dir_bytes(&root.join(&m.uid));
        rows.push((m.last, m.first, m.uid.clone(), m.name(), if m.closed { "closed".into() } else { "saved".into() }, size));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    if flag(args, &["--json"]) {
        let v: Vec<Value> = rows.iter().map(|r| json!({ "target": r.2, "name": r.3, "state": r.4, "first": r.1, "last": r.0, "bytes": r.5 })).collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    if rows.is_empty() {
        println!("no history yet");
        return Ok(0);
    }
    println!("{:<22} {:<30} {:<7} {:>12}  {:>12}  {:>8}", "TARGET", "PANE", "STATE", "FROM", "TO", "DISK");
    for r in &rows {
        let from = if r.1 > 0 { history::fmt_when(r.1, now) } else { "-".into() };
        let to = if r.0 > 0 { history::fmt_when(r.0, now) } else { "-".into() };
        println!("{:<22} {:<30} {:<7} {:>12}  {:>12}  {:>8}", r.2, clip(&r.3, 30), r.4, from, to, human_bytes(r.5));
    }
    let total = dir_bytes_deep(&root);
    println!(
        "{} in all · kept {} days / up to {} · keeptty replay -t TARGET --at TIME shows a past screen",
        human_bytes(total),
        crate::config::history_days(),
        human_bytes(crate::config::history_bytes())
    );
    Ok(0)
}

fn dir_bytes_deep(d: &Path) -> u64 {
    fs::read_dir(d).into_iter().flatten().flatten().map(|e| if e.path().is_dir() { dir_bytes(&e.path()) } else { e.metadata().map(|m| m.len()).unwrap_or(0) }).sum()
}

fn human_bytes(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1_048_575 => format!("{:.0} KB", n as f64 / 1024.0),
        1_048_576..=1_073_741_823 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", n as f64 / 1_073_741_824.0),
    }
}

/// `keeptty history --clear [-t %3]`: deletes kept history (the archive; live panes keep
/// their current minute).
fn clear(p: &Paths, args: &[String]) -> Result<i32> {
    let root = history::root(&p.home);
    let dirs: Vec<PathBuf> = match opt(args, &["-t"]) {
        Some(t) => {
            let live = panes_with_text(p, Some(&t));
            vec![root.join(resolve(p, &live, Some(&t))?.0)]
        }
        None => {
            crate::client::settle(); // or text on its way would arrive after this
            fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).filter(|d| d.is_dir()).collect()
        }
    };
    let mut bytes = 0;
    for d in &dirs {
        bytes += dir_bytes(d);
        let _ = fs::remove_dir_all(d);
    }
    println!("deleted {} of history ({} panes)", human_bytes(bytes), dirs.len());
    Ok(0)
}

/// `keeptty replay -t %3 [--at 14:02] [--ansi]`: the screen as it was then.
fn replay(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let now = now_ms();
    let live = panes_with_text(&p, this_pane(args).as_deref());
    let (uid, lv, name) = resolve(&p, &live, opt(args, &["-t"]).as_deref())?;
    let Some(mut pl) = Player::open(&p.home, &uid, lv.as_ref(), name.clone()) else { bail!("no history for {name} yet") };
    if let Some(t) = when(args, &["--at"], now)? {
        if t < pl.first() {
            eprintln!("(the oldest moment kept is {})", history::fmt_when(pl.first(), now));
        }
        pl.seek(t);
    }
    if flag(args, &["--ansi"]) {
        use std::io::Write;
        std::io::stdout().write_all(&pl.screen_ansi())?;
        println!("\x1b[0m");
    } else {
        println!("{}", pl.screen_text());
    }
    eprintln!("— {name} at {} ({})", history::fmt_when(pl.at, now), history::fmt_ago(pl.at, now));
    Ok(0)
}

/// `keeptty export -t %3 [--from T] [--to T] [-o file.cast]`: an asciinema v2 recording.
fn export(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let now = now_ms();
    let live = panes_with_text(&p, this_pane(args).as_deref());
    let target = opt(args, &["-t"]);
    let (uid, lv, name) = resolve(&p, &live, target.as_deref())?;
    let from = when(args, &["--from"], now)?.unwrap_or(0);
    let to = when(args, &["--to"], now)?.unwrap_or(u64::MAX);
    let out = opt(args, &["-o"]).unwrap_or_else(|| {
        let t = target.clone().unwrap_or_default().trim_start_matches('%').to_string();
        format!("keeptty-{}-{}.cast", if t.is_empty() { "pane".into() } else { t }, now / 1000)
    });
    let mut f = std::io::BufWriter::new(fs::File::create(&out)?);
    let n = history::export_cast(&p.home, &uid, lv.as_ref(), from, to, &mut f)?;
    drop(f);
    if n == 0 {
        let _ = fs::remove_file(&out);
        println!("nothing recorded for {name} in that time");
        return Ok(1);
    }
    println!("wrote {out}: {n} events from {name} (play it with `asciinema play {out}`)");
    Ok(0)
}

fn line(label: &str, t: &Totals, kind: &str) -> String {
    let cost = if kind == "codex" { "  (tokens only)".to_string() } else { format!("  {:>9}", fmt_usd(t)) };
    format!(
        "  {label:<18}{cost}   in {} · out {} · cache write {} · cache read {}",
        fmt_tokens(t.input),
        fmt_tokens(t.output),
        fmt_tokens(t.cache_write),
        fmt_tokens(t.cache_read)
    )
}

/// `keeptty usage [--json]`: what agents used today, and how full each pane's context is.
fn usage(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let now = now_ms();
    let sum = transcripts::Scanner::default().scan(now);
    let live = live_panes(&p);
    let pane_convo = |l: &LivePane| -> Option<&transcripts::Convo> {
        let kind = l.meta.agent.as_deref()?;
        if let Some(c) = l.session_id.as_ref().and_then(|s| sum.convos.get(s)) {
            return Some(c);
        }
        let same = live.iter().filter(|o| o.meta.cwd == l.meta.cwd && o.meta.agent.as_deref() == Some(kind)).count();
        if same != 1 {
            return None;
        }
        sum.convos.values().filter(|c| c.cwd == l.meta.cwd && c.kind == kind).max_by_key(|c| c.last_ms)
    };
    if flag(args, &["--json"]) {
        let tot = |t: &Totals| json!({ "input": t.input, "output": t.output, "cache_write": t.cache_write, "cache_read": t.cache_read, "usd": t.usd, "unpriced": t.unpriced });
        let v = json!({
            "today": sum.today.iter().map(|(k, t)| (k.to_string(), tot(t))).collect::<serde_json::Map<_, _>>(),
            "last_5h": sum.last5h.iter().map(|(k, t)| (k.to_string(), tot(t))).collect::<serde_json::Map<_, _>>(),
            "today_by_model": sum.today_by_model.iter().map(|(k, t)| (k.clone(), tot(t))).collect::<serde_json::Map<_, _>>(),
            "panes": live.iter().filter_map(|l| pane_convo(l).map(|c| json!({
                "pane": format!("%{}", l.id), "agent": c.kind, "session": c.id, "model": c.model,
                "context_tokens": c.ctx, "context_window": c.window, "context_pct": c.ctx_pct(), "conversation": tot(&c.total),
            }))).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    println!("Today (since midnight):");
    if sum.today.is_empty() {
        println!("  no agent use found today");
    }
    for (k, t) in &sum.today {
        println!("{}", line(k, t, k));
    }
    if !sum.today_by_model.is_empty() {
        println!("By model today:");
        let mut by: Vec<_> = sum.today_by_model.iter().collect();
        by.sort_by(|a, b| b.1.usd.partial_cmp(&a.1.usd).unwrap_or(std::cmp::Ordering::Equal));
        for (m, t) in by {
            let kind = if t.usd == 0.0 && !t.unpriced && t.cache_write == 0 { "codex" } else { "claude" };
            println!("{}", line(m, t, kind));
        }
    }
    println!("Last 5 hours:");
    for (k, t) in &sum.last5h {
        println!("{}", line(k, t, k));
    }
    let panes: Vec<(&LivePane, &transcripts::Convo)> = live.iter().filter_map(|l| pane_convo(l).map(|c| (l, c))).collect();
    if !panes.is_empty() {
        println!("Agent panes now:");
        for (l, c) in panes {
            let warn = if c.ctx_pct() >= 80 { "  ← nearly full" } else { "" };
            println!(
                "  %{:<4} {:<6} {:<22} context {:>3}% ({} of {}){}  · this conversation {}",
                l.id,
                c.kind,
                clip(&c.model, 22),
                c.ctx_pct(),
                fmt_tokens(c.ctx),
                fmt_tokens(c.window),
                warn,
                if c.kind == "codex" { format!("{} tokens", fmt_tokens(c.total.input + c.total.output + c.total.cache_read)) } else { fmt_usd(&c.total) }
            );
        }
    }
    println!("Costs are estimates at Anthropic's list API prices. On a Claude subscription you aren't billed per token; it shows what the same work would cost on the API.");
    Ok(0)
}
