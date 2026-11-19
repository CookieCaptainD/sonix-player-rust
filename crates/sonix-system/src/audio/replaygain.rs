//! `src/system/audio/replaygain.c`: playing a whole card at one loudness.
//!
//! Whoever tagged the file worked its loudness out once and wrote the
//! correction into the tags; the player applies it -- nothing is analysed
//! here. Off, per track, per album, or track when shuffled (album otherwise):
//! an album is corrected by one figure, so a movement meant to be quiet stays
//! quiet, and a shuffle by each track's own.

use crate::core::config;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off = 0,
    Track = 1,
    Album = 2,
    TrackWhenShuffled = 3,
}

/// What the tags say: (gain in dB, peak as a fraction of full scale).
#[derive(Clone, Copy, Debug, Default)]
pub struct Tags {
    pub track: Option<(f64, f64)>,
    pub album: Option<(f64, f64)>,
}

/// A tag asking for more than +12 dB is wrong or a very quiet recording;
/// either way that much is dangerous once the next, untagged track starts.
const GAIN_MAX_DB: f64 = 12.0;
const GAIN_MIN_DB: f64 = -30.0;

/// playlist.h's PLAYBACK_MODE_SHUFFLE and _SHUFFLE_REPEAT.
const PLAYBACK_MODE_SHUFFLE: i64 = 3;
const PLAYBACK_MODE_SHUFFLE_REPEAT: i64 = 4;

/// Q15, 32768 untouched: written at a track change, read by the audio thread.
static GAIN_Q15: AtomicI32 = AtomicI32::new(32768);
/// For the interface; a mutex, as mips32 has no 64-bit atomics.
static CURRENT_DB: Mutex<f64> = Mutex::new(0.0);

pub fn mode() -> Mode {
    match config::main().get_int("audio", "replaygain", 0) {
        1 => Mode::Track,
        2 => Mode::Album,
        3 => Mode::TrackWhenShuffled,
        _ => Mode::Off,
    }
}

pub fn set_mode(mode: Mode) {
    let mut c = config::main();
    c.set_int("audio", "replaygain", mode as i64);
    c.save();
}

/// At each track change: works the gain out once and hands it to the audio
/// thread. A file without tags plays untouched, whatever the mode.
pub fn load(tags: Option<&Tags>) {
    let mut mode = mode();
    GAIN_Q15.store(32768, Relaxed);
    *CURRENT_DB.lock().unwrap_or_else(|e| e.into_inner()) = 0.0;
    let Some(t) = tags else { return };
    if mode == Mode::Off {
        return;
    }
    if mode == Mode::TrackWhenShuffled {
        let pm = config::main().get_int("player", "playback_mode", 0);
        let shuffled = pm == PLAYBACK_MODE_SHUFFLE || pm == PLAYBACK_MODE_SHUFFLE_REPEAT;
        mode = if shuffled { Mode::Track } else { Mode::Album };
    }
    // Album mode falls back to the track figure rather than nothing, as every
    // other player does.
    let Some((db, peak)) = (if mode == Mode::Album { t.album.or(t.track) } else { t.track.or(t.album) }) else {
        return; // nothing to go on
    };
    let (q, db) = gain_q15(db, peak);
    GAIN_Q15.store(q, Relaxed);
    *CURRENT_DB.lock().unwrap_or_else(|e| e.into_inner()) = db;
    crate::log_info!("replaygain: {} {db:+.2} dB (peak {peak:.4})", if mode == Mode::Album { "album" } else { "track" });
}

/// The factor in Q15 and the dB actually applied. The peak keeps it from
/// clipping: a fold-over is more audible than the loudness difference.
fn gain_q15(db: f64, peak: f64) -> (i32, f64) {
    let mut db = db.clamp(GAIN_MIN_DB, GAIN_MAX_DB);
    let mut factor = 10f64.powf(db / 20.0);
    if peak > 0.0 && factor * peak > 1.0 {
        factor = 1.0 / peak;
        db = 20.0 * factor.log10();
    }
    // +12 dB, the ceiling above, in the same units.
    (((factor * 32768.0 + 0.5) as i32).clamp(1, 32768 * 4), db)
}

/// Whether anything is applied, for the interface to say so.
pub fn active() -> bool {
    GAIN_Q15.load(Relaxed) != 32768
}

pub fn current_db() -> f64 {
    *CURRENT_DB.lock().unwrap_or_else(|e| e.into_inner())
}

/// In place, audio thread only. Clamped: a tag can lie about its own peak.
pub fn process(frames: &mut [i16]) {
    let g = GAIN_Q15.load(Relaxed);
    if g == 32768 {
        return;
    }
    for s in frames {
        *s = ((*s as i32 * g) >> 15).clamp(-32768, 32767) as i16;
    }
}

pub fn process_s32(frames: &mut [i32]) {
    let g = GAIN_Q15.load(Relaxed) as i64;
    if g == 32768 {
        return;
    }
    for s in frames {
        *s = ((*s as i64 * g) >> 15).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains() {
        assert_eq!(gain_q15(0.0, 0.0).0, 32768);
        let (q, _) = gain_q15(-6.0, 0.5);
        assert!((q - 16423).abs() <= 1, "{q}");
        // +6 dB on a track peaking at 0.8 is capped to 1/0.8.
        let (q, db) = gain_q15(6.0, 0.8);
        assert_eq!(q, 40960);
        assert!((db - 1.938).abs() < 0.01);
        assert_eq!(gain_q15(40.0, 0.0).0, (10f64.powf(0.6) * 32768.0 + 0.5) as i32);
    }
}
