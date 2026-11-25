//! Developer options (devoptions.c): ADB, the log on the card, the database
//! trace, the Bluetooth log and the process list. Kept off the main settings
//! page so that page stays about the player rather than about developing it.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::STYLE_TEXT_DIM;
use sonix_system::bluetooth::btlog;
use sonix_system::core::lang::tr;
use sonix_system::core::logging;
use sonix_system::device::adb;
use sonix_system::library::library::scan as library;

/// Turning ADB on or off happens on its own thread and takes a second or two:
/// the switch follows what is really running, so it is asked again while that
/// is in flight.
const ADB_POLL_MS: u32 = 700;

/// How long the switch keeps showing what was asked for before it gives up and
/// shows what is there: long enough for the slowest stop, short enough that a
/// request which never comes true cannot leave the switch lying.
const ADB_PENDING_MAX_MS: u32 = 8000;

#[derive(Clone, Copy)]
struct PathRow {
    toggle: Obj,
    /// Rises to make room for the path while logging.
    name: Obj,
    path: Obj,
}

static ADB_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static LOG_ROW: Ui<Option<PathRow>> = Ui::new(None);
static BT_LOG_ROW: Ui<Option<PathRow>> = Ui::new(None);
static ADB_POLL: Ui<Option<Timer>> = Ui::new(None);

/// A tap still being carried out, what it asked for, and when.
static ADB_PENDING: Ui<bool> = Ui::new(false);
static ADB_WANTED: Ui<bool> = Ui::new(false);
static ADB_ASKED_AT: Ui<u32> = Ui::new(0);

pub fn screen() -> Option<Obj> {
    screens::DEVOPTIONS.get()
}

/// What the switch shows, and whether the request still stands: the truth,
/// except while a request is on its way -- showing the old state would pull
/// the switch back under the finger, which reads as the toggle refusing.
fn adb_shown(running: bool, pending: bool, wanted: bool, elapsed_ms: u32) -> (bool, bool) {
    if !pending || running == wanted || elapsed_ms > ADB_PENDING_MAX_MS {
        (running, false)
    } else {
        (wanted, true)
    }
}

fn update_adb_row() {
    let Some(sw) = ADB_SWITCH.get() else { return };
    let elapsed = unsafe { lv_tick_elaps(ADB_ASKED_AT.get()) };
    let (on, pending) = adb_shown(adb::is_running(), ADB_PENDING.get(), ADB_WANTED.get(), elapsed);
    ADB_PENDING.set(pending);
    sw.set_state(LV_STATE_CHECKED, on);
}

/// The path only means something while the log is being written: with
/// logging on the name moves up and the path slides in as its subtitle.
fn show_path(row: Option<PathRow>, on: bool, path: &str) {
    let Some(r) = row else { return };
    r.toggle.set_state(LV_STATE_CHECKED, on);
    if on {
        r.path.text(path);
        r.path.hidden(false);
        r.name.align(LV_ALIGN_TOP_LEFT, 0, 0);
    } else {
        r.path.hidden(true);
        r.name.align(LV_ALIGN_LEFT_MID, 0, 0);
    }
}

fn update_log_row() {
    let on = logging::to_sd();
    show_path(LOG_ROW.get(), on, &if on { logging::path() } else { String::new() });
}

fn update_bt_log_row() {
    let on = btlog::enabled();
    show_path(BT_LOG_ROW.get(), on, &if on { btlog::path() } else { String::new() });
}

/// The path as the subtitle of a row: the first thing anybody needs when
/// asked to send the log.
fn add_path_label(card: Obj) -> Obj {
    let l = Obj::label(card);
    l.long_mode(LV_LABEL_LONG_MODE_DOTS);
    l.width(lv::pct(72));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui18(), 0);
    l.align(LV_ALIGN_BOTTOM_LEFT, 0, 0);
    l
}

/// A note under a card: a sentence about when to use the switch, too long to
/// sit on the row without crowding the name.
fn add_note(container: Obj, key: &str) {
    let n = Obj::label(container);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(key));
}

fn path_row(card: Obj, toggle: Obj) -> PathRow {
    PathRow { toggle, name: card.child(0).expect("toggle name"), path: add_path_label(card) }
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::DEVOPTIONS.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::DEVOPTIONS.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "developer_options");

    let (_, adb_sw) = settingsrow::toggle(container, "devoptions_adb", |e| {
        let wanted = e.target().checked();
        ADB_WANTED.set(wanted);
        ADB_PENDING.set(true);
        ADB_ASKED_AT.set(unsafe { lv_tick_get() });
        adb::set_enabled(wanted);
    });
    ADB_SWITCH.set(Some(adb_sw));

    let (log_card, log_sw) = settingsrow::toggle(container, "devoptions_log_to_microsd", |e| {
        logging::set_to_sd(e.target().checked());
        update_log_row();
    });
    LOG_ROW.set(Some(path_row(log_card, log_sw)));

    // Under the log switch, because it only means anything with the log on:
    // the scan names every file it reads, which pins a crash to its file.
    let (_, db_sw) = settingsrow::toggle(container, "devoptions_database_log", |e| {
        library::set_log_database(e.target().checked());
    });
    db_sw.set_state(LV_STATE_CHECKED, library::log_database());
    add_note(container, "devoptions_dbtrace_note");

    // A file of its own, so it works with the log above off and is the one
    // thing to send about a device that will not connect.
    let (bt_card, bt_sw) = settingsrow::toggle(container, "devoptions_bluetooth_log", |e| {
        btlog::set_enabled(e.target().checked());
        update_bt_log_row();
    });
    BT_LOG_ROW.set(Some(path_row(bt_card, bt_sw)));
    add_note(container, "devoptions_bluetooth_log_note");

    // The page showing RAM and running processes: a navigation row.
    settingsrow::add(container, "processes", false, |_| {
        if let Some(s) = screens::PROCESSESPAGE.get() {
            switcher::switch_screen(s);
        }
    });

    update_adb_row();
    update_log_row();
    update_bt_log_row();

    let t = Timer::new(ADB_POLL_MS, |_| update_adb_row());
    t.pause();
    ADB_POLL.set(Some(t));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        update_adb_row();
        update_log_row();
        update_bt_log_row(); // the card may have come or gone since
        if let Some(t) = ADB_POLL.get() {
            t.resume();
        }
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = ADB_POLL.get() {
            t.pause();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_request_stands_until_true_or_stale() {
        assert_eq!(adb_shown(true, false, false, 0), (true, false));
        assert_eq!(adb_shown(false, true, true, 100), (true, true));
        assert_eq!(adb_shown(true, true, true, 100), (true, false));
        assert_eq!(adb_shown(false, true, true, ADB_PENDING_MAX_MS + 1), (false, false));
    }

    /// Settings part B: every page built and opened once.
    #[test]
    fn pages_build_and_load() {
        use crate::settings::{artistexceptions, fwupdate, kblayoutpage, lastfmsettings, processespage, remap};
        use crate::settings::{screensaver, systempage, timeset};
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            crate::shell::confirm::init(&cfg);
            crate::shell::popover::init();
            init(&cfg);
            processespage::init(&cfg);
            systempage::init(&cfg);
            remap::init(&cfg);
            kblayoutpage::init(&cfg);
            timeset::init(&cfg);
            screensaver::init(&cfg);
            fwupdate::init(&cfg);
            lastfmsettings::init(&cfg);
            artistexceptions::init(&cfg);
            let pages = [screen(), processespage::screen(), systempage::screen(), systempage::sysinfo_screen()];
            let more = [remap::screen(), kblayoutpage::screen(), lastfmsettings::screen(), artistexceptions::screen()];
            for s in pages.into_iter().chain(more).flatten() {
                s.send_event(LV_EVENT_SCREEN_LOAD_START, std::ptr::null_mut());
                s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
                s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
            }
            assert!(!screensaver::is_visible());
            screensaver::release_artwork();
            fwupdate::show();
            crate::lv::timer_handler();
        });
    }
}
