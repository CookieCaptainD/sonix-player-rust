//! The SonixLink page (sonixlink.c): one switch, and the pump that carries
//! the player's state out to the service and the app's commands back in. The
//! service itself lives in sonix_system::remote::sonixlink.

use crate::library::{medialist, playlistpage};
use crate::lv::{self, font, prop, sys::*, Obj, Timer, Ui, UiRef, SIZE_CONTENT};
use crate::nowplaying::{player, trackmenu};
use crate::screens;
use crate::settings::musicsettings;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::ICON_SONIXLINK_PAGE;
use crate::shell::theme::{self, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast, volume_overlay};
use sonix_system::audio::{alsa_controls as alsa, player as audio};
use sonix_system::bluetooth::bluetooth;
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use sonix_system::library::library::{self as library, scan, Filter, Index, List, Order};
use sonix_system::library::playlists;
use sonix_system::net::wifi;
use sonix_system::playback::playlist::{self, Mode};
use sonix_system::playback::device_state;
use sonix_system::remote::sonixlink::{self as link, list, mode, play_how, Command, Kind};

// The pump is not the page's timer: commands arrive while the page is closed,
// and that is when a remote control has to work at all.
const PUMP_MS: u32 = 200;
const PUMP_WAITING_MS: u32 = 1000;
const PUMP_IDLE_MS: u32 = 2000;
const PAGE_POLL_MS: u32 = 500;
// SonixLink goes off by itself once both radios have been off this long, but
// not in the first minute after boot while they are still coming up.
const AUTO_OFF_AFTER_MS: u32 = 3000;
const AUTO_OFF_BOOT_GRACE_MS: u32 = 60000;

const OFF_HELP: &str = "sonixlink_off_note";

/// Where a scan asked for from the app starts, as the Library page uses it.
static SD_ROOT: UiRef<String> = UiRef::new(String::new());

static TOGGLE: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
/// Shown while neither link is up: Wi-Fi and Bluetooth side by side.
static LINKS_ROW: Ui<Option<Obj>> = Ui::new(None);
static PAGE_TIMER: Ui<Option<Timer>> = Ui::new(None);
static PUMP: Ui<Option<Timer>> = Ui::new(None);

/// The favourite answer for one path: asking the database five times a second
/// would take the library lock for nothing.
static FAV_MEMORY: UiRef<Option<(String, bool)>> = UiRef::new(None);
static FAV_SEEN: Ui<u32> = Ui::new(0);
/// (revision, position, count, wanted) the queue window was last sent for.
static QUEUE_SENT: Ui<(u32, i32, i32, i32)> = Ui::new((u32::MAX, -2, -1, -2));
static RADIOS_OFF_SINCE: Ui<u32> = Ui::new(0);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::SONIXLINK.get()
}

fn switch_is_on() -> bool {
    TOGGLE.get().is_some_and(|t| t.has_state(LV_STATE_CHECKED))
}

fn set_switch(on: bool) {
    if let Some(t) = TOGGLE.get() {
        t.set_state(LV_STATE_CHECKED, on);
    }
}

fn wifi_is_connected() -> bool {
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

/// Something the phone can reach the player over: the Wi-Fi network, or
/// Bluetooth for a paired phone.
fn link_available() -> bool {
    wifi_is_connected() || bluetooth::enabled()
}

fn rand_below(n: usize) -> usize {
    if n > 1 {
        unsafe { lv_rand(0, (n - 1) as u32) as usize }
    } else {
        0
    }
}

fn current_index() -> i32 {
    playlist::current_index().map_or(-1, |i| i as i32)
}

// --- the pump: the player's state out, the app's commands in -----------------

fn mode_to_wire(m: Mode) -> i32 {
    match m {
        Mode::RepeatAll => mode::REPEAT_ALL,
        Mode::RepeatOne => mode::REPEAT_ONE,
        Mode::Shuffle => mode::SHUFFLE,
        Mode::ShuffleRepeat => mode::SHUFFLE_REPEAT,
        Mode::StopAfterTrack => mode::STOP_AFTER_TRACK,
        _ => mode::NORMAL,
    }
}

fn wire_to_mode(w: i32) -> Mode {
    match w {
        mode::REPEAT_ALL => Mode::RepeatAll,
        mode::REPEAT_ONE => Mode::RepeatOne,
        mode::SHUFFLE => Mode::Shuffle,
        mode::SHUFFLE_REPEAT => Mode::ShuffleRepeat,
        mode::STOP_AFTER_TRACK => Mode::StopAfterTrack,
        _ => Mode::Normal,
    }
}

fn current_is_favourite(path: &str) -> bool {
    if path.is_empty() {
        FAV_MEMORY.with(|m| *m = None);
        return false;
    }
    if let Some(a) = FAV_MEMORY.with(|m| m.as_ref().filter(|(p, _)| p == path).map(|(_, a)| *a)) {
        return a;
    }
    let a = library::fav_contains(path);
    FAV_MEMORY.with(|m| *m = Some((path.to_string(), a)));
    a
}

/// After a star is set or cleared the remembered answer is wrong.
fn forget_favourite_memory() {
    FAV_MEMORY.with(|m| *m = None);
}

/// The first entry of the window the phone is shown: the stretch it asked for
/// (its queue page pages through that way), else the one around the track
/// playing, kept full at the end of the queue.
fn window_first(wanted: i32, position: i32, count: i32) -> i32 {
    let window = link::QUEUE_WINDOW as i32;
    let mut first = if wanted >= 0 { wanted } else if position > 0 { position - 20 } else { 0 }.max(0);
    if wanted < 0 && first + window > count {
        first = (count - window).max(0);
    }
    first
}

/// Sent only when it moves: two hundred paths five times a second for a page
/// usually not even open would be waste.
fn publish_queue_window() {
    let count = playlist::count() as i32;
    let position = current_index();
    let revision = playlist::revision();
    let mut wanted = link::queue_wanted();
    if wanted >= count {
        wanted = -1;
    }
    let key = (revision, position, count, wanted);
    if QUEUE_SENT.get() == key {
        return;
    }
    QUEUE_SENT.set(key);
    let first = window_first(wanted, position, count);
    let end = (first + link::QUEUE_WINDOW as i32).min(count);
    let paths: Vec<String> = (first..end).map(|i| playlist::path_at(i as usize).unwrap_or_default()).collect();
    link::publish_queue(count, position, first, &paths, revision);
}

fn publish_state() {
    let d = device_state::get();
    let si = audio::stream_info();
    let mut s = link::State {
        play_state: match d.status {
            audio::Status::Playing => 1,
            audio::Status::Paused => 2,
            _ => 0,
        },
        play_mode: mode_to_wire(playlist::mode()),
        volume: alsa::volume_percent(),
        progress_secs: d.progress_current_secs.max(0.0) as u32,
        duration_secs: d.progress_total_secs.max(0.0) as u32,
        title: d.metadata.title.clone(),
        artist: d.metadata.artist.clone(),
        album: d.metadata.album.clone(),
        album_artist: d.metadata.album_artist.clone(),
        path: d.current_file.clone(),
        sample_rate: d.stream_sample_rate.max(0) as u32,
        bits: si.bits as u8,
        bitrate: si.bitrate_kbps * 1000,
        lossless: !si.lossy,
        battery_percent: d.battery_percent.trim().parse().unwrap_or(0),
        charging: d.battery_charging,
        ..Default::default()
    };
    // While a scan runs the app watches the counter climb; at rest it wants
    // how much the library holds.
    s.scanning = scan::running();
    s.scan_count = scan::found().max(0) as u32;
    s.track_count = if s.scanning { 0 } else { library::track_count().max(0) as u32 };
    // A star set anywhere moves the favourites revision; the remembered
    // answer goes with it.
    s.favourites_revision = library::revision(List::Favourites);
    s.playlists_revision = library::revision(List::Playlist);
    if s.favourites_revision != FAV_SEEN.get() {
        FAV_SEEN.set(s.favourites_revision);
        forget_favourite_memory();
    }
    s.favourite = current_is_favourite(&s.path);
    s.queue_position = current_index();
    s.queue_count = playlist::count() as i32;
    s.queue_revision = playlist::revision();
    s.history_revision = library::history_revision();
    let p = medialist::sort_prefs();
    s.sort_desc = p.desc_mask;
    s.sort_added = p.added_mask;
    s.artist_by_album = p.artist_by_album;
    s.favourites_reversed = p.favourites_reversed;
    let (dp, dc) = player::queue_position().unwrap_or((0, 0));
    s.display_position = dp as i32;
    s.display_count = dc as i32;
    // The app wears the player's own accent.
    let a = theme::theme().accent;
    s.accent = format!("#{:02x}{:02x}{:02x}", a.red, a.green, a.blue);
    link::publish(&s);
    publish_queue_window();
}

/// The library kind and filter a SonixLink list names.
fn list_kind(l: i32) -> (List, Filter) {
    match l {
        list::ALBUM => (List::Tracks, Filter::Album),
        list::ARTIST => (List::Tracks, Filter::Artist),
        list::ALBUM_ARTIST => (List::Tracks, Filter::AlbumArtist),
        list::GENRE => (List::Tracks, Filter::Genre),
        list::FAVOURITES => (List::Favourites, Filter::None),
        list::PLAYLIST => (List::Playlist, Filter::None),
        _ => (List::Tracks, Filter::None),
    }
}

/// The list as the player's own list of it is narrowed and ordered now.
fn open_list(l: i32, value: Option<&str>) -> Option<Index> {
    let (kind, filter) = list_kind(l);
    // Albums: every record, each in its running order, as the Albums menu queues.
    let records = l == list::ALBUMS;
    let value = if l == list::FAVOURITES || records { None } else { value };
    if (filter != Filter::None || kind == List::Playlist) && value.is_none() {
        return None;
    }
    let (order, desc) = if records { (Order::Album, false) } else { medialist::list_order(kind, filter) };
    Index::open(kind, filter, value, order, desc)
}

/// The circle-play menu: the list in order, shuffled, or one of its tracks at
/// random after the one playing.
fn play_all(cmd: &Command) {
    let Some(ix) = open_list(cmd.list, Some(cmd.value.as_str()).filter(|v| !v.is_empty())) else { return };
    let count = ix.count();
    if count == 0 {
        return;
    }
    if cmd.arg == play_how::RANDOM_TO_QUEUE {
        let path = ix.window(rand_below(count), 1).into_iter().next().and_then(|r| r.path).unwrap_or_default();
        drop(ix);
        if !path.is_empty() && playlist::insert_next(&path) {
            device_state::queue_changed();
            toast::success("added_to_the_queue");
        }
        return;
    }
    let shuffled = cmd.arg == play_how::SHUFFLE;
    // Mode first, as on the player: shuffle deals its order as the queue loads.
    let shuffle_mode = if musicsettings::endless_shuffle() { Mode::ShuffleRepeat } else { Mode::Shuffle };
    playlist::set_mode(if shuffled { shuffle_mode } else { Mode::Normal });
    playlist::set_album("");
    let start = if shuffled { rand_below(count) } else { 0 };
    if device_state::play_index(ix, start) {
        player::refresh_now_playing();
    }
}

fn removed_toast(n: usize) {
    if n > 0 {
        toast::success(if n == 1 { "medialist_track_removed" } else { "medialist_tracks_removed" });
    }
}

/// What the player's selection mode does with a selection the phone made.
fn apply_selection(cmd: &Command) {
    let paths = &cmd.paths;
    if paths.is_empty() {
        return;
    }
    match cmd.kind {
        Kind::QueueNext => {
            // Each right after the one playing, the first chosen first.
            let queued = paths.iter().filter(|p| playlist::insert_next(p)).count();
            if queued > 0 {
                device_state::queue_changed();
                toast::success(if queued == 1 { "added_to_the_queue" } else { "queue_tracks_added" });
            }
        }
        Kind::FavouritesAdd => {
            playlistpage::add_favourites(paths);
            forget_favourite_memory();
        }
        Kind::FavouritesRemove => {
            let n = library::fav_remove_many(paths);
            forget_favourite_memory();
            removed_toast(n);
        }
        Kind::PlaylistAdd => {
            playlistpage::add_tracks_to(&cmd.value, paths.clone());
        }
        Kind::PlaylistRemove => {
            removed_toast(paths.iter().filter(|p| playlists::remove_track(&cmd.value, p)).count());
        }
        _ => {}
    }
}

fn play_path(cmd: &Command) {
    // Checked first: the app's copy of the index can outlive a rescan.
    let path = cmd.path.as_str();
    if path.is_empty() || !std::path::Path::new(path).exists() {
        println!("sonixlink: the app asks for a track that is not there: {path}");
        return;
    }
    // The queue becomes the list the track was picked from, not the whole
    // library: a track in a playlist of four hundred gives a queue of four
    // hundred.
    match cmd.list {
        list::QUEUE => {
            // Already in the queue: move to it instead of building another.
            if let Some(i) = (0..playlist::count()).find(|&i| playlist::path_at(i).as_deref() == Some(path)) {
                if device_state::play_queue_index(i) {
                    player::refresh_now_playing();
                    return;
                }
            }
        }
        // What the file browser does with a tap: the folder becomes the queue.
        list::FOLDER => {
            player::play_file(path);
            return;
        }
        _ => {}
    }
    let (mut kind, mut filter) = list_kind(cmd.list);
    // An album value carries the name and, after 0x1f, whose it is.
    let value = Some(cmd.value.as_str()).filter(|v| !v.is_empty() && kind != List::Favourites);
    // A filtered list with nothing to filter on would quietly become the whole
    // library, the very thing this avoids.
    if value.is_none() {
        filter = Filter::None;
        if kind == List::Playlist {
            kind = List::Tracks;
        }
    }
    // In the order the player's own list is in now, which the app shows too.
    let (order, desc) = medialist::list_order(kind, filter);
    let mut started = false;
    if let Some(ix) = Index::open(kind, filter, value, order, desc) {
        if let Some(at) = ix.find_path(path) {
            started = device_state::play_index(ix, at);
        }
    }
    if !started {
        device_state::play_file(path);
    }
    player::refresh_now_playing();
}

fn favourite(cmd: &Command) {
    if cmd.path.is_empty() {
        return;
    }
    let starred = library::fav_contains(&cmd.path);
    let want = if cmd.arg < 0 { !starred } else { cmd.arg != 0 };
    if want == starred {
        return;
    }
    // Name and artist are stored at star time so the list draws without a
    // join; for the track playing they are in hand.
    let d = device_state::get();
    let (name, artist) = if d.current_file == cmd.path { (d.metadata.title.clone(), d.metadata.artist.clone()) } else { Default::default() };
    library::fav_toggle(&cmd.path, &name, &artist);
    forget_favourite_memory();
    player::refresh_now_playing();
}

fn apply_command(cmd: Command) {
    let playing = || audio::status() == audio::Status::Playing;
    match cmd.kind {
        Kind::Play => {
            if !playing() {
                player::key_play_pause();
            }
        }
        Kind::Pause => {
            if playing() {
                player::key_play_pause();
            }
        }
        Kind::Toggle => player::key_play_pause(),
        Kind::Stop => {
            device_state::stop();
            player::refresh_now_playing();
        }
        Kind::Next => player::key_next(),
        Kind::Prev => player::key_prev(),
        Kind::Seek => device_state::seek(f64::from(cmd.arg)),
        Kind::Volume => {
            alsa::set_volume_percent(cmd.arg);
            volume_overlay::show(alsa::volume_percent());
        }
        Kind::Mode => {
            playlist::set_mode(wire_to_mode(cmd.arg));
            player::refresh_now_playing();
        }
        Kind::PlayPath => play_path(&cmd),
        Kind::Scan => {
            let root = SD_ROOT.with(|r| r.clone());
            if scan::running() {
                println!("sonixlink: scan already running");
            } else if root.is_empty() {
                println!("sonixlink: cannot scan, no card");
            } else if !scan::scan_start(&root) {
                println!("sonixlink: scan refused by scan_start({root})");
            } else {
                println!("sonixlink: scan started on {root}");
            }
        }
        Kind::Favourite => favourite(&cmd),
        Kind::QueueIndex => {
            if cmd.arg >= 0 && device_state::play_queue_index(cmd.arg as usize) {
                player::refresh_now_playing();
            }
        }
        Kind::PlayAll => play_all(&cmd),
        Kind::QueueNext | Kind::FavouritesAdd | Kind::FavouritesRemove | Kind::PlaylistAdd | Kind::PlaylistRemove => apply_selection(&cmd),
        Kind::QueueRemove | Kind::QueueMove | Kind::HistoryPlay | Kind::HistoryInsert => apply_queue_edit(&cmd),
        _ => {}
    }
}

/// A command worked out against a queue that has changed since is dropped
/// rather than applied to the wrong entries.
fn queue_still_as_seen(cmd: &Command) -> bool {
    let now = playlist::revision();
    if cmd.has_revision && cmd.revision != now {
        println!("sonixlink: queue command for an older queue ({}, now {now}); dropped", cmd.revision);
        return false;
    }
    true
}

/// A history entry's file, if still there; says so when not, as the
/// player's page does.
fn history_file(id: i64) -> Option<String> {
    let path = library::history_entry(id).map(|(p, _)| p).filter(|p| std::path::Path::new(p).exists());
    if path.is_none() {
        toast::error("history_track_gone");
    }
    path
}

/// Distinct, ascending queue indices after `current` and inside the queue.
fn removable_indices(paths: &[String], current: i32, count: i32) -> Vec<usize> {
    let mut v: Vec<usize> = paths.iter().filter_map(|p| p.trim().parse::<i32>().ok()).filter(|&i| i > current && i < count).map(|i| i as usize).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The phone's queue page, doing what the player's does: only what comes
/// after the track playing can be taken out, moved or put in.
fn apply_queue_edit(cmd: &Command) {
    let count = playlist::count() as i32;
    let current = current_index();
    let revision = playlist::revision();
    match cmd.kind {
        Kind::QueueRemove => {
            if !queue_still_as_seen(cmd) {
                return;
            }
            let ix = removable_indices(&cmd.paths, current, count);
            if ix.is_empty() || !playlist::remove(&ix) {
                return;
            }
            device_state::queue_changed();
            toast::success("queue_tracks_removed");
        }
        Kind::QueueMove => {
            let (from, to) = (cmd.arg, cmd.arg2);
            if !queue_still_as_seen(cmd) || from == to || from <= current || to <= current || from >= count || to >= count {
                return;
            }
            playlist::move_entry(from as usize, to as usize);
            if playlist::revision() != revision {
                device_state::queue_changed();
            }
        }
        Kind::HistoryPlay => {
            // Right after the track playing, so what was coming still comes.
            let Some(path) = history_file(cmd.id) else { return };
            let index = if count > 0 { (current + 1).max(0) as usize } else { 0 };
            if !playlist::insert_at(&path, index) {
                return;
            }
            if device_state::play_queue_index(index) {
                player::refresh_now_playing();
            }
        }
        Kind::HistoryInsert => {
            let slot = cmd.arg;
            if !queue_still_as_seen(cmd) || slot <= current || slot > count {
                return;
            }
            let Some(path) = history_file(cmd.id) else { return };
            if !playlist::insert_at(&path, slot as usize) {
                return;
            }
            device_state::queue_changed();
        }
        _ => return,
    }
    // The player's own queue page, if up, lays itself out again.
    trackmenu::notify_now_playing();
}

/// Fast enough for a moving progress bar, slow while nothing listens, slower
/// still when off -- which is nearly always.
fn pump_period() -> u32 {
    if !link::enabled() {
        PUMP_IDLE_MS
    } else if link::is_connected() {
        PUMP_MS
    } else {
        PUMP_WAITING_MS
    }
}

fn pump_pace() {
    if let Some(t) = PUMP.get() {
        t.set_period(pump_period());
    }
}

/// With both radios switched off nothing could reach the service. The
/// switches count, not the connections (Wi-Fi between networks comes back),
/// and a radio the power code parked for idleness is not switched off.
fn auto_off_check() {
    let radios = wifi::enabled() || bluetooth::enabled() || power::radios_parked();
    let now = unsafe { lv_tick_get() };
    if radios || now < AUTO_OFF_BOOT_GRACE_MS {
        RADIOS_OFF_SINCE.set(0);
        return;
    }
    let since = RADIOS_OFF_SINCE.get();
    if since == 0 {
        RADIOS_OFF_SINCE.set(now);
        return;
    }
    if now.wrapping_sub(since) >= AUTO_OFF_AFTER_MS {
        RADIOS_OFF_SINCE.set(0);
        println!("sonixlink: Wi-Fi and Bluetooth are both off; switching SonixLink off");
        link::set_enabled(false);
        set_switch(false);
    }
}

fn pump(t: Timer) {
    t.set_period(pump_period());
    if !link::enabled() {
        return;
    }
    auto_off_check();
    if !link::enabled() {
        t.set_period(pump_period());
        return;
    }
    while let Some(cmd) = link::take_command() {
        apply_command(cmd);
    }
    publish_state();
}

// --- the page ---------------------------------------------------------------

/// Two states, the way the DAC page reads: the picture says what this is, the
/// line under it whether a phone is there.
fn refresh() {
    let (Some(status), Some(row)) = (STATUS.get(), LINKS_ROW.get()) else { return };
    let toggle = TOGGLE.get();
    if !link_available() {
        status.text(&tr("sonixlink_needs_wifi_or_bluetooth"));
        status.style_text_color(theme::theme().text_primary, 0);
        if let Some(t) = toggle {
            t.add_state(LV_STATE_DISABLED);
        }
        row.hidden(false);
        return;
    }
    status.remove_local_prop(prop::TEXT_COLOR, 0);
    if let Some(t) = toggle {
        t.remove_state(LV_STATE_DISABLED);
    }
    row.hidden(true);
    let key = if !switch_is_on() {
        OFF_HELP
    } else if link::is_connected() {
        "connected"
    } else {
        "sonixlink_waiting"
    };
    status.text(&tr(key));
}

fn page_poll() {
    refresh();
    // Network and Bluetooth both went away under a running service.
    if switch_is_on() && !link_available() {
        set_switch(false);
        link::set_enabled(false);
        pump_pace();
        refresh();
    }
}

fn toggle_changed() {
    let on = switch_is_on();
    if on && !link_available() {
        set_switch(false);
        gui::notify_popup("sonixlink_needs_wifi_or_bluetooth");
        return;
    }
    link::set_enabled(on);
    if on {
        // The app asks for the state the moment it connects: no stale picture.
        publish_state();
    }
    pump_pace();
    refresh();
}

pub fn init(cfg: &GuiConfig) {
    SD_ROOT.with(|r| r.clone_from(&cfg.sd_root_path));
    link::set_card_root(&cfg.sd_root_path);
    let Some(screen) = screen() else { return };
    let c = settingsrow::page(screen, cfg, "sonixlink");
    let (_, toggle) = settingsrow::toggle(c, "sonixlink", |_| toggle_changed());
    TOGGLE.set(Some(toggle));

    let glyph = Obj::image(c);
    glyph.src(&ICON_SONIXLINK_PAGE);
    glyph.style_margin_top(40, 0);

    let status = Obj::label(c);
    status.width(lv::pct(100));
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui22(), 0);
    status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    status.style_pad_hor(4, 0);
    status.style_margin_top(20, 0);
    STATUS.set(Some(status));

    // The notice says what is missing; these lead to where it is fixed. Two
    // halves of one row, since either link will do.
    let row = Obj::new_obj(c);
    row.remove_style_all();
    row.size(lv::pct(100), SIZE_CONTENT);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.style_pad_column(12, 0);
    row.style_margin_top(16, 0);
    row.scrollable(false);
    row.event_bubble(true);
    let (w, _) = settingsrow::add(row, "wi_fi", false, |_| switcher::switch_screen(screens::WIFISETTINGS.obj()));
    let (b, _) = settingsrow::add(row, "bluetooth", false, |_| switcher::switch_screen(screens::BTSETTINGS.obj()));
    for half in [w, b] {
        half.width(1);
        half.flex_grow(1);
    }
    row.hidden(true);
    LINKS_ROW.set(Some(row));

    let t = Timer::new(PAGE_POLL_MS, |_| page_poll());
    t.pause();
    PAGE_TIMER.set(Some(t));

    // Never stops: the bridge between the network thread and playback; the app
    // pressing next while another page is open still has to be served.
    PUMP.set(Some(Timer::new(PUMP_IDLE_MS, pump)));
    pump_pace();

    let sync = || {
        set_switch(link::enabled());
        refresh();
    };
    screen.on(LV_EVENT_SCREEN_LOADED, move |_| {
        sync();
        if let Some(t) = PAGE_TIMER.get() {
            t.resume();
            t.ready();
        }
    });
    // The control centre switched the service with the page open under it.
    screen.on(LV_EVENT_REFRESH, move |_| sync());
    // Leaving the page does not switch the service off; only the redraw stops.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = PAGE_TIMER.get() {
            t.pause();
        }
    });
    refresh();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_window() {
        let w = link::QUEUE_WINDOW as i32;
        assert_eq!(window_first(-1, 0, 1000), 0);
        assert_eq!(window_first(-1, 100, 1000), 80);
        assert_eq!(window_first(-1, 990, 1000), 1000 - w);
        assert_eq!(window_first(-1, 5, 10), 0);
        assert_eq!(window_first(400, 5, 1000), 400);
    }

    #[test]
    fn modes_and_indices() {
        for m in [Mode::Normal, Mode::RepeatAll, Mode::RepeatOne, Mode::Shuffle, Mode::ShuffleRepeat] {
            assert_eq!(wire_to_mode(mode_to_wire(m)), m);
        }
        let p: Vec<String> = ["5", "3", "5", "1", "x", "12"].iter().map(|s| s.to_string()).collect();
        assert_eq!(removable_indices(&p, 2, 10), vec![3, 5]);
    }
}
