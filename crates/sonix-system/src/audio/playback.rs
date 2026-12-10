//! The playback thread of `src/system/audio/audio.c`: one track at a time,
//! opened, decoded (or read straight, for WAV), run through the effects and
//! written, while it watches for commands, the jack and a download that has
//! not caught up. Linux only.

use super::decimate::{self, Decimator};
use super::eq::crossfeed;
use super::pcm::{self, as_bytes, Health, Pcm, Stage};
use super::player::{
    self, elapsed_ms, lock, now_ms, Command, Status, StreamInfo, CONTEXT_ACTIVE, COND, HOLD_FLUSH_REQUEST, LOOP_TURNS,
    PAUSED_RELEASE_WANTED, PCM_DEVICE_OPEN, TRACK_STARTING,
};
use super::speed::Speed;
use super::{alsa_controls, external, swvolume, wav};
use crate::core::{config, crumb, thread};
use crate::decode::{format, growfile, sndfile, Decoder, Format};
use libc::{EINTR, ENOMEM};
use sonix_ffi::alsa::SND_PCM_STATE_PREPARED;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// How long a paused stream keeps the device (and the DAC and amplifier
/// powered) before handing it back -- zero over Bluetooth, where a prepare
/// does not take the A2DP transport back anyway.
const PAUSED_DEVICE_CLOSE_MS: u32 = 5000;
/// A file still downloading is waited on before it is declared unreadable.
const DECODER_GROW_RETRIES: u32 = 12;
const DECODER_GROW_RETRY_MS: u64 = 500;
/// After closing a bluealsa PCM: bluealsa still hands the transport back to
/// bluez over D-Bus, and reopening into that is a race nobody wins.
const BT_REOPEN_SETTLE_MS: u64 = 200;
/// Rebuffering a track played while downloading: stop below two seconds
/// ahead, resume at eight.
const REBUFFER_LOW_SECS: f64 = 2.0;
const REBUFFER_HIGH_SECS: f64 = 8.0;
const REBUFFER_MAX_WAIT_MS: u32 = 60000;

/// Set by [`nudge`], taken by the paused wait: a flag rather than a bare
/// notify, so a command given between the thread's look at the state and its
/// wait is not lost.
static NUDGED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
static NUDGE: std::sync::Condvar = std::sync::Condvar::new();
/// The paused wait's longest sleep: only a safety net, every command nudges.
const PAUSED_WAIT_CAP_MS: u64 = 2000;
/// While the device is still held: when it is to be released is checked at
/// least this often.
const PAUSED_HELD_WAIT_CAP_MS: u64 = 1000;

/// Ends a paused wait at once: every command the paused thread acts on
/// (play, resume, pause, stop, seek, resume after mem, release) calls it.
pub(crate) fn nudge() {
    *NUDGED.lock().unwrap_or_else(|e| e.into_inner()) = true;
    NUDGE.notify_all();
}

/// Sleeps up to `ms`, less when nudged; true when nudged.
fn paused_wait(ms: u64) -> bool {
    let g = NUDGED.lock().unwrap_or_else(|e| e.into_inner());
    let (mut g, _) = NUDGE.wait_timeout_while(g, Duration::from_millis(ms), |n| !*n).unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *g)
}

/// Wakes the thread out of its wait for room in the card's buffer, or out of
/// its paused wait.
pub(crate) fn wake() {
    nudge();
    let fd = pcm::WAKE_FD.load(Relaxed);
    if fd >= 0 {
        let one = 1u64;
        // A full counter means a wake-up is already pending.
        unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
    }
}

/// What growfile and the waits ask: a stop, a pause, another track or a seek.
pub(crate) fn reader_should_abort() -> bool {
    lock().should_abort()
}

/// The ALSA null device swallows a track in milliseconds on a host build:
/// paced to real time so the simulator behaves like a device.
fn host_pace(frames: i64, rate: u32) {
    if cfg!(not(target_arch = "mips")) && frames > 0 && rate > 0 {
        std::thread::sleep(Duration::from_micros((frames as u64 * 1_000_000) / rate as u64));
    }
}

fn fail() {
    lock().stop_now();
}

/// A write failure that survived every in-place recovery: one clean replay of
/// the whole track, then a real stop.
fn retry_track_once(path: &str, reason: &str) -> bool {
    {
        let mut st = lock();
        if st.write_fail_retry_used {
            return false;
        }
        st.write_fail_retry_used = true;
        st.path = path.to_string();
        st.set_play_request(true);
        st.command = Command::Play;
        st.status = Status::Playing;
        COND.notify_all();
    }
    crate::log_err!("audio[{}]: retrying '{path}' ({reason})", now_ms());
    true
}

/// The end of a track, natural unless a stop or another track arrived while
/// the last read was blocked (or the file stopped short): only then does the
/// queue advance.
fn end_of_track(cut_short: bool) -> bool {
    let natural = {
        let mut st = lock();
        let natural = st.command != Command::Stop && !st.play_request() && !cut_short;
        st.stop_now();
        st.track_completed = natural;
        natural
    };
    if natural {
        if let Some(hook) = player::completion_hook() {
            hook();
        }
    }
    natural
}

enum Turn {
    Exit,
    Seek(f64),
    Paused { entering: bool },
    Play,
}

/// The output side of a track: the PCM, its pause and unpause, the jack.
struct Out {
    pcm: Option<Pcm>,
    period: usize,
    channels: u32,
    rate: u32,
    bits: u32,
    paused: bool,
    paused_at: u32,
    route: i64,
    route_check: u32,
    s24: Vec<i32>,
    /// A deep queue may be cut back: the loop can put its decoder back over
    /// what was rewound (decoded tracks; a WAV just lets it drain).
    trims: bool,
}

impl Out {
    fn new(pcm: Pcm, period: usize, channels: u32, rate: u32, bits: u32) -> Out {
        Out {
            pcm: Some(pcm),
            period,
            channels,
            rate,
            bits,
            paused: false,
            paused_at: 0,
            route: alsa_controls::output_key(), // what auto_set_output just applied
            route_check: 0,
            s24: Vec::new(),
            trims: false,
        }
    }

    fn close(&mut self) {
        self.pcm = None;
        PCM_DEVICE_OPEN.store(false, Relaxed);
        pcm::follow(None);
    }

    /// The top of a turn: commands first. RESUME is one-shot and goes back to
    /// PLAY here (left set it poisons every "command pending" test). An
    /// unpause always reopens the device: a stream dropped at the pause and
    /// prepared now restarts stuttering on this driver.
    fn top(&mut self) -> Turn {
        LOOP_TURNS.fetch_add(1, Relaxed);
        {
            let mut st = lock();
            if st.command == Command::Stop || st.play_request() {
                return Turn::Exit;
            }
            if st.seek_request {
                st.seek_request = false;
                return Turn::Seek(st.seek_target);
            }
            if st.command == Command::Pause {
                let entering = !self.paused;
                if entering {
                    self.paused = true;
                    st.status = Status::Paused;
                }
                return Turn::Paused { entering };
            }
            if st.command == Command::Resume {
                st.command = Command::Play;
            }
            if !self.paused {
                return Turn::Play;
            }
        }
        if self.pcm.is_some() {
            self.close();
            sleep_ms(150); // an open glued to a close comes back busy here
        }
        // Route before stream: the codec may have gone to rest in the pause.
        alsa_controls::auto_set_output();
        let Some((p, period)) = pcm::open_device(self.channels, self.rate, self.bits) else {
            crate::log_err!("Audio: cannot reopen the device after a pause");
            fail();
            return Turn::Exit;
        };
        self.period = period;
        crate::log_err!("audio[{}]: device taken back for the unpause", now_ms());
        // A reopen is a fresh start for the sink: the probe's clock too.
        pcm::bt_start_probe_arm(&p);
        self.pcm = Some(p);
        self.paused = false;
        lock().status = Status::Playing;
        Turn::Play
    }

    /// While paused: a stream left SUSPENDED by a system suspend is put back
    /// on its feet, and after a while (or when the metronome asks) the device
    /// is handed back so the DAC powers down.
    fn paused_tick(&mut self, entering: bool) {
        let recover = std::mem::take(&mut lock().resume_recover_pending);
        if let (true, Some(p)) = (recover, self.pcm.as_ref()) {
            pcm::restart_after_pause(p);
        }
        if entering {
            self.paused_at = now_ms();
        }
        let close_ms = if player::output_is_bluetooth() { 0 } else { PAUSED_DEVICE_CLOSE_MS };
        if self.pcm.is_some() && (PAUSED_RELEASE_WANTED.load(Relaxed) || elapsed_ms(self.paused_at) >= close_ms) {
            self.close();
            crate::log_err!("audio[{}]: device released while paused (DAC powered down)", now_ms());
        }
        // A wait for the next command instead of a poll (it was 20 wake-ups a
        // second, then 5 for as long as the pause lasted): every command
        // nudges. With the device still held, no longer than until its
        // release is due.
        let ms = match self.pcm {
            Some(_) => (close_ms.saturating_sub(elapsed_ms(self.paused_at)) as u64).clamp(1, PAUSED_HELD_WAIT_CAP_MS),
            None => PAUSED_WAIT_CAP_MS,
        };
        paused_wait(ms);
    }

    /// Every ~32 blocks: has the jack changed?
    fn check_route(&mut self) -> bool {
        self.route_check += 1;
        if self.route_check < 32 {
            return true;
        }
        self.route_check = 0;
        let now = alsa_controls::output_key();
        if now == self.route {
            return true;
        }
        self.route = now;
        if !pcm::reroute(&mut self.pcm, self.channels, self.rate, self.bits, &mut self.period) {
            crate::log_err!("Audio: reroute failed");
            fail();
            return false;
        }
        true
    }

    fn write(&mut self, buf: &[u8], frames: usize) -> i64 {
        pcm::write_recover(&mut self.pcm, buf, frames, self.channels, self.rate, self.bits, &mut self.period, &mut self.s24, self.trims)
    }

    /// After a write: the probes. Ok(written), or Err(()) when the track ends
    /// here (EINTR is Ok(0): a command is pending, the top handles it).
    fn after_write(&mut self, written: i64, path: &str) -> Result<i64, ()> {
        if written == -EINTR as i64 {
            return Ok(0);
        }
        let Some(p) = self.pcm.as_ref().filter(|_| written >= 0) else {
            crate::log_err!("Audio: Write failed beyond recovery: {}", pcm::errstr(written));
            if !retry_track_once(path, "write failure") {
                fail();
            }
            return Err(());
        };
        pcm::bt_seek_probe_report(p);
        pcm::bt_start_probe_note(p, written, self.rate);
        Ok(written)
    }

    /// The end of a track. Gapless: the PCM stays open with its queue when
    /// the track ended on its own (not DoP, Bluetooth only while live).
    /// Otherwise a natural end drains (started by hand when a short track
    /// never reached the start threshold) and every other exit drops.
    fn finish(mut self, played_to_end: bool, passthrough: bool, settle: bool) -> bool {
        lock().mark_stopped_unless_replaced();
        let keep = self.pcm.as_ref().is_some_and(|p| {
            player::gapless()
                && played_to_end
                && !self.paused
                && !passthrough
                && (!p.is_bluetooth() || pcm::bt_hold_usable(p))
        });
        if keep {
            pcm::gapless_hold(self.pcm.take().unwrap(), self.channels, self.rate, self.bits, self.period);
        }
        if let Some(p) = self.pcm.take() {
            let was_bt = p.is_bluetooth();
            if played_to_end {
                if p.state() == SND_PCM_STATE_PREPARED {
                    p.start();
                }
                pcm::drain_bounded(&p);
            } else {
                p.drop_queue();
            }
            drop(p);
            // The driver wants a moment after a stream that sat paused; over
            // Bluetooth, the transport handed back to bluez.
            if settle && self.paused {
                sleep_ms(120);
            } else if settle && was_bt {
                sleep_ms(BT_REOPEN_SETTLE_MS);
            }
        }
        PCM_DEVICE_OPEN.store(keep, Relaxed);
        keep
    }
}

/// The held PCM when it suits, else a fresh open.
fn take_or_open(channels: u32, rate: u32, bits: u32, gapless: bool) -> Option<(Pcm, usize)> {
    let held = if gapless { pcm::gapless_take(channels, rate, bits) } else { None };
    pcm::follow(held.as_ref().map(|(p, _)| p));
    match held {
        Some(h) => {
            PCM_DEVICE_OPEN.store(true, Relaxed);
            Some(h)
        }
        None => pcm::open_device(channels, rate, bits),
    }
}

/// Fade and software volume on a finished block.
fn finish_block_s16(buf: &mut [i16], fade: Option<i32>) {
    if let Some(g) = fade {
        player::fade_apply_s16(buf, g);
    }
    if swvolume::active() {
        swvolume::apply_s16(buf);
    }
}

fn finish_block_s32(buf: &mut [i32], fade: Option<i32>) {
    if let Some(g) = fade {
        player::fade_apply_s32(buf, g);
    }
    if swvolume::active() {
        swvolume::apply_s32(buf);
    }
}

fn read_up_to(f: &mut std::fs::File, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

// ---------------------------------------------------------------------------
// WAV
// ---------------------------------------------------------------------------

fn play_wav(path: &str) {
    let (info, mut f) = match wav::parse(path) {
        // ADPCM, a-law and the rest: libsndfile reads them.
        Err(wav::Error::Unsupported) if sndfile::available() => return play_decoded(path, Format::Sndfile),
        Err(_) => {
            crate::log_err!("Audio: Failed to parse WAV metadata: {path}");
            return fail();
        }
        Ok(x) => x,
    };
    // Progress, seeks and pauses count bytes of the file.
    let sfb = info.src_frame_bytes as i64;
    let bps = info.sample_rate as f64 * sfb as f64;
    let (ch, rate, out_bits) = (info.channels, info.sample_rate, info.out_bits);
    {
        let mut st = lock();
        st.total = info.data_size as f64 / bps;
        st.current = st.opening_position();
        st.floor = -1.0;
        st.stream = StreamInfo {
            sample_rate: rate,
            channels: ch,
            bits: info.bits_per_sample,
            bitrate_kbps: (bps * 8.0 / 1000.0 + 0.5) as u32,
            ..StreamInfo::default()
        };
        // A restore already has PAUSE queued: no flash through PLAYING.
        st.status = if st.command == Command::Pause { Status::Paused } else { Status::Playing };
    }
    let Some((p, period)) = take_or_open(ch, rate, out_bits, true) else { return fail() };
    pcm::track_started();
    pcm::bt_start_probe_arm(&p);
    let mut out = Out::new(p, period, ch, rate, out_bits);
    let mut health = Health::new();
    let (mut raw, mut b16, mut b32) = (Vec::<u8>::new(), Vec::<i16>::new(), Vec::<i32>::new());
    // i64: on the device long is 32 bits, and a byte count passes 2 GB in
    // the middle of a long audiobook.
    let (mut bytes_played, mut read_pos) = (0i64, 0i64);
    let data_size = info.data_size as i64;
    let mut played_to_end = false;

    loop {
        match out.top() {
            Turn::Exit => break,
            Turn::Seek(target) => {
                let t = ((target * bps) as i64 / sfb * sfb).clamp(0, data_size);
                let _ = f.seek(SeekFrom::Start(info.data_offset + t as u64));
                read_pos = t;
                // The device may have been handed back in a long pause: then
                // the unpause opens a fresh stream from the new position.
                if let Some(p) = out.pcm.as_ref() {
                    pcm::seek_flush(p, false);
                    out.paused = false;
                    pcm::bt_seek_probe_arm(p);
                }
                bytes_played = t;
                lock().current = bytes_played as f64 / bps;
                continue;
            }
            Turn::Paused { entering } => {
                if entering {
                    let rewind = pcm::pause_stop_stream(out.pcm.as_ref(), sfb as usize);
                    if rewind > 0 {
                        // What was still queued was never heard.
                        bytes_played = (bytes_played - rewind).max(0);
                        let _ = f.seek(SeekFrom::Start(info.data_offset + bytes_played as u64));
                        read_pos = bytes_played;
                        let mut st = lock();
                        st.floor = st.current; // the bar stays put
                        st.current = bytes_played as f64 / bps;
                    }
                }
                out.paused_tick(entering);
                continue;
            }
            Turn::Play => {}
        }
        if !out.check_route() {
            break;
        }
        pcm::follow(out.pcm.as_ref());
        health.mark();
        // Up to the end of the data chunk: what follows is metadata.
        let want = ((out.period as i64 * sfb).min(data_size - read_pos)).max(0) as usize;
        raw.resize(want, 0);
        let mut got = if want > 0 { read_up_to(&mut f, &mut raw) } else { 0 };
        got -= got % sfb as usize;
        read_pos += got as i64;
        let frames = got / sfb as usize;
        let samples = frames * ch as usize;
        if frames == 0 {
            // A file that gave nothing has not been played.
            if bytes_played == 0 {
                crate::log_err!("audio[{}]: '{path}' returned no audio at all", now_ms());
                if !retry_track_once(path, "nothing read") {
                    fail();
                }
                break;
            }
            played_to_end = end_of_track(false);
            break;
        }
        let pure = player::pure_now();
        let fade = (player::fade_enabled() && !pure)
            .then(|| player::fade_gain_q10(bytes_played as f64 / bps, data_size as f64 / bps));
        let written = if out_bits == 16 {
            b16.resize(samples, 0);
            wav::convert_s16(&info, &raw[..got], &mut b16);
            health.lap(Stage::Read);
            if !pure {
                player::effects_s16(&mut b16, ch as usize, rate as i32);
            }
            finish_block_s16(&mut b16, fade);
            health.lap(Stage::Effects);
            out.write(as_bytes(&b16), frames)
        } else {
            b32.resize(samples, 0);
            wav::convert_s32(&info, &raw[..got], &mut b32);
            health.lap(Stage::Read);
            if !pure {
                player::effects_s32(&mut b32, ch as usize, rate as i32);
            }
            finish_block_s32(&mut b32, fade);
            health.lap(Stage::Effects);
            out.write(as_bytes(&b32), frames)
        };
        health.lap(Stage::Write);
        let Ok(written) = out.after_write(written, path) else { break };
        if written == 0 {
            continue;
        }
        bytes_played += written * sfb;
        health.tick(rate, rate, info.bits_per_sample);
        host_pace(written, rate);
        lock().report_position(bytes_played as f64 / bps);
    }
    out.finish(played_to_end, false, false);
}

// ---------------------------------------------------------------------------
// Decoded formats
// ---------------------------------------------------------------------------

/// Seconds of music ahead of the play position, -1 when the file is not
/// growing (nothing to wait for).
fn headroom_secs(dec: &Decoder, rate: u32, at: u64) -> f64 {
    let reachable = dec.seekable_limit();
    if reachable == 0 || rate == 0 {
        -1.0
    } else if reachable <= at {
        0.0
    } else {
        (reachable - at) as f64 / rate as f64
    }
}

/// Stop at two seconds ahead and do not resume before eight are back (or
/// the download is over, or a command arrives).
fn rebuffer_if_starved(dec: &Decoder, rate: u32, at: u64) {
    let head = headroom_secs(dec, rate, at);
    if head < 0.0 || head >= REBUFFER_LOW_SECS {
        return;
    }
    crate::log_err!("audio[{}]: buffer run out ({head:.1} s ahead): waiting", now_ms());
    let mut waited = 0;
    while waited < REBUFFER_MAX_WAIT_MS {
        if reader_should_abort() || !dec.is_growing() {
            return;
        }
        let head = headroom_secs(dec, rate, at);
        if head < 0.0 || head >= REBUFFER_HIGH_SECS {
            crate::log_err!("audio[{}]: resuming with {head:.1} s buffered", now_ms());
            return;
        }
        sleep_ms(100);
        waited += 100;
    }
    crate::log_err!("audio[{}]: a minute of waiting and the buffer will not fill: carrying on anyway", now_ms());
}

/// The safety net when the estimate above is wrong: a short read from a
/// growing file is proof the edge was reached, so this waits on real bytes --
/// REBUFFER_HIGH_SECS of file at its own byte rate beyond the edge.
fn rebuffer_after_short_read(dec: &Decoder, rate: u32, at: u64) {
    let Some((mut done, total)) = dec.grow_span().filter(|&(_, t)| t > 0) else { return };
    // A stale flag after a backwards seek: enough is already ahead.
    if headroom_secs(dec, rate, at) >= REBUFFER_LOW_SECS {
        return;
    }
    let total_frames = dec.total_pcm_frames();
    if total_frames == 0 || rate == 0 {
        return;
    }
    let file_rate = total as f64 / (total_frames as f64 / rate as f64);
    let target = (done + (file_rate * REBUFFER_HIGH_SECS) as i64).min(total);
    crate::log_err!(
        "audio[{}]: reading at the edge of the download ({} KB): waiting for the buffer",
        now_ms(),
        done / 1024
    );
    let mut waited = 0;
    while waited < REBUFFER_MAX_WAIT_MS {
        if reader_should_abort() {
            return;
        }
        match dec.grow_span() {
            None => {
                crate::log_err!("audio[{}]: the download is finished, resuming", now_ms());
                return;
            }
            Some((d, _)) => done = d,
        }
        if done >= target {
            crate::log_err!("audio[{}]: resuming with the buffer full ({} KB)", now_ms(), done / 1024);
            return;
        }
        sleep_ms(100);
        waited += 100;
    }
    crate::log_err!("audio[{}]: a minute at the edge and it is not growing: carrying on anyway", now_ms());
}

/// How much a track is decimated before the effects over Bluetooth, when the
/// sink runs at a fraction of the track's rate ([bluetooth] decimate = 0
/// leaves it to the plug). S32 stereo or mono only; 1 is untouched.
fn bluetooth_decimation(rate: u32, channels: u32, out_bits: u32, passthrough: bool) -> u32 {
    if passthrough
        || out_bits != 32
        || channels < 1
        || channels as usize > decimate::CHANNELS_MAX
        || !player::output_is_bluetooth()
    {
        return 1;
    }
    let c = config::main();
    if c.get_int("bluetooth", "decimate", 1) == 0 || c.get_int("bluetooth", "follow_track_rate", 0) != 0 {
        return 1;
    }
    drop(c);
    match player::bluetooth_sink_rate() {
        0 => 1,
        sink => decimate::factor_for(rate, sink),
    }
}

fn open_decoder(path: &str, format: Format) -> Option<Decoder> {
    // A busy card can make the first open fail transiently.
    let mut dec = Decoder::open(path, format).or_else(|| {
        sleep_ms(200);
        Decoder::open(path, format)
    });
    // A file still downloading is not broken, only not all there yet.
    let mut wait = 0;
    while dec.is_none() && growfile::is_growing(path) && wait < DECODER_GROW_RETRIES {
        {
            let st = lock();
            if st.command != Command::Play || st.play_request() || st.stop_thread {
                break;
            }
        }
        if wait == 0 {
            crate::log_err!("audio[{}]: '{path}' is still downloading, waiting instead of giving up", now_ms());
        }
        sleep_ms(DECODER_GROW_RETRY_MS);
        dec = Decoder::open(path, format);
        wait += 1;
    }
    dec
}

fn play_decoded(path: &str, format: Format) {
    let Some(mut dec) = open_decoder(path, format) else {
        crate::log_err!("Audio: Failed to open decoder for: {path}");
        return fail();
    };
    // Headphones have no DSD mode: DSD goes to them as PCM.
    let dsd_as_pcm = dec.passthrough() && player::output_is_bluetooth() && dec.dsd_to_pcm();
    let (ch, rate, total_frames, source_bits) =
        (dec.channels(), dec.sample_rate(), dec.total_pcm_frames(), dec.source_bits());
    // The delay line still holds half a millisecond of the previous track.
    crossfeed::reset();
    // DoP: DSD bits with a marker byte, nothing in the chain may touch them.
    let passthrough = dec.passthrough();
    // Hi-res at its real depth (S32 left-justified), everything else 16.
    let mut out_bits = if source_bits > 16 { 32 } else { 16 };
    let mut factor = bluetooth_decimation(rate, ch, out_bits, passthrough);
    if dsd_as_pcm && factor == 1 {
        // 176.4 kHz is more than any Bluetooth link carries.
        let sink = player::bluetooth_sink_rate();
        factor = decimate::factor_for(rate, if sink > 0 { sink } else { 44100 });
    }
    let mut decim = if factor > 1 { Decimator::new(factor, ch) } else { None };
    if decim.is_none() {
        factor = 1;
    }
    let mut out_rate = rate / factor;
    if factor > 1 {
        crate::log_err!(
            "audio: the {rate} Hz track is decimated by {factor} to {out_rate} Hz before the effects, for the headphones"
        );
    }
    {
        let mut st = lock();
        st.total = total_frames as f64 / rate as f64;
        st.current = st.opening_position();
        st.floor = -1.0;
        st.stream = StreamInfo {
            sample_rate: rate,
            channels: ch,
            bits: source_bits,
            dsd_multiple: dec.dsd_multiple(),
            bitrate_kbps: dec.bitrate_kbps(),
            lossy: dec.is_lossy(),
            codec: dec.codec_name().to_string(),
        };
        if st.stream.lossy && st.stream.bitrate_kbps == 0 {
            crate::log_err!("audio[{}]: {} does not declare a bitrate", now_ms(), st.stream.codec);
        }
        st.status = if st.command == Command::Pause { Status::Paused } else { Status::Playing };
    }
    // The DAC is told before the stream starts, or the first periods reach it
    // read as PCM -- at DoP levels a bang. Any held PCM goes first.
    if passthrough {
        pcm::gapless_release();
        alsa_controls::set_dac_dop(true);
    }
    let mut opened = take_or_open(ch, out_rate, out_bits, !passthrough);
    if opened.is_none() && out_bits == 32 && !passthrough {
        if pcm::LAST_OPEN_ERR.load(Relaxed) == -ENOMEM {
            // The driver is out of memory: another open now asks the same
            // exhausted kernel for more.
            crate::log_err!("audio: not retried at 16 bit -- the driver is out of memory, not the format refused");
        } else {
            crate::log_err!("Audio: S32 open failed, falling back to 16-bit");
            out_bits = 16;
            factor = 1; // the decimator is S32 only
            decim = None;
            out_rate = rate;
            opened = pcm::open_device(ch, rate, out_bits);
        }
    }
    if opened.is_none() && passthrough {
        crate::log_err!("audio: DoP at {rate} Hz refused by this output; the track cannot play");
    }
    let Some((p, period)) = opened else {
        alsa_controls::set_dac_dop(false);
        return fail();
    };
    pcm::track_started();
    pcm::bt_start_probe_arm(&p);

    let fb = (ch * (out_bits / 8)) as i64; // in the track's frames
    let bps = rate as f64 * fb as f64;
    let mut out = Out::new(p, period, ch, out_rate, out_bits);
    out.trims = !passthrough;
    let _ = pcm::take_rewound(); // a previous track's
    // The time stretcher, for audiobooks: 16-bit only.
    let mut stretch = if out_bits == 16 { Speed::new(ch, rate) } else { None };
    let mut health = Health::new();
    let (mut b16, mut b32) = (Vec::<i16>::new(), Vec::<i32>::new());
    let mut bytes_played = 0i64;
    let mut played_to_end = false;
    let chans = ch as usize;

    loop {
        match out.top() {
            Turn::Exit => break,
            Turn::Seek(target) => {
                let mut target_frame = ((target * rate as f64) as u64).min(total_frames);
                // Past the edge of the download: wait for the edge to get
                // there (bar parked on the point, card silent) rather than
                // landing somewhere else. Any command ends the wait.
                let mut reachable = dec.seekable_limit();
                let mut dropped = false;
                if reachable > 0 && target_frame > reachable && dec.is_growing() {
                    crate::log_err!("audio[{}]: the requested point has not downloaded yet: waiting for it", now_ms());
                    if let Some(p) = out.pcm.as_ref() {
                        p.drop_queue();
                        dropped = true;
                    }
                    lock().current = target_frame as f64 / rate as f64;
                    loop {
                        {
                            let st = lock();
                            if st.command != Command::Play || st.play_request() || st.seek_request {
                                break;
                            }
                        }
                        if !dec.is_growing() {
                            break;
                        }
                        if dec.seekable_limit() >= target_frame {
                            crate::log_err!(
                                "audio[{}]: the requested point has downloaded, resuming from there",
                                now_ms()
                            );
                            break;
                        }
                        sleep_ms(100);
                    }
                    reachable = dec.seekable_limit();
                }
                if reachable > 0 && target_frame > reachable {
                    target_frame = reachable;
                }
                // A failed seek goes back to where the decoder was.
                let was_at = (bytes_played / fb) as u64;
                if !dec.seek(target_frame) && dec.seek(was_at) {
                    target_frame = was_at;
                }
                if let Some(s) = stretch.as_mut() {
                    s.reset();
                }
                crossfeed::reset();
                if let Some(d) = decim.as_mut() {
                    d.reset();
                }
                let _ = dec.take_starved(); // belonged to the old position
                if let Some(p) = out.pcm.as_ref() {
                    pcm::seek_flush(p, dropped);
                    out.paused = false;
                    pcm::bt_seek_probe_arm(p);
                }
                bytes_played = target_frame as i64 * fb;
                lock().current = bytes_played as f64 / bps;
                continue;
            }
            Turn::Paused { entering } => {
                if entering {
                    let rewind = pcm::pause_stop_stream(out.pcm.as_ref(), fb as usize) * factor as i64;
                    if rewind > 0 {
                        // Put the decoder back over the frames never heard.
                        let played = (bytes_played / fb) as u64;
                        let resume_at = played.saturating_sub((rewind / fb) as u64);
                        if dec.seek(resume_at) {
                            if let Some(d) = decim.as_mut() {
                                d.reset();
                            }
                            bytes_played = resume_at as i64 * fb;
                            let mut st = lock();
                            st.floor = st.current;
                            st.current = bytes_played as f64 / bps;
                        }
                    }
                }
                out.paused_tick(entering);
                continue;
            }
            Turn::Play => {}
        }
        // The deep queue was cut back (power-saving mode): the decoder goes
        // back over the frames taken out of the card, as for a pause.
        let rewound = pcm::take_rewound() as i64 * factor as i64;
        if rewound > 0 {
            let played = (bytes_played / fb) as u64;
            let resume_at = played.saturating_sub(rewound as u64);
            if dec.seek(resume_at) {
                if let Some(s) = stretch.as_mut() {
                    s.reset();
                }
                if let Some(d) = decim.as_mut() {
                    d.reset();
                }
                bytes_played = resume_at as i64 * fb;
                lock().current = bytes_played as f64 / bps;
            }
        }
        if !out.check_route() {
            break;
        }
        // A streamed track that is running out of reserve stops and refills.
        if dec.is_growing() {
            rebuffer_if_starved(&dec, rate, (bytes_played / fb) as u64);
        }
        pcm::follow(out.pcm.as_ref());
        health.mark();
        let chunk = player::decimated_chunk(out.period, out_rate, factor);
        // Frames out (to the card) and frames in (what the position advances
        // by): the same at normal speed, deliberately not otherwise.
        let (frames, input) = if out_bits == 32 {
            b32.resize(chunk * chans, 0);
            let n = dec.read_s32(&mut b32[..chunk * chans]) as usize;
            health.lap(Stage::Read);
            let mut frames = n;
            if n != 0 {
                if let Some(d) = decim.as_mut() {
                    frames = d.run_s32(&mut b32, n);
                    if frames == 0 {
                        bytes_played += n as i64 * fb; // the delay lines hold them
                        continue;
                    }
                }
            }
            if frames != 0 && !passthrough && !player::pure_now() {
                player::effects_s32(&mut b32[..frames * chans], chans, out_rate as i32);
            }
            (frames, n as u64)
        } else {
            let speed = lock().speed;
            b16.resize(chunk * chans, 0);
            let (frames, input) = match stretch.as_mut() {
                Some(s) => {
                    s.set_factor(speed);
                    s.pull(&mut b16[..chunk * chans], |d| dec.read_s16(d) as usize)
                }
                None => {
                    let n = dec.read_s16(&mut b16[..chunk * chans]) as usize;
                    (n, n as u64)
                }
            };
            health.lap(Stage::Read);
            if frames != 0 && !player::pure_now() {
                player::effects_s16(&mut b16[..frames * chans], chans, rate as i32);
            }
            (frames, input)
        };

        // At the edge of the download: a short read, or a full one that had
        // to wait. Stop and refill rather than trickle on.
        let read_count = if factor > 1 { input as usize } else { frames };
        if dec.is_growing() && (read_count < chunk || dec.take_starved()) {
            rebuffer_after_short_read(&dec, rate, (bytes_played / fb) as u64);
            if frames == 0 {
                continue; // retry after refilling, not "finished"
            }
        }
        if frames == 0 {
            // An empty read can be a pending command making growfile give up.
            {
                let st = lock();
                if st.command != Command::Play || st.play_request() || st.seek_request {
                    continue;
                }
            }
            if bytes_played == 0 {
                crate::log_err!("audio[{}]: '{path}' returned no audio at all", now_ms());
                if !retry_track_once(path, "nothing decoded") {
                    fail();
                }
                break;
            }
            // A file that stopped well short of its duration (a download that
            // died) is not an end: the queue must not walk on by itself.
            let declared = dec.total_pcm_frames();
            let reached = (bytes_played / fb) as u64;
            let cut_short = declared > 0 && rate > 0 && reached + (rate as u64) < declared;
            played_to_end = end_of_track(cut_short);
            if cut_short {
                crate::log_err!(
                    "audio[{}]: '{path}' stopped at {:.1} s of {:.1}: cut short, the queue stays put",
                    now_ms(),
                    reached as f64 / rate as f64,
                    declared as f64 / rate as f64
                );
            }
            break;
        }
        // Fade and volume are gains: neither may touch a DoP stream.
        let fade = (player::fade_enabled() && !passthrough && !player::pure_now())
            .then(|| player::fade_gain_q10(bytes_played as f64 / bps, total_frames as f64 / rate as f64));
        let written = if out_bits == 32 {
            if !passthrough {
                finish_block_s32(&mut b32[..frames * chans], fade);
            }
            health.lap(Stage::Effects);
            out.write(as_bytes(&b32[..frames * chans]), frames)
        } else {
            finish_block_s16(&mut b16[..frames * chans], fade);
            health.lap(Stage::Effects);
            out.write(as_bytes(&b16[..frames * chans]), frames)
        };
        health.lap(Stage::Write);
        let Ok(written) = out.after_write(written, path) else { break };
        if written == 0 {
            continue; // a command arrived while waiting for room
        }
        // The position moves by input frames, scaled for a partial write.
        bytes_played += (written as f64 * fb as f64 * input as f64 / frames as f64) as i64;
        health.tick(rate, out_rate, source_bits);
        host_pace(written, out_rate);
        lock().report_position(bytes_played as f64 / bps);
    }
    let keep = out.finish(played_to_end, passthrough, true);
    lock().stream.dsd_multiple = 0;
    // A DAC left in DSD mode plays the next track's words as noise.
    if !keep {
        alsa_controls::set_dac_dop(false);
    }
}

fn play_file(path: &str) {
    crate::log_err!("audio[{}]: starting '{path}'", now_ms());
    // Where the crash handler can read it.
    crumb::TRACK.set(Some(path));
    let format = format::detect(path);
    // A held PCM must be closed before the codec is reprogrammed for a new
    // route, never after.
    if pcm::held_route().is_some_and(|r| r != alsa_controls::output_key()) {
        pcm::gapless_release();
    }
    if !pcm::gapless_holding() {
        pcm::follow(None);
    }
    external::release_output();
    // The route, here: no PCM of this thread is open now.
    alsa_controls::auto_set_output();
    if format == Format::Unknown {
        play_wav(path);
    } else {
        play_decoded(path, format);
    }
    // A held stream may still be playing out its last buffer.
    pcm::set_rt(true);
    let replaced = lock().play_request();
    crate::log_err!(
        "audio[{}]: '{path}' ended ({})",
        now_ms(),
        if replaced { "replaced by a new track" } else { "stop or end of track" }
    );
}

fn thread_main() {
    // A malformed file can recurse a decoder to the bottom of its stack.
    thread::signal_stack();
    // Real-time round-robin, modestly; failing is fine (no privilege on a host).
    pcm::set_rt(true);
    if pcm::PLAYBACK_RT.load(Relaxed) {
        crate::log_err!("audio: playback thread running at RT priority");
    }
    loop {
        let mut st = lock();
        while !st.play_request() && !st.stop_thread {
            // Suspend-to-RAM: the held PCM closes now (only this thread may).
            if HOLD_FLUSH_REQUEST.swap(false, Relaxed) {
                drop(st);
                pcm::gapless_release();
                st = lock();
                continue;
            }
            if !pcm::gapless_holding() {
                st = COND.wait(st).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            // Holding: the wait is bounded, or the card's queue runs out with
            // the DAC still held.
            let (g, res) = COND
                .wait_timeout(st, Duration::from_millis(pcm::GAPLESS_HOLD_MS))
                .unwrap_or_else(|e| e.into_inner());
            st = g;
            if res.timed_out() {
                drop(st);
                pcm::gapless_release(); // outside the lock: a drain can wait
                st = lock();
            }
        }
        if st.stop_thread {
            drop(st);
            pcm::gapless_release();
            break;
        }
        let path = st.path.clone();
        st.set_play_request(false);
        TRACK_STARTING.store(true, Relaxed);
        CONTEXT_ACTIVE.store(true, Relaxed);
        drop(st);
        play_file(&path);
        pcm::track_started(); // a track that never reached its open
        CONTEXT_ACTIVE.store(false, Relaxed);
    }
}

/// Registers the hooks the other audio ports wait for.
fn register_hooks() {
    let mut a = alsa_controls::hooks();
    a.audio_stopped = Some(|| player::status() == Status::Stopped);
    // The level on a USB-C device too (alsa-controls.c calls
    // usbaudio_apply_volume from apply_volume_hw): without it a dongle keeps
    // the level it had when it was plugged in.
    a.usb_volume = Some(super::usbaudio::apply_volume);
    alsa_controls::set_hooks(a);
    let mut u = super::usbaudio::hooks();
    u.set_output_device = Some(player::set_output_device);
    super::usbaudio::set_hooks(u);
    swvolume::set_route_query(Some(|| {
        (player::output_is_bluetooth(), super::usbaudio::active(), super::usbaudio::has_volume_control())
    }));
    super::waveform::set_quiet_query(Some(player::quiet_ms));
    external::register();
}

/// Starts the playback thread (once).
pub fn init() -> bool {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.load(Relaxed) {
        return true;
    }
    growfile::set_reader_abort(Some(reader_should_abort));
    pcm::WAKE_FD.store(unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) }, Relaxed);
    register_hooks();
    alsa_controls::set_volume_percent(40); // audible on the dB taper
    alsa_controls::auto_set_output();
    alsa_controls::volume_safety_enforce_active();
    {
        let mut st = lock();
        st.stop_thread = false;
        st.set_play_request(false);
        st.stop_now();
    }
    // The name is what the watchdog's stall dump prints. The stack as glibc
    // gives a thread: the decoders run here.
    let spawned = std::thread::Builder::new().name("playback".into()).stack_size(8 << 20).spawn(thread_main);
    if spawned.is_err() {
        crate::log_err!("Audio: Failed to create background thread");
        return false;
    }
    STARTED.store(true, Relaxed);
    true
}

// ---------------------------------------------------------------------------
// The output route around mem (R3 Pro II: the HBC3000 FPGA bridge loses
// power, and the first route write after the wake powers it up again).
// ---------------------------------------------------------------------------

fn output_reinit_now() {
    let start = now_ms();
    alsa_controls::rewrite_output();
    alsa_controls::suspend_restore(); // the DAC back once the route is live
    crate::log_err!("audio: output re-init after resume done in {} ms", elapsed_ms(start));
}

/// The route re-written after the wake, on a low-priority thread while the
/// screen comes back; the card stays closed to everything else until done.
pub fn start_output_reinit_after_resume() {
    if alsa_controls::board_is_cs43131() {
        alsa_controls::suspend_restore(); // no HBC3000: nothing went down
        return;
    }
    crate::log_err!(
        "audio: output re-init after resume, route {}, in the background",
        alsa_controls::detect_output()
    );
    alsa_controls::output_reinit_begin();
    let run = || {
        alsa_controls::output_reinit_enter_thread();
        output_reinit_now();
        alsa_controls::output_reinit_leave_thread();
        alsa_controls::output_reinit_end();
    };
    let spawned = std::thread::Builder::new().name("outreinit".into()).spawn(move || {
        thread::be_low_priority(Some("outreinit"));
        run();
    });
    if let Err(e) = spawned {
        crate::log_err!("audio: no thread for the output re-init ({e}); done here");
        run();
    }
}

/// Against the pop as the R3 Pro II goes into mem: the route is moved to the
/// empty socket (the driver's own silent sequence) with the DAC muted, so
/// what loses power is an amplifier driving nothing. Called with the PCM
/// closed; the card stays closed until the re-init after the wake.
pub fn park_output_before_suspend() {
    if alsa_controls::board_is_cs43131() {
        return;
    }
    alsa_controls::wait_output_reinit();
    let x = alsa_controls::detect_output();
    if !(1..=3).contains(&x) {
        alsa_controls::output_reinit_begin();
        return; // not one of the analogue sockets
    }
    let y = alsa_controls::output_reinit_partner(x);
    alsa_controls::suspend_mute();
    crate::log_err!(
        "audio: output parked on {y} before mem (was {x}, balanced line out {})",
        alsa_controls::output_key() & 1
    );
    if cfg!(target_arch = "mips") {
        alsa_controls::set_control("Output Port Switch", y);
        sleep_ms(120); // the driver's mute and route change, before the power goes
        alsa_controls::note_output(y);
    }
    alsa_controls::output_reinit_begin();
}
