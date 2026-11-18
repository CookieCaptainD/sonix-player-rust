//! `src/system/audio/readahead.c`: the next track, read off the card before
//! it is needed.
//!
//! Gapless playback keeps a little under a second queued at the end of a
//! track, and the next one has to be opened and decoded into it before that
//! runs out. On a file never read before, with covers being decoded beside it,
//! opening can miss the queue. So the parts opening it will read are read here
//! first, into the page cache: the start up to a little past where the audio
//! begins, the end (tags, an Ogg's last page, a WAV's trailing chunks), and an
//! MP4's moov wherever it is. Nothing read here is used directly: the decoder
//! and the tag reader open the file as always and find the pages in memory.
//! One file at a time, the newest wins, on a thread below the interface.

use crate::core::utils::{pread, pread_exact};
use std::fs::File;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

/// The audio past where it begins (the decoder's first reads, the queue) and
/// the end of the file.
const HEAD_BYTES: u64 = 1024 * 1024;
const TAIL_BYTES: u64 = 512 * 1024;
/// How far into a file tags and headers before the audio are followed.
const META_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// A picture smaller than this is read all the same: splitting the read
/// around it saves less than it costs.
const PICTURE_SKIP_MIN: u64 = 32 * 1024;
/// The head of a FLAC picture block the tag reader does read.
const FLAC_PICTURE_HEAD: u64 = 4096;
const MAX_HOLES: usize = 8;
/// Read in pieces this size, so a newer request is noticed between them.
const CHUNK_BYTES: usize = 64 * 1024;
const MAX_BOXES: usize = 64;
const MAX_FLAC_BLOCKS: usize = 128;
const ID3_MAX_FRAMES: usize = 256;

type Range = (u64, u64);

/// The parts of the file the pictures take. A cover embedded in a track is
/// read only to tell whether the next track carries the picture on screen;
/// once that is known its picture is left on the card (a record's tracks all
/// carry the same one).
struct Holes {
    want: bool,
    at: Vec<Range>,
}

impl Holes {
    fn add(&mut self, start: u64, end: u64) {
        if self.want && self.at.len() < MAX_HOLES && end.saturating_sub(start) >= PICTURE_SKIP_MIN {
            self.at.push((start, end));
        }
    }
}

struct State {
    started: bool,
    wanted: String, // the file asked for
    done: String,   // the file last finished, whatever the outcome
    picture_known: Option<fn(&str) -> bool>,
}

static STATE: Mutex<State> = Mutex::new(State { started: false, wanted: String::new(), done: String::new(), picture_known: None });
static WAKE: Condvar = Condvar::new();

fn lock() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn still_wanted(path: &str) -> bool {
    lock().wanted == path
}

fn be32(p: &[u8]) -> u64 {
    u32::from_be_bytes(p[..4].try_into().unwrap()) as u64
}

fn syncsafe(p: &[u8]) -> u64 {
    (p[0] as u64 & 0x7F) << 21 | (p[1] as u64 & 0x7F) << 14 | (p[2] as u64 & 0x7F) << 7 | p[3] as u64 & 0x7F
}

/// Where a FLAC stream's frames begin (`at` is "fLaC"): past every metadata
/// block; pictures noted as holes, all but their head.
fn flac_audio_start(f: &File, at: u64, size: u64, holes: &mut Holes) -> u64 {
    let mut pos = at + 4;
    for _ in 0..MAX_FLAC_BLOCKS {
        if pos + 4 > size {
            break;
        }
        let mut h = [0u8; 4];
        if !pread_exact(f, &mut h, pos) {
            break;
        }
        let length = (h[1] as u64) << 16 | (h[2] as u64) << 8 | h[3] as u64;
        if h[0] & 0x7F == 6 {
            holes.add(pos + 4 + FLAC_PICTURE_HEAD, pos + 4 + length);
        }
        pos += 4 + length;
        if h[0] & 0x80 != 0 {
            break; // the last block
        }
    }
    pos.min(size)
}

/// The pictures of an ID3v2 tag (APIC, PIC in 2.2). A tag unsynchronised as
/// a whole is left alone: its frame sizes are not where the bytes are.
/// Anything that does not look like a frame ends the walk.
fn id3_pictures(f: &File, h: &[u8], end: u64, holes: &mut Holes) {
    let version = h[3];
    if !holes.want || !(2..=4).contains(&version) || (h[5] & 0x80 != 0 && version < 4) {
        return;
    }
    let mut pos = 10u64;
    if h[5] & 0x40 != 0 && version >= 3 {
        let mut x = [0u8; 4];
        if !pread_exact(f, &mut x, pos) {
            return;
        }
        pos += if version == 4 { syncsafe(&x) } else { 4 + be32(&x) };
    }
    let header = if version == 2 { 6 } else { 10 };
    for _ in 0..ID3_MAX_FRAMES {
        if pos + header as u64 > end {
            return;
        }
        let mut fr = [0u8; 10];
        if !pread_exact(f, &mut fr[..header], pos) {
            return;
        }
        let id_len = if version == 2 { 3 } else { 4 };
        if !fr[..id_len].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
            return; // padding, or not a frame
        }
        let length = match version {
            2 => (fr[3] as u64) << 16 | (fr[4] as u64) << 8 | fr[5] as u64,
            3 => be32(&fr[4..]),
            _ => syncsafe(&fr[4..]),
        };
        let body = pos + header as u64;
        if length == 0 || body + length > end {
            return;
        }
        if (version == 2 && &fr[..3] == b"PIC") || (version > 2 && &fr[..4] == b"APIC") {
            holes.add(body, body + length);
        }
        pos = body + length;
    }
}

/// One MP4 box at `pos`: `(type, length, header length)`.
fn mp4_box(f: &File, pos: u64, end: u64) -> Option<([u8; 4], u64, u64)> {
    let mut b = [0u8; 16];
    if pos + 8 > end || pread(f, &mut b, pos) < 8 {
        return None;
    }
    let (mut size, mut header) = (be32(&b), 8);
    if size == 1 {
        if pos + 16 > end {
            return None;
        }
        size = be32(&b[8..]) << 32 | be32(&b[12..]);
        header = 16;
    } else if size == 0 {
        size = end - pos;
    }
    (size >= header && pos + size <= end).then(|| ([b[4], b[5], b[6], b[7]], size, header))
}

/// The contents of the first child of type `want` between `pos` and `end`.
fn mp4_child(f: &File, mut pos: u64, end: u64, want: &[u8; 4]) -> Option<Range> {
    for _ in 0..MAX_BOXES {
        let (kind, size, header) = mp4_box(f, pos, end)?;
        if &kind == want {
            return Some((pos + header, pos + size));
        }
        pos += size;
    }
    None
}

/// An MP4's cover, in moov/udta/meta/ilst/covr.
fn mp4_pictures(f: &File, moov: Range, holes: &mut Holes) {
    if !holes.want {
        return;
    }
    let found = (|| {
        let (a, b) = mp4_child(f, moov.0, moov.1, b"udta")?;
        let (c, d) = mp4_child(f, a, b, b"meta")?;
        // meta is a full box: version and flags before its children.
        let (e, g) = mp4_child(f, c + 4, d, b"ilst")?;
        mp4_child(f, e, g, b"covr")
    })();
    if let Some((s, e)) = found {
        holes.add(s, e);
    }
}

/// `planned` with the holes taken out.
fn cut_holes(planned: &[Range], holes: &Holes) -> Vec<Range> {
    let mut out = Vec::new();
    for &(start, end) in planned {
        let mut at = start;
        while at < end {
            // The nearest hole starting at or after `at` in this range, or one
            // `at` is already in.
            let (mut until, mut resume) = (end, end);
            for &(hs, he) in &holes.at {
                if he <= at || hs >= end {
                    continue;
                }
                let from = hs.max(at);
                if from < until {
                    until = from;
                    resume = he;
                }
            }
            if until > at && out.len() < 3 + MAX_HOLES {
                out.push((at, until));
            }
            at = resume.max(until);
        }
    }
    out
}

/// The parts of the file opening it will read.
fn plan(f: &File, size: u64, holes: &mut Holes) -> Vec<Range> {
    let mut out = Vec::new();
    let mut h = [0u8; 16];
    let got = pread(f, &mut h, 0);
    let mut audio = 0u64;

    if got >= 10 && &h[..3] == b"ID3" {
        // An ID3v2 tag, perhaps with a footer; a FLAC stream can follow.
        let tag = syncsafe(&h[6..]);
        audio = 10 + tag + if h[5] & 0x10 != 0 { 10 } else { 0 };
        id3_pictures(f, &h, (10 + tag).min(size), holes);
        let mut m = [0u8; 4];
        if audio + 4 <= size && pread_exact(f, &mut m, audio) && &m == b"fLaC" {
            audio = flac_audio_start(f, audio, size, holes);
        }
    } else if got >= 4 && &h[..4] == b"fLaC" {
        audio = flac_audio_start(f, 0, size, holes);
    } else if got >= 8 && &h[4..8] == b"ftyp" {
        // MP4: moov (where every sample is) read whole wherever it sits --
        // often at the end -- and the audio starts inside mdat.
        let mut pos = 0u64;
        for _ in 0..MAX_BOXES {
            if pos + 8 > size {
                break;
            }
            let mut b = [0u8; 16];
            if pread(f, &mut b, pos) < 8 {
                break;
            }
            let (mut bx, mut header) = (be32(&b), 8);
            if bx == 1 {
                bx = be32(&b[8..]) << 32 | be32(&b[12..]);
                header = 16;
            } else if bx == 0 {
                bx = size - pos;
            }
            if bx < header {
                break;
            }
            if &b[4..8] == b"moov" && out.is_empty() {
                out.push((pos, (pos + bx.min(META_MAX_BYTES)).min(size)));
                mp4_pictures(f, (pos + header, (pos + bx).min(size)), holes);
            } else if &b[4..8] == b"mdat" && audio == 0 {
                audio = pos + header;
            }
            pos += bx;
        }
    }
    let head_end = (audio.min(META_MAX_BYTES) + HEAD_BYTES).min(size);
    out.push((0, head_end));
    let tail_start = size.saturating_sub(TAIL_BYTES).max(head_end);
    if tail_start < size {
        out.push((tail_start, size));
    }
    out
}

/// Reads `path` into the page cache: `Some((kb, skipped_kb))` when done,
/// `None` when a newer file was asked for first.
fn read_ahead(path: &str) -> Option<(u64, u64)> {
    let Ok(f) = File::open(path) else { return Some((0, 0)) }; // gone: nothing to retry
    let size = match f.metadata() {
        Ok(m) if m.is_file() && m.len() > 0 => m.len(),
        _ => return Some((0, 0)),
    };
    let known = lock().picture_known;
    let mut holes = Holes { want: known.is_some_and(|k| k(path)), at: Vec::new() };
    let planned = plan(&f, size, &mut holes);
    let ranges = cut_holes(&planned, &holes);
    let skipped = holes.at.iter().map(|(s, e)| (e - s) / 1024).sum();
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut bytes = 0u64;
    for (start, end) in ranges {
        let mut at = start;
        while at < end {
            if !still_wanted(path) {
                return None;
            }
            let want = ((end - at) as usize).min(CHUNK_BYTES);
            let got = pread(&f, &mut buf[..want], at);
            if got == 0 {
                break;
            }
            bytes += got as u64;
            at += CHUNK_BYTES as u64;
        }
    }
    Some((bytes / 1024, skipped))
}

fn worker() {
    // Below the interface but not starved by it: the read has to be done
    // before the track comes up, a few seconds from now.
    crate::core::thread::be_low_priority(Some("readahead"));
    loop {
        let path = {
            let mut s = lock();
            while s.wanted.is_empty() || s.wanted == s.done {
                s = WAKE.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            s.wanted.clone()
        };
        let began = Instant::now();
        if let Some((kb, skipped)) = read_ahead(&path) {
            lock().done = path.clone();
            let ms = began.elapsed().as_millis();
            if skipped > 0 {
                crate::log_err!(
                    "readahead: '{path}', {kb} KB in {ms} ms, cover already known ({skipped} KB left on the card)"
                );
            } else {
                crate::log_err!("readahead: '{path}', {kb} KB in {ms} ms");
            }
        }
    }
}

/// Whether, for a path, the cover comparison can already be made without
/// reading the picture -- then it is not read ahead. Called on the
/// read-ahead's thread; unset, every picture is read.
pub fn set_picture_known(known: Option<fn(&str) -> bool>) {
    lock().picture_known = known;
}

/// Reads ahead the parts of `path` opening it will need. Returns at once;
/// the file already read or being read does nothing; anything not a plain
/// file (a CUE track, a stream) is ignored.
pub fn file(path: &str) {
    if path.is_empty() || path.len() >= 1024 || !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return;
    }
    let start = {
        let mut s = lock();
        if s.wanted == path {
            return; // being read, or read
        }
        s.wanted = path.to_owned();
        let start = !s.started;
        s.started = true;
        WAKE.notify_one();
        start
    };
    if start && std::thread::Builder::new().name("readahead".into()).spawn(worker).is_err() {
        let mut s = lock();
        s.started = false;
        s.wanted.clear();
        crate::log_err!("readahead: no thread; the next track is opened from the card");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-ra-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn flac_with_a_picture() {
        // fLaC, a STREAMINFO (34 bytes), a 100 KB PICTURE (last), then audio.
        let mut d = b"fLaC".to_vec();
        d.extend_from_slice(&[0x00, 0, 0, 34]);
        d.extend(vec![0; 34]);
        let pic = 100 * 1024u32;
        d.extend_from_slice(&[0x86, (pic >> 16) as u8, (pic >> 8) as u8, pic as u8]);
        d.extend(vec![0; pic as usize]);
        let audio = d.len() as u64;
        d.extend(vec![1; 3 * 1024 * 1024]);
        let p = temp("a.flac", &d);
        let f = File::open(&p).unwrap();
        let size = d.len() as u64;

        let mut none = Holes { want: false, at: Vec::new() };
        let ranges = plan(&f, size, &mut none);
        assert_eq!(ranges, [(0, audio + HEAD_BYTES), (size - TAIL_BYTES, size)]);

        let mut holes = Holes { want: true, at: Vec::new() };
        let planned = plan(&f, size, &mut holes);
        let pic_at = 4 + 4 + 34 + 4;
        assert_eq!(holes.at, [(pic_at + FLAC_PICTURE_HEAD, pic_at + pic as u64)]);
        let cut = cut_holes(&planned, &holes);
        assert_eq!(cut[0], (0, pic_at + FLAC_PICTURE_HEAD));
        assert_eq!(cut[1], (pic_at + pic as u64, audio + HEAD_BYTES));
        // Without a picture_known hook no holes are cut; a file nobody asks for
        // any more is abandoned.
        assert_eq!(read_ahead(&p), None);
        lock().wanted = p.clone();
        let (kb, skipped) = read_ahead(&p).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(kb, (audio + HEAD_BYTES + TAIL_BYTES) / 1024);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn mp4_moov_at_the_end() {
        let bx = |k: &[u8; 4], body: &[u8]| {
            let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            v.extend_from_slice(k);
            v.extend_from_slice(body);
            v
        };
        let mut d = bx(b"ftyp", b"M4A \0\0\0\0");
        let mdat_at = d.len() as u64;
        d.extend(bx(b"mdat", &vec![0; 4 * 1024 * 1024]));
        let moov_at = d.len() as u64;
        d.extend(bx(b"moov", &[0; 100]));
        let p = temp("b.m4a", &d);
        let f = File::open(&p).unwrap();
        let size = d.len() as u64;
        let ranges = plan(&f, size, &mut Holes { want: false, at: Vec::new() });
        assert_eq!(ranges[0], (moov_at, size));
        assert_eq!(ranges[1], (0, mdat_at + 8 + HEAD_BYTES));
        std::fs::remove_file(&p).unwrap();
    }
}
