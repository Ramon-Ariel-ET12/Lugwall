#include "ffmpeg_shim.h"

#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/error.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libavutil/pixfmt.h>
#include <libswscale/swscale.h>

struct LwMedia {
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
        av_strerror(code, detail, sizeof(detail));
    }
    if (code < 0) {
        snprintf(media->error, sizeof(media->error), "%s: %s", what, detail);
    } else {
        snprintf(media->error, sizeof(media->error), "%s", what);
    }
}

static void copy_error(char *err, size_t err_len, const char *msg) {
    if (!err || err_len == 0) {
        return;
    }
    if (!msg) {
        msg = "unknown FFmpeg error";
    }
    snprintf(err, err_len, "%s", msg);
}

static int64_t rescale_us(int64_t value, AVRational from, AVRational to) {
    if (value == AV_NOPTS_VALUE || from.num <= 0 || from.den <= 0) {
        return AV_NOPTS_VALUE;
    }
    return av_rescale_q(value, from, to);
}

static int is_nopts(int64_t value) {
    return value == AV_NOPTS_VALUE;
}

LwMedia *lw_media_open(const char *path, char *err, size_t err_len) {
    av_log_set_level(AV_LOG_QUIET);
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
    int ret = avformat_open_input(&media->fmt, path, NULL, NULL);
    if (ret < 0) {
        char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
        av_strerror(ret, detail, sizeof(detail));
        char msg[512];
        snprintf(msg, sizeof(msg), "cannot open media: %s", detail);
        copy_error(err, err_len, msg);
        lw_media_close(media);
        return NULL;
    }
    media->fmt->flags |= AVFMT_FLAG_GENPTS;
    ret = avformat_find_stream_info(media->fmt, NULL);
    if (ret < 0) {
        char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
        av_strerror(ret, detail, sizeof(detail));
        char msg[512];
        snprintf(msg, sizeof(msg), "cannot inspect media streams: %s", detail);
        copy_error(err, err_len, msg);
        lw_media_close(media);
        return NULL;
    }
    ret = av_find_best_stream(media->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (ret < 0) {
        copy_error(err, err_len, "no decodable video stream");
        lw_media_close(media);
        return NULL;
    }
    media->stream_index = ret;
    AVStream *stream = media->fmt->streams[media->stream_index];
    const AVCodec *decoder = avcodec_find_decoder(stream->codecpar->codec_id);
    if (!decoder) {
        char msg[256];
        snprintf(msg, sizeof(msg), "no native decoder for codec id %d",
                 (int)stream->codecpar->codec_id);
        copy_error(err, err_len, msg);
        lw_media_close(media);
        return NULL;
    }
    media->codec = avcodec_alloc_context3(decoder);
    if (!media->codec) {
        copy_error(err, err_len, "out of memory allocating decoder");
        lw_media_close(media);
        return NULL;
    }
    ret = avcodec_parameters_to_context(media->codec, stream->codecpar);
    if (ret < 0) {
        set_error(media, "cannot copy stream parameters", ret);
        copy_error(err, err_len, media->error);
        lw_media_close(media);
        return NULL;
    }
    media->codec->pkt_timebase = stream->time_base;
    // One decoder thread per active wallpaper session: sessions already run
    // on their own worker threads, and FFmpeg's default frame threading spawns
    // extra worker threads and DPB frame pools that multiply decoder memory.
    media->codec->thread_count = 1;
    media->codec->thread_type = 0;
    ret = avcodec_open2(media->codec, decoder, NULL);
    if (ret < 0) {
        set_error(media, "cannot open decoder", ret);
        copy_error(err, err_len, media->error);
        lw_media_close(media);
        return NULL;
    }
    media->width = stream->codecpar->width;
    media->height = stream->codecpar->height;
    if (media->width <= 0 || media->height <= 0) {
        copy_error(err, err_len, "media has no valid video dimensions");
        lw_media_close(media);
        return NULL;
    }
    if ((int64_t)media->width * (int64_t)media->height > 64000000LL) {
        copy_error(err, err_len, "media dimensions exceed the pixel limit");
        lw_media_close(media);
        return NULL;
    }
    media->frame = av_frame_alloc();
    media->pkt = av_packet_alloc();
    if (!media->frame || !media->pkt) {
        copy_error(err, err_len, "out of memory allocating frame buffers");
        lw_media_close(media);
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
    AVRational rate = av_guess_frame_rate(media->fmt, stream, NULL);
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
    if (!media || !media->fmt) {
        return -1;
    }
    AVStream *stream = media->fmt->streams[media->stream_index];
    int64_t start = stream->start_time == AV_NOPTS_VALUE ? 0 : stream->start_time;
    int ret = av_seek_frame(media->fmt, media->stream_index, start,
                            AVSEEK_FLAG_BACKWARD);
    if (ret < 0) {
        set_error(media, "cannot seek media to start", ret);
        return -1;
    }
    avcodec_flush_buffers(media->codec);
    av_frame_unref(media->frame);
    av_packet_unref(media->pkt);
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
    AVStream *stream = media->fmt->streams[media->stream_index];
    for (;;) {
        int ret = avcodec_receive_frame(media->codec, media->frame);
        if (ret == 0) {
            int w = media->frame->width;
            int h = media->frame->height;
            if (w <= 0 || h <= 0 || w != media->width || h != media->height) {
                set_error(media, "decoded frame dimensions changed unexpectedly", 0);
                av_frame_unref(media->frame);
                return -2;
            }
            media->sws = sws_getCachedContext(
                media->sws, w, h, (enum AVPixelFormat)media->frame->format, w, h,
                AV_PIX_FMT_BGRA, SWS_BILINEAR, NULL, NULL, NULL);
            if (!media->sws) {
                set_error(media, "cannot create image scaler", 0);
                av_frame_unref(media->frame);
                return -2;
            }
            if (dst) {
                uint8_t *dst_data[4] = {dst, NULL, NULL, NULL};
                int dst_linesize[4] = {w * 4, 0, 0, 0};
                int scaled = sws_scale(media->sws,
                                       (const uint8_t *const *)media->frame->data,
                                       media->frame->linesize, 0, h, dst_data,
                                       dst_linesize);
                if (scaled != h) {
                    set_error(media, "frame conversion failed", 0);
                    av_frame_unref(media->frame);
                    return -2;
                }
            }
            int64_t raw_pts = media->frame->best_effort_timestamp;
            if (is_nopts(raw_pts)) {
                raw_pts = media->frame->pts;
            }
            int64_t raw_us = rescale_us(raw_pts, stream->time_base,
                                        (AVRational){1, AV_TIME_BASE});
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
                dur = rescale_us(media->frame->duration, stream->time_base,
                                 (AVRational){1, AV_TIME_BASE});
            }
            if (dur <= 0) {
                dur = media->fallback_duration_us;
            }
            if (media->frame_count > 0 && rel > media->last_pts_us) {
                int64_t delta = rel - media->last_pts_us;
                if (delta > 0) {
                    /* Keep the previously reported duration consistent with the
                     * actual next timestamp for streams without frame duration. */
                    (void)delta;
                }
            }
            media->last_pts_us = rel;
            media->last_duration_us = dur;
            media->frame_count++;
            *pts_us = rel;
            *duration_us = dur;
            av_frame_unref(media->frame);
            return 1;
        }
        if (ret == AVERROR_EOF) {
            return 0;
        }
        if (ret != AVERROR(EAGAIN)) {
            set_error(media, "decoder error", ret);
            return -2;
        }
        ret = av_read_frame(media->fmt, media->pkt);
        if (ret == AVERROR_EOF) {
            if (!media->draining) {
                media->draining = 1;
                int sent = avcodec_send_packet(media->codec, NULL);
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
            av_packet_unref(media->pkt);
            continue;
        }
        ret = avcodec_send_packet(media->codec, media->pkt);
        av_packet_unref(media->pkt);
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

void lw_media_close(LwMedia *media) {
    if (!media) {
        return;
    }
    if (media->sws) {
        sws_freeContext(media->sws);
    }
    if (media->frame) {
        av_frame_free(&media->frame);
    }
    if (media->pkt) {
        av_packet_free(&media->pkt);
    }
    if (media->codec) {
        avcodec_free_context(&media->codec);
    }
    if (media->fmt) {
        avformat_close_input(&media->fmt);
    }
    free(media);
}
