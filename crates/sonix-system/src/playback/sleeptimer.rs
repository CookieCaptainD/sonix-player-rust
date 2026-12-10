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

// ---------------------------------------------------------------------------
// the automatic one: a night window in which whatever plays (music, a book,
// a podcast) stops by itself after a while without any input. Independent of
// the three above; counts only while playing, every input starts it afresh,
// and it ends with the window.
// ---------------------------------------------------------------------------

/// [power] auto_sleep, auto_sleep_start, auto_sleep_end (minutes of the day),
/// auto_sleep_minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoConfig {
    pub enabled: bool,
    /// Minute of the day the window opens, 0..1439.
    pub start: i32,
    /// Minute of the day it closes; before `start` the window crosses midnight.
    pub end: i32,
    pub minutes: i32,
}

pub const AUTO_DEFAULT: AutoConfig = AutoConfig { enabled: false, start: 21 * 60 + 30, end: 6 * 60, minutes: 30 };
const AUTO_SECTION: &str = "power";
const DAY_MINUTES: i32 = 24 * 60;

#[derive(Clone, Copy)]
struct Auto {
    cfg: AutoConfig,
    counting: bool,
    remaining_ms: i64,
    last: Option<Instant>,
    /// The input idle time at the last tick: smaller now means input since.
    last_idle: u32,
}

static AUTO: Mutex<Auto> = Mutex::new(Auto { cfg: AUTO_DEFAULT, counting: false, remaining_ms: 0, last: None, last_idle: 0 });

fn auto() -> std::sync::MutexGuard<'static, Auto> {
    AUTO.lock().unwrap_or_else(|e| e.into_inner())
}

fn clamp_minute_of_day(m: i64) -> i32 {
    m.clamp(0, DAY_MINUTES as i64 - 1) as i32
}

/// Whether `minute` (of the day) lies in [start, end); the window may cross
/// midnight. start == end is the whole day.
pub fn in_window(minute: i32, start: i32, end: i32) -> bool {
    if start == end {
        true
    } else if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

/// One tick of the automatic timer. `now_minute` None: the clock is not set,
/// there is no window. True exactly once, when the time runs out.
fn auto_step(a: &mut Auto, playing: bool, now_minute: Option<i32>, idle_ms: u32, elapsed_ms: i64) -> bool {
    let c = a.cfg;
    let active = c.enabled && c.minutes > 0 && playing && now_minute.is_some_and(|m| in_window(m, c.start, c.end));
    let input = idle_ms < a.last_idle;
    a.last_idle = idle_ms;
    if !active {
        a.counting = false;
        a.remaining_ms = 0;
        return false;
    }
    if !a.counting || input {
        if !a.counting {
            crate::log_err!("sleeptimer: automatic, {} min", c.minutes);
        }
        a.counting = true;
        a.remaining_ms = c.minutes as i64 * 60_000;
        return false;
    }
    a.remaining_ms -= elapsed_ms;
    if a.remaining_ms <= 0 {
        a.counting = false;
        a.remaining_ms = 0;
        crate::log_err!("sleeptimer: automatic, time is up; stopping");
        return true;
    }
    false
}

/// The minute of the local day, None while the clock is not set.
#[cfg(unix)]
pub fn local_minute() -> Option<i32> {
    if !crate::device::clock::is_set() {
        return None;
    }
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return None;
    }
    Some(tm.tm_hour * 60 + tm.tm_min)
}

#[cfg(not(unix))]
pub fn local_minute() -> Option<i32> {
    None
}

#[cfg(target_os = "linux")]
fn input_idle() -> u32 {
    crate::device::power::input_idle()
}

/// No input to watch: never reset.
#[cfg(not(target_os = "linux"))]
fn input_idle() -> u32 {
    u32::MAX
}

/// Reads the automatic timer's settings from the config.
pub fn auto_init() {
    let c = config::main();
    let d = AUTO_DEFAULT;
    let cfg = AutoConfig {
        enabled: c.get_bool(AUTO_SECTION, "auto_sleep", d.enabled),
        start: clamp_minute_of_day(c.get_int(AUTO_SECTION, "auto_sleep_start", d.start as i64)),
        end: clamp_minute_of_day(c.get_int(AUTO_SECTION, "auto_sleep_end", d.end as i64)),
        minutes: clamp(c.get_int(AUTO_SECTION, "auto_sleep_minutes", d.minutes as i64) as i32).max(1),
    };
    drop(c);
    let mut a = auto();
    a.cfg = cfg;
    a.counting = false;
}

pub fn auto_config() -> AutoConfig {
    auto().cfg
}

/// Saves and applies; a running stretch starts afresh with the new values.
pub fn set_auto_config(cfg: AutoConfig) {
    let cfg = AutoConfig { start: clamp_minute_of_day(cfg.start as i64), end: clamp_minute_of_day(cfg.end as i64), minutes: clamp(cfg.minutes).max(1), ..cfg };
    {
        let mut a = auto();
        if a.cfg == cfg {
            return;
        }
        a.cfg = cfg;
        a.counting = false;
    }
    let mut c = config::main();
    c.set_bool(AUTO_SECTION, "auto_sleep", cfg.enabled);
    c.set_int(AUTO_SECTION, "auto_sleep_start", cfg.start as i64);
    c.set_int(AUTO_SECTION, "auto_sleep_end", cfg.end as i64);
    c.set_int(AUTO_SECTION, "auto_sleep_minutes", cfg.minutes as i64);
    c.save();
}

fn eligible(kind: Option<Kind>) -> bool {
    matches!(kind, Some(Kind::Music) | Some(Kind::Audiobook))
}

/// Whether the tick has to run for the automatic timer: on and an eligible
/// kind plays (music or audiobook). The window is the tick's to check; the
/// clock must be set for the window to mean anything.
pub fn auto_armed() -> bool {
    let c = auto().cfg;
    c.enabled && c.minutes > 0 && eligible(s().playing) && local_minute().is_some()
}

pub fn auto_running() -> bool {
    auto().counting
}

/// Seconds left on the automatic timer, 0 when not counting.
pub fn auto_remaining() -> i32 {
    let a = auto();
    if a.counting {
        ((a.remaining_ms + 999) / 1000) as i32
    } else {
        0
    }
}

/// The automatic timer's tick, on the sleep tick: true exactly once, when it
/// runs out.
pub fn auto_expired() -> bool {
    let playing = eligible(s().playing);
    let minute = local_minute();
    let idle = input_idle();
    let mut a = auto();
    let now = Instant::now();
    let elapsed = a.last.map_or(0, |l| now.saturating_duration_since(l).as_millis() as i64);
    a.last = Some(now);
    auto_step(&mut a, playing, minute, idle, elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_plain_and_across_midnight() {
        // 08:00 - 12:00
        assert!(in_window(480, 480, 720));
        assert!(in_window(719, 480, 720));
        assert!(!in_window(720, 480, 720));
        assert!(!in_window(479, 480, 720));
        // 21:30 - 06:00, across midnight
        let (s, e) = (AUTO_DEFAULT.start, AUTO_DEFAULT.end);
        assert!(in_window(21 * 60 + 30, s, e));
        assert!(in_window(23 * 60 + 59, s, e));
        assert!(in_window(0, s, e));
        assert!(in_window(5 * 60 + 59, s, e));
        assert!(!in_window(6 * 60, s, e));
        assert!(!in_window(12 * 60, s, e));
        assert!(!in_window(21 * 60 + 29, s, e));
        // equal: the whole day
        assert!(in_window(0, 300, 300) && in_window(1439, 300, 300));
    }

    fn armed(minutes: i32) -> Auto {
        Auto { cfg: AutoConfig { enabled: true, minutes, ..AUTO_DEFAULT }, counting: false, remaining_ms: 0, last: None, last_idle: 0 }
    }

    const NIGHT: Option<i32> = Some(23 * 60);
    const DAY: Option<i32> = Some(12 * 60);

    #[test]
    fn auto_counts_and_expires_in_the_window() {
        let mut a = armed(2);
        assert!(!auto_step(&mut a, true, NIGHT, 1000, 0));
        assert!(a.counting && a.remaining_ms == 120_000);
        assert!(!auto_step(&mut a, true, NIGHT, 61_000, 60_000));
        assert_eq!(a.remaining_ms, 60_000);
        assert!(auto_step(&mut a, true, NIGHT, 121_000, 60_000));
        assert!(!a.counting);
    }

    #[test]
    fn auto_input_resets() {
        let mut a = armed(2);
        auto_step(&mut a, true, NIGHT, 0, 0);
        auto_step(&mut a, true, NIGHT, 90_000, 90_000);
        assert_eq!(a.remaining_ms, 30_000);
        // a touch: the idle time dropped
        assert!(!auto_step(&mut a, true, NIGHT, 200, 1000));
        assert_eq!(a.remaining_ms, 120_000);
        assert!(!auto_step(&mut a, true, NIGHT, 100_200, 100_000));
        assert_eq!(a.remaining_ms, 20_000);
    }

    #[test]
    fn auto_only_while_playing_in_the_window_and_enabled() {
        let mut a = armed(2);
        // outside the window, not playing, no clock: nothing counts
        assert!(!auto_step(&mut a, true, DAY, 0, 0) && !a.counting);
        assert!(!auto_step(&mut a, false, NIGHT, 0, 0) && !a.counting);
        assert!(!auto_step(&mut a, true, None, 0, 0) && !a.counting);
        // a pause drops the stretch; playing again is a fresh one
        auto_step(&mut a, true, NIGHT, 0, 0);
        auto_step(&mut a, true, NIGHT, 100_000, 100_000);
        auto_step(&mut a, false, NIGHT, 100_000, 1000);
        assert!(!a.counting);
        auto_step(&mut a, true, NIGHT, 101_000, 1000);
        assert_eq!(a.remaining_ms, 120_000);
        // the window closes: cancelled at once, playback goes on
        assert!(!auto_step(&mut a, true, Some(6 * 60), 102_000, 1000));
        assert!(!a.counting);
        // switched off
        a.cfg.enabled = false;
        assert!(!auto_step(&mut a, true, NIGHT, 0, 0) && !a.counting);
    }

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
