//! `bookmarks.c`: a reading position plus a line of the text that was on
//! screen, in the reader's own config file under the hash of the book's path:
//!
//! ```text
//! [bookmarks]
//! n_1a2b3c4d5e6f7a8b = 2
//! b_1a2b3c4d5e6f7a8b_0 = 3:41:120|Nel mezzo del cammin di nostra vita
//! ```

use crate::core::config::{self, ConfigStore};

pub const MAX_PER_BOOK: i32 = 64;
/// The snippet fits a config value with the position in front of it.
pub const TEXT_MAX: usize = 96;
const SECTION: &str = "bookmarks";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bookmark {
    pub spine: u32,
    pub block: u32,
    pub offset: u32,
    pub text: String,
}

/// FNV-1a of the path, sixteen hex digits -- with the C's offset basis,
/// which is the standard one missing its last digit.
pub fn key(book_path: &str) -> String {
    let mut h: u64 = 1469598103934665603;
    for &b in book_path.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    format!("{h:016x}")
}

fn count_key(book_path: &str) -> String {
    format!("n_{}", key(book_path))
}

fn entry_key(book_path: &str, index: i32) -> String {
    format!("b_{}_{}", key(book_path), index.clamp(0, MAX_PER_BOOK))
}

/// At most `max - 1` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() < max {
        return s;
    }
    let mut n = max - 1;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

fn count_in(c: &ConfigStore, book_path: &str) -> i32 {
    if book_path.is_empty() {
        return 0;
    }
    c.get_int(SECTION, &count_key(book_path), 0).clamp(0, MAX_PER_BOOK as i64) as i32
}

/// "a:b:c|text"; the text may hold colons of its own.
pub fn parse_value(value: &str) -> Option<Bookmark> {
    let (pos, text) = match value.find('|') {
        Some(i) => (&value[..i], Some(&value[i + 1..])),
        None => (value, None),
    };
    let mut it = pos.splitn(3, ':').map(|n| n.trim().parse::<u32>());
    let (Some(Ok(spine)), Some(Ok(block)), Some(Ok(offset))) = (it.next(), it.next(), it.next()) else { return None };
    Some(Bookmark { spine, block, offset, text: text.map_or(String::new(), |t| cut(t, TEXT_MAX).to_string()) })
}

fn get_in(c: &ConfigStore, book_path: &str, index: i32) -> Option<Bookmark> {
    if index < 0 || index >= count_in(c, book_path) {
        return None;
    }
    c.get(SECTION, &entry_key(book_path, index)).filter(|v| !v.is_empty()).and_then(parse_value)
}

fn write_entry(c: &mut ConfigStore, book_path: &str, index: i32, bm: &Bookmark) {
    let value = format!("{}:{}:{}|{}", bm.spine, bm.block, bm.offset, bm.text);
    c.set(SECTION, &entry_key(book_path, index), cut(&value, 160));
}

pub fn count(book_path: &str) -> i32 {
    count_in(&config::ebook(), book_path)
}

/// Oldest first.
pub fn get(book_path: &str, index: i32) -> Option<Bookmark> {
    get_in(&config::ebook(), book_path, index)
}

/// False when full or the same position is already marked.
pub fn add(book_path: &str, spine: u32, block: u32, offset: u32, text: Option<&str>) -> bool {
    if book_path.is_empty() {
        return false;
    }
    let mut c = config::ebook();
    let n = count_in(&c, book_path);
    if n >= MAX_PER_BOOK {
        return false;
    }
    if (0..n).filter_map(|i| get_in(&c, book_path, i)).any(|e| (e.spine, e.block, e.offset) == (spine, block, offset)) {
        return false;
    }
    let mut t = cut(text.unwrap_or(""), TEXT_MAX).to_string();
    // Cut mid-word: back to the last space, if not too far back.
    if t.len() == TEXT_MAX - 1 {
        if let Some(sp) = t.rfind(' ').filter(|&sp| sp > TEXT_MAX / 2) {
            t.truncate(sp);
        }
    }
    write_entry(&mut c, book_path, n, &Bookmark { spine, block, offset, text: t });
    c.set_int(SECTION, &count_key(book_path), (n + 1) as i64);
    c.save();
    true
}

/// Removes one, shifting the rest down so the numbering stays dense.
pub fn remove(book_path: &str, index: i32) -> bool {
    let mut c = config::ebook();
    let n = count_in(&c, book_path);
    if index < 0 || index >= n {
        return false;
    }
    for i in index..n - 1 {
        if let Some(next) = get_in(&c, book_path, i + 1) {
            write_entry(&mut c, book_path, i, &next);
        }
    }
    c.set(SECTION, &entry_key(book_path, n - 1), "");
    c.set_int(SECTION, &count_key(book_path), (n - 1) as i64);
    c.save();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_values() {
        // The C's offset basis is one digit short of FNV's; existing keys
        // depend on it.
        assert_eq!(key(""), "14650fb0739d0383");
        assert_eq!(entry_key("x", 99), format!("b_{}_64", key("x")));
        let bm = parse_value("3:41:120|a: b|c").unwrap();
        assert_eq!((bm.spine, bm.block, bm.offset, bm.text.as_str()), (3, 41, 120, "a: b|c"));
        assert_eq!(parse_value("3:x:1|t"), None);
        assert_eq!(parse_value("1:2:3").unwrap().text, "");
    }
}
