//! Port of `src/system/core/logging.c`: where the player's output goes.
//!
//! The device has no console: fds 1 and 2 are pointed at a file -- first an
//! unlinked file on tmpfs (the card is not mounted yet), then the card's
//! `.local/sonix_player.log`, or /dev/null when card logging is off. Every
//! line printed through this module gets the local time to the millisecond,
//! and a date line before the first one and whenever the day changes.
//!
//! What differs from C, and why:
//! * C swaps glibc's `stdout`/`stderr` for stamping streams (fopencookie), so
//!   every printf is stamped. Rust's `println!` writes to fd 1 directly and
//!   would bypass that, so Rust code prints through [`log_info!`] and
//!   [`log_err!`], which stamp and queue the same way. Hooking glibc's
//!   streams for the C parts still in the binary (LVGL) is left for when they
//!   are linked in.
//! * The writer queue's lock is a std `Mutex`, not a priority-inheriting
//!   pthread mutex: an RT thread printing can briefly wait behind a lower one.
//! * The log lock is not recursive; `attach_sd` calls the `_locked` resume.
//!
//! Linux only where it touches descriptors and the kernel; elsewhere output
//! goes to the process's own stdout/stderr, stamped, and the rest is a no-op.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports, unused_variables))]

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::{config, lang};

const LOG_SUBDIR: &str = ".local";
const LOG_FILE_NAME: &str = "sonix_player.log";
/// Startup output held before the card is there; anything past this is dropped.
const HELD_MAX: u64 = 32 * 1024;
const EARLY_HELD_PATH: &str = "/tmp/sonix-log-early";
const USB_HELD_PATH: &str = "/tmp/sonix-log-usb";

const QUEUE_BYTES: usize = 64 * 1024;
const QUEUE_RECORD_MAX: usize = 2048;
const QUEUE_HEADER: usize = 3;
const QUEUE_WRITE_MAX: usize = 8192;
const QUEUE_SYNC: Duration = Duration::from_millis(1000);
const QUEUE_DRAIN: Duration = Duration::from_millis(1500);

const RELAY_LINE_MAX: usize = 512;

/// Which of the two standard streams a line belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Out = 1,
    Err = 2,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Raw output to descriptor 1 or 2
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn write_all(fd: u8, mut data: &[u8]) {
    while !data.is_empty() {
        let done = unsafe { libc::write(fd as i32, data.as_ptr().cast(), data.len()) };
        if done < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return; // a card that went away mid-line; nothing to be done here
        }
        data = &data[done as usize..];
    }
}

#[cfg(not(unix))]
fn write_all(fd: u8, data: &[u8]) {
    use std::io::Write;
    let _ = if fd == 1 { std::io::stdout().write_all(data) } else { std::io::stderr().write_all(data) };
}

// ---------------------------------------------------------------------------
// The queue in front of the card: a printing thread never waits on the card.
// Records are a one-byte descriptor, a two-byte length, then the bytes.
// ---------------------------------------------------------------------------

struct Queue {
    ring: VecDeque<u8>,
    writing: bool, // the writer holds bytes it has taken out
    dropped: u64,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { ring: VecDeque::new(), writing: false, dropped: 0 });
static QUEUE_FILLED: Condvar = Condvar::new();
static QUEUE_EMPTIED: Condvar = Condvar::new();
static QUEUE_RUNNING: AtomicBool = AtomicBool::new(false);

impl Queue {
    fn record(&mut self, fd: u8, data: &[u8]) -> bool {
        if QUEUE_BYTES - self.ring.len() < data.len() + QUEUE_HEADER {
            return false;
        }
        self.ring.extend([fd, data.len() as u8, (data.len() >> 8) as u8]);
        self.ring.extend(data);
        true
    }

    /// The records at the front that go to one descriptor, up to QUEUE_WRITE_MAX.
    fn take(&mut self, out: &mut Vec<u8>) -> u8 {
        out.clear();
        let mut fd = 0;
        while self.ring.len() >= QUEUE_HEADER {
            let rec_fd = self.ring[0];
            let size = self.ring[1] as usize | (self.ring[2] as usize) << 8;
            if (fd != 0 && rec_fd != fd) || out.len() + size > QUEUE_WRITE_MAX {
                break;
            }
            self.ring.drain(..QUEUE_HEADER);
            out.extend(self.ring.drain(..size));
            fd = rec_fd;
        }
        fd
    }
}

/// Bytes for descriptor `fd`: queued while the writer runs, else straight out.
fn emit(fd: u8, mut data: &[u8]) {
    if !QUEUE_RUNNING.load(Relaxed) {
        write_all(fd, data);
        return;
    }
    let mut q = lock(&QUEUE);
    if q.dropped > 0 {
        let note = format!("---- {} bytes of log dropped: the card fell behind ----\n", q.dropped);
        if q.record(fd, note.as_bytes()) {
            q.dropped = 0;
        }
    }
    while !data.is_empty() {
        let part = data.len().min(QUEUE_RECORD_MAX);
        if q.dropped > 0 || !q.record(fd, &data[..part]) {
            q.dropped += data.len() as u64;
            break;
        }
        data = &data[part..];
    }
    QUEUE_FILLED.notify_one();
}

fn queue_writer() {
    let mut out = Vec::with_capacity(QUEUE_WRITE_MAX);
    let mut unsynced = false;
    let mut synced_at = Instant::now();
    loop {
        let mut q = lock(&QUEUE);
        while q.ring.is_empty() {
            q.writing = false;
            QUEUE_EMPTIED.notify_all();
            if !unsynced {
                q = QUEUE_FILLED.wait(q).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let Some(wait) = (synced_at + QUEUE_SYNC).checked_duration_since(Instant::now()) else { break };
            let (g, timeout) = QUEUE_FILLED.wait_timeout(q, wait).unwrap_or_else(|e| e.into_inner());
            q = g;
            if timeout.timed_out() {
                break;
            }
        }
        let fd = if q.ring.is_empty() { 0 } else { q.take(&mut out) };
        q.writing = fd != 0;
        drop(q);

        if fd != 0 {
            write_all(fd, &out);
            unsynced = true;
        }
        if unsynced && synced_at.elapsed() >= QUEUE_SYNC {
            sync_card();
            synced_at = Instant::now();
            unsynced = false;
        }
    }
}

/// Waits until everything queued so far is written, at most QUEUE_DRAIN.
fn queue_drain() {
    if !QUEUE_RUNNING.load(Relaxed) {
        return;
    }
    let due = Instant::now() + QUEUE_DRAIN;
    let mut q = lock(&QUEUE);
    while !q.ring.is_empty() || q.writing {
        let Some(left) = due.checked_duration_since(Instant::now()) else { break };
        q = QUEUE_EMPTIED.wait_timeout(q, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

fn queue_start() {
    if QUEUE_RUNNING.load(Relaxed) {
        return;
    }
    if std::thread::Builder::new().name("logwriter".into()).spawn(queue_writer).is_ok() {
        QUEUE_RUNNING.store(true, Relaxed);
    }
}

/// `logging_flush`: waits, 1.5 s at most, until every line printed so far has
/// been handed to the file. Before powering off or rebooting.
pub fn flush() {
    queue_drain();
}

// ---------------------------------------------------------------------------
// The time on every line
// ---------------------------------------------------------------------------

struct Stamp {
    line_start: bool,
}

static STAMP_OUT: Mutex<Stamp> = Mutex::new(Stamp { line_start: true });
static STAMP_ERR: Mutex<Stamp> = Mutex::new(Stamp { line_start: true });
/// year * 366 + day of year of the last date line; -1 before the first.
static STAMP_DAY: AtomicI32 = AtomicI32::new(-1);

pub type LineTap = fn(&str);
static LINE_TAP: OnceLock<LineTap> = OnceLock::new();

/// Every whole line printed through this module, without its newline and
/// before its stamp. Called with the stream's lock held: must be quick and
/// must not print. Set once.
pub fn set_line_tap(tap: LineTap) {
    let _ = LINE_TAP.set(tap);
}

/// Local time: (year * 366 + yday, date line, "HH:MM:SS.mmm ").
fn now_local() -> (i32, String, String) {
    #[cfg(unix)]
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&ts.tv_sec, &mut tm).is_null() {
            return (-1, String::new(), String::new());
        }
        (
            tm.tm_year * 366 + tm.tm_yday,
            format!("---- {:04}-{:02}-{:02} ----\n", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
            format!("{:02}:{:02}:{:02}.{:03} ", tm.tm_hour, tm.tm_min, tm.tm_sec, ts.tv_nsec / 1_000_000),
        )
    }
    #[cfg(not(unix))]
    {
        // The Windows host has no localtime here: UTC, which is enough to read a log by.
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let (s, ms) = (d.as_secs(), d.subsec_millis());
        let days = (s / 86400) as i32;
        (days, format!("---- day {days} (UTC) ----\n"), format!("{:02}:{:02}:{:02}.{ms:03} ", s / 3600 % 24, s / 60 % 60, s % 60))
    }
}

fn write_stamp(fd: u8) {
    let (day, date, time) = now_local();
    if day >= 0 && STAMP_DAY.swap(day, Relaxed) != day {
        emit(fd, date.as_bytes());
    }
    emit(fd, time.as_bytes());
}

/// `stamp_write`: whatever was printed, cut into lines, each new line stamped.
/// An empty line stays empty.
pub fn write(stream: Stream, data: &[u8]) {
    let fd = stream as u8;
    let mut st = lock(if stream == Stream::Out { &STAMP_OUT } else { &STAMP_ERR });
    let mut rest = data;
    while !rest.is_empty() {
        let nl = rest.iter().position(|&b| b == b'\n');
        let len = nl.map_or(rest.len(), |i| i + 1);
        if st.line_start && rest[0] != b'\n' {
            write_stamp(fd);
            if let (Some(tap), Some(i)) = (LINE_TAP.get(), nl) {
                tap(&String::from_utf8_lossy(&rest[..i]));
            }
        }
        emit(fd, &rest[..len]);
        st.line_start = nl.is_some();
        rest = &rest[len..];
    }
}

#[doc(hidden)]
pub fn print_fmt(stream: Stream, args: std::fmt::Arguments) {
    let mut s = String::new();
    let _ = s.write_fmt(args);
    s.push('\n');
    write(stream, s.as_bytes());
}

/// `printf(...)` + newline, stamped, to the log's stdout.
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::core::logging::print_fmt($crate::core::logging::Stream::Out, format_args!($($arg)*)) };
}

/// `fprintf(stderr, ...)` + newline, stamped.
#[macro_export]
macro_rules! log_err {
    ($($arg:tt)*) => { $crate::core::logging::print_fmt($crate::core::logging::Stream::Err, format_args!($($arg)*)) };
}

// ---------------------------------------------------------------------------
// Where descriptors 1 and 2 point
// ---------------------------------------------------------------------------

#[derive(Default)]
struct State {
    sd_log_path: String,
    on_sd: bool,
    /// The file 1 and 2 currently feed; dropping it closes our copy.
    active: Option<std::fs::File>,
    early: bool, // `active` is the early held file
    usb: bool,   // `active` is the USB held file
    usb_was_on_sd: bool,
    synced_size: Option<u64>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    lock(&STATE)
}

/// `logging_path`: the file being written, or why there is none.
pub fn path() -> String {
    if let Some(s) = state().as_ref().filter(|s| s.on_sd && !s.sd_log_path.is_empty()) {
        return s.sd_log_path.clone();
    }
    if to_sd() {
        lang::tr("log_card_missing")
    } else {
        lang::tr("log_disabled")
    }
}

/// The setting, not whether the file happens to be open (a pulled card must
/// not read as the option switching itself off).
pub fn to_sd() -> bool {
    config::main().get_bool("system", "log_to_sd", false)
}

#[cfg(unix)]
mod fds {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    /// A file on tmpfs, unlinked at once: a name for nobody, nothing left
    /// behind by a boot that does not finish.
    pub fn open_held(path: &str) -> Option<File> {
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).ok()?;
        let _ = std::fs::remove_file(path);
        Some(f)
    }

    /// Copies what a held file collected (at most HELD_MAX) into `dest`.
    pub fn drain_held(mut held: File, dest: Option<&mut File>) {
        flush();
        // 1 and 2 share the held file's offset, so where it stands is its size.
        let size = held.stream_position().unwrap_or(0).min(HELD_MAX);
        if let (Some(dest), true) = (dest, size > 0) {
            if held.seek(SeekFrom::Start(0)).is_ok() {
                // A plain read/write loop: io::copy between two files uses
                // copy_file_range (GLIBC_2.27), and the R1 has glibc 2.22.
                let mut buf = [0u8; 4096];
                let mut left = size as usize;
                while left > 0 {
                    let want = left.min(buf.len());
                    match held.read(&mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if dest.write_all(&buf[..n]).is_err() {
                                break;
                            }
                            left -= n;
                        }
                    }
                }
                let _ = dest.flush();
            }
        }
    }

    /// Points 1 and 2 at `file` and makes it the active one (the previous is
    /// closed). Nothing changes when the descriptors cannot be moved.
    pub fn redirect_to(s: &mut State, file: File) -> Result<(), File> {
        flush();
        let fd = file.as_raw_fd();
        unsafe {
            if libc::dup2(fd, 1) < 0 || libc::dup2(fd, 2) < 0 {
                return Err(file);
            }
        }
        s.active = Some(file);
        s.early = false;
        s.usb = false;
        s.synced_size = None;
        Ok(())
    }

    pub fn open_append(path: &str) -> Option<File> {
        OpenOptions::new().append(true).create(true).open(path).ok()
    }

    pub fn sync_active(s: &mut State) {
        if !s.on_sd {
            return;
        }
        let Some(f) = s.active.as_ref() else { return };
        let Ok(meta) = f.metadata() else { return };
        if s.synced_size != Some(meta.len()) && f.sync_data().is_ok() {
            s.synced_size = Some(meta.len());
        }
    }
}

/// Startup output held until the card turns up goes either into `dest` or nowhere.
#[cfg(unix)]
fn flush_early(s: &mut State, dest: Option<&mut std::fs::File>) {
    if s.early {
        if let Some(held) = s.active.take() {
            s.early = false;
            fds::drain_held(held, dest);
        }
    }
}

#[cfg(unix)]
fn open_sd_log(s: &mut State) -> bool {
    if s.sd_log_path.is_empty() {
        return false;
    }
    let Some(mut file) = fds::open_append(&s.sd_log_path) else { return false };
    flush_early(s, Some(&mut file));
    if fds::redirect_to(s, file).is_err() {
        return false;
    }
    s.on_sd = true;
    let path = s.sd_log_path.clone();
    crate::log_info!("log: writing to {path}");
    true
}

/// Output nowhere: /dev/null keeps every print harmless.
#[cfg(unix)]
fn open_null_log(s: &mut State) {
    flush_early(s, None);
    if let Ok(sink) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = fds::redirect_to(s, sink);
    }
    s.on_sd = false;
}

/// `logging_init`: starts stamping and the writer, and on the device sends
/// everything to tmpfs until the card is attached. `SONIX_LOG` names a file
/// that wins over everything.
pub fn init() {
    queue_start();
    #[cfg(unix)]
    {
        relay_start();
        let mut g = state();
        let s = g.get_or_insert_with(State::default);
        if let Some(path) = std::env::var("SONIX_LOG").ok().filter(|p| !p.is_empty()) {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&path) {
                if fds::redirect_to(s, f).is_ok() {
                    s.on_sd = true;
                    s.sd_log_path = path;
                }
            }
            return;
        }
        if cfg!(target_arch = "mips") {
            if let Some(held) = fds::open_held(EARLY_HELD_PATH) {
                if fds::redirect_to(s, held).is_ok() {
                    s.early = true;
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        state().get_or_insert_with(State::default);
    }
}

/// `logging_attach_sd`: moves the log onto the card, if the settings ask for
/// it. Once the card is mounted and the config read.
pub fn attach_sd(sd_root: Option<&str>) {
    #[cfg(unix)]
    {
        if std::env::var_os("SONIX_LOG").is_some() {
            return;
        }
        let mut g = state();
        let s = g.get_or_insert_with(State::default);
        if let Some(root) = sd_root.filter(|r| !r.is_empty()) {
            let folder = format!("{root}/{LOG_SUBDIR}");
            let _ = std::fs::create_dir(&folder);
            s.sd_log_path = format!("{folder}/{LOG_FILE_NAME}");
        }
        resume_after_usb_locked(s);
        if s.on_sd {
            return;
        }
        if to_sd() && open_sd_log(s) {
            return;
        }
        open_null_log(s);
    }
    #[cfg(not(unix))]
    let _ = sd_root;
}

/// `logging_set_to_sd`: turns card logging on or off now and remembers it.
pub fn set_to_sd(enabled: bool) {
    {
        let mut cfg = config::main();
        cfg.set_bool("system", "log_to_sd", enabled);
        cfg.save();
    }
    #[cfg(unix)]
    {
        let mut g = state();
        let s = g.get_or_insert_with(State::default);
        if enabled == s.on_sd {
            return;
        }
        if enabled {
            if !open_sd_log(s) {
                open_null_log(s);
            }
            return;
        }
        crate::log_info!("log: card logging off");
        open_null_log(s);
    }
}

/// `logging_suspend_for_usb`: the card is about to go (USB export, pulled):
/// release the file and hold output on tmpfs meanwhile.
pub fn suspend_for_usb() {
    #[cfg(unix)]
    {
        let mut g = state();
        let Some(s) = g.as_mut() else { return };
        // Pulling a card fires two uevents: the second call must not undo the first.
        if !s.on_sd || s.usb {
            return;
        }
        s.usb_was_on_sd = true;
        crate::log_info!("log: card log released, holding output until the card is back");
        match fds::open_held(USB_HELD_PATH).map(|f| fds::redirect_to(s, f)) {
            Some(Ok(())) => s.usb = true,
            _ => open_null_log(s),
        }
        s.on_sd = false;
    }
}

/// `logging_resume_after_usb`: reopens the card's log and appends what was
/// said in between.
pub fn resume_after_usb() {
    #[cfg(unix)]
    {
        let mut g = state();
        if let Some(s) = g.as_mut() {
            resume_after_usb_locked(s);
        }
    }
}

#[cfg(unix)]
fn resume_after_usb_locked(s: &mut State) {
    if !s.usb_was_on_sd {
        return;
    }
    let held = if s.usb { s.usb = false; s.active.take() } else { None };
    match (!s.sd_log_path.is_empty()).then(|| fds::open_append(&s.sd_log_path)).flatten() {
        Some(mut file) => {
            if let Some(h) = held {
                fds::drain_held(h, Some(&mut file));
            }
            if fds::redirect_to(s, file).is_err() {
                open_null_log(s);
                return;
            }
            s.on_sd = true;
            s.usb_was_on_sd = false; // spent only once it has paid off
            crate::log_info!("log: card log resumed");
        }
        None => {
            // Not back writable: keep the flag so a reinsert can still bring it back.
            if let Some(h) = held {
                fds::drain_held(h, None);
            }
            open_null_log(s);
        }
    }
}

fn sync_card() {
    #[cfg(unix)]
    if let Ok(mut g) = STATE.try_lock() {
        // The log is moving when the lock is taken; the next call catches up.
        if let Some(s) = g.as_mut() {
            fds::sync_active(s);
        }
    }
}

/// `logging_sync`: writes the card's log through if it grew. Does nothing
/// while the writer thread runs (it syncs by itself).
pub fn sync() {
    if !QUEUE_RUNNING.load(Relaxed) {
        sync_card();
    }
}

// ---------------------------------------------------------------------------
// The daemons' output: a pipe, copied into the log a line at a time, so no
// daemon holds a descriptor on the card's file.
// ---------------------------------------------------------------------------

#[cfg(unix)]
static RELAY: OnceLock<(i32, i32)> = OnceLock::new();

#[cfg(unix)]
fn relay_start() {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return;
    }
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let read_fd = fds[0];
    let spawned = std::thread::Builder::new().name("logrelay".into()).spawn(move || {
        super::thread::be_background(Some("logrelay"));
        let (mut chunk, mut line) = ([0u8; 256], Vec::with_capacity(RELAY_LINE_MAX));
        let relay = |l: &mut Vec<u8>| {
            if !l.is_empty() {
                l.push(b'\n');
                write(Stream::Err, l);
            }
            l.clear();
        };
        loop {
            let got = unsafe { libc::read(read_fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if got < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if got <= 0 {
                break;
            }
            for &b in &chunk[..got as usize] {
                if b == b'\n' {
                    relay(&mut line);
                    continue;
                }
                line.push(b);
                if line.len() == RELAY_LINE_MAX {
                    relay(&mut line);
                }
            }
        }
    });
    if spawned.is_ok() {
        let _ = RELAY.set((fds[0], fds[1]));
    } else {
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}

/// `logging_child_stdio`: in a forked child before exec (e.g. from
/// `CommandExt::pre_exec`): stdout and stderr into the relay pipe. Only
/// async-signal-safe calls. Does nothing without [`init`].
#[cfg(unix)]
pub fn child_stdio() {
    if let Some(&(r, w)) = RELAY.get() {
        unsafe {
            libc::dup2(w, 1);
            libc::dup2(w, 2);
            // A reader of its own (not close-on-exec): a write never meets a
            // pipe without a reader, so never SIGPIPE.
            libc::dup(r);
        }
    }
}

// ---------------------------------------------------------------------------
// When the kernel dies under the player
//
// The guard thread is made at startup; told the moment an oops report begins,
// it sets panic_on_oops, gives the orderly restart OOPS_DEADLINE, then resets
// through /proc/sysrq-trigger. kernel.panic is set to restart after 10 s.
// ---------------------------------------------------------------------------

const OOPS_DEADLINE: Duration = Duration::from_secs(15);
const KERNEL_PANIC_RESTART_S: &str = "10";
const KMSG_LEVEL_MAX: i32 = 4;
const KMSG_LINES_PER_CALL: usize = 20;
/// The device: the host's kernel is the desk's own, nothing here restarts it.
const ON_DEVICE: bool = cfg!(all(target_os = "linux", target_arch = "mips"));

static OOPS_GO: OnceLock<std::sync::mpsc::SyncSender<()>> = OnceLock::new();
static OOPS_ARMED: AtomicBool = AtomicBool::new(false);
static OOPS_SEEN: AtomicBool = AtomicBool::new(false);

fn proc_write(path: &str, value: &str) -> bool {
    std::fs::write(path, value).is_ok()
}

#[cfg(target_os = "linux")]
fn reboot_now() {
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
}

fn oops_guard_start() {
    if !ON_DEVICE {
        return;
    }
    if let Ok(cur) = std::fs::read_to_string("/proc/sys/kernel/panic") {
        if cur.trim().parse::<i64>().unwrap_or(0) == 0 && proc_write("/proc/sys/kernel/panic", KERNEL_PANIC_RESTART_S) {
            crate::log_err!("kernel: a kernel panic restarts the device after {KERNEL_PANIC_RESTART_S} s");
        }
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    let started = std::thread::Builder::new().name("oops guard".into()).spawn(move || {
        super::thread::be_realtime(Some("oops guard"), 20);
        if rx.recv().is_err() {
            return;
        }
        proc_write("/proc/sys/kernel/panic_on_oops", "1");
        std::thread::sleep(OOPS_DEADLINE);
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/proc/sysrq-trigger") {
            use std::io::Write;
            let _ = f.write_all(b"s"); // an emergency sync by the kernel's own threads
            std::thread::sleep(Duration::from_secs(2));
            let _ = f.write_all(b"b");
        }
        #[cfg(target_os = "linux")]
        unsafe {
            libc::reboot(libc::RB_AUTOBOOT);
        }
    });
    if started.is_ok() {
        let _ = OOPS_GO.set(tx);
    }
}

fn oops_guard_arm() {
    if let Some(tx) = OOPS_GO.get() {
        if !OOPS_ARMED.swap(true, Relaxed) {
            let _ = tx.try_send(());
        }
    }
}

/// The first line of a die() report on MIPS: "Oops[#1]:", "Kernel bug detected[#1]:".
fn kernel_died_line(text: &str) -> bool {
    text.len() > 2 && text.ends_with("]:") && text.contains("[#")
}

/// "level,seq,usec,flags;text" -> (level, usec, text).
fn parse_kmsg(record: &str) -> Option<(i32, u64, &str)> {
    let (head, text) = record.split_once(';')?;
    let text = text.split('\n').next().unwrap_or("");
    let mut f = head.split(',');
    let level = f.next()?.trim().parse::<i32>().ok()?;
    let _seq = f.next();
    let usec = f.next().and_then(|u| u.parse::<u64>().ok()).unwrap_or(0);
    Some((level, usec, text))
}

#[cfg(target_os = "linux")]
struct Kmsg(std::fs::File);

#[cfg(target_os = "linux")]
static KMSG: Mutex<Option<Option<Kmsg>>> = Mutex::new(None); // None: not tried yet

/// Copies what the kernel has said since the last call; true when a die()
/// report began in it.
#[cfg(target_os = "linux")]
fn kmsg_copy(k: &mut Kmsg) -> bool {
    use std::io::Read;
    let (mut died, mut printed, mut skipped) = (false, 0usize, 0usize);
    let mut buf = [0u8; 1024];
    loop {
        let got = match k.0.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted || e.raw_os_error() == Some(libc::EPIPE) => continue,
            Err(_) => break, // EAGAIN: nothing more for now
        };
        let rec = String::from_utf8_lossy(&buf[..got]);
        let Some((level, usec, text)) = parse_kmsg(&rec) else { continue };
        if level & 7 > KMSG_LEVEL_MAX {
            continue;
        }
        let seen = OOPS_SEEN.load(Relaxed);
        if !seen && kernel_died_line(text) {
            OOPS_SEEN.store(true, Relaxed);
            died = true;
            oops_guard_arm(); // before printing: that goes through the failed kernel
        }
        if !OOPS_SEEN.load(Relaxed) && printed >= KMSG_LINES_PER_CALL {
            skipped += 1;
            continue;
        }
        crate::log_err!("kernel: <{}> [{:5}.{:06}] {}", level & 7, usec / 1_000_000, usec % 1_000_000, text);
        printed += 1;
    }
    if skipped > 0 {
        crate::log_err!("kernel: {skipped} more lines not copied");
    }
    died
}

/// `logging_follow_kernel`: the kernel's warnings and errors since the last
/// call, as "kernel:" lines; after an oops, the device is restarted. About
/// once a second, from one thread.
pub fn follow_kernel() {
    #[cfg(target_os = "linux")]
    {
        let mut g = lock(&KMSG);
        if g.is_none() {
            use std::io::Seek;
            use std::os::unix::fs::OpenOptionsExt;
            let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg");
            *g = Some(match opened {
                Ok(mut f) => {
                    let _ = f.seek(std::io::SeekFrom::End(0));
                    oops_guard_start();
                    Some(Kmsg(f))
                }
                Err(e) => {
                    crate::log_err!("kernel: /dev/kmsg: {e}; kernel messages stay out of the log");
                    None
                }
            });
        }
        let Some(Some(k)) = g.as_mut() else { return };
        if kmsg_copy(k) {
            std::thread::sleep(Duration::from_millis(300)); // the report's tail
            kmsg_copy(k);
            drop(g);
            crate::log_err!("kernel: the kernel failed under the player; restarting the device");
            if ON_DEVICE {
                oops_guard_arm();
                flush();
                sync_card();
                reboot_now();
            } else {
                flush();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// What the kernel says about the previous run
// ---------------------------------------------------------------------------

/// The OOM killer announces itself with the first four; the rest are a card
/// that stopped answering.
const KERNEL_INTERESTING: [&str; 8] =
    ["Out of memory", "oom-kill", "Killed process", "lowmemorykiller", "mmc0: ", "I/O error", "EXT4-fs error", "FAT-fs error"];
const KERNEL_BUFFER_BYTES: usize = 16384;
const KERNEL_LINES_MAX: usize = 12;
const KEPT_BYTES_MAX: u64 = 512 * 1024;
const KEPT_LINES: usize = 40;
const KEPT_SIGNS: [&str; 6] = ["Kernel panic", "Oops", "Unable to handle", "BUG:", "Call Trace", "Internal error"];

/// The last `KEPT_LINES` lines of `data` (NULs read as spaces).
fn kept_tail(data: &str) -> Vec<&str> {
    let lines: Vec<&str> = data.split('\n').filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(KEPT_LINES)..].to_vec()
}

/// True when the file was there. `always`: print it even without a crash in
/// it, then delete it (pstore's dmesg records exist only for a crash).
fn report_kept(path: &str, always: bool) -> bool {
    use std::io::Read;
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut raw = Vec::new();
    let _ = f.take(KEPT_BYTES_MAX).read_to_end(&mut raw);
    for b in raw.iter_mut().filter(|b| **b == 0) {
        *b = b' ';
    }
    let data = String::from_utf8_lossy(&raw);
    if !data.is_empty() && (always || KEPT_SIGNS.iter().any(|s| data.contains(s))) {
        crate::log_err!("kernel: the end of {path} --");
        for l in kept_tail(&data) {
            crate::log_err!("kernel:   {l}");
        }
    }
    if always {
        let _ = std::fs::remove_file(path);
    }
    true
}

/// `logging_report_previous_run`: what pstore or /proc/last_kmsg kept of a
/// crash, and what the kernel's ring says about a process being killed.
pub fn report_previous_run() {
    let mut found = false;
    if let Ok(rd) = std::fs::read_dir("/sys/fs/pstore") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                found |= report_kept(&format!("/sys/fs/pstore/{name}"), name.starts_with("dmesg-"));
            }
        }
    }
    found |= report_kept("/proc/last_kmsg", false);
    if !found {
        crate::log_err!("kernel: nothing kept from before this start (no pstore, no /proc/last_kmsg)");
    }

    #[cfg(target_os = "linux")]
    {
        let mut buf = vec![0u8; KERNEL_BUFFER_BYTES];
        // SYSLOG_ACTION_READ_ALL (3): the whole buffer, nothing consumed.
        let got = unsafe { libc::klogctl(3, buf.as_mut_ptr().cast(), (KERNEL_BUFFER_BYTES - 1) as i32) };
        if got <= 0 {
            return; // no syscall, or reserved for root: not worth a line
        }
        let text = String::from_utf8_lossy(&buf[..got as usize]);
        let lines: Vec<&str> =
            text.split('\n').filter(|l| KERNEL_INTERESTING.iter().any(|k| l.contains(k))).take(KERNEL_LINES_MAX).collect();
        if !lines.is_empty() {
            crate::log_info!("kernel: what the kernel said before this start --");
            for l in lines {
                crate::log_info!("kernel:   {l}");
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (KERNEL_INTERESTING, KERNEL_BUFFER_BYTES, KERNEL_LINES_MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_records_and_takes() {
        let mut q = Queue { ring: VecDeque::new(), writing: false, dropped: 0 };
        assert!(q.record(1, b"a\n"));
        assert!(q.record(1, b"b\n"));
        assert!(q.record(2, b"c\n"));
        let mut out = Vec::new();
        assert_eq!(q.take(&mut out), 1);
        assert_eq!(out, b"a\nb\n"); // same descriptor, taken together
        assert_eq!(q.take(&mut out), 2);
        assert_eq!(out, b"c\n");
        assert_eq!(q.take(&mut out), 0);
        // Full: refused, not half-written.
        let big = vec![b'x'; QUEUE_RECORD_MAX];
        let mut n = 0;
        while q.record(1, &big) {
            n += 1;
        }
        assert_eq!(n, QUEUE_BYTES / (QUEUE_RECORD_MAX + QUEUE_HEADER));
        assert_eq!(q.ring.len() % (QUEUE_RECORD_MAX + QUEUE_HEADER), 0);
    }

    #[test]
    fn kernel_lines() {
        assert!(kernel_died_line("Oops[#1]:"));
        assert!(kernel_died_line("Unhandled kernel unaligned access[#1]:"));
        assert!(!kernel_died_line("mmc0: error -110"));
        assert_eq!(parse_kmsg("3,1234,5678901,-;mmc0: timeout\n SUBSYSTEM=mmc"), Some((3, 5678901, "mmc0: timeout")));
        assert_eq!(parse_kmsg("no separator"), None);
        let data: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let tail = kept_tail(&data);
        assert_eq!(tail.len(), KEPT_LINES);
        assert_eq!(*tail.last().unwrap(), "line 99");
    }

    /// Runs in a child process (see `log_file_end_to_end`): redirects its own
    /// fds 1 and 2, which must not happen inside the test harness itself.
    #[cfg(unix)]
    #[test]
    fn child_writes_log() {
        if std::env::var_os("SONIX_LOG_CHILD").is_none() {
            return;
        }
        init();
        crate::log_info!("child: first");
        crate::log_err!("child: second");
        write(Stream::Out, b"child: no newline yet ");
        write(Stream::Out, b"then one\n");
        flush();
        unsafe { libc::_exit(0) };
    }

    #[cfg(unix)]
    #[test]
    fn log_file_end_to_end() {
        let path = std::env::temp_dir().join(format!("sonix-log-{}.log", std::process::id()));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "core::logging::tests::child_writes_log", "--test-threads=1"])
            .env("SONIX_LOG_CHILD", "1")
            .env("SONIX_LOG", &path)
            .status()
            .unwrap();
        assert!(status.success());
        let log = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = log.lines().filter(|l| l.contains("child:") || l.starts_with("----")).collect();
        assert!(lines[0].starts_with("---- ") && lines[0].ends_with(" ----"), "{log}");
        let stamped = |l: &str, rest: &str| l.len() > 13 && l.as_bytes()[2] == b':' && l.as_bytes()[8] == b'.' && &l[13..] == rest;
        assert!(stamped(lines[1], "child: first"), "{log}");
        assert!(stamped(lines[2], "child: second"), "{log}");
        assert!(stamped(lines[3], "child: no newline yet then one"), "{log}");
    }

    #[test]
    fn stamps_lines() {
        static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
        set_line_tap(|l| lock(&SEEN).push(l.to_owned()));
        crate::log_info!("logging test: hello");
        write(Stream::Out, b"logging test: two\nlogging test: ");
        write(Stream::Out, b"three\n\n");
        let seen: Vec<String> = lock(&SEEN).iter().filter(|l| l.starts_with("logging test")).cloned().collect();
        assert_eq!(seen, ["logging test: hello", "logging test: two"]); // the split line is not whole
    }
}
