#![no_std]

pub const MAX: usize = 8192;

pub struct Buffer {
    pub bytes: [u8; MAX],
    pub len: usize,
    pub pos: usize,
    pub revision: u64,
    pub saved: u64,
    kill: [u8; MAX],
    kill_len: usize,
}

impl Buffer {
    pub const fn new() -> Self {
        Self { bytes: [0; MAX], len: 0, pos: 0, revision: 0, saved: 0, kill: [0; MAX], kill_len: 0 }
    }

    pub fn text(&self) -> &str {
        // All insertion and loading paths validate UTF-8 and preserve boundaries.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap()
    }

    pub fn dirty(&self) -> bool {
        self.revision != self.saved
    }

    pub fn set_loaded(&mut self, len: usize) -> bool {
        if len > MAX || core::str::from_utf8(&self.bytes[..len]).is_err() {
            return false;
        }
        self.len = len;
        self.pos = 0;
        self.revision = 0;
        self.saved = 0;
        true
    }

    pub fn insert(&mut self, text: &str) -> bool {
        let n = text.len();
        if self.len + n > MAX {
            return false;
        }
        if n == 0 {
            return true;
        }
        self.bytes.copy_within(self.pos..self.len, self.pos + n);
        self.bytes[self.pos..self.pos + n].copy_from_slice(text.as_bytes());
        self.pos += n;
        self.len += n;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    fn remove(&mut self, start: usize, end: usize) {
        if start == end {
            return;
        }
        self.bytes.copy_within(end..self.len, start);
        self.len -= end - start;
        self.pos = start;
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn left(&mut self) {
        if self.pos > 0 {
            self.pos -= 1;
            while self.pos > 0 && self.bytes[self.pos] & 0xc0 == 0x80 {
                self.pos -= 1;
            }
        }
    }

    pub fn right(&mut self) {
        if let Some(ch) = self.text()[self.pos..].chars().next() {
            self.pos += ch.len_utf8();
        }
    }

    pub fn backspace(&mut self) {
        let end = self.pos;
        self.left();
        self.remove(self.pos, end);
    }

    pub fn delete(&mut self) {
        let start = self.pos;
        self.right();
        self.remove(start, self.pos);
    }

    pub fn line_start(&self) -> usize {
        self.bytes[..self.pos].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1)
    }

    pub fn line_end(&self) -> usize {
        self.bytes[self.pos..self.len].iter().position(|&b| b == b'\n').map_or(self.len, |p| self.pos + p)
    }

    pub fn home(&mut self) {
        self.pos = self.line_start();
    }

    pub fn end(&mut self) {
        self.pos = self.line_end();
    }

    pub fn vertical(&mut self, down: bool) {
        let start = self.line_start();
        let col = self.text()[start..self.pos].chars().count();
        let target = if down {
            let end = self.line_end();
            if end == self.len { return; }
            end + 1
        } else {
            if start == 0 { return; }
            self.bytes[..start - 1].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1)
        };
        let line = &self.text()[target..];
        let offset = line.char_indices().take_while(|(_, c)| *c != '\n').nth(col).map_or_else(
            || line.find('\n').unwrap_or(line.len()),
            |(i, _)| i,
        );
        self.pos = target + offset;
    }

    pub fn kill_line(&mut self) {
        let end = self.line_end();
        let end = if end == self.pos && end < self.len { end + 1 } else { end };
        self.kill_len = end - self.pos;
        self.kill[..self.kill_len].copy_from_slice(&self.bytes[self.pos..end]);
        self.remove(self.pos, end);
    }

    pub fn yank(&mut self) -> bool {
        if self.len + self.kill_len > MAX {
            return false;
        }
        if self.kill_len != 0 {
            self.bytes.copy_within(self.pos..self.len, self.pos + self.kill_len);
            self.bytes[self.pos..self.pos + self.kill_len].copy_from_slice(&self.kill[..self.kill_len]);
            self.pos += self.kill_len;
            self.len += self.kill_len;
            self.revision = self.revision.wrapping_add(1);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_editing_and_vertical_movement() {
        let mut b = Buffer::new();
        assert!(b.insert("aéz\nø\nlast"));
        b.pos = 3;
        b.vertical(true);
        assert_eq!(&b.text()[..b.pos], "aéz\nø");
        b.vertical(false);
        assert_eq!(&b.text()[..b.pos], "a");
        b.right();
        b.backspace();
        assert_eq!(b.text(), "az\nø\nlast");
        b.delete();
        assert_eq!(b.text(), "a\nø\nlast");
    }

    #[test]
    fn kill_yank_and_capacity() {
        let mut b = Buffer::new();
        b.insert("hello\nworld");
        b.pos = 2;
        b.kill_line();
        assert_eq!(b.text(), "he\nworld");
        assert!(b.yank());
        assert_eq!(b.text(), "hello\nworld");
        b.end();
        b.kill_line();
        assert_eq!(b.text(), "helloworld");
        assert!(b.yank());
        assert_eq!(b.text(), "hello\nworld");
        b.len = MAX;
        assert!(!b.insert("x"));
        assert!(!b.yank());
    }

    #[test]
    fn invalid_load_and_saved_revisions() {
        let mut b = Buffer::new();
        b.bytes[0] = 0xff;
        assert!(!b.set_loaded(1));
        b.bytes[0] = b'a';
        assert!(b.set_loaded(1));
        assert!(!b.dirty());
        b.insert("b");
        let saved = b.revision;
        b.insert("c");
        b.saved = saved;
        assert!(b.dirty());
    }
}
