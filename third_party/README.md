# third_party

C code and tools the Rust port keeps, copied out of the original C player
([sonix-player](https://github.com/Jepl4r/sonix-player), commit `430338a`,
2026-11-16) so that this repository builds without it. Nothing here is
modified; to take over an upstream change, copy the file again.

## sonix-c/

Laid out as in the C tree (`sonix-c/` is the C player's `sonix-player/`
directory), because the sources include each other by those paths
(`"src/system/image/stb_image_decl.h"`). `crates/sonix-ffi/build.rs` uses
`sonix-c/` as the include root. Only what the FFI crate compiles is here.

| path | what | licence |
|---|---|---|
| `lv_conf.h` | LVGL 9.6 configuration of the player | GPL-3.0 (the player's, `LICENSE`) |
| `src/system/core/glibc_compat.h` | `.symver` pins for glibc 2.22, force-included on the R1 | GPL-3.0 (the player's) |
| `src/system/db/sqlite3_amalgamation.h`, `sqlite3_impl.c` | SQLite 3.53.4 amalgamation + the player's compile options | public domain (SQLite), the player's |
| `src/system/image/stb_image.h`, `stb_image_write.h` | stb_image v2.30, stb_image_write v1.16 | public domain / MIT (header) |
| `src/system/image/stb_image_decl.h`, `stb_image_impl.c`, `jpeg_planes.h` | the player's stb_image options and JPEG plane decoder | the player's |
| `src/system/image/miniz/` | miniz's tinfl (inflate only) | MIT (header) |
| `src/system/image/tjpgd/` | TJpgDec R0.03 by ChaN | BSD-style (header) |
| `src/system/decode/dr_flac.h`, `dr_mp3.h` | dr_libs by David Reid (dr_flac v0.13.4) | public domain / MIT-0 (header) |
| `src/system/decode/stb_vorbis.c`, `stb_vorbis_decl.h` | stb_vorbis + the player's declarations | public domain / MIT (header) |
| `src/system/decode/alac/` | ALAC decoder by David Hammerton, 0.2.0 | MIT (header of `alac.c`) |
| `src/system/decode/ape/` | Monkey's Audio frame decoder, from FFmpeg's apedec.c | LGPL-2.1-or-later (header) |
| `src/gb/` | Gearboy core (commit `542f60b7`) + the player's `gbcore.cpp` facade and miniz stand-in; see `src/gb/README.md` | GPL-3.0-or-later (`core/LICENSE`), LGPL-2.1 (`core/audio`) |
| `LICENSE` | the C player's licence (GPL-3.0) | |

## rockboxdev/

`rockboxdev.sh` and its patches: builds the Rockbox cross toolchain for the R1
(GCC 9, binutils, glibc 2.27, alsa, glib, dbus). `tools/build-all.sh` runs it
from a copy; by hand:

```sh
cp -r third_party/rockboxdev /tmp/rbdev && cd /tmp/rbdev
bash ./rockboxdev.sh --prefix=/opt/rockbox-toolchain
```

## Elsewhere in the repository

* `assets/fonts/` - the UI fonts (host run and GUI tests; on the device they
  live in `/usr/resource/sonix/fonts`), from the C player's `assets/fonts`.
* `assets/language/` - the language files, from the firmware packer
  (`sonix-packer/assets/R1/usr/resource/sonix/language`).
* Generated from C sources and committed (the generators in `tools/` are only
  needed to take over upstream changes): `crates/sonix-gui/assets/icons.bin` +
  `src/shell/icons_gen.rs` (icons.c), `crates/sonix-system/src/input/jpdict_data.rs`
  (jpdict_data.c), `crates/sonix-system/assets/wifitransfer.html` (webpage.h).
* Downloaded at build time by `tools/build-deps.sh`, not vendored: LVGL 9.6.0,
  FreeType, libogg, libopus, opusfile, wavpack.
