//! Entry point (main.c). On Linux -- the host and the R1 -- the whole player:
//! see `run`. Elsewhere (the Windows development build) the GUI and the C
//! parts are not built, and the binary only shows the configuration it reads.

#[cfg(unix)]
mod guard;
#[cfg(unix)]
mod run;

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
    // Before anything at all: thttpd runs this same binary as the transfer
    // page's directory listing, a small program that prints JSON and exits.
    let argv0 = std::env::args().next().unwrap_or_default();
    if sonix_system::net::webcgi::should_run(&argv0) {
        std::process::exit(sonix_system::net::webcgi::main());
    }

    #[cfg(unix)]
    std::process::exit(run::main(config_path()));

    #[cfg(not(unix))]
    {
        use sonix_system::core::config;
        use sonix_system::input::keymap::{Button, KEYMAP};
        let mut cfg = config::main();
        cfg.init(config_path());
        KEYMAP.init(&cfg);
        for b in Button::ALL {
            println!("{:<16} -> {}", b.key(), KEYMAP.get(b).key());
        }
    }
}
