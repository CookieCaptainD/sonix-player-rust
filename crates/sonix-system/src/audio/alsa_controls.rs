//! `src/system/audio/alsa-controls.c`: the mixer controls of the R3 Pro II's
//! and the R1's sound card -- the output route, the DAC's attenuation in the
//! stock gain tables, filter, DRE, NOS, DoP and its gain compensation, line
//! out, the four volume profiles and the volume limit.
//!
//! What lives elsewhere arrives through hooks the other ports register: the
//! board model (sysinfo), whether audio is stopped (audio), and who must hear
//! of a new volume index (usbaudio, Bluetooth AVRCP). Listeners are called
//! after this module's lock is released, so they may call back in.

use super::swvolume;
use crate::core::config;
use crate::core::utils::file_matches;
use std::cell::Cell;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub const JACK_NONE: i32 = 0;
pub const JACK_HEADSET: i32 = 1; // 3.5 mm
pub const JACK_BALANCED: i32 = 2; // 4.4 mm
pub const VOLUME_MUTE_DB100: i64 = -9_999_999;
pub const DSD_GAIN_MAX_DB: i32 = 6;
pub const VOLUME_LIMIT_MIN: i32 = 10;

/// The stock LO_VOLUME_INDEX: index 100 of the gain table in force.
const LINEOUT_VOLUME_INDEX: i32 = 100;

/// Every output keeps its own level: 4.4 mm, 3.5 mm and USB-C are as
/// different from each other as any is from Bluetooth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeOutput {
    Phones = 0, // 3.5 mm, and an unplugged player
    Balanced,   // 4.4 mm
    Usb,        // a DAC or headset on the Type-C port
    Bluetooth,
}

const OUTPUTS: usize = 4;
const ALL_OUTPUTS: [VolumeOutput; OUTPUTS] =
    [VolumeOutput::Phones, VolumeOutput::Balanced, VolumeOutput::Usb, VolumeOutput::Bluetooth];
/// The first and last are the historical key names, so a player updating from
/// two profiles finds its levels where it left them.
const PROFILE_KEYS: [(&str, &str); OUTPUTS] =
    [("player", "volume"), ("player", "volume_balanced"), ("player", "volume_usb"), ("wireless", "bt_volume")];
const PROFILE_NAMES: [&str; OUTPUTS] = ["3.5 mm", "4.4 mm", "usb-c", "bluetooth"];
/// Bluetooth is not limited: the headphones keep a volume of their own.
const LIMIT_KEYS: [Option<&str>; OUTPUTS] =
    [Some("volume_limit_phones"), Some("volume_limit_balanced"), Some("volume_limit_usb"), None];

// The stock firmware's own volume tables (CS43198 attenuation, 0 loudest, 255
// mute), indexed by the UI volume. The gain switch picks one: low gain MDB
// (index 100 -> 12), high gain HDB (-> 0). Each steps 0.5 dB per index from 100
// to 45, 1 dB to 10, then 2 and 5; MDB sits exactly 6.0 dB under HDB.
const HIBY_HW_MDB: [i64; 101] = [
    255, 188, 178, 168, 158, 154, 150, 146, 142, 138, 136, 134, 132, 130, 128, 126, 124, 122, 120, 118, 116, 114, 112, 110,
    108, 106, 104, 102, 100, 98, 96, 94, 92, 90, 88, 86, 84, 82, 80, 78, 76, 74, 72, 70, 68, 67, 66, 65, 64, 63, 62, 61,
    60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42, 41, 40, 39, 38, 37, 36, 35, 34, 33, 32,
    31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12,
];
const HIBY_HW_HDB: [i64; 101] = [
    255, 176, 166, 156, 146, 142, 138, 134, 130, 126, 124, 122, 120, 118, 116, 114, 112, 110, 108, 106, 104, 102, 100, 98,
    96, 94, 92, 90, 88, 86, 84, 82, 80, 78, 76, 74, 72, 70, 68, 66, 64, 62, 60, 58, 56, 55, 54, 53, 52, 51, 50, 49, 48,
    47, 46, 45, 44, 43, 42, 41, 40, 39, 38, 37, 36, 35, 34, 33, 32, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19,
    18, 17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
];

/// The stock "DSDGain", added to the raw attenuation and clamped at 0: a DSD
/// track comes out LOUDER than PCM at the same index, as on the stock
/// firmware. 0 to +6 dB, a DAC register, never a multiply (DoP's markers).
const HIBY_DSD_GAIN_RAW: [i64; 7] = [0, -2, -4, -6, -8, -10, -12];

// The USB-C port's role (typec sysfs: the current one in brackets), and two
// fallbacks for firmware that publishes a switch node instead.
const USBC_DATA_ROLE: &str = "/sys/class/typec/port0/data_role";
const USBC_SWITCH: &str = "/sys/class/switch/otg0/state";
const USBC_OTG_ID: &str = "/sys/devices/platform/jz-dwc2/dwc2/otg_id";
/// The R1 codec's register node: names the board when sysinfo does not.
const CS43131_REG_NODE: &str = "/sys/bus/i2c/devices/3-0030/write_reg_val";
const HEADSET_SWITCH: &str = "/sys/class/switch/headset/state";
const BALANCE_SWITCH: &str = "/sys/class/switch/balance/state";

/// The hooks the other ports register.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// sysinfo's answer to "is this the R1's CS43131 board", when it has one.
    pub board_is_cs43131: Option<fn() -> Option<bool>>,
    /// Whether the player is stopped (audio_get_status() == STOPPED).
    pub audio_stopped: Option<fn() -> bool>,
    /// usbaudio_apply_volume: the level on a USB-C device.
    pub usb_volume: Option<fn(i32)>,
    /// bluetooth_notify_volume: the level as AVRCP absolute volume.
    pub bluetooth_volume: Option<fn(i32)>,
}

struct State {
    hooks: Hooks,
    cs43131: Option<bool>,
    current_volume: i64,
    current_percent: i32,
    current_output: i64,          // last "Output Port Switch" written, -1 none
    current_balance_lineout: i64, // last "Balance Lineout En", -1 none
    current_filter: i32,
    current_dre: i32,
    current_nos: i32,
    current_dop: i32,
    dsd_gain_index: i32,
    high_gain: bool,
    lineout_on: bool,
    lineout_saved_percent: i32,
    lineout_jack: i32,
    suspend_muted: bool,
    usbc_said: i32,
    profile_out: VolumeOutput,
    level: [i32; OUTPUTS], // -1: never set
    profile_dirty: bool,
    limit_loaded: bool,
    limit_on: bool,
    limit_level: [i32; OUTPUTS],
    /// Temporary, in-memory overrides granted after explicit user confirmation.
    /// Never persisted: a restart or output/limit change falls back to the limit.
    limit_override: [bool; OUTPUTS],
    /// The volume index to announce to the listeners once the lock is gone.
    notify: Option<i32>,
}

static STATE: Mutex<State> = Mutex::new(State {
    hooks: Hooks { board_is_cs43131: None, audio_stopped: None, usb_volume: None, bluetooth_volume: None },
    cs43131: None,
    current_volume: 0,
    current_percent: 50,
    current_output: -1,
    current_balance_lineout: -1,
    current_filter: -1,
    current_dre: -1,
    current_nos: -1,
    current_dop: -1,
    dsd_gain_index: 0,
    high_gain: false,
    lineout_on: false,
    lineout_saved_percent: -1,
    lineout_jack: JACK_NONE,
    suspend_muted: false,
    usbc_said: 0,
    profile_out: VolumeOutput::Phones,
    level: [-1; OUTPUTS],
    profile_dirty: false,
    limit_loaded: false,
    limit_on: false,
    limit_level: [100; OUTPUTS],
    limit_override: [false; OUTPUTS],
    notify: None,
});

pub fn set_hooks(h: Hooks) {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).hooks = h;
}

/// The hooks as registered, for a port that adds its own to them.
pub fn hooks() -> Hooks {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).hooks
}

/// Runs `f` on the state, then tells the listeners of a new volume index
/// with the lock released.
fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let (r, notify, hooks) = {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let r = f(&mut s);
        (r, s.notify.take(), s.hooks)
    };
    if let Some(p) = notify {
        // The USB-C device's own control, the samples for one without (swvolume
        // decides which), and the headphones over AVRCP.
        if let Some(u) = hooks.usb_volume {
            u(p);
        }
        swvolume::set_index(p);
        if let Some(b) = hooks.bluetooth_volume {
            b(p);
        }
    }
    r
}

// ---------------------------------------------------------------------------
// The route re-init after mem: the card closed to everything but the thread
// rewriting the route (its write powers the HBC3000 up, a few hundred ms).
// ---------------------------------------------------------------------------

static REINIT: Mutex<bool> = Mutex::new(false);
static REINIT_DONE: Condvar = Condvar::new();
thread_local!(static REINIT_THREAD: Cell<bool> = const { Cell::new(false) });

fn reinit() -> MutexGuard<'static, bool> {
    REINIT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Idempotent.
pub fn output_reinit_begin() {
    *reinit() = true;
}
pub fn output_reinit_end() {
    *reinit() = false;
    REINIT_DONE.notify_all();
}
pub fn output_reinit_enter_thread() {
    REINIT_THREAD.with(|t| t.set(true));
}
pub fn output_reinit_leave_thread() {
    REINIT_THREAD.with(|t| t.set(false));
}

/// Waits while the re-init holds the card (not on the re-init thread itself).
pub fn wait_output_reinit() {
    if REINIT_THREAD.with(|t| t.get()) {
        return;
    }
    let mut g = reinit();
    while *g {
        g = REINIT_DONE.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

// ---------------------------------------------------------------------------
// The mixer
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod mixer {
    use sonix_ffi::alsa::*;
    use std::ffi::{CStr, CString};

    /// A control by name on hw:0, integer value 0; the ALSA error otherwise.
    pub fn set(name: &str, value: i64) -> i32 {
        let Ok(cname) = CString::new(name) else { return -22 };
        unsafe {
            let mut ctl = std::ptr::null_mut();
            let err = snd_ctl_open(&mut ctl, c"hw:0".as_ptr(), 0);
            if err < 0 {
                return err;
            }
            let (mut id, mut elem) = (std::ptr::null_mut(), std::ptr::null_mut());
            snd_ctl_elem_id_malloc(&mut id);
            snd_ctl_elem_value_malloc(&mut elem);
            snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_MIXER);
            snd_ctl_elem_id_set_name(id, cname.as_ptr());
            snd_ctl_elem_value_set_id(elem, id);
            snd_ctl_elem_value_set_integer(elem, 0, value as _);
            let err = snd_ctl_elem_write(ctl, elem);
            snd_ctl_elem_value_free(elem);
            snd_ctl_elem_id_free(id);
            snd_ctl_close(ctl);
            err
        }
    }

    /// Every control of hw:0 with the range and value of the integer ones.
    pub fn list() -> String {
        unsafe {
            let mut ctl = std::ptr::null_mut();
            if snd_ctl_open(&mut ctl, c"hw:0".as_ptr(), 0) < 0 {
                return "  (no hw:0 card)\n".into();
            }
            let mut list = std::ptr::null_mut();
            snd_ctl_elem_list_malloc(&mut list);
            let mut out = String::new();
            if snd_ctl_elem_list(ctl, list) < 0 {
                out = "  (list not readable)\n".into();
            } else {
                let count = snd_ctl_elem_list_get_count(list);
                if snd_ctl_elem_list_alloc_space(list, count) < 0 || snd_ctl_elem_list(ctl, list) < 0 {
                    out = format!("  ({count} controls, space could not be allocated)\n");
                } else {
                    let (mut id, mut info, mut value) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
                    snd_ctl_elem_id_malloc(&mut id);
                    snd_ctl_elem_info_malloc(&mut info);
                    snd_ctl_elem_value_malloc(&mut value);
                    for i in 0..count {
                        snd_ctl_elem_list_get_id(list, i, id);
                        snd_ctl_elem_info_set_id(info, id);
                        if snd_ctl_elem_info(ctl, info) < 0 {
                            continue;
                        }
                        snd_ctl_elem_value_set_id(value, id);
                        let name = CStr::from_ptr(snd_ctl_elem_info_get_name(info)).to_string_lossy();
                        if snd_ctl_elem_info_get_type(info) == SND_CTL_ELEM_TYPE_INTEGER {
                            let now =
                                if snd_ctl_elem_read(ctl, value) < 0 { -1 } else { snd_ctl_elem_value_get_integer(value, 0) as i64 };
                            out += &format!(
                                "  {name} = {now} ({}..{})\n",
                                snd_ctl_elem_info_get_min(info),
                                snd_ctl_elem_info_get_max(info)
                            );
                        } else {
                            out += &format!("  {name}\n");
                        }
                    }
                    snd_ctl_elem_value_free(value);
                    snd_ctl_elem_info_free(info);
                    snd_ctl_elem_id_free(id);
                    snd_ctl_elem_list_free_space(list);
                    if out.is_empty() {
                        out = "  (no controls)\n".into();
                    }
                }
            }
            snd_ctl_elem_list_free(list);
            snd_ctl_close(ctl);
            out
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod mixer {
    pub fn set(_: &str, _: i64) -> i32 {
        -19 // ENODEV: no ALSA here
    }
    pub fn list() -> String {
        "  (no hw:0 card)\n".into()
    }
}

/// Writes a mixer control on hw:0, after any route re-init.
pub fn set_control(name: &str, value: i64) -> i32 {
    wait_output_reinit();
    mixer::set(name, value)
}

/// Every mixer control the card has, for the diagnostic page (the maximum of
/// "Output Port Switch" says which routes exist).
pub fn list_controls() -> String {
    mixer::list()
}

// ---------------------------------------------------------------------------
// The board and the port
// ---------------------------------------------------------------------------

fn file_contains(path: &str, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| t.lines().next().is_some_and(|l| l.contains(needle)))
}

/// Whether the Type-C port has gone to host (a peripheral on it). For the
/// diagnostic page; USB audio arrives as a card of its own.
pub fn usbc_port_attached() -> bool {
    // The id pin reads the other way round: grounded is a device on the port.
    let found = if file_contains(USBC_DATA_ROLE, "[host]") {
        Some((3, USBC_DATA_ROLE))
    } else if file_matches(USBC_SWITCH, "1") {
        Some((1, USBC_SWITCH))
    } else if file_matches(USBC_OTG_ID, "0") {
        Some((2, USBC_OTG_ID))
    } else {
        None
    };
    with(|s| match found {
        Some((code, path)) => {
            if s.usbc_said != code {
                s.usbc_said = code;
                crate::log_err!("alsa: usb-c port occupied ({path})");
            }
            true
        }
        None => {
            s.usbc_said = 0;
            false
        }
    })
}

/// The R1's board: one CS43131, a 3.5 mm socket and USB-C. Its machine
/// driver powers the codec up on routes 2 and 3 and down on any other, so the
/// route is always 2; its codec has "Digital Filter" and "NOS_EN", no DRE_EN.
fn is_cs43131(s: &mut State) -> bool {
    if s.cs43131.is_none() {
        let from_model = s.hooks.board_is_cs43131.and_then(|q| q());
        s.cs43131 = Some(from_model.unwrap_or_else(|| std::path::Path::new(CS43131_REG_NODE).exists()));
    }
    s.cs43131 == Some(true)
}

pub fn board_is_cs43131() -> bool {
    with(is_cs43131)
}

/// Which jack is occupied; balanced wins when both report plugged.
pub fn headphone_jack_state() -> i32 {
    if file_matches(BALANCE_SWITCH, "1") {
        JACK_BALANCED
    } else if file_matches(HEADSET_SWITCH, "1") {
        JACK_HEADSET
    } else {
        JACK_NONE
    }
}

/// The "Output Port Switch" value for what is plugged in now. Line out rides
/// the jack: the balanced hole keeps 3 (told apart by the flag), the 3.5 mm
/// one moves from 2 to 1.
fn detect(s: &mut State) -> i64 {
    if is_cs43131(s) {
        return 2; // one socket; route 1 would power the DAC down
    }
    let balanced = file_matches(BALANCE_SWITCH, "1");
    match (s.lineout_on, balanced) {
        (true, true) => 3,
        (true, false) => 1,
        (false, true) => 3,
        (false, false) => 2, // the 3.5 mm route, plugged or not
    }
}

pub fn detect_output() -> i64 {
    with(detect)
}

/// The route on the OTHER socket, parked before a suspend: 1 and 2 are the
/// two faces of the 3.5 mm one, and the driver runs nothing between them.
pub fn output_reinit_partner(route: i64) -> i64 {
    if route == 3 {
        2
    } else {
        3
    }
}

/// Route and balanced line-out flag as one number: on the 4.4 mm jack
/// headphone and line out are both route 3.
pub fn output_key() -> i64 {
    with(|s| {
        let d = detect(s);
        d * 2 + (s.lineout_on && d == 3) as i64
    })
}

/// Forces a real transition: the driver skips the whole reconfiguration when
/// the route equals the one it holds, which on 4.4 mm leaves the balanced amp
/// muted. A different route from the same socket first (3 is not a free
/// stand-in for a single-ended plug). PCM closed only: a route write on a live
/// stream stalls the DMA.
fn write_output_route(route: i64) -> i32 {
    let other = if route == 3 { 2 } else if route == 2 { 1 } else { 2 };
    set_control("Output Port Switch", other);
    std::thread::sleep(Duration::from_millis(30)); // the driver mutes first
    set_control("Output Port Switch", route)
}

/// Sets the route from what is plugged in, only when it changed: poking it
/// while the previous track streams stalls the DMA for seconds.
pub fn auto_set_output() {
    wait_output_reinit();
    with(|s| {
        if is_cs43131(s) {
            let route = detect(s);
            if route != s.current_output && set_control("Output Port Switch", route) >= 0 {
                s.current_output = route;
                crate::log_info!("set output to {route}");
            }
            return;
        }
        // One picture of the world: the jack can be pulled between two reads.
        let output = detect(s);
        let flag = (s.lineout_on && output == 3) as i64;
        let mut flag_changed = flag != s.current_balance_lineout;
        // The flag first and always: the driver reads it while applying the route.
        if flag_changed {
            if set_control("Balance Lineout En", flag) < 0 {
                flag_changed = false; // the cache never claims a write that failed
            } else {
                s.current_balance_lineout = flag;
            }
        }
        if output == s.current_output && !flag_changed {
            return;
        }
        if output == s.current_output {
            // Same route, new flag: not redundant -- it runs the HBC3000
            // reconfiguration for the flag.
            set_control("Output Port Switch", output);
            crate::log_info!("set output to {output} (balanced line out {flag})");
            return;
        }
        if write_output_route(output) >= 0 {
            s.current_output = output;
        }
        crate::log_info!("set output to {output}");
    })
}

/// Realigns the route cache after "Output Port Switch" was written by hand
/// (the route parked before mem).
pub fn note_output(value: i64) {
    with(|s| s.current_output = value);
}

/// After a suspend: the flag and the route written once each, whatever the
/// cache holds (the driver holds route 0, or the parked one).
pub fn rewrite_output() {
    wait_output_reinit();
    with(|s| {
        let output = detect(s);
        let flag = (s.lineout_on && output == 3) as i64;
        s.current_balance_lineout = -1;
        if set_control("Balance Lineout En", flag) >= 0 {
            s.current_balance_lineout = flag;
        }
        s.current_output = -1;
        if set_control("Output Port Switch", output) >= 0 {
            s.current_output = output;
        }
        crate::log_info!("set output to {output} after suspend (balanced line out {flag})");
    })
}

// ---------------------------------------------------------------------------
// DAC settings, each written only when it changes
// ---------------------------------------------------------------------------

/// The four interpolation filters, "Digital Filter" 0..3: fast/slow roll-off,
/// low latency / phase compensated.
pub fn set_dac_filter(filter: i32) {
    if !(0..=3).contains(&filter) {
        return;
    }
    with(|s| {
        if filter != s.current_filter {
            s.current_filter = filter;
            set_control("Digital Filter", filter as i64);
            crate::log_info!("set dac filter to {filter}");
        }
    })
}

pub fn dac_filter() -> i32 {
    with(|s| s.current_filter.max(0))
}

/// Dynamic Range Enhancement ("DRE_EN"); does not exist on the CS43131 board.
pub fn set_dac_dre(enabled: bool) {
    with(|s| {
        let cs = is_cs43131(s);
        let v = (enabled && !cs) as i32;
        if v == s.current_dre {
            return;
        }
        s.current_dre = v;
        if !cs {
            set_control("DRE_EN", v as i64);
            crate::log_info!("set dac DRE to {v}");
        }
    })
}

/// On by default, as the stock player has it.
pub fn dac_dre() -> bool {
    with(|s| !is_cs43131(s) && (s.current_dre < 0 || s.current_dre == 1))
}

/// Non-oversampling ("NOS_EN"), off by default.
pub fn set_dac_nos(enabled: bool) {
    with(|s| {
        let v = enabled as i32;
        if v != s.current_nos {
            s.current_nos = v;
            set_control("NOS_EN", v as i64);
            crate::log_info!("set dac NOS to {v}");
        }
    })
}

pub fn dac_nos() -> bool {
    with(|s| s.current_nos == 1)
}

fn percent_to_raw(s: &State, percent: i32) -> i64 {
    let p = percent.clamp(0, 100) as usize;
    if s.high_gain {
        HIBY_HW_HDB[p]
    } else {
        HIBY_HW_MDB[p]
    }
}

/// The level the jacks play at for an index, in hundredths of a dB (one raw
/// step is 0.5 dB), with the gain in force; MUTE at 0.
pub fn volume_gain_db100(percent: i32) -> i64 {
    if percent <= 0 {
        return VOLUME_MUTE_DB100;
    }
    with(|s| -percent_to_raw(s, percent) * 50)
}

/// The attenuation written to the DAC: the curve's value, plus the DSD
/// offset while a DoP stream is open (255 stays an explicit mute).
fn with_dsd_gain(s: &State, raw: i64) -> i64 {
    if s.current_dop != 1 || s.dsd_gain_index <= 0 || raw >= 255 {
        return raw;
    }
    (raw + HIBY_DSD_GAIN_RAW[s.dsd_gain_index.min(6) as usize]).clamp(0, 255)
}

/// The two channel controls from the index in force.
fn write_dac_attenuation(s: &mut State) {
    s.current_volume = with_dsd_gain(s, percent_to_raw(s, s.current_percent));
    set_control("Right Playback Volume", s.current_volume);
    set_control("Left Playback Volume", s.current_volume);
}

/// DoP ("DOP_EN", the sound card's): on before a DSD stream opens, off the
/// moment it ends -- left on, the next PCM track is white noise. The level is
/// rewritten on both edges when a DSD boost is set.
pub fn set_dac_dop(enabled: bool) {
    with(|s| {
        let v = enabled as i32;
        if v == s.current_dop {
            return;
        }
        s.current_dop = v;
        set_control("DOP_EN", v as i64);
        crate::log_info!("set dac DoP to {v}");
        if s.dsd_gain_index > 0 {
            write_dac_attenuation(s);
        }
    })
}

pub fn dac_dop() -> bool {
    with(|s| s.current_dop == 1)
}

pub fn dsd_gain_index() -> i32 {
    with(|s| s.dsd_gain_index)
}

/// DSD gain compensation, 0..6 dB.
pub fn set_dsd_gain_index(index: i32) {
    with(|s| {
        let i = index.clamp(0, 6);
        if i == s.dsd_gain_index {
            return;
        }
        s.dsd_gain_index = i;
        if i > 0 {
            crate::log_err!("dsd gain: +{i} dB (raw offset {})", HIBY_DSD_GAIN_RAW[i as usize]);
        } else {
            crate::log_err!("dsd gain: off");
        }
        // Only while a DSD track is open; otherwise set_dac_dop picks it up.
        if s.current_dop == 1 {
            write_dac_attenuation(s);
        }
    })
}

/// The DAC silenced before a suspend (R3 Pro II): parking the route mutes the
/// port, but the DAC was still live as its supply went.
pub fn suspend_mute() {
    with(|s| {
        if is_cs43131(s) || s.suspend_muted {
            return;
        }
        if cfg!(target_arch = "mips") {
            set_control("Right Playback Volume", 255);
            set_control("Left Playback Volume", 255);
            std::thread::sleep(Duration::from_millis(30)); // the codec's ramp
        }
        s.suspend_muted = true;
        crate::log_err!("alsa: DAC muted for suspend");
    })
}

pub fn suspend_restore() {
    with(|s| {
        if !std::mem::take(&mut s.suspend_muted) {
            return;
        }
        if cfg!(target_arch = "mips") {
            write_dac_attenuation(s);
            std::thread::sleep(Duration::from_millis(30));
        }
        crate::log_err!("alsa: DAC level restored after suspend");
    })
}

/// Raw attenuation 0..255 on both channels.
pub fn set_volume(raw: i64) {
    with(|s| {
        s.current_volume = raw;
        set_control("Right Playback Volume", raw);
        set_control("Left Playback Volume", raw);
        crate::log_info!("set volume to raw {raw}");
    })
}

pub fn volume() -> i64 {
    with(|s| s.current_volume)
}

/// A raw attenuation step, clamped to the register.
pub fn change_volume(amount: i64) {
    let raw = with(|s| (s.current_volume + amount).clamp(0, 255));
    set_volume(raw);
}

// ---------------------------------------------------------------------------
// The level: profiles, limit, line out, gain
// ---------------------------------------------------------------------------

/// The index on the hardware, without touching the profiles: the stock
/// player's "apply the volume index" (a position on the gain table, not a
/// number written into the DAC). The listeners hear of it after the lock.
fn apply_volume_hw(s: &mut State, percent: i32) {
    s.current_percent = percent;
    write_dac_attenuation(s);
    s.notify = Some(percent);
    let db = s.current_volume as f64 * 0.5;
    if s.current_dop == 1 && s.dsd_gain_index > 0 {
        crate::log_err!("set volume to {percent}% (raw {}, -{db:.1} dB, dsd +{} dB)", s.current_volume, s.dsd_gain_index);
    } else {
        crate::log_info!("set volume to {percent}% (raw {}, -{db:.1} dB)", s.current_volume);
    }
}

/// Read on first use: the first level is applied after the config is loaded.
fn limit_load(s: &mut State) {
    if s.limit_loaded {
        return;
    }
    s.limit_loaded = true;
    let c = config::main();
    s.limit_on = c.get_int("audio", "volume_limit", 0) != 0;
    for (i, k) in LIMIT_KEYS.iter().enumerate() {
        if let Some(k) = k {
            s.limit_level[i] = (c.get_int("audio", k, 100) as i32).clamp(VOLUME_LIMIT_MIN, 100);
        }
    }
}

/// The configured ceiling for `out` (100 with the limit off or for Bluetooth),
/// ignoring any temporary user override.
fn configured_ceiling(s: &mut State, out: VolumeOutput) -> i32 {
    limit_load(s);
    if !s.limit_on || LIMIT_KEYS[out as usize].is_none() {
        100
    } else {
        s.limit_level[out as usize]
    }
}

/// The configured ceiling, ignoring any temporary user override.
pub fn volume_limit_configured_ceiling(out: VolumeOutput) -> i32 {
    with(|s| configured_ceiling(s, out))
}

/// After an explicit confirmation, allow the output above its configured
/// limit until the override is cleared (output/limit change, or reboot).
pub fn set_volume_limit_override_above(out: VolumeOutput, allow: bool) {
    with(|s| s.limit_override[out as usize] = allow);
}

pub fn volume_limit_override_active(out: VolumeOutput) -> bool {
    with(|s| s.limit_override[out as usize])
}

/// The ceiling in force for `out` now: the configured limit, unless the user
/// explicitly confirmed going above it for this output (session override).
fn ceiling(s: &mut State, out: VolumeOutput) -> i32 {
    let c = configured_ceiling(s, out);
    if s.limit_on && c < 100 && s.limit_override[out as usize] {
        100
    } else {
        c
    }
}

/// The remembered level of `out` under its ceiling, and the hardware with it
/// when that output plays (in line out, the level underneath comes down).
fn limit_enforce(s: &mut State, out: VolumeOutput) {
    let c = ceiling(s, out);
    if s.level[out as usize] > c {
        s.level[out as usize] = c;
        s.profile_dirty = true;
    }
    if out != s.profile_out {
        return;
    }
    if s.lineout_on {
        s.lineout_saved_percent = s.lineout_saved_percent.min(c);
    } else if s.current_percent > c {
        s.profile_dirty = true;
        apply_volume_hw(s, c);
    }
}

fn write_profiles(s: &State) {
    let mut c = config::main();
    for (i, (sec, key)) in PROFILE_KEYS.iter().enumerate() {
        if s.level[i] >= 0 {
            c.set_int(sec, key, s.level[i] as i64);
        }
    }
    c.save();
}

/// Writes the levels down only when one moved (a held key is one write).
pub fn volume_profile_persist() {
    with(|s| {
        if std::mem::take(&mut s.profile_dirty) {
            write_profiles(s);
        }
    })
}

/// Whether or not anything moved ("Remember volume" switched on).
pub fn volume_profile_persist_now() {
    with(|s| {
        s.profile_dirty = false;
        write_profiles(s);
    })
}

pub fn volume_limit_enabled() -> bool {
    with(|s| {
        limit_load(s);
        s.limit_on
    })
}

pub fn set_volume_limit_enabled(on: bool) {
    with(|s| {
        limit_load(s);
        s.limit_on = on;
        s.limit_override = [false; OUTPUTS];
    });
    {
        let mut c = config::main();
        c.set_int("audio", "volume_limit", on as i64);
        c.save();
    }
    if on {
        with(|s| {
            for out in [VolumeOutput::Phones, VolumeOutput::Balanced, VolumeOutput::Usb] {
                limit_enforce(s, out);
            }
        });
        volume_profile_persist();
    }
}

/// 100 for an output without a ceiling.
pub fn volume_limit(out: VolumeOutput) -> i32 {
    with(|s| {
        limit_load(s);
        if LIMIT_KEYS[out as usize].is_some() {
            s.limit_level[out as usize]
        } else {
            100
        }
    })
}

/// Written to the config without saving: the page saves on release.
pub fn set_volume_limit(out: VolumeOutput, percent: i32) {
    let Some(key) = LIMIT_KEYS[out as usize] else { return };
    let v = with(|s| {
        limit_load(s);
        s.limit_level[out as usize] = percent.clamp(VOLUME_LIMIT_MIN, 100);
        s.limit_override[out as usize] = false; // changed limit revokes the confirmation
        s.limit_level[out as usize]
    });
    config::main().set_int("audio", key, v as i64);
    with(|s| limit_enforce(s, out));
}

/// Safety net: if the volume ever ends up above the configured limit (a stale
/// restore, a firmware/hardware quirk, or any path that bypassed a user-confirmed
/// raise), pull it down before audio is allowed to play. This deliberately
/// ignores temporary overrides so an unexpected jump never plays loud without an
/// explicit user action in context.
pub fn volume_safety_enforce_active() -> i32 {
    let (percent, persist) = with(|s| {
        limit_load(s);
        let out = s.profile_out;
        let c = configured_ceiling(s, out);

        // Keep the remembered level for this output within bounds too, so a later
        // profile switch cannot resurrect an unsafe value.
        if s.level[out as usize] > c {
            s.level[out as usize] = c;
            s.profile_dirty = true;
        }

        if s.current_percent > c {
            crate::log_err!("volume: safety clamp {}% -> {c}% (limit)", s.current_percent);
            if s.lineout_on {
                // The user's level underneath a fixed line-out drive must come down;
                // the hardware index itself stays where line out needs it.
                s.lineout_saved_percent = s.lineout_saved_percent.min(c);
                s.current_percent = c;
                s.level[out as usize] = c;
                s.profile_dirty = true;
            } else {
                s.profile_dirty = true;
                apply_volume_hw(s, c);
            }
            return (s.current_percent, true);
        }
        (s.current_percent, false)
    });
    if persist {
        volume_profile_persist();
    }
    percent
}

/// Seeds one output's level; outside 0..100 is "no level yet".
pub fn volume_profile_set_level(out: VolumeOutput, percent: i32) {
    with(|s| {
        let c = configured_ceiling(s, out);
        s.level[out as usize] = if (0..=100).contains(&percent) { percent.min(c) } else { -1 };
    })
}

/// Once at startup with what the config holds.
pub fn volume_profile_init(wired_percent: i32, bt_percent: i32) {
    with(|s| s.level = [-1; OUTPUTS]);
    volume_profile_set_level(VolumeOutput::Phones, wired_percent);
    volume_profile_set_level(VolumeOutput::Bluetooth, bt_percent);
    with(|s| s.profile_dirty = false);
}

pub fn volume_profile_output() -> VolumeOutput {
    with(|s| s.profile_out)
}

pub fn volume_profile_is_bluetooth() -> bool {
    volume_profile_output() == VolumeOutput::Bluetooth
}

pub fn volume_profile_level(bluetooth: bool) -> i32 {
    with(|s| s.level[if bluetooth { VolumeOutput::Bluetooth } else { VolumeOutput::Phones } as usize])
}

pub fn volume_percent() -> i32 {
    with(|s| s.current_percent)
}

/// The level into the current profile and onto the hardware. Refused in line
/// out (a fixed level), and never above the socket's ceiling.
pub fn set_volume_percent(percent: i32) {
    with(|s| set_percent(s, percent));
}

fn set_percent(s: &mut State, percent: i32) {
    if s.lineout_on {
        return;
    }
    let out = s.profile_out;
    let p = percent.clamp(0, 100).min(ceiling(s, out));
    if s.current_percent != p || s.level[out as usize] != p {
        s.profile_dirty = true;
    }
    s.level[out as usize] = p;
    apply_volume_hw(s, p);
}

pub fn change_volume_percent(delta: i32) {
    with(|s| {
        let p = s.current_percent + delta;
        set_percent(s, p)
    });
}

/// Saves the outgoing output's level and applies the incoming one's. Line out
/// ends first: the fixed index must not be taken for the level left behind.
pub fn volume_profile_set_output(out: VolumeOutput) {
    if out == volume_profile_output() {
        return;
    }
    if lineout_is_active() {
        lineout_set(false);
    }
    with(|s| {
        let leaving = s.profile_out;
        s.level[leaving as usize] = s.current_percent;
        s.profile_out = out;
        // Changing output drops any "allow above limit" confirmation for the new
        // output so it cannot be carried across accidentally.
        s.limit_override[out as usize] = false;
        s.profile_dirty = true;
        let wanted = if s.level[out as usize] < 0 { s.current_percent } else { s.level[out as usize] };
        crate::log_info!("volume: {} -> {}, {wanted}%", PROFILE_NAMES[leaving as usize], PROFILE_NAMES[out as usize]);
        set_percent(s, wanted);
    });
    volume_profile_persist();
}

/// Bluetooth on or off, the wired side resolving to 3.5 mm.
pub fn volume_profile_set_bluetooth(bluetooth: bool) {
    if bluetooth {
        volume_profile_set_output(VolumeOutput::Bluetooth);
    } else if volume_profile_is_bluetooth() {
        volume_profile_set_output(VolumeOutput::Phones);
    }
}

pub fn lineout_is_active() -> bool {
    with(|s| s.lineout_on)
}

/// The route from here only with nothing streaming: while a track runs the
/// playback thread compares output_key() and reroutes between two writes.
fn lineout_apply_route() {
    let stopped = with(|s| s.hooks.audio_stopped).is_none_or(|q| q());
    if stopped {
        auto_set_output();
    }
}

/// Line out: the jack plugged in, driven for an amplifier at the stock
/// line-out index; temporary, the user's level put back on the way out,
/// nothing written to the config, not remembered across a reboot.
pub fn lineout_set(on: bool) {
    if on == lineout_is_active() {
        return;
    }
    if on {
        if volume_profile_is_bluetooth() {
            crate::log_err!("alsa: line out refused, the sound is going over bluetooth");
            return;
        }
        let jack = headphone_jack_state();
        if jack == JACK_NONE {
            crate::log_err!("alsa: line out refused, nothing is plugged in");
            return;
        }
        with(|s| {
            s.lineout_saved_percent = s.current_percent; // the user's own level
            s.lineout_jack = jack;
            s.lineout_on = true;
        });
        lineout_apply_route(); // the flag and the route, in that order
        with(|s| apply_volume_hw(s, LINEOUT_VOLUME_INDEX));
        crate::log_err!("alsa: line out on (jack {jack}, index {LINEOUT_VOLUME_INDEX})");
        return;
    }
    // The level first, then the route: the route write ends with the driver
    // unmuting the headphone path.
    let back = with(|s| {
        let back = if s.lineout_saved_percent >= 0 { s.lineout_saved_percent } else { s.current_percent };
        s.lineout_saved_percent = -1;
        s.lineout_on = false;
        apply_volume_hw(s, back);
        back
    });
    lineout_apply_route();
    crate::log_err!("alsa: line out off (back to {back}%)");
}

/// Ends line out when its jack is no longer the one plugged in (the status
/// bar's once-a-second poll).
pub fn lineout_check_jack() {
    let (on, jack) = with(|s| (s.lineout_on, s.lineout_jack));
    if on && headphone_jack_state() != jack {
        crate::log_err!("alsa: the jack changed, line out off");
        lineout_set(false);
    }
}

/// Low/high gain: a 6 dB shift of the whole scale (which table the index is
/// read from), applied at once -- in line out too, to the fixed index.
pub fn set_high_gain(enabled: bool) {
    with(|s| {
        if enabled == s.high_gain {
            return;
        }
        s.high_gain = enabled;
        crate::log_info!("set gain to {}", if enabled { "high" } else { "low" });
        if s.lineout_on {
            apply_volume_hw(s, LINEOUT_VOLUME_INDEX);
        } else {
            let p = s.current_percent;
            set_percent(s, p);
        }
    })
}

pub fn high_gain() -> bool {
    with(|s| s.high_gain)
}

/// Every control written again from the values last chosen, the caches
/// dropped. Not called from the resume path (the codec keeps its registers
/// through mem; the HBC3000 comes back by the route re-init).
pub fn reapply() {
    let (filter, dre, nos, percent, lineout) = with(|s| {
        let r = (s.current_filter.max(0), !is_cs43131(s) && s.current_dre != 0, s.current_nos == 1, s.current_percent, s.lineout_on);
        s.current_output = -1;
        s.current_balance_lineout = -1;
        s.current_filter = -1;
        s.current_dre = -1;
        s.current_nos = -1;
        s.current_dop = -1; // the play path sets it; the next write must not be skipped
        r
    });
    auto_set_output();
    set_dac_filter(filter);
    set_dac_dre(dre);
    set_dac_nos(nos);
    if lineout {
        with(|s| apply_volume_hw(s, LINEOUT_VOLUME_INDEX));
    } else {
        set_volume_percent(percent);
    }
    crate::log_err!(
        "alsa: controls re-applied after resume (route, {percent}%, filter {filter}, DRE {}, NOS {})",
        dre as i32,
        nos as i32
    );
}

/// The profile of each output, for callers iterating them.
pub fn volume_outputs() -> [VolumeOutput; OUTPUTS] {
    ALL_OUTPUTS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_and_gain() {
        let s = STATE.lock().unwrap();
        assert_eq!(percent_to_raw(&s, 100), 12);
        assert_eq!(percent_to_raw(&s, 0), 255);
        // MDB is exactly 6.0 dB (12 steps) under HDB everywhere above 0.
        for i in 1..=100 {
            assert_eq!(HIBY_HW_MDB[i] - HIBY_HW_HDB[i], 12, "{i}");
        }
        let mut t = State { current_dop: 1, dsd_gain_index: 6, ..copy(&s) };
        assert_eq!(with_dsd_gain(&t, 40), 28);
        assert_eq!(with_dsd_gain(&t, 5), 0);
        assert_eq!(with_dsd_gain(&t, 255), 255); // mute stays a mute
        t.current_dop = 0;
        assert_eq!(with_dsd_gain(&t, 40), 40);
    }

    fn copy(s: &State) -> State {
        State {
            hooks: s.hooks,
            cs43131: s.cs43131,
            current_volume: s.current_volume,
            current_percent: s.current_percent,
            current_output: s.current_output,
            current_balance_lineout: s.current_balance_lineout,
            current_filter: s.current_filter,
            current_dre: s.current_dre,
            current_nos: s.current_nos,
            current_dop: s.current_dop,
            dsd_gain_index: s.dsd_gain_index,
            high_gain: s.high_gain,
            lineout_on: s.lineout_on,
            lineout_saved_percent: s.lineout_saved_percent,
            lineout_jack: s.lineout_jack,
            suspend_muted: s.suspend_muted,
            usbc_said: s.usbc_said,
            profile_out: s.profile_out,
            level: s.level,
            profile_dirty: s.profile_dirty,
            limit_loaded: s.limit_loaded,
            limit_on: s.limit_on,
            limit_level: s.limit_level,
            notify: None,
        }
    }

    #[test]
    fn profiles_and_listeners() {
        use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
        static HEARD: AtomicI32 = AtomicI32::new(-1);
        set_hooks(Hooks { usb_volume: Some(|p| HEARD.store(p, Relaxed)), ..Hooks::default() });
        volume_profile_init(40, 70);
        set_volume_percent(40);
        assert_eq!(HEARD.load(Relaxed), 40);
        volume_profile_set_output(VolumeOutput::Bluetooth);
        assert_eq!(volume_percent(), 70);
        set_volume_percent(65);
        volume_profile_set_output(VolumeOutput::Balanced); // never set: keeps the level in hand
        assert_eq!(volume_percent(), 65);
        volume_profile_set_output(VolumeOutput::Phones);
        assert_eq!(volume_percent(), 40);
        assert_eq!(volume_profile_level(true), 65);
        assert_eq!(volume_gain_db100(0), VOLUME_MUTE_DB100);
        assert_eq!(volume_gain_db100(100), -600);
        set_hooks(Hooks::default());
    }
}
