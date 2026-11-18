//! `decode.c`, MP3: the dr_mp3 handle and the frame index that makes seeking
//! cheap.
//!
//! Without an index a seek costs a full decode from here to the target: MP3
//! frames have no fixed length written anywhere, and on this processor that
//! stalls the audio thread for seconds. The index is one read of the file
//! looking at headers only, noting where a frame begins every
//! MP3_INDEX_SECONDS; dr_mp3 then jumps to the nearest point and decodes at
//! most that much. Built on the first seek, so playing straight through costs
//! nothing; for long files in a thread of its own, with a seek worked out on
//! the spot meanwhile (exact on a constant bitrate). The table of the last
//! file is kept for the next decoder (a CUE sheet reopens its file per track).

use super::format::FileVersion;
use sonix_ffi::dr::{self, drmp3_seek_point as SeekPoint};
use std::ffi::{c_void, CString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Music between points: the run-up left to dr_mp3 is imperceptible, and a
/// four-minute track costs 120 entries.
const INDEX_SECONDS: u64 = 2;
/// Past this the points thin out instead of multiplying (~50 KB).
const INDEX_MAX_POINTS: usize = 2048;
/// One frame of run-up: dr_mp3 decodes the last run-up frame into the output
/// instead of discarding it.
const INDEX_DISCARD: u16 = 1;
/// The reservoir ceiling, as in dr_mp3.
const RESERVOIR_MAX: i32 = 511;
/// Frames a restart candidate is followed for before giving up.
const COLD_MAX_FRAMES: u32 = 32;
/// Past this the index is built in the background.
pub(crate) const ASYNC_BYTES: u64 = 16 * 1024 * 1024;
const WINDOW: usize = 64 * 1024;
/// Page cache given back every so much, on the background build.
const DROP_EVERY: u64 = 1024 * 1024;
const HEAD_FRAMES: usize = 200;
const HEAD_BYTES: usize = 256 * 1024;

// The header macros of dr_mp3, restated (bit tests, nothing more).
fn hdr_layer(h: &[u8]) -> u8 {
    (h[1] >> 1) & 3
}
fn hdr_is_crc(h: &[u8]) -> bool {
    h[1] & 1 == 0
}
fn hdr_mpeg1(h: &[u8]) -> bool {
    h[1] & 0x8 != 0
}
fn hdr_mono(h: &[u8]) -> bool {
    h[3] & 0xC0 == 0xC0
}
fn hdr_valid(h: &[u8]) -> bool {
    unsafe { dr::sonix_mp3_hdr_valid(h.as_ptr()) != 0 }
}
fn hdr_compare(a: &[u8], b: &[u8]) -> bool {
    unsafe { dr::sonix_mp3_hdr_compare(a.as_ptr(), b.as_ptr()) != 0 }
}
/// Frame bytes, padding included.
fn hdr_frame_bytes(h: &[u8]) -> i32 {
    unsafe { dr::sonix_mp3_hdr_frame_bytes(h.as_ptr()) }
}
fn hdr_frame_samples(h: &[u8]) -> u32 {
    unsafe { dr::sonix_mp3_hdr_frame_samples(h.as_ptr()) }
}
fn hdr_kbps(h: &[u8]) -> u32 {
    unsafe { dr::sonix_mp3_hdr_bitrate_kbps(h.as_ptr()) }
}
fn hdr_rate(h: &[u8]) -> u32 {
    unsafe { dr::sonix_mp3_hdr_sample_rate_hz(h.as_ptr()) }
}

/// Side info bytes after the header.
fn side_info(h: &[u8]) -> usize {
    match (hdr_mpeg1(h), hdr_mono(h)) {
        (true, true) => 17,
        (true, false) => 32,
        (false, true) => 9,
        (false, false) => 17,
    }
}

/// A sliding window over the file, rather than a seek and a four-byte read
/// per frame (nine thousand pairs on a four-minute track).
struct Window {
    f: File,
    buf: Vec<u8>,
    at: i64, // file position of the first byte, -1 when empty
    len: usize,
    // Whether what has been read goes back out of the page cache: a two-hour
    // mix is 300 MB in one pass on a device with 64 MB of RAM, and kept in the
    // cache it pushes out the player's own code.
    drop_cache: bool,
    dropped: u64,
}

impl Window {
    fn open(path: &str, drop_cache: bool) -> Option<Window> {
        Some(Window { f: File::open(path).ok()?, buf: vec![0; WINDOW], at: -1, len: 0, drop_cache, dropped: 0 })
    }

    /// The `want` bytes at `pos`, or `None` past the end (of the file, or of
    /// what has been downloaded: `avail`).
    fn at(&mut self, pos: u64, want: usize, avail: u64) -> Option<&[u8]> {
        if want > WINDOW || pos + want as u64 > avail {
            return None;
        }
        let ipos = pos as i64;
        if ipos < self.at || ipos + want as i64 > self.at + self.len as i64 {
            self.f.seek(SeekFrom::Start(pos)).ok()?;
            let room = WINDOW.min((avail - pos) as usize);
            let mut got = 0;
            while got < room {
                match self.f.read(&mut self.buf[got..room]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
            self.len = got;
            self.at = ipos;
            if self.drop_cache && pos - self.dropped >= DROP_EVERY {
                self.give_back(pos);
            }
            if got < want {
                return None;
            }
        }
        let off = (ipos - self.at) as usize;
        Some(&self.buf[off..off + want])
    }

    /// Lets the kernel forget the file before `pos`.
    fn give_back(&mut self, pos: u64) {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            unsafe {
                libc::posix_fadvise(
                    self.f.as_raw_fd(),
                    self.dropped as libc::off_t,
                    (pos - self.dropped) as libc::off_t,
                    libc::POSIX_FADV_DONTNEED,
                );
            }
        }
        self.dropped = pos;
    }
}

/// What this frame asks of the reservoir (main_data_begin) and what it
/// leaves behind, from the header and the side info alone.
fn reservoir_needs(h: &[u8], frame_bytes: i32) -> (i32, i32) {
    // Only Layer III has a reservoir (the layer bits read 1 for III).
    if hdr_layer(h) != 1 {
        return (0, RESERVOIR_MAX);
    }
    let crc = if hdr_is_crc(h) { 2 } else { 0 };
    let side = side_info(h) as i32;
    let off = 4 + crc as usize;
    let wants = if hdr_mpeg1(h) { (h[off] as i32) << 1 | (h[off + 1] as i32) >> 7 } else { h[off] as i32 };
    (wants, (frame_bytes - 4 - crc - side).max(0))
}

/// A scan of the headers: what it knows and where it is.
struct Scan<'a> {
    w: &'a mut Window,
    avail: u64,
    first: Option<[u8; 4]>, // the first header, which every other must match
    delay: u64,             // the encoder's priming, as dr_mp3 counts it
    spacing: u64,           // samples between points
    cancel: Option<&'a AtomicBool>,
    pos: u64,      // where the next header is
    pcm: u64,      // samples from the start of the audio to `pos`
    stop_pcm: u64, // 0, or stop past this many samples
}

impl Scan<'_> {
    /// Walks the headers, noting a point every `spacing` samples from
    /// `next_target` on, up to `max` points.
    ///
    /// A cold restart does not land on the frame one would expect: a frame's
    /// data can sit in earlier frames (the bit reservoir), so a freshly cleared
    /// decoder swallows frames until one has all it needs. That is decidable
    /// from the headers, and each point is noted on the frame the decoder
    /// really reaches.
    fn run(&mut self, mut next_target: u64, max: usize) -> Vec<SeekPoint> {
        let mut out = Vec::new();
        // The candidate being followed: where it starts, the reservoir by
        // minimp3's own rules, frames looked at.
        let mut cold: Option<(u64, i32, u32)> = None;
        let (mut pos, mut pcm) = (self.pos, self.pcm);

        while out.len() < max && !self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            if self.stop_pcm != 0 && pcm > self.stop_pcm && cold.is_none() {
                break;
            }
            // Eight bytes: the header and the start of the side info.
            let Some(h) = self.w.at(pos, 8, self.avail) else { break };
            let mut h8 = [0u8; 8];
            h8.copy_from_slice(h);
            let matches = |w: &[u8], first: &Option<[u8; 4]>| hdr_valid(w) && first.is_none_or(|f| hdr_compare(&f, w));
            if !matches(&h8, &self.first) {
                // Nearly always a tag wedged in (APE, a trailing ID3v1): resync a
                // little further on, or stop and keep what was indexed.
                let back = pos;
                let limit = pos + 8192;
                let mut found = false;
                pos += 1;
                while pos < limit {
                    let Some(p) = self.w.at(pos, 8, self.avail) else { break };
                    let mut p8 = [0u8; 8];
                    p8.copy_from_slice(p);
                    if matches(&p8, &self.first) {
                        found = true;
                        break;
                    }
                    pos += 1;
                }
                if !found {
                    pos = back;
                    break;
                }
                cold = None; // the earlier candidate no longer holds
                continue;
            }
            if self.first.is_none() {
                self.first = Some([h8[0], h8[1], h8[2], h8[3]]);
            }
            let bytes = hdr_frame_bytes(&h8);
            let samples = hdr_frame_samples(&h8);
            if bytes <= 4 || samples == 0 {
                break; // free format: the length is not in the header
            }
            let (wants, leaves) = reservoir_needs(&h8, bytes);

            // Enough music since the last point: this frame is the candidate.
            if cold.is_none() && pcm >= next_target && pcm > self.delay {
                cold = Some((pos, 0, 0));
            }
            if let Some((at, reserv, walked)) = cold {
                if reserv >= wants {
                    // The first frame a cold restart from `at` can decode. `-
                    // delay`: dr_mp3 counts the priming in its frame counter but
                    // never returns it, so a brute-force seek to T lands `delay`
                    // further on; the point is declared on that same scale.
                    out.push(SeekPoint {
                        seek_pos_in_bytes: at,
                        pcm_frame_index: pcm - self.delay,
                        mp3_frames_to_discard: INDEX_DISCARD,
                        pcm_frames_to_discard: 0,
                    });
                    next_target = pcm + self.spacing;
                    cold = None;
                } else {
                    // Swallowed; the reservoir fills with what was there plus
                    // what this frame carries.
                    let reserv = (reserv.min(wants) + leaves).min(RESERVOIR_MAX);
                    cold = if walked + 1 >= COLD_MAX_FRAMES { None } else { Some((at, reserv, walked + 1)) };
                }
            }
            pcm += samples as u64;
            pos += bytes as u64;
        }
        self.pos = pos;
        self.pcm = pcm;
        out
    }
}

/// The first point of every table: the real start of the audio, where dr_mp3
/// puts zero. Without it a seek before the second point restarts from byte
/// zero of the file: inside the tag.
fn start_point(start: u64) -> SeekPoint {
    SeekPoint { seek_pos_in_bytes: start, ..Default::default() }
}

/// Two seconds between points, or wider so a long track fits the cap.
fn spacing(rate: u32, total: u64) -> u64 {
    let s = rate as u64 * INDEX_SECONDS;
    if total > 0 {
        s.max(total / INDEX_MAX_POINTS as u64 + 1)
    } else {
        s
    }
}

/// Reads from `start` noting a point every `spacing` samples, to the end or
/// to `stop_pcm`. The table and how far it read; `None` when no point past
/// the start could be noted (or it was cancelled).
#[allow(clippy::too_many_arguments)]
fn index_scan(
    path: &str,
    start: u64,
    avail: u64,
    delay: u64,
    spacing: u64,
    stop_pcm: u64,
    cancel: Option<&AtomicBool>,
    drop_cache: bool,
) -> Option<(Vec<SeekPoint>, u64)> {
    let mut w = Window::open(path, drop_cache)?;
    let mut sc = Scan { w: &mut w, avail, first: None, delay, spacing, cancel, pos: start, pcm: 0, stop_pcm };
    let mut pts = vec![start_point(start)];
    pts.extend(sc.run(spacing, INDEX_MAX_POINTS - 1));
    let scanned = sc.pos;
    if drop_cache && scanned > w.dropped {
        w.give_back(scanned);
    }
    if pts.len() < 2 || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        // Useless, and retrying on every touch would read the file for nothing.
        return None;
    }
    Some((pts, scanned))
}

/// The whole-file index, kept for the next decoder on the same file (never
/// one cut short at a CUE track).
struct Kept {
    file: FileVersion,
    start: u64,
    points: Vec<SeekPoint>,
    scanned: u64,
}
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// `before` is the file as it was when the scan began: one that changed while
/// it was read keeps nothing.
fn keep(before: &FileVersion, start: u64, points: &[SeekPoint], scanned: u64) {
    if points.is_empty() || !before.still_same() {
        return;
    }
    *KEPT.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Kept { file: before.clone(), start, points: points.to_vec(), scanned });
}

/// The background build's mailbox.
struct Shared {
    cancel: AtomicBool,
    built: Mutex<Option<Option<(Vec<SeekPoint>, u64)>>>, // Some once done
}

/// Where the user data of the growing-file callbacks points.
pub(crate) type GrowUser = *mut c_void;

/// An open MP3: dr_mp3 and everything this module adds to it.
pub(crate) struct Mp3 {
    h: *mut dr::drmp3,
    pub(crate) info: dr::sonix_mp3_info,
    file: String, // the audio file (a CUE track's, not the sheet)
    growing: bool,
    points: Vec<SeekPoint>, // bound to dr_mp3, which holds the pointer
    scanned: u64,           // how much file there was when it was built
    failed: bool,           // already tried and impossible
    cbr: Option<bool>,      // found out on the first seek
    quick: Box<[SeekPoint; 2]>,
    job: Option<(JoinHandle<()>, Arc<Shared>)>,
}

unsafe impl Send for Mp3 {}

impl Mp3 {
    /// Opens a plain file, or (with `grow`) one still downloading through the
    /// given callbacks.
    pub(crate) fn open(path: &str, grow: Option<(dr::read_proc, dr::seek_proc, dr::tell_proc, GrowUser)>) -> Option<Mp3> {
        let h = match grow {
            Some((r, s, t, user)) => unsafe { dr::sonix_drmp3_open(r, s, t, user) },
            None => {
                let c = CString::new(path).ok()?;
                unsafe { dr::sonix_drmp3_open_file(c.as_ptr()) }
            }
        };
        if h.is_null() {
            return None;
        }
        let mut info = dr::sonix_mp3_info::default();
        unsafe { dr::sonix_drmp3_info(h, &mut info) };
        Some(Mp3 {
            h,
            info,
            file: path.to_owned(),
            growing: grow.is_some(),
            points: Vec::new(),
            scanned: 0,
            failed: false,
            cbr: None,
            quick: Box::new([SeekPoint::default(); 2]),
            job: None,
        })
    }

    fn start(&self) -> u64 {
        self.info.stream_start
    }
    fn delay(&self) -> u64 {
        self.info.delay as u64
    }
    pub(crate) fn header_total(&self) -> Option<u64> {
        (self.info.total_pcm_frames != u64::MAX).then_some(self.info.total_pcm_frames)
    }
    pub(crate) fn count_frames(&mut self) -> u64 {
        unsafe { dr::drmp3_get_pcm_frame_count(self.h) }
    }
    pub(crate) fn read_s16(&mut self, out: &mut [i16], frames: u64) -> u64 {
        unsafe { dr::drmp3_read_pcm_frames_s16(self.h, frames, out.as_mut_ptr()) }
    }

    fn bind(&mut self, points: *mut SeekPoint, count: usize) {
        unsafe { dr::drmp3_bind_seek_table(self.h, count as u32, points) };
    }

    /// Puts a table in place: unbound before the old one is dropped.
    fn install(&mut self, points: Vec<SeekPoint>, scanned: u64) {
        self.bind(std::ptr::null_mut(), 0);
        self.points = points;
        self.scanned = scanned;
        let (p, n) = (self.points.as_mut_ptr(), self.points.len());
        self.bind(p, n);
    }

    /// The kept index, when it was built on this very file.
    fn from_kept(&mut self) -> bool {
        if self.growing {
            return false;
        }
        let Some(v) = FileVersion::read(&self.file) else { return false };
        let copy = {
            let k = KEPT.lock().unwrap_or_else(|e| e.into_inner());
            k.as_ref().filter(|k| k.file == v && k.start == self.start()).map(|k| (k.points.clone(), k.scanned))
        };
        match copy {
            Some((p, s)) => {
                self.install(p, s);
                true
            }
            None => false,
        }
    }

    /// The whole index, here and now. False leaves dr_mp3's brute force: it
    /// works, it is only slow.
    fn build(&mut self, rate: u32, total: u64, avail: u64) -> bool {
        if self.failed || rate == 0 || avail <= self.start() + 4 {
            return false;
        }
        let before = if self.growing { None } else { FileVersion::read(&self.file) };
        let start = self.start();
        match index_scan(&self.file, start, avail, self.delay(), spacing(rate, total), 0, None, false) {
            Some((pts, scanned)) => {
                if let Some(b) = &before {
                    keep(b, start, &pts, scanned);
                }
                self.install(pts, scanned);
                true
            }
            None => {
                self.failed = true;
                false
            }
        }
    }

    /// Starts the background build, once per file: at the lowest priority and
    /// the card's idle class, giving the page cache back as it goes.
    fn build_async(&mut self, rate: u32, total: u64, avail: u64) {
        if self.job.is_some() {
            return;
        }
        let shared = Arc::new(Shared { cancel: AtomicBool::new(false), built: Mutex::new(None) });
        let s2 = shared.clone();
        let path = self.file.clone();
        let (start, delay, spacing) = (self.start(), self.delay(), spacing(rate, total));
        let before = if self.growing { None } else { FileVersion::read(&self.file) };
        let spawned = std::thread::Builder::new().name("mp3 index".into()).spawn(move || {
            crate::core::thread::be_background(Some("mp3 index"));
            #[cfg(target_os = "linux")]
            unsafe {
                // IOPRIO_WHO_PROCESS, this thread, IOPRIO_CLASS_IDLE.
                libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
            }
            let r = index_scan(&path, start, avail, delay, spacing, 0, Some(&s2.cancel), true);
            let cancelled = s2.cancel.load(Ordering::Relaxed);
            if let (Some((pts, scanned)), Some(b), false) = (&r, &before, cancelled) {
                keep(b, start, pts, *scanned);
            }
            if let (Some((pts, scanned)), false) = (&r, cancelled) {
                crate::log_err!("decode: mp3 index ready, {} points over {scanned} bytes", pts.len());
            }
            *s2.built.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        });
        if let Ok(h) = spawned {
            self.job = Some((h, shared));
            crate::log_err!("decode: building the mp3 index of a {} MB file in the background", avail >> 20);
        }
    }

    /// The background table, when ready: installed, and true.
    fn take(&mut self) -> bool {
        let Some((_, shared)) = &self.job else { return false };
        let Some(result) = shared.built.lock().unwrap_or_else(|e| e.into_inner()).take() else { return false };
        if let Some((h, _)) = self.job.take() {
            let _ = h.join();
        }
        match result {
            Some((pts, scanned)) => {
                self.install(pts, scanned);
                true
            }
            None => {
                self.failed = true;
                false
            }
        }
    }

    /// Whether every frame has the same bitrate, asked of five places spread
    /// over the file (a VBR shows another figure at one of them practically
    /// always; a Xing tag says VBR outright).
    fn is_cbr(&self, w: &mut Window, avail: u64, first: &[u8; 4]) -> bool {
        if self.info.is_vbr != 0 {
            return false;
        }
        let kbps = hdr_kbps(first);
        if kbps == 0 {
            return false; // free format
        }
        let start = self.start();
        (1..=5).all(|i| {
            let at = start + ((avail - start) as f64 * i as f64 / 6.0) as u64;
            resync(w, avail, first, at).is_some_and(|pos| w.at(pos, 4, avail).is_some_and(|h| hdr_kbps(h) == kbps))
        })
    }

    /// Found out once per decoder; unknown counts as no.
    fn probe_cbr(&mut self, avail: u64) -> bool {
        if let Some(c) = self.cbr {
            return c;
        }
        if let Some(mut w) = Window::open(&self.file, false) {
            if let Some(h) = w.at(self.start(), 4, avail).filter(|h| hdr_valid(h)) {
                let first = [h[0], h[1], h[2], h[3]];
                let c = self.is_cbr(&mut w, avail, &first);
                crate::log_err!("decode: {} bitrate", if c { "constant" } else { "variable" });
                self.cbr = Some(c);
            }
        }
        self.cbr == Some(true)
    }

    /// A seek point near `target` without an index, from a handful of
    /// headers: on a constant bitrate from the frame number (exact to the
    /// frame); on a variable one from the Xing table or the share of the file
    /// (near the music, not on it). Declared a few frames short so dr_mp3
    /// decodes forward from there.
    fn quick_point(&mut self, target: u64, total_pcm: u64, avail: u64) -> Option<SeekPoint> {
        let start = self.start();
        if avail <= start + 8 {
            return None;
        }
        let mut w = Window::open(&self.file, false)?;
        let h0 = w.at(start, 4, avail).filter(|h| hdr_valid(h))?;
        let first = [h0[0], h0[1], h0[2], h0[3]];
        if self.cbr.is_none() {
            let c = self.is_cbr(&mut w, avail, &first);
            crate::log_err!("decode: {} bitrate", if c { "constant" } else { "variable" });
            self.cbr = Some(c);
        }
        let cbr = self.cbr == Some(true);
        let spf = hdr_frame_samples(&first) as u64;
        let rate = hdr_rate(&first) as f64;
        let delay = self.delay();
        // On a constant bitrate the average frame, padding included.
        let frame_bytes = spf as f64 * hdr_kbps(&first) as f64 * 125.0 / rate;
        let total = total_pcm + delay;
        let toc = if !cbr && total > 0 { xing_toc(&mut w, avail) } else { None };

        let mut back = 3u64;
        while spf > 0 && frame_bytes > 4.0 && back <= 64 {
            let mut frame = ((target + delay) / spf).saturating_sub(back);
            let share = if total > 0 { (frame * spf) as f64 / total as f64 } else { 0.0 };
            let at = if cbr {
                start as f64 + frame as f64 * frame_bytes
            } else if let Some(t) = &toc {
                let percent = share * 100.0;
                let i = if percent < 0.0 { 0 } else if percent >= 99.0 { 99 } else { percent as usize };
                let a = t.toc[i] as f64;
                let b = if i < 99 { t.toc[i + 1] as f64 } else { 256.0 };
                t.base as f64 + (a + (b - a) * (percent - i as f64)) / 256.0 * t.bytes as f64
            } else if total > 0 {
                start as f64 + (avail - start) as f64 * share
            } else {
                break;
            };
            // A little before the estimate: frame N can sit a byte or so earlier.
            let from = if (at as u64) > start + 16 { at as u64 - 16 } else { start };
            let Some(pos) = resync(&mut w, avail, &first, from) else { break };
            if cbr {
                frame = ((pos - start) as f64 / frame_bytes + 0.5) as u64;
            }
            let mut sc = Scan {
                w: &mut w,
                avail,
                first: Some(first),
                delay,
                spacing: 1,
                cancel: None,
                pos,
                pcm: frame * spf,
                stop_pcm: 0,
            };
            let pcm = sc.pcm;
            if let Some(p) = sc.run(pcm, 1).first().filter(|p| p.pcm_frame_index <= target) {
                return Some(*p);
            }
            back *= 2;
        }
        None
    }

    /// A track of a CUE sheet over an MP3, before its first seek: its start has
    /// to land on the sample (a quick point on a VBR lands seconds early and
    /// breaks the gapless join). On a long VBR file without the kept index the
    /// headers are read up to the track here, and the whole index is built in
    /// the background for later seeks and the sheet's other tracks.
    pub(crate) fn cue_prepare(&mut self, cue_begin: u64, rate: u32, total: u64, avail: u64) {
        if self.growing || self.from_kept() {
            return;
        }
        let start = self.start();
        if avail.saturating_sub(start) <= ASYNC_BYTES || self.probe_cbr(avail) {
            return;
        }
        self.build_async(rate, total, avail);
        if cue_begin == 0 {
            return;
        }
        let delay = self.delay();
        match index_scan(&self.file, start, avail, delay, spacing(rate, total), cue_begin + delay, None, true) {
            Some((pts, scanned)) => self.install(pts, scanned),
            // A track before the first point: the start alone, and dr_mp3
            // decodes forward from there, exactly.
            None => self.install(vec![start_point(start)], start),
        }
    }

    /// Seeks to `frame`, preparing the index as the C code does.
    pub(crate) fn seek(&mut self, frame: u64, rate: u32, total: u64, avail_now: impl Fn() -> u64) -> bool {
        if self.job.is_some() {
            self.take();
        }
        if self.points.is_empty() && self.job.is_none() {
            self.from_kept();
        }
        let stale = !self.points.is_empty()
            && self.growing
            && frame > self.points.last().unwrap().pcm_frame_index
            && avail_now() > self.scanned;
        let start = self.start();
        let avail = if self.points.is_empty() && !self.growing { avail_now() } else { 0 };
        if self.points.is_empty() && avail.saturating_sub(start) > ASYNC_BYTES {
            // A long file: the index when the thread has it, else a point worked
            // out on the spot.
            if !self.take() {
                let quick = if frame > 0 { self.quick_point(frame, total, avail) } else { None };
                if self.cbr == Some(false) && !self.failed {
                    self.build_async(rate, total, avail);
                }
                match quick {
                    Some(p) => {
                        self.quick[0] = start_point(start);
                        self.quick[1] = p;
                        let q = self.quick.as_mut_ptr();
                        self.bind(q, 2);
                    }
                    None => self.bind(std::ptr::null_mut(), 0),
                }
            }
        } else if self.points.is_empty() || stale {
            let avail = avail_now();
            self.build(rate, total, avail);
        }
        unsafe { dr::drmp3_seek_to_pcm_frame(self.h, frame) != 0 }
    }

    /// The bitrate of the first header (on a VBR too, where it is the only
    /// figure available without reading everything).
    fn first_frame_kbps(&self) -> u32 {
        let mut h = [0u8; 4];
        let ok = File::open(&self.file)
            .and_then(|mut f| f.seek(SeekFrom::Start(self.start())).and_then(|_| f.read_exact(&mut h)))
            .is_ok();
        if ok && hdr_valid(&h) {
            hdr_kbps(&h)
        } else {
            0
        }
    }

    /// The average bitrate of the first frames already on disk, and whether
    /// they all had the same one. On a VBR the first frame alone lies:
    /// encoders start on a quiet passage, at the bottom of the scale.
    fn head_average_kbps(&self) -> (u32, bool) {
        let Ok(mut f) = File::open(&self.file) else { return (0, false) };
        let mut head = vec![0u8; HEAD_BYTES];
        let mut got = 0;
        if f.seek(SeekFrom::Start(self.start())).is_ok() {
            while got < HEAD_BYTES {
                match f.read(&mut head[got..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
        }
        let (mut total, mut frames, mut first, mut same, mut at) = (0u64, 0usize, 0u32, true, 0usize);
        while at + 4 <= got && frames < HEAD_FRAMES {
            let h = &head[at..at + 4];
            if !hdr_valid(h) {
                at += 1; // out of sync: look for the next header
                continue;
            }
            let bytes = hdr_frame_bytes(h);
            if bytes <= 0 {
                break;
            }
            let kbps = hdr_kbps(h);
            if frames == 0 {
                first = kbps;
            } else if kbps != first {
                same = false;
            }
            total += kbps as u64;
            frames += 1;
            at += bytes as usize;
        }
        if frames == 0 {
            return (0, false);
        }
        ((total / frames as u64) as u32, same && frames >= 8)
    }

    /// The nominal bitrate: the first header's on a constant bitrate, 0 on a
    /// VBR (whoever shows it falls back on bytes over seconds).
    pub(crate) fn probe_bitrate(&self) -> u32 {
        if self.info.is_vbr != 0 {
            0
        } else {
            self.first_frame_kbps()
        }
    }

    /// How long a still-downloading MP3 without a Xing header is, without
    /// reading it all (dr_mp3 would wait for the whole download): the final
    /// size over the head's bitrate.
    pub(crate) fn growing_estimate(&self, rate: u32, bytes: u64) -> u64 {
        let mut kbps = self.head_average_kbps().0;
        if kbps == 0 {
            kbps = self.first_frame_kbps();
        }
        let start = self.start();
        if kbps == 0 || rate == 0 || bytes <= start {
            return 0; // better no duration than an invented one
        }
        let seconds = (bytes - start) as f64 * 8.0 / (kbps as f64 * 1000.0);
        (seconds * rate as f64) as u64
    }

    /// The length of a constant-bitrate MP3 without a Xing header, from its
    /// size less the tags at the end; dr_mp3 would read every header of the
    /// file at open. 0 when the stream does not look constant.
    pub(crate) fn cbr_estimate(&self, rate: u32) -> u64 {
        let (kbps, uniform) = self.head_average_kbps();
        if !uniform || kbps == 0 || rate == 0 {
            return 0;
        }
        let Ok(mut f) = File::open(&self.file) else { return 0 };
        let Ok(mut end) = f.seek(SeekFrom::End(0)) else { return 0 };
        let mut tail = [0u8; 32];
        if end > 128 && f.seek(SeekFrom::Start(end - 128)).is_ok() && f.read_exact(&mut tail[..3]).is_ok() && &tail[..3] == b"TAG" {
            end -= 128;
        }
        // An APEv2 footer: size of items and footer, a 32-byte header with bit 31.
        if end > 32 && f.seek(SeekFrom::Start(end - 32)).is_ok() && f.read_exact(&mut tail).is_ok() && &tail[..8] == b"APETAGEX" {
            let size = u32::from_le_bytes(tail[12..16].try_into().unwrap()) as u64;
            let flags = u32::from_le_bytes(tail[20..24].try_into().unwrap());
            let whole = size + if flags & 0x8000_0000 != 0 { 32 } else { 0 };
            if whole > 0 && whole < end {
                end -= whole;
            }
        }
        let start = self.start();
        if end <= start {
            return 0;
        }
        let seconds = (end - start) as f64 * 8.0 / (kbps as f64 * 1000.0);
        (seconds * rate as f64) as u64
    }
}

impl Drop for Mp3 {
    fn drop(&mut self) {
        // dr_mp3 holds the table's pointer and never frees it: unbind first.
        self.bind(std::ptr::null_mut(), 0);
        // The background build reads the same file.
        if let Some((h, shared)) = self.job.take() {
            shared.cancel.store(true, Ordering::Relaxed);
            let _ = h.join();
        }
        unsafe { dr::sonix_drmp3_close(self.h) };
    }
}

/// The header at or after `pos` that is followed by another, both matching
/// `first`: one alone can be a coincidence in the audio data, two in a row
/// practically never are.
fn resync(w: &mut Window, avail: u64, first: &[u8; 4], mut pos: u64) -> Option<u64> {
    let limit = pos + 16 * 1024;
    while pos < limit {
        let h = w.at(pos, 4, avail)?;
        let mut h4 = [0u8; 4];
        h4.copy_from_slice(h);
        if hdr_valid(&h4) && hdr_compare(first, &h4) {
            let bytes = hdr_frame_bytes(&h4);
            if bytes > 4 {
                if let Some(n) = w.at(pos + bytes as u64, 4, avail) {
                    if hdr_valid(n) && hdr_compare(first, n) {
                        return Some(pos);
                    }
                }
            }
        }
        pos += 1;
    }
    None
}

/// A Xing tag's table: for every hundredth of the duration, where it starts,
/// in 256ths of the stream. Coarse, but written from the real positions.
struct Toc {
    toc: [u8; 100],
    base: u64,  // where the tag's frame starts
    bytes: u64, // the length the table is a share of
}

fn xing_toc(w: &mut Window, avail: u64) -> Option<Toc> {
    let mut pos = 0u64;
    if let Some(h) = w.at(0, 10, avail) {
        if &h[..3] == b"ID3" {
            let size = (h[6] as u64 & 0x7f) << 21 | (h[7] as u64 & 0x7f) << 14 | (h[8] as u64 & 0x7f) << 7 | h[9] as u64 & 0x7f;
            pos = 10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 };
        }
    }
    let h = w.at(pos, 4, avail).filter(|h| hdr_valid(h))?;
    let side = side_info(h) as u64;
    let x = w.at(pos + 4 + side, 8 + 4 + 4 + 100, avail)?;
    if &x[..4] != b"Xing" {
        return None;
    }
    let flags = u32::from_be_bytes(x[4..8].try_into().unwrap());
    let mut p = 8;
    if flags & 1 != 0 {
        p += 4; // the frame count
    }
    let mut bytes = avail - pos;
    if flags & 2 != 0 {
        bytes = u32::from_be_bytes(x[p..p + 4].try_into().unwrap()) as u64;
        p += 4;
    }
    if flags & 4 == 0 || bytes == 0 {
        return None;
    }
    let mut toc = [0u8; 100];
    toc.copy_from_slice(&x[p..p + 100]);
    Some(Toc { toc, base: pos, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An MPEG-1 Layer III header, 128 kbps, 44.1 kHz, stereo, no CRC.
    const H128: [u8; 4] = [0xFF, 0xFB, 0x90, 0x00];

    /// `n` frames of 417 bytes, main_data_begin 0 (no reservoir use).
    pub(crate) fn cbr_stream(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for _ in 0..n {
            v.extend_from_slice(&H128);
            v.extend(std::iter::repeat(0u8).take(417 - 4));
        }
        v
    }

    #[test]
    fn header_helpers() {
        assert!(hdr_valid(&H128));
        assert_eq!(hdr_frame_bytes(&H128), 417);
        assert_eq!(hdr_frame_samples(&H128), 1152);
        assert_eq!(hdr_kbps(&H128), 128);
        assert_eq!(hdr_rate(&H128), 44100);
        assert_eq!(side_info(&H128), 32);
        let mut h = [0u8; 8];
        h[..4].copy_from_slice(&H128);
        h[4] = 0x80; // main_data_begin = 256
        assert_eq!(reservoir_needs(&h, 417), (256, 417 - 4 - 32));
    }

    #[test]
    fn scan_notes_points() {
        let data = cbr_stream(400); // ~10.4 s
        let p = std::env::temp_dir().join(format!("sonix-mp3ix-{}.mp3", std::process::id()));
        std::fs::write(&p, &data).unwrap();
        let path = p.to_str().unwrap();
        let (pts, scanned) = index_scan(path, 0, data.len() as u64, 0, 88200, 0, None, false).unwrap();
        assert_eq!(scanned, data.len() as u64);
        assert_eq!(pts[0], start_point(0));
        // A point every 2 s, on the first frame at or past it.
        assert_eq!(pts.len(), 1 + 5);
        assert_eq!(pts[1].pcm_frame_index, 77 * 1152);
        assert_eq!(pts[1].seek_pos_in_bytes, 77 * 417);
        // Stopping early, and a resync over a wedged tag.
        let (short, _) = index_scan(path, 0, data.len() as u64, 0, 88200, 100_000, None, false).unwrap();
        assert_eq!(short.len(), 2);
        let mut w = Window::open(path, false).unwrap();
        assert_eq!(resync(&mut w, data.len() as u64, &H128, 5), Some(417));
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn spacing_grows_for_long_tracks() {
        assert_eq!(spacing(44100, 0), 88200);
        assert_eq!(spacing(44100, 44100 * 3600 * 10), 44100 * 3600 * 10 / 2048 + 1);
    }
}
