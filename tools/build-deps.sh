#!/bin/bash
# Builds the static libraries the C Makefile builds from release tarballs:
# FreeType, libogg, libopus, opusfile, wavpack -- same versions, same configure
# options. crates/sonix-ffi links them from $SONIX_DEPS/<r1|host>.
#
#   tools/build-deps.sh r1     with the Rockbox toolchain (ROCKBOX_TOOLCHAIN)
#   tools/build-deps.sh host   with the system gcc, for the Linux host build
#                              and tests (same options, so opus is fixed-point
#                              there too; no -dev packages needed)
#
#   SONIX_DEPS   where tarballs, sources and prefixes go (default: deps/ in this
#                repository; under WSL better on the Linux filesystem)
#
# Each library is built once; delete its prefix's lib/<name>.a to rebuild it.
set -euo pipefail
kind="${1:?usage: build-deps.sh r1|host}"
here="$(cd "$(dirname "$0")/.." && pwd)"
deps="${SONIX_DEPS:-$here/deps}"
prefix="$deps/$kind"
dl="$deps/dl"
src="$deps/src-$kind"
mkdir -p "$dl" "$src" "$prefix"
jobs="$(nproc 2>/dev/null || echo 2)"

case "$kind" in
r1)
    tc="${ROCKBOX_TOOLCHAIN:-$here/../sonix-player/sonix-player/rockbox-toolchain}"
    t="$tc/bin/mipsel-rockbox-linux-gnu"
    export PATH="$tc/bin:$PATH" # configure looks for ar/ranlib by triplet name
    # As LIB_CFLAGS in the Makefile; static into the same executable.
    # -mplt is ignored here anyway: Rust links PIE/PIC (docs/PORTING.md).
    tools=(--host=mipsel-rockbox-linux-gnu CC="$t-gcc" AR="$t-ar" RANLIB="$t-ranlib"
           CFLAGS="-O2 -march=mips32r2 -mno-madd4 -ffunction-sections -fdata-sections -fPIC")
    ;;
host)
    tools=(CC=gcc CFLAGS="-O2 -fPIC")
    ;;
*) echo "unknown target $kind" >&2; exit 1 ;;
esac
common=(--prefix="$prefix" --disable-shared --enable-static)

# fetch <tarball> <url> <mirror>
fetch() {
    [ -f "$dl/$1" ] || wget -nv -O "$dl/$1.part" "$2" || wget -nv -O "$dl/$1.part" "$3"
    [ -f "$dl/$1.part" ] && mv "$dl/$1.part" "$dl/$1"
    rm -rf "$src/${1%.tar.*}"
    tar xf "$dl/$1" -C "$src"
}

# build <lib.a> <tarball> <url> <mirror> <configure args...>
build() {
    local lib="$1" tarball="$2" url="$3" mirror="$4"
    shift 4
    if [ -f "$prefix/lib/$lib" ]; then
        echo "$lib: present"
        return
    fi
    echo "== $lib ($kind)"
    fetch "$tarball" "$url" "$mirror"
    local dir="$src/${tarball%.tar.*}"
    (cd "$dir" && ./configure "${common[@]}" "$@" "${tools[@]}" >"$dir/configure.out" \
        && make -j"$jobs" >"$dir/make.out" && make install >"$dir/install.out") \
        || { echo "$lib failed, see $dir/*.out" >&2; exit 1; }
}

xiph=https://downloads.xiph.org/releases
osu=https://ftp.osuosl.org/pub/xiph/releases

# The device's fonts are plain OTF/TTF: zlib, bzip2, png, harfbuzz, brotli off.
build libfreetype.a freetype-2.13.3.tar.xz \
    https://download.savannah.gnu.org/releases/freetype/freetype-2.13.3.tar.xz \
    https://downloads.sourceforge.net/project/freetype/freetype2/2.13.3/freetype-2.13.3.tar.xz \
    --with-zlib=no --with-bzip2=no --with-png=no --with-harfbuzz=no --with-brotli=no

build libogg.a libogg-1.3.5.tar.gz $xiph/ogg/libogg-1.3.5.tar.gz $osu/ogg/libogg-1.3.5.tar.gz

# Fixed point: integer decoder, bit-exact across platforms.
build libopus.a opus-1.4.tar.gz $xiph/opus/opus-1.4.tar.gz $osu/opus/opus-1.4.tar.gz \
    --enable-fixed-point --disable-doc --disable-extra-programs

# DEPS_* by hand: no pkg-config here knows the prefix. No http (OpenSSL).
build libopusfile.a opusfile-0.12.tar.gz $xiph/opus/opusfile-0.12.tar.gz $osu/opus/opusfile-0.12.tar.gz \
    --disable-http --disable-examples --disable-doc \
    DEPS_CFLAGS="-I$prefix/include -I$prefix/include/opus" DEPS_LIBS="-L$prefix/lib -lopus -logg"

# Legacy (<= 4.0) files, DSD kept inside WavPack, no x86/ARM assembly.
build libwavpack.a wavpack-5.6.0.tar.bz2 https://www.wavpack.com/wavpack-5.6.0.tar.bz2 \
    https://github.com/dbry/WavPack/releases/download/5.6.0/wavpack-5.6.0.tar.bz2 \
    --disable-apps --disable-man --disable-asm --enable-dsd --enable-legacy --without-libiconv-prefix

# LVGL, as the Makefile's self-bootstrap: the v9.6.0 tag, shallow. Shared by
# both kinds; sonix-ffi compiles it with the C repo's lv_conf.h.
lvgl_ver=9.6.0
if [ ! -f "$deps/lvgl/lvgl.h" ]; then
    echo "== lvgl $lvgl_ver"
    git -c advice.detachedHead=false clone -q --depth 1 -b "v$lvgl_ver" https://github.com/lvgl/lvgl.git "$deps/lvgl"
fi
have="$(git -C "$deps/lvgl" describe --tags 2>/dev/null || true)"
[ "$have" = "v$lvgl_ver" ] || { echo "$deps/lvgl holds '$have', not v$lvgl_ver: remove it and rerun" >&2; exit 1; }

echo "deps ($kind) in $prefix"
