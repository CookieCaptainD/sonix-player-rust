//! `src/system/decode/apedec.c`: Monkey's Audio (.ape), file versions 3.80
//! to 3.99, 8/16/24 bit, mono and stereo, every compression level. The codec
//! is FFmpeg's (C, `ape/apecore.c` in sonix-ffi); this reads the container and
//! streams the frames.
//!
//! A frame is read a window at a time, so memory does not grow with the
//! frame, and every frame is found through the seek table, so a damaged one
//! costs its own few seconds (played as silence), not the rest of the track.
//!
//! Also here: the APEv2/APEv1 tag reader, used for .wv files as well.

use sonix_ffi::ape;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

const MAC_FORMAT_FLAG_8_BIT: u16 = 1;
const MAC_FORMAT_FLAG_HAS_PEAK_LEVEL: u16 = 4;
const MAC_FORMAT_FLAG_24_BIT: u16 = 8;
const MAC_FORMAT_FLAG_HAS_SEEK_ELEMENTS: u16 = 16;
const MAC_FORMAT_FLAG_CREATE_WAV_HEADER: u16 = 32;

/// The byte window a frame streams through; every refill leaves at least
/// 32 KB of new data after what the decoder has not consumed.
const WINDOW_BYTES: usize = 64 * 1024;

/// A whole-decoded frame (before 3.93) holds at most 73728 blocks, well under
/// a megabyte; a seek table asking for more is broken.
const WHOLE_FRAME_MAX_BYTES: i64 = 8 * 1024 * 1024;

/// Far above anything an encoder writes (an hour at 44.1 kHz is about 540
/// frames), small enough that the table can always be allocated.
const MAX_FRAMES: u32 = 1 << 20;

const CHUNK: u32 = ape::APE_CORE_CHUNK;

#[derive(Clone, Copy, Default)]
struct Frame {
    pos: i64,  // where its bytes start, aligned to the word grid
    size: i64, // bytes from pos, a multiple of four; <= 0 when broken
    skip: u32, // offset of the frame into those bytes (bits before 3.81)
}

#[derive(Default)]
struct Info {
    fileversion: i32,
    compression: i32,
    flags: i32,
    bps: u32,
    channels: u32,
    samplerate: u32,
    blocksperframe: u32,
    finalframeblocks: u32,
    totalframes: u32,
    totalsamples: u64,
    frames: Vec<Frame>, // empty when only the header was asked for
}

fn le16(p: &[u8]) -> u16 {
    u16::from_le_bytes([p[0], p[1]])
}
fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes(p[..4].try_into().unwrap())
}

fn read_at(f: &mut File, at: u64, buf: &mut [u8]) -> bool {
    f.seek(SeekFrom::Start(at)).is_ok() && f.read_exact(buf).is_ok()
}

/// As many bytes as there are at `at`, up to `buf.len()` (fread).
fn read_some(f: &mut File, at: u64, buf: &mut [u8]) -> usize {
    if f.seek(SeekFrom::Start(at)).is_err() {
        return 0;
    }
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    got
}

/// Bytes of ID3v2 in front of the stream (several tags in a row allowed).
fn id3v2_length(f: &mut File) -> i64 {
    let mut at = 0i64;
    for _ in 0..4 {
        let mut h = [0u8; 10];
        if !read_at(f, at as u64, &mut h) || &h[..3] != b"ID3" || (h[6] | h[7] | h[8] | h[9]) & 0x80 != 0 {
            break;
        }
        let len = (h[6] as i64) << 21 | (h[7] as i64) << 14 | (h[8] as i64) << 7 | h[9] as i64;
        at += 10 + len + if h[5] & 0x10 != 0 { 10 } else { 0 };
    }
    at
}

/// The descriptor, the header and, with `want_frames`, the seek table. The
/// layout and the frame arithmetic are FFmpeg's ape.c.
fn parse_header(f: &mut File, name: &str, want_frames: bool) -> Option<Info> {
    let file_size = f.seek(SeekFrom::End(0)).ok()? as i64;
    let junk = id3v2_length(f);
    if file_size <= 0 || junk >= file_size {
        return None;
    }
    f.seek(SeekFrom::Start(junk as u64)).ok()?;
    let mut b = [0u8; 64];
    if f.read_exact(&mut b[..6]).is_err() || &b[..4] != b"MAC " {
        crate::log_err!("ape: {name} is not a Monkey's Audio file");
        return None;
    }
    let version = le16(&b[4..]) as i16 as i32;
    if !(3800..=3990).contains(&version) {
        crate::log_err!("ape: {name} is file version {version}, which is not supported");
        return None;
    }

    let mut descriptorlength = 0u32;
    let mut headerlength: u32;
    let seektablelength: u32;
    let wavheaderlength: u32;
    let wavtaillength: u32;
    let (compression, flags, bps, channels): (u16, u16, u16, u16);
    let (blocksperframe, finalframeblocks, totalframes, samplerate): (u32, u32, u32, u32);

    if version >= 3980 {
        f.read_exact(&mut b[..46]).ok()?;
        descriptorlength = le32(&b[2..]);
        headerlength = le32(&b[6..]);
        seektablelength = le32(&b[10..]);
        wavheaderlength = le32(&b[14..]);
        wavtaillength = le32(&b[26..]);
        if !(52..=4096).contains(&descriptorlength) || !(24..=4096).contains(&headerlength) {
            return None;
        }
        if descriptorlength > 52 {
            f.seek(SeekFrom::Current(descriptorlength as i64 - 52)).ok()?;
        }
        f.read_exact(&mut b[..24]).ok()?;
        compression = le16(&b);
        flags = le16(&b[2..]);
        blocksperframe = le32(&b[4..]);
        finalframeblocks = le32(&b[8..]);
        totalframes = le32(&b[12..]);
        bps = le16(&b[16..]);
        channels = le16(&b[18..]);
        samplerate = le32(&b[20..]);
        f.seek(SeekFrom::Start((junk + descriptorlength as i64 + headerlength as i64) as u64)).ok()?;
    } else {
        headerlength = 32;
        f.read_exact(&mut b[..26]).ok()?;
        compression = le16(&b);
        flags = le16(&b[2..]);
        channels = le16(&b[4..]);
        samplerate = le32(&b[6..]);
        wavheaderlength = le32(&b[10..]);
        wavtaillength = le32(&b[14..]);
        totalframes = le32(&b[18..]);
        finalframeblocks = le32(&b[22..]);
        if flags & MAC_FORMAT_FLAG_HAS_PEAK_LEVEL != 0 {
            f.seek(SeekFrom::Current(4)).ok()?;
            headerlength += 4;
        }
        if flags & MAC_FORMAT_FLAG_HAS_SEEK_ELEMENTS != 0 {
            f.read_exact(&mut b[..4]).ok()?;
            seektablelength = le32(&b).checked_mul(4)?;
            headerlength += 4;
        } else {
            seektablelength = totalframes.checked_mul(4)?;
        }
        bps = if flags & MAC_FORMAT_FLAG_8_BIT != 0 {
            8
        } else if flags & MAC_FORMAT_FLAG_24_BIT != 0 {
            24
        } else {
            16
        };
        blocksperframe = if version >= 3950 {
            73728 * 4
        } else if version >= 3900 || (version >= 3800 && compression >= 4000) {
            73728
        } else {
            9216
        };
        // Skip any stored wav header.
        if flags & MAC_FORMAT_FLAG_CREATE_WAV_HEADER == 0 {
            f.seek(SeekFrom::Current(wavheaderlength as i64)).ok()?;
        }
    }

    if totalframes == 0 || totalframes > MAX_FRAMES {
        crate::log_err!("ape: {name} declares {totalframes} frames");
        return None;
    }
    if seektablelength / 4 < totalframes {
        crate::log_err!("ape: {name} has {} seek entries for {totalframes} frames", seektablelength / 4);
        return None;
    }
    if !(1..=2).contains(&channels)
        || ![8, 16, 24].contains(&bps)
        || !(1..=768_000).contains(&samplerate)
        || blocksperframe == 0
        || blocksperframe > 1 << 24
        || finalframeblocks == 0
        || finalframeblocks > blocksperframe
    {
        crate::log_err!(
            "ape: {name} declares {channels} ch, {bps} bit, {samplerate} Hz, {blocksperframe} blocks per frame, \
             {finalframeblocks} in the last -- no good"
        );
        return None;
    }

    let mut info = Info {
        fileversion: version,
        compression: compression as i32,
        flags: flags as i32,
        bps: bps as u32,
        channels: channels as u32,
        samplerate,
        blocksperframe,
        finalframeblocks,
        totalframes,
        totalsamples: blocksperframe as u64 * (totalframes as u64 - 1) + finalframeblocks as u64,
        frames: Vec::new(),
    };
    if !want_frames {
        return Some(info);
    }

    let mut firstframe =
        junk + descriptorlength as i64 + headerlength as i64 + seektablelength as i64 + wavheaderlength as i64;
    if version < 3810 {
        firstframe += totalframes as i64;
    }
    let seektable_at = f.stream_position().ok()?;
    let mut raw = vec![0u8; totalframes as usize * 4];
    if f.read_exact(&mut raw).is_err() {
        crate::log_err!("ape: {name}: the seek table is cut short");
        return None;
    }
    let n = totalframes as usize;
    let mut frames = vec![Frame::default(); n];
    frames[0].pos = firstframe;
    for i in 1..n {
        frames[i].pos = le32(&raw[i * 4..]) as i64 + junk;
        frames[i - 1].size = frames[i].pos - frames[i - 1].pos;
        frames[i].skip = ((frames[i].pos - frames[0].pos) & 3) as u32;
    }
    let mut final_size = file_size - frames[n - 1].pos - wavtaillength as i64;
    final_size -= final_size & 3;
    if final_size <= 0 {
        final_size = finalframeblocks as i64 * 8;
    }
    frames[n - 1].size = final_size;

    for fr in &mut frames {
        if fr.skip != 0 {
            fr.pos -= fr.skip as i64;
            fr.size += fr.skip as i64;
        }
        // A negative or absurd size marks a broken frame; it plays as silence.
        if fr.size > i32::MAX as i64 - 3 {
            fr.size = -1;
        }
        if fr.size > 0 {
            fr.size = (fr.size + 3) & !3;
        }
    }

    if version < 3810 {
        let mut bits = vec![0u8; n];
        if !read_at(f, seektable_at + seektablelength as u64, &mut bits) {
            crate::log_err!("ape: {name}: the bit table is cut short");
            return None;
        }
        for i in 0..n {
            if i > 0 && bits[i] != 0 && frames[i - 1].size > 0 {
                frames[i - 1].size += 4;
            }
            frames[i].skip = (frames[i].skip << 3) + bits[i] as u32;
        }
    }
    info.frames = frames;
    Some(info)
}

/// What the refill callback works on. Boxed: the core keeps its address
/// between calls, so it must not move with the decoder.
struct Feed {
    file: File,
    window: Vec<u8>, // WINDOW_BYTES, or the whole frame in whole mode
    read_pos: i64,   // next file byte of the frame to read
    read_left: i64,  // file bytes of the frame not read yet
    pad_pending: bool, // two zero bytes still owed at its end (before 3.95)
}

/// Tops the window up with the next bytes of the frame, keeping what the
/// decoder has not consumed. Reads come in whole words, so the frame's word
/// grid carries over from one refill to the next.
unsafe extern "C" fn refill(core: *mut ape::ape_core_t, arg: *mut c_void) -> bool {
    let feed = &mut *(arg as *mut Feed);
    let (mut ptr, mut end) = (std::ptr::null(), std::ptr::null());
    ape::ape_core_window(core, &mut ptr, &mut end);
    let keep = end.offset_from(ptr) as usize;
    let cap = feed.window.len();
    if keep > cap / 2 {
        return false; // the decoder is not consuming; nothing sensible to add
    }
    std::ptr::copy(ptr, feed.window.as_mut_ptr(), keep);

    let room = (cap - keep - 2) & !3;
    let want = (feed.read_left.max(0) as usize).min(room);
    let mut got = 0;
    if want > 0 {
        got = read_some(&mut feed.file, feed.read_pos as u64, &mut feed.window[keep..keep + want]) & !3;
        if got < want {
            feed.read_left = 0; // the file ends early
        } else {
            feed.read_left -= got as i64;
        }
        feed.read_pos += got as i64;
        ape::ape_core_swap_words(feed.window.as_mut_ptr().add(keep), got as u32);
    }
    let mut len = keep + got;
    let mut more = got > 0;
    if feed.read_left == 0 && feed.pad_pending {
        feed.window[len] = 0;
        feed.window[len + 1] = 0;
        len += 2;
        feed.pad_pending = false;
        more = true;
    }
    let base = feed.window.as_ptr();
    ape::ape_core_set_window(core, base, base.add(len));
    more
}

pub struct ApeDec {
    info: Info,
    core: *mut ape::ape_core_t,
    whole: bool, // frames decoded in one call (before 3.93)
    feed: Box<Feed>,

    frame: u32,      // the next frame to start when frame_left is 0
    frame_left: u32, // blocks of it still to come
    broken: bool,    // the rest of it plays as silence

    // The chunk being handed out (pointers into the core, or `silence`).
    left: *const i32,
    right: *const i32,
    avail: u32,
    used: u32,

    silence: Vec<i32>,
    position: u64,
    name: String, // for the log
}

unsafe impl Send for ApeDec {}

impl ApeDec {
    /// `None` when the file cannot be opened or is not one this decoder
    /// plays; the reason goes to the log.
    pub fn open(path: &str) -> Option<ApeDec> {
        let Ok(mut file) = File::open(path) else {
            crate::log_err!("ape: {path} does not open");
            return None;
        };
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        let info = parse_header(&mut file, &name, true)?;
        let core =
            unsafe { ape::ape_core_new(info.fileversion, info.compression, info.flags, info.bps as i32, info.channels as i32) };
        if core.is_null() {
            crate::log_err!(
                "ape: {name}: version {}, level {}, {} bit, {} ch is not supported",
                info.fileversion,
                info.compression,
                info.bps,
                info.channels
            );
            return None;
        }
        let whole = unsafe { ape::ape_core_whole_frames(core) };
        crate::log_info!(
            "ape: {name} -- v{}.{:02}, level {}, {} Hz, {} ch, {} bit, {} frames",
            info.fileversion / 1000,
            (info.fileversion % 1000) / 10,
            info.compression,
            info.samplerate,
            info.channels,
            info.bps,
            info.totalsamples
        );
        Some(ApeDec {
            info,
            core,
            whole,
            feed: Box::new(Feed { file, window: vec![0; WINDOW_BYTES], read_pos: 0, read_left: 0, pad_pending: false }),
            frame: 0,
            frame_left: 0,
            broken: false,
            left: std::ptr::null(),
            right: std::ptr::null(),
            avail: 0,
            used: 0,
            silence: vec![0; CHUNK as usize],
            position: 0,
            name,
        })
    }

    pub fn channels(&self) -> u32 {
        self.info.channels
    }
    pub fn sample_rate(&self) -> u32 {
        self.info.samplerate
    }
    pub fn bits(&self) -> u32 {
        self.info.bps
    }
    pub fn total_frames(&self) -> u64 {
        self.info.totalsamples
    }

    fn frame_blocks(&self, i: u32) -> u32 {
        if i + 1 == self.info.totalframes {
            self.info.finalframeblocks
        } else {
            self.info.blocksperframe
        }
    }

    fn mark_broken(&mut self, what: &str) {
        if !self.broken {
            crate::log_err!("ape: {}: frame {} {what}, playing it as silence", self.name, self.frame);
        }
        self.broken = true;
    }

    /// Sets up frame `self.frame`, leaving `frame_left` at its block count.
    fn begin_frame(&mut self) {
        let fr = self.info.frames[self.frame as usize];
        self.frame_left = self.frame_blocks(self.frame);
        self.broken = false;
        if fr.size <= 0 {
            self.mark_broken("has no data");
            return;
        }
        let feed = &mut *self.feed;
        feed.read_pos = fr.pos;
        feed.read_left = fr.size;
        feed.pad_pending = self.info.fileversion < 3950;
        let arg = feed as *mut Feed as *mut c_void;

        if !self.whole {
            let w = feed.window.as_ptr();
            let rc = unsafe {
                ape::ape_core_set_window(self.core, w, w);
                ape::ape_core_start_frame(self.core, w, w, fr.skip, self.frame_left, Some(refill), arg)
            };
            if rc < 0 {
                self.mark_broken("has a bad header");
            }
            return;
        }

        if fr.size > WHOLE_FRAME_MAX_BYTES {
            self.mark_broken("is too large");
            return;
        }
        let need = fr.size as usize + 8;
        if need > feed.window.len() {
            feed.window.resize(need, 0);
        }
        let got = read_some(&mut feed.file, fr.pos as u64, &mut feed.window[..fr.size as usize]) & !3;
        let mut len = got;
        unsafe { ape::ape_core_swap_words(feed.window.as_mut_ptr(), got as u32) };
        if feed.pad_pending {
            feed.window[len] = 0;
            feed.window[len + 1] = 0;
            len += 2;
            feed.pad_pending = false;
        }
        let w = feed.window.as_ptr();
        let rc = unsafe {
            ape::ape_core_start_frame(self.core, w, w.add(len), fr.skip, self.frame_left, None, std::ptr::null_mut())
        };
        if rc < 0 {
            self.mark_broken("has a bad header");
        }
    }

    /// Makes the next chunk available in left/right. False at the end.
    fn next_chunk(&mut self) -> bool {
        if self.frame_left == 0 {
            if self.frame >= self.info.totalframes {
                return false;
            }
            self.begin_frame();
        }
        let mut n = self.frame_left;
        if !self.whole || self.broken {
            n = n.min(CHUNK);
        }
        if !self.broken {
            let (mut l, mut r) = (std::ptr::null(), std::ptr::null());
            if unsafe { ape::ape_core_decode(self.core, n as i32, &mut l, &mut r) } == 0 {
                self.left = l;
                self.right = r;
            } else {
                self.mark_broken("does not decode");
                n = n.min(CHUNK);
            }
        }
        if self.broken {
            self.left = self.silence.as_ptr();
            self.right = self.silence.as_ptr();
        }
        self.avail = n;
        self.used = 0;
        self.frame_left -= n;
        if self.frame_left == 0 {
            self.frame += 1;
        }
        true
    }

    /// The sample at the stream's depth, kept inside it: a broken stream can
    /// decode to anything, and a wrapped value is a full-scale click.
    fn clamp(v: i32, bps: u32) -> i32 {
        let hi = (1i32 << (bps - 1)) - 1;
        v.clamp(-hi - 1, hi)
    }

    /// Calls `put(left, right)` for up to `frames` frames; returns how many.
    fn pull(&mut self, frames: usize, mut put: impl FnMut(i32, i32)) -> usize {
        let bps = self.info.bps;
        let mut done = 0;
        while done < frames {
            if self.used >= self.avail && !self.next_chunk() {
                break;
            }
            while self.used < self.avail && done < frames {
                let i = self.used as usize;
                let (l, r) = unsafe { (*self.left.add(i), *self.right.add(i)) };
                put(Self::clamp(l, bps), Self::clamp(r, bps));
                self.used += 1;
                done += 1;
            }
        }
        self.position += done as u64;
        done
    }

    /// Interleaved frames, left-justified in 32 bits.
    pub fn read_s32(&mut self, out: &mut [i32]) -> u64 {
        let ch = self.info.channels as usize;
        let shift = 32 - self.info.bps;
        let frames = out.len() / ch;
        let mut it = out.iter_mut();
        self.pull(frames, |l, r| {
            *it.next().unwrap() = ((l as u32) << shift) as i32;
            if ch == 2 {
                *it.next().unwrap() = ((r as u32) << shift) as i32;
            }
        }) as u64
    }

    /// Interleaved 16-bit frames.
    pub fn read_s16(&mut self, out: &mut [i16]) -> u64 {
        let ch = self.info.channels as usize;
        let bps = self.info.bps;
        let to16 = move |v: i32| if bps >= 16 { (v >> (bps - 16)) as i16 } else { (v << (16 - bps)) as i16 };
        let frames = out.len() / ch;
        let mut it = out.iter_mut();
        self.pull(frames, |l, r| {
            *it.next().unwrap() = to16(l);
            if ch == 2 {
                *it.next().unwrap() = to16(r);
            }
        }) as u64
    }

    /// Exact to the frame: decoding restarts at the APE frame holding `frame`
    /// and what comes before it is decoded and dropped.
    pub fn seek(&mut self, frame: u64) -> bool {
        self.avail = 0;
        self.used = 0;
        self.frame_left = 0;
        if frame >= self.info.totalsamples {
            self.frame = self.info.totalframes;
            self.position = self.info.totalsamples;
            return true;
        }
        self.frame = (frame / self.info.blocksperframe as u64) as u32;
        let mut drop = frame - self.frame as u64 * self.info.blocksperframe as u64;
        while drop > 0 {
            if self.used >= self.avail && !self.next_chunk() {
                return false;
            }
            let take = (drop as u32).min(self.avail - self.used);
            self.used += take;
            drop -= take as u64;
        }
        self.position = frame;
        true
    }
}

impl Drop for ApeDec {
    fn drop(&mut self) {
        unsafe { ape::ape_core_free(self.core) };
    }
}

/// Rate and depth from the header alone, for the library scan. `None` when
/// the file is not an .ape this decoder would play.
pub fn probe(path: &str) -> Option<(u32, u32)> {
    let mut f = File::open(path).ok()?;
    let info = parse_header(&mut f, path, false)?;
    Some((info.samplerate, info.bps))
}

// ---------------------------------------------------------------------------
// Tags
// ---------------------------------------------------------------------------

/// Where the items of an APE tag are: after the audio, before an ID3v1 tag.
struct Tag {
    items_at: i64,
    items_bytes: u32,
    count: u32,
    v1: bool, // APEv1: every item is text
}

fn find_tag(f: &mut File) -> Option<Tag> {
    let size = f.seek(SeekFrom::End(0)).ok()? as i64;
    if size < 32 {
        return None;
    }
    let mut footer_at = size - 32;
    let mut id3 = [0u8; 3];
    if size >= 128 + 32 && read_at(f, (size - 128) as u64, &mut id3) && &id3 == b"TAG" {
        footer_at = size - 128 - 32;
    }
    let mut foot = [0u8; 32];
    if !read_at(f, footer_at as u64, &mut foot) || &foot[..8] != b"APETAGEX" {
        return None;
    }
    let version = le32(&foot[8..]);
    let tag_size = le32(&foot[12..]); // items and footer, not the header
    let count = le32(&foot[16..]);
    if tag_size < 32 || tag_size as i64 > footer_at + 32 || count > 65536 {
        return None;
    }
    Some(Tag { items_at: footer_at + 32 - tag_size as i64, items_bytes: tag_size - 32, count, v1: version < 2000 })
}

/// Walks the items, handing each one's name, flags, value size and value
/// offset to `f` until it returns false.
fn walk_items(file: &mut File, tag: &Tag, mut f: impl FnMut(&mut File, &str, u32, u32, i64) -> bool) {
    let mut at = tag.items_at;
    let end = tag.items_at + tag.items_bytes as i64;
    let mut i = 0;
    while i < tag.count && at + 9 <= end {
        let mut h = [0u8; 8];
        if !read_at(file, at as u64, &mut h) {
            return;
        }
        let size = le32(&h);
        let flags = if tag.v1 { 0 } else { le32(&h[4..]) };
        // The key: up to 255 bytes and a NUL.
        let mut key = [0u8; 256];
        let got = read_some(file, at as u64 + 8, &mut key);
        let Some(k) = key[..got].iter().position(|&c| c == 0) else {
            return; // unterminated or overlong: the tag is damaged
        };
        if k >= 255 {
            return;
        }
        let key = String::from_utf8_lossy(&key[..k]).into_owned();
        let value_at = at + 8 + k as i64 + 1;
        if value_at + size as i64 > end {
            return;
        }
        if !f(file, &key, flags, size, value_at) {
            return;
        }
        at = value_at + size as i64;
        i += 1;
    }
}

/// The item names of interest, compared case-insensitively. APEv2 has no
/// naming standard: the album artist appears as "Album Artist", "AlbumArtist"
/// and "album_artist" (ffmpeg), the year as "Year" and "date", the disc as
/// "Disc" and "DiscNumber"; whichever is there answers.
const TAG_ITEMS: &[&str] = &[
    "Title",
    "Artist",
    "Album",
    "Album Artist",
    "AlbumArtist",
    "album_artist",
    "Genre",
    "Track",
    "Year",
    "date",
    "replaygain_track_gain",
    "replaygain_track_peak",
    "replaygain_album_gain",
    "replaygain_album_peak",
    "Compilation",
    "Disc",
    "DiscNumber",
    "TrackNumber",
];

/// APEv2 (or v1) tags at the end of an .ape or .wv: every text item named in
/// [`TAG_ITEMS`] goes to `put` with the list's spelling of its name and its
/// first value. Binary items are skipped unread.
pub fn tags(path: &str, mut put: impl FnMut(&str, &str)) {
    let Ok(mut f) = File::open(path) else { return };
    let Some(tag) = find_tag(&mut f) else { return };
    walk_items(&mut f, &tag, |file, key, flags, size, at| {
        if flags & 6 != 0 {
            return true; // binary or an external locator
        }
        let Some(name) = TAG_ITEMS.iter().find(|n| n.eq_ignore_ascii_case(key)) else {
            return true;
        };
        let mut value = vec![0u8; (size as usize).min(255)];
        if !read_at(file, at as u64, &mut value) {
            return false;
        }
        // A list of values is NUL-separated: the first one stays.
        let first = value.split(|&c| c == 0).next().unwrap_or(&[]);
        if !first.is_empty() {
            put(name, &String::from_utf8_lossy(first));
        }
        true
    });
}

/// Where the image in "Cover Art (Front)", else "Cover Art (Back)", lies:
/// past the file name and the NUL that start the item's value. Serves .wv
/// files as well. `(offset, size)`.
pub fn cover_at(path: &str) -> Option<(i64, u32)> {
    let mut f = File::open(path).ok()?;
    let tag = find_tag(&mut f)?;
    let mut slots = [(0i64, 0u32); 2];
    walk_items(&mut f, &tag, |_, key, flags, size, at| {
        if flags & 6 != 2 {
            return true;
        }
        let slot = if key.eq_ignore_ascii_case("Cover Art (Front)") {
            0
        } else if key.eq_ignore_ascii_case("Cover Art (Back)") {
            1
        } else {
            return true;
        };
        if slots[slot].1 == 0 {
            slots[slot] = (at, size);
        }
        true
    });
    for (at, size) in slots {
        if size == 0 {
            continue;
        }
        // The value is a file name, a NUL, then the image.
        let mut head = vec![0u8; (size as usize).min(4096)];
        let got = read_some(&mut f, at as u64, &mut head);
        if let Some(nul) = head[..got].iter().position(|&c| c == 0) {
            let skip = nul as u32 + 1;
            if skip < size {
                return Some((at + skip as i64, size - skip));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, data: &[u8]) -> String {
        let p = std::env::temp_dir().join(format!("sonix-ape-{}-{name}", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }

    /// A v3.99 stereo 16-bit file: two frames of junk (10000 blocks and 500).
    fn ape_file() -> Vec<u8> {
        let mut v = b"MAC ".to_vec();
        v.extend_from_slice(&3990u16.to_le_bytes());
        v.extend_from_slice(&[0, 0]); // padding
        for x in [52u32, 24, 8, 0, 800, 0, 0] {
            v.extend_from_slice(&x.to_le_bytes()); // descriptor, header, seek table, wav header, data, high, tail
        }
        v.extend_from_slice(&[0; 16]); // MD5
        v.extend_from_slice(&2000u16.to_le_bytes()); // compression
        v.extend_from_slice(&0u16.to_le_bytes()); // flags
        v.extend_from_slice(&10000u32.to_le_bytes());
        v.extend_from_slice(&500u32.to_le_bytes());
        v.extend_from_slice(&2u32.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&44100u32.to_le_bytes());
        assert_eq!(v.len(), 76);
        v.extend_from_slice(&84u32.to_le_bytes());
        v.extend_from_slice(&484u32.to_le_bytes());
        v.extend((0..800u32).map(|i| (i * 37 % 251) as u8));
        v
    }

    fn ape_tag(items: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (key, flags, value) in items {
            body.extend_from_slice(&(value.len() as u32).to_le_bytes());
            body.extend_from_slice(&flags.to_le_bytes());
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value);
        }
        let mut foot = b"APETAGEX".to_vec();
        foot.extend_from_slice(&2000u32.to_le_bytes());
        foot.extend_from_slice(&(body.len() as u32 + 32).to_le_bytes());
        foot.extend_from_slice(&(items.len() as u32).to_le_bytes());
        foot.extend_from_slice(&[0; 12]);
        body.extend(foot);
        body
    }

    #[test]
    fn header_and_frames() {
        let p = temp("a.ape", &ape_file());
        assert_eq!(probe(&p), Some((44100, 16)));
        let mut a = ApeDec::open(&p).unwrap();
        assert_eq!((a.channels(), a.sample_rate(), a.bits(), a.total_frames()), (2, 44100, 16, 10500));
        assert_eq!(a.info.frames[0].pos, 84);
        assert_eq!(a.info.frames[1].pos, 484);
        assert_eq!(a.info.frames[0].size, 400);
        assert_eq!(a.info.frames[1].size, 400);

        // Junk frames decode to something or play as silence -- either way
        // the frame count comes out exactly.
        let mut out = vec![0i16; 2 * 3000];
        let mut n = 0;
        loop {
            let got = a.read_s16(&mut out);
            if got == 0 {
                break;
            }
            n += got;
        }
        assert_eq!(n, 10500);

        assert!(a.seek(10200));
        let mut out32 = vec![0i32; 2 * 1000];
        assert_eq!(a.read_s32(&mut out32), 300);
        assert!(a.seek(20000));
        assert_eq!(a.read_s32(&mut out32), 0);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn rejects_what_is_not_ape() {
        let p = temp("b.ape", b"RIFF and nothing else of interest here");
        assert!(probe(&p).is_none());
        assert!(ApeDec::open(&p).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn tags_and_cover() {
        let mut data = ape_file();
        data.extend(ape_tag(&[
            ("TITLE", 0, b"Song"),
            ("album artist", 0, b"Someone\0Else"),
            ("Unknown", 0, b"x"),
            ("Cover Art (Back)", 2, b"b.jpg\0BACK"),
            ("Cover Art (Front)", 2, b"f.jpg\0FRONTIMG"),
        ]));
        data.extend_from_slice(b"TAG");
        data.extend_from_slice(&[0; 125]); // ID3v1 after the APE tag
        let p = temp("c.ape", &data);
        let mut got = Vec::new();
        tags(&p, |k, v| got.push((k.to_owned(), v.to_owned())));
        assert_eq!(got, [("Title".to_owned(), "Song".to_owned()), ("Album Artist".to_owned(), "Someone".to_owned())]);

        let (at, size) = cover_at(&p).unwrap();
        assert_eq!(&data[at as usize..at as usize + size as usize], b"FRONTIMG");
        std::fs::remove_file(&p).unwrap();
    }
}
