//! The graphic EQ's presets page (eqsettings.c): save the current curve under
//! a name, load or delete the saved ones, or apply one of the ready-made
//! curves. Reached from the EQ page's corner.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{ICON_CLOSE, ICON_ELLIPSIS_VERTICAL, ICON_EQUALIZER};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::audio::eq;
use sonix_system::core::lang::{tr, trf};

const PRESET_NAME_MAX: u32 = 100;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
/// The page's rows, built afresh each time it opens.
static LIST: Ui<Option<Obj>> = Ui::new(None);
/// The name dialog behind "Save preset".
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static RELOAD_CB: Ui<Option<fn()>> = Ui::new(None);
/// The preset the ellipsis menu is about.
static MENU_NAME: UiRef<String> = UiRef::new(String::new());

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

/// What the EQ page does to repaint itself after a preset changed the curve.
pub fn set_reload_cb(cb: fn()) {
    RELOAD_CB.set(Some(cb));
}

fn reload() {
    if let Some(cb) = RELOAD_CB.get() {
        cb();
    }
}

fn applied(toast_key: &str) {
    reload();
    toast::success(toast_key);
    switcher::back();
}

fn do_delete_preset() {
    let name = MENU_NAME.with(std::mem::take);
    if !name.is_empty() && eq::preset_delete(&name) {
        rebuild();
    }
}

fn menu_delete_action() {
    let name = MENU_NAME.with(|n| n.clone());
    if name.is_empty() {
        return;
    }
    let message = trf("remove_from_card_confirm_note", &[&name]);
    confirm::show(Some("delete_the_preset"), Some(&message), Some("delete"), Some(Box::new(do_delete_preset)));
}

fn add_preset_row(list: Obj, name: &str) {
    let row = Obj::button(list);
    row.size(lv::pct(100), 84);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_column(14, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    let owned = name.to_owned();
    row.on(LV_EVENT_CLICKED, move |_| {
        if switcher::back_drag_active() {
            return;
        }
        if eq::preset_load(&owned) {
            applied("preset_loaded");
        } else {
            gui::notify_popup("cannot_load_the_preset");
        }
    });

    let icon = Obj::image(row);
    icon.src(&ICON_EQUALIZER);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);

    let label = Obj::label(row);
    label.text(name);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    // Two lines at most, the second ending in an ellipsis.
    label.style_max_height(2 * font::ui24().line_height() + label.get_text_line_space(LV_PART_MAIN), 0);

    let menu_btn = Obj::button(row);
    menu_btn.size(44, 44);
    menu_btn.style_bg_opa(OPA_TRANSP, 0);
    menu_btn.style_border_width(0, 0);
    menu_btn.style_shadow_width(0, 0);
    menu_btn.style_pad_all(0, 0);
    let owned = name.to_owned();
    menu_btn.on(LV_EVENT_CLICKED, move |e| {
        e.stop_bubbling();
        MENU_NAME.with(|n| *n = owned.clone());
        popover::show(e.current_target(), &[Item::new("delete", menu_delete_action)]);
    });

    let dots = Obj::image(menu_btn);
    dots.src(&ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();
}

/// Saving first, then the user's own, then the ready-made curves: read again
/// every time the page opens, since a preset saved or deleted changes them.
fn rebuild() {
    let Some(list) = LIST.get() else { return };
    list.clean();

    settingsrow::action(list, "save_preset", |_| open_name_dialog());

    settingsrow::heading(list, "eq_saved_presets");
    let names = eq::preset_names();
    for n in &names {
        add_preset_row(list, n);
    }
    if names.is_empty() {
        let empty = Obj::label(list);
        empty.text(&tr("no_saved_presets"));
        empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
        empty.width(lv::pct(100));
        empty.add_style(&STYLE_TEXT_DIM, 0);
        empty.style_text_font(font::ui22(), 0);
    }

    settingsrow::heading(list, "eq_default_presets");
    for (i, p) in eq::DEFAULT_PRESETS.iter().enumerate() {
        settingsrow::action(list, p.name, move |_| {
            if switcher::back_drag_active() {
                return;
            }
            eq::apply_preset(&eq::DEFAULT_PRESETS[i]);
            applied("eq_preset_applied");
        });
    }
}

/// Opens the page, its list read afresh.
pub fn open() {
    rebuild();
    if let Some(s) = SCREEN.get() {
        switcher::switch_screen(s);
    }
}

// ---------------------------------------------------------------------------
// The name dialog behind "Save preset".
// ---------------------------------------------------------------------------

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
    if let Some(s) = SCREEN.get() {
        switcher::back_btn_hide_on_screen(s, false);
    }
}

/// Trailing spaces dropped; the field caps the length.
fn clean_name(typed: &str) -> &str {
    typed.trim_end_matches(' ')
}

fn name_accept() {
    let typed = NAME_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    let name = clean_name(&typed);
    if name.is_empty() {
        gui::notify_popup("name_required");
        return;
    }
    if !eq::preset_save(name) {
        gui::notify_popup("cannot_save_the_preset");
        return;
    }
    name_layer_hide();
    rebuild();
    reload();
    toast::success("preset_saved");
}

fn open_name_dialog() {
    let (Some(layer), Some(field), Some(s)) = (NAME_LAYER.get(), NAME_FIELD.get(), SCREEN.get()) else { return };
    field.ta_text("");
    if let Some(kb) = NAME_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    // Nothing ever taps this field (the keys type straight into it), so focus
    // is forced on it; otherwise the caret sits there without blinking.
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    // The layer has its own close in the corner: the chevron would leave the
    // page with the keyboard still up, so it goes while the layer is up.
    layer.hidden(false);
    layer.move_foreground();
    switcher::back_btn_hide_on_screen(s, true);
}

fn build_name_dialog(scr: Obj, cfg: &GuiConfig) {
    let layer = Obj::new_obj(scr);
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
    heading.text(&tr("preset_name"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 10);

    let cancel = Obj::button(layer);
    cancel.size(56, 56);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.style_pad_all(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| name_layer_hide());
    let icon = Obj::image(cancel);
    icon.src(&ICON_CLOSE);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();

    let field = Obj::textarea(layer);
    field.ta_one_line(true);
    field.ta_max_length(PRESET_NAME_MAX);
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
    NAME_KEYBOARD.set(Some(keyboard::create(layer, cfg.screen_width, 316, field, Accept::Text("ok"), name_accept)));
}

pub fn init(cfg: &GuiConfig) {
    let scr = Obj::screen();
    SCREEN.set(Some(scr));
    LIST.set(Some(settingsrow::page(scr, cfg, "eq_presets")));
    build_name_dialog(scr, cfg);
    switcher::attach_back_gesture(Some(scr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_lose_trailing_spaces() {
        assert_eq!(clean_name("Rock  "), "Rock");
        assert_eq!(clean_name("   "), "");
        assert_eq!(clean_name(" a b"), " a b");
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            crate::screens::create_all();
            confirm::init(&cfg);
            popover::init();
            init(&cfg);
            rebuild();
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        });
    }
}
