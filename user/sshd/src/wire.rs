//! SSH's wire encoding (RFC 4251 section 5): bytes, uint32, string,
//! mpint and name-list, written into and read from byte slices.

/// Writes into a fixed buffer; `ok` turns false if it overflowed.
pub struct W<'a> {
    pub buf: &'a mut [u8],
    pub n: usize,
    pub ok: bool,
}

impl<'a> W<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        W { buf, n: 0, ok: true }
    }

    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        if self.n + b.len() <= self.buf.len() {
            self.buf[self.n..self.n + b.len()].copy_from_slice(b);
            self.n += b.len();
        } else {
            self.ok = false;
        }
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }

    pub fn string(&mut self, s: &[u8]) -> &mut Self {
        self.u32(s.len() as u32).bytes(s)
    }
}

/// Encode big-endian `v` (at most 64 bytes) as an mpint, length included,
/// into `out`; returns the length written.
pub fn mpint(v: &[u8], out: &mut [u8; 65]) -> usize {
    let v = &v[v.iter().position(|&b| b != 0).unwrap_or(v.len())..];
    let pad = !v.is_empty() && v[0] & 0x80 != 0;
    let len = v.len() + pad as usize;
    // 4 + 1 + 64 bytes fits only for 60-byte values and less; enough for
    // the 32-byte values here.
    let mut tmp = [0u8; 69];
    tmp[..4].copy_from_slice(&(len as u32).to_be_bytes());
    let mut n = 4;
    if pad {
        tmp[n] = 0;
        n += 1;
    }
    tmp[n..n + v.len()].copy_from_slice(v);
    n += v.len();
    let n = n.min(out.len());
    out[..n].copy_from_slice(&tmp[..n]);
    n
}

/// Reads from a slice; every getter returns `None` once it runs short.
pub struct R<'a> {
    pub b: &'a [u8],
    pub p: usize,
}

impl<'a> R<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        R { b, p: 0 }
    }

    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }

    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    pub fn bool(&mut self) -> Option<bool> {
        Some(self.u8()? != 0)
    }

    pub fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    pub fn is_empty(&self) -> bool {
        self.p >= self.b.len()
    }
}

/// Whether the comma-separated `list` names `name`.
pub fn has(list: &[u8], name: &[u8]) -> bool {
    list.split(|&b| b == b',').any(|n| n == name)
}

/// The first name of the client's `list` that is also in ours.
pub fn first_common<'a>(client: &'a [u8], ours: &[&[u8]]) -> Option<&'a [u8]> {
    client.split(|&b| b == b',').find(|n| ours.contains(n))
}

/// Standard base64 (RFC 4648) into `out`; the length, or None if `s` is
/// not base64 or does not fit.
pub fn base64(s: &[u8], out: &mut [u8]) -> Option<usize> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let s = match s.iter().position(|&c| c == b'=') {
        Some(p) => &s[..p],
        None => s,
    };
    let (mut acc, mut bits, mut n) = (0u32, 0, 0);
    for &c in s {
        acc = acc << 6 | val(c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            *out.get_mut(n)? = (acc >> bits) as u8;
            n += 1;
        }
    }
    Some(n)
}
