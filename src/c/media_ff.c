#define _GNU_SOURCE
#include <math.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/channel_layout.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <time.h>

/* ------------------------- Probe & Thumbnail & Waveform ------------------------- */

int oc_media_probe(const char *path, uint32_t *out_w, uint32_t *out_h, double *out_fps, double *out_dur, uint32_t *out_atracks) {
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(fmt, NULL) < 0) {
        avformat_close_input(&fmt);
        return -1;
    }
    uint32_t w = 0, h = 0, at = 0;
    double fps = 60.0;
    double dur = fmt->duration > 0 ? (double)fmt->duration / (double)AV_TIME_BASE : 0.0;
    for (unsigned i = 0; i < fmt->nb_streams; i++) {
        AVStream *st = fmt->streams[i];
        if (st->codecpar->codec_type == AVMEDIA_TYPE_VIDEO && w == 0) {
            w = (uint32_t)st->codecpar->width;
            h = (uint32_t)st->codecpar->height;
            AVRational r = st->avg_frame_rate.num > 0 ? st->avg_frame_rate : st->r_frame_rate;
            if (r.num > 0 && r.den > 0) fps = (double)r.num / (double)r.den;
            if (dur <= 0.0 && st->duration > 0 && st->time_base.den > 0) {
                dur = (double)st->duration * av_q2d(st->time_base);
            }
        } else if (st->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            at++;
        }
    }
    avformat_close_input(&fmt);
    if (out_w) *out_w = w;
    if (out_h) *out_h = h;
    if (out_fps) *out_fps = fps;
    if (out_dur) *out_dur = dur;
    if (out_atracks) *out_atracks = at;
    return w > 0 ? 0 : -1;
}

typedef struct {
    int audio_idx;
    int channels;
    int is_default;
    char name[128];
    char codec[32];
} OcAudioTrackInfo;

static int is_generic_handler(const char *s) {
    if (!s || !s[0]) return 1;
    if (strcasecmp(s, "SoundHandler") == 0) return 1;
    if (strcasecmp(s, "AudioHandler") == 0) return 1;
    if (strcasecmp(s, "Core Media Audio") == 0) return 1;
    if (strcasecmp(s, "Stereo") == 0) return 1;
    if (strncasecmp(s, "GPAC ", 5) == 0) return 1;
    if (strncasecmp(s, "IsoMedia", 8) == 0) return 1;
    if (strncasecmp(s, "Bento4", 6) == 0) return 1;
    return 0;
}

/* Probe all audio streams in any FFmpeg-supported container format (MP4, MKV, WebM, MOV, AVI, FLV, TS, etc.). */
int oc_media_probe_tracks(const char *path, OcAudioTrackInfo *out, int max_tracks) {
    if (!path || !out || max_tracks <= 0) return 0;
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return 0;
    if (avformat_find_stream_info(fmt, NULL) < 0) {
        avformat_close_input(&fmt);
        return 0;
    }
    int count = 0;
    int aidx = 0;
    for (unsigned i = 0; i < fmt->nb_streams && count < max_tracks; i++) {
        AVStream *st = fmt->streams[i];
        if (st->codecpar->codec_type != AVMEDIA_TYPE_AUDIO) continue;
        OcAudioTrackInfo *info = &out[count];
        memset(info, 0, sizeof(*info));
        info->audio_idx = aidx;
        info->channels = st->codecpar->ch_layout.nb_channels > 0 ? st->codecpar->ch_layout.nb_channels : 2;
        info->is_default = (st->disposition & AV_DISPOSITION_DEFAULT) ? 1 : 0;
        const char *cname = avcodec_get_name(st->codecpar->codec_id);
        snprintf(info->codec, sizeof(info->codec), "%s", cname ? cname : "audio");

        const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", NULL, 0);
        const AVDictionaryEntry *mname = av_dict_get(st->metadata, "name", NULL, 0);
        const AVDictionaryEntry *hdlr = av_dict_get(st->metadata, "handler_name", NULL, 0);
        const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", NULL, 0);
        if (title && title->value && title->value[0]) {
            snprintf(info->name, sizeof(info->name), "%s", title->value);
        } else if (mname && mname->value && mname->value[0] && !is_generic_handler(mname->value)) {
            snprintf(info->name, sizeof(info->name), "%s", mname->value);
        } else if (hdlr && hdlr->value && !is_generic_handler(hdlr->value)) {
            snprintf(info->name, sizeof(info->name), "%s", hdlr->value);
        } else if (lang && lang->value && lang->value[0] && strcasecmp(lang->value, "und") != 0) {
            snprintf(info->name, sizeof(info->name), "Track %d (%s)", aidx + 1, lang->value);
        } else {
            snprintf(info->name, sizeof(info->name), "Track %d", aidx + 1);
        }
        count++;
        aidx++;
    }
    avformat_close_input(&fmt);
    return count;
}

/* Extract a single RGBA thumbnail at `seek_sec`, scaled to `target_w` preserving aspect ratio. */
int oc_media_thumb(const char *path, uint32_t target_w, double seek_sec,
                   uint8_t **out_rgba, uint32_t *out_w, uint32_t *out_h, double *out_dur) {
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(fmt, NULL) < 0) { avformat_close_input(&fmt); return -1; }

    int vidx = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) { avformat_close_input(&fmt); return -1; }
    AVStream *st = fmt->streams[vidx];
    const AVCodec *dec = avcodec_find_decoder(st->codecpar->codec_id);
    if (!dec) { avformat_close_input(&fmt); return -1; }

    AVCodecContext *ctx = avcodec_alloc_context3(dec);
    avcodec_parameters_to_context(ctx, st->codecpar);
    ctx->thread_count = 2;
    if (avcodec_open2(ctx, dec, NULL) < 0) {
        avcodec_free_context(&ctx);
        avformat_close_input(&fmt);
        return -1;
    }

    double dur = fmt->duration > 0 ? (double)fmt->duration / (double)AV_TIME_BASE : 0.0;
    if (out_dur) *out_dur = dur;

    if (seek_sec > 0.05) {
        int64_t ts = (int64_t)(seek_sec * (double)AV_TIME_BASE);
        av_seek_frame(fmt, -1, ts, AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(ctx);
    }

    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    int got = 0;
    int tries = 0;
    while (av_read_frame(fmt, pkt) >= 0 && tries < 400) {
        if (pkt->stream_index == vidx) {
            tries++;
            if (avcodec_send_packet(ctx, pkt) == 0) {
                while (avcodec_receive_frame(ctx, fr) == 0) {
                    double pts = fr->pts != AV_NOPTS_VALUE ? (double)fr->pts * av_q2d(st->time_base) : seek_sec;
                    if (pts + 0.05 >= seek_sec || tries > 90) {
                        got = 1;
                        break;
                    }
                }
            }
        }
        av_packet_unref(pkt);
        if (got) break;
    }
    if (!got) {
        avcodec_send_packet(ctx, NULL);
        if (avcodec_receive_frame(ctx, fr) == 0) got = 1;
    }

    int rc = -1;
    if (got && fr->width > 0 && fr->height > 0) {
        uint32_t dw = target_w > 0 ? target_w : (uint32_t)fr->width;
        if (dw > (uint32_t)fr->width) dw = (uint32_t)fr->width;
        uint32_t dh = (uint32_t)((uint64_t)fr->height * dw / (uint64_t)fr->width);
        if (dh < 2) dh = 2;
        struct SwsContext *sws = sws_getContext(
            fr->width, fr->height, (enum AVPixelFormat)fr->format,
            (int)dw, (int)dh, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL);
        if (sws) {
            uint8_t *buf = malloc((size_t)dw * dh * 4);
            if (buf) {
                uint8_t *dst[1] = { buf };
                int stride[1] = { (int)(dw * 4) };
                sws_scale(sws, (const uint8_t *const *)fr->data, fr->linesize, 0, fr->height, dst, stride);
                *out_rgba = buf;
                *out_w = dw;
                *out_h = dh;
                rc = 0;
            }
            sws_freeContext(sws);
        }
    }

    av_frame_free(&fr);
    av_packet_free(&pkt);
    avcodec_free_context(&ctx);
    avformat_close_input(&fmt);
    return rc;
}

void oc_media_free(void *p) {
    free(p);
}

/* Extract `n` RGBA thumbnails across the clip in a SINGLE file open (fast Editor timeline strip). */
int oc_media_strip(const char *path, uint32_t target_w, uint32_t n,
                   uint8_t **out_rgbas, uint32_t *out_w, uint32_t *out_h) {
    if (!path || !out_rgbas || n == 0) return -1;
    for (uint32_t i = 0; i < n; i++) out_rgbas[i] = NULL;
    av_log_set_level(AV_LOG_ERROR);

    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(fmt, NULL) < 0) { avformat_close_input(&fmt); return -1; }
    int vidx = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) { avformat_close_input(&fmt); return -1; }
    AVStream *st = fmt->streams[vidx];
    const AVCodec *dec = avcodec_find_decoder(st->codecpar->codec_id);
    if (!dec) { avformat_close_input(&fmt); return -1; }

    AVCodecContext *ctx = avcodec_alloc_context3(dec);
    avcodec_parameters_to_context(ctx, st->codecpar);
    ctx->thread_count = 4;
    if (avcodec_open2(ctx, dec, NULL) < 0) {
        avcodec_free_context(&ctx);
        avformat_close_input(&fmt);
        return -1;
    }

    double dur = fmt->duration > 0 ? (double)fmt->duration / (double)AV_TIME_BASE : 0.0;
    if (dur <= 0.0 && st->duration > 0 && st->time_base.den > 0) {
        dur = (double)st->duration * av_q2d(st->time_base);
    }
    if (dur <= 0.0) dur = 1.0;

    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    struct SwsContext *sws = NULL;
    uint32_t dw = 0, dh = 0;
    int got_any = 0;

    for (uint32_t i = 0; i < n; i++) {
        double seek_s = ((double)i + 0.5) * dur / (double)n;
        int64_t ts = (int64_t)(seek_s * (double)AV_TIME_BASE);
        av_seek_frame(fmt, -1, ts, AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(ctx);

        int got = 0;
        int tries = 0;
        while (av_read_frame(fmt, pkt) >= 0 && tries < 240) {
            if (pkt->stream_index == vidx) {
                tries++;
                if (avcodec_send_packet(ctx, pkt) == 0) {
                    while (avcodec_receive_frame(ctx, fr) == 0) {
                        double pts = fr->pts != AV_NOPTS_VALUE ? (double)fr->pts * av_q2d(st->time_base) : seek_s;
                        if (pts + 0.15 >= seek_s || tries > 45 || i == 0) {
                            got = 1;
                            break;
                        }
                    }
                }
            }
            av_packet_unref(pkt);
            if (got) break;
        }
        if (!got) {
            avcodec_send_packet(ctx, NULL);
            if (avcodec_receive_frame(ctx, fr) == 0) got = 1;
        }
        if (got && fr->width > 0 && fr->height > 0) {
            if (!sws) {
                dw = target_w > 0 ? target_w : (uint32_t)fr->width;
                if (dw > (uint32_t)fr->width) dw = (uint32_t)fr->width;
                dh = (uint32_t)((uint64_t)fr->height * dw / (uint64_t)fr->width);
                if (dh < 2) dh = 2;
                sws = sws_getContext(
                    fr->width, fr->height, (enum AVPixelFormat)fr->format,
                    (int)dw, (int)dh, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL);
            }
            if (sws) {
                uint8_t *buf = malloc((size_t)dw * dh * 4);
                if (buf) {
                    uint8_t *dst[1] = { buf };
                    int stride[1] = { (int)(dw * 4) };
                    sws_scale(sws, (const uint8_t *const *)fr->data, fr->linesize, 0, fr->height, dst, stride);
                    out_rgbas[i] = buf;
                    got_any = 1;
                }
            }
        }
    }

    if (out_w) *out_w = dw;
    if (out_h) *out_h = dh;
    if (sws) sws_freeContext(sws);
    av_frame_free(&fr);
    av_packet_free(&pkt);
    avcodec_free_context(&ctx);
    avformat_close_input(&fmt);
    return got_any ? 0 : -1;
}

/* Decode audio stream `audio_idx` (0-based among audio streams, or -1 for default/last mix) into 48kHz stereo f32 */
int oc_media_decode_audio(const char *path, int audio_idx, double start_s, double end_s, float **out_pcm, size_t *out_frames) {
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(fmt, NULL) < 0) { avformat_close_input(&fmt); return -1; }

    int sidx = -1, seen = 0, last_a = -1;
    for (unsigned i = 0; i < fmt->nb_streams; i++) {
        if (fmt->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            last_a = (int)i;
            if (audio_idx >= 0 && seen == audio_idx) sidx = (int)i;
            seen++;
        }
    }
    if (audio_idx < 0) sidx = last_a;
    if (sidx < 0) { avformat_close_input(&fmt); return -1; }

    AVStream *st = fmt->streams[sidx];
    const AVCodec *dec = avcodec_find_decoder(st->codecpar->codec_id);
    if (!dec) { avformat_close_input(&fmt); return -1; }
    AVCodecContext *ctx = avcodec_alloc_context3(dec);
    avcodec_parameters_to_context(ctx, st->codecpar);
    if (avcodec_open2(ctx, dec, NULL) < 0) {
        avcodec_free_context(&ctx);
        avformat_close_input(&fmt);
        return -1;
    }

    SwrContext *swr = NULL;
    AVChannelLayout out_ch = AV_CHANNEL_LAYOUT_STEREO;
    swr_alloc_set_opts2(&swr, &out_ch, AV_SAMPLE_FMT_FLT, 48000,
                        &ctx->ch_layout, ctx->sample_fmt, ctx->sample_rate, 0, NULL);
    if (!swr || swr_init(swr) < 0) {
        if (swr) swr_free(&swr);
        avcodec_free_context(&ctx);
        avformat_close_input(&fmt);
        return -1;
    }

    if (start_s > 0.1) {
        av_seek_frame(fmt, -1, (int64_t)((start_s - 0.1) * AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(ctx);
    }

    size_t cap = 48000 * 8;
    float *buf = malloc(cap * 2 * sizeof(float));
    size_t len = 0;

    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    double running_t = start_s > 0.1 ? (start_s - 0.1) : 0.0;
    double file_start = fmt->start_time != AV_NOPTS_VALUE && fmt->start_time > 0 ? (double)fmt->start_time / AV_TIME_BASE : 0.0;
    while (av_read_frame(fmt, pkt) >= 0) {
        if (pkt->stream_index == sidx) {
            if (avcodec_send_packet(ctx, pkt) == 0) {
                while (avcodec_receive_frame(ctx, fr) == 0) {
                    int64_t pts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
                    double fdur = (double)fr->nb_samples / (double)(ctx->sample_rate > 0 ? ctx->sample_rate : 48000);
                    double t = pts_val != AV_NOPTS_VALUE ? (double)pts_val * av_q2d(st->time_base) : running_t;
                    running_t = t + fdur;
                    if (end_s > 0.0 && t > end_s + 0.05) { av_packet_unref(pkt); goto done; }
                    if (t + fdur < start_s) continue;

                    /* A track that starts late, or has a hole, keeps its place against the video */
                    double hole = t - file_start - (start_s > 0.0 ? start_s : 0.0) - (double)len / 48000.0;
                    size_t pad = hole > (len == 0 ? 0.001 : 0.05) && hole < 86400.0 ? (size_t)(hole * 48000.0) : 0;

                    int max_out = swr_get_out_samples(swr, fr->nb_samples) + 64 + (int)pad;
                    if (len + (size_t)max_out > cap) {
                        cap = (len + (size_t)max_out) * 2;
                        float *nb = realloc(buf, cap * 2 * sizeof(float));
                        if (!nb) { free(buf); buf = NULL; av_packet_unref(pkt); goto done; }
                        buf = nb;
                    }
                    memset(buf + len * 2, 0, pad * 2 * sizeof(float));
                    len += pad;
                    max_out -= (int)pad;
                    uint8_t *dst[1] = { (uint8_t *)(buf + len * 2) };
                    int got = swr_convert(swr, dst, max_out, (const uint8_t **)fr->extended_data, fr->nb_samples);
                    if (got > 0) {
                        /* Trim leading samples before start_s */
                        if (t < start_s) {
                            int skip = (int)((start_s - t) * 48000.0);
                            if (skip >= got) {
                                got = 0;
                            } else if (skip > 0) {
                                memmove(buf + len * 2, buf + (len + (size_t)skip) * 2, (size_t)(got - skip) * 2 * sizeof(float));
                                got -= skip;
                            }
                        }
                        len += (size_t)got;
                    }
                }
            }
        }
        av_packet_unref(pkt);
    }

    /* Flush decoder and resampler tail */
    if (avcodec_send_packet(ctx, NULL) == 0) {
        while (avcodec_receive_frame(ctx, fr) == 0) {
            int max_out = swr_get_out_samples(swr, fr->nb_samples) + 64;
            if (len + (size_t)max_out > cap) {
                cap = (len + (size_t)max_out) * 2;
                float *nb = realloc(buf, cap * 2 * sizeof(float));
                if (!nb) { free(buf); buf = NULL; goto done; }
                buf = nb;
            }
            uint8_t *dst[1] = { (uint8_t *)(buf + len * 2) };
            int got = swr_convert(swr, dst, max_out, (const uint8_t **)fr->extended_data, fr->nb_samples);
            if (got > 0) len += (size_t)got;
        }
    }
    if (buf) {
        int delay = swr_get_out_samples(swr, 0) + 64;
        if (delay > 0) {
            if (len + (size_t)delay > cap) {
                cap = (len + (size_t)delay) * 2;
                float *nb = realloc(buf, cap * 2 * sizeof(float));
                if (nb) buf = nb;
            }
            if (buf && len + (size_t)delay <= cap) {
                uint8_t *dst[1] = { (uint8_t *)(buf + len * 2) };
                int got = swr_convert(swr, dst, delay, NULL, 0);
                if (got > 0) len += (size_t)got;
            }
        }
    }

done:
    if (end_s > start_s && buf) {
        size_t max_f = (size_t)((end_s - start_s) * 48000.0);
        if (len > max_f) len = max_f;
    }
    av_frame_free(&fr);
    av_packet_free(&pkt);
    swr_free(&swr);
    avcodec_free_context(&ctx);
    avformat_close_input(&fmt);

    if (!buf) return -1;
    *out_pcm = buf;
    *out_frames = len;
    return 0;
}

/* Compute `n_bins` peak amplitudes (0.0..1.0) for the Editor waveform */
int oc_media_waveform(const char *path, int audio_idx, float *out_bins, uint32_t n_bins) {
    if (!out_bins || n_bins == 0) return -1;
    memset(out_bins, 0, n_bins * sizeof(float));
    float *pcm = NULL;
    size_t frames = 0;
    if (oc_media_decode_audio(path, audio_idx, 0.0, 0.0, &pcm, &frames) < 0 || frames == 0) {
        free(pcm);
        return -1;
    }
    for (uint32_t b = 0; b < n_bins; b++) {
        size_t i0 = (size_t)((uint64_t)b * frames / n_bins);
        size_t i1 = (size_t)((uint64_t)(b + 1) * frames / n_bins);
        if (i1 <= i0) i1 = i0 + 1;
        if (i1 > frames) i1 = frames;
        float peak = 0.0f;
        for (size_t i = i0; i < i1; i++) {
            float v = fabsf(pcm[i * 2]);
            float v2 = fabsf(pcm[i * 2 + 1]);
            if (v2 > v) v = v2;
            if (v > peak) peak = v;
        }
        out_bins[b] = peak > 1.0f ? 1.0f : peak;
    }
    free(pcm);
    return 0;
}

/* ------------------------- Hardware Transcode for Smart-Cut & Discord Share ------------------------- */

typedef void (*OcProgressCb)(float frac, void *userdata);

/* Transcode video stream from [a, b] to H.264 MP4 using h264_nvenc -> h264_vaapi -> libx264 */
int oc_media_transcode_video(
    const char *src_path, const char *out_path,
    double a, double b,
    uint32_t dst_w, uint32_t dst_h, uint32_t dst_fps, uint32_t bitrate,
    int each_frame, OcProgressCb cb, void *userdata
) {
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *ifmt = NULL;
    if (avformat_open_input(&ifmt, src_path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(ifmt, NULL) < 0) { avformat_close_input(&ifmt); return -1; }

    int vidx = av_find_best_stream(ifmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) { avformat_close_input(&ifmt); return -1; }
    AVStream *ist = ifmt->streams[vidx];
    const AVCodec *dec = avcodec_find_decoder(ist->codecpar->codec_id);
    if (!dec) { avformat_close_input(&ifmt); return -1; }

    AVCodecContext *dctx = avcodec_alloc_context3(dec);
    avcodec_parameters_to_context(dctx, ist->codecpar);
    dctx->thread_count = 4;
    if (avcodec_open2(dctx, dec, NULL) < 0) {
        avcodec_free_context(&dctx);
        avformat_close_input(&ifmt);
        return -1;
    }

    /* Try h264_nvenc first, then libx264 */
    const AVCodec *enc = avcodec_find_encoder_by_name("h264_nvenc");
    AVCodecContext *ectx = NULL;
    int opened = 0;
    const char *candidates[2] = { "h264_nvenc", "libx264" };
    for (int ci = 0; ci < 2 && !opened; ci++) {
        enc = avcodec_find_encoder_by_name(candidates[ci]);
        if (!enc) continue;
        ectx = avcodec_alloc_context3(enc);
        ectx->width = (int)dst_w;
        ectx->height = (int)dst_h;
        ectx->time_base = (AVRational){1, (int)dst_fps};
        ectx->framerate = (AVRational){(int)dst_fps, 1};
        ectx->pix_fmt = AV_PIX_FMT_NV12;
        ectx->bit_rate = bitrate;
        ectx->rc_max_rate = bitrate * 2;
        ectx->rc_buffer_size = bitrate * 2;
        ectx->gop_size = (int)(dst_fps * 2);
        ectx->max_b_frames = each_frame ? 0 : 2;
        ectx->color_primaries = AVCOL_PRI_BT709;
        ectx->color_trc = AVCOL_TRC_BT709;
        ectx->colorspace = AVCOL_SPC_BT709;
        ectx->color_range = AVCOL_RANGE_MPEG;
        ectx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
        if (strcmp(candidates[ci], "h264_nvenc") == 0) {
            av_opt_set(ectx->priv_data, "preset", "p4", 0);
            av_opt_set(ectx->priv_data, "rc", "vbr", 0);
            av_opt_set(ectx->priv_data, "profile", each_frame ? "main" : "high", 0);
        } else {
            av_opt_set(ectx->priv_data, "preset", "veryfast", 0);
            av_opt_set(ectx->priv_data, "profile", each_frame ? "main" : "high", 0);
        }
        if (avcodec_open2(ectx, enc, NULL) == 0) {
            opened = 1;
        } else {
            avcodec_free_context(&ectx);
        }
    }
    if (!opened) {
        avcodec_free_context(&dctx);
        avformat_close_input(&ifmt);
        return -1;
    }

    AVFormatContext *ofmt = NULL;
    if (avformat_alloc_output_context2(&ofmt, NULL, "mp4", out_path) < 0) {
        avcodec_free_context(&ectx);
        avcodec_free_context(&dctx);
        avformat_close_input(&ifmt);
        return -1;
    }
    AVStream *ost = avformat_new_stream(ofmt, NULL);
    avcodec_parameters_from_context(ost->codecpar, ectx);
    ost->time_base = ectx->time_base;

    if (avio_open(&ofmt->pb, out_path, AVIO_FLAG_WRITE) < 0) {
        avformat_free_context(ofmt);
        avcodec_free_context(&ectx);
        avcodec_free_context(&dctx);
        avformat_close_input(&ifmt);
        return -1;
    }
    AVDictionary *opts = NULL;
    av_dict_set(&opts, "movflags", "+faststart", 0);
    if (avformat_write_header(ofmt, &opts) < 0) {
        av_dict_free(&opts);
        avio_closep(&ofmt->pb);
        avformat_free_context(ofmt);
        avcodec_free_context(&ectx);
        avcodec_free_context(&dctx);
        avformat_close_input(&ifmt);
        return -1;
    }
    av_dict_free(&opts);

    if (a > 0.05) {
        av_seek_frame(ifmt, -1, (int64_t)(a * AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(dctx);
    }

    struct SwsContext *sws = NULL;
    AVFrame *fr = av_frame_alloc();
    AVFrame *nv12 = av_frame_alloc();
    nv12->format = AV_PIX_FMT_NV12;
    nv12->width = (int)dst_w;
    nv12->height = (int)dst_h;
    av_frame_get_buffer(nv12, 32);

    AVPacket *ipkt = av_packet_alloc();
    AVPacket *opkt = av_packet_alloc();
    int64_t last_n = -1;
    int64_t total_written = 0;

    while (av_read_frame(ifmt, ipkt) >= 0) {
        if (ipkt->stream_index != vidx) { av_packet_unref(ipkt); continue; }
        if (avcodec_send_packet(dctx, ipkt) == 0) {
            while (avcodec_receive_frame(dctx, fr) == 0) {
                int64_t pts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
                double t = pts_val != AV_NOPTS_VALUE ? (double)pts_val * av_q2d(ist->time_base) : 0.0;
                if (t < a - 0.002) continue;
                if (t >= b - 0.001) { av_packet_unref(ipkt); goto flush_enc; }

                int64_t n = each_frame ? (last_n + 1) : (int64_t)floor((t - a) * (double)dst_fps + 0.01);
                if (n <= last_n) continue;

                if (!sws) {
                    sws = sws_getContext(fr->width, fr->height, (enum AVPixelFormat)fr->format,
                                         (int)dst_w, (int)dst_h, AV_PIX_FMT_NV12, SWS_BILINEAR, NULL, NULL, NULL);
                }
                av_frame_make_writable(nv12);
                sws_scale(sws, (const uint8_t *const *)fr->data, fr->linesize, 0, fr->height, nv12->data, nv12->linesize);
                nv12->color_primaries = AVCOL_PRI_BT709;
                nv12->color_trc = AVCOL_TRC_BT709;
                nv12->colorspace = AVCOL_SPC_BT709;
                nv12->color_range = AVCOL_RANGE_MPEG;

                for (int64_t k = last_n + 1; k <= n; k++) {
                    nv12->pts = k;
                    if (avcodec_send_frame(ectx, nv12) == 0) {
                        while (avcodec_receive_packet(ectx, opkt) == 0) {
                            av_packet_rescale_ts(opkt, ectx->time_base, ost->time_base);
                            opkt->stream_index = ost->index;
                            av_interleaved_write_frame(ofmt, opkt);
                            av_packet_unref(opkt);
                            total_written++;
                        }
                    }
                }
                last_n = n;
                if (cb && b > a) cb((float)((t - a) / (b - a)), userdata);
            }
        }
        av_packet_unref(ipkt);
    }

flush_enc:
    avcodec_send_frame(ectx, NULL);
    while (avcodec_receive_packet(ectx, opkt) == 0) {
        av_packet_rescale_ts(opkt, ectx->time_base, ost->time_base);
        opkt->stream_index = ost->index;
        av_interleaved_write_frame(ofmt, opkt);
        av_packet_unref(opkt);
        total_written++;
    }

    av_write_trailer(ofmt);
    if (sws) sws_freeContext(sws);
    av_packet_free(&ipkt);
    av_packet_free(&opkt);
    av_frame_free(&fr);
    av_frame_free(&nv12);
    avio_closep(&ofmt->pb);
    avformat_free_context(ofmt);
    avcodec_free_context(&ectx);
    avcodec_free_context(&dctx);
    avformat_close_input(&ifmt);
    return total_written > 0 ? 0 : -1;
}

/* ------------------------- PipeWire Playback Output for Viewer/Editor ------------------------- */

#define OC_MAX_PLAY_PARTS 6

typedef struct {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;

    pthread_mutex_t lock;
    float *tracks[OC_MAX_PLAY_PARTS + 1];      /* 0 = mix, 1..6 = separate tracks */
    size_t track_len[OC_MAX_PLAY_PARTS + 1];
    int has_parts;
    int ready;                                 /* oc_audio_out_start was called */
    size_t pos;                                /* current sample index at 48kHz */
    int playing;
    float master_gain;                         /* 0..2 */
    float volume;                              /* 0..1 */
    float part_gains[OC_MAX_PLAY_PARTS];       /* 0..2 */
    size_t loop_a;
    size_t loop_b;
} OcAudioOut;

static float soft_loud(float x, float gain) {
    float v = x * gain;
    float a = fabsf(v);
    if (a <= 0.8f) return v;
    return (v >= 0.0f ? 1.0f : -1.0f) * (0.8f + 0.2f * tanhf((a - 0.8f) / 0.2f));
}

static void on_play_process(void *userdata) {
    OcAudioOut *o = (OcAudioOut *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(o->stream);
    if (!b) return;
    struct spa_buffer *sb = b->buffer;
    int16_t *dst = sb->datas[0].data;
    if (!dst) { pw_stream_queue_buffer(o->stream, b); return; }

    uint32_t max_frames = sb->datas[0].maxsize / 4;
    uint32_t n = b->requested > 0 && b->requested < max_frames ? (uint32_t)b->requested : 1024;
    if (n > max_frames) n = max_frames;

    pthread_mutex_lock(&o->lock);
    if (!o->playing || !o->ready || (!o->tracks[0] && !o->has_parts)) {
        memset(dst, 0, n * 4);
    } else {
        size_t total = o->track_len[0];
        if (o->has_parts) {
            for (int k = 1; k <= OC_MAX_PLAY_PARTS; k++) if (o->track_len[k] > total) total = o->track_len[k];
        }
        size_t la = o->loop_a;
        size_t lb = (o->loop_b > la && o->loop_b <= total) ? o->loop_b : total;
        for (uint32_t i = 0; i < n; i++) {
            if (o->pos >= lb) o->pos = la;
            float l = 0.0f, r = 0.0f;
            if (o->has_parts) {
                for (int k = 0; k < OC_MAX_PLAY_PARTS; k++) {
                    if (o->tracks[k + 1] && o->pos < o->track_len[k + 1]) {
                        float g = o->part_gains[k];
                        l += o->tracks[k + 1][o->pos * 2] * g;
                        r += o->tracks[k + 1][o->pos * 2 + 1] * g;
                    }
                }
            } else if (o->tracks[0] && o->pos < o->track_len[0]) {
                l = o->tracks[0][o->pos * 2];
                r = o->tracks[0][o->pos * 2 + 1];
            }
            l = soft_loud(l, o->master_gain) * o->volume;
            r = soft_loud(r, o->master_gain) * o->volume;
            if (l > 1.0f) l = 1.0f; else if (l < -1.0f) l = -1.0f;
            if (r > 1.0f) r = 1.0f; else if (r < -1.0f) r = -1.0f;
            dst[i * 2]     = (int16_t)(l * 32767.0f);
            dst[i * 2 + 1] = (int16_t)(r * 32767.0f);
            o->pos++;
        }
    }
    pthread_mutex_unlock(&o->lock);

    sb->datas[0].chunk->offset = 0;
    sb->datas[0].chunk->stride = 4;
    sb->datas[0].chunk->size = n * 4;
    pw_stream_queue_buffer(o->stream, b);
}

static const struct pw_stream_events play_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_play_process,
};

OcAudioOut *oc_audio_out_open(void) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }
    OcAudioOut *o = calloc(1, sizeof(OcAudioOut));
    if (!o) return NULL;
    pthread_mutex_init(&o->lock, NULL);
    o->master_gain = 1.0f;
    o->volume = 0.8f;
    for (int i = 0; i < OC_MAX_PLAY_PARTS; i++) o->part_gains[i] = 1.0f;

    o->loop = pw_thread_loop_new("quantize-pw-play", NULL);
    if (!o->loop) { free(o); return NULL; }
    pw_thread_loop_lock(o->loop);
    if (pw_thread_loop_start(o->loop) < 0) {
        pw_thread_loop_unlock(o->loop);
        pw_thread_loop_destroy(o->loop);
        free(o);
        return NULL;
    }
    o->ctx = pw_context_new(pw_thread_loop_get_loop(o->loop), NULL, 0);
    o->core = pw_context_connect(o->ctx, NULL, 0);
    if (!o->core) {
        pw_thread_loop_unlock(o->loop);
        pw_thread_loop_stop(o->loop);
        pw_context_destroy(o->ctx);
        pw_thread_loop_destroy(o->loop);
        free(o);
        return NULL;
    }
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Movie",
        PW_KEY_APP_NAME, "Quantize",
        NULL);
    o->stream = pw_stream_new(o->core, "Quantize Player", props);
    pw_stream_add_listener(o->stream, &o->listener, &play_events, o);
    uint8_t buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    struct spa_audio_info_raw info = {0};
    info.format = SPA_AUDIO_FORMAT_S16;
    info.rate = 48000;
    info.channels = 2;
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);
    pw_stream_connect(o->stream, PW_DIRECTION_OUTPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS, params, 1);
    pw_thread_loop_unlock(o->loop);
    return o;
}

/* Copies `pcm`. */
void oc_audio_out_set_track(OcAudioOut *o, int idx, const float *pcm, size_t frames) {
    if (!o || idx < 0 || idx > OC_MAX_PLAY_PARTS) return;
    float *copy = malloc(frames * 2 * sizeof(float) + 1);
    if (!copy) return;
    if (frames > 0) memcpy(copy, pcm, frames * 2 * sizeof(float));
    pthread_mutex_lock(&o->lock);
    float *old = o->tracks[idx];
    o->tracks[idx] = copy;
    o->track_len[idx] = frames;
    pthread_mutex_unlock(&o->lock);
    free(old);
}

/* Play the mix or the parts now, from `pos_s`, or without a jump if it is negative. */
void oc_audio_out_start(OcAudioOut *o, int has_parts, double pos_s) {
    if (!o) return;
    pthread_mutex_lock(&o->lock);
    o->has_parts = has_parts;
    if (pos_s >= 0.0) o->pos = (size_t)(pos_s * 48000.0);
    o->ready = 1;
    pthread_mutex_unlock(&o->lock);
}

void oc_audio_out_set_part_gain(OcAudioOut *o, int idx, float gain) {
    if (!o || idx < 0 || idx >= OC_MAX_PLAY_PARTS) return;
    pthread_mutex_lock(&o->lock);
    if (gain >= 0.0f) o->part_gains[idx] = gain;
    pthread_mutex_unlock(&o->lock);
}

void oc_audio_out_control(OcAudioOut *o, int playing, double seek_s, float vol, float gain,
                          float g0, float g1, float g2, double loop_a, double loop_b) {
    if (!o) return;
    pthread_mutex_lock(&o->lock);
    if (playing >= 0) o->playing = playing;
    if (seek_s >= 0.0) o->pos = (size_t)(seek_s * 48000.0);
    if (vol >= 0.0f) o->volume = vol;
    if (gain >= 0.0f) o->master_gain = gain;
    if (g0 >= 0.0f) o->part_gains[0] = g0;
    if (g1 >= 0.0f) o->part_gains[1] = g1;
    if (g2 >= 0.0f) o->part_gains[2] = g2;
    if (loop_a >= 0.0) o->loop_a = (size_t)(loop_a * 48000.0);
    if (loop_b >= 0.0) o->loop_b = (size_t)(loop_b * 48000.0);
    pthread_mutex_unlock(&o->lock);
}

double oc_audio_out_pos(OcAudioOut *o) {
    if (!o) return 0.0;
    pthread_mutex_lock(&o->lock);
    double t = (double)o->pos / 48000.0;
    pthread_mutex_unlock(&o->lock);
    return t;
}

void oc_audio_out_close(OcAudioOut *o) {
    if (!o) return;
    if (o->loop) {
        pw_thread_loop_lock(o->loop);
        if (o->stream) pw_stream_destroy(o->stream);
        if (o->core) pw_core_disconnect(o->core);
        if (o->ctx) pw_context_destroy(o->ctx);
        pw_thread_loop_unlock(o->loop);
        pw_thread_loop_stop(o->loop);
        pw_thread_loop_destroy(o->loop);
    }
    for (int i = 0; i <= OC_MAX_PLAY_PARTS; i++) free(o->tracks[i]);
    pthread_mutex_destroy(&o->lock);
    free(o);
}

/* ------------------------- Native-Res Hardware-Accelerated Streaming Video Player ------------------------- */

#define OC_VPIX_NV12    1
#define OC_VPIX_YUV420P 2
#define OC_VQUEUE_CAP   8

typedef struct {
    double pts;
    uint32_t w;
    uint32_t h;
    int fmt;        /* OC_VPIX_NV12 or OC_VPIX_YUV420P */
    int full_range; /* 1 = JPEG full range, 0 = MPEG limited range */
    int bt709;      /* 1 = BT.709, 0 = BT.601 */
    uint8_t *p0;
    uint8_t *p1;
    uint8_t *p2;
    size_t cap0, cap1, cap2;
    int stride0, stride1, stride2;
    uint64_t serial;
} OcVFrame;

typedef struct {
    double pts;
    uint32_t w;
    uint32_t h;
    int fmt;
    int full_range;
    int bt709;
    const uint8_t *p0;
    const uint8_t *p1;
    const uint8_t *p2;
    int stride0;
    int stride1;
    int stride2;
    uint64_t serial;
} OcVFrameView;

typedef struct {
    char *path;
    AVFormatContext *fmt;
    AVCodecContext *dec;
    AVBufferRef *hw_dev;
    enum AVPixelFormat hw_pix_fmt;
    int vidx;
    double fps;
    double duration;
    uint32_t w, h;
    char hw_name[24];

    pthread_t thread;
    int thread_started;
    pthread_mutex_t lock;
    pthread_cond_t cond_space;
    pthread_cond_t cond_frame;

    int quit;
    int playing;
    int seek_pending;
    int seek_fresh;
    double seek_target;
    int seek_exact;
    double loop_a;
    double loop_b;

    OcVFrame q[OC_VQUEUE_CAP];
    int q_head;
    int q_count;
    OcVFrame cur;
    uint64_t next_serial;
    int eof;
} OcVPlay;

static void vframe_free(OcVFrame *f) {
    free(f->p0); free(f->p1); free(f->p2);
    memset(f, 0, sizeof(*f));
}

static int vframe_ensure(uint8_t **ptr, size_t *cap, size_t need) {
    if (*cap >= need && *ptr) return 0;
    uint8_t *nb = realloc(*ptr, need);
    if (!nb) return -1;
    *ptr = nb;
    *cap = need;
    return 0;
}

static enum AVPixelFormat vplay_get_hw_format(AVCodecContext *ctx, const enum AVPixelFormat *pix_fmts) {
    OcVPlay *vp = (OcVPlay *)ctx->opaque;
    if (vp && vp->hw_pix_fmt != AV_PIX_FMT_NONE) {
        for (const enum AVPixelFormat *p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
            if (*p == vp->hw_pix_fmt) return *p;
        }
    }
    return pix_fmts[0];
}

static int vplay_open_decoder(OcVPlay *vp, int try_hw) {
    AVStream *st = vp->fmt->streams[vp->vidx];
    const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
    if (!codec) return -1;

    vp->hw_pix_fmt = AV_PIX_FMT_NONE;
    if (vp->hw_dev) { av_buffer_unref(&vp->hw_dev); vp->hw_dev = NULL; }
    snprintf(vp->hw_name, sizeof(vp->hw_name), "CPU");

    if (try_hw) {
        static const struct {
            enum AVHWDeviceType type;
            const char *label;
        } hw_list[] = {
            { AV_HWDEVICE_TYPE_CUDA,  "NVDEC"  },
            { AV_HWDEVICE_TYPE_VAAPI, "VA-API" },
        };
        for (size_t i = 0; i < sizeof(hw_list) / sizeof(hw_list[0]); i++) {
            enum AVPixelFormat found = AV_PIX_FMT_NONE;
            for (int c = 0;; c++) {
                const AVCodecHWConfig *cfg = avcodec_get_hw_config(codec, c);
                if (!cfg) break;
                if ((cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) && cfg->device_type == hw_list[i].type) {
                    found = cfg->pix_fmt;
                    break;
                }
            }
            if (found == AV_PIX_FMT_NONE) continue;
            AVBufferRef *dev = NULL;
            if (av_hwdevice_ctx_create(&dev, hw_list[i].type, NULL, NULL, 0) == 0) {
                vp->hw_dev = dev;
                vp->hw_pix_fmt = found;
                snprintf(vp->hw_name, sizeof(vp->hw_name), "%s", hw_list[i].label);
                break;
            }
        }
    }

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) return -1;
    if (avcodec_parameters_to_context(ctx, st->codecpar) < 0) {
        avcodec_free_context(&ctx);
        return -1;
    }
    ctx->opaque = vp;
    if (vp->hw_dev) {
        ctx->hw_device_ctx = av_buffer_ref(vp->hw_dev);
        ctx->get_format = vplay_get_hw_format;
    } else {
        ctx->thread_count = 0; /* auto threads across all CPU cores */
        ctx->thread_type = FF_THREAD_FRAME | FF_THREAD_SLICE;
    }
    if (avcodec_open2(ctx, codec, NULL) < 0) {
        avcodec_free_context(&ctx);
        if (vp->hw_dev) {
            av_buffer_unref(&vp->hw_dev);
            vp->hw_dev = NULL;
            vp->hw_pix_fmt = AV_PIX_FMT_NONE;
            return vplay_open_decoder(vp, 0);
        }
        return -1;
    }
    vp->dec = ctx;
    return 0;
}

static int vplay_store_frame(OcVFrame *dst, const AVFrame *src, double pts, struct SwsContext **sws_fallback, uint64_t serial) {
    uint32_t w = (uint32_t)src->width;
    uint32_t h = (uint32_t)src->height;
    if (w == 0 || h == 0) return -1;

    dst->pts = pts;
    dst->w = w;
    dst->h = h;
    dst->full_range = (src->color_range == AVCOL_RANGE_JPEG) ? 1 : 0;
    dst->bt709 = (src->colorspace == AVCOL_SPC_BT470BG || src->colorspace == AVCOL_SPC_SMPTE170M) ? 0 : 1;
    dst->serial = serial;

    if (src->format == AV_PIX_FMT_NV12) {
        size_t y_bytes = (size_t)w * h;
        size_t uv_bytes = (size_t)w * ((h + 1) / 2);
        if (vframe_ensure(&dst->p0, &dst->cap0, y_bytes) < 0 || vframe_ensure(&dst->p1, &dst->cap1, uv_bytes) < 0) return -1;
        for (uint32_t r = 0; r < h; r++) {
            memcpy(dst->p0 + (size_t)r * w, src->data[0] + (size_t)r * (size_t)src->linesize[0], w);
        }
        uint32_t ch = (h + 1) / 2;
        for (uint32_t r = 0; r < ch; r++) {
            memcpy(dst->p1 + (size_t)r * w, src->data[1] + (size_t)r * (size_t)src->linesize[1], w);
        }
        dst->fmt = OC_VPIX_NV12;
        dst->stride0 = (int)w;
        dst->stride1 = (int)w;
        dst->stride2 = 0;
        return 0;
    }

    if (src->format == AV_PIX_FMT_YUV420P || src->format == AV_PIX_FMT_YUVJ420P) {
        if (src->format == AV_PIX_FMT_YUVJ420P) dst->full_range = 1;
        uint32_t cw = (w + 1) / 2;
        uint32_t ch = (h + 1) / 2;
        size_t y_bytes = (size_t)w * h;
        size_t c_bytes = (size_t)cw * ch;
        if (vframe_ensure(&dst->p0, &dst->cap0, y_bytes) < 0 ||
            vframe_ensure(&dst->p1, &dst->cap1, c_bytes) < 0 ||
            vframe_ensure(&dst->p2, &dst->cap2, c_bytes) < 0) return -1;
        for (uint32_t r = 0; r < h; r++) {
            memcpy(dst->p0 + (size_t)r * w, src->data[0] + (size_t)r * (size_t)src->linesize[0], w);
        }
        for (uint32_t r = 0; r < ch; r++) {
            memcpy(dst->p1 + (size_t)r * cw, src->data[1] + (size_t)r * (size_t)src->linesize[1], cw);
            memcpy(dst->p2 + (size_t)r * cw, src->data[2] + (size_t)r * (size_t)src->linesize[2], cw);
        }
        dst->fmt = OC_VPIX_YUV420P;
        dst->stride0 = (int)w;
        dst->stride1 = (int)cw;
        dst->stride2 = (int)cw;
        return 0;
    }

    /* Exotic pixel format (e.g. 10-bit or YUV444): convert at FULL native resolution to NV12 */
    *sws_fallback = sws_getCachedContext(
        *sws_fallback, (int)w, (int)h, (enum AVPixelFormat)src->format,
        (int)w, (int)h, AV_PIX_FMT_NV12, SWS_BILINEAR, NULL, NULL, NULL);
    if (!*sws_fallback) return -1;
    size_t y_bytes = (size_t)w * h;
    size_t uv_bytes = (size_t)w * ((h + 1) / 2);
    if (vframe_ensure(&dst->p0, &dst->cap0, y_bytes) < 0 || vframe_ensure(&dst->p1, &dst->cap1, uv_bytes) < 0) return -1;
    uint8_t *out_planes[2] = { dst->p0, dst->p1 };
    int out_strides[2] = { (int)w, (int)w };
    sws_scale(*sws_fallback, (const uint8_t *const *)src->data, src->linesize, 0, (int)h, out_planes, out_strides);
    dst->fmt = OC_VPIX_NV12;
    dst->stride0 = (int)w;
    dst->stride1 = (int)w;
    dst->stride2 = 0;
    return 0;
}

static int vplay_push_frame(OcVPlay *vp, const AVFrame *fr, AVFrame *sw_fr, double pts, struct SwsContext **sws_fb, int *decoded_any) {
    const AVFrame *use = fr;
    if (vp->hw_pix_fmt != AV_PIX_FMT_NONE && fr->format == vp->hw_pix_fmt) {
        av_frame_unref(sw_fr);
        if (av_hwframe_transfer_data(sw_fr, fr, 0) != 0) return 0;
        sw_fr->color_range = fr->color_range;
        sw_fr->colorspace = fr->colorspace;
        use = sw_fr;
    }

    pthread_mutex_lock(&vp->lock);
    while (!vp->quit && !vp->seek_pending && vp->q_count >= OC_VQUEUE_CAP) {
        pthread_cond_wait(&vp->cond_space, &vp->lock);
    }
    int pushed = 0;
    if (!vp->quit && !vp->seek_pending) {
        int tail = (vp->q_head + vp->q_count) % OC_VQUEUE_CAP;
        uint64_t ser = ++vp->next_serial;
        if (vplay_store_frame(&vp->q[tail], use, pts, sws_fb, ser) == 0) {
            vp->q_count++;
            *decoded_any = 1;
            pushed = 1;
            pthread_cond_broadcast(&vp->cond_frame);
        }
    }
    pthread_mutex_unlock(&vp->lock);
    return pushed;
}

static void *vplay_thread_main(void *arg) {
    OcVPlay *vp = (OcVPlay *)arg;
    AVStream *st = vp->fmt->streams[vp->vidx];
    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    AVFrame *sw_fr = av_frame_alloc();
    AVFrame *held_fr = av_frame_alloc();
    struct SwsContext *sws_fb = NULL;
    int decoded_any = 0;
    int dec_valid = 0;
    double dec_pts = 0.0;
    int seek_mode = 0;       /* 0 = none/keyframe, 1 = exact >= target-half_f, 2 = exact last frame < target */
    double skip_until = -1.0;
    int has_held = 0;
    double held_pts = 0.0;

    while (1) {
        pthread_mutex_lock(&vp->lock);
        while (!vp->quit && !vp->seek_pending && (vp->q_count >= OC_VQUEUE_CAP || vp->eof)) {
            pthread_cond_wait(&vp->cond_space, &vp->lock);
        }
        if (vp->quit) {
            pthread_mutex_unlock(&vp->lock);
            break;
        }
        int do_seek = vp->seek_pending;
        double seek_t = vp->seek_target;
        int seek_exact = vp->seek_exact;
        double loop_a = vp->loop_a;
        int is_playing = vp->playing;
        int was_eof = vp->eof;
        if (do_seek) {
            vp->seek_pending = 0;
            vp->q_head = 0;
            vp->q_count = 0;
            vp->eof = 0;
        }
        pthread_mutex_unlock(&vp->lock);

        if (do_seek) {
            av_frame_unref(held_fr);
            has_held = 0;
            double half_f = 0.5 / (vp->fps > 1.0 ? vp->fps : 60.0);
            /* Forward fast-path: if exact target is shortly ahead of our decoder state, keep decoding forward without flushing! */
            int forward_fast = (seek_exact == 1 && !was_eof && dec_valid &&
                                seek_t > dec_pts + half_f * 0.5 &&
                                seek_t <= dec_pts + 2.5);
            if (!forward_fast) {
                double seek_anchor = (seek_exact == 2) ? (seek_t - 0.05) : seek_t;
                int64_t ts = (int64_t)(seek_anchor * (double)AV_TIME_BASE);
                if (ts < 0) ts = 0;
                av_seek_frame(vp->fmt, -1, ts, AVSEEK_FLAG_BACKWARD);
                avcodec_flush_buffers(vp->dec);
                dec_valid = 0;
            }
            if (seek_exact == 2) {
                seek_mode = 2;
                skip_until = seek_t;
            } else if (seek_exact == 1) {
                seek_mode = 1;
                skip_until = seek_t - half_f;
            } else {
                seek_mode = 0;
                skip_until = -1.0;
            }
        }

        int r = av_read_frame(vp->fmt, pkt);
        if (r < 0) {
            /* Flush remaining buffered frames from decoder */
            avcodec_send_packet(vp->dec, NULL);
            while (avcodec_receive_frame(vp->dec, fr) == 0) {
                int64_t ts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
                double pts = ts_val != AV_NOPTS_VALUE ? (double)ts_val * av_q2d(st->time_base) : dec_pts;
                dec_pts = pts;
                dec_valid = 1;
                pthread_mutex_lock(&vp->lock);
                int aborted = vp->quit || vp->seek_pending;
                pthread_mutex_unlock(&vp->lock);
                if (aborted) break;

                if (seek_mode == 2) {
                    if (pts < skip_until) {
                        av_frame_unref(held_fr);
                        av_frame_ref(held_fr, fr);
                        held_pts = pts;
                        has_held = 1;
                        continue;
                    }
                    if (has_held) {
                        vplay_push_frame(vp, held_fr, sw_fr, held_pts, &sws_fb, &decoded_any);
                        av_frame_unref(held_fr);
                        has_held = 0;
                    }
                    seek_mode = 0;
                    skip_until = -1.0;
                } else if (seek_mode == 1) {
                    if (pts < skip_until) {
                        av_frame_unref(held_fr);
                        av_frame_ref(held_fr, fr);
                        held_pts = pts;
                        has_held = 1;
                        continue;
                    }
                    av_frame_unref(held_fr);
                    has_held = 0;
                    seek_mode = 0;
                    skip_until = -1.0;
                }
                vplay_push_frame(vp, fr, sw_fr, pts, &sws_fb, &decoded_any);
            }

            /* If an exact seek overshot the last frame (e.g. dragging TrimB to 100%), emit the true final frame! */
            if (has_held) {
                vplay_push_frame(vp, held_fr, sw_fr, held_pts, &sws_fb, &decoded_any);
                av_frame_unref(held_fr);
                has_held = 0;
            }
            seek_mode = 0;
            skip_until = -1.0;

            pthread_mutex_lock(&vp->lock);
            int cur_playing = vp->playing;
            double cur_loop_a = vp->loop_a;
            int pending = vp->seek_pending || vp->quit;
            if (!pending && (!cur_playing || !decoded_any)) {
                vp->eof = 1;
                pthread_cond_broadcast(&vp->cond_frame);
            }
            pthread_mutex_unlock(&vp->lock);

            if (!pending && cur_playing && decoded_any) {
                /* Seamlessly wrap around to loop_a only during active playback */
                av_seek_frame(vp->fmt, -1, (int64_t)(cur_loop_a * (double)AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
                avcodec_flush_buffers(vp->dec);
                dec_valid = 0;
                if (cur_loop_a > 0.05) {
                    seek_mode = 1;
                    skip_until = cur_loop_a - 0.5 / (vp->fps > 1.0 ? vp->fps : 60.0);
                }
            }
            continue;
        }

        if (pkt->stream_index != vp->vidx) {
            av_packet_unref(pkt);
            continue;
        }

        int send_rc = avcodec_send_packet(vp->dec, pkt);
        av_packet_unref(pkt);
        if (send_rc < 0 && !decoded_any && vp->hw_dev) {
            /* Hardware decode unsupported for this profile; fall back to CPU decoder seamlessly */
            avcodec_free_context(&vp->dec);
            if (vplay_open_decoder(vp, 0) == 0) {
                av_seek_frame(vp->fmt, -1, (int64_t)(loop_a * (double)AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
                dec_valid = 0;
                continue;
            }
        }
        if (send_rc < 0) continue;

        while (avcodec_receive_frame(vp->dec, fr) == 0) {
            int64_t ts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
            double pts = ts_val != AV_NOPTS_VALUE ? (double)ts_val * av_q2d(st->time_base) : dec_pts;
            dec_pts = pts;
            dec_valid = 1;

            /* Abort stale seek immediately if user dragged to a newer timestamp */
            pthread_mutex_lock(&vp->lock);
            int aborted = vp->quit || vp->seek_pending;
            int cur_playing = vp->playing;
            double cur_loop_a = vp->loop_a;
            double cur_loop_b = vp->loop_b;
            pthread_mutex_unlock(&vp->lock);
            if (aborted) break;

            if (seek_mode == 2) {
                if (pts < skip_until) {
                    av_frame_unref(held_fr);
                    av_frame_ref(held_fr, fr);
                    held_pts = pts;
                    has_held = 1;
                    continue;
                }
                if (has_held) {
                    vplay_push_frame(vp, held_fr, sw_fr, held_pts, &sws_fb, &decoded_any);
                    av_frame_unref(held_fr);
                    has_held = 0;
                }
                seek_mode = 0;
                skip_until = -1.0;
            } else if (seek_mode == 1) {
                if (pts < skip_until) {
                    av_frame_unref(held_fr);
                    av_frame_ref(held_fr, fr);
                    held_pts = pts;
                    has_held = 1;
                    continue;
                }
                av_frame_unref(held_fr);
                has_held = 0;
                seek_mode = 0;
                skip_until = -1.0;
            }

            if (cur_playing && cur_loop_b > cur_loop_a + 0.1 && pts > cur_loop_b + 0.05) {
                av_seek_frame(vp->fmt, -1, (int64_t)(cur_loop_a * (double)AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
                avcodec_flush_buffers(vp->dec);
                dec_valid = 0;
                if (cur_loop_a > 0.05) {
                    seek_mode = 1;
                    skip_until = cur_loop_a - 0.5 / (vp->fps > 1.0 ? vp->fps : 60.0);
                }
                break;
            }

            vplay_push_frame(vp, fr, sw_fr, pts, &sws_fb, &decoded_any);
            (void)is_playing;
        }
    }

    if (sws_fb) sws_freeContext(sws_fb);
    av_frame_free(&held_fr);
    av_frame_free(&sw_fr);
    av_frame_free(&fr);
    av_packet_free(&pkt);
    return NULL;
}

OcVPlay *oc_vplay_open(const char *path) {
    if (!path) return NULL;
    av_log_set_level(AV_LOG_ERROR);
    OcVPlay *vp = calloc(1, sizeof(OcVPlay));
    if (!vp) return NULL;
    vp->path = strdup(path);
    vp->hw_pix_fmt = AV_PIX_FMT_NONE;
    vp->playing = 1;
    pthread_mutex_init(&vp->lock, NULL);
    pthread_cond_init(&vp->cond_space, NULL);
    pthread_cond_init(&vp->cond_frame, NULL);

    if (avformat_open_input(&vp->fmt, path, NULL, NULL) < 0 || avformat_find_stream_info(vp->fmt, NULL) < 0) {
        if (vp->fmt) avformat_close_input(&vp->fmt);
        free(vp->path);
        pthread_cond_destroy(&vp->cond_frame);
        pthread_cond_destroy(&vp->cond_space);
        pthread_mutex_destroy(&vp->lock);
        free(vp);
        return NULL;
    }
    vp->vidx = av_find_best_stream(vp->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vp->vidx < 0 || vplay_open_decoder(vp, 1) < 0) {
        avformat_close_input(&vp->fmt);
        free(vp->path);
        pthread_cond_destroy(&vp->cond_frame);
        pthread_cond_destroy(&vp->cond_space);
        pthread_mutex_destroy(&vp->lock);
        free(vp);
        return NULL;
    }

    AVStream *st = vp->fmt->streams[vp->vidx];
    vp->w = (uint32_t)st->codecpar->width;
    vp->h = (uint32_t)st->codecpar->height;
    AVRational r = st->avg_frame_rate.num > 0 ? st->avg_frame_rate : st->r_frame_rate;
    vp->fps = (r.num > 0 && r.den > 0) ? ((double)r.num / (double)r.den) : 60.0;
    vp->duration = vp->fmt->duration > 0 ? (double)vp->fmt->duration / (double)AV_TIME_BASE : 0.0;
    if (vp->duration <= 0.0 && st->duration > 0 && st->time_base.den > 0) {
        vp->duration = (double)st->duration * av_q2d(st->time_base);
    }
    vp->loop_a = 0.0;
    vp->loop_b = vp->duration;

    if (pthread_create(&vp->thread, NULL, vplay_thread_main, vp) == 0) {
        vp->thread_started = 1;
        /* Wait briefly (up to 150 ms) for frame 0 so opening a clip shows frame 0 immediately */
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        ts.tv_nsec += 150 * 1000 * 1000;
        if (ts.tv_nsec >= 1000000000L) { ts.tv_sec++; ts.tv_nsec -= 1000000000L; }
        pthread_mutex_lock(&vp->lock);
        while (vp->q_count == 0 && !vp->eof) {
            if (pthread_cond_timedwait(&vp->cond_frame, &vp->lock, &ts) != 0) break;
        }
        if (vp->q_count > 0) {
            OcVFrame tmp = vp->cur;
            vp->cur = vp->q[vp->q_head];
            vp->q[vp->q_head] = tmp;
            vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
            vp->q_count--;
            pthread_cond_signal(&vp->cond_space);
        }
        pthread_mutex_unlock(&vp->lock);
    }
    return vp;
}

const char *oc_vplay_hw_name(OcVPlay *vp) {
    return vp ? vp->hw_name : "CPU";
}

void oc_vplay_set_loop(OcVPlay *vp, double loop_a, double loop_b) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->loop_a = loop_a;
    vp->loop_b = loop_b;
    pthread_mutex_unlock(&vp->lock);
}

void oc_vplay_set_playing(OcVPlay *vp, int playing) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->playing = playing ? 1 : 0;
    if (vp->playing && vp->eof) {
        vp->eof = 0;
        pthread_cond_signal(&vp->cond_space);
    }
    pthread_mutex_unlock(&vp->lock);
}

void oc_vplay_seek(OcVPlay *vp, double target_s, int exact) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->seek_target = target_s;
    vp->seek_exact = exact;
    vp->seek_pending = 1;
    vp->seek_fresh = 1;
    vp->q_head = 0;
    vp->q_count = 0;
    pthread_cond_signal(&vp->cond_space);
    pthread_mutex_unlock(&vp->lock);
}

/* Instant 0ms +1 frame step from lookahead queue when available. Returns 1 and writes PTS on success. */
int oc_vplay_step_forward(OcVPlay *vp, double *out_pts) {
    if (!vp) return 0;
    int ok = 0;
    pthread_mutex_lock(&vp->lock);
    if (!vp->seek_pending && !vp->seek_fresh && vp->q_count > 0) {
        OcVFrame tmp = vp->cur;
        vp->cur = vp->q[vp->q_head];
        vp->q[vp->q_head] = tmp;
        vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
        vp->q_count--;
        if (out_pts) *out_pts = vp->cur.pts;
        pthread_cond_signal(&vp->cond_space);
        ok = 1;
    }
    pthread_mutex_unlock(&vp->lock);
    return ok;
}

double oc_vplay_cur_pts(OcVPlay *vp) {
    if (!vp) return -1.0;
    pthread_mutex_lock(&vp->lock);
    double p = (vp->cur.w > 0 && vp->cur.h > 0) ? vp->cur.pts : -1.0;
    pthread_mutex_unlock(&vp->lock);
    return p;
}

int oc_vplay_is_seeking(OcVPlay *vp) {
    if (!vp) return 0;
    pthread_mutex_lock(&vp->lock);
    int s = (vp->seek_pending || vp->seek_fresh) ? 1 : 0;
    pthread_mutex_unlock(&vp->lock);
    return s;
}

/* Advance `vp->cur` to match `clock_s` (returns 1 if a new frame was popped). */
int oc_vplay_advance(OcVPlay *vp, double clock_s) {
    if (!vp) return 0;
    int updated = 0;
    pthread_mutex_lock(&vp->lock);
    if (vp->seek_fresh && !vp->seek_pending && vp->q_count > 0) {
        OcVFrame tmp = vp->cur;
        vp->cur = vp->q[vp->q_head];
        vp->q[vp->q_head] = tmp;
        vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
        vp->q_count--;
        vp->seek_fresh = 0;
        updated = 1;
    } else if (vp->playing && !vp->seek_pending && !vp->seek_fresh) {
        while (vp->q_count > 0) {
            double next_pts = vp->q[vp->q_head].pts;
            /* Handle loop wrap-around cleanly (next_pts jumped back to loop_a while clock_s wrapped) */
            if (next_pts <= clock_s + 0.004 || (vp->cur.pts > clock_s + 0.25 && next_pts <= clock_s + 0.15)) {
                OcVFrame tmp = vp->cur;
                vp->cur = vp->q[vp->q_head];
                vp->q[vp->q_head] = tmp;
                vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
                vp->q_count--;
                updated = 1;
            } else {
                break;
            }
        }
    }
    if (updated) pthread_cond_signal(&vp->cond_space);
    pthread_mutex_unlock(&vp->lock);
    return updated;
}

/* Lock current native-res frame for zero-copy GPU texture upload. Pair with `oc_vplay_unlock_frame`. */
int oc_vplay_lock_frame(OcVPlay *vp, OcVFrameView *out) {
    if (!vp || !out) return 0;
    pthread_mutex_lock(&vp->lock);
    if (vp->cur.w == 0 || vp->cur.h == 0 || !vp->cur.p0) {
        pthread_mutex_unlock(&vp->lock);
        return 0;
    }
    out->pts = vp->cur.pts;
    out->w = vp->cur.w;
    out->h = vp->cur.h;
    out->fmt = vp->cur.fmt;
    out->full_range = vp->cur.full_range;
    out->bt709 = vp->cur.bt709;
    out->p0 = vp->cur.p0;
    out->p1 = vp->cur.p1;
    out->p2 = vp->cur.p2;
    out->stride0 = vp->cur.stride0;
    out->stride1 = vp->cur.stride1;
    out->stride2 = vp->cur.stride2;
    out->serial = vp->cur.serial;
    return 1;
}

void oc_vplay_unlock_frame(OcVPlay *vp) {
    if (vp) pthread_mutex_unlock(&vp->lock);
}

/* Convert current native-res frame to RGBA (used only for headless `--shots` or softbuffer fallback). */
int oc_vplay_copy_rgba(OcVPlay *vp, uint32_t max_w, uint8_t **out_rgba, uint32_t *out_w, uint32_t *out_h) {
    OcVFrameView v;
    if (!oc_vplay_lock_frame(vp, &v)) return -1;
    uint32_t dw = (max_w > 0 && max_w < v.w) ? max_w : v.w;
    uint32_t dh = (uint32_t)((uint64_t)v.h * dw / (uint64_t)v.w);
    if (dh < 2) dh = 2;
    enum AVPixelFormat sfmt = (v.fmt == OC_VPIX_NV12) ? AV_PIX_FMT_NV12 : AV_PIX_FMT_YUV420P;
    struct SwsContext *sws = sws_getContext((int)v.w, (int)v.h, sfmt, (int)dw, (int)dh, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL);
    int rc = -1;
    if (sws) {
        uint8_t *buf = malloc((size_t)dw * dh * 4);
        if (buf) {
            const uint8_t *src[3] = { v.p0, v.p1, v.p2 };
            int sstr[3] = { v.stride0, v.stride1, v.stride2 };
            uint8_t *dst[1] = { buf };
            int dstr[1] = { (int)(dw * 4) };
            sws_scale(sws, src, sstr, 0, (int)v.h, dst, dstr);
            *out_rgba = buf;
            *out_w = dw;
            *out_h = dh;
            rc = 0;
        }
        sws_freeContext(sws);
    }
    oc_vplay_unlock_frame(vp);
    return rc;
}

void oc_vplay_close(OcVPlay *vp) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->quit = 1;
    pthread_cond_broadcast(&vp->cond_space);
    pthread_cond_broadcast(&vp->cond_frame);
    pthread_mutex_unlock(&vp->lock);
    if (vp->thread_started) pthread_join(vp->thread, NULL);
    for (int i = 0; i < OC_VQUEUE_CAP; i++) vframe_free(&vp->q[i]);
    vframe_free(&vp->cur);
    if (vp->dec) avcodec_free_context(&vp->dec);
    if (vp->hw_dev) av_buffer_unref(&vp->hw_dev);
    if (vp->fmt) avformat_close_input(&vp->fmt);
    free(vp->path);
    pthread_cond_destroy(&vp->cond_frame);
    pthread_cond_destroy(&vp->cond_space);
    pthread_mutex_destroy(&vp->lock);
    free(vp);
}
