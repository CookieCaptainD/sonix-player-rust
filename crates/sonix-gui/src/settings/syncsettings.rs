//! Settings > Media sync: the simple-media-proxy client (sonix_system::sync).
//! The switch, the proxy's address and this player's name (each typed on a
//! screen with the keyboard), pairing with its code, "Sync now" with what it
//! is doing, and the nightly run. The sync itself runs on its own thread;
//! this page polls its status while it is on screen.

use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui};
use crate::shell::gui::GuiConfig;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::settingsrow::{self, Duration};
use crate::shell::switcher;
use crate::shell::theme::{STYLE_CARD, STYLE_SCREEN, STYLE_TEXT_DIM};
use crate::shell::{confirm, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::sync::{self, Activity, Outcome};

const POLL_MS: u32 = 500;
const KEYBOARD_H: i32 = 316;

#[derive(Clone, Copy, Default)]
struct W {
    screen: Option<Obj>,
    enabled: Option<Obj>,
    server: Option<Obj>,
    name: Option<Obj>,
    pairing: Option<Obj>,
    code: Option<Obj>,
    now_row: Option<Obj>,
    now: Option<Obj>,
    last: Option<Obj>,
    items: Option<Obj>,
    schedule: Option<Obj>,
    time: Duration,
    charging: Option<Obj>,
    charging_card: Option<Obj>,
    /// Everything below the switch.
    details: [Option<Obj>; 12],
    poll: Option<Timer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Url,
    Name,
}

#[derive(Clone, Copy)]
struct Edit {
    screen: Obj,
    title: Obj,
    field: Obj,
    keyboard: Keyboard,
}

static W: Ui<W> = Ui::new(W {
    screen: None,
    enabled: None,
    server: None,
    name: None,
    pairing: None,
    code: None,
    now_row: None,
    now: None,
    last: None,
    items: None,
    schedule: None,
    time: Duration { card: None, toggle: None, wheels: None, hours: None, minutes: None },
    charging: None,
    charging_card: None,
    details: [None; 12],
    poll: None,
});
static EDIT: Ui<Option<Edit>> = Ui::new(None);
static EDITING: Ui<Field> = Ui::new(Field::Url);
static SEEN_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static WAS_RUNNING: Ui<bool> = Ui::new(false);

pub fn screen() -> Option<Obj> {
    W.get().screen
}

fn note(parent: Obj, key: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(key));
    n
}

/// "dd.mm. hh:mm" in local time.
fn when(ms: i64) -> String {
    if ms <= 0 {
        return tr("sync_never");
    }
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}.{:02}. {:02}:{:02}", tm.tm_mday, tm.tm_mon + 1, tm.tm_hour, tm.tm_min)
}

fn activity_text(s: &sync::Status) -> String {
    let key = match s.activity {
        Activity::Idle => return tr("sync_now_start"),
        Activity::Connecting => "sync_connecting",
        Activity::Pairing => "sync_pairing",
        Activity::Uploading => "sync_uploading",
        Activity::Checking => "sync_checking",
        Activity::Downloading => "sync_downloading",
    };
    if s.total > 0 {
        format!("{} {}/{}", tr(key), s.done, s.total)
    } else {
        tr(key)
    }
}

fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

fn refresh() {
    let w = W.get();
    let cfg = sync::config();
    let s = sync::status();
    if let Some(sw) = w.enabled {
        sw.set_state(LV_STATE_CHECKED, cfg.enabled);
    }
    for d in w.details.into_iter().flatten() {
        d.hidden(!cfg.enabled);
    }
    if let Some(v) = w.server {
        let host = cfg.url.trim_start_matches("http://");
        v.text(&if host.is_empty() { tr("sync_not_set") } else { short(host, 22) });
    }
    if let Some(v) = w.name {
        v.text(&short(&cfg.device_name, 18));
    }
    if let Some(v) = w.pairing {
        v.text(&tr(if s.activity == Activity::Pairing {
            "sync_waiting_approval"
        } else if s.running && !s.pairing_code.is_empty() {
            "sync_pairing"
        } else if s.paired {
            "sync_paired"
        } else {
            "sync_not_paired"
        }));
    }
    if let Some(c) = w.code {
        let code = &s.pairing_code;
        c.hidden(code.is_empty() || !cfg.enabled);
        c.text(&trf("sync_pairing_code", &[&code.as_str()]));
    }
    if let Some(v) = w.now {
        v.text(&if s.running { format!("{} · {}", activity_text(&s), tr("sync_tap_to_stop")) } else { activity_text(&s) });
    }
    if let Some(v) = w.last {
        let mut t = when(s.last_sync_ms);
        if s.last_outcome != Outcome::None && s.last_outcome != Outcome::Ok {
            t = format!("{t} · {}", tr(s.last_outcome.key()));
        }
        v.text(&short(&t, 30));
    }
    if let Some(v) = w.items {
        let l = &s.last;
        v.text(&trf("sync_items_value", &[&s.items, &l.files, &l.removed, &s.pending_events]));
    }
    if let Some(sw) = w.schedule {
        sw.set_state(LV_STATE_CHECKED, cfg.schedule);
    }
    for o in [w.time.card, w.charging_card].into_iter().flatten() {
        o.hidden(!cfg.enabled || !cfg.schedule);
    }
    if let Some(sw) = w.charging {
        sw.set_state(LV_STATE_CHECKED, cfg.charging_only);
    }
    settingsrow::duration_set_minutes(&w.time, cfg.schedule_minute);
    settingsrow::duration_repaint(&w.time);
}

/// While on screen: repaint when the sync moved, and say how it ended.
fn poll() {
    let s = sync::status();
    if s.serial == SEEN_SERIAL.get() {
        return;
    }
    SEEN_SERIAL.set(s.serial);
    if WAS_RUNNING.replace(s.running) && !s.running {
        match s.last_outcome {
            Outcome::Ok | Outcome::Paired => toast::success(s.last_outcome.key()),
            Outcome::None => {}
            o => toast::error(o.key()),
        }
    }
    refresh();
}

fn sync_clicked() {
    let s = sync::status();
    if s.running {
        sync::cancel();
        return;
    }
    let cfg = sync::config();
    if cfg.url.is_empty() {
        open_edit(Field::Url);
        return;
    }
    if !s.paired {
        toast::error("sync_result_not_paired");
        return;
    }
    if sync::sync_now() {
        WAS_RUNNING.set(true);
    }
    refresh();
}

fn pairing_clicked() {
    let s = sync::status();
    if s.running {
        if s.activity == Activity::Pairing || s.activity == Activity::Connecting {
            sync::cancel();
        }
        return;
    }
    if sync::config().url.is_empty() {
        open_edit(Field::Url);
        return;
    }
    if s.paired {
        confirm::show(
            Some("sync_unpair"),
            Some(&tr("sync_unpair_note")),
            Some("leave"),
            Some(Box::new(|| {
                sync::unpair();
                refresh();
            })),
        );
        return;
    }
    if sync::pair() {
        WAS_RUNNING.set(true);
    }
    refresh();
}

// ---------------------------------------------------------------------------
// the text screen (address, name)
// ---------------------------------------------------------------------------

fn open_edit(which: Field) {
    let Some(e) = EDIT.get() else { return };
    EDITING.set(which);
    let cfg = sync::config();
    e.title.text(&tr(if which == Field::Url { "sync_server" } else { "sync_device_name" }));
    e.field.ta_placeholder(&tr(if which == Field::Url { "sync_server_placeholder" } else { "sync_device_name" }));
    e.field.ta_text(if which == Field::Url { &cfg.url } else { &cfg.device_name });
    keyboard::reset(e.keyboard);
    keyboard::set_field(e.keyboard, e.field);
    keyboard::show_caret(e.field, true);
    switcher::switch_screen(e.screen);
}

fn edit_accept() {
    let Some(e) = EDIT.get() else { return };
    let text = e.field.ta_get_text();
    match EDITING.get() {
        Field::Url => sync::set_url(&text),
        Field::Name => sync::set_device_name(&text),
    }
    switcher::back();
    refresh();
}

fn build_edit(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "sync_server");
    let top = settingsrow::content_top(cfg);
    let f = Obj::textarea(screen);
    f.ta_one_line(true);
    f.size(cfg.screen_width - 2 * cfg.padding, 62);
    f.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    f.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    f.add_style(&STYLE_CARD, 0);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_all(14, 0);
    f.style_text_font(font::ui24(), 0);
    keyboard::style_caret(f);
    let hint = Obj::label(screen);
    hint.long_mode(LV_LABEL_LONG_MODE_WRAP);
    hint.width(cfg.screen_width - 2 * cfg.padding);
    hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 78);
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui22(), 0);
    hint.text(&tr("sync_server_note"));
    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, f, Accept::Text("ok"), edit_accept);
    switcher::attach_back_gesture(Some(screen));
    EDIT.set(Some(Edit { screen, title, field: f, keyboard: kb }));
}

// ---------------------------------------------------------------------------
// the page
// ---------------------------------------------------------------------------

fn time_changed(_: Event) {
    sync::set_schedule_minute(settingsrow::duration_minutes(&W.get().time));
}

pub fn init(cfg: &GuiConfig) {
    if W.get().screen.is_some() {
        return;
    }
    build_edit(cfg);
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(screen, cfg, "sync_title");
    let mut w = W { screen: Some(screen), ..W::default() };

    let (_, sw) = settingsrow::toggle(container, "sync_enabled", |e| {
        sync::set_enabled(e.target().checked());
        refresh();
    });
    w.enabled = Some(sw);
    let intro = note(container, "sync_note");

    let (server_row, server) = settingsrow::add(container, "sync_server", true, |_| open_edit(Field::Url));
    let (name_row, name) = settingsrow::add(container, "sync_device_name", true, |_| open_edit(Field::Name));
    let (pair_row, pairing) = settingsrow::add(container, "sync_pairing_row", true, |_| pairing_clicked());
    let code = note(container, "sync_pairing_code");
    code.style_text_font(font::ui24(), 0);
    let pair_note = note(container, "sync_pair_note");
    let (now_row, now) = settingsrow::add(container, "sync_now", true, |_| sync_clicked());
    let (last_row, last) = settingsrow::add(container, "sync_last", true, |_| {});
    let (items_row, items) = settingsrow::add(container, "sync_items", true, |_| {});
    last_row.clickable(false);
    items_row.clickable(false);
    for v in [server, name, pairing, now, last, items].into_iter().flatten() {
        v.long_mode(LV_LABEL_LONG_MODE_DOTS);
        v.style_max_width(lv::pct(62), 0);
        v.height(font::ui24().line_height());
    }

    let heading = settingsrow::heading(container, "sync_section_schedule");
    let (sched_card, sched) = settingsrow::toggle(container, "sync_schedule", |e| {
        sync::set_schedule(e.target().checked());
        refresh();
    });
    w.time = settingsrow::time_of_day(container, "sync_schedule_time", Some(time_changed));
    let (charging_card, charging) = settingsrow::toggle(container, "sync_charging_only", |e| {
        sync::set_charging_only(e.target().checked());
    });

    w.server = server;
    w.name = name;
    w.pairing = pairing;
    w.code = Some(code);
    w.now_row = Some(now_row);
    w.now = now;
    w.last = last;
    w.items = items;
    w.schedule = Some(sched);
    w.charging = Some(charging);
    w.charging_card = Some(charging_card);
    w.details = [
        Some(intro),
        Some(server_row),
        Some(name_row),
        Some(pair_row),
        Some(pair_note),
        Some(now_row),
        Some(last_row),
        Some(items_row),
        Some(heading),
        Some(sched_card),
        None,
        None,
    ];
    let poll_timer = Timer::new(POLL_MS, |_| poll());
    poll_timer.pause();
    w.poll = Some(poll_timer);
    W.set(w);
    refresh();

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        SEEN_SERIAL.set(u32::MAX);
        WAS_RUNNING.set(sync::busy());
        refresh();
        if let Some(t) = W.get().poll {
            t.resume();
        }
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        // The text screen is part of the page: keep polling behind it.
        if EDIT.get().is_some_and(|e| e.screen == lv::screen_active()) {
            return;
        }
        if let Some(t) = W.get().poll {
            t.pause();
        }
    });
    switcher::attach_back_gesture(Some(screen));
}
