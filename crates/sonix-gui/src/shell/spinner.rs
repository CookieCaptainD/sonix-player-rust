//! A turning icon (spinner.c), parked by animpark while nobody sees it.

use super::animpark;
use super::theme::STYLE_ICON;
use crate::lv::{sys::*, Anim, Image, Obj, OPA_COVER};
use std::ffi::c_void;

/// One full turn: faster looks frantic, slower looks stalled.
const SPIN_PERIOD_MS: u32 = 1500;
/// LVGL angles are in tenths of a degree.
const SPIN_FULL_TURN: i32 = 3600;

unsafe extern "C" fn spin(obj: *mut c_void, angle: i32) {
    lv_image_set_rotation(obj.cast(), angle);
}

/// One endless turn from wherever the icon stands, so a spinner given back
/// by animpark carries on from where it stopped. Linear: one that speeds up
/// and slows down each turn looks broken.
fn spin_start(img: Obj) {
    let from = unsafe { lv_image_get_rotation(img.raw()) };
    Anim::new(img, spin)
        .values(from, from + SPIN_FULL_TURN)
        .duration(SPIN_PERIOD_MS)
        .repeat_infinite()
        .path(lv_anim_path_linear)
        .start();
}

fn spin_stop(img: Obj) {
    crate::lv::anim_delete(img, Some(spin));
}

pub fn create(parent: Obj, icon: &'static Image) -> Obj {
    let img = Obj::image(parent);
    img.src(icon);
    img.add_style(&STYLE_ICON, 0);
    img.style_image_recolor_opa(OPA_COVER, 0);
    unsafe {
        // Pivot at the centre, or it spins around the corner and flies off.
        lv_image_set_pivot(img.raw(), icon.width() / 2, icon.height() / 2);
        // Rotation pushes pixels outside the rectangle: unclipped, or the
        // circle's corners are cut every quarter turn.
        lv_obj_set_overflow_visible(img.raw(), true);
    }
    spin_start(img);
    // Spinners wait on hidden layers and pages left behind.
    animpark::watch(img, spin_stop, spin_start);
    img
}
