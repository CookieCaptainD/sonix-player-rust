//! Laying a page out: lines across (rows) or, for a book set the Japanese way,
//! columns down.
//!
//! A page is however many blocks fit on the screen, found by measuring and not
//! guessed: each block is built as a spangroup, asked how tall it would be at
//! the page's width, and added while there is room. A block taller than what is
//! left is cut at the last word that fits, by halving over the same
//! measurement -- a handful of measurements per page, nothing next to drawing.

use super::logic::{self, Pos};
use super::*;
use crate::nowplaying::cover::{self, Fit};
use sonix_system::ebook::{Align, Block, BlockType, Chapter, Span, STYLE_BOLD, STYLE_ITALIC};
use std::ffi::c_void;

/// How tall a picture may be, as a fraction of the screen. Taller cannot be
/// paginated around: a page of nothing but a clipped picture.
const IMAGE_MAX_HEIGHT_NUM: i32 = 3;
const IMAGE_MAX_HEIGHT_DEN: i32 = 4;

/// What build_block() made, so it can be measured before any layout pass.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Text,
    /// The decoded height: an image is LV_SIZE_CONTENT and its height is not
    /// resolved until a layout pass, which has not happened while measuring.
    Image(i32),
    Rule,
}

pub(super) fn span_at(ch: &Chapter, i: u32) -> Span {
    ch.spans.get(i as usize).copied().unwrap_or_default()
}

fn block_at(ch: &Chapter, i: u32) -> Block {
    ch.blocks.get(i as usize).copied().unwrap_or_default()
}

pub(super) fn block_count(bk: &Book) -> u32 {
    bk.chapter().map_or(0, |c| c.blocks.len() as u32)
}

fn block_chars(ch: &Chapter, b: &Block) -> u32 {
    (0..b.span_count).map(|s| span_at(ch, b.first_span + s).length).sum()
}

// The air a block asks for above and below itself. Functions rather than
// numbers written twice, because build_block() styles with them and the
// layout measures with them: if the two drift apart, a page overflows by
// exactly the difference.
fn block_margin_top(b: &Block) -> i32 {
    match b.kind {
        BlockType::Rule | BlockType::Heading | BlockType::Image => OPT_SIZE.get() / 2,
        _ => 0,
    }
}

fn block_margin_bottom(b: &Block) -> i32 {
    let size = OPT_SIZE.get();
    match b.kind {
        BlockType::Rule | BlockType::Image => size / 2,
        // A whole line under a heading, two thirds of one between paragraphs:
        // a third reads as one wall of text, a whole one costs a line a page.
        BlockType::Heading => size,
        _ => size * 2 / 3,
    }
}

fn margins(obj: Obj, b: &Block) {
    obj.style_margin_top(block_margin_top(b), 0);
    obj.style_margin_bottom(block_margin_bottom(b), 0);
}

// ---------------------------------------------------------------------------
// pictures
//
// A picture is its own block, so pagination measures it like any other. It is
// decoded straight to the size it is drawn at (a 2000 px illustration never
// exists at 2000 px here), and what is decoded belongs to the object showing
// it: hooked to its deletion rather than tracked in a list, because a page's
// objects are cleaned in several places and a list would have to be right in
// all of them.
// ---------------------------------------------------------------------------

fn build_image(parent: Obj, bk: &mut Book, b: &Block, width: i32) -> Option<(Obj, Kind)> {
    if b.span_count == 0 {
        return None;
    }
    let path = {
        let ch = bk.chapter()?;
        let t = ch.span_text(&span_at(ch, b.first_span));
        String::from_utf8_lossy(&t[..t.len().min(511)]).into_owned()
    };
    let bytes = bk.load_image(&path).filter(|v| !v.is_empty())?;
    let box_h = SCREEN_H.get() * IMAGE_MAX_HEIGHT_NUM / IMAGE_MAX_HEIGHT_DEN;
    // CONTAIN and not COVER: a diagram or a map cropped to fill a box has lost
    // the part that mattered.
    let img = Box::new(cover::load_image_memory(&bytes, width, box_h, Fit::Contain)?);
    drop(bytes);

    let obj = Obj::image(parent);
    obj.src(img.image());
    obj.clickable(false);
    margins(obj, b);
    let h = img.h();
    // The closure owns the pixels; LVGL drops it when the object goes.
    obj.on(LV_EVENT_DELETE, move |_| {
        let _ = &img;
    });
    Some((obj, Kind::Image(h)))
}

/// Builds one block in `parent` with `chars` characters of its text from
/// `from` (u32::MAX for all of it). None when there was nothing to draw.
pub(super) fn build_block(parent: Obj, bk: &mut Book, b: &Block, from: u32, chars: u32, width: i32) -> Option<(Obj, Kind)> {
    match b.kind {
        BlockType::Rule => {
            let rule = Obj::new_obj(parent);
            rule.remove_style_all();
            rule.size(width / 3, 2);
            rule.style_bg_color(ink_colour(), 0);
            rule.style_bg_opa(lv::OPA_30, 0);
            rule.clickable(false);
            margins(rule, b);
            return Some((rule, Kind::Rule));
        }
        // All there or on the next page: never cut, so `from`/`chars` mean
        // nothing to it.
        BlockType::Image => return build_image(parent, bk, b, width),
        _ => {}
    }

    let size = OPT_SIZE.get();
    let indent = b.indent as i32 * size;
    let group = Obj::from_raw(unsafe { lv_spangroup_create(parent.raw()) })?;
    // A page is nothing but spangroups: left clickable they take every press
    // and the page underneath -- which is what turns -- never hears a tap.
    group.clickable(false);
    unsafe {
        lv_spangroup_set_overflow(group.raw(), LV_SPAN_OVERFLOW_CLIP as _);
        lv_obj_set_style_margin_left(group.raw(), indent, 0);
    }
    // A fixed width and the height of the content: the lines wrap at the width.
    group.size(width - indent, lv::SIZE_CONTENT);
    group.style_text_line_space(OPT_LINE.get(), 0);
    margins(group, b);
    // A heading is centred because that is what a heading looks like; anything
    // else only if the book's stylesheet says so.
    if b.kind == BlockType::Heading || b.align == Align::Centre {
        group.style_text_align(LV_TEXT_ALIGN_CENTER as _, 0);
    } else if b.align == Align::Right {
        group.style_text_align(LV_TEXT_ALIGN_RIGHT as _, 0);
    }

    let ink = ink_colour();
    let word = OPT_WORD.get();
    let gap = GAP.get();
    let mut seen = 0u32; // characters of this block already passed
    let mut taken = 0u32; // characters put into the group
    let mut any = false;
    if let Some(ch) = bk.chapter() {
        for s in 0..b.span_count {
            if taken >= chars {
                break;
            }
            let sp = span_at(ch, b.first_span + s);
            let mut start = 0;
            let mut len = sp.length;
            // Skip the part of the block that belongs to the previous page.
            if seen + len <= from {
                seen += len;
                continue;
            }
            if seen < from {
                start = from - seen;
                len -= start;
            }
            seen += sp.length;
            len = len.min(chars - taken);
            if len == 0 {
                continue;
            }
            taken += len;

            let text = ch.span_text(&sp);
            let a = (start as usize).min(text.len());
            let e = (a + len as usize).min(text.len());
            // A copy (set_span_text copies), never pointing into the chapter,
            // which is gone at the next chapter while this may still be drawn.
            let mut piece = logic::widen_spaces(&text[a..e], word, gap);
            piece.retain(|&c| c != 0);
            piece.push(0);
            let bold = sp.style & STYLE_BOLD != 0 || b.kind == BlockType::Heading;
            let italic = sp.style & STYLE_ITALIC != 0 || b.kind == BlockType::Quote;
            unsafe {
                let span = lv_spangroup_add_span(group.raw());
                if span.is_null() {
                    break;
                }
                lv_spangroup_set_span_text(group.raw(), span, piece.as_ptr().cast());
                let style = lv_span_get_style(span);
                lv_style_set_text_font(style, ebookfonts::face(bold, italic).0);
                lv_style_set_text_color(style, ink);
            }
            any = true;
        }
    }
    if !any {
        group.delete();
        return None;
    }
    unsafe { lv_spangroup_refresh(group.raw()) };
    Some((group, Kind::Text))
}

/// How tall a built block wants to be, asked without drawing -- the whole
/// reason the page can be measured before it is shown.
fn height_of(obj: Obj, kind: Kind, width: i32) -> i32 {
    match kind {
        Kind::Text => unsafe { lv_spangroup_get_expand_height(obj.raw(), width) },
        Kind::Image(h) => h,
        Kind::Rule => 2,
    }
}

/// The last word of `b` that still fits in `room`, as a character count;
/// halving, so two thousand characters cost eleven measurements.
fn chars_that_fit(parent: Obj, bk: &mut Book, b: &Block, from: u32, available: u32, width: i32, room: i32) -> u32 {
    let inner = width - b.indent as i32 * OPT_SIZE.get();
    let (mut low, mut high) = (0u32, available);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let h = match build_block(parent, bk, b, from, mid, width) {
            Some((probe, kind)) => {
                let h = height_of(probe, kind, inner);
                probe.delete();
                h
            }
            None => 0,
        };
        if h <= room {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let Some(ch) = bk.chapter() else { return low };
    let spans: Vec<&[u8]> = (0..b.span_count).map(|s| ch.span_text(&span_at(ch, b.first_span + s))).collect();
    logic::break_back(&spans, from, low, available)
}

/// Fills `box_` with as much of the chapter as fits from `start`. Returns where
/// the next page begins and whether the chapter ran out. Takes the box rather
/// than using the page box because the slide lays the arriving page out in
/// the other box while this one is still being read.
fn lay_out_rows(box_: Obj, bk: &mut Book, start: Pos) -> (Pos, bool) {
    box_.clean();
    let margin = OPT_MARGIN.get();
    let size = OPT_SIZE.get();
    let width = SCREEN_W.get() - 2 * margin;
    let budget = SCREEN_H.get() - 2 * margin - bar_space();
    let mut used = 0;
    let count = block_count(bk);
    let (mut block, mut offset) = (start.block, start.offset);

    while block < count {
        let Some(b) = bk.chapter().map(|c| block_at(c, block)) else { break };
        let available = bk.chapter().map_or(0, |c| block_chars(c, &b));
        if offset > available {
            offset = 0;
        }
        let remaining = available - offset;
        let inner = width - b.indent as i32 * size;

        let whole = build_block(box_, bk, &b, offset, remaining.max(1), width);
        let h = whole.map_or(0, |(o, k)| height_of(o, k, inner) + block_margin_top(&b) + block_margin_bottom(&b));

        if b.kind == BlockType::Image {
            // All on this page or all on the next: no cutting a picture at a word.
            let Some((obj, _)) = whole else {
                block += 1; // one the book names but does not have
                offset = 0;
                continue;
            };
            if used + h <= budget {
                used += h;
                block += 1;
                offset = 0;
                continue;
            }
            obj.delete();
            if used > 0 {
                break; // whole, on the next page
            }
            // An empty page and it still does not fit: shown anyway and
            // clipped, since a page with nothing on it cannot be turned past.
            build_block(box_, bk, &b, 0, u32::MAX, width);
            block += 1;
            offset = 0;
            break;
        }

        if whole.is_some() && used + h <= budget {
            used += h;
            block += 1;
            offset = 0;
            continue;
        }

        // It does not fit whole: cut it, or -- if the page is still empty and
        // not one line fits -- put it on anyway, for the same reason as above.
        if let Some((obj, _)) = whole {
            obj.delete();
        }
        // The bottom margin is not reserved for a block being cut: it falls
        // below the last line, where clipping costs nothing.
        let room = budget - used - block_margin_top(&b);
        let mut fits = if remaining > 0 { chars_that_fit(box_, bk, &b, offset, remaining, width, room) } else { 0 };
        if fits == 0 {
            if used > 0 {
                break; // on the next page, whole
            }
            fits = remaining;
        }
        build_block(box_, bk, &b, offset, fits, width);
        offset += fits;
        // The cut swallowed the rest of the block: without moving on, the next
        // page would start with nothing to draw, and so would every one after.
        if offset >= available {
            block += 1;
            offset = 0;
        }
        break;
    }
    (Pos::new(block, offset), block >= count)
}

// ---------------------------------------------------------------------------
// Vertical pages
//
// A Japanese book whose spine runs right to left is set the way it was
// printed: columns read top to bottom, the first on the right, pages turned
// towards the left. LVGL lays text out in lines only, so a vertical page is
// one object drawing its letters itself, one lv_draw_letter() each, at places
// worked out here. Latin and the marks that run along a line are turned a
// quarter; brackets take their vertical forms when the face has them;
// commas, full stops and the small kana move within their cell (see logic.rs).
//
// The position is the same block and byte offset the rows keep, so bookmarks,
// the strip and the saved place work unchanged.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct VGlyph {
    x: i16, // the middle of the baseline, from the page's top left
    y: i16,
    rotation: i16, // 0, or 900 on its side
    bold: bool,
    cp: u32,
}

/// The space between two columns: half an em plus the line spacing.
fn column_pitch(em: i32) -> i32 {
    em + em / 2 + OPT_LINE.get()
}

fn glyph_dsc(font: Font, cp: u32) -> Option<lv_font_glyph_dsc_t> {
    if font.0.is_null() {
        return None;
    }
    let mut g: lv_font_glyph_dsc_t = unsafe { std::mem::zeroed() };
    unsafe { lv_font_get_glyph_dsc(font.0, &mut g, cp, 0) }.then_some(g)
}

/// Where a letter goes in its cell, whose top is `y` on the column centred on
/// `centre_x`: the point lv_draw_letter() takes (the middle of the baseline,
/// which is also what it turns about), and how far down the column it takes.
fn place_letter(font: Font, cp: u32, em: i32, centre_x: i32, y: i32, sideways: bool) -> (i32, i32, i32) {
    if sideways {
        // Turned a quarter clockwise it runs down as long as it was wide, and
        // the middle of its em box (0.38 em above the baseline) comes to the
        // column's centre line.
        let adv = glyph_dsc(font, cp).map_or(0, |g| g.adv_w as i32);
        let adv = if adv > 0 { adv } else { em / 2 };
        return (centre_x - em * 38 / 100, y + adv / 2, adv);
    }
    let (dx, dy) = logic::corner_shift(cp).unwrap_or((0, 0));
    (centre_x + em * dx / 1000, y + em * 88 / 100 + em * dy / 1000, em)
}

fn vpage(box_: Obj, width: i32, height: i32, glyphs: Vec<VGlyph>) {
    let obj = Obj::new_obj(box_);
    obj.remove_style_all();
    obj.size(width, height);
    obj.clickable(false);
    obj.on(LV_EVENT_DRAW_MAIN, move |e| unsafe {
        let layer = lv_event_get_layer(e.0);
        if layer.is_null() {
            return;
        }
        let area = e.current_target().coords();
        let ink = ink_colour();
        for g in &glyphs {
            let mut dsc: lv_draw_letter_dsc_t = std::mem::zeroed();
            lv_draw_letter_dsc_init(&mut dsc);
            dsc.font = ebookfonts::face(g.bold, false).0;
            dsc.color = ink;
            dsc.unicode = g.cp;
            dsc.rotation = g.rotation as _;
            let at = lv_point_t { x: area.x1 + g.x as i32, y: area.y1 + g.y as i32 };
            lv_draw_letter(layer, &mut dsc, &at);
        }
    });
}

fn lay_out_columns(box_: Obj, bk: &mut Book, start: Pos) -> (Pos, bool) {
    box_.clean();
    let margin = OPT_MARGIN.get();
    let width = SCREEN_W.get() - 2 * margin;
    let height = SCREEN_H.get() - 2 * margin - bar_space();
    let em = ebookfonts::size().max(1);
    let pitch = column_pitch(em);
    let columns = if width >= em { (width - em) / pitch + 1 } else { 1 };

    let count = block_count(bk);
    let (mut block, mut offset) = (start.block, start.offset);
    let mut end: Option<Pos> = None;
    let mut glyphs: Vec<VGlyph> = Vec::new();
    let mut col = 0;
    let mut col_used = false;
    let mut page_used = false;
    let mut picture = false;

    'blocks: while block < count {
        let Some(b) = bk.chapter().map(|c| block_at(c, block)) else { break };
        if b.kind == BlockType::Image {
            // A picture is a page of its own.
            if !page_used {
                build_image(box_, bk, &b, width);
                picture = true;
                block += 1;
            }
            break;
        }
        if b.kind == BlockType::Rule {
            block += 1;
            offset = 0;
            continue;
        }

        // Every block begins a column of its own; a heading sits one em lower.
        let top = b.indent as i32 * em + if b.kind == BlockType::Heading { em } else { 0 };
        if col_used {
            col += 1;
            col_used = false;
        }
        if col >= columns {
            break;
        }
        let mut y = top;
        let Some(ch) = bk.chapter() else { break };
        let mut seen = 0u32;
        for s in 0..b.span_count {
            let sp = span_at(ch, b.first_span + s);
            let text = ch.span_text(&sp);
            if seen + sp.length <= offset {
                seen += sp.length;
                continue;
            }
            let mut at = offset.saturating_sub(seen) as usize;
            let bold = sp.style & STYLE_BOLD != 0 || b.kind == BlockType::Heading;
            let font = ebookfonts::face(bold, false);
            while at < text.len() {
                let here = seen + at as u32; // where this letter starts in the block
                let cp = logic::utf8_take(text, &mut at);
                if cp == u32::from('\n') {
                    col += 1;
                    y = top;
                    col_used = false;
                    if col >= columns {
                        end = Some(Pos::new(block, seen + at as u32));
                        break 'blocks;
                    }
                    continue;
                }
                if matches!(cp, 0x20 | 0x09 | 0x0D) && !col_used {
                    continue; // no blank at the head of a column
                }

                let mut sideways = false;
                let mut drawn = cp;
                let form = logic::vertical_form(cp);
                if form != 0 {
                    if glyph_dsc(font, form).is_some_and(|g| g.adv_w > 0) {
                        drawn = form;
                    } else {
                        sideways = true;
                    }
                } else {
                    sideways = logic::turns_sideways(cp);
                }

                let mut centre_x = width - em / 2 - col * pitch;
                let (mut gx, mut gy, mut adv) = place_letter(font, drawn, em, centre_x, y, sideways);
                let overflows = y + adv > height;
                let lonely_opener = logic::opens(cp) && col_used && y + adv + em > height;
                if (overflows && !(logic::hangs(cp) && col_used)) || lonely_opener {
                    col += 1;
                    y = b.indent as i32 * em;
                    if col >= columns {
                        end = Some(Pos::new(block, here));
                        break 'blocks;
                    }
                    centre_x = width - em / 2 - col * pitch;
                    (gx, gy, adv) = place_letter(font, drawn, em, centre_x, y, sideways);
                }
                glyphs.push(VGlyph {
                    x: gx as i16,
                    y: gy as i16,
                    rotation: if sideways { 900 } else { 0 },
                    bold,
                    cp: drawn,
                });
                y += adv;
                col_used = true;
                page_used = true;
            }
            seen += sp.length;
        }
        block += 1;
        offset = 0;
    }

    if !picture {
        vpage(box_, width, height, glyphs);
    }
    let mut end = end.unwrap_or(Pos::new(block, 0));
    // A page must move the reading on, or the next turn shows it again.
    if end == start && start.block < count {
        end = Pos::new(start.block + 1, 0);
    }
    (end, end.block >= count)
}

/// The page layout for the book open: lines across, or columns down.
pub(super) fn lay_out(box_: Obj, bk: &mut Book, start: Pos) -> (Pos, bool) {
    if TATEGAKI.get() {
        lay_out_columns(box_, bk, start)
    } else {
        lay_out_rows(box_, bk, start)
    }
}

/// Which block an object of the scrolling list is (or NOT_A_BLOCK).
pub(super) fn set_block_index(obj: Obj, i: usize) {
    obj.set_user_data(i as *mut c_void);
}
