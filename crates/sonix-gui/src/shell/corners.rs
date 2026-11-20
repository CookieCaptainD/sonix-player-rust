//! Rounded screen corners (corners.c): four antialiased A8 masks on the
//! system layer, above everything. Built only once the option is on.

use super::gui::GuiConfig;
use crate::lv::{self, sys::*, Image, Obj, Ui};
use sonix_system::core::config;

const RADIUS: usize = 28;
/// Samples per pixel along each axis, for the antialiased edge of the arc.
const SAMPLES: usize = 4;

static CORNERS: Ui<Option<[Obj; 4]>> = Ui::new(None);
static ENABLED: Ui<bool> = Ui::new(false);
static MOVING: Ui<bool> = Ui::new(false);

/// The share of each pixel outside the circle, as alpha: worked out for the
/// top-left corner and mirrored into the other three. Alpha only (A8): drawn
/// in the recolour, black, a quarter of ARGB8888's memory.
fn build_masks() -> [&'static Image; 4] {
    let r = RADIUS as f32;
    let mut px = [[0u8; RADIUS * RADIUS]; 4];
    for y in 0..RADIUS {
        for x in 0..RADIUS {
            let mut outside = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let dx = r - (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32);
                    let dy = r - (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32);
                    if dx * dx + dy * dy > r * r {
                        outside += 1;
                    }
                }
            }
            let a = (outside * 255 / (SAMPLES * SAMPLES)) as u8;
            let (mx, my) = (RADIUS - 1 - x, RADIUS - 1 - y);
            px[0][y * RADIUS + x] = a;
            px[1][y * RADIUS + mx] = a;
            px[2][my * RADIUS + x] = a;
            px[3][my * RADIUS + mx] = a;
        }
    }
    px.map(|p| {
        let data: &'static [u8] = Box::leak(Box::new(p));
        let h = Image::header(LV_COLOR_FORMAT_A8, RADIUS as u32, RADIUS as u32, RADIUS as u32);
        &*Box::leak(Box::new(Image::new(h, data.as_ptr(), data.len() as u32)))
    })
}

/// Anything created on the system layer later (busy veils, the screenshot
/// flash) would land on top of the corners, so they go back up whenever its
/// children change; moving them sends the same event, hence the guard.
fn sys_layer_changed(layer: Obj) {
    let Some(c) = CORNERS.get() else { return };
    let count = layer.child_count() as i32;
    if MOVING.get() || count < 4 || c[3].index() == count - 1 {
        return;
    }
    MOVING.set(true);
    for o in c {
        o.move_foreground();
    }
    MOVING.set(false);
}

fn create_corners() {
    if CORNERS.get().is_some() {
        return;
    }
    let masks = build_masks();
    let align = [LV_ALIGN_TOP_LEFT, LV_ALIGN_TOP_RIGHT, LV_ALIGN_BOTTOM_LEFT, LV_ALIGN_BOTTOM_RIGHT];
    let layer = lv::layer_sys();
    let objs = [0, 1, 2, 3].map(|i| {
        let o = Obj::image(layer);
        o.src(masks[i]);
        o.style_image_recolor(lv::BLACK, 0);
        o.clickable(false);
        o.ignore_layout(true);
        o.align(align[i], 0, 0);
        o
    });
    CORNERS.set(Some(objs));
}

fn apply() {
    if ENABLED.get() {
        create_corners();
    }
    if let Some(c) = CORNERS.get() {
        for o in c {
            o.hidden(!ENABLED.get());
        }
    }
}

pub fn init(_cfg: &GuiConfig) {
    let layer = lv::layer_sys();
    layer.on(LV_EVENT_CHILD_CHANGED, move |_| sys_layer_changed(layer));
    ENABLED.set(config::main().get_int("ui", "rounded_corners", 0) != 0);
    apply();
}

pub fn enabled() -> bool {
    ENABLED.get()
}

pub fn set_enabled(on: bool) {
    if on == ENABLED.get() {
        return;
    }
    ENABLED.set(on);
    {
        let mut cfg = config::main();
        cfg.set_int("ui", "rounded_corners", on as i64);
        cfg.save();
    }
    apply();
}
