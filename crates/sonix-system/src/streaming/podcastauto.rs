//! Automatic podcast downloads for opted-in shows (one sweep at a time).

use super::{podcast, podcastdl, podcaststate, podcastsubs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

const SWEEP_LIMIT: usize = 5;
const FETCH_LIMIT: usize = 10;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// Trigger a background sweep after Wi-Fi connects.
pub fn on_wifi_connect() {
    if RUNNING.swap(true, Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("podcast auto".into())
        .stack_size(256 * 1024)
        .spawn(|| {
            sweep();
            RUNNING.store(false, Relaxed);
        });
    if spawned.is_err() {
        RUNNING.store(false, Relaxed);
    }
}

fn sweep() {
    if crate::net::wifitransfer::running() {
        return;
    }
    let feeds = podcastsubs::auto_download_feeds();
    if feeds.is_empty() {
        return;
    }
    let mut downloaded = 0usize;
    for feed in feeds {
        if downloaded >= SWEEP_LIMIT {
            break;
        }
        if crate::net::wifitransfer::running() {
            break;
        }
        let Some(episodes) = podcast::episodes(feed.id, FETCH_LIMIT) else { continue };
        for ep in episodes {
            if downloaded >= SWEEP_LIMIT {
                break;
            }
            if crate::net::wifitransfer::running() {
                return;
            }
            if ep.enclosure.is_empty() || podcastdl::exists(&ep, &feed.title) {
                continue;
            }
            if let Some(st) = podcaststate::get_episode(ep.id) {
                if st.played {
                    continue;
                }
            }
            // wait for any running manual/auto download
            while podcastdl::busy() {
                if crate::net::wifitransfer::running() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            if podcastdl::start(&ep, &feed.title, &feed.author, &feed.image) {
                // wait for completion before starting next
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    let (state, _, _) = podcastdl::state();
                    match state {
                        podcastdl::State::Running => continue,
                        podcastdl::State::Done => {
                            podcastdl::acknowledge();
                            downloaded += 1;
                            break;
                        }
                        _ => {
                            podcastdl::acknowledge();
                            break;
                        }
                    }
                }
            }
        }
    }
}
