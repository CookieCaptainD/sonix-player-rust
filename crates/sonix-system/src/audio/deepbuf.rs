//! The deep buffer of the power-saving mode, as arithmetic: the card's buffer
//! is opened for 2.5 s, but filled only to the usual depth (8 periods) until
//! the queue is to go deep. Deep, it is filled to the top in one burst and the
//! thread sleeps until the usual depth is left, then fills again: one wake-up
//! every couple of seconds instead of one per period, and the decoder's work
//! done in runs. Getting deeper never interrupts the sound; getting shallow
//! again rewinds what is queued beyond the usual depth.

pub const DEEP_MS: u64 = 2500;
/// More periods than this and some drivers refuse the buffer outright.
pub const MAX_PERIODS: u32 = 64;

/// Periods to ask for: enough for [`DEEP_MS`], never fewer than `normal`.
pub fn periods_for(period: usize, rate: u32, normal: u32) -> u32 {
    if period == 0 || rate == 0 {
        return normal;
    }
    let want = (rate as u64 * DEEP_MS / 1000).div_ceil(period as u64);
    (want.min(MAX_PERIODS as u64) as u32).max(normal)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Write,
    /// Wait until this many frames have played.
    Wait(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct Gate {
    /// The whole buffer and the usual depth, in frames.
    pub buffer: usize,
    pub normal: usize,
    filling: bool,
}

impl Gate {
    pub const NONE: Gate = Gate { buffer: 0, normal: 0, filling: false };

    pub fn new(buffer: usize, normal: usize) -> Gate {
        Gate { buffer, normal, filling: false }
    }

    /// A buffer opened larger than the usual depth.
    pub fn active(&self) -> bool {
        self.buffer > self.normal && self.normal > 0
    }

    /// Before a block of `frames` with `queued` in the card.
    pub fn step(&mut self, queued: usize, frames: usize, deep: bool) -> Step {
        if !deep {
            self.filling = false;
            let top = self.normal.max(frames);
            return if queued + frames <= top { Step::Write } else { Step::Wait(queued + frames - top) };
        }
        if self.filling && queued + frames <= self.buffer {
            return Step::Write;
        }
        if queued <= self.normal {
            self.filling = true;
            return Step::Write;
        }
        self.filling = false;
        Step::Wait(queued - self.normal)
    }

    /// What a return to the usual depth takes back from the card.
    pub fn excess(&self, queued: usize) -> usize {
        queued.saturating_sub(self.normal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_for_two_and_a_half_seconds() {
        assert_eq!(periods_for(4096, 44100, 8), 27);
        assert_eq!(periods_for(4096, 8000, 8), 8, "never below the usual");
        assert_eq!(periods_for(1024, 384_000, 8), MAX_PERIODS);
        assert_eq!(periods_for(0, 44100, 8), 8);
    }

    #[test]
    fn usual_depth_then_bursts() {
        let mut g = Gate::new(27 * 4096, 8 * 4096);
        assert!(g.active());
        assert_eq!(g.step(0, 4096, false), Step::Write);
        assert_eq!(g.step(7 * 4096, 4096, false), Step::Write);
        assert_eq!(g.step(8 * 4096, 4096, false), Step::Wait(4096), "the usual depth is the cap");
        // Deep: filled to the top in one go...
        assert_eq!(g.step(8 * 4096, 4096, true), Step::Write);
        assert_eq!(g.step(26 * 4096, 4096, true), Step::Write);
        // ...then a sleep down to the usual depth.
        assert_eq!(g.step(27 * 4096 - 100, 4096, true), Step::Wait(19 * 4096 - 100));
        assert_eq!(g.step(20 * 4096, 4096, true), Step::Wait(12 * 4096), "no top-up halfway");
        assert_eq!(g.step(8 * 4096, 4096, true), Step::Write);
        assert_eq!(g.excess(20 * 4096), 12 * 4096);
        assert_eq!(g.excess(100), 0);
        assert!(!Gate::new(8 * 4096, 8 * 4096).active());
        assert!(!Gate::NONE.active());
    }
}
