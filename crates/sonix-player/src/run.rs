//! main.c's main(): the startup in its order, the main loop, and the deferred
//! restore of the last track.

use crate::guard;
use sonix_ffi::lvgl as lv;
use sonix_gui::nowplaying::{cover, player};
use sonix_gui::settings::{powersettings, settings};
use sonix_gui::shell::{display, gui, gui::GuiConfig, powerui, syshooks};
use sonix_system::audio::{alsa_controls as alsa, eq, headset, player as audio, usbaudio, waveform};
use sonix_system::bluetooth::{bluetooth, btlog, btplayer};
use sonix_system::core::{config, lang, logging};
use sonix_system::device::system::{self, battery, storage};
use sonix_system::device::{adb, chargescreen, clock, led, power, sysinfo, usb};
use sonix_system::gearboy::gbdb;
use sonix_system::input::keymap::KEYMAP;
use sonix_system::lastfm;
use sonix_system::library::library::{self, collate, state, Index};
use sonix_system::library::{audiobookdb, playlists};
use sonix_system::net::{tls, wifi};
use sonix_system::playback::{playlist, sleeptimer};
use sonix_system::remote::{dlna, sonixlink};
use sonix_system::streaming::{podcastcache, podcaststate, podcastsubs, qobuz, qobuzcache, radio, streamkeys, tidal, tidalcache};
use sonix_system::{log_err, log_info};
use std::sync::atomic::Ordering::Relaxed;

/// The host build is any build without the `target` feature (HOST_BUILD).
const HOST: bool = !cfg!(feature = "target");

/// The longest the main loop sleeps between passes of the timers. Not a
/// nicety: with every timer paused (standby) lv_timer_handler returns
/// LV_NO_TIMER_READY, and uncapped the player would go deaf and blind. A
/// quarter of a second is the standby budget: four wakeups a second.
const MAIN_LOOP_MAX_SLEEP_MS: u32 = 250;
/// With the panel dark the power tick runs every second, and everything that
/// must be quick is posted (the doorbell ends the poll at once).
const MAIN_LOOP_MAX_SLEEP_DARK_MS: u32 = power::TICK_DARK_MS;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn cfg_int(section: &str, key: &str, fallback: i64) -> i64 {
    config::main().get_int(section, key, fallback)
}

/// "Remember track", deferred: the cover decode and audio open it starts must
/// not run while the first frame is put together. True when a track was put
/// back.
fn restore_saved_track() -> bool {
    let Some((track, pos)) = state::playback_state_load() else { return false };
    if std::fs::File::open(&track).is_err() {
        return false;
    }
    // A queue that was a library list comes back as the query it was, re-run
    // against what the library holds now, so a rescan since is reflected.
    let query = state::queue_load_query();
    if let Some((spec, spec_pos)) = &query {
        let value = (!spec.value.is_empty()).then_some(spec.value.as_str());
        if let Some(ix) = Index::open_matching(spec.kind, spec.filter, value, spec.order, spec.desc, &spec.query).map(|(ix, _)| ix).filter(|ix| ix.count() > 0) {
            // What was added to that queue by hand, each at the slot it sat at.
            let extra = state::queue_load_extra();
            player::restore_index(ix, (*spec_pos).max(0) as usize, &extra, &track, pos);
            return true;
        }
    }
    // The rows form only without a query: with one, the table holds the few
    // tracks added by hand, and restoring those alone is a two-track queue.
    if query.is_none() {
        let (queue, index, custom) = state::queue_load();
        if !queue.is_empty() {
            player::restore_list(&queue, index.max(0) as usize, custom, &track, pos);
            return true;
        }
    }
    player::restore_track(&track, pos);
    true
}

/// The folder that stands in for the card on the host: SONIX_SD_ROOT, else
/// the documents folder named by XDG, else ~/Documents or ~/Documenti.
fn host_card_root() -> String {
    if let Some(f) = env("SONIX_SD_ROOT") {
        return f;
    }
    let home = env("HOME").unwrap_or_else(|| ".".into());
    if let Ok(text) = std::fs::read_to_string(format!("{home}/.config/user-dirs.dirs")) {
        for line in text.lines() {
            let Some(v) = line.strip_prefix("XDG_DOCUMENTS_DIR").and_then(|r| r.split_once('=')).map(|(_, v)| v.trim()) else {
                continue;
            };
            let v = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(v);
            let out = match v.strip_prefix("$HOME") {
                Some(rest) => format!("{home}{rest}"),
                None => v.to_owned(),
            };
            if !out.is_empty() {
                return out;
            }
            break;
        }
    }
    let docs = format!("{home}/Documents");
    if std::path::Path::new(&docs).exists() {
        return docs;
    }
    let it = format!("{home}/Documenti");
    if std::path::Path::new(&it).exists() {
        return it;
    }
    docs
}

unsafe extern "C" fn tick_get() -> u32 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    (ts.tv_sec as u32).wrapping_mul(1000).wrapping_add((ts.tv_nsec / 1_000_000) as u32)
}

/// The system crates' own cross-module hooks, then the GUI's: before any
/// service starts a thread that could call one.
fn register_hooks() {
    sonix_system::device::register_hooks();
    sonix_system::net::register_hooks();
    power::register_hooks();
    bluetooth::register_hooks();
    sonix_system::remote::register_hooks();
    syshooks::register();
}

/// The remembered levels replace the default, every output's: which output
/// is in force at boot depends on what is plugged in, and loading one level
/// would start another output at the wrong level. The sockets fall back to the
/// 3.5 mm level, USB-C to whatever the jack was left at.
fn restore_volume() {
    let (wired, balanced, usb_level, bt) = {
        let c = config::main();
        let wired = c.get_int("player", "volume", alsa::volume_percent() as i64) as i32;
        (
            wired,
            c.get_int("player", "volume_balanced", wired as i64) as i32,
            c.get_int("player", "volume_usb", wired as i64) as i32,
            c.get_int("wireless", "bt_volume", wired as i64) as i32,
        )
    };
    alsa::volume_profile_init(wired, bt);
    alsa::volume_profile_set_level(alsa::VolumeOutput::Balanced, balanced);
    alsa::volume_profile_set_level(alsa::VolumeOutput::Usb, usb_level);
    // Which one the player is on right now: the routing watcher would settle
    // it within a second, but that second of wrong loudness is the one that
    // matters in a pair of headphones.
    let mut level = wired;
    if bluetooth::audio_active() {
        level = bt;
        alsa::volume_profile_set_output(alsa::VolumeOutput::Bluetooth);
    } else if usbaudio::active() {
        level = usb_level;
        alsa::volume_profile_set_output(alsa::VolumeOutput::Usb);
    } else if alsa::headphone_jack_state() == alsa::JACK_BALANCED {
        level = balanced;
        alsa::volume_profile_set_output(alsa::VolumeOutput::Balanced);
    }
    alsa::set_volume_percent(level);
}

pub fn main(config_path: String) -> i32 {
    // On this device dying means rebooting (see guard).
    guard::install_signal_guards();
    guard::tune_allocator();
    guard::install_sigint();

    logging::init();
    log_info!("Starting sonix_player...");

    // After logging_init: these say what they did. Nothing between here and
    // there maps executable pages.
    if !HOST {
        guard::set_oom_priority("-500");
        guard::lock_code_pages();
        // Before the first real-time thread starts.
        guard::limit_realtime_share();
        // Every time: with oom_score_adj at -500 the kernel kills something
        // else, and the player's log is then the only trace.
        guard::report_memory("startup");
    }

    // Settings live on the UBIFS partition: the rootfs is read-only and the
    // card may be missing.
    let first_start = !HOST && !std::path::Path::new(&config_path).exists();
    config::main().init(&config_path);

    // A start by the cable is the charging screen alone, until the power key
    // is held: before anything opens the display, the keys or the audio.
    chargescreen::run_if_wanted();
    chargescreen::mark(chargescreen::MARK_STARTED);

    if !HOST {
        // Before the card is mounted and before either radio starts.
        sonix_system::device::factoryreset::clear_stock_data(first_start);
    }

    // The reader's own file, beside the settings; unset on the host keeps the
    // reading positions in memory for the session.
    let ebook_file = env("SONIX_EBOOK_CONFIG").or_else(|| (!HOST).then(|| "/usr/data/ebook_config.ini".into()));
    if let Some(f) = &ebook_file {
        config::ebook().init(f);
    }
    // A player updated in place has its reading positions in the main file:
    // moved once, both files written, or every book would reset.
    {
        let mut main = config::main();
        let mut ebook = config::ebook();
        if main.move_section(&mut ebook, "ebook") > 0 {
            ebook.save();
            main.save();
        }
    }

    // The interface's own text, before any of it is built.
    let lang_dir = env("SONIX_LANG_DIR").map(std::path::PathBuf::from);
    lang::init(lang_dir.as_deref());
    // Repeat/shuffle as left, so the repeat button is born with the right icon.
    playlist::set_mode(playlist::Mode::from_i32(cfg_int("player", "playback_mode", 0) as i32));
    // The equalizer, before any playback can start.
    eq::init();
    // Gapless: the engine reads it at the end of every track.
    audio::set_gapless(cfg_int("audio", "gapless", 0) != 0);
    clock::init();
    adb::apply_saved_state();
    // The headset cable's buttons: the module starts disabled and only
    // remembers what was last written, so it is written on every boot.
    headset::init();
    // What the side keys do, read once; the key threads consult it per press.
    KEYMAP.init(&config::main());

    // Which player this is: the panel size on the host, the update file's
    // name and the serial number on the device.
    sysinfo::load();

    // The services' keys before the GUI: the Qobuz page is drawn one way or
    // the other depending on them.
    streamkeys::init();
    qobuz::init();
    tidal::init();
    lastfm::init();
    // The media sync's switch and its scheduler thread.
    sonix_system::sync::init();

    unsafe {
        lv::lv_init();
        // lv_init seeds with a literal, and lv_rand picks the track a shuffle
        // starts on: after lv_init, never before.
        lv::lv_rand_set_seed((libc::time(std::ptr::null_mut()) as u32) ^ (libc::getpid() as u32));
    }

    // The fonts before any widget: without default.otf there is no drawing so
    // much as an error message.
    if !sonix_gui::fonts::init() {
        if HOST {
            log_err!("fonts: no default.otf in usr/resource/sonix/fonts or assets/fonts --\n       start the player from the folder that holds them");
            return 1;
        }
        guard::park("fonts: /usr/resource/sonix/fonts/default.otf is missing or unreadable");
    }
    unsafe { lv::lv_tick_set_cb(Some(tick_get)) };

    // The display. The device's framebuffer; on the host a memory display at
    // the panel's size (TEMPORARY: no SDL simulator window yet -- the `sdl`
    // feature needs SDL2 and CMake, neither of which the build machine has).
    let disp = if HOST {
        let (w, h) = display::panel_size(0, 0);
        log_info!("Initializing Host Build (memory display)...");
        match display::init_memory(w, h) {
            Some(d) => d,
            None => return 1, // on a PC, exiting is the right thing to do
        }
    } else {
        log_info!("Initializing Target Build (Linux Framebuffer and EVDEV touch)...");
        match display::init_target() {
            Some(d) => d,
            None => guard::park("no framebuffer: cannot start the UI"),
        }
    };
    let music_path = if HOST { host_card_root() } else { String::new() };
    if HOST {
        log_err!("card: {music_path}");
    }

    register_hooks();

    // Nothing in HiBy OS mounts the card on its own: the stock player sends
    // the requests, so the player takes over that job -- never on a PC.
    // Both None: the block devices and the stock mount points are probed.
    system::start_services(system::Config {
        storage: storage::Config { device: None, mount_point: None, manage_mount: !HOST },
        // On the host any two files fake a battery for the status bar:
        //   echo 80 > /tmp/cap; echo Charging > /tmp/stat
        //   SONIX_BATTERY_CAPACITY=/tmp/cap SONIX_BATTERY_STATUS=/tmp/stat
        // On the device the supplies are found by type under
        // /sys/class/power_supply.
        battery: battery::Config {
            capacity_file: if HOST { env("SONIX_BATTERY_CAPACITY") } else { None },
            status_file: if HOST { env("SONIX_BATTERY_STATUS") } else { None },
        },
    });

    let sd_root = storage::sd_root().unwrap_or_default();
    if !HOST {
        logging::attach_sd(Some(&sd_root));
        btlog::card_attach(&sd_root);
        // Now that the log is on the card: what the kernel said about the
        // previous run, the only place a SIGKILL leaves a trace.
        logging::report_previous_run();
    }

    // The panel: the model, not the framebuffer.
    let (panel_w, panel_h) = if HOST {
        display::panel_size(0, 0)
    } else {
        let (fb_w, fb_h) = unsafe { (lv::lv_display_get_horizontal_resolution(disp), lv::lv_display_get_vertical_resolution(disp)) };
        let (w, h) = display::panel_size(fb_w, fb_h);
        if fb_w != w || fb_h != h {
            log_info!("panel: the framebuffer reports {fb_w}x{fb_h}, the model says {w}x{h} -- laying out at the model's");
        }
        (w, h)
    };
    log_info!(
        "panel: laying the interface out at {panel_w}x{panel_h} ({})",
        sysinfo::model().map_or("no model this build knows, so the default", |m| m.name)
    );

    let gui_cfg = GuiConfig {
        screen_width: panel_w,
        screen_height: panel_h,
        top_bar_height: 44,
        padding: 15,
        // Resolved by the mount code rather than hardcoded: the same
        // directory is reached through different symlinks per firmware.
        sd_root_path: if HOST { music_path.clone() } else { sd_root.clone() },
    };
    let root = gui_cfg.sd_root_path.clone();

    // Thumbnails on the card, next to the music: each cover decoded once.
    cover::set_cache_dir(Some(&root));
    // The shapes of tracks; the worker sleeps until a page asks.
    waveform::set_cache_dir(&root);
    waveform::start();
    // User playlists in <card>/Playlist; "play by folder" walks this card.
    playlists::init(&root);
    playlist::set_card_root(&root);
    // MSEB, EQ and PEQ presets on the card.
    eq::mseb::presets_set_dir(&root);
    eq::presets_set_dir(&root);
    eq::apo::presets_set_dir(&root);

    // The music index, beside the thumbnails, in the stock player's schema.
    if !root.is_empty() {
        // A read-only card keeps its databases in /tmp: rescanned every boot,
        // but without one the scan button would do nothing at all.
        let mut db_root = root.as_str();
        if !storage::sd_writable() {
            db_root = "/tmp";
            let _ = std::fs::create_dir_all("/tmp/.local");
            log_err!("main: the card is read-only, so the databases live in /tmp for this session");
        }
        // Before the index opens: the collation it registers reads it.
        collate::set_skip_articles(cfg_int("player", "skip_articles", 1) != 0);
        let db = format!("{db_root}/.local/library.db");
        library::open(&db);
        // The same file the app downloads, and the thumbnails made for the
        // player's own lists.
        sonixlink::set_db_path(&db);
        sonixlink::set_thumbs_path(&format!("{db_root}/.local/thumbnails"));
        audiobookdb::open(&format!("{db_root}/.local/audiobooks.db"));
        // The radio's starred stations and the last few played.
        radio::store_open(db_root);
    }

    // TLS warmed up here: the first call parses a ~200 KB bundle, felt if it
    // happened while a list is drawn, and says which bundle it found.
    tls::set_card_root(Some(&root));
    // Downloaded stream tracks go on the real card -- the root the cleaners
    // use too -- which on the host is not the stand-in folder.
    let card_root = if sd_root.is_empty() { root.clone() } else { sd_root.clone() };
    qobuzcache::set_root(&card_root);
    tidalcache::set_root(&card_root);
    podcastcache::set_root(&card_root);
    podcastsubs::set_root(&card_root);
    podcaststate::set_root(&card_root);
    dlna::set_root(&card_root);
    // Games are the user's own files and live where the music lives.
    gbdb::set_root(&root);
    // Rows into the stream caches go once at boot: a cache file may be gone.
    library::forget_under(&qobuzcache::dir());
    library::forget_under(&tidalcache::dir());
    if !tls::available() {
        log_err!("tls: unavailable; https radio stations cannot be opened");
    }

    // The radios before the interface: the Wireless pages are built from
    // their switches. Each starts a worker and returns at once.
    wifi::init();
    // Before the radio, so a failed bring-up is in the Bluetooth log.
    btlog::init();
    bluetooth::init();
    sonixlink::init();
    // The sleep timers as left: the pages read their wheels while built.
    sleeptimer::init();
    sleeptimer::auto_init();

    gui::init(&gui_cfg);

    // "Rotate screen", after gui_init so there are screens to redraw.
    if cfg_int("screen", "rotate_180", 0) != 0 {
        display::set_rotated(true);
    }

    // The USB-C port before the volume restore: a DAC plugged in at boot gets
    // the level, not a CS43198 nobody listens to.
    usbaudio::init();
    usbaudio::poll();

    if cfg_int("player", "remember_volume", 0) != 0 {
        restore_volume();
    }

    // "Remember track" once the first frames are on screen -- except with
    // "Show Now Playing at startup", where the first frame is that page: the
    // track goes back now and the sheet opens without the slide.
    if cfg_int("player", "remember_track", 0) != 0 {
        if config::main().get_bool("music", "nowplaying_at_boot", false) {
            if restore_saved_track() {
                player::sheet_open(false);
            }
        } else {
            let t = sonix_gui::lv::Timer::new(600, |t| {
                t.delete();
                restore_saved_track();
            });
            let _ = t;
        }
    }

    // TEMPORARY: the host's screenshot trigger (/tmp/sonix/shot) and keyboard
    // buttons belong to the SDL simulator, which is not wired yet.

    // The media player bluez shows the headphones: after gui_init, since its
    // commands are sent onto the UI thread.
    btplayer::init();
    // Aqua from power-on, like the stock firmware.
    led::init();
    if !HOST {
        // Hand the card to a PC when one is attached.
        usb::start(&storage::sd_device().unwrap_or_default(), &sd_root);
    }

    // Backlight, screen-off and suspend. Every device path None on the host,
    // so nothing touches the developer's own machine.
    let mut power_cfg = power::Config {
        brightness_path: (!HOST).then(|| "/sys/class/backlight/backlight_pwm0/brightness".into()),
        max_brightness_path: (!HOST).then(|| "/sys/class/backlight/backlight_pwm0/max_brightness".into()),
        // fb0's blank node powers backlight, panel and touch together, like
        // Rockbox's HiBy port, and is reliably reversible.
        blank_path: (!HOST).then(|| "/sys/class/graphics/fb0/blank".into()),
        power_state_path: (!HOST).then(|| "/sys/power/state".into()),
        brightness: -1, // adopt the panel's current level
        // Off unless asked for: blanking powers the touch controller down
        // too, so only the power key wakes it.
        screen_off_enabled: false,
        screen_off_timeout_ms: 60000,
    };
    power_cfg.screen_off_timeout_ms = (cfg_int("power", "screen_off_seconds", 0).max(0) as u32).saturating_mul(1000);
    power_cfg.screen_off_enabled = power_cfg.screen_off_timeout_ms > 0;
    power_cfg.brightness = cfg_int("screen", "brightness", -1);
    // The touch controller's gesture switch must be told on every boot.
    power::set_double_tap_wake(cfg_int("screen", "double_tap_wake", 0) != 0);
    power::init(power_cfg);
    powerui::init();

    // Charge limit, automatic shutdown and standby as left; the screen
    // timeout is the Screen page's.
    powersettings::apply();
    settings::apply_screen_off();

    if !HOST && cfg_int("power", "bluetooth_off", 1) != 0 && cfg_int("wireless", "bluetooth", 0) == 0 {
        // A stock init script powers the radio up at every boot; with the
        // switch off that is current spent on nothing. Off a thread: it waits
        // for three daemons to go.
        let _ = std::thread::Builder::new().name("bt off".into()).spawn(power::bluetooth_off);
    }

    guard::watchdog_start();

    // The main loop: due timers, then a sleep until the next one is due --
    // a poll() on the bridge's doorbell, so a thread that posts wakes it at
    // once. Without a doorbell (fd -1) poll() is a plain timed sleep.
    log_info!("Entering main event loop...");
    while guard::RUNNING.load(Relaxed) {
        guard::UI_HEARTBEAT.fetch_add(1, Relaxed);
        let cap = if power::screen_is_on() { MAIN_LOOP_MAX_SLEEP_MS } else { MAIN_LOOP_MAX_SLEEP_DARK_MS };
        let next = unsafe { lv::lv_timer_handler() }.min(cap); // also catches LV_NO_TIMER_READY
        powerui::keep_animations_paused();
        display::pace_touch();
        let mut wake = libc::pollfd { fd: gui::post_wake_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut wake, 1, next as libc::c_int) } > 0 {
            // Something was posted: drain now, not when the timer comes round.
            gui::post_service();
        }
    }
    log_info!("main loop left");
    // The log is written by its own thread: out before the process goes.
    logging::flush();
    0
}
