//! `src/system/streaming/radioflac.c`: a FLAC station, native or in Ogg, from
//! a source that only goes forward. Ogg is taken apart here (dr_flac goes
//! silent at the next link of a chain, and Icecast chains one link per song,
//! each with its comments): every link reaches dr_flac as a native stream.
//! A native stream joined midway opens from its first whole frame.

use sonix_ffi::dr::*;
use std::ffi::c_void;
use std::sync::OnceLock;

/// How far in the first frame (or Ogg FLAC header) is looked for.
const SEARCH_LIMIT_BYTES: usize = 1024 * 1024;
const OGG_PAGE_MAX: usize = 27 + 255 + 255 * 255;
const OGG_READ_CHUNK: usize = 8192;
/// Longer is not a FLAC frame.
const PACKET_MAX: usize = 1024 * 1024;
/// 0x7F "FLAC" version(2) count(2) "fLaC" STREAMINFO(4+34).
const OGG_FLAC_FIRST_PACKET: usize = 51;
const OGG_FLAC_NATIVE_AT: usize = 9;
const NATIVE_HEADER_BYTES: usize = 42;
const CHANNELS_MAX: u32 = 8;
const STREAMINFO: u8 = 0;
const VORBIS_COMMENT: u8 = 4;

/// Fills the buffer with up to its length, blocking; 0 when the source ended.
pub type Source = Box<dyn FnMut(&mut [u8]) -> usize + Send>;

struct Inner {
    read: Source,
    ogg: bool,
    source_ended: bool,
    opening: bool,
    opening_bytes: usize,
    title: String,
    title_new: bool,
    // Ogg
    input: Vec<u8>,
    out: Vec<u8>,
    out_at: usize,
    packet: Vec<u8>,
    packet_open: bool,
    packet_dropped: bool,
    serial: Option<u32>,
    sequence: u32,
    link_started: bool,
    link_ended: bool,
    next_header: Option<[u8; NATIVE_HEADER_BYTES]>,
}

pub struct RadioFlac {
    inner: Box<Inner>,
    dec: *mut drflac,
    opened_once: bool,
    rate: i32,
    channels: i32,
    bits: i32,
}

// The decoder and its user data move with the struct between threads.
unsafe impl Send for RadioFlac {}

fn le32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

// ---------------------------------------------------------------------------
// comments
// ---------------------------------------------------------------------------

/// The value after `key` ("TITLE="), case ignored in the key.
fn comment_field(c: &[u8], key: &str) -> Option<String> {
    let k = key.as_bytes();
    (c.len() > k.len() && c[..k.len()].eq_ignore_ascii_case(k)).then(|| String::from_utf8_lossy(&c[k.len()..]).into_owned())
}

/// A VORBIS_COMMENT body to "Artist - Title"; None when it names neither.
fn comments_line(p: &[u8]) -> Option<String> {
    if p.len() < 4 {
        return None;
    }
    let vendor = le32(p) as usize;
    if vendor > p.len() - 4 {
        return None;
    }
    let mut at = 4 + vendor;
    if p.len() - at < 4 {
        return None;
    }
    let count = le32(&p[at..]);
    at += 4;
    let (mut artist, mut title) = (None::<String>, None::<String>);
    for _ in 0..count {
        if p.len() - at < 4 {
            break;
        }
        let n = le32(&p[at..]) as usize;
        at += 4;
        if n > p.len() - at {
            break;
        }
        let c = &p[at..at + n];
        // The first of several with one key is the one kept.
        artist = artist.or_else(|| comment_field(c, "ARTIST="));
        title = title.or_else(|| comment_field(c, "TITLE="));
        at += n;
    }
    match (artist, title) {
        (Some(a), Some(t)) => Some(format!("{a} - {t}")),
        (a, t) => t.or(a),
    }
}

impl Inner {
    fn take_comments(&mut self, p: &[u8]) {
        if let Some(line) = comments_line(p) {
            if line != self.title {
                self.title = line;
                self.title_new = true;
            }
        }
    }

    fn source_read(&mut self, dst: &mut [u8]) -> usize {
        if self.source_ended || (self.opening && self.opening_bytes >= SEARCH_LIMIT_BYTES) {
            return 0;
        }
        let n = (self.read)(dst);
        if n == 0 {
            self.source_ended = true;
            return 0;
        }
        if self.opening {
            self.opening_bytes += n;
        }
        n
    }

    /// dr_flac takes a short read for the end: filled whole unless it ended.
    fn fill_native(&mut self, dst: &mut [u8]) -> usize {
        let mut got = 0;
        while got < dst.len() {
            let n = self.source_read(&mut dst[got..]);
            if n == 0 {
                break;
            }
            got += n;
        }
        got
    }

    // -------------------------------------------------------------------
    // Ogg
    // -------------------------------------------------------------------

    fn packet_append(&mut self, data: &[u8]) -> bool {
        if self.packet.len() + data.len() > PACKET_MAX {
            return false;
        }
        self.packet.extend_from_slice(data);
        true
    }

    /// One whole packet of the followed stream.
    fn take_packet(&mut self, p: &[u8]) {
        if is_first_packet(p) {
            // Marked last: the comments after it are read here.
            let mut header = [0u8; NATIVE_HEADER_BYTES];
            header.copy_from_slice(&p[OGG_FLAC_NATIVE_AT..OGG_FLAC_NATIVE_AT + NATIVE_HEADER_BYTES]);
            header[4] |= 0x80;
            if self.link_started {
                self.next_header = Some(header);
                self.link_ended = true;
            } else {
                self.out.extend_from_slice(&header);
                self.link_started = true;
            }
            return;
        }
        // A frame: fourteen ones and a reserved zero.
        if p.len() >= 2 && p[0] == 0xFF && p[1] & 0xFE == 0xF8 {
            if self.link_started && !self.link_ended {
                self.out.extend_from_slice(p);
            }
            return;
        }
        if p.len() >= 4 && p[0] & 0x7F == VORBIS_COMMENT {
            self.take_comments(&p[4..]);
        }
    }

    fn take_page(&mut self, page: &[u8], head: usize) {
        let kind = page[5];
        let serial = le32(&page[14..]);
        let sequence = le32(&page[18..]);
        let segs = page[26] as usize;
        let lacing: Vec<u8> = page[27..27 + segs].to_vec();
        let data = &page[head..];
        let mut gap = false;
        if kind & 0x02 != 0 {
            // A new logical stream: followed only when it is FLAC, alone in this page.
            if segs == 0 || lacing[0] == 255 || !is_first_packet(&data[..(lacing[0] as usize).min(data.len())]) {
                return;
            }
            self.serial = Some(serial);
            self.packet.clear();
            self.packet_open = false;
            self.packet_dropped = false;
        } else {
            if self.serial != Some(serial) {
                return;
            }
            gap = sequence != self.sequence.wrapping_add(1);
        }
        self.sequence = sequence;

        let mut at = 0usize;
        let mut i = 0usize;
        let continued = kind & 0x01 != 0;
        if !continued || gap {
            self.packet.clear();
            self.packet_open = false;
            self.packet_dropped = false;
        }
        if continued && !self.packet_open {
            // The start of this packet was never seen.
            while i < segs {
                at += lacing[i] as usize;
                i += 1;
                if lacing[i - 1] < 255 {
                    break;
                }
            }
        }
        while i < segs {
            let l = lacing[i] as usize;
            if !self.packet_dropped && !self.packet_append(&data[at..at + l]) {
                self.packet_dropped = true;
            }
            self.packet_open = true;
            at += l;
            if l < 255 {
                if !self.packet_dropped {
                    let packet = std::mem::take(&mut self.packet);
                    self.take_packet(&packet);
                    self.packet = packet;
                }
                self.packet.clear();
                self.packet_open = false;
                self.packet_dropped = false;
            }
            i += 1;
        }
    }

    /// Reads and takes one page; false when the source has nothing more.
    fn ogg_next_page(&mut self) -> bool {
        loop {
            let at = self.input.windows(4).position(|w| w == b"OggS");
            match at {
                // The tail could be the start of a capture pattern.
                None if self.input.len() > 3 => {
                    let keep = self.input.len() - 3;
                    self.input.drain(..keep);
                }
                Some(a) if a > 0 => {
                    self.input.drain(..a);
                }
                _ => {}
            }
            if at.is_some() && self.input.len() >= 27 {
                let head = 27 + self.input[26] as usize;
                if self.input.len() >= head {
                    let body: usize = self.input[27..head].iter().map(|&b| b as usize).sum();
                    if self.input.len() >= head + body {
                        if self.input[4] == 0 && ogg_crc_ok(&self.input[..head + body]) {
                            let page: Vec<u8> = self.input.drain(..head + body).collect();
                            self.take_page(&page, head);
                            return true;
                        }
                        // "OggS" inside other data: looked for again past it.
                        self.input.drain(..1);
                        continue;
                    }
                }
            }
            let room = OGG_PAGE_MAX - self.input.len();
            let mut buf = vec![0u8; room.min(OGG_READ_CHUNK)];
            let n = self.source_read(&mut buf);
            if n == 0 {
                return false;
            }
            self.input.extend_from_slice(&buf[..n]);
        }
    }

    fn fill_ogg(&mut self, dst: &mut [u8]) -> usize {
        let mut got = 0;
        while got < dst.len() {
            if self.out_at < self.out.len() {
                let n = (self.out.len() - self.out_at).min(dst.len() - got);
                dst[got..got + n].copy_from_slice(&self.out[self.out_at..self.out_at + n]);
                self.out_at += n;
                got += n;
                continue;
            }
            self.out.clear();
            self.out_at = 0;
            if self.link_ended || !self.ogg_next_page() {
                break;
            }
        }
        got
    }

    fn on_read(&mut self, dst: &mut [u8]) -> usize {
        if self.ogg {
            self.fill_ogg(dst)
        } else {
            self.fill_native(dst)
        }
    }
}

fn is_first_packet(p: &[u8]) -> bool {
    p.len() >= OGG_FLAC_FIRST_PACKET
        && p[0] == 0x7F
        && &p[1..5] == b"FLAC"
        && &p[OGG_FLAC_NATIVE_AT..OGG_FLAC_NATIVE_AT + 4] == b"fLaC"
        && p[13] & 0x7F == STREAMINFO
}

fn crc_table() -> &'static [u32; 256] {
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut r = (i as u32) << 24;
            for _ in 0..8 {
                r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04C1_1DB7 } else { r << 1 };
            }
            *e = r;
        }
        t
    })
}

/// Over the whole page with its own field (bytes 22..26) read as zero.
fn ogg_crc_ok(page: &[u8]) -> bool {
    let t = crc_table();
    let mut crc = 0u32;
    for (i, &b) in page.iter().enumerate() {
        let byte = if (22..26).contains(&i) { 0 } else { b };
        crc = (crc << 8) ^ t[(((crc >> 24) as u8) ^ byte) as usize];
    }
    crc == le32(&page[22..])
}

// ---------------------------------------------------------------------------
// the decoder's callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn on_read(user: *mut c_void, buf: *mut c_void, want: usize) -> usize {
    let inner = &mut *(user as *mut Inner);
    inner.on_read(std::slice::from_raw_parts_mut(buf as *mut u8, want))
}

/// Forward from where the stream is: all dr_flac asks of a stream it opens.
unsafe extern "C" fn on_seek(user: *mut c_void, offset: i32, origin: i32) -> u32 {
    if origin != DRFLAC_SEEK_CUR || offset < 0 {
        return 0;
    }
    let inner = &mut *(user as *mut Inner);
    let mut scratch = [0u8; 4096];
    let mut left = offset as usize;
    while left > 0 {
        let want = left.min(scratch.len());
        if inner.on_read(&mut scratch[..want]) != want {
            return 0;
        }
        left -= want;
    }
    1
}

unsafe extern "C" fn on_meta(user: *mut c_void, m: *mut c_void) {
    let mut data: *const c_void = std::ptr::null();
    let mut size = 0u32;
    if sonix_drflac_meta_vorbis(m, &mut data, &mut size) != 0 {
        let inner = &mut *(user as *mut Inner);
        inner.take_comments(std::slice::from_raw_parts(data as *const u8, size as usize));
    }
}

impl RadioFlac {
    /// Nothing is read until the first read().
    pub fn open(ogg: bool, read: Source) -> RadioFlac {
        RadioFlac {
            inner: Box::new(Inner {
                read,
                ogg,
                source_ended: false,
                opening: false,
                opening_bytes: 0,
                title: String::new(),
                title_new: false,
                input: Vec::with_capacity(if ogg { OGG_PAGE_MAX } else { 0 }),
                out: Vec::new(),
                out_at: 0,
                packet: Vec::new(),
                packet_open: false,
                packet_dropped: false,
                serial: None,
                sequence: 0,
                link_started: false,
                link_ended: false,
                next_header: None,
            }),
            dec: std::ptr::null_mut(),
            opened_once: false,
            rate: 0,
            channels: 0,
            bits: 0,
        }
    }

    /// A decoder on the next link, or the stream.
    fn open_decoder(&mut self) -> bool {
        let inner = &mut *self.inner;
        if inner.ogg && inner.link_ended {
            inner.link_ended = false;
            inner.link_started = false;
            if let Some(h) = inner.next_header.take() {
                inner.out.extend_from_slice(&h);
                inner.link_started = true;
            }
        }
        inner.opening = true;
        inner.opening_bytes = 0;
        let user = inner as *mut Inner as *mut c_void;
        self.dec = unsafe {
            drflac_open_with_metadata_relaxed(on_read, on_seek, None, Some(on_meta), DRFLAC_CONTAINER_NATIVE, user, std::ptr::null())
        };
        self.inner.opening = false;
        if self.dec.is_null() {
            return false;
        }
        let mut info = sonix_flac_info { channels: 0, sample_rate: 0, bits: 0, total_pcm_frames: 0 };
        unsafe { sonix_drflac_info(self.dec, &mut info) };
        if info.sample_rate == 0 || info.channels == 0 || info.channels > CHANNELS_MAX || info.bits == 0 || info.bits > 32 {
            crate::log_err!("radio: FLAC header out of range ({} Hz, {} ch, {} bits)", info.sample_rate, info.channels, info.bits);
            unsafe { drflac_close(self.dec) };
            self.dec = std::ptr::null_mut();
            return false;
        }
        crate::log_err!(
            "radio: FLAC {}{} Hz, {} ch, {} bits",
            if self.inner.ogg { "in Ogg, " } else { "" },
            info.sample_rate,
            info.channels,
            info.bits
        );
        self.rate = info.sample_rate as i32;
        self.channels = info.channels as i32;
        self.bits = info.bits as i32;
        true
    }

    /// Up to `max_frames` frames, interleaved, left-justified in 32 bits
    /// (`pcm` holds max_frames * 8). 0: ended; -1: nothing opened as FLAC.
    pub fn read(&mut self, pcm: &mut [i32], max_frames: usize) -> i32 {
        if max_frames == 0 {
            return 0;
        }
        loop {
            if self.dec.is_null() {
                if !self.open_decoder() {
                    return if self.opened_once { 0 } else { -1 };
                }
                self.opened_once = true;
            }
            let n = unsafe { drflac_read_pcm_frames_s32(self.dec, max_frames as u64, pcm.as_mut_ptr()) };
            if n > 0 {
                return n as i32;
            }
            unsafe { drflac_close(self.dec) };
            self.dec = std::ptr::null_mut();
            if !self.inner.ogg || !self.inner.link_ended {
                return 0;
            }
        }
    }

    /// What the last read returned: (rate, channels, bits).
    pub fn format(&self) -> (i32, i32, i32) {
        (self.rate, self.channels, self.bits)
    }

    /// The song the stream's comments name, once per change.
    pub fn take_title(&mut self) -> Option<String> {
        if !self.inner.title_new {
            return None;
        }
        self.inner.title_new = false;
        Some(self.inner.title.clone())
    }
}

impl Drop for RadioFlac {
    fn drop(&mut self) {
        if !self.dec.is_null() {
            unsafe { drflac_close(self.dec) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comments(vendor: &str, items: &[&str]) -> Vec<u8> {
        let mut v = (vendor.len() as u32).to_le_bytes().to_vec();
        v.extend_from_slice(vendor.as_bytes());
        v.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for i in items {
            v.extend_from_slice(&(i.len() as u32).to_le_bytes());
            v.extend_from_slice(i.as_bytes());
        }
        v
    }

    #[test]
    fn comment_lines() {
        assert_eq!(comments_line(&comments("x", &["title=Song", "ARTIST=Ann", "TITLE=Other"])).as_deref(), Some("Ann - Song"));
        assert_eq!(comments_line(&comments("x", &["ARTIST=Ann"])).as_deref(), Some("Ann"));
        assert_eq!(comments_line(&comments("x", &["GENRE=Rock"])), None);
        assert_eq!(comments_line(&[1, 0, 0]), None);
    }

    #[test]
    fn ogg_crc() {
        // A page with its own CRC filled in passes; one changed byte fails.
        let mut page = b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x01\x03abc".to_vec();
        let t = crc_table();
        let mut crc = 0u32;
        for &b in &page {
            crc = (crc << 8) ^ t[(((crc >> 24) as u8) ^ b) as usize];
        }
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        assert!(ogg_crc_ok(&page));
        page[30] ^= 1;
        assert!(!ogg_crc_ok(&page));
    }
}
