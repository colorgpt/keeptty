//! keeptty speaks tmux. Programs that drive tmux (Claude Code's agent teams, scripts,
//! orchestrators) run `tmux split-window ...`; inside keeptty that `tmux` is keeptty itself (a
//! link in keeptty's `bin`), and the daemon carries the command out on its own panes.
//!
//! Only programs started by keeptty's `claude` wrapper see a `$TMUX` that points at keeptty.
//! Anywhere else, `tmux` runs your real tmux, untouched (see `shim`).
//!
//! Covered: targets (`%3`, `@2`, `$1`, `name:1.0`, ...), formats (`#{pane_id}`,
//! `#{?cond,a,b}`, `#{==:a,b}`, `#S`, ...), and the commands agents and scripts use:
//! split-window, new-window, new-session, send-keys, display-message, list-*, select-*,
//! select-layout, resize-pane, kill-*, break-pane, join-pane, swap-pane, set/show-option,
//! has-session, switch-client, capture-pane, the paste buffers, and wait-for.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::TermMode;
use serde_json::{json, Value};

use crate::layout::{neighbor, Dir, Node, Rect};
use crate::paths;
use crate::proto;
use crate::render::{self, C};
use crate::server::{copy_to_clipboard, Server, Window};
use crate::shell;

/// What tmux would report as its version. Programs only check that `tmux -V` works.
pub const VERSION: &str = "3.4";

/// Title line format when a program turns titles on without setting its own.
pub const DEFAULT_BORDER_FORMAT: &str = "#{?pane_active,#[bold],} #{pane_index} #{pane_title} #[default]";

/// A resolved target: session index, window index, pane id.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ctx {
    pub si: usize,
    pub wi: usize,
    pub pane: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Session,
    Window,
    Pane,
}

/// One tmux request from a client: who asked (the pane in `$TMUX_PANE`), from where.
struct Req {
    cid: u32,
    caller: Option<u32>,
    cwd: String,
    stdin: Option<String>,
    env: Vec<(String, String)>,
    /// `cid` is a person's window (a key, or the `Ctrl-b :` line), not a program's request.
    person: bool,
}

enum Reply {
    Out(String),
    /// Answer later (wait-for).
    Defer,
}

type R = Result<Reply, String>;

// ---------- arguments ----------

struct Args {
    flags: HashSet<char>,
    vals: HashMap<char, Vec<String>>,
    pos: Vec<String>,
}

impl Args {
    fn parse(args: &[String], bools: &str, vals: &str) -> Result<Args, String> {
        let mut a = Args { flags: HashSet::new(), vals: HashMap::new(), pos: Vec::new() };
        let mut i = 0;
        while i < args.len() {
            let s = &args[i];
            if s == "--" {
                i += 1;
                break;
            }
            if !s.starts_with('-') || s.len() < 2 {
                break;
            }
            let chars: Vec<char> = s[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                if bools.contains(c) {
                    a.flags.insert(c);
                    j += 1;
                } else if vals.contains(c) {
                    let rest: String = chars[j + 1..].iter().collect();
                    let v = if !rest.is_empty() {
                        rest
                    } else {
                        i += 1;
                        args.get(i).cloned().ok_or_else(|| format!("-{c} expects an argument"))?
                    };
                    a.vals.entry(c).or_default().push(v);
                    break;
                } else {
                    return Err(format!("unknown flag -{c}"));
                }
            }
            i += 1;
        }
        a.pos = args[i.min(args.len())..].to_vec();
        Ok(a)
    }
    fn has(&self, c: char) -> bool {
        self.flags.contains(&c)
    }
    fn val(&self, c: char) -> Option<&str> {
        self.vals.get(&c).and_then(|v| v.last()).map(String::as_str)
    }
    fn all(&self, c: char) -> Vec<String> {
        self.vals.get(&c).cloned().unwrap_or_default()
    }
}

/// tmux commands: canonical name, aliases, boolean flags, flags taking a value.
const COMMANDS: &[(&str, &[&str], &str, &str)] = &[
    ("attach-session", &["attach", "a"], "dErx", "cft"),
    ("break-pane", &["breakp"], "abdP", "Fnst"),
    ("capture-pane", &["capturep"], "aCeJNpPqT", "bESt"),
    ("clear-history", &["clearhist"], "H", "t"),
    ("copy-mode", &[], "eHMuqd", "st"),
    ("delete-buffer", &["deleteb"], "", "b"),
    ("detach-client", &["detach"], "aP", "Est"),
    ("display-message", &["display"], "aCIlNpv", "cdFt"),
    ("has-session", &["has"], "", "t"),
    ("join-pane", &["joinp"], "bdfhv", "lpst"),
    ("kill-pane", &["killp"], "a", "t"),
    ("kill-server", &[], "", ""),
    ("kill-session", &[], "aC", "t"),
    ("kill-window", &["killw"], "a", "t"),
    ("last-pane", &["lastp"], "deZ", "t"),
    ("last-window", &["last"], "", "t"),
    ("list-keys", &["lsk"], "1aN", "PT"),
    ("list-buffers", &["lsb"], "", "Ff"),
    ("list-clients", &["lsc"], "", "Fft"),
    ("list-panes", &["lsp"], "as", "Fft"),
    ("list-sessions", &["ls"], "", "Ff"),
    ("list-windows", &["lsw"], "a", "Fft"),
    ("load-buffer", &["loadb"], "w", "bt"),
    ("move-pane", &["movep"], "bdfhv", "lpst"),
    ("move-window", &["movew"], "abdr", "st"),
    ("new-session", &["new"], "AdDEPX", "cefFnstxy"),
    ("new-window", &["neww"], "abdkPS", "cefFnt"),
    ("next-layout", &["nextl"], "", "t"),
    ("next-window", &["next"], "a", "t"),
    ("paste-buffer", &["pasteb"], "dpr", "bst"),
    ("previous-layout", &["prevl"], "", "t"),
    ("previous-window", &["prev"], "a", "t"),
    ("refresh-client", &["refresh"], "cDlLRSU", "ACBfFt"),
    ("rename-session", &["rename"], "", "t"),
    ("rename-window", &["renamew"], "", "t"),
    ("resize-pane", &["resizep"], "DLMRTUZ", "txy"),
    ("respawn-pane", &["respawnp"], "k", "cet"),
    ("respawn-window", &["respawnw"], "k", "cet"),
    ("rotate-window", &["rotatew"], "DUZ", "t"),
    ("save-buffer", &["saveb"], "a", "b"),
    ("select-layout", &["selectl"], "Enop", "t"),
    ("select-pane", &["selectp"], "DdeLlMmRUZ", "PTt"),
    ("select-window", &["selectw"], "lnpT", "t"),
    ("send-keys", &["send"], "FHKlMRX", "Nt"),
    ("set-buffer", &["setb"], "aw", "bnt"),
    ("set-environment", &["setenv"], "Fhgru", "t"),
    ("set-option", &["set"], "aFgopqsuUw", "t"),
    ("set-window-option", &["setw"], "aFgoqu", "t"),
    ("show-buffer", &["showb"], "", "b"),
    ("show-environment", &["showenv"], "hgs", "t"),
    ("show-options", &["show"], "AgHpqsvw", "t"),
    ("show-window-options", &["showw"], "gv", "t"),
    ("source-file", &["source"], "Fnqv", "t"),
    ("split-window", &["splitw"], "bdfhIPvZ", "cefFlpt"),
    ("start-server", &["start"], "", ""),
    ("swap-pane", &["swapp"], "dDUZ", "st"),
    ("swap-window", &["swapw"], "d", "st"),
    ("switch-client", &["switchc"], "ElnprZ", "ctT"),
    ("wait-for", &["wait"], "LSU", ""),
    ("bind-key", &["bind"], "nr", "NTt"),
    ("unbind-key", &["unbind"], "anq", "Tt"),
    ("set-hook", &[], "agpRuw", "t"),
];

/// Commands keeptty doesn't do yet; they fail with a clear message instead of "unknown".
/// (Lists, prompts and pane numbers do work for a person: see binds.rs.)
const UNSUPPORTED: &[&str] = &[
    "display-popup", "popup", "display-menu", "menu", "run-shell", "run", "if-shell", "if", "choose-tree",
    "choose-buffer", "choose-client", "command-prompt", "confirm-before", "confirm", "pipe-pane", "pipep", "link-window",
    "linkw", "unlink-window", "unlinkw", "resize-window", "resizew", "lock-server", "lock-session", "lock-client",
    "clock-mode", "customize-mode", "display-panes", "displayp", "find-window", "findw", "show-messages", "showmsgs",
    "suspend-client", "suspendc", "send-prefix",
];

/// Does tmux have a command by this name (or short name)?
pub fn knows(name: &str) -> bool {
    lookup(name).is_some() || UNSUPPORTED.contains(&name)
}

/// The full names of the commands keeptty answers.
pub fn names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|c| c.0)
}

fn lookup(name: &str) -> Option<&'static (&'static str, &'static [&'static str], &'static str, &'static str)> {
    if let Some(c) = COMMANDS.iter().find(|c| c.0 == name || c.1.contains(&name)) {
        return Some(c);
    }
    let m: Vec<_> = COMMANDS.iter().filter(|c| c.0.starts_with(name)).collect();
    if m.len() == 1 {
        Some(m[0])
    } else {
        None
    }
}

/// `a ; b` on the command line is two commands.
fn split_commands(args: &[String]) -> Vec<Vec<String>> {
    let mut out = vec![vec![]];
    for a in args {
        if a == ";" {
            out.push(vec![]);
        } else if let Some(x) = a.strip_suffix("\\;") {
            if !x.is_empty() {
                out.last_mut().unwrap().push(x.to_string());
            }
            out.push(vec![]);
        } else {
            out.last_mut().unwrap().push(a.clone());
        }
    }
    out.into_iter().filter(|c| !c.is_empty()).collect()
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// A pane command from tmux arguments: one argument is a shell command line, several are
/// a program and its arguments.
fn command_line(pos: &[String]) -> Option<String> {
    match pos {
        [] => None,
        [one] => Some(one.clone()),
        many => Some(many.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")),
    }
}

/// `N` cells or `N%` of `total`.
fn size_of(s: &str, total: u16) -> Option<u16> {
    if let Some(p) = s.strip_suffix('%') {
        let p: f32 = p.parse().ok()?;
        Some(((total as f32) * p / 100.0).round().max(1.0) as u16)
    } else {
        s.parse().ok()
    }
}

/// tmux key names (Enter, C-c, M-x, F5, BTab, ...). `None`: not a key name, send the text.
pub fn key(k: &str) -> Option<Vec<u8>> {
    let named: Option<&[u8]> = match k {
        "Enter" | "C-m" | "KPEnter" => Some(b"\r"),
        "Escape" | "Esc" | "C-[" => Some(b"\x1b"),
        "Tab" | "C-i" => Some(b"\t"),
        "BTab" | "S-Tab" => Some(b"\x1b[Z"),
        "Space" => Some(b" "),
        "BSpace" => Some(b"\x7f"),
        "Up" => Some(b"\x1b[A"),
        "Down" => Some(b"\x1b[B"),
        "Right" => Some(b"\x1b[C"),
        "Left" => Some(b"\x1b[D"),
        "Home" => Some(b"\x1b[H"),
        "End" => Some(b"\x1b[F"),
        "IC" | "Insert" => Some(b"\x1b[2~"),
        "DC" | "Delete" => Some(b"\x1b[3~"),
        "PageUp" | "PgUp" | "PPage" => Some(b"\x1b[5~"),
        "PageDown" | "PgDn" | "NPage" => Some(b"\x1b[6~"),
        "C-Space" | "C-@" => Some(b"\x00"),
        "F1" => Some(b"\x1bOP"),
        "F2" => Some(b"\x1bOQ"),
        "F3" => Some(b"\x1bOR"),
        "F4" => Some(b"\x1bOS"),
        "F5" => Some(b"\x1b[15~"),
        "F6" => Some(b"\x1b[17~"),
        "F7" => Some(b"\x1b[18~"),
        "F8" => Some(b"\x1b[19~"),
        "F9" => Some(b"\x1b[20~"),
        "F10" => Some(b"\x1b[21~"),
        "F11" => Some(b"\x1b[23~"),
        "F12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(b) = named {
        return Some(b.to_vec());
    }
    if let Some(rest) = k.strip_prefix("M-") {
        let mut v = vec![0x1b];
        v.extend(key(rest).unwrap_or_else(|| rest.as_bytes().to_vec()));
        return Some(v);
    }
    if let Some(rest) = k.strip_prefix("C-").or_else(|| k.strip_prefix('^').filter(|r| r.len() == 1)) {
        if let Some(r) = rest.strip_prefix("M-") {
            let mut v = vec![0x1b];
            v.extend(key(&format!("C-{r}"))?);
            return Some(v);
        }
        if rest.len() == 1 {
            let b = rest.as_bytes()[0].to_ascii_lowercase();
            return match b {
                b'a'..=b'z' => Some(vec![b - b'a' + 1]),
                b'\\' => Some(vec![0x1c]),
                b']' => Some(vec![0x1d]),
                b'^' | b'~' => Some(vec![0x1e]),
                b'_' | b'/' | b'?' => Some(vec![0x1f]),
                _ => None,
            };
        }
    }
    None
}

// ---------- styles (for title lines) ----------

/// A tmux color name: `red`, `brightblue`, `colour208`, `#ff8800`, `default`.
pub fn color(name: &str) -> Option<C> {
    let base = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    let n = name.trim().to_lowercase();
    if n == "default" || n == "terminal" {
        return Some(C::D);
    }
    if let Some(i) = base.iter().position(|b| *b == n) {
        return Some(C::I(i as u8));
    }
    if let Some(b) = n.strip_prefix("bright") {
        return base.iter().position(|x| *x == b).map(|i| C::I(8 + i as u8));
    }
    if let Some(num) = n.strip_prefix("colour").or_else(|| n.strip_prefix("color")) {
        return num.parse::<u8>().ok().map(C::I);
    }
    if let Some(hex) = n.strip_prefix('#').filter(|h| h.len() == 6) {
        let v = u32::from_str_radix(hex, 16).ok()?;
        return Some(C::R((v >> 16) as u8, (v >> 8) as u8, v as u8));
    }
    None
}

/// The `fg=` color in a tmux style such as `bg=default,fg=blue`.
pub fn style_fg(style: &str) -> Option<C> {
    style
        .split([',', ' '])
        .find_map(|part| part.trim().strip_prefix("fg=").and_then(color))
        .filter(|c| *c != C::D)
}

/// Splits text with `#[fg=red,bold]` style markers into (text, color, attributes) runs.
pub fn styled_segments(text: &str) -> Vec<(String, C, u16)> {
    let mut out = vec![];
    let (mut fg, mut at) = (C::D, 0u16);
    let mut cur = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("#[") {
        cur.push_str(&rest[..i]);
        let Some(j) = rest[i..].find(']') else {
            cur.push_str(&rest[i..]);
            rest = "";
            break;
        };
        if !cur.is_empty() {
            out.push((std::mem::take(&mut cur), fg, at));
        }
        for part in rest[i + 2..i + j].split([',', ' ']) {
            match part.trim() {
                "default" | "none" => {
                    fg = C::D;
                    at = 0;
                }
                "bold" | "bright" => at |= render::A_BOLD,
                "nobold" => at &= !render::A_BOLD,
                "dim" => at |= render::A_DIM,
                "italics" => at |= render::A_ITALIC,
                "underscore" => at |= render::A_UNDER,
                "reverse" => at |= render::A_INV,
                "noreverse" => at &= !render::A_INV,
                p => {
                    if let Some(c) = p.strip_prefix("fg=").and_then(color) {
                        fg = c;
                    }
                }
            }
        }
        rest = &rest[i + j + 1..];
    }
    cur.push_str(rest);
    if !cur.is_empty() {
        out.push((cur, fg, at));
    }
    out
}

/// The tmux options that change something in keeptty. Programs may set any other one (it is
/// remembered); a person is told that it does nothing.
const OPTIONS: &[&str] = &[
    "pane-border-status", "pane-border-format", "pane-border-style", "pane-active-border-style", "window-style",
    "main-pane-width", "main-pane-height", "remain-on-exit", "repeat-time", "display-panes-time",
];

/// Option defaults, for `show-options` (programs ask for `prefix` and `mouse`).
fn default_option(name: &str) -> Option<String> {
    Some(
        match name {
            "prefix" => "C-b",
            "prefix2" => "None",
            "mouse" | "status" | "set-clipboard" | "allow-passthrough" | "extended-keys" | "focus-events"
            | "automatic-rename" | "allow-rename" | "detach-on-destroy" | "exit-empty" => "on",
            "base-index" | "pane-base-index" => "0",
            "escape-time" => "10",
            "default-terminal" => "xterm-256color",
            "remain-on-exit" | "pane-border-status" | "aggressive-resize" | "renumber-windows" | "set-titles"
            | "visual-bell" | "monitor-activity" | "synchronize-panes" | "destroy-unattached" => "off",
            "pane-border-format" => DEFAULT_BORDER_FORMAT,
            "main-pane-width" => "80",
            "main-pane-height" => "24",
            "mode-keys" | "status-keys" => "emacs",
            "display-time" => "750",
            "repeat-time" => "500",
            "display-panes-time" => "1000",
            "buffer-limit" => "50",
            "status-position" => "bottom",
            "window-style" | "window-active-style" | "pane-border-style" => "default",
            "pane-active-border-style" => "fg=green",
            "history-limit" => return Some(crate::pane::history_lines().to_string()),
            "default-shell" => return Some(shell::user_shell()),
            _ => return None,
        }
        .to_string(),
    )
}

fn host() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) } == 0 {
        let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        return String::from_utf8_lossy(&buf[..n]).to_string();
    }
    String::new()
}

/// Splits `a,b,c` at top-level commas (not inside `#{...}`).
fn split_top(s: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut depth = 0;
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' if chars.peek() == Some(&'{') => {
                depth += 1;
                cur.push(c);
                cur.push(chars.next().unwrap());
            }
            '#' if chars.peek() == Some(&',') && depth == 0 => {
                cur.push(',');
                chars.next();
            }
            '}' if depth > 0 => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    parts
}

fn truthy(s: &str) -> bool {
    !s.is_empty() && s != "0"
}

// ---------- the daemon side ----------

impl Server {
    /// The pane `$TMUX_PANE` names, or the most recently used session's active pane.
    fn current(&self, caller: Option<u32>) -> Option<Ctx> {
        if let Some(id) = caller {
            if let Some((si, wi)) = self.find_pane(id) {
                return Some(Ctx { si, wi, pane: id });
            }
        }
        let si = (0..self.sessions.len()).max_by_key(|&i| self.sessions[i].last_used)?;
        let wi = self.sessions[si].active;
        Some(Ctx { si, wi, pane: self.sessions[si].windows[wi].active })
    }

    fn ctx_window(&self, si: usize, wi: usize) -> Ctx {
        Ctx { si, wi, pane: self.sessions[si].windows[wi].active }
    }

    fn ctx_session(&self, si: usize) -> Ctx {
        self.ctx_window(si, self.sessions[si].active)
    }

    fn find_session(&self, name: &str) -> Option<usize> {
        if let Some(id) = name.strip_prefix('$').and_then(|n| n.parse::<u32>().ok()) {
            return self.sessions.iter().position(|s| s.id == id);
        }
        if let Some(i) = self.sessions.iter().position(|s| s.name == name) {
            return Some(i);
        }
        let m: Vec<usize> = (0..self.sessions.len()).filter(|&i| self.sessions[i].name.starts_with(name)).collect();
        if m.len() == 1 {
            Some(m[0])
        } else {
            None
        }
    }

    fn find_window(&self, si: usize, w: &str) -> Option<usize> {
        let s = &self.sessions[si];
        if w.is_empty() {
            return Some(s.active);
        }
        if let Some(id) = w.strip_prefix('@').and_then(|n| n.parse::<u32>().ok()) {
            return s.windows.iter().position(|x| x.id == id);
        }
        if let Ok(i) = w.parse::<usize>() {
            return (i < s.windows.len()).then_some(i);
        }
        match w {
            "{start}" | "^" => return Some(0),
            "{end}" | "$" => return Some(s.windows.len() - 1),
            "{next}" | "+" => return Some((s.active + 1) % s.windows.len()),
            "{previous}" | "-" => return Some((s.active + s.windows.len() - 1) % s.windows.len()),
            "{last}" | "!" => return s.last_window(),
            _ => {}
        }
        if let Some(n) = w.strip_prefix(['+', '-']).and_then(|n| n.parse::<usize>().ok()) {
            let len = s.windows.len();
            return Some(if w.starts_with('+') { s.active + n } else { s.active + len - n % len } % len);
        }
        s.windows.iter().position(|x| x.name.as_deref() == Some(w)).or_else(|| s.windows.iter().position(|x| self.window_name(x) == w))
    }

    fn find_pane_in(&self, si: usize, wi: usize, p: &str) -> Option<u32> {
        let w = &self.sessions[si].windows[wi];
        let leaves = w.layout.leaves();
        if p.is_empty() {
            return Some(w.active);
        }
        if let Some(id) = p.strip_prefix('%').and_then(|n| n.parse::<u32>().ok()) {
            return leaves.contains(&id).then_some(id);
        }
        if let Ok(i) = p.parse::<usize>() {
            return leaves.get(i).copied();
        }
        let i = leaves.iter().position(|&x| x == w.active).unwrap_or(0);
        match p {
            "{last}" | "!" => w.last_pane(),
            "{next}" | "+" => leaves.get((i + 1) % leaves.len()).copied(),
            "{previous}" | "-" => leaves.get((i + leaves.len() - 1) % leaves.len()).copied(),
            "{top}" | "{left}" | "{top-left}" => leaves.first().copied(),
            "{bottom}" | "{right}" | "{bottom-right}" => leaves.last().copied(),
            _ => None,
        }
    }

    /// Resolves a tmux target (`-t`/`-s`) the way tmux does, close enough for agents and
    /// scripts: `%pane`, `@window`, `$session`, `session:window.pane`, or a bare name or
    /// number.
    fn resolve(&self, t: Option<&str>, want: Want, cur: Option<Ctx>) -> Result<Ctx, String> {
        let t = t.unwrap_or("").trim();
        if t.is_empty() || t == "{current}" || t == "=" {
            return cur.ok_or_else(|| "no current target".to_string());
        }
        if t == "~" || t == "{marked}" {
            let pane = self.marked.filter(|id| self.panes.contains_key(id)).ok_or("no marked pane")?;
            let (si, wi) = self.find_pane(pane).ok_or("no marked pane")?;
            return Ok(Ctx { si, wi, pane });
        }
        let t = t.strip_prefix('=').unwrap_or(t);
        if let Some(id) = t.strip_prefix('%').and_then(|n| n.parse::<u32>().ok()) {
            let (si, wi) = self.find_pane(id).ok_or_else(|| format!("can't find pane: {t}"))?;
            return Ok(Ctx { si, wi, pane: id });
        }
        if let Some(id) = t.strip_prefix('@').and_then(|n| n.parse::<u32>().ok()) {
            for (si, s) in self.sessions.iter().enumerate() {
                if let Some(wi) = s.windows.iter().position(|w| w.id == id) {
                    return Ok(self.ctx_window(si, wi));
                }
            }
            return Err(format!("can't find window: {t}"));
        }
        if let Some((sp, rest)) = t.split_once(':') {
            let si = if sp.is_empty() {
                cur.map(|c| c.si).ok_or("no current session")?
            } else {
                self.find_session(sp).ok_or_else(|| format!("can't find session: {sp}"))?
            };
            let (wp, pp) = match rest.split_once('.') {
                Some((w, p)) => (w, Some(p)),
                None => (rest, None),
            };
            let wi = self.find_window(si, wp).ok_or_else(|| format!("can't find window: {wp}"))?;
            let pane = match pp {
                Some(p) => self.find_pane_in(si, wi, p).ok_or_else(|| format!("can't find pane: {p}"))?,
                None => self.sessions[si].windows[wi].active,
            };
            return Ok(Ctx { si, wi, pane });
        }
        if want != Want::Session {
            if let Some((wp, pp)) = t.split_once('.') {
                let c = cur.ok_or("no current session")?;
                let wi = self.find_window(c.si, wp).ok_or_else(|| format!("can't find window: {wp}"))?;
                let pane = self.find_pane_in(c.si, wi, pp).ok_or_else(|| format!("can't find pane: {pp}"))?;
                return Ok(Ctx { si: c.si, wi, pane });
            }
        }
        if want == Want::Session {
            return self.find_session(t).map(|si| self.ctx_session(si)).ok_or_else(|| format!("can't find session: {t}"));
        }
        if let Some(c) = cur {
            if want == Want::Pane {
                if let Some(pane) = self.find_pane_in(c.si, c.wi, t) {
                    return Ok(Ctx { pane, ..c });
                }
            }
            if let Some(wi) = self.find_window(c.si, t) {
                return Ok(self.ctx_window(c.si, wi));
            }
        }
        self.find_session(t).map(|si| self.ctx_session(si)).ok_or_else(|| format!("can't find {}: {t}", if want == Want::Pane { "pane" } else { "window" }))
    }

    /// The source of join-pane, swap-pane and swap-window: `-s`, else the marked pane,
    /// else the current one.
    fn source(&self, s: Option<&str>, want: Want, cur: Option<Ctx>) -> Result<Ctx, String> {
        match s {
            None if self.marked.is_some_and(|id| self.find_pane(id).is_some()) => self.resolve(Some("~"), want, cur),
            _ => self.resolve(s, want, cur),
        }
    }

    // ---------- formats ----------

    /// Expands a tmux format (`#{pane_id}`, `#{?pane_active,yes,no}`, `#S`, ...).
    /// Style markers (`#[fg=red]`) are kept for whoever draws the text.
    pub fn expand(&self, fmt: &str, c: Ctx) -> String {
        let mut out = String::new();
        let chars: Vec<char> = fmt.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            if ch != '#' || i + 1 >= chars.len() {
                out.push(ch);
                i += 1;
                continue;
            }
            let n = chars[i + 1];
            match n {
                '{' => {
                    let mut depth = 1;
                    let mut j = i + 2;
                    while j < chars.len() && depth > 0 {
                        if chars[j] == '{' && chars[j - 1] == '#' {
                            depth += 1;
                        } else if chars[j] == '}' {
                            depth -= 1;
                        }
                        j += 1;
                    }
                    let inner: String = chars[i + 2..j.saturating_sub(1).max(i + 2)].iter().collect();
                    out.push_str(&self.eval(&inner, c));
                    i = j;
                }
                '[' => {
                    let j = chars[i..].iter().position(|&x| x == ']').map(|k| i + k + 1).unwrap_or(chars.len());
                    out.extend(&chars[i..j]);
                    i = j;
                }
                '#' | ',' | '}' => {
                    out.push(n);
                    i += 2;
                }
                _ => {
                    let var = match n {
                        'S' => "session_name",
                        'I' => "window_index",
                        'W' => "window_name",
                        'P' => "pane_index",
                        'D' => "pane_id",
                        'T' => "pane_title",
                        'H' => "host",
                        'h' => "host_short",
                        'F' => "window_flags",
                        _ => "",
                    };
                    if var.is_empty() {
                        out.push(ch);
                        out.push(n);
                    } else {
                        out.push_str(&self.var(var, c));
                    }
                    i += 2;
                }
            }
        }
        out
    }

    fn eval(&self, inner: &str, c: Ctx) -> String {
        if let Some(rest) = inner.strip_prefix('?') {
            let parts = split_top(rest);
            let cond = parts.first().map(String::as_str).unwrap_or("");
            let v = if cond.contains("#{") { self.expand(cond, c) } else { self.var(cond, c) };
            let pick = if truthy(&v) { parts.get(1) } else { parts.get(2) };
            return pick.map(|p| self.expand(p, c)).unwrap_or_default();
        }
        for (op, f) in [
            ("==:", (|a: &str, b: &str| a == b) as fn(&str, &str) -> bool),
            ("!=:", |a, b| a != b),
            ("||:", |a, b| truthy(a) || truthy(b)),
            ("&&:", |a, b| truthy(a) && truthy(b)),
        ] {
            if let Some(rest) = inner.strip_prefix(op) {
                let p = split_top(rest);
                let side = |s: Option<&String>| {
                    let s = s.map(String::as_str).unwrap_or("");
                    if s.contains("#{") || op.starts_with('|') || op.starts_with('&') {
                        if s.contains("#{") { self.expand(s, c) } else { self.var(s, c) }
                    } else {
                        s.to_string()
                    }
                };
                return if f(&side(p.first()), &side(p.get(1))) { "1" } else { "0" }.into();
            }
        }
        if let Some(rest) = inner.strip_prefix('=') {
            if let Some((n, var)) = rest.split_once(':') {
                if let Ok(n) = n.parse::<i64>() {
                    let v: Vec<char> = self.var_or_format(var, c).chars().collect();
                    let k = (n.unsigned_abs() as usize).min(v.len());
                    return if n >= 0 { v[..k].iter().collect() } else { v[v.len() - k..].iter().collect() };
                }
            }
        }
        for (pre, f) in [
            ("b:", (|s: &str| s.rsplit('/').next().unwrap_or("").to_string()) as fn(&str) -> String),
            ("d:", |s| s.rsplit_once('/').map(|x| x.0.to_string()).unwrap_or_default()),
            ("t:", |s| s.to_string()),
            ("E:", |s| s.to_string()),
            ("T:", |s| s.to_string()),
            ("q:", |s| shell_quote(s)),
        ] {
            if let Some(var) = inner.strip_prefix(pre) {
                return f(&self.var_or_format(var, c));
            }
        }
        if let Some(lit) = inner.strip_prefix("l:") {
            return lit.to_string();
        }
        self.var(inner, c)
    }

    fn var_or_format(&self, s: &str, c: Ctx) -> String {
        if s.contains("#{") || s.contains('#') {
            self.expand(s, c)
        } else {
            self.var(s, c)
        }
    }

    /// One format variable. Unknown names are empty, as in tmux.
    fn var(&self, name: &str, c: Ctx) -> String {
        let Some(s) = self.sessions.get(c.si) else { return String::new() };
        let Some(w) = s.windows.get(c.wi) else { return String::new() };
        let p = self.panes.get(&c.pane);
        let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
        let rect = || Self::window_rects(w, area).into_iter().find(|r| r.0 == c.pane).map(|r| r.1).unwrap_or_default();
        let leaves = w.layout.leaves();
        let client = self.clients.values().find(|cl| cl.attached && cl.session == s.name);
        let b = |x: bool| if x { "1" } else { "0" }.to_string();
        match name {
            "session_name" => s.name.clone(),
            "session_id" => format!("${}", s.id),
            "session_windows" => s.windows.len().to_string(),
            "session_attached" => self.clients.values().filter(|cl| cl.attached && cl.session == s.name).count().to_string(),
            "session_created" | "session_activity" | "window_activity" | "start_time" => {
                (crate::persist::now_ms() / 1000 - self.started.elapsed().as_secs()).to_string()
            }
            "session_width" | "window_width" => s.cols.to_string(),
            "session_height" | "window_height" => s.rows.to_string(),
            "session_path" => p.map(|p| p.cwd.clone()).unwrap_or_default(),
            "window_id" => format!("@{}", w.id),
            "window_index" => c.wi.to_string(),
            "window_name" => self.window_name(w),
            "window_active" => b(c.wi == s.active),
            "window_panes" => leaves.len().to_string(),
            "window_zoomed_flag" => b(w.zoomed),
            "window_flags" => {
                let marked = self.marked.is_some_and(|id| w.layout.contains(id));
                let place = if c.wi == s.active { "*" } else if s.last_window() == Some(c.wi) { "-" } else { "" };
                format!("{place}{}{}{}", if w.bell { "!" } else { "" }, if marked { "M" } else { "" }, if w.zoomed { "Z" } else { "" })
            }
            "window_bell_flag" => b(w.bell),
            "window_last_flag" => b(s.last_window() == Some(c.wi)),
            "pane_last" => b(w.last_pane() == Some(c.pane)),
            "pane_marked" => b(self.marked == Some(c.pane)),
            "pane_marked_set" => b(self.marked.is_some()),
            "window_layout" | "window_visible_layout" => String::new(),
            "pane_id" => format!("%{}", c.pane),
            "pane_index" => leaves.iter().position(|&x| x == c.pane).unwrap_or(0).to_string(),
            "pane_active" => b(w.active == c.pane),
            "pane_title" => p.map(|p| p.label.clone().unwrap_or_else(|| p.title.clone())).unwrap_or_default(),
            "pane_current_command" => p
                .and_then(|p| p.fg.as_ref().map(|f| f.name.clone()))
                .unwrap_or_else(|| crate::procinfo::program_name(&shell::user_shell())),
            "pane_current_path" | "pane_path" => self.pane_cwd(c.pane),
            "pane_pid" => p.and_then(|p| p.shell_pid).map(|x| x.to_string()).unwrap_or_default(),
            "pane_width" => p.map(|p| p.cols.to_string()).unwrap_or_default(),
            "pane_height" => p.map(|p| p.rows.to_string()).unwrap_or_default(),
            "pane_left" => rect().x.to_string(),
            "pane_top" => rect().y.to_string(),
            "pane_right" => (rect().x + rect().w).saturating_sub(1).to_string(),
            "pane_bottom" => (rect().y + rect().h).saturating_sub(1).to_string(),
            "pane_at_left" => b(rect().x == 0),
            "pane_at_top" => b(rect().y <= 1),
            "pane_at_right" => b(rect().x + rect().w >= s.cols),
            "pane_at_bottom" => b(rect().y + rect().h >= s.rows.saturating_sub(1)),
            "pane_dead" => b(p.is_some_and(|p| !p.alive)),
            "pane_in_mode" => b(p.is_some_and(|p| p.scroll_mode)),
            "pane_mode" => if p.is_some_and(|p| p.scroll_mode) { "copy-mode".into() } else { String::new() },
            "pane_synchronized" | "pane_input_off" | "pane_pipe" => "0".into(),
            "pane_tty" => String::new(),
            "pane_start_command" => String::new(),
            "pane_format" | "window_format" | "session_format" => "1".into(),
            "history_size" => p.map(|p| p.term.grid().history_size().to_string()).unwrap_or_default(),
            "history_limit" => crate::pane::history_lines().to_string(),
            "cursor_x" => p.map(|p| p.term.grid().cursor.point.column.0.to_string()).unwrap_or_default(),
            "cursor_y" => p.map(|p| p.term.grid().cursor.point.line.0.max(0).to_string()).unwrap_or_default(),
            "alternate_on" => b(p.is_some_and(|p| p.term.mode().contains(TermMode::ALT_SCREEN))),
            "mouse_any_flag" => b(p.is_some_and(|p| p.term.mode().intersects(TermMode::MOUSE_MODE))),
            "client_termname" => "xterm-256color".into(),
            "client_termtype" | "client_tty" | "client_name" => String::new(),
            "client_control_mode" | "client_readonly" => "0".into(),
            "client_session" => client.map(|cl| cl.session.clone()).unwrap_or_default(),
            "client_width" => client.map(|cl| cl.cols.to_string()).unwrap_or_default(),
            "client_height" => client.map(|cl| cl.rows.to_string()).unwrap_or_default(),
            "socket_path" => self.p.sock.to_string_lossy().to_string(),
            "pid" => std::process::id().to_string(),
            "version" => VERSION.into(),
            "host" => host(),
            "host_short" => host().split('.').next().unwrap_or("").to_string(),
            // keeptty's own: what the pane's agent is doing.
            "keeptty_agent" => p.and_then(|p| p.agent.as_ref()).map(|a| a.kind.clone()).unwrap_or_default(),
            "keeptty_agent_state" => {
                p.and_then(|p| p.agent.as_ref()).and_then(|a| a.state).map(|s| s.label().to_string()).unwrap_or_default()
            }
            "keeptty_conversation" => p.and_then(|p| p.agent.as_ref()).and_then(|a| a.session_id.clone()).unwrap_or_default(),
            n if n.starts_with('@') => self.opts.get(n).or_else(|| w.opts.get(n)).cloned().unwrap_or_default(),
            _ => String::new(),
        }
    }

    // ---------- commands ----------

    /// Runs a tmux command line from the shim. `None` means the answer comes later.
    pub fn tmux(&mut self, cid: u32, v: &Value) -> Option<(i32, String, String)> {
        let args: Vec<String> = v["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let caller = v["pane"].as_str().and_then(crate::server::pane_ref).filter(|id| self.panes.contains_key(id));
        let env = v["env"]
            .as_object()
            .map(|o| o.iter().filter_map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string()))).collect())
            .unwrap_or_default();
        let req = Req {
            cid,
            caller,
            cwd: v["cwd"].as_str().map(String::from).unwrap_or_else(shell::home),
            stdin: v["stdin"].as_str().map(String::from),
            env,
            person: false,
        };
        eprintln!(
            "[{}] tmux from {}: {}",
            crate::persist::now_ms(),
            caller.map(|c| format!("%{c}")).unwrap_or_else(|| "outside".into()),
            args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
        );
        let mut out = String::new();
        for cmd in split_commands(&args) {
            let r = self.tmux_one(&req, &cmd);
            self.note_focus();
            match r {
                Ok(Reply::Out(s)) => out.push_str(&s),
                Ok(Reply::Defer) => return None,
                Err(e) => {
                    eprintln!("[{}] tmux error: {e}", crate::persist::now_ms());
                    return Some((1, out, e));
                }
            }
        }
        self.dirty_render = true;
        Some((0, out, String::new()))
    }

    /// The pane a target means for the person at window `cid`.
    pub fn place(&self, cid: u32, target: Option<&str>) -> Result<Ctx, String> {
        self.resolve(target, Want::Pane, self.current(self.active_pane(cid)))
    }

    /// Runs one tmux command for the person at window `cid`; returns what it prints.
    pub fn tmux_for(&mut self, cid: u32, cmd: &[String]) -> Result<String, String> {
        let caller = self.active_pane(cid);
        let cwd = caller.map(|p| self.pane_cwd(p)).unwrap_or_else(shell::home);
        let req = Req { cid, caller, cwd, stdin: None, env: vec![], person: true };
        match self.tmux_one(&req, cmd)? {
            Reply::Out(s) => Ok(s),
            Reply::Defer => Ok(String::new()),
        }
    }

    fn tmux_one(&mut self, req: &Req, cmd: &[String]) -> R {
        let name = cmd[0].as_str();
        if UNSUPPORTED.contains(&name) {
            return Err(format!("keeptty doesn't support `{name}` yet"));
        }
        let Some(&(mut canon, _, bools, vals)) = lookup(name) else { return Err(format!("unknown command: {name}")) };
        let mut a = Args::parse(&cmd[1..], bools, vals)?;
        if canon == "next-layout" || canon == "previous-layout" {
            a.flags.insert(if canon == "next-layout" { 'n' } else { 'p' });
            canon = "select-layout";
        }
        let cur = self.current(req.caller);
        let out = |s: String| Ok(Reply::Out(s));
        match canon {
            "kill-server" if req.person => {
                self.quit = true;
                self.forget_on_quit = true;
                out(String::new())
            }
            "source-file" | "bind-key" | "unbind-key" | "set-hook" if req.person => {
                Err(format!("keeptty keeps your keys and settings in one file: {} C opens it", crate::config::prefix_name()))
            }
            "wait-for" if req.person && !a.has('S') => Err("wait-for is for scripts".into()),
            "refresh-client" if req.person => {
                if let Some(c) = self.clients.get_mut(&req.cid) {
                    c.prev = None;
                }
                out(String::new())
            }
            "list-keys" => out(crate::binds::list(a.has('N'))),
            "kill-server" => Err("keeptty: the tmux shim won't stop the keeptty server; run `keeptty kill-server` yourself".into()),
            "start-server" | "source-file" | "bind-key" | "unbind-key" | "set-hook" | "refresh-client" => out(String::new()),
            "has-session" => self.resolve(a.val('t'), Want::Session, cur).map(|_| Reply::Out(String::new())),
            "display-message" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if a.has('a') {
                    let names = [
                        "session_name", "session_id", "window_id", "window_index", "window_name", "pane_id", "pane_index",
                        "pane_title", "pane_current_command", "pane_current_path", "pane_width", "pane_height", "pane_pid",
                        "socket_path", "version", "keeptty_agent", "keeptty_agent_state",
                    ];
                    return out(names.iter().map(|n| format!("{n}={}\n", self.var(n, t))).collect());
                }
                let msg = a.val('F').map(String::from).unwrap_or_else(|| {
                    if a.pos.is_empty() {
                        let now = crate::server::local_time(crate::persist::now_ms(), "%H:%M %d-%b-%y");
                        format!("[#{{session_name}}] #{{window_index}}:#{{window_name}}, current pane #{{pane_index}} - ({now})")
                    } else {
                        a.pos.join(" ")
                    }
                });
                let text = if a.has('l') { msg } else { self.expand(&msg, t) };
                if a.has('p') {
                    return out(format!("{text}\n"));
                }
                let sname = self.sessions[t.si].name.clone();
                for c in self.clients.values_mut().filter(|c| if req.person { c.id == req.cid } else { c.attached && c.session == sname }) {
                    c.flash(text.clone());
                }
                out(String::new())
            }
            "list-sessions" => {
                let fmt = a.val('F').unwrap_or("#{session_name}: #{session_windows} windows#{?session_attached, (attached),}");
                let mut s = String::new();
                for si in 0..self.sessions.len() {
                    let c = self.ctx_session(si);
                    if a.val('f').is_none_or(|f| truthy(&self.expand(f, c))) {
                        s += &format!("{}\n", self.expand(fmt, c));
                    }
                }
                out(s)
            }
            "list-windows" => {
                let fmt = a.val('F').unwrap_or(if a.has('a') {
                    "#{session_name}:#{window_index}: #{window_name}#{window_flags} (#{window_panes} panes) #{window_id}"
                } else {
                    "#{window_index}: #{window_name}#{window_flags} (#{window_panes} panes) [#{window_width}x#{window_height}] #{window_id}#{?window_active, (active),}"
                });
                let sis: Vec<usize> = if a.has('a') { (0..self.sessions.len()).collect() } else { vec![self.resolve(a.val('t'), Want::Session, cur)?.si] };
                let mut s = String::new();
                for si in sis {
                    for wi in 0..self.sessions[si].windows.len() {
                        let c = self.ctx_window(si, wi);
                        if a.val('f').is_none_or(|f| truthy(&self.expand(f, c))) {
                            s += &format!("{}\n", self.expand(fmt, c));
                        }
                    }
                }
                out(s)
            }
            "list-panes" => {
                let fmt = a.val('F').unwrap_or(if a.has('a') {
                    "#{session_name}:#{window_index}.#{pane_index}: [#{pane_width}x#{pane_height}] [history #{history_size}/#{history_limit}] #{pane_id}#{?pane_active, (active),}"
                } else {
                    "#{pane_index}: [#{pane_width}x#{pane_height}] [history #{history_size}/#{history_limit}] #{pane_id}#{?pane_active, (active),}"
                });
                let mut wins = vec![];
                if a.has('a') {
                    for si in 0..self.sessions.len() {
                        wins.extend((0..self.sessions[si].windows.len()).map(|wi| (si, wi)));
                    }
                } else if a.has('s') {
                    let si = self.resolve(a.val('t'), Want::Session, cur)?.si;
                    wins.extend((0..self.sessions[si].windows.len()).map(|wi| (si, wi)));
                } else {
                    let t = self.resolve(a.val('t'), Want::Window, cur)?;
                    wins.push((t.si, t.wi));
                }
                let mut s = String::new();
                for (si, wi) in wins {
                    for pane in self.sessions[si].windows[wi].layout.leaves() {
                        let c = Ctx { si, wi, pane };
                        if a.val('f').is_none_or(|f| truthy(&self.expand(f, c))) {
                            s += &format!("{}\n", self.expand(fmt, c));
                        }
                    }
                }
                out(s)
            }
            "list-clients" => {
                let fmt = a.val('F').unwrap_or("client-#{client_session}: #{session_name} [#{client_width}x#{client_height} xterm-256color]");
                let mut s = String::new();
                let names: Vec<String> = self.clients.values().filter(|c| c.attached).map(|c| c.session.clone()).collect();
                for n in names {
                    if let Some(si) = self.sessions.iter().position(|x| x.name == n) {
                        s += &format!("{}\n", self.expand(fmt, self.ctx_session(si)));
                    }
                }
                out(s)
            }
            "split-window" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                let dir = if a.has('h') { Dir::H } else { Dir::V };
                let s = &self.sessions[t.si];
                let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                let base = if a.has('f') {
                    if dir == Dir::H { area.w } else { area.h }
                } else {
                    let mut v = vec![];
                    s.windows[t.wi].layout.rects(area, &mut v);
                    let r = v.iter().find(|r| r.0 == t.pane).map(|r| r.1).unwrap_or(area);
                    if dir == Dir::H { r.w } else { r.h }
                };
                let share = match (a.val('l'), a.val('p')) {
                    (Some(l), _) => size_of(l, base).map(|n| n as f32 / base.saturating_sub(1).max(1) as f32),
                    (None, Some(p)) => p.parse::<f32>().ok().map(|p| p / 100.0),
                    _ => None,
                }
                .unwrap_or(0.5);
                let cwd = a.val('c').map(String::from).unwrap_or_else(|| self.pane_cwd(t.pane));
                self.pending_env = a.all('e').iter().filter_map(|e| e.split_once('=').map(|(k, v)| (k.into(), v.into()))).collect();
                let id = self.split_pane(t, dir, a.has('b'), a.has('f'), share, cwd, command_line(&a.pos), !a.has('d')).map_err(|e| e.to_string())?;
                self.print_new(&a, id, "#{session_name}:#{window_index}.#{pane_index}")
            }
            "new-window" => {
                let si = self.resolve(a.val('t'), Want::Session, cur)?.si;
                let cwd = a.val('c').map(String::from).unwrap_or_else(|| cur.map(|c| self.pane_cwd(c.pane)).unwrap_or_else(|| req.cwd.clone()));
                let was = self.sessions[si].active;
                self.pending_env = a.all('e').iter().filter_map(|e| e.split_once('=').map(|(k, v)| (k.into(), v.into()))).collect();
                let id = self.new_window(si, &cwd, self.pane_command(&a.pos)).map_err(|e| e.to_string())?;
                let s = &mut self.sessions[si];
                if let Some(n) = a.val('n') {
                    s.windows.last_mut().unwrap().name = Some(n.to_string());
                }
                if a.has('d') {
                    s.active = was;
                }
                if a.has('a') {
                    let s = &mut self.sessions[si];
                    let (last, at) = (s.windows.len() - 1, was + 1);
                    let w = s.windows.remove(last);
                    s.windows.insert(at, w);
                    if s.active == last {
                        s.active = at;
                    }
                }
                self.dirty_state = true;
                self.print_new(&a, id, "#{session_name}:#{window_index}.#{pane_index}")
            }
            "new-session" => {
                let name = a.val('s').map(String::from).unwrap_or_else(|| self.free_session_name());
                if name.contains(':') || name.contains('.') {
                    return Err(format!("invalid session: {name}"));
                }
                if let Some(si) = self.sessions.iter().position(|s| s.name == name) {
                    if !a.has('A') {
                        return Err(format!("duplicate session: {name}"));
                    }
                    if !a.has('d') {
                        self.switch_clients(req, cur, self.ctx_session(si))?;
                    }
                    return out(String::new());
                }
                let (cols, rows) = match cur {
                    Some(c) => (self.sessions[c.si].cols, self.sessions[c.si].rows),
                    None => (80, 23),
                };
                let cols = a.val('x').and_then(|x| x.parse().ok()).unwrap_or(cols).clamp(10, 1000);
                let rows = a.val('y').and_then(|y| y.parse().ok()).unwrap_or(rows).clamp(3, 1000);
                let cwd = a.val('c').map(String::from).unwrap_or_else(|| req.cwd.clone());
                let mut env: Vec<(String, String)> = req.env.clone();
                env.extend(a.all('e').iter().filter_map(|e| e.split_once('=').map(|(k, v)| (k.into(), v.into()))));
                self.pending_env = env;
                // A session made from a keyless pane (`claude --worktree --tmux`) is keyless too.
                if let Some(from) = req.caller {
                    self.inherit_keyless(from);
                }
                let id = self.new_session(&name, &cwd, cols, rows, self.pane_command(&a.pos)).map_err(|e| e.to_string())?;
                let si = self.sessions.len() - 1;
                if let Some(n) = a.val('n') {
                    self.sessions[si].windows[0].name = Some(n.to_string());
                }
                self.dirty_state = true;
                if !a.has('d') {
                    self.switch_clients(req, cur, self.ctx_session(si))?;
                }
                let _ = id;
                let c = self.ctx_session(si);
                if a.has('P') {
                    return out(format!("{}\n", self.expand(a.val('F').unwrap_or("#{session_name}:"), c)));
                }
                out(String::new())
            }
            "attach-session" | "switch-client" => {
                let t = if canon == "switch-client" && (a.has('n') || a.has('p') || a.has('l')) {
                    let c = cur.ok_or("no current client")?;
                    let n = self.sessions.len();
                    if n < 2 {
                        return Err("this is the only session".into());
                    }
                    let si = if a.has('l') {
                        let me = self.clients.values().find(|cl| cl.id == req.cid && req.person).or_else(|| self.clients.values().find(|cl| cl.attached && cl.session == self.sessions[c.si].name));
                        let now = self.sessions[c.si].id;
                        let before = me.map(|cl| cl.recent.as_slice()).unwrap_or(&[]).iter().filter(|&&id| id != now);
                        before.filter_map(|id| self.sessions.iter().position(|s| s.id == *id)).next().ok_or("no last session")?
                    } else {
                        // tmux goes through the sessions by name.
                        let mut order: Vec<usize> = (0..n).collect();
                        order.sort_by(|&x, &y| self.sessions[x].name.cmp(&self.sessions[y].name));
                        let i = order.iter().position(|&x| x == c.si).unwrap_or(0);
                        order[if a.has('p') { (i + n - 1) % n } else { (i + 1) % n }]
                    };
                    self.ctx_session(si)
                } else {
                    let t = self.resolve(a.val('t'), Want::Session, cur)?;
                    // A window or pane in the target picks it too.
                    if a.val('t').is_some_and(|x| x.contains(':') || x.starts_with('%') || x.starts_with('@')) {
                        self.focus_pane(t.pane);
                    }
                    t
                };
                self.switch_clients(req, cur, t)?;
                out(String::new())
            }
            "detach-client" if req.person => {
                let others = a.has('a');
                let ids: Vec<u32> = self.clients.values().filter(|c| c.attached && (c.id == req.cid) != others).map(|c| c.id).collect();
                for id in ids {
                    self.detach(id, "detached");
                }
                out(String::new())
            }
            "detach-client" => {
                let name = cur.map(|c| self.sessions[c.si].name.clone());
                let ids: Vec<u32> =
                    self.clients.values().filter(|c| c.attached && (a.has('a') || Some(&c.session) == name.as_ref())).map(|c| c.id).collect();
                for id in ids {
                    self.detach(id, "detached");
                }
                out(String::new())
            }
            "send-keys" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if a.has('X') || a.has('R') && a.pos.is_empty() {
                    return out(String::new());
                }
                let mut bytes = Vec::new();
                for k in &a.pos {
                    if a.has('H') {
                        bytes.push(u8::from_str_radix(k.trim_start_matches("0x"), 16).map_err(|_| format!("invalid key: {k}"))?);
                    } else if a.has('l') {
                        bytes.extend_from_slice(k.as_bytes());
                    } else {
                        bytes.extend(key(k).unwrap_or_else(|| k.as_bytes().to_vec()));
                    }
                }
                let n = a.val('N').and_then(|n| n.parse::<usize>().ok()).unwrap_or(1).clamp(1, 1000);
                let bytes = bytes.repeat(n);
                let p = self.panes.get_mut(&t.pane).ok_or("pane is gone")?;
                if let Some(ag) = p.agent.as_mut() {
                    ag.seen = true;
                }
                p.undo.keys(&bytes);
                // A pane made a moment ago may not have its prompt yet; type once it does.
                if !p.settled || p.pending_input.is_some() || !p.pending_keys.is_empty() {
                    p.pending_keys.extend_from_slice(&bytes);
                } else {
                    p.write(&bytes);
                }
                out(String::new())
            }
            "select-pane" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if let Some(title) = a.val('T') {
                    let title = self.expand(title, t);
                    self.panes.get_mut(&t.pane).ok_or("pane is gone")?.label = Some(title);
                    self.dirty_state = true;
                    return out(String::new());
                }
                if let Some(style) = a.val('P') {
                    let p = self.panes.get_mut(&t.pane).ok_or("pane is gone")?;
                    p.opts.insert("window-style".into(), style.to_string());
                    self.dirty_state = true;
                    return out(String::new());
                }
                if a.has('d') || a.has('e') {
                    return out(String::new());
                }
                if a.has('m') || a.has('M') {
                    // Marking the marked pane again takes the mark off.
                    self.marked = (a.has('m') && self.marked != Some(t.pane)).then_some(t.pane);
                    return out(String::new());
                }
                let mut target = t.pane;
                for (f, dx, dy) in [('L', -1, 0), ('R', 1, 0), ('U', 0, -1), ('D', 0, 1)] {
                    if a.has(f) {
                        let s = &self.sessions[t.si];
                        let w = &s.windows[t.wi];
                        let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                        let mut rects = vec![];
                        w.layout.rects(area, &mut rects);
                        target = neighbor(&rects, t.pane, dx, dy, area, &w.recent).unwrap_or(t.pane);
                    }
                }
                if a.has('l') {
                    target = self.last_pane_of(t)?;
                }
                self.focus_pane(target);
                out(String::new())
            }
            "last-pane" => {
                let t = self.resolve(a.val('t'), Want::Window, cur)?;
                self.focus_pane(self.last_pane_of(t)?);
                out(String::new())
            }
            "select-window" | "next-window" | "previous-window" | "last-window" => {
                let mut t = self.resolve(a.val('t'), if canon == "select-window" { Want::Window } else { Want::Session }, cur)?;
                let s = &self.sessions[t.si];
                let n = s.windows.len();
                let step = if canon == "next-window" || a.has('n') {
                    1
                } else if canon == "previous-window" || a.has('p') {
                    n - 1
                } else {
                    0
                };
                if step > 0 && a.has('a') {
                    let alert = (1..n).map(|i| (s.active + i * step) % n).find(|&i| self.alert(&s.windows[i]));
                    t.wi = alert.ok_or("no other window is waiting for you")?;
                } else if step > 0 {
                    t.wi = (s.active + step) % n;
                } else if canon == "last-window" || a.has('l') {
                    t.wi = s.last_window().ok_or("no last window")?;
                }
                self.sessions[t.si].active = t.wi;
                self.relayout(t.si);
                self.mark_visible_seen();
                out(String::new())
            }
            "select-layout" => {
                let t = self.resolve(a.val('t'), Want::Window, cur)?;
                let s = &self.sessions[t.si];
                let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                let w = &s.windows[t.wi];
                let ids = w.layout.leaves();
                let names = ["even-horizontal", "even-vertical", "main-horizontal", "main-vertical", "tiled"];
                let name = if a.has('n') || a.has('p') {
                    let last = w.opts.get("@keeptty-layout").and_then(|l| names.iter().position(|n| n == l)).unwrap_or(4);
                    names[if a.has('n') { (last + 1) % 5 } else { (last + 4) % 5 }].to_string()
                } else {
                    a.pos.first().cloned().unwrap_or_else(|| "tiled".into())
                };
                let main = |opt: &str, total: u16| {
                    w.opts.get(opt).or_else(|| self.opts.get(opt)).and_then(|v| size_of(v, total))
                };
                let layout = if a.has('E') {
                    let mut l = w.layout.clone();
                    l.spread_around(area, t.pane);
                    Some(l)
                } else {
                    let m = if name.contains("vertical") { main("main-pane-width", area.w) } else { main("main-pane-height", area.h) };
                    Node::preset(&name, &ids, area, m)
                };
                // A layout string (from list-windows) or an unknown name: leave it as is.
                if let Some(l) = layout {
                    let w = &mut self.sessions[t.si].windows[t.wi];
                    w.layout = l;
                    w.zoomed = false;
                    if !a.has('E') && names.contains(&name.as_str()) {
                        w.opts.insert("@keeptty-layout".into(), name);
                    }
                    self.relayout(t.si);
                    self.dirty_state = true;
                }
                out(String::new())
            }
            "resize-pane" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                let (cols, rows) = (self.sessions[t.si].cols, self.sessions[t.si].rows);
                let area = Rect { x: 0, y: 0, w: cols, h: rows };
                let w = &mut self.sessions[t.si].windows[t.wi];
                if a.has('Z') {
                    w.zoomed = !(w.zoomed && w.active == t.pane) && w.layout.leaves().len() > 1;
                    w.active = t.pane;
                    self.relayout(t.si);
                    self.dirty_state = true;
                    return out(String::new());
                }
                w.zoomed = false;
                if let Some(x) = a.val('x').and_then(|x| size_of(x, cols)) {
                    w.layout.resize(area, t.pane, Dir::H, x);
                }
                if let Some(y) = a.val('y').and_then(|y| size_of(y, rows)) {
                    w.layout.resize(area, t.pane, Dir::V, y);
                }
                let n: i32 = a.pos.first().and_then(|n| n.parse().ok()).unwrap_or(1);
                for (f, dir, sign) in [('L', Dir::H, -1), ('R', Dir::H, 1), ('U', Dir::V, -1), ('D', Dir::V, 1)] {
                    if a.has(f) {
                        w.layout.resize_by(area, t.pane, dir, sign * n);
                    }
                }
                self.relayout(t.si);
                self.dirty_state = true;
                out(String::new())
            }
            "kill-pane" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                let ids: Vec<u32> = if a.has('a') {
                    self.sessions[t.si].windows[t.wi].layout.leaves().into_iter().filter(|&x| x != t.pane).collect()
                } else {
                    vec![t.pane]
                };
                for id in ids {
                    self.close_pane(id);
                }
                out(String::new())
            }
            "kill-window" | "kill-session" => {
                let t = self.resolve(a.val('t'), if canon == "kill-window" { Want::Window } else { Want::Session }, cur)?;
                let mut ids = vec![];
                let s = &self.sessions[t.si];
                for (wi, w) in s.windows.iter().enumerate() {
                    let pick = if canon == "kill-window" { (wi == t.wi) != a.has('a') } else { true };
                    if pick {
                        ids.extend(w.layout.leaves());
                    }
                }
                if canon == "kill-session" && a.has('a') {
                    ids.clear();
                    for (si, s) in self.sessions.iter().enumerate() {
                        if si != t.si {
                            ids.extend(s.windows.iter().flat_map(|w| w.layout.leaves()));
                        }
                    }
                }
                for id in ids {
                    self.close_pane(id);
                }
                out(String::new())
            }
            "break-pane" => {
                let src = self.resolve(a.val('s'), Want::Pane, cur)?;
                let dst_si = match a.val('t') {
                    Some(t) => self.resolve(Some(t), Want::Session, cur)?.si,
                    None => src.si,
                };
                if self.sessions[src.si].windows[src.wi].layout.leaves().len() == 1 {
                    // Already a window of its own: at most it moves to another session.
                    if let Some(n) = a.val('n') {
                        self.sessions[src.si].windows[src.wi].name = Some(n.to_string());
                    }
                    if dst_si != src.si {
                        self.move_window(src, dst_si, None, !a.has('d'));
                    }
                    return self.print_new(&a, src.pane, "#{session_name}:#{window_index}.#{pane_index}");
                }
                let dst_name = self.sessions[dst_si].name.clone();
                self.unlink_pane(src.pane);
                let si = self.sessions.iter().position(|s| s.name == dst_name).ok_or("the target session closed")?;
                let wid = self.next_window;
                self.next_window += 1;
                let mut w = Window::new(wid, src.pane);
                w.name = a.val('n').map(String::from);
                let s = &mut self.sessions[si];
                s.windows.push(w);
                if !a.has('d') {
                    s.active = s.windows.len() - 1;
                }
                self.relayout(si);
                self.dirty_state = true;
                self.print_new(&a, src.pane, "#{session_name}:#{window_index}.#{pane_index}")
            }
            "rotate-window" => {
                let t = self.resolve(a.val('t'), Want::Window, cur)?;
                let w = &mut self.sessions[t.si].windows[t.wi];
                let mut ids = w.layout.leaves();
                let at = ids.iter().position(|&x| x == w.active).unwrap_or(0);
                if a.has('D') {
                    ids.rotate_right(1);
                } else {
                    ids.rotate_left(1);
                }
                w.layout.set_leaves(&mut ids.iter().copied());
                w.zoomed &= a.has('Z');
                self.focus_pane_in(t.si, t.wi, ids[at]);
                self.dirty_state = true;
                out(String::new())
            }
            "move-window" => {
                if a.has('r') {
                    return out(String::new()); // keeptty's window numbers never have gaps
                }
                let src = self.resolve(a.val('s'), Want::Window, cur)?;
                let (si, at) = self.window_slot(a.val('t'), cur.or(Some(src)).unwrap())?;
                let at = at.map(|i| i + usize::from(a.has('a')));
                self.move_window(src, si, at, !a.has('d'));
                out(String::new())
            }
            "swap-window" => {
                let src = self.source(a.val('s'), Want::Window, cur)?;
                let dst = self.resolve(a.val('t'), Want::Window, cur)?;
                if src.si == dst.si {
                    self.sessions[src.si].windows.swap(src.wi, dst.wi);
                } else {
                    let (lo, hi) = if src.si < dst.si { (src, dst) } else { (dst, src) };
                    let (left, right) = self.sessions.split_at_mut(hi.si);
                    std::mem::swap(&mut left[lo.si].windows[lo.wi], &mut right[0].windows[hi.wi]);
                }
                // Like tmux: you keep looking at the same number, unless `-d` says to follow.
                if a.has('d') {
                    self.sessions[dst.si].active = dst.wi;
                    if src.si != dst.si {
                        self.sessions[src.si].active = src.wi;
                    }
                }
                self.relayout(src.si);
                self.relayout(dst.si);
                self.dirty_state = true;
                out(String::new())
            }
            "respawn-pane" | "respawn-window" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if !a.has('k') && self.panes.get(&t.pane).is_some_and(|p| p.fg.is_some()) {
                    return Err(format!("%{} still runs something; -k stops it", t.pane));
                }
                if canon == "respawn-window" {
                    let others = self.sessions[t.si].windows[t.wi].layout.leaves();
                    for id in others.into_iter().filter(|&x| x != t.pane) {
                        self.close_pane(id);
                    }
                }
                self.respawn(t.pane)?;
                if let Some(p) = self.panes.get_mut(&t.pane) {
                    if let Some(dir) = a.val('c') {
                        p.pending_input = Some(format!("cd {}", shell_quote(dir)));
                    }
                }
                if let Some(cmd) = self.pane_command(&a.pos) {
                    if let Some(p) = self.panes.get_mut(&t.pane) {
                        p.pending_input = Some(match p.pending_input.take() {
                            Some(cd) => format!("{cd} && {cmd}"),
                            None => cmd,
                        });
                    }
                }
                out(String::new())
            }
            "join-pane" | "move-pane" => {
                let src = self.source(a.val('s'), Want::Pane, cur)?;
                let dst = self.resolve(a.val('t'), Want::Pane, cur)?;
                if src.pane == dst.pane {
                    return Err("source and target panes must be different".into());
                }
                let dir = if a.has('h') { Dir::H } else { Dir::V };
                let s = &self.sessions[dst.si];
                let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                let mut v = vec![];
                s.windows[dst.wi].layout.rects(area, &mut v);
                let r = v.iter().find(|r| r.0 == dst.pane).map(|r| r.1).unwrap_or(area);
                let base = if a.has('f') { if dir == Dir::H { area.w } else { area.h } } else if dir == Dir::H { r.w } else { r.h };
                let share = match (a.val('l'), a.val('p')) {
                    (Some(l), _) => size_of(l, base).map(|n| n as f32 / base.saturating_sub(1).max(1) as f32),
                    (None, Some(p)) => p.parse::<f32>().ok().map(|p| p / 100.0),
                    _ => None,
                }
                .unwrap_or(0.5);
                self.unlink_pane(src.pane);
                let (si, wi) = self.find_pane(dst.pane).ok_or("the target pane closed")?;
                let w = &mut self.sessions[si].windows[wi];
                if a.has('f') {
                    w.layout.split_root(dir, src.pane, a.has('b'), share);
                } else {
                    w.layout.split_with(dst.pane, dir, src.pane, a.has('b'), share);
                }
                w.zoomed = false;
                if !a.has('d') {
                    w.active = src.pane;
                    self.sessions[si].active = wi;
                }
                self.relayout(si);
                self.dirty_state = true;
                out(String::new())
            }
            "swap-pane" => {
                let dst = self.resolve(a.val('t'), Want::Pane, cur)?;
                let src = if a.has('U') || a.has('D') {
                    let leaves = self.sessions[dst.si].windows[dst.wi].layout.leaves();
                    let i = leaves.iter().position(|&x| x == dst.pane).unwrap_or(0);
                    let j = if a.has('U') { (i + leaves.len() - 1) % leaves.len() } else { (i + 1) % leaves.len() };
                    Ctx { pane: leaves[j], ..dst }
                } else {
                    self.source(a.val('s'), Want::Pane, cur)?
                };
                if src.pane == dst.pane {
                    return out(String::new());
                }
                let same = (src.si, src.wi) == (dst.si, dst.wi);
                // Within a window the target pane is active afterwards, wherever it now is.
                // Between windows each one shows the pane it got; with `-d`, only a window
                // that lost its active pane does.
                for (t, got) in [(src, dst.pane), (dst, src.pane)] {
                    let w = &mut self.sessions[t.si].windows[t.wi];
                    w.layout.swap_ids(src.pane, dst.pane);
                    w.zoomed &= a.has('Z');
                    if same {
                        if !a.has('d') {
                            w.active = dst.pane;
                        }
                        break;
                    }
                    if !a.has('d') || w.active == t.pane {
                        w.active = got;
                    }
                }
                self.relayout(src.si);
                self.relayout(dst.si);
                self.dirty_state = true;
                out(String::new())
            }
            "rename-window" => {
                let t = self.resolve(a.val('t'), Want::Window, cur)?;
                // An empty name goes back to the automatic one.
                let name = a.pos.first().map(|n| self.expand(n, t)).filter(|n| !n.is_empty());
                self.sessions[t.si].windows[t.wi].name = name;
                self.dirty_state = true;
                out(String::new())
            }
            "rename-session" => {
                let t = self.resolve(a.val('t'), Want::Session, cur)?;
                let new = a.pos.first().map(|n| self.expand(n, t).replace([':', '.'], "_")).filter(|n| !n.is_empty()).ok_or("rename-session needs a name")?;
                if self.sessions.iter().enumerate().any(|(i, s)| s.name == new && i != t.si) {
                    return Err(format!("duplicate session: {new}"));
                }
                let old = std::mem::replace(&mut self.sessions[t.si].name, new.clone());
                for c in self.clients.values_mut().filter(|c| c.session == old) {
                    c.session = new.clone();
                }
                self.dirty_state = true;
                out(String::new())
            }
            "set-option" | "set-window-option" => self.set_option(&a, canon == "set-window-option", cur, req.person),
            "show-options" | "show-window-options" => self.show_options(&a, canon == "show-window-options", cur),
            "set-environment" => {
                let k = a.pos.first().cloned().ok_or("set-environment needs a name")?;
                if a.has('u') || a.has('r') {
                    self.env.remove(&k);
                } else {
                    self.env.insert(k, a.pos.get(1).cloned().unwrap_or_default());
                }
                out(String::new())
            }
            "show-environment" => {
                let s: String = match a.pos.first() {
                    Some(k) => match self.env.get(k) {
                        Some(v) => format!("{k}={v}\n"),
                        None => return Err(format!("unknown variable: {k}")),
                    },
                    None => self.env.iter().map(|(k, v)| format!("{k}={v}\n")).collect(),
                };
                out(s)
            }
            "capture-pane" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                let p = self.panes.get(&t.pane).ok_or("pane is gone")?;
                let n = match a.val('S') {
                    Some("-") => usize::MAX,
                    Some(s) => match s.parse::<i64>() {
                        Ok(k) if k < 0 => p.rows as usize + k.unsigned_abs() as usize,
                        _ => p.rows as usize,
                    },
                    None => p.rows as usize,
                };
                let text = p.capture(n);
                if a.has('p') {
                    return out(format!("{text}\n"));
                }
                self.add_buffer(a.val('b'), text);
                out(String::new())
            }
            "clear-history" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if let Some(p) = self.panes.get_mut(&t.pane) {
                    p.term.grid_mut().clear_history();
                }
                out(String::new())
            }
            "copy-mode" => {
                let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                if let Some(p) = self.panes.get_mut(&t.pane) {
                    p.scroll_mode = !a.has('q');
                    if a.has('u') {
                        let page = p.rows as i32 - 2;
                        p.scroll(page);
                    }
                }
                out(String::new())
            }
            "load-buffer" => {
                let path = a.pos.first().ok_or("load-buffer needs a path or -")?;
                let data = if path == "-" {
                    req.stdin.clone().unwrap_or_default()
                } else {
                    let full = if path.starts_with('/') { path.clone() } else { format!("{}/{path}", req.cwd) };
                    std::fs::read_to_string(&full).map_err(|e| format!("{path}: {e}"))?
                };
                if a.has('w') {
                    copy_to_clipboard(&self.clients, &data);
                }
                self.add_buffer(a.val('b'), data);
                out(String::new())
            }
            "set-buffer" => {
                let data = a.pos.first().cloned().unwrap_or_default();
                if let Some(new) = a.val('n') {
                    let old = a.val('b').map(String::from).or_else(|| self.buffers.first().map(|b| b.0.clone())).ok_or("no buffer")?;
                    let b = self.buffers.iter_mut().find(|b| b.0 == old).ok_or_else(|| format!("unknown buffer: {old}"))?;
                    b.0 = new.to_string();
                    return out(String::new());
                }
                let data = if a.has('a') {
                    let prev = a.val('b').and_then(|n| self.buffers.iter().find(|b| b.0 == n)).or(self.buffers.first()).map(|b| b.1.clone());
                    prev.unwrap_or_default() + &data
                } else {
                    data
                };
                if a.has('w') {
                    copy_to_clipboard(&self.clients, &data);
                }
                self.add_buffer(a.val('b'), data);
                out(String::new())
            }
            "show-buffer" | "save-buffer" | "delete-buffer" | "paste-buffer" => {
                let i = match a.val('b') {
                    Some(n) => self.buffers.iter().position(|b| b.0 == n).ok_or_else(|| format!("no buffer {n}"))?,
                    None if self.buffers.is_empty() && req.person => return Err("nothing to paste: no text was copied yet".into()),
                    None if self.buffers.is_empty() => return Err("no buffers".into()),
                    None => 0,
                };
                let data = self.buffers[i].1.clone();
                match canon {
                    "show-buffer" => out(data),
                    "delete-buffer" => {
                        self.buffers.remove(i);
                        out(String::new())
                    }
                    "save-buffer" => {
                        let path = a.pos.first().ok_or("save-buffer needs a path")?;
                        if path == "-" {
                            return out(data);
                        }
                        let full = if path.starts_with('/') { path.clone() } else { format!("{}/{path}", req.cwd) };
                        let mut f = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .append(a.has('a'))
                            .truncate(!a.has('a'))
                            .open(&full)
                            .map_err(|e| format!("{path}: {e}"))?;
                        f.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
                        out(String::new())
                    }
                    _ => {
                        let t = self.resolve(a.val('t'), Want::Pane, cur)?;
                        let text = if a.has('r') { data.clone() } else { data.replace('\n', "\r") };
                        let p = self.panes.get_mut(&t.pane).ok_or("pane is gone")?;
                        p.undo.typed |= req.person;
                        if a.has('p') && p.term.mode().contains(TermMode::BRACKETED_PASTE) {
                            p.write(format!("\x1b[200~{text}\x1b[201~").as_bytes());
                        } else {
                            p.write(text.as_bytes());
                        }
                        if a.has('d') {
                            self.buffers.remove(i);
                        }
                        out(String::new())
                    }
                }
            }
            "list-buffers" => out(self
                .buffers
                .iter()
                .map(|(n, d)| format!("{n}: {} bytes: \"{}\"\n", d.len(), d.chars().take(50).collect::<String>().replace('\n', "\\n")))
                .collect()),
            "wait-for" => {
                let ch = a.pos.first().cloned().ok_or("wait-for needs a channel")?;
                if a.has('L') || a.has('U') {
                    return out(String::new());
                }
                let e = self.waits.entry(ch).or_insert((false, vec![]));
                if a.has('S') {
                    if e.1.is_empty() {
                        e.0 = true;
                    }
                    let ids = std::mem::take(&mut e.1);
                    for id in ids {
                        if let Some(c) = self.clients.remove(&id) {
                            c.send_json(json!({ "op": "result", "code": 0, "out": "", "err": "" }));
                        }
                    }
                    return out(String::new());
                }
                if e.0 {
                    e.0 = false;
                    return out(String::new());
                }
                e.1.push(req.cid);
                Ok(Reply::Defer)
            }
            _ => Err(format!("keeptty doesn't support `{name}` yet")),
        }
    }

    /// The command a new pane runs. Like tmux, the pane closes when it exits (unless the
    /// `remain-on-exit` option is on); keeptty types it into the pane's shell, so your shell
    /// setup (PATH, the claude wrapper) applies.
    fn pane_command(&self, pos: &[String]) -> Option<String> {
        let cmd = command_line(pos)?;
        if self.opts.get("remain-on-exit").is_some_and(|v| v == "on") {
            Some(format!(" {cmd}"))
        } else {
            Some(format!(" {cmd}; exit"))
        }
    }

    /// The pane that was active before this one; of two panes, the other one.
    fn last_pane_of(&self, t: Ctx) -> Result<u32, String> {
        let w = &self.sessions[t.si].windows[t.wi];
        let leaves = w.layout.leaves();
        let other = || leaves.iter().copied().find(|&x| x != w.active).filter(|_| leaves.len() == 2);
        w.last_pane().or_else(other).ok_or_else(|| "no last pane".into())
    }

    /// Makes a pane active in its window without showing that window.
    fn focus_pane_in(&mut self, si: usize, wi: usize, id: u32) {
        let was = self.sessions[si].active;
        if was == wi {
            self.focus_pane(id);
        } else {
            self.sessions[si].windows[wi].active = id;
            self.relayout(si);
        }
    }

    /// Where `move-window -t` points: a session, and a place in it (`None`: the end).
    fn window_slot(&self, t: Option<&str>, cur: Ctx) -> Result<(usize, Option<usize>), String> {
        let t = t.unwrap_or("").trim();
        let (sess, at) = match t.split_once(':') {
            Some((s, w)) => (s, w),
            None if t.is_empty() || t.starts_with(['+', '-']) || t.parse::<usize>().is_ok() => ("", t),
            None => (t, ""),
        };
        let si = if sess.is_empty() { cur.si } else { self.find_session(sess).ok_or_else(|| format!("can't find session: {sess}"))? };
        let at = match at.parse::<usize>() {
            _ if at.is_empty() => None,
            Ok(n) if !at.starts_with('+') => Some(n),
            _ => Some(self.find_window(si, at).ok_or_else(|| format!("can't find window: {at}"))?),
        };
        Ok((si, at))
    }

    /// Moves a window to place `at` (or the end) of session `si`.
    fn move_window(&mut self, src: Ctx, si: usize, at: Option<usize>, show: bool) {
        let dst = self.sessions[si].name.clone();
        let w = self.take_window(src.si, src.wi);
        let id = w.id;
        let s = &mut self.sessions[si];
        let front = s.windows.get(s.active).map(|w| w.id);
        let at = at.unwrap_or(usize::MAX).min(s.windows.len());
        s.windows.insert(at, w);
        let front = if show || front.is_none() { Some(id) } else { front };
        s.active = s.windows.iter().position(|w| Some(w.id) == front).unwrap_or(0);
        self.close_if_empty(src.si, Some(dst.clone()));
        if let Some(si) = self.sessions.iter().position(|s| s.name == dst) {
            self.relayout(si);
        }
        self.mark_visible_seen();
        self.dirty_state = true;
        self.dirty_render = true;
    }

    fn print_new(&self, a: &Args, pane: u32, default: &str) -> R {
        if !a.has('P') {
            return Ok(Reply::Out(String::new()));
        }
        let (si, wi) = self.find_pane(pane).ok_or("pane is gone")?;
        Ok(Reply::Out(format!("{}\n", self.expand(a.val('F').unwrap_or(default), Ctx { si, wi, pane }))))
    }

    /// Text you copied: on the clipboard, and what `Ctrl-b ]` pastes.
    pub fn copied(&mut self, text: &str) {
        copy_to_clipboard(&self.clients, text);
        self.add_buffer(None, text.to_string());
    }

    fn add_buffer(&mut self, name: Option<&str>, data: String) {
        match name {
            Some(n) => {
                self.buffers.retain(|b| b.0 != n);
                self.buffers.insert(0, (n.to_string(), data));
            }
            None => {
                let n = (0..).map(|i| format!("buffer{i}")).find(|n| !self.buffers.iter().any(|b| &b.0 == n)).unwrap();
                self.buffers.insert(0, (n, data));
            }
        }
        self.buffers.truncate(50);
    }

    /// Splits a pane the tmux way: `-b` puts the new pane first, `-f` spans the window,
    /// `share` is the new pane's part of the space, `focus` makes it active.
    #[allow(clippy::too_many_arguments)]
    fn split_pane(&mut self, t: Ctx, dir: Dir, before: bool, full: bool, share: f32, cwd: String, cmd: Option<String>, focus: bool) -> anyhow::Result<u32> {
        // Claude's agent-team teammates come this way: a keyless pane's are keyless too.
        self.inherit_keyless(t.pane);
        let id = self.next_pane;
        self.next_pane += 1;
        let (cols, rows) = (self.sessions[t.si].cols, self.sessions[t.si].rows);
        let cmd = cmd.and_then(|c| self.pane_command(&[c]));
        let w = &mut self.sessions[t.si].windows[t.wi];
        w.zoomed = false;
        if full {
            w.layout.split_root(dir, id, before, share);
        } else {
            w.layout.split_with(t.pane, dir, id, before, share);
        }
        let r = Self::layout_rects(w, Rect { x: 0, y: 0, w: cols, h: rows })
            .into_iter()
            .find(|r| r.0 == id)
            .map(|r| r.1)
            .unwrap_or(Rect { x: 0, y: 0, w: cols, h: rows });
        if let Err(e) = self.spawn_pane(id, r.w, r.h, cwd) {
            let w = &mut self.sessions[t.si].windows[t.wi];
            w.layout = std::mem::replace(&mut w.layout, Node::Leaf { pane: t.pane }).remove(id).unwrap_or(Node::Leaf { pane: t.pane });
            return Err(e);
        }
        if let Some(c) = cmd {
            self.panes.get_mut(&id).unwrap().pending_input = Some(c);
        }
        if focus {
            self.sessions[t.si].windows[t.wi].active = id;
        }
        self.relayout(t.si);
        self.dirty_state = true;
        Ok(id)
    }

    /// Moves the clients watching the caller's session to `t` (tmux switch-client).
    fn switch_clients(&mut self, req: &Req, cur: Option<Ctx>, t: Ctx) -> Result<(), String> {
        let from = cur.and_then(|c| req.caller.map(|_| self.sessions[c.si].name.clone()));
        // A person moves only the window they are typing in.
        let attached: Vec<(u32, String)> =
            self.clients.values().filter(|c| c.attached && (!req.person || c.id == req.cid)).map(|c| (c.id, c.session.clone())).collect();
        let mut ids: Vec<u32> = attached.iter().filter(|c| Some(&c.1) == from.as_ref()).map(|c| c.0).collect();
        if ids.is_empty() && attached.len() == 1 {
            ids.push(attached[0].0);
        }
        if ids.is_empty() {
            return Err("no current client".into());
        }
        let name = self.sessions[t.si].name.clone();
        self.sessions[t.si].active = t.wi;
        self.sessions[t.si].last_used = std::time::Instant::now();
        for id in ids {
            let (cols, rows) = {
                let c = self.clients.get_mut(&id).unwrap();
                c.session = name.clone();
                c.prev = None;
                (c.cols, c.rows)
            };
            self.size_session(&name, cols, rows - 1);
        }
        self.mark_visible_seen();
        Ok(())
    }

    /// A tmux option that is a number of milliseconds.
    pub fn option_ms(&self, name: &str) -> std::time::Duration {
        let v = self.opts.get(name).cloned().or_else(|| default_option(name)).and_then(|v| v.parse().ok());
        std::time::Duration::from_millis(v.unwrap_or(500))
    }

    fn set_option(&mut self, a: &Args, window: bool, cur: Option<Ctx>, person: bool) -> R {
        let name = a.pos.first().cloned().ok_or("set-option needs an option name")?;
        if person && !name.starts_with('@') && !OPTIONS.contains(&name.as_str()) {
            return Err(format!("keeptty has no `{name}` option here ({} C opens its settings)", crate::config::prefix_name()));
        }
        let mut value = a.pos.get(1).cloned();
        let t = self.resolve(a.val('t'), if a.has('p') { Want::Pane } else { Want::Window }, cur).ok();
        if a.has('F') {
            if let (Some(v), Some(t)) = (&value, t) {
                value = Some(self.expand(v, t));
            }
        }
        let map = if a.has('p') {
            let t = t.ok_or("no such pane")?;
            &mut self.panes.get_mut(&t.pane).ok_or("pane is gone")?.opts
        } else if (window || a.has('w')) && !a.has('g') {
            let t = t.ok_or("no such window")?;
            &mut self.sessions[t.si].windows[t.wi].opts
        } else {
            &mut self.opts
        };
        if a.has('u') || a.has('U') {
            map.remove(&name);
        } else if a.has('o') && map.contains_key(&name) {
            return if a.has('q') { Ok(Reply::Out(String::new())) } else { Err(format!("already set: {name}")) };
        } else {
            let v = match value {
                Some(v) if a.has('a') => map.get(&name).cloned().unwrap_or_default() + &v,
                Some(v) => v,
                // `set mouse` toggles an on/off option.
                None => if map.get(&name).is_some_and(|v| v == "on") { "off" } else { "on" }.to_string(),
            };
            map.insert(name.clone(), v);
        }
        if name == "pane-border-status" {
            if let Some(t) = t {
                self.relayout(t.si);
            }
        }
        self.dirty_state = true;
        Ok(Reply::Out(String::new()))
    }

    fn show_options(&self, a: &Args, window: bool, cur: Option<Ctx>) -> R {
        let t = self.resolve(a.val('t'), if a.has('p') { Want::Pane } else { Want::Window }, cur).ok();
        let scoped: Option<&HashMap<String, String>> = if a.has('p') {
            t.and_then(|t| self.panes.get(&t.pane)).map(|p| &p.opts)
        } else if (window || a.has('w')) && !a.has('g') {
            t.map(|t| &self.sessions[t.si].windows[t.wi].opts)
        } else {
            None
        };
        let get = |n: &str| -> Option<String> {
            if let Some(m) = scoped {
                if let Some(v) = m.get(n) {
                    return Some(v.clone());
                }
                if !a.has('A') && !a.has('g') && !n.starts_with('@') {
                    // Not set at this level; tmux shows nothing without -A.
                }
            }
            self.opts.get(n).cloned().or_else(|| default_option(n))
        };
        let line = |n: &str, v: &str| {
            if a.has('v') {
                format!("{v}\n")
            } else if v.contains(' ') || v.is_empty() {
                format!("{n} \"{}\"\n", v.replace('"', "\\\""))
            } else {
                format!("{n} {v}\n")
            }
        };
        match a.pos.first() {
            Some(n) => match get(n) {
                Some(v) => Ok(Reply::Out(line(n, &v))),
                None if a.has('q') || n.starts_with('@') => Ok(Reply::Out(String::new())),
                None => Err(format!("invalid option: {n}")),
            },
            None => {
                let mut names: Vec<String> = scoped.map(|m| m.keys().cloned().collect()).unwrap_or_default();
                if scoped.is_none() {
                    names.extend(self.opts.keys().cloned());
                    names.extend(["prefix", "mouse", "base-index", "pane-base-index", "history-limit", "default-terminal"].map(String::from));
                }
                names.sort();
                names.dedup();
                Ok(Reply::Out(names.iter().filter_map(|n| get(n).map(|v| line(n, &v))).collect()))
            }
        }
    }
}

// ---------- the client side: `tmux` run inside keeptty ----------

/// Entry point when keeptty runs under the name `tmux`. Inside a pane whose `$TMUX` points
/// at this keeptty, commands go to the keeptty daemon. Anything else (no `$TMUX`, another
/// server's `-L`/`-S`) runs your real tmux with the same arguments.
pub fn shim(args: &[String]) -> anyhow::Result<i32> {
    let p = paths::get();
    let tmux_env = std::env::var("TMUX").unwrap_or_default();
    let ours = tmux_env.starts_with(&format!("{},", p.sock.to_string_lossy()));
    let mut i = 0;
    let mut other_server = false;
    let mut version = false;
    let mut control = false;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if !a.starts_with('-') || a == "-" {
            break;
        }
        let flags: Vec<char> = a[1..].chars().collect();
        let mut takes_next = false;
        for (k, c) in flags.iter().enumerate() {
            match c {
                'L' | 'S' | 'f' | 'c' | 'T' => {
                    if *c == 'L' || *c == 'S' || *c == 'c' {
                        other_server = true;
                    }
                    takes_next = k + 1 == flags.len();
                    break;
                }
                'V' => version = true,
                'C' => control = true,
                _ => {}
            }
        }
        i += if takes_next { 2 } else { 1 };
    }
    if !ours || other_server || control {
        return exec_real(args);
    }
    if version {
        println!("tmux {VERSION}");
        return Ok(0);
    }
    let cmd = &args[i.min(args.len())..];
    if cmd.is_empty() {
        eprintln!("sessions should be nested with care, unset $TMUX to force");
        return Ok(1);
    }
    let needs_stdin = split_commands(cmd)
        .iter()
        .any(|c| matches!(c[0].as_str(), "load-buffer" | "loadb") && c.last().is_some_and(|x| x == "-"));
    let stdin = if needs_stdin {
        let mut s = String::new();
        let _ = std::io::stdin().take(64 << 20).read_to_string(&mut s);
        Some(s)
    } else {
        None
    };
    let mut sock = match UnixStream::connect(&p.sock) {
        Ok(s) => s,
        Err(_) => {
            eprintln!("no server running on {}", p.sock.display());
            return Ok(1);
        }
    };
    let env: serde_json::Map<String, Value> =
        std::env::vars().filter(|(k, _)| k.starts_with("CLAUDE_CODE_TMUX_")).map(|(k, v)| (k, Value::String(v))).collect();
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_else(|_| shell::home());
    let msg = json!({
        "op": "tmux", "version": proto::VERSION, "args": cmd, "cwd": cwd,
        "pane": std::env::var("TMUX_PANE").ok(), "stdin": stdin, "env": env,
    });
    proto::write_frame(&mut sock, proto::JSON, msg.to_string().as_bytes())?;
    while let Some((kind, data)) = proto::read_frame(&mut sock)? {
        if kind != proto::JSON {
            continue;
        }
        let v: Value = serde_json::from_slice(&data)?;
        if v["op"] == "result" {
            let o = v["out"].as_str().unwrap_or("");
            let e = v["err"].as_str().unwrap_or("");
            std::io::stdout().write_all(o.as_bytes())?;
            if !e.is_empty() {
                eprintln!("{}", e.trim_end());
            }
            return Ok(v["code"].as_i64().unwrap_or(1) as i32);
        }
    }
    Ok(1)
}

/// Runs the real tmux: the first `tmux` on PATH that isn't keeptty.
fn exec_real(args: &[String]) -> anyhow::Result<i32> {
    let me = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let cand = std::path::Path::new(dir).join("tmux");
        let Ok(real) = cand.canonicalize() else { continue };
        if Some(&real) == me.as_ref() || !real.is_file() {
            continue;
        }
        let err = std::process::Command::new(&cand).arg0("tmux").args(args).exec();
        eprintln!("tmux: {err}");
        return Ok(127);
    }
    eprintln!("tmux: not found (keeptty answers tmux commands only for programs started inside keeptty)");
    Ok(127)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_like_getopt() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let a = Args::parse(&v(&["-dP", "-t%3", "-F", "#{pane_id}", "-l", "70%", "echo", "-x"]), "bdfhIPvZ", "cefFlpt").unwrap();
        assert!(a.has('d') && a.has('P'));
        assert_eq!(a.val('t'), Some("%3"));
        assert_eq!(a.val('F'), Some("#{pane_id}"));
        assert_eq!(a.val('l'), Some("70%"));
        assert_eq!(a.pos, v(&["echo", "-x"]));
        assert!(Args::parse(&v(&["-q"]), "d", "t").is_err());
        assert_eq!(split_commands(&v(&["split-window", ";", "select-layout", "tiled"])).len(), 2);
        assert_eq!(lookup("splitw").unwrap().0, "split-window");
        assert_eq!(lookup("split").unwrap().0, "split-window");
    }

    #[test]
    fn keys_styles_and_sizes() {
        assert_eq!(key("Enter"), Some(b"\r".to_vec()));
        assert_eq!(key("C-c"), Some(vec![3]));
        assert_eq!(key("M-x"), Some(b"\x1bx".to_vec()));
        assert_eq!(key("hello"), None);
        assert_eq!(style_fg("bg=default,fg=blue"), Some(C::I(4)));
        assert_eq!(style_fg("fg=colour208"), Some(C::I(208)));
        let segs = styled_segments("#[fg=magenta,bold] researcher #[default]");
        assert_eq!(segs[0], (" researcher ".to_string(), C::I(5), render::A_BOLD));
        assert_eq!(size_of("30%", 200), Some(60));
        assert_eq!(size_of("12", 200), Some(12));
        assert_eq!(split_top("a,#{?b,c,d},e"), vec!["a", "#{?b,c,d}", "e"]);
        assert_eq!(command_line(&["echo".into(), "a b".into()]), Some("echo 'a b'".into()));
    }
}
