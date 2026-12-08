//! The now-playing page (player.c): a sheet that slides in over whatever is
//! on screen, with the artwork on top and the controls under it, in three
//! arrangements; the words beside the sleeve; the transport and the poll
//! that keeps it all in step with the playback thread.

mod layout;
mod lyrics;
mod modes;
mod sheet;
mod track;
mod transport;

pub use lyrics::reload as lyrics_reload;
pub use modes::queue_position;
pub use sheet::*;
pub use track::{backdrop_image, cover_copy, cover_image, current_podcast_feed};
pub use transport::{key_chapter_next, key_chapter_prev, key_next, key_play_pause, key_prev, key_seek, key_seek_end, screen_next, screen_prev};

use layout::{chrome_accent, playing_local_file};
use modes::*;
use track::{reload_cover, update_fav_button};
use transport::{update_repeat_button, update_speed_button};

use crate::lv::{font, sys::*, Anim, Event, Obj, Timer, Ui, UiRef, SIZE_CONTENT, RADIUS_CIRCLE};
use crate::lv::{OPA_30, OPA_40, OPA_70, OPA_80, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::{coverloader, cover::{self, CoverImage}, lyricsearch};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_ICON, STYLE_PANEL, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, quickpanel, scrolltext, switcher, toast, topbar};
use crate::standby;
use sonix_system::audio::{player as audio, readahead, waveform};
use sonix_system::bluetooth::btreceiver;
use sonix_system::core::lang::tr;
use sonix_system::core::{config, utils};
use sonix_system::device::{led, power};
use sonix_system::gearboy;
use sonix_system::log_info;
use sonix_system::net::wifi;
use sonix_system::playback::{audiobook, device_state, playlist, sleeptimer};
use sonix_system::remote::{airplay, dlna};
use sonix_system::streaming::{podcast as podcastmod, podcastcache, qobuzcache, radio, tidalcache};
use std::ffi::c_void;

const BARS: usize = waveform::BARS;

/// The poll: fast while playing, slow (never off) while stopped -- a track
/// change reads STOPPED for a moment.
const POLL_PERIOD_PLAYING_MS: u32 = 500;
const POLL_PERIOD_IDLE_MS: u32 = 2000;
/// Past their 56 px the corner buttons take a tap this much further.
const CORNER_BTN_EXT_CLICK: i32 = 20;
/// The bar carried forward between polls from the clock.
const SMOOTH_PERIOD_MS: u32 = 60;
/// Fast polls after a stop: the window the queue needs.
const POLLS_FAST_AFTER_STOP: i32 = 4;
const PLAYER_MENU_MIN_HEIGHT: i32 = 210;
/// The controls block on the R3 Pro II; a taller panel spreads its spare.
const PLAYER_MENU_REF_HEIGHT: i32 = 240;
const PLAYER_MENU_PAD_VER: i32 = 10;
const PLAYER_MENU_GAP: i32 = 12;
const STUDIO_CONTROLS_H: i32 = 172;
const BADGE_INSET: i32 = 14;
const PROGRESS_TRACK_HEIGHT: i32 = 10;
const PROGRESS_KNOB_GROW: i32 = 9;
const PROGRESS_KNOB_RING: i32 = 5;
const WAVE_HEIGHT: i32 = 64;
const WAVE_BAR_GAP: i32 = 3;
const WAVE_MIN_BAR: i32 = 3;
const WAVE_PAST_OPA: u8 = 255;
const WAVE_TODO_OPA: u8 = 80;
const ALT_PAD: i32 = 16;
const ALT_FAV_SIZE: i32 = 64;
const ALT_PILL_PAD_H: i32 = 18;
const ALT_PILL_PAD_V: i32 = 8;
const ALT_EXT_CLICK: i32 = 14;
const FAV_BTN_W: i32 = 48;
const FAV_BTN_H: i32 = 44;
const ALT_SURFACE_SAT: i32 = 34;
const ALT_SURFACE_LUMA: i32 = 58;
const ALT_MARK_SAT: i32 = 72;
const ALT_MARK_LUMA: i32 = 196;
const STUDIO_MARGIN: i32 = 14;
const STUDIO_HEAD_H: i32 = 78;
const STUDIO_COVER_GAP: i32 = 24;
const STUDIO_BADGE_GAP: i32 = 6;
const STUDIO_QUALITY_GAP: i32 = 10;
const STUDIO_QUALITY_H: i32 = 30;
const STUDIO_BOTTOM: i32 = 10;
const STUDIO_COVER_MAX_PCT: i32 = 83;
const COVER_POLL_MS: u32 = 30;

/// The arrangements, by the numbers the config keeps (the pills say Normal,
/// Waveform and Alternative).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(i64)]
pub enum Layout {
    #[default]
    Standard = 0,
    Alternative = 1,
    Studio = 2,
}

/// Every widget of the page, built once.
#[derive(Clone, Copy, Default)]
pub(super) struct W {
    player_menu: Option<Obj>,
    play_btn: Option<Obj>,
    play_btn_icon: Option<Obj>,
    song_title: Option<Obj>,
    song_artist: Option<Obj>,
    format_label: Option<Obj>,
    fav_btn: Option<Obj>,
    fav_btn_icon: Option<Obj>,
    controls_row: Option<Obj>,
    progress_slider: Option<Obj>,
    elapsed_label: Option<Obj>,
    remaining_label: Option<Obj>,
    queue_position_label: Option<Obj>,
    repeat_btn: Option<Obj>,
    repeat_btn_icon: Option<Obj>,
    speed_btn: Option<Obj>,
    speed_btn_icon: Option<Obj>,
    prev_btn: Option<Obj>,
    prev_icon: Option<Obj>,
    next_btn: Option<Obj>,
    next_icon: Option<Obj>,
    more_btn: Option<Obj>,
    more_btn_icon: Option<Obj>,
    below_slider: Option<Obj>,
    cover_panel: Option<Obj>,
    cover_img: Option<Obj>,
    cover_placeholder: Option<Obj>,
    live_badge: Option<Obj>,
    qobuz_badge: Option<Obj>,
    tidal_badge: Option<Obj>,
    podcast_badge: Option<Obj>,
    song_text: Option<Obj>,
    song_side: Option<Obj>,
    alt_text_col: Option<Obj>,
    alt_title_pill: Option<Obj>,
    alt_artist_pill: Option<Obj>,
    alt_fav_circle: Option<Obj>,
    wave_box: Option<Obj>,
    wave_canvas: Option<Obj>,
    studio_bg: Option<Obj>,
    studio_box: Option<Obj>,
    studio_head: Option<Obj>,
    studio_text_col: Option<Obj>,
    studio_cover: Option<Obj>,
    studio_empty: Option<Obj>,
    studio_empty_icon: Option<Obj>,
    studio_quality: Option<Obj>,
    studio_quality_icon: Option<Obj>,
}

static WIDGETS: UiRef<W> = UiRef::new(W {
    player_menu: None, play_btn: None, play_btn_icon: None, song_title: None, song_artist: None,
    format_label: None, fav_btn: None, fav_btn_icon: None, controls_row: None, progress_slider: None,
    elapsed_label: None, remaining_label: None, queue_position_label: None, repeat_btn: None,
    repeat_btn_icon: None, speed_btn: None, speed_btn_icon: None, prev_btn: None, prev_icon: None,
    next_btn: None, next_icon: None, more_btn: None, more_btn_icon: None, below_slider: None,
    cover_panel: None, cover_img: None, cover_placeholder: None, live_badge: None, qobuz_badge: None,
    tidal_badge: None, podcast_badge: None, song_text: None, song_side: None, alt_text_col: None,
    alt_title_pill: None, alt_artist_pill: None, alt_fav_circle: None, wave_box: None, wave_canvas: None,
    studio_bg: None, studio_box: None, studio_head: None, studio_text_col: None, studio_cover: None,
    studio_empty: None, studio_empty_icon: None, studio_quality: None, studio_quality_icon: None,
});

pub(super) fn w() -> W {
    WIDGETS.with(|w| *w)
}

/// Why a "what is it" question is out.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum IdState {
    #[default]
    Idle,
    /// Is the next track's picture the one already up?
    NewTrack,
    /// What is the picture that just went up?
    Measure,
}

/// The pictures on screen and the questions about them.
#[derive(Default)]
struct CoverState {
    cover: Option<CoverImage>,
    backdrop: Option<CoverImage>,
    /// The path whose artwork is up (a station's text changes often).
    shown_path: String,
    /// What the artwork IS (cover::source_id), 0 when not known.
    shown_id: u64,
    /// The id of the picture being decoded, when known before.
    incoming_id: u64,
    id_state: IdState,
    request_outstanding: bool,
}

static COVER: UiRef<CoverState> = UiRef::new(CoverState {
    cover: None,
    backdrop: None,
    shown_path: String::new(),
    shown_id: 0,
    incoming_id: 0,
    id_state: IdState::Idle,
    request_outstanding: false,
});

// Timers.
static PROGRESS_TIMER: Ui<Option<Timer>> = Ui::new(None);
static SMOOTH_TIMER: Ui<Option<Timer>> = Ui::new(None);
/// Only while a sleep timer counts.
static SLEEP_TIMER: Ui<Option<Timer>> = Ui::new(None);
static COVER_POLL_TIMER: Ui<Option<Timer>> = Ui::new(None);
static COVER_RELEASE_CB: Ui<Option<fn()>> = Ui::new(None);

// The sheet.
static SHEET_OPEN: Ui<bool> = Ui::new(false);
static SHEET_WIDTH: Ui<i32> = Ui::new(0);
static SHEET_UNDER: Ui<Option<Obj>> = Ui::new(None);
static DRAG_COMMITTED: Ui<bool> = Ui::new(false);
/// "Always show the status bar".
static BAR_ALWAYS: Ui<bool> = Ui::new(false);
static BAR_HEIGHT: Ui<i32> = Ui::new(0);

// Progress.
static PROGRESS_ANCHOR: Ui<(f64, u32)> = Ui::new((0.0, 0));
static PROGRESS_RUNNING: Ui<bool> = Ui::new(false);
static POLLS_SINCE_STOP: Ui<i32> = Ui::new(POLLS_FAST_AFTER_STOP);
static CURRENT_TOTAL_LENGTH: Ui<f64> = Ui::new(0.0);
/// The stretch of the file the bar stands for: (start, length).
static VIEW: Ui<(f64, f64)> = Ui::new((0.0, 0.0));
static WAS_LIVE: Ui<bool> = Ui::new(false);
static LAST_SERIAL: Ui<u32> = Ui::new(0);
static BOOK_LAST_STATUS: Ui<audio::Status> = Ui::new(audio::Status::Stopped);
static EPISODE_LAST_STATUS: Ui<audio::Status> = Ui::new(audio::Status::Stopped);
/// A remote's play/pause key held: stepping, and whether to pause at the end.
static HOLD_SEEK_ACTIVE: Ui<bool> = Ui::new(false);
static HOLD_SEEK_WAS_PAUSED: Ui<bool> = Ui::new(false);

// What plays.
static LIVE_MODE: Ui<bool> = Ui::new(false);
static LIVE_TRANSPORT_HIDDEN: Ui<bool> = Ui::new(false);
static LIVE_CUSTOM_NAV: Ui<bool> = Ui::new(false);
static CONNECTING_SHOWN: Ui<bool> = Ui::new(false);
static AUDIOBOOK_MODE: Ui<bool> = Ui::new(false);
static PODCAST_MODE: Ui<bool> = Ui::new(false);
static AUDIOBOOK_HAS_CHAPTERS: Ui<bool> = Ui::new(false);
static SKIP_SHOWN: Ui<(i32, i32)> = Ui::new((0, 0));
static AUDIOBOOK_MODE_VALID: Ui<bool> = Ui::new(false);
static CHROME_OVER_COVER: Ui<bool> = Ui::new(false);

// The arrangements.
static LAYOUT_CHOICE: Ui<Layout> = Ui::new(Layout::Standard);
static LAYOUT_ALT_NOW: Ui<bool> = Ui::new(false);
static LAYOUT_STUDIO_NOW: Ui<bool> = Ui::new(false);
static LAYOUT_WAVE_NOW: Ui<bool> = Ui::new(false);
/// The sleeve's colour, 0 without one.
static ALBUM_TONE: Ui<u32> = Ui::new(0);
static COVER_ACCENT: Ui<bool> = Ui::new(false);
static STUDIO_UP: Ui<bool> = Ui::new(false);
static COVER_BOX: Ui<(i32, i32)> = Ui::new((0, 0));
static STUDIO_BOX: Ui<(i32, i32)> = Ui::new((0, 0));
/// The controls block's size, and Studio's full-screen backdrop height.
static BACKDROP_SIZE: Ui<(i32, i32, i32)> = Ui::new((0, 0, 0));
static BACKDROP_IS_STUDIO: Ui<bool> = Ui::new(false);
static MENU_PAD_VER: Ui<i32> = Ui::new(PLAYER_MENU_PAD_VER);
static MENU_GAP: Ui<i32> = Ui::new(PLAYER_MENU_GAP);

// The shape of the track.
static WAVE_BUF: UiRef<Vec<u8>> = UiRef::new(Vec::new());
static WAVE_W: Ui<i32> = Ui::new(0);
static WAVE_BARS: Ui<[u8; BARS]> = Ui::new([0; BARS]);
static WAVE_READY: Ui<i32> = Ui::new(0);
static WAVE_DRAWN: Ui<i32> = Ui::new(-1);
static WAVE_DRAWN_TONE: Ui<u32> = Ui::new(1);

/// The marks' place over the artwork: under the status bar when it stays up.
fn badge_top() -> i32 {
    BADGE_INSET + if BAR_ALWAYS.get() { BAR_HEIGHT.get() } else { 0 }
}

use sheet::bar_over_player_update;
use track::has_cover;

/// Registers a callback run right before the artwork is freed (the
/// screensaver borrows it); one at a time.
pub fn set_cover_release_cb(cb: Option<fn()>) {
    COVER_RELEASE_CB.set(cb);
}

/// The size Standard draws the cover at; 0 x 0 before the player is built.
pub fn cover_box() -> (i32, i32) {
    COVER_BOX.get()
}

/// Hand-set colours repainted, and the blurred artwork rebuilt.
fn refresh_theme() {
    let w = w();
    let Some(cp) = w.cover_panel else { return };
    let t = theme::theme();
    if let Some(sb) = w.studio_box {
        sb.style_bg_color(t.screen_bg, 0);
    }
    cp.style_bg_color(t.cover_bg, 0);
    if let Some(p) = w.cover_placeholder {
        p.style_image_recolor(t.text_secondary, 0);
    }
    // Over a cover always the dark treatment; only the plain panel follows.
    cover::set_backdrop_light(false);
    if let Some(s) = w.progress_slider {
        s.style_bg_color(chrome_accent(), LV_PART_INDICATOR);
        s.style_bg_color(chrome_accent(), LV_PART_KNOB);
    }
    layout::set_over_cover(CHROME_OVER_COVER.get());
    update_repeat_button();
    update_speed_button();
    track::refresh_cover(&device_state::get().current_file);
    lyrics::look_again();
}

/// Studio stretches the panel down over the top of the controls, where the
/// taller shape of the track can reach: presses there go to the slider.
unsafe extern "C" fn cover_panel_hit_test(e: *mut lv_event_t) {
    let info = lv_event_get_hit_test_info(e);
    let Some(wb) = w().wave_box.filter(|b| !b.is_hidden()) else { return };
    if info.is_null() {
        return;
    }
    let a = wb.coords();
    let p = &*(*info).point;
    if p.x >= a.x1 && p.x <= a.x2 && p.y >= a.y1 && p.y <= a.y2 {
        (*info).res = false;
    }
}

fn plain(parent: Obj) -> Obj {
    let o = Obj::new_obj(parent);
    o.style_bg_opa(0, 0);
    o.style_border_width(0, 0);
    o.style_radius(0, 0);
    o.style_pad_all(0, 0);
    o.scrollable(false);
    o
}

fn bare_child(parent: Obj) -> Obj {
    let o = Obj::new_obj(parent);
    o.remove_style_all();
    o.scrollable(false);
    o.clickable(false);
    o
}

fn corner_btn(parent: Obj, f: impl FnMut(Event) + 'static, align: lv_align_t) -> Obj {
    let b = Obj::button(parent);
    b.ignore_layout(true);
    b.size(56, 56);
    b.style_bg_opa(0, 0);
    b.style_shadow_width(0, 0);
    b.on(LV_EVENT_CLICKED, f);
    b.align(align, 0, 0);
    // The glyph stays 56 px; the tap area grows to the row.
    b.ext_click_area(CORNER_BTN_EXT_CLICK);
    b
}

fn transport_btn(parent: Obj, icon: &'static Icon, f: fn()) -> (Obj, Obj) {
    // No chrome: plain glyphs read better on the blurred artwork.
    let b = Obj::button(parent);
    b.size(76, 76);
    b.style_bg_opa(0, 0);
    b.style_shadow_width(0, 0);
    let i = Obj::image(b);
    i.src(icon);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b.on(LV_EVENT_CLICKED, move |_| f());
    b.style_opa(OPA_40, LV_STATE_DISABLED); // see apply_connecting
    (b, i)
}

fn badge_image(parent: Obj, icon: &'static Icon) -> Obj {
    let b = Obj::image(parent);
    b.src(icon);
    b.align(LV_ALIGN_TOP_RIGHT, -BADGE_INSET, badge_top());
    b.hidden(true);
    b
}

/// Builds the sheet: artwork, controls and the poll that drives them.
pub fn init(cfg: &GuiConfig) {
    let Some(screen) = crate::screens::PLAYER.get() else { return };
    coverloader::start();
    // The next track's picture is not read ahead when the cover has no use.
    readahead::set_picture_known(Some(cover::picture_known));
    screen.add_style(&STYLE_SCREEN, 0);
    SHEET_WIDTH.set(cfg.screen_width);
    screen.size(cfg.screen_width, cfg.screen_height);
    screen.bare();
    screen.pos(cfg.screen_width, 0);
    screen.hidden(true);
    // The artwork a square as wide as the screen; on a short panel it gives
    // up height rather than the controls.
    let mut cover_size = cfg.screen_width;
    let mut menu_h = cfg.screen_height - cover_size;
    if menu_h < PLAYER_MENU_MIN_HEIGHT {
        menu_h = PLAYER_MENU_MIN_HEIGHT;
        cover_size = (cfg.screen_height - menu_h).max(64);
    }
    COVER_BOX.set((cover_size, cover_size));
    BACKDROP_SIZE.set((cfg.screen_width, menu_h, cfg.screen_height));

    let mut wd = W::default();
    // The controls block: its background the track's artwork, flipped and
    // blurred; the panel colour shows through without one.
    let menu = Obj::new_obj(screen);
    menu.size(cfg.screen_width, menu_h);
    menu.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    menu.add_style(&STYLE_PANEL, 0);
    menu.flex_flow(LV_FLEX_FLOW_COLUMN);
    menu.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    menu.style_border_width(0, 0);
    menu.style_radius(0, 0);
    menu.style_pad_hor(cfg.padding, 0);
    let spare = menu_h - PLAYER_MENU_REF_HEIGHT;
    if spare > 0 {
        MENU_PAD_VER.set(PLAYER_MENU_PAD_VER + spare / 5);
        MENU_GAP.set(PLAYER_MENU_GAP + spare / 5);
    }
    menu.style_pad_ver(MENU_PAD_VER.get(), 0);
    menu.style_pad_gap(MENU_GAP.get(), 0);
    menu.scrollable(false);
    wd.player_menu = Some(menu);

    // Track info: the text on the left, the star and the format on the right.
    let info = plain(menu);
    info.size(crate::lv::pct(100), SIZE_CONTENT);
    info.style_pad_column(10, 0);
    info.flex_flow(LV_FLEX_FLOW_ROW);
    info.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // Every layout of the row lines the title up with the star again.
    info.on(LV_EVENT_LAYOUT_CHANGED, |_| layout::align_title_with_star());
    let text = plain(info);
    text.height(SIZE_CONTENT);
    text.flex_grow(1);
    text.flex_flow(LV_FLEX_FLOW_COLUMN);
    // Long titles scroll: the tail is what tells albums apart.
    let title = Obj::label(text);
    title.text(&tr("player_no_track_loaded"));
    title.width(crate::lv::pct(100));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui26(), 0);
    scrolltext::apply(Some(title));
    let artist = Obj::label(text);
    artist.text("");
    artist.width(crate::lv::pct(100));
    artist.add_style(&STYLE_TEXT_DIM, 0);
    artist.style_text_font(font::ui24(), 0);
    scrolltext::apply(Some(artist));
    let side = plain(info);
    side.size(SIZE_CONTENT, SIZE_CONTENT);
    side.style_pad_gap(2, 0);
    side.flex_flow(LV_FLEX_FLOW_COLUMN);
    side.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER);
    let fav = Obj::button(side);
    fav.size(FAV_BTN_W, FAV_BTN_H);
    fav.style_bg_opa(OPA_TRANSP, 0);
    fav.style_border_width(0, 0);
    fav.style_shadow_width(0, 0);
    fav.style_pad_all(0, 0);
    fav.on(LV_EVENT_CLICKED, |_| track::fav_clicked());
    let fav_icon = Obj::image(fav);
    fav_icon.center();
    let format = Obj::label(side);
    format.text("");
    format.add_style(&STYLE_TEXT_DIM, 0);
    format.style_text_font(font::ui18(), 0);
    (wd.song_text, wd.song_title, wd.song_artist, wd.song_side) = (Some(text), Some(title), Some(artist), Some(side));
    (wd.fav_btn, wd.fav_btn_icon, wd.format_label) = (Some(fav), Some(fav_icon), Some(format));

    // The shape of the track, with the slider laid over it doing the seeking.
    let wave_box = Obj::new_obj(menu);
    wave_box.remove_style_all();
    wave_box.size(crate::lv::pct(100), WAVE_HEIGHT);
    wave_box.scrollable(false);
    wave_box.hidden(true);
    wd.wave_box = Some(wave_box);
    let ww = (cfg.screen_width - 2 * cfg.padding).max(BARS as i32);
    WAVE_W.set(ww);
    let canvas_ptr = WAVE_BUF.with(|b| {
        *b = vec![0u8; (ww * WAVE_HEIGHT * 3) as usize];
        b.as_mut_ptr()
    });
    let canvas = Obj::canvas(wave_box);
    unsafe { lv_canvas_set_buffer(canvas.raw(), canvas_ptr.cast(), ww, WAVE_HEIGHT, LV_COLOR_FORMAT_RGB565A8) };
    canvas.size(ww, WAVE_HEIGHT);
    canvas.align(LV_ALIGN_CENTER, 0, 0);
    canvas.clickable(false);
    wd.wave_canvas = Some(canvas);

    let slider = Obj::slider(menu);
    slider.width(crate::lv::pct(100));
    slider.height(PROGRESS_TRACK_HEIGHT);
    slider.slider_range(0, 1000);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    slider.style_bg_color(crate::lv::WHITE, LV_PART_MAIN);
    slider.style_bg_opa(OPA_30, LV_PART_MAIN);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    slider.style_bg_color(theme::theme().accent, LV_PART_INDICATOR);
    // The knob a white ring round an accent dot: a wide border, no object.
    slider.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    slider.style_bg_color(theme::theme().accent, LV_PART_KNOB);
    slider.style_border_color(crate::lv::WHITE, LV_PART_KNOB);
    slider.style_border_opa(OPA_COVER, LV_PART_KNOB);
    slider.style_border_width(PROGRESS_KNOB_RING, LV_PART_KNOB);
    slider.style_pad_all(PROGRESS_KNOB_GROW, LV_PART_KNOB);
    slider.style_shadow_width(8, LV_PART_KNOB);
    slider.style_shadow_opa(OPA_40, LV_PART_KNOB);
    slider.style_shadow_color(crate::lv::BLACK, LV_PART_KNOB);
    slider.style_shadow_offset_y(1, LV_PART_KNOB);
    slider.on(LV_EVENT_ALL, transport::slider_event);
    wd.progress_slider = Some(slider);

    let smooth = Timer::new(SMOOTH_PERIOD_MS, transport::smooth_tick);
    smooth.pause(); // the poll starts it when something plays
    SMOOTH_TIMER.set(Some(smooth));
    let poll = Timer::new(POLL_PERIOD_IDLE_MS, transport::poll_tick);
    PROGRESS_TIMER.set(Some(poll));
    audio::set_completion_hook(Some(transport::track_end_hook));
    // Slowed in standby, never stopped: the poll is what advances the queue.
    standby::slow_in_standby(poll, POLL_PERIOD_PLAYING_MS);
    // A dark screen is the normal case for the sleep timer; late ticks cost
    // nothing in accuracy (the countdown is against the clock).
    let sleep = Timer::new(1000, sheet::sleep_tick);
    sleep.pause();
    standby::slow_in_standby(sleep, 5000);
    SLEEP_TIMER.set(Some(sleep));

    let below = plain(menu);
    below.size(crate::lv::pct(100), SIZE_CONTENT);
    let clock = |align, style: &crate::lv::Style, f: crate::lv::Font, t: &str| {
        let l = Obj::label(below);
        l.text(t);
        l.add_style(style, 0);
        l.style_text_font(f, 0);
        l.set_align(align);
        l
    };
    wd.elapsed_label = Some(clock(LV_ALIGN_LEFT_MID, &STYLE_TEXT, font::ui22(), "0:00"));
    wd.remaining_label = Some(clock(LV_ALIGN_RIGHT_MID, &STYLE_TEXT, font::ui22(), "0:00"));
    // A bearing, not a reading: dimmer and a step smaller.
    let q = clock(LV_ALIGN_CENTER, &STYLE_TEXT_DIM, font::ui18(), "");
    q.long_mode(LV_LABEL_LONG_MODE_DOTS);
    q.width(crate::lv::pct(56));
    q.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    wd.queue_position_label = Some(q);
    wd.below_slider = Some(below);

    let row = plain(menu);
    row.size(crate::lv::pct(100), SIZE_CONTENT);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.style_translate_y(-8, 0); // lifted off the edge
    wd.controls_row = Some(row);
    let repeat = corner_btn(row, |_| transport::repeat_clicked(), LV_ALIGN_LEFT_MID);
    let repeat_icon = Obj::image(repeat);
    repeat_icon.center();
    let speed = corner_btn(row, |e| transport::speed_clicked(e.current_target()), LV_ALIGN_LEFT_MID);
    speed.hidden(true);
    let speed_icon = Obj::image(speed);
    speed_icon.src(&*ICON_PLAY_SPEED);
    speed_icon.add_style(&STYLE_ICON, 0);
    speed_icon.center();
    let more = corner_btn(row, |e| transport::more_clicked(e.current_target()), LV_ALIGN_RIGHT_MID);
    let more_icon = Obj::image(more);
    more_icon.src(&*ICON_ELLIPSIS_VERTICAL);
    more_icon.add_style(&STYLE_ICON, 0);
    more_icon.tint(crate::lv::rgb(150, 150, 150));
    more_icon.center();
    (wd.repeat_btn, wd.repeat_btn_icon, wd.speed_btn, wd.speed_btn_icon) =
        (Some(repeat), Some(repeat_icon), Some(speed), Some(speed_icon));
    (wd.more_btn, wd.more_btn_icon) = (Some(more), Some(more_icon));
    let (prev, prev_icon) = transport_btn(row, &ICON_SKIP_BACK, screen_prev);
    // Play/pause: a disc, the glyph carrying the colour.
    let play = Obj::button(row);
    play.size(84, 84);
    play.style_radius(RADIUS_CIRCLE, 0);
    play.style_bg_color(crate::lv::WHITE, 0);
    play.style_bg_opa(OPA_COVER, 0);
    play.style_shadow_width(0, 0);
    play.on(LV_EVENT_CLICKED, |_| transport::play_clicked());
    play.style_opa(OPA_40, LV_STATE_DISABLED);
    let play_icon = Obj::image(play);
    play_icon.center();
    let (next, next_icon) = transport_btn(row, &ICON_SKIP_FORWARD, screen_next);
    (wd.prev_btn, wd.prev_icon, wd.play_btn, wd.play_btn_icon, wd.next_btn, wd.next_icon) =
        (Some(prev), Some(prev_icon), Some(play), Some(play_icon), Some(next), Some(next_icon));

    // The artwork: flush at the top, centre-cropped to fill.
    let panel = Obj::new_obj(screen);
    sheet_attach_drag(panel, false); // dragged right, the player goes away
    unsafe { lv_obj_set_adv_hittest(panel.raw(), true) };
    panel.add_event_cb(cover_panel_hit_test, LV_EVENT_HIT_TEST, std::ptr::null_mut());
    panel.size(cover_size, cover_size);
    panel.align(LV_ALIGN_TOP_MID, 0, 0);
    panel.style_bg_color(theme::theme().cover_bg, 0);
    panel.bare();
    wd.cover_panel = Some(panel);
    // A broadcast going past: red, not the accent (about the stream).
    let live = Obj::label(panel);
    live.text(&tr("player_live"));
    live.style_text_font(font::ui18(), 0);
    live.style_text_color(crate::lv::WHITE, 0);
    live.style_bg_color(crate::lv::rgb(224, 27, 36), 0);
    live.style_bg_opa(OPA_COVER, 0);
    live.style_radius(6, 0);
    live.style_pad_hor(10, 0);
    live.style_pad_ver(5, 0);
    live.align(LV_ALIGN_TOP_RIGHT, -BADGE_INSET, badge_top());
    live.hidden(true);
    wd.live_badge = Some(live);
    // The service marks replace each other in the same corner.
    wd.qobuz_badge = Some(badge_image(panel, &ICON_QOBUZ_BADGE));
    wd.tidal_badge = Some(badge_image(panel, &ICON_TIDAL_BADGE));
    wd.podcast_badge = Some(badge_image(panel, &ICON_PODCAST_BADGE));
    let ph = Obj::image(panel);
    ph.src(&*ICON_MUSIC_NOTE);
    ph.add_style(&STYLE_TEXT_DIM, 0);
    ph.tint(theme::theme().text_secondary);
    ph.center();
    wd.cover_placeholder = Some(ph);
    // Waveform's two pills and disc on the sleeve; none takes presses (the
    // artwork is what the player is dragged shut by).
    let col = bare_child(panel);
    col.size(SIZE_CONTENT, SIZE_CONTENT);
    col.align(LV_ALIGN_BOTTOM_LEFT, ALT_PAD, -ALT_PAD);
    col.flex_flow(LV_FLEX_FLOW_COLUMN);
    col.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    col.style_pad_row(6, 0);
    col.hidden(true);
    let pill = || {
        let p = bare_child(col);
        p.style_radius(RADIUS_CIRCLE, 0);
        p.style_bg_opa(OPA_COVER, 0);
        p.style_pad_hor(ALT_PILL_PAD_H, 0);
        p.style_pad_ver(ALT_PILL_PAD_V, 0);
        p.size(SIZE_CONTENT, SIZE_CONTENT);
        p
    };
    (wd.alt_text_col, wd.alt_title_pill, wd.alt_artist_pill) = (Some(col), Some(pill()), Some(pill()));
    let disc = bare_child(panel);
    disc.size(ALT_FAV_SIZE, ALT_FAV_SIZE);
    disc.style_radius(RADIUS_CIRCLE, 0);
    disc.style_bg_opa(OPA_COVER, 0);
    disc.align(LV_ALIGN_BOTTOM_RIGHT, -ALT_PAD, -ALT_PAD);
    disc.hidden(true);
    wd.alt_fav_circle = Some(disc);
    let img = Obj::image(panel);
    img.center();
    img.hidden(true);
    wd.cover_img = Some(img);

    // Studio: the blurred sleeve behind the whole screen (a child of the page,
    // reaching under the controls), the rest on a panel that travels with
    // the sheet. Nothing here takes a press.
    let bg = Obj::image(screen);
    bg.ignore_layout(true);
    bg.size(cfg.screen_width, cfg.screen_height);
    bg.pos(0, 0);
    // COVER: between a change of arrangement and the next picture the one on
    // hand is the old shape, and stretched it is squashed.
    bg.inner_align(LV_IMAGE_ALIGN_COVER);
    bg.clickable(false);
    bg.hidden(true);
    bg.move_background();
    wd.studio_bg = Some(bg);
    let sbh = (cfg.screen_height - STUDIO_CONTROLS_H - 2 * (MENU_GAP.get() - PLAYER_MENU_GAP)).max(cover_size);
    STUDIO_BOX.set((cover_size, sbh));
    let sbox = bare_child(panel);
    sbox.size(cover_size, sbh);
    sbox.pos(0, 0);
    sbox.hidden(true);
    let head = bare_child(sbox);
    head.size(cover_size - 2 * STUDIO_MARGIN, STUDIO_HEAD_H);
    // Centred, stopping before the ellipsis and the chevron on both sides.
    let tcol = bare_child(head);
    tcol.size(cover_size - 2 * STUDIO_MARGIN - 2 * 68, SIZE_CONTENT);
    tcol.align(LV_ALIGN_CENTER, 0, 0);
    tcol.flex_flow(LV_FLEX_FLOW_COLUMN);
    tcol.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    tcol.style_pad_row(4, 0);
    tcol.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    let scover = Obj::image(sbox);
    scover.ignore_layout(true);
    scover.inner_align(LV_IMAGE_ALIGN_STRETCH);
    scover.clickable(false);
    let empty = Obj::new_obj(sbox);
    empty.ignore_layout(true);
    empty.add_style(&STYLE_PANEL, 0);
    empty.style_border_width(0, 0);
    empty.style_radius(8, 0);
    empty.scrollable(false);
    empty.clickable(false);
    empty.hidden(true);
    let empty_icon = Obj::image(empty);
    empty_icon.style_image_recolor_opa(OPA_COVER, 0);
    empty_icon.center();
    empty_icon.clickable(false);
    let quality = bare_child(sbox);
    quality.flex_flow(LV_FLEX_FLOW_ROW);
    quality.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    quality.style_pad_column(8, 0);
    // The quality marks carry their own colours: no icon style.
    let qicon = Obj::image(quality);
    (wd.studio_box, wd.studio_head, wd.studio_text_col, wd.studio_cover) = (Some(sbox), Some(head), Some(tcol), Some(scover));
    (wd.studio_empty, wd.studio_empty_icon, wd.studio_quality, wd.studio_quality_icon) =
        (Some(empty), Some(empty_icon), Some(quality), Some(qicon));
    WIDGETS.with(|w| *w = wd);

    track::update_fav_button();
    update_repeat_button();
    update_speed_button();
    apply_playback_status(audio::Status::Stopped); // the play glyph to start
    lyrics::build();

    // Last, above the artwork: where the status bar would be, the pull-down
    // that opens the control centre.
    let edge = Obj::new_obj(screen);
    edge.remove_style_all();
    edge.size(cfg.screen_width, cfg.top_bar_height);
    edge.pos(0, 0);
    edge.scrollable(false);
    edge.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        edge.on(code, sheet::panel_edge_drag);
    }
    edge.move_foreground();

    cover::set_backdrop_light(false);
    BAR_HEIGHT.set(cfg.top_bar_height);
    let (bar, saved, accent) = {
        let c = config::main();
        (
            c.get_int("screen", "statusbar_always", 0) != 0,
            c.get_int("screen", "player_layout_alt", 0),
            c.get_bool("screen", "cover_accent", false),
        )
    };
    set_statusbar_always(bar);
    LAYOUT_CHOICE.set(match saved {
        1 => Layout::Alternative,
        2 => Layout::Studio,
        _ => Layout::Standard,
    });
    COVER_ACCENT.set(accent);
    // The standard arrangement up first, now every widget it moves exists.
    LAYOUT_ALT_NOW.set(false);
    LAYOUT_STUDIO_NOW.set(false);
    layout::apply_layout();
    theme::register_refresh(refresh_theme);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W as SW};

    #[test]
    fn builds_and_switches_arrangements() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            if crate::screens::PLAYER.get().is_none() {
                crate::screens::PLAYER.set(Some(Obj::new_obj(crate::lv::layer_top())));
            }
            init(&cfg);
            assert_eq!(cover_box(), (SW, SW));
            for l in [Layout::Studio, Layout::Alternative, Layout::Standard] {
                LAYOUT_CHOICE.set(l);
                LAYOUT_STUDIO_NOW.set(l == Layout::Studio);
                LAYOUT_ALT_NOW.set(l == Layout::Alternative);
                LAYOUT_WAVE_NOW.set(l == Layout::Alternative);
                layout::apply_layout();
                crate::lv::timer_handler();
            }
            set_progress_label(42.0, 180.0);
            assert_eq!(w().elapsed_label.unwrap().get_text(), utils::format_seconds(42.0));
            assert_eq!(view_value(90.0), 500);
            set_statusbar_always(true);
            set_statusbar_always(false);
        });
    }
}