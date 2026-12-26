//! Keyboard and mouse input from a client: the Ctrl-b prefix (tmux keys), scroll mode,
//! mouse wheel, click-to-focus, dragging borders, copying a selection, and the agent inbox.

use alacritty_terminal::grid::Scroll;
use alacritty_terminal::term::TermMode;

use crate::layout::{neighbor, Dir, Rect};
use crate::render::Sel;
use crate::server::{copy_to_clipboard, Confirm, Server};

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Up,
    Down,
    Left,
    Right,
    PgUp,
    PgDn,
    Home,
    End,
    Enter,
    Esc,
    Tab,
    Backspace,
    Other,
}

fn utf8_len(b: u8) -> usize {
    match b {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// Length of the next complete key or escape sequence, or `None` if more bytes are needed.
pub fn token_len(b: &[u8]) -> Option<usize> {
    let c = b[0];
    if c != 0x1b {
        let n = if c >= 0xc0 { utf8_len(c) } else { 1 };
        return (b.len() >= n).then_some(n);
    }
    if b.len() == 1 {
        return Some(1); // a lone Esc key
    }
    match b[1] {
        b'[' => {
            for (j, &x) in b.iter().enumerate().skip(2) {
                if (0x40..=0x7e).contains(&x) {
                    return Some(j + 1);
                }
                if !(0x20..=0x3f).contains(&x) {
                    return Some(j);
                }
            }
            (b.len() > 64).then_some(b.len())
        }
        b']' | b'P' | b'_' => {
            for j in 2..b.len() {
                if b[j] == 0x07 {
                    return Some(j + 1);
                }
                if b[j] == 0x1b && j + 1 < b.len() && b[j + 1] == b'\\' {
                    return Some(j + 2);
                }
            }
            (b.len() > 4096).then_some(b.len())
        }
        b'O' => (b.len() >= 3).then_some(3),
        0x1b => Some(1),
        x if x >= 0xc0 => {
            let n = utf8_len(x);
            (b.len() > n).then_some(1 + n)
        }
        _ => Some(2),
    }
}

pub fn key_of(t: &[u8]) -> Key {
    match t {
        [0x1b] => Key::Esc,
        [b'\r'] | [b'\n'] => Key::Enter,
        [b'\t'] => Key::Tab,
        [0x7f] | [0x08] => Key::Backspace,
        [c] if *c < 0x20 => Key::Ctrl((c + b'a' - 1) as char),
        b"\x1b[A" | b"\x1bOA" => Key::Up,
        b"\x1b[B" | b"\x1bOB" => Key::Down,
        b"\x1b[C" | b"\x1bOC" => Key::Right,
        b"\x1b[D" | b"\x1bOD" => Key::Left,
        b"\x1b[5~" => Key::PgUp,
        b"\x1b[6~" => Key::PgDn,
        b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" => Key::Home,
        b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" => Key::End,
        _ if t.len() > 3 && t.starts_with(b"\x1b[") && t.ends_with(b"u") => kitty_key(&t[2..t.len() - 1]),
        _ => match std::str::from_utf8(t) {
            Ok(s) if s.chars().count() == 1 => Key::Char(s.chars().next().unwrap()),
            _ => Key::Other,
        },
    }
}

/// Keys in the kitty keyboard protocol: `CSI code[:alt] ; mods[:event] u`.
fn kitty_key(body: &[u8]) -> Key {
    let s = String::from_utf8_lossy(body);
    let mut parts = s.split(';');
    let code: u32 = parts.next().and_then(|c| c.split(':').next()).and_then(|c| c.parse().ok()).unwrap_or(0);
    let (mods, event) = match parts.next() {
        Some(m) => {
            let mut it = m.split(':');
            (it.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(1), it.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(1))
        }
        None => (1, 1),
    };
    if event == 3 {
        return Key::Other; // key release
    }
    let m = mods.saturating_sub(1);
    let ctrl = m & 4 != 0;
    let alt = m & 2 != 0;
    match code {
        13 if m == 0 => Key::Enter,
        27 if m == 0 => Key::Esc,
        9 if m == 0 => Key::Tab,
        127 if m == 0 => Key::Backspace,
        c if ctrl && !alt && (97..=122).contains(&c) => Key::Ctrl(c as u8 as char),
        c if m & !1 == 0 && c >= 32 => char::from_u32(c).map(Key::Char).unwrap_or(Key::Other),
        _ => Key::Other,
    }
}

/// keeptty asks the real terminal for the kitty keyboard protocol, so keys like Shift+Enter
/// arrive distinct. Programs that didn't ask for it themselves (Claude Code only turns it
/// on in terminals it recognizes) get the classic bytes instead; Shift+Enter becomes
/// Meta+Enter (ESC CR), which Claude Code and most line editors treat as "new line".
/// Returns `None` for anything that isn't a kitty key report.
pub fn legacy_key(t: &[u8]) -> Option<Vec<u8>> {
    if t.len() < 4 || !t.starts_with(b"\x1b[") || !t.ends_with(b"u") {
        return None;
    }
    let s = std::str::from_utf8(&t[2..t.len() - 1]).ok()?;
    let mut parts = s.split(';');
    let code: u32 = parts.next()?.split(':').next()?.parse().ok()?;
    let (mods, event) = match parts.next() {
        Some(m) => {
            let mut it = m.split(':');
            (it.next()?.parse::<u32>().ok()?, it.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(1))
        }
        None => (1, 1),
    };
    if event == 3 {
        return Some(vec![]); // key release: classic terminals never send these
    }
    let m = mods.saturating_sub(1);
    let (shift, alt, ctrl) = (m & 1 != 0, m & 2 != 0, m & 4 != 0);
    let esc = |mut v: Vec<u8>| {
        if alt {
            v.insert(0, 0x1b);
        }
        v
    };
    Some(match code {
        13 if shift || ctrl || alt => b"\x1b\r".to_vec(),
        13 => b"\r".to_vec(),
        27 => esc(vec![0x1b]),
        9 if shift => b"\x1b[Z".to_vec(),
        9 => esc(vec![b'\t']),
        127 if ctrl => esc(vec![0x08]),
        127 => esc(vec![0x7f]),
        32 if ctrl => esc(vec![0]),
        c if ctrl && (c as u8).is_ascii_alphabetic() && c < 128 => esc(vec![(c as u8).to_ascii_lowercase() & 0x1f]),
        c if ctrl && (64..=95).contains(&c) => esc(vec![(c as u8) & 0x1f]),
        c if c >= 32 && c < 57344 => {
            let ch = char::from_u32(c)?;
            let ch = if shift { ch.to_uppercase().next().unwrap_or(ch) } else { ch };
            let mut b = [0u8; 4];
            esc(ch.encode_utf8(&mut b).as_bytes().to_vec())
        }
        _ => return Some(vec![]),
    })
}

struct Mouse {
    b: u32,
    x: u16,
    y: u16,
    press: bool,
}

fn parse_mouse(t: &[u8]) -> Option<Mouse> {
    let s = std::str::from_utf8(&t[3..t.len() - 1]).ok()?;
    let mut it = s.split(';');
    let b = it.next()?.parse().ok()?;
    let x: u16 = it.next()?.parse().ok()?;
    let y: u16 = it.next()?.parse().ok()?;
    Some(Mouse { b, x: x.saturating_sub(1), y: y.saturating_sub(1), press: t.ends_with(b"M") })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

const PASTE_END: &[u8] = b"\x1b[201~";

impl Server {
    pub fn on_input(&mut self, cid: u32, data: &[u8]) {
        let Some(c) = self.clients.get_mut(&cid) else { return };
        if !c.attached {
            return;
        }
        if let Some(id) = c.passthrough {
            return self.passthrough_input(cid, id, data);
        }
        let mut buf = std::mem::take(&mut c.pending);
        buf.extend_from_slice(data);
        let mut i = 0;
        while i < buf.len() {
            if self.clients.get(&cid).is_some_and(|c| c.paste) {
                match find(&buf[i..], PASTE_END) {
                    Some(pos) => {
                        self.paste_bytes(cid, &buf[i..i + pos]);
                        self.paste_end(cid);
                        i += pos + PASTE_END.len();
                    }
                    None => {
                        // Hold back a possible start of the end marker.
                        let tail = &buf[i..];
                        let keep = (1..PASTE_END.len()).rev().find(|&k| tail.len() >= k && tail.ends_with(&PASTE_END[..k])).unwrap_or(0);
                        let end = buf.len() - keep;
                        self.paste_bytes(cid, &buf[i..end]);
                        if let Some(c) = self.clients.get_mut(&cid) {
                            c.pending = buf[end..].to_vec();
                        }
                        return;
                    }
                }
                continue;
            }
            match token_len(&buf[i..]) {
                Some(n) => {
                    let tok = buf[i..i + n].to_vec();
                    i += n;
                    self.on_token(cid, &tok);
                    if !self.clients.contains_key(&cid) {
                        return;
                    }
                }
                None => {
                    if let Some(c) = self.clients.get_mut(&cid) {
                        c.pending = buf[i..].to_vec();
                    }
                    return;
                }
            }
        }
    }

    fn active_pane(&self, cid: u32) -> Option<u32> {
        let c = self.clients.get(&cid)?;
        let s = self.sessions.iter().find(|s| s.name == c.session)?;
        Some(s.windows[s.active].active)
    }

    fn session_index(&self, cid: u32) -> Option<usize> {
        let c = self.clients.get(&cid)?;
        self.sessions.iter().position(|s| s.name == c.session)
    }

    fn paste_bytes(&mut self, cid: u32, data: &[u8]) {
        if let Some(p) = self.active_pane(cid).and_then(|id| self.panes.get_mut(&id)) {
            p.undo.typed = true;
            p.write(data);
        }
    }

    fn paste_end(&mut self, cid: u32) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.paste = false;
        }
        if let Some(p) = self.active_pane(cid).and_then(|id| self.panes.get(&id)) {
            if p.term.mode().contains(TermMode::BRACKETED_PASTE) {
                p.write(PASTE_END);
            }
        }
    }

    fn on_token(&mut self, cid: u32, tok: &[u8]) {
        if tok.starts_with(b"\x1b[<") && (tok.ends_with(b"M") || tok.ends_with(b"m")) {
            if let Some(m) = parse_mouse(tok) {
                self.on_mouse(cid, m);
            }
            return;
        }
        if tok.starts_with(b"\x1b]") {
            self.on_osc_reply(tok);
            return;
        }
        // Replies to queries we never sent (cursor position, device attributes) are dropped.
        if tok.starts_with(b"\x1b[?") && tok.ends_with(b"c") {
            return;
        }
        if tok == b"\x1b[200~" {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.paste = true;
            }
            if let Some(p) = self.active_pane(cid).and_then(|id| self.panes.get(&id)) {
                if p.term.mode().contains(TermMode::BRACKETED_PASTE) {
                    p.write(tok);
                }
            }
            return;
        }
        if tok == b"\x1b[I" || tok == b"\x1b[O" {
            if let Some(p) = self.active_pane(cid).and_then(|id| self.panes.get(&id)) {
                if p.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                    p.write(tok);
                }
            }
            return;
        }
        let key = key_of(tok);
        let c = self.clients.get_mut(&cid).unwrap();
        if c.prompt.is_some() {
            self.prompt_key(cid, key);
            return;
        }
        if c.results.is_some() && !c.prefix {
            self.results_key(cid, key);
            return;
        }
        if c.undo.is_some() && !c.prefix {
            self.undo_key(cid, key);
            return;
        }
        if let Some(conf) = c.confirm.take() {
            self.dirty_render = true;
            if key == Key::Char('y') || key == Key::Char('Y') {
                match conf {
                    Confirm::KillPane(id) => self.close_pane(id),
                }
            }
            return;
        }
        if c.prefix {
            c.prefix = false;
            self.dirty_render = true;
            self.prefix_command(cid, key, tok);
            return;
        }
        if key == key_of(&[crate::config::prefix_byte()]) {
            c.prefix = true;
            self.dirty_render = true;
            return;
        }
        let Some(id) = self.active_pane(cid) else { return };
        if self.panes.get(&id).is_some_and(|p| p.travel.is_some()) {
            self.travel_key(cid, id, key);
            return;
        }
        if self.panes.get(&id).is_some_and(|p| p.scroll_mode) && self.scroll_key(cid, id, key) {
            self.dirty_render = true;
            return;
        }
        let Some(p) = self.panes.get_mut(&id) else { return };
        if p.offset() > 0 || p.scroll_mode {
            p.term.scroll_display(Scroll::Bottom);
            p.scroll_mode = false;
            self.dirty_render = true;
        }
        if p.sel.take().is_some() {
            self.dirty_render = true;
        }
        if let Some(a) = p.agent.as_mut() {
            if !a.seen {
                a.seen = true;
                self.dirty_render = true;
            }
        }
        p.undo.typed = true;
        let kitty = (p.term.mode().bits() >> 18) & 0x1f;
        match (kitty, legacy_key(tok)) {
            (0, Some(b)) => p.write(&b),
            _ => p.write(tok),
        }
    }

    /// Colors the real terminal reported (answers to OSC 10/11 queries the client sent).
    fn on_osc_reply(&mut self, tok: &[u8]) {
        let s = String::from_utf8_lossy(tok);
        let body = s.trim_start_matches("\x1b]").trim_end_matches('\x07').trim_end_matches("\x1b\\");
        let Some((num, val)) = body.split_once(';') else { return };
        let Some(rgb) = val.strip_prefix("rgb:") else { return };
        let parts: Vec<u8> = rgb
            .split('/')
            .filter_map(|h| u16::from_str_radix(h, 16).ok().map(|v| if h.len() > 2 { (v >> 8) as u8 } else { v as u8 }))
            .collect();
        if parts.len() != 3 {
            return;
        }
        let c = alacritty_terminal::vte::ansi::Rgb { r: parts[0], g: parts[1], b: parts[2] };
        match num {
            "10" => self.fg_rgb = Some(c),
            "11" => self.bg_rgb = Some(c),
            _ => {}
        }
    }

    /// Keys while a pane is scrolled back. Returns false for keys that should leave
    /// scroll mode and go to the program.
    fn scroll_key(&mut self, cid: u32, id: u32, key: Key) -> bool {
        match key {
            Key::Char('/') => {
                self.open_prompt(cid, crate::server::PromptKind::Find(true));
                return true;
            }
            Key::Char('?') => {
                self.open_prompt(cid, crate::server::PromptKind::Find(false));
                return true;
            }
            Key::Char('n') | Key::Char('N') => {
                self.find_again(cid, id, key == Key::Char('N'));
                return true;
            }
            _ => {}
        }
        let Some(p) = self.panes.get_mut(&id) else { return false };
        let page = p.rows as i32 - 2;
        match key {
            Key::Up | Key::Char('k') => p.scroll(1),
            Key::Down | Key::Char('j') => p.scroll(-1),
            Key::PgUp | Key::Char('u') | Key::Ctrl('u') | Key::Ctrl('b') => p.scroll(page),
            Key::PgDn | Key::Char('d') | Key::Ctrl('d') | Key::Ctrl('f') | Key::Char(' ') => p.scroll(-page),
            Key::Home | Key::Char('g') => p.term.scroll_display(Scroll::Top),
            Key::End | Key::Char('G') => p.term.scroll_display(Scroll::Bottom),
            Key::Char('q') | Key::Esc | Key::Enter => {
                p.term.scroll_display(Scroll::Bottom);
                p.scroll_mode = false;
                p.sel = None;
                p.find = None;
            }
            _ => return false,
        }
        true
    }

    fn prefix_command(&mut self, cid: u32, key: Key, tok: &[u8]) {
        let Some(id) = self.active_pane(cid) else { return };
        let Some(si) = self.session_index(cid) else { return };
        let flash = |srv: &mut Server, s: String| {
            if let Some(c) = srv.clients.get_mut(&cid) {
                c.flash(s);
            }
        };
        // Keys bound in config.toml come first.
        let byte = match key {
            Key::Char(c) if c.is_ascii() => Some(c as u8),
            Key::Ctrl(c) if c.is_ascii_lowercase() => Some(c as u8 & 0x1f),
            _ => None,
        };
        let cfg = crate::config::get();
        if let Some(cmd) = byte.and_then(|b| cfg.bind.iter().find(|(k, _)| crate::config::parse_key(k) == Some(b)).map(|(_, v)| v.clone())) {
            let args: Vec<String> = crate::config::split_words(&cmd.replace("{pane}", &format!("%{id}")));
            let v = serde_json::json!({ "args": args, "pane": format!("%{id}"), "cwd": self.pane_cwd(id) });
            let (code, out) = self.command(&v);
            let out = out.trim().to_string();
            if code != 0 || !out.is_empty() {
                flash(self, if out.is_empty() { format!("`{cmd}` failed") } else { out.lines().next().unwrap_or("").to_string() });
            }
            self.dirty_render = true;
            return;
        }
        let prefix = key_of(&[crate::config::prefix_byte()]);
        match key {
            Key::Char('%') | Key::Char('|') => {
                if let Err(e) = self.split(id, Dir::H, None, None) {
                    flash(self, format!("split failed: {e}"));
                }
            }
            Key::Char('"') | Key::Char('-') => {
                if let Err(e) = self.split(id, Dir::V, None, None) {
                    flash(self, format!("split failed: {e}"));
                }
            }
            Key::Char('o') => {
                let w = &self.sessions[si].windows[self.sessions[si].active];
                let leaves = w.layout.leaves();
                let i = leaves.iter().position(|&l| l == id).unwrap_or(0);
                let next = leaves[(i + 1) % leaves.len()];
                self.focus_pane(next);
            }
            Key::Up | Key::Down | Key::Left | Key::Right => {
                let s = &self.sessions[si];
                let w = &s.windows[s.active];
                let rects = Server::window_rects(w, Rect { x: 0, y: 0, w: s.cols, h: s.rows });
                let (dx, dy) = match key {
                    Key::Up => (0, -1),
                    Key::Down => (0, 1),
                    Key::Left => (-1, 0),
                    _ => (1, 0),
                };
                if let Some(n) = neighbor(&rects, id, dx, dy) {
                    self.focus_pane(n);
                }
            }
            Key::Char('c') => {
                let cwd = self.pane_cwd(id);
                if let Err(e) = self.new_window(si, &cwd, None) {
                    flash(self, format!("new window failed: {e}"));
                }
            }
            Key::Char('n') | Key::Char('p') => {
                let s = &mut self.sessions[si];
                let n = s.windows.len();
                s.active = if key == Key::Char('n') { (s.active + 1) % n } else { (s.active + n - 1) % n };
                self.relayout(si);
                self.mark_visible_seen();
            }
            Key::Char(d) if d.is_ascii_digit() => {
                let i = d as usize - '0' as usize;
                if i < self.sessions[si].windows.len() {
                    self.sessions[si].active = i;
                    self.relayout(si);
                    self.mark_visible_seen();
                }
            }
            Key::Char('z') => {
                let s = &mut self.sessions[si];
                let w = &mut s.windows[s.active];
                if w.layout.leaves().len() > 1 {
                    w.zoomed = !w.zoomed;
                    self.relayout(si);
                }
            }
            Key::Char('x') => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.confirm = Some(Confirm::KillPane(id));
                }
            }
            Key::Char('d') => self.detach(cid, "detached"),
            Key::Char('[') | Key::PgUp => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.scroll_mode = true;
                    if key == Key::PgUp {
                        let page = p.rows as i32 - 2;
                        p.scroll(page);
                    }
                }
            }
            Key::Char(' ') => self.inbox_jump(cid),
            Key::Char('/') => self.open_prompt(cid, crate::server::PromptKind::Search),
            Key::Char('t') => self.open_travel(cid, id),
            Key::Char('u') => self.open_undo(cid, id),
            Key::Char('r') => {
                if let Some(p) = self.panes.get_mut(&id) {
                    match p.rerun.take() {
                        Some(cmd) => p.write(format!("{cmd}\r").as_bytes()),
                        None => flash(self, "nothing to run again in this pane".into()),
                    }
                }
            }
            Key::Char('y') => self.copy_last_answer(cid, id),
            Key::Char('S') => self.toggle_share(cid, id),
            Key::Char('s') => {
                if self.sessions.len() > 1 {
                    let next = self.sessions[(si + 1) % self.sessions.len()].name.clone();
                    let (cols, rows) = self.clients.get(&cid).map(|c| (c.cols, c.rows)).unwrap_or((80, 24));
                    if let Some(c) = self.clients.get_mut(&cid) {
                        c.session = next.clone();
                        c.prev = None;
                        c.flash(format!("session {next}"));
                    }
                    self.size_session(&next, cols, rows - 1);
                }
            }
            k if k == prefix => {
                if let Some(p) = self.panes.get(&id) {
                    let kitty = (p.term.mode().bits() >> 18) & 0x1f;
                    let pb = [crate::config::prefix_byte()];
                    p.write(if kitty == 0 { &pb } else { tok });
                }
            }
            Key::Char('?') => flash(
                self,
                "% split │ · \" split ─ · arrows/o move · z zoom · x close · c new window · n p 0-9 windows · [ scroll · Space next agent waiting · y copy Claude's answer · / search everything · t time travel · u undo what an agent changed · r rerun · s session · S share with agents · d detach".into(),
            ),
            Key::Esc | Key::Other => {}
            _ => {
                let p = crate::config::prefix_name();
                flash(self, format!("unknown key after {p} ({p} ? for help)"))
            }
        }
        self.dirty_render = true;
    }

    /// `Ctrl-b Space`: go to the agent that has waited longest for you.
    pub fn inbox_jump(&mut self, cid: u32) {
        let ids = self.inbox();
        let Some(&target) = ids.first() else {
            if let Some(c) = self.clients.get_mut(&cid) {
                c.flash("no agent is waiting for you");
            }
            return;
        };
        let Some((si, _)) = self.find_pane(target) else { return };
        let name = self.sessions[si].name.clone();
        let (cols, rows) = self.clients.get(&cid).map(|c| (c.cols, c.rows)).unwrap_or((80, 24));
        let text = {
            let a = self.panes[&target].agent.as_ref().unwrap();
            format!(
                "→ %{target} {} {}{}{}",
                a.kind,
                a.state.map(|s| s.label()).unwrap_or(""),
                a.msg.as_ref().map(|m| format!(": {m}")).unwrap_or_default(),
                if ids.len() > 1 { format!(" ({} more waiting)", ids.len() - 1) } else { String::new() }
            )
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            if c.session != name {
                c.session = name.clone();
                c.prev = None;
            }
            c.flash(text);
        }
        self.size_session(&name, cols, rows - 1);
        self.focus_pane(target);
    }

    /// `Ctrl-b y`: copy Claude's last answer as clean text, straight from its transcript
    /// (no hard line breaks or indentation from the screen).
    fn copy_last_answer(&mut self, cid: u32, id: u32) {
        let found = self.panes.get(&id).and_then(|p| p.agent.as_ref()).and_then(|a| {
            if a.kind != "claude" {
                return None;
            }
            let sid = a.session_id.clone()?;
            let base = std::path::PathBuf::from(crate::shell::home()).join(".claude/projects");
            let slugs = [
                a.cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>(),
                a.cwd.replace(['/', '.'], "-"),
            ];
            let text = slugs.iter().find_map(|s| std::fs::read_to_string(base.join(s).join(format!("{sid}.jsonl"))).ok())?;
            last_answer(&text)
        });
        let msg = match found {
            Some(t) => {
                copy_to_clipboard(&self.clients, &t);
                format!("copied Claude's last answer ({} chars)", t.chars().count())
            }
            None => "no Claude answer found for this pane".into(),
        };
        if let Some(c) = self.clients.get_mut(&cid) {
            c.flash(msg);
        }
    }

    fn on_mouse(&mut self, cid: u32, m: Mouse) {
        let Some(si) = self.session_index(cid) else { return };
        let (rows, drag, selecting) = {
            let c = &self.clients[&cid];
            (c.rows, c.drag.clone(), c.selecting)
        };
        let wheel = m.b & 64 != 0;
        let motion = m.b & 32 != 0;
        let button = m.b & 3;
        let shift = m.b & 4 != 0;
        let left_press = m.press && !motion && !wheel && button == 0;

        if self.clients[&cid].undo.is_some() {
            if wheel && button < 2 {
                for _ in 0..3 {
                    self.undo_key(cid, if button == 0 { Key::Up } else { Key::Down });
                }
            }
            return;
        }

        if let Some(path) = drag {
            if motion {
                let s = &mut self.sessions[si];
                let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
                let w = &mut s.windows[s.active];
                if let Some(b) = Server::window_borders(w, area).into_iter().find(|b| b.path == path) {
                    let ratio = match b.dir {
                        Dir::H => (m.x.saturating_sub(b.rect.x)) as f32 / (b.rect.w.max(2) - 1) as f32,
                        Dir::V => (m.y.saturating_sub(b.rect.y)) as f32 / (b.rect.h.max(2) - 1) as f32,
                    };
                    if let Some(crate::layout::Node::Split { ratio: r, .. }) = w.layout.at_path(&path) {
                        *r = ratio.clamp(0.05, 0.95);
                    }
                    self.relayout(si);
                }
            } else if !m.press {
                self.clients.get_mut(&cid).unwrap().drag = None;
            }
            return;
        }

        let s = &self.sessions[si];
        let area = Rect { x: 0, y: 0, w: s.cols, h: s.rows };
        let w = &s.windows[s.active];
        let rects = Server::window_rects(w, area);

        if let Some(pid) = selecting {
            let Some(&(_, r)) = rects.iter().find(|x| x.0 == pid) else {
                self.clients.get_mut(&cid).unwrap().selecting = None;
                return;
            };
            let x = m.x.clamp(r.x, r.x + r.w.saturating_sub(1)) - r.x;
            let y = m.y.clamp(r.y, r.y + r.h.saturating_sub(1)) - r.y;
            let Some(p) = self.panes.get_mut(&pid) else { return };
            let line = y as i32 - p.offset() as i32;
            if motion {
                if let Some(sel) = p.sel.as_mut() {
                    sel.b = (line, x);
                }
                self.dirty_render = true;
            } else if !m.press {
                self.clients.get_mut(&cid).unwrap().selecting = None;
                let text = p.sel.filter(|s| s.a != s.b).map(|s| p.selection_text(&s));
                match text {
                    Some(t) if !t.is_empty() => {
                        let n = t.chars().count();
                        copy_to_clipboard(&self.clients, &t);
                        self.clients.get_mut(&cid).unwrap().flash(format!("copied {n} chars"));
                    }
                    _ => p.sel = None,
                }
                self.dirty_render = true;
            }
            return;
        }

        // Status bar: click a window to switch to it.
        if m.y >= rows - 1 {
            if left_press {
                let hit = self.clients[&cid].status_hits.iter().find(|h| m.x >= h.0 && m.x < h.1).map(|h| h.2);
                if let Some(i) = hit {
                    self.sessions[si].active = i;
                    self.relayout(si);
                    self.mark_visible_seen();
                }
            }
            return;
        }
        if left_press {
            let borders = Server::window_borders(w, area);
            let on = borders.iter().find(|b| match b.dir {
                Dir::H => m.x == b.pos && m.y >= b.rect.y && m.y < b.rect.y + b.rect.h,
                Dir::V => m.y == b.pos && m.x >= b.rect.x && m.x < b.rect.x + b.rect.w,
            });
            if let Some(b) = on {
                self.clients.get_mut(&cid).unwrap().drag = Some(b.path.clone());
                return;
            }
        }
        let Some(&(pid, r)) = rects.iter().find(|x| x.1.contains(m.x, m.y)) else { return };
        // The wheel during time travel scrolls the replayed screen.
        if let Some(t) = self.panes.get_mut(&pid).and_then(|p| p.travel.as_mut()).filter(|_| wheel) {
            t.scroll(if m.b & 1 == 0 { 3 } else { -3 });
            self.dirty_render = true;
            return;
        }
        let active = w.active;
        let mode = match self.panes.get(&pid) {
            Some(p) => *p.term.mode(),
            None => return,
        };
        if mode.intersects(TermMode::MOUSE_MODE) && !shift {
            if left_press && pid != active {
                self.focus_pane(pid);
            }
            let held = button != 3;
            let wants = if motion {
                mode.contains(TermMode::MOUSE_MOTION) || (mode.contains(TermMode::MOUSE_DRAG) && held)
            } else {
                true
            };
            if wants {
                let (x, y) = (m.x - r.x + 1, m.y - r.y + 1);
                let seq = if mode.contains(TermMode::SGR_MOUSE) {
                    format!("\x1b[<{};{};{}{}", m.b, x, y, if m.press { 'M' } else { 'm' }).into_bytes()
                } else if x < 223 && y < 223 {
                    let cb = if m.press { m.b } else { 3 | (m.b & !3) };
                    vec![0x1b, b'[', b'M', (32 + cb) as u8, (32 + x) as u8, (32 + y) as u8]
                } else {
                    vec![]
                };
                if let Some(p) = self.panes.get(&pid) {
                    p.write(&seq);
                }
            }
            return;
        }
        if wheel {
            let up = m.b & 1 == 0;
            let Some(p) = self.panes.get_mut(&pid) else { return };
            if mode.contains(TermMode::ALT_SCREEN) {
                // Full-screen programs without mouse support get arrow keys, like most terminals.
                let k: &[u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
                    (true, true) => b"\x1bOA",
                    (true, false) => b"\x1b[A",
                    (false, true) => b"\x1bOB",
                    (false, false) => b"\x1b[B",
                };
                p.write(&k.repeat(3));
            } else if up {
                p.scroll(3);
                p.scroll_mode = true;
            } else {
                p.scroll(-3);
                if p.offset() == 0 {
                    p.scroll_mode = false;
                }
            }
            self.dirty_render = true;
            return;
        }
        if left_press {
            if pid != active {
                self.focus_pane(pid);
            }
            let Some(p) = self.panes.get_mut(&pid) else { return };
            let pt = (m.y as i32 - r.y as i32 - p.offset() as i32, m.x - r.x);
            p.sel = Some(Sel { a: pt, b: pt });
            self.clients.get_mut(&cid).unwrap().selecting = Some(pid);
            self.dirty_render = true;
        }
    }
}

/// The text of Claude's last answer in a transcript (`.jsonl`): every text block written
/// after the last prompt the user typed.
pub fn last_answer(jsonl: &str) -> Option<String> {
    let mut blocks: Vec<String> = vec![];
    for line in jsonl.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        match v["type"].as_str() {
            Some("user") => {
                let c = &v["message"]["content"];
                let typed = c.is_string() || c.as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "text"));
                if typed {
                    blocks.clear();
                }
            }
            Some("assistant") => {
                if let Some(a) = v["message"]["content"].as_array() {
                    for b in a {
                        if b["type"] == "text" {
                            if let Some(t) = b["text"].as_str() {
                                blocks.push(t.to_string());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let t = blocks.join("\n\n");
    (!t.trim().is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key_of(b"\x02"), Key::Ctrl('b'));
        assert_eq!(key_of(b"\x1b[98;5u"), Key::Ctrl('b'));
        assert_eq!(key_of(b"\x1b[98;5:3u"), Key::Other);
        assert_eq!(key_of(b"%"), Key::Char('%'));
        assert_eq!(key_of(b"\x1b[5~"), Key::PgUp);
        assert_eq!(token_len(b"\x1b[<64;10;5Mabc"), Some(11));
        assert_eq!(token_len(b"\x1b[1;"), None);
        assert_eq!(token_len("é".as_bytes()), Some(2));
        assert_eq!(legacy_key(b"\x1b[13;2u"), Some(b"\x1b\r".to_vec()));
        assert_eq!(legacy_key(b"\x1b[27u"), Some(b"\x1b".to_vec()));
        assert_eq!(legacy_key(b"\x1b[99;5u"), Some(vec![3]));
        assert_eq!(legacy_key(b"\x1b[97;3u"), Some(b"\x1ba".to_vec()));
        assert_eq!(legacy_key(b"\x1b[9;2u"), Some(b"\x1b[Z".to_vec()));
        assert_eq!(legacy_key(b"\x1b[A"), None);
    }

    #[test]
    fn last_answer_skips_tool_results() {
        let j = r#"{"type":"user","message":{"content":"hi"}}
{"type":"assistant","message":{"content":[{"type":"text","text":"old"}]}}
{"type":"user","message":{"content":"fix it"}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}
{"type":"assistant","message":{"content":[{"type":"text","text":"Fixed the bug."}]}}"#;
        assert_eq!(last_answer(j).as_deref(), Some("Fixed the bug."));
    }
}
