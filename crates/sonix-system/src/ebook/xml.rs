//! `epub_xml.c`: the whole XML this reader has. A scanner over a document in
//! memory, one event at a time, building nothing. Namespace prefixes are
//! stripped (`dc:title` is `title`). Lenient on purpose: a stray `<` or `&`
//! is shown, not refused.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `<p ...>` or `<br/>`.
    Open,
    /// `</p>`.
    Close,
    /// The run between two tags, still escaped.
    Text,
}

pub struct Xml<'a> {
    doc: &'a [u8],
    cursor: usize,
    pub event: Event,
    name: (usize, usize),
    text: (usize, usize),
    attrs: (usize, usize),
    pub self_closing: bool,
}

fn name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':')
}

fn ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// The part after the last ':'.
fn strip_prefix(s: &[u8]) -> &[u8] {
    s.iter().rposition(|&c| c == b':').map_or(s, |i| &s[i + 1..])
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

impl<'a> Xml<'a> {
    pub fn new(doc: &'a [u8]) -> Xml<'a> {
        // A NUL ends the document, as a C string would.
        let end = doc.iter().position(|&b| b == 0).unwrap_or(doc.len());
        Xml { doc: &doc[..end], cursor: 0, event: Event::Text, name: (0, 0), text: (0, 0), attrs: (0, 0), self_closing: false }
    }

    fn at(&self, i: usize) -> u8 {
        self.doc.get(i).copied().unwrap_or(0)
    }

    /// Past the markup that is not an element.
    fn skip_non_element(&self, mut p: usize) -> usize {
        let d = self.doc;
        loop {
            if self.at(p) != b'<' {
                return p;
            }
            if self.at(p + 1) == b'?' {
                p = find(d, p + 2, b"?>").map_or(d.len(), |e| e + 2);
                continue;
            }
            if self.at(p + 1) == b'!' {
                if d[p + 2..].starts_with(b"--") {
                    p = find(d, p + 4, b"-->").map_or(d.len(), |e| e + 3);
                    continue;
                }
                if d[p + 2..].starts_with(b"[CDATA[") {
                    return p;
                }
                // <!DOCTYPE ...> with a possible bracketed subset.
                let mut q = p + 2;
                let mut depth = 0;
                while q < d.len() && (depth > 0 || d[q] != b'>') {
                    match d[q] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    q += 1;
                }
                p = if q < d.len() { q + 1 } else { q };
                continue;
            }
            return p;
        }
    }

    fn text_event(&mut self, start: usize, end: usize, cursor: usize) -> bool {
        self.event = Event::Text;
        self.text = (start, end);
        self.name = (0, 0);
        self.attrs = (0, 0);
        self.self_closing = false;
        self.cursor = cursor;
        true
    }

    /// The next event; false at the end.
    pub fn next(&mut self) -> bool {
        let d = self.doc;
        let p = self.skip_non_element(self.cursor);
        if p >= d.len() {
            return false;
        }
        if d[p] != b'<' {
            let end = d[p..].iter().position(|&c| c == b'<').map_or(d.len(), |i| p + i);
            return self.text_event(p, end, end);
        }
        if d[p..].starts_with(b"<![CDATA[") {
            let start = p + 9;
            return match find(d, start, b"]]>") {
                Some(e) => self.text_event(start, e, e + 3),
                None => self.text_event(start, d.len(), d.len()),
            };
        }
        let closing = self.at(p + 1) == b'/';
        let name = p + if closing { 2 } else { 1 };
        let mut q = name;
        while q < d.len() && name_char(d[q]) {
            q += 1;
        }
        if q == name {
            // A '<' that begins nothing: shown as text.
            return self.text_event(p, p + 1, p + 1);
        }
        let raw = &d[name..q];
        let local = strip_prefix(raw);
        self.name = (q - local.len(), q);
        // Quoted values may hold a '>'.
        let attrs = q;
        let mut quote = 0u8;
        while q < d.len() && (quote != 0 || d[q] != b'>') {
            if quote != 0 {
                if d[q] == quote {
                    quote = 0;
                }
            } else if d[q] == b'"' || d[q] == b'\'' {
                quote = d[q];
            }
            q += 1;
        }
        let mut attr_end = q;
        self.self_closing = !closing && attr_end > attrs && d[attr_end - 1] == b'/';
        if self.self_closing {
            attr_end -= 1;
        }
        self.attrs = (attrs, attr_end);
        self.event = if closing { Event::Close } else { Event::Open };
        self.text = (0, 0);
        self.cursor = if q < d.len() { q + 1 } else { q };
        true
    }

    pub fn name(&self) -> &'a [u8] {
        &self.doc[self.name.0..self.name.1]
    }

    /// The raw (escaped) text of a Text event.
    pub fn text(&self) -> &'a [u8] {
        &self.doc[self.text.0..self.text.1]
    }

    /// Case-insensitive.
    pub fn is(&self, name: &str) -> bool {
        self.name().eq_ignore_ascii_case(name.as_bytes())
    }

    /// One attribute's raw value; the prefix is ignored on both sides.
    pub fn attr(&self, name: &str) -> Option<&'a [u8]> {
        let a = &self.doc[self.attrs.0..self.attrs.1];
        let mut p = 0;
        while p < a.len() {
            while p < a.len() && !name_char(a[p]) {
                p += 1;
            }
            let key = p;
            while p < a.len() && name_char(a[p]) {
                p += 1;
            }
            if p == key {
                break;
            }
            let local = strip_prefix(&a[key..p]);
            while p < a.len() && ws(a[p]) {
                p += 1;
            }
            if p >= a.len() || a[p] != b'=' {
                continue; // an attribute with no value
            }
            p += 1;
            while p < a.len() && ws(a[p]) {
                p += 1;
            }
            let val;
            if p < a.len() && (a[p] == b'"' || a[p] == b'\'') {
                let q = a[p];
                p += 1;
                let s = p;
                while p < a.len() && a[p] != q {
                    p += 1;
                }
                val = &a[s..p];
                if p < a.len() {
                    p += 1;
                }
            } else {
                let s = p;
                while p < a.len() && !ws(a[p]) {
                    p += 1;
                }
                val = &a[s..p];
            }
            if local.eq_ignore_ascii_case(name.as_bytes()) {
                return Some(val);
            }
        }
        None
    }

    pub fn attr_str(&self, name: &str) -> Option<String> {
        self.attr(name).map(|v| String::from_utf8_lossy(v).into_owned())
    }
}

/// The named entities worth knowing: the five XML ones and what Word leaves.
const ENTITIES: &[(&str, u32)] = &[
    ("amp", '&' as u32),
    ("lt", '<' as u32),
    ("gt", '>' as u32),
    ("quot", '"' as u32),
    ("apos", '\'' as u32),
    ("nbsp", 0xA0),
    ("mdash", 0x2014),
    ("ndash", 0x2013),
    ("hellip", 0x2026),
    ("lsquo", 0x2018),
    ("rsquo", 0x2019),
    ("ldquo", 0x201C),
    ("rdquo", 0x201D),
    ("laquo", 0xAB),
    ("raquo", 0xBB),
    ("eacute", 0xE9),
    ("egrave", 0xE8),
    ("agrave", 0xE0),
    ("igrave", 0xEC),
    ("ograve", 0xF2),
    ("ugrave", 0xF9),
    ("deg", 0xB0),
    ("copy", 0xA9),
    ("reg", 0xAE),
    ("trade", 0x2122),
    ("bull", 0x2022),
    ("middot", 0xB7),
    ("euro", 0x20AC),
    ("pound", 0xA3),
    ("sect", 0xA7),
];

/// strtoul's reading: leading digits in `radix`, 0 for none.
fn strtoul(s: &[u8], radix: u32) -> u32 {
    let mut v: u64 = 0;
    for &c in s {
        let Some(d) = (c as char).to_digit(radix) else { break };
        v = (v * radix as u64 + d as u64).min(u32::MAX as u64);
    }
    v as u32
}

/// Escaped XML as UTF-8 bytes: numeric references and the table above. A
/// bare or unknown `&` is kept as written.
pub fn unescape(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] != b'&' {
            out.push(text[i]);
            i += 1;
            continue;
        }
        let limit = (i + 12).min(text.len());
        let Some(j) = (i + 1..limit).find(|&j| text[j] == b';') else {
            out.push(b'&');
            i += 1;
            continue;
        };
        let body = &text[i + 1..j];
        let cp = if body.len() >= 2 && body[0] == b'#' {
            let hex = body[1] == b'x' || body[1] == b'X';
            Some(strtoul(&body[if hex { 2 } else { 1 }..], if hex { 16 } else { 10 })).filter(|&c| c != 0)
        } else {
            ENTITIES.iter().find(|(n, _)| n.as_bytes() == body).map(|e| e.1)
        };
        // Surrogates and out-of-range values cannot be UTF-8: kept as written.
        match cp.and_then(char::from_u32) {
            Some(c) => {
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                i = j + 1;
            }
            None => {
                out.push(b'&');
                i += 1;
            }
        }
    }
    out
}

pub fn unescape_str(text: &[u8]) -> String {
    String::from_utf8_lossy(&unescape(text)).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events() {
        let doc = b"<?xml version='1.0'?><!DOCTYPE html [<!ENTITY x 'y'>]><!-- c --><dc:title id=\"t\" a='>'>Hi &amp; bye</dc:title><br/><![CDATA[<raw>]]> a < b";
        let mut x = Xml::new(doc);
        assert!(x.next());
        assert_eq!((x.event, x.name()), (Event::Open, &b"title"[..]));
        assert_eq!(x.attr("id").as_deref(), Some(&b"t"[..]));
        assert_eq!(x.attr("a").as_deref(), Some(&b">"[..]));
        assert!(x.next());
        assert_eq!(unescape_str(x.text()), "Hi & bye");
        assert!(x.next() && x.event == Event::Close && x.is("TITLE"));
        assert!(x.next() && x.is("br") && x.self_closing);
        assert!(x.next() && x.text() == b"<raw>");
        assert!(x.next() && x.text() == b" a ");
        assert!(x.next() && x.text() == b"<");
        assert!(x.next() && x.text() == b" b");
        assert!(!x.next());
    }

    #[test]
    fn entities() {
        assert_eq!(unescape_str(b"&eacute;&#233;&#xE9;&nbsp;&bogus; & x &#0;"), "ééé\u{a0}&bogus; & x &#0;");
    }
}
