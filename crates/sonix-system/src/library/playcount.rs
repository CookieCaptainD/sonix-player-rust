//! `playcount.c`: how many times each track has been played, by Last.fm's
//! rule (only time actually playing counts; a restart is a new play). The
//! count is written through `library::note_play`.

use std::sync::Mutex;
use std::time::Instant;

/// A longer gap between two calls is the device asleep.
const STEP_MAX_SECS: f64 = 5.0;
/// Back at the start after being this far in: played again.
const AGAIN_NEAR_START_SECS: f64 = 5.0;
const AGAIN_BACK_SECS: f64 = 10.0;

pub struct Playback<'a> {
    pub playing: bool,
    pub file: &'a str,
    pub position: f64,
    pub duration: f64,
    /// A station, an audiobook or a podcast: never counted.
    pub skip: bool,
}

#[derive(Default)]
struct Play {
    file: String,
    skip: bool,
    counted: bool,
    was_playing: bool,
    listened: f64,
    last_tick: f64,
    last_position: f64,
}

static PLAY: Mutex<Option<Play>> = Mutex::new(None);

fn now_seconds() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// The core of note_playback, with the clock passed in; Some(file) when
/// this call made the play count.
fn step(p: &mut Play, now: &Playback, t: f64) -> Option<String> {
    let same = !p.file.is_empty() && p.file == now.file;
    let again = same && now.position < AGAIN_NEAR_START_SECS && now.position + AGAIN_BACK_SECS < p.last_position;
    if now.playing && !now.file.is_empty() && (!same || again) {
        *p = Play { file: now.file.to_string(), skip: now.skip, counted: false, was_playing: true, listened: 0.0, last_tick: t, last_position: now.position };
        return None;
    }
    if !same {
        p.file.clear();
        return None;
    }
    if now.playing && p.was_playing {
        let step = t - p.last_tick;
        if step > 0.0 && step < STEP_MAX_SECS {
            p.listened += step;
        }
    }
    p.was_playing = now.playing;
    p.last_tick = t;
    p.last_position = now.position;
    if !p.counted && !p.skip && crate::lastfm::play_counts(now.duration, p.listened) {
        p.counted = true;
        return Some(p.file.clone());
    }
    None
}

/// GUI thread, about once a second.
pub fn note_playback(now: &Playback) {
    let t = now_seconds();
    let (counted, started) = {
        let mut g = PLAY.lock().unwrap_or_else(|e| e.into_inner());
        let p = g.get_or_insert_with(Play::default);
        let counted = step(p, now, t);
        // step() opened a new play when it reset the record at this tick.
        let started = now.playing && !p.file.is_empty() && p.listened == 0.0 && p.last_tick == t && !p.counted;
        (counted, started.then(|| p.file.clone()))
    };
    if let Some(file) = started {
        crate::sync::on_play_started(&file);
    }
    if let Some(file) = counted {
        crate::sync::on_play_counted(&file);
        super::library::note_play(&file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_once_and_again() {
        let mut p = Play::default();
        let at = |pos: f64, playing: bool| Playback { playing, file: "/a.flac", position: pos, duration: 60.0, skip: false };
        assert_eq!(step(&mut p, &at(0.0, true), 0.0), None);
        let mut counted = 0;
        for s in 1..40 {
            counted += step(&mut p, &at(s as f64, true), s as f64).is_some() as i32;
        }
        assert_eq!(counted, 1);
        // Paused: no listening time.
        assert_eq!(step(&mut p, &at(40.0, false), 100.0), None);
        // Started again from the top: a new play.
        assert_eq!(step(&mut p, &at(0.0, true), 101.0), None);
        assert!(!p.counted);
    }
}
