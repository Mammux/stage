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
        Rect::new(x0.min(x1), y0.min(y1), dx + 1, -dy + 1).intersect(&self.bounds())
    }

    /// Copy `from` (a rectangle of `src`) to `x, y` on this canvas.
    pub fn blit(&mut self, src: &Canvas, from: Rect, x: i32, y: i32) -> Rect {
        // Clip the source to its canvas, then the destination to ours.
        let asked = from;
        let from = from.intersect(&src.bounds());
        let (x, y) = (x + from.x - asked.x, y + from.y - asked.y);
        let to = Rect::new(x, y, from.w, from.h).intersect(&self.bounds());
        let (sx, sy) = (from.x + to.x - x, from.y + to.y - y);
        let (w, h) = (to.w, to.h);
        if to.is_empty() {
            return Rect::EMPTY;
        }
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
}
