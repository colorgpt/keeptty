//! A window's pane layout: a binary tree of splits, like tmux's.
//!
//! `Dir::H` puts panes side by side (a vertical divider, tmux `%`); `Dir::V` stacks them
//! (a horizontal divider, tmux `"`). One cell between the two halves is the border.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dir {
    H,
    V,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Node {
    Leaf { pane: u32 },
    Split { dir: Dir, ratio: f32, a: Box<Node>, b: Box<Node> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// A divider between two halves of a split, for drawing and for dragging with the mouse.
pub struct Border {
    pub path: Vec<u8>,
    pub dir: Dir,
    pub pos: u16,
    pub rect: Rect,
}

pub fn split_rect(r: Rect, dir: Dir, ratio: f32) -> (Rect, Rect, u16) {
    let total = if dir == Dir::H { r.w } else { r.h };
    let avail = total.saturating_sub(1);
    let mut a = ((avail as f32) * ratio).round() as u16;
    a = if avail >= 2 { a.clamp(1, avail - 1) } else { avail };
    let b = avail - a;
    match dir {
        Dir::H => (
            Rect { x: r.x, y: r.y, w: a, h: r.h },
            Rect { x: r.x + a + 1, y: r.y, w: b, h: r.h },
            r.x + a,
        ),
        Dir::V => (
            Rect { x: r.x, y: r.y, w: r.w, h: a },
            Rect { x: r.x, y: r.y + a + 1, w: r.w, h: b },
            r.y + a,
        ),
    }
}

impl Node {
    pub fn leaves(&self) -> Vec<u32> {
        let mut v = Vec::new();
        self.collect(&mut v);
        v
    }

    fn collect(&self, v: &mut Vec<u32>) {
        match self {
            Node::Leaf { pane } => v.push(*pane),
            Node::Split { a, b, .. } => {
                a.collect(v);
                b.collect(v);
            }
        }
    }

    pub fn contains(&self, id: u32) -> bool {
        self.leaves().contains(&id)
    }

    /// Replaces the leaf `target` with a split holding `target` and `new`.
    pub fn split(&mut self, target: u32, dir: Dir, new: u32) -> bool {
        match self {
            Node::Leaf { pane } if *pane == target => {
                *self = Node::Split {
                    dir,
                    ratio: 0.5,
                    a: Box::new(Node::Leaf { pane: target }),
                    b: Box::new(Node::Leaf { pane: new }),
                };
                true
            }
            Node::Leaf { .. } => false,
            Node::Split { a, b, .. } => a.split(target, dir, new) || b.split(target, dir, new),
        }
    }

    /// Like `split`, but the new pane can go before `target` (left or above) and take a
    /// given share of the space (`new_share`, 0..1). Used by the tmux shim (`-b`, `-l`).
    pub fn split_with(&mut self, target: u32, dir: Dir, new: u32, before: bool, new_share: f32) -> bool {
        match self {
            Node::Leaf { pane } if *pane == target => {
                let (a, b, ratio) = if before {
                    (Node::Leaf { pane: new }, Node::Leaf { pane: target }, new_share)
                } else {
                    (Node::Leaf { pane: target }, Node::Leaf { pane: new }, 1.0 - new_share)
                };
                *self = Node::Split { dir, ratio: ratio.clamp(0.02, 0.98), a: Box::new(a), b: Box::new(b) };
                true
            }
            Node::Leaf { .. } => false,
            Node::Split { a, b, .. } => a.split_with(target, dir, new, before, new_share) || b.split_with(target, dir, new, before, new_share),
        }
    }

    /// Splits the whole window: the new pane spans its full width or height (tmux `-f`).
    pub fn split_root(&mut self, dir: Dir, new: u32, before: bool, new_share: f32) {
        let old = std::mem::replace(self, Node::Leaf { pane: new });
        let leaf = Node::Leaf { pane: new };
        *self = if before {
            Node::Split { dir, ratio: new_share.clamp(0.02, 0.98), a: Box::new(leaf), b: Box::new(old) }
        } else {
            Node::Split { dir, ratio: (1.0 - new_share).clamp(0.02, 0.98), a: Box::new(old), b: Box::new(leaf) }
        };
    }

    /// Swaps two panes' places (they may be in different trees: call once per tree).
    pub fn swap_ids(&mut self, x: u32, y: u32) {
        match self {
            Node::Leaf { pane } => {
                if *pane == x {
                    *pane = y;
                } else if *pane == y {
                    *pane = x;
                }
            }
            Node::Split { a, b, .. } => {
                a.swap_ids(x, y);
                b.swap_ids(x, y);
            }
        }
    }

    /// The rows and columns `target` sits in, innermost first: the path to the split at the
    /// top of each, its direction, and which of its parts holds `target`. Splits of one
    /// direction right inside each other are one row, as in tmux (a | b | c).
    fn around(&self, target: u32) -> Vec<(Vec<u8>, Dir, usize)> {
        let mut out: Vec<(Vec<u8>, Dir, usize)> = vec![];
        let (mut n, mut path) = (self, vec![]);
        while let Node::Split { dir, a, b, .. } = n {
            if out.last().is_none_or(|l| l.1 != *dir) {
                out.push((path.clone(), *dir, 0));
            }
            if a.contains(target) {
                path.push(0);
                n = a;
            } else if b.contains(target) {
                out.last_mut().unwrap().2 += a.count(*dir);
                path.push(1);
                n = b;
            } else {
                return vec![];
            }
        }
        out.reverse();
        out
    }

    /// How many parts a row (H) or column (V) has.
    fn count(&self, dir: Dir) -> usize {
        match self {
            Node::Split { dir: d, a, b, .. } if *d == dir => a.count(dir) + b.count(dir),
            _ => 1,
        }
    }

    /// The smallest width (H) or height (V) that still shows every pane.
    fn least(&self, dir: Dir) -> u16 {
        match self {
            Node::Leaf { .. } => 1,
            Node::Split { dir: d, a, b, .. } if *d == dir => a.least(dir) + 1 + b.least(dir),
            Node::Split { a, b, .. } => a.least(dir).max(b.least(dir)),
        }
    }

    /// Size and smallest size of every part of the row or column at this node.
    fn parts(&self, r: Rect, dir: Dir, out: &mut Vec<(u16, u16)>) {
        match self {
            Node::Split { dir: d, ratio, a, b } if *d == dir => {
                let (ra, rb, _) = split_rect(r, dir, *ratio);
                a.parts(ra, dir, out);
                b.parts(rb, dir, out);
            }
            _ => out.push((if dir == Dir::H { r.w } else { r.h }, self.least(dir))),
        }
    }

    /// Gives the parts of the row or column at this node these sizes.
    fn set_parts(&mut self, dir: Dir, sizes: &[u16]) {
        if let Node::Split { dir: d, ratio, a, b } = self {
            if *d != dir {
                return;
            }
            let (left, right) = sizes.split_at(a.count(dir));
            let len = |v: &[u16]| v.iter().map(|&x| x as f32).sum::<f32>() + v.len().saturating_sub(1) as f32;
            *ratio = len(left) / (len(left) + len(right)).max(1.0);
            a.set_parts(dir, left);
            b.set_parts(dir, right);
        }
    }

    fn rect_at(&self, path: &[u8], r: Rect) -> Rect {
        match (self, path) {
            (Node::Split { dir, ratio, a, b }, [side, rest @ ..]) => {
                let (ra, rb, _) = split_rect(r, *dir, *ratio);
                if *side == 0 { a.rect_at(rest, ra) } else { b.rect_at(rest, rb) }
            }
            _ => r,
        }
    }

    /// Moves the border after `target` (before it, for the last pane of a row or column) by
    /// `change` cells: right or down when positive, like tmux `resize-pane -R -D -L -U`.
    /// A neighbor that is down to one cell passes the change on to the next one.
    pub fn resize_by(&mut self, area: Rect, target: u32, dir: Dir, change: i32) -> bool {
        let Some((path, _, i)) = self.around(target).into_iter().find(|c| c.1 == dir) else { return false };
        let r = self.rect_at(&path, area);
        let Some(top) = self.at_path(&path) else { return false };
        let mut parts = vec![];
        top.parts(r, dir, &mut parts);
        let i = i.min(parts.len() - 2);
        let (to, from): (usize, Vec<usize>) = if change > 0 { (i, (i + 1..parts.len()).collect()) } else { (i + 1, (0..=i).rev().collect()) };
        let want = change.unsigned_abs().min(u16::MAX as u32) as u16;
        let mut left = want;
        for j in from {
            let k = left.min(parts[j].0.saturating_sub(parts[j].1));
            parts[j].0 -= k;
            parts[to].0 += k;
            left -= k;
        }
        if left < want {
            top.set_parts(dir, &parts.iter().map(|p| p.0).collect::<Vec<_>>());
        }
        left < want
    }

    /// Sets the width (`Dir::H`) or height (`Dir::V`) of `target` (tmux `resize-pane -x -y`).
    pub fn resize(&mut self, area: Rect, target: u32, dir: Dir, size: u16) -> bool {
        let Some((path, _, i)) = self.around(target).into_iter().find(|c| c.1 == dir) else { return false };
        let r = self.rect_at(&path, area);
        let mut parts = vec![];
        if let Some(top) = self.at_path(&path) {
            top.parts(r, dir, &mut parts);
        }
        let change = size.max(1) as i32 - parts[i].0 as i32;
        self.resize_by(area, target, dir, if i + 1 == parts.len() { -change } else { change })
    }

    /// Shares the row or column around `target` out evenly; if it already is, the one around
    /// that (tmux `select-layout -E`).
    pub fn spread_around(&mut self, area: Rect, target: u32) -> bool {
        for (path, dir, _) in self.around(target) {
            let r = self.rect_at(&path, area);
            let Some(top) = self.at_path(&path) else { continue };
            let mut parts = vec![];
            top.parts(r, dir, &mut parts);
            let (n, total) = (parts.len() as u16, parts.iter().map(|p| p.0).sum::<u16>());
            let even: Vec<u16> = (0..n).map(|i| total / n + u16::from(i < total % n)).collect();
            if even.iter().zip(&parts).any(|(e, p)| *e != p.0) {
                top.set_parts(dir, &even);
                return true;
            }
        }
        false
    }

    /// Puts these panes in the layout's places, in order.
    pub fn set_leaves(&mut self, ids: &mut impl Iterator<Item = u32>) {
        match self {
            Node::Leaf { pane } => {
                if let Some(id) = ids.next() {
                    *pane = id;
                }
            }
            Node::Split { a, b, .. } => {
                a.set_leaves(ids);
                b.set_leaves(ids);
            }
        }
    }

    /// Panes in a row (H) or column (V), sharing the space evenly.
    pub fn chain(ids: &[u32], dir: Dir) -> Node {
        match ids {
            [] => Node::Leaf { pane: 0 },
            [one] => Node::Leaf { pane: *one },
            [first, rest @ ..] => Node::Split {
                dir,
                ratio: 1.0 / ids.len() as f32,
                a: Box::new(Node::Leaf { pane: *first }),
                b: Box::new(Node::chain(rest, dir)),
            },
        }
    }

    /// tmux's preset layouts. `main` is the main pane's width or height in cells, `area`
    /// the window size. `None` for an unknown name.
    pub fn preset(name: &str, ids: &[u32], area: Rect, main: Option<u16>) -> Option<Node> {
        if ids.len() < 2 {
            return ids.first().map(|&pane| Node::Leaf { pane });
        }
        let share = |total: u16, want: u16| want as f32 / total.saturating_sub(1).max(2) as f32;
        Some(match name {
            "even-horizontal" => Node::chain(ids, Dir::H),
            "even-vertical" => Node::chain(ids, Dir::V),
            "main-vertical" => Node::Split {
                dir: Dir::H,
                ratio: share(area.w, main.unwrap_or(80).min(area.w.saturating_sub(10).max(1))).clamp(0.05, 0.95),
                a: Box::new(Node::Leaf { pane: ids[0] }),
                b: Box::new(Node::chain(&ids[1..], Dir::V)),
            },
            "main-horizontal" => Node::Split {
                dir: Dir::V,
                ratio: share(area.h, main.unwrap_or(24).min(area.h.saturating_sub(5).max(1))).clamp(0.05, 0.95),
                a: Box::new(Node::Leaf { pane: ids[0] }),
                b: Box::new(Node::chain(&ids[1..], Dir::H)),
            },
            "tiled" => {
                let n = ids.len();
                let cols = (n as f32).sqrt().ceil() as usize;
                let rows: Vec<Node> = ids.chunks(cols).map(|row| Node::chain(row, Dir::H)).collect();
                fn stack(rows: Vec<Node>) -> Node {
                    let n = rows.len();
                    let mut it = rows.into_iter();
                    let first = it.next().unwrap();
                    if n == 1 {
                        return first;
                    }
                    Node::Split { dir: Dir::V, ratio: 1.0 / n as f32, a: Box::new(first), b: Box::new(stack(it.collect())) }
                }
                stack(rows)
            }
            _ => return None,
        })
    }

    /// Removes a pane; its sibling takes the freed space. `None` if the tree is now empty.
    pub fn remove(self, target: u32) -> Option<Node> {
        match self {
            Node::Leaf { pane } if pane == target => None,
            Node::Leaf { .. } => Some(self),
            Node::Split { dir, ratio, a, b } => match ((*a).remove(target), (*b).remove(target)) {
                (Some(a), Some(b)) => Some(Node::Split { dir, ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(x), None) | (None, Some(x)) => Some(x),
                (None, None) => None,
            },
        }
    }

    pub fn rects(&self, r: Rect, out: &mut Vec<(u32, Rect)>) {
        match self {
            Node::Leaf { pane } => out.push((*pane, r)),
            Node::Split { dir, ratio, a, b } => {
                let (ra, rb, _) = split_rect(r, *dir, *ratio);
                a.rects(ra, out);
                b.rects(rb, out);
            }
        }
    }

    pub fn borders(&self, r: Rect, path: &mut Vec<u8>, out: &mut Vec<Border>) {
        if let Node::Split { dir, ratio, a, b } = self {
            let (ra, rb, pos) = split_rect(r, *dir, *ratio);
            out.push(Border { path: path.clone(), dir: *dir, pos, rect: r });
            path.push(0);
            a.borders(ra, path, out);
            path.pop();
            path.push(1);
            b.borders(rb, path, out);
            path.pop();
        }
    }

    pub fn at_path(&mut self, path: &[u8]) -> Option<&mut Node> {
        if path.is_empty() {
            return Some(self);
        }
        match self {
            Node::Split { a, b, .. } => {
                if path[0] == 0 {
                    a.at_path(&path[1..])
                } else {
                    b.at_path(&path[1..])
                }
            }
            Node::Leaf { .. } => None,
        }
    }
}

fn overlap(a0: u16, alen: u16, b0: u16, blen: u16) -> i32 {
    let s = a0.max(b0) as i32;
    let e = (a0 + alen).min(b0 + blen) as i32;
    e - s
}

/// The pane next to `cur` in a direction (dx, dy), the way tmux picks it: past the window's
/// edge it comes back in on the other side, and of several neighbors the one used last wins
/// (`recent`: newest first), then the one that shares the longest border.
pub fn neighbor(rects: &[(u32, Rect)], cur: u32, dx: i32, dy: i32, area: Rect, recent: &[u32]) -> Option<u32> {
    let c = rects.iter().find(|r| r.0 == cur)?.1;
    rects
        .iter()
        .filter(|(id, _)| *id != cur)
        .filter_map(|&(id, r)| {
            let touches = match (dx, dy) {
                (1, 0) => r.x == if c.x + c.w >= area.x + area.w { area.x } else { c.x + c.w + 1 },
                (-1, 0) => r.x + r.w == if c.x <= area.x { area.x + area.w } else { c.x - 1 },
                (0, 1) => r.y == if c.y + c.h >= area.y + area.h { area.y } else { c.y + c.h + 1 },
                (0, -1) => r.y + r.h == if c.y <= area.y { area.y + area.h } else { c.y - 1 },
                _ => false,
            };
            let shared = if dx != 0 { overlap(r.y, r.h, c.y, c.h) } else { overlap(r.x, r.w, c.x, c.w) };
            let used = recent.iter().position(|&x| x == id).unwrap_or(usize::MAX);
            (touches && shared > 0).then_some((used, -shared, id))
        })
        .min()
        .map(|best| best.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_remove() {
        let mut n = Node::Leaf { pane: 1 };
        assert!(n.split(1, Dir::H, 2));
        assert!(n.split(2, Dir::V, 3));
        assert_eq!(n.leaves(), vec![1, 2, 3]);
        let mut rects = vec![];
        let area = Rect { x: 0, y: 0, w: 81, h: 24 };
        n.rects(area, &mut rects);
        assert_eq!(rects[0].1, Rect { x: 0, y: 0, w: 40, h: 24 });
        assert_eq!(rects[1].1.x, 41);
        assert_eq!(neighbor(&rects, 1, 1, 0, area, &[]), Some(2));
        assert_eq!(neighbor(&rects, 2, 0, 1, area, &[]), Some(3));
        assert_eq!(neighbor(&rects, 1, 1, 0, area, &[1, 3, 2]), Some(3), "the one used last");
        assert_eq!(neighbor(&rects, 2, 1, 0, area, &[]), Some(1), "past the edge, back in on the left");
        assert_eq!(neighbor(&rects, 1, 0, 1, area, &[]), None);
        let n = n.remove(2).unwrap();
        assert_eq!(n.leaves(), vec![1, 3]);
        assert!(n.remove(1).unwrap().remove(3).is_none());
    }

    #[test]
    fn presets_and_resize() {
        let area = Rect { x: 0, y: 0, w: 101, h: 30 };
        let mut n = Node::preset("main-vertical", &[1, 2, 3, 4], area, None).unwrap();
        assert!(n.resize(area, 1, Dir::H, 30));
        let mut rects = vec![];
        n.rects(area, &mut rects);
        assert_eq!(rects[0].1.w, 30);
        assert!(rects[1..].iter().all(|r| r.1.x == 31 && r.1.w == 70));
        let mut t = vec![];
        Node::preset("tiled", &[1, 2, 3, 4, 5], area, None).unwrap().rects(area, &mut t);
        assert_eq!(t.len(), 5);
        assert_eq!(t[0].1.w, 33);
        let mut e = vec![];
        Node::preset("even-horizontal", &[1, 2, 3], area, None).unwrap().rects(area, &mut e);
        assert!(e.iter().all(|r| (32..=34).contains(&r.1.w)));
        let mut s = Node::Leaf { pane: 1 };
        assert!(s.split_with(1, Dir::H, 2, false, 0.7));
        let mut r2 = vec![];
        s.rects(area, &mut r2);
        assert_eq!(r2[1].1.w, 70);
    }

    /// Widths of the panes, left to right, after a change. The numbers are tmux 3.4's.
    #[test]
    fn moves_borders_like_tmux() {
        let area = Rect { x: 0, y: 0, w: 100, h: 30 };
        let widths = |n: &Node| {
            let mut v = vec![];
            n.rects(area, &mut v);
            v.iter().map(|r| r.1.w).collect::<Vec<_>>()
        };
        let mut n = Node::Leaf { pane: 1 };
        n.split(1, Dir::H, 2);
        n.split(2, Dir::H, 3);
        assert_eq!(widths(&n), [50, 24, 24]);
        let mut m = n.clone();
        assert!(m.resize_by(area, 2, Dir::H, 5));
        assert_eq!(widths(&m), [50, 29, 19]);
        let mut m = n.clone();
        assert!(m.resize_by(area, 2, Dir::H, -5));
        assert_eq!(widths(&m), [50, 19, 29]);
        let mut m = n.clone();
        assert!(m.resize_by(area, 3, Dir::H, -5), "the last pane moves the border before it");
        assert_eq!(widths(&m), [50, 19, 29]);
        let mut m = n.clone();
        assert!(m.resize_by(area, 1, Dir::H, 35));
        assert_eq!(widths(&m), [85, 1, 12], "a neighbor with one cell left passes it on");
        assert!(!m.resize_by(area, 1, Dir::V, 5), "nothing above or below");
        // The tree's shape doesn't matter: ((1 | 2) | 3) is the same row.
        let mut l = Node::Leaf { pane: 1 };
        l.split(1, Dir::H, 3);
        l.split(1, Dir::H, 2);
        assert_eq!(widths(&l), [25, 24, 49]);
        assert!(l.resize_by(area, 2, Dir::H, 3));
        assert_eq!(widths(&l), [25, 27, 46]);
        assert!(l.spread_around(area, 2));
        assert_eq!(widths(&l), [33, 33, 32]);
        assert!(!l.spread_around(area, 2), "already even");
        l.set_leaves(&mut [3, 1, 2].into_iter());
        assert_eq!(l.leaves(), [3, 1, 2]);
    }
}
