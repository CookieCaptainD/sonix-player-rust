//! Settings > Language (language.c): which of the language files is in use.
//!
//! Two ways in, the same way the clock has two: the settings page, and a panel
//! that comes up by itself the first time the player runs. The language goes
//! first there, before the date and time -- a clock cannot be set in a
//! language the user cannot read.

use crate::fonts;
use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER, RADIUS_CIRCLE};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_CHECK;
use crate::shell::{keyboard, settingsrow};
use crate::shell::theme::{self, STYLE_SCREEN, STYLE_TEXT};
use sonix_system::core::config;
use sonix_system::core::lang::{self, tr};
use sonix_system::device::power;

/// However many files the folder holds, up to the 16 the C lang_list() read.
const MAX_LANGUAGES: usize = 16;
/// The same green the settings rows use to mark a page whose feature is on.
const CHECK_GREEN: lv_color_t = lv::rgb(46, 194, 126);

/// One entry, drawn twice: once in the settings page and once in the
/// first-boot panel. Both lists exist from startup, so both have to be
/// repainted when the choice changes.
#[derive(Clone)]
struct Entry {
    /// The file name, which is what lang::set wants.
    name: String,
    /// The same, made readable (lang's display_name).
    label: String,
    page_check: Option<Obj>,
    panel_check: Option<Obj>,
}

static ENTRIES: UiRef<Vec<Entry>> = UiRef::new(Vec::new());
static PANEL: Ui<Option<Obj>> = Ui::new(None);
static PANEL_TITLE: Ui<Option<Obj>> = Ui::new(None);
static PAGE_TITLE: Ui<Option<Obj>> = Ui::new(None);
/// The language row on the settings page.
static MENU_LABEL: Ui<Option<Obj>> = Ui::new(None);

/// The word for "language" in the language now in use, followed by the
/// English one. Somebody who has just set the player to a language they cannot
/// read has to be able to find the way back, and "Language" is the word they
/// look for. In English the two would be the same word twice.
fn language_label(own: &str) -> String {
    if own == "Language" {
        own.to_owned()
    } else {
        format!("{own}/Language")
    }
}

/// The three places that name is shown. Not left to the general re-labelling
/// pass, which only recognises whole strings present in the language file:
/// this label is two of them joined together.
fn refresh_titles() {
    let text = language_label(&tr("language"));
    for l in [MENU_LABEL.get(), PAGE_TITLE.get(), PANEL_TITLE.get()].into_iter().flatten() {
        l.text(&text);
    }
}

/// Hands over the Settings row that opens this page, so its name can be kept
/// as "Lingua/Language". Without it the row keeps the name it was built with.
pub fn bind_menu_row(row: Option<Obj>) {
    let Some(row) = row else { return };
    // The row's name is the first label in it.
    if let Some(l) = row.children().find(|c| c.is_label()) {
        MENU_LABEL.set(Some(l));
    }
    refresh_titles();
}

fn paint_checks() {
    let current = lang::current();
    let entries = ENTRIES.with(|e| e.clone());
    for e in entries {
        let on = e.name == current;
        for m in [e.page_check, e.panel_check].into_iter().flatten() {
            m.hidden(!on);
        }
    }
}

/// The keyboard's layout lists follow the language; the keyboard reads them
/// for the language in force, so telling it to refresh is all it takes.
fn keyboard_language_changed() {
    keyboard::refresh_layout();
}

fn pick(index: usize) {
    let Some(name) = ENTRIES.with(|e| e.get(index).map(|e| e.name.clone())) else { return };
    // lang::set re-labels every page that is already built, so the change
    // shows immediately -- including on this page, whose own heading is a
    // label like any other.
    fonts::set_language(&name);
    if !lang::set(&name) {
        fonts::set_language(&lang::current());
    } else {
        keyboard_language_changed();
    }
    paint_checks();
    refresh_titles();
}

/// A row that marks itself instead of leading somewhere: no chevron (it would
/// promise a page that does not exist), and the tick where the chevron would
/// have been, so a chosen language and another sit on the same grid.
fn make_row(parent: Obj, label: &str, index: usize) -> Obj {
    let row = settingsrow::action(parent, label, move |_| pick(index));
    let mark = Obj::image(row);
    mark.src(&*ICON_CHECK);
    mark.style_image_recolor(CHECK_GREEN, 0);
    mark.style_image_recolor_opa(OPA_COVER, 0);
    mark.align(LV_ALIGN_RIGHT_MID, 0, 0);
    mark.hidden(true);
    mark
}

// ---------------------------------------------------------------------------
// the first-boot panel
// ---------------------------------------------------------------------------

/// The hand-over to the clock, by way of the Wi-Fi so the network can tell it
/// the time.
fn after_first_boot() {
    if crate::settings::timeset::needed() {
        // TEMPORARY until shell/setupwifi.c is ported: straight to the clock,
        // which is where the Wi-Fi setup hands over in the C.
        crate::settings::timeset::show_first_boot();
    }
}

fn confirm() {
    // Whatever is on the list now is already applied -- picking a row applies
    // it there and then -- so this only has to write down that the question
    // has been answered, and get out of the way.
    let current = lang::current();
    {
        let mut c = config::main();
        c.set("ui", "language", &current);
        c.save();
    }
    if let Some(p) = PANEL.get() {
        p.hidden(true);
    }
    power::hold_screen_on(false);
    power::notify_activity();
    // And on to the clock, which is the other thing a player that has never
    // run cannot work out for itself.
    after_first_boot();
}

fn build_panel(cfg: &GuiConfig) {
    let panel = Obj::new_obj(lv::layer_top());
    panel.size(cfg.screen_width, cfg.screen_height);
    panel.align(LV_ALIGN_TOP_LEFT, 0, 0);
    panel.add_style(&STYLE_SCREEN, 0);
    panel.style_border_width(0, 0);
    panel.style_radius(0, 0);
    panel.style_pad_all(cfg.padding, 0);
    panel.scrollable(false);
    panel.hidden(true);
    panel.flex_flow(LV_FLEX_FLOW_COLUMN);
    // Down from the top rather than centred: with five languages the column is
    // tall enough that centring would slide it up over the heading.
    panel.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);
    panel.style_pad_gap(18, 0);
    // Where the status bar would be, if this panel did not cover it.
    panel.style_pad_top(cfg.top_bar_height + 10, 0);

    // The heading is the first item in the column rather than pinned out of
    // it: a pinned label would slide down with the very padding meant to
    // clear the status bar and end up behind the list.
    let title = Obj::label(panel);
    title.text("Lingua/Language"); // replaced by refresh_titles()
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui32(), 0);
    PANEL_TITLE.set(Some(title));

    // The list takes whatever is left between the heading and the button, and
    // scrolls inside it: there is no fixed number of languages.
    let list = Obj::new_obj(panel);
    list.width(lv::pct(100));
    list.flex_grow(1);
    list.style_bg_opa(0, 0);
    list.style_border_width(0, 0);
    list.style_pad_all(0, 0);
    list.style_pad_row(8, 0);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let labels: Vec<String> = ENTRIES.with(|e| e.iter().map(|x| x.label.clone()).collect());
    for (i, label) in labels.iter().enumerate() {
        let m = make_row(list, label, i);
        ENTRIES.with(|e| e[i].panel_check = Some(m));
    }

    let ok = Obj::button(panel);
    ok.size(228, 64);
    ok.style_radius(RADIUS_CIRCLE, 0);
    ok.style_bg_color(theme::theme().accent, 0);
    ok.style_shadow_width(0, 0);
    ok.style_border_width(0, 0);
    ok.on(LV_EVENT_CLICKED, |_| confirm());
    let l = Obj::label(ok);
    l.text(&tr("confirm"));
    l.style_text_font(font::ui24(), 0);
    l.style_text_color(lv::WHITE, 0);
    l.center();

    PANEL.set(Some(panel));
}

/// True when nobody has ever chosen: the panel should come up on its own.
/// Not "is the language Italian": Italian is also what someone chooses; the
/// absence of the line in the settings is what counts.
pub fn needed() -> bool {
    config::main().get("ui", "language").is_none()
}

/// Brings that panel up.
pub fn show_first_boot() {
    let Some(p) = PANEL.get() else { return };
    paint_checks();
    p.hidden(false);
    p.move_foreground();
    // Blanking a panel on the top layer also kills the touchscreen.
    power::hold_screen_on(true);
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::LANGUAGE.get()
}

pub fn init(cfg: &GuiConfig) {
    // The list comes from the folder, not from a table in here: dropping
    // another file next to the shipped ones is all it takes to add a language.
    // The files the stock firmware ships are named like `Fran#U00e7ais.ini`:
    // the name stays as it is, what the page shows does not.
    let entries: Vec<Entry> = lang::with(|l| {
        l.map(|l| {
            l.list()
                .into_iter()
                .take(MAX_LANGUAGES)
                .map(|name| Entry { label: l.display_name(&name), name, page_check: None, panel_check: None })
                .collect()
        })
        .unwrap_or_default()
    });
    ENTRIES.with(|e| *e = entries);

    let screen = screens::LANGUAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::LANGUAGE.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "language");
    PAGE_TITLE.set(settingsrow::page_title(screen));
    let labels: Vec<String> = ENTRIES.with(|e| e.iter().map(|x| x.label.clone()).collect());
    for (i, label) in labels.iter().enumerate() {
        let m = make_row(container, label, i);
        ENTRIES.with(|e| e[i].page_check = Some(m));
    }

    build_panel(cfg);
    paint_checks();
    refresh_titles();
    theme::register_refresh(paint_checks);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_keeps_the_english_word() {
        assert_eq!(language_label("Language"), "Language");
        assert_eq!(language_label("Lingua"), "Lingua/Language");
    }
}
