/*
 * dr_mp3 and dr_flac, which the C player compiles inside decode.c, with the
 * options decode.c sets.
 */

#define DR_MP3_IMPLEMENTATION
#include "src/system/decode/dr_mp3.h"

// The tag reader skips FLAC pictures and the album art reader finds them on
// its own, so dr_flac must not copy every PICTURE block into memory.
#define DR_FLAC_NO_PICTURE_METADATA_MALLOC
#define DR_FLAC_IMPLEMENTATION
#include "src/system/decode/dr_flac.h"
