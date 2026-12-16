//! `cargo xtask font BDF`: write `user/rt/src/font.rs` from Cozette's BDF
//! file (`cozette.bdf` from a Cozette release): the ASCII glyphs and the
//! set in [`MORE`], each placed in the 6 × 13 cell on Cozette's baseline.
//! Glyphs that do not fit the cell are left out and listed, except those
//! [`cut`] trims by a column.

use std::fmt::Write;

/// The cell, and the baseline's distance from its top.
const W: i32 = 6;
const H: i32 = 13;
const ASCENT: i32 = 10;

/// Code points beyond ASCII to take (ranges, inclusive): Latin-1, Greek,
/// Cyrillic, typographic punctuation, the euro sign, arrows, box
/// drawing, blocks, a few shapes, check marks.
const MORE: &[(u32, u32)] = &[
    (0xa0, 0xff),
    (0x391, 0x3a9),
    (0x3b1, 0x3c9),
    (0x401, 0x45f),
    (0x2013, 0x2014),
    (0x2018, 0x201e),
    (0x2020, 0x2022),
    (0x2026, 0x2026),
    (0x20ac, 0x20ac),
    (0x2190, 0x2195),
    (0x2500, 0x259f),
    (0x25b6, 0x25b6),
    (0x25c0, 0x25c0),
    (0x25cf, 0x25cf),
    (0x2713, 0x2713),
    (0x2717, 0x2717),
];

/// Cozette's licence, which the generated file carries.
const LICENCE: &str = "MIT License

Copyright (c) 2020, Slavfox

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the \"Software\"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.";

/// A glyph from the BDF file: its box (width, height, x and y offsets
/// from the origin on the baseline) and rows, leftmost pixel in the top
/// bit of `bits` columns.
struct Bdf {
    code: u32,
    bbx: [i32; 4],
    rows: Vec<u64>,
    bits: u32,
}

fn parse(text: &str) -> Vec<Bdf> {
    let mut out = Vec::new();
    let (mut code, mut bbx) = (None, [0; 4]);
    let mut lines = text.lines();
    while let Some(l) = lines.next() {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("ENCODING") => code = w.next().and_then(|v| v.parse::<i64>().ok()).filter(|&c| c >= 0).map(|c| c as u32),
            Some("BBX") => {
                for b in bbx.iter_mut() {
                    *b = w.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                }
            }
            Some("BITMAP") => {
                let (mut rows, mut bits) = (Vec::new(), 8);
                for l in lines.by_ref() {
                    let l = l.trim();
                    if l == "ENDCHAR" {
                        break;
                    }
                    bits = 4 * l.len() as u32;
                    rows.push(u64::from_str_radix(l, 16).unwrap_or(0));
                }
                if let Some(code) = code.take() {
                    out.push(Bdf { code, bbx, rows, bits });
                }
            }
            _ => {}
        }
    }
    out
}

/// `g` in the cell, bit 0 of a row its leftmost pixel; `None` if a lit
/// pixel falls outside, other than one column on the right where [`cut`]
/// allows it. `4`, a pixel too wide, moves left by one instead.
fn place(g: &Bdf) -> Option<[u8; H as usize]> {
    let [w, h, mut xo, yo] = g.bbx;
    if g.code == '4' as u32 {
        xo -= 1;
    }
    let top = ASCENT - (h + yo);
    let mut cell = [0u8; H as usize];
    for (r, &bits) in g.rows.iter().enumerate() {
        for c in 0..w {
            if bits >> (g.bits as i32 - 1 - c) & 1 == 0 {
                continue;
            }
            let (x, y) = (xo + c, top + r as i32);
            // A pixel past the right edge, where `cut` allows it.
            if x == W && cut(g.code) {
                continue;
            }
            if !(0..W).contains(&x) || !(0..H).contains(&y) {
                return None;
            }
            cell[y as usize] |= 1 << x;
        }
    }
    Some(cell)
}

/// Glyphs whose seventh column is cut: Cozette's box drawing and blocks
/// reach into the next cell (where the next glyph meets them), its
/// macron and em dash are lines, and `q` and four Cyrillic letters
/// overhang by a serif. Others that are too wide (©, ®, ™, ‰, shapes,
/// suits) span two cells in Cozette and are left out.
fn cut(c: u32) -> bool {
    matches!(c, 0x2500..=0x259f | 0x400..=0x45f | 0xaf | 0x2014) || c == 'q' as u32
}

fn row(cell: &[u8; H as usize], c: u32) -> String {
    let name = match c {
        0x20 => "space".to_string(),
        0x27 => "quote".to_string(),
        0x5c => "backslash".to_string(),
        0xa0 => "no-break space".to_string(),
        0xad => "soft hyphen".to_string(),
        _ => char::from_u32(c).map(String::from).unwrap_or_default(),
    };
    let bytes: Vec<String> = cell.iter().map(|b| format!("0x{b:02x}")).collect();
    format!("    [{}], // {name}\n", bytes.join(", "))
}

pub fn main(mut args: impl Iterator<Item = String>) -> i32 {
    let Some(path) = args.next() else {
        eprintln!("usage: cargo xtask font path/to/cozette.bdf");
        return 2;
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{path}: {e}");
            return 1;
        }
    };
    let glyphs = parse(&text);
    let find = |c: u32| glyphs.iter().find(|g| g.code == c);
    let mut ascii = String::new();
    for c in 0x20..0x7f {
        let Some(cell) = find(c).and_then(place) else {
            eprintln!("U+{c:04X}: no glyph that fits the cell");
            return 1;
        };
        ascii.push_str(&row(&cell, c));
    }
    let (mut codes, mut more, mut left_out) = (Vec::new(), String::new(), Vec::new());
    for &(a, b) in MORE {
        for c in a..=b {
            match find(c).map(place) {
                Some(Some(cell)) => {
                    codes.push(c);
                    more.push_str(&row(&cell, c));
                }
                Some(None) => left_out.push(format!("U+{c:04X} (too big)")),
                None => left_out.push(format!("U+{c:04X} (none)")),
            }
        }
    }
    let mut code_rows = String::new();
    for chunk in codes.chunks(12) {
        let v: Vec<String> = chunk.iter().map(|c| format!("0x{c:04x}")).collect();
        let _ = writeln!(code_rows, "    {},", v.join(", "));
    }
    let licence: String = LICENCE.lines().map(|l| if l.is_empty() { "//!\n".to_string() } else { format!("//! {l}\n") }).collect();
    let out = format!(
        "//! A 6 × 13 bitmap font: glyphs from Slavfox's Cozette, made by
//! `cargo xtask font cozette.bdf` (`xtask/src/font.rs`, which lists the
//! code points taken). Each glyph is 13 rows; bit 0 of a row is its
//! leftmost pixel. Cozette's licence:
//!
{licence}
/// A glyph's cell, in pixels.
pub const W: usize = {W};
pub const H: usize = {H};

/// Glyphs for U+0020 to U+007E.
pub const GLYPHS: [[u8; H]; 95] = [
{ascii}];

/// The code points beyond ASCII that have a glyph, in order.
pub const CODES: [u16; {n}] = [
{code_rows}];

/// Their glyphs, in the same order.
pub const MORE: [[u8; H]; {n}] = [
{more}];

/// The glyph for `c`, if the font has one.
pub fn glyph(c: char) -> Option<&'static [u8; H]> {{
    let c = c as u32;
    if (0x20..0x7f).contains(&c) {{
        return Some(&GLYPHS[(c - 0x20) as usize]);
    }}
    let c = u16::try_from(c).ok()?;
    CODES.binary_search(&c).ok().map(|i| &MORE[i])
}}
",
        n = codes.len()
    );
    let to = super::root().join("user/rt/src/font.rs");
    if let Err(e) = std::fs::write(&to, out) {
        eprintln!("{}: {e}", to.display());
        return 1;
    }
    println!("wrote {}: 95 ASCII glyphs and {} more", to.display(), codes.len());
    if !left_out.is_empty() {
        println!("left out: {}", left_out.join(", "));
    }
    0
}
