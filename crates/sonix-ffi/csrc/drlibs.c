/*
 * dr_mp3 and dr_flac, which the C player compiles inside decode.c, with the
 * options decode.c sets -- and the little glue the Rust decoder needs from
 * them without restating their structures: dr_mp3's state lives on the heap
 * behind a pointer, the fields the decoder reads come out through accessors,
 * and the frame-header helpers dr_mp3 keeps static are exported under
 * sonix_ names.
 */

#define DR_MP3_IMPLEMENTATION
#include "src/system/decode/dr_mp3.h"

// The tag reader skips FLAC pictures and the album art reader finds them on
// its own, so dr_flac must not copy every PICTURE block into memory.
#define DR_FLAC_NO_PICTURE_METADATA_MALLOC
#define DR_FLAC_IMPLEMENTATION
#include "src/system/decode/dr_flac.h"

#include "src/system/decode/stb_vorbis_decl.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/types.h>

/* ---- dr_mp3 ------------------------------------------------------------ */

/* minimp3's frame decoder alone (the radio: no file, no seeking, no length),
   its state on the heap. */
drmp3dec *sonix_mp3dec_new(void) {
	drmp3dec *d = malloc(sizeof(*d));
	if (d) {
		drmp3dec_init(d);
	}
	return d;
}

void sonix_mp3dec_free(drmp3dec *d) { free(d); }

/* One frame from `data`: the samples per channel it produced (0 for a skipped
   one), with the bytes it consumed and the format beside. `pcm` holds
   DRMP3_MAX_SAMPLES_PER_FRAME shorts. */
int sonix_mp3dec_decode(drmp3dec *d, const uint8_t *data, int len, short *pcm, int *frame_bytes, int *rate,
						int *channels, int *bitrate_kbps) {
	drmp3dec_frame_info info;
	int frames = drmp3dec_decode_frame(d, data, len, pcm, &info);
	*frame_bytes = info.frame_bytes;
	*rate = info.sample_rate;
	*channels = info.channels;
	*bitrate_kbps = info.bitrate_kbps;
	return frames;
}

// dr_mp3's state is 32 KB: on the heap, behind a pointer, as decode.c holds it.
drmp3 *sonix_drmp3_open_file(const char *path) {
	drmp3 *mp3 = malloc(sizeof(*mp3));
	if (mp3 && !drmp3_init_file(mp3, path, NULL)) {
		free(mp3);
		mp3 = NULL;
	}
	return mp3;
}

drmp3 *sonix_drmp3_open(drmp3_read_proc on_read, drmp3_seek_proc on_seek, drmp3_tell_proc on_tell, void *user) {
	drmp3 *mp3 = malloc(sizeof(*mp3));
	if (mp3 && !drmp3_init(mp3, on_read, on_seek, on_tell, NULL, user, NULL)) {
		free(mp3);
		mp3 = NULL;
	}
	return mp3;
}

void sonix_drmp3_close(drmp3 *mp3) {
	if (mp3) {
		drmp3_uninit(mp3);
		free(mp3);
	}
}

typedef struct {
	uint32_t channels;
	uint32_t sample_rate;
	uint64_t total_pcm_frames; // UINT64_MAX when unknown
	uint64_t stream_start;	   // past ID3v2 and the Xing/Info frame
	uint32_t delay;			   // the encoder's priming, in PCM frames
	uint32_t is_vbr;
} sonix_mp3_info;

void sonix_drmp3_info(const drmp3 *mp3, sonix_mp3_info *out) {
	out->channels = mp3->channels;
	out->sample_rate = mp3->sampleRate;
	out->total_pcm_frames = mp3->totalPCMFrameCount;
	out->stream_start = mp3->streamStartOffset;
	out->delay = mp3->delayInPCMFrames;
	out->is_vbr = mp3->isVBR ? 1 : 0;
}

// The frame-header helpers, static in dr_mp3.
int sonix_mp3_hdr_valid(const uint8_t *h) { return drmp3_hdr_valid(h); }
int sonix_mp3_hdr_compare(const uint8_t *a, const uint8_t *b) { return drmp3_hdr_compare(a, b); }
int sonix_mp3_hdr_frame_bytes(const uint8_t *h) { return drmp3_hdr_frame_bytes(h, 0) + drmp3_hdr_padding(h); }
unsigned sonix_mp3_hdr_frame_samples(const uint8_t *h) { return drmp3_hdr_frame_samples(h); }
unsigned sonix_mp3_hdr_bitrate_kbps(const uint8_t *h) { return drmp3_hdr_bitrate_kbps(h); }
unsigned sonix_mp3_hdr_sample_rate_hz(const uint8_t *h) { return drmp3_hdr_sample_rate_hz(h); }

/* ---- dr_flac ----------------------------------------------------------- */

typedef struct {
	uint32_t channels;
	uint32_t sample_rate;
	uint32_t bits;
	uint64_t total_pcm_frames;
} sonix_flac_info;

void sonix_drflac_info(const drflac *f, sonix_flac_info *out) {
	out->channels = f->channels;
	out->sample_rate = f->sampleRate;
	out->bits = f->bitsPerSample;
	out->total_pcm_frames = f->totalPCMFrameCount;
}

/* A VORBIS_COMMENT block's raw body, for a metadata callback in Rust: 1 with
   the pointer and size when `m` is one, 0 otherwise. */
int sonix_drflac_meta_vorbis(const drflac_metadata *m, const void **data, uint32_t *size) {
	if (!m || m->type != DRFLAC_METADATA_BLOCK_TYPE_VORBIS_COMMENT || !m->pRawData) {
		return 0;
	}
	*data = m->pRawData;
	*size = m->rawDataSize;
	return 1;
}

/* ---- stb_vorbis -------------------------------------------------------- */

// Opens from `offset` (past an ID3v2 tag a tagger that knows only MP3 put in
// front), the FILE handed to stb_vorbis to close.
stb_vorbis *sonix_vorbis_open(const char *path, int64_t offset, int *channels, unsigned *rate, unsigned *frames) {
	FILE *f = fopen(path, "rb");
	if (!f) {
		return NULL;
	}
	if (fseeko(f, (off_t)offset, SEEK_SET) != 0) {
		fclose(f);
		return NULL;
	}
	int error = 0;
	stb_vorbis *v = stb_vorbis_open_file(f, 1, &error, NULL);
	if (!v) {
		return NULL; // stb_vorbis closed the file on failure
	}
	stb_vorbis_info info = stb_vorbis_get_info(v);
	*channels = info.channels;
	*rate = info.sample_rate;
	*frames = stb_vorbis_stream_length_in_samples(v);
	return v;
}
