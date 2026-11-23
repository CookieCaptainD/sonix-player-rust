//! The three arrangements (Standard, Waveform, Studio), the colours taken
//! from the sleeve, and the shape of the track. One set of widgets moved
//! between parents, never two pages: the title, the star and the transport
//! carry behaviour, and a copy would be a second place for it to be wrong.

use super::*;
use crate::lv::prop;

/// The picture at the width of the screen and the note standing in for it;
/// Studio hides both (its sleeve is a smaller picture of its own).
pub(super) fn cover_show(have: bool) {
    let w = w();
    let studio = LAYOUT_STUDIO_NOW.get();
    if let Some(c) = w.cover_img {
        c.hidden(!(have && !studio));
    }
    if let Some(p) = w.cover_placeholder {
        p.hidden(!(!have && !studio));
    }
}

/// With artwork the controls sit on the always-dark blurred backdrop: the
/// chrome goes light in both themes, by local props removed again after.
pub(super) fn set_over_cover(on: bool) {
    CHROME_OVER_COVER.set(on);
    let w = w();
    for o in [w.song_title, w.elapsed_label, w.remaining_label].into_iter().flatten() {
        if on {
            o.style_text_color(crate::lv::WHITE, 0);
        } else {
            o.remove_local_prop(prop::TEXT_COLOR, 0);
        }
    }
    for o in [w.song_artist, w.format_label, w.queue_position_label].into_iter().flatten() {
        if on {
            o.style_text_color(crate::lv::rgb(200, 200, 200), 0);
        } else {
            o.remove_local_prop(prop::TEXT_COLOR, 0);
        }
    }
    for o in [w.prev_icon, w.next_icon].into_iter().flatten() {
        if on {
            o.tint(crate::lv::WHITE);
        } else {
            o.remove_local_prop(prop::IMAGE_RECOLOR, 0);
            o.remove_local_prop(prop::IMAGE_RECOLOR_OPA, 0);
        }
    }
    // The disc: white over artwork and in the dark theme; dark only in the
    // light theme without a cover (white on near-white is invisible).
    if let Some(b) = w.play_btn {
        let t = theme::theme();
        b.style_bg_color(if on || t.dark { crate::lv::WHITE } else { t.surface_pressed }, 0);
        b.style_bg_opa(OPA_COVER, 0);
    }
    if let Some(i) = w.play_btn_icon {
        i.tint(chrome_accent());
    }
    switcher::back_btn_over_cover(on);
}

/// Rec. 601 luma.
fn luma_of(r: i32, g: i32, b: i32) -> i32 {
    (r * 299 + g * 587 + b * 114) / 1000
}

/// The sleeve's colour, its strength cut to `sat` per cent of the distance
/// from grey and its brightness moved to `want`, the hue kept.
fn tone_shaped(sat: i32, want: i32) -> lv_color_t {
    let mut raw = ALBUM_TONE.get();
    if raw == 0 {
        let a = theme::theme().accent;
        raw = (a.red as u32) << 16 | (a.green as u32) << 8 | a.blue as u32;
    }
    let (mut r, mut g, mut b) = (((raw >> 16) & 0xFF) as i32, ((raw >> 8) & 0xFF) as i32, (raw & 0xFF) as i32);
    let grey = luma_of(r, g, b);
    r = grey + (r - grey) * sat / 100;
    g = grey + (g - grey) * sat / 100;
    b = grey + (b - grey) * sat / 100;
    let l = luma_of(r, g, b);
    if l > want && l > 0 {
        r = r * want / l;
        g = g * want / l;
        b = b * want / l;
    } else if l < want && l < 255 {
        let step = (want - l) * 255 / (255 - l);
        r += (255 - r) * step / 255;
        g += (255 - g) * step / 255;
        b += (255 - b) * step / 255;
    }
    crate::lv::rgb(r as u8, g as u8, b as u8)
}

/// What the pills and the disc are filled with: two roles, one hue, so every
/// album looks like the same player rather than a different skin.
pub(super) fn alt_surface() -> lv_color_t {
    tone_shaped(ALT_SURFACE_SAT, ALT_SURFACE_LUMA)
}
pub(super) fn alt_mark() -> lv_color_t {
    tone_shaped(ALT_MARK_SAT, ALT_MARK_LUMA)
}

/// The accent the transport, the bar and the sung line wear: the sleeve's in
/// Waveform, and in the other two when the setting asks and there is one.
pub(super) fn chrome_accent() -> lv_color_t {
    if LAYOUT_WAVE_NOW.get() || (COVER_ACCENT.get() && ALBUM_TONE.get() != 0) {
        alt_mark()
    } else {
        theme::theme().accent
    }
}

/// The type on that surface, worked out so a change of its brightness cannot
/// quietly leave the title unreadable.
pub(super) fn alt_ink() -> lv_color_t {
    let s = alt_surface();
    if luma_of(s.red as i32, s.green as i32, s.blue as i32) > 140 {
        crate::lv::hex(0x1A1A1A)
    } else {
        crate::lv::WHITE
    }
}

/// The glyphs that wear the accent, whenever it can have moved.
pub(super) fn paint_transport_tint() {
    let w = w();
    if let Some(i) = w.play_btn_icon {
        i.tint(chrome_accent());
    }
    if w.repeat_btn_icon.is_some() {
        update_repeat_button();
    }
    update_speed_button();
    if let Some(s) = w.progress_slider {
        s.style_bg_color(chrome_accent(), LV_PART_INDICATOR);
        s.style_bg_color(chrome_accent(), LV_PART_KNOB);
    }
    lyrics::repaint_lit();
}

/// No artist, no pill: an empty lozenge on the sleeve says nothing.
pub(super) fn alt_pills_sync() {
    let w = w();
    let (Some(p), Some(a)) = (w.alt_artist_pill, w.song_artist) else { return };
    p.hidden(a.get_text().is_empty());
}

/// The sleeve's colour on what Waveform tints -- and off again in the other
/// arrangements: local props on shared widgets would paint them too.
pub(super) fn paint_alt_tint() {
    let w = w();
    let (Some(tp), Some(ap), Some(fc)) = (w.alt_title_pill, w.alt_artist_pill, w.alt_fav_circle) else { return };
    if !LAYOUT_ALT_NOW.get() {
        if let Some(a) = w.song_artist {
            a.remove_local_prop(prop::TEXT_OPA, 0);
        }
        // The colour depends on whether artwork is behind them: asked of the
        // one function that knows.
        set_over_cover(CHROME_OVER_COVER.get());
        update_fav_button();
        paint_transport_tint();
        WAVE_DRAWN.set(-1);
        return;
    }
    let (surface, ink) = (alt_surface(), alt_ink());
    for o in [tp, ap, fc] {
        o.style_bg_color(surface, 0);
    }
    if let Some(t) = w.song_title {
        t.style_text_color(ink, 0);
    }
    if let Some(a) = w.song_artist {
        a.style_text_color(ink, 0);
        a.style_text_opa(OPA_80, 0);
    }
    update_fav_button();
    alt_pills_sync();
    paint_transport_tint();
    WAVE_DRAWN.set(-1); // the bars are the old colour
}

/// An ordinary file on the card, asked of the state and the caches (a flag
/// would have to be cleared on every route a track can change by). A book is
/// left out: the page is dressed as one already.
pub(super) fn playing_local_file(s: &device_state::State) -> bool {
    if s.live || s.current_file.is_empty() || audiobook::is_playing() || airplay::state().playing {
        return false;
    }
    let f = &s.current_file;
    !qobuzcache::owns(f) && !tidalcache::owns(f) && !podcastcache::is_episode(f) && !dlna::owns_path(f) && !dlna::owns_playback()
}

/// The slider over the shape of the track: the one thing that turns a finger
/// into a seek, stretched over the waveform with every part drawn as nothing.
pub(super) fn slider_over_waveform(over: bool) {
    let w = w();
    let Some(s) = w.progress_slider else { return };
    if let (true, Some(wb)) = (over, w.wave_box) {
        s.set_parent(wb);
        s.size(crate::lv::pct(100), WAVE_HEIGHT);
        s.align(LV_ALIGN_CENTER, 0, 0);
        s.style_bg_opa(OPA_TRANSP, LV_PART_MAIN);
        s.style_bg_opa(OPA_TRANSP, LV_PART_INDICATOR);
        s.style_opa(OPA_TRANSP, LV_PART_KNOB);
        s.move_foreground();
        return;
    }
    if let (Some(wb), Some(menu)) = (w.wave_box, w.player_menu) {
        if s.parent() == Some(wb) {
            s.set_parent(menu);
            s.move_to_index(wb.index() + 1);
        }
    }
    s.size(crate::lv::pct(100), PROGRESS_TRACK_HEIGHT);
    s.remove_local_prop(prop::BG_OPA, LV_PART_MAIN);
    s.style_bg_opa(OPA_30, LV_PART_MAIN);
    s.remove_local_prop(prop::BG_OPA, LV_PART_INDICATOR);
    s.remove_local_prop(prop::OPA, LV_PART_KNOB);
}

// ---------------------------------------------------------------------------
// Studio: the sleeve in the middle, the blurred artwork behind the whole
// screen; nothing drawn by hand, only where things go and when.
// ---------------------------------------------------------------------------

/// The four marks that say where a track comes from, under the ellipsis.
fn badges(w: &W) -> [Option<Obj>; 4] {
    [w.live_badge, w.qobuz_badge, w.tidal_badge, w.podcast_badge]
}

fn studio_badges_move(parent: Option<Obj>, y: i32) {
    for m in badges(&w()).into_iter().flatten() {
        if let Some(p) = parent {
            m.set_parent(p);
        }
        m.align(LV_ALIGN_TOP_RIGHT, -STUDIO_MARGIN, y);
    }
}

/// The sleeve's top and size: the narrower of the width between the margins
/// and the height between the head and the line under it. From the numbers,
/// so the artwork can be ordered before anything is laid out.
pub(super) fn studio_cover_geometry() -> (i32, i32) {
    let (bw, bh) = STUDIO_BOX.get();
    let top = lyrics::head_top() + STUDIO_HEAD_H + STUDIO_COVER_GAP;
    // Never wider than this share: edge to edge it reads as Standard.
    let room = bh - top - STUDIO_QUALITY_GAP - STUDIO_QUALITY_H - STUDIO_BOTTOM;
    let size = (bw * STUDIO_COVER_MAX_PCT / 100).min(room).max(64);
    (size, top + (room - size) / 2)
}

fn studio_place() {
    let w = w();
    let (Some(head), Some(cover), Some(empty), Some(quality)) = (w.studio_head, w.studio_cover, w.studio_empty, w.studio_quality) else {
        return;
    };
    let (bw, _) = STUDIO_BOX.get();
    let head_top = lyrics::head_top();
    let (size, y) = studio_cover_geometry();
    let x = (bw - size) / 2;
    head.pos(STUDIO_MARGIN, head_top);
    head.size(bw - 2 * STUDIO_MARGIN, STUDIO_HEAD_H);
    studio_badges_move(None, head_top + STUDIO_HEAD_H + STUDIO_BADGE_GAP);
    for o in [cover, empty] {
        o.size(size, size);
        o.pos(x, y);
    }
    quality.size(size, STUDIO_QUALITY_H);
    quality.pos(x, y + size + STUDIO_QUALITY_GAP);
    lyrics::layout();
}

/// The sleeve and the background pointed at the pictures the page holds; one
/// of the two squares is always up.
pub(super) fn studio_refresh_cover() {
    let w = w();
    let Some(sc) = w.studio_cover else { return };
    let (cover, backdrop) = COVER.with(|c| {
        (c.cover.as_ref().map(|i| i.image().raw()), c.backdrop.as_ref().map(|i| i.image().raw()))
    });
    sc.src_raw(cover.map_or(std::ptr::null(), |p| p.cast()));
    sc.hidden(cover.is_none());
    if let Some(e) = w.studio_empty {
        e.hidden(cover.is_some());
    }
    if let (Some(ei), Some(ph)) = (w.studio_empty_icon, w.cover_placeholder) {
        // The mark the full-width panel stands in with.
        ei.src_raw(unsafe { lv_image_get_src(ph.raw()) });
        ei.style_image_recolor(theme::theme().text_secondary, 0);
    }
    if let Some(bg) = w.studio_bg {
        bg.src_raw(backdrop.map_or(std::ptr::null(), |p| p.cast()));
        bg.hidden(backdrop.is_none());
    }
}

/// The title lowered until the middle of its capitals meets the middle of the
/// star beside it (Standard only; a translation is not layout).
pub(super) fn align_title_with_star() {
    let w = w();
    let Some(title) = w.song_title else { return };
    let mut shift = 0;
    if let (Some(text), Some(side), Some(fav)) = (w.song_text, w.song_side, w.fav_btn) {
        if title.parent() == Some(text) && fav.parent() == Some(side) && !fav.is_hidden() && !side.is_hidden() {
            let font = title.get_text_font(0);
            let line = font.line_height();
            let mut mid = line / 2;
            let mut g = lv_font_glyph_dsc_t::default();
            if unsafe { lv_font_get_glyph_dsc(font.0, &mut g, 'H' as u32, 0) } && g.box_h > 0 {
                // A box sits box_h + ofs_y above the baseline, base_line up from
                // the line's bottom.
                let base = unsafe { (*font.0).base_line };
                let cap_top = line - base - g.box_h as i32 - g.ofs_y as i32;
                mid = cap_top + g.box_h as i32 / 2;
            }
            let (t, s) = (title.coords(), fav.coords());
            let top = t.y1 - unsafe { lv_obj_get_style_translate_y(title.raw(), 0) } + unsafe { lv_obj_get_style_pad_top(title.raw(), 0) };
            shift = (s.y1 + s.y2) / 2 - (top + mid);
        }
    }
    // Only on a change: a new translation lays the column out again.
    if unsafe { lv_obj_get_style_translate_y(title.raw(), 0) } != shift {
        title.style_translate_y(shift, 0);
    }
}

/// The ellipsis and the star back where the other arrangements keep them, the
/// panel down: called before each arrangement is laid out.
fn studio_take_back() {
    let w = w();
    let Some(sb) = w.studio_box else { return };
    sb.hidden(true);
    for o in [w.studio_bg, w.studio_empty].into_iter().flatten() {
        o.hidden(true);
    }
    // Put back only by the arrangement that took them away.
    if STUDIO_UP.replace(false) {
        let (_, ch) = COVER_BOX.get();
        if let Some(cp) = w.cover_panel {
            cp.remove_local_prop(prop::BG_OPA, 0);
            cp.height(ch);
        }
        if let Some(m) = w.player_menu {
            m.remove_local_prop(prop::BG_OPA, 0);
            m.remove_local_prop(prop::BG_IMAGE_OPA, 0);
            m.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
            m.style_pad_ver(MENU_PAD_VER.get(), 0);
            m.style_pad_gap(MENU_GAP.get(), 0);
        }
        let have = has_cover();
        cover_show(have);
        if let (Some(f), Some(side)) = (w.format_label, w.song_side) {
            f.set_parent(side);
            f.style_text_align(LV_TEXT_ALIGN_RIGHT, 0);
        }
        if let Some(cp) = w.cover_panel {
            for m in badges(&w).into_iter().flatten() {
                m.set_parent(cp);
                m.align(LV_ALIGN_TOP_RIGHT, -BADGE_INSET, badge_top());
            }
        }
        set_over_cover(have);
    }
    if let (Some(m), Some(row)) = (w.more_btn, w.controls_row) {
        m.set_parent(row);
        m.ignore_layout(true);
        m.align(LV_ALIGN_RIGHT_MID, 0, 0);
    }
    if let Some(f) = w.fav_btn {
        f.ignore_layout(false); // laid out by whichever row comes next
    }
}

fn studio_put() {
    let w = w();
    let (Some(sb), Some(col), Some(quality)) = (w.studio_box, w.studio_text_col, w.studio_quality) else { return };
    for (o, i) in [(w.song_title, 0), (w.song_artist, 1)] {
        if let Some(o) = o {
            o.set_parent(col);
            o.move_to_index(i);
            o.width(crate::lv::pct(100));
            o.style_max_width(LV_COORD_MAX as i32, 0);
        }
    }
    w.song_text.map(|o| o.hidden(true));
    w.song_side.map(|o| o.hidden(true));
    // The line under the sleeve is the format label, moved, not copied.
    if let Some(f) = w.format_label {
        f.set_parent(quality);
        f.hidden(false);
        f.width(SIZE_CONTENT);
        f.style_text_align(LV_TEXT_ALIGN_LEFT, 0);
    }
    // The ellipsis beside the title it is about; the star takes its corner.
    if let (Some(m), Some(h)) = (w.more_btn, w.studio_head) {
        m.set_parent(h);
        m.ignore_layout(true);
        m.align(LV_ALIGN_RIGHT_MID, 0, 0);
    }
    if let (Some(f), Some(row)) = (w.fav_btn, w.controls_row) {
        f.set_parent(row);
        f.ignore_layout(true);
        f.align(LV_ALIGN_RIGHT_MID, 0, 0);
    }
    studio_badges_move(Some(sb), 0);
    // The blurred sleeve is the whole background: the fills over it go.
    STUDIO_UP.set(true);
    let (_, bh) = STUDIO_BOX.get();
    if let Some(cp) = w.cover_panel {
        cp.style_bg_opa(OPA_TRANSP, 0);
        // Grown over the controls block rather than overflowing it: a band
        // redrawn below its area would skip it and cut the sleeve.
        cp.height(bh);
    }
    if let Some(m) = w.player_menu {
        m.flex_align(LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        m.style_pad_ver(PLAYER_MENU_PAD_VER, 0);
        m.style_pad_gap(MENU_GAP.get(), 0);
        m.style_bg_opa(OPA_TRANSP, 0);
        // Its own blurred copy too: two crops meeting are a seam.
        unsafe { lv_obj_set_style_bg_image_opa(m.raw(), OPA_TRANSP, 0) };
    }
    cover_show(has_cover());
    sb.hidden(false);
    sb.move_foreground();
    if let Some(bg) = w.studio_bg {
        bg.move_background();
    }
    studio_place();
    studio_refresh_cover();
}

/// Moves the pieces between the arrangements.
pub(super) fn apply_layout() {
    let w = w();
    let (Some(_), Some(text)) = (w.alt_title_pill, w.song_text) else { return };
    // First: the other two know nothing about Studio.
    studio_take_back();
    let alt = LAYOUT_ALT_NOW.get();
    if alt {
        // A pill each, sized by their own text up to what the sleeve leaves
        // once the star's disc and the margins are off.
        let (cw, _) = COVER_BOX.get();
        let room = cw - 2 * ALT_PAD - ALT_FAV_SIZE - 2 * ALT_PILL_PAD_H - 24;
        for (o, pill) in [(w.song_title, w.alt_title_pill), (w.song_artist, w.alt_artist_pill)] {
            if let (Some(o), Some(p)) = (o, pill) {
                o.set_parent(p);
                o.width(SIZE_CONTENT);
                o.style_max_width(room, 0);
            }
        }
        if let (Some(f), Some(c)) = (w.fav_btn, w.alt_fav_circle) {
            f.set_parent(c);
            f.center();
        }
        w.format_label.map(|f| f.hidden(true)); // no place for a bitrate
        w.song_side.map(|s| s.hidden(true));
        text.hidden(true);
        for o in [w.alt_text_col, w.alt_fav_circle].into_iter().flatten() {
            o.hidden(false);
            o.move_foreground();
        }
    } else {
        for (o, i) in [(w.song_title, 0), (w.song_artist, 1)] {
            if let Some(o) = o {
                o.set_parent(text);
                o.move_to_index(i);
                o.width(crate::lv::pct(100));
                o.style_max_width(LV_COORD_MAX as i32, 0);
            }
        }
        text.hidden(false);
        if let (Some(f), Some(side)) = (w.fav_btn, w.song_side) {
            f.set_parent(side);
            f.move_to_index(0);
        }
        w.format_label.map(|f| f.hidden(false));
        w.song_side.map(|s| s.hidden(false));
        for o in [w.alt_text_col, w.alt_fav_circle].into_iter().flatten() {
            o.hidden(true);
        }
    }
    let wave = (alt || LAYOUT_WAVE_NOW.get()) && w.wave_canvas.is_some();
    if let (true, Some(wb), Some(s)) = (wave, w.wave_box, w.progress_slider) {
        wb.hidden(false);
        wb.move_to_index(s.index());
        slider_over_waveform(true);
    } else {
        slider_over_waveform(false);
        w.wave_box.map(|b| b.hidden(true));
    }
    // Bigger targets here: the star's button the size of its disc.
    if let Some(f) = w.fav_btn {
        if alt {
            f.size(ALT_FAV_SIZE, ALT_FAV_SIZE);
        } else {
            f.size(FAV_BTN_W, FAV_BTN_H);
        }
    }
    for b in [w.prev_btn, w.play_btn, w.next_btn].into_iter().flatten() {
        b.ext_click_area(if alt { ALT_EXT_CLICK } else { 0 });
    }
    if LAYOUT_STUDIO_NOW.get() {
        studio_put();
    } else {
        lyrics::layout();
    }
    align_title_with_star();
    paint_alt_tint();
    bar_over_player_update();
}

/// Which arrangement what plays gets; the pieces move only on a change. On
/// the way out of a stream too, or the bar is left over the waveform.
pub(super) fn update_layout(state: &device_state::State) {
    let local = playing_local_file(state);
    let choice = LAYOUT_CHOICE.get();
    let studio = choice == Layout::Studio;
    let wave = choice == Layout::Alternative && local;
    let alt = wave;
    let lyrics_ok = lyrics::wanted() && local;
    if studio == LAYOUT_STUDIO_NOW.get()
        && alt == LAYOUT_ALT_NOW.get()
        && wave == LAYOUT_WAVE_NOW.get()
        && lyrics_ok == lyrics::allowed()
        && w().alt_title_pill.is_some()
    {
        return;
    }
    LAYOUT_STUDIO_NOW.set(studio);
    LAYOUT_ALT_NOW.set(alt);
    LAYOUT_WAVE_NOW.set(wave);
    // Up only with words for this very file; while still being read, as they
    // were, so a track change does not take the page down and up again.
    lyrics::set_allowed(lyrics_ok, state);
    apply_layout();
    lyrics::request(state);
    // The blurred copy is made at the shape of whatever shows it.
    if studio != BACKDROP_IS_STUDIO.get() {
        let path = COVER.with(|c| c.shown_path.clone());
        if !path.is_empty() {
            reload_cover(&path);
        }
    }
}

// ---------------------------------------------------------------------------
// The shape of the track: capsules painted by hand into an RGB565A8 canvas
// (the gaps let the blurred sleeve through; one object per bar would be one
// more thing to lay out at every track change).
// ---------------------------------------------------------------------------

fn wave_geometry() -> (i32, i32) {
    let w = WAVE_W.get();
    let b = (w / BARS as i32).max(1);
    (b, (w - b * BARS as i32) / 2)
}

/// The playhead in canvas pixels (a column is a 48th of the track and would
/// stand still for seconds), along the bar's stretch.
fn wave_played_px(position: f64) -> i32 {
    let (bw, left) = wave_geometry();
    let fraction = if VIEW.get().1 > 0.1 { view_value(position) as f64 / 1000.0 } else { 0.0 };
    left + (fraction * (bw * BARS as i32) as f64) as i32
}

fn isqrt(v: u32) -> u32 {
    (v as f64).sqrt() as u32
}

fn wave_paint(played_px: i32) {
    let Some(canvas) = w().wave_canvas else { return };
    // The buffer's own width, never the object's (not laid out yet: a write
    // past the buffer).
    let width = WAVE_W.get();
    if width <= 0 {
        return;
    }
    let h = WAVE_HEIGHT;
    let tint = alt_mark();
    let packed = ((tint.red as u16 & 0xF8) << 8) | ((tint.green as u16 & 0xFC) << 3) | (tint.blue as u16 >> 3);
    let (bar_w, left) = wave_geometry();
    let solid = (bar_w - WAVE_BAR_GAP).max(1);
    let middle = h / 2;
    // A pixel of air above a loud passage: flat against the edge reads clipped.
    let reach = (h / 2 - 1 - solid / 2).max(WAVE_MIN_BAR);
    let (bars, ready) = (WAVE_BARS.get(), WAVE_READY.get());
    WAVE_BUF.with(|buf| {
        let n = (width * h) as usize;
        if buf.len() < n * 3 {
            return;
        }
        let (colour, alpha) = buf.split_at_mut(n * 2);
        alpha[..n].fill(0);
        for i in 0..BARS {
            let value = if (i as i32) < ready { bars[i] as i32 } else { 0 };
            let half = (value * reach / 255).max(WAVE_MIN_BAR);
            let x0 = left + i as i32 * bar_w;
            for dx in 0..solid {
                let x = x0 + dx;
                if x < 0 || x >= width {
                    continue;
                }
                // Per pixel column: the playhead can stand inside a bar.
                let opa = if x < played_px { WAVE_PAST_OPA } else { WAVE_TODO_OPA };
                let d2 = 2 * dx - (solid - 1);
                let cap = (solid - isqrt((solid * solid - d2 * d2).max(0) as u32) as i32) / 2;
                for y in (middle - half + cap)..=(middle + half - cap) {
                    if y < 0 || y >= h {
                        continue;
                    }
                    let at = (y * width + x) as usize;
                    colour[at * 2..at * 2 + 2].copy_from_slice(&packed.to_ne_bytes());
                    alpha[at] = opa;
                }
            }
        }
    });
    canvas.invalidate();
}

/// The played part moved to `seconds`, if that moved it at all (cheap enough
/// for fifteen frames a second).
pub(super) fn wave_preview(seconds: f64) {
    if !LAYOUT_WAVE_NOW.get() || w().wave_canvas.is_none() || VIEW.get().1 <= 0.1 {
        return;
    }
    let px = wave_played_px(seconds);
    if px != WAVE_DRAWN.replace(px) {
        wave_paint(px);
    }
}

/// This track's shape asked for, repainted when it or the playhead moved.
pub(super) fn wave_refresh(path: &str, position: f64) {
    if !LAYOUT_WAVE_NOW.get() || w().wave_canvas.is_none() {
        return;
    }
    let (before, had) = (WAVE_BARS.get(), WAVE_READY.get());
    let mut bars = [0u8; BARS];
    let ready = if path.is_empty() { 0 } else { waveform::get(path, &mut bars) as i32 };
    WAVE_BARS.set(bars);
    WAVE_READY.set(ready);
    let same = ready == had && before[..ready as usize] == bars[..ready as usize];
    let px = wave_played_px(position);
    let tone = ALBUM_TONE.get();
    if px == WAVE_DRAWN.get() && same && tone == WAVE_DRAWN_TONE.get() {
        return;
    }
    WAVE_DRAWN.set(px);
    WAVE_DRAWN_TONE.set(tone);
    wave_paint(px);
}
