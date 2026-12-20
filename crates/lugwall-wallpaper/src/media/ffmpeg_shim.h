#ifndef LUGWALL_FFMPEG_SHIM_H
#define LUGWALL_FFMPEG_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LwMedia LwMedia;

typedef struct LwMediaInfo {
    int width;
    int height;
    int64_t duration_us;
} LwMediaInfo;

/* Open an input and prepare its best video stream for native decoding. */
LwMedia *lw_media_open(const char *path, char *err, size_t err_len);

/* Fill dimensions and duration for an opened input. */
int lw_media_info(const LwMedia *media, LwMediaInfo *out);

/*
 * Decode the next frame into `dst` as packed BGRA (width * height * 4 bytes).
 * Returns 1 when a frame was written, 0 at end of stream, negative on error.
 * `pts_us` is normalized so the first decoded frame is at 0 and is monotonic
 * across calls; `duration_us` is a best-effort frame duration.
 */
int lw_media_next_frame(LwMedia *media, uint8_t *dst, size_t dst_len,
                        int64_t *pts_us, int64_t *duration_us);

/* Seek back to the start for looping. Returns 0 on success. */
int lw_media_rewind(LwMedia *media);

/* Last decoder error message. */
const char *lw_media_error(const LwMedia *media);

void lw_media_close(LwMedia *media);

#ifdef __cplusplus
}
#endif

#endif
