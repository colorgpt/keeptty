//! M5 inside the app: search everything (`Ctrl-b /`), find in scroll mode (`/ ? n N`),
//! time travel (`Ctrl-b t`) and the usage meter (status bar and title lines).

use std::collections::HashMap;

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::Term;

use crate::history::{self, Hit, Live, Player};
use crate::input::Key;
use crate::pane::Pane;
use crate::persist::now_ms;
use crate::render::{Screen, Sel, A_BOLD, A_INV, C, RC};
use crate::server::{copy_to_clipboard, Item, Msg, Prompt, PromptKind, Results, Server};
use crate::transcripts::THit;

/// What the history archive records about a pane.
pub fn pane_meta(p: &Pane, closed: bool) -> history::Meta {
    let a = p.agent.as_ref();
    history::Meta {
        uid: p.uid.clone(),
        id: p.id,
        cwd: p.cwd.clone(),
        title: p.title.clone(),
        label: p.label.clone(),
        agent: a.map(|a| a.kind.clone()),
        conversations: a.and_then(|a| a.session_id.clone()).into_iter().collect(),
        first: 0,
        last: 0,
        closed,
    }
}

fn tilde(path: &str) -> String {
    let home = crate::shell::home();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// The line to start a find from: just past the edge of what is on screen.
fn start_line<T: EventListener>(term: &Term<T>, up: bool) -> i32 {
    let g = term.grid();
    let off = g.display_offset() as i32;
    if up {
        g.screen_lines() as i32 - off
    } else {
        -off - 1
    }
}

/// Finds `q` from line `from` (exclusive) towards older (`up`) or newer lines, highlights
/// it and scrolls it into view.
fn find_and_show<T: EventListener>(term: &mut Term<T>, sel: &mut Option<Sel>, q: &str, up: bool) -> bool {
    let from = sel.map(|s| s.a.0).unwrap_or_else(|| start_line(term, up));
    let Some((l, col, len)) = history::find_line(term, q, from, up) else { return false };
    *sel = Some(Sel { a: (l, col), b: (l, col + len.saturating_sub(1)) });
    history::show_line(term, l);
    true
}

impl Server {
    /// Live panes, for readers of the history archive.
    pub fn live(&mut self) -> Vec<Live> {
        let dir = self.p.panes.clone();
        self.panes
            .values_mut()
            .filter(|p| !p.no_history)
            .filter_map(|p| {
                let j = p.journal.as_mut()?;
                j.sync();
                Some(Live { uid: p.uid.clone(), id: p.id, gen: j.gen, panes: dir.clone() })
            })
            .collect()
    }

    /// Hands a pane's newest generation to the archive (when it closes).
    pub fn archive_pane(&mut self, p: &mut Pane, closed: bool) {
        let keep = crate::server::keeps(p);
        if let Some(j) = p.journal.as_mut().filter(|_| keep) {
            let fin = j.current();
            self.archiver.save(pane_meta(p, closed), fin);
        }
        self.archiver.meta(pane_meta(p, closed));
    }

    // ---------- usage ----------

    /// The conversation an agent pane is running, if keeptty can tell.
    pub fn convo_of(&self, p: &Pane) -> Option<&crate::transcripts::Convo> {
        let a = p.agent.as_ref()?;
        if let Some(c) = a.session_id.as_ref().and_then(|id| self.usage.convos.get(id)) {
            return Some(c);
        }
        // No id yet: the newest conversation of this kind in this folder, if this is the
        // only such agent pane.
        let same = self.panes.values().filter(|q| q.cwd == p.cwd && q.agent.as_ref().is_some_and(|b| b.kind == a.kind)).count();
        if same != 1 {
            return None;
        }
        self.usage.convos.values().filter(|c| c.cwd == p.cwd && c.kind == a.kind).max_by_key(|c| c.last_ms)
    }

    /// How full the pane's agent context is, in percent.
    pub fn ctx_pct(&self, p: &Pane) -> Option<u64> {
        self.convo_of(p).map(|c| c.ctx_pct())
    }

    /// "≈$4.12 today" for the status bar.
    pub fn usage_text(&self) -> Option<String> {
        let usd = self.usage.today_usd();
        (usd >= 0.005).then(|| format!("≈${usd:.2} today"))
    }

    // ---------- search everything ----------

    pub fn start_search(&mut self, cid: u32, q: String) {
        let live = self.live();
        let home = self.p.home.clone();
        let tx = self.tx.clone();
        if let Some(c) = self.clients.get_mut(&cid) {
            c.results = Some(Results { q: q.clone(), items: Vec::new(), sel: 0, busy: true });
        }
        std::thread::spawn(move || {
            let now = now_ms();
            let hits = history::search(&home, &q, None, 0, &live, 300);
            let convos = crate::transcripts::search(&q, now.saturating_sub(30 * 86_400_000), 200);
            let _ = tx.send(Msg::Found(cid, q, hits, convos));
        });
    }

    pub fn on_found(&mut self, cid: u32, q: String, hits: Vec<Hit>, convos: Vec<THit>) {
        let mut names: HashMap<String, String> = self.panes.values().map(|p| (p.uid.clone(), pane_meta(p, false).name())).collect();
        let metas = history::all_meta(&self.p.home);
        for m in metas {
            names.entry(m.uid.clone()).or_insert_with(|| format!("{} (closed)", m.name()));
        }
        let mut items: Vec<(u64, Item)> = hits
            .into_iter()
            .map(|h| {
                let n = names.get(&h.uid).cloned().unwrap_or_else(|| h.uid.clone());
                (h.ms, Item::Pane(h, n))
            })
            .collect();
        items.extend(convos.into_iter().map(|t| (t.ms, Item::Convo(t))));
        items.sort_by(|a, b| b.0.cmp(&a.0));
        let Some(c) = self.clients.get_mut(&cid) else { return };
        match c.results.as_mut() {
            Some(r) if r.q == q => {
                r.items = items.into_iter().map(|x| x.1).collect();
                r.busy = false;
                r.sel = 0;
            }
            _ => {}
        }
        self.dirty_render = true;
    }

    /// Keys while the status-bar prompt is open.
    pub fn prompt_key(&mut self, cid: u32, key: Key) {
        self.dirty_render = true;
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let Some(pr) = c.prompt.as_mut() else { return };
        match key {
            Key::Char(ch) => pr.text.push(ch),
            Key::Backspace => {
                pr.text.pop();
            }
            Key::Ctrl('u') => pr.text.clear(),
            Key::Esc | Key::Ctrl('c') | Key::Ctrl('g') => c.prompt = None,
            Key::Enter => {
                let pr = c.prompt.take().unwrap();
                let q = pr.text.trim().to_string();
                if q.is_empty() {
                    return;
                }
                match pr.kind {
                    PromptKind::Search => self.start_search(cid, q),
                    PromptKind::Find(up) => {
                        let Some(id) = self.active_pane_of(cid) else { return };
                        if let Some(p) = self.panes.get_mut(&id) {
                            p.find = Some((q.clone(), up));
                            if let Some(t) = p.travel.as_mut() {
                                t.sel = None;
                            } else {
                                p.sel = None;
                            }
                        }
                        if !self.find_in(id, &q, up) {
                            self.flash_to(cid, format!("“{q}” not found {}", if up { "above" } else { "below" }));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub fn open_prompt(&mut self, cid: u32, kind: PromptKind) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.prompt = Some(Prompt { kind, text: String::new() });
        }
        self.dirty_render = true;
    }

    fn flash_to(&mut self, cid: u32, s: String) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.flash(s);
        }
    }

    fn active_pane_of(&self, cid: u32) -> Option<u32> {
        let c = self.clients.get(&cid)?;
        let s = self.sessions.iter().find(|s| s.name == c.session)?;
        Some(s.windows[s.active].active)
    }

    /// Finds the next match in a pane's scrollback (or in its time travel screen).
    pub fn find_in(&mut self, id: u32, q: &str, up: bool) -> bool {
        self.dirty_render = true;
        let Some(p) = self.panes.get_mut(&id) else { return false };
        if let Some(t) = p.travel.as_mut() {
            return find_and_show(&mut t.term, &mut t.sel, q, up);
        }
        p.scroll_mode = true;
        find_and_show(&mut p.term, &mut p.sel, q, up)
    }

    /// `n` / `N` in scroll mode and time travel.
    pub fn find_again(&mut self, cid: u32, id: u32, reverse: bool) {
        let Some((q, up)) = self.panes.get(&id).and_then(|p| p.find.clone()) else {
            self.flash_to(cid, "nothing to find yet: / searches up, ? down".into());
            return;
        };
        let up = up != reverse;
        if !self.find_in(id, &q, up) {
            self.flash_to(cid, format!("no more “{q}” {}", if up { "above" } else { "below" }));
        }
    }

    /// Keys while the search results are open.
    pub fn results_key(&mut self, cid: u32, key: Key) {
        self.dirty_render = true;
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let Some(r) = c.results.as_mut() else { return };
        let n = r.items.len();
        let page = (c.rows as usize).saturating_sub(6).max(1);
        match key {
            Key::Up | Key::Char('k') | Key::Ctrl('p') => r.sel = r.sel.saturating_sub(1),
            Key::Down | Key::Char('j') | Key::Ctrl('n') => r.sel = (r.sel + 1).min(n.saturating_sub(1)),
            Key::PgUp => r.sel = r.sel.saturating_sub(page),
            Key::PgDn => r.sel = (r.sel + page).min(n.saturating_sub(1)),
            Key::Home | Key::Char('g') => r.sel = 0,
            Key::End | Key::Char('G') => r.sel = n.saturating_sub(1),
            Key::Char('/') => {
                c.results = None;
                self.open_prompt(cid, PromptKind::Search);
            }
            Key::Esc | Key::Char('q') | Key::Ctrl('c') => c.results = None,
            Key::Enter => {
                let r = c.results.take().unwrap();
                if let Some(item) = r.items.into_iter().nth(r.sel) {
                    self.open_item(cid, item, &r.q);
                }
            }
            _ => {}
        }
    }

    /// Shows pane `id` to client `cid`, switching session and window if needed.
    pub fn go_to_pane(&mut self, cid: u32, id: u32) {
        let Some((si, _)) = self.find_pane(id) else { return };
        let name = self.sessions[si].name.clone();
        let (cols, rows) = self.clients.get(&cid).map(|c| (c.cols, c.rows)).unwrap_or((80, 24));
        if let Some(c) = self.clients.get_mut(&cid) {
            if c.session != name {
                c.session = name.clone();
                c.prev = None;
            }
        }
        self.size_session(&name, cols, rows - 1);
        self.focus_pane(id);
    }

    fn open_item(&mut self, cid: u32, item: Item, q: &str) {
        match item {
            Item::Pane(h, name) => {
                let live_id = self.panes.values().find(|p| p.uid == h.uid).map(|p| p.id);
                let target = match live_id {
                    Some(id) => {
                        self.go_to_pane(cid, id);
                        id
                    }
                    None => match self.active_pane_of(cid) {
                        Some(id) => id,
                        None => return,
                    },
                };
                let live = self.live();
                let lv = live.iter().find(|l| l.uid == h.uid);
                match Player::open(&self.p.home, &h.uid, lv, name) {
                    Some(mut pl) => {
                        pl.seek(h.ms);
                        pl.reveal(q);
                        if let Some(p) = self.panes.get_mut(&target) {
                            p.find = Some((q.to_string(), true));
                            p.travel = Some(Box::new(pl));
                        }
                    }
                    None => self.flash_to(cid, "that history is gone (older than the history limit)".into()),
                }
            }
            Item::Convo(t) => {
                let running = self.panes.values().find(|p| p.agent.as_ref().and_then(|a| a.session_id.as_deref()) == Some(t.session.as_str())).map(|p| p.id);
                if let Some(id) = running {
                    self.go_to_pane(cid, id);
                    self.flash_to(cid, format!("this conversation is running in %{id}"));
                    return;
                }
                let Some(si) = self.clients.get(&cid).and_then(|c| self.sessions.iter().position(|s| s.name == c.session)) else { return };
                let cwd = if !t.cwd.is_empty() && std::path::Path::new(&t.cwd).is_dir() { t.cwd.clone() } else { crate::shell::home() };
                match self.new_window(si, &cwd, Some(t.resume_cmd())) {
                    Ok(id) => self.flash_to(cid, format!("reopening the conversation in %{id}")),
                    Err(e) => self.flash_to(cid, format!("new window failed: {e}")),
                }
            }
        }
        self.dirty_render = true;
    }

    // ---------- time travel ----------

    /// `Ctrl-b t`: scrub back through the active pane's past.
    pub fn open_travel(&mut self, cid: u32, id: u32) {
        let live = self.live();
        let Some(p) = self.panes.get(&id) else { return };
        let lv = live.iter().find(|l| l.uid == p.uid);
        match Player::open(&self.p.home, &p.uid, lv, pane_meta(p, false).name()) {
            Some(mut pl) => {
                pl.prev();
                if let Some(p) = self.panes.get_mut(&id) {
                    p.travel = Some(Box::new(pl));
                }
            }
            None => self.flash_to(cid, "no history for this pane yet".into()),
        }
        self.dirty_render = true;
    }

    /// Keys during time travel. Every key stays with keeptty.
    pub fn travel_key(&mut self, cid: u32, id: u32, key: Key) {
        self.dirty_render = true;
        let mut msg: Option<String> = None;
        match key {
            Key::Char('/') => return self.open_prompt(cid, PromptKind::Find(true)),
            Key::Char('?') => return self.open_prompt(cid, PromptKind::Find(false)),
            Key::Char('n') => return self.find_again(cid, id, false),
            Key::Char('N') => return self.find_again(cid, id, true),
            _ => {}
        }
        let Some(p) = self.panes.get_mut(&id) else { return };
        let Some(t) = p.travel.as_mut() else { return };
        let page = t.term.grid().screen_lines() as i32 - 2;
        match key {
            Key::Left | Key::Char('h') => {
                if !t.prev() {
                    msg = Some("this is the oldest moment kept".into());
                }
            }
            Key::Right | Key::Char('l') => {
                if !t.next() {
                    msg = Some("this is now · q goes back to the live pane".into());
                }
            }
            Key::Char('[') => t.seek(t.at.saturating_sub(60_000)),
            Key::Char(']') => t.seek(t.at + 60_000),
            Key::Char('{') => t.seek(t.at.saturating_sub(600_000)),
            Key::Char('}') => t.seek(t.at + 600_000),
            Key::Home | Key::Char('g') => {
                let f = t.first();
                t.seek(f);
            }
            Key::End | Key::Char('G') => {
                let l = t.last();
                t.seek(l);
            }
            Key::Up | Key::Char('k') => t.scroll(1),
            Key::Down | Key::Char('j') => t.scroll(-1),
            Key::PgUp | Key::Char('u') | Key::Ctrl('u') | Key::Ctrl('b') => t.scroll(page),
            Key::PgDn | Key::Char('d') | Key::Ctrl('d') | Key::Char(' ') => t.scroll(-page),
            Key::Char('y') => {
                let text = t.screen_text();
                copy_to_clipboard(&self.clients, &text);
                msg = Some(format!("copied this screen ({} lines)", text.lines().count()));
            }
            Key::Char('q') | Key::Esc | Key::Enter | Key::Ctrl('c') => {
                p.travel = None;
                p.find = None;
            }
            _ => msg = Some("time travel: ← → moments · [ ] minute · { } 10 min · g G ends · / find · y copy · q live".into()),
        }
        if let Some(m) = msg {
            self.flash_to(cid, m);
        }
    }

    // ---------- drawing ----------

    /// The search results box, over the window.
    pub fn draw_results(&self, scr: &mut Screen, cid: u32) {
        let Some(c) = self.clients.get(&cid) else { return };
        let Some(r) = &c.results else { return };
        let (cols, rows) = (c.cols, c.rows.saturating_sub(1));
        if cols < 24 || rows < 6 {
            return;
        }
        let (x0, y0, w, h) = (0u16, 0u16, cols, rows);
        let inner = (w - 2) as usize;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let ch = match (x == x0, x == x0 + w - 1, y == y0, y == y0 + h - 1) {
                    (true, _, true, _) => '╭',
                    (_, true, true, _) => '╮',
                    (true, _, _, true) => '╰',
                    (_, true, _, true) => '╯',
                    (_, _, true, _) | (_, _, _, true) => '─',
                    (true, _, _, _) | (_, true, _, _) => '│',
                    _ => ' ',
                };
                scr.set(x, y, RC::styled(ch, C::I(6), C::D, 0));
            }
        }
        let title = if r.busy {
            format!(" searching all history and conversations for “{}”… ", r.q)
        } else {
            format!(" {} found for “{}” · ↑↓ choose · Enter open · Esc close ", r.items.len(), r.q)
        };
        scr.text(x0 + 2, y0, &clip(&title, inner.saturating_sub(2)), C::I(6), C::D, A_BOLD);
        let now = now_ms();
        let visible = (h as usize).saturating_sub(2);
        if !r.busy && r.items.is_empty() {
            scr.text(x0 + 2, y0 + 2, "nothing found (searches pane history and Claude/Codex conversations)", C::I(8), C::D, 0);
            return;
        }
        let top = r.sel.saturating_sub(visible.saturating_sub(1));
        for (row, (i, item)) in r.items.iter().enumerate().skip(top).take(visible).enumerate() {
            let y = y0 + 1 + row as u16;
            let at = if i == r.sel { A_INV } else { 0 };
            let (when, who, text) = match item {
                Item::Pane(h, name) => (history::fmt_when(h.ms, now), clip(name, 28), h.text.clone()),
                Item::Convo(t) => {
                    let who = format!("{} {} {}", t.kind, if t.role == "user" { "you" } else { "agent" }, tilde(&t.cwd));
                    (history::fmt_when(t.ms, now), clip(&who, 28), t.text.clone())
                }
            };
            if at != 0 {
                for x in x0 + 1..x0 + w - 1 {
                    scr.set(x, y, RC::styled(' ', C::D, C::D, A_INV));
                }
            }
            let mut x = scr.text(x0 + 2, y, &format!("{when:>12}  "), C::I(8), C::D, at);
            let kind_fg = if matches!(item, Item::Convo(_)) { C::I(5) } else { C::I(4) };
            x = scr.text(x, y, &format!("{who:<28}  "), kind_fg, C::D, at);
            let room = (x0 + w - 1).saturating_sub(x + 1) as usize;
            scr.text(x, y, &clip(&text, room), C::D, C::D, at);
        }
    }

    /// The time travel badge for a pane: "⏪ 14:02:31 · 12m ago".
    pub fn travel_badge(&self, p: &Pane) -> Option<String> {
        let t = p.travel.as_ref()?;
        let now = now_ms();
        Some(format!(" ⏪ {} · {} · {} ", history::fmt_when(t.at, now), history::fmt_ago(t.at, now), t.name))
    }
}
