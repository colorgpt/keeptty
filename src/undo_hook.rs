//! Undo in Claude Code without keeptty around it: an add-on (a Claude Code plugin,
//! `claude-plugin/`) for any terminal. Its hooks run `keeptty undo hook <Event>`; there is no
//! server.
//!
//! - Your message starts a turn. A process in the background copies the project (`undo.rs`), so
//!   Claude can start at once. Its first tool that could change something waits for that copy,
//!   at most 4 seconds.
//! - `/keeptty:undo` and `/keeptty:redo` are answered by the hook, so they cost nothing and
//!   never reach Claude. Claude learns with your next message which files are different now.
//! - The copies are the ones `Ctrl-b u` and `keeptty undo` use, so all of them see every step.
//!   Inside keeptty the server records the turns, and the add-on only answers the commands.
//!
//! What a conversation is up to is in `undo-claude/<session>.json`. `asked` counts its messages;
//! `copied` and `ended` say up to which one the copy before, and the turn, are done.

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::persist::now_ms;
use crate::procinfo;
use crate::undo::{self, News, Status, Store, Turn, TurnView, Who, HOLD_MS};
use crate::undo_ui::{note_tool, short_prompt};

/// The uid of a turn recorded here is this and the conversation's id.
const OURS: &str = "cc-";
/// In the environment of what Claude runs: the conversation it belongs to. A Claude started by
/// another one's command is part of that one's turn.
const INSIDE: &str = "KEEPTTY_UNDO_IN";

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
struct Session {
    root: String,
    /// The Claude Code process, and when it started.
    pid: u32,
    started: u64,
    asked: u64,
    copied: u64,
    ended: u64,
    asked_ms: u64,
    /// The turn's step number, once `copied`.
    step: u64,
    touched: Vec<String>,
    left: Vec<String>,
    /// Someone else records this turn (keeptty's server, or the Claude around this one), or
    /// undo doesn't cover the folder.
    away: bool,
    /// Why undo doesn't work here, and whether that was said.
    off: String,
    said_off: bool,
    /// Undos up to here were told to Claude.
    told_ms: u64,
}

/// Work for the process in the background.
#[derive(Serialize, Deserialize, Default, Debug)]
#[serde(default)]
struct Job {
    session: String,
    root: String,
    /// A turn nobody ended (you sent the next message, or Claude was killed): where, its step,
    /// and what its tools wrote.
    open: Option<(String, u64, Vec<String>, Vec<String>)>,
    /// It ended just now. Otherwise it may have taken in your own edits.
    clean: bool,
    /// Copy for this message; `None`: only get ready for the next one.
    turn: Option<u64>,
    prompt: String,
    fresh: bool,
    asked_ms: u64,
}

fn dir(home: &Path) -> PathBuf {
    home.join("undo-claude")
}

fn uid(session: &str) -> String {
    format!("{OURS}{session}")
}

pub fn is_ours(t: &Turn) -> bool {
    t.uid.starts_with(OURS)
}

/// Is the agent of an open turn still there?
pub fn alive(home: &Path, t: &Turn) -> bool {
    match t.uid.strip_prefix(OURS) {
        Some(s) => {
            let s = read(home, s);
            s.pid > 0 && procinfo::one(s.pid).is_some_and(|p| p.start == s.started)
        }
        // A pane's: as long as keeptty's server runs, it looks after its own.
        None => fs::read_to_string(home.join("keepttyd.pid")).ok().and_then(|p| p.trim().parse().ok()).is_some_and(|p| procinfo::one(p).is_some()),
    }
}

// ---------- a conversation's file ----------

/// Session ids come from outside: only what can be a plain file name.
fn plain(session: &str) -> Option<&str> {
    (!session.is_empty() && session.len() <= 80 && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then_some(session)
}

fn read(home: &Path, session: &str) -> Session {
    plain(session).and_then(|s| fs::read(dir(home).join(format!("{s}.json"))).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn make_dir(home: &Path) -> io::Result<PathBuf> {
    let d = dir(home);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&d)?;
    Ok(d)
}

fn touch(p: &Path) -> io::Result<()> {
    OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p).and_then(|f| f.set_modified(std::time::SystemTime::now()))
}

/// Changes a conversation's file while no other hook does. Never open a `Store` in `f`: the
/// worker takes the two locks in the other order.
fn change<T>(home: &Path, session: &str, f: impl FnOnce(&mut Session) -> T) -> Result<T> {
    let name = plain(session).ok_or_else(|| anyhow!("no session id"))?;
    let d = make_dir(home)?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(d.join("lock"))?;
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    let mut s = read(home, session);
    let r = f(&mut s);
    let tmp = d.join(format!("{name}.tmp"));
    let mut t = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    t.write_all(&serde_json::to_vec(&s)?)?;
    fs::rename(&tmp, d.join(format!("{name}.json")))?;
    Ok(r)
}

/// The Claude Code process that runs this hook: the first one above it that isn't a shell.
fn claude() -> (u32, u64) {
    let mut pid = unsafe { libc::getppid() } as u32;
    for _ in 0..6 {
        let Some(p) = procinfo::one(pid) else { break };
        if !matches!(p.name.as_str(), "sh" | "bash" | "dash" | "zsh" | "ash" | "fish" | "ksh" | "busybox" | "hook.sh") {
            return (pid, p.start);
        }
        pid = p.ppid;
    }
    (0, 0)
}

/// The folder to copy: the git repository Claude is in, or else the folder it was started in.
fn root(data: &Value) -> Result<PathBuf, String> {
    let cwd = data["cwd"].as_str().map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    let here = undo::root_of(&cwd);
    if here.as_ref().is_ok_and(|r| r.join(".git").exists()) {
        return here;
    }
    // Without git, `cd src` must not make `src` a project of its own.
    let from = std::env::var_os("CLAUDE_PROJECT_DIR").filter(|d| !d.is_empty()).map(PathBuf::from);
    match from.and_then(|d| undo::root_of(&d).ok()) {
        Some(d) if fs::canonicalize(&cwd).unwrap_or(cwd).starts_with(&d) => Ok(d),
        _ => here,
    }
}

/// Does someone else record this turn?
fn recorded(home: &Path, session: &str, root: &Path) -> bool {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    // In a pane, keeptty's server does. (An editor started from a pane has these variables too.)
    let terminal = matches!(var("CLAUDE_CODE_ENTRYPOINT").as_str(), "" | "cli" | "sdk-cli");
    if terminal && !var("KEEPTTY_PANE").is_empty() && std::os::unix::net::UnixStream::connect(crate::paths::get().sock).is_ok() {
        return true;
    }
    // Or the Claude whose command started this one, if it is in the middle of a turn here.
    let around = var(INSIDE);
    if around.is_empty() || around == session {
        return false;
    }
    let s = read(home, &around);
    s.asked > s.ended && !s.away && Path::new(&s.root) == root && procinfo::one(s.pid).is_some_and(|p| p.start == s.started)
}

// ---------- the hooks ----------

/// `keeptty undo hook <Event>`. Always exits 0 and prints nothing but its answer, so it can
/// never get in Claude's way.
pub fn run(args: &[String]) -> Result<i32> {
    crate::crypt::no_new_item();
    let home = crate::paths::get().home;
    let event = args.first().map(String::as_str).unwrap_or("");
    if event == "check" {
        println!("keeptty {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if !crate::config::get().undo.keep {
        return Ok(0);
    }
    let mut input = String::new();
    let _ = io::stdin().take(32 << 20).read_to_string(&mut input);
    if event == "work" {
        let job: Job = serde_json::from_str(&input)?;
        work(&home, &job);
        return Ok(0);
    }
    let data: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let Some(session) = data["session_id"].as_str().and_then(plain) else { return Ok(0) };
    let r = match event {
        "SessionStart" => session_start(&home, session, &data),
        "UserPromptSubmit" => prompt(&home, session, &data),
        "PreToolUse" => tool(&home, session, &data).map(|_| None),
        "Stop" => stop(&home, session),
        "StopFailure" | "Interrupt" => stop(&home, session).map(|_| None),
        "SessionEnd" => session_end(&home, session).map(|_| None),
        _ => Ok(None),
    };
    match r {
        Ok(Some(out)) => println!("{out}"),
        Ok(None) => {}
        Err(e) => log(&home, &format!("{event}: {e:#}")),
    }
    Ok(0)
}

/// Hooks have nowhere to complain, so problems go to a small file.
fn log(home: &Path, what: &str) {
    let Ok(d) = make_dir(home) else { return };
    let path = d.join("log");
    let big = fs::metadata(&path).is_ok_and(|m| m.len() > 200 << 10);
    let f = OpenOptions::new().create(true).write(true).append(!big).truncate(big).mode(0o600).open(path);
    if let Ok(mut f) = f {
        let _ = writeln!(f, "[{}] {what}", now_ms());
    }
}

/// Does `job` in a process that outlives this hook and has none of its files open.
fn send(home: &Path, job: &Job) -> Result<()> {
    let mut c = Command::new(std::env::current_exe()?);
    c.args(["undo", "hook", "work"]).current_dir(home).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = c.spawn()?;
    child.stdin.take().context("no pipe")?.write_all(&serde_json::to_vec(job)?)?;
    Ok(())
}

fn session_start(home: &Path, session: &str, data: &Value) -> Result<Option<Value>> {
    // Not in the middle of a turn: Claude shortens its own conversation there.
    let new = data["source"] != "compact";
    let known = plain(session).is_some_and(|s| dir(home).join(format!("{s}.json")).exists());
    let root = root(data);
    let me = claude();
    let job = change(home, session, |s| {
        if !known {
            s.told_ms = now_ms();
        }
        (s.pid, s.started) = me;
        let mut job = Job { session: session.into(), ..Default::default() };
        if !new {
            return None;
        }
        // It was killed in the middle of a turn, and is back.
        if s.asked > s.ended {
            job.open = open_turn(s);
            s.ended = s.asked;
        }
        match &root {
            Ok(r) => {
                s.root = r.to_string_lossy().into_owned();
                s.off.clear();
            }
            Err(e) => s.off = e.clone(),
        }
        job.root = s.root.clone();
        (s.off.is_empty() || job.open.is_some()).then_some(job)
    })?;
    // What Claude's commands start belongs to this conversation's turns.
    if let Some(f) = std::env::var_os("CLAUDE_ENV_FILE").filter(|f| !f.is_empty()) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(f, "export {INSIDE}='{session}'");
        }
    }
    if let Some(j) = job.filter(|j| !j.root.is_empty() && !recorded(home, session, Path::new(&j.root))) {
        send(home, &j)?;
    }
    if let Err(e) = root.as_ref().map_err(|e| e.as_str()) {
        let first = change(home, session, |s| !std::mem::replace(&mut s.said_off, true))?;
        return Ok((new && first).then(|| json!({ "systemMessage": format!("keeptty: {e}") })));
    }
    let hello = make_dir(home)?.join("hello");
    if new && !hello.exists() && touch(&hello).is_ok() {
        return Ok(Some(json!({ "systemMessage": format!(
            "Undo is on. keeptty copies this folder (encrypted, on this computer) before and after every turn, and /keeptty:undo puts back what the last one changed, rm and scripts too. Kept {} days.",
            crate::config::get().undo.days
        ) })));
    }
    Ok(None)
}

/// The turn that is still open, for `Job::open`. Its step is known once it was copied; before
/// that, the worker that copies ends it.
fn open_turn(s: &mut Session) -> Option<(String, u64, Vec<String>, Vec<String>)> {
    let (t, l) = (std::mem::take(&mut s.touched), std::mem::take(&mut s.left));
    (s.copied >= s.asked && !s.away).then(|| (s.root.clone(), s.step, t, l))
}

/// A new turn. `fresh`: you asked for it.
fn begin(home: &Path, session: &str, data: &Value, fresh: bool) -> Result<bool> {
    let now = now_ms();
    let root = root(data);
    let me = claude();
    let away = root.as_ref().is_ok_and(|r| recorded(home, session, r));
    let prompt = if fresh { short_prompt(data["prompt"].as_str().unwrap_or("")) } else { String::new() };
    let job = change(home, session, |s| {
        // Another of Claude's tools asked for the same a moment ago.
        if !fresh && s.asked > s.ended {
            return None;
        }
        let open = if s.asked > s.ended { open_turn(s) } else { None };
        s.touched.clear();
        s.left.clear();
        (s.pid, s.started) = me;
        s.asked += 1;
        s.asked_ms = now;
        s.ended = s.asked - 1;
        s.off = root.as_ref().err().cloned().unwrap_or_default();
        s.away = away || !s.off.is_empty();
        if s.away {
            s.copied = s.asked;
        }
        if let Ok(r) = &root {
            s.root = r.to_string_lossy().into_owned();
        }
        let turn = (!s.away).then_some(s.asked);
        (turn.is_some() || open.is_some()).then(|| Job { session: session.into(), root: s.root.clone(), open, clean: false, turn, prompt, fresh, asked_ms: now })
    })?;
    match job {
        Some(j) => send(home, &j).map(|_| true),
        None => Ok(false),
    }
}

fn prompt(home: &Path, session: &str, data: &Value) -> Result<Option<Value>> {
    if let Some(cmd) = slash(data["prompt"].as_str().unwrap_or("")) {
        // Always an answer: without one, the command would go on to Claude.
        let text = answer(home, session, data, &cmd).unwrap_or_else(|e| format!("Undo didn't work: {e:#}"));
        return Ok(Some(json!({
            "decision": "block", "reason": text,
            "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "suppressOriginalPrompt": true },
        })));
    }
    begin(home, session, data, true)?;
    let s = read(home, session);
    if s.root.is_empty() {
        return Ok(None);
    }
    let news = undo::news_since(home, Path::new(&s.root), s.told_ms);
    let Some(last) = news.last().map(|n| n.ms) else { return Ok(None) };
    change(home, session, |s| s.told_ms = s.told_ms.max(last))?;
    Ok(Some(json!({ "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": tell(&news) } })))
}

/// What Claude has to know after an undo: files it remembers are different now.
fn tell(news: &[News]) -> String {
    let list = |v: &[String]| {
        let mut s = v.iter().take(40).cloned().collect::<Vec<_>>().join(", ");
        if v.len() > 40 {
            s.push_str(&format!(" and {} more", v.len() - 40));
        }
        s
    };
    let mut out = String::from("The user put files in this project back with keeptty (a tool that undoes a turn's file changes), so what you remember of them is out of date.");
    // Only the newest ones matter, and there is a limit to what a hook may add.
    for n in &news[news.len().saturating_sub(5)..] {
        let what = if n.kind == "redo" { "Redid (the undone changes are back)" } else { "Undid" };
        let of = if n.prompt.is_empty() { String::new() } else { format!(" the turn “{}”", n.prompt.chars().take(120).collect::<String>()) };
        out.push_str(&format!("\n- {what}{of}."));
        if !n.back.is_empty() {
            out.push_str(&format!(" Changed or restored on disk: {}.", list(&n.back)));
        }
        if !n.gone.is_empty() {
            out.push_str(&format!(" Removed: {}.", list(&n.gone)));
        }
    }
    out.push_str("\nRead these files again before you rely on them. Don't make the undone changes again unless the user asks for them.");
    out.chars().take(9000).collect()
}

/// A tool that may change something is about to run.
fn tool(home: &Path, session: &str, data: &Value) -> Result<()> {
    let s = read(home, session);
    if s.away && s.asked > s.ended {
        return Ok(());
    }
    if s.asked <= s.ended {
        // Claude goes on by itself: a hook of yours told it to, or an agent in the background.
        begin(home, session, data, false)?;
    }
    let (mut touched, mut left) = (vec![], vec![]);
    note_tool(data, &mut touched, &mut left);
    if !touched.is_empty() || !left.is_empty() {
        change(home, session, |s| {
            note_tool(data, &mut s.touched, &mut s.left);
        })?;
    }
    loop {
        let s = read(home, session);
        if s.copied >= s.asked || now_ms() >= s.asked_ms + HOLD_MS {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

/// The turn is over. Says so when it deleted files: that is what you may want to look at, and
/// what Claude's own /rewind can't bring back.
fn stop(home: &Path, session: &str) -> Result<Option<Value>> {
    let (go, off) = change(home, session, |s| {
        let off = std::mem::take(&mut s.off);
        let off = (!off.is_empty() && !std::mem::replace(&mut s.said_off, true)).then_some(off);
        if s.asked <= s.ended {
            return (None, off);
        }
        s.ended = s.asked;
        // Not copied yet: whoever does that sees `ended` and ends it.
        (open_turn(s), off)
    })?;
    if let Some(e) = off {
        return Ok(Some(json!({ "systemMessage": format!("keeptty: {e}") })));
    }
    let Some((root, step, touched, left)) = go else { return Ok(None) };
    let t = Store::open(home, Path::new(&root))?.end_step(&uid(session), Some(step), &touched, &left, false, false)?;
    Ok(t.as_ref().and_then(deleted).map(|m| json!({ "systemMessage": m })))
}

/// You typed one of our commands, so Claude isn't at work: you pressed Esc, and this Claude Code
/// is too old to say so.
fn over(home: &Path, session: &str) -> Result<()> {
    let go = change(home, session, |s| {
        if s.asked <= s.ended {
            return None;
        }
        s.ended = s.asked;
        open_turn(s)
    })?;
    if let Some((root, step, touched, left)) = go {
        Store::open(home, Path::new(&root))?.end_step(&uid(session), Some(step), &touched, &left, false, true)?;
    }
    // The copy may still be on its way.
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        let s = read(home, session);
        if s.copied >= s.asked {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// "This turn deleted 3 files (src/a.ts, src/b.ts, …)."
fn deleted(t: &TurnView) -> Option<String> {
    let d: Vec<&str> = t.files.iter().filter(|f| f.change == 'D' && f.status == Status::Ready).map(|f| f.path.as_str()).collect();
    if d.is_empty() {
        return None;
    }
    let more = if d.len() > 3 { ", …" } else { "" };
    let (files, them) = if d.len() == 1 { ("1 file".into(), "it") } else { (format!("{} files", d.len()), "them") };
    Some(format!("This turn deleted {files} ({}{more}). /keeptty:undo brings {them} back.", d[..d.len().min(3)].join(", ")))
}

/// Claude quits, and gives its hooks little time for it.
fn session_end(home: &Path, session: &str) -> Result<()> {
    let job = change(home, session, |s| {
        if s.asked <= s.ended {
            return None;
        }
        s.ended = s.asked;
        let root = s.root.clone();
        open_turn(s).map(|o| Job { session: session.into(), root, open: Some(o), clean: true, ..Default::default() })
    })?;
    job.map_or(Ok(()), |j| send(home, &j))
}

// ---------- in the background ----------

fn work(home: &Path, job: &Job) {
    let me = uid(&job.session);
    if let Some((root, step, touched, left)) = &job.open {
        let r = Store::open(home, Path::new(root)).and_then(|mut s| s.end_step(&me, Some(*step), touched, left, false, !job.clean));
        if let Err(e) = r {
            log(home, &format!("ending step {step} in {root}: {e:#}"));
        }
    }
    let r = match job.turn {
        Some(n) => copy(home, job, n),
        None => Store::open(home, Path::new(&job.root)).and_then(|mut s| {
            s.end_dead(|t| alive(home, t))?;
            s.prime()
        }),
    };
    if let Err(e) = r {
        log(home, &format!("{}: {e:#}", job.root));
        let _ = change(home, &job.session, |s| {
            s.off = format!("undo doesn't work in this folder: {e:#}");
            if job.turn.is_some_and(|n| s.asked == n) {
                s.away = true;
                s.copied = s.asked;
            }
        });
    }
    tidy(home, Path::new(&job.root));
}

/// The copy before a turn.
fn copy(home: &Path, job: &Job, n: u64) -> Result<()> {
    let mut store = Store::open(home, Path::new(&job.root))?;
    let me = uid(&job.session);
    // Your next message came before this got its turn: that one's copy is as good.
    if read(home, &job.session).asked != n {
        return Ok(());
    }
    store.end_dead(|t| t.uid == me || alive(home, t))?;
    let who = Who { uid: me.clone(), pane: 0, agent: "claude".into(), session: Some(job.session.clone()), prompt: job.prompt.clone(), fresh: job.fresh, guess: false };
    let step = store.begin(&who, job.asked_ms)?;
    let over = change(home, &job.session, |s| {
        if s.asked != n {
            return None;
        }
        s.copied = n;
        s.step = step;
        // Claude was done before the copy was.
        (s.ended >= n).then(|| (std::mem::take(&mut s.touched), std::mem::take(&mut s.left)))
    })?;
    if let Some((touched, left)) = over {
        store.end_step(&me, Some(step), &touched, &left, false, false)?;
    }
    Ok(())
}

/// Deletes what is too old, now and then. Nobody waits for this.
fn tidy(home: &Path, root: &Path) {
    let u = &crate::config::get().undo;
    let stamp = dir(home).join("tidied");
    let recent = fs::metadata(&stamp).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 600));
    if recent || touch(&stamp).is_err() {
        return;
    }
    if undo::exists(home, root) {
        if let Ok(mut s) = Store::open(home, root) {
            s.tidy(u.days);
        }
    }
    undo::enforce(home, u.max_mb << 20, u.days);
    let old = Duration::from_secs(30 * 86_400);
    for e in fs::read_dir(dir(home)).into_iter().flatten().flatten() {
        let stale = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > old));
        if stale && e.path().extension().is_some_and(|x| x == "json" || x == "tmp") {
            let _ = fs::remove_file(e.path());
        }
    }
}

// ---------- /keeptty:undo ----------

/// The command line of a message that starts with `/keeptty:undo` or `/keeptty:redo`. With more
/// lines after it, which are meant for Claude, it's only the command's name and `MORE`.
pub fn slash(prompt: &str) -> Option<Vec<String>> {
    let mut p = prompt.trim();
    // VS Code puts the open file or your selection in front.
    while let Some(rest) = p.strip_prefix("<ide_") {
        let name = rest.split_once('>')?.0;
        p = p.split_once(&format!("</ide_{name}>"))?.1.trim_start();
    }
    let rest = p.strip_prefix("/keeptty:")?;
    let (cmd, args) = rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()));
    if !matches!(cmd, "undo" | "redo") {
        return None;
    }
    let mut v = vec![cmd.to_string()];
    v.extend(if args.contains('\n') { vec![MORE.into()] } else { split(args) });
    Some(v)
}

const MORE: &str = "\n";

/// Words, with quotes and backslashes as in a shell.
fn split(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quote, mut any) = (vec![], String::new(), None, false);
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (c, quote) {
            ('\\', None | Some('"')) => cur.extend(it.next()),
            (c, Some(q)) if c == q => quote = None,
            ('\'' | '"', None) => (quote, any) = (Some(c), true),
            (c, None) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (c, _) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn answer(home: &Path, session: &str, data: &Value, cmd: &[String]) -> Result<String> {
    if cmd.last().is_some_and(|a| a == MORE) {
        return Ok(format!("Nothing was changed. Send /keeptty:{} on its own, then the rest as your next message.", cmd[0]));
    }
    let root = match root(data) {
        Ok(r) => r,
        Err(e) => return Ok(format!("Nothing to undo here: {e}")),
    };
    over(home, session)?;
    let cwd = data["cwd"].as_str().map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or_else(|| root.clone());
    // As its own process: it prints what you'd see in a terminal.
    let mut child = Command::new(std::env::current_exe()?)
        .args(cmd)
        .env(crate::undo_cli::CHAT, session)
        .current_dir(if cwd.is_dir() { &cwd } else { home })
        .args(if undo::root_of(&cwd).is_ok_and(|r| r == root) { vec![] } else { vec!["-C".into(), root.to_string_lossy().into_owned()] })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (mut out, mut err) = (child.stdout.take().context("no pipe")?, child.stderr.take().context("no pipe")?);
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let mut text = String::new();
    let _ = out.read_to_string(&mut text);
    child.wait()?;
    let errs = errs.join().unwrap_or_default();
    let errs = errs.trim().trim_start_matches("keeptty: ");
    let mut text = text.trim_end().to_string();
    // In here the commands have other names. (Not in what `show` shows: that's your files.)
    let ours = |s: &str| s.replace("keeptty undo", "/keeptty:undo").replace("keeptty redo", "/keeptty:redo");
    if !matches!(cmd.get(1).map(String::as_str), Some("show" | "diff" | "forget")) {
        text = ours(&text);
    }
    if !errs.is_empty() {
        let errs = ours(errs);
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&errs);
    }
    // Claude Code puts longer answers in a file.
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > 80 || text.len() > 8000 {
        let mut cut = String::new();
        for l in lines.iter().take(80) {
            if cut.len() + l.len() > 7500 {
                break;
            }
            cut.push_str(l);
            cut.push('\n');
        }
        return Ok(format!("{cut}… (all of it: `keeptty {}` in a terminal)", cmd.join(" ")));
    }
    Ok(text)
}

// ---------- on and off ----------

const PLUGIN: [(&str, &str); 7] = [
    (".claude-plugin/plugin.json", include_str!("../claude-plugin/.claude-plugin/plugin.json")),
    ("README.md", include_str!("../claude-plugin/README.md")),
    ("commands/redo.md", include_str!("../claude-plugin/commands/redo.md")),
    ("commands/undo.md", include_str!("../claude-plugin/commands/undo.md")),
    ("hook.sh", include_str!("../claude-plugin/hook.sh")),
    ("hooks/hooks.json", include_str!("../claude-plugin/hooks/hooks.json")),
    ("hooks/interrupt.json", include_str!("../claude-plugin/hooks/interrupt.json")),
];

const BY_HAND: &str = "In Claude Code, type these two lines:

  /plugin marketplace add colorgpt/keeptty
  /plugin install keeptty@keeptty";

fn find_claude() -> Option<PathBuf> {
    let home = PathBuf::from(crate::shell::home());
    let path = std::env::var_os("PATH").unwrap_or_default();
    // Not keeptty's own wrapper.
    let ours = crate::paths::get().bin;
    std::env::split_paths(&path)
        .filter(|d| *d != ours)
        .chain([home.join(".local/bin"), home.join(".claude/local"), "/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .map(|d| d.join("claude"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Runs `claude plugin ...`; its words when it fails.
fn plugin(claude: &Path, args: &[&str]) -> Result<(), String> {
    let o = Command::new(claude).arg("plugin").args(args).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if o.status.success() {
        return Ok(());
    }
    let s = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    Err(s.trim().to_string())
}

/// The hook that says you pressed Esc is newer than the others. An older Claude Code runs those
/// but lists the add-on as "failed to load", so it gets it without.
const ESC_HOOK: &str = "hooks/interrupt.json";

fn knows_interrupt(claude: &Path) -> bool {
    let out = Command::new(claude).arg("--version").stdin(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    new_enough(&out)
}

fn new_enough(version: &str) -> bool {
    let v: Vec<u32> = version.split_whitespace().next().unwrap_or("").split('.').map_while(|n| n.parse().ok()).collect();
    v.len() != 3 || v >= vec![2, 1, 335]
}

fn no_esc_hook(plugin: &str) -> Result<String> {
    let mut v: Value = serde_json::from_str(plugin)?;
    v.as_object_mut().context("not an object")?.remove("hooks");
    Ok(serde_json::to_string_pretty(&v)?)
}

/// `keeptty undo on`: puts the add-on in Claude Code, for every project of yours.
pub fn on(home: &Path) -> Result<i32> {
    if !crate::config::get().undo.keep {
        bail!("undo is off in your settings (undo.keep = false; see: keeptty config)");
    }
    let Some(claude) = find_claude() else {
        println!("Couldn't find the `claude` command.\n{BY_HAND}");
        return Ok(1);
    };
    // The add-on as this keeptty has it, in keeptty's folder: a list of one plugin.
    let d = home.join("claude-plugin");
    let put = |path: PathBuf, body: &str| -> Result<()> {
        fs::create_dir_all(path.parent().unwrap_or(&d))?;
        fs::write(&path, body).with_context(|| path.display().to_string())
    };
    let esc = knows_interrupt(&claude);
    for (f, body) in PLUGIN {
        if f == ESC_HOOK && !esc {
            let _ = fs::remove_file(d.join("keeptty").join(f));
            continue;
        }
        let without = (f == PLUGIN[0].0 && !esc).then(|| no_esc_hook(body)).transpose()?;
        put(d.join("keeptty").join(f), without.as_deref().unwrap_or(body))?;
    }
    fs::set_permissions(d.join("keeptty/hook.sh"), fs::Permissions::from_mode(0o755))?;
    put(d.join("keeptty/keeptty.path"), &std::env::current_exe()?.to_string_lossy())?;
    let list = json!({
        "name": "keeptty", "owner": { "name": "ColorGPT" },
        "plugins": [{ "name": "keeptty", "source": "./keeptty", "description": "Undo for Claude Code: /keeptty:undo" }],
    });
    put(d.join(".claude-plugin/marketplace.json"), &serde_json::to_string_pretty(&list)?)?;
    let say = std::io::stdout().is_terminal();
    if say {
        println!("Adding undo to Claude Code…");
    }
    // Known already, from here or from GitHub: replace it, so it matches this keeptty.
    let _ = plugin(&claude, &["marketplace", "remove", "keeptty"]);
    let r = plugin(&claude, &["marketplace", "add", &d.to_string_lossy()]).and_then(|_| plugin(&claude, &["install", "keeptty@keeptty"]));
    if let Err(e) = r {
        println!("Claude Code didn't take the add-on:\n{e}\n\n{BY_HAND}");
        return Ok(1);
    }
    let _ = fs::remove_file(dir(home).join("hello"));
    println!(
        "Undo is on in Claude Code, in every terminal.

  /keeptty:undo          put back what the last turn changed, whatever changed it
  /keeptty:undo list     what each turn changed
  /keeptty:redo          take back the last undo
  keeptty undo           the same in a terminal

A Claude Code that is open already needs a restart (or /reload-plugins).
Turn it off again: keeptty undo off"
    );
    Ok(0)
}

/// `keeptty undo off`: takes the add-on out again. The copies stay until they are too old.
pub fn off(home: &Path) -> Result<i32> {
    let Some(claude) = find_claude() else {
        println!("Couldn't find the `claude` command. In Claude Code: /plugin uninstall keeptty@keeptty");
        return Ok(1);
    };
    if let Err(e) = plugin(&claude, &["uninstall", "keeptty@keeptty"]) {
        println!("{e}");
        return Ok(1);
    }
    let _ = plugin(&claude, &["marketplace", "remove", "keeptty"]);
    let _ = fs::remove_dir_all(home.join("claude-plugin"));
    println!("Undo is off in Claude Code (a Claude Code that is open needs a restart). Copies already made stay for {} days; `keeptty undo forget` deletes a project's now.", crate::config::get().undo.days);
    Ok(0)
}

/// For `keeptty undo status`: when the add-on last did something.
pub fn last_used(home: &Path) -> Option<u64> {
    let t = fs::read_dir(dir(home)).ok()?.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).filter_map(|e| e.metadata().ok()?.modified().ok()).max()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_command_itself_is_a_command() {
        let s = |p: &str| slash(p).map(|v| v.join("|"));
        assert_eq!(s("/keeptty:undo").as_deref(), Some("undo"));
        assert_eq!(s("  /keeptty:undo 12 'my file.ts' a\\ b \"\"\n").as_deref(), Some("undo|12|my file.ts|a b|"));
        assert_eq!(s("/keeptty:redo").as_deref(), Some("redo"));
        assert_eq!(s("<ide_opened_file>the user opened /x/a.ts</ide_opened_file>\n<ide_selection>a > b</ide_selection>/keeptty:undo list").as_deref(), Some("undo|list"));
        // Text that merely mentions it goes to Claude.
        assert_eq!(s("what does /keeptty:undo do?"), None);
        assert_eq!(s("the docs say:\n/keeptty:undo"), None);
        // Undone and then forgotten is worse than asking you to send it twice.
        assert_eq!(s("/keeptty:undo\nand then fix the tests").as_deref(), Some("undo|\n"));
        assert_eq!(s("/keeptty:undo 12\nand then fix the tests").as_deref(), Some("undo|\n"));
        assert_eq!(s("/keeptty:undone"), None);
        assert_eq!(s("<ide_selection>/keeptty:undo"), None);
    }

    #[test]
    fn claude_hears_what_was_put_back() {
        let many: Vec<String> = (0..60).map(|i| format!("f{i}")).collect();
        let n = [News { ms: 1, kind: "undo".into(), prompt: "tidy up".into(), back: many, gone: vec!["new.ts".into()] }];
        let t = tell(&n);
        assert!(t.contains("Undid the turn “tidy up”") && t.contains("f39 and 20 more") && !t.contains("f40,") && t.contains("Removed: new.ts"), "{t}");
        let long = vec![News { back: vec!["x".repeat(5000); 40], ..n[0].clone() }; 9];
        assert!(tell(&long).chars().count() <= 9000);
    }

    #[test]
    fn a_session_id_is_never_a_path() {
        assert!(plain("3e507710-4c6f-471c-bf3f-b453a96acf4b").is_some());
        assert!(plain("../../etc/passwd").is_none() && plain("").is_none() && plain("a b").is_none());
    }

    #[test]
    fn the_add_on_has_this_version() {
        let v: Value = serde_json::from_str(PLUGIN[0].1).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"), "Claude Code only updates a plugin whose version changed");
        for (f, body) in PLUGIN.iter().filter(|(f, _)| f.ends_with(".json")) {
            assert!(serde_json::from_str::<Value>(body).is_ok(), "{f}");
        }
    }

    #[test]
    fn an_older_claude_code_gets_no_esc_hook() {
        assert!(!new_enough("2.1.104 (Claude Code)\n") && !new_enough("1.0.128 (Claude Code)") && !new_enough("2.1.334"));
        assert!(new_enough("2.1.335 (Claude Code)") && new_enough("2.2.0") && new_enough("3.0.1") && new_enough("") && new_enough("what?"));
        assert!(PLUGIN[0].1.contains(&format!("./{ESC_HOOK}")) && PLUGIN.iter().any(|(f, _)| *f == ESC_HOOK));
        let v: Value = serde_json::from_str(&no_esc_hook(PLUGIN[0].1).unwrap()).unwrap();
        assert!(v["hooks"].is_null() && v["name"] == "keeptty");
    }

    #[test]
    fn this_process_is_found() {
        let me = procinfo::one(std::process::id()).unwrap();
        assert!(me.ppid > 0 && me.start > 0 && me.name.starts_with("keeptty"), "{} {} {}", me.ppid, me.start, me.name);
        assert_eq!(me.start, procinfo::one(std::process::id()).unwrap().start);
        assert!(procinfo::one(4_000_000).is_none());
    }
}
