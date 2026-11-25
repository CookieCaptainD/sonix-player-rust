//! The themed on-screen keyboard (keyboard.c), built by hand out of real
//! buttons: LVGL's stock keyboard can carry neither icon keys nor the
//! palette. Shift and the accept key wear the accent; "123" swaps the letter
//! caps for digits and symbols.
//!
//! One instance per page that needs one (search, playlist naming, Wi-Fi
//! password, preset names...). Each owns its keys, its preview bubble and its
//! target textarea; the accent key on the bottom right is the page's own.
//!
//! A [`Keyboard`] is an index into `KBS`. Every keyboard's state lives there
//! and is only ever borrowed for a moment: LVGL calls (adding text above all)
//! send events that can come straight back here.

use super::animpark;
use super::icons::{ICON_CAPS_LOCK, ICON_DELETE, ICON_SHIFT, ICON_SPACE};
use super::popover::{self, Item};
use super::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT};
use crate::lv::{
    self, font, prop, sys::*, Event, Font, Image, ImageSrc, Obj, Timer, Ui, UiRef, BLACK, OPA_20, OPA_30, OPA_COVER,
    OPA_TRANSP, SIZE_CONTENT, WHITE,
};
use sonix_system::core::{config, lang, lang::tr};
use sonix_system::input::jpdict;
use sonix_system::input::kana::{self, Dir, Kana};
use sonix_system::input::kblayout::{self, Layout, LayoutLists};
use std::ffi::c_void;

/// A keyboard tray, as keyboard_t * in C.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Keyboard(pub usize);

/// What the accent key shows. `Text` is a translation key.
#[derive(Clone, Copy)]
pub enum Accept {
    Icon(&'static Image),
    Text(&'static str),
}

const ROWS: usize = kblayout::ROWS;
const MAX_KEYS: usize = kblayout::MAX_KEYS;
const MAX_VARIANTS: usize = kblayout::MAX_VARIANTS;
const T9_KEYS: usize = kblayout::T9_KEYS;
/// The keys of the Japanese kana pad; they share the T9 key handler.
const KP_KEYS: usize = kana::KEY_COUNT;
const KEY_PUNCT: usize = 9;
const KEY_WA: usize = 11;

/// The kanji candidates offered for the hiragana before the caret: how many
/// buttons the strip has (a reading can have dozens of candidates, so the
/// strip pages through them with a key at its end), and how many characters
/// back a reading may start.
const CAND_PAGE: usize = 6;
const CAND_READING_CHARS: usize = 8;

/// The dakuten / small-kana key is three labels in a row so the gaps between
/// them can be set one by one: the two marks are spacing characters whose ink
/// sits in a corner of their cell, and in a single label the gaps came out
/// unequal.
const MARK_GAP_BEFORE: i32 = 0; // between the voiced mark and "small"
const MARK_GAP_AFTER: i32 = 3; // between "small" and the half-voiced mark
const MARK_SHIFT_DAKUTEN: i32 = 15; // the voiced mark's ink is in the left of its cell
const PUNCT_SHIFT: i32 = 6; // the punctuation key's label, same reason

/// A finger that travels this far across a kana key before it lifts has
/// flicked it; less is a tap.
const FLICK_THRESHOLD: i32 = 22;
/// The pause that commits a multitap character.
const T9_COMMIT_MS: u32 = 800;
/// A second shift tap within this window turns caps lock on.
const CAPS_DOUBLE_TAP_MS: u32 = 350;
const VARIANT_PAD: i32 = 6;

/// The symbol page. Not in the layout table because it does not change with
/// the alphabet, as on a phone. Three rows, so it drops into the letters' rows.
const SYM_ROWS: [&str; ROWS] = ["1234567890", "-_'!?()&@", ".,:;\"+%"];
/// The second symbol page, behind shift: the ASCII punctuation the first has
/// no room for, with the commonest marks repeated so the rows keep their length.
const SYM2_ROWS: [&str; ROWS] = ["[]{}#$*=^~", "/\\|<>`_-+", ".,?!'\"%"];

/// T9 number mode: the digit first, then the sixteen symbols of the first
/// symbol page shared out at the tail of each cycle, none left out.
const T9_NUM: [&str; T9_KEYS] = ["1.,:;", "2-_", "3'\"", "4!?", "5()", "6&@", "7+", "8%", "90"];
/// Number mode with shift: the same digits over the second symbol page.
const T9_NUM2: [&str; T9_KEYS] = ["1[]", "2{}", "3#$", "4*=", "5^~", "6/\\", "7|", "8<>", "90`"];

// ---------------------------------------------------------------------------
// Modes: what the keys type, as pure functions of the keyboard's flags
// ---------------------------------------------------------------------------

/// What the Japanese layout's letter rows type: romaji turned into hiragana
/// or katakana, or Latin letters as they are. The key beside "123" steps
/// through them. Password fields are always typed as Latin.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum JpMode {
    #[default]
    Hiragana,
    Katakana,
    Latin,
}

impl JpMode {
    fn next(self) -> JpMode {
        match self {
            JpMode::Hiragana => JpMode::Katakana,
            JpMode::Katakana => JpMode::Latin,
            JpMode::Latin => JpMode::Hiragana,
        }
    }
    fn katakana(self) -> bool {
        self == JpMode::Katakana
    }
    /// The mode key's cap.
    fn cap(self) -> &'static str {
        match self {
            JpMode::Hiragana => "あ",
            JpMode::Katakana => "ア",
            JpMode::Latin => "A",
        }
    }
}

/// The three panels of the tray; one shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Panel {
    Qwerty,
    T9,
    KanaPad,
}

/// A keyboard's typing state. `password` is the field's, read when needed.
#[derive(Clone, Copy, Debug)]
struct Mode {
    layout: Layout,
    jp_mode: JpMode,
    symbols: bool,
    symbols2: bool, // the second symbol page, on the QWERTY and on the keypad
    shift: bool,
    caps: bool, // a shift double-tap: upper case until shift is pressed again
    t9_numbers: bool,
    password: bool,
}

impl Mode {
    fn new(layout: Layout) -> Mode {
        Mode {
            layout,
            jp_mode: JpMode::default(),
            symbols: false,
            symbols2: false,
            shift: false,
            caps: false,
            t9_numbers: false,
            password: false,
        }
    }

    fn japanese(self) -> bool {
        self.layout == Layout::Japanese
    }

    /// The Japanese mode in force: a password is typed as Latin.
    fn jp_now(self) -> JpMode {
        if self.password {
            JpMode::Latin
        } else {
            self.jp_mode
        }
    }

    /// Romaji becomes kana on the letter rows of the Japanese layout, except
    /// in a password, where what is typed has to be what is stored.
    fn romaji_active(self) -> bool {
        self.japanese() && !self.symbols && self.jp_mode != JpMode::Latin && !self.password
    }

    /// The keypad shows kana rather than Latin letters or digits.
    fn t9_kana(self) -> bool {
        self.japanese() && self.jp_mode != JpMode::Latin && !self.t9_numbers
    }

    /// Kanji are offered while typing hiragana into a field that is not a
    /// password (the tray must also be on screen, checked by the caller).
    fn cand_active(self) -> bool {
        self.japanese() && self.jp_mode == JpMode::Hiragana && !self.symbols && !self.t9_numbers && !self.password
    }

    fn sym_rows(self) -> &'static [&'static str; ROWS] {
        if self.symbols2 {
            &SYM2_ROWS
        } else {
            &SYM_ROWS
        }
    }

    fn t9_num(self) -> &'static [&'static str; T9_KEYS] {
        if self.symbols2 {
            &T9_NUM2
        } else {
            &T9_NUM
        }
    }

    /// How many keys row `row` carries now. The symbol page and the alphabets
    /// answer in the same shape, so everything above treats a key as a place
    /// on a grid rather than as a letter.
    fn row_len(self, row: usize) -> usize {
        if row >= ROWS {
            return 0;
        }
        if self.symbols {
            return self.sym_rows()[row].len();
        }
        let len = self.layout.row_len(row);
        // The "-" closing the Japanese third row types the long-vowel mark; in
        // Latin mode it would be a key the English layout does not have.
        if self.japanese() && self.jp_now() == JpMode::Latin && row == 2 {
            return len.saturating_sub(1);
        }
        len
    }

    fn key_text(self, row: usize, col: usize) -> String {
        if col >= self.row_len(row) {
            return String::new();
        }
        if self.symbols {
            return self.sym_rows()[row][col..col + 1].to_owned();
        }
        self.layout.letter(row, col, self.shift).map(String::from).unwrap_or_default()
    }

    /// A letter key's label: the Japanese "-" says it types the long-vowel
    /// mark while romaji is being turned into kana.
    fn key_cap(self, row: usize, col: usize) -> String {
        let text = self.key_text(row, col);
        if text == "-" && !self.shift && self.romaji_active() {
            return "ー".to_owned();
        }
        text
    }

    /// Steps in a keypad key's cycle. The number page is a plain byte table;
    /// letters come from the alphabet in use, which may be Cyrillic.
    fn t9_len(self, key: usize) -> usize {
        if self.t9_kana() {
            return kana::key_len(key);
        }
        if key >= T9_KEYS {
            return 0;
        }
        if self.t9_numbers {
            self.t9_num()[key].len()
        } else {
            self.layout.t9_len(key)
        }
    }

    fn t9_step(self, key: usize, tap: usize) -> String {
        if self.t9_kana() {
            return kana::key_step(key, tap, self.jp_mode.katakana());
        }
        if key >= T9_KEYS {
            return String::new();
        }
        if self.t9_numbers {
            return self.t9_num()[key].get(tap..tap + 1).unwrap_or("").to_owned();
        }
        self.layout.t9_letter(key, tap, self.shift).map(String::from).unwrap_or_default()
    }

    /// A T9 cap: in letter mode the whole cycle (its case follows shift), in
    /// number mode the digit above its share of symbols.
    fn t9_cap(self, key: usize) -> String {
        if self.t9_numbers {
            let cycle = self.t9_num()[key];
            return if cycle.len() > 1 { format!("{}\n{}", &cycle[..1], &cycle[1..]) } else { cycle.to_owned() };
        }
        (0..self.t9_len(key)).map(|tap| self.t9_step(key, tap)).collect()
    }

    /// The QWERTY is the default and the T9 panel is for [other] keyboard_t9.
    /// On the Japanese layout the T9 setting shows the kana pad; Latin letters
    /// are typed on the QWERTY, since "abc" on ten keys is of no use for romaji.
    /// The number page is the T9 panel's. A password is always typed on the
    /// QWERTY.
    fn panel(self, t9: bool, has_kana_pad: bool) -> Panel {
        let japanese = self.japanese() && !self.t9_numbers;
        if has_kana_pad && t9 && japanese && self.jp_mode != JpMode::Latin && !self.password {
            Panel::KanaPad
        } else if !t9 || (japanese && (self.jp_mode == JpMode::Latin || self.password)) {
            Panel::Qwerty
        } else {
            Panel::T9
        }
    }

    /// Shift wears the accent: on the symbol pages it picks the second page.
    fn shift_lit(self) -> bool {
        if self.symbols {
            self.symbols2
        } else {
            self.shift
        }
    }

    /// The same on the T9 panel, whose number mode has the second symbol set.
    fn t9_shift_lit(self) -> bool {
        if self.t9_numbers {
            self.symbols2
        } else {
            self.shift
        }
    }
}

/// Shift behaves as on iOS: one tap arms a one-shot capital (another disarms
/// it); two fast taps turn caps lock on, until shift is pressed again.
/// Returns the new (shift, caps).
fn shift_tap(shift: bool, caps: bool, last_ms: u32, now: u32) -> (bool, bool) {
    if caps {
        (false, false)
    } else if shift && now.wrapping_sub(last_ms) <= CAPS_DOUBLE_TAP_MS {
        (true, true)
    } else {
        (!shift, false)
    }
}

/// The accented-letter cell under screen x, clamped to the ends of the strip:
/// `first` is the first cell's x1..x2, `last_x1` the last cell's left edge.
fn variant_index(x: i32, first: (i32, i32), last_x1: i32, count: usize) -> usize {
    if count == 0 || x <= first.1 {
        return 0;
    }
    if x >= last_x1 {
        return count - 1;
    }
    let pitch = (first.1 - first.0 + 1 + VARIANT_PAD).max(1);
    (((x - first.0) / pitch).max(0) as usize).min(count - 1)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// The Japanese parts (mode key, kana pad, candidate strip), built the first
/// time the layout is Japanese, so a keyboard that never types Japanese does
/// not carry their objects.
#[derive(Clone, Copy)]
struct JpWidgets {
    jp_btn: Obj,
    jp_label: Obj,
    kpad: Obj,
    kp_btn: [Option<Obj>; KP_KEYS],
    kp_label: [Option<Obj>; KP_KEYS],
    kp_jp_label: Obj,
    kp_accept_btn: Obj,
    // The candidate strip lives in the host page, like the bubble.
    cand_bar: Obj,
    cand_list: Obj,
    cand_next: Obj,
    cand_btn: [Obj; CAND_PAGE],
    cand_label: [Obj; CAND_PAGE],
}

#[derive(Clone, Copy)]
struct Widgets {
    tray: Obj,
    qwerty: Obj,
    t9: Obj,
    // The letter keys: as many as the widest alphabet needs, the ones a
    // narrower one does not use hidden rather than destroyed.
    rows: [Obj; ROWS],
    letter_btn: [Obj; MAX_KEYS],
    letter_label: [Obj; MAX_KEYS],
    delete_btn: Obj,
    shift_btn: Obj,
    shift_icon: Obj,
    mode_label: Obj, // "123" / "abc"
    accept_btn: Obj,
    qwerty_row4: Obj,
    t9_label: [Obj; T9_KEYS],
    t9_mode_label: Obj,
    t9_shift_btn: Obj,
    t9_shift_icon: Obj,
    t9_accept_btn: Obj,
    t9_timer: Timer,
    // The bubble over the key under the finger, and the accented-letter strip.
    preview: Obj,
    preview_label: Obj,
    variants: Obj,
    variant_cell: [Obj; MAX_VARIANTS],
    variant_label: [Obj; MAX_VARIANTS],
    jp: Option<JpWidgets>,
}

#[derive(Clone, Copy)]
struct Geometry {
    width: i32,
    height: i32,
    row_h: i32,
    key_w: i32,
}

struct KbState {
    alive: bool, // false once the tray is deleted
    w: Widgets,
    field: Obj,
    host: Obj, // what the bubble, the strip and the candidates are placed within
    geo: Geometry,
    accept: Accept,
    on_accept: fn(),
    m: Mode, // `password` unused here: see mode()

    // Where each letter key sits on the panel now.
    key_row: [u8; MAX_KEYS],
    key_col: [u8; MAX_KEYS],
    key_count: usize,

    // T9 multitap: the key whose character is pending, and its place in the cycle.
    t9_last_key: Option<usize>,
    t9_tap: usize,

    // The accented-letter strip: the cap it was opened for, which cell the
    // finger is on (None while closed), and the click to eat after the hold,
    // since the letter is written on release instead.
    variant_key: char,
    variant_count: usize,
    variant_btn: Option<Obj>,
    variant_sel: Option<usize>,
    variant_swallow: bool,

    // Romaji not yet kana (already in the field, see Kana::edit_key), and
    // where the caret stood after it, so a tap elsewhere is noticed.
    kana: Kana,
    kana_cursor: u32,

    // Flick on the kana pad: where the finger went down and the direction it
    // was last taking; `flick_consumed` eats the click after a flick.
    flick_x: i32,
    flick_y: i32,
    flick_dir: Dir,
    flick_consumed: bool,

    // Kanji candidates, rebuilt from the text before the caret after every
    // edit (cand_refresh) and checked again before a pick.
    cand_hit: Option<jpdict::Hit>,
    cand_reading: String,
    cand_chars: usize,
    cand_page: usize,

    mode_long_pressed: bool, // the "123" key opened the layout menu; eat its click
    shift_tap_ms: u32,       // the last shift tap, to recognise the double
}

/// Every keyboard ever built, so one theme-refresh callback can repaint them
/// all and the layout settings can reach them.
static KBS: UiRef<Vec<KbState>> = UiRef::new(Vec::new());
static REFRESH_REGISTERED: Ui<bool> = Ui::new(false);

/// Every textarea whose caret has been styled. The colour is the accent, which
/// changes at runtime, and it is a local style property LVGL never repaints.
static CARETS: UiRef<Vec<Obj>> = UiRef::new(Vec::new());

/// A short borrow of a keyboard's state: never call into LVGL inside.
fn st<R>(kb: Keyboard, f: impl FnOnce(&mut KbState) -> R) -> R {
    KBS.with(|v| f(&mut v[kb.0]))
}

fn alive(kb: Keyboard) -> bool {
    KBS.with(|v| v.get(kb.0).is_some_and(|s| s.alive))
}

fn widgets(kb: Keyboard) -> Widgets {
    st(kb, |s| s.w)
}

fn field_of(kb: Keyboard) -> Obj {
    st(kb, |s| s.field)
}

/// The mode with the field's password flag filled in.
fn mode(kb: Keyboard) -> Mode {
    let (mut m, field) = st(kb, |s| (s.m, s.field));
    m.password = field.ta_get_password_mode();
    m
}

fn alive_kbs() -> Vec<Keyboard> {
    KBS.with(|v| v.iter().enumerate().filter(|(_, s)| s.alive).map(|(i, _)| Keyboard(i)).collect())
}

/// The layout lists as configured ([keyboard] layouts, or the interface
/// language's own until a choice has been saved).
fn layouts() -> LayoutLists {
    let language = lang::current();
    LayoutLists::load(&config::main(), &language)
}

fn default_layout() -> Layout {
    layouts().default_layout()
}

fn register_refresh() {
    if !REFRESH_REGISTERED.replace(true) {
        theme::register_refresh(refresh_theme);
    }
}

/// The tray the keys sit on. In the light theme both the page and the cards
/// are near-white, so the keys have to sit on something darker.
fn tray_color() -> lv_color_t {
    if theme::theme().dark {
        lv::rgb(22, 22, 22)
    } else {
        lv::rgb(206, 209, 216)
    }
}

fn tick() -> u32 {
    unsafe { lv_tick_get() }
}

/// Where the active pointer is, if there is one.
fn pointer() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut p = lv_point_t { x: 0, y: 0 };
    unsafe { lv_indev_get_point(indev, &mut p) };
    Some(p)
}

/// `f` for `code` on `obj`, while the keyboard lives.
fn on_kb(obj: Obj, code: lv_event_code_t, kb: Keyboard, f: fn(Keyboard)) {
    obj.on(code, move |_| {
        if alive(kb) {
            f(kb)
        }
    });
}

// ---------------------------------------------------------------------------
// Panels
// ---------------------------------------------------------------------------

/// Which panel shows, per the setting, the layout and the field.
fn show_panel(kb: Keyboard) {
    let m = mode(kb);
    let w = widgets(kb);
    let t9 = config::main().get_int("other", "keyboard_t9", 0) != 0;
    let panel = m.panel(t9, w.jp.is_some());
    if let Some(jp) = w.jp {
        jp.kpad.hidden(panel != Panel::KanaPad);
    }
    w.qwerty.hidden(panel != Panel::Qwerty);
    w.t9.hidden(panel != Panel::T9);
}

/// Puts every key into the row the current panel wants it in, and hides the
/// ones this alphabet does not need.
///
/// The keys are re-parented rather than rebuilt: a change of layout or a tap
/// on "123" would otherwise destroy and recreate thirty buttons, and
/// destroying a widget while a finger is on it is how a keyboard crashes.
fn apply_layout(kb: Keyboard) {
    if st(kb, |s| s.m.layout) == Layout::Japanese {
        japanese_ensure(kb);
    }
    let m = mode(kb);
    let w = widgets(kb);

    let mut placed = [(0u8, 0u8); MAX_KEYS];
    let mut count = 0;
    for row in 0..ROWS {
        for col in 0..m.row_len(row) {
            if count < MAX_KEYS {
                placed[count] = (row as u8, col as u8);
                count += 1;
            }
        }
    }
    st(kb, |s| {
        for (i, &(r, c)) in placed[..count].iter().enumerate() {
            s.key_row[i] = r;
            s.key_col[i] = c;
        }
        s.key_count = count;
    });

    // set_parent appends, so working through the rows in order puts the
    // letters in the right order inside each of them.
    for (i, &(r, _)) in placed[..count].iter().enumerate() {
        w.letter_btn[i].set_parent(w.rows[r as usize]);
        w.letter_btn[i].hidden(false);
    }
    for b in &w.letter_btn[count..] {
        b.hidden(true);
    }

    // The order inside each row, set key by key: set_parent leaves a key that
    // is already in the row where it is, so going from an alphabet with longer
    // rows (Russian) back to a shorter one would shuffle the letters. Shift
    // opens the bottom row and delete closes it.
    w.shift_btn.move_to_index(0);
    for (i, &(r, c)) in placed[..count].iter().enumerate() {
        let first = if r == 2 { 1 } else { 0 }; // after shift
        w.letter_btn[i].move_to_index(first + c as i32);
    }
    w.delete_btn.move_to_index(w.rows[2].child_count() as i32 - 1);

    refresh_caps(kb);
}

fn paint_shift(btn: Obj, icon: Obj, caps: bool, lit: bool) {
    // Caps lock (a fast double tap) wears its own icon.
    icon.src(if caps { &ICON_CAPS_LOCK } else { &ICON_SHIFT });
    let t = theme::theme();
    if lit {
        btn.style_bg_color(t.accent, 0);
        btn.style_bg_opa(OPA_COVER, 0);
        icon.style_image_recolor(WHITE, 0);
    } else {
        btn.remove_local_prop(prop::BG_COLOR, 0);
        btn.remove_local_prop(prop::BG_OPA, 0);
        icon.style_image_recolor(t.text_primary, 0);
    }
    icon.style_image_recolor_opa(OPA_COVER, 0);
}

/// Repaints the caps and the shift keys for the current mode.
fn refresh_caps(kb: Keyboard) {
    show_panel(kb);
    let m = mode(kb);
    let (w, rows, cols, count) = st(kb, |s| (s.w, s.key_row, s.key_col, s.key_count));
    for i in 0..count {
        w.letter_label[i].text(&m.key_cap(rows[i] as usize, cols[i] as usize));
    }
    w.mode_label.text(if m.symbols { "abc" } else { "123" });

    // The Japanese mode key sits beside "123" on the QWERTY letters (not on
    // the symbol pages, not for a password), and on the kana pad.
    if let Some(jp) = w.jp {
        jp.jp_btn.hidden(!m.japanese() || m.symbols || m.password);
        jp.jp_label.text(m.jp_mode.cap());
        jp.kp_jp_label.text(m.jp_mode.cap());
    }
    paint_shift(w.shift_btn, w.shift_icon, m.caps, m.shift_lit());

    for (i, label) in w.t9_label.iter().enumerate() {
        label.text(&m.t9_cap(i));
    }
    // The kana pad: the first kana of each row (tap again for the next).
    if let Some(jp) = w.jp {
        for (i, label) in jp.kp_label.iter().enumerate() {
            if let (Some(l), false) = (label, i == kana::KEY_MARK) {
                l.text(&kana::key_cap(i, m.jp_mode.katakana()));
            }
        }
    }
    w.t9_mode_label.text(if m.t9_numbers { "abc" } else { "123" });
    // In number mode shift turns to the second symbol set.
    paint_shift(w.t9_shift_btn, w.t9_shift_icon, m.caps, m.t9_shift_lit());

    // Every change of mode, layout or field passes through here, and the
    // strip follows what the keyboard now types.
    cand_refresh(kb);
}

// ---------------------------------------------------------------------------
// Japanese: romaji to kana on the letter rows
// ---------------------------------------------------------------------------

/// The field as the romaji converter sees it. `overflow` is set when a field
/// with a maximum length did not take all of a text.
struct FieldSink {
    field: Obj,
    overflow: bool,
}

impl kana::Sink for FieldSink {
    fn erase(&mut self, count: usize) {
        for _ in 0..count {
            self.field.ta_delete_char();
        }
    }
    fn insert(&mut self, text: &str) {
        let before = self.field.ta_cursor_pos();
        self.field.ta_add_text(text);
        if (self.field.ta_cursor_pos().saturating_sub(before) as usize) < text.chars().count() {
            self.overflow = true;
        }
    }
}

/// Runs `f` on the keyboard's converter, taken out of the state so the field
/// can be written (and its events answered) meanwhile. Also returns whether
/// the field overflowed.
fn with_kana<R>(kb: Keyboard, f: impl FnOnce(&mut Kana, &mut FieldSink) -> R) -> (R, bool) {
    let (mut k, field) = st(kb, |s| (std::mem::take(&mut s.kana), s.field));
    let mut sink = FieldSink { field, overflow: false };
    let r = f(&mut k, &mut sink);
    st(kb, |s| s.kana = k);
    (r, sink.overflow)
}

/// The waiting letters are in the field in front of the caret. If the caret
/// has been moved since, they are ordinary text now and are left alone.
fn kana_check_caret(kb: Keyboard) {
    let (pending, at, field) = st(kb, |s| (!s.kana.pending().is_empty(), s.kana_cursor, s.field));
    if pending && field.ta_cursor_pos() != at {
        st(kb, |s| s.kana.reset());
    }
}

/// Settles what is waiting: a lone "n" becomes the kana n, other letters stay
/// as typed.
fn kana_flush(kb: Keyboard) {
    kana_check_caret(kb);
    let (pending, katakana) = st(kb, |s| (!s.kana.pending().is_empty(), s.m.jp_mode.katakana()));
    if pending {
        with_kana(kb, |k, sink| k.edit_flush(katakana, sink));
    }
}

// ---------------------------------------------------------------------------
// Japanese: kanji candidates
//
// There is no pre-edit string: the kana are already in the field. So the
// candidates are offered for the hiragana just before the caret, the longest
// run the dictionary knows, and picking one swaps that run for the candidate.
// ---------------------------------------------------------------------------

fn cand_hide(kb: Keyboard) {
    let jp = st(kb, |s| {
        s.cand_chars = 0;
        s.cand_page = 0;
        s.cand_reading.clear();
        s.cand_hit = None;
        s.w.jp
    });
    if let Some(jp) = jp {
        jp.cand_bar.hidden(true);
    }
}

/// The buttons carry the candidates of the current page; the key at the end
/// turns the page and is there only when there is more than one.
fn cand_show_page(kb: Keyboard) {
    let Some(jp) = widgets(kb).jp else { return };
    let (texts, count) = st(kb, |s| {
        let hit = s.cand_hit.as_ref();
        let page = s.cand_page;
        let texts: [Option<String>; CAND_PAGE] = std::array::from_fn(|i| {
            hit.and_then(|h| h.candidate(page * CAND_PAGE + i)).filter(|t| !t.is_empty())
        });
        (texts, hit.map_or(0, |h| h.count))
    });
    for (i, text) in texts.iter().enumerate() {
        jp.cand_btn[i].hidden(text.is_none());
        if let Some(t) = text {
            jp.cand_label[i].text(t);
        }
    }
    jp.cand_next.hidden(count <= CAND_PAGE);
    unsafe { lv_obj_scroll_to_x(jp.cand_list.raw(), 0, false) };
}

fn cand_refresh(kb: Keyboard) {
    let w = widgets(kb);
    let Some(jp) = w.jp else { return }; // not built (yet)
    let pending = st(kb, |s| !s.kana.pending().is_empty());
    // A romaji letter still waiting is not a reading yet.
    if !mode(kb).cand_active() || w.tray.is_hidden() || pending {
        cand_hide(kb);
        return;
    }
    let field = field_of(kb);
    let Some((hit, reading, chars)) =
        jpdict::lookup_before(&field.ta_get_text(), field.ta_cursor_pos() as usize, CAND_READING_CHARS)
    else {
        cand_hide(kb);
        return;
    };
    st(kb, |s| {
        // The same reading as a moment ago (a shift tap passes through here
        // too) keeps the page the finger turned to.
        let same = chars == s.cand_chars && reading == s.cand_reading;
        s.cand_hit = Some(hit);
        s.cand_chars = chars;
        s.cand_reading = reading;
        if !same {
            s.cand_page = 0;
        }
    });
    cand_show_page(kb);
    jp.cand_bar.hidden(false);
}

fn cand_next(kb: Keyboard) {
    let turned = st(kb, |s| {
        let count = s.cand_hit.as_ref().map_or(0, |h| h.count);
        if s.cand_chars == 0 || count == 0 {
            return false;
        }
        let pages = count.div_ceil(CAND_PAGE);
        s.cand_page = (s.cand_page + 1) % pages; // after the last page, the first again
        true
    });
    if turned {
        cand_show_page(kb);
    }
}

fn cand_pick(kb: Keyboard, index: usize) {
    let field = field_of(kb);
    // The caret may have moved, or the page changed the text, since the strip
    // was built. Pick only if the reading is still the same one; otherwise
    // show what is really there and leave the text alone.
    let now = jpdict::lookup_before(&field.ta_get_text(), field.ta_cursor_pos() as usize, CAND_READING_CHARS);
    let (pick, chars) = st(kb, |s| {
        let same = s.cand_chars > 0 && now.as_ref().is_some_and(|(_, r, n)| *n == s.cand_chars && *r == s.cand_reading);
        let pick = same.then(|| s.cand_hit.as_ref().and_then(|h| h.candidate(s.cand_page * CAND_PAGE + index)));
        (pick, s.cand_chars)
    });
    let Some(cand) = pick else {
        cand_refresh(kb);
        return;
    };
    let Some(cand) = cand.filter(|c| !c.is_empty()) else { return };
    // A kana still cycling on the keypad is finished: tapping the same key
    // again must start a new one, not cycle the kanji about to be put there.
    let timer = st(kb, |s| {
        s.t9_last_key = None;
        s.t9_tap = 0;
        s.w.t9_timer
    });
    timer.pause();
    for _ in 0..chars {
        field.ta_delete_char();
    }
    field.ta_add_text(&cand);
    cand_hide(kb); // not offered again until the next key
}

// ---------------------------------------------------------------------------
// Choosing an alphabet from the "123" key
//
// A long press offers the other layouts in use. The choice is this keyboard's
// alone and lasts until it is reset, which every page does when it opens one:
// a Cyrillic search does not leave the playlist naming field in Cyrillic.
// ---------------------------------------------------------------------------

fn layout_pick(kb: Keyboard, layout: Layout) {
    if !alive(kb) {
        return;
    }
    kana_flush(kb); // the romaji typed so far belongs to the layout being left
    st(kb, |s| {
        s.m.layout = layout;
        s.m.symbols = false; // the letters are the point of the choice
        s.m.symbols2 = false;
        s.m.t9_numbers = false; // and the same on the keypad
        s.t9_last_key = None;
    });
    apply_layout(kb); // repaints both panels' caps
}

fn layouts_menu(kb: Keyboard, anchor: Obj) {
    let lists = layouts();
    let current = st(kb, |s| s.m.layout);
    // One alphabet in use is not a choice: the press does nothing, and the
    // click that follows is the plain switch to the symbol page, as always.
    if lists.in_use().len() <= 1 {
        return;
    }
    let items: Vec<Item> = lists
        .in_use()
        .iter()
        .map(|&l| Item::new(l.name(), move || layout_pick(kb, l)).checked(l == current))
        .collect();
    st(kb, |s| s.mode_long_pressed = true);
    popover::show(anchor, &items);
}

/// The page carrying this keyboard has been left: back to the default
/// alphabet, which is what makes a layout picked from "123" temporary.
fn screen_left(kb: Keyboard) {
    st(kb, |s| s.kana.reset()); // the field is not in front of anyone any more
    cand_hide(kb);
    let default = default_layout();
    st(kb, |s| {
        s.m.jp_mode = JpMode::default();
        if s.m.layout != default {
            s.m.layout = default;
            s.m.symbols = false;
            s.m.symbols2 = false;
        }
    });
    apply_layout(kb); // the mode key and the third row follow the mode put back
}

// ---------------------------------------------------------------------------
// T9 multitap: repeated taps on the same key walk its cycle by replacing the
// last character, which commits after a short pause or when another key is
// tapped.
// ---------------------------------------------------------------------------

/// Commits the pending character: the multitap state resets and a one-shot
/// shift is spent on it. With nothing pending shift stays armed.
fn t9_commit(kb: Keyboard) {
    let (spent, timer) = st(kb, |s| {
        let pending = s.t9_last_key.take().is_some();
        s.t9_tap = 0;
        let spent = pending && s.m.shift && !s.m.caps;
        if spent {
            s.m.shift = false;
        }
        (spent, s.w.t9_timer)
    });
    timer.pause();
    if spent {
        refresh_caps(kb);
    }
}

unsafe extern "C" fn t9_timer_cb(t: *mut lv_timer_t) {
    let kb = Keyboard(lv_timer_get_user_data(t) as usize);
    if alive(kb) {
        t9_commit(kb);
    }
}

fn t9_key(kb: Keyboard, k: usize) {
    if st(kb, |s| std::mem::take(&mut s.flick_consumed)) {
        return; // the release was a flick, already written
    }
    let len = mode(kb).t9_len(k);
    if len == 0 {
        return;
    }
    let field = field_of(kb);
    if st(kb, |s| s.t9_last_key) == Some(k) {
        // Same key within the pause: advance the cycle, replacing the last
        // character written.
        st(kb, |s| s.t9_tap = (s.t9_tap + 1) % len);
        field.ta_delete_char();
    } else {
        t9_commit(kb); // the previous character commits, this one begins
        st(kb, |s| {
            s.t9_last_key = Some(k);
            s.t9_tap = 0;
        });
    }
    let tap = st(kb, |s| s.t9_tap);
    field.ta_add_text(&mode(kb).t9_step(k, tap));
    cand_refresh(kb);
    let timer = widgets(kb).t9_timer;
    timer.reset();
    timer.resume();
}

/// The T9 space: commits the pending character and writes the space.
fn t9_space(kb: Keyboard) {
    t9_commit(kb);
    field_of(kb).ta_add_text(" ");
    cand_refresh(kb);
}

/// Letters <-> numbers, the key that always sits first on the bottom row.
fn t9_mode(kb: Keyboard) {
    if st(kb, |s| std::mem::take(&mut s.mode_long_pressed)) {
        return; // the click ending the press that opened the layout menu
    }
    t9_commit(kb);
    st(kb, |s| {
        s.t9_last_key = None; // a cycle does not carry across a table change
        s.m.t9_numbers = !s.m.t9_numbers;
        s.m.symbols2 = false;
    });
    refresh_caps(kb);
}

/// The T9 shift: shift/caps in letter mode, the second symbol set in number
/// mode, where case means nothing.
fn t9_shift(kb: Keyboard) {
    if st(kb, |s| s.m.t9_numbers) {
        t9_commit(kb);
        st(kb, |s| {
            s.t9_last_key = None;
            s.m.symbols2 = !s.m.symbols2;
        });
        refresh_caps(kb);
        return;
    }
    // The character still cycling is done: shift is for the next one. Without
    // this the next key's commit would spend the new shift on the old letter.
    t9_commit(kb);
    shift_press(kb);
}

/// The kana pad's dakuten key: the kana before the caret takes its next form
/// (ka -> ga -> ka, ha -> ba -> pa -> ha), as the * key of a Japanese phone.
fn t9_mark(kb: Keyboard) {
    t9_commit(kb); // the kana being cycled is finished: the mark is for it
    let field = field_of(kb);
    let next = kana::prev_char(&field.ta_get_text(), field.ta_cursor_pos() as usize).and_then(kana::cycle_mark);
    if let Some(next) = next {
        field.ta_delete_char();
        field.ta_add_text(next.encode_utf8(&mut [0; 4]));
        cand_refresh(kb);
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Writes one letter and consumes a one-shot shift.
fn type_text(kb: Keyboard, text: &str) {
    kana_flush(kb); // a capital or an accented letter ends the romaji before it
    field_of(kb).ta_add_text(text);
    cand_refresh(kb);
    let spent = st(kb, |s| {
        // On the symbol pages shift picks the page and stays.
        let spent = !s.m.symbols && s.m.shift && !s.m.caps;
        if spent {
            s.m.shift = false; // one-shot, like every phone keyboard
        }
        spent
    });
    if spent {
        refresh_caps(kb);
    }
}

fn letter_clicked(kb: Keyboard, index: usize) {
    let Some((row, col)) = st(kb, |s| (index < s.key_count).then(|| (s.key_row[index], s.key_col[index]))) else {
        return;
    };
    if st(kb, |s| std::mem::take(&mut s.variant_swallow)) {
        return; // the hold wrote its letter on release
    }
    let m = mode(kb);
    let text = m.key_text(row as usize, col as usize);

    // A lower case letter on the Japanese layout is romaji. With shift it is
    // the Latin capital, so a word in English can be spelled out.
    if m.romaji_active() && !m.shift && text.len() == 1 {
        kana_check_caret(kb);
        let c = text.chars().next().unwrap_or(' ');
        let katakana = m.jp_mode.katakana();
        let ((), overflow) = with_kana(kb, |k, sink| k.edit_key(katakana, c, sink));
        if overflow {
            // A waiting letter that did not fit is not in the field: the next
            // letter must not take back a character that is.
            st(kb, |s| s.kana.reset());
        }
        let at = field_of(kb).ta_cursor_pos();
        st(kb, |s| s.kana_cursor = at);
        cand_refresh(kb);
        return;
    }
    type_text(kb, &text);
}

fn shift_press(kb: Keyboard) {
    let now = tick();
    st(kb, |s| {
        (s.m.shift, s.m.caps) = shift_tap(s.m.shift, s.m.caps, s.shift_tap_ms, now);
        s.shift_tap_ms = now;
    });
    refresh_caps(kb);
}

fn shift_clicked(kb: Keyboard) {
    let symbols = st(kb, |s| {
        if s.m.symbols {
            s.m.symbols2 = !s.m.symbols2;
        }
        s.m.symbols
    });
    if symbols {
        apply_layout(kb); // the two symbol pages differ in row lengths
    } else {
        shift_press(kb);
    }
}

fn delete_clicked(kb: Keyboard) {
    // A romaji letter still waiting goes first, one at a time.
    kana_check_caret(kb);
    let (took, _) = with_kana(kb, |k, sink| k.edit_backspace(sink));
    let field = field_of(kb);
    if took {
        let at = field.ta_cursor_pos();
        st(kb, |s| s.kana_cursor = at);
        cand_refresh(kb);
        return;
    }
    // A pending T9 character is exactly the one being deleted, so the cycle
    // resets without consuming shift.
    let timer = st(kb, |s| {
        s.t9_last_key = None;
        s.t9_tap = 0;
        s.w.t9_timer
    });
    timer.pause();
    field.ta_delete_char();
    cand_refresh(kb);
}

fn mode_clicked(kb: Keyboard) {
    // A long press opens the layout menu, and LVGL sends the click ending the
    // same press straight after: without this the menu comes up over a
    // keyboard that has just switched to its symbol page.
    if st(kb, |s| std::mem::take(&mut s.mode_long_pressed)) {
        return;
    }
    kana_flush(kb); // the symbol pages are typed as they are
    st(kb, |s| {
        s.m.symbols = !s.m.symbols;
        s.m.symbols2 = false;
        s.m.shift = false;
    });
    // Not just a repaint: the symbol page and the alphabet differ in row lengths.
    apply_layout(kb);
}

fn space_clicked(kb: Keyboard) {
    kana_flush(kb); // a waiting n becomes its kana before the space
    field_of(kb).ta_add_text(" ");
    cand_refresh(kb);
}

/// The key beside "123" on the Japanese layout: hiragana -> katakana -> Latin.
fn jp_mode_clicked(kb: Keyboard) {
    kana_flush(kb); // what was typed is settled in the mode it was typed in
    t9_commit(kb); // and a kana still cycling on the keypad
    st(kb, |s| {
        s.t9_last_key = None;
        s.m.jp_mode = s.m.jp_mode.next();
    });
    apply_layout(kb); // the third row is one key shorter in Latin mode
}

/// The flush comes before the page's own handler, so a waiting n is its kana
/// by the time the page reads the field.
fn accept_clicked(kb: Keyboard) {
    kana_flush(kb);
    let on_accept = st(kb, |s| s.on_accept);
    on_accept();
}

// ---------------------------------------------------------------------------
// The key preview: the bubble over the key under the finger, the way a phone
// keyboard shows what is typed while the key itself is covered.
// ---------------------------------------------------------------------------

fn preview_hide(kb: Keyboard) {
    widgets(kb).preview.hidden(true);
}

fn preview_show(kb: Keyboard, key: Obj, text: &str) {
    if text.is_empty() {
        return;
    }
    let (w, host) = st(kb, |s| (s.w, s.host));
    w.preview_label.text(text);
    w.preview.hidden(false);
    w.preview.move_foreground();
    w.preview.update_layout();
    let (pw, ph) = (w.preview.get_width(), w.preview.get_height());
    // Centred just above the key, clamped to the host so the outermost keys'
    // bubbles stay on screen.
    let c = key.coords();
    let hc = host.coords();
    let x = ((c.x1 + c.x2) / 2 - pw / 2 - hc.x1).min(host.get_width() - pw - 2).max(2);
    w.preview.pos(x, c.y1 - hc.y1 - ph - 6);
}

// ---------------------------------------------------------------------------
// Accented letters: holding a letter opens a strip of its accented forms
// above the key. The finger slides along it and letting go writes the lit
// one; it opens with the cell nearest the finger lit, so a hold and release
// without sliding writes the first form offered there.
// ---------------------------------------------------------------------------

/// While the strip is open, a slide along it must not scroll the page.
fn variant_hold(key: Obj, holding: bool) {
    key.scroll_chain_hor(!holding);
    key.scroll_chain_ver(!holding);
}

fn variants_close(kb: Keyboard) {
    let (w, btn) = st(kb, |s| {
        let btn = if s.variant_sel.is_some() { s.variant_btn } else { None };
        s.variant_btn = None;
        s.variant_sel = None;
        (s.w, btn)
    });
    w.variants.hidden(true);
    if let Some(b) = btn {
        variant_hold(b, false);
    }
}

fn variants_paint(kb: Keyboard) {
    let (w, count, sel) = st(kb, |s| (s.w, s.variant_count, s.variant_sel));
    let t = theme::theme();
    for i in 0..count {
        if Some(i) == sel {
            w.variant_cell[i].style_bg_color(t.accent, 0);
            w.variant_cell[i].style_bg_opa(OPA_COVER, 0);
            w.variant_label[i].style_text_color(WHITE, 0);
        } else {
            w.variant_cell[i].style_bg_opa(OPA_TRANSP, 0);
            w.variant_label[i].style_text_color(t.text_primary, 0);
        }
    }
}

fn variant_at(kb: Keyboard, x: i32) -> usize {
    let (w, count) = st(kb, |s| (s.w, s.variant_count));
    if count == 0 {
        return 0;
    }
    let first = w.variant_cell[0].coords();
    let last = w.variant_cell[count - 1].coords();
    variant_index(x, (first.x1, first.x2), last.x1, count)
}

fn variants_open(kb: Keyboard, key: Obj, cap: &str) {
    let mut chars = cap.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return };
    let forms: Vec<char> = kblayout::variants(c).chars().take(MAX_VARIANTS).collect();
    if forms.is_empty() {
        return;
    }
    let (w, host) = st(kb, |s| {
        s.variant_key = c;
        s.variant_count = forms.len();
        (s.w, s.host)
    });
    for i in 0..MAX_VARIANTS {
        if let Some(f) = forms.get(i) {
            w.variant_label[i].text(f.encode_utf8(&mut [0; 4]));
        }
        w.variant_cell[i].hidden(i >= forms.len());
    }

    preview_hide(kb);
    w.variants.hidden(false);
    w.variants.move_foreground();
    w.variants.update_layout();

    // The first cell over the key, the strip running on towards the middle of
    // the screen, the whole of it inside the host.
    let (sw, sh, cell_w) = (w.variants.get_width(), w.variants.get_height(), w.variant_cell[0].get_width());
    let c = key.coords();
    let hc = host.coords();
    let host_w = host.get_width();
    let key_x = (c.x1 + c.x2) / 2 - hc.x1;
    let x = if key_x < host_w / 2 { key_x - cell_w / 2 - VARIANT_PAD } else { key_x + cell_w / 2 + VARIANT_PAD - sw };
    w.variants.pos(x.min(host_w - sw - 2).max(2), c.y1 - hc.y1 - sh - 6);
    w.variants.update_layout();

    let sel = variant_at(kb, (c.x1 + c.x2) / 2);
    st(kb, |s| {
        s.variant_sel = Some(sel);
        s.variant_btn = Some(key);
        s.variant_swallow = true;
    });
    variant_hold(key, true);
    variants_paint(kb);
}

/// Everything a letter key does: its click, the bubble and the strip.
fn letter_event(kb: Keyboard, index: usize, e: Event) {
    let code = e.code();
    if !matches!(
        code,
        LV_EVENT_CLICKED | LV_EVENT_PRESSED | LV_EVENT_PRESSING | LV_EVENT_RELEASED | LV_EVENT_PRESS_LOST | LV_EVENT_LONG_PRESSED
    ) || !alive(kb)
    {
        return;
    }
    if code == LV_EVENT_CLICKED {
        letter_clicked(kb, index);
        return;
    }
    let (w, count, symbols) = st(kb, |s| (s.w, s.key_count, s.m.symbols));

    // The bubble: up on the press, away when the finger lifts or leaves.
    match code {
        LV_EVENT_PRESSED if index < count => preview_show(kb, w.letter_btn[index], &w.letter_label[index].get_text()),
        LV_EVENT_RELEASED | LV_EVENT_PRESS_LOST => preview_hide(kb),
        _ => {}
    }

    match code {
        LV_EVENT_PRESSED => st(kb, |s| s.variant_swallow = false), // a fresh press
        LV_EVENT_LONG_PRESSED => {
            if !symbols && index < count {
                variants_open(kb, w.letter_btn[index], &w.letter_label[index].get_text());
            }
        }
        _ => {
            if st(kb, |s| s.variant_sel).is_none() {
                return;
            }
            if code == LV_EVENT_PRESSING {
                if let Some(p) = pointer() {
                    let sel = variant_at(kb, p.x);
                    if st(kb, |s| s.variant_sel.replace(sel)) != Some(sel) {
                        variants_paint(kb);
                    }
                }
                return;
            }
            if code == LV_EVENT_RELEASED {
                let letter = st(kb, |s| kblayout::variants(s.variant_key).chars().nth(s.variant_sel.unwrap_or(0)));
                if let Some(l) = letter {
                    type_text(kb, l.encode_utf8(&mut [0; 4]));
                }
            }
            variants_close(kb); // RELEASED or PRESS_LOST
        }
    }
}

/// A kana pad key: a tap is the T9 handler's, which steps through the row.
/// A flick is followed while the finger is down, the bubble shows the kana
/// that letting go would write, and the release writes it; the click after a
/// written flick is then ignored.
fn kana_key_event(kb: Keyboard, k: usize, e: Event) {
    let code = e.code();
    if !matches!(code, LV_EVENT_CLICKED | LV_EVENT_PRESSED | LV_EVENT_PRESSING | LV_EVENT_RELEASED | LV_EVENT_PRESS_LOST)
        || !alive(kb)
    {
        return;
    }
    if code == LV_EVENT_CLICKED {
        t9_key(kb, k);
        return;
    }
    let point = pointer();
    let (px, py) = point.map_or((0, 0), |p| (p.x, p.y));
    if code == LV_EVENT_PRESSED {
        st(kb, |s| {
            s.flick_x = px;
            s.flick_y = py;
            s.flick_dir = Dir::Center;
            s.flick_consumed = false; // a fresh press, whatever the last one left
        });
        return;
    }
    let (fx, fy, last_dir, katakana, w) = st(kb, |s| (s.flick_x, s.flick_y, s.flick_dir, s.m.jp_mode.katakana(), s.w));
    let dir = if point.is_some() { kana::flick_dir(px - fx, py - fy, FLICK_THRESHOLD) } else { last_dir };
    let kana = kana::flick_step(k, dir, katakana);

    if code == LV_EVENT_PRESSING {
        if dir != last_dir {
            st(kb, |s| s.flick_dir = dir);
            match w.jp.and_then(|jp| jp.kp_btn[k]) {
                Some(btn) if dir != Dir::Center && !kana.is_empty() => preview_show(kb, btn, &kana),
                _ => preview_hide(kb),
            }
        }
        return;
    }

    // RELEASED, or PRESS_LOST when the finger left the key.
    preview_hide(kb);
    if dir == Dir::Center {
        return; // a tap
    }
    if code == LV_EVENT_RELEASED {
        st(kb, |s| s.flick_consumed = true); // the click after is the same gesture
    }
    if !kana.is_empty() {
        t9_commit(kb); // a kana still cycling on the keys is finished
        field_of(kb).ta_add_text(&kana);
        cand_refresh(kb);
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// A transparent flex container: a panel (column) or a row of keys.
fn make_flex(parent: Obj, w: i32, h: i32, gap: i32, flow: lv_flex_flow_t, main: lv_flex_align_t) -> Obj {
    let o = Obj::new_obj(parent);
    o.size(w, h);
    o.style_bg_opa(OPA_TRANSP, 0);
    o.style_border_width(0, 0);
    o.style_pad_all(0, 0);
    o.style_pad_gap(gap, 0);
    o.scrollable(false);
    o.flex_flow(flow);
    o.flex_align(main, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    o
}

fn make_panel(tray: Obj) -> Obj {
    make_flex(tray, lv::pct(100), lv::pct(100), 7, LV_FLEX_FLOW_COLUMN, LV_FLEX_ALIGN_SPACE_EVENLY)
}

fn make_row(parent: Obj, height: i32) -> Obj {
    make_flex(parent, lv::pct(100), height, 6, LV_FLEX_FLOW_ROW, LV_FLEX_ALIGN_CENTER)
}

/// A key `width` wide, or growing to fill its row when `width` is 0.
fn make_key(row: Obj, width: i32) -> Obj {
    let btn = Obj::button(row);
    if width > 0 {
        btn.size(width, lv::pct(100));
    } else {
        btn.height(lv::pct(100));
        btn.flex_grow(1);
    }
    btn.add_style(&STYLE_CARD, 0);
    btn.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED as u32);
    btn.style_radius(10, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(2, 0);
    btn.style_shadow_opa(OPA_20, 0);
    btn.style_shadow_color(BLACK, 0);
    btn.style_shadow_offset_y(1, 0);
    btn.style_pad_all(0, 0);
    btn
}

fn key_label_font(btn: Obj, f: Font) -> Obj {
    let label = Obj::label(btn);
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(f, 0);
    label.center();
    label
}

fn key_label(btn: Obj) -> Obj {
    key_label_font(btn, font::ui26())
}

fn key_icon(btn: Obj, glyph: &dyn ImageSrc) -> Obj {
    let icon = Obj::image(btn);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    icon.center();
    icon
}

/// Delete: tapped, or held to keep deleting.
fn make_delete(kb: Keyboard, row: Obj, width: i32) -> Obj {
    let btn = make_key(row, width);
    key_icon(btn, &ICON_DELETE);
    on_kb(btn, LV_EVENT_CLICKED, kb, delete_clicked);
    on_kb(btn, LV_EVENT_LONG_PRESSED_REPEAT, kb, delete_clicked);
    btn
}

/// The page's accent key, the same on every panel.
fn make_accept(kb: Keyboard, row: Obj, width: i32, accept: Accept) -> Obj {
    let btn = make_key(row, width);
    on_kb(btn, LV_EVENT_CLICKED, kb, accept_clicked);
    btn.style_bg_color(theme::theme().accent, 0);
    match accept {
        Accept::Icon(img) => {
            key_icon(btn, img).style_image_recolor(WHITE, 0);
        }
        Accept::Text(key) => {
            let label = key_label(btn);
            label.text(&tr(key));
            label.style_text_color(WHITE, 0);
        }
    }
    btn
}

/// A "123" key: tapped it switches the page, held it offers the layouts.
/// Returns its label.
fn make_mode_key(kb: Keyboard, row: Obj, width: i32, clicked: fn(Keyboard)) -> Obj {
    let btn = make_key(row, width);
    on_kb(btn, LV_EVENT_CLICKED, kb, clicked);
    btn.on(LV_EVENT_LONG_PRESSED, move |e| {
        if alive(kb) {
            layouts_menu(kb, e.current_target());
        }
    });
    key_label(btn)
}

/// A key of the kana pad: the first kana of its row on the cap.
fn make_kana_key(kb: Keyboard, row: Obj, width: i32, k: usize) -> (Obj, Obj) {
    let btn = make_key(row, width);
    btn.on(LV_EVENT_ALL, move |e| kana_key_event(kb, k, e));
    // The punctuation key is half a key wide and carries two marks.
    let label = key_label_font(btn, if k == KEY_PUNCT { font::ui20() } else { font::ui26() });
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    if k == KEY_PUNCT {
        label.style_translate_x(PUNCT_SHIFT, 0); // moves the ink, not the layout
    }
    (btn, label)
}

/// The Japanese parts: the mode key on the QWERTY rows, the kana pad and the
/// candidate strip.
fn build_japanese(kb: Keyboard) {
    let (w, geo, host, accept) = st(kb, |s| (s.w, s.geo, s.host, s.accept));
    let Geometry { width, height, row_h, key_w } = geo;

    // The mode key sits right after "123": hiragana / katakana / Latin.
    let jp_btn = make_key(w.qwerty_row4, key_w + 14);
    on_kb(jp_btn, LV_EVENT_CLICKED, kb, jp_mode_clicked);
    let jp_label = key_label(jp_btn);
    jp_btn.move_to_index(1);

    // The ten-key layout of a Japanese phone, the controls inside the grid so
    // the kana keys get the room:
    //
    //     a     ka    sa    <-
    //     ta    na    ha    123
    //     ma    ya    ra    space
    //   marks   wa   [mode][punct]  accept
    let kpad = make_panel(w.tray);
    let kp_w = (width - 16 - 3 * 6) / 4;
    let kp_half = (kp_w - 6) / 2;
    let mut kp_btn = [None; KP_KEYS];
    let mut kp_label = [None; KP_KEYS];
    let mut kana_key = |row: Obj, width: i32, k: usize| {
        let (b, l) = make_kana_key(kb, row, width, k);
        kp_btn[k] = Some(b);
        kp_label[k] = Some(l);
    };
    for r in 0..3 {
        let prow = make_row(kpad, row_h);
        for c in 0..3 {
            kana_key(prow, kp_w, r * 3 + c);
        }
        match r {
            0 => {
                make_delete(kb, prow, kp_w);
            }
            // Letters <-> numbers, as on the T9 panel; held, it offers the layouts.
            1 => make_mode_key(kb, prow, kp_w, t9_mode).text("123"),
            _ => {
                let space = make_key(prow, kp_w);
                on_kb(space, LV_EVENT_CLICKED, kb, t9_space);
                key_label(space).text("空白"); // "space", as on a Japanese phone
            }
        }
    }
    let prow4 = make_row(kpad, row_h);
    // The voiced / half-voiced / small form of the kana before the caret.
    let mark = make_key(prow4, kp_w);
    on_kb(mark, LV_EVENT_CLICKED, kb, t9_mark);
    let mark_row = make_flex(mark, SIZE_CONTENT, SIZE_CONTENT, 0, LV_FLEX_FLOW_ROW, LV_FLEX_ALIGN_CENTER);
    mark_row.clickable(false); // the press belongs to the key
    mark_row.center();
    for (i, part) in ["゛", "小", "゜"].into_iter().enumerate() {
        let l = Obj::label(mark_row);
        l.add_style(&STYLE_TEXT, 0);
        l.style_text_font(font::ui26(), 0);
        l.text(part);
        if i == 0 {
            l.style_translate_x(MARK_SHIFT_DAKUTEN, 0); // moves the ink, not the layout
        }
        if i == 1 {
            l.style_pad_left(MARK_GAP_BEFORE, 0);
            l.style_pad_right(MARK_GAP_AFTER, 0);
        }
    }
    kana_key(prow4, kp_w, KEY_WA);
    let kp_jp = make_key(prow4, kp_half);
    on_kb(kp_jp, LV_EVENT_CLICKED, kb, jp_mode_clicked);
    let kp_jp_label = key_label(kp_jp);
    kana_key(prow4, kp_half, KEY_PUNCT);
    let kp_accept_btn = make_accept(kb, prow4, kp_w, accept);

    // The kanji candidates: a strip standing on the tray, in the host page so
    // the keys keep their size. Buttons as wide as their text in a row that
    // scrolls sideways; the page key stays at the right end, out of the row.
    let cand_bar = Obj::new_obj(host);
    cand_bar.size(width, row_h);
    cand_bar.align(LV_ALIGN_BOTTOM_MID, 0, -height);
    cand_bar.style_bg_color(tray_color(), 0);
    cand_bar.style_bg_opa(OPA_COVER, 0);
    cand_bar.style_border_width(0, 0);
    cand_bar.style_radius(0, 0);
    cand_bar.style_pad_all(6, 0);
    cand_bar.scrollable(false);

    let next_w = key_w + 14;
    let cand_next_btn = make_key(cand_bar, next_w);
    on_kb(cand_next_btn, LV_EVENT_CLICKED, kb, cand_next);
    cand_next_btn.align(LV_ALIGN_RIGHT_MID, 0, 0);
    key_label(cand_next_btn).text(">");

    let cand_list = Obj::new_obj(cand_bar);
    cand_list.size(width - 12 - next_w - 6, lv::pct(100));
    cand_list.align(LV_ALIGN_LEFT_MID, 0, 0);
    cand_list.style_bg_opa(OPA_TRANSP, 0);
    cand_list.style_border_width(0, 0);
    cand_list.style_pad_all(0, 0);
    cand_list.style_pad_gap(6, 0);
    cand_list.flex_flow(LV_FLEX_FLOW_ROW);
    cand_list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    cand_list.scroll_dir(LV_DIR_HOR);
    cand_list.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    let cand_btn: [Obj; CAND_PAGE] = std::array::from_fn(|i| {
        let b = make_key(cand_list, key_w);
        b.on(LV_EVENT_CLICKED, move |_| {
            if alive(kb) {
                cand_pick(kb, i)
            }
        });
        b.width(SIZE_CONTENT);
        unsafe { lv_obj_set_style_min_width(b.raw(), key_w, 0) };
        b.style_pad_hor(14, 0);
        b
    });
    let cand_label = cand_btn.map(key_label);

    let jp = JpWidgets {
        jp_btn,
        jp_label,
        kpad,
        kp_btn,
        kp_label,
        kp_jp_label,
        kp_accept_btn,
        cand_bar,
        cand_list,
        cand_next: cand_next_btn,
        cand_btn,
        cand_label,
    };
    st(kb, |s| s.w.jp = Some(jp));
    cand_hide(kb);
}

fn japanese_ensure(kb: Keyboard) {
    if widgets(kb).jp.is_none() {
        build_japanese(kb);
    }
}

/// The bubble and the strip: a raised card.
fn popup_style(o: Obj) {
    o.add_style(&STYLE_CARD, 0);
    o.style_radius(12, 0);
    o.style_border_width(0, 0);
    o.style_shadow_width(14, 0);
    o.style_shadow_opa(OPA_30, 0);
    o.style_shadow_color(BLACK, 0);
    o.style_shadow_offset_y(3, 0);
}

/// Builds a keyboard `height` tall, bottom-aligned inside `parent` (a screen
/// or any container: the bubble is placed on the parent so it can overhang
/// the top row). `field` is the textarea the keys type into, `accept` what
/// the accent key shows, `on_accept` what pressing it does.
pub fn create(parent: Obj, width: i32, height: i32, field: Obj, accept: Accept, on_accept: fn()) -> Keyboard {
    let kb = Keyboard(KBS.with(|v| v.len()));

    let tray = Obj::new_obj(parent);
    tray.size(width, height);
    tray.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    tray.style_bg_color(tray_color(), 0);
    tray.style_bg_opa(OPA_COVER, 0);
    tray.style_border_width(0, 0);
    tray.style_radius(0, 0);
    tray.style_pad_all(8, 0);
    tray.style_pad_gap(7, 0);
    tray.scrollable(false);
    tray.flex_flow(LV_FLEX_FLOW_COLUMN);
    tray.flex_align(LV_FLEX_ALIGN_SPACE_EVENLY, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let row_h = (height - 16 - 3 * 7) / 4;
    let key_w = (width - 16 - 9 * 6) / 10;

    // --- the QWERTY panel ---
    // The letter keys are made once, as many as the widest alphabet needs, and
    // every one grows to fill its row: twelve Cyrillic keys and ten Latin ones
    // come out at the widths their rows allow, with nothing to compute.
    let qwerty = make_panel(tray);
    let rows = [make_row(qwerty, row_h), make_row(qwerty, row_h), make_row(qwerty, row_h)];
    let shift_btn = make_key(rows[2], key_w + 14);
    on_kb(shift_btn, LV_EVENT_CLICKED, kb, shift_clicked);
    let shift_icon = key_icon(shift_btn, &ICON_SHIFT);
    let letter_btn: [Obj; MAX_KEYS] = std::array::from_fn(|i| {
        let b = make_key(rows[0], 0);
        b.on(LV_EVENT_ALL, move |e| letter_event(kb, i, e));
        b
    });
    let letter_label = letter_btn.map(key_label);
    let delete_btn = make_delete(kb, rows[2], key_w + 14);

    let qwerty_row4 = make_row(qwerty, row_h);
    let mode_label = make_mode_key(kb, qwerty_row4, 84, mode_clicked);
    let space = make_key(qwerty_row4, 0); // grows
    on_kb(space, LV_EVENT_CLICKED, kb, space_clicked);
    key_icon(space, &ICON_SPACE);
    let accept_btn = make_accept(kb, qwerty_row4, 84, accept);

    // --- the T9 panel ---
    // Four rows like the QWERTY: 1-2-3 / 4-5-6 / 7-8-9 / mode, shift, space,
    // delete, accept. In number mode the digit is the first step of its key's
    // cycle; in letter mode punctuation lives on the 1.
    let t9 = make_panel(tray);
    let t9_key_w = (width - 16 - 2 * 6) / 3;
    let t9_rows = [make_row(t9, row_h), make_row(t9, row_h), make_row(t9, row_h)];
    let t9_label: [Obj; T9_KEYS] = std::array::from_fn(|k| {
        let btn = make_key(t9_rows[k / 3], t9_key_w);
        btn.on(LV_EVENT_CLICKED, move |_| {
            if alive(kb) {
                t9_key(kb, k)
            }
        });
        let l = key_label_font(btn, font::ui20());
        l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        l
    });
    let t9_row4 = make_row(t9, row_h);
    let t9_mode_label = make_mode_key(kb, t9_row4, 84, t9_mode); // always first
    let t9_shift_btn = make_key(t9_row4, key_w + 14);
    on_kb(t9_shift_btn, LV_EVENT_CLICKED, kb, t9_shift);
    let t9_shift_icon = key_icon(t9_shift_btn, &ICON_SHIFT);
    let t9_space_btn = make_key(t9_row4, 0); // grows
    on_kb(t9_space_btn, LV_EVENT_CLICKED, kb, t9_space);
    key_icon(t9_space_btn, &ICON_SPACE);
    make_delete(kb, t9_row4, key_w + 14);
    let t9_accept_btn = make_accept(kb, t9_row4, 84, accept);

    // The pause that commits a multitap character; paused until something is typed.
    let t9_timer = Timer::raw(t9_timer_cb, T9_COMMIT_MS, kb.0 as *mut c_void);
    t9_timer.pause();

    // --- the bubble, on the page itself so it can overhang the top row ---
    let preview = Obj::new_obj(parent);
    preview.size(key_w + 22, row_h + 12);
    popup_style(preview);
    preview.style_pad_all(0, 0);
    preview.scrollable(false);
    preview.clickable(false);
    preview.hidden(true);
    let preview_label = key_label_font(preview, font::ui32());

    // --- the accented-letter strip, in the bubble's style: one cell per
    // letter, as wide as a key ---
    let variants = Obj::new_obj(parent);
    variants.size(SIZE_CONTENT, row_h + 12);
    popup_style(variants);
    variants.style_pad_all(VARIANT_PAD, 0);
    variants.style_pad_gap(VARIANT_PAD, 0);
    variants.flex_flow(LV_FLEX_FLOW_ROW);
    variants.scrollable(false);
    variants.clickable(false);
    variants.hidden(true);
    let variant_cell: [Obj; MAX_VARIANTS] = std::array::from_fn(|_| {
        let cell = Obj::new_obj(variants);
        cell.size(key_w, lv::pct(100));
        cell.style_radius(8, 0);
        cell.style_border_width(0, 0);
        cell.style_bg_opa(OPA_TRANSP, 0);
        cell.style_pad_all(0, 0);
        cell.scrollable(false);
        cell.clickable(false);
        cell
    });
    let variant_label = variant_cell.map(|c| key_label_font(c, font::ui28()));

    let w = Widgets {
        tray,
        qwerty,
        t9,
        rows,
        letter_btn,
        letter_label,
        delete_btn,
        shift_btn,
        shift_icon,
        mode_label,
        accept_btn,
        qwerty_row4,
        t9_label,
        t9_mode_label,
        t9_shift_btn,
        t9_shift_icon,
        t9_accept_btn,
        t9_timer,
        preview,
        preview_label,
        variants,
        variant_cell,
        variant_label,
        jp: None,
    };
    let state = KbState {
        alive: true,
        w,
        field,
        host: parent,
        geo: Geometry { width, height, row_h, key_w },
        accept,
        on_accept,
        m: Mode::new(default_layout()),
        key_row: [0; MAX_KEYS],
        key_col: [0; MAX_KEYS],
        key_count: 0,
        t9_last_key: None,
        t9_tap: 0,
        variant_key: ' ',
        variant_count: 0,
        variant_btn: None,
        variant_sel: None,
        variant_swallow: false,
        kana: Kana::default(),
        kana_cursor: 0,
        flick_x: 0,
        flick_y: 0,
        flick_dir: Dir::Center,
        flick_consumed: false,
        cand_hit: None,
        cand_reading: String::new(),
        cand_chars: 0,
        cand_page: 0,
        mode_long_pressed: false,
        shift_tap_ms: 0,
    };
    KBS.with(|v| {
        debug_assert_eq!(v.len(), kb.0);
        v.push(state)
    });
    register_refresh();
    apply_layout(kb);

    // Gone with its tray: nothing may reach the objects afterwards.
    tray.on(LV_EVENT_DELETE, move |_| {
        let timer = st(kb, |s| std::mem::replace(&mut s.alive, false).then_some(s.w.t9_timer));
        if let Some(t) = timer {
            t.delete();
        }
    });
    // Leaving the page puts the alphabet back to the default: a layout picked
    // from "123" lasts as long as the typing that asked for it, even on pages
    // that keep their text between visits.
    if let Some(screen) = Obj::from_raw(unsafe { lv_obj_get_screen(tray.raw()) }) {
        on_kb(screen, LV_EVENT_SCREEN_UNLOADED, kb, screen_left);
    }
    kb
}

/// The accent bits, the tray and every caret re-read the palette after a
/// theme or colour switch.
fn refresh_theme() {
    let t = theme::theme();
    for kb in alive_kbs() {
        let w = widgets(kb);
        w.accept_btn.style_bg_color(t.accent, 0);
        w.t9_accept_btn.style_bg_color(t.accent, 0);
        w.tray.style_bg_color(tray_color(), 0);
        w.tray.style_bg_opa(OPA_COVER, 0);
        if let Some(jp) = w.jp {
            jp.kp_accept_btn.style_bg_color(t.accent, 0);
            jp.cand_bar.style_bg_color(tray_color(), 0);
        }
        refresh_caps(kb);
    }
    for f in CARETS.with(|v| v.clone()) {
        style_caret(f);
    }
}

// ---------------------------------------------------------------------------
// The public calls
// ---------------------------------------------------------------------------

/// The tray itself (for aligning, moving to the foreground...).
pub fn obj(kb: Keyboard) -> Obj {
    widgets(kb).tray
}

pub fn set_visible(kb: Keyboard, visible: bool) {
    if !alive(kb) {
        return;
    }
    widgets(kb).tray.hidden(!visible);
    if visible {
        cand_refresh(kb);
    } else {
        cand_hide(kb);
        preview_hide(kb);
        variants_close(kb);
    }
}

pub fn is_visible(kb: Keyboard) -> bool {
    alive(kb) && !widgets(kb).tray.is_hidden()
}

/// Points the keys at another textarea.
pub fn set_field(kb: Keyboard, field: Obj) {
    if !alive(kb) {
        return;
    }
    st(kb, |s| {
        s.field = field;
        s.kana.reset(); // the waiting letters were in the other field
    });
    apply_layout(kb); // a password is typed as Latin: no mode key, no "-" key
}

/// Back to lower case letters, no shift, the default alphabet -- what a
/// freshly opened page wants.
pub fn reset(kb: Keyboard) {
    if !alive(kb) {
        return;
    }
    let default = default_layout();
    let timer = st(kb, |s| {
        s.m = Mode::new(default);
        s.t9_last_key = None;
        s.t9_tap = 0;
        s.kana.reset();
        s.w.t9_timer
    });
    timer.pause();
    apply_layout(kb);
}

/// Rereads [other] keyboard_t9 and shows the right panel on every keyboard.
/// Call when the setting changes.
pub fn refresh_type() {
    for kb in alive_kbs() {
        show_panel(kb);
        reset(kb);
    }
}

/// The same for the alphabets: every keyboard goes to the default, not only
/// those whose layout left the list -- moving another layout to the top is a
/// change of default even though nothing left. Pages build their keyboards
/// once, so the list has to be walked rather than wait for a rebuild.
pub fn refresh_layout() {
    let now = default_layout();
    for kb in alive_kbs() {
        st(kb, |s| {
            s.m.layout = now;
            s.kana.reset();
        });
        apply_layout(kb);
    }
}

// ---------------------------------------------------------------------------
// Carets
// ---------------------------------------------------------------------------

/// The caret is the left border of the CURSOR part, not a block: three pixels
/// of accent, like a system text field's cursor.
const CARET_WIDTH: i32 = 3;
const CARET_BLINK_MS: u32 = 900; // a calm blink

/// Both selectors: LVGL's theme styles CURSOR|FOCUSED and would otherwise put
/// its thin default caret back the moment the field is touched.
fn cursor_sels() -> [u32; 2] {
    [LV_PART_CURSOR as u32, LV_PART_CURSOR as u32 | LV_STATE_FOCUSED as u32]
}

fn caret_set_blink(field: Obj, ms: u32) {
    for sel in cursor_sels() {
        field.style_anim_duration(ms, sel);
    }
    // The textarea reads the blink time only when it starts the blink, which
    // it does when its label's style changes: telling the label so makes the
    // new time count now. 0 is a steady caret with no animation.
    if field.check_type(&raw const lv_textarea_class) {
        if let Some(label) = Obj::from_raw(unsafe { lv_textarea_get_label(field.raw()) }) {
            label.send_event(LV_EVENT_STYLE_CHANGED, std::ptr::null_mut());
        }
    }
}

/// A caret out of sight stops blinking until it is back (animpark).
fn caret_park(field: Obj) {
    caret_set_blink(field, 0);
}

fn caret_unpark(field: Obj) {
    caret_set_blink(field, CARET_BLINK_MS);
}

/// The caret every text field wears: accent coloured, a little thicker than
/// LVGL's hairline, blinking.
pub fn style_caret(field: Obj) {
    // Remembered, so the caret is repainted when the accent changes.
    if !CARETS.with(|v| v.contains(&field)) {
        CARETS.with(|v| v.push(field));
        field.on(LV_EVENT_DELETE, move |_| CARETS.with(|v| v.retain(|&f| f != field)));
        register_refresh();
    }
    let accent = theme::theme().accent;
    // Styled again at every theme change: a parked caret stays parked.
    let blink = if animpark::is_parked(field) { 0 } else { CARET_BLINK_MS };
    for sel in cursor_sels() {
        field.style_bg_opa(OPA_TRANSP, sel);
        field.style_border_side(LV_BORDER_SIDE_LEFT, sel);
        field.style_border_color(accent, sel);
        field.style_border_opa(OPA_COVER, sel);
        field.style_border_width(CARET_WIDTH, sel);
        field.style_anim_duration(blink, sel);
    }
    animpark::watch(field, caret_park, caret_unpark);
}

/// Turns a field's caret on or off. Needed where there are two fields: LVGL
/// blinks every textarea's caret from the moment it exists, and two carets
/// blinking together do not say which field is being typed into.
pub fn show_caret(field: Obj, on: bool) {
    for sel in cursor_sels() {
        field.style_border_opa(if on { OPA_COVER } else { OPA_TRANSP }, sel);
    }
}

// ---------------------------------------------------------------------------
// Password bullets
//
// MiSans gives U+2022 -- the bullet LVGL draws for each character -- the width
// of an ideograph: at 24 px a 7 px dot every 24, a row of scattered dots
// rather than a hidden word. Negative letter spacing (-10) brings the pitch to
// 14, the proportions of a system password field. It applies only while the
// bullets show: the same style would squeeze the placeholder, the plain text
// shown by the eye button and the character left readable after typing.
// ---------------------------------------------------------------------------

const PASSWORD_LETTER_SPACE: i32 = -10;

/// The matching caret shift. LVGL puts the caret at the next character's pitch
/// minus its own border, which with a bullet (a 7 px dot centred in a 24 px
/// advance) lands in the middle of the previous bullet's ink. The gap's centre
/// is at -spacing/2, and the CURSOR part's left padding is the only lever that
/// moves the caret; -CARET_WIDTH+1 centres the three-pixel strip, not its edge.
const PASSWORD_CARET_PAD: i32 = PASSWORD_LETTER_SPACE / 2 - CARET_WIDTH + 1;

/// Call when a field's password mode is changed from outside (the eye
/// button): the tracking applies only while the bullets are shown.
pub fn refresh_password(field: Obj) {
    let dots = field.ta_get_password_mode() && !field.ta_get_text().is_empty();
    field.style_text_letter_space(if dots { PASSWORD_LETTER_SPACE } else { 0 }, 0);
    for sel in cursor_sels() {
        field.style_pad_left(if dots { PASSWORD_CARET_PAD } else { 0 }, sel);
    }
    // A password is typed as Latin: the keyboard in front of it follows.
    for kb in alive_kbs() {
        if field_of(kb) == field {
            apply_layout(kb); // no mode key and no "-" key for a password
        }
    }
}

/// Puts a field into password mode (the last character readable for
/// `show_ms`, zero for never) with the right tracking.
pub fn style_password(field: Obj, show_ms: u32) {
    field.ta_password_mode(true);
    unsafe { lv_textarea_set_password_show_time(field.raw(), show_ms) };
    // The field goes between empty and not on every key, which is where the
    // spacing has to be switched.
    field.on(LV_EVENT_VALUE_CHANGED, |e| refresh_password(e.current_target()));
    refresh_password(field);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, W};

    #[test]
    fn rows_and_caps() {
        let mut m = Mode::new(Layout::English);
        assert_eq!(m.row_len(0), 10);
        assert_eq!(m.key_text(0, 0), "q");
        m.shift = true;
        assert_eq!(m.key_text(0, 0), "Q");
        assert_eq!(m.key_text(9, 0), "");
        assert_eq!(m.key_text(0, 99), "");
        m.symbols = true;
        assert_eq!((m.row_len(0), m.row_len(1), m.row_len(2)), (10, 9, 7));
        assert_eq!(m.key_text(1, 0), "-");
        m.symbols2 = true;
        assert_eq!(m.key_text(0, 0), "[");

        // The Japanese "-" is the long-vowel mark while romaji is typed, and
        // is not there at all in Latin mode or in a password.
        let mut j = Mode::new(Layout::Japanese);
        let last = j.row_len(2) - 1;
        assert_eq!(j.key_text(2, last), "-");
        assert_eq!(j.key_cap(2, last), "ー");
        j.jp_mode = JpMode::Latin;
        assert_eq!(j.row_len(2), last);
        j.jp_mode = JpMode::Hiragana;
        j.password = true;
        assert_eq!(j.row_len(2), last);
        assert!(!j.romaji_active());
        assert_eq!(JpMode::Latin.next(), JpMode::Hiragana);
    }

    #[test]
    fn t9_tables() {
        let mut m = Mode::new(Layout::English);
        assert_eq!(m.t9_len(1), Layout::English.t9_len(1));
        m.t9_numbers = true;
        assert_eq!(m.t9_len(0), 5);
        assert_eq!(m.t9_step(0, 1), ".");
        assert_eq!(m.t9_cap(0), "1\n.,:;");
        assert_eq!(m.t9_cap(8), "9\n0");
        m.symbols2 = true;
        assert_eq!(m.t9_step(8, 2), "`");
        assert_eq!(m.t9_len(9), 0);
        // Every mark of the first symbol page is somewhere on the keypad.
        for c in SYM_ROWS.concat().chars() {
            assert!(T9_NUM.iter().any(|k| k.contains(c)), "{c}");
        }
        let j = Mode::new(Layout::Japanese);
        assert!(j.t9_kana());
        assert_eq!(j.t9_step(1, 0), "か");
    }

    #[test]
    fn panels() {
        let mut m = Mode::new(Layout::English);
        assert_eq!(m.panel(false, false), Panel::Qwerty);
        assert_eq!(m.panel(true, false), Panel::T9);
        m.layout = Layout::Japanese;
        assert_eq!(m.panel(true, true), Panel::KanaPad);
        m.password = true;
        assert_eq!(m.panel(true, true), Panel::Qwerty);
        m.password = false;
        m.jp_mode = JpMode::Latin;
        assert_eq!(m.panel(true, true), Panel::Qwerty);
        m.t9_numbers = true;
        assert_eq!(m.panel(true, true), Panel::T9);
    }

    #[test]
    fn shift_taps() {
        assert_eq!(shift_tap(false, false, 0, 1000), (true, false));
        assert_eq!(shift_tap(true, false, 1000, 1200), (true, true)); // fast: caps lock
        assert_eq!(shift_tap(true, false, 1000, 2000), (false, false)); // slow: off
        assert_eq!(shift_tap(true, true, 0, 5000), (false, false)); // out of caps lock
        assert_eq!(shift_tap(true, false, u32::MAX - 10, 100), (true, true)); // across the wrap
    }

    #[test]
    fn variant_cells() {
        // Cells 40 wide with 6 between: 0..39, 46..85, 92..131.
        assert_eq!(variant_index(-5, (0, 39), 92, 3), 0);
        assert_eq!(variant_index(50, (0, 39), 92, 3), 1);
        assert_eq!(variant_index(500, (0, 39), 92, 3), 2);
        assert_eq!(variant_index(10, (0, 39), 0, 0), 0);
    }

    static ACCEPTED: Ui<bool> = Ui::new(false);
    fn accepted() {
        ACCEPTED.set(true);
    }

    fn key_of(kb: Keyboard, text: &str) -> usize {
        let m = mode(kb);
        let (rows, cols, count) = st(kb, |s| (s.key_row, s.key_col, s.key_count));
        (0..count).find(|&i| m.key_text(rows[i] as usize, cols[i] as usize) == text).expect(text)
    }

    #[test]
    fn types_into_a_field() {
        with_lvgl(|| {
            let scr = Obj::screen();
            unsafe { lv_screen_load(scr.raw()) };
            let ta = Obj::textarea(scr);
            ta.ta_one_line(true);
            style_caret(ta);
            let kb = create(scr, W, 316, ta, Accept::Text("ok"), accepted);
            assert!(is_visible(kb));
            assert_eq!(obj(kb).parent(), Some(scr));
            layout_pick(kb, Layout::English);

            letter_clicked(kb, key_of(kb, "h"));
            letter_clicked(kb, key_of(kb, "i"));
            assert_eq!(ta.ta_get_text(), "hi");
            shift_clicked(kb);
            letter_clicked(kb, key_of(kb, "A"));
            assert!(!st(kb, |s| s.m.shift), "one-shot shift spent");
            space_clicked(kb);
            delete_clicked(kb);
            assert_eq!(ta.ta_get_text(), "hiA");

            // Symbols, and back.
            mode_clicked(kb);
            letter_clicked(kb, key_of(kb, "1"));
            mode_clicked(kb);
            assert_eq!(ta.ta_get_text(), "hiA1");

            // Multitap: the second tap replaces the first.
            ta.ta_text("");
            t9_key(kb, 1);
            t9_key(kb, 1);
            assert_eq!(ta.ta_get_text(), Layout::English.t9_letter(1, 1, false).unwrap().to_string());
            t9_commit(kb);
            t9_key(kb, 1);
            assert_eq!(ta.ta_get_text().chars().count(), 2);

            // Romaji into kana, and the mark key.
            ta.ta_text("");
            layout_pick(kb, Layout::Japanese);
            assert!(widgets(kb).jp.is_some());
            letter_clicked(kb, key_of(kb, "k"));
            assert_eq!(ta.ta_get_text(), "k");
            letter_clicked(kb, key_of(kb, "a"));
            assert_eq!(ta.ta_get_text(), "か");
            t9_mark(kb);
            assert_eq!(ta.ta_get_text(), "が");
            letter_clicked(kb, key_of(kb, "n"));
            accept_clicked(kb);
            assert_eq!(ta.ta_get_text(), "がん");
            assert!(ACCEPTED.get());

            // A password is typed as Latin.
            style_password(ta, 0);
            assert_eq!(mode(kb).jp_now(), JpMode::Latin);
            ta.ta_password_mode(false);
            refresh_password(ta);

            reset(kb);
            assert!(!st(kb, |s| s.m.symbols || s.m.shift));
            set_visible(kb, false);
            assert!(!is_visible(kb));
            set_visible(kb, true);
            assert!(is_visible(kb));
            refresh_layout();
            refresh_type();
            refresh_theme();
            show_caret(ta, false);

            // Leaving the page, then the page going away.
            let other = Obj::screen();
            unsafe { lv_screen_load(other.raw()) };
            scr.delete();
            assert!(!alive(kb));
            assert!(!is_visible(kb));
            refresh_theme(); // skips the dead one
        });
    }
}
