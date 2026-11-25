//! Settings > More > Keyboard language (kblayoutpage.c): which alphabets the
//! on-screen keyboard can be laid out in, dragged by their handles between
//! "In use" and "Others". The first in use is the layout every keyboard opens
//! in; the rest are what a long press on the "123" key offers. What the lists
//! mean and where they are kept is kblayout; this page only edits them.
//!
//! The rows are placed by hand rather than by a flex, like the control
//! centre's tiles: a row being dragged has to sit between two others, and the
//! gap it leaves has to be somewhere a drop can land. Both lists share one
//! canvas, so crossing between them is a coordinate, not a change of parent.

use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_40};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_GRIP;
use crate::shell::keyboard;
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::{config, lang};
use sonix_system::input::kblayout::{Layout, LayoutLists};

const ROW_HEIGHT: i32 = 72;
const ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const ROW_RADIUS: i32 = 12;
const HEADING_H: i32 = 40;
const GRIP_SIZE: i32 = 64;
/// The second list is a drop target even when empty: never under a row.
const LIST_MIN_ROWS: i32 = 1;
/// How far the finger travels before a release counts as a drop.
const DROP_MIN_TRAVEL: i32 = 8;
/// A held row this close to either end scrolls the page by EDGE_STEP.
const EDGE_PX: i32 = 70;
const EDGE_STEP: i32 = 18;
const COUNT: usize = Layout::COUNT;

#[derive(Clone, Copy)]
struct Entry {
    row: Obj,
    name: Obj,
    grip: Obj,
}

#[derive(Clone, Copy)]
struct Drag {
    ghost: Obj,
    layout: Layout,
    moved: bool,
    from: lv_point_t,
    grab_dx: i32,
    grab_dy: i32,
}

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static PAGE: Ui<Option<Obj>> = Ui::new(None);
static BODY: Ui<Option<Obj>> = Ui::new(None);
static OTHERS_HEADING: Ui<Option<Obj>> = Ui::new(None);
static DRAG_LAYER: Ui<Option<Obj>> = Ui::new(None);
static ENTRIES: Ui<[Option<Entry>; COUNT]> = Ui::new([None; COUNT]);
/// Which layout each row shows, rebuilt at every repaint so the drag reads
/// them rather than a number baked in at build time.
static ROW_LAYOUT: Ui<[Layout; COUNT]> = Ui::new([Layout::English; COUNT]);
static ROW_COUNT: Ui<usize> = Ui::new(0);
static DRAG: Ui<Option<Drag>> = Ui::new(None);
/// The lists as saved, reread on every open.
static LISTS: UiRef<Option<LayoutLists>> = UiRef::new(None);

pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

fn lists() -> LayoutLists {
    LISTS.with(|l| l.clone()).unwrap_or_else(|| LayoutLists::load(&config::main(), &lang::current()))
}

fn reload() {
    let l = LayoutLists::load(&config::main(), &lang::current());
    LISTS.with(|s| *s = Some(l));
}

/// Where each part of the canvas starts: the second heading follows the
/// first list, so both move as layouts cross between them.
fn others_heading_y(in_use: usize) -> i32 {
    HEADING_H + in_use as i32 * ROW_PITCH + 8
}

fn others_top(in_use: usize) -> i32 {
    others_heading_y(in_use) + HEADING_H
}

/// The list and position a drop at `y` (canvas coordinates) means: true for
/// "in use".
fn drop_target(y: i32, in_use: usize) -> (bool, usize) {
    if y < others_heading_y(in_use) {
        (true, ((y - HEADING_H + ROW_PITCH / 2) / ROW_PITCH).max(0) as usize)
    } else {
        (false, ((y - others_top(in_use) + ROW_PITCH / 2) / ROW_PITCH).max(0) as usize)
    }
}

fn refresh() {
    let l = lists();
    let (in_use, others) = (l.in_use(), l.others());
    let entries = ENTRIES.get();
    let mut layouts = ROW_LAYOUT.get();
    let mut n = 0;
    for (i, lay) in in_use.iter().enumerate().take(COUNT) {
        layouts[n] = *lay;
        if let Some(e) = entries[n] {
            e.row.y(HEADING_H + i as i32 * ROW_PITCH);
        }
        n += 1;
    }
    for (i, lay) in others.iter().enumerate() {
        if n >= COUNT {
            break;
        }
        layouts[n] = *lay;
        if let Some(e) = entries[n] {
            e.row.y(others_top(in_use.len()) + i as i32 * ROW_PITCH);
        }
        n += 1;
    }
    ROW_LAYOUT.set(layouts);
    ROW_COUNT.set(n);
    let t = theme::theme();
    for (i, e) in entries.iter().enumerate() {
        let Some(e) = e else { continue };
        e.row.hidden(i >= n);
        if i < n {
            e.name.text(layouts[i].name());
            // The first in use is the one every keyboard opens in, and the
            // accent says so: otherwise the order would look like a preference.
            e.name.style_text_color(if i == 0 { t.accent } else { t.text_primary }, 0);
        }
    }
    if let Some(h) = OTHERS_HEADING.get() {
        h.y(others_heading_y(in_use.len()));
    }
    if let Some(b) = BODY.get() {
        let below = (others.len() as i32).max(LIST_MIN_ROWS);
        b.height(others_top(in_use.len()) + below * ROW_PITCH + 8);
    }
}

/// The ghost where the finger holds it. The difference is read back rather
/// than computed, so nothing here has to know the parent's insets.
fn ghost_follow(d: &Drag, p: lv_point_t) {
    let here = d.ghost.coords();
    let dx = (p.x - d.grab_dx) - here.x1;
    let dy = (p.y - d.grab_dy) - here.y1;
    d.ghost.pos(d.ghost.get_x() + dx, d.ghost.get_y() + dy);
}

fn drop_at(layout: Layout, p: lv_point_t) {
    let Some(body) = BODY.get() else { return };
    let y = p.y - body.coords().y1;
    let mut l = lists();
    let (in_use, at) = drop_target(y, l.in_use().len());
    {
        let mut c = config::main();
        if in_use {
            l.move_in_use(layout, at, &mut c);
        } else {
            l.move_others(layout, at, &mut c);
        }
    }
    LISTS.with(|s| *s = Some(l));
    // An open keyboard may be typing in a layout just taken out of use.
    keyboard::refresh_layout();
}

fn edge_scroll(p: lv_point_t) {
    let Some(page) = PAGE.get() else { return };
    let view = page.coords();
    let step = if p.y < view.y1 + EDGE_PX {
        -EDGE_STEP
    } else if p.y > view.y2 - EDGE_PX {
        EDGE_STEP
    } else {
        return;
    };
    let scroll = page.scroll_y();
    let limit = scroll + page.scroll_bottom();
    let wanted = (scroll + step).clamp(0, limit.max(0));
    if wanted != scroll {
        page.scroll_to_y(wanted, false);
    }
}

fn indev_point() -> lv_point_t {
    let mut p = lv_point_t::default();
    let indev = unsafe { lv_indev_active() };
    if !indev.is_null() {
        unsafe { lv_indev_get_point(indev, &mut p) };
    }
    p
}

fn drag_event(code: lv_event_code_t, grip: Obj) {
    let p = indev_point();
    if code == LV_EVENT_PRESSED {
        let entries = ENTRIES.get();
        let Some(index) = (0..ROW_COUNT.get()).find(|&i| entries[i].is_some_and(|e| e.grip == grip)) else { return };
        let row = entries[index].unwrap().row;
        let layout = ROW_LAYOUT.get()[index];
        let area = row.coords();
        // A copy on the drag layer, because the row lives on a clipping
        // canvas; the original stays, dimmed, until the drop decides.
        let ghost = Obj::new_obj(DRAG_LAYER.obj());
        ghost.size(row.get_width(), ROW_HEIGHT);
        ghost.add_style(&STYLE_CARD, 0);
        ghost.style_radius(ROW_RADIUS, 0);
        ghost.style_border_width(2, 0);
        ghost.style_border_color(theme::theme().accent, 0);
        ghost.style_shadow_width(0, 0);
        ghost.style_pad_hor(20, 0);
        ghost.scrollable(false);
        let l = Obj::label(ghost);
        l.text(layout.name());
        l.add_style(&STYLE_TEXT, 0);
        l.style_text_font(font::ui24(), 0);
        l.align(LV_ALIGN_LEFT_MID, 0, 0);
        let d = Drag { ghost, layout, moved: false, from: p, grab_dx: p.x - area.x1, grab_dy: p.y - area.y1 };
        ghost_follow(&d, p);
        row.style_opa(OPA_40, 0);
        DRAG.set(Some(d));
        return;
    }
    let Some(mut d) = DRAG.get() else { return };
    if code == LV_EVENT_PRESSING {
        edge_scroll(p);
        ghost_follow(&d, p);
        if (p.y - d.from.y).abs() > DROP_MIN_TRAVEL || (p.x - d.from.x).abs() > DROP_MIN_TRAVEL {
            d.moved = true;
            DRAG.set(Some(d));
        }
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        DRAG.set(None);
        d.ghost.delete();
        for e in ENTRIES.get().iter().flatten() {
            e.row.remove_local_prop(lv::prop::OPA, 0);
        }
        if code == LV_EVENT_RELEASED && d.moved {
            drop_at(d.layout, p);
        }
        lv::async_call(refresh);
    }
}

fn make_heading(parent: Obj, key: &str, y: i32) -> Obj {
    let l = Obj::label(parent);
    l.text(&lang::tr(key));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui22(), 0);
    l.pos(4, y + 10);
    l
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "keyboard_layout");
    PAGE.set(Some(container));

    let width = cfg.screen_width - 2 * cfg.padding;
    let body = Obj::new_obj(container);
    body.width(width);
    body.height(ROW_PITCH);
    body.style_bg_opa(0, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    BODY.set(Some(body));

    make_heading(body, "in_use", 0);
    OTHERS_HEADING.set(Some(make_heading(body, "kblayout_others", 0)));

    let mut entries = [None; COUNT];
    for e in entries.iter_mut() {
        let row = Obj::new_obj(body);
        row.size(width, ROW_HEIGHT);
        row.x(0);
        row.add_style(&STYLE_CARD, 0);
        row.style_radius(ROW_RADIUS, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(20, 0);
        row.scrollable(false);

        let name = Obj::label(row);
        name.add_style(&STYLE_TEXT, 0);
        name.style_text_font(font::ui24(), 0);
        name.align(LV_ALIGN_LEFT_MID, 0, 0);

        // The handle: not a button, it does nothing when tapped. It is the
        // part of the row that can be taken hold of, and looks like it.
        let grip = Obj::new_obj(row);
        grip.size(GRIP_SIZE, ROW_HEIGHT);
        grip.align(LV_ALIGN_RIGHT_MID, 20, 0);
        grip.style_bg_opa(0, 0);
        grip.style_border_width(0, 0);
        grip.style_pad_all(0, 0);
        grip.scrollable(false);
        grip.clickable(true);
        // A drag that starts on the grip carries the row, not the page.
        grip.scroll_chain_ver(false);
        grip.scroll_chain_hor(false);
        let icon = Obj::image(grip);
        icon.src(&*ICON_GRIP);
        icon.add_style(&STYLE_ICON, 0);
        icon.style_image_recolor_opa(lv::OPA_COVER, 0);
        icon.center();
        for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
            grip.on(code, |e| drag_event(e.code(), e.current_target()));
        }
        *e = Some(Entry { row, name, grip });
    }
    ENTRIES.set(entries);

    // Over everything and transparent to the finger: only the ghost is on it.
    let layer = Obj::new_obj(screen);
    layer.size(lv::pct(100), lv::pct(100));
    layer.pos(0, 0);
    layer.style_bg_opa(0, 0);
    layer.style_border_width(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.clickable(false);
    layer.ignore_layout(true);
    DRAG_LAYER.set(Some(layer));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        reload();
        refresh();
    });
    switcher::attach_back_gesture(Some(screen));
    reload();
    refresh();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_land_in_the_right_list() {
        // Two in use: rows at 40 and 120, the second heading at 208.
        assert_eq!(drop_target(40, 2), (true, 0));
        assert_eq!(drop_target(125, 2), (true, 1));
        assert_eq!(drop_target(0, 2), (true, 0));
        assert_eq!(others_top(2), 248);
        assert_eq!(drop_target(250, 2), (false, 0));
        assert_eq!(drop_target(250 + ROW_PITCH, 2), (false, 1));
    }
}
