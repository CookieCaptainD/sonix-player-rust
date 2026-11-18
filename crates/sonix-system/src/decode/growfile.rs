//! `src/system/decode/growfile.c`: reading a file while someone else is still
//! writing it.
//!
//! Needed for Qobuz playback: the track downloads to the card and must start
//! immediately, not once the download has finished. The writer announces the
//! file ([`announce`]), reports how much has arrived ([`progress`]) and closes
//! at the end ([`finish`]). The reader opens with [`GrowFile::open`]: if nobody
//! announced that path, the file is an ordinary file and nothing is waited for.
//!
//! The module knows nothing about Qobuz, only about growing files: the cache
//! ties one end and the decoder the other.
//!
//! Offsets are `i64` where C has `long` (32 bits on the R1).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// How many downloads can be in flight together: the playing one and the
/// prefetch, with margin.
pub const MAX: usize = 4;

/// How long a piece is waited for while seeking. Far less than while reading: a
/// decoder's binary search asks for positions scattered across the file, and
/// the waiter is the audio thread.
pub const SEEK_WAIT_MS: u32 = 300;

/// Longest wait for a chunk that never arrives. Past this the download counts
/// as dead: a track that ends early beats an audio thread blocked forever.
const WAIT_TIMEOUT_MS: u32 = 20_000;

/// One wait slice; the abort question is asked between slices.
const SLICE_MS: u32 = 100;

#[derive(Clone, Default)]
struct Slot {
    path: String,
    done: i64,  // bytes written so far
    total: i64, // final size, 0 when the server did not say
    active: bool,
    failed: bool,
}

/// The table of files being written, with the condition readers wait on.
/// [`registry`] is the player's; tests make their own.
pub struct Registry {
    slots: Mutex<[Slot; MAX]>,
    grew: Condvar,
    abort: Mutex<Option<fn() -> bool>>,
}

impl Registry {
    pub const fn new() -> Self {
        const EMPTY: Slot = Slot { path: String::new(), done: 0, total: 0, active: false, failed: false };
        Registry { slots: Mutex::new([EMPTY; MAX]), grew: Condvar::new(), abort: Mutex::new(None) }
    }

    fn lock(&self) -> MutexGuard<'_, [Slot; MAX]> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn find(slots: &[Slot; MAX], path: &str) -> Option<usize> {
        slots.iter().position(|s| s.active && s.path == path)
    }

    /// Registers the question "is there a reason to stop waiting?" -- a stop, a
    /// pause, another track queued. The waits ask it every tenth of a second
    /// and give up at once on yes; without it the audio thread can sit in here
    /// for twenty seconds with a command already pressed.
    pub fn set_reader_abort(&self, cb: Option<fn() -> bool>) {
        *self.abort.lock().unwrap_or_else(|e| e.into_inner()) = cb;
    }

    fn should_abort(&self) -> bool {
        let cb = *self.abort.lock().unwrap_or_else(|e| e.into_inner());
        cb.is_some_and(|f| f())
    }

    // --- writer side ---------------------------------------------------------

    /// `total` is the final size when the server stated it, 0 when it did not.
    pub fn announce(&self, path: &str, total: i64) {
        let mut slots = self.lock();
        let i = Self::find(&slots, path).or_else(|| slots.iter().position(|s| !s.active));
        match i {
            Some(i) => {
                slots[i] = Slot { path: path.to_owned(), done: 0, total, active: true, failed: false };
                // The exact path tracked: the reference when a caller is told a
                // file is not growing while it very much is.
                crate::log_info!("growfile: following '{path}' ({total} bytes)");
            }
            // The file still grows, but readers will stop at what is on disk.
            // Logged because the symptom -- a track ending early -- points
            // nowhere on its own.
            None => crate::log_err!("growfile: no slot for {path}; its reader will not wait"),
        }
    }

    pub fn progress(&self, path: &str, done: i64) {
        let mut slots = self.lock();
        if let Some(i) = Self::find(&slots, path) {
            slots[i].done = done;
        }
        // Regardless: a reader waiting on a path closed since must find out.
        self.grew.notify_all();
    }

    /// End of the download; `ok` false means it died halfway, and waiting
    /// readers stop waiting instead of hanging there.
    pub fn finish(&self, path: &str, ok: bool) {
        let mut slots = self.lock();
        if let Some(i) = Self::find(&slots, path) {
            slots[i].active = false;
            slots[i].failed = !ok;
        }
        self.grew.notify_all();
    }

    /// True while that path is being written.
    pub fn is_growing(&self, path: &str) -> bool {
        Self::find(&self.lock(), path).is_some()
    }

    /// True if any file being written starts with `prefix`: whoever sweeps the
    /// directory must not delete the track being downloaded, nor its cover or
    /// tags.
    pub fn prefix_is_growing(&self, prefix: &str) -> bool {
        !prefix.is_empty() && self.lock().iter().any(|s| s.active && s.path.starts_with(prefix))
    }

    /// Waits until at least `need` bytes of `path` are on disk. `None` when
    /// nobody is writing it (the file is what it is), else how many there are
    /// when the wait stops -- fewer than `need` if the download ended, stalled
    /// or a command came in.
    fn wait_for(&self, path: &str, need: i64, timeout_ms: u32) -> Option<i64> {
        let mut slots = self.lock();
        let mut i = Self::find(&slots, path)?;
        let mut waited = 0;
        while slots[i].active && slots[i].done < need {
            // A pending command outranks any missing chunk.
            if self.should_abort() {
                break;
            }
            slots = self
                .grew
                .wait_timeout(slots, Duration::from_millis(SLICE_MS as u64))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            waited += SLICE_MS;
            if waited >= timeout_ms {
                if timeout_ms >= 1000 {
                    crate::log_err!(
                        "growfile: {path} stalled for {} s at {} bytes; giving up waiting",
                        waited / 1000,
                        slots[i].done
                    );
                }
                break;
            }
            // Finished meanwhile (or the slot reused for another file): the file
            // is what is on disk now, and the caller reads it.
            match Self::find(&slots, path) {
                Some(j) => i = j,
                None => return None,
            }
        }
        Some(slots[i].done)
    }

    /// How much of `path` has arrived and how much there will be. `None` when it
    /// is not growing (it is all there) or the server never stated the size --
    /// a seek must know this before trying, or it waits for bytes that arrive
    /// minutes later.
    pub fn span(&self, path: &str) -> Option<(i64, i64)> {
        let slots = self.lock();
        let i = Self::find(&slots, path)?;
        (slots[i].total > 0).then(|| (slots[i].done, slots[i].total))
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

static REGISTRY: Registry = Registry::new();

/// The player's registry (qobuzcache writes, the decoder reads).
pub fn registry() -> &'static Registry {
    &REGISTRY
}

pub fn announce(path: &str, total: i64) {
    REGISTRY.announce(path, total)
}
pub fn progress(path: &str, done: i64) {
    REGISTRY.progress(path, done)
}
pub fn finish(path: &str, ok: bool) {
    REGISTRY.finish(path, ok)
}
pub fn is_growing(path: &str) -> bool {
    REGISTRY.is_growing(path)
}
pub fn prefix_is_growing(prefix: &str) -> bool {
    REGISTRY.prefix_is_growing(prefix)
}
pub fn set_reader_abort(cb: Option<fn() -> bool>) {
    REGISTRY.set_reader_abort(cb)
}

// ---------------------------------------------------------------------------
// the reader
// ---------------------------------------------------------------------------

/// A file opened for reading that waits at its end while it is still being
/// written.
pub struct GrowFile<'r> {
    reg: &'r Registry,
    f: File,
    path: String,
    pos: i64,
    // Set whenever a read had to wait for data not yet downloaded: the reader
    // has caught up with the download edge. From outside, a read that waits and
    // returns full looks like an ordinary slow read.
    starved: bool,
}

impl GrowFile<'static> {
    /// Opens with the player's registry. `None` if the file cannot be opened.
    pub fn open(path: &str) -> Option<Self> {
        GrowFile::open_in(&REGISTRY, path)
    }
}

impl<'r> GrowFile<'r> {
    pub fn open_in(reg: &'r Registry, path: &str) -> Option<Self> {
        let f = File::open(path).ok()?;
        Some(GrowFile { reg, f, path: path.to_owned(), pos: 0, starved: false })
    }

    /// Reads up to `out.len()` bytes, waiting for them while the file grows.
    /// Short (or 0) only when the file has really ended, the download died or
    /// a command came in.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let mut got = read_full(&mut self.f, out);
        self.pos += got as i64;
        if got == out.len() {
            return got;
        }

        // Either the file ends here or the data has not arrived yet; only the
        // writer knows which. Reaching here on a growing file means the reader
        // caught up with the download edge, which playback has to learn
        // (take_starved) to rebuild a buffer instead of trickling.
        if self.reg.is_growing(&self.path) {
            self.starved = true;
        }
        while got < out.len() {
            // A pending command ends the read with whatever is in hand: the check
            // in wait_for breaks one wait, and this loop would otherwise go on a
            // byte at a time for as long as a download trickles.
            if self.reg.should_abort() {
                break;
            }
            let need = self.pos + (out.len() - got) as i64;
            match self.reg.wait_for(&self.path, need, WAIT_TIMEOUT_MS) {
                Some(avail) if avail <= self.pos => break, // it did not grow
                // Still growing and more arrived -- or nobody writes it any
                // more, in which case what is on disk is final and gets read
                // once more. The C code stopped here, which loses the tail
                // when the download finishes while the reader waits (the last
                // progress and the finish within one wait slice): the track
                // ended early.
                _ => {}
            }
            if self.f.seek(SeekFrom::Start(self.pos as u64)).is_err() {
                break;
            }
            let more = read_full(&mut self.f, &mut out[got..]);
            if more == 0 {
                break;
            }
            got += more;
            self.pos += more as i64;
        }
        got
    }

    /// Seeks from the start, or from the current position with `relative`.
    /// Waits briefly if the destination has not arrived; false when it cannot
    /// be reached.
    pub fn seek(&mut self, offset: i64, relative: bool) -> bool {
        // The starvation flag belonged to the previous position.
        self.starved = false;

        let target = if relative { self.pos + offset } else { offset };
        if target < 0 {
            return false;
        }
        // Past the downloaded part: a fragment on its way is worth a short
        // wait, half a track missing is not.
        if self.reg.is_growing(&self.path) {
            if let Some(avail) = self.reg.wait_for(&self.path, target, SEEK_WAIT_MS) {
                if avail < target {
                    return false;
                }
            }
        }
        if self.f.seek(SeekFrom::Start(target as u64)).is_err() {
            return false;
        }
        self.pos = target;
        true
    }

    pub fn tell(&self) -> i64 {
        self.pos
    }

    /// True once -- reading clears it -- if since the last call a read had to
    /// wait for a piece not yet downloaded.
    pub fn take_starved(&mut self) -> bool {
        std::mem::take(&mut self.starved)
    }

    /// See [`Registry::span`].
    pub fn span(&self) -> Option<(i64, i64)> {
        self.reg.span(&self.path)
    }
}

/// `fread` semantics: as many bytes as there are, up to `out.len()`.
fn read_full(f: &mut File, out: &mut [u8]) -> usize {
    let mut got = 0;
    while got < out.len() {
        match f.read(&mut out[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    got
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;
    use std::thread;

    fn temp(name: &str) -> String {
        let p = std::env::temp_dir().join(format!("sonix-growfile-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn plain_file_reads_like_fread() {
        let reg = Registry::new();
        let p = temp("plain");
        std::fs::write(&p, b"0123456789").unwrap();
        let mut g = GrowFile::open_in(&reg, &p).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(g.read(&mut buf), 4);
        assert!(g.seek(2, true));
        assert_eq!(g.tell(), 6);
        assert_eq!(g.read(&mut buf), 4);
        assert_eq!(&buf, b"6789");
        assert_eq!(g.read(&mut buf), 0);
        assert!(!g.take_starved());
        assert!(g.span().is_none());
        assert!(!g.seek(-1, false));
        assert!(GrowFile::open_in(&reg, &temp("missing")).is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn reader_waits_for_the_writer() {
        let reg = Arc::new(Registry::new());
        let p = temp("grow");
        let mut w = File::create(&p).unwrap();
        w.write_all(b"abcd").unwrap();
        reg.announce(&p, 12);
        reg.progress(&p, 4);
        assert!(reg.is_growing(&p));
        assert!(reg.prefix_is_growing(&p[..p.len() - 2]));
        assert!(!reg.prefix_is_growing(""));

        let (r2, p2) = (reg.clone(), p.clone());
        let writer = thread::spawn(move || {
            for chunk in [b"efgh", b"ijkl"] {
                thread::sleep(Duration::from_millis(50));
                w.write_all(chunk).unwrap();
                w.flush().unwrap();
                let done = w.metadata().unwrap().len() as i64;
                r2.progress(&p2, done);
            }
            r2.finish(&p2, true);
        });

        let mut g = GrowFile::open_in(&reg, &p).unwrap();
        assert_eq!(g.span(), Some((4, 12)));
        let mut buf = [0u8; 12];
        assert_eq!(g.read(&mut buf), 12);
        assert_eq!(&buf, b"abcdefghijkl");
        assert!(g.take_starved());
        assert!(!g.take_starved());
        writer.join().unwrap();
        assert!(!reg.is_growing(&p));
        assert_eq!(g.read(&mut buf), 0);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn seek_past_the_edge_gives_up_quickly() {
        let reg = Registry::new();
        let p = temp("seek");
        std::fs::write(&p, b"abcd").unwrap();
        reg.announce(&p, 1000);
        reg.progress(&p, 4);
        let mut g = GrowFile::open_in(&reg, &p).unwrap();
        let t = std::time::Instant::now();
        assert!(!g.seek(500, false));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(g.seek(3, false));
        reg.finish(&p, false);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn abort_ends_the_wait() {
        static ABORT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let reg = Registry::new();
        let p = temp("abort");
        std::fs::write(&p, b"ab").unwrap();
        reg.announce(&p, 0);
        reg.progress(&p, 2);
        reg.set_reader_abort(Some(|| ABORT.load(std::sync::atomic::Ordering::Relaxed)));
        ABORT.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut g = GrowFile::open_in(&reg, &p).unwrap();
        let mut buf = [0u8; 8];
        let t = std::time::Instant::now();
        assert_eq!(g.read(&mut buf), 2);
        assert!(t.elapsed() < Duration::from_secs(2));
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn slots_run_out() {
        let reg = Registry::new();
        for i in 0..MAX {
            reg.announce(&format!("/x/{i}"), 0);
        }
        reg.announce("/x/extra", 0);
        assert!(!reg.is_growing("/x/extra"));
        reg.finish("/x/0", true);
        reg.announce("/x/extra", 0);
        assert!(reg.is_growing("/x/extra"));
    }
}
