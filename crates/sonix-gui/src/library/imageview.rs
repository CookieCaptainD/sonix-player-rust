//! A picture from the card, fitted to the screen (imageview.c). Decoded on a
//! thread of its own; a decode for a picture no longer wanted is dropped.

use crate::lv::{font, sys::*, Obj, Ui, UiRef};
use crate::nowplaying::cover::{self, CoverImage, Fit};
use crate::screens::IMAGEVIEW;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{STYLE_SCREEN, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, spinner, switcher};
use sonix_system::core::lang::tr;

static TITLE: Ui<Option<Obj>> = Ui::new(None);
static PICTURE: Ui<Option<Obj>> = Ui::new(None);
static BUSY: Ui<Option<Obj>> = Ui::new(None);
static FAILED: Ui<Option<Obj>> = Ui::new(None); // not a picture this player decodes
static BOX: Ui<(i32, i32)> = Ui::new((0, 0));
/// What the picture draws; the widget points into it.
static SHOWN: UiRef<Option<CoverImage>> = UiRef::new(None);
static GENERATION: Ui<u32> = Ui::new(0);

fn drop_picture() {
    if let Some(p) = PICTURE.get() {
        p.src_raw(std::ptr::null());
    }
    SHOWN.with(|s| *s = None);
}

fn decoded(generation: u32, image: Option<CoverImage>) {
    if generation != GENERATION.get() {
        return;
    }
    BUSY.obj().hidden(true);
    let Some(image) = image else {
        FAILED.obj().hidden(false);
        return;
    };
    drop_picture();
    let dsc = SHOWN.with(|s| {
        let img = s.insert(image);
        img.image().raw().cast()
    });
    let p = PICTURE.obj();
    p.src_raw(dsc);
    p.hidden(false);
}

pub fn open(path: &str) {
    let generation = GENERATION.get().wrapping_add(1);
    GENERATION.set(generation);
    drop_picture();
    PICTURE.obj().hidden(true);
    FAILED.obj().hidden(true);
    BUSY.obj().hidden(false);
    TITLE.obj().text(path.rsplit('/').next().unwrap_or(path));
    if let Some(s) = IMAGEVIEW.get() {
        switcher::switch_screen(s);
    }
    let (w, h) = BOX.get();
    let path = path.to_owned();
    let spawned = std::thread::Builder::new().name("imageview".into()).spawn(move || {
        let image = cover::load_image_file(&path, w, h, Fit::Contain);
        gui::post(move || decoded(generation, image));
    });
    if spawned.is_err() {
        BUSY.obj().hidden(true);
        FAILED.obj().hidden(false);
    }
}

pub fn init(cfg: &GuiConfig) {
    let screen = IMAGEVIEW.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "");
    settingsrow::title_corner_slots(Some(title), cfg, 0);
    TITLE.set(Some(title));

    let top = settingsrow::content_top(cfg);
    let box_w = cfg.screen_width - 2 * cfg.padding;
    BOX.set((box_w, cfg.screen_height - top - 2 * cfg.padding));

    let area = Obj::new_obj(screen);
    area.remove_style_all();
    area.size(cfg.screen_width, cfg.screen_height - top);
    area.align(LV_ALIGN_TOP_LEFT, 0, top);
    area.scrollable(false);
    area.event_bubble(true);

    let picture = Obj::image(area);
    picture.center();
    picture.event_bubble(true);
    picture.hidden(true);
    PICTURE.set(Some(picture));

    let busy = spinner::create(area, &ICON_LOADER_BIG);
    busy.center();
    busy.hidden(true);
    BUSY.set(Some(busy));

    let failed = Obj::label(area);
    failed.text(&tr("files_image_unreadable"));
    failed.long_mode(LV_LABEL_LONG_MODE_WRAP);
    failed.width(box_w);
    failed.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    failed.add_style(&STYLE_TEXT_DIM, 0);
    failed.style_text_font(font::ui22(), 0);
    failed.center();
    failed.hidden(true);
    FAILED.set(Some(failed));

    // Leaving lets the picture go: the better part of a megabyte.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        GENERATION.set(GENERATION.get().wrapping_add(1));
        drop_picture();
    });
    switcher::attach_back_gesture(Some(screen));
}
