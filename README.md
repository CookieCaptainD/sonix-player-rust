# sonix-player-rust

Rust port of [sonix-player](https://github.com/Jepl4r/sonix-player), the music
player for the HiBy R1. Work in progress: what is ported, what stays C and why
is in [docs/PORTING.md](docs/PORTING.md).

## Building the player for the R1

On a Linux machine (Debian/Ubuntu, or WSL), one script does everything:

```sh
tools/build-all.sh
```

It installs or checks what is missing, asking before it installs anything
(`--yes` to skip the questions, `--check` to only report), and then builds:

1. system packages (apt on Debian/Ubuntu; elsewhere it lists what is missing)
2. Rust nightly with `rust-src` via rustup (the R1 target is tier 3)
3. the C repository, used for `lv_conf.h`, the third-party C code and the toolchain script;
   `../sonix-player` beside this repository if present, otherwise cloned. The GitHub repository is
   private: cloning needs access (SSH key or credential helper), or point `SONIX_C_URL` /
   `SONIX_C_REPO` at a checkout
4. the Rockbox cross toolchain (GCC 9, glibc 2.27) with `rockboxdev.sh`
5. FreeType, ogg/opus/opusfile, wavpack and LVGL (`tools/build-deps.sh`)
6. `sonix_player` (`tools/build-r1.sh`: cargo, strip, glibc 2.22 ABI check)

The result is `dist/sonix_player` (stripped) and `dist/sonix_player_debug`.

The first run downloads about 400 MB and takes a long time, most of it the
toolchain. Each step is skipped when its result is there, so later runs only
build the player. Everything goes to `~/.cache/sonix-player-rust` unless
`SONIX_WORK` (or one of the variables in `tools/build-all.sh --help`) says
otherwise.

`--test` also builds the host libraries and runs the unit tests.

## Development

```sh
cargo test --workspace     # pure Rust parts, also on Windows
tools/test-linux.sh        # all tests on Linux, C parts included
```
