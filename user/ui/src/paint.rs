//! Drawing the tree on anything that implements `rt::gfx::Draw`: a
//! surface's canvas or a list window's pen.

use rt::gfx::{Draw, Rect, CHAR_H, CHAR_W};

use crate::tree::metrics::*;
use crate::tree::{Id, Kind, Ui};

/// The toolkit's colours, which tests compare pixels with.
pub mod theme {
    use rt::gfx::rgb;
    /// The window's background.
    pub const WINDOW: u32 = rgb(44, 48, 58);
    pub const TEXT: u32 = rgb(220, 220, 220);
    /// Greyed-out text.
    pub const DIM: u32 = rgb(128, 134, 148);
    pub const BUTTON: u32 = rgb(68, 74, 88);
    pub const BUTTON_HOVER: u32 = rgb(82, 90, 106);
    /// A button held down, a ticked box, a slider's filled track, a
    /// focus ring, the selected line of a list.
    pub const ACCENT: u32 = rgb(64, 110, 170);
    pub const EDGE: u32 = rgb(24, 26, 32);
    /// The inside of fields, lists, check boxes and tracks.
    pub const WELL: u32 = rgb(26, 28, 34);
    pub const WELL_EDGE: u32 = rgb(92, 98, 112);
    pub const SELECTED_TEXT: u32 = rgb(255, 255, 255);
    pub const PROGRESS: u32 = rgb(84, 168, 104);
    pub const KNOB: u32 = rgb(214, 216, 222);
    pub const SEPARATOR: u32 = rgb(74, 80, 94);
    /// The cursor in a field.
    pub const CURSOR: u32 = rgb(240, 200, 90);
}
use theme::*;

/// What the app draws itself: its areas.
pub trait Painter {
    /// Draw area `id` on `d`, which is exactly the area (its top left is
    /// `0, 0`). It starts with whatever was there: fill it first.
    fn area<D: Draw>(&mut self, ui: &Ui, id: Id, d: &mut D);
}

/// An app with no areas.
impl Painter for () {
    fn area<D: Draw>(&mut self, _: &Ui, _: Id, _: &mut D) {}
}

impl Ui {
    /// Draw nodes `from..` that meet `region` on `d` (the whole window,
    /// at `0, 0`), clipped to it, until `budget` nodes have been drawn:
    /// where to go on from, or `None` once every node is drawn. Areas
    /// are drawn whole.
    pub fn paint<D: Draw, P: Painter>(&self, d: &mut D, region: Rect, from: usize, budget: usize, p: &mut P) -> Option<usize> {
        let region = region.intersect(&d.bounds());
        let mut drawn = 0;
        for i in from..self.len() {
            if drawn >= budget {
                return Some(i);
            }
            let n = self.node(i);
            let clip = n.rect.intersect(&region);
            if clip.is_empty() {
                continue;
            }
            if n.kind == Kind::Area {
                p.area(self, Id(i as u16), &mut d.view(n.rect));
            } else {
                let mut v = d.view(clip);
                self.paint_node(&mut v, i, n.rect.offset(-clip.x, -clip.y));
            }
            drawn += 1;
        }
        None
    }

    /// Draw node `i` at `r` on `d` (clipped to it already).
    fn paint_node<D: Draw>(&self, d: &mut D, i: usize, r: Rect) {
        let n = *self.node(i);
        let id = Id(i as u16);
        let focused = self.focus == i as u16 && self.active;
        let fg = if n.disabled { DIM } else { n.colour.unwrap_or(TEXT) };
        let text = self.text(id).as_bytes();
        match n.kind {
            Kind::Column | Kind::Row => {
                if i == 0 {
                    d.fill(r, WINDOW);
                }
            }
            Kind::Spacer => {}
            Kind::Separator => {
                d.fill(r, SEPARATOR);
            }
            Kind::Label => {
                let mut y = r.y + LABEL_PAD_Y;
                for line in text.split(|&c| c == b'\n') {
                    d.text(r.x, y, line, fg, None);
                    y += CHAR_H;
                }
            }
            Kind::Button => {
                let held = self.pressed == i as u16 && self.hover == i as u16;
                let face = if n.disabled {
                    BUTTON
                } else if held {
                    ACCENT
                } else if self.hover == i as u16 {
                    BUTTON_HOVER
                } else {
                    BUTTON
                };
                d.fill(r, face);
                d.frame(r, 1, if focused { ACCENT } else { EDGE });
                if focused && !held {
                    d.frame(Rect::new(r.x + 1, r.y + 1, r.w - 2, r.h - 2), 1, ACCENT);
                }
                let w = rt::utf8::count(text) as i32 * CHAR_W;
                d.text(r.x + (r.w - w) / 2, r.y + (r.h - CHAR_H) / 2, text, fg, None);
            }
            Kind::Check => {
                let b = Rect::new(r.x, r.y + (r.h - BOX) / 2, BOX, BOX);
                d.fill(b, if n.value != 0 { ACCENT } else { WELL });
                d.frame(b, 1, if focused { ACCENT } else { WELL_EDGE });
                if n.value != 0 {
                    // A tick: two strokes, two pixels thick.
                    let (x, y) = (b.x, b.y);
                    for t in 0..2 {
                        d.line(x + 3, y + 6 + t, x + 5, y + 8 + t, SELECTED_TEXT);
                        d.line(x + 5, y + 8 + t, x + 9, y + 4 + t, SELECTED_TEXT);
                    }
                }
                d.text(b.right() + BOX_GAP, r.y + (r.h - CHAR_H) / 2, text, fg, None);
            }
            Kind::Field => {
                d.fill(r, WELL);
                d.frame(r, 1, if focused { ACCENT } else { WELL_EDGE });
                let cols = ((r.w - 2 * FIELD_PAD) / CHAR_W).max(0) as usize;
                let shown = skip_chars(text, n.scroll as usize);
                let shown = take_chars(shown, cols);
                let ty = r.y + (r.h - CHAR_H) / 2;
                d.text(r.x + FIELD_PAD, ty, shown, fg, None);
                if focused {
                    let at = rt::utf8::count(&text[..n.value as usize]) as i32 - n.scroll;
                    d.fill(Rect::new(r.x + FIELD_PAD + at * CHAR_W - 1, ty - 1, 2, CHAR_H + 2), CURSOR);
                }
            }
            Kind::Slider => {
                let span = (r.w - KNOB_W).max(1);
                let kx = r.x + n.value * span / n.max.max(1);
                let ty = r.y + r.h / 2 - 2;
                d.fill(r, WINDOW);
                d.fill(Rect::new(r.x, ty, r.w, 4), WELL);
                d.fill(Rect::new(r.x, ty, kx - r.x + KNOB_W / 2, 4), if n.disabled { DIM } else { ACCENT });
                let knob = Rect::new(kx, r.y + 2, KNOB_W, r.h - 4);
                d.fill(knob, if n.disabled { DIM } else { KNOB });
                d.frame(knob, 1, if focused { ACCENT } else { EDGE });
            }
            Kind::Progress => {
                d.fill(r, WELL);
                d.frame(r, 1, WELL_EDGE);
                let w = (r.w - 4) * n.value / n.max.max(1);
                d.fill(Rect::new(r.x + 2, r.y + 2, w, r.h - 4), PROGRESS);
            }
            Kind::List => {
                d.fill(r, WELL);
                d.frame(r, 1, if focused { ACCENT } else { WELL_EDGE });
                let inner = Rect::new(r.x + 1, r.y + 2, r.w - 2, r.h - 4);
                let mut v = d.view(inner);
                let cols = ((inner.w - 2 * FIELD_PAD) / CHAR_W).max(0) as usize;
                for (k, line) in text.split(|&c| c == b'\n').enumerate().skip(n.scroll as usize) {
                    let y = (k as i32 - n.scroll) * ROW;
                    if y >= inner.h {
                        break;
                    }
                    let sel = k as i32 == n.value;
                    if sel {
                        v.fill(Rect::new(0, y, inner.w, ROW), if self.active { ACCENT } else { BUTTON });
                    }
                    v.text(FIELD_PAD, y + 2, take_chars(line, cols), if sel { SELECTED_TEXT } else { fg }, None);
                }
            }
            Kind::Area => {}
        }
    }
}

/// `s` without its first `n` characters.
fn skip_chars(s: &[u8], n: usize) -> &[u8] {
    let mut i = 0;
    for _ in 0..n {
        if i >= s.len() {
            break;
        }
        i += 1;
        while i < s.len() && s[i] & 0xc0 == 0x80 {
            i += 1;
        }
    }
    &s[i.min(s.len())..]
}

/// The first `n` characters of `s`.
fn take_chars(s: &[u8], n: usize) -> &[u8] {
    let rest = skip_chars(s, n);
    &s[..s.len() - rest.len()]
}
