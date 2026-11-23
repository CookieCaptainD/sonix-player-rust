// SCAFFOLD: typecheck only, replaced by the real port.
#![allow(unused)]
use crate::lv::Obj;
pub fn fade_enabled() -> bool { unimplemented!() }
pub fn set_fade_enabled(on: bool) { unimplemented!() }
pub fn high_gain() -> bool { unimplemented!() }
pub fn set_high_gain(on: bool) { unimplemented!() }
pub fn gapless_enabled() -> bool { unimplemented!() }
pub fn set_gapless_enabled(on: bool) { unimplemented!() }
pub fn set_eq_enabled(on: bool) { unimplemented!() }
pub fn set_mseb_enabled(on: bool) { unimplemented!() }
pub fn eq_screen() -> Option<Obj> { unimplemented!() }
pub fn mseb_screen() -> Option<Obj> { unimplemented!() }
pub fn fade_screen() -> Option<Obj> { unimplemented!() }
pub fn playback_screen() -> Option<Obj> { unimplemented!() }pub fn endless_shuffle() -> bool { unimplemented!() }
/// The page's screen, once built.
pub fn screen() -> Option<crate::lv::Obj> { None }
pub fn init(_cfg: &crate::shell::gui::GuiConfig) {}
