//! `src/system/bluetooth/btlog.c`: the Bluetooth log -- everything about a
//! connection that fails, in one file on the card (.local/bluetooth.log,
//! rotated at 8 MB). Three sources on one timeline: btmon on a
//! pseudo-terminal (a line at a time, the audio packets counted rather than
//! shown), bluetoothd and bluealsa through /dev/log (no syslogd on this
//! firmware), and the player's own Bluetooth lines. A ring between the
//! collectors and the writer, so a stalled card never stalls bluetoothd.

use crate::core::{config, lang};
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SUBDIR: &str = ".local";
const FILE_NAME: &str = "bluetooth.log";
const OLD_NAME: &str = "bluetooth.old.log";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const BTMON_BIN: &str = "/usr/bin/btmon";
const SYSLOG_SOCKET: &str = "/dev/log";
const RING_SIZE: usize = 256 * 1024;
const LINE_MAX_LEN: usize = 512;
/// Wide enough that btmon cuts no header short.
const BTMON_COLUMNS: u16 = 160;
const SYNC_EVERY_MS: u128 = 2000;
const BTMON_RESTART_MS: u64 = 5000;
const BTMON_RESTARTS_MAX: u32 = 5;
const OPEN_RETRY_MS: u128 = 5000;
/// Signalling on a channel btmon cannot decode is never longer; audio never
/// this short.
const SHORT_PAYLOAD_MAX: i64 = 64;

// ---------------------------------------------------------------------------
// The ring
// ---------------------------------------------------------------------------

struct Ring {
    data: VecDeque<u8>,
    lost: u64,
    stamp_day: i32,
    writer_stop: bool,
}

static RING: Mutex<Ring> = Mutex::new(Ring { data: VecDeque::new(), lost: 0, stamp_day: -1, writer_stop: false });
static RING_COND: Condvar = Condvar::new();
/// Lines are taken; read by the tap on any thread.
static ACCEPTING: AtomicBool = AtomicBool::new(false);

fn ring() -> MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(|e| e.into_inner())
}

/// (day number, "HH:MM:SS.mmm", "---- YYYY-MM-DD ----") in local time.
fn stamp() -> (i32, String, String) {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&ts.tv_sec, &mut tm) };
        (
            tm.tm_year * 366 + tm.tm_yday,
            format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, ts.tv_nsec / 1_000_000),
            format!("---- {:04}-{:02}-{:02} ----", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
        )
    }
    #[cfg(not(unix))]
    (0, String::new(), String::new())
}

/// One line, stamped like the player's log, a date line when the day changes.
/// Never blocks on anything but the ring's lock.
fn push_line(text: &str) {
    let text = &text.as_bytes()[..text.len().min(LINE_MAX_LEN)];
    let (day, time, day_line) = stamp();
    let mut r = ring();
    if !ACCEPTING.load(Relaxed) {
        return;
    }
    let day_len = if day != r.stamp_day { day_line.len() + 1 } else { 0 };
    let needed = day_len + time.len() + 1 + text.len() + 1;
    if RING_SIZE - r.data.len() < needed {
        r.lost += 1;
        return;
    }
    if day_len > 0 {
        r.stamp_day = day;
        r.data.extend(day_line.bytes());
        r.data.push_back(b'\n');
    }
    r.data.extend(time.bytes());
    r.data.push_back(b' ');
    r.data.extend(text.iter());
    r.data.push_back(b'\n');
    RING_COND.notify_all();
}

// ---------------------------------------------------------------------------
// The file: held while writing, so a release waits for the write in flight.
// ---------------------------------------------------------------------------

struct FileState {
    card_root: String,
    attached: bool,
    file: Option<File>,
    size: u64,
    last_open_try: Option<Instant>,
    last_sync: Option<Instant>,
    unsynced: bool,
    /// Dropped while the card was out.
    away_lines: u64,
}

static FILE: Mutex<FileState> = Mutex::new(FileState {
    card_root: String::new(),
    attached: false,
    file: None,
    size: 0,
    last_open_try: None,
    last_sync: None,
    unsynced: false,
    away_lines: 0,
});

fn file_state() -> MutexGuard<'static, FileState> {
    FILE.lock().unwrap_or_else(|e| e.into_inner())
}

impl FileState {
    fn path(&self, name: &str) -> String {
        format!("{}/{SUBDIR}/{name}", self.card_root)
    }

    fn close(&mut self) {
        if let Some(f) = self.file.take() {
            if self.unsynced {
                let _ = f.sync_data();
                self.unsynced = false;
            }
        }
    }

    fn open(&mut self) -> bool {
        if self.file.is_some() {
            return true;
        }
        if !self.attached || self.last_open_try.is_some_and(|t| t.elapsed().as_millis() < OPEN_RETRY_MS) {
            return false;
        }
        self.last_open_try = Some(Instant::now());
        let _ = std::fs::create_dir(format!("{}/{SUBDIR}", self.card_root));
        let Ok(f) = std::fs::OpenOptions::new().append(true).create(true).open(self.path(FILE_NAME)) else {
            return false;
        };
        self.size = f.metadata().map_or(0, |m| m.len());
        self.file = Some(f);
        self.last_sync = Some(Instant::now());
        true
    }

    fn write_all(&mut self, data: &[u8]) {
        if let Some(f) = self.file.as_mut() {
            if f.write_all(data).is_ok() {
                self.size += data.len() as u64;
                self.unsynced = true;
            }
        }
    }

    /// A note of the file's own, stamped here.
    fn note(&mut self, text: &str) {
        let (_, time, _) = stamp();
        self.write_all(format!("{time} {text}\n").as_bytes());
    }

    fn rotate_if_full(&mut self) {
        if self.size < MAX_BYTES {
            return;
        }
        self.close();
        let _ = std::fs::rename(self.path(FILE_NAME), self.path(OLD_NAME));
        self.last_open_try = None;
        if self.open() {
            self.note(&format!("btlog: the previous part is in {OLD_NAME}"));
        }
    }

    fn sync_if_due(&mut self, now: bool) {
        if self.unsynced && (now || self.last_sync.is_none_or(|t| t.elapsed().as_millis() >= SYNC_EVERY_MS)) {
            if let Some(f) = &self.file {
                let _ = f.sync_data();
            }
            self.unsynced = false;
            self.last_sync = Some(Instant::now());
        }
    }
}

fn file_write(data: &[u8], lost: u64) {
    let mut f = file_state();
    if !f.open() {
        f.away_lines += data.iter().filter(|&&b| b == b'\n').count() as u64 + lost;
        return;
    }
    if f.away_lines > 0 {
        let n = std::mem::take(&mut f.away_lines);
        f.note(&format!("btlog: {n} lines lost while the card was away"));
    }
    if lost > 0 {
        f.note(&format!("btlog: {lost} lines lost, more than the log could keep up with"));
    }
    f.write_all(data);
    f.rotate_if_full();
}

fn writer() {
    let mut r = ring();
    loop {
        if r.data.is_empty() && r.lost == 0 {
            if r.writer_stop {
                break;
            }
            r = RING_COND.wait_timeout(r, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            if r.data.is_empty() && r.lost == 0 {
                drop(r);
                file_state().sync_if_due(false);
                r = ring();
                continue;
            }
        }
        let take = r.data.len().min(64 * 1024);
        let out: Vec<u8> = r.data.drain(..take).collect();
        let lost = std::mem::take(&mut r.lost);
        drop(r);
        file_write(&out, lost);
        file_state().sync_if_due(false);
        r = ring();
    }
    drop(r);
    file_state().sync_if_due(true);
}

// ---------------------------------------------------------------------------
// btmon's output: the "Number of Completed Packets" events and the ACL
// packets that decode to nothing but bytes (the audio) are counted, not shown.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Block {
    #[default]
    Pass,
    /// An ACL packet whose fate is not known yet.
    Hold,
    Drop,
}

#[derive(Default)]
struct Monitor {
    state: Block,
    held: Vec<String>,
    skipped: u64,
    line: Vec<u8>,
    /// 0 outside an escape, 1 after ESC, 2 inside CSI.
    escape: u8,
    out: Vec<String>,
}

/// "Channel: 65 len 2 [PSM 25 ...]" -> 2.
fn channel_payload(line: &str) -> Option<i64> {
    let at = line.find("Channel:")?;
    let rest = &line[at..];
    let l = rest.find(" len ")? + 5;
    let digits: String = rest[l..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// "        12 01 04 08      ...." -- raw bytes.
fn hexdump_line(line: &str) -> bool {
    let b = line.trim_start_matches(' ').as_bytes();
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    b.len() >= 4 && hex(b[0]) && hex(b[1]) && b[2] == b' ' && (b[3] == b' ' || (b.len() > 5 && b[5] == b' '))
}

/// Runs of three or more spaces down to two.
fn squeeze_padding(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut run = 0;
    for c in line.chars() {
        run = if c == ' ' { run + 1 } else { 0 };
        if run <= 2 {
            out.push(c);
        }
    }
    out
}

impl Monitor {
    fn emit(&mut self, line: &str) {
        if self.skipped > 0 {
            self.out.push(format!("      ({} data packets not shown)", self.skipped));
            self.skipped = 0;
        }
        self.out.push(line.to_string());
    }

    fn hold(&mut self, line: &str) {
        if self.held.len() < 2 {
            self.held.push(line.to_string());
        }
    }

    fn line(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        if !line.starts_with(' ') {
            // A new packet: the one before is decided now if it was not yet.
            if self.state == Block::Hold {
                self.skipped += 1;
            }
            self.held.clear();
            let line = squeeze_padding(line);
            if line.starts_with("> HCI Event: Number of Completed Packets") {
                self.state = Block::Drop;
            } else if line.starts_with("< ACL Data") || line.starts_with("> ACL Data") {
                self.state = Block::Hold;
                self.hold(&line);
            } else {
                self.state = Block::Pass;
                self.emit(&line);
            }
            return;
        }
        match self.state {
            Block::Drop => return,
            Block::Pass => return self.emit(line),
            Block::Hold => {}
        }
        let payload = channel_payload(line);
        if payload.is_some_and(|p| p > SHORT_PAYLOAD_MAX) {
            return self.hold(line);
        }
        if payload.is_none() && hexdump_line(line) {
            return;
        }
        // Decoded, or short enough to be signalling: the packet goes out.
        for h in std::mem::take(&mut self.held) {
            self.emit(&h);
        }
        self.state = Block::Pass;
        self.emit(line);
    }

    /// Terminal bytes in any pieces; colours out.
    fn feed(&mut self, data: &[u8]) {
        for &c in data {
            match self.escape {
                1 => {
                    self.escape = if c == b'[' { 2 } else { 0 };
                    continue;
                }
                2 => {
                    if (0x40..=0x7e).contains(&c) {
                        self.escape = 0;
                    }
                    continue;
                }
                _ => {}
            }
            match c {
                0x1b => self.escape = 1,
                b'\r' => {}
                b'\n' => {
                    while self.line.last() == Some(&b' ') {
                        self.line.pop();
                    }
                    let l = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
                    self.line(&l);
                }
                _ if self.line.len() < LINE_MAX_LEN => self.line.push(c),
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The reader: btmon on a pty, /dev/log, a wake pipe.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod reader {
    use super::*;

    pub struct Btmon {
        pid: i32,
        fd: i32,
        next_start: Option<Instant>,
        restarts: u32,
        given_up: bool,
    }

    impl Btmon {
        pub fn new() -> Btmon {
            Btmon { pid: -1, fd: -1, next_start: None, restarts: 0, given_up: false }
        }

        pub fn fd(&self) -> i32 {
            self.fd
        }

        pub fn due(&self) -> bool {
            self.pid <= 0 && !self.given_up && self.next_start.is_none_or(|t| Instant::now() >= t)
        }

        /// On a pseudo-terminal: a line at a time, where a pipe would hold
        /// the last packets before a failure in its buffer.
        pub fn start(&mut self, mon: &mut Monitor) {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
                if master < 0 {
                    push_line("btlog: no pseudo-terminal for btmon; HCI traffic not logged");
                    self.given_up = true;
                    return;
                }
                let mut name = [0 as libc::c_char; 64];
                let mut slave = -1;
                if libc::grantpt(master) == 0
                    && libc::unlockpt(master) == 0
                    && libc::ptsname_r(master, name.as_mut_ptr(), name.len()) == 0
                {
                    slave = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
                }
                if slave < 0 {
                    libc::close(master);
                    push_line("btlog: the pseudo-terminal for btmon would not open; HCI traffic not logged");
                    self.given_up = true;
                    return;
                }
                // Plain bytes: no CR LF, no echo.
                let mut tio: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(slave, &mut tio) == 0 {
                    tio.c_oflag &= !libc::OPOST;
                    tio.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
                    libc::tcsetattr(slave, libc::TCSANOW, &tio);
                }
                let ws = libc::winsize { ws_row: 50, ws_col: BTMON_COLUMNS, ws_xpixel: 0, ws_ypixel: 0 };
                libc::ioctl(slave, libc::TIOCSWINSZ, &ws);
                let open_max = match libc::sysconf(libc::_SC_OPEN_MAX) {
                    n if n < 0 || n > 4096 => 4096,
                    n => n as i32,
                };
                let parent = libc::getpid();
                let (bin, a0, a1, root, null) = (c"/usr/bin/btmon", c"btmon", c"--no-pager", c"/", c"/dev/null");
                let pid = libc::fork();
                if pid < 0 {
                    libc::close(slave);
                    libc::close(master);
                    self.next_start = Some(Instant::now() + Duration::from_millis(BTMON_RESTART_MS));
                    return;
                }
                if pid == 0 {
                    // Dies with the player; away from the card; nothing inherited.
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    if libc::getppid() != parent {
                        libc::_exit(0);
                    }
                    libc::setsid();
                    if libc::chdir(root.as_ptr()) != 0 {
                        libc::_exit(126);
                    }
                    let dn = libc::open(null.as_ptr(), libc::O_RDONLY);
                    if dn >= 0 {
                        libc::dup2(dn, 0);
                    }
                    libc::dup2(slave, 1);
                    libc::dup2(slave, 2);
                    for fd in 3..open_max {
                        libc::close(fd);
                    }
                    libc::execv(bin.as_ptr(), [a0.as_ptr(), a1.as_ptr(), std::ptr::null()].as_ptr());
                    libc::_exit(127);
                }
                libc::close(slave);
                self.pid = pid;
                self.fd = master;
                *mon = Monitor::default();
            }
        }

        /// Gone, or about to be (`asked`).
        pub fn reap(&mut self, asked: bool) {
            unsafe {
                if self.fd >= 0 {
                    libc::close(self.fd);
                    self.fd = -1;
                }
                if self.pid <= 0 {
                    return;
                }
                if asked {
                    libc::kill(self.pid, libc::SIGTERM);
                }
                let mut status = 0;
                let mut got = 0;
                for _ in 0..30 {
                    got = libc::waitpid(self.pid, &mut status, libc::WNOHANG);
                    if got != 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if got == 0 {
                    libc::kill(self.pid, libc::SIGKILL);
                    libc::waitpid(self.pid, &mut status, 0);
                }
                self.pid = -1;
                if asked {
                    return;
                }
                if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 127 {
                    push_line(&format!("btlog: there is no {BTMON_BIN} on this firmware; HCI traffic not logged"));
                    self.given_up = true;
                    return;
                }
                push_line(&if libc::WIFSIGNALED(status) {
                    format!("btlog: btmon was killed by signal {}", libc::WTERMSIG(status))
                } else {
                    format!("btlog: btmon exited with status {}", libc::WEXITSTATUS(status))
                });
            }
            self.restarts += 1;
            if self.restarts > BTMON_RESTARTS_MAX {
                push_line("btlog: btmon keeps stopping; HCI traffic no longer logged");
                self.given_up = true;
                return;
            }
            self.next_start = Some(Instant::now() + Duration::from_millis(BTMON_RESTART_MS));
        }
    }

    /// /dev/log, unless somebody else's syslogd answers there. A socket file
    /// nobody answers on is a leftover of a player that did not stop cleanly.
    pub fn syslog_open() -> Option<std::os::unix::net::UnixDatagram> {
        use std::os::unix::net::UnixDatagram;
        if UnixDatagram::unbound().and_then(|p| p.connect(SYSLOG_SOCKET)).is_ok() {
            push_line(&format!("btlog: {SYSLOG_SOCKET} already has a reader; bluetoothd's own lines go there"));
            return None;
        }
        let _ = std::fs::remove_file(SYSLOG_SOCKET);
        match UnixDatagram::bind(SYSLOG_SOCKET) {
            Ok(s) => {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(SYSLOG_SOCKET, std::fs::Permissions::from_mode(0o666));
                let _ = s.set_nonblocking(true);
                use std::os::fd::AsRawFd;
                let buffer: libc::c_int = 256 * 1024;
                unsafe {
                    libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&buffer as *const i32).cast(), 4)
                };
                Some(s)
            }
            Err(e) => {
                push_line(&format!("btlog: cannot listen on {SYSLOG_SOCKET}: {e}"));
                None
            }
        }
    }
}

/// "<30>Oct  2 23:30:01 bluetoothd[812]: text" -> "bluetoothd[812]: text",
/// for the daemons this log is about.
pub fn syslog_message(msg: &str) -> Option<&str> {
    let mut p = msg.trim_end_matches(['\n', '\0']);
    if p.starts_with('<') {
        if let Some(i) = p.find('>') {
            p = &p[i + 1..];
        }
    }
    let b = p.as_bytes();
    if b.len() > 16 && b[3] == b' ' && b[6] == b' ' && b[9] == b':' && b[12] == b':' && b[15] == b' ' {
        p = &p[16..];
    }
    (p.starts_with("bluetoothd") || p.starts_with("bluealsa") || p.starts_with("dbus")).then_some(p)
}

const PLAYER_PREFIXES: [&str; 8] =
    ["bluetooth:", "btstack:", "btreceiver:", "btvolume:", "btplayer:", "btaudio:", "airpods:", "dbus:"];

/// The player's own Bluetooth lines, whether its log is on or not.
fn player_tap(line: &str) {
    if ACCEPTING.load(Relaxed) && PLAYER_PREFIXES.iter().any(|p| line.starts_with(p)) {
        push_line(line);
    }
}

struct Running {
    reader: std::thread::JoinHandle<()>,
    writer: std::thread::JoinHandle<()>,
    wake_w: i32,
}

static CONTROL: Mutex<Option<Running>> = Mutex::new(None);
static READER_STOP: AtomicBool = AtomicBool::new(false);
/// bluetooth_daemon_debug_on, registered by the bluetooth port.
static DEBUG_ON: Mutex<Option<fn()>> = Mutex::new(None);

pub fn set_debug_on_hook(f: Option<fn()>) {
    *DEBUG_ON.lock().unwrap_or_else(|e| e.into_inner()) = f;
}

fn debug_on() {
    if let Some(f) = *DEBUG_ON.lock().unwrap_or_else(|e| e.into_inner()) {
        f();
    }
}

#[cfg(target_os = "linux")]
fn reader_main(wake_r: i32) {
    use std::os::fd::AsRawFd;
    let syslog = reader::syslog_open();
    let mut btmon = reader::Btmon::new();
    let mut mon = Monitor::default();
    let mut buf = [0u8; 4096];
    while !READER_STOP.load(Relaxed) {
        if btmon.due() {
            btmon.start(&mut mon);
        }
        let mut fds = vec![libc::pollfd { fd: wake_r, events: libc::POLLIN, revents: 0 }];
        let btmon_at = (btmon.fd() >= 0).then(|| {
            fds.push(libc::pollfd { fd: btmon.fd(), events: libc::POLLIN, revents: 0 });
            fds.len() - 1
        });
        let syslog_at = syslog.as_ref().map(|s| {
            fds.push(libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            fds.len() - 1
        });
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) } < 0 {
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
            continue;
        }
        if fds[0].revents != 0 {
            while unsafe { libc::read(wake_r, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        }
        if let Some(i) = btmon_at.filter(|&i| fds[i].revents != 0) {
            let n = unsafe { libc::read(fds[i].fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                mon.feed(&buf[..n as usize]);
                for l in std::mem::take(&mut mon.out) {
                    push_line(&l);
                }
            } else {
                let e = std::io::Error::last_os_error().raw_os_error();
                if n == 0 || (e != Some(libc::EINTR) && e != Some(libc::EAGAIN)) {
                    btmon.reap(false); // EIO: the last holder of the terminal is gone
                }
            }
        }
        if let (Some(i), Some(s)) = (syslog_at, syslog.as_ref()) {
            if fds[i].revents != 0 {
                while let Ok(n) = s.recv(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if let Some(l) = syslog_message(&String::from_utf8_lossy(&buf[..n])) {
                        push_line(l);
                    }
                }
            }
        }
    }
    btmon.reap(true);
    if syslog.is_some() {
        let _ = std::fs::remove_file(SYSLOG_SOCKET);
    }
    unsafe { libc::close(wake_r) };
}

#[cfg(not(target_os = "linux"))]
fn reader_main(_: i32) {}

fn start_locked(ctl: &mut Option<Running>) {
    if ctl.is_some() {
        return;
    }
    let mut pipe = [-1i32; 2];
    #[cfg(target_os = "linux")]
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        crate::log_err!("btlog: no pipe: {}", std::io::Error::last_os_error());
        return;
    }
    {
        let mut r = ring();
        r.data.clear();
        r.lost = 0;
        r.stamp_day = -1;
        r.writer_stop = false;
        ACCEPTING.store(true, Relaxed);
    }
    READER_STOP.store(false, Relaxed);
    push_line("btlog: on -- btmon, bluetoothd and bluealsa through syslog, and the player's own Bluetooth lines");
    let writer = std::thread::Builder::new().name("btlog writer".into()).spawn(writer);
    let wake_r = pipe[0];
    let reader = std::thread::Builder::new().name("btlog reader".into()).spawn(move || reader_main(wake_r));
    match (writer, reader) {
        (Ok(writer), Ok(reader)) => {
            *ctl = Some(Running { reader, writer, wake_w: pipe[1] });
            crate::log_info!("btlog: Bluetooth log on");
        }
        (w, _) => {
            crate::log_err!("btlog: could not start its threads");
            ACCEPTING.store(false, Relaxed);
            ring().writer_stop = true;
            RING_COND.notify_all();
            if let Ok(w) = w {
                let _ = w.join();
            }
        }
    }
}

fn stop_locked(ctl: &mut Option<Running>) {
    let Some(r) = ctl.take() else { return };
    READER_STOP.store(true, Relaxed);
    #[cfg(unix)]
    unsafe {
        libc::write(r.wake_w, b"x".as_ptr().cast(), 1);
    }
    let _ = r.reader.join();
    push_line("btlog: off");
    {
        let mut g = ring();
        ACCEPTING.store(false, Relaxed);
        g.writer_stop = true;
        RING_COND.notify_all();
    }
    let _ = r.writer.join();
    #[cfg(unix)]
    unsafe {
        libc::close(r.wake_w);
    }
    let mut f = file_state();
    f.close();
    f.away_lines = 0;
    crate::log_info!("btlog: Bluetooth log off");
}

pub fn enabled() -> bool {
    config::main().get_bool("bluetooth", "log", false)
}

/// Not on a development machine: /dev/log and the HCI monitor are its own.
fn supported() -> bool {
    cfg!(target_arch = "mips")
}

/// After the config is read, before Bluetooth comes up.
pub fn init() {
    crate::core::logging::set_line_tap(player_tap);
    if supported() && enabled() {
        start_locked(&mut CONTROL.lock().unwrap_or_else(|e| e.into_inner()));
        // A bluetoothd that outlived the last run was not started with -d.
        debug_on();
    }
}

pub fn set_enabled(on: bool) {
    {
        let mut c = config::main();
        c.set_bool("bluetooth", "log", on);
        c.save();
    }
    if !supported() {
        return;
    }
    {
        let mut ctl = CONTROL.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            start_locked(&mut ctl);
        } else {
            stop_locked(&mut ctl);
        }
    }
    if on {
        debug_on(); // without restarting it, which would drop the headphones
    }
}

/// The file, for the settings page; a short text without a card or when off.
pub fn path() -> String {
    if !enabled() {
        return lang::tr("log_disabled");
    }
    let f = file_state();
    if f.attached {
        f.path(FILE_NAME)
    } else {
        lang::tr("log_card_missing")
    }
}

/// Before anything unmounts the card.
pub fn card_release() {
    let mut f = file_state();
    f.close();
    f.attached = false;
}

pub fn card_attach(sd_root: &str) {
    if sd_root.is_empty() {
        return;
    }
    let mut f = file_state();
    if !f.attached || f.card_root != sd_root {
        f.close();
        f.card_root = sd_root.to_string();
        f.attached = true;
        f.last_open_try = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btmon_filter() {
        let mut m = Monitor::default();
        m.feed(b"\x1b[0;33m> HCI Event: Number of Completed Packets (0x13) plen 5\x1b[0m\r\n");
        m.feed(b"        Num handles: 1\n");
        m.feed(b"< ACL Data TX: Handle 11 flags 0x00 dlen 800\n");
        m.feed(b"      Channel: 65 len 796 [PSM 25 mode Basic (0x00)] {chan 0}\n");
        m.feed(b"        80 60 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e  ................\n");
        m.feed(b"< ACL Data TX: Handle 11 flags 0x00 dlen 6\n");
        m.feed(b"      Channel: 65 len 2 [PSM 25 mode Basic (0x00)] {chan 0}\n");
        m.feed(b"> HCI Event: Disconnect Complete (0x05)     plen 4\n");
        assert_eq!(
            m.out,
            [
                "      (1 data packets not shown)",
                "< ACL Data TX: Handle 11 flags 0x00 dlen 6",
                "      Channel: 65 len 2 [PSM 25 mode Basic (0x00)] {chan 0}",
                "> HCI Event: Disconnect Complete (0x05)  plen 4",
            ]
        );
        assert_eq!(syslog_message("<30>Oct  2 23:30:01 bluetoothd[812]: hi\n"), Some("bluetoothd[812]: hi"));
        assert_eq!(syslog_message("<30>Oct  2 23:30:01 sshd[1]: x"), None);
    }
}
