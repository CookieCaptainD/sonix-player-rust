//! Staying alive (main.c). The launcher reboots the device the moment this
//! process goes away -- a clean exit, a failed display, a segfault, a stray
//! SIGPIPE -- so a bug that would be a crash on a PC is a boot loop here,
//! with no console. Nothing may kill the process by default, and no failure
//! path returns from main: it parks, which leaves the device up, ADB
//! reachable and the log readable.
//!
//! Also here: the crash report, the interface watchdog, and the memory
//! settings main.c makes before anything else runs.

use sonix_system::audio::player;
use sonix_system::core::{crumb, logging, thread};
use sonix_system::device::power;
use sonix_system::library::library;
use sonix_system::{log_err, log_info};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// Cleared by SIGINT: the main loop ends and main returns.
pub static RUNNING: AtomicBool = AtomicBool::new(true);
/// Turned by the main loop on every pass; the watchdog watches it.
pub static UI_HEARTBEAT: AtomicU32 = AtomicU32::new(0);

// ---------------------------------------------------------------------------
// Async-signal-safe output: write(2) to stderr, no allocation, no locks.
// ---------------------------------------------------------------------------

fn write_raw(text: &str) {
    unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
}

fn write_hex(mut value: usize) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 2 + 2 * std::mem::size_of::<usize>()];
    let mut p = buf.len();
    loop {
        p -= 1;
        buf[p] = DIGITS[value & 0xf];
        value >>= 4;
        if value == 0 {
            break;
        }
    }
    p -= 2;
    buf[p] = b'0';
    buf[p + 1] = b'x';
    unsafe { libc::write(libc::STDERR_FILENO, buf[p..].as_ptr().cast(), buf.len() - p) };
}

/// Decimal: a pid in hex is a pid nobody can match against `ps`.
fn write_dec(mut value: usize) {
    let mut buf = [0u8; 24];
    let mut p = buf.len();
    loop {
        p -= 1;
        buf[p] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    unsafe { libc::write(libc::STDERR_FILENO, buf[p..].as_ptr().cast(), buf.len() - p) };
}

// ---------------------------------------------------------------------------
// What the machine was holding when it fell over. On this device the kernel
// reports every user fault with si_addr zero, so the faulting address has to
// be worked out from the instruction at pc and its register: the registers go
// in the log. -O3 with no frame pointer leaves nothing to unwind, but return
// addresses still lie on the stack: the words that fall inside the program's
// code give the chain of callers back. Plain memory reads, all of it.
// ---------------------------------------------------------------------------

extern "C" {
    // GNU ld's markers around the program's code.
    static __executable_start: u8;
    static etext: u8;
}

fn text_bounds() -> (usize, usize) {
    (&raw const __executable_start as usize, &raw const etext as usize)
}

#[cfg(all(target_arch = "mips", target_env = "gnu"))]
mod regs {
    pub const NAMES: [&str; 32] = [
        "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "s0", "s1", "s2", "s3", "s4", "s5",
        "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "s8", "ra",
    ];
    // The o32 kernel's ucontext: the sigcontext is 8-aligned (64-bit pc and
    // registers even on a 32-bit CPU).
    #[repr(C)]
    struct StackT {
        sp: *mut std::ffi::c_void,
        size: usize,
        flags: i32,
    }
    #[repr(C)]
    struct SigContext {
        regmask: u32,
        status: u32,
        pc: u64,
        regs: [u64; 32],
    }
    #[repr(C)]
    struct UContext {
        flags: u32,
        link: *mut std::ffi::c_void,
        stack: StackT,
        mcontext: SigContext,
    }
    pub unsafe fn reg(uc: *const std::ffi::c_void, i: usize) -> usize {
        (*uc.cast::<UContext>()).mcontext.regs[i] as usize
    }
    pub unsafe fn pc(uc: *const std::ffi::c_void) -> usize {
        (*uc.cast::<UContext>()).mcontext.pc as usize
    }
    pub unsafe fn sp(uc: *const std::ffi::c_void) -> usize {
        reg(uc, 29)
    }
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
mod regs {
    // The host build, so the report can be exercised in the simulator too.
    pub const NAMES: [&str; 16] = ["r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15", "rdi", "rsi", "rbp", "rbx", "rdx", "rax", "rcx", "rsp"];
    const REG_RSP: usize = 15;
    const REG_RIP: usize = 16;
    pub unsafe fn reg(uc: *const std::ffi::c_void, i: usize) -> usize {
        (*uc.cast::<libc::ucontext_t>()).uc_mcontext.gregs[i] as usize
    }
    pub unsafe fn pc(uc: *const std::ffi::c_void) -> usize {
        reg(uc, REG_RIP)
    }
    pub unsafe fn sp(uc: *const std::ffi::c_void) -> usize {
        reg(uc, REG_RSP)
    }
}

#[cfg(any(all(target_arch = "mips", target_env = "gnu"), all(target_arch = "x86_64", target_env = "gnu")))]
unsafe fn write_context(uc: *const c_void) {
    let sp = regs::sp(uc);
    write_raw("*** pc: ");
    write_hex(regs::pc(uc));
    #[cfg(target_arch = "mips")]
    {
        write_raw("  ra: ");
        write_hex(regs::reg(uc, 31));
    }
    write_raw("\n*** addr2line -f -C -i -e sonix_player <pc> <ra>\n");

    // The stack first: whether it overflowed decides whether the registers
    // are even worth reading.
    write_raw("*** sp: ");
    write_hex(sp);
    let bounds = thread::stack_bounds();
    match bounds {
        None => write_raw("  (stack bounds unknown on this thread)\n"),
        Some((lo, hi)) if sp < lo || sp >= hi => {
            write_raw("  stack ");
            write_hex(lo);
            write_raw("..");
            write_hex(hi);
            write_raw("  OUTSIDE ITS STACK\n");
        }
        Some((lo, hi)) => {
            write_raw("  stack ");
            write_hex(lo);
            write_raw("..");
            write_hex(hi);
            write_raw("  room left ");
            write_dec(sp - lo);
            write_raw(" bytes, used ");
            write_dec(hi - sp);
            write_raw("\n");
        }
    }

    // Four to a line, named: the name says which one the instruction used.
    for (i, name) in regs::NAMES.iter().enumerate() {
        write_raw(if i % 4 == 0 { "*** " } else { "  " });
        write_raw(name);
        write_raw("=");
        write_hex(regs::reg(uc, i));
        if i % 4 == 3 {
            write_raw("\n");
        }
    }

    // Not a backtrace -- dead frames leave stale addresses -- but addr2line
    // names the functions that were on the way in. Only within known bounds:
    // a second fault inside the handler would leave the log empty.
    const TRACE_MAX: usize = 24;
    let (code_lo, code_hi) = text_bounds();
    let Some((_, hi)) = bounds.filter(|&(lo, hi)| sp >= lo && sp < hi) else { return };
    if code_lo == 0 || code_hi <= code_lo {
        return;
    }
    write_raw("*** on the stack, addr2line these:\n*** ");
    let mut shown = 0;
    let mut at = sp;
    while at + std::mem::size_of::<usize>() <= hi && shown < TRACE_MAX {
        let word = std::ptr::read_unaligned(at as *const usize);
        at += std::mem::size_of::<usize>();
        if word < code_lo || word >= code_hi {
            continue;
        }
        write_hex(word);
        shown += 1;
        write_raw(if shown % 6 == 0 { "\n*** " } else { " " });
    }
    write_raw("\n");
}

#[cfg(not(any(all(target_arch = "mips", target_env = "gnu"), all(target_arch = "x86_64", target_env = "gnu"))))]
unsafe fn write_context(_uc: *const c_void) {}

/// The breadcrumbs that have something to say: which file the player had in
/// hand when it fell over.
fn write_crumbs() {
    for (label, c) in [
        ("*** last file the player touched: ", &crumb::SCAN),
        ("*** track: ", &crumb::TRACK),
        ("*** decoding the artwork of: ", &crumb::ARTWORK),
    ] {
        let mut buf = [0u8; crumb::CRUMB_LEN];
        let what = c.read_into(&mut buf);
        if !what.is_empty() {
            write_raw(label);
            unsafe { libc::write(libc::STDERR_FILENO, what.as_ptr().cast(), what.len()) };
            write_raw("\n");
        }
    }
}

/// SIGSEGV and friends: the report, then park. Never re-raises: dying is what
/// causes the reboot. With pc in the log,
///   mipsel-rockbox-linux-gnu-addr2line -f -e sonix_player 0x...
/// names the function and the line.
extern "C" fn crash_handler(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut c_void) {
    let name = match sig {
        libc::SIGSEGV => "SIGSEGV (bad memory access)",
        libc::SIGBUS => "SIGBUS (misaligned or bad address)",
        libc::SIGILL => "SIGILL (illegal instruction)",
        libc::SIGFPE => "SIGFPE (arithmetic error)",
        libc::SIGABRT => "SIGABRT (abort)",
        _ => "signal",
    };
    write_raw("\n*** sonix_player crashed: ");
    write_raw(name);
    write_raw(" ***\n");
    if !info.is_null() {
        write_raw("*** fault address: ");
        write_hex(unsafe { (*info).si_addr() } as usize);
        write_raw("  code: ");
        write_hex(unsafe { (*info).si_code } as usize);
        write_raw("\n");
    }
    if !context.is_null() {
        unsafe { write_context(context) };
    }
    write_crumbs();
    // Two stores to a bool: without it the scan keeps naming files and the
    // report ends up buried in the middle of the log.
    library::scan::stop();
    write_raw("*** staying alive so the device does not reboot; kill it over ADB to exit ***\n");
    // The log is on the card, which is never unmounted on the way out: the
    // crash block onto it before anything else.
    unsafe {
        libc::fsync(libc::STDERR_FILENO);
        libc::sync();
    }
    // The charger back on: gone down holding the charge limit, the battery
    // would never fill again until the next boot.
    power::charging_release();
    loop {
        unsafe { libc::pause() };
    }
}

/// SIGTERM and the other "stop now" signals: not faults, but the sender is
/// worth knowing (a supervisor script, or the user's power button). Reports,
/// then dies the way it would have anyway.
extern "C" fn terminate_handler(sig: libc::c_int, info: *mut libc::siginfo_t, _context: *mut c_void) {
    let name = match sig {
        libc::SIGTERM => "SIGTERM (asked to stop)",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGHUP => "SIGHUP",
        _ => "signal",
    };
    write_raw("\n*** sonix_player is being stopped: ");
    write_raw(name);
    write_raw(" ***\n");
    // si_pid is 0 when the kernel sent it.
    if !info.is_null() {
        write_raw("*** sent by pid ");
        write_dec(unsafe { (*info).si_pid() } as usize);
        write_raw(" uid ");
        write_dec(unsafe { (*info).si_uid() } as usize);
        write_raw("\n");
    }
    write_crumbs();
    library::scan::stop();
    unsafe {
        libc::fsync(libc::STDERR_FILENO);
        libc::sync();
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

extern "C" fn sigint_handler(_sig: libc::c_int) {
    RUNNING.store(false, Relaxed);
}

fn install(sigs: &[libc::c_int], handler: usize) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        for &s in sigs {
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
    }
}

/// Before anything else (after the webcgi short-cut).
pub fn install_signal_guards() {
    // A closed socket or pipe must never be fatal: a failed sys_server
    // handshake would otherwise be a boot loop. (Rust's runtime already
    // ignores SIGPIPE; said again, as main.c does.)
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    // A stack overflow leaves no room to run the handler in: SA_ONSTACK sends
    // it to the alternate stack.
    thread::signal_stack();
    // SA_SIGINFO carries the faulting address and the registers.
    install(&[libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT], crash_handler as *const () as usize);
    // SIGKILL cannot be caught: the kernel's log, read back at the next start,
    // is what catches that one.
    install(&[libc::SIGTERM, libc::SIGINT, libc::SIGQUIT, libc::SIGHUP], terminate_handler as *const () as usize);
}

/// SIGINT ends the main loop instead (main.c sets this after the guards).
pub fn install_sigint() {
    unsafe { libc::signal(libc::SIGINT, sigint_handler as *const () as usize) };
}

/// Instead of returning from main when something has gone wrong.
pub fn park(reason: &str) -> ! {
    log_err!("*** {reason}");
    log_err!("*** staying alive so the device does not reboot; kill it over ADB to exit");
    logging::flush();
    while RUNNING.load(Relaxed) {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
    std::process::exit(1)
}

// ---------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------

const M_TRIM_THRESHOLD: libc::c_int = -1;
const M_MMAP_THRESHOLD: libc::c_int = -3;

extern "C" {
    fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
}

/// glibc raises its mmap threshold on its own once large blocks are freed,
/// after which a decoded cover comes out of the arena -- which never shrinks.
/// Pinned, every large short-lived block is a mapping handed straight back.
pub fn tune_allocator() {
    unsafe {
        mallopt(M_MMAP_THRESHOLD, 96 * 1024);
        mallopt(M_TRIM_THRESHOLD, 128 * 1024);
    }
}

fn lines_of(path: &str, keys: &[&str]) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|t| t.lines().filter(|l| keys.iter().any(|k| l.starts_with(k))).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The process's and the system's memory, once at boot, so two boots can be
/// compared. VmLck should be the code and nothing else.
pub fn report_memory(when: &str) {
    for l in lines_of("/proc/self/status", &["VmSize:", "VmRSS:", "VmLck:"]) {
        log_err!("memory ({when}): {l}");
    }
    for l in lines_of("/proc/meminfo", &["MemTotal:", "MemFree:", "MemAvailable:"]) {
        log_err!("memory ({when}): {l}");
    }
}

/// Pins the executable pages -- the player's and the libraries' -- and
/// nothing else. Under pressure the kernel evicts clean code pages; the
/// playback thread then faults mid-frame with the card busy on a cover,
/// stalls for seconds, and the starved stream dies. "Code" is r-x: under
/// READ_IMPLIES_EXEC the data, heap and stack show up as rwxp too. The
/// player's own mapping holds .rodata after etext, which is left to the
/// kernel. Without /proc/self/maps, mlockall is the fallback.
pub fn lock_code_pages() {
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        if unsafe { libc::mlockall(libc::MCL_CURRENT) } != 0 {
            log_err!("mlockall: {}", std::io::Error::last_os_error());
        }
        return;
    };
    let page = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
        p if p > 0 => p as usize,
        _ => 4096,
    };
    let code_end = text_bounds().1;
    let here = lock_code_pages as *const () as usize;
    let (mut locked, mut writable, mut readonly, mut regions, mut refused) = (0usize, 0usize, 0usize, 0, 0);
    for line in maps.lines() {
        let mut it = line.split_whitespace();
        let (Some(range), Some(perms)) = (it.next(), it.next()) else { continue };
        let Some((a, b)) = range.split_once('-') else { continue };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(a, 16), usize::from_str_radix(b, 16)) else { continue };
        let p = perms.as_bytes();
        if end <= start || p.len() < 3 || p[2] != b'x' {
            continue;
        }
        if p[1] == b'w' {
            writable += end - start; // data wearing the x; see above
            continue;
        }
        let mut stop = end;
        if here >= start && here < end && code_end > start && code_end < end {
            stop = ((code_end + page - 1) & !(page - 1)).min(end);
            readonly += end - stop;
        }
        if unsafe { libc::mlock(start as *const c_void, stop - start) } == 0 {
            locked += stop - start;
            regions += 1;
        } else {
            refused += 1; // the kernel's own mappings
        }
    }
    log_err!(
        "memory: {regions} code regions locked in RAM ({} kB), {refused} refused, left {} kB writable and {} kB read-only",
        locked / 1024,
        writable / 1024,
        readonly / 1024
    );
}

/// The player is the last thing the OOM killer should pick: killing it
/// reboots the device.
pub fn set_oom_priority(value: &str) {
    let _ = std::fs::write("/proc/self/oom_score_adj", value);
}

/// At most nine tenths of every period to real-time threads: at -1 a
/// real-time thread that stops blocking holds the single core for good and
/// the device resets with nothing on the card.
pub fn limit_realtime_share() {
    const RT_SHARE_TENTHS: i64 = 9;
    let read = |p: &str| std::fs::read_to_string(p).ok().and_then(|t| t.trim().parse::<i64>().ok()).unwrap_or(0);
    let period = read("/proc/sys/kernel/sched_rt_period_us");
    let runtime = read("/proc/sys/kernel/sched_rt_runtime_us");
    if period <= 0 {
        return;
    }
    let wanted = period / 10 * RT_SHARE_TENTHS;
    if runtime >= 0 && runtime <= wanted {
        return;
    }
    let _ = std::fs::write("/proc/sys/kernel/sched_rt_runtime_us", wanted.to_string());
}

// ---------------------------------------------------------------------------
// The interface watchdog: when the UI thread stops turning the loop the
// device looks frozen and the log says nothing. On a stall every thread's
// name, state and kernel wait channel goes to the log.
// ---------------------------------------------------------------------------

const WATCHDOG_STALL_SECONDS: u32 = 5;
/// How long a play request may sit unclaimed: opening a device can take a
/// couple of seconds against a card still tearing the last stream down.
const WATCHDOG_PLAY_STALL_MS: i64 = 10000;

fn dump_threads() {
    // Memory first: MemAvailable on the floor is the kernel thrashing; Dirty
    // and Writeback are pages waiting for the card.
    for l in lines_of("/proc/meminfo", &["MemFree:", "MemAvailable:", "Dirty:", "Writeback:"]) {
        log_err!("watchdog:   {l}");
    }
    for l in lines_of("/proc/self/status", &["VmRSS:", "Threads:"]) {
        log_err!("watchdog:   {l}");
    }
    for (label, c) in [("last file", &crumb::SCAN), ("track", &crumb::TRACK), ("decoding artwork of", &crumb::ARTWORK)] {
        let s = c.get();
        if !s.is_empty() {
            log_err!("watchdog:   {label}: {s}");
        }
    }
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return };
    for t in tasks.flatten() {
        let tid = t.file_name().to_string_lossy().into_owned();
        let base = format!("/proc/self/task/{tid}");
        let comm = std::fs::read_to_string(format!("{base}/comm")).map(|s| s.trim_end().to_owned()).unwrap_or_else(|_| "?".into());
        // pid (comm) state ...: the comm can hold spaces.
        let state = std::fs::read_to_string(format!("{base}/stat"))
            .ok()
            .and_then(|l| l.rfind(") ").and_then(|i| l[i + 2..].chars().next()))
            .unwrap_or('?');
        let wchan = std::fs::read_to_string(format!("{base}/wchan")).unwrap_or_else(|_| "?".into());
        log_err!("watchdog:   tid {tid} ({comm}) state={state} wchan={wchan}");
    }
}

fn watchdog_thread() {
    // Above the playback thread (SCHED_RR 10): the way a single core stops
    // answering is a real-time thread that never blocks, and at normal
    // priority the watchdog would starve with the interface it reports on.
    thread::be_realtime(Some("watchdog"), 20);
    let mut last = UI_HEARTBEAT.load(Relaxed);
    let mut last_turns = player::loop_turns();
    let mut stalled_for = 0;
    let mut dumped = false;
    // A stalled playback thread is not obvious: the interface answers, the
    // track is logged as requested, and no sound comes out.
    let mut play_dumped = false;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        // Above every other real-time thread, so this still runs while one
        // of them holds the core.
        logging::follow_kernel();
        logging::sync();

        let turns = player::loop_turns();
        let turns_this_second = turns.wrapping_sub(last_turns);
        last_turns = turns;

        let waiting = player::play_request_age_ms();
        if waiting >= WATCHDOG_PLAY_STALL_MS {
            if !play_dumped {
                play_dumped = true;
                log_err!("watchdog: the playback thread has not taken a play request for {waiting} ms -- thread dump:");
                dump_threads();
                logging::sync();
            }
        } else {
            play_dumped = false;
        }

        let now = UI_HEARTBEAT.load(Relaxed);
        if now != last {
            if dumped {
                log_err!("watchdog: UI recovered after ~{stalled_for} s");
            }
            last = now;
            stalled_for = 0;
            dumped = false;
            continue;
        }
        stalled_for += 1;
        if stalled_for >= WATCHDOG_STALL_SECONDS && !dumped {
            log_err!("watchdog: UI thread has not run for {stalled_for} s (playback loop {turns_this_second} turns in the last second) -- thread dump:");
            dump_threads();
            logging::sync();
            dumped = true; // once per stall
        }
    }
}

pub fn watchdog_start() {
    if std::thread::Builder::new().name("watchdog".into()).spawn(watchdog_thread).is_err() {
        log_info!("watchdog: could not start");
    }
}
