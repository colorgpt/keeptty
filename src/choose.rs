//! What opens over the window: the list of every window and session (`Ctrl-b w`, `s`), what
//! you copied and who is attached (`=`, `D`), texts such as the list of keys (`?`), menus
//! (`<`, `>`), pane numbers (`q`) and the clock.
//!
//! The lists work like tmux's (arrows, Enter, Esc, the numbers at the left), and they also say
//! what each agent is doing, and narrow as you type.

use std::cell::Cell;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::State;
use crate::input::Key;
use crate::layout::Rect;
use crate::render::{self, Screen, A_BOLD, C, RC};
use crate::server::{tilde, Server, Window};

pub enum Over {
    List(List),
    Text(Text),
    Menu(Menu),
    /// Big pane numbers, since when.
    Numbers(Instant),
    /// The time it shows.
    Clock(String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum What {
    Windows,
    Sessions,
    Clients,
    Buffers,
}

/// What a line of a list stands for (ids, so a line stays itself while others come and go).
#[derive(Clone, PartialEq, Debug)]
pub enum At {
    Session(u32),
    Window(u32),
    Pane(u32),
    Client(u32),
    Buffer(String),
}

pub struct List {
    what: What,
    at: At,
    /// Where `at` was, for when it is gone.
    i: usize,
    /// The arrows chose `at`, so narrowing keeps it if it can.
    moved: bool,
    typed: String,
    /// Letters narrow the list. With tmux's keys they do only after `/`.
    typing: bool,
    /// Text on the screens counts too (`Ctrl-b f`).
    screens: bool,
    /// Lines opened or closed by hand, against how they start out.
    flipped: Vec<At>,
    top: Cell<usize>,
}

impl List {
    pub fn new(what: What, at: At) -> List {
        let typing = !crate::config::get().tmux_keys;
        List { what, at, i: 0, moved: false, typed: String::new(), typing, screens: false, flipped: vec![], top: Cell::new(0) }
    }

    fn flip(&mut self, at: At) {
        match self.flipped.iter().position(|f| *f == at) {
            Some(i) => drop(self.flipped.remove(i)),
            None => self.flipped.push(at),
        }
    }

    fn open(&self, at: &At) -> bool {
        (self.what == What::Windows && matches!(at, At::Session(_))) != self.flipped.contains(at)
    }
}

/// One line of a list.
struct Row {
    at: At,
    name: String,
    /// The folder, or how big.
    more: String,
    /// What its agent is doing, or what runs there.
    state: String,
    color: C,
    /// It has lines under it.
    parent: bool,
}

pub struct Text {
    title: String,
    /// Two columns; a line with only the first one is a heading.
    lines: Vec<(String, String)>,
    typed: String,
    top: Cell<usize>,
}

impl Text {
    pub fn new(title: &str, lines: Vec<(String, String)>) -> Text {
        Text { title: title.to_string(), lines, typed: String::new(), top: Cell::new(0) }
    }

    fn shown(&self) -> Vec<&(String, String)> {
        if self.typed.is_empty() {
            return self.lines.iter().collect();
        }
        self.lines.iter().filter(|l| !(l.1.is_empty() && !l.0.is_empty()) && has(&format!("{} {}", l.0, l.1), &self.typed)).collect()
    }
}

pub struct Menu {
    title: String,
    /// Key, words, command. An empty command is a gap.
    items: Vec<(char, String, String)>,
    sel: usize,
    /// At the pane's middle, or above the window's name in the status bar.
    pane: bool,
}

/// Every word of `typed` is somewhere in `hay`.
fn has(hay: &str, typed: &str) -> bool {
    let hay = hay.to_lowercase();
    typed.to_lowercase().split_whitespace().all(|w| hay.contains(w))
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
    t.push('…');
    t
}

/// The end of a path matters most.
fn clip_left(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if len <= n {
        return s.to_string();
    }
    format!("…{}", s.chars().skip(len + 1 - n.max(1)).collect::<String>())
}

fn ago(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..=59 => format!("{s}s"),
        s @ 60..=3599 => format!("{}m", s / 60),
        s @ 3600..=86399 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

/// Digits three wide and five high, a bit per cell, for pane numbers and the clock.
const DIGITS: [u16; 10] = [0o75557, 0o26227, 0o71747, 0o71717, 0o55711, 0o74717, 0o74757, 0o71111, 0o75757, 0o75717];

fn big_width(s: &str) -> u16 {
    s.chars().map(|c| if c == ':' { 4 } else { 8 }).sum::<u16>().saturating_sub(2)
}

/// Draws digits and colons as blocks, two columns to a cell.
fn big(scr: &mut Screen, x: u16, y: u16, s: &str, color: C) {
    let mut x = x;
    for ch in s.chars() {
        let (bits, w) = match ch.to_digit(10) {
            Some(d) => (DIGITS[d as usize], 3u16),
            None => (0o01010, 1),
        };
        for row in 0..5u16 {
            for col in 0..w {
                if bits >> ((4 - row) * 3 + (w - 1 - col)) & 1 == 1 {
                    for k in 0..2 {
                        scr.set(x + col * 2 + k, y + row, RC::styled(' ', C::D, color, 0));
                    }
                }
            }
        }
        x += w * 2 + 2;
    }
}

/// How far a list of `n` lines must scroll so that line `i` shows in `h` rows.
fn scrolled(top: usize, i: usize, n: usize, h: usize) -> usize {
    let top = top.min(n.saturating_sub(h));
    if i < top {
        i
    } else if i >= top + h {
        i + 1 - h
    } else {
        top
    }
}

impl Server {
    pub fn open_over(&mut self, cid: u32, over: Over) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.over = Some(over);
        }
        self.dirty_render = true;
    }

    pub fn open_list(&mut self, cid: u32, mut l: List) {
        l.i = self.rows(cid, &l).iter().position(|r| r.at == l.at).unwrap_or(0);
        self.open_over(cid, Over::List(l));
    }

    /// `Ctrl-b f`: the windows with this text in their name, title or on their screen.
    pub fn find_windows(&mut self, cid: u32, text: String) {
        let Some(id) = self.active_pane(cid) else { return };
        let Some((si, wi)) = self.find_pane(id) else { return };
        let mut l = List::new(What::Windows, At::Window(self.sessions[si].windows[wi].id));
        l.screens = true;
        l.typing = true;
        l.typed = text;
        if self.rows(cid, &l).is_empty() {
            return self.flash_to(cid, format!("no window has “{}” in it", l.typed));
        }
        self.narrowed(cid, &mut l);
        self.open_list(cid, l);
    }

    // ---------- what the lists say ----------

    /// What the agents in these panes are doing: the one that matters most, and how many more.
    fn agents_say(&self, panes: &[u32]) -> Option<(u32, String, C)> {
        let rank = |s: Option<State>, seen: bool| match s {
            Some(State::Blocked) => 0,
            Some(State::Error) if !seen => 1,
            Some(State::Done) if !seen => 2,
            Some(State::Working) => 3,
            _ => 4,
        };
        let mut v: Vec<_> = panes.iter().filter_map(|id| self.panes.get(id)?.agent.as_ref().map(|a| (rank(a.state, a.seen), a.since, *id, a))).collect();
        v.sort_by_key(|x| (x.0, x.1, x.2));
        let &(rank, since, id, a) = v.first()?;
        let (mark, word, color) = match (rank, a.state) {
            (0, _) => ("●", "needs you", C::I(3)),
            (_, Some(State::Error)) => ("✗", "stopped with an error", C::I(1)),
            (2, _) => ("✓", "done", C::I(2)),
            (3, _) => ("…", "working", C::I(6)),
            (_, Some(State::Done | State::Idle)) => ("○", "idle", C::I(8)),
            _ => ("○", "running", C::I(8)),
        };
        let mut s = format!("{mark} {} {word} {}", a.kind, ago(since.elapsed()));
        if v.len() > 1 {
            s += &format!(" +{}", v.len() - 1);
        }
        if let Some(m) = a.msg.as_ref().filter(|m| rank < 4 && !m.trim().is_empty()) {
            s += &format!(": {}", m.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        Some((id, s, color))
    }

    /// The program in a pane with no agent.
    fn runs(&self, id: u32) -> String {
        let shell = || crate::procinfo::program_name(&crate::shell::user_shell());
        self.panes.get(&id).map(|p| p.fg.as_ref().map(|f| f.name.clone()).unwrap_or_else(shell)).unwrap_or_default()
    }

    /// The pane that stands for a window: the one whose agent matters most, else the active one.
    fn main_pane(&self, w: &Window) -> u32 {
        match self.agents_say(&w.layout.leaves()) {
            Some((id, _, c)) if c != C::I(8) => id,
            _ => w.active,
        }
    }

    fn window_row(&self, si: usize, wi: usize, name: String) -> Row {
        let s = &self.sessions[si];
        let w = &s.windows[wi];
        let leaves = w.layout.leaves();
        let id = self.main_pane(w);
        let (state, color) = match self.agents_say(&leaves) {
            Some((_, t, c)) => (t, c),
            None => (self.runs(id), C::I(8)),
        };
        let panes = if leaves.len() > 1 { format!("  ({} panes)", leaves.len()) } else { String::new() };
        let more = self.panes.get(&id).map(|p| tilde(&p.cwd)).unwrap_or_default();
        Row { at: At::Window(w.id), name: format!("{name}{panes}"), more, state, color, parent: leaves.len() > 1 }
    }

    /// What typed words are looked for in: everything a window shows or is called.
    fn window_hay(&self, si: usize, wi: usize, screens: bool) -> String {
        let s = &self.sessions[si];
        let w = &s.windows[wi];
        let mut t = format!("{} {wi}:{} ", s.name, self.window_name(w));
        for p in w.layout.leaves().iter().filter_map(|id| self.panes.get(id)) {
            t += &format!("{} {} {} %{} ", tilde(&p.cwd), p.title, p.label.as_deref().unwrap_or(""), p.id);
            t += &self.agents_say(&[p.id]).map(|a| a.1).unwrap_or_else(|| self.runs(p.id));
            t.push(' ');
            if screens {
                t += &p.capture(p.rows as usize);
            }
        }
        t
    }

    fn rows(&self, cid: u32, l: &List) -> Vec<Row> {
        let mut out = vec![];
        let plain = |at: At, name: String, more: String, state: String| Row { at, name, more, state, color: C::D, parent: false };
        match l.what {
            What::Clients => {
                let mut cs: Vec<_> = self.clients.values().filter(|c| c.attached).collect();
                cs.sort_by_key(|c| c.id);
                for c in cs {
                    let name = format!("{}{}", if c.tty.is_empty() { "a terminal" } else { &c.tty }, if c.id == cid { " (this one)" } else { "" });
                    if has(&format!("{name} {}", c.session), &l.typed) {
                        out.push(plain(At::Client(c.id), name, format!("session {}", c.session), format!("{}x{}", c.cols, c.rows)));
                    }
                }
            }
            What::Buffers => {
                for (name, data) in &self.buffers {
                    let text = data.split_whitespace().collect::<Vec<_>>().join(" ");
                    if has(&format!("{name} {text}"), &l.typed) {
                        let size = match data.lines().count() {
                            0 | 1 => format!("{} characters", data.chars().count()),
                            n => format!("{n} lines"),
                        };
                        out.push(plain(At::Buffer(name.clone()), name.clone(), size, text.chars().take(400).collect()));
                    }
                }
            }
            What::Windows | What::Sessions => {
                for (si, s) in self.sessions.iter().enumerate() {
                    let at = At::Session(s.id);
                    let narrowed = !l.typed.trim().is_empty();
                    let hits: Vec<usize> = (0..s.windows.len()).filter(|&wi| !narrowed || has(&self.window_hay(si, wi, l.screens), &l.typed)).collect();
                    let open = l.open(&at);
                    if !(narrowed && (l.what == What::Windows || hits.is_empty())) {
                        let seen = self.clients.values().filter(|c| c.attached && c.session == s.name).count();
                        let n = s.windows.len();
                        let panes: Vec<u32> = s.windows.iter().flat_map(|w| w.layout.leaves()).collect();
                        let count = |st: State, unseen: bool| {
                            panes.iter().filter_map(|id| self.panes.get(id)?.agent.as_ref()).filter(|a| a.state == Some(st) && !(unseen && a.seen)).count()
                        };
                        let (ask, done, work) = (count(State::Blocked, false), count(State::Done, true), count(State::Working, false));
                        let says = [(ask, "● ", "needs you"), (done, "✓ ", "done"), (work, "… ", "working")];
                        let state = says.iter().filter(|x| x.0 > 0).map(|x| format!("{}{} {}", x.1, x.0, x.2)).collect::<Vec<_>>().join("  ");
                        out.push(Row {
                            at: at.clone(),
                            name: format!("{} {}", if open { "▾" } else { "▸" }, s.name),
                            more: format!("{n} window{}{}", if n == 1 { "" } else { "s" }, if seen > 0 { ", attached" } else { "" }),
                            state,
                            color: if ask > 0 { C::I(3) } else if done > 0 { C::I(2) } else { C::I(6) },
                            parent: true,
                        });
                    }
                    if !open && !(narrowed && l.what == What::Windows) || narrowed && l.what == What::Sessions {
                        continue;
                    }
                    for wi in hits {
                        let w = &s.windows[wi];
                        let flags = format!(
                            "{}{}{}{}",
                            if wi == s.active { "*" } else { "" },
                            if w.bell { "!" } else { "" },
                            if self.marked.is_some_and(|m| w.layout.contains(m)) { "M" } else { "" },
                            if w.zoomed { "Z" } else { "" }
                        );
                        let indent = if narrowed { format!("{}  ", s.name) } else { "    ".into() };
                        out.push(self.window_row(si, wi, format!("{indent}{wi}: {}{flags}", self.window_name(w))));
                        if !l.open(&At::Window(w.id)) || w.layout.leaves().len() < 2 {
                            continue;
                        }
                        for (pi, id) in w.layout.leaves().into_iter().enumerate() {
                            let Some(p) = self.panes.get(&id) else { continue };
                            let (state, color) = self.agents_say(&[id]).map(|a| (a.1, a.2)).unwrap_or_else(|| (self.runs(id), C::I(8)));
                            let name = format!("        {pi}: {}{}", clip(&p.title, 24), if id == w.active { "*" } else { "" });
                            out.push(Row { at: At::Pane(id), name, more: tilde(&p.cwd), state, color, parent: false });
                        }
                    }
                }
            }
        }
        out
    }

    // ---------- keys ----------

    /// A key while something is open over the window. `false`: it closed, and the key is still
    /// to be used.
    pub fn over_key(&mut self, cid: u32, key: Key) -> bool {
        let Some(over) = self.clients.get_mut(&cid).and_then(|c| c.over.take()) else { return false };
        self.dirty_render = true;
        let quit = matches!(key, Key::Esc | Key::Ctrl('c') | Key::Ctrl('g'));
        match over {
            _ if quit => true,
            Over::List(l) => {
                self.list_key(cid, l, key);
                true
            }
            Over::Text(t) => {
                self.text_key(cid, t, key);
                true
            }
            Over::Menu(m) => {
                self.menu_key(cid, m, key);
                true
            }
            Over::Numbers(_) => {
                let n = match key {
                    Key::Char(c) if c.is_ascii_digit() => c as usize - '0' as usize,
                    Key::Char(c) if c.is_ascii_lowercase() => c as usize - 'a' as usize + 10,
                    _ => return false,
                };
                if let Some(s) = self.session_index(cid).map(|si| &self.sessions[si]) {
                    if let Some(&id) = s.windows[s.active].layout.leaves().get(n) {
                        self.focus_pane(id);
                    }
                }
                true
            }
            Over::Clock(_) => true,
        }
    }

    fn list_key(&mut self, cid: u32, mut l: List, key: Key) {
        let rows = self.rows(cid, &l);
        let n = rows.len();
        l.i = rows.iter().position(|r| r.at == l.at).unwrap_or(l.i.min(n.saturating_sub(1)));
        let page = self.clients.get(&cid).map(|c| c.rows as usize / 2).unwrap_or(10).saturating_sub(3).max(1);
        // tmux's letters, until `/` starts typing.
        let key = match key {
            Key::Char(c) if !l.typing => match c {
                'j' => Key::Down,
                'k' => Key::Up,
                'h' => Key::Left,
                'l' => Key::Right,
                'g' => Key::Home,
                'G' => Key::End,
                'x' => Key::Delete,
                '/' | 'f' => {
                    l.typing = true;
                    return self.open_over(cid, Over::List(l));
                }
                c if c.is_ascii_digit() || c == 'q' => key,
                _ => Key::Other,
            },
            k => k,
        };
        let at = rows.get(l.i).map(|r| r.at.clone());
        let go = |l: &mut List, i: usize| {
            l.i = i.min(n.saturating_sub(1));
            l.moved = true;
        };
        match key {
            Key::Up | Key::Ctrl('p') if n > 0 => {
                let i = (l.i + n - 1) % n;
                go(&mut l, i)
            }
            Key::Down | Key::Ctrl('n') if n > 0 => {
                let i = (l.i + 1) % n;
                go(&mut l, i)
            }
            Key::PgUp => {
                let i = l.i.saturating_sub(page);
                go(&mut l, i)
            }
            Key::PgDn => {
                let i = l.i + page;
                go(&mut l, i)
            }
            Key::Home => go(&mut l, 0),
            Key::End => go(&mut l, n),
            Key::Right => {
                if let Some(r) = rows.get(l.i) {
                    if r.parent && l.typed.trim().is_empty() && !l.open(&r.at) {
                        l.flip(r.at.clone());
                    } else {
                        let i = l.i + 1;
                        go(&mut l, i);
                    }
                }
            }
            Key::Left => {
                // An open line closes; any other goes to the line it is under, and that closes.
                let depth = |a: &At| match a {
                    At::Session(_) => 0,
                    At::Window(_) => 1,
                    _ => 2,
                };
                if let Some(at) = at.filter(|_| l.typed.trim().is_empty() && matches!(l.what, What::Windows | What::Sessions)) {
                    let i = if l.open(&at) { Some(l.i) } else { (0..l.i).rev().find(|&i| depth(&rows[i].at) < depth(&at)) };
                    if let Some(i) = i {
                        l.flip(rows[i].at.clone());
                        go(&mut l, i);
                    }
                }
            }
            Key::Enter => {
                match at {
                    Some(at) => self.choose(cid, at),
                    None => self.open_over(cid, Over::List(l)),
                }
                return;
            }
            Key::Delete | Key::Ctrl('x') => {
                let r = match at {
                    Some(At::Session(id)) => self.ask(cid, words(&format!("kill-session -t ${id}"))),
                    Some(At::Window(id)) => self.ask(cid, words(&format!("kill-window -t @{id}"))),
                    Some(At::Pane(id)) => self.ask(cid, words(&format!("kill-pane -t %{id}"))),
                    Some(At::Buffer(name)) => {
                        self.buffers.retain(|b| b.0 != name);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                if let Err(e) = r {
                    self.flash_to(cid, e);
                }
            }
            Key::Char(c) if l.typed.is_empty() && c.is_ascii_digit() => {
                if let Some(r) = rows.get(c as usize - '0' as usize) {
                    return self.choose(cid, r.at.clone());
                }
            }
            Key::Char('q') if l.typed.is_empty() => return,
            Key::Char(' ') if l.typed.is_empty() => {}
            Key::Char(c) => {
                l.typed.push(c);
                self.narrowed(cid, &mut l);
            }
            Key::Backspace if l.typed.is_empty() => {}
            Key::Backspace | Key::Ctrl('u' | 'w') => {
                match key {
                    Key::Backspace => drop(l.typed.pop()),
                    Key::Ctrl('w') => l.typed = l.typed.trim_end().rsplit_once(' ').map(|x| format!("{} ", x.0)).unwrap_or_default(),
                    _ => l.typed.clear(),
                }
                self.narrowed(cid, &mut l);
            }
            _ => {}
        }
        if l.moved {
            if let Some(r) = self.rows(cid, &l).get(l.i) {
                l.at = r.at.clone();
            }
        }
        self.open_over(cid, Over::List(l));
    }

    /// After typing: stays on a line you chose if it is still there, else on the first one that
    /// isn't where you are already.
    fn narrowed(&mut self, cid: u32, l: &mut List) {
        let rows = self.rows(cid, l);
        if let Some(i) = rows.iter().position(|r| l.moved && r.at == l.at) {
            l.i = i;
            return;
        }
        l.moved = false;
        let here = self.active_pane(cid).and_then(|id| self.find_pane(id)).map(|(si, wi)| At::Window(self.sessions[si].windows[wi].id));
        let elsewhere = |r: &Row| !l.typed.is_empty() && Some(&r.at) != here.as_ref();
        let at_home = |r: &Row| l.typed.is_empty() && Some(&r.at) == here.as_ref();
        l.i = rows.iter().position(|r| elsewhere(r) || at_home(r)).unwrap_or(0);
        if let Some(r) = rows.get(l.i) {
            l.at = r.at.clone();
        }
    }

    /// Text pasted while a list or a text is open.
    pub fn over_paste(&mut self, cid: u32, text: &str) {
        let Some(over) = self.clients.get_mut(&cid).and_then(|c| c.over.take()) else { return };
        let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
        match over {
            Over::List(mut l) => {
                l.typing = true;
                l.typed += &text;
                self.narrowed(cid, &mut l);
                self.open_over(cid, Over::List(l));
            }
            Over::Text(mut t) => {
                t.typed += &text;
                self.open_over(cid, Over::Text(t));
            }
            o => self.open_over(cid, o),
        }
    }

    /// Enter on a line of a list.
    fn choose(&mut self, cid: u32, at: At) {
        let gone = "that is gone already";
        match at {
            At::Session(id) => match self.sessions.iter().find(|s| s.id == id).map(|s| s.windows[s.active].active) {
                Some(p) => self.go_to_pane(cid, p),
                None => self.flash_to(cid, gone.into()),
            },
            At::Window(id) => match self.sessions.iter().flat_map(|s| &s.windows).find(|w| w.id == id).map(|w| w.active) {
                Some(p) => self.go_to_pane(cid, p),
                None => self.flash_to(cid, gone.into()),
            },
            At::Pane(id) if self.panes.contains_key(&id) => self.go_to_pane(cid, id),
            At::Pane(_) => self.flash_to(cid, gone.into()),
            At::Client(id) => self.detach(id, "detached"),
            At::Buffer(name) => {
                let cmd = ["paste-buffer", "-p", "-b", &name].map(String::from);
                if let Err(e) = self.tmux_for(cid, &cmd) {
                    self.flash_to(cid, e);
                }
            }
        }
    }

    fn text_key(&mut self, cid: u32, mut t: Text, key: Key) {
        let n = t.shown().len();
        let h = self.clients.get(&cid).map(|c| c.rows as usize).unwrap_or(24).saturating_sub(3).max(1);
        let end = n.saturating_sub(h);
        let top = t.top.get().min(end);
        t.top.set(match key {
            Key::Up | Key::Ctrl('p') => top.saturating_sub(1),
            Key::Down | Key::Ctrl('n') => (top + 1).min(end),
            Key::PgUp => top.saturating_sub(h - 1),
            Key::PgDn => (top + h - 1).min(end),
            Key::Char(' ') if t.typed.is_empty() => (top + h - 1).min(end),
            Key::Home => 0,
            Key::End => end,
            _ => top,
        });
        match key {
            Key::Enter => return,
            Key::Char('q') if t.typed.is_empty() => return,
            Key::Char(' ') if t.typed.is_empty() => {}
            Key::Char(c) => {
                t.typed.push(c);
                t.top.set(0);
            }
            Key::Backspace => drop(t.typed.pop()),
            Key::Ctrl('u') => t.typed.clear(),
            _ => {}
        }
        self.open_over(cid, Over::Text(t));
    }

    // ---------- menus ----------

    /// `Ctrl-b <`: what can be done with this window.
    pub fn window_menu(&mut self, cid: u32) {
        let Some(s) = self.session_index(cid).map(|si| &self.sessions[si]) else { return };
        let w = &s.windows[s.active];
        let id = w.id;
        let mut v: Vec<(char, &str, String)> = vec![];
        if s.windows.len() > 1 {
            v.push(('l', "move it to the left", format!("swap-window -s @{id} -t :-1")));
            v.push(('r', "move it to the right", format!("swap-window -s @{id} -t :+1")));
        }
        if self.marked.is_some_and(|m| !w.layout.contains(m)) {
            v.push(('s', "swap it with the marked one", "swap-window".into()));
        }
        v.push(('n', "rename it", "command-prompt rename-window".into()));
        v.push((' ', "", String::new()));
        v.push(('w', "new window after it", "new-window -a".into()));
        v.push(('W', "new window at the end", "new-window".into()));
        v.push((' ', "", String::new()));
        v.push(('R', "stop what runs in it, and start again", format!("confirm-before respawn-window -k -t @{id}")));
        v.push(('X', "close it", format!("confirm-before kill-window -t @{id}")));
        self.open_menu(cid, &format!("window {}: {}", s.active, self.window_name(w)), v, false);
    }

    /// `Ctrl-b >`: what can be done with this pane.
    pub fn pane_menu(&mut self, cid: u32) {
        let Some(s) = self.session_index(cid).map(|si| &self.sessions[si]) else { return };
        let w = &s.windows[s.active];
        let id = w.active;
        let many = w.layout.leaves().len() > 1;
        let mut v: Vec<(char, &str, String)> = vec![];
        v.push(('h', "split side by side", format!("split-window -h -t %{id}")));
        v.push(('v', "split stacked", format!("split-window -v -t %{id}")));
        v.push((' ', "", String::new()));
        if many {
            v.push(('u', "swap with the pane before", format!("swap-pane -U -t %{id}")));
            v.push(('d', "swap with the pane after", format!("swap-pane -D -t %{id}")));
        }
        if self.marked.is_some_and(|m| m != id) {
            v.push(('s', "swap with the marked pane", "swap-pane".into()));
        }
        v.push(('m', if self.marked == Some(id) { "take the mark off" } else { "mark it" }, format!("select-pane -m -t %{id}")));
        if many {
            v.push(('z', if w.zoomed { "back to its size" } else { "fill the window" }, format!("resize-pane -Z -t %{id}")));
        }
        v.push((' ', "", String::new()));
        v.push(('R', "stop what runs in it, and start again", format!("confirm-before respawn-pane -k -t %{id}")));
        v.push(('X', "close it", format!("confirm-before kill-pane -t %{id}")));
        let i = w.layout.leaves().iter().position(|&x| x == id).unwrap_or(0);
        self.open_menu(cid, &format!("pane {i}"), v, true);
    }

    fn open_menu(&mut self, cid: u32, title: &str, items: Vec<(char, &str, String)>, pane: bool) {
        let items = items.into_iter().map(|(k, w, c)| (k, w.to_string(), c)).collect();
        self.open_over(cid, Over::Menu(Menu { title: title.to_string(), items, sel: 0, pane }));
    }

    fn menu_key(&mut self, cid: u32, mut m: Menu, key: Key) {
        let n = m.items.len();
        let step = |mut i: usize, by: usize| loop {
            i = (i + by) % n;
            if !m.items[i].2.is_empty() {
                return i;
            }
        };
        let pick = match key {
            Key::Up | Key::Ctrl('p') => {
                m.sel = step(m.sel, n - 1);
                None
            }
            Key::Down | Key::Tab | Key::Ctrl('n') => {
                m.sel = step(m.sel, 1);
                None
            }
            Key::Enter => Some(m.sel),
            Key::Char(c) => match m.items.iter().position(|i| !i.2.is_empty() && i.0 == c) {
                Some(i) => Some(i),
                None if c == 'q' => return,
                None => None,
            },
            _ => None,
        };
        match pick {
            Some(i) => {
                let cmd = m.items[i].2.clone();
                self.run_line(cid, &cmd);
            }
            None => self.open_over(cid, Over::Menu(m)),
        }
    }

    // ---------- mouse ----------

    /// The mouse over a list, a text or a menu. `wheel`: up or down; else a left press.
    /// `false`: the press was for the window below.
    pub fn over_mouse(&mut self, cid: u32, x: u16, y: u16, wheel: Option<bool>) -> bool {
        let Some(c) = self.clients.get(&cid) else { return false };
        let rows = c.rows;
        if let Some(up) = wheel {
            for _ in 0..3 {
                // Not around the end: the wheel stops there.
                let edge = match &c_over(self, cid) {
                    Some(Over::List(l)) => (up && l.i == 0) || (!up && l.i + 1 >= self.rows(cid, l).len()),
                    Some(Over::Text(_)) => false,
                    _ => true,
                };
                if !edge {
                    self.over_key(cid, if up { Key::Up } else { Key::Down });
                }
            }
            return true;
        }
        self.dirty_render = true;
        match c_over(self, cid) {
            Some(Over::List(l)) if y < rows - 1 => {
                let list = self.rows(cid, l);
                let (h, _) = list_height(rows - 1, self.full_len(cid, l));
                if y == 0 || y > h as u16 {
                    return true;
                }
                let i = l.top.get() + y as usize - 1;
                let Some(at) = list.get(i).map(|r| r.at.clone()) else { return true };
                let again = at == l.at;
                if again {
                    self.over_key(cid, Key::Enter);
                } else if let Some(Over::List(l)) = self.clients.get_mut(&cid).and_then(|c| c.over.as_mut()) {
                    l.i = i;
                    l.at = at;
                    l.moved = true;
                }
                true
            }
            Some(Over::Text(_)) if y < rows - 1 => true,
            Some(Over::Menu(m)) => {
                let r = self.menu_rect(cid, m);
                let i = (y as usize).wrapping_sub(r.y as usize + 1);
                let hit = r.contains(x, y) && m.items.get(i).is_some_and(|it| !it.2.is_empty());
                match (hit, self.clients.get_mut(&cid).and_then(|c| c.over.as_mut())) {
                    (true, Some(Over::Menu(m))) => {
                        m.sel = i;
                        self.over_key(cid, Key::Enter);
                    }
                    _ if !r.contains(x, y) => self.clients.get_mut(&cid).unwrap().over = None,
                    _ => {}
                }
                true
            }
            _ => {
                self.clients.get_mut(&cid).unwrap().over = None;
                false
            }
        }
    }

    /// How many lines a list has before typing narrows it: its height goes by this, so the box
    /// stays still while you type.
    fn full_len(&self, cid: u32, l: &List) -> usize {
        if l.typed.is_empty() {
            return self.rows(cid, l).len();
        }
        let all = List { typed: String::new(), flipped: l.flipped.clone(), at: l.at.clone(), top: Cell::new(0), ..*l };
        self.rows(cid, &all).len()
    }

    /// Pane numbers go away by themselves, and the clock moves on. `true`: draw again.
    pub fn over_tick(&mut self) -> bool {
        let show = self.option_ms("display-panes-time");
        let mut again = false;
        for c in self.clients.values_mut() {
            match &c.over {
                Some(Over::Numbers(t)) if t.elapsed() > show => c.over = None,
                Some(Over::Clock(t)) if *t != clock() => c.over = Some(Over::Clock(clock())),
                _ => continue,
            }
            again = true;
        }
        again
    }

    // ---------- drawing ----------

    pub fn over_help(&self, o: &Over) -> String {
        match o {
            Over::List(l) => match l.what {
                What::Clients => " ↑↓ choose · Enter detach it · Esc close ".into(),
                What::Buffers => " ↑↓ choose · Enter paste · type to narrow · Del forget · Esc close ".into(),
                _ if !l.typing => " ↑↓ choose · Enter go · / narrow · → open · x close it · q quit ".into(),
                _ => " ↑↓ choose · Enter go · type to narrow · → open · Ctrl-x close it · Esc ".into(),
            },
            Over::Text(_) => " ↑↓ PgUp PgDn scroll · type to narrow · Esc close ".into(),
            Over::Menu(_) => " ↑↓ choose · Enter or its letter · Esc close ".into(),
            Over::Numbers(_) => " type a pane's number to go there ".into(),
            Over::Clock(_) => " any key closes the clock ".into(),
        }
    }

    pub fn draw_over(&self, scr: &mut Screen, cid: u32, w: &Window, rects: &[(u32, Rect)]) {
        let Some(c) = self.clients.get(&cid) else { return };
        let full = Rect { x: 0, y: 0, w: c.cols, h: c.rows.saturating_sub(1) };
        match &c.over {
            Some(Over::List(l)) if full.w >= 24 && full.h >= 4 => self.draw_list(scr, cid, l, full),
            Some(Over::Text(t)) if full.w >= 24 && full.h >= 4 => draw_text(scr, t, full),
            Some(Over::Menu(m)) => {
                let r = self.menu_rect(cid, m);
                scr.frame(r, C::I(6));
                scr.text(r.x + 2, r.y, &format!(" {} ", clip(&m.title, r.w.saturating_sub(6) as usize)), C::I(6), C::D, A_BOLD);
                for (i, (key, words, cmd)) in m.items.iter().enumerate() {
                    let y = r.y + 1 + i as u16;
                    if y + 1 >= r.y + r.h {
                        break;
                    }
                    if cmd.is_empty() {
                        for x in r.x + 1..r.x + r.w - 1 {
                            scr.set(x, y, RC::styled('─', C::I(8), C::D, 0));
                        }
                        continue;
                    }
                    let ink = Ink::new(i == m.sel);
                    for x in r.x + 1..r.x + r.w - 1 {
                        scr.set(x, y, RC::styled(' ', C::D, ink.bg(), 0));
                    }
                    scr.text(r.x + 2, y, &clip(words, r.w.saturating_sub(8) as usize), ink.fg(C::D), ink.bg(), 0);
                    scr.text(r.x + r.w - 4, y, &key.to_string(), ink.fg(C::I(6)), ink.bg(), A_BOLD);
                }
            }
            Some(Over::Numbers(_)) => {
                for (i, id) in w.layout.leaves().into_iter().enumerate() {
                    let Some(&(_, r)) = rects.iter().find(|r| r.0 == id) else { continue };
                    let color = if id == w.active { C::I(1) } else { C::I(4) };
                    let key = if i < 10 { i.to_string() } else { ((b'a' + (i - 10).min(25) as u8) as char).to_string() };
                    let (bw, size) = (big_width(&i.to_string()), format!("{}x{}", r.w, r.h));
                    if r.w > bw + 1 && r.h >= 6 {
                        big(scr, r.x + (r.w - bw) / 2, r.y + (r.h - 5) / 2, &i.to_string(), color);
                    } else {
                        scr.text(r.x + r.w / 2, r.y + r.h / 2, &i.to_string(), C::I(0), color, A_BOLD);
                    }
                    if r.w as usize > size.len() + 6 {
                        scr.text(r.x + r.w - size.len() as u16, r.y, &size, color, C::D, 0);
                        if i >= 10 {
                            scr.text(r.x, r.y, &format!(" {key} "), C::I(0), color, A_BOLD);
                        }
                    }
                }
            }
            Some(Over::Clock(_)) => {
                let Some(&(_, r)) = rects.iter().find(|r| r.0 == w.active) else { return };
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        scr.set(x, y, RC::styled(' ', C::D, C::D, 0));
                    }
                }
                let (t, bw) = (clock(), big_width("00:00"));
                if r.w > bw && r.h >= 5 {
                    big(scr, r.x + (r.w - bw) / 2, r.y + (r.h - 5) / 2, &t, C::I(4));
                } else {
                    scr.text(r.x + r.w.saturating_sub(5) / 2, r.y + r.h / 2, &t, C::I(4), C::D, A_BOLD);
                }
            }
            _ => {}
        }
    }

    fn draw_list(&self, scr: &mut Screen, cid: u32, l: &List, r: Rect) {
        let rows = self.rows(cid, l);
        let i = rows.iter().position(|x| x.at == l.at).unwrap_or(l.i.min(rows.len().saturating_sub(1)));
        let (h, preview) = list_height(r.h, self.full_len(cid, l));
        let name = match l.what {
            What::Windows if l.screens => "windows with this in them",
            What::Windows => "windows",
            What::Sessions => "sessions",
            What::Clients => "terminals attached",
            What::Buffers => "copied text",
        };
        scr.frame(r, C::I(6));
        let x = scr.text(2, 0, &format!(" {name} "), C::I(6), C::D, A_BOLD);
        if l.typing && !l.typed.is_empty() {
            scr.text(x, 0, &format!("{}▏", clip_left(&l.typed, r.w.saturating_sub(x + 6) as usize)), C::I(3), C::D, A_BOLD);
        } else if l.typing && !crate::config::get().tmux_keys {
            scr.text(x, 0, "type to narrow ", C::I(8), C::D, 0);
        } else if l.typing {
            scr.text(x, 0, "▏", C::I(3), C::D, A_BOLD);
        }
        if rows.is_empty() {
            scr.text(2, 1, &clip(if l.typed.is_empty() { "nothing here" } else { "nothing matches; Backspace widens again" }, r.w as usize - 4), C::I(8), C::D, 0);
        }
        let top = scrolled(l.top.get(), i, rows.len(), h);
        l.top.set(top);
        let inner = r.w as usize - 2;
        let len = |s: &str| s.chars().count();
        let names = rows.iter().map(|r| len(&r.name)).max().unwrap_or(0).min(inner / 2);
        let mores = rows.iter().map(|r| len(&r.more)).max().unwrap_or(0).min(inner / 4);
        for (k, row) in rows.iter().enumerate().skip(top).take(h) {
            let y = 1 + (k - top) as u16;
            let ink = Ink::new(k == i);
            for x in 1..r.w - 1 {
                scr.set(x, y, RC::styled(' ', C::D, ink.bg(), 0));
            }
            let key = if k < 10 && l.typed.is_empty() { format!("({k})") } else { String::new() };
            scr.text(2, y, &key, ink.fg(C::I(8)), ink.bg(), 0);
            let bold = if matches!(row.at, At::Session(_)) { A_BOLD } else { 0 };
            scr.text(6, y, &clip(&row.name, names), ink.fg(C::D), ink.bg(), bold);
            let mut x = 6 + names + 2;
            // On a narrow screen what the agent wants matters more than the folder.
            if inner >= 70 {
                scr.text(x as u16, y, &clip_left(&row.more, mores), ink.fg(C::I(8)), ink.bg(), 0);
                x += mores + 2;
            }
            if x < inner {
                scr.text(x as u16, y, &clip(&row.state, inner - x), ink.fg(row.color), ink.bg(), 0);
            }
        }
        // Under the list: what the chosen window shows right now.
        let Some(y) = preview.then_some(h as u16 + 1) else { return };
        for x in 1..r.w - 1 {
            scr.set(x, y, RC::styled('─', C::I(6), C::D, 0));
        }
        scr.set(0, y, RC::styled('├', C::I(6), C::D, 0));
        scr.set(r.w - 1, y, RC::styled('┤', C::I(6), C::D, 0));
        let window = |w: &Window| self.main_pane(w);
        let pane = match rows.get(i).map(|r| &r.at) {
            Some(At::Session(id)) => self.sessions.iter().find(|s| s.id == *id).map(|s| window(&s.windows[s.active])),
            Some(At::Window(id)) => self.sessions.iter().flat_map(|s| &s.windows).find(|w| w.id == *id).map(window),
            Some(At::Pane(id)) => Some(*id),
            Some(At::Client(id)) => self.active_pane(*id),
            Some(At::Buffer(name)) => {
                let text = self.buffers.iter().find(|b| b.0 == *name).map(|b| b.1.as_str()).unwrap_or("");
                for (k, line) in text.lines().take((r.h - y - 2) as usize).enumerate() {
                    let line: String = line.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
                    scr.text(2, y + 1 + k as u16, &clip(&line, inner - 2), C::D, C::D, 0);
                }
                None
            }
            None => None,
        };
        let Some(p) = pane.and_then(|id| self.panes.get(&id)) else { return };
        scr.text(2, y, &clip(&format!(" %{} {} ", p.id, p.title), inner - 2), C::I(6), C::D, 0);
        let room = Rect { x: 1, y: y + 1, w: r.w - 2, h: r.h - y - 2 };
        let from = (p.last_text_row().map(|l| l + 1).unwrap_or(0)).saturating_sub(room.h as usize);
        render::blit_from(scr, &p.term, room, from, None, None);
    }

    /// Where a menu goes: over the middle of the pane, or above the window's name.
    fn menu_rect(&self, cid: u32, m: &Menu) -> Rect {
        let Some(c) = self.clients.get(&cid) else { return Rect::default() };
        let words = m.items.iter().map(|i| i.1.chars().count()).max().unwrap_or(0).max(m.title.chars().count());
        let (w, h) = ((words as u16 + 9).min(c.cols), (m.items.len() as u16 + 2).min(c.rows.saturating_sub(1)));
        let s = self.session_index(cid).map(|si| &self.sessions[si]);
        let (x, y) = match s {
            Some(s) if m.pane => {
                let win = &s.windows[s.active];
                let rects = Server::window_rects(win, Rect { x: 0, y: 0, w: s.cols, h: s.rows });
                let r = rects.iter().find(|r| r.0 == win.active).map(|r| r.1).unwrap_or_default();
                (r.x + r.w.saturating_sub(w) / 2, r.y + r.h.saturating_sub(h) / 2)
            }
            Some(s) => (c.status_hits.iter().find(|h| h.2 == s.active).map(|h| h.0).unwrap_or(0), c.rows - 1 - h),
            None => (0, 0),
        };
        Rect { x: x.min(c.cols - w), y: y.min((c.rows - 1).saturating_sub(h)), w, h }
    }

    /// For tests: what is open, and what it says.
    pub fn over_json(&self, cid: u32, o: &Over) -> Value {
        match o {
            Over::List(l) => {
                let rows = self.rows(cid, l);
                json!({
                    "kind": "list", "what": format!("{:?}", l.what), "typed": l.typed,
                    "sel": rows.iter().position(|r| r.at == l.at),
                    "rows": rows.iter().map(|r| format!("{} | {} | {}", r.name.trim(), r.more, r.state)).collect::<Vec<_>>(),
                })
            }
            Over::Text(t) => json!({ "kind": "text", "title": t.title, "typed": t.typed, "top": t.top.get(), "lines": t.shown().len() }),
            Over::Menu(m) => json!({ "kind": "menu", "title": m.title, "sel": m.sel, "items": m.items.iter().map(|i| i.1.clone()).collect::<Vec<_>>() }),
            Over::Numbers(_) => json!({ "kind": "numbers" }),
            Over::Clock(t) => json!({ "kind": "clock", "time": t }),
        }
    }
}

fn c_over(srv: &Server, cid: u32) -> Option<&Over> {
    srv.clients.get(&cid).and_then(|c| c.over.as_ref())
}

fn words(s: &str) -> Vec<String> {
    s.split(' ').map(String::from).collect()
}

fn clock() -> String {
    crate::server::local_time(crate::persist::now_ms(), "%H:%M")
}

/// Rows for the list in a box `h` high, and whether the chosen window shows under it.
fn list_height(h: u16, n: usize) -> (usize, bool) {
    let inner = h.saturating_sub(2) as usize;
    if inner < 14 {
        return (inner, false);
    }
    (n.clamp(3, inner / 2), true)
}

/// The colors of a line: the chosen one is black on cyan all along, whatever its colors were.
struct Ink(bool);

impl Ink {
    fn new(chosen: bool) -> Self {
        Ink(chosen)
    }
    fn fg(&self, c: C) -> C {
        if self.0 { C::I(0) } else { c }
    }
    fn bg(&self) -> C {
        if self.0 { C::I(6) } else { C::D }
    }
}

fn draw_text(scr: &mut Screen, t: &Text, r: Rect) {
    scr.frame(r, C::I(6));
    let x = scr.text(2, 0, &format!(" {} ", clip(&t.title, r.w as usize / 2)), C::I(6), C::D, A_BOLD);
    if t.typed.is_empty() {
        scr.text(x, 0, "type to narrow ", C::I(8), C::D, 0);
    } else {
        scr.text(x, 0, &format!("{}▏", clip_left(&t.typed, r.w.saturating_sub(x + 6) as usize)), C::I(3), C::D, A_BOLD);
    }
    let lines = t.shown();
    let (h, inner) = (r.h as usize - 2, r.w as usize - 4);
    let top = t.top.get().min(lines.len().saturating_sub(h));
    t.top.set(top);
    let keys = t.lines.iter().filter(|l| !l.1.is_empty()).map(|l| l.0.chars().count()).max().unwrap_or(0).min(inner / 2);
    for (k, (key, words)) in lines.into_iter().skip(top).take(h).enumerate() {
        let y = 1 + k as u16;
        if words.is_empty() {
            scr.text(2, y, &clip(key, inner), C::I(6), C::D, A_BOLD);
            continue;
        }
        let x = if keys > 0 { 4 + keys } else { 2 };
        scr.text(2, y, &clip(key, keys), C::I(3), C::D, 0);
        let words: String = words.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        scr.text(x as u16, y, &clip(&words, (r.w as usize).saturating_sub(x + 2)), C::D, C::D, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowing_needs_every_word() {
        assert!(has("work 0:api claude needs you", "api CLAUDE"));
        assert!(has("anything", "  "));
        assert!(!has("work 0:api claude", "api codex"));
    }

    #[test]
    fn scrolls_only_as_far_as_needed() {
        assert_eq!(scrolled(0, 3, 20, 5), 0);
        assert_eq!(scrolled(0, 5, 20, 5), 1);
        assert_eq!(scrolled(8, 2, 20, 5), 2);
        assert_eq!(scrolled(18, 19, 20, 5), 15);
        assert_eq!(scrolled(4, 0, 0, 5), 0);
    }

    #[test]
    fn folders_keep_their_end() {
        assert_eq!(clip_left("~/code/api", 20), "~/code/api");
        assert_eq!(clip_left("~/code/very/long/api", 9), "…long/api");
        assert_eq!(clip_left("abcdefghij", 5), "…ghij");
    }
}
