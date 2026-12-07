//! Somebody else's audio (`audio_external_*` in `src/system/audio/audio.c`):
//! AirPlay's decoded frames, the emulator, the metronome, the USB DAC mode.
//! Not part of the playback thread -- there is no file -- but the same
//! device, opened by the same `open_device` so routing, retries and the
//! fall back to the jack behave identically. The caller stops local playback
//! first: two writers on one PCM is not a thing ALSA does.

use super::alsa_controls;
use super::pcm::{self, Pcm};
use super::player::{self, elapsed_ms, now_ms, Status, PAUSED_RELEASE_WANTED, PCM_DEVICE_OPEN};
use libc::{EAGAIN, EPIPE, ESTRPIPE};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

struct Ext {
    pcm: Option<Pcm>,
    frame_bytes: usize,
    rate: u32,
    channels: u32,
    bits: u32,
    buffer_ms: u32,
    /// What the open was made on (route, ALSA name), so a plug-in while a
    /// receiver runs moves the stream to where the headphones are.
    route: i64,
    device: String,
    checked: u32,
    underruns: u32,
    underrun_logged: Option<u32>,
    /// The holder gives way to anyone who asks (the metronome).
    yielding: bool,
    s24: Vec<i32>,
}

static EXT: Mutex<Ext> = Mutex::new(Ext {
    pcm: None,
    frame_bytes: 4,
    rate: 0,
    channels: 0,
    bits: 0,
    buffer_ms: 0,
    route: -1,
    device: String::new(),
    checked: 0,
    underruns: 0,
    underrun_logged: None,
    yielding: false,
    s24: Vec::new(),
});

/// `pcm.is_some()`, readable without the lock from open_device.
static HELD: AtomicBool = AtomicBool::new(false);
/// Set when anything else asks for the output while it is held.
static WANTED: AtomicBool = AtomicBool::new(false);
static RELEASE_CB: Mutex<Option<fn() -> bool>> = Mutex::new(None);

/// A quarter of a second is faster than a plug goes in.
const ROUTE_CHECK_MS: u32 = 250;
/// A holder that gives way notices between two writes.
const YIELD_WAIT_MS: u32 = 1000;

fn ext() -> MutexGuard<'static, Ext> {
    EXT.lock().unwrap_or_else(|e| e.into_inner())
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Who to ask for the output back (the AirPlay receiver holds it for as long
/// as it is switched on).
pub fn set_release_cb(cb: Option<fn() -> bool>) {
    *RELEASE_CB.lock().unwrap_or_else(|e| e.into_inner()) = cb;
}

pub fn wanted() -> bool {
    WANTED.load(Relaxed)
}

/// Asks whoever holds the output for it back, without blocking: the retry
/// loop of open_device waits out the busy moment.
pub(crate) fn release_output() {
    if !HELD.load(Relaxed) {
        return;
    }
    WANTED.store(true, Relaxed);
    if let Some(cb) = *RELEASE_CB.lock().unwrap_or_else(|e| e.into_inner()) {
        cb();
    }
}

fn close_locked(g: &mut Ext) {
    if let Some(p) = g.pcm.take() {
        p.drop_queue();
    }
    HELD.store(false, Relaxed);
    PCM_DEVICE_OPEN.store(false, Relaxed);
}

/// The route first, as a track start does, then the device; both recorded.
fn open_locked(g: &mut Ext) -> bool {
    alsa_controls::auto_set_output();
    pcm::FORCED_BUFFER_MS.store(g.buffer_ms as i32, Relaxed);
    let opened = pcm::open_device(g.channels, g.rate, g.bits);
    pcm::FORCED_BUFFER_MS.store(0, Relaxed);
    let Some((p, _)) = opened else { return false };
    g.pcm = Some(p);
    HELD.store(true, Relaxed);
    PCM_DEVICE_OPEN.store(true, Relaxed);
    g.route = alsa_controls::output_key();
    g.device = player::output_device();
    true
}

/// Gives the holder up to `ms` to close after being asked; the lock is let go
/// while waiting.
fn wait_closed(mut g: MutexGuard<'static, Ext>, ms: u32) -> (MutexGuard<'static, Ext>, bool) {
    let mut waited = 0;
    while g.pcm.is_some() && waited < ms {
        drop(g);
        sleep_ms(10);
        g = ext();
        waited += 10;
    }
    let closed = g.pcm.is_none();
    (g, closed)
}

pub fn begin(rate: u32, channels: u32, bits: u32) -> bool {
    begin_latency(rate, channels, bits, 0)
}

/// Opens the output for an external source; `buffer_ms` non-zero asks for a
/// short buffer (the emulator keeps time with it).
pub fn begin_latency(rate: u32, channels: u32, bits: u32, buffer_ms: u32) -> bool {
    // A PCM held by gapless occupies the DAC.
    pcm::gapless_release();
    let mut g = ext();
    // The metronome holds the output only until someone else wants it.
    if g.pcm.is_some() && g.yielding {
        WANTED.store(true, Relaxed);
        g = wait_closed(g, YIELD_WAIT_MS).0;
    }
    if g.pcm.is_some() {
        return true; // already open, and on the same terms
    }
    // S24_3LE packs a sample into three bytes: a partial write advances by
    // this, and getting it wrong swaps the channels for good.
    g.frame_bytes = channels as usize * if bits == 24 { 3 } else { bits as usize / 8 };
    WANTED.store(false, Relaxed);
    g.rate = rate;
    g.channels = channels;
    g.bits = bits;
    g.buffer_ms = buffer_ms;
    g.checked = now_ms();
    g.underruns = 0;
    g.underrun_logged = None;
    let ok = open_locked(&mut g);
    crate::log_info!(
        "audio: external source {} ({rate} Hz, {channels} ch, {bits} bits)",
        if ok { "playing" } else { "COULD NOT OPEN" }
    );
    ok
}

/// Never shares: a PCM some other source holds is asked back first, a track
/// paused a moment ago is asked to let go now, and the output is then held
/// only until someone else wants it.
pub fn begin_yielding(rate: u32, channels: u32, bits: u32, buffer_ms: u32) -> bool {
    if HELD.load(Relaxed) {
        release_output();
        let (_g, closed) = wait_closed(ext(), YIELD_WAIT_MS * 2);
        if !closed {
            crate::log_err!("audio: the output is held by another source; not shared");
            return false;
        }
    }
    if player::status() == Status::Paused && PCM_DEVICE_OPEN.load(Relaxed) {
        PAUSED_RELEASE_WANTED.store(true, Relaxed);
        super::playback::nudge();
        let mut waited = 0;
        while PCM_DEVICE_OPEN.load(Relaxed) && waited < YIELD_WAIT_MS {
            sleep_ms(10);
            waited += 10;
        }
        PAUSED_RELEASE_WANTED.store(false, Relaxed);
    }
    if !begin_latency(rate, channels, bits, buffer_ms) {
        return false;
    }
    let mut g = ext();
    g.yielding = g.pcm.is_some();
    true
}

/// Re-opens when the headphones have moved; whether there is still a PCM.
fn follow_output(g: &mut Ext) -> bool {
    if elapsed_ms(g.checked) < ROUTE_CHECK_MS {
        return true;
    }
    g.checked = now_ms();
    let device = player::output_device();
    let route = alsa_controls::output_key();
    if route == g.route && device == g.device {
        return true;
    }
    crate::log_err!(
        "audio: the output moved under the external source (route {} -> {route}, '{}' -> '{device}'); re-opening",
        g.route,
        g.device
    );
    // Dropped, not drained: the buffer belongs to the socket nobody listens to.
    close_locked(g);
    if !open_locked(g) {
        crate::log_err!("audio: the new output would not open; the external source has nowhere to write");
        return false;
    }
    true
}

/// Waits for room; a PCM that takes nothing for BT_WRITE_STALL_MS is opened
/// again (the transport under it is gone).
fn wait_room(g: &mut Ext, last_progress: &mut u32) -> bool {
    let since = elapsed_ms(*last_progress);
    if since >= pcm::BT_WRITE_STALL_MS {
        crate::log_err!("audio: the external source's PCM has taken nothing for {since} ms; re-opening");
        close_locked(g);
        if !open_locked(g) {
            crate::log_err!("audio: the output would not open again; the external source has nowhere to write");
            return false;
        }
        *last_progress = now_ms();
        return true;
    }
    // A poll that says "room" against a write that takes nothing becomes a
    // short sleep, not a spin.
    if g.pcm.as_ref().is_some_and(|p| p.wait(100) > 0) {
        sleep_ms(10);
    }
    true
}

/// Interleaved frames as bytes, `count` frames; frames written.
pub fn write(frames: &[u8], count: usize) -> i32 {
    let mut guard = ext();
    let g = &mut *guard;
    if g.pcm.is_none() || count == 0 {
        return 0;
    }
    // The only place that runs often enough to notice a plug.
    if !follow_output(g) {
        return 0;
    }
    let count = count.min(frames.len() / g.frame_bytes.max(1));
    let mut written = 0usize;
    let mut last_progress = now_ms();
    while written < count {
        let Some(p) = g.pcm.as_ref() else { break };
        let chunk = &frames[written * g.frame_bytes..count * g.frame_bytes];
        let got = if p.takes_s24(g.bits) {
            p.writei(pcm::s24_from_s32(&mut g.s24, chunk), count - written)
        } else {
            p.writei(chunk, count - written)
        };
        if got > 0 {
            written += got as usize;
            last_progress = now_ms();
        } else if got == 0 || got == -EAGAIN as i64 {
            // No room: a bluealsa PCM is non-blocking, the pacing happens here.
            if !wait_room(g, &mut last_progress) {
                break;
            }
        } else if got == -EPIPE as i64 {
            // The sender stalled, ordinary over the air: carry on.
            g.underruns += 1;
            if g.underrun_logged.is_none_or(|t| elapsed_ms(t) >= 2000) {
                g.underrun_logged = Some(now_ms());
                crate::log_err!("audio: the external source ran dry ({} underruns since it opened)", g.underruns);
            }
            p.prepare();
        } else if got == -ESTRPIPE as i64 {
            while p.resume() == -EAGAIN {
                sleep_ms(100);
            }
            p.prepare();
        } else {
            crate::log_err!("audio: external write failed: {}", pcm::errstr(got));
            break;
        }
    }
    written as i32
}

pub fn end() {
    let mut g = ext();
    if g.pcm.is_some() {
        close_locked(&mut g);
        g.yielding = false;
        g.route = -1;
        g.device.clear();
        crate::log_info!("audio: external source finished; device handed back ({} underruns)", g.underruns);
    }
}

/// The metronome's view of this module.
struct MetronomeOutput;

impl super::metronome::ExternalPcm for MetronomeOutput {
    fn busy(&self) -> bool {
        player::status() == Status::Playing
    }
    fn begin_yielding(&self, rate: u32, channels: u32, bits: u32, buffer_ms: u32) -> bool {
        begin_yielding(rate, channels, bits, buffer_ms)
    }
    fn wanted(&self) -> bool {
        wanted()
    }
    fn write(&self, frames: &[i16]) -> i32 {
        let ch = ext().channels.max(1) as usize;
        write(pcm::as_bytes(frames), frames.len() / ch)
    }
    fn end(&self) {
        end()
    }
}

/// Registers this module with the metronome and the USB DAC mode.
pub(crate) fn register() {
    super::metronome::set_output(Some(Arc::new(MetronomeOutput)));
    let mut h = super::usbdac::hooks();
    h.output_begin = Some(begin_latency);
    h.output_write = Some(write);
    h.output_end = Some(end);
    h.audio_stop = Some(player::stop);
    super::usbdac::set_hooks(h);
}
