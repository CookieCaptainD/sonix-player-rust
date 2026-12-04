//! One file from the proxy onto the card: into a hidden ".<name>.part"
//! beside its final place, resumed with a Range request after a dropped link
//! or a cancelled sync, checked for size and SHA-256, then renamed into
//! place in one step: the library never sees half a file.

use super::transport::{NetError, Transport};
use crate::core::sha256::Sha256;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DlError {
    /// Cancelled, battery or full card: the part stays for next time.
    Stopped,
    /// No network: the part stays.
    Network,
    /// The proxy refused (status) – skip this file this run.
    Status(i32),
    /// The bytes are not what was promised: the part is gone.
    Corrupt(String),
    Io(String),
}

pub struct Target<'a> {
    /// "/v1/items/<id>/files/<n>"
    pub url_path: &'a str,
    pub final_path: &'a Path,
    pub size: Option<u64>,
    pub sha256: Option<&'a str>,
    /// Hash while writing (costs CPU on the R1).
    pub verify_hash: bool,
}

/// "<dir>/.<name>.part"
pub fn part_path(final_path: &Path) -> PathBuf {
    let name = final_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    final_path.with_file_name(format!(".{name}.part"))
}

fn etag_path(part: &Path) -> PathBuf {
    let mut s = part.as_os_str().to_owned();
    s.push(".etag");
    PathBuf::from(s)
}

/// Whether the file at `path` has the SHA-256 `want` (hex).
pub fn same_hash(path: &Path, want: &str) -> bool {
    let mut h = Sha256::new();
    hash_file(path, &mut h).is_ok() && h.finalize_hex().eq_ignore_ascii_case(want)
}

fn hash_file(path: &Path, h: &mut Sha256) -> std::io::Result<()> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        h.update(&buf[..n]);
    }
}

fn io(e: std::io::Error) -> DlError {
    DlError::Io(e.to_string())
}

fn discard(part: &Path) {
    let _ = std::fs::remove_file(part);
    let _ = std::fs::remove_file(etag_path(part));
}

/// Fetches `t` to its final path; `go` is asked between pieces (false
/// stops: cancel, battery). Returns the bytes transferred this time.
pub fn fetch(tr: &dyn Transport, t: &Target, go: &dyn Fn() -> bool) -> Result<u64, DlError> {
    let part = part_path(t.final_path);
    if let Some(dir) = part.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let mut attempts = 0;
    loop {
        attempts += 1;
        let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if t.size.is_some_and(|s| have > s) {
            discard(&part);
            have = 0;
        }
        let etag = std::fs::read_to_string(etag_path(&part)).ok().filter(|e| !e.is_empty());
        // The item's hash, else the one the proxy sends with the file.
        let mut want_sha = t.sha256.map(str::to_ascii_lowercase);
        let mut moved = 0u64;

        let result = if t.size.is_some_and(|s| have == s && s > 0) {
            None // complete from an earlier run: straight to the checks
        } else {
            let mut file: Option<File> = None;
            let mut write_err: Option<std::io::Error> = None;
            let mut resumed = false;
            let r = tr.download(t.url_path, have, etag.as_deref(), &mut |head, chunk| {
                if !go() {
                    return false;
                }
                if file.is_none() {
                    // The status decides: 206 appends, 200 starts over.
                    resumed = have > 0 && head.status == 206;
                    // The part's ETag now, not at the end: a link that drops
                    // midway must still resume with If-Range next time.
                    match &head.etag {
                        Some(e) => {
                            let _ = std::fs::write(etag_path(&part), e);
                        }
                        None if !resumed => {
                            let _ = std::fs::remove_file(etag_path(&part));
                        }
                        None => {}
                    }
                    let f = if resumed { OpenOptions::new().append(true).open(&part) } else { File::create(&part) };
                    match f {
                        Ok(f) => file = Some(f),
                        Err(e) => {
                            write_err = Some(e);
                            return false;
                        }
                    }
                }
                if let Err(e) = file.as_mut().unwrap().write_all(chunk) {
                    write_err = Some(e);
                    return false;
                }
                moved += chunk.len() as u64;
                true
            });
            if let Some(f) = file.as_mut() {
                let _ = f.flush();
                let _ = f.sync_data();
            }
            if let Some(e) = write_err {
                return Err(io(e));
            }
            Some((r, resumed))
        };

        if let Some((r, resumed)) = result {
            let head = match r {
                Ok(h) => h,
                Err(NetError::Stopped) => return Err(DlError::Stopped),
                Err(NetError::Network) | Err(NetError::Truncated) => return Err(DlError::Network),
            };
            let resumed = resumed || (head.status == 206 && have > 0);
            if let Some(e) = &head.etag {
                let _ = std::fs::write(etag_path(&part), e);
            }
            if want_sha.is_none() {
                want_sha = head.sha256.clone().filter(|s| s.len() == 64);
            }
            match head.status {
                206 if have == 0 => {
                    // Partial content for a fresh file: cannot be trusted.
                    discard(&part);
                    return Err(DlError::Corrupt("unexpected 206".into()));
                }
                200 | 206 => {}
                416 if attempts == 1 => {
                    // The part is longer than the file now is: start over.
                    discard(&part);
                    continue;
                }
                s => return Err(DlError::Status(s)),
            }
            if !resumed && moved == 0 && have > 0 {
                // Nothing written over the old part: start over once.
                discard(&part);
                if attempts == 1 {
                    continue;
                }
                return Err(DlError::Corrupt("empty response".into()));
            }
            if !resumed && moved == 0 {
                File::create(&part).map_err(io)?; // an empty file
            }
        }

        // The checks, over the whole part file.
        let len = std::fs::metadata(&part).map(|m| m.len()).map_err(io)?;
        if let Some(s) = t.size {
            if len != s {
                discard(&part);
                return Err(DlError::Corrupt(format!("size {len}, expected {s}")));
            }
        }
        if let Some(want) = want_sha.filter(|_| t.verify_hash) {
            let mut h = Sha256::new();
            hash_file(&part, &mut h).map_err(io)?;
            if !h.finalize_hex().eq_ignore_ascii_case(&want) {
                discard(&part);
                return Err(DlError::Corrupt("sha256 mismatch".into()));
            }
        }
        std::fs::rename(&part, t.final_path).map_err(io)?;
        let _ = std::fs::remove_file(etag_path(&part));
        return Ok(moved);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sync::transport::{DlHead, Reply};
    use std::cell::{Cell, RefCell};

    /// Serves one file; can drop the link after `cut` bytes once.
    pub struct FileServer {
        pub data: Vec<u8>,
        pub cut: Cell<Option<usize>>,
        pub ranges_seen: RefCell<Vec<u64>>,
        pub if_range_seen: RefCell<Vec<Option<String>>>,
        pub honour_range: bool,
    }

    impl Transport for FileServer {
        fn get(&self, _: &str, _: &str) -> Result<Reply, NetError> {
            Err(NetError::Network)
        }
        fn post(&self, _: &str, _: &str) -> Result<Reply, NetError> {
            Err(NetError::Network)
        }
        fn download(&self, _: &str, from: u64, if_range: Option<&str>, sink: &mut dyn FnMut(&DlHead, &[u8]) -> bool) -> Result<DlHead, NetError> {
            self.ranges_seen.borrow_mut().push(from);
            self.if_range_seen.borrow_mut().push(if_range.map(str::to_string));
            let (status, start) = if from > 0 && self.honour_range { (206, from as usize) } else { (200, 0) };
            if start > self.data.len() {
                return Ok(DlHead { status: 416, ..Default::default() });
            }
            let body = &self.data[start..];
            let head = DlHead { status, content_length: Some(body.len() as u64), total: Some(self.data.len() as u64), etag: Some("\"e\"".into()), sha256: None };
            let end = self.cut.take().map_or(body.len(), |c| c.min(body.len()));
            for piece in body[..end].chunks(7) {
                if !sink(&head, piece) {
                    return Err(NetError::Stopped);
                }
            }
            if end < body.len() {
                return Err(NetError::Truncated);
            }
            Ok(head)
        }
    }

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sonix-sync-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha_hex(d: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(d);
        h.finalize_hex()
    }

    #[test]
    fn resumes_after_a_drop_and_renames_atomically() {
        let dir = tmpdir("dl-resume");
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let srv = FileServer { data: data.clone(), cut: Cell::new(Some(300)), ranges_seen: RefCell::new(vec![]), if_range_seen: RefCell::new(vec![]), honour_range: true };
        let fin = dir.join("song.flac");
        let sha = sha_hex(&data);
        let t = Target { url_path: "/f", final_path: &fin, size: Some(1000), sha256: Some(&sha), verify_hash: true };
        assert_eq!(fetch(&srv, &t, &|| true), Err(DlError::Network));
        assert!(!fin.exists(), "no half file under the real name");
        assert_eq!(std::fs::metadata(part_path(&fin)).unwrap().len(), 300);
        assert_eq!(fetch(&srv, &t, &|| true), Ok(700));
        assert_eq!(*srv.ranges_seen.borrow(), vec![0, 300]);
        // The ETag was kept although the first try never finished.
        assert_eq!(*srv.if_range_seen.borrow(), vec![None, Some("\"e\"".to_string())]);
        assert_eq!(std::fs::read(&fin).unwrap(), data);
        assert!(!part_path(&fin).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_ignoring_range_starts_over() {
        let dir = tmpdir("dl-norange");
        let data = vec![5u8; 100];
        let srv = FileServer { data: data.clone(), cut: Cell::new(Some(40)), ranges_seen: RefCell::new(vec![]), if_range_seen: RefCell::new(vec![]), honour_range: false };
        let fin = dir.join("a.mp3");
        let t = Target { url_path: "/f", final_path: &fin, size: Some(100), sha256: None, verify_hash: false };
        assert!(fetch(&srv, &t, &|| true).is_err());
        assert_eq!(fetch(&srv, &t, &|| true), Ok(100));
        assert_eq!(std::fs::read(&fin).unwrap(), data);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hash_mismatch_discards_and_cancel_keeps_part() {
        let dir = tmpdir("dl-hash");
        let data = vec![1u8; 50];
        let srv = FileServer { data, cut: Cell::new(None), ranges_seen: RefCell::new(vec![]), if_range_seen: RefCell::new(vec![]), honour_range: true };
        let fin = dir.join("b.mp3");
        let bad = "00".repeat(32);
        let t = Target { url_path: "/f", final_path: &fin, size: Some(50), sha256: Some(&bad), verify_hash: true };
        assert!(matches!(fetch(&srv, &t, &|| true), Err(DlError::Corrupt(_))));
        assert!(!fin.exists() && !part_path(&fin).exists());

        let calls = Cell::new(0);
        let t2 = Target { url_path: "/f", final_path: &fin, size: Some(50), sha256: None, verify_hash: false };
        let stop_after_two = || {
            calls.set(calls.get() + 1);
            calls.get() <= 2
        };
        assert_eq!(fetch(&srv, &t2, &stop_after_two), Err(DlError::Stopped));
        assert_eq!(std::fs::metadata(part_path(&fin)).unwrap().len(), 14);
        assert_eq!(fetch(&srv, &t2, &|| true), Ok(36));
        let _ = std::fs::remove_dir_all(dir);
    }
}
