//! The interface's icons: white ARGB8888 bitmaps made from the SVGs in the C
//! repo's assets/icons (icons.c there), tinted with the image recolour.
//! assets/icons.bin holds the pixels, icons_gen.rs one descriptor per icon;
//! both come from tools/gen_icons_rs.py.

use crate::lv::{Image, ImageSrc};
use std::ffi::c_void;
use std::ops::Deref;

#[repr(C, align(4))]
pub(crate) struct Aligned<T: ?Sized>(pub(crate) T);

/// ARGB8888 rows want their pixels on a 4-byte boundary.
pub(crate) static PIXELS: &Aligned<[u8]> = &Aligned(*include_bytes!("../../assets/icons.bin"));

/// One icon: an image descriptor pointing into the pixel blob.
#[repr(transparent)]
pub struct Icon(Image);

/// An icon's static initializer (a macro, not a const fn: a const fn may not
/// name a static before Rust 1.83). In bounds: the generator wrote both the
/// blob and the offsets.
macro_rules! icon {
    ($off:expr, $size:expr, $cf:expr, $w:expr, $h:expr, $stride:expr) => {
        Icon::from_image(crate::lv::Image::new(
            crate::lv::Image::header($cf, $w, $h, $stride),
            unsafe { super::icons::PIXELS.0.as_ptr().add($off) },
            $size,
        ))
    };
}
pub(crate) use icon;

impl Icon {
    pub const fn from_image(i: Image) -> Icon {
        Icon(i)
    }
}

impl Deref for Icon {
    type Target = Image;
    fn deref(&self) -> &Image {
        &self.0
    }
}

impl ImageSrc for Icon {
    fn src_ptr(&self) -> *const c_void {
        self.0.src_ptr()
    }
}

pub use super::icons_gen::*;

/// Placeholder until a dedicated WireGuard icon is packed into icons.bin.
pub static ICON_MENU_WIREGUARD: Icon = icon!(3103088, 50176, 16, 112, 112, 448);
