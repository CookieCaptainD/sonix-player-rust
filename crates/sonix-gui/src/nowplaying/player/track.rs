//! What the page says about the track: its cover (asked of the loader,
//! never decoded here), the title and artist, the star, the source marks and
//! the format line.

use super::*;
use crate::library::{browser, medialist};
use crate::nowplaying::cover::{self, CoverImage};
use crate::nowplaying::{coverloader, trackmenu};
use sonix_system::library::{library as lib, metadata};
use sonix_system::streaming::{podcast as podcastmod, podcastsubs, qobuzsync, tidalsync};

/// The next track's cover made and kept while this one plays; only with the
/// screen on (nobody sees it arrive otherwise).
fn prefetch_next_cover() {
    if !power::screen_is_on() || LIVE_MODE.get() {
        return;
    }
    let Some(next) = playlist::peek_auto() else { return };
    if COVER.with(|c| c.shown_path == next) {
        return;
    }
    let (w, h) = cover_request_size();
    coverloader::prefetch_player(&next, w, h);
}

/// The size the sleeve is asked for in the arrangement in force: a picture
/// that does not match its widget is resampled on every frame.
fn cover_request_size() -> (i32, i32) {
    if LAYOUT_STUDIO_NOW.get() {
        let s = layout::studio_cover_geometry().0;
        (s, s)
    } else {
        COVER_BOX.get()
    }
}

/// Throws away what is on screen and asks for the artwork of `path`.
pub(super) fn reload_cover(path: &str) {
    if let Some(cb) = COVER_RELEASE_CB.get() {
        cb();
    }
    let w = w();
    // Detached before freed: nothing may draw from a buffer already gone.
    if let Some(c) = w.cover_img {
        c.src_raw(std::ptr::null());
    }
    if let Some(m) = w.player_menu {
        unsafe { lv_obj_set_style_bg_image_src(m.raw(), std::ptr::null(), 0) };
    }
    lyrics::bg_forget();
    if let (true, Some(bg)) = (LAYOUT_STUDIO_NOW.get(), w.studio_bg) {
        bg.src_raw(std::ptr::null());
    }
    COVER.with(|c| {
        c.cover = None;
        c.backdrop = None;
    });
    bar_over_player_update();
    layout::cover_show(false);
    if LAYOUT_STUDIO_NOW.get() {
        layout::studio_refresh_cover();
    }
    layout::set_over_cover(false);
    ALBUM_TONE.set(0);
    layout::paint_alt_tint();
    w.cover_panel.map(|c| c.invalidate());
    w.player_menu.map(|m| m.invalidate());
    if path.is_empty() {
        COVER.with(|c| c.request_outstanding = false);
        return;
    }
    let studio = LAYOUT_STUDIO_NOW.get();
    BACKDROP_IS_STUDIO.set(studio);
    cover::set_backdrop_upright(studio);
    let (cw, ch) = cover_request_size();
    let (bw, bh, bsh) = BACKDROP_SIZE.get();
    coverloader::request_player(path, cw, ch, bw, if studio { bsh } else { bh });
    COVER.with(|c| c.request_outstanding = true);
    // The collector rides the progress timer too: ticking even when paused.
    if let Some(t) = PROGRESS_TIMER.get() {
        t.resume();
    }
    cover_poll_start();
}

/// A track change: the loader is asked first what the new picture IS, and
/// only a different answer costs a decode (a record's next track carries the
/// same cover, which must not blink out and back).
pub(super) fn refresh_cover(path: &str) {
    if w().cover_img.is_none() {
        return;
    }
    let keep = COVER.with(|c| {
        c.shown_path = path.to_owned();
        c.shown_id != 0 && c.cover.is_some() && !path.is_empty()
    });
    if keep {
        COVER.with(|c| c.id_state = IdState::NewTrack);
        coverloader::request_player_id(path);
        if let Some(t) = PROGRESS_TIMER.get() {
            t.resume();
        }
        cover_poll_start();
        return;
    }
    COVER.with(|c| {
        c.id_state = IdState::Idle;
        c.incoming_id = 0;
    });
    reload_cover(path);
}

fn apply_cover_id_result() {
    let state = COVER.with(|c| c.id_state);
    if state == IdState::Idle {
        return;
    }
    let Some(id) = coverloader::take_player_id() else { return };
    let reload = COVER.with(|c| {
        c.id_state = IdState::Idle;
        if state == IdState::Measure {
            c.shown_id = id;
            return None;
        }
        // The same picture: everything stays exactly as it is.
        if id != 0 && id == c.shown_id {
            return None;
        }
        c.incoming_id = id;
        Some(c.shown_path.clone())
    });
    if let Some(p) = reload {
        reload_cover(&p);
    }
}

/// Picks up the worker's finished artwork; UI thread.
fn apply_cover_result() {
    if !COVER.with(|c| c.request_outstanding) {
        return;
    }
    let Some(result) = coverloader::take_player() else { return };
    COVER.with(|c| c.request_outstanding = false);
    let w = w();
    match result {
        Some((mut img, backdrop)) => {
            let measure = COVER.with(|c| {
                c.shown_id = c.incoming_id;
                c.shown_id == 0 && !c.shown_path.is_empty()
            });
            if measure {
                // The first cover after opening, a station's icon: asked of the
                // loader, since working the id out reads the file.
                COVER.with(|c| c.id_state = IdState::Measure);
                coverloader::request_player_id(&COVER.with(|c| c.shown_path.clone()));
                cover_poll_start();
            }
            // The sleeve's own colour, taken to full strength for marks drawn
            // over a dark backdrop.
            img.ensure_tone();
            let tone = if img.has_tone { img.tone } else { 0 };
            let (iw, ih) = (img.w(), img.h());
            COVER.with(|c| {
                c.cover = Some(img);
                c.backdrop = backdrop;
            });
            let (src, bd) = COVER.with(|c| {
                (c.cover.as_ref().unwrap().image().raw(), c.backdrop.as_ref().map(|b| b.image().raw()))
            });
            if let Some(ci) = w.cover_img {
                ci.src_raw(src.cast());
                ci.size(iw, ih);
                ci.center();
            }
            layout::cover_show(true);
            if let (Some(bd), Some(m)) = (bd, w.player_menu) {
                unsafe { lv_obj_set_style_bg_image_src(m.raw(), bd.cast(), 0) };
            }
            layout::set_over_cover(true);
            ALBUM_TONE.set(if tone != 0 { cover::tone_stretched(tone) } else { 0 });
            layout::paint_alt_tint();
            lyrics::bg_prepare();
            w.cover_panel.map(|c| c.invalidate());
            w.player_menu.map(|m| m.invalidate());
        }
        None => {
            COVER.with(|c| c.shown_id = 0);
            lyrics::bg_forget();
        }
    }
    bar_over_player_update();
    if lyrics::progress() > 0 {
        lyrics::look(true);
    }
    COVER.with(|c| c.incoming_id = 0);
    if LAYOUT_STUDIO_NOW.get() {
        layout::studio_refresh_cover();
    }
    prefetch_next_cover();
}

/// Both answers, if in: from the progress poll too.
pub(super) fn cover_poll_once() {
    apply_cover_id_result();
    apply_cover_result();
}

/// Collects the loader's answers quickly while any is outstanding, then
/// stops until the next question.
pub(super) fn cover_poll(t: Timer) {
    apply_cover_id_result();
    apply_cover_result();
    if COVER.with(|c| !c.request_outstanding && c.id_state == IdState::Idle) {
        t.pause();
    }
}

fn cover_poll_start() {
    match COVER_POLL_TIMER.get() {
        Some(t) => t.resume(),
        None => COVER_POLL_TIMER.set(Some(Timer::new(COVER_POLL_MS, cover_poll))),
    }
}

/// The sleeve now up, scaled to a square of `size`, with its id; only a
/// settled cover (a track change may still show the last track's).
pub fn cover_copy(size: i32) -> Option<(CoverImage, u64)> {
    COVER.with(|c| {
        if c.request_outstanding || c.id_state != IdState::Idle {
            return None;
        }
        let img = cover::scaled_copy(c.cover.as_ref()?, size)?;
        Some((img, c.shown_id))
    })
}

/// The decoded artwork lent to the screensaver; None while there is none.
pub fn cover_image() -> Option<*const lv_image_dsc_t> {
    COVER.with(|c| c.cover.as_ref().map(|i| i.image().raw()))
}

pub fn backdrop_image() -> Option<*const lv_image_dsc_t> {
    COVER.with(|c| c.backdrop.as_ref().map(|i| i.image().raw()))
}

pub(super) fn has_cover() -> bool {
    COVER.with(|c| c.cover.is_some())
}

/// The title and artist from the state, the length cache reset; on a pick
/// and when playback moves on by itself.
pub(super) fn refresh_now_playing() {
    CURRENT_TOTAL_LENGTH.set(0.0);
    // The lists mark the playing track: told here, where every change goes.
    medialist::notify_now_playing();
    browser::notify_now_playing();
    trackmenu::notify_now_playing();
    // The bar back to the start at once, never at the last track's place.
    if let Some(s) = w().progress_slider {
        s.slider_value(0, false);
    }
    set_progress_label(0.0, 0.0);
    let state = device_state::get();
    apply_live_mode(state.live);
    apply_connecting();
    // Which arrangement this source gets decides where the title goes.
    layout::update_layout(&state);
    apply_audiobook_mode(
        !state.live && audiobook::is_playing(),
        !state.live && podcastcache::is_episode(&state.current_file),
    );
    let w = w();
    if state.live {
        // The station on top, what is on air under it.
        scrolltext::set(w.song_title, &state.metadata.title);
        scrolltext::set(w.song_artist, &state.metadata.artist);
        after_texts(&state);
        refresh_cover(&state.live_cover);
        return;
    }
    let file = &state.current_file;
    let name = file.rsplit('/').next().unwrap_or(file);
    scrolltext::set(w.song_title, if state.metadata.title.is_empty() { name } else { &state.metadata.title });
    scrolltext::set(w.song_artist, metadata::shown_artist(&state.metadata));
    after_texts(&state);
    update_qobuz_badge();
    lyrics::request(&state);
    refresh_cover(file);
}

fn after_texts(state: &device_state::State) {
    lyrics::head_sync();
    layout::alt_pills_sync();
    update_fav_button();
    update_format_label(state);
}

/// What a running stream changes: the names, the bitrate, the icon once
/// downloaded (not a full refresh, which would decode the icon again).
pub(super) fn refresh_live_texts(state: &device_state::State) {
    let w = w();
    scrolltext::set(w.song_title, &state.metadata.title);
    scrolltext::set(w.song_artist, &state.metadata.artist);
    after_texts(state);
    if COVER.with(|c| c.shown_path != state.live_cover) {
        refresh_cover(&state.live_cover);
    }
}

fn fav_refresh_posted() {
    gui::post(update_fav_button);
}

fn current_qobuz_track() -> i64 {
    let f = device_state::get().current_file;
    if f.is_empty() {
        0
    } else {
        qobuzcache::track_id(&f)
    }
}

fn current_tidal_track() -> i64 {
    let f = device_state::get().current_file;
    if f.is_empty() {
        0
    } else {
        tidalcache::track_id(&f)
    }
}

/// The podcast the episode belongs to, from the sidecar written at download
/// (no network needed).
pub fn current_podcast_feed() -> Option<(i64, podcastmod::Feed)> {
    let s = device_state::get();
    if s.live || s.current_file.is_empty() {
        return None;
    }
    let id = podcastcache::feed_id(&s.current_file).filter(|i| *i > 0)?;
    let feed = podcastmod::Feed {
        id,
        // The podcast's name is also the episode's album tag.
        title: s.metadata.album.clone(),
        author: podcastcache::tag(&s.current_file, "feed_author").unwrap_or_default(),
        image: podcastcache::tag(&s.current_file, "feed_image").unwrap_or_default(),
        ..Default::default()
    };
    Some((id, feed))
}

fn current_podcast_episode() -> bool {
    let f = device_state::get().current_file;
    !f.is_empty() && podcastcache::is_episode(&f)
}

/// The mark of the one service the track comes from, decided together so
/// two can never overlap.
pub(super) fn update_qobuz_badge() {
    let live = LIVE_MODE.get();
    let q = !live && current_qobuz_track() != 0;
    let t = !live && !q && current_tidal_track() != 0;
    let p = !live && !q && !t && current_podcast_episode();
    let w = w();
    for (b, on) in [(w.qobuz_badge, q), (w.tidal_badge, t), (w.podcast_badge, p)] {
        if let Some(b) = b {
            b.hidden(!on);
            if on {
                b.move_foreground();
            }
        }
    }
}

/// The star from wherever it lives: radio favourites, followed podcasts, the
/// Qobuz/Tidal account, the library. Its colour is decided here only.
pub(super) fn update_fav_button() {
    let Some(icon) = w().fav_btn_icon else { return };
    let starred = if let Some(st) = radio::current_station() {
        radio::store::fav_contains(&st.uuid)
    } else if let Some((id, _)) = current_podcast_feed() {
        podcastsubs::is_followed(id)
    } else if let Some(q) = Some(current_qobuz_track()).filter(|q| *q > 0) {
        // Drawn empty until the mirror arrives; one request per session.
        let s = qobuzsync::SYNC.is_favorite(q);
        qobuzsync::SYNC.favorites_refresh(Some(fav_refresh_posted));
        s
    } else if let Some(t) = Some(current_tidal_track()).filter(|t| *t > 0) {
        let s = tidalsync::SYNC.is_favorite(t);
        tidalsync::SYNC.favorites_refresh(Some(fav_refresh_posted));
        s
    } else {
        // device_state, the same source the toggle uses.
        let f = device_state::get().current_file;
        !f.is_empty() && lib::fav_contains(&f)
    };
    if starred {
        icon.src(&*ICON_STAR_FILLED);
        icon.style_image_recolor(crate::lv::rgb(246, 211, 45), 0); // Adwaita yellow
    } else {
        icon.src(&*ICON_STAR);
        icon.style_image_recolor(if LAYOUT_ALT_NOW.get() { layout::alt_ink() } else { crate::lv::rgb(150, 150, 150) }, 0);
    }
    icon.style_image_recolor_opa(OPA_COVER, 0);
}

/// A failed account star has to be said: it filled in optimistically.
fn fav_done(fallback: &'static str) -> qobuzsync::Done {
    Box::new(move |ok, err| {
        let msg = if ok { String::new() } else { err.filter(|e| !e.is_empty()).unwrap_or_else(|| tr(fallback)) };
        gui::post(move || {
            if !msg.is_empty() {
                gui::popup_show(&msg);
            }
            update_fav_button();
        });
    })
}

pub(super) fn fav_clicked() {
    if let Some(st) = radio::current_station() {
        if radio::store::fav_contains(&st.uuid) {
            radio::store::fav_remove(&st.uuid);
        } else {
            radio::store::fav_add(&st);
        }
        update_fav_button();
        return;
    }
    // A podcast: followed or not, written at once.
    if let Some((id, feed)) = current_podcast_feed() {
        if podcastsubs::is_followed(id) {
            podcastsubs::unfollow(id);
        } else {
            podcastsubs::follow(&feed);
        }
        update_fav_button();
        return;
    }
    let s = device_state::get();
    if s.current_file.is_empty() {
        return;
    }
    // An account's track goes to the account: a cache path dies soon.
    let q = qobuzcache::track_id(&s.current_file);
    if q > 0 {
        let want = !qobuzsync::SYNC.is_favorite(q);
        qobuzsync::SYNC.favorite_toggle(q, want, Some(fav_done("qobuz_favourites_failed")));
        update_fav_button();
        return;
    }
    let t = tidalcache::track_id(&s.current_file);
    if t > 0 {
        let want = !tidalsync::SYNC.is_favorite(t);
        tidalsync::SYNC.favorite_toggle(t, want, Some(fav_done("tidal_favourites_failed")));
        update_fav_button();
        return;
    }
    let title = if s.metadata.title.is_empty() {
        s.current_file.rsplit('/').next().unwrap_or("").to_owned()
    } else {
        s.metadata.title.clone()
    };
    // No popup: the star filling in is the whole feedback.
    lib::fav_toggle(&s.current_file, &title, &s.metadata.artist);
    update_fav_button();
}

/// Studio's quality mark, asked of the stream: none on a podcast.
fn studio_quality_mark(s: &device_state::State) -> Option<&'static Icon> {
    if !s.live && podcastcache::is_episode(&s.current_file) {
        return None;
    }
    let info = audio::stream_info();
    if info.dsd_multiple > 0 {
        return Some(&ICON_QUALITY_DSD);
    }
    if s.live || info.lossy {
        return Some(&ICON_QUALITY_LOSSY);
    }
    // CD: 16 bit at 44.1 kHz or below; above it Hi-Res.
    if info.sample_rate > 44100 || info.bits > 16 {
        Some(&ICON_QUALITY_HIFI)
    } else if info.sample_rate > 0 {
        Some(&ICON_QUALITY_CD)
    } else {
        None
    }
}

fn khz(rate: f64) -> String {
    // %g
    let v = rate / 1000.0;
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v}")
    }
}

/// "16/44.1 FLAC", the way the stock player writes it.
pub(super) fn update_format_label(s: &device_state::State) {
    let w = w();
    if let (true, Some(qi)) = (LAYOUT_STUDIO_NOW.get(), w.studio_quality_icon) {
        match studio_quality_mark(s) {
            Some(m) => {
                qi.src(m);
                qi.hidden(false);
            }
            None => qi.hidden(true),
        }
    }
    let Some(f) = w.format_label else { return };
    if s.live {
        // Lossy by bitrate, lossless by depth and rate; the decoder's codec.
        let n = radio::get_now();
        let text = if n.bits > 0 && n.sample_rate > 0 && !n.codec.is_empty() {
            format!("{}/{} {}", n.bits, khz(n.sample_rate as f64), n.codec)
        } else if n.bitrate > 0 {
            format!("{} kbps {}", n.bitrate, if n.codec.is_empty() { "MP3" } else { &n.codec })
        } else {
            n.codec.clone()
        };
        f.text(&text);
        return;
    }
    // Nothing on a podcast: no better version to buy.
    if s.stream_sample_rate <= 0 || s.current_file.is_empty() || podcastcache::is_episode(&s.current_file) {
        f.text("");
        return;
    }
    let kind: String = s
        .current_file
        .rsplit_once('.')
        .map(|(_, e)| e.chars().take(7).collect::<String>().to_ascii_uppercase())
        .unwrap_or_default();
    let info = audio::stream_info();
    // A DSD track says what it is, not what carries it.
    if info.dsd_multiple > 0 {
        f.text(&format!("DSD{}", info.dsd_multiple));
        return;
    }
    // The decoder's codec (an .m4a is AAC or ALAC), else the extension.
    let name = if info.codec.is_empty() { kind } else { info.codec.clone() };
    if info.lossy {
        // A lossy file has no bit depth: its bitrate, the nominal one first
        // (a growing cache file's average would climb on screen).
        let mut kbps = info.bitrate_kbps as i64;
        if kbps <= 0 && !qobuzcache::owns(&s.current_file) && !tidalcache::owns(&s.current_file) && s.progress_total_secs > 0.5 {
            if let Ok(m) = std::fs::metadata(&s.current_file) {
                if m.len() > 0 {
                    kbps = (m.len() as f64 * 8.0 / s.progress_total_secs / 1000.0 + 0.5) as i64;
                }
            }
        }
        f.text(&if kbps > 0 { format!("{kbps} kbps {name}") } else { name });
        return;
    }
    let bits = if info.bits > 0 { info.bits } else { 16 };
    f.text(&format!("{bits}/{} {name}", khz(s.stream_sample_rate as f64)));
}
