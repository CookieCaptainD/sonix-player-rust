//! `src/system/library/mp4flac.c`: FLAC out of fragmented MP4 (Tidal's DASH
//! hi-res). The init segment's `dfLa` becomes "fLaC" + metadata blocks, each
//! media segment's `mdat` the frames; anything not FLAC is concatenated as is.
//! Every length comes off the network: compared as u64, every step advances,
//! the descent has a floor.

use std::io::Write;

const MAX_DEPTH: u32 = 16;
/// 4 version+flags, 4 entry count.
const STSD_HEADER: usize = 8;
/// The fixed fields of an AudioSampleEntry.
const AUDIO_ENTRY_HEADER: usize = 28;

fn be32(p: &[u8]) -> u64 {
    u32::from_be_bytes([p[0], p[1], p[2], p[3]]) as u64
}

/// The boxes of a buffer: (name, body). Stops at anything impossible.
struct Walk<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Walk<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.data.get(self.at..)?;
        if rest.len() < 8 {
            return None;
        }
        let avail = rest.len() as u64;
        let mut len = be32(rest);
        let mut header = 8u64;
        if len == 0 {
            len = avail; // to the end
        } else if len == 1 {
            if avail < 16 {
                return None;
            }
            len = (be32(&rest[8..]) << 32) | be32(&rest[12..]);
            header = 16;
        }
        if len < header || len > avail {
            return None;
        }
        self.at += len as usize;
        Some((&rest[4..8], &rest[header as usize..len as usize]))
    }
}

fn walk(data: &[u8]) -> Walk<'_> {
    Walk { data, at: 0 }
}

/// Only what lies between `moov` and `dfLa`.
fn is_container(name: &[u8]) -> bool {
    [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"moof", b"traf", b"edts", b"mvex"].iter().any(|c| name == *c)
}

fn find_in_stsd<'a>(data: &'a [u8], name: &[u8; 4], depth: u32) -> Option<&'a [u8]> {
    if data.len() <= STSD_HEADER {
        return None;
    }
    walk(&data[STSD_HEADER..]).find_map(|(_, body)| {
        (body.len() > AUDIO_ENTRY_HEADER).then(|| find_box(&body[AUDIO_ENTRY_HEADER..], name, depth + 1)).flatten()
    })
}

/// Box `name` among the children, descending into containers.
fn find_box<'a>(data: &'a [u8], name: &[u8; 4], depth: u32) -> Option<&'a [u8]> {
    if depth > MAX_DEPTH {
        return None;
    }
    for (box_name, body) in walk(data) {
        if box_name == name {
            return Some(body);
        }
        let found = if box_name == b"stsd" {
            find_in_stsd(body, name, depth + 1)
        } else if is_container(box_name) {
            find_box(body, name, depth + 1)
        } else {
            None
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// "flac" in any casing the manifest uses, else "m4a".
pub fn extension_for(codecs: &str) -> &'static str {
    let head = codecs.get(..4).unwrap_or("");
    if matches!(head, "flac" | "fLaC" | "FLAC") {
        "flac"
    } else {
        "m4a"
    }
}

pub struct Mp4Flac<W: Write> {
    out: W,
    /// Unwrapping FLAC; false: concatenating.
    unwrap: bool,
    /// Bytes written: the file that grows.
    pub written: i64,
    /// How many were header only: equal at the end means no audio came.
    pub header_bytes: i64,
}

impl<W: Write> Mp4Flac<W> {
    fn write_all(&mut self, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        if self.out.write_all(data).is_err() {
            crate::log_err!("mp4flac: write failed (card full?)");
            return false;
        }
        self.written += data.len() as i64;
        true
    }

    /// From the init segment in memory; the file then holds its header.
    pub fn begin(out: W, codecs: &str, init: &[u8]) -> Option<Self> {
        let mut m = Mp4Flac { out, unwrap: extension_for(codecs) == "flac", written: 0, header_bytes: 0 };
        if !m.unwrap {
            if !m.write_all(init) {
                return None;
            }
            m.header_bytes = m.written;
            return Some(m);
        }
        // version/flags, block header, the 34 bytes of STREAMINFO.
        let Some(dfla) = find_box(init, b"dfLa", 0).filter(|d| d.len() >= 4 + 4 + 34) else {
            crate::log_err!("mp4flac: the header segment does not carry the STREAMINFO");
            return None;
        };
        let blocks = &dfla[4..];
        if !m.write_all(b"fLaC") {
            return None;
        }
        // The last-metadata-block bit, set when STREAMINFO is all there is.
        let mut first = blocks[0];
        let first_len = 4 + (((blocks[1] as usize) << 16) | ((blocks[2] as usize) << 8) | blocks[3] as usize);
        if first_len >= blocks.len() {
            first |= 0x80;
        }
        if !m.write_all(&[first]) || !m.write_all(&blocks[1..]) {
            return None;
        }
        m.header_bytes = m.written;
        Some(m)
    }

    /// One media segment: its `mdat`s in order, or all of it.
    pub fn segment(&mut self, data: &[u8]) -> bool {
        if !self.unwrap {
            return self.write_all(data);
        }
        let mdats: Vec<&[u8]> = walk(data).filter(|(n, _)| *n == b"mdat").map(|(_, b)| b).collect();
        mdats.into_iter().all(|b| self.write_all(b))
    }

    pub fn into_inner(self) -> W {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(name);
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn unwraps_flac() {
        let mut dfla_body = vec![0, 0, 0, 0]; // version/flags
        dfla_body.extend_from_slice(&[0x00, 0, 0, 34]); // STREAMINFO header, last bit unset
        dfla_body.extend_from_slice(&[7u8; 34]);
        let entry = {
            let mut e = vec![0u8; AUDIO_ENTRY_HEADER];
            e.extend(bx(b"dfLa", &dfla_body));
            bx(b"fLaC", &e)
        };
        let mut stsd = vec![0u8; STSD_HEADER];
        stsd.extend(entry);
        let init = bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd))))));
        let mut m = Mp4Flac::begin(Vec::new(), "flac", &init).unwrap();
        assert_eq!(m.header_bytes, 4 + 38);
        let mut seg = bx(b"moof", &[1, 2]);
        seg.extend(bx(b"mdat", b"AB"));
        seg.extend(bx(b"mdat", b"C"));
        assert!(m.segment(&seg));
        let out = m.into_inner();
        assert_eq!(&out[..4], b"fLaC");
        assert_eq!(out[4], 0x80); // the last-block bit set
        assert_eq!(&out[out.len() - 3..], b"ABC");
    }

    #[test]
    fn hostile_lengths_stop() {
        // A box claiming 2^32+ bytes, and a zero-length one at the end.
        let mut data = vec![0, 0, 0, 1];
        data.extend_from_slice(b"moov");
        data.extend_from_slice(&u64::MAX.to_be_bytes());
        assert_eq!(walk(&data).count(), 0);
        assert!(Mp4Flac::begin(Vec::new(), "flac", &data).is_none());
        let m = Mp4Flac::begin(Vec::new(), "mp4a.40.2", b"init").unwrap();
        assert_eq!((m.header_bytes, extension_for("mp4a.40.2")), (4, "m4a"));
    }
}
