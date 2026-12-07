#!/bin/bash
# Release build for the HiBy R1, then the ABI check. Run under Linux/WSL from
# anywhere; needs `rustup toolchain install nightly --component rust-src` and the
# Rockbox toolchain (third_party/rockboxdev/rockboxdev.sh).
#
#   ROCKBOX_TOOLCHAIN   toolchain prefix (default: rockbox-toolchain/ in this
#                       repository; e.g. /opt/rockbox-toolchain in WSL)
#   CARGO_TARGET_DIR    worth putting on a Linux filesystem under WSL (speed)
#   RUST_NIGHTLY        rustup toolchain name (default nightly, e.g. nightly-2026-11-01)
#
# tools/build-all.sh does all of it, prerequisites included.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
tc="${ROCKBOX_TOOLCHAIN:-$here/rockbox-toolchain}"
cross="$tc/bin/mipsel-rockbox-linux-gnu"
export CARGO_TARGET_MIPSEL_UNKNOWN_LINUX_GNU_LINKER="$cross-gcc"
# The C parts (crates/sonix-ffi, cc crate) with the same compiler; their CPU
# flags come from its build.rs.
export CC_mipsel_unknown_linux_gnu="$cross-gcc"
export CXX_mipsel_unknown_linux_gnu="$cross-g++"
export AR_mipsel_unknown_linux_gnu="$cross-ar"

cd "$here"
cargo "+${RUST_NIGHTLY:-nightly}" r1
built="${CARGO_TARGET_DIR:-$here/target}/mipsel-unknown-linux-gnu/release/sonix_player"
dist="$(dirname "$built")/dist"
mkdir -p "$dist"

# Same split as the Makefile: sonix_player stripped, sonix_player_debug with
# symbols. Cargo's own output is never touched, so a rebuild with nothing to
# do still yields an unstripped debug copy.
cp -f "$built" "$dist/sonix_player_debug"
"$cross-strip" -o "$dist/sonix_player" "$built"
bash <(tr -d '\r' < "$here/tools/check-abi.sh") "$dist/sonix_player_debug" "$cross-readelf"

# The language files belong with the binary: a new feature's texts are only in
# this repository's copies. Laid out as on the device, so the tree under
# dist/usr copies straight onto / (or into the firmware package).
lang="$dist/usr/resource/sonix/language"
rm -rf "$lang"
mkdir -p "$lang"
cp -f "$here"/assets/language/*.ini "$lang/"
echo "language files: $(ls "$lang" | wc -l) in $lang"

echo "needs: $("$cross-readelf" -d "$dist/sonix_player" | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' | tr '\n' ' ')"
"$cross-readelf" -h "$dist/sonix_player" | grep -E 'Flags|Machine'
ls -l "$dist/sonix_player" "$dist/sonix_player_debug"
