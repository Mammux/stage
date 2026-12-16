//! UTF-8 for text on screen: the terminal's grid, `rt::gfx` text and draw
//! lists hold UTF-8 bytes, and a cell is one character. A byte that does
//! not start a well-formed sequence counts as one character, U+FFFD.

/// The character at the start of `s` and its length in bytes (`None` for
/// an empty `s`).
pub fn first(s: &[u8]) -> Option<(char, usize)> {
    let b = *s.first()?;
    let (n, init) = match b {
        0x00..=0x7f => return Some((b as char, 1)),
        0xc2..=0xdf => (2, b as u32 & 0x1f),
        0xe0..=0xef => (3, b as u32 & 0x0f),
        0xf0..=0xf4 => (4, b as u32 & 0x07),
        _ => return Some((char::REPLACEMENT_CHARACTER, 1)),
    };
    let mut c = init;
    for k in 1..n {
        match s.get(k) {
            Some(&x) if x & 0xc0 == 0x80 => c = c << 6 | (x & 0x3f) as u32,
            _ => return Some((char::REPLACEMENT_CHARACTER, 1)),
        }
    }
    // Overlong forms, surrogates and values past U+10FFFF.
    let min = [0, 0, 0x80, 0x800, 0x10000][n];
    match char::from_u32(c) {
        Some(ch) if c >= min => Some((ch, n)),
        _ => Some((char::REPLACEMENT_CHARACTER, 1)),
    }
}

/// The characters of `s`.
pub fn chars(s: &[u8]) -> Chars<'_> {
    Chars(s)
}

pub struct Chars<'a>(&'a [u8]);

impl Iterator for Chars<'_> {
    type Item = char;
    fn next(&mut self) -> Option<char> {
        let (c, n) = first(self.0)?;
        self.0 = &self.0[n..];
        Some(c)
    }
}

/// How many characters (cells) `s` holds.
pub fn count(s: &[u8]) -> usize {
    chars(s).count()
}

/// The longest start of `s` with at most `cells` characters.
pub fn prefix(s: &[u8], cells: usize) -> &[u8] {
    let mut at = 0;
    for _ in 0..cells {
        match first(&s[at..]) {
            Some((_, n)) => at += n,
            None => break,
        }
    }
    &s[..at]
}

/// The longest start of `s` of at most `max` bytes that ends on a
/// character boundary.
pub fn floor(s: &[u8], max: usize) -> &[u8] {
    let mut at = 0;
    while let Some((_, n)) = first(&s[at..]) {
        if at + n > max {
            break;
        }
        at += n;
    }
    &s[..at]
}

/// `c` in UTF-8 in `buf`; its length.
pub fn encode(c: char, buf: &mut [u8; 4]) -> usize {
    c.encode_utf8(buf).len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_replaces() {
        let s = "æ€a😀".as_bytes();
        assert_eq!(chars(s).collect::<String>(), "æ€a😀");
        assert_eq!(count(s), 4);
        assert_eq!(prefix(s, 2), "æ€".as_bytes());
        assert_eq!(floor(s, 4), "æ".as_bytes());
        // A stray continuation byte, a cut sequence, an overlong form.
        assert_eq!(chars(b"\x80a\xc3").collect::<String>(), "\u{fffd}a\u{fffd}");
        assert_eq!(chars(b"\xe0\x80\x80").count(), 3);
    }
}
