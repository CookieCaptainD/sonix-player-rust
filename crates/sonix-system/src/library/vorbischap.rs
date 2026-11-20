//! `vorbischap.c`: chapters in the Vorbis comments of an Opus, Ogg Vorbis
//! or FLAC file: `CHAPTER001=00:00:00.000` and `CHAPTER001NAME=...`. Only
//! chapters with a readable time count; sorted by time.

use crate::core::utils::has_extension;

const MAX_CHAPTERS: usize = 1024;
/// Long comments are pictures, never chapters.
const CHAPTER_TEXT_MAX: usize = 64 * 1024;
pub const TITLE_MAX: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub start: f64,
    pub title: String,
}

struct Entry {
    number: i64,
    start: f64,
    title: String,
}

/// "HH:MM:SS.mmm", "MM:SS" -> seconds; None otherwise.
pub fn parse_time(text: &[u8]) -> Option<f64> {
    if text.is_empty() || text.len() >= 40 {
        return None;
    }
    let s = std::str::from_utf8(text).ok()?;
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let mut secs = 0.0;
    for p in parts {
        if !p.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return None;
        }
        secs = secs * 60.0 + p.parse::<f64>().ok()?;
    }
    Some(secs)
}

fn take_comment(c: &mut Vec<Entry>, comment: &[u8]) {
    if comment.len() < 9 || !comment[..7].eq_ignore_ascii_case(b"CHAPTER") || !comment[7].is_ascii_digit() {
        return;
    }
    let Some(eq) = comment.iter().position(|&b| b == b'=') else { return };
    let mut after = 7;
    let mut number = 0i64;
    while after < eq && comment[after].is_ascii_digit() {
        number = number * 10 + (comment[after] - b'0') as i64;
        if number > 100000 {
            return;
        }
        after += 1;
    }
    let value = &comment[eq + 1..];
    let entry = |c: &mut Vec<Entry>| -> Option<usize> {
        if let Some(i) = c.iter().position(|e| e.number == number) {
            return Some(i);
        }
        (c.len() < MAX_CHAPTERS).then(|| {
            c.push(Entry { number, start: -1.0, title: String::new() });
            c.len() - 1
        })
    };
    if after == eq {
        let Some(start) = parse_time(value) else { return };
        if let Some(i) = entry(c) {
            c[i].start = start;
        }
    } else if eq - after == 4 && comment[after..eq].eq_ignore_ascii_case(b"NAME") {
        if let Some(i) = entry(c) {
            let v = &value[..value.len().min(TITLE_MAX - 1)];
            c[i].title = String::from_utf8_lossy(v).into_owned();
        }
    }
}

/// The file's chapters in time order; empty for another format.
pub fn read(path: &str) -> Vec<Chapter> {
    let mut c = Vec::new();
    if has_extension(path, ".opus") || has_extension(path, ".ogg") || has_extension(path, ".oga") {
        let mut small = |t: &[u8]| {
            take_comment(&mut c, t);
            true
        };
        super::oggtags::walk(path, CHAPTER_TEXT_MAX, Some(&mut small), None);
    } else if has_extension(path, ".flac") {
        for t in super::flacmeta::flac_comments(path) {
            take_comment(&mut c, &t);
        }
    }
    c.retain(|e| e.start >= 0.0);
    c.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal).then(a.number.cmp(&b.number)));
    c.into_iter().map(|e| Chapter { start: e.start, title: e.title }).collect()
}

pub fn present(path: &str) -> bool {
    !read(path).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_order() {
        assert_eq!(parse_time(b"01:02:03.5"), Some(3723.5));
        assert_eq!(parse_time(b"02:03"), Some(123.0));
        assert_eq!(parse_time(b"5"), None);
        assert_eq!(parse_time(b"a:1"), None);
        let path = std::env::temp_dir().join(format!("sonix-vchap-{}.ogg", std::process::id()));
        std::fs::write(&path, super::super::oggtags::build_vorbis(&[b"CHAPTER002=00:10:00", b"chapter001=00:00:00.000", b"CHAPTER001NAME=One", b"CHAPTER003NAME=no time"])).unwrap();
        let ch = read(&path.to_string_lossy());
        assert_eq!(ch, vec![Chapter { start: 0.0, title: "One".into() }, Chapter { start: 600.0, title: String::new() }]);
        let _ = std::fs::remove_file(path);
    }
}
