//! The LRCLIB results for a track (lyricsearch.c): a list of records, the
//! words of one of them, and Apply, which saves them beside the file.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::screens::LYRICSEARCH;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::library::lrclib::{self, Record};

const ROW_HEIGHT: i32 = 92;
const ROW_RADIUS: i32 = 12;
const APPLY_W: i32 = 230;
const APPLY_H: i32 = 64;

static TITLE: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None); // the records
static PREVIEW: Ui<Option<Obj>> = Ui::new(None); // the words of one of them
static PREVIEW_TEXT: Ui<Option<Obj>> = Ui::new(None);
static APPLY_BAR: Ui<Option<Obj>> = Ui::new(None);

static FILE_PATH: UiRef<String> = UiRef::new(String::new());
static RECORDS: UiRef<Vec<Record>> = UiRef::new(Vec::new());
/// The record whose words are up; None on the list.
static PREVIEWING: Ui<Option<usize>> = Ui::new(None);

fn format_length(seconds: i32) -> String {
    if seconds <= 0 {
        String::new()
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

/// The words as they are read: timed lines without their "[01:02.34]" stamps,
/// the tag lines of an LRC file ("[ar:...]") left out. Empty lines stay,
/// they are where the verses break.
fn readable_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split('\n') {
        let mut p = line;
        let mut stamped = false;
        while let Some(rest) = p.strip_prefix('[') {
            let Some(close) = rest.find(']') else { break };
            p = &rest[close + 1..];
            stamped = true;
        }
        let p = p.trim_start_matches([' ', '\t']);
        let p = p.strip_suffix('\r').unwrap_or(p);
        if !p.is_empty() || !stamped {
            out.push_str(p);
            out.push('\n');
        }
    }
    out.truncate(out.trim_end_matches('\n').len());
    out
}

fn show_list() {
    PREVIEWING.set(None);
    if let Some(t) = TITLE.get() {
        t.text(&tr("lyrics_results"));
    }
    for (o, hide) in [(&PREVIEW, true), (&APPLY_BAR, true), (&LIST, false)] {
        if let Some(o) = o.get() {
            o.hidden(hide);
        }
    }
}

fn show_preview(index: usize) {
    let Some((track, text)) = RECORDS.with(|r| r.get(index).map(|r| (r.track.clone(), readable_text(&r.text)))) else {
        return;
    };
    PREVIEWING.set(Some(index));
    TITLE.obj().text(&if track.is_empty() { tr("lyrics_results") } else { track });
    PREVIEW_TEXT.obj().text(&text);
    let preview = PREVIEW.obj();
    preview.scroll_to_y(0, false);
    LIST.obj().hidden(true);
    preview.hidden(false);
    APPLY_BAR.obj().hidden(false);
}

/// The chevron and the swipe-back from the words go back to the list.
fn back_guard() -> bool {
    if PREVIEWING.get().is_none() {
        return false;
    }
    show_list();
    true
}

fn back_peek() -> bool {
    PREVIEWING.get().is_some()
}

fn apply_clicked() {
    if switcher::back_drag_active() {
        return;
    }
    let Some(i) = PREVIEWING.get() else { return };
    let Some(text) = RECORDS.with(|r| r.get(i).map(|r| r.text.clone())) else { return };
    // The path outlives the page, which lets go of everything once left.
    let path = FILE_PATH.with(|p| p.clone());
    if !lrclib::save(&path, &text) {
        toast::error("lyrics_not_saved");
        return;
    }
    show_list();
    switcher::back(); // back into the player
    player::lyrics_reload(&path);
    toast::success("lyrics_downloaded");
}

fn column(parent: Obj) -> Obj {
    let c = Obj::new_obj(parent);
    c.remove_style_all();
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c.style_pad_row(4, 0);
    c.scrollable(false);
    c.event_bubble(true);
    c
}

fn add_row(list: Obj, index: usize, r: &Record) {
    let row = Obj::button(list);
    row.size(lv::pct(100), ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(ROW_RADIUS, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_ver(10, 0);
    row.style_pad_column(12, 0);
    row.scrollable(false);
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |_| {
        if !switcher::back_drag_active() {
            show_preview(index);
        }
    });
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // Title over artist and album.
    let names = column(row);
    names.height(SIZE_CONTENT);
    names.flex_grow(1);
    let who = if r.album.is_empty() { r.artist.clone() } else { format!("{} - {}", r.artist, r.album) };
    let track = if r.track.is_empty() { "-" } else { &r.track };
    for (text, f, dim) in [(track, font::ui24(), false), (who.as_str(), font::ui20(), true)] {
        let l = Obj::label(names);
        l.text(text);
        l.long_mode(LV_LABEL_LONG_MODE_DOTS);
        l.width(lv::pct(100));
        l.height(f.line_height());
        l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
        l.style_text_font(f, 0);
    }

    // Length over kind, on the right.
    let facts = column(row);
    facts.size(SIZE_CONTENT, SIZE_CONTENT);
    facts.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_END);
    let len = Obj::label(facts);
    len.text(&format_length(r.duration));
    len.add_style(&STYLE_TEXT_DIM, 0);
    len.style_text_font(font::ui20(), 0);
    let kind = Obj::label(facts);
    kind.text(&tr(if r.synced { "lyrics_synced" } else { "lyrics_plain" }));
    kind.style_text_font(font::ui20(), 0);
    if r.synced {
        kind.style_text_color(theme::theme().accent, 0);
    } else {
        kind.add_style(&STYLE_TEXT_DIM, 0);
    }
}

/// Shows `records` for the file at `path`, over the player.
pub fn open(path: &str, records: Vec<Record>) {
    FILE_PATH.with(|p| *p = path.to_owned());
    let list = LIST.obj();
    list.clean();
    for (i, r) in records.iter().enumerate() {
        add_row(list, i, r);
    }
    RECORDS.with(|r| *r = records);
    list.scroll_to_y(0, false);
    show_list();

    player::sheet_close(false);
    let s = LYRICSEARCH.obj();
    switcher::switch_screen(s);
    switcher::set_player_return(Some(s));
}

/// Left, whichever way: the records go, nothing needs them any more.
fn unloaded() {
    show_list();
    if let Some(l) = LIST.get() {
        l.clean();
    }
    RECORDS.with(|r| *r = Vec::new());
}

pub fn init(cfg: &GuiConfig) {
    let screen = LYRICSEARCH.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "lyrics_results");
    settingsrow::title_corner_slots(Some(title), cfg, 0);
    TITLE.set(Some(title));

    let top = settingsrow::content_top(cfg);
    let height = cfg.screen_height - top;

    let scroller = |h: i32| {
        let o = Obj::new_obj(screen);
        o.size(lv::pct(100), h);
        o.align(LV_ALIGN_TOP_LEFT, 0, top);
        o.style_bg_opa(lv::OPA_TRANSP, 0);
        o.style_border_width(0, 0);
        o.style_radius(0, 0);
        o.style_pad_hor(cfg.padding, 0);
        o.scroll_dir(LV_DIR_VER);
        o.event_bubble(true);
        switcher::attach_back_gesture(Some(o));
        o
    };

    let list = scroller(height);
    list.style_pad_top(0, 0);
    list.style_pad_bottom(cfg.padding, 0);
    list.style_pad_gap(8, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    LIST.set(Some(list));

    // The words, above a bar holding Apply.
    let bar_h = APPLY_H + 2 * cfg.padding;
    let preview = scroller(height - bar_h);
    preview.style_pad_ver(0, 0);
    PREVIEW.set(Some(preview));

    let text = Obj::label(preview);
    text.long_mode(LV_LABEL_LONG_MODE_WRAP);
    text.width(lv::pct(100));
    text.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    text.style_text_line_space(8, 0);
    text.add_style(&STYLE_TEXT, 0);
    text.style_text_font(font::ui24(), 0);
    text.text("");
    PREVIEW_TEXT.set(Some(text));

    let bar = Obj::new_obj(screen);
    bar.remove_style_all();
    bar.size(lv::pct(100), bar_h);
    bar.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    bar.scrollable(false);
    APPLY_BAR.set(Some(bar));

    let apply = Obj::button(bar);
    apply.size(APPLY_W, APPLY_H);
    apply.center();
    apply.add_style(&STYLE_CARD, 0);
    apply.add_style(&STYLE_ACCENT_BG, 0);
    apply.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    apply.style_radius(RADIUS_CIRCLE, 0);
    apply.style_border_width(0, 0);
    apply.style_shadow_width(0, 0);
    apply.on(LV_EVENT_CLICKED, |_| apply_clicked());

    let label = Obj::label(apply);
    label.text(&tr("lyrics_apply"));
    label.style_text_font(font::ui24(), 0);
    label.style_text_color(lv::WHITE, 0);
    label.center();

    show_list();
    switcher::set_back_guard(Some(screen), back_guard);
    switcher::set_back_guard_peek(Some(screen), back_peek);
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| unloaded());
}

#[cfg(test)]
mod tests {
    use super::readable_text;

    #[test]
    fn strips_stamps_and_tags() {
        let lrc = "[ar:Someone]\r\n[00:01.00]First line\r\n[00:02.00]\r\n[00:03.00][00:09.00] Second\nplain\n\n";
        assert_eq!(readable_text(lrc), "First line\nSecond\nplain");
        assert_eq!(readable_text("a\n\nb"), "a\n\nb");
    }
}
