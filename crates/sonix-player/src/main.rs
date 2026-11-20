//! Entry point. Today only the ported system modules are wired up; the GUI
//! (LVGL behind FFI) and the device drivers follow stage by stage, see
//! docs/PORTING.md.

#[cfg(unix)]
use sonix_gui as _; // the interface, wired up from here once it is ported
use sonix_system::core::config;
use sonix_system::input::keymap::{Button, KEYMAP};

#[cfg(all(feature = "host", feature = "target"))]
compile_error!("features `host` and `target` are exclusive; use --no-default-features for the target");

/// Settings live on the UBIFS partition, the one writable place that is always
/// present (main.c). SONIX_CONFIG points elsewhere for the host and tests; the
/// host build without it has no config file, as in C.
fn config_path() -> String {
    match std::env::var("SONIX_CONFIG") {
        Ok(p) => p,
        Err(_) if cfg!(feature = "target") => "/usr/data/device_config.ini".into(),
        Err(_) => String::new(),
    }
}

fn main() {
    // Run by thttpd as the transfer page's listing CGI: answer and leave.
    let argv0 = std::env::args().next().unwrap_or_default();
    if sonix_system::net::webcgi::should_run(&argv0) {
        std::process::exit(sonix_system::net::webcgi::main());
    }
    {
        let mut cfg = config::main();
        cfg.init(config_path());
        KEYMAP.init(&cfg);
    }
    for b in Button::ALL {
        println!("{:<16} -> {}", b.key(), KEYMAP.get(b).key());
    }
    // The C parts are linked in (sonix-ffi, unix only); a first sign of life on
    // the device.
    #[cfg(unix)]
    print_c_versions();

    #[cfg(feature = "sdl")]
    host_sdl::run();
}

/// Pulls every external C library into the link, so that check-abi sees their
/// glibc references, and shows on the device that they load.
#[cfg(unix)]
fn print_c_versions() {
    use sonix_ffi::{freetype, gb, lvgl, opus, sqlite, wavpack};
    use std::ffi::CStr;
    unsafe {
        let s = |p| CStr::from_ptr(p).to_string_lossy().into_owned();
        let mut ft = std::ptr::null_mut();
        let (mut a, mut b, mut c) = (0, 0, 0);
        if freetype::FT_Init_FreeType(&mut ft) == 0 {
            freetype::FT_Library_Version(ft, &mut a, &mut b, &mut c);
            freetype::FT_Done_FreeType(ft);
        }
        let mut err = 0;
        let f = opus::op_open_memory(b"OggS".as_ptr(), 4, &mut err);
        if !f.is_null() {
            opus::op_free(f);
        }
        println!(
            "sqlite {} | freetype {a}.{b}.{c} | {} | wavpack {}",
            s(sqlite::sqlite3_libversion()),
            s(opus::opus_get_version_string()),
            s(wavpack::WavpackGetLibraryVersionString())
        );
        let v = lvgl::sonix_lvgl_version();
        lvgl::lv_init();
        let screen = !lvgl::lv_display_create(480, 720).is_null();
        lvgl::lv_deinit();
        let core = gb::gb_core_create();
        let gb_ok = !core.is_null();
        if gb_ok {
            gb::gb_core_destroy(core);
        }
        println!(
            "lvgl {}.{}.{} (display {}) | gearboy {} (core {})",
            v / 10000,
            v / 100 % 100,
            v % 100,
            if screen { "ok" } else { "failed" },
            s(gb::gb_core_build()),
            if gb_ok { "ok" } else { "failed" }
        );
    }
}

#[cfg(feature = "sdl")]
mod host_sdl {
    /// Empty window and event loop: the frame LVGL's SDL driver will draw into.
    pub fn run() {
        let sdl = sdl2::init().expect("SDL init");
        let video = sdl.video().expect("SDL video");
        let _window = video.window("sonix_player (Rust)", 480, 720).position_centered().build().expect("window");
        let mut events = sdl.event_pump().expect("event pump");
        loop {
            for e in events.wait_iter() {
                if let sdl2::event::Event::Quit { .. } = e {
                    return;
                }
            }
        }
    }
}
