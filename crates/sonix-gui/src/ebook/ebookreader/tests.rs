use super::logic::*;
use crate::lv::sys::*;

#[test]
fn position_key_is_fnv1a() {
    // The C's basis (a digit short of FNV's, kept: saved positions use it).
    assert_eq!(position_key(""), "pos_14650fb0739d0383");
    assert_ne!(position_key("/a.epub"), position_key("/b.epub"));
    assert_eq!(position_key("/a.epub").len(), 20);
}

#[test]
fn position_parses() {
    assert_eq!(parse_position("3:14:159"), Some((3, 14, 159)));
    assert_eq!(parse_position(""), None);
    assert_eq!(parse_position("1:2"), None);
}

#[test]
fn spaces_widen() {
    assert_eq!(widen_spaces(b"a b", 0, THIN_SPACE), b"a b");
    assert_eq!(widen_spaces(b"a b", 2, NBSP_SPACE), "a \u{a0}\u{a0}b".as_bytes());
}

#[test]
fn utf8_walks() {
    let s = "a\u{e9}\u{65e5}\u{1f600}".as_bytes();
    let mut at = 0;
    let cps: Vec<u32> = std::iter::from_fn(|| (at < s.len()).then(|| utf8_take(s, &mut at))).collect();
    assert_eq!(cps, vec![0x61, 0xE9, 0x65E5, 0x1F600]);
    let mut at = 0;
    assert_eq!(utf8_take(&[0xE3], &mut at), 0xE3); // broken: one byte, forward
    assert_eq!(at, 1);
}

#[test]
fn vertical_tables() {
    assert_eq!(vertical_form(0x300C), 0xFE41);
    assert_eq!(vertical_form('a' as u32), 0);
    assert!(turns_sideways('A' as u32) && turns_sideways(0x30FC) && !turns_sideways(0x3042));
    assert_eq!(corner_shift(0x3002), Some((650, -680)));
    assert!(hangs(0x3002) && opens(0x300C) && !opens(0x300D));
}

#[test]
fn cuts_back_to_a_word() {
    let t: &[u8] = b"hello world again";
    // A cut inside "world" goes back to after the space.
    assert_eq!(break_back(&[t], 0, 9, t.len() as u32), 6);
    // Across spans, from an offset: only the span of the cut is searched.
    let (a, b): (&[u8], &[u8]) = (b"one two ", b"three four");
    assert_eq!(break_back(&[a, b], 4, 11, 18), 10);
    assert_eq!(break_back(&[a, b], 4, 8, 18), 8);
    // CJK breaks after any character, never inside one.
    let j = "\u{65e5}\u{672c}\u{8a9e}".as_bytes();
    assert_eq!(break_back(&[j], 0, 4, 9), 3);
    // Whole or nothing pass through.
    assert_eq!(break_back(&[t], 0, 0, 17), 0);
    assert_eq!(break_back(&[t], 0, 17, 17), 17);
}

#[test]
fn page_bookkeeping() {
    let s = [Pos::new(0, 0), Pos::new(2, 0), Pos::new(2, 40)];
    assert_eq!(starts_before(&s, Pos::new(2, 40), false), 2);
    assert_eq!(starts_before(&s, Pos::new(2, 40), true), 3);
    assert_eq!(book_percent(1000, 500, 100, 3, 10, 50), 55);
    assert_eq!(book_percent(0, 0, 0, 3, 10, 50), 35);
    assert_eq!(pages_before_guess(1000, 100, 7), 70);
    assert_eq!(snippet(b"ab\ncd", 0, 96), "ab cd");
    assert_eq!(snippet("x\u{e9}".as_bytes(), 0, 3), "x");
}

#[test]
fn builds_and_loads() {
    crate::testutil::with_lvgl(|| {
        let cfg = crate::shell::gui::GuiConfig {
            screen_width: crate::testutil::W,
            screen_height: crate::testutil::H,
            padding: 10,
            top_bar_height: 44,
            sd_root_path: String::new(),
        };
        super::init(&cfg);
        let s = super::screen().expect("screen");
        s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        // No book: opening nothing is a no-op, the menu stays shut.
        super::open("");
        super::menu::open();
    });
}
