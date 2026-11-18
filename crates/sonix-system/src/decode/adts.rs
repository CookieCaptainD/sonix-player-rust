//! `decode.c`, raw AAC (ADTS): a .aac is the bare sequence of frames, each
//! behind seven bytes of header giving its length, rate and channels. No table
//! says how long it is or where the second minute starts, so on open the file
//! is walked once, header to header and decoding nothing, to count the frames
//! and bookmark one every ADTS_MARK_STRIDE. A seek is then one jump plus a few
//! frames of run-up.
//!
//! The duration is corrected after the first decoded frame: HE-AAC headers
//! declare the core rate and the decoder returns twice it.

use super::aacdec::AacDec;
use super::format::FileVersion;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;

pub(crate) const HEADER_BYTES: usize = 7;
const MARK_STRIDE: u32 = 32; // a bookmark every so many frames
const MAX_MARKS: usize = 8192; // ~7 hours at 1024 samples: past that, thin out
pub(crate) const SEEK_RUNUP: u32 = 2; // frames of run-up after a seek
const IN_CHUNK: usize = 8192; // fed to the decoder at a time
pub(crate) const PCM_CAPACITY: usize = 2048 * 8; // one HE-AAC frame, eight channels

const RATES: [u32; 16] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0, 0];

/// The frame's total length (header included) when the header is valid.
/// Shorter than its own header or 8 KB and up are the two ways a random byte
/// pretends to be one.
pub(crate) fn frame_length(h: &[u8]) -> Option<usize> {
    if h[0] != 0xFF || h[1] & 0xF0 != 0xF0 {
        return None; // no sync word
    }
    let len = ((h[3] as usize & 0x03) << 11) | (h[4] as usize) << 3 | (h[5] as usize) >> 5;
    (len > HEADER_BYTES && len <= 8192).then_some(len)
}

/// The walk, as kept from one decoder to the next.
#[derive(Clone)]
struct Index {
    first_frame_at: u64,
    frame_total: u32,
    header_rate: u32,
    header_channels: u32,
    marks: Vec<u64>, // offset of frame number i * stride
    stride: u32,
}

/// The walk kept for the last file it was made on: an hour-long .aac behind a
/// CUE sheet is otherwise read again at the start of every track.
static KEPT: Mutex<Option<(FileVersion, Index)>> = Mutex::new(None);

pub(crate) struct Adts {
    f: File,
    pub(crate) aac: AacDec,
    idx: Index,
    input: Vec<u8>,
    in_have: usize,
    in_used: usize,
    pub(crate) pcm: Vec<i16>,
    pub(crate) pcm_frames: usize,
    pub(crate) pcm_read: usize,
    pub(crate) skip_frames: u64,
    pub(crate) sized: bool, // duration already rescaled to the real frame size
}

/// Skips the ID3v2 tag nearly every .aac carries in front.
fn skip_id3(f: &mut File) -> u64 {
    let mut head = [0u8; 10];
    if f.read_exact(&mut head).is_err() || &head[..3] != b"ID3" {
        return 0;
    }
    let size = (head[6] as u64 & 0x7F) << 21 | (head[7] as u64 & 0x7F) << 14 | (head[8] as u64 & 0x7F) << 7 | head[9] as u64 & 0x7F;
    10 + size
}

/// Reads in blocks and steps through memory: one seek per frame on an SD
/// card would be slower than reading the whole file.
fn scan(f: &mut File, first_frame_at: u64) -> Option<Index> {
    f.seek(SeekFrom::Start(first_frame_at)).ok()?;
    let mut idx = Index {
        first_frame_at,
        frame_total: 0,
        header_rate: 0,
        header_channels: 0,
        marks: Vec::new(),
        stride: MARK_STRIDE,
    };
    let mut buf = vec![0u8; IN_CHUNK];
    let mut have = 0usize;
    let mut frame_at = first_frame_at;
    let mut count = 0u32;
    loop {
        if have < HEADER_BYTES {
            while have < buf.len() {
                match f.read(&mut buf[have..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => have += n,
                }
            }
            if have < HEADER_BYTES {
                break; // out of file
            }
        }
        let Some(length) = frame_length(&buf) else { break }; // the chain broke; the count stands
        if count == 0 {
            idx.header_rate = RATES[(buf[2] as usize >> 2) & 0x0F];
            idx.header_channels = ((buf[2] as u32 & 0x01) << 2) | ((buf[3] as u32 >> 6) & 0x03);
            if idx.header_rate == 0 {
                return None; // not an AAC stream this can read
            }
        }
        if count % idx.stride == 0 {
            idx.marks.push(frame_at);
            // A very long file: keep every second bookmark, double the stride.
            if idx.marks.len() >= MAX_MARKS {
                let thinned: Vec<u64> = idx.marks.iter().step_by(2).copied().collect();
                idx.marks = thinned;
                idx.stride *= 2;
            }
        }
        count += 1;
        frame_at += length as u64;
        if length <= have {
            buf.copy_within(length..have, 0);
            have -= length;
        } else {
            // The frame runs past the block: jump to the next and read from there.
            if f.seek(SeekFrom::Start(frame_at)).is_err() {
                break;
            }
            have = 0;
        }
    }
    idx.frame_total = count;
    (count > 0).then_some(idx)
}

impl Adts {
    /// Opens and indexes (or takes the kept index). `None` when it is not an
    /// ADTS stream or libfdk-aac is missing.
    pub(crate) fn open(path: &str) -> Option<Adts> {
        let mut f = File::open(path).ok()?;
        let first = skip_id3(&mut f);
        let kept = FileVersion::read(path).and_then(|v| {
            let k = KEPT.lock().unwrap_or_else(|e| e.into_inner());
            k.as_ref().filter(|(kv, ki)| *kv == v && ki.first_frame_at == first).map(|(_, i)| i.clone())
        });
        let idx = match kept {
            Some(i) => i,
            None => {
                let before = FileVersion::read(path);
                let idx = scan(&mut f, first)?;
                // A file that changed while it was read keeps nothing.
                if let Some(b) = before.filter(|b| b.still_same()) {
                    *KEPT.lock().unwrap_or_else(|e| e.into_inner()) = Some((b, idx.clone()));
                }
                idx
            }
        };
        let aac = AacDec::open_adts()?;
        f.seek(SeekFrom::Start(idx.first_frame_at)).ok()?;
        Some(Adts {
            f,
            aac,
            idx,
            input: vec![0; IN_CHUNK],
            in_have: 0,
            in_used: 0,
            pcm: vec![0; PCM_CAPACITY],
            pcm_frames: 0,
            pcm_read: 0,
            skip_frames: 0,
            sized: false,
        })
    }

    pub(crate) fn header_rate(&self) -> u32 {
        self.idx.header_rate
    }
    pub(crate) fn header_channels(&self) -> u32 {
        self.idx.header_channels
    }
    pub(crate) fn frame_total(&self) -> u32 {
        self.idx.frame_total
    }
    pub(crate) fn first_frame_at(&self) -> u64 {
        self.idx.first_frame_at
    }
    pub(crate) fn file_len(&self) -> Option<u64> {
        self.f.metadata().ok().map(|m| m.len())
    }

    /// Feeds bytes to the decoder until a frame of PCM comes out; false at
    /// the end or when the decoder refuses.
    pub(crate) fn fill(&mut self) -> bool {
        loop {
            // First whatever the decoder already holds.
            let frames = self.aac.pull(&mut self.pcm);
            if frames > 0 {
                self.pcm_frames = frames;
                self.pcm_read = 0;
                if self.skip_frames > 0 {
                    let drop = (self.skip_frames as usize).min(frames);
                    self.pcm_read = drop;
                    self.skip_frames -= drop as u64;
                    if self.pcm_read >= self.pcm_frames {
                        continue;
                    }
                }
                return true;
            }
            // Nothing held: feed it more.
            if self.in_used >= self.in_have {
                match self.f.read(&mut self.input) {
                    Ok(0) | Err(_) => return false, // end of file
                    Ok(n) => {
                        self.in_have = n;
                        self.in_used = 0;
                    }
                }
            }
            match self.aac.fill(&self.input[self.in_used..self.in_have]) {
                Some(taken) if taken > 0 => self.in_used += taken,
                _ => return false, // the decoder refused: no way forward
            }
        }
    }

    /// Restarts at the bookmark before `frame_index` (in samples), with a few
    /// frames of run-up, dropping what lies before the requested point.
    pub(crate) fn seek(&mut self, frame_index: u64, per_frame: u32) -> bool {
        if self.idx.marks.is_empty() {
            return false;
        }
        let per_frame = if per_frame == 0 { 1024 } else { per_frame } as u64;
        let want = (frame_index / per_frame) as u32;
        let from = want - want.min(SEEK_RUNUP);
        let mark = ((from / self.idx.stride) as usize).min(self.idx.marks.len() - 1);
        let at_frame = mark as u64 * self.idx.stride as u64;
        if self.f.seek(SeekFrom::Start(self.idx.marks[mark])).is_err() {
            return false;
        }
        self.aac.flush();
        self.in_have = 0;
        self.in_used = 0;
        self.pcm_frames = 0;
        self.pcm_read = 0;
        self.skip_frames = frame_index.saturating_sub(at_frame * per_frame);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ADTS header for a frame of `len` bytes, 44.1 kHz stereo.
    fn header(len: usize) -> [u8; 7] {
        let mut h = [0xFF, 0xF1, (1 << 6) | (4 << 2), 2 << 6, 0, 0, 0xFC];
        h[3] |= ((len >> 11) & 3) as u8;
        h[4] = (len >> 3) as u8;
        h[5] = ((len & 7) << 5) as u8 | 0x1F;
        h
    }

    #[test]
    fn walk_counts_and_bookmarks() {
        let mut data = b"ID3\x04\0\0\0\0\0\x03abc".to_vec();
        for i in 0..100 {
            let len = 20 + (i % 7);
            data.extend_from_slice(&header(len));
            data.extend(std::iter::repeat(0u8).take(len - 7));
        }
        data.extend_from_slice(b"junk after the stream");
        let p = std::env::temp_dir().join(format!("sonix-adts-{}.aac", std::process::id()));
        std::fs::write(&p, &data).unwrap();
        let mut f = File::open(&p).unwrap();
        let first = skip_id3(&mut f);
        assert_eq!(first, 13);
        let idx = scan(&mut f, first).unwrap();
        assert_eq!((idx.frame_total, idx.header_rate, idx.header_channels), (100, 44100, 2));
        assert_eq!(idx.marks.len(), 4); // frames 0, 32, 64, 96
        assert_eq!(idx.marks[0], 13);
        let expect: u64 = 13 + (0..32).map(|i| 20 + (i % 7) as u64).sum::<u64>();
        assert_eq!(idx.marks[1], expect);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn frame_length_rejects_noise() {
        assert_eq!(frame_length(&header(300)), Some(300));
        assert_eq!(frame_length(&header(7)), None);
        assert_eq!(frame_length(&[0xFF, 0xE0, 0, 0, 0, 0, 0]), None);
    }
}
