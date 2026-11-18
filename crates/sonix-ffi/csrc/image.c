/*
 * The image libraries that the C player includes into its own sources
 * (png_scaled.c, jpeg_scaled.c, art_shrink.c), compiled here on their own so
 * that the Rust ports of those files can call them.
 *
 * The options are the ones those C files set before the include.
 */

#include <stdlib.h>
#include <string.h>

// miniz's inflater (png_scaled.c).
#include "src/system/image/miniz/tinfl_impl.inc"

// TJpgDec under the player's own names (jpeg_scaled.c), so that nothing else
// linked in with a jd_* of its own can collide.
#define jd_prepare sonix_jd_prepare
#define jd_decomp sonix_jd_decomp
#define jd_mcu_load sonix_jd_mcu_load
#define jd_mcu_output sonix_jd_mcu_output
#define jd_restart sonix_jd_restart
#include "src/system/image/tjpgd/tjpgd_impl.inc"

// stb_image_write (art_shrink.c), memory only. Not static: the Rust side calls
// stbi_write_*_to_func.
#define STBI_WRITE_NO_STDIO
#define STB_IMAGE_WRITE_IMPLEMENTATION
#include "src/system/image/stb_image_write.h"
