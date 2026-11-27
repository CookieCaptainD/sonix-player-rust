//! The podcast settings (podcastpage.c, "the podcast settings"), and the page
//! with the two skip amounts. SEPARATE from the audiobooks' ones and not a link
//! to their page: the two are alike but are not listened to the same way, and
//! wanting -10/+30 on a podcast and -30/+10 on a book must not be a choice
//! between them.

use crate::lv::{self, font, sys::*, Event, Obj, Ui, OPA_40, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow::{self, Duration};
use crate::shell::theme::{self, theme, STYLE_CARD, STYLE_TEXT};
use crate::shell::switcher;
use crate::streaming::{podcastcard, podcastopml};
use sonix_system::core::lang::tr;
use sonix_system::playback::sleeptimer::{self, Kind};
use sonix_system::streaming::{podcast, podcaststate};

const SKIP_VALUES: [i32; 3] = [podcast::SKIP_SHORT, podcast::SKIP_LONG, podcast::SKIP_HUGE];
const MARGIN_VALUES: [i32; 3] = [30, 60, 120];

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static CONTROLS: Ui<Option<Obj>> = Ui::new(None);
static SKIP_BACK: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static SKIP_FORWARD: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static STOP_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static SLEEP_ROW: Ui<Option<Duration>> = Ui::new(None);
static ORDER_PILLS: Ui<[Option<Obj>; 2]> = Ui::new([None; 2]);
static MARGIN_PILLS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);

pub(super) fn screen() -> Option<Obj> {
    SCREEN.get()
}

/// A pill's colours: accent and white when chosen; dimmed when disabled.
fn paint_pill(pill: Option<Obj>, on: bool) {
    let Some(p) = pill else { return };
    let t = theme();
    p.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = p.child(0) {
        l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
    }
    p.style_opa(if p.has_state(LV_STATE_DISABLED) { OPA_40 } else { OPA_COVER }, 0);
}

fn refresh_skip_buttons() {
    let (back, forward) = (podcast::skip_back(), podcast::skip_forward());
    let (b, f) = (SKIP_BACK.get(), SKIP_FORWARD.get());
    for (i, v) in SKIP_VALUES.iter().enumerate() {
        paint_pill(b[i], *v == back);
        paint_pill(f[i], *v == forward);
    }
}

fn pick_skip(forward: bool, seconds: i32) {
    if switcher::back_drag_active() {
        return;
    }
    if forward {
        podcast::set_skip_forward(seconds);
    } else {
        podcast::set_skip_back(seconds);
    }
    refresh_skip_buttons();
    player::refresh_now_playing(); // the button it names changes its glyph
}

fn make_skip_choice(parent: Obj, text: &str, seconds: i32, forward: bool) -> Obj {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, 64);
    btn.style_pad_hor(22, 0);
    btn.style_radius(RADIUS_CIRCLE, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| pick_skip(forward, seconds));
    let label = Obj::label(btn);
    label.text(&tr(text));
    label.style_text_font(font::ui24(), 0);
    label.center();
    btn
}

// One card per button: its name, then its three pills. The same shape as the
// audiobooks' "Change controls" page, because it is the same choice.
fn make_skip_card(parent: Obj, title: &str) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_gap(18, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let name = Obj::label(card);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    let row = Obj::new_obj(card);
    row.size(lv::pct(100), SIZE_CONTENT);
    row.style_bg_opa(0, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.style_pad_gap(14, 0);
    row.scrollable(false);
    row.event_bubble(true);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row
}

// The two skip buttons, on a page of their own, as the audiobooks': the
// settings page lists what the section does, and how the side buttons are laid
// out is one thing among those rather than the first anybody reads.
fn build_controls_page(cfg: &GuiConfig) -> Obj {
    let screen = Obj::screen();
    let container = settingsrow::page(screen, cfg, "change_controls");
    let back = make_skip_card(container, "back_button");
    SKIP_BACK.set([
        Some(make_skip_choice(back, "-10", podcast::SKIP_SHORT, false)),
        Some(make_skip_choice(back, "-30", podcast::SKIP_LONG, false)),
        Some(make_skip_choice(back, "-60", podcast::SKIP_HUGE, false)),
    ]);
    let forward = make_skip_card(container, "forward_button");
    SKIP_FORWARD.set([
        Some(make_skip_choice(forward, "+10", podcast::SKIP_SHORT, true)),
        Some(make_skip_choice(forward, "+30", podcast::SKIP_LONG, true)),
        Some(make_skip_choice(forward, "+60", podcast::SKIP_HUGE, true)),
    ]);
    refresh_skip_buttons();
    theme::register_refresh(refresh_skip_buttons);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh_skip_buttons());
    switcher::attach_back_gesture(Some(screen));
    screen
}

fn refresh_rows() {
    if let Some(s) = STOP_SWITCH.get() {
        s.set_state(LV_STATE_CHECKED, podcast::stop_at_episode_end());
    }
    // The control centre switches this timer too, so the switch and the
    // wheels are read again rather than trusted from the last visit.
    if let Some(d) = SLEEP_ROW.get() {
        settingsrow::duration_set_minutes(&d, sleeptimer::minutes(Kind::Podcast));
        settingsrow::duration_expanded(&d, sleeptimer::enabled(Kind::Podcast));
        settingsrow::duration_repaint(&d);
    }
    let oldest = podcastcard::oldest_first();
    let [newest_pill, oldest_pill] = ORDER_PILLS.get();
    settingsrow::pill_active(newest_pill, !oldest);
    settingsrow::pill_active(oldest_pill, oldest);
    let margin = podcaststate::margin();
    for (i, p) in MARGIN_PILLS.get().into_iter().enumerate() {
        settingsrow::pill_active(p, MARGIN_VALUES[i] == margin);
    }
}

fn order_cb(_: Event, oldest: i32) {
    if switcher::back_drag_active() {
        return;
    }
    podcastcard::set_oldest_first(oldest != 0);
    refresh_rows();
}

fn margin_cb(_: Event, seconds: i32) {
    if switcher::back_drag_active() {
        return;
    }
    podcaststate::set_margin(seconds);
    refresh_rows();
}

pub(super) fn build(cfg: &GuiConfig) {
    let controls = build_controls_page(cfg);
    CONTROLS.set(Some(controls));

    let screen = Obj::screen();
    let container = settingsrow::page(screen, cfg, "podcast_settings");
    settingsrow::add(container, "change_controls", false, |_| {
        if let Some(c) = CONTROLS.get() {
            switcher::switch_screen(c);
        }
    });
    let (_, stop) = settingsrow::toggle(container, "podcast_stop_at_end_of_episode", |e| {
        podcast::set_stop_at_episode_end(e.target().checked());
    });
    STOP_SWITCH.set(Some(stop));
    // Its own, and not the music one: a stretch set for falling asleep to a
    // podcast should not be counting down over an album the next morning.
    let sleep = settingsrow::toggle_duration(
        container,
        "sleep_timer",
        Some(Box::new(|_| {
            let on = SLEEP_ROW.get().and_then(|d| d.toggle).is_some_and(Obj::checked);
            sleeptimer::set_enabled(Kind::Podcast, on);
            refresh_rows();
        })),
        Some(|_| {
            if let Some(d) = SLEEP_ROW.get() {
                sleeptimer::set_minutes(Kind::Podcast, settingsrow::duration_minutes(&d));
            }
        }),
    );
    settingsrow::duration_set_minutes(&sleep, sleeptimer::minutes(Kind::Podcast));
    SLEEP_ROW.set(Some(sleep));

    // The subscriptions, in and out of other apps.
    settingsrow::add(container, "podcast_opml_import", false, |_| podcastopml::open_import());
    settingsrow::action(container, "podcast_opml_export", |_| podcastopml::export());

    // The podcasts on the card.
    let (_, pills) = settingsrow::pills(container, "podcast_episode_order");
    ORDER_PILLS.set([
        Some(settingsrow::pill(pills, "podcast_order_newest", 0, order_cb)),
        Some(settingsrow::pill(pills, "podcast_order_oldest", 1, order_cb)),
    ]);
    let (_, pills) = settingsrow::pills(container, "podcast_mark_heard_at");
    MARGIN_PILLS.set([
        Some(settingsrow::pill_text(pills, "30 s", 30, margin_cb)),
        Some(settingsrow::pill_text(pills, "60 s", 60, margin_cb)),
        Some(settingsrow::pill_text(pills, "2 min", 120, margin_cb)),
    ]);

    refresh_rows();
    theme::register_refresh(refresh_rows);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh_rows());
    // And when the control centre switches the timer with the page under it.
    screen.on(LV_EVENT_REFRESH, |_| refresh_rows());
    switcher::attach_back_gesture(Some(screen));
    SCREEN.set(Some(screen));
}
