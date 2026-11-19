//! `src/system/streaming/radio.c`: internet radio over radio-browser.info.
//! Three separate things, as in C: the directory (`directory`), the store of
//! starred and recent stations plus radio.txt and the list to step along
//! (`store`), and the transport that plays a station (`transport`, Linux).

// The transport that uses some of these is Linux only.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub mod directory;
pub mod store;
#[cfg(target_os = "linux")]
pub mod transport;

pub use directory::{init, job_serial, job_state, last_raw_count, request_search, request_stations, request_terms, stations, terms};
pub use store::{
    can_step, custom_can_step, custom_count, custom_current_index, custom_file_present, custom_get, custom_heading,
    custom_reload, custom_step, fav_add, fav_contains, fav_count, fav_get, fav_remove, list_position, recent_count,
    recent_get, set_list, step,
};
pub use transport::{clear, current_station, get_now, is_active, is_connecting, is_playing, now_serial, play, resume, stop};

pub const NAME_MAX: usize = 128;
pub const URL_MAX: usize = 512;
/// Stations per request: lists are paged, not capped.
pub const PAGE_SIZE: usize = 100;
pub const RECENT_MAX: usize = 10;
pub const CUSTOM_MAX: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Station {
    pub uuid: String,
    pub name: String,
    /// url_resolved when the directory had one.
    pub url: String,
    pub favicon: String,
    pub country: String,
    pub tags: String,
    pub codec: String,
    /// kbps, 0 unknown.
    pub bitrate: i32,
}

/// A "browse by" entry: language, country or genre.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Term {
    /// What the API wants back.
    pub name: String,
    /// With a capital letter (and the everyday name of a country).
    pub label: String,
    pub stationcount: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browse {
    Languages,
    Countries,
    Genres,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Idle,
    Busy,
    Ok,
    Failed,
}

/// What the player shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Now {
    /// A station is loaded (connecting, playing or retrying).
    pub active: bool,
    /// ...and no audio has come out of it yet.
    pub connecting: bool,
    pub playing: bool,
    pub station: String,
    pub title: String,
    pub cover_path: String,
    pub error: String,
    pub bitrate: i32,
    pub sample_rate: i32,
    pub channels: i32,
    /// What is coming down the wire: "MP3", "AAC", "FLAC".
    pub codec: String,
    /// A lossless station's depth, 0 for a lossy one.
    pub bits: i32,
}

fn onair_clean(text: &str) -> String {
    super::onair::clean(text, 256)
}

/// Why a station cannot be played here, or None.
pub fn station_problem(station: &Station) -> Option<String> {
    use crate::core::lang::tr;
    let lower = station.url.to_ascii_lowercase();
    if station.url.is_empty() {
        return Some(tr("radio_no_address"));
    }
    if lower.starts_with("https://") {
        return (!tls_available()).then(|| tr("radio_https_unsupported"));
    }
    (!lower.starts_with("http://")).then(|| tr("radio_bad_address"))
}

#[cfg(unix)]
fn tls_available() -> bool {
    crate::net::tls::available()
}

#[cfg(not(unix))]
fn tls_available() -> bool {
    false
}

pub fn store_open(sd_root: &str) -> bool {
    store::open(sd_root)
}

pub fn store_close() {
    store::close();
}

pub fn store_reopen_if_replaced() {
    store::reopen_if_replaced();
}

/// Off Linux there is no sound path: nothing plays, nothing is loaded.
#[cfg(not(target_os = "linux"))]
pub mod transport {
    use super::{Now, Station};

    pub fn play(_: &Station) -> bool {
        false
    }
    pub fn stop() {}
    pub fn resume() -> bool {
        false
    }
    pub fn clear() {}
    pub fn is_playing() -> bool {
        false
    }
    pub fn is_connecting() -> bool {
        false
    }
    pub fn is_active() -> bool {
        false
    }
    pub fn get_now() -> Now {
        Now::default()
    }
    pub fn now_serial() -> u32 {
        0
    }
    pub fn current_station() -> Option<Station> {
        None
    }
}
