//! Smoke tests: every library links and answers.

use super::*;
use core::ffi::CStr;
use core::ptr;

#[test]
fn sqlite_runs_a_query() {
    unsafe {
        let v = CStr::from_ptr(sqlite::sqlite3_libversion()).to_str().unwrap();
        assert!(v.starts_with("3."), "{v}");

        let mut db = ptr::null_mut();
        assert_eq!(sqlite::sqlite3_open(c":memory:".as_ptr(), &mut db), sqlite::SQLITE_OK);
        let rc = sqlite::sqlite3_exec(
            db,
            c"CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (20), (22);".as_ptr(),
            None,
            ptr::null_mut(),
            ptr::null_mut(),
        );
        assert_eq!(rc, sqlite::SQLITE_OK);

        let mut st = ptr::null_mut();
        let rc = sqlite::sqlite3_prepare_v2(db, c"SELECT sum(a) FROM t".as_ptr(), -1, &mut st, ptr::null_mut());
        assert_eq!(rc, sqlite::SQLITE_OK);
        assert_eq!(sqlite::sqlite3_step(st), sqlite::SQLITE_ROW);
        assert_eq!(sqlite::sqlite3_column_int(st, 0), 42);
        assert_eq!(sqlite::sqlite3_step(st), sqlite::SQLITE_DONE);
        sqlite::sqlite3_finalize(st);
        assert_eq!(sqlite::sqlite3_close(db), sqlite::SQLITE_OK);
    }
}

unsafe extern "C" fn collect(ctx: *mut c_void, data: *mut c_void, size: c_int) {
    let out = &mut *(ctx as *mut Vec<u8>);
    out.extend_from_slice(core::slice::from_raw_parts(data as *const u8, size as usize));
}

#[test]
fn png_round_trip() {
    let pixels: [u8; 12] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 8, 7];
    let mut png = Vec::new();
    unsafe {
        let ok = stb::stbi_write_png_to_func(collect, &mut png as *mut _ as *mut c_void, 2, 2, 3, pixels.as_ptr().cast(), 6);
        assert_eq!(ok, 1);
        assert_eq!(&png[1..4], b"PNG");

        let (mut w, mut h, mut n) = (0, 0, 0);
        let p = stb::stbi_load_from_memory(png.as_ptr(), png.len() as c_int, &mut w, &mut h, &mut n, 3);
        assert!(!p.is_null());
        assert_eq!((w, h, n), (2, 2, 3));
        assert_eq!(core::slice::from_raw_parts(p, 12), &pixels);
        stb::stbi_image_free(p.cast());
    }
}

#[test]
fn jpeg_round_trip_through_planes() {
    let pixels = [128u8; 16 * 16 * 3];
    let mut jpg = Vec::new();
    unsafe {
        let ok = stb::stbi_write_jpg_to_func(collect, &mut jpg as *mut _ as *mut c_void, 16, 16, 3, pixels.as_ptr().cast(), 90);
        assert_eq!(ok, 1);
        let (mut w, mut h, mut peak) = (0, 0, 0usize);
        let p = stb::jpeg_planes_decode(jpg.as_ptr(), jpg.len(), 8, 0, &mut w, &mut h, &mut peak);
        assert!(!p.is_null());
        assert_eq!((w, h), (8, 8));
        assert!(peak > 0);
        let px = core::slice::from_raw_parts(p, 8 * 8 * 3);
        assert!(px.iter().all(|&b| (124..=132).contains(&b)), "{px:?}");
        stb::stbi_image_free(p.cast()); // plain malloc, stbi_image_free is free()
    }
}

#[test]
fn tinfl_inflates_a_stored_block() {
    // Raw deflate, one final stored block holding "hello".
    let src = [0x01, 0x05, 0x00, 0xfa, 0xff, b'h', b'e', b'l', b'l', b'o'];
    let mut out = [0u8; 16];
    let n = unsafe {
        tinfl::tinfl_decompress_mem_to_mem(out.as_mut_ptr().cast(), out.len(), src.as_ptr().cast(), src.len(), 0)
    };
    assert_eq!(&out[..n], b"hello");
}

#[test]
fn external_libraries_link() {
    unsafe {
        let mut ft = ptr::null_mut();
        assert_eq!(freetype::FT_Init_FreeType(&mut ft), 0);
        let (mut a, mut b, mut c) = (0, 0, 0);
        freetype::FT_Library_Version(ft, &mut a, &mut b, &mut c);
        assert_eq!((a, b, c), (2, 13, 3));
        freetype::FT_Done_FreeType(ft);

        let v = CStr::from_ptr(opus::opus_get_version_string()).to_str().unwrap();
        assert!(v.contains("1.4") && v.contains("fixed"), "{v}");
        let junk = [0u8; 64];
        let mut err = 0;
        assert!(opus::op_open_memory(junk.as_ptr(), junk.len(), &mut err).is_null());
        assert!(err < 0);

        let v = CStr::from_ptr(wavpack::WavpackGetLibraryVersionString()).to_str().unwrap();
        assert_eq!(v, "5.6.0");
    }
}

#[test]
fn lvgl_builds_a_screen() {
    unsafe {
        assert_eq!(lvgl::sonix_lvgl_version(), 90600);
        lvgl::lv_init();
        assert!(lvgl::lv_is_initialized());
        assert!(!lvgl::lv_display_create(480, 720).is_null());
        let scr = lvgl::lv_screen_active();
        let obj = lvgl::lv_obj_create(scr);
        assert_eq!(lvgl::lv_obj_get_child_count(scr), 1);
        lvgl::lv_obj_delete(obj);
        assert_eq!(lvgl::lv_obj_get_child_count(scr), 0);
        lvgl::lv_deinit();
    }
}

#[test]
fn gearboy_core_starts() {
    unsafe {
        let core = gb::gb_core_create();
        assert!(!core.is_null());
        assert!(!CStr::from_ptr(gb::gb_core_build()).to_bytes().is_empty());
        assert!(!gb::gb_core_load_file(core, c"/nonexistent.gb".as_ptr(), false));
        gb::gb_core_destroy(core);
    }
}

#[test]
fn alsa_links() {
    // No sound card is needed for the library itself to answer.
    assert!(!alsa::strerror(-2).is_empty());
    let mut ctl = ptr::null_mut();
    let rc = unsafe { alsa::snd_ctl_open(&mut ctl, c"hw:99".as_ptr(), 0) };
    assert!(rc < 0); // no such card
}

#[test]
fn decoders_link() {
    unsafe {
        let a = alac::create_alac(16, 2);
        assert!(!a.is_null());
        alac::free_alac(a);

        let c = ape::ape_core_new(3990, 2000, 0, 16, 2);
        assert!(!c.is_null());
        ape::ape_core_free(c);

        let junk = [0u8; 64];
        assert!(dr::drflac_open_memory(junk.as_ptr().cast(), junk.len(), ptr::null()).is_null());
    }
}
