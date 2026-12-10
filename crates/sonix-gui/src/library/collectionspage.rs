//! Collections page: named shelves of whole albums.

use crate::library::collectionpage;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, switcher, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::library::collections;
use std::sync::Mutex;

const ROW_HEIGHT: i32 = 88;
const ROW_GAP: i32 = 8;
const ROW_RADIUS: i32 = 12;
const NAME_MAX: usize = collections::NAME_MAX;

static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

#[derive(Default)]
struct Pending {
    picking: bool,
    album_values: Vec<String>,
}
static PENDING: UiRef<Pending> = UiRef::new(Pending { picking: false, album_values: Vec::new() });
static MENU_ID: Mutex<i32> = Mutex::new(-1);
static MENU_NAME: UiRef<String> = UiRef::new(String::new());
static RENAMING_ID: Mutex<i32> = Mutex::new(-1);

fn pending<R>(f: impl FnOnce(&mut Pending) -> R) -> R { PENDING.with(f) }
pub fn screen() -> Option<Obj> { screens::COLLECTIONSPAGE.get() }

pub fn open() {
    let Some(s) = screen() else { return };
    pending(|p| { p.picking = false; p.album_values.clear(); });
    if let Some(t) = TITLE.get() { t.text(&tr("collections")); }
    rebuild_rows();
    switcher::switch_screen(s);
}

/// Pick a collection for these album values (one or many).
pub fn add_albums(values: Vec<String>) {
    if values.is_empty() { return; }
    pending(|p| { p.picking = true; p.album_values = values; });
    if let Some(t) = TITLE.get() { t.text(&tr("add_to_collection")); }
    rebuild_rows();
}

fn dragging() -> bool { crate::nowplaying::player::sheet_drag_active() || switcher::back_drag_active() }

fn open_collection(id: i32, name: &str) {
    if collections::album_count(id) <= 0 {
        gui::notify_popup("collection_empty");
        return;
    }
    collectionpage::open(id, name);
}

fn row_clicked(id: i32, name: &str) {
    if dragging() { return; }
    let (picking, values) = pending(|p| (p.picking, std::mem::take(&mut p.album_values)));
    if !picking {
        open_collection(id, name);
        return;
    }
    let (added, skipped, ok) = collections::add_albums(id, &values);
    if ok && added > 0 {
        toast::success(if added == 1 { "collection_album_added" } else { "collection_albums_added" });
        switcher::back();
    } else if ok && skipped > 0 {
        toast::success("collection_album_already_there");
        switcher::back();
    } else {
        gui::notify_popup("collection_cannot_add_album");
    }
}

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() { l.add_flag(LV_OBJ_FLAG_HIDDEN); }
    *RENAMING_ID.lock().unwrap_or_else(|e| e.into_inner()) = -1;
}

fn name_layer_show(initial: &str) {
    let Some(field) = NAME_FIELD.get() else { return };
    field.ta_text(initial);
    if let Some(kb) = NAME_KEYBOARD.get() { keyboard::reset(kb); }
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    if let Some(l) = NAME_LAYER.get() { l.remove_flag(LV_OBJ_FLAG_HIDDEN); l.move_foreground(); l.move_foreground(); }
}

fn name_accept() {
    let Some(field) = NAME_FIELD.get() else { return };
    let typed = field.ta_get_text();
    let name: String = typed.chars().take(NAME_MAX).collect::<String>().trim_end_matches(' ').to_owned();
    if name.is_empty() { gui::notify_popup("name_required"); return; }
    let renaming = *RENAMING_ID.lock().unwrap_or_else(|e| e.into_inner());
    if renaming >= 0 {
        if !collections::rename(renaming, &name) { gui::notify_popup("collection_name_taken"); return; }
        name_layer_hide();
        rebuild_rows();
        return;
    }
    let id = collections::create(&name);
    if id < 0 { gui::notify_popup("collection_name_taken"); return; }
    let (picking, values) = pending(|p| (p.picking, std::mem::take(&mut p.album_values)));
    if picking && !values.is_empty() {
        let _ = collections::add_albums(id, &values);
        name_layer_hide();
        switcher::back();
        return;
    }
    name_layer_hide();
    rebuild_rows();
}

fn menu_shown(e: Event, id: i32, name: String) {
    e.stop_bubbling();
    if dragging() { return; }
    *MENU_ID.lock().unwrap_or_else(|e| e.into_inner()) = id;
    MENU_NAME.with(|m| *m = name);
    let items = [
        Item::new("rename", || {
            let id = *MENU_ID.lock().unwrap_or_else(|e| e.into_inner());
            let n = MENU_NAME.with(|m| m.clone());
            if id >= 0 && !n.is_empty() { *RENAMING_ID.lock().unwrap_or_else(|e| e.into_inner()) = id; name_layer_show(&n); }
        }),
        Item::new("delete", || {
            let id = *MENU_ID.lock().unwrap_or_else(|e| e.into_inner());
            let n = MENU_NAME.with(|m| m.clone());
            if id < 0 { return; }
            let message = trf("collection_will_be_removed", &[&n]);
            confirm::show(Some("delete_the_collection"), Some(&message), Some("delete"), Some(Box::new(move || {
                if collections::delete(id) { rebuild_rows(); } else { gui::notify_popup("collection_cannot_delete"); }
            })));
        }),
    ];
    popover::show(e.current_target(), &items);
}

fn make_row(parent: Obj) -> Obj {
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

fn add_row(list: Obj, entry: collections::Entry) {
    let row = make_row(list);
    let icon = Obj::image(row);
    icon.src(&*ICON_MENU_PLAYLIST);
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
    name.text(&entry.name);
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui20(), 0);
    let sub = Obj::label(text);
    let n = entry.albums as i64;
    sub.text(&trf(if n == 1 { "collection_album_count" } else { "collection_albums_count" }, &[&n]));
    sub.add_style(&STYLE_TEXT_DIM, 0);
    sub.style_text_font(font::ui16(), 0);

    let picking = pending(|p| p.picking);
    let id = entry.id;
    let nm = entry.name.clone();
    if !picking {
        let more = Obj::button(row);
        more .size(52, 52);
        more.style_radius(26, 0);
        more.style_bg_opa(OPA_TRANSP, 0);
        more.style_bg_opa(OPA_COVER, LV_STATE_PRESSED as u32);
        more.style_border_width(0, 0);
        more.style_shadow_width(0, 0);
        let ml = Obj::label(more);
        ml.src(&*ICON_ELLIPSIS_VERTICAL);
        ml.add_style(&STYLE_ICON, 0);
        ml.center();
        let n2 = nm.clone();
        more.on(LV_EVENT_CLICKED, move |e| menu_shown(e, id, n2.clone()));
    }
    row.on(LV_EVENT_CLICKED, move |_| row_clicked(id, &nm));
}

fn rebuild_rows() {
    let Some(list) = LIST.get() else { return };
    list.clean();
    let rows = collections::list();
    let empty = rows.is_empty();
    for e in rows { add_row(list, e); }
    if let Some(empty_lbl) = EMPTY.get() { if empty { empty_lbl .remove_flag(LV_OBJ_FLAG_HIDDEN); } else { empty_lbl.add_flag(LV_OBJ_FLAG_HIDDEN); } }
}

fn new_collection() {
    *RENAMING_ID.lock().unwrap_or_else(|e| e.into_inner()) = -1;
    name_layer_show("");
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::COLLECTIONSPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::COLLECTIONSPAGE.set(Some(s));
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

    let new_btn = Obj::button(header);
    new_btn .size(52, 52);
    new_btn.style_radius(26, 0);
    new_btn.style_bg_opa(OPA_TRANSP, 0);
    new_btn.style_border_width(0, 0);
    new_btn.style_shadow_width(0, 0);
    let ni = Obj::image(new_btn);
    ni.src(&*ICON_PLUS);
    ni.add_style(&STYLE_ICON, 0);
    ni.center();
    new_btn.on(LV_EVENT_CLICKED, |_| new_collection());

    let list = Obj::new_obj(screen);
    list .size(lv::pct(100), lv::pct(86));
    list.align(LV_ALIGN_BOTTOM_MID as _, 0, 0);
    list.style_pad_all(12, 0);
    list.style_pad_row(ROW_GAP, 0);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.add_flag(LV_OBJ_FLAG_SCROLLABLE);
    list .flex_flow(LV_FLEX_FLOW_COLUMN);
    LIST.set(Some(list));

    let empty = Obj::label(screen);
    empty.text(&tr("collection_none"));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.align(LV_ALIGN_CENTER as _, 0, 0);
    EMPTY.set(Some(empty));

    // Name dialog layer
    let nl = Obj::new_obj(screen);
    nl .size(lv::pct(100), lv::pct(100));
    nl.style_bg_opa(OPA_COVER, 0);
    nl.add_style(&STYLE_CARD, 0);
    nl.add_flag(LV_OBJ_FLAG_HIDDEN);
    NAME_LAYER.set(Some(nl));

    let heading = Obj::label(nl);
    heading.text(&tr("collection_name"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    heading.align(LV_ALIGN_TOP_LEFT as _, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);

    let close = Obj::button(nl);
    close .size(52, 52);
    close.align(LV_ALIGN_TOP_RIGHT as _, -cfg.padding, cfg.padding + cfg.top_bar_height);
    close.style_radius(26, 0);
    close.style_bg_opa(OPA_TRANSP, 0);
    close.style_border_width(0, 0);
    close.style_shadow_width(0, 0);
    let ci = Obj::image(close);
    ci.src(&*ICON_CLOSE);
    ci.add_style(&STYLE_ICON, 0);
    ci.center();
    close.on(LV_EVENT_CLICKED, |_| name_layer_hide());

    let field = Obj::textarea(nl);
    field.ta_one_line(true);
    field.ta_max_length(NAME_MAX as u32);
    field.ta_placeholder(&tr("name"));
    field .size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT as _, cfg.padding, cfg.padding + cfg.top_bar_height + 60);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    NAME_FIELD.set(Some(field));
    NAME_KEYBOARD.set(Some(keyboard::create(nl, cfg.screen_width, 316, field, Accept::Text("ok"), name_accept)));
}
