//! Draw lists (remote windows design): drawing commands an app sends a
//! list window instead of pixels.
//!
//! A list window's `#draw` carries up to 2 KiB of commands as payload.
//! The compositor replays them with `rt::gfx` onto the window's layers,
//! which it keeps (the retained part: pixels, like a surface's frames),
//! so a list window shows exactly what a surface window would. Nothing in
//! a draw list is a capability, so list windows work through a bridge
//! proxy, over a link.
//!
//! A command is an opcode byte and its fields, little-endian. Every
//! message starts drawing on the whole of layer 0 until a [`Cmd::Target`],
//! so a message stands alone. Coordinates are 32-bit and signed; those of
//! the antialiased shapes are in [`SUB`]ths of a pixel.
//!
//! | Opcode | Command | Fields |
//! |---|---|---|
//! | 1 | `Target` | layer (byte), view x, y, w, h |
//! | 2 | `Fill` | x, y, w, h, colour |
//! | 3 | `Shade` | x, y, w, h, colour, alpha (byte) |
//! | 4 | `Frame` | x, y, w, h, thickness, colour |
//! | 5 | `Line` | x0, y0, x1, y1, colour |
//! | 6 | `Text` | x, y, colour, background, has background (byte), length (byte), bytes |
//! | 7 | `Disc` | cx, cy, r, colour |
//! | 8 | `Capsule` | x0, y0, x1, y1, width, colour |
//! | 9 | `Blit` | source layer (byte), x, y, w, h, to x, to y |

/// Sub-pixel units of the antialiased shapes (`rt::gfx::SUB`).
pub const SUB: i32 = 256;
/// The most layers a list window has.
pub const LAYERS_MAX: u64 = 4;
/// The most bytes of one `Text` command.
pub const TEXT_MAX: usize = 255;

/// One drawing command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd<'a> {
    /// Draw the following commands on `layer`, through a view of the
    /// rectangle `x, y, w, h` of it (`Canvas::view`).
    Target { layer: u8, x: i32, y: i32, w: i32, h: i32 },
    Fill { x: i32, y: i32, w: i32, h: i32, colour: u32 },
    Shade { x: i32, y: i32, w: i32, h: i32, colour: u32, alpha: u8 },
    Frame { x: i32, y: i32, w: i32, h: i32, t: i32, colour: u32 },
    Line { x0: i32, y0: i32, x1: i32, y1: i32, colour: u32 },
    Text { x: i32, y: i32, fg: u32, bg: Option<u32>, text: &'a [u8] },
    Disc { cx: i32, cy: i32, r: i32, colour: u32 },
    Capsule { x0: i32, y0: i32, x1: i32, y1: i32, width: i32, colour: u32 },
    /// Copy `x, y, w, h` of layer `src` to `to_x, to_y` in the view.
    Blit { src: u8, x: i32, y: i32, w: i32, h: i32, to_x: i32, to_y: i32 },
}

/// A draw list that does not decode: an unknown opcode or a command cut
/// short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

const TARGET: u8 = 1;
const FILL: u8 = 2;
const SHADE: u8 = 3;
const FRAME: u8 = 4;
const LINE: u8 = 5;
const TEXT: u8 = 6;
const DISC: u8 = 7;
const CAPSULE: u8 = 8;
const BLIT: u8 = 9;

impl Cmd<'_> {
    /// Bytes it takes encoded.
    pub fn len(&self) -> usize {
        1 + match self {
            Cmd::Target { .. } => 1 + 16,
            Cmd::Fill { .. } => 20,
            Cmd::Shade { .. } => 21,
            Cmd::Frame { .. } => 24,
            Cmd::Line { .. } => 20,
            Cmd::Text { text, .. } => 16 + 2 + text.len().min(TEXT_MAX),
            Cmd::Disc { .. } => 16,
            Cmd::Capsule { .. } => 24,
            Cmd::Blit { .. } => 1 + 24,
        }
    }

    /// Never: a command is at least its opcode.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Encode into the front of `out`; the bytes written, or `None` if it
    /// does not fit. A `Text` longer than [`TEXT_MAX`] is cut there.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let n = self.len();
        if out.len() < n {
            return None;
        }
        let mut w = Writer { out, at: 0 };
        match *self {
            Cmd::Target { layer, x, y, w: cw, h } => {
                w.byte(TARGET);
                w.byte(layer);
                w.words(&[x, y, cw, h]);
            }
            Cmd::Fill { x, y, w: cw, h, colour } => {
                w.byte(FILL);
                w.words(&[x, y, cw, h, colour as i32]);
            }
            Cmd::Shade { x, y, w: cw, h, colour, alpha } => {
                w.byte(SHADE);
                w.words(&[x, y, cw, h, colour as i32]);
                w.byte(alpha);
            }
            Cmd::Frame { x, y, w: cw, h, t, colour } => {
                w.byte(FRAME);
                w.words(&[x, y, cw, h, t, colour as i32]);
            }
            Cmd::Line { x0, y0, x1, y1, colour } => {
                w.byte(LINE);
                w.words(&[x0, y0, x1, y1, colour as i32]);
            }
            Cmd::Text { x, y, fg, bg, text } => {
                let text = &text[..text.len().min(TEXT_MAX)];
                w.byte(TEXT);
                w.words(&[x, y, fg as i32, bg.unwrap_or(0) as i32]);
                w.byte(bg.is_some() as u8);
                w.byte(text.len() as u8);
                w.out[w.at..w.at + text.len()].copy_from_slice(text);
            }
            Cmd::Disc { cx, cy, r, colour } => {
                w.byte(DISC);
                w.words(&[cx, cy, r, colour as i32]);
            }
            Cmd::Capsule { x0, y0, x1, y1, width, colour } => {
                w.byte(CAPSULE);
                w.words(&[x0, y0, x1, y1, width, colour as i32]);
            }
            Cmd::Blit { src, x, y, w: cw, h, to_x, to_y } => {
                w.byte(BLIT);
                w.byte(src);
                w.words(&[x, y, cw, h, to_x, to_y]);
            }
        }
        Some(n)
    }

    /// The command moved by `dx, dy` whole pixels (a blit's source stays).
    pub fn offset(&self, dx: i32, dy: i32) -> Self {
        let (sx, sy) = (dx * SUB, dy * SUB);
        match *self {
            Cmd::Target { layer, x, y, w, h } => Cmd::Target { layer, x: x + dx, y: y + dy, w, h },
            Cmd::Fill { x, y, w, h, colour } => Cmd::Fill { x: x + dx, y: y + dy, w, h, colour },
            Cmd::Shade { x, y, w, h, colour, alpha } => Cmd::Shade { x: x + dx, y: y + dy, w, h, colour, alpha },
            Cmd::Frame { x, y, w, h, t, colour } => Cmd::Frame { x: x + dx, y: y + dy, w, h, t, colour },
            Cmd::Line { x0, y0, x1, y1, colour } => Cmd::Line { x0: x0 + dx, y0: y0 + dy, x1: x1 + dx, y1: y1 + dy, colour },
            Cmd::Text { x, y, fg, bg, text } => Cmd::Text { x: x + dx, y: y + dy, fg, bg, text },
            Cmd::Disc { cx, cy, r, colour } => Cmd::Disc { cx: cx + sx, cy: cy + sy, r, colour },
            Cmd::Capsule { x0, y0, x1, y1, width, colour } => Cmd::Capsule { x0: x0 + sx, y0: y0 + sy, x1: x1 + sx, y1: y1 + sy, width, colour },
            Cmd::Blit { src, x, y, w, h, to_x, to_y } => Cmd::Blit { src, x, y, w, h, to_x: to_x + dx, to_y: to_y + dy },
        }
    }
}

struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn byte(&mut self, b: u8) {
        self.out[self.at] = b;
        self.at += 1;
    }

    fn words(&mut self, ws: &[i32]) {
        for w in ws {
            self.out[self.at..self.at + 4].copy_from_slice(&w.to_le_bytes());
            self.at += 4;
        }
    }
}

/// Decode the command at the front of `buf`, and its length.
pub fn decode(buf: &[u8]) -> Result<(Cmd<'_>, usize), Malformed> {
    let op = *buf.first().ok_or(Malformed)?;
    let word = |k: usize| -> Result<i32, Malformed> {
        let b = buf.get(k..k + 4).ok_or(Malformed)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let byte = |k: usize| buf.get(k).copied().ok_or(Malformed);
    let ws = |from: usize, n: usize| -> Result<[i32; 6], Malformed> {
        let mut out = [0; 6];
        for (i, o) in out.iter_mut().enumerate().take(n) {
            *o = word(from + 4 * i)?;
        }
        Ok(out)
    };
    let cmd = match op {
        TARGET => {
            let layer = byte(1)?;
            let [x, y, w, h, ..] = ws(2, 4)?;
            Cmd::Target { layer, x, y, w, h }
        }
        FILL => {
            let [x, y, w, h, c, _] = ws(1, 5)?;
            Cmd::Fill { x, y, w, h, colour: c as u32 }
        }
        SHADE => {
            let [x, y, w, h, c, _] = ws(1, 5)?;
            Cmd::Shade { x, y, w, h, colour: c as u32, alpha: byte(21)? }
        }
        FRAME => {
            let [x, y, w, h, t, c] = ws(1, 6)?;
            Cmd::Frame { x, y, w, h, t, colour: c as u32 }
        }
        LINE => {
            let [x0, y0, x1, y1, c, _] = ws(1, 5)?;
            Cmd::Line { x0, y0, x1, y1, colour: c as u32 }
        }
        TEXT => {
            let [x, y, fg, bg, ..] = ws(1, 4)?;
            let has_bg = byte(17)?;
            let n = byte(18)? as usize;
            let text = buf.get(19..19 + n).ok_or(Malformed)?;
            Cmd::Text { x, y, fg: fg as u32, bg: (has_bg != 0).then_some(bg as u32), text }
        }
        DISC => {
            let [cx, cy, r, c, ..] = ws(1, 4)?;
            Cmd::Disc { cx, cy, r, colour: c as u32 }
        }
        CAPSULE => {
            let [x0, y0, x1, y1, width, c] = ws(1, 6)?;
            Cmd::Capsule { x0, y0, x1, y1, width, colour: c as u32 }
        }
        BLIT => {
            let src = byte(1)?;
            let [x, y, w, h, to_x, to_y] = ws(2, 6)?;
            Cmd::Blit { src, x, y, w, h, to_x, to_y }
        }
        _ => return Err(Malformed),
    };
    Ok((cmd, cmd.len()))
}

/// The commands of a draw list in order; stops at the first malformed
/// one (which it yields as an error).
pub struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub const fn new(buf: &'a [u8]) -> Self {
        Reader { buf, at: 0 }
    }

    /// Bytes read so far.
    pub const fn position(&self) -> usize {
        self.at
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<Cmd<'a>, Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.buf.len() {
            return None;
        }
        match decode(&self.buf[self.at..]) {
            Ok((c, n)) => {
                self.at += n;
                Some(Ok(c))
            }
            Err(e) => {
                self.at = self.buf.len();
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> [Cmd<'static>; 10] {
        [
            Cmd::Target { layer: 2, x: 0, y: 32, w: 220, h: 32 },
            Cmd::Fill { x: -1, y: 2, w: 3, h: 4, colour: 0x00ff_8000 },
            Cmd::Shade { x: 1, y: 2, w: 3, h: 4, colour: 0x10_2030, alpha: 128 },
            Cmd::Frame { x: 1, y: 2, w: 30, h: 40, t: 2, colour: 7 },
            Cmd::Line { x0: 0, y0: 0, x1: -5, y1: 9, colour: 1 },
            Cmd::Text { x: 8, y: 16, fg: 0xdcdcdc, bg: None, text: b"12:34:56" },
            Cmd::Text { x: 8, y: 16, fg: 1, bg: Some(2), text: b"" },
            Cmd::Disc { cx: 110 * SUB, cy: 110 * SUB, r: 100 * SUB, colour: 0x181a20 },
            Cmd::Capsule { x0: 1, y0: 2, x1: 3, y1: 4, width: 5 * SUB / 2, colour: 9 },
            Cmd::Blit { src: 2, x: 0, y: 0, w: 220, h: 248, to_x: 0, to_y: 0 },
        ]
    }

    #[test]
    fn round_trip() {
        let mut buf = [0u8; 512];
        let mut at = 0;
        for c in all() {
            let n = c.encode(&mut buf[at..]).unwrap();
            assert_eq!(n, c.len());
            at += n;
        }
        let got: [Cmd; 10] = {
            let mut r = Reader::new(&buf[..at]);
            core::array::from_fn(|_| r.next().unwrap().unwrap())
        };
        assert_eq!(got, all());
    }

    /// The wire layout is pinned: a fill and a text command byte by byte.
    #[test]
    fn layouts() {
        let mut buf = [0u8; 64];
        let n = Cmd::Fill { x: 1, y: -1, w: 2, h: 3, colour: 0x00aa_bbcc }.encode(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[2, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 2, 0, 0, 0, 3, 0, 0, 0, 0xcc, 0xbb, 0xaa, 0][..]);
        let n = Cmd::Text { x: 4, y: 5, fg: 6, bg: Some(7), text: b"hi" }.encode(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[6, 4, 0, 0, 0, 5, 0, 0, 0, 6, 0, 0, 0, 7, 0, 0, 0, 1, 2, b'h', b'i'][..]);
        let n = Cmd::Target { layer: 1, x: 0, y: 0, w: 8, h: 9 }.encode(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 9, 0, 0, 0][..]);
    }

    #[test]
    fn malformed() {
        assert_eq!(decode(&[]), Err(Malformed));
        assert_eq!(decode(&[42]), Err(Malformed));
        // A fill cut short, and a text whose bytes are missing.
        assert_eq!(decode(&[2, 1, 0, 0]), Err(Malformed));
        assert_eq!(decode(&[6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, b'a']), Err(Malformed));
        let mut r = Reader::new(&[2, 1]);
        assert_eq!(r.next(), Some(Err(Malformed)));
        assert_eq!(r.next(), None);
    }

    #[test]
    fn long_text_is_cut_and_full_buffers_refuse() {
        let long = [b'x'; 300];
        let c = Cmd::Text { x: 0, y: 0, fg: 0, bg: None, text: &long };
        assert_eq!(c.len(), 1 + 18 + TEXT_MAX);
        let mut buf = [0u8; 400];
        let n = c.encode(&mut buf).unwrap();
        let (d, m) = decode(&buf[..n]).unwrap();
        assert_eq!((m, matches!(d, Cmd::Text { text, .. } if text.len() == TEXT_MAX)), (n, true));
        assert_eq!(Cmd::Fill { x: 0, y: 0, w: 0, h: 0, colour: 0 }.encode(&mut [0u8; 20]), None);
    }

    #[test]
    fn offset_moves_shapes_in_sub_pixels() {
        assert_eq!(Cmd::Disc { cx: 0, cy: 0, r: 1, colour: 0 }.offset(1, -2), Cmd::Disc { cx: SUB, cy: -2 * SUB, r: 1, colour: 0 });
        assert_eq!(Cmd::Blit { src: 1, x: 5, y: 5, w: 1, h: 1, to_x: 0, to_y: 0 }.offset(1, 1), Cmd::Blit { src: 1, x: 5, y: 5, w: 1, h: 1, to_x: 1, to_y: 1 });
    }
}
