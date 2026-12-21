#include "ffmpeg_shim.h"
#include "mp4_demux.h"

#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef __linux__
#include <malloc.h>
#include <sys/mman.h>
#endif

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/error.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libavutil/pixfmt.h>
#include <libswscale/swscale.h>

/*
 * FFmpeg is loaded on first use instead of being linked into the executable.
 * A daemon that only displays still images never maps FFmpeg at all, and MP4
 * media uses the compact in-tree demuxer below so libavformat and its large
 * transitive dependency graph are only loaded for uncommon containers.
 * Headers provide the ABI structs/constants; calls go through these tables.
 */
struct LwCoreApi {
    void *h_avutil;
    void *h_avcodec;
    void *h_avswscale;

    typeof(&avcodec_find_decoder) find_decoder;
    typeof(&avcodec_alloc_context3) alloc_context3;
    typeof(&avcodec_parameters_to_context) parameters_to_context;
    typeof(&avcodec_open2) codec_open2;
    typeof(&avcodec_flush_buffers) flush_buffers;
    typeof(&avcodec_receive_frame) receive_frame;
    typeof(&avcodec_send_packet) send_packet;
    typeof(&avcodec_free_context) free_context;
    typeof(&av_packet_alloc) packet_alloc;
    typeof(&av_packet_free) packet_free;
    typeof(&av_packet_unref) packet_unref;
    typeof(&av_new_packet) new_packet;

    typeof(&av_frame_alloc) frame_alloc;
    typeof(&av_frame_free) frame_free;
    typeof(&av_frame_unref) frame_unref;
    typeof(&av_log_set_level) log_set_level;
    typeof(&av_rescale_q) rescale_q;
    typeof(&av_strerror) strerror_av;
    typeof(&av_malloc) malloc_ff;
    typeof(&av_mallocz) mallocz_ff;
    typeof(&av_free) free_ff;

    typeof(&sws_getCachedContext) sws_get_cached_context;
    typeof(&sws_scale) sws_scale_frame;
    typeof(&sws_freeContext) sws_free_context;
};

struct LwFormatApi {
    void *h_avformat;
    typeof(&avformat_open_input) format_open_input;
    typeof(&avformat_find_stream_info) format_find_stream_info;
    typeof(&av_find_best_stream) find_best_stream;
    typeof(&avformat_close_input) format_close_input;
    typeof(&av_read_frame) read_frame;
    typeof(&av_guess_frame_rate) guess_frame_rate;
    typeof(&av_seek_frame) seek_frame;
};

static struct LwCoreApi api;
static struct LwFormatApi fmt;
static pthread_mutex_t lib_mutex = PTHREAD_MUTEX_INITIALIZER;
static int core_ready = 0;
static int format_ready = 0;
static int media_open_count = 0;
static char core_error[512] = {0};
static char format_error[512] = {0};

static void *try_open(const char *const *names, size_t count) {
    for (size_t i = 0; i < count; ++i) {
        void *handle = dlopen(names[i], RTLD_LAZY | RTLD_LOCAL);
        if (handle) {
            return handle;
        }
    }
    return NULL;
}

static int load_symbol(void *handle, const char *name, void *target,
                       size_t target_size, char *error, size_t error_len) {
    void *symbol = dlsym(handle, name);
    if (!symbol) {
        snprintf(error, error_len, "FFmpeg library is missing symbol %s", name);
        return -1;
    }
    memcpy(target, &symbol, target_size);
    return 0;
}

#define LOAD(handle, field, name)                                              \
    do {                                                                       \
        if (load_symbol((handle), #name, &api.field, sizeof(api.field),        \
                        core_error, sizeof(core_error)) != 0)                  \
            return;                                                            \
    } while (0)

#define LOAD_FMT(handle, field, name)                                          \
    do {                                                                       \
        if (load_symbol((handle), #name, &fmt.field, sizeof(fmt.field),        \
                        format_error, sizeof(format_error)) != 0)              \
            return;                                                            \
    } while (0)

static void load_core_locked(void) {
    static const char *const avutil_names[] = {
        "libavutil.so.61", "libavutil.so.60", "libavutil.so.59", "libavutil.so.58",
        "libavutil.so.57", "libavutil.so.56", "libavutil.so",
    };
    static const char *const avcodec_names[] = {
        "libavcodec.so.63", "libavcodec.so.62", "libavcodec.so.61", "libavcodec.so.60",
        "libavcodec.so.59", "libavcodec.so.58", "libavcodec.so",
    };
    static const char *const swscale_names[] = {
        "libswscale.so.10", "libswscale.so.9", "libswscale.so.8", "libswscale.so.7",
        "libswscale.so.6", "libswscale.so.5", "libswscale.so",
    };
    api.h_avutil = try_open(avutil_names, sizeof(avutil_names) / sizeof(avutil_names[0]));
    api.h_avcodec = try_open(avcodec_names, sizeof(avcodec_names) / sizeof(avcodec_names[0]));
    api.h_avswscale =
        try_open(swscale_names, sizeof(swscale_names) / sizeof(swscale_names[0]));
    if (!api.h_avutil || !api.h_avcodec || !api.h_avswscale) {
        if (api.h_avswscale) {
            dlclose(api.h_avswscale);
        }
        if (api.h_avcodec) {
            dlclose(api.h_avcodec);
        }
        if (api.h_avutil) {
            dlclose(api.h_avutil);
        }
        memset(&api, 0, sizeof(api));
        snprintf(core_error, sizeof(core_error),
                 "native multimedia requires FFmpeg runtime libraries "
                 "(libavcodec, libavutil, libswscale)");
        return;
    }

    LOAD(api.h_avcodec, find_decoder, avcodec_find_decoder);
    LOAD(api.h_avcodec, alloc_context3, avcodec_alloc_context3);
    LOAD(api.h_avcodec, parameters_to_context, avcodec_parameters_to_context);
    LOAD(api.h_avcodec, codec_open2, avcodec_open2);
    LOAD(api.h_avcodec, flush_buffers, avcodec_flush_buffers);
    LOAD(api.h_avcodec, receive_frame, avcodec_receive_frame);
    LOAD(api.h_avcodec, send_packet, avcodec_send_packet);
    LOAD(api.h_avcodec, free_context, avcodec_free_context);
    LOAD(api.h_avcodec, packet_alloc, av_packet_alloc);
    LOAD(api.h_avcodec, packet_free, av_packet_free);
    LOAD(api.h_avcodec, packet_unref, av_packet_unref);
    LOAD(api.h_avcodec, new_packet, av_new_packet);

    LOAD(api.h_avutil, frame_alloc, av_frame_alloc);
    LOAD(api.h_avutil, frame_free, av_frame_free);
    LOAD(api.h_avutil, frame_unref, av_frame_unref);
    LOAD(api.h_avutil, log_set_level, av_log_set_level);
    LOAD(api.h_avutil, rescale_q, av_rescale_q);
    LOAD(api.h_avutil, strerror_av, av_strerror);
    LOAD(api.h_avutil, malloc_ff, av_malloc);
    LOAD(api.h_avutil, mallocz_ff, av_mallocz);
    LOAD(api.h_avutil, free_ff, av_free);

    LOAD(api.h_avswscale, sws_get_cached_context, sws_getCachedContext);
    LOAD(api.h_avswscale, sws_scale_frame, sws_scale);
    LOAD(api.h_avswscale, sws_free_context, sws_freeContext);

    core_ready = 1;
}

static void load_format_locked(void) {
    static const char *const avformat_names[] = {
        "libavformat.so.63", "libavformat.so.62", "libavformat.so.61", "libavformat.so.60",
        "libavformat.so.59", "libavformat.so.58", "libavformat.so",
    };
    fmt.h_avformat =
        try_open(avformat_names, sizeof(avformat_names) / sizeof(avformat_names[0]));
    if (!fmt.h_avformat) {
        snprintf(format_error, sizeof(format_error),
                 "FFmpeg libavformat is unavailable for this container");
        return;
    }
    LOAD_FMT(fmt.h_avformat, format_open_input, avformat_open_input);
    LOAD_FMT(fmt.h_avformat, format_find_stream_info, avformat_find_stream_info);
    LOAD_FMT(fmt.h_avformat, find_best_stream, av_find_best_stream);
    LOAD_FMT(fmt.h_avformat, format_close_input, avformat_close_input);
    LOAD_FMT(fmt.h_avformat, read_frame, av_read_frame);
    LOAD_FMT(fmt.h_avformat, guess_frame_rate, av_guess_frame_rate);
    LOAD_FMT(fmt.h_avformat, seek_frame, av_seek_frame);
    format_ready = 1;
}

#undef LOAD
#undef LOAD_FMT

#ifdef __linux__
/*
 * Some distributions mark libstdc++/libglib dependencies of FFmpeg with
 * DF_1_NODELETE, so dlclose() removes avcodec/avutil/swscale but leaves those
 * companion libraries mapped. Snapshot the daemon baseline before the first
 * media open, then drop clean file-backed pages of libraries that only media
 * playback introduced. Dirty relocation/state pages are never touched; the
 * mappings remain valid and fault their clean code/rodata back in on demand.
 * This is resident-memory reclamation, not hiding mappings from accounting.
 */
#define LW_BASELINE_MAX 512
static char *baseline_paths[LW_BASELINE_MAX];
static int baseline_count = 0;
static int baseline_captured = 0;

static int path_in_baseline(const char *path) {
    for (int i = 0; i < baseline_count; ++i) {
        if (strcmp(baseline_paths[i], path) == 0) {
            return 1;
        }
    }
    return 0;
}

static void capture_baseline_locked(void) {
    if (baseline_captured) {
        return;
    }
    baseline_captured = 1;
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f) {
        return;
    }
    char line[1024];
    while (fgets(line, sizeof(line), f)) {
        char *slash = strchr(line, '/');
        if (!slash) {
            continue;
        }
        char *nl = strchr(slash, '\n');
        if (nl) {
            *nl = 0;
        }
        if (path_in_baseline(slash) || baseline_count >= LW_BASELINE_MAX) {
            continue;
        }
        char *copy = strdup(slash);
        if (copy) {
            baseline_paths[baseline_count++] = copy;
        }
    }
    fclose(f);
}

typedef struct {
    unsigned long start;
    unsigned long end;
    char perms[8];
    char name[512];
    unsigned long private_dirty;
    unsigned long shared_dirty;
    unsigned long anonymous;
    int active;
} LwSmapsMapping;

static void release_mapping_if_clean(LwSmapsMapping *m) {
    if (!m->active || m->end <= m->start || m->name[0] != '/') {
        return;
    }
    if (path_in_baseline(m->name)) {
        return;
    }
    if (!(strstr(m->perms, "r-xp") || strstr(m->perms, "r--p"))) {
        return;
    }
    if (m->private_dirty != 0 || m->shared_dirty != 0 || m->anonymous != 0) {
        return;
    }
    (void)madvise((void *)m->start, m->end - m->start, MADV_DONTNEED);
}

static void release_unused_mappings_locked(void) {
    FILE *f = fopen("/proc/self/smaps", "r");
    if (!f) {
        return;
    }
    LwSmapsMapping current;
    memset(&current, 0, sizeof(current));
    char line[1024];
    while (fgets(line, sizeof(line), f)) {
        unsigned long start = 0, end = 0;
        char perms[8] = {0};
        int is_header = (line[0] >= '0' && line[0] <= '9') ||
                        (line[0] >= 'a' && line[0] <= 'f');
        if (is_header && sscanf(line, "%lx-%lx %7s", &start, &end, perms) == 3) {
            release_mapping_if_clean(&current);
            memset(&current, 0, sizeof(current));
            current.start = start;
            current.end = end;
            snprintf(current.perms, sizeof(current.perms), "%s", perms);
            char *slash = strchr(line, '/');
            if (slash) {
                char *nl = strchr(slash, '\n');
                if (nl) {
                    *nl = 0;
                }
                snprintf(current.name, sizeof(current.name), "%s", slash);
            }
            current.active = 1;
            continue;
        }
        if (!current.active) {
            continue;
        }
        unsigned long value = 0;
        if (sscanf(line, "Private_Dirty: %lu", &value) == 1) {
            current.private_dirty = value;
        } else if (sscanf(line, "Shared_Dirty: %lu", &value) == 1) {
            current.shared_dirty = value;
        } else if (sscanf(line, "Anonymous: %lu", &value) == 1) {
            current.anonymous = value;
        }
    }
    release_mapping_if_clean(&current);
    fclose(f);
#if defined(__GLIBC__)
    (void)malloc_trim(0);
#endif
}
#else
static void capture_baseline_locked(void) {}
static void release_unused_mappings_locked(void) {}
#endif

static void copy_error(char *err, size_t err_len, const char *msg) {
    if (!err || err_len == 0) {
        return;
    }
    if (!msg) {
        msg = "unknown FFmpeg error";
    }
    snprintf(err, err_len, "%s", msg);
}

static int ensure_core_locked(char *err, size_t err_len) {
    if (!core_ready) {
        capture_baseline_locked();
        load_core_locked();
    }
    if (core_ready) {
        return 0;
    }
    copy_error(err, err_len, core_error[0] ? core_error : "native multimedia unavailable");
    return -1;
}

static int ensure_format_locked(char *err, size_t err_len) {
    if (core_ready && !format_ready) {
        load_format_locked();
    }
    if (format_ready) {
        return 0;
    }
    copy_error(err, err_len, format_error[0] ? format_error : "libavformat unavailable");
    return -1;
}

static int unload_libraries_locked(void) {
    int unloaded = 0;
    if (fmt.h_avformat) {
        dlclose(fmt.h_avformat);
        unloaded = 1;
    }
    if (format_ready) {
        format_ready = 0;
        unloaded = 1;
    }
    memset(&fmt, 0, sizeof(fmt));
    if (api.h_avswscale) {
        dlclose(api.h_avswscale);
        unloaded = 1;
    }
    if (api.h_avcodec) {
        dlclose(api.h_avcodec);
        unloaded = 1;
    }
    if (api.h_avutil) {
        dlclose(api.h_avutil);
        unloaded = 1;
    }
    if (core_ready) {
        core_ready = 0;
        unloaded = 1;
    }
    memset(&api, 0, sizeof(api));
    return unloaded;
}

struct LwMedia {
    int native;
    int codec_id;
    LwMp4 mp4;
    AVFormatContext *fmt;
    AVCodecContext *codec;
    AVFrame *frame;
    AVPacket *pkt;
    SwsContext *sws;
    int stream_index;
    int width;
    int height;
    int64_t duration_us;
    int64_t fallback_duration_us;
    int64_t first_pts_us;
    int have_first_pts;
    int64_t last_pts_us;
    int64_t last_duration_us;
    int64_t frame_count;
    int draining;
    char error[512];
};

static void set_error(LwMedia *media, const char *what, int code) {
    if (!media) {
        return;
    }
    char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
    if (code < 0) {
        api.strerror_av(code, detail, sizeof(detail));
    }
    if (code < 0) {
        snprintf(media->error, sizeof(media->error), "%s: %s", what, detail);
    } else {
        snprintf(media->error, sizeof(media->error), "%s", what);
    }
}

static int64_t rescale_us(int64_t value, AVRational from, AVRational to) {
    if (value == AV_NOPTS_VALUE || from.num <= 0 || from.den <= 0) {
        return AV_NOPTS_VALUE;
    }
    return api.rescale_q(value, from, to);
}

static int is_nopts(int64_t value) {
    return value == AV_NOPTS_VALUE;
}

static enum AVCodecID mp4_codec_id(int codec) {
    switch (codec) {
    case LW_MP4_CODEC_H264:
        return AV_CODEC_ID_H264;
    case LW_MP4_CODEC_HEVC:
        return AV_CODEC_ID_HEVC;
    case LW_MP4_CODEC_MPEG4:
        return AV_CODEC_ID_MPEG4;
    default:
        return AV_CODEC_ID_NONE;
    }
}

static int finish_decoder(LwMedia *media, const AVCodec *decoder) {
    media->codec->thread_count = 1;
    media->codec->thread_type = 0;
    media->codec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    media->codec->flags2 |= AV_CODEC_FLAG2_FAST;
    int ret = api.codec_open2(media->codec, decoder, NULL);
    if (ret < 0) {
        set_error(media, "cannot open decoder", ret);
        return -1;
    }
    if (media->width <= 0 || media->height <= 0) {
        set_error(media, "media has no valid video dimensions", 0);
        return -1;
    }
    if ((int64_t)media->width * (int64_t)media->height > 64000000LL) {
        set_error(media, "media dimensions exceed the pixel limit", 0);
        return -1;
    }
    media->frame = api.frame_alloc();
    media->pkt = api.packet_alloc();
    if (!media->frame || !media->pkt) {
        set_error(media, "out of memory allocating frame buffers", 0);
        return -1;
    }
    return 0;
}

static int open_native_mp4(LwMedia *media, const char *path, char *err,
                           size_t err_len) {
    char mp4_err[256] = {0};
    if (!lw_mp4_open(path, &media->mp4, mp4_err, sizeof(mp4_err))) {
        if (err && err_len) {
            snprintf(err, err_len, "%s", mp4_err);
        }
        return 0;
    }
    enum AVCodecID id = mp4_codec_id(media->mp4.codec);
    const AVCodec *decoder = api.find_decoder(id);
    if (!decoder) {
        lw_mp4_close(&media->mp4);
        copy_error(err, err_len, "no native decoder for MP4 video codec");
        return 0;
    }
    media->codec = api.alloc_context3(decoder);
    if (!media->codec) {
        lw_mp4_close(&media->mp4);
        copy_error(err, err_len, "out of memory allocating decoder");
        return 0;
    }
    media->width = media->mp4.width;
    media->height = media->mp4.height;
    media->codec_id = (int)id;
    media->codec->width = media->width;
    media->codec->height = media->height;
    media->codec->pkt_timebase = (AVRational){1, (int)media->mp4.timescale};
    if (media->mp4.extradata_size > 0) {
        size_t extra = media->mp4.extradata_size;
        media->codec->extradata = api.mallocz_ff(extra + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!media->codec->extradata) {
            lw_mp4_close(&media->mp4);
            copy_error(err, err_len, "out of memory copying codec extradata");
            return 0;
        }
        memcpy(media->codec->extradata, media->mp4.extradata, extra);
        media->codec->extradata_size = (int)extra;
    }
    if (finish_decoder(media, decoder) != 0) {
        copy_error(err, err_len, media->error);
        lw_mp4_close(&media->mp4);
        return 0;
    }
    media->native = 1;
    media->stream_index = 0;
    media->duration_us =
        (int64_t)((double)media->mp4.duration_ticks * 1000000.0 /
                  (double)media->mp4.timescale);
    if (media->duration_us < 0) {
        media->duration_us = 0;
    }
    if (media->mp4.sample_count > 0) {
        media->fallback_duration_us =
            media->duration_us / (int64_t)media->mp4.sample_count;
    }
    if (media->fallback_duration_us <= 0) {
        media->fallback_duration_us = 33333;
    }
    return 1;
}

static void destroy_media(LwMedia *media);

static LwMedia *open_media_locked(const char *path, char *err, size_t err_len) {
    api.log_set_level(AV_LOG_QUIET);
    if (!path || !*path) {
        copy_error(err, err_len, "empty media path");
        return NULL;
    }
    LwMedia *media = calloc(1, sizeof(LwMedia));
    if (!media) {
        copy_error(err, err_len, "out of memory");
        return NULL;
    }
    media->stream_index = -1;
    if (open_native_mp4(media, path, err, err_len)) {
        return media;
    }
    // Native MP4 indexing is preferred: it avoids loading libavformat and its
    // large container/codec dependency graph. Other containers fall back to
    // libavformat, loaded lazily on this path only.
    if (ensure_format_locked(err, err_len) != 0) {
        destroy_media(media);
        return NULL;
    }
    if (media->codec) {
        api.free_context(&media->codec);
    }
    media->native = 0;
    int ret = fmt.format_open_input(&media->fmt, path, NULL, NULL);
    if (ret < 0) {
        char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
        api.strerror_av(ret, detail, sizeof(detail));
        char msg[512];
        snprintf(msg, sizeof(msg), "cannot open media: %s", detail);
        copy_error(err, err_len, msg);
        destroy_media(media);
        return NULL;
    }
    media->fmt->flags |= AVFMT_FLAG_GENPTS;
    ret = fmt.format_find_stream_info(media->fmt, NULL);
    if (ret < 0) {
        char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
        api.strerror_av(ret, detail, sizeof(detail));
        char msg[512];
        snprintf(msg, sizeof(msg), "cannot inspect media streams: %s", detail);
        copy_error(err, err_len, msg);
        destroy_media(media);
        return NULL;
    }
    ret = fmt.find_best_stream(media->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (ret < 0) {
        copy_error(err, err_len, "no decodable video stream");
        destroy_media(media);
        return NULL;
    }
    media->stream_index = ret;
    AVStream *stream = media->fmt->streams[media->stream_index];
    const AVCodec *decoder = api.find_decoder(stream->codecpar->codec_id);
    if (!decoder) {
        char msg[256];
        snprintf(msg, sizeof(msg), "no native decoder for codec id %d",
                 (int)stream->codecpar->codec_id);
        copy_error(err, err_len, msg);
        destroy_media(media);
        return NULL;
    }
    media->codec = api.alloc_context3(decoder);
    if (!media->codec) {
        copy_error(err, err_len, "out of memory allocating decoder");
        destroy_media(media);
        return NULL;
    }
    ret = api.parameters_to_context(media->codec, stream->codecpar);
    if (ret < 0) {
        set_error(media, "cannot copy stream parameters", ret);
        copy_error(err, err_len, media->error);
        destroy_media(media);
        return NULL;
    }
    media->codec->pkt_timebase = stream->time_base;
    media->width = stream->codecpar->width;
    media->height = stream->codecpar->height;
    media->codec_id = (int)stream->codecpar->codec_id;
    if (finish_decoder(media, decoder) != 0) {
        copy_error(err, err_len, media->error);
        destroy_media(media);
        return NULL;
    }
    int64_t stream_duration = is_nopts(stream->duration)
                                  ? AV_NOPTS_VALUE
                                  : rescale_us(stream->duration, stream->time_base,
                                               (AVRational){1, AV_TIME_BASE});
    if (stream_duration > 0) {
        media->duration_us = stream_duration;
    } else if (media->fmt->duration > 0) {
        media->duration_us = media->fmt->duration;
    }
    AVRational rate = fmt.guess_frame_rate(media->fmt, stream, NULL);
    if (rate.num > 0 && rate.den > 0) {
        media->fallback_duration_us =
            (int64_t)((double)rate.den * 1000000.0 / (double)rate.num);
    }
    if (media->fallback_duration_us <= 0) {
        media->fallback_duration_us = 33333;
    }
    return media;
}

int lw_media_info(const LwMedia *media, LwMediaInfo *out) {
    if (!media || !out) {
        return -1;
    }
    out->width = media->width;
    out->height = media->height;
    out->duration_us = media->duration_us;
    return 0;
}

int lw_media_rewind(LwMedia *media) {
    if (!media) {
        return -1;
    }
    if (!media->native) {
        if (!media->fmt) {
            return -1;
        }
        AVStream *stream = media->fmt->streams[media->stream_index];
        int64_t start = stream->start_time == AV_NOPTS_VALUE ? 0 : stream->start_time;
        int ret = fmt.seek_frame(media->fmt, media->stream_index, start,
                                 AVSEEK_FLAG_BACKWARD);
        if (ret < 0) {
            set_error(media, "cannot seek media to start", ret);
            return -1;
        }
    } else {
        media->mp4.sample_index = 0;
    }
    api.flush_buffers(media->codec);
    api.frame_unref(media->frame);
    api.packet_unref(media->pkt);
    media->draining = 0;
    media->have_first_pts = 0;
    media->last_pts_us = 0;
    media->last_duration_us = 0;
    media->frame_count = 0;
    // Keep the cached sws context across loops: formats rarely change on the
    // same input, and recreating it every GIF loop churns decoder memory.
    return 0;
}

int lw_media_next_frame(LwMedia *media, uint8_t *dst, size_t dst_len,
                        int64_t *pts_us, int64_t *duration_us) {
    if (!media || !pts_us || !duration_us) {
        return -2;
    }
    size_t expected = (size_t)media->width * (size_t)media->height * 4;
    if (dst && dst_len < expected) {
        set_error(media, "output frame buffer is too small", 0);
        return -2;
    }
    AVRational time_base =
        media->native ? (AVRational){1, (int)media->mp4.timescale}
                      : media->fmt->streams[media->stream_index]->time_base;
    for (;;) {
        int ret = api.receive_frame(media->codec, media->frame);
        if (ret == 0) {
            int w = media->frame->width;
            int h = media->frame->height;
            if (w <= 0 || h <= 0 || w != media->width || h != media->height) {
                set_error(media, "decoded frame dimensions changed unexpectedly", 0);
                api.frame_unref(media->frame);
                return -2;
            }
            media->sws = api.sws_get_cached_context(
                media->sws, w, h, (enum AVPixelFormat)media->frame->format, w, h,
                AV_PIX_FMT_BGRA, SWS_BILINEAR, NULL, NULL, NULL);
            if (!media->sws) {
                set_error(media, "cannot create image scaler", 0);
                api.frame_unref(media->frame);
                return -2;
            }
            if (dst) {
                uint8_t *dst_data[4] = {dst, NULL, NULL, NULL};
                int dst_linesize[4] = {w * 4, 0, 0, 0};
                int scaled = api.sws_scale_frame(
                    media->sws, (const uint8_t *const *)media->frame->data,
                    media->frame->linesize, 0, h, dst_data, dst_linesize);
                if (scaled != h) {
                    set_error(media, "frame conversion failed", 0);
                    api.frame_unref(media->frame);
                    return -2;
                }
            }
            int64_t raw_pts = media->frame->best_effort_timestamp;
            if (is_nopts(raw_pts)) {
                raw_pts = media->frame->pts;
            }
            int64_t raw_us =
                rescale_us(raw_pts, time_base, (AVRational){1, AV_TIME_BASE});
            if (media->frame_count == 0) {
                if (is_nopts(raw_us)) {
                    raw_us = 0;
                }
                media->first_pts_us = raw_us;
                media->have_first_pts = 1;
            } else if (is_nopts(raw_us)) {
                raw_us = media->first_pts_us + media->last_pts_us +
                         media->last_duration_us;
            }
            int64_t rel = raw_us - media->first_pts_us;
            if (rel < 0) {
                rel = 0;
            }
            if (media->frame_count > 0 && rel < media->last_pts_us) {
                rel = media->last_pts_us;
            }
            int64_t dur = 0;
            if (media->frame->duration > 0) {
                dur = rescale_us(media->frame->duration, time_base,
                                 (AVRational){1, AV_TIME_BASE});
            }
            if (dur <= 0) {
                dur = media->fallback_duration_us;
            }
            media->last_pts_us = rel;
            media->last_duration_us = dur;
            media->frame_count++;
            *pts_us = rel;
            *duration_us = dur;
            api.frame_unref(media->frame);
            return 1;
        }
        if (ret == AVERROR_EOF) {
            return 0;
        }
        if (ret != AVERROR(EAGAIN)) {
            set_error(media, "decoder error", ret);
            return -2;
        }
        if (media->native) {
            if (media->mp4.sample_index < media->mp4.sample_count) {
                const LwMp4Sample *sample =
                    &media->mp4.samples[media->mp4.sample_index++];
                if (api.new_packet(media->pkt, sample->size) < 0) {
                    set_error(media, "out of memory allocating media packet", 0);
                    return -2;
                }
                if (lw_mp4_read_sample(&media->mp4, sample, media->pkt->data) != 0) {
                    api.packet_unref(media->pkt);
                    set_error(media, "cannot read MP4 sample", 0);
                    return -2;
                }
                media->pkt->pts = sample->pts_ticks;
                media->pkt->dts = sample->dts_ticks;
                media->pkt->duration = sample->duration_ticks;
                media->pkt->flags = sample->key ? AV_PKT_FLAG_KEY : 0;
                media->pkt->stream_index = 0;
                ret = api.send_packet(media->codec, media->pkt);
                api.packet_unref(media->pkt);
                if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF) {
                    set_error(media, "cannot submit packet to decoder", ret);
                    return -2;
                }
                continue;
            }
            if (!media->draining) {
                media->draining = 1;
                int sent = api.send_packet(media->codec, NULL);
                if (sent < 0 && sent != AVERROR_EOF && sent != AVERROR(EAGAIN)) {
                    set_error(media, "decoder flush failed", sent);
                    return -2;
                }
            }
            continue;
        }
        ret = fmt.read_frame(media->fmt, media->pkt);
        if (ret == AVERROR_EOF) {
            if (!media->draining) {
                media->draining = 1;
                int sent = api.send_packet(media->codec, NULL);
                if (sent < 0 && sent != AVERROR_EOF && sent != AVERROR(EAGAIN)) {
                    set_error(media, "decoder flush failed", sent);
                    return -2;
                }
            }
            continue;
        }
        if (ret < 0) {
            set_error(media, "cannot read media packet", ret);
            return -2;
        }
        if (media->pkt->stream_index != media->stream_index) {
            api.packet_unref(media->pkt);
            continue;
        }
        ret = api.send_packet(media->codec, media->pkt);
        api.packet_unref(media->pkt);
        if (ret < 0 && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF) {
            set_error(media, "cannot submit packet to decoder", ret);
            return -2;
        }
    }
}

const char *lw_media_error(const LwMedia *media) {
    if (!media) {
        return "no media";
    }
    return media->error[0] ? media->error : "unknown media error";
}

static void destroy_media(LwMedia *media) {
    if (!media) {
        return;
    }
    if (media->sws) {
        api.sws_free_context(media->sws);
    }
    if (media->frame) {
        api.frame_free(&media->frame);
    }
    if (media->pkt) {
        api.packet_free(&media->pkt);
    }
    if (media->codec) {
        api.free_context(&media->codec);
    }
    if (media->fmt) {
        fmt.format_close_input(&media->fmt);
    }
    if (media->native) {
        lw_mp4_close(&media->mp4);
    }
    free(media);
}

void lw_media_close(LwMedia *media) {
    if (!media) {
        return;
    }
    destroy_media(media);
    pthread_mutex_lock(&lib_mutex);
    if (media_open_count > 0) {
        media_open_count--;
    }
    if (media_open_count == 0) {
        // Release FFmpeg and its transitive shared libraries as soon as the
        // last decoder closes, so a static/idle daemon does not keep paying
        // the animated playback memory cost.
        if (unload_libraries_locked()) {
            release_unused_mappings_locked();
        }
    }
    pthread_mutex_unlock(&lib_mutex);
}

LwMedia *lw_media_open(const char *path, char *err, size_t err_len) {
    if (!path || !*path) {
        copy_error(err, err_len, "empty media path");
        return NULL;
    }
    pthread_mutex_lock(&lib_mutex);
    if (ensure_core_locked(err, err_len) != 0) {
        pthread_mutex_unlock(&lib_mutex);
        return NULL;
    }
    media_open_count++;
    LwMedia *media = open_media_locked(path, err, err_len);
    if (!media) {
        media_open_count--;
        if (media_open_count == 0) {
            if (unload_libraries_locked()) {
                release_unused_mappings_locked();
            }
        }
    }
    pthread_mutex_unlock(&lib_mutex);
    return media;
}
