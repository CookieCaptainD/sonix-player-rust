//! Compiles the third-party C code the player keeps, straight out of the C
//! repository (`SONIX_C_ROOT`, default `../sonix-player/sonix-player` beside
//! this repository), with the options the C Makefile uses.

use std::env;
use std::path::PathBuf;

fn c_root() -> PathBuf {
    if let Some(dir) = env::var_os("SONIX_C_ROOT") {
        return PathBuf::from(dir);
    }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    manifest.join("../../../sonix-player/sonix-player")
}

/// `$SONIX_DEPS/<kind>`, default `deps/<kind>` in this repository (as
/// tools/build-deps.sh).
fn deps_prefix(kind: &str) -> PathBuf {
    let base = match env::var_os("SONIX_DEPS") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../deps"),
    };
    base.join(kind)
}

/// Options every unit gets: the include root the C sources expect ("src/..."),
/// 64-bit file offsets on the 32-bit target, and on the R1 the CPU flags and the
/// glibc 2.22 `.symver` header (`glibc_compat.h` is guarded by `__mips__`).
fn base(root: &PathBuf) -> cc::Build {
    let mut b = cc::Build::new();
    b.include(root).define("_FILE_OFFSET_BITS", "64").warnings(false);
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch == "mips" {
        let compat = root.join("src/system/core/glibc_compat.h");
        b.flag("-march=mips32r2")
            .flag("-mno-madd4")
            .flag("-ffunction-sections")
            .flag("-fdata-sections")
            .flag("-include")
            .flag(compat.to_str().unwrap());
    }
    b
}

fn main() {
    // The C player builds for Linux only (host and R1); under Windows the crate
    // is declarations without a library, and nothing may call them.
    if env::var("CARGO_CFG_TARGET_FAMILY").as_deref() != Ok("unix") {
        return;
    }
    let root = c_root();
    let src = root.join("src");
    if !src.join("system/db/sqlite3_impl.c").exists() {
        panic!("C sources not found under {} (set SONIX_C_ROOT)", root.display());
    }
    println!("cargo:rerun-if-env-changed=SONIX_C_ROOT");
    println!("cargo:rerun-if-changed=csrc");
    for dir in ["system/db", "system/image", "system/decode"] {
        println!("cargo:rerun-if-changed={}", src.join(dir).display());
    }

    // SQLite at -O2, the level it is normally built at (sqlite3_impl.c sets the
    // compile-time options).
    base(&root)
        .file(src.join("system/db/sqlite3_impl.c"))
        .opt_level(2)
        .compile("sonix_sqlite");

    // Image libraries: everyday code, the profile's level.
    base(&root)
        .file(src.join("system/image/stb_image_impl.c"))
        .file("csrc/image.c")
        .compile("sonix_image");

    // Decoders: a hot path, -O3 as in the C build.
    base(&root)
        .file("csrc/drlibs.c")
        .file(src.join("system/decode/stb_vorbis.c"))
        .file(src.join("system/decode/alac/alac.c"))
        .file(src.join("system/decode/ape/apecore.c"))
        .opt_level(3)
        .compile("sonix_decoders");

    // FreeType and the audio libraries, built by tools/build-deps.sh with the
    // Makefile's versions and options. Order matters for static linking:
    // opusfile -> opus -> ogg.
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let kind = if arch == "mips" { "r1" } else { "host" };
    let deps = deps_prefix(kind);
    println!("cargo:rerun-if-env-changed=SONIX_DEPS");
    if !deps.join("lib/libwavpack.a").exists() {
        panic!("{}: libraries missing, run tools/build-deps.sh {kind} (SONIX_DEPS)", deps.display());
    }
    println!("cargo:rustc-link-search=native={}", deps.join("lib").display());
    for lib in ["freetype", "opusfile", "opus", "ogg", "wavpack"] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    // For the C shims and the LVGL build later: <ft2build.h>, <opusfile.h>
    // (which includes <opus_multistream.h> unprefixed), <wavpack/wavpack.h>.
    println!("cargo:include={}", deps.join("include").display());

    // SQLite needs pthread and dl (dlopen is compiled out, but the unix VFS
    // still names it), the decoders libm.
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" {
        for lib in ["pthread", "dl", "m"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
