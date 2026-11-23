//! The pull-down control centre (quickpanel.c): dragging down from the status
//! bar slides in a sheet with the round quick controls (tap to switch, hold to
//! open the page), the brightness slider and a now-playing card with its
//! transport. Tap outside or swipe up to put it away.
//!
//! The sheet follows the finger: the status bar drives the downward gesture,
//! the sheet itself the upward one, and both call [`drag_begin`],
//! [`drag_update`] and [`drag_end`].
//!
//! The controls card shows the first [`SLOT_VISIBLE`] buttons. With more, a
//! handle sits under the slider and a drag down stretches the card over the
//! now-playing one, the further buttons opening up between the first lines
//! and the slider; a drag up folds it back before a second one carries the
//! sheet away.

mod buttons;
pub mod layout;

pub use layout::{Button, SLOT_COUNT, SLOT_VISIBLE};

use crate::lv::{self, font, sys::*, Anim, Event, Obj, Timer, Ui, UiRef, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::lv::{OPA_30, OPA_40, OPA_60, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_SWITCH, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{scrolltext, switcher, topbar};
use layout::Layout;
use sonix_system::audio::{player as audio, usbdac};
use sonix_system::bluetooth::btreceiver;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use sonix_system::library::{library as lib, metadata};
use sonix_system::net::wifitransfer;
use sonix_system::playback::{audiobook, device_state, playlist};
use sonix_system::streaming::{podcast as podcastmod, podcastcache, podcastsubs, qobuzcache, qobuzsync, radio, tidalcache, tidalsync};
use std::ffi::c_void;

const PANEL_ANIM_MS: u32 = 180;
const PANEL_POLL_MS: u32 = 700;

// Four round controls to a line: four at 88 px plus their gaps is 394, against
// the roughly 400 px inside the card's padding, so the rest wrap rather than
// shrink.
const CIRCLE_BUTTON_SIZE: i32 = 88;
const CIRCLE_BUTTON_GAP: i32 = 14;
const BUTTONS_PER_LINE: usize = 4;

// How the sheet divides the screen: a strip for the close hint at the bottom,
// small gaps at the top and between the cards, the rest split between them.
const CARD_PADDING: i32 = 20;
const HINT_STRIP_H: i32 = 52;
const CARD_TOP_GAP: i32 = 12;
const CARD_GAP: i32 = 16;
const CARD_ROW_GAP: i32 = 12;
const HANDLE_ROOM: i32 = 24; // under the slider when the card has a handle
const BRIGHT_ROW_H: i32 = 44;
/// The dimmest level on the slider: 0 would put the backlight out.
const BRIGHTNESS_FLOOR: i32 = 1;

// The cards are aligned inside the sheet's content area, so every y below is
// measured from there.
const PANEL_PAD_BOTTOM: i32 = 8;
fn panel_pad_top(cfg: &GuiConfig) -> i32 {
    cfg.padding + 8
}

// A gesture this fast decides by its direction rather than by how far it got:
// a flick never reaches the distance a deliberate drag is measured against.
// The floor keeps the wobble of a tap out of it.
const FLICK_MIN_PX: i32 = 40;
const FLICK_SPEED_PX_S: i32 = 500;

/// How far a drag travels before the release opens or closes rather than
/// snapping back. Fixed pixels: both players have the same 480-wide glass.
const DRAG_COMMIT_PX: i32 = 180;

macro_rules! objs {
    ($($name:ident),* $(,)?) => { $(static $name: Ui<Option<Obj>> = Ui::new(None);)* };
}

objs! {
    VEIL, // the full-screen tap target behind the sheet; it draws nothing
    PANEL, // the sheet, parked above the top edge
    SLIDER, CONTROLS_CARD, NP_CARD,
    QUICK_ROW,  // the first SLOT_VISIBLE buttons
    EXTRA_CLIP, // the window the stretch opens, under the first lines
    EXTRA_ROW,  // the rest, inside that window
    BRIGHT_ROW, // moved down by the stretch
    EXPAND_HANDLE, EXPAND_PILL,
    NP_TITLE, NP_ARTIST, NP_TRANSPORT, NP_PLAY_BTN, NP_PLAY_ICON, NP_REPEAT_BTN, NP_REPEAT_ICON,
    NP_PREV_BTN, NP_NEXT_BTN, NP_PREV_ICON, NP_NEXT_ICON, NP_STAR_BTN, NP_STAR_ICON,
}

static POLL: Ui<Option<Timer>> = Ui::new(None);
static LAYOUT: UiRef<Option<Layout>> = UiRef::new(None);

/// Set while a long press opens a page, so the click that ends the same press
/// does not also toggle the effect.
static LONG_PRESS_CONSUMED: Ui<bool> = Ui::new(false);
static PANEL_OPEN: Ui<bool> = Ui::new(false);
static PANEL_H: Ui<i32> = Ui::new(0);

// The sheet's drag: where it was when the finger went down.
static DRAG_ACTIVE: Ui<bool> = Ui::new(false);
static DRAG_FROM_Y: Ui<i32> = Ui::new(0);
static DRAG_BEGIN_MS: Ui<u32> = Ui::new(0);

// The stretch of the controls card.
static CARD_H_REST: Ui<i32> = Ui::new(0); // both cards' height with nothing past the eighth
static CARD_TOP: Ui<i32> = Ui::new(0);
static CARD_H_BASE: Ui<i32> = Ui::new(0); // the controls card at rest, handle room included
static EXPAND_FULL: Ui<i32> = Ui::new(0); // 0 when nothing is past the eighth
static EXPAND_H: Ui<i32> = Ui::new(0);
static EXPAND_FROM: Ui<i32> = Ui::new(0);
static EXPAND_BEGIN_MS: Ui<u32> = Ui::new(0);

/// Set once a press has moved the sheet or the card, so the click that ends
/// it neither folds the card nor reaches a button.
static PRESS_DRAGGED: Ui<bool> = Ui::new(false);

/// True when the sheet raised the status bar itself (opened over the player,
/// the one page that hides it) and so has to put it away again.
static RAISED_TOPBAR: Ui<bool> = Ui::new(false);

fn tick() -> u32 {
    unsafe { lv_tick_get() }
}

fn elapsed(since: u32) -> u32 {
    unsafe { lv_tick_elaps(since) }
}

fn point() -> Option<(i32, i32)> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut p = lv_point_t { x: 0, y: 0 };
    unsafe { lv_indev_get_point(indev, &mut p) };
    Some((p.x, p.y))
}

/// A flick: fast enough that only the direction counts.
fn is_flick(travel: i32, since: u32) -> bool {
    let ms = elapsed(since) as i32;
    let distance = travel.abs();
    ms > 0 && distance >= FLICK_MIN_PX && distance * 1000 / ms >= FLICK_SPEED_PX_S
}

pub fn is_open() -> bool {
    PANEL_OPEN.get()
}

// ---------------------------------------------------------------------------
// The layout of the round buttons (see layout.rs)
// ---------------------------------------------------------------------------

fn with_layout<R>(f: impl FnOnce(&mut Layout) -> R) -> R {
    LAYOUT.with(|l| {
        let l = l.get_or_insert_with(|| {
            let c = config::main();
            let version = c.get_int("quickpanel", "layout", 1);
            Layout::load(version, |k| c.get("quickpanel", k).unwrap_or("").to_owned())
        });
        f(l)
    })
}

fn order_save() {
    let l = with_layout(|l| l.clone());
    let mut c = config::main();
    l.save(|k, v| c.set("quickpanel", k, v));
    c.set_int("quickpanel", "layout", layout::VERSION);
    c.save();
}

/// Puts the widgets in the grid's order: the first SLOT_VISIBLE into the
/// card's rows, the rest into the block the stretch uncovers. Both are
/// wrapping flexes, so a child's index is its place on screen; a hidden child
/// is skipped by the flex, so an empty place is a button the panel does not
/// draw.
fn order_apply() {
    let (slots, hidden) = with_layout(|l| (l.slots, l.hidden.clone()));
    let (Some(quick), Some(extra)) = (QUICK_ROW.get(), EXTRA_ROW.get()) else { return };
    let widgets = buttons::BUTTONS.get();
    let mut at = 0usize;
    for b in slots.iter().filter_map(|s| Button::from_u8(*s)) {
        let Some(btn) = widgets[b as usize] else { continue };
        let first = at < SLOT_VISIBLE;
        let home = if first { quick } else { extra };
        if btn.parent() != Some(home) {
            btn.set_parent(home);
        }
        btn.hidden(false);
        btn.move_to_index(if first { at } else { at - SLOT_VISIBLE } as i32);
        at += 1;
    }
    for btn in hidden.iter().filter_map(|h| Button::from_u8(*h)).filter_map(|b| widgets[b as usize]) {
        btn.hidden(true);
    }

    // A line and the gap above it for each line of the second block.
    let lines = at.saturating_sub(SLOT_VISIBLE).div_ceil(BUTTONS_PER_LINE) as i32;
    let full = lines * (CIRCLE_BUTTON_SIZE + CIRCLE_BUTTON_GAP);
    EXPAND_FULL.set(full);

    // With a handle the card takes HANDLE_ROOM from the now-playing card,
    // which has height to spare under its transport.
    if CONTROLS_CARD.get().is_some() {
        let room = if full > 0 { HANDLE_ROOM } else { 0 };
        CARD_H_BASE.set(CARD_H_REST.get() + room);
        let np = NP_CARD.obj();
        np.y(CARD_TOP.get() + CARD_H_BASE.get() + CARD_GAP);
        np.height(CARD_H_REST.get() - room);
        EXPAND_HANDLE.obj().hidden(full == 0);
    }
    expand_to(0, false);
}

fn layout_changed() {
    order_save();
    order_apply();
}

/// The buttons in the panel, in order with the empty places left out.
pub fn in_use_count() -> usize {
    with_layout(|l| l.in_use_count())
}

pub fn in_use_at(position: usize) -> Option<Button> {
    with_layout(|l| l.in_use_at(position))
}

/// The buttons left out of the panel.
pub fn hidden_count() -> usize {
    with_layout(|l| l.hidden.len())
}

pub fn hidden_at(position: usize) -> Option<Button> {
    with_layout(|l| l.hidden_at(position))
}

/// Moves `button` to `position` in the panel and saves; a button past the
/// last place pushes the last one out, to the top of the other list.
pub fn move_in_use(button: Button, position: usize) {
    with_layout(|l| l.move_in_use(button, position));
    layout_changed();
}

pub fn move_hidden(button: Button, position: usize) {
    with_layout(|l| l.move_hidden(button, position));
    layout_changed();
}

// ---------------------------------------------------------------------------
// The now-playing card
// ---------------------------------------------------------------------------

fn refresh_repeat_icon() {
    let Some(icon) = NP_REPEAT_ICON.get() else { return };
    let (glyph, active): (&Icon, bool) = match playlist::mode() {
        playlist::Mode::RepeatOne => (&ICON_REPEAT_ONE, true),
        playlist::Mode::RepeatAll => (&ICON_REPEAT_ALL, true),
        playlist::Mode::Shuffle => (&ICON_SHUFFLE, true),
        playlist::Mode::ShuffleRepeat => (&ICON_SHUFFLE_REPEAT, true),
        _ => (&ICON_REPEAT_OFF, false),
    };
    icon.src(&**glyph);
    icon.style_image_recolor(if active { theme::theme().accent } else { lv::rgb(128, 128, 128) }, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
}

fn refresh_now_playing_card() {
    let Some(title) = NP_TITLE.get() else { return };
    let s = device_state::get();

    if s.live {
        // The station on the first line, what it reports on air on the second.
        scrolltext::set(Some(title), &s.metadata.title);
        scrolltext::set(NP_ARTIST.get(), &s.metadata.artist);
    } else if !s.current_file.is_empty() {
        let name = if s.metadata.title.is_empty() {
            s.current_file.rsplit('/').next().unwrap_or("")
        } else {
            &s.metadata.title
        };
        scrolltext::set(Some(title), name);
        // The same name the player line and the screensaver show.
        scrolltext::set(NP_ARTIST.get(), metadata::shown_artist(&s.metadata));
    } else {
        scrolltext::set(Some(title), &tr("quickpanel_no_track"));
        scrolltext::set(NP_ARTIST.get(), "");
    }

    // A live stream cannot be paused: on a radio the button is the stop.
    let playing = s.status == audio::Status::Playing;
    let glyph: &Icon = if s.live && playing {
        &ICON_STOP
    } else if playing {
        &ICON_PAUSE_LARGE
    } else {
        &ICON_PLAY_LARGE
    };
    let play_icon = NP_PLAY_ICON.obj();
    play_icon.src(&**glyph);

    // Greyed out and inert while a station connects, as on the player.
    let connecting = s.live && radio::is_connecting();
    for b in [&NP_PREV_BTN, &NP_PLAY_BTN, &NP_NEXT_BTN].iter().filter_map(|b| b.get()) {
        b.set_state(LV_STATE_DISABLED, connecting);
    }
    // Prev, next and repeat are hidden on a live stream, where they would
    // swap the station for a track out of the queue; prev and next stay for a
    // station from radio.txt, where they move along that list.
    let station_steps = s.live && radio::can_step();
    for b in [&NP_PREV_BTN, &NP_NEXT_BTN, &NP_REPEAT_BTN] {
        if let Some(o) = b.get() {
            let steps = station_steps && !std::ptr::eq(b, &NP_REPEAT_BTN);
            o.hidden(s.live && !steps);
        }
    }

    // On a book or a podcast the transport is a pair of timed jumps, as on the
    // player; prev and next already route through the player, so only the
    // glyphs change here.
    let book = !s.live && audiobook::is_playing();
    let podcast = !s.live && !book && podcastcache::is_episode(&s.current_file);
    let skips = book || podcast;
    let (back, forward) = if book {
        (audiobook::skip_back(), audiobook::skip_forward())
    } else if podcast {
        (podcastmod::skip_back(), podcastmod::skip_forward())
    } else {
        (0, 0)
    };
    if let Some(i) = NP_PREV_ICON.get() {
        let g: &Icon = match (skips, back) {
            (false, _) => &ICON_SKIP_BACK_LARGE,
            (_, audiobook::SKIP_HUGE) => &ICON_PREV_60,
            (_, audiobook::SKIP_LONG) => &ICON_PREV_30,
            _ => &ICON_PREV_10,
        };
        i.src(&**g);
    }
    if let Some(i) = NP_NEXT_ICON.get() {
        let g: &Icon = match (skips, forward) {
            (false, _) => &ICON_SKIP_FORWARD_LARGE,
            (_, audiobook::SKIP_HUGE) => &ICON_NEXT_60,
            (_, audiobook::SKIP_LONG) => &ICON_NEXT_30,
            _ => &ICON_NEXT_10,
        };
        i.src(&**g);
    }

    // Repeat goes away on books and podcasts, a queue of episodes not being an
    // album; the star only on books, on a podcast it follows the feed. As in
    // the C, this runs after the loop above and so decides repeat on its own.
    if let Some(b) = NP_REPEAT_BTN.get() {
        b.hidden(book || podcast);
    }
    if let Some(b) = NP_STAR_BTN.get() {
        b.hidden(book);
    }

    // Accent glyph on a disc that is white under the dark theme and the quiet
    // dark circle under the light one.
    let t = theme::theme();
    play_icon.style_image_recolor(t.accent, 0);
    play_icon.style_image_recolor_opa(OPA_COVER, 0);
    if let Some(b) = NP_PLAY_BTN.get() {
        b.style_bg_color(if t.dark { lv::WHITE } else { t.surface_pressed }, 0);
    }

    // The star reads what a tap would change: the radio favourites, the
    // followed feed, the account (whose mirror is refreshed here, since the
    // player may never have been visited), the library.
    let fav = if let Some(st) = radio::current_station() {
        radio::store::fav_contains(&st.uuid)
    } else if podcast {
        let feed = player::current_podcast_feed().map_or(0, |(id, _)| id);
        podcastsubs::is_followed(feed)
    } else if let Some(t) = account_track(&s.current_file, tidalcache::track_id) {
        let f = tidalsync::SYNC.is_favorite(t);
        tidalsync::SYNC.favorites_refresh(None);
        f
    } else if let Some(q) = account_track(&s.current_file, qobuzcache::track_id) {
        qobuzsync::SYNC.is_favorite(q)
    } else {
        !s.current_file.is_empty() && lib::fav_contains(&s.current_file)
    };
    if let Some(star) = NP_STAR_ICON.get() {
        star.src(if fav { &*ICON_STAR_FILLED } else { &*ICON_STAR });
        star.style_image_recolor(if fav { lv::rgb(246, 211, 45) } else { lv::rgb(150, 150, 150) }, 0);
        star.style_image_recolor_opa(OPA_COVER, 0);
    }

    refresh_repeat_icon();
}

fn account_track(file: &str, id: fn(&str) -> i64) -> Option<i64> {
    if file.is_empty() {
        return None;
    }
    Some(id(file)).filter(|i| *i > 0)
}

fn poll() {
    refresh_now_playing_card();
    // The circles can be turned off by something other than a tap while the
    // panel is open (line out ends when its jack is pulled).
    buttons::refresh();
}

// ---------------------------------------------------------------------------
// Open / close
// ---------------------------------------------------------------------------

/// Restores whatever the page underneath had, once the sheet has finished
/// sliding away. The bar goes back down only if the player is still what is
/// underneath: a long press may have loaded a page meanwhile.
fn restore_topbar() {
    if RAISED_TOPBAR.replace(false) && player::sheet_is_open() {
        topbar::set_hidden(true);
    }
    // And the colours of a page painted in its own, given up under the sheet.
    topbar::tint_hold(false);
}

unsafe extern "C" fn anim_y(obj: *mut c_void, v: i32) {
    lv_obj_set_y(obj.cast(), v);
}

unsafe extern "C" fn hide_when_parked(_a: *mut lv_anim_t) {
    if !PANEL_OPEN.get() {
        VEIL.obj().hidden(true);
        restore_topbar();
    }
}

fn panel_slide_to(y: i32, animate: bool) {
    let panel = PANEL.obj();
    lv::anim_delete(panel, Some(anim_y)); // never race a previous slide
    if !animate {
        panel.y(y);
        if !PANEL_OPEN.get() {
            VEIL.obj().hidden(true);
            restore_topbar();
        }
        return;
    }
    Anim::new(panel, anim_y)
        .values(panel.get_y(), y)
        .duration(PANEL_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .completed(hide_when_parked)
        .start();
}

// ---------------------------------------------------------------------------
// Stretching the controls card
// ---------------------------------------------------------------------------

fn expand_set(h: i32) {
    let Some(card) = CONTROLS_CARD.get() else { return };
    let full = EXPAND_FULL.get();
    let h = h.min(full).max(0);
    EXPAND_H.set(h);
    card.height(CARD_H_BASE.get() + h);
    let clip = EXTRA_CLIP.obj();
    clip.height(h);
    BRIGHT_ROW.obj().style_translate_y(h, 0);

    // In proportion: the second block comes in as the card uncovers it, the
    // card underneath goes out as it is covered, and is taken out altogether
    // once covered so a tap cannot reach its transport.
    let shown = if full > 0 { (OPA_COVER as i32 * h / full) as u8 } else { OPA_TRANSP };
    clip.hidden(h == 0);
    EXTRA_ROW.obj().style_opa(shown, 0);
    let np = NP_CARD.obj();
    np.hidden(full > 0 && h >= full);
    np.style_opa(OPA_COVER - shown, 0);
}

unsafe extern "C" fn expand_anim(_obj: *mut c_void, v: i32) {
    expand_set(v);
}

fn expand_to(h: i32, animate: bool) {
    let Some(card) = CONTROLS_CARD.get() else { return };
    lv::anim_delete(card, Some(expand_anim));
    if !animate {
        expand_set(h);
        return;
    }
    Anim::new(card, expand_anim)
        .values(EXPAND_H.get(), h)
        .duration(PANEL_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .start();
}

fn expand_drag_begin() {
    lv::anim_delete(CONTROLS_CARD.obj(), Some(expand_anim));
    EXPAND_FROM.set(EXPAND_H.get());
    EXPAND_BEGIN_MS.set(tick());
}

/// Past halfway it stays stretched, short of it it folds back; a flick goes
/// the way it was flicked.
fn expand_drag_end() {
    let (h, full) = (EXPAND_H.get(), EXPAND_FULL.get());
    let travel = h - EXPAND_FROM.get();
    let mut open = h * 2 > full;
    if is_flick(travel, EXPAND_BEGIN_MS.get()) {
        open = travel > 0;
    }
    expand_to(if open { full } else { 0 }, true);
}

/// Everything the sheet freshens before it is seen, animated in or dragged.
fn panel_prepare() {
    let slider = SLIDER.obj();
    let max = Some(power::max_brightness()).filter(|m| *m > 0).unwrap_or(100);
    slider.slider_range(BRIGHTNESS_FLOOR, max as i32);
    let value = Some(power::brightness()).filter(|v| *v >= BRIGHTNESS_FLOOR as i64).unwrap_or(max);
    slider.slider_value(value as i32, false);
    slider.style_bg_color(theme::theme().accent, LV_PART_INDICATOR);
    // Built once at startup: the knob outline follows the theme live now.
    theme::apply_slider_knob(Some(slider));

    refresh_now_playing_card();
    buttons::refresh();

    // The sheet always comes in folded.
    expand_to(0, false);
    if let Some(p) = EXPAND_PILL.get() {
        p.style_bg_color(theme::theme().text_primary, 0);
    }

    let veil = VEIL.obj();
    veil.hidden(false);
    veil.move_foreground();

    // The player hides the status bar; the clock, battery and volume belong
    // with these controls.
    if topbar::is_hidden() {
        RAISED_TOPBAR.set(true);
        topbar::set_hidden(false);
    }
    // In the theme's colours, like the sheet it now belongs to, and above it.
    topbar::tint_hold(true);
    topbar::bring_to_front();
}

/// True while something else owns the device (USB DAC, Wi-Fi transfer, the
/// Bluetooth receiver) and the control centre must stay shut. The transfer
/// answers with its switch: the process takes a moment to go.
pub fn blocked() -> bool {
    usbdac::is_active() || wifitransfer::enabled() || btreceiver::is_active()
}

fn poll_timer(run: bool) {
    if let Some(t) = POLL.get() {
        if run {
            t.resume();
        } else {
            t.pause();
        }
    }
}

pub fn open() {
    if PANEL.get().is_none() || PANEL_OPEN.get() || blocked() {
        return;
    }
    PANEL_OPEN.set(true);
    panel_prepare();
    poll_timer(true);
    panel_slide_to(0, true);
}

pub fn close() {
    if PANEL.get().is_none() || !PANEL_OPEN.get() {
        return;
    }
    PANEL_OPEN.set(false);
    poll_timer(false);
    panel_slide_to(-PANEL_H.get(), true);
}

/// Takes the sheet wherever it is (open or parked) and follows the finger.
pub fn drag_begin() {
    let Some(panel) = PANEL.get() else { return };
    if DRAG_ACTIVE.get() {
        return;
    }
    lv::anim_delete(panel, Some(anim_y));
    DRAG_ACTIVE.set(true);
    DRAG_FROM_Y.set(if PANEL_OPEN.get() { 0 } else { -PANEL_H.get() });
    DRAG_BEGIN_MS.set(tick());
    if !PANEL_OPEN.get() {
        panel_prepare();
        panel.y(-PANEL_H.get());
        poll_timer(true); // the card is visible from the first pixel
    }
}

/// `dy` is the finger's travel since the press.
pub fn drag_update(dy: i32) {
    if !DRAG_ACTIVE.get() {
        return;
    }
    PANEL.obj().y((DRAG_FROM_Y.get() + dy).clamp(-PANEL_H.get(), 0));
}

/// Animates to whichever end the release decides: a fixed stretch of travel,
/// or the direction of a flick.
pub fn drag_end() {
    if !DRAG_ACTIVE.replace(false) {
        return;
    }
    let from = DRAG_FROM_Y.get();
    let travel = PANEL.obj().get_y() - from;
    let mut open = if from == 0 { travel > -DRAG_COMMIT_PX } else { travel > DRAG_COMMIT_PX };
    if is_flick(travel, DRAG_BEGIN_MS.get()) {
        open = travel > 0;
    }
    PANEL_OPEN.set(open);
    poll_timer(open);
    panel_slide_to(if open { 0 } else { -PANEL_H.get() }, true);
}

#[derive(Clone, Copy, PartialEq)]
enum Engaged {
    None,
    Sheet,
    Card,
}

static PRESS_START: Ui<(i32, i32)> = Ui::new((0, 0));
static TRACKING: Ui<bool> = Ui::new(false);
static ENGAGED: Ui<Engaged> = Ui::new(Engaged::None);

/// The upward half of the gesture: a drag anywhere on the sheet carries it
/// back out. With buttons past the eighth a drag down stretches the card, and
/// a drag up on a stretched card folds it first.
fn panel_drag(e: Event) {
    let Some(p) = point() else { return };
    if blocked() {
        return;
    }
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        PRESS_START.set(p);
        TRACKING.set(PANEL_OPEN.get());
        ENGAGED.set(Engaged::None);
        PRESS_DRAGGED.set(false);
        return;
    }
    if !TRACKING.get() {
        return;
    }
    let dy = p.1 - PRESS_START.get().1;

    if code == LV_EVENT_PRESSING {
        if ENGAGED.get() == Engaged::None {
            let (h, full) = (EXPAND_H.get(), EXPAND_FULL.get());
            let engaged = if dy <= -8 {
                if h > 0 { Engaged::Card } else { Engaged::Sheet }
            } else if dy >= 8 && full > 0 && h < full {
                Engaged::Card
            } else {
                return; // not a drag yet, or down with nothing to uncover
            };
            ENGAGED.set(engaged);
            PRESS_DRAGGED.set(true);
            if engaged == Engaged::Card {
                expand_drag_begin();
            } else {
                drag_begin();
            }
        }
        if ENGAGED.get() == Engaged::Card {
            expand_set(EXPAND_FROM.get() + dy);
        } else {
            drag_update(dy);
        }
        return;
    }

    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        TRACKING.set(false);
        match ENGAGED.replace(Engaged::None) {
            Engaged::Card => expand_drag_end(),
            Engaged::Sheet => drag_end(),
            Engaged::None => {}
        }
    }
}

// ---------------------------------------------------------------------------
// The transport and the star
// ---------------------------------------------------------------------------

fn play_clicked() {
    player::key_play_pause();
    refresh_now_playing_card();
}

// The on-screen prev/next, as the player's: on a podcast they seek.
fn next_clicked() {
    player::screen_next();
    refresh_now_playing_card();
}

fn prev_clicked() {
    player::screen_prev();
    refresh_now_playing_card();
}

fn repeat_clicked() {
    playlist::cycle_mode();
    refresh_repeat_icon();
}

fn star_changed() {
    refresh_now_playing_card();
    player::refresh_now_playing(); // the player's own star follows at once
}

/// An account star filled on touch: a failure has to be said, on the UI thread.
fn fav_done(fallback: &'static str) -> qobuzsync::Done {
    Box::new(move |ok, err| {
        let msg = if ok { String::new() } else { err.filter(|e| !e.is_empty()).unwrap_or_else(|| tr(fallback)) };
        gui::post(move || {
            if !msg.is_empty() {
                gui::popup_show(&msg);
            }
            star_changed();
        });
    })
}

fn star_clicked() {
    if let Some(st) = radio::current_station() {
        if radio::store::fav_contains(&st.uuid) {
            radio::store::fav_remove(&st.uuid);
        } else {
            radio::store::fav_add(&st);
        }
        star_changed();
        return;
    }
    // A podcast: the star follows the feed, read from the same source as the
    // player's so the two cannot disagree.
    if let Some((id, feed)) = player::current_podcast_feed() {
        if podcastsubs::is_followed(id) {
            podcastsubs::unfollow(id);
        } else {
            podcastsubs::follow(&feed);
        }
        star_changed();
        return;
    }
    let s = device_state::get();
    if s.current_file.is_empty() {
        return;
    }
    // An account's track goes to the account: a cache path dies soon.
    if let Some(q) = account_track(&s.current_file, qobuzcache::track_id) {
        let want = !qobuzsync::SYNC.is_favorite(q);
        qobuzsync::SYNC.favorite_toggle(q, want, Some(fav_done("qobuz_favourites_failed")));
        star_changed(); // the local mirror already flipped
        return;
    }
    if let Some(t) = account_track(&s.current_file, tidalcache::track_id) {
        let want = !tidalsync::SYNC.is_favorite(t);
        tidalsync::SYNC.favorite_toggle(t, want, Some(fav_done("tidal_favourites_failed")));
        star_changed();
        return;
    }
    let title = if s.metadata.title.is_empty() {
        s.current_file.rsplit('/').next().unwrap_or("").to_owned()
    } else {
        s.metadata.title.clone()
    };
    lib::fav_toggle(&s.current_file, &title, &s.metadata.artist);
    star_changed();
}

/// Closes the sheet and opens `screen`. The player is a sheet on the top
/// layer, so it goes down first and leaving the page comes back into it.
fn open_page(screen: Option<Obj>) {
    LONG_PRESS_CONSUMED.set(true);
    close();
    let Some(screen) = screen else { return };
    let from_player = player::sheet_is_open();
    if from_player {
        player::sheet_close(false);
    }
    if screen == lv::screen_active() {
        return; // already there: switching would record a step nobody took
    }
    switcher::switch_screen(screen);
    if from_player {
        switcher::set_player_return(Some(screen));
    }
}

/// The card above its buttons is the way to the player. A tap only, and not
/// on the row of buttons or the edge round them.
fn np_card_clicked(e: Event) {
    if PRESS_DRAGGED.get() || e.target() != NP_CARD.obj() {
        return;
    }
    if let (Some((_, y)), Some(row)) = (point(), NP_TRANSPORT.get()) {
        if y >= row.coords().y1 {
            return;
        }
    }
    let s = device_state::get();
    if !s.live && s.current_file.is_empty() {
        return; // nothing playing, and no player to show
    }
    close();
    if !player::sheet_is_open() {
        player::refresh_now_playing();
        if let Some(p) = screens::PLAYER.get() {
            switcher::switch_screen(p);
        }
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// The rounded surface each half of the panel sits on. Presses bubble to the
/// sheet, whose drag carries the panel out from anywhere on it.
fn make_card(parent: Obj, width: i32, height: i32, top_y: i32) -> Obj {
    let card = Obj::new_obj(parent);
    card.ignore_layout(true);
    card.size(width, height);
    card.align(LV_ALIGN_TOP_MID, 0, top_y);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(20, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(CARD_PADDING, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card
}

/// A transparent container that passes presses on: rows inside the cards.
fn make_row(parent: Obj) -> Obj {
    let row = Obj::new_obj(parent);
    row.style_bg_opa(OPA_TRANSP, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.scrollable(false);
    row.event_bubble(true);
    row
}

/// A bare glyph button for the transport row.
fn make_flat_button(parent: Obj, size: i32, cb: fn()) -> Obj {
    let btn = Obj::button(parent);
    btn.size(size, size);
    btn.style_bg_opa(OPA_TRANSP, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.style_pad_all(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| cb());
    btn
}

fn transport_icon(btn: Obj, glyph: &'static Icon) -> Obj {
    let icon = Obj::image(btn);
    icon.src(&**glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    icon.center();
    icon
}

pub fn init(cfg: &GuiConfig) {
    let panel_h = cfg.screen_height;
    PANEL_H.set(panel_h);

    // No background: it only collects the tap that closes the sheet. A
    // translucent veil would be a full-screen blend every frame of the slide.
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_opa(OPA_TRANSP, 0);
    veil.bare();
    veil.hidden(true);
    veil.on(LV_EVENT_CLICKED, |_| close());
    VEIL.set(Some(veil));

    // The sheet fills the whole screen.
    let panel = Obj::new_obj(veil);
    panel.size(cfg.screen_width, panel_h);
    panel.pos(0, -panel_h);
    panel.add_style(&STYLE_SCREEN, 0);
    panel.style_radius(0, 0);
    panel.style_border_width(0, 0);
    panel.style_pad_hor(cfg.padding, 0);
    panel.style_pad_top(panel_pad_top(cfg), 0);
    panel.style_pad_bottom(PANEL_PAD_BOTTOM, 0);
    panel.style_pad_gap(14, 0);
    panel.scrollable(false);
    panel.event_bubble(false);
    panel.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        panel.on(code, panel_drag);
    }
    PANEL.set(Some(panel));

    // Two equal cards under the status bar, measured inside the sheet's
    // padding, which is where LVGL aligns them.
    let content_h = panel_h - panel_pad_top(cfg) - PANEL_PAD_BOTTOM;
    let top_inset = (cfg.top_bar_height - panel_pad_top(cfg) + CARD_TOP_GAP).max(0);
    let card_w = cfg.screen_width - 2 * cfg.padding;
    let card_h = ((content_h - top_inset - HINT_STRIP_H - CARD_GAP) / 2).max(160);

    // --- First card: the quick controls. ---
    let controls = make_card(panel, card_w, card_h, top_inset);
    CONTROLS_CARD.set(Some(controls));
    CARD_H_REST.set(card_h);
    CARD_H_BASE.set(card_h);
    CARD_TOP.set(top_inset);
    controls.flex_flow(LV_FLEX_FLOW_COLUMN);
    // The buttons take the height above the slider, their lines centred in it;
    // a fixed height, so the slider stays put while the card stretches.
    controls.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    controls.style_pad_gap(CARD_ROW_GAP, 0);
    let row_h = card_h - 2 * CARD_PADDING - BRIGHT_ROW_H - CARD_ROW_GAP;

    let row = make_row(controls);
    row.size(lv::pct(100), row_h);
    row.style_pad_gap(CIRCLE_BUTTON_GAP, 0);
    row.style_pad_row(CIRCLE_BUTTON_GAP, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    row.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    QUICK_ROW.set(Some(row));
    buttons::create(row);

    let bright = make_row(controls);
    bright.size(lv::pct(100), BRIGHT_ROW_H);
    // The knob is centred on the value, so at full scale half of it falls past
    // the track's end; the row clips, so the track stops 13 px short.
    bright.style_pad_right(13, 0);
    bright.style_pad_gap(18, 0);
    bright.flex_flow(LV_FLEX_FLOW_ROW);
    bright.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    BRIGHT_ROW.set(Some(bright));

    let sun = Obj::image(bright);
    sun.src(&*ICON_SUN);
    sun.add_style(&STYLE_ICON, 0);
    sun.style_image_recolor_opa(OPA_COVER, 0);

    let t = theme::theme();
    let slider = Obj::slider(bright);
    slider.height(10);
    slider.flex_grow(1);
    slider.slider_range(BRIGHTNESS_FLOOR, 100);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    slider.style_bg_color(t.text_secondary, LV_PART_MAIN);
    slider.style_bg_opa(OPA_40, LV_PART_MAIN);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    slider.style_bg_color(t.accent, LV_PART_INDICATOR);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    slider.style_bg_color(lv::WHITE, LV_PART_KNOB);
    theme::apply_slider_knob(Some(slider));
    slider.style_pad_all(8, LV_PART_KNOB);
    slider.style_shadow_width(8, LV_PART_KNOB);
    slider.style_shadow_opa(OPA_30, LV_PART_KNOB);
    slider.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    slider.ext_click_area(18);
    slider.on(LV_EVENT_VALUE_CHANGED, move |_| power::set_brightness(slider.get_slider_value() as i64));
    slider.on(LV_EVENT_RELEASED, move |_| {
        let mut c = config::main();
        c.set_int("screen", "brightness", slider.get_slider_value() as i64);
        c.save();
    });
    SLIDER.set(Some(slider));

    // The buttons past the eighth: a window outside the flex, starting where
    // the first two lines end, opening as tall as the stretch while the slider
    // moves down as much. It clips them, so the stretch uncovers them.
    let first_lines = (SLOT_VISIBLE / BUTTONS_PER_LINE) as i32;
    let first_h = first_lines * CIRCLE_BUTTON_SIZE + (first_lines - 1) * CIRCLE_BUTTON_GAP;
    let clip = Obj::new_obj(controls);
    clip.remove_style_all();
    clip.ignore_layout(true);
    clip.size(lv::pct(100), 0);
    clip.pos(0, (row_h + first_h) / 2); // the grid's lines are centred in the row
    clip.scrollable(false);
    clip.event_bubble(true);
    clip.hidden(true);
    EXTRA_CLIP.set(Some(clip));

    let extra = make_row(clip);
    extra.size(lv::pct(100), SIZE_CONTENT);
    extra.pos(0, CIRCLE_BUTTON_GAP);
    extra.style_pad_gap(CIRCLE_BUTTON_GAP, 0);
    extra.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    extra.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    EXTRA_ROW.set(Some(extra));

    // The handle: a short line in the band under the slider, travelling down
    // with the edge. The strip round it is what a tap finds.
    let handle = make_row(controls);
    handle.ignore_layout(true);
    handle.size(160, HANDLE_ROOM + CARD_PADDING);
    handle.align(LV_ALIGN_BOTTOM_MID, 0, CARD_PADDING);
    handle.style_shadow_width(0, 0);
    handle.on(LV_EVENT_CLICKED, |_| {
        if !PRESS_DRAGGED.get() {
            expand_to(if EXPAND_H.get() > 0 { 0 } else { EXPAND_FULL.get() }, true);
        }
    });
    EXPAND_HANDLE.set(Some(handle));

    let pill = Obj::new_obj(handle);
    pill.size(36, 5);
    pill.center();
    pill.style_radius(RADIUS_CIRCLE, 0);
    pill.style_bg_color(t.text_primary, 0);
    pill.style_bg_opa(OPA_40, 0);
    pill.style_border_width(0, 0);
    pill.style_shadow_width(0, 0);
    pill.clickable(false);
    EXPAND_PILL.set(Some(pill));

    // --- Second card: what is playing, and its transport. ---
    let np = make_card(panel, card_w, card_h, top_inset + card_h + CARD_GAP);
    np.flex_flow(LV_FLEX_FLOW_COLUMN);
    np.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    np.style_pad_gap(6, 0);
    np.on(LV_EVENT_CLICKED, np_card_clicked);
    NP_CARD.set(Some(np));

    // Each line exactly one line of its font high: a scrolling label shorter
    // than its text scrolls upwards instead of sideways.
    for (slot, f, style) in [(&NP_TITLE, font::ui26(), &STYLE_TEXT), (&NP_ARTIST, font::ui22(), &STYLE_TEXT_DIM)] {
        let l = Obj::label(np);
        l.width(lv::pct(100));
        l.height(f.line_height());
        l.add_style(style, 0);
        l.style_text_font(f, 0);
        l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        scrolltext::apply(Some(l));
        slot.set(Some(l));
    }

    let transport = make_row(np);
    transport.size(lv::pct(100), 96);
    transport.flex_flow(LV_FLEX_FLOW_ROW);
    transport.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    transport.style_pad_column(4, 0);
    transport.style_pad_top(10, 0);
    NP_TRANSPORT.set(Some(transport));

    // Repeat pinned left, the star right, the transport centred between them:
    // the player's arrangement.
    let repeat = make_flat_button(transport, 56, repeat_clicked);
    repeat.ignore_layout(true);
    repeat.align(LV_ALIGN_LEFT_MID, 0, 0);
    let repeat_icon = Obj::image(repeat);
    repeat_icon.center();
    NP_REPEAT_BTN.set(Some(repeat));
    NP_REPEAT_ICON.set(Some(repeat_icon));

    let prev = make_flat_button(transport, 76, prev_clicked);
    NP_PREV_ICON.set(Some(transport_icon(prev, &ICON_SKIP_BACK_LARGE)));
    NP_PREV_BTN.set(Some(prev));

    // The neutral circle the other round controls use.
    let play = make_flat_button(transport, 84, play_clicked);
    play.style_radius(RADIUS_CIRCLE, 0);
    play.add_style(&STYLE_SWITCH, 0);
    play.style_bg_opa(OPA_COVER, 0);
    let play_icon = Obj::image(play);
    play_icon.add_style(&STYLE_ICON, 0);
    play_icon.center();
    NP_PLAY_BTN.set(Some(play));
    NP_PLAY_ICON.set(Some(play_icon));

    let next = make_flat_button(transport, 76, next_clicked);
    NP_NEXT_ICON.set(Some(transport_icon(next, &ICON_SKIP_FORWARD_LARGE)));
    NP_NEXT_BTN.set(Some(next));
    // The look of the three while a station connects.
    for b in [prev, play, next] {
        b.style_opa(OPA_40, LV_STATE_DISABLED);
    }

    let star = make_flat_button(transport, 56, star_clicked);
    star.ignore_layout(true);
    star.align(LV_ALIGN_RIGHT_MID, 0, 0);
    let star_icon = Obj::image(star);
    star_icon.center();
    NP_STAR_BTN.set(Some(star));
    NP_STAR_ICON.set(Some(star_icon));

    // The way out: a home-indicator line rather than a chevron, since dragging
    // is what closes the panel. Not clickable: a finger on it talks to the
    // sheet, where the gesture lives. Flush with the content box's bottom,
    // which centres it in the band under the last card.
    let close_btn = Obj::new_obj(panel);
    close_btn.ignore_layout(true);
    close_btn.size(140, HINT_STRIP_H - 8);
    close_btn.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    close_btn.style_bg_opa(OPA_TRANSP, 0);
    close_btn.style_shadow_width(0, 0);
    close_btn.style_border_width(0, 0);
    close_btn.style_pad_all(0, 0);
    close_btn.clickable(false);
    close_btn.scrollable(false);
    let hint = Obj::image(close_btn);
    hint.src(&*ICON_CONTROL_CENTER_LINE);
    hint.add_style(&STYLE_ICON, 0);
    hint.style_image_opa(OPA_60, 0);
    hint.center();

    // The controls card in front of the now-playing one, which it covers when
    // stretched.
    controls.move_to_index(np.index());

    // Built in the order above, then arranged into the user's.
    order_apply();

    let timer = Timer::new(PANEL_POLL_MS, |_| poll());
    timer.pause();
    POLL.set(Some(timer));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn builds_and_stretches() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            assert!(!is_open());
            PANEL.obj().update_layout();
            assert_eq!(PANEL.obj().get_y(), -H);
            // All sixteen in use put two lines into the stretch.
            with_layout(|l| {
                for b in Button::ALL {
                    l.move_in_use(b, 0);
                }
            });
            order_apply();
            assert_eq!(in_use_count(), SLOT_COUNT);
            assert_eq!(EXPAND_FULL.get(), 2 * (CIRCLE_BUTTON_SIZE + CIRCLE_BUTTON_GAP));
            expand_set(EXPAND_FULL.get());
            assert!(NP_CARD.obj().is_hidden());
            expand_set(0);
            assert!(!NP_CARD.obj().is_hidden());
            crate::lv::timer_handler();
        });
    }
}
