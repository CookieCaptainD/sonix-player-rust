//! The portable half of `src/system/core/utils.c`: integer square roots, file
//! helpers and time formatting. Threads, memory and breadcrumbs live in
//! [`super::thread`], [`super::mem`] and [`super::crumb`].

use std::fs;
use std::io::Read;
use std::path::Path;

/// Exact integer square root (largest r with r*r <= v), digit by digit: no
/// FPU, nothing that can overflow. Called per pixel from drawing loops.
pub fn isqrt32(v: u32) -> u32 {
    let (mut rest, mut root, mut bit) = (v, 0u32, 1u32 << 30);
    while bit > rest {
        bit >>= 2;
    }
    while bit != 0 {
        if rest >= root + bit {
            rest -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root
}

/// The 64-bit one, twice the rounds: for sums of squares over a whole track.
pub fn isqrt64(v: u64) -> u64 {
    let (mut rest, mut root, mut bit) = (v, 0u64, 1u64 << 62);
    while bit > rest {
        bit >>= 2;
    }
    while bit != 0 {
        if rest >= root + bit {
            rest -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root
}

/// `strtoll(s, &end, 10)`, accepted only when at least one digit was read:
/// leading whitespace and a sign allowed, the rest ignored, saturating on
/// overflow.
pub fn strtoll(s: &str) -> Option<i64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    Some(match digits[..n].parse::<i64>() {
        Ok(v) if neg => -v,
        Ok(v) => v,
        Err(_) if neg => i64::MIN,
        Err(_) => i64::MAX,
    })
}

/// `strtod`, accepted only when it consumed something: the longest prefix
/// (after leading whitespace) that parses as a decimal number.
pub fn strtod(s: &str) -> Option<f64> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let n = s.bytes().take_while(|c| c.is_ascii_digit() || b"+-.eE".contains(c)).count();
    (1..=n).rev().find_map(|len| s[..len].parse::<f64>().ok())
}

/// `read_file_content`: the whole file, `None` if it cannot be opened.
pub fn read_file_content(path: impl AsRef<Path>) -> Option<Vec<u8>> {
    fs::read(path).ok()
}

/// Whether the first 63 bytes of a file, up to the first line break, equal
/// `expected`. For sysfs values, which end in a newline nobody expects.
pub fn file_matches(path: impl AsRef<Path>, expected: &str) -> bool {
    let Ok(f) = fs::File::open(path) else { return false };
    let mut buf = Vec::with_capacity(63);
    if f.take(63).read_to_end(&mut buf).is_err() {
        return false;
    }
    let end = buf.iter().position(|&c| c == b'\r' || c == b'\n' || c == 0).unwrap_or(buf.len());
    &buf[..end] == expected.as_bytes()
}

/// Case-insensitive (ASCII, like strcasecmp in the C locale) suffix check.
pub fn has_extension(name: &str, ext: &str) -> bool {
    let (n, e) = (name.as_bytes(), ext.as_bytes());
    n.len() >= e.len() && n[n.len() - e.len()..].eq_ignore_ascii_case(e)
}

/// `pread`: up to `buf.len()` bytes at `off`, without moving the file's
/// position; 0 at the end or on an error.
pub fn pread(f: &fs::File, buf: &mut [u8], off: u64) -> usize {
    #[cfg(unix)]
    let r = std::os::unix::fs::FileExt::read_at(f, buf, off);
    #[cfg(windows)]
    let r = std::os::windows::fs::FileExt::seek_read(f, buf, off);
    r.unwrap_or(0)
}

/// `pread` until `buf` is full; false on a short file or an error.
pub fn pread_exact(f: &fs::File, buf: &mut [u8], off: u64) -> bool {
    let mut done = 0;
    while done < buf.len() {
        match pread(f, &mut buf[done..], off + done as u64) {
            0 => return false,
            n => done += n,
        }
    }
    true
}

/// Size in bytes, `None` on failure (C: -1).
pub fn file_size(path: impl AsRef<Path>) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

/// Which file a path names at one moment: a database opened before its file
/// was deleted goes on answering from the old inode, this is how its owner
/// notices. A new file under the old name counts as changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileIdentity {
    pub exists: bool,
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    pub fn read(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Self::default();
        }
        match fs::metadata(path) {
            #[cfg(unix)]
            Ok(m) => {
                use std::os::unix::fs::MetadataExt;
                Self { exists: true, dev: m.dev(), ino: m.ino() }
            }
            #[cfg(not(unix))]
            Ok(_) => Self { exists: true, dev: 0, ino: 0 }, // host only: existence alone
            Err(_) => Self::default(),
        }
    }

    pub fn changed(&self, path: impl AsRef<Path>) -> bool {
        Self::read(path) != *self
    }
}

/// `formatDoubleSeconds`: `M:SS`, or `H:MM:SS` with hours. Negative and NaN
/// show as 0:00 rather than 1193046:28:15 (the cast of a negative number).
pub fn format_seconds(total_seconds: f64) -> String {
    let t = if total_seconds > 0.0 { total_seconds as u32 } else { 0 }; // `as` saturates like the clamp
    let (h, m, s) = (t / 3600, t % 3600 / 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `formatDoubleProgress`: `current/total`.
pub fn format_progress(current: f64, total: f64) -> String {
    format!("{}/{}", format_seconds(current), format_seconds(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isqrt_is_exact() {
        for v in (0..100_000u32).chain([u32::MAX, u32::MAX - 1, 1 << 30, 65535 * 65535, 65535 * 65535 - 1]) {
            let r = isqrt32(v) as u64;
            assert!(r * r <= v as u64 && (r + 1) * (r + 1) > v as u64, "{v}");
        }
        for v in [0u64, 1, 2, 3, 4, u64::MAX, 1 << 62, (u32::MAX as u64).pow(2), (u32::MAX as u64).pow(2) - 1] {
            let r = isqrt64(v) as u128;
            assert!(r * r <= v as u128 && (r + 1) * (r + 1) > v as u128, "{v}");
        }
    }

    #[test]
    fn extensions() {
        assert!(has_extension("Song.FLAC", ".flac"));
        assert!(has_extension(".wav", ".wav"));
        assert!(!has_extension("wav", ".wav"));
        assert!(!has_extension("a.wave", ".wav"));
    }

    #[test]
    fn time_formats() {
        assert_eq!(format_seconds(0.0), "0:00");
        assert_eq!(format_seconds(59.9), "0:59");
        assert_eq!(format_seconds(61.0), "1:01");
        assert_eq!(format_seconds(3600.0), "1:00:00");
        assert_eq!(format_seconds(-5.0), "0:00");
        assert_eq!(format_seconds(f64::NAN), "0:00");
        assert_eq!(format_progress(65.0, 3725.0), "1:05/1:02:05");
    }

    #[test]
    fn files() {
        let dir = std::env::temp_dir().join(format!("sonix-utils-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("value");
        fs::write(&p, "enabled\n").unwrap();
        assert!(file_matches(&p, "enabled"));
        assert!(!file_matches(&p, "enable"));
        assert_eq!(file_size(&p), Some(8));
        let id = FileIdentity::read(&p);
        assert!(id.exists && !id.changed(&p));
        fs::remove_file(&p).unwrap();
        assert!(id.changed(&p));
        assert!(!file_matches(&p, "enabled"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
