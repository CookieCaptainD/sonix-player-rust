//! `src/system/audio/usbdac.c`: USB DAC mode -- the player becomes a sound
//! card.
//!
//! How the stock firmware does it, read from its binary: a configfs gadget
//! with Ingenic's `uac_sa` function; the function creates /dev/uac_sa, which
//! is the audio itself; a thread asks the driver what the host does with two
//! ioctls (plain ordinals: 0 streaming?, 1 format/rate/flags) and reads PCM
//! off it into the player's output. The rate is the host's to choose from the
//! "32k~384khz" the function announces; frames are 32-bit stereo, or DSD when
//! the flags say one bit per sample.
//!
//! The rest of the player arrives through hooks: the external PCM with a
//! given latency, stopping playback, the USB gadget owner (device/usb), and
//! the charger (device/power, device/system).

use crate::core::config;
use crate::core::lang::trf;
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// The same path as the mass-storage gadget: one controller takes one
/// gadget, and the stock firmware's UAC one is `android0` too.
const GADGET: &str = "/sys/kernel/config/usb_gadget/android0";
const UAC_NODE: &str = "/dev/uac_sa";
const IOCTL_STATE: libc::c_ulong = 0; // int: 0 idle, >0 the host streams
const IOCTL_FORMAT: libc::c_ulong = 1; // three ints: format, rate, flags

/// The stock player waits 499 times 10 ms for the node.
const NODE_WAIT_TRIES: u32 = 499;
const NODE_WAIT: Duration = Duration::from_millis(10);
/// Nothing playing: ask again in a moment. Mid-stream a zero is the gap
/// between 10 ms buffers.
const IDLE_POLL: Duration = Duration::from_millis(100);
const GAP_POLL: Duration = Duration::from_millis(2);
/// The output is let go after the host has been quiet this long.
const IDLE_CLOSE_MS: u64 = 1500;
/// The output buffer, and so how far behind the computer the socket runs:
/// the samples arrive at the host's clock, 10 ms at a time, so local
/// playback's two-thirds of a second is not needed. [usb] dac_output_ms.
const OUTPUT_MS_DEFAULT: i64 = 80;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DacState {
    pub starting: bool,  // slow work in progress on a worker
    pub active: bool,    // the gadget is up
    pub streaming: bool, // ...and the host is sending audio
    pub sample_rate: u32,
    pub bits: u32, // 32 for PCM, 1 for DSD
    pub channels: u32,
    pub dsd: bool,
    pub error: String,
}

#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// audio_external_begin_latency(rate, channels, bits, buffer_ms).
    pub output_begin: Option<fn(u32, u32, u32, u32) -> bool>,
    /// audio_external_write: interleaved 32-bit frames as bytes, frame count.
    pub output_write: Option<fn(&[u8], usize) -> i32>,
    pub output_end: Option<fn()>,
    pub audio_stop: Option<fn()>,
    /// usb_set_dac_mode: keeps usb.c's watcher off the controller.
    pub usb_set_dac_mode: Option<fn(bool)>,
    /// usb_product: the device's name for the host.
    pub usb_product: Option<fn() -> String>,
    pub set_charging_allowed: Option<fn(bool)>,
    pub suppress_charging: Option<fn(bool)>,
}

struct Shared {
    hooks: Hooks,
    state: DacState,
    start: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    node: Option<Arc<OwnedFd>>,
    charging: Option<bool>, // the live answer; the config remembers it
}

static SHARED: Mutex<Shared> =
    Mutex::new(Shared { hooks: Hooks::new(), state: DacState::new(), start: None, audio: None, node: None, charging: None });
static SERIAL: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

impl Hooks {
    const fn new() -> Hooks {
        Hooks {
            output_begin: None,
            output_write: None,
            output_end: None,
            audio_stop: None,
            usb_set_dac_mode: None,
            usb_product: None,
            set_charging_allowed: None,
            suppress_charging: None,
        }
    }
}

impl DacState {
    const fn new() -> DacState {
        DacState {
            starting: false,
            active: false,
            streaming: false,
            sample_rate: 0,
            bits: 0,
            channels: 0,
            dsd: false,
            error: String::new(),
        }
    }
}

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_hooks(h: Hooks) {
    shared().hooks = h;
}

/// The hooks as registered, for a port that adds its own to them.
pub fn hooks() -> Hooks {
    shared().hooks
}

/// Changes the state and bumps the serial the page watches.
fn update(f: impl FnOnce(&mut DacState)) {
    f(&mut shared().state);
    SERIAL.fetch_add(1, Relaxed);
}

fn set_error(msg: String) {
    crate::log_err!("usbdac: {msg}");
    update(|s| s.error = msg);
}

fn output_ms() -> u32 {
    config::main().get_int("usb", "dac_output_ms", OUTPUT_MS_DEFAULT).clamp(20, 500) as u32
}

/// Ten milliseconds the way the stock player sizes it: rate * 8 / 100 bytes,
/// rounded up to a whole eight-byte frame.
fn frame_buffer_bytes(rate: u32) -> usize {
    ((rate as usize * 8) / 100 + 7) & !7
}

// ---------------------------------------------------------------------------
// The gadget
// ---------------------------------------------------------------------------

fn write_file(path: &str, value: &str) -> bool {
    fs::OpenOptions::new().write(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, value.as_bytes())).is_ok()
}

/// For attributes whose absence is a symptom (no product string: "Unknown";
/// no feedback endpoint: a stream that dies in a second).
fn write_noted(path: &str, value: &str) {
    if let Err(e) = fs::OpenOptions::new().write(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, value.as_bytes())) {
        crate::log_err!("usbdac: could not write {path} ({e})");
    }
}

fn first_line(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().and_then(|t| t.lines().next().map(str::to_owned))
}

fn uac_func() -> String {
    format!("{GADGET}/functions/uac_sa.a")
}

/// A host does not re-read the descriptors of a device that never went away:
/// dropping the data-line pull-up is unplugging it electrically.
fn force_reenumeration() {
    for p in ["/sys/class/usb_gadget/android0/soft_disconnect".to_owned(), format!("{GADGET}/soft_disconnect")] {
        if std::path::Path::new(&p).exists() {
            write_file(&p, "1");
            std::thread::sleep(Duration::from_millis(300));
            write_file(&p, "0");
            crate::log_info!("usbdac: re-enumeration forced via {p}");
            return;
        }
    }
    crate::log_info!("usbdac: no soft_disconnect; relying on the UDC rebind");
}

/// The function symlinks out of the configuration; `strings` is a real
/// directory and stays.
fn unlink_functions() {
    if let Ok(rd) = fs::read_dir(format!("{GADGET}/configs/c.1")) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_symlink()) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// The last six digits of the chip id, as the stock script: two players on
/// one desk are told apart.
fn chip_serial() -> String {
    first_line("/proc/jz/efuse/efuse_chip_id")
        .and_then(|l| l.split_once(' ').map(|(_, r)| r.chars().take(6).collect::<String>()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "123456".into())
}

fn first_udc() -> Option<String> {
    fs::read_dir("/sys/class/udc").ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| !n.starts_with('.'))
}

fn mkdir(path: &str) -> std::io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// What the stock uac_device_config.sh does, without its mount (configfs is
/// mounted here) and with soft_disconnect. Each failure named.
fn gadget_build(h: &Hooks) -> bool {
    // Off the controller first: a bound configuration cannot change.
    write_file("/sys/kernel/config/usb_gadget/adb_demo/UDC", "\n");
    write_file(&format!("{GADGET}/UDC"), "\n");
    if let Err(e) = mkdir(GADGET) {
        set_error(trf("usbdac_gadget_failed", &[&e]));
        return false;
    }
    unlink_functions();
    // The test that matters: a function the kernel lacks cannot be created.
    let func = uac_func();
    if let Err(e) = mkdir(&func) {
        set_error(trf("usbdac_no_uac", &[&e]));
        return false;
    }
    write_file(&format!("{func}/c_chmask"), "0x03");
    write_file(&format!("{func}/c_ssize"), "2");
    // The whole range the function advertises, not the script's single 48000.
    if !write_file(&format!("{func}/c_srate"), "32000,44100,48000,88200,96000,176400,192000,352800,384000") {
        write_file(&format!("{func}/c_srate"), "48000");
    }
    // Misc / common / interface association: a composite audio device.
    for (k, v) in [("bDeviceClass", "239"), ("bDeviceSubClass", "2"), ("bDeviceProtocol", "1"), ("bcdUSB", "0x200"), ("bcdDevice", "0x100")] {
        write_file(&format!("{GADGET}/{k}"), v);
    }
    // No IN stream: a capture interface nothing feeds lets a host give up on
    // the whole device.
    write_file(&format!("{func}/p_chmask"), "0");
    for d in ["strings/0x409", "configs/c.1", "configs/c.1/strings/0x409"] {
        let _ = mkdir(&format!("{GADGET}/{d}"));
    }
    write_file(&format!("{GADGET}/configs/c.1/MaxPower"), "10");
    write_file(&format!("{GADGET}/configs/c.1/bmAttributes"), "0xC0");
    write_file(&format!("{GADGET}/configs/c.1/strings/0x409/configuration"), "uac_sa");
    write_noted(&format!("{GADGET}/strings/0x409/manufacturer"), "HiBy");
    let product = h.usb_product.map_or_else(|| "R1".to_owned(), |p| p());
    write_noted(&format!("{GADGET}/strings/0x409/product"), &product);
    write_noted(&format!("{GADGET}/strings/0x409/serialnumber"), &chip_serial());
    // What the kernel kept, so the log answers the next question.
    for a in ["c_chmask", "c_ssize", "c_srate", "p_chmask", "p_ssize", "p_srate", "dynamic_feedback", "dsd_native_enable", "string_assoc"] {
        if let Some(v) = first_line(&format!("{func}/{a}")) {
            crate::log_info!("usbdac:   {a} = {v}");
        }
    }
    if let Err(e) = std::os::unix::fs::symlink(&func, format!("{GADGET}/configs/c.1/uac_sa.a")) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            set_error(trf("usbdac_link_failed", &[&e]));
            return false;
        }
    }
    let Some(udc) = first_udc() else {
        set_error(trf("usbdac_no_controller", &[]));
        return false;
    };
    if let Err(e) = fs::OpenOptions::new().write(true).open(format!("{GADGET}/UDC")).and_then(|mut f| std::io::Write::write_all(&mut f, udc.as_bytes())) {
        // EBUSY: something holds the controller; EINVAL: the gadget was refused.
        set_error(trf("usbdac_bind_failed", &[&udc, &e]));
        return false;
    }
    crate::log_info!("usbdac: gadget bound to {udc}");
    // After the bind (the class directory appears then): dynamic feedback,
    // without which the clocks drift and the host aborts in a second.
    let class_dir = "/sys/class/android_usb/f_uac_sa";
    if std::path::Path::new(class_dir).exists() {
        write_noted(&format!("{class_dir}/dynamic_feedback"), "1");
        if let Ok(rd) = fs::read_dir(class_dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if !n.starts_with('.') {
                    if let Some(v) = first_line(&format!("{class_dir}/{n}")) {
                        crate::log_info!("usbdac:   f_uac_sa/{n} = {v}");
                    }
                }
            }
        }
    } else {
        crate::log_err!("usbdac: {class_dir} does not exist; no feedback endpoint to enable");
    }
    force_reenumeration();
    true
}

fn gadget_teardown() {
    write_file(&format!("{GADGET}/UDC"), "\n");
    unlink_functions();
    let _ = fs::remove_dir(uac_func());
}

// ---------------------------------------------------------------------------
// Charging: "Limited USB current" -- the charge stopped, the cable still
// feeding the player. [usb] dac_charge_disable.
// ---------------------------------------------------------------------------

pub fn charging_enabled() -> bool {
    let mut s = shared();
    *s.charging.get_or_insert_with(|| !config::main().get_bool("usb", "dac_charge_disable", false))
}

fn apply_charging() {
    let on = charging_enabled();
    let h = hooks();
    if let Some(f) = h.set_charging_allowed {
        f(on);
    }
    // The battery icon and the LED must stop claiming a charge.
    if let Some(f) = h.suppress_charging {
        f(!on);
    }
    crate::log_info!("usbdac: charging {} while in DAC mode", if on { "allowed" } else { "held off" });
}

pub fn set_charging(enabled: bool) {
    shared().charging = Some(enabled);
    {
        let mut c = config::main();
        c.set_bool("usb", "dac_charge_disable", !enabled);
        c.save();
    }
    if is_active() {
        apply_charging();
    }
}

// ---------------------------------------------------------------------------
// The audio thread
// ---------------------------------------------------------------------------

fn ioctl_int(fd: i32, req: libc::c_ulong, out: &mut [i32]) -> bool {
    unsafe { libc::ioctl(fd, req as _, out.as_mut_ptr()) == 0 }
}

fn audio_main(node: Arc<OwnedFd>, h: Hooks) {
    let fd = node.as_raw_fd();
    let mut buf: Vec<u8> = Vec::new();
    let (mut open_rate, mut open_bits, mut output_open) = (0u32, 0u32, false);
    let mut idle_ms = 0u64;
    let end = |open: &mut bool| {
        if std::mem::take(open) {
            if let Some(f) = h.output_end {
                f();
            }
        }
    };
    while RUNNING.load(Relaxed) {
        let mut st = [0i32; 1];
        if !ioctl_int(fd, IOCTL_STATE, &mut st) {
            std::thread::sleep(IDLE_POLL); // driver gone or cable pulled: look again
            continue;
        }
        if st[0] <= 0 {
            // Quiet: almost always the gap between two buffers; the DAC goes back
            // only when the quiet means the computer really stopped.
            if output_open {
                idle_ms += GAP_POLL.as_millis() as u64;
                if idle_ms < IDLE_CLOSE_MS {
                    std::thread::sleep(GAP_POLL);
                    continue;
                }
                end(&mut output_open);
                (open_rate, open_bits) = (0, 0);
                update(|s| s.streaming = false);
                crate::log_info!("usbdac: host stopped; DAC released");
            }
            idle_ms = 0;
            std::thread::sleep(IDLE_POLL);
            continue;
        }
        idle_ms = 0;
        let mut fmt = [0i32; 3]; // format, rate, flags
        if !ioctl_int(fd, IOCTL_FORMAT, &mut fmt) || fmt[1] <= 0 {
            std::thread::sleep(IDLE_POLL);
            continue;
        }
        let rate = fmt[1] as u32;
        let dsd = fmt[2] == 1; // one bit per sample
        let bits = if dsd { 1 } else { 32 };
        let want = frame_buffer_bytes(rate);
        if want != buf.len() {
            buf = vec![0; want];
        }
        if !output_open || rate != open_rate || bits != open_bits {
            end(&mut output_open);
            // DSD goes to the DAC as it comes, in 32-bit words.
            output_open = h.output_begin.is_some_and(|f| f(rate, 2, 32, output_ms()));
            if !output_open {
                // Keep reading: an endpoint that stops being drained makes the
                // host abort the stream.
                set_error(trf("usbdac_rate_refused", &[&rate]));
            }
            (open_rate, open_bits) = (rate, bits);
            crate::log_info!(
                "usbdac: host is sending {rate} Hz, {} (format={} flags={}), output buffer {} ms",
                if dsd { "DSD" } else { "32 bit PCM" },
                fmt[0],
                fmt[2],
                output_ms()
            );
            update(|s| {
                (s.streaming, s.sample_rate, s.bits, s.channels, s.dsd) = (true, rate, bits, 2, dsd);
                s.error.clear();
            });
        }
        let got = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if got <= 0 {
            std::thread::sleep(GAP_POLL); // end of a stream, or a pause between tracks
            continue;
        }
        if output_open {
            if let Some(f) = h.output_write {
                f(&buf[..got as usize], got as usize / 8);
            }
        }
    }
    end(&mut output_open);
    update(|s| s.streaming = false);
    crate::log_info!("usbdac: audio thread finished");
}

/// The slow half of start(), off the UI thread: mounting and five seconds of
/// waiting for the node.
fn start_main() {
    let h = hooks();
    let fail = |teardown: bool| {
        RUNNING.store(false, Relaxed);
        if teardown {
            gadget_teardown();
        }
        if let Some(f) = h.usb_set_dac_mode {
            f(false);
        }
        update(|s| {
            s.starting = false;
            s.active = false;
        });
    };
    // One PCM takes one writer.
    if let Some(f) = h.audio_stop {
        f();
    }
    // usb.c's watcher would rebuild the mass-storage gadget on top of this.
    if let Some(f) = h.usb_set_dac_mode {
        f(true);
    }
    if !gadget_build(&h) {
        return fail(false);
    }
    apply_charging();
    RUNNING.store(true, Relaxed);
    let mut found = false;
    for _ in 0..NODE_WAIT_TRIES {
        if !RUNNING.load(Relaxed) || std::path::Path::new(UAC_NODE).exists() {
            break;
        }
        std::thread::sleep(NODE_WAIT);
    }
    found |= std::path::Path::new(UAC_NODE).exists();
    if !found {
        set_error(trf("usbdac_device_missing", &[]));
        return fail(true);
    }
    let path = CString::new(UAC_NODE).unwrap();
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        set_error(trf("usbdac_open_failed", &[&UAC_NODE, &std::io::Error::last_os_error()]));
        return fail(true);
    }
    let node = Arc::new(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) });
    let n2 = node.clone();
    match std::thread::Builder::new().name("usbdac".into()).spawn(move || audio_main(n2, h)) {
        Ok(t) => {
            {
                let mut s = shared();
                s.audio = Some(t);
                s.node = Some(node);
            }
            update(|s| {
                s.starting = false;
                s.active = true;
            });
            crate::log_info!("usbdac: DAC mode on");
        }
        Err(_) => {
            set_error(trf("usbdac_thread_failed", &[]));
            fail(true);
        }
    }
}

/// Turns DAC mode on; returns at once ("accepted", not "finished"): watch
/// `starting`, then `active` or `error`.
pub fn start() -> bool {
    {
        let s = shared();
        if s.state.active || s.start.is_some() {
            return true;
        }
    }
    update(|s| {
        *s = DacState::default();
        s.starting = true;
    });
    match std::thread::Builder::new().name("usbdac start".into()).spawn(start_main) {
        Ok(t) => {
            shared().start = Some(t);
            true
        }
        Err(_) => {
            set_error(trf("usbdac_cannot_start_dac_mode", &[]));
            update(|s| s.starting = false);
            false
        }
    }
}

/// Back to normal: the thread stopped, the node closed, the UAC gadget gone
/// and the mass-storage one back on the controller.
pub fn stop() {
    // A start in flight would switch the mode on again behind this.
    let start = shared().start.take();
    if let Some(t) = start {
        let _ = t.join();
    }
    let (audio, node, active) = {
        let mut s = shared();
        (s.audio.take(), s.node.take(), s.state.active)
    };
    if !active && audio.is_none() {
        return;
    }
    RUNNING.store(false, Relaxed);
    // The thread holds its own reference to the node, so it closes when the
    // thread ends: a read is called only while the host streams, and returns
    // with every 10 ms buffer, so the flag is seen within one.
    drop(node);
    if let Some(t) = audio {
        let _ = t.join();
    }
    let h = hooks();
    if let Some(f) = h.set_charging_allowed {
        f(true);
    }
    if let Some(f) = h.suppress_charging {
        f(false);
    }
    gadget_teardown();
    if let Some(f) = h.usb_set_dac_mode {
        f(false);
    }
    update(|s| *s = DacState::default());
    crate::log_info!("usbdac: DAC mode off");
}

pub fn is_active() -> bool {
    shared().state.active
}

pub fn state() -> DacState {
    shared().state.clone()
}

/// Bumped on every change, so a page redraws only when there is news.
pub fn serial() -> u32 {
    SERIAL.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(frame_buffer_bytes(48000), 3840);
        assert_eq!(frame_buffer_bytes(44100), 3528);
        assert_eq!(frame_buffer_bytes(32001) % 8, 0);
    }
}
