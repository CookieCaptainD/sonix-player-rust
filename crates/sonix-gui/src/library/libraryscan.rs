//! The library scan (libraryscan.c): the page counting tracks while the card
//! is read, the folder picker before it, and what the scan thread says while
//! Detect changes looks the card over in the background.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::lv::{OPA_40, OPA_60, OPA_COVER, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::topbar::{self, Library as Check};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use sonix_system::library::audiobookdb;
use sonix_system::library::library::{self, scan, UpdateEvent};
use sonix_system::playback::playlist;
use sonix_system::streaming::podcastdl;

/// Fast enough that the number never looks stuck.
const SCAN_POLL_MS: u32 = 200;

static COUNT: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static OK_BTN: Ui<Option<Obj>> = Ui::new(None);
static CANCEL_BTN: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);
static SD_ROOT: UiRef<String> = UiRef::new(String::new());
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);

fn sd_root() -> String {
    SD_ROOT.with(|s| s.clone())
}

fn show_finished(found: i32) {
    COUNT.obj().text(&found.to_string());
    STATUS.obj().text(&tr(if found == 1 { "libraryscan_track_found" } else { "libraryscan_tracks_found" }));
    CANCEL_BTN.obj().hidden(true);
    OK_BTN.obj().hidden(false);
    // The scan is over: the screen may time out again.
    power::hold_screen_on(false);
}

fn poll(t: Timer) {
    let found = scan::found();
    COUNT.obj().text(&found.to_string());
    if scan::running() {
        return;
    }
    t.pause();
    show_finished(found);
}

/// Back to the Music page, with the menu the only page behind it.
fn back_to_music() {
    switcher::history_reset();
    if let Some(m) = screens::MUSIC.get() {
        switcher::switch_screen_no_history(m);
    }
}

/// Stopping is not throwing away: the thread commits what it has read.
fn cancel() {
    scan::stop();
    if let Some(t) = POLL.get() {
        t.pause();
    }
    power::hold_screen_on(false);
    back_to_music();
}

pub fn begin() {
    COUNT.obj().text("0");
    STATUS.obj().text(&tr("libraryscan_tracks_found"));
    OK_BTN.obj().hidden(true);
    CANCEL_BTN.obj().hidden(false);

    if !scan::scan_start(&sd_root()) {
        // Nothing to scan (no card, or a scan already going).
        STATUS.obj().text(&tr("no_card_to_scan"));
        CANCEL_BTN.obj().hidden(true);
        OK_BTN.obj().hidden(false);
        return;
    }
    // Minutes of reading with nobody touching the screen.
    power::hold_screen_on(true);
    if let Some(t) = POLL.get() {
        t.reset();
        t.resume();
    }
}

// ---------------------------------------------------------------------------
// Which folders: the card's top-level folders, ticked, before the scan starts
// ---------------------------------------------------------------------------

/// The card's title, note, buttons and padding.
const PICK_CHROME_H: i32 = 250;
/// Rows are made this many at a time, more as the list nears its end.
const PICK_BATCH: usize = 30;

#[derive(Default)]
struct Pick {
    names: Vec<String>,
    on: Vec<bool>,
    marks: Vec<Option<Obj>>,
}

static PICK: UiRef<Pick> = UiRef::new(Pick { names: Vec::new(), on: Vec::new(), marks: Vec::new() });
static PICK_VEIL: Ui<Option<Obj>> = Ui::new(None);
static PICK_LIST: Ui<Option<Obj>> = Ui::new(None);
static PICK_SCAN_BTN: Ui<Option<Obj>> = Ui::new(None);

/// The folders at the root of the card, alphabetically: not hidden ones, not
/// a desktop's leftovers, not Audiobooks or Podcast, which the scan never reads.
fn read_folders(root: &str) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(root) else { return Vec::new() };
    let mut names: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter(|e| std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            !n.starts_with('.')
                && !playlist::is_junk_name(n)
                && !n.eq_ignore_ascii_case(audiobookdb::FOLDER)
                && !n.eq_ignore_ascii_case(podcastdl::FOLDER)
        })
        .collect();
    names.sort_by_key(|n| n.to_ascii_lowercase());
    names
}

/// Ticked: the folders saved last time, or every one when none were.
fn selection(names: &[String], saved: &[String]) -> Vec<bool> {
    names.iter().map(|n| saved.is_empty() || saved.iter().any(|s| s.eq_ignore_ascii_case(n))).collect()
}

fn pick_paint() {
    let (marks, on) = PICK.with(|p| (p.marks.clone(), p.on.clone()));
    for (m, on) in marks.iter().zip(&on) {
        if let Some(m) = m {
            m.style_image_opa(if *on { OPA_COVER } else { OPA_TRANSP }, 0);
        }
    }
    let any = on.iter().any(|o| *o);
    PICK_SCAN_BTN.obj().style_opa(if on.is_empty() || any { OPA_COVER } else { OPA_40 }, 0);
}

fn pick_close() {
    PICK_VEIL.obj().hidden(true);
}

/// Every folder ticked is the whole card, its root files included.
fn pick_scan() {
    let (chosen, total) =
        PICK.with(|p| (p.names.iter().zip(&p.on).filter(|(_, on)| **on).map(|(n, _)| n.clone()).collect::<Vec<_>>(), p.names.len()));
    if total > 0 && chosen.is_empty() {
        toast::error(&tr("libraryscan_choose_a_folder"));
        return;
    }
    scan::set_scan_folders(if chosen.len() == total { &[] } else { &chosen });
    pick_close();
    if let Some(s) = screens::LIBRARYSCAN.get() {
        switcher::switch_screen(s);
    }
}

fn pick_button(parent: Obj, text: &str, accent: bool, cb: fn()) -> Obj {
    let t = theme::theme();
    let b = Obj::button(parent);
    b.height(56);
    b.flex_grow(1);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.style_bg_color(if accent { t.accent } else { t.surface_pressed }, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let l = Obj::label(b);
    l.text(&tr(text));
    l.style_text_font(font::ui22(), 0);
    l.style_text_color(if accent { lv::WHITE } else { t.text_primary }, 0);
    l.center();
    b
}

fn wrap_label(parent: Obj, key: &str, dim: bool, f: lv::Font) {
    let l = Obj::label(parent);
    l.text(&tr(key));
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(f, 0);
}

fn pick_build(cfg: &GuiConfig) {
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.bare();
    veil.clickable(true);
    veil.hidden(true);
    veil.on(LV_EVENT_CLICKED, move |e| {
        if e.target() == veil {
            pick_close();
        }
    });
    PICK_VEIL.set(Some(veil));

    let avail = cfg.screen_height - cfg.top_bar_height - 2 * cfg.padding;
    let card = Obj::new_obj(veil);
    card.size(cfg.screen_width - 2 * cfg.padding, SIZE_CONTENT);
    card.style_max_height(avail, 0);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(16, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_row(12, 0);
    card.scrollable(false);
    card.clickable(true);
    card.event_bubble(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.align(LV_ALIGN_CENTER, 0, cfg.top_bar_height / 2);

    wrap_label(card, "musicsettings_scan_the_music_library", false, font::ui24());
    wrap_label(card, "libraryscan_choose_folders_note", true, font::ui18());

    // The folders scroll; the title and the buttons stay put.
    let list = Obj::new_obj(card);
    list.remove_style_all();
    list.width(lv::pct(100));
    list.height(SIZE_CONTENT);
    list.style_max_height(avail - PICK_CHROME_H, 0);
    list.style_pad_row(6, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    list.on(LV_EVENT_SCROLL, move |_| {
        // Within a screenful of the last row made, the next batch.
        let more = PICK.with(|p| p.marks.len() < p.names.len());
        if more && list.scroll_bottom() < list.get_height() {
            pick_append(PICK_BATCH);
        }
    });
    PICK_LIST.set(Some(list));

    let buttons = Obj::new_obj(card);
    buttons.remove_style_all();
    buttons.size(lv::pct(100), SIZE_CONTENT);
    buttons.style_pad_column(12, 0);
    buttons.flex_flow(LV_FLEX_FLOW_ROW);
    pick_button(buttons, "cancel", false, pick_close);
    PICK_SCAN_BTN.set(Some(pick_button(buttons, "scan", true, pick_scan)));
}

/// Makes up to `n` more rows after the ones already there.
fn pick_append(n: usize) {
    let list = PICK_LIST.obj();
    let (from, rows) = PICK.with(|p| {
        let from = p.marks.len();
        let to = (from + n).min(p.names.len());
        (from, p.names[from..to].iter().cloned().zip(p.on[from..to].iter().copied()).collect::<Vec<_>>())
    });
    let t = theme::theme();
    for (k, (name, on)) in rows.into_iter().enumerate() {
        let i = from + k;
        let row = Obj::button(list);
        row.size(lv::pct(100), 60);
        row.style_bg_color(t.surface_pressed, 0);
        row.style_radius(10, 0);
        row.style_shadow_width(0, 0);
        row.style_border_width(0, 0);
        row.style_pad_hor(16, 0);
        row.style_pad_column(10, 0);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        row.add_flag(LV_OBJ_FLAG_SCROLL_ON_FOCUS);
        row.on(LV_EVENT_CLICKED, move |_| {
            PICK.with(|p| {
                if let Some(o) = p.on.get_mut(i) {
                    *o = !*o;
                }
            });
            pick_paint();
        });

        let folder = Obj::image(row);
        folder.src(&*ICON_FOLDER);
        folder.add_style(&STYLE_ICON, 0);

        let label = Obj::label(row);
        label.text(&name);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.height(font::ui22().line_height());
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui22(), 0);

        let mark = Obj::image(row);
        mark.src(&*ICON_CHECK);
        mark.add_style(&STYLE_ICON, 0);
        mark.style_image_recolor(t.accent, 0);
        mark.style_image_recolor_opa(OPA_COVER, 0);
        mark.style_image_opa(if on { OPA_COVER } else { OPA_TRANSP }, 0);
        PICK.with(|p| p.marks.push(Some(mark)));
    }
}

/// The folder picker that comes before a scan.
pub fn choose_folders() {
    if PICK_VEIL.get().is_none() {
        let Some(cfg) = CFG.with(|c| c.clone()) else { return };
        pick_build(&cfg);
    }
    let names = read_folders(&sd_root());
    let on = selection(&names, &scan::scan_folders());
    PICK.with(|p| *p = Pick { names, on, marks: Vec::new() });
    let list = PICK_LIST.obj();
    list.clean();
    pick_append(PICK_BATCH);
    list.scroll_to_y(0, false);
    pick_paint();
    let veil = PICK_VEIL.obj();
    veil.hidden(false);
    veil.move_foreground();
}

/// Cancel and OK share the foot of the page; one is ever visible.
fn make_button(parent: Obj, text: &str, colour: lv_color_t, cb: fn(), cfg: &GuiConfig) -> Obj {
    let b = Obj::button(parent);
    b.size(240, 68);
    b.align(LV_ALIGN_BOTTOM_MID, 0, -(cfg.padding * 2));
    b.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    b.style_bg_color(colour, 0);
    b.style_bg_opa(OPA_COVER, 0);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let l = Obj::label(b);
    l.text(&tr(text));
    l.style_text_font(font::ui24(), 0);
    l.style_text_color(lv::WHITE, 0);
    l.center();
    b
}

// ---------------------------------------------------------------------------
// What the scan thread says. Detect changes works in the background: a glyph
// in the status bar while it looks, a check mark when done, no notice. Filing
// the index again after the options changed keeps its notice and outcome.
// ---------------------------------------------------------------------------

static CHECKING: Ui<bool> = Ui::new(false); // a Detect changes run is under way
static REORGANIZING: Ui<bool> = Ui::new(false); // reorganize put its notice up

fn update_note(event: UpdateEvent) {
    match event {
        UpdateEvent::Looking => {
            CHECKING.set(true);
            topbar::set_library_check(Check::Checking);
        }
        UpdateEvent::Adding => {}
        UpdateEvent::Finished => {
            CHECKING.set(false);
            topbar::set_library_check(Check::Checked);
        }
        UpdateEvent::Stopped => {
            if REORGANIZING.replace(false) {
                toast::busy_end();
            } else if CHECKING.replace(false) {
                topbar::set_library_check(Check::Idle);
            }
        }
        UpdateEvent::Reorganizing => {
            REORGANIZING.set(true);
            toast::busy_dismissable("libraryscan_reorganizing");
        }
        UpdateEvent::Reorganized => {
            if REORGANIZING.replace(false) {
                toast::busy_end();
                toast::success("libraryscan_reorganized");
            }
        }
        // The first scan ever turns Detect changes on, unless already chosen.
        UpdateEvent::Scanned => {
            if !scan::detect_changes_chosen() {
                scan::set_detect_changes(true);
            }
        }
    }
}

/// On the scan thread: everything goes over to the interface thread.
fn update_listener(event: UpdateEvent, _added: i32, _removed: i32, _updated: i32) {
    gui::post(move || update_note(event));
}

/// How long after startup the card is looked over: past the first screen and
/// the track being restored, which want the card first.
const BOOT_CHECK_DELAY_MS: u32 = 5000;

/// Detect changes for a card written while the player was off.
fn boot_check() {
    // A library scanned before Detect changes came on gets it now, unless it
    // was set either way since.
    if !scan::detect_changes_chosen() && library::is_open() && library::track_count() > 0 {
        scan::set_detect_changes(true);
    }
    scan::card_returned(&sd_root());
}

pub fn init(cfg: &GuiConfig) {
    SD_ROOT.with(|s| *s = cfg.sd_root_path.clone());
    CFG.with(|c| *c = Some(cfg.clone()));
    scan::set_update_listener(Some(update_listener));

    let screen = screens::LIBRARYSCAN.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    // Centred: no back chevron to align with.
    let title = settingsrow::title(screen, cfg, "scan_2");
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    let top = settingsrow::content_top(cfg);

    let c = Obj::new_obj(screen);
    c.size(lv::pct(100), cfg.screen_height - top);
    c.align(LV_ALIGN_TOP_LEFT, 0, top);
    c.style_bg_opa(OPA_TRANSP, 0);
    c.style_border_width(0, 0);
    c.style_radius(0, 0);
    c.style_pad_all(cfg.padding, 0);
    c.style_pad_gap(10, 0);
    c.scrollable(false);
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let note = Obj::image(c);
    note.src(&*ICON_MUSIC_NOTE);
    note.add_style(&STYLE_ICON, 0);
    note.style_image_recolor_opa(OPA_COVER, 0);
    note.style_pad_bottom(16, 0);

    // The count is the point of the page: the accent and the largest type.
    let count = Obj::label(c);
    count.text("0");
    count.style_text_color(theme::theme().accent, 0);
    count.style_text_font(font::ui32(), 0);
    COUNT.set(Some(count));

    let status = Obj::label(c);
    status.text(&tr("libraryscan_tracks_found"));
    status.add_style(&STYLE_TEXT, 0);
    status.style_text_font(font::ui26(), 0);
    STATUS.set(Some(status));

    CANCEL_BTN.set(Some(make_button(screen, "cancel", lv::rgb(210, 66, 58), cancel, cfg)));
    let ok = make_button(screen, "ok", theme::theme().accent, back_to_music, cfg);
    ok.hidden(true);
    OK_BTN.set(Some(ok));

    let t = Timer::new(SCAN_POLL_MS, poll);
    t.pause();
    POLL.set(Some(t));

    let boot = Timer::new(BOOT_CHECK_DELAY_MS, |_| boot_check());
    boot.set_repeat_count(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_and_selection() {
        let root = std::env::temp_dir().join(format!("sonix-scanpick-{}", std::process::id()));
        for d in ["b", "A", ".hidden", "Podcast", "audiobooks", "c"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("file.flac"), b"").unwrap();
        let names = read_folders(root.to_str().unwrap());
        assert_eq!(names, ["A", "b", "c"]);
        assert_eq!(selection(&names, &[]), [true, true, true]);
        assert_eq!(selection(&names, &["B".into()]), [false, true, false]);
        std::fs::remove_dir_all(&root).ok();
    }
}
