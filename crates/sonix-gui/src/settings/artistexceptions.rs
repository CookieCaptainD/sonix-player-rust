//! The artists never split (artistexceptions.c): a list with a delete button
//! on each row and a "+" in the corner that asks for a name. Each change is
//! saved at once and reported to musicsettings::organize_touched(), which is
//! how the scan options page knows the index has to be filed again.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{ICON_CLOSE, ICON_PLUS, ICON_TRASH};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::lang::tr;
use sonix_system::library::library::scan as library;

const NAME_MAX_LEN: usize = 120;
const KEYBOARD_H: i32 = 316;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static NAMES: UiRef<Vec<String>> = UiRef::new(Vec::new());

pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

fn save() {
    let names = NAMES.with(|n| n.clone());
    library::set_artist_exceptions(&names);
    // The scan options page files the index again (C: the `changed` callback).
    crate::settings::musicsettings::organize_touched();
}

/// The typed name trimmed of spaces; None when empty or already listed (in
/// any case).
fn accepted_name(typed: &str, names: &[String]) -> Option<String> {
    let t: String = typed.chars().take(NAME_MAX_LEN).collect();
    let t = t.trim_matches(' ');
    (!t.is_empty() && !names.iter().any(|n| n.to_lowercase() == t.to_lowercase())).then(|| t.to_string())
}

fn rebuild() {
    let (Some(list), Some(empty)) = (LIST.get(), EMPTY.get()) else { return };
    list.clean();
    let names = NAMES.with(|n| n.clone());
    for (i, name) in names.iter().enumerate() {
        let row = Obj::new_obj(list);
        row.size(lv::pct(100), 84);
        row.add_style(&STYLE_CARD, 0);
        row.style_radius(12, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_left(20, 0);
        row.style_pad_right(8, 0);
        row.style_pad_ver(0, 0);
        row.scrollable(false);
        row.event_bubble(true);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let label = Obj::label(row);
        label.text(name);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);

        let del = Obj::button(row);
        del.size(64, 64);
        del.style_bg_opa(OPA_TRANSP, 0);
        del.style_border_width(0, 0);
        del.style_shadow_width(0, 0);
        del.style_pad_all(0, 0);
        del.on(LV_EVENT_CLICKED, move |_| {
            if switcher::back_drag_active() {
                return;
            }
            let removed = NAMES.with(|n| (i < n.len()).then(|| n.remove(i)).is_some());
            if removed {
                save();
                // Not from inside the row being deleted.
                lv::async_call(rebuild);
            }
        });
        let icon = Obj::image(del);
        icon.src(&*ICON_TRASH);
        icon.add_style(&STYLE_ICON, 0);
        icon.center();
    }
    empty.hidden(!names.is_empty());
}

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
}

fn add_clicked() {
    if switcher::back_drag_active() {
        return;
    }
    let (Some(field), Some(layer), Some(kb)) = (NAME_FIELD.get(), NAME_LAYER.get(), KEYBOARD.get()) else { return };
    field.ta_text("");
    keyboard::reset(kb);
    // Nothing focuses the field -- the keyboard types into it untouched -- so
    // the focus that starts the caret blinking is sent by hand.
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    layer.hidden(false);
    layer.move_foreground();
}

fn accept() {
    let Some(field) = NAME_FIELD.get() else { return };
    let typed = field.ta_get_text();
    name_layer_hide();
    let Some(name) = NAMES.with(|n| accepted_name(&typed, n)) else { return };
    NAMES.with(|n| n.push(name));
    save();
    rebuild();
}

fn corner_button(parent: Obj, cfg: &GuiConfig, icon: &'static lv::Image, cb: fn()) {
    let b = Obj::button(parent);
    b.size(56, 56);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(icon);
    i.add_style(&STYLE_ICON, 0);
    i.center();
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    let screen = Obj::screen();
    SCREEN.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "musicsettings_unsplit_artists");
    settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 1);
    corner_button(screen, cfg, &ICON_PLUS, add_clicked);

    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui22(), 0);
    note.text(&tr("artistexceptions_note"));

    let list = Obj::new_obj(container);
    list.remove_style_all();
    list.size(lv::pct(100), SIZE_CONTENT);
    list.style_pad_row(8, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.event_bubble(true);
    LIST.set(Some(list));

    let empty = Obj::label(container);
    empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty.width(lv::pct(100));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.style_pad_top(40, 0);
    empty.text(&tr("artistexceptions_empty"));
    EMPTY.set(Some(empty));

    // The naming dialog: the field at the top, the keyboard at the bottom,
    // the same layer the playlist page names a playlist on.
    let layer = Obj::new_obj(screen);
    layer.size(cfg.screen_width, cfg.screen_height);
    layer.align(LV_ALIGN_TOP_LEFT, 0, 0);
    layer.add_style(&STYLE_SCREEN, 0);
    layer.style_bg_opa(OPA_COVER, 0);
    layer.style_border_width(0, 0);
    layer.style_radius(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.hidden(true);
    NAME_LAYER.set(Some(layer));

    let heading = Obj::label(layer);
    heading.text(&tr("artistexceptions_add"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    // Clear of the floating back chevron, which sits on top of this layer.
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);
    corner_button(layer, cfg, &ICON_CLOSE, name_layer_hide);

    let field = Obj::textarea(layer);
    field.ta_one_line(true);
    field.ta_max_length(NAME_MAX_LEN as u32);
    field.ta_placeholder(&tr("name"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 60);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    NAME_FIELD.set(Some(field));

    KEYBOARD.set(Some(keyboard::create(layer, cfg.screen_width, KEYBOARD_H, field, Accept::Text("ok"), accept)));

    screen.on(LV_EVENT_SCREEN_LOAD_START, |_| {
        name_layer_hide();
        let names = library::artist_exceptions();
        NAMES.with(|n| *n = names);
        rebuild();
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| name_layer_hide());
    switcher::attach_back_gesture(Some(screen));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_unique() {
        let names = vec!["AC/DC".to_string()];
        assert_eq!(accepted_name("  Simon & Garfunkel ", &names).as_deref(), Some("Simon & Garfunkel"));
        assert_eq!(accepted_name("   ", &names), None);
        assert_eq!(accepted_name("ac/dc", &names), None);
        assert_eq!(accepted_name(&"x".repeat(200), &[]).map(|s| s.len()), Some(NAME_MAX_LEN));
    }
}
