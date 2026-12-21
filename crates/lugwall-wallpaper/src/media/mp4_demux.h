#ifndef LUGWALL_MP4_DEMUX_H
#define LUGWALL_MP4_DEMUX_H

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

enum LwMp4Codec {
    LW_MP4_CODEC_UNKNOWN = 0,
    LW_MP4_CODEC_H264 = 1,
    LW_MP4_CODEC_HEVC = 2,
    LW_MP4_CODEC_MPEG4 = 3,
};

typedef struct LwMp4Sample {
    uint64_t offset;
    uint32_t size;
    int64_t pts_ticks;
    int64_t dts_ticks;
    int64_t duration_ticks;
    int key;
} LwMp4Sample;

typedef struct LwMp4 {
    FILE *fp;
    uint64_t file_size;
    uint32_t timescale;
    int width;
    int height;
    int codec;
    uint8_t *extradata;
    size_t extradata_size;
    int64_t duration_ticks;
    LwMp4Sample *samples;
    size_t sample_count;
    size_t sample_index;
} LwMp4;

/* Open and index an ISO BMFF (MP4/MOV/M4V) file without libavformat. */
int lw_mp4_open(const char *path, LwMp4 *out, char *err, size_t err_len);

/* Read one sample's encoded bytes. Caller provides a buffer >= sample->size. */
int lw_mp4_read_sample(LwMp4 *mp4, const LwMp4Sample *sample, uint8_t *dst);

void lw_mp4_close(LwMp4 *mp4);

#endif
