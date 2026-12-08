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

struct ScriptFace {
    regular: &'static str,
    bold: &'static str,
}

// Script fallback fonts chained behind the primary ebook face so glyphs the
// primary lacks (Hangul, CJK, Thai, Arabic, Indic, Ethiopic, Hebrew) still
// render. Korean comes first to satisfy #190 regardless of metadata hints;
// Chinese (MiSans, the interface face) comes before Japanese so Han in a
// Chinese book uses Chinese forms rather than Rodin's Japanese ones.
const SCRIPT_FACES: &[ScriptFace] = &[
    ScriptFace { regular: "korean.otf", bold: "korean-bold.otf" },
    ScriptFace { regular: "default.otf", bold: "bold.otf" },
    ScriptFace { regular: "japanese.otf", bold: "japanese-bold.otf" },
    ScriptFace { regular: "thai.otf", bold: "thai-bold.otf" },
    ScriptFace { regular: "arabic.otf", bold: "arabic-bold.otf" },
    ScriptFace { regular: "devanagari.ttf", bold: "devanagari.ttf" },
    ScriptFace { regular: "tamil.ttf", bold: "tamil.ttf" },
    ScriptFace { regular: "malayalam.ttf", bold: "malayalam.ttf" },
    ScriptFace { regular: "gurmukhi.ttf", bold: "gurmukhi.ttf" },
    ScriptFace { regular: "ethiopic.ttf", bold: "ethiopic.ttf" },
    ScriptFace { regular: "hebrew.ttf", bold: "hebrew.ttf" },
];

static JAPANESE: Ui<bool> = Ui::new(false);
static FONT_DIR: UiRef<String> = UiRef::new(String::new());
static FACES: Ui<[*mut lv_font_t; 4]> = Ui::new([null_mut(); 4]);
/// Which faces were looked for and not found, so a book full of italics does
/// not try to open a missing file on every paragraph. Cleared with the faces.
static TRIED: Ui<[bool; 4]> = Ui::new([false; 4]);
static CURRENT_SIZE: Ui<i32> = Ui::new(20);
static HAVE_REGULAR: Ui<bool> = Ui::new(false);

// Fallback fonts opened at the current size: one regular-preferred chain and
// one bold-preferred chain, shared by all primary faces.
static FALLBACK_FONTS: UiRef<Vec<*mut lv_font_t>> = UiRef::new(Vec::new());
static FALLBACK_REGULAR_HEAD: Ui<*mut lv_font_t> = Ui::new(null_mut());
static FALLBACK_BOLD_HEAD: Ui<*mut lv_font_t> = Ui::new(null_mut());
static FALLBACK_KOREAN_OPEN: Ui<bool> = Ui::new(false);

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

/// The interface's script faces (Japanese, Korean, Thai, Arabic), used as
/// fallbacks and as the primary face for a Japanese book.
fn script_font_dir() -> String {
    format!("{SONIX_RESOURCE_DIR}/fonts")
}

fn open_font_path(path: &str, size: i32) -> *mut lv_font_t {
    if std::fs::metadata(path).is_err() {
        return null_mut();
    }
    let Ok(cpath) = CString::new(path) else { return null_mut() };
    // The style is NORMAL for every face on purpose: the slant and the weight
    // are in the file, which is the whole point of shipping four of them.
    unsafe {
        lv_freetype_font_create(
            cpath.as_ptr(),
            LV_FREETYPE_FONT_RENDER_MODE_BITMAP,
            size as u32,
            LV_FREETYPE_FONT_STYLE_NORMAL as _,
        )
    }
}

fn open_face(which: usize, size: i32) -> *mut lv_font_t {
    let Some(file) = files()[which] else { return null_mut() };
    let path = FONT_DIR.with(|d| format!("{d}/{file}"));
    let font = open_font_path(&path, size);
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

fn fallbacks_close() {
    let fonts = FALLBACK_FONTS.with(|v| std::mem::take(v));
    for f in fonts {
        if !f.is_null() {
            unsafe { lv_freetype_font_delete(f) };
        }
    }
    FALLBACK_REGULAR_HEAD.set(null_mut());
    FALLBACK_BOLD_HEAD.set(null_mut());
    FALLBACK_KOREAN_OPEN.set(false);
}

fn fallbacks_open(size: i32, _japanese: bool, _korean: bool) {
    fallbacks_close();

    let dir = script_font_dir();
    let mut reg_tail: *mut lv_font_t = null_mut();
    let mut bold_tail: *mut lv_font_t = null_mut();
    let mut owned: Vec<*mut lv_font_t> = Vec::new();

    for (i, sf) in SCRIPT_FACES.iter().enumerate() {
        let reg_path = format!("{dir}/{}", sf.regular);
        let bold_path = format!("{dir}/{}", sf.bold);
        let reg = open_font_path(&reg_path, size);
        let bold = open_font_path(&bold_path, size);
        if reg.is_null() && bold.is_null() {
            continue;
        }
        if !reg.is_null() {
            owned.push(reg);
        }
        if !bold.is_null() {
            owned.push(bold);
        }
        if i == 0 && !reg.is_null() {
            FALLBACK_KOREAN_OPEN.set(true);
        }

        // Regular-preferred chain: use the regular face when available, else
        // the bold one. Bold-preferred chain: the opposite. If the same face
        // would be used in both chains, open a separate instance so each chain
        // remains an independent linked list (lv_font_t::fallback is a single
        // pointer).
        let reg_choice = if !reg.is_null() { reg } else { bold };
        let mut bold_choice = if !bold.is_null() { bold } else { reg };
        if reg_choice == bold_choice && !reg_choice.is_null() {
            let dup_path = if !reg.is_null() { &reg_path } else { &bold_path };
            let dup = open_font_path(dup_path, size);
            if !dup.is_null() {
                owned.push(dup);
                bold_choice = dup;
            } else {
                // Cannot build an independent bold chain node; attach only to
                // the regular chain.
                bold_choice = null_mut();
            }
        }

        if !reg_choice.is_null() {
            unsafe { (*reg_choice).fallback = null_mut(); }
            if FALLBACK_REGULAR_HEAD.get().is_null() {
                FALLBACK_REGULAR_HEAD.set(reg_choice);
            } else {
                unsafe { (*reg_tail).fallback = reg_choice; }
            }
            reg_tail = reg_choice;
        }
        if !bold_choice.is_null() {
            unsafe { (*bold_choice).fallback = null_mut(); }
            if FALLBACK_BOLD_HEAD.get().is_null() {
                FALLBACK_BOLD_HEAD.set(bold_choice);
            } else {
                unsafe { (*bold_tail).fallback = bold_choice; }
            }
            bold_tail = bold_choice;
        }
    }

    if !reg_tail.is_null() {
        unsafe { (*reg_tail).fallback = null_mut(); }
    }
    if !bold_tail.is_null() {
        unsafe { (*bold_tail).fallback = null_mut(); }
    }
    FALLBACK_FONTS.with(|v| *v = owned);
}

fn attach_fallbacks(face: *mut lv_font_t, bold_style: bool) {
    if face.is_null() {
        return;
    }
    let fb = if bold_style { FALLBACK_BOLD_HEAD.get() } else { FALLBACK_REGULAR_HEAD.get() };
    unsafe { (*face).fallback = fb; }
}

fn attach_fallbacks_to_loaded() {
    let faces = FACES.get();
    attach_fallbacks(faces[REGULAR], false);
    attach_fallbacks(faces[ITALIC], false);
    attach_fallbacks(faces[BOLD], true);
    attach_fallbacks(faces[BOLD_ITALIC], true);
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
/// instead: Bookerly has no kana or kanji. `korean` hints a Korean book;
/// script fallbacks (including Korean) are attached whenever available.
pub fn open(sd_root: &str, size: i32, japanese: bool, korean: bool) -> bool {
    close();
    let size = if size > 0 { size } else { 20 };
    CURRENT_SIZE.set(size);
    JAPANESE.set(japanese);
    let first = if japanese { script_font_dir() } else { ebook_font_dir() };
    FONT_DIR.with(|d| *d = first.clone());
    let mut f = open_face(REGULAR, size);
    if f.is_null() {
        FONT_DIR.with(|d| *d = format!("{sd_root}/.local/fonts"));
        f = open_face(REGULAR, size);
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

    // Script fallbacks (Korean, CJK, Thai, Arabic, Indic, Ethiopic, Hebrew)
    // so glyphs the primary face lacks still render. They are attached even
    // when the primary is the interface font fallback, but in that case face()
    // returns the UI font object directly.
    fallbacks_open(size, japanese, korean);
    attach_fallbacks_to_loaded();
    if korean && !FALLBACK_KOREAN_OPEN.get() {
        eprintln!("ebook: korean.otf not found in {}; Hangul may not render", script_font_dir());
    }
    HAVE_REGULAR.get()
}

/// Everything [`open`] did, undone. Safe when nothing was opened.
pub fn close() {
    close_faces();
    fallbacks_close();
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
    fallbacks_open(size, JAPANESE.get(), false);
    for (i, w) in wanted.iter().enumerate() {
        if *w {
            set_face(i, open_face(i, size));
        }
    }
    attach_fallbacks_to_loaded();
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
    if !f.is_null() {
        let bold_style = which == BOLD || which == BOLD_ITALIC;
        attach_fallbacks(f, bold_style);
    }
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
            let have = open("/nonexistent", 22, false, false);
            assert_eq!(size(), 22);
            assert!(!face(true, true).0.is_null());
            if !have {
                assert_eq!(face(false, true), font::ui20());
            }
            close();
        });
    }
}
