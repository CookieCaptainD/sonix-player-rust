//! The transport: speed, repeat, the poll that keeps the page honest, the
//! buttons, the side keys and the held-key rewind, the overflow menu and the
//! bar under the finger.

use super::*;
use crate::library::audiobookextras;
use crate::nowplaying::{chapters, trackmenu};
use crate::shell::popover;
use sonix_system::streaming::{podcast as podcastmod, podcaststate};

/// An episode has its own speed, apart from the books'.
fn speed_is_podcast() -> bool {
    PODCAST_MODE.get() && !AUDIOBOOK_MODE.get()
}

fn speed_current_permille() -> i32 {
    if speed_is_podcast() {
        podcastmod::speed_permille()
    } else {
        audiobook::speed_permille()
    }
}

/// The gauge in the accent whenever not at normal speed.
pub(super) fn update_speed_button() {
    let Some(i) = w().speed_btn_icon else { return };
    let normal = speed_current_permille() == audiobook::SPEED_NORMAL;
    i.tint(if normal { crate::lv::rgb(100, 100, 100) } else { chrome_accent() });
}

fn speed_pick(permille: i32) {
    let p = if speed_is_podcast() {
        podcastmod::set_speed_permille(permille);
        podcastmod::speed_permille()
    } else {
        audiobook::set_speed_permille(permille);
        audiobook::speed_permille()
    };
    // Straight to the playback thread: heard within a period.
    audio::set_speed(p as f64 / 1000.0);
    update_speed_button();
}

/// A choice between alternatives: the current one ticked.
fn speed_menu(anchor: Obj) {
    const CHOICES: [(i32, &str); 7] =
        [(500, "0.5x"), (750, "0.75x"), (1000, "1.0x"), (1250, "1.25x"), (1500, "1.5x"), (1750, "1.75x"), (2000, "2.0x")];
    let current = speed_current_permille();
    let items: Vec<popover::Item> =
        CHOICES.iter().map(|&(v, l)| popover::Item::new(l, move || speed_pick(v)).checked(v == current)).collect();
    popover::show(anchor, &items);
}

/// The mode's icon in the accent of the moment, grey when off.
pub(super) fn update_repeat_button() {
    let Some(i) = w().repeat_btn_icon else { return };
    let (icon, on) = match playlist::mode() {
        playlist::Mode::RepeatOne => (&ICON_REPEAT_ONE, true),
        playlist::Mode::RepeatAll => (&ICON_REPEAT_ALL, true),
        playlist::Mode::Shuffle => (&ICON_SHUFFLE, true),
        playlist::Mode::ShuffleRepeat => (&ICON_SHUFFLE_REPEAT, true),
        playlist::Mode::StopAfterTrack => (&ICON_REPEAT_OFF, true),
        playlist::Mode::Normal => (&ICON_REPEAT_OFF, false),
    };
    i.src(&**icon);
    i.tint(if on { chrome_accent() } else { crate::lv::rgb(100, 100, 100) });
}

/// A track finished by itself: on along the queue, or stay stopped.
fn handle_track_finished() {
    // DLNA's queue is the phone's: tell it, wait for the next URL.
    if dlna::owns_playback() {
        dlna::notify_finished();
        return;
    }
    // "Stop at the end of the episode": the queue left where it is.
    if podcastmod::stop_at_episode_end() && podcastcache::is_episode(&audio::current_file()) {
        log_info!("player: end of the episode; not starting the next");
        track::refresh_now_playing();
        return;
    }
    if device_state::advance_auto().is_some() {
        track::refresh_now_playing();
    } else {
        // The queue ran out: the last track went into the history.
        trackmenu::notify_now_playing();
    }
}

/// From the playback thread: the next track starts now, while the gapless
/// PCM still has its queue to play.
pub(super) fn track_end_hook() {
    gui::post(|| {
        if device_state::take_completion() {
            handle_track_finished();
        }
    });
}

/// Reconciles the page with playback: the one place that keeps the button
/// and the bar from going stale after a track ends by itself.
pub(super) fn update_progress() {
    if device_state::take_completion() {
        handle_track_finished();
    }
    let mut state = device_state::get();
    // The live source moves under the player without a track change.
    let serial = radio::now_serial();
    if state.live != WAS_LIVE.get() {
        WAS_LIVE.set(state.live);
        LAST_SERIAL.set(serial);
        track::refresh_now_playing();
        state = device_state::get();
    } else if state.live && serial != LAST_SERIAL.get() {
        LAST_SERIAL.set(serial);
        track::refresh_live_texts(&state);
    }
    // Every poll: AirPlay takes the DAC without changing the track, and
    // radio.txt can be reloaded under a station.
    layout::update_layout(&state);
    apply_live_mode(state.live);
    apply_connecting();
    if state.progress_total_secs > 0.0 {
        CURRENT_TOTAL_LENGTH.set(state.progress_total_secs);
    }
    // The truth the smoothing works from, and when it was true.
    PROGRESS_ANCHOR.set((state.progress_current_secs, unsafe { lv_tick_get() }));
    PROGRESS_RUNNING.set(state.status == audio::Status::Playing && state.progress_total_secs > 0.0);
    smooth_timer_sync();
    set_progress_label(state.progress_current_secs, CURRENT_TOTAL_LENGTH.get());
    layout::wave_refresh(&COVER.with(|c| c.shown_path.clone()), state.progress_current_secs);
    if state.status == audio::Status::Playing && !state.live {
        device_state::read_ahead(state.progress_current_secs, state.progress_total_secs);
    }
    lyrics::request(&state);
    lyrics::follow(state.progress_current_secs);
    apply_playback_status(state.status);
    // Every poll: a scan finishing can change the answer under a track.
    apply_audiobook_mode(
        !state.live && audiobook::is_playing(),
        !state.live && podcastcache::is_episode(&state.current_file),
    );
    track::update_format_label(&state); // rate and bits settle after the start
    led::update_playback(
        state.status == audio::Status::Playing,
        state.stream_sample_rate,
        !state.live && podcastcache::is_episode(&state.current_file),
        !state.live && audio::stream_info().dsd_multiple > 0,
    );
    // Where the book got to, per book; forced when playback stops or pauses.
    if !state.live && AUDIOBOOK_MODE.get() {
        let stopped_itself = audiobook_auto_stop(&state);
        let changed = state.status != BOOK_LAST_STATUS.replace(state.status);
        // Not when it just stopped itself: that wrote the place it stopped at.
        if !stopped_itself {
            audiobook::note_position(
                state.progress_current_secs,
                state.progress_total_secs,
                changed || state.status != audio::Status::Playing,
            );
        }
    }
    if !state.live && podcastcache::is_episode(&state.current_file) {
        let changed = state.status != EPISODE_LAST_STATUS.replace(state.status);
        podcaststate::note(&state.current_file, state.progress_current_secs, state.progress_total_secs, changed);
    }
    // "Remember track" lives in device_state.
    device_state::remember_note();
}

/// A stream is stopped, not paused (it reconnects); nothing while connecting.
pub(super) fn play_clicked() {
    if radio::is_active() {
        if radio::is_connecting() {
            return;
        }
        if radio::is_playing() {
            radio::stop();
        } else {
            radio::resume();
        }
        refresh_now_playing();
        return;
    }
    // Optimistic; the next poll reconciles.
    apply_playback_status(device_state::toggle_play_pause());
}

/// Previous and next on a stream: true when the press was the stream's.
fn live_step(step: i32) -> bool {
    if !radio::is_active() {
        return false;
    }
    if !radio::is_connecting() && radio::store::step(step) {
        track::refresh_now_playing();
    }
    true
}

/// One step back: the book's or the podcast's own setting; on music fixed.
const STEP_BACK_MUSIC_SECONDS: i32 = 10;

fn step_back_seconds() -> i32 {
    if PODCAST_MODE.get() && !AUDIOBOOK_MODE.get() {
        podcastmod::skip_back()
    } else if AUDIOBOOK_MODE.get() {
        audiobook::skip_back()
    } else {
        STEP_BACK_MUSIC_SECONDS
    }
}

/// Back three seconds in restarts the track; earlier goes to the previous.
fn prev_or_restart(state: &device_state::State) {
    if state.progress_current_secs > 3.0 {
        device_state::seek(0.0);
    } else if device_state::prev().is_some() {
        track::refresh_now_playing();
    } else {
        device_state::seek(0.0);
    }
}

/// What the on-screen previous does (the control centre too): seconds on a
/// book or podcast, Spotify-style previous on a track.
pub fn screen_prev() {
    if live_step(-1) {
        return;
    }
    let state = device_state::get();
    if AUDIOBOOK_MODE.get() || PODCAST_MODE.get() {
        audiobook_seek_by(-(step_back_seconds() as f64), &state);
    } else {
        prev_or_restart(&state);
    }
    update_progress();
}

pub fn screen_next() {
    if live_step(1) {
        return;
    }
    if AUDIOBOOK_MODE.get() || PODCAST_MODE.get() {
        let fwd = if PODCAST_MODE.get() && !AUDIOBOOK_MODE.get() { podcastmod::skip_forward() } else { audiobook::skip_forward() };
        audiobook_seek_by(fwd as f64, &device_state::get());
    } else if device_state::next().is_some() {
        track::refresh_now_playing();
    }
    update_progress();
}

/// The side keys, from any page.
pub fn key_play_pause() {
    apply_playback_status(device_state::toggle_play_pause());
}

/// Previous/next track on a podcast, deliberately: the episodes are a real
/// queue and jumps are on screen. A book (one file) jumps.
pub fn key_next() {
    if live_step(1) {
        return;
    }
    if dlna::owns_playback() {
        dlna::request_next();
        return;
    }
    if AUDIOBOOK_MODE.get() {
        audiobook_seek_by(audiobook::skip_forward() as f64, &device_state::get());
    } else if device_state::next().is_some() {
        track::refresh_now_playing();
    }
    update_progress();
}

pub fn key_prev() {
    if live_step(-1) {
        return;
    }
    let state = device_state::get();
    if dlna::owns_playback() {
        if state.progress_current_secs > 3.0 {
            device_state::seek(0.0);
        } else {
            dlna::request_prev();
        }
        return;
    }
    if AUDIOBOOK_MODE.get() {
        audiobook_seek_by(-(audiobook::skip_back() as f64), &state);
    } else {
        prev_or_restart(&state);
    }
    update_progress();
}

/// A remote's play/pause key held: one step of HOLD_STEP_SECONDS per
/// repeat, the music heard in between (a paused track plays for it).
/// `was_playing`: what it did before the hold, read by the input handler.
pub fn key_seek(forward: bool, was_playing: bool) {
    if radio::is_active() {
        return;
    }
    let state = device_state::get();
    if state.live || state.progress_total_secs <= 0.0 {
        return;
    }
    if !HOLD_SEEK_ACTIVE.replace(true) {
        HOLD_SEEK_WAS_PAUSED.set(!was_playing);
    }
    let step = sonix_system::input::handler::HOLD_STEP_SECONDS;
    audiobook_seek_by(if forward { step } else { -step }, &state);
    if audio::status() == audio::Status::Paused {
        apply_playback_status(device_state::toggle_play_pause());
    }
    update_progress();
}

/// Paused before the hold: paused again where it reached.
pub fn key_seek_end() {
    let pause_again = HOLD_SEEK_ACTIVE.replace(false) && HOLD_SEEK_WAS_PAUSED.replace(false);
    if pause_again && audio::status() == audio::Status::Playing {
        apply_playback_status(device_state::toggle_play_pause());
        update_progress();
    }
}

/// Starts part `index` of the folder book from its start, the book's parts
/// the queue (as the chapters page does).
fn play_book_part(index: usize) {
    let count = audiobook::part_count();
    let paths: Vec<String> = (0..count).map_while(|i| audiobook::part(i).map(|(_, p)| p)).collect();
    if index < count && paths.len() == count {
        device_state::play_list_ordered(&paths, index);
        refresh_now_playing();
    }
}

fn book_seek_to(target: f64, state: &device_state::State) {
    audiobook_seek_by(target - state.progress_current_secs, state);
    refresh_now_playing();
}

/// Two clicks of a remote's play/pause: in a book the next chapter (at
/// most five minutes on), anywhere else the next track.
pub fn key_chapter_next() {
    if !AUDIOBOOK_MODE.get() || radio::is_active() || dlna::owns_playback() {
        return key_next();
    }
    let state = device_state::get();
    let length = if state.progress_total_secs > 0.0 { state.progress_total_secs } else { CURRENT_TOTAL_LENGTH.get() };
    match audiobook::chapter_jump_next(state.progress_current_secs, &audiobook::chapter_starts(), length, audiobook::has_next_part()) {
        Some(audiobook::ChapterJump::Seek(t)) => book_seek_to(t, &state),
        Some(audiobook::ChapterJump::NextPart) => {
            if let Some(i) = audiobook::part_current() {
                play_book_part(i + 1);
            }
        }
        Some(audiobook::ChapterJump::PrevPart) | None => {}
    }
    update_progress();
}

/// Three clicks: in a book the chapter's start, in its first three seconds
/// the previous chapter (at most five minutes back); anywhere else the
/// track's start or, in its first three seconds, the previous track.
pub fn key_chapter_prev() {
    if !AUDIOBOOK_MODE.get() || radio::is_active() || dlna::owns_playback() {
        return key_prev();
    }
    let state = device_state::get();
    match audiobook::chapter_jump_prev(state.progress_current_secs, &audiobook::chapter_starts(), audiobook::has_prev_part()) {
        audiobook::ChapterJump::Seek(t) => book_seek_to(t, &state),
        audiobook::ChapterJump::PrevPart => {
            if let Some(i) = audiobook::part_current() {
                play_book_part(i.saturating_sub(1));
            }
        }
        audiobook::ChapterJump::NextPart => {}
    }
    update_progress();
}

/// The book's menu, the episodes on a podcast, the track menu otherwise.
pub(super) fn more_clicked(anchor: Obj) {
    if AUDIOBOOK_MODE.get() {
        let items = [
            popover::Item::new("chapters", || {
                if AUDIOBOOK_HAS_CHAPTERS.get() {
                    chapters::open();
                } else {
                    gui::notify_popup("player_this_audiobook_has_no_chapters_2");
                }
            }),
            popover::Item::new("audiobook_add_bookmark", audiobookextras::add_bookmark),
            popover::Item::new("bookmarks", audiobookextras::open_current_bookmarks),
            popover::Item::new("audiobook_summary", audiobookextras::open_current_summary),
        ];
        popover::show(anchor, &items);
        return;
    }
    if PODCAST_MODE.get() {
        trackmenu::open_queue();
        return;
    }
    trackmenu::open(anchor);
}

pub(super) fn repeat_clicked() {
    playlist::cycle_mode();
    update_repeat_button();
}

pub(super) fn speed_clicked(anchor: Obj) {
    speed_menu(anchor);
}

/// The bar under the finger: the poll and the smoothing must not fight it;
/// the left clock and the waveform preview where it would land.
pub(super) fn slider_event(e: Event) {
    let w = w();
    let Some(s) = w.progress_slider else { return };
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        PROGRESS_TIMER.get().map(|t| t.pause());
        SMOOTH_TIMER.get().map(|t| t.pause());
    }
    if code == LV_EVENT_RELEASED {
        device_state::seek(view_seconds(s.get_slider_value()));
        PROGRESS_TIMER.get().map(|t| t.resume());
    }
    if code == LV_EVENT_VALUE_CHANGED {
        let seconds = view_seconds(s.get_slider_value());
        if let Some(l) = w.elapsed_label {
            l.text(&utils::format_seconds(seconds - VIEW.get().0));
        }
        layout::wave_preview(seconds);
    }
}

/// The bar and the shape carried forward between polls from the clock;
/// drawn only when a pixel would change, and only on a lit, open sheet.
pub(super) fn smooth_tick(_: Timer) {
    let (start, length) = VIEW.get();
    if !PROGRESS_RUNNING.get() || length <= 0.1 || !SHEET_OPEN.get() || !power::screen_is_on() {
        return;
    }
    let (anchor, at) = PROGRESS_ANCHOR.get();
    let seconds = (anchor + unsafe { lv_tick_elaps(at) } as f64 / 1000.0).min(start + length);
    let v = view_value(seconds);
    if let Some(s) = w().progress_slider {
        if v != s.get_slider_value() {
            s.slider_value(v, false);
        }
    }
    layout::wave_preview(seconds);
    lyrics::follow(seconds);
}

/// The poll: finished artwork collected, the page reconciled.
pub(super) fn poll_tick(_: Timer) {
    track::cover_poll_once();
    update_progress();
}

/// Sixteen wake-ups a second only while a bar moves on a sheet that can be
/// seen.
pub(super) fn smooth_timer_sync() {
    let Some(t) = SMOOTH_TIMER.get() else { return };
    if PROGRESS_RUNNING.get() && SHEET_OPEN.get() && power::screen_is_on() {
        t.resume();
    } else {
        t.pause();
    }
}
