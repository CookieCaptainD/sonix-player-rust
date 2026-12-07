# sonix-player-rust

Rust port of [sonix-player](https://github.com/Jepl4r/sonix-player), the music
player for the HiBy R1. Work in progress: what is ported, what stays C and why
is in [docs/PORTING.md](docs/PORTING.md).

The repository is self-contained: the C code the player keeps (SQLite, stb,
the decoders, Gearboy, `lv_conf.h`) is vendored in `third_party/sonix-c`, the
toolchain script in `third_party/rockboxdev`, the fonts and language files in
`assets/`. Where each piece comes from: [third_party/README.md](third_party/README.md).
Everything else is downloaded by the build scripts.

## Building the player for the R1

On a Linux machine (Debian/Ubuntu, or WSL), one script does everything:

```sh
tools/build-all.sh
```

It installs or checks what is missing, asking before it installs anything
(`--yes` to skip the questions, `--check` to only report), and then builds:

1. system packages (apt on Debian/Ubuntu; elsewhere it lists what is missing)
2. Rust nightly with `rust-src` via rustup (the R1 target is tier 3)
3. the Rockbox cross toolchain (GCC 9, glibc 2.27) with `third_party/rockboxdev/rockboxdev.sh`
4. FreeType, ogg/opus/opusfile, wavpack and LVGL (`tools/build-deps.sh`)
5. `sonix_player` (`tools/build-r1.sh`: cargo, strip, glibc 2.22 ABI check)

The result is `dist/sonix_player` (stripped) and `dist/sonix_player_debug`,
plus the language files in `dist/usr/resource/sonix/language/`, laid out as on
the device. Install them together with the binary: texts of new features exist
only in this repository's `assets/language/`. A text a language file lacks is
shown in English (built into the binary), never as its bare tag.

The first run downloads about 400 MB and takes a long time, most of it the
toolchain. Each step is skipped when its result is there, so later runs only
build the player. Everything goes to `~/.cache/sonix-player-rust` unless
`SONIX_WORK` (or one of the variables in `tools/build-all.sh --help`) says
otherwise.

`--test` also builds the host libraries and runs the unit tests.

With a toolchain and libraries already in place, the steps by hand:

```sh
ROCKBOX_TOOLCHAIN=/opt/rockbox-toolchain tools/build-deps.sh r1   # default toolchain: ./rockbox-toolchain
ROCKBOX_TOOLCHAIN=/opt/rockbox-toolchain tools/build-r1.sh
```

Streaming keys: put the seal key (32 bytes of hex) into `streaming-keys.key`
at the repository root (ignored by git) or point `SONIX_STREAMKEYS_KEY` at it;
without it the player reads only a plain `streaming-keys.ini`.

## Development

```sh
cargo test --workspace     # pure Rust parts, also on Windows
tools/build-deps.sh host   # once: the C libraries for the Linux host ($SONIX_DEPS, default deps/)
tools/test-linux.sh        # all tests on Linux, C parts included
```

Running the player on a Linux host (headless, memory display; SIGINT ends it),
from the repository root so that `assets/fonts` is found:

```sh
cargo build -p sonix-player
SONIX_CONFIG=/tmp/sonix.ini SONIX_SD_ROOT=$HOME/Music SONIX_LANG_DIR=assets/language \
    target/debug/sonix_player
```

`SONIX_LOG=<file>` writes the log to a file.
