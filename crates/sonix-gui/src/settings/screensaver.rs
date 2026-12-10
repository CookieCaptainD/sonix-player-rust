//! The screensaver (screensaver.c): what the panel shows for a moment when it
//! lights back up. The loaded track's artwork fills the screen, and under it a
//! strip of the blurred cover carries the title, the artist and the time in
//! large figures. A chevron pointing up says how to get rid of it: swipe up.
//!
//! The album artwork is borrowed from the player, which has already decoded it
//! -- nothing is decoded here, so a wake stays instant. The other source is a
//! picture from the card's Screensaver folder, decoded by the cover loader as
//! the panel goes dark, so a wake costs a pointer swap rather than a card
//! read, a JPEG and a blur with the interface thread standing still.

use crate::lv::{self, font, sys::*, Anim, Obj, Timer, Ui, UiRef, OPA_60, OPA_70, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::{coverloader, player};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{ICON_CHEVRON_UP, ICON_MUSIC_NOTE, ICON_RADIO_PLAYER};
use crate::shell::{clocklabel, scrolltext, theme};
use crate::standby;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::{clock, power, screensaverpics};
use sonix_system::library::metadata;
use sonix_system::playback::device_state;
use std::ffi::c_void;

/// Movement that turns a press into a drag, and the slide after the release.
/// The dismiss threshold is a quarter of the screen; short of it the panel
/// slides back down, like the control centre.
const DRAG_ENGAGE_PX: i32 = 8;
const DISMISS_ANIM_MS: u32 = 180;
/// The strip without artwork to size it from, and always over a picture from
/// the folder (built to order there, nothing to measure).
const DEFAULT_STRIP_H: i32 = 290;

/// Where the picture comes from. Album is free; Images costs a decode at every
/// wake, which is why it is not the default.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Album = 0,
    Images = 1,
}

#[derive(Clone, Copy)]
struct W {
    /// The whole thing, full screen on the top layer.
    saver: Obj,
    /// The artwork's frame: everything above the strip.
    cover_box: Obj,
    cover_img: Obj,
    /// The note (or radio), for a track without artwork.
    placeholder: Obj,
    /// The blurred block along the bottom.
    strip: Obj,
    title: Obj,
    artist: Obj,
    date: Obj,
    clock: Obj,
    timer: Timer,
}

/// The pixels owned here: the picture from the folder on screen, and the one
/// being prepared for the next wake.
#[derive(Default)]
struct Pics {
    image_pic: Option<CoverImage>,
    image_strip: Option<CoverImage>,
    /// What image_pic was built from.
    image_file: String,
    next_pic: Option<CoverImage>,
    next_strip: Option<CoverImage>,
    next_file: String,
    /// next_* hold a collected picture.
    next_ready: bool,
    /// A request is out with the loader.
    next_pending: bool,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static PICS: UiRef<Pics> = UiRef::new(Pics {
    image_pic: None,
    image_strip: None,
    image_file: String::new(),
    next_pic: None,
    next_strip: None,
    next_file: String::new(),
    next_ready: false,
    next_pending: false,
});
static ENABLED: Ui<bool> = Ui::new(false);
static SHOW_DATE: Ui<bool> = Ui::new(true);
static SOURCE: Ui<Source> = Ui::new(Source::Album);
static SCREEN_W: Ui<i32> = Ui::new(0);
static SCREEN_H: Ui<i32> = Ui::new(0);
static STRIP_H: Ui<i32> = Ui::new(DEFAULT_STRIP_H);
static COVER_BOX_H: Ui<i32> = Ui::new(0);
/// What refresh_content() last drew, so the tick can tell an idle moment
/// from a track that changed while the screensaver was up.
static SHOWN_FILE: UiRef<String> = UiRef::new(String::new());
static SHOWN_COVER: Ui<Option<*const lv_image_dsc_t>> = Ui::new(None);
/// Where the running slide is headed: held rather than read back, as LVGL can
/// finish a few pixels short of the end value.
static SLIDING_OUT: Ui<bool> = Ui::new(false);
static DRAG: Ui<Drag> = Ui::new(Drag { start: lv_point_t { x: 0, y: 0 }, tracking: false, engaged: false });

#[derive(Clone, Copy)]
struct Drag {
    start: lv_point_t,
    tracking: bool,
    engaged: bool,
}

/// An overlay, not a page.
pub fn screen() -> Option<Obj> {
    None
}

pub fn is_visible() -> bool {
    WIDGETS.get().is_some_and(|w| !w.saver.is_hidden())
}

pub fn get_enabled() -> bool {
    ENABLED.get()
}

pub fn get_show_date() -> bool {
    SHOW_DATE.get()
}

pub fn source() -> Source {
    SOURCE.get()
}

/// Lets go of a picture that is about to be freed: LVGL's cache is indexed
/// by the descriptor's address.
fn drop_cover(c: Option<CoverImage>) {
    if let Some(c) = c {
        unsafe { lv_image_cache_drop(c.image().raw().cast()) };
    }
}

pub fn set_source(chosen: Source) {
    SOURCE.set(chosen);
    {
        let mut c = config::main();
        c.set_int("screen", "screensaver_source", chosen as i64);
        c.save();
    }
    if chosen == Source::Images {
        // Asked for now, so the first wake after choosing has a picture.
        request_next();
    } else {
        drop_next();
    }
}

/// Where the card is mounted, for the Screensaver folder: at startup and on
/// every card attach.
pub fn set_card_root(root: Option<&str>) {
    screensaverpics::set_root(root);
}

/// Whether the folder holds at least one picture this screen can show; what
/// the settings ask before letting Images be chosen.
pub fn has_images() -> bool {
    screensaverpics::any(SCREEN_W.get(), SCREEN_H.get())
}

/// Picks the next picture and puts it out to decode, as the panel goes dark:
/// the loader thread has the core to itself and nobody is waiting. A no-op
/// while one is in hand or in flight.
fn request_next() {
    if SOURCE.get() != Source::Images {
        return;
    }
    let (busy, current) = PICS.with(|p| (p.next_ready || p.next_pending, p.image_file.clone()));
    if busy {
        return;
    }
    let (w, h) = (SCREEN_W.get(), SCREEN_H.get());
    // Nothing at all (emptied, card out): what is up stays up.
    let Some(chosen) = screensaverpics::pick((!current.is_empty()).then_some(current.as_str()), w, h) else { return };
    coverloader::request_screensaver(&chosen, w, h, w, DEFAULT_STRIP_H);
    PICS.with(|p| {
        p.next_file = chosen;
        p.next_pending = true;
    });
}

/// Takes delivery of a finished decode, if any. Cheap and non-blocking.
fn collect_next() {
    if !PICS.with(|p| p.next_pending) {
        return;
    }
    let Some(result) = coverloader::take_screensaver() else { return };
    let old = PICS.with(|p| {
        p.next_pending = false;
        match result {
            // Passed the header check and still would not decode: forgotten,
            // so the next request picks another.
            None => {
                p.next_file.clear();
                (None, None)
            }
            Some((pic, strip)) => {
                p.next_ready = true;
                (p.next_pic.replace(pic), p.next_strip.replace(strip))
            }
        }
    });
    drop_cover(old.0);
    drop_cover(old.1);
}

fn drop_next() {
    let pending = PICS.with(|p| std::mem::take(&mut p.next_pending));
    if pending {
        coverloader::release_screensaver();
    }
    let old = PICS.with(|p| {
        p.next_ready = false;
        p.next_file.clear();
        (p.next_pic.take(), p.next_strip.take())
    });
    drop_cover(old.0);
    drop_cover(old.1);
}

fn drop_image() {
    let old = PICS.with(|p| {
        p.image_file.clear();
        (p.image_pic.take(), p.image_strip.take())
    });
    drop_cover(old.0);
    drop_cover(old.1);
}

pub fn set_enabled(on: bool) {
    ENABLED.set(on);
    {
        let mut c = config::main();
        c.set_bool("screen", "screensaver", on);
        c.save();
    }
    if !on {
        if is_visible() {
            hide(); // frees what is held on its way out
        } else {
            drop_next();
        }
    }
}

pub fn set_show_date(on: bool) {
    SHOW_DATE.set(on);
    {
        let mut c = config::main();
        c.set_bool("screen", "screensaver_show_date", on);
        c.save();
    }
    refresh_date();
}

/// Resizes the strip and gives the picture what is left. LVGL paints what a
/// background image does not cover, so the strip takes the picture's height.
/// Over a photograph from the folder the picture is the whole screen and the
/// strip is drawn on top of it.
fn set_strip_height(w: &W, height: i32) {
    let screen_h = SCREEN_H.get();
    if height <= 0 || height >= screen_h {
        return;
    }
    if height != STRIP_H.get() {
        STRIP_H.set(height);
        w.strip.height(height);
        w.strip.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    }
    let want = if SOURCE.get() == Source::Images { screen_h } else { screen_h - height };
    if want != COVER_BOX_H.get() {
        COVER_BOX_H.set(want);
        w.cover_box.height(want);
    }
}

fn plain_strip(w: &W) {
    w.strip.style_bg_image_src_raw(std::ptr::null());
    w.strip.style_bg_color(lv::BLACK, 0);
    w.strip.style_bg_opa(OPA_60, 0);
}

fn show_placeholder(w: &W) {
    w.cover_img.src_raw(std::ptr::null());
    w.cover_img.hidden(true);
    w.placeholder.hidden(false);
}

/// The zoom that fills `bw` x `bh` with a `iw` x `ih` picture, cropping the
/// overflow: a letterboxed cover would look like a bug.
fn fill_scale(bw: i32, bh: i32, iw: i32, ih: i32) -> u32 {
    if iw <= 0 || ih <= 0 {
        return 256;
    }
    (256 * bw / iw).max(256 * bh / ih) as u32
}

/// Puts the prepared picture on screen: off the widgets first, then freed --
/// LVGL keeps drawing from the buffer it was given.
fn promote_next() {
    let Some(w) = WIDGETS.get() else { return };
    if !PICS.with(|p| p.next_ready) {
        return;
    }
    w.cover_img.src_raw(std::ptr::null());
    w.strip.style_bg_image_src_raw(std::ptr::null());
    let old = PICS.with(|p| {
        p.next_ready = false;
        let pic = std::mem::replace(&mut p.image_pic, p.next_pic.take());
        let strip = std::mem::replace(&mut p.image_strip, p.next_strip.take());
        p.image_file = std::mem::take(&mut p.next_file);
        (pic, strip)
    });
    drop_cover(old.0);
    drop_cover(old.1);
}

/// Draws whatever is held from the folder; nothing is decoded here.
fn draw_from_folder(w: &W) {
    set_strip_height(w, DEFAULT_STRIP_H);
    let (pic, strip) = PICS.with(|p| {
        (p.image_pic.as_ref().map(|i| i.image().raw()), p.image_strip.as_ref().map(|i| i.image().raw()))
    });
    match pic {
        Some(src) => {
            w.cover_img.src_raw(src.cast());
            // Built at screen size already: no zoom, none left from Album.
            w.cover_img.image_scale(256);
            w.cover_img.hidden(false);
            w.placeholder.hidden(true);
        }
        // An empty folder or no card: the note on black, as for a track
        // without artwork -- the same screen, missing the same thing.
        None => show_placeholder(w),
    }
    match strip {
        Some(src) => {
            w.strip.style_bg_image_src_raw(src.cast());
            w.strip.style_bg_opa(OPA_TRANSP, 0);
        }
        None => plain_strip(w),
    }
}

fn now_key(s: &device_state::State) -> String {
    // A stream has no file: the station stands in, or a change of station
    // would never redraw.
    if s.live { s.metadata.title.clone() } else { s.current_file.clone() }
}

fn refresh_date() {
    let Some(w) = WIDGETS.get() else { return };
    if !SHOW_DATE.get() || !clock::is_set() {
        w.date.text("");
        w.date.hidden(true);
        return;
    }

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
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        w.date.text("");
        w.date.hidden(true);
        return;
    }
    let month = tr(MONTHS[(tm.tm_mon as usize) % 12]);
    w.date.text(&format!("{} {} {}", tm.tm_mday, month, tm.tm_year + 1900));
    w.date.hidden(false);
}

fn refresh_clock() {
    clocklabel::refresh(WIDGETS.get().map(|w| w.clock));
    refresh_date();
}

/// The album artwork is borrowed for as long as the screensaver is up; a
/// picture from the folder is owned here.
fn refresh_content() {
    let Some(w) = WIDGETS.get() else { return };
    let s = device_state::get();
    let key = now_key(&s);
    SHOWN_FILE.with(|f| *f = key);

    // What kind of thing is playing: a note for a track, a radio for a stream.
    w.placeholder.src(if s.live { &*ICON_RADIO_PLAYER } else { &*ICON_MUSIC_NOTE });

    if s.live {
        scrolltext::set(Some(w.title), &s.metadata.title);
        scrolltext::set(Some(w.artist), &s.metadata.artist);
    } else if !s.current_file.is_empty() {
        let name = s.current_file.rsplit('/').next().unwrap_or(&s.current_file);
        scrolltext::set(Some(w.title), if s.metadata.title.is_empty() { name } else { &s.metadata.title });
        scrolltext::set(Some(w.artist), metadata::shown_artist(&s.metadata));
    } else {
        scrolltext::set(Some(w.title), "");
        scrolltext::set(Some(w.artist), "");
    }

    // Recorded whatever is drawn: in Images mode a track change still redraws
    // the title, it just must not change the picture.
    let cover = player::cover_image();
    SHOWN_COVER.set(cover);

    if SOURCE.get() == Source::Images {
        draw_from_folder(&w);
        refresh_clock();
        return;
    }

    // The strip first: the artwork is scaled to what is left above it. The
    // player's blurred copy as tall as the screen keeps the default height.
    let backdrop = player::backdrop_image();
    let from_backdrop = backdrop.map_or(0, |b| unsafe { (*b).header.h() } as i32);
    set_strip_height(
        &w,
        if from_backdrop > 0 && from_backdrop < SCREEN_H.get() { from_backdrop } else { DEFAULT_STRIP_H },
    );

    match cover {
        Some(c) => {
            let (iw, ih) = unsafe { ((*c).header.w() as i32, (*c).header.h() as i32) };
            w.cover_img.src_raw(c.cast());
            w.cover_img.image_scale(fill_scale(SCREEN_W.get(), SCREEN_H.get() - STRIP_H.get(), iw, ih));
            w.cover_img.hidden(false);
            w.placeholder.hidden(true);
        }
        None => show_placeholder(&w),
    }
    match backdrop {
        Some(b) => {
            w.strip.style_bg_image_src_raw(b.cast());
            w.strip.style_bg_opa(OPA_TRANSP, 0);
        }
        // No artwork at all: a plain dark strip carries the text.
        None => plain_strip(&w),
    }
    refresh_clock();
}

/// Once a second while up: the clock, and above all the track -- the player
/// frees its artwork at every change and calls release_artwork(), which
/// blanks the picture, so this is what puts the new one back.
fn tick() {
    // A decode that landed after the wake gave up on it is only stored: the
    // picture must not change while it is being looked at.
    collect_next();
    if !is_visible() {
        refresh_clock();
        return;
    }
    let s = device_state::get();
    let changed = SHOWN_FILE.with(|f| *f != now_key(&s)) || player::cover_image() != SHOWN_COVER.get();
    if changed {
        refresh_content(); // the clock on its way through
    } else {
        refresh_clock();
    }
}

/// Raises it now; nothing when the option is off.
pub fn show() {
    let Some(w) = WIDGETS.get() else { return };
    if !ENABLED.get() || is_visible() {
        return;
    }
    collect_next();
    promote_next();
    refresh_content();
    lv::anim_delete(w.saver, Some(anim_y));
    w.saver.y(0);
    w.saver.hidden(false);
    w.saver.move_foreground();
    w.timer.resume();
}

/// Once it is really gone, however it was dismissed.
fn finish_hide() {
    let Some(w) = WIDGETS.get() else { return };
    w.saver.hidden(true);
    w.saver.y(0);
    w.timer.pause();
    // Let go of the player's pixels before it frees them, and of the megabyte
    // owned here: the device is in use again, which is when it is wanted.
    w.cover_img.src_raw(std::ptr::null());
    w.strip.style_bg_image_src_raw(std::ptr::null());
    drop_image();
    // The next screen-off asks for a fresh one anyway.
    drop_next();
    power::notify_activity(); // dismissing it counts as using the device
}

unsafe extern "C" fn anim_y(obj: *mut c_void, v: i32) {
    lv_obj_set_y(obj.cast(), v);
}

unsafe extern "C" fn slide_done(_a: *mut lv_anim_t) {
    if SLIDING_OUT.get() {
        finish_hide();
    } else if let Some(w) = WIDGETS.get() {
        w.saver.y(0); // exactly home, whatever the last frame did
    }
}

/// The last stretch after the finger lets go: up and away, or back down.
fn slide_to(y: i32) {
    let Some(w) = WIDGETS.get() else { return };
    lv::anim_delete(w.saver, Some(anim_y));
    SLIDING_OUT.set(y != 0);
    Anim::new(w.saver, anim_y)
        .values(w.saver.get_y(), y)
        .duration(DISMISS_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .completed(slide_done)
        .start();
}

/// What the power code calls as the panel goes dark (the frame left in the
/// framebuffer is what the next wake opens on) and as it lights up: raises the
/// screensaver if enabled and refreshes what it shows either way.
pub fn prepare() -> bool {
    if WIDGETS.get().is_none() || !ENABLED.get() {
        return false;
    }
    // Going dark asks for the next picture; lighting up collects and swaps it
    // in -- no card, no decode, nothing between the button and the backlight.
    let waking = power::screen_is_on();
    if is_visible() {
        collect_next();
        if waking {
            promote_next();
        }
        refresh_content();
    } else {
        show(); // collects and promotes on its way through
    }
    if !waking {
        request_next();
    }
    is_visible()
}

/// The player calls this right before freeing the artwork lent here: the
/// screensaver can be up, invisible behind a blanked panel, at a track change.
pub fn release_artwork() {
    let Some(w) = WIDGETS.get() else { return };
    // Nothing from the folder is the player's: no reason to blank it.
    if SOURCE.get() == Source::Images {
        return;
    }
    // The tick has to see a difference and put the new picture up.
    SHOWN_COVER.set(None);
    SHOWN_FILE.with(|f| f.clear());
    show_placeholder(&w);
    plain_strip(&w);
}

pub fn hide() {
    if !is_visible() {
        return;
    }
    slide_to(-SCREEN_H.get());
}

fn indev_point() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut p = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut p) };
    Some(p)
}

/// The swipe up, following the finger: the release decides whether it
/// carries on off the top or falls back. Same feel as the control centre.
fn drag(code: lv_event_code_t) {
    let Some(point) = indev_point() else { return };
    let Some(w) = WIDGETS.get() else { return };
    let mut d = DRAG.get();
    if code == LV_EVENT_PRESSED {
        lv::anim_delete(w.saver, Some(anim_y));
        DRAG.set(Drag { start: point, tracking: true, engaged: false });
        return;
    }
    if !d.tracking {
        return;
    }
    let dy = point.y - d.start.y;
    if code == LV_EVENT_PRESSING {
        if !d.engaged {
            if dy > -DRAG_ENGAGE_PX {
                return; // not (yet) an upward drag
            }
            d.engaged = true;
            DRAG.set(d);
        }
        // Only upward: dragging down does not pull it off the bottom.
        w.saver.y(dy.min(0));
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        let engaged = d.engaged;
        DRAG.set(Drag { tracking: false, engaged: false, ..d });
        if engaged {
            let h = SCREEN_H.get();
            slide_to(if dy < -h / 4 { -h } else { 0 });
        }
    }
}

pub fn init(cfg: &GuiConfig) {
    if WIDGETS.get().is_some() {
        return;
    }
    let (sw, sh) = (cfg.screen_width, cfg.screen_height);
    SCREEN_W.set(sw);
    SCREEN_H.set(sh);
    STRIP_H.set(DEFAULT_STRIP_H);
    set_card_root(Some(&cfg.sd_root_path).filter(|r| !r.is_empty()).map(String::as_str));
    {
        let c = config::main();
        ENABLED.set(c.get_bool("screen", "screensaver", false));
        SHOW_DATE.set(c.get_bool("screen", "screensaver_show_date", true));
        SOURCE.set(if c.get_int("screen", "screensaver_source", 0) == Source::Images as i64 {
            Source::Images
        } else {
            Source::Album
        });
    }
    COVER_BOX_H.set(sh - DEFAULT_STRIP_H);

    let saver = Obj::new_obj(lv::layer_top());
    saver.size(sw, sh);
    saver.pos(0, 0);
    saver.style_bg_color(lv::BLACK, 0);
    saver.style_bg_opa(OPA_COVER, 0);
    saver.style_border_width(0, 0);
    saver.style_radius(0, 0);
    saver.style_pad_all(0, 0);
    saver.scrollable(false);
    saver.clickable(true);
    saver.hidden(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        saver.on(code, |e| drag(e.code()));
    }

    // The artwork: everything above the strip, centre-cropped to fill it.
    let cover_box = Obj::new_obj(saver);
    cover_box.size(sw, sh - DEFAULT_STRIP_H);
    cover_box.pos(0, 0);
    cover_box.style_bg_color(lv::BLACK, 0);
    cover_box.style_bg_opa(OPA_COVER, 0);
    cover_box.style_border_width(0, 0);
    cover_box.style_radius(0, 0);
    cover_box.style_pad_all(0, 0);
    cover_box.style_clip_corner(true, 0);
    cover_box.scrollable(false);
    cover_box.event_bubble(true);
    cover_box.clickable(false);

    // The note the player puts in the same place: recognisably the player
    // with the controls taken away, not a different screen gone wrong.
    let placeholder = Obj::image(cover_box);
    placeholder.src(&*ICON_MUSIC_NOTE);
    placeholder.tint(theme::theme().text_secondary);
    placeholder.center();

    let cover_img = Obj::image(cover_box);
    cover_img.center();
    cover_img.inner_align(LV_IMAGE_ALIGN_CENTER);

    // The blurred block: the picture the player draws its controls on.
    let strip = Obj::new_obj(saver);
    strip.size(sw, DEFAULT_STRIP_H);
    strip.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    strip.style_bg_opa(OPA_TRANSP, 0);
    strip.style_border_width(0, 0);
    strip.style_radius(0, 0);
    strip.style_pad_hor(cfg.padding + 6, 0);
    strip.style_pad_ver(18, 0);
    strip.style_pad_gap(2, 0);
    strip.scrollable(false);
    strip.event_bubble(true);
    strip.clickable(false);
    strip.flex_flow(LV_FLEX_FLOW_COLUMN);
    strip.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // Always the dark treatment: light text in both themes.
    let title = Obj::label(strip);
    title.width(lv::pct(100));
    title.style_text_font(font::ui28(), 0);
    title.style_text_color(lv::WHITE, 0);
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    scrolltext::apply(Some(title));

    let artist = Obj::label(strip);
    artist.width(lv::pct(100));
    artist.style_text_font(font::ui22(), 0);
    artist.style_text_color(lv::rgb(200, 200, 200), 0);
    artist.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    scrolltext::apply(Some(artist));

    let date = Obj::label(strip);
    date.width(lv::pct(100));
    date.style_text_font(font::ui22(), 0);
    date.style_text_color(lv::WHITE, 0);
    date.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    date.text("");
    date.hidden(true);

    // The time, in the largest figures the screen has.
    let clock = clocklabel::create(strip, font::ui72(), 72, font::ui32(), 32);
    clock.style_text_color(lv::WHITE, 0);
    clock.style_pad_top(2, 0);

    // The way out, spelled out: a sign, not a button -- a finger on it talks
    // to the saver underneath, where the drag lives.
    let chevron_box = Obj::new_obj(saver);
    chevron_box.size(80, 52);
    chevron_box.align(LV_ALIGN_BOTTOM_MID, 0, -4);
    chevron_box.style_bg_opa(OPA_TRANSP, 0);
    chevron_box.style_border_width(0, 0);
    chevron_box.style_shadow_width(0, 0);
    chevron_box.style_pad_all(0, 0);
    chevron_box.clickable(false);
    chevron_box.scrollable(false);
    let chevron = Obj::image(chevron_box);
    chevron.src(&*ICON_CHEVRON_UP);
    chevron.tint(lv::WHITE);
    chevron.style_image_opa(OPA_70, 0);
    chevron.center();

    // One second, not ten: the same tick notices a track change, and showing
    // the previous song for ten seconds looks broken.
    let timer = Timer::new(1000, |_| tick());
    timer.pause();
    // With the panel off nothing is scanned out: no ticking all night.
    standby::pause_in_standby(timer);

    WIDGETS.set(Some(W { saver, cover_box, cover_img, placeholder, strip, title, artist, date, clock, timer }));
    refresh_date();
}

/// `style_bg_image_src` with a raw source (NULL clears it).
trait BgSrcRaw {
    fn style_bg_image_src_raw(self, src: *const c_void);
}

impl BgSrcRaw for Obj {
    fn style_bg_image_src_raw(self, src: *const c_void) {
        unsafe { lv_obj_set_style_bg_image_src(self.raw(), src, 0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_crops_rather_than_letterboxes() {
        // Whichever axis needs the larger zoom wins; the other overflows.
        assert_eq!(fill_scale(480, 470, 235, 235), (256 * 480 / 235) as u32);
        assert_eq!(fill_scale(100, 480, 240, 240), 512);
        assert_eq!(fill_scale(480, 470, 0, 10), 256);
    }
}
