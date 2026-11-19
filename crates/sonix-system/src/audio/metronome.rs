//! `src/system/audio/metronome.c`: a click on every beat, the first of each
//! bar higher and louder, synthesised here and written to the external PCM
//! of the audio module. Never together with music: it does not start over
//! anything playing, and whatever starts while it clicks takes the output.
//!
//! The beats are counted in samples, not on a timer, so the tempo holds as
//! long as the DAC's clock does. A tempo change applies from the beat that is
//! sounding.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const BPM_MIN: i32 = 30;
pub const BPM_MAX: i32 = 250;
pub const BEATS_MAX: i32 = 7;

const RATE: u32 = 44100;
const CHUNK: usize = 441; // 10 ms
/// Short, so the click is heard when the pendulum says: the output is opened
/// with this much buffer and every timestamp is shifted by it.
const BUFFER_MS: u64 = 46;
const CLICK_FRAMES: usize = (RATE * 60 / 1000) as usize;
const CLICK_ATTACK_S: f64 = 0.001;
const CLICK_FADE_FRAMES: usize = (RATE * 5 / 1000) as usize;
const STRONG_HZ: f64 = 1760.0;
const WEAK_HZ: f64 = 1320.0;
/// Each open waits out a busy device for two seconds; a paused track lets go
/// of it within five.
const OPEN_TRIES: u32 = 3;
/// The beats the page may still ask about: enough for the output's buffer.
const MARKS: usize = 16;

/// The audio module's "external" PCM, registered by its port: whether
/// something (a track, a station) is playing, opening the output and waiting
/// out a paused track, whether something else wants the output, writing
/// interleaved 16-bit frames (frames written, negative on error), and
/// handing it back.
pub trait ExternalPcm: Send + Sync {
    fn busy(&self) -> bool;
    fn begin_yielding(&self, rate: u32, channels: u32, bits: u32, buffer_ms: u32) -> bool;
    fn wanted(&self) -> bool;
    fn write(&self, frames: &[i16]) -> i32;
    fn end(&self);
}

static OUTPUT: Mutex<Option<Arc<dyn ExternalPcm>>> = Mutex::new(None);

pub fn set_output(out: Option<Arc<dyn ExternalPcm>>) {
    *OUTPUT.lock().unwrap_or_else(|e| e.into_inner()) = out;
}

#[derive(Clone, Copy, Default)]
struct Mark {
    heard: Option<Instant>, // when the click reaches the output
    interval_us: u32,
    count: u32,
    beat: i32,
}

struct Shared {
    bpm: i32,
    beats: i32,
    bar_restart: bool,
    marks: [Mark; MARKS],
    count: usize,
    head: usize, // next slot to write
}

static SHARED: Mutex<Shared> =
    Mutex::new(Shared { bpm: 100, beats: 4, bar_restart: false, marks: [Mark { heard: None, interval_us: 0, count: 0, beat: 0 }; MARKS], count: 0, head: 0 });
static STOP: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(true);
static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn shared() -> std::sync::MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

/// A bright tone and its octave, struck in a millisecond and dying away,
/// faded to nothing at the end.
fn synth_click(hz: f64, level: f64, decay_ms: f64) -> Vec<i16> {
    (0..CLICK_FRAMES)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            let mut env = (if t < CLICK_ATTACK_S { t / CLICK_ATTACK_S } else { 1.0 }) * (-t * 1000.0 / decay_ms).exp();
            if i >= CLICK_FRAMES - CLICK_FADE_FRAMES {
                env *= (CLICK_FRAMES - i) as f64 / CLICK_FADE_FRAMES as f64;
            }
            let tone = ((2.0 * PI * hz * t).sin() + 0.35 * (4.0 * PI * hz * t).sin()) / 1.35;
            (32767.0 * level * env * tone).round() as i16
        })
        .collect()
}

fn publish(m: Mark) {
    let mut s = shared();
    let head = s.head;
    s.marks[head] = m;
    s.head = (head + 1) % MARKS;
    s.count = (s.count + 1).min(MARKS);
}

/// Writes ten milliseconds at a time: silence, with a click wherever a beat
/// falls. Paced by the PCM; an output that never makes it wait is paced by
/// the clock instead, so the beats keep time.
fn clicker(out: Arc<dyn ExternalPcm>, strong: Vec<i16>, weak: Vec<i16>) {
    if out.busy() {
        crate::log_info!("metronome: something started playing; not starting");
        DONE.store(true, Relaxed);
        return;
    }
    // A paused track keeps the DAC for a few seconds: waited out, not stopped.
    let mut open = false;
    for _ in 0..OPEN_TRIES {
        if STOP.load(Relaxed) || open {
            break;
        }
        open = out.begin_yielding(RATE, 2, 16, BUFFER_MS as u32);
    }
    if !open {
        if !STOP.load(Relaxed) {
            crate::log_err!("metronome: no PCM; nothing to click on");
        }
        DONE.store(true, Relaxed);
        return;
    }
    crate::core::thread::be_realtime(Some("metronome"), 10);

    let mut buf = [0i16; CHUNK * 2];
    let mut frame = 0u64;
    let buffer = Duration::from_millis(BUFFER_MS);
    // When frame 0 would be heard, less one buffer.
    let mut origin = Instant::now();
    let (mut last_beat, mut any, mut bar_pos, mut count) = (0f64, false, 0i32, 0u32);
    let mut click: Option<(&[i16], usize)> = None;

    while !STOP.load(Relaxed) {
        if out.wanted() {
            crate::log_info!("metronome: something else wants the output; stopping");
            break;
        }
        let (interval, beats) = {
            let mut s = shared();
            if std::mem::take(&mut s.bar_restart) {
                bar_pos = 0;
            }
            (RATE as f64 * 60.0 / s.bpm as f64, s.beats)
        };
        let mut found: Vec<(Mark, usize)> = Vec::new();
        for f in 0..CHUNK {
            let at = (frame + f as u64) as f64;
            if !any || at >= last_beat + interval {
                // On the grid when the beat is the one expected; from here when
                // the tempo has just gone up past where the grid was.
                last_beat = if any && at - (last_beat + interval) < 1.0 { last_beat + interval } else { at };
                any = true;
                let beat = bar_pos % beats;
                click = Some((if beats > 1 && beat == 0 { &strong[..] } else { &weak[..] }, 0));
                found.push((Mark { heard: None, interval_us: (interval * 1e6 / RATE as f64) as u32, count, beat }, f));
                bar_pos = (beat + 1) % beats;
                count = count.wrapping_add(1);
            }
            let mut s = 0;
            if let Some((c, at)) = click.as_mut() {
                s = c[*at];
                *at += 1;
                if *at >= CLICK_FRAMES {
                    click = None;
                }
            }
            buf[f * 2] = s;
            buf[f * 2 + 1] = s;
        }

        let before = Instant::now();
        let written = out.write(&buf);
        let mut written_at = Instant::now();
        frame += CHUNK as u64;
        let frame_time = Duration::from_micros(frame * 1_000_000 / RATE as u64);
        if written > 0 && written_at - before >= Duration::from_millis(1) {
            // The output made the write wait: it keeps time, the clock follows.
            origin = written_at + buffer - frame_time;
        } else if origin + frame_time > written_at + buffer {
            // An output that takes everything at once, or nothing: real time is
            // kept here, one buffer ahead at most.
            let lead = origin + frame_time - written_at - buffer;
            std::thread::sleep(lead);
            written_at += lead;
        }
        // The last frame of the chunk is heard one buffer from now.
        for (mut m, offset) in found {
            m.heard = Some(written_at + buffer - Duration::from_micros((CHUNK - offset) as u64 * 1_000_000 / RATE as u64));
            publish(m);
        }
    }
    out.end();
    DONE.store(true, Relaxed);
}

/// Starts the clicking thread and returns at once. False when it is already
/// running, no output is registered, or the thread cannot be made.
pub fn start() -> bool {
    if running() {
        return false;
    }
    stop();
    let Some(out) = OUTPUT.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return false };
    let strong = synth_click(STRONG_HZ, 0.80, 14.0);
    let weak = synth_click(WEAK_HZ, 0.55, 10.0);
    {
        let mut s = shared();
        s.count = 0;
        s.head = 0;
        s.bar_restart = true;
    }
    STOP.store(false, Relaxed);
    DONE.store(false, Relaxed);
    match std::thread::Builder::new().name("metronome".into()).spawn(move || clicker(out, strong, weak)) {
        Ok(h) => {
            *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            crate::log_info!("metronome: started at {} bpm, {} beats in a bar", bpm(), beats());
            true
        }
        Err(_) => {
            DONE.store(true, Relaxed);
            false
        }
    }
}

/// Stops the clicking and hands the output back; waits for the thread.
pub fn stop() {
    let Some(h) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    STOP.store(true, Relaxed);
    let _ = h.join();
    crate::log_info!("metronome: stopped");
}

pub fn running() -> bool {
    THREAD.lock().unwrap_or_else(|e| e.into_inner()).is_some() && !DONE.load(Relaxed)
}

pub fn set_bpm(bpm: i32) {
    shared().bpm = bpm.clamp(BPM_MIN, BPM_MAX);
}

pub fn bpm() -> i32 {
    shared().bpm
}

/// 1 to BEATS_MAX; with 1 nothing is accented. A change starts a new bar.
pub fn set_beats(beats: i32) {
    let beats = beats.clamp(1, BEATS_MAX);
    let mut s = shared();
    if beats != s.beats {
        s.beats = beats;
        s.bar_restart = true;
    }
}

pub fn beats() -> i32 {
    shared().beats
}

/// The beat being heard now: its place in the bar, how many have sounded
/// (so a pendulum knows its direction), and 0..1 of the interval. Timed by
/// when the click reaches the output. `None` before anything sounded.
pub fn position() -> Option<(i32, u32, f32)> {
    let now = Instant::now();
    let s = shared();
    (1..=s.count).find_map(|i| {
        let m = s.marks[(s.head + MARKS - i) % MARKS];
        let heard = m.heard.filter(|&h| h <= now)?;
        let p = if m.interval_us != 0 { (now - heard).as_micros() as f32 / m.interval_us as f32 } else { 0.0 };
        Some((m.beat, m.count, p.min(1.0)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// An output that takes everything and counts it.
    struct Sink(AtomicU64);
    impl ExternalPcm for Sink {
        fn busy(&self) -> bool {
            false
        }
        fn begin_yielding(&self, _: u32, _: u32, _: u32, _: u32) -> bool {
            true
        }
        fn wanted(&self) -> bool {
            false
        }
        fn write(&self, frames: &[i16]) -> i32 {
            self.0.fetch_add((frames.len() / 2) as u64, Relaxed);
            (frames.len() / 2) as i32
        }
        fn end(&self) {}
    }

    #[test]
    fn clicks_and_keeps_time() {
        let c = synth_click(STRONG_HZ, 0.8, 14.0);
        assert_eq!(c.len(), CLICK_FRAMES);
        assert_eq!(c[0], 0);
        assert!(c.iter().map(|s| s.unsigned_abs()).max().unwrap() > 15000);
        assert!(c[CLICK_FRAMES - 1].unsigned_abs() < 200);

        let sink = Arc::new(Sink(AtomicU64::new(0)));
        set_output(Some(sink.clone()));
        set_bpm(240);
        set_beats(3);
        assert!(start());
        assert!(!start());
        std::thread::sleep(Duration::from_millis(400));
        assert!(running());
        let (beat, count, phase) = position().unwrap();
        assert!(beat < 3 && count >= 1 && (0.0..=1.0).contains(&phase));
        stop();
        assert!(!running());
        // Paced by the clock: about 400 ms of frames, not a runaway.
        let frames = sink.0.load(Relaxed);
        assert!(frames > 8000 && frames < 30000, "{frames}");
        set_output(None);
    }
}
