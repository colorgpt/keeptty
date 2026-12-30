//! Live upgrade (M6): `keeptty upgrade` moves every session to a new keeptty binary without
//! stopping a single program. tmux can't: after `brew upgrade tmux` the old server keeps
//! running old code until you kill your sessions.
//!
//! How: the daemon writes each pane's screen, terminal modes and process into a handoff file
//! (encrypted), marks the terminals' file descriptors to survive `exec`, and `exec`s the new
//! binary in its own process. Same process id, so every shell is still its child; the new
//! daemon reads the handoff, takes the terminals over, and the attached windows reconnect by
//! themselves. Keyless panes keep their relay address and token (the listening socket is
//! handed over too).
//!
//! If the new binary can't start, nothing changes: the old daemon keeps running.

use std::collections::{BTreeMap, HashSet};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alacritty_terminal::term::TermMode;
use anyhow::{bail, Result};
use base64::Engine;
use crossbeam_channel::Receiver;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent::{Agent, State};
use crate::pane::{Fg, Pane};
use crate::paths::Paths;
use crate::persist::{self, Journal, SavedPane};
use crate::server::{Msg, Server};

macro_rules! log {
    ($($t:tt)*) => {{
        eprintln!("[{}] {}", crate::persist::now_ms(), format!($($t)*));
    }};
}

/// Bump when the handoff changes in a way an older reader can't follow.
pub const HANDOFF_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub struct Handoff {
    pub version: u32,
    pub from: String,
    pub at: u64,
    pub panes: BTreeMap<u32, HPane>,
    pub relay_fd: Option<i32>,
}

#[derive(Serialize, Deserialize)]
pub struct HPane {
    pub fd: i32,
    pub pid: u32,
    pub token: String,
    pub modes: u32,
    /// The main screen with scrollback, as ANSI (base64).
    pub primary: String,
    /// The alternate screen, when a full-screen program had it up.
    pub alt: Option<String>,
    pub keyless_token: Option<String>,
    pub fg: Option<(u32, String, String)>,
    pub agent: Option<HAgent>,
    pub rerun: Option<String>,
    /// An agent's turn is open for undo: the files its edit tools wrote so far.
    #[serde(default)]
    pub undo_open: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
pub struct HAgent {
    pub kind: String,
    pub pid: u32,
    pub args: String,
    pub cwd: String,
    pub session_id: Option<String>,
    pub id_source: String,
    pub state: Option<State>,
    pub explicit: bool,
    pub msg: Option<String>,
    pub children: Vec<String>,
}

fn file(p: &Paths) -> PathBuf {
    p.home.join("handoff.json")
}

fn b64(d: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(d)
}

fn unb64(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap_or_default()
}

fn keep_on_exec(fd: i32, keep: bool) {
    unsafe {
        let f = libc::fcntl(fd, libc::F_GETFD);
        if f >= 0 {
            libc::fcntl(fd, libc::F_SETFD, if keep { f & !libc::FD_CLOEXEC } else { f | libc::FD_CLOEXEC });
        }
    }
}

/// Is another daemon being replaced right now? It wrote its handoff a moment ago, and the new
/// one, which has the running programs, is about to take the socket.
pub fn in_progress(p: &Paths) -> bool {
    let age = std::fs::metadata(file(p)).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    age.is_some_and(|a| a < Duration::from_secs(8))
}

/// The handoff an older daemon left for this one (read once, then deleted).
pub fn take_handoff(p: &Paths) -> Option<Handoff> {
    let path = file(p);
    let data = crate::crypt::read(&path).ok();
    let _ = std::fs::remove_file(&path);
    let h: Handoff = serde_json::from_slice(&data?).ok()?;
    (h.version == HANDOFF_VERSION).then_some(h)
}

/// The handoff version a keeptty binary speaks (`keeptty __handoff-version`), or None if it
/// doesn't answer.
fn version_of(bin: &Path) -> Option<u32> {
    let out = std::process::Command::new(bin).arg("__handoff-version").output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn binary_version(bin: &Path) -> String {
    std::process::Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// `keeptty upgrade [--to PATH]`: the CLI side.
pub fn cli(args: &[String]) -> Result<i32> {
    if args.iter().any(|a| a == "-h" || a == "--help" || a == "help") {
        println!("keeptty upgrade [--to PATH]: move every session to this keeptty binary (or PATH) without stopping any program. Use it after installing a new keeptty.");
        return Ok(0);
    }
    let to = match crate::server::opt(args, "--to") {
        Some(t) => PathBuf::from(t),
        None => std::env::current_exe()?,
    };
    let to = crate::paths::lasting(std::fs::canonicalize(&to).unwrap_or(to));
    match version_of(&to) {
        Some(v) if v == HANDOFF_VERSION => {}
        Some(v) => bail!("{} speaks handoff version {v}, the running keeptty {HANDOFF_VERSION}; restart instead: keeptty kill-server --keep", to.display()),
        None => bail!("{} doesn't look like a keeptty that can take over sessions", to.display()),
    }
    let before = crate::client::query(&["json"])?;
    let Some(before) = before else {
        println!("no keeptty server is running; nothing to upgrade");
        return Ok(0);
    };
    let b: Value = serde_json::from_str(&before).unwrap_or_default();
    let msg = json!({ "op": "cmd", "version": crate::proto::VERSION, "args": ["upgrade", to.to_string_lossy()] });
    let (code, out) = crate::client::request(&msg, false)?;
    if code != 0 {
        eprintln!("keeptty: {out}");
        return Ok(code);
    }
    println!("{out}");
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(150));
        let Ok(Some(now)) = crate::client::query(&["json"]) else { continue };
        let n: Value = serde_json::from_str(&now).unwrap_or_default();
        if !n["upgraded"].is_null() && n["upgraded"] != b["upgraded"] {
            let panes = n["panes"].as_object().map_or(0, |m| m.len());
            println!("keeptty upgraded to {}: {panes} panes kept their programs running (pid {}).", n["version"].as_str().unwrap_or("?"), n["pid"]);
            return Ok(0);
        }
    }
    eprintln!("keeptty: the new daemon didn't report in 20 s; see {}", crate::paths::get().log.display());
    Ok(1)
}

impl Server {
    /// The daemon side of `keeptty upgrade PATH`: checks the binary, then hands over at the end
    /// of this loop turn (after the reply has gone out).
    pub fn upgrade_cmd(&mut self, rest: &[String]) -> (i32, String) {
        let to = rest.first().map(PathBuf::from).or_else(|| crate::paths::me().ok());
        let Some(to) = to else { return (1, "which binary?".into()) };
        match version_of(&to) {
            Some(v) if v == HANDOFF_VERSION => {}
            _ => return (1, format!("{} can't take over this keeptty's sessions", to.display())),
        }
        let v = binary_version(&to);
        self.upgrade_to = Some(to.clone());
        (0, format!("handing {} panes to {} ({v})…", self.panes.len(), to.display()))
    }

    /// Writes the handoff and `exec`s the new binary. Returns only if that failed.
    pub fn do_upgrade(&mut self, to: &Path, rx: &Receiver<Msg>) {
        self.hand_over(to, rx);
        // Still here, so this server carries on: it reads its terminals and takes windows again.
        self.handing_over = false;
        crate::pane::release_readers();
    }

    fn hand_over(&mut self, to: &Path, rx: &Receiver<Msg>) {
        // A copy of a project, or an undo, that is running finishes first.
        crate::undo_ui::settle(Duration::from_secs(8));
        log!("upgrade: handing over to {}", to.display());
        self.handing_over = true;
        let mut typing: HashSet<u32> = HashSet::new();
        for c in self.clients.values().filter(|c| c.attached) {
            c.send_json(json!({ "op": "reconnect", "session": c.session, "pane": c.passthrough.map(|p| format!("%{p}")) }));
            typing.insert(c.id);
        }
        // Each window answers that it holds what is typed from now on. Until then keys still
        // come here, and go to their programs. (Windows of 0.1.0 don't answer.)
        let t0 = Instant::now();
        while !typing.is_empty() && t0.elapsed() < Duration::from_millis(300) {
            let Ok(m) = rx.recv_timeout(Duration::from_millis(10)) else { continue };
            match &m {
                Msg::Frame(cid, crate::proto::JSON, d) if typing.contains(cid) && serde_json::from_slice::<Value>(d).is_ok_and(|v| v["op"] == "held") => {
                    typing.remove(cid);
                }
                Msg::Gone(cid) => {
                    typing.remove(cid);
                }
                _ => {}
            }
            self.handle(m);
        }
        if self.quit {
            return; // `kill-server` came in meanwhile
        }
        // Stop reading the terminals (what isn't read yet waits in the kernel for the new
        // daemon), then put everything already read onto the screens.
        if !crate::pane::hold_readers(Duration::from_millis(500)) {
            log!("upgrade: a terminal reader didn't stop in time; a few bytes of its output may miss the screen");
        }
        while let Ok(m) = rx.try_recv() {
            if let m @ (Msg::Output(..) | Msg::Exited(..) | Msg::Keyless(..)) = m {
                self.handle(m);
            }
        }
        for p in self.panes.values_mut() {
            if let Some(j) = p.journal.as_mut() {
                j.sync();
            }
        }
        self.save_state();
        let mut h = Handoff {
            version: HANDOFF_VERSION,
            from: env!("CARGO_PKG_VERSION").into(),
            at: persist::now_ms(),
            panes: BTreeMap::new(),
            relay_fd: self.relay.as_ref().map(|r| r.listen_fd),
        };
        crate::undo_ui::settle(Duration::from_secs(2));
        let undo_open: BTreeMap<u32, Vec<String>> = self.panes.keys().filter_map(|id| Some((*id, self.undo_handoff(*id)?))).collect();
        let mut fds = Vec::new();
        for (id, p) in self.panes.iter_mut() {
            let (Some(fd), Some(pid)) = (p.master_fd(), p.shell_pid) else { continue };
            if !p.alive {
                continue;
            }
            let modes = p.term.mode().bits();
            let (primary, alt) = if p.term.mode().contains(TermMode::ALT_SCREEN) {
                let alt = persist::serialize_screen(&p.term);
                p.term.swap_alt();
                (persist::serialize(&p.term), Some(b64(&alt)))
            } else {
                (persist::serialize(&p.term), None)
            };
            h.panes.insert(
                *id,
                HPane {
                    fd,
                    pid,
                    token: p.token.clone(),
                    modes,
                    primary: b64(&primary),
                    alt,
                    keyless_token: p.keyless.as_ref().map(|k| k.token.clone()),
                    fg: p.fg.as_ref().map(|f| (f.pid, f.name.clone(), f.args.clone())),
                    agent: p.agent.as_ref().map(|a| HAgent {
                        kind: a.kind.clone(),
                        pid: a.pid,
                        args: a.args.clone(),
                        cwd: a.cwd.clone(),
                        session_id: a.session_id.clone(),
                        id_source: a.id_source.clone(),
                        state: a.state,
                        explicit: a.explicit,
                        msg: a.msg.clone(),
                        children: a.children.clone(),
                    }),
                    rerun: p.rerun.clone(),
                    undo_open: undo_open.get(id).cloned(),
                },
            );
            fds.push(fd);
        }
        fds.extend(h.relay_fd);
        let data = match serde_json::to_vec(&h) {
            Ok(d) => d,
            Err(e) => return log!("upgrade: {e}; staying on this version"),
        };
        if let Err(e) = crate::crypt::write_atomic(&file(&self.p), &data) {
            return log!("upgrade: writing the handoff failed ({e}); staying on this version");
        }
        self.archiver.finish();
        if let Some(mut c) = self.caffeinate.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for &fd in &fds {
            keep_on_exec(fd, true);
        }
        // Give the clients' writer threads a moment to send "reconnect".
        std::thread::sleep(Duration::from_millis(30));
        log!("upgrade: exec {}", to.display());
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(to).arg("__daemon").arg("--handoff").exec();
        // Still here: the new binary didn't start. Undo and carry on.
        log!("upgrade: couldn't start {} ({err}); staying on this version", to.display());
        for &fd in &fds {
            keep_on_exec(fd, false);
        }
        let _ = std::fs::remove_file(file(&self.p));
        self.archiver = crate::history::Archiver::start(self.p.home.clone());
        for c in self.clients.values_mut().filter(|c| c.attached) {
            c.flash(format!("keeptty upgrade failed: {err}"));
        }
        self.dirty_render = true;
    }

    /// A pane taken over from the older daemon: same terminal, same program, same screen.
    pub fn adopt_pane(&mut self, id: u32, sp: &SavedPane, h: &HPane) {
        let mut p = Pane::new(id, sp.cols, sp.rows, sp.cwd.clone());
        p.feed_quiet(&unb64(&h.primary));
        if let Some(alt) = &h.alt {
            p.feed_quiet(b"\x1b[?1049h");
            p.feed_quiet(&unb64(alt));
        }
        p.feed_quiet(&persist::mode_seq(h.modes));
        p.title = sp.title.clone();
        p.label = sp.label.clone();
        p.opts = sp.opts.clone();
        p.no_history = sp.no_history;
        p.share = sp.share.clone();
        p.resume = sp.resume.clone();
        p.rerun = h.rerun.clone();
        p.restored = sp.fg.clone().filter(|_| h.fg.is_none()).map(|f| (f, sp.resume.clone()));
        p.undo.transcript = sp.fg.as_ref().and_then(|f| f.transcript.clone());
        if !sp.uid.is_empty() {
            p.uid = sp.uid.clone();
        }
        p.token = h.token.clone();
        p.fg = h.fg.as_ref().map(|(pid, name, args)| Fg { pid: *pid, name: name.clone(), args: args.clone() });
        p.agent = h.agent.as_ref().map(|a| {
            let mut x = Agent::new(&a.kind, a.pid, &a.args, &a.cwd);
            x.session_id = a.session_id.clone();
            x.id_source = a.id_source.clone();
            x.state = a.state;
            x.explicit = a.explicit;
            x.msg = a.msg.clone();
            x.children = a.children.clone();
            x.seen = true;
            x
        });
        // Continue the journal in a new generation that starts with this screen.
        let gen = persist::latest_gen(&self.p.panes, id).unwrap_or(0);
        match Journal::open(&self.p.panes, id, gen) {
            Ok(mut j) => {
                if let Ok(Some(fin)) = j.checkpoint(&p.term) {
                    if crate::server::keeps(&p) {
                        self.archiver.save(crate::recall::pane_meta(&p, false), fin);
                    }
                }
                p.journal = Some(j);
            }
            Err(e) => log!("journal for %{id}: {e}"),
        }
        if let (Some(mut rule), Some(tok)) = (sp.keyless.clone(), h.keyless_token.clone()) {
            rule.token = tok;
            if !self.keyless_adopt(id, &rule) {
                log!("upgrade: the keyless relay didn't start; %{id}'s proxy is down until it does");
            }
            p.keyless = Some(rule);
        }
        self.next_gen += 1;
        if let Err(e) = p.adopt(h.fd, h.pid, self.tx.clone(), self.next_gen) {
            log!("upgrade: %{id}: {e}");
        }
        // Full-screen programs redraw on a size change; nudge them so nothing is stale.
        let (c, r) = (p.cols, p.rows);
        if c > 2 {
            p.resize(c - 1, r);
            p.resize(c, r);
        }
        log!("upgrade: took over %{id} (pid {})", h.pid);
        self.panes.insert(id, p);
    }
}

/// The relay's listening socket from the handoff, ready for `relay::start`.
pub fn relay_listener(fd: i32) -> Option<std::net::TcpListener> {
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return None;
    }
    keep_on_exec(fd, false);
    Some(unsafe { std::net::TcpListener::from_raw_fd(fd) })
}
