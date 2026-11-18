/*
 * What the Rust side needs from LVGL that is not a function of its own.
 */

#include "lvgl.h"

/*
 * The storage of the interface fonts (src/gui/fonts/fonts.c).
 *
 * lv_conf.h makes LVGL itself refer to font_ui_14 (LV_FONT_DEFAULT), so the
 * objects have to exist wherever LVGL is linked. They are defined here, in C,
 * because their size is lv_font_t's; the GUI port fills them in at startup
 * (fonts_init) through their addresses. Keep the list in step with fonts.c.
 */
lv_font_t font_ui_14;
lv_font_t font_ui_16;
lv_font_t font_ui_18;
lv_font_t font_ui_20;
lv_font_t font_ui_20_bold;
lv_font_t font_ui_22;
lv_font_t font_ui_22_bold;
lv_font_t font_ui_24;
lv_font_t font_ui_24_bold;
lv_font_t font_ui_26;
lv_font_t font_ui_28;
lv_font_t font_ui_32;
lv_font_t font_ui_36_bold;
lv_font_t font_ui_64_bold;
lv_font_t font_ui_72;

/* The version LVGL was compiled as, major * 10000 + minor * 100 + patch: the
 * LVGL_VERSION_* macros have no function behind them. */
int sonix_lvgl_version(void) {
	return LVGL_VERSION_MAJOR * 10000 + LVGL_VERSION_MINOR * 100 + LVGL_VERSION_PATCH;
}
