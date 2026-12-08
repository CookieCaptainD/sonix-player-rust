//! `src/system/streaming`: podcasts, Qobuz, Tidal and the radio.

pub mod accountsync;
pub mod cachecore;
pub mod onair;
pub mod opml;
pub mod podcast;
pub mod podcastauto;
pub mod podcastcache;
pub mod podcastdl;
pub mod podcastrss;
pub mod podcaststate;
pub mod podcastsubs;
pub mod qobuz;
pub mod qobuzcache;
pub mod qobuzsync;
pub mod radio;
#[cfg(unix)]
pub mod radioflac;
pub mod streamkeys;
pub mod streamturn;
pub mod tidal;
pub mod tidalcache;
pub mod tidalsync;
