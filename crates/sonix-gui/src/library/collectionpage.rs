//! One collection: its albums.

use crate::library::medialist;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::switcher;
use sonix_system::core::lang::tr;
use sonix_system::library::collections;
use sonix_system::library::library::{Filter, List};
use sonix_system::playback::device_state;
use std::sync::Mutex;

const ROW_HEIGHT: i32 = 88;
const ROW_GAP: i32 = 8;
const ROW_RADIUS: i32 = 12;
const PAGE: i32 = 200;

static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static LIST_OBJ: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static CURRENT_ID: Mutex<i32> = Mutex::new(-1);

pub fn screen() -> Option<Obj> { screens::COLLECTIONPAGE.get() }

pub fn open(id: i32, name: &str) {
    let Some(s) = screen() else { return };
    *CURRENT_ID.lock().unwrap_or_else(|e| e.into_inner()) = id;
    if let Some(t) = TITLE.get() { t.text(name); }
    rebuild_rows();
    switcher::switch_screen(s);
}

fn dragging() -> bool { crate::nowplaying::player::sheet_drag_active() || switcher::back_drag_active() }

fn play_collection() {
    let id = *CURRENT_ID.lock().unwrap_or_else(|e| e.into_inner());
    if id < 0 { return; }
    let paths = collections::track_paths(id);
    if paths.is_empty() { gui::notify_popup("collection_nothing_to_play"); return; }
    device_state::play_list(&paths, 0);
    gui::post(|| {
        crate::nowplaying::player::refresh_now_playing();
        crate::nowplaying::player::sheet_open(true);
    });
}

fn open_album(a: &collections::Album) {
    if a.missing || a.value.is_empty() {
        gui::notify_popup("collection_album_missing");
        return;
    }
    medialist::open(&a.name, List::Tracks, Filter::Album, Some(&a.value));
}

static MENU_IDX: Mutex<i32> = Mutex::new(-1);

fn menu_shown(e: Event, idx: i32) {
    e.stop_bubbling();
    if dragging() { return; }
    *MENU_IDX.lock().unwrap_or_else(|e| e.into_inner()) = idx;
    let items = [
        Item::new("collection_remove_album", || {
            let id = *CURRENT_ID.lock().unwrap_or_else(|e| e.into_inner());
            let idx = *MENU_IDX.lock().unwrap_or_else(|e| e.into_inner());
            if id >= 0 && idx >= 0 && collections::remove_album(id, idx) { rebuild_rows(); }
        }),
    ];
    popover::show(e.current_target(), &items);
}

fn make_row_container(parent: Obj) -> Obj {
    let row = Obj::new_obj(parent);
    row .width(lv::pct(100));
    row .height(ROW_HEIGHT);
    row.style_radius(ROW_RADIUS, 0);
    row.style_bg_opa(OPA_COVER, 0);
    row.style_pad_left(20, 0);
    row.style_pad_right(12, 0);
    row.style_pad_column(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row .remove_flag(LV_OBJ_FLAG_SCROLLABLE);
    row.add_flag(LV_OBJ_FLAG_CLICKABLE);
    row .flex_flow(LV_FLEX_FLOW_ROW);
    row .flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED as u32);
    row.add_style(&STYLE_CARD_PRESSED, (LV_STATE_PRESSED | LV_STATE_FOCUSED) as u32);
    row
}

fn add_row(list: Obj, a: collections::Album) {
    let row = make_row_container(list);
    let icon = Obj::image(row);
    icon.src(&*ICON_MENU_ALBUM);
    icon.add_style(&STYLE_ICON, 0);

    let text = Obj::new_obj(row);
    text .flex_grow(1);
    text .flex_flow(LV_FLEX_FLOW_COLUMN);
    text.style_pad_row(2, 0);
    text.style_pad_all(0, 0);
    text.style_bg_opa(OPA_TRANSP, 0);
    text.style_border_width(0, 0);
    text .remove_flag(LV_OBJ_FLAG_SCROLLABLE);
    text .remove_flag(LV_OBJ_FLAG_CLICKABLE);

    let name = Obj::label(text);
    name.text(&a.name);
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui20(), 0);
    let sub = Obj::label(text);
    let subtext = if a.missing {
        if a.artist.is_empty() { tr("collection_album_missing") } else { format!("{} · {}", a.artist, tr("collection_album_missing")) }
    } else { a.artist.clone() };
    sub.text(&subtext);
    sub.add_style(&STYLE_TEXT_DIM, 0);
    sub.style_text_font(font::ui16(), 0);

    let more = Obj::button(row);
    more .size(52, 52);
    more.style_radius(26, 0);
    more.style_bg_opa(OPA_TRANSP, 0);
    more.style_bg_opa(OPA_COVER, LV_STATE_PRESSED as u32);
    more.style_border_width(0, 0);
    more.style_shadow_width(0, 0);
    let ml = Obj::image(more);
    ml.src(&*ICON_ELLIPSIS_VERTICAL);
    ml.add_style(&STYLE_ICON, 0);
    ml.center();
    let idx = a.idx;
    more.on(LV_EVENT_CLICKED, move |e| menu_shown(e, idx));

    let ab = a.clone();
    row.on(LV_EVENT_CLICKED, move |_| { if !dragging() { open_album(&ab); } });
}

fn rebuild_rows() {
    let Some(list) = LIST_OBJ.get() else { return };
    list.clean();
    let id = *CURRENT_ID.lock().unwrap_or_else(|e| e.into_inner());
    let rows = if id >= 0 { collections::albums_page(id, 0, PAGE) } else { Vec::new() };
    let empty = rows.is_empty();
    for a in rows { add_row(list, a); }
    if let Some(e) = EMPTY.get() { if empty { e .remove_flag(LV_OBJ_FLAG_HIDDEN); } else { e.add_flag(LV_OBJ_FLAG_HIDDEN); } }
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::COLLECTIONPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::COLLECTIONPAGE.set(Some(s));
        s
    });
    CFG.with(|c| *c = Some(cfg.clone()));

    let header = Obj::new_obj(screen);
    header .size(lv::pct(100), lv::pct(10));
    header.align(LV_ALIGN_TOP_MID as _, 0, 0);
    header.style_pad_left(12, 0);
    header.style_pad_right(12, 0);
    header.style_pad_column(8, 0);
    header.style_bg_opa(OPA_TRANSP, 0);
    header.style_border_width(0, 0);
    header .remove_flag(LV_OBJ_FLAG_SCROLLABLE);
    header .flex_flow(LV_FLEX_FLOW_ROW);
    header .flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let back = Obj::button(header);
    back .size(52, 52);
    back.style_radius(26, 0);
    back.style_bg_opa(OPA_TRANSP, 0);
    back.style_border_width(0, 0);
    back.style_shadow_width(0, 0);
    let bl = Obj::image(back);
    bl.src(&*ICON_CHEVRON_LEFT);
    bl.add_style(&STYLE_ICON, 0);
    bl.center();
    back.on(LV_EVENT_CLICKED, |_| switcher::back());

    let title = Obj::label(header);
    title.text(&tr("collections"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);
    title .flex_grow(1);
    TITLE.set(Some(title));

    let play = Obj::button(header);
    play .size(52, 52);
    play.style_radius(26, 0);
    play.style_bg_opa(OPA_TRANSP, 0);
    play.style_border_width(0, 0);
    play.style_shadow_width(0, 0);
    let pl = Obj::image(play);
    pl.src(&*ICON_PLAY);
    pl.add_style(&STYLE_ICON, 0);
    pl.center();
    play.on(LV_EVENT_CLICKED, |_| play_collection());

    let list = Obj::new_obj(screen);
    list .size(lv::pct(100), lv::pct(86));
    list.align(LV_ALIGN_BOTTOM_MID as _, 0, 0);
    list.style_pad_all(12, 0);
    list.style_pad_row(ROW_GAP, 0);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.add_flag(LV_OBJ_FLAG_SCROLLABLE);
    list .flex_flow(LV_FLEX_FLOW_COLUMN);
    LIST_OBJ.set(Some(list));

    let empty = Obj::label(screen);
    empty.text(&tr("collection_empty"));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.align(LV_ALIGN_CENTER as _, 0, 0);
    EMPTY.set(Some(empty));
}
