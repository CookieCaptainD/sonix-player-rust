//! Cover Flow (coverflow.c): a column of records over the Musica grid, the
//! middle one facing the viewer, the others turned away from it.
//!
//! The turn is a true projection: a square tilted away from a camera becomes
//! a trapezoid whose picture crowds towards the far edge, which LVGL's affine
//! transforms cannot draw, so every frame of a drag works one out per pixel.
//! Only the two records either side of the middle are ever part way round,
//! and their heights add up to a constant, so the cost per frame is bounded:
//! MID_W * (MID_W + LEAN_H) pixels, and nothing while the column is still.
//!
//! What turns is the RECORD: a square built once per place, the card with the
//! artwork (or the album glyph) printed on it, so the container turns with
//! the picture and a record whose cover has not arrived shows blank.
//!
//! The sheet slides up from the bottom edge of the Musica page, following the
//! finger as the control centre does. Its buffers exist only while it is up.

use crate::lv::{self, font, sys::*, Anim, Event, Image, Obj, Timer, Ui, UiRef, SIZE_CONTENT};
use crate::lv::{OPA_20, OPA_60, OPA_COVER};
use crate::nowplaying::cover::{self, CoverImage};
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{scrolltext, switcher, topbar};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::core::mem::BigBuf;
use sonix_system::core::utils;
use sonix_system::library::library::{self, Filter, Index, List, Order, Row};
use sonix_system::playback::{device_state, playlist};
use std::ffi::c_void;

// Two above the middle and two below fit; one more is carried, since the
// column is walked through the positions in between.
const BEFORE: usize = 2;
const SLOTS: usize = 6;

/// The record: the size a square is decoded, built and drawn at.
const MID_W: i32 = 210;
/// A fully turned record's height, and its far edge as a share of the near.
const LEAN_H: i32 = 90;
const FAR_PCT: i64 = 62;
/// The colour left at the far edge, out of 256; the fall is a square root, so
/// the near part keeps its colour and the darkening gathers at the far edge.
const FAR_SHADE: u32 = 178;

// Less than the middle record is tall on purpose: the next one tucks behind.
const PITCH_NEAR: i64 = 118;
const PITCH_FAR: i64 = 86;
/// The finger's travel per record.
const STEP_PX: i64 = 96;
const DRAG_COMMIT_PX: i32 = 8;
// The throw: carries on at the finger's speed and settles on a record.
const FLING_MS: i64 = 260;
const SETTLE_MS: u32 = 220;
const FLING_MAX_PLACES: i32 = 6;
// The band of the Musica page the opening pull starts in, and its commit.
const EDGE_H: i32 = 56;
const EDGE_COMMIT_PX: i32 = 12;
// The grip at the top.
const BAR_TOP: i32 = 2;
const BAR_HIT_W: i32 = 180;
const BAR_HIT_H: i32 = 46;
const SHEET_MS: u32 = 260;
// The turn, and the card behind the record.
const FLIP_MS: u32 = 130;
const BACK_W: i32 = 380;
const BACK_PAD: i32 = 18;
const BACK_BODY_W: i32 = BACK_W - 2 * BACK_PAD;
const BACK_H_MIN: i32 = 120;
const BACK_LIST_MAX: i32 = 400;
const BACK_ROW_H: i32 = 50;
const BACK_ROWS: usize = 64;
const BACK_RADIUS: i32 = 16;

/// The scroll position, in 16.16 of a place.
const ONE: i32 = 65536;

// The light under the middle record: an A8 map with a squared fall to exactly
// nothing and an ordered dither against RGB565 banding, recoloured per album.
// Painted round a rectangle inside the record, following its height.
const GLOW_INSET: i32 = 12;
const GLOW_MIN_H: i32 = 10;
const GLOW_RADIUS: i32 = 20;
const GLOW_REACH: i32 = 52;
const GLOW_OPA: i64 = 210;
const GLOW_DITHER: i32 = 5;
const GLOW_MAX_W: i32 = MID_W - 2 * GLOW_INSET + 2 * GLOW_REACH;
const GLOW_MAX_H: i32 = GLOW_MAX_W;

/// One window of album rows around the middle.
const WINDOW: usize = 16;

// ---------------------------------------------------------------------------
// The projection
//
// For a square standing at an angle about a horizontal axis, with t the
// distance down the result (0 near, 1 far) and s the far edge's width over the
// near one:
//
//     denom = (1 - t) + t*s      the width of this row, as a share of the near
//                                edge (linear: the sides stay straight)
//     v     = t*s / denom        the source row shown here: the perspective,
//                                why the far half carries more of the picture
//
// The angle is not quantised. Fixed point 16.16, 64-bit only per row.
// ---------------------------------------------------------------------------

/// The far edge that goes with a height, in 16.16 of the near edge. In 16.16
/// and not percent: percent stuttered just as a record came to the front.
fn height_to_far(height: i32) -> i32 {
    let turn = (MID_W - height) as i64;
    let span = (MID_W - LEAN_H) as i64;
    let full = (FAR_PCT << 16) / 100;
    (65536 - ((65536 - full) * turn) / span) as i32
}

/// Square root in 16.16, by halving the interval; once per row.
fn isqrt16(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let (mut lo, mut hi) = (0i64, 65536i64);
    while lo < hi {
        let mid = (lo + hi + 1) >> 1;
        if mid * mid <= (x as i64) << 16 {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo as i32
}

/// Turns `src` (a MID_W square, RGB565) into a trapezoid `height` tall in
/// `dst` (RGB565A8: the colour map, then the alpha map). A record below the
/// middle leans with its bottom edge nearest, so the table is walked
/// backwards, and the picture with it.
fn warp_square(src: &[u16], height: i32, near_bottom: bool, dst: &mut [u8]) {
    const W: i32 = MID_W;
    let wu = W as usize;
    let rgb_bytes = wu * height as usize * 2;
    let s = height_to_far(height) as i64;
    let (rgb, alpha) = dst.split_at_mut(rgb_bytes);

    for y in 0..height {
        // The centre of the row, not its top edge.
        let row_in_table = if near_bottom { height - 1 - y } else { y } as i64;
        let t = ((2 * row_in_table + 1) << 16) / (2 * height as i64);
        let ts = (t * s) >> 16;
        let denom = (65536 - t) + ts;
        let mut v = (ts << 16) / denom;
        if near_bottom {
            v = 65536 - v;
        }
        // Brightness follows the width, through a square root. A record facing
        // the viewer has no far edge and keeps all its colour.
        let span = 65536 - s;
        let shade = if span > 0 {
            let lit = (((denom - s) << 16) / span).max(0) as i32;
            FAR_SHADE + (((256 - FAR_SHADE) as i64 * isqrt16(lit) as i64) >> 16) as u32
        } else {
            256
        };

        // The width in sixteenths, so both sides land on a fraction of a pixel.
        let mut width16 = ((W as i64 * denom) >> 12) as i32;
        let mut width = width16 >> 4;
        if width < 1 {
            width = 1;
            width16 = 16;
        }
        // What is left over beyond the whole pixels, half at each end.
        let edge = width16 & 15;
        let x0 = (W - width) / 2;
        let line = (((v * W as i64) >> 16) as i32).clamp(0, W - 1) as usize;

        let srow = &src[line * wu..line * wu + wu];
        let drow = &mut rgb[y as usize * wu * 2..(y as usize + 1) * wu * 2];
        let arow = &mut alpha[y as usize * wu..(y as usize + 1) * wu];

        // One run of solid between two runs of nothing.
        arow[..x0 as usize].fill(0);
        arow[x0 as usize..(x0 + width) as usize].fill(0xFF);
        arow[(x0 + width) as usize..].fill(0);
        // The fraction a row overhangs by, one pixel each side: the whole of
        // the antialiasing.
        let soft = (edge * 255 / 32) as u8;
        if soft != 0 {
            if x0 > 0 {
                arow[x0 as usize - 1] = soft;
            }
            if x0 + width < W {
                arow[(x0 + width) as usize] = soft;
            }
        }

        // Across the row the picture is stretched to the projected width.
        let step = ((W as i64) << 16) / width as i64;
        let mut u = step / 2;
        let mut put = |x: i32, c: u16| {
            let o = x as usize * 2;
            drow[o..o + 2].copy_from_slice(&c.to_ne_bytes());
        };
        let mut first = 0u16;
        let mut last = 0u16;
        for x in 0..width {
            let sx = ((u >> 16) as usize).min(wu - 1);
            u += step;
            let c = srow[sx] as u32;
            let r = (((c >> 11) & 0x1F) * shade) >> 8;
            let g = (((c >> 5) & 0x3F) * shade) >> 8;
            let b = ((c & 0x1F) * shade) >> 8;
            let px = ((r << 11) | (g << 5) | b) as u16;
            if x == 0 {
                first = px;
            }
            last = px;
            put(x0 + x, px);
        }
        // The soft pixels take their neighbour's colour, or both sides would
        // carry a dark fringe.
        if soft != 0 {
            if x0 > 0 {
                put(x0 - 1, first);
            }
            if x0 + width < W {
                put(x0 + width, last);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The face of a record: the card, and on it the artwork or the album glyph.
// ---------------------------------------------------------------------------

fn rgb565_of(c: lv_color_t) -> u16 {
    ((c.red as u16 & 0xF8) << 8) | ((c.green as u16 & 0xFC) << 3) | (c.blue as u16 >> 3)
}

fn face_u16(b: &mut [u8]) -> &mut [u16] {
    // A BigBuf is page-aligned, so the middle part is the whole buffer.
    let (pre, mid, _) = unsafe { b.align_to_mut::<u16>() };
    debug_assert!(pre.is_empty());
    mid
}

/// An ARGB8888 glyph over the card, tinted, at its own size: it must be
/// rasterised at the size it is drawn at (ICON_ALBUM_BIG).
fn face_draw_glyph(face: &mut [u16], glyph: &Image, tint: lv_color_t, opa: u32) {
    let h = glyph.0.header;
    let (gw, gh) = (h.w() as i32, h.h() as i32);
    if gw <= 0 || gh <= 0 || gw > MID_W || gh > MID_W {
        return;
    }
    let (ox, oy) = ((MID_W - gw) / 2, (MID_W - gh) / 2);
    let stride = h.stride() as usize;
    let data = unsafe { std::slice::from_raw_parts(glyph.0.data, stride * gh as usize) };
    let (tr_, tg, tb) = (tint.red as u32, tint.green as u32, tint.blue as u32);
    for y in 0..gh as usize {
        let srow = &data[y * stride..];
        let drow = &mut face[(oy as usize + y) * MID_W as usize + ox as usize..];
        for x in 0..gw as usize {
            let a = srow[x * 4 + 3] as u32 * opa / 255;
            if a == 0 {
                continue;
            }
            let c = drow[x] as u32;
            let r = ((c >> 11) & 0x1F) << 3;
            let g = ((c >> 5) & 0x3F) << 2;
            let b = (c & 0x1F) << 3;
            let r = (tr_ * a + r * (255 - a)) / 255;
            let g = (tg * a + g * (255 - a)) / 255;
            let b = (tb * a + b * (255 - a)) / 255;
            drow[x] = (((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)) as u16;
        }
    }
}

/// The artwork centred on the card, whatever its size: a sleeve that is not
/// square keeps its shape and the card shows round it.
fn face_draw_cover(face: &mut [u16], c: &CoverImage) {
    let img = c.image();
    let (w, h) = (img.width(), img.height());
    let px = c.pixels();
    if px.is_empty() || w <= 0 || h <= 0 {
        return;
    }
    let stride = (img.0.header.stride() / 2) as i32;
    let (ox, oy) = ((MID_W - w) / 2, (MID_W - h) / 2);
    let (x0, y0) = ((-ox).max(0), (-oy).max(0));
    let x1 = if ox + w > MID_W { MID_W - ox } else { w };
    let y1 = if oy + h > MID_W { MID_W - oy } else { h };
    for y in y0..y1 {
        let s = (y * stride + x0) as usize;
        let d = ((oy + y) * MID_W + ox + x0) as usize;
        let n = (x1 - x0) as usize;
        face[d..d + n].copy_from_slice(&px[s..s + n]);
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Slot {
    image: Option<Obj>, // the record: the only object a place has
    dsc: Box<Image>,    // points at `warp`; boxed, LVGL keeps the pointer
    face: Option<BigBuf>, // the square that turns, RGB565
    warp: Option<BigBuf>, // the turned copy, RGB565A8
    warp_max_h: i32,
    warp_h: i32, // -1: nothing drawn yet
    index: i32,  // the album bound, -1 for none
    requested: bool,
    settled: bool, // the worker answered, one way or the other
    has_cover: bool,
    tone: u32, // the sleeve's colour, for the glow
}

impl Slot {
    fn new() -> Slot {
        Slot {
            image: None,
            dsc: Box::new(Image::new(Image::header(0, 0, 0, 0), std::ptr::null(), 0)),
            face: None,
            warp: None,
            warp_max_h: LEAN_H,
            warp_h: -1,
            index: -1,
            requested: false,
            settled: false,
            has_cover: false,
            tone: 0,
        }
    }
}

static SLOT_S: UiRef<Vec<Slot>> = UiRef::new(Vec::new());

fn slots<R>(f: impl FnOnce(&mut Vec<Slot>) -> R) -> R {
    SLOT_S.with(f)
}

fn slot_image(i: usize) -> Option<Obj> {
    slots(|s| s.get(i).and_then(|s| s.image))
}

static SHEET: Ui<Option<Obj>> = Ui::new(None);
static VIEWPORT: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);

// The back of the record.
static BACK_VEIL: Ui<Option<Obj>> = Ui::new(None);
static BACK_CARD: Ui<Option<Obj>> = Ui::new(None);
static BACK_BODY: Ui<Option<Obj>> = Ui::new(None);
static BACK_TITLE: Ui<Option<Obj>> = Ui::new(None);
static BACK_SUB: Ui<Option<Obj>> = Ui::new(None);
static BACK_LIST: Ui<Option<Obj>> = Ui::new(None);
/// The name as the library spells it: a dotted label is not a name.
static BACK_ALBUM: UiRef<String> = UiRef::new(String::new());
static BACK_IX: UiRef<Option<Index>> = UiRef::new(None);
static FLIPPED: Ui<bool> = Ui::new(false);
static FLIPPING: Ui<bool> = Ui::new(false);

static ALBUMS: UiRef<Option<Index>> = UiRef::new(None);
static ALBUM_COUNT: Ui<i32> = Ui::new(0);
static SCROLL: Ui<i32> = Ui::new(0);
static SCROLL_MAX: Ui<i32> = Ui::new(0);
static CENTRE: Ui<i32> = Ui::new(0);
static MID_X: Ui<i32> = Ui::new(0);
static MID_Y: Ui<i32> = Ui::new(0);

struct Glow {
    obj: Option<Obj>,
    dsc: Box<Image>,
    map: Option<BigBuf>, // always GLOW_MAX_W wide
    map_w: i32,          // the caster it was painted for
    map_h: i32,
}

static GLOW: UiRef<Option<Glow>> = UiRef::new(None);
/// Filled in as the places are laid out: the record nearest the middle wins.
#[derive(Clone, Copy)]
struct GlowPick {
    best: i32,
    bottom: i32,
    height: i32,
    tone: u32,
}
static GLOW_PICK: Ui<GlowPick> = Ui::new(GlowPick { best: i32::MAX, bottom: 0, height: 0, tone: 0 });

static SHEET_H: Ui<i32> = Ui::new(0);
static SHEET_OPEN: Ui<bool> = Ui::new(false);
/// The buffers exist and the album list is open.
static SHEET_READY: Ui<bool> = Ui::new(false);

static ENABLED: Ui<Option<bool>> = Ui::new(None);

struct Window {
    first: i32,
    rows: Vec<Row>,
}
static WINDOW_S: UiRef<Window> = UiRef::new(Window { first: -1, rows: Vec::new() });

static LAYOUT_BASE: Ui<i32> = Ui::new(i32::MIN);
/// At most one thumbnail read per pass over the places (see slot_bind).
static SHORTCUT_TAKEN: Ui<bool> = Ui::new(false);

// ---------------------------------------------------------------------------
// The setting
// ---------------------------------------------------------------------------

pub fn enabled() -> bool {
    if let Some(e) = ENABLED.get() {
        return e;
    }
    let e = config::main().get_int("library", "coverflow", 0) != 0;
    ENABLED.set(Some(e));
    e
}

pub fn set_enabled(on: bool) {
    if enabled() == on {
        return;
    }
    ENABLED.set(Some(on));
    let mut c = config::main();
    c.set_int("library", "coverflow", on as i64);
    c.save();
}

// ---------------------------------------------------------------------------
// Faces
// ---------------------------------------------------------------------------

/// The record with its sleeve printed on it; the cover is not kept.
fn face_paint(s: &mut Slot, c: &CoverImage) {
    let Some(face) = s.face.as_deref_mut() else { return };
    let face = face_u16(face);
    face.fill(rgb565_of(theme::theme().surface));
    face_draw_cover(face, c);
    s.tone = cover::dominant_tone(c);
    s.has_cover = true;
    s.warp_h = -1;
}

/// The empty record: the card and the album glyph.
fn face_reset(s: &mut Slot) {
    let Some(face) = s.face.as_deref_mut() else { return };
    let face = face_u16(face);
    let t = theme::theme();
    face.fill(rgb565_of(t.surface));
    face_draw_glyph(face, &ICON_ALBUM_BIG, t.text_secondary, 90);
    s.tone = 0; // the glow falls back to the accent
    s.has_cover = false;
    s.warp_h = -1;
}

// ---------------------------------------------------------------------------
// The album window
// ---------------------------------------------------------------------------

/// The row at `index`, re-reading a window of WINDOW around it if needed:
/// the crate is walked, so the next read is nearly always nearby.
fn album_at(index: i32) -> Option<Row> {
    let count = ALBUM_COUNT.get();
    if index < 0 || index >= count {
        return None;
    }
    let cached = WINDOW_S.with(|w| {
        (w.first >= 0 && index >= w.first).then(|| w.rows.get((index - w.first) as usize).cloned()).flatten()
    });
    if cached.is_some() {
        return cached;
    }
    let first = (index - WINDOW as i32 / 2).min(count - WINDOW as i32).max(0);
    let rows = ALBUMS.with(|a| a.as_ref().map(|a| a.window(first as usize, WINDOW)).unwrap_or_default());
    WINDOW_S.with(|w| {
        w.first = if rows.is_empty() { -1 } else { first };
        w.rows = rows;
        (w.first >= 0).then(|| w.rows.get((index - w.first) as usize).cloned()).flatten()
    })
}

fn window_reset() {
    WINDOW_S.with(|w| {
        w.first = -1;
        w.rows.clear();
    });
}

fn has_path(r: &Row) -> Option<&str> {
    r.path.as_deref().filter(|p| !p.is_empty())
}

// ---------------------------------------------------------------------------
// The places
// ---------------------------------------------------------------------------

fn slot_id(i: usize) -> usize {
    coverloader::COVERFLOW_BASE + i
}

/// Where a place `d` (16.16) from the middle sits down the column.
fn place_offset(d: i32) -> i32 {
    let away = d.unsigned_abs() as i64;
    let near = away.min(ONE as i64);
    let far = (away - ONE as i64).max(0);
    let px = ((near * PITCH_NEAR + far * PITCH_FAR) >> 16) as i32;
    if d < 0 {
        -px
    } else {
        px
    }
}

/// Full height facing the viewer, LEAN_H a whole place away.
fn place_height(d: i32) -> i32 {
    let away = (d.unsigned_abs() as i64).min(ONE as i64);
    MID_W - ((away * (MID_W - LEAN_H) as i64) >> 16) as i32
}

/// Only the two either side of the middle ever face the viewer.
fn slot_max_height(i: usize) -> i32 {
    let away = if i <= BEFORE { BEFORE - i } else { i - BEFORE - 1 };
    if away == 0 {
        MID_W
    } else {
        LEAN_H
    }
}

/// Turns place `i`'s face to `height` and hands it to LVGL; nothing when the
/// height has not moved.
fn slot_turn(i: usize, height: i32) {
    let set = slots(|s| {
        let s = &mut s[i];
        let (Some(face), Some(warp), Some(image)) = (s.face.as_deref_mut(), s.warp.as_deref_mut(), s.image) else {
            return None;
        };
        let height = height.min(s.warp_max_h);
        if s.warp_h == height {
            return None;
        }
        warp_square(face_u16(face), height, i > BEFORE, warp);
        s.warp_h = height;
        let size = (MID_W * height * 3) as u32;
        *s.dsc = Image::new(Image::header(LV_COLOR_FORMAT_RGB565A8 as u32, MID_W as u32, height as u32, (MID_W * 2) as u32), warp.as_ptr(), size);
        Some((image, &*s.dsc as *const Image as *const c_void))
    });
    // The image cache is off, so the same descriptor with new contents is
    // simply read again.
    if let Some((image, dsc)) = set {
        image.src_raw(dsc);
    }
}

fn release(s: &mut Slot, i: usize) {
    if s.requested {
        coverloader::release(slot_id(i));
        s.requested = false;
    }
}

fn slot_bind(i: usize) {
    let scroll = SCROLL.get();
    let base = scroll >> 16;
    let index = base + i as i32 - BEFORE as i32;
    let d = ((i as i32 - BEFORE as i32) << 16) - (scroll - (base << 16));
    let Some(image) = slot_image(i) else { return };

    let Some(album) = album_at(index) else {
        slots(|s| {
            let s2 = &mut s[i];
            if s2.index != -1 {
                release(s2, i);
                s2.index = -1;
                s2.settled = false;
            }
        });
        image.hidden(true);
        return;
    };
    image.hidden(false);

    slots(|s| {
        let s = &mut s[i];
        if s.index != index {
            // A record this place never held: blank until its sleeve arrives.
            // The ones that merely moved came with their faces (faces_rotate).
            release(s, i);
            s.index = index;
            s.settled = false;
            face_reset(s);
        }
    });

    // The record arriving at the middle, if its sleeve is already in the
    // thumbnail database, is painted in this frame: thumb_cached never
    // decodes. One per pass, and only the two by the middle.
    let path = has_path(&album).map(str::to_owned);
    let settled = slots(|s| s[i].settled);
    if !settled && !SHORTCUT_TAKEN.get() && (i == BEFORE || i == BEFORE + 1) {
        if let Some(c) = path.as_deref().and_then(|p| cover::thumb_cached(p, MID_W)) {
            slots(|s| {
                let s = &mut s[i];
                face_paint(s, &c);
                s.settled = true;
                release(s, i);
            });
            SHORTCUT_TAKEN.set(true);
        }
    }

    // Everything else is asked for straight away, moving or not.
    slots(|s| {
        let s = &mut s[i];
        if !s.requested && !s.settled {
            match &path {
                Some(p) => {
                    coverloader::request(slot_id(i), p, MID_W);
                    s.requested = true;
                }
                None => s.settled = true,
            }
        }
    });

    let mut height = place_height(d);
    slot_turn(i, height);
    let (warp_h, tone) = slots(|s| (s[i].warp_h, s[i].tone));
    if warp_h > 0 {
        height = warp_h;
    }
    let y = MID_Y.get() + place_offset(d) - height / 2;
    image.pos(MID_X.get() - MID_W / 2, y);

    // The glow goes to the record nearest the middle, and swells as it comes
    // round: the height is how far round it is.
    let away = d.abs();
    let g = GLOW_PICK.get();
    if away < g.best {
        GLOW_PICK.set(GlowPick { best: away, bottom: y + height, height, tone });
    }
}

/// The column moved by `delta` places: five of six records are the same ones
/// a place along, so their faces move with them. The turned copy stays with
/// the place (above and below turn opposite ways) and is redone.
fn faces_rotate(delta: i32) {
    slots(|s| {
        for (i, sl) in s.iter_mut().enumerate() {
            // In-flight requests are addressed by slot: let them go.
            release(sl, i);
        }
        let mut taken: Vec<(Option<BigBuf>, bool, u32, i32, bool)> =
            s.iter_mut().map(|sl| (sl.face.take(), sl.has_cover, sl.tone, sl.index, sl.settled)).collect();
        let mut spare: Vec<Option<BigBuf>> = Vec::new();
        for (i, t) in taken.iter_mut().enumerate() {
            let to = i as i32 - delta;
            if to < 0 || to >= SLOTS as i32 {
                spare.push(t.0.take());
            }
        }
        for i in 0..SLOTS {
            let from = i as i32 + delta;
            let sl = &mut s[i];
            if (0..SLOTS as i32).contains(&from) {
                let t = &mut taken[from as usize];
                sl.face = t.0.take();
                sl.has_cover = t.1;
                sl.tone = t.2;
                sl.index = t.3;
                sl.settled = t.4;
            } else {
                sl.face = spare.pop().flatten();
                sl.index = -1;
                sl.settled = false;
                face_reset(sl);
            }
            sl.warp_h = -1;
        }
    });
}

/// Paints the alpha map for a caster gw x gh: each pixel's value comes from
/// how far it lies outside the rounded rectangle, a square root only in the
/// corners.
fn glow_paint(g: &mut Glow, gw: i32, gh: i32) {
    const BAYER: [i32; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let Some(map) = g.map.as_deref_mut() else { return };
    let (w, h) = (gw + 2 * GLOW_REACH, gh + 2 * GLOW_REACH);
    let (hw, hh) = (gw / 2, gh / 2);
    let r = GLOW_RADIUS.min(hw).min(hh);
    let (cx, cy) = (GLOW_REACH + hw, GLOW_REACH + hh);

    // (1 - d/reach) squared: arrives at nothing with no slope left.
    let fall: Vec<i32> = (0..=GLOW_REACH)
        .map(|d| {
            let inv = (256 - d * 256 / GLOW_REACH) as i64;
            ((GLOW_OPA * inv * inv) >> 16) as i32
        })
        .collect();
    let qxs: Vec<i32> = (0..w).map(|x| (x - cx).abs() - (hw - r)).collect();

    for y in 0..h {
        let qy = (y - cy).abs() - (hh - r);
        let row = &mut map[(y * GLOW_MAX_W) as usize..][..w as usize];
        let dither = &BAYER[((y & 3) * 4) as usize..][..4];
        for (x, out) in row.iter_mut().enumerate() {
            let qx = qxs[x];
            let d = if qx > 0 && qy > 0 {
                utils::isqrt32((qx * qx + qy * qy) as u32) as i32 - r
            } else {
                qx.max(qy) - r
            }
            .max(0);
            if d >= GLOW_REACH {
                *out = 0;
                continue;
            }
            let mut a = fall[d as usize];
            // Only where there is a band to break.
            if a > GLOW_DITHER && a < 255 - GLOW_DITHER {
                a += (dither[x & 3] - 8) * GLOW_DITHER / 8;
            }
            *out = a.clamp(0, 255) as u8;
        }
    }
    *g.dsc = Image::new(
        Image::header(LV_COLOR_FORMAT_A8 as u32, w as u32, h as u32, GLOW_MAX_W as u32),
        map.as_ptr(),
        (GLOW_MAX_W * h) as u32,
    );
}

/// Puts the light where the last pass over the places said it goes.
fn place_glow() {
    let pick = GLOW_PICK.get();
    let Some(obj) = GLOW.with(|g| g.as_ref().filter(|g| g.map.is_some()).and_then(|g| g.obj)) else { return };
    if pick.best == i32::MAX || ALBUM_COUNT.get() <= 0 {
        obj.hidden(true);
        return;
    }
    // Full only facing the front, none at all fully turned.
    let upright = (pick.height - LEAN_H).max(0);
    let opa = GLOW_OPA as i32 * upright / (MID_W - LEAN_H);
    if opa <= 0 {
        obj.hidden(true);
        return;
    }
    // Inside the record: what escapes is a ring. The width never changes.
    let gw = MID_W - GLOW_INSET * 2;
    let gh = (pick.height - GLOW_INSET * 2).max(GLOW_MIN_H);

    // Repainted only when the caster's shape changes.
    let repainted = GLOW.with(|g| {
        let g = g.as_mut()?;
        if gw == g.map_w && gh == g.map_h {
            return None;
        }
        glow_paint(g, gw, gh);
        g.map_w = gw;
        g.map_h = gh;
        Some(&*g.dsc as *const Image as *const c_void)
    });
    if let Some(dsc) = repainted {
        obj.src_raw(dsc);
        obj.invalidate();
    }

    let top = pick.bottom - pick.height + (pick.height - gh) / 2;
    obj.hidden(false);
    obj.pos(MID_X.get() - gw / 2 - GLOW_REACH, top - GLOW_REACH);
    // One map for every album: the colour is the recolour.
    let colour = if pick.tone != 0 { lv::hex(pick.tone) } else { theme::theme().accent };
    obj.style_image_recolor(colour, 0);
    obj.style_image_recolor_opa(OPA_COVER, 0);
    obj.style_image_opa(opa as u8, 0);
}

fn release_all_reset() {
    slots(|s| {
        for (i, sl) in s.iter_mut().enumerate() {
            release(sl, i);
            sl.index = -1;
            sl.settled = false;
            face_reset(sl);
        }
    });
}

fn relayout() {
    SHORTCUT_TAKEN.set(false);
    GLOW_PICK.set(GlowPick { best: i32::MAX, ..GLOW_PICK.get() });
    let base = SCROLL.get() >> 16;
    let lb = LAYOUT_BASE.get();
    let have_faces = slots(|s| s.first().is_some_and(|s| s.face.is_some()));
    if lb != i32::MIN && base != lb && have_faces {
        let delta = base - lb;
        if delta.abs() < SLOTS as i32 {
            faces_rotate(delta);
        } else {
            release_all_reset();
        }
    }
    LAYOUT_BASE.set(base);
    (0..SLOTS).for_each(slot_bind);
    place_glow();
}

fn refresh_title() {
    let name = album_at(CENTRE.get()).map(|r| r.name).unwrap_or_default();
    // The row's name is the album's value (name and key).
    scrolltext::set(TITLE.get(), library::album_title(&name));
    if let Some(e) = EMPTY.get() {
        e.hidden(ALBUM_COUNT.get() > 0);
    }
}

/// Moves the column and redraws it; the name follows the nearest record.
fn scroll_set(value: i32) {
    let value = value.clamp(0, SCROLL_MAX.get().max(0));
    if value == SCROLL.get() {
        return;
    }
    SCROLL.set(value);
    let nearest = (value + ONE / 2) >> 16;
    relayout();
    if nearest != CENTRE.get() {
        CENTRE.set(nearest);
        refresh_title();
    }
}

unsafe extern "C" fn scroll_anim(_var: *mut c_void, v: i32) {
    scroll_set(v);
}

fn poll_run(run: bool) {
    if let Some(t) = POLL.get() {
        if run {
            t.resume()
        } else {
            t.pause()
        }
    }
}

/// The column has come to rest.
fn scroll_idle() {
    relayout();
    poll_run(true);
}

unsafe extern "C" fn scroll_anim_done(_a: *mut lv_anim_t) {
    scroll_idle();
}

/// Collects what the worker finished; pauses itself once nothing is owed.
fn poll() {
    poll_run(false);
    if !SHEET_READY.get() {
        return;
    }
    let mut waiting = false;
    let mut changed = false;
    for i in 0..SLOTS {
        let pending = slots(|s| s[i].requested && !s[i].settled);
        if !pending {
            continue;
        }
        match coverloader::take(slot_id(i)) {
            Some(Some(img)) => {
                // Printed onto the record, then let go.
                slots(|s| {
                    face_paint(&mut s[i], &img);
                    s[i].settled = true;
                });
                changed = true;
            }
            Some(None) => slots(|s| s[i].settled = true), // no artwork: blank stays
            None => waiting = true,
        }
    }
    if changed {
        relayout();
    }
    if waiting {
        poll_run(true);
    }
}

// ---------------------------------------------------------------------------
// The back of the record: a tap on the middle cover turns it round to the
// album's tracks. Built from popover.c's pieces: a black veil at sixty per
// cent, a surface card, rows over a faint hairline.
// ---------------------------------------------------------------------------

fn track_clicked(index: usize) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return; // a swipe across the list
    }
    let ix = BACK_IX.with(|b| b.clone());
    let Some(ix) = ix.filter(|ix| index < ix.count()) else { return };
    // The queue is this album; the card keeps its own handle to draw from.
    if device_state::play_index(ix, index) {
        // Which record is playing, for "play consecutive albums".
        playlist::set_album(&BACK_ALBUM.with(|a| a.clone()));
        player::refresh_now_playing();
    }
    sheet_park();
    if let Some(p) = screens::PLAYER.get() {
        switcher::switch_screen(p);
    }
}

fn add_track_row(list: Obj, number: usize, name: &str) {
    let row = Obj::new_obj(list);
    row.remove_style_all();
    row.size(lv::pct(100), BACK_ROW_H);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.style_pad_column(12, 0);
    row.style_radius(8, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.scrollable(false);
    row.clickable(true);
    row.on(LV_EVENT_CLICKED, move |_| track_clicked(number - 1));

    // The running number stands in for the artwork the rows do not carry.
    let num = Obj::label(row);
    num.width(26);
    num.style_text_align(LV_TEXT_ALIGN_RIGHT, 0);
    num.add_style(&STYLE_TEXT_DIM, 0);
    num.style_text_font(font::ui18(), 0);
    num.text(&number.to_string());

    let label = Obj::label(row);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    // One line, always: a title on two lines grows into the next row.
    label.height(font::ui20().line_height());
    label.style_text_color(theme::theme().text_primary, 0);
    label.style_text_font(font::ui20(), 0);
    label.text(name);

    // A hairline under the row, travelling with it.
    let sep = Obj::new_obj(row);
    sep.remove_style_all();
    sep.size(lv::pct(100), 1);
    sep.style_bg_color(theme::theme().text_secondary, 0);
    sep.style_bg_opa(OPA_20, 0);
    sep.ignore_layout(true);
    sep.align(LV_ALIGN_BOTTOM_MID, 0, 0);
}

fn back_close_index() {
    BACK_IX.with(|b| *b = None);
}

fn back_fill(album: &str) {
    let list = BACK_LIST.obj();
    list.clean();
    back_close_index();
    BACK_ALBUM.with(|a| *a = album.to_owned());
    BACK_TITLE.obj().text(library::album_title(album));
    let sub = BACK_SUB.obj();
    sub.text("");
    if album.is_empty() {
        return;
    }
    let Some(ix) = Index::open(List::Tracks, Filter::Album, Some(album), Order::Default, false) else { return };
    let rows = ix.window(0, BACK_ROWS);
    BACK_IX.with(|b| *b = Some(ix));
    if let Some(a) = rows.first().and_then(|r| r.artist.as_deref()).filter(|a| !a.is_empty()) {
        sub.text(a);
    }
    for (i, r) in rows.iter().enumerate() {
        add_track_row(list, i + 1, &r.name);
    }
    // No hairline under the last row: it reads as a row that failed to load.
    if let Some(sep) = list.child(rows.len() as i32 - 1).and_then(|last| last.child(-1)) {
        sep.hidden(true);
    }

    // The card's height, worked out once: the turn moves only the width.
    let body = BACK_BODY.obj();
    body.update_layout();
    let height = (body.get_height() + 2 * BACK_PAD).max(BACK_H_MIN);
    let card = BACK_CARD.obj();
    card.height(height);
    card.align(LV_ALIGN_CENTER, 0, 0);
}

// Both halves of the turn narrow an object about its own middle.
unsafe extern "C" fn card_width(obj: *mut c_void, v: i32) {
    lv_obj_set_width(obj.cast(), v);
    lv_obj_align(obj.cast(), LV_ALIGN_CENTER as _, 0, 0);
}

unsafe extern "C" fn record_width(obj: *mut c_void, v: i32) {
    lv_image_set_scale_x(obj.cast(), (LV_SCALE_NONE as i64 * v as i64 / MID_W as i64) as u32);
    lv_obj_set_x(obj.cast(), MID_X.get() - MID_W / 2);
}

unsafe extern "C" fn back_grown(_a: *mut lv_anim_t) {
    FLIPPING.set(false);
}

unsafe extern "C" fn record_narrowed(_a: *mut lv_anim_t) {
    if let Some(i) = slot_image(BEFORE) {
        i.hidden(true);
    }
    let card = BACK_CARD.obj();
    card.width(0);
    card.align(LV_ALIGN_CENTER, 0, 0);
    let veil = BACK_VEIL.obj();
    veil.hidden(false);
    veil.move_foreground();
    Anim::new(card, card_width).values(0, BACK_W).duration(FLIP_MS).completed(back_grown).start();
}

fn flip_open() {
    let Some(album) = album_at(CENTRE.get()) else { return };
    if FLIPPING.get() || FLIPPED.get() || ALBUM_COUNT.get() <= 0 {
        return;
    }
    let Some(image) = slot_image(BEFORE) else { return };
    FLIPPING.set(true);
    FLIPPED.set(true);
    back_fill(&album.name);
    Anim::new(image, record_width).values(MID_W, 0).duration(FLIP_MS).completed(record_narrowed).start();
}

unsafe extern "C" fn record_widened(_a: *mut lv_anim_t) {
    if let Some(i) = slot_image(BEFORE) {
        lv_image_set_scale_x(i.raw(), LV_SCALE_NONE as u32);
    }
    FLIPPING.set(false);
    relayout();
}

unsafe extern "C" fn card_shrunk(_a: *mut lv_anim_t) {
    BACK_VEIL.obj().hidden(true);
    if let Some(i) = slot_image(BEFORE) {
        i.hidden(false);
        Anim::new(i, record_width).values(0, MID_W).duration(FLIP_MS).completed(record_widened).start();
    }
}

fn flip_close(animate: bool) {
    if !FLIPPED.replace(false) {
        return;
    }
    let card = BACK_CARD.obj();
    lv::anim_delete(card, Some(card_width));
    if let Some(i) = slot_image(BEFORE) {
        lv::anim_delete(i, Some(record_width));
    }
    if !animate {
        BACK_VEIL.obj().hidden(true);
        if let Some(i) = slot_image(BEFORE) {
            i.hidden(false);
        }
        unsafe { record_widened(std::ptr::null_mut()) };
        back_close_index();
        return;
    }
    FLIPPING.set(true);
    Anim::new(card, card_width).values(card.get_width(), 0).duration(FLIP_MS).completed(card_shrunk).start();
}

// ---------------------------------------------------------------------------
// The sheet. Not a page: it comes up over the Musica grid by the same three
// calls as the control centre. Its buffers come from BigBuf (mmap), so
// putting it away gives the pages back to the kernel.
// ---------------------------------------------------------------------------

const FACE_BYTES: usize = (MID_W * MID_W * 2) as usize;

fn buffers_free() {
    let images: Vec<Obj> = slots(|s| {
        for (i, sl) in s.iter_mut().enumerate() {
            release(sl, i);
            sl.face = None;
            sl.warp = None;
            sl.warp_h = -1;
            sl.index = -1;
            sl.settled = false;
            sl.has_cover = false;
        }
        s.iter().filter_map(|s| s.image).collect()
    });
    for i in images {
        i.src_raw(std::ptr::null());
    }
    // The halo's map goes too: it belongs to the sheet being up.
    let obj = GLOW.with(|g| {
        let g = g.as_mut()?;
        g.map = None;
        g.map_w = -1;
        g.map_h = -1;
        g.obj
    });
    if let Some(o) = obj {
        o.src_raw(std::ptr::null());
        o.hidden(true);
    }
}

fn buffers_alloc() -> bool {
    let ok = GLOW.with(|g| {
        let Some(g) = g.as_mut() else { return false };
        g.map = BigBuf::new((GLOW_MAX_W * GLOW_MAX_H) as usize);
        g.map_w = -1;
        g.map_h = -1;
        g.map.is_some()
    }) && slots(|s| {
        for (i, sl) in s.iter_mut().enumerate() {
            sl.warp_max_h = slot_max_height(i);
            sl.face = BigBuf::new(FACE_BYTES);
            sl.warp = BigBuf::new((MID_W * sl.warp_max_h * 3) as usize);
            if sl.face.is_none() || sl.warp.is_none() {
                return false;
            }
            sl.index = -1;
            sl.warp_h = -1;
            sl.settled = false;
            sl.requested = false;
            face_reset(sl);
        }
        true
    });
    if !ok {
        buffers_free();
    }
    ok
}

/// The record in the middle when the crate was put away, by value, kept in
/// [library] coverflow_album across restarts.
static REMEMBERED: UiRef<Option<String>> = UiRef::new(None);

fn remembered() -> String {
    REMEMBERED.with(|r| r.get_or_insert_with(|| config::main().get("library", "coverflow_album").unwrap_or("").to_owned()).clone())
}

fn remember_centre() {
    let Some(row) = album_at(CENTRE.get()).filter(|r| !r.name.is_empty()) else { return };
    if row.name == remembered() {
        return;
    }
    REMEMBERED.with(|r| *r = Some(row.name.clone()));
    let mut c = config::main();
    c.set("library", "coverflow_album", &row.name);
    c.save();
}

/// Everything the sheet needs before it is seen, animated in or dragged.
fn sheet_prepare() -> bool {
    if SHEET_READY.get() {
        return true;
    }
    if !library::is_open() {
        gui::notify_no_card();
        return false;
    }
    if !buffers_alloc() {
        return false;
    }
    let albums = Index::open(List::Albums, Filter::None, None, Order::Default, false);
    let count = albums.as_ref().map_or(0, |a| a.count() as i32);
    let at = Some(remembered()).filter(|r| !r.is_empty()).and_then(|r| albums.as_ref().and_then(|a| a.find_name(&r)));
    ALBUMS.with(|a| *a = albums);
    ALBUM_COUNT.set(count);
    SCROLL_MAX.set(if count > 0 { (count - 1) << 16 } else { 0 });
    window_reset();
    SCROLL.set(0);
    CENTRE.set(0);
    if let Some(at) = at.map(|a| a as i32).filter(|a| *a > 0 && *a < count) {
        SCROLL.set(at << 16);
        CENTRE.set(at);
    }
    LAYOUT_BASE.set(i32::MIN);
    SHEET_READY.set(true);

    relayout();
    refresh_title();
    poll_run(true);

    let sheet = SHEET.obj();
    sheet.hidden(false);
    sheet.move_foreground();
    // The clock, battery and volume belong over the sheet.
    topbar::bring_to_front();
    true
}

/// Puts everything down, once slid away or when the screen is taken.
fn sheet_park() {
    let sheet = SHEET.obj();
    lv::anim_delete(sheet, None);
    lv::anim_delete(VIEWPORT.obj(), Some(scroll_anim));
    SHEET_OPEN.set(false);
    sheet.y(SHEET_H.get());
    sheet.hidden(true);
    if !SHEET_READY.get() {
        return;
    }
    flip_close(false);
    back_close_index();
    remember_centre();
    poll_run(false);
    buffers_free();
    ALBUMS.with(|a| *a = None);
    ALBUM_COUNT.set(0);
    window_reset();
    LAYOUT_BASE.set(i32::MIN);
    SHEET_READY.set(false);
}

unsafe extern "C" fn sheet_anim_y(obj: *mut c_void, v: i32) {
    lv_obj_set_y(obj.cast(), v);
}

unsafe extern "C" fn sheet_parked(_a: *mut lv_anim_t) {
    if !SHEET_OPEN.get() {
        sheet_park();
    }
}

fn sheet_slide_to(y: i32, animate: bool) {
    let sheet = SHEET.obj();
    lv::anim_delete(sheet, Some(sheet_anim_y));
    if !animate {
        sheet.y(y);
        if !SHEET_OPEN.get() {
            sheet_park();
        }
        return;
    }
    Anim::new(sheet, sheet_anim_y)
        .values(sheet.get_y(), y)
        .duration(SHEET_MS)
        .path(lv_anim_path_ease_out)
        .completed(sheet_parked)
        .start();
}

static DRAG_FROM_Y: Ui<i32> = Ui::new(0);
static SHEET_DRAGGING: Ui<bool> = Ui::new(false);

fn sheet_drag_begin() -> bool {
    if SHEET_DRAGGING.get() {
        return true;
    }
    let sheet = SHEET.obj();
    lv::anim_delete(sheet, Some(sheet_anim_y));
    if !SHEET_OPEN.get() && !sheet_prepare() {
        return false;
    }
    SHEET_DRAGGING.set(true);
    let from = if SHEET_OPEN.get() { 0 } else { SHEET_H.get() };
    DRAG_FROM_Y.set(from);
    sheet.y(from);
    true
}

fn sheet_drag_update(dy: i32) {
    if SHEET_DRAGGING.get() {
        SHEET.obj().y((DRAG_FROM_Y.get() + dy).clamp(0, SHEET_H.get()));
    }
}

/// A quarter of the travel decides it, in whichever direction it started.
fn sheet_drag_end() {
    if !SHEET_DRAGGING.replace(false) {
        return;
    }
    let from = DRAG_FROM_Y.get();
    let h = SHEET_H.get();
    let travel = SHEET.obj().get_y() - from;
    let open = if from == 0 { travel < h / 4 } else { travel < -h / 4 };
    SHEET_OPEN.set(open);
    sheet_slide_to(if open { 0 } else { h }, true);
}

pub fn open() {
    if SHEET_OPEN.get() || !sheet_prepare() {
        return;
    }
    SHEET_OPEN.set(true);
    SHEET.obj().y(SHEET_H.get());
    sheet_slide_to(0, true);
}

// ---------------------------------------------------------------------------
// The gesture on the column
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ColumnDrag {
    start: (i32, i32),
    start_scroll: i32,
    last_y: i32,
    last_tick: u32,
    velocity: i32, // 16.16 pixels per millisecond
    tracking: bool,
    engaged: bool,
}
static COLUMN: Ui<ColumnDrag> =
    Ui::new(ColumnDrag { start: (0, 0), start_scroll: 0, last_y: 0, last_tick: 0, velocity: 0, tracking: false, engaged: false });

fn point() -> Option<(i32, i32)> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut p = lv_point_t { x: 0, y: 0 };
    unsafe { lv_indev_get_point(indev, &mut p) };
    Some((p.x, p.y))
}

fn column_drag(e: Event) {
    let Some(p) = point() else { return };
    let code = e.code();
    let mut c = COLUMN.get();
    if code == LV_EVENT_PRESSED {
        lv::anim_delete(VIEWPORT.obj(), Some(scroll_anim)); // a finger stops a throw
        COLUMN.set(ColumnDrag {
            start: p,
            start_scroll: SCROLL.get(),
            last_y: p.1,
            last_tick: unsafe { lv_tick_get() },
            velocity: 0,
            tracking: ALBUM_COUNT.get() > 0 && !FLIPPED.get() && !FLIPPING.get(),
            engaged: false,
        });
        return;
    }
    if !c.tracking {
        return;
    }
    let dy = p.1 - c.start.1;

    if code == LV_EVENT_PRESSING {
        if !c.engaged {
            let adx = (p.0 - c.start.0).abs();
            if dy.abs() < DRAG_COMMIT_PX || dy.abs() <= adx {
                return;
            }
            c.engaged = true;
            // The travel that armed the drag must not jump the column.
            c.start_scroll = SCROLL.get() + (((dy as i64) << 16) / STEP_PX) as i32;
        }
        let now = unsafe { lv_tick_get() };
        let elapsed = now.wrapping_sub(c.last_tick);
        if elapsed > 0 {
            // Smoothed: one stray sample at the lift must not decide the throw.
            let sample = ((((p.1 - c.last_y) as i64) << 16) / elapsed as i64) as i32;
            c.velocity += (sample - c.velocity) / 2;
            c.last_y = p.1;
            c.last_tick = now;
        }
        COLUMN.set(c);
        scroll_set(c.start_scroll - (((dy as i64) << 16) / STEP_PX) as i32);
        return;
    }

    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        c.tracking = false;
        if !c.engaged {
            COLUMN.set(c);
            // A tap: on the middle record it turns it round.
            if code == LV_EVENT_RELEASED && !player::sheet_drag_active() && !switcher::back_drag_active() {
                if let Some(m) = slot_image(BEFORE).map(Obj::coords) {
                    if p.0 >= m.x1 && p.0 <= m.x2 && p.1 >= m.y1 && p.1 <= m.y2 {
                        flip_open();
                    }
                }
            }
            return;
        }
        c.engaged = false;
        if unsafe { lv_tick_elaps(c.last_tick) } > 80 {
            c.velocity = 0; // the finger stopped before it lifted
        }
        COLUMN.set(c);
        let limit = FLING_MAX_PLACES * ONE;
        let coast = ((c.velocity as i64 * FLING_MS) / STEP_PX).clamp(-limit as i64, limit as i64) as i32;
        let scroll = SCROLL.get();
        let target = scroll - coast;
        let rounded = (((target + ONE / 2) >> 16) << 16).clamp(0, SCROLL_MAX.get().max(0));
        let travel = (rounded - scroll).abs();
        if travel == 0 {
            scroll_idle();
            return;
        }
        let ms = (SETTLE_MS + ((travel as i64 * 40) >> 16) as u32).min(700);
        Anim::new(VIEWPORT.obj(), scroll_anim)
            .values(scroll, rounded)
            .duration(ms)
            .path(lv_anim_path_ease_out)
            .completed(scroll_anim_done)
            .start();
    }
}

// ---------------------------------------------------------------------------
// The grip at the top: the way out, following the finger down.
// ---------------------------------------------------------------------------

static BAR_START: Ui<i32> = Ui::new(0);
static BAR_TRACKING: Ui<bool> = Ui::new(false);

fn bar_drag(e: Event) {
    let Some(p) = point() else { return };
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        BAR_START.set(p.1);
        BAR_TRACKING.set(!FLIPPING.get());
        return;
    }
    if !BAR_TRACKING.get() {
        return;
    }
    if code == LV_EVENT_PRESSING {
        if !SHEET_DRAGGING.get() {
            flip_close(false);
            sheet_drag_begin();
        }
        sheet_drag_update(p.1 - BAR_START.get());
    } else if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        BAR_TRACKING.set(false);
        sheet_drag_end();
    }
}

// ---------------------------------------------------------------------------
// The pull that brings the sheet up. It lives on the Musica grid itself and
// only starts from the bottom band; a tap is untouched, since nothing happens
// until the finger has travelled upwards.
// ---------------------------------------------------------------------------

/// From the recognised pull until a tick after the gesture's last event: the
/// tile it started on still gets its CLICKED, and must ignore it.
static EDGE_COMMITTED: Ui<bool> = Ui::new(false);

pub fn drag_active() -> bool {
    EDGE_COMMITTED.get()
}

/// A scrolling page would take the pull as a scroll of its own: while a press
/// from the band is watched, the page and the chain up are held still, and
/// get back exactly what they had.
#[derive(Clone, Copy)]
struct Held {
    page: Option<Obj>,
    scrollable: bool,
    chain_ver: bool,
}
static HELD: Ui<Held> = Ui::new(Held { page: None, scrollable: false, chain_ver: false });

fn page_hold(page: Obj) {
    let (scrollable, chain_ver) =
        unsafe { (lv_obj_has_flag(page.raw(), LV_OBJ_FLAG_SCROLLABLE), lv_obj_has_flag(page.raw(), LV_OBJ_FLAG_SCROLL_CHAIN_VER)) };
    HELD.set(Held { page: Some(page), scrollable, chain_ver });
    page.scrollable(false);
    page.scroll_chain_ver(false);
}

fn page_release() {
    let h = HELD.get();
    if let Some(p) = h.page {
        p.scrollable(h.scrollable);
        p.scroll_chain_ver(h.chain_ver);
        HELD.set(Held { page: None, ..h });
    }
}

#[derive(Clone, Copy)]
struct Edge {
    tracking: bool,
    armed: bool,
    start: (i32, i32),
}
static EDGE: Ui<Edge> = Ui::new(Edge { tracking: false, armed: false, start: (0, 0) });

fn edge_drag(e: Event, band: i32) {
    let Some(p) = point() else { return };
    let code = e.code();
    let mut s = EDGE.get();
    if code == LV_EVENT_PRESSED {
        page_release();
        let tracking = enabled() && !SHEET_OPEN.get() && p.1 >= band;
        EDGE.set(Edge { tracking, armed: false, start: p });
        if tracking {
            page_hold(e.current_target());
        }
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        page_release();
    }
    if !s.tracking {
        return;
    }
    let dy = p.1 - s.start.1;

    if code == LV_EVENT_PRESSING {
        if !s.armed {
            // Heading down: a scroll of the page, not a pull.
            if dy >= EDGE_COMMIT_PX {
                EDGE.set(Edge { tracking: false, ..s });
                page_release();
                return;
            }
            let adx = (p.0 - s.start.0).abs();
            if dy > -EDGE_COMMIT_PX || -dy <= adx {
                return;
            }
            if !sheet_drag_begin() {
                EDGE.set(Edge { tracking: false, ..s });
                page_release();
                return;
            }
            s.armed = true;
            EDGE.set(s);
            EDGE_COMMITTED.set(true);
        }
        // The travel that armed it counts: the sheet is under the finger.
        sheet_drag_update(dy);
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        let armed = s.armed;
        EDGE.set(Edge { tracking: false, armed: false, ..s });
        if armed {
            sheet_drag_end();
            // A tick later: the tap this swallows has been discarded by then.
            lv::async_call(|| EDGE_COMMITTED.set(false));
        }
    }
}

/// The pull from the bottom band of `grid` (the Musica page's grid).
pub fn attach_edge(grid: Obj, cfg: &GuiConfig) {
    let band = cfg.screen_height - EDGE_H;
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        grid.on(code, move |e| edge_drag(e, band));
    }
}

// ---------------------------------------------------------------------------
// Building it
// ---------------------------------------------------------------------------

/// The theme changed: the card is PAINTED into every face, so the faces are
/// thrown away and asked for again.
fn refresh_theme() {
    if let Some(t) = TITLE.get() {
        t.style_text_color(theme::theme().text_primary, 0);
    }
    if !SHEET_READY.get() {
        return;
    }
    release_all_reset();
    LAYOUT_BASE.set(i32::MIN);
    relayout();
    poll_run(true);
}

pub fn init(cfg: &GuiConfig) {
    SHEET_H.set(cfg.screen_height);

    let sheet = Obj::new_obj(lv::layer_top());
    sheet.remove_style_all();
    sheet.add_style(&STYLE_SCREEN, 0);
    sheet.size(cfg.screen_width, cfg.screen_height);
    sheet.pos(0, cfg.screen_height);
    sheet.scrollable(false);
    sheet.hidden(true);
    // A press on the sheet must not reach what it covers.
    sheet.clickable(true);
    SHEET.set(Some(sheet));

    // The grip, under the status bar; the column may not reach it.
    let bar_hit = Obj::new_obj(sheet);
    bar_hit.remove_style_all();
    bar_hit.size(BAR_HIT_W, BAR_HIT_H);
    bar_hit.align(LV_ALIGN_TOP_MID, 0, cfg.top_bar_height + BAR_TOP);
    bar_hit.scrollable(false);
    bar_hit.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        bar_hit.on(code, bar_drag);
    }
    let bar = Obj::image(bar_hit);
    bar.src(&*ICON_CONTROL_CENTER_LINE);
    bar.add_style(&STYLE_ICON, 0);
    bar.style_image_opa(OPA_60, 0);
    bar.align(LV_ALIGN_TOP_MID, 0, 0);

    // Everything that scrolls is clipped to this.
    let top = cfg.top_bar_height + BAR_TOP + BAR_HIT_H;
    let bottom = 74; // the album name below the crate
    let height = cfg.screen_height - top - bottom;
    let viewport = Obj::new_obj(sheet);
    viewport.remove_style_all();
    viewport.size(cfg.screen_width, height);
    viewport.pos(0, top);
    viewport.scrollable(false);
    viewport.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        viewport.on(code, column_drag);
    }
    VIEWPORT.set(Some(viewport));
    MID_X.set(cfg.screen_width / 2);
    // From the numbers: a size just set has not been laid out yet.
    MID_Y.set(height / 2);

    // The light, behind all six records. An image, not a plain object: it
    // covers the middle record and must not swallow its presses.
    let glow = Obj::image(viewport);
    glow.hidden(true);
    GLOW.with(|g| {
        *g = Some(Glow {
            obj: Some(glow),
            dsc: Box::new(Image::new(Image::header(0, 0, 0, 0), std::ptr::null(), 0)),
            map: None,
            map_w: -1,
            map_h: -1,
        })
    });

    let mut v = Vec::with_capacity(SLOTS);
    for _ in 0..SLOTS {
        let mut s = Slot::new();
        let image = Obj::image(viewport);
        image.event_bubble(true);
        image.hidden(true);
        s.image = Some(image);
        v.push(s);
    }
    let images: Vec<Obj> = v.iter().filter_map(|s| s.image).collect();
    SLOT_S.with(|s| *s = v);
    // Nearest last, so the middle sits on top; set once, the order never
    // changes.
    for away in (0..=SLOTS).rev() {
        for (i, img) in images.iter().enumerate() {
            if (i as i32 - BEFORE as i32).unsigned_abs() as usize == away {
                img.move_foreground();
            }
        }
    }

    // One line that travels when the name outgrows it.
    let title = Obj::label(sheet);
    title.width(cfg.screen_width - 2 * cfg.padding);
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    title.style_text_font(font::ui24(), 0);
    scrolltext::apply(Some(title));
    title.align(LV_ALIGN_BOTTOM_MID, 0, -34);
    TITLE.set(Some(title));

    let empty = Obj::label(sheet);
    empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty.width(cfg.screen_width - 2 * cfg.padding);
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.text(&tr("library_empty_note"));
    empty.align(LV_ALIGN_CENTER, 0, 0);
    empty.hidden(true);
    EMPTY.set(Some(empty));

    // The back of the record, built once.
    let veil = Obj::new_obj(sheet);
    veil.remove_style_all();
    veil.size(lv::pct(100), lv::pct(100));
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.scrollable(false);
    veil.clickable(true);
    veil.hidden(true);
    veil.on(LV_EVENT_CLICKED, |_| flip_close(true));
    BACK_VEIL.set(Some(veil));

    let card = Obj::new_obj(veil);
    card.add_style(&STYLE_CARD, 0);
    card.size(BACK_W, BACK_H_MIN);
    card.style_radius(BACK_RADIUS, 0);
    // STYLE_CARD sets colours only; LVGL's default border and outline stay.
    card.style_border_width(0, 0);
    card.style_outline_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(0, 0);
    card.align(LV_ALIGN_CENTER, 0, 0);
    card.scrollable(false);
    // A scroll of the list is not a tap on the veil.
    card.event_bubble(false);
    card.clickable(true);
    BACK_CARD.set(Some(card));

    // At a width that never changes: the card narrows over it and clips it,
    // so the turn does not re-flow the text.
    let body = Obj::new_obj(card);
    body.remove_style_all();
    body.width(BACK_BODY_W);
    body.height(SIZE_CONTENT);
    body.flex_flow(LV_FLEX_FLOW_COLUMN);
    body.style_pad_row(0, 0);
    body.align(LV_ALIGN_CENTER, 0, 0);
    body.scrollable(false);
    body.event_bubble(true);
    BACK_BODY.set(Some(body));

    // The shared styles, so the card follows the theme.
    let bt = Obj::label(body);
    bt.long_mode(LV_LABEL_LONG_MODE_DOTS);
    bt.width(lv::pct(100));
    bt.add_style(&STYLE_TEXT, 0);
    bt.style_text_font(font::ui24_bold(), 0);
    BACK_TITLE.set(Some(bt));

    let bs = Obj::label(body);
    bs.long_mode(LV_LABEL_LONG_MODE_DOTS);
    bs.width(lv::pct(100));
    bs.add_style(&STYLE_TEXT_DIM, 0);
    bs.style_text_font(font::ui18(), 0);
    bs.style_pad_top(2, 0);
    bs.style_pad_bottom(12, 0);
    BACK_SUB.set(Some(bs));

    let list = Obj::new_obj(body);
    list.remove_style_all();
    list.width(lv::pct(100));
    list.height(SIZE_CONTENT);
    // Short records make a short card; long ones stop here and scroll.
    list.style_max_height(BACK_LIST_MAX, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.style_pad_row(0, 0);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    BACK_LIST.set(Some(list));

    // One frame: how long a record entering from an edge stays blank after
    // its cover is read. Pauses itself once nothing is owed.
    let t = Timer::new(33, |_| poll());
    t.pause();
    POLL.set(Some(t));

    refresh_theme();
    theme::register_refresh(refresh_theme);
    coverloader::start();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_shapes() {
        assert_eq!(height_to_far(MID_W), 65536);
        assert_eq!(height_to_far(LEAN_H), ((FAR_PCT << 16) / 100) as i32);
        assert_eq!(isqrt16(65536), 65536);
        assert_eq!(isqrt16(16384), 32768);
        assert_eq!(place_height(0), MID_W);
        assert_eq!(place_height(3 * ONE), LEAN_H);
        assert_eq!(place_offset(ONE), PITCH_NEAR as i32);
        assert_eq!(place_offset(-2 * ONE), -(PITCH_NEAR + PITCH_FAR) as i32);
    }

    #[test]
    fn warp_facing_is_a_copy() {
        let src: Vec<u16> = (0..(MID_W * MID_W) as u32).map(|i| (i % 65521) as u16).collect();
        let mut dst = vec![0u8; (MID_W * MID_W * 3) as usize];
        warp_square(&src, MID_W, false, &mut dst);
        let alpha = &dst[(MID_W * MID_W * 2) as usize..];
        assert!(alpha.iter().all(|a| *a == 0xFF));
        let px = |i: usize| u16::from_ne_bytes([dst[i * 2], dst[i * 2 + 1]]);
        assert_eq!(px(0), src[0]);
        assert_eq!(px((MID_W * MID_W - 1) as usize), src[(MID_W * MID_W - 1) as usize]);
    }

    #[test]
    fn builds_and_paints_a_blank_record() {
        crate::testutil::with_lvgl(|| {
            let cfg = GuiConfig { screen_width: 480, screen_height: 720, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            assert!(!drag_active());
            // A face by hand: the card colour round the glyph.
            let mut s = Slot::new();
            s.face = BigBuf::new(FACE_BYTES);
            face_reset(&mut s);
            let face = face_u16(s.face.as_deref_mut().unwrap());
            assert_eq!(face[0], rgb565_of(theme::theme().surface));
        });
    }

    #[test]
    fn warp_turned_narrows_the_far_edge() {
        let src = vec![0xFFFFu16; (MID_W * MID_W) as usize];
        let mut dst = vec![0u8; (MID_W * LEAN_H * 3) as usize];
        warp_square(&src, LEAN_H, false, &mut dst);
        let alpha = &dst[(MID_W * LEAN_H * 2) as usize..];
        let solid = |y: i32| alpha[(y * MID_W) as usize..][..MID_W as usize].iter().filter(|a| **a == 0xFF).count();
        assert!(solid(0) > solid(LEAN_H - 1));
        assert!(solid(LEAN_H - 1) < MID_W as usize * 70 / 100);
    }
}
