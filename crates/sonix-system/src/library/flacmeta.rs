//! FLAC metadata blocks and Vorbis comment bodies, read in Rust. The C went
//! through dr_flac's metadata callback for these; the block layout is four
//! bytes of header (last flag, type, 24-bit length) after "fLaC", which is
//! simpler to walk here than to bridge.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};

pub const BLOCK_STREAMINFO: u8 = 0;
pub const BLOCK_VORBIS_COMMENT: u8 = 4;
pub const BLOCK_PICTURE: u8 = 6;

/// Calls `f(type, body)` for each metadata block until it returns false;
/// blocks whose type `want` rejects are seeked over unread. Bodies over
/// `max` bytes are skipped too. False when the file is not FLAC.
pub fn walk_blocks(path: &str, max: u32, want: impl Fn(u8) -> bool, mut f: impl FnMut(u8, &[u8]) -> bool) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let mut r = BufReader::new(file);
    super::oggtags::skip_id3(&mut r);
    let mut magic = [0u8; 4];
    if r.read_exact(&mut magic).is_err() || &magic != b"fLaC" {
        return false;
    }
    loop {
        let mut h = [0u8; 4];
        if r.read_exact(&mut h).is_err() {
            return true;
        }
        let last = h[0] & 0x80 != 0;
        let ty = h[0] & 0x7F;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]);
        if want(ty) && len <= max {
            let mut body = vec![0u8; len as usize];
            if r.read_exact(&mut body).is_err() {
                return true;
            }
            if !f(ty, &body) {
                return true;
            }
        } else if r.seek(SeekFrom::Current(len as i64)).is_err() {
            return true;
        }
        if last {
            return true;
        }
    }
}

/// The comments of a Vorbis comment body (vendor, count, length-prefixed
/// "KEY=value" entries, little-endian), as byte slices.
pub fn vorbis_comments(body: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let rd = |at: usize| body.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let Some(vendor) = rd(0) else { return out };
    let mut at = 4 + vendor;
    let Some(count) = rd(at) else { return out };
    at += 4;
    for _ in 0..count {
        let Some(len) = rd(at) else { break };
        at += 4;
        let Some(c) = body.get(at..at + len) else { break };
        out.push(c);
        at += len;
    }
    out
}

/// The Vorbis comments of a FLAC file; empty when it has none.
pub fn flac_comments(path: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    walk_blocks(path, 16 * 1024 * 1024, |t| t == BLOCK_VORBIS_COMMENT, |_, body| {
        out.extend(vorbis_comments(body).into_iter().map(<[u8]>::to_vec));
        false
    });
    out
}

/// Builds a FLAC header with the given blocks, for tests.
#[cfg(test)]
pub fn build(blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = b"fLaC".to_vec();
    for (i, (t, b)) in blocks.iter().enumerate() {
        let last = if i + 1 == blocks.len() { 0x80 } else { 0 };
        out.push(last | t);
        out.extend_from_slice(&(b.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(b);
    }
    out
}

#[cfg(test)]
pub fn comment_body(comments: &[&[u8]]) -> Vec<u8> {
    let mut b = 0u32.to_le_bytes().to_vec();
    b.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        b.extend_from_slice(&(c.len() as u32).to_le_bytes());
        b.extend_from_slice(c);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_from_a_flac_header() {
        let path = std::env::temp_dir().join(format!("sonix-flac-{}.flac", std::process::id()));
        std::fs::write(&path, build(&[(BLOCK_STREAMINFO, vec![0; 34]), (BLOCK_VORBIS_COMMENT, comment_body(&[b"TITLE=A", b"ARTIST=B"]))])).unwrap();
        let c = flac_comments(&path.to_string_lossy());
        assert_eq!(c, vec![b"TITLE=A".to_vec(), b"ARTIST=B".to_vec()]);
        let _ = std::fs::remove_file(path);
    }
}
