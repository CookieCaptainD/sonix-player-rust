//! The row pool (the browser's technique): ROW_POOL row widgets built once
//! and re-pointed at entries as the list scrolls, their artwork, the playing
//! mark and the line under the title.

use super::*;
use crate::lv::{font, Event};
use crate::shell::theme::{STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::library::library::Quality;
use sonix_system::playback::{device_state, playlist};

fn row_slot(p: usize, i: usize) -> usize {
    pc(p).slot_base + i
}

/// What a row shows before its artwork arrives, or instead of it: one glyph
/// per kind of name, which says what the list holds without reading it.
fn glyph_for(p: usize) -> &'static Icon {
    let c = pc(p);
    if c.is_tracks {
        return &ICON_MUSIC2;
    }
    match c.kind {
        List::Artists => &ICON_ARTIST,
        List::AlbumArtists => &ICON_ARTIST_ALBUM,
        List::Genres | List::Years => &ICON_GENRE,
        List::Albums => &ICON_ALBUM,
        _ => &ICON_FOLDER,
    }
}

fn row_show_glyph(p: usize, w: RowW) {
    w.icon.src(glyph_for(p));
    w.icon.add_style(&STYLE_ICON, 0);
    w.icon.style_image_recolor_opa(lv::OPA_COVER, 0);
}

/// The plain name lists -- Artists, Album artists, Genres -- carry no icon:
/// the same glyph on every row distinguishes nothing, and without it the name
/// gets the full width. Albums keeps its icon, which becomes the cover art,
/// and so do tracks -- unless they carry their numbers under the album head.
pub(super) fn panel_shows_icons(p: usize) -> bool {
    let c = pc(p);
    if c.is_tracks {
        return pd(p, |d| d.track_no.is_none());
    }
    !matches!(c.kind, List::Artists | List::AlbumArtists | List::Genres | List::Years)
}

/// Album art must not be tinted, so the recolour the glyphs rely on is off
/// for as long as a picture is on the row.
fn row_show_cover(p: usize, i: usize, w: RowW) {
    let dsc = pd(p, |d| d.thumbs[i].as_ref().map(|t| t.image().raw().cast()));
    if let Some(dsc) = dsc {
        w.icon.src_raw(dsc);
        w.icon.style_image_recolor_opa(lv::OPA_TRANSP, 0);
    }
}

pub(super) fn row_drop_thumb(p: usize, i: usize) {
    coverloader::release(row_slot(p, i));
    if pd(p, |d| d.thumbs.get(i).is_some_and(|t| t.is_some())) {
        // Stop pointing at the pixels before they go.
        if let Some(w) = roww(p, i) {
            row_show_glyph(p, w);
        }
        pd(p, |d| d.thumbs[i] = None);
    }
    set_rs(p, i, |r| {
        r.thumb_requested = false;
        r.thumb_settled = false;
    });
    pd(p, |d| {
        if let Some(t) = d.thumb_path.get_mut(i) {
            t.clear();
        }
    });
}

// ---------------------------------------------------------------------------
// The now-playing mark
//
// A rounded accent bar down the left edge of whichever row the playing track
// is on -- and, on the name lists, of the album/artist/genre that track
// belongs to, so walking into Albums shows which record is on.
//
// What is playing is cached here rather than asked per row: binding a row
// happens on every scroll step, and this turns that into a few string
// compares instead of a database query per row.
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(super) struct NowPlaying {
    pub(super) path: String,
    pub(super) album: String,
    /// The playing track's record as an Albums row names it -- the name and
    /// the key that tells same-named albums apart -- or empty when the file
    /// is not indexed.
    pub(super) album_value: String,
    pub(super) artist: String,
    pub(super) album_artist: String,
    pub(super) genre: String,
    pub(super) year: String,
}

static NP: UiRef<Option<NowPlaying>> = UiRef::new(None);

pub(super) fn np() -> NowPlaying {
    NP.with(|n| n.clone()).unwrap_or_default()
}

pub(super) fn np_cache_refresh() {
    let s = device_state::get();
    let m = &s.metadata;
    let album_value = if s.current_file.is_empty() { None } else { library::track_album_value(&s.current_file) };
    let mut n = NowPlaying {
        path: s.current_file.clone(),
        album: m.album.clone(),
        album_value: album_value.unwrap_or_default(),
        artist: m.artist.clone(),
        album_artist: m.album_artist.clone(),
        genre: m.genre.clone(),
        year: if m.year > 0 { m.year.to_string() } else { String::new() },
    };
    // An album with no album-artist tag still belongs to its artist, which is
    // what the mark in Album artists is looked up by.
    if n.album_artist.is_empty() {
        n.album_artist = n.artist.clone();
    }
    NP.with(|x| *x = Some(n));
}

fn entry_is_now_playing(p: usize, index: i32) -> bool {
    let n = NP.with(|x| x.as_ref().map(|n| n.path.is_empty()));
    if index < 0 || index >= pc(p).count || n.unwrap_or(true) {
        return false;
    }
    let Some((name, path)) = model::row_at(p, index) else { return false };
    let c = pc(p);
    NP.with(|x| {
        let Some(n) = x.as_ref() else { return false };
        // A track list: the file itself.
        if c.is_tracks {
            return path.as_deref() == Some(n.path.as_str());
        }
        // A name list: whichever of the playing track's tags it is made of.
        if name.is_empty() {
            return false;
        }
        match c.kind {
            // A row is named by album and key. The key decides when the index
            // knows the file; a track it does not know has only its tag,
            // which matches every album of that name.
            List::Albums => {
                if !n.album_value.is_empty() {
                    name == n.album_value
                } else {
                    !n.album.is_empty() && library::album_same(&name, &n.album)
                }
            }
            List::Artists => !n.artist.is_empty() && name == n.artist,
            List::AlbumArtists => !n.album_artist.is_empty() && name == n.album_artist,
            List::Genres => !n.genre.is_empty() && name == n.genre,
            List::Years => !n.year.is_empty() && name == n.year,
            _ => false,
        }
    })
}

pub(super) fn row_update_playmark(p: usize, i: usize) {
    let Some(w) = roww(p, i) else { return };
    let playing = entry_is_now_playing(p, rs(p, i).index);
    w.playmark.hidden(!playing);
    // The playing track's number in the accent as well, the way its cover
    // would otherwise sit beside the mark.
    if let Some(number) = w.number {
        let c = pc(p);
        if c.tinted {
            number.style_text_color(if playing { c.tint.ink } else { c.tint.dim }, 0);
        } else if playing {
            number.style_text_color(theme::theme().accent, 0);
        } else {
            number.remove_local_prop(lv::prop::TEXT_COLOR, 0);
        }
    }
}

pub(super) fn panel_refresh_playmarks(p: usize) {
    (0..ROW_POOL).for_each(|i| row_update_playmark(p, i));
}

/// The badge a track wears, or nothing when the setting is off, the row is
/// not a track, or the index never learned what the file holds.
fn row_update_quality(w: RowW, path: Option<&str>) {
    let Some(q) = w.quality else { return };
    let path = path.filter(|p| !p.is_empty());
    let icon: Option<&'static Icon> = match path {
        Some(path) if QUALITY_BADGES.get() => match library::track_quality(path).0 {
            Quality::Lossy => Some(&ICON_QUALITY_LOSSY),
            Quality::Cd => Some(&ICON_QUALITY_CD),
            Quality::Hifi => Some(&ICON_QUALITY_HIFI),
            Quality::Dsd => Some(&ICON_QUALITY_DSD),
            Quality::None => None,
        },
        _ => None,
    };
    match icon {
        Some(icon) => {
            q.src(icon);
            q.hidden(false);
        }
        None => q.hidden(true),
    }
}

/// Whether this list is one "Show artist" is on for: all the tracks, the
/// albums and the tracks inside one, a year's or a genre's albums and tracks,
/// the favourites, or a playlist. Not an artist's own lists, where the name
/// is the page's title already, and not the name lists.
fn panel_shows_artist(p: usize) -> bool {
    let c = pc(p);
    if !SHOW_ARTIST.get() || c.from_paths {
        return false;
    }
    let lists = ARTIST_LISTS.get();
    let (k, f) = (c.kind, c.filter);
    if (k == List::Tracks && f == Filter::None) || k == List::MostPlayed {
        return lists & MEDIALIST_ARTIST_TRACKS != 0;
    }
    if (k == List::Albums && matches!(f, Filter::None | Filter::Year)) || (k == List::Tracks && matches!(f, Filter::Album | Filter::Year)) {
        return lists & MEDIALIST_ARTIST_ALBUMS != 0;
    }
    if matches!(k, List::Tracks | List::Albums) && f == Filter::Genre {
        return lists & MEDIALIST_ARTIST_GENRES != 0;
    }
    if k == List::Favourites {
        return lists & MEDIALIST_ARTIST_FAVOURITES != 0;
    }
    if k == List::Playlist {
        return lists & MEDIALIST_ARTIST_PLAYLISTS != 0;
    }
    false
}

/// The line under the title: the badge, the artist, both or neither -- and
/// when neither, the line itself goes, so the title sits in the middle.
fn row_update_detail(p: usize, w: RowW, index: i32, path: Option<&str>) {
    row_update_quality(w, path);
    let c = pc(p);
    let mut artist = if panel_shows_artist(p) { model::row_artist_at(p, index) } else { None };
    // Inside an album, only a track by someone other than the album's artist.
    if c.kind == List::Tracks && c.filter == Filter::Album {
        let album_artist = pd(p, |d| d.album_artist.clone());
        if artist.as_deref().is_some_and(|a| a.is_empty() || a.eq_ignore_ascii_case(&album_artist)) {
            artist = None;
        }
    }
    match &artist {
        Some(a) => {
            w.artist.text(a);
            w.artist.hidden(false);
        }
        None => w.artist.hidden(true),
    }
    let badge = w.quality.is_some_and(|q| !q.is_hidden());
    w.detail.hidden(!(badge || artist.is_some()));
}

pub(super) fn row_bind(p: usize, i: usize, index: i32) {
    let Some(w) = roww(p, i) else { return };
    if rs(p, i).index == index {
        return;
    }
    let found = if index >= 0 && index < pc(p).count { model::row_at(p, index) } else { None };

    // The same file as before -- the list read again under the row, or the
    // row back where it was -- keeps its picture, or the request already
    // made for it, rather than being emptied and loaded again.
    let path = found.as_ref().and_then(|(_, path)| path.clone());
    let keep = path.as_ref().is_some_and(|path| pd(p, |d| !d.thumb_path[i].is_empty() && d.thumb_path[i] == *path));
    if !keep {
        row_drop_thumb(p, i);
    }
    set_rs(p, i, |r| r.index = index);

    let Some((name, path)) = found else {
        // Past the end, or the handle went stale under the list. Hiding the
        // row is what a reload will fix; drawing a neighbour's name would not
        // look like a fault at all.
        w.button.hidden(true);
        return;
    };
    w.button.hidden(false);
    w.button.y(model::row_y(p, index));
    // An album row is named by its value -- name and key -- and only the
    // name is for reading.
    w.label.text(library::album_title(&name));
    // Decided here and not at construction: the same panel serves Artists,
    // Albums and Genres in turn, and only the bind knows which is loaded.
    if panel_shows_icons(p) {
        w.icon.hidden(false);
        if pd(p, |d| d.thumbs[i].is_some()) {
            row_show_cover(p, i, w);
        } else {
            row_show_glyph(p, w);
        }
    } else {
        w.icon.hidden(true);
    }
    if let Some(number) = w.number {
        let n = pd(p, |d| d.track_no.as_ref().map(|t| t.get(index as usize).copied().unwrap_or(0)));
        match n {
            Some(n) => {
                number.text(&if n > 0 { n.to_string() } else { String::new() });
                number.hidden(false);
            }
            None => number.hidden(true),
        }
    }
    row_update_playmark(p, i);
    row_update_detail(p, w, index, path.as_deref());
    select::row_update_selection(p, i, &name, path.as_deref());
}

fn thumb_timer() -> Option<Timer> {
    THUMB_TIMER.get()
}

/// Requests artwork for the visible rows and collects what the worker has
/// finished. Same loop as the browser's thumbs_update.
fn thumbs_update(p: usize) {
    // The head's picture is the one thing on the page that changes its
    // colour, so it is looked for more often while it comes.
    if let Some(t) = thumb_timer() {
        if head::head_poll(p) {
            t.set_period(HEAD_POLL_MS);
            t.resume();
        } else {
            t.set_period(THUMB_POLL_MS);
        }
    }

    // No icons, no covers: loading thumbnails that would land in a hidden
    // image is work for the worker and nothing else.
    if !panel_shows_icons(p) {
        return;
    }
    let Some(w) = pw(p) else { return };
    let mut anything_pending = false;
    let mut on_screen_pending = false;
    let top = w.list.scroll_y();
    let bottom = top + w.list.get_height();

    // The rows on screen first, then those kept either side of it. The worker
    // serves the lowest slot first, whatever the screen shows, so a row off
    // the screen is only asked for once every row on it has its answer.
    for pass in 0..2 {
        for i in 0..ROW_POOL {
            let s = rs(p, i);
            if s.index < 0 || s.index >= pc(p).count || s.thumb_settled {
                continue;
            }
            let y = model::row_y(p, s.index);
            let on_screen = y + ROW_HEIGHT > top && y < bottom;
            if on_screen != (pass == 0) {
                continue;
            }
            let Some((_, source)) = model::row_at(p, s.index) else {
                // The list went stale under the row: the next window_update()
                // reads it again and binds the row anew. Not "no artwork".
                if !pc(p).from_paths && pd(p, |d| d.ix.as_ref().is_some_and(|ix| ix.stale())) {
                    anything_pending = true;
                    continue;
                }
                set_rs(p, i, |r| r.thumb_settled = true);
                continue;
            };
            let Some(source) = source else {
                set_rs(p, i, |r| r.thumb_settled = true); // nothing to load art from
                continue;
            };
            if !s.thumb_requested {
                if !on_screen && on_screen_pending {
                    anything_pending = true; // its turn comes on a later tick
                    continue;
                }
                coverloader::request(row_slot(p, i), &source, THUMB_SIZE);
                set_rs(p, i, |r| r.thumb_requested = true);
                pd(p, |d| d.thumb_path[i] = source.clone());
            }
            match coverloader::take(row_slot(p, i)) {
                Some(Some(image)) => {
                    pd(p, |d| d.thumbs[i] = Some(image));
                    set_rs(p, i, |r| r.thumb_settled = true);
                    if let Some(rw) = roww(p, i) {
                        row_show_cover(p, i, rw);
                    }
                }
                Some(None) => set_rs(p, i, |r| r.thumb_settled = true), // no artwork in this file
                None => {
                    anything_pending = true;
                    if on_screen {
                        on_screen_pending = true;
                    }
                }
            }
        }
    }
    if anything_pending {
        if let Some(t) = thumb_timer() {
            t.resume();
        }
    }
}

/// Every panel that draws covers, the artist-records screen included: a panel
/// left out asks the worker for its jackets and has nobody to collect them.
/// window_update() rather than thumbs_update() alone, so a list that went
/// stale while its covers were loading is read again and finishes them.
pub(super) fn thumb_timer_tick(t: Timer) {
    t.pause(); // thumbs_update resumes it while work is pending
    if let Some(p) = panel_on_screen() {
        window_update(p);
    }
}

pub(super) fn window_update(p: usize) {
    let Some(w) = pw(p) else { return };
    model::panel_refresh_stale(p);

    let count = pc(p).count;
    if count == 0 {
        (0..ROW_POOL).for_each(|i| row_bind(p, i, -1));
        return;
    }
    let scroll = w.list.scroll_y().max(0);
    let first = (model::row_at_y(p, scroll) - 1).min(count - ROW_POOL as i32).max(0);

    // index -> widget index % ROW_POOL, so a one-step slide of the band
    // rebinds exactly one row instead of renaming all of them.
    for k in 0..ROW_POOL as i32 {
        let index = first + k;
        row_bind(p, index as usize % ROW_POOL, if index < count { index } else { -1 });
    }
    // row_bind() is a no-op when a row's index has not moved, so a row whose
    // content changed underneath it would keep the mark it was given last
    // time. Deciding it for the whole pool here makes it self-correcting.
    panel_refresh_playmarks(p);
    thumbs_update(p);
}

/// Every row of every panel bound again, for a setting that changes what a
/// row shows. Only panels that have been built.
pub(super) fn rebind_all_panels() {
    for p in PANELS {
        if !built(p) {
            continue;
        }
        pc_mut(p, |c| c.rows.iter_mut().for_each(|r| r.index = -1));
        window_update(p);
    }
}

/// Takes one entry out of a list of paths and lays the list out again: the
/// row goes at once instead of at the next visit, and the scroll position and
/// the decoded thumbnails stay. A query-backed list is rebuilt instead --
/// whatever takes a row out of one moves row ids, which the handle notices
/// and panel_refresh_stale acts on.
pub(super) fn model_remove(p: usize, index: i32) {
    let c = pc(p);
    if index < 0 || index >= c.count || !c.from_paths {
        return;
    }
    pd(p, |d| {
        if (index as usize) < d.entries.len() {
            d.entries.remove(index as usize);
        }
    });
    pc_mut(p, |c| c.count -= 1);
    // Every pooled row now stands for a different entry.
    for i in 0..ROW_POOL {
        row_drop_thumb(p, i);
        set_rs(p, i, |r| r.index = -2);
    }
    let Some(w) = pw(p) else { return };
    w.body.height(model::body_height(p));
    if pc(p).count == 0 {
        w.empty.hidden(false);
    }
    window_update(p);
}

/// Lets go of the artwork a panel asked for and has not got yet. The worker
/// takes requests lowest slot first, and the name lists' slots come before the
/// track lists': left queued, a page of covers nobody can see is decoded
/// before the rows of the album just opened. Coming back asks again.
pub(super) fn panel_abandon_thumbs(p: usize) {
    for i in 0..ROW_POOL {
        let s = rs(p, i);
        if s.thumb_requested && !s.thumb_settled {
            coverloader::release(row_slot(p, i));
            set_rs(p, i, |r| r.thumb_requested = false);
        }
    }
}

pub(super) fn scrolled(p: usize) {
    let Some(w) = pw(p) else { return };
    let y = w.list.scroll_y();
    pc_mut(p, |c| c.saved_scroll = y);
    index::index_flash(p);
    head::head_follow(p);
    window_update(p);
}

pub(super) fn row_of_button(p: usize, button: Obj) -> Option<usize> {
    (0..ROW_POOL).find(|i| roww(p, *i).is_some_and(|w| w.button == button))
}

// ---------------------------------------------------------------------------
// A tap
// ---------------------------------------------------------------------------

fn row_clicked(p: usize, e: Event) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return; // a swipe across the list, not a tap
    }
    let c = pc(p);
    if c.reordering {
        // The list is being arranged, not listened to: a tap that started a
        // track would replace what is playing with the entry the user was
        // only trying to take hold of.
        return;
    }
    let Some(i) = row_of_button(p, e.current_target()) else { return };
    let index = rs(p, i).index;
    if c.selecting {
        if index >= 0 && index < c.count {
            select::selection_toggle(p, Some(i), index);
        }
        return;
    }
    if index < 0 || index >= c.count {
        return;
    }
    let Some((name, path)) = model::row_at(p, index) else { return };

    if c.is_tracks {
        let Some(path) = path else { return };
        // The queue is this list, so next/prev walk it -- not the folder the
        // file happens to live in. A query-backed list hands the queue a copy
        // of its row ids, not its rows.
        let queued = if !c.from_paths {
            // A clone of a stale handle is stale too, and the queue could not
            // read the row it was told to start on: the list is brought up to
            // date first, here on the UI thread rather than inside the queue
            // while the playback thread wants the transport.
            window_update(p);
            if index >= pc(p).count {
                return; // the list got shorter under the finger
            }
            match pd(p, |d| d.ix.clone()) {
                Some(ix) => device_state::play_index(ix, index as usize),
                None => false,
            }
        } else {
            let paths: Vec<String> = pd(p, |d| d.entries.iter().map(|e| e.path.clone().unwrap_or_default()).collect());
            device_state::play_list(&paths, index as usize);
            true
        };
        if queued {
            // If this list is an album, say so: "play consecutive albums"
            // needs to know which record is ending to pick the next one.
            if c.filter == Filter::Album {
                playlist::set_album(&pd(p, |d| d.filter_value.clone()));
            }
            player::refresh_now_playing();
        } else {
            player::play_file(&path); // at least play it
        }
        switch_to_player();
        return;
    }

    // An artist, a genre or a year: its records, or its tracks when the album
    // view is off. An album: the tracks.
    let grouped = matches!(c.kind, List::Artists | List::AlbumArtists | List::Genres | List::Years);
    let artist_row = matches!(c.kind, List::Artists | List::AlbumArtists);
    if grouped && (album_view() || (artist_row && ARTIST_RECORDS.get())) {
        open(&name, List::Albums, model::filter_for(c.kind), Some(&name));
        return;
    }
    open(&name, List::Tracks, model::filter_for(c.kind), Some(&name));
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

pub(super) fn build_row(p: usize, body: Obj, width: i32, is_tracks: bool) -> RowW {
    let button = Obj::button(body);
    button.size(width, ROW_HEIGHT);
    button.x(0);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_ROW, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.hidden(true);
    button.event_bubble(true); // so the player sheet can be dragged in
    button.on(LV_EVENT_CLICKED, move |e| row_clicked(p, e));
    button.on(LV_EVENT_LONG_PRESSED, move |e| select::row_long_pressed(p, e));
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let icon = Obj::image(button);
    icon.size(THUMB_SIZE, THUMB_SIZE);
    icon.inner_align(LV_IMAGE_ALIGN_CENTER);

    // Beside the icon, one of the two showing at a time: an album's track
    // numbers in the head layout, the cover everywhere else.
    let number = is_tracks.then(|| {
        let n = Obj::label(button);
        n.text("");
        n.width(TRACKNO_WIDTH);
        n.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        n.add_style(&STYLE_TEXT_DIM, 0);
        n.style_text_font(font::ui24(), 0);
        n.clickable(false);
        n.hidden(true);
        n
    });

    // The title, and under it the quality badge and the artist. A column, so
    // those do not sit beside the title and eat the width it needs.
    let text = Obj::new_obj(button);
    text.remove_style_all();
    text.flex_grow(1);
    text.height(lv::SIZE_CONTENT);
    text.flex_flow(LV_FLEX_FLOW_COLUMN);
    text.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    text.style_pad_row(QUALITY_GAP, 0);
    text.scrollable(false);
    text.clickable(false);
    text.event_bubble(true);

    let label = Obj::label(text);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.width(lv::pct(100));
    // One line, always: dots wrap before they truncate, and a title on two
    // lines pushes the badge under it out of the row.
    label.height(font::ui24().line_height());
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);

    let detail = Obj::new_obj(text);
    detail.remove_style_all();
    detail.size(lv::pct(100), lv::SIZE_CONTENT);
    detail.flex_flow(LV_FLEX_FLOW_ROW);
    detail.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    detail.style_pad_column(8, 0);
    detail.scrollable(false);
    detail.clickable(false);
    detail.event_bubble(true);
    detail.hidden(true);

    // Only track rows have a quality: an album is not one recording.
    let quality = is_tracks.then(|| {
        let q = Obj::image(detail);
        q.hidden(true);
        q.clickable(false);
        q
    });

    // One line like the title, cut with dots, in the quieter colour.
    let artist = Obj::label(detail);
    artist.text("");
    artist.long_mode(LV_LABEL_LONG_MODE_DOTS);
    artist.flex_grow(1);
    artist.height(font::ui20().line_height());
    artist.add_style(&STYLE_TEXT_DIM, 0);
    artist.style_text_font(font::ui20(), 0);
    artist.hidden(true);

    // Out of the flex layout on purpose: it sits in the row's own left
    // padding, so adding it moves nothing.
    let playmark = Obj::new_obj(button);
    playmark.ignore_layout(true);
    playmark.size(PLAYMARK_WIDTH, PLAYMARK_HEIGHT);
    playmark.align(LV_ALIGN_LEFT_MID, PLAYMARK_INSET - ROW_PAD, 0);
    playmark.add_style(&STYLE_ACCENT_BG, 0);
    playmark.style_radius(lv::RADIUS_CIRCLE, 0);
    playmark.style_border_width(0, 0);
    playmark.style_shadow_width(0, 0);
    playmark.style_pad_all(0, 0);
    playmark.scrollable(false);
    playmark.clickable(false);
    playmark.hidden(true);

    // Name rows open another list: the chevron says so, like every other
    // page-opening row.
    let chevron = (!is_tracks).then(|| {
        let c = Obj::image(button);
        c.src(&ICON_CHEVRON_RIGHT);
        c.add_style(&STYLE_ICON, 0);
        c.style_image_opa(lv::OPA_60, 0);
        c
    });
    // The per-track menu, riding the right edge of the row. The same button
    // is the drag handle while a playlist is being reordered: grip() returns
    // at once outside that mode.
    let menu_btn = is_tracks.then(|| {
        let m = Obj::button(button);
        m.size(44, 44);
        m.style_bg_opa(lv::OPA_TRANSP, 0);
        m.style_border_width(0, 0);
        m.style_shadow_width(0, 0);
        m.style_pad_all(0, 0);
        m.on(LV_EVENT_CLICKED, move |e| menus::menu_btn_clicked(p, e));
        for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
            m.on(code, move |e| menus::grip(p, e));
        }
        let dots = Obj::image(m);
        dots.src(&ICON_ELLIPSIS_VERTICAL);
        dots.add_style(&STYLE_ICON, 0);
        dots.style_image_recolor_opa(lv::OPA_COVER, 0);
        dots.center();
        m
    });

    // The tick of a chosen row, in the place of the ellipsis or the chevron
    // while the list is in selection mode.
    let check = Obj::image(button);
    check.src(&ICON_CHECK);
    check.add_style(&STYLE_ICON, 0);
    check.style_image_recolor_opa(lv::OPA_COVER, 0);
    check.clickable(false);
    check.hidden(true);

    RowW { button, icon, number, label, detail, quality, artist, menu_btn, chevron, check, playmark }
}
