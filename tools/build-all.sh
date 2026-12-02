#!/bin/bash
# Builds sonix_player for the HiBy R1 from nothing on a Linux machine:
#
#   1. system packages (Debian/Ubuntu: apt; elsewhere: checked and listed)
#   2. Rust nightly with rust-src (rustup)
#   3. the Rockbox cross toolchain (GCC 9, glibc 2.27, alsa, glib, dbus) with
#      third_party/rockboxdev/rockboxdev.sh
#   4. FreeType, the audio libraries and LVGL (tools/build-deps.sh)
#   5. the player (tools/build-r1.sh: cargo, strip, check-abi)
#
# The C code the player keeps (SQLite, stb, decoders, Gearboy, lv_conf.h) is
# vendored in third_party/sonix-c; nothing outside this repository is needed
# except the downloads above.
#
# Every step is skipped when its result is already there, so the script can be
# run again after a failure or after an update and only does what is missing.
# The first run downloads about 400 MB and takes a while (the toolchain alone
# 30-90 minutes); later runs only build the player.
#
# Usage: tools/build-all.sh [options]
#   -y, --yes        install missing packages / rustup without asking
#   --check          only report what is missing, change nothing
#   --test           also build the host libraries and run the tests
#   -h, --help
#
# Environment (all optional):
#   SONIX_WORK          working directory for everything below
#                       (default ~/.cache/sonix-player-rust)
#   ROCKBOX_TOOLCHAIN   toolchain prefix (default $SONIX_WORK/rockbox-toolchain)
#   SONIX_DEPS          libraries (default $SONIX_WORK/deps)
#   CARGO_TARGET_DIR    cargo output (default $SONIX_WORK/target)
#   RUST_NIGHTLY        rustup toolchain (default nightly)
#   SONIX_DIST          where the binaries end up (default dist/ in this repository)
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
yes=0 check=0 test=0
for a in "$@"; do
    case "$a" in
    -y|--yes) yes=1 ;;
    --check) check=1 ;;
    --test) test=1 ;;
    -h|--help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option $a (see --help)" >&2; exit 2 ;;
    esac
done

work="${SONIX_WORK:-$HOME/.cache/sonix-player-rust}"
nightly="${RUST_NIGHTLY:-nightly}"
export ROCKBOX_TOOLCHAIN="${ROCKBOX_TOOLCHAIN:-$work/rockbox-toolchain}"
export SONIX_DEPS="${SONIX_DEPS:-$work/deps}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}"
export RUST_NIGHTLY="$nightly"
dist="${SONIX_DIST:-$here/dist}"
cross="$ROCKBOX_TOOLCHAIN/bin/mipsel-rockbox-linux-gnu"
sysroot="$ROCKBOX_TOOLCHAIN/mipsel-rockbox-linux-gnu/sysroot"

step() { printf '\n== %s\n' "$*"; }
missing=()

# ask <question>: yes with --yes, no with --check or without a terminal.
ask() {
    [ "$check" = 1 ] && return 1
    [ "$yes" = 1 ] && return 0
    [ -t 0 ] || { echo "$1 -> no terminal to ask on, rerun with --yes" >&2; return 1; }
    read -r -p "$1 [y/N] " r
    [ "$r" = y ] || [ "$r" = Y ]
}

# --------------------------------------------------------------------------
step "1/5 system packages"
# What rockboxdev.sh (binutils, GCC, glibc, glib), the configure scripts in
# build-deps.sh, cc and cargo need.
tools=(gcc g++ make patch tar gzip bzip2 xz wget curl git bison flex makeinfo
       autoconf automake libtool pkg-config m4 perl python3 gawk file)
apt_pkgs=(build-essential patch tar gzip bzip2 xz-utils wget curl git ca-certificates bison flex texinfo
          autoconf automake libtool libtool-bin gettext pkg-config m4 perl python3 gawk file
          libgmp-dev libmpfr-dev libmpc-dev libasound2-dev libclang-dev)
if command -v dpkg-query >/dev/null; then
    need=()
    for p in "${apt_pkgs[@]}"; do
        dpkg-query -W -f='${Status}' "$p" 2>/dev/null | grep -q "ok installed" || need+=("$p")
    done
    if [ ${#need[@]} -gt 0 ]; then
        echo "missing: ${need[*]}"
        sudo=""; [ "$(id -u)" = 0 ] || sudo=sudo
        if ask "install them with apt-get?"; then
            $sudo apt-get update && $sudo apt-get install -y "${need[@]}"
        else
            missing+=("packages: ${need[*]}")
        fi
    else
        echo "all present"
    fi
else
    # Not Debian-like: check the tools, the GMP/MPFR/MPC headers cannot be checked
    # this way (GCC's configure will say so).
    need=()
    for t in "${tools[@]}"; do command -v "$t" >/dev/null || need+=("$t"); done
    if [ ${#need[@]} -gt 0 ]; then
        missing+=("tools: ${need[*]} (plus the GMP, MPFR and MPC development files)")
        echo "missing: ${need[*]} -- install them with your distribution's package manager"
    else
        echo "tools present (GMP/MPFR/MPC headers are checked by GCC's configure)"
    fi
fi

# --------------------------------------------------------------------------
step "2/5 Rust ($nightly + rust-src)"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! command -v rustup >/dev/null; then
    if ask "rustup is missing; install it from https://sh.rustup.rs (into ~/.cargo)?"; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
        . "$HOME/.cargo/env"
    else
        missing+=("rustup (https://rustup.rs)")
    fi
fi
if command -v rustup >/dev/null; then
    if rustup run "$nightly" rustc --version >/dev/null 2>&1 \
        && rustup component list --toolchain "$nightly" --installed 2>/dev/null | grep -q '^rust-src'; then
        echo "$(rustup run "$nightly" rustc --version)"
    elif [ "$check" = 0 ]; then
        rustup toolchain install "$nightly" --profile minimal --component rust-src
    else
        missing+=("rustup toolchain $nightly with rust-src")
    fi
fi

# --------------------------------------------------------------------------
step "3/5 Rockbox toolchain -> $ROCKBOX_TOOLCHAIN"
# Done when the compiler and the last library rockboxdev.sh installs (dbus) are
# there.
if [ -x "$cross-gcc" ] && [ -x "$cross-g++" ] && ls "$sysroot"/usr/lib/libdbus-1.so* >/dev/null 2>&1; then
    echo "present: $("$cross-gcc" -dumpversion)"
elif [ "$check" = 1 ]; then
    missing+=("Rockbox toolchain at $ROCKBOX_TOOLCHAIN")
else
    # rockboxdev.sh is run from a copy: a Windows checkout carries it with CRLF
    # line ends, and it works in its current directory ($TMP=./tmp).
    rb="$work/rockboxdev"
    rm -rf "$rb/rockboxdev.sh" "$rb/toolchain-patches"
    mkdir -p "$rb"
    cp -r "$here/third_party/rockboxdev/." "$rb/"
    find "$rb" -maxdepth 1 -name '*.sh' -exec sed -i 's/\r$//' {} +
    # glib's configure finds libffi through pkg-config; it has to look in the
    # sysroot, not on the build machine.
    (cd "$rb" && PKG_CONFIG_LIBDIR="$sysroot/usr/lib/pkgconfig" PKG_CONFIG_SYSROOT_DIR="$sysroot" \
        MAKEFLAGS="-j$(nproc)" bash ./rockboxdev.sh --prefix="$ROCKBOX_TOOLCHAIN" \
        --dlwhere="$work/rbdev-dl" --builddir="$work/rbdev-build")
    [ -x "$cross-gcc" ] || { echo "toolchain build failed, logs in $work/rbdev-build" >&2; exit 1; }
fi

# --------------------------------------------------------------------------
step "4/5 libraries -> $SONIX_DEPS"
if [ "$check" = 1 ]; then
    [ -f "$SONIX_DEPS/r1/lib/libwavpack.a" ] && [ -f "$SONIX_DEPS/lvgl/lvgl.h" ] \
        && echo "present" || missing+=("libraries in $SONIX_DEPS (tools/build-deps.sh r1)")
else
    bash "$here/tools/build-deps.sh" r1
    [ "$test" = 0 ] || bash "$here/tools/build-deps.sh" host
fi

if [ "$check" = 1 ]; then
    step "result"
    if [ ${#missing[@]} -eq 0 ]; then
        echo "everything in place; run without --check to build"
    else
        printf 'missing: %s\n' "${missing[@]}"
        exit 1
    fi
    exit 0
fi
if [ ${#missing[@]} -gt 0 ]; then
    printf '\nmissing: %s\n' "${missing[@]}" >&2
    exit 1
fi

# --------------------------------------------------------------------------
if [ "$test" = 1 ]; then
    step "tests (host)"
    bash "$here/tools/test-linux.sh"
fi

step "5/5 sonix_player"
bash "$here/tools/build-r1.sh"
mkdir -p "$dist"
out="$CARGO_TARGET_DIR/mipsel-unknown-linux-gnu/release/dist"
cp -f "$out/sonix_player" "$out/sonix_player_debug" "$dist/"
echo
echo "done: $dist/sonix_player (stripped), $dist/sonix_player_debug"
