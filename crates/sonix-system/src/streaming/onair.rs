//! `src/system/streaming/onair.c`: a stream's on-air text (ICY StreamTitle)
//! reduced to one line: "Artist - Title", a title, or the programme. JSON,
//! tilde/asterisk fields, key="value" fields, codes, URLs, HTML, dangling
//! separators and placeholders are dealt with as stations send them.

use crate::core::json::{Doc, TokId, Type};

const FIELD_MAX: usize = 256;

fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Control characters to one space, runs collapsed, ends trimmed.
fn flatten(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = true;
    for c in text.chars() {
        if (c as u32) < 0x20 || c == '\u{7f}' || c == ' ' {
            if !space {
                out.push(' ');
                space = true;
            }
            continue;
        }
        out.push(c);
        space = false;
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

const ARTIST_KEYS: &[&str] = &["artist", "executor", "performer", "singer"];
const TITLE_KEYS: &[&str] = &["title", "track", "song"];

fn key_has_any(doc: &Doc, key: TokId, parts: &[&str]) -> bool {
    let Some(name) = doc.str(key) else { return false };
    let name = clip(&name, 47).to_lowercase();
    parts.iter().any(|p| name.contains(p))
}

/// The first non-empty string anywhere under `tok` whose key contains one
/// of `parts` and none of `not` ("titleExecutor" is an artist).
fn json_find(doc: &Doc, tok: TokId, parts: &[&str], not: &[&str]) -> Option<String> {
    match doc.ty(tok)? {
        Type::Object => doc.members(tok).find_map(|(k, v)| {
            if key_has_any(doc, k, parts) && !key_has_any(doc, k, not) {
                if let Some(s) = doc.str(v).filter(|s| !s.is_empty()) {
                    return Some(s);
                }
            }
            json_find(doc, v, parts, not)
        }),
        Type::Array => doc.items(tok).find_map(|i| json_find(doc, i, parts, not)),
        _ => None,
    }
}

/// Each complete top-level object tried on its own.
fn from_json(text: &str) -> String {
    let b = text.as_bytes();
    let mut p = 0;
    while p < b.len() {
        let Some(open) = b[p..].iter().position(|&c| c == b'{').map(|i| p + i) else { break };
        let (mut depth, mut in_string, mut q) = (0i32, false, open);
        let mut closed = None;
        while q < b.len() {
            let c = b[q];
            if in_string {
                if c == b'\\' && q + 1 < b.len() {
                    q += 1;
                } else if c == b'"' {
                    in_string = false;
                }
            } else if c == b'"' {
                in_string = true;
            } else if c == b'{' {
                depth += 1;
            } else if c == b'}' {
                depth -= 1;
                if depth == 0 {
                    closed = Some(q);
                    break;
                }
            }
            q += 1;
        }
        let Some(q) = closed else { break };
        if let Some(doc) = Doc::parse(&text[open..=q]) {
            let root = doc.root();
            let artist = json_find(&doc, root, ARTIST_KEYS, &[]).map(|s| clip(&s, FIELD_MAX / 2 - 1)).unwrap_or_default();
            let title = json_find(&doc, root, TITLE_KEYS, ARTIST_KEYS).map(|s| clip(&s, FIELD_MAX / 2 - 1)).unwrap_or_default();
            if !artist.is_empty() && !title.is_empty() {
                return format!("{artist} - {title}");
            }
            if !title.is_empty() {
                return title;
            }
        }
        p = q + 1;
    }
    String::new()
}

// ---------------------------------------------------------------------------
// key="value" fields
// ---------------------------------------------------------------------------

/// (key start, key end, value start, value end, after) of the next field.
fn next_field(t: &[u8], from: usize) -> Option<(usize, usize, usize, usize, usize)> {
    let mut p = from;
    while p < t.len() {
        let starts_word = t[p].is_ascii_alphabetic() && (p == from || !(t[p - 1].is_ascii_alphanumeric() || t[p - 1] == b'_'));
        if !starts_word {
            p += 1;
            continue;
        }
        let k = p;
        while p < t.len() && (t[p].is_ascii_alphanumeric() || t[p] == b'_') {
            p += 1;
        }
        if p + 1 >= t.len() || t[p] != b'=' || (t[p + 1] != b'"' && t[p + 1] != b'\'') {
            // Back to the last character of the word, as C's p-- then p++.
            p = p.max(k + 1);
            continue;
        }
        let quote = t[p + 1];
        let v = p + 2;
        let end = v + t[v..].iter().position(|&c| c == quote)?;
        return Some((k, p, v, end, end + 1));
    }
    None
}

fn key_is(key: &[u8], names: &[&str]) -> bool {
    names.iter().any(|n| key.eq_ignore_ascii_case(n.as_bytes()))
}

fn span(t: &[u8], a: usize, b: usize) -> String {
    clip(&String::from_utf8_lossy(&t[a..b]), FIELD_MAX - 1)
}

/// `Artist - text="Title" ...` and `title="T",artist="A"` alike; None when
/// there is no field.
fn from_fields(text: &str) -> Option<String> {
    const TITLE_NAMES: &[&str] = &["title", "text", "song", "track", "songtitle"];
    const ARTIST_NAMES: &[&str] = &["artist", "performer", "singer"];
    let t = text.as_bytes();
    let (first_key, ..) = next_field(t, 0)?;
    let mut prefix = span(t, 0, first_key);
    let (mut title, mut artist) = (String::new(), String::new());
    let mut p = 0;
    while let Some((k, ke, v, ve, after)) = next_field(t, p) {
        if title.is_empty() && key_is(&t[k..ke], TITLE_NAMES) {
            title = span(t, v, ve);
        } else if artist.is_empty() && key_is(&t[k..ke], ARTIST_NAMES) {
            artist = span(t, v, ve);
        }
        p = after;
    }
    while prefix.ends_with([' ', '-', ',', ';']) {
        prefix.pop();
    }
    if artist.is_empty() && !title.is_empty() {
        artist = prefix.clone();
    }
    Some(if !artist.is_empty() && !title.is_empty() {
        format!("{artist} - {title}")
    } else if !title.is_empty() {
        title
    } else {
        prefix
    })
}

// ---------------------------------------------------------------------------
// codes among the words
// ---------------------------------------------------------------------------

/// Numbers, dates, single characters, hex ids, SPOT_12345, RDS-12345, and
/// long mixed-case runs are codes; "UB40", "Blink-182" are not.
fn is_code(f: &[u8]) -> bool {
    if f.len() < 2 {
        return true;
    }
    let (mut letters, mut digits) = (0, 0);
    let (mut upper, mut lower, mut space, mut other) = (false, false, false, false);
    let (mut hex_only, mut upper_underscore, mut upper_dash) = (true, true, true);
    for &c in f {
        if c.is_ascii_alphabetic() || c >= 0x80 {
            letters += 1;
        }
        digits += c.is_ascii_digit() as i32;
        upper |= c.is_ascii_uppercase();
        lower |= c.is_ascii_lowercase();
        space |= c == b' ';
        other |= !c.is_ascii_alphanumeric();
        hex_only &= c.is_ascii_hexdigit() || c == b'-';
        upper_underscore &= c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_';
        upper_dash &= c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'-';
    }
    if letters == 0 {
        return true;
    }
    if space || digits == 0 {
        return false;
    }
    if f.len() >= 6 && (hex_only || upper_underscore || (upper_dash && digits >= letters)) {
        return true;
    }
    f.len() >= 8 && upper && lower && !other
}

/// Split at `sep`: the first two pieces of words, joined; None without `sep`.
fn from_separated(text: &str, sep: char) -> Option<String> {
    if !text.contains(sep) {
        return None;
    }
    let kept: Vec<&str> =
        text.split(sep).map(|p| p.trim_matches(' ')).filter(|p| !is_code(p.as_bytes())).take(2).collect();
    Some(kept.join(" - "))
}

/// Pieces between " - " that are codes go; a plain number only with three
/// pieces or more ("Smashing Pumpkins - 1979" is a song).
fn drop_code_pieces(text: &str) -> String {
    let pieces: Vec<&str> = text.split(" - ").collect();
    if pieces.len() < 2 {
        return text.to_string();
    }
    let n = pieces.len();
    pieces
        .into_iter()
        .filter(|p| {
            let has_letter = p.bytes().any(|c| c.is_ascii_alphabetic() || c >= 0x80);
            !(p.is_empty() || if has_letter { is_code(p.as_bytes()) } else { n >= 3 })
        })
        .collect::<Vec<_>>()
        .join(" - ")
}

// ---------------------------------------------------------------------------
// the rest
// ---------------------------------------------------------------------------

fn drop_urls(text: &str) -> String {
    let is_url = |w: &str| {
        let l = w.to_ascii_lowercase();
        l.starts_with("http://") || l.starts_with("https://") || l.starts_with("www.")
    };
    let mut out = String::new();
    let words: Vec<&str> = text.split(' ').collect();
    for (i, w) in words.iter().enumerate() {
        if is_url(w) {
            continue;
        }
        out.push_str(w);
        if i + 1 < words.len() {
            out.push(' ');
        }
    }
    out
}

fn drop_html(text: &str) -> String {
    const ENTITIES: [(&str, char); 8] = [
        ("&amp;", '&'),
        ("&quot;", '"'),
        ("&apos;", '\''),
        ("&#39;", '\''),
        ("&#039;", '\''),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&nbsp;", ' '),
    ];
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    'outer: while i < b.len() {
        if b[i] == b'<' && b.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'/') {
            if let Some(close) = b[i..].iter().position(|&c| c == b'>').filter(|&d| d < 40) {
                out.push(b' ');
                i += close + 1;
                continue;
            }
        }
        if b[i] == b'&' {
            for (e, c) in ENTITIES {
                if b[i..].len() >= e.len() && b[i..i + e.len()].eq_ignore_ascii_case(e.as_bytes()) {
                    out.push(c as u8);
                    i += e.len();
                    continue 'outer;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '-' | '|' | '/' | ':')
}

fn trim_separators(text: &str) -> String {
    let mut t = text.trim_matches(is_separator).to_string();
    while let Some(i) = t.find(" - - ") {
        t.replace_range(i..i + 2, "");
    }
    t
}

fn is_placeholder(t: &str) -> bool {
    ["unknown", "unknown - unknown", "n/a", "null", "undefined"].iter().any(|n| t.eq_ignore_ascii_case(n))
}

/// The cleaned line; cut to `size - 1` bytes as the C buffer would be.
pub fn clean(text: &str, size: usize) -> String {
    let mut t = flatten(text);
    if t.starts_with('{') || t.starts_with('[') {
        t = from_json(&t);
    } else if let Some(s) = from_separated(&t, '~') {
        t = s;
    } else if t.matches('*').count() >= 2 {
        t = from_separated(&t, '*').unwrap_or(t);
    } else if let Some(s) = from_fields(&t) {
        t = s;
    }
    t = drop_html(&t);
    t = drop_urls(&t);
    t = flatten(&t);
    t = drop_code_pieces(&t);
    t = trim_separators(&t);
    if is_placeholder(&t) {
        t.clear();
    }
    clip(&t, size.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(s: &str) -> String {
        clean(s, 256)
    }

    #[test]
    fn what_stations_send() {
        assert_eq!(c("  Artist\r\n -  Title "), "Artist - Title");
        assert_eq!(c(r#"{"now":{"titleExecutor":"Ann","songTitle":"Song"}}"#), "Ann - Song");
        assert_eq!(c("Vasco~Albachiara~2026-01-02~A1B2C3D4"), "Vasco - Albachiara");
        assert_eq!(c(r#"Queen - text="Bohemian Rhapsody" song_spot="M" MediaBaseId="123""#), "Queen - Bohemian Rhapsody");
        assert_eq!(c(r#"title="Song",artist="Band",url="http://x""#), "Band - Song");
        assert_eq!(c("Song - A1B2C3D4E5 - Artist"), "Song - Artist");
        assert_eq!(c("Smashing Pumpkins - 1979"), "Smashing Pumpkins - 1979");
        assert_eq!(c("Live <b>now</b> &amp; www.radio.it"), "Live now &");
        assert_eq!(c("- Unknown -"), "");
        assert_eq!(c("UB40 - Red Red Wine"), "UB40 - Red Red Wine");
    }
}
