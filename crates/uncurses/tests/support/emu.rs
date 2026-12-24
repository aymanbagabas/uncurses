#![allow(dead_code)]

//! A reference terminal for checking what a renderer writes: VT100 through
//! VT420 editing, with left and right margins, rectangular operations,
//! REP, tab controls, DECSC and grapheme clusters, as xterm documents them.
//! Anything it does not understand is recorded, never skipped silently.

use uncurses::ansi::emit::{Emit, to_vec};
use uncurses::text::char_width;

/// How many times `wanted` is in `out`.
pub fn count(out: &[u8], wanted: impl Emit) -> usize {
    let wanted = to_vec(&wanted);
    out.windows(wanted.len()).filter(|w| *w == wanted).count()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Col {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Attrs {
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: bool,
    pub blink: bool,
    pub reverse: bool,
    pub invisible: bool,
    pub strike: bool,
    pub fg: Col,
    pub bg: Col,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cell {
    pub text: String,
    /// 1 or 2, or 0 for the column after a wide glyph.
    pub width: u8,
    pub attrs: Attrs,
}

impl Cell {
    fn blank(attrs: Attrs) -> Self {
        Self {
            text: " ".into(),
            width: 1,
            attrs,
        }
    }
}

#[derive(Clone, Copy)]
struct Saved {
    x: usize,
    y: usize,
    pen: Attrs,
    pending: bool,
    origin: bool,
    /// G1 holds DEC Special Graphics, and G1 is in.
    graphics: bool,
    shifted: bool,
}

pub struct Emu {
    pub w: usize,
    pub h: usize,
    pub cells: Vec<Cell>,
    pub x: usize,
    pub y: usize,
    pending: bool,
    pub pen: Attrs,
    top: usize,
    bottom: usize,
    left: usize,
    right: usize,
    lrmm: bool,
    autowrap: bool,
    origin: bool,
    insert: bool,
    rect_extent: bool,
    /// Whether rectangles take a VT420's four renditions only, and a cell
    /// that was erased keeps the pen's foreground, as xterm has it.
    pub vt420: bool,
    tabs: Vec<bool>,
    saved: Option<Saved>,
    /// G1 holds DEC Special Graphics (`ESC ) 0`), and SO brought it in.
    graphics: bool,
    shifted: bool,
    sgr_stack: Vec<Attrs>,
    pub onlcr: bool,
    /// The last graphic written, for REP, and whether a ZWJ is pending.
    last: Option<(usize, usize)>,
    joining: bool,
    carry: Vec<u8>,
    pub unknown: Vec<String>,
}

impl Emu {
    pub fn new(w: usize, h: usize, onlcr: bool) -> Self {
        Self {
            w,
            h,
            cells: vec![Cell::blank(Attrs::default()); w * h],
            x: 0,
            y: 0,
            pending: false,
            pen: Attrs::default(),
            top: 0,
            bottom: h - 1,
            left: 0,
            right: w - 1,
            lrmm: false,
            autowrap: true,
            origin: false,
            insert: false,
            rect_extent: false,
            vt420: false,
            tabs: (0..w).map(|x| x % 8 == 0 && x > 0).collect(),
            saved: None,
            graphics: false,
            shifted: false,
            sgr_stack: Vec::new(),
            onlcr,
            last: None,
            joining: false,
            carry: Vec::new(),
            unknown: Vec::new(),
        }
    }

    /// Change size as xterm does: keep the top-left, reset the margins.
    pub fn resize(&mut self, w: usize, h: usize) {
        let mut cells = vec![Cell::blank(Attrs::default()); w * h];
        for y in 0..h.min(self.h) {
            for x in 0..w.min(self.w) {
                cells[y * w + x] = self.cells[y * self.w + x].clone();
            }
            // A wide glyph cut at the new edge leaves a blank.
            if w < self.w && w > 0 && cells[y * w + w - 1].width == 2 {
                cells[y * w + w - 1] = Cell::blank(Attrs::default());
            }
        }
        let tabs = (0..w)
            .map(|x| self.tabs.get(x).copied().unwrap_or(x % 8 == 0 && x > 0))
            .collect();
        *self = Self {
            cells,
            tabs,
            x: self.x.min(w - 1),
            y: self.y.min(h - 1),
            pen: self.pen,
            onlcr: self.onlcr,
            vt420: self.vt420,
            unknown: std::mem::take(&mut self.unknown),
            ..Self::new(w, h, self.onlcr)
        };
    }

    pub fn row_text(&self, y: usize) -> String {
        let s: String = self.cells[y * self.w..(y + 1) * self.w]
            .iter()
            .filter(|c| c.width > 0)
            .map(|c| c.text.as_str())
            .collect();
        s.trim_end().to_owned()
    }

    pub fn cell(&self, x: usize, y: usize) -> &Cell {
        &self.cells[y * self.w + x]
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(bytes);
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            let used = match b {
                0x1b => self.escape(&data[i..]),
                0x00..0x20 | 0x7f => {
                    self.control(b);
                    Some(1)
                }
                _ => {
                    let len = match b {
                        0..0x80 => 1,
                        0xC0..0xE0 => 2,
                        0xE0..0xF0 => 3,
                        0xF0.. => 4,
                        _ => {
                            self.unknown.push(format!("stray byte {b:#x}"));
                            i += 1;
                            continue;
                        }
                    };
                    if i + len > data.len() {
                        None
                    } else {
                        let ch = std::str::from_utf8(&data[i..i + len])
                            .ok()
                            .and_then(|s| s.chars().next());
                        match ch {
                            Some(c) => self.print(c),
                            None => self.unknown.push("bad utf-8".into()),
                        }
                        Some(len)
                    }
                }
            };
            match used {
                Some(n) => i += n,
                None => {
                    self.carry = data[i..].to_vec();
                    return;
                }
            }
        }
    }

    fn control(&mut self, b: u8) {
        self.joining = false;
        match b {
            0x0e => self.shifted = true,
            0x0f => self.shifted = false,
            0x07 | 0x00 | 0x7f => {}
            0x08 => {
                self.pending = false;
                let floor = if self.x >= self.left { self.left } else { 0 };
                self.x = self.x.saturating_sub(1).max(floor.min(self.x));
            }
            0x09 => self.tab_forward(1),
            0x0a..=0x0c => {
                if self.onlcr {
                    self.carriage_return();
                }
                self.index();
            }
            0x0d => self.carriage_return(),
            _ => self.unknown.push(format!("control {b:#x}")),
        }
        self.last = None;
    }

    /// Parse one escape sequence at the start of `s`; `None` when it is cut
    /// off, to be finished by the next feed.
    fn escape(&mut self, s: &[u8]) -> Option<usize> {
        let &kind = s.get(1)?;
        self.joining = false;
        match kind {
            b'[' => {
                let mut end = 2;
                while end < s.len() && !(0x40..=0x7e).contains(&s[end]) {
                    end += 1;
                }
                if end >= s.len() {
                    return None;
                }
                let body = std::str::from_utf8(&s[2..end]).unwrap_or("");
                self.csi(body, s[end]);
                Some(end + 1)
            }
            b']' | b'P' | b'_' | b'^' | b'X' => {
                let mut end = 2;
                loop {
                    match s.get(end) {
                        None => return None,
                        Some(0x07) => return Some(end + 1),
                        Some(0x1b) if s.get(end + 1) == Some(&b'\\') => return Some(end + 2),
                        Some(0x1b) if s.get(end + 1).is_none() => return None,
                        _ => end += 1,
                    }
                }
            }
            b'(' | b')' | b'*' | b'+' | b'#' | b' ' | b'%' => {
                s.get(2)?;
                if kind == b')' {
                    match s[2] {
                        b'0' => self.graphics = true,
                        b'B' => self.graphics = false,
                        c => self.unknown.push(format!("G1 charset {}", c as char)),
                    }
                }
                if kind == b'(' && s[2] != b'B' {
                    self.unknown.push(format!("charset {}", s[2] as char));
                }
                Some(3)
            }
            b'7' => {
                self.saved = Some(Saved {
                    x: self.x,
                    y: self.y,
                    pen: self.pen,
                    pending: self.pending,
                    origin: self.origin,
                    graphics: self.graphics,
                    shifted: self.shifted,
                });
                Some(2)
            }
            b'8' => {
                let s = self.saved.unwrap_or(Saved {
                    x: 0,
                    y: 0,
                    pen: Attrs::default(),
                    pending: false,
                    origin: false,
                    graphics: false,
                    shifted: false,
                });
                (self.x, self.y, self.pen, self.pending, self.origin) = (
                    s.x.min(self.w - 1),
                    s.y.min(self.h - 1),
                    s.pen,
                    s.pending,
                    s.origin,
                );
                (self.graphics, self.shifted) = (s.graphics, s.shifted);
                self.last = None;
                Some(2)
            }
            b'D' => {
                self.index();
                Some(2)
            }
            b'E' => {
                self.carriage_return();
                self.index();
                Some(2)
            }
            b'M' => {
                self.reverse_index();
                Some(2)
            }
            b'H' => {
                self.tabs[self.x] = true;
                Some(2)
            }
            b'6' | b'9' => {
                // Back and forward index: move, or shift the margins' columns.
                if kind == b'6' {
                    if self.x == self.left {
                        self.shift_columns(self.left, self.right, self.top, self.bottom, 1, true);
                    } else {
                        self.x = self.x.saturating_sub(1);
                    }
                } else if self.x == self.right {
                    self.shift_columns(self.left, self.right, self.top, self.bottom, 1, false);
                } else {
                    self.x = (self.x + 1).min(self.w - 1);
                }
                self.pending = false;
                Some(2)
            }
            b'=' | b'>' | b'\\' => Some(2),
            b'c' => {
                let (w, h, onlcr) = (self.w, self.h, self.onlcr);
                let unknown = std::mem::take(&mut self.unknown);
                *self = Self::new(w, h, onlcr);
                self.unknown = unknown;
                Some(2)
            }
            other => {
                self.unknown.push(format!("ESC {}", other as char));
                Some(2)
            }
        }
    }

    fn csi(&mut self, body: &str, fin: u8) {
        let (private, rest) = match body.as_bytes().first() {
            Some(&c @ (b'?' | b'>' | b'<' | b'=')) => (Some(c), &body[1..]),
            _ => (None, body),
        };
        let inter_at = rest
            .find(|c: char| (' '..='/').contains(&c))
            .unwrap_or(rest.len());
        let (params_str, inter) = rest.split_at(inter_at);
        let params: Vec<Option<u32>> = if params_str.is_empty() {
            Vec::new()
        } else {
            params_str
                .split(';')
                .map(|p| p.split(':').next().unwrap().parse().ok())
                .collect()
        };
        let raw: Vec<&str> = params_str.split(';').collect();
        let p = |i: usize, d: u32| {
            params
                .get(i)
                .copied()
                .flatten()
                .filter(|&v| v != 0)
                .unwrap_or(d) as usize
        };
        let p0 = |i: usize| params.get(i).copied().flatten().unwrap_or(0) as usize;
        if fin != b'b' {
            self.last = None;
        }
        match (private, inter, fin) {
            (None, "", b'm') => {
                let mut pen = self.pen;
                self.sgr(&mut pen, &raw);
                self.pen = pen;
            }
            (None, "", b'H' | b'f') => {
                let (row, col) = (p(0, 1) - 1, p(1, 1) - 1);
                self.goto(col, row);
            }
            (None, "", b'A') => {
                let floor = if self.y >= self.top { self.top } else { 0 };
                self.y = self.y.saturating_sub(p(0, 1)).max(floor);
                self.pending = false;
            }
            (None, "", b'B') => {
                let ceil = if self.y <= self.bottom {
                    self.bottom
                } else {
                    self.h - 1
                };
                self.y = (self.y + p(0, 1)).min(ceil);
                self.pending = false;
            }
            (None, "", b'C' | b'a') => {
                let ceil = if self.x <= self.right {
                    self.right
                } else {
                    self.w - 1
                };
                self.x = (self.x + p(0, 1)).min(ceil);
                self.pending = false;
            }
            (None, "", b'D') => {
                let floor = if self.x >= self.left { self.left } else { 0 };
                self.x = self.x.saturating_sub(p(0, 1)).max(floor);
                self.pending = false;
            }
            (None, "", b'E' | b'F') => {
                let n = p(0, 1);
                self.y = if fin == b'E' {
                    (self.y + n).min(if self.y <= self.bottom {
                        self.bottom
                    } else {
                        self.h - 1
                    })
                } else {
                    self.y
                        .saturating_sub(n)
                        .max(if self.y >= self.top { self.top } else { 0 })
                };
                self.carriage_return();
            }
            (None, "", b'G' | b'`') => {
                let x = p(0, 1) - 1 + if self.origin { self.left } else { 0 };
                self.x = x.min(self.w - 1);
                self.pending = false;
            }
            (None, "", b'd') => {
                let y = p(0, 1) - 1 + if self.origin { self.top } else { 0 };
                self.y = y.min(self.h - 1);
                self.pending = false;
            }
            (None, "", b'e') => {
                self.y = (self.y + p(0, 1)).min(self.h - 1);
                self.pending = false;
            }
            (None, "", b'I') => self.tab_forward(p(0, 1)),
            (None, "", b'Z') => {
                for _ in 0..p(0, 1) {
                    let floor = if self.x >= self.left { self.left } else { 0 };
                    let mut x = self.x;
                    while x > floor {
                        x -= 1;
                        if self.tabs[x] {
                            break;
                        }
                    }
                    self.x = x;
                }
                self.pending = false;
            }
            (None, "", b'g') => match p0(0) {
                // The Linux console sets a stop for this instead.
                0 => {
                    self.tabs[self.x] = false;
                    self.unknown
                        .push("TBC 0, which sets a stop on Linux".into());
                }
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            (None | Some(b'?'), "", b'J') => {
                let (from, to) = match p0(0) {
                    0 => (self.y * self.w + self.x, self.w * self.h),
                    1 => (0, self.y * self.w + self.x + 1),
                    2 | 3 => (0, self.w * self.h),
                    _ => return,
                };
                self.erase_cells(from, to);
            }
            (None | Some(b'?'), "", b'K') => {
                let row = self.y * self.w;
                let (from, to) = match p0(0) {
                    0 => (row + self.x, row + self.w),
                    1 => (row, row + self.x + 1),
                    2 => (row, row + self.w),
                    _ => return,
                };
                self.erase_cells(from, to);
            }
            (None, "", b'X') => {
                let row = self.y * self.w;
                let n = p(0, 1).min(self.w - self.x);
                self.erase_cells(row + self.x, row + self.x + n);
            }
            (None, "", b'@') => {
                if self.inside_lr() {
                    let n = p(0, 1);
                    self.shift_row(self.y, self.x, self.right, n, false);
                }
                self.pending = false;
            }
            (None, "", b'P') => {
                if self.inside_lr() {
                    let n = p(0, 1);
                    self.shift_row(self.y, self.x, self.right, n, true);
                }
                self.pending = false;
            }
            (None, "", b'L' | b'M') => {
                if self.inside_lr() && (self.top..=self.bottom).contains(&self.y) {
                    let n = p(0, 1);
                    self.scroll_rows(self.y, self.bottom, n, fin == b'M');
                    self.x = self.left;
                }
                self.pending = false;
            }
            (None, "", b'S') => self.scroll_rows(self.top, self.bottom, p(0, 1), true),
            (None, "", b'T' | b'^') => self.scroll_rows(self.top, self.bottom, p(0, 1), false),
            (None, "", b'b') => {
                if let Some((x, y)) = self.last {
                    let cell = self.cells[y * self.w + x].clone();
                    for _ in 0..p(0, 1) {
                        self.put(cell.text.clone(), usize::from(cell.width));
                    }
                }
            }
            (None, "", b'r') => {
                let top = p(0, 1) - 1;
                let bottom = p(1, self.h as u32) - 1;
                if top < bottom && bottom < self.h {
                    (self.top, self.bottom) = (top, bottom);
                    self.home();
                }
            }
            (None, "", b's') if self.lrmm => {
                let left = p(0, 1) - 1;
                let right = p(1, self.w as u32) - 1;
                if left < right && right < self.w {
                    (self.left, self.right) = (left, right);
                    self.home();
                }
            }
            (None, "", b's') => {
                self.saved = Some(Saved {
                    x: self.x,
                    y: self.y,
                    pen: self.pen,
                    pending: false,
                    origin: self.origin,
                    graphics: self.graphics,
                    shifted: self.shifted,
                });
            }
            (Some(b'?'), "", b'h' | b'l') | (None, "", b'h' | b'l') => {
                let on = fin == b'h';
                for m in &params {
                    match (private, m.unwrap_or(0)) {
                        (None, 4) => self.insert = on,
                        (Some(_), 6) => {
                            self.origin = on;
                            self.home();
                        }
                        (Some(_), 7) => self.autowrap = on,
                        (Some(_), 69) => {
                            self.lrmm = on;
                            if !on {
                                (self.left, self.right) = (0, self.w - 1);
                            }
                        }
                        (
                            Some(_),
                            25
                            | 2026
                            | 2027
                            | 1049
                            | 47
                            | 1047
                            | 1048
                            | 2004
                            | 1000..=1016
                            | 12
                            | 1,
                        ) => {}
                        (pv, other) => self.unknown.push(format!("mode {pv:?} {other} {on}")),
                    }
                }
            }
            (Some(b'?'), "", b'W') if p0(0) == 5 => {
                self.tabs = (0..self.w).map(|x| x % 8 == 0 && x > 0).collect();
            }
            (None, "$", b'v') => {
                let (t, l, b, r) = self.rect(&params);
                let (td, ld) = (p(5, 1) - 1, p(6, 1) - 1);
                let (td, ld) = if self.origin {
                    (td + self.top, ld + self.left)
                } else {
                    (td, ld)
                };
                if t <= b && l <= r {
                    let copy: Vec<Cell> = (t..=b)
                        .flat_map(|y| (l..=r).map(move |x| (x, y)))
                        .map(|(x, y)| self.cells[y * self.w + x].clone())
                        .collect();
                    let cw = r - l + 1;
                    for (k, cell) in copy.into_iter().enumerate() {
                        let (y, x) = (td + k / cw, ld + k % cw);
                        if y < self.h && x < self.w {
                            self.cells[y * self.w + x] = cell;
                        }
                    }
                }
            }
            (None, "$", b'x') => {
                let c = params.first().copied().flatten().unwrap_or(32);
                let ch = char::from_u32(c).unwrap_or(' ');
                let rect = self.rect(&params[1.min(params.len())..]);
                self.fill_rect(
                    rect,
                    Cell {
                        text: ch.to_string(),
                        width: 1,
                        attrs: self.pen,
                    },
                );
            }
            (None, "$", b'z' | b'{') => {
                let rect = self.rect(&params);
                self.fill_rect(rect, self.erased());
            }
            // As kitty takes it: every rendition, on every cell, blank or
            // not, and nothing when none is named.
            (None, "$", b'r') => {
                let (t, l, b, r) = self.rect(&params);
                // Text extent passes over cells that were never written.
                if self.vt420 && !self.rect_extent {
                    self.unknown.push(format!("DECCARA as text: {body}"));
                }
                for y in t..=b.min(self.h - 1) {
                    let (from, to) = if self.rect_extent {
                        (l, r)
                    } else {
                        (
                            if y == t { l } else { 0 },
                            if y == b { r } else { self.w - 1 },
                        )
                    };
                    for x in from..=to.min(self.w - 1) {
                        let mut attrs = self.cells[y * self.w + x].attrs;
                        let change = &raw[4.min(raw.len())..];
                        if self.vt420 {
                            self.renditions(&mut attrs, change);
                        } else {
                            self.sgr(&mut attrs, change);
                        }
                        self.cells[y * self.w + x].attrs = attrs;
                    }
                }
            }
            (None, "*", b'x') => self.rect_extent = p0(0) == 2,
            (None, " ", b'@' | b'A') => {
                let n = p(0, 1);
                self.shift_columns(self.left, self.right, self.top, self.bottom, n, fin == b'@');
            }
            (None, "'", b'}' | b'~') => {
                if self.inside_lr() && (self.top..=self.bottom).contains(&self.y) {
                    let n = p(0, 1);
                    self.shift_columns(self.x, self.right, self.top, self.bottom, n, fin == b'~');
                }
            }
            (None, "#", b'{' | b'p') => self.sgr_stack.push(self.pen),
            (None, "#", b'}' | b'q') => {
                if let Some(pen) = self.sgr_stack.pop() {
                    self.pen = pen;
                }
            }
            (None, " ", b'q') | (None, "\"", b'q') | (_, _, b'n' | b'c' | b't') => {}
            _ => self.unknown.push(format!("CSI {body}{}", fin as char)),
        }
    }

    /// A rectangle's corners, zero-based and clipped, from `Pt;Pl;Pb;Pr`.
    fn rect(&self, params: &[Option<u32>]) -> (usize, usize, usize, usize) {
        let get = |i: usize, d: usize| {
            params
                .get(i)
                .copied()
                .flatten()
                .filter(|&v| v != 0)
                .map_or(d, |v| v as usize)
        };
        let (oy, ox) = if self.origin {
            (self.top, self.left)
        } else {
            (0, 0)
        };
        let t = get(0, 1) - 1 + oy;
        let l = get(1, 1) - 1 + ox;
        let b = (get(2, self.h - oy) - 1 + oy).min(self.h - 1);
        let r = (get(3, self.w - ox) - 1 + ox).min(self.w - 1);
        (t, l, b, r)
    }

    fn fill_rect(&mut self, (t, l, b, r): (usize, usize, usize, usize), cell: Cell) {
        if t > b || l > r {
            return;
        }
        for y in t..=b {
            self.unhook(y, l);
            self.unhook(y, r + 1);
            for x in l..=r {
                self.cells[y * self.w + x] = cell.clone();
            }
        }
    }

    /// The changes a VT420 makes to a rectangle, on which xterm and foot
    /// agree. Of bold and faint, 22 clears only bold in one of them.
    fn renditions(&mut self, a: &mut Attrs, raw: &[&str]) {
        for &code in raw {
            match code {
                "1" => a.bold = true,
                "4" => a.underline = true,
                "5" => a.blink = true,
                "7" => a.reverse = true,
                "22" => a.bold = false,
                "24" => a.underline = false,
                "25" => a.blink = false,
                "27" => a.reverse = false,
                other => self.unknown.push(format!("DECCARA {other}")),
            }
        }
    }

    fn sgr(&mut self, a: &mut Attrs, raw: &[&str]) {
        let mut i = 0;
        let num = |s: &str| {
            s.split(':')
                .next()
                .unwrap_or("")
                .parse::<u32>()
                .unwrap_or(0)
        };
        while i < raw.len() {
            let code = num(raw[i]);
            let sub: Vec<u32> = raw[i]
                .split(':')
                .skip(1)
                .map(|s| s.parse().unwrap_or(0))
                .collect();
            match code {
                0 => *a = Attrs::default(),
                1 => a.bold = true,
                2 => a.faint = true,
                3 => a.italic = true,
                4 => a.underline = sub.first().is_none_or(|&s| s != 0),
                5 | 6 => a.blink = true,
                7 => a.reverse = true,
                8 => a.invisible = true,
                9 => a.strike = true,
                21 => a.underline = true,
                22 => (a.bold, a.faint) = (false, false),
                23 => a.italic = false,
                24 => a.underline = false,
                25 => a.blink = false,
                27 => a.reverse = false,
                28 => a.invisible = false,
                29 => a.strike = false,
                30..=37 => a.fg = Col::Idx((code - 30) as u8),
                40..=47 => a.bg = Col::Idx((code - 40) as u8),
                90..=97 => a.fg = Col::Idx((code - 90 + 8) as u8),
                100..=107 => a.bg = Col::Idx((code - 100 + 8) as u8),
                39 => a.fg = Col::Default,
                49 => a.bg = Col::Default,
                38 | 48 | 58 => {
                    let (color, used) = if !sub.is_empty() {
                        match sub.as_slice() {
                            [5, n, ..] => (Col::Idx(*n as u8), 0),
                            [2, rest @ ..] => {
                                let rgb: Vec<u32> =
                                    rest.iter().rev().take(3).rev().copied().collect();
                                (Col::Rgb(rgb[0] as u8, rgb[1] as u8, rgb[2] as u8), 0)
                            }
                            _ => (Col::Default, 0),
                        }
                    } else {
                        match raw.get(i + 1).map(|s| num(s)) {
                            Some(5) => (Col::Idx(raw.get(i + 2).map_or(0, |s| num(s)) as u8), 2),
                            Some(2) => (
                                Col::Rgb(
                                    raw.get(i + 2).map_or(0, |s| num(s)) as u8,
                                    raw.get(i + 3).map_or(0, |s| num(s)) as u8,
                                    raw.get(i + 4).map_or(0, |s| num(s)) as u8,
                                ),
                                4,
                            ),
                            _ => (Col::Default, 0),
                        }
                    };
                    match code {
                        38 => a.fg = color,
                        48 => a.bg = color,
                        _ => {}
                    }
                    i += used;
                }
                59 | 53 | 55 => {}
                other => self.unknown.push(format!("SGR {other}")),
            }
            i += 1;
        }
    }

    fn inside_lr(&self) -> bool {
        (self.left..=self.right).contains(&self.x)
    }

    fn home(&mut self) {
        (self.x, self.y) = if self.origin {
            (self.left, self.top)
        } else {
            (0, 0)
        };
        self.pending = false;
    }

    fn goto(&mut self, col: usize, row: usize) {
        let (col, row) = if self.origin {
            (
                (col + self.left).min(self.right),
                (row + self.top).min(self.bottom),
            )
        } else {
            (col, row)
        };
        self.x = col.min(self.w - 1);
        self.y = row.min(self.h - 1);
        self.pending = false;
    }

    fn carriage_return(&mut self) {
        self.x = if self.lrmm && self.x >= self.left {
            self.left
        } else {
            0
        };
        self.pending = false;
    }

    fn index(&mut self) {
        self.pending = false;
        if self.y == self.bottom {
            if self.inside_lr() {
                self.scroll_rows(self.top, self.bottom, 1, true);
            }
        } else if self.y + 1 < self.h {
            self.y += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending = false;
        if self.y == self.top {
            if self.inside_lr() {
                self.scroll_rows(self.top, self.bottom, 1, false);
            }
        } else {
            self.y = self.y.saturating_sub(1);
        }
    }

    fn tab_forward(&mut self, n: usize) {
        let ceil = if self.x <= self.right {
            self.right
        } else {
            self.w - 1
        };
        for _ in 0..n {
            let mut x = self.x;
            while x < ceil {
                x += 1;
                if self.tabs[x] {
                    break;
                }
            }
            self.x = x;
        }
        self.pending = false;
    }

    /// Blank a wide glyph that column `x` of row `y` splits, as overwriting
    /// either half does.
    fn unhook(&mut self, y: usize, x: usize) {
        if x == 0 || x >= self.w {
            return;
        }
        let i = y * self.w + x;
        if self.cells[i].width == 0 {
            let attrs = self.cells[i - 1].attrs;
            self.cells[i - 1] = Cell::blank(attrs);
            self.cells[i] = Cell::blank(attrs);
        }
    }

    /// What an erase leaves: a blank with the pen's background, and with
    /// its foreground where the terminal keeps it.
    fn erased(&self) -> Cell {
        let fg = if self.vt420 {
            self.pen.fg
        } else {
            Col::Default
        };
        Cell::blank(Attrs {
            fg,
            bg: self.pen.bg,
            ..Attrs::default()
        })
    }

    fn erase_cells(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let blank = self.erased();
        let (fy, fx) = (from / self.w, from % self.w);
        self.unhook(fy, fx);
        if to < self.w * self.h {
            self.unhook(to / self.w, to % self.w);
        }
        for c in &mut self.cells[from..to] {
            *c = blank.clone();
        }
        self.pending = false;
    }

    /// Shift columns `x..=right` of row `y` by `n`: left when deleting,
    /// right when inserting, opening blanks.
    fn shift_row(&mut self, y: usize, x: usize, right: usize, n: usize, delete: bool) {
        let row = y * self.w;
        self.unhook(y, x);
        self.unhook(y, right + 1);
        let blank = self.erased();
        let span = &mut self.cells[row + x..=row + right];
        let n = n.min(span.len());
        if delete {
            span.rotate_left(n);
            let len = span.len();
            span[len - n..].iter_mut().for_each(|c| *c = blank.clone());
        } else {
            span.rotate_right(n);
            span[..n].iter_mut().for_each(|c| *c = blank.clone());
        }
        // A wide glyph pushed across the edge leaves its first half.
        let last = row + right;
        if self.cells[last].width == 2 {
            self.cells[last] = blank.clone();
        }
        if self.cells[row + x].width == 0 {
            self.cells[row + x] = blank;
        }
    }

    /// Scroll rows `top..=bottom` within the left and right margins by `n`:
    /// up when `up`, opening blanks.
    fn scroll_rows(&mut self, top: usize, bottom: usize, n: usize, up: bool) {
        let (l, r) = (self.left, self.right);
        let n = n.min(bottom + 1 - top);
        let blank = self.erased();
        let rows: Vec<usize> = if up {
            (top..=bottom).collect()
        } else {
            (top..=bottom).rev().collect()
        };
        for &y in &rows {
            let src = if up { y + n } else { y.wrapping_sub(n) };
            let from_inside = if up { src <= bottom } else { y >= top + n };
            for x in l..=r {
                self.cells[y * self.w + x] = if from_inside {
                    self.cells[src * self.w + x].clone()
                } else {
                    blank.clone()
                };
            }
        }
        if l > 0 || r + 1 < self.w {
            for y in top..=bottom {
                self.unhook(y, l);
                self.unhook(y, r + 1);
            }
        }
    }

    /// Shift columns `l..=r` of rows `t..=b` by `n`: left when `left`.
    fn shift_columns(&mut self, l: usize, r: usize, t: usize, b: usize, n: usize, left: bool) {
        for y in t..=b {
            self.shift_row(y, l, r, n, left);
        }
    }

    fn print(&mut self, c: char) {
        let c = if self.shifted && self.graphics {
            match c {
                '`'..='~' => DEC_GRAPHICS[c as usize - 0x60],
                // Terminals disagree on these.
                '_' | '+' | ',' | '-' | '.' | '0' => {
                    self.unknown.push(format!("{c:?} in DEC Special Graphics"));
                    c
                }
                _ => c,
            }
        } else {
            c
        };
        let zwj = c == '\u{200d}';
        let width = usize::from(char_width(c, false));
        if (width == 0 || self.joining) && !zwj || zwj || c == '\u{fe0f}' {
            if let Some((x, y)) = self.last {
                let i = y * self.w + x;
                self.cells[i].text.push(c);
                if c == '\u{fe0f}' && self.cells[i].width == 1 && x + 1 < self.w {
                    self.cells[i].width = 2;
                    self.cells[i + 1] = Cell {
                        text: String::new(),
                        width: 0,
                        attrs: self.cells[i].attrs,
                    };
                    if self.x == x + 1 && x + 2 <= self.right + 1 {
                        self.x = x + 2;
                        if self.x > self.right {
                            self.x = self.right;
                            self.pending = true;
                        }
                    }
                }
                self.joining = zwj;
                return;
            }
            if width == 0 {
                return;
            }
        }
        self.joining = false;
        self.put(c.to_string(), width.max(1));
    }

    fn put(&mut self, text: String, width: usize) {
        if self.pending && self.autowrap {
            self.carriage_return();
            self.index();
        }
        let right = if self.x <= self.right {
            self.right
        } else {
            self.w - 1
        };
        if self.x + width > right + 1 {
            if self.autowrap {
                // A wide glyph that does not fit wraps whole.
                for x in self.x..=right {
                    self.unhook(self.y, x);
                    self.cells[self.y * self.w + x] = self.erased();
                }
                self.carriage_return();
                self.index();
            } else {
                self.x = right + 1 - width;
            }
        }
        if self.insert {
            self.shift_row(self.y, self.x, right, width, false);
        }
        let (x, y) = (self.x, self.y);
        let row = y * self.w;
        self.unhook(y, x);
        self.unhook(y, x + width);
        self.cells[row + x] = Cell {
            text,
            width: width as u8,
            attrs: self.pen,
        };
        for k in 1..width {
            self.cells[row + x + k] = Cell {
                text: String::new(),
                width: 0,
                attrs: self.pen,
            };
        }
        self.last = Some((x, y));
        if x + width > right {
            self.x = right;
            self.pending = true;
        } else {
            self.x = x + width;
            self.pending = false;
        }
    }
}

/// DEC Special Graphics from `` ` `` to `~`.
const DEC_GRAPHICS: [char; 31] = [
    '◆', '▒', '␉', '␌', '␍', '␊', '°', '±', '␤', '␋', '┘', '┐', '┌', '└', '┼', '⎺', '⎻', '─', '⎼',
    '⎽', '├', '┤', '┴', '┬', '│', '≤', '≥', 'π', '≠', '£', '·',
];
