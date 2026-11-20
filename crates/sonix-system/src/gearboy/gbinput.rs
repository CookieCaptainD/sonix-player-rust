//! `gbinput.c`: the touchscreen as a gamepad while a game runs. LVGL's
//! pointer is one contact; a Game Boy is held with two thumbs. So the evdev
//! node is taken over and the real multitouch protocol read (type A and B).
//! The whole key state is recomputed on every packet, so a finger sliding
//! from the d-pad to A behaves. The R1's driver reports each finger on
//! alternate scans, so there a contact outlives one packet without it.

use crate::device::linuxio::{self, InputEvent, EV_ABS, EV_KEY, EV_SYN};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Mutex;

/// "Open the in-game menu": a zone like the buttons, stripped before the
/// mask reaches the emulator.
pub const KEY_MENU: u16 = 0x8000;
pub const MAX_CONTACTS: usize = 5;
const MAX_ZONES: usize = 16;
const POLL_TIMEOUT_MS: i32 = 100;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_TOUCH: u16 = 0x14a;
const SYN_REPORT: u16 = 0;
const SYN_MT_REPORT: u16 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Zone {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// GB keys, or KEY_MENU.
    pub keys: u16,
}

/// What this needs from modules not ported yet (core/panel.c, main.c).
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// panel_touch_device.
    pub touch_device: Option<fn() -> Option<String>>,
    /// panel_touch_enable: LVGL's indev parked or back.
    pub touch_enable: Option<fn(bool)>,
    /// display_get_rotated: applied by hand, LVGL's calibration is not here.
    pub rotated: Option<fn() -> bool>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { touch_device: None, touch_enable: None, rotated: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

fn touch_enable(on: bool) {
    if let Some(f) = hooks().touch_enable {
        f(on);
    }
}

/// The screen raw touches map onto, and the raw range.
#[derive(Clone, Copy, Debug)]
struct Geometry {
    w: i32,
    h: i32,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    rotated: bool,
}

impl Geometry {
    fn scale(v: i32, lo: i32, hi: i32, size: i32) -> i32 {
        if hi <= lo {
            return 0;
        }
        ((v - lo) as i64 * (size - 1) as i64 / (hi - lo) as i64).clamp(0, (size - 1) as i64) as i32
    }

    fn to_screen(&self, x: i32, y: i32) -> (i32, i32) {
        let x = Self::scale(x, self.min_x, self.max_x, self.w);
        let y = Self::scale(y, self.min_y, self.max_y, self.h);
        if self.rotated {
            (self.w - 1 - x, self.h - 1 - y)
        } else {
            (x, y)
        }
    }
}

static GLASS: Mutex<(i32, i32)> = Mutex::new((480, 720));
static ACTIVE: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);
static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// 480x720 on the R3 Pro II, 480x800 on the R1; zero leaves it.
pub fn set_glass(w: i32, h: i32) {
    let mut g = GLASS.lock().unwrap_or_else(|e| e.into_inner());
    if w > 0 {
        g.0 = w;
    }
    if h > 0 {
        g.1 = h;
    }
}

pub fn active() -> bool {
    ACTIVE.load(SeqCst)
}

#[derive(Clone, Copy, Default)]
struct Contact {
    x: i32,
    y: i32,
    id: i32,
    used: bool,
}

#[derive(Clone, Copy, Default)]
struct Held {
    x: i32,
    y: i32,
    missed: i32,
    used: bool,
}

/// The touch state machine, separate from the fd so it can be tested.
struct Reader {
    zones: Vec<Zone>,
    geo: Geometry,
    hold_missing: bool,
    slots: [Contact; MAX_CONTACTS],
    pending: Vec<Contact>,
    px: i32,
    py: i32,
    pid: i32,
    held: [Held; MAX_CONTACTS],
    cur_slot: usize,
    protocol_a: bool,
    protocol_b: bool,
    btn_down: bool,
    saw_btn: bool,
    last_mask: u16,
}

impl Reader {
    fn new(zones: Vec<Zone>, geo: Geometry, hold_missing: bool) -> Reader {
        Reader {
            zones,
            geo,
            hold_missing,
            slots: [Contact::default(); MAX_CONTACTS],
            pending: Vec::new(),
            px: -1,
            py: -1,
            pid: -1,
            held: [Held::default(); MAX_CONTACTS],
            cur_slot: 0,
            protocol_a: false,
            protocol_b: false,
            btn_down: true,
            saw_btn: false,
            last_mask: 0,
        }
    }

    fn keys_at(&self, x: i32, y: i32) -> u16 {
        let (x, y) = self.geo.to_screen(x, y);
        self.zones.iter().find(|z| x >= z.x && x < z.x + z.w && y >= z.y && y < z.y + z.h).map_or(0, |z| z.keys)
    }

    /// cst8xx: a contact kept by id until missing from two packets.
    fn held_mask(&mut self) -> u16 {
        let mut mask = 0;
        for h in self.held.iter_mut() {
            h.missed += 1;
        }
        for c in self.pending.clone() {
            if c.id < 0 || c.id as usize >= MAX_CONTACTS {
                mask |= self.keys_at(c.x, c.y);
                continue;
            }
            self.held[c.id as usize] = Held { x: c.x, y: c.y, missed: 0, used: true };
        }
        for i in 0..MAX_CONTACTS {
            if self.held[i].used && self.held[i].missed > 1 {
                self.held[i].used = false;
            }
            if self.held[i].used {
                mask |= self.keys_at(self.held[i].x, self.held[i].y);
            }
        }
        mask
    }

    /// One event; Some((buttons, menu_pressed)) at the end of a packet that
    /// says something.
    fn event(&mut self, e: &InputEvent) -> Option<(u16, bool)> {
        match (e.type_, e.code) {
            (EV_ABS, ABS_MT_SLOT) => {
                self.protocol_b = true;
                self.cur_slot = if (0..MAX_CONTACTS as i32).contains(&e.value) { e.value as usize } else { 0 };
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                if self.protocol_b {
                    self.slots[self.cur_slot].used = e.value >= 0;
                } else {
                    self.pid = e.value;
                }
            }
            (EV_ABS, ABS_MT_POSITION_X) => {
                if self.protocol_b {
                    self.slots[self.cur_slot].x = e.value;
                    self.slots[self.cur_slot].used = true;
                } else {
                    self.px = e.value;
                }
            }
            (EV_ABS, ABS_MT_POSITION_Y) => {
                if self.protocol_b {
                    self.slots[self.cur_slot].y = e.value;
                    self.slots[self.cur_slot].used = true;
                } else {
                    self.py = e.value;
                }
            }
            (EV_KEY, BTN_TOUCH) => {
                self.saw_btn = true;
                self.btn_down = e.value != 0;
            }
            (EV_SYN, SYN_MT_REPORT) => {
                self.protocol_a = true;
                if self.px >= 0 && self.py >= 0 && self.pending.len() < MAX_CONTACTS {
                    self.pending.push(Contact { x: self.px, y: self.py, id: self.pid, used: true });
                }
                self.px = -1;
                self.py = -1;
                self.pid = -1;
            }
            (EV_SYN, SYN_REPORT) => {
                let mut mask = 0;
                if self.protocol_b {
                    for s in self.slots.iter().filter(|s| s.used) {
                        mask |= self.keys_at(s.x, s.y);
                    }
                } else if self.protocol_a {
                    // Zero contacts: the glass is clear (gt9xx's bare SYN_REPORT).
                    if self.hold_missing {
                        mask = self.held_mask();
                    } else {
                        for c in &self.pending {
                            mask |= self.keys_at(c.x, c.y);
                        }
                    }
                } else {
                    return None; // the protocol is still unknown
                }
                // The driver's own word outranks any reconstruction.
                if self.saw_btn && !self.btn_down {
                    mask = 0;
                    self.held = [Held::default(); MAX_CONTACTS];
                }
                let menu = mask & KEY_MENU != 0 && self.last_mask & KEY_MENU == 0;
                self.last_mask = mask;
                self.pending.clear();
                self.px = -1;
                self.py = -1;
                self.pid = -1;
                return Some((mask & !KEY_MENU, menu));
            }
            _ => {}
        }
        None
    }
}

fn abs_range(fd: i32, axis: u16) -> Option<(i32, i32)> {
    let mut info = [0i32; 6]; // value, minimum, maximum, fuzz, flat, resolution
    (linuxio::ioctl_ptr(fd, linuxio::eviocgabs(axis), info.as_mut_ptr()) == 0 && info[2] > info[1]).then_some((info[1], info[2]))
}

fn reader_thread(fd: OwnedFd, mut r: Reader, on_menu: Option<fn()>) {
    let raw = fd.as_raw_fd();
    let size = std::mem::size_of::<InputEvent>();
    let mut evs = vec![InputEvent::default(); 64];
    while !STOP.load(SeqCst) {
        let mut p = libc::pollfd { fd: raw, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, POLL_TIMEOUT_MS) } <= 0 {
            continue;
        }
        let got = unsafe { libc::read(raw, evs.as_mut_ptr().cast(), evs.len() * size) };
        if got < size as isize {
            let e = std::io::Error::last_os_error().raw_os_error();
            if got < 0 && matches!(e, Some(libc::EINTR) | Some(libc::EAGAIN)) {
                continue;
            }
            break; // the node went away
        }
        for e in &evs[..got as usize / size] {
            if let Some((mask, menu)) = r.event(e) {
                if menu {
                    if let Some(f) = on_menu {
                        f();
                    }
                }
                super::set_keys(mask);
            }
        }
    }
    drop(fd);
    super::set_keys(0);
    ACTIVE.store(false, SeqCst);
}

/// Takes the screen; `on_menu` runs on the reader thread. False when the
/// node does not open (play then has no controls).
pub fn start(zones: &[Zone], on_menu: Option<fn()>) -> bool {
    if active() {
        return true;
    }
    if let Some(t) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = t.join();
    }
    let h = hooks();
    let Some(node) = h.touch_device.and_then(|f| f()) else {
        crate::log_err!("gbinput: no touch node to take");
        return false;
    };
    let Ok(c) = std::ffi::CString::new(node.clone()) else { return false };
    let raw = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if raw < 0 {
        crate::log_err!("gbinput: {node} does not open: {}", std::io::Error::last_os_error());
        return false;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (w, hgt) = *GLASS.lock().unwrap_or_else(|e| e.into_inner());
    // Neither driver declares ABS_X/ABS_Y: pixels then.
    let (min_x, max_x) = abs_range(raw, ABS_X).unwrap_or((0, w - 1));
    let (min_y, max_y) = abs_range(raw, ABS_Y).unwrap_or((0, hgt - 1));
    crate::log_info!("gbinput: glass {w}x{hgt}, raw x {min_x}..{max_x}, raw y {min_y}..{max_y}");
    let geo = Geometry { w, h: hgt, min_x, max_x, min_y, max_y, rotated: h.rotated.is_some_and(|f| f()) };
    let name = linuxio::input_name(raw);
    let hold_missing = name == "hyn_ts";
    crate::log_info!("gbinput: touch device \"{name}\"{}", if hold_missing { ", contacts held across one packet" } else { "" });
    let reader = Reader::new(zones.iter().take(MAX_ZONES).copied().collect(), geo, hold_missing);
    // LVGL lets go first, or the first touch also presses what is under it.
    touch_enable(false);
    STOP.store(false, SeqCst);
    ACTIVE.store(true, SeqCst);
    match std::thread::Builder::new().name("gbinput".into()).spawn(move || reader_thread(fd, reader, on_menu)) {
        Ok(t) => {
            *THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
            true
        }
        Err(_) => {
            crate::log_err!("gbinput: the thread does not start");
            touch_enable(true);
            ACTIVE.store(false, SeqCst);
            false
        }
    }
}

/// Hands the screen back; the buttons cleared.
pub fn stop() {
    if let Some(t) = THREAD.lock().unwrap_or_else(|e| e.into_inner()).take() {
        STOP.store(true, SeqCst);
        let _ = t.join();
    }
    ACTIVE.store(false, SeqCst);
    super::set_keys(0);
    touch_enable(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(type_: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { type_, code, value, ..Default::default() }
    }

    fn reader(hold: bool) -> Reader {
        let zones = vec![Zone { x: 0, y: 0, w: 100, h: 100, keys: 0x01 }, Zone { x: 200, y: 0, w: 100, h: 100, keys: 0x10 }, Zone { x: 0, y: 200, w: 50, h: 50, keys: KEY_MENU }];
        Reader::new(zones, Geometry { w: 480, h: 720, min_x: 0, max_x: 479, min_y: 0, max_y: 719, rotated: false }, hold)
    }

    fn contact(r: &mut Reader, x: i32, y: i32, id: i32) {
        r.event(&ev(EV_ABS, ABS_MT_TRACKING_ID, id));
        r.event(&ev(EV_ABS, ABS_MT_POSITION_X, x));
        r.event(&ev(EV_ABS, ABS_MT_POSITION_Y, y));
        r.event(&ev(EV_SYN, SYN_MT_REPORT, 0));
    }

    #[test]
    fn type_a_two_thumbs_and_menu() {
        let mut r = reader(false);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)), None); // protocol unknown
        contact(&mut r, 10, 10, -1);
        contact(&mut r, 210, 10, -1);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)), Some((0x11, false)));
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)), Some((0, false))); // clear
        contact(&mut r, 10, 210, -1);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)), Some((0, true)));
        contact(&mut r, 10, 210, -1);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)), Some((0, false))); // edge only
    }

    #[test]
    fn hyn_contacts_outlive_one_packet() {
        let mut r = reader(true);
        contact(&mut r, 10, 10, 0);
        contact(&mut r, 210, 10, 1);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0x11);
        contact(&mut r, 10, 10, 0);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0x11);
        contact(&mut r, 10, 10, 0);
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0x01);
        r.event(&ev(EV_KEY, BTN_TOUCH, 0));
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0);
    }

    #[test]
    fn type_b_slots_and_rotation() {
        let mut r = reader(false);
        r.geo.rotated = true;
        r.event(&ev(EV_ABS, ABS_MT_SLOT, 0));
        r.event(&ev(EV_ABS, ABS_MT_POSITION_X, 479 - 10));
        r.event(&ev(EV_ABS, ABS_MT_POSITION_Y, 719 - 10));
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0x01);
        r.event(&ev(EV_ABS, ABS_MT_TRACKING_ID, -1));
        assert_eq!(r.event(&ev(EV_SYN, SYN_REPORT, 0)).unwrap().0, 0);
    }
}
