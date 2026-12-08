//! The chapters of the book playing (chapters.c), or its files for a folder
//! book. A tap jumps there and goes back into the player.

use crate::lv::{self, font, sys::*, Obj, Ui};
use crate::nowplaying::player;
use crate::screens::CHAPTERS;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::lang::tr;
use sonix_system::playback::{audiobook, device_state};

/// Books can have hundreds of chapters (e.g. 900+ in some editions); the list
/// is plainly rebuilt each time it opens. The cap is there for a pathological
/// file, not for real books.
const MAX_ROWS: usize = 2048;
const ROW_HEIGHT: i32 = 68;
const ROW_RADIUS: i32 = 12;

static LIST: Ui<Option<Obj>> = Ui::new(None);
static LISTED: Ui<usize> = Ui::new(0);
/// A folder book lists its files instead: each file is a chapter.
static LISTING_PARTS: Ui<bool> = Ui::new(false);

fn format_clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let (h, m, s) = (total / 3600, total % 3600 / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

fn chapter_clicked(index: usize) {
    if dragging() {
        return;
    }
    let Some(c) = audiobook::chapter(index) else { return };
    device_state::seek(c.start);
    // Written at once rather than at the next tick: jumping to a chapter and
    // switching off right away is normal with a book.
    audiobook::note_position(c.start, 0.0, true);
    player::refresh_now_playing();
    switcher::back(); // back to the player, where the jump is heard
}

/// Starts part `index` of the folder book from its beginning, the book's
/// parts the queue again, whatever the queue had become.
fn part_clicked(index: usize) {
    if dragging() {
        return;
    }
    let count = audiobook::part_count();
    if index >= count {
        return;
    }
    let paths: Vec<String> = (0..count).map_while(|i| audiobook::part(i).map(|(_, p)| p)).collect();
    if paths.len() == count {
        device_state::play_list_ordered(&paths, index);
    }
    player::refresh_now_playing();
    switcher::back();
}

fn make_row(list: Obj, i: usize, title: &str, clock: Option<&str>, playing: bool, cb: fn(usize)) {
    let row = Obj::button(list);
    row.size(lv::pct(100), ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(ROW_RADIUS, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_all(14, 0);
    row.style_pad_column(12, 0);
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |_| cb(i));
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let number = Obj::label(row);
    number.text(&(i + 1).to_string());
    number.width(44);
    number.style_text_align(LV_TEXT_ALIGN_RIGHT, 0);
    number.add_style(&STYLE_TEXT_DIM, 0);
    number.style_text_font(font::ui24(), 0);

    let label = Obj::label(row);
    if title.is_empty() {
        label.text(&tr("chapter"));
    } else {
        label.text(title);
    }
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    // One line, then dots: without a height the label wraps past the row.
    label.height(32);
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);

    let time = clock.map(|c| {
        let t = Obj::label(row);
        t.text(c);
        t.add_style(&STYLE_TEXT_DIM, 0);
        t.style_text_font(font::ui18(), 0);
        t
    });

    // Marked the way the queue marks the playing track: the accent on the words.
    if playing {
        let accent = theme::theme().accent;
        for o in [Some(number), Some(label), time].into_iter().flatten() {
            o.style_text_color(accent, 0);
        }
    }
}

/// The row to open on: the chapter, or the part, being listened to.
fn playing_row() -> Option<usize> {
    if LISTING_PARTS.get() {
        audiobook::part_current()
    } else {
        audiobook::chapter_at(device_state::get().progress_current_secs)
    }
}

fn rebuild(list: Obj) {
    list.clean();
    let parts = audiobook::part_count() > 1;
    LISTING_PARTS.set(parts);
    if parts {
        let count = audiobook::part_count().min(MAX_ROWS);
        LISTED.set(count);
        let playing = playing_row();
        for i in 0..count {
            let Some((title, _)) = audiobook::part(i) else { break };
            make_row(list, i, &title, None, playing == Some(i), part_clicked);
        }
        return;
    }

    let count = audiobook::chapter_count().min(MAX_ROWS);
    LISTED.set(count);
    if count == 0 {
        let empty = Obj::label(list);
        empty.text(&tr("chapters_empty"));
        empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        empty.width(lv::pct(100));
        empty.add_style(&STYLE_TEXT_DIM, 0);
        empty.style_text_font(font::ui24(), 0);
        empty.style_pad_top(80, 0);
        return;
    }
    let playing = playing_row();
    for i in 0..count {
        let Some(c) = audiobook::chapter(i) else { break };
        make_row(list, i, &c.title, Some(&format_clock(c.start)), playing == Some(i), chapter_clicked);
    }
}

fn loaded() {
    let Some(list) = LIST.get() else { return };
    rebuild(list);
    // Open on the chapter being listened to rather than at the top.
    if let Some(p) = playing_row().filter(|p| *p > 0 && *p < LISTED.get()) {
        if let Some(row) = list.child(p as i32) {
            row.scroll_to_view(false);
        }
    }
}

pub fn open() {
    player::sheet_close(false);
    let Some(s) = CHAPTERS.get() else { return };
    switcher::switch_screen(s);
    switcher::set_player_return(Some(s));
}

pub fn init(cfg: &GuiConfig) {
    let screen = CHAPTERS.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "chapters");
    let top = settingsrow::content_top(cfg);

    let list = Obj::new_obj(screen);
    list.size(lv::pct(100), cfg.screen_height - top);
    list.align(LV_ALIGN_TOP_LEFT, 0, top);
    list.style_bg_opa(lv::OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.style_pad_gap(8, 0);
    list.scroll_dir(LV_DIR_VER);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    // Here, not on the rows: a book without chapters still answers the
    // swipe-back. No player-sheet swipe, which would slide over the list.
    list.event_bubble(true);
    switcher::attach_back_gesture(Some(list));
    LIST.set(Some(list));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| loaded());
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock() {
        assert_eq!(super::format_clock(-3.0), "0:00");
        assert_eq!(super::format_clock(605.9), "10:05");
        assert_eq!(super::format_clock(3725.0), "1:02:05");
    }
}
