//! Compiles the third-party C code the player keeps, straight out of the C
//! repository (`SONIX_C_ROOT`, default `../sonix-player/sonix-player` beside
//! this repository), with the options the C Makefile uses.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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
fn base(root: &Path) -> cc::Build {
    let mut b = cc::Build::new();
    b.include(root).define("_FILE_OFFSET_BITS", "64").warnings(false);
    if arch() == "mips" {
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
        .file("csrc/alac_glue.c")
        .file(src.join("system/decode/ape/apecore.c"))
        .opt_level(3)
        .compile("sonix_decoders");

    let kind = if arch() == "mips" { "r1" } else { "host" };
    let deps = deps_prefix(kind);
    println!("cargo:rerun-if-env-changed=SONIX_DEPS");
    if !deps.join("lib/libwavpack.a").exists() {
        panic!("{}: libraries missing, run tools/build-deps.sh {kind} (SONIX_DEPS)", deps.display());
    }

    lvgl(&root, &deps);
    gearboy(&root);
    // The charge screen's text, before FreeType itself in the link order.
    base(&root).include(deps.join("include/freetype2")).file("csrc/ft_glue.c").compile("sonix_ft");

    // FreeType and the audio libraries, built by tools/build-deps.sh with the
    // Makefile's versions and options. After LVGL, which calls FreeType, and in
    // dependency order: opusfile -> opus -> ogg.
    println!("cargo:rustc-link-search=native={}", deps.join("lib").display());
    for lib in ["freetype", "opusfile", "opus", "ogg", "wavpack"] {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    // For the decoder ports' C shims: <opusfile.h> (which includes
    // <opus_multistream.h> unprefixed), <wavpack/wavpack.h>.
    println!("cargo:include={}", deps.join("include").display());

    // SQLite needs pthread and dl (dlopen is compiled out, but the unix VFS
    // still names it), the decoders libm.
    for lib in ["pthread", "dl", "m"] {
        println!("cargo:rustc-link-lib={lib}");
    }
}

fn arch() -> String {
    env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default()
}

/// Every `.c` below `dir`, sorted so that the archive is reproducible.
fn c_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            c_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "c") {
            out.push(p);
        }
    }
}

/// LVGL 9.6.0 (`$SONIX_DEPS/lvgl`, cloned by tools/build-deps.sh), every `.c`
/// under src/ as in the Makefile, with the C repo's lv_conf.h. The software
/// renderer and the colour mixing at -O3, the rest at the profile's level.
///
/// HOST_BUILD is not set: lv_conf.h would then want SDL2's headers. The host
/// gets the device's drivers (fbdev, evdev), which build on any Linux; the SDL
/// simulator comes with the `sdl` feature of the GUI port.
fn lvgl(root: &Path, deps: &Path) {
    let lvgl = deps.parent().unwrap().join("lvgl");
    if !lvgl.join("lvgl.h").exists() {
        panic!("{}: LVGL missing, run tools/build-deps.sh", lvgl.display());
    }
    println!("cargo:rerun-if-changed={}", root.join("lv_conf.h").display());
    println!("cargo:rerun-if-changed={}", lvgl.join("src").display());

    let mut files = Vec::new();
    c_files(&lvgl.join("src"), &mut files);
    let is_hot = |p: &Path| {
        let rel = p.strip_prefix(&lvgl).unwrap().to_string_lossy().replace('\\', "/");
        rel.starts_with("src/draw/sw/") || rel.starts_with("src/misc/lv_color")
    };
    let setup = |b: &mut cc::Build| {
        b.include(&lvgl)
            .include(lvgl.join("src"))
            .include(deps.join("include/freetype2"))
            .define("LV_CONF_INCLUDE_SIMPLE", "1");
    };

    let mut hot = base(root);
    setup(&mut hot);
    hot.files(files.iter().filter(|p| is_hot(p))).opt_level(3).compile("sonix_lvgl_hot");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let statics = out.join("lvgl_static_fns");
    bindings(root, &lvgl, deps, &statics);

    let mut rest = base(root);
    setup(&mut rest);
    rest.files(files.iter().filter(|p| !is_hot(p)))
        .file("csrc/lvgl_glue.c")
        // LVGL's static inline functions (the style shorthands, lv_color_make
        // and the rest), given a symbol by bindgen's wrappers.
        .file(statics.with_extension("c"))
        .include("csrc")
        .compile("sonix_lvgl");
}

/// `$OUT_DIR/lvgl.rs` from csrc/lvgl_bind.h: every `lv_*` function, type and
/// variable and every `LV_*` constant, laid out for the target being built.
fn bindings(root: &Path, lvgl: &Path, deps: &Path, statics: &Path) {
    println!("cargo:rerun-if-changed=csrc/lvgl_bind.h");
    let mut args = vec![
        format!("-I{}", root.display()),
        format!("-I{}", lvgl.display()),
        format!("-I{}", lvgl.join("src").display()),
        format!("-I{}", deps.join("include/freetype2").display()),
        "-DLV_CONF_INCLUDE_SIMPLE=1".into(),
        "-D_FILE_OFFSET_BITS=64".into(),
    ];
    if arch() == "mips" {
        // The toolchain's glibc headers; clang brings its own stddef.h & co.
        let cc = base(root).get_compiler();
        let out = Command::new(cc.path()).arg("-print-sysroot").output().expect("cross gcc");
        args.push(format!("--sysroot={}", String::from_utf8(out.stdout).unwrap().trim()));
    }
    let b = bindgen::Builder::default()
        .header(PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("csrc/lvgl_bind.h").to_str().unwrap())
        .clang_args(&args)
        .allowlist_function("lv_.*|sonix_lvgl_version")
        .allowlist_type("lv_.*|sonix_lv_const")
        .allowlist_var("LV_.*|lv_.*|font_ui_.*")
        .wrap_static_fns(true)
        .wrap_static_fns_path(statics)
        .default_enum_style(bindgen::EnumVariation::Consts)
        .prepend_enum_name(false)
        .derive_default(true)
        .derive_partialeq(true)
        .layout_tests(false)
        .generate_comments(false)
        .generate()
        .expect("bindgen on csrc/lvgl_bind.h");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    b.write_to_file(out.join("lvgl.rs")).unwrap();
}

/// The Game Boy core (Gearboy, C++, untouched upstream code) and its C facade
/// gbcore.cpp, with the Makefile's GB_CFLAGS, at -O3. On the R1 libstdc++ is
/// linked statically: the device's is the GCC 5 ABI (GLIBCXX_3.4.21), the
/// toolchain's GCC 9.
fn gearboy(root: &Path) {
    let gb = root.join("src/gb");
    println!("cargo:rerun-if-changed={}", gb.display());

    let mut cpp = base(root);
    cpp.cpp(true)
        .cpp_link_stdlib(None)
        .include(gb.join("core"))
        .include(gb.join("miniz"))
        .define("GEARBOY_DISABLE_DISASSEMBLER", None)
        .flag("-fno-exceptions")
        .flag("-fno-rtti")
        .flag("-Wno-attributes")
        .opt_level(3)
        .file(gb.join("gbcore.cpp"));
    for dir in ["core", "core/audio"] {
        let mut v: Vec<_> = fs::read_dir(gb.join(dir)).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        cpp.files(v.into_iter().filter(|p| p.extension().is_some_and(|e| e == "cpp")));
    }
    cpp.compile("sonix_gearboy");

    // Gearboy's miniz stand-in: the CRC and a zip reader that finds nothing.
    base(root).include(gb.join("miniz")).file(gb.join("miniz/miniz.c")).opt_level(3).compile("sonix_gb_miniz");

    if arch() == "mips" {
        let cxx = cpp.get_compiler();
        let out = Command::new(cxx.path()).arg("-print-file-name=libstdc++.a").output().expect("g++");
        let a = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
        println!("cargo:rustc-link-search=native={}", a.parent().unwrap().display());
        println!("cargo:rustc-link-lib=static:-bundle=stdc++");
    } else {
        println!("cargo:rustc-link-lib=stdc++");
    }
}