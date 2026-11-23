//! The queue page: the history of what was played, the track playing and the
//! ones after it, tappable to play (the queue half of trackmenu.c).
//!
//! Windowed like every long list here: a pool of row widgets rides the scroll
//! position and each row looks its title up as it binds, so opening the page
//! costs a dozen binds, not hundreds.
//!
//! The rows are counted as one run: first the entries of the history, then the
//! queue from the track playing on. What came before the track playing is not
//! shown: in order it was skipped over, and what was played of it is in the
//! history.

use super::*;
use sonix_system::library::library::HistoryItem;
use std::ptr;

const THUMB_SIZE: i32 = 56;
const ROW_HEIGHT: i32 = 72;
const ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const POOL: usize = 12;
const GRIP_SIZE: i32 = 56;

/// The room a heading takes: History, Now playing.
const HEADER_H: i32 = 48;

/// The history is split by day under smaller headings, drawn from a pool.
const SEP_H: i32 = 40;
const SEP_POOL: usize = 8;

// The page rests on Now playing with the history above it. Pulling down into
// the history meets resistance: the list moves PULL_NUM / PULL_DEN of the
// finger, and gives way after PULL_OPEN_PX. Let go before that, it springs back.
const PULL_NUM: i32 = 2;
const PULL_DEN: i32 = 5;
const PULL_OPEN_PX: i32 = 56;

// Carrying a row: how far before a release counts as a drop, and how close to
// an edge before the list moves under it, by EDGE_STEP per reading.
const DROP_MIN_TRAVEL: i32 = 8;
const EDGE_PX: i32 = 70;
const EDGE_STEP: i32 = 18;

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    icon: Obj,
    label: Obj,
    check: Obj, // the tick on a chosen row
    grip: Obj,  // the handle while reordering
}

#[derive(Clone, Copy)]
struct RowS {
    vindex: i32, // the row of the page it shows, or -1 (-2: to bind again)
    index: i32,  // its position in the queue, or -1 on a history row
    hist: i32,   // its history entry, or -1
}

const ROW_NONE: RowS = RowS { vindex: -1, index: -1, hist: -1 };

static ROW_W: Ui<[Option<RowW>; POOL]> = Ui::new([None; POOL]);
static ROW_S: Ui<[RowS; POOL]> = Ui::new([ROW_NONE; POOL]);

fn rw(i: usize) -> Option<RowW> {
    ROW_W.get()[i]
}
fn rs(i: usize) -> RowS {
    ROW_S.get()[i]
}
fn set_rs(i: usize, s: RowS) {
    let mut a = ROW_S.get();
    a[i] = s;
    ROW_S.set(a);
}

static LIST: Ui<Option<Obj>> = Ui::new(None); // the scrolling viewport
static BODY: Ui<Option<Obj>> = Ui::new(None); // the canvas the rows sit on
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static HIST_HEADER: Ui<Option<Obj>> = Ui::new(None);
static NOW_HEADER: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static SELECT_BTN: Ui<Option<Obj>> = Ui::new(None);
static REORDER_BTN: Ui<Option<Obj>> = Ui::new(None);
static REMOVE_BTN: Ui<Option<Obj>> = Ui::new(None);
static CLOSE_BTN: Ui<Option<Obj>> = Ui::new(None);
static DRAG_LAYER: Ui<Option<Obj>> = Ui::new(None);
static GHOST: Ui<Option<Obj>> = Ui::new(None);
static DROP_LINE: Ui<Option<Obj>> = Ui::new(None);
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);

static TOTAL: Ui<i32> = Ui::new(0); // tracks in the queue
static CURRENT: Ui<i32> = Ui::new(0); // the track playing, as laid out
static VIEW_H: Ui<i32> = Ui::new(0);

/// The history as laid out, oldest first: the entries, where each row sits,
/// and the day headings (where, and the time of the first entry under it).
#[derive(Default)]
struct Hist {
    items: Vec<HistoryItem>,
    y: Vec<i32>,
    seps: Vec<(i32, i64)>,
}

static HIST: UiRef<Option<Hist>> = UiRef::new(None);
static HIST_COUNT: Ui<i32> = Ui::new(0);
/// Where the history ends and Now playing begins.
static HIST_END: Ui<i32> = Ui::new(0);
/// Off the page while choosing or reordering: neither acts on it.
static HIST_HIDDEN: Ui<bool> = Ui::new(false);
static SEP_LABELS: Ui<[Option<Obj>; SEP_POOL]> = Ui::new([None; SEP_POOL]);
static SEP_BOUND: Ui<[i32; SEP_POOL]> = Ui::new([-1; SEP_POOL]);

fn hist<R>(f: impl FnOnce(&Hist) -> R) -> R {
    HIST.with(|h| f(h.get_or_insert_with(Hist::default)))
}
fn hist_y(i: i32) -> i32 {
    hist(|h| h.y.get(i as usize).copied().unwrap_or(0))
}
fn hist_id(i: i32) -> i64 {
    hist(|h| h.items.get(i as usize).map_or(-1, |e| e.id))
}

/// The two corner buttons put the page into choosing rows to take out or
/// moving them by hand; a long press on a history row picks it up.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    Select,
    Reorder,
}

static MODE: Ui<Mode> = Ui::new(Mode::Idle);
/// While choosing: one per entry of the queue.
static CHOSEN: UiRef<Vec<bool>> = UiRef::new(Vec::new());
static CHOSEN_COUNT: Ui<i32> = Ui::new(0);

fn chosen(i: i32) -> bool {
    i >= 0 && CHOSEN.with(|c| c.get(i as usize).copied().unwrap_or(false))
}

/// The row being carried, by its grip or, out of the history, by the row.
/// It stays where it is, dimmed; a copy follows the finger and the accent
/// rule says where it would land.
#[derive(Clone, Copy)]
struct Drag {
    active: bool,
    moved: bool,
    by_row: bool,     // held by the row: its scroll chain is off until the drop
    from: i32,        // its queue position, or -1 for a history entry
    hist_id: i64,     // the history entry it is, or -1
    target: i32,      // the position it would go in front of, or -1
    held: Option<Obj>,
    start: (i32, i32),
    grab: (i32, i32),
}

static DRAG: Ui<Drag> = Ui::new(Drag {
    active: false,
    moved: false,
    by_row: false,
    from: -1,
    hist_id: -1,
    target: -1,
    held: None,
    start: (0, 0),
    grab: (0, 0),
});
/// A row carried out of the history is let go of as a tap would be: the
/// click after the drop must not play it.
static DROP_GUARD: Ui<bool> = Ui::new(false);

/// The pull into the history, for the drag under way.
#[derive(Clone, Copy)]
struct Pull {
    on: bool,
    adjusting: bool, // the list is being put where the pull wants it
    natural: i32,    // where it would be without the resistance
    last: i32,       // where it was left last
}

static PULL: Ui<Pull> = Ui::new(Pull { on: false, adjusting: false, natural: 0, last: 0 });

fn pull_update(f: impl FnOnce(&mut Pull)) {
    let mut p = PULL.get();
    f(&mut p);
    PULL.set(p);
}

fn list() -> Obj {
    LIST.obj()
}

fn scroll_y() -> i32 {
    list().scroll_y()
}

fn point_of(indev: *mut lv_indev_t) -> (i32, i32) {
    let mut p = lv_point_t { x: 0, y: 0 };
    if !indev.is_null() {
        unsafe { lv_indev_get_point(indev, &mut p) };
    }
    (p.x, p.y)
}

fn active_point() -> Option<(i32, i32)> {
    let indev = unsafe { lv_indev_active() };
    (!indev.is_null()).then(|| point_of(indev))
}

fn pointers() -> impl Iterator<Item = *mut lv_indev_t> {
    let mut cur = ptr::null_mut();
    std::iter::from_fn(move || {
        cur = unsafe { lv_indev_get_next(cur) };
        (!cur.is_null()).then_some(cur)
    })
    .filter(|i| unsafe { lv_indev_get_type(*i) } == LV_INDEV_TYPE_POINTER)
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// Where Now playing begins on the canvas: under the history, if any.
fn now_top() -> i32 {
    HIST_END.get()
}

/// How many queue rows show: the track playing and those after it.
fn shown() -> i32 {
    let t = TOTAL.get();
    if t > 0 {
        t - CURRENT.get()
    } else {
        0
    }
}

/// Where queued track `index` sits; `TOTAL` gives the end of the last row.
fn row_y(index: i32) -> i32 {
    now_top() + HEADER_H + (index - CURRENT.get()) * ROW_PITCH
}

fn vrow_y(vindex: i32) -> i32 {
    let hc = HIST_COUNT.get();
    if vindex < hc {
        hist_y(vindex)
    } else {
        row_y(CURRENT.get() + vindex - hc)
    }
}

/// The row of the page at `y` on the canvas, or the nearest one.
fn vindex_at(y: i32) -> i32 {
    let hc = HIST_COUNT.get();
    let count = hc + shown();
    let v = if hc > 0 && y < now_top() {
        // The last history row that starts above `y`.
        hist(|h| h.y.partition_point(|r| *r <= y).saturating_sub(1)) as i32
    } else {
        (hc + (y - now_top() - HEADER_H) / ROW_PITCH).max(hc)
    };
    v.min(count - 1).max(0)
}

fn scroll_max() -> i32 {
    (BODY.obj().get_height() - VIEW_H.get()).max(0)
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

fn paint_check(i: usize) {
    let Some(w) = rw(i) else { return };
    let s = rs(i);
    let on = MODE.get() == Mode::Select && s.index >= 0 && s.index < TOTAL.get() && chosen(s.index);
    if on {
        w.check.style_image_recolor(theme::theme().accent, 0);
    }
    w.check.hidden(!on);
}

/// The tick, the grip and the dimming of the row carried.
fn paint_tools(i: usize) {
    paint_check(i);
    let Some(w) = rw(i) else { return };
    let s = rs(i);
    let grip = MODE.get() == Mode::Reorder && s.index > CURRENT.get() && s.index < TOTAL.get();
    w.grip.hidden(!grip);
    let d = DRAG.get();
    let carried = d.active && ((s.index >= 0 && s.index == d.from) || (s.hist >= 0 && hist_id(s.hist) == d.hist_id));
    let opa = if carried { OPA_40 } else { OPA_COVER };
    if unsafe { lv_obj_get_style_opa(w.button.raw(), 0) } != opa {
        w.button.style_opa(opa, 0);
    }
}

fn paint_rows() {
    (0..POOL).for_each(paint_tools);
}

/// The corner for the mode: the two ways in while idle, the bin and close
/// while choosing, only the reorder button (in the accent) while reordering.
/// An empty queue has nothing to choose or move.
fn mode_show() {
    let mode = MODE.get();
    let idle = mode == Mode::Idle && TOTAL.get() > 0;
    let select = mode == Mode::Select;
    let reorder = mode == Mode::Reorder;
    SELECT_BTN.obj().hidden(!idle);
    let rb = REORDER_BTN.obj();
    rb.hidden(!(idle || reorder));
    REMOVE_BTN.obj().hidden(!select);
    CLOSE_BTN.obj().hidden(!select);

    if let Some(g) = rb.child(0) {
        if reorder {
            g.style_image_recolor(theme::theme().accent, 0);
        } else {
            g.remove_local_prop(prop::IMAGE_RECOLOR, 0);
        }
    }
    // The bin is there from the start, faded until something is chosen.
    REMOVE_BTN.obj().style_opa(if CHOSEN_COUNT.get() > 0 { OPA_COVER } else { OPA_40 }, 0);

    let slots = if idle || select { 2 } else if reorder { 1 } else { 0 };
    CFG.with(|c| {
        if let Some(c) = c {
            settingsrow::title_corner_slots(TITLE.get(), c, slots);
        }
    });
    paint_rows();
}

/// Takes the history off the page or puts it back, the page staying on what
/// it shows.
fn history_hide(hidden: bool) {
    if hidden == HIST_HIDDEN.get() {
        return;
    }
    let scroll = scroll_y();
    let top = now_top();
    HIST_HIDDEN.set(hidden);
    layout();
    scroll_to(scroll + now_top() - top, false);
    window_update();
}

fn mode_set(mode: Mode) {
    if mode != Mode::Select {
        CHOSEN.with(|c| c.clear());
        CHOSEN_COUNT.set(0);
    }
    MODE.set(mode);
    history_hide(mode != Mode::Idle);
    mode_show();
}

fn selection_start() {
    let total = TOTAL.get();
    if total <= 0 {
        return;
    }
    CHOSEN.with(|c| *c = vec![false; total as usize]);
    CHOSEN_COUNT.set(0);
    MODE.set(Mode::Select);
    history_hide(true);
    mode_show();
}

/// Chooses the row or lets it go; only what is still to play.
fn selection_toggle(i: usize) {
    let index = rs(i).index;
    if MODE.get() != Mode::Select || index <= CURRENT.get() || index >= TOTAL.get() {
        return;
    }
    let now = CHOSEN.with(|c| {
        c.get_mut(index as usize).map(|v| {
            *v = !*v;
            *v
        })
    });
    let Some(now) = now else { return };
    CHOSEN_COUNT.set(CHOSEN_COUNT.get() + if now { 1 } else { -1 });
    mode_show();
}

fn row_of(button: Obj) -> Option<usize> {
    (0..POOL).find(|i| rw(*i).is_some_and(|w| w.button == button) && rs(*i).vindex >= 0)
}

/// No artwork on these rows; the playing track gets the now-playing mark in
/// the accent. Its own function because the mark changes without the row
/// changing.
fn paint_mark(i: usize) {
    let (Some(w), s) = (rw(i), rs(i)) else { return };
    if s.vindex < 0 {
        return;
    }
    let playing = s.index >= 0 && playlist::current_index() == Some(s.index as usize);
    w.icon.src(if playing { &*ICON_NOW_PLAYING } else { &*ICON_MUSIC2 });
    w.icon.add_style(&STYLE_ICON, 0);
    if playing {
        w.icon.style_image_recolor(theme::theme().accent, 0);
    } else {
        w.icon.remove_local_prop(prop::IMAGE_RECOLOR, 0);
    }
    w.icon.style_image_recolor_opa(OPA_COVER, 0);
}

/// A title for a file with none: its name without the extension.
fn file_title(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(a, _)| a).to_owned()
}

fn hide_row(i: usize, w: RowW) {
    set_rs(i, ROW_NONE);
    w.button.hidden(true);
}

/// Points pool row `i` at row `vindex` of the page and resolves its title on
/// the spot: an indexed lookup is cheap enough during a scroll.
fn row_bind(i: usize, vindex: i32) {
    let Some(w) = rw(i) else { return };
    if rs(i).vindex == vindex {
        return;
    }
    let hc = HIST_COUNT.get();
    if vindex < 0 || vindex >= hc + shown() {
        hide_row(i, w);
        return;
    }

    let (index, hist_ix, title) = if vindex < hc {
        // The title was written down with the entry.
        let Some((path, title)) = library::history_entry(hist_id(vindex)) else {
            hide_row(i, w);
            return;
        };
        (-1, vindex, if title.is_empty() { file_title(&path) } else { title })
    } else {
        let index = CURRENT.get() + vindex - hc;
        let Some(path) = playlist::path_at(index as usize) else {
            hide_row(i, w);
            return;
        };
        // Not in the library: a streamed track, kept out of it on purpose;
        // its title is in the sidecar next to it.
        let title = library::track_title(&path).filter(|t| !t.is_empty()).unwrap_or_else(|| {
            let m = metadata::read(&path);
            if m.title.is_empty() {
                file_title(&path)
            } else {
                m.title
            }
        });
        (index, -1, title)
    };
    set_rs(i, RowS { vindex, index, hist: hist_ix });
    w.button.hidden(false);
    w.button.y(vrow_y(vindex));
    w.label.text(&title);
    paint_mark(i);
    paint_tools(i);
}

/// Today, Yesterday, or the day and month, with the year when not this one.
fn day_text(when: i64) -> String {
    const MONTHS: [&str; 12] = [
        "podcast_january",
        "podcast_february",
        "podcast_march",
        "podcast_april",
        "podcast_may",
        "podcast_june",
        "podcast_july",
        "podcast_august",
        "podcast_september",
        "podcast_october",
        "podcast_november",
        "podcast_december",
    ];
    let now = unsafe { libc::time(ptr::null_mut()) } as i64;
    let (Some(then), Some(today), Some(before)) = (local(when), local(now), local(now - 24 * 60 * 60)) else {
        return String::new();
    };
    let month = || tr(MONTHS[(then.tm_mon as usize) % 12]);
    if (then.tm_year, then.tm_yday) == (today.tm_year, today.tm_yday) {
        tr("history_today")
    } else if (then.tm_year, then.tm_yday) == (before.tm_year, before.tm_yday) {
        tr("history_yesterday")
    } else if then.tm_year == today.tm_year {
        format!("{} {}", then.tm_mday, month())
    } else {
        format!("{} {} {}", then.tm_mday, month(), then.tm_year + 1900)
    }
}

fn local(t: i64) -> Option<libc::tm> {
    let t = t as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    (!unsafe { libc::localtime_r(&t, &mut out) }.is_null()).then_some(out)
}

/// The day headings near the top of the page. Text worked out as a label is
/// bound, so Today becomes Yesterday at midnight.
fn seps_update(scroll: i32) {
    let seps = hist(|h| h.seps.clone());
    let lo = seps.partition_point(|(y, _)| y + SEP_H <= scroll);
    let labels = SEP_LABELS.get();
    let mut bound = SEP_BOUND.get();
    for (i, label) in labels.iter().enumerate() {
        let Some(label) = label else { continue };
        let sep = lo + i;
        match seps.get(sep).filter(|(y, _)| *y < scroll + VIEW_H.get()) {
            None => {
                bound[i] = -1;
                label.hidden(true);
            }
            Some((y, when)) => {
                if bound[i] != sep as i32 {
                    label.text(&day_text(*when));
                    label.y(y + 8);
                    bound[i] = sep as i32;
                }
                label.hidden(false);
            }
        }
    }
    SEP_BOUND.set(bound);
}

fn window_update() {
    let count = HIST_COUNT.get() + shown();
    let scroll = scroll_y().max(0);
    seps_update(scroll);
    if count <= 0 {
        (0..POOL).for_each(|i| row_bind(i, -1));
        return;
    }
    let first = (vindex_at(scroll) - 1).min(count - POOL as i32).max(0);
    for i in 0..POOL as i32 {
        let v = first + i;
        row_bind((v as usize) % POOL, if v < count { v } else { -1 });
    }
}

/// Reads the history again and works out where its rows and headings go.
fn history_layout() {
    let items = if HIST_HIDDEN.get() { Vec::new() } else { library::history_items() };
    let mut h = Hist { y: Vec::with_capacity(items.len()), ..Default::default() };
    let mut y = HEADER_H;
    let mut day = -1i64;
    for it in &items {
        // A new heading where the day changes; an entry from before the clock
        // was set goes under whatever heading is above it.
        if it.played_at > 0 {
            if let Some(t) = local(it.played_at) {
                let key = t.tm_year as i64 * 1000 + t.tm_yday as i64;
                if key != day {
                    day = key;
                    h.seps.push((y, it.played_at));
                    y += SEP_H;
                }
            }
        }
        h.y.push(y);
        y += ROW_PITCH;
    }
    HIST_COUNT.set(items.len() as i32);
    HIST_END.set(if items.is_empty() { 0 } else { y });
    h.items = items;
    HIST.with(|s| *s = Some(h));
    SEP_BOUND.set([-1; SEP_POOL]);
}

/// Lays the page out for the queue as it is now; the rows bind at the next
/// window update.
fn layout() {
    let total = playlist::count() as i32;
    TOTAL.set(total);
    let current = playlist::current_index().map_or(-1, |c| c as i32).min(total - 1);
    CURRENT.set(current.max(0));
    history_layout();

    HIST_HEADER.obj().hidden(HIST_COUNT.get() == 0);
    let now = NOW_HEADER.obj();
    now.hidden(total == 0);
    now.y(now_top() + 10);
    EMPTY.obj().align(LV_ALIGN_TOP_MID, 0, now_top() + 72);

    // Tall enough for Now playing to reach the top however little follows.
    let height = if total > 0 { row_y(total) } else { 0 }.max(now_top() + VIEW_H.get());
    BODY.obj().height(height);
    // A scroll set next is clamped to the range that height gives.
    list().update_layout();

    // Every row binds again; the entries it pointed at may be gone.
    ROW_S.set([RowS { vindex: -2, index: -1, hist: -1 }; POOL]);
    EMPTY.obj().hidden(total != 0);
    pull_update(|p| p.on = false);
}

/// Puts the list at `scroll`, within what it can reach.
fn scroll_to(scroll: i32, anim: bool) {
    list().scroll_to_y(scroll.clamp(0, scroll_max()), anim);
}

fn rebuild() {
    layout();
    // Opened on Now playing: the top may be days ago.
    scroll_to(now_top(), false);
    window_update();
    mode_show();
}

/// The pointer scrolling the list, if one is: a throw runs from the
/// animation timer, where there is no active input device.
fn scrolling_indev() -> *mut lv_indev_t {
    let l = list().raw();
    pointers().find(|i| unsafe { lv_indev_get_scroll_obj(*i) } == l).unwrap_or(ptr::null_mut())
}

/// Back to Now playing, for a pull that did not go far enough.
fn pull_spring_back(indev: *mut lv_indev_t) {
    pull_update(|p| {
        p.on = false;
        p.adjusting = true;
    });
    if !indev.is_null() {
        // The throw would go on carrying the list the other way.
        unsafe { lv_indev_reset(indev, list().raw()) };
    }
    scroll_to(now_top(), true);
    pull_update(|p| p.adjusting = false);
}

/// While the finger drags the list above Now playing, it gets a part of the
/// movement; past PULL_OPEN_PX it moves freely. After the lift a list still
/// above Now playing goes back.
fn pull_follow() {
    let indev = scrolling_indev();
    if indev.is_null() {
        return;
    }
    let anchor = now_top();
    let scroll = scroll_y();
    if unsafe { lv_indev_get_state(indev) } != LV_INDEV_STATE_PRESSED {
        if scroll < anchor {
            pull_spring_back(indev);
        }
        return;
    }
    let mut p = PULL.get();
    p.natural += scroll - p.last;
    let mut wanted = p.natural;
    if wanted < anchor {
        wanted = anchor - (anchor - wanted) * PULL_NUM / PULL_DEN;
    }
    if anchor - wanted >= PULL_OPEN_PX {
        p.on = false; // through: from here the list follows the finger
    }
    p.last = wanted;
    PULL.set(Pull { adjusting: wanted != scroll, ..p });
    if wanted != scroll {
        unsafe { lv_obj_scroll_by_raw(list().raw(), 0, scroll - wanted) };
        pull_update(|p| p.adjusting = false);
    }
}

fn scrolled(e: Event) {
    if PULL.get().adjusting {
        return;
    }
    let code = e.code();
    if code == LV_EVENT_RELEASED {
        // Let go short of the history: back now, before a throw carries on.
        if PULL.get().on && scroll_y() < now_top() {
            pull_spring_back(scrolling_indev());
        }
        return;
    }
    if code == LV_EVENT_SCROLL_BEGIN {
        // A drag starting at or below Now playing meets the pull.
        let indev = scrolling_indev();
        if !indev.is_null() {
            // A finger on the list stops a spring back under way.
            pull_update(|p| p.adjusting = true);
            lv::anim_delete(list(), None);
            pull_update(|p| p.adjusting = false);
        }
        let scroll = scroll_y();
        pull_update(|p| {
            p.on = !indev.is_null() && HIST_COUNT.get() > 0 && scroll >= now_top();
            p.natural = scroll;
            p.last = scroll;
        });
        return;
    }
    if code == LV_EVENT_SCROLL_END {
        if PULL.get().on && scroll_y() < now_top() {
            pull_spring_back(ptr::null_mut());
        }
        pull_update(|p| p.on = false);
        return;
    }
    if PULL.get().on {
        pull_follow();
    }
    window_update();
}

/// The track changed under the page. Showing, the one left joins the
/// history and a list resting on Now playing follows; otherwise only the
/// marks are repainted.
pub fn notify_now_playing() {
    let showing = LIST.get().is_some() && screens::QUEUE.get() == Some(lv::screen_active());
    if !showing {
        (0..POOL).for_each(paint_mark);
        return;
    }
    let total = TOTAL.get();
    let anchor = now_top();
    let scroll = scroll_y();
    layout();
    if TOTAL.get() != total {
        // Entries came or went: choices and the carried row point elsewhere.
        drag_end(false);
        mode_set(Mode::Idle);
    } else if chosen(CURRENT.get()) {
        // The track playing cannot be chosen.
        CHOSEN.with(|c| c[CURRENT.get() as usize] = false);
        CHOSEN_COUNT.set(CHOSEN_COUNT.get() - 1);
    }
    if (scroll - anchor).abs() <= 1 {
        scroll_to(now_top(), true);
    } else if scroll > scroll_max() {
        scroll_to(scroll, false);
    }
    window_update();
    mode_show();
}

// ---------------------------------------------------------------------------
// Carrying a row: by its grip while reordering, or out of the history after a
// long press. Either way it can only go down after the track playing.
// ---------------------------------------------------------------------------

/// The accent rule in front of `before`, on the canvas so it scrolls.
fn drop_line_show(before: i32) {
    let line = DROP_LINE.get().unwrap_or_else(|| {
        let body = BODY.obj();
        let l = Obj::new_obj(body);
        l.ignore_layout(true);
        l.scrollable(false);
        l.clickable(false);
        l.style_border_width(0, 0);
        l.style_shadow_width(0, 0);
        l.style_pad_all(0, 0);
        l.add_style(&STYLE_ACCENT_BG, 0);
        l.style_radius(2, 0);
        l.size(body.get_width(), 4);
        DROP_LINE.set(Some(l));
        l
    });
    line.pos(0, row_y(before) - ROW_GAP / 2 - 2);
    line.hidden(false);
    line.move_foreground();
}

/// Puts the copy where the finger holds it; the difference is read back, so
/// nothing here has to know the parent's insets.
fn ghost_follow(p: (i32, i32)) {
    let Some(g) = GHOST.get() else { return };
    let here = g.coords();
    let grab = DRAG.get().grab;
    g.pos(g.get_x() + (p.0 - grab.0) - here.x1, g.get_y() + (p.1 - grab.1) - here.y1);
}

fn drag_start(i: usize, held: Obj, p: (i32, i32)) {
    let (Some(w), s) = (rw(i), rs(i)) else { return };
    let area = w.button.coords();
    let by_row = held == w.button;
    DRAG.set(Drag {
        active: true,
        moved: false,
        by_row,
        from: s.index,
        hist_id: if s.hist >= 0 { hist_id(s.hist) } else { -1 },
        target: -1,
        held: Some(held),
        start: p,
        grab: (p.0 - area.x1, p.1 - area.y1),
    });
    if by_row {
        // The drag that follows the long press carries the row, not the list.
        held.scroll_chain_ver(false);
        held.remove_state(LV_STATE_PRESSED);
    }

    // A copy on the layer above the list: the canvas clips the row.
    let ghost = Obj::new_obj(DRAG_LAYER.obj());
    ghost.size(area.x2 - area.x1 + 1, ROW_HEIGHT);
    ghost.add_style(&STYLE_CARD, 0);
    ghost.style_radius(12, 0);
    ghost.style_border_width(2, 0);
    ghost.style_border_color(theme::theme().accent, 0);
    ghost.style_shadow_width(0, 0);
    ghost.style_pad_all(8, 0);
    ghost.style_pad_column(14, 0);
    ghost.scrollable(false);
    ghost.clickable(false);
    ghost.flex_flow(LV_FLEX_FLOW_ROW);
    ghost.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    let glyph = |g: &'static Icon, size: i32| {
        let o = Obj::image(ghost);
        o.size(size, size);
        o.inner_align(LV_IMAGE_ALIGN_CENTER);
        o.src(&**g);
        o.add_style(&STYLE_ICON, 0);
        o.style_image_recolor_opa(OPA_COVER, 0);
    };
    glyph(&ICON_MUSIC2, THUMB_SIZE);
    let label = Obj::label(ghost);
    label.text(&w.label.get_text());
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    label.height(32);
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    if !by_row {
        glyph(&ICON_GRIP, GRIP_SIZE);
    }
    GHOST.set(Some(ghost));
    ghost_follow(p);
    paint_rows();
}

/// The file of a history entry, if it is still there; says so when not.
fn history_path(id: i64) -> Option<String> {
    let path = library::history_entry(id).map(|(p, _)| p).filter(|p| std::path::Path::new(p).exists());
    if path.is_none() {
        toast::error("history_track_gone");
    }
    path
}

/// Lets go of the row. With `drop` it goes where the rule was, if the finger
/// went anywhere and the queue is still the one the drag began on.
fn drag_end(drop: bool) {
    let d = DRAG.get();
    if !d.active {
        return;
    }
    DRAG.set(Drag { active: false, ..d });
    if d.by_row {
        if let Some(h) = d.held {
            h.scroll_chain_ver(true);
        }
        if !drop {
            // Let go with the finger still down: the rest of the press must
            // neither play the row nor become the swipe back.
            for i in pointers() {
                unsafe { lv_indev_wait_release(i) };
            }
        }
    }
    if let Some(g) = GHOST.replace(None) {
        g.delete();
    }
    if let Some(l) = DROP_LINE.get() {
        l.hidden(true);
    }
    paint_rows();

    let current = playlist::current_index().map_or(-1, |c| c as i32);
    if !drop || !d.moved || d.target < 0 || playlist::count() as i32 != TOTAL.get() || current != CURRENT.get() {
        return;
    }
    let scroll = scroll_y();
    let revision = playlist::revision();
    if d.from >= 0 {
        let to = if d.target > d.from { d.target - 1 } else { d.target };
        if to == d.from {
            return;
        }
        playlist::move_entry(d.from as usize, to as usize);
    } else {
        let Some(path) = history_path(d.hist_id) else { return };
        playlist::insert_at(&path, d.target as usize);
    }
    if playlist::revision() != revision {
        // Written down now: the mirror on disk is otherwise refreshed only
        // when a track loads.
        device_state::queue_changed();
    }
    // Only what is to play changed: the page stays where it is.
    layout();
    scroll_to(scroll, false);
    window_update();
    mode_show();
}

/// Follows the finger: the copy, the list at either edge, and the rule.
fn drag_follow(p: (i32, i32)) {
    let mut d = DRAG.get();
    if (p.1 - d.start.1).abs() > DROP_MIN_TRAVEL || (p.0 - d.start.0).abs() > DROP_MIN_TRAVEL {
        d.moved = true;
        DRAG.set(d);
    }

    // Not before the finger has moved: a row picked up near an edge would set
    // the list going at once.
    let view = list().coords();
    let step = if !d.moved {
        0
    } else if p.1 < view.y1 + EDGE_PX {
        -EDGE_STEP
    } else if p.1 > view.y2 - EDGE_PX {
        EDGE_STEP
    } else {
        0
    };
    if step != 0 {
        let scroll = scroll_y();
        let wanted = (scroll + step).clamp(0, scroll_max());
        if wanted != scroll {
            list().scroll_to_y(wanted, false);
        }
    }
    ghost_follow(p);

    // The position in front of which it would go, counted from the middle of
    // each row to play. Over the history or the top half of the track playing
    // there is nowhere.
    let y = p.1 - BODY.obj().coords().y1;
    let upcoming = now_top() + HEADER_H;
    let mut target = -1;
    if y >= upcoming + ROW_PITCH / 2 {
        target = (CURRENT.get() + (y - upcoming + ROW_PITCH / 2) / ROW_PITCH).min(TOTAL.get());
    }
    // Where the row already is is not a move.
    if d.from >= 0 && (target == d.from || target == d.from + 1) {
        target = -1;
    }
    DRAG.set(Drag { target, ..DRAG.get() });
    if target >= 0 && d.moved {
        drop_line_show(target);
    } else if let Some(l) = DROP_LINE.get() {
        l.hidden(true);
    }
}

fn drag_event(e: Event) {
    let code = e.code();
    let target = e.current_target();
    if code == LV_EVENT_PRESSED && MODE.get() == Mode::Reorder && !DRAG.get().active {
        // A grip, taken hold of.
        let row = (0..POOL).find(|i| {
            let s = rs(*i);
            rw(*i).is_some_and(|w| w.grip == target) && s.index > CURRENT.get() && s.index < TOTAL.get()
        });
        if let Some(i) = row {
            drag_start(i, target, active_point().unwrap_or((0, 0)));
        }
        return;
    }
    let d = DRAG.get();
    if !d.active || d.held != Some(target) {
        return;
    }
    if code == LV_EVENT_PRESSING {
        // The swipe back must not see a carried row go sideways.
        e.stop_bubbling();
        if let Some(p) = active_point() {
            drag_follow(p);
        }
    } else if code == LV_EVENT_RELEASED {
        // A row carried by itself is let go of as if tapped; the click follows.
        DROP_GUARD.set(d.by_row);
        drag_end(true);
    } else if code == LV_EVENT_PRESS_LOST {
        drag_end(false);
    }
}

fn row_long_pressed(e: Event) {
    if player::sheet_drag_active() || switcher::back_drag_active() || DRAG.get().active {
        return;
    }
    let button = e.current_target();
    let Some(i) = row_of(button) else { return };
    // Only a history row is picked up; elsewhere a long press is a slow tap.
    if rs(i).hist < 0 || TOTAL.get() <= 0 || MODE.get() == Mode::Select {
        return;
    }
    if let Some(p) = active_point() {
        drag_start(i, button, p);
    }
}

fn remove_clicked() {
    if MODE.get() != Mode::Select || CHOSEN_COUNT.get() == 0 {
        return;
    }
    let indices: Vec<usize> = CHOSEN.with(|c| c.iter().enumerate().filter(|(_, on)| **on).map(|(i, _)| i).collect());
    mode_set(Mode::Idle);
    if !playlist::remove(&indices) {
        return;
    }
    device_state::queue_changed();
    toast::success("queue_tracks_removed");
    // Only what is to play can go: the page stays where it is.
    let scroll = scroll_y();
    layout();
    scroll_to(scroll, false);
    window_update();
    mode_show();
}

fn row_clicked(e: Event) {
    if DROP_GUARD.replace(false) {
        return;
    }
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let Some(i) = row_of(e.current_target()) else { return };
    match MODE.get() {
        Mode::Select => return selection_toggle(i),
        Mode::Reorder => return, // being arranged, not played
        Mode::Idle => {}
    }
    let s = rs(i);
    let mut index = s.index;
    if s.hist >= 0 {
        // A history entry plays from the queue, right after the track playing,
        // so what was coming still comes after it.
        let Some(path) = history_path(hist_id(s.hist)) else { return };
        index = if TOTAL.get() > 0 { CURRENT.get() + 1 } else { 0 };
        if !playlist::insert_at(&path, index as usize) {
            return;
        }
    }
    if index >= 0 && device_state::play_queue_index(index as usize) {
        player::refresh_now_playing();
        if let Some(p) = screens::PLAYER.get() {
            switcher::switch_screen(p);
        }
    }
}

fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let icon = Obj::image(b);
    icon.src(&**glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    icon.center();
    b.hidden(true);
    b
}

fn header(body: Obj, tag: &str) -> Obj {
    let l = Obj::label(body);
    l.text(&tr(tag));
    l.add_style(&STYLE_TEXT, 0);
    l.style_text_font(font::ui22_bold(), 0);
    l.pos(4, 10);
    l.hidden(true);
    l
}

pub(super) fn build(cfg: &GuiConfig) {
    CFG.with(|c| *c = Some(cfg.clone()));
    let screen = screens::QUEUE.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    TITLE.set(Some(settingsrow::title(screen, cfg, "trackmenu_queue")));
    // Two pairs in the same two places: the ways in, and choosing.
    REORDER_BTN.set(Some(corner_button(screen, cfg, 0, &ICON_ARROW_DOWN_UP, || {
        drag_end(false);
        mode_set(if MODE.get() == Mode::Reorder { Mode::Idle } else { Mode::Reorder });
    })));
    SELECT_BTN.set(Some(corner_button(screen, cfg, 1, &ICON_SELECT_MODE, || {
        if MODE.get() == Mode::Idle {
            selection_start();
        }
    })));
    CLOSE_BTN.set(Some(corner_button(screen, cfg, 0, &ICON_CLOSE, || mode_set(Mode::Idle))));
    REMOVE_BTN.set(Some(corner_button(screen, cfg, 1, &ICON_TRASH, remove_clicked)));

    let top = settingsrow::content_top(cfg);
    let width = cfg.screen_width - 2 * cfg.padding;
    VIEW_H.set(cfg.screen_height - top);

    let list = Obj::new_obj(screen);
    list.size(cfg.screen_width, VIEW_H.get());
    list.align(LV_ALIGN_TOP_LEFT, 0, top);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    for code in [LV_EVENT_SCROLL_BEGIN, LV_EVENT_SCROLL, LV_EVENT_SCROLL_END, LV_EVENT_RELEASED] {
        list.on(code, scrolled);
    }
    LIST.set(Some(list));

    let body = Obj::new_obj(list);
    body.width(width);
    body.height(ROW_PITCH);
    body.pos(0, 0);
    body.style_bg_opa(OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    body.event_bubble(true);
    BODY.set(Some(body));

    HIST_HEADER.set(Some(header(body, "queue_history")));
    NOW_HEADER.set(Some(header(body, "queue_now_playing")));
    let mut seps = [None; SEP_POOL];
    for s in seps.iter_mut() {
        let l = Obj::label(body);
        l.add_style(&STYLE_TEXT_DIM, 0);
        l.style_text_font(font::ui18(), 0);
        l.x(4);
        l.hidden(true);
        *s = Some(l);
    }
    SEP_LABELS.set(seps);
    SEP_BOUND.set([-1; SEP_POOL]);

    let empty = Obj::label(list);
    empty.text(&tr("trackmenu_queue_empty"));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, 72);
    empty.hidden(true);
    EMPTY.set(Some(empty));

    let mut rows = [None; POOL];
    for r in rows.iter_mut() {
        let button = Obj::button(body);
        button.size(width, ROW_HEIGHT);
        button.x(0);
        button.add_style(&STYLE_CARD, 0);
        button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        button.style_radius(12, 0);
        button.style_border_width(0, 0);
        button.style_shadow_width(0, 0);
        button.style_pad_all(8, 0);
        button.style_pad_column(14, 0);
        button.hidden(true);
        button.event_bubble(true);
        button.on(LV_EVENT_PRESSED, |_| DROP_GUARD.set(false));
        button.on(LV_EVENT_CLICKED, row_clicked);
        button.on(LV_EVENT_LONG_PRESSED, row_long_pressed);
        for code in [LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
            button.on(code, drag_event);
        }
        button.flex_flow(LV_FLEX_FLOW_ROW);
        button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let icon = Obj::image(button);
        icon.size(THUMB_SIZE, THUMB_SIZE);
        icon.inner_align(LV_IMAGE_ALIGN_CENTER);

        let label = Obj::label(button);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.height(32);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);

        let check = Obj::image(button);
        check.src(&*ICON_CHECK);
        check.add_style(&STYLE_ICON, 0);
        check.style_image_recolor_opa(OPA_COVER, 0);
        check.clickable(false);
        check.hidden(true);

        // The handle while reordering: a drag starting on it carries the
        // row, not the list.
        let grip = Obj::new_obj(button);
        grip.size(GRIP_SIZE, GRIP_SIZE);
        grip.style_bg_opa(OPA_TRANSP, 0);
        grip.style_border_width(0, 0);
        grip.style_pad_all(0, 0);
        grip.scrollable(false);
        grip.clickable(true);
        grip.scroll_chain_ver(false);
        grip.scroll_chain_hor(false);
        let gi = Obj::image(grip);
        gi.src(&*ICON_GRIP);
        gi.add_style(&STYLE_ICON, 0);
        gi.style_image_recolor_opa(OPA_COVER, 0);
        gi.center();
        for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
            grip.on(code, drag_event);
        }
        grip.hidden(true);
        *r = Some(RowW { button, icon, label, check, grip });
    }
    ROW_W.set(rows);
    ROW_S.set([ROW_NONE; POOL]);

    // Over everything and transparent to the finger: only the copy of a
    // carried row is ever on it.
    let layer = Obj::new_obj(screen);
    layer.size(lv::pct(100), lv::pct(100));
    layer.pos(0, 0);
    layer.style_bg_opa(OPA_TRANSP, 0);
    layer.style_border_width(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.clickable(false);
    layer.ignore_layout(true);
    DRAG_LAYER.set(Some(layer));

    // No player-sheet swipe on the queue: it slid the player over the list.
    switcher::attach_back_gesture(Some(list));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| rebuild());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        drag_end(false);
        mode_set(Mode::Idle);
    });
}

#[cfg(test)]
mod tests {
    use super::file_title;

    #[test]
    fn titles() {
        assert_eq!(file_title("/mnt/sd_0/Music/01 Song.flac"), "01 Song");
        assert_eq!(file_title("noext"), "noext");
    }
}
