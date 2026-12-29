//! The keeptty daemon. One per user. It owns every pane's pseudo-terminal, so closing a window,
//! quitting the terminal app or losing an SSH connection never stops your programs. It also
//! journals history to disk, tracks what each coding agent is doing, and restores everything
//! after a crash or reboot.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::{CursorShape, Rgb};
use base64::Engine;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use serde_json::{json, Value};

use crate::agent::{self, Agent, State};
use crate::layout::{Border, Dir, Node, Rect};
use crate::osc::Osc;
use crate::pane::{Fg, Pane};
use crate::paths::{self, Paths};
use crate::persist::{self, Journal, SavedFg, SavedPane, SavedSession, SavedState, SavedWindow};
use crate::procinfo;
use crate::proto;
use crate::render::{self, Screen, C, RC};
use crate::shell;
use crate::recall::pane_meta;

macro_rules! log {
    ($($t:tt)*) => {{
        eprintln!("[{}] {}", crate::persist::now_ms(), format!($($t)*));
    }};
}

pub enum Msg {
    Output(u32, u64, Vec<u8>),
    Exited(u32, u64, i32),
    Conn(UnixStream),
    Frame(u32, u8, Vec<u8>),
    Gone(u32),
    Signal(i32),
    /// Agent usage from the transcripts (M5), refreshed every 30 seconds.
    Usage(Box<crate::transcripts::Summary>),
    /// Search results for a client: query, pane history hits, conversation hits.
    Found(u32, String, Vec<crate::history::Hit>, Vec<crate::transcripts::THit>),
    /// Tell this reader when the archive has everything that ended before now.
    Settle(Sender<()>),
    /// Something the Keyless relay did (blocked a host, swapped or masked a key).
    Keyless(crate::relay::Event),
    /// A background job for undo finished.
    Undo(crate::undo_ui::Done),
}

/// A one-line prompt in the status bar.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PromptKind {
    /// `Ctrl-b /`: search all history and conversations.
    Search,
    /// `/` (older) or `?` (newer) inside scroll mode or time travel.
    Find(bool),
    /// `Ctrl-b :`: a command.
    Command,
    /// `Ctrl-b ,` and `$`: a new name for this window or session.
    RenameWindow(u32),
    RenameSession(u32),
    /// `Ctrl-b '`: the window to go to, by number or name.
    GoWindow,
    /// `Ctrl-b .`: where this window should go.
    MoveWindow(u32),
    /// `Ctrl-b f`: text to find in window names, titles and screens.
    FindWindow,
    /// `Ctrl-b /` with tmux's keys: the next key is explained.
    Key,
}

pub struct Prompt {
    pub kind: PromptKind,
    pub text: String,
    /// Where typing goes, in characters.
    pub cur: usize,
    /// How far back in the earlier commands `Up` has gone.
    pub back: usize,
}

pub enum Item {
    /// A line in a pane's history, with the pane's name.
    Pane(crate::history::Hit, String),
    Convo(crate::transcripts::THit),
}

/// The search results overlay.
pub struct Results {
    pub q: String,
    pub items: Vec<Item>,
    pub sel: usize,
    pub busy: bool,
}

pub struct Window {
    pub id: u32,
    pub name: Option<String>,
    pub layout: Node,
    pub active: u32,
    pub zoomed: bool,
    /// Window options set through the tmux shim (`pane-border-status`, ...).
    pub opts: HashMap<String, String>,
    /// Its panes, the one used last first (see `note_focus`).
    pub recent: Vec<u32>,
    /// A bell rang here while nobody was looking.
    pub bell: bool,
}

impl Window {
    pub fn new(id: u32, pane: u32) -> Window {
        Window { id, name: None, layout: Node::Leaf { pane }, active: pane, zoomed: false, opts: HashMap::new(), recent: vec![], bell: false }
    }

    /// The pane that was active before this one.
    pub fn last_pane(&self) -> Option<u32> {
        self.recent.iter().copied().find(|&id| id != self.active && self.layout.contains(id))
    }

    /// Does this window draw a title line above (or below) each pane, like tmux's
    /// `pane-border-status`? Claude's agent teams turn it on to label teammates.
    pub fn header(&self) -> Option<bool> {
        match self.opts.get("pane-border-status").map(String::as_str) {
            Some("top") => Some(true),
            Some("bottom") => Some(false),
            _ => None,
        }
    }
}

pub struct Session {
    pub id: u32,
    pub name: String,
    pub windows: Vec<Window>,
    pub active: usize,
    pub cols: u16,
    pub rows: u16,
    pub last_used: Instant,
    /// Its windows' ids, the one used last first (see `note_focus`).
    pub recent: Vec<u32>,
}

impl Session {
    /// The window that was active before this one.
    pub fn last_window(&self) -> Option<usize> {
        let now = self.windows[self.active].id;
        self.recent.iter().filter(|&&id| id != now).find_map(|id| self.windows.iter().position(|w| w.id == *id))
    }
}

/// A yes-or-no question in the status bar, and the command a `y` runs.
pub struct Confirm {
    pub ask: String,
    pub cmd: Vec<String>,
}

/// Terminal modes keeptty has passed through to the client's real terminal.
#[derive(Default, Clone, Copy, PartialEq)]
pub struct Sent {
    pub app_cursor: bool,
    pub paste: bool,
    pub kitty: u32,
    pub motion: bool,
    pub focus: bool,
    pub cursor: u8,
}

pub struct Client {
    pub id: u32,
    pub tx: Sender<Vec<u8>>,
    pub attached: bool,
    pub cols: u16,
    pub rows: u16,
    pub session: String,
    pub prev: Option<Screen>,
    pub sent: Sent,
    pub prefix: bool,
    pub confirm: Option<Confirm>,
    pub flash: Option<(String, Instant)>,
    pub drag: Option<Vec<u8>>,
    pub selecting: Option<u32>,
    pub pending: Vec<u8>,
    pub paste: bool,
    pub status_hits: Vec<(u16, u16, usize)>,
    pub prompt: Option<Prompt>,
    pub results: Option<Results>,
    /// The undo screen (`Ctrl-b u`).
    pub undo: Option<crate::undo_ui::UndoBox>,
    /// `keeptty attach -p %3`: this client gets that pane's raw output (M6 passthrough).
    pub passthrough: Option<u32>,
    /// A list, a menu or a text over the window (see choose.rs).
    pub over: Option<crate::choose::Over>,
    /// When a key that repeats ran: for half a second it works again without the prefix.
    pub repeat: Option<Instant>,
    /// The sessions shown in this window, the last one first (see `note_focus`).
    pub recent: Vec<u32>,
    /// What the status bar said, for `Ctrl-b ~`.
    pub log: Vec<(u64, String)>,
    /// The paste that is arriving goes to a prompt or a list, not to the pane.
    pub own_paste: bool,
    /// `Ctrl-b C-z`: this window's keeptty is stopped in its shell (`fg` brings it back).
    pub suspended: bool,
    pub can_suspend: bool,
    /// The terminal this window runs in ("ttys003").
    pub tty: String,
}

impl Client {
    fn new(id: u32, tx: Sender<Vec<u8>>) -> Client {
        Client {
            id,
            tx,
            attached: false,
            cols: 80,
            rows: 24,
            session: String::new(),
            prev: None,
            sent: Sent::default(),
            prefix: false,
            confirm: None,
            flash: None,
            drag: None,
            selecting: None,
            pending: Vec::new(),
            paste: false,
            status_hits: Vec::new(),
            prompt: None,
            results: None,
            undo: None,
            passthrough: None,
            over: None,
            repeat: None,
            recent: Vec::new(),
            log: Vec::new(),
            own_paste: false,
            suspended: false,
            can_suspend: false,
            tty: String::new(),
        }
    }

    pub fn send_json(&self, v: Value) {
        let _ = self.tx.send(proto::json(&v));
    }

    pub fn send_out(&self, data: &[u8]) {
        let _ = self.tx.send(proto::frame(proto::OUTPUT, data));
    }

    pub fn flash(&mut self, s: impl Into<String>) {
        let s = s.into();
        if self.log.len() >= 200 {
            self.log.remove(0);
        }
        self.log.push((persist::now_ms(), s.clone()));
        self.flash = Some((s, Instant::now()));
    }

    /// Something of keeptty's own is open in this window and takes what is typed.
    pub fn busy(&self) -> bool {
        self.prompt.is_some() || self.confirm.is_some() || self.prefix || self.over.is_some() || self.results.is_some() || self.undo.is_some()
    }
}

pub struct Server {
    pub p: Paths,
    pub tx: Sender<Msg>,
    pub sessions: Vec<Session>,
    pub panes: HashMap<u32, Pane>,
    pub clients: HashMap<u32, Client>,
    pub next_pane: u32,
    pub next_window: u32,
    pub next_session: u32,
    next_client: u32,
    pub next_gen: u64,
    pub dirty_render: bool,
    pub dirty_state: bool,
    pub quit: bool,
    pub forget_on_quit: bool,
    /// Writes finished journal generations to the history archive (M5).
    pub archiver: crate::history::Archiver,
    pub usage: crate::transcripts::Summary,
    last_render: Instant,
    last_fast: Instant,
    last_slow: Instant,
    last_save: Instant,
    pub started: Instant,
    pub fg_rgb: Option<Rgb>,
    pub bg_rgb: Option<Rgb>,
    pub caffeinate: Option<std::process::Child>,
    /// tmux-shim state: global options, paste buffers, `wait-for` channels, environment,
    /// and extra environment for the next pane spawned.
    pub opts: HashMap<String, String>,
    pub buffers: Vec<(String, String)>,
    pub waits: HashMap<String, (bool, Vec<u32>)>,
    pub env: std::collections::BTreeMap<String, String>,
    pub pending_env: Vec<(String, String)>,
    /// The Keyless relay, started when the first keyless pane needs it.
    pub relay: Option<std::sync::Arc<crate::relay::Shared>>,
    /// Keyless choice for the next pane spawned: None = the default (or the pane it was
    /// split from), Some(None) = off, Some(Some(rule)) = on.
    pub pending_keyless: Option<Option<crate::keyless::PaneRule>>,
    /// This daemon took its panes over from an older one (`keeptty upgrade`), at this time.
    pub upgraded: Option<u64>,
    /// `keeptty upgrade`: the binary to hand everything to, at the end of this loop turn.
    pub upgrade_to: Option<std::path::PathBuf>,
    /// The sessions are on their way to the new binary: windows attach to that one.
    pub handing_over: bool,
    /// The Keyless relay's listening socket, handed over by an older daemon.
    pub handoff_relay: Option<std::net::TcpListener>,
    /// Undo: a thread per project, and tool hooks waiting for a copy (client, pane, since).
    pub undo_lanes: crate::undo_ui::Lanes,
    pub undo_held: Vec<(u32, u32, Instant)>,
    /// The marked pane (`Ctrl-b m`): what `join-pane` and `swap-pane` take by default.
    pub marked: Option<u32>,
    /// Commands typed at `Ctrl-b :`, the newest last.
    pub typed_cmds: Vec<String>,
}

/// Starts the server as nobody's child, and leaves. A program that quits and stops everything it
/// started (the Claude app when it updates itself, an editor) goes from parent to child, and
/// SIGKILL asks nobody. With the process in between gone, that walk ends before the server.
/// Not a plain fork: macOS's frameworks (the Keychain) don't work in a fork without an exec.
fn detach() -> anyhow::Result<i32> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["__daemon", "--detached"]);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()?;
    Ok(0)
}

pub fn run() -> anyhow::Result<i32> {
    // `--handoff`: this process already is the server, and the parent of every running program.
    if !std::env::args().any(|a| a == "--detached" || a == "--handoff") {
        return detach();
    }
    let p = paths::get();
    fs::create_dir_all(&p.panes)?;
    // After `keeptty upgrade` this process already is the server, and holds every running
    // program. Its old socket may still answer for a moment, when a helper (`ps`) was being
    // started at that very time and has a copy of it. Giving up then would end every session.
    let taking_over = std::env::args().any(|a| a == "--handoff") && fs::read_to_string(&p.pid).is_ok_and(|s| s.trim() == std::process::id().to_string());
    if !taking_over {
        // In the middle of an upgrade nobody answers for a moment: wait for the new daemon,
        // don't become a second one.
        loop {
            if UnixStream::connect(&p.sock).is_ok() {
                eprintln!("keeptty: a server is already running");
                return Ok(0);
            }
            if !crate::upgrade::in_progress(&p) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = fs::remove_file(&p.sock);
    let listener = UnixListener::bind(&p.sock)?;
    fs::set_permissions(&p.sock, fs::Permissions::from_mode(0o600))?;
    fs::write(&p.pid, std::process::id().to_string())?;
    let exe = std::env::current_exe()?;
    shell::install(&p, &exe)?;

    let (tx, rx) = unbounded();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                if tx.send(Msg::Conn(s)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let tx = tx.clone();
        let mut signals =
            signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGINT, libc::SIGHUP])?;
        std::thread::spawn(move || {
            for s in signals.forever() {
                let _ = tx.send(Msg::Signal(s));
            }
        });
    }
    if std::env::var("KEEPTTY_USAGE").as_deref() != Ok("0") {
        // Agent usage from their transcripts, read off the main loop every 30 seconds.
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut sc = crate::transcripts::Scanner::default();
            loop {
                let s = sc.scan(persist::now_ms());
                if tx.send(Msg::Usage(Box::new(s))).is_err() {
                    break;
                }
                let secs = std::env::var("KEEPTTY_USAGE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
                std::thread::sleep(Duration::from_secs(secs));
            }
        });
    }
    let mut srv = Server::new(p, tx);
    log!("keeptty daemon {} started, pid {}", env!("CARGO_PKG_VERSION"), std::process::id());
    if let Some(e) = crate::config::error() {
        log!("config: {e}; using the defaults");
    }
    srv.restore();
    if srv.upgraded.is_none() {
        let (home, now) = (srv.p.home.clone(), persist::now_ms());
        std::thread::spawn(move || crate::undo_ui::close_stale(&home, now));
    }
    srv.run_loop(rx);
    srv.shutdown();
    Ok(0)
}

/// Whether a pane's output goes to the history archive.
pub fn keeps(p: &Pane) -> bool {
    !p.no_history && crate::config::get().history.keep
}

pub fn pane_ref(s: &str) -> Option<u32> {
    s.trim_start_matches('%').parse().ok()
}

fn hms(ms: u64) -> String {
    local_time(ms, "%H:%M:%S")
}

/// A moment in local time, in `strftime` words.
pub fn local_time(ms: u64, fmt: &str) -> String {
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let fmt = std::ffi::CString::new(fmt).unwrap_or_default();
    let mut buf = [0u8; 128];
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), fmt.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).to_string()
}

pub fn tilde(path: &str) -> String {
    let home = shell::home();
    match path.strip_prefix(&home) {
        Some(rest) if home.len() > 1 => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// xterm's default 256-color palette, used to answer color queries from programs.
fn xterm_color(i: usize) -> Rgb {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0), (205, 0, 0), (0, 205, 0), (205, 205, 0), (0, 0, 238), (205, 0, 205), (0, 205, 205), (229, 229, 229),
        (127, 127, 127), (255, 0, 0), (0, 255, 0), (255, 255, 0), (92, 92, 255), (255, 0, 255), (0, 255, 255), (255, 255, 255),
    ];
    if i < 16 {
        let (r, g, b) = BASE[i];
        return Rgb { r, g, b };
    }
    if i < 232 {
        let i = i - 16;
        let v = |x: usize| if x == 0 { 0 } else { (55 + x * 40) as u8 };
        return Rgb { r: v(i / 36), g: v((i / 6) % 6), b: v(i % 6) };
    }
    let g = (8 + (i.saturating_sub(232)) * 10) as u8;
    Rgb { r: g, g, b: g }
}

/// The system clipboard's copy command: `pbcopy` on macOS; on Linux `wl-copy` (Wayland),
/// `xclip` or `xsel` (X11) when one is installed. OSC 52 covers everything else.
fn clipboard_cmd() -> Option<(&'static str, &'static [&'static str])> {
    if cfg!(target_os = "macos") {
        return Some(("pbcopy", &[]));
    }
    let has = |p: &str| {
        std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(p).is_file()))
    };
    let env = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if env("WAYLAND_DISPLAY") && has("wl-copy") {
        return Some(("wl-copy", &[]));
    }
    if env("DISPLAY") && has("xclip") {
        return Some(("xclip", &["-selection", "clipboard"]));
    }
    if env("DISPLAY") && has("xsel") {
        return Some(("xsel", &["--clipboard", "--input"]));
    }
    None
}

pub fn copy_to_clipboard(clients: &HashMap<u32, Client>, text: &str) {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let seq = format!("\x1b]52;c;{b64}\x07");
    for c in clients.values().filter(|c| c.attached) {
        c.send_out(seq.as_bytes());
    }
    if std::env::var("KEEPTTY_NO_PBCOPY").is_err() {
        let Some((prog, args)) = clipboard_cmd() else { return };
        if let Ok(mut child) = std::process::Command::new(prog)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Server {
    fn new(p: Paths, tx: Sender<Msg>) -> Server {
        let now = Instant::now();
        let archiver = crate::history::Archiver::start(p.home.clone());
        Server {
            p,
            tx,
            sessions: Vec::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            next_pane: 1,
            next_window: 1,
            next_session: 0,
            next_client: 1,
            next_gen: 1,
            dirty_render: false,
            dirty_state: false,
            quit: false,
            forget_on_quit: false,
            archiver,
            usage: Default::default(),
            last_render: now,
            last_fast: now,
            last_slow: now,
            last_save: now,
            started: now,
            fg_rgb: None,
            bg_rgb: None,
            caffeinate: None,
            opts: HashMap::new(),
            buffers: Vec::new(),
            waits: HashMap::new(),
            env: Default::default(),
            pending_env: Vec::new(),
            relay: None,
            pending_keyless: None,
            upgraded: None,
            upgrade_to: None,
            handing_over: false,
            handoff_relay: None,
            undo_lanes: Default::default(),
            undo_held: Vec::new(),
            marked: None,
            typed_cmds: Vec::new(),
        }
    }

    fn run_loop(&mut self, rx: Receiver<Msg>) {
        loop {
            let wait = if self.dirty_render { Duration::from_millis(4) } else { Duration::from_millis(50) };
            match rx.recv_timeout(wait) {
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            for _ in 0..512 {
                match rx.try_recv() {
                    Ok(m) => self.handle(m),
                    Err(_) => break,
                }
            }
            self.timers();
            if self.dirty_render && self.last_render.elapsed() >= Duration::from_millis(8) {
                self.render_all();
            }
            if let Some(to) = self.upgrade_to.take() {
                // Only returns if the new binary couldn't be started.
                self.do_upgrade(&to, &rx);
            }
            if self.quit {
                break;
            }
        }
    }

    pub fn handle(&mut self, m: Msg) {
        if let Msg::Output(id, gen, data) = m {
            return self.on_output(id, gen, &data);
        }
        self.handle_event(m);
        self.note_focus();
    }

    fn handle_event(&mut self, m: Msg) {
        match m {
            Msg::Output(..) => {}
            Msg::Keyless(e) => self.on_keyless(e),
            Msg::Undo(d) => self.on_undo(d),
            Msg::Exited(id, gen, code) => {
                if self.panes.get(&id).is_some_and(|p| p.gen == gen) {
                    log!("pane %{id} exited ({code})");
                    self.close_pane(id);
                }
            }
            Msg::Conn(s) => self.on_conn(s),
            Msg::Frame(cid, kind, data) => self.on_frame(cid, kind, data),
            Msg::Gone(cid) => {
                if let Some(c) = self.clients.remove(&cid) {
                    if let Some(id) = c.passthrough {
                        self.passthrough_gone(id);
                    }
                    self.dirty_render = true;
                }
            }
            Msg::Usage(u) => {
                self.usage = *u;
                self.dirty_render = true;
            }
            Msg::Settle(done) => self.archiver.then(move || {
                let _ = done.send(());
            }),
            Msg::Found(cid, q, hits, convos) => self.on_found(cid, q, hits, convos),
            Msg::Signal(s) => {
                if s == libc::SIGHUP {
                    self.save_state();
                } else {
                    log!("signal {s}: saving and stopping (sessions will be restored next start)");
                    self.quit = true;
                }
            }
        }
    }

    // ---------- connections ----------

    fn on_conn(&mut self, stream: UnixStream) {
        let id = self.next_client;
        self.next_client += 1;
        let (ctx, crx) = unbounded::<Vec<u8>>();
        let Ok(mut w) = stream.try_clone() else { return };
        std::thread::spawn(move || {
            for buf in crx {
                if w.write_all(&buf).is_err() {
                    break;
                }
            }
            let _ = w.shutdown(std::net::Shutdown::Both);
        });
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut r = stream;
            while let Ok(Some((k, d))) = proto::read_frame(&mut r) {
                if tx.send(Msg::Frame(id, k, d)).is_err() {
                    break;
                }
            }
            let _ = tx.send(Msg::Gone(id));
        });
        self.clients.insert(id, Client::new(id, ctx));
    }

    fn on_frame(&mut self, cid: u32, kind: u8, data: Vec<u8>) {
        match kind {
            proto::INPUT => self.on_input(cid, &data),
            proto::JSON => {
                let Ok(v) = serde_json::from_slice::<Value>(&data) else { return };
                match v["op"].as_str().unwrap_or("") {
                    "attach" if self.handing_over => {
                        self.clients.remove(&cid); // it tries again, and gets the new server
                    }
                    "attach" => {
                        self.attach(cid, &v);
                        // From here on this server gets what is typed (see `Link` in client.rs).
                        if let Some(c) = self.clients.get(&cid) {
                            c.send_json(json!({ "op": "attached" }));
                        }
                    }
                    // `keeptty search`, `history`, `replay` and `export` wait for this.
                    "cmd" if v["args"][0] == "settle" => {
                        if let Some(tx) = self.clients.remove(&cid).map(|c| c.tx.clone()) {
                            self.archiver.then(move || {
                                let _ = tx.send(proto::json(&json!({ "op": "result", "code": 0, "out": "" })));
                            });
                        }
                    }
                    "cmd" => {
                        let (code, out) = self.command(&v);
                        if let Some(c) = self.clients.remove(&cid) {
                            c.send_json(json!({ "op": "result", "code": code, "out": out }));
                        }
                    }
                    "tmux" => {
                        // `None`: the reply comes later (tmux `wait-for`).
                        if let Some((code, out, err)) = self.tmux(cid, &v) {
                            if let Some(c) = self.clients.remove(&cid) {
                                c.send_json(json!({ "op": "result", "code": code, "out": out, "err": err }));
                            }
                        }
                    }
                    "hook" => {
                        self.on_hook(&v);
                        let id = v["pane"].as_str().and_then(pane_ref).unwrap_or(0);
                        if self.undo_holds(id, v["event"].as_str().unwrap_or("")) {
                            self.undo_held.push((cid, id, Instant::now()));
                            return;
                        }
                        if let Some(c) = self.clients.remove(&cid) {
                            c.send_json(json!({ "op": "result", "code": 0, "out": "" }));
                        }
                    }
                    "resize" => {
                        let cols = v["cols"].as_u64().unwrap_or(80).clamp(10, 1000) as u16;
                        let rows = v["rows"].as_u64().unwrap_or(24).clamp(3, 1000) as u16;
                        if let Some(id) = self.clients.get(&cid).and_then(|c| c.passthrough) {
                            self.passthrough_resize(cid, id, cols, rows);
                        } else if let Some(c) = self.clients.get_mut(&cid) {
                            c.cols = cols;
                            c.rows = rows;
                            c.prev = None;
                            let s = c.session.clone();
                            self.size_session(&s, cols, rows - 1);
                        }
                        self.dirty_render = true;
                    }
                    "detach" => self.detach(cid, "detached"),
                    // Back from `Ctrl-b C-z`: the terminal was put back, so draw everything.
                    "resume" => {
                        if let Some(c) = self.clients.get_mut(&cid) {
                            c.suspended = false;
                            c.prev = None;
                            c.sent = Sent::default();
                        }
                        self.dirty_render = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub fn detach(&mut self, cid: u32, msg: &str) {
        if let Some(c) = self.clients.remove(&cid) {
            c.send_json(json!({ "op": "exit", "msg": msg }));
        }
    }

    fn attach(&mut self, cid: u32, v: &Value) {
        if v["version"].as_u64() != Some(proto::VERSION) {
            self.detach(
                cid,
                &format!(
                    "this keeptty ({}) and the running server ({}) don't match. Run `keeptty upgrade` to move your sessions to this keeptty without stopping them.",
                    v["version"], proto::VERSION
                ),
            );
            return;
        }
        if v["passthrough"].is_string() {
            return self.attach_passthrough(cid, v);
        }
        let cols = v["cols"].as_u64().unwrap_or(80).clamp(10, 1000) as u16;
        let rows = v["rows"].as_u64().unwrap_or(24).clamp(3, 1000) as u16;
        let cwd = v["cwd"].as_str().map(String::from).unwrap_or_else(shell::home);
        let want = v["session"].as_str().map(String::from);
        let name = match want {
            Some(n) if self.sessions.iter().any(|s| s.name == n) => n,
            Some(n) => {
                if let Err(e) = self.new_session(&n, &cwd, cols, rows - 1, None) {
                    self.detach(cid, &format!("could not start a shell: {e}"));
                    return;
                }
                n
            }
            None => match self.sessions.iter().max_by_key(|s| s.last_used) {
                Some(s) => s.name.clone(),
                None => {
                    let n = self.free_session_name();
                    if let Err(e) = self.new_session(&n, &cwd, cols, rows - 1, None) {
                        self.detach(cid, &format!("could not start a shell: {e}"));
                        return;
                    }
                    n
                }
            },
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.attached = true;
            c.cols = cols;
            c.rows = rows;
            c.session = name.clone();
            c.prev = None;
            c.can_suspend = v["suspend"] == true;
            c.tty = v["tty"].as_str().unwrap_or("").to_string();
        }
        self.size_session(&name, cols, rows - 1);
        if let Some(s) = self.sessions.iter_mut().find(|s| s.name == name) {
            s.last_used = Instant::now();
        }
        self.mark_visible_seen();
        log!("client {cid} attached to {name} at {cols}x{rows}");
        self.dirty_render = true;
    }

    pub fn free_session_name(&self) -> String {
        if !self.sessions.iter().any(|s| s.name == "main") {
            return "main".into();
        }
        (1..).map(|i| i.to_string()).find(|n| !self.sessions.iter().any(|s| &s.name == n)).unwrap()
    }

    // ---------- sessions, windows, panes ----------

    pub fn spawn_pane(&mut self, id: u32, cols: u16, rows: u16, cwd: String) -> anyhow::Result<()> {
        persist::remove_pane_files(&self.p.panes, id);
        let mut p = Pane::new(id, cols, rows, cwd);
        p.extra_env = std::mem::take(&mut self.pending_env);
        if let Some(mut rule) = self.take_keyless() {
            let env = self.keyless_env(id, &mut rule);
            if env.is_empty() {
                anyhow::bail!("keyless: the relay didn't start (see keepttyd.log)");
            }
            p.extra_env.extend(env);
            p.keyless = Some(rule);
        }
        p.journal = Journal::open(&self.p.panes, id, 0).ok();
        if let Some(j) = &p.journal {
            let _ = j.write_key(&p.term);
        }
        self.next_gen += 1;
        p.spawn(&self.p, self.tx.clone(), self.next_gen)?;
        self.panes.insert(id, p);
        self.dirty_state = true;
        Ok(())
    }

    pub fn new_session(&mut self, name: &str, cwd: &str, cols: u16, rows: u16, cmd: Option<String>) -> anyhow::Result<u32> {
        let pid = self.next_pane;
        self.next_pane += 1;
        self.spawn_pane(pid, cols, rows, cwd.into())?;
        if let Some(c) = cmd {
            self.panes.get_mut(&pid).unwrap().pending_input = Some(c);
        }
        let wid = self.next_window;
        self.next_window += 1;
        let sid = self.next_session;
        self.next_session += 1;
        self.sessions.push(Session {
            id: sid,
            name: name.into(),
            windows: vec![Window::new(wid, pid)],
            active: 0,
            cols,
            rows,
            last_used: Instant::now(),
            recent: vec![],
        });
        Ok(pid)
    }

    pub fn new_window(&mut self, si: usize, cwd: &str, cmd: Option<String>) -> anyhow::Result<u32> {
        let s = &self.sessions[si];
        self.inherit_keyless(s.windows[s.active].active);
        let (cols, rows) = (self.sessions[si].cols, self.sessions[si].rows);
        let pid = self.next_pane;
        self.next_pane += 1;
        self.spawn_pane(pid, cols, rows, cwd.into())?;
        if let Some(c) = cmd {
            self.panes.get_mut(&pid).unwrap().pending_input = Some(c);
        }
        let wid = self.next_window;
        self.next_window += 1;
        let s = &mut self.sessions[si];
        s.windows.push(Window::new(wid, pid));
        s.active = s.windows.len() - 1;
        self.dirty_render = true;
        Ok(pid)
    }

    /// Splits `target`'s pane; the new pane starts in the same folder.
    pub fn split(&mut self, target: u32, dir: Dir, cwd: Option<String>, cmd: Option<String>) -> anyhow::Result<u32> {
        let (si, wi) = self.find_pane(target).ok_or_else(|| anyhow::anyhow!("no pane %{target}"))?;
        let cwd = cwd.unwrap_or_else(|| self.pane_cwd(target));
        self.inherit_keyless(target);
        let id = self.next_pane;
        self.next_pane += 1;
        let (cols, rows) = (self.sessions[si].cols, self.sessions[si].rows);
        let w = &mut self.sessions[si].windows[wi];
        w.zoomed = false;
        w.layout.split(target, dir, id);
        let mut rects = vec![];
        w.layout.rects(Rect { x: 0, y: 0, w: cols, h: rows }, &mut rects);
        let r = rects.iter().find(|r| r.0 == id).map(|r| r.1).unwrap_or(Rect { x: 0, y: 0, w: cols, h: rows });
        if let Err(e) = self.spawn_pane(id, r.w, r.h, cwd) {
            let w = &mut self.sessions[si].windows[wi];
            w.layout = std::mem::replace(&mut w.layout, Node::Leaf { pane: target }).remove(id).unwrap_or(Node::Leaf { pane: target });
            return Err(e);
        }
        if let Some(c) = cmd {
            self.panes.get_mut(&id).unwrap().pending_input = Some(c);
        }
        self.sessions[si].windows[wi].active = id;
        self.relayout(si);
        self.dirty_render = true;
        Ok(id)
    }

    /// The pane's live working folder (asks the OS, so a `cd` a moment ago counts).
    pub fn pane_cwd(&self, id: u32) -> String {
        let Some(p) = self.panes.get(&id) else { return shell::home() };
        let pid = p.fg.as_ref().map(|f| f.pid).or(p.shell_pid);
        pid.and_then(procinfo::cwd_of).unwrap_or_else(|| p.cwd.clone())
    }

    pub fn find_pane(&self, id: u32) -> Option<(usize, usize)> {
        for (si, s) in self.sessions.iter().enumerate() {
            for (wi, w) in s.windows.iter().enumerate() {
                if w.layout.contains(id) {
                    return Some((si, wi));
                }
            }
        }
        None
    }

    pub fn close_pane(&mut self, id: u32) {
        self.passthrough_closing(id);
        if self.panes.get(&id).is_some_and(|p| p.undo.open) {
            self.undo_end(id);
        }
        if let Some(mut p) = self.panes.remove(&id) {
            self.keyless_forget(&p.keyless);
            p.hangup();
            self.archive_pane(&mut p, true);
        }
        persist::remove_pane_files(&self.p.panes, id);
        self.unlink_pane(id);
    }

    /// Remembers which pane, window and session were used last, for `Ctrl-b ;`, `l` and `L`,
    /// and for where to go when one closes. Called after everything that may have moved.
    pub fn note_focus(&mut self) {
        fn front(v: &mut Vec<u32>, id: u32) -> bool {
            let moved = v.first() != Some(&id);
            if moved {
                v.retain(|&x| x != id);
                v.insert(0, id);
            }
            moved
        }
        for s in self.sessions.iter_mut() {
            for w in s.windows.iter_mut() {
                front(&mut w.recent, w.active);
            }
            if let Some(w) = s.windows.get(s.active) {
                front(&mut s.recent, w.id);
            }
        }
        for c in self.clients.values_mut().filter(|c| c.attached && c.passthrough.is_none()) {
            if let Some(s) = self.sessions.iter_mut().find(|s| s.name == c.session) {
                if front(&mut c.recent, s.id) {
                    s.last_used = Instant::now();
                }
            }
        }
    }

    /// Takes a pane out of its window without stopping it (tmux break-pane / join-pane
    /// move it elsewhere next). The pane used before it becomes active; an emptied window
    /// closes; an emptied session closes and its clients move to the most recently used one.
    pub fn unlink_pane(&mut self, id: u32) {
        self.note_focus();
        if let Some((si, wi)) = self.find_pane(id) {
            let w = &mut self.sessions[si].windows[wi];
            let before = w.layout.leaves();
            let layout = std::mem::replace(&mut w.layout, Node::Leaf { pane: 0 });
            match layout.remove(id) {
                Some(n) => {
                    w.layout = n;
                    if w.active == id {
                        let i = before.iter().position(|&x| x == id).unwrap_or(0);
                        w.active = w.last_pane().unwrap_or(before[if i > 0 { i - 1 } else { 1 }]);
                    }
                    w.zoomed = false;
                    self.relayout(si);
                }
                None => {
                    self.take_window(si, wi);
                    self.close_if_empty(si, None);
                }
            }
        }
        self.dirty_state = true;
        self.dirty_render = true;
    }

    /// Takes window `wi` out of session `si`. If it was the active one, the window used
    /// before it is active next, else the one to its left.
    pub fn take_window(&mut self, si: usize, wi: usize) -> Window {
        self.note_focus();
        let s = &mut self.sessions[si];
        let next = if wi != s.active { s.active } else { s.last_window().unwrap_or(if wi > 0 { wi - 1 } else { 1 }) };
        s.active = if next > wi { next - 1 } else { next };
        s.windows.remove(wi)
    }

    /// Closes session `si` if it has no windows left. Its clients go to `next`, or to the
    /// most recently used session.
    pub fn close_if_empty(&mut self, si: usize, next: Option<String>) {
        if !self.sessions[si].windows.is_empty() {
            return;
        }
        let name = self.sessions.remove(si).name;
        let next = next.or_else(|| self.sessions.iter().max_by_key(|s| s.last_used).map(|s| s.name.clone()));
        let ids: Vec<u32> = self.clients.values().filter(|c| c.attached && c.session == name).map(|c| c.id).collect();
        for cid in ids {
            match &next {
                Some(n) => {
                    let c = self.clients.get_mut(&cid).unwrap();
                    c.session = n.clone();
                    c.prev = None;
                    let (cols, rows) = (c.cols, c.rows);
                    self.size_session(n, cols, rows - 1);
                }
                None => self.detach(cid, "exited"),
            }
        }
    }

    /// Stops what runs in a pane and starts a new shell in it, in the same folder.
    pub fn respawn(&mut self, id: u32) -> Result<(), String> {
        let cwd = self.pane_cwd(id);
        if self.panes.get(&id).is_some_and(|p| p.undo.open) {
            self.undo_end(id);
        }
        let old = self.panes.get(&id).ok_or("pane is gone")?.keyless.clone();
        self.keyless_forget(&old);
        let mut env = vec![];
        let mut rule = old;
        if let Some(r) = rule.as_mut() {
            env = self.keyless_env(id, r);
            if env.is_empty() {
                return Err("keyless: the relay didn't start (see keepttyd.log)".into());
            }
        }
        self.next_gen += 1;
        let gen = self.next_gen;
        let p = self.panes.get_mut(&id).ok_or("pane is gone")?;
        p.hangup();
        p.keyless = rule;
        p.extra_env.extend(env);
        p.cwd = cwd;
        p.fg = None;
        p.agent = None;
        p.resume = None;
        p.restored = None;
        p.rerun = None;
        p.pending_input = None;
        p.pending_keys.clear();
        p.travel = None;
        p.sel = None;
        p.scroll_mode = false;
        self.dirty_state = true;
        self.feed_pane(id, b"\x1b[?1049l\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[=0;1u\x1b[0m\x1b[?25h\x1b[r\x1b[H\x1b[2J");
        self.panes.get_mut(&id).ok_or("pane is gone")?.spawn(&self.p, self.tx.clone(), gen).map_err(|e| e.to_string())
    }

    pub fn size_session(&mut self, name: &str, cols: u16, rows: u16) {
        let Some(si) = self.sessions.iter().position(|s| s.name == name) else { return };
        let s = &mut self.sessions[si];
        if s.cols != cols || s.rows != rows {
            s.cols = cols;
            s.rows = rows;
            self.dirty_state = true;
        }
        self.relayout(si);
    }

    pub fn window_rects(w: &Window, area: Rect) -> Vec<(u32, Rect)> {
        if w.zoomed {
            return vec![(w.active, area)];
        }
        Self::layout_rects(w, area)
    }

    /// Every pane's rectangle from the layout (ignoring zoom), less its title line if the
    /// window shows titles.
    pub fn layout_rects(w: &Window, area: Rect) -> Vec<(u32, Rect)> {
        let mut v = vec![];
        w.layout.rects(area, &mut v);
        if let Some(top) = w.header() {
            for (_, r) in v.iter_mut() {
                if r.h >= 2 {
                    if top {
                        r.y += 1;
                    }
                    r.h -= 1;
                }
            }
        }
        v
    }

    pub fn window_borders(w: &Window, area: Rect) -> Vec<Border> {
        let mut v = vec![];
        if !w.zoomed {
            w.layout.borders(area, &mut vec![], &mut v);
        }
        v
    }

    /// Gives every pane in a session the size its layout says.
    pub fn relayout(&mut self, si: usize) {
        // A pane attached with `keeptty attach -p` keeps that window's size.
        let pt: HashMap<u32, (u16, u16)> = self.clients.values().filter_map(|c| c.passthrough.map(|id| (id, (c.cols, c.rows)))).collect();
        let s = &self.sessions[si];
        let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
        let mut sizes = vec![];
        for w in &s.windows {
            let mut v = Self::layout_rects(w, area);
            if w.zoomed {
                for r in v.iter_mut() {
                    if r.0 == w.active {
                        r.1 = area;
                    }
                }
            }
            sizes.extend(v);
        }
        for (id, r) in sizes {
            if let Some(p) = self.panes.get_mut(&id) {
                let (w, h) = pt.get(&id).copied().unwrap_or((r.w, r.h));
                p.resize(w, h);
            }
        }
        self.dirty_render = true;
    }

    // ---------- pane output ----------

    fn on_output(&mut self, id: u32, gen: u64, data: &[u8]) {
        if self.panes.get(&id).is_none_or(|p| p.gen != gen) {
            return;
        }
        // Keyless: real keys never reach the screen or the history.
        let data = self.mask_output(id, data);
        self.feed_pane(id, &data);
    }

    pub fn feed_pane(&mut self, id: u32, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Some(c) = self.clients.values().find(|c| c.passthrough == Some(id)) {
            c.send_out(data);
        }
        let Some(p) = self.panes.get_mut(&id) else { return };
        let mut oscs = vec![];
        p.feed(data, &mut oscs);
        let events = p.take_events();
        self.dirty_render = true;
        for e in events {
            self.on_term_event(id, e);
        }
        for o in oscs {
            self.on_osc(id, o);
        }
    }

    fn on_term_event(&mut self, id: u32, e: Event) {
        // With `keeptty attach -p` the real terminal sees the program's queries and answers
        // them itself; keeptty answering too would type a second reply into the program.
        let answered = self.passthrough_of(id).is_some();
        let Some(p) = self.panes.get_mut(&id) else { return };
        match e {
            Event::Title(t) => p.title = t,
            Event::ResetTitle => p.title.clear(),
            Event::PtyWrite(_) | Event::ColorRequest(..) | Event::TextAreaSizeRequest(_) if answered => {}
            Event::PtyWrite(s) => p.write(s.as_bytes()),
            Event::ClipboardStore(_, text) => self.copied(&text),
            Event::ColorRequest(idx, f) => {
                let rgb = match idx {
                    256 => self.fg_rgb.unwrap_or(Rgb { r: 229, g: 229, b: 229 }),
                    257 => self.bg_rgb.unwrap_or(Rgb { r: 0, g: 0, b: 0 }),
                    258 => self.fg_rgb.unwrap_or(Rgb { r: 229, g: 229, b: 229 }),
                    i => xterm_color(i.min(255)),
                };
                p.write(f(rgb).as_bytes());
            }
            Event::TextAreaSizeRequest(f) => {
                let ws = WindowSize { num_lines: p.rows, num_cols: p.cols, cell_width: 8, cell_height: 16 };
                p.write(f(ws).as_bytes());
            }
            Event::Bell if p.agent.is_none() => {
                if !self.pane_visible(id) {
                    if let Some((si, wi)) = self.find_pane(id) {
                        self.sessions[si].windows[wi].bell = true;
                    }
                }
            }
            Event::Bell => {
                if let Some(a) = p.agent.as_mut() {
                    if !a.explicit && a.state != Some(State::Blocked) {
                        let before = a.waiting();
                        a.set_state(Some(State::Blocked), Some("rang the bell".into()));
                        self.agent_changed(id, before);
                    }
                }
            }
            _ => {}
        }
    }

    fn on_osc(&mut self, id: u32, o: Osc) {
        let Some(p) = self.panes.get_mut(&id) else { return };
        match o {
            Osc::Cwd(path) => {
                if p.cwd != path {
                    p.cwd = path;
                    self.dirty_state = true;
                }
            }
            Osc::Notify(text) => {
                if let Some(a) = p.agent.as_mut() {
                    let before = a.waiting();
                    let st = if text.to_lowercase().contains("waiting for your input") { State::Done } else { State::Blocked };
                    a.set_state(Some(st), Some(text));
                    self.agent_changed(id, before);
                } else if !self.pane_visible(id) {
                    self.notify_user(&format!("pane %{id}: {text}"));
                }
            }
            Osc::Status(body) => {
                log!("pane %{id}: OSC 7501 {body}");
                if let Some((st, msg)) = agent::parse_7501(&body) {
                    let kind = p.fg.as_ref().and_then(|f| agent::detect(&f.args)).unwrap_or("agent");
                    let cwd = p.cwd.clone();
                    let a = p.agent.get_or_insert_with(|| Agent::new(kind, 0, "", &cwd));
                    let before = a.waiting();
                    a.explicit = true;
                    a.set_state(st, msg);
                    self.agent_changed(id, before);
                }
            }
            Osc::StatusQuery => p.write(b"\x1b]7501;?\x1b\\"),
            Osc::Resume(body) => {
                if let Some((time, r)) = agent::parse_7577(&body, &p.token, p.resume_time) {
                    p.resume_time = time;
                    p.resume = r;
                    self.dirty_state = true;
                }
            }
        }
    }

    // ---------- agents ----------

    /// Is this pane on screen in some attached client right now?
    pub fn pane_visible(&self, id: u32) -> bool {
        self.clients.values().filter(|c| c.attached && !c.suspended).any(|c| {
            self.sessions.iter().find(|s| s.name == c.session).is_some_and(|s| {
                let w = &s.windows[s.active];
                if w.zoomed {
                    w.active == id
                } else {
                    w.layout.contains(id)
                }
            })
        })
    }

    /// Is this the pane someone is typing in?
    pub fn pane_focused(&self, id: u32) -> bool {
        self.clients.values().filter(|c| c.attached).any(|c| {
            self.sessions.iter().find(|s| s.name == c.session).is_some_and(|s| s.windows[s.active].active == id)
        })
    }

    pub fn mark_visible_seen(&mut self) {
        let shown: Vec<String> = self.clients.values().filter(|c| c.attached && !c.suspended).map(|c| c.session.clone()).collect();
        for s in self.sessions.iter_mut().filter(|s| shown.contains(&s.name)) {
            if let Some(w) = s.windows.get_mut(s.active) {
                w.bell = false;
            }
        }
        let focused: Vec<u32> = self.panes.keys().copied().filter(|&id| self.pane_focused(id)).collect();
        for id in focused {
            if let Some(a) = self.panes.get_mut(&id).and_then(|p| p.agent.as_mut()) {
                if a.state != Some(State::Blocked) {
                    a.seen = true;
                }
            }
        }
    }

    /// Something in this window waits for you: an agent, or a bell.
    pub fn alert(&self, w: &Window) -> bool {
        w.bell || w.layout.leaves().iter().any(|id| self.panes.get(id).and_then(|p| p.agent.as_ref()).is_some_and(|a| a.waiting()))
    }

    pub fn agent_changed(&mut self, id: u32, was_waiting: bool) {
        self.dirty_render = true;
        let focused = self.pane_focused(id);
        let visible = self.pane_visible(id);
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(a) = p.agent.as_mut() else { return };
        if focused && a.state != Some(State::Blocked) {
            a.seen = true;
        }
        if a.waiting() && !was_waiting && !visible {
            let text = format!(
                "%{id} {} {}{}",
                a.kind,
                a.state.map(|s| s.label()).unwrap_or(""),
                a.msg.as_ref().map(|m| format!(": {m}")).unwrap_or_default()
            );
            self.notify_user(&text);
        }
        self.undo_state(id);
    }

    pub fn notify_user(&self, text: &str) {
        let attached: Vec<&Client> = self.clients.values().filter(|c| c.attached).collect();
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if !attached.is_empty() {
            let seq = format!("\x1b]9;keeptty {clean}\x07");
            for c in attached {
                c.send_out(seq.as_bytes());
            }
        } else if std::env::var("KEEPTTY_NO_NOTIFY").is_err() && crate::config::get().notify {
            let script = format!(
                "display notification \"{}\" with title \"keeptty\"",
                clean.replace('\\', "\\\\").replace('"', "\\\"")
            );
            // macOS: Notification Center; Linux: notify-send (libnotify), when installed.
            let spawned = if cfg!(target_os = "macos") {
                std::process::Command::new("osascript").args(["-e", &script]).spawn()
            } else {
                std::process::Command::new("notify-send")
                    .args(["keeptty", &clean])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
            };
            if let Ok(mut c) = spawned {
                std::thread::spawn(move || {
                    let _ = c.wait();
                });
            }
        }
    }

    fn on_hook(&mut self, v: &Value) {
        let Some(id) = v["pane"].as_str().and_then(pane_ref) else { return };
        let event = v["event"].as_str().unwrap_or("");
        log!("pane %{id}: hook {event}");
        let data = &v["data"];
        let Some(p) = self.panes.get_mut(&id) else { return };
        if event == "SessionEnd" {
            p.agent = None;
            self.dirty_render = true;
            return;
        }
        let cwd = data["cwd"].as_str().unwrap_or(&p.cwd).to_string();
        if p.agent.as_ref().is_none_or(|a| a.kind != "claude") {
            p.agent = Some(Agent::new("claude", 0, "", &cwd));
        }
        let a = p.agent.as_mut().unwrap();
        let before = a.waiting();
        a.explicit = true;
        if let Some(sid) = data["session_id"].as_str() {
            if a.session_id.as_deref() != Some(sid) {
                a.session_id = Some(sid.to_string());
                a.id_source = "claude hook".into();
                self.dirty_state = true;
            }
        }
        match event {
            "SessionStart" => a.set_state(Some(State::Idle), None),
            // These two tools ask you something. Claude's own notice of it comes 6 seconds later.
            "PreToolUse" if data["tool_name"] == "AskUserQuestion" => {
                let q = data["tool_input"]["questions"][0]["question"].as_str().unwrap_or("Claude has a question");
                a.set_state(Some(State::Blocked), Some(q.to_string()));
            }
            "PreToolUse" if data["tool_name"] == "ExitPlanMode" => a.set_state(Some(State::Blocked), Some("Claude's plan is ready".into())),
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => a.set_state(Some(State::Working), None),
            "Notification" => {
                let m = data["message"].as_str().unwrap_or("needs your attention").to_string();
                let st = if m.to_lowercase().contains("waiting for your input") { State::Done } else { State::Blocked };
                // Already known, with the question itself: keep that.
                let own = |m: &str| m.starts_with("Claude needs your") || m.starts_with("Claude Code needs");
                let known = a.state == Some(st) && (st == State::Done || a.msg.as_deref().is_some_and(|m| !own(m)));
                if !known {
                    a.set_state(Some(st), Some(m));
                }
            }
            "Stop" => a.set_state(Some(State::Done), None),
            _ => {}
        }
        self.undo_hook(id, event, data);
        self.agent_changed(id, before);
    }

    /// Agents that never report their own state: "working" while printing, "idle" after.
    fn guess_agent_states(&mut self) {
        let mut changed = vec![];
        for (id, p) in self.panes.iter_mut() {
            let quiet = p.last_output.elapsed();
            if let Some(a) = p.agent.as_mut() {
                if a.explicit {
                    continue;
                }
                if quiet < Duration::from_millis(1500) && a.state != Some(State::Working) && a.state != Some(State::Blocked) {
                    a.set_state(Some(State::Working), None);
                    changed.push(*id);
                } else if quiet > Duration::from_secs(4) && a.state == Some(State::Working) {
                    a.set_state(Some(State::Idle), None);
                    changed.push(*id);
                }
            }
        }
        if !changed.is_empty() {
            self.dirty_render = true;
        }
        for id in changed {
            self.undo_state(id);
        }
    }

    fn refresh_procs(&mut self) {
        let snap = procinfo::snapshot();
        let mut taken: HashSet<String> =
            self.panes.values().filter_map(|p| p.agent.as_ref().and_then(|a| a.session_id.clone())).collect();
        let mut dirty = false;
        for p in self.panes.values_mut() {
            if !p.alive {
                continue;
            }
            let Some(shell) = p.shell_pid else { continue };
            if let Some(cwd) = procinfo::cwd_of(shell) {
                if cwd != p.cwd {
                    p.cwd = cwd;
                    dirty = true;
                }
            }
            let g = p.master_fd().and_then(procinfo::fg_pgrp);
            match g {
                Some(g) if g != shell => {
                    let leader = snap.get(&g).or_else(|| snap.values().find(|x| x.pgid == g));
                    let Some(pr) = leader else { continue };
                    let name = procinfo::program_name(&pr.args);
                    if p.fg.as_ref().is_none_or(|f| f.pid != pr.pid) {
                        dirty = true;
                    }
                    p.fg = Some(Fg { pid: pr.pid, name, args: pr.args.clone() });
                    p.restored = None;
                    match agent::detect(&pr.args) {
                        Some(kind) => {
                            let acwd = procinfo::cwd_of(pr.pid).unwrap_or_else(|| p.cwd.clone());
                            let replace = match &p.agent {
                                Some(a) => a.kind != kind || (a.pid != 0 && a.pid != pr.pid),
                                None => true,
                            };
                            if replace {
                                p.agent = Some(Agent::new(kind, pr.pid, &pr.args, &acwd));
                                dirty = true;
                            }
                            let a = p.agent.as_mut().unwrap();
                            if a.pid == 0 {
                                a.pid = pr.pid;
                                a.args = pr.args.clone();
                                if a.session_id.is_none() {
                                    if let Some(id) = agent::flag_session_id(&pr.args) {
                                        a.session_id = Some(id);
                                        a.id_source = "command line".into();
                                    }
                                }
                            }
                            a.cwd = acwd;
                            let mut kids: Vec<String> = vec![];
                            for d in procinfo::descendants(&snap, a.pid) {
                                if let Some(l) = agent::label_child(&d.args) {
                                    if !kids.contains(&l) {
                                        kids.push(l);
                                    }
                                }
                            }
                            kids.truncate(6);
                            a.children = kids;
                            if a.kind == "claude" && a.session_id.is_none() {
                                if let Some(id) = agent::claude_session_from_files(&a.cwd, a.first_seen, &taken) {
                                    taken.insert(id.clone());
                                    a.session_id = Some(id);
                                    a.id_source = "newest transcript (a guess)".into();
                                    dirty = true;
                                }
                            }
                        }
                        None => {
                            if p.agent.is_some() {
                                p.agent = None;
                                dirty = true;
                            }
                        }
                    }
                }
                _ => {
                    if p.fg.take().is_some() {
                        dirty = true;
                    }
                    // The command typed after a restore didn't start anything: give up on it.
                    let offered = p.pending_input.is_some() || p.rerun.is_some();
                    if p.restored.is_some() && !offered && p.spawned_at.elapsed() > Duration::from_secs(30) {
                        p.restored = None;
                        dirty = true;
                    }
                    // A Claude that ended before this check ever saw it is known only from its hooks. It
                    // ran before `snap` was taken, so if it isn't below the shell (in the background),
                    // it's gone. Other agents without a process speak for themselves (OSC 7501).
                    let gone = |a: &Agent| {
                        a.kind == "claude" && !procinfo::descendants(&snap, shell).iter().any(|d| agent::detect(&d.args) == Some("claude"))
                    };
                    if p.agent.as_ref().is_some_and(|a| a.pid != 0 || gone(a)) {
                        p.agent = None;
                        dirty = true;
                    }
                }
            }
        }
        if dirty {
            self.dirty_state = true;
            self.dirty_render = true;
        }
    }

    fn keep_awake(&mut self) {
        let working = self.panes.values().any(|p| p.agent.as_ref().is_some_and(|a| a.state == Some(State::Working)));
        // `caffeinate` is macOS only; elsewhere keep_awake does nothing (yet).
        if working
            && cfg!(target_os = "macos")
            && self.caffeinate.is_none()
            && std::env::var("KEEPTTY_NO_CAFFEINATE").is_err()
            && crate::config::get().keep_awake
        {
            self.caffeinate = std::process::Command::new("caffeinate")
                .args(["-i", "-w", &std::process::id().to_string()])
                .spawn()
                .ok();
        } else if !working {
            if let Some(mut c) = self.caffeinate.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    // ---------- timers ----------

    fn timers(&mut self) {
        self.undo_release();
        // Keyless: output held back as a possible start of a real key goes out after 30 ms.
        let due: Vec<u32> = self
            .panes
            .values()
            .filter(|p| !p.mask.hold.is_empty() && p.mask_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(30)))
            .map(|p| p.id)
            .collect();
        for id in due {
            let held = self.panes.get_mut(&id).map(|p| {
                p.mask_at = None;
                p.mask.flush()
            });
            if let Some(b) = held {
                self.feed_pane(id, &b);
            }
        }
        let mut typed = vec![];
        for p in self.panes.values_mut() {
            p.check_sync_timeout();
            if !p.settled {
                let ready = p.first_output.is_some() && p.last_output.elapsed() >= Duration::from_millis(400);
                p.settled = ready || p.spawned_at.elapsed() >= Duration::from_secs(8);
            }
            if p.settled && p.pending_input.is_some() {
                let cmd = p.pending_input.take().unwrap();
                p.write(format!("{cmd}\r").as_bytes());
                typed.push((p.id, cmd));
            }
            if p.settled && !p.pending_keys.is_empty() {
                let keys = std::mem::take(&mut p.pending_keys);
                p.write(&keys);
                typed.push((p.id, String::from_utf8_lossy(&keys).trim_end().to_string()));
            }
        }
        for (id, cmd) in typed {
            log!("pane %{id}: typed `{cmd}`");
        }
        if self.last_fast.elapsed() >= Duration::from_millis(250) {
            self.last_fast = Instant::now();
            self.guess_agent_states();
            self.undo_interrupts();
            let expired = self.clients.values_mut().any(|c| {
                let e = c.flash.as_ref().is_some_and(|f| f.1.elapsed() > Duration::from_secs(4));
                if e {
                    c.flash = None;
                }
                e
            });
            if expired | self.over_tick() {
                self.dirty_render = true;
            }
        }
        if self.last_slow.elapsed() >= Duration::from_secs(1) {
            self.last_slow = Instant::now();
            self.refresh_procs();
            // An agent that exited in the middle of a turn.
            let gone: Vec<u32> = self.panes.values().filter(|p| p.undo.open && p.agent.is_none()).map(|p| p.id).collect();
            for id in gone {
                self.undo_end(id);
            }
            self.keep_awake();
            for p in self.panes.values_mut() {
                let mut ended = None;
                if let Some(j) = p.journal.as_mut() {
                    j.sync();
                    if j.wants_checkpoint() {
                        match j.checkpoint(&p.term) {
                            Err(e) => log!("checkpoint of %{} failed: {e}", p.id),
                            Ok(fin) => {
                                ended = fin;
                                self.dirty_state = true;
                            }
                        }
                    }
                }
                if let Some(fin) = ended.filter(|_| keeps(p)) {
                    self.archiver.save(pane_meta(p, false), fin);
                }
            }
        }
        if self.dirty_state && self.last_save.elapsed() >= Duration::from_secs(2) {
            self.save_state();
        }
    }

    // ---------- drawing ----------

    pub fn render_all(&mut self) {
        self.last_render = Instant::now();
        self.dirty_render = false;
        let ids: Vec<u32> = self.clients.values().filter(|c| c.attached).map(|c| c.id).collect();
        for cid in ids {
            self.render_client(cid);
        }
    }

    pub fn window_name(&self, w: &Window) -> String {
        if let Some(n) = &w.name {
            return n.clone();
        }
        let Some(p) = self.panes.get(&w.active) else { return "?".into() };
        if let Some(a) = &p.agent {
            return a.kind.clone();
        }
        if let Some(f) = &p.fg {
            return f.name.clone();
        }
        procinfo::program_name(&shell::user_shell())
    }

    fn render_client(&mut self, cid: u32) {
        let Some(c) = self.clients.get(&cid) else { return };
        if c.passthrough.is_some() || c.suspended {
            return; // the pane's own output goes to that terminal as it is
        }
        let (cols, rows) = (c.cols, c.rows);
        let Some(si) = self.sessions.iter().position(|s| s.name == c.session) else { return };
        let s = &self.sessions[si];
        let w = &s.windows[s.active];
        let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
        let mut scr = Screen::new(cols, rows);
        let rects = Self::window_rects(w, area);
        for &(id, r) in &rects {
            if let Some(p) = self.panes.get(&id) {
                // tmux `select-pane -P fg=blue`: the pane's default text color.
                let dfg = p.opts.get("window-style").and_then(|st| crate::tmux::style_fg(st));
                match &p.travel {
                    Some(t) => render::blit(&mut scr, &t.term, r, t.sel.as_ref(), dfg),
                    None => render::blit(&mut scr, &p.term, r, p.sel.as_ref(), dfg),
                }
            }
        }
        let active_rect = rects.iter().find(|r| r.0 == w.active).map(|r| r.1).unwrap_or_default();
        for b in Self::window_borders(w, area) {
            let near = |x: u16, y: u16| {
                let a = active_rect;
                let ax = x + 1 >= a.x && x <= a.x + a.w;
                let ay = y + 1 >= a.y && y <= a.y + a.h;
                ax && ay
            };
            match b.dir {
                Dir::H => {
                    for y in b.rect.y..b.rect.y + b.rect.h {
                        let fg = if near(b.pos, y) { C::I(2) } else { C::I(8) };
                        scr.set(b.pos, y, RC::styled('│', fg, C::D, 0));
                    }
                }
                Dir::V => {
                    for x in b.rect.x..b.rect.x + b.rect.w {
                        let fg = if near(x, b.pos) { C::I(2) } else { C::I(8) };
                        scr.set(x, b.pos, RC::styled('─', fg, C::D, 0));
                    }
                }
            }
        }
        // Title lines (tmux pane-border-status): the pane's name in its color, and what
        // its agent is doing, at the right.
        let header = if w.zoomed { None } else { w.header() };
        if let Some(top) = header {
            for &(id, r) in &rects {
                let Some(p) = self.panes.get(&id) else { continue };
                let y = if top { r.y.saturating_sub(1) } else { r.y + r.h };
                let active = id == w.active;
                let style = if active { "pane-active-border-style" } else { "pane-border-style" };
                let line_fg = p
                    .opts
                    .get(style)
                    .or_else(|| w.opts.get(style))
                    .or_else(|| self.opts.get(style))
                    .and_then(|st| crate::tmux::style_fg(st))
                    .unwrap_or(if active { C::I(2) } else { C::I(8) });
                for x in r.x..r.x + r.w {
                    scr.set(x, y, RC::styled('─', line_fg, C::D, 0));
                }
                let fmt = p
                    .opts
                    .get("pane-border-format")
                    .or_else(|| w.opts.get("pane-border-format"))
                    .or_else(|| self.opts.get("pane-border-format"))
                    .cloned()
                    .unwrap_or_else(|| crate::tmux::DEFAULT_BORDER_FORMAT.to_string());
                let text = self.expand(&fmt, crate::tmux::Ctx { si, wi: s.active, pane: id });
                let mut x = r.x + 1;
                let right = r.x + r.w;
                for (seg, fg, at) in crate::tmux::styled_segments(&text) {
                    let fg = if fg == C::D { line_fg } else { fg };
                    for ch in seg.chars() {
                        if x + 1 >= right {
                            break;
                        }
                        scr.set(x, y, RC::styled(ch, fg, C::D, at | if active { render::A_BOLD } else { 0 }));
                        x += 1;
                    }
                }
                let state = p.agent.as_ref().and_then(|a| match a.state {
                    Some(State::Blocked) => Some((" ● needs you ".to_string(), C::I(0), C::I(3))),
                    Some(State::Done) if !a.seen => Some((format!(" ✓ {} done ", a.kind), C::I(0), C::I(2))),
                    Some(State::Working) => Some((" … working ".to_string(), line_fg, C::D)),
                    _ => None,
                });
                // The agent's context is nearly full: say so before it compacts or stops.
                let state = match (state, self.ctx_pct(p).filter(|&c| c >= 80)) {
                    (Some((t, fg, bg)), Some(c)) => Some((format!("{t}· ctx {c}% "), fg, bg)),
                    (None, Some(c)) => Some((format!(" ctx {c}% "), C::I(0), C::I(1))),
                    (s, None) => s,
                };
                if let Some((t, fg, bg)) = state {
                    let len = t.chars().count() as u16;
                    if r.w > len + (x - r.x) + 2 {
                        scr.text(right - len - 1, y, &t, fg, bg, 0);
                    }
                }
            }
        }
        // Badges: which other panes in this window need you, and scroll position.
        for &(id, r) in &rects {
            let Some(p) = self.panes.get(&id) else { continue };
            let mut badge: Option<(String, C)> = None;
            if let Some(a) = &p.agent {
                if id != w.active && a.waiting() && header.is_none() {
                    badge = Some(match a.state {
                        Some(State::Blocked) => (" ● needs you ".into(), C::I(3)),
                        _ => (format!(" ✓ {} done ", a.kind), C::I(2)),
                    });
                }
            }
            if self.marked == Some(id) && badge.is_none() {
                badge = Some((" marked ".into(), C::I(6)));
            }
            if p.scroll_mode || p.offset() > 0 {
                let total = p.term.grid().history_size();
                badge = Some((format!(" ↑ {}/{} ", p.offset(), total), C::I(3)));
            }
            if let Some(t) = self.travel_badge(p) {
                badge = Some((t, C::I(5)));
            }
            if let Some((t, bg)) = badge {
                let len = t.chars().count() as u16;
                if r.w > len + 1 {
                    scr.text(r.x + r.w - len, r.y, &t, C::I(0), bg, 0);
                }
            }
        }
        self.draw_results(&mut scr, cid);
        self.draw_undo(&mut scr, cid);
        self.draw_over(&mut scr, cid, w, &rects);
        let hits = self.status_line(&mut scr, cid, si);
        let c = self.clients.get(&cid).unwrap();
        // Mirror the active pane's input modes to the real terminal, so keys like
        // Shift+Enter (kitty keyboard protocol) and bracketed paste just work.
        let mut out = Vec::with_capacity(8192);
        out.extend_from_slice(b"\x1b[?2026h");
        let p = self.panes.get(&w.active);
        let mut want = c.sent;
        if let Some(p) = p {
            let m = *p.term.mode();
            want.app_cursor = m.contains(TermMode::APP_CURSOR);
            // Pasted into a prompt or a list, a line break must not count as Enter.
            want.paste = m.contains(TermMode::BRACKETED_PASTE) || c.prompt.is_some() || c.over.is_some();
            // At least "disambiguate" (1), so Shift+Enter and friends arrive distinct; keeptty
            // translates back for programs that didn't ask (see input::legacy_key).
            let own = (m.bits() >> 18) & 0x1f;
            want.kitty = if own == 0 && std::env::var_os("KEEPTTY_NO_KITTY_KEYS").is_none() { 1 } else { own };
            want.motion = m.contains(TermMode::MOUSE_MOTION) && crate::config::get().mouse;
            want.focus = m.contains(TermMode::FOCUS_IN_OUT);
            let st = p.term.cursor_style();
            want.cursor = match st.shape {
                CursorShape::Underline => if st.blinking { 3 } else { 4 },
                CursorShape::Beam => if st.blinking { 5 } else { 6 },
                _ => if st.blinking { 1 } else { 2 },
            };
        }
        let sent = c.sent;
        let mode = |o: &mut Vec<u8>, n: &str, on: bool| o.extend_from_slice(format!("\x1b[?{n}{}", if on { 'h' } else { 'l' }).as_bytes());
        if want.app_cursor != sent.app_cursor {
            mode(&mut out, "1", want.app_cursor);
        }
        if want.paste != sent.paste {
            mode(&mut out, "2004", want.paste);
        }
        if want.motion != sent.motion {
            mode(&mut out, "1003", want.motion);
        }
        if want.focus != sent.focus {
            mode(&mut out, "1004", want.focus);
        }
        if want.kitty != sent.kitty {
            out.extend_from_slice(format!("\x1b[={};1u", want.kitty).as_bytes());
        }
        if want.cursor != sent.cursor {
            out.extend_from_slice(format!("\x1b[{} q", want.cursor).as_bytes());
        }
        render::diff(c.prev.as_ref(), &scr, &mut out);
        let mut show = false;
        if let Some(p) = p {
            let cur = p.term.grid().cursor.point;
            let x = active_rect.x as i32 + cur.column.0 as i32;
            let y = active_rect.y as i32 + cur.line.0;
            if p.term.mode().contains(TermMode::SHOW_CURSOR)
                && p.travel.is_none()
                && c.results.is_none()
                && c.undo.is_none()
                && c.over.is_none()
                && c.prompt.is_none()
                && p.offset() == 0
                && !p.scroll_mode
                && (x as u16) < cols
                && y >= 0
                && (y as u16) < rows - 1
                && cur.column.0 < active_rect.w as usize
                && cur.line.0 < active_rect.h as i32
            {
                out.extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", y + 1, x + 1).as_bytes());
                show = true;
            }
        }
        if !show {
            out.extend_from_slice(b"\x1b[?25l");
        }
        out.extend_from_slice(b"\x1b[?2026l");
        c.send_out(&out);
        let c = self.clients.get_mut(&cid).unwrap();
        c.sent = want;
        c.prev = Some(scr);
        c.status_hits = hits;
    }

    fn status_line(&self, scr: &mut Screen, cid: u32, si: usize) -> Vec<(u16, u16, usize)> {
        let c = &self.clients[&cid];
        let y = c.rows - 1;
        if let Some(pr) = &c.prompt {
            // A prompt gets the whole line, scrolled so that the place you type at shows.
            let (before, after, hint) = pr.show();
            scr.fill(y, C::I(0), C::I(3));
            let room = (c.cols as usize).saturating_sub(after.chars().count().min(20) + 1);
            let skip = before.chars().count().saturating_sub(room);
            let line: String = before.chars().skip(skip).chain(['▏']).chain(after.chars()).collect();
            let x = scr.text(0, y, &line, C::I(0), C::I(3), 0) + 2;
            let len = hint.chars().count() as u16;
            if x + len < c.cols {
                scr.text(c.cols - len, y, hint, C::I(0), C::I(3), 0);
            }
            return vec![];
        }
        let (bar_fg, bar_bg) = (C::I(0), C::I(2));
        scr.fill(y, bar_fg, bar_bg);
        let s = &self.sessions[si];
        let mut x = scr.text(0, y, &format!("[{}] ", s.name), bar_fg, bar_bg, 0);
        let mut hits = vec![];
        for (i, w) in s.windows.iter().enumerate() {
            let start = x;
            let mut mark = "";
            let mut mark_bg = bar_bg;
            for id in w.layout.leaves() {
                if let Some(a) = self.panes.get(&id).and_then(|p| p.agent.as_ref()) {
                    match a.state {
                        Some(State::Blocked) => {
                            mark = "●";
                            mark_bg = C::I(3);
                        }
                        Some(State::Done) | Some(State::Error) if !a.seen && mark != "●" => {
                            mark = "✓";
                            mark_bg = C::I(10);
                        }
                        Some(State::Working) if mark.is_empty() => mark = "…",
                        _ => {}
                    }
                }
            }
            if mark.is_empty() && w.bell {
                mark = "!";
                mark_bg = C::I(3);
            }
            let active = i == s.active;
            let label = format!("{}:{}{}", i, self.window_name(w), if w.zoomed { " Z" } else { "" });
            let at = if active { render::A_BOLD | render::A_INV } else { 0 };
            x = scr.text(x, y, &format!(" {label}"), bar_fg, bar_bg, at);
            if !mark.is_empty() {
                x = scr.text(x, y, mark, bar_fg, mark_bg, at);
            }
            x = scr.text(x, y, " ", bar_fg, bar_bg, at);
            hits.push((start, x, i));
        }
        // Right side: the prefix, scroll mode, a flash message, or the inbox.
        let waiting: Vec<&Pane> = self.panes.values().filter(|p| p.agent.as_ref().is_some_and(|a| a.waiting())).collect();
        let active_pane = self.panes.get(&s.windows[s.active].active);
        let (text, bg) = if c.prefix {
            (format!(" {}: w windows · % \" split · arrows move · z zoom · {} waiting agent · : command · ? all keys ", crate::config::prefix_name(), crate::binds::waiting_key()), C::I(3))
        } else if let Some(q) = &c.confirm {
            (format!(" {} (y/n) ", q.ask), C::I(3))
        } else if let Some((f, _)) = &c.flash {
            (format!(" {f} "), C::I(3))
        } else if let Some(o) = &c.over {
            (self.over_help(o), C::I(3))
        } else if let Some(b) = &c.undo {
            (Server::undo_help(b).to_string(), C::I(3))
        } else if c.results.is_some() {
            (" ↑↓ choose · Enter open · / new search · Esc close ".to_string(), C::I(3))
        } else if active_pane.is_some_and(|p| p.travel.is_some()) {
            (" time travel: ← → moments · [ ] minute · { } 10 min · g G ends · / find · y copy · q live ".to_string(), C::I(5))
        } else if active_pane.is_some_and(|p| p.scroll_mode) {
            (" scroll: wheel PgUp PgDn g G · / ? find · n N again · q quits ".to_string(), C::I(3))
        } else if !waiting.is_empty() {
            let blocked = waiting.iter().filter(|p| p.agent.as_ref().unwrap().state == Some(State::Blocked)).count();
            let n = waiting.len();
            let what = if blocked > 0 { format!("{n} waiting ({blocked} need you)") } else { format!("{n} done") };
            (format!(" ● {what} · {} {} ", crate::config::prefix_name(), crate::binds::waiting_key()), C::I(3))
        } else {
            let hot = self
                .panes
                .values()
                .filter_map(|p| self.ctx_pct(p).filter(|&c| c >= 80).map(|c| (p.id, c)))
                .max_by_key(|x| x.1);
            let mut t = String::from(" ");
            if let Some((id, c)) = hot {
                t.push_str(&format!("%{id} context {c}% · "));
            }
            if let Some(u) = self.usage_text() {
                t.push_str(&u);
                t.push_str(" · ");
            }
            if active_pane.is_some_and(|p| p.keyless.is_some()) {
                t.push_str("keyless · ");
            }
            if let Some(s) = active_pane.and_then(|p| p.share.as_deref()) {
                t.push_str(if s == "write" { "shared r/w · " } else { "shared · " });
            }
            t.push_str(&format!("{} ? help ", crate::config::prefix_name()));
            (t, if hot.is_some() { C::I(3) } else { bar_bg })
        };
        let len = text.chars().count() as u16;
        let rx = c.cols.saturating_sub(len).max(x + 1);
        scr.text(rx, y, &text, C::I(0), bg, 0);
        hits
    }

    // ---------- saving and restoring ----------

    pub fn save_state(&mut self) {
        self.last_save = Instant::now();
        self.dirty_state = false;
        let mut st = SavedState {
            version: 1,
            saved_at: persist::now_ms(),
            next_pane: self.next_pane,
            next_window: self.next_window,
            ..Default::default()
        };
        for s in &self.sessions {
            st.sessions.push(SavedSession {
                name: s.name.clone(),
                active: s.active,
                cols: s.cols,
                rows: s.rows,
                windows: s
                    .windows
                    .iter()
                    .map(|w| SavedWindow {
                        id: w.id,
                        name: w.name.clone(),
                        layout: w.layout.clone(),
                        active: w.active,
                        zoomed: w.zoomed,
                        opts: w.opts.clone(),
                    })
                    .collect(),
            });
        }
        for (id, p) in &self.panes {
            let fg = p.fg.as_ref().map(|f| {
                let a = p.agent.as_ref();
                SavedFg {
                    name: f.name.clone(),
                    args: f.args.clone(),
                    agent: a.map(|a| a.kind.clone()),
                    session_id: a.and_then(|a| a.session_id.clone()),
                    id_source: a.map(|a| a.id_source.clone()),
                    children: a.map(|a| a.children.clone()).unwrap_or_default(),
                    state: a.and_then(|a| a.state),
                    explicit: a.is_some_and(|a| a.explicit),
                    // The pane's last Claude may have been another one: only this one's file.
                    transcript: p.undo.transcript.clone().filter(|t| t.file_stem().and_then(|s| s.to_str()) == a.and_then(|a| a.session_id.as_deref())),
                }
            });
            let old = p.restored.as_ref().filter(|_| fg.is_none());
            st.panes.insert(
                id.to_string(),
                SavedPane {
                    cols: p.cols,
                    rows: p.rows,
                    cwd: p.cwd.clone(),
                    title: p.title.clone(),
                    resume: p.resume.clone().or_else(|| old.and_then(|o| o.1.clone())),
                    fg: fg.or_else(|| old.map(|o| o.0.clone())),
                    label: p.label.clone(),
                    opts: p.opts.clone(),
                    uid: p.uid.clone(),
                    keyless: p.keyless.clone().map(|mut r| {
                        r.token.clear();
                        r
                    }),
                    no_history: p.no_history,
                    share: p.share.clone(),
                },
            );
        }
        match serde_json::to_vec_pretty(&st) {
            Ok(data) => {
                if let Err(e) = crate::crypt::write_atomic(&self.p.state, &data) {
                    log!("saving state failed: {e}");
                }
            }
            Err(e) => log!("saving state failed: {e}"),
        }
    }

    fn restore(&mut self) {
        // `keeptty upgrade`: an older daemon handed its panes to this one.
        let handoff = if std::env::args().any(|a| a == "--handoff") {
            crate::upgrade::take_handoff(&self.p)
        } else {
            let _ = fs::remove_file(self.p.home.join("handoff.json"));
            None
        };
        if let Some(fd) = handoff.as_ref().and_then(|h| h.relay_fd) {
            self.handoff_relay = crate::upgrade::relay_listener(fd);
        }
        let data = match crate::crypt::read(&self.p.state) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                log!("state.json: {e}; starting fresh");
                return;
            }
        };
        let st: SavedState = match serde_json::from_slice(&data) {
            Ok(s) => s,
            Err(e) => {
                log!("state.json unreadable ({e}); starting fresh");
                return;
            }
        };
        let _ = fs::copy(&self.p.state, self.p.home.join("state.prev.json"));
        self.next_pane = st.next_pane;
        self.next_window = st.next_window;
        let auto_resume = std::env::var("KEEPTTY_RESUME").map_or(true, |v| v != "0");
        let started = Instant::now();
        let mut restored = 0;
        for ss in st.sessions {
            let mut windows = vec![];
            for sw in ss.windows {
                for id in sw.layout.leaves() {
                    let sp = st.panes.get(&id.to_string()).cloned().unwrap_or(SavedPane {
                        cols: 80,
                        rows: 24,
                        cwd: shell::home(),
                        ..Default::default()
                    });
                    match handoff.as_ref().and_then(|h| h.panes.get(&id)) {
                        Some(hp) => self.adopt_pane(id, &sp, hp),
                        None => self.restore_pane(id, &sp, st.saved_at, auto_resume),
                    }
                    restored += 1;
                }
                windows.push(Window { name: sw.name, layout: sw.layout, zoomed: sw.zoomed, opts: sw.opts, ..Window::new(sw.id, sw.active) });
            }
            if windows.is_empty() {
                continue;
            }
            let active = ss.active.min(windows.len() - 1);
            let id = self.next_session;
            self.next_session += 1;
            self.sessions.push(Session { id, name: ss.name, windows, active, cols: ss.cols, rows: ss.rows, last_used: Instant::now(), recent: vec![] });
        }
        for si in 0..self.sessions.len() {
            self.relayout(si);
        }
        log!("restored {} sessions, {restored} panes in {} ms", self.sessions.len(), started.elapsed().as_millis());
        if let Some(h) = &handoff {
            self.upgraded = Some(persist::now_ms());
            log!("upgrade: took over {} running panes from keeptty {}", h.panes.len(), h.from);
            for (id, hp) in &h.panes {
                self.undo_adopt(*id, hp.undo_open.clone());
            }
        }
        self.dirty_state = true;
    }

    fn restore_pane(&mut self, id: u32, sp: &SavedPane, saved_at: u64, auto_resume: bool) {
        let mut p = Pane::new(id, sp.cols, sp.rows, sp.cwd.clone());
        let (gen, bytes) = persist::replay(&mut p, &self.p.panes);
        p.feed_ended();
        p.restored = sp.fg.clone().map(|f| (f, sp.resume.clone()));
        p.title = sp.title.clone();
        p.label = sp.label.clone();
        p.opts = sp.opts.clone();
        p.no_history = sp.no_history;
        p.share = sp.share.clone();
        if !sp.uid.is_empty() {
            p.uid = sp.uid.clone();
        }
        // Leave any full-screen program's screen and undo modes the old program had set.
        if p.term.mode().contains(TermMode::ALT_SCREEN) {
            p.feed_quiet(b"\x1b[?1049l");
        }
        p.feed_quiet(b"\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[=0;1u\x1b[0m\x1b[?25h\x1b[r");
        let mut notes = vec![format!("── keeptty restored this pane · saved {} · {} ──", hms(saved_at), tilde(&sp.cwd))];
        let mut pending = None;
        if let Some(fg) = &sp.fg {
            let fresh = agent::claude_unused(fg);
            let cmd = sp
                .resume
                .as_ref()
                .filter(|r| r.pid > 0)
                .map(|r| agent::resume_from_argv(&r.argv))
                .or_else(|| fg.agent.as_deref().and_then(|k| agent::resume_command(k, &fg.args, fg.session_id.as_deref(), fresh)));
            // A Claude agent-team teammate only makes sense with its lead; the lead spawns
            // new ones. Don't bring it back on its own unless asked (Ctrl-b r).
            let teammate = fg.agent.as_deref() == Some("claude") && fg.args.contains("--agent-id");
            match (&fg.agent, cmd) {
                (Some(_), Some(cmd)) if teammate => {
                    let name = fg.args.split_whitespace().skip_while(|a| *a != "--agent-name").nth(1).unwrap_or("?").to_string();
                    notes.push(format!("   claude teammate {} stopped with its team · Ctrl-b r resumes it on its own", name.trim_matches('\'')));
                    p.rerun = Some(cmd);
                }
                (Some(kind), Some(cmd)) => {
                    let how = match (&fg.session_id, &fg.id_source) {
                        (Some(sid), _) if fresh => format!("conversation {} had no messages yet", &sid[..8.min(sid.len())]),
                        (Some(sid), Some(src)) if !src.is_empty() => format!("conversation {} ({src})", &sid[..8.min(sid.len())]),
                        _ => "its latest conversation in this folder".into(),
                    };
                    if auto_resume {
                        notes.push(if fresh { format!("   starting {kind} as a new one: {how}") } else { format!("   resuming {kind}: {how}") });
                        pending = Some(cmd);
                    } else if fresh {
                        notes.push(format!("   {kind} was running, with no messages yet · press Ctrl-b r to start it again"));
                        p.rerun = Some(cmd);
                    } else {
                        notes.push(format!("   {kind} was running: {how} · press Ctrl-b r to resume"));
                        p.rerun = Some(cmd);
                    }
                    if !fg.children.is_empty() {
                        notes.push(format!("   {kind} had these running; they stopped: {}", fg.children.join(" · ")));
                    }
                }
                _ => {
                    notes.push(format!("   was running: {} · press Ctrl-b r to run it again", fg.args));
                    p.rerun = Some(fg.args.clone());
                }
            }
        }
        let row = p.last_text_row().map_or(0, |r| r + 1);
        if row >= p.rows as usize {
            p.feed_quiet(format!("\x1b[{};1H\r\n", p.rows).as_bytes());
        } else {
            p.feed_quiet(format!("\x1b[{};1H", row + 1).as_bytes());
        }
        for n in &notes {
            p.feed_quiet(format!("\x1b[2m{n}\x1b[0m\r\n").as_bytes());
        }
        // Start a new journal generation that begins with everything restored so far.
        match Journal::open(&self.p.panes, id, gen) {
            Ok(mut j) => {
                if let Ok(Some(fin)) = j.checkpoint(&p.term) {
                    if keeps(&p) {
                        self.archiver.save(pane_meta(&p, false), fin);
                    }
                }
                p.journal = Some(j);
            }
            Err(e) => log!("journal for %{id}: {e}"),
        }
        p.pending_input = pending;
        // Fail closed: a keyless pane whose relay can't start gets no shell, so an agent
        // resumed there can't run with whatever real keys the shell's rc files export.
        let mut hold = false;
        if let Some(mut rule) = sp.keyless.clone() {
            let env = self.keyless_env(id, &mut rule);
            if env.is_empty() {
                hold = true;
                log!("restoring %{id}: the keyless relay didn't start, so the shell was not started");
                p.feed_quiet(b"\x1b[1;31m   keyless: the relay didn't start, so this pane's shell was not started (see keepttyd.log). Close it with Ctrl-b x.\x1b[0m\r\n");
            } else {
                p.extra_env.extend(env);
            }
            p.keyless = Some(rule);
        }
        self.next_gen += 1;
        if !hold {
            if let Err(e) = p.spawn(&self.p, self.tx.clone(), self.next_gen) {
                log!("restoring %{id}: shell failed to start: {e}");
            }
        }
        log!("restored %{id}: {bytes} bytes of history (gen {gen})");
        self.panes.insert(id, p);
    }

    fn shutdown(&mut self) {
        for c in self.clients.values().filter(|c| c.attached) {
            c.send_json(json!({ "op": "exit", "msg": "server exited" }));
        }
        if self.forget_on_quit {
            let _ = fs::remove_file(&self.p.state);
        } else {
            self.save_state();
        }
        crate::undo_ui::settle(Duration::from_secs(3));
        let forget = self.forget_on_quit;
        let ids: Vec<u32> = self.panes.keys().copied().collect();
        for id in ids {
            let Some(mut p) = self.panes.remove(&id) else { continue };
            if let Some(j) = p.journal.as_mut() {
                j.sync();
            }
            p.hangup();
            if forget {
                self.archive_pane(&mut p, true);
                persist::remove_pane_files(&self.p.panes, p.id);
            }
        }
        // Kept sessions archive their newest generation at the next start.
        self.archiver.finish();
        if let Some(mut c) = self.caffeinate.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = fs::remove_file(&self.p.sock);
        let _ = fs::remove_file(&self.p.pid);
        // Give client writer threads a moment to flush their last message.
        std::thread::sleep(Duration::from_millis(50));
        log!("stopped");
    }

    // ---------- CLI commands ----------

    pub fn target_pane(&self, args: &[String], v: &Value) -> Option<u32> {
        if let Some(t) = opt(args, "-t") {
            return pane_ref(&t).filter(|id| self.panes.contains_key(id));
        }
        if let Some(id) = v["pane"].as_str().and_then(pane_ref).filter(|id| self.panes.contains_key(id)) {
            return Some(id);
        }
        let s = self.sessions.iter().max_by_key(|s| s.last_used)?;
        Some(s.windows[s.active].active)
    }

    pub fn command(&mut self, v: &Value) -> (i32, String) {
        let args: Vec<String> = v["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let cwd = v["cwd"].as_str().map(String::from).unwrap_or_else(shell::home);
        let Some(cmd) = args.first().cloned() else { return (1, "no command".into()) };
        let rest = &args[1..];
        let after_dashes = rest.iter().position(|a| a == "--").map(|i| rest[i + 1..].join(" ")).filter(|s| !s.is_empty());
        match cmd.as_str() {
            "ls" | "list" => (0, self.list()),
            "keyless" => self.keyless_cmd(rest, &v.clone()),
            "json" => (0, serde_json::to_string_pretty(&self.dump()).unwrap_or_default()),
            "new" | "new-session" => {
                let name = opt(rest, "-s").unwrap_or_else(|| self.free_session_name());
                if self.sessions.iter().any(|s| s.name == name) {
                    return (1, format!("session {name} already exists"));
                }
                let dir = opt(rest, "-c").unwrap_or(cwd);
                let cols = opt(rest, "-x").and_then(|x| x.parse().ok()).unwrap_or(120);
                let rows = opt(rest, "-y").and_then(|x| x.parse().ok()).unwrap_or(40);
                if let Err(e) = self.keyless_flag(rest) {
                    return (1, e);
                }
                let r = self.new_session(&name, &dir, cols, rows, after_dashes);
                self.pending_keyless = None;
                match r {
                    Ok(id) => (0, format!("%{id}")),
                    Err(e) => (1, e.to_string()),
                }
            }
            "new-window" | "neww" => {
                let si = match opt(rest, "-t") {
                    Some(n) => self.sessions.iter().position(|s| s.name == n),
                    None => self.target_pane(&[], v).and_then(|p| self.find_pane(p)).map(|x| x.0),
                };
                let Some(si) = si else { return (1, "no such session".into()) };
                let dir = opt(rest, "-c").unwrap_or(cwd);
                if let Err(e) = self.keyless_flag(rest) {
                    return (1, e);
                }
                let r = self.new_window(si, &dir, after_dashes);
                self.pending_keyless = None;
                match r {
                    Ok(id) => (0, format!("%{id}")),
                    Err(e) => (1, e.to_string()),
                }
            }
            "split" | "split-window" | "splitw" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                let dir = if rest.iter().any(|a| a == "-v") { Dir::V } else { Dir::H };
                if let Err(e) = self.keyless_flag(rest) {
                    return (1, e);
                }
                let r = self.split(t, dir, opt(rest, "-c"), after_dashes);
                self.pending_keyless = None;
                match r {
                    Ok(id) => (0, format!("%{id}")),
                    Err(e) => (1, e.to_string()),
                }
            }
            "send" | "send-keys" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                let literal = rest.iter().any(|a| a == "-l");
                let mut skip = false;
                let mut bytes = Vec::new();
                for a in rest {
                    if skip {
                        skip = false;
                        continue;
                    }
                    if a == "-t" {
                        skip = true;
                        continue;
                    }
                    if a == "-l" {
                        continue;
                    }
                    bytes.extend_from_slice(&if literal { a.as_bytes().to_vec() } else { key_bytes(a) });
                }
                let p = self.panes.get_mut(&t).unwrap();
                if let Some(a) = p.agent.as_mut() {
                    a.seen = true;
                }
                p.undo.keys(&bytes);
                p.write(&bytes);
                (0, String::new())
            }
            "capture" | "capture-pane" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                let n = opt(rest, "-n").and_then(|x| x.parse().ok()).unwrap_or(usize::MAX);
                (0, self.panes[&t].capture(n))
            }
            "select" | "select-pane" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                self.focus_pane(t);
                (0, String::new())
            }
            "kill-pane" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                self.close_pane(t);
                (0, String::new())
            }
            "kill-server" => {
                self.quit = true;
                self.forget_on_quit = !rest.iter().any(|a| a == "--keep");
                (0, if self.forget_on_quit { "stopped; sessions closed".into() } else { "stopped; sessions saved for the next start".into() })
            }
            "save" => {
                for p in self.panes.values_mut() {
                    if let Some(j) = p.journal.as_mut() {
                        j.sync();
                    }
                }
                self.save_state();
                (0, "saved".into())
            }
            "inbox" => (0, self.inbox_text()),
            "status" => (0, self.status_text()),
            "up" => self.up_cmd(v),
            "mcp" => self.mcp_cmd(rest, v),
            "share" => self.share_cmd(true, rest, v),
            "unshare" => self.share_cmd(false, rest, v),
            "upgrade" => self.upgrade_cmd(rest),
            "history-keep" => {
                let Some(t) = self.target_pane(rest, v) else { return (1, "no such pane".into()) };
                let off = rest.first().map(String::as_str) == Some("off");
                let p = self.panes.get_mut(&t).unwrap();
                p.no_history = off;
                self.dirty_state = true;
                self.dirty_render = true;
                (0, if off { format!("%{t}: history off (nothing more goes to the archive; `keeptty history --clear -t %{t}` deletes what's there)") } else { format!("%{t}: history on") })
            }
            "config-reload" => match crate::config::reload() {
                Ok(()) => {
                    for c in self.clients.values_mut() {
                        c.prev = None;
                    }
                    self.dirty_render = true;
                    log!("config reloaded from {}", crate::config::path().display());
                    (0, format!("reloaded {}", crate::config::path().display()))
                }
                Err(e) => (1, format!("{e}\n(the old settings stay in effect)")),
            },
            _ => (1, format!("unknown command: {cmd} (try `keeptty help`)")),
        }
    }

    pub fn focus_pane(&mut self, id: u32) {
        let Some((si, wi)) = self.find_pane(id) else { return };
        let s = &mut self.sessions[si];
        s.active = wi;
        let w = &mut s.windows[wi];
        if w.zoomed && w.active != id {
            w.zoomed = false;
        }
        let old = w.active;
        w.active = id;
        if old != id {
            for (pid, seq) in [(old, &b"\x1b[O"[..]), (id, b"\x1b[I")] {
                if let Some(p) = self.panes.get(&pid) {
                    if p.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                        p.write(seq);
                    }
                }
            }
        }
        self.relayout(si);
        self.mark_visible_seen();
        self.dirty_render = true;
    }

    /// Agents waiting for you: blocked ones first, then finished ones, oldest first.
    pub fn inbox(&self) -> Vec<u32> {
        let mut v: Vec<(u8, Instant, u32)> = self
            .panes
            .values()
            .filter_map(|p| {
                let a = p.agent.as_ref()?;
                a.waiting().then_some((if a.state == Some(State::Blocked) { 0 } else { 1 }, a.since, p.id))
            })
            .collect();
        v.sort();
        v.into_iter().map(|x| x.2).collect()
    }

    fn inbox_text(&self) -> String {
        let ids = self.inbox();
        if ids.is_empty() {
            return "No agent is waiting for you.".into();
        }
        ids.iter()
            .map(|id| {
                let p = &self.panes[id];
                let a = p.agent.as_ref().unwrap();
                format!(
                    "%{id}\t{}\t{}\t{}s\t{}\t{}",
                    a.kind,
                    a.state.map(|s| s.label()).unwrap_or(""),
                    a.since.elapsed().as_secs(),
                    tilde(&p.cwd),
                    a.msg.clone().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn list(&self) -> String {
        let mut out = String::new();
        for s in &self.sessions {
            let attached = self.clients.values().filter(|c| c.attached && c.session == s.name).count();
            out += &format!(
                "{}: {} windows{}\n",
                s.name,
                s.windows.len(),
                if attached > 0 { format!(" (attached x{attached})") } else { String::new() }
            );
            for (i, w) in s.windows.iter().enumerate() {
                for id in w.layout.leaves() {
                    let Some(p) = self.panes.get(&id) else { continue };
                    let what = match (&p.agent, &p.fg) {
                        (Some(a), _) => format!("{} [{}]", a.kind, a.state.map(|s| s.label()).unwrap_or("running")),
                        (None, Some(f)) => f.name.clone(),
                        _ => procinfo::program_name(&shell::user_shell()),
                    };
                    let mark = if i == s.active && w.active == id { "*" } else { " " };
                    out += &format!("  {i}.%{id}{mark} {}x{} {} {}\n", p.cols, p.rows, tilde(&p.cwd), what);
                }
            }
        }
        if out.is_empty() {
            out = "no sessions\n".into();
        }
        out
    }

    fn status_text(&self) -> String {
        let bytes: u64 = self.panes.values().filter_map(|p| p.journal.as_ref().map(|j| j.total)).sum();
        format!(
            "keeptty {} · pid {} · up {}s · {} sessions · {} panes · {} clients · {} KB journaled · home {}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            self.started.elapsed().as_secs(),
            self.sessions.len(),
            self.panes.len(),
            self.clients.values().filter(|c| c.attached).count(),
            bytes / 1024,
            self.p.home.display()
        )
    }

    fn dump(&self) -> Value {
        let sessions: Vec<Value> = self
            .sessions
            .iter()
            .map(|s| {
                json!({
                    "id": s.id, "name": s.name, "active": s.active, "cols": s.cols, "rows": s.rows,
                    "windows": s.windows.iter().map(|w| json!({
                        "id": w.id, "name": self.window_name(w), "active": w.active, "zoomed": w.zoomed, "opts": w.opts, "bell": w.bell,
                        "rects": Self::window_rects(w, Rect { x: 0, y: 0, w: s.cols, h: s.rows })
                            .iter().map(|(id, r)| json!([id, r.x, r.y, r.w, r.h])).collect::<Vec<_>>(),
                        "panes": w.layout.leaves(), "layout": w.layout,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        let mut panes = serde_json::Map::new();
        for (id, p) in &self.panes {
            panes.insert(
                id.to_string(),
                json!({
                    "cols": p.cols, "rows": p.rows, "cwd": p.cwd, "title": p.title, "alive": p.alive,
                    "label": p.label, "opts": p.opts,
                    "shell_pid": p.shell_pid,
                    "fg": p.fg.as_ref().map(|f| json!({ "pid": f.pid, "name": f.name, "args": f.args })),
                    "agent": p.agent.as_ref().map(|a| json!({
                        "kind": a.kind, "pid": a.pid, "session_id": a.session_id, "id_source": a.id_source,
                        "state": a.state, "msg": a.msg, "waiting": a.waiting(), "children": a.children,
                        "explicit": a.explicit,
                    })),
                    "offset": p.offset(), "scroll_mode": p.scroll_mode,
                    "modes": format!("{:?}", p.term.mode()),
                    "history": p.term.grid().history_size(),
                    "journal_gen": p.journal.as_ref().map(|j| j.gen),
                    "uid": p.uid,
                    "travel_at": p.travel.as_ref().map(|t| t.at),
                    "find": p.find.as_ref().map(|f| f.0.clone()),
                    "sel_line": p.travel.as_ref().map(|t| t.sel).unwrap_or(p.sel).map(|s| s.a.0),
                    "context_pct": self.ctx_pct(p),
                    "rerun": p.rerun, "pending_input": p.pending_input,
                    "resume": p.resume,
                    "keyless": self.keyless_json(p),
                    "no_history": p.no_history,
                    "undo": self.undo_json(*id),
                    "share": p.share,
                }),
            );
        }
        json!({
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "exe": std::env::current_exe().ok(),
            "upgraded": self.upgraded,
            "history_key": crate::crypt::key_place(),
            "encrypted": crate::crypt::enabled(),
            "config": { "path": crate::config::path(), "error": crate::config::error(), "prefix": crate::config::prefix_name() },
            "sessions": sessions,
            "panes": panes,
            "clients": self.clients.values().filter(|c| c.attached).count(),
            "attached": self.clients.values().filter(|c| c.attached).map(|c| c.session.clone()).collect::<Vec<_>>(),
            "buffers": self.buffers.iter().map(|b| b.0.clone()).collect::<Vec<_>>(),
            "inbox": self.inbox(),
            "usage_today_usd": self.usage.today_usd(),
            "keyless": self.relay.as_ref().map(|r| json!({ "port": r.port, "ca": r.ca_path, "bundle": r.bundle_path })),
            "marked": self.marked,
            "over": self.clients.values().filter_map(|c| c.over.as_ref().map(|o| self.over_json(c.id, o))).collect::<Vec<_>>(),
            "undo": self.clients.values().filter_map(|c| c.undo.as_ref().map(|b| b.json())).collect::<Vec<_>>(),
            "results": self.clients.values().filter_map(|c| c.results.as_ref().map(|r| json!({ "q": r.q, "busy": r.busy, "n": r.items.len(), "sel": r.sel }))).collect::<Vec<_>>(),
        })
    }
}

pub fn opt(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// tmux-style key names for `keeptty send`: Enter, C-c, Escape, Up, ... Anything else is text.
pub fn key_bytes(k: &str) -> Vec<u8> {
    match k {
        "Enter" | "C-m" => b"\r".to_vec(),
        "Escape" | "Esc" => b"\x1b".to_vec(),
        "Tab" => b"\t".to_vec(),
        "Space" => b" ".to_vec(),
        "BSpace" => b"\x7f".to_vec(),
        "Up" => b"\x1b[A".to_vec(),
        "Down" => b"\x1b[B".to_vec(),
        "Right" => b"\x1b[C".to_vec(),
        "Left" => b"\x1b[D".to_vec(),
        "PageUp" | "PPage" => b"\x1b[5~".to_vec(),
        "PageDown" | "NPage" => b"\x1b[6~".to_vec(),
        _ => {
            if let Some(c) = k.strip_prefix("C-").filter(|c| c.len() == 1) {
                let b = c.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    return vec![b - b'a' + 1];
                }
            }
            k.as_bytes().to_vec()
        }
    }
}
