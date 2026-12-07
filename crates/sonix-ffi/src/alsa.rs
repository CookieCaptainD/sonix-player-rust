//! libasound, linked dynamically as the C build does (the device carries
//! libasound.so.2; the R1 headers are in the toolchain's sysroot). Only what
//! the audio modules call, restated by hand. The `_alloca` macros of the C
//! API have no Rust form: their `_malloc`/`_free` pairs stand in.

#![allow(non_camel_case_types)]

use core::ffi::{c_char, c_int, c_long, c_short, c_uint, c_ulong, c_void};

macro_rules! opaque {
    ($($name:ident),*) => {$(
        #[repr(C)]
        pub struct $name {
            _p: [u8; 0],
        }
    )*};
}

opaque!(
    snd_pcm_t,
    snd_pcm_hw_params_t,
    snd_pcm_sw_params_t,
    snd_ctl_t,
    snd_ctl_elem_id_t,
    snd_ctl_elem_info_t,
    snd_ctl_elem_list_t,
    snd_ctl_elem_value_t,
    snd_config_t,
    snd_input_t,
    snd_output_t
);

pub type snd_pcm_uframes_t = c_ulong;
pub type snd_pcm_sframes_t = c_long;

pub const SND_PCM_STREAM_PLAYBACK: c_int = 0;
pub const SND_PCM_STREAM_CAPTURE: c_int = 1;
pub const SND_PCM_NONBLOCK: c_int = 0x1;
pub const SND_PCM_ASYNC: c_int = 0x2;

pub const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;

pub const SND_PCM_FORMAT_UNKNOWN: c_int = -1;
pub const SND_PCM_FORMAT_U8: c_int = 1;
pub const SND_PCM_FORMAT_S16_LE: c_int = 2;
pub const SND_PCM_FORMAT_S24_LE: c_int = 6;
pub const SND_PCM_FORMAT_S32_LE: c_int = 10;
pub const SND_PCM_FORMAT_S24_3LE: c_int = 32;

pub const SND_PCM_STATE_OPEN: c_int = 0;
pub const SND_PCM_STATE_SETUP: c_int = 1;
pub const SND_PCM_STATE_PREPARED: c_int = 2;
pub const SND_PCM_STATE_RUNNING: c_int = 3;
pub const SND_PCM_STATE_XRUN: c_int = 4;
pub const SND_PCM_STATE_DRAINING: c_int = 5;
pub const SND_PCM_STATE_PAUSED: c_int = 6;
pub const SND_PCM_STATE_SUSPENDED: c_int = 7;
pub const SND_PCM_STATE_DISCONNECTED: c_int = 8;

pub const SND_CTL_ELEM_IFACE_CARD: c_int = 0;
pub const SND_CTL_ELEM_IFACE_MIXER: c_int = 2;
pub const SND_CTL_ELEM_TYPE_BOOLEAN: c_int = 1;
pub const SND_CTL_ELEM_TYPE_INTEGER: c_int = 2;
pub const SND_CTL_ELEM_TYPE_ENUMERATED: c_int = 3;

/// `struct pollfd` (poll.h), for snd_pcm_poll_descriptors.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct pollfd {
    pub fd: c_int,
    pub events: c_short,
    pub revents: c_short,
}

#[link(name = "asound")]
extern "C" {
    pub fn snd_strerror(err: c_int) -> *const c_char;

    // --- PCM ---------------------------------------------------------------
    pub fn snd_pcm_open(pcm: *mut *mut snd_pcm_t, name: *const c_char, stream: c_int, mode: c_int) -> c_int;
    pub fn snd_pcm_open_lconf(
        pcm: *mut *mut snd_pcm_t,
        name: *const c_char,
        stream: c_int,
        mode: c_int,
        lconf: *mut snd_config_t,
    ) -> c_int;
    pub fn snd_pcm_close(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_name(pcm: *mut snd_pcm_t) -> *const c_char;
    pub fn snd_pcm_state(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_state_name(state: c_int) -> *const c_char;
    pub fn snd_pcm_format_name(format: c_int) -> *const c_char;
    pub fn snd_pcm_prepare(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_start(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_drop(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_drain(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_pause(pcm: *mut snd_pcm_t, enable: c_int) -> c_int;
    pub fn snd_pcm_resume(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_delay(pcm: *mut snd_pcm_t, delay: *mut snd_pcm_sframes_t) -> c_int;
    pub fn snd_pcm_rewindable(pcm: *mut snd_pcm_t) -> snd_pcm_sframes_t;
    pub fn snd_pcm_rewind(pcm: *mut snd_pcm_t, frames: snd_pcm_uframes_t) -> snd_pcm_sframes_t;
    pub fn snd_pcm_wait(pcm: *mut snd_pcm_t, timeout_ms: c_int) -> c_int;
    pub fn snd_pcm_writei(pcm: *mut snd_pcm_t, buf: *const c_void, frames: snd_pcm_uframes_t) -> snd_pcm_sframes_t;
    pub fn snd_pcm_readi(pcm: *mut snd_pcm_t, buf: *mut c_void, frames: snd_pcm_uframes_t) -> snd_pcm_sframes_t;
    pub fn snd_pcm_recover(pcm: *mut snd_pcm_t, err: c_int, silent: c_int) -> c_int;
    pub fn snd_pcm_set_params(
        pcm: *mut snd_pcm_t,
        format: c_int,
        access: c_int,
        channels: c_uint,
        rate: c_uint,
        soft_resample: c_int,
        latency_us: c_uint,
    ) -> c_int;
    pub fn snd_pcm_dump(pcm: *mut snd_pcm_t, out: *mut snd_output_t) -> c_int;
    pub fn snd_pcm_get_params(
        pcm: *mut snd_pcm_t,
        buffer_size: *mut snd_pcm_uframes_t,
        period_size: *mut snd_pcm_uframes_t,
    ) -> c_int;
    pub fn snd_pcm_poll_descriptors_count(pcm: *mut snd_pcm_t) -> c_int;
    pub fn snd_pcm_poll_descriptors(pcm: *mut snd_pcm_t, pfds: *mut pollfd, space: c_uint) -> c_int;
    pub fn snd_pcm_poll_descriptors_revents(
        pcm: *mut snd_pcm_t,
        pfds: *mut pollfd,
        nfds: c_uint,
        revents: *mut u16,
    ) -> c_int;

    // --- hw params ---------------------------------------------------------
    pub fn snd_pcm_hw_params_malloc(p: *mut *mut snd_pcm_hw_params_t) -> c_int;
    pub fn snd_pcm_hw_params_free(p: *mut snd_pcm_hw_params_t);
    pub fn snd_pcm_hw_params_copy(dst: *mut snd_pcm_hw_params_t, src: *const snd_pcm_hw_params_t);
    pub fn snd_pcm_hw_params(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t) -> c_int;
    pub fn snd_pcm_hw_params_any(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t) -> c_int;
    pub fn snd_pcm_hw_params_current(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t) -> c_int;
    pub fn snd_pcm_hw_params_set_access(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t, access: c_int) -> c_int;
    pub fn snd_pcm_hw_params_set_format(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t, format: c_int) -> c_int;
    pub fn snd_pcm_hw_params_set_channels(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t, ch: c_uint) -> c_int;
    pub fn snd_pcm_hw_params_set_channels_near(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t, ch: *mut c_uint)
        -> c_int;
    pub fn snd_pcm_hw_params_set_rate(pcm: *mut snd_pcm_t, p: *mut snd_pcm_hw_params_t, rate: c_uint, dir: c_int)
        -> c_int;
    pub fn snd_pcm_hw_params_set_rate_near(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_hw_params_t,
        rate: *mut c_uint,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_set_buffer_time_near(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_hw_params_t,
        us: *mut c_uint,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_set_period_time_near(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_hw_params_t,
        us: *mut c_uint,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_set_period_size_near(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_hw_params_t,
        frames: *mut snd_pcm_uframes_t,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_set_periods_near(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_hw_params_t,
        periods: *mut c_uint,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_get_buffer_size(p: *const snd_pcm_hw_params_t, v: *mut snd_pcm_uframes_t) -> c_int;
    pub fn snd_pcm_hw_params_get_period_size(
        p: *const snd_pcm_hw_params_t,
        v: *mut snd_pcm_uframes_t,
        dir: *mut c_int,
    ) -> c_int;
    pub fn snd_pcm_hw_params_get_channels(p: *const snd_pcm_hw_params_t, v: *mut c_uint) -> c_int;
    pub fn snd_pcm_hw_params_get_format(p: *const snd_pcm_hw_params_t, v: *mut c_int) -> c_int;
    pub fn snd_pcm_hw_params_get_rate(p: *const snd_pcm_hw_params_t, v: *mut c_uint, dir: *mut c_int) -> c_int;

    // --- sw params ---------------------------------------------------------
    pub fn snd_pcm_sw_params_malloc(p: *mut *mut snd_pcm_sw_params_t) -> c_int;
    pub fn snd_pcm_sw_params_free(p: *mut snd_pcm_sw_params_t);
    pub fn snd_pcm_sw_params(pcm: *mut snd_pcm_t, p: *mut snd_pcm_sw_params_t) -> c_int;
    pub fn snd_pcm_sw_params_current(pcm: *mut snd_pcm_t, p: *mut snd_pcm_sw_params_t) -> c_int;
    pub fn snd_pcm_sw_params_set_avail_min(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_sw_params_t,
        v: snd_pcm_uframes_t,
    ) -> c_int;
    pub fn snd_pcm_sw_params_set_start_threshold(
        pcm: *mut snd_pcm_t,
        p: *mut snd_pcm_sw_params_t,
        v: snd_pcm_uframes_t,
    ) -> c_int;

    // --- controls ----------------------------------------------------------
    pub fn snd_ctl_open(ctl: *mut *mut snd_ctl_t, name: *const c_char, mode: c_int) -> c_int;
    pub fn snd_ctl_close(ctl: *mut snd_ctl_t) -> c_int;
    pub fn snd_ctl_elem_id_malloc(p: *mut *mut snd_ctl_elem_id_t) -> c_int;
    pub fn snd_ctl_elem_id_free(p: *mut snd_ctl_elem_id_t);
    pub fn snd_ctl_elem_id_set_interface(id: *mut snd_ctl_elem_id_t, iface: c_int);
    pub fn snd_ctl_elem_id_set_name(id: *mut snd_ctl_elem_id_t, name: *const c_char);
    pub fn snd_ctl_elem_info_malloc(p: *mut *mut snd_ctl_elem_info_t) -> c_int;
    pub fn snd_ctl_elem_info_free(p: *mut snd_ctl_elem_info_t);
    pub fn snd_ctl_elem_info(ctl: *mut snd_ctl_t, info: *mut snd_ctl_elem_info_t) -> c_int;
    pub fn snd_ctl_elem_info_set_id(info: *mut snd_ctl_elem_info_t, id: *const snd_ctl_elem_id_t);
    pub fn snd_ctl_elem_info_get_count(info: *const snd_ctl_elem_info_t) -> c_uint;
    pub fn snd_ctl_elem_info_get_max(info: *const snd_ctl_elem_info_t) -> c_long;
    pub fn snd_ctl_elem_info_get_min(info: *const snd_ctl_elem_info_t) -> c_long;
    pub fn snd_ctl_elem_info_get_name(info: *const snd_ctl_elem_info_t) -> *const c_char;
    pub fn snd_ctl_elem_info_get_type(info: *const snd_ctl_elem_info_t) -> c_int;
    pub fn snd_ctl_elem_info_is_tlv_readable(info: *const snd_ctl_elem_info_t) -> c_int;
    pub fn snd_ctl_elem_info_is_writable(info: *const snd_ctl_elem_info_t) -> c_int;
    pub fn snd_ctl_elem_list_malloc(p: *mut *mut snd_ctl_elem_list_t) -> c_int;
    pub fn snd_ctl_elem_list_free(p: *mut snd_ctl_elem_list_t);
    pub fn snd_ctl_elem_list(ctl: *mut snd_ctl_t, list: *mut snd_ctl_elem_list_t) -> c_int;
    pub fn snd_ctl_elem_list_alloc_space(list: *mut snd_ctl_elem_list_t, entries: c_uint) -> c_int;
    pub fn snd_ctl_elem_list_free_space(list: *mut snd_ctl_elem_list_t);
    pub fn snd_ctl_elem_list_get_count(list: *const snd_ctl_elem_list_t) -> c_uint;
    pub fn snd_ctl_elem_list_get_id(list: *const snd_ctl_elem_list_t, idx: c_uint, id: *mut snd_ctl_elem_id_t);
    pub fn snd_ctl_elem_value_malloc(p: *mut *mut snd_ctl_elem_value_t) -> c_int;
    pub fn snd_ctl_elem_value_free(p: *mut snd_ctl_elem_value_t);
    pub fn snd_ctl_elem_value_set_id(v: *mut snd_ctl_elem_value_t, id: *const snd_ctl_elem_id_t);
    pub fn snd_ctl_elem_value_get_integer(v: *const snd_ctl_elem_value_t, idx: c_uint) -> c_long;
    pub fn snd_ctl_elem_value_set_integer(v: *mut snd_ctl_elem_value_t, idx: c_uint, val: c_long);
    pub fn snd_ctl_elem_read(ctl: *mut snd_ctl_t, v: *mut snd_ctl_elem_value_t) -> c_int;
    pub fn snd_ctl_elem_write(ctl: *mut snd_ctl_t, v: *mut snd_ctl_elem_value_t) -> c_int;
    pub fn snd_ctl_elem_tlv_read(ctl: *mut snd_ctl_t, id: *const snd_ctl_elem_id_t, tlv: *mut c_uint, size: c_uint)
        -> c_int;
    pub fn snd_tlv_get_dB_range(tlv: *mut c_uint, rangemin: c_long, rangemax: c_long, min: *mut c_long, max: *mut c_long)
        -> c_int;
    pub fn snd_tlv_convert_to_dB(tlv: *mut c_uint, rangemin: c_long, rangemax: c_long, volume: c_long, db: *mut c_long)
        -> c_int;
    pub fn snd_tlv_convert_from_dB(
        tlv: *mut c_uint,
        rangemin: c_long,
        rangemax: c_long,
        db_gain: c_long,
        value: *mut c_long,
        xdir: c_int,
    ) -> c_int;

    // --- configuration and buffers -----------------------------------------
    pub fn snd_config_update() -> c_int;
    pub static mut snd_config: *mut snd_config_t;
    pub fn snd_config_copy(dst: *mut *mut snd_config_t, src: *mut snd_config_t) -> c_int;
    pub fn snd_config_delete(config: *mut snd_config_t) -> c_int;
    pub fn snd_config_load(config: *mut snd_config_t, input: *mut snd_input_t) -> c_int;
    pub fn snd_input_buffer_open(input: *mut *mut snd_input_t, buf: *const c_char, size: isize) -> c_int;
    pub fn snd_input_close(input: *mut snd_input_t) -> c_int;
    pub fn snd_output_buffer_open(output: *mut *mut snd_output_t) -> c_int;
    pub fn snd_output_buffer_string(output: *mut snd_output_t, buf: *mut *mut c_char) -> usize;
    pub fn snd_output_close(output: *mut snd_output_t) -> c_int;
}

/// snd_strerror as a Rust string.
pub fn strerror(err: c_int) -> String {
    unsafe {
        let p = snd_strerror(err);
        if p.is_null() {
            format!("error {err}")
        } else {
            core::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}
