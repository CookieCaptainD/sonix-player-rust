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

// --- shims for the Rust ports, so they need no struct layouts of their own ---

// miniz's streaming inflater (png_scaled.c): a heap decompressor and one call.
void *sonix_tinfl_new(void) {
	tinfl_decompressor *d = malloc(sizeof(tinfl_decompressor));
	if (d) {
		tinfl_init(d);
	}
	return d;
}

void sonix_tinfl_free(void *d) { free(d); }

int sonix_tinfl_decompress(void *d, const uint8_t *in, size_t *in_bytes, uint8_t *out_start, uint8_t *out_next,
						   size_t *out_bytes, int flags) {
	return (int)tinfl_decompress((tinfl_decompressor *)d, in, in_bytes, out_start, out_next, out_bytes,
								 (mz_uint32)flags);
}

// TJpgDec (jpeg_scaled.c): prepare to learn the size, then decode at a
// reduction of 1/2^scale into RGB888. The handle owns the pool and the input.
typedef struct {
	JDEC jd;
	void *pool;
	const uint8_t *data;
	size_t size, pos;
	uint8_t *out;
	int out_w, out_h;
} sonix_jpeg_t;

static size_t sonix_jpeg_in(JDEC *jd, uint8_t *buf, size_t len) {
	sonix_jpeg_t *s = jd->device;
	size_t left = s->size - s->pos;
	if (len > left) {
		len = left;
	}
	if (buf) {
		memcpy(buf, s->data + s->pos, len);
	}
	s->pos += len;
	return len;
}

// The vendored TJpgDec emits B,G,R (patched for LVGL): turned back into RGB.
static int sonix_jpeg_out(JDEC *jd, void *bitmap, JRECT *rect) {
	sonix_jpeg_t *s = jd->device;
	int rw = rect->right - rect->left + 1, rh = rect->bottom - rect->top + 1;
	const uint8_t *src = bitmap;
	for (int y = 0; y < rh; y++) {
		int oy = rect->top + y;
		if (oy >= s->out_h) {
			break;
		}
		int cw = rw;
		if (rect->left + cw > s->out_w) {
			cw = s->out_w - rect->left;
		}
		const uint8_t *p = src + (size_t)y * rw * 3;
		uint8_t *d = s->out + ((size_t)oy * s->out_w + rect->left) * 3;
		for (int x = 0; x < cw; x++, p += 3, d += 3) {
			d[0] = p[2];
			d[1] = p[1];
			d[2] = p[0];
		}
	}
	return 1;
}

void *sonix_jpeg_open(const uint8_t *data, size_t size, int *w, int *h) {
	sonix_jpeg_t *s = calloc(1, sizeof(*s));
	if (!s) {
		return NULL;
	}
	s->pool = malloc(8192); // ~3.1 KB minimum, doubled for 4:2:0
	s->data = data;
	s->size = size;
	if (!s->pool || sonix_jd_prepare(&s->jd, sonix_jpeg_in, s->pool, 8192, s) != JDR_OK) {
		free(s->pool);
		free(s);
		return NULL; // progressive, broken, or not a JPEG
	}
	*w = s->jd.width;
	*h = s->jd.height;
	return s;
}

int sonix_jpeg_decode(void *handle, int scale, uint8_t *out, int out_w, int out_h) {
	sonix_jpeg_t *s = handle;
	s->out = out;
	s->out_w = out_w;
	s->out_h = out_h;
	return sonix_jd_decomp(&s->jd, sonix_jpeg_out, (uint8_t)scale) == JDR_OK;
}

void sonix_jpeg_close(void *handle) {
	sonix_jpeg_t *s = handle;
	if (s) {
		free(s->pool);
		free(s);
	}
}

// stb_image_write (art_shrink.c), memory only. Not static: the Rust side calls
// stbi_write_*_to_func.
#define STBI_WRITE_NO_STDIO
#define STB_IMAGE_WRITE_IMPLEMENTATION
#include "src/system/image/stb_image_write.h"
