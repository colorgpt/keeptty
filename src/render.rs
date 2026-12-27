//! Drawing: copy each pane's cells into one screen per client, then send only the rows
//! that changed. The whole frame goes inside a synchronized-output block (`?2026`) so the
//! real terminal never shows a half-drawn screen; that's what stops the flicker.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::Term;
use alacritty_terminal::vte::ansi::{Color, NamedColor};

use crate::layout::Rect;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum C {
    D,
    I(u8),
    R(u8, u8, u8),
}

pub const A_BOLD: u16 = 1;
pub const A_DIM: u16 = 2;
pub const A_ITALIC: u16 = 4;
pub const A_UNDER: u16 = 8;
pub const A_INV: u16 = 16;
pub const A_HIDDEN: u16 = 32;
pub const A_STRIKE: u16 = 64;
pub const A_DUNDER: u16 = 128;
pub const A_CURLY: u16 = 256;

/// One drawn cell. `w`: 0 normal, 1 first half of a wide character, 2 its second half.
#[derive(Clone, PartialEq, Debug)]
pub struct RC {
    pub ch: char,
    pub zw: Option<Box<[char]>>,
    pub fg: C,
    pub bg: C,
    pub at: u16,
    pub w: u8,
}

impl RC {
    pub fn blank() -> RC {
        RC { ch: ' ', zw: None, fg: C::D, bg: C::D, at: 0, w: 0 }
    }
    pub fn styled(ch: char, fg: C, bg: C, at: u16) -> RC {
        RC { ch, zw: None, fg, bg, at, w: 0 }
    }
    fn same_style(&self, o: &RC) -> bool {
        self.fg == o.fg && self.bg == o.bg && self.at == o.at
    }
    pub fn is_blank(&self) -> bool {
        self.ch == ' ' && self.bg == C::D && self.at & (A_INV | A_UNDER | A_STRIKE) == 0 && self.zw.is_none()
    }
}

fn conv(c: Color) -> C {
    match c {
        Color::Spec(rgb) => C::R(rgb.r, rgb.g, rgb.b),
        Color::Indexed(i) => C::I(i),
        Color::Named(n) => {
            let v = n as usize;
            if v < 16 {
                C::I(v as u8)
            } else if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&v) {
                C::I((v - NamedColor::DimBlack as usize) as u8)
            } else {
                C::D
            }
        }
    }
}

pub fn cell_of(c: &Cell) -> RC {
    let f = c.flags;
    let mut at = 0;
    if f.contains(Flags::BOLD) {
        at |= A_BOLD;
    }
    if f.contains(Flags::DIM) {
        at |= A_DIM;
    }
    if f.contains(Flags::ITALIC) {
        at |= A_ITALIC;
    }
    if f.contains(Flags::UNDERLINE) || f.intersects(Flags::DOTTED_UNDERLINE | Flags::DASHED_UNDERLINE) {
        at |= A_UNDER;
    }
    if f.contains(Flags::DOUBLE_UNDERLINE) {
        at |= A_DUNDER;
    }
    if f.contains(Flags::UNDERCURL) {
        at |= A_CURLY;
    }
    if f.contains(Flags::INVERSE) {
        at |= A_INV;
    }
    if f.contains(Flags::HIDDEN) {
        at |= A_HIDDEN;
    }
    if f.contains(Flags::STRIKEOUT) {
        at |= A_STRIKE;
    }
    let w = if f.contains(Flags::WIDE_CHAR) {
        1
    } else if f.contains(Flags::WIDE_CHAR_SPACER) {
        2
    } else {
        0
    };
    // Tabs and other control characters must never reach the real terminal as-is.
    let ch = if c.c < ' ' || f.contains(Flags::LEADING_WIDE_CHAR_SPACER) { ' ' } else { c.c };
    let zw = c.zerowidth().filter(|z| !z.is_empty()).map(|z| z.to_vec().into_boxed_slice());
    RC { ch, zw, fg: conv(c.fg), bg: conv(c.bg), at, w }
}

fn color(out: &mut Vec<u8>, c: C, fg: bool) {
    use std::io::Write;
    let _ = match c {
        C::D => Ok(()),
        C::I(n) if n < 8 => write!(out, ";{}", if fg { 30 } else { 40 } + n as u16),
        C::I(n) if n < 16 => write!(out, ";{}", if fg { 90 } else { 100 } + (n - 8) as u16),
        C::I(n) => write!(out, ";{};5;{}", if fg { 38 } else { 48 }, n),
        C::R(r, g, b) => write!(out, ";{};2;{};{};{}", if fg { 38 } else { 48 }, r, g, b),
    };
}

pub fn write_sgr(out: &mut Vec<u8>, rc: &RC) {
    out.extend_from_slice(b"\x1b[0");
    let at = rc.at;
    for (bit, code) in [
        (A_BOLD, &b";1"[..]),
        (A_DIM, b";2"),
        (A_ITALIC, b";3"),
        (A_INV, b";7"),
        (A_HIDDEN, b";8"),
        (A_STRIKE, b";9"),
    ] {
        if at & bit != 0 {
            out.extend_from_slice(code);
        }
    }
    if at & A_CURLY != 0 {
        out.extend_from_slice(b";4:3");
    } else if at & A_DUNDER != 0 {
        out.extend_from_slice(b";4:2");
    } else if at & A_UNDER != 0 {
        out.extend_from_slice(b";4");
    }
    color(out, rc.fg, true);
    color(out, rc.bg, false);
    out.push(b'm');
}

pub fn push_char(out: &mut Vec<u8>, rc: &RC) {
    let mut b = [0u8; 4];
    out.extend_from_slice(rc.ch.encode_utf8(&mut b).as_bytes());
    if let Some(z) = &rc.zw {
        for c in z.iter() {
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        }
    }
}

pub struct Screen {
    pub w: u16,
    pub h: u16,
    pub cells: Vec<RC>,
}

impl Screen {
    pub fn new(w: u16, h: u16) -> Screen {
        Screen { w, h, cells: vec![RC::blank(); w as usize * h as usize] }
    }
    pub fn get(&self, x: u16, y: u16) -> &RC {
        &self.cells[y as usize * self.w as usize + x as usize]
    }
    pub fn set(&mut self, x: u16, y: u16, rc: RC) {
        if x < self.w && y < self.h {
            let i = y as usize * self.w as usize + x as usize;
            self.cells[i] = rc;
        }
    }
    /// Writes plain text (one cell per char); returns the x after the last char.
    pub fn text(&mut self, x: u16, y: u16, s: &str, fg: C, bg: C, at: u16) -> u16 {
        let mut x = x;
        for ch in s.chars() {
            if x >= self.w {
                break;
            }
            self.set(x, y, RC::styled(ch, fg, bg, at));
            x += 1;
        }
        x
    }
    /// An empty box with a rounded border.
    pub fn frame(&mut self, r: crate::layout::Rect, fg: C) {
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let ch = match (x == r.x, x + 1 == r.x + r.w, y == r.y, y + 1 == r.y + r.h) {
                    (true, _, true, _) => '╭',
                    (_, true, true, _) => '╮',
                    (true, _, _, true) => '╰',
                    (_, true, _, true) => '╯',
                    (_, _, true, _) | (_, _, _, true) => '─',
                    (true, _, _, _) | (_, true, _, _) => '│',
                    _ => ' ',
                };
                self.set(x, y, RC::styled(ch, fg, C::D, 0));
            }
        }
    }
    pub fn fill(&mut self, y: u16, fg: C, bg: C) {
        for x in 0..self.w {
            self.set(x, y, RC::styled(' ', fg, bg, 0));
        }
    }
}

/// A mouse selection in grid lines (negative = history), as (line, col) pairs.
#[derive(Clone, Copy, Debug)]
pub struct Sel {
    pub a: (i32, u16),
    pub b: (i32, u16),
}

impl Sel {
    pub fn ordered(&self) -> ((i32, u16), (i32, u16)) {
        if self.a <= self.b {
            (self.a, self.b)
        } else {
            (self.b, self.a)
        }
    }
    pub fn contains(&self, line: i32, col: u16) -> bool {
        let (s, e) = self.ordered();
        (line, col) >= s && (line, col) <= e
    }
}

/// Copies the visible part of a pane (respecting its scroll offset) into `rect`.
/// Copies a pane's visible cells into the screen. `dfg` replaces the default text color
/// (tmux's per-pane style).
pub fn blit<T: alacritty_terminal::event::EventListener>(scr: &mut Screen, term: &Term<T>, r: Rect, sel: Option<&Sel>, dfg: Option<C>) {
    blit_from(scr, term, r, 0, sel, dfg);
}

/// Copies a pane's screen from its row `from` on.
pub fn blit_from<T: alacritty_terminal::event::EventListener>(scr: &mut Screen, term: &Term<T>, r: Rect, from: usize, sel: Option<&Sel>, dfg: Option<C>) {
    let grid = term.grid();
    let off = grid.display_offset() as i32 - from as i32;
    let rows = (r.h as usize).min(grid.screen_lines().saturating_sub(from));
    let cols = (r.w as usize).min(grid.columns());
    for y in 0..rows {
        let line = Line(y as i32 - off);
        let row = &grid[line];
        for x in 0..cols {
            let mut rc = cell_of(&row[Column(x)]);
            if let Some(f) = dfg {
                if rc.fg == C::D {
                    rc.fg = f;
                }
            }
            // A wide character cut off by the pane's right edge becomes a space.
            if rc.w == 1 && x + 1 >= cols {
                rc = RC::styled(' ', rc.fg, rc.bg, rc.at);
            }
            if sel.is_some_and(|s| s.contains(line.0, x as u16)) {
                rc.at ^= A_INV;
            }
            scr.set(r.x + x as u16, r.y + y as u16, rc);
        }
    }
}

/// Appends the escape sequences that turn `prev` into `next`, only touching changed rows.
pub fn diff(prev: Option<&Screen>, next: &Screen, out: &mut Vec<u8>) {
    use std::io::Write;
    let same_size = prev.is_some_and(|p| p.w == next.w && p.h == next.h);
    for y in 0..next.h {
        let (mut f, mut l) = (0u16, next.w.saturating_sub(1));
        if same_size {
            let p = prev.unwrap();
            let mut first = None;
            let mut last = 0;
            for x in 0..next.w {
                if p.get(x, y) != next.get(x, y) {
                    first.get_or_insert(x);
                    last = x;
                }
            }
            match first {
                None => continue,
                Some(x) => {
                    f = x;
                    l = last;
                }
            }
        }
        if f > 0 && next.get(f, y).w == 2 {
            f -= 1;
        }
        let _ = write!(out, "\x1b[{};{}H", y + 1, f + 1);
        let mut style: Option<&RC> = None;
        let mut x = f;
        while x <= l {
            let rc = next.get(x, y);
            if rc.w == 2 {
                x += 1;
                continue;
            }
            if style.is_none_or(|s| !s.same_style(rc)) {
                write_sgr(out, rc);
                style = Some(rc);
            }
            push_char(out, rc);
            x += 1;
        }
    }
    out.extend_from_slice(b"\x1b[0m");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_sends_only_changed_rows() {
        let a = Screen::new(10, 3);
        let mut b = Screen::new(10, 3);
        b.text(2, 1, "hi", C::I(1), C::D, A_BOLD);
        let mut out = vec![];
        diff(Some(&a), &b, &mut out);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s, "\x1b[2;3H\x1b[0;1;31mhi\x1b[0m");
    }
}
