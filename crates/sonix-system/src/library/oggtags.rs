//! `oggtags.c`: the comment header of an Ogg Vorbis or Opus file, read
//! straight from the pages. A comment too long to want (a picture) is
//! skipped with one seek per page, never held.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

const OGG_HEADER_BYTES: usize = 27;
const OGG_HEADER_TYPE_BOS: u8 = 0x02;
const OGG_MAX_BOS_PAGES: usize = 16;
const OGG_MAX_COMMENTS: u32 = 100000;
const OGG_KEY_MAX: usize = 64;

/// A packet being read across pages of one stream.
pub struct Value {
    f: BufReader<File>,
    serial: u32,
    lacing: [u8; 255],
    segments: usize,
    segment: usize,
    in_segment: u32,
    packet_over: bool,
    broken: bool,
    /// Passed over but not yet seeked past.
    skip: i64,
    /// Of the value handed to `large`, still unread.
    left: u32,
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Value {
    fn skip_flush(&mut self) -> bool {
        if self.skip != 0 && self.f.seek_relative(self.skip).is_err() {
            return false;
        }
        self.skip = 0;
        true
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> bool {
        self.f.read_exact(buf).is_ok()
    }

    /// The next page of the stream, others multiplexed with it skipped.
    fn page_next(&mut self) -> bool {
        if !self.skip_flush() {
            return false;
        }
        loop {
            let mut h = [0u8; OGG_HEADER_BYTES];
            if !self.read_exact(&mut h) || &h[..4] != b"OggS" {
                return false;
            }
            let segments = h[26] as usize;
            let mut lacing = [0u8; 255];
            if !self.read_exact(&mut lacing[..segments]) {
                return false;
            }
            if le32(&h[14..]) == self.serial {
                self.lacing = lacing;
                self.segments = segments;
                self.segment = 0;
                self.in_segment = if segments > 0 { lacing[0] as u32 } else { 0 };
                return true;
            }
            let data: i64 = lacing[..segments].iter().map(|&l| l as i64).sum();
            if self.f.seek_relative(data).is_err() {
                return false;
            }
        }
    }

    /// Reads (or with None skips) up to `n` bytes of the packet.
    fn packet_read(&mut self, mut buf: Option<&mut [u8]>, n: usize) -> usize {
        let mut done = 0;
        while done < n && !self.broken {
            if self.in_segment == 0 {
                if self.packet_over {
                    break;
                }
                // A short segment ends the packet.
                if self.segment < self.segments && self.lacing[self.segment] < 255 {
                    self.packet_over = true;
                    break;
                }
                self.segment += 1;
                if self.segment >= self.segments {
                    if !self.page_next() {
                        self.broken = true;
                        break;
                    }
                } else {
                    self.in_segment = self.lacing[self.segment] as u32;
                }
                continue;
            }
            let take = (n - done).min(self.in_segment as usize);
            match buf.as_deref_mut() {
                Some(b) => {
                    if !self.skip_flush() || self.f.read_exact(&mut b[done..done + take]).is_err() {
                        self.broken = true;
                        break;
                    }
                }
                None => self.skip += take as i64,
            }
            self.in_segment -= take as u32;
            done += take;
        }
        done
    }

    /// Up to `buf.len()` more bytes of the value handed to `large`.
    pub fn read(&mut self, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.left as usize);
        let got = self.packet_read(Some(&mut buf[..n]), n);
        self.left -= got as u32;
        got
    }

    pub fn left(&self) -> u32 {
        self.left
    }

    fn read_le32(&mut self) -> Option<u32> {
        let mut b = [0u8; 4];
        (self.packet_read(Some(&mut b), 4) == 4).then(|| le32(&b))
    }

    /// The first Vorbis or Opus stream's first page; true for Opus.
    fn stream_find(&mut self) -> Option<bool> {
        for _ in 0..OGG_MAX_BOS_PAGES {
            let mut h = [0u8; OGG_HEADER_BYTES];
            if !self.read_exact(&mut h) || &h[..4] != b"OggS" || h[5] & OGG_HEADER_TYPE_BOS == 0 {
                return None;
            }
            let segments = h[26] as usize;
            let mut lacing = [0u8; 255];
            if !self.read_exact(&mut lacing[..segments]) {
                return None;
            }
            let data: usize = lacing[..segments].iter().map(|&l| l as usize).sum();
            let peek = data.min(8);
            let mut id = [0u8; 8];
            if !self.read_exact(&mut id[..peek]) || self.f.seek_relative((data - peek) as i64).is_err() {
                return None;
            }
            let opus = peek == 8 && &id == b"OpusHead";
            let vorbis = peek >= 7 && &id[..7] == b"\x01vorbis";
            if opus || vorbis {
                self.serial = le32(&h[14..]);
                return Some(opus);
            }
        }
        None
    }
}

/// ID3v2 tags an MP3 tagger may have put in front of the first page.
pub fn skip_id3(f: &mut (impl Read + Seek)) {
    for _ in 0..4 {
        let Ok(at) = f.stream_position() else { return };
        let mut h = [0u8; 10];
        if f.read_exact(&mut h).is_err() || &h[..3] != b"ID3" {
            let _ = f.seek(SeekFrom::Start(at));
            return;
        }
        let size = ((h[6] as u64 & 0x7F) << 21) | ((h[7] as u64 & 0x7F) << 14) | ((h[8] as u64 & 0x7F) << 7) | (h[9] as u64 & 0x7F);
        let footer = if h[3] >= 4 && h[5] & 0x10 != 0 { 10 } else { 0 };
        if f.seek(SeekFrom::Current((size + footer) as i64)).is_err() {
            return;
        }
    }
}

/// METADATA_BLOCK_PICTURE or the older COVERART.
pub fn key_is_picture(key: &[u8]) -> bool {
    key.eq_ignore_ascii_case(b"METADATA_BLOCK_PICTURE") || key.eq_ignore_ascii_case(b"COVERART")
}

/// Walks the comments of the first Vorbis or Opus stream. One of at most
/// `max_text` bytes goes to `small` whole; a longer one to `large` with its
/// key and value length, readable through the Value. Either returns false to
/// stop. False when the file has no such stream.
pub fn walk(path: &str, max_text: usize, mut small: Option<&mut dyn FnMut(&[u8]) -> bool>, mut large: Option<&mut dyn FnMut(&[u8], u32, &mut Value) -> bool>) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let mut f = BufReader::new(file);
    skip_id3(&mut f);
    let mut r = Value { f, serial: 0, lacing: [0; 255], segments: 0, segment: 0, in_segment: 0, packet_over: false, broken: false, skip: 0, left: 0 };
    let Some(opus) = r.stream_find() else { return false };
    if !r.page_next() {
        return false;
    }
    let magic: &[u8] = if opus { b"OpusTags" } else { b"\x03vorbis" };
    let mut got = [0u8; 8];
    if r.packet_read(Some(&mut got[..magic.len()]), magic.len()) != magic.len() || &got[..magic.len()] != magic {
        return false;
    }
    let Some(vendor) = r.read_le32() else { return false };
    if r.packet_read(None, vendor as usize) != vendor as usize {
        return false;
    }
    let Some(count) = r.read_le32().filter(|&c| c <= OGG_MAX_COMMENTS) else { return false };
    for _ in 0..count {
        let Some(len) = r.read_le32() else { break };
        if len as usize <= max_text {
            let mut text = vec![0u8; len as usize];
            let whole = r.packet_read(Some(&mut text), len as usize) == len as usize;
            if !whole || !small.as_mut().is_none_or(|f| f(&text)) {
                break;
            }
            continue;
        }
        // A long one: the key a byte at a time up to '='.
        let mut key = Vec::new();
        let mut read = 0u32;
        let mut has_key = false;
        while read < len && key.len() < OGG_KEY_MAX {
            let mut c = [0u8; 1];
            if r.packet_read(Some(&mut c), 1) != 1 {
                break;
            }
            read += 1;
            if c[0] == b'=' {
                has_key = true;
                break;
            }
            key.push(c[0]);
        }
        r.left = len - read;
        if has_key {
            if let Some(f) = large.as_mut() {
                let left = r.left;
                if !f(&key, left, &mut r) {
                    break;
                }
            }
        }
        let left = r.left as usize;
        if r.packet_read(None, left) != left {
            break;
        }
        r.left = 0;
    }
    true
}

/// Builds a minimal Ogg Vorbis comment stream, for tests.
#[cfg(test)]
pub fn build_vorbis(comments: &[&[u8]]) -> Vec<u8> {
    fn page(serial: u32, seq: u32, bos: bool, data: &[u8], out: &mut Vec<u8>) {
        let mut lacing = Vec::new();
        let mut n = data.len();
        loop {
            if n >= 255 {
                lacing.push(255u8);
                n -= 255;
            } else {
                lacing.push(n as u8);
                break;
            }
        }
        out.extend_from_slice(b"OggS");
        out.push(0);
        out.push(if bos { 2 } else { 0 });
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        out.extend_from_slice(data);
    }
    let mut out = Vec::new();
    page(7, 0, true, b"\x01vorbis\0\0\0\0\x02", &mut out);
    let mut c = b"\x03vorbis".to_vec();
    c.extend_from_slice(&3u32.to_le_bytes());
    c.extend_from_slice(b"ven");
    c.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for x in comments {
        c.extend_from_slice(&(x.len() as u32).to_le_bytes());
        c.extend_from_slice(x);
    }
    page(7, 1, false, &c, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_small_and_large() {
        let path = std::env::temp_dir().join(format!("sonix-ogg-{}.ogg", std::process::id()));
        let big = [b"METADATA_BLOCK_PICTURE=".to_vec(), vec![b'x'; 600]].concat();
        let mut data = b"ID3\x03\0\0\0\0\0\x02ab".to_vec();
        data.extend(build_vorbis(&[b"TITLE=Hi", &big, b"ARTIST=Me"]));
        std::fs::write(&path, data).unwrap();
        let mut seen = Vec::new();
        let mut lens = Vec::new();
        let mut small = |c: &[u8]| {
            seen.push(String::from_utf8_lossy(c).into_owned());
            true
        };
        let mut large = |k: &[u8], len: u32, v: &mut Value| {
            assert!(key_is_picture(k));
            let mut b = [0u8; 10];
            lens.push((len, v.read(&mut b), v.left()));
            true
        };
        assert!(walk(&path.to_string_lossy(), 100, Some(&mut small), Some(&mut large)));
        assert_eq!(seen, vec!["TITLE=Hi", "ARTIST=Me"]);
        assert_eq!(lens, vec![(600, 10, 590)]);
        let _ = std::fs::remove_file(path);
    }
}
