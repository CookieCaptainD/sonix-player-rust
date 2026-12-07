//! The ALSA side of `src/system/audio/audio.c`: opening the device (sizing,
//! retries, the fall back to the jack, Bluetooth at the headphones' rate),
//! writing with recovery, the thread's priority, gapless and the diagnostic
//! probes. Linux only.

use super::{alsa_controls, deepbuf};
use super::player::{self, now_ms, elapsed_ms, PCM_DEVICE_OPEN, PCM_OPENING, QUIET_SINCE_MS, TRACK_STARTING};
use crate::core::config;
use libc::{EAGAIN, EBUSY, ECONNREFUSED, EINTR, EINVAL, EIO, ENODEV, ENOMEM, EPIPE, ESTRPIPE, ETIMEDOUT};
use sonix_ffi::alsa::*;
use std::ffi::{CStr, CString};
use std::os::raw::{c_int, c_uint};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn cstr(p: *const std::os::raw::c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

pub(crate) fn errstr(err: i64) -> String {
    strerror(err as c_int)
}

/// A converted Bluetooth stream: a plug of this player's own in front of
/// bluealsa, opened under this name (it starts with "bluealsa" so the handle
/// is known for what it is).
const BT_CONVERTED_PCM: &str = "bluealsa_sonix";

/// An open PCM. `device` is the route it stands for: the bluealsa name behind
/// the converting plug, otherwise the handle's own name.
pub(crate) struct Pcm {
    raw: *mut snd_pcm_t,
    name: String,
    device: String,
}

// The handle is used by one thread at a time; the gapless hold hands it over
// under a lock.
unsafe impl Send for Pcm {}

impl Pcm {
    fn from_raw(raw: *mut snd_pcm_t, device: Option<&str>) -> Pcm {
        let name = cstr(unsafe { snd_pcm_name(raw) });
        let device = device.map_or_else(|| name.clone(), str::to_string);
        Pcm { raw, name, device }
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// Asked of the handle, not of the route installed now: the two differ
    /// while a track finishes on the old PCM.
    pub fn is_bluetooth(&self) -> bool {
        self.name.starts_with("bluealsa")
    }

    /// Whether 32-bit frames go out as S24_LE: the built-in card's DMA driver
    /// takes S16_LE and S24_LE only, and asked for S32_LE the plug converts
    /// through mmap -- the path that twice corrupted kernel memory. So the
    /// card gets S24_LE and the shift is done here.
    pub fn takes_s24(&self, bits: u32) -> bool {
        bits == 32 && self.name == player::DEFAULT_PCM
    }

    pub fn state(&self) -> c_int {
        unsafe { snd_pcm_state(self.raw) }
    }

    pub fn playing(&self) -> bool {
        matches!(self.state(), SND_PCM_STATE_RUNNING | SND_PCM_STATE_DRAINING)
    }

    /// Frames queued; None when the handle cannot say.
    pub fn delay(&self) -> Option<i64> {
        let mut d: snd_pcm_sframes_t = 0;
        (unsafe { snd_pcm_delay(self.raw, &mut d) } >= 0).then_some(d as i64)
    }

    pub fn drop_queue(&self) {
        unsafe { snd_pcm_drop(self.raw) };
    }

    pub fn prepare(&self) -> c_int {
        unsafe { snd_pcm_prepare(self.raw) }
    }

    pub fn start(&self) {
        unsafe { snd_pcm_start(self.raw) };
    }

    pub fn resume(&self) -> c_int {
        unsafe { snd_pcm_resume(self.raw) }
    }

    pub fn writei(&self, buf: &[u8], frames: usize) -> i64 {
        unsafe { snd_pcm_writei(self.raw, buf.as_ptr().cast(), frames as snd_pcm_uframes_t) as i64 }
    }

    pub fn wait(&self, ms: c_int) -> c_int {
        unsafe { snd_pcm_wait(self.raw, ms) }
    }

    pub fn buffer_period(&self) -> Option<(usize, usize)> {
        let (mut b, mut p): (snd_pcm_uframes_t, snd_pcm_uframes_t) = (0, 0);
        (unsafe { snd_pcm_get_params(self.raw, &mut b, &mut p) } >= 0).then_some((b as usize, p as usize))
    }

    fn rate(&self) -> Option<u32> {
        let hw = HwParams::new()?;
        let mut rate: c_uint = 0;
        let ok = unsafe {
            snd_pcm_hw_params_current(self.raw, hw.0) >= 0
                && snd_pcm_hw_params_get_rate(hw.0, &mut rate, std::ptr::null_mut()) >= 0
        };
        (ok && rate > 0).then_some(rate)
    }

    fn state_name(&self) -> String {
        cstr(unsafe { snd_pcm_state_name(self.state()) })
    }

    fn poll_fds(&self, max: usize) -> Option<Vec<pollfd>> {
        let n = unsafe { snd_pcm_poll_descriptors_count(self.raw) };
        if n <= 0 || n as usize > max {
            return None;
        }
        let mut fds: Vec<pollfd> = (0..n).map(|_| pollfd { fd: -1, events: 0, revents: 0 }).collect();
        let got = unsafe { snd_pcm_poll_descriptors(self.raw, fds.as_mut_ptr(), n as c_uint) };
        (got > 0).then(|| {
            fds.truncate(got as usize);
            fds
        })
    }

    fn revents(&self, fds: &mut [pollfd]) -> Result<u16, c_int> {
        let mut rev: u16 = 0;
        let err = unsafe { snd_pcm_poll_descriptors_revents(self.raw, fds.as_mut_ptr(), fds.len() as c_uint, &mut rev) };
        if err < 0 {
            Err(err)
        } else {
            Ok(rev)
        }
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        unsafe { snd_pcm_close(self.raw) };
    }
}

struct HwParams(*mut snd_pcm_hw_params_t);

impl HwParams {
    fn new() -> Option<HwParams> {
        let mut p = std::ptr::null_mut();
        (unsafe { snd_pcm_hw_params_malloc(&mut p) } >= 0 && !p.is_null()).then_some(HwParams(p))
    }
}

impl Drop for HwParams {
    fn drop(&mut self) {
        unsafe { snd_pcm_hw_params_free(self.0) };
    }
}

/// The frames shifted into S24_LE, in `scratch`; the caller's buffer is left
/// alone (a retried write hands it in again). An arithmetic shift by eight,
/// as the plug does, which leaves a DoP marker where the DAC expects it.
pub(crate) fn s24_from_s32<'a>(scratch: &'a mut Vec<i32>, buf: &[u8]) -> &'a [u8] {
    scratch.clear();
    scratch.extend(buf.chunks_exact(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 8));
    as_bytes(scratch)
}

pub(crate) fn as_bytes<T: Copy>(s: &[T]) -> &[u8] {
    // Plain integers, no padding.
    unsafe { std::slice::from_raw_parts(s.as_ptr().cast(), std::mem::size_of_val(s)) }
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

/// The result of the last open: 0, or the error that made it give up.
pub(crate) static LAST_OPEN_ERR: AtomicI32 = AtomicI32::new(0);
/// Non-zero: the next open sizes its buffer to this many ms (the emulator's
/// short buffer is its metronome).
pub(crate) static FORCED_BUFFER_MS: AtomicI32 = AtomicI32::new(0);
const PCM_NOMEM_HALVINGS: u32 = 3;

/// Every PCM this player opens goes through here, so quiet_ms() knows when
/// one is being opened and when the last one was.
pub(crate) fn open_device(channels: u32, rate: u32, bits: u32) -> Option<(Pcm, usize)> {
    PCM_OPENING.store(true, Relaxed);
    LAST_OPEN_ERR.store(0, Relaxed);
    let pcm = open_device_now(channels, rate, bits);
    if pcm.is_none() && LAST_OPEN_ERR.load(Relaxed) == 0 {
        LAST_OPEN_ERR.store(-EIO, Relaxed);
    }
    QUIET_SINCE_MS.store(now_ms(), Relaxed);
    PCM_OPENING.store(false, Relaxed);
    pcm
}

/// The end of a track start as quiet_ms() counts it.
pub(crate) fn track_started() {
    if TRACK_STARTING.swap(false, Relaxed) {
        QUIET_SINCE_MS.store(now_ms(), Relaxed);
    }
}

fn pcm_open(device: &str, mode: c_int) -> Result<Pcm, c_int> {
    let c = CString::new(device).map_err(|_| -EINVAL)?;
    let mut raw = std::ptr::null_mut();
    let err = unsafe { snd_pcm_open(&mut raw, c.as_ptr(), SND_PCM_STREAM_PLAYBACK, mode) };
    if err < 0 {
        Err(err)
    } else {
        Ok(Pcm::from_raw(raw, None))
    }
}

/// Opens `device` (a bluealsa name) behind a plug whose slave runs at `rate`:
/// the A2DP stream stays at the rate chosen when the link came up, since some
/// headphones refuse -- or crash bluetoothd -- when asked to change it.
fn open_bluetooth_at_rate(device: &str, rate: u32, mode: c_int) -> Result<Pcm, c_int> {
    let text = format!("pcm.{BT_CONVERTED_PCM} {{ type plug slave {{ pcm \"{device}\" rate {rate} }} }}");
    let name = CString::new(BT_CONVERTED_PCM).unwrap();
    unsafe {
        let err = snd_config_update();
        if err < 0 {
            return Err(err);
        }
        let mut conf = std::ptr::null_mut();
        let err = snd_config_copy(&mut conf, snd_config);
        if err < 0 {
            return Err(err);
        }
        let mut input = std::ptr::null_mut();
        let mut err = snd_input_buffer_open(&mut input, text.as_ptr().cast(), text.len() as isize);
        if err >= 0 {
            err = snd_config_load(conf, input);
            snd_input_close(input);
        }
        let mut raw = std::ptr::null_mut();
        if err >= 0 {
            err = snd_pcm_open_lconf(&mut raw, name.as_ptr(), SND_PCM_STREAM_PLAYBACK, mode, conf);
        }
        snd_config_delete(conf);
        if err < 0 {
            Err(err)
        } else {
            Ok(Pcm::from_raw(raw, Some(device)))
        }
    }
}

fn open_device_now(channels: u32, sample_rate: u32, bits: u32) -> Option<(Pcm, usize)> {
    // Not on the card while the route re-init after mem powers it up.
    alsa_controls::wait_output_reinit();
    super::external::release_output();

    let mut device = player::output_device();
    let mut bluetooth = device.starts_with("bluealsa");
    // A bluealsa name is worth opening only while there is a sink: otherwise
    // it is retries and a D-Bus wait with no deadline, before the fallback.
    if bluetooth && !player::bluetooth_audio_active() {
        crate::log_err!("audio: '{device}' has no sink any more; the jack takes it back");
        player::set_output_device(None);
        device = player::DEFAULT_PCM.to_string();
        bluetooth = false;
    }
    // Non-blocking over Bluetooth only: write_bluetooth() puts a deadline on
    // a write that would otherwise wait for room that may never come.
    let mode = if bluetooth { SND_PCM_NONBLOCK } else { 0 };

    let mut convert_to = 0;
    if bluetooth && config::main().get_int("bluetooth", "follow_track_rate", 0) == 0 {
        let sink = player::bluetooth_sink_rate();
        if sink > 0 && sink != sample_rate {
            convert_to = sink;
            crate::log_err!("audio: the headphones stay at {sink} Hz; the {sample_rate} Hz track is converted to it");
        }
    }

    // A close is not always instantaneous (EBUSY for a moment), and bluealsa
    // answers the same race with ENODEV/EIO/ETIMEDOUT while it re-acquires
    // the transport: eight seconds there, two on a card.
    let budget = if bluetooth && player::bluetooth_audio_active() { 160 } else { 40 };
    let mut result = Err(-EBUSY);
    let mut attempts = 0;
    while attempts < budget {
        result = if convert_to > 0 { open_bluetooth_at_rate(&device, convert_to, mode) } else { pcm_open(&device, mode) };
        let Err(err) = result else { break };
        let transient = err == -EBUSY
            || err == -EAGAIN
            || (bluetooth && [-ENODEV, -EIO, -ETIMEDOUT, -ECONNREFUSED].contains(&err));
        if !transient {
            break;
        }
        sleep_ms(50);
        attempts += 1;
    }

    // Headphones that walked out of range: the jack rather than nothing, and
    // the dead name dropped -- only when the radio agrees the sink is gone.
    if result.is_err() && device != player::DEFAULT_PCM {
        crate::log_err!(
            "audio: '{device}' would not open ({}); falling back to {}",
            errstr(*result.as_ref().err().unwrap() as i64),
            player::DEFAULT_PCM
        );
        result = pcm_open(player::DEFAULT_PCM, 0);
        if result.is_ok() && bluetooth && !player::bluetooth_audio_active() {
            player::set_output_device(None);
        }
    }
    let pcm = match result {
        Ok(p) => p,
        Err(err) => {
            crate::log_err!("Audio: Cannot open PCM device '{device}': {} (after {attempts} attempts)", errstr(err as i64));
            LAST_OPEN_ERR.store(err, Relaxed);
            return None;
        }
    };
    if attempts > 0 {
        crate::log_err!("audio[{}]: opening '{device}' took {attempts} attempts ({} ms)", now_ms(), attempts * 50);
    }
    configure(pcm, &device, channels, sample_rate, bits, bluetooth)
}

fn configure(pcm: Pcm, device: &str, channels: u32, sample_rate: u32, bits: u32, bluetooth: bool) -> Option<(Pcm, usize)> {
    let raw = pcm.raw;
    let hw = HwParams::new()?;
    let unsized_ = HwParams::new()?;
    let format = match bits {
        8 => SND_PCM_FORMAT_U8,
        16 => SND_PCM_FORMAT_S16_LE,
        24 => SND_PCM_FORMAT_S24_3LE,
        32 if pcm.takes_s24(32) => SND_PCM_FORMAT_S24_LE,
        32 => SND_PCM_FORMAT_S32_LE,
        _ => {
            crate::log_err!("Audio: Unsupported bits per sample: {bits}");
            return None;
        }
    };
    let mut dir: c_int = 0;
    let mut rate = sample_rate;
    let mut period = player::period_frames(
        sample_rate,
        device.starts_with("plughw:") || device.starts_with("hw:"),
        channels as usize * bits.div_ceil(8) as usize,
    );
    let buffer_time_ms = match FORCED_BUFFER_MS.load(Relaxed) {
        0 => config::main().get_int("audio", "buffer_time_ms", 0) as i32,
        ms => ms,
    };
    let deep_ok = crate::device::saver::enabled() && !bluetooth && buffer_time_ms <= 0;
    unsafe {
        snd_pcm_hw_params_any(raw, hw.0);
        snd_pcm_hw_params_set_access(raw, hw.0, SND_PCM_ACCESS_RW_INTERLEAVED);
        if snd_pcm_hw_params_set_format(raw, hw.0, format) < 0 {
            crate::log_err!("audio: format {} refused by the device", cstr(snd_pcm_format_name(format)));
            return None;
        }
        // Checked: a refused channel count is heard as a different piece of
        // audio, not as an error.
        if snd_pcm_hw_params_set_channels(raw, hw.0, channels) < 0 {
            let mut got = channels;
            snd_pcm_hw_params_set_channels_near(raw, hw.0, &mut got);
            crate::log_err!("audio: {channels} channel(s) refused, device settled on {got}");
        }
        // Exactly, not "near": the DAC follows the track. Near only when the
        // hardware truly cannot, and said in the log.
        if snd_pcm_hw_params_set_rate(raw, hw.0, rate, 0) < 0 {
            snd_pcm_hw_params_set_rate_near(raw, hw.0, &mut rate, &mut dir);
            crate::log_err!("audio: {sample_rate} Hz unavailable, device settled on {rate} Hz");
        }
        snd_pcm_hw_params_copy(unsized_.0, hw.0);

        // A deep buffer by frames (8 periods), or the stock player's sizing
        // in time when [audio] buffer_time_ms is set.
        if buffer_time_ms > 0 {
            let mut buffer_time = buffer_time_ms as c_uint * 1000;
            let mut period_time = buffer_time / 4;
            snd_pcm_hw_params_set_buffer_time_near(raw, hw.0, &mut buffer_time, &mut dir);
            snd_pcm_hw_params_set_period_time_near(raw, hw.0, &mut period_time, &mut dir);
            crate::log_err!("audio: stock-style sizing, buffer {buffer_time} us / period {period_time} us");
        } else {
            // The power-saving mode: room for 2.5 s, filled to the usual depth
            // until the queue is to go deep (deepbuf).
            let mut periods = if deep_ok {
                deepbuf::periods_for(period, sample_rate, player::PERIODS)
            } else {
                player::PERIODS
            };
            let mut p = period as snd_pcm_uframes_t;
            snd_pcm_hw_params_set_periods_near(raw, hw.0, &mut periods, &mut dir);
            snd_pcm_hw_params_set_period_size_near(raw, hw.0, &mut p, &mut dir);
        }
        let mut err = snd_pcm_hw_params(raw, hw.0);
        if err < 0 && deep_ok {
            // Refused (or out of memory) at the deep size: the usual one.
            crate::log_err!("audio: no deep buffer here ({}); the usual size", errstr(err as i64));
            snd_pcm_hw_params_copy(hw.0, unsized_.0);
            let mut periods = player::PERIODS;
            let mut p = period as snd_pcm_uframes_t;
            snd_pcm_hw_params_set_periods_near(raw, hw.0, &mut periods, &mut dir);
            snd_pcm_hw_params_set_period_size_near(raw, hw.0, &mut p, &mut dir);
            err = snd_pcm_hw_params(raw, hw.0);
        }

        // Out of memory is not a refusal of the format: the free memory is in
        // pieces. The page cache goes once, then half the buffer each time.
        let mut halvings = 0;
        while err == -ENOMEM
            && buffer_time_ms <= 0
            && halvings < PCM_NOMEM_HALVINGS
            && period / 2 >= player::PERIOD_FRAMES_MIN
        {
            if halvings == 0 {
                release_page_cache();
            }
            period /= 2;
            crate::log_err!("audio: no memory in the driver for the buffer; asking again with {period}-frame periods");
            snd_pcm_hw_params_copy(hw.0, unsized_.0);
            let mut periods = player::PERIODS;
            let mut p = period as snd_pcm_uframes_t;
            snd_pcm_hw_params_set_periods_near(raw, hw.0, &mut periods, &mut dir);
            snd_pcm_hw_params_set_period_size_near(raw, hw.0, &mut p, &mut dir);
            err = snd_pcm_hw_params(raw, hw.0);
            halvings += 1;
        }
        if err < 0 {
            crate::log_err!("Audio: Cannot apply HW parameters: {}", errstr(err as i64));
            LAST_OPEN_ERR.store(err, Relaxed);
            return None;
        }

        // What the hardware settled on: the answer to "is the DAC following
        // the track", with the device name to tell headphones from jack.
        let (mut ar, mut af, mut ac, mut rd): (c_uint, c_int, c_uint, c_int) = (0, SND_PCM_FORMAT_UNKNOWN, 0, 0);
        snd_pcm_hw_params_get_rate(hw.0, &mut ar, &mut rd);
        snd_pcm_hw_params_get_format(hw.0, &mut af);
        snd_pcm_hw_params_get_channels(hw.0, &mut ac);
        crate::log_err!(
            "audio[{}]: PCM open on '{device}': {ar} Hz {} {ac} ch (asked for {sample_rate} Hz / {bits} bit)",
            now_ms(),
            cstr(snd_pcm_format_name(af))
        );
    }

    // A seek measurement belongs to the stream it was taken on.
    probe().seek_at = None;
    if bluetooth {
        log_bluealsa_plugin();
    }

    // The write loop is driven by what ALSA settled on, not what was asked.
    let mut buffer_frames: snd_pcm_uframes_t = 0;
    unsafe {
        let mut actual: snd_pcm_uframes_t = 0;
        if snd_pcm_hw_params_get_period_size(hw.0, &mut actual, &mut dir) >= 0 && actual > 0 {
            period = actual as usize;
        }
        if snd_pcm_hw_params_get_buffer_size(hw.0, &mut buffer_frames) >= 0 && buffer_frames > 0 {
            let r = if rate > 0 { rate as usize } else { sample_rate as usize };
            crate::log_err!(
                "audio: buffer {buffer_frames} frames ({} ms), period {period} frames ({} ms)",
                buffer_frames as usize * 1000 / r,
                period * 1000 / r
            );
        }

        // A deep buffer is filled to the usual depth, which is then also
        // where the stream starts.
        let gate = deepbuf::Gate::new(buffer_frames as usize, player::PERIODS as usize * period);
        *GATE.lock().unwrap_or_else(|e| e.into_inner()) = (raw as usize, if gate.active() { gate } else { deepbuf::Gate::NONE });
        if gate.active() {
            crate::log_err!("audio: deep buffer ready, filled to {} frames until the queue goes deep", gate.normal);
        }
        let start_at = if gate.active() { gate.normal as snd_pcm_uframes_t } else { buffer_frames };

        // The stream starts on a full buffer: every start and restart gets
        // the whole buffer as reserve against a hiccup.
        let mut sw = std::ptr::null_mut();
        if snd_pcm_sw_params_malloc(&mut sw) >= 0 {
            if snd_pcm_sw_params_current(raw, sw) >= 0 {
                snd_pcm_sw_params_set_avail_min(raw, sw, period as snd_pcm_uframes_t);
                if start_at > 0 {
                    snd_pcm_sw_params_set_start_threshold(raw, sw, start_at);
                }
                snd_pcm_sw_params(raw, sw);
            }
            snd_pcm_sw_params_free(sw);
        }
    }
    log_pcm_chain(&pcm);
    PCM_DEVICE_OPEN.store(true, Relaxed);
    Some((pcm, period))
}

/// Which bluealsa plugin the loader mapped, with its size (the stock 4.1.1
/// and the 4.3.1 behave differently), said once.
fn log_bluealsa_plugin() {
    static SAID: AtomicBool = AtomicBool::new(false);
    if SAID.swap(true, Relaxed) {
        return;
    }
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return };
    if let Some(line) = maps.lines().find(|l| l.contains("/libasound_module_pcm_bluealsa.so")) {
        let path = line.rsplit(' ').next().unwrap_or("");
        match std::fs::metadata(path) {
            Ok(m) => crate::log_err!("audio: bluealsa plugin {path} ({} bytes)", m.len()),
            Err(_) => crate::log_err!("audio: bluealsa plugin {path}"),
        }
    }
}

/// The plugin chain behind an opened PCM, logged whenever it changes.
fn log_pcm_chain(pcm: &Pcm) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    unsafe {
        let mut out = std::ptr::null_mut();
        if snd_output_buffer_open(&mut out) < 0 {
            return;
        }
        let mut text = std::ptr::null_mut();
        if snd_pcm_dump(pcm.raw, out) >= 0 && snd_output_buffer_string(out, &mut text) > 0 && !text.is_null() {
            let s = cstr(text);
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if *last != s {
                s.lines().for_each(|l| crate::log_err!("audio: pcm | {l}"));
                *last = s;
            }
        }
        snd_output_close(out);
    }
}

/// On the device only: the kernel's page cache let go (clean copies of
/// files), so a driver allocating its buffer finds memory in larger pieces.
fn release_page_cache() {
    if cfg!(not(target_arch = "mips")) {
        return;
    }
    let buddy = |when: &str| {
        if let Ok(s) = std::fs::read_to_string("/proc/buddyinfo") {
            s.lines().for_each(|l| crate::log_err!("audio: free blocks {when} | {l}"));
        }
    };
    buddy("before");
    if std::fs::write("/proc/sys/vm/drop_caches", "1\n").is_ok() {
        crate::log_err!("audio: page cache released for the driver's buffer");
    }
    buddy("after");
}

// ---------------------------------------------------------------------------
// Waiting and writing
// ---------------------------------------------------------------------------

/// Wakes the playback thread out of its wait for room, so a pause, a seek or
/// a stop is acted on at once (an eventfd, set up by playback::init).
pub(crate) static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// How long a Bluetooth write may make no progress before the link is taken
/// for gone.
pub(crate) const BT_WRITE_STALL_MS: u32 = 2000;
const BT_POLL_FDS_MAX: usize = 8;
const BT_SPURIOUS_SLEEP_MS: u64 = 5;

/// One poll() per call, for a bluealsa PCM: 1 room, 0 none, < 0 error.
/// Not snd_pcm_wait(), whose loop spins at real-time priority whenever the
/// plugin's event fd or D-Bus connection is readable without room.
pub(crate) fn wait_bluetooth(pcm: &Pcm, timeout_ms: c_int) -> c_int {
    let Some(mut fds) = pcm.poll_fds(BT_POLL_FDS_MAX) else {
        sleep_ms(BT_SPURIOUS_SLEEP_MS);
        return 0;
    };
    let ready = unsafe { libc::poll(fds.as_mut_ptr().cast(), fds.len() as libc::nfds_t, timeout_ms) };
    if ready < 0 {
        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(EIO);
        return if e == EINTR { 0 } else { -e };
    }
    if ready == 0 {
        return 0;
    }
    match pcm.revents(&mut fds) {
        Err(e) => e,
        Ok(r) if r & (libc::POLLERR | libc::POLLNVAL) as u16 != 0 => -EIO,
        Ok(r) if r & libc::POLLOUT as u16 != 0 => 1,
        Ok(_) => {
            sleep_ms(BT_SPURIOUS_SLEEP_MS);
            0
        }
    }
}

// ---------------------------------------------------------------------------
// The deep buffer of the power-saving mode (deepbuf): the gate of the PCM
// opened last, and the frames taken back from it for the decoder to redo.
// ---------------------------------------------------------------------------

static GATE: Mutex<(usize, deepbuf::Gate)> = Mutex::new((0, deepbuf::Gate::NONE));
static REWOUND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Frames rewound out of the card since the last call: the decoder goes back
/// by as many.
pub(crate) fn take_rewound() -> usize {
    REWOUND.swap(0, Relaxed)
}

/// Sleeps up to `ms`, less when woken (a command, the end of the deep queue).
fn sleep_or_wake(ms: u64) {
    let wake = WAKE_FD.load(Relaxed);
    if wake < 0 {
        sleep_ms(ms.min(100));
        return;
    }
    let mut fd = pollfd { fd: wake, events: libc::POLLIN, revents: 0 };
    let r = unsafe { libc::poll((&mut fd as *mut pollfd).cast(), 1, ms.min(i32::MAX as u64) as c_int) };
    if r > 0 && fd.revents & libc::POLLIN != 0 {
        let mut count = 0u64;
        unsafe { libc::read(wake, (&mut count as *mut u64).cast(), 8) };
    }
}

/// The queue beyond the usual depth handed back: Some(frames) rewound.
fn trim(p: &Pcm, gate: &deepbuf::Gate) -> Option<usize> {
    let excess = gate.excess(p.delay()?.max(0) as usize);
    let can = unsafe { snd_pcm_rewindable(p.raw) };
    let k = (excess as i64).min(can as i64);
    if k <= 0 {
        return None;
    }
    let got = unsafe { snd_pcm_rewind(p.raw, k as snd_pcm_uframes_t) };
    crate::log_err!("audio[{}]: deep queue cut back by {got} of {excess} frames", now_ms());
    (got > 0).then_some(got as usize)
}

/// Before a block to a running stream with a deep buffer: waits for the queue
/// to come down to where the block belongs. Some(-EINTR) when the block is not
/// to be written now (a command, or the queue was cut back: the decoder must
/// first go back over the rewound frames); None to write it.
fn gate_wait(p: &Pcm, frames: usize, rate: u32, trims: bool) -> Option<i64> {
    loop {
        if !p.playing() || rate == 0 {
            return None;
        }
        let mut g = GATE.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 != p.raw as usize || !g.1.active() {
            return None;
        }
        if crate::device::saver::take_trim() && trims {
            let gate = g.1;
            drop(g);
            if let Some(k) = trim(p, &gate) {
                REWOUND.fetch_add(k, Relaxed);
                return Some(-EINTR as i64);
            }
            continue;
        }
        let queued = p.delay()?.max(0) as usize;
        let deepbuf::Step::Wait(n) = g.1.step(queued, frames, crate::device::saver::deep()) else { return None };
        drop(g);
        if super::playback::reader_should_abort() {
            return Some(-EINTR as i64);
        }
        sleep_or_wake((n as u64 * 1000 / rate as u64).clamp(1, deepbuf::DEEP_MS));
    }
}

/// snd_pcm_wait() that also returns, with 0, on a wake-up.
fn wait_or_wake(pcm: &Pcm, timeout_ms: c_int) -> c_int {
    let wake = WAKE_FD.load(Relaxed);
    let Some(mut fds) = (if wake >= 0 { pcm.poll_fds(8) } else { None }) else {
        return pcm.wait(timeout_ms);
    };
    let n = fds.len();
    fds.push(pollfd { fd: wake, events: libc::POLLIN, revents: 0 });
    let r = unsafe { libc::poll(fds.as_mut_ptr().cast(), fds.len() as libc::nfds_t, timeout_ms) };
    if r < 0 {
        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(EIO);
        return if e == EINTR { 0 } else { -e };
    }
    if fds[n].revents & libc::POLLIN != 0 {
        let mut count = 0u64;
        unsafe { libc::read(wake, (&mut count as *mut u64).cast(), 8) };
    }
    match pcm.revents(&mut fds[..n]) {
        Err(_) => -EIO,
        Ok(r) if r & (libc::POLLERR | libc::POLLNVAL) as u16 != 0 => -EIO,
        Ok(r) => (r & libc::POLLOUT as u16 != 0) as c_int,
    }
}

/// A whole block to a bluealsa PCM without ever blocking indefinitely: the
/// handle is non-blocking and the waiting is done here, with a deadline read
/// off the clock (a poll that says "room" against a write that takes nothing
/// must not become an endless spin).
fn write_bluetooth(pcm: &Pcm, buf: &[u8], frames: usize, frame_bytes: usize) -> i64 {
    let mut done = 0usize;
    let mut last_progress = now_ms();
    while done < frames {
        let n = pcm.writei(&buf[done * frame_bytes..], frames - done);
        if n > 0 {
            done += n as usize;
            last_progress = now_ms();
            continue;
        }
        if n < 0 && n != -EAGAIN as i64 {
            return if done > 0 { done as i64 } else { n };
        }
        // No room. A command waiting is a better reason to come back.
        if super::playback::reader_should_abort() {
            return if done > 0 { done as i64 } else { -EINTR as i64 };
        }
        let since = elapsed_ms(last_progress);
        if since >= BT_WRITE_STALL_MS {
            crate::log_err!("audio[{}]: the Bluetooth PCM has taken nothing for {since} ms: calling it lost", now_ms());
            return if done > 0 { done as i64 } else { -EIO as i64 };
        }
        let ready = wait_bluetooth(pcm, 100);
        if ready < 0 {
            return if done > 0 { done as i64 } else { ready as i64 };
        }
        if ready > 0 {
            sleep_ms(10); // told there is room by a poll the write contradicted
        }
    }
    done as i64
}

// ---------------------------------------------------------------------------
// The thread's priority follows the stream: real-time while it plays, the
// interface's level while it fills from empty or the device opens (busy
// waits in the driver a real-time caller would hold the core through).
// ---------------------------------------------------------------------------

const PLAYBACK_RT_PRIORITY: c_int = 10;
pub(crate) static PLAYBACK_RT: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_rt(on: bool) {
    if on == PLAYBACK_RT.load(Relaxed) {
        return;
    }
    let param = libc::sched_param { sched_priority: if on { PLAYBACK_RT_PRIORITY } else { 0 } };
    let policy = if on { libc::SCHED_RR } else { libc::SCHED_OTHER };
    if unsafe { libc::pthread_setschedparam(libc::pthread_self(), policy, &param) } == 0 {
        PLAYBACK_RT.store(on, Relaxed);
    }
}

struct Follow {
    pcm: usize,
    buffer: usize,
    filled: usize,
}

static FOLLOW: Mutex<Follow> = Mutex::new(Follow { pcm: 0, buffer: 0, filled: 0 });

/// Real-time while `pcm` plays; None is a device about to be opened. A whole
/// buffer written counts as playing whatever the state says.
pub(crate) fn follow(pcm: Option<&Pcm>) {
    let rt = {
        let mut f = FOLLOW.lock().unwrap_or_else(|e| e.into_inner());
        let key = pcm.map_or(0, |p| p.raw as usize);
        if key != f.pcm {
            f.pcm = key;
            f.filled = 0;
            f.buffer = pcm.and_then(Pcm::buffer_period).map_or(0, |(b, _)| b);
        }
        match pcm {
            None => false,
            Some(p) if p.playing() => {
                f.filled = 0;
                true
            }
            Some(_) => f.buffer > 0 && f.filled >= f.buffer,
        }
    };
    set_rt(rt);
}

fn wrote(pcm: &Pcm, frames: usize) {
    {
        let mut f = FOLLOW.lock().unwrap_or_else(|e| e.into_inner());
        if f.pcm == pcm.raw as usize && !pcm.playing() {
            f.filled += frames;
        }
    }
    follow(Some(pcm));
}

/// Counted for the health line.
pub(crate) static WRITE_RECOVERIES: AtomicU32 = AtomicU32::new(0);

/// Writes one block, recovering from what a real device throws: EPIPE
/// (underrun) prepare and rewrite, ESTRPIPE resume, anything else (EIO: the
/// route switched under the stream) closes and reopens route and device with
/// a growing backoff. Frames written, or negative once recovery failed;
/// `pcm` may be replaced or emptied.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_recover(
    pcm: &mut Option<Pcm>,
    buf: &[u8],
    frames: usize,
    channels: u32,
    rate: u32,
    bits: u32,
    period: &mut usize,
    s24: &mut Vec<i32>,
    trims: bool,
) -> i64 {
    let frame_bytes = channels as usize * (bits as usize / 8);
    for attempt in 0..8u64 {
        let Some(p) = pcm.as_ref() else { return -EIO as i64 };
        follow(Some(p));
        if let Some(r) = gate_wait(p, frames, rate, trims) {
            return r;
        }

        // Never write blind to a RUNNING stream: after a storm of underruns
        // this hardware can sit with a full buffer and a stopped clock. A
        // PREPARED stream cannot block (and polls nothing until started).
        let mut room = true;
        if p.playing() {
            room = false;
            let bt = p.is_bluetooth();
            let start = now_ms();
            while !room && elapsed_ms(start) < 2000 {
                if super::playback::reader_should_abort() {
                    return -EINTR as i64;
                }
                let r = if bt { wait_bluetooth(p, 100) } else { wait_or_wake(p, 100) };
                room = r != 0;
            }
        }
        let written = if !room {
            crate::log_err!("audio[{}]: buffer never free in 2 s: device wedged, rebuilding it", now_ms());
            -EIO as i64
        } else if p.is_bluetooth() {
            write_bluetooth(p, buf, frames, frame_bytes)
        } else if p.takes_s24(bits) {
            p.writei(s24_from_s32(s24, &buf[..frames * frame_bytes]), frames)
        } else {
            p.writei(buf, frames)
        };
        if written >= 0 {
            wrote(p, written as usize);
            return written;
        }
        WRITE_RECOVERIES.fetch_add(1, Relaxed);
        crate::log_err!("audio[{}]: write error: {} (recovery {})", now_ms(), errstr(written), attempt + 1);
        if written == -EPIPE as i64 {
            p.prepare();
            continue;
        }
        if written == -ESTRPIPE as i64 {
            let mut r = -EAGAIN;
            for _ in 0..20 {
                r = p.resume();
                if r != -EAGAIN {
                    break;
                }
                sleep_ms(100);
            }
            if r < 0 {
                p.prepare();
            }
            continue;
        }
        // Rebuild, route included: reopening without redoing the codec
        // routing leaves high-rate streams dead until a reboot.
        *pcm = None;
        PCM_DEVICE_OPEN.store(false, Relaxed);
        follow(None);
        sleep_ms((attempt + 1) * 150);
        alsa_controls::auto_set_output();
        match open_device(channels, rate, bits) {
            Some((np, nperiod)) => {
                *pcm = Some(np);
                *period = nperiod;
                crate::log_err!("audio[{}]: pcm reopened (recovery {})", now_ms(), attempt + 1);
            }
            None => return written, // it really is gone
        }
    }
    -EIO as i64
}

/// Mid-track jack change: between two writes, the only moment no stream is
/// live, the device is closed, the route applied and the device reopened.
pub(crate) fn reroute(pcm: &mut Option<Pcm>, channels: u32, rate: u32, bits: u32, period: &mut usize) -> bool {
    crate::log_err!("audio[{}]: jack changed, rerouting", now_ms());
    if let Some(p) = pcm.take() {
        p.drop_queue();
    }
    PCM_DEVICE_OPEN.store(false, Relaxed);
    follow(None);
    sleep_ms(150); // let the switch settle before the codec is poked
    alsa_controls::auto_set_output();
    match open_device(channels, rate, bits) {
        Some((p, per)) => {
            *pcm = Some(p);
            *period = per;
            true
        }
        None => false,
    }
}

/// Stops a stream for a pause and says how many bytes of decoded audio were
/// thrown away with it. Dropped, not paused: this driver does not survive
/// snd_pcm_pause(), and the stock player never pauses the hardware either.
pub(crate) fn pause_stop_stream(pcm: Option<&Pcm>, frame_bytes: usize) -> i64 {
    let Some(p) = pcm else { return 0 };
    let queued = p.delay().filter(|&q| q >= 0).unwrap_or(0);
    p.drop_queue();
    crate::log_err!("audio[{}]: paused (stream dropped, {queued} frames unplayed)", now_ms());
    queued * frame_bytes as i64
}

/// After a system suspend underneath a paused track: SUSPENDED undone, then
/// prepared for the next write.
pub(crate) fn restart_after_pause(pcm: &Pcm) {
    let st = pcm.state();
    if st == SND_PCM_STATE_SUSPENDED {
        let mut err = pcm.resume();
        let mut tries = 0;
        while err == -EAGAIN && tries < 10 {
            sleep_ms(100);
            err = pcm.resume();
            tries += 1;
        }
    }
    let err = pcm.prepare();
    crate::log_err!(
        "audio[{}]: restarting after pause (state {st}, prepare {})",
        now_ms(),
        if err < 0 { errstr(err as i64) } else { "ok".into() }
    );
}

/// What a seek does to the queue: a card drops and prepares; bluealsa is
/// left alone (a drop releases the A2DP transport and a prepare does not get
/// it back), unless it was dropped anyway.
pub(crate) fn seek_flush(pcm: &Pcm, already_dropped: bool) {
    if pcm.is_bluetooth() && !already_dropped {
        return;
    }
    pcm.drop_queue();
    pcm.prepare();
}

// ---------------------------------------------------------------------------
// Draining and gapless
// ---------------------------------------------------------------------------

const DRAIN_TIMEOUT_MS: u32 = 3000;
const DRAIN_STALL_MS: u32 = 200;
/// Less than the ~750 ms the card has queued, more than one tick of the timer
/// that advances the queue.
pub(crate) const GAPLESS_HOLD_MS: u64 = 600;
const BT_HOLD_MIN_QUEUE_MS: i64 = 120;

/// Plays out what the stream holds and comes back whatever happens: over
/// Bluetooth the drain is done here with a deadline (a link out of range
/// consumes nothing, and snd_pcm_drain would wait for ever).
pub(crate) fn drain_bounded(pcm: &Pcm) {
    if !pcm.is_bluetooth() {
        unsafe { snd_pcm_drain(pcm.raw) };
        return;
    }
    let (mut waited, mut stalled, mut previous) = (0u32, 0u32, -1i64);
    loop {
        let left = match pcm.delay() {
            Some(l) if l > 0 => l,
            _ => break,
        };
        // Gone as soon as it stops going down: at the end of a track over
        // A2DP the queue empties to within a period and simply stops.
        if previous >= 0 && left >= previous {
            stalled += 20;
        } else {
            stalled = 0;
        }
        previous = left;
        if stalled >= DRAIN_STALL_MS || waited >= DRAIN_TIMEOUT_MS {
            crate::log_err!(
                "audio[{}]: the Bluetooth PCM will not drain ({left} frames left after {waited} ms): letting it go",
                now_ms()
            );
            break;
        }
        sleep_ms(20);
        waited += 20;
    }
    pcm.drop_queue();
}

struct Held {
    pcm: Pcm,
    channels: u32,
    rate: u32,
    bits: u32,
    period: usize,
    device: String,
    route: i64,
    since: u32,
}

/// The PCM that stays open between tracks with its queue still playing, so
/// the next track appends to it. Under a lock: another thread can come to
/// close it (an external source claiming the device).
static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn held() -> std::sync::MutexGuard<'static, Option<Held>> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn gapless_holding() -> bool {
    held().is_some()
}

pub(crate) fn held_route() -> Option<i64> {
    held().as_ref().map(|h| h.route)
}

/// Closes the held PCM, letting it play out its tail (outside the lock).
pub(crate) fn gapless_release() {
    let Some(h) = held().take() else { return };
    crate::log_err!("audio[{}]: gapless: closing the held PCM after {} ms", now_ms(), elapsed_ms(h.since));
    if h.pcm.state() == SND_PCM_STATE_PREPARED {
        h.pcm.start();
    }
    drain_bounded(&h.pcm);
    drop(h);
    PCM_DEVICE_OPEN.store(false, Relaxed);
}

pub(crate) fn gapless_hold(pcm: Pcm, channels: u32, rate: u32, bits: u32, period: usize) {
    crate::log_err!("audio[{}]: gapless: holding the PCM ({channels} ch, {rate} Hz, {bits} bit)", now_ms());
    // The device this handle is really on, not the route: that may have
    // moved on already.
    let device = pcm.device().to_string();
    *held() = Some(Held {
        pcm,
        channels,
        rate,
        bits,
        period,
        device,
        route: alsa_controls::output_key(),
        since: now_ms(),
    });
}

/// A bluealsa handle can be held or taken back only while RUNNING with
/// enough queued (the transport never went idle) and still the output.
pub(crate) fn bt_hold_usable(pcm: &Pcm) -> bool {
    if pcm.state() != SND_PCM_STATE_RUNNING || player::output_device() != pcm.device() {
        return false;
    }
    let (Some(rate), Some(queued)) = (pcm.rate(), pcm.delay()) else { return false };
    queued >= rate as i64 * BT_HOLD_MIN_QUEUE_MS / 1000
}

/// The held PCM when it is the one needed; on any mismatch it is closed and
/// None returned.
pub(crate) fn gapless_take(channels: u32, rate: u32, bits: u32) -> Option<(Pcm, usize)> {
    let device = player::output_device();
    let route = alsa_controls::output_key();
    let h = {
        let mut g = held();
        let h = g.as_ref()?;
        if (h.channels, h.rate, h.bits) != (channels, rate, bits) || h.device != device || h.route != route {
            crate::log_err!(
                "audio[{}]: gapless: different format ({channels}/{rate}/{bits} against {}/{}/{}), reopening",
                now_ms(),
                h.channels,
                h.rate,
                h.bits
            );
            drop(g);
            gapless_release();
            return None;
        }
        g.take()?
    };
    if h.pcm.is_bluetooth() && !bt_hold_usable(&h.pcm) {
        crate::log_err!("audio[{}]: gapless: the Bluetooth queue ran low or the stream stopped, reopening", now_ms());
        *held() = Some(h);
        gapless_release();
        return None;
    }
    crate::log_err!(
        "audio[{}]: gapless: reusing the open PCM, the next track came {} ms after the end",
        now_ms(),
        elapsed_ms(h.since)
    );
    Some((h.pcm, h.period))
}

// ---------------------------------------------------------------------------
// Bluetooth probes: how long a track takes to start coming out, and how much
// is queued after a seek. One line each, bluealsa only.
// ---------------------------------------------------------------------------

const BT_SEEK_PROBE_MS: u32 = 1500;
const BT_START_GIVEUP_MS: u32 = 5000;
const BT_START_FLOW_MS: u32 = 2000;

pub(crate) struct Probe {
    pub seek_at: Option<u32>,
    start_at: Option<u32>,
    flow_at: Option<u32>,
    said: bool,
    frames: i64,
}

static PROBE: Mutex<Probe> = Mutex::new(Probe { seek_at: None, start_at: None, flow_at: None, said: false, frames: 0 });

pub(crate) fn probe() -> std::sync::MutexGuard<'static, Probe> {
    PROBE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The A2DP stream state as bluez has it: only bluez knows whether the
/// stream the frames are encoded into is active.
fn bt_streams_text() -> String {
    match player::hooks().bluetooth_a2dp_streams.and_then(|f| f()) {
        Some((s, age)) if !s.is_empty() => format!("; A2DP stream {s} (read {age} ms ago)"),
        _ => String::new(),
    }
}

fn request_streams() {
    if let Some(f) = player::hooks().bluetooth_request_a2dp_streams {
        f();
    }
}

pub(crate) fn bt_start_probe_arm(pcm: &Pcm) {
    let mut p = probe();
    p.start_at = pcm.is_bluetooth().then(now_ms);
    p.flow_at = None;
    p.said = false;
    p.frames = 0;
    if p.start_at.is_some() {
        drop(p);
        request_streams();
    }
}

pub(crate) fn bt_start_probe_note(pcm: &Pcm, written: i64, rate: u32) {
    let mut p = probe();
    let Some(start) = p.start_at else { return };
    if written > 0 {
        p.frames += written;
    }
    let now = now_ms();
    let elapsed = now.wrapping_sub(start);
    if p.said {
        if p.flow_at.is_some_and(|at| now.wrapping_sub(at) < u32::MAX / 2) {
            p.flow_at = None;
            let queued = pcm.delay().unwrap_or(-1);
            // Written minus queued is what the encoder has taken: against the
            // real time elapsed, whether anything consumes the stream.
            let taken = p.frames - queued.max(0);
            let realtime = (rate as f64 * elapsed as f64 / 1000.0) as i64;
            let frames = p.frames;
            drop(p);
            crate::log_err!(
                "audio[{now}]: {elapsed} ms after the start: {frames} frames written, {queued} queued, {taken} taken out of {realtime} of real time{}",
                bt_streams_text()
            );
        }
        return;
    }
    let state = pcm.state();
    if state == SND_PCM_STATE_RUNNING {
        p.said = true;
        p.flow_at = Some(now.wrapping_add(BT_START_FLOW_MS));
        let frames = p.frames;
        drop(p);
        request_streams(); // an answer from after the start for the line above
        crate::log_err!("audio[{now}]: the track started coming out after {elapsed} ms ({frames} frames written)");
    } else if elapsed >= BT_START_GIVEUP_MS {
        p.said = true;
        let frames = p.frames;
        drop(p);
        crate::log_err!(
            "audio[{now}]: after {elapsed} ms the track has still not come out (state {}, {frames} frames written){}",
            pcm.state_name(),
            bt_streams_text()
        );
    }
}

pub(crate) fn bt_seek_probe_arm(pcm: &Pcm) {
    probe().seek_at = pcm.is_bluetooth().then(|| now_ms().wrapping_add(BT_SEEK_PROBE_MS));
}

pub(crate) fn bt_seek_probe_report(pcm: &Pcm) {
    let mut p = probe();
    let Some(at) = p.seek_at else { return };
    if now_ms().wrapping_sub(at) > u32::MAX / 2 {
        return; // not yet
    }
    p.seek_at = None;
    drop(p);
    crate::log_err!(
        "audio[{}]: {BT_SEEK_PROBE_MS} ms after the seek the Bluetooth queue is {} frames (state {})",
        now_ms(),
        pcm.delay().unwrap_or(-1),
        pcm.state_name()
    );
}

// ---------------------------------------------------------------------------
// Health: a line every ten seconds while a track plays -- the share of the
// core the playback thread used and where (read+decode, effects, ALSA), the
// write recoveries, MemAvailable, and the core over the same span.
// ---------------------------------------------------------------------------

const HEALTH_PERIOD_MS: u32 = 10000;
const HEALTH_PERIOD_DARK_MS: u32 = 300_000;

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Read = 0,
    Effects = 1,
    Write = 2,
}

pub(crate) struct Health {
    at: u32,
    cpu_ns: i64,
    recoveries: u32,
    stage_ns: [i64; 3],
    lap_ns: i64,
    sys: Option<(i64, i64)>,
    ui_ticks: i64,
    bluealsa_ticks: i64,
}

fn thread_cpu_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return 0;
    }
    ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
}

fn mem_available_kb() -> i64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("MemAvailable:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(-1)
}

/// (all ticks, idle + iowait) from the "cpu" line of /proc/stat.
fn system_ticks() -> Option<(i64, i64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<i64> = s.lines().next()?.strip_prefix("cpu ")?.split_whitespace().take(8).filter_map(|x| x.parse().ok()).collect();
    (v.len() >= 4).then(|| (v.iter().sum(), v[3] + v.get(4).copied().unwrap_or(0)))
}

/// utime + stime of a /proc/.../stat file, counted from the last ')'.
fn stat_ticks(path: &str) -> i64 {
    let Ok(s) = std::fs::read_to_string(path) else { return -1 };
    let Some(i) = s.rfind(')') else { return -1 };
    let f: Vec<&str> = s[i + 1..].split_whitespace().collect();
    match (f.get(11).and_then(|x| x.parse::<i64>().ok()), f.get(12).and_then(|x| x.parse::<i64>().ok())) {
        (Some(u), Some(k)) => u + k,
        _ => -1,
    }
}

static BLUEALSA_PID: AtomicI32 = AtomicI32::new(0);

fn pid_is_bluealsa(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c == "bluealsa\n")
}

fn bluealsa_ticks() -> i64 {
    let mut pid = BLUEALSA_PID.load(Relaxed);
    if pid <= 0 || !pid_is_bluealsa(pid) {
        pid = std::fs::read_dir("/proc")
            .ok()
            .and_then(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
                    .find(|&p| p > 0 && pid_is_bluealsa(p))
            })
            .unwrap_or(0);
        BLUEALSA_PID.store(pid, Relaxed);
        if pid <= 0 {
            return -1;
        }
    }
    stat_ticks(&format!("/proc/{pid}/stat"))
}

/// The interface runs on the main thread, whose tid is the pid.
fn interface_ticks() -> i64 {
    stat_ticks(&format!("/proc/self/task/{}/stat", std::process::id()))
}

fn percent(before: i64, after: i64, total: i64) -> i64 {
    if before < 0 || after < 0 || total <= 0 {
        -1
    } else {
        (after - before) * 100 / total
    }
}

impl Health {
    pub fn new() -> Health {
        let cpu = thread_cpu_ns();
        Health {
            at: now_ms(),
            cpu_ns: cpu,
            recoveries: WRITE_RECOVERIES.load(Relaxed),
            stage_ns: [0; 3],
            lap_ns: cpu,
            sys: system_ticks(),
            ui_ticks: interface_ticks(),
            bluealsa_ticks: if player::output_is_bluetooth() { bluealsa_ticks() } else { -1 },
        }
    }

    /// At the top of a turn; lap() after each stage.
    pub fn mark(&mut self) {
        self.lap_ns = thread_cpu_ns();
    }

    pub fn lap(&mut self, stage: Stage) {
        let now = thread_cpu_ns();
        self.stage_ns[stage as usize] += now - self.lap_ns;
        self.lap_ns = now;
    }

    /// After every write. A window stretched by a pause is restarted, not
    /// reported.
    pub fn tick(&mut self, rate: u32, out_rate: u32, bits: u32) {
        let now = now_ms();
        let span = now.wrapping_sub(self.at);
        // Dark in the power-saving mode: a line every few minutes, not a
        // write to the card's log every 10 s.
        let period = if crate::device::saver::dark() { HEALTH_PERIOD_DARK_MS } else { HEALTH_PERIOD_MS };
        if span < period {
            return;
        }
        if span < 2 * period {
            let pm = |ns: i64| ns / 1000 / span as i64;
            let all = pm(thread_cpu_ns() - self.cpu_ns);
            let [rd, fx, wr] = self.stage_ns.map(pm);
            let to = if out_rate != rate { format!(" ({out_rate} Hz out)") } else { String::new() };
            crate::log_err!(
                "audio[{now}]: {} s at {rate} Hz{to} / {bits} bit: playback thread {}.{}% of the core (read+decode {}.{}%, effects {}.{}%, ALSA write {}.{}%), {} write recoveries, MemAvailable {} kB",
                span / 1000,
                all / 10,
                all % 10,
                rd / 10,
                rd % 10,
                fx / 10,
                fx % 10,
                wr / 10,
                wr % 10,
                WRITE_RECOVERIES.load(Relaxed).wrapping_sub(self.recoveries),
                mem_available_kb()
            );
            if let (Some((t0, i0)), Some((t1, i1))) = (self.sys, system_ticks()) {
                if t1 > t0 {
                    let dt = t1 - t0;
                    let ba = if self.bluealsa_ticks >= 0 { percent(self.bluealsa_ticks, bluealsa_ticks(), dt) } else { -1 };
                    let ba = if ba >= 0 { format!(", bluealsa {ba}%") } else { String::new() };
                    crate::log_err!(
                        "audio[{now}]: the core over the same span: idle {}%, interface {}%{ba}",
                        (i1 - i0) * 100 / dt,
                        percent(self.ui_ticks, interface_ticks(), dt)
                    );
                }
            }
        }
        *self = Health::new();
    }
}
