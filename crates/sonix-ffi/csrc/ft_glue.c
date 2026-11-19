// A flat face on FreeType for the Rust side: FT_FaceRec and its glyph slot
// are too deep to mirror, so a glyph comes back as a plain struct.
#include <ft2build.h>
#include FT_FREETYPE_H
#include <stdlib.h>

typedef struct {
	int advance; // pixels
	int left, top;
	int width, rows, pitch;
	int gray; // FT_PIXEL_MODE_GRAY
	const unsigned char *buffer;
} sonix_ft_glyph_t;

typedef struct {
	FT_Library lib;
	FT_Face face;
} sonix_ft_t;

void *sonix_ft_open(const char *path) {
	sonix_ft_t *f = calloc(1, sizeof(*f));
	if (!f) {
		return NULL;
	}
	if (FT_Init_FreeType(&f->lib) != 0) {
		free(f);
		return NULL;
	}
	if (FT_New_Face(f->lib, path, 0, &f->face) != 0) {
		FT_Done_FreeType(f->lib);
		free(f);
		return NULL;
	}
	return f;
}

int sonix_ft_size(void *h, int px) {
	sonix_ft_t *f = h;
	return f && FT_Set_Pixel_Sizes(f->face, 0, (FT_UInt)px) == 0;
}

int sonix_ft_glyph(void *h, unsigned ch, int render, sonix_ft_glyph_t *out) {
	sonix_ft_t *f = h;
	if (!f || FT_Load_Char(f->face, ch, render ? FT_LOAD_RENDER : FT_LOAD_DEFAULT) != 0) {
		return 0;
	}
	FT_GlyphSlot g = f->face->glyph;
	out->advance = (int)(g->advance.x >> 6);
	out->left = g->bitmap_left;
	out->top = g->bitmap_top;
	out->width = (int)g->bitmap.width;
	out->rows = (int)g->bitmap.rows;
	out->pitch = g->bitmap.pitch;
	out->gray = g->bitmap.pixel_mode == FT_PIXEL_MODE_GRAY;
	out->buffer = g->bitmap.buffer;
	return 1;
}

void sonix_ft_close(void *h) {
	sonix_ft_t *f = h;
	if (f) {
		FT_Done_Face(f->face);
		FT_Done_FreeType(f->lib);
		free(f);
	}
}
