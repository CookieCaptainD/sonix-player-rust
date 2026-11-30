//! The Linux uapi pieces the device code needs and libc does not carry: the
//! framebuffer structs and ioctls, and the evdev ioctls (whose numbers differ
//! on MIPS, where the size field is 13 bits and READ is 2 << 29).

#![allow(non_camel_case_types, dead_code)]

use std::os::fd::RawFd;

pub const FBIOGET_VSCREENINFO: u32 = 0x4600;
pub const FBIOPUT_VSCREENINFO: u32 = 0x4601;
pub const FBIOGET_FSCREENINFO: u32 = 0x4602;
pub const FBIOPAN_DISPLAY: u32 = 0x4606;
pub const FB_ACTIVATE_NOW: u32 = 0;
pub const FB_ACTIVATE_FORCE: u32 = 128;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fb_bitfield {
    pub offset: u32,
    pub length: u32,
    pub msb_right: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fb_var_screeninfo {
    pub xres: u32,
    pub yres: u32,
    pub xres_virtual: u32,
    pub yres_virtual: u32,
    pub xoffset: u32,
    pub yoffset: u32,
    pub bits_per_pixel: u32,
    pub grayscale: u32,
    pub red: fb_bitfield,
    pub green: fb_bitfield,
    pub blue: fb_bitfield,
    pub transp: fb_bitfield,
    pub nonstd: u32,
    pub activate: u32,
    pub height: u32,
    pub width: u32,
    pub accel_flags: u32,
    pub pixclock: u32,
    pub left_margin: u32,
    pub right_margin: u32,
    pub upper_margin: u32,
    pub lower_margin: u32,
    pub hsync_len: u32,
    pub vsync_len: u32,
    pub sync: u32,
    pub vmode: u32,
    pub rotate: u32,
    pub colorspace: u32,
    pub reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fb_fix_screeninfo {
    pub id: [u8; 16],
    pub smem_start: libc::c_ulong,
    pub smem_len: u32,
    pub type_: u32,
    pub type_aux: u32,
    pub visual: u32,
    pub xpanstep: u16,
    pub ypanstep: u16,
    pub ywrapstep: u16,
    pub line_length: u32,
    pub mmio_start: libc::c_ulong,
    pub mmio_len: u32,
    pub accel: u32,
    pub capabilities: u16,
    pub reserved: [u16; 2],
}

/// ioctl with a pointer argument; the request type differs between libcs.
pub fn ioctl_ptr<T>(fd: RawFd, request: u32, arg: *mut T) -> i32 {
    unsafe { libc::ioctl(fd, request as _, arg) }
}

#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const IOC_SIZEBITS: u32 = 13;
#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
const IOC_SIZEBITS: u32 = 14;
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const IOC_READ: u32 = 2;
#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
const IOC_READ: u32 = 2;
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const IOC_WRITE: u32 = 4;
#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u32, size: u32) -> u32 {
    (dir << (16 + IOC_SIZEBITS)) | ((ty as u32) << 8) | nr | (size << 16)
}

pub const fn eviocgname(len: u32) -> u32 {
    ioc(IOC_READ, b'E', 0x06, len)
}

pub const fn eviocgkey(len: u32) -> u32 {
    ioc(IOC_READ, b'E', 0x18, len)
}

/// struct input_id is four u16.
pub const fn eviocgid() -> u32 {
    ioc(IOC_READ, b'E', 0x02, 8)
}

pub const fn eviocgbit(ev: u16, len: u32) -> u32 {
    ioc(IOC_READ, b'E', 0x20 + ev as u32, len)
}

/// struct input_absinfo is six i32.
pub const fn eviocgabs(abs: u16) -> u32 {
    ioc(IOC_READ, b'E', 0x40 + abs as u32, 24)
}

pub const fn eviocgrab() -> u32 {
    ioc(IOC_WRITE, b'E', 0x90, std::mem::size_of::<i32>() as u32)
}

/// Which clock stamps the node's events (an int: CLOCK_MONOTONIC...).
pub const fn eviocsclockid() -> u32 {
    ioc(IOC_WRITE, b'E', 0xa0, std::mem::size_of::<i32>() as u32)
}

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_ABS: u16 = 3;
pub const KEY_POWER: u16 = 116;
pub const KEY_MAX: usize = 0x2ff;

/// struct input_event: a timeval, then type, code, value.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputEvent {
    pub time: libc::timeval,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

impl Default for InputEvent {
    fn default() -> Self {
        InputEvent { time: libc::timeval { tv_sec: 0, tv_usec: 0 }, type_: 0, code: 0, value: 0 }
    }
}

/// Every whole event waiting on a non-blocking fd.
pub fn read_events(fd: RawFd) -> Vec<InputEvent> {
    let mut out = Vec::new();
    loop {
        let mut ev = InputEvent::default();
        let size = std::mem::size_of::<InputEvent>();
        let n = unsafe { libc::read(fd, (&mut ev as *mut InputEvent).cast(), size) };
        if n != size as isize {
            return out;
        }
        out.push(ev);
    }
}

/// The device's name (EVIOCGNAME), "" when it does not say.
pub fn input_name(fd: RawFd) -> String {
    let mut name = [0u8; 128];
    if ioctl_ptr(fd, eviocgname(127), name.as_mut_ptr()) < 0 {
        return String::new();
    }
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).into_owned()
}

/// Whether `key` is down right now (EVIOCGKEY).
pub fn key_down(fd: RawFd, key: u16) -> bool {
    let mut bits = [0u8; KEY_MAX / 8 + 1];
    ioctl_ptr(fd, eviocgkey(bits.len() as u32), bits.as_mut_ptr()) >= 0 && bits[key as usize / 8] >> (key % 8) & 1 != 0
}

/// Opens the /dev/input/event* node whose name is `name`, non-blocking.
pub fn open_input_named(name: &str) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/input").ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("event")).collect();
    nodes.sort();
    for n in nodes {
        let Ok(path) = std::ffi::CString::new(format!("/dev/input/{n}")) else { continue };
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        if input_name(fd) == name {
            return Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        }
        unsafe { libc::close(fd) };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        assert_eq!(std::mem::size_of::<fb_var_screeninfo>(), 160);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<fb_fix_screeninfo>(), 80);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(std::mem::size_of::<fb_fix_screeninfo>(), 68);
        #[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
        assert_eq!(eviocgname(127), 0x807f4506);
    }
}
