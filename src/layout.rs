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

    /// Sets the width (`Dir::H`) or height (`Dir::V`) of `target` by moving the nearest
    /// border in that direction. `r` is the area this node fills.
    pub fn resize(&mut self, r: Rect, target: u32, dir: Dir, size: u16) -> bool {
        let Node::Split { dir: d, ratio, a, b } = self else { return false };
        let (ra, rb, _) = split_rect(r, *d, *ratio);
        let in_a = a.contains(target);
        if !in_a && !b.contains(target) {
            return false;
        }
        if (in_a && a.resize(ra, target, dir, size)) || (!in_a && b.resize(rb, target, dir, size)) {
            return true;
        }
        if *d != dir {
            return false;
        }
        let total = if dir == Dir::H { r.w } else { r.h };
        let avail = total.saturating_sub(1).max(2);
        let s = size.clamp(1, avail - 1) as f32;
        *ratio = if in_a { s / avail as f32 } else { (avail as f32 - s) / avail as f32 };
        true
    }

    /// Gives every split a ratio that shares space evenly among the panes on each side.
    pub fn spread(&mut self) {
        if let Node::Split { dir, ratio, a, b } = self {
            let (na, nb) = (a.count(*dir) as f32, b.count(*dir) as f32);
            *ratio = na / (na + nb);
            a.spread();
            b.spread();
        }
    }

    /// How many panes lie side by side (H) or stacked (V) in this subtree.
    fn count(&self, dir: Dir) -> usize {
        match self {
            Node::Leaf { .. } => 1,
            Node::Split { dir: d, a, b, .. } if *d == dir => a.count(dir) + b.count(dir),
            Node::Split { a, b, .. } => a.count(dir).max(b.count(dir)),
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

/// The pane next to `cur` in a direction (dx, dy), preferring the one that overlaps most.
pub fn neighbor(rects: &[(u32, Rect)], cur: u32, dx: i32, dy: i32) -> Option<u32> {
    let c = rects.iter().find(|r| r.0 == cur)?.1;
    let mut best: Option<(u32, i32)> = None;
    for &(id, r) in rects {
        if id == cur {
            continue;
        }
        let score = match (dx, dy) {
            (1, 0) if r.x == c.x + c.w + 1 => overlap(r.y, r.h, c.y, c.h),
            (-1, 0) if r.x + r.w + 1 == c.x => overlap(r.y, r.h, c.y, c.h),
            (0, 1) if r.y == c.y + c.h + 1 => overlap(r.x, r.w, c.x, c.w),
            (0, -1) if r.y + r.h + 1 == c.y => overlap(r.x, r.w, c.x, c.w),
            _ => 0,
        };
        if score > 0 && best.is_none_or(|b| score > b.1) {
            best = Some((id, score));
        }
    }
    best.map(|b| b.0)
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
        n.rects(Rect { x: 0, y: 0, w: 81, h: 24 }, &mut rects);
        assert_eq!(rects[0].1, Rect { x: 0, y: 0, w: 40, h: 24 });
        assert_eq!(rects[1].1.x, 41);
        assert_eq!(neighbor(&rects, 1, 1, 0), Some(2));
        assert_eq!(neighbor(&rects, 2, 0, 1), Some(3));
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
}
