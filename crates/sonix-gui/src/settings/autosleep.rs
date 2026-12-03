//! Settings > Power > Auto sleep timer: a window of the night (21:30 to 06:00
//! unless set otherwise) in which whatever plays stops by itself once nobody
//! has touched the device for a while. The counting is sleeptimer's; this
//! page only sets the switch, the window and the length.

use crate::lv::{self, font, sys::*, Event, Obj, Ui};
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow::{self, Duration};
use crate::shell::switcher;
use crate::shell::theme::{STYLE_SCREEN, STYLE_TEXT_DIM};
use sonix_system::core::lang::tr;
use sonix_system::playback::sleeptimer::{self, AutoConfig};

#[derive(Clone, Copy, Default)]
struct W {
    screen: Option<Obj>,
    enabled: Option<Obj>,
    start: Duration,
    end: Duration,
    length: Duration,
    /// Everything below the switch: there only while it is on.
    details: [Option<Obj>; 5],
}

static W: Ui<W> = Ui::new(W { screen: None, enabled: None, start: EMPTY, end: EMPTY, length: EMPTY, details: [None; 5] });
const EMPTY: Duration = Duration { card: None, toggle: None, wheels: None, hours: None, minutes: None };

fn note(parent: Obj, key: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(key));
    n
}

/// The wheels and the switch as saved.
fn paint() {
    let w = W.get();
    let c = sleeptimer::auto_config();
    if let Some(s) = w.enabled {
        s.set_state(LV_STATE_CHECKED, c.enabled);
    }
    for d in w.details.into_iter().flatten() {
        d.hidden(!c.enabled);
    }
    settingsrow::duration_set_minutes(&w.start, c.start);
    settingsrow::duration_set_minutes(&w.end, c.end);
    settingsrow::duration_set_minutes(&w.length, c.minutes);
    for d in [&w.start, &w.end, &w.length] {
        settingsrow::duration_repaint(d);
    }
}

/// What the page shows, saved and in force; the player's tick follows.
fn store() {
    let w = W.get();
    let old = sleeptimer::auto_config();
    let cfg = AutoConfig {
        enabled: w.enabled.is_some_and(|s| s.checked()),
        start: settingsrow::duration_minutes(&w.start),
        end: settingsrow::duration_minutes(&w.end),
        // No zero: a timer of no length would stop playback at once.
        minutes: settingsrow::duration_minutes(&w.length).max(1),
    };
    sleeptimer::set_auto_config(cfg);
    player::sleep_timer_sync();
    if cfg.enabled != old.enabled || settingsrow::duration_minutes(&w.length) == 0 {
        paint();
    }
}

fn wheel_changed(_: Event) {
    store();
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    W.get().screen
}

pub fn init(cfg: &GuiConfig) {
    if W.get().screen.is_some() {
        return;
    }
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(screen, cfg, "auto_sleep");
    let mut w = W { screen: Some(screen), ..W::default() };

    let (_, sw) = settingsrow::toggle(container, "auto_sleep_enabled", |_| store());
    w.enabled = Some(sw);
    note(container, "auto_sleep_note");

    w.start = settingsrow::time_of_day(container, "auto_sleep_start", Some(wheel_changed));
    w.end = settingsrow::time_of_day(container, "auto_sleep_end", Some(wheel_changed));
    let window_note = note(container, "auto_sleep_window_note");
    w.length = settingsrow::duration(container, "auto_sleep_minutes", Some(wheel_changed));
    let length_note = note(container, "auto_sleep_minutes_note");
    w.details = [w.start.card, w.end.card, Some(window_note), w.length.card, Some(length_note)];

    W.set(w);
    paint();
    screen.on(LV_EVENT_SCREEN_LOADED, |_| paint());
    switcher::attach_back_gesture(Some(screen));
}
