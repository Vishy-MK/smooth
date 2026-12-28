//! Screenshots: what is being pointed at, and drawing on the picture afterwards.

use std::time::{Duration, Instant};

/// How long a recording is by now. It stands still while that is paused.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    before: Duration,
    since: Option<Instant>,
}
impl Clock {
    pub fn start(now: Instant) -> Self {
        Self { before: Duration::ZERO, since: Some(now) }
    }
    pub fn at(&self, now: Instant) -> Duration {
        self.before + self.since.map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }
    pub fn paused(&self) -> bool {
        self.since.is_none()
    }
    pub fn pause(&mut self, yes: bool, now: Instant) {
        if yes != self.paused() {
            *self = Self { before: self.at(now), since: (!yes).then_some(now) };
        }
    }
}

/// A box of pixels; `r` and `b` are just outside.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}
impl Area {
    pub fn new(l: i32, t: i32, r: i32, b: i32) -> Self {
        Self { l, t, r, b }
    }
    pub fn w(&self) -> i32 {
        self.r - self.l
    }
    pub fn h(&self) -> i32 {
        self.b - self.t
    }
    pub fn is_empty(&self) -> bool {
        self.r <= self.l || self.b <= self.t
    }
    pub fn has(&self, (x, y): (i32, i32)) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    /// What both have in common; nothing at all if they do not touch.
    pub fn and(self, o: Self) -> Self {
        let a = Self::new(self.l.max(o.l), self.t.max(o.t), self.r.min(o.r), self.b.min(o.b));
        if a.is_empty() {
            Self::default()
        } else {
            a
        }
    }
    /// The smallest box around both.
    pub fn with(self, o: Self) -> Self {
        match (self.is_empty(), o.is_empty()) {
            (true, _) => o,
            (_, true) => self,
            _ => Self::new(self.l.min(o.l), self.t.min(o.t), self.r.max(o.r), self.b.max(o.b)),
        }
    }
    pub fn grow(self, by: i32) -> Self {
        Self::new(self.l - by, self.t - by, self.r + by, self.b + by)
    }
    /// The part of a screen of this size to make a film of. Encoders want even numbers, and not too small ones.
    pub fn film(self, w: i32, h: i32) -> Self {
        let side = |from: i32, to: i32, max: i32| {
            let long = (to.min(max) - from.max(0)).max(128).min(max) & !1;
            let from = from.max(0).min(max - long);
            (from, from + long)
        };
        let ((l, r), (t, b)) = (side(self.l, self.r, w), side(self.t, self.b, h));
        Self::new(l, t, r, b)
    }
    pub fn shift(self, x: i32, y: i32) -> Self {
        Self::new(self.l + x, self.t + y, self.r + x, self.b + y)
    }
    /// What was dragged from one point to another; `None` while it is still a click.
    pub fn dragged(a: (i32, i32), b: (i32, i32)) -> Option<Self> {
        let s = Self::new(a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1));
        (s.w() > 4 && s.h() > 4).then_some(s)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Pen,
    Highlighter,
    Arrow,
    Blur,
}

struct Stroke {
    tool: Tool,
    /// Blue, green, red.
    colour: [u8; 3],
    /// Half of its width.
    half: f32,
    from: (f32, f32),
    last: (f32, f32),
    touched: Area,
}

/// A picture that is drawn on. Everything is worked out only where something changes.
pub struct Canvas {
    pub w: i32,
    pub h: i32,
    /// Opaque BGRA with everything on it.
    pub now: Vec<u8>,
    /// Without the stroke that is being drawn.
    base: Vec<u8>,
    /// How much of the stroke covers each pixel, so that it does not get darker where it crosses itself.
    mask: Vec<u8>,
    stroke: Option<Stroke>,
    /// What was there before each stroke.
    steps: Vec<(Area, Vec<u8>)>,
}

impl Canvas {
    pub fn new(w: u32, h: u32, bgra: Vec<u8>) -> Self {
        assert_eq!(bgra.len(), w as usize * h as usize * 4);
        Self { w: w as i32, h: h as i32, base: bgra.clone(), now: bgra, mask: vec![0; w as usize * h as usize], stroke: None, steps: vec![] }
    }
    pub fn changed(&self) -> bool {
        !self.steps.is_empty()
    }
    fn all(&self) -> Area {
        Area::new(0, 0, self.w, self.h)
    }
    /// Where a row of `a` lies among the pixels.
    fn row(&self, a: Area, y: i32) -> std::ops::Range<usize> {
        let at = |x: i32| (y as usize * self.w as usize + x as usize) * 4;
        at(a.l)..at(a.r)
    }

    pub fn begin(&mut self, tool: Tool, colour: [u8; 3], width: f32, p: (f32, f32)) -> Area {
        self.stroke = Some(Stroke { tool, colour, half: width / 2.0, from: p, last: p, touched: Area::default() });
        self.extend(p)
    }
    /// The pointer moved on. Returns what has to be shown again.
    pub fn extend(&mut self, p: (f32, f32)) -> Area {
        let Some(mut s) = self.stroke.take() else { return Area::default() };
        let before = s.touched;
        let dirty = match s.tool {
            Tool::Pen | Tool::Highlighter => {
                let new = self.line(s.last, p, s.half);
                s.touched = before.with(new);
                new
            }
            Tool::Arrow => {
                self.wipe(before);
                s.touched = self.arrow(s.from, p, s.half);
                before.with(s.touched)
            }
            Tool::Blur => {
                let (a, b) = (s.from, p);
                s.touched = Area::new(a.0.min(b.0) as i32, a.1.min(b.1) as i32, a.0.max(b.0) as i32, a.1.max(b.1) as i32).and(self.all());
                before.with(s.touched)
            }
        };
        if s.tool == Tool::Blur {
            self.restore(before);
            self.blur(s.touched);
        } else {
            self.ink(dirty, s.colour, if s.tool == Tool::Highlighter { 0.4 } else { 1.0 });
        }
        s.last = p;
        self.stroke = Some(s);
        dirty
    }
    pub fn finish(&mut self) {
        let Some(s) = self.stroke.take() else { return };
        self.wipe(s.touched);
        if s.touched.is_empty() {
            return;
        }
        let mut old = Vec::with_capacity((s.touched.w() * s.touched.h() * 4) as usize);
        for y in s.touched.t..s.touched.b {
            let r = self.row(s.touched, y);
            old.extend_from_slice(&self.base[r.clone()]);
            self.base[r.clone()].copy_from_slice(&self.now[r]);
        }
        self.steps.push((s.touched, old));
    }
    /// Take back the last stroke. Returns what has to be shown again.
    pub fn undo(&mut self) -> Area {
        self.finish();
        let Some((a, old)) = self.steps.pop() else { return Area::default() };
        for (y, old) in (a.t..a.b).zip(old.chunks_exact(a.w() as usize * 4)) {
            let r = self.row(a, y);
            self.base[r].copy_from_slice(old);
        }
        self.restore(a);
        a
    }

    fn restore(&mut self, a: Area) {
        for y in a.t..a.b {
            let r = self.row(a, y);
            self.now[r.clone()].copy_from_slice(&self.base[r]);
        }
    }
    fn wipe(&mut self, a: Area) {
        for y in a.t..a.b {
            let r = self.row(a, y);
            self.mask[r.start / 4..r.end / 4].fill(0);
        }
    }
    /// A line with round ends.
    fn line(&mut self, a: (f32, f32), b: (f32, f32), half: f32) -> Area {
        let out = half + 1.0;
        let area = Area::new((a.0.min(b.0) - out) as i32, (a.1.min(b.1) - out) as i32, (a.0.max(b.0) + out) as i32 + 1, (a.1.max(b.1) + out) as i32 + 1).and(self.all());
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = (dx * dx + dy * dy).max(1e-6);
        for y in area.t..area.b {
            for x in area.l..area.r {
                let (px, py) = (x as f32 + 0.5 - a.0, y as f32 + 0.5 - a.1);
                let k = ((px * dx + py * dy) / len).clamp(0.0, 1.0);
                let cover = (half + 0.5 - (px - k * dx).hypot(py - k * dy)).clamp(0.0, 1.0);
                let m = &mut self.mask[y as usize * self.w as usize + x as usize];
                *m = (*m).max((cover * 255.0) as u8);
            }
        }
        area
    }
    fn arrow(&mut self, a: (f32, f32), b: (f32, f32), half: f32) -> Area {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = dx.hypot(dy);
        let mut area = self.line(a, b, half);
        if len > 1.0 {
            let head = (half * 9.0).min(len * 0.6);
            for turn in [2.6f32, -2.6] {
                let (s, c) = turn.sin_cos();
                let tip = (b.0 + (dx * c - dy * s) / len * head, b.1 + (dx * s + dy * c) / len * head);
                let side = self.line(b, tip, half);
                area = area.with(side);
            }
        }
        area
    }
    fn ink(&mut self, a: Area, colour: [u8; 3], strength: f32) {
        for y in a.t..a.b {
            let r = self.row(a, y);
            let mask = &self.mask[r.start / 4..r.end / 4];
            for ((now, base), m) in self.now[r.clone()].as_chunks_mut::<4>().0.iter_mut().zip(self.base[r].as_chunks::<4>().0).zip(mask) {
                let k = (*m as f32 * strength) as u32;
                for i in 0..3 {
                    now[i] = ((base[i] as u32 * (255 - k) + colour[i] as u32 * k) / 255) as u8;
                }
            }
        }
    }
    /// Averages of large squares with soft transitions. What was there is gone, not just hard to read.
    fn blur(&mut self, a: Area) {
        if a.is_empty() {
            return;
        }
        let size = (self.w.max(self.h) / 90).clamp(10, 40);
        let (cols, rows) = ((a.w() + size - 1) / size, (a.h() + size - 1) / size);
        let mut cells = Vec::with_capacity((cols * rows) as usize);
        for j in 0..rows {
            for i in 0..cols {
                let q = Area::new(a.l + i * size, a.t + j * size, a.l + (i + 1) * size, a.t + (j + 1) * size).and(a);
                let mut sum = [0u32; 3];
                for y in q.t..q.b {
                    for p in self.base[self.row(q, y)].as_chunks::<4>().0 {
                        (0..3).for_each(|c| sum[c] += p[c] as u32);
                    }
                }
                cells.push(sum.map(|s| s as f32 / (q.w() * q.h()) as f32));
            }
        }
        // Between which two squares, and how far from the first.
        let between = |v: i32, n: i32| {
            let f = ((v as f32 + 0.5) / size as f32 - 0.5).clamp(0.0, (n - 1) as f32);
            (f as usize, (f as usize + 1).min(n as usize - 1), f.fract())
        };
        for y in a.t..a.b {
            let (j0, j1, fy) = between(y - a.t, rows);
            let r = self.row(a, y);
            for (x, p) in self.now[r].as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (i0, i1, fx) = between(x as i32, cols);
                let at = |i: usize, j: usize, c: usize| cells[j * cols as usize + i][c];
                for c in 0..3 {
                    let (top, low) = (at(i0, j0, c) * (1.0 - fx) + at(i1, j0, c) * fx, at(i0, j1, c) * (1.0 - fx) + at(i1, j1, c) * fx);
                    p[c] = (top * (1.0 - fy) + low * fy) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_leaves_out_the_pauses() {
        let t = Instant::now();
        let s = |n| t + Duration::from_secs(n);
        let mut c = Clock::start(t);
        c.pause(true, s(5));
        c.pause(true, s(7));
        assert!(c.paused() && c.at(s(60)) == Duration::from_secs(5));
        c.pause(false, s(60));
        c.pause(false, s(61));
        assert!(!c.paused() && c.at(s(63)) == Duration::from_secs(8));
    }
    #[test]
    fn films() {
        for (from, to) in [
            (Area::new(10, 20, 511, 420), Area::new(10, 20, 510, 420)),
            (Area::new(-50, -50, 5000, 5000), Area::new(0, 0, 1366, 768)),
            (Area::new(1360, 760, 1366, 768), Area::new(1238, 640, 1366, 768)),
        ] {
            assert_eq!(from.film(1366, 768), to);
        }
    }
    fn white(w: u32, h: u32) -> Canvas {
        Canvas::new(w, h, vec![255; (w * h * 4) as usize])
    }
    fn at(c: &Canvas, x: i32, y: i32) -> [u8; 4] {
        c.now.as_chunks::<4>().0[(y * c.w + x) as usize]
    }
    const RED: [u8; 3] = [0, 0, 255];

    #[test]
    fn a_drag_works_in_every_direction_and_a_click_is_none() {
        assert_eq!(Area::dragged((50, 40), (10, 20)), Some(Area::new(10, 20, 50, 40)));
        assert_eq!(Area::dragged((50, 40), (52, 41)), None);
    }
    #[test]
    fn strokes_can_be_taken_back_one_by_one() {
        let mut c = white(60, 40);
        let clean = c.now.clone();
        c.begin(Tool::Pen, RED, 6.0, (10.0, 10.0));
        c.extend((50.0, 10.0));
        c.finish();
        assert_eq!((at(&c, 30, 10), at(&c, 30, 30)), ([0, 0, 255, 255], [255; 4]));
        let one = c.now.clone();
        c.begin(Tool::Arrow, RED, 4.0, (5.0, 35.0));
        c.extend((50.0, 5.0));
        c.extend((55.0, 30.0));
        c.finish();
        assert_ne!(c.now, one);
        assert_eq!(at(&c, 50, 5), [255; 4], "an arrow leaves nothing where it only passed by");
        c.undo();
        assert!(c.now == one);
        c.undo();
        assert!(c.now == clean && !c.changed());
        assert!(c.undo().is_empty());
    }
    #[test]
    fn a_highlighter_does_not_darken_where_it_crosses_itself() {
        let mut c = white(60, 40);
        c.begin(Tool::Highlighter, RED, 10.0, (10.0, 20.0));
        c.extend((50.0, 20.0));
        let once = at(&c, 30, 20);
        c.extend((10.0, 20.0));
        assert_eq!(at(&c, 30, 20), once);
        assert!(once[0] > 100 && once[0] < 200, "what is below can still be read");
    }
    #[test]
    fn blur_leaves_no_detail_and_stays_in_its_box() {
        let stripes = (0..80 * 80).flat_map(|i| if i % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }).collect();
        let mut c = Canvas::new(80, 80, stripes);
        c.begin(Tool::Blur, RED, 1.0, (60.0, 60.0));
        c.extend((20.0, 20.0));
        c.finish();
        assert!((20..60).all(|x| (100..156).contains(&at(&c, x, 40)[0])));
        assert_eq!((at(&c, 18, 40)[0], at(&c, 19, 40)[0]), (0, 255));
    }
    #[test]
    fn drawing_over_the_edge_is_fine() {
        for tool in [Tool::Pen, Tool::Highlighter, Tool::Arrow, Tool::Blur] {
            let mut c = white(20, 20);
            c.begin(tool, RED, 8.0, (-30.0, 5.0));
            c.extend((90.0, 200.0));
            c.extend((-90.0, -200.0));
            c.finish();
            c.undo();
            assert!(c.now.iter().all(|v| *v == 255));
        }
    }
}
