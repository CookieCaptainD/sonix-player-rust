//! The `listorder` collation of library.c and everything derived from it:
//! script groups (punctuation, digits, Latin, Greek, Cyrillic, kana, CJK,
//! Hangul, other), case and accent folding, the leading article skipped, and
//! the same order written down as bytes (the sort key) so an ordinary index
//! can serve it.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub const SORT_KEY_MAX: usize = 512;
/// '#', A-Z, and one past Z for every script the collation files below it.
pub const INDEX_BUCKETS: usize = 28;
pub const INDEX_PAST_Z: char = '~';
pub const INDEX_PAST_Z_SLOT: usize = 27;
pub const ALBUM_KEY_SEP: char = '\x1f';

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Group {
    Empty = 0,
    Symbol,
    Digit,
    Latin,
    Greek,
    Cyrillic,
    Kana,
    Cjk,
    Hangul,
    Other,
}

/// One character; a bad byte is returned as itself so a mis-encoded tag
/// still sorts somewhere. 0 at the end.
fn utf8_next(t: &[u8], pos: &mut usize) -> u32 {
    let Some(&first) = t.get(*pos) else { return 0 };
    let (extra, mut code) = match first {
        0x00..=0x7F => {
            *pos += 1;
            return first as u32;
        }
        f if f & 0xE0 == 0xC0 => (1, (f & 0x1F) as u32),
        f if f & 0xF0 == 0xE0 => (2, (f & 0x0F) as u32),
        f if f & 0xF8 == 0xF0 => (3, (f & 0x07) as u32),
        _ => {
            *pos += 1;
            return first as u32;
        }
    };
    // The C's bound: a sequence ending exactly at the end is "truncated".
    if *pos + extra >= t.len() {
        *pos += 1;
        return first as u32;
    }
    for i in 1..=extra {
        let c = t[*pos + i];
        if c & 0xC0 != 0x80 {
            *pos += 1;
            return first as u32;
        }
        code = (code << 6) | (c & 0x3F) as u32;
    }
    *pos += extra + 1;
    code
}

/// By hand: these bytes must compare the way the code points do.
fn utf8_encode(code: u32, out: &mut Vec<u8>) {
    if code < 0x80 {
        out.push(code as u8);
    } else if code < 0x800 {
        out.extend_from_slice(&[0xC0 | (code >> 6) as u8, 0x80 | (code & 0x3F) as u8]);
    } else if code < 0x10000 {
        out.extend_from_slice(&[0xE0 | (code >> 12) as u8, 0x80 | ((code >> 6) & 0x3F) as u8, 0x80 | (code & 0x3F) as u8]);
    } else {
        out.extend_from_slice(&[0xF0 | ((code >> 18) & 0x07) as u8, 0x80 | ((code >> 12) & 0x3F) as u8, 0x80 | ((code >> 6) & 0x3F) as u8, 0x80 | (code & 0x3F) as u8]);
    }
}

fn encoded_len(code: u32) -> usize {
    match code {
        0..=0x7F => 1,
        0x80..=0x7FF => 2,
        0x800..=0xFFFF => 3,
        _ => 4,
    }
}

pub fn group_of(code: u32) -> Group {
    match code {
        0 => Group::Empty,
        0x30..=0x39 => Group::Digit,
        0x41..=0x5A | 0x61..=0x7A => Group::Latin,
        1..=0x7F => Group::Symbol,
        0xC0..=0x24F => Group::Latin,
        0x370..=0x3FF => Group::Greek,
        0x400..=0x4FF => Group::Cyrillic,
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9D => Group::Kana,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF => Group::Cjk,
        0x1100..=0x11FF | 0xAC00..=0xD7AF => Group::Hangul,
        0x2000..=0x2BFF => Group::Symbol,
        _ => Group::Other,
    }
}

/// Accented Latin to the letter underneath (Latin-1 and Extended-A).
fn fold_latin_accent(code: u32) -> u32 {
    const LATIN1: &[u8; 64] = b"aaaaaaaceeeeiiiidnooooo\0ouuuuypsaaaaaaaceeeeiiiidnooooo\0ouuuuypy";
    if (0xC0..=0xFF).contains(&code) {
        let f = LATIN1[(code - 0xC0) as usize];
        return if f != 0 { f as u32 } else { code };
    }
    if (0x100..=0x17F).contains(&code) {
        // Run by run, as the C writes it out: (letter, how many code points).
        const RUNS: [(u8, u32); 20] = [(b'a', 6), (b'c', 8), (b'd', 4), (b'e', 10), (b'g', 8), (b'h', 4), (b'i', 12), (b'j', 2), (b'k', 3), (b'l', 10), (b'n', 9), (b'o', 8), (b'r', 6), (b's', 8), (b't', 6), (b'u', 12), (b'w', 2), (b'y', 3), (b'z', 6), (b's', 1)];
        let mut at = 0x100;
        for (letter, n) in RUNS {
            if code < at + n {
                return letter as u32;
            }
            at += n;
        }
    }
    code
}

/// Case folding, far enough for the alphabets that have a case.
pub fn fold_case(code: u32) -> u32 {
    match code {
        0x41..=0x5A => code + 32,
        0xC0..=0x17F => fold_latin_accent(code),
        0x391..=0x3A9 => code + 32,
        0x410..=0x42F => code + 32,
        // Ё files under Е.
        0x401 | 0x451 => 0x435,
        0x400..=0x40F => code + 80,
        _ => code,
    }
}

static SKIP_ARTICLES: AtomicBool = AtomicBool::new(true);

/// "The Beatles" under B; on by default.
pub fn set_skip_articles(on: bool) {
    SKIP_ARTICLES.store(on, Relaxed);
}

pub fn skip_articles() -> bool {
    SKIP_ARTICLES.load(Relaxed)
}

/// The leading English or Italian article's length, when skipped.
fn skip_article(t: &[u8]) -> usize {
    if !skip_articles() {
        return 0;
    }
    const ARTICLES: [&[u8]; 13] = [b"the ", b"a ", b"an ", b"il ", b"lo ", b"la ", b"i ", b"gli ", b"le ", b"l'", b"un ", b"uno ", b"una "];
    ARTICLES.iter().find(|a| t.len() > a.len() && t[..a.len()].eq_ignore_ascii_case(a)).map_or(0, |a| a.len())
}

/// The collation: group of the first character, then folded code points.
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let (mut pa, mut pb) = (skip_article(a), skip_article(b));
    let (mut qa, mut qb) = (pa, pb);
    let ga = group_of(utf8_next(a, &mut qa));
    let gb = group_of(utf8_next(b, &mut qb));
    if ga != gb {
        return ga.cmp(&gb);
    }
    loop {
        let ca = utf8_next(a, &mut pa);
        let cb = utf8_next(b, &mut pb);
        if ca == 0 || cb == 0 {
            return if ca == cb {
                Ordering::Equal
            } else if ca == 0 {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let (fa, fb) = (fold_case(ca), fold_case(cb));
        if fa != fb {
            return fa.cmp(&fb);
        }
    }
}

/// Case-blind name order with digit runs compared as numbers: "2" before "10".
pub fn natural_compare(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (zi, zj) = (i, j);
            while i < a.len() && a[i] == b'0' {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' {
                j += 1;
            }
            let ni = a[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            let nj = b[j..].iter().take_while(|c| c.is_ascii_digit()).count();
            let by_num = ni.cmp(&nj).then_with(|| a[i..i + ni].cmp(&b[j..j + nj]));
            if by_num != Ordering::Equal {
                return by_num;
            }
            // Same value: fewer leading zeros first, so the order is stable.
            let by_lead = (i - zi).cmp(&(j - zj));
            if by_lead != Ordering::Equal {
                return by_lead;
            }
            i += ni;
            j += nj;
        } else {
            let (ca, cb) = (a[i].to_ascii_lowercase(), b[j].to_ascii_lowercase());
            match ca.cmp(&cb) {
                Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
                other => return other,
            }
        }
    }
    match (i >= a.len(), j >= b.len()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => Ordering::Equal,
    }
}

/// The collation's order as bytes: the group as a digit, then the folded
/// code points as UTF-8. Digit runs are encoded by numeric value so byte
/// order is natural. Never empty, no NUL.
pub fn sort_key(name: &str) -> String {
    let t = name.as_bytes();
    let mut pos = skip_article(t);
    let mut peek = pos;
    let mut out = vec![b'0' + group_of(utf8_next(t, &mut peek)) as u8];
    while pos < t.len() {
        let ch = t[pos];
        if ch.is_ascii_digit() {
            let start = pos;
            while pos < t.len() && t[pos].is_ascii_digit() {
                pos += 1;
            }
            let mut sig = start;
            while sig + 1 < pos && t[sig] == b'0' {
                sig += 1;
            }
            let lead = (sig - start).min(99);
            let sig_len = (pos - sig).min(20);
            if out.len() + 4 + sig_len >= SORT_KEY_MAX {
                break;
            }
            out.push(b'0' + (sig_len / 10) as u8);
            out.push(b'0' + (sig_len % 10) as u8);
            out.extend_from_slice(&t[sig..sig + sig_len]);
            out.push(b'0' + (lead / 10) as u8);
            out.push(b'0' + (lead % 10) as u8);
            continue;
        }
        let c = utf8_next(t, &mut pos);
        if c == 0 {
            break;
        }
        let f = fold_case(c);
        if out.len() + encoded_len(f) >= SORT_KEY_MAX {
            break;
        }
        utf8_encode(f, &mut out);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The folding alone over a whole string, as foldcase() in SQL.
pub fn fold_text(text: &str) -> String {
    let t = text.as_bytes();
    let mut pos = 0;
    let mut out = Vec::with_capacity(t.len());
    loop {
        let c = utf8_next(t, &mut pos);
        if c == 0 {
            break;
        }
        let f = fold_case(c);
        if out.len() + encoded_len(f) >= SORT_KEY_MAX {
            break;
        }
        utf8_encode(f, &mut out);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fnv1a(t: &[u8], mut h: u32) -> u32 {
    for &b in t {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    h
}

/// Whose an album is, short: the folded album artist ("a…"), or the folder
/// with ASCII case dropped ("d…").
pub fn album_key(album_artist: Option<&str>, path: &str) -> String {
    if let Some(a) = album_artist.filter(|a| !a.is_empty()) {
        return format!("a{:08x}", fnv1a(fold_text(a).as_bytes(), 2166136261));
    }
    let mut folder: Vec<u8> = path.as_bytes()[..path.len().min(511)].to_vec();
    if let Some(s) = folder.iter().rposition(|&c| c == b'/') {
        folder.truncate(s);
    }
    folder.make_ascii_lowercase();
    format!("d{:08x}", fnv1a(&folder, 2166136261))
}

/// The part of an album value a person reads.
pub fn album_title(value: &str) -> &str {
    value.split(ALBUM_KEY_SEP).next().unwrap_or(value)
}

/// Whether two album values name the same record; a name alone matches
/// either form, by name without regard to ASCII case.
pub fn album_same(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.contains(ALBUM_KEY_SEP) && b.contains(ALBUM_KEY_SEP) {
        return false;
    }
    album_title(a).eq_ignore_ascii_case(album_title(b))
}

/// The A-Z letter of a name: 'A'-'Z', '#' for empty/punctuation/digits, '~'
/// for what sorts past Z.
pub fn index_letter(name: &str) -> char {
    let t = name.as_bytes();
    if t.is_empty() {
        return '#';
    }
    let mut pos = skip_article(t);
    let code = utf8_next(t, &mut pos);
    let g = group_of(code);
    if g > Group::Latin {
        return INDEX_PAST_Z;
    }
    if g != Group::Latin {
        return '#';
    }
    match fold_case(code) {
        c @ 0x61..=0x7A => (c as u8 - 32) as char,
        _ => INDEX_PAST_Z,
    }
}

/// The same answered from a sort key.
pub fn index_letter_of_key(key: &str) -> char {
    let k = key.as_bytes();
    let Some(&g) = k.first() else { return '#' };
    let g = g as i32 - b'0' as i32;
    if g > Group::Latin as i32 {
        return INDEX_PAST_Z;
    }
    if g != Group::Latin as i32 {
        return '#';
    }
    match k.get(1) {
        Some(&c @ b'a'..=b'z') => (c - 32) as char,
        _ => INDEX_PAST_Z,
    }
}

pub fn index_slot(letter: char) -> usize {
    match letter {
        'A'..='Z' => letter as usize - 'A' as usize + 1,
        INDEX_PAST_Z => INDEX_PAST_Z_SLOT,
        _ => 0,
    }
}

/// The A-Z index character and group of a name ("A", "0-9", or the
/// character itself), for the stock schema's `character` column.
pub fn index_character(name: &str) -> (String, Group) {
    let t = name.as_bytes();
    if t.is_empty() {
        return ("#".into(), Group::Empty);
    }
    let start = skip_article(t);
    let mut pos = start;
    let code = utf8_next(t, &mut pos);
    let g = group_of(code);
    if g == Group::Latin && code < 0x80 {
        return (((code as u8).to_ascii_uppercase() as char).to_string(), g);
    }
    if g == Group::Digit {
        return ("0-9".into(), g);
    }
    let s = String::from_utf8_lossy(&t[start..pos]).into_owned();
    (if s.is_empty() { "#".into() } else { s }, g)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_and_keys() {
        let mut names = vec!["Zappa", "The Beatles", "9 Crimes", "…", "Évolution", "evolution", "Кино", "かな", "中文", "Ёлка", "Abba"];
        names.sort_by(|a, b| compare(a.as_bytes(), b.as_bytes()));
        assert_eq!(names, vec!["…", "9 Crimes", "Abba", "The Beatles", "Évolution", "evolution", "Zappa", "Ёлка", "Кино", "かな", "中文"]);
        // The key's byte order is the collation's order.
        let mut keyed = names.clone();
        keyed.sort_by_key(|n| sort_key(n));
        assert_eq!(keyed, names);
        assert_eq!(index_letter("The Beatles"), 'B');
        assert_eq!(index_letter("Évolution"), 'E');
        assert_eq!(index_letter("9 Crimes"), '#');
        assert_eq!(index_letter("Кино"), '~');
        for n in &names {
            assert_eq!(index_letter_of_key(&sort_key(n)), index_letter(n), "{n}");
        }
        assert_eq!(fold_latin_accent(0x160), 's' as u32); // Š under S
        assert_eq!(fold_latin_accent(0x141), 'l' as u32); // Ł under L
        assert_eq!(fold_text("BJÖRK Кино"), "bjork кино");
        assert_eq!(album_key(Some("ABBA"), "/x"), album_key(Some("abba"), "/y"));
        assert_eq!(album_key(None, "/Music/A/1.flac"), album_key(Some(""), "/music/a/2.flac"));
        assert!(album_same("Hits\x1fa1", "Hits") && !album_same("Hits\x1fa1", "Hits\x1fa2"));
        assert_eq!(index_character("the 9"), ("0-9".into(), Group::Digit));
        set_skip_articles(false);
        assert_eq!(index_letter("The Beatles"), 'T');
        set_skip_articles(true);
    }
}
