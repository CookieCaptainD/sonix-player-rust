//! `lyrics.c`: the words of a track. Looked for as "<file>.lrc" then
//! "<title>.lrc" beside it, the lyrics the file carries, then the same names
//! as .txt. LRC lines are timed and sorted ([offset:] applied); anything else
//! is kept as written. A file may be UTF-8 (BOM or not), UTF-16 with a BOM
//! or Latin-1.

const LYRICS_FILE_MAX: usize = 256 * 1024;
const LYRICS_LINES_MAX: usize = 4000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// When it is sung, -1 when untimed.
    pub ms: i32,
    /// May be empty: a pause between verses.
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lyrics {
    pub lines: Vec<Line>,
    pub synced: bool,
}

/// What a file holds, as UTF-8.
pub fn to_utf8(mut data: &[u8]) -> String {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        data = &data[3..];
    }
    if data.len() >= 2 && (data[..2] == [0xFF, 0xFE] || data[..2] == [0xFE, 0xFF]) {
        let big = data[0] == 0xFE;
        let units: Vec<u16> = data[2..].chunks_exact(2).map(|p| if big { u16::from_be_bytes([p[0], p[1]]) } else { u16::from_le_bytes([p[0], p[1]]) }).take_while(|&u| u != 0).collect();
        return String::from_utf16_lossy(&units);
    }
    match std::str::from_utf8(data) {
        Ok(s) => s.to_string(),
        // Latin-1, which is what a desktop not asked writes.
        Err(_) => data.iter().map(|&b| b as char).collect(),
    }
}

fn read_text_file(path: &str) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(LYRICS_FILE_MAX as u64).read_to_end(&mut buf).ok()?;
    (!buf.is_empty()).then(|| to_utf8(&buf))
}

/// "<dir>/<name>.<ext>", a name with no slash.
fn read_beside(path: &str, name: &str, ext: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let candidate = match path.rfind('/') {
        Some(s) => format!("{}/{name}.{ext}", &path[..s]),
        None => format!("{name}.{ext}"),
    };
    (candidate.len() < 1024).then(|| read_text_file(&candidate)).flatten()
}

fn read_by_names(path: &str, title: Option<&str>, ext: &str) -> Option<String> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let stem = match base.rfind('.') {
        Some(d) if d > 0 => &base[..d],
        _ => base,
    };
    read_beside(path, stem, ext).or_else(|| title.filter(|t| !t.is_empty()).and_then(|t| read_beside(path, t, ext)))
}

/// "mm:ss", "mm:ss.xx", "mm:ss.xxx" or "mm:ss:xx" in ms.
pub fn parse_time(t: &str) -> Option<i32> {
    let b = t.as_bytes();
    let mut i = 0;
    let num = |i: &mut usize| -> Option<i64> {
        let s = *i;
        let mut v = 0i64;
        while *i < b.len() && b[*i].is_ascii_digit() {
            v = v.saturating_mul(10) + (b[*i] - b'0') as i64;
            *i += 1;
        }
        (*i > s).then_some(v)
    };
    let minutes = num(&mut i)?;
    if b.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    let seconds = num(&mut i)?;
    let mut fraction = 0i64;
    if matches!(b.get(i), Some(b'.') | Some(b':')) {
        i += 1;
        let mut scale = 100;
        while i < b.len() && b[i].is_ascii_digit() {
            fraction += (b[i] - b'0') as i64 * scale;
            scale /= 10;
            i += 1;
        }
    }
    (i == b.len()).then(|| (minutes * 60000 + seconds * 1000 + fraction) as i32)
}

/// strtol's reading: blanks, a sign, digits; 0 for none.
fn strtol(s: &str) -> i32 {
    let t = s.trim_start();
    let (neg, d) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let end = d.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(d.len());
    let v: i64 = d[..end].parse().unwrap_or(0);
    (if neg { -v } else { v }).clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

fn line_has_time(line: &str) -> bool {
    let l = line.trim_start_matches([' ', '\t']);
    l.strip_prefix('[').and_then(|r| r.find(']').map(|e| &r[..e])).is_some_and(|t| parse_time(t).is_some())
}

/// Enhanced LRC word stamps ("<00:12.34>") taken out.
fn strip_word_stamps(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        match after.find('>') {
            Some(gt) if parse_time(&after[..gt]).is_some() => rest = &after[gt + 1..],
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Splits text into lines; None when nothing is left.
pub fn parse(text: &str) -> Option<Lyrics> {
    let synced = text.split('\n').any(line_has_time);
    let mut lines: Vec<Line> = Vec::new();
    let mut offset = 0i32;
    let mut blank_pending = false;
    for raw in text.split('\n') {
        let mut line = raw.trim_start_matches([' ', '\t']).trim_end_matches([' ', '\t', '\r']);
        let mut times = Vec::new();
        let mut header = false;
        while let Some(inner) = line.strip_prefix('[') {
            let Some(end) = inner.find(']') else { break };
            let tag = &inner[..end];
            if let Some(ms) = parse_time(tag) {
                if times.len() < 16 {
                    times.push(ms);
                }
            } else if let Some(o) = tag.strip_prefix("offset:") {
                offset = strtol(o);
                header = true;
            } else if tag.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && tag.contains(':') {
                header = true; // [ar:], [ti:] and the like
            } else {
                break;
            }
            line = &inner[end + 1..];
        }
        let line = strip_word_stamps(line.trim_start_matches([' ', '\t']).trim_end_matches([' ', '\t', '\r']));
        if synced {
            for ms in times {
                if lines.len() < LYRICS_LINES_MAX {
                    lines.push(Line { ms, text: line.clone() });
                }
            }
        } else if !header || !line.is_empty() {
            // One empty line between verses at most, none at the ends.
            if line.is_empty() {
                blank_pending = !lines.is_empty();
            } else {
                if blank_pending && lines.len() < LYRICS_LINES_MAX {
                    lines.push(Line { ms: -1, text: String::new() });
                    blank_pending = false;
                }
                if lines.len() < LYRICS_LINES_MAX {
                    lines.push(Line { ms: -1, text: line });
                }
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    if synced {
        // Stable: equal times keep the file's order.
        lines.sort_by_key(|l| l.ms);
        for l in &mut lines {
            l.ms = (l.ms - offset).max(0); // a positive offset shows words sooner
        }
    }
    Some(Lyrics { lines, synced })
}

/// The lyrics of `path` (`title` for the files named after it). Reads the
/// card: not on the interface thread.
pub fn load(path: &str, title: Option<&str>) -> Option<Lyrics> {
    if path.is_empty() {
        return None;
    }
    let text = read_by_names(path, title, "lrc")
        .or_else(|| super::metadata::read_lyrics(path).map(|t| t.trim_start_matches('\u{feff}').to_string()))
        .or_else(|| read_by_names(path, title, "txt"))?;
    parse(&text)
}

impl Lyrics {
    /// The last line whose time has come; None before the first or untimed.
    pub fn line_at(&self, ms: i32) -> Option<usize> {
        if !self.synced || self.lines.first().is_none_or(|l| ms < l.ms) {
            return None;
        }
        Some(self.lines.partition_point(|l| l.ms <= ms) - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lrc_and_plain() {
        let l = parse("[ar:Me]\n[offset:500]\n[00:02.00][00:10.5]Chorus <00:02.50>word\n[00:05.00]Verse\n").unwrap();
        assert!(l.synced);
        let texts: Vec<(i32, &str)> = l.lines.iter().map(|x| (x.ms, x.text.as_str())).collect();
        assert_eq!(texts, vec![(1500, "Chorus word"), (4500, "Verse"), (10000, "Chorus word")]);
        assert_eq!(l.line_at(1000), None);
        assert_eq!(l.line_at(4600), Some(1));
        assert_eq!(l.line_at(99999), Some(2));
        let p = parse("\n[ti:x]\nOne\n\n\nTwo\n\n").unwrap();
        assert!(!p.synced);
        let texts: Vec<&str> = p.lines.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(texts, vec!["One", "", "Two"]);
        assert!(parse("[ti:x]\n").is_none());
        assert_eq!(parse_time("1:02:5"), Some(62500));
        assert_eq!(to_utf8(b"\xff\xfeA\0\xe9\0"), "Aé");
        assert_eq!(to_utf8(b"caf\xe9"), "café");
    }
}
