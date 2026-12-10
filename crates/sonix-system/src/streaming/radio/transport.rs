//! radio.c, the transport: one thread pulls the stream into a buffer of a few
//! seconds, the playing thread decodes out of it (MP3 via minimp3, AAC via
//! fdk-aac, FLAC via radioflac, HLS segments via net::hls) and writes to
//! audio::external. Every start has a generation; a superseded thread stops
//! at its next step, and a new one starts only after the old one is joined.

use super::{onair_clean, station_problem, store, Now, Station};
use crate::audio::{eq, external, player, swvolume};
use crate::core::lang::{tr, trf};
use crate::decode::aacdec::AacDec;
use crate::net::hls::{self, Hls};
use crate::net::http::{self, Stream, Waker};
use crate::streaming::radioflac::RadioFlac;
use sonix_ffi::dr::{sonix_mp3dec_decode, sonix_mp3dec_free, sonix_mp3dec_new};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Connected and nothing decodable this long: the format, usually.
const SILENCE_TIMEOUT_SECS: u64 = 12;
const IN_BUFFER: usize = 32768;
const AAC_FRAME: usize = 2048;
const PCM_CAPACITY: usize = AAC_FRAME * 8;
const MAX_RETRIES: i32 = 4;
/// Six seconds at 320 kbps.
const BUFFER_BYTES: usize = 256 * 1024;
const FLAC_BUFFER_BYTES: usize = 2 * 1024 * 1024;
const PREFILL_BYTES: usize = 96 * 1024;
const PREFILL_MS: u32 = 3000;
const FLAC_PREFILL_MS: u32 = 2000;
const TITLE_MARKS: usize = 4;
/// minimp3 must see the next header before it trusts a frame.
const DECODE_SLACK: usize = 4096;
const FLAC_CHUNK: usize = PCM_CAPACITY / 8;
const PLAYLIST_MAX_HOPS: i32 = 3;
const PLAYLIST_MAX_BYTES: usize = 64 * 1024;
const ADTS_CHAIN_PROOF: usize = 3;

// ---------------------------------------------------------------------------
// what is playing
// ---------------------------------------------------------------------------

struct NowState {
    now: Now,
    station: Station,
    serial: u32,
    favicon_file: String,
}

static NOW: Mutex<NowState> = Mutex::new(NowState {
    now: Now {
        active: false,
        connecting: false,
        playing: false,
        station: String::new(),
        title: String::new(),
        cover_path: String::new(),
        error: String::new(),
        bitrate: 0,
        sample_rate: 0,
        channels: 0,
        codec: String::new(),
        bits: 0,
    },
    station: Station {
        uuid: String::new(),
        name: String::new(),
        url: String::new(),
        favicon: String::new(),
        country: String::new(),
        tags: String::new(),
        codec: String::new(),
        bitrate: 0,
    },
    serial: 0,
    favicon_file: String::new(),
});

fn now() -> MutexGuard<'static, NowState> {
    NOW.lock().unwrap_or_else(|e| e.into_inner())
}

/// Changes the state and bumps the serial.
fn touch(f: impl FnOnce(&mut Now)) {
    let mut n = now();
    f(&mut n.now);
    n.serial = n.serial.wrapping_add(1);
}

fn fail(error: &str) {
    touch(|n| {
        n.error = error.to_string();
        n.playing = false;
        n.connecting = false;
    });
}

static GENERATION: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
/// The live connection's waker and HLS abort flag: a stop shakes them.
static LIVE: Mutex<(Option<Waker>, Option<Arc<AtomicBool>>)> = Mutex::new((None, None));

fn still_mine(mine: u32) -> bool {
    GENERATION.load(Relaxed) == mine
}

fn live() -> MutexGuard<'static, (Option<Waker>, Option<Arc<AtomicBool>>)> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// playlists
// ---------------------------------------------------------------------------

fn path_part(url: &str) -> &str {
    &url[..url.find(['?', '#']).unwrap_or(url.len())]
}

fn ends_with_ci(s: &str, ext: &str) -> bool {
    s.len() >= ext.len() && s.as_bytes()[s.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
}

/// .m3u8 is HLS: a different transport, not a playlist.
fn url_is_hls(url: &str) -> bool {
    ends_with_ci(path_part(url), ".m3u8")
}

fn url_is_playlist(url: &str) -> bool {
    [".pls", ".m3u", ".asx", ".xspf"].iter().any(|e| ends_with_ci(path_part(url), e))
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    hay.to_ascii_lowercase().contains(needle)
}

fn content_type_is_playlist(ct: &str) -> bool {
    ["mpegurl", "scpls", "pls", "xspf", "ms-asf"].iter().any(|n| contains_ci(ct, n))
}

/// The first address on any line (.pls File1=, .m3u lines, even .asx/.xspf).
pub(super) fn playlist_first_url(text: &str) -> Option<String> {
    for line in text.split(['\r', '\n']) {
        let line = line.trim_matches([' ', '\t']);
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        let Some(at) = lower.find("http://").into_iter().chain(lower.find("https://")).min() else { continue };
        let url: String = line[at..].chars().take_while(|c| !matches!(c, '"' | '\'' | '<' | '>' | ' ')).collect();
        if !url.is_empty() && url.len() < super::URL_MAX {
            return Some(url);
        }
    }
    None
}

/// Replaces a playlist address with what it points at; Err(why) only for
/// what is known not to play. Ok(true) when it is HLS.
fn resolve_playlist(url: &mut String) -> Result<bool, String> {
    for _ in 0..PLAYLIST_MAX_HOPS {
        if url_is_hls(url) {
            return Ok(true);
        }
        if !url_is_playlist(url) {
            return Ok(false);
        }
        let Some(text) = http::get(url, PLAYLIST_MAX_BYTES, 10) else {
            crate::log_info!("radio: playlist {url} could not be downloaded, trying it as a stream");
            return Ok(false);
        };
        let Some(next) = playlist_first_url(&String::from_utf8_lossy(&text)) else {
            return Err(tr("radio_playlist_empty"));
        };
        crate::log_info!("radio: playlist -> {next}");
        *url = next;
    }
    Err(tr("radio_playlist_loop"))
}

// ---------------------------------------------------------------------------
// the network buffer
// ---------------------------------------------------------------------------

enum Source {
    Http(Stream),
    Hls(Hls),
}

struct BufState {
    data: Vec<u8>,
    head: usize,
    level: usize,
    written: i64,
    taken: i64,
    ended: bool,
    stop: bool,
    marks: VecDeque<(i64, String)>,
}

struct Buffer {
    s: Mutex<BufState>,
    filled: Condvar,
    drained: Condvar,
}

/// The buffer and the thread filling it, which owns the source.
struct Filler {
    buf: Arc<Buffer>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Buffer {
    fn lock(&self) -> MutexGuard<'_, BufState> {
        self.s.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn fill_main(buf: Arc<Buffer>, mut source: Source) {
    loop {
        let (tail, want) = {
            let mut b = buf.lock();
            while !b.stop && b.level >= b.data.len() {
                b = buf.drained.wait(b).unwrap_or_else(|e| e.into_inner());
            }
            if b.stop {
                return;
            }
            let cap = b.data.len();
            let tail = (b.head + b.level) % cap;
            (tail, (cap - b.level).min(cap - tail))
        };
        // Outside the lock: only this thread writes, into space already passed.
        let mut chunk = vec![0u8; want];
        let got = match &mut source {
            Source::Http(s) => s.read(&mut chunk).max(0) as usize,
            Source::Hls(h) => h.read(&mut chunk).max(0) as usize,
        };
        let mut b = buf.lock();
        if got > 0 {
            b.data[tail..tail + got].copy_from_slice(&chunk[..got]);
            b.level += got;
            b.written += got as i64;
            // A title is placed at the position the bytes carrying it arrived.
            if let Source::Http(s) = &mut source {
                if s.title_changed {
                    s.title_changed = false;
                    if b.marks.len() >= TITLE_MARKS {
                        b.marks.pop_back(); // the newest will still be right
                    }
                    let at = b.written;
                    b.marks.push_back((at, s.stream_title.clone()));
                }
            }
            buf.filled.notify_one();
            continue;
        }
        b.ended = true;
        buf.filled.notify_all();
        return;
    }
}

impl Filler {
    fn start(source: Source, capacity: usize) -> Option<Filler> {
        let buf = Arc::new(Buffer {
            s: Mutex::new(BufState {
                data: vec![0u8; capacity],
                head: 0,
                level: 0,
                written: 0,
                taken: 0,
                ended: false,
                stop: false,
                marks: VecDeque::new(),
            }),
            filled: Condvar::new(),
            drained: Condvar::new(),
        });
        let b2 = buf.clone();
        match std::thread::Builder::new().name("radio fill".into()).spawn(move || fill_main(b2, source)) {
            Ok(t) => Some(Filler { buf, thread: Mutex::new(Some(t)) }),
            Err(_) => {
                crate::log_err!("radio: no thread for the buffer");
                None
            }
        }
    }

    /// What has been gathered; blocks only when there is nothing. 0: ended.
    fn read(&self, dst: &mut [u8]) -> usize {
        let mut b = self.buf.lock();
        while b.level == 0 && !b.ended && !b.stop {
            b = self.buf.filled.wait(b).unwrap_or_else(|e| e.into_inner());
        }
        let n = b.level.min(dst.len());
        if n > 0 {
            let cap = b.data.len();
            let first = n.min(cap - b.head);
            dst[..first].copy_from_slice(&b.data[b.head..b.head + first]);
            dst[first..n].copy_from_slice(&b.data[..n - first]);
            b.head = (b.head + n) % cap;
            b.level -= n;
            b.taken += n as i64;
            self.buf.drained.notify_one();
        }
        n
    }

    /// The announcement the decoder has now reached.
    fn take_title(&self) -> Option<String> {
        let mut b = self.buf.lock();
        if b.marks.front().is_some_and(|(at, _)| b.taken >= *at) {
            return b.marks.pop_front().map(|(_, t)| t);
        }
        None
    }

    fn capacity(&self) -> usize {
        self.buf.lock().data.len()
    }

    /// The reserve the station plays from: `bytes`, `ms` at most.
    fn prefill(&self, mine: u32, bytes: usize, ms: u32) {
        let mut waited = 0;
        let level = loop {
            let (level, ended) = {
                let b = self.buf.lock();
                (b.level, b.ended)
            };
            if ended || level >= bytes || waited >= ms || !still_mine(mine) {
                break level;
            }
            std::thread::sleep(Duration::from_millis(50));
            waited += 50;
        };
        crate::log_info!("radio: {} KB buffered before the first frame", level / 1024);
    }

    /// Down and joined (the waker or abort flag shakes a blocked read first).
    fn stop(&self) {
        {
            let mut b = self.buf.lock();
            b.stop = true;
        }
        self.buf.filled.notify_all();
        self.buf.drained.notify_all();
        {
            let l = live();
            if let Some(w) = &l.0 {
                w.wake();
            }
            if let Some(a) = &l.1 {
                a.store(true, Relaxed);
            }
        }
        if let Some(t) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// the favicon
// ---------------------------------------------------------------------------

fn is_png(b: &[u8]) -> bool {
    b.len() >= 8 && b.starts_with(b"\x89PNG")
}

/// The biggest PNG inside a Windows icon: (offset, size).
fn ico_png(b: &[u8]) -> Option<(usize, usize)> {
    if b.len() < 6 || b[..4] != [0, 0, 1, 0] {
        return None;
    }
    let count = b[4] as usize | (b[5] as usize) << 8;
    let mut best: Option<(usize, usize)> = None;
    for i in 0..count {
        if 6 + (i + 1) * 16 > b.len() {
            break;
        }
        let e = &b[6 + i * 16..];
        let le = |p: &[u8]| u32::from_le_bytes([p[0], p[1], p[2], p[3]]) as usize;
        let (bytes, offset) = (le(&e[8..]), le(&e[12..]));
        if offset < b.len() && bytes <= b.len() - offset && bytes > best.map_or(0, |x| x.1) && is_png(&b[offset..offset + bytes]) {
            best = Some((offset, bytes));
        }
    }
    best
}

/// The station's icon to /tmp, named by its address; best effort.
fn fetch_favicon(url: &str) {
    let lower = url.to_ascii_lowercase();
    let secure = lower.starts_with("https://");
    if url.is_empty() || (!secure && !lower.starts_with("http://")) || (secure && !crate::net::tls::available()) {
        return;
    }
    let Some(body) = http::get(url, 2 * 1024 * 1024, 8).filter(|b| b.len() >= 64) else { return };
    // The bytes decide, not the name.
    let (ext, at, size) = if is_png(&body) {
        (".png", 0, body.len())
    } else if body.starts_with(&[0xFF, 0xD8]) {
        (".jpg", 0, body.len())
    } else if body.starts_with(b"GIF8") {
        (".png", 0, body.len())
    } else if let Some((at, size)) = ico_png(&body) {
        (".png", at, size)
    } else {
        return;
    };
    let mut hash: u32 = 2166136261;
    for b in url.bytes() {
        hash = (hash ^ b as u32).wrapping_mul(16777619);
    }
    let path = format!("/tmp/sonix-radio-cover-{hash:08x}{ext}");
    if std::fs::write(&path, &body[at..at + size]).is_ok() {
        let mut n = now();
        if !n.favicon_file.is_empty() && n.favicon_file != path {
            let _ = std::fs::remove_file(&n.favicon_file);
        }
        n.favicon_file = path.clone();
        n.now.cover_path = path;
        n.serial = n.serial.wrapping_add(1);
    }
}

// ---------------------------------------------------------------------------
// output
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Out {
    open: bool,
    rate: i32,
    /// What the stream is, not what the card was opened as.
    channels: i32,
    bits: i32,
}

fn bytes_of<T>(v: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

/// Opens (always stereo: a mono stream to a DAC that refuses mono plays
/// at double speed) or reopens on a change; false when the card refuses.
fn open_out(out: &mut Out, rate: i32, channels: i32, bits: i32, kbps: i32, codec: &str) -> bool {
    if out.open && out.rate == rate && out.channels == channels && out.bits == bits {
        return true;
    }
    if out.open {
        external::end();
    }
    *out = Out { open: external::begin(rate as u32, 2, bits as u32), rate, channels, bits };
    if !out.open {
        crate::log_err!("radio: cannot open the output at {rate} Hz{}", if bits == 32 { ", 32 bit" } else { "" });
        return false;
    }
    touch(|n| {
        n.sample_rate = rate;
        n.channels = channels;
        if kbps > 0 {
            n.bitrate = kbps;
        }
        n.codec = codec.to_string();
        n.connecting = false;
        n.playing = true;
    });
    true
}

/// To two channels: mono widened, more folded (even left, odd right).
fn to_stereo<T: Copy + Into<i64>>(pcm: &[T], frames: usize, channels: usize, from: impl Fn(i64) -> T) -> Vec<T> {
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        if channels == 1 {
            out.push(pcm[i]);
            out.push(pcm[i]);
        } else {
            let pairs = (channels / 2) as i64;
            let (mut l, mut r) = (0i64, 0i64);
            for c in 0..channels / 2 {
                l += pcm[i * channels + 2 * c].into();
                r += pcm[i * channels + 2 * c + 1].into();
            }
            out.push(from(l / pairs));
            out.push(from(r / pairs));
        }
    }
    out
}

/// The EQ chain a track goes through, then the blocking write that paces
/// the loop.
fn push_pcm(out: &mut Out, pcm: &mut [i16], frames: usize, rate: i32, channels: i32, kbps: i32, codec: &str) -> bool {
    if frames == 0 || rate <= 0 || channels <= 0 {
        return true;
    }
    if !open_out(out, rate, channels, 16, kbps, codec) {
        return false;
    }
    if channels == 2 {
        let s = &mut pcm[..frames * 2];
        eq::process(s, 2, rate);
        if swvolume::active() {
            swvolume::apply_s16(s);
        }
        external::write(bytes_of(s), frames);
    } else {
        let mut s = to_stereo(pcm, frames, channels as usize, |v| v as i16);
        eq::process(&mut s, 2, rate);
        if swvolume::active() {
            swvolume::apply_s16(&mut s);
        }
        external::write(bytes_of(&s), frames);
    }
    true
}

fn push_pcm32(out: &mut Out, pcm: &mut [i32], frames: usize, rate: i32, channels: i32, codec: &str) -> bool {
    if frames == 0 || rate <= 0 || channels <= 0 {
        return true;
    }
    if !open_out(out, rate, channels, 32, 0, codec) {
        return false;
    }
    if channels == 2 {
        let s = &mut pcm[..frames * 2];
        eq::process_s32(s, 2, rate);
        if swvolume::active() {
            swvolume::apply_s32(s);
        }
        external::write(bytes_of(s), frames);
    } else {
        let mut s = to_stereo(pcm, frames, channels as usize, |v| v as i32);
        eq::process_s32(&mut s, 2, rate);
        if swvolume::active() {
            swvolume::apply_s32(&mut s);
        }
        external::write(bytes_of(&s), frames);
    }
    true
}

// ---------------------------------------------------------------------------
// which decoder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Codec {
    Unknown,
    Mp3,
    Aac,
    Flac,
    OggFlac,
}

fn codec_label(c: Codec) -> &'static str {
    match c {
        Codec::Mp3 => "MP3",
        Codec::Aac => "AAC",
        Codec::Flac => "FLAC",
        Codec::OggFlac => "Ogg FLAC",
        Codec::Unknown => "nothing",
    }
}

pub(super) fn codec_from_content_type(ct: &str) -> Codec {
    if contains_ci(ct, "flac") {
        Codec::Flac
    } else if contains_ci(ct, "aac") || contains_ci(ct, "mp4a") {
        Codec::Aac
    } else if contains_ci(ct, "mpeg") || contains_ci(ct, "mp3") {
        Codec::Mp3
    } else {
        Codec::Unknown
    }
}

fn skip_id3(d: &[u8]) -> usize {
    let mut off = 0;
    while off + 10 <= d.len() && &d[off..off + 3] == b"ID3" {
        let size = (d[off + 6] as usize & 0x7F) << 21 | (d[off + 7] as usize & 0x7F) << 14 | (d[off + 8] as usize & 0x7F) << 7 | (d[off + 9] as usize & 0x7F);
        if off + 10 + size > d.len() {
            break;
        }
        off += 10 + size;
    }
    off
}

/// An ADTS header at `off` and the length it declares; 0 when none.
fn adts_frame_len(d: &[u8], off: usize) -> usize {
    if off + 7 > d.len() || d[off] != 0xFF || d[off + 1] & 0xF6 != 0xF0 || (d[off + 2] >> 2) & 0x0F > 12 {
        return 0;
    }
    let len = ((d[off + 3] as usize & 0x03) << 11) | (d[off + 4] as usize) << 3 | (d[off + 5] as usize >> 5) & 0x07;
    if len >= 7 {
        len
    } else {
        0
    }
}

/// AAC only with a chain of frames, each length landing on the next.
pub(super) fn bytes_look_like_adts(d: &[u8]) -> bool {
    (skip_id3(d)..d.len().saturating_sub(6)).filter(|&o| d[o] == 0xFF).any(|start| {
        let (mut off, mut seen) = (start, 0);
        while seen < ADTS_CHAIN_PROOF {
            let l = adts_frame_len(d, off);
            if l == 0 {
                break;
            }
            seen += 1;
            off += l;
        }
        seen >= ADTS_CHAIN_PROOF
    })
}

pub(super) fn bytes_look_like_flac(d: &[u8]) -> Codec {
    let off = skip_id3(d);
    if d.len() >= off + 4 && &d[off..off + 4] == b"fLaC" {
        return Codec::Flac;
    }
    if d.len() >= 27 && d.starts_with(b"OggS") {
        let p = 27 + d[26] as usize;
        if p + 5 <= d.len() && d[p] == 0x7F && &d[p + 1..p + 5] == b"FLAC" {
            return Codec::OggFlac;
        }
    }
    Codec::Unknown
}

/// Only decides how big a buffer the connection gets.
fn stream_may_be_flac(url: &str, ct: &str) -> bool {
    contains_ci(url, "flac") || contains_ci(ct, "flac") || contains_ci(ct, "ogg") || contains_ci(&now().station.codec, "flac")
}

struct Mp3Dec(*mut c_void);

impl Mp3Dec {
    fn new() -> Mp3Dec {
        Mp3Dec(unsafe { sonix_mp3dec_new() })
    }
    /// (samples per channel, bytes consumed, rate, channels, kbps).
    fn decode(&mut self, data: &[u8], pcm: &mut [i16]) -> (usize, usize, i32, i32, i32) {
        let (mut fb, mut rate, mut ch, mut kbps) = (0, 0, 0, 0);
        let n = unsafe { sonix_mp3dec_decode(self.0, data.as_ptr(), data.len() as i32, pcm.as_mut_ptr(), &mut fb, &mut rate, &mut ch, &mut kbps) };
        (n.max(0) as usize, fb.max(0) as usize, rate, ch, kbps)
    }
}

impl Drop for Mp3Dec {
    fn drop(&mut self) {
        unsafe { sonix_mp3dec_free(self.0) };
    }
}

fn show_title(t: String) {
    let cleaned = onair_clean(&t);
    touch(|n| n.title = cleaned);
}

// ---------------------------------------------------------------------------
// HLS
// ---------------------------------------------------------------------------

/// True when done (stopped, or the format: nothing to retry).
fn play_hls(url: &str, mine: u32) -> bool {
    crate::log_err!("radio: {url} is HLS, opening the segmented transport");
    let h = match Hls::open(url) {
        Ok(Some(h)) => h,
        Ok(None) => {
            fail(&tr("radio_unreadable"));
            return true;
        }
        Err(why) => {
            fail(&if why.is_empty() { tr("radio_unreadable") } else { why });
            return true;
        }
    };
    if !still_mine(mine) {
        return true;
    }
    let codec = h.codec();
    live().1 = Some(h.abort_handle());
    let mut aac = None;
    if codec == hls::Codec::Aac {
        aac = AacDec::open_adts();
        if aac.is_none() {
            fail(&tr("radio_aac_unsupported"));
            live().1 = None;
            return true;
        }
    }
    let Some(filler) = Filler::start(Source::Hls(h), BUFFER_BYTES) else {
        live().1 = None;
        return !still_mine(mine);
    };
    filler.prefill(mine, PREFILL_BYTES, PREFILL_MS);

    let mut out = Out::default();
    let (mut clean, mut ever) = (false, false);
    let mut input = vec![0u8; IN_BUFFER];
    let mut pcm = vec![0i16; PCM_CAPACITY];
    let mut have = 0;
    let mut mp3 = Mp3Dec::new();
    while still_mine(mine) {
        if have < IN_BUFFER {
            let got = filler.read(&mut input[have..]);
            if got == 0 {
                break; // ended or aborted
            }
            have += got;
        }
        if !still_mine(mine) {
            clean = true;
            break;
        }
        let (mut consumed, mut frames, mut rate, mut channels) = (0, 0, 0, 0);
        if let Some(a) = aac.as_mut() {
            let Some(taken) = a.fill(&input[..have]) else { break };
            consumed = taken;
            frames = a.pull(&mut pcm);
            if frames > 0 {
                rate = a.sample_rate() as i32;
                channels = a.channels() as i32;
            }
            if taken == 0 && frames == 0 {
                have = 0; // bytes it cannot use: dropped rather than stall
                continue;
            }
        } else {
            let keep = if have > DECODE_SLACK { DECODE_SLACK } else { 0 };
            while have - consumed > keep {
                let (n, fb, r, c, _) = mp3.decode(&input[consumed..have], &mut pcm);
                if fb == 0 {
                    break;
                }
                consumed += fb;
                if n > 0 {
                    (frames, rate, channels) = (n, r, c);
                    break;
                }
            }
        }
        if consumed > 0 {
            input.copy_within(consumed..have, 0);
            have -= consumed;
        }
        if frames == 0 || rate <= 0 || channels <= 0 {
            continue;
        }
        ever = true;
        let label = if codec == hls::Codec::Aac { "AAC" } else { "MP3" };
        if !push_pcm(&mut out, &mut pcm, frames, rate, channels, 0, label) || !still_mine(mine) {
            clean = true;
            break;
        }
    }
    filler.stop();
    live().1 = None;
    if out.open {
        external::end();
    }
    !(!ever && still_mine(mine) && !clean)
}

// ---------------------------------------------------------------------------
// FLAC
// ---------------------------------------------------------------------------

/// Plays a FLAC station; (ever_decoded, clean, give_up).
fn play_flac(ogg: bool, prefix: Vec<u8>, filler: Arc<Filler>, mine: u32, out: &mut Out) -> (bool, bool, bool) {
    let mut at = 0;
    let src_filler = filler.clone();
    let source = Box::new(move |dst: &mut [u8]| -> usize {
        if !still_mine(mine) {
            return 0;
        }
        if at < prefix.len() {
            let n = (prefix.len() - at).min(dst.len());
            dst[..n].copy_from_slice(&prefix[at..at + n]);
            at += n;
            return n;
        }
        src_filler.read(dst)
    });
    let mut f = RadioFlac::open(ogg, source);
    let mut pcm = vec![0i32; FLAC_CHUNK * 8];
    let mut pcm16 = vec![0i16; PCM_CAPACITY];
    filler.prefill(mine, filler.capacity() / 4 * 3, FLAC_PREFILL_MS);
    let (mut ever, mut clean, mut give_up) = (false, false, false);
    let mut narrow = false; // the card would not take 32-bit frames
    let mut shown_bits = -1;
    while still_mine(mine) {
        let frames = f.read(&mut pcm, FLAC_CHUNK);
        if frames < 0 {
            crate::log_err!("radio: no FLAC frame in the stream");
            fail(&tr("radio_unreadable"));
            clean = true;
            give_up = true;
            break;
        }
        if frames == 0 || !still_mine(mine) {
            break;
        }
        while let Some(t) = filler.take_title().or_else(|| f.take_title()) {
            show_title(t);
        }
        let (rate, channels, bits) = f.format();
        if bits != shown_bits {
            shown_bits = bits;
            touch(|n| n.bits = bits);
        }
        ever = true;
        let frames = frames as usize;
        if bits > 16 && !narrow {
            if push_pcm32(out, &mut pcm, frames, rate, channels, "FLAC") {
                continue;
            }
            crate::log_err!("radio: playing the {bits}-bit station at 16 bit");
            narrow = true;
        }
        let n = frames * channels.max(0) as usize;
        for i in 0..n.min(pcm16.len()) {
            pcm16[i] = (pcm[i] >> 16) as i16;
        }
        if !push_pcm(out, &mut pcm16, frames, rate, channels, 0, "FLAC") {
            clean = true;
            break;
        }
    }
    (ever, clean, give_up)
}

// ---------------------------------------------------------------------------
// one connection
// ---------------------------------------------------------------------------

enum Redirect {
    None,
    To(String, bool),
}

/// True: ended cleanly or stopped; false: broke, worth reconnecting.
fn play_one_connection(url: &str, mine: u32) -> (bool, Redirect) {
    let Some(mut stream) = Stream::open(url, 10) else { return (false, Redirect::None) };
    {
        let mut l = live();
        if !still_mine(mine) {
            return (true, Redirect::None);
        }
        l.0 = stream.waker();
    }
    crate::log_err!(
        "radio: connected ({}{})",
        if stream.content_type.is_empty() { "?" } else { &stream.content_type },
        if stream.icy_metaint > 0 { ", icy metadata" } else { "" }
    );

    // A playlist handed out from an address that looked like a stream.
    if content_type_is_playlist(&stream.content_type) {
        let mut text = Vec::new();
        let mut chunk = vec![0u8; 8192];
        while text.len() < PLAYLIST_MAX_BYTES - 1 {
            let n = stream.read(&mut chunk);
            if n <= 0 {
                break;
            }
            text.extend_from_slice(&chunk[..n as usize]);
        }
        live().0 = None;
        drop(stream);
        if !text.is_empty() && hls::text_looks_like(&text) {
            crate::log_info!("radio: the server sent an HLS manifest, switching transport");
            return (true, Redirect::To(url.to_string(), true));
        }
        return match playlist_first_url(&String::from_utf8_lossy(&text)) {
            Some(next) => {
                crate::log_info!("radio: server sent a playlist -> {next}");
                (true, Redirect::To(next, false))
            }
            None => {
                touch(|n| n.error = tr("radio_playlist_empty"));
                (true, Redirect::None)
            }
        };
    }
    // The name the user picked stays; icy-name only fills a blank.
    if !stream.icy_name.is_empty() {
        let name = stream.icy_name.clone();
        let mut n = now();
        if n.now.station.is_empty() {
            n.now.station = name;
            n.serial = n.serial.wrapping_add(1);
        }
    }
    let content_type = stream.content_type.clone();
    let capacity = if stream_may_be_flac(url, &content_type) { FLAC_BUFFER_BYTES } else { BUFFER_BYTES };
    let Some(filler) = Filler::start(Source::Http(stream), capacity) else {
        live().0 = None;
        return (!still_mine(mine), Redirect::None);
    };
    let filler = Arc::new(filler);
    filler.prefill(mine, PREFILL_BYTES, PREFILL_MS);

    let mut input = vec![0u8; IN_BUFFER];
    let mut pcm = vec![0i16; PCM_CAPACITY];
    let mut have = 0;
    let mut out = Out::default();
    let (mut clean, mut ended, mut ever, mut give_up) = (false, false, false, false);
    let opened = Instant::now();
    let mut codec = codec_from_content_type(&content_type);
    let mut settled = false;
    let mut aac: Option<AacDec> = None;
    let mut mp3 = Mp3Dec::new();

    'run: while still_mine(mine) {
        if !ever && opened.elapsed().as_secs() >= SILENCE_TIMEOUT_SECS {
            crate::log_err!(
                "radio: {SILENCE_TIMEOUT_SECS} s connected with no decodable audio ({})",
                if content_type.is_empty() { "no content-type" } else { &content_type }
            );
            fail(&if !content_type.is_empty() && !contains_ci(&content_type, "mpeg") {
                trf("radio_format_unsupported", &[&content_type])
            } else {
                tr("radio_not_mp3")
            });
            clean = true;
            break;
        }
        if !ended && have < IN_BUFFER {
            let got = filler.read(&mut input[have..]);
            if got == 0 {
                ended = true;
            } else {
                have += got;
            }
        }
        if let Some(t) = filler.take_title() {
            show_title(t);
        }
        // The bytes decide, once, before anything is decoded.
        if !settled && have >= DECODE_SLACK {
            let mut sniffed = bytes_look_like_flac(&input[..have]);
            if sniffed == Codec::Unknown {
                sniffed = if bytes_look_like_adts(&input[..have]) {
                    Codec::Aac
                } else if codec == Codec::Flac {
                    Codec::Flac
                } else {
                    Codec::Mp3
                };
            }
            if sniffed != codec {
                crate::log_err!("radio: header said {}, the stream is {}", codec_label(codec), codec_label(sniffed));
            }
            codec = sniffed;
            settled = true;
        }
        if settled && matches!(codec, Codec::Flac | Codec::OggFlac) {
            let (e, c, g) = play_flac(codec == Codec::OggFlac, input[..have].to_vec(), filler.clone(), mine, &mut out);
            (ever, clean, give_up) = (e, c, g);
            break 'run;
        }
        if codec == Codec::Aac && aac.is_none() {
            aac = AacDec::open_adts();
            if aac.is_none() {
                fail(&tr("radio_aac_unsupported"));
                clean = true;
                break;
            }
            crate::log_err!("radio: stream AAC (ADTS), decoder open");
        }
        let keep = if ended { 0 } else { DECODE_SLACK };
        let mut consumed = 0;
        if let Some(a) = aac.as_mut() {
            let Some(taken) = a.fill(&input[..have]) else { break };
            consumed = taken;
            let frames = a.pull(&mut pcm);
            if frames > 0 {
                ever = true;
                let (rate, ch) = (a.sample_rate() as i32, a.channels() as i32);
                if !push_pcm(&mut out, &mut pcm, frames, rate, ch, 0, "AAC") || !still_mine(mine) {
                    clean = true;
                    break;
                }
            } else if taken == 0 {
                have = 0;
                continue;
            }
        } else {
            while have > consumed + keep {
                let (n, fb, rate, ch, kbps) = mp3.decode(&input[consumed..have], &mut pcm);
                if fb == 0 {
                    break; // not a whole frame yet
                }
                consumed += fb;
                if n == 0 {
                    continue; // an ID3 block, or a resync
                }
                ever = true;
                if !push_pcm(&mut out, &mut pcm, n, rate, ch, kbps, "MP3") || !still_mine(mine) {
                    clean = true;
                    break 'run;
                }
            }
        }
        if consumed > 0 {
            input.copy_within(consumed..have, 0);
            have -= consumed;
        } else if ended {
            break;
        } else if have == IN_BUFFER {
            crate::log_err!("radio: this stream is neither MP3, AAC nor FLAC");
            touch(|n| n.error = tr("radio_format_unsupported_generic"));
            clean = true;
            break;
        }
    }
    if !still_mine(mine) {
        clean = true;
    }
    live().0 = None;
    filler.stop();
    if out.open {
        external::end();
    }
    // No audio at all is not worth the same retry; a drop after playing is.
    if !ever && still_mine(mine) && !give_up {
        return (false, Redirect::None);
    }
    (clean, Redirect::None)
}

/// The directory counts plays; on a thread of its own, the answer unwanted.
fn report_click(uuid: &str) {
    if uuid.is_empty() {
        return;
    }
    let path = format!("/json/url/{uuid}");
    let _ = std::thread::Builder::new().name("radio click".into()).spawn(move || {
        crate::core::thread::be_background(Some("radio click"));
        super::directory::click(&path);
    });
}

fn play_main(mine: u32) {
    // Not background: this thread feeds the DAC.
    let (mut url, favicon, uuid) = {
        let n = now();
        (n.station.url.clone(), n.station.favicon.clone(), n.station.uuid.clone())
    };
    // The icon first: the player opens with the artwork already there.
    fetch_favicon(&favicon);
    report_click(&uuid);
    let mut is_hls = match resolve_playlist(&mut url) {
        Ok(h) => h,
        Err(why) => {
            fail(&why);
            RUNNING.store(false, Relaxed);
            crate::log_info!("radio: transport finished ({why})");
            return;
        }
    };
    let mut redirects_left = PLAYLIST_MAX_HOPS;
    let mut attempt = 0;
    while attempt <= MAX_RETRIES && still_mine(mine) {
        if attempt > 0 {
            touch(|n| {
                n.connecting = true;
                n.playing = false;
            });
            crate::log_info!("radio: reconnecting ({attempt}/{MAX_RETRIES})");
            for _ in 0..attempt * 2 {
                if !still_mine(mine) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        let (done, redirect) = if is_hls { (play_hls(&url, mine), Redirect::None) } else { play_one_connection(&url, mine) };
        if let Redirect::To(next, hls_now) = redirect {
            if redirects_left > 0 && still_mine(mine) {
                redirects_left -= 1;
                is_hls = hls_now || url_is_hls(&next);
                url = next;
                continue; // following a playlist is not a failed attempt
            }
        }
        if done {
            break;
        }
        attempt += 1;
    }
    // Only the current thread speaks for the station on its way out.
    if still_mine(mine) {
        touch(|n| {
            if !n.playing && n.error.is_empty() {
                n.error = tr("radio_station_unreachable");
            }
            n.playing = false;
            n.connecting = false;
        });
    }
    RUNNING.store(false, Relaxed);
    crate::log_info!("radio: transport finished");
}

/// The thread down and joined: two playing threads must never coexist.
fn transport_stop() {
    GENERATION.fetch_add(1, Relaxed);
    {
        let l = live();
        if let Some(w) = &l.0 {
            w.wake();
        }
        if let Some(a) = &l.1 {
            a.store(true, Relaxed);
        }
    }
    if let Some(t) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = t.join();
    }
    RUNNING.store(false, Relaxed);
}

fn transport_start() -> bool {
    transport_stop();
    let mine = GENERATION.fetch_add(1, Relaxed) + 1;
    RUNNING.store(true, Relaxed);
    match std::thread::Builder::new().name("radio".into()).spawn(move || play_main(mine)) {
        Ok(t) => {
            *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
            true
        }
        Err(_) => {
            RUNNING.store(false, Relaxed);
            false
        }
    }
}

/// Starts a station, local playback stopped first. Returns at once.
pub fn play(station: &Station) -> bool {
    if station_problem(station).is_some() {
        return false;
    }
    transport_stop();
    crate::playback::playhistory::left();
    player::stop();
    {
        let mut n = now();
        n.station = station.clone();
        n.now = Now { active: true, connecting: true, station: station.name.clone(), bitrate: station.bitrate, ..Default::default() };
        n.serial = n.serial.wrapping_add(1);
    }
    store::recent_note(station);
    if !transport_start() {
        touch(|n| *n = Now::default());
        return false;
    }
    crate::log_info!("radio: playing '{}' ({})", station.name, station.url);
    true
}

/// Stopped, the station kept loaded (play reconnects).
pub fn stop() {
    transport_stop();
    touch(|n| {
        n.playing = false;
        n.connecting = false;
        n.title.clear();
    });
}

pub fn resume() -> bool {
    let loaded = {
        let mut n = now();
        let loaded = n.now.active && !n.station.url.is_empty();
        if loaded {
            n.now.connecting = true;
            n.now.playing = false;
            n.now.error.clear();
            n.serial = n.serial.wrapping_add(1);
        }
        loaded
    };
    if !loaded {
        return false;
    }
    player::stop();
    transport_start()
}

/// Stopped and unloaded.
pub fn clear() {
    transport_stop();
    let mut n = now();
    n.now = Now::default();
    n.station = Station::default();
    n.serial = n.serial.wrapping_add(1);
}

pub fn is_playing() -> bool {
    let n = now();
    n.now.active && (n.now.playing || n.now.connecting)
}

pub fn is_connecting() -> bool {
    let n = now();
    n.now.active && n.now.connecting
}

pub fn is_active() -> bool {
    now().now.active
}

pub fn get_now() -> Now {
    now().now.clone()
}

pub fn now_serial() -> u32 {
    now().serial
}

pub fn current_station() -> Option<Station> {
    let n = now();
    n.now.active.then(|| n.station.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists() {
        assert_eq!(playlist_first_url("[playlist]\r\nFile1=http://s/a\r\nTitle1=x").as_deref(), Some("http://s/a"));
        assert_eq!(playlist_first_url("#EXTM3U\n# x\n  https://s/b  \n").as_deref(), Some("https://s/b"));
        assert_eq!(playlist_first_url("<ref href=\"http://s/c\"/>").as_deref(), Some("http://s/c"));
        assert!(url_is_playlist("http://x/a.PLS?x=1") && !url_is_playlist("http://x/a.mp3"));
        assert!(url_is_hls("http://x/a.m3u8#t"));
        assert!(content_type_is_playlist("audio/x-mpegurl"));
    }

    #[test]
    fn sniffing() {
        let mut adts = Vec::new();
        for _ in 0..4 {
            adts.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x01, 0x7F, 0xFC]); // 11-byte frames
            adts.extend_from_slice(&[0; 4]);
        }
        assert!(bytes_look_like_adts(&adts));
        assert!(!bytes_look_like_adts(&[0xFF, 0xFB, 0x90, 0, 0, 0, 0, 0]));
        assert_eq!(bytes_look_like_flac(b"fLaC\0\0\0\x22"), Codec::Flac);
        assert_eq!(codec_from_content_type("audio/aacp"), Codec::Aac);
        assert_eq!(codec_from_content_type("audio/ogg; codecs=flac"), Codec::Flac);
        let s = to_stereo(&[1i16, 2, 3, 4, 5, 6], 1, 6, |v| v as i16);
        assert_eq!(s, [3, 4]);
    }
}
