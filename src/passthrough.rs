//! Passthrough attach (M6): `keeptty attach -p %3` hands one pane straight to your terminal.
//! keeptty draws nothing (no status bar, no borders): the pane's output goes to your terminal
//! byte for byte, so its own scrollback, mouse selection, search, kitty keys, images and
//! hyperlinks all work as if the program ran there directly. Detach with the prefix, then d
//! (the prefix twice sends it to the program).
//!
//! While you're attached this way the pane takes your window's size; other windows showing
//! its session keep their layout, and the pane goes back to its place when you detach.

use alacritty_terminal::term::TermMode;
use serde_json::Value;

use crate::input::{key_of, token_len, Key};
use crate::server::{pane_ref, Server};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

impl Server {
    /// The passthrough clients of a pane (at most one).
    pub fn passthrough_of(&self, id: u32) -> Option<u32> {
        self.clients.values().find(|c| c.passthrough == Some(id)).map(|c| c.id)
    }

    pub fn attach_passthrough(&mut self, cid: u32, v: &Value) {
        let id = v["passthrough"].as_str().and_then(pane_ref).filter(|id| self.panes.contains_key(id));
        let Some(id) = id else {
            return self.detach(cid, "no such pane (keeptty ls -a lists them)");
        };
        if self.passthrough_of(id).is_some_and(|other| other != cid) {
            return self.detach(cid, &format!("%{id} is already attached with -p in another window"));
        }
        let cols = v["cols"].as_u64().unwrap_or(80).clamp(10, 1000) as u16;
        let rows = v["rows"].as_u64().unwrap_or(24).clamp(3, 1000) as u16;
        let session = self.find_pane(id).map(|(si, _)| self.sessions[si].name.clone()).unwrap_or_default();
        if let Some(c) = self.clients.get_mut(&cid) {
            c.attached = true;
            c.cols = cols;
            c.rows = rows;
            c.session = session;
            c.passthrough = Some(id);
            c.prefix = false;
            c.paste = false;
            c.pending.clear();
        }
        let screen_only = v["screen_only"].as_bool().unwrap_or(false);
        let Some(p) = self.panes.get_mut(&id) else { return };
        p.term.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
        p.scroll_mode = false;
        p.resize(cols, rows);
        let snap = p.snapshot(!screen_only);
        if let Some(c) = self.clients.get(&cid) {
            c.send_out(&snap);
        }
        eprintln!("[{}] client {cid} attached to %{id} (passthrough) at {cols}x{rows}", crate::persist::now_ms());
    }

    /// Keys from a passthrough client go to the pane as they are, except the prefix.
    pub fn passthrough_input(&mut self, cid: u32, id: u32, data: &[u8]) {
        let prefix = key_of(&[crate::config::prefix_byte()]);
        let Some(c) = self.clients.get_mut(&cid) else { return };
        let mut buf = std::mem::take(&mut c.pending);
        buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut detach = false;
        let mut i = 0;
        while i < buf.len() {
            let Some(n) = token_len(&buf[i..]) else {
                c.pending = buf[i..].to_vec();
                break;
            };
            let tok = &buf[i..i + n];
            i += n;
            if c.paste {
                out.extend_from_slice(tok);
                if tok == PASTE_END {
                    c.paste = false;
                }
                continue;
            }
            if tok == PASTE_START {
                c.paste = true;
                out.extend_from_slice(tok);
                continue;
            }
            // Kitty keyboard key releases (`CSI ... :3u`) of the prefix and the key after it.
            let release = tok.starts_with(b"\x1b[") && tok.ends_with(b":3u");
            let key = key_of(tok);
            if c.prefix {
                if release {
                    continue;
                }
                c.prefix = false;
                if key == Key::Char('d') {
                    detach = true;
                    break;
                }
                if key == prefix {
                    out.extend_from_slice(tok);
                }
                continue;
            }
            if key == prefix && !release {
                c.prefix = true;
                continue;
            }
            out.extend_from_slice(tok);
        }
        if !out.is_empty() {
            if let Some(p) = self.panes.get(&id) {
                p.write(&out);
            }
        }
        if detach {
            self.passthrough_detach(cid, &format!("detached from %{id}"));
        }
    }

    pub fn passthrough_resize(&mut self, cid: u32, id: u32, cols: u16, rows: u16) {
        if let Some(c) = self.clients.get_mut(&cid) {
            c.cols = cols;
            c.rows = rows;
        }
        if let Some(p) = self.panes.get_mut(&id) {
            p.resize(cols, rows);
        }
    }

    /// Ends a passthrough attach: your terminal leaves the program's full screen (if it had
    /// one) and the pane goes back to its size in the layout.
    pub fn passthrough_detach(&mut self, cid: u32, msg: &str) {
        let Some(id) = self.clients.get(&cid).and_then(|c| c.passthrough) else { return };
        let alt = self.panes.get(&id).is_some_and(|p| p.term.mode().contains(TermMode::ALT_SCREEN));
        if alt {
            if let Some(c) = self.clients.get(&cid) {
                c.send_out(b"\x1b[?1049l");
            }
        }
        self.detach(cid, msg);
        self.passthrough_gone(id);
    }

    /// A passthrough client left: the pane takes its layout size again.
    pub fn passthrough_gone(&mut self, id: u32) {
        if let Some((si, _)) = self.find_pane(id) {
            self.relayout(si);
        }
    }

    /// The pane is closing: its passthrough client (if any) detaches.
    pub fn passthrough_closing(&mut self, id: u32) {
        if let Some(cid) = self.passthrough_of(id) {
            let alt = self.panes.get(&id).is_some_and(|p| p.term.mode().contains(TermMode::ALT_SCREEN));
            if let Some(c) = self.clients.get(&cid).filter(|_| alt) {
                c.send_out(b"\x1b[?1049l");
            }
            self.detach(cid, &format!("%{id} exited"));
        }
    }
}
