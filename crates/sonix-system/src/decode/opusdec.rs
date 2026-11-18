//! `src/system/decode/opusdec.c`: Opus in Ogg (.opus), through the static
//! libogg + libopus + opusfile in sonix-ffi. The device's libopus.so is the
//! bare codec with no Ogg demuxer, so it is not used.
//!
//! Opus always decodes at 48 kHz; it is lossy, so the source counts as 16 bit.

use sonix_ffi::opus as op;
use std::ffi::{c_int, c_void, CString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// A gap in the stream (OP_HOLE) is retried, but a broken file returning gaps
/// forever would hang the player, so they are counted.
const MAX_HOLES: u32 = 64;

// ---------------------------------------------------------------------------
// Opening without the comments
//
// opusfile reads the whole comment header at open and keeps it while the file
// is open. A cover in an Opus file is a base64 comment, so a ten-megabyte
// picture costs about twice its encoded size, on a player with tens of
// megabytes in all, read off the card before the first sample. Playback needs
// nothing from the comments (tags, covers, chapters come from oggtags; the gain
// is the header's).
//
// So when the comment header is large, opusfile gets the file with that header
// swapped for an empty one:
//
//     [OpusHead page] [OpusTags page, no comments] [the file from the first
//                                                   page after the comments]
//
// The OpusHead page is renumbered so that the empty comment page carries the
// sequence number of the last original comment page: the audio pages follow
// without a gap. Only the plainest layout is handled -- one Opus stream
// starting the file, its comment pages next -- and anything else opens the
// usual way.
// ---------------------------------------------------------------------------

/// Comment headers smaller than this open the usual way.
const SLIM_MIN_TAG_BYTES: u64 = 256 * 1024;

/// Ogg's CRC-32 of a page, its checksum field taken as zero: polynomial
/// 0x04c11db7, no reflection, no final inversion. Bit by bit: it only ever
/// runs over a few hundred bytes.
fn ogg_page_crc(page: &[u8]) -> u32 {
    let mut crc = 0u32;
    for (i, &b) in page.iter().enumerate() {
        let byte = if (22..26).contains(&i) { 0 } else { b as u32 };
        crc ^= byte << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04c1_1db7 } else { crc << 1 };
        }
    }
    crc
}

fn ogg_page_seal(page: &mut [u8]) {
    let crc = ogg_page_crc(page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}

/// The page header at `offset`: its bytes (27 + lacing values) and the body
/// length after it.
fn page_header_at(f: &mut File, offset: u64) -> Option<(Vec<u8>, u64)> {
    let mut hdr = vec![0u8; 27];
    f.seek(SeekFrom::Start(offset)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    if &hdr[..4] != b"OggS" || hdr[4] != 0 {
        return None;
    }
    let segments = hdr[26] as usize;
    hdr.resize(27 + segments, 0);
    f.read_exact(&mut hdr[27..]).ok()?;
    let body = hdr[27..].iter().map(|&s| s as u64).sum();
    Some((hdr, body))
}

/// The substitute stream opusfile reads.
struct Slim {
    file: File,
    head: Vec<u8>,  // the two pages built here
    skip: u64,      // where the file continues after the comment pages
    tag_bytes: u64, // the comment header left on the card
    file_size: u64,
    pos: u64,              // position in the stream opusfile sees
    file_pos: Option<u64>, // where the file is, None when not known
}

impl Slim {
    /// Works out the stream for the file. `None` -- and it opens the usual
    /// way -- when it is laid out any other way, or its comments are small.
    fn plan(mut file: File) -> Option<Slim> {
        // The OpusHead page: first of its stream, one packet ending on it.
        let (hdr, body) = page_header_at(&mut file, 0)?;
        if hdr[5] & 0x02 == 0 || hdr[5] & 0x01 != 0 || hdr[26] != 1 || hdr[27] == 255 || !(19..=255).contains(&body) {
            return None;
        }
        let mut head = hdr.clone();
        head.resize(hdr.len() + body as usize, 0);
        file.read_exact(&mut head[hdr.len()..]).ok()?;
        if &head[hdr.len()..hdr.len() + 8] != b"OpusHead" {
            return None;
        }
        // Checked because it is sealed again: a damaged OpusHead (its channel
        // count, its gain) must not come out of here looking sound.
        if ogg_page_crc(&head) != le32(&head[22..]) {
            return None;
        }
        let serial = le32(&hdr[14..]);
        let head_seq = le32(&hdr[18..]);

        // The comment pages: same stream, the first starting the packet, the
        // last ending it with its final segment.
        let mut offset = head.len() as u64;
        let mut tag_bytes = 0u64;
        let mut last_seq = head_seq;
        let mut first = true;
        loop {
            let (hdr, body) = page_header_at(&mut file, offset)?;
            if le32(&hdr[14..]) != serial || hdr[5] & 0x06 != 0 || le32(&hdr[18..]) != last_seq.wrapping_add(1) {
                return None;
            }
            if first {
                let mut magic = [0u8; 8];
                if hdr[5] & 0x01 != 0 || hdr[26] == 0 || file.read_exact(&mut magic).is_err() || &magic != b"OpusTags" {
                    return None;
                }
                first = false;
            } else if hdr[5] & 0x01 == 0 {
                return None; // a new packet before the comment header ended
            }
            last_seq = le32(&hdr[18..]);
            tag_bytes += body;
            offset += hdr.len() as u64 + body;
            let lacing = &hdr[27..];
            if let Some(ends) = lacing.iter().position(|&s| s < 255) {
                if ends != lacing.len() - 1 {
                    return None; // more on the page after the comments
                }
                break;
            }
        }
        if tag_bytes < SLIM_MIN_TAG_BYTES || last_seq == 0 {
            return None;
        }
        let file_size = file.seek(SeekFrom::End(0)).ok()?;
        if file_size < offset {
            return None;
        }

        // The OpusHead page as it was, numbered one before the empty comment page.
        head[18..22].copy_from_slice(&(last_seq - 1).to_le_bytes());
        ogg_page_seal(&mut head);

        // The comment page: a vendor string and a comment count, both empty.
        let mut tags = vec![0u8; 27 + 1 + 16];
        tags[..4].copy_from_slice(b"OggS");
        tags[14..18].copy_from_slice(&serial.to_le_bytes());
        tags[18..22].copy_from_slice(&last_seq.to_le_bytes());
        tags[26] = 1;
        tags[27] = 16;
        tags[28..36].copy_from_slice(b"OpusTags");
        ogg_page_seal(&mut tags);
        head.extend_from_slice(&tags);

        Some(Slim { file, head, skip: offset, tag_bytes, file_size, pos: 0, file_pos: None })
    }

    fn read(&mut self, out: &mut [u8]) -> Option<usize> {
        let head_len = self.head.len() as u64;
        if self.pos < head_len {
            let n = ((head_len - self.pos) as usize).min(out.len());
            out[..n].copy_from_slice(&self.head[self.pos as usize..self.pos as usize + n]);
            self.pos += n as u64;
            return Some(n);
        }
        let at = self.pos - head_len + self.skip;
        if self.file_pos != Some(at) {
            if self.file.seek(SeekFrom::Start(at)).is_err() {
                self.file_pos = None;
                return None;
            }
            self.file_pos = Some(at);
        }
        match self.file.read(out) {
            Ok(n) => {
                self.pos += n as u64;
                self.file_pos = Some(at + n as u64);
                Some(n)
            }
            Err(_) => {
                self.file_pos = None;
                None
            }
        }
    }

    fn seek(&mut self, offset: i64, whence: c_int) -> bool {
        let base = match whence {
            0 => 0,
            1 => self.pos as i64,
            2 => (self.head.len() as u64 + (self.file_size - self.skip)) as i64,
            _ => return false,
        };
        if offset < -base {
            return false;
        }
        self.pos = (base + offset) as u64;
        true
    }
}

unsafe extern "C" fn slim_read(stream: *mut c_void, ptr: *mut u8, nbytes: c_int) -> c_int {
    if nbytes <= 0 {
        return 0;
    }
    let src = &mut *(stream as *mut Slim);
    match src.read(std::slice::from_raw_parts_mut(ptr, nbytes as usize)) {
        Some(n) => n as c_int,
        None => -1,
    }
}

unsafe extern "C" fn slim_seek(stream: *mut c_void, offset: i64, whence: c_int) -> c_int {
    if (*(stream as *mut Slim)).seek(offset, whence) {
        0
    } else {
        -1
    }
}

unsafe extern "C" fn slim_tell(stream: *mut c_void) -> i64 {
    (*(stream as *mut Slim)).pos as i64
}

unsafe extern "C" fn slim_close(stream: *mut c_void) -> c_int {
    drop(Box::from_raw(stream as *mut Slim));
    0
}

static SLIM_CALLBACKS: op::OpusFileCallbacks = op::OpusFileCallbacks {
    read: Some(slim_read),
    seek: Some(slim_seek),
    tell: Some(slim_tell),
    close: Some(slim_close),
};

/// opusfile on `path` without its comments, or `None` when the file is not
/// one the substitute stream is built for. The plan and the stream use the
/// same open file.
fn slim_open(path: &str, err: &mut c_int) -> Option<*mut op::OggOpusFile> {
    let slim = Slim::plan(File::open(path).ok()?)?;
    let tag_bytes = slim.tag_bytes;
    let raw = Box::into_raw(Box::new(slim)) as *mut c_void;
    let of = unsafe { op::op_open_callbacks(raw, &SLIM_CALLBACKS, std::ptr::null(), 0, err) };
    if of.is_null() {
        // On failure opusfile leaves the stream to the caller.
        unsafe { slim_close(raw) };
        return None;
    }
    crate::log_info!("opus: {path} opened without its {tag_bytes} bytes of comments");
    Some(of)
}

pub struct OpusDec {
    of: *mut op::OggOpusFile,
    channels: u32,
    force_stereo: bool, // more than two channels: opusfile's stereo downmix
    frames: u64,
}

unsafe impl Send for OpusDec {}

impl OpusDec {
    /// `None` when the file does not open or is not valid Opus; the reason
    /// goes to the log.
    pub fn open(path: &str) -> Option<OpusDec> {
        let mut err: c_int = 0;
        let of = match slim_open(path, &mut err) {
            Some(of) => of,
            None => {
                let c = CString::new(path).ok()?;
                unsafe { op::op_open_file(c.as_ptr(), &mut err) }
            }
        };
        if of.is_null() {
            crate::log_err!("opus: {path} does not open (error {err})");
            return None;
        }
        let ch = unsafe { op::op_channel_count(of, -1) };
        if !(1..=8).contains(&ch) {
            crate::log_err!("opus: {path} has a channel count we do not know how to handle");
            unsafe { op::op_free(of) };
            return None;
        }
        // Above two channels op_read_stereo: the player is built on mono and
        // stereo, and the library's downmix beats a hand-rolled one.
        let force_stereo = ch > 2;
        // -1 on a non-seekable stream: the duration is not known, which the
        // player says with zero.
        let total = unsafe { op::op_pcm_total(of, -1) };
        let o = OpusDec { of, channels: if force_stereo { 2 } else { ch as u32 }, force_stereo, frames: total.max(0) as u64 };
        crate::log_info!(
            "opus: {path} -- 48000 Hz, {} ch{}, {} frame",
            o.channels,
            if force_stereo { " (downmixed from multichannel)" } else { "" },
            o.frames
        );
        Some(o)
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }
    /// Always 48000: the codec, not a choice.
    pub fn sample_rate(&self) -> u32 {
        48000
    }
    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    /// Interleaved 16-bit frames; returns how many were written, 0 at the end.
    ///
    /// opusfile scales the 16-bit path by 32753 instead of 32768 (OP_GAIN) for
    /// headroom, since decoded Opus can exceed full scale between samples:
    /// -0.004 dB, less than the headroom is worth on a lossy codec.
    pub fn read_s16(&mut self, out: &mut [i16]) -> u64 {
        let nch = self.channels as usize;
        let frames = out.len() / nch;
        let (mut done, mut holes) = (0usize, 0u32);
        // op_read produces as many frames as suits it, normally one packet: it
        // is called until the buffer is full. The count it takes is in samples,
        // channels included, and has to fit in an int.
        while done < frames {
            let want = ((frames - done) * nch).min(c_int::MAX as usize) as c_int;
            let dst = out[done * nch..].as_mut_ptr();
            let got = unsafe {
                if self.force_stereo {
                    op::op_read_stereo(self.of, dst, want)
                } else {
                    op::op_read(self.of, dst, want, std::ptr::null_mut())
                }
            };
            if got == op::OP_HOLE {
                holes += 1;
                if holes > MAX_HOLES {
                    crate::log_err!("opus: too many consecutive gaps; stopping here");
                    break;
                }
                continue;
            }
            if got <= 0 {
                break; // 0 = end of stream, negative = a real error
            }
            holes = 0;
            done += got as usize;
        }
        done as u64
    }

    pub fn seek(&mut self, frame: u64) -> bool {
        unsafe { op::op_pcm_seek(self.of, frame as i64) == 0 }
    }
}

impl Drop for OpusDec {
    fn drop(&mut self) {
        unsafe { op::op_free(self.of) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Ogg page of one stream: `lacing` values and the body.
    fn page(flags: u8, serial: u32, seq: u32, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        page_at(flags, 0, serial, seq, lacing, body)
    }

    fn page_at(flags: u8, granule: u64, serial: u32, seq: u32, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        let mut p = b"OggS".to_vec();
        p.push(0);
        p.push(flags);
        p.extend_from_slice(&granule.to_le_bytes());
        p.extend_from_slice(&serial.to_le_bytes());
        p.extend_from_slice(&seq.to_le_bytes());
        p.extend_from_slice(&[0; 4]);
        p.push(lacing.len() as u8);
        p.extend_from_slice(lacing);
        p.extend_from_slice(body);
        ogg_page_seal(&mut p);
        p
    }

    /// OpusHead, a comment header of `tag_len` bytes over as many pages as it
    /// takes, and a trailing page of junk standing in for audio.
    fn opus_file(tag_len: usize) -> Vec<u8> {
        let serial = 0x1234;
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 0x01]); // version 1, 2 ch, pre-skip 312
        head.extend_from_slice(&48000u32.to_le_bytes());
        head.extend_from_slice(&[0, 0, 0]); // gain 0, mapping family 0
        let mut f = page(0x02, serial, 0, &[head.len() as u8], &head);

        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&4u32.to_le_bytes());
        tags.extend_from_slice(b"test");
        tags.extend_from_slice(&1u32.to_le_bytes());
        let comment_len = tag_len - tags.len() - 4;
        tags.extend_from_slice(&(comment_len as u32).to_le_bytes());
        tags.extend(std::iter::repeat(b'x').take(comment_len));
        // 255 segments of 255 per full page; the last page ends the packet.
        let per_page = 255 * 255;
        let mut seq = 1;
        let chunks: Vec<&[u8]> = tags.chunks(per_page).collect();
        for (i, c) in chunks.iter().enumerate() {
            let mut lacing = vec![255u8; c.len() / 255];
            if i == chunks.len() - 1 {
                lacing.push((c.len() % 255) as u8);
            }
            f.extend(page(if i == 0 { 0 } else { 0x01 }, serial, seq, &lacing, c));
            seq += 1;
        }
        // One audio packet: TOC 0xF8 is CELT fullband 20 ms, one frame, 960
        // samples; the last page of the stream.
        f.extend(page_at(0x04, 960, serial, seq, &[3], &[0xF8, 0xFF, 0xFE]));
        f
    }

    fn temp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-opus-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn crc_matches_libogg() {
        // The capture pattern page from the Ogg spec's examples is not at hand;
        // libogg's own check below (op_test_memory) validates the sealing.
        let mut p = page(0x02, 1, 0, &[1], b"x");
        let crc = le32(&p[22..]);
        p[22..26].fill(0xAA);
        assert_eq!(ogg_page_crc(&p), crc);
    }

    #[test]
    fn small_comments_open_the_usual_way() {
        let p = temp("small.opus", &opus_file(1000));
        assert!(Slim::plan(File::open(&p).unwrap()).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn big_comments_are_cut_out() {
        let data = opus_file(300 * 1024);
        let p = temp("big.opus", &data);
        let mut slim = Slim::plan(File::open(&p).unwrap()).unwrap();
        assert!(slim.tag_bytes >= 300 * 1024);


        // The stream: the built pages, then the file from the audio page on.
        let mut all = Vec::new();
        let mut buf = [0u8; 100];
        loop {
            let n = slim.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
        }
        assert_eq!(&all[..slim.head.len()], &slim.head[..]);
        assert_eq!(&all[slim.head.len()..], &data[slim.skip as usize..]);
        // The audio page's sequence number follows the empty comment page's.
        let tags_seq = le32(&slim.head[slim.head.len() - 44 + 18..]);
        assert_eq!(le32(&all[slim.head.len() + 18..]), tags_seq + 1);

        assert!(slim.seek(-3, 2));
        assert_eq!(slim.read(&mut buf), Some(3));
        assert!(!slim.seek(-1, 0));

        // opusfile takes the substitute stream (libogg checks the CRCs and the
        // sequence numbers): 960 samples less the 312 of pre-skip.
        let mut err = 0;
        let of = unsafe { op::op_test_memory(all.as_ptr(), all.len(), &mut err) };
        assert!(!of.is_null(), "op_test_memory error {err}");
        unsafe { op::op_free(of) };
        let o = OpusDec::open(&p).unwrap();
        assert_eq!((o.channels(), o.sample_rate(), o.total_frames()), (2, 48000, 648));
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn junk_does_not_open() {
        let p = temp("junk.opus", b"not an ogg file at all");
        assert!(OpusDec::open(&p).is_none());
        std::fs::remove_file(&p).unwrap();
    }
}
