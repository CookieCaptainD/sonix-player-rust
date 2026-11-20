/*
 * What bindgen reads for the LVGL bindings (sonix_ffi::lvgl): the public API
 * and the private headers the interface reaches into, as the C GUI does.
 */

#include "lvgl.h"
#include "src/misc/cache/instance/lv_image_cache.h"
#include "src/display/lv_display_private.h"
#include "src/misc/lv_timer_private.h"
#include "src/misc/lv_event_private.h"
#include "src/core/lv_obj_event_private.h"
#include "src/core/lv_obj_scroll_private.h"
#include "src/core/lv_obj_private.h"
#include "src/widgets/roller/lv_roller_private.h"
#include "src/misc/lv_text_ap.h"

/* Constants bindgen cannot see by name -- anonymous enums and macros -- under
 * a name it can, with the value clang works out. */
enum sonix_lv_const {
	SONIX_LV_OPA_TRANSP = LV_OPA_TRANSP,
	SONIX_LV_OPA_10 = LV_OPA_10,
	SONIX_LV_OPA_20 = LV_OPA_20,
	SONIX_LV_OPA_30 = LV_OPA_30,
	SONIX_LV_OPA_40 = LV_OPA_40,
	SONIX_LV_OPA_50 = LV_OPA_50,
	SONIX_LV_OPA_60 = LV_OPA_60,
	SONIX_LV_OPA_70 = LV_OPA_70,
	SONIX_LV_OPA_80 = LV_OPA_80,
	SONIX_LV_OPA_90 = LV_OPA_90,
	SONIX_LV_OPA_COVER = LV_OPA_COVER,
	SONIX_LV_SIZE_CONTENT = LV_SIZE_CONTENT,
	SONIX_LV_STYLE_BG_COLOR = LV_STYLE_BG_COLOR,
	SONIX_LV_STYLE_BG_IMAGE_OPA = LV_STYLE_BG_IMAGE_OPA,
	SONIX_LV_STYLE_BG_OPA = LV_STYLE_BG_OPA,
	SONIX_LV_STYLE_BLUR_BACKDROP = LV_STYLE_BLUR_BACKDROP,
	SONIX_LV_STYLE_BLUR_QUALITY = LV_STYLE_BLUR_QUALITY,
	SONIX_LV_STYLE_BLUR_RADIUS = LV_STYLE_BLUR_RADIUS,
	SONIX_LV_STYLE_IMAGE_RECOLOR = LV_STYLE_IMAGE_RECOLOR,
	SONIX_LV_STYLE_IMAGE_RECOLOR_OPA = LV_STYLE_IMAGE_RECOLOR_OPA,
	SONIX_LV_STYLE_OPA = LV_STYLE_OPA,
	SONIX_LV_STYLE_PROP_ANY = LV_STYLE_PROP_ANY,
	SONIX_LV_STYLE_TEXT_COLOR = LV_STYLE_TEXT_COLOR,
	SONIX_LV_STYLE_TEXT_OPA = LV_STYLE_TEXT_OPA,
	SONIX_LV_STYLE_TRANSLATE_X = LV_STYLE_TRANSLATE_X,
	SONIX_LV_STYLE_TRANSFORM_WIDTH = LV_STYLE_TRANSFORM_WIDTH,
	SONIX_LV_STYLE_TRANSFORM_HEIGHT = LV_STYLE_TRANSFORM_HEIGHT,
};

/* csrc/lvgl_glue.c */
int sonix_lvgl_version(void);
extern lv_font_t font_ui_14, font_ui_16, font_ui_18, font_ui_20, font_ui_20_bold,
	font_ui_22, font_ui_22_bold, font_ui_24, font_ui_24_bold, font_ui_26, font_ui_28,
	font_ui_32, font_ui_36_bold, font_ui_64_bold, font_ui_72;
