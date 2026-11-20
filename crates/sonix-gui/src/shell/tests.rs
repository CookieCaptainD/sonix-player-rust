use super::gui::{self, GuiConfig};
use super::icons::*;
use super::theme;
use crate::lv::{self, font, sys::*, Obj};
use crate::testutil::{with_lvgl, H, W};

fn cfg() -> GuiConfig {
    GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() }
}

#[test]
fn icon_headers_match_the_bitfields() {
    // The words Image::header writes, against bindgen's bitfield accessors.
    let h = &ICON_CHEVRON_LEFT.0.header;
    assert_eq!((h.magic(), h.cf(), h.w(), h.h(), h.stride()), (LV_IMAGE_HEADER_MAGIC, 16, 36, 36, 144));
    assert_eq!(ICON_CHEVRON_LEFT.0.data_size, 36 * 144);
    assert_eq!(ICON_CHEVRON_LEFT.0.data as usize % 4, 0);
    // The first pixel of the C array: 0xff 0xff 0xff 0x00.
    assert_eq!(unsafe { std::slice::from_raw_parts(ICON_CHEVRON_LEFT.0.data, 4) }, &[0xff, 0xff, 0xff, 0]);
}

#[test]
fn core_builds_and_shows_a_notice() {
    with_lvgl(|| {
        gui::init_core(&cfg());
        let scr = Obj::screen();
        unsafe { lv_screen_load(scr.raw()) };
        let l = Obj::label(scr);
        l.style_text_font(font::ui24(), 0);
        l.text("Grüße, 日本語");
        assert_eq!(l.get_text(), "Grüße, 日本語");
        assert!(font::ui24().line_height() > 20);
        let img = Obj::image(scr);
        img.src(&*ICON_CHEVRON_LEFT);
        assert!(gui::obj_alive(l.raw()));

        // Through the bridge, as another thread would.
        std::thread::spawn(|| assert!(gui::post(|| gui::popup_show("Hello")))).join().unwrap();
        gui::post_service();
        lv::tick_inc(10);
        lv::timer_handler();
        gui::modal_show(Some(&ICON_CHEVRON_RIGHT), lv::WHITE, Some("Pairing"), None);
        assert!(gui::modal_visible());
        gui::modal_progress(40);
        gui::modal_hide();
        assert!(!gui::modal_visible());

        l.delete();
        assert!(!gui::obj_alive(l.raw()));
    });
}

#[test]
fn theme_switch_repaints() {
    with_lvgl(|| {
        let before = theme::theme();
        theme::set_accent(1);
        assert_eq!(theme::theme().accent, theme::accent_preset(1));
        theme::set_dynamic_tint(true);
        assert_ne!(theme::theme().surface, before.surface);
        theme::set_dynamic_tint(false);
        theme::set_accent(0);
        assert_eq!(theme::theme(), before);
    });
}

#[test]
fn shell_leaves_work() {
    use super::{clocklabel, confirm, popover, spinner, tabbar::Tabbar, toast};
    use std::cell::Cell;
    thread_local!(static HIT: Cell<u32> = const { Cell::new(0) });
    with_lvgl(|| {
        let c = cfg();
        confirm::init(&c);
        popover::init();
        toast::init(&c);
        let scr = Obj::screen();
        unsafe { lv_screen_load(scr.raw()) };

        toast::success("saved");
        toast::busy("working");
        assert!(toast::busy_showing());
        toast::busy_end();
        assert!(!toast::busy_showing());

        confirm::show(Some("delete?"), None, Some("delete"), Some(Box::new(|| HIT.with(|h| h.set(h.get() + 1)))));
        confirm::notice("done", Some("all of it"));

        let anchor = Obj::button(scr);
        popover::show(anchor, &[popover::Item::new("one", || HIT.with(|h| h.set(h.get() + 10))).checked(true)]);

        let mut tb = Tabbar::default();
        tb.create(scr);
        tb.add("Albums", None);
        tb.add("Artists", None);
        tb.set_active(1);
        tb.set_text(0, "Albums (12)");
        tb.set_enabled(1, false);
        assert_eq!(tb.labels[0].get_text(), "Albums (12)");

        let s = spinner::create(scr, &ICON_LOADER_BIG);
        let cl = clocklabel::create(scr, font::ui24(), 24, font::ui14(), 14);
        clocklabel::refresh(Some(cl));
        assert!(!cl.get_text().is_empty());
        s.delete();
    });
}