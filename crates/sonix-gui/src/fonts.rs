//! The interface fonts (fonts.c): every size drawn through LVGL's FreeType
//! binding from the faces the firmware ships, one FT_Face per file, glyphs
//! rasterised on demand into a shared cache.
//!
//! The lv_font_t objects the pages refer to (`font::ui24()` and the rest)
//! have static storage in csrc/lvgl_glue.c and are filled by copying the
//! fonts FreeType creates. The copy is safe because LVGL's FreeType callbacks
//! reach their state only through `font->dsc`, which the copy carries; the
//! heap fonts are never freed, since the copies point at their descriptors.

use crate::lv::{self, font, prop, sys::*, Font, Obj, Ui, UiRef};
use sonix_system::core::respath::SONIX_RESOURCE_DIR;
use sonix_system::core::{config, lang};
use sonix_system::{log_err, log_info};
use std::ffi::CString;
use std::path::Path;

pub const TEXT_NORMAL: i64 = 0;
pub const TEXT_LARGE: i64 = 1;
pub const JAPANESE_LANGUAGE: &str = "Japanese";

/// Host fallback: the copies in the repository, when there is no resource tree.
const FONT_DIR_FALLBACK: &str = if cfg!(target_arch = "mips") { "" } else { "assets/fonts" };

/// The candidates for one face: .ttf on some firmwares, .otf on others, in the
/// resource tree and then the fallback. The first present wins.
fn face_files(base: &str) -> Vec<String> {
    let dir = format!("{SONIX_RESOURCE_DIR}/fonts");
    let mut v = vec![format!("{dir}/{base}.ttf"), format!("{dir}/{base}.otf")];
    if !FONT_DIR_FALLBACK.is_empty() {
        v.push(format!("{FONT_DIR_FALLBACK}/{base}.ttf"));
        v.push(format!("{FONT_DIR_FALLBACK}/{base}.otf"));
    }
    v
}

fn first_present(base: &str) -> Option<CString> {
    face_files(base)
        .into_iter()
        .find(|p| std::fs::File::open(p).is_ok())
        .map(|p| CString::new(p).unwrap())
}

/// A script MiSans has no letters for, chained behind the main face so it only
/// answers for what that lacks. The bold file is optional.
struct ScriptFace {
    name: &'static str,
    /// Letters drawn this much higher than the file places them, in
    /// thousandths of the size (see ARABIC_RAISE).
    raise_per_mille: i32,
    regular: Option<CString>,
    bold: Option<CString>,
    used: bool,
}

/// MiSans Arabic sits lower than MiSans: its tails reach 0.39 em below the
/// baseline where a line has room for 0.28, and a label cuts off what passes
/// its bottom edge. Raised by this much the deepest common letter ends where
/// the line does.
const ARABIC_RAISE: i32 = 105;

struct Faces {
    regular: Option<CString>,
    bold: Option<CString>,
    /// Rodin, for Japanese: right behind the main face, silent unless the
    /// interface is in Japanese.
    japanese: ScriptFace,
    scripts: Vec<ScriptFace>,
    summary: String,
    /// The two sets, normal and large, each built when first needed and kept.
    sets: [Option<Vec<lv_font_t>>; 2],
}

static FACES: UiRef<Option<Faces>> = UiRef::new(None);
static LARGE_TEXT: Ui<bool> = Ui::new(false);
static JAPANESE_UI: Ui<bool> = Ui::new(false);

/// LVGL's FreeType glyph lookup, which every chained face starts with.
type GlyphDsc = unsafe extern "C" fn(*const lv_font_t, *mut lv_font_glyph_dsc_t, u32, u32) -> bool;
static FREETYPE_GLYPH_DSC: Ui<Option<GlyphDsc>> = Ui::new(None);

/// The interface fonts with the size each is designed at and its weight.
fn ui_fonts() -> [(Font, i32, bool); 15] {
    [
        (font::ui14(), 14, false),
        (font::ui16(), 16, false),
        (font::ui18(), 18, false),
        (font::ui20(), 20, false),
        (font::ui22(), 22, false),
        (font::ui24(), 24, false),
        (font::ui26(), 26, false),
        (font::ui28(), 28, false),
        (font::ui32(), 32, false),
        (font::ui72(), 72, false),
        (font::ui20_bold(), 20, true),
        (font::ui22_bold(), 22, true),
        (font::ui24_bold(), 24, true),
        (font::ui36_bold(), 36, true),
        (font::ui64_bold(), 64, true),
    ]
}

/// Settings > Appearance > Text size: Large. The small sizes -- secondary
/// lines, notes, clocks -- are drawn a step or more larger; headings and big
/// numbers stay. The objects keep their names: font_ui_22 is whatever 22 is
/// drawn at, so every page follows without being told.
const LARGE_STEPS: [(i32, i32); 6] = [(14, 17), (16, 19), (18, 21), (20, 23), (22, 25), (24, 26)];

fn drawn_size(size: i32, large: bool) -> i32 {
    if !large {
        return size;
    }
    LARGE_STEPS.iter().find(|s| s.0 == size).map_or(size, |s| s.1)
}

pub fn large_text() -> bool {
    LARGE_TEXT.get()
}

fn open_face(path: &CString, size: i32) -> *mut lv_font_t {
    unsafe {
        lv_freetype_font_create(
            path.as_ptr(),
            LV_FREETYPE_FONT_RENDER_MODE_BITMAP,
            size as u32,
            LV_FREETYPE_FONT_STYLE_NORMAL as _,
        )
    }
}

unsafe fn ft_glyph(f: *const lv_font_t, d: *mut lv_font_glyph_dsc_t, l: u32, n: u32) -> bool {
    match FREETYPE_GLYPH_DSC.get() {
        Some(g) => g(f, d, l, n),
        None => false,
    }
}

/// A raised face: LVGL's lookup, then the glyph moved up by the pixels kept
/// in the font's user_data.
unsafe extern "C" fn raised_glyph_dsc(f: *const lv_font_t, d: *mut lv_font_glyph_dsc_t, l: u32, n: u32) -> bool {
    if !ft_glyph(f, d, l, n) {
        return false;
    }
    (*d).ofs_y += (*f).user_data as isize as i16;
    true
}

/// Kana, kanji and the CJK punctuation and full-width forms.
fn is_cjk(c: u32) -> bool {
    matches!(c, 0x3000..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// With the interface in Japanese, CJK letters come from Rodin rather than
/// MiSans, whose kanji are the Chinese shapes: the main face passes on them.
unsafe extern "C" fn main_glyph_dsc(f: *const lv_font_t, d: *mut lv_font_glyph_dsc_t, l: u32, n: u32) -> bool {
    if JAPANESE_UI.get() && is_cjk(l) {
        return false;
    }
    ft_glyph(f, d, l, n)
}

/// In any other language Rodin passes on everything.
unsafe extern "C" fn japanese_glyph_dsc(f: *const lv_font_t, d: *mut lv_font_glyph_dsc_t, l: u32, n: u32) -> bool {
    if !JAPANESE_UI.get() {
        return false;
    }
    ft_glyph(f, d, l, n)
}

unsafe fn raise_face(face: *mut lv_font_t, size: i32, per_mille: i32) {
    let pixels = (size * per_mille + 500) / 1000;
    if pixels <= 0 {
        return;
    }
    FREETYPE_GLYPH_DSC.set((*face).get_glyph_dsc);
    (*face).user_data = pixels as isize as *mut _;
    (*face).get_glyph_dsc = Some(raised_glyph_dsc);
}

/// The bold file when the size is bold and there is one, else the regular.
fn open_weight(bold: bool, bold_file: &Option<CString>, regular: &Option<CString>, size: i32) -> *mut lv_font_t {
    let mut f = std::ptr::null_mut();
    if bold {
        if let Some(b) = bold_file {
            f = open_face(b, size);
        }
    }
    if f.is_null() {
        if let Some(r) = regular {
            f = open_face(r, size);
        }
    }
    f
}

/// One size as the interface draws it: the main face with the other scripts
/// chained behind. None when the main face cannot be opened.
unsafe fn open_chain(faces: &mut Faces, bold: bool, size: i32) -> Option<*mut lv_font_t> {
    let head = open_weight(bold, &faces.bold, &faces.regular, size);
    if head.is_null() {
        log_err!("fonts: cannot open {:?} at {size}px", faces.regular);
        return None;
    }
    FREETYPE_GLYPH_DSC.set((*head).get_glyph_dsc);
    let mut tail = head;

    let rodin = open_weight(bold, &faces.japanese.bold, &faces.japanese.regular, size);
    if !rodin.is_null() {
        (*head).get_glyph_dsc = Some(main_glyph_dsc);
        (*rodin).get_glyph_dsc = Some(japanese_glyph_dsc);
        (*tail).fallback = rodin;
        tail = rodin;
        faces.japanese.used = true;
    }

    for script in &mut faces.scripts {
        let face = open_weight(bold, &script.bold, &script.regular, size);
        if !face.is_null() {
            if script.raise_per_mille != 0 {
                raise_face(face, size, script.raise_per_mille);
            }
            (*tail).fallback = face;
            tail = face;
            script.used = true;
        }
    }

    // The main face again, answering everything: the kanji Rodin lacks.
    if !rodin.is_null() {
        let again = open_weight(bold, &faces.bold, &faces.regular, size);
        if !again.is_null() {
            (*tail).fallback = again;
        }
    }
    Some(head)
}

/// Fills set `large`. The heap fonts FreeType creates are kept on purpose:
/// their dsc is what the copies draw through. A size the large set does not
/// change is the normal set's font, not a second copy.
fn build_set(faces: &mut Faces, large: bool) -> bool {
    if faces.sets[large as usize].is_some() {
        return true;
    }
    let mut set = Vec::with_capacity(15);
    for (i, (_, size, bold)) in ui_fonts().into_iter().enumerate() {
        let drawn = drawn_size(size, large);
        if drawn == size && drawn_size(size, !large) == size {
            if let Some(other) = &faces.sets[!large as usize] {
                set.push(other[i]);
                continue;
            }
        }
        match unsafe { open_chain(faces, bold, drawn) } {
            Some(head) => set.push(unsafe { *head }),
            None => return false,
        }
    }
    faces.sets[large as usize] = Some(set);
    true
}

/// Copies set `large` into the objects the pages point at.
fn install(set: &[lv_font_t]) {
    for ((f, _, _), src) in ui_fonts().into_iter().zip(set) {
        unsafe { *(f.0 as *mut lv_font_t) = *src };
    }
}

pub fn init() -> bool {
    let script = |name, base, raise| ScriptFace {
        name,
        raise_per_mille: raise,
        regular: first_present(base),
        bold: first_present(&format!("{base}-bold")),
        used: false,
    };
    let mut faces = Faces {
        regular: first_present("default"),
        bold: first_present("bold"),
        japanese: script("Japanese", "japanese", 0),
        scripts: vec![script("Korean", "korean", 0), script("Thai", "thai", 0), script("Arabic", "arabic", ARABIC_RAISE)],
        summary: String::new(),
        sets: [None, None],
    };
    JAPANESE_UI.set(lang::current() == JAPANESE_LANGUAGE);

    let Some(regular) = faces.regular.clone() else {
        log_err!("fonts: no default.ttf or default.otf in {SONIX_RESOURCE_DIR}/fonts or {FONT_DIR_FALLBACK}");
        return false;
    };
    let large = config::main().get_int("ui", "text_size", TEXT_NORMAL) == TEXT_LARGE;
    LARGE_TEXT.set(large);
    if !build_set(&mut faces, large) {
        return false;
    }
    install(faces.sets[large as usize].as_ref().unwrap());

    // The actual file names, so the log shows which container this firmware
    // ships.
    let name = |c: &CString| {
        let s = c.to_string_lossy().into_owned();
        Path::new(&s).file_name().map_or(s.clone(), |n| n.to_string_lossy().into_owned())
    };
    let mut summary = name(&regular);
    if let Some(b) = &faces.bold {
        summary += &format!(", {}", name(b));
    }
    let mut sep = ", ";
    let used = std::iter::once(&faces.japanese).chain(&faces.scripts).filter(|s| s.used);
    for s in used {
        summary += sep;
        summary += s.name;
        sep = " + ";
    }
    let from = regular.to_string_lossy();
    let from = Path::new(from.as_ref()).parent().map(|p| p.display().to_string()).unwrap_or_default();
    log_info!(
        "fonts: {} sizes from {from} ({summary}){}",
        ui_fonts().len(),
        if large { ", large text" } else { "" }
    );
    faces.summary = summary;
    FACES.with(|f| *f = Some(faces));
    true
}

// ---------------------------------------------------------------------------
// Changing the size on a running interface
//
// Every label draws through the objects above, so copying the other set into
// them is most of the change; then each object is told its style changed and
// LVGL lays the pages out again. What LVGL cannot know is a height a page
// worked out from a font: a label pinned to one line, or capped at two. Those
// are found by value -- a height that is a whole number of the font's lines --
// and get the same number of lines at the new size. Anything else is the
// page's to redo, from a callback registered below.
// ---------------------------------------------------------------------------

static CHANGE_CALLBACKS: UiRef<Vec<fn()>> = UiRef::new(Vec::new());

pub fn register_change(cb: fn()) {
    CHANGE_CALLBACKS.with(|v| {
        if v.len() < 8 {
            v.push(cb)
        }
    });
}

/// `value` again for the new line height, when it is one to three lines of
/// the old one; unchanged otherwise.
fn rescale_lines(value: i32, old_line: i32, new_line: i32, gap: i32) -> i32 {
    if !lv::coord_is_px(value) || old_line <= 0 {
        return value;
    }
    for lines in 1..=3 {
        if value == lines * old_line + (lines - 1) * gap {
            return lines * new_line + (lines - 1) * gap;
        }
    }
    value
}

fn rescale_labels(obj: Obj, old_line: &[i32]) {
    if obj.is_label() {
        let f = obj.get_text_font(LV_PART_MAIN);
        if let Some(i) = ui_fonts().iter().position(|u| u.0 == f) {
            let new_line = f.line_height();
            if new_line != old_line[i] {
                let gap = obj.get_text_line_space(LV_PART_MAIN);
                let h = obj.get_style_height(LV_PART_MAIN);
                let scaled = rescale_lines(h, old_line[i], new_line, gap);
                if scaled != h {
                    obj.height(scaled);
                }
                let mh = obj.get_style_max_height(LV_PART_MAIN);
                let scaled = rescale_lines(mh, old_line[i], new_line, gap);
                if scaled != mh {
                    obj.style_max_height(scaled, 0);
                }
            }
        }
    }
    for c in obj.children() {
        rescale_labels(c, old_line);
    }
}

pub fn set_large_text(large: bool) -> bool {
    if large == LARGE_TEXT.get() {
        return true;
    }
    let mut faces = FACES.with(|f| f.take());
    let Some(fs) = faces.as_mut() else { return false };
    let ok = build_set(fs, large);
    let set = fs.sets[large as usize].clone();
    FACES.with(|f| *f = faces);
    let (true, Some(set)) = (ok, set) else { return false };

    let old_line: Vec<i32> = ui_fonts().iter().map(|u| u.0.line_height()).collect();
    install(&set);
    LARGE_TEXT.set(large);
    // Every screen the display holds, the top and system layers included.
    for s in lv::all_screens() {
        rescale_labels(s, &old_line);
        s.refresh_style(LV_PART_ANY, prop::ANY);
    }
    let cbs = CHANGE_CALLBACKS.with(|v| v.clone());
    for cb in cbs {
        cb();
    }
    log_info!("fonts: {} text", if large { "large" } else { "normal" });
    true
}

/// The kanji and kana already on screen change face: every label is measured
/// again.
pub fn set_language(name: &str) {
    let japanese = name == JAPANESE_LANGUAGE;
    if japanese == JAPANESE_UI.get() {
        return;
    }
    JAPANESE_UI.set(japanese);
    for s in lv::all_screens() {
        s.refresh_style(LV_PART_ANY, prop::ANY);
    }
}

/// The faces in use; the stand-in before they are opened follows the language.
pub fn summary() -> String {
    let s = FACES.with(|f| f.as_ref().map(|f| f.summary.clone()).unwrap_or_default());
    if s.is_empty() {
        lang::tr("none")
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_rescaling_and_sizes() {
        assert_eq!(rescale_lines(30, 30, 36, 4), 36);
        assert_eq!(rescale_lines(64, 30, 36, 4), 76);
        assert_eq!(rescale_lines(50, 30, 36, 4), 50);
        assert_eq!(rescale_lines(lv::SIZE_CONTENT, 30, 36, 0), lv::SIZE_CONTENT);
        assert_eq!(drawn_size(14, true), 17);
        assert_eq!(drawn_size(32, true), 32);
        assert_eq!(drawn_size(14, false), 14);
        assert!(is_cjk(0x3042) && !is_cjk(0x41));
    }
}
