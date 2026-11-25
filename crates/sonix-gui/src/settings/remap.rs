//! Settings > Other > Remap keys (remap.c).
//!
//! The page shows the side of the device -- a photograph, not a drawing -- and
//! writes what each button does beside it. Tapping the button in the photo, or
//! the row next to it, opens the choice. A photograph rather than named rows
//! because the buttons have no names anyone would recognise: "Previous" is
//! what one does now, circular on the page that changes it.
//!
//! The R3 Pro II has buttons on both flanks: the media side at the top left
//! with its rows beside it, the volume side at the bottom right with its rows
//! to its left. The R1 has every button on its right flank: one photo standing
//! on the bottom edge, taller rows, and the double click under them.
//!
//! The photos live on the rootfs, loaded when the page opens and freed when it
//! closes (a picture seen once a year does not stay resident on 64 MB), one
//! file per theme: a dark device on a dark page has no outline. Transparency
//! is blended once against the page background, then it is plain RGB565.

use crate::fonts;
use crate::lv::{self, font, sys::*, Event, Font, Image, Obj, Ui, UiRef, OPA_40, OPA_60, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::popover::{self, Item};
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::core::respath::SONIX_RESOURCE_DIR;
use sonix_system::device::sysinfo;
use sonix_system::input::keymap::{Action, Button, KEYMAP};
use sonix_system::log_err;

const PHOTO_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// The leader line tying a row to its button, and the row heights.
const LEADER_W: i32 = 18;
const ROW_H: i32 = 44;
const R1_ROW_H: i32 = 56;
/// Between the last button's row and the double-click row.
const DOUBLE_ROW_GAP: i32 = 40;
/// The touch zone over a flank: the buttons sit on its outer edge.
const HIT_W: i32 = 86;
const BTN_COUNT: usize = Button::COUNT;
const ACTION_COUNT: usize = Action::COUNT;

/// A button as a rectangle inside the photo: generous in width (the pictured
/// button is no touch target) but inside the device outline, so a finger that
/// misses hits nothing rather than the wrong button.
#[derive(Clone, Copy)]
struct Hit {
    button: Button,
    y: i32,
    h: i32,
}

const fn hit(button: Button, y: i32, h: i32) -> Hit {
    Hit { button, y, h }
}

/// The R3 Pro II's right flank, top to bottom. Power does one thing and that
/// is not negotiable.
static PLAY_HITS: [Hit; 3] = [hit(Button::Prev, 22, 50), hit(Button::Play, 85, 58), hit(Button::Next, 143, 59)];
/// Its left flank; below the rocker is the card door, not a button.
static VOL_HITS: [Hit; 2] = [hit(Button::VolUp, 145, 57), hit(Button::VolDown, 202, 58)];
/// The R1's one flank under the power button.
static R1_HITS: [Hit; 4] =
    [hit(Button::VolUp, 190, 64), hit(Button::VolDown, 254, 64), hit(Button::Play, 360, 66), hit(Button::Next, 426, 67)];

/// The buttons by the names they carry on the case.
const BUTTON_NAMES: [&str; BTN_COUNT] =
    ["remap_button_prev", "remap_button_play", "remap_button_next", "remap_button_vol_up", "remap_button_vol_down"];

#[derive(Clone, Copy)]
struct Side {
    dark: &'static str,
    light: &'static str,
    /// Where the photo sits on screen, and its size.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hits: &'static [Hit],
    /// A right flank: buttons on the photo's right, rows beyond.
    rows_on_right: bool,
    /// None for a side this player does not have.
    image: Option<Obj>,
}

/// The decoded photo of a side, owned here.
struct Photo {
    _pixels: Box<[u16]>,
    dsc: Box<Image>,
}

static SIDES: Ui<[Option<Side>; 2]> = Ui::new([None, None]);
static PHOTOS: UiRef<[Option<Photo>; 2]> = UiRef::new([None, None]);
static VALUE_LABELS: Ui<[Option<Obj>; BTN_COUNT]> = Ui::new([None; BTN_COUNT]);
static ROWS: Ui<[Option<Obj>; BTN_COUNT]> = Ui::new([None; BTN_COUNT]);
static ROW_FONT: Ui<Option<Font>> = Ui::new(None);
static SCREEN: Ui<Option<Obj>> = Ui::new(None);

/// The double click (R1 only): its row and dialog.
static DOUBLE_VALUE: Ui<Option<Obj>> = Ui::new(None);
static DOUBLE_VEIL: Ui<Option<Obj>> = Ui::new(None);
static DOUBLE_DONE: Ui<Option<Obj>> = Ui::new(None);
static DOUBLE_BUTTON_PILLS: Ui<[Option<Obj>; BTN_COUNT]> = Ui::new([None; BTN_COUNT]);
static DOUBLE_ACTION_PILLS: Ui<[Option<Obj>; ACTION_COUNT]> = Ui::new([None; ACTION_COUNT]);
static DOUBLE_PICK_BUTTON: Ui<Option<Button>> = Ui::new(None);

pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

// ---------------------------------------------------------------------------
// the photos
// ---------------------------------------------------------------------------

fn pack565(r: u32, g: u32, b: u32) -> u16 {
    (((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)) as u16
}

/// RGBA blended over `bg` into RGB565.
fn blend_565(rgba: &[u8], bg: (u32, u32, u32)) -> Box<[u16]> {
    rgba.chunks_exact(4)
        .map(|px| {
            let a = px[3] as u32;
            let mix = |c: u8, b: u32| (c as u32 * a + b * (255 - a) + 127) / 255;
            pack565(mix(px[0], bg.0), mix(px[1], bg.1), mix(px[2], bg.2))
        })
        .collect()
}

fn side_free(i: usize) {
    if let Some(img) = SIDES.get()[i].and_then(|s| s.image) {
        img.src_raw(std::ptr::null());
        img.hidden(true);
    }
    if let Some(p) = PHOTOS.with(|ph| ph[i].take()) {
        // LVGL's cache is indexed by pointer: a reopened page could get the
        // same address and reuse the stale entry over freed memory.
        unsafe { lv_image_cache_drop(p.dsc.raw().cast()) };
    }
}

fn decode_png(path: &str) -> Option<(Vec<u8>, i32, i32)> {
    let size = std::fs::metadata(path).ok()?.len();
    if size == 0 || size > PHOTO_MAX_BYTES {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let (mut w, mut h, mut comp) = (0, 0, 0);
    let p = unsafe { sonix_ffi::stb::stbi_load_from_memory(data.as_ptr(), data.len() as i32, &mut w, &mut h, &mut comp, 4) };
    if p.is_null() {
        return None;
    }
    let ok = w > 0 && h > 0;
    let px = if ok { unsafe { std::slice::from_raw_parts(p, (w * h * 4) as usize) }.to_vec() } else { Vec::new() };
    unsafe { sonix_ffi::stb::stbi_image_free(p.cast()) };
    ok.then_some((px, w, h))
}

fn side_load(i: usize, bg: lv_color_t) {
    let Some(side) = SIDES.get()[i] else { return };
    let Some(img) = side.image else { return };
    side_free(i);
    let path = format!("{SONIX_RESOURCE_DIR}/gui/{}", if theme::is_dark() { side.dark } else { side.light });
    let Some((rgba, w, h)) = decode_png(&path) else {
        log_err!("remap: {path} missing or cannot be decoded");
        return;
    };
    let pixels = blend_565(&rgba, (bg.red as u32, bg.green as u32, bg.blue as u32));
    let hdr = Image::header(LV_COLOR_FORMAT_RGB565, w as u32, h as u32, w as u32 * 2);
    let dsc = Box::new(Image::new(hdr, pixels.as_ptr().cast(), (w * h * 2) as u32));
    let src = dsc.raw();
    PHOTOS.with(|ph| ph[i] = Some(Photo { _pixels: pixels, dsc }));
    img.src_raw(src.cast());
    img.hidden(false);
}

fn photos_show() {
    let bg = theme::theme().screen_bg;
    side_load(0, bg);
    side_load(1, bg);
}

fn photos_free() {
    side_free(0);
    side_free(1);
}

// ---------------------------------------------------------------------------
// choosing an action
// ---------------------------------------------------------------------------

fn text_width(text: &str, f: Font) -> i32 {
    let mut p = lv_point_t::default();
    lv::with_cstr(text, |s| unsafe { lv_text_get_size(&mut p, s, f.0, 0, 0, LV_COORD_MAX as i32, LV_TEXT_FLAG_NONE) });
    p.x
}

/// The rows' size: the largest of the row font and the two under it at which
/// every row's action fits, all alike so the column reads as one list. A name
/// that fits at none of them is cut with dots.
fn refresh_values() {
    let steps = [font::ui22(), font::ui20(), font::ui18()];
    let row_font = ROW_FONT.get().unwrap_or(steps[0]);
    let mut step = steps.iter().position(|f| *f == row_font).unwrap_or(steps.len() - 1);
    let labels = VALUE_LABELS.get();
    for (i, l) in labels.iter().enumerate() {
        let Some(l) = l else { continue };
        let text = tr(KEYMAP.get(Button::ALL[i]).name());
        let width = l.get_style_width(LV_PART_MAIN);
        while step + 1 < steps.len() && text_width(&text, steps[step]) > width {
            step += 1;
        }
    }
    for (i, l) in labels.iter().enumerate() {
        let Some(l) = l else { continue };
        l.style_text_font(steps[step], 0);
        l.height(steps[step].line_height());
        l.text(&tr(KEYMAP.get(Button::ALL[i]).name()));
    }
}

fn refresh_double() {
    let Some(value) = DOUBLE_VALUE.get() else { return };
    if KEYMAP.double_enabled() {
        let b = KEYMAP.double_button().map_or("", |b| BUTTON_NAMES[b as usize]);
        value.text(&format!("{} \u{2192} {}", tr(b), tr(KEYMAP.double_action().name())));
    } else {
        value.text(&tr("keymap_nothing"));
    }
    if let Some(d) = DOUBLE_DONE.get() {
        d.style_bg_color(theme::theme().surface_pressed, 0);
    }
    let pick = DOUBLE_PICK_BUTTON.get();
    for (i, p) in DOUBLE_BUTTON_PILLS.get().iter().enumerate() {
        settingsrow::pill_active(*p, pick == Some(Button::ALL[i]));
    }
    let action = if KEYMAP.double_enabled() { KEYMAP.double_action() } else { Action::None };
    for (i, p) in DOUBLE_ACTION_PILLS.get().iter().enumerate() {
        settingsrow::pill_active(*p, Action::ALL[i] == action);
    }
}

fn double_button_picked(_: Event, b: i32) {
    let button = Button::ALL[b as usize];
    DOUBLE_PICK_BUTTON.set(Some(button));
    let action = if KEYMAP.double_enabled() { KEYMAP.double_action() } else { Action::None };
    KEYMAP.set_double(Some(button), action, &mut config::main());
    refresh_double();
}

fn double_action_picked(_: Event, a: i32) {
    KEYMAP.set_double(DOUBLE_PICK_BUTTON.get(), Action::ALL[a as usize], &mut config::main());
    refresh_double();
}

fn double_open() {
    let Some(veil) = DOUBLE_VEIL.get() else { return };
    if switcher::back_drag_active() {
        return;
    }
    // With nothing set the first of the buttons is chosen, so picking an
    // action is all it takes.
    let pills = DOUBLE_BUTTON_PILLS.get();
    let pick = KEYMAP
        .double_button()
        .filter(|b| pills[*b as usize].is_some())
        .or_else(|| pills.iter().position(Option::is_some).map(|i| Button::ALL[i]));
    DOUBLE_PICK_BUTTON.set(pick);
    refresh_double();
    veil.hidden(false);
    veil.move_foreground();
}

fn dialog_heading(parent: Obj, key: &str) {
    let l = Obj::label(parent);
    l.text(&tr(key));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui20(), 0);
}

/// A size down from the settings pages' pills: the dialog holds ten of them.
fn dialog_pill(parent: Obj, key: &str, value: i32, cb: fn(Event, i32)) -> Obj {
    let p = settingsrow::pill(parent, key, value, cb);
    p.height(46);
    p.style_pad_hor(18, 0);
    if let Some(l) = p.child(0) {
        l.style_text_font(font::ui20(), 0);
    }
    p
}

fn dialog_pills(parent: Obj) -> Obj {
    let p = Obj::new_obj(parent);
    p.remove_style_all();
    p.size(lv::pct(100), SIZE_CONTENT);
    p.style_pad_gap(8, 0);
    p.scrollable(false);
    p.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    p
}

/// The buttons this model has, the actions, and a close button. Every tap
/// is saved at once.
fn build_double_dialog(cfg: &GuiConfig, hits: &[Hit]) {
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.clickable(true);
    veil.hidden(true);
    // Taps on the card do not bubble here; only the veil itself closes it.
    veil.on(LV_EVENT_CLICKED, move |e| {
        if e.target() == veil {
            veil.hidden(true);
        }
    });
    DOUBLE_VEIL.set(Some(veil));

    let card = Obj::new_obj(veil);
    card.size(cfg.screen_width - 2 * cfg.padding, SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(16, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_row(10, 0);
    // Scrolls rather than running off the panel with large text.
    card.style_max_height(cfg.screen_height - 2 * cfg.padding, 0);
    card.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    card.clickable(true);
    card.event_bubble(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.center();

    let title = Obj::label(card);
    title.text(&tr("remap_double_click"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);

    let note = Obj::label(card);
    note.text(&tr("remap_double_click_note"));
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);

    dialog_heading(card, "remap_double_click_button");
    let buttons = dialog_pills(card);
    let mut bp = [None; BTN_COUNT];
    for h in hits {
        let b = h.button as usize;
        bp[b] = Some(dialog_pill(buttons, BUTTON_NAMES[b], b as i32, double_button_picked));
    }
    DOUBLE_BUTTON_PILLS.set(bp);

    dialog_heading(card, "remap_double_click_action");
    let actions = dialog_pills(card);
    let mut ap = [None; ACTION_COUNT];
    for (i, a) in Action::ALL.iter().enumerate() {
        ap[i] = Some(dialog_pill(actions, a.name(), i as i32, double_action_picked));
    }
    DOUBLE_ACTION_PILLS.set(ap);

    let done = Obj::button(card);
    done.size(lv::pct(100), 50);
    done.style_radius(RADIUS_CIRCLE, 0);
    done.style_shadow_width(0, 0);
    done.style_border_width(0, 0);
    done.style_bg_color(theme::theme().surface_pressed, 0);
    done.on(LV_EVENT_CLICKED, move |_| veil.hidden(true));
    let dl = Obj::label(done);
    dl.text(&tr("done"));
    dl.add_style(&STYLE_TEXT, 0);
    dl.style_text_font(font::ui22(), 0);
    dl.center();
    DOUBLE_DONE.set(Some(done));
}

/// The row, in the free space under the last button's row.
fn build_double_row(screen: Obj, x: i32, y: i32, w: i32) {
    let row = Obj::button(screen);
    row.pos(x, y);
    row.size(w, SIZE_CONTENT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(10, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(14, 0);
    row.style_pad_ver(10, 0);
    row.style_pad_row(2, 0);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_COLUMN);
    row.on(LV_EVENT_CLICKED, |_| double_open());

    let name = Obj::label(row);
    name.text(&tr("remap_double_click"));
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.width(lv::pct(100));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui22(), 0);

    let value = Obj::label(row);
    value.long_mode(LV_LABEL_LONG_MODE_WRAP);
    value.width(lv::pct(100));
    value.add_style(&STYLE_TEXT_DIM, 0);
    value.style_text_font(font::ui18(), 0);
    DOUBLE_VALUE.set(Some(value));
}

/// Six entries, as many as the popover shows: one per action, plus "none" --
/// a button pressed by accident in a pocket is reason enough to disable it.
fn open_chooser(button: Button) {
    let Some(row) = ROWS.get()[button as usize] else { return };
    let current = KEYMAP.get(button);
    let items: Vec<Item> = Action::ALL
        .iter()
        .map(|&a| {
            Item::new(&tr(a.name()), move || {
                KEYMAP.set(button, a, &mut config::main());
                refresh_values();
            })
            .checked(a == current)
        })
        .collect();
    // Anchored on the row even when the photo was touched: next to an
    // invisible rectangle on a screen edge it would end up half off-screen.
    popover::show(row, &items);
}

fn pick(button: Button) {
    if !switcher::back_drag_active() {
        open_chooser(button);
    }
}

// ---------------------------------------------------------------------------
// building the page
// ---------------------------------------------------------------------------

/// One side: the photo, and next to each button a row saying what it does,
/// on the far side of the photo from the device's body.
fn build_side(screen: Obj, side: &mut Side, cfg: &GuiConfig, row_h: i32, row_font: Font) {
    let img = Obj::image(screen);
    img.pos(side.x, side.y);
    img.size(side.w, side.h);
    img.hidden(true); // until loaded
    side.image = Some(img);

    let (hit_x, col_x, col_w, leader_x) = if side.rows_on_right {
        let col_x = side.x + side.w + LEADER_W;
        (side.x + side.w - HIT_W, col_x, cfg.screen_width - col_x - cfg.padding, side.x + side.w)
    } else {
        (side.x, cfg.padding, side.x - LEADER_W - cfg.padding, side.x - LEADER_W)
    };

    let mut rows = ROWS.get();
    let mut labels = VALUE_LABELS.get();
    for h in side.hits {
        let centre = side.y + h.y + h.h / 2;
        let button = h.button;

        // Invisible: what is seen is the photographed button itself.
        let zone = Obj::new_obj(screen);
        zone.remove_style_all();
        zone.pos(hit_x, side.y + h.y);
        zone.size(HIT_W, h.h);
        zone.clickable(true);
        zone.scrollable(false);
        zone.on(LV_EVENT_CLICKED, move |_| pick(button));

        // Without it, rows stacked by closely spaced buttons are matched by eye.
        let leader = Obj::new_obj(screen);
        leader.remove_style_all();
        leader.pos(leader_x, centre - 1);
        leader.size(LEADER_W, 2);
        leader.style_bg_color(theme::theme().text_secondary, 0);
        leader.style_bg_opa(OPA_40, 0);

        // Touchable too: a wide target is easier than an 86-pixel one.
        let row = Obj::button(screen);
        row.pos(col_x, centre - row_h / 2);
        row.size(col_w, row_h);
        row.add_style(&STYLE_CARD, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(10, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(14, 0);
        row.scrollable(false);
        row.on(LV_EVENT_CLICKED, move |_| pick(button));
        rows[button as usize] = Some(row);

        // One line, cut with dots: a wrapped name would spill onto the next row.
        let value = Obj::label(row);
        value.long_mode(LV_LABEL_LONG_MODE_DOTS);
        value.width(col_w - 28);
        value.height(row_font.line_height());
        value.add_style(&STYLE_TEXT, 0);
        value.style_text_font(row_font, 0);
        value.align(LV_ALIGN_LEFT_MID, 0, 0);
        labels[button as usize] = Some(value);
    }
    ROWS.set(rows);
    VALUE_LABELS.set(labels);
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    screen.scrollable(false);
    SCREEN.set(Some(screen));

    let model = sysinfo::model().or_else(|| sysinfo::model_by_panel(cfg.screen_width, cfg.screen_height));
    let one_flank = model.is_some_and(|m| m.one_flank);

    let title = settingsrow::title(screen, cfg, "remap_buttons");
    settingsrow::title_corner_slots(Some(title), cfg, 0);

    let row_h = if one_flank { R1_ROW_H } else { ROW_H };
    let row_font = if one_flank { font::ui22() } else { font::ui20() };
    ROW_FONT.set(Some(row_font));
    // The size refresh_values() settles on depends on the text size.
    fonts::register_change(refresh_values);

    // Sizes are the files'; the R3 Pro II's right flank starts under the
    // title, its left flank runs past the bottom edge; the R1's photo stands
    // on the bottom edge.
    let mut play = if one_flank {
        Side { dark: "", light: "", x: 0, y: cfg.screen_height - 663, w: 229, h: 663, hits: &R1_HITS, rows_on_right: true, image: None }
    } else {
        // The first column of the light photo is not opaque.
        Side { dark: "", light: "", x: -1, y: 126, w: 185, h: 411, hits: &PLAY_HITS, rows_on_right: true, image: None }
    };
    play.dark = "remap-play-dark.png";
    play.light = "remap-play-light.png";
    build_side(screen, &mut play, cfg, row_h, row_font);

    let mut sides = [Some(play), None];
    if !one_flank {
        let mut vol = Side {
            dark: "remap-vol-dark.png",
            light: "remap-vol-light.png",
            x: cfg.screen_width - 186,
            y: cfg.screen_height - 294 + 4,
            w: 186,
            h: 294,
            hits: &VOL_HITS,
            rows_on_right: false,
            image: None,
        };
        build_side(screen, &mut vol, cfg, row_h, row_font);
        sides[1] = Some(vol);
    } else {
        // Under the last row, in the rows' column.
        let last = R1_HITS[R1_HITS.len() - 1];
        let col_x = play.x + play.w + LEADER_W;
        let y = play.y + last.y + last.h / 2 + row_h / 2 + DOUBLE_ROW_GAP;
        build_double_row(screen, col_x, y, cfg.screen_width - col_x - cfg.padding);
        build_double_dialog(cfg, &R1_HITS);
        refresh_double();
    }
    SIDES.set(sides);
    refresh_values();

    // The theme may have changed since: which photo, and what it is blended on.
    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        photos_show();
        refresh_values();
        refresh_double();
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| photos_free());
    switcher::attach_back_gesture(Some(screen));
    // Rebuilt only while on screen; otherwise the next open does it.
    theme::register_refresh(|| {
        if SCREEN.get() == Some(lv::screen_active()) {
            photos_show();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_and_packing() {
        assert_eq!(pack565(255, 255, 255), 0xFFFF);
        assert_eq!(pack565(0, 0, 0), 0);
        // Transparent shows the background, opaque the pixel.
        assert_eq!(&*blend_565(&[255, 0, 0, 0], (0, 0, 255)), &[pack565(0, 0, 255)]);
        assert_eq!(&*blend_565(&[255, 0, 0, 255], (0, 0, 255)), &[pack565(255, 0, 0)]);
    }
}
