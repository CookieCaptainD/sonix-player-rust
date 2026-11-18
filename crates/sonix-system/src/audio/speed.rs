//! `src/system/audio/speed.c`: playing faster or slower without shifting the
//! pitch.
//!
//! Feeding samples out 1.5 times as fast raises the pitch by a fifth; what is
//! wanted is the same voice in fewer seconds. So this is a time-domain
//! stretcher (WSOLA, SoundTouch's shape): the stream is cut into overlapping
//! windows laid back down closer together or further apart, and where the next
//! window is taken from is searched for, within a few milliseconds, so it lines
//! up with the waveform already written. At exactly 1.0 it is bypassed.
//!
//! The window sizes are the ones that work for speech: 40 ms sequences give
//! the search something to lock onto without smearing a syllable; the 8 ms
//! overlap is about one pitch period of a low male voice, which keeps the
//! crossfade from beating.

const SEQUENCE_MS: u32 = 40;
const SEEK_MS: u32 = 15;
const OVERLAP_MS: u32 = 8;

/// The search runs on every fourth sample, then refines either side of the
/// winner: full resolution would cost fifteen times as much for an answer a
/// sample or two away.
const COARSE_STEP: usize = 4;
const REFINE_RANGE: usize = 4;

const FACTOR_MIN: f64 = 0.25;
const FACTOR_MAX: f64 = 4.0;

pub struct Speed {
    channels: usize,
    sequence: usize, // frames laid down per iteration, before overlap
    seek: usize,     // how far the search may wander
    overlap: usize,  // crossfade length
    factor: f64,
    skip_fraction: f64, // the fractional input step, carried over

    input: Vec<i16>, // interleaved, `input_frames` valid
    input_frames: usize,
    input_capacity: usize,
    mid: Vec<i16>, // the tail of what was last written, `overlap` frames
    output: Vec<i16>,
    output_frames: usize,
    output_read: usize,
    primed: bool, // `mid` holds something real
}

impl Speed {
    /// 16-bit interleaved, 1 or 2 channels; `None` out of range.
    pub fn new(channels: u32, sample_rate: u32) -> Option<Speed> {
        if !(1..=2).contains(&channels) || !(4000..=384_000).contains(&sample_rate) {
            return None;
        }
        let ch = channels as usize;
        let sequence = (SEQUENCE_MS * sample_rate / 1000).clamp(64, 8192) as usize;
        let seek = (SEEK_MS * sample_rate / 1000).clamp(16, 4096) as usize;
        let overlap = ((OVERLAP_MS * sample_rate / 1000) as usize).clamp(16, sequence / 2);
        // One iteration's lookahead plus a spare window: a short decoder read
        // never forces a partial iteration.
        let input_capacity = sequence + seek + sequence;
        Some(Speed {
            channels: ch,
            sequence,
            seek,
            overlap,
            factor: 1.0,
            skip_fraction: 0.0,
            input: vec![0; input_capacity * ch],
            input_frames: 0,
            input_capacity,
            mid: vec![0; overlap * ch],
            output: vec![0; sequence * 2 * ch],
            output_frames: 0,
            output_read: 0,
            primed: false,
        })
    }

    /// 1.0 is untouched; clamped to [0.25, 4.0]. Takes effect on the next
    /// block, without a click.
    pub fn set_factor(&mut self, factor: f64) {
        self.factor = factor.clamp(FACTOR_MIN, FACTOR_MAX);
    }

    pub fn factor(&self) -> f64 {
        self.factor
    }

    /// Throws away what is buffered: after a seek it belongs to another part
    /// of the book.
    pub fn reset(&mut self) {
        self.input_frames = 0;
        self.output_frames = 0;
        self.output_read = 0;
        self.skip_fraction = 0.0;
        self.primed = false;
        self.mid.fill(0);
    }

    /// How well the input at `offset` continues what `mid` ended with,
    /// normalised (a loud stretch would otherwise always win): c²/e for a
    /// positive correlation, which keeps the ordering without a square root.
    fn correlation(&self, offset: usize, step: usize) -> f64 {
        let ch = self.channels;
        let b = &self.input[offset * ch..];
        let (mut cross, mut energy) = (0i64, 0i64);
        let mut i = 0;
        while i < self.overlap * ch {
            for c in 0..ch {
                let (x, y) = (self.mid[i + c] as i64, b[i + c] as i64);
                cross += x * y;
                energy += y * y;
            }
            i += step * ch;
        }
        if energy <= 0 {
            return if cross > 0 { 0.0 } else { -1e18 };
        }
        if cross <= 0 {
            return -1e18; // a negative correlation is never the answer
        }
        cross as f64 * cross as f64 / energy as f64
    }

    fn best_offset(&self) -> usize {
        if !self.primed {
            return 0; // nothing to line up with yet
        }
        let limit = self.seek.min(self.input_frames.saturating_sub(self.sequence));
        if limit == 0 {
            return 0;
        }
        let pick = |range: &mut dyn Iterator<Item = usize>, step: usize, start: usize| {
            let (mut best, mut best_score) = (start, -1e18);
            for offset in range {
                let score = self.correlation(offset, step);
                if score > best_score {
                    best_score = score;
                    best = offset;
                }
            }
            best
        };
        let coarse = pick(&mut (0..limit).step_by(COARSE_STEP), COARSE_STEP, 0);
        let from = coarse.saturating_sub(REFINE_RANGE);
        let to = (coarse + REFINE_RANGE).min(limit - 1);
        pick(&mut (from..=to), 1, coarse)
    }

    /// Linear crossfade from `mid` into `next`, written to the output at `at`.
    fn blend_into_output(&mut self, at: usize, src: usize) {
        let (ch, n) = (self.channels, self.overlap);
        for i in 0..n {
            let fade = ((i << 12) / n) as i32; // 0 .. 4096
            for c in 0..ch {
                let a = self.mid[i * ch + c] as i32;
                let b = self.input[src + i * ch + c] as i32;
                self.output[at + i * ch + c] = ((a * (4096 - fade) + b * fade) >> 12) as i16;
            }
        }
    }

    /// One window: `sequence - overlap` frames out, the input stepped along by
    /// the factor. Returns the input frames consumed.
    fn iterate(&mut self) -> usize {
        let ch = self.channels;
        let offset = self.best_offset();
        let dst = self.output_frames * ch;
        let src = offset * ch;
        if self.primed {
            self.blend_into_output(dst, src);
            self.output_frames += self.overlap;
            let straight = self.sequence.saturating_sub(2 * self.overlap);
            let (d, s) = (dst + self.overlap * ch, src + self.overlap * ch);
            self.output[d..d + straight * ch].copy_from_slice(&self.input[s..s + straight * ch]);
            self.output_frames += straight;
        } else {
            // The first window has nothing to crossfade with: written out, and
            // the machine primed from its tail.
            let straight = self.sequence - self.overlap;
            self.output[dst..dst + straight * ch].copy_from_slice(&self.input[src..src + straight * ch]);
            self.output_frames += straight;
            self.primed = true;
        }
        // The tail is what the next window lines up with.
        let t = (offset + self.sequence - self.overlap) * ch;
        let len = self.overlap * ch;
        self.mid.copy_from_slice(&self.input[t..t + len]);

        // The fractional step is carried, or 1.5x drifts to 1.49x over an hour.
        self.skip_fraction += self.factor * (self.sequence - self.overlap) as f64;
        let mut skip = self.skip_fraction as usize;
        self.skip_fraction -= skip as f64;
        skip = skip.min(self.input_frames);
        if skip > 0 {
            self.input.copy_within(skip * ch..self.input_frames * ch, 0);
            self.input_frames -= skip;
        }
        skip
    }

    /// Pulls `out.len() / channels` output frames (fewer only at the end).
    /// Input comes through `fill`, which behaves like a decoder read (frames
    /// written into the slice, 0 at the end). Returns `(frames out, input
    /// frames consumed)`: the book's position advances by the second.
    pub fn pull(&mut self, out: &mut [i16], mut fill: impl FnMut(&mut [i16]) -> usize) -> (usize, u64) {
        let ch = self.channels;
        let want = out.len() / ch;
        if want == 0 {
            return (0, 0);
        }
        // At 1.0 nothing to do, and that must also mean no buffering: an
        // untouched track gains no window of latency.
        if self.factor > 0.999 && self.factor < 1.001 && self.output_read >= self.output_frames {
            let got = fill(&mut out[..want * ch]);
            return (got, got as u64);
        }
        let (mut written, mut consumed) = (0usize, 0u64);
        while written < want {
            // Whatever is finished goes out first.
            if self.output_read < self.output_frames {
                let take = (self.output_frames - self.output_read).min(want - written);
                out[written * ch..(written + take) * ch]
                    .copy_from_slice(&self.output[self.output_read * ch..(self.output_read + take) * ch]);
                self.output_read += take;
                written += take;
                continue;
            }
            self.output_frames = 0;
            self.output_read = 0;

            // The input up to a full window plus its search room.
            let needed = self.sequence + self.seek;
            let mut eof = false;
            while self.input_frames < needed {
                let at = self.input_frames * ch;
                let got = fill(&mut self.input[at..self.input_capacity * ch]);
                if got == 0 {
                    eof = true;
                    break;
                }
                self.input_frames += got;
            }

            if self.input_frames < self.sequence {
                // The stream has ended with less than a window: it goes out as
                // it is -- but crossfaded onto the tail already written, or the
                // last moment of every chapter ends in a click.
                if !(eof && self.input_frames > 0) {
                    break;
                }
                if self.primed {
                    let n = self.overlap.min(self.input_frames);
                    for i in 0..n {
                        let fade = ((i << 12) / n) as i32;
                        for c in 0..ch {
                            let a = self.mid[i * ch + c] as i32;
                            let b = self.input[i * ch + c] as i32;
                            self.input[i * ch + c] = ((a * (4096 - fade) + b * fade) >> 12) as i16;
                        }
                    }
                    self.primed = false; // once, on the way out
                }
                let take = self.input_frames.min(want - written);
                out[written * ch..(written + take) * ch].copy_from_slice(&self.input[..take * ch]);
                written += take;
                consumed += take as u64;
                self.input.copy_within(take * ch..self.input_frames * ch, 0);
                self.input_frames -= take;
                continue;
            }
            consumed += self.iterate() as u64;
        }
        (written, consumed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 200 Hz sine at 16 kHz, `secs` long, mono.
    fn tone(secs: f64) -> Vec<i16> {
        let n = (16000.0 * secs) as usize;
        (0..n).map(|i| ((i as f64 * 200.0 * 2.0 * std::f64::consts::PI / 16000.0).sin() * 10000.0) as i16).collect()
    }

    fn run(factor: f64) -> (usize, u64) {
        let src = tone(2.0);
        let mut s = Speed::new(1, 16000).unwrap();
        s.set_factor(factor);
        let mut pos = 0;
        let mut out = vec![0i16; 512];
        let (mut total_out, mut total_in) = (0, 0);
        loop {
            let (n, used) = s.pull(&mut out, |dst| {
                let n = dst.len().min(src.len() - pos);
                dst[..n].copy_from_slice(&src[pos..pos + n]);
                pos += n;
                n
            });
            if n == 0 {
                break;
            }
            total_out += n;
            total_in += used;
        }
        (total_out, total_in)
    }

    #[test]
    fn bypass_at_one() {
        assert_eq!(run(1.0), (32000, 32000));
    }

    #[test]
    fn faster_is_shorter_and_consumes_everything() {
        let (out, consumed) = run(1.5);
        assert!((out as f64 - 32000.0 / 1.5).abs() < 1200.0, "{out}");
        assert!(consumed <= 32000 && consumed > 31000, "{consumed}");
        let (out, _) = run(0.5);
        assert!((out as f64 - 64000.0).abs() < 2500.0, "{out}");
    }

    #[test]
    fn limits() {
        assert!(Speed::new(3, 44100).is_none() && Speed::new(2, 1000).is_none());
        let mut s = Speed::new(2, 44100).unwrap();
        s.set_factor(10.0);
        assert_eq!(s.factor(), 4.0);
    }
}
