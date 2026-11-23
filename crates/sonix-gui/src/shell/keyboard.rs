// SCAFFOLD: typecheck only, replaced by the real port.
#![allow(unused)]
use crate::lv::{Image, Obj};

/// A keyboard tray, as keyboard_t * in C.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Keyboard(pub usize);

/// What the accent key shows.
#[derive(Clone, Copy)]
pub enum Accept {
    Icon(&'static Image),
    Text(&'static str),
}

pub fn create(parent: Obj, width: i32, height: i32, field: Obj, accept: Accept, on_accept: fn()) -> Keyboard { unimplemented!() }
pub fn obj(kb: Keyboard) -> Obj { unimplemented!() }
pub fn set_visible(kb: Keyboard, visible: bool) { unimplemented!() }
pub fn set_field(kb: Keyboard, field: Obj) { unimplemented!() }
pub fn reset(kb: Keyboard) { unimplemented!() }
pub fn style_caret(field: Obj) { unimplemented!() }pub fn is_visible(kb: Keyboard) -> bool { unimplemented!() }
