//! Raw bindings to the third-party C code the player keeps.
//!
//! Only what the ported modules call is declared, by hand (no bindgen: it
//! would need libclang on every build machine). The safe wrappers live in the
//! ported modules themselves (`library/db`, `image`, `decode`).
//!
//! The C code is compiled for unix targets only (Linux host, R1). Under
//! Windows these are declarations without a library behind them.

#![allow(non_camel_case_types)]

#[cfg(target_os = "linux")]
pub mod alsa;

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
    pub const SQLITE_NULL: c_int = 5;
    pub const SQLITE_INTEGER: c_int = 1;
    pub const SQLITE_FLOAT: c_int = 2;
    pub const SQLITE_TEXT: c_int = 3;
    pub const SQLITE_BLOB: c_int = 4;
    pub const SQLITE_OPEN_READONLY: c_int = 1;
    pub const SQLITE_UTF8: c_int = 1;
    pub const SQLITE_DETERMINISTIC: c_int = 0x800;
    pub const SQLITE_CORRUPT: c_int = 11;
    pub const SQLITE_NOTADB: c_int = 26;
    /// SQLITE_TRANSIENT: SQLite copies the bound text at once.
    pub const SQLITE_TRANSIENT: isize = -1;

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
        pub fn sqlite3_column_int64(stmt: *mut sqlite3_stmt, col: c_int) -> i64;
        pub fn sqlite3_column_double(stmt: *mut sqlite3_stmt, col: c_int) -> f64;
        pub fn sqlite3_column_text(stmt: *mut sqlite3_stmt, col: c_int) -> *const u8;
        pub fn sqlite3_column_bytes(stmt: *mut sqlite3_stmt, col: c_int) -> c_int;
        pub fn sqlite3_column_type(stmt: *mut sqlite3_stmt, col: c_int) -> c_int;
        pub fn sqlite3_column_blob(stmt: *mut sqlite3_stmt, col: c_int) -> *const c_void;
        pub fn sqlite3_column_count(stmt: *mut sqlite3_stmt) -> c_int;
        pub fn sqlite3_open_v2(path: *const c_char, db: *mut *mut sqlite3, flags: c_int, vfs: *const c_char) -> c_int;
        pub fn sqlite3_close_v2(db: *mut sqlite3) -> c_int;
        pub fn sqlite3_create_collation_v2(
            db: *mut sqlite3,
            name: *const c_char,
            text_rep: c_int,
            arg: *mut c_void,
            cmp: Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int>,
            destroy: Option<unsafe extern "C" fn(*mut c_void)>,
        ) -> c_int;
        pub fn sqlite3_create_function_v2(
            db: *mut sqlite3,
            name: *const c_char,
            n_arg: c_int,
            text_rep: c_int,
            app: *mut c_void,
            func: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_void)>,
            step: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_void)>,
            fin: Option<unsafe extern "C" fn(*mut c_void)>,
            destroy: Option<unsafe extern "C" fn(*mut c_void)>,
        ) -> c_int;
        pub fn sqlite3_user_data(ctx: *mut c_void) -> *mut c_void;
        pub fn sqlite3_value_text(v: *mut c_void) -> *const u8;
        pub fn sqlite3_value_bytes(v: *mut c_void) -> c_int;
        pub fn sqlite3_result_text(ctx: *mut c_void, text: *const c_char, len: c_int, destructor: isize);
        pub fn sqlite3_soft_heap_limit64(n: i64) -> i64;
        pub fn sqlite3_clear_bindings(stmt: *mut sqlite3_stmt) -> c_int;
        pub static mut sqlite3_temp_directory: *mut c_char;
        pub fn sqlite3_bind_int(stmt: *mut sqlite3_stmt, idx: c_int, v: c_int) -> c_int;
        pub fn sqlite3_bind_int64(stmt: *mut sqlite3_stmt, idx: c_int, v: i64) -> c_int;
        pub fn sqlite3_bind_double(stmt: *mut sqlite3_stmt, idx: c_int, v: f64) -> c_int;
        pub fn sqlite3_bind_null(stmt: *mut sqlite3_stmt, idx: c_int) -> c_int;
        pub fn sqlite3_bind_text(
            stmt: *mut sqlite3_stmt,
            idx: c_int,
            text: *const c_char,
            len: c_int,
            destructor: isize,
        ) -> c_int;
        pub fn sqlite3_reset(stmt: *mut sqlite3_stmt) -> c_int;
        pub fn sqlite3_busy_timeout(db: *mut sqlite3, ms: c_int) -> c_int;
        pub fn sqlite3_changes(db: *mut sqlite3) -> c_int;
        pub fn sqlite3_errcode(db: *mut sqlite3) -> c_int;
        pub fn sqlite3_last_insert_rowid(db: *mut sqlite3) -> i64;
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
    pub const TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF: c_int = 4;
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
    #[repr(C)]
    pub struct drmp3 {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct stb_vorbis {
        _p: [u8; 0],
    }

    /// Seek origins, the same numbers in both libraries.
    pub const SEEK_SET: c_int = 0;
    pub const SEEK_CUR: c_int = 1;
    pub const SEEK_END: c_int = 2;

    pub type read_proc = unsafe extern "C" fn(user: *mut c_void, out: *mut c_void, bytes: usize) -> usize;
    pub type seek_proc = unsafe extern "C" fn(user: *mut c_void, offset: c_int, origin: c_int) -> u32;
    pub type tell_proc = unsafe extern "C" fn(user: *mut c_void, cursor: *mut i64) -> u32;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct drmp3_seek_point {
        pub seek_pos_in_bytes: u64,
        pub pcm_frame_index: u64,
        pub mp3_frames_to_discard: u16,
        pub pcm_frames_to_discard: u16,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct sonix_mp3_info {
        pub channels: u32,
        pub sample_rate: u32,
        pub total_pcm_frames: u64, // u64::MAX when unknown
        pub stream_start: u64,
        pub delay: u32,
        pub is_vbr: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct sonix_flac_info {
        pub channels: u32,
        pub sample_rate: u32,
        pub bits: u32,
        pub total_pcm_frames: u64,
    }

    extern "C" {
        // csrc/drlibs.c
        pub fn sonix_drmp3_open_file(path: *const c_char) -> *mut drmp3;
        pub fn sonix_drmp3_open(r: read_proc, s: seek_proc, t: tell_proc, user: *mut c_void) -> *mut drmp3;
        pub fn sonix_drmp3_close(mp3: *mut drmp3);
        pub fn sonix_drmp3_info(mp3: *const drmp3, out: *mut sonix_mp3_info);
        pub fn sonix_mp3_hdr_valid(h: *const u8) -> c_int;
        pub fn sonix_mp3_hdr_compare(a: *const u8, b: *const u8) -> c_int;
        pub fn sonix_mp3_hdr_frame_bytes(h: *const u8) -> c_int;
        pub fn sonix_mp3_hdr_frame_samples(h: *const u8) -> u32;
        pub fn sonix_mp3_hdr_bitrate_kbps(h: *const u8) -> u32;
        pub fn sonix_mp3_hdr_sample_rate_hz(h: *const u8) -> u32;
        pub fn sonix_drflac_info(f: *const drflac, out: *mut sonix_flac_info);
        pub fn sonix_vorbis_open(
            path: *const c_char,
            offset: i64,
            channels: *mut c_int,
            rate: *mut u32,
            frames: *mut u32,
        ) -> *mut stb_vorbis;

        pub fn drmp3_read_pcm_frames_s16(mp3: *mut drmp3, frames: u64, out: *mut i16) -> u64;
        pub fn drmp3_seek_to_pcm_frame(mp3: *mut drmp3, frame: u64) -> u32;
        pub fn drmp3_get_pcm_frame_count(mp3: *mut drmp3) -> u64;
        pub fn drmp3_bind_seek_table(mp3: *mut drmp3, count: u32, points: *mut drmp3_seek_point) -> u32;

        pub fn drflac_open_file(path: *const c_char, alloc: *const c_void) -> *mut drflac;
        pub fn drflac_open(r: read_proc, s: seek_proc, t: tell_proc, user: *mut c_void, alloc: *const c_void)
            -> *mut drflac;
        pub fn drflac_read_pcm_frames_s16(f: *mut drflac, frames: u64, out: *mut i16) -> u64;
        pub fn drflac_read_pcm_frames_s32(f: *mut drflac, frames: u64, out: *mut i32) -> u64;
        pub fn drflac_seek_to_pcm_frame(f: *mut drflac, frame: u64) -> u32;

        pub fn stb_vorbis_close(v: *mut stb_vorbis);
        pub fn stb_vorbis_get_samples_short_interleaved(v: *mut stb_vorbis, channels: c_int, buf: *mut i16, n: c_int)
            -> c_int;
        pub fn stb_vorbis_seek(v: *mut stb_vorbis, sample: u32) -> c_int;
    }

    extern "C" {
        pub fn drflac_open_memory(data: *const c_void, size: usize, alloc: *const c_void) -> *mut drflac;
        pub fn drflac_close(f: *mut drflac);
        /// No header needed: opens from the first whole frame. `tell` may be None.
        pub fn drflac_open_with_metadata_relaxed(
            r: read_proc,
            s: seek_proc,
            t: Option<tell_proc>,
            meta: Option<meta_proc>,
            container: c_int,
            user: *mut c_void,
            alloc: *const c_void,
        ) -> *mut drflac;
        /// minimp3's frame decoder alone (shims in drlibs.c).
        pub fn sonix_mp3dec_new() -> *mut c_void;
        pub fn sonix_mp3dec_free(d: *mut c_void);
        pub fn sonix_mp3dec_decode(
            d: *mut c_void,
            data: *const u8,
            len: c_int,
            pcm: *mut i16,
            frame_bytes: *mut c_int,
            rate: *mut c_int,
            channels: *mut c_int,
            bitrate_kbps: *mut c_int,
        ) -> c_int;
        /// A VORBIS_COMMENT block's raw body (shim in drlibs.c).
        pub fn sonix_drflac_meta_vorbis(m: *const c_void, data: *mut *const c_void, size: *mut u32) -> c_int;
    }

    pub type meta_proc = unsafe extern "C" fn(user: *mut c_void, metadata: *mut c_void);
    pub const DRFLAC_SEEK_CUR: c_int = 1;
    pub const DRFLAC_CONTAINER_NATIVE: c_int = 0;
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

    /// One glyph from csrc/ft_glue.c.
    #[repr(C)]
    pub struct sonix_ft_glyph_t {
        pub advance: c_int,
        pub left: c_int,
        pub top: c_int,
        pub width: c_int,
        pub rows: c_int,
        pub pitch: c_int,
        pub gray: c_int,
        pub buffer: *const u8,
    }

    extern "C" {
        /// A face with a library of its own; NULL when the file does not load.
        pub fn sonix_ft_open(path: *const c_char) -> *mut c_void;
        pub fn sonix_ft_size(face: *mut c_void, px: c_int) -> c_int;
        pub fn sonix_ft_glyph(face: *mut c_void, ch: u32, render: c_int, out: *mut sonix_ft_glyph_t) -> c_int;
        pub fn sonix_ft_close(face: *mut c_void);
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
        pub fn gb_core_rom_name(core: *mut gb_core_t) -> *const c_char;
        pub fn gb_core_is_color(core: *mut gb_core_t) -> bool;
        pub fn gb_core_load_ram(core: *mut gb_core_t, dir: *const c_char);
        pub fn gb_core_save_ram(core: *mut gb_core_t, dir: *const c_char);
        pub fn gb_core_save_state(core: *mut gb_core_t, dir: *const c_char, index: c_int) -> bool;
        pub fn gb_core_load_state(core: *mut gb_core_t, dir: *const c_char, index: c_int) -> bool;
        pub fn gb_core_set_dmg_palette(core: *mut gb_core_t, colors: *const [[u8; 3]; 4]);
        pub fn gb_core_set_color_correction(core: *mut gb_core_t, enabled: bool);
        pub fn gb_core_set_bootroms(core: *mut gb_core_t, dmg_path: *const c_char, cgb_path: *const c_char) -> bool;
    }

    /// The core can write past 160x144 (see gbcore.h).
    pub const GB_FRAME_MAX_PIXELS: usize = 256 * 224;
    pub const GB_AUDIO_MAX_SAMPLES: usize = 4096;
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

        // csrc/image.c: prepare (the size), decode at 1/2^scale into RGB888.
        pub fn sonix_jpeg_open(data: *const u8, size: usize, w: *mut c_int, h: *mut c_int) -> *mut c_void;
        pub fn sonix_jpeg_decode(handle: *mut c_void, scale: c_int, out: *mut u8, out_w: c_int, out_h: c_int)
            -> c_int;
        pub fn sonix_jpeg_close(handle: *mut c_void);
    }
}

/// miniz's streaming inflater, through the shims in `csrc/image.c`.
pub mod tinfl_stream {
    use super::*;

    pub const TINFL_FLAG_PARSE_ZLIB_HEADER: c_int = 1;
    pub const TINFL_FLAG_HAS_MORE_INPUT: c_int = 2;
    pub const TINFL_LZ_DICT_SIZE: usize = 32768;
    pub const TINFL_STATUS_DONE: c_int = 0;
    pub const TINFL_STATUS_NEEDS_MORE_INPUT: c_int = 1;

    extern "C" {
        pub fn sonix_tinfl_new() -> *mut c_void;
        pub fn sonix_tinfl_free(d: *mut c_void);
        pub fn sonix_tinfl_decompress(
            d: *mut c_void,
            input: *const u8,
            in_bytes: *mut usize,
            out_start: *mut u8,
            out_next: *mut u8,
            out_bytes: *mut usize,
            flags: c_int,
        ) -> c_int;
    }
}

#[cfg(all(test, unix))]
mod tests;
