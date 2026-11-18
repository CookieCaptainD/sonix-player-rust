//! The effects of the equaliser module that are not filters: soundfield,
//! balance, mono and crossfeed. Integer arithmetic throughout, as in C; the
//! audio thread reads the settings per buffer.

use crate::core::config::{self, ConfigStore};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::sync::Mutex;

fn clamp_step(v: i32, min: i32, max: i32, step: i32) -> i32 {
    let v = v.clamp(min, max);
    min + ((v - min + step / 2) / step) * step
}

fn save_int(section: &str, key: &str, value: i64) {
    let mut c = config::main();
    c.set_int(section, key, value);
    c.save();
}

/// The module's settings from the config (eq::init calls this).
pub(crate) fn load(c: &ConfigStore) {
    soundfield::ENABLED.store(c.get_int("soundfield", "enabled", 0) != 0, Relaxed);
    soundfield::WIDTH.store(soundfield::clamp_width(c.get_int("soundfield", "width", 100) as i32), Relaxed);
    balance::ENABLED.store(c.get_int("balance", "enabled", 0) != 0, Relaxed);
    balance::set_gains(balance::clamp(c.get_int("balance", "value", 0) as i32));
    mono::ENABLED.store(c.get_int("audio", "mono", 0) != 0, Relaxed);
    crossfeed::ENABLED.store(c.get_int("crossfeed", "enabled", 0) != 0, Relaxed);
    crossfeed::LEVEL.store(crossfeed::clamp_level(c.get_int("crossfeed", "level", 60) as i32), Relaxed);
    crossfeed::CUTOFF.store(crossfeed::clamp_cutoff(c.get_int("crossfeed", "cutoff", 700) as i32), Relaxed);
    crossfeed::DELAY_US.store(crossfeed::clamp_delay(c.get_int("crossfeed", "delay_us", 300) as i32), Relaxed);
    crossfeed::reset();
}

/// The stock player's "Sound Field": a mid/side width, 1.00 untouched, 0.00
/// mono, 2.00 double the spread (its own range and 0.05 step), stereo only.
/// In integers, exact at 1.00: a "no effect" setting that dithers the bottom
/// bit is worse than no module.
pub mod soundfield {
    use super::*;

    pub const WIDTH_MIN: i32 = 0;
    pub const WIDTH_MAX: i32 = 200;
    pub const WIDTH_STEP: i32 = 5;
    pub const WIDTH_DEFAULT: i32 = 100;

    pub(crate) static ENABLED: AtomicBool = AtomicBool::new(false);
    pub(crate) static WIDTH: AtomicI32 = AtomicI32::new(WIDTH_DEFAULT);

    /// Snapped to the plugin's step, so a stale value cannot sit between two.
    pub(crate) fn clamp_width(h: i32) -> i32 {
        (h.clamp(WIDTH_MIN, WIDTH_MAX) / WIDTH_STEP) * WIDTH_STEP
    }

    pub fn set_enabled(on: bool) {
        ENABLED.store(on, Relaxed);
        save_int("soundfield", "enabled", on as i64);
    }
    pub fn enabled() -> bool {
        ENABLED.load(Relaxed)
    }
    pub fn set_width(hundredths: i32) {
        let w = clamp_width(hundredths);
        WIDTH.store(w, Relaxed);
        save_int("soundfield", "width", w as i64);
    }
    pub fn width() -> i32 {
        WIDTH.load(Relaxed)
    }

    fn active(channels: usize) -> Option<i64> {
        let w = WIDTH.load(Relaxed);
        (ENABLED.load(Relaxed) && w != 100 && channels == 2).then_some(w as i64)
    }

    /// sum = L + R, d = (R - L) * width; L' = (sum - d) / 2, R' = (sum + d) / 2.
    pub fn process(frames: &mut [i16], channels: usize) {
        let Some(w) = active(channels) else { return };
        for f in frames.chunks_exact_mut(2) {
            let (l, r) = (f[0] as i64, f[1] as i64);
            let (sum, d) = (l + r, (r - l) * w / 100);
            f[0] = ((sum - d) / 2).clamp(-32768, 32767) as i16;
            f[1] = ((sum + d) / 2).clamp(-32768, 32767) as i16;
        }
    }

    /// 64-bit throughout: L + R already overflows 32 bits.
    pub fn process_s32(frames: &mut [i32], channels: usize) {
        let Some(w) = active(channels) else { return };
        for f in frames.chunks_exact_mut(2) {
            let (l, r) = (f[0] as i64, f[1] as i64);
            let (sum, d) = (l + r, (r - l) * w / 100);
            f[0] = ((sum - d) / 2).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            f[1] = ((sum + d) / 2).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        }
    }
}

/// The stock player's balance: -20 to +20 dB in half-dB steps (kept in
/// tenths), negative towards the left. It only ever attenuates: leaning right
/// turns the LEFT channel down, since the right may be at full scale already.
pub mod balance {
    use super::*;

    pub const MIN: i32 = -200;
    pub const MAX: i32 = 200;
    pub const STEP: i32 = 5;
    pub const CENTRE: i32 = 0;

    pub(crate) static ENABLED: AtomicBool = AtomicBool::new(false);
    static TENTHS: AtomicI32 = AtomicI32::new(0);
    static LEFT_Q15: AtomicI32 = AtomicI32::new(32768);
    static RIGHT_Q15: AtomicI32 = AtomicI32::new(32768);

    /// Snapped to the half decibel, rounded to the nearest.
    pub(crate) fn clamp(t: i32) -> i32 {
        let t = t.clamp(MIN, MAX);
        (if t < 0 { t - STEP / 2 } else { t + STEP / 2 }) / STEP * STEP
    }

    /// 10^(-dB/20) in Q15 for every half decibel from 0 to 20, without pow().
    fn attenuation_q15(tenths_down: i32) -> i32 {
        const TABLE: [i32; 41] = [
            32768, 30935, 29205, 27571, 26029, 24573, 23198, 21900, 20675, 19519, 18427, 17396, 16423, 15504, 14637,
            13818, 13045, 12315, 11627, 10976, 10362, 9783, 9235, 8719, 8231, 7771, 7336, 6925, 6538, 6172, 5827, 5501,
            5193, 4903, 4629, 4370, 4125, 3894, 3677, 3471, 3277,
        ];
        TABLE[(tenths_down / STEP).clamp(0, 40) as usize]
    }

    pub(crate) fn set_gains(t: i32) {
        TENTHS.store(t, Relaxed);
        LEFT_Q15.store(if t > 0 { attenuation_q15(t) } else { 32768 }, Relaxed);
        RIGHT_Q15.store(if t < 0 { attenuation_q15(-t) } else { 32768 }, Relaxed);
    }

    pub fn set_enabled(on: bool) {
        ENABLED.store(on, Relaxed);
        save_int("balance", "enabled", on as i64);
    }
    pub fn enabled() -> bool {
        ENABLED.load(Relaxed)
    }
    pub fn set_value(tenths_db: i32) {
        let t = clamp(tenths_db);
        set_gains(t);
        save_int("balance", "value", t as i64);
    }
    pub fn value() -> i32 {
        TENTHS.load(Relaxed)
    }

    fn gains(channels: usize) -> Option<(i64, i64)> {
        (ENABLED.load(Relaxed) && TENTHS.load(Relaxed) != CENTRE && channels == 2)
            .then(|| (LEFT_Q15.load(Relaxed) as i64, RIGHT_Q15.load(Relaxed) as i64))
    }

    /// Attenuation only: nothing can leave the range.
    pub fn process(frames: &mut [i16], channels: usize) {
        let Some((gl, gr)) = gains(channels) else { return };
        for f in frames.chunks_exact_mut(2) {
            f[0] = ((f[0] as i64 * gl) >> 15) as i16;
            f[1] = ((f[1] as i64 * gr) >> 15) as i16;
        }
    }

    pub fn process_s32(frames: &mut [i32], channels: usize) {
        let Some((gl, gr)) = gains(channels) else { return };
        for f in frames.chunks_exact_mut(2) {
            f[0] = ((f[0] as i64 * gl) >> 15) as i32;
            f[1] = ((f[1] as i64 * gr) >> 15) as i32;
        }
    }
}

/// Both channels replaced by their mean, for one ear or one earbud. After
/// crossfeed, before balance. [audio] mono.
pub mod mono {
    use super::*;

    pub(crate) static ENABLED: AtomicBool = AtomicBool::new(false);

    pub fn set_enabled(on: bool) {
        ENABLED.store(on, Relaxed);
        save_int("audio", "mono", on as i64);
    }
    pub fn enabled() -> bool {
        ENABLED.load(Relaxed)
    }

    /// The mean, rounded towards zero: it cannot leave either range.
    pub fn process(frames: &mut [i16], channels: usize) {
        if !ENABLED.load(Relaxed) || channels != 2 {
            return;
        }
        for f in frames.chunks_exact_mut(2) {
            let m = ((f[0] as i32 + f[1] as i32) / 2) as i16;
            f[0] = m;
            f[1] = m;
        }
    }

    pub fn process_s32(frames: &mut [i32], channels: usize) {
        if !ENABLED.load(Relaxed) || channels != 2 {
            return;
        }
        for f in frames.chunks_exact_mut(2) {
            let m = ((f[0] as i64 + f[1] as i64) / 2) as i32;
            f[0] = m;
            f[1] = m;
        }
    }
}

/// On headphones the left channel reaches only the left ear; with speakers
/// some of it travels around the head, later and darker. Crossfeed puts that
/// back: a delayed, low-passed copy of the opposite channel added to each
/// ear, normalised by (1 + level) so switching it on cannot clip. Defaults
/// 60 %, 700 Hz, 300 µs, where the literature converges.
pub mod crossfeed {
    use super::*;

    pub const LEVEL_MIN: i32 = 10;
    pub const LEVEL_MAX: i32 = 100;
    pub const LEVEL_STEP: i32 = 5;
    pub const CUTOFF_MIN: i32 = 300;
    pub const CUTOFF_MAX: i32 = 2000;
    pub const CUTOFF_STEP: i32 = 50;
    pub const DELAY_MIN: i32 = 0;
    pub const DELAY_MAX: i32 = 600;
    pub const DELAY_STEP: i32 = 20;

    pub(crate) static ENABLED: AtomicBool = AtomicBool::new(false);
    pub(crate) static LEVEL: AtomicI32 = AtomicI32::new(60);
    pub(crate) static CUTOFF: AtomicI32 = AtomicI32::new(700);
    pub(crate) static DELAY_US: AtomicI32 = AtomicI32::new(300);

    pub(crate) fn clamp_level(v: i32) -> i32 {
        clamp_step(v, LEVEL_MIN, LEVEL_MAX, LEVEL_STEP)
    }
    pub(crate) fn clamp_cutoff(v: i32) -> i32 {
        clamp_step(v, CUTOFF_MIN, CUTOFF_MAX, CUTOFF_STEP)
    }
    pub(crate) fn clamp_delay(v: i32) -> i32 {
        clamp_step(v, DELAY_MIN, DELAY_MAX, DELAY_STEP)
    }

    /// 600 µs is 231 samples at 384 kHz, the DAC's highest rate.
    const DELAY_MAX_SAMPLES: usize = 256;

    #[derive(Clone, Copy)]
    struct Channel {
        line: [i32; DELAY_MAX_SAMPLES],
        pos: usize,
        lp: i32, // one-pole low-pass state
    }

    const QUIET: Channel = Channel { line: [0; DELAY_MAX_SAMPLES], pos: 0, lp: 0 };

    /// The audio thread's state, and what was last prepared from the settings.
    struct State {
        left: Channel,
        right: Channel,
        ready: Option<(i32, i32, i32, i32)>, // rate, level, cutoff, delay
        delay_samples: usize,
        alpha_q15: i64,
        feed_q15: i64,
        direct_q15: i64,
    }

    static STATE: Mutex<State> =
        Mutex::new(State { left: QUIET, right: QUIET, ready: None, delay_samples: 0, alpha_q15: 0, feed_q15: 0, direct_q15: 0 });

    fn state() -> std::sync::MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clears the delay line and the filter: on every new track and seek, or
    /// the previous position's tail is heard through the other channel.
    pub fn reset() {
        let mut s = state();
        s.left = QUIET;
        s.right = QUIET;
    }

    pub fn set_enabled(on: bool) {
        ENABLED.store(on, Relaxed);
        if on {
            reset(); // no tail of the previous track when it comes back
        }
        save_int("crossfeed", "enabled", on as i64);
    }
    pub fn enabled() -> bool {
        ENABLED.load(Relaxed)
    }
    pub fn set_level(percent: i32) {
        let v = clamp_level(percent);
        LEVEL.store(v, Relaxed);
        save_int("crossfeed", "level", v as i64);
    }
    pub fn level() -> i32 {
        LEVEL.load(Relaxed)
    }
    pub fn set_cutoff(hz: i32) {
        let v = clamp_cutoff(hz);
        CUTOFF.store(v, Relaxed);
        save_int("crossfeed", "cutoff", v as i64);
    }
    pub fn cutoff() -> i32 {
        CUTOFF.load(Relaxed)
    }
    pub fn set_delay(us: i32) {
        let v = clamp_delay(us);
        DELAY_US.store(v, Relaxed);
        save_int("crossfeed", "delay_us", v as i64);
    }
    pub fn delay() -> i32 {
        DELAY_US.load(Relaxed)
    }

    /// The one exp and two divisions, only when a setting or the rate moved.
    fn prepare(s: &mut State, rate: i32) {
        let key = (rate, LEVEL.load(Relaxed), CUTOFF.load(Relaxed), DELAY_US.load(Relaxed));
        if rate <= 0 || s.ready == Some(key) {
            return;
        }
        s.ready = Some(key);
        let (_, level, cutoff, delay_us) = key;
        // One-pole low-pass, alpha = 1 - exp(-2 pi fc / fs): the head is not a
        // steep filter either.
        let alpha = (1.0 - (-2.0 * std::f64::consts::PI * cutoff as f64 / rate as f64).exp()).clamp(0.0, 1.0);
        s.alpha_q15 = (alpha * 32768.0 + 0.5) as i64;
        s.delay_samples =
            ((delay_us as i64 * rate as i64 + 500_000) / 1_000_000).clamp(0, DELAY_MAX_SAMPLES as i64 - 1) as usize;
        // A mono signal would come out at 1 + feed: everything divided by that.
        let feed = level as f64 / 100.0;
        let norm = 1.0 / (1.0 + feed);
        s.direct_q15 = (norm * 32768.0 + 0.5) as i64;
        s.feed_q15 = (feed * norm * 32768.0 + 0.5) as i64;
    }

    /// One sample into the line, one out of the other end, low-passed. A
    /// delay of zero reads the sample itself back.
    fn step(c: &mut Channel, delay: usize, alpha: i64, sample: i32) -> i32 {
        c.line[c.pos] = sample;
        let read = (c.pos + DELAY_MAX_SAMPLES - delay) % DELAY_MAX_SAMPLES;
        let delayed = c.line[read];
        c.pos = (c.pos + 1) % DELAY_MAX_SAMPLES;
        c.lp += (((delayed - c.lp) as i64 * alpha) >> 15) as i32;
        c.lp
    }

    /// In place on interleaved stereo. The rate is needed: cutoff and delay are
    /// physical units.
    pub fn process(frames: &mut [i16], channels: usize, rate: i32) {
        if !ENABLED.load(Relaxed) || channels != 2 {
            return;
        }
        let mut guard = state();
        let s = &mut *guard;
        prepare(s, rate);
        for f in frames.chunks_exact_mut(2) {
            let (l, r) = (f[0] as i32, f[1] as i32);
            // Both filtered before the mix: an ear hears the other channel as it was.
            let lp_l = step(&mut s.left, s.delay_samples, s.alpha_q15, l);
            let lp_r = step(&mut s.right, s.delay_samples, s.alpha_q15, r);
            f[0] = ((l as i64 * s.direct_q15 + lp_r as i64 * s.feed_q15) >> 15).clamp(-32768, 32767) as i16;
            f[1] = ((r as i64 * s.direct_q15 + lp_l as i64 * s.feed_q15) >> 15).clamp(-32768, 32767) as i16;
        }
    }

    /// The delay line holds the samples shifted down by 8: the low-pass works
    /// on smaller numbers, and the attenuated copy needs no full resolution.
    pub fn process_s32(frames: &mut [i32], channels: usize, rate: i32) {
        if !ENABLED.load(Relaxed) || channels != 2 {
            return;
        }
        let mut guard = state();
        let s = &mut *guard;
        prepare(s, rate);
        for f in frames.chunks_exact_mut(2) {
            let (l, r) = (f[0] as i64, f[1] as i64);
            let lp_l = step(&mut s.left, s.delay_samples, s.alpha_q15, (l >> 8) as i32);
            let lp_r = step(&mut s.right, s.delay_samples, s.alpha_q15, (r >> 8) as i32);
            let out_l = (l * s.direct_q15 + lp_r as i64 * 256 * s.feed_q15) >> 15;
            let out_r = (r * s.direct_q15 + lp_l as i64 * 256 * s.feed_q15) >> 15;
            f[0] = out_l.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            f[1] = out_r.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundfield_and_mono() {
        soundfield::ENABLED.store(true, Relaxed);
        soundfield::WIDTH.store(0, Relaxed);
        let mut f = [1000i16, -1000, 300, 500];
        soundfield::process(&mut f, 2);
        assert_eq!(f, [0, 0, 400, 400]); // width 0: mono
        soundfield::WIDTH.store(100, Relaxed);
        let mut g = [1000i16, -1000];
        soundfield::process(&mut g, 2);
        assert_eq!(g, [1000, -1000]); // exact at 1.00
        soundfield::ENABLED.store(false, Relaxed);
        assert_eq!(soundfield::clamp_width(77), 75);
    }

    #[test]
    fn balance_only_attenuates() {
        assert_eq!(balance::clamp(13), 15);
        assert_eq!(balance::clamp(-12), -10);
        balance::ENABLED.store(true, Relaxed);
        balance::set_gains(60); // lean right 6 dB: the left goes down
        let mut f = [32767i16, 32767];
        balance::process(&mut f, 2);
        assert_eq!(f[1], 32767);
        assert!((f[0] as i32 - 16423).abs() < 2, "{}", f[0]);
        balance::ENABLED.store(false, Relaxed);
        balance::set_gains(0);
    }

    #[test]
    fn crossfeed_keeps_a_mono_signal_level() {
        crossfeed::ENABLED.store(true, Relaxed);
        crossfeed::reset();
        let mut buf: Vec<i16> = std::iter::repeat([10000i16, 10000]).take(2000).flatten().collect();
        crossfeed::process(&mut buf, 2, 44100);
        let last = buf[buf.len() - 1];
        assert!((last as i32 - 10000).abs() < 20, "{last}");
        crossfeed::ENABLED.store(false, Relaxed);
    }
}
