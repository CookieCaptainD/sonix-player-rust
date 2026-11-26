//! The MSEB options page (msebsettings.c), behind the gear on the MSEB page:
//! save and load presets, and the travel of the sliders (+-20, +-40, +-100).

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{ICON_CLOSE, ICON_ELLIPSIS_VERTICAL, ICON_EQUALIZER};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::audio::eq::mseb;
use sonix_system::core::lang::{tr, trf};

const PRESET_NAME_MAX: u32 = 100;
const RANGE_VALUES: [i32; 3] = [20, 40, 100];

static SETTINGS_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static RANGE_BUTTONS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
/// The preset list, built fresh each time it is opened.
static LIST_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static LIST_CONTAINER: Ui<Option<Obj>> = Ui::new(None);
static LIST_EMPTY: Ui<Option<Obj>> = Ui::new(None);
/// The name dialog behind "Save preset".
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static RELOAD_CB: Ui<Option<fn()>> = Ui::new(None);
/// The preset the ellipsis menu is about.
static MENU_NAME: UiRef<String> = UiRef::new(String::new());

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SETTINGS_SCREEN.get()
}

/// What the MSEB page does to repaint its sliders after a preset or a range.
pub fn set_reload_cb(cb: fn()) {
    RELOAD_CB.set(Some(cb));
}

fn reload() {
    if let Some(cb) = RELOAD_CB.get() {
        cb();
    }
}

// ---------------------------------------------------------------------------
// The range pills.
// ---------------------------------------------------------------------------

fn refresh_range_buttons() {
    let active = mseb::range();
    let t = theme::theme();
    for (i, b) in RANGE_BUTTONS.get().into_iter().enumerate() {
        let Some(b) = b else { continue };
        let on = RANGE_VALUES[i] == active;
        b.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
        if let Some(l) = b.child(0) {
            l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
        }
    }
}

fn make_range_pill(parent: Obj, text: &str, range: i32) -> Obj {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, 64);
    // Tight, because "-100 +100" is a wide label and all three have to fit the
    // card without the last one running off its right edge.
    btn.style_pad_hor(10, 0);
    btn.style_radius(RADIUS_CIRCLE, 0); // the Adwaita pill, like the clock position
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| {
        mseb::set_range(range);
        refresh_range_buttons();
        reload(); // the sliders' ends just moved
    });
    let label = Obj::label(btn);
    label.text(text);
    label.style_text_font(font::ui22(), 0);
    label.center();
    btn
}

// ---------------------------------------------------------------------------
// The preset list.
// ---------------------------------------------------------------------------

fn do_delete_preset() {
    let name = MENU_NAME.with(std::mem::take);
    if !name.is_empty() && mseb::preset_delete(&name) {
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
        if mseb::preset_load(&owned) {
            refresh_range_buttons();
            reload();
            toast::success("preset_loaded");
            switcher::back();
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

fn rebuild_preset_list() {
    let Some(list) = LIST_CONTAINER.get() else { return };
    list.clean();
    let names = mseb::preset_names();
    for n in &names {
        add_preset_row(list, n);
    }
    if let Some(e) = LIST_EMPTY.get() {
        e.hidden(!names.is_empty());
    }
}

// ---------------------------------------------------------------------------
// The name dialog behind "Save preset".
// ---------------------------------------------------------------------------

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
}

fn name_accept() {
    let typed = NAME_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    let name = typed.trim_end_matches(' ');
    if name.is_empty() {
        gui::notify_popup("name_required");
        return;
    }
    if !mseb::preset_save(name) {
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
    // Nothing ever taps this field (the keys type straight into it), so focus
    // is forced on it; otherwise the caret sits there without blinking.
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

// ---------------------------------------------------------------------------
// Construction.
// ---------------------------------------------------------------------------

fn build_list_page(cfg: &GuiConfig) {
    let s = Obj::screen();
    LIST_SCREEN.set(Some(s));
    LIST_CONTAINER.set(Some(settingsrow::page(s, cfg, "load_preset")));

    let empty = Obj::label(s);
    empty.text(&tr("no_saved_presets"));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, settingsrow::content_top(cfg) + 100);
    empty.hidden(true);
    LIST_EMPTY.set(Some(empty));

    switcher::attach_back_gesture(Some(s));
}

pub fn init(cfg: &GuiConfig) {
    let scr = Obj::screen();
    SETTINGS_SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "mseb_settings");

    settingsrow::action(container, "save_preset", |_| open_name_dialog());
    settingsrow::add(container, "load_preset", false, |_| {
        rebuild_preset_list();
        if let Some(s) = LIST_SCREEN.get() {
            switcher::switch_screen(s);
        }
    });

    // The slider travel, as pills: the same shape the clock position uses.
    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(16, 0);
    card.style_pad_row(12, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let title = Obj::label(card);
    title.text(&tr("mseb_change_range"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);

    let pills = Obj::new_obj(card);
    pills.width(lv::pct(100));
    pills.height(SIZE_CONTENT);
    pills.style_bg_opa(OPA_TRANSP, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_column(8, 0);
    pills.scrollable(false);
    pills.flex_flow(LV_FLEX_FLOW_ROW);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    RANGE_BUTTONS.set([
        Some(make_range_pill(pills, "-20 +20", 20)),
        Some(make_range_pill(pills, "-40 +40", 40)),
        Some(make_range_pill(pills, "-100 +100", 100)),
    ]);
    refresh_range_buttons();

    build_list_page(cfg);
    build_name_dialog(scr, cfg);

    switcher::attach_back_gesture(Some(scr));
    theme::register_refresh(refresh_range_buttons);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            crate::screens::create_all();
            confirm::init(&cfg);
            popover::init();
            init(&cfg);
            rebuild_preset_list();
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert!(RANGE_VALUES.contains(&20));
        });
    }
}
