//! Software drawing on 32-bit surfaces (GUI design, "Primitives").
//!
//! A [`Canvas`] is a pointer, a size and a stride: a GPU framebuffer, a
//! window's surface buffer, or one frame of it. Pixels are `u32`s of
//! `0x00RRGGBB` (virtio-gpu's `B8G8R8X8` in memory). Every drawing call
//! clips to the canvas and returns the rectangle it changed, the damage
//! to `#present` or `#flush`.

/// A rectangle in pixels. Empty when `w` or `h` is not positive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const EMPTY: Rect = Rect { x: 0, y: 0, w: 0, h: 0 };

    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    /// The part of `self` inside `o`.
    pub fn intersect(&self, o: &Rect) -> Rect {
        let (x0, y0) = (self.x.max(o.x), self.y.max(o.y));
        let (x1, y1) = (self.right().min(o.right()), self.bottom().min(o.bottom()));
        if x1 <= x0 || y1 <= y0 {
            Rect::EMPTY
        } else {
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        }
    }

    /// The smallest rectangle holding both (an empty one adds nothing).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let (x0, y0) = (self.x.min(o.x), self.y.min(o.y));
        let (x1, y1) = (self.right().max(o.right()), self.bottom().max(o.bottom()));
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    /// Moved by `dx, dy`.
    pub const fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

/// `0x00RRGGBB`.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// `src` over `dst` with `alpha` (0 to 255) as the weight of `src`.
pub const fn blend(dst: u32, src: u32, alpha: u32) -> u32 {
    let a = alpha;
    let na = 255 - a;
    let rb = ((src & 0xff_00ff) * a + (dst & 0xff_00ff) * na + 0x80_0080) >> 8 & 0xff_00ff;
    let g = ((src & 0x00_ff00) * a + (dst & 0x00_ff00) * na + 0x00_8000) >> 8 & 0x00_ff00;
    rb | g
}

/// A surface to draw on.
#[derive(Clone, Copy, Debug)]
pub struct Canvas {
    base: *mut u32,
    pub width: i32,
    pub height: i32,
    /// Pixels per row.
    stride: usize,
}

impl Canvas {
    /// A canvas over memory at `addr`: `width` × `height` pixels with rows
    /// `stride` bytes apart.
    ///
    /// # Safety
    /// The memory must be mapped writable for as long as the canvas is
    /// drawn on, and hold `height` rows of `stride` bytes.
    pub const unsafe fn new(addr: u64, width: u32, height: u32, stride: u32) -> Canvas {
        Canvas { base: addr as *mut u32, width: width as i32, height: height as i32, stride: stride as usize / 4 }
    }

    /// The whole canvas.
    pub const fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// Bytes per row.
    pub const fn stride(&self) -> u32 {
        (self.stride * 4) as u32
    }

    pub fn addr(&self) -> u64 {
        self.base as u64
    }

    fn row(&self, y: i32) -> *mut u32 {
        // SAFETY: callers pass a y inside the canvas.
        unsafe { self.base.add(y as usize * self.stride) }
    }

    /// The pixel at `x, y` (0 outside the canvas).
    pub fn get(&self, x: i32, y: i32) -> u32 {
        if self.bounds().contains(x, y) {
            unsafe { self.row(y).add(x as usize).read_volatile() }
        } else {
            0
        }
    }

    pub fn put(&mut self, x: i32, y: i32, c: u32) {
        if self.bounds().contains(x, y) {
            unsafe { self.row(y).add(x as usize).write_volatile(c) }
        }
    }

    /// Fill `r` with `c`.
    pub fn fill(&mut self, r: Rect, c: u32) -> Rect {
        let r = r.intersect(&self.bounds());
        for y in r.y..r.bottom() {
            // SAFETY: r is inside the canvas.
            let row = unsafe { core::slice::from_raw_parts_mut(self.row(y).add(r.x as usize), r.w as usize) };
            row.fill(c);
        }
        r
    }

    /// Blend `c` over `r` with `alpha` (0 to 255).
    pub fn shade(&mut self, r: Rect, c: u32, alpha: u32) -> Rect {
        let r = r.intersect(&self.bounds());
        for y in r.y..r.bottom() {
            let row = unsafe { core::slice::from_raw_parts_mut(self.row(y).add(r.x as usize), r.w as usize) };
            for p in row {
                *p = blend(*p, c, alpha);
            }
        }
        r
    }

    /// The outline of `r`, `t` pixels thick, inside it.
    pub fn frame(&mut self, r: Rect, t: i32, c: u32) -> Rect {
        self.fill(Rect::new(r.x, r.y, r.w, t), c);
        self.fill(Rect::new(r.x, r.bottom() - t, r.w, t), c);
        self.fill(Rect::new(r.x, r.y + t, t, r.h - 2 * t), c);
        self.fill(Rect::new(r.right() - t, r.y + t, t, r.h - 2 * t), c);
        r.intersect(&self.bounds())
    }

    /// A line from `x0, y0` to `x1, y1` (Bresenham), both ends included.
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) -> Rect {
        let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
        let (sx, sy) = (if x0 < x1 { 1 } else { -1 }, if y0 < y1 { 1 } else { -1 });
        let (mut x, mut y, mut err) = (x0, y0, dx + dy);
        loop {
            self.put(x, y, c);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
        line_box(x0, y0, x1, y1).intersect(&self.bounds())
    }

    /// Copy `from` (a rectangle of `src`) to `x, y` on this canvas.
    pub fn blit(&mut self, src: &Canvas, from: Rect, x: i32, y: i32) -> Rect {
        let Some((to, sx, sy)) = blit_rects(src.bounds(), self.bounds(), from, x, y) else { return Rect::EMPTY };
        let (w, h) = (to.w, to.h);
        for r in 0..h {
            // SAFETY: both rows are inside their canvases; distinct
            // canvases or, for the same one, copy semantics of `copy`.
            unsafe { core::ptr::copy(src.row(sy + r).add(sx as usize), self.row(to.y + r).add(to.x as usize), w as usize) };
        }
        Rect::new(to.x, to.y, w, h)
    }

    /// A sub-canvas for `r` (clipped), sharing the pixels: drawing at
    /// `0, 0` on it draws at `r.x, r.y` here.
    pub fn view(&self, r: Rect) -> Canvas {
        let r = r.intersect(&self.bounds());
        Canvas { base: if r.is_empty() { self.base } else { self.row(r.y).wrapping_add(r.x as usize) }, width: r.w.max(0), height: r.h.max(0), stride: self.stride }
    }
}

/// Text cells are 8 pixels wide and 16 high ([`crate::font`]).
pub const CHAR_W: i32 = 8;
pub const CHAR_H: i32 = 16;

impl Canvas {
    /// Character `ch` with its cell's top left at `x, y`, in `fg` over
    /// `bg` (`None` leaves the background). Bytes outside printable ASCII
    /// show as `?`.
    pub fn glyph(&mut self, x: i32, y: i32, ch: u8, fg: u32, bg: Option<u32>) -> Rect {
        let cell = Rect::new(x, y, CHAR_W, CHAR_H);
        if cell.intersect(&self.bounds()).is_empty() {
            return Rect::EMPTY;
        }
        let ch = if (0x20..0x7f).contains(&ch) { ch } else { b'?' };
        let g = &crate::font::GLYPHS[(ch - 0x20) as usize];
        for (r, bits) in g.iter().enumerate() {
            for dy in 0..2 {
                let py = y + 2 * r as i32 + dy;
                for col in 0..8 {
                    if bits >> col & 1 != 0 {
                        self.put(x + col, py, fg);
                    } else if let Some(b) = bg {
                        self.put(x + col, py, b);
                    }
                }
            }
        }
        cell.intersect(&self.bounds())
    }

    /// A line of text from `x, y`; the damage.
    pub fn text(&mut self, x: i32, y: i32, s: &[u8], fg: u32, bg: Option<u32>) -> Rect {
        let mut d = Rect::EMPTY;
        for (i, &ch) in s.iter().enumerate() {
            d = d.union(&self.glyph(x + i as i32 * CHAR_W, y, ch, fg, bg));
        }
        d
    }

    /// A filled disc, antialiased: centre `cx, cy` and radius `r` in
    /// [`SUB`]ths of a pixel, blended over what is there. The damage.
    pub fn disc(&mut self, cx: i32, cy: i32, r: i32, c: u32) -> Rect {
        let b = disc_box(cx, cy, r).intersect(&self.bounds());
        let (inner, outer) = (sq(r - SUB / 2), sq(r + SUB / 2));
        for y in b.y..b.bottom() {
            let dy = (y * SUB + SUB / 2 - cy) as i64;
            for x in b.x..b.right() {
                let dx = (x * SUB + SUB / 2 - cx) as i64;
                let d2 = dx * dx + dy * dy;
                self.cover(x, y, d2, inner, outer, r, c);
            }
        }
        b
    }

    /// A line segment with round ends (a capsule), antialiased: from
    /// `x0, y0` to `x1, y1`, `width` wide, all in [`SUB`]ths of a pixel.
    /// The damage.
    pub fn capsule(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, c: u32) -> Rect {
        let hw = width / 2;
        let b = capsule_box(x0, y0, x1, y1, width).intersect(&self.bounds());
        let (vx, vy) = ((x1 - x0) as i64, (y1 - y0) as i64);
        let vv = (vx * vx + vy * vy).max(1);
        let (inner, outer) = (sq(hw - SUB / 2), sq(hw + SUB / 2));
        // Pixels this far across the line (times its length) miss it.
        let reject = (hw as u64 + SUB as u64) * ((vv as u64).isqrt() + 1);
        for y in b.y..b.bottom() {
            let wy = (y * SUB + SUB / 2 - y0) as i64;
            for x in b.x..b.right() {
                let wx = (x * SUB + SUB / 2 - x0) as i64;
                // The squared distance to the segment: to an end beyond
                // it, else across it.
                let t = wx * vx + wy * vy;
                let d2 = if t <= 0 {
                    wx * wx + wy * wy
                } else if t >= vv {
                    let (ex, ey) = (wx - vx, wy - vy);
                    ex * ex + ey * ey
                } else {
                    let cross = wx * vy - wy * vx;
                    // Cheap rejection before the division.
                    if cross.unsigned_abs() >= reject {
                        continue;
                    }
                    cross * cross / vv
                };
                self.cover(x, y, d2, inner, outer, hw, c);
            }
        }
        b
    }

    /// Blend `c` into pixel `x, y` by how much of it lies within `r` of a
    /// shape, given its squared distance `d2` from the shape's edge
    /// centre (all in [`SUB`]ths).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn cover(&mut self, x: i32, y: i32, d2: i64, inner: i64, outer: i64, r: i32, c: u32) {
        if d2 >= outer {
            return;
        }
        let p = unsafe { self.row(y).add(x as usize) };
        if d2 <= inner {
            unsafe { p.write_volatile(c) };
            return;
        }
        let d = (d2 as u64).isqrt() as i32;
        let a = ((r + SUB / 2 - d).clamp(0, SUB) * 255 / SUB) as u32;
        unsafe { p.write_volatile(blend(p.read_volatile(), c, a)) };
    }
}

/// Coordinates of the antialiased shapes ([`Canvas::disc`],
/// [`Canvas::capsule`]) are in 256ths of a pixel.
pub const SUB: i32 = protocols::drawlist::SUB;

/// The pixels [`Canvas::line`] may touch, before clipping.
pub const fn line_box(x0: i32, y0: i32, x1: i32, y1: i32) -> Rect {
    let (lx, ly) = (if x0 < x1 { x0 } else { x1 }, if y0 < y1 { y0 } else { y1 });
    Rect::new(lx, ly, (x1 - x0).abs() + 1, (y1 - y0).abs() + 1)
}

/// The pixels [`Canvas::disc`] may touch, before clipping.
pub const fn disc_box(cx: i32, cy: i32, r: i32) -> Rect {
    Rect::new((cx - r) / SUB - 1, (cy - r) / SUB - 1, 2 * r / SUB + 3, 2 * r / SUB + 3)
}

/// The pixels [`Canvas::capsule`] may touch, before clipping.
pub const fn capsule_box(x0: i32, y0: i32, x1: i32, y1: i32, width: i32) -> Rect {
    let hw = width / 2;
    let (lx, ly) = (if x0 < x1 { x0 } else { x1 } - hw, if y0 < y1 { y0 } else { y1 } - hw);
    let (hx, hy) = (if x0 > x1 { x0 } else { x1 } + hw, if y0 > y1 { y0 } else { y1 } + hw);
    Rect::new(lx / SUB - 1, ly / SUB - 1, (hx - lx) / SUB + 3, (hy - ly) / SUB + 3)
}

/// How [`Canvas::blit`] clips: `from` of a source with bounds `src` to
/// `x, y` of a destination with bounds `dst`. The destination rectangle
/// and the source's top left, or `None` if nothing is copied.
pub fn blit_rects(src: Rect, dst: Rect, from: Rect, x: i32, y: i32) -> Option<(Rect, i32, i32)> {
    // Clip the source to its canvas, then the destination to ours.
    let asked = from;
    let from = from.intersect(&src);
    let (x, y) = (x + from.x - asked.x, y + from.y - asked.y);
    let to = Rect::new(x, y, from.w, from.h).intersect(&dst);
    if to.is_empty() {
        return None;
    }
    Some((to, from.x + to.x - x, from.y + to.y - y))
}

/// Something to draw on: a [`Canvas`] (pixels), or a list window's pen
/// (`rt::display::Pen`, which records draw-list commands for the
/// compositor). Drawing code written against it serves both, and every
/// call returns the same damage either way.
pub trait Draw: Sized {
    /// The whole drawing area, at `0, 0`.
    fn bounds(&self) -> Rect;
    fn fill(&mut self, r: Rect, c: u32) -> Rect;
    fn shade(&mut self, r: Rect, c: u32, alpha: u32) -> Rect;
    fn frame(&mut self, r: Rect, t: i32, c: u32) -> Rect;
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) -> Rect;
    fn text(&mut self, x: i32, y: i32, s: &[u8], fg: u32, bg: Option<u32>) -> Rect;
    fn disc(&mut self, cx: i32, cy: i32, r: i32, c: u32) -> Rect;
    #[allow(clippy::too_many_arguments)]
    fn capsule(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, c: u32) -> Rect;
    /// Copy `from` of `src` (of the same kind: another frame or layer of
    /// the same window) to `x, y`.
    fn blit(&mut self, src: &Self, from: Rect, x: i32, y: i32) -> Rect;
    /// A sub-area sharing the pixels, as [`Canvas::view`].
    fn view(&self, r: Rect) -> Self;
}

impl Draw for Canvas {
    fn bounds(&self) -> Rect {
        Canvas::bounds(self)
    }
    fn fill(&mut self, r: Rect, c: u32) -> Rect {
        Canvas::fill(self, r, c)
    }
    fn shade(&mut self, r: Rect, c: u32, alpha: u32) -> Rect {
        Canvas::shade(self, r, c, alpha)
    }
    fn frame(&mut self, r: Rect, t: i32, c: u32) -> Rect {
        Canvas::frame(self, r, t, c)
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) -> Rect {
        Canvas::line(self, x0, y0, x1, y1, c)
    }
    fn text(&mut self, x: i32, y: i32, s: &[u8], fg: u32, bg: Option<u32>) -> Rect {
        Canvas::text(self, x, y, s, fg, bg)
    }
    fn disc(&mut self, cx: i32, cy: i32, r: i32, c: u32) -> Rect {
        Canvas::disc(self, cx, cy, r, c)
    }
    fn capsule(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, c: u32) -> Rect {
        Canvas::capsule(self, x0, y0, x1, y1, width, c)
    }
    fn blit(&mut self, src: &Canvas, from: Rect, x: i32, y: i32) -> Rect {
        Canvas::blit(self, src, from, x, y)
    }
    fn view(&self, r: Rect) -> Canvas {
        Canvas::view(self, r)
    }
}

pub use protocols::drawlist::Cmd;

/// The damage `cmd` makes on a drawing area of `area` (its bounds, at
/// `0, 0`): what the [`Canvas`] call would return. A blit's source is a
/// layer the same size as the area's layer, `layer`.
pub fn cmd_damage(area: Rect, layer: Rect, cmd: &Cmd) -> Rect {
    let r = match *cmd {
        Cmd::Target { .. } => Rect::EMPTY,
        Cmd::Fill { x, y, w, h, .. } | Cmd::Shade { x, y, w, h, .. } | Cmd::Frame { x, y, w, h, .. } => Rect::new(x, y, w, h),
        Cmd::Line { x0, y0, x1, y1, .. } => line_box(x0, y0, x1, y1),
        Cmd::Text { x, y, text, .. } => Rect::new(x, y, text.len() as i32 * CHAR_W, CHAR_H),
        Cmd::Disc { cx, cy, r, .. } => disc_box(cx, cy, r),
        Cmd::Capsule { x0, y0, x1, y1, width, .. } => capsule_box(x0, y0, x1, y1, width),
        Cmd::Blit { x, y, w, h, to_x, to_y, .. } => return blit_rects(layer, area, Rect::new(x, y, w, h), to_x, to_y).map_or(Rect::EMPTY, |r| r.0),
    };
    r.intersect(&area)
}

/// Draw `cmd` on `c`; `layer(k)` is layer `k` for a blit's source (`None`
/// if there is no such layer: the blit does nothing). The damage.
/// `Target` does nothing here: the caller picks the canvas.
pub fn render(c: &mut Canvas, cmd: &Cmd, layer: impl Fn(u8) -> Option<Canvas>) -> Rect {
    match *cmd {
        Cmd::Target { .. } => Rect::EMPTY,
        Cmd::Fill { x, y, w, h, colour } => c.fill(Rect::new(x, y, w, h), colour),
        Cmd::Shade { x, y, w, h, colour, alpha } => c.shade(Rect::new(x, y, w, h), colour, alpha as u32),
        Cmd::Frame { x, y, w, h, t, colour } => c.frame(Rect::new(x, y, w, h), t, colour),
        Cmd::Line { x0, y0, x1, y1, colour } => c.line(x0, y0, x1, y1, colour),
        Cmd::Text { x, y, fg, bg, text } => c.text(x, y, text, fg, bg),
        Cmd::Disc { cx, cy, r, colour } => c.disc(cx, cy, r, colour),
        Cmd::Capsule { x0, y0, x1, y1, width, colour } => c.capsule(x0, y0, x1, y1, width, colour),
        Cmd::Blit { src, x, y, w, h, to_x, to_y } => match layer(src) {
            Some(s) => c.blit(&s, Rect::new(x, y, w, h), to_x, to_y),
            None => Rect::EMPTY,
        },
    }
}

const fn sq(v: i32) -> i64 {
    let v = if v < 0 { 0 } else { v as i64 };
    v * v
}

/// `sin` of `a` half-degrees (0 to 719, clockwise from 12 o'clock for a
/// dial), scaled by 16384.
pub fn sin_half_deg(a: i32) -> i32 {
    let a = a.rem_euclid(720);
    match a {
        0..=180 => SIN[a as usize] as i32,
        181..=360 => SIN[(360 - a) as usize] as i32,
        361..=540 => -(SIN[(a - 360) as usize] as i32),
        _ => -(SIN[(720 - a) as usize] as i32),
    }
}

/// `cos` of `a` half-degrees, scaled by 16384.
pub fn cos_half_deg(a: i32) -> i32 {
    sin_half_deg(a + 180)
}

/// `sin` at every half degree from 0 to 90, scaled by 16384.
const SIN: [u16; 181] = [
    0, 143, 286, 429, 572, 715, 857, 1000, 1143, 1285, 1428, 1570,
    1713, 1855, 1997, 2139, 2280, 2422, 2563, 2704, 2845, 2986, 3126, 3266,
    3406, 3546, 3686, 3825, 3964, 4102, 4240, 4378, 4516, 4653, 4790, 4927,
    5063, 5199, 5334, 5469, 5604, 5738, 5872, 6005, 6138, 6270, 6402, 6533,
    6664, 6794, 6924, 7053, 7182, 7311, 7438, 7565, 7692, 7818, 7943, 8068,
    8192, 8316, 8438, 8561, 8682, 8803, 8923, 9043, 9162, 9280, 9397, 9514,
    9630, 9746, 9860, 9974, 10087, 10199, 10311, 10422, 10531, 10641, 10749, 10856,
    10963, 11069, 11174, 11278, 11381, 11484, 11585, 11686, 11786, 11885, 11982, 12080,
    12176, 12271, 12365, 12458, 12551, 12642, 12733, 12822, 12911, 12998, 13085, 13170,
    13255, 13338, 13421, 13502, 13583, 13662, 13741, 13818, 13894, 13970, 14044, 14117,
    14189, 14260, 14330, 14399, 14466, 14533, 14598, 14663, 14726, 14788, 14849, 14909,
    14968, 15025, 15082, 15137, 15191, 15244, 15296, 15346, 15396, 15444, 15491, 15537,
    15582, 15626, 15668, 15709, 15749, 15788, 15826, 15862, 15897, 15931, 15964, 15996,
    16026, 16055, 16083, 16110, 16135, 16159, 16182, 16204, 16225, 16244, 16262, 16279,
    16294, 16309, 16322, 16333, 16344, 16353, 16362, 16368, 16374, 16378, 16382, 16383,
    16384,
];
