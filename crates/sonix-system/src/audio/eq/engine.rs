//! The filters of the equaliser module: MSEB, the graphic EQ and the PEQ on
//! one chain of biquads, with automatic pre-gains. The chain belongs to the
//! audio thread; the response functions run on the UI thread on biquads of
//! their own.
//!
//! Coefficients in double on purpose (the C code avoids the float libm calls,
//! glibc 2.27 symbols the device lacks); the samples run through f32.

use super::*;
use std::f64::consts::PI;

const MAX_CHANNELS: usize = 2;

/// The graphic bands' Q per width: about an octave and a half, an octave (the
/// natural graphic shape), two thirds of one.
const WIDTH_Q: [f64; WIDTHS as usize] = [0.7, 1.1, 2.0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

/// The pass filters ignore gain, so for them zero gain is not "nothing".
fn uses_gain(s: Shape) -> bool {
    matches!(s, Shape::Peak | Shape::LowShelf | Shape::HighShelf)
}

fn peq_shape(kind: i32) -> Shape {
    match kind {
        PEQ_TYPE_LOWSHELF => Shape::LowShelf,
        PEQ_TYPE_HIGHSHELF => Shape::HighShelf,
        PEQ_TYPE_LOWPASS => Shape::LowPass,
        PEQ_TYPE_HIGHPASS => Shape::HighPass,
        _ => Shape::Peak,
    }
}

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; MAX_CHANNELS], // direct form II transposed state
    z2: [f32; MAX_CHANNELS],
}

/// RBJ audio-EQ-cookbook coefficients; false when the filter is not there
/// (beyond Nyquist, a shelf or peak at 0 dB, Q not positive).
fn set_coeffs(f: &mut Biquad, shape: Shape, freq: i32, gain_db: f64, q: f64, rate: i32) -> bool {
    if freq <= 0 || freq * 2 >= rate || (uses_gain(shape) && gain_db == 0.0) || q <= 0.0 {
        return false;
    }
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq as f64 / rate as f64;
    let (sinw, cosw) = (w0.sin(), w0.cos());
    let alpha = sinw / (2.0 * q);
    let (b0, b1, b2, a0, a1, a2) = match shape {
        // Q here is the resonance at the knee; 0.707 is Butterworth.
        Shape::LowPass => ((1.0 - cosw) / 2.0, 1.0 - cosw, (1.0 - cosw) / 2.0, 1.0 + alpha, -2.0 * cosw, 1.0 - alpha),
        Shape::HighPass => ((1.0 + cosw) / 2.0, -(1.0 + cosw), (1.0 + cosw) / 2.0, 1.0 + alpha, -2.0 * cosw, 1.0 - alpha),
        Shape::Peak => (1.0 + alpha * a, -2.0 * cosw, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cosw, 1.0 - alpha / a),
        // The shelves take their width from Q, as the peak does, rather than
        // RBJ's slope form with S fixed at 1 (the two meet at Q = 0.7071); it is
        // the knob the stock table turns (0.7289, 0.4425).
        Shape::LowShelf => {
            let s = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) - (a - 1.0) * cosw + s),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cosw),
                a * ((a + 1.0) - (a - 1.0) * cosw - s),
                (a + 1.0) + (a - 1.0) * cosw + s,
                -2.0 * ((a - 1.0) + (a + 1.0) * cosw),
                (a + 1.0) + (a - 1.0) * cosw - s,
            )
        }
        Shape::HighShelf => {
            let s = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) + (a - 1.0) * cosw + s),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cosw),
                a * ((a + 1.0) + (a - 1.0) * cosw - s),
                (a + 1.0) - (a - 1.0) * cosw + s,
                2.0 * ((a - 1.0) - (a + 1.0) * cosw),
                (a + 1.0) - (a - 1.0) * cosw - s,
            )
        }
    };
    f.b0 = (b0 / a0) as f32;
    f.b1 = (b1 / a0) as f32;
    f.b2 = (b2 / a0) as f32;
    f.a1 = (a1 / a0) as f32;
    f.a2 = (a2 / a0) as f32;
    true
}

/// |H|² at one point of the unit circle from the four trigonometric terms,
/// which depend on the frequency only: the MSEB probe walks 13 filters over
/// 128 points, and a ratio multiplies where decibels would need a log each.
fn power_ratio_at(f: &Biquad, cos1: f64, sin1: f64, cos2: f64, sin2: f64) -> f64 {
    // z^-1 = cos(w) - j sin(w).
    let num_re = f.b0 as f64 + f.b1 as f64 * cos1 + f.b2 as f64 * cos2;
    let num_im = -(f.b1 as f64 * sin1 + f.b2 as f64 * sin2);
    let den_re = 1.0 + f.a1 as f64 * cos1 + f.a2 as f64 * cos2;
    let den_im = -(f.a1 as f64 * sin1 + f.a2 as f64 * sin2);
    let num2 = num_re * num_re + num_im * num_im;
    let den2 = den_re * den_re + den_im * den_im;
    if den2 <= 0.0 || num2 <= 0.0 {
        return 1.0; // read as 0 dB
    }
    num2 / den2
}

fn gain_db_at(f: &Biquad, w: f64) -> f64 {
    10.0 * power_ratio_at(f, w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin()).log10()
}

/// The level the graphic EQ and the PEQ play at: the manual preamp plus
/// whatever of the biggest boost a negative preamp does not already cover.
fn headroom_db(max_boost: f64, manual: f64) -> f64 {
    let covered = if manual < 0.0 { -manual } else { 0.0 };
    manual - (max_boost - covered).max(0.0)
}

/// The graphic equaliser's filters at `rate` (`None` for a band at 0 dB).
fn graphic_filters(s: &Settings, rate: i32) -> Option<[Option<Biquad>; BANDS]> {
    (rate > 0).then(|| {
        std::array::from_fn(|i| {
            let mut f = Biquad::default();
            let t = s.band_tenths[i];
            (t != 0 && set_coeffs(&mut f, Shape::Peak, BAND_FREQ[i], t as f64 / 10.0, WIDTH_Q[s.width as usize], rate))
                .then_some(f)
        })
    })
}

fn graphic_db_at(fs: &[Option<Biquad>; BANDS], freq: f64, rate: i32) -> f64 {
    if freq * 2.0 >= rate as f64 {
        return 0.0;
    }
    let w = 2.0 * PI * freq / rate as f64;
    fs.iter().flatten().map(|f| gain_db_at(f, w)).sum()
}

/// The curve's highest point, 20 Hz to 20 kHz, never below 0 dB: neighbouring
/// bands overlap, and two boosted side by side rise above either.
fn graphic_peak_db(s: &Settings, rate: i32) -> f64 {
    const POINTS: i32 = 72;
    let Some(fs) = graphic_filters(s, rate) else { return 0.0 };
    (0..=POINTS).map(|i| graphic_db_at(&fs, 20.0 * 1000f64.powf(i as f64 / POINTS as f64), rate)).fold(0.0, f64::max)
}

fn round_tenths(db: f64) -> i32 {
    (if db >= 0.0 { db * 10.0 + 0.5 } else { db * 10.0 - 0.5 }) as i32
}

/// The graphic equaliser's response at each of `freqs`, in tenths of a dB, as
/// the engine builds it at `rate`: the curve the page draws.
pub fn response_curve(freqs: &[i32], rate: i32) -> Vec<i32> {
    let s = settings().clone();
    let fs = graphic_filters(&s, rate);
    freqs.iter().map(|&f| fs.as_ref().map_or(0, |fs| round_tenths(graphic_db_at(fs, f as f64, rate)))).collect()
}

// ---------------------------------------------------------------------------
// MSEB
// ---------------------------------------------------------------------------

struct MsebDef {
    slider: usize,
    shape: Shape,
    freq: i32,
    db_per_step: f32,
    q: f32,
}

/// What MSEB's sliders drive: the stock module's bank with its per-step dB
/// scales and Q. Temperature is four overlapping high shelves, each cut by
/// value * 0.06 -- one shelf with the combined gain is a different curve and,
/// since the pre-gain measures the cascade, a different level.
const MSEB_DEFS: [MsebDef; 13] = [
    MsebDef { slider: 0, shape: Shape::HighShelf, freq: 33, db_per_step: -0.06, q: 0.4425 },
    MsebDef { slider: 0, shape: Shape::HighShelf, freq: 231, db_per_step: -0.06, q: 0.4425 },
    MsebDef { slider: 0, shape: Shape::HighShelf, freq: 1617, db_per_step: -0.06, q: 0.4425 },
    MsebDef { slider: 0, shape: Shape::HighShelf, freq: 11319, db_per_step: -0.06, q: 0.4425 },
    MsebDef { slider: 1, shape: Shape::LowShelf, freq: 70, db_per_step: 0.25, q: 0.7289 },
    MsebDef { slider: 2, shape: Shape::Peak, freq: 100, db_per_step: 0.20, q: 0.8571 },
    MsebDef { slider: 3, shape: Shape::Peak, freq: 200, db_per_step: 0.12, q: 0.6667 },
    MsebDef { slider: 4, shape: Shape::Peak, freq: 650, db_per_step: 0.125, q: 0.4041 },
    MsebDef { slider: 5, shape: Shape::Peak, freq: 3000, db_per_step: 0.10, q: 1.4140 },
    MsebDef { slider: 6, shape: Shape::Peak, freq: 5800, db_per_step: 0.10, q: 0.9991 },
    MsebDef { slider: 7, shape: Shape::Peak, freq: 9200, db_per_step: 0.10, q: 0.9991 },
    MsebDef { slider: 8, shape: Shape::Peak, freq: 7500, db_per_step: 0.10, q: 0.4041 },
    MsebDef { slider: 9, shape: Shape::HighShelf, freq: 10000, db_per_step: 0.25, q: 0.7289 },
];
const MSEB_FILTERS: usize = MSEB_DEFS.len();

fn mseb_gain(s: &Settings, d: &MsebDef) -> f64 {
    s.mseb_value[d.slider] as f64 * d.db_per_step as f64
}

/// The MSEB bank as the settings describe it, on biquads of its own: the
/// rebuild and the settings page both want it, the latter while the audio
/// thread uses the chain. Reports whether any built filter boosts and the
/// analytic DC/Nyquist asymptotes (a low shelf holds its gain at DC, a high
/// shelf at Nyquist, a peak is unity at both).
fn mseb_bank(s: &Settings, rate: i32) -> (Vec<Biquad>, bool, f32, f32) {
    if !MSEB_ENABLED.load(Relaxed) {
        return (Vec::new(), false, 0.0, 0.0);
    }
    let mut bank = Vec::new();
    let mut boosts = false;
    let (mut dc_db, mut nyq_db) = (0.0f32, 0.0f32);
    for d in &MSEB_DEFS {
        let gain = mseb_gain(s, d);
        let mut f = Biquad::default();
        if set_coeffs(&mut f, d.shape, d.freq, gain, d.q as f64, rate) {
            // Only a filter that made it into the chain counts. The declared gain
            // decides, not the combined peak: Temperature is -0.06 dB/step, so a
            // negative slider value is a boost.
            if gain > 0.0 {
                boosts = true;
            }
            match d.shape {
                Shape::LowShelf => dc_db += gain as f32,
                Shape::HighShelf => nyq_db += gain as f32,
                _ => {}
            }
            bank.push(f);
        }
    }
    (bank, boosts, dc_db, nyq_db)
}

// MSEB's own pre-gain. The stock module does not take headroom off the peak of
// its curve: it measures its bank at 128 logarithmic frequencies, weights them
// on a curve of its own, and searches for the offset that balances what is
// above the line against what is below. It can be negative, zero or POSITIVE:
// a level normalisation, not a clip guard. The numbers -- 128 points over three
// decades from 20 Hz, the weight ramps, ten halvings between -100 and +100 dB,
// the 0.2 ratio and the 1e-6 floor -- are the stock module's.
//
// That search is kept exactly, but on its own it is not a clip guard: only
// about a fifth of the probe mass sits under the 70 Hz corner, so a low-shelf
// boost is cancelled only about a sixth of the way and the rest reaches the
// output (Extended Bass 60 was +12.4 dB net, hard-clipped into distortion --
// issue #180). So the stock value is the base and `mseb_effective_db()` below
// corrects it: scale the positive net gain to 0.73 of stock net and hold the
// net at or below +10.3 dB (the stock onset level). A cut-only bank keeps the
// stock value verbatim, make-up gain included.
const PROBE_POINTS: usize = 128;
const PROBE_DECADES: f64 = 3.0;
const PROBE_START_HZ: f64 = 20.0;
const PROBE_RISING: usize = 30;
const SEARCH_ROUNDS: usize = 10;
const SEARCH_RATIO: f32 = 0.2;
const SEARCH_FLOOR: f32 = 1.0e-6;

// Calibration points tied to issue #180 (stock clean at 60, distorts at 70,
// no worse than this build at 100). Retune together if the reporter says so.
const MSEB_STOCK_NET_SCALE: f32 = 0.73;
const MSEB_NET_CEILING_DB: f32 = 10.3;

struct MsebLevel {
    /// The stock-style weighted normalisation; may be positive.
    pregain_db: f32,
    /// Highest |H| of the bank: grid plus analytic endpoints.
    peak_db: f32,
    /// At least one built filter has a declared gain > 0 dB.
    boosts: bool,
}

/// Heaviest around 100 Hz, falling towards the top: what happens under the
/// voice counts for more.
fn mseb_weights() -> [f32; PROBE_POINTS] {
    let mut w = [0f32; PROBE_POINTS];
    for (i, v) in w.iter_mut().enumerate().take(PROBE_RISING) {
        *v = 1.0 + i as f32 / (PROBE_RISING - 1) as f32;
    }
    let falling = PROBE_POINTS - PROBE_RISING;
    for j in 0..falling {
        w[PROBE_RISING + j] = 0.5 + ((falling as f32 - j as f32) / (falling + 1) as f32) * 1.5;
    }
    w
}

/// Stock search and peak in one sweep. `peak_db` is the maximum response of
/// the cascade over the audio band; `pregain_db` is the stock's own weighted
/// bisection, unchanged.
fn mseb_level_measure(s: &Settings, rate: i32) -> MsebLevel {
    let (bank, boosts, dc_db, nyq_db) = mseb_bank(s, rate);
    if bank.is_empty() {
        return MsebLevel { pregain_db: 0.0, peak_db: 0.0, boosts: false };
    }
    let weight = mseb_weights();
    let mut response = [0f32; PROBE_POINTS];
    let mut peak = -200.0f32;
    for (i, r) in response.iter_mut().enumerate() {
        let freq = 10f64.powf(PROBE_START_HZ.log10() + PROBE_DECADES * i as f64 / PROBE_POINTS as f64);
        let w = 2.0 * PI * freq / rate as f64;
        // Past Nyquist is the mirror image, not an answer (32 kHz files only).
        if w >= PI {
            continue;
        }
        let (c1, s1, c2, s2) = (w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin());
        let power: f64 = bank.iter().map(|f| power_ratio_at(f, c1, s1, c2, s2)).product();
        *r = if power > 0.0 { (10.0 * power.log10()) as f32 } else { 0.0 };
        if *r > peak {
            peak = *r;
        }
    }

    // Analytic endpoints, not a numerical probe at z = +1 / -1: with the
    // stored float coefficients a DC probe loses precision, while the asymptote
    // is exact. A low shelf holds its declared gain at DC and a high shelf at
    // Nyquist (a 22.05 kHz file can reach it); a peak is unity at both. They do
    // not enter response[] or the bisection, so the stock search is unchanged.
    peak = peak.max(dc_db).max(nyq_db);
    if peak < -199.0 {
        peak = 0.0;
    }

    let (mut low, mut high, mut p) = (-100f32, 100f32, 0f32);
    for _ in 0..SEARCH_ROUNDS {
        p = (low + high) * 0.5;
        let (mut sum, mut negative) = (0f32, 0f32);
        for i in 0..PROBE_POINTS {
            let x = (p + response[i]) * weight[i];
            sum += x;
            if x < 0.0 {
                negative -= x;
            }
        }
        if negative < SEARCH_FLOOR {
            high = p; // nothing below the line: come down
            continue;
        }
        // (above - below) / below; 0.2 is about six parts above for five below.
        if sum / negative > SEARCH_RATIO {
            high = p;
        } else {
            low = p;
        }
    }
    MsebLevel { pregain_db: p, peak_db: peak, boosts }
}

/// The stock value corrected by the #180 policy. A cut-only bank keeps the
/// stock number verbatim, including its positive make-up gain. A bank that
/// boosts anything has its net (pregain + peak) scaled to 0.73 of the stock
/// net and then held at the +10.3 dB ceiling.
fn mseb_effective_db(level: &MsebLevel) -> (f32, bool) {
    let mut p = level.pregain_db;
    if !level.boosts {
        return (p, false); // cutting-only: stock value, even if positive
    }
    let mut net = p + level.peak_db;
    if net > 0.0 {
        p -= (1.0 - MSEB_STOCK_NET_SCALE) * net;
        net = p + level.peak_db;
    }
    if net > MSEB_NET_CEILING_DB {
        p -= net - MSEB_NET_CEILING_DB;
        return (p, true);
    }
    (p, false)
}

fn mseb_auto_preamp_db(s: &Settings, rate: i32) -> f32 {
    let level = mseb_level_measure(s, rate);
    mseb_effective_db(&level).0
}

// ---------------------------------------------------------------------------
// The chain
// ---------------------------------------------------------------------------

/// Fixed slots, one per possible filter, so a settings change updates
/// coefficients in place and the delay lines carry over: resetting them on
/// every slider tick clicked, and reshuffling positions crackled.
const CHAIN_SLOTS: usize = MSEB_FILTERS + BANDS + PEQ_BANDS;
const PEQ_SLOT0: usize = MSEB_FILTERS + BANDS;
/// Passes of up to this many frames.
const PASS_FRAMES: usize = 256;

struct Engine {
    chain: [Biquad; CHAIN_SLOTS],
    active: [bool; CHAIN_SLOTS],
    // The graphic EQ and PEQ headroom, and MSEB's normalisation: where each
    // sits now and where its settings say it should.
    pregain: f32,
    pregain_target: f32,
    mseb_pregain: f32,
    mseb_pregain_target: f32,
    // Whether anything in the chain can raise the level, which decides if the
    // output needs the soft clip. False for a flat/cut-only chain, so it stays
    // bit-transparent above the knee.
    clip_guard: bool,
    built_version: u32,
    built_rate: i32,
    pass: Vec<f32>,
    pass_mseb_gain: Vec<f32>,
    pass_gain: Vec<f32>,
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

impl Engine {
    fn new() -> Engine {
        Engine {
            chain: [Biquad::default(); CHAIN_SLOTS],
            active: [false; CHAIN_SLOTS],
            pregain: 1.0,
            pregain_target: 1.0,
            mseb_pregain: 1.0,
            mseb_pregain_target: 1.0,
            clip_guard: false,
            built_version: 0,
            built_rate: 0,
            pass: vec![0.0; PASS_FRAMES * MAX_CHANNELS],
            pass_mseb_gain: vec![0.0; PASS_FRAMES],
            pass_gain: vec![0.0; PASS_FRAMES],
        }
    }

    /// The delay line survives a coefficient change (the anti-click); it
    /// resets only when the filter comes to life or the rate changed.
    fn slot_update(&mut self, slot: usize, shape: Shape, freq: i32, gain: f64, q: f64, rate: i32, rate_changed: bool) {
        let was = self.active[slot];
        let now = set_coeffs(&mut self.chain[slot], shape, freq, gain, q, rate);
        self.active[slot] = now;
        if now && (!was || rate_changed) {
            self.chain[slot].z1 = [0.0; MAX_CHANNELS];
            self.chain[slot].z2 = [0.0; MAX_CHANNELS];
        }
    }

    fn rebuild(&mut self, rate: i32) {
        let version = VERSION.load(Relaxed);
        let s = settings().clone();
        let rate_changed = rate != self.built_rate;
        let (eq_on, mseb_on, peq_on) = (EQ_ENABLED.load(Relaxed), MSEB_ENABLED.load(Relaxed), PEQ_ENABLED.load(Relaxed));
        let mut max_boost = 0f64;

        // MSEB's gains stay out of max_boost: its level is its own pre-gain.
        for (i, d) in MSEB_DEFS.iter().enumerate() {
            let gain = if mseb_on { mseb_gain(&s, d) } else { 0.0 };
            self.slot_update(i, d.shape, d.freq, gain, d.q as f64, rate, rate_changed);
        }
        for i in 0..BANDS {
            let gain = if eq_on { s.band_tenths[i] as f64 / 10.0 } else { 0.0 };
            self.slot_update(MSEB_FILTERS + i, Shape::Peak, BAND_FREQ[i], gain, WIDTH_Q[s.width as usize], rate, rate_changed);
            if self.active[MSEB_FILTERS + i] {
                max_boost = max_boost.max(gain);
            }
        }
        if eq_on {
            max_boost = max_boost.max(graphic_peak_db(&s, rate));
        }
        // A PEQ band that is off still goes through with zero gain, keeping its
        // place: turning it on again shifts nothing. Pass filters have no gain
        // to zero, so they are switched off by clearing the frequency.
        for (i, b) in s.peq.iter().enumerate() {
            let live = peq_on && b.on;
            let shape = peq_shape(b.kind);
            let gain = if live { b.gain_tenths as f64 / 10.0 } else { 0.0 };
            let freq = if live || uses_gain(shape) { b.freq } else { 0 };
            self.slot_update(PEQ_SLOT0 + i, shape, freq, gain, b.q_cent as f64 / 100.0, rate, rate_changed);
            if self.active[PEQ_SLOT0 + i] {
                max_boost = max_boost.max(gain);
            }
        }

        // MSEB's own level, from its own bank: stock search plus the #180
        // correction (scaled/capped positive net; cut-only keeps stock value).
        let level = mseb_level_measure(&s, rate);
        let stock_db = level.pregain_db;
        let (mseb_db, capped) = mseb_effective_db(&level);
        self.mseb_pregain_target = 10f64.powf(mseb_db as f64 / 20.0) as f32;
        // The anti-clip headroom (the stock's geq_pre_gain) and the PEQ preamp
        // are one budget: an AutoEq preamp is already its curve's clip guard.
        let manual = if peq_on { s.peq_preamp_tenths as f64 / 10.0 } else { 0.0 };
        self.pregain_target = 10f64.powf(headroom_db(max_boost, manual) / 20.0) as f32;

        // Anything that can put a sample above unity needs the soft clip; a
        // chain that cannot exceed unity stays bit-transparent above the knee.
        let mseb_net_db = mseb_db as f64 + level.peak_db as f64;
        self.clip_guard = level.boosts || mseb_net_db > 0.0 || max_boost > 0.0 || manual > 0.0;

        if rate_changed {
            self.pregain = self.pregain_target;
            self.mseb_pregain = self.mseb_pregain_target;
        }
        self.built_version = version;
        self.built_rate = rate;
        crate::log_err!(
            "eq: rebuilt ({} filters at {rate} Hz, mseb stock {:+.2}, peak {:+.2}, pregain {:+.2} (net {:+.2}{}) -> {:.4}, geq/peq pregain -> {:.3})",
            self.active.iter().filter(|&&a| a).count(),
            stock_db,
            level.peak_db,
            mseb_db,
            mseb_net_db,
            if capped { ", capped" } else { "" },
            self.mseb_pregain_target,
            self.pregain_target
        );
    }

    /// The active filters of slots [from, to), two at a time in one walk.
    fn run_slots(&mut self, n: usize, channels: usize, from: usize, to: usize) {
        let buf = &mut self.pass[..n * channels];
        let mut held: Option<usize> = None;
        for b in from..to {
            if !self.active[b] {
                continue;
            }
            match held.take() {
                None => held = Some(b),
                Some(h) => {
                    let (lo, hi) = self.chain.split_at_mut(b);
                    run_pair(&mut lo[h], &mut hi[0], buf, channels);
                }
            }
        }
        if let Some(h) = held {
            run_one(&mut self.chain[h], buf, channels);
        }
    }

    fn any_active(&self, from: usize, to: usize) -> bool {
        self.active[from..to].iter().any(|&a| a)
    }

    /// Both gains move toward their targets a step at a time (a Sonix choice:
    /// the stock jumps, and a moving slider then crackles).
    fn glide(&mut self, step: f32) {
        for (g, t) in [(&mut self.pregain, self.pregain_target), (&mut self.mseb_pregain, self.mseb_pregain_target)] {
            if *g < t {
                *g = (*g + step).min(t);
            } else if *g > t {
                *g = (*g - step).max(t);
            }
        }
    }

    /// One pass: x -> * mseb_pregain -> MSEB bank -> * pregain -> geq + peq.
    fn run_pass(&mut self, n: usize, channels: usize, step: f32) {
        let samples = n * channels;
        if self.pregain == self.pregain_target && self.mseb_pregain == self.mseb_pregain_target {
            // The usual case: both gains constant over the pass. A gain of exactly
            // 1 is skipped only on samples known not to be denormal (an FPU that
            // flushes them turns x * 1 into zero).
            let mseb = self.any_active(0, MSEB_FILTERS);
            if self.mseb_pregain != 1.0 {
                self.pass[..samples].iter_mut().for_each(|x| *x *= self.mseb_pregain);
            }
            self.run_slots(n, channels, 0, MSEB_FILTERS);
            if mseb || self.pregain != 1.0 {
                let g = self.pregain;
                self.pass[..samples].iter_mut().for_each(|x| *x *= g);
            }
            self.run_slots(n, channels, MSEB_FILTERS, CHAIN_SLOTS);
            return;
        }
        for i in 0..n {
            self.glide(step);
            self.pass_mseb_gain[i] = self.mseb_pregain;
            self.pass_gain[i] = self.pregain;
        }
        for i in 0..n {
            for c in 0..channels {
                self.pass[i * channels + c] *= self.pass_mseb_gain[i];
            }
        }
        self.run_slots(n, channels, 0, MSEB_FILTERS);
        for i in 0..n {
            for c in 0..channels {
                self.pass[i * channels + c] *= self.pass_gain[i];
            }
        }
        self.run_slots(n, channels, MSEB_FILTERS, CHAIN_SLOTS);
    }
}

/// Direct form II transposed over a pass, one filter.
fn run_one(f: &mut Biquad, buf: &mut [f32], channels: usize) {
    let (b0, b1, b2, a1, a2) = (f.b0, f.b1, f.b2, f.a1, f.a2);
    for c in 0..channels {
        let (mut z1, mut z2) = (f.z1[c], f.z2[c]);
        for x in buf.iter_mut().skip(c).step_by(channels) {
            let y = b0 * *x + z1;
            z1 = b1 * *x - a1 * y + z2;
            z2 = b2 * *x - a2 * y;
            *x = y;
        }
        f.z1[c] = z1;
        f.z2[c] = z2;
    }
}

/// `f` then `g` in one walk: the same operations in the same order, without
/// the buffer's loads and stores between them.
fn run_pair(f: &mut Biquad, g: &mut Biquad, buf: &mut [f32], channels: usize) {
    for c in 0..channels {
        let (mut fz1, mut fz2, mut gz1, mut gz2) = (f.z1[c], f.z2[c], g.z1[c], g.z2[c]);
        for x in buf.iter_mut().skip(c).step_by(channels) {
            let y = f.b0 * *x + fz1;
            fz1 = f.b1 * *x - f.a1 * y + fz2;
            fz2 = f.b2 * *x - f.a2 * y;
            let w = g.b0 * y + gz1;
            gz1 = g.b1 * y - g.a1 * w + gz2;
            gz2 = g.b2 * y - g.a2 * w;
            *x = w;
        }
        (f.z1[c], f.z2[c], g.z1[c], g.z2[c]) = (fz1, fz2, gz1, gz2);
    }
}

// The final guard: an asymptotic soft clip in the 16-bit sample scale. Below
// the knee it is the identity. Above it y = sign(x) * (FS - A^2 / (A + |x| - T))
// is continuous at T, monotonic, never boosts and never reaches FS -- so an
// overload compresses instead of becoming the hard flat-topped square wave.
const CLIP_FS: f32 = 32767.0;
const CLIP_KNEE: f32 = 0.95 * CLIP_FS;
const CLIP_ROOM: f32 = CLIP_FS - CLIP_KNEE;

#[inline(always)]
fn soft_clip_sample(x: f32) -> f32 {
    let a = x.abs();
    if a <= CLIP_KNEE {
        return x;
    }
    let y = CLIP_FS - (CLIP_ROOM * CLIP_ROOM) / (CLIP_ROOM + (a - CLIP_KNEE));
    if x < 0.0 { -y } else { y }
}

/// Runs `body` with the engine, rebuilt when the settings or the rate moved.
/// `None` when the chain is off or the stream is not mono/stereo.
fn with_engine(frames: usize, channels: usize, rate: i32, body: impl FnOnce(&mut Engine)) {
    let on = EQ_ENABLED.load(Relaxed) || MSEB_ENABLED.load(Relaxed) || PEQ_ENABLED.load(Relaxed);
    if !on || frames == 0 || rate <= 0 || channels == 0 || channels > MAX_CHANNELS {
        return;
    }
    let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    let e = guard.get_or_insert_with(Engine::new);
    if e.built_version != VERSION.load(Relaxed) || e.built_rate != rate {
        e.rebuild(rate);
    }
    body(e);
}

/// MSEB + graphic EQ + PEQ in place on interleaved 16-bit PCM, with the
/// automatic pre-gains and an asymptotic soft clip as the final guard when the
/// chain can raise the level. A no-op when all are off. Audio thread only.
pub fn process(frames: &mut [i16], channels: usize, rate: i32) {
    let n_frames = frames.len() / channels.max(1);
    with_engine(n_frames, channels, rate, |e| {
        // A ~20 ms glide at this rate.
        let step = 1.0 / (rate as f32 * 0.02);
        // The settled guard can be false while a make-up gain is still gliding
        // down from a louder setting; keep the soft clip on for that buffer.
        let guard = e.clip_guard || e.mseb_pregain > 1.0 || e.pregain > 1.0;
        for chunk in frames[..n_frames * channels].chunks_mut(PASS_FRAMES * channels) {
            let n = chunk.len() / channels;
            for (p, &s) in e.pass.iter_mut().zip(chunk.iter()) {
                *p = s as f32;
            }
            e.run_pass(n, channels, step);
            for (s, &x) in chunk.iter_mut().zip(e.pass.iter()) {
                let x = if guard { soft_clip_sample(x) } else { x };
                let x = x.clamp(-32768.0, 32767.0);
                *s = (if x >= 0.0 { x + 0.5 } else { x - 0.5 }) as i16;
            }
        }
    });
}

/// The same chain for the hi-res path, sharing every filter's state with the
/// 16-bit entry (the two are never used at once): samples scaled down to the
/// 16-bit range on the way in and back up on the way out.
pub fn process_s32(frames: &mut [i32], channels: usize, rate: i32) {
    let n_frames = frames.len() / channels.max(1);
    with_engine(n_frames, channels, rate, |e| {
        let step = 1.0 / (rate as f32 * 0.02);
        let down = 1.0f32 / 65536.0;
        // Same transient rule as process(): keep the soft clip on while a
        // make-up gain above unity is gliding down.
        let guard = e.clip_guard || e.mseb_pregain > 1.0 || e.pregain > 1.0;
        for chunk in frames[..n_frames * channels].chunks_mut(PASS_FRAMES * channels) {
            let n = chunk.len() / channels;
            for (p, &s) in e.pass.iter_mut().zip(chunk.iter()) {
                *p = s as f32 * down;
            }
            e.run_pass(n, channels, step);
            for (s, &x) in chunk.iter_mut().zip(e.pass.iter()) {
                let x = if guard { soft_clip_sample(x) } else { x };
                *s = (x.clamp(-32768.0, 32767.0) * 65536.0) as i32;
            }
        }
    });
}

/// The whole parametric chain's magnitude at `freq`, in tenths of a dB,
/// pre-gain included: the same coefficients that run on the audio.
pub fn peq_response_tenths(freq: i32, rate: i32) -> i32 {
    if rate <= 0 || freq <= 0 || freq * 2 >= rate {
        return 0;
    }
    let s = settings().clone();
    let on = PEQ_ENABLED.load(Relaxed);
    let w = 2.0 * PI * freq as f64 / rate as f64;
    let mut total = if on { s.peq_preamp_tenths as f64 / 10.0 } else { 0.0 };
    for b in s.peq.iter().filter(|b| b.on) {
        let mut f = Biquad::default();
        if set_coeffs(&mut f, peq_shape(b.kind), b.freq, b.gain_tenths as f64 / 10.0, b.q_cent as f64 / 100.0, rate) {
            total += gain_db_at(&f, w);
        }
    }
    // Rounded, not truncated: half a tenth lost everywhere drags the curve down.
    round_tenths(total)
}

/// What the engine does to the level on its own, in tenths of a dB, for the
/// page: MSEB's normalisation (either way) plus the headroom taken off the
/// graphic EQ and the PEQ (only down). Asked at 44.1 kHz: the page has no
/// track in front of it.
pub fn auto_headroom_tenths() -> i32 {
    const REFERENCE_RATE: i32 = 44100;
    let s = settings().clone();
    let mut total = mseb_auto_preamp_db(&s, REFERENCE_RATE) as f64;
    let mut max_boost = 0f64;
    if EQ_ENABLED.load(Relaxed) {
        max_boost = graphic_peak_db(&s, REFERENCE_RATE);
    }
    let peq_on = PEQ_ENABLED.load(Relaxed);
    if peq_on {
        for b in s.peq.iter().filter(|b| b.on && uses_gain(peq_shape(b.kind))) {
            max_boost = max_boost.max(b.gain_tenths as f64 / 10.0);
        }
    }
    // Only the automatic part: the preamp has its own slider.
    let manual = if peq_on { s.peq_preamp_tenths as f64 / 10.0 } else { 0.0 };
    total += headroom_db(max_boost, manual) - manual;
    round_tenths(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coefficients() {
        let mut f = Biquad::default();
        assert!(!set_coeffs(&mut f, Shape::Peak, 1000, 0.0, 1.0, 48000)); // flat: not there
        assert!(!set_coeffs(&mut f, Shape::Peak, 30000, 6.0, 1.0, 48000)); // past Nyquist
        assert!(set_coeffs(&mut f, Shape::LowPass, 1000, 0.0, 0.707, 48000));
        // A +6 dB peak reads +6 dB at its centre.
        assert!(set_coeffs(&mut f, Shape::Peak, 1000, 6.0, 1.0, 48000));
        let db = gain_db_at(&f, 2.0 * PI * 1000.0 / 48000.0);
        assert!((db - 6.0).abs() < 0.01, "{db}");
    }

    #[test]
    fn headroom() {
        assert_eq!(headroom_db(6.0, 0.0), -6.0);
        assert_eq!(headroom_db(6.0, -6.2), -6.2); // AutoEq's preamp already covers it
        assert_eq!(headroom_db(6.0, -2.0), -6.0);
        assert_eq!(headroom_db(6.0, 2.0), -4.0); // a positive preamp on top
        assert_eq!(headroom_db(0.0, 0.0), 0.0);
    }

    #[test]
    fn mseb_normalisation_goes_both_ways() {
        let mut s = settings().clone();
        s.mseb_value = [0; MSEB_BANDS];
        MSEB_ENABLED.store(true, Relaxed);
        assert_eq!(mseb_auto_preamp_db(&s, 44100), 0.0); // flat: no filter at all
        s.mseb_value[1] = 20; // +5 dB of bass shelf
        let boost = mseb_auto_preamp_db(&s, 44100);
        s.mseb_value[1] = -20;
        let cut = mseb_auto_preamp_db(&s, 44100);
        MSEB_ENABLED.store(false, Relaxed);
        assert!(boost < 0.0 && cut > 0.0, "{boost} {cut}");
    }

    #[test]
    fn pair_equals_two_singles() {
        let mut a = Biquad::default();
        let mut b = Biquad::default();
        set_coeffs(&mut a, Shape::Peak, 500, 4.0, 1.0, 44100);
        set_coeffs(&mut b, Shape::HighShelf, 4000, -3.0, 0.7, 44100);
        let input: Vec<f32> = (0..64).map(|i| ((i * 37 % 19) as f32 - 9.0) * 1000.0).collect();
        let (mut a1, mut b1) = (a, b);
        let mut one = input.clone();
        run_one(&mut a1, &mut one, 2);
        run_one(&mut b1, &mut one, 2);
        let mut two = input;
        run_pair(&mut a, &mut b, &mut two, 2);
        assert_eq!(one, two);
    }
}
