//! `src/system/remote/dlna.c`: DLNA the stock way. /usr/bin/dmrd (HiBy's
//! gmediarender, started by sys_server) speaks UPnP and talks to the player
//! over two UNIX sockets: commands arrive on /data/dmr_streamer (served
//! here), position and events go to /data/dmr_control (dmrd's). dmrd sends a
//! URL, the player downloads it to the card and plays it as it grows.

use crate::core::lang::tr;
use crate::decode::growfile;
use crate::device::sysserver;
use crate::net::http::{self, Waker};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

const STREAMER_SOCKET: &str = "/data/dmr_streamer";
const CONTROL_SOCKET: &str = "/data/dmr_control";
const DMRD_BIN: &str = "/usr/bin/dmrd";
const SYSSERVER_SOCKET_PATH: &str = "/var/run/sys_server";
const COMMAND_MAX: usize = 2048;
/// The phone is on the LAN: it answers at once or is gone.
const FETCH_TIMEOUT_SECS: u32 = 10;
const FETCH_CHUNK: usize = 32768;
/// One hop away: half a megabyte covers any header.
const FETCH_PREBUFFER: i64 = 512 * 1024;
const POSITION_EVERY_MS: u64 = 1000;
const HEARTBEAT_TICK_MS: u64 = 100;
const CMD_QUEUE: usize = 8;
const OUTBOX: usize = 8;
pub const CACHE_DIR: &str = ".local/dlna-cache";
pub const TEXT_MAX: usize = 256;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// A controller has sent something.
    pub connected: bool,
    /// The track is downloading.
    pub fetching: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// `path` is ready to play from `position`.
    Play { path: String, position: f64 },
    Pause,
    Resume,
    Stop,
    Seek(f64),
    /// Percent.
    Volume(i32),
}

impl Command {
    fn kind(&self) -> u8 {
        match self {
            Command::Play { .. } => 0,
            Command::Pause => 1,
            Command::Resume => 2,
            Command::Stop => 3,
            Command::Seek(_) => 4,
            Command::Volume(_) => 5,
        }
    }
}

struct Shared {
    state: State,
    serial: u32,
    /// The path DLNA plays, as the UI reported it; empty when someone else plays.
    playing_path: String,
    cache_root: String,
    pending_url: String,
    fetching: i32,
}

static S: Mutex<Shared> = Mutex::new(Shared {
    state: State { connected: false, fetching: false, title: String::new(), artist: String::new(), album: String::new(), error: String::new() },
    serial: 0,
    playing_path: String::new(),
    cache_root: String::new(),
    pending_url: String::new(),
    fetching: 0,
});

fn st() -> MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

fn changed(s: &mut Shared) {
    s.serial = s.serial.wrapping_add(1);
}

fn set_error(why: &str) {
    let mut s = st();
    s.state.error = why.to_string();
    changed(&mut s);
}

pub fn state() -> State {
    st().state.clone()
}

pub fn serial() -> u32 {
    st().serial
}

/// Two existence checks: the page asks on every tick.
pub fn available() -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(DMRD_BIN).is_ok_and(|m| m.permissions().mode() & 0o111 != 0) && std::path::Path::new(SYSSERVER_SOCKET_PATH).exists()
}

pub fn name() -> String {
    // The same file and fallback as AirPlay's.
    super::airplay::name()
}

pub fn set_root(sd_root: &str) {
    st().cache_root = if sd_root.is_empty() { String::new() } else { format!("{sd_root}/{CACHE_DIR}") };
}

fn cache_dir() -> Option<String> {
    Some(st().cache_root.clone()).filter(|d| !d.is_empty())
}

/// Transient tracks: emptied on the way out.
pub fn clear_on_exit() {
    let Some(dir) = cache_dir() else { return };
    let n = crate::streaming::cachecore::clear_dir(&dir);
    crate::log_info!("dlna: cache cleared ({n} files)");
}

pub fn owns_path(path: &str) -> bool {
    cache_dir().is_some_and(|d| path.len() > d.len() && path.starts_with(&d) && path.as_bytes()[d.len()] == b'/')
}

// ---------------------------------------------------------------------------
// commands towards the UI: coalescing per kind, the last one wins
// ---------------------------------------------------------------------------

static QUEUE: Mutex<VecDeque<Command>> = Mutex::new(VecDeque::new());

fn queue() -> MutexGuard<'static, VecDeque<Command>> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

fn queue_push_locked(q: &mut VecDeque<Command>, cmd: Command) {
    if !matches!(cmd, Command::Play { .. }) {
        if let Some(slot) = q.iter_mut().find(|c| c.kind() == cmd.kind()) {
            *slot = cmd;
            return;
        }
    }
    if q.len() == CMD_QUEUE {
        q.pop_front();
    }
    q.push_back(cmd);
}

fn queue_push(cmd: Command) {
    queue_push_locked(&mut queue(), cmd);
}

/// The next command; UI thread.
pub fn take_command() -> Option<Command> {
    queue().pop_front()
}

// ---------------------------------------------------------------------------
// towards dmrd: one connection per message, NUL included
// ---------------------------------------------------------------------------

/// Workers only: a full backlog would block the UI.
fn control_send(message: &str) {
    let Ok(mut s) = connect_with_timeout(CONTROL_SOCKET, 1000) else { return };
    let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
    let mut bytes = message.as_bytes().to_vec();
    bytes.push(0);
    let _ = s.write_all(&bytes);
}

/// A bounded connect: a UNIX socket with a full backlog waits forever.
fn connect_with_timeout(path: &str, timeout_ms: i32) -> std::io::Result<UnixStream> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let s = unsafe { UnixStream::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, b) in addr.sun_path.iter_mut().zip(path.bytes()) {
        *d = b as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let rc = unsafe { libc::connect(fd, (&addr as *const libc::sockaddr_un).cast(), len) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) && err.raw_os_error() != Some(libc::EAGAIN) {
            return Err(err);
        }
        let mut p = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, timeout_ms) } <= 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
        }
        if let Some(e) = s.take_error()? {
            return Err(e);
        }
    }
    s.set_nonblocking(false)?;
    Ok(s)
}

static OUTBOX_Q: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// For callers that cannot block: the heartbeat delivers it.
fn control_post(message: &str) {
    let mut o = OUTBOX_Q.lock().unwrap_or_else(|e| e.into_inner());
    if o.len() == OUTBOX {
        o.pop_front();
    }
    o.push_back(message.to_string());
}

fn control_flush() {
    loop {
        let next = OUTBOX_Q.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(m) = next else { return };
        control_send(&m);
    }
}

/// Not "stop": a controller would read that as the user stopping it.
pub fn notify_finished() {
    st().playing_path.clear();
    control_post("play_finish");
}

pub fn request_next() {
    control_post("next");
}

pub fn request_prev() {
    control_post("previous");
}

// ---------------------------------------------------------------------------
// the download
// ---------------------------------------------------------------------------

static FETCH: Mutex<(u32, Option<Waker>)> = Mutex::new((0, None));

fn fetch() -> MutexGuard<'static, (u32, Option<Waker>)> {
    FETCH.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cuts off the running download and voids what it queued, under one lock.
fn fetch_abandon() {
    let mut f = fetch();
    f.0 = f.0.wrapping_add(1);
    if let Some(w) = &f.1 {
        w.wake();
    }
    queue().clear();
}

/// The extension from Content-Type, the URL's tail, or mp3.
pub fn extension_for(content_type: &str, url: &str) -> String {
    const MAP: &[(&str, &str)] = &[
        ("audio/flac", "flac"),
        ("audio/x-flac", "flac"),
        ("audio/mpeg", "mp3"),
        ("audio/x-mpeg", "mp3"),
        ("audio/mp3", "mp3"),
        ("audio/x-mp3", "mp3"),
        ("audio/mpeg3", "mp3"),
        ("audio/x-mpeg-3", "mp3"),
        ("audio/mp4", "m4a"),
        ("audio/x-m4a", "m4a"),
        ("audio/m4a", "m4a"),
        ("audio/mp4a-latm", "m4a"),
        ("video/mp4", "mp4"),
        ("video/x-m4v", "mp4"),
        ("video/quicktime", "mp4"),
        ("audio/wav", "wav"),
        ("audio/x-wav", "wav"),
        ("audio/wave", "wav"),
        ("audio/vnd.wave", "wav"),
        ("audio/ogg", "ogg"),
        ("application/ogg", "ogg"),
        ("audio/vorbis", "ogg"),
        ("audio/x-vorbis+ogg", "ogg"),
        ("audio/opus", "opus"),
        ("audio/x-opus+ogg", "opus"),
        ("audio/x-aiff", "aiff"),
        ("audio/aiff", "aiff"),
        ("audio/x-wavpack", "wv"),
        ("audio/wavpack", "wv"),
        ("audio/x-ape", "ape"),
        ("audio/ape", "ape"),
        ("audio/x-monkeys-audio", "ape"),
        ("audio/dsd", "dsf"),
        ("audio/x-dsd", "dsf"),
        ("audio/x-dsf", "dsf"),
        ("audio/x-dff", "dff"),
        // No audio/aac: that is raw ADTS, not MP4.
    ];
    let ct = content_type.to_ascii_lowercase();
    if let Some((_, e)) = MAP.iter().find(|(m, _)| ct.starts_with(m)) {
        return e.to_string();
    }
    let path = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some(dot) = name.rfind('.') {
        let ext = &name[dot + 1..];
        if !ext.is_empty() && ext.len() < 8 {
            return ext.to_ascii_lowercase();
        }
    }
    "mp3".into()
}

/// One track at a time: all else goes but `keep`, the playing one and
/// anything still growing.
fn prune_cache(keep: &str) {
    let Some(dir) = cache_dir() else { return };
    let playing = st().playing_path.clone();
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{dir}/{name}");
        if path == keep || (!playing.is_empty() && path == playing) || growfile::is_growing(&path) {
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

/// A counter: an abandoned download must not clear the new one's indicator.
fn set_fetching(on: bool) {
    let mut s = st();
    s.fetching = (s.fetching + if on { 1 } else { -1 }).max(0);
    s.state.fetching = s.fetching > 0;
    changed(&mut s);
}

/// Queued only while still current, under the lock the abandon takes.
fn push_play(path: &str, position: f64, generation: u32) {
    let f = fetch();
    if f.0 == generation {
        queue_push(Command::Play { path: path.to_string(), position });
    }
    drop(f);
}

fn fetch_thread(url: String, position: f64, generation: u32) {
    crate::core::thread::be_background(Some("dlna fetch"));
    set_fetching(true);
    let mut path = String::new();
    let mut announced = false;
    let mut ok = false;
    let mut started = false;
    'run: {
        let Some(mut stream) = http::Stream::open(&url, FETCH_TIMEOUT_SECS) else {
            let why = http::last_error().unwrap_or_default();
            crate::log_err!("dlna: {url} does not open{}{why}", if why.is_empty() { "" } else { ": " });
            set_error(&if why.is_empty() { tr("dlna_download_failed") } else { why });
            break 'run;
        };
        let Some(dir) = cache_dir() else {
            set_error(&tr("dlna_needs_a_microsd_card"));
            break 'run;
        };
        if std::fs::create_dir_all(&dir).is_err() {
            set_error(&tr("card_write_failed"));
            break 'run;
        }
        // The generation in the name: back-to-back tracks never share a file.
        path = format!("{dir}/track-{generation}.{}", extension_for(&stream.content_type, &url));
        let total = stream.content_length;
        // Announced before it exists, pruned after: the path is protected throughout.
        growfile::announce(&path, total);
        announced = true;
        prune_cache(&path);
        let mut out = match std::fs::File::create(&path) {
            Ok(f) => f,
            Err(e) => {
                crate::log_err!("dlna: {path} does not open for writing: {e}");
                set_error(&tr(if e.raw_os_error() == Some(libc::ENOSPC) { "card_full" } else { "card_write_failed" }));
                break 'run;
            }
        };
        fetch().1 = stream.waker();
        let mut done = 0i64;
        let mut buf = vec![0u8; FETCH_CHUNK];
        loop {
            if fetch().0 != generation {
                break; // the phone pushed something else
            }
            let n = stream.read(&mut buf);
            if n < 0 {
                break;
            }
            if n == 0 {
                ok = true;
                break;
            }
            if out.write_all(&buf[..n as usize]).is_err() {
                crate::log_err!("dlna: write failed (card full?)");
                set_error(&tr("card_full"));
                break;
            }
            done += n as i64;
            growfile::progress(&path, done);
            if !started && (done >= FETCH_PREBUFFER || (total > 0 && done >= total)) {
                started = true;
                push_play(&path, position, generation);
            }
        }
        {
            let mut f = fetch();
            if f.0 == generation {
                f.1 = None;
            }
        }
        if ok && total > 0 && done != total {
            crate::log_err!("dlna: cut short at {done} of {total} bytes");
            ok = false;
        }
        if done == 0 {
            ok = false;
        }
    }
    if announced {
        growfile::finish(&path, ok);
    }
    // Shorter than the prebuffer: played now rather than never.
    if ok && !started {
        push_play(&path, position, generation);
    }
    set_fetching(false);
}

// ---------------------------------------------------------------------------
// from dmrd
// ---------------------------------------------------------------------------

/// "creator" always arrives, "artist" only from some: artist wins.
fn store_meta(key: &str, value: &str) {
    let mut s = st();
    match key {
        "title" => s.state.title = value.to_string(),
        "artist" => s.state.artist = value.to_string(),
        "creator" if s.state.artist.is_empty() => s.state.artist = value.to_string(),
        "album" => s.state.album = value.to_string(),
        _ => {}
    }
    s.state.connected = true;
    changed(&mut s);
}

fn clear_meta() {
    let mut s = st();
    s.state.title.clear();
    s.state.artist.clear();
    s.state.album.clear();
    s.state.error.clear();
    s.state.connected = true;
    changed(&mut s);
}

struct Progress {
    pos: i32,
    dur: i32,
    volume: i32,
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress { pos: 0, dur: 0, volume: 50 });

fn progress() -> MutexGuard<'static, Progress> {
    PROGRESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The UI handed the file to playback: DLNA owns it now.
pub fn report_playing(path: &str) {
    st().playing_path = path.to_string();
    if !path.is_empty() {
        control_post("play");
    }
}

/// Someone else took the player.
pub fn report_stopped() {
    let was = !std::mem::take(&mut st().playing_path).is_empty();
    if was {
        control_post("stop");
    }
}

pub fn owns_playback() -> bool {
    !st().playing_path.is_empty()
}

/// From the UI tick: the position, the length and the volume in effect.
pub fn report_progress(position_secs: i32, duration_secs: i32, volume: i32) {
    *progress() = Progress { pos: position_secs, dur: duration_secs, volume };
}

/// "play@<n>" -> n, as sscanf reads it.
fn number_after(cmd: &str, prefix: &str) -> Option<i32> {
    let rest = cmd.strip_prefix(prefix)?.trim_start();
    let end = rest.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))).map_or(rest.len(), |x| x.0);
    rest[..end].parse().ok()
}

/// One command; the answer for the two that want one.
fn handle(cmd: &str) -> Option<String> {
    if let Some(url) = cmd.strip_prefix("set_uri:") {
        // Stored: some controllers send the next URL long before they want it.
        st().pending_url = url.chars().take(1023).collect();
        clear_meta();
        return None;
    }
    if let Some(rest) = cmd.strip_prefix("set_meta:") {
        if let Some((key, value)) = rest.split_once(':') {
            store_meta(&key.chars().take(31).collect::<String>(), value);
        }
        return None;
    }
    if cmd.starts_with("play") {
        let position = number_after(cmd, "play@").unwrap_or(0);
        let url = st().pending_url.clone();
        if url.is_empty() {
            queue_push(Command::Resume); // a resume of what is loaded
            return None;
        }
        // A new URL cancels the download and what it queued.
        fetch_abandon();
        let generation = fetch().0;
        {
            let mut s = st();
            s.pending_url.clear();
            s.state.connected = true;
            changed(&mut s);
        }
        let _ = std::thread::Builder::new().name("dlna fetch".into()).spawn(move || fetch_thread(url, position as f64, generation));
        return None;
    }
    match cmd {
        "pause" => queue_push(Command::Pause),
        "stop" => {
            fetch_abandon();
            queue_push(Command::Stop);
        }
        "get_volume" => return Some(progress().volume.to_string()),
        "get_position_info" => {
            let p = progress();
            return Some(format!("{}@{}", p.pos, p.dur));
        }
        _ => {
            if let Some(s) = number_after(cmd, "seek@").filter(|_| cmd.starts_with("seek@")) {
                queue_push(Command::Seek(s as f64));
            } else if cmd.starts_with("seek@") {
                queue_push(Command::Seek(0.0));
            } else if cmd.starts_with("set_volume@") {
                queue_push(Command::Volume(number_after(cmd, "set_volume@").unwrap_or(50)));
            }
            // "state@<n>" and the rest: accepted without a reply.
        }
    }
    None
}

static STOPPING: AtomicBool = AtomicBool::new(true);

/// One connection, one command; with a timeout, or anyone connecting
/// silently would hold the loop (and switching DLNA off) forever.
fn server_worker(listener: UnixListener) {
    crate::core::thread::be_background(Some("dlna server"));
    let _ = listener.set_nonblocking(true);
    while !STOPPING.load(Relaxed) {
        let Ok((mut client, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        };
        let _ = client.set_nonblocking(false);
        let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = client.set_write_timeout(Some(Duration::from_secs(2)));
        let mut buf = vec![0u8; COMMAND_MAX - 1];
        if let Ok(n) = client.read(&mut buf) {
            if n > 0 {
                let text = String::from_utf8_lossy(&buf[..n]);
                let cmd = text.split('\0').next().unwrap_or("");
                crate::log_info!("dlna: <- {cmd}");
                if let Some(answer) = handle(cmd) {
                    let mut bytes = answer.into_bytes();
                    bytes.push(0);
                    let _ = client.write_all(&bytes);
                }
            }
        }
    }
}

/// The only writer to dmrd: the outbox, and the position once a second.
fn heartbeat_worker() {
    crate::core::thread::be_background(Some("dlna position"));
    let mut last_sent = -1;
    let mut ticks = 0;
    while !STOPPING.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(HEARTBEAT_TICK_MS));
        if STOPPING.load(Relaxed) {
            break;
        }
        control_flush();
        ticks += 1;
        if ticks < POSITION_EVERY_MS / HEARTBEAT_TICK_MS {
            continue;
        }
        ticks = 0;
        if !owns_playback() {
            last_sent = -1;
            continue;
        }
        let (pos, dur) = {
            let p = progress();
            (p.pos, p.dur)
        };
        if pos == last_sent {
            continue; // paused
        }
        last_sent = pos;
        control_send(&format!("set_position@{pos}@{dur}"));
    }
}

// ---------------------------------------------------------------------------
// on and off
// ---------------------------------------------------------------------------

static THREADS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());
static SERVICE_UP: AtomicBool = AtomicBool::new(false);

fn reset_state() {
    let mut s = st();
    let fetching = s.fetching > 0;
    s.state = State { fetching, ..Default::default() };
    s.pending_url.clear();
    s.playing_path.clear();
    changed(&mut s);
}

fn service_start() {
    STOPPING.store(false, Relaxed);
    queue().clear();
    reset_state();
    // Listening before dmrd starts: it is the side that connects.
    let _ = std::fs::remove_file(STREAMER_SOCKET);
    let listener = match UnixListener::bind(STREAMER_SOCKET) {
        Ok(l) => l,
        Err(e) => {
            crate::log_err!("dlna: bind({STREAMER_SOCKET}): {e}");
            set_error(&tr("dlna_socket_failed"));
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(STREAMER_SOCKET, std::fs::Permissions::from_mode(0o666));
    }
    let mut t = THREADS.lock().unwrap_or_else(|e| e.into_inner());
    t.extend(std::thread::Builder::new().name("dlna server".into()).spawn(move || server_worker(listener)).ok());
    t.extend(std::thread::Builder::new().name("dlna position".into()).spawn(heartbeat_worker).ok());
    drop(t);
    // dmrd -f "<name>" through a shell: only what double quotes still read is unsafe.
    let (wire, changed_name) = sysserver::safe_quoted(&name());
    if changed_name {
        crate::log_info!("dlna: the name has characters the daemon shell would read; using \"{wire}\"");
    }
    let command = format!("DLNA:TURN_ON:{wire}");
    let answer = sysserver::request_timeout(&command, 15000);
    crate::log_info!("dlna: '{command}' -> {}", answer.as_deref().unwrap_or("(no answer)"));
    if answer.is_err() {
        set_error(&tr("dlna_start_failed"));
        return;
    }
    SERVICE_UP.store(true, Relaxed);
}

fn service_stop() {
    if SERVICE_UP.swap(false, Relaxed) {
        // "exit" is the clean way; sys_server's killall is the net.
        control_send("exit");
        let answer = sysserver::request("DLNA:TURN_OFF");
        crate::log_info!("dlna: turn off -> {}", answer.as_deref().unwrap_or("(no answer)"));
    }
    fetch_abandon();
    STOPPING.store(true, Relaxed);
    let threads = std::mem::take(&mut *THREADS.lock().unwrap_or_else(|e| e.into_inner()));
    for t in threads {
        let _ = t.join();
    }
    let _ = std::fs::remove_file(STREAMER_SOCKET);
    // Again: a detached download may be between "enough" and its push.
    fetch_abandon();
    reset_state();
}

/// (desired, actual, thread started)
static CTL: Mutex<(bool, bool, bool)> = Mutex::new((false, false, false));
static CTL_COND: Condvar = Condvar::new();
static CTL_GEN: AtomicU32 = AtomicU32::new(0);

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
        CTL_GEN.fetch_add(1, Relaxed);
    }
}

/// Returns at once: sys_server runs its scripts in a blocking system().
pub fn set_enabled(on: bool) {
    let mut c = ctl();
    if !c.2 {
        if std::thread::Builder::new().name("dlna ctl".into()).spawn(ctl_worker).is_err() {
            crate::log_err!("dlna: no control thread; DLNA unavailable");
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
    ctl().1 && SERVICE_UP.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert_eq!(extension_for("audio/x-flac; charset=x", "http://p/a"), "flac");
        assert_eq!(extension_for("application/octet-stream", "http://p/dir.x/Song.OGG?id=1"), "ogg");
        assert_eq!(extension_for("audio/aac", "http://p/stream"), "mp3");
    }

    #[test]
    fn commands_coalesce() {
        queue().clear();
        queue_push(Command::Seek(1.0));
        queue_push(Command::Pause);
        queue_push(Command::Seek(9.0));
        assert_eq!(take_command(), Some(Command::Seek(9.0)));
        assert_eq!(take_command(), Some(Command::Pause));
        assert_eq!(take_command(), None);
        assert_eq!(handle("set_volume@70"), None);
        assert_eq!(take_command(), Some(Command::Volume(70)));
        report_progress(12, 200, 40);
        assert_eq!(handle("get_position_info").as_deref(), Some("12@200"));
        handle("set_meta:creator:Ann");
        handle("set_meta:artist:Bob");
        handle("set_meta:creator:Cid");
        assert_eq!(state().artist, "Bob");
    }
}
