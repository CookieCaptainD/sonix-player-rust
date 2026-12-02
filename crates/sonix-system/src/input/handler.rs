//! The central input handler's pure half: the event type every input node
//! hands in, and the play/pause gesture engine of the cable remote and USB-C
//! remotes. No threads, no clock of its own -- the times come in with the
//! events -- so every timing rule is testable with simulated events.
//!
//! The gestures of the play/pause key ([`Gestures`]):
//! - every press and release goes into a queue, and the evaluation is put off
//!   until [`DEBOUNCE_MS`] after the latest one (each new event restarts it);
//! - when it runs, only the events of the latest one's source are counted, so
//!   a cable remote and a USB remote pressed together never make a mixed
//!   gesture;
//! - clicks (a press with its release) and whether the key is still held make
//!   the gesture: 1, 2, 3 clicks are play/pause, next, previous; held after 0
//!   or 2 clicks steps back, after 1 click forward, a step every
//!   [`HOLD_PLAY_MS`] (the music heard in between) until the release; held
//!   after 3 clicks turns the volume down, after 4 up, a step at once, the
//!   next after [`VOLUME_HOLD_DELAY_MS`], then every [`VOLUME_HOLD_PERIOD_MS`]
//!   until the release;
//! - a release more than [`DEBOUNCE_MS`] after the press it ends empties the
//!   queue and does nothing (the hold it ended, if one ran, ends with it).
//!
//! The rest of the input handling (threads, nodes, the case buttons) lives in
//! `device::system::input`; it feeds this engine and acts on what it returns.

/// How long the play/pause key must stay quiet before its gesture counts.
pub const DEBOUNCE_MS: u32 = 250;
/// One step of a held play/pause key.
pub const HOLD_STEP_SECONDS: f64 = 10.0;
/// What is heard between two steps.
pub const HOLD_PLAY_MS: u32 = 1000;
/// A held volume gesture: the first step at once, the second after this...
pub const VOLUME_HOLD_DELAY_MS: u32 = 400;
/// ...and the rest this far apart (5 steps a second: from a cable remote,
/// with no screen in sight, every step should be heard before the next).
pub const VOLUME_HOLD_PERIOD_MS: u32 = 200;

/// Where an event came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEventSource {
    /// The device's own buttons (and its touch panel).
    Gpio,
    /// The cable remote of wired headphones (sa_earpods_adc).
    Headset,
    /// A remote plugged in over USB-C, a USB headset for one.
    UsbC,
    /// A Bluetooth remote (AVRCP keys, as bluez builds them): acted on at
    /// once, never debounced -- bluez has its own idea of the key.
    Bluetooth,
}

/// `libc::timeval` -- what `struct input_event` carries. The Windows build
/// (tests only) has no libc, so it gets a stand-in with the same fields.
#[cfg(unix)]
pub type TimeVal = libc::timeval;

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeVal {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

/// One event of an input node, tagged with its source.
#[derive(Clone, Copy)]
pub struct InputEvent {
    pub source: InputEventSource,
    pub time: TimeVal,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    /// The event's time on the millisecond clock the handler runs on.
    pub fn time_ms(&self) -> u32 {
        time_ms(&self.time)
    }
}

/// Milliseconds, wrapping like the rest of the input code's clock.
pub fn time_ms(t: &TimeVal) -> u32 {
    (t.tv_sec as i64).wrapping_mul(1000).wrapping_add(t.tv_usec as i64 / 1000) as u32
}

/// The inverse, for stamping an event with the handler's own clock.
pub fn timeval_from_ms(ms: u32) -> TimeVal {
    let mut t: TimeVal = unsafe { std::mem::zeroed() };
    t.tv_sec = (ms / 1000) as _;
    t.tv_usec = ((ms % 1000) * 1000) as _;
    t
}

/// Signed difference, never `now >= due`: the millisecond clock wraps.
pub fn reached(now: u32, due: u32) -> bool {
    now.wrapping_sub(due) as i32 >= 0
}

/// Milliseconds from `now` to `due`, 0 once reached.
pub fn left(now: u32, due: u32) -> u32 {
    (due.wrapping_sub(now) as i32).max(0) as u32
}

/// What a play/pause gesture asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    /// One click: play or pause, whichever it is not doing.
    PlayPause { was_playing: bool },
    /// Two clicks: the next chapter or track.
    Next,
    /// Three clicks: the chapter's or track's start, in its first seconds the
    /// previous one.
    Prev,
    /// One step of a hold ([`HOLD_STEP_SECONDS`]), repeated every
    /// [`HOLD_PLAY_MS`] while the key stays down.
    HoldStep { forward: bool, was_playing: bool },
    /// The seek hold is over (released, or interrupted).
    HoldEnd { was_playing: bool },
    /// One volume step of a hold after 3 (down) or 4 (up) clicks; a volume
    /// hold just stops, it has no end to act on.
    VolumeStep { up: bool },
}

/// How a queue adds up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub source: InputEventSource,
    /// Complete press + release pairs.
    pub clicks: u32,
    /// The last event is a press.
    pub is_held: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Press {
    source: InputEventSource,
    down: bool,
    at: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldKind {
    Seek { forward: bool },
    Volume { up: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hold {
    source: InputEventSource,
    kind: HoldKind,
    was_playing: bool,
    next_step: u32,
}

impl Hold {
    fn step(&self) -> Gesture {
        match self.kind {
            HoldKind::Seek { forward } => Gesture::HoldStep { forward, was_playing: self.was_playing },
            HoldKind::Volume { up } => Gesture::VolumeStep { up },
        }
    }

    /// The pause between this step and the next; `first`: after the step
    /// that started the hold.
    fn period(&self, first: bool) -> u32 {
        match self.kind {
            HoldKind::Seek { .. } => HOLD_PLAY_MS,
            HoldKind::Volume { .. } if first => VOLUME_HOLD_DELAY_MS,
            HoldKind::Volume { .. } => VOLUME_HOLD_PERIOD_MS,
        }
    }

    /// What ending it asks for: a seek hold gives the music back as it was.
    fn end(&self, out: &mut Vec<Gesture>) {
        if let HoldKind::Seek { .. } = self.kind {
            out.push(Gesture::HoldEnd { was_playing: self.was_playing });
        }
    }
}

/// The gesture engine. `Default` is idle.
#[derive(Default)]
pub struct Gestures {
    queue: Vec<Press>,
    /// When the debounced evaluation runs.
    due: Option<u32>,
    hold: Option<Hold>,
}

/// More presses than this in one gesture are a stuck key, not a gesture.
const QUEUE_MAX: usize = 32;

impl Gestures {
    /// Clicks and hold of the queue's latest source; `None` when empty.
    pub fn summary(&self) -> Option<Summary> {
        let last = self.queue.last()?;
        let mut clicks = 0;
        let mut open = false;
        for p in self.queue.iter().filter(|p| p.source == last.source) {
            if p.down {
                open = true;
            } else if open {
                clicks += 1;
                open = false;
            }
        }
        Some(Summary { source: last.source, clicks, is_held: last.down })
    }

    pub fn pending(&self) -> bool {
        self.due.is_some()
    }

    pub fn holding(&self) -> bool {
        self.hold.is_some()
    }

    /// Whose gesture is under way (held, or waiting for its debounce).
    pub fn active_source(&self) -> Option<InputEventSource> {
        self.hold.map(|h| h.source).or_else(|| self.due.and(self.queue.last().map(|p| p.source)))
    }

    /// The next moment [`tick`](Self::tick) has something to do.
    pub fn deadline(&self) -> Option<u32> {
        match (self.due, self.hold.map(|h| h.next_step)) {
            (Some(a), Some(b)) => Some(if reached(a, b) { b } else { a }),
            (a, b) => a.or(b),
        }
    }

    /// A press (`down`) or release of the play/pause key at `at`.
    /// `held_already`: the driver itself reports the key as held (the cable
    /// remote sends KEY_FASTFORWARD for that), so the hold is evaluated at
    /// once instead of after the debounce. `was_playing` is asked when a
    /// gesture is evaluated, not now.
    pub fn key(&mut self, source: InputEventSource, down: bool, held_already: bool, at: u32, was_playing: &dyn Fn() -> bool, out: &mut Vec<Gesture>) {
        // Whatever fell due before this event happened first.
        self.tick(at, was_playing, out);
        if let Some(h) = self.hold.take() {
            // Any event of the key ends a hold; its release is used up by it.
            h.end(out);
            self.clear();
            if !down {
                return;
            }
        }
        if !down {
            match self.queue.last() {
                // A release with nothing pressed: the press went to someone else.
                None => return,
                Some(last) if last.down && at.wrapping_sub(last.at) > DEBOUNCE_MS => {
                    self.clear();
                    return;
                }
                _ => {}
            }
        }
        if self.queue.len() >= QUEUE_MAX {
            self.queue.remove(0);
        }
        self.queue.push(Press { source, down, at });
        if held_already && down {
            self.due = None;
            self.evaluate(at, was_playing, out);
        } else {
            self.due = Some(at.wrapping_add(DEBOUNCE_MS));
        }
    }

    /// What is due by `now`: the debounced evaluation, the next hold step.
    pub fn tick(&mut self, now: u32, was_playing: &dyn Fn() -> bool, out: &mut Vec<Gesture>) {
        if let Some(due) = self.due.filter(|&d| reached(now, d)) {
            self.due = None;
            self.evaluate(due, was_playing, out);
        }
        if let Some(h) = self.hold.as_mut().filter(|h| reached(now, h.next_step)) {
            h.next_step = now.wrapping_add(h.period(false));
            out.push(h.step());
        }
    }

    /// Another key on the same remote: a hold ends, and clicks that were
    /// waiting count now rather than after the debounce (the old
    /// hookclicks behaviour). A key still down is left to its release.
    pub fn other_key(&mut self, now: u32, was_playing: &dyn Fn() -> bool, out: &mut Vec<Gesture>) {
        self.tick(now, was_playing, out);
        if let Some(h) = self.hold.take() {
            h.end(out);
            self.clear();
            return;
        }
        if self.due.is_some() && self.queue.last().is_some_and(|p| !p.down) {
            self.due = None;
            self.evaluate(now, was_playing, out);
        }
    }

    /// Back to idle with no gesture (the driver counted the clicks itself, or
    /// the node is gone); a running hold still gets its end.
    pub fn cancel(&mut self, out: &mut Vec<Gesture>) {
        if let Some(h) = self.hold.take() {
            h.end(out);
        }
        self.clear();
    }

    fn clear(&mut self) {
        self.queue.clear();
        self.due = None;
    }

    fn evaluate(&mut self, now: u32, was_playing: &dyn Fn() -> bool, out: &mut Vec<Gesture>) {
        let Some(s) = self.summary() else { return };
        // Only the latest source's events count; the others are dropped.
        self.queue.retain(|p| p.source == s.source);
        if s.is_held {
            let kind = match s.clicks {
                1 => HoldKind::Seek { forward: true },
                3 => HoldKind::Volume { up: false },
                n if n >= 4 => HoldKind::Volume { up: true },
                _ => HoldKind::Seek { forward: false },
            };
            let mut h = Hold { source: s.source, kind, was_playing: was_playing(), next_step: now };
            h.next_step = now.wrapping_add(h.period(true));
            out.push(h.step());
            self.hold = Some(h);
            return;
        }
        self.queue.clear();
        match s.clicks {
            0 => {}
            1 => out.push(Gesture::PlayPause { was_playing: was_playing() }),
            2 => out.push(Gesture::Next),
            // A fourth click is a slipped thumb, not a fourth meaning.
            _ => out.push(Gesture::Prev),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InputEventSource::*;

    /// A scripted run: events at given times, the gestures with the time each
    /// came out, the engine ticked every millisecond in between like the
    /// handler thread waking at its deadline.
    struct Sim {
        g: Gestures,
        now: u32,
        playing: bool,
        log: Vec<(u32, Gesture)>,
    }

    impl Sim {
        fn new() -> Sim {
            Self::at(0)
        }

        fn at(start: u32) -> Sim {
            Sim { g: Gestures::default(), now: start, playing: true, log: Vec::new() }
        }

        /// Forward only: a target behind `now` is a no-op.
        fn run_to(&mut self, t: u32) {
            while (t.wrapping_sub(self.now) as i32) > 0 {
                self.now = self.now.wrapping_add(1);
                let mut out = Vec::new();
                let p = self.playing;
                self.g.tick(self.now, &|| p, &mut out);
                let now = self.now;
                self.log.extend(out.into_iter().map(|g| (now, g)));
            }
        }

        fn ev(&mut self, src: InputEventSource, down: bool, t: u32) {
            self.ev_full(src, down, false, t);
        }

        fn ev_full(&mut self, src: InputEventSource, down: bool, held: bool, t: u32) {
            // The handler is woken by the event itself, so ticks run up to
            // just before it; anything due exactly at `t` is the engine's
            // own business (key() ticks first).
            self.run_to(t.wrapping_sub(1));
            self.now = t;
            let mut out = Vec::new();
            let p = self.playing;
            self.g.key(src, down, held, t, &|| p, &mut out);
            self.log.extend(out.into_iter().map(|g| (t, g)));
        }

        fn click(&mut self, src: InputEventSource, t: u32) {
            self.ev(src, true, t);
            self.ev(src, false, t + 80);
        }

        fn gestures(&self) -> Vec<Gesture> {
            self.log.iter().map(|&(_, g)| g).collect()
        }
    }

    #[test]
    fn one_click_toggles_after_the_quiet_time() {
        let mut s = Sim::new();
        s.click(Headset, 1000); // up at 1080
        s.run_to(1080 + DEBOUNCE_MS - 1);
        assert!(s.log.is_empty(), "nothing before the debounce ran out");
        s.run_to(1080 + DEBOUNCE_MS);
        assert_eq!(s.log, vec![(1330, Gesture::PlayPause { was_playing: true })]);
        assert!(!s.g.pending() && s.g.summary().is_none(), "queue emptied");
    }

    #[test]
    fn was_playing_is_read_when_the_gesture_runs() {
        let mut s = Sim::new();
        s.click(UsbC, 1000);
        s.playing = false; // changed between the click and the evaluation
        s.run_to(2000);
        assert_eq!(s.gestures(), vec![Gesture::PlayPause { was_playing: false }]);
    }

    #[test]
    fn two_and_three_clicks() {
        let mut s = Sim::new();
        s.click(Headset, 1000);
        s.click(Headset, 1200);
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::Next]);

        let mut s = Sim::new();
        for t in [1000, 1200, 1400] {
            s.click(Headset, t);
        }
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::Prev]);

        let mut s = Sim::new();
        for t in [1000, 1200, 1400, 1600] {
            s.click(UsbC, t);
        }
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::Prev], "a fourth click changes nothing");
    }

    #[test]
    fn each_event_restarts_the_debounce() {
        let mut s = Sim::new();
        // Clicks 240 ms apart (release to press): each lands inside the window
        // the previous release opened.
        s.click(Headset, 1000); // up 1080
        s.click(Headset, 1320); // up 1400
        s.click(Headset, 1640); // up 1720
        s.run_to(1720 + DEBOUNCE_MS - 1);
        assert!(s.log.is_empty());
        s.run_to(1720 + DEBOUNCE_MS);
        assert_eq!(s.gestures(), vec![Gesture::Prev]);
    }

    #[test]
    fn a_gap_longer_than_the_debounce_splits_gestures() {
        let mut s = Sim::new();
        s.click(Headset, 1000); // up 1080, due 1330
        s.click(Headset, 1340);
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::PlayPause { was_playing: true }, Gesture::PlayPause { was_playing: true }]);
    }

    #[test]
    fn held_without_clicks_steps_back_until_released() {
        let mut s = Sim::new();
        s.ev(Headset, true, 1000);
        s.run_to(1000 + DEBOUNCE_MS);
        assert_eq!(s.log, vec![(1250, Gesture::HoldStep { forward: false, was_playing: true })]);
        s.run_to(1250 + HOLD_PLAY_MS);
        s.run_to(1250 + 2 * HOLD_PLAY_MS);
        assert_eq!(s.log.iter().map(|l| l.0).collect::<Vec<_>>(), vec![1250, 2250, 3250], "a step, a second of play, again");
        s.ev(Headset, false, 3600);
        assert_eq!(s.log.last(), Some(&(3600, Gesture::HoldEnd { was_playing: true })));
        let n = s.log.len();
        s.run_to(9000);
        assert_eq!(s.log.len(), n, "nothing after the release");
        assert!(s.g.summary().is_none(), "queue emptied");
    }

    #[test]
    fn one_click_then_held_steps_forward() {
        let mut s = Sim::new();
        s.click(UsbC, 1000); // up 1080
        s.ev(UsbC, true, 1200);
        s.run_to(1200 + DEBOUNCE_MS);
        assert_eq!(s.gestures(), vec![Gesture::HoldStep { forward: true, was_playing: true }]);
        s.ev(UsbC, false, 2000);
        assert_eq!(s.gestures().last(), Some(&Gesture::HoldEnd { was_playing: true }));
    }

    #[test]
    fn two_clicks_then_held_steps_back() {
        let mut s = Sim::new();
        s.playing = false;
        s.click(Headset, 1000);
        s.click(Headset, 1200);
        s.ev(Headset, true, 1400);
        s.run_to(1400 + DEBOUNCE_MS);
        assert_eq!(s.gestures(), vec![Gesture::HoldStep { forward: false, was_playing: false }]);
        s.ev(Headset, false, 1900);
        assert_eq!(s.gestures().last(), Some(&Gesture::HoldEnd { was_playing: false }));
    }

    #[test]
    fn three_clicks_then_held_turns_the_volume_down_until_released() {
        let mut s = Sim::new();
        for t in [1000, 1200, 1400] {
            s.click(Headset, t);
        }
        s.ev(Headset, true, 1600);
        let start = 1600 + DEBOUNCE_MS;
        s.run_to(start);
        assert_eq!(s.log, vec![(start, Gesture::VolumeStep { up: false })], "a step at once");
        s.run_to(start + VOLUME_HOLD_DELAY_MS + 2 * VOLUME_HOLD_PERIOD_MS);
        assert_eq!(
            s.log.iter().map(|l| l.0).collect::<Vec<_>>(),
            vec![start, start + VOLUME_HOLD_DELAY_MS, start + VOLUME_HOLD_DELAY_MS + VOLUME_HOLD_PERIOD_MS, start + VOLUME_HOLD_DELAY_MS + 2 * VOLUME_HOLD_PERIOD_MS]
        );
        assert!(s.gestures().iter().all(|g| *g == Gesture::VolumeStep { up: false }));
        let n = s.log.len();
        s.ev(Headset, false, start + VOLUME_HOLD_DELAY_MS + 2 * VOLUME_HOLD_PERIOD_MS + 50);
        s.run_to(9000);
        assert_eq!(s.log.len(), n, "the release stops it, with no seek end");
        assert!(!s.g.holding() && s.g.summary().is_none());
    }

    #[test]
    fn four_clicks_then_held_turns_the_volume_up() {
        let mut s = Sim::new();
        for t in [1000, 1200, 1400, 1600] {
            s.click(UsbC, t);
        }
        s.ev(UsbC, true, 1800);
        s.run_to(1800 + DEBOUNCE_MS + VOLUME_HOLD_DELAY_MS);
        assert_eq!(s.gestures(), vec![Gesture::VolumeStep { up: true }; 2]);
        s.ev(UsbC, false, 2600);
        assert_eq!(s.gestures().len(), 2);

        // Four clicks without the hold are still the previous chapter.
        let mut s = Sim::new();
        for t in [1000, 1200, 1400, 1600] {
            s.click(UsbC, t);
        }
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::Prev]);
    }

    #[test]
    fn a_volume_hold_ends_quietly_on_another_key_or_cancel() {
        let mut g = Gestures::default();
        let mut out = Vec::new();
        for t in [0, 100, 200] {
            g.key(Headset, true, false, t, &|| true, &mut out);
            g.key(Headset, false, false, t + 50, &|| true, &mut out);
        }
        g.key(Headset, true, false, 300, &|| true, &mut out);
        g.tick(300 + DEBOUNCE_MS, &|| true, &mut out);
        assert_eq!(out, vec![Gesture::VolumeStep { up: false }]);
        g.other_key(700, &|| true, &mut out);
        assert!(!g.holding());
        assert_eq!(out.len(), 1, "no HoldEnd for a volume hold");
    }

    #[test]
    fn a_release_long_after_its_press_does_nothing_more() {
        // The press outlasted the debounce, so the hold started; the release
        // ends it and no click is counted.
        let mut s = Sim::new();
        s.ev(Headset, true, 1000);
        s.ev(Headset, false, 1000 + DEBOUNCE_MS + 1);
        s.run_to(5000);
        assert_eq!(s.gestures(), vec![Gesture::HoldStep { forward: false, was_playing: true }, Gesture::HoldEnd { was_playing: true }]);
    }

    #[test]
    fn the_250ms_rule_without_a_tick() {
        // Driven only by events (the handler thread late): the hold is still
        // seen at its due time, before the release that came after it.
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, false, 0, &|| true, &mut out);
        g.key(Headset, false, false, 400, &|| true, &mut out);
        assert_eq!(out, vec![Gesture::HoldStep { forward: false, was_playing: true }, Gesture::HoldEnd { was_playing: true }]);
        // A press exactly DEBOUNCE_MS long is still a click.
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, false, 0, &|| true, &mut out);
        g.key(Headset, false, false, DEBOUNCE_MS - 1, &|| true, &mut out);
        g.tick(10_000, &|| true, &mut out);
        assert_eq!(out, vec![Gesture::PlayPause { was_playing: true }]);
    }

    #[test]
    fn the_queue_rule_for_a_release_with_no_hold() {
        // The rule as written: last event a press, this one its release more
        // than DEBOUNCE_MS later -> emptied, nothing. Reachable when the press
        // came from another source than a hold would have been counted for.
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.queue.push(Press { source: Headset, down: true, at: 0 });
        g.key(Headset, false, false, 300, &|| true, &mut out);
        assert!(out.is_empty());
        assert!(g.summary().is_none() && !g.pending());
    }

    #[test]
    fn mixed_sources_count_only_the_latest() {
        let mut s = Sim::new();
        s.click(Headset, 1000);
        s.click(Headset, 1150);
        s.click(UsbC, 1300); // the latest source: one click
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::PlayPause { was_playing: true }]);

        let mut s = Sim::new();
        s.click(UsbC, 1000);
        s.click(Headset, 1150);
        s.click(Headset, 1300);
        s.run_to(3000);
        assert_eq!(s.gestures(), vec![Gesture::Next]);

        // A press on one and the release on the other is no click.
        let mut s = Sim::new();
        s.ev(Headset, true, 1000);
        s.ev(UsbC, false, 1050);
        s.run_to(3000);
        assert!(s.gestures().is_empty());
    }

    #[test]
    fn a_driver_reported_hold_starts_at_once() {
        let mut s = Sim::new();
        s.ev_full(Headset, true, true, 1000);
        assert_eq!(s.log, vec![(1000, Gesture::HoldStep { forward: false, was_playing: true })]);
        s.run_to(2000);
        assert_eq!(s.log.len(), 2);
        s.ev(Headset, false, 2100);
        assert_eq!(s.gestures().last(), Some(&Gesture::HoldEnd { was_playing: true }));

        // After one click (PLAYPAUSE press/release), then the driver's hold.
        let mut s = Sim::new();
        s.click(Headset, 1000); // up 1080
        s.ev_full(Headset, true, true, 1200);
        assert_eq!(s.gestures(), vec![Gesture::HoldStep { forward: true, was_playing: true }]);
    }

    #[test]
    fn stray_release_is_ignored() {
        let mut s = Sim::new();
        s.ev(UsbC, false, 1000);
        s.run_to(3000);
        assert!(s.log.is_empty() && !s.g.pending());
    }

    #[test]
    fn other_key_flushes_or_ends() {
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, false, 0, &|| true, &mut out);
        g.key(Headset, false, false, 50, &|| true, &mut out);
        g.other_key(100, &|| true, &mut out);
        assert_eq!(out, vec![Gesture::PlayPause { was_playing: true }], "pending clicks count at once");

        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, true, 0, &|| false, &mut out);
        g.other_key(100, &|| true, &mut out);
        assert_eq!(out, vec![Gesture::HoldStep { forward: false, was_playing: false }, Gesture::HoldEnd { was_playing: false }]);
        assert!(!g.holding());

        // A key still down is left alone.
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, false, 0, &|| true, &mut out);
        g.other_key(100, &|| true, &mut out);
        assert!(out.is_empty() && g.pending());
    }

    #[test]
    fn cancel_drops_pending_clicks() {
        let mut g = Gestures::default();
        let mut out = Vec::new();
        g.key(Headset, true, false, 0, &|| true, &mut out);
        g.key(Headset, false, false, 50, &|| true, &mut out);
        g.cancel(&mut out);
        g.tick(5000, &|| true, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn deadlines() {
        let mut g = Gestures::default();
        let mut out = Vec::new();
        assert_eq!(g.deadline(), None);
        g.key(UsbC, true, false, 100, &|| true, &mut out);
        assert_eq!(g.deadline(), Some(100 + DEBOUNCE_MS));
        g.tick(100 + DEBOUNCE_MS, &|| true, &mut out);
        assert_eq!(g.deadline(), Some(100 + DEBOUNCE_MS + HOLD_PLAY_MS));
        assert_eq!(left(0, 5), 5);
        assert_eq!(left(10, 5), 0);
    }

    #[test]
    fn survives_clock_wrap() {
        let start = u32::MAX - 100;
        let mut s = Sim::at(start);
        s.click(Headset, start.wrapping_add(10)); // up at start+90 = MAX-10
        s.run_to(start.wrapping_add(90 + DEBOUNCE_MS - 1));
        assert!(s.log.is_empty());
        s.run_to(start.wrapping_add(90 + DEBOUNCE_MS));
        assert_eq!(s.gestures(), vec![Gesture::PlayPause { was_playing: true }]);

        let mut s = Sim::at(start);
        s.ev(Headset, true, start.wrapping_add(1));
        s.ev(Headset, false, start.wrapping_add(300)); // across the wrap
        assert_eq!(s.gestures(), vec![Gesture::HoldStep { forward: false, was_playing: true }, Gesture::HoldEnd { was_playing: true }]);
    }

    #[test]
    fn timeval_round_trip() {
        let t = timeval_from_ms(123_456);
        assert_eq!((t.tv_sec as i64, t.tv_usec as i64), (123, 456_000));
        assert_eq!(time_ms(&t), 123_456);
        let ev = InputEvent { source: Gpio, time: t, type_: 1, code: 164, value: 1 };
        assert_eq!(ev.time_ms(), 123_456);
    }
}
