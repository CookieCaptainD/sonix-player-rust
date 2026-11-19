//! `src/system/remote/airplay.c`: AirPlay the way the stock firmware does
//! it. shairport (`-o ot`) has no ALSA: it writes raw S16_LE 44.1 kHz stereo
//! into /var/run/airplay_socket_server, served by the player, and one-shot
//! metadata messages into /var/run/airplay_meta_server. The sockets listen
//! before sys_server is asked to start it (it connects once, never again).
//! A ring with back-pressure sits between the socket and the DAC: reads are
//! shairport's clock, and a reader blocked in the DAC would deadlock it.

use crate::audio::{external, player};
use crate::core::config;
use crate::device::sysserver;
use std::io::{ErrorKind, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const PCM_SOCKET: &str = "/var/run/airplay_socket_server";
const META_SOCKET: &str = "/var/run/airplay_meta_server";
const SHAIRPORT_BIN: &str = "/usr/bin/shairport";
const SHAIRPORT_ON: &str = "/usr/bin/shairport_on.sh";
const SHAIRPORT_OFF: &str = "/usr/bin/shairport_off.sh";
const NAME_FALLBACK: &str = "HiBy Music";
/// shairport is fixed at 44.1 kHz, 16 bit, stereo.
const RATE: u32 = 44100;
const CHANNELS: u32 = 2;
const FRAME_BYTES: usize = 4;
/// The stock player opens 32-bit and shifts each sample up: the known path.
const OUT_BITS: u32 = 32;
const POLL_MS: u64 = 200;
/// ~190 ms of slack; with back-pressure the ring settles full.
const RING_BYTES: usize = 8192 * FRAME_BYTES;
/// shairport-sync's own default; the ring in front absorbs Wi-Fi hiccups.
const ALSA_BUFFER_MS: u32 = 200;
/// How long a push waits before deciding the output is wedged.
const RING_WAIT_MS: u64 = 3000;
const CHUNK_BYTES: usize = 2048;
/// Long enough for a gap between tracks, short enough not to hold the DAC overnight.
const IDLE_HANDBACK_MS: i64 = 5000;
pub const TEXT_MAX: usize = 256;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// A sender has claimed the stream.
    pub connected: bool,
    /// ...and audio is arriving.
    pub playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: String,
}

struct Shared {
    state: State,
    serial: u32,
    last_audio: Option<Instant>,
}

static S: Mutex<Shared> = Mutex::new(Shared {
    state: State { connected: false, playing: false, title: String::new(), artist: String::new(), album: String::new(), genre: String::new() },
    serial: 0,
    last_audio: None,
});

fn st() -> MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

static STOPPING: AtomicBool = AtomicBool::new(true);
/// The audio socket is held: shairport keeps it for its whole life.
static STREAM_LIVE: AtomicBool = AtomicBool::new(false);
/// Local playback asked for the DAC back.
static RELEASE: AtomicBool = AtomicBool::new(false);

fn session_clear() {
    let mut s = st();
    s.state = State::default();
    s.last_audio = None;
    s.serial = s.serial.wrapping_add(1);
}

fn set_connected(on: bool) {
    let mut s = st();
    if s.state.connected != on {
        s.state.connected = on;
        s.serial = s.serial.wrapping_add(1);
    }
}

fn set_playing(on: bool) {
    let mut s = st();
    if s.state.playing != on {
        s.state.playing = on;
        s.serial = s.serial.wrapping_add(1);
    }
    if on {
        s.last_audio = Some(Instant::now());
    }
}

pub fn state() -> State {
    st().state.clone()
}

pub fn serial() -> u32 {
    st().serial
}

/// Milliseconds since audio last arrived, -1 when none ever has.
pub fn silent_ms() -> i64 {
    st().last_audio.map_or(-1, |t| t.elapsed().as_millis() as i64)
}

/// The Bluetooth and AirPlay name the firmware keeps.
pub fn name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let path = format!("{}/bt_name", crate::core::respath::RESOURCE_DIR);
        let n: String = std::fs::read_to_string(path).unwrap_or_default().lines().next().unwrap_or("").chars().take(79).collect();
        let n = n.trim_end_matches(|c: char| (c as u32) <= 0x20).to_string();
        if n.is_empty() {
            NAME_FALLBACK.to_string()
        } else {
            n
        }
    })
    .clone()
}

/// Spaces as '%' (shairport turns them back), the rest the shell would eat
/// made safe: sys_server passes this to system() unquoted.
fn name_for_wire() -> String {
    let (out, changed) = sysserver::safe_bare(&name().replace(' ', "%"));
    if changed {
        crate::log_info!("airplay: the name holds characters the daemon's shell would eat; advertising \"{out}\"");
    }
    out
}

pub fn available() -> bool {
    use std::os::unix::fs::PermissionsExt;
    [SHAIRPORT_BIN, SHAIRPORT_ON, SHAIRPORT_OFF].iter().all(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
}

// ---------------------------------------------------------------------------
// sockets
// ---------------------------------------------------------------------------

fn make_server(path: &str) -> Option<UnixListener> {
    let _ = std::fs::remove_file(path); // a stale file from a crash
    match UnixListener::bind(path) {
        Ok(l) => {
            let _ = l.set_nonblocking(true);
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
            Some(l)
        }
        Err(e) => {
            crate::log_err!("airplay: bind({path}): {e}");
            None
        }
    }
}

/// accept() that looks at the stop flag every POLL_MS.
fn accept_poll(l: &UnixListener) -> Option<UnixStream> {
    match l.accept() {
        Ok((s, _)) => {
            let _ = s.set_nonblocking(false);
            let _ = s.set_read_timeout(Some(Duration::from_millis(POLL_MS)));
            Some(s)
        }
        Err(_) => {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            None
        }
    }
}

/// Some(0): the peer went; None: nothing this time.
fn recv_poll(s: &mut UnixStream, buf: &mut [u8]) -> Option<usize> {
    match s.read(buf) {
        Ok(n) => Some(n),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => None,
        Err(_) => Some(0),
    }
}

// ---------------------------------------------------------------------------
// the ring
// ---------------------------------------------------------------------------

struct Ring {
    data: Vec<u8>,
    read: usize,
    fill: usize,
    dropped: usize,
    last_drop_log: Option<Instant>,
}

static RING: Mutex<Option<Ring>> = Mutex::new(None);
static RING_DATA: Condvar = Condvar::new();
static RING_SPACE: Condvar = Condvar::new();

fn ring_reset() {
    *RING.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Ring { data: vec![0; RING_BYTES], read: 0, fill: 0, dropped: 0, last_drop_log: None });
}

/// Waits for room (this wait paces shairport); after RING_WAIT_MS the
/// oldest whole frames go.
fn ring_push(mut data: &[u8]) {
    if data.len() > RING_BYTES {
        data = &data[data.len() - RING_BYTES..];
    }
    let mut g = RING.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = Instant::now() + Duration::from_millis(RING_WAIT_MS);
    while g.as_ref().is_some_and(|r| data.len() > RING_BYTES - r.fill) && !STOPPING.load(Relaxed) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        g = RING_SPACE.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
    }
    let Some(r) = g.as_mut() else { return };
    let free = RING_BYTES - r.fill;
    if data.len() > free {
        let mut drop = data.len() - free;
        // Whole frames only, or left and right swap for the rest of the session.
        drop += (FRAME_BYTES - drop % FRAME_BYTES) % FRAME_BYTES;
        drop = drop.min(r.fill);
        r.read = (r.read + drop) % RING_BYTES;
        r.fill -= drop;
        r.dropped += drop / FRAME_BYTES;
        if r.last_drop_log.is_none_or(|t| t.elapsed().as_millis() > 2000) {
            r.last_drop_log = Some(Instant::now());
            crate::log_info!("airplay: the output is behind; {} frames dropped so far", r.dropped);
        }
    }
    let at = (r.read + r.fill) % RING_BYTES;
    let first = data.len().min(RING_BYTES - at);
    r.data[at..at + first].copy_from_slice(&data[..first]);
    r.data[..data.len() - first].copy_from_slice(&data[first..]);
    r.fill += data.len();
    RING_DATA.notify_one();
}

/// Whole frames, waiting up to POLL_MS; 0 when nothing came.
fn ring_pop(out: &mut [u8]) -> usize {
    let mut g = RING.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|r| r.fill < FRAME_BYTES) && !STOPPING.load(Relaxed) {
        g = RING_DATA.wait_timeout(g, Duration::from_millis(POLL_MS)).unwrap_or_else(|e| e.into_inner()).0;
    }
    let Some(r) = g.as_mut() else { return 0 };
    let mut n = r.fill.min(out.len());
    n -= n % FRAME_BYTES;
    let first = n.min(RING_BYTES - r.read);
    out[..first].copy_from_slice(&r.data[r.read..r.read + first]);
    out[first..n].copy_from_slice(&r.data[..n - first]);
    r.read = (r.read + n) % RING_BYTES;
    r.fill -= n;
    if n > 0 {
        RING_SPACE.notify_one();
    }
    n
}

// ---------------------------------------------------------------------------
// the threads
// ---------------------------------------------------------------------------

/// Only drains the socket: never busy with anything else.
fn pcm_worker(listener: UnixListener) {
    let mut buf = vec![0u8; CHUNK_BYTES];
    while !STOPPING.load(Relaxed) {
        let Some(mut s) = accept_poll(&listener) else { continue };
        crate::log_info!("airplay: audio stream connected");
        STREAM_LIVE.store(true, Relaxed);
        while !STOPPING.load(Relaxed) {
            match recv_poll(&mut s, &mut buf) {
                Some(0) => break, // shairport closed or was killed
                None => {
                    // A gap: ordinary between tracks and while paused.
                    if silent_ms() > 1500 {
                        set_playing(false);
                    }
                }
                Some(n) => {
                    ring_push(&buf[..n]);
                    set_playing(true);
                }
            }
        }
        STREAM_LIVE.store(false, Relaxed);
        crate::log_info!("airplay: audio stream closed");
        // Losing it means the process is gone, not that a track ended.
        session_clear();
    }
}

/// Feeds the DAC; real time, because it is the playback path.
fn play_worker() {
    let rt = config::main().get_int("airplay", "rt_priority", 10) as i32;
    if rt > 0 {
        crate::core::thread::be_realtime(Some("airplay"), rt);
    }
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut wide: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 2);
    let (mut open, mut widen) = (false, true);
    while !STOPPING.load(Relaxed) {
        let n = ring_pop(&mut chunk);
        if n == 0 {
            // The DAC goes back with the stream gone, when asked, or after a
            // silence no sender can be mid-song in -- not at a track change.
            let idle = silent_ms() >= IDLE_HANDBACK_MS;
            let asked = RELEASE.load(Relaxed);
            if open && (!STREAM_LIVE.load(Relaxed) || asked || idle) {
                crate::log_info!(
                    "airplay: output handed back ({})",
                    if !STREAM_LIVE.load(Relaxed) { "the stream is gone" } else if asked { "asked for" } else { "silent" }
                );
                external::end();
                open = false;
            }
            RELEASE.store(false, Relaxed);
            continue;
        }
        RELEASE.store(false, Relaxed);
        if !open {
            // One PCM, one writer: a local track gives the device up.
            if player::status() == player::Status::Playing {
                crate::log_info!("airplay: a sender started; pausing the local track");
                player::pause();
            }
            if external::begin_latency(RATE, CHANNELS, OUT_BITS, ALSA_BUFFER_MS) {
                widen = true;
            } else if external::begin_latency(RATE, CHANNELS, 16, ALSA_BUFFER_MS) {
                widen = false;
                crate::log_info!("airplay: the output would not take 32 bits; sending 16 straight through");
            } else {
                crate::log_err!("airplay: could not open the output; dropping what arrives");
                continue;
            }
            open = true;
            set_connected(true);
        }
        let frames = n / FRAME_BYTES;
        if widen {
            // Left-justified: the sample is the top half, the bottom zero.
            wide.clear();
            for pair in chunk[..n].chunks_exact(2) {
                wide.extend_from_slice(&[0, 0, pair[0], pair[1]]);
            }
            external::write(&wide, frames);
        } else {
            external::write(&chunk[..n], frames);
        }
    }
    if open {
        external::end();
    }
}

/// "AIRPLAY:TITLE:5:Hello" -> "Hello"; the length trusted only as far as
/// what arrived.
fn copy_tagged(msg: &[u8], key: &str) -> Option<String> {
    let rest = msg.strip_prefix(key.as_bytes())?.strip_prefix(b":")?;
    let digits = rest.iter().take_while(|c| **c != b':').count();
    if digits == 0 || digits > 15 || !rest[..digits].iter().all(u8::is_ascii_digit) || rest.get(digits) != Some(&b':') {
        return None;
    }
    let declared: usize = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
    let payload = &rest[digits + 1..];
    let len = declared.min(payload.len()).min(TEXT_MAX - 1);
    Some(String::from_utf8_lossy(&payload[..len]).into_owned())
}

fn set_text(field: fn(&mut State) -> &mut String, msg: &[u8], key: &str) {
    let value = copy_tagged(msg, key).unwrap_or_default();
    let mut s = st();
    if *field(&mut s.state) != value {
        *field(&mut s.state) = value;
        s.serial = s.serial.wrapping_add(1);
    }
}

/// In the firmware's own prefix order.
fn handle_meta(msg: &[u8]) {
    let starts = |p: &str| msg.starts_with(p.as_bytes());
    if starts("AIRPLAY:ARTIST") {
        set_text(|s| &mut s.artist, msg, "AIRPLAY:ARTIST");
    } else if starts("AIRPLAY:ALBUM") {
        set_text(|s| &mut s.album, msg, "AIRPLAY:ALBUM");
    } else if starts("AIRPLAY:GENRE") {
        set_text(|s| &mut s.genre, msg, "AIRPLAY:GENRE");
    } else if starts("AIRPLAY:TITLE") {
        set_text(|s| &mut s.title, msg, "AIRPLAY:TITLE");
    } else if starts("AIRPLAY:COVER") || starts("AIRPLAY:NO_COVER") || starts("AIRPLAY:SERVER_OPEN") {
        // The artwork is ignored: shairport deletes it before every new one.
    } else if starts("AIRPLAY:CONNECT") {
        set_connected(true);
    } else if starts("AIRPLAY:OT_CLOSE") {
        set_playing(false);
    } else if starts("AIRPLAY:SERVER_CLOSE") {
        session_clear(); // the last thing shairport sends
    } else {
        crate::log_info!("airplay: unrecognised metadata '{}'", String::from_utf8_lossy(msg));
    }
}

/// One connection, one message, then closed by the sender.
fn meta_worker(listener: UnixListener) {
    while !STOPPING.load(Relaxed) {
        let Some(mut s) = accept_poll(&listener) else { continue };
        let mut msg = vec![0u8; 384];
        if let Some(n) = recv_poll(&mut s, &mut msg).filter(|n| *n > 0) {
            handle_meta(&msg[..n]);
        }
    }
}

// ---------------------------------------------------------------------------
// up and down, on the control thread
// ---------------------------------------------------------------------------

struct Threads(Vec<std::thread::JoinHandle<()>>);

static THREADS: Mutex<Threads> = Mutex::new(Threads(Vec::new()));

fn service_start() {
    session_clear();
    ring_reset();
    STREAM_LIVE.store(false, Relaxed);
    STOPPING.store(false, Relaxed);
    // Listening BEFORE sys_server hears of it.
    let (Some(pcm), Some(meta)) = (make_server(PCM_SOCKET), make_server(META_SOCKET)) else {
        crate::log_err!("airplay: could not open the servers; not starting shairport");
        let _ = std::fs::remove_file(PCM_SOCKET);
        let _ = std::fs::remove_file(META_SOCKET);
        STOPPING.store(true, Relaxed);
        return;
    };
    let mut t = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    t.0.extend(std::thread::Builder::new().name("airplay pcm".into()).spawn(move || pcm_worker(pcm)).ok());
    t.0.extend(std::thread::Builder::new().name("airplay".into()).spawn(play_worker).ok());
    t.0.extend(std::thread::Builder::new().name("airplay meta".into()).spawn(move || meta_worker(meta)).ok());
    drop(t);
    let command = format!("SHAIRPORT:TURN_ON:{}", name_for_wire());
    let reply = sysserver::request(&command).unwrap_or_default();
    crate::log_info!("airplay: '{command}' -> {}", if reply.is_empty() { "(no reply)" } else { &reply });
}

fn service_stop() {
    // Ask first: shairport's deinit closes the socket cleanly.
    let reply = sysserver::request("SHAIRPORT:TURN_OFF").unwrap_or_default();
    crate::log_info!("airplay: turn off -> {}", if reply.is_empty() { "(no reply)" } else { &reply });
    STOPPING.store(true, Relaxed);
    RING_DATA.notify_all();
    RING_SPACE.notify_all();
    let threads = std::mem::take(&mut THREADS.lock().unwrap_or_else(|e| e.into_inner()).0);
    for t in threads {
        let _ = t.join();
    }
    let _ = std::fs::remove_file(PCM_SOCKET);
    let _ = std::fs::remove_file(META_SOCKET);
    // A thread that never started would leave the DAC held.
    external::end();
    ring_reset();
    session_clear();
}

/// (desired, actual)
static CTL: Mutex<(bool, bool, bool)> = Mutex::new((false, false, false));
static CTL_COND: Condvar = Condvar::new();

fn ctl() -> MutexGuard<'static, (bool, bool, bool)> {
    CTL.lock().unwrap_or_else(|e| e.into_inner())
}

fn ctl_worker() {
    loop {
        let want = {
            let mut c = ctl();
            while c.0 == c.1 {
                c = CTL_COND.wait(c).unwrap_or_else(|e| e.into_inner());
            }
            c.0
        };
        if want {
            service_start();
        } else {
            service_stop();
        }
        ctl().1 = want;
    }
}

/// Returns at once; a local track pauses only when a sender actually starts.
pub fn set_enabled(on: bool) {
    external::set_release_cb(Some(release_output));
    let mut c = ctl();
    if !c.2 {
        if std::thread::Builder::new().name("airplay ctl".into()).spawn(ctl_worker).is_err() {
            crate::log_err!("airplay: no control thread; AirPlay unavailable");
            return;
        }
        c.2 = true;
    }
    c.0 = on;
    CTL_COND.notify_one();
}

pub fn enabled() -> bool {
    ctl().0
}

pub fn running() -> bool {
    let c = ctl();
    c.0 && c.1
}

/// The DAC back for local playback; refused while a sender is mid-song.
pub fn release_output() -> bool {
    if !running() {
        return true;
    }
    if state().playing {
        return false;
    }
    RELEASE.store(true, Relaxed);
    RING_DATA.notify_all();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_messages() {
        assert_eq!(copy_tagged(b"AIRPLAY:TITLE:5:Hello world", "AIRPLAY:TITLE").as_deref(), Some("Hello"));
        assert_eq!(copy_tagged(b"AIRPLAY:TITLE:99:Hi", "AIRPLAY:TITLE").as_deref(), Some("Hi"));
        assert_eq!(copy_tagged(b"AIRPLAY:TITLE:x:Hi", "AIRPLAY:TITLE"), None);
        handle_meta(b"AIRPLAY:ARTIST:3:Ann");
        assert_eq!(state().artist, "Ann");
        handle_meta(b"AIRPLAY:SERVER_CLOSE");
        assert_eq!(state(), State::default());
    }

    #[test]
    fn ring_keeps_frames_whole() {
        ring_reset();
        STOPPING.store(true, Relaxed); // no waiting in a test
        ring_push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut out = [0u8; 6];
        assert_eq!(ring_pop(&mut out), 4);
        assert_eq!(&out[..4], &[1, 2, 3, 4]);
    }
}
