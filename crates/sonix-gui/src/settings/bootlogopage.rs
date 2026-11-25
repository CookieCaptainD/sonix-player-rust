//! Settings > Appearance > Boot logo (bootlogopage.c): the theme's own logo,
//! or one of the pictures in the Bootlogo folder of the microSD, fitted to the
//! screen. What is stored where is the system's bootlogo module; this page is
//! only the way to choose.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_COVER};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::ICON_CHECK;
use crate::shell::theme::{STYLE_SCREEN, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::core::thread;
use sonix_system::core::utils::has_extension;
use sonix_system::device::bootlogo;

/// The folder on the microSD the pictures are listed from.
const FOLDER_NAME: &str = "Bootlogo";
/// Rows built once at startup and reused; pictures past this many are not
/// listed.
const MAX_PICTURES: usize = 48;
const NAME_MAX_LEN: usize = 256;
/// The same green the language page marks its choice with.
const CHECK_GREEN: lv_color_t = lv::rgb(46, 194, 126);

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static LOGO_SIZE: Ui<(i32, i32)> = Ui::new((0, 0));
static CARD_ROOT: UiRef<String> = UiRef::new(String::new());
static DEFAULT_CHECK: Ui<Option<Obj>> = Ui::new(None);
static ROWS: UiRef<Vec<(Obj, Obj)>> = UiRef::new(Vec::new());
static NAMES: UiRef<Vec<String>> = UiRef::new(Vec::new());
static EMPTY_LABEL: Ui<Option<Obj>> = Ui::new(None);
/// True while a picture is being turned into the logo; other picks wait.
static BUSY: Ui<bool> = Ui::new(false);

fn is_picture(name: &str) -> bool {
    !name.starts_with('.') && (has_extension(name, ".jpg") || has_extension(name, ".jpeg") || has_extension(name, ".png"))
}

fn folder_path() -> Option<String> {
    let root = CARD_ROOT.with(|r| r.clone());
    (!root.is_empty()).then(|| format!("{root}/{FOLDER_NAME}"))
}

/// The pictures in `dir`, case-insensitively sorted, at most MAX_PICTURES.
fn list_pictures(dir: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| is_picture(n) && n.len() < NAME_MAX_LEN)
        .take(MAX_PICTURES)
        .collect();
    names.sort_by_key(|n| n.to_ascii_lowercase());
    names
}

fn paint_checks() {
    let custom = bootlogo::has_custom();
    let chosen = config::main().get_or("ui", "bootlogo_file", "").to_owned();
    if let Some(d) = DEFAULT_CHECK.get() {
        d.hidden(custom);
    }
    let names = NAMES.with(|n| n.clone());
    let rows = ROWS.with(|r| r.clone());
    for (i, name) in names.iter().enumerate() {
        if let Some(&(_, check)) = rows.get(i) {
            check.hidden(!custom || *name != chosen);
        }
    }
}

fn refresh() {
    let names = folder_path().map(|d| list_pictures(&d)).unwrap_or_default();
    let rows = ROWS.with(|r| r.clone());
    for (i, &(row, _)) in rows.iter().enumerate() {
        if let Some(n) = names.get(i) {
            if let Some(l) = settingsrow::name_label(Some(row)) {
                l.text(n);
            }
        }
        row.hidden(i >= names.len());
    }
    if let Some(e) = EMPTY_LABEL.get() {
        e.hidden(!names.is_empty());
    }
    NAMES.with(|n| *n = names);
    paint_checks();
}

fn job_done(ok: bool, name: String) {
    BUSY.set(false);
    toast::busy_end();
    if ok {
        let mut c = config::main();
        c.set("ui", "bootlogo_file", &name);
        c.save();
        drop(c);
        toast::success("bootlogo_changed");
    } else {
        toast::error("bootlogo_failed");
    }
    paint_checks();
}

fn pick(index: usize) {
    if BUSY.get() || switcher::back_drag_active() {
        return;
    }
    let Some(name) = NAMES.with(|n| n.get(index).cloned()) else { return };
    let Some(dir) = folder_path() else {
        toast::error("bootlogo_failed");
        return;
    };
    let path = format!("{dir}/{name}");
    let (w, h) = LOGO_SIZE.get();
    let spawned = std::thread::Builder::new().name("boot logo".into()).spawn(move || {
        thread::be_low_priority(Some("boot logo"));
        let ok = bootlogo::make_custom(&path, w, h);
        // The page stays busy until the answer arrives, so it has to arrive.
        loop {
            let n = name.clone();
            if gui::post(move || job_done(ok, n)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    if spawned.is_err() {
        toast::error("bootlogo_failed");
        return;
    }
    BUSY.set(true);
    toast::busy("bootlogo_working");
}

fn default_picked() {
    if BUSY.get() || switcher::back_drag_active() || !bootlogo::has_custom() {
        return;
    }
    bootlogo::clear_custom();
    let mut c = config::main();
    c.set("ui", "bootlogo_file", "");
    c.save();
    drop(c);
    paint_checks();
}

fn add_check(row: Obj) -> Obj {
    let m = Obj::image(row);
    m.src(&*ICON_CHECK);
    m.style_image_recolor(CHECK_GREEN, 0);
    m.style_image_recolor_opa(OPA_COVER, 0);
    m.align(LV_ALIGN_RIGHT_MID, 0, 0);
    m.hidden(true);
    m
}

fn add_note(parent: Obj, tag: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(tag));
    n
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    LOGO_SIZE.set((cfg.screen_width, cfg.screen_height));
    CARD_ROOT.with(|r| *r = cfg.sd_root_path.clone());

    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "bootlogo");

    let default_row = settingsrow::action(container, "bootlogo_default", |_| default_picked());
    DEFAULT_CHECK.set(Some(add_check(default_row)));
    add_note(container, "bootlogo_note");

    let rows: Vec<(Obj, Obj)> = (0..MAX_PICTURES)
        .map(|i| {
            let row = settingsrow::action(container, "", move |_| pick(i));
            let check = add_check(row);
            settingsrow::name_lines(Some(row), 1);
            row.hidden(true);
            (row, check)
        })
        .collect();
    ROWS.with(|r| *r = rows);
    EMPTY_LABEL.set(Some(add_note(container, "bootlogo_empty")));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh());
    switcher::attach_back_gesture(Some(screen));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_only() {
        assert!(is_picture("a.JPG"));
        assert!(is_picture("b.png"));
        assert!(!is_picture(".hidden.jpg"));
        assert!(!is_picture("c.gif"));
    }
}
