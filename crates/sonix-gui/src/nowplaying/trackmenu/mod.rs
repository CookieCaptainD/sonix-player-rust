//! The player's overflow menu (trackmenu.c): the queue page, the details page,
//! and the popover that leads to them, to a playlist, to the album and to the
//! music settings.

mod details;
mod queue;

pub use queue::notify_now_playing;

use crate::library::{medialist, playlistpage};
use crate::lv::{self, font, prop, sys::*, Event, Obj, Ui, UiRef, SIZE_CONTENT};
use crate::lv::{OPA_40, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use crate::streaming::{podcastcard, podcastpage, qobuzpage, tidalpage};
use sonix_system::core::lang::tr;
use sonix_system::library::library::{self, Filter, List};
use sonix_system::library::metadata;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::{podcastcache, qobuzcache, tidalcache};

/// Closes the player's sheet, opens `screen`, and makes leaving it come back
/// into the player.
fn open_from_player(screen: Option<Obj>) {
    player::sheet_close(false);
    let Some(s) = screen else { return };
    switcher::switch_screen(s);
    switcher::set_player_return(Some(s));
}

/// The queue without the menu: on a podcast the overflow button is the
/// episodes button, and a podcast's episodes are the queue.
pub fn open_queue() {
    open_from_player(screens::QUEUE.get());
}

fn open_details() {
    details::set_path(""); // the playing track
    open_from_player(screens::DETAILS.get());
}

/// The details of a specific file, from a library list's menu: backing out
/// returns to the list, not the player.
pub fn details_open(path: &str) {
    if path.is_empty() {
        return;
    }
    details::set_path(path);
    if let Some(s) = screens::DETAILS.get() {
        switcher::switch_screen(s);
    }
    switcher::set_player_return(None);
}

/// The playlist picker the library lists open, on the playing file.
fn add_to_playlist() {
    let s = device_state::get();
    if s.current_file.is_empty() {
        return;
    }
    // Podcast episode: add as podcast playlist entry (metadata), not music path.
    if podcastcache::is_episode(&s.current_file) {
        let mut ep = sonix_system::streaming::podcast::Episode::default();
        ep.id = podcastcache::episode_id(&s.current_file);
        ep.feed_id = podcastcache::feed_id(&s.current_file).unwrap_or(0);
        if let Some(st) = sonix_system::streaming::podcaststate::get(&s.current_file) {
            if ep.id <= 0 { ep.id = st.episode_id; }
            if ep.feed_id <= 0 { ep.feed_id = st.feed_id; }
            ep.title = st.title.clone();
            ep.feed_title = st.show.clone();
            ep.image = st.image.clone();
        }
        if ep.title.is_empty() { ep.title = s.metadata.title.clone(); }
        if ep.feed_title.is_empty() { ep.feed_title = s.metadata.album.clone(); }
        let feed_title = ep.feed_title.clone();
        let feed_image = ep.image.clone();
        player::sheet_close(false);
        playlistpage::add_podcast_episode(&ep, &feed_title, "", &feed_image, Some(&s.current_file));
        switcher::set_player_return(playlistpage::screen());
        return;
    }
    player::sheet_close(false);
    playlistpage::add_track(&s.current_file);
    switcher::set_player_return(playlistpage::screen());
}

/// The album title for a streamed track: the library's, or the tag.
fn album_title(file: &str) -> String {
    library::track_album_name(file).filter(|t| !t.is_empty()).unwrap_or_else(|| device_state::get().metadata.album)
}

/// "Show album": the record the playing track came off, or for a podcast its
/// other episodes, or for a streamed track the album on its service.
fn open_album() {
    let s = device_state::get();
    if s.current_file.is_empty() {
        return;
    }
    // By the feed id the sidecar kept: two podcasts can share a name.
    if let Some(feed) = podcastcache::feed_id(&s.current_file) {
        player::sheet_close(false);
        if !podcastpage::open_feed(feed, &s.metadata.album) {
            gui::notify_popup("trackmenu_podcast_failed");
            return;
        }
        switcher::set_player_return(podcastcard::feed_screen());
        return;
    }
    // Not in the local library: reopened on the service it came from.
    if let Some(album) = qobuzcache::album_id(&s.current_file) {
        let title = album_title(&s.current_file);
        player::sheet_close(false);
        if !qobuzpage::open_album(&album, &title) {
            gui::notify_popup("trackmenu_qobuz_album_failed");
            return;
        }
        switcher::set_player_return(qobuzpage::list_screen());
        return;
    }
    if let Some(album) = tidalcache::album_id(&s.current_file) {
        let title = album_title(&s.current_file);
        player::sheet_close(false);
        if !tidalpage::open_album(&album, &title) {
            gui::notify_popup("trackmenu_tidal_album_failed");
            return;
        }
        switcher::set_player_return(tidalpage::list_screen());
        return;
    }
    let Some(album) = library::track_album_value(&s.current_file).filter(|a| !a.is_empty()) else {
        gui::notify_popup("trackmenu_no_album");
        return;
    };
    player::sheet_close(false);
    medialist::open(&album, List::Tracks, Filter::Album, Some(&album));
    // Over a track list the album takes that list's place, and the page
    // brings the list back with the player over it itself.
    if !medialist::step_back_to_player() {
        switcher::set_player_return(screens::MEDIALIST_TRACKS.get());
    }
}

/// The menu under `anchor`. On a podcast "Show album" says "Show podcast":
/// an episode has no album.
pub fn open(anchor: Obj) {
    let s = device_state::get();
    let podcast = !s.current_file.is_empty() && podcastcache::is_episode(&s.current_file);
    let items = [
        Item::new("trackmenu_queue", open_queue),
        Item::new("add_to_playlist", add_to_playlist),
        Item::new(if podcast { "trackmenu_show_podcast" } else { "show_album" }, open_album),
        Item::new("details", open_details),
        Item::new("settings", || open_from_player(screens::MUSICSETTINGS.get())),
    ];
    popover::show(anchor, &items);
}

pub fn init(cfg: &GuiConfig) {
    queue::build(cfg);
    details::build(cfg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn builds_and_loads_empty() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            init(&cfg);
            for s in [&screens::QUEUE, &screens::DETAILS] {
                s.obj().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
            crate::lv::timer_handler();
            notify_now_playing();
        });
    }
}
