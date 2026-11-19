//! `src/system/streaming/opml.c`: the subscription lists podcast apps
//! export. Only <outline xmlUrl=...> is read (nested ones walked flat, either
//! quote style, the five named entities and numeric ones).

use super::podcastdl;
use std::io::Write;

pub const MAX_FEEDS: usize = 200;
pub const MAX_FILES: usize = 16;
const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpmlFeed {
    pub title: String,
    pub url: String,
}

fn has_opml_extension(name: &str) -> bool {
    name.rfind('.').is_some_and(|d| name[d..].eq_ignore_ascii_case(".opml"))
}

fn find_in(dir: &str, out: &mut Vec<String>, max: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= max {
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        // A Mac's "._name.opml" is not a list.
        if name.starts_with('.') || !has_opml_extension(&name) {
            continue;
        }
        let full = format!("{dir}/{name}");
        if std::fs::metadata(&full).is_ok_and(|m| m.is_file()) {
            out.push(full);
        }
    }
}

/// The .opml files in the card's root and its Podcast folder, by name.
pub fn find_files(card_root: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    if card_root.is_empty() || max == 0 {
        return out;
    }
    find_in(card_root, &mut out, max);
    find_in(&format!("{card_root}/{}", podcastdl::FOLDER), &mut out, max);
    let base = |p: &String| p.rsplit('/').next().unwrap_or(p).to_lowercase();
    out.sort_by_key(base);
    out
}

/// Entities resolved, outer white space trimmed.
fn unescape(v: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < v.len() {
        if v[i] != b'&' {
            let next = v[i..].iter().position(|&c| c == b'&').map_or(v.len(), |p| i + p);
            out.push_str(&String::from_utf8_lossy(&v[i..next]));
            i = next;
            continue;
        }
        let semi = v[i..].iter().position(|&c| c == b';').filter(|&p| p <= 10).map(|p| i + p);
        let decoded = semi.and_then(|semi| {
            let name = std::str::from_utf8(&v[i + 1..semi]).ok()?;
            let cp = match name {
                "amp" => '&' as u32,
                "lt" => '<' as u32,
                "gt" => '>' as u32,
                "quot" => '"' as u32,
                "apos" => '\'' as u32,
                n if n.len() >= 2 && n.starts_with('#') => {
                    let num = &n[1..];
                    let (digits, radix) = match num.strip_prefix(['x', 'X']) {
                        Some(h) => (h, 16),
                        None => (num, 10),
                    };
                    let end = digits.find(|c: char| !c.is_digit(radix)).unwrap_or(digits.len());
                    u32::from_str_radix(&digits[..end], radix).ok().filter(|c| *c > 0)?
                }
                _ => return None,
            };
            Some((char::from_u32(cp), semi + 1))
        });
        match decoded {
            Some((ch, next)) => {
                if let Some(ch) = ch {
                    out.push(ch);
                }
                i = next;
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out.trim().to_string()
}

/// The value of attribute `want` (name case ignored) in the tag text.
fn attribute(tag: &[u8], want: &str) -> Option<String> {
    let ws = |c: u8| c.is_ascii_whitespace();
    let mut p = 0;
    while p < tag.len() {
        while p < tag.len() && (ws(tag[p]) || tag[p] == b'/') {
            p += 1;
        }
        let name = p;
        while p < tag.len() && !ws(tag[p]) && tag[p] != b'=' && tag[p] != b'>' && tag[p] != b'/' {
            p += 1;
        }
        let name_end = p;
        while p < tag.len() && ws(tag[p]) {
            p += 1;
        }
        if p >= tag.len() || tag[p] != b'=' {
            if name_end == name {
                p += 1;
            }
            continue;
        }
        p += 1;
        while p < tag.len() && ws(tag[p]) {
            p += 1;
        }
        let (value, value_end);
        if p < tag.len() && (tag[p] == b'"' || tag[p] == b'\'') {
            let quote = tag[p];
            p += 1;
            value = p;
            while p < tag.len() && tag[p] != quote {
                p += 1;
            }
            value_end = p;
            if p < tag.len() {
                p += 1;
            }
        } else {
            value = p;
            while p < tag.len() && !ws(tag[p]) && tag[p] != b'>' {
                p += 1;
            }
            value_end = p;
        }
        if tag[name..name_end].eq_ignore_ascii_case(want.as_bytes()) {
            return Some(unescape(&tag[value..value_end]));
        }
    }
    None
}

/// The feeds of the text, in order, each address once.
pub fn parse(text: &[u8], max: usize) -> Vec<OpmlFeed> {
    let mut out: Vec<OpmlFeed> = Vec::new();
    let mut p = 0;
    while out.len() < max && p < text.len() {
        let Some(open) = text[p..].iter().position(|&c| c == b'<').map(|i| p + i) else { break };
        let after = text.get(open + 1..open + 8);
        let next = text.get(open + 8).copied().unwrap_or(0);
        if !after.is_some_and(|a| a.eq_ignore_ascii_case(b"outline"))
            || !(next.is_ascii_whitespace() || next == b'/' || next == b'>')
        {
            p = open + 1;
            continue;
        }
        // The tag's end: the first '>' outside quotes.
        let mut q = open + 8;
        let mut quote = 0u8;
        while q < text.len() && (quote != 0 || text[q] != b'>') {
            if quote != 0 && text[q] == quote {
                quote = 0;
            } else if quote == 0 && (text[q] == b'"' || text[q] == b'\'') {
                quote = text[q];
            }
            q += 1;
        }
        let tag = &text[open + 8..q];
        if let Some(url) = attribute(tag, "xmlUrl").filter(|u| !u.is_empty()) {
            let mut title = attribute(tag, "title").filter(|t| !t.is_empty()).or_else(|| attribute(tag, "text")).unwrap_or_default();
            if title.is_empty() {
                title = url.clone();
            }
            if !out.iter().any(|f| f.url == url) {
                out.push(OpmlFeed { title, url });
            }
        }
        p = if q < text.len() { q + 1 } else { text.len() };
    }
    out
}

/// None when the file cannot be read (an empty one is an empty list).
pub fn read(path: &str, max: usize) -> Option<Vec<OpmlFeed>> {
    let size = std::fs::metadata(path).ok()?.len();
    if size == 0 {
        return Some(Vec::new());
    }
    if size > MAX_BYTES {
        return None;
    }
    Some(parse(&std::fs::read(path).ok()?, max))
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// OPML 2.0 through a temporary file renamed into place.
pub fn write(path: &str, feeds: &[OpmlFeed]) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head>\n    <title>Sonix Player</title>\n  \
         </head>\n  <body>\n",
    );
    for f in feeds {
        let t = escaped(&f.title);
        text.push_str(&format!("    <outline type=\"rss\" text=\"{t}\" title=\"{t}\" xmlUrl=\"{}\"/>\n", escaped(&f.url)));
    }
    text.push_str("  </body>\n</opml>\n");
    let tmp = format!("{path}.tmp");
    let ok = std::fs::File::create(&tmp).and_then(|mut f| f.write_all(text.as_bytes())).is_ok();
    if !ok || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    #[cfg(unix)]
    unsafe {
        libc::sync()
    };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_apps_export() {
        let text = br#"<opml><body><outline text="Folder"><OUTLINE type="rss" TEXT='A &amp; B' xmlUrl="http://a/feed?x=1&amp;y=2"/>
            <outline title=" Caf&#233; " text="ignored" xmlurl='http://c'/><outline xmlUrl="http://a/feed?x=1&amp;y=2"/>
            <outline xmlUrl="http://notitle"></outline></outline></body></opml>"#;
        let feeds = parse(text, 10);
        assert_eq!(
            feeds,
            [
                OpmlFeed { title: "A & B".into(), url: "http://a/feed?x=1&y=2".into() },
                OpmlFeed { title: "Café".into(), url: "http://c".into() },
                OpmlFeed { title: "http://notitle".into(), url: "http://notitle".into() },
            ]
        );
    }

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("sonix-opml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("subs.opml").to_string_lossy().into_owned();
        let feeds = [OpmlFeed { title: "\"Q\" <&>".into(), url: "http://x?a&b".into() }];
        assert!(write(&p, &feeds));
        assert_eq!(read(&p, 10).unwrap(), feeds);
        let found = find_files(dir.to_str().unwrap(), 4);
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("subs.opml"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
