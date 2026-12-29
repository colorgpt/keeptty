//! Never losing history: every byte a pane prints is appended to a journal on disk as it
//! arrives, and pushed to the disk (fsync) once a second. A crash or power cut loses at most
//! about a second. Every so often the pane's whole screen and scrollback are written as a
//! compressed checkpoint, and a fresh journal starts.
//!
//! Files, per pane, in `panes/`:
//! - `<id>-<gen>.ckpt.zst`: a checkpoint (zstd-compressed ANSI text that redraws the pane);
//! - `<id>-<gen>.jnl`: everything printed since that checkpoint, as records of
//!   `[kind u8][unix ms u64][len u32][data]`. Kind 1 is output, kind 2 is a resize.
//!
//! - `<id>-<gen>.key`: a keyframe: one record (kind 3) holding the visible screen when that
//!   generation began, so the generation can be replayed on its own (time travel).
//!
//! Restoring = draw the newest checkpoint, then replay its journal. A checkpoint is written
//! to a temp file and renamed, so a half-written one is never used.
//!
//! When a generation ends (a checkpoint, or the pane closing), its keyframe and journal are
//! handed to the history archive (`history.rs`) instead of being thrown away.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Term, TermMode};
use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::layout::Node;
use crate::pane::{Ev, Pane};
use crate::render::{cell_of, push_char, write_sgr, RC};

pub const REC_OUTPUT: u8 = 1;
pub const REC_RESIZE: u8 = 2;
/// A keyframe: `[cols u16][rows u16]` then ANSI text that draws the visible screen.
pub const REC_KEY: u8 = 3;
/// Write a checkpoint once the journal passes this size...
pub const CKPT_BYTES: u64 = 4 << 20;
/// ...or once a minute when anything at all was printed.
pub const CKPT_SECS: u64 = 60;

/// `KEEPTTY_CHECKPOINT_SECS` shortens the interval (tests).
fn ckpt_secs() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("KEEPTTY_CHECKPOINT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(CKPT_SECS))
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub struct Journal {
    dir: PathBuf,
    id: u32,
    pub gen: u32,
    file: File,
    pub bytes: u64,
    pub unsynced: bool,
    pub last_ckpt: Instant,
    pub total: u64,
}

fn jnl_path(dir: &Path, id: u32, gen: u32) -> PathBuf {
    dir.join(format!("{id}-{gen}.jnl"))
}

fn ckpt_path(dir: &Path, id: u32, gen: u32) -> PathBuf {
    dir.join(format!("{id}-{gen}.ckpt.zst"))
}

pub fn key_path(dir: &Path, id: u32, gen: u32) -> PathBuf {
    dir.join(format!("{id}-{gen}.key"))
}

pub fn live_jnl_path(dir: &Path, id: u32, gen: u32) -> PathBuf {
    jnl_path(dir, id, gen)
}

/// One record in the journal's format.
pub fn record(kind: u8, ms: u64, data: &[u8]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(data.len() + 13);
    rec.push(kind);
    rec.extend_from_slice(&ms.to_be_bytes());
    rec.extend_from_slice(&(data.len() as u32).to_be_bytes());
    rec.extend_from_slice(data);
    rec
}

/// A keyframe record: the visible screen of `term` right now.
pub fn key_record(term: &Term<Ev>) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&(term.grid().columns() as u16).to_be_bytes());
    d.extend_from_slice(&(term.grid().screen_lines() as u16).to_be_bytes());
    d.extend_from_slice(&serialize_screen(term));
    record(REC_KEY, now_ms(), &d)
}

/// A generation that just ended: its keyframe and every record printed during it.
pub struct Finished {
    pub key: Vec<u8>,
    pub jnl: Vec<u8>,
}

impl Journal {
    pub fn open(dir: &Path, id: u32, gen: u32) -> std::io::Result<Journal> {
        fs::create_dir_all(dir)?;
        let file = OpenOptions::new().create(true).append(true).open(jnl_path(dir, id, gen))?;
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Journal { dir: dir.into(), id, gen, file, bytes, unsynced: false, last_ckpt: Instant::now(), total: 0 })
    }

    fn record(&mut self, kind: u8, data: &[u8]) {
        let rec = crate::crypt::seal_record(record(kind, now_ms(), data));
        // One write per chunk: once it returns, the bytes survive the daemon being killed.
        if self.file.write_all(&rec).is_ok() {
            self.bytes += rec.len() as u64;
            self.total += rec.len() as u64;
            self.unsynced = true;
        }
    }

    pub fn output(&mut self, data: &[u8]) {
        self.record(REC_OUTPUT, data);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let mut d = [0u8; 4];
        d[..2].copy_from_slice(&cols.to_be_bytes());
        d[2..].copy_from_slice(&rows.to_be_bytes());
        self.record(REC_RESIZE, &d);
    }

    /// Pushes written bytes to the disk itself, so they survive a power cut too.
    pub fn sync(&mut self) {
        if self.unsynced {
            let _ = self.file.sync_data();
            self.unsynced = false;
        }
    }

    pub fn wants_checkpoint(&self) -> bool {
        self.bytes >= CKPT_BYTES || (self.bytes > 0 && self.last_ckpt.elapsed().as_secs() >= ckpt_secs())
    }

    /// Saves the screen as this generation's keyframe (a new pane, or a new generation).
    pub fn write_key(&self, term: &Term<Ev>) {
        let _ = write_atomic(&key_path(&self.dir, self.id, self.gen), &crate::crypt::seal_record(key_record(term)));
    }

    /// This generation's keyframe and journal so far (for the archive, or a live search).
    pub fn current(&mut self) -> Finished {
        self.sync();
        Finished {
            key: crate::crypt::open_records(&fs::read(key_path(&self.dir, self.id, self.gen)).unwrap_or_default()),
            jnl: crate::crypt::open_records(&fs::read(jnl_path(&self.dir, self.id, self.gen)).unwrap_or_default()),
        }
    }

    /// Writes a checkpoint of `term` as the next generation and starts its empty journal.
    /// Returns the generation that ended, for the history archive.
    pub fn checkpoint(&mut self, term: &Term<Ev>) -> Result<Option<Finished>> {
        let gen = self.gen + 1;
        let data = serialize(term);
        let packed = crate::crypt::seal(&zstd::encode_all(&data[..], 3)?);
        let path = ckpt_path(&self.dir, self.id, gen);
        let tmp = path.with_extension("tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&packed)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        let ended = self.current();
        let file = OpenOptions::new().create(true).append(true).open(jnl_path(&self.dir, self.id, gen))?;
        let old = self.gen;
        self.file = file;
        self.gen = gen;
        self.bytes = 0;
        self.unsynced = false;
        self.last_ckpt = Instant::now();
        self.write_key(term);
        for g in 0..=old {
            let _ = fs::remove_file(ckpt_path(&self.dir, self.id, g));
            let _ = fs::remove_file(jnl_path(&self.dir, self.id, g));
            let _ = fs::remove_file(key_path(&self.dir, self.id, g));
        }
        Ok(if ended.jnl.is_empty() { None } else { Some(ended) })
    }
}

/// Deletes every history file of a pane (when the pane is closed for good).
pub fn remove_pane_files(dir: &Path, id: u32) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let prefix = format!("{id}-");
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with(&prefix) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Finds the newest generation that has a complete checkpoint (or gen 0's journal).
pub fn latest_gen(dir: &Path, id: u32) -> Option<u32> {
    let rd = fs::read_dir(dir).ok()?;
    let prefix = format!("{id}-");
    let mut best: Option<u32> = None;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        let Some(rest) = n.strip_prefix(&prefix) else { continue };
        let gen = if let Some(g) = rest.strip_suffix(".ckpt.zst") {
            g.parse::<u32>().ok()
        } else if let Some(g) = rest.strip_suffix(".jnl") {
            g.parse::<u32>().ok().filter(|&g| g == 0)
        } else {
            None
        };
        if let Some(g) = gen {
            best = Some(best.map_or(g, |b: u32| b.max(g)));
        }
    }
    best
}

/// Redraws a pane's saved history into its terminal. Returns the generation used and the
/// number of bytes replayed.
pub fn replay(pane: &mut Pane, dir: &Path) -> (u32, u64) {
    let Some(gen) = latest_gen(dir, pane.id) else { return (0, 0) };
    let mut total = 0u64;
    if gen > 0 {
        if let Ok(d) = crate::crypt::read(&ckpt_path(dir, pane.id, gen)) {
            if let Ok(data) = zstd::decode_all(&d[..]) {
                total += data.len() as u64;
                pane.feed_quiet(&data);
            }
        }
    }
    let mut raw = Vec::new();
    if File::open(jnl_path(dir, pane.id, gen)).and_then(|mut f| f.read_to_end(&mut raw)).is_ok() {
        let buf = crate::crypt::open_records(&raw);
        let mut i = 0;
        // A record cut short by a crash is simply where the replay stops.
        while i + 13 <= buf.len() {
            let kind = buf[i];
            let len = u32::from_be_bytes([buf[i + 9], buf[i + 10], buf[i + 11], buf[i + 12]]) as usize;
            let start = i + 13;
            if start + len > buf.len() {
                break;
            }
            let data = &buf[start..start + len];
            match kind {
                REC_OUTPUT => {
                    pane.feed_quiet(data);
                    total += len as u64;
                }
                REC_RESIZE if len == 4 => {
                    let cols = u16::from_be_bytes([data[0], data[1]]);
                    let rows = u16::from_be_bytes([data[2], data[3]]);
                    pane.resize(cols, rows);
                }
                _ => {}
            }
            i = start + len;
        }
    }
    (gen, total)
}

/// Escape codes that put a terminal into the modes a program set (cursor keys, mouse,
/// bracketed paste, focus events, kitty keyboard flags, cursor shown...). Used to carry a
/// running program across `keeptty upgrade`, and to hand a pane to your terminal
/// (`keeptty attach -p`).
pub fn mode_seq(bits: u32) -> Vec<u8> {
    let m = TermMode::from_bits_truncate(bits);
    let mut s = String::new();
    let mut set = |n: &str, on: bool| s.push_str(&format!("\x1b[?{n}{}", if on { 'h' } else { 'l' }));
    set("1", m.contains(TermMode::APP_CURSOR));
    set("1000", m.contains(TermMode::MOUSE_REPORT_CLICK));
    set("1002", m.contains(TermMode::MOUSE_DRAG));
    set("1003", m.contains(TermMode::MOUSE_MOTION));
    set("1006", m.contains(TermMode::SGR_MOUSE));
    set("1005", m.contains(TermMode::UTF8_MOUSE));
    set("2004", m.contains(TermMode::BRACKETED_PASTE));
    set("1004", m.contains(TermMode::FOCUS_IN_OUT));
    set("1007", m.contains(TermMode::ALTERNATE_SCROLL));
    set("7", m.contains(TermMode::LINE_WRAP));
    set("25", m.contains(TermMode::SHOW_CURSOR));
    if m.contains(TermMode::APP_KEYPAD) {
        s.push_str("\x1b=");
    }
    if m.contains(TermMode::INSERT) {
        s.push_str("\x1b[4h");
    }
    let kitty = (bits >> 18) & 0x1f;
    if kitty != 0 {
        s.push_str(&format!("\x1b[>{kitty}u"));
    }
    s.into_bytes()
}

/// ANSI text that redraws `term`'s scrollback and screen into a fresh terminal of the
/// same size, with colors, and puts the cursor back.
pub fn serialize(term: &Term<Ev>) -> Vec<u8> {
    serialize_lines(term, term.grid().topmost_line().0)
}

/// Like `serialize`, but only the visible screen (a keyframe for time travel).
pub fn serialize_screen<T: alacritty_terminal::event::EventListener>(term: &Term<T>) -> Vec<u8> {
    serialize_lines(term, 0)
}

fn serialize_lines<T: alacritty_terminal::event::EventListener>(term: &Term<T>, top: i32) -> Vec<u8> {
    use std::io::Write as _;
    let grid = term.grid();
    let cols = grid.columns();
    let bottom = grid.bottommost_line().0;
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J");
    for l in top..=bottom {
        let row = &grid[Line(l)];
        let wraps = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        let cells: Vec<RC> = (0..cols).map(|x| cell_of(&row[Column(x)])).collect();
        let end = if wraps { cols } else { cells.iter().rposition(|c| !c.is_blank()).map_or(0, |p| p + 1) };
        let mut style: Option<&RC> = None;
        for c in &cells[..end] {
            if c.w == 2 {
                continue;
            }
            if style.is_none_or(|s| s.fg != c.fg || s.bg != c.bg || s.at != c.at) {
                write_sgr(&mut out, c);
                style = Some(c);
            }
            push_char(&mut out, c);
        }
        out.extend_from_slice(b"\x1b[0m");
        if l != bottom && !wraps {
            out.extend_from_slice(b"\r\n");
        }
    }
    let cur = grid.cursor.point;
    let _ = write!(out, "\x1b[{};{}H", cur.line.0 + 1, cur.column.0 + 1);
    if !term.mode().contains(TermMode::SHOW_CURSOR) {
        out.extend_from_slice(b"\x1b[?25l");
    }
    out
}

// ---- state.json: sessions, windows, layouts, and what each pane was doing ----

#[derive(Serialize, Deserialize, Default)]
pub struct SavedState {
    pub version: u32,
    pub saved_at: u64,
    pub next_pane: u32,
    pub next_window: u32,
    pub sessions: Vec<SavedSession>,
    pub panes: BTreeMap<String, SavedPane>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedSession {
    pub name: String,
    pub active: usize,
    pub cols: u16,
    pub rows: u16,
    pub windows: Vec<SavedWindow>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedWindow {
    pub id: u32,
    pub name: Option<String>,
    pub layout: Node,
    pub active: u32,
    pub zoomed: bool,
    #[serde(default)]
    pub opts: std::collections::HashMap<String, String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct SavedPane {
    pub cols: u16,
    pub rows: u16,
    pub cwd: String,
    pub title: String,
    pub fg: Option<SavedFg>,
    pub resume: Option<crate::agent::Resume>,
    #[serde(default)]
    pub label: Option<String>,
    /// The pane's history id (folder in `history/`); pane numbers get reused, this doesn't.
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub opts: std::collections::HashMap<String, String>,
    /// Keyless rules (keys and extra allowed hosts); the relay token is made anew.
    #[serde(default)]
    pub keyless: Option<crate::keyless::PaneRule>,
    /// "Don't keep history for this pane" (`keeptty history off -t %3`).
    #[serde(default)]
    pub no_history: bool,
    /// MCP sharing (`keeptty share -t %3 [--write]`): None = not shared.
    #[serde(default)]
    pub share: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct SavedFg {
    pub name: String,
    pub args: String,
    pub agent: Option<String>,
    pub session_id: Option<String>,
    pub id_source: Option<String>,
    pub children: Vec<String>,
    pub state: Option<crate::agent::State>,
    /// The agent reported its state itself (Claude's hooks do). Not known before 0.3.3: "yes".
    #[serde(default = "yes")]
    pub explicit: bool,
    /// Where Claude's hooks said it saves this conversation.
    #[serde(default)]
    pub transcript: Option<PathBuf>,
}

fn yes() -> bool {
    true
}

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}
