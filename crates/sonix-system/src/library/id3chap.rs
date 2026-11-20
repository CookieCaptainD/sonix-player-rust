//! `id3chap.c`: the CHAP frames of an MP3's ID3v2 tag, and their TIT2
//! titles; not a general ID3 parser. Every length is a claim: one bigger
//! than what is left ends the parse.

use std::io::Read;

/// A tag bigger than this is not a tag.
const MAX_TAG: u32 = 4 * 1024 * 1024;
const MAX_CHAPTERS: usize = 1024;
pub const TITLE_MAX: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub start: f64,
    pub title: String,
}

fn be32(p: &[u8]) -> u32 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]])
}

fn syncsafe32(p: &[u8]) -> u32 {
    ((p[0] as u32 & 0x7F) << 21) | ((p[1] as u32 & 0x7F) << 14) | ((p[2] as u32 & 0x7F) << 7) | (p[3] as u32 & 0x7F)
}

/// An encoding byte, then the text. UTF-16 is read as its low bytes, '?'
/// above U+00FF -- as the C does; Latin-1 bytes above 0x7F become their
/// code points.
pub fn read_text(data: &[u8]) -> String {
    let Some((&enc, mut text)) = data.split_first() else { return String::new() };
    let mut out = String::new();
    if enc == 1 || enc == 2 {
        let little = enc == 1 && text.len() >= 2 && text[0] == 0xFF && text[1] == 0xFE;
        if enc == 1 && text.len() >= 2 {
            text = &text[2..];
        }
        for pair in text.chunks_exact(2) {
            if out.len() + 1 >= TITLE_MAX {
                break;
            }
            let (c, hi) = if little { (pair[0], pair[1]) } else { (pair[1], pair[0]) };
            if c == 0 && hi == 0 {
                break;
            }
            out.push(if hi != 0 { '?' } else { c as char });
        }
    } else {
        let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
        let raw = &text[..end];
        // UTF-8 (encoding 3) as it is, ISO-8859-1 byte by byte.
        out = match std::str::from_utf8(raw) {
            Ok(s) if enc == 3 || raw.is_ascii() => s.to_string(),
            _ => raw.iter().map(|&b| b as char).collect(),
        };
        while out.len() >= TITLE_MAX {
            out.pop();
        }
    }
    out.trim_end_matches([' ', '\r', '\n']).to_string()
}

/// The TIT2 inside a CHAP payload, after the fixed part.
fn chapter_title(payload: &[u8], syncsafe: bool) -> String {
    let mut at = payload.iter().position(|&b| b == 0).map_or(payload.len(), |p| p) + 1;
    if at + 16 > payload.len() {
        return String::new();
    }
    at += 16;
    while at + 10 <= payload.len() {
        let frame = &payload[at..];
        let size = if syncsafe { syncsafe32(&frame[4..]) } else { be32(&frame[4..]) } as usize;
        at += 10;
        if size == 0 || size > payload.len() - at {
            return String::new();
        }
        if &frame[..4] == b"TIT2" {
            return read_text(&payload[at..at + size]);
        }
        at += size;
    }
    String::new()
}

/// The chapters of a tag already in memory (header included); stops at the
/// first when `only_ask`.
pub fn parse(data: &[u8], only_ask: bool) -> Vec<Chapter> {
    let mut out = Vec::new();
    if data.len() < 10 || &data[..3] != b"ID3" {
        return out;
    }
    let version = data[3];
    let size = syncsafe32(&data[6..]);
    if size == 0 || size > MAX_TAG {
        return out;
    }
    let tag = &data[10..(10 + size as usize).min(data.len())];
    if tag.is_empty() {
        return out;
    }
    let mut at = 0usize;
    if data[5] & 0x40 != 0 {
        if tag.len() < 4 {
            return out;
        }
        let ext = if version >= 4 { syncsafe32(tag) as usize } else { be32(tag) as usize + 4 };
        if ext >= tag.len() {
            return out;
        }
        at = ext;
    }
    let syncsafe = version >= 4;
    while at + 10 <= tag.len() && out.len() < MAX_CHAPTERS {
        let frame = &tag[at..];
        if frame[0] == 0 {
            break; // padding
        }
        let size = if syncsafe { syncsafe32(&frame[4..]) } else { be32(&frame[4..]) } as usize;
        at += 10;
        if size == 0 || size > tag.len() - at {
            break;
        }
        if &frame[..4] == b"CHAP" {
            let payload = &tag[at..at + size];
            let p = payload.iter().position(|&b| b == 0).map_or(payload.len(), |p| p) + 1;
            if p + 16 <= size {
                out.push(Chapter { start: be32(&payload[p..]) as f64 / 1000.0, title: chapter_title(payload, syncsafe) });
                if only_ask {
                    break;
                }
            }
        }
        at += size;
    }
    out
}

fn read_tag(path: &str) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = [0u8; 10];
    f.read_exact(&mut h).ok()?;
    if &h[..3] != b"ID3" {
        return None;
    }
    let size = syncsafe32(&h[6..]);
    if size == 0 || size > MAX_TAG {
        return None;
    }
    let mut data = h.to_vec();
    // A truncated file is read as far as it goes.
    f.take(size as u64).read_to_end(&mut data).ok()?;
    Some(data)
}

/// The chapters, in the order the file lists them.
pub fn read(path: &str) -> Vec<Chapter> {
    read_tag(path).map_or_else(Vec::new, |d| parse(&d, false))
}

pub fn present(path: &str) -> bool {
    read_tag(path).is_some_and(|d| !parse(&d, true).is_empty())
}

#[cfg(test)]
pub fn build_tag(version: u8, frames: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let enc = |n: u32| -> [u8; 4] {
        if version >= 4 {
            [(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]
        } else {
            n.to_be_bytes()
        }
    };
    let mut body = Vec::new();
    for (id, p) in frames {
        body.extend_from_slice(*id);
        body.extend_from_slice(&enc(p.len() as u32));
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(p);
    }
    let n = body.len() as u32;
    let mut out = vec![b'I', b'D', b'3', version, 0, 0];
    out.extend_from_slice(&[(n >> 21) as u8 & 0x7F, (n >> 14) as u8 & 0x7F, (n >> 7) as u8 & 0x7F, n as u8 & 0x7F]);
    out.extend(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chap(start_ms: u32, title: &[u8]) -> Vec<u8> {
        let mut p = b"ch\0".to_vec();
        p.extend_from_slice(&start_ms.to_be_bytes());
        p.extend_from_slice(&[0; 12]);
        let mut tit = vec![0u8];
        tit.extend_from_slice(title);
        p.extend_from_slice(b"TIT2");
        p.extend_from_slice(&(tit.len() as u32).to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend(tit);
        p
    }

    #[test]
    fn chapters_v3() {
        let tag = build_tag(3, &[(b"TIT2", b"\0Book".to_vec()), (b"CHAP", chap(0, b"One ")), (b"CHAP", chap(61500, b"Two"))]);
        assert_eq!(parse(&tag, false), vec![Chapter { start: 0.0, title: "One".into() }, Chapter { start: 61.5, title: "Two".into() }]);
        assert_eq!(parse(&tag, true).len(), 1);
        assert_eq!(read_text(b"\x01\xff\xfeA\0\x01\x01"), "A?");
        assert_eq!(read_text(b"\x00caf\xe9"), "café");
    }
}
