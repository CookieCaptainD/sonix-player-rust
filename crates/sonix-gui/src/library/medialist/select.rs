//! Selection mode, on the lists panel_selectable() allows: a long press on a
//! row starts it, taps then choose rows, and the corner holds the way out and
//! what to do with the chosen rows in place of its usual buttons.

use super::*;
use crate::lv::Event;
use crate::library::playlistpage;
use crate::shell::{confirm, toast};
use sonix_system::core::lang::trf;
use sonix_system::library::library::scan;
use sonix_system::library::playlists;
use sonix_system::playback::{device_state, playlist};
use sonix_system::log_err;

/// The most tracks a selection is turned into.
const SELECTION_MAX_TRACKS: usize = 20000;

/// The lists rows can be chosen on: tracks, albums, artists, album artists, a
/// playlist, the favourites and the most played, read from the index. Not
/// genres, and not a list handed in as paths.
fn panel_selectable(p: usize) -> bool {
    let c = pc(p);
    !c.from_paths
        && matches!(c.kind, List::Tracks | List::Albums | List::Artists | List::AlbumArtists | List::Playlist | List::Favourites | List::MostPlayed)
}

/// What a row stands for in the selection: its position on a playlist, which
/// can hold the same track twice; the track on the other track lists; the
/// name on the rest.
fn row_key(p: usize, index: i32, name: &str, path: Option<&str>) -> Option<String> {
    let c = pc(p);
    if c.kind == List::Playlist {
        return Some(format!("#{index}"));
    }
    if c.is_tracks {
        path.map(str::to_owned)
    } else {
        Some(name.to_owned())
    }
}

fn sel_find(p: usize, key: Option<&str>) -> Option<usize> {
    let key = key?;
    pd(p, |d| d.sel.iter().position(|s| s.key == key))
}

pub(super) fn row_update_selection(p: usize, i: usize, name: &str, path: Option<&str>) {
    let Some(w) = roww(p, i) else { return };
    let c = pc(p);
    let chosen = c.selecting && sel_find(p, row_key(p, c.rows[i].index, name, path).as_deref()).is_some();
    if chosen {
        w.check.style_image_recolor(if c.tinted { c.tint.ink } else { theme::theme().accent }, 0);
    }
    w.check.hidden(!chosen);
    show_if(w.menu_btn.or(w.chevron), !c.selecting);
}

fn rows_update_selection(p: usize) {
    for i in 0..ROW_POOL {
        let index = rs(p, i).index;
        let row = if index >= 0 && index < pc(p).count { model::row_at(p, index) } else { None };
        match row {
            Some((name, path)) => row_update_selection(p, i, &name, path.as_deref()),
            None => {
                if let Some(w) = roww(p, i) {
                    w.check.hidden(true);
                }
            }
        }
    }
}

/// The corner's usual buttons, in the order open() shows them, for saving
/// and bringing back around the mode.
fn corner_usual(w: &PanelW) -> [Option<Obj>; 6] {
    [Some(w.funnel_btn), w.album_btn, w.reorder_btn, Some(w.play_btn), w.reverse_btn, Some(w.sort_btn)]
}

/// Selection mode's buttons, four on every list: the queue first, close last,
/// and in between what fits the list. A playlist trades "add to a playlist"
/// for "take out of this one", the favourites trade the star for its removal.
fn sel_buttons_show(p: usize, on: bool) {
    let Some(w) = pw(p) else { return };
    let c = pc(p);
    let playlist = c.kind == List::Playlist;
    let favourites = c.kind == List::Favourites;
    w.sel_queue_btn.hidden(!on);
    w.sel_fav_btn.hidden(!(on && !favourites));
    w.sel_add_btn.hidden(!(on && !playlist));
    w.sel_unfav_btn.hidden(!(on && favourites));
    w.sel_unlist_btn.hidden(!(on && playlist));
    w.sel_close_btn.hidden(!on);
    if let Some(bin_btn) = w.sel_delete_btn {
        let bin = on && ALLOW_DELETE.get() && !c.from_paths;
        bin_btn.hidden(!bin);
        bin_btn.move_foreground();
        // Room under the last row while the bin is up, so that row can be
        // scrolled clear of it.
        w.list.style_pad_bottom(if bin { cfg().padding + DELETE_FAB_SIZE + 12 } else { 0 }, 0);
        if !bin {
            // The room gone, a list scrolled into it goes back to its end.
            let limit = (model::body_height(p) - w.list.get_height()).max(0);
            if w.list.scroll_y() > limit {
                w.list.scroll_to_y(limit, false);
                rows::window_update(p);
            }
        }
    }
}

pub(super) fn selection_stop(p: usize) {
    if !pc(p).selecting {
        return;
    }
    pc_mut(p, |c| c.selecting = false);
    pd(p, |d| d.sel.clear());
    let Some(w) = pw(p) else { return };
    let shown = pc(p).corner_shown;
    for (i, b) in corner_usual(&w).into_iter().enumerate() {
        if let Some(b) = b.filter(|_| shown & (1 << i) != 0) {
            b.hidden(false);
        }
    }
    sel_buttons_show(p, false);
    settingsrow::title_corner_slots(Some(w.title_label), &cfg(), pc(p).corner_slots);
    rows_update_selection(p);
    head::head_bar_update(p);
}

fn selection_start(p: usize) {
    if pc(p).selecting {
        return;
    }
    menus::play_menu_hide();
    pc_mut(p, |c| c.selecting = true);
    let Some(w) = pw(p) else { return };
    let mut shown = 0u32;
    for (i, b) in corner_usual(&w).into_iter().enumerate() {
        if let Some(b) = b.filter(|b| !b.is_hidden()) {
            shown |= 1 << i;
            b.hidden(true);
        }
    }
    pc_mut(p, |c| c.corner_shown = shown);
    sel_buttons_show(p, true);
    settingsrow::title_corner_slots(Some(w.title_label), &cfg(), 4);
    w.corner.move_foreground();
    rows_update_selection(p);
    head::head_bar_update(p);
}

/// Chooses the row at `index`, or lets it go. Letting go of the last one
/// leaves the mode.
pub(super) fn selection_toggle(p: usize, row: Option<usize>, index: i32) {
    let Some((name, path)) = model::row_at(p, index) else { return };
    let Some(key) = row_key(p, index, &name, path.as_deref()).filter(|k| !k.is_empty()) else { return };
    match sel_find(p, Some(&key)) {
        Some(at) => {
            let left = pd(p, |d| {
                d.sel.swap_remove(at);
                d.sel.len()
            });
            if left == 0 {
                selection_stop(p);
                return;
            }
        }
        None => pd(p, |d| d.sel.push(SelItem { index, key })),
    }
    if let Some(i) = row {
        row_update_selection(p, i, &name, path.as_deref());
    }
}

pub(super) fn row_long_pressed(p: usize, e: Event) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    if !panel_selectable(p) || pc(p).reordering {
        return;
    }
    let Some(i) = rows::row_of_button(p, e.current_target()) else { return };
    let index = rs(p, i).index;
    if index < 0 || index >= pc(p).count {
        return;
    }
    // The lift that ends this press would otherwise arrive as a click and
    // take the row straight back out of the selection.
    let indev = unsafe { lv_indev_active() };
    if !indev.is_null() {
        unsafe { lv_indev_wait_release(indev) };
    }
    let starting = !pc(p).selecting;
    if starting {
        selection_start(p);
    }
    let chosen = model::row_at(p, index).is_some_and(|(name, path)| sel_find(p, row_key(p, index, &name, path.as_deref()).as_deref()).is_some());
    if starting || !chosen {
        selection_toggle(p, Some(i), index);
    }
}

/// Drops every path already seen earlier in the list, keeping the order.
pub(super) fn dedupe_paths(paths: Vec<String>) -> Vec<String> {
    // A fixed-seed hasher: RandomState seeds itself with getrandom
    // (GLIBC_2.25), which the R1's glibc 2.22 does not have.
    type Hasher = std::hash::BuildHasherDefault<std::hash::DefaultHasher>;
    let mut seen = std::collections::HashSet::with_capacity_and_hasher(paths.len(), Hasher::default());
    paths.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

/// Appends a track to the gathered list; false once no more can be taken.
fn path_list_add(list: &mut Vec<String>, path: &str) -> bool {
    if path.is_empty() || list.len() >= SELECTION_MAX_TRACKS {
        return list.len() < SELECTION_MAX_TRACKS;
    }
    list.push(path.to_owned());
    true
}

/// The tracks behind the chosen rows, in list order, without repeats: the
/// rows themselves on a track list; on the others, each album's tracks in
/// its running order, each artist's gathered by record. Leaves the mode.
fn sel_gather(p: usize) -> Vec<String> {
    let mut sel = pd(p, |d| d.sel.clone());
    sel.sort_by_key(|s| s.index);
    let c = pc(p);
    let mut list = Vec::new();
    for s in &sel {
        if c.kind == List::Playlist {
            if let Some(path) = model::row_path(p, s.index) {
                if !path_list_add(&mut list, &path) {
                    break;
                }
            }
            continue;
        }
        if c.is_tracks {
            if !path_list_add(&mut list, &s.key) {
                break;
            }
            continue;
        }
        let order = if c.kind == List::Albums { Order::Default } else { Order::Album };
        let Some(ix) = Index::open(List::Tracks, model::filter_for(c.kind), Some(&s.key), order, false) else { continue };
        let total = ix.count();
        let mut first = 0;
        let mut more = true;
        while first < total && more {
            let want = (total - first).min(256);
            let rows = ix.window(first, want);
            for r in &rows {
                if !path_list_add(&mut list, r.path.as_deref().unwrap_or("")) {
                    break;
                }
            }
            more = rows.len() == want && list.len() < SELECTION_MAX_TRACKS;
            first += 256;
        }
    }
    let list = dedupe_paths(list);
    selection_stop(p);
    list
}

pub(super) fn sel_add(p: usize) {
    if !pc(p).selecting || pd(p, |d| d.sel.is_empty()) {
        return;
    }
    let list = sel_gather(p);
    if list.is_empty() {
        gui::notify_popup("playlist_cannot_add_the_tracks");
    } else {
        playlistpage::add_tracks(&list);
    }
}

/// Each track where "add to queue" puts it, the first chosen first, and the
/// queue on disk written now rather than at the next track change.
pub(super) fn sel_queue(p: usize) {
    if !pc(p).selecting || pd(p, |d| d.sel.is_empty()) {
        return;
    }
    let list = sel_gather(p);
    let queued = list.iter().filter(|path| playlist::enqueue(path)).count();
    if queued > 0 {
        device_state::queue_changed();
        toast::success(if queued == 1 { "added_to_the_queue" } else { "queue_tracks_added" });
    } else {
        gui::notify_popup("playlist_cannot_add_the_tracks");
    }
}

pub(super) fn sel_fav(p: usize) {
    if !pc(p).selecting || pd(p, |d| d.sel.is_empty()) {
        return;
    }
    let list = sel_gather(p);
    if list.is_empty() {
        gui::notify_popup("favourites_cannot_add_the_tracks");
    } else {
        playlistpage::add_favourites(&list);
    }
}

/// "One track" or "N tracks", for the questions below.
fn tracks_message(n: usize) -> String {
    if n == 1 {
        tr("selection_one_track")
    } else {
        trf("selection_tracks_count", &[&n])
    }
}

/// Taking rows out of the list on screen: a playlist's positions or the
/// favourites' tracks. Asked first: a slip of the finger on a selection of
/// fifty is fifty tracks to find again.
pub(super) fn sel_remove_ask(p: usize) {
    if !pc(p).selecting || pd(p, |d| d.sel.is_empty()) {
        return;
    }
    let mut sel = pd(p, |d| d.sel.clone());
    sel.sort_by_key(|s| s.index);
    let is_playlist = pc(p).kind == List::Playlist;
    let positions: Vec<i32> = sel.iter().map(|s| s.index).collect();
    let paths: Vec<String> = sel.into_iter().map(|s| s.key).collect();
    selection_stop(p);
    let count = positions.len();
    if count == 0 {
        return;
    }
    let message = tracks_message(count);
    let on_ok: Box<dyn FnOnce()> = Box::new(move || remove_confirmed(p, is_playlist, positions, paths));
    confirm::show(
        Some(if is_playlist { "medialist_remove_from_playlist_2" } else { "remove_from_favourites_2" }),
        Some(&message),
        Some("remove"),
        Some(on_ok),
    );
}

fn remove_confirmed(p: usize, is_playlist: bool, positions: Vec<i32>, paths: Vec<String>) {
    let wanted = positions.len();
    let removed = if is_playlist {
        let name = pd(p, |d| d.playlist.clone());
        playlists::remove_positions(&name, &positions)
    } else {
        library::fav_remove_many(&paths)
    };
    // The index behind the list has moved on; the list follows it.
    model::panel_refresh_stale(p);
    rows::window_update(p);
    if removed == wanted {
        toast::success(if removed == 1 { "medialist_track_removed" } else { "medialist_tracks_removed" });
    } else if removed > 0 {
        toast::error("medialist_some_tracks_not_removed");
    } else {
        gui::notify_popup("medialist_remove_failed");
    }
}

/// Deleting the chosen tracks: off the card, and out of the library with
/// them, after asking.
pub(super) fn sel_delete(p: usize) {
    if !pc(p).selecting || pd(p, |d| d.sel.is_empty()) || !ALLOW_DELETE.get() {
        return;
    }
    let pending = sel_gather(p); // leaves the mode, as the other buttons do
    if pending.is_empty() {
        return;
    }
    let message = tracks_message(pending.len());
    let on_ok: Box<dyn FnOnce()> = Box::new(move || delete_confirmed(p, pending));
    confirm::show(Some("medialist_delete_tracks_question"), Some(&message), Some("delete"), Some(on_ok));
}

fn delete_confirmed(p: usize, pending: Vec<String>) {
    let wanted = pending.len();
    let mut gone = Vec::with_capacity(wanted);
    for path in pending {
        // A track of a cue sheet is a stretch of a file that holds the others
        // too: there is nothing of its own to delete.
        if path.contains("?track=") {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                sonix_system::sync::on_deleted(&path);
                gone.push(path)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => gone.push(path),
            Err(e) => log_err!("medialist: cannot delete {path}: {e}"),
        }
    }
    let deleted = gone.len();
    if deleted > 0 {
        scan::forget_deleted(&gone);
    }
    // The index behind the list has moved on; the list follows it.
    model::panel_refresh_stale(p);
    rows::window_update(p);
    if deleted == wanted {
        toast::success(if deleted == 1 { "medialist_track_deleted" } else { "medialist_tracks_deleted" });
    } else if deleted > 0 {
        toast::error("medialist_some_tracks_not_deleted");
    } else {
        gui::notify_popup("medialist_delete_failed");
    }
}
