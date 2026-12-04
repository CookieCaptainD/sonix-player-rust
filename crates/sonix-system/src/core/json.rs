//! Port of `src/system/core/json.c`: a small token-array JSON parser for
//! streaming-service responses (Qobuz, Tidal nest four or five levels).
//!
//! One pass fills tokens in document order with their span, child count and
//! parent; no string is copied until asked for. Tokens are indices, and the
//! C code's `-1` is `None` here, so lookups chain with `?` or `and_then`.
//!
//! Deliberate difference: there is no 32-bit `json_long`. Integers come back
//! as `i64` ([`Doc::int`]), which removes the class of bug where an eleven-
//! digit id saturated to 2147483647.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    ty: Type,
    start: usize, // first byte of the value (for strings, inside the quotes)
    end: usize,   // one past the last
    size: usize,  // object: pair count; array: element count
    parent: Option<usize>,
}

/// Nesting beyond this is rejected, so a document of nothing but brackets
/// cannot take down the stack.
pub const MAX_DEPTH: usize = 64;

pub type TokId = usize;

pub struct Doc<'a> {
    text: &'a [u8],
    toks: Vec<Tok>,
}

struct Parser<'a, 'd> {
    text: &'a [u8],
    pos: usize,
    toks: &'d mut Vec<Tok>,
    depth: usize,
}

impl Parser<'_, '_> {
    /// The byte at `pos`; 0 past the end, like the C string's terminator.
    fn at(&self, i: usize) -> u8 {
        self.text.get(i).copied().unwrap_or(0)
    }

    fn cur(&self) -> u8 {
        self.at(self.pos)
    }

    fn new_tok(&mut self, ty: Type, start: usize, parent: Option<usize>) -> usize {
        if self.toks.capacity() == 0 {
            self.toks.reserve(64); // a Qobuz response is a few thousand tokens
        }
        self.toks.push(Tok { ty, start, end: start, size: 0, parent });
        self.toks.len() - 1
    }

    fn skip_space(&mut self) {
        while matches!(self.cur(), b' ' | b'\t' | b'\n' | b'\r') {
            self.pos += 1;
        }
    }

    /// Steps over a string body (escapes skipped, not decoded), leaving `pos`
    /// on the closing quote.
    fn skip_string(&mut self) -> bool {
        loop {
            match self.cur() {
                0 => return false,
                b'\\' => {
                    if self.at(self.pos + 1) == 0 {
                        return false;
                    }
                    self.pos += 2;
                }
                b'"' => return true,
                _ => self.pos += 1,
            }
        }
    }

    fn string_tok(&mut self, parent: Option<usize>) -> Option<usize> {
        self.pos += 1;
        let start = self.pos;
        if !self.skip_string() {
            return None;
        }
        let t = self.new_tok(Type::String, start, parent);
        self.toks[t].end = self.pos;
        self.pos += 1;
        Some(t)
    }

    /// Shared by objects and arrays: elements separated by commas, no
    /// trailing comma.
    fn container(&mut self, me: usize, close: u8) -> bool {
        self.pos += 1;
        loop {
            self.skip_space();
            if self.cur() == close {
                self.pos += 1;
                self.toks[me].end = self.pos;
                return true;
            }
            if self.toks[me].size > 0 {
                if self.cur() != b',' {
                    return false;
                }
                self.pos += 1;
                self.skip_space();
                if self.cur() == close {
                    return false;
                }
            }
            let parent = if close == b'}' {
                if self.cur() != b'"' {
                    return false; // a key is always a string
                }
                let Some(key) = self.string_tok(Some(me)) else { return false };
                self.skip_space();
                if self.cur() != b':' {
                    return false;
                }
                self.pos += 1;
                key // a value's parent is its key: how keys and values are told apart
            } else {
                me
            };
            if !self.value(Some(parent)) {
                return false;
            }
            self.toks[me].size += 1;
        }
    }

    fn value(&mut self, parent: Option<usize>) -> bool {
        if self.depth >= MAX_DEPTH {
            return false;
        }
        self.skip_space();
        let text = self.text;
        let rest = &text[self.pos.min(text.len())..];
        let c = self.cur();
        match c {
            b'{' | b'[' => {
                let me = self.new_tok(if c == b'{' { Type::Object } else { Type::Array }, self.pos, parent);
                self.depth += 1;
                let ok = self.container(me, if c == b'{' { b'}' } else { b']' });
                self.depth -= 1;
                ok
            }
            b'"' => self.string_tok(parent).is_some(),
            _ => {
                let (ty, len) = if rest.starts_with(b"true") {
                    (Type::Bool, 4)
                } else if rest.starts_with(b"false") {
                    (Type::Bool, 5)
                } else if rest.starts_with(b"null") {
                    (Type::Null, 4)
                } else if is_number_char(c) {
                    (Type::Number, rest.iter().take_while(|&&b| is_number_char(b)).count())
                } else {
                    return false;
                };
                let t = self.new_tok(ty, self.pos, parent);
                self.pos += len;
                self.toks[t].end = self.pos;
                true
            }
        }
    }
}

fn is_number_char(c: u8) -> bool {
    c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E')
}

fn hex4(s: &[u8]) -> Option<u32> {
    if s.len() < 4 {
        return None;
    }
    s[..4].iter().try_fold(0u32, |v, &c| Some(v * 16 + (c as char).to_digit(16)?))
}

impl<'a> Doc<'a> {
    /// `None` on malformed JSON, nesting past [`MAX_DEPTH`], or anything but
    /// whitespace after the root value (a mangled response must fail, not
    /// silently read as its first part). The text must outlive the document.
    pub fn parse(text: &'a str) -> Option<Self> {
        let text = text.as_bytes();
        let mut toks = Vec::new();
        let mut p = Parser { text, pos: 0, toks: &mut toks, depth: 0 };
        if !p.value(None) {
            return None;
        }
        p.skip_space();
        if p.cur() != 0 {
            return None;
        }
        (!toks.is_empty()).then_some(Self { text, toks })
    }

    /// The root token (always 0 for a parsed document).
    pub fn root(&self) -> TokId {
        0
    }

    pub fn ty(&self, tok: TokId) -> Option<Type> {
        self.toks.get(tok).map(|t| t.ty)
    }

    fn raw(&self, t: &Tok) -> &'a [u8] {
        &self.text[t.start..t.end]
    }

    fn children(&self, of: TokId) -> impl Iterator<Item = TokId> + '_ {
        let end = self.toks[of].end;
        (of + 1..self.toks.len()).take_while(move |&i| self.toks[i].start < end).filter(move |&i| self.toks[i].parent == Some(of))
    }

    /// The value of `key` in object `obj`. Compares the unescaped key.
    pub fn get(&self, obj: TokId, key: &str) -> Option<TokId> {
        if self.ty(obj)? != Type::Object {
            return None;
        }
        let k = self.children(obj).find(|&i| {
            let raw = self.raw(&self.toks[i]);
            if raw.contains(&b'\\') {
                self.str(i).as_deref() == Some(key)
            } else {
                raw == key.as_bytes()
            }
        })?;
        (k + 1..self.toks.len()).find(|&v| self.toks[v].parent == Some(k))
    }

    /// Element `index` of array `arr`.
    pub fn at(&self, arr: TokId, index: usize) -> Option<TokId> {
        if self.ty(arr)? != Type::Array {
            return None;
        }
        self.children(arr).nth(index)
    }

    /// Element count of an array or pair count of an object; 0 otherwise.
    pub fn len(&self, tok: TokId) -> usize {
        match self.toks.get(tok) {
            Some(t) if matches!(t.ty, Type::Array | Type::Object) => t.size,
            _ => 0,
        }
    }

    /// An object's (key, value) pairs in order; empty for anything else.
    pub fn members(&self, obj: TokId) -> impl Iterator<Item = (TokId, TokId)> + '_ {
        let ok = self.ty(obj) == Some(Type::Object);
        let keys: Vec<TokId> = if ok { self.children(obj).collect() } else { Vec::new() };
        keys.into_iter().filter_map(move |k| (k + 1..self.toks.len()).find(|&v| self.toks[v].parent == Some(k)).map(|v| (k, v)))
    }

    /// Iterates an array's elements.
    pub fn items(&self, arr: TokId) -> impl Iterator<Item = TokId> + '_ {
        let ok = self.ty(arr) == Some(Type::Array);
        (0..if ok { self.len(arr) } else { 0 }).filter_map(move |i| self.at(arr, i))
    }

    /// A dotted path, `"tracks.items.0.album.title"`: an all-digit segment
    /// indexes an array, anything else is a key. Segments are cut at 127
    /// bytes, as in C.
    pub fn path(&self, from: TokId, path: &str) -> Option<TokId> {
        self.toks.get(from)?;
        let mut at = from;
        for seg in path.split('.') {
            let seg = &seg[..seg.floor_char_boundary_compat(127)];
            if seg.is_empty() {
                return None;
            }
            at = if seg.bytes().all(|b| b.is_ascii_digit()) && self.ty(at) == Some(Type::Array) {
                self.at(at, seg.parse().unwrap_or(usize::MAX))?
            } else {
                self.get(at, seg)?
            };
        }
        Some(at)
    }

    /// The string with escapes resolved (`\uXXXX` and surrogate pairs to
    /// UTF-8). `None` when the token is not a string. A lone surrogate
    /// becomes U+FFFD (C wrote it out as invalid UTF-8).
    pub fn str(&self, tok: TokId) -> Option<String> {
        let t = self.toks.get(tok).filter(|t| t.ty == Type::String)?;
        let src = self.raw(t);
        let mut out = Vec::with_capacity(src.len());
        let mut i = 0;
        while i < src.len() {
            if src[i] != b'\\' {
                out.push(src[i]);
                i += 1;
                continue;
            }
            let Some(&esc) = src.get(i + 1) else { break };
            i += 2;
            let byte = match esc {
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'u' => {
                    let Some(mut cp) = hex4(&src[i..]) else { break };
                    i += 4;
                    if (0xD800..=0xDBFF).contains(&cp) && src[i..].starts_with(b"\\u") {
                        if let Some(low @ 0xDC00..=0xDFFF) = hex4(&src[i + 2..]) {
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00);
                            i += 6;
                        }
                    }
                    let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                other => other, // \" \\ \/ and unknown escapes: the character itself
            };
            out.push(byte);
        }
        Some(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    /// Text of a number or string token, as the C code copied it (< 32 bytes).
    fn scalar_text(&self, tok: TokId, max: usize) -> Option<&'a str> {
        let t = self.toks.get(tok).filter(|t| matches!(t.ty, Type::Number | Type::String))?;
        let raw = self.raw(t);
        (!raw.is_empty() && raw.len() < max).then(|| std::str::from_utf8(raw).ok()).flatten()
    }

    fn bool_tok(&self, tok: TokId) -> Option<bool> {
        let t = self.toks.get(tok).filter(|t| t.ty == Type::Bool)?;
        Some(self.text[t.start] == b't')
    }

    /// `json_llong`: numbers and quoted numbers (Qobuz sends ids both ways),
    /// booleans as 0/1.
    pub fn int(&self, tok: TokId) -> Option<i64> {
        if let Some(b) = self.bool_tok(tok) {
            return Some(b as i64);
        }
        super::utils::strtoll(self.scalar_text(tok, 32)?)
    }

    pub fn float(&self, tok: TokId) -> Option<f64> {
        super::utils::strtod(self.scalar_text(tok, 64)?)
    }

    /// Booleans, and numbers as non-zero (Qobuz sends flags both ways).
    pub fn bool(&self, tok: TokId) -> Option<bool> {
        if let Some(b) = self.bool_tok(tok) {
            return Some(b);
        }
        (self.ty(tok)? == Type::Number).then(|| self.int(tok).map(|v| v != 0)).flatten()
    }

    /// The value's JSON text exactly as it stands in the document (a string
    /// with its quotes): how a nested object is kept to be parsed again later.
    pub fn raw_json(&self, tok: TokId) -> Option<&'a str> {
        let t = self.toks.get(tok)?;
        let (start, end) = if t.ty == Type::String { (t.start - 1, t.end + 1) } else { (t.start, t.end) };
        std::str::from_utf8(&self.text[start..end]).ok()
    }

    // The lenient shorthands: a missing field or wrong type gives the fallback.
    pub fn obj_str(&self, obj: TokId, key: &str) -> Option<String> {
        self.get(obj, key).and_then(|t| self.str(t))
    }
    pub fn obj_int(&self, obj: TokId, key: &str, fallback: i64) -> i64 {
        self.get(obj, key).and_then(|t| self.int(t)).unwrap_or(fallback)
    }
    pub fn obj_bool(&self, obj: TokId, key: &str, fallback: bool) -> bool {
        self.get(obj, key).and_then(|t| self.bool(t)).unwrap_or(fallback)
    }
}

/// `str::floor_char_boundary` is unstable; this is the same for one use.
trait FloorCharBoundary {
    fn floor_char_boundary_compat(&self, i: usize) -> usize;
}
impl FloorCharBoundary for str {
    fn floor_char_boundary_compat(&self, i: usize) -> usize {
        let mut i = i.min(self.len());
        while !self.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QOBUZ: &str = r#"{"tracks":{"total":2,"items":[
        {"id":"12345678901","title":"A \"quoted\" é 🎵","album":{"image":{"small":"s.jpg"}},"hires":true},
        {"id":42,"title":"B","album":{"image":{"small":"t.jpg"}},"hires":0,"rate":44.1}
    ]},"small":"decoy"}"#;

    #[test]
    fn navigates_nested_documents() {
        let d = Doc::parse(QOBUZ).unwrap();
        let items = d.path(d.root(), "tracks.items").unwrap();
        assert_eq!(d.len(items), 2);
        assert_eq!(d.items(items).count(), 2);
        let first = d.at(items, 0).unwrap();
        assert_eq!(d.path(first, "album.image.small").and_then(|t| d.str(t)).as_deref(), Some("s.jpg"));
        assert_eq!(d.path(d.root(), "tracks.items.1.album.image.small").and_then(|t| d.str(t)).as_deref(), Some("t.jpg"));
        assert_eq!(d.obj_str(d.root(), "small").as_deref(), Some("decoy"));
        assert_eq!(d.path(d.root(), "tracks.items.2"), None);
        assert_eq!(d.path(d.root(), "tracks..items"), None);
    }

    #[test]
    fn scalars() {
        let d = Doc::parse(QOBUZ).unwrap();
        let items = d.path(d.root(), "tracks.items").unwrap();
        let (a, b) = (d.at(items, 0).unwrap(), d.at(items, 1).unwrap());
        assert_eq!(d.obj_int(a, "id", 0), 12345678901); // quoted, above 2^31
        assert_eq!(d.obj_int(b, "id", 0), 42);
        assert!(d.obj_bool(a, "hires", false));
        assert!(!d.obj_bool(b, "hires", true));
        assert_eq!(d.get(b, "rate").and_then(|t| d.float(t)), Some(44.1));
        assert_eq!(d.obj_int(b, "missing", -1), -1);
        assert_eq!(d.obj_int(b, "album", -1), -1); // wrong type
        assert_eq!(d.obj_str(a, "title").as_deref(), Some("A \"quoted\" é 🎵"));
    }

    #[test]
    fn escaped_keys_compare_unescaped() {
        let d = Doc::parse(r#"{"ab":1,"x":{"k":2}}"#).unwrap();
        assert_eq!(d.obj_int(0, "ab", 0), 1);
        assert_eq!(d.obj_int(0, "k", 0), 0); // not a direct child
    }

    #[test]
    fn rejects_malformed() {
        for bad in ["", "{", "[1,]", r#"{"a":1,}"#, r#"{"a" 1}"#, "{1:2}", "[1 2]", r#""open"#, "{} {}", "nope"] {
            assert!(Doc::parse(bad).is_none(), "{bad:?}");
        }
        let deep = "[".repeat(MAX_DEPTH + 1) + &"]".repeat(MAX_DEPTH + 1);
        assert!(Doc::parse(&deep).is_none());
        let ok = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert!(Doc::parse(&ok).is_some());
        assert!(Doc::parse(" [true, false, null, -1.5e3] \n").is_some());
    }
}
