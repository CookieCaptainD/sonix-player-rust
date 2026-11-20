//! The physical buttons, the headphone cable remote, and media remotes over
//! Bluetooth (AVRCP) or USB. One thread per input node; the device sends no
//! kernel autorepeat, so held keys repeat here, the power key's long press
//! is timed here, and next/previous held become a seek.

use super::{hooks, Key};
use crate::device::linuxio::{self, InputEvent, EV_KEY, KEY_POWER};
use crate::device::{power, screenshot, sysinfo};
use crate::input::hookclicks::{HookClicks, HookGesture};
use crate::input::keymap::{Action, Button, KEYMAP};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::*};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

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
/// The centre button held: what the driver reports instead of play/pause.
const HEADSET_REWIND_KEY: u16 = KEY_FASTFORWARD;
const HEADSET_REWIND_PLAY_MS: u32 = 850;
const BT_INPUT_SCAN_MS: u64 = 2000;
const USB_INPUT_SCAN_MS: u64 = 3000;
const BT_INPUT_MAX: usize = 4;
const BT_REMOTE_KEYS: [u16; 9] = [KEY_PLAYPAUSE, KEY_PLAYCD, KEY_PLAY, KEY_PAUSECD, KEY_PAUSE, KEY_STOPCD, KEY_STOP, KEY_NEXTSONG, KEY_PREVIOUSSONG];

pub const VOLUME_STEP_MIN: i32 = 1;
pub const VOLUME_STEP_MAX: i32 = 5;

fn now_ms() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

fn reached(now: u32, due: u32) -> bool {
    now.wrapping_sub(due) as i32 >= 0
}

fn left(now: u32, due: u32) -> i32 {
    (due.wrapping_sub(now) as i32).max(0)
}

fn key(k: Key) {
    if let Some(f) = hooks().key {
        f(k);
    }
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
// the side buttons, as held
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

/// Per thread: the second click of a double click does the double action.
struct Node {
    name: String,
    headset: bool,
    override_button: Option<Button>,
    override_action: Action,
}

impl Node {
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
            Action::Prev => key(Key::Prev),
            Action::Next => key(Key::Next),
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
}

fn run_hook_gesture(h: &mut HookClicks) {
    match h.take() {
        Some(HookGesture::PlayPause) => key(Key::PlayPause),
        Some(HookGesture::Next) => key(Key::Next),
        Some(HookGesture::Prev) => key(Key::Prev),
        None => {}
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

fn poll_in(fd: RawFd, timeout: i32) -> i32 {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut p, 1, timeout) }
}

fn read_event(fd: RawFd) -> Option<InputEvent> {
    let mut ev = InputEvent::default();
    let size = std::mem::size_of::<InputEvent>();
    (unsafe { libc::read(fd, (&mut ev as *mut InputEvent).cast(), size) } == size as isize).then_some(ev)
}

fn open_node(path: &str, nonblock: bool) -> Option<OwnedFd> {
    let c = std::ffi::CString::new(path).ok()?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | if nonblock { libc::O_NONBLOCK } else { 0 };
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The cable remote's centre button held: a step back, play a while, again.
#[derive(Default)]
struct Rewind {
    active: bool,
    next_step: u32,
}

impl Rewind {
    fn step(&mut self, now: u32) {
        key(Key::StepBack);
        self.next_step = now.wrapping_add(HEADSET_REWIND_PLAY_MS);
    }

    fn start(&mut self, node: &str, now: u32) {
        if !self.active {
            crate::log_info!("input: {node} centre button held, rewinding");
            self.active = true;
        }
        self.step(now);
    }

    fn timeout(&self, now: u32) -> Option<i32> {
        self.active.then(|| left(now, self.next_step))
    }

    fn tick(&mut self, now: u32) {
        if self.active && reached(now, self.next_step) {
            self.step(now);
        }
    }

    fn stop(&mut self, node: &str) {
        if std::mem::replace(&mut self.active, false) {
            crate::log_info!("input: {node} rewind ends");
            key(Key::StepBackEnd);
        }
    }
}

fn min_timeout(a: i32, b: Option<i32>) -> i32 {
    match b {
        Some(b) if a < 0 || b < a => b,
        _ => a,
    }
}

fn scrub_commit() {
    crate::playback::device_state::scrub_commit();
}

fn input_thread(node: String, headset: bool, fd: OwnedFd) {
    let raw = fd.as_raw_fd();
    let mut n = Node { name: node.clone(), headset, override_button: None, override_action: Action::None };
    let mut held: Option<u16> = None;
    let mut held_since = 0u32;
    let mut next_repeat = 0u32;
    let mut long_press_done = false;
    // Next/previous act on release, so a hold can be a seek instead.
    let mut deferred = false;
    let mut seeked = false;
    let mut hook = HookClicks::default();
    let mut rewind = Rewind::default();
    let mut dbl_first = false;
    let mut dbl_code: Option<u16> = None;
    let mut dbl_until = 0u32;
    let mut held_repeated = false;

    loop {
        let now = now_ms();
        let mut timeout = -1;
        if n.repeats_held(held) {
            timeout = left(now, next_repeat);
        } else if held == Some(KEY_POWER) && !long_press_done {
            timeout = left(now, held_since.wrapping_add(POWER_LONG_PRESS_MS));
        }
        timeout = min_timeout(timeout, hook.timeout(now).map(|t| t as i32));
        timeout = min_timeout(timeout, dbl_code.map(|_| left(now, dbl_until)));
        timeout = min_timeout(timeout, rewind.timeout(now));

        let ready = poll_in(raw, timeout);
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready == 0 {
            let now = now_ms();
            if hook.expired(now) {
                run_hook_gesture(&mut hook);
            }
            rewind.tick(now);
            if let Some(code) = dbl_code.filter(|_| reached(now, dbl_until)) {
                dbl_code = None;
                n.run_mapped(button_for_code(code));
            }
            // A combination completed later on the other node's thread.
            let suppressed = combo_active();
            if n.repeats_held(held) {
                if !reached(now, next_repeat) {
                    continue;
                }
                let seeking = n.seeks_held(held);
                if !suppressed {
                    n.repeat_held(held.unwrap());
                }
                if seeking {
                    seeked = true;
                }
                held_repeated = true;
                next_repeat = now.wrapping_add(if seeking { SEEK_REPEAT_MS } else { VOLUME_REPEAT_PERIOD_MS });
            } else if held == Some(KEY_POWER) && !long_press_done && reached(now, held_since.wrapping_add(POWER_LONG_PRESS_MS)) {
                long_press_done = true;
                if !suppressed {
                    crate::log_info!("input: power held, opening the power menu");
                    power::notify_activity();
                    if let Some(f) = hooks().power_menu {
                        f();
                    }
                }
            }
            continue;
        }

        let Some(ev) = read_event(raw) else { break };
        if ev.type_ != EV_KEY {
            continue;
        }
        log_key_event(&node, &ev);

        // A press with no release as the device wakes from `mem`.
        if headset && power::headset_keys_settling() {
            if ev.value == 1 {
                crate::log_info!("input: {node} key {} ignored, the device is waking", ev.code);
            }
            continue;
        }
        if headset && ev.code == HEADSET_REWIND_KEY {
            if ev.value == 1 {
                power::notify_activity();
                hook.cancel();
                rewind.start(&node, now_ms());
            } else if ev.value == 0 {
                rewind.stop(&node);
            }
            continue;
        }
        // Locked: the case buttons do nothing in the dark, but volume down
        // still counts towards the combination that unlocks them.
        if !headset && button_for_code(ev.code).is_some() && keys_locked() && (ev.value != 0 || Some(ev.code) != held) {
            if ev.code == KEY_VOLUMEDOWN {
                if ev.value == 1 {
                    combo_press(ev.code);
                } else if ev.value == 0 {
                    combo_release(ev.code);
                }
            }
            continue;
        }

        if ev.value == 1 {
            power::notify_activity();
            rewind.stop(&node);
            let is_combo = !headset && combo_press(ev.code);
            if seeked {
                scrub_commit();
            }
            let mut second_click = false;
            if let Some(code) = dbl_code.take() {
                if ev.code == code && !is_combo {
                    second_click = true;
                } else {
                    n.run_mapped(button_for_code(code));
                }
            }
            n.override_button = None;
            if second_click {
                n.override_button = button_for_code(ev.code);
                n.override_action = KEYMAP.double_action();
            }
            held = Some(ev.code);
            held_since = now_ms();
            let seeks = n.seeks_held(held);
            next_repeat = held_since.wrapping_add(if seeks { SEEK_HOLD_MS } else { VOLUME_REPEAT_DELAY_MS });
            long_press_done = false;
            deferred = false;
            seeked = false;
            held_repeated = false;
            dbl_first = !second_click && !is_combo && n.is_double_button(ev.code);
            if is_combo {
                held = None;
                continue;
            }
            if dbl_first || seeks || (!headset && ev.code == KEY_VOLUMEDOWN && key_lock_gesture_armed()) {
                deferred = true;
            } else if headset && ev.code == KEY_PLAYPAUSE {
                hook.press(held_since);
            } else if ev.code != KEY_POWER {
                if ev.code == KEY_NEXTSONG || ev.code == KEY_PREVIOUSSONG {
                    hook.cancel(); // the driver counted this one
                } else {
                    run_hook_gesture(&mut hook);
                }
                n.handle_press(ev.code);
            }
            continue;
        }

        if ev.value == 0 {
            let is_combo = !headset && combo_release(ev.code);
            if ev.code == KEY_POWER && !long_press_done && !is_combo {
                power::notify_power_button();
            }
            if Some(ev.code) == held {
                if dbl_first {
                    if !held_repeated && !is_combo {
                        dbl_code = Some(ev.code);
                        dbl_until = now_ms().wrapping_add(DOUBLE_CLICK_MS);
                    }
                } else if deferred && !seeked && !held_repeated && !is_combo {
                    n.run_mapped(button_for_code(ev.code));
                }
                if seeked {
                    scrub_commit();
                }
                held = None;
                long_press_done = false;
                deferred = false;
                seeked = false;
                held_repeated = false;
                dbl_first = false;
                n.override_button = None;
            }
        }
    }
}

fn spawn_input(node: &str, headset: bool, fd: Option<OwnedFd>) {
    let fd = match fd.or_else(|| open_node(node, false)) {
        Some(fd) => fd,
        None => {
            crate::log_err!("input: cannot open {node}: {}", std::io::Error::last_os_error());
            return;
        }
    };
    let node = node.to_string();
    let _ = std::thread::Builder::new().name("input".into()).spawn(move || input_thread(node, headset, fd));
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
fn start_builtin() {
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
            spawn_input(&node, false, None);
            found += 1;
        }
    }
    if found == 0 {
        crate::log_err!("input: no button device by name; watching event0 and event2");
        for n in ["/dev/input/event0", "/dev/input/event2"] {
            if touch.as_deref() != Some(n) {
                spawn_input(n, false, None);
            }
        }
    }
    spawn_input(touch.as_deref().unwrap_or("/dev/input/event1"), false, None);
}

/// sa_earpods_adc, matched by name prefix as the stock binary does.
fn start_headset() {
    for node in event_nodes() {
        if let Some(name) = node_name(&node).filter(|n| n.starts_with("earpods_")) {
            crate::log_info!("input: {node} is the headset remote ({name})");
            spawn_input(&node, true, None);
        }
    }
}

// ---------------------------------------------------------------------------
// media remotes: Bluetooth (AVRCP, built by bluez) and USB (usbhid)
// ---------------------------------------------------------------------------

static CLAIMED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn claim(node: &str) -> bool {
    let mut c = CLAIMED.lock().unwrap_or_else(|e| e.into_inner());
    if c.iter().any(|n| n == node) || c.len() >= BT_INPUT_MAX {
        return false;
    }
    c.push(node.to_string());
    true
}

fn release(node: &str) {
    CLAIMED.lock().unwrap_or_else(|e| e.into_inner()).retain(|n| n != node);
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

fn run_remote_clicks(node: &str, h: &mut HookClicks, usb: bool) {
    match h.take() {
        Some(HookGesture::PlayPause) => handle_remote_key(node, KEY_PLAYPAUSE, usb),
        Some(HookGesture::Next) => handle_remote_key(node, KEY_NEXTSONG, usb),
        Some(HookGesture::Prev) => handle_remote_key(node, KEY_PREVIOUSSONG, usb),
        None => {}
    }
}

fn remote_thread(node: String, usb: bool) {
    let Some(fd) = open_node(&node, false) else {
        release(&node);
        return;
    };
    let raw = fd.as_raw_fd();
    let name = node_name(&node).unwrap_or_else(|| "?".into());
    let declared: Vec<String> = key_bits(raw).map(|b| BT_REMOTE_KEYS.iter().filter(|&&k| has_key(&b, k)).map(|k| k.to_string()).collect()).unwrap_or_default();
    crate::log_info!("input: {node} is a {} remote ({name}), declared keys: {}", if usb { "USB" } else { "Bluetooth" }, if declared.is_empty() { "none".into() } else { declared.join(",") });
    // A USB volume key held repeats at the device keys' pace.
    let mut held: Option<u16> = None;
    let mut next_repeat = 0u32;
    let mut clicks = HookClicks::default();
    loop {
        let now = now_ms();
        let timeout = min_timeout(held.map_or(-1, |_| left(now, next_repeat)), clicks.timeout(now).map(|t| t as i32));
        let ready = poll_in(raw, timeout);
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready == 0 {
            let now = now_ms();
            if clicks.expired(now) {
                run_remote_clicks(&node, &mut clicks, usb);
            }
            if let Some(code) = held.filter(|_| reached(now, next_repeat)) {
                handle_remote_key(&node, code, usb);
                next_repeat = now.wrapping_add(VOLUME_REPEAT_PERIOD_MS);
            }
            continue;
        }
        // The node dies with the disconnection.
        let Some(ev) = read_event(raw) else { break };
        if ev.type_ != EV_KEY {
            continue;
        }
        if ev.value == 0 {
            if Some(ev.code) == held {
                held = None;
            }
            continue;
        }
        if ev.value != 1 {
            continue; // the kernel's autorepeat: ours is above
        }
        log_key_event(&node, &ev);
        if usb && matches!(ev.code, KEY_PLAYPAUSE | KEY_PLAY | KEY_PLAYCD) {
            clicks.press(now_ms());
            held = None;
            continue;
        }
        if ev.code == KEY_NEXTSONG || ev.code == KEY_PREVIOUSSONG {
            clicks.cancel();
        } else {
            run_remote_clicks(&node, &mut clicks, usb);
        }
        handle_remote_key(&node, ev.code, usb);
        held = None;
        if usb && (ev.code == KEY_VOLUMEUP || ev.code == KEY_VOLUMEDOWN) {
            held = Some(ev.code);
            next_repeat = now_ms().wrapping_add(VOLUME_REPEAT_DELAY_MS);
        }
    }
    drop(fd);
    crate::log_info!("input: {node} is gone ({} remote disconnected)", if usb { "USB" } else { "Bluetooth" });
    release(&node);
}

fn remote_scanner() {
    let mut last_count = event_nodes().len();
    loop {
        let usb_only = !crate::bluetooth::bluetooth::enabled();
        std::thread::sleep(std::time::Duration::from_millis(if usb_only { USB_INPUT_SCAN_MS } else { BT_INPUT_SCAN_MS }));
        let nodes = event_nodes();
        if nodes.len() != last_count {
            crate::log_info!("input: /dev/input changed ({last_count} nodes -> {})", nodes.len());
            last_count = nodes.len();
        }
        for node in nodes {
            let bus = remote_bus(&node, usb_only);
            if bus == 0 || !claim(&node) {
                continue;
            }
            let usb = bus == BUS_USB;
            let n = node.clone();
            if std::thread::Builder::new().name("remote input".into()).spawn(move || remote_thread(n, usb)).is_err() {
                release(&node);
            }
        }
    }
}

fn log_input_devices() {
    if let Ok(t) = std::fs::read_to_string("/proc/bus/input/devices") {
        crate::log_info!("input: registered devices\n{t}");
    }
}

/// The key threads and the remote scanner.
pub fn start() {
    log_input_devices();
    start_builtin();
    start_headset();
    let _ = std::thread::Builder::new().name("remote scan".into()).spawn(remote_scanner);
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
        assert_eq!(min_timeout(-1, Some(5)), 5);
        assert_eq!(min_timeout(3, Some(5)), 3);
        assert_eq!(min_timeout(9, None), 9);
        assert_eq!(left(10, 5), 0);
        assert!(reached(u32::MAX, 2) == false && reached(3, u32::MAX));
    }

    #[test]
    fn ioctl_numbers() {
        #[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
        assert_eq!((linuxio::eviocgid(), linuxio::eviocgbit(EV_KEY, 96)), (0x80084502, 0x80604521));
    }
}
