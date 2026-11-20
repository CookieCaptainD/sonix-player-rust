//! `albumart.c`: a track's cover as it is stored -- still JPEG, PNG or GIF;
//! decoding is the GUI's job. The picture inside the tags first (ID3 APIC,
//! FLAC PICTURE, Ogg METADATA_BLOCK_PICTURE/COVERART, MP4 covr, APEv2 cover,
//! the ID3 chunk of DSF/AIFF/WAV), then a cover file in the folder.
//!
//! A picture stored as it is in the file is mapped, not copied. Reading a
//! mapped page whose card was pulled raises SIGBUS; the handler puts zero
//! pages in place and marks the picture faulted ([`Art::faulted`]), so
//! whatever was made from it is thrown away.

use crate::core::utils::has_extension;
use crate::decode::format::{self, Format};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub const MAP_MAX_BYTES: usize = 32 * 1024 * 1024;
/// The largest picture copied into memory (base64, unsynchronised, unmapped).
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const CANDIDATES: usize = 2;
const PIC_TYPE_FRONT_COVER: u32 = 3;
const FLAC_MAX_BLOCKS: usize = 1024;
const APIC_HEAD_MAX: usize = 1024;

/// JPEG, PNG and GIF: what the image decoder is built with.
pub fn is_supported_image(d: &[u8]) -> bool {
    d.len() >= 12 && (d[..3] == [0xFF, 0xD8, 0xFF] || d[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] || (&d[..4] == b"GIF8" && (d[4] == b'7' || d[4] == b'9') && d[5] == b'a'))
}

#[cfg(unix)]
mod map {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
    use std::sync::{Mutex, Once};

    const LIVE_MAPS: usize = 16;

    /// `gen` is odd while a slot changes.
    struct Slot {
        gen: AtomicU32,
        lo: AtomicUsize,
        hi: AtomicUsize,
        faulted: AtomicU32,
    }

    #[allow(clippy::declare_interior_mutable_const)]
    const EMPTY: Slot = Slot { gen: AtomicU32::new(0), lo: AtomicUsize::new(0), hi: AtomicUsize::new(0), faulted: AtomicU32::new(0) };
    static SLOTS: [Slot; LIVE_MAPS] = [EMPTY; LIVE_MAPS];
    static LOCK: Mutex<()> = Mutex::new(());
    static INSTALL: Once = Once::new();
    static mut CHAINED: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::zeroed();

    extern "C" fn on_bus(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        let addr = unsafe { (*info).si_addr() } as usize;
        for s in &SLOTS {
            let gen = s.gen.load(SeqCst);
            let (lo, hi) = (s.lo.load(SeqCst), s.hi.load(SeqCst));
            if gen & 1 != 0 || gen != s.gen.load(SeqCst) {
                continue;
            }
            if lo != 0 && addr >= lo && addr < hi {
                let r = unsafe { libc::mmap(lo as *mut libc::c_void, hi - lo, libc::PROT_READ, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED, -1, 0) };
                if r != libc::MAP_FAILED {
                    s.faulted.store(1, SeqCst);
                    return;
                }
            }
        }
        // Not ours: whoever was there before.
        unsafe {
            let prev = &*std::ptr::addr_of!(CHAINED).cast::<libc::sigaction>();
            if prev.sa_flags & libc::SA_SIGINFO != 0 {
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = std::mem::transmute(prev.sa_sigaction);
                f(sig, info, ctx);
            } else if prev.sa_sigaction != libc::SIG_DFL && prev.sa_sigaction != libc::SIG_IGN {
                let f: extern "C" fn(libc::c_int) = std::mem::transmute(prev.sa_sigaction);
                f(sig);
            } else {
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
        }
    }

    fn install() {
        INSTALL.call_once(|| unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = on_bus;
            sa.sa_sigaction = handler as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGBUS, &sa, std::ptr::addr_of_mut!(CHAINED).cast());
        });
    }

    fn add(lo: usize, len: usize) -> Option<usize> {
        install();
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let i = SLOTS.iter().position(|s| s.lo.load(SeqCst) == 0)?;
        let s = &SLOTS[i];
        s.gen.fetch_add(1, SeqCst);
        s.faulted.store(0, SeqCst);
        s.lo.store(lo, SeqCst);
        s.hi.store(lo + len, SeqCst);
        s.gen.fetch_add(1, SeqCst);
        Some(i)
    }

    fn remove(i: usize) {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let s = &SLOTS[i];
        s.gen.fetch_add(1, SeqCst);
        s.lo.store(0, SeqCst);
        s.hi.store(0, SeqCst);
        s.gen.fetch_add(1, SeqCst);
    }

    pub struct Mapped {
        base: *mut libc::c_void,
        len: usize,
        at: i64,
        off: usize,
        size: usize,
        fd: OwnedFd,
        slot: usize,
    }

    // The mapping is read-only and owned by this value.
    unsafe impl Send for Mapped {}

    impl Mapped {
        /// [offset, offset+size) of `file`, mapped; None when it cannot be.
        pub fn new(file: std::fs::File, offset: u64, size: usize) -> Result<Mapped, std::fs::File> {
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if page <= 0 {
                return Err(file);
            }
            let at = offset - offset % page as u64;
            let len = (offset - at) as usize + size;
            let base = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), at as libc::off_t) };
            if base == libc::MAP_FAILED {
                return Err(file);
            }
            let Some(slot) = add(base as usize, len) else {
                unsafe { libc::munmap(base, len) };
                return Err(file);
            };
            unsafe { libc::posix_fadvise(file.as_raw_fd(), at as libc::off_t, len as libc::off_t, libc::POSIX_FADV_SEQUENTIAL) };
            Ok(Mapped { base, len, at: at as i64, off: (offset - at) as usize, size, fd: file.into(), slot })
        }

        pub fn data(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts((self.base as *const u8).add(self.off), self.size) }
        }

        pub fn faulted(&self) -> bool {
            SLOTS[self.slot].faulted.load(SeqCst) != 0
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            remove(self.slot);
            unsafe {
                libc::munmap(self.base, self.len);
                // Read once, for one decode: the pages go back now.
                libc::posix_fadvise(self.fd.as_raw_fd(), self.at as libc::off_t, self.len as libc::off_t, libc::POSIX_FADV_DONTNEED);
            }
        }
    }
}

enum Bytes {
    Owned(Vec<u8>),
    #[cfg(unix)]
    Mapped(map::Mapped),
}

/// A cover, compressed, owned or mapped.
pub struct Art(Bytes);

impl Art {
    pub fn data(&self) -> &[u8] {
        match &self.0 {
            Bytes::Owned(v) => v,
            #[cfg(unix)]
            Bytes::Mapped(m) => m.data(),
        }
    }

    /// The card went away while a mapped picture was read: what was made
    /// from it is zeros. Asked after use.
    pub fn faulted(&self) -> bool {
        match &self.0 {
            Bytes::Owned(_) => false,
            #[cfg(unix)]
            Bytes::Mapped(m) => m.faulted(),
        }
    }

    pub fn into_vec(self) -> Vec<u8> {
        match self.0 {
            Bytes::Owned(v) => v,
            #[cfg(unix)]
            Bytes::Mapped(ref m) => m.data().to_vec(),
        }
    }
}

fn owned(data: Vec<u8>) -> Option<Art> {
    (data.len() <= MAX_BYTES && is_supported_image(&data)).then_some(Art(Bytes::Owned(data)))
}

/// The picture at [offset, offset+size) of `path`: mapped, or copied when
/// mapping fails.
fn take_file_range(path: &str, offset: u64, size: usize) -> Option<Art> {
    if !(12..=MAP_MAX_BYTES).contains(&size) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    if offset + size as u64 > file.metadata().ok()?.len() {
        return None;
    }
    #[cfg(unix)]
    {
        match map::Mapped::new(file, offset, size) {
            Ok(m) => {
                if !is_supported_image(m.data()) || m.faulted() {
                    return None;
                }
                return Some(Art(Bytes::Mapped(m)));
            }
            Err(f) => file = f,
        }
    }
    if size > MAX_BYTES {
        return None;
    }
    let mut buf = vec![0u8; size];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buf).ok()?;
    owned(buf)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn syncsafe32(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7F) << 21) | ((b[1] as u32 & 0x7F) << 14) | ((b[2] as u32 & 0x7F) << 7) | (b[3] as u32 & 0x7F)
}

fn de_unsynchronise(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut r = 0;
    while r < d.len() {
        out.push(d[r]);
        if d[r] == 0xFF && r + 1 < d.len() && d[r + 1] == 0 {
            r += 1;
        }
        r += 1;
    }
    out
}

fn skip_encoded_string(d: &[u8], mut pos: usize, enc: u8) -> usize {
    if enc == 1 || enc == 2 {
        while pos + 1 < d.len() {
            if d[pos] == 0 && d[pos + 1] == 0 {
                return pos + 2;
            }
            pos += 2;
        }
        return d.len();
    }
    d[pos.min(d.len())..].iter().position(|&b| b == 0).map_or(d.len(), |z| pos + z + 1)
}

/// Where the image starts in an APIC (or v2.2 PIC) body, and the picture type.
fn apic_image_at(body: &[u8], v22: bool) -> Option<(usize, u32)> {
    if body.len() < 4 {
        return None;
    }
    let enc = body[0];
    let pos = if v22 { 4 } else { skip_encoded_string(body, 1, 0) };
    if pos >= body.len() {
        return None;
    }
    let ty = body[pos] as u32;
    let at = skip_encoded_string(body, pos + 1, enc);
    (at < body.len()).then_some((at, ty))
}

fn parse_apic_body(body: &[u8], v22: bool) -> Option<(Art, u32)> {
    let (at, ty) = apic_image_at(body, v22)?;
    owned(body[at..].to_vec()).map(|a| (a, ty))
}

/// A frame header begins at `pos`, or the tag ends or turns into padding.
fn frame_starts_at(tag: &[u8], pos: usize) -> bool {
    if pos >= tag.len() {
        return pos == tag.len();
    }
    tag[pos] == 0 || (pos + 4 <= tag.len() && tag[pos..pos + 4].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}

/// A v2.2/2.3 tag unsynchronised as a whole, read into memory.
fn read_id3v2_whole(f: &mut File, header: &[u8]) -> Option<Art> {
    let major = header[3];
    let flags = header[5];
    let size = syncsafe32(&header[6..]) as usize;
    if size < 16 || size > MAX_BYTES + 1024 * 1024 {
        return None;
    }
    let mut raw = Vec::new();
    f.take(size as u64).read_to_end(&mut raw).ok()?;
    let tag = if flags & 0x80 != 0 && major < 4 { de_unsynchronise(&raw) } else { raw };
    let mut pos = 0usize;
    if flags & 0x40 != 0 && major >= 3 && pos + 4 <= tag.len() {
        let ext = if major >= 4 { syncsafe32(&tag) } else { be32(&tag) } as usize;
        pos += if major >= 4 { ext } else { ext + 4 };
    }
    let hl = if major < 3 { 6 } else { 10 };
    let mut best: Option<(Art, u32)> = None;
    while pos + hl <= tag.len() {
        let fh = &tag[pos..];
        if fh[0] == 0 {
            break;
        }
        let (id, mut fsize, fflags) = if major < 3 {
            (&fh[..3], (fh[3] as usize) << 16 | (fh[4] as usize) << 8 | fh[5] as usize, 0u16)
        } else {
            (&fh[..4], if major >= 4 { syncsafe32(&fh[4..]) } else { be32(&fh[4..]) } as usize, (fh[8] as u16) << 8 | fh[9] as u16)
        };
        let plain = be32(&fh[4..]) as usize;
        pos += hl;
        if major >= 4 && plain != fsize && plain <= tag.len() - pos && !frame_starts_at(&tag, pos + fsize) && frame_starts_at(&tag, pos + plain) {
            fsize = plain;
        }
        if fsize == 0 || fsize > tag.len() - pos {
            break;
        }
        if (major < 3 && id == b"PIC") || (major >= 3 && id == b"APIC") {
            let body = &tag[pos..pos + fsize];
            let body = if major >= 4 && fflags & 0x0002 != 0 { de_unsynchronise(body) } else { body.to_vec() };
            if best.as_ref().is_none_or(|b| b.1 != PIC_TYPE_FRONT_COVER) {
                if let Some(p) = parse_apic_body(&body, major < 3) {
                    best = Some(p);
                }
            }
            if best.as_ref().is_some_and(|b| b.1 == PIC_TYPE_FRONT_COVER) {
                break;
            }
        }
        pos += fsize;
    }
    best.map(|b| b.0)
}

fn frame_starts_in_file(f: &mut File, end: u64, at: u64) -> bool {
    if at >= end {
        return at == end;
    }
    let n = (end - at).min(4) as usize;
    let mut id = [0u8; 4];
    if f.seek(SeekFrom::Start(at)).is_err() || f.read_exact(&mut id[..n]).is_err() {
        return false;
    }
    id[0] == 0 || (n == 4 && id.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}

/// The ID3v2 tag at the file's position: frames walked in the file, the
/// best picture mapped where it lies.
fn read_id3v2_picture(f: &mut File, path: &str) -> Option<Art> {
    let tag_at = f.stream_position().ok()?;
    let mut header = [0u8; 10];
    f.read_exact(&mut header).ok()?;
    if &header[..3] != b"ID3" {
        return None;
    }
    let major = header[3];
    let flags = header[5];
    let size = syncsafe32(&header[6..]) as u64;
    if size < 16 {
        return None;
    }
    if flags & 0x80 != 0 && major < 4 {
        return read_id3v2_whole(f, &header);
    }
    let end = tag_at + 10 + size;
    let mut pos = tag_at + 10;
    if flags & 0x40 != 0 && major >= 3 {
        let mut b = [0u8; 4];
        f.read_exact(&mut b).ok()?;
        pos += if major >= 4 { syncsafe32(&b) as u64 } else { be32(&b) as u64 + 4 };
    }
    let hl = if major < 3 { 6 } else { 10 };
    let mut best: Option<(Art, u32)> = None;
    while pos + hl as u64 <= end && best.as_ref().is_none_or(|b| b.1 != PIC_TYPE_FRONT_COVER) {
        let mut fh = [0u8; 10];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut fh[..hl]).is_err() || fh[0] == 0 {
            break;
        }
        let (pic, mut fsize, fflags) = if major < 3 {
            (&fh[..3] == b"PIC", (fh[3] as u64) << 16 | (fh[4] as u64) << 8 | fh[5] as u64, 0u16)
        } else {
            (&fh[..4] == b"APIC", if major >= 4 { syncsafe32(&fh[4..]) } else { be32(&fh[4..]) } as u64, (fh[8] as u16) << 8 | fh[9] as u16)
        };
        let body = pos + hl as u64;
        if major >= 4 {
            let plain = be32(&fh[4..]) as u64;
            if plain != fsize && plain <= end - body && !frame_starts_in_file(f, end, body + fsize) && frame_starts_in_file(f, end, body + plain) {
                fsize = plain;
            }
        }
        if fsize == 0 || fsize > end - body {
            break;
        }
        let opaque = (major == 3 && fflags & 0x00C0 != 0) || (major >= 4 && fflags & 0x000C != 0);
        if pic && !opaque {
            let (mut data_at, mut data_size) = (body, fsize);
            if major >= 4 && fflags & 0x0001 != 0 && data_size > 4 {
                data_at += 4;
                data_size -= 4;
            }
            let took = if major >= 4 && fflags & 0x0002 != 0 {
                (data_size as usize <= MAX_BYTES + 65536)
                    .then(|| {
                        let mut copy = vec![0u8; data_size as usize];
                        (f.seek(SeekFrom::Start(data_at)).is_ok() && f.read_exact(&mut copy).is_ok()).then(|| parse_apic_body(&de_unsynchronise(&copy), false)).flatten()
                    })
                    .flatten()
            } else {
                let n = (data_size as usize).min(APIC_HEAD_MAX);
                let mut head = vec![0u8; n];
                let at = (f.seek(SeekFrom::Start(data_at)).is_ok() && f.read_exact(&mut head).is_ok()).then(|| apic_image_at(&head, major < 3)).flatten();
                at.and_then(|(at, ty)| take_file_range(path, data_at + at as u64, (data_size - at as u64) as usize).map(|a| (a, ty)))
            };
            if let Some(t) = took {
                best = Some(t);
            }
        }
        pos = body + fsize;
    }
    best.map(|b| b.0)
}

fn read_mp3_embedded(path: &str) -> Option<Art> {
    read_id3v2_picture(&mut File::open(path).ok()?, path)
}

fn read_dsf_embedded(path: &str) -> Option<Art> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 28];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"DSD " {
        return None;
    }
    let tag_at = u64::from_le_bytes(head[20..28].try_into().ok()?);
    let size = f.metadata().ok()?.len();
    if tag_at == 0 || tag_at >= size {
        return None;
    }
    f.seek(SeekFrom::Start(tag_at)).ok()?;
    read_id3v2_picture(&mut f, path)
}

/// AIFF ("ID3 ") and WAV ("id3 "): a whole ID3v2 tag in a chunk.
fn read_iff_embedded(path: &str) -> Option<Art> {
    let mut f = File::open(path).ok()?;
    let mut form = [0u8; 12];
    f.read_exact(&mut form).ok()?;
    let aiff = &form[..4] == b"FORM";
    let wav = &form[..4] == b"RIFF" && &form[8..] == b"WAVE";
    if !aiff && !wav {
        return None;
    }
    let end = f.metadata().ok()?.len();
    let mut pos = 12u64;
    for _ in 0..64 {
        if pos + 8 > end {
            break;
        }
        let mut ch = [0u8; 8];
        f.seek(SeekFrom::Start(pos)).ok()?;
        f.read_exact(&mut ch).ok()?;
        let size = if aiff { be32(&ch[4..]) } else { u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) } as u64;
        if &ch[..4] == b"ID3 " || &ch[..4] == b"id3 " {
            return read_id3v2_picture(&mut f, path);
        }
        pos += 8 + size + (size & 1);
    }
    None
}

/// FLAC PICTURE blocks walked here: the fields in front read, the image
/// mapped. The front cover wins; else the last usable one.
fn read_flac_embedded(path: &str) -> Option<Art> {
    let mut f = File::open(path).ok()?;
    let mut pos = 0u64;
    let mut head = [0u8; 10];
    if f.read_exact(&mut head).is_ok() && &head[..3] == b"ID3" {
        pos = 10 + syncsafe32(&head[6..]) as u64 + if head[5] & 0x10 != 0 { 10 } else { 0 };
    }
    let mut magic = [0u8; 4];
    f.seek(SeekFrom::Start(pos)).ok()?;
    f.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    pos += 4;
    let mut best: Option<(Art, u32)> = None;
    for _ in 0..FLAC_MAX_BLOCKS {
        let mut bh = [0u8; 4];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut bh).is_err() {
            break;
        }
        let last = bh[0] & 0x80 != 0;
        let ty = bh[0] & 0x7F;
        let len = (bh[1] as u64) << 16 | (bh[2] as u64) << 8 | bh[3] as u64;
        let body = pos + 4;
        if ty == 6 && best.as_ref().is_none_or(|b| b.1 != PIC_TYPE_FRONT_COVER) && len >= 32 {
            let mut rd = |at: u64| -> Option<u32> {
                let mut b = [0u8; 4];
                f.seek(SeekFrom::Start(at)).ok()?;
                f.read_exact(&mut b).ok()?;
                Some(be32(&b))
            };
            let found = (|| {
                let ptype = rd(body)?;
                let mime = rd(body + 4)? as u64;
                if mime > len {
                    return None;
                }
                let mut at = body + 8 + mime;
                let desc = rd(at)? as u64;
                if desc > len {
                    return None;
                }
                at += 4 + desc + 16;
                let dlen = rd(at)? as u64;
                at += 4;
                if at + dlen > body + len {
                    return None;
                }
                take_file_range(path, at, dlen as usize).map(|a| (a, ptype))
            })();
            if found.is_some() {
                best = found;
            }
        }
        pos = body + len;
        if last {
            break;
        }
    }
    best.map(|b| b.0)
}

fn base64_value(c: u8) -> Option<u32> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    } as u32)
}

/// A base64 value decoded as it is read.
struct B64<'a> {
    v: &'a mut super::oggtags::Value,
    inbuf: Vec<u8>,
    have: usize,
    used: usize,
    accum: u32,
    bits: i32,
    end: bool,
}

impl B64<'_> {
    fn read(&mut self, mut dst: Option<&mut [u8]>, n: usize) -> usize {
        let mut done = 0;
        while done < n {
            if self.bits >= 8 {
                self.bits -= 8;
                if let Some(d) = dst.as_deref_mut() {
                    d[done] = (self.accum >> self.bits) as u8;
                }
                done += 1;
                continue;
            }
            if self.used == self.have {
                self.have = if self.end { 0 } else { self.v.read(&mut self.inbuf) };
                self.used = 0;
                if self.have == 0 {
                    self.end = true;
                    break;
                }
            }
            let c = self.inbuf[self.used];
            self.used += 1;
            if let Some(v) = base64_value(c) {
                self.accum = ((self.accum << 6) | v) & 0xFFFFFF;
                self.bits += 6;
            }
        }
        done
    }

    fn be32(&mut self) -> Option<u32> {
        let mut b = [0u8; 4];
        (self.read(Some(&mut b), 4) == 4).then(|| be32(&b))
    }

    fn skip(&mut self, n: usize) -> bool {
        self.read(None, n) == n
    }
}

/// METADATA_BLOCK_PICTURE (a FLAC PICTURE block) or COVERART (the image),
/// base64; decoded into memory.
fn read_ogg_embedded(path: &str) -> Option<Art> {
    let mut best: Option<(Art, u32)> = None;
    let mut large = |key: &[u8], len: u32, v: &mut super::oggtags::Value| -> bool {
        if !super::oggtags::key_is_picture(key) {
            return true;
        }
        let block = key.len() == 22;
        let mut b = B64 { v, inbuf: vec![0u8; 4096], have: 0, used: 0, accum: 0, bits: 0, end: false };
        let mut ty = 0xFF;
        let mut size = (len / 4 * 3) as usize;
        if block {
            let (Some(t), Some(mime)) = (b.be32(), b.be32()) else { return true };
            ty = t;
            if !b.skip(mime as usize) {
                return true;
            }
            let Some(desc) = b.be32() else { return true };
            if !b.skip(desc as usize) || !b.skip(16) {
                return true;
            }
            let Some(s) = b.be32() else { return true };
            size = s as usize;
        }
        if size == 0 || size > MAX_BYTES {
            return true;
        }
        let mut data = vec![0u8; size];
        let got = b.read(Some(&mut data), size);
        if block && got != size {
            return true;
        }
        data.truncate(got);
        if let Some(a) = owned(data) {
            best = Some((a, ty));
        }
        best.as_ref().is_none_or(|b| b.1 != PIC_TYPE_FRONT_COVER)
    };
    super::oggtags::walk(path, 0, None, Some(&mut large));
    best.map(|b| b.0)
}

#[cfg(unix)]
fn read_apev2_embedded(path: &str) -> Option<Art> {
    let (at, size) = crate::decode::apedec::cover_at(path)?;
    take_file_range(path, at as u64, size as usize)
}

#[cfg(not(unix))]
fn read_apev2_embedded(_: &str) -> Option<Art> {
    None
}

fn read_mp4_embedded(path: &str) -> Option<Art> {
    let (offset, size, _png) = crate::decode::mp4::Mp4::open(path)?.cover_art()?;
    // Checked like every format: a covr may hold a BMP or be mis-sized.
    take_file_range(path, offset, size as usize)
}

fn read_embedded(path: &str) -> Option<Art> {
    match format::detect(path) {
        Format::Mp3 | Format::AacAdts => read_mp3_embedded(path),
        Format::Flac => read_flac_embedded(path),
        Format::OggVorbis | Format::Opus => read_ogg_embedded(path),
        Format::AacMp4 | Format::AlacMp4 => read_mp4_embedded(path),
        Format::WavPack | Format::Ape => read_apev2_embedded(path),
        Format::Dsd => has_extension(path, ".dsf").then(|| read_dsf_embedded(path)).flatten(),
        Format::Sndfile => [".aif", ".aiff", ".aifc"].iter().any(|e| has_extension(path, e)).then(|| read_iff_embedded(path)).flatten(),
        _ => has_extension(path, ".wav").then(|| read_iff_embedded(path)).flatten(),
    }
}

const COVER_BASENAMES: [&str; 8] = ["cover", "folder", "front", "albumart", "albumartsmall", "album", "artwork", "thumb"];

fn is_image_name(n: &str) -> bool {
    has_extension(n, ".jpg") || has_extension(n, ".jpeg") || has_extension(n, ".png")
}

fn stem(name: &str) -> &str {
    name.rfind('.').map_or(name, |d| &name[..d])
}

fn cover_name_rank(name: &str) -> Option<usize> {
    let s = stem(name);
    is_image_name(name).then(|| COVER_BASENAMES.iter().position(|b| b.eq_ignore_ascii_case(s))).flatten()
}

fn named_after(name: &str, s: Option<&str>) -> bool {
    s.is_some_and(|s| !s.is_empty() && stem(name).eq_ignore_ascii_case(s))
}

/// The cover file in `dir`: the track's own name, the folder's name, the
/// generic names, else the folder's only image.
pub fn find_cover_file(dir: &str, audio_stem: Option<&str>) -> Option<String> {
    let dir_stem = dir.rsplit('/').next().unwrap_or(dir);
    let mut best: Option<(usize, String)> = None;
    let mut only = None;
    let mut count = 0;
    for de in std::fs::read_dir(dir).ok()?.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !is_image_name(&name) {
            continue;
        }
        count += 1;
        if count == 1 {
            only = Some(name.clone());
        }
        let rank = if named_after(&name, audio_stem) {
            0
        } else if named_after(&name, Some(dir_stem)) {
            1
        } else if let Some(g) = cover_name_rank(&name) {
            2 + g
        } else {
            continue;
        };
        if best.as_ref().is_none_or(|b| rank < b.0) {
            best = Some((rank, name));
            if rank == 0 {
                break;
            }
        }
    }
    let name = best.map(|b| b.1).or_else(|| (count == 1).then_some(only).flatten())?;
    Some(format!("{dir}/{name}"))
}

fn read_whole_file(path: &str) -> Option<Art> {
    let size = crate::core::utils::file_size(path).filter(|&s| s > 0)?;
    take_file_range(path, 0, size as usize)
}

/// The alphabetically first track that can carry a picture.
fn find_first_track(dir: &str) -> Option<String> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.') && (format::detect(n) != Format::Unknown || has_extension(n, ".wav")))
        .min_by_key(|n| n.to_ascii_lowercase())
}

/// For a folder: 0 the cover file, 1 the first track's picture.
pub fn load_dir_candidate(dir: &str, index: usize) -> Option<Art> {
    match index {
        0 => find_cover_file(dir, None).and_then(|p| read_whole_file(&p)),
        1 => find_first_track(dir).and_then(|t| read_embedded(&format!("{dir}/{t}"))),
        _ => None,
    }
}

pub fn load_for_dir(dir: &str) -> Option<Art> {
    (0..CANDIDATES).find_map(|i| load_dir_candidate(dir, i))
}

/// For a track: 0 the embedded picture, 1 a cover file beside it. A CUE
/// track asks about the file the sheet cuts up; a path that is a picture is
/// the artwork.
pub fn load_candidate(path: &str, index: usize) -> Option<Art> {
    if index >= CANDIDATES {
        return None;
    }
    let (sheet, track) = super::cue::split_path(path);
    if track > 0 {
        let cue = super::cue::parse(sheet)?;
        return load_candidate(&cue.audio_path, index);
    }
    if is_image_name(path) {
        return (index == 0).then(|| read_whole_file(path)).flatten();
    }
    if index == 0 {
        return read_embedded(path);
    }
    let (dir, file) = match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(s) => (&path[..s], &path[s + 1..]),
        None => (".", path),
    };
    let st = stem(file);
    find_cover_file(dir, (st.len() < 256).then_some(st)).and_then(|p| read_whole_file(&p))
}

pub fn load_for_file(path: &str) -> Option<Art> {
    (0..CANDIDATES).find_map(|i| load_candidate(path, i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{flacmeta, id3chap};

    fn jpeg(n: usize) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0];
        j.resize(n, 7);
        j
    }

    #[test]
    fn embedded_and_folder() {
        let dir = std::env::temp_dir().join(format!("sonix-art-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        // MP3 with a back cover, then a front cover.
        let mut back = b"\0image/jpeg\0\x04\0".to_vec();
        back.extend(jpeg(40));
        let mut front = b"\0image/jpeg\0\x03desc\0".to_vec();
        let fj = jpeg(5000);
        front.extend(&fj);
        let mut mp3 = id3chap::build_tag(3, &[(b"APIC", back), (b"APIC", front)]);
        mp3.extend_from_slice(&[0xFF, 0xFB, 0x90, 0, 0, 0, 0, 0]);
        std::fs::write(dir.join("01 song.mp3"), &mp3).unwrap();
        let a = load_for_file(&format!("{d}/01 song.mp3")).unwrap();
        assert_eq!(a.data(), &fj[..]);
        assert!(!a.faulted());
        // FLAC PICTURE.
        let pj = jpeg(300);
        let mut pic = 3u32.to_be_bytes().to_vec();
        pic.extend_from_slice(&10u32.to_be_bytes());
        pic.extend_from_slice(b"image/jpeg");
        pic.extend_from_slice(&0u32.to_be_bytes());
        pic.extend_from_slice(&[0; 16]);
        pic.extend_from_slice(&(pj.len() as u32).to_be_bytes());
        pic.extend(&pj);
        std::fs::write(dir.join("02 x.flac"), flacmeta::build(&[(0, vec![0; 34]), (6, pic)])).unwrap();
        assert_eq!(load_candidate(&format!("{d}/02 x.flac"), 0).unwrap().into_vec(), pj);
        // Folder: a generic name, then the track's own name wins.
        std::fs::write(dir.join("cover.jpg"), jpeg(20)).unwrap();
        std::fs::write(dir.join("03 y.png"), b"\x89PNG\r\n\x1a\n0000000").unwrap();
        assert_eq!(find_cover_file(&d, Some("03 y")).as_deref(), Some(format!("{d}/03 y.png").as_str()));
        assert_eq!(load_candidate(&format!("{d}/09 z.ogg"), 1).unwrap().data().len(), 20);
        assert!(load_dir_candidate(&d, 0).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
