//! Port of `src/system/input/hookclicks.c`: one, two or three clicks on the
//! centre button of a cable remote become play/pause, next and previous.
//!
//! A click cannot become play/pause until it is known that no second one is
//! coming; [`HOOK_MULTI_CLICK_MS`] is that wait. If the driver emits its own
//! next/previous, that is acted on at once and the pending count is dropped
//! ([`HookClicks::cancel`]), so one gesture is never counted twice.

/// Long enough for a deliberate double click, short enough that the pause
/// before the music stops is not read as the button being missed.
pub const HOOK_MULTI_CLICK_MS: u32 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookGesture {
    PlayPause,
    Next,
    Prev,
}

/// `Default` is the idle state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HookClicks {
    clicks: u32,
    due: u32, // when the window closes; meaningless with no clicks counted
}

/// Signed difference, never `now >= due`: the millisecond clock wraps every
/// ~49 days and the plain comparison reads backwards across the wrap.
fn reached(now: u32, deadline: u32) -> bool {
    now.wrapping_sub(deadline) as i32 >= 0
}

impl HookClicks {
    /// A press of the centre button. The window runs from the LAST click, so
    /// three clicks at a thumb's pace all fit.
    pub fn press(&mut self, now_ms: u32) {
        self.clicks += 1;
        self.due = now_ms.wrapping_add(HOOK_MULTI_CLICK_MS);
    }

    pub fn pending(&self) -> bool {
        self.clicks > 0
    }

    /// Milliseconds until the window closes, `None` with nothing pending --
    /// what a poll() deadline is built from (C: -1).
    pub fn timeout(&self, now_ms: u32) -> Option<u32> {
        if !self.pending() {
            return None;
        }
        Some(if reached(now_ms, self.due) { 0 } else { self.due.wrapping_sub(now_ms) })
    }

    /// True once no further click can join the ones already counted.
    pub fn expired(&self, now_ms: u32) -> bool {
        self.pending() && reached(now_ms, self.due)
    }

    /// The gesture the counted clicks add up to; back to idle.
    pub fn take(&mut self) -> Option<HookGesture> {
        let clicks = self.clicks;
        self.cancel();
        match clicks {
            0 => None,
            1 => Some(HookGesture::PlayPause),
            2 => Some(HookGesture::Next),
            // A fourth click is a slipped thumb, not a fourth meaning.
            _ => Some(HookGesture::Prev),
        }
    }

    /// Back to idle with no gesture: the driver counted this one itself.
    pub fn cancel(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle() {
        let mut h = HookClicks::default();
        assert!(!h.pending());
        assert_eq!(h.timeout(5), None);
        assert!(!h.expired(5));
        assert_eq!(h.take(), None);
    }

    #[test]
    fn counts_clicks() {
        for (n, g) in [(1, HookGesture::PlayPause), (2, HookGesture::Next), (3, HookGesture::Prev), (5, HookGesture::Prev)] {
            let mut h = HookClicks::default();
            for i in 0..n {
                h.press(1000 + i * 100);
            }
            assert_eq!(h.take(), Some(g));
            assert!(!h.pending());
        }
    }

    #[test]
    fn window_runs_from_last_click() {
        let mut h = HookClicks::default();
        h.press(1000);
        h.press(1250);
        assert!(!h.expired(1400));
        assert_eq!(h.timeout(1400), Some(150));
        assert!(h.expired(1550));
        assert_eq!(h.timeout(1600), Some(0));
    }

    #[test]
    fn survives_clock_wrap() {
        let mut h = HookClicks::default();
        h.press(u32::MAX - 100);
        assert!(!h.expired(u32::MAX));
        assert_eq!(h.timeout(u32::MAX), Some(200));
        assert!(!h.expired(150));
        assert!(h.expired(199));
    }

    #[test]
    fn cancel_drops_the_count() {
        let mut h = HookClicks::default();
        h.press(0);
        h.cancel();
        assert_eq!(h.take(), None);
    }
}
