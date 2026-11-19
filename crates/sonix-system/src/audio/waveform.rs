//! `src/system/audio/waveform.c`: the shape of a track, for the layout that
//! draws it instead of a progress bar. One byte per column, how loud that
//! slice is on average (not its loudest sample: on any modern master that is
//! full scale everywhere and draws a rectangle).
//!
//! A worker decodes the file once at idle priority and keeps the answer in
//! `waveform.dat` on the card; columns are handed out as they finish, so the
//! shape fills in from the left. The worker is timid: one track at a time,
//! dropped when the track changes, waiting for the audio side to be left alone
//! for a few seconds (a whole file read when a USB DAC opens takes the memory
//! its driver wants), and giving the file's pages back behind itself. It does
//! not stop when the screen goes dark: that is when nothing else wants the core.

use super::super::decode::{self, Decoder, Format};
use crate::core::utils::isqrt64;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const BARS: usize = 48;

const CHUNK_FRAMES: usize = 4096;
/// How long the audio side must have been left alone, and how often to look.
const QUIET_MS: i64 = 3000;
const QUIET_POLL: Duration = Duration::from_millis(250);
/// Every step of the file, what lies more than the margin behind the read is
/// handed back to the kernel.
const DROP_STEP: u64 = 1024 * 1024;
const DROP_MARGIN: u64 = 256 * 1024;
/// The scale, and the highest value out of it: a column flat against the
/// box's edge is the picture of clipped audio.
const SCALE: u64 = 4096;
const CEILING: u64 = 235;

// waveform.dat: a header and fixed records of key + bars, native byte order
// (the C file's structs), so a card keeps its shapes across the port.
const MAGIC: u32 = 0x5758_4E53; // "SNXW"
const VERSION: u32 = 3; // the key covers size and mtime as well as the path
const MAX_RECORDS: u32 = 8000;
const HEADER: usize = 16;
const RECORD: usize = 8 + BARS;
/// The last few shapes in memory: skipping back, flicking between records.
const HOT: usize = 8;

/// How long the audio side has been left alone, in ms; negative while a track
/// starts or a PCM opens. Registered by the audio port; unset means quiet.
pub type QuietQuery = fn() -> i64;

struct State {
    cache_path: String,
    running: bool,
    screen_on: bool,
    wanted: String,    // the track on screen
    computing: String, // what the worker picked up
    have_path: String, // what `have` belongs to
    have: Option<[u8; BARS]>,
    partial_path: String,
    partial: [u8; BARS],
    partial_count: usize,
    quiet: Option<QuietQuery>,
}

static STATE: Mutex<State> = Mutex::new(State {
    cache_path: String::new(),
    running: false,
    screen_on: true,
    wanted: String::new(),
    computing: String::new(),
    have_path: String::new(),
    have: None,
    partial_path: String::new(),
    partial: [0; BARS],
    partial_count: 0,
    quiet: None,
});
static WAKE: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_quiet_query(q: Option<QuietQuery>) {
    state().quiet = q;
}

fn quiet_ms() -> i64 {
    state().quiet.map_or(i64::MAX, |q| q())
}

fn fnv(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(1_099_511_628_211);
    }
    h
}

/// The shape's identity: the path, the size and the modification time, so a
/// file swapped for another under the same name is worked out again.
fn path_key(path: &str) -> u64 {
    let mut h = fnv(1_469_598_103_934_665_603, path.as_bytes());
    if let Ok(m) = std::fs::metadata(path) {
        let when = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        h = fnv(h, &m.len().to_ne_bytes());
        h = fnv(h, &when.to_ne_bytes());
    }
    h
}

fn read_header(f: &mut File) -> Option<u32> {
    let mut h = [0u8; HEADER];
    f.read_exact(&mut h).ok()?;
    let w = |i: usize| u32::from_ne_bytes(h[i * 4..i * 4 + 4].try_into().unwrap());
    (w(0) == MAGIC && w(1) == VERSION && w(3) == BARS as u32 && w(2) <= MAX_RECORDS).then(|| w(2))
}

fn header_bytes(count: u32) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    for (i, v) in [MAGIC, VERSION, count, BARS as u32].iter().enumerate() {
        h[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
    }
    h
}

/// The first `count` records only: a file left short by an interrupted store
/// is not read past them.
fn cache_lookup(path: &str, key: u64) -> Option<[u8; BARS]> {
    if path.is_empty() {
        return None;
    }
    let mut f = File::open(path).ok()?;
    let count = read_header(&mut f)?;
    let mut r = [0u8; RECORD];
    for _ in 0..count {
        f.read_exact(&mut r).ok()?;
        if u64::from_ne_bytes(r[..8].try_into().unwrap()) == key {
            return Some(r[8..].try_into().unwrap());
        }
    }
    None
}

/// Appends one shape (the worker only gets here after a failed lookup). A
/// full, foreign or unreadable file is started again from scratch: losing it
/// costs some background work, not worth a compactor.
fn cache_store(path: &str, key: u64, bars: &[u8; BARS]) {
    if path.is_empty() {
        return;
    }
    let existing = OpenOptions::new().read(true).write(true).open(path).ok().and_then(|mut f| {
        let c = read_header(&mut f)?;
        (c < MAX_RECORDS).then_some((f, c))
    });
    let (mut f, count) = match existing {
        Some(x) => x,
        None => match OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path) {
            Ok(f) => (f, 0),
            Err(_) => return,
        },
    };
    let mut rec = key.to_ne_bytes().to_vec();
    rec.extend_from_slice(bars);
    let at = (HEADER + count as usize * RECORD) as u64;
    if f.seek(SeekFrom::Start(at)).is_ok() && f.write_all(&rec).is_ok() && f.seek(SeekFrom::Start(0)).is_ok() {
        let _ = f.write_all(&header_bytes(count + 1));
    }
}

/// Power to amplitude, scaled against the loudest column (a quiet recording
/// against 0 dBFS is a line), then halfway between the level and its square
/// root: a curve of about 0.7 that keeps a quiet verse readable without
/// flattening the dynamics.
fn shape(power: &[u64], counted: &[u32], out: &mut [u8]) {
    let level: Vec<u64> = power.iter().zip(counted).map(|(&p, &c)| if c > 0 { isqrt64(p / c as u64) } else { 0 }).collect();
    let loudest = level.iter().copied().max().unwrap_or(1).max(1);
    for (o, &l) in out.iter_mut().zip(&level) {
        let norm = l * SCALE / loudest;
        let curved = ((norm + isqrt64(norm * SCALE)) / 2).min(SCALE);
        *o = (curved * CEILING / SCALE) as u8;
    }
}

fn still_wanted(path: &str) -> bool {
    state().wanted == path
}

/// Hands the page cache of the file back behind the read.
struct Drop_ {
    file: Option<File>,
    upto: u64,
    start: u64,
    span: u64,
}

impl Drop_ {
    fn open(dec: &Decoder) -> Drop_ {
        let mut d = Drop_ { file: None, upto: 0, start: 0, span: 0 };
        if let Some((file, begin, end)) = dec.source_span() {
            if let Ok(f) = File::open(file) {
                let size = f.metadata().map(|m| m.len()).unwrap_or(0);
                if size > 0 {
                    d.start = (begin * size as f64) as u64;
                    d.span = ((end - begin) * size as f64) as u64;
                    d.upto = d.start;
                    d.file = Some(f);
                }
            }
        }
        d
    }

    /// Everything from the start of the track each time: the kernel lets go
    /// of a block only when the range covers all of it.
    fn behind(&mut self, fraction: f64, all: bool) {
        let Some(f) = &self.file else { return };
        let mut upto = self.start + (fraction * self.span as f64) as u64;
        if !all {
            upto = upto.saturating_sub(DROP_MARGIN);
            if upto < self.upto + DROP_STEP {
                return;
            }
        }
        if upto > self.start {
            #[cfg(target_os = "linux")]
            unsafe {
                use std::os::fd::AsRawFd;
                libc::posix_fadvise(
                    f.as_raw_fd(),
                    self.start as libc::off_t,
                    (upto - self.start) as libc::off_t,
                    libc::POSIX_FADV_DONTNEED,
                );
            }
            #[cfg(not(target_os = "linux"))]
            let _ = f;
            self.upto = upto;
        }
    }
}

enum Build {
    Ok([u8; BARS]),
    Unavailable, // there never will be a shape: no decoder, DSD, unreadable
    Cancelled,   // nothing is wrong; the question changed
}

fn publish_partial(path: &str, power: &[u64], counted: &[u32], count: usize) {
    let mut bars = [0u8; BARS];
    shape(&power[..count], &counted[..count], &mut bars[..count]);
    let mut s = state();
    if s.partial_path != path || count > s.partial_count {
        s.partial_path = path.to_owned();
        s.partial[..count].copy_from_slice(&bars[..count]);
        s.partial_count = count;
    }
}

fn build(path: &str) -> Build {
    // A plain WAV has no decoder of its own; libsndfile is one.
    let mut format = decode::detect(path);
    if format == Format::Unknown && decode::sndfile::available() {
        format = Format::Sndfile;
    }
    if format == Format::Unknown {
        return Build::Unavailable;
    }
    let Some(mut dec) = Decoder::open(path, format) else { return Build::Unavailable };
    // DSD carries a bit pattern, not a waveform.
    let (total, channels) = (dec.total_pcm_frames(), dec.channels() as usize);
    if dec.passthrough() || total == 0 || channels == 0 {
        return Build::Unavailable;
    }
    let mut buf = vec![0i16; CHUNK_FRAMES * channels];
    let mut drop = Drop_::open(&dec);
    // The mean power per column: sixty-four bits for the sum, thirty-two for
    // the count (a slice of four billion samples is an eleven-hour track).
    let mut power = [0u64; BARS];
    let mut counted = [0u32; BARS];
    // Where the current column ends, rather than a division per frame.
    let (mut done, mut column, mut published) = (0u64, 0usize, 0usize);
    let mut next_edge = total.div_ceil(BARS as u64);
    let mut result = None;
    while done < total {
        // A track starting or a PCM opening stops the read; it starts over
        // once things are quiet again.
        if !still_wanted(path) || quiet_ms() < 0 {
            result = Some(Build::Cancelled);
            break;
        }
        let got = dec.read_s16(&mut buf) as usize;
        if got == 0 {
            break;
        }
        let mut pos = 0usize;
        while pos < got {
            let absolute = done + pos as u64;
            while column + 1 < BARS && absolute >= next_edge {
                column += 1;
                next_edge = ((column as u64 + 1) * total).div_ceil(BARS as u64);
            }
            let mut take = got - pos;
            if column + 1 < BARS {
                take = take.min((next_edge - absolute) as usize);
            }
            let run = &buf[pos * channels..(pos + take) * channels];
            power[column] += run.iter().map(|&v| (v as i32 * v as i32) as u32 as u64).sum::<u64>();
            counted[column] += run.len() as u32;
            pos += take;
        }
        done += got as u64;
        drop.behind(done as f64 / total as f64, false);
        // Every column before the one being filled is finished.
        if column > published {
            published = column;
            publish_partial(path, &power, &counted, published);
        }
    }
    let ok = result.is_none();
    drop.behind(if ok { 1.0 } else { done as f64 / total as f64 }, true);
    if let Some(r) = result {
        return r;
    }
    let mut bars = [0u8; BARS];
    shape(&power, &counted, &mut bars);
    Build::Ok(bars)
}

/// Waits for the audio side to be left alone; false when the track changes.
fn wait_for_quiet(path: &str) -> bool {
    loop {
        if !still_wanted(path) {
            return false;
        }
        if quiet_ms() >= QUIET_MS {
            return true;
        }
        std::thread::sleep(QUIET_POLL);
    }
}

fn worker() {
    crate::core::thread::be_background(Some("waveform"));
    let mut hot: Vec<(u64, [u8; BARS])> = Vec::with_capacity(HOT);
    let mut hot_next = 0;
    loop {
        let (path, cache) = {
            let mut s = state();
            while s.wanted.is_empty() || s.wanted == s.have_path {
                s = WAKE.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            s.computing = s.wanted.clone();
            (s.wanted.clone(), s.cache_path.clone())
        };
        let key = path_key(&path);
        let outcome = if let Some((_, b)) = hot.iter().find(|(k, _)| *k == key) {
            Build::Ok(*b)
        } else if let Some(b) = cache_lookup(&cache, key) {
            crate::log_err!("waveform: '{path}' was already worked out");
            Build::Ok(b)
        } else if !wait_for_quiet(&path) {
            Build::Cancelled
        } else {
            let began = Instant::now();
            let b = build(&path);
            match &b {
                Build::Ok(bars) => {
                    cache_store(&cache, key, bars);
                    crate::log_err!("waveform: '{path}' worked out in {} ms", began.elapsed().as_millis());
                }
                Build::Unavailable => crate::log_err!("waveform: nothing to draw for '{path}'"),
                Build::Cancelled => {}
            }
            b
        };
        if let Build::Ok(b) = &outcome {
            if !hot.iter().any(|(k, _)| *k == key) {
                if hot.len() < HOT {
                    hot.push((key, *b));
                } else {
                    hot[hot_next] = (key, *b);
                }
                hot_next = (hot_next + 1) % HOT;
            }
        }
        let mut s = state();
        s.computing.clear();
        // A shape, or the settled answer that there is none: both written down,
        // or the question spins. A cancelled job leaves no trace at all, so the
        // work starts again if the track comes back.
        if s.wanted == path {
            match outcome {
                Build::Ok(b) => {
                    s.have_path = path;
                    s.have = Some(b);
                }
                Build::Unavailable => {
                    s.have_path = path;
                    s.have = None;
                }
                Build::Cancelled => {}
            }
        }
    }
}

/// Where waveform.dat lives (normally `<card>/.local`). A directory that
/// cannot be written leaves the cache off; shapes are then computed each time.
pub fn set_cache_dir(sd_root: &str) {
    let mut path = String::new();
    if !sd_root.is_empty() {
        let dir = format!("{sd_root}/.local");
        let _ = std::fs::create_dir(&dir);
        path = format!("{dir}/waveform.dat");
        if let Err(e) = OpenOptions::new().append(true).create(true).open(&path) {
            crate::log_err!("waveform: '{path}' cannot be written ({e}); shapes will be computed every time");
            path.clear();
        }
    }
    state().cache_path = path;
}

/// Starts the worker; safe to call more than once.
pub fn start() {
    {
        let mut s = state();
        if s.running {
            return;
        }
        s.running = true;
    }
    if std::thread::Builder::new().name("waveform".into()).spawn(worker).is_err() {
        state().running = false;
        crate::log_err!("waveform: no thread; the alternative layout will draw no shapes");
    }
}

/// The track on screen: answers from what is known at once, and otherwise
/// puts the worker on it (abandoning whatever it was doing). Fills `out` from
/// the left and returns how many columns: all of them, fewer while the file is
/// still being read, 0 when nothing is known or the file has no shape.
pub fn get(path: &str, out: &mut [u8; BARS]) -> usize {
    if path.is_empty() {
        return 0;
    }
    let mut s = state();
    if s.wanted != path {
        s.wanted = path.to_owned();
        WAKE.notify_one();
    }
    if s.have_path == path {
        match s.have {
            Some(b) => {
                *out = b;
                BARS
            }
            None => 0,
        }
    } else if s.partial_count > 0 && s.partial_path == path {
        let n = s.partial_count;
        out[..n].copy_from_slice(&s.partial[..n]);
        n
    } else {
        0
    }
}

/// Whether the worker is on `path` now: "working on it", not "nothing here".
pub fn pending(path: &str) -> bool {
    let s = state();
    !path.is_empty() && (s.computing == path || (s.wanted == path && s.have_path != path))
}

/// Records the screen state and nudges the worker on the way back; it does
/// not hold the worker back.
pub fn set_screen_on(on: bool) {
    let mut s = state();
    let woken = on && !s.screen_on;
    s.screen_on = on;
    if woken {
        WAKE.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_scales_to_the_loudest() {
        let power = [100 * 100 * 10, 1000 * 1000 * 10, 0];
        let counted = [10, 10, 0];
        let mut out = [0u8; 3];
        shape(&power, &counted, &mut out);
        assert_eq!(out[1], CEILING as u8);
        assert_eq!(out[2], 0);
        // 0.1 of the loudest: halfway between 0.1 and sqrt(0.1).
        let expect = ((409 + isqrt64(409 * SCALE)) / 2) * CEILING / SCALE;
        assert_eq!(out[0] as u64, expect);
    }

    #[test]
    fn cache_file_round_trip() {
        let p = std::env::temp_dir().join(format!("sonix-wave-{}.dat", std::process::id()));
        let path = p.to_str().unwrap();
        let _ = std::fs::remove_file(path);
        let a = [7u8; BARS];
        let b = [9u8; BARS];
        cache_store(path, 1, &a);
        cache_store(path, 2, &b);
        assert_eq!(cache_lookup(path, 2), Some(b));
        assert_eq!(cache_lookup(path, 1), Some(a));
        assert_eq!(cache_lookup(path, 3), None);
        assert_eq!(std::fs::metadata(path).unwrap().len() as usize, HEADER + 2 * RECORD);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn worker_shapes_an_mp3() {
        // A CBR stream of silence decodes to zeros: the shape is all zero, but
        // it is a settled answer with every column.
        let mut data = Vec::new();
        for _ in 0..200 {
            data.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            data.extend(std::iter::repeat(0u8).take(413));
        }
        let p = std::env::temp_dir().join(format!("sonix-wave-{}.mp3", std::process::id()));
        std::fs::write(&p, &data).unwrap();
        let path = p.to_string_lossy().replace('\\', "/");
        assert!(matches!(build(&path), Build::Cancelled)); // nobody asked for it
        state().wanted = path.clone();
        match build(&path) {
            Build::Ok(bars) => assert!(bars.iter().all(|&b| b == 0)),
            _ => panic!("no shape"),
        }
        std::fs::remove_file(&p).unwrap();
    }
}
