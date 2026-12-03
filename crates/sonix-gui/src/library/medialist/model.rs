//! Reading a row and placing it: every part of the page that draws or acts
//! on a row goes through here, so neither backend -- a query's handle or a
//! list of paths -- is visible anywhere else.

use super::*;
use sonix_system::library::textmatch::{self, Query};

/// Lets go of the list a panel holds: the paths handed in, the handle, the
/// cached window.
pub(super) fn model_clear(p: usize) {
    pd(p, |d| {
        d.entries.clear();
        d.ix = None;
        d.window.clear();
    });
    pc_mut(p, |c| {
        c.count = 0;
        c.window_first = -1;
    });
}

/// Row ids are only a promise until something rewrites the table, and a
/// rescan or a card coming back rewrites all of them. The handle notices;
/// this acts on it -- the same list, asked for again. Without it the page
/// keeps a handle that hands out nothing and never recovers.
pub(super) fn panel_refresh_stale(p: usize) {
    let c = pc(p);
    if c.from_paths || !pd(p, |d| d.ix.as_ref().is_some_and(|ix| ix.stale())) {
        return;
    }
    let (value, query) = pd(p, |d| (d.filter_value.clone(), d.query.clone()));
    let fresh = Index::open_matching(c.kind, c.filter, Some(&value), c.list_order, c.list_desc, &query).map(|(ix, _)| ix);
    let count = fresh.as_ref().map_or(0, |i| i.count() as i32);
    pd(p, |d| {
        d.ix = fresh;
        d.window.clear();
    });
    // The rows underneath may have moved, so every pooled row is bound again
    // and the letters counted again. A row that comes back with the same file
    // keeps its picture (row_bind).
    pc_mut(p, |c| {
        c.count = count;
        c.window_first = -1;
        c.rows.iter_mut().for_each(|r| r.index = -2);
    });
    // The album may have gained or lost a disc, and its numbers came from the
    // rows that were there before.
    if panel_is_album(p) {
        head::album_places_load(p);
    }
    let Some(w) = pw(p) else { return };
    w.body.height(body_height(p));
    w.empty.hidden(count != 0);
    let c = pc(p);
    index::index_rebuild(p, c.index_wanted, c.index_desc);
}

/// The list again with what the filter holds now: a query's rows through
/// open_matching, paths handed in matched by their names. From the top.
pub(super) fn panel_apply_filter(p: usize) {
    let c = pc(p);
    let query = pd(p, |d| d.query.clone());
    let count = if c.from_paths {
        let q = Query::new(&query);
        pd(p, |d| {
            let (keep, _) = textmatch::filter_staged(&d.entries_all, &q, |e| e.name.as_str());
            d.entries = keep.into_iter().map(|k| d.entries_all[k].clone()).collect();
            d.entries.len() as i32
        })
    } else {
        // The value as panel_refresh_stale passes it.
        let value = pd(p, |d| d.filter_value.clone());
        let fresh = Index::open_matching(c.kind, c.filter, Some(&value), c.list_order, c.list_desc, &query).map(|(ix, _)| ix);
        let count = fresh.as_ref().map_or(0, |i| i.count() as i32);
        pd(p, |d| {
            d.ix = fresh;
            d.window.clear();
        });
        count
    };
    for i in 0..ROW_POOL {
        rows::row_drop_thumb(p, i);
    }
    pc_mut(p, |c| {
        c.count = count;
        c.window_first = -1;
        c.saved_scroll = 0;
        c.rows.iter_mut().for_each(|r| r.index = -2);
    });
    if panel_is_album(p) {
        head::album_places_load(p);
    }
    let Some(w) = pw(p) else { return };
    w.body.height(body_height(p));
    if count == 0 {
        w.empty.text(&tr(if query.is_empty() { "library_empty_note" } else { "no_results" }));
    }
    w.empty.hidden(count != 0);
    let c = pc(p);
    index::index_rebuild(p, c.index_wanted, c.index_desc);
    w.list.scroll_to_y(0, false);
    head::head_follow(p);
    rows::window_update(p);
}

/// Brings `index` into the cached band, reading a windowful around it. The
/// band starts a few rows before the wanted one so that scrolling back up
/// does not refetch on every row.
fn window_cover(p: usize, index: i32) -> bool {
    let c = pc(p);
    if index < 0 || index >= c.count {
        return false;
    }
    let have = pd(p, |d| d.ix.is_some().then_some(d.window.len() as i32));
    let Some(have) = have else { return false };
    if c.window_first >= 0 && index >= c.window_first && index < c.window_first + have {
        return true;
    }
    let first = (index - ROW_POOL as i32).min(c.count - WINDOW_ROWS as i32).max(0);
    let no_name = tr("medialist_no_name");
    let filled = pd(p, |d| {
        let mut rows = d.ix.as_ref().map(|ix| ix.window(first as usize, WINDOW_ROWS)).unwrap_or_default();
        for r in rows.iter_mut().filter(|r| r.name.is_empty()) {
            r.name = no_name.clone();
        }
        d.window = rows;
        d.window.len() as i32
    });
    pc_mut(p, |c| c.window_first = first);
    index >= first && index < first + filled
}

/// The name of a row and its path when it has one. None when the row is not
/// there -- a stale handle, or an index past the end.
pub(super) fn row_at(p: usize, index: i32) -> Option<(String, Option<String>)> {
    let c = pc(p);
    if index < 0 || index >= c.count {
        return None;
    }
    if c.from_paths {
        return pd(p, |d| d.entries.get(index as usize).map(|e| (e.name.clone(), e.path.clone())));
    }
    if !window_cover(p, index) {
        return None;
    }
    let first = pc(p).window_first;
    pd(p, |d| d.window.get((index - first) as usize).map(|r| (r.name.clone(), r.path.clone())))
}

/// The artist the database gave a row, or None: a list of paths has none,
/// and neither has a row whose artist tag is empty.
pub(super) fn row_artist_at(p: usize, index: i32) -> Option<String> {
    let c = pc(p);
    if c.from_paths || index < 0 || index >= c.count || !window_cover(p, index) {
        return None;
    }
    let first = pc(p).window_first;
    pd(p, |d| d.window.get((index - first) as usize).and_then(|r| r.artist.clone())).filter(|a| !a.is_empty())
}

/// A row's path, when it has one.
pub(super) fn row_path(p: usize, index: i32) -> Option<String> {
    row_at(p, index).and_then(|(_, path)| path)
}

// ---------------------------------------------------------------------------
// Where a row sits
//
// A row is ROW_PITCH below the one before it, and that is the whole of it on
// every list but one album's tracks, which may have the album head above the
// first row and a disc heading above the first track of each disc. Everything
// that turns a row into a height on the page, or a height back into a row,
// goes through these, so the headings cannot drift from the rows.
// ---------------------------------------------------------------------------

/// How many disc headings sit above row `index`, its own included.
fn disc_heads_through(discs: &[i32], index: i32) -> i32 {
    discs.iter().take_while(|first| **first <= index).count() as i32
}

/// The top of row `index` under a head of `head` px and headings above the
/// rows in `discs`. `index` may be the count: the end of the last row, gap
/// included.
pub(super) fn row_y_in(head: i32, discs: &[i32], index: i32) -> i32 {
    head + index * ROW_PITCH + disc_heads_through(discs, index) * DISC_HEAD_PITCH
}

/// The row whose top is at or above `y`: the one a viewport starting at `y`
/// opens on, or the one under a finger at `y`. Clamped to the list.
pub(super) fn row_at_y_in(head: i32, discs: &[i32], count: i32, y: i32) -> i32 {
    if count <= 0 {
        return 0;
    }
    let index = if discs.is_empty() {
        if y < head {
            0
        } else {
            (y - head) / ROW_PITCH
        }
    } else {
        let (mut lo, mut hi) = (0, count - 1);
        while lo < hi {
            let mid = lo + (hi - lo + 1) / 2;
            if row_y_in(head, discs, mid) <= y {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };
    index.min(count - 1)
}

pub(super) fn row_y(p: usize, index: i32) -> i32 {
    let head = pc(p).head_height;
    pd(p, |d| row_y_in(head, &d.disc_first, index))
}

pub(super) fn row_at_y(p: usize, y: i32) -> i32 {
    let c = pc(p);
    pd(p, |d| row_at_y_in(c.head_height, &d.disc_first, c.count, y))
}

/// The height of everything the list scrolls over.
pub(super) fn body_height(p: usize) -> i32 {
    let c = pc(p);
    if c.count > 0 {
        row_y(p, c.count)
    } else {
        c.head_height + ROW_PITCH
    }
}

/// One album's tracks, read from the index: the one list that can have a
/// head and disc headings.
pub(super) fn panel_is_album(p: usize) -> bool {
    let c = pc(p);
    !c.from_paths && c.kind == List::Tracks && c.filter == Filter::Album
}

/// The filter a row of a name list narrows the tracks by.
pub(super) fn filter_for(kind: List) -> Filter {
    match kind {
        List::Albums => Filter::Album,
        List::Artists => Filter::Artist,
        List::AlbumArtists => Filter::AlbumArtist,
        List::Genres => Filter::Genre,
        List::Years => Filter::Year,
        _ => Filter::None,
    }
}

/// The row of the list just loaded that "Go to the current track" opens on:
/// the playing track in All tracks, and in the four name lists whatever it
/// belongs to. None when the option is off, the list is not one of those
/// five, or nothing in it is playing.
pub(super) fn current_row(p: usize) -> Option<i32> {
    if !go_to_current() || REOPENING_RESORTED.get() || pd(p, |d| d.ix.is_none()) {
        return None;
    }
    rows::np_cache_refresh();
    let np = rows::np();
    if np.path.is_empty() {
        return None;
    }
    let c = pc(p);
    let found = pd(p, |d| {
        let ix = d.ix.as_ref()?;
        match c.kind {
            List::Tracks if c.filter == Filter::None => ix.find_path(&np.path),
            List::Albums if c.filter == Filter::None => {
                ix.find_name(if np.album_value.is_empty() { &np.album } else { &np.album_value })
            }
            List::Artists => ix.find_name(&np.artist),
            List::AlbumArtists => ix.find_name(&np.album_artist),
            List::Genres => ix.find_name(&np.genre),
            _ => None,
        }
    });
    found.map(|i| i as i32)
}
