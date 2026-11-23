//! One album: the disc headings, the album head of the alternative layout,
//! and the page in the sleeve's colours.

use super::*;
use crate::lv::{font, prop};
use crate::nowplaying::cover::{self, page_tone};
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::topbar;
use sonix_system::playback::device_state;

// ---------------------------------------------------------------------------
// The disc headings
// ---------------------------------------------------------------------------

fn disc_heads_clear(p: usize) {
    let heads = pd(p, |d| {
        d.disc_first.clear();
        d.disc_no.clear();
        d.track_no = None;
        std::mem::take(&mut d.disc_heads)
    });
    for h in heads {
        h.delete();
    }
}

/// Every heading put back above the first row of its disc. Their places move
/// with the album head, so this runs whenever the head is built or goes.
fn disc_heads_place(p: usize) {
    let (heads, firsts) = pd(p, |d| (d.disc_heads.clone(), d.disc_first.clone()));
    for (head, first) in heads.into_iter().zip(firsts) {
        let line = head.get_text_font(LV_PART_MAIN).line_height();
        head.pos(ROW_PAD, model::row_y(p, first) - DISC_HEAD_BELOW - line);
    }
}

/// Where each disc begins, from each track's disc in running order: (first
/// row, disc) per run, or nothing for a single disc or for more runs than a
/// box set has.
pub(super) fn disc_runs(discs: &[u16]) -> Vec<(i32, u16)> {
    let mut runs: Vec<(i32, u16)> = Vec::new();
    for (i, d) in discs.iter().enumerate() {
        if i == 0 || *d != discs[i - 1] {
            runs.push((i as i32, *d));
        }
    }
    if runs.len() >= 2 && runs.len() <= DISC_HEAD_MAX {
        runs
    } else {
        Vec::new()
    }
}

/// Reads where every track of the album sits on its record and, on a record
/// of more than one disc, puts a heading above the first track of each. With
/// the album head on, the track numbers are kept for the rows as well.
///
/// Nothing here changes which rows the list has: a heading is only space
/// above a row. When the index and the list disagree about how many tracks
/// the album has -- a scan between the two reads -- the list stays plain
/// rather than putting a heading over the wrong row.
pub(super) fn album_places_load(p: usize) {
    disc_heads_clear(p);
    let c = pc(p);
    if c.count <= 0 || c.count > ALBUM_PLACES_MAX {
        return;
    }
    let value = pd(p, |d| d.filter_value.clone());
    let places = library::album_places(&value);
    if places.len() != c.count as usize {
        return;
    }
    let discs: Vec<u16> = places.iter().map(|(d, _)| *d).collect();
    let runs = disc_runs(&discs);
    let Some(w) = pw(p) else { return };
    let mut heads = Vec::with_capacity(runs.len());
    for (_, disc) in &runs {
        let head = Obj::label(w.body);
        head.text(&format!("{} {}", tr("medialist_disc"), disc));
        head.add_style(&STYLE_TEXT_DIM, 0);
        head.style_text_font(font::ui20_bold(), 0);
        if c.tinted {
            head.style_text_color(c.tint.dim, 0);
        }
        head.clickable(false);
        heads.push(head);
    }
    let with_numbers = ALBUM_HEAD.get();
    pd(p, |d| {
        d.disc_first = runs.iter().map(|r| r.0).collect();
        d.disc_no = runs.iter().map(|r| r.1).collect();
        d.disc_heads = heads;
        d.track_no = with_numbers.then(|| places.iter().map(|(_, t)| *t).collect());
    });
    disc_heads_place(p);
}

// ---------------------------------------------------------------------------
// The page in the sleeve's colours
// ---------------------------------------------------------------------------

fn local_color(obj: Option<Obj>, prop: lv_style_prop_t, selector: u32, on: bool, color: lv_color_t) {
    let Some(obj) = obj else { return };
    if on {
        unsafe { lv_obj_set_local_style_prop(obj.raw(), prop, lv_style_value_t { color }, selector) };
    } else {
        obj.remove_local_prop(prop, selector);
    }
}

fn luma(c: lv_color_t) -> i32 {
    (c.red as i32 * 299 + c.green as i32 * 587 + c.blue as i32 * 114) / 1000
}

/// The page colour from a sleeve's tone (0xRRGGBB), its brightness as a
/// whole and whether a page in it is a light one.
pub(super) fn tint_bg_rgb(tone: u32, luma_all: i32, light: bool) -> (u8, u8, u8) {
    let (mut r, mut g, mut b) = (((tone >> 16) & 0xFF) as i32, ((tone >> 8) & 0xFF) as i32, (tone & 0xFF) as i32);

    // A light page is never darker than its colour: a yellow taken down to
    // the sleeve's brightness turns to mustard.
    let now = (r * 299 + g * 587 + b * 114) / 1000;
    let want = if light { luma_all.max(now).clamp(TINT_LIGHT_MIN, TINT_LIGHT_MAX) } else { (luma_all * 3 / 4).clamp(TINT_DARK_MIN, TINT_DARK_MAX) };

    // To that brightness without moving the hue: down by a plain ratio, up by
    // walking every channel the same fraction of the way to white.
    if now > want && now > 0 {
        r = r * want / now;
        g = g * want / now;
        b = b * want / now;
    } else if now < want && now < 255 {
        let step = (want - now) * 255 / (255 - now);
        r += (255 - r) * step / 255;
        g += (255 - g) * step / 255;
        b += (255 - b) * step / 255;
    }

    // And no more saturated than TINT_SAT_MAX: a sleeve of pure red at full
    // strength is a poster, not a page to read a track list on. The strongest
    // channel stays and the others come up towards it.
    let hi = r.max(g).max(b);
    let lo = r.min(g).min(b);
    if hi > 0 && (hi - lo) * 256 > hi * TINT_SAT_MAX {
        let keep = TINT_SAT_MAX * hi; // the spread wanted, times 256
        let spread = (hi - lo) * 256;
        r = hi - (hi - r) * keep / spread;
        g = hi - (hi - g) * keep / spread;
        b = hi - (hi - b) * keep / spread;
    }
    (r.clamp(0, 255) as u8, g.clamp(0, 255) as u8, b.clamp(0, 255) as u8)
}

fn ink_for(bg: lv_color_t) -> lv_color_t {
    if luma(bg) >= TINT_LIGHT_FROM {
        lv::hex(0x161616)
    } else {
        lv::WHITE
    }
}

/// Works the page's colours out of the sleeve on the head. None when there is
/// no sleeve to take them from.
fn tint_from_cover(p: usize) -> Option<Tint> {
    // Kept with the picture by the loader, so an album opened before does not
    // have its colours worked out again.
    let (tone, luma_all, light) = pd(p, |d| {
        let img = d.head_image.as_ref()?;
        if img.has_tone {
            Some((img.tone, img.tone_luma as i32, img.tone_light))
        } else {
            page_tone(img, TINT_LIGHT_FROM)
        }
    })?;
    let (r, g, b) = tint_bg_rgb(tone, luma_all, light);
    let bg = lv::rgb(r, g, b);
    // The ink from the colour actually reached, not from the plan.
    let ink = ink_for(bg);
    let mix = |m: u8| unsafe { lv_color_mix(ink, bg, m) };
    Some(Tint { bg, ink, dim: mix(166), card: mix(22), pressed: mix(48) })
}

fn head_w(p: usize) -> Option<HeadW> {
    pd(p, |d| d.head)
}

/// The head's own parts, in the sleeve's colours or the theme's.
fn head_paint(p: usize) {
    let Some(h) = head_w(p) else { return };
    let c = pc(p);
    let t = c.tinted;
    let theme = theme::theme();
    local_color(Some(h.title), prop::TEXT_COLOR, 0, t, c.tint.ink);
    if let Some(a) = h.artist {
        // The artist in the accent, as the theme has it, or in the ink.
        a.style_text_color(if t { c.tint.ink } else { theme.accent }, 0);
    }
    local_color(h.meta, prop::TEXT_COLOR, 0, t, c.tint.dim);
    for (i, button) in h.buttons.iter().enumerate() {
        let inside = button.child(0);
        if i == 1 {
            // Filled: the accent with white type, or the ink with the page's
            // colour cut out of it.
            button.style_bg_color(if t { c.tint.ink } else { theme.accent }, 0);
            if let Some(l) = inside {
                l.style_text_color(if t { c.tint.bg } else { lv::WHITE }, 0);
            }
        } else {
            local_color(inside, prop::IMAGE_RECOLOR, 0, t, c.tint.ink);
        }
    }
}

/// Everything on the page that is not drawn fresh for each album -- the
/// screen, the heading, the pooled rows, the corner, the chevron -- in the
/// sleeve's colours while tinted, and back in the theme's when not.
fn page_paint(p: usize) {
    let Some(w) = pw(p) else { return };
    let c = pc(p);
    let (t, tint) = (c.tinted, c.tint);
    local_color(Some(w.screen), prop::BG_COLOR, 0, t, tint.bg);
    local_color(w.head_bar, prop::BG_COLOR, 0, t, tint.bg);
    local_color(Some(w.title_label), prop::TEXT_COLOR, 0, t, tint.ink);

    for i in 0..ROW_POOL {
        let Some(r) = roww(p, i) else { continue };
        local_color(Some(r.button), prop::BG_COLOR, 0, t, tint.card);
        local_color(Some(r.button), prop::BG_COLOR, LV_STATE_PRESSED, t, tint.pressed);
        local_color(Some(r.label), prop::TEXT_COLOR, 0, t, tint.ink);
        local_color(Some(r.artist), prop::TEXT_COLOR, 0, t, tint.dim);
        local_color(Some(r.playmark), prop::BG_COLOR, 0, t, tint.ink);
        if let Some(m) = r.menu_btn {
            local_color(m.child(0), prop::IMAGE_RECOLOR, 0, t, tint.ink);
        }
        rows::row_update_playmark(p, i); // the number's colour depends on the mark
        if !r.check.is_hidden() {
            r.check.style_image_recolor(if t { tint.ink } else { theme::theme().accent }, 0);
        }
    }
    for h in pd(p, |d| d.disc_heads.clone()) {
        local_color(Some(h), prop::TEXT_COLOR, 0, t, tint.dim);
    }
    // Selection mode's buttons are the corner's only ones on this page.
    for b in [w.sel_queue_btn, w.sel_fav_btn, w.sel_add_btn, w.sel_unfav_btn, w.sel_unlist_btn, w.sel_close_btn] {
        local_color(b.child(0), prop::IMAGE_RECOLOR, 0, t, tint.ink);
    }
    local_color(w.sel_blur, prop::BG_COLOR, 0, t, tint.bg);
    switcher::back_btn_tint_on_screen(w.screen, t, tint.ink);

    // The status bar a shade darker than the page, as the theme's own is,
    // with its ink worked out for that shade.
    let bar = unsafe { lv_color_darken(tint.bg, lv::OPA_20) };
    topbar::tint_on_screen(w.screen, t, bar, ink_for(bar));
    head_paint(p);
}

fn set_tinted(p: usize, tint: Option<Tint>) {
    pc_mut(p, |c| {
        c.tinted = tint.is_some();
        if let Some(t) = tint {
            c.tint = t;
        }
    });
}

// ---------------------------------------------------------------------------
// The album head
// ---------------------------------------------------------------------------

/// Where the list starts: under the heading row as on every other page, or
/// with the head up at the top of the page, under the status bar only, so
/// the cover stands level with the chevron.
fn list_place(p: usize, under_status_bar_only: bool) {
    let Some(w) = pw(p) else { return };
    let cfg = cfg();
    let top = if under_status_bar_only { cfg.top_bar_height } else { settingsrow::content_top(&cfg) };
    w.list.size(cfg.screen_width, cfg.screen_height - top);
    w.list.align(LV_ALIGN_TOP_LEFT, 0, top);
}

/// Takes the head away and gives the page heading back the album's name it
/// was keeping empty, and the page back its theme colours.
fn head_clear(p: usize) {
    coverloader::release(coverloader::ALBUM_HEAD);
    let Some(w) = pw(p) else { return };
    if let Some(h) = pd(p, |d| d.head.take()) {
        h.head.delete(); // the picture goes before its pixels do
        w.title_label.text(&pd(p, |d| d.title.clone()));
        list_place(p, false);
    }
    show_if(w.head_bar, false);
    show_if(w.sel_blur, false);
    if pc(p).tinted {
        set_tinted(p, None);
        page_paint(p);
    }
    pd(p, |d| d.head_image = None);
    pc_mut(p, |c| {
        c.head_cover_requested = false;
        c.head_cover_settled = false;
        c.head_height = 0;
        c.head_title_top = 0;
        c.head_titled = false;
    });
}

/// The head is in the theme's colours, which are hand-set on the artist and
/// the play button, so it is painted again after a change of theme.
pub(super) fn theme_refresh() {
    if pd(TRACKS, |d| d.head.is_some()) {
        head_paint(TRACKS);
    }
}

/// One line of the head: centred, cut with dots after `lines` lines -- and
/// only as many lines as the text needs, or a short title would leave a
/// blank line under it.
fn head_line(parent: Obj, width: i32, text: &str, f: lv::Font, lines: i32) -> Obj {
    let label = Obj::label(parent);
    label.text(text);
    label.width(lv::pct(100));
    label.style_text_font(f, 0);
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    label.clickable(false);
    let mut size = lv_point_t::default();
    lv::with_cstr(text, |t| unsafe { lv_text_get_size(&mut size, t, f.0, 0, 0, width, LV_TEXT_FLAG_NONE) });
    let line = f.line_height();
    let needed = if line > 0 { (size.y + line - 1) / line } else { 1 }.clamp(1, lines.max(1));
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.height(needed * line);
    label
}

/// The swipe that ends on a head button is not a press of it.
fn head_button(p: usize, f: fn(usize)) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    f(p);
}

/// A bare glyph: shuffle, and a track into the queue. Pressed, it dims.
fn head_glyph_button(parent: Obj, glyph: &'static Icon, p: usize, f: fn(usize)) -> Obj {
    let button = Obj::button(parent);
    button.size(HEAD_BTN_SIDE, HEAD_BTN_SIDE);
    button.style_bg_opa(lv::OPA_TRANSP, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_all(0, 0);
    button.style_opa(lv::OPA_50, LV_STATE_PRESSED);
    button.event_bubble(true); // a swipe across it still scrolls or goes back
    button.on(LV_EVENT_CLICKED, move |_| head_button(p, f));
    let image = Obj::image(button);
    image.src(glyph);
    image.add_style(&STYLE_ICON, 0);
    image.style_image_recolor_opa(lv::OPA_COVER, 0);
    image.clickable(false);
    image.center();
    button
}

/// Play: a filled pill with the word on it, as wide as the word needs.
fn head_play_button(parent: Obj, p: usize) -> Obj {
    let button = Obj::button(parent);
    button.size(lv::SIZE_CONTENT, HEAD_PLAY_HEIGHT);
    button.style_bg_opa(lv::OPA_COVER, 0);
    button.style_radius(lv::RADIUS_CIRCLE, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_hor(HEAD_PLAY_PAD, 0);
    button.style_pad_ver(0, 0);
    button.style_opa(lv::OPA_70, LV_STATE_PRESSED);
    button.event_bubble(true);
    button.on(LV_EVENT_CLICKED, move |_| head_button(p, |p| menus::play_artist(p, false)));
    let label = Obj::label(button);
    label.text(&tr("medialist_play"));
    label.style_text_font(font::ui24_bold(), 0);
    label.clickable(false);
    label.center();
    button
}

/// The head above an album's tracks: its cover, title, artist, genre and
/// year, and the three ways to start it. Built for the album being opened and
/// thrown away with it.
fn head_build(p: usize) {
    head_clear(p);
    let Some(w) = pw(p) else { return };
    let cfg = cfg();
    let (value, title) = pd(p, |d| (d.filter_value.clone(), d.title.clone()));
    let info = library::album_info(&value).unwrap_or_default();
    let width = cfg.screen_width - 2 * cfg.padding;

    // The list up to the status bar, so the head starts on the chevron's
    // row. The heading and the corner are brought over it, and the bar that
    // covers the rows going under them sits between.
    list_place(p, true);
    if let Some(b) = w.head_bar {
        b.move_foreground();
    }
    w.title_label.move_foreground();
    w.corner.move_foreground();

    let head = Obj::new_obj(w.body);
    head.remove_style_all();
    head.size(width, lv::SIZE_CONTENT);
    head.pos(0, 0);
    head.flex_flow(LV_FLEX_FLOW_COLUMN);
    head.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    head.style_pad_row(6, 0);
    // The top of the cover level with the top of the chevron, which stands
    // centred in a corner button's height below the page's padding.
    head.style_pad_top(cfg.padding + (CORNER_BUTTON_SIZE - ICON_CHEVRON_LEFT.height()) / 2, 0);
    head.style_pad_bottom(HEAD_GAP, 0);
    head.scrollable(false);
    // A part of the page, not a control: a swipe that starts on the cover
    // scrolls the list, pulls the player in or goes back like one on a row.
    head.clickable(false);
    head.event_bubble(true);

    // The album glyph on a card until the picture arrives, and for good when
    // the record has none.
    let cover = Obj::image(head);
    cover.size(HEAD_COVER_SIZE, HEAD_COVER_SIZE);
    cover.add_style(&STYLE_CARD, 0);
    cover.style_pad_all(0, 0);
    cover.inner_align(LV_IMAGE_ALIGN_CENTER);
    cover.src(&ICON_ALBUM_BIG);
    cover.add_style(&STYLE_ICON, 0);
    cover.style_image_recolor_opa(lv::OPA_COVER, 0);
    cover.clickable(false);
    cover.style_margin_bottom(10, 0);

    let title_l = head_line(head, width, &title, font::ui28(), HEAD_TITLE_LINES);
    title_l.add_style(&STYLE_TEXT, 0);
    let artist = (!info.artist.is_empty()).then(|| head_line(head, width, &info.artist, font::ui24(), 1));

    let meta_text = match (info.genre.is_empty(), info.year > 0) {
        (false, true) => format!("{} \u{b7} {}", info.genre, info.year),
        (false, false) => info.genre.clone(),
        (true, true) => info.year.to_string(),
        (true, false) => String::new(),
    };
    let meta = (!meta_text.is_empty()).then(|| {
        let m = head_line(head, width, &meta_text, font::ui20(), 1);
        m.add_style(&STYLE_TEXT_DIM, 0);
        m
    });

    let buttons = Obj::new_obj(head);
    buttons.remove_style_all();
    buttons.size(lv::SIZE_CONTENT, lv::SIZE_CONTENT);
    buttons.flex_flow(LV_FLEX_FLOW_ROW);
    buttons.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    buttons.style_pad_column(HEAD_BTN_GAP, 0);
    buttons.style_margin_top(12, 0);
    buttons.scrollable(false);
    buttons.clickable(false);
    buttons.event_bubble(true);
    let shuffle = head_glyph_button(buttons, &ICON_SHUFFLE, p, |p| menus::play_artist(p, true));
    let play = head_play_button(buttons, p);
    let queue = head_glyph_button(buttons, &ICON_LIST_QUEUE, p, menus::queue_random_track);
    pd(p, |d| d.head = Some(HeadW { head, cover, title: title_l, artist, meta, buttons: [shuffle, play, queue] }));
    head_paint(p);

    // The real height of all that, for the rows to start under. The screen
    // may never have been laid out -- it is built hidden -- so it is laid out
    // here rather than read as whatever LVGL started the objects at.
    head.update_layout();
    let height = head.get_height();
    let title_top = title_l.get_y();
    pc_mut(p, |c| {
        c.head_height = height;
        c.head_title_top = title_top;
        c.head_titled = false;
    });
    // The page heading stays empty while the head's own title is on screen,
    // and takes the album's name once it has scrolled under the heading row.
    w.title_label.text("");

    // The cover of the first track, which is what the Albums list shows for
    // the record too. The record that is playing has that picture up in the
    // player already, with its colour worked out: the head starts with it
    // instead of with the glyph while the loader gets to it. Made from the
    // player's own cover of that track, so a record already played comes
    // straight from the player's table, and one shown here first is in it
    // when it plays.
    let first = model::row_path(p, 0);
    match first {
        Some(path) if head_from_player(p, &path) => pc_mut(p, |c| {
            c.head_cover_requested = true;
            c.head_cover_settled = true;
        }),
        Some(path) => {
            let (pw_, ph) = player::cover_box();
            if pw_ > 0 && ph > 0 {
                coverloader::request_shared(coverloader::ALBUM_HEAD, &path, HEAD_COVER_SIZE, pw_, ph);
            } else {
                coverloader::request(coverloader::ALBUM_HEAD, &path, HEAD_COVER_SIZE);
            }
            pc_mut(p, |c| c.head_cover_requested = true);
        }
        None => pc_mut(p, |c| c.head_cover_settled = true),
    }
}

/// Puts `image` at the head, in place of whatever picture was there, and the
/// page in its colours. The head owns it from here.
fn head_show_image(p: usize, image: CoverImage) {
    let Some(h) = head_w(p) else { return };
    h.cover.src_raw(std::ptr::null()); // let go of the old pixels first
    let dsc = pd(p, |d| d.head_image.insert(image).image().raw().cast());
    h.cover.remove_style(Some(&STYLE_ICON), 0);
    h.cover.style_image_recolor_opa(lv::OPA_TRANSP, 0);
    h.cover.style_bg_opa(lv::OPA_TRANSP, 0);
    h.cover.src_raw(dsc);
    match tint_from_cover(p) {
        Some(t) => {
            set_tinted(p, Some(t));
            page_paint(p);
        }
        None if pc(p).tinted => {
            // A picture with no colour to give, in place of one that had.
            set_tinted(p, None);
            page_paint(p);
        }
        None => {}
    }
}

/// The player's picture at the head, when the record is the one playing.
/// True when it is known to be the first track's picture as well, and nothing
/// more is to come; false when the first track's own is still to be loaded,
/// which then takes its place if it turns out to be another.
fn head_from_player(p: usize, first_path: &str) -> bool {
    let s = device_state::get();
    if s.current_file.is_empty() {
        return false;
    }
    let value = pd(p, |d| d.filter_value.clone());
    let Some(album) = library::track_album_value(&s.current_file) else { return false };
    if !library::album_same(&album, &value) {
        return false;
    }
    let Some((image, shown)) = player::cover_copy(HEAD_COVER_SIZE) else { return false };
    head_show_image(p, image);
    shown != 0 && cover::known_id(first_path) == Some(shown)
}

/// Collects the head's picture once the worker has it, and paints the page in
/// its colours. True while it is still coming.
pub(super) fn head_poll(p: usize) -> bool {
    let c = pc(p);
    if head_w(p).is_none() || !c.head_cover_requested || c.head_cover_settled {
        return false;
    }
    match coverloader::take(coverloader::ALBUM_HEAD) {
        Some(Some(image)) => {
            head_show_image(p, image);
            pc_mut(p, |c| c.head_cover_settled = true);
            false
        }
        Some(None) => {
            // No artwork: the glyph stays, and the theme's colours.
            pc_mut(p, |c| c.head_cover_settled = true);
            false
        }
        None => true,
    }
}

/// The heading row follows the head: empty while the head's title is below
/// it, the album's name and a bar behind it from the moment the title reaches
/// the row -- before it can run under the chevron.
pub(super) fn head_follow(p: usize) {
    if head_w(p).is_none() {
        return;
    }
    let Some(w) = pw(p) else { return };
    let cfg = cfg();
    let row = settingsrow::content_top(&cfg) - cfg.top_bar_height;
    let c = pc(p);
    let past = w.list.scroll_y() > c.head_title_top - row;
    if past == c.head_titled {
        return;
    }
    pc_mut(p, |c| c.head_titled = past);
    w.title_label.text(&if past { pd(p, |d| d.title.clone()) } else { String::new() });
    head_bar_update(p);
}

/// The bar is up while the title has gone under the heading row. Below that
/// point the head's cover can be under the corner, and while rows are being
/// chosen the corner is full of selection mode's buttons: a blur goes behind
/// them, so they read over the picture without hiding it.
pub(super) fn head_bar_update(p: usize) {
    let Some(w) = pw(p) else { return };
    let Some(bar_obj) = w.head_bar else { return };
    let has_head = head_w(p).is_some();
    let c = pc(p);
    let bar = has_head && c.head_titled;
    bar_obj.hidden(!bar);
    if let Some(blur) = w.sel_blur {
        let on = has_head && c.selecting && !bar;
        blur.hidden(!on);
        if on {
            blur.move_foreground();
            w.corner.move_foreground();
        }
    }
}

/// Takes away whatever the last list put above and between its rows.
pub(super) fn album_extras_clear(p: usize) {
    head_clear(p);
    disc_heads_clear(p);
}

/// Builds them for the list now loaded: disc headings on a record of more
/// than one disc, and the head when the alternative album view is on. The
/// head first, because the headings are placed under it.
pub(super) fn album_extras_build(p: usize) {
    if !model::panel_is_album(p) {
        return;
    }
    if ALBUM_HEAD.get() {
        head_build(p);
    }
    album_places_load(p);
    // Building the head moves the list up to the status bar. On a list that
    // was scrolled to its end, LVGL pulls the scroll back to fit, and the
    // scroll event binds rows before the head has a height or the rows their
    // numbers: every row is bound again now that both are known.
    pc_mut(p, |c| c.rows.iter_mut().for_each(|r| r.index = -2));
}

/// An album left open behind the settings is laid out again, so going back
/// to it shows the change rather than the layout it was opened with.
pub(super) fn album_head_changed(on: bool) {
    let p = TRACKS;
    let Some(w) = pw(p) else { return };
    if !model::panel_is_album(p) || pd(p, |d| d.ix.is_none()) {
        return;
    }
    for i in 0..ROW_POOL {
        rows::row_drop_thumb(p, i);
        set_rs(p, i, |r| r.index = -2);
    }
    // circle-play only without the head, whose buttons stand in for it.
    w.play_btn.hidden(on);
    let slots = if on { 0 } else { 1 };
    pc_mut(p, |c| c.corner_slots = slots);
    settingsrow::title_corner_slots(Some(w.title_label), &cfg(), slots);
    album_extras_clear(p);
    album_extras_build(p);
    w.body.height(model::body_height(p));
    w.list.scroll_to_y(0, false);
    pc_mut(p, |c| c.saved_scroll = 0);
    rows::window_update(p);
}
