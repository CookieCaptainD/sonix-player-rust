//! The words beside the sleeve (the lyrics part of player.c): pulled in by a
//! finger drawing the artwork from right to left, pushed out the other way.
//! Timed lyrics follow the music, the sung line lit in the accent and held
//! in the middle; a finger scrolling takes over for a few seconds, a tap on a
//! line plays from there. On a file with none, the swipe offers LRCLIB.

use super::*;
use crate::nowplaying::cover::{self, CoverImage};
use sonix_system::library::{lrclib, lyrics as lyr};

const FADE_PX: i32 = 56;
const LINE_GAP: i32 = 16;
const DIM_OPA: lv_opa_t = OPA_40;
const USER_HOLD_MS: u32 = 4000;
const STEP_MS: u32 = 320; // one line moving up into the middle
const SLIDE_MS: u32 = 220;
/// The page comes or goes once carried this fraction of the way.
const COMMIT_FRACTION: i32 = 4;
const DRAG_PX: i32 = 10;
pub(super) const FULL: i32 = 1000;
const TAP_WAIT_MS: u32 = 2000;
const FIND_BTN: i32 = 56;
const WIFI_POLL_MS: u32 = 500;
const WIFI_WAIT_MS: u32 = 30000;

/// Pulled in by a swipe; wanted with a file on the card playing; and on
/// screen: allowed, with words.
static WANTED: Ui<bool> = Ui::new(false);
static ALLOWED: Ui<bool> = Ui::new(false);
pub(super) static NOW: Ui<bool> = Ui::new(false);
static PROGRESS: Ui<i32> = Ui::new(0);
static TAP_MS: Ui<i32> = Ui::new(-1);
static TAP_UNTIL: Ui<u32> = Ui::new(0);
static PANE_X: Ui<i32> = Ui::new(0);
static CUR: UiRef<Option<lyr::Lyrics>> = UiRef::new(None);
/// CUR belongs to PATH, found or not.
static LOADED: Ui<bool> = Ui::new(false);
static PATH: UiRef<String> = UiRef::new(String::new());
static GENERATION: Ui<u32> = Ui::new(0);
static LIT: Ui<i32> = Ui::new(-1);
static USER_UNTIL: Ui<u32> = Ui::new(0);
static CENTRED: Ui<bool> = Ui::new(false);
static MASK: UiRef<Option<Box<(Vec<u8>, crate::lv::Image)>>> = UiRef::new(None);
static VIEW_H: Ui<i32> = Ui::new(0);
static LOOK_ON: Ui<bool> = Ui::new(false);
static STAR_UP: Ui<bool> = Ui::new(false);
static FIND_NARROWED: Ui<Option<Obj>> = Ui::new(None);
static SCREEN_PIC: UiRef<Option<CoverImage>> = UiRef::new(None);
static BG_GENERATION: Ui<u32> = Ui::new(0);
static FETCHING: Ui<bool> = Ui::new(false);
static SWIPED: Ui<bool> = Ui::new(false);
static WIFI_TIMER: Ui<Option<Timer>> = Ui::new(None);
static WIFI_SINCE: Ui<u32> = Ui::new(0);
static WIFI_PATH: UiRef<String> = UiRef::new(String::new());

#[derive(Clone, Copy, Default)]
pub(super) struct Parts {
    pub pane: Option<Obj>,
    pub view: Option<Obj>,
    pub note: Option<Obj>,
    pub head: Option<Obj>,
    pub head_col: Option<Obj>,
    pub head_title: Option<Obj>,
    pub head_artist: Option<Obj>,
    pub find_btn: Option<Obj>,
    pub find_icon: Option<Obj>,
}

pub(super) static PARTS: Ui<Parts> = Ui::new(Parts {
    pane: None,
    view: None,
    note: None,
    head: None,
    head_col: None,
    head_title: None,
    head_artist: None,
    find_btn: None,
    find_icon: None,
});

fn p() -> Parts {
    PARTS.get()
}

fn tick() -> u32 {
    unsafe { lv_tick_get() }
}

fn synced() -> bool {
    CUR.with(|c| c.as_ref().is_some_and(|l| l.synced))
}

fn line_count() -> usize {
    CUR.with(|c| c.as_ref().map_or(0, |l| l.lines.len()))
}

/// Timed lines have room above the first and below the last so either can be
/// brought to the middle; untimed ones read from the top.
fn pad() {
    let Some(v) = p().view else { return };
    let s = synced();
    let around = if s { VIEW_H.get() / 2 - 20 } else { FADE_PX / 2 };
    v.style_pad_top(around, 0);
    v.style_pad_bottom(if s { around } else { FADE_PX }, 0);
}

/// An A8 mask the size of the column, opaque but for a ramp at both ends;
/// built again only when the size changes.
fn mask_build(w: i32, h: i32) {
    let same = MASK.with(|m| m.as_ref().is_some_and(|b| b.1.width() == w && b.1.height() == h));
    if same {
        return;
    }
    if let Some(v) = p().view {
        unsafe { lv_obj_set_style_bitmap_mask_src(v.raw(), std::ptr::null(), 0) };
    }
    MASK.with(|m| *m = None);
    if w <= 0 || h <= 2 * FADE_PX {
        return;
    }
    let mut px = vec![0u8; (w * h) as usize];
    for y in 0..h {
        let edge = y.min(h - 1 - y);
        let a = if edge >= FADE_PX { 255 } else { (edge * 255 / FADE_PX) as u8 };
        px[(y * w) as usize..((y + 1) * w) as usize].fill(a);
    }
    let hdr = crate::lv::Image::header(LV_COLOR_FORMAT_A8, w as u32, h as u32, w as u32);
    let img = crate::lv::Image::new(hdr, px.as_ptr(), px.len() as u32);
    let b = Box::new((px, img));
    let src = b.1.raw();
    MASK.with(|m| *m = Some(b));
    if let Some(v) = p().view {
        unsafe { lv_obj_set_style_bitmap_mask_src(v.raw(), src.cast(), 0) };
    }
}

fn note_show(tag: Option<&str>) {
    let Some(n) = p().note else { return };
    match tag {
        Some(t) => {
            n.text(&tr(t));
            n.hidden(false);
        }
        None => n.hidden(true),
    }
}

unsafe extern "C" fn scroll_exec(obj: *mut c_void, y: i32) {
    lv_obj_scroll_to_y(obj.cast(), y, false);
}

/// The column's lines, one label each.
fn fill() {
    let Some(v) = p().view else { return };
    v.clean();
    pad();
    LIT.set(-1);
    USER_UNTIL.set(0);
    CENTRED.set(false);
    crate::lv::anim_delete(v, Some(scroll_exec));
    v.scroll_to_y(0, false);
    if !LOADED.get() {
        note_show(None); // still being read
        return;
    }
    let lines: Vec<String> = CUR.with(|c| c.as_ref().map(|l| l.lines.iter().map(|x| x.text.clone()).collect()).unwrap_or_default());
    if lines.is_empty() {
        note_show(Some("lyrics_none"));
        return;
    }
    note_show(None);
    let s = synced();
    for t in lines {
        let l = Obj::label(v);
        l.text(if t.is_empty() { " " } else { &t });
        l.long_mode(LV_LABEL_LONG_MODE_WRAP);
        l.width(crate::lv::pct(100));
        l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        l.style_text_font(font::ui26(), 0);
        l.style_text_opa(if s { DIM_OPA } else { OPA_COVER }, 0);
        l.event_bubble(true);
        l.clickable(false);
    }
}

/// Only a file on the card has words to show.
fn available() -> bool {
    playing_local_file(&device_state::get())
}

fn on_screen() -> bool {
    p().pane.is_some_and(|x| !x.is_hidden())
}

/// Words being read are not an idle screen.
pub(super) fn screen_hold_update() {
    power::hold_screen_for_view(SHEET_OPEN.get() && on_screen());
}

fn has_words() -> bool {
    LOADED.get() && line_count() > 0
}

/// The lyrics of the file playing, read on a thread of their own as soon as
/// it starts (a FLAC's tags are read whole); asked again only on a new file.
pub(super) fn request(state: &device_state::State) {
    if state.current_file.is_empty() || !playing_local_file(state) {
        return;
    }
    if PATH.with(|p| *p == state.current_file) {
        return;
    }
    PATH.with(|p| *p = state.current_file.clone());
    CUR.with(|c| *c = None);
    LOADED.set(false);
    let gen = GENERATION.get().wrapping_add(1);
    GENERATION.set(gen);
    fill();
    let (path, title) = (state.current_file.clone(), state.metadata.title.clone());
    let _ = std::thread::Builder::new().name("lyrics".into()).spawn(move || {
        let found = lyr::load(&path, Some(&title));
        gui::post(move || {
            if gen == GENERATION.get() && PATH.with(|p| *p == path) {
                CUR.with(|c| *c = found); // handed over, found or empty
                LOADED.set(true);
                fill();
                settle();
            }
        });
    });
}

/// Brings `label` to the middle, always in the same short time: the words
/// step up like a typewriter's paper.
fn centre(label: Obj) {
    let Some(v) = p().view else { return };
    v.update_layout();
    let (la, va) = (label.coords(), v.coords());
    let from = v.scroll_y();
    let to = (from + (la.y1 + la.y2) / 2 - (va.y1 + va.y2) / 2).max(0);
    crate::lv::anim_delete(v, Some(scroll_exec));
    if to == from {
        return;
    }
    Anim::new(v, scroll_exec).values(from, to).duration(STEP_MS).path(lv_anim_path_ease_out).start();
}

fn paint_line(index: i32, lit: bool) {
    let Some(l) = p().view.and_then(|v| v.child(index)).filter(|_| index >= 0) else { return };
    // Unlit, the line wears the column's colour.
    if lit {
        l.style_text_color(chrome_accent(), 0);
    } else {
        l.remove_local_prop(crate::lv::prop::TEXT_COLOR, 0);
    }
    l.style_text_opa(if lit { OPA_COVER } else { DIM_OPA }, 0);
}

pub(super) fn repaint_lit() {
    paint_line(LIT.get(), true);
}

/// The sung line lit and held in the middle; after a finger scrolled, it
/// comes back a few seconds after the finger stops (or once it plays again).
pub(super) fn follow(seconds: f64) {
    let Some(v) = p().view else { return };
    if !on_screen() || !synced() || line_count() == 0 {
        return;
    }
    let ms = (seconds * 1000.0) as i32;
    if TAP_MS.get() >= 0 {
        // The position reported until then is from before the jump.
        if (tick().wrapping_sub(TAP_UNTIL.get()) as i32) < 0 && (ms - TAP_MS.get()).abs() > 1500 {
            return;
        }
        TAP_MS.set(-1);
    }
    let line = CUR.with(|c| c.as_ref().and_then(|l| l.line_at(ms))).map_or(-1, |i| i as i32);
    if line != LIT.get() {
        paint_line(LIT.get(), false);
        LIT.set(line);
        paint_line(line, true);
        CENTRED.set(false);
    }
    if CENTRED.get() {
        return;
    }
    let uu = USER_UNTIL.get();
    if uu != 0 && ((tick().wrapping_sub(uu) as i32) < 0 || audio::status() != audio::Status::Playing) {
        return;
    }
    USER_UNTIL.set(0);
    CENTRED.set(true);
    if let Some(l) = v.child(line.max(0)) {
        centre(l);
    }
}

/// The blurred sleeve the words sit on: Studio's own, or the one made for
/// the other two arrangements.
fn backdrop() -> Option<*const c_void> {
    if LAYOUT_STUDIO_NOW.get() {
        return COVER.with(|c| c.backdrop.as_ref().map(|b| b.image().raw().cast()));
    }
    SCREEN_PIC.with(|s| s.as_ref().map(|b| b.image().raw().cast()))
}

/// Keeps the head saying what the row below says.
pub(super) fn head_sync() {
    let w = w();
    let (Some(t), Some(a)) = (w.song_title, w.song_artist) else { return };
    scrolltext::set(p().head_title, &t.get_text());
    scrolltext::set(p().head_artist, &a.get_text());
}

/// Studio's look for the other arrangements, in one step when the words come
/// in (a screen-sized blend per frame is beyond this processor). Only with a
/// picture to show.
pub(super) fn look(on: bool) {
    let w = w();
    let bd = backdrop();
    let on = on && !LAYOUT_STUDIO_NOW.get() && bd.is_some();
    if on {
        if let Some(bg) = w.studio_bg {
            bg.src_raw(bd.unwrap());
            bg.hidden(false);
            bg.move_background();
        }
        w.cover_panel.map(|c| c.style_bg_opa(OPA_TRANSP, 0));
        if let Some(m) = w.player_menu {
            m.style_bg_opa(OPA_TRANSP, 0);
            unsafe { lv_obj_set_style_bg_image_opa(m.raw(), OPA_TRANSP, 0) };
        }
    } else if LOOK_ON.get() && !LAYOUT_STUDIO_NOW.get() {
        w.studio_bg.map(|b| b.hidden(true));
        w.cover_panel.map(|c| c.remove_local_prop(crate::lv::prop::BG_OPA, 0));
        if let Some(m) = w.player_menu {
            m.remove_local_prop(crate::lv::prop::BG_OPA, 0);
            m.remove_local_prop(crate::lv::prop::BG_IMAGE_OPA, 0);
        }
    }
    LOOK_ON.set(on);
    let t = theme::theme();
    let have = backdrop().is_some();
    let ink = if have { crate::lv::WHITE } else { t.text_primary };
    let pp = p();
    for o in [pp.view, pp.note, pp.head_title].into_iter().flatten() {
        o.style_text_color(ink, 0);
    }
    if let Some(a) = pp.head_artist {
        a.style_text_color(if have { crate::lv::rgb(200, 200, 200) } else { t.text_secondary }, 0);
    }
}

/// What travels with the sleeve.
fn shift(o: Option<Obj>, x: i32) {
    let Some(o) = o else { return };
    if x == 0 {
        o.remove_local_prop(crate::lv::prop::TRANSLATE_X, 0);
    } else {
        o.style_translate_x(x, 0);
    }
}

/// The Waveform arrangement's star moves to the head while the words are up.
fn star_to_head(up: bool) {
    let w = w();
    let (Some(f), Some(c)) = (w.fav_btn, w.alt_fav_circle) else { return };
    if STAR_UP.replace(up) == up {
        return;
    }
    if up {
        if let Some(h) = p().head {
            f.set_parent(h);
            f.align(LV_ALIGN_RIGHT_MID, 0, 0);
        }
    } else {
        f.set_parent(c);
        f.center();
    }
}

/// The names give up the button's width on both sides, staying centred.
fn find_make_room(col: Option<Obj>) {
    if col == FIND_NARROWED.get() {
        return;
    }
    if let Some(n) = FIND_NARROWED.get() {
        n.width(n.get_style_width(0) + 2 * FIND_BTN);
    }
    if let Some(c) = col {
        c.width(c.get_style_width(0) - 2 * FIND_BTN);
    }
    FIND_NARROWED.set(col);
}

/// The button at the top right while the words are all the way in: look them
/// up on LRCLIB again.
fn find_sync(full: bool) {
    let pp = p();
    let (Some(b), Some(i)) = (pp.find_btn, pp.find_icon) else { return };
    if !(full && NOW.get()) {
        b.hidden(true);
        find_make_room(None);
        return;
    }
    let w = w();
    let studio = LAYOUT_STUDIO_NOW.get();
    let width = if studio { STUDIO_BOX.get().0 } else { COVER_BOX.get().0 };
    let beside = if studio {
        w.more_btn.map_or(0, |m| m.get_width())
    } else if LAYOUT_ALT_NOW.get() {
        w.fav_btn.map_or(0, |f| f.get_width())
    } else {
        0
    };
    b.pos(width - STUDIO_MARGIN - beside - FIND_BTN, switcher::back_btn_centre_y() - FIND_BTN / 2);
    find_make_room(if studio {
        w.studio_text_col
    } else if LAYOUT_ALT_NOW.get() {
        pp.head_col
    } else {
        None
    });
    i.style_image_recolor(if backdrop().is_some() { crate::lv::WHITE } else { theme::theme().text_primary }, 0);
    b.hidden(false);
    b.move_foreground();
}

/// Everything the swipe moves at `progress` of the way to the words; at 0
/// every style touched is handed back.
pub(super) fn progress_apply(progress: i32) {
    let pp = p();
    let Some(pane) = pp.pane else { return };
    let progress = progress.clamp(0, FULL);
    PROGRESS.set(progress);
    find_sync(progress == FULL);
    let rest = progress == 0;
    let (cw, _) = COVER_BOX.get();
    let travel = cw - PANE_X.get();
    if rest {
        pane.hidden(true);
    } else if pane.is_hidden() {
        pane.hidden(false);
        pane.move_foreground();
    }
    screen_hold_update();
    pane.x(PANE_X.get() + travel * (FULL - progress) / FULL);
    if rest || !LOOK_ON.get() {
        look(!rest);
    }
    let away = -cw * progress / FULL;
    let w = w();
    if LAYOUT_STUDIO_NOW.get() {
        shift(w.studio_cover, away);
        shift(w.studio_empty, away);
        shift(w.studio_quality, away);
        return;
    }
    shift(w.cover_img, away);
    shift(w.cover_placeholder, away);
    if !LAYOUT_ALT_NOW.get() {
        return; // the names stay in their row below the sleeve
    }
    // The pills go with the sleeve and come up at the top once the words are in.
    shift(w.alt_text_col, away);
    shift(w.alt_fav_circle, away);
    let full = progress == FULL;
    star_to_head(full);
    if let Some(h) = pp.head {
        if full {
            head_sync();
            h.hidden(false);
            h.move_foreground();
            if let Some(b) = pp.find_btn.filter(|b| !b.is_hidden()) {
                b.move_foreground();
            }
        } else {
            h.hidden(true);
        }
    }
}

/// The edge fade is off while the page moves: a masked layer per frame is too
/// much for a swipe.
fn fade(on: bool) {
    let Some(v) = p().view else { return };
    let src = MASK.with(|m| m.as_ref().map(|b| b.1.raw()));
    if let Some(src) = src {
        unsafe { lv_obj_set_style_bitmap_mask_src(v.raw(), if on { src.cast() } else { std::ptr::null() }, 0) };
    }
}

unsafe extern "C" fn progress_exec(_: *mut c_void, v: i32) {
    progress_apply(v);
}

unsafe extern "C" fn slid(_: *mut lv_anim_t) {
    fade(true);
}

fn slide_to(progress: i32) {
    let Some(pane) = p().pane else { return };
    crate::lv::anim_delete(pane, Some(progress_exec));
    if PROGRESS.get() == progress {
        progress_apply(progress);
        fade(true);
        return;
    }
    fade(false);
    Anim::new(pane, progress_exec)
        .values(PROGRESS.get(), progress)
        .duration(SLIDE_MS)
        .path(lv_anim_path_ease_out)
        .completed(slid)
        .start();
}

/// Studio's head place, between the chevron and the right edge.
pub(super) fn head_top() -> i32 {
    (switcher::back_btn_centre_y() - STUDIO_HEAD_H / 2).max(2)
}

/// Where the page goes in the arrangement on show.
pub(super) fn layout() {
    let pp = p();
    let (Some(pane), Some(view), Some(note)) = (pp.pane, pp.view, pp.note) else { return };
    let (cw, ch) = COVER_BOX.get();
    let (sw, sh) = STUDIO_BOX.get();
    let studio = LAYOUT_STUDIO_NOW.get();
    let head_bottom = head_top() + STUDIO_HEAD_H + STUDIO_BADGE_GAP;
    let top = if LAYOUT_ALT_NOW.get() || studio { head_bottom } else { switcher::back_btn_centre_y() + 28 };
    let (mut pane_y, mut x, mut w, mut h) = (0, 0, cw, ch - top);
    if studio {
        pane_y = top;
        let mut bottom = sh - STUDIO_BOTTOM;
        if LAYOUT_WAVE_NOW.get() && w_().wave_canvas.is_some() {
            bottom -= WAVE_HEIGHT - PROGRESS_TRACK_HEIGHT;
        }
        x = STUDIO_MARGIN;
        w = sw - 2 * STUDIO_MARGIN;
        h = bottom - top;
    }
    PANE_X.set(x);
    let view_x = if studio { 0 } else { STUDIO_MARGIN };
    let view_y = top - pane_y;
    let view_w = w - 2 * view_x;
    // Into the new arrangement with the old one's styles handed back.
    crate::lv::anim_delete(pane, Some(progress_exec));
    progress_apply(0);
    STAR_UP.set(false);
    if let Some(hd) = pp.head {
        hd.hidden(true);
    }
    pane.y(pane_y);
    pane.size(w, h + view_y);
    view.pos(view_x, view_y);
    view.size(view_w, h);
    VIEW_H.set(h);
    pad();
    mask_build(view_w, h);
    note.size(view_w, SIZE_CONTENT);
    note.pos(view_x, view_y + h / 2 - 20);
    if let Some(hd) = pp.head {
        hd.pos(STUDIO_MARGIN, head_top());
        hd.size(cw - 2 * STUDIO_MARGIN, STUDIO_HEAD_H);
    }
    progress_apply(if NOW.get() { FULL } else { 0 });
}

fn w_() -> W {
    w()
}

/// Up or away, remembered either way: it stays from one track to the next.
fn commit(on: bool) {
    WANTED.set(on);
    let state = device_state::get();
    ALLOWED.set(on && playing_local_file(&state));
    NOW.set(ALLOWED.get() && has_words());
    if NOW.get() {
        slide_to(FULL);
        request(&state);
        follow(state.progress_current_secs);
    } else {
        slide_to(0);
    }
}

/// The words for the file playing have been read: up with words, gone
/// without; wanted and put away, back on the first track with words.
pub(super) fn settle() {
    let now = ALLOWED.get() && has_words();
    if now == NOW.get() || p().pane.is_none() {
        return;
    }
    NOW.set(now);
    slide_to(if now { FULL } else { 0 });
    if now {
        follow(device_state::get().progress_current_secs);
    }
}

pub(super) fn wanted() -> bool {
    WANTED.get()
}

pub(super) fn allowed() -> bool {
    ALLOWED.get()
}

/// The arrangement decided whether the wanted page may be up for this file.
pub(super) fn set_allowed(ok: bool, state: &device_state::State) {
    ALLOWED.set(ok);
    if !ok {
        NOW.set(false);
    } else if LOADED.get() && PATH.with(|p| *p == state.current_file) {
        NOW.set(line_count() > 0);
    }
}

/// Read again from the .lrc now beside the file.
pub fn reload(path: &str) {
    let state = device_state::get();
    if state.current_file != path {
        return;
    }
    let up = NOW.get();
    PATH.with(|p| p.clear());
    request(&state);
    if !up {
        commit(true);
    }
}

fn fetched(path: String, res: Result<Vec<lrclib::Record>, lrclib::Outcome>) {
    FETCHING.set(false);
    toast::busy_end();
    match res {
        Ok(records) => {
            // For the track it was asked about, over the player it was asked from.
            if SHEET_OPEN.get() && device_state::get().current_file == path {
                lyricsearch::open(&path, records);
            }
        }
        Err(lrclib::Outcome::Instrumental) => toast::plain("lyrics_instrumental"),
        Err(lrclib::Outcome::NotFound) => toast::plain("lyrics_not_found"),
        Err(lrclib::Outcome::NoTags) => toast::error("lyrics_no_tags"),
        Err(_) => toast::error("lyrics_download_failed"),
    }
}

fn wifi_online() -> bool {
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

fn wifi_wait_end() {
    if let Some(t) = WIFI_TIMER.replace(None) {
        t.delete();
    }
}

fn wifi_tick(_: Timer) {
    // Another track, or Wi-Fi off again: no longer wanted.
    if !wifi::enabled() || WIFI_PATH.with(|p| *p != device_state::get().current_file) {
        wifi_wait_end();
        toast::busy_end();
        return;
    }
    if wifi_online() {
        wifi_wait_end();
        toast::busy_end();
        search_run();
        return;
    }
    if unsafe { lv_tick_elaps(WIFI_SINCE.get()) } >= WIFI_WAIT_MS {
        wifi_wait_end();
        toast::busy_end();
        toast::error("lyrics_wifi_failed");
    }
}

fn enable_wifi() {
    let state = device_state::get();
    if state.current_file.is_empty() || !playing_local_file(&state) {
        return;
    }
    WIFI_PATH.with(|p| *p = state.current_file.clone());
    wifi::set_enabled(true);
    WIFI_SINCE.set(tick());
    if WIFI_TIMER.get().is_none() {
        WIFI_TIMER.set(Some(Timer::new(WIFI_POLL_MS, wifi_tick)));
    }
    toast::busy_dismissable("lyrics_wifi_connecting");
}

/// Wi-Fi off and switchable: the question offers that instead; the search
/// starts by itself once the link has an address.
fn offer_wifi() -> bool {
    if WIFI_TIMER.get().is_some() {
        toast::busy_dismissable("lyrics_wifi_connecting");
        return true;
    }
    if wifi::enabled() || !wifi::available() {
        return false;
    }
    confirm::show(
        Some("lyrics_download_title"),
        Some("lyrics_wifi_off_note"),
        Some("lyrics_enable_wifi"),
        Some(Box::new(enable_wifi)),
    );
    true
}

fn search_start() {
    if !FETCHING.get() && offer_wifi() {
        return;
    }
    search_run();
}

/// The file looked up on LRCLIB on a thread of its own; what is found is
/// listed to pick from.
fn search_run() {
    if FETCHING.get() {
        toast::busy_dismissable("lyrics_downloading");
        return;
    }
    if wifi::status().state != wifi::State::Connected {
        toast::error("lyrics_no_wifi");
        return;
    }
    let s = device_state::get();
    if s.current_file.is_empty() || !playing_local_file(&s) {
        return;
    }
    let m = &s.metadata;
    // The track's own performer; the album's artist only when it names none.
    let artist = if m.artist.is_empty() { m.album_artist.clone() } else { m.artist.clone() };
    let (path, title, album) = (s.current_file.clone(), m.title.clone(), m.album.clone());
    let duration = (s.progress_total_secs + 0.5) as i32;
    let spawned = std::thread::Builder::new().name("lrclib".into()).spawn(move || {
        let res = lrclib::search_lyrics(&title, &artist, &album, duration);
        gui::post(move || fetched(path, res));
    });
    if spawned.is_ok() {
        FETCHING.set(true);
        toast::busy_dismissable("lyrics_downloading");
    }
}

/// A swipe to the words of a file that has none.
fn offer_download() {
    if FETCHING.get() {
        toast::busy_dismissable("lyrics_downloading");
        return;
    }
    if offer_wifi() {
        return;
    }
    confirm::show(
        Some("lyrics_download_title"),
        Some("lyrics_download_note"),
        Some("lyrics_download"),
        Some(Box::new(search_start)),
    );
}

#[derive(Clone, Copy, Default)]
struct Drag {
    start: lv_point_t,
    tracking: bool,
    engaged: bool,
    /// No words to pull in: the swipe offers to download them.
    asking: bool,
}

static DRAG: Ui<Drag> = Ui::new(Drag {
    start: lv_point_t { x: 0, y: 0 },
    tracking: false,
    engaged: false,
    asking: false,
});

fn point() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut pt = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut pt) };
    Some(pt)
}

/// Pulls the page in (on the sleeve, right to left) or pushes it out (on the
/// words, left to right). Sideways only.
fn drag(e: Event, opening: bool) {
    let Some(pane) = p().pane else { return };
    let Some(pt) = point() else { return };
    let code = e.code();
    let mut d = DRAG.get();
    if code == LV_EVENT_PRESSED {
        d.tracking = if opening { !NOW.get() && available() && LOADED.get() } else { NOW.get() };
        d.asking = opening && !has_words();
        d.engaged = false;
        d.start = pt;
        DRAG.set(d);
        return;
    }
    if !d.tracking {
        return;
    }
    let (dx, dy) = (pt.x - d.start.x, pt.y - d.start.y);
    let (cw, _) = COVER_BOX.get();
    if code == LV_EVENT_PRESSING {
        if !d.engaged {
            let indev = unsafe { lv_indev_active() };
            // The column being scrolled, or a vertical movement: not this.
            if !unsafe { lv_indev_get_scroll_obj(indev) }.is_null() || (dy.abs() >= DRAG_PX && dy.abs() > dx.abs()) {
                d.tracking = false;
                DRAG.set(d);
                return;
            }
            if dx.abs() < DRAG_PX || dx.abs() < 2 * dy.abs() {
                return;
            }
            if (opening && dx > 0) || (!opening && dx < 0) {
                d.tracking = false; // the other way: not this gesture
                DRAG.set(d);
                return;
            }
            d.engaged = true;
            DRAG.set(d);
            SWIPED.set(true);
            if d.asking {
                return; // the sleeve stays: there is no page to bring
            }
            crate::lv::anim_delete(pane, Some(progress_exec));
            fade(false);
            if opening {
                progress_apply(1); // up, so the request below finds it on screen
                let s = device_state::get();
                request(&s);
                follow(s.progress_current_secs);
            }
        }
        if d.asking {
            return;
        }
        let moved = dx * FULL / cw.max(1);
        progress_apply(if opening { -moved } else { FULL - moved });
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        d.tracking = false;
        let engaged = d.engaged;
        d.engaged = false;
        DRAG.set(d);
        if !engaged {
            return;
        }
        let far = dx.abs() > cw / COMMIT_FRACTION;
        if d.asking {
            if far {
                offer_download();
            }
        } else {
            commit(if opening { far } else { !far });
        }
        // After this gesture's CLICKED has been seen.
        crate::lv::async_call(|| SWIPED.set(false));
    }
}

/// A tap on a timed line plays from where it is sung.
fn tap() {
    let Some(v) = p().view else { return };
    if SWIPED.get() || !synced() {
        return;
    }
    let Some(pt) = point() else { return };
    let times: Vec<i32> = CUR.with(|c| c.as_ref().map(|l| l.lines.iter().map(|x| x.ms).collect()).unwrap_or_default());
    for (i, child) in v.children().enumerate().take(times.len()) {
        let a = child.coords();
        // The gap between two lines belongs to the one above it.
        if pt.y >= a.y1 && pt.y <= a.y2 + LINE_GAP {
            let ms = times[i];
            if ms < 0 {
                return;
            }
            device_state::seek(ms as f64 / 1000.0);
            USER_UNTIL.set(0);
            CENTRED.set(false);
            follow(ms as f64 / 1000.0);
            TAP_MS.set(ms);
            TAP_UNTIL.set(tick().wrapping_add(TAP_WAIT_MS));
            return;
        }
    }
}

pub(super) fn build() {
    let w = w();
    let (Some(panel), Some(screen)) = (w.cover_panel, crate::screens::PLAYER.get()) else { return };
    let pane = Obj::new_obj(panel);
    pane.remove_style_all();
    pane.ignore_layout(true);
    pane.scrollable(false);
    // Presses outside the column go to the sleeve under it.
    pane.clickable(false);
    pane.hidden(true);
    let view = Obj::new_obj(pane);
    view.remove_style_all();
    view.ignore_layout(true);
    view.flex_flow(LV_FLEX_FLOW_COLUMN);
    view.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    view.style_pad_row(LINE_GAP, 0);
    view.style_pad_hor(8, 0);
    view.scroll_dir(LV_DIR_VER);
    view.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    view.on(LV_EVENT_SCROLL_BEGIN, move |_| {
        // A finger, not the column following the music (a timer).
        if !unsafe { lv_indev_active() }.is_null() {
            crate::lv::anim_delete(view, Some(scroll_exec));
            USER_UNTIL.set(tick().wrapping_add(USER_HOLD_MS));
            CENTRED.set(false);
        }
    });
    view.on(LV_EVENT_CLICKED, |_| tap());
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        view.on(code, |e| drag(e, false));
        panel.on(code, |e| drag(e, true));
    }
    let note = Obj::label(pane);
    note.ignore_layout(true);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    note.style_text_font(font::ui24(), 0);
    note.style_text_color(crate::lv::WHITE, 0);
    note.style_text_opa(OPA_70, 0);
    note.hidden(true);
    // Studio's head over the whole screen, copies of the row below (which
    // keeps its place so the controls do not move).
    let head = Obj::new_obj(screen);
    head.remove_style_all();
    head.ignore_layout(true);
    head.scrollable(false);
    head.clickable(false);
    head.hidden(true);
    let col = Obj::new_obj(head);
    col.remove_style_all();
    col.size(COVER_BOX.get().0 - 2 * STUDIO_MARGIN - 2 * 68, SIZE_CONTENT);
    col.align(LV_ALIGN_CENTER, 0, 0);
    col.flex_flow(LV_FLEX_FLOW_COLUMN);
    col.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    col.style_pad_row(4, 0);
    col.scrollable(false);
    col.clickable(false);
    let head_label = |from: Option<Obj>, colour| {
        let l = Obj::label(col);
        l.width(crate::lv::pct(100));
        l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        if let Some(f) = from {
            l.style_text_font(f.get_text_font(0), 0);
        }
        l.style_text_color(colour, 0);
        scrolltext::apply(Some(l));
        l
    };
    let ht = head_label(w.song_title, crate::lv::WHITE);
    let ha = head_label(w.song_artist, crate::lv::rgb(200, 200, 200));
    let fb = Obj::button(screen);
    fb.ignore_layout(true);
    fb.size(FIND_BTN, FIND_BTN);
    fb.style_bg_opa(OPA_TRANSP, 0);
    fb.style_shadow_width(0, 0);
    fb.style_border_width(0, 0);
    fb.ext_click_area(CORNER_BTN_EXT_CLICK);
    fb.on(LV_EVENT_CLICKED, |_| {
        if !sheet_drag_active() {
            search_start();
        }
    });
    fb.hidden(true);
    let fi = Obj::image(fb);
    fi.src(&*ICON_LYRICS_SEARCH);
    fi.add_style(&STYLE_ICON, 0);
    fi.style_image_recolor_opa(OPA_COVER, 0);
    fi.center();
    PARTS.set(Parts {
        pane: Some(pane),
        view: Some(view),
        note: Some(note),
        head: Some(head),
        head_col: Some(col),
        head_title: Some(ht),
        head_artist: Some(ha),
        find_btn: Some(fb),
        find_icon: Some(fi),
    });
}

/// Drops the blur of the sleeve going away, and Studio's look with it.
pub(super) fn bg_forget() {
    BG_GENERATION.set(BG_GENERATION.get().wrapping_add(1));
    if LOOK_ON.get() && !LAYOUT_STUDIO_NOW.get() {
        look(false);
    }
    let pic = SCREEN_PIC.with(|s| s.as_ref().map(|b| b.image().raw().cast::<c_void>()));
    if let (Some(bg), Some(pic), false) = (w().studio_bg, pic, LAYOUT_STUDIO_NOW.get()) {
        if unsafe { lv_image_get_src(bg.raw()) } == pic {
            bg.src_raw(std::ptr::null());
        }
    }
    SCREEN_PIC.with(|s| *s = None);
}

/// Starts the blur of the sleeve just put up, off the interface thread (not
/// in Studio, which has its own).
pub(super) fn bg_prepare() {
    if LAYOUT_STUDIO_NOW.get() {
        return;
    }
    let Some(src) = COVER.with(|c| c.cover.as_ref().map(CoverImage::duplicate)) else { return };
    let Some(screen) = crate::screens::PLAYER.get() else { return };
    let (sw, sh) = (screen.get_width(), screen.get_height());
    let gen = BG_GENERATION.get();
    let _ = std::thread::Builder::new().name("lyricsbg".into()).spawn(move || {
        let out = cover::blur_fill(&src, sw, sh);
        let Some(out) = out else { return };
        gui::post(move || {
            if gen != BG_GENERATION.get() {
                return;
            }
            SCREEN_PIC.with(|s| *s = Some(out));
            if PROGRESS.get() > 0 {
                look(true);
            }
        });
    });
}

pub(super) fn progress() -> i32 {
    PROGRESS.get()
}

/// After a theme change: the words in the new colours.
pub(super) fn look_again() {
    if p().pane.is_some() {
        look(LOOK_ON.get());
    }
}
