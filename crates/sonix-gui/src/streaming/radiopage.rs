//! Internet radio (radiopage.c): the hub (Language / Country / Genre, with the
//! starred stations, the recently played, radio.txt and the search on the
//! corner buttons), the list page all of those open, and the search page.
//!
//! The Wi-Fi rule is the transfer page's, minus the part about staying open:
//! nothing can be browsed or played without a connection, and the page says
//! so and offers the way to the Wi-Fi settings. Once a station is playing the
//! page is free to be left -- the stream belongs to the player, not to this
//! screen.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, OPA_50, OPA_60, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::azindex::{self, AzIndex};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, pagetimer, settingsrow, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::library::library::{index_letter_of_key, index_slot, sort_key, INDEX_BUCKETS as BUCKETS};
use sonix_system::streaming::radio::{self, Browse, JobState, Station, Term, CUSTOM_MAX, PAGE_SIZE};

// The list is windowed like every other long list here: a fixed pool of row
// widgets rides the scroll position. Two hundred stations is well past the
// point where building a widget per entry is felt on this hardware.
const ROW_HEIGHT: i32 = 100;
const ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const ROW_RADIUS: i32 = 12;
const POOL: usize = 10;
const POLL_MS: u32 = 300;

// The mark on the loaded station, as the track lists draw it on the track
// that is playing.
const PLAYMARK_WIDTH: i32 = 6;
const PLAYMARK_HEIGHT: i32 = 52;
const PLAYMARK_INSET: i32 = 4; // from the row's left edge
const ROW_PAD_HOR: i32 = 14;

// radio.txt's headings: a line of dim text over the first station of each
// group, in the gap the group's rows are pushed down by. Only that list has
// them, so only that list's rows are placed from a table rather than at a
// fixed pitch.
const HEADING_HEIGHT: i32 = 56;

// Four pages held at once. A country can hold thousands of stations, so the
// list is paged rather than capped: the next hundred are asked for when the
// user scrolls near the bottom. Four hundred rows is not a ceiling anyone
// reaches by dragging a finger.
const MAX_HELD: usize = 4 * PAGE_SIZE;
const MAX_TERMS: usize = 300;

/// What the list page is showing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Languages, countries or genres.
    Terms,
    /// The stations under one of those, or a search's hits.
    Stations,
    Favourites,
    Recent,
    /// The stations written down in radio.txt.
    Custom,
}

impl Mode {
    /// The three that come from the card rather than from the directory: no
    /// request is in flight for them, and they are reloaded rather than polled.
    fn stored(self) -> bool {
        matches!(self, Mode::Favourites | Mode::Recent | Mode::Custom)
    }
}

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    name: Obj,
    /// The line under the name, on station rows,
    detail: Obj,
    /// ...the stream's quality badge on it,
    quality: Obj,
    /// ...and the country code, on a search's hits.
    code: Obj,
    chevron: Obj,
    /// The ellipsis, on the favourites list only.
    menu_btn: Obj,
    /// The accent bar on the station that is loaded.
    playmark: Obj,
}

struct State {
    mode: Mode,
    browse: Browse,
    terms: Vec<Term>,
    stations: Vec<Station>,
    // What the current station list is, so the next page can be asked for.
    /// The term, or the search text.
    page_value: String,
    page_is_search: bool,
    /// Where the next page starts, in the server's terms.
    page_offset: usize,
    /// The last page came back full: there may be more.
    page_more: bool,
    /// A page is in flight...
    page_loading: bool,
    /// ...and it is a continuation, not a fresh list.
    page_append: bool,
    // The back step inside the page. Entering a category fills the list with
    // stations without changing screen, so as far as the global history is
    // concerned nothing happened, and the chevron would leave for the hub
    // instead of returning to the category list. Same arrangement as the
    // Qobuz, Tidal and podcast lists: a guard that consumes the step inside
    // the page, plus its peek for the swipe.
    stations_from_terms: bool,
    terms_title: String,
    last_job_serial: u32,
    /// The radio.txt line the rows were last marked for.
    marked_custom: Option<usize>,
    /// The station the other lists were last marked for: its uuid, or its
    /// address when it has none. Empty when no station is loaded.
    marked_station: String,
    custom_row_y: Vec<i32>,
    custom_list_height: i32,
    heading_labels: Vec<Obj>,
    row_index: [i32; POOL],
    /// The favourite the menu is for: the uuid rather than the row index, since
    /// the confirmation runs after the card has closed, and by then the list
    /// may have been rebuilt underneath it.
    menu_uuid: String,
    menu_name: String,
}

static ST: UiRef<State> = UiRef::new(State {
    mode: Mode::Terms,
    browse: Browse::Languages,
    terms: Vec::new(),
    stations: Vec::new(),
    page_value: String::new(),
    page_is_search: false,
    page_offset: 0,
    page_more: false,
    page_loading: false,
    page_append: false,
    stations_from_terms: false,
    terms_title: String::new(),
    last_job_serial: 0,
    marked_custom: None,
    marked_station: String::new(),
    custom_row_y: Vec::new(),
    custom_list_height: 0,
    heading_labels: Vec::new(),
    row_index: [-1; POOL],
    menu_uuid: String::new(),
    menu_name: String::new(),
});

static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);

// --- the hub ---
static HUB_CONTAINER: Ui<Option<Obj>> = Ui::new(None);
static HUB_WIFI_WARNING: Ui<Option<Obj>> = Ui::new(None);
static HUB_WIFI_ROW: Ui<Option<Obj>> = Ui::new(None);
static HUB_BROWSE: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static HUB_CORNER: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]); // favourites, recent, custom, search

// --- the search page ---
static SEARCH_FIELD: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_KB: Ui<Option<Keyboard>> = Ui::new(None);

// --- the list ---
static LIST_VIEW: Ui<Option<Obj>> = Ui::new(None);
static LIST_BODY: Ui<Option<Obj>> = Ui::new(None);
/// "Loading...", "Nothing here", the error.
static LIST_MESSAGE: Ui<Option<Obj>> = Ui::new(None);
static LIST_TITLE: Ui<Option<Obj>> = Ui::new(None);
/// A-Z / Z-A, on the three category lists.
static SORT_BTN: Ui<Option<Obj>> = Ui::new(None);
static SORT_ICON: Ui<Option<Obj>> = Ui::new(None);
/// The letters down the right edge, same lists.
static LIST_INDEX: Ui<Option<AzIndex>> = Ui::new(None);
static ROWS: Ui<[Option<RowW>; POOL]> = Ui::new([None; POOL]);

/// The hub.
pub fn screen() -> Option<Obj> {
    screens::RADIOPAGE.get()
}
/// The list page every entry of the hub opens.
pub fn list_screen() -> Option<Obj> {
    screens::RADIOLIST.get()
}
/// The search page.
pub fn search_screen() -> Option<Obj> {
    screens::RADIOSEARCH.get()
}

fn wifi_is_connected() -> bool {
    #[cfg(target_arch = "mips")]
    {
        use sonix_system::net::wifi;
        let s = wifi::status();
        s.state == wifi::State::Connected && !s.ip.is_empty()
    }
    // The simulator runs on a machine with a network and no wlan0 to ask
    // about, so the gate would be permanently shut and the page untestable.
    #[cfg(not(target_arch = "mips"))]
    true
}

fn hide(o: Option<Obj>) {
    if let Some(o) = o {
        o.hidden(true);
    }
}
fn show(o: Option<Obj>) {
    if let Some(o) = o {
        o.hidden(false);
    }
}

fn switch_to(s: Option<Obj>) {
    if let Some(s) = s {
        switcher::switch_screen(s);
    }
}

// ---------------------------------------------------------------------------
// the list page
// ---------------------------------------------------------------------------

fn list_count() -> usize {
    ST.with(|s| if s.mode == Mode::Terms { s.terms.len() } else { s.stations.len() })
}

fn set_message(text: Option<&str>) {
    let Some(m) = LIST_MESSAGE.get() else { return };
    match text {
        Some(t) if !t.is_empty() => {
            m.text(&tr(t));
            m.hidden(false);
        }
        _ => m.hidden(true),
    }
}

// ---------------------------------------------------------------------------
// The quality badge
//
// One glyph in four colours, from what the directory says the stream is: MP3
// or AAC, and a low or a high bitrate. High starts at 192 kbps for MP3 and at
// 160 for AAC, which holds as much at a lower rate. A station whose codec is
// something else, or whose bitrate the directory does not know, wears none: a
// colour that means "unknown" would sit on most of the rows and say nothing.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Quality {
    Mp3Low = 0,
    Mp3High,
    AacLow,
    AacHigh,
}

// Light theme, then dark: the same four, a step lighter on the dark cards.
const QUALITY_COLOURS: [[u32; 4]; 2] = [[0xC47A5A, 0x6A9B78, 0xB56F7C, 0x5B9696], [0xD99A7A, 0x82B894, 0xD18A98, 0x78B5B5]];

/// Whether `codec` names AAC in any of the directory's spellings: "AAC",
/// "AAC+", "aac", "HE-AAC".
fn codec_is_aac(codec: &str) -> bool {
    codec.to_ascii_lowercase().contains("aac")
}

fn station_quality(s: &Station) -> Option<Quality> {
    if s.bitrate <= 0 {
        return None;
    }
    if s.codec.len() >= 3 && s.codec[..3].eq_ignore_ascii_case("mp3") {
        return Some(if s.bitrate >= 192 { Quality::Mp3High } else { Quality::Mp3Low });
    }
    if codec_is_aac(&s.codec) {
        return Some(if s.bitrate >= 160 { Quality::AacHigh } else { Quality::AacLow });
    }
    None
}

// ---------------------------------------------------------------------------
// The category lists in order
//
// Languages, countries and genres are listed alphabetically, either way round,
// in the music library's own collation: accents folded, a leading article
// skipped when the library skips them. The letters of the A-Z strip come from
// the same collation, so each points at the rows it names.
// ---------------------------------------------------------------------------

fn browse_bit(kind: Browse) -> i64 {
    1 << (kind as i64)
}

/// Which of the three lists run Z-A, one bit per Browse, kept across restarts
/// like the track lists' direction.
fn terms_desc(kind: Browse) -> bool {
    config::main().get_int("radio", "sort_desc", 0) & browse_bit(kind) != 0
}

fn terms_set_desc(kind: Browse, desc: bool) {
    let mut c = config::main();
    let mask = c.get_int("radio", "sort_desc", 0);
    c.set_int("radio", "sort_desc", if desc { mask | browse_bit(kind) } else { mask & !browse_bit(kind) });
    c.save();
}

/// Puts `terms` in order and says where each letter of the strip starts (-1
/// for a letter with no rows).
fn order_terms(terms: &mut Vec<Term>, desc: bool) -> [i32; BUCKETS] {
    let keys: Vec<String> = terms.iter().map(|t| sort_key(&t.label)).collect();
    let mut order: Vec<usize> = (0..terms.len()).collect();
    order.sort_by(|&x, &y| keys[x].cmp(&keys[y]).then(x.cmp(&y)));
    if desc {
        order.reverse();
    }
    let mut first = [-1i32; BUCKETS];
    let mut sorted = Vec::with_capacity(terms.len());
    for (i, &from) in order.iter().enumerate() {
        sorted.push(terms[from].clone());
        // The first row of a letter is where it starts reading down, whichever
        // way round the list runs.
        let bucket = index_slot(index_letter_of_key(&keys[from])).min(BUCKETS - 1);
        if first[bucket] < 0 {
            first[bucket] = i as i32;
        }
    }
    *terms = sorted;
    first
}

fn terms_sort() {
    let (kind, n) = ST.with(|s| (s.browse, s.terms.len()));
    let desc = terms_desc(kind);
    let first = ST.with(|s| order_terms(&mut s.terms, desc));
    azindex::set_rows(LIST_INDEX.get(), Some(&first), n, desc);
}

/// The corner button and the strip belong to the category lists only: a list
/// of stations is in the directory's order, most played first, and has no
/// letters to jump between.
fn sort_button_update() {
    let Some(btn) = SORT_BTN.get() else { return };
    let (mode, kind) = ST.with(|s| (s.mode, s.browse));
    if mode == Mode::Terms {
        if let Some(i) = SORT_ICON.get() {
            i.src(if terms_desc(kind) { &*ICON_SORT_ZA } else { &*ICON_SORT_AZ });
        }
        btn.hidden(false);
    } else {
        btn.hidden(true);
        azindex::set_rows(LIST_INDEX.get(), None, 0, false);
    }
}

fn station_key(s: &Station) -> &str {
    if s.uuid.is_empty() {
        &s.url
    } else {
        &s.uuid
    }
}

/// Reads which station is loaded, playing or stopped. True when the answer
/// differs from the one the rows were marked with.
fn marked_station_update() -> bool {
    let key = current_station().map(|s| station_key(&s).to_string()).unwrap_or_default();
    ST.with(|s| {
        if s.marked_station == key {
            return false;
        }
        s.marked_station = key;
        true
    })
}

#[cfg(target_os = "linux")]
fn current_station() -> Option<Station> {
    radio::current_station()
}
#[cfg(not(target_os = "linux"))]
fn current_station() -> Option<Station> {
    None
}

/// radio.txt marks its line by position, since the same address can be
/// written down twice; every other list marks the station by who it is, so
/// the one playing is found again in a search, in the starred and in the
/// recent alike.
fn row_update_playmark(i: usize) {
    let Some(row) = ROWS.get()[i] else { return };
    let marked = ST.with(|s| {
        let index = s.row_index[i];
        let count = if s.mode == Mode::Terms { s.terms.len() } else { s.stations.len() };
        if index < 0 || index as usize >= count {
            return false;
        }
        match s.mode {
            Mode::Custom => s.marked_custom == Some(index as usize),
            Mode::Terms => false,
            _ => !s.marked_station.is_empty() && station_key(&s.stations[index as usize]) == s.marked_station,
        }
    });
    row.playmark.hidden(!marked);
}

fn has_headings(s: &State) -> bool {
    s.mode == Mode::Custom && !s.custom_row_y.is_empty() && s.heading_labels.len() > 0
}

fn row_y(s: &State, index: usize) -> i32 {
    if has_headings(s) && index < s.custom_row_y.len() {
        return s.custom_row_y[index];
    }
    index as i32 * ROW_PITCH
}

fn list_height(s: &State, count: usize) -> i32 {
    if has_headings(s) {
        return s.custom_list_height;
    }
    if count > 0 {
        count as i32 * ROW_PITCH
    } else {
        ROW_PITCH
    }
}

/// The headings of radio.txt, made again with the list. The labels belong to
/// this list alone, so any other list clears them.
fn headings_layout() {
    let old = ST.with(|s| {
        s.custom_list_height = 0;
        s.custom_row_y.clear();
        std::mem::take(&mut s.heading_labels)
    });
    for l in old {
        l.delete();
    }
    let (mode, count) = ST.with(|s| (s.mode, s.stations.len()));
    if mode != Mode::Custom {
        return;
    }
    let Some(body) = LIST_BODY.get() else { return };
    let line = font::ui22().line_height();
    let width = body.get_style_width(LV_PART_MAIN);
    let mut y = 0;
    let mut labels = Vec::new();
    let mut row_y = Vec::new();
    for i in 0..count.min(CUSTOM_MAX) {
        if let Some(text) = radio::custom_heading(i) {
            let label = Obj::label(body);
            label.text(&text);
            label.long_mode(LV_LABEL_LONG_MODE_DOTS);
            label.width(width - 2 * ROW_PAD_HOR);
            label.add_style(&STYLE_TEXT_DIM, 0);
            label.style_text_font(font::ui22(), 0);
            // Close over its own rows rather than midway in the gap, so it
            // reads as their title and not as the previous group's last line.
            label.pos(ROW_PAD_HOR / 2, y + HEADING_HEIGHT - line - 10);
            label.clickable(false);
            labels.push(label);
            y += HEADING_HEIGHT;
        }
        row_y.push(y);
        y += ROW_PITCH;
    }
    ST.with(|s| {
        s.heading_labels = labels;
        s.custom_row_y = row_y;
        s.custom_list_height = if y > 0 { y } else { ROW_PITCH };
    });
}

/// What one row shows, read out of the state before any LVGL call.
enum Bind {
    None,
    Term { y: i32, label: String },
    Station { y: i32, name: String, quality: Option<Quality>, code: Option<String>, unplayable: bool, menu: bool },
}

fn row_bind(i: usize, index: i32) {
    let Some(row) = ROWS.get()[i] else { return };
    ST.with(|s| s.row_index[i] = index);
    row_update_playmark(i);

    let bind = ST.with(|s| {
        let count = if s.mode == Mode::Terms { s.terms.len() } else { s.stations.len() };
        if index < 0 || index as usize >= count {
            return Bind::None;
        }
        let idx = index as usize;
        let y = row_y(s, idx);
        if s.mode == Mode::Terms {
            return Bind::Term { y, label: s.terms[idx].label.clone() };
        }
        let st = &s.stations[idx];
        // On a search's hits the country code, since a search crosses every
        // country and the same name can be a station in three of them.
        let with_code = s.page_is_search && s.mode == Mode::Stations && !st.country.is_empty();
        Bind::Station {
            y,
            name: st.name.clone(),
            quality: station_quality(st),
            code: with_code.then(|| st.country.clone()),
            unplayable: radio::station_problem(st).is_some(),
            // The ellipsis is only on the favourites: it is the one list where
            // a row can be taken away, and a menu with nothing in it on the
            // others would be a button that does nothing.
            menu: s.mode == Mode::Favourites,
        }
    });

    match bind {
        Bind::None => row.button.hidden(true),
        Bind::Term { y, label } => {
            row.button.hidden(false);
            row.button.y(y);
            row.name.text(&label);
            row.detail.hidden(true);
            row.chevron.hidden(false);
            row.menu_btn.hidden(true);
            row.button.style_opa(OPA_COVER, 0);
        }
        Bind::Station { y, name, quality, code, unplayable, menu } => {
            row.button.hidden(false);
            row.button.y(y);
            row.name.text(&name);
            // Under the name: the quality badge, and the country code; the line
            // goes when there is neither.
            if let Some(q) = quality {
                let colour = QUALITY_COLOURS[theme::is_dark() as usize][q as usize];
                row.quality.style_image_recolor(lv::hex(colour), 0);
            }
            row.quality.hidden(quality.is_none());
            if let Some(c) = &code {
                row.code.text(c);
            }
            row.code.hidden(code.is_none());
            row.detail.hidden(quality.is_none() && code.is_none());
            // A station that cannot be played is drawn faint: still there,
            // still tappable (it says why), but plainly not one that will play.
            row.button.style_opa(if unplayable { OPA_50 } else { OPA_COVER }, 0);
            row.chevron.hidden(true);
            row.menu_btn.hidden(!menu);
        }
    }
}

/// `keep_scroll` tells a page appended to the bottom from a list replaced
/// outright: jumping back to the top after loading more would undo the scroll
/// that asked for it.
fn list_rebuild_keep(keep_scroll: bool) {
    let count = list_count();
    marked_station_update(); // the rows below are marked from it
    headings_layout();
    let h = ST.with(|s| list_height(s, count));
    if let Some(b) = LIST_BODY.get() {
        b.height(h);
    }
    if !keep_scroll {
        if let Some(v) = LIST_VIEW.get() {
            v.scroll_to_y(0, false);
        }
    }
    ST.with(|s| s.row_index = [-2; POOL]); // force every row to rebind
    list_window_update();
}

fn list_rebuild() {
    list_rebuild_keep(false);
}

fn list_window_update() {
    let Some(view) = LIST_VIEW.get() else { return };
    let count = list_count() as i32;
    if count <= 0 {
        (0..POOL).for_each(|i| row_bind(i, -1));
        return;
    }
    let scroll = view.scroll_y().max(0);
    let mut first = scroll / ROW_PITCH - 1;
    ST.with(|s| {
        if has_headings(s) {
            // The first row whose bottom is below the top of the view, and one
            // before it, as the fixed pitch would give.
            first = s.custom_row_y.iter().take_while(|&&y| y + ROW_HEIGHT <= scroll).count() as i32 - 1;
        }
    });
    if first + POOL as i32 > count {
        first = count - POOL as i32;
    }
    let first = first.max(0);
    for k in 0..POOL as i32 {
        let index = first + k;
        row_bind((index as usize) % POOL, if index < count { index } else { -1 });
    }
}

/// Asks for the next hundred. Called when the scroll comes within a screenful
/// of the bottom, and does nothing when there is nothing more to ask for.
fn list_load_more() {
    let req = ST.with(|s| {
        if s.page_loading || !s.page_more || s.mode != Mode::Stations {
            return None;
        }
        if s.stations.len() >= MAX_HELD {
            s.page_more = false;
            return None;
        }
        s.page_loading = true;
        s.page_append = true;
        s.last_job_serial = radio::job_serial();
        // page_offset, not the station count: the two drift apart as soon as
        // one station is dropped for being https-only, and asking from the
        // wrong place means rows repeated or skipped.
        Some((s.page_is_search, s.browse, s.page_value.clone(), s.page_offset))
    });
    match req {
        Some((true, _, v, off)) => radio::request_search(&v, off),
        Some((false, kind, v, off)) => radio::request_stations(kind, &v, off),
        None => {}
    }
}

fn list_scrolled() {
    // A sideways drag that is pulling the player in moves this list too, and
    // acting on that movement would ask the directory for another page every
    // time the user reached for the player.
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    list_window_update();
    let (mode, n) = ST.with(|s| (s.mode, s.stations.len() as i32));
    if mode == Mode::Terms {
        azindex::flash(LIST_INDEX.get());
    }
    // Within a screenful of the end is close enough: the request takes a
    // moment, and arriving at the last row to find the list simply stops is
    // exactly what this replaces.
    let Some(view) = LIST_VIEW.get() else { return };
    if view.scroll_y() + 2 * view.get_height() >= n * ROW_PITCH {
        list_load_more();
    }
}

fn row_clicked(i: usize) {
    // The release at the end of a sideways drag lands on whatever row the
    // finger happens to be over, so without this pulling the player in would
    // start that station.
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let index = ST.with(|s| s.row_index[i]);
    if index < 0 || index as usize >= list_count() {
        return;
    }
    let index = index as usize;

    if ST.with(|s| s.mode) == Mode::Terms {
        let title = LIST_TITLE.get();
        let old_title = title.map(|t| t.get_text()).unwrap_or_default();
        let (value, label, kind) = ST.with(|s| {
            let t = &s.terms[index];
            let r = (t.name.clone(), t.label.clone(), s.browse);
            s.terms_title = old_title;
            s.stations_from_terms = true;
            s.mode = Mode::Stations;
            s.stations.clear();
            s.terms.clear();
            s.page_is_search = false;
            s.page_offset = 0;
            s.page_more = false;
            s.page_append = false;
            s.page_loading = true;
            s.page_value = r.0.clone();
            r
        });
        if let Some(t) = title {
            t.text(&label);
        }
        sort_button_update();
        list_rebuild();
        set_message(Some("loading"));
        ST.with(|s| s.last_job_serial = radio::job_serial());
        radio::request_stations(kind, &value, 0);
        return;
    }

    let (station, mode) = ST.with(|s| (s.stations[index].clone(), s.mode));
    // A station that cannot be played says why, here, instead of being started
    // and failing silently.
    if let Some(problem) = radio::station_problem(&station) {
        gui::notify_popup(&problem);
        return;
    }
    // Otherwise start it and go to the player: connecting takes a moment, and
    // the player is where that moment is explained. The list goes with it, for
    // previous and next to walk; radio.txt has its own.
    if mode != Mode::Custom {
        let list = ST.with(|s| s.stations.clone());
        radio::set_list(&list);
    }
    if play(&station) {
        player::refresh_now_playing();
        player::sheet_open(true);
    } else {
        gui::notify_popup("radio_cannot_start_the_station");
    }
}

#[cfg(target_os = "linux")]
fn play(s: &Station) -> bool {
    radio::play(s)
}
#[cfg(not(target_os = "linux"))]
fn play(_: &Station) -> bool {
    false
}

// ---------------------------------------------------------------------------
// Removing a favourite
// ---------------------------------------------------------------------------

fn remove_confirmed() {
    let uuid = ST.with(|s| std::mem::take(&mut s.menu_uuid));
    if uuid.is_empty() {
        return;
    }
    radio::fav_remove(&uuid);
    if ST.with(|s| s.mode) == Mode::Favourites {
        list_reload_stored();
        list_rebuild();
        set_stored_message();
    }
    // The player's own star is about the same station.
    player::refresh_now_playing();
}

fn menu_clicked(i: usize, button: Obj) {
    let ok = ST.with(|s| {
        let index = s.row_index[i];
        if index < 0 || index as usize >= s.stations.len() {
            return false;
        }
        let st = &s.stations[index as usize];
        s.menu_uuid = st.uuid.clone();
        s.menu_name = st.name.clone();
        true
    });
    if !ok {
        return;
    }
    popover::show(
        button,
        &[Item::new("remove_from_favourites", || {
            let (uuid, name) = ST.with(|s| (s.menu_uuid.clone(), s.menu_name.clone()));
            if uuid.is_empty() {
                return;
            }
            confirm::show(Some("remove_from_favourites"), Some(&name), Some("remove"), Some(Box::new(remove_confirmed)));
        })],
    );
}

/// The lists that come out of the database or radio.txt rather than off the
/// network.
fn list_reload_stored() {
    let mode = ST.with(|s| s.mode);
    let n = match mode {
        Mode::Recent => radio::recent_count(),
        Mode::Custom => radio::custom_count(),
        _ => radio::fav_count(),
    }
    .min(MAX_HELD);
    let stations: Vec<Station> = (0..n)
        .filter_map(|i| match mode {
            Mode::Recent => radio::recent_get(i),
            Mode::Custom => radio::custom_get(i),
            _ => radio::fav_get(i),
        })
        .collect();
    let custom = if mode == Mode::Custom { radio::custom_current_index() } else { None };
    ST.with(|s| {
        s.terms.clear();
        s.stations = stations;
        if mode == Mode::Custom {
            s.marked_custom = custom;
        }
    });
}

// The tags live in an array rather than in the return statement so that
// tools/extract_strings.py can find them (its TABLES list): what a function
// returns is not something a call site can be read for, and a tag only named
// here would end up in no language file and be printed raw.
const STORED_EMPTY: [&str; 4] = ["radio_no_favourite_stations", "radio_recent_empty", "radio_custom_empty", "radio_custom_no_file"];

/// What an empty stored list should say.
fn stored_empty_message(mode: Mode) -> &'static str {
    match mode {
        Mode::Recent => STORED_EMPTY[1],
        // An empty list and a missing file are different problems and want
        // different sentences: one says the lines could not be read, the
        // other says where to put the file.
        Mode::Custom => STORED_EMPTY[if radio::custom_file_present() { 2 } else { 3 }],
        _ => STORED_EMPTY[0],
    }
}

fn set_stored_message() {
    let (mode, empty) = ST.with(|s| (s.mode, s.stations.is_empty()));
    set_message(if empty { Some(stored_empty_message(mode)) } else { None });
}

/// Watches the worker while a request is in flight.
fn list_poll() {
    if list_screen() != Some(lv::screen_active()) {
        return;
    }
    // The mark follows the station, which changes from the player and the
    // side keys as well as from here.
    let mode = ST.with(|s| s.mode);
    let remark = if mode == Mode::Custom {
        let now = radio::custom_current_index();
        ST.with(|s| std::mem::replace(&mut s.marked_custom, now) != now)
    } else {
        mode != Mode::Terms && marked_station_update()
    };
    if remark {
        (0..POOL).for_each(row_update_playmark);
    }
    if mode.stored() {
        return;
    }

    let serial = radio::job_serial();
    let appending = match ST.with(|s| {
        if serial == s.last_job_serial {
            return None;
        }
        s.last_job_serial = serial;
        let a = s.page_append;
        s.page_append = false;
        s.page_loading = false;
        Some(a)
    }) {
        Some(a) => a,
        None => return,
    };

    if radio::job_state() != JobState::Ok {
        ST.with(|s| s.page_more = false);
        if !appending {
            set_message(Some("radio_directory_unreachable"));
        }
        return;
    }

    if mode == Mode::Terms {
        let mut terms = radio::terms();
        terms.truncate(MAX_TERMS);
        let empty = terms.is_empty();
        ST.with(|s| {
            s.terms = terms;
            s.stations.clear();
            s.page_more = false;
        });
        terms_sort();
        list_rebuild();
        set_message(if empty { Some("nothing_to_show") } else { None });
        return;
    }

    let mut got = radio::stations();
    // Whether there is more is about what the server sent, not what survived
    // the filter: a full page with one https-only station in it comes back as
    // ninety-nine, and reading that as "the end" would stop the list there.
    let raw = radio::last_raw_count();
    let empty = ST.with(|s| {
        if !appending {
            s.stations.clear();
        }
        let room = (MAX_HELD - s.stations.len()).min(PAGE_SIZE);
        got.truncate(room);
        s.stations.append(&mut got);
        s.page_offset = if appending { s.page_offset } else { 0 } + raw;
        s.page_more = raw >= PAGE_SIZE && s.stations.len() < MAX_HELD;
        s.terms.clear();
        s.stations.is_empty()
    });
    list_rebuild_keep(appending);
    set_message(if empty { Some("radio_no_stations_found") } else { None });
}

fn list_loaded() {
    // The stored lists can change from the player while this page is closed:
    // the star adds and removes favourites, and every station played lands in
    // the recents.
    if ST.with(|s| s.mode).stored() {
        list_reload_stored();
        list_rebuild();
        set_stored_message();
    } else {
        list_window_update();
    }
}

fn sort_clicked() {
    let (mode, kind) = ST.with(|s| (s.mode, s.browse));
    if mode != Mode::Terms {
        return;
    }
    terms_set_desc(kind, !terms_desc(kind));
    sort_button_update();
    terms_sort();
    list_rebuild();
}

/// The badges' colours are hand-set per row, so a change of theme binds the
/// rows on screen again.
fn list_theme_refresh() {
    if LIST_BODY.get().is_some() {
        list_window_update();
    }
}

fn plain_button(parent: Obj, size: i32) -> Obj {
    let b = Obj::button(parent);
    b.size(size, size);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b
}

fn row_create(body: Obj, width: i32, i: usize) -> RowW {
    let button = Obj::button(body);
    button.size(width, ROW_HEIGHT);
    button.x(0);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.style_radius(ROW_RADIUS, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_hor(ROW_PAD_HOR, 0);
    button.style_pad_ver(10, 0);
    button.style_pad_column(14, 0);
    button.hidden(true);
    button.event_bubble(true);
    button.on(LV_EVENT_CLICKED, move |_| row_clicked(i));
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // The name, and under it the quality badge -- one small glyph, not the
    // codec and the bitrate spelled out -- with the country code beside it on
    // a search's hits. No icon in front: an identical note on every row says
    // nothing, and a station is recognised by its name.
    let text = Obj::new_obj(button);
    text.flex_grow(1);
    text.height(SIZE_CONTENT);
    text.style_bg_opa(OPA_TRANSP, 0);
    text.style_border_width(0, 0);
    text.style_pad_all(0, 0);
    text.scrollable(false);
    text.event_bubble(true);
    text.flex_flow(LV_FLEX_FLOW_COLUMN);
    text.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    text.style_pad_row(4, 0);

    let name = Obj::label(text);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.width(lv::pct(100));
    // One line, and the height is what says so: the dots only go in when the
    // wrapped text runs past the height it is given, so with the height left
    // to the content a long name would take as many lines as it needs.
    name.height(font::ui24().line_height());
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    let detail = Obj::new_obj(text);
    detail.remove_style_all();
    detail.size(lv::pct(100), SIZE_CONTENT);
    detail.flex_flow(LV_FLEX_FLOW_ROW);
    detail.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    detail.style_pad_column(8, 0);
    detail.scrollable(false);
    detail.clickable(false);
    detail.event_bubble(true);
    detail.hidden(true);

    // White, tinted per row with the colour of its quality.
    let quality = Obj::image(detail);
    quality.src(&*ICON_RADIO_QUALITY);
    quality.style_image_recolor_opa(OPA_COVER, 0);
    quality.clickable(false);
    quality.hidden(true);

    let code = Obj::label(detail);
    code.text("");
    code.add_style(&STYLE_TEXT_DIM, 0);
    code.style_text_font(font::ui20(), 0);
    code.hidden(true);

    let menu_btn = plain_button(button, 52);
    menu_btn.on(LV_EVENT_CLICKED, move |e| {
        e.stop_bubbling();
        if let Some(r) = ROWS.get()[i] {
            menu_clicked(i, r.menu_btn);
        }
    });
    menu_btn.hidden(true);
    let dots = Obj::image(menu_btn);
    dots.src(&*ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();

    let chevron = Obj::image(button);
    chevron.src(&*ICON_CHEVRON_RIGHT);
    chevron.add_style(&STYLE_ICON, 0);
    chevron.style_image_opa(OPA_60, 0);

    // Outside the flex layout, in the row's own left padding: it marks the
    // row without moving anything on it.
    let playmark = Obj::new_obj(button);
    playmark.add_flag(LV_OBJ_FLAG_IGNORE_LAYOUT);
    playmark.size(PLAYMARK_WIDTH, PLAYMARK_HEIGHT);
    playmark.align(LV_ALIGN_LEFT_MID, PLAYMARK_INSET - ROW_PAD_HOR, 0);
    playmark.add_style(&STYLE_ACCENT_BG, 0);
    playmark.style_radius(RADIUS_CIRCLE, 0);
    playmark.style_border_width(0, 0);
    playmark.style_shadow_width(0, 0);
    playmark.style_pad_all(0, 0);
    playmark.scrollable(false);
    playmark.clickable(false);
    playmark.hidden(true);

    RowW { button, name, detail, quality, code, chevron, menu_btn, playmark }
}

fn build_list_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    LIST_TITLE.set(Some(settingsrow::title(screen, cfg, "radio")));

    let content_top = settingsrow::content_top(cfg);
    let width = cfg.screen_width - 2 * cfg.padding;

    let view = Obj::new_obj(screen);
    view.size(cfg.screen_width, cfg.screen_height - content_top);
    view.align(LV_ALIGN_TOP_LEFT, 0, content_top);
    view.style_bg_opa(OPA_TRANSP, 0);
    view.style_border_width(0, 0);
    view.style_radius(0, 0);
    view.style_pad_hor(cfg.padding, 0);
    view.style_pad_ver(0, 0);
    view.scroll_dir(LV_DIR_VER);
    view.on(LV_EVENT_SCROLL, |_| list_scrolled());
    LIST_VIEW.set(Some(view));
    // The list is a page surface like any other: dragging left on it pulls the
    // player in. Attached to the list and not only to the screen behind it,
    // because the list covers the screen and would otherwise eat the drag.
    player::sheet_attach_drag(view, true);

    let body = Obj::new_obj(view);
    body.width(width);
    body.height(ROW_PITCH);
    body.pos(0, 0);
    body.style_bg_opa(OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    body.event_bubble(true);
    LIST_BODY.set(Some(body));

    let msg = Obj::label(view);
    msg.text("");
    msg.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    msg.add_style(&STYLE_TEXT_DIM, 0);
    msg.style_text_font(font::ui24(), 0);
    // Wrapped and inside the margins: a message long enough to explain where
    // to put a file runs off both edges of the screen otherwise.
    msg.long_mode(LV_LABEL_LONG_MODE_WRAP);
    msg.width(cfg.screen_width - 4 * cfg.padding);
    msg.align(LV_ALIGN_TOP_MID, 0, 120);
    msg.hidden(true);
    LIST_MESSAGE.set(Some(msg));

    let mut rows = [None; POOL];
    for (i, r) in rows.iter_mut().enumerate() {
        *r = Some(row_create(body, width, i));
    }
    ROWS.set(rows);

    // A-Z / Z-A in the corner the title leaves free, and the strip of letters
    // down the right edge: the category lists only (see sort_button_update).
    let sort = plain_button(screen, 56);
    sort.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    sort.on(LV_EVENT_CLICKED, |_| sort_clicked());
    sort.hidden(true);
    let icon = Obj::image(sort);
    icon.src(&*ICON_SORT_AZ);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    SORT_BTN.set(Some(sort));
    SORT_ICON.set(Some(icon));

    LIST_INDEX.set(azindex::create(screen, cfg, view, ROW_PITCH, Some(list_window_update)));

    switcher::attach_back_gesture(Some(view));
    switcher::set_back_guard(Some(screen), list_back_guard);
    switcher::set_back_guard_peek(Some(screen), list_back_has_step);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| list_loaded());

    let t = Timer::new(POLL_MS, |_| list_poll());
    pagetimer::bind(t, screen, None);
    theme::register_refresh(list_theme_refresh);
}

// ---------------------------------------------------------------------------
// the hub
// ---------------------------------------------------------------------------

/// The Music page's corner button, to the pixel: this page has to look like
/// that one, not like a cousin of it.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let button = plain_button(screen, 56);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    button.on(LV_EVENT_CLICKED, move |_| cb());
    let icon = Obj::image(button);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    button
}

fn list_back_has_step() -> bool {
    ST.with(|s| s.mode == Mode::Stations && s.stations_from_terms)
}

fn list_back_guard() -> bool {
    if !list_back_has_step() {
        return false; // leave the page, as usual
    }
    // Back to the category list that was entered from: the same request
    // open_browse makes, with the title that list had.
    let (title, kind) = ST.with(|s| {
        s.stations_from_terms = false;
        s.mode = Mode::Terms;
        s.terms.clear();
        s.stations.clear();
        s.page_more = false;
        s.page_loading = false;
        s.page_append = false;
        (s.terms_title.clone(), s.browse)
    });
    if let Some(t) = LIST_TITLE.get() {
        t.text(&title);
    }
    sort_button_update();
    list_rebuild();
    set_message(Some("loading"));
    ST.with(|s| s.last_job_serial = radio::job_serial());
    radio::request_terms(kind);
    true
}

fn open_browse(kind: Browse, title: &str) {
    ST.with(|s| {
        s.browse = kind;
        s.stations_from_terms = false;
        s.mode = Mode::Terms;
        s.terms.clear();
        s.stations.clear();
        s.page_more = false;
        s.page_loading = false;
        s.page_append = false;
    });
    if let Some(t) = LIST_TITLE.get() {
        t.text(&tr(title));
    }
    sort_button_update();
    list_rebuild();
    set_message(Some("loading"));
    ST.with(|s| s.last_job_serial = radio::job_serial());
    radio::request_terms(kind);
    switch_to(list_screen());
}

fn open_stored(mode: Mode, title: &str) {
    ST.with(|s| {
        s.stations_from_terms = false;
        s.mode = mode;
        s.page_more = false;
        s.page_loading = false;
        s.page_append = false;
    });
    if let Some(t) = LIST_TITLE.get() {
        t.text(&tr(title));
    }
    sort_button_update();
    list_reload_stored();
    list_rebuild();
    set_stored_message();
    switch_to(list_screen());
}

/// Shows or hides what needs a network, from whether there is one.
fn hub_refresh() {
    let connected = wifi_is_connected();
    for r in HUB_BROWSE.get().into_iter().flatten() {
        r.hidden(!connected);
    }
    // With no network the page is the notice and nothing else. The starred,
    // recent and radio.txt lists do not need the directory, but every station
    // in them is a stream: offering them over a page that says the Wi-Fi is
    // off leads to lists nothing in which can be played.
    for b in HUB_CORNER.get().into_iter().flatten() {
        b.hidden(!connected);
    }
    if connected {
        hide(HUB_WIFI_WARNING.get());
        hide(HUB_WIFI_ROW.get());
    } else {
        show(HUB_WIFI_WARNING.get());
        show(HUB_WIFI_ROW.get());
    }
    // The heading gets the width the buttons are not using.
    let (Some(screen), Some(cfg)) = (screen(), CFG.with(|c| c.clone())) else { return };
    settingsrow::title_corner_slots(settingsrow::page_title(screen), &cfg, if connected { 4 } else { 0 });
}

// ---------------------------------------------------------------------------
// the search page
//
// A field, the keyboard, and that is all: the hits are stations, and there is
// already a page that draws a list of stations. Pressing the magnifier asks
// the directory and hands the answer to it.
// ---------------------------------------------------------------------------

fn run_search() {
    let Some(field) = SEARCH_FIELD.get() else { return };
    let text = field.ta_get_text();
    if text.is_empty() {
        return;
    }
    ST.with(|s| {
        s.mode = Mode::Stations;
        s.stations_from_terms = false;
        s.terms.clear();
        s.stations.clear();
        s.page_is_search = true;
        s.page_offset = 0;
        s.page_more = false;
        s.page_append = false;
        s.page_loading = true;
        s.page_value = text.clone();
    });
    if let Some(t) = LIST_TITLE.get() {
        t.text(&text);
    }
    sort_button_update();
    list_rebuild();
    set_message(Some("loading"));
    ST.with(|s| s.last_job_serial = radio::job_serial());
    radio::request_search(&text, 0);
    switch_to(list_screen());
}

fn build_search_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "radio_search_radio");
    let top = settingsrow::content_top(cfg);

    let field = Obj::textarea(screen);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("radio_station_name"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    SEARCH_FIELD.set(Some(field));

    // 316 px is the other search page's keyboard height, and the two want to
    // be the same keyboard in the same place.
    SEARCH_KB.set(Some(keyboard::create(screen, cfg.screen_width, 316, field, Accept::Icon(&ICON_SEARCH), run_search)));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        // A fresh visit opens with the keyboard up and the caret in the field.
        if let Some(kb) = SEARCH_KB.get() {
            keyboard::reset(kb);
            keyboard::set_visible(kb, true);
        }
        if let Some(f) = SEARCH_FIELD.get() {
            f.add_state(LV_STATE_FOCUSED);
        }
    });
    switcher::attach_back_gesture(Some(screen));
}

pub fn init(cfg: &GuiConfig) {
    let (Some(hub), Some(list), Some(search)) = (screen(), list_screen(), search_screen()) else { return };
    CFG.with(|c| *c = Some(cfg.clone()));
    radio::init();

    let container = settingsrow::page(hub, cfg, "radio");
    HUB_CONTAINER.set(Some(container));
    settingsrow::title_corner_slots(settingsrow::page_title(hub), cfg, 3);
    // The drag towards the player. The screen already has it, but the
    // container sits on top and would take the gesture, so as on the Qobuz
    // pages it is attached to both.
    player::sheet_attach_drag(container, true);

    // Top right, in the corner every page of this player keeps its shortcuts:
    // the starred stations, the recently played to their left, radio.txt, and
    // the search. Same buttons, same order, same spacing as the Music page.
    HUB_CORNER.set([
        Some(corner_button(hub, cfg, 0, &ICON_STAR_CORNER, || open_stored(Mode::Favourites, "favourites"))),
        Some(corner_button(hub, cfg, 1, &ICON_RADIO_RECENT, || open_stored(Mode::Recent, "radio_recently_played"))),
        // The file is read again every time the page is opened, so a card
        // edited under the player shows what is on it now.
        Some(corner_button(hub, cfg, 2, &ICON_RADIO_CUSTOM, || {
            radio::custom_reload();
            open_stored(Mode::Custom, "radio_custom");
        })),
        Some(corner_button(hub, cfg, 3, &ICON_SEARCH, || {
            if let Some(f) = SEARCH_FIELD.get() {
                f.ta_text("");
            }
            switch_to(search_screen());
        })),
    ]);

    HUB_BROWSE.set([
        Some(settingsrow::add(container, "language", false, |_| open_browse(Browse::Languages, "language")).0),
        Some(settingsrow::add(container, "radio_country", false, |_| open_browse(Browse::Countries, "radio_country")).0),
        Some(settingsrow::add(container, "genre", false, |_| open_browse(Browse::Genres, "genre")).0),
    ]);

    // The same notice as the Wi-Fi transfer page: a centred message, and below
    // it the "Wi-Fi settings" row that leads to where it can be fixed.
    let warn = Obj::label(container);
    warn.text(&tr("enable_wi_fi_first"));
    warn.long_mode(LV_LABEL_LONG_MODE_WRAP);
    warn.width(lv::pct(100));
    warn.add_style(&STYLE_TEXT, 0);
    warn.style_text_font(font::ui22(), 0);
    warn.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    warn.style_pad_hor(4, 0);
    warn.style_margin_top(14, 0);
    warn.hidden(true);
    HUB_WIFI_WARNING.set(Some(warn));

    let (wifi_row, _) = settingsrow::add(container, "wi_fi_settings", false, |_| switch_to(screens::WIFISETTINGS.get()));
    wifi_row.style_margin_top(16, 0);
    wifi_row.hidden(true);
    HUB_WIFI_ROW.set(Some(wifi_row));

    build_list_page(list, cfg);
    build_search_page(search, cfg);

    hub.on(LV_EVENT_SCREEN_LOADED, |_| hub_refresh());
    // The Wi-Fi can come and go while the page is open; the rows follow it.
    let t = Timer::new(1000, |_| {
        if screen() == Some(lv::screen_active()) {
            hub_refresh();
        }
    });
    pagetimer::bind(t, hub, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    fn st(codec: &str, bitrate: i32) -> Station {
        Station { codec: codec.into(), bitrate, ..Default::default() }
    }

    #[test]
    fn quality_from_codec_and_bitrate() {
        assert_eq!(station_quality(&st("MP3", 128)), Some(Quality::Mp3Low));
        assert_eq!(station_quality(&st("mp3", 192)), Some(Quality::Mp3High));
        assert_eq!(station_quality(&st("HE-AAC", 64)), Some(Quality::AacLow));
        assert_eq!(station_quality(&st("AAC+", 160)), Some(Quality::AacHigh));
        assert_eq!(station_quality(&st("OGG", 320)), None);
        assert_eq!(station_quality(&st("MP3", 0)), None);
    }

    #[test]
    fn terms_sorted_both_ways() {
        let mk = |l: &str| Term { name: l.to_lowercase(), label: l.into(), ..Default::default() };
        let mut t = vec![mk("Jazz"), mk("Blues"), mk("Ambient")];
        let first = order_terms(&mut t, false);
        assert_eq!(t.iter().map(|x| x.label.as_str()).collect::<Vec<_>>(), ["Ambient", "Blues", "Jazz"]);
        assert_eq!(first.iter().filter(|&&f| f >= 0).count(), 3);
        order_terms(&mut t, true);
        assert_eq!(t[0].label, "Jazz");
    }

    #[test]
    fn radio_pages_build_and_load() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            crate::shell::confirm::init(&cfg);
            crate::shell::popover::init();
            init(&cfg);
            for s in [screen(), list_screen(), search_screen()].into_iter().flatten() {
                s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
            // The stored lists come off the card and need no network.
            ST.with(|s| s.mode = Mode::Recent);
            list_loaded();
            list_poll();
        });
    }
}
