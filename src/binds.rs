//! What each key after the prefix does: one table for the keys themselves, the help list
//! (`Ctrl-b ?`) and `tmux list-keys`. The keys and their commands are tmux's; a few keys do
//! something of keeptty's own unless `tmux_keys = true` (config.toml) gives them back.

use serde_json::json;

use crate::choose::{At, List, Over, Text, What};
use crate::config;
use crate::input::{key_of, Hold, Key, Way};
use crate::server::{opt, Confirm, PromptKind, Server};

/// Keys (separated by spaces), the command they run (`{key}`, `{way}`: the key pressed, the
/// letter of its arrow), what it does in plain words, and flags: `r` repeats for half a second
/// without the prefix, `k` only with keeptty's keys, `t` only with `tmux_keys = true`.
type Bind = (&'static str, &'static str, &'static str, &'static str);

const GROUPS: &[(&str, &[Bind])] = &[
    (
        "Agents",
        &[
            ("Space g", "next-waiting", "go to the agent that has waited longest for you", "k"),
            ("g", "next-waiting", "go to the agent that has waited longest for you", "t"),
            ("u", "undo", "see what each agent turn changed, and put it back", ""),
            ("t T", "time-travel", "scrub back through this pane's past", "k"),
            ("T", "time-travel", "scrub back through this pane's past", "t"),
            ("/ F", "search", "search every pane's history and every conversation", "k"),
            ("F", "search", "search every pane's history and every conversation", "t"),
            ("y", "copy-answer", "copy Claude's last answer as clean text", ""),
            ("r R", "rerun", "run the restored command again", "k"),
            ("R", "rerun", "run the restored command again", "t"),
            ("S", "share", "share this pane with agents (MCP), or stop", ""),
        ],
    ),
    (
        "Windows",
        &[
            ("w C-w", "choose-tree -w", "list every window, with what its agent is doing", ""),
            ("c", "new-window", "new window", ""),
            ("n", "next-window", "next window", ""),
            ("p", "previous-window", "previous window", ""),
            ("l", "last-window", "the window you were in before", ""),
            ("0 1 2 3 4 5 6 7 8 9", "select-window -t :{key}", "go to window 0 to 9", ""),
            ("'", "command-prompt go-window", "go to a window by number or name", ""),
            ("f", "command-prompt find-window", "find a window by the text in it", ""),
            ("M-n", "next-window -a", "next window that rang or waits for you", ""),
            ("M-p", "previous-window -a", "previous window that rang or waits for you", ""),
            (",", "command-prompt rename-window", "rename this window", ""),
            (".", "command-prompt move-window", "move this window to another number", ""),
            ("&", "confirm-before kill-window", "close this window (asks first)", ""),
            ("<", "window-menu", "menu for this window", ""),
            ("i", "display-message", "say where you are", ""),
        ],
    ),
    (
        "Panes",
        &[
            ("% |", "split-window -h", "split side by side", ""),
            ("\" -", "split-window -v", "split stacked", "k"),
            ("\"", "split-window -v", "split stacked", "t"),
            ("Up Down Left Right", "select-pane -{way}", "go to the pane in that direction", "r"),
            ("o", "select-pane -t :.+", "next pane", ""),
            (";", "last-pane", "the pane you were in before", ""),
            ("q", "display-panes", "show pane numbers; type one to go there", ""),
            ("z", "resize-pane -Z", "make this pane fill the window, and back", ""),
            ("x", "confirm-before kill-pane", "close this pane (asks first)", ""),
            ("!", "break-pane", "move this pane to a window of its own", ""),
            ("{", "swap-pane -U", "swap with the pane before", ""),
            ("}", "swap-pane -D", "swap with the pane after", ""),
            ("C-o", "rotate-window", "move every pane one place on", ""),
            ("M-o", "rotate-window -D", "move every pane one place back", ""),
            ("C-Up C-Down C-Left C-Right", "resize-pane -{way}", "resize by one cell", "r"),
            ("M-Up M-Down M-Left M-Right", "resize-pane -{way} 5", "resize by five cells", "r"),
            ("Space", "next-layout", "next layout", "t"),
            ("M-1", "select-layout even-horizontal", "layout: side by side", ""),
            ("M-2", "select-layout even-vertical", "layout: stacked", ""),
            ("M-3", "select-layout main-horizontal", "layout: a big pane on top", ""),
            ("M-4", "select-layout main-vertical", "layout: a big pane at the left", ""),
            ("M-5", "select-layout tiled", "layout: tiled", ""),
            ("E", "select-layout -E", "spread the panes out evenly", ""),
            ("m", "select-pane -m", "mark this pane, for swap-pane and join-pane", ""),
            ("M", "select-pane -M", "take the mark off", ""),
            (">", "pane-menu", "menu for this pane", ""),
        ],
    ),
    (
        "Sessions",
        &[
            ("s", "choose-tree -s", "list the sessions", ""),
            ("$", "command-prompt rename-session", "rename this session", ""),
            ("(", "switch-client -p", "previous session", ""),
            (")", "switch-client -n", "next session", ""),
            ("L", "switch-client -l", "the session you were in before", ""),
            ("d", "detach-client", "detach: everything keeps running", ""),
            ("D", "choose-client", "list the terminals attached, and detach one", ""),
            ("C-z", "suspend-client", "back to the shell; fg returns", ""),
        ],
    ),
    (
        "Text",
        &[
            ("[", "copy-mode", "scroll back (the wheel works too)", ""),
            ("PPage", "copy-mode -u", "scroll back one page", ""),
            ("]", "paste-buffer -p", "paste what you copied last", ""),
            ("=", "choose-buffer", "choose from what you copied", ""),
            ("#", "list-buffers", "list what you copied", ""),
            ("-", "delete-buffer", "forget what you copied last", "t"),
        ],
    ),
    (
        "keeptty",
        &[
            (":", "command-prompt", "type a command", ""),
            ("?", "list-keys -N", "this list", ""),
            ("/", "describe-key", "say what a key does", "t"),
            ("~", "show-messages", "what keeptty told you so far", ""),
            ("C", "customize-mode", "open your settings", ""),
            ("t", "clock-mode", "show the time", "t"),
            ("r", "refresh-client", "draw the screen again", "t"),
            ("DC S-Up S-Down S-Left S-Right", "pan", "nothing to pan: a window always fits your terminal", ""),
        ],
    ),
];

/// keeptty's own commands: for keys, `Ctrl-b :` and `[bind]` in config.toml.
const OWN: &[&str] =
    &["next-waiting", "undo", "time-travel", "search", "copy-answer", "rerun", "share", "window-menu", "pane-menu", "describe-key"];

/// tmux commands that open something for a person (the tmux shim refuses them to programs).
const OPENS: &[&str] = &[
    "choose-tree", "choose-client", "choose-buffer", "display-panes", "clock-mode", "show-messages", "find-window",
    "command-prompt", "confirm-before", "suspend-client", "customize-mode", "send-prefix",
];

/// A key's tmux name: "C-o", "M-1", "S-Up", "PPage", "Space". Empty for what has none.
pub fn name_of(key: Key) -> String {
    match key {
        Key::Char(' ') => "Space".into(),
        Key::Char(c) => c.to_string(),
        Key::Ctrl('`') => "C-Space".into(),
        Key::Ctrl(c) => format!("C-{c}"),
        Key::Alt(c) => format!("M-{c}"),
        Key::With(h, w) => {
            let h = match h {
                Hold::Ctrl => "C",
                Hold::Alt => "M",
                Hold::Shift => "S",
            };
            format!("{h}-{w:?}")
        }
        Key::PgUp => "PPage".into(),
        Key::PgDn => "NPage".into(),
        Key::Esc => "Escape".into(),
        Key::Backspace => "BSpace".into(),
        Key::Delete => "DC".into(),
        Key::Other | Key::Release => String::new(),
        k => format!("{k:?}"),
    }
}

/// A key written in config.toml: "g", "C-g", "M-1", "C-Up", "F"... (`None`: not a key we know).
pub fn parse_name(s: &str) -> Option<Key> {
    if let Some(b) = config::parse_key(s) {
        return Some(key_of(&[b]));
    }
    let way = |s: &str| match s.to_ascii_lowercase().as_str() {
        "up" => Some(Way::Up),
        "down" => Some(Way::Down),
        "left" => Some(Way::Left),
        "right" => Some(Way::Right),
        _ => None,
    };
    if let Some((h, rest)) = s.split_once('-') {
        let hold = match h {
            "C" | "c" | "Ctrl" | "ctrl" => Hold::Ctrl,
            "M" | "Alt" | "alt" => Hold::Alt,
            "S" | "Shift" | "shift" => Hold::Shift,
            _ => return None,
        };
        let mut it = rest.chars();
        return match (hold, it.next(), it.next()) {
            (Hold::Alt, Some(c), None) if c.is_ascii_graphic() => Some(Key::Alt(c)),
            _ => way(rest).map(|w| Key::With(hold, w)),
        };
    }
    Some(match s.to_ascii_lowercase().as_str() {
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "pageup" | "ppage" | "pgup" => Key::PgUp,
        "pagedown" | "npage" | "pgdn" => Key::PgDn,
        "home" => Key::Home,
        "end" => Key::End,
        "enter" => Key::Enter,
        "tab" => Key::Tab,
        "bspace" | "backspace" => Key::Backspace,
        "dc" | "delete" => Key::Delete,
        _ => return None,
    })
}

fn on(flags: &str) -> bool {
    let tmux = config::get().tmux_keys;
    !(flags.contains('k') && tmux || flags.contains('t') && !tmux)
}

/// The command a key runs, what that does, and whether the key repeats.
pub fn find(key: Key) -> Option<(String, &'static str, bool)> {
    if key == key_of(&[config::prefix_byte()]) {
        return Some(("send-prefix".into(), "send the prefix key itself to the program", false));
    }
    let name = name_of(key);
    if name.is_empty() {
        return None;
    }
    let b = GROUPS.iter().flat_map(|g| g.1).filter(|b| on(b.3)).find(|b| b.0.split(' ').any(|k| k == name))?;
    let way = name.rsplit('-').next().unwrap_or("").get(..1).unwrap_or("");
    Some((b.1.replace("{key}", &name).replace("{way}", way), b.2, b.3.contains('r')))
}

/// The key that goes to the waiting agent.
pub fn waiting_key() -> &'static str {
    if config::get().tmux_keys { "g" } else { "Space" }
}

/// Key names as people know them.
fn pretty(keys: &str) -> String {
    match keys {
        "0 1 2 3 4 5 6 7 8 9" => return "0 – 9".into(),
        "Up Down Left Right" => return "arrows".into(),
        "C-Up C-Down C-Left C-Right" => return "Ctrl-arrows".into(),
        "M-Up M-Down M-Left M-Right" => return "Alt-arrows".into(),
        "DC S-Up S-Down S-Left S-Right" => return "Shift-arrows".into(),
        _ => {}
    }
    let one = |k: &str| match k {
        "PPage" => "PgUp".to_string(),
        "DC" => "Del".to_string(),
        k => match k.split_once('-') {
            Some(("C", r)) if !r.is_empty() => format!("Ctrl-{r}"),
            Some(("M", r)) if !r.is_empty() => format!("Alt-{r}"),
            _ => k.to_string(),
        },
    };
    keys.split(' ').map(one).collect::<Vec<_>>().join("  ")
}

/// The help list: key and meaning. An empty meaning is a heading.
pub fn help() -> Vec<(String, String)> {
    let mut v = vec![];
    let own = &config::get().bind;
    if !own.is_empty() {
        v.push(("Yours (config.toml)".to_string(), String::new()));
        v.extend(own.iter().map(|(k, c)| (pretty(k), if c.is_empty() { "nothing".into() } else { c.clone() })));
    }
    for (title, binds) in GROUPS {
        v.push((title.to_string(), String::new()));
        v.extend(binds.iter().filter(|b| on(b.3)).map(|b| (pretty(b.0), b.2.to_string())));
        if *title == "keeptty" {
            v.push((format!("{} twice", config::prefix_name()), "send the prefix key itself to the program".into()));
        }
    }
    v
}

/// What `tmux list-keys` prints.
pub fn list(notes: bool) -> String {
    let mut out = String::new();
    for b in GROUPS.iter().flat_map(|g| g.1).filter(|b| on(b.3)) {
        for k in b.0.split(' ') {
            let way = k.rsplit('-').next().unwrap_or("").get(..1).unwrap_or("");
            let cmd = b.1.replace("{key}", k).replace("{way}", way);
            let k = if ["\"", "'", "#", "$", "%", ";", "{", "}", "~"].contains(&k) { format!("\\{k}") } else { k.to_string() };
            out += &if notes {
                format!("{} {k:<11} {}\n", config::prefix_name(), b.2)
            } else {
                format!("bind-key {}  -T prefix {k:<11} {cmd}\n", if b.3.contains('r') { "-r" } else { "  " })
            };
        }
    }
    out
}

/// Splits a typed line into commands at `;`, and each into words, like tmux: quotes and
/// backslashes work, and `~/` at the start of a word is your home folder.
pub fn split_line(s: &str) -> Vec<Vec<String>> {
    let mut parts = vec![String::new()];
    let (mut q, mut it) = (None, s.chars());
    while let Some(c) = it.next() {
        match (q, c) {
            (None, ';') => {
                parts.push(String::new());
                continue;
            }
            (None, '\'' | '"') => q = Some(c),
            (Some(x), c) if x == c => q = None,
            (None | Some('"'), '\\') => {
                parts.last_mut().unwrap().push(c);
                if let Some(n) = it.next() {
                    parts.last_mut().unwrap().push(n);
                }
                continue;
            }
            _ => {}
        }
        parts.last_mut().unwrap().push(c);
    }
    let home = |w: String| match w.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", crate::shell::home()),
        None => w,
    };
    parts.iter().map(|p| config::split_words(p).into_iter().map(home).collect::<Vec<_>>()).filter(|c| !c.is_empty()).collect()
}

/// Names that complete `start` at the `Ctrl-b :` line.
pub fn complete(start: &str) -> Vec<&'static str> {
    let own = OWN.iter().filter(|n| !["describe-key"].contains(n)).chain(OPENS).copied();
    let mut v: Vec<&'static str> = own.chain(crate::tmux::names()).filter(|n| n.starts_with(start)).collect();
    v.sort();
    v
}

impl Server {
    /// A key after the prefix.
    pub fn prefix_command(&mut self, cid: u32, key: Key, tok: &[u8]) {
        let Some(id) = self.active_pane(cid) else { return };
        self.dirty_render = true;
        // Keys bound in config.toml come first.
        let own = config::get().bind.iter().find(|(k, _)| parse_name(k) == Some(key)).map(|b| b.1.replace("{pane}", &format!("%{id}")));
        let bound = own.is_some();
        let (line, repeat) = match (own, find(key)) {
            (Some(l), _) => (l, false),
            (None, Some((cmd, _, repeat))) => (cmd, repeat),
            (None, None) => {
                if !matches!(key, Key::Esc | Key::Other) {
                    let p = config::prefix_name();
                    self.flash_to(cid, format!("unknown key after {p} ({p} ? for help)"));
                }
                return;
            }
        };
        if line == "send-prefix" {
            return self.send_prefix(id, tok);
        }
        self.run_as(cid, &line, bound);
        if let Some(c) = self.clients.get_mut(&cid).filter(|_| repeat) {
            c.repeat = Some(std::time::Instant::now());
        }
    }

    /// The prefix key itself, for a program in the pane.
    fn send_prefix(&mut self, id: u32, tok: &[u8]) {
        if let Some(p) = self.panes.get(&id) {
            let kitty = (p.term.mode().bits() >> 18) & 0x1f;
            let byte = [config::prefix_byte()];
            p.write(if kitty == 0 { &byte } else { tok });
        }
    }

    /// Runs a line of commands for the person at window `cid`: a key's, or one typed at
    /// `Ctrl-b :`. What it prints shows in the status bar, or in a box when it is longer.
    pub fn run_line(&mut self, cid: u32, line: &str) {
        self.run_as(cid, line, false);
    }

    /// `bound`: from `[bind]`, where `split` and `... -- command` mean what they mean for the
    /// `keeptty` command in a shell. Anywhere else tmux's meaning comes first.
    fn run_as(&mut self, cid: u32, line: &str, bound: bool) {
        self.dirty_render = true;
        let mut out = String::new();
        for cmd in split_line(line) {
            let ours = bound && (["split", "select", "capture", "list", "new"].contains(&cmd[0].as_str()) || cmd.iter().any(|a| a == "--"));
            let r = if ours { self.keeptty_command(cid, &cmd) } else { self.person(cid, &cmd) };
            self.note_focus();
            match r {
                Ok(s) => out.push_str(&s),
                Err(e) => return self.flash_to(cid, e.lines().next().unwrap_or("").to_string()),
            }
        }
        let out = out.trim_end();
        match out.lines().count() {
            0 => {}
            1 => self.flash_to(cid, out.to_string()),
            _ => self.open_text(cid, line.trim(), out.lines().map(|l| (String::new(), l.to_string())).collect()),
        }
    }

    /// Runs one command for a person: keeptty's own, tmux's, or one of the `keeptty` command's.
    fn person(&mut self, cid: u32, cmd: &[String]) -> Result<String, String> {
        let none = || Ok(String::new());
        let id = self.active_pane(cid).ok_or("no pane")?;
        let si = self.session_index(cid).ok_or("no session")?;
        let wid = self.sessions[si].windows[self.sessions[si].active].id;
        let has = |f: &str| cmd[1..].iter().any(|a| a == f);
        let words = cmd[1..].iter().filter(|a| !a.starts_with('-')).cloned().collect::<Vec<_>>().join(" ");
        match cmd[0].as_str() {
            "next-waiting" => self.inbox_jump(cid),
            "undo" if cmd.len() == 1 => self.open_undo(cid, id),
            "undo" => return Err("choose what to undo in the undo screen, or run `keeptty undo` in a shell".into()),
            "time-travel" => self.open_travel(cid, id),
            "search" if words.is_empty() => self.open_prompt(cid, PromptKind::Search),
            "search" => self.start_search(cid, words),
            "copy-answer" => self.copy_last_answer(cid, id),
            "rerun" => {
                let p = self.panes.get_mut(&id).ok_or("pane is gone")?;
                let line = p.rerun.take().ok_or("nothing to run again in this pane")?;
                p.write(format!("{line}\r").as_bytes());
            }
            "share" if cmd.len() == 1 => self.toggle_share(cid, id),
            "describe-key" => self.open_prompt(cid, PromptKind::Key),
            "window-menu" => self.window_menu(cid),
            "pane-menu" => self.pane_menu(cid),
            "pan" => return Err("nothing to pan: a keeptty window always fits your terminal".into()),
            "choose-tree" => {
                let (what, at) = if has("-s") { (What::Sessions, At::Session(self.sessions[si].id)) } else { (What::Windows, At::Window(wid)) };
                self.open_list(cid, List::new(what, at));
            }
            "choose-client" => self.open_list(cid, List::new(What::Clients, At::Client(cid))),
            "choose-buffer" => {
                let first = self.buffers.first().map(|b| b.0.clone()).ok_or("no text was copied yet")?;
                self.open_list(cid, List::new(What::Buffers, At::Buffer(first)));
            }
            "find-window" | "findw" if words.is_empty() => self.open_prompt(cid, PromptKind::FindWindow),
            "find-window" | "findw" => self.find_windows(cid, words),
            "list-buffers" | "lsb" if self.buffers.is_empty() => return Err("no text was copied yet".into()),
            "list-keys" | "lsk" => self.open_text(cid, "keys", help()),
            "show-messages" | "showmsgs" => {
                let log = self.clients.get(&cid).map(|c| c.log.clone()).unwrap_or_default();
                if log.is_empty() {
                    return Err("no messages yet".into());
                }
                let lines = log.iter().rev().map(|(ms, t)| (crate::server::local_time(*ms, "%H:%M:%S"), t.clone())).collect();
                self.open_text(cid, "messages, newest first", lines);
            }
            "display-panes" | "displayp" => self.open_over(cid, Over::Numbers(std::time::Instant::now())),
            "clock-mode" => self.open_over(cid, Over::Clock(String::new())),
            "suspend-client" | "suspendc" => {
                let c = self.clients.get_mut(&cid).ok_or("no window")?;
                if !c.can_suspend {
                    return Err("this window can't be suspended; detach instead".into());
                }
                c.suspended = true;
                c.send_json(json!({ "op": "suspend" }));
            }
            "customize-mode" => {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?.to_string_lossy().replace('\'', "'\\''");
                self.new_window(si, &crate::shell::home(), Some(format!("exec '{exe}' config edit"))).map_err(|e| e.to_string())?;
                self.run_line(cid, "rename-window settings");
            }
            "send-prefix" => self.send_prefix(id, &[config::prefix_byte()]),
            "command-prompt" => {
                let s = &self.sessions[si];
                let w = &s.windows[s.active];
                let (kind, text) = match cmd.get(1).map(String::as_str) {
                    None => (PromptKind::Command, String::new()),
                    Some("rename-window") => (PromptKind::RenameWindow(wid), self.window_name(w)),
                    Some("rename-session") => (PromptKind::RenameSession(s.id), s.name.clone()),
                    Some("go-window") => (PromptKind::GoWindow, String::new()),
                    Some("move-window") => (PromptKind::MoveWindow(wid), String::new()),
                    Some("find-window") => (PromptKind::FindWindow, String::new()),
                    Some(_) => return Err("command-prompt takes nothing after it here".into()),
                };
                self.open_prompt_with(cid, kind, text);
            }
            "confirm-before" | "confirm" => {
                let rest: Vec<String> = cmd[1..].iter().skip_while(|a| a.starts_with('-')).cloned().collect();
                self.ask(cid, rest)?;
            }
            // Asked first, whichever way it comes: it stops every agent and program.
            "kill-server" if cmd.len() == 1 => self.ask(cid, cmd.to_vec())?,
            n if crate::tmux::knows(n) => return self.tmux_for(cid, cmd),
            _ => return self.keeptty_command(cid, cmd),
        }
        none()
    }

    /// Runs a command of the `keeptty` command, as if typed in a shell in this pane.
    fn keeptty_command(&mut self, cid: u32, cmd: &[String]) -> Result<String, String> {
        let id = self.active_pane(cid).ok_or("no pane")?;
        let v = json!({ "args": cmd, "pane": format!("%{id}"), "cwd": self.pane_cwd(id) });
        let (code, out) = self.command(&v);
        match code {
            0 => Ok(out),
            _ if out.starts_with("unknown command") => Err(format!("unknown command: {}", cmd[0])),
            _ if out.trim().is_empty() => Err(format!("`{}` failed", cmd.join(" "))),
            _ => Err(out),
        }
    }

    /// Asks "close ...? (y/n)" before running a command.
    pub fn ask(&mut self, cid: u32, mut cmd: Vec<String>) -> Result<(), String> {
        let name = cmd.first().cloned().ok_or("confirm-before needs a command")?;
        let target = opt(&cmd, "-t");
        // The target is fixed now: what you look at may change before the `y`.
        let ask = match name.as_str() {
            "kill-pane" | "kill-window" | "kill-session" => {
                let at = self.place(cid, target.as_deref())?;
                let s = &self.sessions[at.si];
                let w = &s.windows[at.wi];
                let (id, ask, panes) = match name.as_str() {
                    "kill-pane" => (format!("%{}", at.pane), "close this pane".to_string(), vec![at.pane]),
                    "kill-window" => (format!("@{}", w.id), format!("close window {}:{}", at.wi, self.window_name(w)), w.layout.leaves()),
                    _ => (format!("${}", s.id), format!("close session {}", s.name), s.windows.iter().flat_map(|w| w.layout.leaves()).collect()),
                };
                cmd = vec![name.clone(), "-t".into(), id];
                let busy = self.busy_with(&panes);
                format!("{ask}?{}", if busy.is_empty() { String::new() } else { format!(" {busy}") })
            }
            "kill-server" => {
                let all: Vec<u32> = self.panes.keys().copied().collect();
                format!("close every session and stop keeptty? {}", self.busy_with(&all))
            }
            _ => format!("{}?", cmd.join(" ")),
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.confirm = Some(Confirm { ask: ask.trim_end().to_string(), cmd });
        }
        self.dirty_render = true;
        Ok(())
    }

    /// What would stop if these panes closed: "claude is working in it", "vim runs in it".
    fn busy_with(&self, panes: &[u32]) -> String {
        let names: Vec<String> = panes
            .iter()
            .filter_map(|id| self.panes.get(id))
            .filter_map(|p| p.agent.as_ref().map(|a| a.kind.clone()).or_else(|| p.fg.as_ref().map(|f| f.name.clone())))
            .collect();
        match (names.as_slice(), panes.len()) {
            ([], 1) => String::new(),
            ([], n) => format!("({n} panes)"),
            ([one], 1) => format!("({one} is running)"),
            ([one], n) => format!("({n} panes, {one} is running)"),
            (many, n) => format!("({n} panes, {} programs running)", many.len()),
        }
    }

    /// A line typed at `Ctrl-b :`.
    pub fn run_typed(&mut self, cid: u32, line: String) {
        if self.typed_cmds.last() != Some(&line) {
            self.typed_cmds.push(line.clone());
        }
        if self.typed_cmds.len() > 100 {
            self.typed_cmds.remove(0);
        }
        self.run_line(cid, &line);
    }

    pub fn open_text(&mut self, cid: u32, title: &str, lines: Vec<(String, String)>) {
        self.open_over(cid, Over::Text(Text::new(title, lines)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_like_tmux() {
        let v = split_line(r#"split-window -h ; rename-window 'a; b'; send "x\"; y" \;"#);
        assert_eq!(v, vec![vec!["split-window", "-h"], vec!["rename-window", "a; b"], vec!["send", "x\"; y", ";"]]);
        assert_eq!(split_line(" ; ").len(), 0);
        assert_eq!(split_line("new-window -c ~/x")[0][2], format!("{}/x", crate::shell::home()));
    }

    #[test]
    fn every_key_is_one_we_can_get() {
        for b in GROUPS.iter().flat_map(|g| g.1) {
            for k in b.0.split(' ') {
                let key = parse_name(k).unwrap_or_else(|| panic!("{k}"));
                assert_eq!(name_of(key), k);
            }
        }
    }

    #[test]
    fn no_key_does_two_things() {
        for drop in ["t", "k"] {
            let mut seen = std::collections::HashSet::new();
            for b in GROUPS.iter().flat_map(|g| g.1).filter(|b| !b.3.contains(drop)) {
                for k in b.0.split(' ') {
                    assert!(seen.insert(k), "{k} twice");
                }
            }
        }
    }

    #[test]
    fn commands_exist() {
        for b in GROUPS.iter().flat_map(|g| g.1) {
            let name = b.1.split(' ').next().unwrap();
            assert!(OWN.contains(&name) || OPENS.contains(&name) || crate::tmux::knows(name) || name == "pan", "{name}");
        }
    }
}
