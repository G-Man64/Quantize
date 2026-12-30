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
    int sample_rate;
    int is_default;
    char name[128];
    char codec[32];
} OcAudioTrackInfo;

/* Probe stream-level colorimetry, HDR transfer, bitrate, and pixel format for a video file. */
int oc_media_probe_video_meta(
    const char *path,
    int *out_cs,
    int *out_trc,
    int64_t *out_bitrate,
    char *out_pix_fmt,
    int pix_fmt_cap
) {
    if (!path) return -1;
    av_log_set_level(AV_LOG_ERROR);
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(fmt, NULL) < 0) {
        avformat_close_input(&fmt);
        return -1;
    }
    int vidx = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) {
        avformat_close_input(&fmt);
        return -1;
    }
    AVStream *st = fmt->streams[vidx];
    int cs = 1;
    if (st->codecpar->color_space == AVCOL_SPC_BT2020_NCL || st->codecpar->color_space == AVCOL_SPC_BT2020_CL) {
        cs = 2;
    } else if (st->codecpar->color_space == AVCOL_SPC_BT470BG || st->codecpar->color_space == AVCOL_SPC_SMPTE170M) {
        cs = 0;
    }
    int trc = 0;
    if (st->codecpar->color_trc == AVCOL_TRC_SMPTE2084) trc = 1;
    else if (st->codecpar->color_trc == AVCOL_TRC_ARIB_STD_B67) trc = 2;
    if (out_cs) *out_cs = cs;
    if (out_trc) *out_trc = trc;
    if (out_bitrate) *out_bitrate = fmt->bit_rate > 0 ? fmt->bit_rate : st->codecpar->bit_rate;
    if (out_pix_fmt && pix_fmt_cap > 0) {
        const char *pfn = av_get_pix_fmt_name((enum AVPixelFormat)st->codecpar->format);
        snprintf(out_pix_fmt, (size_t)pix_fmt_cap, "%s", pfn ? pfn : "");
    }
    avformat_close_input(&fmt);
    return 0;
}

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
        info->sample_rate = st->codecpar->sample_rate > 0 ? st->codecpar->sample_rate : 48000;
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
    if (swr) {
        /* High-precision sinc resampling & proper surround downmix normalization */
        av_opt_set_int(swr, "filter_size", 32, 0);
        av_opt_set_int(swr, "phase_shift", 10, 0);
        av_opt_set_double(swr, "cutoff", 0.97, 0);
        av_opt_set_int(swr, "linear_interp", 1, 0);
        av_opt_set_double(swr, "rematrix_maxval", 1.0, 0);
    }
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

/* ------------------------- Transcode for Smart-Cut & Discord Share ------------------------- */

/* Returns 0 to stop the transcode. */
typedef int (*OcProgressCb)(float frac, void *userdata);

enum {
    OC_RATE_FAST = 0,  /* one quick pass at a bitrate: h264_nvenc, else libx264 */
    OC_RATE_PASS1 = 1, /* libx264: measure the whole clip into `stats`, write no video */
    OC_RATE_PASS2 = 2, /* libx264: spend the bitrate where `stats` says it is needed */
    OC_RATE_PROBE = 3, /* libx264: how many bytes does constant quality `crf` need? writes no video */
    OC_RATE_GPU = 4,   /* h264_nvenc at its best quality, for FFmpeg builds without libx264 */
};

typedef struct {
    int mode;
    float crf;
    const char *preset;
    const char *stats;
    uint64_t bytes; /* out: size of the encoded pictures */
} OcRate;

#define OC_ERR_NO_ENCODER (-2)
#define OC_ERR_STOPPED (-3)

static AVCodecContext *open_h264(const char *name, const AVCodecParameters *src, const OcRate *rate,
                                 uint32_t w, uint32_t h, uint32_t fps, uint32_t bitrate, int each_frame) {
    const AVCodec *enc = avcodec_find_encoder_by_name(name);
    if (!enc) return NULL;
    AVCodecContext *c = avcodec_alloc_context3(enc);
    if (!c) return NULL;
    int nvenc = strcmp(name, "h264_nvenc") == 0;
    c->width = (int)w;
    c->height = (int)h;
    c->time_base = (AVRational){1, (int)fps};
    c->framerate = (AVRational){(int)fps, 1};
    c->pix_fmt = AV_PIX_FMT_NV12;
    c->color_primaries = AVCOL_PRI_BT709;
    c->color_trc = AVCOL_TRC_BT709;
    c->colorspace = AVCOL_SPC_BT709;
    c->color_range = AVCOL_RANGE_MPEG;
    c->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;

    const char *profile = "high";
    if (each_frame && src->codec_id == AV_CODEC_ID_H264) {
        if (src->profile == AV_PROFILE_H264_BASELINE || src->profile == AV_PROFILE_H264_CONSTRAINED_BASELINE) {
            profile = "baseline";
        } else if (src->profile == AV_PROFILE_H264_MAIN) {
            profile = "main";
        }
    }
    av_opt_set(c->priv_data, "profile", profile, 0);

    if (rate->mode == OC_RATE_FAST) {
        c->bit_rate = bitrate;
        c->rc_max_rate = (int64_t)bitrate * 2;
        c->rc_buffer_size = (int)FFMIN((int64_t)bitrate * 2, INT32_MAX);
        c->gop_size = (int)(fps * 2);
        c->max_b_frames = each_frame ? 0 : 2;
        av_opt_set(c->priv_data, "preset", nvenc ? "p4" : "veryfast", 0);
        if (nvenc) av_opt_set(c->priv_data, "rc", "vbr", 0);
    } else {
        /* A keyframe costs many times more than other frames, so only place them for seeking and scene cuts. */
        c->gop_size = (int)(fps * 5);
        if (rate->mode == OC_RATE_PROBE) {
            av_opt_set_double(c->priv_data, "crf", rate->crf, 0);
        } else {
            c->bit_rate = bitrate;
        }
        if (nvenc) {
            c->rc_max_rate = (int64_t)bitrate * 2;
            c->rc_buffer_size = (int)FFMIN((int64_t)bitrate * 2, INT32_MAX);
            av_opt_set(c->priv_data, "preset", "p7", 0);
            av_opt_set(c->priv_data, "tune", "hq", 0);
            av_opt_set(c->priv_data, "rc", "vbr", 0);
            av_opt_set(c->priv_data, "multipass", "fullres", 0);
            av_opt_set_int(c->priv_data, "spatial-aq", 1, 0);
            av_opt_set_int(c->priv_data, "rc-lookahead", 32, 0);
        } else {
            av_opt_set(c->priv_data, "preset", rate->preset ? rate->preset : "slower", 0);
        }
        if (rate->mode == OC_RATE_PASS1 || rate->mode == OC_RATE_PASS2) {
            c->flags |= rate->mode == OC_RATE_PASS1 ? AV_CODEC_FLAG_PASS1 : AV_CODEC_FLAG_PASS2;
            av_opt_set(c->priv_data, "stats", rate->stats, 0);
            /* As many reference frames as hardware decoders must support: level 4.2 up to 1080p, else 5.1. */
            int mbs = (int)(((w + 15) / 16) * ((h + 15) / 16));
            c->refs = av_clip((mbs <= 8704 ? 34816 : 184320) / mbs, 1, 8);
        }
    }
    if (avcodec_open2(c, enc, NULL) < 0) avcodec_free_context(&c);
    return c;
}

/* Send one frame (or NULL to flush) and write every packet that comes out. */
static int encode_write(AVCodecContext *ectx, AVFrame *fr, AVPacket *pkt, AVFormatContext *ofmt, AVStream *ost,
                        OcRate *rate, int64_t *written) {
    int rc = avcodec_send_frame(ectx, fr);
    if (rc < 0 && rc != AVERROR_EOF) return rc;
    while ((rc = avcodec_receive_packet(ectx, pkt)) == 0) {
        if (pkt->duration <= 0) pkt->duration = 1; /* else the last frame has no length */
        av_packet_rescale_ts(pkt, ectx->time_base, ost->time_base);
        pkt->stream_index = ost->index;
        rate->bytes += (uint64_t)pkt->size;
        rc = av_interleaved_write_frame(ofmt, pkt);
        av_packet_unref(pkt);
        if (rc < 0) return rc;
        (*written)++;
    }
    return rc == AVERROR(EAGAIN) || rc == AVERROR_EOF ? 0 : rc;
}

/* Transcode the video stream from [a, b) to an H.264 MP4. `out_path` is unused by the modes that write no video. */
int oc_media_transcode_video(
    const char *src_path, const char *out_path,
    double a, double b,
    uint32_t dst_w, uint32_t dst_h, uint32_t dst_fps, uint32_t bitrate,
    int each_frame, OcRate *rate, OcProgressCb cb, void *userdata
) {
    av_log_set_level(AV_LOG_ERROR);
    int ret = -1;
    int no_file = rate->mode == OC_RATE_PASS1 || rate->mode == OC_RATE_PROBE;
    AVFormatContext *ifmt = NULL, *ofmt = NULL;
    AVCodecContext *dctx = NULL, *ectx = NULL;
    struct SwsContext *sws = NULL;
    AVFrame *fr = NULL, *nv12 = NULL;
    AVPacket *ipkt = NULL, *opkt = NULL;
    AVDictionary *opts = NULL;
    rate->bytes = 0;

    if (avformat_open_input(&ifmt, src_path, NULL, NULL) < 0) return -1;
    if (avformat_find_stream_info(ifmt, NULL) < 0) goto done;

    int vidx = av_find_best_stream(ifmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) goto done;
    AVStream *ist = ifmt->streams[vidx];
    const AVCodec *dec = avcodec_find_decoder(ist->codecpar->codec_id);
    if (!dec) goto done;
    dctx = avcodec_alloc_context3(dec);
    avcodec_parameters_to_context(dctx, ist->codecpar);
    dctx->thread_count = rate->mode == OC_RATE_FAST ? 4 : 0;
    if (avcodec_open2(dctx, dec, NULL) < 0) goto done;

    if (rate->mode == OC_RATE_FAST || rate->mode == OC_RATE_GPU) {
        ectx = open_h264("h264_nvenc", ist->codecpar, rate, dst_w, dst_h, dst_fps, bitrate, each_frame);
    }
    if (!ectx && rate->mode != OC_RATE_GPU) {
        ectx = open_h264("libx264", ist->codecpar, rate, dst_w, dst_h, dst_fps, bitrate, each_frame);
    }
    if (!ectx) { ret = OC_ERR_NO_ENCODER; goto done; }

    if (avformat_alloc_output_context2(&ofmt, NULL, no_file ? "null" : "mp4", no_file ? NULL : out_path) < 0) goto done;
    AVStream *ost = avformat_new_stream(ofmt, NULL);
    avcodec_parameters_from_context(ost->codecpar, ectx);
    ost->time_base = ectx->time_base;
    if (!no_file && avio_open(&ofmt->pb, out_path, AVIO_FLAG_WRITE) < 0) goto done;
    if (!no_file) av_dict_set(&opts, "movflags", "+faststart", 0);
    if (avformat_write_header(ofmt, &opts) < 0) goto done;

    if (a > 0.05) {
        av_seek_frame(ifmt, -1, (int64_t)(a * AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(dctx);
    }

    fr = av_frame_alloc();
    nv12 = av_frame_alloc();
    nv12->format = AV_PIX_FMT_NV12;
    nv12->width = (int)dst_w;
    nv12->height = (int)dst_h;
    if (av_frame_get_buffer(nv12, 32) < 0) goto done;
    ipkt = av_packet_alloc();
    opkt = av_packet_alloc();

    int sws_how = rate->mode == OC_RATE_FAST ? SWS_BILINEAR : SWS_LANCZOS | SWS_ACCURATE_RND;
    int64_t last_n = -1;
    int64_t written = 0;
    int past_end = 0;

    while (!past_end) {
        /* At the end of the file, a NULL packet makes the decoder give back the frames that it still holds. */
        int eof = av_read_frame(ifmt, ipkt) < 0;
        if (!eof && ipkt->stream_index != vidx) { av_packet_unref(ipkt); continue; }
        int sent = avcodec_send_packet(dctx, eof ? NULL : ipkt);
        av_packet_unref(ipkt);
        while ((sent == 0 || eof) && avcodec_receive_frame(dctx, fr) == 0) {
            int64_t pts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
            double t = pts_val != AV_NOPTS_VALUE ? (double)pts_val * av_q2d(ist->time_base) : 0.0;
            if (t < a - 0.002) continue;
            if (t >= b - 0.001) { past_end = 1; break; }

            int64_t n = each_frame ? (last_n + 1) : (int64_t)floor((t - a) * (double)dst_fps + 0.01);
            if (n <= last_n) continue;

            sws = sws_getCachedContext(sws, fr->width, fr->height, (enum AVPixelFormat)fr->format,
                                       (int)dst_w, (int)dst_h, AV_PIX_FMT_NV12, sws_how, NULL, NULL, NULL);
            if (!sws || av_frame_make_writable(nv12) < 0) goto done;
            sws_scale(sws, (const uint8_t *const *)fr->data, fr->linesize, 0, fr->height, nv12->data, nv12->linesize);
            nv12->color_primaries = AVCOL_PRI_BT709;
            nv12->color_trc = AVCOL_TRC_BT709;
            nv12->colorspace = AVCOL_SPC_BT709;
            nv12->color_range = AVCOL_RANGE_MPEG;

            for (int64_t k = last_n + 1; k <= n; k++) {
                nv12->pts = k;
                if (encode_write(ectx, nv12, opkt, ofmt, ost, rate, &written) < 0) goto done;
            }
            last_n = n;
            if (cb && b > a && !cb((float)((t - a) / (b - a)), userdata)) { ret = OC_ERR_STOPPED; goto done; }
        }
        if (eof) break;
    }

    if (encode_write(ectx, NULL, opkt, ofmt, ost, rate, &written) < 0) goto done;
    if (av_write_trailer(ofmt) < 0) goto done;
    ret = written > 0 ? 0 : -1;

done:
    av_dict_free(&opts);
    if (sws) sws_freeContext(sws);
    av_packet_free(&ipkt);
    av_packet_free(&opkt);
    av_frame_free(&fr);
    av_frame_free(&nv12);
    if (ofmt) {
        if (!no_file) avio_closep(&ofmt->pb);
        avformat_free_context(ofmt);
    }
    /* Closing a first pass also finishes its stats file. */
    avcodec_free_context(&ectx);
    avcodec_free_context(&dctx);
    avformat_close_input(&ifmt);
    return ret;
}
