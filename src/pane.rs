//! One pane: a shell on a pseudo-terminal, plus the terminal engine (alacritty_terminal)
//! that keeps its screen and scrollback inside the daemon. The daemon's copy is the truth;
//! clients only ever see a drawing of it, so closing a window loses nothing.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};

use crate::agent::Agent;
use crate::osc::{Osc, Scanner};
use crate::paths::Paths;
use crate::persist::Journal;
use crate::render::Sel;
use crate::server::Msg;
use crate::shell;

/// Lines of scrollback kept in memory per pane (each full line costs about 25 bytes per
/// column). `KEEPTTY_HISTORY` changes it.
pub fn history_lines() -> usize {
    std::env::var("KEEPTTY_HISTORY").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| crate::config::get().scrollback).clamp(100, 1_000_000)
}

pub struct Sz {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for Sz {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone)]
pub struct Ev(pub Rc<RefCell<Vec<Event>>>);

impl EventListener for Ev {
    fn send_event(&self, e: Event) {
        self.0.borrow_mut().push(e);
    }
}

/// What the foreground program of a pane is (when it isn't the shell itself).
#[derive(Clone, Debug)]
pub struct Fg {
    pub pid: u32,
    pub name: String,
    pub args: String,
}

pub struct Pane {
    pub id: u32,
    /// The pane's history id: `<created ms>-<id>`. Its archive lives in `history/<uid>/`.
    pub uid: String,
    /// Time travel: the pane shows this replay of its past instead of the live screen.
    pub travel: Option<Box<crate::history::Player>>,
    /// The last search in scroll mode, and whether it goes toward older lines.
    pub find: Option<(String, bool)>,
    pub term: Term<Ev>,
    events: Rc<RefCell<Vec<Event>>>,
    parser: Processor<StdSyncHandler>,
    osc: Scanner,
    input: Option<Sender<Vec<u8>>>,
    master: Option<Box<dyn MasterPty + Send>>,
    /// The terminal taken over from an older daemon (`keeptty upgrade`): its raw fd.
    raw: Option<std::fs::File>,
    pub gen: u64,
    pub shell_pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    pub cwd: String,
    pub alive: bool,
    pub journal: Option<Journal>,
    pub fg: Option<Fg>,
    pub agent: Option<Agent>,
    /// Typed into the new shell once it's ready (used to resume an agent after a restore).
    pub pending_input: Option<String>,
    pub spawned_at: Instant,
    pub first_output: Option<Instant>,
    pub last_output: Instant,
    /// A non-agent command that was running before a restore; `Ctrl-b r` runs it again.
    pub rerun: Option<String>,
    /// What ran here before a restore, until something runs here again: a second crash right
    /// after the first must not lose it.
    pub restored: Option<(crate::persist::SavedFg, Option<crate::agent::Resume>)>,
    pub sel: Option<Sel>,
    pub scroll_mode: bool,
    /// OSC 7577 token for this pane, and the last resume report accepted from it.
    pub token: String,
    pub resume: Option<crate::agent::Resume>,
    pub resume_time: u64,
    /// The pane's title as set with `tmux select-pane -T` (agent teams name their panes).
    pub label: Option<String>,
    /// Pane options set through the tmux shim (border colors, header format, style).
    pub opts: std::collections::HashMap<String, String>,
    /// Keys sent before the shell was ready; typed once it is (see `settled`).
    pub pending_keys: Vec<u8>,
    /// The shell has drawn its first prompt (or 8 s have passed).
    pub settled: bool,
    /// Extra environment for the next spawn (tmux `-e VAR=value`).
    pub extra_env: Vec<(String, String)>,
    /// Keyless: this pane's rules (None: an ordinary pane), what the relay did for it, and
    /// output held back while it might be the start of a real key.
    pub keyless: Option<crate::keyless::PaneRule>,
    pub kl: KeylessStats,
    /// "Don't keep history for this pane": nothing goes to the archive (M6).
    pub no_history: bool,
    pub undo: crate::undo_ui::PaneUndo,
    /// Shared with agents through keeptty's MCP server: "read" or "write" (M6).
    pub share: Option<String>,
    pub mask: crate::keyless::Masker,
    pub mask_at: Option<Instant>,
    unwrap: crate::osc::Unwrap,
}

impl Pane {
    pub fn new(id: u32, cols: u16, rows: u16, cwd: String) -> Pane {
        let events = Rc::new(RefCell::new(Vec::new()));
        let config = Config { scrolling_history: history_lines(), kitty_keyboard: true, ..Default::default() };
        let size = Sz { cols: cols.max(2) as usize, rows: rows.max(1) as usize };
        let term = Term::new(config, &size, Ev(events.clone()));
        Pane {
            id,
            uid: format!("{}-{id}", crate::persist::now_ms()),
            travel: None,
            find: None,
            term,
            events,
            parser: Processor::new(),
            osc: Scanner::default(),
            input: None,
            master: None,
            raw: None,
            gen: 0,
            shell_pid: None,
            cols: cols.max(2),
            rows: rows.max(1),
            title: String::new(),
            cwd,
            alive: false,
            journal: None,
            fg: None,
            agent: None,
            pending_input: None,
            restored: None,
            spawned_at: Instant::now(),
            first_output: None,
            last_output: Instant::now(),
            rerun: None,
            sel: None,
            scroll_mode: false,
            token: uuid::Uuid::new_v4().simple().to_string(),
            resume: None,
            resume_time: 0,
            label: None,
            opts: Default::default(),
            pending_keys: Vec::new(),
            settled: false,
            extra_env: Vec::new(),
            keyless: None,
            kl: KeylessStats::default(),
            no_history: false,
            undo: Default::default(),
            share: None,
            mask: Default::default(),
            mask_at: None,
            unwrap: Default::default(),
        }
    }

    /// Starts a login shell on a new pseudo-terminal. Output arrives as `Msg::Output`.
    pub fn spawn(&mut self, p: &Paths, tx: Sender<Msg>, gen: u64) -> Result<()> {
        let pair = native_pty_system()
            .openpty(PtySize { rows: self.rows, cols: self.cols, pixel_width: 0, pixel_height: 0 })
            .context("openpty")?;
        let mut cmd = CommandBuilder::new(shell::user_shell());
        cmd.arg("-l");
        let dir = if std::path::Path::new(&self.cwd).is_dir() { self.cwd.clone() } else { shell::home() };
        cmd.cwd(&dir);
        shell::pane_env(&mut cmd, p, self.id, &self.token);
        for (k, v) in std::mem::take(&mut self.extra_env) {
            // A lone NUL (impossible in a real value) means: remove this variable.
            if v == "\0" {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        let mut child = pair.slave.spawn_command(cmd).context("spawn shell")?;
        drop(pair.slave);
        let reader = pair.master.try_clone_reader()?;
        let fd = pair.master.as_raw_fd().unwrap_or(-1);
        let mut writer = pair.master.take_writer()?;
        self.shell_pid = child.process_id();
        self.gen = gen;
        self.alive = true;
        self.spawned_at = Instant::now();
        self.first_output = None;
        self.settled = false;
        let id = self.id;

        let out_tx = tx.clone();
        std::thread::spawn(move || read_loop(reader, fd, id, gen, out_tx));
        std::thread::spawn(move || {
            let code = child.wait().map(|s| s.exit_code() as i32).unwrap_or(-1);
            let _ = tx.send(Msg::Exited(id, gen, code));
        });
        // Writes go through their own thread, so a program that stops reading its input
        // (or a huge paste) can never freeze the daemon.
        let (itx, irx) = crossbeam_channel::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            for b in irx {
                if writer.write_all(&b).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });
        self.input = Some(itx);
        self.master = Some(pair.master);
        Ok(())
    }

    pub fn master_fd(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        self.master.as_ref().and_then(|m| m.as_raw_fd()).or_else(|| self.raw.as_ref().map(|f| f.as_raw_fd()))
    }

    /// Takes over a running terminal from an older daemon (`keeptty upgrade`): `fd` is the
    /// terminal's master side, `pid` its shell (still our child: exec keeps the process).
    pub fn adopt(&mut self, fd: i32, pid: u32, tx: Sender<Msg>, gen: u64) -> Result<()> {
        use std::os::fd::FromRawFd;
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            anyhow::bail!("terminal fd {fd} wasn't handed over");
        }
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let master = unsafe { std::fs::File::from_raw_fd(fd) };
        let reader = master.try_clone()?;
        let mut writer = master.try_clone()?;
        self.shell_pid = Some(pid);
        self.gen = gen;
        self.alive = true;
        self.spawned_at = Instant::now();
        self.first_output = Some(Instant::now());
        self.settled = true;
        let id = self.id;
        let out_tx = tx.clone();
        std::thread::spawn(move || read_loop(reader, fd, id, gen, out_tx));
        std::thread::spawn(move || {
            let mut status = 0;
            let r = unsafe { libc::waitpid(pid as i32, &mut status, 0) };
            let code = if r < 0 {
                -1
            } else if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                -1
            };
            let _ = tx.send(Msg::Exited(id, gen, code));
        });
        let (itx, irx) = crossbeam_channel::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            for b in irx {
                if writer.write_all(&b).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });
        self.input = Some(itx);
        self.raw = Some(master);
        Ok(())
    }

    /// Feeds program output to the terminal engine (and the history journal).
    pub fn feed(&mut self, data: &[u8], oscs: &mut Vec<Osc>) {
        let unwrapped = self.unwrap.filter(data);
        let data: &[u8] = &unwrapped;
        if let Some(j) = &mut self.journal {
            j.output(data);
        }
        self.osc.scan(data, oscs);
        self.parser.advance(&mut self.term, data);
        let now = Instant::now();
        self.first_output.get_or_insert(now);
        self.last_output = now;
        if self.sel.is_some() && self.term.grid().display_offset() == 0 {
            // New output moves the text under a selection; drop the highlight.
            self.sel = None;
        }
    }

    /// Feeds bytes without journaling (used when replaying saved history). Old output may ask
    /// the terminal things ("what are you?"); nobody waits for those answers any more, and the
    /// new shell would take them as typed.
    pub fn feed_quiet(&mut self, data: &[u8]) {
        let waiting = self.take_events();
        self.parser.advance(&mut self.term, data);
        *self.events.borrow_mut() = waiting;
    }

    /// The end of a replay: a program that was killed may have left a screen update open.
    pub fn feed_ended(&mut self) {
        if self.parser.sync_timeout().sync_timeout().is_some() {
            let waiting = self.take_events();
            self.parser.stop_sync(&mut self.term);
            *self.events.borrow_mut() = waiting;
        }
    }

    /// What a fresh terminal of this pane's size needs to look exactly like it: the main
    /// screen (with its scrollback if asked), a full-screen program's screen on top if one is
    /// up, and the terminal modes the program set (`keeptty attach -p`).
    pub fn snapshot(&mut self, scrollback: bool) -> Vec<u8> {
        use alacritty_terminal::term::TermMode;
        use crate::persist;
        let modes = self.term.mode().bits();
        let main = |t: &Term<Ev>| if scrollback { persist::serialize(t) } else { persist::serialize_screen(t) };
        let mut out;
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            let alt = persist::serialize_screen(&self.term);
            self.term.swap_alt();
            out = main(&self.term);
            // Going back to the alternate screen clears it: draw it again.
            self.term.swap_alt();
            self.feed_quiet(&alt);
            out.extend_from_slice(b"\x1b[?1049h");
            out.extend_from_slice(&alt);
        } else {
            out = main(&self.term);
        }
        out.extend(persist::mode_seq(modes));
        out
    }

    /// Ends a synchronized update the program never closed (it has a timeout).
    pub fn check_sync_timeout(&mut self) {
        if let Some(t) = self.parser.sync_timeout().sync_timeout() {
            if Instant::now() >= t {
                self.parser.stop_sync(&mut self.term);
            }
        }
    }

    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.borrow_mut())
    }

    pub fn write(&self, bytes: &[u8]) {
        if let Some(tx) = &self.input {
            let _ = tx.send(bytes.to_vec());
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(Sz { cols: cols as usize, rows: rows as usize });
        if let Some(m) = &self.master {
            let _ = m.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        } else if let Some(fd) = self.master_fd() {
            let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
        }
        if let Some(j) = &mut self.journal {
            j.resize(cols, rows);
        }
    }

    /// Hangs up the pane's shell and everything in its process group.
    pub fn hangup(&mut self) {
        if let Some(pid) = self.shell_pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGHUP);
                libc::kill(pid as i32, libc::SIGHUP);
            }
        }
        self.input = None;
        self.master = None;
        self.raw = None;
    }

    pub fn scroll(&mut self, delta: i32) {
        self.term.scroll_display(alacritty_terminal::grid::Scroll::Delta(delta));
    }

    pub fn offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// The last `n` lines of history and screen, with soft-wrapped lines joined back
    /// together (like `tmux capture-pane -J`).
    pub fn capture(&self, n: usize) -> String {
        let grid = self.term.grid();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let cols = grid.columns();
        let mut lines: Vec<String> = Vec::new();
        let mut joining = false;
        for l in top..=bottom {
            let row = &grid[Line(l)];
            let mut s = String::new();
            for x in 0..cols {
                let c = &row[Column(x)];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) || c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(if c.c < ' ' { ' ' } else { c.c });
                if let Some(z) = c.zerowidth() {
                    s.extend(z.iter());
                }
            }
            let wraps = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            if joining {
                lines.last_mut().unwrap().push_str(&s);
            } else {
                lines.push(s);
            }
            if !wraps {
                let last = lines.last_mut().unwrap();
                let t = last.trim_end().len();
                last.truncate(t);
            }
            joining = wraps;
        }
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let start = lines.len().saturating_sub(n);
        lines[start..].join("\n")
    }

    /// Text of a selection, joining soft-wrapped lines and trimming trailing spaces.
    pub fn selection_text(&self, sel: &Sel) -> String {
        let grid = self.term.grid();
        let cols = grid.columns();
        let ((l0, c0), (l1, c1)) = sel.ordered();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let mut out = String::new();
        for l in l0.max(top)..=l1.min(bottom) {
            let row = &grid[Line(l)];
            let from = if l == l0 { c0 as usize } else { 0 };
            let to = if l == l1 { (c1 as usize).min(cols - 1) } else { cols - 1 };
            let mut s = String::new();
            for x in from..=to {
                let c = &row[Column(x)];
                if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                s.push(if c.c < ' ' { ' ' } else { c.c });
            }
            let wraps = row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
            if l != l1 && wraps {
                out.push_str(&s);
            } else {
                out.push_str(s.trim_end());
                if l != l1 {
                    out.push('\n');
                }
            }
        }
        out
    }

    /// The row index of the last line with text on the visible screen.
    pub fn last_text_row(&self) -> Option<usize> {
        let grid = self.term.grid();
        (0..grid.screen_lines()).rev().find(|&y| {
            let row = &grid[Line(y as i32)];
            (0..grid.columns()).any(|x| row[Column(x)].c != ' ')
        })
    }
}

/// What the Keyless relay did for one pane.
#[derive(Default, Clone, Debug, serde::Serialize)]
pub struct KeylessStats {
    pub swapped: u32,
    pub blocked: u32,
    pub kept: u32,
    pub masked: u32,
    pub tls_refused: u32,
    pub last_blocked: Option<String>,
    pub last_swap: Option<String>,
}

// ---------- reading a terminal, and holding still for `keeptty upgrade` ----------

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Set by `keeptty upgrade`: every reader stops reading (unread output stays in the kernel for
/// the new daemon) once what it already read is on its way to the main loop.
static HOLD: AtomicBool = AtomicBool::new(false);
static READERS: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicUsize = AtomicUsize::new(0);

/// A pipe that wakes every reader at once when a hold starts (readers sleep in poll() on
/// it and their terminal, so an idle pane costs nothing).
fn wake_pipe() -> (i32, i32) {
    static PIPE: OnceLock<(i32, i32)> = OnceLock::new();
    *PIPE.get_or_init(|| {
        let mut fds = [-1i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return (-1, -1);
        }
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            }
        }
        (fds[0], fds[1])
    })
}

/// Stops all terminal readers; true once every one has stopped (within `wait`).
pub fn hold_readers(wait: std::time::Duration) -> bool {
    HOLD.store(true, Ordering::SeqCst);
    let (_, w) = wake_pipe();
    if w >= 0 {
        unsafe { libc::write(w, b"h".as_ptr().cast(), 1) };
    }
    let t0 = Instant::now();
    while t0.elapsed() < wait {
        if HELD.load(Ordering::SeqCst) >= READERS.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    false
}

/// The upgrade didn't happen: readers carry on.
pub fn release_readers() {
    let (r, _) = wake_pipe();
    let mut b = [0u8; 16];
    while r >= 0 && unsafe { libc::read(r, b.as_mut_ptr().cast(), b.len()) } > 0 {}
    HOLD.store(false, Ordering::SeqCst);
}

fn read_loop(mut reader: impl Read, fd: i32, id: u32, gen: u64, tx: Sender<Msg>) {
    READERS.fetch_add(1, Ordering::SeqCst);
    let (wake, _) = wake_pipe();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if HOLD.load(Ordering::SeqCst) {
            HELD.fetch_add(1, Ordering::SeqCst);
            while HOLD.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            HELD.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        if fd >= 0 && wake >= 0 {
            let mut p = [libc::pollfd { fd, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 }];
            let r = unsafe { libc::poll(p.as_mut_ptr(), 2, -1) };
            if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if r > 0 && p[0].revents == 0 {
                continue; // woken for a hold
            }
        }
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(Msg::Output(id, gen, buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        }
    }
    READERS.fetch_sub(1, Ordering::SeqCst);
}
