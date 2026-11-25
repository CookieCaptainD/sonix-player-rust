//! Settings > Control centre (ccsettings.c): the round buttons of the
//! pull-down panel, arranged by dragging them. The layout itself lives in the
//! quick panel, which owns the buttons; this page is only the way to edit it.
//!
//! The two-list canvas is shared with the Music page's tiles (musictiles.c is
//! the same page over another list), so it lives here as [`twolists`].

use crate::lv::{Obj, Ui};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::Icon;
use crate::shell::quickpanel::{self, Button, SLOT_COUNT};

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static PAGE: twolists::Cell = twolists::Cell::new(None);

fn at(in_use: bool, i: usize) -> Option<(usize, &'static Icon, &'static str)> {
    let b = if in_use { quickpanel::in_use_at(i) } else { quickpanel::hidden_at(i) }?;
    Some((b as usize, b.icon(), b.tag()))
}

fn move_to(id: usize, in_use: bool, at: usize) {
    let Some(b) = Button::ALL.get(id).copied() else { return };
    if in_use {
        quickpanel::move_in_use(b, at);
    } else {
        quickpanel::move_hidden(b, at);
    }
}

fn refresh() {
    twolists::refresh(&SOURCE, &PAGE);
}

static SOURCE: twolists::Source = twolists::Source {
    rows: Button::ALL.len(),
    slots: SLOT_COUNT,
    in_use_count: quickpanel::in_use_count,
    hidden_count: quickpanel::hidden_count,
    at,
    move_to,
    tinted: true,
    refresh,
};

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    let s = twolists::build(cfg, "control_centre", false, &SOURCE, &PAGE);
    SCREEN.set(Some(s));
}

/// Two lists on one canvas: the items in use on top, in their order, the ones
/// left out underneath, a heading each. Each row carries the item's glyph and
/// its name, so what a glyph is for can be read here rather than guessed.
///
/// A row moves the way a playlist entry does while it is being reordered: it
/// is taken by its grip and nowhere else, it wears the accent border while it
/// is carried, and an accent rule shows where it would land. Both lists live on
/// one canvas, so a row crossing from one to the other is one coordinate and
/// not a change of parent. The page scrolls by itself while a row is held near
/// its top or bottom edge.
pub(crate) mod twolists {
    use crate::lv::{self, font, sys::*, Event, Obj, UiRef, OPA_COVER};
    use crate::shell::gui::GuiConfig;
    use crate::shell::icons::{Icon, ICON_GRIP};
    use crate::shell::settingsrow;
    use crate::shell::switcher;
    use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
    use sonix_system::core::lang::tr;

    const ROW_HEIGHT: i32 = 72;
    const ROW_GAP: i32 = 8;
    const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
    const ROW_RADIUS: i32 = 12;
    const ROW_PAD: i32 = 20;
    const ICON_BOX: i32 = 56;
    const HEADING_H: i32 = 40;
    /// The grip is only as large as its glyph and a margin round it; the room
    /// kept for it at the end of the row is wider.
    const GRIP_SIZE: i32 = 48;
    const GRIP_SPACE: i32 = 64;
    /// Either list is a drop target even when it is empty, so neither is ever
    /// shorter than one row.
    const LIST_MIN_ROWS: i32 = 1;
    /// How far the finger has to travel before a release counts as a drop.
    const DROP_MIN_TRAVEL: i32 = 8;
    /// How close to the top or bottom of the page a held row has to be before
    /// the page moves under it, and how far it moves each time.
    const EDGE_PX: i32 = 70;
    const EDGE_STEP: i32 = 18;

    /// What the page edits: the lists and how to move an item between them.
    pub struct Source {
        /// Rows built: every item has one.
        pub rows: usize,
        /// The denominator of the counter beside the first heading.
        pub slots: usize,
        pub in_use_count: fn() -> usize,
        pub hidden_count: fn() -> usize,
        /// (id, glyph, name key) at a position of either list.
        pub at: fn(bool, usize) -> Option<(usize, &'static Icon, &'static str)>,
        /// Moves item `id` to position `at` of the first list (true) or the
        /// second.
        pub move_to: fn(usize, bool, usize),
        /// A monochrome glyph in the icon colour, or a picture in its own
        /// colours at half size.
        pub tinted: bool,
        /// `refresh` for this source, for the deferred repaint.
        pub refresh: fn(),
    }

    #[derive(Clone, Copy)]
    struct Entry {
        row: Obj,
        icon: Obj,
        name: Obj,
        grip: Obj,
    }

    pub struct Page {
        page: Obj,
        body: Obj,
        count: Obj,
        others: Obj,
        drop_line: Obj,
        entries: Vec<Entry>,
        /// Which item each row shows: the first in_use_count() rows are the
        /// first list's. Rebuilt at every repaint, so the drag reads them
        /// rather than a number baked in at build time.
        ids: Vec<usize>,
        /// The row being carried.
        drag_row: Option<usize>,
        drag_moved: bool,
        drag_from: (i32, i32),
    }

    pub type Cell = UiRef<Option<Page>>;

    // Where each part of the canvas starts. The second heading follows the
    // first list, so both move as items cross between them.
    fn in_use_top() -> i32 {
        HEADING_H
    }

    pub(crate) fn others_heading_y(in_n: usize) -> i32 {
        in_use_top() + (in_n as i32).max(LIST_MIN_ROWS) * ROW_PITCH + 8
    }

    pub(crate) fn others_top(in_n: usize) -> i32 {
        others_heading_y(in_n) + HEADING_H
    }

    /// Where a row would land with the finger `y` below the canvas top: which
    /// list, and the gap it would go into, counted with the carried row still
    /// in its place.
    pub(crate) fn target_at(y: i32, in_n: usize, out_n: usize) -> (bool, usize) {
        let in_use = y < others_heading_y(in_n);
        let top = if in_use { in_use_top() } else { others_top(in_n) };
        let count = if in_use { in_n } else { out_n } as i32;
        // As in C: integer division towards zero, then clamped.
        let at = ((y - top + ROW_PITCH / 2) / ROW_PITCH).clamp(0, count);
        (in_use, at as usize)
    }

    /// The move a drop of row `index` on `target` makes, None for none. The
    /// gap is counted with the carried row in place; once it is lifted out,
    /// every gap below it in its own list is one earlier.
    pub(crate) fn drop_move(in_n: usize, index: usize, target: (bool, usize)) -> Option<(bool, usize)> {
        let from_in_use = index < in_n;
        let from = if from_in_use { index } else { index - in_n };
        let (in_use, mut at) = target;
        if in_use == from_in_use && from < at {
            at -= 1;
        }
        if in_use == from_in_use && at == from {
            return None;
        }
        Some((in_use, at))
    }

    pub fn refresh(src: &Source, cell: &Cell) {
        let Some((entries, body, count, others)) =
            cell.with(|p| p.as_ref().map(|p| (p.entries.clone(), p.body, p.count, p.others)))
        else {
            return;
        };
        let in_n = (src.in_use_count)();
        let out_n = (src.hidden_count)();
        let mut rows: Vec<(usize, &'static Icon, &'static str, i32)> = Vec::new();
        for i in 0..in_n {
            if rows.len() >= src.rows {
                break;
            }
            if let Some((id, icon, tag)) = (src.at)(true, i) {
                rows.push((id, icon, tag, in_use_top() + i as i32 * ROW_PITCH));
            }
        }
        for i in 0..out_n {
            if rows.len() >= src.rows {
                break;
            }
            if let Some((id, icon, tag)) = (src.at)(false, i) {
                rows.push((id, icon, tag, others_top(in_n) + i as i32 * ROW_PITCH));
            }
        }
        for (i, e) in entries.iter().enumerate() {
            match rows.get(i) {
                Some(&(_, icon, tag, y)) => {
                    e.row.y(y);
                    e.row.hidden(false);
                    e.icon.src(icon);
                    e.name.text(&tr(tag));
                }
                None => e.row.hidden(true),
            }
        }
        count.text(&format!("{}/{}", in_n, src.slots));
        others.y(others_heading_y(in_n) + 10);
        body.height(others_top(in_n) + (out_n as i32).max(LIST_MIN_ROWS) * ROW_PITCH + 8);
        let ids = rows.iter().map(|r| r.0).collect();
        cell.with(|p| {
            if let Some(p) = p {
                p.ids = ids;
            }
        });
    }

    fn drop_line_show(line: Obj, target: (bool, usize), in_n: usize) {
        let top = if target.0 { in_use_top() } else { others_top(in_n) };
        line.pos(0, top + target.1 as i32 * ROW_PITCH - ROW_GAP / 2 - 2);
        line.hidden(false);
        line.move_foreground();
    }

    fn carried_look(row: Obj, on: bool) {
        row.style_border_width(if on { 2 } else { 0 }, 0);
        if on {
            row.style_border_color(theme::theme().accent, 0);
            row.style_border_opa(OPA_COVER, 0);
        }
    }

    /// The page follows the finger when a held row reaches either end of it.
    fn edge_scroll(page: Obj, y: i32) {
        let view = page.coords();
        let step = if y < view.y1 + EDGE_PX {
            -EDGE_STEP
        } else if y > view.y2 - EDGE_PX {
            EDGE_STEP
        } else {
            return;
        };
        let scroll = page.scroll_y();
        let limit = scroll + page.scroll_bottom();
        let wanted = (scroll + step).min(limit).max(0);
        if wanted != scroll {
            page.scroll_to_y(wanted, false);
        }
    }

    fn pointer() -> (i32, i32) {
        let mut p = lv_point_t::default();
        unsafe {
            let indev = lv_indev_active();
            if !indev.is_null() {
                lv_indev_get_point(indev, &mut p);
            }
        }
        (p.x, p.y)
    }

    fn drag(src: &'static Source, cell: &'static Cell, e: Event) {
        let code = e.code();
        let grip = e.current_target();
        let point = pointer();

        if code == LV_EVENT_PRESSED {
            let row = cell.with(|p| {
                let p = p.as_mut()?;
                let n = p.ids.len();
                let i = p.entries.iter().take(n).position(|x| x.grip == grip);
                p.drag_row = i;
                p.drag_moved = false;
                p.drag_from = point;
                i.map(|i| p.entries[i].row)
            });
            if let Some(row) = row {
                carried_look(row, true);
            }
            return;
        }

        let Some((index, page, body, row, line, from)) = cell.with(|p| {
            let p = p.as_ref()?;
            let i = p.drag_row?;
            Some((i, p.page, p.body, p.entries[i].row, p.drop_line, p.drag_from))
        }) else {
            return;
        };

        if code == LV_EVENT_PRESSING {
            edge_scroll(page, point.1);
            let far = (point.1 - from.1).abs() > DROP_MIN_TRAVEL || (point.0 - from.0).abs() > DROP_MIN_TRAVEL;
            let moved = cell.with(|p| match p {
                Some(p) => {
                    p.drag_moved |= far;
                    p.drag_moved
                }
                None => false,
            });
            if moved {
                let in_n = (src.in_use_count)();
                let t = target_at(point.1 - body.coords().y1, in_n, (src.hidden_count)());
                drop_line_show(line, t, in_n);
            }
            return;
        }

        if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
            let (moved, id) = cell.with(|p| match p {
                Some(p) => {
                    p.drag_row = None;
                    (p.drag_moved, p.ids.get(index).copied())
                }
                None => (false, None),
            });
            line.hidden(true);
            carried_look(row, false);
            if code == LV_EVENT_RELEASED && moved {
                let in_n = (src.in_use_count)();
                let t = target_at(point.1 - body.coords().y1, in_n, (src.hidden_count)());
                if let (Some(id), Some((in_use, at))) = (id, drop_move(in_n, index, t)) {
                    (src.move_to)(id, in_use, at);
                }
            }
            // Not here: the repaint rebinds the very row whose release is
            // being handled. It waits for the event to unwind.
            lv::async_call(src.refresh);
        }
    }

    fn make_heading(parent: Obj, tag: &str) -> Obj {
        let l = Obj::label(parent);
        l.text(&tr(tag));
        l.add_style(&STYLE_TEXT_DIM, 0);
        l.style_text_font(font::ui22(), 0);
        l.pos(4, 10);
        l
    }

    fn make_row(src: &'static Source, cell: &'static Cell, body: Obj, width: i32) -> Entry {
        let row = Obj::new_obj(body);
        row.size(width, ROW_HEIGHT);
        row.x(0);
        row.add_style(&STYLE_CARD, 0);
        row.style_radius(ROW_RADIUS, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(ROW_PAD, 0);
        row.style_pad_ver(0, 0);
        row.scrollable(false);

        let bx = Obj::new_obj(row);
        bx.remove_style_all();
        bx.size(ICON_BOX, ROW_HEIGHT);
        bx.align(LV_ALIGN_LEFT_MID, 0, 0);
        bx.clickable(false);

        let icon = Obj::image(bx);
        if src.tinted {
            icon.add_style(&STYLE_ICON, 0);
            icon.style_image_recolor_opa(OPA_COVER, 0);
        } else {
            // The tiles' own pictures are 112 px, shown at half that, in
            // their own colours.
            icon.image_scale(LV_SCALE_NONE / 2);
        }
        icon.center();

        let name = Obj::label(row);
        name.add_style(&STYLE_TEXT, 0);
        name.style_text_font(font::ui24(), 0);
        name.long_mode(LV_LABEL_LONG_MODE_DOTS);
        name.width(width - ROW_PAD - ICON_BOX - 16 - GRIP_SPACE);
        name.align(LV_ALIGN_LEFT_MID, ICON_BOX + 16, 0);

        // The handle, and the only part of the row that can be taken hold of.
        // Not a button: a tap on it does nothing. A drag on it must not find
        // the page and scroll it, hence no scroll chain.
        let grip = Obj::new_obj(row);
        grip.size(GRIP_SIZE, GRIP_SIZE);
        // Centred in its room, which runs into the row's right padding.
        grip.align(LV_ALIGN_RIGHT_MID, ROW_PAD - (GRIP_SPACE - GRIP_SIZE) / 2, 0);
        grip.style_bg_opa(0, 0);
        grip.style_border_width(0, 0);
        grip.style_pad_all(0, 0);
        grip.scrollable(false);
        grip.scroll_chain_ver(false);
        grip.scroll_chain_hor(false);
        grip.clickable(true);

        let gi = Obj::image(grip);
        gi.src(&*ICON_GRIP);
        gi.add_style(&STYLE_ICON, 0);
        gi.style_image_recolor_opa(OPA_COVER, 0);
        gi.center();

        for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
            grip.on(code, move |e| drag(src, cell, e));
        }
        Entry { row, icon, name, grip }
    }

    /// Builds the page on a screen of its own and returns the screen.
    /// `wide_title`: no corner buttons, so the heading may run to the edge.
    pub fn build(cfg: &GuiConfig, title: &str, wide_title: bool, src: &'static Source, cell: &'static Cell) -> Obj {
        let screen = Obj::screen();
        screen.add_style(&STYLE_SCREEN, 0);
        let page = settingsrow::page(screen, cfg, title);
        if wide_title {
            settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 0);
        }
        let width = cfg.screen_width - 2 * cfg.padding;

        let body = Obj::new_obj(page);
        body.width(width);
        body.height(ROW_PITCH);
        body.style_bg_opa(0, 0);
        body.style_border_width(0, 0);
        body.style_pad_all(0, 0);
        body.scrollable(false);

        make_heading(body, "in_use");
        let others = make_heading(body, "controlcentre_not_in_use");

        // How many of the places are taken, level with the first heading.
        let count = Obj::label(body);
        count.add_style(&STYLE_TEXT_DIM, 0);
        count.style_text_font(font::ui22(), 0);
        count.align(LV_ALIGN_TOP_RIGHT, -4, 10);

        let entries = (0..src.rows).map(|_| make_row(src, cell, body, width)).collect();

        let line = Obj::new_obj(body);
        line.size(width, 4);
        line.scrollable(false);
        line.clickable(false);
        line.style_border_width(0, 0);
        line.style_shadow_width(0, 0);
        line.style_pad_all(0, 0);
        line.add_style(&STYLE_ACCENT_BG, 0);
        line.style_radius(2, 0);
        line.hidden(true);

        cell.with(|p| {
            *p = Some(Page {
                page,
                body,
                count,
                others,
                drop_line: line,
                entries,
                ids: Vec::new(),
                drag_row: None,
                drag_moved: false,
                drag_from: (0, 0),
            })
        });
        let refresh = src.refresh;
        screen.on(LV_EVENT_SCREEN_LOADED, move |_| refresh());
        switcher::attach_back_gesture(Some(screen));
        refresh();
        screen
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn target_follows_the_lists() {
            // Three in use: rows at 40, 120, 200; the second heading at 288,
            // its rows from 328.
            assert_eq!(others_heading_y(3), 40 + 3 * 80 + 8);
            assert_eq!(target_at(40, 3, 2), (true, 0));
            assert_eq!(target_at(40 + 79, 3, 2), (true, 1));
            assert_eq!(target_at(40 + 247, 3, 2), (true, 3));
            assert_eq!(target_at(-500, 3, 2), (true, 0));
            assert_eq!(target_at(others_top(3), 3, 2), (false, 0));
            assert_eq!(target_at(5000, 3, 2), (false, 2));
            // An empty first list still keeps the room of one row.
            assert_eq!(others_heading_y(0), others_heading_y(1));
        }

        #[test]
        fn drop_counts_the_lifted_row() {
            // Row 0 dropped in gap 2 of its own list lands at 1.
            assert_eq!(drop_move(3, 0, (true, 2)), Some((true, 1)));
            // Its own place, or the gap right under it: no move.
            assert_eq!(drop_move(3, 1, (true, 1)), None);
            assert_eq!(drop_move(3, 1, (true, 2)), None);
            // Across lists the gap is taken as it is.
            assert_eq!(drop_move(3, 0, (false, 1)), Some((false, 1)));
            assert_eq!(drop_move(3, 4, (true, 0)), Some((true, 0)));
            assert_eq!(drop_move(3, 4, (false, 0)), Some((false, 0)));
            assert_eq!(drop_move(3, 3, (false, 0)), None);
        }
    }
}
