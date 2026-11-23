//! A text file from the card (textview.c): UTF-8, UTF-16 with a byte order
//! mark, or Windows-1252, the first MAX_BYTES of it, in labels of about
//! CHUNK_BYTES so a long page scrolls quickly.

use crate::lv::{self, font, sys::*, Obj, Ui};
use crate::screens::TEXTVIEW;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::lang::tr;
use std::io::Read;

pub const MAX_BYTES: usize = 128 * 1024;
/// LVGL walks a label's text from the start on every redraw.
const CHUNK_BYTES: usize = 1500;

static TITLE: Ui<Option<Obj>> = Ui::new(None);
static PAGE: Ui<Option<Obj>> = Ui::new(None);

/// Windows-1252 from 0x80 to 0x9F; 0 where the code page has a hole. From
/// 0xA0 up it is Latin-1, the same numbers as Unicode.
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0, 0x017D, 0, 0,
    0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178,
];

/// The length of the valid UTF-8 sequence at `p`, 0 for none. A sequence cut
/// by the end counts as valid: the file was read to a limit.
fn utf8_len(p: &[u8]) -> usize {
    let b = p[0];
    let need = if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        0
    };
    if need == 0 || (need == 2 && b < 0xC2) {
        return 0;
    }
    for i in 1..need {
        if i >= p.len() {
            return p.len();
        }
        if p[i] & 0xC0 != 0x80 {
            return 0;
        }
    }
    need
}

fn is_utf8(p: &[u8]) -> bool {
    let mut i = 0;
    while i < p.len() {
        let n = utf8_len(&p[i..]);
        if n == 0 {
            return false;
        }
        i += n;
    }
    true
}

/// One code point, line endings made "\n", tabs four spaces, other control
/// characters left out.
fn put_char(out: &mut String, cp: u32, prev: &mut u32) {
    let before = *prev;
    *prev = cp;
    match cp {
        0x0D => out.push('\n'),
        0x0A => {
            if before != 0x0D {
                out.push('\n'); // else the second half of "\r\n"
            }
        }
        0x09 => out.push_str("    "),
        c if c < 0x20 || c == 0x7F || c == 0xFEFF => {}
        c => {
            if let Some(ch) = char::from_u32(c) {
                out.push(ch);
            }
        }
    }
}

/// `raw` as text.
fn decode(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() + raw.len() / 4);
    let mut prev = 0u32;
    let le = raw.starts_with(&[0xFF, 0xFE]);
    let be = raw.starts_with(&[0xFE, 0xFF]);
    if le || be {
        let unit = |i: usize| -> u32 {
            if le {
                raw[i] as u32 | (raw[i + 1] as u32) << 8
            } else {
                (raw[i] as u32) << 8 | raw[i + 1] as u32
            }
        };
        let mut i = 2;
        while i + 1 < raw.len() {
            let mut u = unit(i);
            if (0xD800..0xDC00).contains(&u) && i + 3 < raw.len() {
                let low = unit(i + 2);
                if (0xDC00..0xE000).contains(&low) {
                    u = 0x10000 + ((u - 0xD800) << 10) + (low - 0xDC00);
                    i += 2;
                }
            }
            if !(0xD800..0xE000).contains(&u) {
                put_char(&mut out, u, &mut prev);
            }
            i += 2;
        }
    } else if is_utf8(raw) {
        let mut i = 0;
        while i < raw.len() {
            let n = utf8_len(&raw[i..]);
            if raw[i] < 0x80 {
                put_char(&mut out, raw[i] as u32, &mut prev);
            } else if raw[i..].starts_with(&[0xEF, 0xBB, 0xBF]) {
                prev = 0; // a byte order mark
            } else {
                // A sequence cut by the read limit is dropped rather than
                // passed on half.
                if let Ok(s) = std::str::from_utf8(&raw[i..i + n]) {
                    out.push_str(s);
                }
                prev = 0x80;
            }
            i += n;
        }
    } else {
        for &b in raw {
            let cp = if b < 0x80 {
                b as u32
            } else if b < 0xA0 {
                CP1252_HIGH[(b - 0x80) as usize] as u32
            } else {
                b as u32
            };
            if cp != 0 {
                put_char(&mut out, cp, &mut prev);
            }
        }
    }
    out
}

/// Cuts `text` into pieces of about CHUNK_BYTES: at a line break when there
/// is one, else at a space, else at the start of a character. A piece loses
/// the line break it ends on: the next label starts a line anyway.
fn chunks(text: &str) -> Vec<&str> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut p = 0;
    while p < b.len() {
        let left = b.len() - p;
        let mut cut = left;
        if left > CHUNK_BYTES {
            let back = |ch: u8| {
                let mut i = CHUNK_BYTES;
                while i > CHUNK_BYTES / 2 && b[p + i - 1] != ch {
                    i -= 1;
                }
                (b[p + i - 1] == ch).then_some(i)
            };
            cut = back(b'\n').or_else(|| back(b' ')).unwrap_or_else(|| {
                let mut i = CHUNK_BYTES;
                while i > 0 && !text.is_char_boundary(p + i) {
                    i -= 1;
                }
                i
            });
        }
        let piece = &text[p..p + cut];
        out.push(piece.strip_suffix('\n').unwrap_or(piece));
        p += cut;
    }
    out
}

fn add_label(page: Obj, text: &str, dim: bool) {
    let l = Obj::label(page);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(font::ui22(), 0);
    l.text(text);
}

/// Shows the file; false when it cannot be read.
pub fn open(path: &str) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut raw = Vec::new();
    if f.take(MAX_BYTES as u64 + 1).read_to_end(&mut raw).is_err() {
        return false;
    }
    let more = raw.len() > MAX_BYTES;
    raw.truncate(MAX_BYTES);
    let text = decode(&raw);

    TITLE.obj().text(path.rsplit('/').next().unwrap_or(path));
    let page = PAGE.obj();
    page.clean();
    if text.is_empty() {
        add_label(page, &tr("files_text_empty"), true);
    } else {
        for piece in chunks(&text) {
            add_label(page, piece, false);
        }
    }
    if more {
        add_label(page, &tr("files_text_truncated"), true);
    }
    page.scroll_to_y(0, false);
    if let Some(s) = TEXTVIEW.get() {
        switcher::switch_screen(s);
    }
    true
}

pub fn init(cfg: &GuiConfig) {
    let screen = TEXTVIEW.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "");
    settingsrow::title_corner_slots(Some(title), cfg, 0);
    TITLE.set(Some(title));
    let top = settingsrow::content_top(cfg);

    let page = Obj::new_obj(screen);
    page.size(lv::pct(100), cfg.screen_height - top);
    page.align(LV_ALIGN_TOP_LEFT, 0, top);
    page.style_bg_opa(lv::OPA_TRANSP, 0);
    page.style_border_width(0, 0);
    page.style_radius(0, 0);
    page.style_pad_hor(cfg.padding, 0);
    page.style_pad_top(0, 0);
    page.style_pad_bottom(cfg.padding * 2, 0);
    page.style_pad_row(0, 0);
    page.scroll_dir(LV_DIR_VER);
    page.flex_flow(LV_FLEX_FLOW_COLUMN);
    page.event_bubble(true);
    PAGE.set(Some(page));
    switcher::attach_back_gesture(Some(screen));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes() {
        assert_eq!(decode(b"a\r\nb\rc\td\x01"), "a\nb\nc    d");
        assert_eq!(decode("\u{feff}Grüße".as_bytes()), "Grüße");
        assert_eq!(decode(b"\x80 caf\xe9"), "€ café"); // Windows-1252
        assert_eq!(decode(&[0xFF, 0xFE, b'h', 0, b'i', 0, 0x3D, 0xD8, 0x00, 0xDE]), "hi😀");
        assert_eq!(decode(&[0xFE, 0xFF, 0, b'o', 0, b'k']), "ok");
    }

    #[test]
    fn chunking() {
        let line = "word ".repeat(100) + "\n";
        let text = line.repeat(10);
        let parts = chunks(&text);
        assert!(parts.iter().all(|p| p.len() <= CHUNK_BYTES));
        assert!(parts.iter().all(|p| !p.ends_with('\n')));
        let long = "ä".repeat(2000);
        assert!(chunks(&long).iter().all(|p| p.len() <= CHUNK_BYTES));
    }
}
