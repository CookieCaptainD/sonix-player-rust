//! Raw bindings to the third-party C code the player keeps.
//!
//! Only what the ported modules call is declared, by hand (no bindgen: it
//! would need libclang on every build machine). The safe wrappers live in the
//! ported modules themselves (`library/db`, `image`, `decode`).
//!
//! The C code is compiled for unix targets only (Linux host, R1). Under
//! Windows these are declarations without a library behind them.

#![allow(non_camel_case_types)]

use core::ffi::{c_char, c_int, c_void};

/// SQLite, built with the options of `sqlite3_impl.c`.
pub mod sqlite {
    use super::*;

    #[repr(C)]
    pub struct sqlite3 {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct sqlite3_stmt {
        _p: [u8; 0],
    }

    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;

    extern "C" {
        pub fn sqlite3_libversion() -> *const c_char;
        pub fn sqlite3_open(path: *const c_char, db: *mut *mut sqlite3) -> c_int;
        pub fn sqlite3_close(db: *mut sqlite3) -> c_int;
        pub fn sqlite3_exec(
            db: *mut sqlite3,
            sql: *const c_char,
            cb: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
            arg: *mut c_void,
            err: *mut *mut c_char,
        ) -> c_int;
        pub fn sqlite3_free(p: *mut c_void);
        pub fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char;
        pub fn sqlite3_prepare_v2(
            db: *mut sqlite3,
            sql: *const c_char,
            len: c_int,
            stmt: *mut *mut sqlite3_stmt,
            tail: *mut *const c_char,
        ) -> c_int;
        pub fn sqlite3_step(stmt: *mut sqlite3_stmt) -> c_int;
        pub fn sqlite3_column_int(stmt: *mut sqlite3_stmt, col: c_int) -> c_int;
        pub fn sqlite3_finalize(stmt: *mut sqlite3_stmt) -> c_int;
    }
}

/// stb_image (JPEG, PNG, GIF; `stb_image_impl.c`) and stb_image_write.
pub mod stb {
    use super::*;

    pub type stbi_write_func = unsafe extern "C" fn(ctx: *mut c_void, data: *mut c_void, size: c_int);

    extern "C" {
        pub fn stbi_load_from_memory(
            buf: *const u8,
            len: c_int,
            x: *mut c_int,
            y: *mut c_int,
            comp: *mut c_int,
            req_comp: c_int,
        ) -> *mut u8;
        pub fn stbi_image_free(p: *mut c_void);
        /// The planar JPEG shrink in `stb_image_impl.c` (needs stb's internals,
        /// so it stays C).
        pub fn jpeg_planes_decode(
            data: *const u8,
            size: usize,
            box_: c_int,
            budget: usize,
            w: *mut c_int,
            h: *mut c_int,
            peak: *mut usize,
        ) -> *mut u8;
        pub fn stbi_write_png_to_func(
            f: stbi_write_func,
            ctx: *mut c_void,
            w: c_int,
            h: c_int,
            comp: c_int,
            data: *const c_void,
            stride: c_int,
        ) -> c_int;
        pub fn stbi_write_jpg_to_func(
            f: stbi_write_func,
            ctx: *mut c_void,
            w: c_int,
            h: c_int,
            comp: c_int,
            data: *const c_void,
            quality: c_int,
        ) -> c_int;
    }
}

/// miniz's inflater.
pub mod tinfl {
    use super::*;

    pub const TINFL_FLAG_PARSE_ZLIB_HEADER: c_int = 1;
    pub const TINFL_DECOMPRESS_MEM_TO_MEM_FAILED: usize = usize::MAX;

    extern "C" {
        pub fn tinfl_decompress_mem_to_mem(
            out: *mut c_void,
            out_len: usize,
            src: *const c_void,
            src_len: usize,
            flags: c_int,
        ) -> usize;
        pub fn tinfl_decompress_mem_to_heap(
            src: *const c_void,
            src_len: usize,
            out_len: *mut usize,
            flags: c_int,
        ) -> *mut c_void;
    }
}

/// ALAC (`decode/alac`, locally modified: `free_alac`).
pub mod alac {
    use super::*;

    #[repr(C)]
    pub struct alac_file {
        _p: [u8; 0],
    }

    extern "C" {
        pub fn create_alac(samplesize: c_int, numchannels: c_int) -> *mut alac_file;
        pub fn free_alac(alac: *mut alac_file);
        pub fn alac_set_info(alac: *mut alac_file, info: *mut c_char);
        pub fn decode_frame(alac: *mut alac_file, inbuf: *mut u8, outbuf: *mut c_void, outsize: *mut c_int);
    }
}

/// The Monkey's Audio core (`decode/ape/apecore.h`).
pub mod ape {
    use super::*;

    #[repr(C)]
    pub struct ape_core_t {
        _p: [u8; 0],
    }

    /// Blocks one decode call handles outside whole-frame mode.
    pub const APE_CORE_CHUNK: u32 = 4608;

    /// Asked for more bytes of the current frame; false when there are none.
    pub type ape_refill_fn = unsafe extern "C" fn(core: *mut ape_core_t, arg: *mut c_void) -> bool;

    extern "C" {
        pub fn ape_core_new(fileversion: c_int, compression: c_int, flags: c_int, bps: c_int, channels: c_int)
            -> *mut ape_core_t;
        pub fn ape_core_free(core: *mut ape_core_t);
        pub fn ape_core_whole_frames(core: *const ape_core_t) -> bool;
        pub fn ape_core_swap_words(buf: *mut u8, bytes: u32);
        pub fn ape_core_start_frame(
            core: *mut ape_core_t,
            data: *const u8,
            end: *const u8,
            skip: u32,
            nblocks: u32,
            refill: Option<ape_refill_fn>,
            arg: *mut c_void,
        ) -> c_int;
        pub fn ape_core_decode(core: *mut ape_core_t, count: c_int, left: *mut *const i32, right: *mut *const i32)
            -> c_int;
        pub fn ape_core_window(core: *const ape_core_t, ptr: *mut *const u8, end: *mut *const u8);
        pub fn ape_core_set_window(core: *mut ape_core_t, ptr: *const u8, end: *const u8);
    }
}

/// dr_flac / dr_mp3 handles; the decoder port adds what it calls.
pub mod dr {
    use super::*;

    #[repr(C)]
    pub struct drflac {
        _p: [u8; 0],
    }

    extern "C" {
        pub fn drflac_open_memory(data: *const c_void, size: usize, alloc: *const c_void) -> *mut drflac;
        pub fn drflac_close(f: *mut drflac);
    }
}

/// FreeType 2.13.3 (static, tools/build-deps.sh). LVGL drives it; the player
/// itself only needs it linked.
pub mod freetype {
    use super::*;

    pub type FT_Library = *mut c_void;

    extern "C" {
        pub fn FT_Init_FreeType(lib: *mut FT_Library) -> c_int;
        pub fn FT_Library_Version(lib: FT_Library, major: *mut c_int, minor: *mut c_int, patch: *mut c_int);
        pub fn FT_Done_FreeType(lib: FT_Library) -> c_int;
    }
}

/// libopus (fixed point) + opusfile + libogg; `opusdec.c` is the user.
pub mod opus {
    use super::*;

    #[repr(C)]
    pub struct OggOpusFile {
        _p: [u8; 0],
    }

    /// opusfile's stream callbacks (`OpusFileCallbacks`).
    #[repr(C)]
    pub struct OpusFileCallbacks {
        pub read: Option<unsafe extern "C" fn(stream: *mut c_void, ptr: *mut u8, nbytes: c_int) -> c_int>,
        pub seek: Option<unsafe extern "C" fn(stream: *mut c_void, offset: i64, whence: c_int) -> c_int>,
        pub tell: Option<unsafe extern "C" fn(stream: *mut c_void) -> i64>,
        pub close: Option<unsafe extern "C" fn(stream: *mut c_void) -> c_int>,
    }

    /// A gap in the stream: retry the read.
    pub const OP_HOLE: c_int = -3;

    extern "C" {
        pub fn opus_get_version_string() -> *const c_char;
        pub fn op_open_memory(data: *const u8, size: usize, error: *mut c_int) -> *mut OggOpusFile;
        pub fn op_test_memory(data: *const u8, size: usize, error: *mut c_int) -> *mut OggOpusFile;
        pub fn op_open_file(path: *const c_char, error: *mut c_int) -> *mut OggOpusFile;
        pub fn op_open_callbacks(
            stream: *mut c_void,
            cb: *const OpusFileCallbacks,
            initial: *const u8,
            initial_bytes: usize,
            error: *mut c_int,
        ) -> *mut OggOpusFile;
        pub fn op_free(f: *mut OggOpusFile);
        pub fn op_channel_count(f: *const OggOpusFile, li: c_int) -> c_int;
        pub fn op_pcm_total(f: *const OggOpusFile, li: c_int) -> i64;
        pub fn op_read(f: *mut OggOpusFile, pcm: *mut i16, buf_size: c_int, li: *mut c_int) -> c_int;
        pub fn op_read_stereo(f: *mut OggOpusFile, pcm: *mut i16, buf_size: c_int) -> c_int;
        pub fn op_pcm_seek(f: *mut OggOpusFile, pcm_offset: i64) -> c_int;
    }
}

/// libwavpack 5.6.0; `wavpackdec.c` is the user.
pub mod wavpack {
    use super::*;

    #[repr(C)]
    pub struct WavpackContext {
        _p: [u8; 0],
    }

    pub const OPEN_WVC: c_int = 0x1;
    pub const OPEN_NORMALIZE: c_int = 0x10;
    pub const OPEN_DSD_AS_PCM: c_int = 0x200;
    pub const MODE_FLOAT: c_int = 0x8;

    extern "C" {
        pub fn WavpackGetLibraryVersionString() -> *const c_char;
        pub fn WavpackOpenFileInput(
            path: *const c_char,
            error: *mut c_char,
            flags: c_int,
            norm_offset: c_int,
        ) -> *mut WavpackContext;
        pub fn WavpackCloseFile(wpc: *mut WavpackContext) -> *mut WavpackContext;
        pub fn WavpackGetNumChannels(wpc: *mut WavpackContext) -> c_int;
        pub fn WavpackGetSampleRate(wpc: *mut WavpackContext) -> u32;
        pub fn WavpackGetBitsPerSample(wpc: *mut WavpackContext) -> c_int;
        pub fn WavpackGetMode(wpc: *mut WavpackContext) -> c_int;
        pub fn WavpackGetNumSamples64(wpc: *mut WavpackContext) -> i64;
        pub fn WavpackUnpackSamples(wpc: *mut WavpackContext, buf: *mut i32, frames: u32) -> u32;
        pub fn WavpackSeekSample64(wpc: *mut WavpackContext, sample: i64) -> c_int;
    }
}

/// LVGL 9.6.0 with the C repo's lv_conf.h. A start: the GUI port grows this
/// (or moves to generated bindings once it needs the style structs).
pub mod lvgl {
    use super::*;

    #[repr(C)]
    pub struct lv_obj_t {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct lv_display_t {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct lv_font_t {
        _p: [u8; 0],
    }

    extern "C" {
        pub fn lv_init();
        pub fn lv_deinit();
        pub fn lv_is_initialized() -> bool;
        /// csrc/lvgl_glue.c: major * 10000 + minor * 100 + patch.
        pub fn sonix_lvgl_version() -> c_int;
        pub fn lv_display_create(hor: i32, ver: i32) -> *mut lv_display_t;
        pub fn lv_screen_active() -> *mut lv_obj_t;
        pub fn lv_obj_create(parent: *mut lv_obj_t) -> *mut lv_obj_t;
        pub fn lv_obj_delete(obj: *mut lv_obj_t);
        pub fn lv_obj_get_child_count(obj: *const lv_obj_t) -> u32;

        /// Storage in csrc/lvgl_glue.c, filled in by the GUI's fonts_init.
        pub static mut font_ui_14: lv_font_t;
    }
}

/// The Game Boy core behind its C facade (`src/gb/gbcore.h`).
pub mod gb {
    use super::*;

    #[repr(C)]
    pub struct gb_core_t {
        _p: [u8; 0],
    }

    extern "C" {
        pub fn gb_core_create() -> *mut gb_core_t;
        pub fn gb_core_destroy(core: *mut gb_core_t);
        pub fn gb_core_build() -> *const c_char;
        pub fn gb_core_load_file(core: *mut gb_core_t, path: *const c_char, force_dmg: bool) -> bool;
        pub fn gb_core_set_keys(core: *mut gb_core_t, mask: u16);
        pub fn gb_core_run_frame(core: *mut gb_core_t, pixels: *mut u16, audio: *mut i16, samples: *mut c_int);
        pub fn gb_core_set_sample_rate(core: *mut gb_core_t, rate: c_int);
    }
}

/// TJpgDec under the `sonix_jd_*` names.
pub mod tjpgd {
    use super::*;

    extern "C" {
        pub fn sonix_jd_prepare(
            jd: *mut c_void,
            infunc: Option<unsafe extern "C" fn(*mut c_void, *mut u8, usize) -> usize>,
            pool: *mut c_void,
            sz_pool: usize,
            dev: *mut c_void,
        ) -> c_int; // JRESULT, 0 = JDR_OK
    }
}

#[cfg(all(test, unix))]
mod tests;
