//! `src/system/streaming/streamturn.c`: one download at a time across every
//! service (one network, one card, one core), a shared "abandon everything",
//! and the shared prebuffer sizes.

use std::sync::{Condvar, Mutex};

/// Enough for the format headers plus margin before the decoder starts.
pub const STREAM_PREBUFFER: usize = 512 * 1024;
/// The first chunk, timed to measure network speed.
pub const STREAM_PROBE: usize = 256 * 1024;
/// Prefetch depth in seconds of music: floor and ceiling.
pub const STREAM_HEAD_SECS: f64 = 3.0;
pub const STREAM_HEAD_MAX_SECS: f64 = 12.0;

const ABANDON_MAX: usize = 4;

static BUSY: Mutex<bool> = Mutex::new(false);
static CHANGED: Condvar = Condvar::new();
static ABANDON: Mutex<Vec<fn()>> = Mutex::new(Vec::new());

/// Takes the turn, waiting until it is free. From a worker thread.
pub fn acquire() {
    let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        busy = CHANGED.wait(busy).unwrap_or_else(|e| e.into_inner());
    }
    *busy = true;
}

/// Releases it. Broadcast: a waiter may be a download or an idle-waiter.
pub fn release() {
    *BUSY.lock().unwrap_or_else(|e| e.into_inner()) = false;
    CHANGED.notify_all();
}

/// Waits until nothing downloads, without taking the turn.
pub fn wait_idle() {
    let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        busy = CHANGED.wait(busy).unwrap_or_else(|e| e.into_inner());
    }
}

/// Each cache registers how to abandon its own download.
pub fn register_abandon(f: fn()) {
    let mut fns = ABANDON.lock().unwrap_or_else(|e| e.into_inner());
    if fns.len() < ABANDON_MAX && !fns.iter().any(|g| *g as usize == f as usize) {
        fns.push(f);
    }
}

/// Abandons everything in flight, for every service. The calls are made
/// outside the lock: an abandon closes a socket under a blocked recv().
pub fn abandon_all() {
    let copy = ABANDON.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for f in copy {
        f();
    }
}

/// Holds the turn for a scope.
pub struct Turn(());

impl Turn {
    pub fn take() -> Turn {
        acquire();
        Turn(())
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    #[test]
    fn one_at_a_time() {
        static INSIDE: AtomicU32 = AtomicU32::new(0);
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let _t = Turn::take();
                    assert_eq!(INSIDE.fetch_add(1, Relaxed), 0);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    INSIDE.fetch_sub(1, Relaxed);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        wait_idle();
    }
}
