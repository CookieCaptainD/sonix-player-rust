//! `sleeptimer.c`: the player stops by itself after a while. One timer per
//! kind of listening, each with its own switch and length; a stretch starts
//! fresh at every transition into playing that kind and counts only while
//! it plays, against the monotonic clock.

use crate::core::config;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The card, Tidal and Qobuz.
    Music = 0,
    Audiobook,
    Podcast,
}

const COUNT: usize = 3;
/// A whole day: a hand-edited config cannot arm something that never ends.
const MAX_MINUTES: i32 = 23 * 60 + 59;

/// (section, name) per kind; the keys are sleep_timer and sleep_minutes.
const PROFILES: [(&str, &str); COUNT] = [("player", "music"), ("audiobook", "audiobook"), ("podcast", "podcast")];

#[derive(Clone, Copy)]
struct Timer {
    enabled: bool,
    minutes: i32,
    counting: bool,
    remaining_ms: i64,
    last: Option<Instant>,
}

struct State {
    timers: [Timer; COUNT],
    playing: Option<Kind>,
}

static S: Mutex<State> = Mutex::new(State { timers: [Timer { enabled: false, minutes: 0, counting: false, remaining_ms: 0, last: None }; COUNT], playing: None });

fn s() -> std::sync::MutexGuard<'static, State> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

fn clamp(m: i32) -> i32 {
    m.clamp(0, MAX_MINUTES)
}

/// Reads all three from the config.
pub fn init() {
    let c = config::main();
    let mut s = s();
    for (i, (section, _)) in PROFILES.iter().enumerate() {
        s.timers[i] = Timer { enabled: c.get_int(section, "sleep_timer", 0) != 0, minutes: clamp(c.get_int(section, "sleep_minutes", 0) as i32), counting: false, remaining_ms: 0, last: None };
    }
    s.playing = None;
}

pub fn enabled(k: Kind) -> bool {
    s().timers[k as usize].enabled
}

pub fn minutes(k: Kind) -> i32 {
    s().timers[k as usize].minutes
}

/// The one place a stretch starts or stops.
fn restart(s: &mut State, i: usize) {
    let playing = s.playing.map(|k| k as usize) == Some(i);
    let t = &mut s.timers[i];
    t.counting = playing && t.enabled && t.minutes > 0;
    t.remaining_ms = if t.counting { t.minutes as i64 * 60_000 } else { 0 };
    t.last = Some(Instant::now());
}

fn save(section: &str, key: &str, v: i32) {
    let mut c = config::main();
    c.set(section, key, &v.to_string());
    c.save();
}

pub fn set_enabled(k: Kind, on: bool) {
    let i = k as usize;
    {
        let mut s = s();
        if s.timers[i].enabled == on {
            return;
        }
        s.timers[i].enabled = on;
        restart(&mut s, i);
    }
    save(PROFILES[i].0, "sleep_timer", on as i32);
}

/// A new stretch from now, not an edit of the one running.
pub fn set_minutes(k: Kind, minutes: i32) {
    let i = k as usize;
    let minutes = clamp(minutes);
    {
        let mut s = s();
        if s.timers[i].minutes == minutes {
            return;
        }
        s.timers[i].minutes = minutes;
        restart(&mut s, i);
    }
    save(PROFILES[i].0, "sleep_minutes", minutes);
}

/// Which kind is playing, None for none of them.
pub fn note_playing(k: Option<Kind>) {
    let mut s = s();
    if s.playing == k {
        return;
    }
    s.playing = k;
    for i in 0..COUNT {
        restart(&mut s, i);
        if s.timers[i].counting {
            crate::log_err!("sleeptimer: {}, {} min", PROFILES[i].1, s.timers[i].minutes);
        }
    }
}

pub fn running(k: Kind) -> bool {
    s().timers[k as usize].counting
}

pub fn any_running() -> bool {
    s().timers.iter().any(|t| t.counting)
}

/// True exactly once, on the tick the time runs out.
pub fn expired(k: Kind) -> bool {
    let mut s = s();
    let t = &mut s.timers[k as usize];
    if !t.counting {
        return false;
    }
    let now = Instant::now();
    let elapsed = t.last.map_or(0, |l| now.saturating_duration_since(l).as_millis() as i64);
    t.last = Some(now);
    if elapsed >= t.remaining_ms {
        t.counting = false;
        t.remaining_ms = 0;
        crate::log_err!("sleeptimer: {}, time is up; stopping", PROFILES[k as usize].1);
        return true;
    }
    t.remaining_ms -= elapsed;
    false
}

/// Seconds left, 0 when not counting.
pub fn remaining(k: Kind) -> i32 {
    let s = s();
    let t = &s.timers[k as usize];
    if t.counting {
        ((t.remaining_ms + 999) / 1000) as i32
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretches() {
        {
            let mut s = s();
            s.timers[0] = Timer { enabled: true, minutes: 2, counting: false, remaining_ms: 0, last: None };
            s.playing = None;
        }
        assert!(!running(Kind::Music));
        note_playing(Some(Kind::Music));
        assert!(running(Kind::Music) && !running(Kind::Podcast));
        assert_eq!(remaining(Kind::Music), 120);
        assert!(!expired(Kind::Music));
        s().timers[0].remaining_ms = 0;
        assert!(expired(Kind::Music) && !expired(Kind::Music));
        note_playing(None);
        assert!(!any_running());
    }
}
