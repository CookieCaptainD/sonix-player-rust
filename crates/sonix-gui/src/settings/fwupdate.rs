//! The "Update firmware" card (fwupdate.c): from the internet (ota) or from
//! the card (firmware), over a dimmed page.
//!
//!   choice      Via internet / From SD / Cancel
//!   internet    checking -> the newest release, its notes and an Update
//!               button, or why there is none -> the download with a progress
//!               bar -> recovery, exactly as from the card
//!   from SD     the file on the card, or a notice that there is none
//!
//! The screen stays on while the card is open.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, OPA_40, OPA_60, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::theme::{self, STYLE_CARD, STYLE_SWITCH, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::ota::{self, Outcome};
use sonix_system::device::{firmware, power, sysinfo};
use sonix_system::log_info;

const CARD_W: i32 = 420;
const BUTTON_H: i32 = 64;
const BUTTONS: usize = 3;
const POLL_MS: u32 = 200;
/// The title while a release is shown, downloaded and installed.
const PRODUCT_NAME: &str = "Sonix Player";
/// The notes scroll inside the card past this share of the screen height.
const NOTES_MAX_PERCENT: i32 = 40;
/// Between "Installing..." being drawn and the screen fading out.
const INSTALL_DELAY_MS: u32 = 600;
/// Space above a heading, and above whatever follows a blank line.
const NOTES_GAP: i32 = 10;
const BULLET_INDENT: i32 = 18;
/// Where bold text starts or stops in inline_text's output.
const BOLD_MARK: char = '\x01';

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    None,
    Check,
    Download,
}

#[derive(Clone, Copy)]
struct W {
    veil: Obj,
    title: Obj,
    message: Obj,
    notes_box: Obj,
    notes_content: Obj,
    bar: Obj,
    buttons: [Obj; BUTTONS],
    labels: [Obj; BUTTONS],
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static ACTIONS: Ui<[Option<fn()>; BUTTONS]> = Ui::new([None; BUTTONS]);
static NOTES_MAX_H: Ui<i32> = Ui::new(0);
static POLL: Ui<Option<Timer>> = Ui::new(None);
static HOLDING_SCREEN: Ui<bool> = Ui::new(false);
static PHASE: Ui<Phase> = Ui::new(Phase::None);

/// The card is a dialog, not a page; kept for the settings pages' contract.
pub fn screen() -> Option<Obj> {
    None
}

/// Built on first use (show).
pub fn init(_cfg: &GuiConfig) {}

fn w() -> W {
    WIDGETS.get().expect("fwupdate card built")
}

// ---------------------------------------------------------------------------
// the card
// ---------------------------------------------------------------------------

fn build() -> W {
    let top = lv::layer_top();
    let (screen_w, screen_h) = (top.get_width(), top.get_height());

    let veil = Obj::new_obj(top);
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.hidden(true);
    // Taps on the dimmed page are swallowed: every state has its own way out.
    veil.on(LV_EVENT_CLICKED, |_| {});

    let card = Obj::new_obj(veil);
    card.width(CARD_W.min(screen_w - 40));
    card.height(SIZE_CONTENT);
    card.center();
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(18, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(22, 0);
    card.style_pad_gap(14, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let title = Obj::label(card);
    title.long_mode(LV_LABEL_LONG_MODE_WRAP);
    title.width(lv::pct(100));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui26(), 0);
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);

    let message = Obj::label(card);
    message.long_mode(LV_LABEL_LONG_MODE_WRAP);
    message.width(lv::pct(100));
    message.add_style(&STYLE_TEXT_DIM, 0);
    message.style_text_font(font::ui22(), 0);
    message.style_text_align(LV_TEXT_ALIGN_CENTER, 0);

    // A fixed height, set in fit_notes(): with SIZE_CONTENT the box is measured
    // with its scroll offset, and dragging past the end shrinks the card.
    let notes_max_h = screen_h * NOTES_MAX_PERCENT / 100;
    NOTES_MAX_H.set(notes_max_h);
    let notes_box = Obj::new_obj(card);
    notes_box.width(lv::pct(100));
    notes_box.height(notes_max_h);
    unsafe { lv_obj_set_scroll_elastic(notes_box.raw(), false) };
    notes_box.style_bg_opa(0, 0);
    notes_box.style_border_width(0, 0);
    notes_box.style_pad_all(0, 0);
    notes_box.scroll_dir(LV_DIR_VER);

    let notes_content = Obj::new_obj(notes_box);
    notes_content.width(lv::pct(100));
    notes_content.height(SIZE_CONTENT);
    notes_content.style_bg_opa(0, 0);
    notes_content.style_border_width(0, 0);
    notes_content.style_pad_all(0, 0);
    notes_content.style_pad_row(2, 0);
    notes_content.clickable(false);
    notes_content.scrollable(false);
    notes_content.flex_flow(LV_FLEX_FLOW_COLUMN);

    let bar = Obj::bar(card);
    bar.width(lv::pct(100));
    bar.height(12);
    bar.bar_range(0, 1000);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    bar.style_bg_opa(OPA_40, LV_PART_MAIN);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);

    let column = Obj::new_obj(card);
    column.width(lv::pct(100));
    column.height(SIZE_CONTENT);
    column.style_bg_opa(0, 0);
    column.style_border_width(0, 0);
    column.style_pad_all(0, 0);
    column.style_pad_gap(12, 0);
    column.scrollable(false);
    column.flex_flow(LV_FLEX_FLOW_COLUMN);

    let mk = |i: usize| {
        let b = Obj::button(column);
        b.width(lv::pct(100));
        b.height(BUTTON_H);
        b.style_radius(12, 0);
        b.style_border_width(0, 0);
        b.style_shadow_width(0, 0);
        b.on(LV_EVENT_CLICKED, move |_| {
            if let Some(f) = ACTIONS.get()[i] {
                f();
            }
        });
        let l = Obj::label(b);
        l.style_text_font(font::ui24(), 0);
        l.center();
        (b, l)
    };
    let made = [mk(0), mk(1), mk(2)];
    let w = W {
        veil,
        title,
        message,
        notes_box,
        notes_content,
        bar,
        buttons: made.map(|m| m.0),
        labels: made.map(|m| m.1),
    };
    WIDGETS.set(Some(w));
    w
}

/// Button `i` with the text of `key`, the accent fill or the neutral one.
fn set_button(i: usize, key: &str, accent: bool, action: fn()) {
    let w = w();
    let b = w.buttons[i];
    b.remove_style(Some(&STYLE_SWITCH), 0);
    b.remove_local_prop(lv::prop::BG_COLOR, 0);
    b.remove_local_prop(lv::prop::BG_OPA, 0);
    if accent {
        b.style_bg_color(theme::theme().accent, 0);
        b.style_bg_opa(OPA_COVER, 0);
    } else {
        b.add_style(&STYLE_SWITCH, 0);
    }
    w.labels[i].text(&tr(key));
    w.labels[i].style_text_color(if accent { lv::WHITE } else { theme::theme().text_primary }, 0);
    let mut a = ACTIONS.get();
    a[i] = Some(action);
    ACTIONS.set(a);
    b.hidden(false);
}

/// Hides button `from` and every one after it.
fn hide_buttons(from: usize) {
    let w = w();
    let mut a = ACTIONS.get();
    for i in from..BUTTONS {
        w.buttons[i].hidden(true);
        a[i] = None;
    }
    ACTIONS.set(a);
}

/// Title and message already translated; an empty message hides the line.
fn layout(title: &str, message: &str, notes: bool, progress: bool) {
    let w = w();
    w.title.text(title);
    w.message.text(message);
    w.message.hidden(message.is_empty());
    w.notes_box.hidden(!notes);
    w.bar.hidden(!progress);
    let t = theme::theme();
    w.bar.style_bg_color(t.text_secondary, LV_PART_MAIN);
    w.bar.style_bg_color(t.accent, LV_PART_INDICATOR);
}

fn stop_polling() {
    if let Some(t) = POLL.get() {
        t.pause();
    }
}

fn start_polling() {
    match POLL.get() {
        Some(t) => t.resume(),
        None => POLL.set(Some(Timer::new(POLL_MS, |_| poll()))),
    }
}

fn close_card() {
    stop_polling();
    PHASE.set(Phase::None);
    if let Some(w) = WIDGETS.get() {
        w.veil.hidden(true);
    }
    if HOLDING_SCREEN.replace(false) {
        power::hold_screen_on(false);
    }
}

// ---------------------------------------------------------------------------
// release notes
// ---------------------------------------------------------------------------

/// A line of GitHub's Markdown with its inline marks resolved: "**" and "__"
/// become BOLD_MARK, links keep their text, images and code marks go. A pair
/// left unclosed is dropped rather than making the rest bold.
fn inline_text(line: &str) -> String {
    let b = line.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut last_mark = 0;
    let mut marks = 0;
    let mut p = 0;
    while p < b.len() {
        if b.len() - p >= 2 && ((b[p] == b'*' && b[p + 1] == b'*') || (b[p] == b'_' && b[p + 1] == b'_')) {
            last_mark = out.len();
            marks += 1;
            out.push(BOLD_MARK as u8);
            p += 2;
            continue;
        }
        if b[p] == b'`' {
            p += 1;
            continue;
        }
        let image = b[p] == b'!' && p + 1 < b.len() && b[p + 1] == b'[';
        if b[p] == b'[' || image {
            let open = if image { p + 1 } else { p };
            if let Some(close) = b[open..].iter().position(|&c| c == b']').map(|i| open + i) {
                if close + 1 < b.len() && b[close + 1] == b'(' {
                    if let Some(stop) = b[close..].iter().position(|&c| c == b')').map(|i| close + i) {
                        if !image {
                            out.extend_from_slice(&b[open + 1..close]);
                        }
                        p = stop + 1;
                        continue;
                    }
                }
            }
        }
        out.push(b[p]);
        p += 1;
    }
    if marks % 2 == 1 {
        out.remove(last_mark);
    }
    while out.last() == Some(&b' ') {
        out.pop();
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, PartialEq, Eq)]
enum NoteKind {
    Heading,
    /// Depth 0..=2.
    Bullet(i32),
    Para,
}

#[derive(Debug, PartialEq, Eq)]
struct Note {
    kind: NoteKind,
    text: String,
    /// Space above it: a heading, or whatever follows a blank line.
    gap: bool,
}

/// "#" lines as headings (bold throughout, marks dropped), "-", "*" and "+"
/// items as bullets indented by their leading spaces (two per level),
/// anything else as paragraphs. HTML comments are dropped, blank lines are a
/// gap.
fn parse_notes(md: &str) -> Vec<Note> {
    let mut out = Vec::new();
    let mut gap = false;
    let mut rest = md;
    while !rest.is_empty() {
        if rest.starts_with("<!--") {
            rest = rest.find("-->").map_or("", |i| &rest[i + 3..]);
            continue;
        }
        let (line, next) = match rest.find('\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        rest = next;
        let spaces: usize =
            line.chars().take_while(|c| *c == ' ' || *c == '\t').map(|c| if c == '\t' { 2 } else { 1 }).sum();
        let body = line.trim_start_matches([' ', '\t']).trim_end_matches(['\r', ' ']);
        if body.is_empty() {
            gap = !out.is_empty();
            continue;
        }
        let note = if let Some(h) = body.strip_prefix('#') {
            let text = inline_text(h.trim_start_matches('#').trim_start_matches(' ')).replace(BOLD_MARK, "");
            Note { kind: NoteKind::Heading, text, gap: !out.is_empty() }
        } else if body.len() >= 2 && matches!(body.as_bytes()[0], b'-' | b'*' | b'+') && body.as_bytes()[1] == b' ' {
            Note { kind: NoteKind::Bullet(((spaces / 2) as i32).min(2)), text: inline_text(&body[2..]), gap }
        } else {
            let text = inline_text(body);
            if text.is_empty() {
                continue;
            }
            Note { kind: NoteKind::Para, text, gap }
        };
        out.push(note);
        gap = false;
    }
    out
}

/// A paragraph in ui20, the stretches between bold marks in ui20 bold,
/// wrapping at the width it is given.
fn notes_rich(parent: Obj, text: &str) -> Obj {
    let group = Obj::from_raw(unsafe { lv_spangroup_create(parent.raw()) }).expect("lv_spangroup_create");
    group.clickable(false);
    group.size(lv::pct(100), SIZE_CONTENT);
    group.add_style(&STYLE_TEXT, 0);
    group.style_text_font(font::ui20(), 0);
    for (i, piece) in text.split(BOLD_MARK).enumerate() {
        if piece.is_empty() {
            continue;
        }
        unsafe {
            let span = lv_spangroup_add_span(group.raw());
            lv::with_cstr(piece, |s| lv_span_set_text(span, s));
            if i % 2 == 1 {
                lv_style_set_text_font(lv_span_get_style(span), font::ui20_bold().0);
            }
        }
    }
    unsafe { lv_spangroup_refresh(group.raw()) };
    group
}

fn notes_text_label(parent: Obj, text: &str, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.text(text);
    l.add_style(&STYLE_TEXT, 0);
    l.style_text_font(f, 0);
    l.style_text_align(LV_TEXT_ALIGN_LEFT, 0);
    l
}

/// A bullet, and the text beside it wrapping under itself rather than under
/// the bullet.
fn notes_bullet(content: Obj, text: &str, depth: i32) -> Obj {
    let row = Obj::new_obj(content);
    row.width(lv::pct(100));
    row.height(SIZE_CONTENT);
    row.style_bg_opa(0, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.style_pad_left(depth * BULLET_INDENT, 0);
    row.style_pad_column(8, 0);
    row.clickable(false);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    notes_text_label(row, "\u{2022}", font::ui20());
    let body = notes_rich(row, text);
    body.width(1);
    body.flex_grow(1);
    row
}

fn render_notes(md: &str) {
    let content = w().notes_content;
    content.clean();
    let notes = parse_notes(md);
    for n in &notes {
        let item = match n.kind {
            NoteKind::Heading => {
                let l = notes_text_label(content, &n.text, font::ui22_bold());
                l.width(lv::pct(100));
                l
            }
            NoteKind::Bullet(d) => notes_bullet(content, &n.text, d),
            NoteKind::Para => notes_rich(content, &n.text),
        };
        if n.gap {
            item.style_margin_top(NOTES_GAP, 0);
        }
    }
    if notes.is_empty() {
        notes_text_label(content, &tr("system_update_no_notes"), font::ui20()).width(lv::pct(100));
    }
}

/// The box as tall as the notes, up to the maximum; longer notes scroll.
fn fit_notes() {
    let w = w();
    let max = NOTES_MAX_H.get();
    w.notes_box.height(max);
    w.notes_box.update_layout();
    w.notes_box.height(w.notes_content.get_height().min(max));
    w.notes_box.scroll_to_y(0, false);
}

// ---------------------------------------------------------------------------
// the states
// ---------------------------------------------------------------------------

/// A message and one OK that closes the card.
fn show_notice(message: &str) {
    stop_polling();
    PHASE.set(Phase::None);
    layout(&tr("system_update_firmware"), message, false, false);
    set_button(0, "ok", true, close_card);
    hide_buttons(1);
}

fn cancel_running() {
    ota::cancel();
    close_card();
}

fn show_checking() {
    layout(&tr("system_update_firmware"), &tr("system_update_checking"), false, false);
    set_button(0, "cancel", false, cancel_running);
    hide_buttons(1);
}

/// "got / total  (n%)" and the bar in permille.
fn progress_text(done: i64, total: i64) -> (String, i32) {
    let permille = if total > 0 { (done.max(0) * 1000 / total) as i32 } else { 0 };
    let text = format!(
        "{} / {}  ({}%)",
        sysinfo::format_size(done.max(0) as u64),
        sysinfo::format_size(total.max(0) as u64),
        permille / 10
    );
    (text, permille)
}

fn show_progress() {
    let (done, mut total) = ota::progress();
    if total <= 0 {
        total = ota::release().map_or(0, |r| r.size);
    }
    let (text, permille) = progress_text(done, total);
    let w = w();
    w.message.text(&text);
    w.bar.bar_value(permille, false);
}

fn show_downloading() {
    layout(PRODUCT_NAME, "", false, true);
    let w = w();
    w.message.hidden(false);
    w.bar.bar_value(0, false);
    show_progress();
    set_button(0, "cancel", false, cancel_running);
    hide_buttons(1);
}

fn download_clicked() {
    if !ota::download_start() {
        show_notice(&tr("system_update_busy"));
        return;
    }
    PHASE.set(Phase::Download);
    show_downloading();
    start_polling();
}

fn show_release() {
    let rel = ota::release().unwrap_or_default();
    let message = trf("system_update_version_size", &[&rel.tag, &sysinfo::format_size(rel.size.max(0) as u64)]);
    layout(PRODUCT_NAME, &message, true, false);
    render_notes(&rel.notes);
    fit_notes();
    set_button(0, "system_update", true, download_clicked);
    set_button(1, "cancel", false, close_card);
    hide_buttons(2);
}

fn show_installing() {
    layout(PRODUCT_NAME, &tr("system_update_installing"), false, false);
    hide_buttons(0);
    let t = Timer::new(INSTALL_DELAY_MS, |_| {
        let Some(path) = firmware::update_file_find() else {
            show_notice(&tr("system_update_file_missing"));
            return;
        };
        match firmware::update_model_check(&path) {
            Outcome::Ok => {
                firmware::update_start();
                // Returns only on the host build.
                close_card();
            }
            Outcome::ModelMismatch => show_notice(&tr("system_update_model_mismatch")),
            Outcome::NoModel => show_notice(&tr("system_update_unknown_model")),
            _ => show_notice(&tr("system_update_file_missing")),
        }
    });
    t.set_repeat_count(1);
}

fn check_finished(r: Outcome) {
    match r {
        Outcome::Ok => show_release(),
        Outcome::UpToDate => {
            let v = ota::installed_version();
            let v = if v.is_empty() { "?".to_string() } else { v };
            show_notice(&trf("system_update_up_to_date", &[&v]));
        }
        Outcome::NoNetwork => show_notice(&tr("system_update_no_wifi")),
        Outcome::Cancelled => close_card(),
        _ => show_notice(&tr("system_update_check_failed")),
    }
}

fn download_finished(r: Outcome) {
    match r {
        Outcome::Ok => show_installing(),
        Outcome::NoCard => show_notice(&tr("system_no_card")),
        Outcome::NoSpace => show_notice(&tr("system_update_no_space")),
        Outcome::Corrupt => show_notice(&tr("system_update_corrupt")),
        Outcome::ModelMismatch => show_notice(&tr("system_update_model_mismatch")),
        Outcome::NoModel => show_notice(&tr("system_update_unknown_model")),
        Outcome::Cancelled => close_card(),
        _ => show_notice(&tr("system_update_download_failed")),
    }
}

fn poll() {
    let s = ota::state();
    if s == ota::State::Downloading && PHASE.get() == Phase::Download {
        show_progress();
        return;
    }
    if s != ota::State::Finished {
        return;
    }
    let finished = PHASE.get();
    let r = ota::result();
    ota::acknowledge();
    stop_polling();
    PHASE.set(Phase::None);
    match finished {
        Phase::Check => check_finished(r),
        Phase::Download => download_finished(r),
        Phase::None => {}
    }
}

fn online_clicked() {
    if !ota::check_start() {
        show_notice(&tr("system_update_busy"));
        return;
    }
    PHASE.set(Phase::Check);
    show_checking();
    start_polling();
}

/// The card goes first, then the file is looked for: on success the screen
/// fades out, and a card left over it would be the last thing drawn.
fn sd_clicked() {
    close_card();
    lv::async_call(|| {
        let Some(path) = firmware::update_file_find() else {
            gui::popup_show("system_update_file_missing");
            return;
        };
        log_info!("firmware: update file {path}");
        match firmware::update_model_check(&path) {
            Outcome::Ok => firmware::update_start(),
            Outcome::ModelMismatch => gui::popup_show("system_update_model_mismatch"),
            Outcome::NoModel => gui::popup_show("system_update_unknown_model"),
            _ => gui::popup_show("system_update_file_missing"),
        }
    });
}

fn show_choice() {
    layout(&tr("system_update_firmware"), "", false, false);
    set_button(0, "system_update_online", true, online_clicked);
    set_button(1, "system_update_from_sd", false, sd_clicked);
    set_button(2, "cancel", false, close_card);
}

pub fn show() {
    let w = WIDGETS.get().unwrap_or_else(build);
    PHASE.set(Phase::None);
    show_choice();
    w.veil.hidden(false);
    w.veil.move_foreground();
    if !HOLDING_SCREEN.replace(true) {
        power::hold_screen_on(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_marks() {
        assert_eq!(inline_text("a **b** c"), "a \x01b\x01 c");
        assert_eq!(inline_text("**open"), "open");
        assert_eq!(inline_text("see [docs](http://x) and `code`  "), "see docs and code");
        assert_eq!(inline_text("![img](a.png)x"), "x");
        assert_eq!(inline_text("[not a link]"), "[not a link]");
    }

    #[test]
    fn notes_structure() {
        let n = parse_notes("<!-- hidden -->## What's **new**\n\n- one\n  * two\nplain\n\n\npara");
        assert_eq!(n[0], Note { kind: NoteKind::Heading, text: "What's new".into(), gap: false });
        assert_eq!(n[1], Note { kind: NoteKind::Bullet(0), text: "one".into(), gap: true });
        assert_eq!(n[2], Note { kind: NoteKind::Bullet(1), text: "two".into(), gap: false });
        assert_eq!(n[3], Note { kind: NoteKind::Para, text: "plain".into(), gap: false });
        assert_eq!(n[4], Note { kind: NoteKind::Para, text: "para".into(), gap: true });
        assert!(parse_notes("\n\n").is_empty());
    }

    #[test]
    fn progress() {
        assert_eq!(progress_text(0, 0).1, 0);
        assert_eq!(progress_text(512, 1024).1, 500);
    }
}
