#define _FILE_OFFSET_BITS 64
#include "mp4_demux.h"

#include <errno.h>
#include <limits.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static void fail(char *err, size_t err_len, const char *fmt, ...) {
    if (!err || err_len == 0) {
        return;
    }
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(err, err_len, fmt, ap);
    va_end(ap);
}

static uint32_t be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}

static uint64_t be64(const uint8_t *p) {
    return ((uint64_t)be32(p) << 32) | (uint64_t)be32(p + 4);
}

static uint32_t fourcc(const char *s) {
    return ((uint32_t)(uint8_t)s[0] << 24) | ((uint32_t)(uint8_t)s[1] << 16) |
           ((uint32_t)(uint8_t)s[2] << 8) | (uint32_t)(uint8_t)s[3];
}

typedef struct {
    const uint8_t *data;
    size_t len;
    size_t pos;
} Reader;

typedef struct {
    uint32_t type;
    size_t offset; /* relative to parent payload */
    size_t size;
    const uint8_t *payload;
    size_t payload_len;
} Box;

static int next_box(Reader *r, Box *out) {
    if (r->pos + 8 > r->len) {
        return 0;
    }
    const uint8_t *h = r->data + r->pos;
    uint64_t size = be32(h);
    uint32_t type = be32(h + 4);
    size_t header = 8;
    if (size == 1) {
        if (r->pos + 16 > r->len) {
            return 0;
        }
        size = be64(h + 8);
        header = 16;
    } else if (size == 0) {
        size = (uint64_t)(r->len - r->pos);
    }
    if (size < header || size > (uint64_t)(r->len - r->pos)) {
        return 0;
    }
    out->type = type;
    out->offset = r->pos;
    out->size = (size_t)size;
    out->payload = r->data + r->pos + header;
    out->payload_len = (size_t)size - header;
    r->pos += (size_t)size;
    return 1;
}

typedef struct {
    uint32_t count;
    uint32_t delta;
} SttsEntry;

typedef struct {
    uint32_t count;
    int32_t offset;
} CttsEntry;

typedef struct {
    uint32_t first_chunk;
    uint32_t samples_per_chunk;
} StscEntry;

typedef struct {
    int width;
    int height;
    int codec;
    uint8_t *extradata;
    size_t extradata_size;

    SttsEntry *stts;
    size_t stts_count;
    size_t stts_cap;

    CttsEntry *ctts;
    size_t ctts_count;
    size_t ctts_cap;

    uint32_t *sync;
    size_t sync_count;
    size_t sync_cap;

    StscEntry *stsc;
    size_t stsc_count;
    size_t stsc_cap;

    uint32_t *sample_sizes;
    size_t sample_sizes_count;
    size_t sample_sizes_cap;
    uint32_t fixed_size;
    uint32_t sample_count;
    int have_stsz;

    uint64_t *chunk_offsets;
    size_t chunk_count;
    size_t chunk_cap;
} Tables;

static void tables_free(Tables *t) {
    free(t->extradata);
    free(t->stts);
    free(t->ctts);
    free(t->sync);
    free(t->stsc);
    free(t->sample_sizes);
    free(t->chunk_offsets);
    memset(t, 0, sizeof(*t));
}

#define PUSH_GROW(base, count, cap, type, value, ok)                           \
    do {                                                                       \
        if ((count) >= (cap)) {                                                \
            size_t next_cap = (cap) ? (cap) * 2 : 8;                           \
            if (next_cap > SIZE_MAX / sizeof(type)) {                         \
                (ok) = 0;                                                      \
                break;                                                         \
            }                                                                  \
            type *grown = realloc((base), next_cap * sizeof(type));            \
            if (!grown) {                                                      \
                (ok) = 0;                                                      \
                break;                                                         \
            }                                                                  \
            (base) = grown;                                                    \
            (cap) = next_cap;                                                  \
        }                                                                      \
        (base)[(count)++] = (value);                                           \
    } while (0)

static int parse_descriptor(const uint8_t *p, size_t len, const uint8_t **dsi,
                            size_t *dsi_len) {
    size_t pos = 0;
    while (pos + 2 <= len) {
        uint8_t tag = p[pos++];
        uint32_t l = 0;
        int bytes = 0;
        while (pos < len && bytes < 4) {
            uint8_t v = p[pos++];
            l = (l << 7) | (v & 0x7f);
            bytes++;
            if (!(v & 0x80)) {
                break;
            }
        }
        if (l > len - pos) {
            return 0;
        }
        const uint8_t *d = p + pos;
        size_t dl = l;
        if (tag == 5) {
            *dsi = d;
            *dsi_len = dl;
            return 1;
        }
        if (tag == 3 && dl >= 3) {
            uint8_t flags = d[2];
            size_t off = 3;
            if (flags & 0x80) {
                off += 2;
            }
            if (flags & 0x40) {
                if (off >= dl) {
                    return 0;
                }
                off += 1 + d[off];
            }
            if (flags & 0x20) {
                off += 2;
            }
            if (off <= dl && parse_descriptor(d + off, dl - off, dsi, dsi_len)) {
                return 1;
            }
        } else if (tag == 4 && dl > 13) {
            if (parse_descriptor(d + 13, dl - 13, dsi, dsi_len)) {
                return 1;
            }
        }
        pos += l;
    }
    return 0;
}

static int set_extradata(Tables *t, const uint8_t *src, size_t len) {
    if (t->extradata) {
        return 1;
    }
    uint8_t *copy = malloc(len ? len : 1);
    if (!copy) {
        return 0;
    }
    if (len) {
        memcpy(copy, src, len);
    }
    t->extradata = copy;
    t->extradata_size = len;
    return 1;
}

static int parse_stsd(const uint8_t *p, size_t len, Tables *t) {
    if (len < 8) {
        return 0;
    }
    uint32_t entries = be32(p + 4);
    if (entries < 1) {
        return 0;
    }
    Reader r = {p + 8, len - 8, 0};
    Box entry;
    if (!next_box(&r, &entry)) {
        return 0;
    }
    if (entry.payload_len < 78) {
        return 0;
    }
    const uint8_t *e = entry.payload;
    t->width = ((int)e[24] << 8) | e[25];
    t->height = ((int)e[26] << 8) | e[27];
    if (t->width <= 0 || t->height <= 0) {
        return 0;
    }
    if (entry.type == fourcc("avc1") || entry.type == fourcc("avc2") ||
        entry.type == fourcc("avc3") || entry.type == fourcc("avc4")) {
        t->codec = LW_MP4_CODEC_H264;
    } else if (entry.type == fourcc("hvc1") || entry.type == fourcc("hev1")) {
        t->codec = LW_MP4_CODEC_HEVC;
    } else if (entry.type == fourcc("mp4v")) {
        t->codec = LW_MP4_CODEC_MPEG4;
    } else {
        return 0;
    }
    Reader children = {e + 78, entry.payload_len - 78, 0};
    Box child;
    while (next_box(&children, &child)) {
        if (child.type == fourcc("avcC") && t->codec == LW_MP4_CODEC_H264) {
            if (!set_extradata(t, child.payload, child.payload_len)) {
                return 0;
            }
        } else if (child.type == fourcc("hvcC") && t->codec == LW_MP4_CODEC_HEVC) {
            if (!set_extradata(t, child.payload, child.payload_len)) {
                return 0;
            }
        } else if (child.type == fourcc("esds") && t->codec == LW_MP4_CODEC_MPEG4) {
            if (child.payload_len > 4) {
                const uint8_t *dsi = NULL;
                size_t dsi_len = 0;
                if (parse_descriptor(child.payload + 4, child.payload_len - 4, &dsi,
                                     &dsi_len) &&
                    dsi && dsi_len > 0) {
                    if (!set_extradata(t, dsi, dsi_len)) {
                        return 0;
                    }
                }
            }
        }
    }
    return 1;
}

static int parse_stbl(const uint8_t *p, size_t len, Tables *t) {
    Reader r = {p, len, 0};
    Box box;
    while (next_box(&r, &box)) {
        const uint8_t *b = box.payload;
        size_t n = box.payload_len;
        if (box.type == fourcc("stsd")) {
            if (!parse_stsd(b, n, t)) {
                return 0;
            }
        } else if (box.type == fourcc("stts")) {
            if (n < 8) {
                return 0;
            }
            uint32_t count = be32(b + 4);
            if (count > (n - 8) / 8) {
                return 0;
            }
            for (uint32_t i = 0; i < count; i++) {
                SttsEntry e = {be32(b + 8 + i * 8), be32(b + 12 + i * 8)};
                int ok = 1;
                PUSH_GROW(t->stts, t->stts_count, t->stts_cap, SttsEntry, e, ok);
                if (!ok) {
                    return 0;
                }
            }
        } else if (box.type == fourcc("ctts")) {
            if (n < 8) {
                return 0;
            }
            int signed_offsets = b[0] == 1;
            uint32_t count = be32(b + 4);
            if (count > (n - 8) / 8) {
                return 0;
            }
            for (uint32_t i = 0; i < count; i++) {
                uint32_t raw = be32(b + 12 + i * 8);
                int32_t offset =
                    signed_offsets ? (int32_t)raw : (raw > INT32_MAX ? INT32_MAX : (int32_t)raw);
                CttsEntry e = {be32(b + 8 + i * 8), offset};
                int ok = 1;
                PUSH_GROW(t->ctts, t->ctts_count, t->ctts_cap, CttsEntry, e, ok);
                if (!ok) {
                    return 0;
                }
            }
        } else if (box.type == fourcc("stss")) {
            if (n < 8) {
                return 0;
            }
            uint32_t count = be32(b + 4);
            if (count > (n - 8) / 4) {
                return 0;
            }
            for (uint32_t i = 0; i < count; i++) {
                uint32_t sample = be32(b + 8 + i * 4);
                int ok = 1;
                PUSH_GROW(t->sync, t->sync_count, t->sync_cap, uint32_t, sample, ok);
                if (!ok) {
                    return 0;
                }
            }
        } else if (box.type == fourcc("stsc")) {
            if (n < 8) {
                return 0;
            }
            uint32_t count = be32(b + 4);
            if (count > (n - 8) / 12) {
                return 0;
            }
            for (uint32_t i = 0; i < count; i++) {
                StscEntry e = {be32(b + 8 + i * 12), be32(b + 12 + i * 12)};
                int ok = 1;
                PUSH_GROW(t->stsc, t->stsc_count, t->stsc_cap, StscEntry, e, ok);
                if (!ok) {
                    return 0;
                }
            }
        } else if (box.type == fourcc("stsz")) {
            if (n < 12) {
                return 0;
            }
            t->fixed_size = be32(b + 4);
            t->sample_count = be32(b + 8);
            t->have_stsz = 1;
            if (t->fixed_size == 0) {
                if (t->sample_count > (n - 12) / 4) {
                    return 0;
                }
                for (uint32_t i = 0; i < t->sample_count; i++) {
                    uint32_t s = be32(b + 12 + i * 4);
                    int ok = 1;
                    PUSH_GROW(t->sample_sizes, t->sample_sizes_count,
                              t->sample_sizes_cap, uint32_t, s, ok);
                    if (!ok) {
                        return 0;
                    }
                }
            }
        } else if (box.type == fourcc("stco") || box.type == fourcc("co64")) {
            if (n < 8) {
                return 0;
            }
            uint32_t count = be32(b + 4);
            size_t width = box.type == fourcc("co64") ? 8 : 4;
            if (count > (n - 8) / width) {
                return 0;
            }
            for (uint32_t i = 0; i < count; i++) {
                uint64_t off = width == 8 ? be64(b + 8 + i * 8) : be32(b + 8 + i * 4);
                int ok = 1;
                PUSH_GROW(t->chunk_offsets, t->chunk_count, t->chunk_cap,
                          uint64_t, off, ok);
                if (!ok) {
                    return 0;
                }
            }
        }
    }
    return 1;
}

static int parse_minf(const uint8_t *p, size_t len, Tables *t) {
    Reader r = {p, len, 0};
    Box box;
    while (next_box(&r, &box)) {
        if (box.type == fourcc("stbl")) {
            return parse_stbl(box.payload, box.payload_len, t);
        }
    }
    return 0;
}

static int parse_mdia(const uint8_t *p, size_t len, Tables *t, uint32_t *timescale,
                      uint64_t *duration_ticks, uint32_t *handler) {
    Reader r = {p, len, 0};
    Box box;
    int have_minf = 0;
    int minf_ok = 0;
    while (next_box(&r, &box)) {
        const uint8_t *b = box.payload;
        size_t n = box.payload_len;
        if (box.type == fourcc("mdhd")) {
            if (n < 20) {
                return 0;
            }
            if (b[0] == 1) {
                if (n < 32) {
                    return 0;
                }
                *timescale = be32(b + 20);
                *duration_ticks = be64(b + 24);
            } else {
                *timescale = be32(b + 12);
                *duration_ticks = be32(b + 16);
            }
        } else if (box.type == fourcc("hdlr")) {
            if (n >= 12) {
                *handler = be32(b + 8);
            }
        } else if (box.type == fourcc("minf")) {
            have_minf = 1;
            minf_ok = parse_minf(b, n, t);
        }
    }
    return have_minf && minf_ok;
}

static int parse_trak(const uint8_t *p, size_t len, Tables *t, uint32_t *timescale,
                      uint64_t *duration_ticks, uint32_t *handler) {
    Reader r = {p, len, 0};
    Box box;
    int found_mdia = 0;
    int mdia_ok = 0;
    while (next_box(&r, &box)) {
        if (box.type == fourcc("mdia")) {
            found_mdia = 1;
            if (!parse_mdia(box.payload, box.payload_len, t, timescale, duration_ticks,
                            handler)) {
                return 0;
            }
            mdia_ok = 1;
        }
    }
    return found_mdia && mdia_ok;
}

static int build_samples(LwMp4 *mp4, Tables *t, uint64_t duration_ticks,
                         char *err, size_t err_len) {
    if (!t->have_stsz || t->sample_count == 0) {
        fail(err, err_len, "MP4 track has no samples");
        return 0;
    }
    if (t->stts_count == 0 || t->stsc_count == 0 || t->chunk_count == 0) {
        fail(err, err_len, "MP4 track is missing sample tables");
        return 0;
    }
    size_t n = t->sample_count;
    int64_t *dts = calloc(n, sizeof(*dts));
    int64_t *dur = calloc(n, sizeof(*dur));
    int64_t *pts_off = calloc(n, sizeof(*pts_off));
    uint8_t *key = malloc(n);
    LwMp4Sample *samples = calloc(n, sizeof(*samples));
    if (!dts || !dur || !pts_off || !key || !samples) {
        free(dts);
        free(dur);
        free(pts_off);
        free(key);
        free(samples);
        fail(err, err_len, "out of memory indexing MP4");
        return 0;
    }
    memset(key, 1, n);

    size_t idx = 0;
    int64_t clock = 0;
    for (size_t i = 0; i < t->stts_count && idx < n; i++) {
        for (uint32_t j = 0; j < t->stts[i].count && idx < n; j++, idx++) {
            dts[idx] = clock;
            dur[idx] = t->stts[i].delta;
            clock += t->stts[i].delta;
        }
    }
    if (idx != n) {
        fail(err, err_len, "MP4 timing table does not cover all samples");
        goto fail;
    }
    idx = 0;
    for (size_t i = 0; i < t->ctts_count && idx < n; i++) {
        for (uint32_t j = 0; j < t->ctts[i].count && idx < n; j++, idx++) {
            pts_off[idx] = t->ctts[i].offset;
        }
    }
    if (t->sync_count > 0) {
        memset(key, 0, n);
        for (size_t i = 0; i < t->sync_count; i++) {
            uint32_t sample = t->sync[i];
            if (sample >= 1 && sample <= n) {
                key[sample - 1] = 1;
            }
        }
    }

    size_t sample_idx = 0;
    size_t stsc_idx = 0;
    for (size_t chunk = 0; chunk < t->chunk_count && sample_idx < n; chunk++) {
        while (stsc_idx + 1 < t->stsc_count &&
               t->stsc[stsc_idx + 1].first_chunk <= chunk + 1) {
            stsc_idx++;
        }
        uint32_t per_chunk = t->stsc[stsc_idx].samples_per_chunk;
        uint64_t local = 0;
        for (uint32_t j = 0; j < per_chunk && sample_idx < n; j++, sample_idx++) {
            uint32_t size = t->fixed_size ? t->fixed_size : t->sample_sizes[sample_idx];
            uint64_t offset = t->chunk_offsets[chunk] + local;
            if (offset > mp4->file_size || size > mp4->file_size - offset) {
                fail(err, err_len, "MP4 sample lies outside the file");
                goto fail;
            }
            samples[sample_idx].offset = offset;
            samples[sample_idx].size = size;
            samples[sample_idx].dts_ticks = dts[sample_idx];
            samples[sample_idx].pts_ticks = dts[sample_idx] + pts_off[sample_idx];
            samples[sample_idx].duration_ticks = dur[sample_idx];
            samples[sample_idx].key = key[sample_idx];
            local += size;
        }
    }
    if (sample_idx != n) {
        fail(err, err_len, "MP4 chunk table does not cover all samples");
        goto fail;
    }
    if (duration_ticks == 0) {
        duration_ticks = (uint64_t)clock;
    }
    mp4->samples = samples;
    mp4->sample_count = n;
    mp4->sample_index = 0;
    mp4->duration_ticks = (int64_t)duration_ticks;
    mp4->width = t->width;
    mp4->height = t->height;
    mp4->codec = t->codec;
    mp4->extradata = t->extradata;
    mp4->extradata_size = t->extradata_size;
    t->extradata = NULL;
    t->extradata_size = 0;
    free(dts);
    free(dur);
    free(pts_off);
    free(key);
    return 1;
fail:
    free(dts);
    free(dur);
    free(pts_off);
    free(key);
    free(samples);
    return 0;
}

static int parse_moov(const uint8_t *buf, size_t len, LwMp4 *mp4, char *err,
                      size_t err_len) {
    Reader r = {buf, len, 0};
    Box box;
    while (next_box(&r, &box)) {
        if (box.type != fourcc("trak")) {
            continue;
        }
        Tables t;
        memset(&t, 0, sizeof(t));
        uint32_t timescale = 0;
        uint64_t duration_ticks = 0;
        uint32_t handler = 0;
        if (!parse_trak(box.payload, box.payload_len, &t, &timescale,
                        &duration_ticks, &handler)) {
            tables_free(&t);
            continue;
        }
        if (handler != fourcc("vide") || t.codec == LW_MP4_CODEC_UNKNOWN ||
            timescale == 0) {
            tables_free(&t);
            continue;
        }
        mp4->timescale = timescale;
        int ok = build_samples(mp4, &t, duration_ticks, err, err_len);
        tables_free(&t);
        return ok;
    }
    fail(err, err_len, "MP4 has no supported video track");
    return 0;
}

int lw_mp4_open(const char *path, LwMp4 *out, char *err, size_t err_len) {
    memset(out, 0, sizeof(*out));
    FILE *fp = fopen(path, "rb");
    if (!fp) {
        fail(err, err_len, "cannot open %s: %s", path, strerror(errno));
        return 0;
    }
    if (fseeko(fp, 0, SEEK_END) != 0) {
        fclose(fp);
        fail(err, err_len, "cannot seek %s", path);
        return 0;
    }
    off_t end = ftello(fp);
    if (end <= 0) {
        fclose(fp);
        fail(err, err_len, "empty MP4 file");
        return 0;
    }
    out->fp = fp;
    out->file_size = (uint64_t)end;
    uint64_t pos = 0;
    int found = 0;
    while (pos + 8 <= out->file_size) {
        uint8_t header[16];
        if (fseeko(fp, (off_t)pos, SEEK_SET) != 0 ||
            fread(header, 1, 8, fp) != 8) {
            break;
        }
        uint64_t size = be32(header);
        uint32_t type = be32(header + 4);
        size_t hlen = 8;
        if (size == 1) {
            if (fread(header + 8, 1, 8, fp) != 8) {
                break;
            }
            size = be64(header + 8);
            hlen = 16;
        } else if (size == 0) {
            size = out->file_size - pos;
        }
        if (size < hlen || size > out->file_size - pos) {
            break;
        }
        if (type == fourcc("moov")) {
            if (size - hlen > 64ULL * 1024 * 1024) {
                fail(err, err_len, "MP4 moov box is too large");
                lw_mp4_close(out);
                return 0;
            }
            size_t payload_len = (size_t)(size - hlen);
            uint8_t *payload = malloc(payload_len ? payload_len : 1);
            if (!payload) {
                fail(err, err_len, "out of memory reading MP4");
                lw_mp4_close(out);
                return 0;
            }
            if (fseeko(fp, (off_t)(pos + hlen), SEEK_SET) != 0 ||
                fread(payload, 1, payload_len, fp) != payload_len) {
                free(payload);
                fail(err, err_len, "cannot read MP4 moov box");
                lw_mp4_close(out);
                return 0;
            }
            found = parse_moov(payload, payload_len, out, err, err_len);
            free(payload);
            break;
        }
        pos += size;
    }
    if (!found) {
        lw_mp4_close(out);
        if (!err || !err[0]) {
            fail(err, err_len, "not an indexed MP4 file");
        }
        return 0;
    }
    return 1;
}

int lw_mp4_read_sample(LwMp4 *mp4, const LwMp4Sample *sample, uint8_t *dst) {
    if (!mp4 || !mp4->fp || !sample || !dst) {
        return -1;
    }
    if (fseeko(mp4->fp, (off_t)sample->offset, SEEK_SET) != 0) {
        return -1;
    }
    if (fread(dst, 1, sample->size, mp4->fp) != sample->size) {
        return -1;
    }
    return 0;
}

void lw_mp4_close(LwMp4 *mp4) {
    if (!mp4) {
        return;
    }
    if (mp4->fp) {
        fclose(mp4->fp);
    }
    free(mp4->extradata);
    free(mp4->samples);
    memset(mp4, 0, sizeof(*mp4));
}
