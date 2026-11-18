//! `src/system/audio/decimate.c`: integer downsampling by 2, 4 or 8 on
//! interleaved S32 frames, as a cascade of half-band FIR stages.
//!
//! Used ahead of the effects chain when the output is a Bluetooth sink at a
//! fraction of the track's rate, so the chain runs at the sink's rate and
//! alsa's linear converter never sees a hi-res stream. Passband flat to 0.2
//! of the last stage's input rate; every stage rejects its alias band by more
//! than 80 dB. Works at 24 bits: the low 8 bits of each sample are dropped on
//! the way in and come back as zero.

pub const MAX: u32 = 8;
pub const CHANNELS_MAX: usize = 2;
const TAPS_MAX: usize = 47;

// Equiripple half-band designs (Parks-McClellan, the even offsets set to
// exactly zero and the centre trimmed so the taps sum to 1.0 in Q30). Only the
// odd offsets from the centre are stored; the filter is symmetric.
//
// WIDE, 23 taps: passband 0-0.15, stopband from 0.35, 82 dB. Every stage but
// the last: the stage after it removes the rest.
const WIDE: [i32; 6] = [334050879, -92446195, 37693894, -14460381, 4416382, -836730];
const WIDE_TAPS: usize = 23;
const WIDE_CENTRE: i32 = 536906126;

// NARROW, 47 taps: passband 0-0.2, stopband from 0.3, 81 dB. The last stage,
// whose output is the rate the sink plays.
const NARROW: [i32; 12] = [
    339822367, -108088562, 59000622, -36487509, 23314909, -14805048, 9125700, -5355264, 2929807, -1451240, 618994,
    -212298,
];
const NARROW_TAPS: usize = 47;
const NARROW_CENTRE: i32 = 536916868;

/// The delay lines hold samples shifted down by this: the decoder's S32 is 24
/// bits left-justified, so nothing is lost, and the two samples a coefficient
/// multiplies can be added first without overflowing.
const SAMPLE_SHIFT: u32 = 8;
const SAMPLE_MAX: i64 = (1 << (31 - SAMPLE_SHIFT)) - 1;
const SAMPLE_MIN: i64 = -(1 << (31 - SAMPLE_SHIFT));

/// The largest power of two, up to [`MAX`], that divides `rate` and leaves at
/// least 44100 Hz and nine tenths of `sink_rate`. 1 when none applies.
pub fn factor_for(rate: u32, sink_rate: u32) -> u32 {
    let mut factor = 1;
    while factor < MAX && rate % (factor * 2) == 0 {
        let next = rate / (factor * 2);
        if next < 44100 || next as u64 * 10 < sink_rate as u64 * 9 {
            break;
        }
        factor *= 2;
    }
    factor
}

#[derive(Clone)]
struct HalfBand {
    coef: &'static [i32], // Q30, the odd offsets 1, 3, 5, ... from the centre
    centre: i32,          // Q30
    taps: usize,
    pos: usize,
    phase: bool,
    // Each delay line twice over, so the window [pos, pos + taps) is always
    // contiguous, oldest sample first.
    line: [[i32; 2 * TAPS_MAX]; CHANNELS_MAX],
}

impl HalfBand {
    fn new(coef: &'static [i32], taps: usize, centre: i32) -> HalfBand {
        HalfBand { coef, centre, taps, pos: 0, phase: false, line: [[0; 2 * TAPS_MAX]; CHANNELS_MAX] }
    }

    /// One stage over an interleaved block, in place; writes land at or
    /// behind the frame being read. Returns the frames out.
    fn run(&mut self, channels: usize, buf: &mut [i32], frames: usize) -> usize {
        let taps = self.taps;
        let half = (taps - 1) / 2;
        let pairs = (taps + 1) / 4;
        let mut out = 0;
        for i in 0..frames {
            for c in 0..channels {
                let v = buf[i * channels + c];
                self.line[c][self.pos] = v;
                self.line[c][self.pos + taps] = v;
            }
            self.pos = if self.pos + 1 == taps { 0 } else { self.pos + 1 };
            self.phase = !self.phase;
            if self.phase {
                continue;
            }
            for c in 0..channels {
                let line = &self.line[c];
                let m = self.pos + half;
                let mut acc = line[m] as i64 * self.centre as i64;
                for (k, &coef) in self.coef[..pairs].iter().enumerate() {
                    let off = 2 * k + 1;
                    acc += (line[m - off] + line[m + off]) as i64 * coef as i64;
                }
                buf[out * channels + c] = ((acc + (1 << 29)) >> 30).clamp(SAMPLE_MIN, SAMPLE_MAX) as i32;
            }
            out += 1;
        }
        out
    }
}

#[derive(Clone)]
pub struct Decimator {
    factor: u32,
    channels: usize,
    stages: Vec<HalfBand>,
}

impl Decimator {
    /// `factor` 2, 4 or 8; `channels` 1 or 2. `None` otherwise.
    pub fn new(factor: u32, channels: u32) -> Option<Decimator> {
        if !(1..=CHANNELS_MAX as u32).contains(&channels) {
            return None;
        }
        let stages = match factor {
            2 => 1,
            4 => 2,
            8 => 3,
            _ => return None,
        };
        let mut v: Vec<HalfBand> = (0..stages - 1).map(|_| HalfBand::new(&WIDE, WIDE_TAPS, WIDE_CENTRE)).collect();
        v.push(HalfBand::new(&NARROW, NARROW_TAPS, NARROW_CENTRE));
        Some(Decimator { factor, channels: channels as usize, stages: v })
    }

    pub fn factor(&self) -> u32 {
        self.factor
    }

    /// Clears the delay lines: after a seek, or a pause that rewound the decoder.
    pub fn reset(&mut self) {
        for s in &mut self.stages {
            s.pos = 0;
            s.phase = false;
            s.line = [[0; 2 * TAPS_MAX]; CHANNELS_MAX];
        }
    }

    /// Filters `frames` frames of `buf` in place and returns how many come
    /// out. The count carries across calls: an odd block is fine, and a very
    /// short one can yield 0.
    pub fn run_s32(&mut self, buf: &mut [i32], frames: usize) -> usize {
        let ch = self.channels;
        for s in &mut buf[..frames * ch] {
            *s >>= SAMPLE_SHIFT;
        }
        let mut frames = frames;
        for st in &mut self.stages {
            if frames == 0 {
                break;
            }
            frames = st.run(ch, buf, frames);
        }
        for s in &mut buf[..frames * ch] {
            *s = ((*s as u32) << SAMPLE_SHIFT) as i32;
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factors() {
        assert_eq!(factor_for(96000, 48000), 2);
        assert_eq!(factor_for(192000, 48000), 4);
        assert_eq!(factor_for(352800, 44100), 8);
        assert_eq!(factor_for(176400, 48000), 4); // 44100 >= 0.9 * 48000
        assert_eq!(factor_for(96000, 96000), 1); // 48000 < 0.9 * 96000
        assert_eq!(factor_for(44100, 44100), 1);
        assert!(Decimator::new(1, 2).is_none() && Decimator::new(2, 3).is_none());
    }

    #[test]
    fn dc_passes_and_nyquist_is_rejected() {
        let mut d = Decimator::new(4, 1).unwrap();
        let level = 0x40_0000 << 8; // half scale, 24 bits left-justified
        let mut buf = vec![level; 4000];
        let n = d.run_s32(&mut buf, 4000);
        assert_eq!(n, 1000);
        let last = buf[n - 1];
        assert!((last - level).abs() < 1 << 9, "{last} vs {level}");

        // A tone at the input's Nyquist (+,-,+,-) is far into the stopband.
        let mut d = Decimator::new(2, 2).unwrap();
        let mut buf: Vec<i32> = (0..4000).map(|i| if (i / 2) % 2 == 0 { level } else { -level }).collect();
        let n = d.run_s32(&mut buf, 2000);
        assert_eq!(n, 1000);
        let peak = buf[200..n * 2].iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak < level as u32 / 1000, "{peak}");

        // Odd blocks carry over.
        let mut d = Decimator::new(2, 1).unwrap();
        let mut b = vec![0; 3];
        assert_eq!(d.run_s32(&mut b, 3), 1);
        assert_eq!(d.run_s32(&mut b, 1), 1);
    }
}
