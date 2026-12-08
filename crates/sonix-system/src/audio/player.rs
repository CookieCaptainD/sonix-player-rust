//! `src/system/audio/audio.c`, the part that is the same everywhere: the
//! commands the interface sends, the state the playback thread reports, and
//! the per-sample arithmetic (fade, chunk sizing). The thread, the ALSA side
//! and the external sources are in `playback`, `pcm` and `external`
//! (Linux only); elsewhere the commands are accepted and nothing plays.

// What only the Linux thread uses is dead elsewhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::eq::{self, balance, crossfeed, mono, soundfield};
use super::replaygain;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    None,
    Play,
    Pause,
    Resume,
    Stop,
}

/// What the format line and the details page show about the stream.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamInfo {
    pub sample_rate: u32,
    pub channels: u32,
    /// Source bit depth (16/24/32).
    pub bits: u32,
    /// 64/128/256 for DSD, 0 otherwise: a DSD track's identity is its
    /// multiple, not what the carrier looks like.
    pub dsd_multiple: u32,
    pub bitrate_kbps: u32,
    pub lossy: bool,
    /// The decoder's name; empty for the WAV path (named by its extension).
    pub codec: String,
}

pub(crate) struct State {
    pub command: Command,
    pub status: Status,
    pub path: String,
    play_request: bool,
    /// One automatic track retry per play request.
    pub write_fail_retry_used: bool,
    /// A system suspend leaves an open stream SUSPENDED; the thread puts it
    /// back on its feet when it sees this.
    pub resume_recover_pending: bool,
    /// Fresh restart after mem: path and position saved by the freeze, turned
    /// into a play_at by the next resume.
    pub restart_fresh: Option<(String, f64)>,
    pub stop_thread: bool,
    pub seek_request: bool,
    pub seek_target: f64,
    /// A track played through to its end; consumed by take_completion().
    pub track_completed: bool,
    pub current: f64,
    /// Where the bar was when the track was paused: the rewind over the
    /// unheard buffer must not move it backwards. Negative: no floor.
    pub floor: f64,
    pub total: f64,
    pub speed: f64,
    pub stream: StreamInfo,
}

impl State {
    pub fn play_request(&self) -> bool {
        self.play_request
    }

    /// Also mirrored lock-free, for quiet_ms() and the watchdog.
    pub fn set_play_request(&mut self, on: bool) {
        self.play_request = on;
        PLAY_REQUEST.store(on, Relaxed);
        PLAY_REQUEST_MS.store(if on { now_ms().max(1) } else { 0 }, Relaxed);
    }

    /// Marks the end of a track's routine -- unless another track is already
    /// queued, whose PLAYING must not be overwritten.
    pub fn mark_stopped_unless_replaced(&mut self) {
        if !self.play_request {
            self.status = Status::Stopped;
        }
    }

    /// The position to report for a file being opened: where a waiting seek
    /// will put it, or 0.
    pub fn opening_position(&self) -> f64 {
        if self.seek_request && self.seek_target > 0.0 {
            self.seek_target
        } else {
            0.0
        }
    }

    /// The position after a block went out, unless a seek arrived meanwhile.
    pub fn report_position(&mut self, seconds: f64) {
        if !self.seek_request {
            self.current = seconds;
        }
    }

    /// A command is waiting that outranks whatever the thread is doing.
    pub fn should_abort(&self) -> bool {
        self.command != Command::Play || self.play_request || self.stop_thread || self.seek_request
    }

    pub fn stop_now(&mut self) {
        self.command = Command::Stop;
        self.status = Status::Stopped;
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    command: Command::None,
    status: Status::Stopped,
    path: String::new(),
    play_request: false,
    write_fail_retry_used: false,
    resume_recover_pending: false,
    restart_fresh: None,
    stop_thread: false,
    seek_request: false,
    seek_target: -1.0,
    track_completed: false,
    current: 0.0,
    floor: -1.0,
    total: 0.0,
    speed: 1.0,
    stream: StreamInfo {
        sample_rate: 0,
        channels: 0,
        bits: 0,
        dsd_multiple: 0,
        bitrate_kbps: 0,
        lossy: false,
        codec: String::new(),
    },
});
pub(crate) static COND: Condvar = Condvar::new();

pub(crate) fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// Read without the lock (each a word wide): the watchdog and the waveform
// worker must never wait on the playback thread.
static PLAY_REQUEST: AtomicBool = AtomicBool::new(false);
static PLAY_REQUEST_MS: AtomicU32 = AtomicU32::new(0);
pub(crate) static TRACK_STARTING: AtomicBool = AtomicBool::new(false);
pub(crate) static PCM_OPENING: AtomicBool = AtomicBool::new(false);
pub(crate) static QUIET_SINCE_MS: AtomicU32 = AtomicU32::new(0);
/// The playback thread (or an external source) holds an open PCM.
pub(crate) static PCM_DEVICE_OPEN: AtomicBool = AtomicBool::new(false);
/// play_file() is running, paused included: the track context (decoder,
/// open file) only dies when it returns.
pub(crate) static CONTEXT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Raised by the suspend path: close the gapless PCM now.
pub(crate) static HOLD_FLUSH_REQUEST: AtomicBool = AtomicBool::new(false);
/// The metronome waits for the output a paused track still holds.
pub(crate) static PAUSED_RELEASE_WANTED: AtomicBool = AtomicBool::new(false);
pub(crate) static LOOP_TURNS: AtomicU32 = AtomicU32::new(0);
static FADE_ENABLED: AtomicBool = AtomicBool::new(false);
static FADE_SECS: AtomicI32 = AtomicI32::new(3);
static BIT_PERFECT: AtomicBool = AtomicBool::new(false);
static GAPLESS: AtomicBool = AtomicBool::new(false);
static COMPLETION_HOOK: Mutex<Option<fn()>> = Mutex::new(None);

/// Millisecond clock for the log lines and the timeouts, wrapping (mips32 has
/// no 64-bit atomics); differences are taken with `elapsed_ms`.
pub(crate) fn now_ms() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

pub(crate) fn elapsed_ms(since: u32) -> u32 {
    now_ms().wrapping_sub(since)
}

/// The modules audio.c calls that are not ported yet (bluetooth).
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// bluetooth_sink_rate: the rate the A2DP stream runs at, 0 unknown.
    pub bluetooth_sink_rate: Option<fn() -> u32>,
    /// bluetooth_audio_active: a sink is connected.
    pub bluetooth_audio_active: Option<fn() -> bool>,
    /// bluetooth_a2dp_streams: bluez's stream states and the answer's age.
    pub bluetooth_a2dp_streams: Option<fn() -> Option<(String, i32)>>,
    pub bluetooth_request_a2dp_streams: Option<fn()>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks {
    bluetooth_sink_rate: None,
    bluetooth_audio_active: None,
    bluetooth_a2dp_streams: None,
    bluetooth_request_a2dp_streams: None,
});

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

pub(crate) fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn bluetooth_sink_rate() -> u32 {
    hooks().bluetooth_sink_rate.map_or(0, |f| f())
}

pub(crate) fn bluetooth_audio_active() -> bool {
    hooks().bluetooth_audio_active.is_some_and(|f| f())
}

fn wake() {
    #[cfg(target_os = "linux")]
    super::playback::wake();
}

fn gapless_holding() -> bool {
    #[cfg(target_os = "linux")]
    return super::pcm::gapless_holding();
    #[cfg(not(target_os = "linux"))]
    false
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Common to the three ways of starting a track. Both halves of a start with
/// a seek are set under one hold of the lock, or the thread could push the
/// first second out before the seek reached it.
fn request(path: &str, command: Command, start_secs: f64) {
    let mut st = lock();
    st.restart_fresh = None; // an explicit play beats the armed restart
    st.path = path.to_string();
    st.set_play_request(true);
    st.write_fail_retry_used = false;
    st.command = command;
    st.status = if command == Command::Pause { Status::Paused } else { Status::Playing };
    st.seek_request = start_secs > 0.0;
    st.seek_target = if start_secs > 0.0 { start_secs } else { -1.0 };
    // Zeroed now, not when the thread opens the file: stale values make the
    // bar jump back to where the previous track was.
    st.current = start_secs.max(0.0);
    st.floor = -1.0;
    st.total = 0.0;
    st.stream = StreamInfo::default();
    st.track_completed = false;
    COND.notify_all();
    drop(st);
    wake(); // a paused thread waits on its nudge, not on COND
}

pub fn play(path: &str) {
    crate::log_err!("audio[{}]: play requested '{path}'", now_ms());
    super::alsa_controls::volume_safety_enforce_active();
    request(path, Command::Play, 0.0);
}

/// An audiobook picked up where it was left.
pub fn play_at(path: &str, start_secs: f64) {
    crate::log_err!("audio[{}]: play requested '{path}' from {start_secs:.1} s", now_ms());
    super::alsa_controls::volume_safety_enforce_active();
    request(path, Command::Play, start_secs);
}

/// The boot-time restore: comes up PAUSED at `start_secs`, nothing heard
/// until play is pressed.
pub fn play_paused(path: &str, start_secs: f64) {
    crate::log_err!("audio[{}]: restore requested '{path}' at {start_secs:.1} s (paused)", now_ms());
    super::alsa_controls::volume_safety_enforce_active();
    request(path, Command::Pause, start_secs);
}

pub fn pause() {
    crate::log_info!("pausing");
    {
        let mut st = lock();
        st.command = Command::Pause;
        // The intent is the truth until the thread catches up: a second tap in
        // the meantime must ask for a resume.
        st.status = Status::Paused;
    }
    wake();
}

pub fn resume() {
    let fresh = {
        let mut st = lock();
        st.restart_fresh.take().filter(|(p, _)| !p.is_empty())
    };
    // The track context was killed before mem: "resume" rebuilds everything.
    if let Some((path, pos)) = fresh {
        crate::log_err!("audio: resume after mem -> fresh start of '{path}' at {pos:.1} s");
        play_at(&path, pos);
        return;
    }
    crate::log_info!("resuming");
    {
        let mut st = lock();
        st.command = Command::Resume;
        if st.status == Status::Paused {
            st.status = Status::Playing;
        }
    }
    wake();
}

pub fn stop() {
    crate::log_info!("stopping");
    {
        let mut st = lock();
        st.stop_now();
        st.seek_request = false;
        st.seek_target = -1.0;
        st.track_completed = false; // a deliberate stop is not a completion
    }
    wake();
}

pub fn seek(seconds: f64) {
    crate::log_info!("seeking to {seconds:.2} seconds");
    {
        let mut st = lock();
        st.current = seconds; // the bar follows the finger
        st.floor = -1.0;
        if let Some((_, pos)) = st.restart_fresh.as_mut() {
            *pos = seconds; // no context to take it: the restart moves instead
        } else {
            st.seek_target = seconds;
            st.seek_request = true;
        }
    }
    wake();
}

pub fn status() -> Status {
    lock().status
}

pub fn take_completion() -> bool {
    std::mem::take(&mut lock().track_completed)
}

pub fn current_file() -> String {
    lock().path.clone()
}

/// (current, total) in seconds; the pause floor applies until playback has
/// caught up with it.
pub fn progress() -> (f64, f64) {
    let mut st = lock();
    let mut current = st.current;
    if st.floor >= 0.0 {
        if current >= st.floor {
            st.floor = -1.0;
        } else {
            current = st.floor;
        }
    }
    (current, st.total)
}

pub fn stream_info() -> StreamInfo {
    lock().stream.clone()
}

/// Applied on the next block, without a gap.
pub fn set_speed(factor: f64) {
    lock().speed = factor;
}

pub fn speed() -> f64 {
    lock().speed
}

pub fn set_completion_hook(hook: Option<fn()>) {
    *COMPLETION_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

pub(crate) fn completion_hook() -> Option<fn()> {
    *COMPLETION_HOOK.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn device_is_open() -> bool {
    PCM_DEVICE_OPEN.load(Relaxed)
}

/// How long nothing has been started or opened, -1 while something is.
pub fn quiet_ms() -> i64 {
    if PLAY_REQUEST.load(Relaxed) || TRACK_STARTING.load(Relaxed) || PCM_OPENING.load(Relaxed) {
        return -1;
    }
    elapsed_ms(QUIET_SINCE_MS.load(Relaxed)) as i64
}

/// How long the pending play request has waited, 0 without one. Lock-free:
/// the case the watchdog exists for is the thread not coming back.
pub fn play_request_age_ms() -> i64 {
    let at = PLAY_REQUEST_MS.load(Relaxed);
    if !PLAY_REQUEST.load(Relaxed) || at == 0 {
        return 0;
    }
    elapsed_ms(at) as i64
}

pub fn notify_resume() {
    lock().resume_recover_pending = true;
    wake();
}

pub fn playback_context_active() -> bool {
    CONTEXT_ACTIVE.load(Relaxed)
}

/// One per turn of a decode loop: racing is a spin, standing still a thread
/// stuck in a call.
pub fn loop_turns() -> u32 {
    LOOP_TURNS.load(Relaxed)
}

/// Everything down before mem: no ALSA object may exist while the SoC stops.
/// Forces the gapless PCM closed and waits, with a cap.
pub fn suspend_quiesce(timeout_ms: u32) -> bool {
    HOLD_FLUSH_REQUEST.store(true, Relaxed);
    {
        let _st = lock();
        COND.notify_all();
    }
    wake();
    let clean = || !PCM_DEVICE_OPEN.load(Relaxed) && !gapless_holding();
    let mut waited = 0;
    while waited < timeout_ms {
        if clean() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        waited += 20;
    }
    clean()
}

/// The real freeze for mem: a STOP, a wait for the track context to be dead,
/// and "next play = fresh restart" armed with the path and position. The
/// state stays PAUSED when there was a track, so play reads as "resume".
pub fn suspend_freeze(timeout_ms: u32) -> bool {
    let (was_paused, path, pos, total) = {
        let mut st = lock();
        let saved = (st.status == Status::Paused, st.path.clone(), st.current, st.total);
        st.stop_now();
        st.seek_request = false;
        st.seek_target = -1.0;
        st.track_completed = false;
        HOLD_FLUSH_REQUEST.store(true, Relaxed);
        COND.notify_all();
        saved
    };
    wake();
    let clean = || !CONTEXT_ACTIVE.load(Relaxed) && !PCM_DEVICE_OPEN.load(Relaxed) && !gapless_holding();
    let mut waited = 0;
    while !clean() && waited <= timeout_ms {
        std::thread::sleep(std::time::Duration::from_millis(20));
        waited += 20;
    }
    if !clean() {
        crate::log_err!(
            "audio: freeze failed (context={} pcm={} gapless={})",
            CONTEXT_ACTIVE.load(Relaxed) as i32,
            PCM_DEVICE_OPEN.load(Relaxed) as i32,
            gapless_holding() as i32
        );
        return false;
    }
    if was_paused && !path.is_empty() {
        let mut st = lock();
        st.restart_fresh = Some((path.clone(), pos));
        st.status = Status::Paused;
        st.path = path.clone();
        st.current = pos;
        st.total = total;
        crate::log_err!("audio: frozen while paused: '{path}' at {pos:.1} s, fresh restart armed");
    } else {
        crate::log_err!("audio: frozen while stopped");
    }
    true
}

// ---------------------------------------------------------------------------
// Where the sound goes. A lock of its own: the device is opened at points
// where the state lock is held.
// ---------------------------------------------------------------------------

pub(crate) const DEFAULT_PCM: &str = "default";
static OUTPUT_PCM: Mutex<String> = Mutex::new(String::new());

pub fn set_output_device(pcm: Option<&str>) {
    let after = pcm.filter(|p| !p.is_empty()).unwrap_or(DEFAULT_PCM).to_string();
    let before = std::mem::replace(&mut *OUTPUT_PCM.lock().unwrap_or_else(|e| e.into_inner()), after.clone());
    let before = if before.is_empty() { DEFAULT_PCM.to_string() } else { before };
    // Only when it really moved: this line answers "did the sound stop going
    // to the headphones, or stop coming out of them".
    if before != after {
        crate::log_err!("audio[{}]: the output moves from '{before}' to '{after}'", now_ms());
    }
}

pub fn output_device() -> String {
    let d = OUTPUT_PCM.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if d.is_empty() {
        DEFAULT_PCM.to_string()
    } else {
        d
    }
}

pub fn output_is_bluetooth() -> bool {
    output_device().starts_with("bluealsa")
}

// ---------------------------------------------------------------------------
// Fade, bit-perfect, gapless
// ---------------------------------------------------------------------------

pub fn set_fade(enabled: bool, seconds: i32) {
    let seconds = seconds.clamp(1, 12);
    FADE_ENABLED.store(enabled, Relaxed);
    FADE_SECS.store(seconds, Relaxed);
    crate::log_err!("audio: fade {} ({seconds} s)", if enabled { "on" } else { "off" });
}

pub fn fade() -> (bool, i32) {
    (FADE_ENABLED.load(Relaxed), FADE_SECS.load(Relaxed))
}

pub(crate) fn fade_enabled() -> bool {
    FADE_ENABLED.load(Relaxed)
}

/// 0..1024 (Q10) for a position in the track: the last seconds ramp down,
/// the first ramp up -- back to back, a cross-fade.
pub(crate) fn fade_gain_q10(pos_secs: f64, total_secs: f64) -> i32 {
    if !FADE_ENABLED.load(Relaxed) {
        return 1024;
    }
    fade_gain_for(pos_secs, total_secs, FADE_SECS.load(Relaxed) as f64)
}

fn fade_gain_for(pos: f64, total: f64, span: f64) -> i32 {
    let mut gain = 1024;
    if pos < span {
        gain = gain.min(((pos / span) * 1024.0) as i32);
    }
    if total > span * 2.0 && pos > total - span {
        let left = total - pos;
        gain = gain.min(if left > 0.0 { ((left / span) * 1024.0) as i32 } else { 0 });
    }
    gain.clamp(0, 1024)
}

pub(crate) fn fade_apply_s16(samples: &mut [i16], gain: i32) {
    if gain < 1024 {
        samples.iter_mut().for_each(|s| *s = ((*s as i32 * gain) >> 10) as i16);
    }
}

pub(crate) fn fade_apply_s32(samples: &mut [i32], gain: i32) {
    if gain < 1024 {
        samples.iter_mut().for_each(|s| *s = ((*s as i64 * gain as i64) >> 10) as i32);
    }
}

/// Samples reach the output as decoded: no effect, no fade. Bluetooth is left
/// out: the link has a rate and codec of its own whatever is sent.
pub fn set_bit_perfect(on: bool) {
    BIT_PERFECT.store(on, Relaxed);
    crate::log_info!("audio: bit-perfect {}", if on { "on" } else { "off" });
}

pub fn bit_perfect() -> bool {
    BIT_PERFECT.load(Relaxed)
}

pub(crate) fn pure_now() -> bool {
    BIT_PERFECT.load(Relaxed) && !output_is_bluetooth()
}

pub fn set_gapless(enabled: bool) {
    GAPLESS.store(enabled, Relaxed);
    crate::log_info!("audio: gapless {}", if enabled { "on" } else { "off" });
}

pub fn gapless() -> bool {
    GAPLESS.load(Relaxed)
}

/// The chain in its order: ReplayGain (a correction to the source level), the
/// EQ, the stereo width, crossfeed (pulls back inside the head what soundfield
/// widened), mono, and balance last -- what reaches each ear.
pub(crate) fn effects_s16(buf: &mut [i16], channels: usize, rate: i32) {
    replaygain::process(buf);
    eq::process(buf, channels, rate);
    soundfield::process(buf, channels);
    crossfeed::process(buf, channels, rate);
    mono::process(buf, channels);
    balance::process(buf, channels);
}

pub(crate) fn effects_s32(buf: &mut [i32], channels: usize, rate: i32) {
    replaygain::process_s32(buf);
    eq::process_s32(buf, channels, rate);
    soundfield::process_s32(buf, channels);
    crossfeed::process_s32(buf, channels, rate);
    mono::process_s32(buf, channels);
    balance::process_s32(buf, channels);
}

// ---------------------------------------------------------------------------
// Sizing
// ---------------------------------------------------------------------------

/// How long a period should last above 96 kHz, and its ceiling.
const PERIOD_TARGET_MS: usize = 90;
pub(crate) const PERIOD_FRAMES_MAX: usize = 32768;
/// 23 ms at 44.1 kHz, the stock player's size.
pub(crate) const PERIOD_FRAMES_MIN: usize = 1024;
/// The most a USB DAC's buffer is asked to take up to 192 kHz: snd-usb-audio
/// allocates it at every open, out of 56 MB for everything.
const USB_BUFFER_MAX_BYTES: usize = 512 * 1024;
pub(crate) const PERIODS: u32 = 8;
/// One turn of the decode loop handles about this much audio.
const CHUNK_TARGET_MS: usize = 90;
/// A decimated turn, in the track's frames, is held to this much audio: the
/// work happens at real-time priority on the one core.
const DECIMATED_TURN_MS: usize = 24;

/// The period asked for: 4096 frames (93 ms at 44.1 kHz) up to 96 kHz;
/// above, chosen by duration so the reserve stays where it is at 44.1. A
/// USB card up to 192 kHz is capped so its buffer stays affordable.
pub(crate) fn period_frames(rate: u32, usb_card: bool, frame_bytes: usize) -> usize {
    let mut period = 4096usize;
    if rate > 96000 {
        // Doubled while the next step is still near the target, not past it.
        let want = rate as usize * PERIOD_TARGET_MS / 1000;
        while period * 2 <= want + want / 2 && period * 2 <= PERIOD_FRAMES_MAX {
            period *= 2;
        }
    }
    if usb_card && rate <= 192000 && frame_bytes > 0 {
        while period > PERIOD_FRAMES_MIN && period * PERIODS as usize * frame_bytes > USB_BUFFER_MAX_BYTES {
            period /= 2;
        }
    }
    period
}

/// Whole periods up to about CHUNK_TARGET_MS: one block instead of eight.
pub(crate) fn chunk_for(period: usize, rate: u32) -> usize {
    let want = rate as usize * CHUNK_TARGET_MS / 1000;
    let mut chunk = period.max(1);
    while chunk < want {
        chunk += period.max(1);
    }
    chunk
}

/// In the track's frames: one decimated chunk is one chunk at the device.
pub(crate) fn decimated_chunk(period: usize, out_rate: u32, decim: u32) -> usize {
    let mut chunk = chunk_for(period, out_rate);
    if decim > 1 {
        let cap = out_rate as usize * DECIMATED_TURN_MS / 1000;
        if cap > 0 && chunk > cap {
            chunk = cap;
        }
    }
    chunk * decim as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_ramps() {
        assert_eq!(fade_gain_for(0.0, 100.0, 3.0), 0);
        assert_eq!(fade_gain_for(1.5, 100.0, 3.0), 512);
        assert_eq!(fade_gain_for(50.0, 100.0, 3.0), 1024);
        assert_eq!(fade_gain_for(99.0, 100.0, 3.0), 341);
        // Too short for a fade-out: only the fade-in.
        assert_eq!(fade_gain_for(5.0, 5.5, 3.0), 1024);
        let mut s = [1000i16, -1000];
        fade_apply_s16(&mut s, 512);
        assert_eq!(s, [500, -500]);
        let mut s = [i32::MIN];
        fade_apply_s32(&mut s, 512);
        assert_eq!(s, [i32::MIN / 2]);
    }

    #[test]
    fn sizing() {
        assert_eq!(period_frames(44100, false, 4), 4096);
        assert_eq!(period_frames(96000, false, 8), 4096);
        assert_eq!(period_frames(192000, false, 8), 16384);
        assert_eq!(period_frames(705600, false, 8), 32768);
        // USB, 24-bit stereo in S32 at 192 kHz: capped at 512 KB of buffer.
        assert_eq!(period_frames(192000, true, 8), 8192);
        assert_eq!(chunk_for(4096, 44100), 4096);
        assert_eq!(chunk_for(1024, 44100), 4096);
        assert_eq!(chunk_for(4096, 192000), 20480);
        // 176.4 kHz decimated by 4 for a 44.1 kHz sink.
        assert_eq!(decimated_chunk(4096, 44100, 4), 1058 * 4);
    }

    #[test]
    fn commands_and_progress() {
        play_paused("/x.flac", 12.0);
        {
            let st = lock();
            assert_eq!(st.status, Status::Paused);
            assert_eq!(st.command, Command::Pause);
            assert!(st.seek_request && st.play_request());
            assert_eq!(st.opening_position(), 12.0);
        }
        assert_eq!(quiet_ms(), -1);
        resume();
        assert_eq!(status(), Status::Playing);
        {
            let mut st = lock();
            st.set_play_request(false);
            st.current = 10.0;
            st.floor = 11.0;
        }
        assert_eq!(progress().0, 11.0);
        lock().current = 11.5;
        assert_eq!(progress().0, 11.5);
        lock().floor = 13.0; // lifted already above, stays lifted once passed
        lock().current = 14.0;
        assert_eq!(progress().0, 14.0);
        assert_eq!(lock().floor, -1.0);

        // Frozen through a suspend: a seek moves the restart point.
        lock().restart_fresh = Some(("/x.flac".into(), 5.0));
        seek(42.0);
        assert_eq!(lock().restart_fresh.as_ref().unwrap().1, 42.0);
        resume();
        let st = lock();
        assert!(st.restart_fresh.is_none());
        assert_eq!(st.seek_target, 42.0);
        assert_eq!(st.command, Command::Play);
    }

    #[test]
    fn output_device_default() {
        set_output_device(Some("bluealsa:DEV=00:11"));
        assert!(output_is_bluetooth());
        set_output_device(None);
        assert_eq!(output_device(), DEFAULT_PCM);
        assert!(!output_is_bluetooth());
    }
}
