//! Undo in the daemon: a copy of the project at every agent turn (`undo.rs` does the work, on
//! one background thread per project), and the `Ctrl-b u` screen to review a turn and put it
//! back.
//!
//! The copy before a turn starts when you send the prompt. If the agent wants to run its first
//! tool before that copy is done, its hook waits for it (at most 4 seconds), so the copy
//! really is from before. Agents without hooks are copied when they start and stop printing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use serde_json::{json, Value};

use crate::agent::State;
use crate::history::fmt_when;
use crate::input::Key;
use crate::persist::now_ms;
use crate::render::{Screen, A_BOLD, A_INV, C, RC};
use crate::server::{Msg, Server};
use crate::undo::{self, FileView, Pick, Report, Status, Store, TurnView, View, Who, BETWEEN, HOLD_MS};

pub enum Job {
    Prime,
    Begin(Who, u64),
    /// Pane uid and id, files its edit tools wrote, commands it left running, and whether its
    /// turns are guessed.
    End(String, u32, Vec<String>, Vec<String>, bool),
    /// Show the project's steps to a client; the flag asks for a fresh look after an undo.
    View(u32),
    Since(u32, u64),
    Diff(u32, u64, String, Option<HashSet<Vec<u8>>>),
    Undo(u32, u64, bool, Pick),
    Redo(u32),
}

pub enum Done {
    Begun(u32, Option<String>),
    Ended(u32, Box<TurnView>),
    View(u32, Result<View, String>),
    Since(u32, u64, Result<Vec<FileView>, String>),
    Diff(u32, String, Result<Vec<(char, String)>, String>),
    Did(u32, Result<Option<Report>, String>, bool),
}

/// What the daemon remembers about a pane's turns.
#[derive(Default)]
pub struct PaneUndo {
    root: Option<PathBuf>,
    cwd: String,
    /// A turn is running, and its "before" copy is done.
    pub open: bool,
    pub begun: bool,
    touched: Vec<String>,
    /// Commands it started in the background in this turn.
    left: Vec<String>,
    /// Claude's transcript, which says when you interrupted it (it runs no hook for that).
    pub transcript: Option<PathBuf>,
    /// You pressed Esc or Ctrl-C while it worked.
    interrupt: Option<(Instant, u64)>,
    prompt: String,
    /// You typed into the pane since the last turn started: the next one is a new request.
    pub typed: bool,
    synced: bool,
    /// Why undo is off for this pane.
    pub off: Option<String>,
    /// The last finished turn: step and files changed.
    pub last: Option<(u64, usize)>,
}

/// The files of one step (or of everything since it), with ticks.
struct Files {
    n: u64,
    since: bool,
    files: Vec<FileView>,
    ticks: Vec<bool>,
    sel: usize,
}

struct Text {
    title: String,
    lines: Vec<(char, String)>,
    top: usize,
}

/// The `Ctrl-b u` screen.
pub struct UndoBox {
    root: PathBuf,
    view: Option<View>,
    err: Option<String>,
    sel: usize,
    files: Option<Files>,
    text: Option<Text>,
    busy: bool,
    note: Option<String>,
}

impl UndoBox {
    pub fn json(&self) -> Value {
        json!({
            "busy": self.busy, "error": self.err, "sel": self.sel, "note": self.note,
            "turns": self.view.as_ref().map(|v| v.turns.len()),
            "mode": if self.text.is_some() { "text" } else if self.files.is_some() { "files" } else { "turns" },
            "ticked": self.files.as_ref().map(|f| f.ticks.iter().filter(|t| **t).count()),
        })
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// Jobs sent to the project threads and not finished yet.
static JOBS: AtomicUsize = AtomicUsize::new(0);

/// Counts its job as finished when dropped.
struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        JOBS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Before the daemon goes away (`keeptty upgrade`, `kill-server`): let copies and undos that
/// are running finish, but not forever.
pub fn settle(max: Duration) {
    let t0 = Instant::now();
    while JOBS.load(Ordering::SeqCst) > 0 && t0.elapsed() < max {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One project's thread. Its jobs run in order; each one holds the project's lock only while
/// it works, so `keeptty undo` in a shell gets its turn.
fn lane(home: PathBuf, root: PathBuf, rx: Receiver<Job>, tx: Sender<Msg>) {
    let mut enforced: Option<Instant> = None;
    let open = || Store::open(&home, &root).map_err(|e| format!("{e:#}"));
    let words = |e: anyhow::Error| format!("{e:#}");
    for job in rx.iter() {
        let _busy = Busy;
        let days = crate::config::get().undo.days;
        let done = match job {
            Job::Prime => {
                // A turn is waiting: its own copy does the same.
                if rx.is_empty() {
                    if let Err(e) = open().and_then(|mut s| s.prime().map_err(words)) {
                        eprintln!("[{}] undo: {}: {e}", now_ms(), root.display());
                    }
                }
                continue;
            }
            Job::Begin(who, asked) => {
                let r = open().and_then(|mut s| {
                    s.end_dead(|t| crate::undo_hook::alive(&home, t)).map_err(words)?;
                    s.begin(&who, asked).map_err(words)
                });
                if let Err(e) = &r {
                    eprintln!("[{}] undo: %{} in {}: {e}", now_ms(), who.pane, root.display());
                }
                Done::Begun(who.pane, r.err())
            }
            Job::End(uid, pane, touched, left, guess) => {
                let r = open().and_then(|mut s| {
                    let t = s.end_with(&uid, &touched, &left, guess).map_err(words)?;
                    s.tidy(days);
                    Ok(t)
                });
                if enforced.is_none_or(|t| t.elapsed().as_secs() > 600) {
                    enforced = Some(Instant::now());
                    undo::enforce(&home, crate::config::get().undo.max_mb << 20, days);
                }
                match r {
                    Ok(Some(t)) => Done::Ended(pane, Box::new(t)),
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("[{}] undo: %{pane} in {}: {e}", now_ms(), root.display());
                        continue;
                    }
                }
            }
            Job::View(c) => Done::View(c, open().and_then(|mut s| s.view(100).map_err(words))),
            Job::Since(c, n) => Done::Since(c, n, open().and_then(|mut s| s.since(n).map_err(words))),
            Job::Diff(c, n, title, only) => Done::Diff(c, title, open().and_then(|mut s| s.show(n, only.as_ref()).map_err(words))),
            Job::Undo(c, n, since, pick) => Done::Did(c, open().and_then(|mut s| s.undo(n, since, &pick).map(Some).map_err(words)), false),
            Job::Redo(c) => Done::Did(c, open().and_then(|mut s| s.redo(&Pick::default()).map_err(words)), true),
        };
        if tx.send(Msg::Undo(done)).is_err() {
            return;
        }
    }
}

/// Turns that were running when an earlier daemon died end now, or everything that happens
/// from here on would count as theirs.
pub fn close_stale(home: &Path, started: u64) {
    for m in undo::projects(home) {
        if let Ok(mut s) = Store::open(home, Path::new(&m.root)) {
            // (A Claude outside keeptty may well be at work.)
            let ours = |t: &undo::Turn| !crate::undo_hook::is_ours(t) || !crate::undo_hook::alive(home, t);
            let open: HashSet<String> = s.turns().into_iter().filter(|t| t.kind == "turn" && t.end.is_none() && t.start < started && ours(t)).map(|t| t.uid).collect();
            for uid in open {
                let _ = s.end(&uid, &[], false);
            }
        }
    }
}

/// A message to Claude, as undo shows it.
pub fn short_prompt(s: &str) -> String {
    // Claude goes on by itself when a background command finishes.
    let s = match s.trim_start().strip_prefix("<task-notification>") {
        Some(x) => x.split_once("<summary>").and_then(|x| x.1.split_once("</summary>")).map_or("a background command finished", |x| x.0),
        None => s,
    };
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(400).collect()
}

/// From a tool hook of Claude's: the file an edit tool writes, or the command it leaves running.
pub fn note_tool(data: &Value, touched: &mut Vec<String>, left: &mut Vec<String>) {
    let input = &data["tool_input"];
    if matches!(data["tool_name"].as_str(), Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit")) {
        if let Some(f) = input["file_path"].as_str().or(input["notebook_path"].as_str()) {
            if touched.len() < 5000 && !touched.iter().any(|t| t == f) {
                touched.push(f.to_string());
            }
        }
    } else if let Some(c) = input["command"].as_str().filter(|_| input["run_in_background"] == true && left.len() < 10) {
        left.push(c.split_whitespace().collect::<Vec<_>>().join(" "));
    }
}

/// Whether Claude's transcript says that you interrupted it, at `since` or later.
fn interrupted(transcript: &Path, since: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(transcript) else { return false };
    let len = f.metadata().map_or(0, |m| m.len());
    let mut tail = Vec::new();
    if f.seek(SeekFrom::Start(len.saturating_sub(64 << 10))).is_err() || f.take(64 << 10).read_to_end(&mut tail).is_err() {
        return false;
    }
    String::from_utf8_lossy(&tail).lines().rev().filter(|l| l.contains("[Request interrupted by user")).any(|l| {
        let v: Value = serde_json::from_str(l).unwrap_or(Value::Null);
        // Not a mention of it: the whole message starts with these words.
        let c = &v["message"]["content"];
        let said = c.as_str().or(c[0]["text"].as_str()).is_some_and(|t| t.starts_with("[Request interrupted by user"));
        said && v["type"] == "user" && v["timestamp"].as_str().and_then(crate::transcripts::iso_ms).is_some_and(|t| t >= since)
    })
}

impl PaneUndo {
    /// Something was typed into the pane.
    pub fn keys(&mut self, b: &[u8]) {
        self.typed = true;
        // Esc and Ctrl-C, also as terminals with the kitty keyboard protocol send them. And
        // Return or a number: that may be a "No" to a question, which stops Claude the same way.
        if matches!(b, b"\x1b" | b"\x03" | b"\x1b[27u" | b"\x1b[27;1u" | b"\x1b[99;5u" | b"\r" | [b'1'..=b'9']) {
            // Since the first such key of this turn: a later one must not hide what it did.
            let since = self.interrupt.map_or_else(now_ms, |x| x.1);
            self.interrupt = Some((Instant::now(), since));
        }
    }
}

/// "put 3 files back, removed 1, left 2 alone".
pub fn report_line(r: &Report) -> String {
    let files = |n: usize| format!("{n} file{}", if n == 1 { "" } else { "s" });
    let mut v = vec![];
    if !r.put_back.is_empty() {
        v.push(format!("put {} back", files(r.put_back.len())));
    }
    if !r.removed.is_empty() {
        v.push(format!("removed {} it had added", files(r.removed.len())));
    }
    if !r.left.is_empty() {
        v.push(format!("left {} alone", files(r.left.len())));
    }
    if !r.failed.is_empty() {
        v.push(format!("{} failed: {} ({})", files(r.failed.len()), r.failed[0].0, r.failed[0].1));
    }
    if v.is_empty() {
        return "nothing to put back".into();
    }
    v.join(", ")
}

impl Server {
    pub fn undo_job(&mut self, root: &Path, job: Job) {
        let (home, tx) = (self.p.home.clone(), self.tx.clone());
        let lane = self.undo_lanes.entry(root.to_path_buf()).or_insert_with(|| {
            let (jtx, jrx) = unbounded();
            let root = root.to_path_buf();
            std::thread::spawn(move || lane(home, root, jrx, tx));
            jtx
        });
        JOBS.fetch_add(1, Ordering::SeqCst);
        if lane.send(job).is_err() {
            JOBS.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The project a pane's agent works in, or why undo doesn't cover it.
    fn undo_root(&mut self, id: u32) -> Option<PathBuf> {
        let p = self.panes.get_mut(&id)?;
        if p.no_history || !crate::config::get().undo.keep {
            p.undo.off = Some(if p.no_history { "history is off for this pane, so undo is too" } else { "undo is off (undo.keep in your settings)" }.into());
            return None;
        }
        let cwd = p.agent.as_ref().map(|a| a.cwd.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| p.cwd.clone());
        if p.undo.cwd != cwd || p.undo.root.is_none() {
            p.undo.cwd = cwd.clone();
            match undo::root_of(Path::new(&cwd)) {
                Ok(r) => {
                    p.undo.root = Some(r);
                    p.undo.off = None;
                }
                Err(e) => {
                    p.undo.root = None;
                    p.undo.off = Some(e);
                }
            }
        }
        p.undo.root.clone()
    }

    fn undo_begin(&mut self, id: u32, fresh: bool) {
        let Some(root) = self.undo_root(id) else { return };
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(a) = p.agent.as_ref() else { return };
        let who = Who { uid: p.uid.clone(), pane: id, agent: a.kind.clone(), session: a.session_id.clone(), prompt: p.undo.prompt.clone(), fresh, guess: !a.explicit };
        p.undo.open = true;
        p.undo.begun = false;
        p.undo.typed = false;
        self.undo_job(&root, Job::Begin(who, now_ms()));
    }

    pub fn undo_end(&mut self, id: u32) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let touched = std::mem::take(&mut p.undo.touched);
        let left = std::mem::take(&mut p.undo.left);
        p.undo.open = false;
        p.undo.begun = false;
        p.undo.synced = true;
        let uid = p.uid.clone();
        let guess = p.agent.as_ref().is_some_and(|a| !a.explicit);
        if let Some(root) = p.undo.root.clone() {
            self.undo_job(&root, Job::End(uid, id, touched, left, guess));
        }
    }

    /// The open turn of a pane, for the daemon that takes over (`keeptty upgrade`): the files
    /// its edit tools wrote so far.
    pub fn undo_handoff(&self, id: u32) -> Option<Vec<String>> {
        self.panes.get(&id).filter(|p| p.undo.open).map(|p| p.undo.touched.clone())
    }

    /// Goes on with a turn an older daemon had open. Without this, the first key you type
    /// after an upgrade would look like a new request and split the turn in two.
    pub fn undo_adopt(&mut self, id: u32, open: Option<Vec<String>>) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        let working = p.agent.as_ref().is_some_and(|a| a.state == Some(State::Working));
        if open.is_some() || working {
            p.undo.touched = open.unwrap_or_default();
            self.undo_begin(id, false);
        }
    }

    /// Called whenever an agent's state may have changed.
    pub fn undo_state(&mut self, id: u32) {
        let Some(p) = self.panes.get(&id) else { return };
        let (open, synced, typed) = (p.undo.open, p.undo.synced, p.undo.typed);
        match p.agent.as_ref().map(|a| a.state) {
            Some(Some(State::Working)) if !open => self.undo_begin(id, typed),
            Some(Some(State::Done | State::Idle | State::Error)) if open => self.undo_end(id),
            Some(Some(State::Done | State::Idle)) if !synced => {
                // First seen (or taken over from an older daemon): end a turn that daemon
                // knew about, and copy the project now, so the first prompt is quick.
                if let Some(root) = self.undo_root(id) {
                    self.undo_end(id);
                    self.undo_job(&root, Job::Prime);
                }
            }
            None if open => self.undo_end(id),
            _ => {}
        }
    }

    /// Claude Code's hooks: the prompt, and the files its edit tools wrote.
    pub fn undo_hook(&mut self, id: u32, event: &str, data: &Value) {
        if let Some(p) = self.panes.get_mut(&id) {
            if let Some(t) = data["transcript_path"].as_str().map(PathBuf::from).filter(|t| p.undo.transcript.as_ref() != Some(t)) {
                p.undo.transcript = Some(t);
                self.dirty_state = true;
            }
            if matches!(event, "UserPromptSubmit" | "Stop") {
                p.undo.interrupt = None;
            }
        }
        match event {
            "UserPromptSubmit" => {
                if self.panes.get(&id).is_some_and(|p| p.undo.open) {
                    self.undo_end(id);
                }
                if let Some(p) = self.panes.get_mut(&id) {
                    p.undo.prompt = short_prompt(data["prompt"].as_str().unwrap_or(""));
                }
                self.undo_begin(id, true);
            }
            "PostToolUse" => {
                if let Some(p) = self.panes.get_mut(&id) {
                    note_tool(data, &mut p.undo.touched, &mut p.undo.left);
                }
            }
            _ => {}
        }
    }

    /// You interrupted Claude (Esc, Ctrl-C, or "No" to a question). It runs no hook then, so the turn would stay open
    /// and take in your own edits until your next prompt; its transcript says it stopped.
    pub fn undo_interrupts(&mut self) {
        let mut stopped = vec![];
        for p in self.panes.values_mut() {
            let Some((at, ms)) = p.undo.interrupt else { continue };
            let busy = p.agent.as_ref().is_some_and(|a| a.explicit && matches!(a.state, Some(State::Working | State::Blocked)));
            if !busy || at.elapsed() > Duration::from_secs(30) {
                p.undo.interrupt = None;
            } else if p.undo.transcript.as_ref().is_some_and(|t| interrupted(t, ms)) {
                p.undo.interrupt = None;
                stopped.push(p.id);
            }
        }
        for id in stopped {
            eprintln!("[{}] pane %{id}: interrupted", now_ms());
            if let Some(a) = self.panes.get_mut(&id).and_then(|p| p.agent.as_mut()) {
                let before = a.waiting();
                a.set_state(Some(State::Idle), None);
                self.agent_changed(id, before);
            }
        }
    }

    /// Should this hook wait? Its tool may only run once the "before" copy is done.
    pub fn undo_holds(&self, id: u32, event: &str) -> bool {
        event == "PreToolUse" && self.panes.get(&id).is_some_and(|p| p.undo.open && !p.undo.begun)
    }

    /// Lets waiting hooks go: the copy is done, the pane closed, or it took too long.
    pub fn undo_release(&mut self) {
        if self.undo_held.is_empty() {
            return;
        }
        let held = std::mem::take(&mut self.undo_held);
        for (cid, id, at) in held {
            if self.undo_holds(id, "PreToolUse") && (at.elapsed().as_millis() as u64) < HOLD_MS {
                self.undo_held.push((cid, id, at));
            } else if let Some(c) = self.clients.remove(&cid) {
                c.send_json(json!({ "op": "result", "code": 0, "out": "" }));
            }
        }
    }

    pub fn on_undo(&mut self, d: Done) {
        self.dirty_render = true;
        match d {
            Done::Begun(id, err) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.undo.begun = true;
                    p.undo.off = err;
                }
                self.undo_release();
            }
            Done::Ended(id, t) => {
                let Some(p) = self.panes.get_mut(&id) else { return };
                p.undo.last = Some((t.n, t.files.len()));
                let explicit = p.agent.as_ref().is_some_and(|a| a.explicit);
                let text = format!("{} changed {} · {} u to review or undo", t.agent, t.summary(), crate::config::prefix_name());
                let ids: Vec<u32> = self.clients.values().filter(|c| c.attached && c.undo.is_none()).map(|c| c.id).collect();
                for cid in ids {
                    let on_screen = self.clients.get(&cid).and_then(|c| self.sessions.iter().find(|s| s.name == c.session)).is_some_and(|s| s.windows[s.active].layout.contains(id));
                    if let Some(c) = self.clients.get_mut(&cid).filter(|_| explicit && on_screen) {
                        c.flash(text.clone());
                    }
                }
            }
            Done::View(cid, r) => {
                let Some(b) = self.clients.get_mut(&cid).and_then(|c| c.undo.as_mut()) else { return };
                b.busy = false;
                match r {
                    Ok(v) => {
                        if b.view.is_none() {
                            // Start on the newest turn: `u` out of habit must not undo your own edits.
                            b.sel = v.turns.iter().position(|t| t.kind != BETWEEN).unwrap_or(0);
                        }
                        b.sel = b.sel.min(v.turns.len().saturating_sub(1));
                        b.view = Some(v);
                    }
                    Err(e) => b.err = Some(e),
                }
            }
            Done::Since(cid, n, r) => {
                let Some(b) = self.clients.get_mut(&cid).and_then(|c| c.undo.as_mut()) else { return };
                b.busy = false;
                match r {
                    Ok(files) => {
                        let beside = b.view.as_ref().and_then(|v| v.turns.iter().find(|t| t.n > n && t.kind == BETWEEN && t.files.iter().any(|f| f.status == Status::Ready)));
                        b.note = beside.map(|t| format!("without what changed in between turns: that is step {}", t.n));
                        b.files = Some(Files { n, since: true, ticks: files.iter().map(|f| f.pick).collect(), files, sel: 0 });
                    }
                    Err(e) => b.note = Some(e),
                }
            }
            Done::Diff(cid, title, r) => {
                let Some(b) = self.clients.get_mut(&cid).and_then(|c| c.undo.as_mut()) else { return };
                b.busy = false;
                match r {
                    Ok(lines) => b.text = Some(Text { title, lines, top: 0 }),
                    Err(e) => b.note = Some(e),
                }
            }
            Done::Did(cid, r, redo) => {
                let Some(b) = self.clients.get_mut(&cid).and_then(|c| c.undo.as_mut()) else { return };
                b.note = Some(match r {
                    Ok(None) => "nothing to redo".into(),
                    Ok(Some(r)) if r.n == 0 => report_line(&r),
                    Ok(Some(r)) if redo => format!("redone: {}", report_line(&r)),
                    Ok(Some(r)) => format!("undone: {} · r puts it back · the agent doesn't know, so tell it", report_line(&r)),
                    Err(e) => e,
                });
                b.files = None;
                let root = b.root.clone();
                self.undo_job(&root, Job::View(cid));
            }
        }
    }

    // ---------- the Ctrl-b u screen ----------

    pub fn open_undo(&mut self, cid: u32, id: u32) {
        let root = self.undo_root(id);
        let off = self.panes.get(&id).and_then(|p| p.undo.off.clone());
        let Some(root) = root else {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.flash(off.unwrap_or_else(|| "undo isn't available here".into()));
            }
            return;
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.flash = None; // it would cover the keys
            c.undo = Some(UndoBox { root: root.clone(), view: None, err: None, sel: 0, files: None, text: None, busy: true, note: off });
        }
        self.undo_job(&root, Job::View(cid));
    }

    pub fn undo_key(&mut self, cid: u32, key: Key) {
        self.dirty_render = true;
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let page = (c.rows as usize).saturating_sub(6).max(1);
        let Some(b) = c.undo.as_mut() else { return };
        let step = |sel: usize, n: usize| match key {
            Key::Up | Key::Char('k') | Key::Ctrl('p') => Some(sel.saturating_sub(1)),
            Key::Down | Key::Char('j') | Key::Ctrl('n') => Some((sel + 1).min(n.saturating_sub(1))),
            Key::PgUp => Some(sel.saturating_sub(page)),
            Key::PgDn => Some((sel + page).min(n.saturating_sub(1))),
            Key::Home | Key::Char('g') => Some(0),
            Key::End | Key::Char('G') => Some(n.saturating_sub(1)),
            _ => None,
        };
        let back = matches!(key, Key::Esc | Key::Left | Key::Char('q') | Key::Char('h'));
        if key == Key::Ctrl('c') {
            c.undo = None;
            return;
        }
        if let Some(t) = b.text.as_mut() {
            if back {
                b.text = None;
            } else if let Some(s) = step(t.top, t.lines.len()) {
                t.top = s;
            }
            return;
        }
        if back && b.files.is_some() {
            b.files = None;
            return;
        }
        if matches!(key, Key::Esc | Key::Char('q')) {
            c.undo = None;
            return;
        }
        if b.busy {
            return;
        }
        let root = b.root.clone();
        let mut job = None;
        if let Some(f) = b.files.as_mut() {
            if let Some(s) = step(f.sel, f.files.len()) {
                f.sel = s;
                return;
            }
            let can = |f: &FileView| matches!(f.status, Status::Ready | Status::Later);
            match key {
                Key::Char(' ') | Key::Char('x') => {
                    match f.files.get(f.sel) {
                        Some(v) if can(v) => f.ticks[f.sel] = !f.ticks[f.sel],
                        Some(v) => b.note = Some(format!("{}: {}", v.path, if v.status == Status::Undone { "already as it was before" } else { &v.note })),
                        None => {}
                    }
                    f.sel = (f.sel + 1).min(f.files.len().saturating_sub(1));
                }
                Key::Char('a') => {
                    let on = !f.files.iter().zip(&f.ticks).all(|(v, t)| *t || !can(v));
                    f.ticks = f.files.iter().map(|v| on && can(v)).collect();
                }
                Key::Enter | Key::Right | Key::Char('d') | Key::Char('l') if !f.since => {
                    if let Some(v) = f.files.get(f.sel) {
                        job = Some(Job::Diff(cid, f.n, format!("step {} · {}", f.n, v.path), Some([v.raw.clone()].into())));
                    }
                }
                Key::Char('u') => {
                    let paths: HashSet<Vec<u8>> = f.files.iter().zip(&f.ticks).filter(|(_, t)| **t).map(|(v, _)| v.raw.clone()).collect();
                    if paths.is_empty() {
                        b.note = Some("no files ticked (Space ticks one, a all)".into());
                    } else {
                        job = Some(Job::Undo(cid, f.n, f.since, Pick { paths: Some(paths), all: true }));
                    }
                }
                _ => {}
            }
        } else {
            let turns = b.view.as_ref().map_or(&[][..], |v| &v.turns);
            if let Some(s) = step(b.sel, turns.len()) {
                b.sel = s;
                return;
            }
            let t = turns.get(b.sel);
            match (key, t) {
                (Key::Char('r'), _) => job = Some(Job::Redo(cid)),
                (Key::Enter | Key::Right | Key::Char(' ') | Key::Char('l'), Some(t)) => {
                    b.note = None;
                    b.files = Some(Files { n: t.n, since: false, ticks: t.files.iter().map(|f| f.pick).collect(), files: t.files.clone(), sel: 0 });
                }
                (Key::Char('d'), Some(t)) => job = Some(Job::Diff(cid, t.n, format!("step {} · {}", t.n, t.summary()), None)),
                (Key::Char('b'), Some(t)) => job = Some(Job::Since(cid, t.n)),
                (Key::Char('u'), Some(t)) if t.kind == BETWEEN && t.state() != "undone" => {
                    b.note = Some("these may be your own edits: press Enter to look at the files, then u".into());
                }
                (Key::Char('u'), Some(t)) => {
                    if t.files.iter().any(|f| f.pick) {
                        job = Some(Job::Undo(cid, t.n, false, Pick::default()));
                    } else {
                        b.note = Some(match t.state() {
                            "undone" => format!("step {} is already undone", t.n),
                            _ => "no file here is safe to put back by itself: press Enter and tick the ones you want".into(),
                        });
                    }
                }
                _ => {}
            }
        }
        if let Some(j) = job {
            b.busy = true;
            b.note = None;
            self.undo_job(&root, j);
        }
    }

    /// The status bar's keys while the screen is open.
    pub fn undo_help(b: &UndoBox) -> &'static str {
        if b.text.is_some() {
            " ↑↓ scroll · Esc back "
        } else if let Some(f) = &b.files {
            if f.since { " ↑↓ choose · Space tick · a all · u put these back · Esc back " } else { " ↑↓ choose · Space tick · a all · Enter what changed · u undo these · Esc back " }
        } else {
            " ↑↓ step · u undo it · Enter choose files · d what changed · b back to before it · r redo · Esc "
        }
    }

    pub fn draw_undo(&self, scr: &mut Screen, cid: u32) {
        let Some(c) = self.clients.get(&cid) else { return };
        let Some(b) = &c.undo else { return };
        let (w, h) = (c.cols, c.rows.saturating_sub(1));
        if w < 24 || h < 6 {
            return;
        }
        scr.frame(crate::layout::Rect { x: 0, y: 0, w, h }, C::I(6));
        let inner = w as usize - 4;
        let rows = h as usize - 2;
        let bar = |scr: &mut Screen, y: u16, on: bool| {
            if on {
                for x in 1..w - 1 {
                    scr.set(x, y, RC::styled(' ', C::D, C::D, A_INV));
                }
            }
        };
        let title = |scr: &mut Screen, s: &str| {
            scr.text(2, 0, &clip(s, inner), C::I(6), C::D, A_BOLD);
        };

        // The bottom line: what just happened, or what to know before undoing.
        let working = self.panes.values().find(|p| p.undo.root.as_ref() == Some(&b.root) && p.agent.as_ref().is_some_and(|a| a.state == Some(State::Working)));
        let warn = working.map(|p| format!("%{} is working in this folder right now", p.id));
        let turn = b.view.as_ref().and_then(|v| v.turns.get(b.sel));
        let foot = b.note.clone().or_else(|| turn.filter(|_| b.text.is_none()).and_then(|t| t.notes.first().cloned())).or(warn);
        if let Some(n) = &foot {
            scr.text(2, h - 1, &format!(" {} ", clip(n, inner.saturating_sub(2))), C::I(3), C::D, A_BOLD);
        }

        if let Some(t) = &b.text {
            title(scr, &format!(" {} ", t.title));
            let top = t.top.min(t.lines.len().saturating_sub(rows));
            for (i, (k, l)) in t.lines.iter().skip(top).take(rows).enumerate() {
                let (fg, at, pre) = match k {
                    '+' => (C::I(2), 0, "+ "),
                    '-' => (C::I(1), 0, "- "),
                    '@' => (C::I(6), A_BOLD, ""),
                    '~' => (C::I(8), 0, "  "),
                    _ => (C::D, 0, "  "),
                };
                let l: String = l.replace('\t', "    ").chars().filter(|c| !c.is_control()).collect();
                scr.text(2, 1 + i as u16, &clip(&format!("{pre}{l}"), inner), fg, C::D, at);
            }
            return;
        }

        let Some(v) = &b.view else {
            title(scr, " undo ");
            let s = b.err.clone().unwrap_or_else(|| "comparing the files with the saved copies…".into());
            scr.text(2, 2, &clip(&s, inner), if b.err.is_some() { C::I(1) } else { C::I(8) }, C::D, 0);
            return;
        };
        let place = crate::server::tilde(&v.root);

        if let Some(f) = &b.files {
            let n = f.ticks.iter().filter(|t| **t).count();
            let what = if f.since { format!("everything since step {}", f.n) } else { format!("step {}", f.n) };
            title(scr, &format!(" {what} in {place} · {n} of {} ticked ", f.files.len()));
            if f.files.is_empty() {
                scr.text(2, 2, "nothing is different from before it", C::I(8), C::D, 0);
            }
            let top = f.sel.saturating_sub(rows.saturating_sub(1));
            for (row, (i, x)) in f.files.iter().enumerate().skip(top).take(rows).enumerate() {
                let y = 1 + row as u16;
                bar(scr, y, i == f.sel);
                file_row(scr, y, x, Some(f.ticks[i]), i == f.sel, inner);
            }
            return;
        }

        title(scr, &format!(" undo · {place} · {} step{} ", v.turns.len(), if v.turns.len() == 1 { "" } else { "s" }));
        if v.turns.is_empty() {
            let mut y = 2;
            let mut lines = vec!["No agent has changed files here yet.".to_string(), String::new()];
            lines.push("keeptty copies this folder (encrypted) before and after every agent turn,".into());
            lines.push("so you can see what a turn changed and put it back.".into());
            for l in lines {
                scr.text(2, y, &clip(&l, inner), C::I(8), C::D, 0);
                y += 1;
            }
            return;
        }
        let list = v.turns.len().min((rows / 2).max(3)).min(rows);
        let now = now_ms();
        let top = b.sel.saturating_sub(list - 1);
        for (row, (i, t)) in v.turns.iter().enumerate().skip(top).take(list).enumerate() {
            let y = 1 + row as u16;
            let on = i == b.sel;
            let at = if on { A_INV } else { 0 };
            bar(scr, y, on);
            let state = t.state();
            let dim = state == "undone";
            let mut x = scr.text(2, y, &format!("{:>12}  ", fmt_when(t.start, now)), C::I(8), C::D, at);
            x = scr.text(x, y, &format!("{:<5}", format!("#{}", t.n)), C::I(8), C::D, at);
            x = scr.text(x, y, &format!("{:<13}", clip(&who(t), 12)), if t.kind == "turn" { C::I(4) } else { C::I(5) }, C::D, at);
            x = scr.text(x, y, &format!("{:<20}", clip(&t.summary(), 19)), if dim { C::I(8) } else { C::D }, C::D, at);
            let (a, d) = t.lines();
            if a + d > 0 {
                x = scr.text(x, y, &format!("+{a} "), C::I(2), C::D, at);
                x = scr.text(x, y, &format!("−{d} "), C::I(1), C::D, at);
            }
            if !state.is_empty() {
                x = scr.text(x, y, &format!("{state} "), C::I(3), C::D, at);
            }
            if t.end.is_none() && t.kind == "turn" {
                x = scr.text(x, y, "running ", C::I(3), C::D, at);
            }
            let room = (w - 1).saturating_sub(x + 2) as usize;
            scr.text(x + 1, y, &clip(&about(t), room), if dim { C::I(8) } else { C::D }, C::D, at);
        }
        // The chosen step's files.
        let y0 = 1 + list as u16;
        if y0 + 2 >= h {
            return;
        }
        for x in 1..w - 1 {
            scr.set(x, y0, RC::styled('─', C::I(8), C::D, 0));
        }
        if let Some(t) = turn {
            let room = (h - 2 - y0) as usize;
            let n = t.files.len();
            let shown = if n > room { room.saturating_sub(1) } else { n };
            for (i, f) in t.files.iter().take(shown).enumerate() {
                file_row(scr, y0 + 1 + i as u16, f, None, false, inner);
            }
            if n > shown {
                scr.text(2, y0 + 1 + shown as u16, &format!("… {} more (Enter shows all)", n - shown), C::I(8), C::D, 0);
            }
        }
    }

    pub fn undo_json(&self, id: u32) -> Value {
        self.panes.get(&id).map_or(Value::Null, |p| {
            json!({ "open": p.undo.open, "begun": p.undo.begun, "off": p.undo.off, "last": p.undo.last, "root": p.undo.root })
        })
    }
}

/// "claude %3", "undo of #4".
pub fn who(t: &TurnView) -> String {
    match t.kind.as_str() {
        "turn" => format!("{} {}", t.agent, undo::tag(t.pane, t.session.as_deref())),
        "save" => "saved point".into(),
        BETWEEN => "in between".into(),
        k => k.to_string(),
    }
}

/// What a step was about.
pub fn about(t: &TurnView) -> String {
    match t.kind.as_str() {
        "undo" | "redo" => match t.of.as_slice() {
            [n] => format!("of step {n}"),
            [a, .., b] => format!("of steps {a} to {b}"),
            [] => String::new(),
        },
        BETWEEN if t.prompt.is_empty() => "your edits?".into(),
        BETWEEN => format!("your edits, or `{}`?", t.prompt),
        _ if t.prompt.is_empty() => String::new(),
        _ => format!("“{}”", t.prompt),
    }
}

fn file_row(scr: &mut Screen, y: u16, f: &FileView, tick: Option<bool>, on: bool, inner: usize) {
    let at = if on { A_INV } else { 0 };
    let mut x = 2;
    let can = matches!(f.status, Status::Ready | Status::Later);
    if let Some(t) = tick {
        x = scr.text(x, y, if !can { "    " } else if t { "[x] " } else { "[ ] " }, C::I(6), C::D, at);
    }
    let (word, fg) = match f.change {
        'A' => ("added  ", C::I(2)),
        'D' => ("deleted", C::I(1)),
        'P' => ("mode   ", C::I(3)),
        _ => ("changed", C::I(3)),
    };
    x = scr.text(x, y, word, fg, C::D, at);
    let mut tail = String::new();
    if let Some((a, d)) = f.lines {
        tail = format!("  +{a} −{d}");
    }
    let note = if f.status == Status::Undone { "already undone" } else { f.note.as_str() };
    let room = (inner + 2).saturating_sub(x as usize + 2);
    let path = clip(&f.path, room.saturating_sub(tail.chars().count()).max(8));
    x = scr.text(x + 1, y, &path, if can { C::D } else { C::I(8) }, C::D, at);
    x = scr.text(x, y, &tail, C::I(8), C::D, at);
    if !note.is_empty() {
        let room = (inner + 2).saturating_sub(x as usize + 2);
        scr.text(x + 2, y, &clip(note, room), C::I(8), C::D, at);
    }
}

pub type Lanes = HashMap<PathBuf, Sender<Job>>;
