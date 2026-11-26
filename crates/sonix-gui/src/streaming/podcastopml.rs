//! `src/gui/streaming/podcastopml.c`: following podcasts from an OPML file,
//! and writing the followed ones to one.
//!
//! Import looks for .opml files in the card's root and in its Podcast folder,
//! the same two places the playlist import looks. Each feed in the chosen file
//! is looked up in the catalogue by its address, and the ones it has can be
//! followed in one go. The file itself is never changed.
//!
//! Export writes the followed podcasts to <card>/Podcast/Sonix.opml, for
//! another app or another player.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef};
use crate::lv::{OPA_40, OPA_60, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{theme, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::device::system::storage;
use sonix_system::net::wifi;
use sonix_system::streaming::opml::{self, OpmlFeed};
use sonix_system::streaming::podcast::{self, Feed};
use sonix_system::streaming::{podcastdl, podcastrss, podcastsubs};
use std::sync::atomic::{AtomicU32, Ordering};

const FEED_ROW_HEIGHT: i32 = 80;
const EXPORT_NAME: &str = "Sonix.opml";
const GREEN: u32 = 0x57c26a;
const AMBER: u32 = 0xe8a33d;
const RED: u32 = 0xff7b72;

static FILES_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static FILES_LIST: Ui<Option<Obj>> = Ui::new(None);
static FILES_EMPTY: Ui<Option<Obj>> = Ui::new(None);

static FEEDS_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static FEEDS_LIST: Ui<Option<Obj>> = Ui::new(None);
static FEEDS_FILE_LABEL: Ui<Option<Obj>> = Ui::new(None);
static FEEDS_COUNT_LABEL: Ui<Option<Obj>> = Ui::new(None);
static FEEDS_STATUS: Ui<Option<Obj>> = Ui::new(None);
static FEEDS_NOTE: Ui<Option<Obj>> = Ui::new(None);
static FOLLOW_BTN: Ui<Option<Obj>> = Ui::new(None);
static FOLLOW_LABEL: Ui<Option<Obj>> = Ui::new(None);

static RESULT_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static RESULT_LIST: Ui<Option<Obj>> = Ui::new(None);

static FILES: UiRef<Vec<String>> = UiRef::new(Vec::new());
static CHOSEN_FILE: UiRef<String> = UiRef::new(String::new());

// ---------------------------------------------------------------------------
// the feeds of the chosen file, and where each one stands
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Looking,
    Found,   // in the catalogue or read from the feed, and not followed yet
    Already, // followed already
    Missing, // the catalogue does not have it
    Failed,  // the catalogue could not be asked
}

#[derive(Clone)]
struct Row {
    source: OpmlFeed,
    found: Feed,
    state: State,
    from_feed: bool, // not in the catalogue: read from the feed itself
    checked: bool,
    row: Option<Obj>,
    bx: Option<Obj>,
    tick: Option<Obj>,
    status: Option<Obj>,
}

impl Row {
    fn new(source: OpmlFeed, state: State) -> Row {
        Row { source, found: Feed::default(), state, from_feed: false, checked: false, row: None, bx: None, tick: None, status: None }
    }
}

static FEEDS: UiRef<Vec<Row>> = UiRef::new(Vec::new());
static LOOKED_AT: Ui<usize> = Ui::new(0);

// Bumped whenever the list is replaced or left: a lookup still running for the
// old one sees it and stops.
static LOOKUP_GENERATION: AtomicU32 = AtomicU32::new(0);

fn network_up() -> bool {
    if cfg!(test) {
        return true;
    }
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// "Podcast/" or the card's root -- where on the card the file is, as the user
/// put it there.
fn file_place(path: &str, root: Option<&str>) -> String {
    let rest = match root {
        Some(r) if !r.is_empty() && path.starts_with(r) && path.len() > r.len() => &path[r.len() + 1..],
        _ => path,
    };
    match rest.rfind('/') {
        Some(slash) => format!("{}/", &rest[..slash]),
        None => tr("podcast_card_root"),
    }
}

fn place_of(path: &str) -> String {
    file_place(path, storage::sd_root().as_deref())
}

fn count_checked(rows: &[Row]) -> usize {
    rows.iter().filter(|r| r.checked && r.state == State::Found).count()
}

fn paint_feed(f: &Row) {
    let (Some(row), Some(bx), Some(tick), Some(status)) = (f.row, f.bx, f.tick, f.status) else { return };
    const STATUS: [&str; 5] =
        ["podcast_opml_looking", "podcast_opml_found", "podcast_opml_already", "podcast_opml_missing", "podcast_opml_failed"];
    let from_feed = f.state == State::Found && f.from_feed;
    status.text(&tr(if from_feed { "podcast_opml_from_feed" } else { STATUS[f.state as usize] }));
    let color = match f.state {
        State::Found => lv::hex(GREEN),
        State::Missing => lv::hex(AMBER),
        State::Failed => lv::hex(RED),
        _ => theme().text_secondary,
    };
    status.style_text_color(color, 0);

    let usable = f.state == State::Found;
    let filled = (f.checked && usable) || f.state == State::Already;
    bx.style_bg_opa(if filled { OPA_COVER } else { OPA_TRANSP }, 0);
    bx.style_bg_color(if f.state == State::Already { theme().surface_pressed } else { theme().accent }, 0);
    bx.style_border_width(if filled { 0 } else { 2 }, 0);
    tick.hidden(!filled);
    row.style_opa(if usable || f.state == State::Looking { OPA_COVER } else { OPA_60 }, 0);
}

fn paint_totals() {
    let (checked, total) = FEEDS.with(|f| (count_checked(f), f.len()));
    let looked = LOOKED_AT.get();
    let status = FEEDS_STATUS.obj();
    if looked < total {
        status.text(&trf("podcast_opml_looking_count", &[&looked, &total]));
    } else {
        status.text(&trf("podcast_opml_to_follow", &[&checked, &total]));
    }
    FOLLOW_LABEL.obj().text(&if checked == 1 { tr("podcast_opml_follow_one") } else { trf("podcast_opml_follow_n", &[&checked]) });
    let btn = FOLLOW_BTN.obj();
    btn.set_state(LV_STATE_DISABLED, checked == 0);
    btn.style_bg_opa(if checked > 0 { OPA_COVER } else { OPA_40 }, 0);
}

// ---------------------------------------------------------------------------
// asking the catalogue, one feed at a time
// ---------------------------------------------------------------------------

/// podcast::feed_by_url's answer as the C had it: 1 found, 0 missing, -1 failed,
/// 2 for a feed read directly.
fn answer(generation: u32, index: usize, result: i32, found: Feed) {
    if generation != LOOKUP_GENERATION.load(Ordering::SeqCst) {
        return;
    }
    let followed = result > 0 && podcastsubs::is_followed(found.id);
    let row = FEEDS.with(|rows| {
        let f = rows.get_mut(index)?;
        if result > 0 {
            f.found = found;
            f.from_feed = result == 2;
            f.state = if followed { State::Already } else { State::Found };
            f.checked = !followed;
        } else {
            f.state = if result == 0 { State::Missing } else { State::Failed };
            f.checked = false;
        }
        Some(f.clone())
    });
    if let Some(row) = row {
        LOOKED_AT.set(LOOKED_AT.get() + 1);
        paint_feed(&row);
        paint_totals();
    }
}

fn lookup_start() {
    let jobs: Vec<(usize, String)> = FEEDS.with(|rows| {
        rows.iter().enumerate().filter(|(_, r)| r.state == State::Looking).map(|(i, r)| (i, r.source.url.clone())).collect()
    });
    let generation = LOOKUP_GENERATION.load(Ordering::SeqCst);
    let _ = std::thread::Builder::new().name("podcast opml".into()).spawn(move || {
        thread::be_background(Some("podcast opml"));
        for (index, url) in jobs {
            if generation != LOOKUP_GENERATION.load(Ordering::SeqCst) {
                break;
            }
            let (mut result, mut found) = match podcast::feed_by_url(&url) {
                Ok(Some(f)) => (1, f),
                Ok(None) => (0, Feed::default()),
                Err(()) => (-1, Feed::default()),
            };
            // Not in the catalogue, or the catalogue out of reach: the feed itself.
            if result <= 0 {
                if let Some(f) = podcastrss::read_feed(&url) {
                    result = 2;
                    found = f;
                }
            }
            gui::post(move || answer(generation, index, result, found));
        }
    });
}

fn lookup_stop() {
    LOOKUP_GENERATION.fetch_add(1, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// the feeds page
// ---------------------------------------------------------------------------

fn feed_clicked(i: usize) {
    if switcher::back_drag_active() {
        return;
    }
    let row = FEEDS.with(|rows| {
        let f = rows.get_mut(i).filter(|f| f.state == State::Found)?;
        f.checked = !f.checked;
        Some(f.clone())
    });
    if let Some(row) = row {
        paint_feed(&row);
        paint_totals();
    }
}

fn card_row(parent: Obj) -> Obj {
    let row = Obj::button(parent);
    row.size(lv::pct(100), FEED_ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_column(14, 0);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.event_bubble(true);
    row
}

fn text_column(parent: Obj, gap: i32) -> Obj {
    let texts = Obj::new_obj(parent);
    texts.remove_style_all();
    texts.flex_grow(1);
    texts.height(lv::SIZE_CONTENT);
    texts.style_pad_row(gap, 0);
    texts.event_bubble(true);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);
    texts
}

fn make_feed_row(i: usize, title_text: &str) -> (Obj, Obj, Obj, Obj) {
    let row = card_row(FEEDS_LIST.obj());
    row.on(LV_EVENT_CLICKED, move |_| feed_clicked(i));

    let bx = Obj::new_obj(row);
    bx.remove_style_all();
    bx.size(30, 30);
    bx.style_radius(8, 0);
    bx.style_border_color(theme().text_secondary, 0);
    bx.style_border_width(2, 0);
    bx.scrollable(false);
    bx.event_bubble(true);
    let tick = Obj::image(bx);
    tick.src(&*ICON_CHECK_SMALL);
    tick.style_image_recolor(lv::WHITE, 0);
    tick.style_image_recolor_opa(OPA_COVER, 0);
    tick.center();
    tick.event_bubble(true);

    let texts = text_column(row, 4);
    let title = Obj::label(texts);
    title.text(title_text);
    title.long_mode(LV_LABEL_LONG_MODE_DOTS);
    title.width(lv::pct(100));
    title.height(font::ui22().line_height());
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui22(), 0);

    let status = Obj::label(texts);
    status.long_mode(LV_LABEL_LONG_MODE_DOTS);
    status.width(lv::pct(100));
    status.style_text_font(font::ui18(), 0);
    (row, bx, tick, status)
}

fn feeds_free() {
    lookup_stop();
    FEEDS.with(|f| f.clear());
    LOOKED_AT.set(0);
}

fn feeds_fill() {
    FEEDS_LIST.obj().clean();
    feeds_free();

    let chosen = CHOSEN_FILE.with(|c| c.clone());
    FEEDS_FILE_LABEL.obj().text(file_name(&chosen));
    let place = place_of(&chosen);

    let read = opml::read(&chosen, opml::MAX_FEEDS);
    let rows: Vec<Row> = read
        .iter()
        .flatten()
        .map(|s| {
            // Followed already by this address: no need to ask.
            let state = if podcastsubs::is_followed_url(&s.url) { State::Already } else { State::Looking };
            Row::new(s.clone(), state)
        })
        .collect();
    let count = rows.len();
    FEEDS.with(|f| *f = rows);
    FEEDS_COUNT_LABEL.obj().text(&trf("podcast_opml_place_count", &[&place, &count]));

    let configured = podcast::configured();
    let online = configured && network_up();
    let (note, status, follow) = (FEEDS_NOTE.obj(), FEEDS_STATUS.obj(), FOLLOW_BTN.obj());
    if read.is_none() || count == 0 || !online {
        let why = if read.is_none() {
            "podcast_opml_unreadable"
        } else if count == 0 {
            "podcast_opml_no_feeds"
        } else if !configured {
            "api_keys_unavailable"
        } else {
            "enable_wi_fi_first"
        };
        note.text(&tr(why));
        note.hidden(false);
        status.hidden(true);
        follow.hidden(true);
        return;
    }
    note.hidden(true);
    status.hidden(false);
    follow.hidden(false);

    let mut looked = 0;
    for i in 0..count {
        let Some((title, state)) = FEEDS.with(|f| f.get(i).map(|r| (r.source.title.clone(), r.state))) else { break };
        let (row, bx, tick, st) = make_feed_row(i, &title);
        let painted = FEEDS.with(|f| {
            let r = f.get_mut(i)?;
            (r.row, r.bx, r.tick, r.status) = (Some(row), Some(bx), Some(tick), Some(st));
            Some(r.clone())
        });
        if let Some(r) = painted {
            paint_feed(&r);
        }
        if state != State::Looking {
            looked += 1;
        }
    }
    LOOKED_AT.set(looked);
    // Room under the last row for the button floating over it.
    let spacer = Obj::new_obj(FEEDS_LIST.obj());
    spacer.remove_style_all();
    spacer.size(1, 70);
    paint_totals();
    lookup_start();
}

// ---------------------------------------------------------------------------
// following, and the report
// ---------------------------------------------------------------------------

#[derive(Default, Debug, PartialEq)]
struct Tally {
    chosen: Vec<Feed>,
    already: usize,
    missing: usize,
    failed: usize,
    skipped: usize,
    missing_names: String,
}

fn tally(rows: &[Row]) -> Tally {
    let mut t = Tally::default();
    for f in rows {
        match f.state {
            State::Found if f.checked => {
                let mut feed = f.found.clone();
                // The address the user subscribed with, when the catalogue had
                // none of its own to give.
                if feed.url.is_empty() {
                    feed.url = f.source.url.clone();
                }
                t.chosen.push(feed);
            }
            State::Found => t.skipped += 1,
            State::Already => t.already += 1,
            State::Missing => {
                t.missing += 1;
                if t.missing_names.len() < 400 {
                    if !t.missing_names.is_empty() {
                        t.missing_names.push_str(", ");
                    }
                    t.missing_names.push_str(&f.source.title);
                }
            }
            State::Looking | State::Failed => t.failed += 1,
        }
    }
    // The oldest first, so the list reads in the file's order once each lands on
    // top of the one before.
    t.chosen.reverse();
    t
}

/// A card with a name and a number. Built here rather than with
/// settingsrow::add(), whose rows are meant to live for the whole run: this
/// list is rebuilt at every import.
fn result_line(name: &str, count: usize, color: lv_color_t) -> Option<Obj> {
    if count == 0 {
        return None;
    }
    let row = Obj::new_obj(RESULT_LIST.obj());
    row.size(lv::pct(100), 72);
    row.add_style(&STYLE_CARD, 0);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(20, 0);
    row.scrollable(false);
    row.event_bubble(true);
    let label = Obj::label(row);
    label.text(&tr(name));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui22(), 0);
    label.align(LV_ALIGN_LEFT_MID, 0, 0);
    let value = Obj::label(row);
    value.text(&count.to_string());
    value.style_text_color(color, 0);
    value.style_text_font(font::ui22(), 0);
    value.align(LV_ALIGN_RIGHT_MID, 0, 0);
    Some(row)
}

fn dim_note(parent: Obj, text: &str) {
    let l = Obj::label(parent);
    l.text(text);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui18(), 0);
}

fn follow() {
    let t = FEEDS.with(|f| if count_checked(f) == 0 { None } else { Some(tally(f)) });
    let Some(t) = t else { return };
    lookup_stop();
    let n = t.chosen.len();
    let added = podcastsubs::follow_batch(&t.chosen);

    let list = RESULT_LIST.obj();
    list.clean();
    let head = Obj::new_obj(list);
    head.remove_style_all();
    head.size(lv::pct(100), lv::SIZE_CONTENT);
    head.style_pad_ver(10, 0);
    head.style_pad_row(10, 0);
    head.flex_flow(LV_FLEX_FLOW_COLUMN);
    head.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    let icon = Obj::image(head);
    icon.src(if added > 0 { &*ICON_CIRCLE_CHECK } else { &*ICON_CIRCLE_ALERT });
    icon.style_image_recolor(lv::hex(if added > 0 { GREEN } else { AMBER }), 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    let big = Obj::label(head);
    big.text(&if added == 1 { tr("podcast_opml_followed_one") } else { trf("podcast_opml_followed_n", &[&added]) });
    big.add_style(&STYLE_TEXT, 0);
    big.style_text_font(font::ui28(), 0);
    let from = Obj::label(head);
    let chosen = CHOSEN_FILE.with(|c| c.clone());
    from.text(&trf("podcast_opml_from_file", &[&file_name(&chosen)]));
    from.add_style(&STYLE_TEXT_DIM, 0);
    from.style_text_font(font::ui20(), 0);

    result_line("podcast_opml_result_already", t.already, theme().text_secondary);
    if result_line("podcast_opml_result_missing", t.missing, lv::hex(AMBER)).is_some() && !t.missing_names.is_empty() {
        dim_note(list, &t.missing_names);
    }
    result_line("podcast_opml_result_failed", t.failed, lv::hex(RED));
    result_line("podcast_opml_result_skipped", t.skipped, theme().text_secondary);
    if added < n {
        // The list was full: podcastsubs::MAX.
        dim_note(list, &trf("podcast_opml_list_full", &[&(n - added), &podcastsubs::MAX]));
    }
    let open = Obj::button(list);
    open.size(lv::pct(100), 60);
    open.style_radius(RADIUS_CIRCLE, 0);
    open.style_shadow_width(0, 0);
    open.style_border_width(0, 0);
    open.add_style(&STYLE_ACCENT_BG, 0);
    open.style_margin_top(10, 0);
    // TEMPORARY until podcastpage lands: podcastpage_open_followed() is not
    // ported yet; going back is the nearest thing.
    open.on(LV_EVENT_CLICKED, |_| switcher::back());
    let open_label = Obj::label(open);
    open_label.text(&tr("podcast_opml_open_followed"));
    open_label.style_text_font(font::ui22(), 0);
    open_label.style_text_color(lv::WHITE, 0);
    open_label.center();

    switcher::switch_screen(RESULT_SCREEN.obj());
}

// ---------------------------------------------------------------------------
// the files
// ---------------------------------------------------------------------------

fn open_file(path: &str) {
    CHOSEN_FILE.with(|c| *c = path.to_string());
    switcher::switch_screen(FEEDS_SCREEN.obj());
}

fn file_clicked(i: usize) {
    if switcher::back_drag_active() {
        return;
    }
    if let Some(path) = FILES.with(|f| f.get(i).cloned()) {
        open_file(&path);
    }
}

fn find_files() -> Vec<String> {
    opml::find_files(&storage::sd_root().unwrap_or_default(), opml::MAX_FILES)
}

fn files_fill() {
    let list = FILES_LIST.obj();
    list.clean();
    let files = find_files();
    for (i, path) in files.iter().enumerate() {
        let row = card_row(list);
        row.on(LV_EVENT_CLICKED, move |_| file_clicked(i));

        let icon = Obj::image(row);
        icon.src(&*ICON_FILE_DOWN);
        icon.add_style(&STYLE_ICON, 0);
        icon.event_bubble(true);

        let texts = text_column(row, 4);
        let name = Obj::label(texts);
        name.text(file_name(path));
        name.long_mode(LV_LABEL_LONG_MODE_DOTS);
        name.width(lv::pct(100));
        name.add_style(&STYLE_TEXT, 0);
        name.style_text_font(font::ui22(), 0);
        let place = Obj::label(texts);
        place.text(&place_of(path));
        place.add_style(&STYLE_TEXT_DIM, 0);
        place.style_text_font(font::ui18(), 0);
    }
    FILES_EMPTY.obj().hidden(!files.is_empty());
    FILES.with(|f| *f = files);
}

/// Opens the import: straight on the file when there is only one.
pub fn open_import() {
    let files = find_files();
    let only = (files.len() == 1).then(|| files[0].clone());
    FILES.with(|f| *f = files);
    match only {
        Some(path) => open_file(&path),
        None => switcher::switch_screen(FILES_SCREEN.obj()),
    }
}

// ---------------------------------------------------------------------------
// export
// ---------------------------------------------------------------------------

// The followed podcasts are written as they are on the card. Those followed
// before Sonix kept their feed's address are asked of the catalogue first,
// when it can be reached, one request each, with a busy toast meanwhile.
static EXPORT_BUSY: Ui<bool> = Ui::new(false);

fn export_write() {
    let root = podcastdl::root();
    if root.is_empty() {
        toast::error("sd_card_missing");
        return;
    }
    let subs = podcastsubs::list();
    let total = subs.len();
    if total == 0 {
        confirm::notice("podcast_opml_export", Some("podcast_none_followed"));
        return;
    }
    let out: Vec<OpmlFeed> =
        subs.iter().filter(|s| !s.url.is_empty()).map(|s| OpmlFeed { title: s.title.clone(), url: s.url.clone() }).collect();
    let n = out.len();
    if n == 0 {
        confirm::notice("podcast_opml_export", Some("podcast_opml_export_no_urls"));
        return;
    }
    let _ = std::fs::create_dir_all(&root);
    if !opml::write(&format!("{root}/{EXPORT_NAME}"), &out) {
        toast::error("card_write_failed");
        return;
    }
    let shown = format!("{}/{EXPORT_NAME}", podcastdl::FOLDER);
    let message = if n == total && n == 1 {
        trf("podcast_opml_exported_one", &[&shown])
    } else if n == total {
        trf("podcast_opml_exported", &[&n, &shown])
    } else {
        trf("podcast_opml_exported_some", &[&n, &shown, &(total - n)])
    };
    confirm::notice("podcast_opml_export", Some(&message));
}

/// Writes the export and says how it went.
pub fn export() {
    if EXPORT_BUSY.get() {
        return;
    }
    if !podcastdl::root().is_empty() && podcastsubs::count() > 0 && podcast::configured() && network_up() {
        let ids = podcastsubs::missing_urls(podcastsubs::MAX);
        if !ids.is_empty() {
            let spawned = std::thread::Builder::new().name("opml export".into()).spawn(move || {
                thread::be_background(Some("opml export"));
                for id in ids {
                    if let Some(url) = podcast::feed(id).map(|f| f.url).filter(|u| !u.is_empty()) {
                        gui::post(move || podcastsubs::set_url(id, &url));
                    }
                }
                // After the addresses: the posts are taken in the order they were made.
                gui::post(|| {
                    EXPORT_BUSY.set(false);
                    toast::busy_end();
                    export_write();
                });
            });
            if spawned.is_ok() {
                EXPORT_BUSY.set(true);
                toast::busy("loading");
                return;
            }
        }
    }
    export_write();
}

// ---------------------------------------------------------------------------
// building
// ---------------------------------------------------------------------------

fn centred_note(parent: Obj) -> Obj {
    let label = Obj::label(parent);
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.width(lv::pct(100));
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui22(), 0);
    label.style_pad_top(40, 0);
    label
}

/// The page's screen, once built: the list of files to import from.
pub fn screen() -> Option<Obj> {
    FILES_SCREEN.get()
}

pub fn init(cfg: &GuiConfig) {
    let files_screen = Obj::screen();
    let files_list = settingsrow::page(files_screen, cfg, "podcast_opml_import");
    files_list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    let files_empty = Obj::label(files_screen);
    files_empty.text(&tr("podcast_opml_no_files"));
    files_empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    files_empty.width(cfg.screen_width - 4 * cfg.padding);
    files_empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    files_empty.add_style(&STYLE_TEXT_DIM, 0);
    files_empty.style_text_font(font::ui22(), 0);
    files_empty.align(LV_ALIGN_TOP_MID, 0, settingsrow::content_top(cfg) + 100);
    files_empty.hidden(true);
    switcher::attach_back_gesture(Some(files_screen));
    files_screen.on(LV_EVENT_SCREEN_LOADED, |_| files_fill());
    FILES_SCREEN.set(Some(files_screen));
    FILES_LIST.set(Some(files_list));
    FILES_EMPTY.set(Some(files_empty));

    let feeds_screen = Obj::screen();
    let feeds_list = settingsrow::page(feeds_screen, cfg, "podcast_opml_import");
    feeds_list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    // The file, as a card above the list. Built in the screen rather than the
    // list, which is emptied at every fill.
    let top = settingsrow::content_top(cfg);
    let chip = Obj::new_obj(feeds_screen);
    chip.size(cfg.screen_width - 2 * cfg.padding, 74);
    chip.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    chip.add_style(&STYLE_CARD, 0);
    chip.style_radius(12, 0);
    chip.style_border_width(0, 0);
    chip.style_shadow_width(0, 0);
    chip.style_pad_hor(16, 0);
    chip.style_pad_column(12, 0);
    chip.scrollable(false);
    chip.flex_flow(LV_FLEX_FLOW_ROW);
    chip.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    let chip_icon = Obj::image(chip);
    chip_icon.src(&*ICON_FILE_DOWN);
    chip_icon.add_style(&STYLE_ICON, 0);
    let chip_texts = text_column(chip, 2);
    let file_label = Obj::label(chip_texts);
    file_label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    file_label.width(lv::pct(100));
    file_label.add_style(&STYLE_TEXT, 0);
    file_label.style_text_font(font::ui22(), 0);
    let count_label = Obj::label(chip_texts);
    count_label.add_style(&STYLE_TEXT_DIM, 0);
    count_label.style_text_font(font::ui18(), 0);

    let status = Obj::label(feeds_screen);
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui18(), 0);
    status.align(LV_ALIGN_TOP_LEFT, cfg.padding + 4, top + 84);

    // The list starts under the file and the count.
    let list_top = top + 116;
    feeds_list.size(lv::pct(100), cfg.screen_height - list_top);
    feeds_list.align(LV_ALIGN_TOP_LEFT, 0, list_top);

    let note = centred_note(feeds_screen);
    note.width(cfg.screen_width - 4 * cfg.padding);
    note.align(LV_ALIGN_TOP_MID, 0, top + 90);
    note.hidden(true);

    let follow_btn = Obj::button(feeds_screen);
    follow_btn.size(cfg.screen_width - 2 * cfg.padding, 60);
    follow_btn.align(LV_ALIGN_BOTTOM_MID, 0, -cfg.padding);
    follow_btn.style_radius(RADIUS_CIRCLE, 0);
    follow_btn.style_shadow_width(0, 0);
    follow_btn.style_border_width(0, 0);
    follow_btn.add_style(&STYLE_ACCENT_BG, 0);
    follow_btn.on(LV_EVENT_CLICKED, |_| follow());
    let follow_label = Obj::label(follow_btn);
    follow_label.text("");
    follow_label.style_text_font(font::ui22(), 0);
    follow_label.style_text_color(lv::WHITE, 0);
    follow_label.center();

    switcher::attach_back_gesture(Some(feeds_screen));
    feeds_screen.on(LV_EVENT_SCREEN_LOADED, |_| feeds_fill());
    // Going on to the report keeps nothing running: the answers are in.
    feeds_screen.on(LV_EVENT_SCREEN_UNLOADED, |_| lookup_stop());
    FEEDS_SCREEN.set(Some(feeds_screen));
    FEEDS_LIST.set(Some(feeds_list));
    FEEDS_FILE_LABEL.set(Some(file_label));
    FEEDS_COUNT_LABEL.set(Some(count_label));
    FEEDS_STATUS.set(Some(status));
    FEEDS_NOTE.set(Some(note));
    FOLLOW_BTN.set(Some(follow_btn));
    FOLLOW_LABEL.set(Some(follow_label));

    let result_screen = Obj::screen();
    let result_list = settingsrow::page(result_screen, cfg, "podcast_opml_import");
    result_list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    switcher::attach_back_gesture(Some(result_screen));
    RESULT_SCREEN.set(Some(result_screen));
    RESULT_LIST.set(Some(result_list));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(title: &str, url: &str, state: State, checked: bool) -> Row {
        let mut r = Row::new(OpmlFeed { title: title.into(), url: url.into() }, state);
        r.checked = checked;
        r.found.title = title.into();
        r
    }

    #[test]
    fn place_and_name() {
        assert_eq!(file_name("/sd/Podcast/a.opml"), "a.opml");
        assert_eq!(file_place("/sd/Podcast/a.opml", Some("/sd")), "Podcast/");
        assert_eq!(file_place("/sd/x/y/a.opml", Some("/sd")), "x/y/");
    }

    #[test]
    fn tally_counts_and_orders() {
        let rows = vec![
            row("A", "u1", State::Found, true),
            row("B", "u2", State::Found, false),
            row("C", "u3", State::Already, false),
            row("D", "u4", State::Missing, false),
            row("E", "u5", State::Missing, false),
            row("F", "u6", State::Failed, false),
            row("G", "u7", State::Found, true),
        ];
        assert_eq!(count_checked(&rows), 2);
        let t = tally(&rows);
        assert_eq!(t.chosen.iter().map(|f| f.title.as_str()).collect::<Vec<_>>(), ["G", "A"]);
        assert_eq!(t.chosen[0].url, "u7"); // the file's address when the catalogue had none
        assert_eq!((t.already, t.missing, t.failed, t.skipped), (1, 2, 1, 1));
        assert_eq!(t.missing_names, "D, E");
    }

    #[test]
    fn smoke() {
        crate::testutil::with_lvgl(|| {
            let cfg = GuiConfig { screen_width: 480, screen_height: 800, padding: 16, top_bar_height: 40, sd_root_path: String::new() };
            init(&cfg);
            let s = screen().expect("built");
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            FEEDS_SCREEN.obj().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        });
    }
}
