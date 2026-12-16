//! Keyboard layouts: the characters keys make. A key event carries a
//! Linux input key code (the key's position, not its letter) and the
//! modifiers held, with the layout the compositor was given in bits 8 to
//! 15 ([`layout`]). [`Keys`] turns presses into characters, with the dead
//! keys of the Norwegian layout.
//!
//! This file uses nothing from the rest of the crate: `xtask` includes it
//! to type text through QEMU the way a Norwegian keyboard would.

/// Modifier bits in a key event (`rt::display` has the same values).
pub const SHIFT: u64 = 1;
pub const CTRL: u64 = 2;
pub const ALT: u64 = 4;
/// The right Alt key, AltGr on most European keyboards.
pub const ALTGR: u64 = 8;
/// Where a key event's modifiers carry the layout.
pub const LAYOUT_SHIFT: u64 = 8;

/// The layouts, by number: in a key event's modifiers, the boot argument
/// `keymap=` and the compositor's `#keymap`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    /// US English (`keymap=us`, the default).
    Us = 0,
    /// Norwegian (`keymap=no`).
    No = 1,
}

impl Layout {
    pub fn from_u64(v: u64) -> Layout {
        match v {
            1 => Layout::No,
            _ => Layout::Us,
        }
    }

    /// The layout a `keymap=` boot argument names.
    pub fn named(name: &str) -> Option<Layout> {
        match name {
            "us" => Some(Layout::Us),
            "no" => Some(Layout::No),
            _ => None,
        }
    }
}

/// The layout in a key event's modifiers.
pub fn layout(modifiers: u64) -> Layout {
    Layout::from_u64(modifiers >> LAYOUT_SHIFT & 0xff)
}

/// What a key makes at one level (plain, shifted, AltGr).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sym {
    None,
    Char(char),
    /// A dead key: an accent for the next key's letter.
    Dead(char),
}

use Sym::{Char as C, Dead as D, None as N};

/// Keys by code (0 to 58 and the ISO key, 86) for each level. Control
/// characters: Escape, Backspace (0x08), Tab and Enter (`\r`).
const US: [[Sym; 3]; 59] = {
    let plain = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\r\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 \0";
    let shifted = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\r\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 \0";
    let mut t = [[N; 3]; 59];
    let mut i = 0;
    while i < 59 {
        if plain[i] != 0 {
            t[i][0] = C(plain[i] as char);
        }
        if shifted[i] != 0 {
            t[i][1] = C(shifted[i] as char);
        }
        i += 1;
    }
    t
};

const NO: [[Sym; 3]; 59] = {
    let mut t = US;
    // The number row.
    let shifted = ['!', '"', '#', '¤', '%', '&', '/', '(', ')', '='];
    let mut i = 0;
    while i < 10 {
        t[2 + i][1] = C(shifted[i]);
        i += 1;
    }
    t[3][2] = C('@');
    t[4][2] = C('£');
    t[5][2] = C('$');
    t[6][2] = C('€');
    t[8][2] = C('{');
    t[9][2] = C('[');
    t[10][2] = C(']');
    t[11][2] = C('}');
    t[12] = [C('+'), C('?'), N];
    t[13] = [C('\\'), D('`'), D('´')];
    t[18][2] = C('€');
    t[26] = [C('å'), C('Å'), N];
    t[27] = [D('¨'), D('^'), D('~')];
    t[39] = [C('ø'), C('Ø'), N];
    t[40] = [C('æ'), C('Æ'), N];
    t[41] = [C('|'), C('§'), N];
    t[43] = [C('\''), C('*'), N];
    t[50][2] = C('µ');
    t[51] = [C(','), C(';'), N];
    t[52] = [C('.'), C(':'), N];
    t[53] = [C('-'), C('_'), N];
    t
};

/// What key `code` makes in `layout` at its level for `modifiers`.
pub fn sym(layout: Layout, code: u64, modifiers: u64) -> Sym {
    let level = if modifiers & ALTGR != 0 {
        2
    } else if modifiers & SHIFT != 0 {
        1
    } else {
        0
    };
    match (layout, code) {
        (Layout::No, 86) => [C('<'), C('>'), N][level],
        (_, 86) => N,
        (Layout::Us, c) => US.get(c as usize).map_or(N, |k| k[level]),
        (Layout::No, c) => NO.get(c as usize).map_or(N, |k| k[level]),
    }
}

/// The accented letter for dead key `accent` and `base`, if there is one.
pub fn compose(accent: char, base: char) -> Option<char> {
    const TABLE: [(char, &str, &str); 5] = [
        ('´', "aeiouyAEIOUY", "áéíóúýÁÉÍÓÚÝ"),
        ('`', "aeiouAEIOU", "àèìòùÀÈÌÒÙ"),
        ('¨', "aeiouyAEIOU", "äëïöüÿÄËÏÖÜ"),
        ('^', "aeiouAEIOU", "âêîôûÂÊÎÔÛ"),
        ('~', "anoANO", "ãñõÃÑÕ"),
    ];
    let (_, from, to) = TABLE.iter().find(|t| t.0 == accent)?;
    let i = from.chars().position(|c| c == base)?;
    to.chars().nth(i)
}

/// Up to two characters from one key press.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Typed {
    chars: [char; 2],
    len: usize,
}

impl Typed {
    fn push(&mut self, c: char) {
        self.chars[self.len] = c;
        self.len += 1;
    }

    pub fn chars(&self) -> &[char] {
        &self.chars[..self.len]
    }

    /// The characters in UTF-8 in `buf`; the length.
    pub fn encode(&self, buf: &mut [u8; 8]) -> usize {
        let mut n = 0;
        for c in self.chars() {
            n += c.encode_utf8(&mut buf[n..]).len();
        }
        n
    }
}

/// Key presses to characters, remembering a dead key until the next.
#[derive(Clone, Copy, Default)]
pub struct Keys {
    dead: Option<char>,
}

impl Keys {
    pub const fn new() -> Keys {
        Keys { dead: None }
    }

    /// A key went down (with `modifiers`, layout included): what it
    /// types. A dead key types nothing yet; the next key adds its accent,
    /// or, if it takes none, types the accent before it (Space types the
    /// accent alone). Keys that type nothing, such as Shift, leave a dead
    /// key waiting.
    pub fn press(&mut self, code: u64, modifiers: u64) -> Typed {
        let mut out = Typed::default();
        let s = sym(layout(modifiers), code, modifiers);
        match (self.dead, s) {
            (_, N) => {}
            (None, D(a)) => self.dead = Some(a),
            (Some(prev), D(a)) => {
                out.push(prev);
                self.dead = Some(a);
            }
            (None, C(c)) => out.push(c),
            (Some(a), C(' ')) => {
                self.dead = None;
                out.push(a);
            }
            (Some(a), C(c)) => {
                self.dead = None;
                match compose(a, c) {
                    Some(x) => out.push(x),
                    None => {
                        out.push(a);
                        out.push(c);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO: u64 = (Layout::No as u64) << LAYOUT_SHIFT;

    fn typed(keys: &mut Keys, code: u64, m: u64) -> String {
        keys.press(code, m).chars().iter().collect()
    }

    #[test]
    fn norwegian_letters_and_altgr() {
        let mut k = Keys::new();
        assert_eq!(typed(&mut k, 26, NO), "å");
        assert_eq!(typed(&mut k, 39, NO | SHIFT), "Ø");
        assert_eq!(typed(&mut k, 40, NO), "æ");
        assert_eq!(typed(&mut k, 3, NO | ALTGR), "@");
        assert_eq!(typed(&mut k, 8, NO | ALTGR), "{");
        assert_eq!(typed(&mut k, 18, NO | ALTGR), "€");
        assert_eq!(typed(&mut k, 8, NO | SHIFT), "/");
        assert_eq!(typed(&mut k, 86, NO | SHIFT), ">");
        // The same keys on a US layout.
        assert_eq!(typed(&mut k, 26, 0), "[");
        assert_eq!(typed(&mut k, 3, SHIFT), "@");
    }

    #[test]
    fn dead_keys() {
        let mut k = Keys::new();
        assert_eq!(typed(&mut k, 13, NO | ALTGR), "");
        assert_eq!(typed(&mut k, 18, NO), "é");
        assert_eq!(typed(&mut k, 27, NO), "");
        // Shift on its own leaves the accent waiting.
        assert_eq!(typed(&mut k, 42, NO | SHIFT), "");
        assert_eq!(typed(&mut k, 22, NO | SHIFT), "Ü");
        assert_eq!(typed(&mut k, 27, NO | SHIFT), "");
        assert_eq!(typed(&mut k, 57, NO), "^");
        assert_eq!(typed(&mut k, 27, NO | ALTGR), "");
        assert_eq!(typed(&mut k, 45, NO), "~x");
    }
}
