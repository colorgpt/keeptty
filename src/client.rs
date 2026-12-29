//! The `keeptty` command you type. `keeptty` (or `keeptty attach`) draws a session in your current
//! terminal; other commands (`keeptty ls`, `keeptty split`, ...) ask the daemon and print the answer.
//! If no daemon is running, `keeptty` starts one in the background, detached from this terminal.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::paths::{self, Paths};
use crate::proto;

fn start_daemon(p: &Paths) -> Result<()> {
    std::fs::create_dir_all(&p.home)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&p.log)?;
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("__daemon").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // Its own session: closing this terminal (SIGHUP) never reaches the daemon.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the keeptty daemon")?;
    // It starts the real server and leaves (`server::detach`). Collected on a thread: a file
    // replaced by an older keeptty since we started would stay, and be the server itself.
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn connect(p: &Paths, autostart: bool) -> Result<UnixStream> {
    if let Ok(s) = UnixStream::connect(&p.sock) {
        return Ok(s);
    }
    if !autostart {
        bail!("no keeptty server is running");
    }
    start_daemon(p)?;
    let t0 = Instant::now();
    loop {
        if let Ok(s) = UnixStream::connect(&p.sock) {
            return Ok(s);
        }
        if t0.elapsed() > Duration::from_secs(10) {
            bail!("the keeptty daemon didn't start; see {}", p.log.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn cwd() -> String {
    std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_else(|_| crate::shell::home())
}

fn tty_size() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
        (ws.ws_col, ws.ws_row)
    } else {
        (80, 24)
    }
}

/// This terminal's name ("ttys003"), for the list of terminals attached.
fn tty_name() -> String {
    let mut buf = [0 as libc::c_char; 128];
    if unsafe { libc::ttyname_r(0, buf.as_mut_ptr(), buf.len()) } != 0 {
        return String::new();
    }
    let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().to_string();
    name.strip_prefix("/dev/").unwrap_or(&name).to_string()
}

struct RawMode(libc::termios);

impl RawMode {
    fn enter() -> Result<RawMode> {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } != 0 {
            bail!("stdin is not a terminal");
        }
        let orig = t;
        unsafe {
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
        Ok(RawMode(orig))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.0);
        }
    }
}

/// The window's side of the socket. During `keeptty upgrade` it keeps what you type until the
/// new server has answered, so no key is lost and typing carries on by itself.
struct Link {
    sock: UnixStream,
    held: Option<Vec<u8>>,
}

/// More than this typed or pasted during an upgrade is dropped.
const HOLD_MAX: usize = 4 << 20;

impl Link {
    fn json(&mut self, v: &Value) -> std::io::Result<()> {
        proto::write_frame(&mut self.sock, proto::JSON, v.to_string().as_bytes())
    }

    fn input(&mut self, data: &[u8]) {
        if self.held.is_none() && proto::write_frame(&mut self.sock, proto::INPUT, data).is_ok() {
            return;
        }
        // Being replaced, or gone (then the main loop ends the window).
        let h = self.held.get_or_insert_default();
        if h.len() + data.len() <= HOLD_MAX {
            h.extend_from_slice(data);
        }
    }

    /// The old server is about to be replaced. It waits for this answer: after it, no more keys
    /// come from here, so it can't miss one.
    fn hold(&mut self) {
        let _ = self.json(&json!({ "op": "held" }));
        self.held.get_or_insert_default();
    }

    /// The server answered: send it what was typed meanwhile.
    fn release(&mut self) {
        let Some(h) = self.held.take() else { return };
        for (i, part) in h.chunks(16 * 1024).enumerate() {
            if proto::write_frame(&mut self.sock, proto::INPUT, part).is_err() {
                self.held = Some(h[i * 16 * 1024..].to_vec());
                return;
            }
        }
    }
}

const INIT: &[u8] = b"\x1b[?1049h\x1b[H\x1b[2J\x1b[?7l\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b]10;?\x07\x1b]11;?\x07";
const RESET: &[u8] = b"\x1b[?2026l\x1b[=0;1u\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b[?7h\x1b[0m\x1b[0 q\x1b[?25h\x1b[?1049l";

/// Sets the terminal up for keeptty's screen.
fn init(out: &mut impl Write) -> std::io::Result<()> {
    if crate::config::get().mouse {
        out.write_all(INIT)?;
    } else {
        // mouse = false in config.toml: your terminal keeps the mouse (its own selection).
        out.write_all(&String::from_utf8_lossy(INIT).replace("\x1b[?1000h\x1b[?1002h\x1b[?1006h", "").into_bytes())?;
    }
    out.flush()
}

/// `Ctrl-b C-z`: puts the terminal back and stops this process, like any program on Ctrl-z.
/// Returns when the shell brings it back (`fg`).
fn suspend(out: &mut impl Write, orig: &libc::termios) -> Result<()> {
    out.write_all(RESET)?;
    out.flush()?;
    unsafe {
        libc::tcsetattr(0, libc::TCSANOW, orig);
        libc::signal(libc::SIGTSTP, libc::SIG_DFL);
        libc::kill(libc::getpid(), libc::SIGTSTP);
    }
    // The signal may take a moment to stop every thread; `fg` continues here.
    std::thread::sleep(Duration::from_millis(50));
    std::mem::forget(RawMode::enter()?);
    init(out)?;
    Ok(())
}

pub fn attach(args: &[String]) -> Result<i32> {
    if std::env::var_os("KEEPTTY_PANE").is_some() && std::env::var_os("KEEPTTY_NESTED").is_none() {
        eprintln!("keeptty: you're already inside a keeptty pane. Detach first (Ctrl-b d), or set KEEPTTY_NESTED=1.");
        return Ok(1);
    }
    if unsafe { libc::isatty(0) } == 0 || unsafe { libc::isatty(1) } == 0 {
        bail!("keeptty attach needs a terminal");
    }
    let p = paths::get();
    // `-p %3`: passthrough, one pane straight to this terminal (no keeptty screen around it).
    let pane = crate::server::opt(args, "-p").or_else(|| crate::server::opt(args, "--pane"));
    let sock = connect(&p, pane.is_none())?;
    let session = crate::server::opt(args, "-t");
    let (cols, rows) = tty_size();
    let link = Arc::new(Mutex::new(Link { sock: sock.try_clone()?, held: None }));
    let mut hello = json!({
        "op": "attach", "version": proto::VERSION, "cols": cols, "rows": rows, "session": session, "cwd": cwd(),
        "suspend": pane.is_none(), "tty": tty_name(),
    });
    if let Some(pane) = &pane {
        hello["passthrough"] = json!(if pane.starts_with('%') { pane.clone() } else { format!("%{pane}") });
    }
    link.lock().unwrap().json(&hello)?;

    let raw = RawMode::enter()?;
    let mut out = std::io::stdout();
    // With `-p` the pane draws everything; nothing to set up.
    if pane.is_none() {
        init(&mut out)?;
    }

    // Keyboard and mouse -> daemon.
    {
        let link = link.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            let mut stdin = std::io::stdin();
            loop {
                match stdin.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => link.lock().unwrap().input(&buf[..n]),
                }
            }
        });
    }
    // Window resizes -> daemon; SIGTERM/SIGHUP -> put the terminal back and leave.
    {
        let link = link.clone();
        let mut signals = signal_hook::iterator::Signals::new([libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP])?;
        let orig = raw.0;
        std::thread::spawn(move || {
            for s in signals.forever() {
                if s == libc::SIGWINCH {
                    let mut l = link.lock().unwrap();
                    let (c, r) = tty_size();
                    let _ = l.json(&json!({ "op": "resize", "cols": c, "rows": r }));
                } else {
                    let mut o = std::io::stdout();
                    let _ = o.write_all(RESET);
                    let _ = o.flush();
                    unsafe { libc::tcsetattr(0, libc::TCSANOW, &orig) };
                    std::process::exit(0);
                }
            }
        });
    }

    // Daemon -> screen. `keeptty upgrade` replaces the daemon under us: it says "reconnect",
    // and we attach to the new one (retrying while the old one finishes handing over).
    let mut r = sock;
    let mut why = String::from("lost the connection to the keeptty server");
    let mut upgrading: Option<(Instant, Value)> = None;
    loop {
        let mut exited = false;
        while let Ok(Some((kind, data))) = proto::read_frame(&mut r) {
            match kind {
                proto::OUTPUT => {
                    link.lock().unwrap().release();
                    out.write_all(&data)?;
                    out.flush()?;
                }
                proto::JSON => {
                    let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
                    if v["op"] == "attached" {
                        link.lock().unwrap().release();
                    }
                    if v["op"] == "exit" {
                        why = v["msg"].as_str().unwrap_or("detached").to_string();
                        exited = true;
                        break;
                    }
                    if v["op"] == "suspend" {
                        suspend(&mut out, &raw.0)?;
                        let mut l = link.lock().unwrap();
                        let (cols, rows) = tty_size();
                        let _ = l.json(&json!({ "op": "resize", "cols": cols, "rows": rows }));
                        let _ = l.json(&json!({ "op": "resume" }));
                    }
                    if v["op"] == "reconnect" {
                        link.lock().unwrap().hold();
                        upgrading = Some((Instant::now(), v));
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some((since, v)) = upgrading.as_ref().filter(|u| !exited && u.0.elapsed() < Duration::from_secs(20)) else { break };
        let _ = since;
        std::thread::sleep(Duration::from_millis(150));
        let Ok(s) = UnixStream::connect(&p.sock) else { continue };
        let Ok(w) = s.try_clone() else { continue };
        let mut l = link.lock().unwrap();
        l.sock = w;
        l.held.get_or_insert_default();
        let (cols, rows) = tty_size();
        let mut msg = json!({
            "op": "attach", "version": proto::VERSION, "cols": cols, "rows": rows, "session": v["session"], "cwd": cwd(),
            "suspend": pane.is_none(), "tty": tty_name(),
        });
        if let Some(pane) = v["pane"].as_str() {
            msg["passthrough"] = json!(pane);
            msg["screen_only"] = json!(true); // the scrollback is already on this terminal
        }
        if l.json(&msg).is_err() {
            continue;
        }
        r = s;
    }
    if pane.is_some() {
        // Stay on the main screen, where the pane's output now is (its scrollback too).
        out.write_all(&RESET[..RESET.len() - b"\x1b[?1049l".len()])?;
        out.write_all(b"\r\n")?;
    } else {
        out.write_all(RESET)?;
    }
    out.flush()?;
    drop(raw);
    println!("[keeptty: {why}]");
    Ok(0)
}

/// Asks a running daemon a command and returns what it printed; `None` if none runs.
pub fn query(args: &[&str]) -> Result<Option<String>> {
    let p = paths::get();
    let Ok(mut sock) = connect(&p, false) else { return Ok(None) };
    let msg = json!({ "op": "cmd", "version": proto::VERSION, "args": args, "cwd": cwd() });
    proto::write_frame(&mut sock, proto::JSON, msg.to_string().as_bytes())?;
    while let Some((kind, data)) = proto::read_frame(&mut sock)? {
        if kind != proto::JSON {
            continue;
        }
        let v: Value = serde_json::from_slice(&data)?;
        if v["op"] == "result" {
            return Ok(Some(v["out"].as_str().unwrap_or("").to_string()));
        }
    }
    Ok(None)
}

/// Waits until everything that ended before now is in the history archive (see
/// `history::Archiver::then`). An older server doesn't know this and answers at once.
pub fn settle() {
    let Ok(mut sock) = connect(&paths::get(), false) else { return };
    let _ = sock.set_read_timeout(Some(crate::history::SETTLE));
    let msg = json!({ "op": "cmd", "version": proto::VERSION, "args": ["settle"] });
    if proto::write_frame(&mut sock, proto::JSON, msg.to_string().as_bytes()).is_ok() {
        let _ = proto::read_frame(&mut sock);
    }
}

/// Sends one JSON request and returns the daemon's (code, output).
pub fn request(msg: &Value, autostart: bool) -> Result<(i32, String)> {
    let p = paths::get();
    let mut sock = connect(&p, autostart)?;
    let mut msg = msg.clone();
    if msg["cwd"].is_null() {
        msg["cwd"] = json!(cwd());
    }
    if msg["pane"].is_null() {
        msg["pane"] = json!(std::env::var("KEEPTTY_PANE").ok());
    }
    proto::write_frame(&mut sock, proto::JSON, msg.to_string().as_bytes())?;
    while let Some((kind, data)) = proto::read_frame(&mut sock)? {
        if kind != proto::JSON {
            continue;
        }
        let v: Value = serde_json::from_slice(&data)?;
        if v["op"] == "result" {
            return Ok((v["code"].as_i64().unwrap_or(0) as i32, v["out"].as_str().unwrap_or("").to_string()));
        }
    }
    bail!("the keeptty server closed the connection")
}

pub fn command(args: &[String]) -> Result<i32> {
    let p = paths::get();
    let first = args.first().map(String::as_str).unwrap_or("");
    let autostart = matches!(first, "new" | "new-session");
    let mut sock = match connect(&p, autostart) {
        Ok(s) => s,
        Err(e) => {
            if matches!(first, "ls" | "list" | "inbox" | "status") {
                println!("no keeptty server is running");
                return Ok(1);
            }
            if first == "kill-server" {
                return Ok(0);
            }
            return Err(e);
        }
    };
    let msg = json!({
        "op": "cmd", "version": proto::VERSION, "args": args, "cwd": cwd(),
        "pane": std::env::var("KEEPTTY_PANE").ok(),
    });
    proto::write_frame(&mut sock, proto::JSON, msg.to_string().as_bytes())?;
    while let Some((kind, data)) = proto::read_frame(&mut sock)? {
        if kind != proto::JSON {
            continue;
        }
        let v: Value = serde_json::from_slice(&data)?;
        if v["op"] == "result" {
            let out = v["out"].as_str().unwrap_or("");
            if !out.is_empty() {
                if out.ends_with('\n') {
                    print!("{out}");
                } else {
                    println!("{out}");
                }
            }
            if first == "kill-server" {
                // Wait for the socket to disappear, so `keeptty` right after starts fresh.
                let t0 = Instant::now();
                while p.sock.exists() && t0.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            return Ok(v["code"].as_i64().unwrap_or(0) as i32);
        }
    }
    Ok(1)
}

/// `keeptty hook <Event>`: called by Claude Code's hooks inside a keeptty pane. Reads the hook's
/// JSON from stdin and tells the daemon. Always quiet and always exits 0, so it can never
/// get in Claude's way.
pub fn hook(args: &[String]) -> Result<i32> {
    let Some(event) = args.first() else { return Ok(0) };
    let Ok(pane) = std::env::var("KEEPTTY_PANE") else { return Ok(0) };
    let mut input = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut input);
    let data: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    if event == "UserPromptSubmit" && crate::undo_hook::slash(data["prompt"].as_str().unwrap_or("")).is_some() {
        return Ok(0); // The add-on answers it, so no turn starts.
    }
    let p = paths::get();
    if let Ok(mut s) = UnixStream::connect(&p.sock) {
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let msg = json!({ "op": "hook", "version": proto::VERSION, "pane": pane, "event": event, "data": data });
        let _ = proto::write_frame(&mut s, proto::JSON, msg.to_string().as_bytes());
        // The daemon may hold a tool's hook until the project is copied (see undo_ui.rs).
        let _ = s.set_read_timeout(Some(Duration::from_millis(4600)));
        let _ = proto::read_frame(&mut s);
    }
    Ok(0)
}
