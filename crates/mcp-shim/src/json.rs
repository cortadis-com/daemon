//! Just enough JSON for the shim, without dependencies: check that a line
//! is one JSON value, write it compact (one line), and read a top-level
//! member's raw value (a JSON-RPC `id`).

use std::ops::Range;

const MAX_DEPTH: usize = 128;

/// A checked JSON value, compact.
pub struct Doc {
    pub text: String,
    /// Top-level members of an object: (key as written, value's range in `text`).
    members: Vec<(String, Range<usize>)>,
    array: bool,
}

impl Doc {
    /// The raw (compact) value of top-level member `key` of an object.
    pub fn field(&self, key: &str) -> Option<&str> {
        self.members
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, r)| &self.text[r.clone()])
    }

    /// A JSON-RPC message or batch: an object with `jsonrpc`, or an array.
    pub fn is_rpc(&self) -> bool {
        self.array || self.field("jsonrpc").is_some()
    }
}

/// `s` as one JSON value (whitespace around it allowed), or None.
pub fn parse(s: &str) -> Option<Doc> {
    let mut p = Parser {
        b: s.as_bytes(),
        i: 0,
        out: String::with_capacity(s.len()),
        members: Vec::new(),
    };
    p.ws();
    let array = p.peek() == Some(b'[');
    p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return None;
    }
    Some(Doc {
        text: p.out,
        members: p.members,
        array,
    })
}

/// `s` as a JSON string literal.
pub fn string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    out: String,
    members: Vec<(String, Range<usize>)>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> Option<()> {
        (self.peek() == Some(c)).then(|| {
            self.i += 1;
            self.out.push(c as char);
        })
    }

    fn value(&mut self, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string(),
            b't' => self.literal("true"),
            b'f' => self.literal("false"),
            b'n' => self.literal("null"),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, w: &str) -> Option<()> {
        self.b[self.i..].starts_with(w.as_bytes()).then(|| {
            self.i += w.len();
            self.out.push_str(w);
        })
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Option<()> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        if self.peek() == Some(b'0') {
            self.i += 1;
        } else if self.digits() == 0 {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return None;
            }
        }
        self.out
            .push_str(std::str::from_utf8(&self.b[start..self.i]).ok()?);
        Some(())
    }

    fn string(&mut self) -> Option<()> {
        let start = self.i;
        self.i += 1;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => {
                    self.i += 1;
                    match self.peek()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 1,
                        b'u' => {
                            let hex = self.b.get(self.i + 1..self.i + 5)?;
                            if !hex.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.i += 5;
                        }
                        _ => return None,
                    }
                }
                c if c < 0x20 => return None,
                _ => self.i += 1,
            }
        }
        self.i += 1;
        self.out
            .push_str(std::str::from_utf8(&self.b[start..self.i]).ok()?);
        Some(())
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        self.eat(b'{')?;
        self.ws();
        if self.eat(b'}').is_some() {
            return Some(());
        }
        loop {
            if self.peek() != Some(b'"') {
                return None;
            }
            let k0 = self.out.len() + 1;
            self.string()?;
            let key = self.out[k0..self.out.len() - 1].to_string();
            self.ws();
            self.eat(b':')?;
            self.ws();
            let v0 = self.out.len();
            self.value(depth + 1)?;
            if depth == 0 {
                self.members.push((key, v0..self.out.len()));
            }
            self.ws();
            if self.eat(b'}').is_some() {
                return Some(());
            }
            self.eat(b',')?;
            self.ws();
        }
    }

    fn array(&mut self, depth: usize) -> Option<()> {
        self.eat(b'[')?;
        self.ws();
        if self.eat(b']').is_some() {
            return Some(());
        }
        loop {
            self.value(depth + 1)?;
            self.ws();
            if self.eat(b']').is_some() {
                return Some(());
            }
            self.eat(b',')?;
            self.ws();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_fields() {
        let d = parse(" {\"jsonrpc\" : \"2.0\",\n \"id\": 7, \"params\": {\"id\": [1, 2.5e-3, true, null, \"a b\\n\\u00e9\"]}} ")
            .unwrap();
        assert_eq!(
            d.text,
            r#"{"jsonrpc":"2.0","id":7,"params":{"id":[1,2.5e-3,true,null,"a b\n\u00e9"]}}"#
        );
        assert_eq!(d.field("id"), Some("7"));
        assert_eq!(
            d.field("params"),
            Some(r#"{"id":[1,2.5e-3,true,null,"a b\n\u00e9"]}"#)
        );
        assert!(d.is_rpc());
        assert_eq!(parse(r#"{"id":"x"}"#).unwrap().field("id"), Some("\"x\""));
        assert!(!parse("{}").unwrap().is_rpc());
        assert!(parse("[{}]").unwrap().is_rpc());
        assert_eq!(parse("\"é\"").unwrap().text, "\"é\"");
    }

    #[test]
    fn invalid() {
        for s in [
            "",
            "{",
            "}",
            "{\"a\"}",
            "{\"a\":1,}",
            "[1,]",
            "01",
            "1.",
            "-",
            "1e",
            "tru",
            "\"a",
            "\"\\x\"",
            "\"\\u12\"",
            "\"a\nb\"",
            "{} {}",
            "{a:1}",
            "NaN",
        ] {
            assert!(parse(s).is_none(), "{s:?}");
        }
        assert!(parse(&"[".repeat(200)).is_none());
    }

    #[test]
    fn strings() {
        assert_eq!(string("a\"b\\c\nd\u{1}"), r#""a\"b\\c\nd\u0001""#);
        assert_eq!(parse(&string("x\ty")).unwrap().text, "\"x\\ty\"");
    }
}
