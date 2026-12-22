//! Watches a pane's raw output for the few OSC escape sequences keeptty acts on itself.
//! The terminal engine still gets every byte; this only listens.
//!
//! - OSC 7: the shell's current folder
//! - OSC 9 / OSC 777: desktop notifications ("Claude needs your permission")
//! - OSC 7501: program status (working / blocked / done), the protocol Claude Code speaks
//! - OSC 7577: program resume (how to restart this program after a reboot; Codex speaks it)

pub enum Osc {
    Cwd(String),
    Notify(String),
    Status(String),
    StatusQuery,
    Resume(String),
}

#[derive(Default)]
pub struct Scanner {
    st: u8,
    num: Vec<u8>,
    buf: Vec<u8>,
    keep: bool,
}

const WANTED: [&[u8]; 5] = [b"7", b"9", b"777", b"7501", b"7577"];
const MAX_BODY: usize = 8192;

impl Scanner {
    pub fn scan(&mut self, data: &[u8], out: &mut Vec<Osc>) {
        for &b in data {
            match self.st {
                // Normal text.
                0 => {
                    if b == 0x1b {
                        self.st = 1
                    }
                }
                // After ESC.
                1 => {
                    self.st = match b {
                        b']' => {
                            self.num.clear();
                            self.buf.clear();
                            self.keep = false;
                            2
                        }
                        0x1b => 1,
                        _ => 0,
                    }
                }
                // Reading the OSC number.
                2 => {
                    if b.is_ascii_digit() && self.num.len() < 6 {
                        self.num.push(b);
                    } else if b == b';' {
                        self.keep = WANTED.contains(&&self.num[..]);
                        self.st = 3;
                    } else if b == 0x07 {
                        self.st = 0;
                    } else if b == 0x1b {
                        self.st = 4;
                    } else {
                        self.st = 3;
                    }
                }
                // Reading the body, until BEL or ESC \.
                3 => {
                    if b == 0x07 {
                        self.finish(out);
                        self.st = 0;
                    } else if b == 0x1b {
                        self.st = 4;
                    } else if b == 0x18 || b == 0x1a {
                        self.st = 0;
                    } else if self.keep {
                        if self.buf.len() < MAX_BODY {
                            self.buf.push(b);
                        } else {
                            self.keep = false;
                        }
                    }
                }
                // ESC inside an OSC: `\` ends it, anything else aborts it.
                _ => {
                    if b == b'\\' {
                        self.finish(out);
                        self.st = 0;
                    } else if b == b']' {
                        self.num.clear();
                        self.buf.clear();
                        self.keep = false;
                        self.st = 2;
                    } else {
                        self.st = 0;
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<Osc>) {
        if !self.keep {
            return;
        }
        let body = String::from_utf8_lossy(&self.buf).into_owned();
        match &self.num[..] {
            b"7" => {
                if let Some(rest) = body.strip_prefix("file://") {
                    let path = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
                    if !path.is_empty() {
                        out.push(Osc::Cwd(percent_decode(path)));
                    }
                }
            }
            // OSC 9;4 is a progress bar, not a notification.
            b"9" if !body.starts_with("4;") => out.push(Osc::Notify(body)),
            b"777" => {
                let mut it = body.splitn(3, ';');
                if it.next() == Some("notify") {
                    let title = it.next().unwrap_or("");
                    let text = it.next().unwrap_or("");
                    out.push(Osc::Notify(if text.is_empty() {
                        title.to_string()
                    } else {
                        format!("{title}: {text}")
                    }));
                }
            }
            b"7501" => {
                if body.trim() == "?" {
                    out.push(Osc::StatusQuery)
                } else {
                    out.push(Osc::Status(body))
                }
            }
            b"7577" => out.push(Osc::Resume(body)),
            _ => {}
        }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unwraps tmux passthrough (`ESC P tmux; ... ESC \\`, with every ESC inside doubled).
/// Programs that believe they run inside tmux (Claude Code does, inside keeptty) wrap
/// notifications and clipboard writes this way. keeptty takes the inner sequence and handles
/// it itself, the same as if the program had sent it directly. Other DCS strings pass
/// through untouched. Works across read boundaries.
#[derive(Default)]
pub struct Unwrap {
    st: u8,
    held: Vec<u8>,
}

const TMUX_DCS: &[u8] = b"\x1bPtmux;";

impl Unwrap {
    pub fn filter<'a>(&mut self, data: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        if self.st == 0 && !data.windows(2).any(|w| w == b"\x1bP") && data.last() != Some(&0x1b) {
            return std::borrow::Cow::Borrowed(data);
        }
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            match self.st {
                // Normal output: watch for the start of "ESC P tmux;".
                0 => {
                    if b == 0x1b {
                        self.held.clear();
                        self.held.push(b);
                        self.st = 1;
                    } else {
                        out.push(b);
                    }
                }
                // Matching the "ESC P tmux;" prefix.
                1 => {
                    let i = self.held.len();
                    if b == TMUX_DCS[i] {
                        self.held.push(b);
                        if self.held.len() == TMUX_DCS.len() {
                            self.held.clear();
                            self.st = 2;
                        }
                    } else {
                        out.extend_from_slice(&self.held);
                        self.held.clear();
                        if b == 0x1b {
                            self.held.push(b);
                        } else {
                            out.push(b);
                            self.st = 0;
                        }
                    }
                }
                // Inside the passthrough payload.
                2 => {
                    if b == 0x1b {
                        self.st = 3;
                    } else {
                        out.push(b);
                    }
                }
                // After an ESC in the payload: ESC ESC is one ESC, ESC \\ ends it.
                _ => {
                    match b {
                        0x1b => {
                            out.push(0x1b);
                            self.st = 2;
                        }
                        b'\\' => self.st = 0,
                        _ => {
                            out.push(0x1b);
                            out.push(b);
                            self.st = 2;
                        }
                    }
                }
            }
        }
        std::borrow::Cow::Owned(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_tmux_passthrough() {
        let mut u = Unwrap::default();
        let wrapped = b"a\x1bPtmux;\x1b\x1b]9;hello\x07\x1b\\b\x1bP$q m\x1b\\";
        let whole = u.filter(wrapped).to_vec();
        assert_eq!(whole, b"a\x1b]9;hello\x07b\x1bP$q m\x1b\\".to_vec());
        let mut u = Unwrap::default();
        let mut parts = vec![];
        for chunk in wrapped.chunks(3) {
            parts.extend_from_slice(&u.filter(chunk));
        }
        assert_eq!(parts, whole);
        assert!(matches!(Unwrap::default().filter(b"plain \x1b[31mred"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn finds_sequences_split_across_reads() {
        let mut s = Scanner::default();
        let mut out = vec![];
        s.scan(b"hello \x1b]7501;state=work", &mut out);
        assert!(out.is_empty());
        s.scan(b"ing:app=claude\x1b\\ and \x1b]9;Claude needs you\x07", &mut out);
        s.scan(b"\x1b]7;file://host/Users/me/my%20dir\x07\x1b]0;title\x07\x1b]7501;?\x1b\\", &mut out);
        assert!(matches!(&out[0], Osc::Status(b) if b == "state=working:app=claude"));
        assert!(matches!(&out[1], Osc::Notify(b) if b == "Claude needs you"));
        assert!(matches!(&out[2], Osc::Cwd(p) if p == "/Users/me/my dir"));
        assert!(matches!(&out[3], Osc::StatusQuery));
        assert_eq!(out.len(), 4);
    }
}
