//! The places where the C system code called into the GUI directly
//! (system.c, usb.c, screenshot.c, btplayer.c, gbinput.c, factoryreset.c,
//! firmware.c), wired as the Rust system modules' hooks. Called by main
//! before the system services start, after the system crates' own
//! register_hooks.

use super::{display, gui};
use crate::library::browser;
use crate::lv::{self, sys::*, Anim, Obj, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover;
use crate::settings::screensaver;
use sonix_system::audio::eq;
use sonix_system::bluetooth::{btlog, btplayer};
use sonix_system::device::system::{self, Key};
use sonix_system::device::{adb, factoryreset, firmware, power, screenshot, usb};
use sonix_system::library::{audiobookdb, library};
use sonix_system::playback::device_state;
use sonix_system::remote::dlna;
use sonix_system::streaming::{podcastcache, qobuzcache, tidalcache};

// ---------------------------------------------------------------------------
// The screenshot's white flash (screenshot.c): straight to full white, then a
// fade out -- a flash that ramps up is not a flash. On the system layer, after
// the copy, or it would be in the picture.
// ---------------------------------------------------------------------------

const FLASH_FADE_MS: u32 = 240;

unsafe extern "C" fn flash_opa(var: *mut std::ffi::c_void, v: i32) {
    lv_obj_set_style_bg_opa(var.cast(), v as lv_opa_t, 0);
}

unsafe extern "C" fn flash_done(a: *mut lv_anim_t) {
    lv_obj_delete((*a).var.cast());
}

fn flash_show() {
    let flash = Obj::new_obj(lv::layer_sys());
    flash.size(lv::pct(100), lv::pct(100));
    flash.pos(0, 0);
    flash.style_bg_color(lv::WHITE, 0);
    flash.style_bg_opa(OPA_COVER, 0);
    flash.bare();
    flash.clickable(false);
    Anim::new(flash, flash_opa)
        .values(OPA_COVER as i32, OPA_TRANSP as i32)
        .duration(FLASH_FADE_MS)
        .path(lv_anim_path_ease_out)
        .completed(flash_done)
        .start();
}

// ---------------------------------------------------------------------------
// The card, as usb.c, factoryreset.c and firmware.c release and take it back
// ---------------------------------------------------------------------------

/// Before the export to a computer: where the track was first (the stop that
/// follows would otherwise read as "the track ended"), then everything with
/// a file open on the card.
fn usb_card_release() {
    device_state::note_storage_gone();
    library::close();
    audiobookdb::close();
    btlog::card_release();
}

/// The card back from the computer: the databases and the btlog, and the
/// library told to look for what the computer changed.
fn usb_card_returned(mnt: &str) {
    library::open(&format!("{mnt}/.local/library.db"));
    audiobookdb::open(&format!("{mnt}/.local/audiobooks.db"));
    btlog::card_attach(mnt);
    library::scan::card_returned(mnt);
}

fn usb_popup(what: &str) {
    let what = what.to_owned();
    gui::post(move || {
        gui::popup_show(&what);
        // The computer may have changed what is on the card.
        if what == "usb_storage_available_again" {
            browser::refresh();
        }
    });
}

/// Streamed tracks and covers survive no power cycle; they go before the card
/// is unreachable.
fn clear_stream_caches() {
    qobuzcache::clear_on_exit();
    tidalcache::clear_on_exit();
    podcastcache::clear_on_exit();
    dlna::clear_on_exit();
}

fn factoryreset_release_card() {
    library::close();
    audiobookdb::close();
    btlog::card_release();
    clear_stream_caches();
}

fn firmware_before_update() {
    // Dark rather than frozen: what follows holds this thread for seconds.
    power::screen_off();
    clear_stream_caches();
    // The recovery kernel reads the update off the card: it finds it clean.
    system::storage_release_for_shutdown();
}

/// What else keeps a path on the card, beyond what storage re-derives itself.
fn card_attach(root: &str) {
    screensaver::set_card_root(Some(root));
    cover::set_cache_dir(Some(root));
    eq::apo::presets_set_dir(root);
}

fn volume_step(delta: i32) {
    let current = device_state::volume_percent();
    let target = (current + delta).clamp(0, 100);
    let out = sonix_system::audio::alsa_controls::volume_profile_output();
    let ceiling = sonix_system::audio::alsa_controls::volume_limit_configured_ceiling(out);
    if delta > 0
        && sonix_system::audio::alsa_controls::volume_limit_enabled()
        && ceiling < 100
        && target > ceiling
        && !sonix_system::audio::alsa_controls::volume_limit_override_active(out)
    {
        // Explicit confirmation required before allowing the volume above the
        // configured safety limit.
        gui::request_volume_above_limit(target);
        return;
    }
    device_state::change_volume_percent(delta);
    gui::notify_volume(device_state::volume_percent());
}

fn btplayer_now_playing() -> btplayer::NowPlaying {
    let s = device_state::get();
    btplayer::NowPlaying {
        title: s.metadata.title,
        artist: s.metadata.artist,
        album_artist: s.metadata.album_artist,
        album: s.metadata.album,
        current_file: s.current_file,
        live: s.live,
        total_secs: s.progress_total_secs,
    }
}

fn btplayer_key(k: btplayer::Key) {
    gui::notify_key(match k {
        btplayer::Key::Next => Key::Next,
        btplayer::Key::Prev => Key::Prev,
        btplayer::Key::PlayPause => Key::PlayPause,
    });
}

/// Registers every hook the GUI answers for system code. Safe before the GUI
/// is built: what reaches the UI thread goes through `gui::post`, whose queue
/// is drained once gui::init has made the drain timer.
pub fn register() {
    system::set_hooks(system::Hooks {
        card_detach: None,
        card_attach: Some(card_attach),
        card_files_recheck: Some(cover::cache_reopen_if_replaced),
        cover_cache_to_tmp: Some(|| cover::set_cache_dir(None)),
        notify: Some(gui::notify_popup),
        key: Some(gui::notify_key),
        volume_step: Some(volume_step),
        power_menu: Some(gui::notify_power_menu),
        touch_device: Some(display::touch_device),
    });
    usb::set_hooks(usb::Hooks {
        card_release: Some(usb_card_release),
        card_returned: Some(usb_card_returned),
        popup: Some(usb_popup),
        screen_on: Some(power::screen_is_on),
    });
    let mut a = adb::hooks();
    // Switching ADB off can leave the card unmounted.
    a.storage_recheck = Some(system::recheck_card);
    adb::set_hooks(a);
    factoryreset::set_hooks(factoryreset::Hooks { release_card: Some(factoryreset_release_card) });
    firmware::set_hooks(firmware::Hooks { before_update: Some(firmware_before_update) });
    screenshot::set_hooks(screenshot::Hooks {
        gui_post: Some(|f| {
            gui::post(f);
        }),
        capture: Some(display::capture_frame),
        flash: Some(flash_show),
        notify: Some(gui::notify_popup),
    });
    let mut b = btplayer::hooks();
    b.now_playing = Some(btplayer_now_playing);
    b.key = Some(btplayer_key);
    btplayer::set_hooks(b);
    sonix_system::gearboy::gbinput::set_hooks(sonix_system::gearboy::gbinput::Hooks {
        touch_device: Some(display::touch_device),
        touch_enable: Some(display::touch_enable),
        rotated: Some(display::rotated),
    });
}
