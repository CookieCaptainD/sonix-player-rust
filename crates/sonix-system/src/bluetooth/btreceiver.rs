//! `src/system/bluetooth/btreceiver.c`: Bluetooth receiver mode. A phone or
//! computer streams over A2DP; bluealsa decodes it, this thread reads the
//! capture PCM and writes it to the player's own output.

use super::bluetooth;
use crate::audio::{external, player};
use crate::core::{config, lang::tr};
use sonix_ffi::alsa::*;
use std::ffi::{CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// A bound on the worker's answer about the stream, not a delay.
const INFO_WAIT_MS: u32 = 1200;
const INFO_POLL_MS: u32 = 40;
/// SBC at 44.1: what every source must implement.
const FALLBACK_RATE: u32 = 44100;
const FALLBACK_CHANNELS: u32 = 2;
const FALLBACK_BITS: u32 = 16;
const CHUNK_FRAMES: usize = 512;
/// Both buffers short: a video on the phone has lips to match.
const CAPTURE_MS_DEFAULT: i64 = 80;
const OUTPUT_MS_DEFAULT: i64 = 120;
const BUFFER_MS_MIN: i64 = 30;
const BUFFER_MS_MAX: i64 = 750;
/// How long after the last frame the stream still counts as live.
const SILENCE_MS: u32 = 900;
const WATCH_MS: u32 = 1000;
const EMPTY_RECOVERIES: i32 = 40;
const FIRST_FRAME_MS: u32 = 3000;
const REOPEN_WAIT_MS: u32 = 5000;
const REOPEN_POLL_MS: u32 = 200;
const SILENT_RUNS_MAX: i32 = 3;
const SENDER_POLL_MS: u32 = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The mode is on and the capture thread is running.
    pub active: bool,
    /// ...and frames are actually arriving.
    pub streaming: bool,
    pub device: String,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits: u32,
    pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    PlayPause,
    Next,
    Prev,
}

struct Shared {
    running: bool,
    /// Threads alive, not whether one is: a quick re-entry finds the last
    /// one still winding down, and it leaves when its number is not current.
    threads_alive: i32,
    session_id: u32,
    state: State,
    serial: u32,
    last_frame_ms: u32,
}

static S: Mutex<Shared> = Mutex::new(Shared {
    running: false,
    threads_alive: 0,
    session_id: 0,
    state: State {
        active: false,
        streaming: false,
        device: String::new(),
        codec: String::new(),
        sample_rate: 0,
        channels: 0,
        bits: 0,
        error: String::new(),
    },
    serial: 0,
    last_frame_ms: 0,
});

fn st() -> MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u32 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u32 | 1
}

fn sleep_ms(ms: u32) {
    std::thread::sleep(Duration::from_millis(ms as u64));
}

fn buffer_ms(key: &str, fallback: i64) -> u32 {
    config::main().get_int("bluetooth", key, fallback).clamp(BUFFER_MS_MIN, BUFFER_MS_MAX) as u32
}

impl Shared {
    fn touch(&mut self) {
        self.serial = self.serial.wrapping_add(1);
    }
    fn sounding(&self) -> bool {
        self.last_frame_ms != 0 && now_ms().wrapping_sub(self.last_frame_ms) < SILENCE_MS
    }
}

fn set_error(text: &str) {
    let mut s = st();
    s.state.error = text.to_string();
    s.last_frame_ms = 0;
    s.touch();
}

pub fn available() -> bool {
    bluetooth::receiver_device().is_some()
}

pub fn is_active() -> bool {
    st().state.active
}

pub fn is_streaming() -> bool {
    let s = st();
    s.state.active && s.sounding()
}

pub fn state() -> State {
    let s = st();
    let mut out = s.state.clone();
    out.streaming = s.state.active && s.sounding();
    out
}

pub fn serial() -> u32 {
    st().serial
}

// ---------------------------------------------------------------------------
// what the link is carrying
// ---------------------------------------------------------------------------

/// Asks the worker and waits, up to a bound. Only an answer newer than the
/// question counts: at a codec change the cache holds the torn-down format,
/// and a PCM opened on that succeeds and never carries a frame. False with
/// the fallback numbers when bluealsa did not answer.
fn read_stream_info() -> (bool, bluetooth::Stream, u32) {
    let before = bluetooth::receiver_stream_serial();
    bluetooth::refresh_receiver();
    let mut waited = 0;
    while waited < INFO_WAIT_MS {
        sleep_ms(INFO_POLL_MS);
        waited += INFO_POLL_MS;
        let answered = bluetooth::receiver_stream_serial();
        if answered != before {
            if let Some(info) = bluetooth::receiver_stream().filter(|i| i.rate > 0) {
                return (true, info, answered);
            }
        }
    }
    crate::log_err!("btreceiver: bluealsa did not say what it is decoding; assuming SBC {FALLBACK_RATE} Hz");
    let info = bluetooth::Stream {
        rate: FALLBACK_RATE,
        channels: FALLBACK_CHANNELS,
        bits: FALLBACK_BITS,
        ..Default::default()
    };
    (false, info, bluetooth::receiver_stream_serial())
}

fn publish_format(device: &str, info: &bluetooth::Stream) {
    let mut s = st();
    s.state.device = device.to_string();
    s.state.codec = info.codec.clone();
    s.state.sample_rate = info.rate;
    s.state.channels = info.channels;
    s.state.bits = info.bits;
    s.touch();
}

// ---------------------------------------------------------------------------
// the capture loop
// ---------------------------------------------------------------------------

fn alsa_error(err: i32) -> String {
    unsafe { CStr::from_ptr(snd_strerror(err)) }.to_string_lossy().into_owned()
}

struct Capture(*mut snd_pcm_t);

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { snd_pcm_close(self.0) };
    }
}

/// Opened for capture: the bluealsa plugin then picks the A2DP sink PCM, so
/// the same name means the headphones elsewhere and the phone here.
fn open_capture(mac: &str, rate: u32, channels: u32, bits: u32) -> Option<Capture> {
    let device = format!("bluealsa:DEV={mac},PROFILE=a2dp");
    let name = CString::new(device.as_str()).ok()?;
    let mut raw = std::ptr::null_mut();
    let err = unsafe { snd_pcm_open(&mut raw, name.as_ptr(), SND_PCM_STREAM_CAPTURE, 0) };
    if err < 0 {
        crate::log_err!("btreceiver: {device} would not open for capture: {}", alsa_error(err));
        return None;
    }
    let pcm = Capture(raw);
    let format = if bits == 32 { SND_PCM_FORMAT_S32_LE } else { SND_PCM_FORMAT_S16_LE };
    // No resampling: the rate is the sender's.
    let latency = buffer_ms("receiver_capture_ms", CAPTURE_MS_DEFAULT) * 1000;
    let err = unsafe { snd_pcm_set_params(pcm.0, format, SND_PCM_ACCESS_RW_INTERLEAVED, channels, rate, 0, latency) };
    if err < 0 {
        crate::log_err!("btreceiver: {rate} Hz {channels} ch {bits} bit refused: {}", alsa_error(err));
        return None;
    }
    Some(pcm)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
    /// Nothing more to try: the mode ends.
    Over,
    /// The configuration moved; open whatever replaced it.
    Again,
    /// Nothing to open right now, which may be temporary.
    NoPcm,
}

fn session_live(session: u32) -> bool {
    let s = st();
    s.running && session == s.session_id
}

/// 16-bit frames left-justified into 32-bit words: what this DAC takes.
fn widen_s16(src: &[u8], out: &mut Vec<u8>) {
    out.clear();
    for pair in src.chunks_exact(2) {
        let wide = (u16::from_le_bytes([pair[0], pair[1]]) as u32) << 16;
        out.extend_from_slice(&wide.to_le_bytes());
    }
}

/// One session on one PCM. `may_guess` only on the last attempt; `watchdog`
/// arms the first-frame check. Returns the outcome and whether a frame came.
fn capture_session(mac: &str, name: &str, may_guess: bool, watchdog: bool, session: u32) -> (Session, bool) {
    let (told, info, info_serial) = read_stream_info();
    if !told && !may_guess {
        return (Session::NoPcm, false);
    }
    let rate = if info.rate != 0 { info.rate } else { FALLBACK_RATE };
    let channels = if info.channels != 0 { info.channels } else { FALLBACK_CHANNELS };
    let in_bits = if info.bits != 0 { info.bits } else { FALLBACK_BITS };
    publish_format(name, &info);

    let Some(pcm) = open_capture(mac, rate, channels, in_bits) else { return (Session::NoPcm, false) };

    // 32 first: the path the hardware is known to take.
    let out_ms = buffer_ms("receiver_output_ms", OUTPUT_MS_DEFAULT);
    let mut widen = false;
    let mut opened = false;
    if in_bits == 16 {
        opened = external::begin_latency(rate, channels, 32, out_ms);
        widen = opened;
    }
    if !opened {
        opened = external::begin_latency(rate, channels, in_bits, out_ms);
    }
    if !opened {
        crate::log_err!("btreceiver: the output would not take {rate} Hz {in_bits} bit");
        set_error(&tr("btreceiver_output_refused"));
        return (Session::Over, false);
    }

    let in_frame = channels as usize * (in_bits as usize / 8);
    let mut chunk = vec![0u8; CHUNK_FRAMES * in_frame];
    let mut wide = Vec::with_capacity(if widen { CHUNK_FRAMES * channels as usize * 4 } else { 0 });
    crate::log_err!(
        "btreceiver: {mac} is sending {} {rate} Hz {channels} ch {in_bits} bit",
        if info.codec.is_empty() { "?" } else { &info.codec }
    );
    // The PCM is open: whatever the last attempt complained about is over.
    set_error("");

    let mut again = false;
    let mut heard = false;
    let mut empty = 0;
    let began = now_ms();
    let mut watched = now_ms();
    while session_live(session) {
        // A codec change on the phone is a new transport: asked outright once
        // a second, and only an answer newer than this session's counts.
        if now_ms().wrapping_sub(watched) >= WATCH_MS {
            watched = now_ms();
            bluetooth::refresh_receiver();
            let answered = bluetooth::receiver_stream_serial();
            if answered != info_serial {
                if let Some(now) = bluetooth::receiver_stream().filter(|n| n.rate > 0) {
                    if now.rate != rate || now.channels != channels || now.bits != in_bits || now.codec != info.codec {
                        crate::log_err!(
                            "btreceiver: the sender moved to {} {} Hz {} bit; opening it again",
                            if now.codec.is_empty() { "?" } else { &now.codec },
                            now.rate,
                            now.bits
                        );
                        again = true;
                        break;
                    }
                }
            }
        }
        // A PCM on a transport that is gone never delivers and never fails;
        // the sender's AVRCP status tells it from a pause.
        if watchdog && !heard && now_ms().wrapping_sub(began) >= FIRST_FRAME_MS && bluetooth::receiver_playing() {
            crate::log_err!(
                "btreceiver: {mac} says it is playing and nothing has arrived in {FIRST_FRAME_MS} ms; this PCM is not \
                 the live one"
            );
            again = true;
            break;
        }

        let got = unsafe { snd_pcm_readi(pcm.0, chunk.as_mut_ptr().cast(), CHUNK_FRAMES as _) };
        if got < 0 {
            // An overrun or a suspend is common: the sender pauses between tracks.
            empty += 1;
            if unsafe { snd_pcm_recover(pcm.0, got as i32, 1) } == 0 && empty < EMPTY_RECOVERIES {
                let mut s = st();
                s.last_frame_ms = 0;
                s.touch();
                continue;
            }
            crate::log_err!("btreceiver: the stream stopped: {}", alsa_error(got as i32));
            again = true;
            break;
        }
        if got == 0 {
            continue;
        }
        empty = 0;
        heard = true;
        {
            let mut s = st();
            let was = s.sounding();
            s.last_frame_ms = now_ms();
            if !was {
                s.state.error.clear();
                s.touch(); // silence to sound is worth redrawing for
            }
        }
        let frames = got as usize;
        if widen {
            widen_s16(&chunk[..frames * in_frame], &mut wide);
            external::write(&wide, frames);
        } else {
            external::write(&chunk[..frames * in_frame], frames);
        }
    }
    external::end();
    drop(pcm);
    (if again { Session::Again } else { Session::Over }, heard)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reopen {
    /// Ask bluealsa again and open what it names.
    Try,
    /// The window is up: one attempt on the fallback numbers.
    Guess,
    /// And then the mode ends.
    GiveUp,
}

/// Counted, not timed: there is always exactly one last guess.
fn reopen_decision(blind: bool, blind_for_ms: u32, guessed: bool) -> Reopen {
    if !blind || blind_for_ms < REOPEN_WAIT_MS {
        Reopen::Try
    } else if guessed {
        Reopen::GiveUp
    } else {
        Reopen::Guess
    }
}

/// Waits while the sender is connected with its stream idle. True when it
/// started or went, false when the mode ended.
fn wait_while_idle(session: u32) -> bool {
    while session_live(session) {
        if bluetooth::receiver_sending().0 != 0 {
            return true;
        }
        sleep_ms(SENDER_POLL_MS);
    }
    false
}

/// After a sending sender would not open: waits for its stream to change or
/// for it to go.
fn wait_for_stream_change(session: u32) -> bool {
    let at = bluetooth::receiver_sending().1;
    while session_live(session) {
        let (sending, now) = bluetooth::receiver_sending();
        if !available() || (now != at && sending == 1) {
            return true;
        }
        sleep_ms(SENDER_POLL_MS);
    }
    false
}

fn capture_loop(session: u32) {
    // The device, kept when a lookup comes back empty mid codec change.
    let Some((mut mac, mut name)) = bluetooth::receiver_device() else {
        set_error(&tr("btreceiver_nothing_streaming"));
        return;
    };
    let refresh = |mac: &mut String, name: &mut String| match bluetooth::receiver_device() {
        Some((m, n)) => {
            *mac = m;
            *name = n;
            true
        }
        None => false,
    };

    let mut blind = false;
    let mut guessed = false;
    let mut blind_since = 0u32;
    let mut silent_runs = 0;
    loop {
        let what = reopen_decision(blind, if blind { now_ms().wrapping_sub(blind_since) } else { 0 }, guessed);
        if what == Reopen::GiveUp {
            set_error(&tr("btreceiver_stream_failed"));
            if !refresh(&mut mac, &mut name) {
                crate::log_err!("btreceiver: nothing to open in {REOPEN_WAIT_MS} ms; the mode is over");
                break;
            }
            crate::log_err!(
                "btreceiver: nothing to open in {REOPEN_WAIT_MS} ms; trying again when {mac}'s stream changes"
            );
            if !wait_for_stream_change(session) {
                break;
            }
            blind = false;
            guessed = false;
            continue;
        }
        guessed |= what == Reopen::Guess;

        // Armed until it has been wrong three times: past that the silence
        // is the sender's.
        let watchdog = silent_runs < SILENT_RUNS_MAX;
        let (result, heard) = capture_session(&mac, &name, what == Reopen::Guess, watchdog, session);
        if heard {
            silent_runs = 0;
        } else if watchdog && result != Session::NoPcm {
            silent_runs += 1;
            if silent_runs >= SILENT_RUNS_MAX {
                crate::log_err!("btreceiver: {SILENT_RUNS_MAX} sessions in a row with no audio; leaving the next one alone");
            }
        }
        if result == Session::Over {
            break;
        }
        let go = {
            let mut s = st();
            s.last_frame_ms = 0;
            s.touch();
            s.running && session == s.session_id
        };
        if !go {
            break;
        }

        let nothing_there = result == Session::NoPcm || !refresh(&mut mac, &mut name);
        if !nothing_there {
            blind = false;
            guessed = false;
        } else if bluetooth::receiver_sending().0 == 0 {
            crate::log_err!("btreceiver: {mac} is connected and sending nothing; waiting for it to start");
            if !wait_while_idle(session) {
                break;
            }
            crate::log_err!("btreceiver: {mac} has started sending");
            blind = false;
            guessed = false;
            continue;
        } else if !blind {
            blind = true;
            blind_since = now_ms();
        }
        // Also between good sessions: a stream restarting in a tight loop
        // would spin this thread.
        sleep_ms(REOPEN_POLL_MS);
    }
}

fn capture_worker(session: u32) {
    // Not background: in this mode this thread is the playback path.
    let rt = config::main().get_int("bluetooth", "receiver_rt_priority", 10) as i32;
    if rt > 0 {
        crate::core::thread::be_realtime(Some("btreceive"), rt);
    } else {
        crate::core::thread::be_background(Some("btreceive"));
    }
    capture_loop(session);
    {
        let mut s = st();
        s.threads_alive -= 1;
        // Only the current session speaks for the mode.
        if session == s.session_id {
            s.last_frame_ms = 0;
            s.state.active = false;
            s.running = false;
            s.touch();
        }
    }
    crate::log_err!("btreceiver: the capture thread has finished");
}

pub fn start() -> bool {
    {
        // A session that is up, not a thread still closing from the last visit.
        let s = st();
        if s.state.active && s.running {
            return true;
        }
    }
    if !available() {
        return false;
    }
    // One PCM takes one writer.
    player::stop();
    let mine = {
        let mut s = st();
        s.state = State { active: true, ..Default::default() };
        s.running = true;
        s.session_id = s.session_id.wrapping_add(1);
        s.threads_alive += 1;
        s.touch();
        s.session_id
    };
    if std::thread::Builder::new().name("btreceive".into()).spawn(move || capture_worker(mine)).is_err() {
        let mut s = st();
        s.state.active = false;
        s.running = false;
        s.threads_alive -= 1;
        s.state.error = tr("btreceiver_not_enough_memory");
        s.touch();
        return false;
    }
    true
}

pub fn stop() {
    let was = {
        let mut s = st();
        let was = s.state.active || s.threads_alive > 0;
        s.running = false;
        // Nothing of the sender survives the mode.
        s.state = State::default();
        s.touch();
        was
    };
    if !was {
        return;
    }
    // A phone playing on into nothing has to be paused by hand.
    bluetooth::receiver_command("Pause");
    // Not joined: `running` is false, so it writes no further frame.
    crate::log_err!("btreceiver: receiver mode off");
}

/// The sender is asked, its AVRCP status being the only reliable answer.
pub fn key(key: Key) -> bool {
    if !is_active() {
        return false;
    }
    match key {
        Key::Next => bluetooth::receiver_command("Next"),
        Key::Prev => bluetooth::receiver_command("Previous"),
        Key::PlayPause => {
            let playing = bluetooth::receiver_playing();
            bluetooth::receiver_command(if playing { "Pause" } else { "Play" });
            // Said now: a second press before the signal must read the new answer.
            bluetooth::receiver_note_playing(!playing);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopen_has_exactly_one_guess() {
        assert_eq!(reopen_decision(false, 99_999, false), Reopen::Try);
        assert_eq!(reopen_decision(true, REOPEN_WAIT_MS - 1, false), Reopen::Try);
        assert_eq!(reopen_decision(true, REOPEN_WAIT_MS, false), Reopen::Guess);
        assert_eq!(reopen_decision(true, REOPEN_WAIT_MS * 9, true), Reopen::GiveUp);
    }

    #[test]
    fn widening_left_justifies() {
        let mut out = Vec::new();
        widen_s16(&[0x34, 0x12, 0xff, 0xff], &mut out);
        assert_eq!(out, [0, 0, 0x34, 0x12, 0, 0, 0xff, 0xff]);
    }
}
