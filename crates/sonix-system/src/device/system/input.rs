//! The central input handler: the physical buttons, the touch panel's wake
//! taps, the headphone cable remote, and media remotes over USB-C or
//! Bluetooth (AVRCP).
//!
//! One reader thread per input node does nothing but read: it stamps each
//! event with its source and hands it to the ONE handler thread, which owns
//! every bit of key state -- the case buttons' repeats, long presses, double
//! clicks and combinations, the remotes' play/pause gestures
//! ([`crate::input::handler::Gestures`]) -- and acts. The device sends no
//! kernel autorepeat, so held keys repeat here, the power key's long press is
//! timed here, and next/previous held become a seek.
//!
//! A reader that loses its node (a read error: the driver went away across a
//! suspend, the remote was unplugged) reports it and opens the node again --
//! the built-in buttons by their driver's name, wherever the node is now; the
//! cable remote and the media remotes are found again by the scanner. Nothing
//! ends on an interrupted read. Events are stamped by CLOCK_MONOTONIC (the
//! clock the handler times with, which a clock set after a wake does not
//! move), or by the arrival time where the kernel will not.

use super::{hooks, Key};
use crate::device::linuxio::{self, InputEvent as RawEvent, EV_KEY, KEY_POWER};
use crate::device::{power, screenshot, sysinfo};
use crate::input::handler::{left, reached, timeval_from_ms, Gesture, Gestures, InputEvent, InputEventSource};
use crate::input::keymap::{Action, Button, KEYMAP};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::*};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::Duration;

const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;
const KEY_PAUSE: u16 = 119;
const KEY_NEXTSONG: u16 = 163;
const KEY_PLAYPAUSE: u16 = 164;
const KEY_PREVIOUSSONG: u16 = 165;
const KEY_STOPCD: u16 = 166;
const KEY_REWIND: u16 = 168;
const KEY_PLAYCD: u16 = 200;
const KEY_PAUSECD: u16 = 201;
const KEY_PLAY: u16 = 207;
const KEY_FASTFORWARD: u16 = 208;
const KEY_STOP: u16 = 128;
const BTN_TOUCH: u16 = 0x14a;
const BUS_USB: u16 = 0x03;
const BUS_VIRTUAL: u16 = 0x06;
const BUS_BLUETOOTH: u16 = 0x05;

const VOLUME_REPEAT_DELAY_MS: u32 = 400;
const VOLUME_REPEAT_PERIOD_MS: u32 = 70;
const POWER_LONG_PRESS_MS: u32 = 1200;
const DOUBLE_CLICK_MS: u32 = 350;
const SEEK_HOLD_MS: u32 = 500;
const SEEK_REPEAT_MS: u32 = 250;
const SEEK_STEP_SECONDS: f64 = 5.0;
/// The centre button held: what sa_earpods_adc reports instead of
/// play/pause (press and release; no KEY_PLAYPAUSE for it).
const HEADSET_HOLD_KEY: u16 = KEY_FASTFORWARD;
/// A click, then held: KEY_REWIND (the custom kernel's sa_earpods_adc).
const HEADSET_CLICK_HOLD_KEY: u16 = KEY_REWIND;
const BT_INPUT_SCAN_MS: u64 = 2000;
const USB_INPUT_SCAN_MS: u64 = 3000;
const BT_INPUT_MAX: usize = 4;
const BT_REMOTE_KEYS: [u16; 9] = [KEY_PLAYPAUSE, KEY_PLAYCD, KEY_PLAY, KEY_PAUSECD, KEY_PAUSE, KEY_STOPCD, KEY_STOP, KEY_NEXTSONG, KEY_PREVIOUSSONG];
/// A lost built-in node is looked for this often, later less often.
const REOPEN_FAST_MS: u64 = 500;
const REOPEN_FAST_TRIES: u32 = 20;
const REOPEN_SLOW_MS: u64 = 5000;

pub const VOLUME_STEP_MIN: i32 = 1;
pub const VOLUME_STEP_MAX: i32 = 5;

/// CLOCK_MONOTONIC in milliseconds, wrapping: the clock the event times are
/// on (EVIOCSCLOCKID), so both can be compared.
fn now_ms() -> u32 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as i64).wrapping_mul(1000).wrapping_add(ts.tv_nsec as i64 / 1_000_000) as u32
}

fn min_timeout(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn key(k: Key) {
    if let Some(f) = hooks().key {
        f(k);
    }
}

fn was_playing() -> bool {
    crate::playback::device_state::get().status == crate::audio::player::Status::Playing
}

// ---------------------------------------------------------------------------
// volume steps and the key lock
// ---------------------------------------------------------------------------

static VOLUME_STEP: AtomicI32 = AtomicI32::new(VOLUME_STEP_MIN);
static KEY_LOCK_WHEN_OFF: AtomicBool = AtomicBool::new(false);
static KEY_LOCK_ENGAGED: AtomicBool = AtomicBool::new(false);

/// One press of a volume key, in percent, everywhere.
pub fn set_volume_step(percent: i32) {
    VOLUME_STEP.store(percent.clamp(VOLUME_STEP_MIN, VOLUME_STEP_MAX), Relaxed);
}

/// "Lock keys while the screen is off": arms volume down + power.
pub fn set_key_lock(on: bool) {
    KEY_LOCK_WHEN_OFF.store(on, Relaxed);
    if !on {
        KEY_LOCK_ENGAGED.store(false, Relaxed);
    }
}

fn volume_delta(code: u16) -> i32 {
    let step = VOLUME_STEP.load(Relaxed);
    if code == KEY_VOLUMEUP {
        step
    } else {
        -step
    }
}

fn apply_volume_step(code: u16) {
    if let Some(f) = hooks().volume_step {
        f(volume_delta(code));
    }
}

fn key_lock_gesture_armed() -> bool {
    KEY_LOCK_WHEN_OFF.load(Relaxed) && !power::screen_is_on()
}

fn keys_locked() -> bool {
    KEY_LOCK_WHEN_OFF.load(Relaxed) && KEY_LOCK_ENGAGED.load(Relaxed) && !power::screen_is_on()
}

// ---------------------------------------------------------------------------
// combinations across nodes: volume up + power (screenshot), volume down +
// power (key lock). Fired keys are consumed; rearmed once all are up.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Combo {
    up: bool,
    down: bool,
    power: bool,
    fired: bool,
}

static COMBO: Mutex<Combo> = Mutex::new(Combo { up: false, down: false, power: false, fired: false });

fn combo() -> std::sync::MutexGuard<'static, Combo> {
    COMBO.lock().unwrap_or_else(|e| e.into_inner())
}

fn combo_key(code: u16) -> bool {
    code == KEY_VOLUMEUP || code == KEY_VOLUMEDOWN || code == KEY_POWER
}

fn combo_active() -> bool {
    combo().fired
}

/// True when this key belongs to a fired combination.
fn combo_press(code: u16) -> bool {
    if !combo_key(code) {
        return false;
    }
    let (shot_ok, lock_ok) = (screenshot::enabled(), key_lock_gesture_armed());
    let (mut fire_shot, mut fire_lock) = (false, false);
    let active = {
        let mut c = combo();
        match code {
            KEY_VOLUMEUP => c.up = true,
            KEY_VOLUMEDOWN => c.down = true,
            _ => c.power = true,
        }
        if c.power && !c.fired {
            if c.up && shot_ok {
                c.fired = true;
                fire_shot = true;
            } else if c.down && lock_ok {
                c.fired = true;
                fire_lock = true;
            }
        }
        c.fired
    };
    if fire_shot {
        crate::log_info!("input: volume up + power -> screenshot");
        screenshot::request();
    }
    if fire_lock {
        let locked = !KEY_LOCK_ENGAGED.load(Relaxed);
        KEY_LOCK_ENGAGED.store(locked, Relaxed);
        crate::log_info!("input: volume down + power -> keys {}", if locked { "locked" } else { "unlocked" });
    }
    active
}

/// True when the release must be ignored.
fn combo_release(code: u16) -> bool {
    if !combo_key(code) {
        return false;
    }
    let mut c = combo();
    match code {
        KEY_VOLUMEUP => c.up = false,
        KEY_VOLUMEDOWN => c.down = false,
        _ => c.power = false,
    }
    let consumed = c.fired;
    if !c.up && !c.down && !c.power {
        c.fired = false;
    }
    consumed
}

// ---------------------------------------------------------------------------
// the side buttons (and the cable remote's other keys), as held
// ---------------------------------------------------------------------------

/// The R3 Pro II reports the media keys swapped (the stock firmware too).
fn media_keys_swapped() -> bool {
    sysinfo::model().is_none_or(|m| m.media_keys_swapped)
}

fn button_for_code(code: u16) -> Option<Button> {
    match code {
        KEY_NEXTSONG => Some(if media_keys_swapped() { Button::Prev } else { Button::Next }),
        KEY_PREVIOUSSONG => Some(if media_keys_swapped() { Button::Next } else { Button::Prev }),
        KEY_PLAYPAUSE => Some(Button::Play),
        KEY_VOLUMEUP => Some(Button::VolUp),
        KEY_VOLUMEDOWN => Some(Button::VolDown),
        _ => None,
    }
}

/// One built-in node (or the cable remote's keys other than play/pause): the
/// state the node's thread kept in locals before the handler was central.
/// Its timing reads the handler's clock at arrival, as it always did.
struct Node {
    name: String,
    headset: bool,
    /// The second click of a double click does the double action.
    override_button: Option<Button>,
    override_action: Action,
    held: Option<u16>,
    held_since: u32,
    next_repeat: u32,
    long_press_done: bool,
    /// Next/previous act on release, so a hold can be a seek instead.
    deferred: bool,
    seeked: bool,
    dbl_first: bool,
    dbl_code: Option<u16>,
    dbl_until: u32,
    held_repeated: bool,
    /// The cable remote's driver reported its centre button held (by this
    /// code); its repeats are ignored until the release.
    driver_hold: Option<u16>,
}

impl Node {
    fn new(name: String, headset: bool) -> Node {
        Node {
            name,
            headset,
            override_button: None,
            override_action: Action::None,
            held: None,
            held_since: 0,
            next_repeat: 0,
            long_press_done: false,
            deferred: false,
            seeked: false,
            dbl_first: false,
            dbl_code: None,
            dbl_until: 0,
            held_repeated: false,
            driver_hold: None,
        }
    }

    fn action(&self, b: Option<Button>) -> Action {
        match b {
            Some(b) if Some(b) == self.override_button => self.override_action,
            Some(b) => KEYMAP.get(b),
            None => Action::None,
        }
    }

    fn is_double_button(&self, code: u16) -> bool {
        !self.headset && KEYMAP.double_enabled() && button_for_code(code).is_some() && button_for_code(code) == KEYMAP.double_button()
    }

    fn action_repeats(&self, b: Option<Button>) -> bool {
        matches!(self.action(b), Action::VolumeUp | Action::VolumeDown)
    }

    fn action_seeks(&self, b: Option<Button>) -> bool {
        matches!(self.action(b), Action::Next | Action::Prev)
    }

    /// What repeats is the action, not the key.
    fn repeats_held(&self, code: Option<u16>) -> bool {
        let Some(code) = code else { return false };
        if self.headset {
            return code == KEY_VOLUMEUP || code == KEY_VOLUMEDOWN;
        }
        let b = button_for_code(code);
        self.action_repeats(b) || self.action_seeks(b)
    }

    fn seeks_held(&self, code: Option<u16>) -> bool {
        code.is_some_and(|c| !self.headset && self.action_seeks(button_for_code(c)))
    }

    /// One step through the track; refused on a live stream.
    fn seek_step(&self, b: Option<Button>) {
        let dir = match self.action(b) {
            Action::Next => SEEK_STEP_SECONDS,
            Action::Prev => -SEEK_STEP_SECONDS,
            _ => return,
        };
        let s = crate::playback::device_state::get();
        if !s.live && s.progress_total_secs > 0.0 {
            crate::playback::device_state::scrub_by(dir);
        }
    }

    fn run_mapped(&self, b: Option<Button>) {
        match self.action(b) {
            Action::PlayPause => key(Key::PlayPause),
            Action::Prev => key(Key::ChapterPrev),
            Action::Next => key(Key::ChapterNext),
            Action::VolumeUp => apply_volume_step(KEY_VOLUMEUP),
            Action::VolumeDown => apply_volume_step(KEY_VOLUMEDOWN),
            Action::None => {}
        }
    }

    fn repeat_held(&self, code: u16) {
        if self.headset {
            return apply_volume_step(code);
        }
        let b = button_for_code(code);
        if self.action_seeks(b) {
            self.seek_step(b);
        } else {
            self.run_mapped(b);
        }
    }

    fn handle_press(&self, code: u16) {
        if !self.headset {
            if let Some(b) = button_for_code(code) {
                return self.run_mapped(Some(b));
            }
        }
        match code {
            KEY_VOLUMEUP | KEY_VOLUMEDOWN => apply_volume_step(code),
            KEY_PLAYPAUSE => key(Key::PlayPause),
            // Only the cable remote gets here: next is next.
            KEY_NEXTSONG => key(Key::Next),
            KEY_PREVIOUSSONG => key(Key::Prev),
            _ => {
                if !power::screen_is_on() {
                    // A real key wakes at once; touches only two in a row.
                    if code < 0x100 {
                        crate::log_info!("input: {} code {code} while screen off -> waking", self.name);
                        power::notify_power_button();
                        return;
                    }
                    if !power::double_tap_wake_enabled() {
                        return;
                    }
                    static LAST_TOUCH: AtomicI32 = AtomicI32::new(i32::MIN);
                    let t = now_ms();
                    let last = LAST_TOUCH.load(Relaxed);
                    if last != i32::MIN && t.wrapping_sub(last as u32) <= 500 {
                        crate::log_info!("input: {} double tap while screen off -> waking", self.name);
                        LAST_TOUCH.store(i32::MIN, Relaxed);
                        power::notify_power_button();
                    } else {
                        LAST_TOUCH.store(t as i32, Relaxed);
                    }
                    return;
                }
                if (0x100..=0x2ff).contains(&code) {
                    return;
                }
                crate::log_info!("input: {} code {code} is not mapped to anything yet", self.name);
            }
        }
    }

    /// A key that is not this node's to time any more (the cable remote's
    /// play/pause went to the gesture engine): what the press of another
    /// key did to the held one before.
    fn forget_held(&mut self) {
        self.held = None;
        self.long_press_done = false;
        self.deferred = false;
        self.seeked = false;
        self.held_repeated = false;
        self.dbl_first = false;
        self.override_button = None;
    }

    /// Milliseconds until [`tick`](Self::tick) has something to do.
    fn timeout(&self, now: u32) -> Option<u32> {
        let mut t = None;
        if self.repeats_held(self.held) {
            t = Some(left(now, self.next_repeat));
        } else if self.held == Some(KEY_POWER) && !self.long_press_done {
            t = Some(left(now, self.held_since.wrapping_add(POWER_LONG_PRESS_MS)));
        }
        min_timeout(t, self.dbl_code.map(|_| left(now, self.dbl_until)))
    }

    /// The timed part: a double click that did not come, a repeat, the power
    /// key's long press. Everything is guarded by its deadline, so it may run
    /// on any wake of the handler.
    fn tick(&mut self, now: u32) {
        if let Some(code) = self.dbl_code.filter(|_| reached(now, self.dbl_until)) {
            self.dbl_code = None;
            self.run_mapped(button_for_code(code));
        }
        // A combination completed later on the other node.
        let suppressed = combo_active();
        if self.repeats_held(self.held) {
            if !reached(now, self.next_repeat) {
                return;
            }
            let seeking = self.seeks_held(self.held);
            if !suppressed {
                self.repeat_held(self.held.unwrap());
            }
            if seeking {
                self.seeked = true;
            }
            self.held_repeated = true;
            self.next_repeat = now.wrapping_add(if seeking { SEEK_REPEAT_MS } else { VOLUME_REPEAT_PERIOD_MS });
        } else if self.held == Some(KEY_POWER) && !self.long_press_done && reached(now, self.held_since.wrapping_add(POWER_LONG_PRESS_MS)) {
            self.long_press_done = true;
            if !suppressed {
                crate::log_info!("input: power held, opening the power menu");
                power::notify_activity();
                if let Some(f) = hooks().power_menu {
                    f();
                }
            }
        }
    }

    /// A key event (already logged by the caller).
    fn on_key(&mut self, code: u16, value: i32) {
        // Locked: the case buttons do nothing in the dark, but volume down
        // still counts towards the combination that unlocks them.
        if !self.headset && button_for_code(code).is_some() && keys_locked() && (value != 0 || Some(code) != self.held) {
            if code == KEY_VOLUMEDOWN {
                if value == 1 {
                    combo_press(code);
                } else if value == 0 {
                    combo_release(code);
                }
            }
            return;
        }
        if value == 1 {
            self.press(code);
        } else if value == 0 {
            self.release(code);
        }
    }

    fn press(&mut self, code: u16) {
        power::notify_activity();
        let is_combo = !self.headset && combo_press(code);
        if self.seeked {
            crate::playback::device_state::scrub_commit();
        }
        let mut second_click = false;
        if let Some(c) = self.dbl_code.take() {
            if code == c && !is_combo {
                second_click = true;
            } else {
                self.run_mapped(button_for_code(c));
            }
        }
        self.override_button = None;
        if second_click {
            self.override_button = button_for_code(code);
            self.override_action = KEYMAP.double_action();
        }
        self.held = Some(code);
        self.held_since = now_ms();
        let seeks = self.seeks_held(self.held);
        self.next_repeat = self.held_since.wrapping_add(if seeks { SEEK_HOLD_MS } else { VOLUME_REPEAT_DELAY_MS });
        self.long_press_done = false;
        self.deferred = false;
        self.seeked = false;
        self.held_repeated = false;
        self.dbl_first = !second_click && !is_combo && self.is_double_button(code);
        if is_combo {
            self.held = None;
            return;
        }
        if self.dbl_first || seeks || (!self.headset && code == KEY_VOLUMEDOWN && key_lock_gesture_armed()) {
            self.deferred = true;
        } else if code != KEY_POWER {
            self.handle_press(code);
        }
    }

    fn release(&mut self, code: u16) {
        let is_combo = !self.headset && combo_release(code);
        if code == KEY_POWER && !self.long_press_done && !is_combo {
            power::notify_power_button();
        }
        if Some(code) != self.held {
            return;
        }
        if self.dbl_first {
            if !self.held_repeated && !is_combo {
                self.dbl_code = Some(code);
                self.dbl_until = now_ms().wrapping_add(DOUBLE_CLICK_MS);
            }
        } else if self.deferred && !self.seeked && !self.held_repeated && !is_combo {
            self.run_mapped(button_for_code(code));
        }
        if self.seeked {
            crate::playback::device_state::scrub_commit();
        }
        self.forget_held();
    }
}

/// Raw codes logged so an unmapped button can be found; no repeats, no touch
/// traffic with the screen off, no BTN_TOUCH.
fn log_key_event(node: &str, ev: &InputEvent) {
    if ev.value == 2 || (!power::screen_is_on() && ev.code >= 0x100) || ev.code == BTN_TOUCH {
        return;
    }
    crate::log_err!(
        "input: {node} key code={} (0x{:x}) value={} ({})",
        ev.code,
        ev.code,
        ev.value,
        match ev.value {
            1 => "press",
            0 => "release",
            _ => "repeat",
        }
    );
}

// ---------------------------------------------------------------------------
// media remotes: Bluetooth (AVRCP, built by bluez) and USB (usbhid)
// ---------------------------------------------------------------------------

/// PLAY is a tap (the headphones never learn the state); PAUSE and STOP
/// are orders. `usb`: bluez's registered player never hears these.
fn handle_remote_key(node: &str, code: u16, usb: bool) {
    use crate::audio::player::{status, Status};
    power::notify_activity();
    if !usb && crate::bluetooth::btplayer::command_is_duplicate() {
        crate::log_info!("input: {node} code {code} already handled by the registered player");
        return;
    }
    let st = status();
    let state = match st {
        Status::Playing => "playing",
        Status::Paused => "paused",
        Status::Stopped => "stopped",
    };
    match code {
        KEY_PLAYCD | KEY_PLAY | KEY_PLAYPAUSE => {
            crate::log_info!("input: {node} play/pause (was {state})");
            key(Key::PlayPause);
        }
        KEY_PAUSECD | KEY_PAUSE | KEY_STOPCD | KEY_STOP => {
            if st == Status::Playing {
                crate::log_info!("input: {node} pause");
                key(Key::PlayPause);
            } else {
                crate::log_info!("input: {node} pause, but it is already {state}: nothing to do");
            }
        }
        KEY_NEXTSONG | KEY_FASTFORWARD => {
            crate::log_info!("input: {node} next");
            key(Key::Next);
        }
        KEY_PREVIOUSSONG | KEY_REWIND => {
            crate::log_info!("input: {node} previous");
            key(Key::Prev);
        }
        KEY_VOLUMEUP | KEY_VOLUMEDOWN => apply_volume_step(code),
        _ => crate::log_info!("input: {node} AVRCP code {code} not mapped"),
    }
}

/// A media remote's node: a USB volume key held repeats at the device keys'
/// pace; everything else acts at once, except USB play/pause (gestures).
struct Remote {
    name: String,
    usb: bool,
    held: Option<u16>,
    next_repeat: u32,
}

impl Remote {
    fn timeout(&self, now: u32) -> Option<u32> {
        self.held.map(|_| left(now, self.next_repeat))
    }

    fn tick(&mut self, now: u32) {
        if let Some(code) = self.held.filter(|_| reached(now, self.next_repeat)) {
            handle_remote_key(&self.name, code, self.usb);
            self.next_repeat = now.wrapping_add(VOLUME_REPEAT_PERIOD_MS);
        }
    }
}

// ---------------------------------------------------------------------------
// the handler thread
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The case buttons and the touch panel.
    Builtin,
    Headset,
    Usb,
    Bluetooth,
}

impl Kind {
    fn source(self) -> InputEventSource {
        match self {
            Kind::Builtin => InputEventSource::Gpio,
            Kind::Headset => InputEventSource::Headset,
            Kind::Usb => InputEventSource::UsbC,
            Kind::Bluetooth => InputEventSource::Bluetooth,
        }
    }
}

enum Msg {
    /// The node is open (again): its state starts fresh.
    Open { node: u32, kind: Kind, name: String },
    Event { node: u32, ev: InputEvent },
    /// The node is lost; what it held is let go.
    Gone { node: u32 },
}

enum State {
    Keys(Node),
    Remote(Remote),
}

struct Entry {
    id: u32,
    kind: Kind,
    state: State,
}

/// Everything the handler thread owns.
#[derive(Default)]
struct Handler {
    nodes: Vec<Entry>,
    /// One engine for every remote: its queue keeps only the latest source.
    gestures: Gestures,
    out: Vec<Gesture>,
}

fn run_gesture(g: Gesture) {
    power::notify_activity();
    match g {
        Gesture::PlayPause { was_playing } => {
            crate::log_info!("input: 1 click -> play/pause (was {})", if was_playing { "playing" } else { "not playing" });
            key(Key::PlayPause);
        }
        Gesture::Next => {
            crate::log_info!("input: 2 clicks -> next chapter/track");
            key(Key::ChapterNext);
        }
        Gesture::Prev => {
            crate::log_info!("input: 3 clicks -> chapter/track start or previous");
            key(Key::ChapterPrev);
        }
        Gesture::HoldStep { forward, was_playing } => key(Key::Seek { forward, was_playing }),
        Gesture::HoldEnd { .. } => {
            crate::log_info!("input: play/pause released, the hold ends");
            key(Key::SeekEnd);
        }
        Gesture::VolumeStep { up } => {
            crate::log_info!("input: {} clicks + hold -> volume {}", if up { 4 } else { 3 }, if up { "up" } else { "down" });
            apply_volume_step(if up { KEY_VOLUMEUP } else { KEY_VOLUMEDOWN });
        }
    }
}

impl Handler {
    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Open { node, kind, name } => {
                self.gone(node);
                let state = match kind {
                    Kind::Builtin => State::Keys(Node::new(name, false)),
                    Kind::Headset => State::Keys(Node::new(name, true)),
                    Kind::Usb | Kind::Bluetooth => State::Remote(Remote { name, usb: kind == Kind::Usb, held: None, next_repeat: 0 }),
                };
                self.nodes.push(Entry { id: node, kind, state });
            }
            Msg::Gone { node } => self.gone(node),
            Msg::Event { node, ev } => self.event(node, ev),
        }
        self.run_out();
    }

    fn gone(&mut self, node: u32) {
        let Some(i) = self.nodes.iter().position(|e| e.id == node) else { return };
        let e = self.nodes.remove(i);
        if let State::Keys(n) = &e.state {
            if n.seeked {
                crate::playback::device_state::scrub_commit();
            }
        }
        if self.gestures.active_source() == Some(e.kind.source()) {
            self.gestures.cancel(&mut self.out);
        }
    }

    fn event(&mut self, node: u32, ev: InputEvent) {
        let Handler { nodes, gestures, out } = self;
        let Some(e) = nodes.iter_mut().find(|e| e.id == node) else { return };
        if ev.type_ != EV_KEY {
            return;
        }
        let at = ev.time_ms();
        match (&mut e.state, e.kind) {
            (State::Keys(n), Kind::Headset) => {
                log_key_event(&n.name, &ev);
                // A press with no release as the device wakes from `mem`.
                if power::headset_keys_settling() {
                    if ev.value == 1 {
                        crate::log_info!("input: {} key {} ignored, the device is waking", n.name, ev.code);
                    }
                    return;
                }
                let hs = InputEventSource::Headset;
                match ev.code {
                    KEY_PLAYPAUSE => {
                        if ev.value == 2 {
                            return;
                        }
                        let down = ev.value == 1;
                        if down {
                            power::notify_activity();
                            n.forget_held();
                        }
                        gestures.key(hs, down, false, at, &was_playing, out);
                    }
                    // sa_earpods_adc counts clicks itself and reports a hold
                    // as KEY_FASTFORWARD (held from the first press) or
                    // KEY_REWIND (a click, then held), some versions with
                    // value 1 again every ~200 ms while held. The first
                    // report is the key held; the rest wait for the release.
                    HEADSET_HOLD_KEY | HEADSET_CLICK_HOLD_KEY => {
                        if ev.value == 0 {
                            if n.driver_hold.take().is_some() {
                                gestures.key(hs, false, false, at, &was_playing, out);
                            }
                            return;
                        }
                        if n.driver_hold.is_some() {
                            return;
                        }
                        n.driver_hold = Some(ev.code);
                        power::notify_activity();
                        n.forget_held();
                        crate::log_info!("input: {} centre button held{}", n.name, if ev.code == HEADSET_CLICK_HOLD_KEY { " after a click" } else { "" });
                        if ev.code == HEADSET_CLICK_HOLD_KEY {
                            // The click the driver counted, as the engine counts it.
                            gestures.key(hs, true, false, at.wrapping_sub(2), &was_playing, out);
                            gestures.key(hs, false, false, at.wrapping_sub(1), &was_playing, out);
                        }
                        gestures.key(hs, true, true, at, &was_playing, out);
                    }
                    // The driver's own two and three clicks: the same
                    // gestures as the engine's, acted on at the press.
                    KEY_NEXTSONG | KEY_PREVIOUSSONG => {
                        if ev.value == 1 {
                            power::notify_activity();
                            n.forget_held();
                            gestures.cancel(out);
                            out.push(if ev.code == KEY_NEXTSONG { Gesture::Next } else { Gesture::Prev });
                        }
                    }
                    _ => {
                        if ev.value == 1 && gestures.active_source() == Some(hs) {
                            gestures.other_key(at, &was_playing, out);
                        }
                        n.on_key(ev.code, ev.value);
                    }
                }
            }
            (State::Keys(n), _) => {
                log_key_event(&n.name, &ev);
                n.on_key(ev.code, ev.value);
            }
            (State::Remote(r), _) => {
                let gesture_key = r.usb && matches!(ev.code, KEY_PLAYPAUSE | KEY_PLAY | KEY_PLAYCD);
                if ev.value == 0 {
                    if Some(ev.code) == r.held {
                        r.held = None;
                    }
                    if gesture_key {
                        gestures.key(InputEventSource::UsbC, false, false, at, &was_playing, out);
                    }
                    return;
                }
                if ev.value != 1 {
                    return; // the kernel's autorepeat: ours is above
                }
                log_key_event(&r.name, &ev);
                if gesture_key {
                    power::notify_activity();
                    r.held = None;
                    gestures.key(InputEventSource::UsbC, true, false, at, &was_playing, out);
                    return;
                }
                if r.usb && gestures.active_source() == Some(InputEventSource::UsbC) {
                    if ev.code == KEY_NEXTSONG || ev.code == KEY_PREVIOUSSONG {
                        gestures.cancel(out);
                    } else {
                        gestures.other_key(at, &was_playing, out);
                    }
                }
                handle_remote_key(&r.name, ev.code, r.usb);
                r.held = None;
                if r.usb && (ev.code == KEY_VOLUMEUP || ev.code == KEY_VOLUMEDOWN) {
                    r.held = Some(ev.code);
                    r.next_repeat = now_ms().wrapping_add(VOLUME_REPEAT_DELAY_MS);
                }
            }
        }
    }

    /// Milliseconds until the next deadline anywhere, `None`: wait for input.
    fn timeout(&self, now: u32) -> Option<u32> {
        let mut t = self.gestures.deadline().map(|d| left(now, d));
        for e in &self.nodes {
            t = min_timeout(
                t,
                match &e.state {
                    State::Keys(n) => n.timeout(now),
                    State::Remote(r) => r.timeout(now),
                },
            );
        }
        t
    }

    fn tick(&mut self, now: u32) {
        for e in &mut self.nodes {
            match &mut e.state {
                State::Keys(n) => n.tick(now),
                State::Remote(r) => r.tick(now),
            }
        }
        self.gestures.tick(now, &was_playing, &mut self.out);
        self.run_out();
    }

    fn run_out(&mut self) {
        for g in std::mem::take(&mut self.out) {
            run_gesture(g);
        }
    }
}

fn handler_thread(rx: Receiver<Msg>) {
    let mut h = Handler::default();
    loop {
        let msg = match h.timeout(now_ms()) {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(t) => rx.recv_timeout(Duration::from_millis(t as u64)),
        };
        match msg {
            Ok(m) => h.on_msg(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        h.tick(now_ms());
    }
}

// ---------------------------------------------------------------------------
// the reader threads
// ---------------------------------------------------------------------------

static NEXT_NODE_ID: AtomicU32 = AtomicU32::new(1);

/// How a reader finds its node again after losing it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reopen {
    /// The same path (the touch panel, the fallback nodes).
    Path,
    /// The node whose driver has this name, wherever it is now.
    Named(String),
    /// Not at all: the thread ends, the claim is released, and the scanner
    /// finds the node again (the cable remote, the media remotes).
    Never,
}

struct Reader {
    id: u32,
    kind: Kind,
    path: String,
    reopen: Reopen,
    tx: Sender<Msg>,
}

fn open_node(path: &str, nonblock: bool) -> Option<OwnedFd> {
    let c = std::ffi::CString::new(path).ok()?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | if nonblock { libc::O_NONBLOCK } else { 0 };
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Events stamped by CLOCK_MONOTONIC from now on; false where the kernel
/// will not (the reader then stamps them itself).
fn set_monotonic(fd: RawFd) -> bool {
    let mut clk: libc::c_int = libc::CLOCK_MONOTONIC;
    linuxio::ioctl_ptr(fd, linuxio::eviocsclockid(), &mut clk) == 0
}

fn poll_in(fd: RawFd, timeout: i32) -> i32 {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut p, 1, timeout) }
}

/// The next whole event. An interrupted read is retried, never an end.
fn read_event(fd: RawFd) -> std::io::Result<RawEvent> {
    let size = std::mem::size_of::<RawEvent>();
    loop {
        let mut ev = RawEvent::default();
        let n = unsafe { libc::read(fd, (&mut ev as *mut RawEvent).cast(), size) };
        if n == size as isize {
            return Ok(ev);
        }
        if n < 0 {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    poll_in(fd, -1);
                    continue;
                }
                _ => return Err(e),
            }
        }
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("read {n} of {size} bytes")));
    }
}

fn node_by_name(name: &str) -> Option<String> {
    event_nodes().into_iter().find(|n| node_name(n).as_deref() == Some(name))
}

fn reopen(r: &mut Reader) -> Option<OwnedFd> {
    let mut tries = 0u32;
    loop {
        let path = match &r.reopen {
            Reopen::Never => return None,
            Reopen::Path => Some(r.path.clone()),
            Reopen::Named(n) => node_by_name(n),
        };
        if let Some(fd) = path.as_deref().and_then(|p| open_node(p, false)) {
            r.path = path.unwrap();
            return Some(fd);
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(if tries < REOPEN_FAST_TRIES { REOPEN_FAST_MS } else { REOPEN_SLOW_MS }));
    }
}

fn reader_thread(mut r: Reader, mut fd: OwnedFd) {
    loop {
        let monotonic = set_monotonic(fd.as_raw_fd());
        if !monotonic {
            crate::log_info!("input: {} keeps its own clock; events stamped on arrival", r.path);
        }
        if r.tx.send(Msg::Open { node: r.id, kind: r.kind, name: r.path.clone() }).is_err() {
            return;
        }
        let err = loop {
            match read_event(fd.as_raw_fd()) {
                Ok(raw) => {
                    let time = if monotonic { raw.time } else { timeval_from_ms(now_ms()) };
                    let ev = InputEvent { source: r.kind.source(), time, type_: raw.type_, code: raw.code, value: raw.value };
                    if r.tx.send(Msg::Event { node: r.id, ev }).is_err() {
                        return;
                    }
                }
                Err(e) => break e,
            }
        };
        let _ = r.tx.send(Msg::Gone { node: r.id });
        drop(fd);
        if r.reopen == Reopen::Never {
            crate::log_info!("input: {} is gone ({err})", r.path);
            return;
        }
        crate::log_err!("input: {} lost ({err}); opening it again", r.path);
        match reopen(&mut r) {
            Some(f) => {
                crate::log_info!("input: {} open again", r.path);
                fd = f;
            }
            None => return,
        }
    }
}

/// A reader for `path`; false when it does not open (logged).
fn spawn_reader(path: &str, kind: Kind, reopen: Reopen, fd: Option<OwnedFd>, tx: &Sender<Msg>, on_exit: Option<fn(&str)>) -> bool {
    let fd = match fd.or_else(|| open_node(path, false)) {
        Some(fd) => fd,
        None => {
            crate::log_err!("input: cannot open {path}: {}", std::io::Error::last_os_error());
            return false;
        }
    };
    let r = Reader { id: NEXT_NODE_ID.fetch_add(1, Relaxed), kind, path: path.to_string(), reopen, tx: tx.clone() };
    let name = match kind {
        Kind::Usb | Kind::Bluetooth => "remote input",
        _ => "input read",
    };
    let p = path.to_string();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            reader_thread(r, fd);
            if let Some(f) = on_exit {
                f(&p);
            }
        })
        .is_ok()
}

fn event_nodes() -> Vec<String> {
    std::fs::read_dir("/dev/input")
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("event")).map(|n| format!("/dev/input/{n}")).collect())
        .unwrap_or_default()
}

fn node_name(node: &str) -> Option<String> {
    let fd = open_node(node, false)?;
    let mut name = [0u8; 128];
    (linuxio::ioctl_ptr(fd.as_raw_fd(), linuxio::eviocgname(127), name.as_mut_ptr()) >= 0).then(|| {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        String::from_utf8_lossy(&name[..end]).into_owned()
    })
}

/// The button devices by their drivers' names, and the touch panel.
fn start_builtin(tx: &Sender<Msg>) {
    const NAMES: [&str; 2] = ["md-gpio-keys", "jz adc keyboard"];
    let touch = hooks().touch_device.and_then(|f| f());
    let mut found = 0;
    for node in event_nodes() {
        let Some(name) = node_name(&node) else { continue };
        if touch.as_deref() == Some(node.as_str()) {
            continue;
        }
        if NAMES.contains(&name.as_str()) {
            crate::log_info!("input: {node} is a built-in button device ({name})");
            spawn_reader(&node, Kind::Builtin, Reopen::Named(name), None, tx, None);
            found += 1;
        }
    }
    if found == 0 {
        crate::log_err!("input: no button device by name; watching event0 and event2");
        for n in ["/dev/input/event0", "/dev/input/event2"] {
            if touch.as_deref() != Some(n) {
                spawn_reader(n, Kind::Builtin, Reopen::Path, None, tx, None);
            }
        }
    }
    spawn_reader(touch.as_deref().unwrap_or("/dev/input/event1"), Kind::Builtin, Reopen::Path, None, tx, None);
}

// ---------------------------------------------------------------------------
// discovery of the cable remote and the media remotes
// ---------------------------------------------------------------------------

static CLAIMED: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HEADSET_CLAIMED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn claim_in(list: &Mutex<Vec<String>>, node: &str, max: usize) -> bool {
    let mut c = list.lock().unwrap_or_else(|e| e.into_inner());
    if c.iter().any(|n| n == node) || c.len() >= max {
        return false;
    }
    c.push(node.to_string());
    true
}

fn release(node: &str) {
    CLAIMED.lock().unwrap_or_else(|e| e.into_inner()).retain(|n| n != node);
}

fn release_headset(node: &str) {
    HEADSET_CLAIMED.lock().unwrap_or_else(|e| e.into_inner()).retain(|n| n != node);
}

fn headset_claimed_any() -> bool {
    !HEADSET_CLAIMED.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

/// sa_earpods_adc, matched by name prefix as the stock binary does. At
/// start, and from the scanner whenever no cable remote is open (it comes
/// back as a new node after a suspend that switched it off).
fn find_headset(tx: &Sender<Msg>) {
    for node in event_nodes() {
        if let Some(name) = node_name(&node).filter(|n| n.starts_with("earpods_")) {
            if !claim_in(&HEADSET_CLAIMED, &node, usize::MAX) {
                continue;
            }
            crate::log_info!("input: {node} is the headset remote ({name})");
            if !spawn_reader(&node, Kind::Headset, Reopen::Never, None, tx, Some(release_headset)) {
                release_headset(&node);
            }
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

fn key_bits(fd: RawFd) -> Option<Vec<u8>> {
    let mut bits = vec![0u8; linuxio::KEY_MAX / 8 + 1];
    (linuxio::ioctl_ptr(fd, linuxio::eviocgbit(EV_KEY, bits.len() as u32), bits.as_mut_ptr()) >= 0).then_some(bits)
}

fn has_key(bits: &[u8], code: u16) -> bool {
    bits.get(code as usize / 8).is_some_and(|b| b >> (code % 8) & 1 != 0)
}

/// The bus of a media remote (Bluetooth, uinput or USB), 0 otherwise.
fn remote_bus(node: &str, usb_only: bool) -> u16 {
    let Some(fd) = open_node(node, true) else { return 0 };
    let mut id = InputId::default();
    if linuxio::ioctl_ptr(fd.as_raw_fd(), linuxio::eviocgid(), &mut id) != 0 {
        return 0;
    }
    let usb = id.bustype == BUS_USB;
    if !(usb || (!usb_only && (id.bustype == BUS_BLUETOOTH || id.bustype == BUS_VIRTUAL))) {
        return 0;
    }
    let Some(bits) = key_bits(fd.as_raw_fd()) else { return 0 };
    let extra: &[u16] = if usb { &[KEY_VOLUMEUP, KEY_VOLUMEDOWN] } else { &[] };
    if BT_REMOTE_KEYS.iter().chain(extra).any(|&k| has_key(&bits, k)) {
        id.bustype
    } else {
        0
    }
}

fn remote_gone(node: &str) {
    crate::log_info!("input: {node} remote disconnected");
    release(node);
}

fn start_remote(node: &str, usb: bool, tx: &Sender<Msg>) {
    let Some(fd) = open_node(node, false) else {
        release(node);
        return;
    };
    let name = node_name(node).unwrap_or_else(|| "?".into());
    let declared: Vec<String> = key_bits(fd.as_raw_fd()).map(|b| BT_REMOTE_KEYS.iter().filter(|&&k| has_key(&b, k)).map(|k| k.to_string()).collect()).unwrap_or_default();
    crate::log_info!("input: {node} is a {} remote ({name}), declared keys: {}", if usb { "USB" } else { "Bluetooth" }, if declared.is_empty() { "none".into() } else { declared.join(",") });
    let kind = if usb { Kind::Usb } else { Kind::Bluetooth };
    if !spawn_reader(node, kind, Reopen::Never, Some(fd), tx, Some(remote_gone)) {
        release(node);
    }
}

fn remote_scanner(tx: Sender<Msg>) {
    let mut last_count = event_nodes().len();
    loop {
        let usb_only = !crate::bluetooth::bluetooth::enabled();
        // Resting while dark in the power-saving mode: the case buttons
        // (power key included) and an open cable remote have readers of their
        // own; only a remote connected in the dark waits for the next look.
        crate::device::saver::rest(
            Duration::from_millis(if usb_only { USB_INPUT_SCAN_MS } else { BT_INPUT_SCAN_MS }),
            crate::device::saver::DARK_SCAN_MS,
        );
        let nodes = event_nodes();
        if nodes.len() != last_count {
            crate::log_info!("input: /dev/input changed ({last_count} nodes -> {})", nodes.len());
            last_count = nodes.len();
        }
        if !headset_claimed_any() {
            find_headset(&tx);
        }
        for node in nodes {
            let bus = remote_bus(&node, usb_only);
            if bus == 0 || !claim_in(&CLAIMED, &node, BT_INPUT_MAX) {
                continue;
            }
            start_remote(&node, bus == BUS_USB, &tx);
        }
    }
}

fn log_input_devices() {
    if let Ok(t) = std::fs::read_to_string("/proc/bus/input/devices") {
        crate::log_info!("input: registered devices\n{t}");
    }
}

/// The handler thread, the readers and the remote scanner.
pub fn start() {
    log_input_devices();
    let (tx, rx) = mpsc::channel();
    if std::thread::Builder::new().name("input".into()).spawn(move || handler_thread(rx)).is_err() {
        crate::log_err!("input: the handler thread will not start");
        return;
    }
    start_builtin(&tx);
    find_headset(&tx);
    let _ = std::thread::Builder::new().name("remote scan".into()).spawn(move || remote_scanner(tx));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_consume_and_rearm() {
        set_key_lock(false);
        assert!(!combo_press(KEY_VOLUMEDOWN));
        assert!(!combo_press(KEY_POWER)); // lock gesture not armed
        assert!(!combo_release(KEY_POWER));
        assert!(!combo_release(KEY_VOLUMEDOWN));
        assert!(!combo_press(KEY_NEXTSONG));
    }

    #[test]
    fn volume_steps_clamp() {
        set_volume_step(9);
        assert_eq!(volume_delta(KEY_VOLUMEUP), 5);
        assert_eq!(volume_delta(KEY_VOLUMEDOWN), -5);
        set_volume_step(0);
        assert_eq!(volume_delta(KEY_VOLUMEUP), 1);
    }

    #[test]
    fn timeouts() {
        assert_eq!(min_timeout(None, Some(5)), Some(5));
        assert_eq!(min_timeout(Some(3), Some(5)), Some(3));
        assert_eq!(min_timeout(Some(9), None), Some(9));
        assert_eq!(min_timeout(None, None), None);
        assert_eq!(left(10, 5), 0);
        assert!(!reached(u32::MAX, 2) && reached(3, u32::MAX));
    }

    #[test]
    fn ioctl_numbers() {
        #[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
        assert_eq!((linuxio::eviocgid(), linuxio::eviocgbit(EV_KEY, 96), linuxio::eviocsclockid()), (0x80084502, 0x80604521, 0x400445a0));
    }

    // --- the handler, driven with simulated events and times ---

    static KEYS: Mutex<Vec<Key>> = Mutex::new(Vec::new());

    fn record(k: Key) {
        KEYS.lock().unwrap().push(k);
    }

    fn take_keys() -> Vec<Key> {
        std::mem::take(&mut *KEYS.lock().unwrap())
    }

    /// The hooks are global: the tests that use them run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn ev(source: InputEventSource, code: u16, value: i32, at: u32) -> InputEvent {
        InputEvent { source, time: timeval_from_ms(at), type_: EV_KEY, code, value }
    }

    fn handler_with(kind: Kind) -> Handler {
        super::super::set_hooks(super::super::Hooks { key: Some(record), ..Default::default() });
        take_keys();
        let mut h = Handler::default();
        h.on_msg(Msg::Open { node: 1, kind, name: "test".into() });
        h
    }

    #[test]
    fn headset_clicks_through_the_handler() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = handler_with(Kind::Headset);
        let src = InputEventSource::Headset;
        for t in [10_000, 10_200] {
            h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 1, t) });
            h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 0, t + 60) });
        }
        h.tick(10_260 + 249);
        assert!(take_keys().is_empty(), "still inside the debounce");
        assert_eq!(h.timeout(10_260 + 249), Some(1));
        h.tick(10_260 + 250);
        assert_eq!(take_keys(), vec![Key::ChapterNext]);
        assert_eq!(h.timeout(20_000), None, "idle: wait for input");
    }

    #[test]
    fn headset_driver_hold_and_release() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = handler_with(Kind::Headset);
        let src = InputEventSource::Headset;
        h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_HOLD_KEY, 1, 5000) });
        let k = take_keys();
        assert_eq!(k.len(), 1);
        assert!(matches!(k[0], Key::Seek { forward: false, .. }), "steps back at once: {k:?}");
        // The custom driver repeats value 1 every 200 ms: not a new hold.
        for t in [5200, 5400, 5600, 5800] {
            h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_HOLD_KEY, 1, t) });
        }
        h.tick(5999);
        assert!(take_keys().is_empty(), "repeats neither step nor end the hold");
        h.tick(6000);
        assert!(matches!(take_keys()[..], [Key::Seek { forward: false, .. }]));
        h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_HOLD_KEY, 0, 6300) });
        assert_eq!(take_keys(), vec![Key::SeekEnd]);
        h.tick(9000);
        assert!(take_keys().is_empty());
    }

    #[test]
    fn headset_driver_gestures() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = handler_with(Kind::Headset);
        let src = InputEventSource::Headset;
        // A click, then held (KEY_REWIND from the driver): forward.
        h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_CLICK_HOLD_KEY, 1, 1000) });
        assert!(matches!(take_keys()[..], [Key::Seek { forward: true, .. }]));
        h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_CLICK_HOLD_KEY, 1, 1200) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, HEADSET_CLICK_HOLD_KEY, 0, 1500) });
        assert_eq!(take_keys(), vec![Key::SeekEnd]);
        // The driver's own two and three clicks: chapter jumps, at the press.
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_NEXTSONG, 1, 3000) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_NEXTSONG, 0, 3001) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PREVIOUSSONG, 1, 4000) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PREVIOUSSONG, 0, 4001) });
        h.tick(9000);
        assert_eq!(take_keys(), vec![Key::ChapterNext, Key::ChapterPrev]);
        // The driver's single click (press and release at once): play/pause.
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 1, 10_000) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 0, 10_000) });
        h.tick(10_250);
        assert_eq!(take_keys(), vec![Key::PlayPause]);
    }

    #[test]
    fn usb_gestures_and_node_loss() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = handler_with(Kind::Usb);
        let src = InputEventSource::UsbC;
        // One click, then held: forward.
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 1, 1000) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 0, 1080) });
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 1, 1200) });
        h.tick(1450);
        assert!(matches!(take_keys()[..], [Key::Seek { forward: true, .. }]));
        // The remote unplugged mid-hold: the hold ends.
        h.on_msg(Msg::Gone { node: 1 });
        assert_eq!(take_keys(), vec![Key::SeekEnd]);
        assert_eq!(h.timeout(2000), None);
        // Events of a node no longer known are dropped.
        h.on_msg(Msg::Event { node: 1, ev: ev(src, KEY_PLAYPAUSE, 1, 3000) });
        h.tick(4000);
        assert!(take_keys().is_empty());
    }

    #[test]
    fn mixed_remotes_count_the_latest_only() {
        let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = handler_with(Kind::Headset);
        h.on_msg(Msg::Open { node: 2, kind: Kind::Usb, name: "usb".into() });
        let (hs, usb) = (InputEventSource::Headset, InputEventSource::UsbC);
        h.on_msg(Msg::Event { node: 1, ev: ev(hs, KEY_PLAYPAUSE, 1, 1000) });
        h.on_msg(Msg::Event { node: 1, ev: ev(hs, KEY_PLAYPAUSE, 0, 1050) });
        h.on_msg(Msg::Event { node: 2, ev: ev(usb, KEY_PLAY, 1, 1100) });
        h.on_msg(Msg::Event { node: 2, ev: ev(usb, KEY_PLAY, 0, 1150) });
        h.on_msg(Msg::Event { node: 1, ev: ev(hs, KEY_PLAYPAUSE, 1, 1200) });
        h.on_msg(Msg::Event { node: 1, ev: ev(hs, KEY_PLAYPAUSE, 0, 1250) });
        h.tick(1500);
        assert_eq!(take_keys(), vec![Key::ChapterNext], "two headset clicks; the USB click is not mixed in");
    }

    #[test]
    fn reader_reports_loss_instead_of_dying_silently() {
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let (tx, rx) = mpsc::channel();
        let r = Reader { id: 7, kind: Kind::Usb, path: "pipe".into(), reopen: Reopen::Never, tx };
        let t = std::thread::spawn(move || reader_thread(r, rd));
        let raw = RawEvent { time: timeval_from_ms(1), type_: EV_KEY, code: KEY_PLAYPAUSE, value: 1 };
        let n = unsafe { libc::write(wr.as_raw_fd(), (&raw as *const RawEvent).cast(), std::mem::size_of::<RawEvent>()) };
        assert_eq!(n as usize, std::mem::size_of::<RawEvent>());
        drop(wr); // the node goes away
        let msgs: Vec<Msg> = rx.iter().collect(); // ends when the reader drops its sender
        t.join().unwrap();
        assert!(matches!(msgs[0], Msg::Open { node: 7, kind: Kind::Usb, .. }));
        match &msgs[1] {
            Msg::Event { node: 7, ev } => {
                assert_eq!((ev.source, ev.code, ev.value), (InputEventSource::UsbC, KEY_PLAYPAUSE, 1));
                // A pipe has no event clock: stamped on arrival, near now.
                assert!(left(ev.time_ms(), now_ms()) < 5000);
            }
            _ => panic!("expected the event"),
        }
        assert!(matches!(msgs[2], Msg::Gone { node: 7 }));
        assert_eq!(msgs.len(), 3);
    }
}
