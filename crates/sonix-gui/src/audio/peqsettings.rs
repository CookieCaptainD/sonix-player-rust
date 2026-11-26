//! The page behind the PEQ gear (peqsettings.c): save the parametric chain
//! under a name and load it back. Same shape as the MSEB and graphic equalizer
//! settings pages; only the contents of a preset differ -- here an Equalizer
//! APO file in the card's PEQ folder, which is also where AutoEq's
//! ParametricEQ.txt files go.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::audio::eq::peq;
use sonix_system::core::lang::{tr, trf};

const PRESET_NAME_MAX: u32 = 100;

static SETTINGS_SCREEN: Ui<Option<Obj>> = Ui::new(None);

// The preset list, built fresh each time it is opened.
static LIST_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static LIST_CONTAINER: Ui<Option<Obj>> = Ui::new(None);
static LIST_EMPTY: Ui<Option<Obj>> = Ui::new(None);

// The name dialog behind "save preset".
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

static RELOAD_CB: Ui<Option<fn()>> = Ui::new(None);

/// The preset the ellipsis menu is about.
static MENU_NAME: UiRef<String> = UiRef::new(String::new());

/// What the PEQ page redraws after a preset is loaded.
pub fn set_reload_cb(cb: fn()) {
    RELOAD_CB.set(Some(cb));
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SETTINGS_SCREEN.get()
}

// ---------------------------------------------------------------------------
// The preset list
// ---------------------------------------------------------------------------

fn preset_clicked(name: &str) {
    if switcher::back_drag_active() {
        return;
    }
    match peq::preset_load(name) {
        Some(ignored) => {
            if let Some(cb) = RELOAD_CB.get() {
                cb();
            }
            if ignored > 0 {
                // Said plainly rather than left for the ear to find: the curve
                // that plays is not the whole of the one in the file.
                gui::notify_popup(&trf("peq_preset_loaded_partly", &[&ignored]));
            } else {
                toast::success("preset_loaded");
            }
            switcher::back();
        }
        None => gui::notify_popup("cannot_load_the_preset"),
    }
}

fn do_delete_preset() {
    let name = MENU_NAME.with(std::mem::take);
    if !name.is_empty() && peq::preset_delete(&name) {
        rebuild_preset_list();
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

fn preset_menu(anchor: Obj, name: &str) {
    MENU_NAME.with(|n| *n = name.to_owned());
    popover::show(anchor, &[Item::new("delete", menu_delete_action)]);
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
    row.on(LV_EVENT_CLICKED, move |_| preset_clicked(&owned));

    let icon = Obj::image(row);
    icon.src(&*ICON_EQUALIZER);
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
        preset_menu(e.current_target(), &owned);
    });

    let dots = Obj::image(menu_btn);
    dots.src(&*ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();
}

fn rebuild_preset_list() {
    let (Some(list), Some(empty)) = (LIST_CONTAINER.get(), LIST_EMPTY.get()) else { return };
    list.clean();
    let names = peq::preset_names();
    for n in &names {
        add_preset_row(list, n);
    }
    empty.hidden(!names.is_empty());
}

fn open_preset_list() {
    rebuild_preset_list();
    if let Some(s) = LIST_SCREEN.get() {
        switcher::switch_screen(s);
    }
}

// ---------------------------------------------------------------------------
// The name dialog behind "save preset"
// ---------------------------------------------------------------------------

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
}

/// The typed name without trailing blanks, or None if nothing is left.
fn clean_name(typed: &str) -> Option<String> {
    let n = typed.trim_end_matches(' ');
    (!n.is_empty()).then(|| n.to_owned())
}

fn name_accept() {
    let typed = NAME_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    let Some(name) = clean_name(&typed) else {
        gui::notify_popup("name_required");
        return;
    };
    if !peq::preset_save(&name) {
        gui::notify_popup("cannot_save_the_preset");
        return;
    }
    name_layer_hide();
    toast::success("preset_saved");
}

fn open_name_dialog() {
    let (Some(layer), Some(field)) = (NAME_LAYER.get(), NAME_FIELD.get()) else { return };
    field.ta_text("");
    if let Some(kb) = NAME_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    // Nothing ever taps this field -- the keys type straight into it -- so the
    // caret is told it has the focus, or it would sit there without blinking.
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    layer.hidden(false);
    layer.move_foreground();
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
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);

    let cancel = Obj::button(layer);
    cancel.size(56, 56);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.style_pad_all(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| name_layer_hide());
    let cancel_icon = Obj::image(cancel);
    cancel_icon.src(&*ICON_CLOSE);
    cancel_icon.add_style(&STYLE_ICON, 0);
    cancel_icon.center();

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

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

fn build_list_page(cfg: &GuiConfig) {
    let scr = Obj::screen();
    LIST_SCREEN.set(Some(scr));
    LIST_CONTAINER.set(Some(settingsrow::page(scr, cfg, "load_preset")));

    let empty = Obj::label(scr);
    empty.text(&tr("peq_presets_empty_note"));
    empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty.width(cfg.screen_width - 4 * cfg.padding);
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, settingsrow::content_top(cfg) + 100);
    empty.hidden(true);
    LIST_EMPTY.set(Some(empty));

    switcher::attach_back_gesture(Some(scr));
}

pub fn init(cfg: &GuiConfig) {
    let scr = Obj::screen();
    SETTINGS_SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "peq_settings");

    // No factory presets here: the graphic equalizer's canned curves are ten
    // gains, which mean nothing for a parametric chain where a band also has a
    // frequency, a Q and a shape. A parametric preset is a curve someone built,
    // or the one AutoEq built for a pair of headphones.
    settingsrow::action(container, "save_preset", |_| open_name_dialog());
    settingsrow::add(container, "load_preset", false, |_| open_preset_list());

    build_list_page(cfg);
    build_name_dialog(scr, cfg);

    switcher::attach_back_gesture(Some(scr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_lose_trailing_blanks_only() {
        assert_eq!(clean_name("HD 600  ").as_deref(), Some("HD 600"));
        assert_eq!(clean_name("  x").as_deref(), Some("  x"));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(""), None);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            popover::init();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            rebuild_preset_list();
            open_name_dialog();
            name_layer_hide();
        });
    }
}
