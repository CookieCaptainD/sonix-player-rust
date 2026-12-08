//! The transport's dress for what is playing: a stream, a book, a podcast;
//! the chapter stop; the play/pause glyph and the poll's pace; the place in
//! the queue and the stretch of the file the bar stands for.

use super::*;

/// While a station connects, stop, previous and next are greyed out: a tap
/// then only makes the wait longer.
pub(super) fn apply_connecting() {
    let connecting = radio::is_connecting();
    if connecting == CONNECTING_SHOWN.get() {
        return;
    }
    CONNECTING_SHOWN.set(connecting);
    let w = w();
    for b in [w.play_btn, w.prev_btn, w.next_btn].into_iter().flatten() {
        b.set_state(LV_STATE_DISABLED, connecting);
    }
}

fn hide_all(objs: &[Option<Obj>], hidden: bool) {
    for o in objs.iter().flatten() {
        o.hidden(hidden);
    }
}

/// Between a track and a live stream; cheap and idempotent.
pub(super) fn apply_live_mode(live: bool) {
    // On a station from a list, previous and next stay and move along it.
    let custom_nav = live && radio::store::can_step();
    let transport_hidden = live && !custom_nav;
    let w = w();
    if live == LIVE_MODE.get() && transport_hidden == LIVE_TRANSPORT_HIDDEN.get() && custom_nav == LIVE_CUSTOM_NAV.get()
    {
        return;
    }
    LIVE_MODE.set(live);
    LIVE_TRANSPORT_HIDDEN.set(transport_hidden);
    LIVE_CUSTOM_NAV.set(custom_nav);
    // No queue, no length, no repeat mode on a stream: the mode belongs to the
    // queue the radio interrupted, and a tap would change it silently.
    hide_all(&[w.more_btn, w.repeat_btn, w.progress_slider, w.elapsed_label, w.remaining_label], live);
    // The row under the bar stays for a station from a list (its place in it).
    hide_all(&[w.below_slider], live && !custom_nav);
    hide_all(&[w.wave_box], live || !LAYOUT_WAVE_NOW.get());
    hide_all(&[w.prev_btn, w.next_btn], transport_hidden);
    if let Some(b) = w.live_badge {
        b.hidden(!live);
        if live {
            b.move_foreground();
        }
    }
    // The marks share a corner; a stream comes from none of the services.
    if live {
        hide_all(&[w.tidal_badge, w.podcast_badge, w.qobuz_badge], true);
    }
    if let Some(i) = w.cover_placeholder {
        i.src(if live {
            &*ICON_RADIO_PLAYER
        } else if AUDIOBOOK_MODE.get() {
            &*ICON_BOOK_HEADPHONES
        } else {
            &*ICON_MUSIC_NOTE
        });
    }
}

/// Dresses the player for a book, a podcast or a track; idempotent.
pub(super) fn apply_audiobook_mode(book: bool, podcast: bool) {
    // Marked up decides what the chapter button does; a folder book's files
    // are its chapters.
    let chapters = book && (audiobook::chapter_count() > 0 || audiobook::part_count() > 1);
    // Two settings on two pages: a book's jump steps over a pause, a
    // podcast's over a sponsor read.
    let skips = book || podcast;
    let (back, forward) = if podcast && !book {
        (podcastmod::skip_back(), podcastmod::skip_forward())
    } else {
        (audiobook::skip_back(), audiobook::skip_forward())
    };
    if AUDIOBOOK_MODE_VALID.get()
        && book == AUDIOBOOK_MODE.get()
        && podcast == PODCAST_MODE.get()
        && chapters == AUDIOBOOK_HAS_CHAPTERS.get()
        && back == SKIP_SHOWN.get().0
        && forward == SKIP_SHOWN.get().1
    {
        return;
    }
    AUDIOBOOK_MODE.set(book);
    PODCAST_MODE.set(podcast);
    AUDIOBOOK_HAS_CHAPTERS.set(chapters);
    SKIP_SHOWN.set((back, forward));
    AUDIOBOOK_MODE_VALID.set(true);
    let w = w();
    if let Some(i) = w.prev_icon {
        i.src(match (skips, back) {
            (false, _) => &*ICON_SKIP_BACK,
            (_, audiobook::SKIP_HUGE) => &*ICON_PREV_60,
            (_, audiobook::SKIP_LONG) => &*ICON_PREV_30,
            _ => &*ICON_PREV_10,
        });
    }
    if let Some(i) = w.next_icon {
        i.src(match (skips, forward) {
            (false, _) => &*ICON_SKIP_FORWARD,
            (_, audiobook::SKIP_HUGE) => &*ICON_NEXT_60,
            (_, audiobook::SKIP_LONG) => &*ICON_NEXT_30,
            _ => &*ICON_NEXT_10,
        });
    }
    // A book's menu behind the usual glyph; on a podcast the episodes direct.
    if let Some(i) = w.more_btn_icon {
        i.src(if podcast && !book { &*ICON_PODCAST_EPISODES } else { &*ICON_ELLIPSIS_VERTICAL });
    }
    // The star and repeat belong to the music library and its queue. On a
    // podcast the star follows the podcast; repeat still goes.
    hide_all(&[w.fav_btn], book);
    hide_all(&[w.repeat_btn], book || podcast);
    if let Some(s) = w.speed_btn {
        s.hidden(!(book || podcast));
        if book || podcast {
            update_speed_button();
        }
    }
    if let (Some(i), false) = (w.cover_placeholder, LIVE_MODE.get()) {
        i.src(if book {
            &*ICON_BOOK_HEADPHONES
        } else if podcast {
            &*ICON_PODCAST_COVER
        } else {
            &*ICON_MUSIC_NOTE
        });
    }
}

/// Where the chapter being listened to ends; 0 without chapters or on the
/// last one. Asked per poll, so a jump elsewhere needs telling nobody.
fn current_chapter_end(position: f64) -> f64 {
    audiobook::chapter_at(position).and_then(|i| audiobook::chapter(i + 1)).map_or(0.0, |c| c.start)
}

fn pause_book_at(seconds: f64) {
    device_state::seek(seconds);
    if audio::status() == audio::Status::Playing {
        audiobook::suppress_rewind_once();
        device_state::toggle_play_pause();
    }
    // Written through: stopping on purpose is when the player is put down.
    audiobook::note_position(seconds, 0.0, true);
}

/// The chapter boundary, on every poll while a book plays (the sleep timers
/// live in sleeptimer).
pub(super) fn audiobook_auto_stop(state: &device_state::State) -> bool {
    if state.status != audio::Status::Playing || !audiobook::stop_at_chapter_end() {
        return false;
    }
    let end = current_chapter_end(state.progress_current_secs);
    if end > 0.0 && state.progress_current_secs >= end - 0.5 {
        pause_book_at(end);
        return true;
    }
    false
}

/// The jump of the buttons and the side keys, clamped at both ends; written
/// through at once (a deliberate move).
pub(super) fn audiobook_seek_by(delta: f64, state: &device_state::State) {
    let length = if state.progress_total_secs > 0.0 { state.progress_total_secs } else { CURRENT_TOTAL_LENGTH.get() };
    let mut target = (state.progress_current_secs + delta).max(0.0);
    if length > 1.0 && target > length - 1.0 {
        target = length - 1.0;
    }
    device_state::seek(target);
    audiobook::note_position(target, length, true);
}

/// Which sleep timer owns what plays. The radio, the Game Boy and the
/// receiver have no pause to give: none.
fn sleeptimer_kind_playing() -> Option<sleeptimer::Kind> {
    if radio::is_active() || gearboy::running() || btreceiver::is_active() {
        return None;
    }
    if audiobook::is_playing() {
        return Some(sleeptimer::Kind::Audiobook);
    }
    if podcastcache::is_episode(&audio::current_file()) {
        return Some(sleeptimer::Kind::Podcast);
    }
    Some(sleeptimer::Kind::Music)
}

/// The play/pause glyph and the poll's pace, optimistically after a press
/// and from every poll. On a stream the button says stop (no pause: it
/// reconnects).
pub(super) fn apply_playback_status(status: audio::Status) {
    let playing = status == audio::Status::Playing;
    let w = w();
    if let Some(i) = w.play_btn_icon {
        i.src(match (LIVE_MODE.get(), playing) {
            (true, true) => &*ICON_STOP,
            (false, true) => &*ICON_PAUSE,
            _ => &*ICON_PLAY,
        });
        i.tint(chrome_accent());
    }
    // Never paused: a track change reads STOPPED for a moment. Fast for a few
    // polls after a stop, the window the queue needs to start the next one.
    if playing {
        POLLS_SINCE_STOP.set(0);
    } else if POLLS_SINCE_STOP.get() < POLLS_FAST_AFTER_STOP {
        POLLS_SINCE_STOP.set(POLLS_SINCE_STOP.get() + 1);
    }
    let settling = POLLS_SINCE_STOP.get() < POLLS_FAST_AFTER_STOP;
    if let Some(t) = PROGRESS_TIMER.get() {
        t.set_period(if playing || settling { POLL_PERIOD_PLAYING_MS } else { POLL_PERIOD_IDLE_MS });
        t.resume();
    }
    topbar::refresh_playback();
    // Every route into and out of playing comes through here.
    sleeptimer::note_playing(if playing { sleeptimer_kind_playing() } else { None });
    super::sleep_timer_sync();
}

/// "3/24": the track's place in the LIST (not the shuffled deal); None where
/// there is nothing to be lost in (one track, a book, a stream, DLNA).
pub fn queue_position() -> Option<(usize, usize)> {
    if LIVE_MODE.get() {
        return if LIVE_CUSTOM_NAV.get() { radio::store::list_position().map(|(i, n)| (i + 1, n)) } else { None };
    }
    let total = playlist::count();
    let index = playlist::current_index();
    if total <= 1 || index.is_none() || AUDIOBOOK_MODE.get() || dlna::owns_playback() {
        return None;
    }
    Some((playlist::current_entry() + 1, total))
}

fn current_chapter_title(position: f64) -> Option<String> {
    if !AUDIOBOOK_MODE.get() || !AUDIOBOOK_HAS_CHAPTERS.get() {
        return None;
    }
    let i = audiobook::chapter_at(position)?;
    Some(audiobook::chapter(i)?.title)
}

pub(super) fn update_queue_position(position: f64) {
    if let Some(l) = w().queue_position_label {
        let text = queue_position()
            .map(|(p, n)| format!("{p}/{n}"))
            .or_else(|| current_chapter_title(position));
        l.text(&text.unwrap_or_default());
    }
}

/// The stretch of the file the bar stands for: the chapter, on a marked-up
/// book with Audiobooks > Show duration set so.
fn view_update(position: f64, total: f64) {
    let total = total.max(0.0);
    VIEW.set((0.0, total));
    if total <= 0.0 || !AUDIOBOOK_MODE.get() || !AUDIOBOOK_HAS_CHAPTERS.get() || !audiobook::duration_per_chapter() {
        return;
    }
    let Some(i) = audiobook::chapter_at(position) else { return };
    let Some(start) = audiobook::chapter(i).map(|c| c.start) else { return };
    let end = audiobook::chapter(i + 1).map_or(total, |c| c.start.min(total));
    if start < 0.0 || end - start < 1.0 {
        return; // a mark with nothing after it: the whole file is better
    }
    VIEW.set((start, end - start));
}

/// `position` along the bar, 0..1000.
pub(super) fn view_value(position: f64) -> i32 {
    let (start, length) = VIEW.get();
    if length <= 0.0 {
        return 0;
    }
    (((position - start) / length).clamp(0.0, 1.0) * 1000.0) as i32
}

/// The second of the file that slider value `v` is.
pub(super) fn view_seconds(v: i32) -> f64 {
    let (start, length) = VIEW.get();
    start + length * v as f64 / 1000.0
}

/// The two clocks under the ends of the bar: elapsed and length, of the file
/// or of the chapter.
pub(super) fn set_progress_label(current: f64, total: f64) {
    view_update(current, total);
    let (start, length) = VIEW.get();
    let w = w();
    let mut shown = 0.0;
    if length > 0.0 {
        if let Some(s) = w.progress_slider {
            s.slider_value(view_value(current), false);
        }
        shown = (current - start).max(0.0);
    }
    if let Some(l) = w.elapsed_label {
        l.text(&utils::format_seconds(shown));
    }
    if let Some(l) = w.remaining_label {
        l.text(&utils::format_seconds(length));
    }
    update_queue_position(current);
}
