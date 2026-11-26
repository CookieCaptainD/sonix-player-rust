//! The four faces a book is set in, loaded from the card and only while reading.
//!
//! Bookerly, in the four real styles rather than one face slanted and
//! emboldened by the renderer. The firmware ships them in
//! `usr/resource/sonix/fonts/ebook`; a set in `.local/fonts/` on the card is
//! used when that folder has none.
//!
//! Nothing is loaded until the reader opens, the regular face is loaded then,
//! and the other three only when a book actually uses them -- a novel with no
//! bold never pays for the bold face. Closing the reader destroys all four.
//!
//! The one rule that cannot be broken: no LVGL object may still point at one of
//! these fonts when it is destroyed. [`close`] is therefore called after the
//! reader's objects are deleted, never before.

use std::ffi::CString;
use std::ptr::null_mut;

use sonix_system::core::respath::SONIX_RESOURCE_DIR;

use crate::lv::sys::*;
use crate::lv::{font, Font, Obj, Ui, UiRef};
use crate::shell::gui::GuiConfig;

const REGULAR: usize = 0;
const ITALIC: usize = 1;
const BOLD: usize = 2;
const BOLD_ITALIC: usize = 3;

/// The four files, in the order [`face`] falls back through.
const FACE_FILES: [Option<&str>; 4] = [
    Some("Bookerly-Regular.ttf"),
    Some("Bookerly-Italic.ttf"),
    Some("Bookerly-Bold.ttf"),
    Some("Bookerly-BoldItalic.ttf"),
];

/// Rodin has no italic: the slanted styles come back as missing and fall back
/// to the upright ones.
const JAPANESE_FILES: [Option<&str>; 4] = [Some("japanese.otf"), None, Some("japanese-bold.otf"), None];

static JAPANESE: Ui<bool> = Ui::new(false);
static FONT_DIR: UiRef<String> = UiRef::new(String::new());
static FACES: Ui<[*mut lv_font_t; 4]> = Ui::new([null_mut(); 4]);
/// Which faces were looked for and not found, so a book full of italics does
/// not try to open a missing file on every paragraph. Cleared with the faces.
static TRIED: Ui<[bool; 4]> = Ui::new([false; 4]);
static CURRENT_SIZE: Ui<i32> = Ui::new(20);
static HAVE_REGULAR: Ui<bool> = Ui::new(false);

fn files() -> &'static [Option<&'static str>; 4] {
    if JAPANESE.get() {
        &JAPANESE_FILES
    } else {
        &FACE_FILES
    }
}

fn ebook_font_dir() -> String {
    format!("{SONIX_RESOURCE_DIR}/fonts/ebook")
}

/// The interface's Japanese faces, which a Japanese book is set in.
fn japanese_font_dir() -> String {
    format!("{SONIX_RESOURCE_DIR}/fonts")
}

fn open_face(which: usize, size: i32) -> *mut lv_font_t {
    let Some(file) = files()[which] else { return null_mut() };
    let path = FONT_DIR.with(|d| format!("{d}/{file}"));
    if std::fs::metadata(&path).is_err() {
        return null_mut();
    }
    let Ok(cpath) = CString::new(path) else { return null_mut() };
    // The style is NORMAL for every face on purpose: the slant and the weight
    // are in the file, which is the whole point of shipping four of them.
    let font = unsafe {
        lv_freetype_font_create(
            cpath.as_ptr(),
            LV_FREETYPE_FONT_RENDER_MODE_BITMAP,
            size as u32,
            LV_FREETYPE_FONT_STYLE_NORMAL as _,
        )
    };
    // Rodin's line is two ems tall -- its hhea line gap is a whole em -- which
    // sets a book double-spaced. One and a half ems, the em box centred in it,
    // is how Japanese prose is usually leaded.
    if !font.is_null() && JAPANESE.get() {
        unsafe {
            (*font).line_height = (size * 3 / 2) as _;
            (*font).base_line = (size * 37 / 100) as _;
        }
    }
    font
}

fn close_faces() {
    let faces = FACES.replace([null_mut(); 4]);
    for f in faces {
        if !f.is_null() {
            unsafe { lv_freetype_font_delete(f) };
        }
    }
    TRIED.set([false; 4]);
    HAVE_REGULAR.set(false);
}

fn set_face(which: usize, f: *mut lv_font_t) {
    let mut faces = FACES.get();
    faces[which] = f;
    FACES.set(faces);
}

/// Opens the regular face at `size` pixels. False when neither folder has the
/// face -- the reader then falls back to the interface font, a worse book but
/// still a book. `japanese` sets the book in the interface's Japanese faces
/// instead: Bookerly has no kana or kanji.
pub fn open(sd_root: &str, size: i32, japanese: bool) -> bool {
    close();
    CURRENT_SIZE.set(if size > 0 { size } else { 20 });
    JAPANESE.set(japanese);
    let first = if japanese { japanese_font_dir() } else { ebook_font_dir() };
    FONT_DIR.with(|d| *d = first.clone());
    let mut f = open_face(REGULAR, CURRENT_SIZE.get());
    if f.is_null() {
        FONT_DIR.with(|d| *d = format!("{sd_root}/.local/fonts"));
        f = open_face(REGULAR, CURRENT_SIZE.get());
    }
    set_face(REGULAR, f);
    HAVE_REGULAR.set(!f.is_null());
    if f.is_null() {
        let second = FONT_DIR.with(|d| d.clone());
        eprintln!(
            "ebook: no {} in {first} or {second}; reading with the interface font",
            files()[REGULAR].unwrap_or("")
        );
    }
    HAVE_REGULAR.get()
}

/// Everything [`open`] did, undone. Safe when nothing was opened.
pub fn close() {
    close_faces();
    FONT_DIR.with(|d| d.clear());
}

/// Re-opens every face that is currently loaded at a new size. What the font
/// size setting calls.
pub fn set_size(size: i32) -> bool {
    if size <= 0 || size == CURRENT_SIZE.get() {
        return HAVE_REGULAR.get();
    }
    // The same faces come back at the new size and no more: a book with no
    // bold does not acquire the bold face because the reader changed size.
    let wanted = FACES.get().map(|f| !f.is_null());
    close_faces();
    CURRENT_SIZE.set(size);
    for (i, w) in wanted.iter().enumerate() {
        if *w {
            set_face(i, open_face(i, size));
        }
    }
    HAVE_REGULAR.set(!FACES.get()[REGULAR].is_null());
    HAVE_REGULAR.get()
}

pub fn size() -> i32 {
    CURRENT_SIZE.get()
}

/// True when the book face was found. The settings page says so, because a
/// reader that quietly uses the interface font looks like a reader with a bug.
pub fn present() -> bool {
    HAVE_REGULAR.get()
}

/// Loads a face the first time the book asks for it.
fn face_or_load(which: usize) -> *mut lv_font_t {
    let f = FACES.get()[which];
    if !f.is_null() {
        return f;
    }
    let mut tried = TRIED.get();
    if tried[which] {
        return null_mut();
    }
    tried[which] = true;
    TRIED.set(tried);
    let f = open_face(which, CURRENT_SIZE.get());
    set_face(which, f);
    f
}

/// The faces tried for a style, best first. Italic before bold, because
/// losing the slant of a title is more noticeable than losing its weight.
fn fallback(bold: bool, italic: bool) -> &'static [usize] {
    match (bold, italic) {
        (true, true) => &[BOLD_ITALIC, ITALIC, BOLD],
        (false, true) => &[ITALIC],
        (true, false) => &[BOLD],
        (false, false) => &[],
    }
}

/// The face for a run of text; a face that is not there falls back bold italic
/// to italic to bold to regular rather than making the book unreadable.
pub fn face(bold: bool, italic: bool) -> Font {
    if !HAVE_REGULAR.get() {
        // No book face at all: the interface font, which has no italic either.
        return font::ui20();
    }
    for &w in fallback(bold, italic) {
        let f = face_or_load(w);
        if !f.is_null() {
            return Font(f);
        }
    }
    Font(FACES.get()[REGULAR])
}

/// Fonts only, no page.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(_cfg: &GuiConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_order() {
        assert_eq!(fallback(true, true), &[BOLD_ITALIC, ITALIC, BOLD]);
        assert_eq!(fallback(false, false), &[] as &[usize]);
    }

    #[test]
    fn interface_font_without_book_face() {
        crate::testutil::with_lvgl(|| {
            // The firmware's folder may exist next to the tests; either way a face comes back.
            let have = open("/nonexistent", 22, false);
            assert_eq!(size(), 22);
            assert!(!face(true, true).0.is_null());
            if !have {
                assert_eq!(face(false, true), font::ui20());
            }
            close();
        });
    }
}
