//! Topic exchange matching: a binding key is words separated by `.`,
//! where `*` matches exactly one word and `#` matches zero or more.

/// Whether routing key `key` matches binding pattern `pattern`.
///
/// No allocation and no recursion deeper than the number of `#` words in
/// the pattern; the work is at most `pattern words x key words`, both
/// bounded by the 255-byte short string, so well inside a handler's slice.
pub fn matches(pattern: &[u8], key: &[u8]) -> bool {
    words_match(Words::new(pattern), Words::new(key))
}

#[derive(Clone, Copy)]
struct Words<'a> {
    rest: Option<&'a [u8]>,
}

impl<'a> Words<'a> {
    fn new(s: &'a [u8]) -> Words<'a> {
        // An empty key is zero words; an empty pattern too.
        Words { rest: if s.is_empty() { None } else { Some(s) } }
    }
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        let s = self.rest?;
        match s.iter().position(|&b| b == b'.') {
            Some(i) => {
                self.rest = Some(&s[i + 1..]);
                Some(&s[..i])
            }
            None => {
                self.rest = None;
                Some(s)
            }
        }
    }
}

fn words_match(mut p: Words, mut k: Words) -> bool {
    loop {
        let Some(pw) = p.next() else { return k.next().is_none() };
        if pw == b"#" {
            // Zero or more words: try every place the rest could start.
            let mut k2 = k;
            loop {
                if words_match(p, k2) {
                    return true;
                }
                if k2.next().is_none() {
                    return false;
                }
            }
        }
        let Some(kw) = k.next() else { return false };
        if pw != b"*" && pw != kw {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn rabbitmq_tutorial_cases() {
        // From the RabbitMQ topic tutorial: "*.orange.*" and "*.*.rabbit"
        // and "lazy.#".
        let cases: &[(&str, &str, bool)] = &[
            ("*.orange.*", "quick.orange.rabbit", true),
            ("*.*.rabbit", "quick.orange.rabbit", true),
            ("*.orange.*", "lazy.orange.elephant", true),
            ("lazy.#", "lazy.orange.elephant", true),
            ("*.orange.*", "quick.orange.fox", true),
            ("lazy.#", "lazy.brown.fox", true),
            ("*.*.rabbit", "lazy.pink.rabbit", true),
            ("lazy.#", "lazy.pink.rabbit", true),
            ("*.orange.*", "quick.brown.fox", false),
            ("*.*.rabbit", "quick.brown.fox", false),
            ("lazy.#", "quick.brown.fox", false),
            ("*.orange.*", "orange", false),
            ("*.orange.*", "quick.orange.new.rabbit", false),
            ("lazy.#", "lazy.orange.new.rabbit", true),
            ("lazy.#", "lazy", true),
        ];
        for &(p, k, want) in cases {
            assert_eq!(matches(p.as_bytes(), k.as_bytes()), want, "{p} vs {k}");
        }
    }

    #[test]
    fn hashes_and_stars() {
        let cases: &[(&str, &str, bool)] = &[
            ("#", "", true),
            ("#", "a", true),
            ("#", "a.b.c", true),
            ("", "", true),
            ("", "a", false),
            ("*", "", false),
            ("*", "a", true),
            ("*", "a.b", false),
            ("a.#.b", "a.b", true),
            ("a.#.b", "a.x.y.b", true),
            ("a.#.b", "a.x.y.c", false),
            ("#.b", "a.b.b", true),
            ("#.#", "a", true),
            ("a.*.#", "a", false),
            ("a.*.#", "a.b", true),
            ("a..b", "a..b", true),
            ("a.*.b", "a..b", true),
            ("a.b", "a.b.", false),
        ];
        for &(p, k, want) in cases {
            assert_eq!(matches(p.as_bytes(), k.as_bytes()), want, "{p:?} vs {k:?}");
        }
    }
}
