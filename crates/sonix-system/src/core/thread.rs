//! Thread priorities and the signal stack, from `src/system/core/utils.c`.
//!
//! The X1600E has one core: background work at default priority competes with
//! the interface and reads as the browser freezing. Linux only; elsewhere
//! (the Windows host) these are no-ops, as the C host build has no privilege
//! for most of them either.
//!
//! `deadline_in_ms` is not ported: Rust's `Condvar::wait_timeout` takes a
//! `Duration` and has no 32-bit `tv_nsec` trap.

use std::cell::Cell;

thread_local! {
    static STACK_BOUNDS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// The calling thread's stack (`low`, `high`), as noted by
/// [`signal_stack`]. For the crash handler, which cannot ask /proc itself.
pub fn stack_bounds() -> Option<(usize, usize)> {
    let (lo, hi) = STACK_BOUNDS.with(Cell::get);
    (lo != 0 && hi != 0).then_some((lo, hi))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::STACK_BOUNDS;
    use std::ffi::CString;

    const SCHED_IDLE: libc::c_int = 5;

    fn note_stack_bounds() {
        unsafe {
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
                return;
            }
            let mut base = std::ptr::null_mut();
            let mut size = 0;
            if libc::pthread_attr_getstack(&attr, &mut base, &mut size) == 0 && !base.is_null() && size != 0 {
                STACK_BOUNDS.with(|b| b.set((base as usize, base as usize + size)));
            }
            libc::pthread_attr_destroy(&mut attr);
        }
    }

    /// Frees the alternate stack when its thread ends (the scan thread is
    /// created anew for every rescan).
    struct AltStack {
        _mem: Vec<u8>, // held only to keep the memory alive while installed
    }
    impl Drop for AltStack {
        fn drop(&mut self) {
            unsafe {
                let mut off: libc::stack_t = std::mem::zeroed();
                off.ss_flags = libc::SS_DISABLE;
                libc::sigaltstack(&off, std::ptr::null_mut());
            }
        }
    }
    thread_local! {
        static ALT_STACK: std::cell::RefCell<Option<AltStack>> = const { std::cell::RefCell::new(None) };
    }

    pub fn signal_stack() {
        note_stack_bounds();
        unsafe {
            let mut cur: libc::stack_t = std::mem::zeroed();
            if libc::sigaltstack(std::ptr::null(), &mut cur) == 0
                && !cur.ss_sp.is_null()
                && cur.ss_flags & libc::SS_DISABLE == 0
            {
                return; // already has one (Rust's runtime installs one on its own threads)
            }
            let mut mem = vec![0u8; libc::SIGSTKSZ.max(32768)];
            let mut alt: libc::stack_t = std::mem::zeroed();
            alt.ss_sp = mem.as_mut_ptr().cast();
            alt.ss_size = mem.len();
            if libc::sigaltstack(&alt, std::ptr::null_mut()) == 0 {
                ALT_STACK.with(|s| *s.borrow_mut() = Some(AltStack { _mem: mem }));
            }
        }
    }

    fn tid() -> libc::id_t {
        unsafe { libc::syscall(libc::SYS_gettid) as libc::id_t }
    }

    fn set_policy(policy: libc::c_int, priority: libc::c_int) -> bool {
        unsafe {
            let mut p: libc::sched_param = std::mem::zeroed();
            p.sched_priority = priority;
            libc::pthread_setschedparam(libc::pthread_self(), policy, &p) == 0
        }
    }

    fn nice(level: libc::c_int) {
        unsafe { libc::setpriority(libc::PRIO_PROCESS, tid(), level) };
    }

    /// Shows in /proc/self/task/*/comm, which the watchdog's stall dump prints.
    pub fn set_name(name: &str) {
        if let Ok(c) = CString::new(name) {
            unsafe { libc::prctl(libc::PR_SET_NAME, c.as_ptr(), 0, 0, 0) };
        }
    }

    pub fn set_background_level(above_idle: bool) {
        if above_idle {
            set_policy(libc::SCHED_OTHER, 0);
            nice(10);
        } else if !set_policy(SCHED_IDLE, 0) {
            nice(19);
        }
    }

    pub fn be_background() {
        if !set_policy(SCHED_IDLE, 0) {
            nice(19);
        }
    }

    pub fn be_low_priority() {
        nice(10);
    }

    pub fn be_realtime(priority: i32) -> bool {
        set_policy(libc::SCHED_RR, priority)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub fn signal_stack() {}
    pub fn set_name(_: &str) {}
    pub fn set_background_level(_: bool) {}
    pub fn be_background() {}
    pub fn be_low_priority() {}
    pub fn be_realtime(_: i32) -> bool {
        false
    }
}

/// Own stack for signal handlers, so a stack overflow reaches the crash
/// handler; also notes this thread's stack bounds.
pub fn signal_stack() {
    imp::signal_stack();
}

/// SCHED_IDLE: runs only when the interface has nothing to do. First thing in
/// the thread function.
pub fn be_background(name: Option<&str>) {
    imp::signal_stack();
    imp::be_background();
    if let Some(n) = name {
        imp::set_name(n);
        crate::log_err!("thread: {n} runs in the background (SCHED_IDLE)");
    }
}

/// Nice 10: below the interface, but not starved by it -- for work the
/// interface is waiting on.
pub fn be_low_priority(name: Option<&str>) {
    imp::signal_stack();
    imp::be_low_priority();
    if let Some(n) = name {
        imp::set_name(n);
        crate::log_err!("thread: {n} runs below the interface (nice 10)");
    }
}

/// Moves between the two background levels, silently (called per job).
pub fn set_background_level(above_idle: bool) {
    imp::set_background_level(above_idle);
}

/// SCHED_RR at `priority`, for audio with a hard deadline. Failing is not
/// fatal.
pub fn be_realtime(name: Option<&str>, priority: i32) {
    imp::signal_stack();
    if let Some(n) = name {
        imp::set_name(n);
    }
    let got = imp::be_realtime(priority);
    if let Some(n) = name {
        crate::log_err!("thread: {n} runs {}", if got { "at RT priority" } else { "at normal priority (RT refused)" });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn calls_are_harmless_on_a_test_thread() {
        std::thread::spawn(|| {
            super::be_low_priority(Some("test"));
            super::set_background_level(true);
            #[cfg(target_os = "linux")]
            assert!(super::stack_bounds().is_some());
        })
        .join()
        .unwrap();
    }
}
