//! `src/system/audio/usbaudio.c`: audio out of the USB-C port, a DAC or
//! USB-C headphones driven as a USB Audio Class device with this player as
//! the host.
//!
//! The port comes up sink-and-device and never sees a peripheral; writing
//! "dual" to the Type-C port_type (on the R1, "NormalDRP" to the TCS1421)
//! lets it toggle its CC pull-ups and enumerate headphones. A phone is
//! dual-role too and would end up charged by this player and never shown the
//! card, so something that does not turn into a sound card within a few
//! seconds gets the port handed over (sink); empty again, the port goes back
//! to dual.
//!
//! What lives elsewhere arrives through hooks: VBUS (device/usb), whether
//! Bluetooth plays, and pointing playback at a PCM (audio).

use super::{alsa_controls, swvolume};
use crate::core::config;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

const TYPEC_PORT_TYPE: &str = "/sys/class/typec/port0/port_type";
const TYPEC_PARTNER: &str = "/sys/class/typec/port0-partner";
const SOUND_CLASS: &str = "/sys/class/sound";
/// The R1's CC controller, by name through one attribute.
const TCS1421_CFG: &str = "/sys/devices/platform/tcs1421/tcs1421_cfg";
const TCS1421_DUAL: &str = "NormalDRP";
const TCS1421_SINK: &str = "Sink";
/// The R1's ID line: 0 while this player is the host end.
const DWC2_OTG_ID: &str = "/sys/devices/platform/jz-dwc2/dwc2/otg_id";
/// Something on the port that has not become a sound card by then is a host.
const HANDOVER_SECS: u64 = 3;
/// Empty this long before dual is offered again (a role write drops the
/// partner for a moment).
const RELEASE_SECS: u64 = 3;
/// On the R1, how long the ID line has to follow a Sink write.
const ID_SETTLE_SECS: u64 = 3;
/// alsa's SND_CTL_TLV_DB_GAIN_MUTE.
const TLV_DB_GAIN_MUTE: i64 = -9_999_999;

#[derive(Clone, Copy, Default)]
pub struct Hooks {
    pub vbus_present: Option<fn() -> bool>,
    pub bluetooth_audio_active: Option<fn() -> bool>,
    /// audio_set_output_device: a PCM name, or None for the jacks.
    pub set_output_device: Option<fn(Option<&str>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Port {
    None,
    TypeC,
    Tcs1421,
}

struct State {
    hooks: Hooks,
    port: Option<Port>,
    active_card: Option<u32>,
    active_name: String,
    volume_control: String, // where the level is written, empty when none
    volume_min: i64,
    volume_max: i64,
    volume_count: u32,
    volume_tlv: Vec<u32>, // the dB scale, empty when the device publishes none
    sink_written_at: Option<Instant>,
    otg_id_untrusted: bool,
    attached_at: Option<Instant>,
    empty_at: Option<Instant>,
    dual_said: i32,
    write_said: bool,
    trace_said: Option<(String, i32, bool, bool)>,
}

static STATE: Mutex<State> = Mutex::new(State {
    hooks: Hooks { vbus_present: None, bluetooth_audio_active: None, set_output_device: None },
    port: None,
    active_card: None,
    active_name: String::new(),
    volume_control: String::new(),
    volume_min: 0,
    volume_max: 0,
    volume_count: 1,
    volume_tlv: Vec::new(),
    sink_written_at: None,
    otg_id_untrusted: false,
    attached_at: None,
    empty_at: None,
    dual_said: -1,
    write_said: false,
    trace_said: None,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_hooks(h: Hooks) {
    state().hooks = h;
}

/// The hooks as registered, for a port that adds its own to them.
pub fn hooks() -> Hooks {
    state().hooks
}

fn first_line(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|t| t.lines().next().unwrap_or("").trim_end().to_owned())
}

/// Which of the two controls the port has; both are there from boot or not.
fn port_kind(s: &mut State) -> Port {
    *s.port.get_or_insert_with(|| {
        if Path::new(TYPEC_PORT_TYPE).exists() {
            Port::TypeC
        } else if std::fs::OpenOptions::new().write(true).open(TCS1421_CFG).is_ok() {
            crate::log_err!("usbaudio: the port is a TCS1421 ({TCS1421_CFG})");
            Port::Tcs1421
        } else {
            Port::None
        }
    })
}

/// "[dual] source sink" is dual, "dual source [sink]" is not.
fn port_is_dual(s: &mut State) -> bool {
    if port_kind(s) == Port::Tcs1421 {
        return first_line(TCS1421_CFG).as_deref() == Some(TCS1421_DUAL);
    }
    first_line(TYPEC_PORT_TYPE).is_some_and(|l| l.contains("[dual]"))
}

/// Whether the host side has enumerated anything: a device under
/// /sys/bus/usb/devices other than the root hub ("1-1", not "1-1:1.0").
fn host_bus_has_device() -> bool {
    std::fs::read_dir("/sys/bus/usb/devices").is_ok_and(|rd| {
        rd.flatten().any(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(|c: char| c.is_ascii_digit()) && n.contains('-') && !n.contains(':')
        })
    })
}

fn otg_id_says_host() -> bool {
    std::fs::read(DWC2_OTG_ID).is_ok_and(|b| b.first() == Some(&b'0'))
}

fn vbus(s: &State) -> bool {
    s.hooks.vbus_present.is_some_and(|q| q())
}

/// Something on the port that may need it handed over. On the R3 anything
/// (the partner node); on the R1 only this player being the host end -- and
/// an ID line read the wrong way round once is not trusted again.
fn partner_present(s: &mut State) -> bool {
    if port_kind(s) == Port::Tcs1421 {
        if host_bus_has_device() {
            return true;
        }
        if s.otg_id_untrusted || !otg_id_says_host() {
            return false;
        }
        let settled = s.sink_written_at.is_some_and(|t| t.elapsed().as_secs() >= ID_SETTLE_SECS);
        if !port_is_dual(s) && settled {
            s.otg_id_untrusted = true;
            crate::log_err!("usbaudio: {DWC2_OTG_ID} reads host with the port held as a sink; not trusted from now on");
            return false;
        }
        return true;
    }
    Path::new(TYPEC_PARTNER).is_dir()
}

/// Empty, so dual can be offered again. On the R1 VBUS is asked as well, and
/// not in the first seconds after a Sink write (the other end has to notice).
fn port_empty(s: &mut State) -> bool {
    if port_kind(s) == Port::Tcs1421 {
        if s.sink_written_at.is_some_and(|t| t.elapsed().as_secs() < RELEASE_SECS + ID_SETTLE_SECS) {
            return false;
        }
        return !partner_present(s) && !vbus(s);
    }
    !partner_present(s)
}

/// Writes the port type ("dual" or "sink"); whether it took.
fn write_port_type(s: &mut State, sink: bool) -> bool {
    let tcs = port_kind(s) == Port::Tcs1421;
    let path = if tcs { TCS1421_CFG } else { TYPEC_PORT_TYPE };
    let text = match (tcs, sink) {
        (true, true) => TCS1421_SINK,
        (true, false) => TCS1421_DUAL,
        (false, true) => "sink",
        (false, false) => "dual",
    };
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{text}\n").as_bytes()));
    match ok {
        Ok(()) => {
            if tcs && sink {
                s.sink_written_at = Some(Instant::now());
            }
            true
        }
        Err(_) => {
            if !std::mem::replace(&mut s.write_said, true) {
                crate::log_err!("usbaudio: {path} is not there; the port cannot take a peripheral");
            }
            false
        }
    }
}

/// Hands the port to the other end: what a phone needs.
fn become_sink(s: &mut State) {
    if !port_is_dual(s) {
        return;
    }
    let ok = write_port_type(s, true);
    crate::log_err!(
        "usbaudio: something on the port is not a sound card; sink {}",
        if ok { "written, the other end can be the host" } else { "REFUSED" }
    );
}

fn ensure_dual_locked(s: &mut State) -> bool {
    if port_is_dual(s) {
        return true;
    }
    let ok = write_port_type(s, false);
    let stuck = ok && port_is_dual(s);
    // Said when the answer changes, not once a second.
    let outcome = if stuck { 0 } else if ok { 1 } else { 2 };
    if outcome != s.dual_said {
        s.dual_said = outcome;
        crate::log_err!(
            "usbaudio: dual role {}",
            match outcome {
                0 => "set",
                1 => "written but did not stick",
                _ => "REFUSED by the driver",
            }
        );
    }
    stuck
}

/// The setting does not stay put (the gadget is bound and unbound as cables
/// come and go): the poll re-asserts it.
pub fn ensure_dual() -> bool {
    ensure_dual_locked(&mut state())
}

/// Dual role only when the port is empty at startup: whatever is on it
/// arrived first.
pub fn init() -> bool {
    let mut s = state();
    if partner_present(&mut s) {
        crate::log_err!("usbaudio: something is already on the port at startup; leaving the role alone");
        return false;
    }
    ensure_dual_locked(&mut s)
}

/// Where card `n`'s device really is (resolved: the link itself is relative).
fn card_device_path(n: u32) -> String {
    std::fs::canonicalize(format!("{SOUND_CLASS}/card{n}/device")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Whether card `n` hangs off the USB bus: its subsystem link, else its path.
fn card_is_usb(n: u32) -> bool {
    std::fs::canonicalize(format!("{SOUND_CLASS}/card{n}/device/subsystem")).is_ok_and(|p| p.ends_with("usb"))
        || card_device_path(n).contains("/usb")
}

/// The lowest-numbered USB sound card: there is only one socket.
fn find_usb_card() -> Option<u32> {
    std::fs::read_dir(SOUND_CLASS)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("card")?.parse::<u32>().ok())
        .filter(|&n| card_is_usb(n))
        .min()
}

#[cfg(target_os = "linux")]
mod ctl {
    use sonix_ffi::alsa::*;
    use std::ffi::{CStr, CString};

    /// The device's playback volume, found by shape: the first writable
    /// integer control whose name ends in "Playback Volume" -- name, range,
    /// channels and its dB scale (TLV) if it has one.
    pub fn find_volume(card: u32) -> Option<(String, i64, i64, u32, Vec<u32>)> {
        let name = CString::new(format!("hw:{card}")).ok()?;
        unsafe {
            let mut ctl = std::ptr::null_mut();
            if snd_ctl_open(&mut ctl, name.as_ptr(), 0) < 0 {
                return None;
            }
            let mut list = std::ptr::null_mut();
            snd_ctl_elem_list_malloc(&mut list);
            let mut found = None;
            if snd_ctl_elem_list(ctl, list) >= 0 {
                let count = snd_ctl_elem_list_get_count(list);
                if snd_ctl_elem_list_alloc_space(list, count) >= 0 && snd_ctl_elem_list(ctl, list) >= 0 {
                    let (mut id, mut info) = (std::ptr::null_mut(), std::ptr::null_mut());
                    snd_ctl_elem_id_malloc(&mut id);
                    snd_ctl_elem_info_malloc(&mut info);
                    for i in 0..count {
                        snd_ctl_elem_list_get_id(list, i, id);
                        snd_ctl_elem_info_set_id(info, id);
                        if snd_ctl_elem_info(ctl, info) < 0
                            || snd_ctl_elem_info_get_type(info) != SND_CTL_ELEM_TYPE_INTEGER
                            || snd_ctl_elem_info_is_writable(info) == 0
                        {
                            continue;
                        }
                        let elem = CStr::from_ptr(snd_ctl_elem_info_get_name(info)).to_string_lossy().into_owned();
                        if !elem.ends_with("Playback Volume") {
                            continue;
                        }
                        let (min, max) = (snd_ctl_elem_info_get_min(info) as i64, snd_ctl_elem_info_get_max(info) as i64);
                        let mut n = snd_ctl_elem_info_get_count(info);
                        if !(1..=8).contains(&n) {
                            n = 1;
                        }
                        let mut tlv = vec![0u32; 64];
                        let (mut dmin, mut dmax) = (0, 0);
                        let has_db = snd_ctl_elem_info_is_tlv_readable(info) != 0
                            && snd_ctl_elem_tlv_read(ctl, id, tlv.as_mut_ptr(), (tlv.len() * 4) as u32) >= 0
                            && snd_tlv_get_dB_range(tlv.as_mut_ptr(), min as _, max as _, &mut dmin, &mut dmax) >= 0;
                        if !has_db {
                            tlv.clear();
                        }
                        found = Some((elem, min, max, n, tlv));
                        break;
                    }
                    snd_ctl_elem_info_free(info);
                    snd_ctl_elem_id_free(id);
                    snd_ctl_elem_list_free_space(list);
                }
            }
            snd_ctl_elem_list_free(list);
            snd_ctl_close(ctl);
            found
        }
    }

    pub fn db_range(tlv: &mut [u32], min: i64, max: i64) -> (i64, i64) {
        let (mut a, mut b) = (0, 0);
        unsafe { snd_tlv_get_dB_range(tlv.as_mut_ptr(), min as _, max as _, &mut a, &mut b) };
        (a as i64, b as i64)
    }

    /// The step at or above (xdir 1) or below (-1) `db100`.
    pub fn from_db(tlv: &mut [u32], min: i64, max: i64, db100: i64, up: bool) -> Option<i64> {
        let mut v = 0;
        let r = unsafe { snd_tlv_convert_from_dB(tlv.as_mut_ptr(), min as _, max as _, db100 as _, &mut v, if up { 1 } else { -1 }) };
        (r >= 0).then_some(v as i64)
    }

    pub fn to_db(tlv: &mut [u32], min: i64, max: i64, value: i64) -> Option<i64> {
        let mut db = 0;
        let r = unsafe { snd_tlv_convert_to_dB(tlv.as_mut_ptr(), min as _, max as _, value as _, &mut db) };
        (r >= 0).then_some(db as i64)
    }

    /// Writes `value` to every channel of the control and reads it back.
    pub fn write(card: u32, control: &str, count: u32, value: i64) -> Result<i64, i32> {
        let name = CString::new(format!("hw:{card}")).map_err(|_| -22)?;
        let cname = CString::new(control).map_err(|_| -22)?;
        unsafe {
            let mut ctl = std::ptr::null_mut();
            let err = snd_ctl_open(&mut ctl, name.as_ptr(), 0);
            if err < 0 {
                return Err(err);
            }
            let (mut id, mut elem) = (std::ptr::null_mut(), std::ptr::null_mut());
            snd_ctl_elem_id_malloc(&mut id);
            snd_ctl_elem_value_malloc(&mut elem);
            snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_MIXER);
            snd_ctl_elem_id_set_name(id, cname.as_ptr());
            snd_ctl_elem_value_set_id(elem, id);
            // Every channel and no more: one value on a stereo control leaves
            // the right ear where it was.
            for c in 0..count {
                snd_ctl_elem_value_set_integer(elem, c, value as _);
            }
            let wrote = snd_ctl_elem_write(ctl, elem);
            let mut back = value;
            if wrote >= 0 {
                let mut check = std::ptr::null_mut();
                snd_ctl_elem_value_malloc(&mut check);
                snd_ctl_elem_value_set_id(check, id);
                if snd_ctl_elem_read(ctl, check) >= 0 {
                    back = snd_ctl_elem_value_get_integer(check, 0) as i64;
                }
                snd_ctl_elem_value_free(check);
            }
            snd_ctl_elem_value_free(elem);
            snd_ctl_elem_id_free(id);
            snd_ctl_close(ctl);
            if wrote < 0 {
                Err(wrote)
            } else {
                Ok(back)
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod ctl {
    pub fn find_volume(_: u32) -> Option<(String, i64, i64, u32, Vec<u32>)> {
        None
    }
    pub fn db_range(_: &mut [u32], _: i64, _: i64) -> (i64, i64) {
        (0, 0)
    }
    pub fn from_db(_: &mut [u32], _: i64, _: i64, _: i64, _: bool) -> Option<i64> {
        None
    }
    pub fn to_db(_: &mut [u32], _: i64, _: i64, _: i64) -> Option<i64> {
        None
    }
    pub fn write(_: u32, _: &str, _: u32, _: i64) -> Result<i64, i32> {
        Err(-19)
    }
}

fn find_volume_control(s: &mut State, card: u32) {
    match ctl::find_volume(card) {
        Some((name, min, max, count, mut tlv)) => {
            let (dmin, dmax) = if tlv.is_empty() { (0, 0) } else { ctl::db_range(&mut tlv, min, max) };
            crate::log_err!(
                "usbaudio: volume goes to '{name}' ({min}..{max}, {count} ch, {}{:.2}..{:.2} dB)",
                if tlv.is_empty() { "no dB scale, " } else { "" },
                dmin as f64 / 100.0,
                dmax as f64 / 100.0
            );
            (s.volume_control, s.volume_min, s.volume_max, s.volume_count, s.volume_tlv) = (name, min, max, count, tlv);
        }
        None => {
            s.volume_control.clear();
            (s.volume_min, s.volume_max, s.volume_count) = (0, 0, 1);
            s.volume_tlv.clear();
            crate::log_err!("usbaudio: the device has no playback volume control");
        }
    }
}

/// The level on a USB-C device, following the jacks' own law. By default the
/// device's control is held at its 0 dB step (its top without a dB scale) and
/// the level goes on the samples, as a phone does -- a dongle's control can be
/// coarser than it says or stop above silence. With [usb] hardware_volume = 1
/// and a dB scale the control takes the nearest step at or above the target
/// and the samples the difference. The written value is read back: a control
/// still at its top after being asked well below does nothing, and is given up.
pub fn apply_volume(percent: i32) {
    let mut s = state();
    let Some(card) = s.active_card else {
        swvolume::clear_usb_gain();
        return;
    };
    let percent = percent.clamp(0, 100);
    let mute = percent == 0;
    let target = if mute { 0 } else { alsa_controls::volume_gain_db100(percent) };
    if s.volume_control.is_empty() || s.volume_max <= s.volume_min {
        swvolume::set_usb_gain(target, mute);
        return;
    }
    let has_db = !s.volume_tlv.is_empty();
    let hardware = has_db && config::main().get_int("usb", "hardware_volume", 0) != 0;
    let (min, max) = (s.volume_min, s.volume_max);
    let mut value = max;
    let mut hw_db = 0;
    if mute {
        value = min;
    } else if has_db {
        let want = if hardware { target } else { 0 };
        value = ctl::from_db(&mut s.volume_tlv, min, max, want, hardware).unwrap_or(max).clamp(min, max);
        hw_db = ctl::to_db(&mut s.volume_tlv, min, max, value).filter(|&d| d > TLV_DB_GAIN_MUTE).unwrap_or(0);
    }
    swvolume::set_usb_gain((target - hw_db).min(0), mute);

    let result = ctl::write(card, &s.volume_control.clone(), s.volume_count, value);
    // The slack is never zero: on a few-step control max - 0 would read as stuck.
    let slack = ((max - min) / 20).max(1);
    let stuck = match result {
        Ok(back) => value <= max - slack && back >= max - slack,
        Err(_) => true,
    };
    if stuck {
        let back = result.unwrap_or(value);
        crate::log_err!(
            "usbaudio: '{}' did not take {percent}% (asked {value}, reads {back}); the level goes to the samples instead",
            s.volume_control
        );
        s.volume_control.clear();
        swvolume::set_usb_gain(target, mute);
    }
}

/// The R1's port state into the log each time it changes: TCS1421 mode, ID
/// line, VBUS, host bus -- together they say why a cable ended where it did.
fn tcs1421_trace(s: &mut State) {
    let mode = first_line(TCS1421_CFG).unwrap_or_default();
    let id = std::fs::read(DWC2_OTG_ID).ok().and_then(|b| b.first().copied()).map_or(-1, |c| match c {
        b'0' => 0,
        b'1' => 1,
        _ => -1,
    });
    let now = (mode, id, vbus(s), host_bus_has_device());
    if s.trace_said.as_ref() == Some(&now) {
        return;
    }
    crate::log_err!(
        "usbaudio: port {}, otg_id {}{}, vbus {}, device on the host bus {}",
        if now.0.is_empty() { "?" } else { &now.0 },
        now.1,
        if s.otg_id_untrusted { " (not trusted)" } else { "" },
        now.2 as i32,
        now.3 as i32
    );
    s.trace_said = Some(now);
}

/// Who the port belongs to: dual while empty (or nothing is detectable),
/// handed over when something does not become a sound card in time, dual
/// again once it has been empty for a while.
fn arbitrate(s: &mut State, audio_present: bool) {
    if port_kind(s) == Port::Tcs1421 {
        tcs1421_trace(s);
    }
    if audio_present {
        s.attached_at = None;
        s.empty_at = None;
        ensure_dual_locked(s);
        return;
    }
    if partner_present(s) {
        s.empty_at = None;
        match s.attached_at {
            None => s.attached_at = Some(Instant::now()),
            Some(t) if t.elapsed().as_secs() >= HANDOVER_SECS => become_sink(s),
            Some(_) => {}
        }
        return;
    }
    s.attached_at = None;
    if !port_empty(s) {
        s.empty_at = None;
        return;
    }
    let empty = *s.empty_at.get_or_insert_with(Instant::now);
    if empty.elapsed().as_secs() >= RELEASE_SECS {
        ensure_dual_locked(s);
    }
}

/// Once a second: the port's owner first, whatever playback does; then a USB
/// card in or out moves playback -- unless Bluetooth plays, which wins.
pub fn poll() {
    let card = find_usb_card();
    let (hooks, changed) = {
        let mut s = state();
        arbitrate(&mut s, card.is_some());
        let hooks = s.hooks;
        if hooks.bluetooth_audio_active.is_some_and(|q| q()) || card == s.active_card {
            return;
        }
        s.active_card = card;
        (hooks, card)
    };
    match changed {
        Some(card) => {
            // plughw: the decoder's format, converted to what the headset takes.
            let pcm = format!("plughw:{card},0");
            let name = first_line(&format!("{SOUND_CLASS}/card{card}/id")).unwrap_or_default();
            crate::log_err!("usbaudio: card{card} '{name}' at {}; playback goes to {pcm}", card_device_path(card));
            {
                let mut s = state();
                s.active_name = name;
                find_volume_control(&mut s, card);
            }
            // The level before the route: a fresh dongle sits at the top of its
            // range, and the other order is a full-scale burst into someone's ears.
            apply_volume(alsa_controls::volume_percent());
            if let Some(f) = hooks.set_output_device {
                f(Some(&pcm));
            }
        }
        None => {
            {
                let mut s = state();
                s.active_name.clear();
                s.volume_control.clear();
            }
            swvolume::clear_usb_gain();
            crate::log_err!("usbaudio: the port is empty again; playback goes back to the jacks");
            if let Some(f) = hooks.set_output_device {
                f(None);
            }
        }
    }
}

/// Whether the sound goes out over the port now.
pub fn active() -> bool {
    state().active_card.is_some()
}

/// False also when the port is empty; then swvolume holds the level.
pub fn has_volume_control() -> bool {
    let s = state();
    s.active_card.is_some() && !s.volume_control.is_empty() && s.volume_max > s.volume_min
}

/// "Headset", "USB Audio DAC"..., empty when there is none.
pub fn card_name() -> String {
    state().active_name.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_on_a_desktop() {
        // No USB card here, and without a card the level is the samples' business.
        apply_volume(50);
        assert!(!active() && !has_volume_control() && card_name().is_empty());
    }
}
