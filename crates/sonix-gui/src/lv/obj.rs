//! `Obj`: an `lv_obj_t *` with the calls the pages make on it as methods.

use super::*;

/// An LVGL object. A handle like the C pointer: Copy, compared by address,
/// valid while the object lives (see `gui::obj_alive` for a stale one).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(transparent)]
pub struct Obj(pub NonNull<lv_obj_t>);

macro_rules! style_set {
    ($($name:ident: $ty:ty => $f:ident),* $(,)?) => {
        $(pub fn $name(self, v: $ty, sel: u32) { unsafe { $f(self.raw(), v, sel) } })*
    };
}

macro_rules! create {
    ($($name:ident => $f:ident),* $(,)?) => {
        $(pub fn $name(parent: Obj) -> Obj { Obj::from_raw(unsafe { $f(parent.raw()) }).expect(stringify!($f)) })*
    };
}

macro_rules! flag_set {
    ($($name:ident => $f:ident),* $(,)?) => {
        $(pub fn $name(self, on: bool) { unsafe { $f(self.raw(), on) } })*
    };
}

impl Obj {
    pub fn from_raw(p: *mut lv_obj_t) -> Option<Obj> {
        NonNull::new(p).map(Obj)
    }
    pub fn raw(self) -> *mut lv_obj_t {
        self.0.as_ptr()
    }

    // --- creation ------------------------------------------------------------

    /// A plain object; a screen when there is no parent (lv_obj_create(NULL)).
    pub fn create(parent: Option<Obj>) -> Obj {
        let p = parent.map_or(ptr::null_mut(), Obj::raw);
        Obj::from_raw(unsafe { lv_obj_create(p) }).expect("lv_obj_create")
    }
    pub fn screen() -> Obj {
        Self::create(None)
    }
    create! {
        new_obj => lv_obj_create, label => lv_label_create, image => lv_image_create,
        button => lv_button_create, bar => lv_bar_create, slider => lv_slider_create,
        textarea => lv_textarea_create, roller => lv_roller_create, arc => lv_arc_create,
        switch => lv_switch_create, canvas => lv_canvas_create,
    }
    pub fn delete(self) {
        unsafe { lv_obj_delete(self.raw()) }
    }
    pub fn delete_async(self) {
        unsafe { lv_obj_delete_async(self.raw()) }
    }
    pub fn clean(self) {
        unsafe { lv_obj_clean(self.raw()) }
    }

    // --- tree ----------------------------------------------------------------

    pub fn parent(self) -> Option<Obj> {
        Obj::from_raw(unsafe { lv_obj_get_parent(self.raw()) })
    }
    pub fn set_parent(self, p: Obj) {
        unsafe { lv_obj_set_parent(self.raw(), p.raw()) }
    }
    pub fn child(self, i: i32) -> Option<Obj> {
        Obj::from_raw(unsafe { lv_obj_get_child(self.raw(), i) })
    }
    pub fn child_count(self) -> u32 {
        unsafe { lv_obj_get_child_count(self.raw()) }
    }
    pub fn children(self) -> impl Iterator<Item = Obj> {
        (0..self.child_count() as i32).filter_map(move |i| self.child(i))
    }
    pub fn index(self) -> i32 {
        unsafe { lv_obj_get_index(self.raw()) }
    }
    pub fn move_to_index(self, i: i32) {
        unsafe { lv_obj_move_to_index(self.raw(), i) }
    }
    pub fn move_foreground(self) {
        unsafe { lv_obj_move_foreground(self.raw()) }
    }
    pub fn move_background(self) {
        unsafe { lv_obj_move_background(self.raw()) }
    }
    pub fn check_type(self, class: *const lv_obj_class_t) -> bool {
        unsafe { lv_obj_check_type(self.raw(), class) }
    }
    pub fn is_label(self) -> bool {
        self.check_type(&raw const lv_label_class)
    }
    pub fn user_data(self) -> *mut c_void {
        unsafe { lv_obj_get_user_data(self.raw()) }
    }
    pub fn set_user_data(self, p: *mut c_void) {
        unsafe { lv_obj_set_user_data(self.raw(), p) }
    }

    // --- geometry ------------------------------------------------------------

    pub fn size(self, w: i32, h: i32) {
        unsafe { lv_obj_set_size(self.raw(), w, h) }
    }
    pub fn width(self, w: i32) {
        unsafe { lv_obj_set_width(self.raw(), w) }
    }
    pub fn height(self, h: i32) {
        unsafe { lv_obj_set_height(self.raw(), h) }
    }
    pub fn pos(self, x: i32, y: i32) {
        unsafe { lv_obj_set_pos(self.raw(), x, y) }
    }
    pub fn x(self, x: i32) {
        unsafe { lv_obj_set_x(self.raw(), x) }
    }
    pub fn y(self, y: i32) {
        unsafe { lv_obj_set_y(self.raw(), y) }
    }
    pub fn align(self, a: lv_align_t, x: i32, y: i32) {
        unsafe { lv_obj_align(self.raw(), a, x, y) }
    }
    pub fn set_align(self, a: lv_align_t) {
        unsafe { lv_obj_set_align(self.raw(), a) }
    }
    pub fn align_to(self, base: Obj, a: lv_align_t, x: i32, y: i32) {
        unsafe { lv_obj_align_to(self.raw(), base.raw(), a, x, y) }
    }
    pub fn center(self) {
        unsafe { lv_obj_center(self.raw()) }
    }
    pub fn get_width(self) -> i32 {
        unsafe { lv_obj_get_width(self.raw()) }
    }
    pub fn get_height(self) -> i32 {
        unsafe { lv_obj_get_height(self.raw()) }
    }
    pub fn get_x(self) -> i32 {
        unsafe { lv_obj_get_x(self.raw()) }
    }
    pub fn get_y(self) -> i32 {
        unsafe { lv_obj_get_y(self.raw()) }
    }
    pub fn content_width(self) -> i32 {
        unsafe { lv_obj_get_content_width(self.raw()) }
    }
    pub fn content_height(self) -> i32 {
        unsafe { lv_obj_get_content_height(self.raw()) }
    }
    pub fn coords(self) -> lv_area_t {
        let mut a = lv_area_t::default();
        unsafe { lv_obj_get_coords(self.raw(), &mut a) };
        a
    }
    pub fn update_layout(self) {
        unsafe { lv_obj_update_layout(self.raw()) }
    }
    pub fn invalidate(self) {
        unsafe { lv_obj_invalidate(self.raw()) };
    }
    pub fn ext_click_area(self, s: i32) {
        unsafe { lv_obj_set_ext_click_area(self.raw(), s) }
    }

    // --- layout --------------------------------------------------------------

    pub fn flex_flow(self, f: lv_flex_flow_t) {
        unsafe { lv_obj_set_flex_flow(self.raw(), f) }
    }
    pub fn flex_align(self, main: lv_flex_align_t, cross: lv_flex_align_t, track: lv_flex_align_t) {
        unsafe { lv_obj_set_flex_align(self.raw(), main, cross, track) }
    }
    pub fn flex_grow(self, g: u8) {
        unsafe { lv_obj_set_flex_grow(self.raw(), g) }
    }

    // --- flags and states ------------------------------------------------------

    flag_set! {
        hidden => lv_obj_set_hidden, clickable => lv_obj_set_clickable,
        scrollable => lv_obj_set_scrollable, event_bubble => lv_obj_set_event_bubble,
        ignore_layout => lv_obj_set_ignore_layout, scroll_chain_hor => lv_obj_set_scroll_chain_hor,
        scroll_chain_ver => lv_obj_set_scroll_chain_ver,
    }
    pub fn is_hidden(self) -> bool {
        unsafe { lv_obj_is_hidden(self.raw()) }
    }
    pub fn add_flag(self, f: lv_obj_flag_t) {
        unsafe { lv_obj_add_flag(self.raw(), f) }
    }
    pub fn remove_flag(self, f: lv_obj_flag_t) {
        unsafe { lv_obj_remove_flag(self.raw(), f) }
    }
    pub fn has_flag(self, f: lv_obj_flag_t) -> bool {
        unsafe { lv_obj_has_flag(self.raw(), f) }
    }
    pub fn add_state(self, s: lv_state_t) {
        unsafe { lv_obj_add_state(self.raw(), s) }
    }
    pub fn remove_state(self, s: lv_state_t) {
        unsafe { lv_obj_remove_state(self.raw(), s) }
    }
    pub fn set_state(self, s: lv_state_t, on: bool) {
        unsafe { lv_obj_set_state(self.raw(), s, on) }
    }
    pub fn has_state(self, s: lv_state_t) -> bool {
        unsafe { lv_obj_has_state(self.raw(), s) }
    }
    pub fn checked(self) -> bool {
        self.has_state(LV_STATE_CHECKED)
    }

    // --- scrolling -----------------------------------------------------------

    pub fn scroll_dir(self, d: lv_dir_t) {
        unsafe { lv_obj_set_scroll_dir(self.raw(), d) }
    }
    pub fn scrollbar_mode(self, m: lv_scrollbar_mode_t) {
        unsafe { lv_obj_set_scrollbar_mode(self.raw(), m) }
    }
    pub fn scroll_y(self) -> i32 {
        unsafe { lv_obj_get_scroll_y(self.raw()) }
    }
    pub fn scroll_bottom(self) -> i32 {
        unsafe { lv_obj_get_scroll_bottom(self.raw()) }
    }
    pub fn scroll_to_y(self, y: i32, anim: bool) {
        unsafe { lv_obj_scroll_to_y(self.raw(), y, anim) }
    }
    pub fn scroll_to_view(self, anim: bool) {
        unsafe { lv_obj_scroll_to_view(self.raw(), anim) }
    }

    // --- events --------------------------------------------------------------

    /// `f` for every `code` event on this object.
    pub fn on<F: FnMut(Event) + 'static>(self, code: lv_event_code_t, f: F) {
        add_closure(self.raw(), code, f)
    }
    pub fn add_event_cb(self, cb: EventCb, code: lv_event_code_t, user: *mut c_void) {
        unsafe { lv_obj_add_event_cb(self.raw(), Some(cb), code, user) };
    }
    pub fn send_event(self, code: lv_event_code_t, param: *mut c_void) {
        unsafe { lv_obj_send_event(self.raw(), code, param) };
    }

    // --- styles --------------------------------------------------------------

    pub fn add_style(self, s: &Style, sel: u32) {
        unsafe { lv_obj_add_style(self.raw(), s.raw(), sel) }
    }
    pub fn remove_style(self, s: Option<&Style>, sel: u32) {
        unsafe { lv_obj_remove_style(self.raw(), s.map_or(ptr::null(), |s| s.raw() as *const _), sel) }
    }
    pub fn remove_style_all(self) {
        unsafe { lv_obj_remove_style_all(self.raw()) }
    }
    pub fn remove_local_prop(self, p: lv_style_prop_t, sel: u32) {
        unsafe { lv_obj_remove_local_style_prop(self.raw(), p, sel) };
    }
    pub fn refresh_style(self, part: lv_part_t, p: lv_style_prop_t) {
        unsafe { lv_obj_refresh_style(self.raw(), part, p) }
    }
    pub fn style_text_font(self, f: Font, sel: u32) {
        unsafe { lv_obj_set_style_text_font(self.raw(), f.0, sel) }
    }
    pub fn get_text_font(self, part: lv_part_t) -> Font {
        Font(unsafe { lv_obj_get_style_text_font(self.raw(), part) })
    }
    pub fn style_bg_image_src(self, src: &dyn ImageSrc, sel: u32) {
        unsafe { lv_obj_set_style_bg_image_src(self.raw(), src.src_ptr(), sel) }
    }
    style_set! {
        style_bg_color: lv_color_t => lv_obj_set_style_bg_color,
        style_bg_opa: lv_opa_t => lv_obj_set_style_bg_opa,
        style_border_width: i32 => lv_obj_set_style_border_width,
        style_border_color: lv_color_t => lv_obj_set_style_border_color,
        style_border_opa: lv_opa_t => lv_obj_set_style_border_opa,
        style_border_side: lv_border_side_t => lv_obj_set_style_border_side,
        style_radius: i32 => lv_obj_set_style_radius,
        style_clip_corner: bool => lv_obj_set_style_clip_corner,
        style_shadow_width: i32 => lv_obj_set_style_shadow_width,
        style_shadow_color: lv_color_t => lv_obj_set_style_shadow_color,
        style_shadow_opa: lv_opa_t => lv_obj_set_style_shadow_opa,
        style_shadow_offset_y: i32 => lv_obj_set_style_shadow_offset_y,
        style_shadow_spread: i32 => lv_obj_set_style_shadow_spread,
        style_outline_width: i32 => lv_obj_set_style_outline_width,
        style_pad_all: i32 => lv_obj_set_style_pad_all,
        style_pad_hor: i32 => lv_obj_set_style_pad_hor,
        style_pad_ver: i32 => lv_obj_set_style_pad_ver,
        style_pad_top: i32 => lv_obj_set_style_pad_top,
        style_pad_bottom: i32 => lv_obj_set_style_pad_bottom,
        style_pad_left: i32 => lv_obj_set_style_pad_left,
        style_pad_right: i32 => lv_obj_set_style_pad_right,
        style_pad_row: i32 => lv_obj_set_style_pad_row,
        style_pad_column: i32 => lv_obj_set_style_pad_column,
        style_pad_gap: i32 => lv_obj_set_style_pad_gap,
        style_margin_top: i32 => lv_obj_set_style_margin_top,
        style_margin_bottom: i32 => lv_obj_set_style_margin_bottom,
        style_min_height: i32 => lv_obj_set_style_min_height,
        style_max_height: i32 => lv_obj_set_style_max_height,
        style_max_width: i32 => lv_obj_set_style_max_width,
        style_text_color: lv_color_t => lv_obj_set_style_text_color,
        style_text_opa: lv_opa_t => lv_obj_set_style_text_opa,
        style_text_align: lv_text_align_t => lv_obj_set_style_text_align,
        style_text_line_space: i32 => lv_obj_set_style_text_line_space,
        style_text_letter_space: i32 => lv_obj_set_style_text_letter_space,
        style_image_opa: lv_opa_t => lv_obj_set_style_image_opa,
        style_image_recolor: lv_color_t => lv_obj_set_style_image_recolor,
        style_image_recolor_opa: lv_opa_t => lv_obj_set_style_image_recolor_opa,
        style_opa: lv_opa_t => lv_obj_set_style_opa,
        style_translate_x: i32 => lv_obj_set_style_translate_x,
        style_translate_y: i32 => lv_obj_set_style_translate_y,
        style_arc_color: lv_color_t => lv_obj_set_style_arc_color,
        style_arc_width: i32 => lv_obj_set_style_arc_width,
        style_arc_opa: lv_opa_t => lv_obj_set_style_arc_opa,
        style_line_color: lv_color_t => lv_obj_set_style_line_color,
        style_line_width: i32 => lv_obj_set_style_line_width,
        style_bg_grad_color: lv_color_t => lv_obj_set_style_bg_grad_color,
        style_bg_grad_dir: lv_grad_dir_t => lv_obj_set_style_bg_grad_dir,
        style_anim_duration: u32 => lv_obj_set_style_anim_duration,
        style_width: i32 => lv_obj_set_style_width,
        style_height: i32 => lv_obj_set_style_height,
        style_transform_width: i32 => lv_obj_set_style_transform_width,
        style_transform_height: i32 => lv_obj_set_style_transform_height,
    }
    pub fn get_text_line_space(self, part: lv_part_t) -> i32 {
        unsafe { lv_obj_get_style_text_line_space(self.raw(), part) }
    }
    pub fn get_style_height(self, part: lv_part_t) -> i32 {
        unsafe { lv_obj_get_style_height(self.raw(), part) }
    }
    pub fn get_style_max_height(self, part: lv_part_t) -> i32 {
        unsafe { lv_obj_get_style_max_height(self.raw(), part) }
    }
    pub fn get_style_width(self, part: lv_part_t) -> i32 {
        unsafe { lv_obj_get_style_width(self.raw(), part) }
    }

    /// The usual reset of a container the pages build from scratch: no border,
    /// no shadow, no padding, no radius, not scrollable.
    pub fn bare(self) {
        self.style_border_width(0, 0);
        self.style_shadow_width(0, 0);
        self.style_pad_all(0, 0);
        self.style_radius(0, 0);
        self.scrollable(false);
    }

    // --- labels --------------------------------------------------------------

    pub fn text(self, s: &str) {
        with_cstr(s, |p| unsafe { lv_label_set_text(self.raw(), p) })
    }
    pub fn get_text(self) -> String {
        unsafe { from_cstr(lv_label_get_text(self.raw())) }
    }
    pub fn long_mode(self, m: lv_label_long_mode_t) {
        unsafe { lv_label_set_long_mode(self.raw(), m) }
    }

    // --- images --------------------------------------------------------------

    pub fn src(self, src: &dyn ImageSrc) {
        unsafe { lv_image_set_src(self.raw(), src.src_ptr()) }
    }
    pub fn src_raw(self, src: *const c_void) {
        unsafe { lv_image_set_src(self.raw(), src) }
    }
    pub fn inner_align(self, a: lv_image_align_t) {
        unsafe { lv_image_set_inner_align(self.raw(), a) }
    }
    pub fn image_scale(self, s: u32) {
        unsafe { lv_image_set_scale(self.raw(), s) }
    }
    /// A monochrome icon in `color`.
    pub fn tint(self, color: lv_color_t) {
        self.style_image_recolor(color, 0);
        self.style_image_recolor_opa(OPA_COVER, 0);
    }

    // --- bars and sliders ------------------------------------------------------

    pub fn bar_range(self, min: i32, max: i32) {
        unsafe { lv_bar_set_range(self.raw(), min, max) }
    }
    pub fn bar_value(self, v: i32, anim: bool) {
        unsafe { lv_bar_set_value(self.raw(), v, anim) }
    }
    pub fn slider_range(self, min: i32, max: i32) {
        unsafe { lv_slider_set_range(self.raw(), min, max) }
    }
    pub fn slider_value(self, v: i32, anim: bool) {
        unsafe { lv_slider_set_value(self.raw(), v, anim) }
    }
    pub fn get_slider_value(self) -> i32 {
        unsafe { lv_slider_get_value(self.raw()) }
    }

    // --- text areas ------------------------------------------------------------

    pub fn ta_text(self, s: &str) {
        with_cstr(s, |p| unsafe { lv_textarea_set_text(self.raw(), p) })
    }
    pub fn ta_get_text(self) -> String {
        unsafe { from_cstr(lv_textarea_get_text(self.raw())) }
    }
    pub fn ta_add_text(self, s: &str) {
        with_cstr(s, |p| unsafe { lv_textarea_add_text(self.raw(), p) })
    }
    pub fn ta_placeholder(self, s: &str) {
        with_cstr(s, |p| unsafe { lv_textarea_set_placeholder_text(self.raw(), p) })
    }
    pub fn ta_one_line(self, on: bool) {
        unsafe { lv_textarea_set_one_line(self.raw(), on) }
    }
    pub fn ta_password_mode(self, on: bool) {
        unsafe { lv_textarea_set_password_mode(self.raw(), on) }
    }
    pub fn ta_get_password_mode(self) -> bool {
        unsafe { lv_textarea_get_password_mode(self.raw()) }
    }
    pub fn ta_max_length(self, n: u32) {
        unsafe { lv_textarea_set_max_length(self.raw(), n) }
    }
    pub fn ta_delete_char(self) {
        unsafe { lv_textarea_delete_char(self.raw()) }
    }
    pub fn ta_cursor_pos(self) -> u32 {
        unsafe { lv_textarea_get_cursor_pos(self.raw()) }
    }

    // --- rollers ---------------------------------------------------------------

    pub fn roller_options(self, opts: &str, mode: lv_roller_mode_t) {
        with_cstr(opts, |p| unsafe { lv_roller_set_options(self.raw(), p, mode) })
    }
    pub fn roller_selected(self, i: u32, anim: bool) {
        unsafe { lv_roller_set_selected(self.raw(), i, anim) }
    }
    pub fn get_roller_selected(self) -> u32 {
        unsafe { lv_roller_get_selected(self.raw()) }
    }
    pub fn roller_visible_rows(self, n: u32) {
        unsafe { lv_roller_set_visible_row_count(self.raw(), n) }
    }
}
