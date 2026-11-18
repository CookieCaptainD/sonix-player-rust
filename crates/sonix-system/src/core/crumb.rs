//! The breadcrumbs of `src/system/core/utils.c`: the last thing the player
//! was doing, in fixed buffers a signal handler can read.
//!
//! One buffer per kind (scan, track, artwork), because three threads write
//! them. No lock and no allocation: each byte is an atomic, so a reader in a
//! signal handler may see a half-written path (still names the folder) but
//! never undefined behaviour.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

pub const CRUMB_LEN: usize = 600;

pub struct Crumb([AtomicU8; CRUMB_LEN]);

impl Crumb {
    #[allow(clippy::declare_interior_mutable_const)]
    pub const fn new() -> Self {
        const Z: AtomicU8 = AtomicU8::new(0);
        Self([Z; CRUMB_LEN])
    }

    /// Bounded copy, at most `CRUMB_LEN - 1` bytes. `None` clears it.
    pub fn set(&self, what: Option<&str>) {
        let src = what.map_or(&[][..], str::as_bytes);
        let n = src.len().min(CRUMB_LEN - 1);
        for (cell, &b) in self.0.iter().zip(&src[..n]) {
            cell.store(b, Relaxed);
        }
        self.0[n].store(0, Relaxed);
    }

    /// Copies the crumb into `buf` and returns the bytes up to the NUL.
    /// Signal-safe: no allocation, no lock.
    pub fn read_into<'a>(&self, buf: &'a mut [u8; CRUMB_LEN]) -> &'a [u8] {
        let mut n = 0;
        while n < CRUMB_LEN {
            let b = self.0[n].load(Relaxed);
            if b == 0 {
                break;
            }
            buf[n] = b;
            n += 1;
        }
        &buf[..n]
    }

    /// For ordinary code: a lossy copy as a `String`.
    pub fn get(&self) -> String {
        let mut buf = [0u8; CRUMB_LEN];
        String::from_utf8_lossy(self.read_into(&mut buf)).into_owned()
    }
}

impl Default for Crumb {
    fn default() -> Self {
        Self::new()
    }
}

/// `crumb_set` / `crumb_get`: the scan's position.
pub static SCAN: Crumb = Crumb::new();
/// `crumb_set_track`: the track being loaded.
pub static TRACK: Crumb = Crumb::new();
/// `crumb_set_artwork`: the file whose artwork is being decoded right now.
pub static ARTWORK: Crumb = Crumb::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_clear_and_bound() {
        let c = Crumb::new();
        assert_eq!(c.get(), "");
        c.set(Some("/sd/Music/a.flac"));
        assert_eq!(c.get(), "/sd/Music/a.flac");
        c.set(Some("x"));
        assert_eq!(c.get(), "x"); // shorter overwrite terminates
        c.set(Some(&"y".repeat(1000)));
        assert_eq!(c.get().len(), CRUMB_LEN - 1);
        c.set(None);
        assert_eq!(c.get(), "");
    }
}
