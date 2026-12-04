//! What the sync needs from the device, behind a trait so the Wi-Fi
//! hand-back, the battery rules and the "never touch what is playing" rule
//! are tested with a fake. The real one is `Device`.

use super::model::Progress;
use super::store::Record;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub music: bool,
    pub audiobooks: bool,
    pub podcasts: bool,
}

impl Changed {
    pub fn any(&self) -> bool {
        self.music || self.audiobooks || self.podcasts
    }
    pub fn merge(&mut self, o: Changed) {
        self.music |= o.music;
        self.audiobooks |= o.audiobooks;
        self.podcasts |= o.podcasts;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// Not now (the book is loaded, or not indexed yet): kept for later.
    Later,
    /// Nothing to apply it to (a music track).
    Ignored,
}

pub trait Platform: Send + Sync {
    fn wifi_available(&self) -> bool;
    fn wifi_enabled(&self) -> bool;
    /// Never remembered as the user's choice.
    fn set_wifi(&self, on: bool);
    /// Associated and with an address.
    fn wifi_connected(&self) -> bool;
    fn battery_percent(&self) -> Option<i32>;
    fn charging(&self) -> bool;
    /// Wall clock, ms since 1970 (0 when the clock is not set).
    fn now_ms(&self) -> i64;
    fn sleep_ms(&self, ms: u64);
    /// The file the player has loaded (playing or paused).
    fn playing_file(&self) -> Option<String>;
    fn free_bytes(&self, dir: &str) -> Option<u64>;
    /// Takes over a position from the proxy into the player's own store.
    fn apply_progress(&self, rec: &Record, p: &Progress) -> Applied;
    /// The library learns about new and gone files.
    fn rescan(&self, changed: Changed);
}

/// The player itself.
pub struct Device;

#[cfg(unix)]
fn statvfs_free(dir: &str) -> Option<u64> {
    let c = std::ffi::CString::new(dir).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}

#[cfg(not(unix))]
fn statvfs_free(_: &str) -> Option<u64> {
    None
}

/// Whole-book milliseconds -> (file, seconds into it), by the files' lengths.
pub fn file_position(durations: &[Option<i64>], position_ms: i64) -> (usize, f64) {
    let mut left = position_ms.max(0);
    for (i, d) in durations.iter().enumerate() {
        match d {
            Some(d) if left >= *d && i + 1 < durations.len() => left -= d,
            _ => return (i, left as f64 / 1000.0),
        }
    }
    (0, 0.0)
}

/// (file, seconds into it) -> whole-book milliseconds.
pub fn book_position(durations: &[Option<i64>], file: usize, seconds: f64) -> i64 {
    durations.iter().take(file).map(|d| d.unwrap_or(0)).sum::<i64>() + (seconds.max(0.0) * 1000.0) as i64
}

impl Platform for Device {
    fn wifi_available(&self) -> bool {
        crate::net::wifi::available()
    }
    fn wifi_enabled(&self) -> bool {
        crate::net::wifi::enabled()
    }
    fn set_wifi(&self, on: bool) {
        crate::net::wifi::set_enabled_transient(on);
    }
    fn wifi_connected(&self) -> bool {
        let s = crate::net::wifi::status();
        s.state == crate::net::wifi::State::Connected && !s.ip.is_empty()
    }
    #[cfg(target_os = "linux")]
    fn battery_percent(&self) -> Option<i32> {
        crate::device::system::battery::percent_text().trim().parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    fn battery_percent(&self) -> Option<i32> {
        None
    }
    #[cfg(target_os = "linux")]
    fn charging(&self) -> bool {
        crate::device::system::battery::charging() || crate::device::usb::vbus_present()
    }
    #[cfg(not(target_os = "linux"))]
    fn charging(&self) -> bool {
        crate::device::usb::vbus_present()
    }
    fn now_ms(&self) -> i64 {
        if !crate::device::clock::is_set() {
            return 0;
        }
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
    }
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fn playing_file(&self) -> Option<String> {
        if crate::audio::player::status() == crate::audio::player::Status::Stopped {
            return None;
        }
        Some(crate::audio::player::current_file()).filter(|f| !f.is_empty())
    }
    fn free_bytes(&self, dir: &str) -> Option<u64> {
        statvfs_free(dir)
    }
    fn apply_progress(&self, rec: &Record, p: &Progress) -> Applied {
        use super::model::Kind;
        use crate::library::audiobookdb;
        let Some(first) = rec.files.first() else { return Applied::Ignored };
        match rec.kind {
            Kind::Track => Applied::Ignored,
            Kind::Audiobook => {
                let Some(book) = audiobookdb::book_for_file(&first.path) else { return Applied::Later };
                // The book in the player: its own position wins until it is left.
                if crate::playback::audiobook::current_book().is_some_and(|(b, _)| b == book) {
                    return Applied::Later;
                }
                if p.finished {
                    audiobookdb::mark_finished(&book);
                    audiobookdb::save_position(&book, &first.path, 0.0);
                    return Applied::Done;
                }
                let durations: Vec<Option<i64>> = rec.files.iter().map(|f| f.duration_ms).collect();
                let (i, secs) = file_position(&durations, p.position_ms);
                if audiobookdb::is_finished(&book) {
                    audiobookdb::unmark_finished(&book);
                }
                audiobookdb::save_position(&book, &rec.files[i].path, secs);
                Applied::Done
            }
            Kind::PodcastEpisode => {
                if self.playing_file().is_some_and(|f| f == first.path) {
                    return Applied::Later;
                }
                crate::streaming::podcaststate::adopt(&first.path, p.position_ms as f64 / 1000.0, p.finished);
                Applied::Done
            }
        }
    }
    fn rescan(&self, changed: Changed) {
        super::request_rescan(changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_book_positions() {
        let d = [Some(1000), Some(2000), Some(3000)];
        assert_eq!(file_position(&d, 500), (0, 0.5));
        assert_eq!(file_position(&d, 1000), (1, 0.0));
        assert_eq!(file_position(&d, 3500), (2, 0.5));
        assert_eq!(file_position(&d, 99_000), (2, 96.0), "past the end stays in the last file");
        assert_eq!(book_position(&d, 2, 0.5), 3500);
        assert_eq!(file_position(&[None, Some(5)], 4000), (0, 4.0), "unknown length: the first file");
    }
}
