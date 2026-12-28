//! Every pane's history, kept (M5). tmux forgets a pane's past when the pane closes or
//! scrolls past its limit; keeptty keeps it, with a timestamp on every chunk of output, so you
//! can search it, scrub back to any moment ("what did the agent show at 14:02?") and export
//! it as an asciinema recording.
//!
//! Layout, in `history/<pane uid>/`:
//! - `<start>-<end>.seg.zst`: one journal generation (about a minute or 4 MB of output):
//!   a keyframe record (the screen when it began) then every output and resize record,
//!   zstd-compressed. Times are unix milliseconds.
//! - `<start>-<end>.txt.zst`: the text that appeared in it, one `ms<TAB>line` per line, for
//!   search. Lines are caught as they scroll off the screen, plus the screen whenever the
//!   program pauses (so full-screen programs like Claude Code are searchable too).
//! - `meta.json`: which pane this was (number, folder, title, agent, conversations).
//!
//! The newest generation of a live pane is still in `panes/` (the journal); readers here
//! take it from there. History older than 30 days (`KEEPTTY_HISTORY_DAYS`) or past 2 GB in
//! all (`KEEPTTY_HISTORY_MB`) is deleted, oldest first.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{EventListener, VoidListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use crossbeam_channel::{unbounded, Receiver, Sender};
use serde::{Deserialize, Serialize};

use crate::pane::Sz;
use crate::persist::{Finished, REC_KEY, REC_OUTPUT, REC_RESIZE};
use crate::render::Sel;

pub fn root(home: &Path) -> PathBuf {
    home.join("history")
}

/// What pane a history folder belongs to.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Meta {
    pub uid: String,
    pub id: u32,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    /// Agent conversation ids seen in this pane (Claude session ids), newest last.
    #[serde(default)]
    pub conversations: Vec<String>,
    #[serde(default)]
    pub first: u64,
    #[serde(default)]
    pub last: u64,
    #[serde(default)]
    pub closed: bool,
}

impl Meta {
    /// "%3 claude ~/proj" style name for lists.
    pub fn name(&self) -> String {
        let what = self.label.clone().or_else(|| self.agent.clone()).unwrap_or_else(|| {
            if self.title.is_empty() {
                "shell".into()
            } else {
                self.title.chars().take(30).collect()
            }
        });
        format!("%{} {}", self.id, what)
    }
}

// ---------- records ----------

#[derive(Clone, Copy)]
pub struct Rec {
    pub kind: u8,
    pub ms: u64,
    pub start: usize,
    pub len: usize,
}

/// Splits journal bytes into records. A record cut short (a crash mid-write) ends the list.
pub fn records(buf: &[u8]) -> Vec<Rec> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 13 <= buf.len() {
        let kind = buf[i];
        let ms = u64::from_be_bytes(buf[i + 1..i + 9].try_into().unwrap());
        let len = u32::from_be_bytes(buf[i + 9..i + 13].try_into().unwrap()) as usize;
        let start = i + 13;
        if start + len > buf.len() {
            break;
        }
        v.push(Rec { kind, ms, start, len });
        i = start + len;
    }
    v
}

fn size_of(data: &[u8]) -> Option<(u16, u16)> {
    (data.len() >= 4).then(|| (u16::from_be_bytes([data[0], data[1]]), u16::from_be_bytes([data[2], data[3]])))
}

fn new_term(cols: u16, rows: u16, history: usize) -> Term<VoidListener> {
    let config = Config { scrolling_history: history, ..Default::default() };
    Term::new(config, &Sz { cols: cols.max(2) as usize, rows: rows.max(1) as usize }, VoidListener)
}

/// Text of one grid row, and whether it continues on the next row (soft wrap).
fn row_text<T: EventListener>(term: &Term<T>, line: i32) -> (String, bool) {
    let grid = term.grid();
    let cols = grid.columns();
    let row = &grid[Line(line)];
    let mut s = String::new();
    for x in 0..cols {
        let c = &row[Column(x)];
        if c.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        s.push(if c.c < ' ' { ' ' } else { c.c });
        if let Some(z) = c.zerowidth() {
            s.extend(z.iter());
        }
    }
    (s, row[Column(cols - 1)].flags.contains(Flags::WRAPLINE))
}

/// Joined lines from `top` to `bottom` (inclusive), trailing spaces trimmed.
fn lines_between<T: EventListener>(term: &Term<T>, top: i32, bottom: i32) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for l in top..=bottom {
        let (t, wraps) = row_text(term, l);
        cur.push_str(&t);
        if !wraps {
            out.push(cur.trim_end().to_string());
            cur.clear();
        }
    }
    if !cur.is_empty() {
        out.push(cur.trim_end().to_string());
    }
    out
}

// ---------- the text index ----------

/// The text that appeared during a run of records: lines as they scroll off the screen,
/// and the screen each time the program pauses for a second (full-screen programs redraw
/// in place and never scroll). Each line once per segment, with the time it was seen.
pub fn extract_text(data: &[u8]) -> Vec<(u64, String)> {
    let recs = records(data);
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let (mut cols, mut rows) = (80, 24);
    if let Some(r) = recs.iter().find(|r| r.kind == REC_KEY || r.kind == REC_RESIZE) {
        if let Some((c, rr)) = size_of(&data[r.start..r.start + r.len]) {
            (cols, rows) = (c, rr);
        }
    }
    let mut term = new_term(cols, rows, 100_000);
    let mut parser: Processor<StdSyncHandler> = Processor::new();
    fn push(out: &mut Vec<(u64, String)>, seen: &mut HashSet<String>, ms: u64, line: String) {
        let t = line.trim();
        if t.chars().count() >= 2 && seen.insert(t.to_string()) {
            out.push((ms, t.to_string()));
        }
    }
    for (i, r) in recs.iter().enumerate() {
        let d = &data[r.start..r.start + r.len];
        match r.kind {
            REC_KEY => {
                if let Some((c, rr)) = size_of(d) {
                    term.resize(Sz { cols: c.max(2) as usize, rows: rr.max(1) as usize });
                }
                parser.advance(&mut term, &d[4.min(d.len())..]);
                // The keyframe's lines were already indexed with the segment before; mark
                // them seen so they don't show up twice.
                for l in lines_between(&term, 0, term.grid().screen_lines() as i32 - 1) {
                    seen.insert(l.trim().to_string());
                }
                continue;
            }
            REC_RESIZE => {
                if let Some((c, rr)) = size_of(d) {
                    term.resize(Sz { cols: c.max(2) as usize, rows: rr.max(1) as usize });
                }
            }
            REC_OUTPUT => parser.advance(&mut term, d),
            _ => {}
        }
        let h = term.grid().history_size();
        if h > 0 {
            for l in lines_between(&term, -(h as i32), -1) {
                push(&mut out, &mut seen, r.ms, l);
            }
            term.grid_mut().clear_history();
        }
        let pause = recs.get(i + 1).is_none_or(|n| n.ms.saturating_sub(r.ms) >= 1000);
        if pause {
            if parser.sync_timeout().sync_timeout().is_some() {
                parser.stop_sync(&mut term);
            }
            for l in lines_between(&term, 0, term.grid().screen_lines() as i32 - 1) {
                push(&mut out, &mut seen, r.ms, l);
            }
        }
    }
    out
}

// ---------- the archive ----------

pub enum Job {
    Save(Meta, Finished),
    Meta(Meta),
    /// Runs once every job queued before it is done.
    Then(Box<dyn FnOnce() + Send>),
}

/// How long a reader waits for the archive. It only gets that far behind while a pane prints
/// very fast; then a reader goes on without the newest part.
pub const SETTLE: Duration = Duration::from_secs(3);

/// Writes finished generations to the archive on its own thread, so compressing and
/// indexing never slows the panes down.
pub struct Archiver {
    tx: Option<Sender<Job>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Archiver {
    pub fn start(home: PathBuf) -> Archiver {
        let (tx, rx) = unbounded();
        let handle = std::thread::spawn(move || worker(home, rx));
        Archiver { tx: Some(tx), handle: Some(handle) }
    }

    pub fn save(&self, meta: Meta, fin: Finished) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Job::Save(meta, fin));
        }
    }

    pub fn meta(&self, meta: Meta) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Job::Meta(meta));
        }
    }

    /// Runs `f` once everything handed over so far is in the archive.
    ///
    /// When a journal ends its files are deleted, and its text is in the archive a moment
    /// later. A reader that looked at both in between would find it in neither. So readers
    /// load the live journals first (`Live::load`), then wait for this, then read the archive.
    pub fn then(&self, f: impl FnOnce() + Send + 'static) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Job::Then(Box::new(f)));
        }
    }

    /// Waits until everything handed over so far is in the archive, but not longer than `max`.
    pub fn settle(&self, max: Duration) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.then(move || {
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(max);
    }

    /// Finishes every queued job (at shutdown).
    pub fn finish(&mut self) {
        self.tx = None;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn worker(home: PathBuf, rx: Receiver<Job>) {
    let mut last_prune: Option<Instant> = None;
    for job in rx {
        let r = match job {
            Job::Save(meta, fin) => write_segment(&home, &meta, &fin),
            Job::Meta(meta) => merge_meta(&home, &meta, None),
            Job::Then(f) => {
                f();
                continue;
            }
        };
        if let Err(e) = r {
            eprintln!("[{}] history: {e}", crate::persist::now_ms());
        }
        if last_prune.is_none_or(|t| t.elapsed().as_secs() > 600) {
            last_prune = Some(Instant::now());
            prune(&home, retention_days(), retention_bytes());
        }
    }
}

pub fn retention_days() -> u64 {
    crate::config::history_days()
}

pub fn retention_bytes() -> u64 {
    crate::config::history_bytes()
}

fn write_segment(home: &Path, meta: &Meta, fin: &Finished) -> anyhow::Result<()> {
    let mut data = fin.key.clone();
    data.extend_from_slice(&fin.jnl);
    if crate::config::get().history.scrub_secrets {
        crate::scrub::scrub_records(&mut data);
    }
    let recs = records(&data);
    if !recs.iter().any(|r| r.kind == REC_OUTPUT) {
        return merge_meta(home, meta, None);
    }
    let start = recs.first().map(|r| r.ms).unwrap_or(0);
    let end = recs.last().map(|r| r.ms).unwrap_or(start);
    let dir = root(home).join(&meta.uid);
    fs::create_dir_all(&dir)?;
    let base = format!("{start:013}-{end:013}");
    crate::crypt::write_atomic(&dir.join(format!("{base}.seg.zst")), &zstd::encode_all(&data[..], 3)?)?;
    let mut txt = String::new();
    for (ms, l) in extract_text(&data) {
        txt.push_str(&format!("{ms}\t{}\n", l.replace(['\t', '\n'], " ")));
    }
    crate::crypt::write_atomic(&dir.join(format!("{base}.txt.zst")), &zstd::encode_all(txt.as_bytes(), 3)?)?;
    merge_meta(home, meta, Some((start, end)))
}

fn merge_meta(home: &Path, meta: &Meta, span: Option<(u64, u64)>) -> anyhow::Result<()> {
    let dir = root(home).join(&meta.uid);
    let path = dir.join("meta.json");
    let mut m: Meta = crate::crypt::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if span.is_none() && !path.exists() && !dir.exists() {
        // Nothing archived yet; a later segment writes the meta with it.
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    let (first, last, mut convs) = (m.first, m.last, std::mem::take(&mut m.conversations));
    let (old_agent, old_label, old_title) = (m.agent.take(), m.label.take(), std::mem::take(&mut m.title));
    m = meta.clone();
    // A pane whose agent has exited still was that agent's pane.
    if m.agent.is_none() {
        m.agent = old_agent;
    }
    if m.label.is_none() {
        m.label = old_label;
    }
    if m.title.is_empty() {
        m.title = old_title;
    }
    for c in &meta.conversations {
        if !convs.contains(c) {
            convs.push(c.clone());
        }
    }
    m.conversations = convs;
    m.first = [first, meta.first].into_iter().filter(|&x| x > 0).min().unwrap_or(0);
    m.last = last.max(meta.last);
    if let Some((s, e)) = span {
        m.first = if m.first == 0 { s } else { m.first.min(s) };
        m.last = m.last.max(e);
    }
    crate::crypt::write_atomic(&path, &serde_json::to_vec_pretty(&m)?)?;
    Ok(())
}

/// Deletes history older than `days`, then the oldest until it all fits in `max_bytes`.
pub fn prune(home: &Path, days: u64, max_bytes: u64) {
    let cutoff = crate::persist::now_ms().saturating_sub(days * 86_400_000);
    let mut all: Vec<(u64, u64, PathBuf)> = Vec::new();
    let Ok(rd) = fs::read_dir(root(home)) else { return };
    let dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    for d in &dirs {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if let Some((_, end)) = parse_span(&n) {
                all.push((end, e.metadata().map(|m| m.len()).unwrap_or(0), e.path()));
            }
        }
    }
    all.sort();
    let mut total: u64 = all.iter().map(|a| a.1).sum();
    for (end, size, path) in &all {
        if *end < cutoff || total > max_bytes {
            let _ = fs::remove_file(path);
            total = total.saturating_sub(*size);
        }
    }
    for d in &dirs {
        let left = fs::read_dir(d).into_iter().flatten().flatten().any(|e| parse_span(&e.file_name().to_string_lossy()).is_some());
        let closed = crate::crypt::read(&d.join("meta.json")).ok().and_then(|b| serde_json::from_slice::<Meta>(&b).ok()).is_some_and(|m| m.closed);
        if !left && closed {
            let _ = fs::remove_dir_all(d);
        }
    }
}

fn parse_span(name: &str) -> Option<(u64, u64)> {
    let stem = name.strip_suffix(".seg.zst").or_else(|| name.strip_suffix(".txt.zst"))?;
    let (a, b) = stem.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

// ---------- reading it back ----------

/// Where a live pane's newest (not yet archived) generation is.
#[derive(Clone, Debug)]
pub struct Live {
    pub uid: String,
    pub id: u32,
    pub gen: u32,
    pub panes: PathBuf,
    /// What `load` read.
    pub data: std::sync::OnceLock<std::sync::Arc<Vec<u8>>>,
}

impl Live {
    pub fn new(uid: String, id: u32, gen: u32, panes: PathBuf) -> Live {
        Live { uid, id, gen, panes, data: Default::default() }
    }

    /// Reads the journal now, and keeps it. Empty if it has ended since: then its text is on
    /// its way to the archive (see `Archiver::then`).
    pub fn load(&self) -> std::sync::Arc<Vec<u8>> {
        self.data.get_or_init(|| std::sync::Arc::new(self.read())).clone()
    }

    fn read(&self) -> Vec<u8> {
        let mut d = crate::crypt::open_records(&fs::read(crate::persist::key_path(&self.panes, self.id, self.gen)).unwrap_or_default());
        d.extend(crate::crypt::open_records(&fs::read(crate::persist::live_jnl_path(&self.panes, self.id, self.gen)).unwrap_or_default()));
        // Readers (search, time travel, replay) see the newest minute as the archive will.
        if crate::config::get().history.scrub_secrets {
            crate::scrub::scrub_records(&mut d);
        }
        d
    }
}

#[derive(Clone, Debug)]
pub enum Src {
    File(PathBuf),
    /// The live generation, read once: its files are replaced when the journal rolls
    /// over, so readers keep the copy they started with.
    Mem(std::sync::Arc<Vec<u8>>),
}

#[derive(Clone, Debug)]
pub struct Seg {
    pub start: u64,
    pub end: u64,
    pub src: Src,
}

impl Seg {
    pub fn bytes(&self) -> Vec<u8> {
        match &self.src {
            Src::File(p) => crate::crypt::read(p).ok().and_then(|d| zstd::decode_all(&d[..]).ok()).unwrap_or_default(),
            Src::Mem(d) => d.as_ref().clone(),
        }
    }
}

/// A pane's history, oldest first: its archived segments, then its live generation.
pub fn segments(home: &Path, uid: &str, live: Option<&Live>) -> Vec<Seg> {
    let mut v: Vec<Seg> = fs::read_dir(root(home).join(uid))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.ends_with(".seg.zst") {
                return None;
            }
            let (start, end) = parse_span(&n)?;
            Some(Seg { start, end, src: Src::File(e.path()) })
        })
        .collect();
    v.sort_by_key(|s| s.start);
    if let Some(l) = live {
        let d = l.load();
        let recs = records(&d);
        if recs.iter().any(|r| r.kind == REC_OUTPUT) {
            let (start, end) = (recs[0].ms, recs.last().unwrap().ms);
            // It may have reached the archive since it was read.
            if !v.iter().any(|s| s.start == start) {
                v.push(Seg { start, end, src: Src::Mem(d) });
                v.sort_by_key(|s| s.start);
            }
        }
    }
    v
}

/// Every pane with history (closed ones too), newest first.
pub fn all_meta(home: &Path) -> Vec<Meta> {
    let mut v: Vec<Meta> = fs::read_dir(root(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| crate::crypt::read(&e.path().join("meta.json")).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect();
    v.sort_by_key(|m: &Meta| std::cmp::Reverse(m.last));
    v
}

// ---------- time travel ----------

/// A replay of a pane's past. It shows the screen at any moment and steps between
/// "frames" (moments where output paused), like scrubbing a video.
pub struct Player {
    pub name: String,
    segs: Vec<Seg>,
    si: usize,
    data: Vec<u8>,
    recs: Vec<Rec>,
    /// How many of `recs` are applied to `term`.
    ri: usize,
    pub term: Term<VoidListener>,
    parser: Processor<StdSyncHandler>,
    pub at: u64,
    pub sel: Option<Sel>,
}

/// Output pausing this long ends a frame.
const FRAME_GAP_MS: u64 = 300;

impl Player {
    /// Opens a pane's history at its newest moment. `None` if it has none yet.
    pub fn open(home: &Path, uid: &str, live: Option<&Live>, name: String) -> Option<Player> {
        let segs = segments(home, uid, live);
        if segs.is_empty() {
            return None;
        }
        let mut p = Player {
            name,
            si: 0,
            segs,
            data: Vec::new(),
            recs: Vec::new(),
            ri: 0,
            term: new_term(80, 24, 10_000),
            parser: Processor::new(),
            at: 0,
            sel: None,
        };
        let last = p.segs.len() - 1;
        p.load(last);
        let n = p.recs.len();
        p.play_to(n);
        Some(p)
    }

    pub fn first(&self) -> u64 {
        self.segs.first().map(|s| s.start).unwrap_or(0)
    }

    pub fn last(&self) -> u64 {
        self.segs.last().map(|s| s.end).unwrap_or(0)
    }

    fn load(&mut self, si: usize) {
        self.si = si;
        self.data = self.segs[si].bytes();
        self.recs = records(&self.data);
        self.ri = 0;
        let (mut c, mut r) = (80, 24);
        if let Some(k) = self.recs.iter().find(|r| r.kind == REC_KEY || r.kind == REC_RESIZE) {
            if let Some(sz) = size_of(&self.data[k.start..k.start + k.len]) {
                (c, r) = sz;
            }
        }
        self.term = new_term(c, r, 10_000);
        self.parser = Processor::new();
        self.at = self.segs[si].start;
        self.sel = None;
    }

    fn play_to(&mut self, n: usize) {
        let n = n.min(self.recs.len());
        if n < self.ri {
            self.load(self.si);
        }
        while self.ri < n {
            let r = self.recs[self.ri];
            let d = &self.data[r.start..r.start + r.len];
            match r.kind {
                REC_KEY => {
                    if let Some((c, rr)) = size_of(d) {
                        self.term.resize(Sz { cols: c.max(2) as usize, rows: rr.max(1) as usize });
                    }
                    self.parser.advance(&mut self.term, &d[4.min(d.len())..]);
                }
                REC_RESIZE => {
                    if let Some((c, rr)) = size_of(d) {
                        self.term.resize(Sz { cols: c.max(2) as usize, rows: rr.max(1) as usize });
                    }
                }
                REC_OUTPUT => self.parser.advance(&mut self.term, d),
                _ => {}
            }
            self.at = r.ms;
            self.ri += 1;
        }
        if self.parser.sync_timeout().sync_timeout().is_some() {
            self.parser.stop_sync(&mut self.term);
        }
        self.term.scroll_display(Scroll::Bottom);
        self.sel = None;
    }

    /// Record counts at which a frame ends, in the loaded segment.
    fn frames(&self) -> Vec<usize> {
        let mut v = Vec::new();
        for (i, r) in self.recs.iter().enumerate() {
            if r.kind == REC_RESIZE {
                continue;
            }
            if self.recs.get(i + 1).is_none_or(|n| n.ms.saturating_sub(r.ms) >= FRAME_GAP_MS) {
                v.push(i + 1);
            }
        }
        v
    }

    /// The screen as it was at time `t` (unix ms).
    pub fn seek(&mut self, t: u64) {
        let si = self.segs.iter().rposition(|s| s.start <= t).unwrap_or(0);
        if si != self.si {
            self.load(si);
        }
        let n = self.recs.iter().take_while(|r| r.ms <= t).count().max(1);
        self.play_to(n);
    }

    /// The next moment output paused. Returns false at the newest moment.
    pub fn next(&mut self) -> bool {
        if let Some(&f) = self.frames().iter().find(|&&f| f > self.ri) {
            self.play_to(f);
            return true;
        }
        if self.si + 1 < self.segs.len() {
            self.load(self.si + 1);
            let f = self.frames().first().copied().unwrap_or(self.recs.len());
            self.play_to(f);
            return true;
        }
        false
    }

    /// The moment before. Returns false at the oldest moment.
    pub fn prev(&mut self) -> bool {
        if let Some(&f) = self.frames().iter().rev().find(|&&f| f < self.ri) {
            self.play_to(f);
            return true;
        }
        if self.si > 0 {
            self.load(self.si - 1);
            let f = self.frames().last().copied().unwrap_or(self.recs.len());
            self.play_to(f);
            return true;
        }
        false
    }

    pub fn scroll(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    /// Scrolls to the newest line containing `q` (on screen or in this replay's
    /// scrollback) and highlights it. False if it isn't there.
    pub fn reveal(&mut self, q: &str) -> bool {
        let grid = self.term.grid();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let screen = grid.screen_lines() as i32;
        for l in (top..=bottom).rev() {
            let (t, _) = row_text(&self.term, l);
            if let Some(col) = find_ci(&t, q) {
                let col = t[..col].chars().count() as u16;
                let len = q.chars().count() as u16;
                if l < 0 {
                    let off = (-l) as usize + (screen as usize / 2).min((-l) as usize);
                    self.term.scroll_display(Scroll::Bottom);
                    self.term.scroll_display(Scroll::Delta(off as i32));
                }
                self.sel = Some(Sel { a: (l, col), b: (l, col + len.saturating_sub(1)) });
                return true;
            }
        }
        false
    }

    pub fn screen_text(&self) -> String {
        let g = self.term.grid();
        let mut lines = lines_between(&self.term, 0, g.screen_lines() as i32 - 1);
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }

    pub fn screen_ansi(&self) -> Vec<u8> {
        crate::persist::serialize_screen(&self.term)
    }
}

/// The first line after `from` (towards older lines if `up`) that contains `q`:
/// (line, column, length in cells).
pub fn find_line<T: EventListener>(term: &Term<T>, q: &str, from: i32, up: bool) -> Option<(i32, u16, u16)> {
    let g = term.grid();
    let (top, bottom) = (g.topmost_line().0, g.bottommost_line().0);
    let mut l = from;
    loop {
        l = if up { l - 1 } else { l + 1 };
        if l < top || l > bottom {
            return None;
        }
        let (t, _) = row_text(term, l);
        if let Some(b) = find_ci(&t, q) {
            return Some((l, t[..b].chars().count() as u16, q.chars().count() as u16));
        }
    }
}

/// Scrolls so grid line `l` is on screen (centered if it wasn't).
pub fn show_line<T: EventListener>(term: &mut Term<T>, l: i32) {
    let g = term.grid();
    let screen = g.screen_lines() as i32;
    let off = g.display_offset() as i32;
    if l >= -off && l < screen - off {
        return;
    }
    let want = (screen / 2 - l).clamp(0, g.history_size() as i32);
    term.scroll_display(Scroll::Bottom);
    if want > 0 {
        term.scroll_display(Scroll::Delta(want));
    }
}

// ---------- search ----------

/// Smart case: a query with no capitals matches any case.
pub fn find_ci(hay: &str, q: &str) -> Option<usize> {
    if q.is_empty() {
        return None;
    }
    if q.chars().any(|c| c.is_uppercase()) {
        return hay.find(q);
    }
    let lower = hay.to_lowercase();
    // Lowercasing can change byte lengths for a few scripts; map back by chars.
    let i = lower.find(&q.to_lowercase())?;
    let nchars = lower[..i].chars().count();
    Some(hay.char_indices().nth(nchars).map(|(b, _)| b).unwrap_or(hay.len()))
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub uid: String,
    pub ms: u64,
    pub text: String,
}

/// Lines matching `q` in panes' history, newest first. `since` is unix ms (0 = all).
pub fn search(home: &Path, q: &str, only: Option<&str>, since: u64, live: &[Live], limit: usize) -> Vec<Hit> {
    let mut hits = Vec::new();
    let dirs: Vec<(String, PathBuf)> = fs::read_dir(root(home))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .filter(|(u, p)| p.is_dir() && only.is_none_or(|o| o == u))
        .collect();
    for (uid, dir) in dirs {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.ends_with(".txt.zst") || parse_span(&n).is_none_or(|(_, end)| end < since) {
                continue;
            }
            let Some(text) = crate::crypt::read(&e.path()).ok().and_then(|d| zstd::decode_all(&d[..]).ok()) else { continue };
            for line in String::from_utf8_lossy(&text).lines() {
                let Some((ms, t)) = line.split_once('\t') else { continue };
                let ms: u64 = ms.parse().unwrap_or(0);
                if ms >= since && find_ci(t, q).is_some() {
                    hits.push(Hit { uid: uid.clone(), ms, text: t.to_string() });
                }
            }
        }
    }
    for l in live.iter().filter(|l| only.is_none_or(|o| o == l.uid)) {
        for (ms, t) in extract_text(&l.load()) {
            if ms >= since && find_ci(&t, q).is_some() {
                hits.push(Hit { uid: l.uid.clone(), ms, text: t });
            }
        }
    }
    hits.sort_by(|a, b| b.ms.cmp(&a.ms));
    // The same line seen again and again (a prompt, a spinner) counts once per pane.
    let mut seen = HashSet::new();
    hits.retain(|h| seen.insert((h.uid.clone(), h.text.clone())));
    hits.truncate(limit);
    hits
}

// ---------- export ----------

/// Writes a pane's history between `from` and `to` (unix ms) as an asciinema v2 recording.
pub fn export_cast(home: &Path, uid: &str, live: Option<&Live>, from: u64, to: u64, out: &mut dyn Write) -> anyhow::Result<usize> {
    let mut player = Player::open(home, uid, live, String::new()).ok_or_else(|| anyhow::anyhow!("no history for this pane"))?;
    let from = from.max(player.first());
    player.seek(from);
    let t0 = player.at.max(from);
    let (cols, rows) = (player.term.grid().columns(), player.term.grid().screen_lines());
    writeln!(out, "{}", serde_json::json!({"version": 2, "width": cols, "height": rows, "timestamp": t0 / 1000, "env": {"TERM": "xterm-256color"}}))?;
    let ev = |out: &mut dyn Write, ms: u64, kind: &str, s: &str| -> std::io::Result<()> {
        writeln!(out, "[{:.3}, \"{kind}\", {}]", ms.saturating_sub(t0) as f64 / 1000.0, serde_json::to_string(s).unwrap())
    };
    ev(out, t0, "o", &String::from_utf8_lossy(&player.screen_ansi()))?;
    let mut events = 1;
    let mut carry: Vec<u8> = Vec::new();
    let mut si = player.si;
    let mut ri = player.ri;
    let mut data = std::mem::take(&mut player.data);
    let mut recs = std::mem::take(&mut player.recs);
    loop {
        while ri < recs.len() {
            let r = recs[ri];
            ri += 1;
            if r.ms > to {
                return Ok(events);
            }
            let d = &data[r.start..r.start + r.len];
            match r.kind {
                REC_OUTPUT => {
                    carry.extend_from_slice(d);
                    let s = take_utf8(&mut carry);
                    if !s.is_empty() {
                        ev(out, r.ms, "o", &s)?;
                        events += 1;
                    }
                }
                REC_RESIZE => {
                    if let Some((c, rr)) = size_of(d) {
                        ev(out, r.ms, "r", &format!("{c}x{rr}"))?;
                        events += 1;
                    }
                }
                _ => {}
            }
        }
        si += 1;
        if si >= player.segs.len() {
            return Ok(events);
        }
        data = player.segs[si].bytes();
        recs = records(&data);
        ri = 0;
    }
}

/// Takes the complete UTF-8 text from the front of `buf`, leaving a character cut in half
/// at the end for next time.
fn take_utf8(buf: &mut Vec<u8>) -> String {
    let mut s = String::new();
    let mut i = 0;
    while i < buf.len() {
        match std::str::from_utf8(&buf[i..]) {
            Ok(t) => {
                s.push_str(t);
                i = buf.len();
            }
            Err(e) => {
                let ok = e.valid_up_to();
                s.push_str(std::str::from_utf8(&buf[i..i + ok]).unwrap());
                i += ok;
                match e.error_len() {
                    Some(n) => {
                        s.push('\u{fffd}');
                        i += n;
                    }
                    None => break,
                }
            }
        }
    }
    buf.drain(..i);
    s
}

/// Parses "14:02", "14:02:31", "2026-12-21 14:02", "-5m", "2h" (ago), "today" into unix ms
/// (local time).
pub fn parse_when(s: &str, now: u64) -> Option<u64> {
    let s = s.trim();
    if s == "today" {
        return Some(local_midnight(now));
    }
    if s == "now" {
        return Some(now);
    }
    let ago = s.strip_prefix('-').unwrap_or(s);
    if let Some(unit) = ago.chars().last().filter(|c| "smhd".contains(*c)) {
        if let Ok(n) = ago[..ago.len() - 1].parse::<u64>() {
            let mult = match unit {
                's' => 1_000,
                'm' => 60_000,
                'h' => 3_600_000,
                _ => 86_400_000,
            };
            return Some(now.saturating_sub(n * mult));
        }
    }
    let (date, time) = match s.split_once(' ') {
        Some((d, t)) => (Some(d), t),
        None if s.contains('-') && !s.contains(':') => (Some(s), "00:00"),
        None => (None, s),
    };
    let mut tp = time.split(':').map(|x| x.parse::<u64>());
    let h = tp.next()?.ok()?;
    let m = tp.next().unwrap_or(Ok(0)).ok()?;
    let sec = tp.next().unwrap_or(Ok(0)).ok()?;
    let day0 = match date {
        Some(d) => {
            let mut dp = d.split('-').map(|x| x.parse::<i64>());
            let (y, mo, da) = (dp.next()?.ok()?, dp.next()?.ok()?, dp.next()?.ok()?);
            local_ms(y, mo as u32, da as u32)?
        }
        None => local_midnight(now),
    };
    Some(day0 + (h * 3600 + m * 60 + sec) * 1000)
}

fn local_midnight(now: u64) -> u64 {
    unsafe {
        let t = (now / 1000) as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        (libc::mktime(&mut tm) as u64) * 1000
    }
}

fn local_ms(y: i64, mo: u32, d: u32) -> Option<u64> {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = (y - 1900) as i32;
        tm.tm_mon = mo as i32 - 1;
        tm.tm_mday = d as i32;
        tm.tm_isdst = -1;
        let t = libc::mktime(&mut tm);
        (t >= 0).then_some(t as u64 * 1000)
    }
}

/// "14:02:31" for today, "Dec 20 14:02" otherwise (local time).
pub fn fmt_when(ms: u64, now: u64) -> String {
    unsafe {
        let t = (ms / 1000) as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        if ms >= local_midnight(now) {
            format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
        } else {
            const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            format!("{} {} {:02}:{:02}", M[tm.tm_mon.clamp(0, 11) as usize], tm.tm_mday, tm.tm_hour, tm.tm_min)
        }
    }
}

/// "3m12s ago" style.
pub fn fmt_ago(ms: u64, now: u64) -> String {
    let s = now.saturating_sub(ms) / 1000;
    match s {
        0..=59 => format!("{s}s ago"),
        60..=3599 => format!("{}m{:02}s ago", s / 60, s % 60),
        3600..=86_399 => format!("{}h{:02}m ago", s / 3600, (s % 3600) / 60),
        _ => format!("{}d ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::record;

    fn seg(parts: &[(u8, u64, &[u8])]) -> Vec<u8> {
        parts.iter().flat_map(|(k, ms, d)| record(*k, *ms, d)).collect()
    }

    #[test]
    fn index_catches_scrolled_and_redrawn_text() {
        let mut key = vec![0, 20, 0, 3];
        key.extend_from_slice(b"\x1b[H\x1b[2Jold screen\r\n");
        let lines: Vec<u8> = (1..=6).flat_map(|i| format!("line {i}\r\n").into_bytes()).collect();
        let data = seg(&[
            (REC_KEY, 1000, &key),
            (REC_OUTPUT, 2000, &lines),
            // A full-screen redraw after a pause: never scrolls, still indexed.
            (REC_OUTPUT, 5000, b"\x1b[H\x1b[2Jdatabase migration"),
        ]);
        let t = extract_text(&data);
        let texts: Vec<&str> = t.iter().map(|x| x.1.as_str()).collect();
        assert!(texts.contains(&"line 1") && texts.contains(&"line 6"), "{texts:?}");
        assert!(t.iter().any(|(ms, l)| l == "database migration" && *ms == 5000), "{t:?}");
        assert!(!texts.contains(&"old screen"), "keyframe text is not indexed twice");
    }

    #[test]
    fn a_reader_finds_text_that_is_moving_to_the_archive() {
        let home = std::env::temp_dir().join(format!("keeptty-settle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let panes = home.join("panes");
        fs::create_dir_all(&panes).unwrap();
        let now = crate::persist::now_ms();
        let mut size = vec![0, 80, 0, 24];
        size.extend_from_slice(b"\x1b[H\x1b[2J");
        let key = seg(&[(REC_KEY, now - 1000, &size)]);
        let jnl = seg(&[(REC_OUTPUT, now, b"moving-marker\r\n")]);
        let (kf, jf) = (crate::persist::key_path(&panes, 7, 0), crate::persist::live_jnl_path(&panes, 7, 0));
        fs::write(&kf, &key).unwrap();
        fs::write(&jf, &jnl).unwrap();
        let live = || Live::new("7-1".into(), 7, 0, panes.clone());
        let (early, late) = (live(), live());
        early.load();
        // The journal ends: its files go, and its text is handed to an archive that is behind.
        let mut a = Archiver::start(home.clone());
        a.then(|| std::thread::sleep(Duration::from_millis(150)));
        a.save(Meta { uid: "7-1".into(), id: 7, ..Default::default() }, Finished { key, jnl });
        fs::remove_file(&kf).unwrap();
        fs::remove_file(&jf).unwrap();
        late.load();
        a.settle(Duration::from_secs(10));
        for l in [early, late] {
            assert_eq!(search(&home, "moving-marker", None, 0, std::slice::from_ref(&l), 10).len(), 1);
            assert_eq!(segments(&home, "7-1", Some(&l)).len(), 1, "not twice");
        }
        a.finish();
        a.settle(Duration::from_secs(10)); // answers at once, there is nothing to wait for
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn prune_keeps_days_and_size() {
        let home = std::env::temp_dir().join(format!("keeptty-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let now = crate::persist::now_ms();
        let old = now - 40 * 86_400_000;
        let (a, b) = (root(&home).join("1-1"), root(&home).join("2-2"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        // Pane 1 (closed): one segment from 40 days ago only. Pane 2: two recent ones.
        fs::write(a.join(format!("{old:013}-{:013}.seg.zst", old + 1000)), vec![0u8; 100]).unwrap();
        fs::write(a.join("meta.json"), serde_json::to_vec(&Meta { uid: "1-1".into(), closed: true, ..Default::default() }).unwrap()).unwrap();
        let (n1, n2) = (now - 7_200_000, now - 3_600_000);
        fs::write(b.join(format!("{n1:013}-{:013}.seg.zst", n1 + 1000)), vec![0u8; 600]).unwrap();
        fs::write(b.join(format!("{n2:013}-{:013}.seg.zst", n2 + 1000)), vec![0u8; 600]).unwrap();
        prune(&home, 30, 1000);
        assert!(!a.exists(), "a closed pane with nothing left is removed");
        let left: Vec<String> = fs::read_dir(&b).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert_eq!(left.len(), 1, "over the size limit, the oldest goes first: {left:?}");
        assert!(left[0].starts_with(&format!("{n2:013}")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn utf8_carry_and_times() {
        let mut b = "héllo".as_bytes().to_vec();
        b.extend_from_slice(&"✓".as_bytes()[..2]);
        assert_eq!(take_utf8(&mut b), "héllo");
        assert_eq!(b.len(), 2);
        b.extend_from_slice(&"✓".as_bytes()[2..]);
        assert_eq!(take_utf8(&mut b), "✓");
        let now = 1_797_921_304_014;
        assert_eq!(parse_when("-5m", now), Some(now - 300_000));
        assert_eq!(parse_when("2h", now), Some(now - 7_200_000));
        let t = parse_when("14:02:31", now).unwrap();
        assert_eq!(fmt_when(t, t + 1000), "14:02:31");
        assert_eq!(find_ci("Database Migration", "migration"), Some(9));
        assert_eq!(find_ci("Database migration", "Migration"), None);
    }
}
