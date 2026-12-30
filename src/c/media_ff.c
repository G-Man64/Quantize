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
#define OC_WSOLA_WIN      1920 /* 40ms @ 48kHz */
#define OC_WSOLA_HOP      960  /* 20ms @ 48kHz (50% periodic Hann overlap -> unity sum) */
#define OC_WSOLA_SEARCH   240  /* +-5ms cross-correlation search */
#define OC_ASTREAM_RING   (48000 * 4) /* 4s ring buffer per track for long recordings */

static uint64_t oc_mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

typedef struct {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;

    pthread_mutex_t lock;
    pthread_cond_t stream_cond;

    /* In-memory decoded tracks (used for clips <= 300s to support FFT stem separation) */
    float *tracks[OC_MAX_PLAY_PARTS + 1];      /* 0 = mix, 1..6 = separate tracks */
    size_t track_len[OC_MAX_PLAY_PARTS + 1];
    int has_parts;
    int ready;                                 /* oc_audio_out_start was called */

    /* Live streaming ring decoder (used for long recordings > 300s -> <10MB RAM, instant startup) */
    int stream_mode;
    int stream_quit;
    int stream_started;
    pthread_t stream_thread;
    char *stream_path;
    int stream_aidx[OC_MAX_PLAY_PARTS];
    int stream_ntracks;
    size_t stream_total;
    float *stream_ring[OC_MAX_PLAY_PARTS];     /* each OC_ASTREAM_RING * 2 floats */
    int64_t stream_valid_start;                /* oldest sample available in ring */
    int64_t stream_valid_end;                  /* newest sample written across active tracks */
    int stream_seek_req;
    int64_t stream_seek_sample;

    /* Playback state & target parameters */
    double pos_f;                              /* current exact sample cursor at 48kHz */
    double speed;                              /* playback speed (0.25..4.0) */
    int playing;
    float master_gain;                         /* target 0..2 */
    float volume;                              /* target 0..1 */
    float part_gains[OC_MAX_PLAY_PARTS];       /* target 0..2 */
    size_t loop_a;
    size_t loop_b;

    /* Smoothed RT audio state (de-clicking & zipper-free sliders) */
    float cur_master_gain;
    float cur_volume;
    float cur_part_gains[OC_MAX_PLAY_PARTS];
    float env;                                 /* 0..1 de-click envelope */

    /* WSOLA pitch-preserving time-stretcher (active when speed != 1.0) */
    float wsola_win[OC_WSOLA_WIN];
    float wsola_ola[OC_WSOLA_WIN * 2];
    float wsola_out[OC_WSOLA_HOP * 2];
    int wsola_out_rd;
    int wsola_inited;
    double wsola_src_pos;
    int64_t wsola_prev_end;

    /* Latency-compensated sub-ms A/V sync clock */
    int clock_valid;
    double clock_pos_s;
    uint64_t clock_mono_ns;
    double clock_delay_s;
    double clock_last_reported;
} OcAudioOut;

/* Bit-transparent below -0.45 dBFS (0.95), smooth soft-knee peak protection above 0.95. */
static inline float soft_limit(float x) {
    float a = fabsf(x);
    if (a <= 0.95f) return x;
    return (x >= 0.0f ? 1.0f : -1.0f) * (0.95f + 0.05f * tanhf((a - 0.95f) / 0.05f));
}

static inline size_t audio_total_samples(const OcAudioOut *o) {
    if (o->stream_mode) return o->stream_total;
    size_t total = o->track_len[0];
    if (o->has_parts) {
        for (int k = 1; k <= OC_MAX_PLAY_PARTS; k++) {
            if (o->track_len[k] > total) total = o->track_len[k];
        }
    }
    return total;
}

static inline void audio_mix_sample_at(const OcAudioOut *o, int64_t idx, size_t la, size_t lb, float *out_l, float *out_r) {
    if (lb > la) {
        int64_t span = (int64_t)(lb - la);
        if (idx >= (int64_t)lb) {
            idx = (int64_t)la + ((idx - (int64_t)la) % span);
        } else if (idx < (int64_t)la) {
            int64_t d = (int64_t)la - idx;
            idx = (int64_t)lb - (d % span);
            if (idx >= (int64_t)lb) idx = (int64_t)la;
        }
    }
    if (idx < 0) { *out_l = 0.0f; *out_r = 0.0f; return; }

    float l = 0.0f, r = 0.0f;
    if (o->stream_mode) {
        if (idx >= o->stream_valid_start && idx < o->stream_valid_end) {
            size_t slot = (size_t)(idx % OC_ASTREAM_RING);
            for (int k = 0; k < o->stream_ntracks; k++) {
                if (o->stream_ring[k]) {
                    float g = o->cur_part_gains[k];
                    l += o->stream_ring[k][slot * 2] * g;
                    r += o->stream_ring[k][slot * 2 + 1] * g;
                }
            }
        }
    } else if (o->has_parts) {
        size_t u = (size_t)idx;
        for (int k = 0; k < OC_MAX_PLAY_PARTS; k++) {
            if (o->tracks[k + 1] && u < o->track_len[k + 1]) {
                float g = o->cur_part_gains[k];
                l += o->tracks[k + 1][u * 2] * g;
                r += o->tracks[k + 1][u * 2 + 1] * g;
            }
        }
    } else if (o->tracks[0] && (size_t)idx < o->track_len[0]) {
        size_t u = (size_t)idx;
        l = o->tracks[0][u * 2];
        r = o->tracks[0][u * 2 + 1];
    }
    *out_l = l;
    *out_r = r;
}

static inline float audio_mono_at(const OcAudioOut *o, int64_t idx, size_t la, size_t lb) {
    float l, r;
    audio_mix_sample_at(o, idx, la, lb, &l, &r);
    return 0.5f * (l + r);
}

static void wsola_synth_hop(OcAudioOut *o, size_t la, size_t lb) {
    if (!o->wsola_inited) {
        memset(o->wsola_ola, 0, sizeof(o->wsola_ola));
        int64_t start = (int64_t)llround(o->pos_f);
        for (int i = 0; i < OC_WSOLA_HOP; i++) {
            float l, r;
            audio_mix_sample_at(o, start + i, la, lb, &l, &r);
            o->wsola_ola[i * 2] = l;
            o->wsola_ola[i * 2 + 1] = r;
        }
        for (int i = OC_WSOLA_HOP; i < OC_WSOLA_WIN; i++) {
            float l, r;
            audio_mix_sample_at(o, start + i, la, lb, &l, &r);
            float w = o->wsola_win[i];
            o->wsola_ola[i * 2] = l * w;
            o->wsola_ola[i * 2 + 1] = r * w;
        }
        o->wsola_prev_end = start + OC_WSOLA_HOP;
        o->wsola_src_pos = o->pos_f + (double)OC_WSOLA_HOP * o->speed;
        o->wsola_inited = 1;
    } else {
        int64_t nom = (int64_t)llround(o->wsola_src_pos);
        /* Waveform similarity cross-correlation search around nominal analysis position */
        int best_d = 0;
        float best_corr = -1e30f;
        /* Subsample by 4 for ultra-low RT CPU (<15us per 20ms hop) */
        for (int d = -OC_WSOLA_SEARCH; d <= OC_WSOLA_SEARCH; d += 4) {
            float num = 0.0f, e_a = 1e-10f, e_b = 1e-10f;
            for (int k = 0; k < OC_WSOLA_HOP; k += 4) {
                float a = audio_mono_at(o, o->wsola_prev_end + k, la, lb);
                float b = audio_mono_at(o, nom + d + k, la, lb);
                num += a * b;
                e_a += a * a;
                e_b += b * b;
            }
            float score = num / sqrtf(e_a * e_b);
            if (score > best_corr) {
                best_corr = score;
                best_d = d;
            }
        }
        int64_t best_pos = nom + best_d;
        for (int i = 0; i < OC_WSOLA_WIN; i++) {
            float l, r;
            audio_mix_sample_at(o, best_pos + i, la, lb, &l, &r);
            float w = o->wsola_win[i];
            o->wsola_ola[i * 2] += l * w;
            o->wsola_ola[i * 2 + 1] += r * w;
        }
        o->wsola_prev_end = best_pos + OC_WSOLA_HOP;
        o->wsola_src_pos += (double)OC_WSOLA_HOP * o->speed;
        if (lb > la && o->wsola_src_pos >= (double)lb) {
            double span = (double)(lb - la);
            while (o->wsola_src_pos >= (double)lb) o->wsola_src_pos -= span;
        }
    }

    memcpy(o->wsola_out, o->wsola_ola, OC_WSOLA_HOP * 2 * sizeof(float));
    memmove(o->wsola_ola, o->wsola_ola + OC_WSOLA_HOP * 2, OC_WSOLA_HOP * 2 * sizeof(float));
    memset(o->wsola_ola + OC_WSOLA_HOP * 2, 0, OC_WSOLA_HOP * 2 * sizeof(float));
    o->wsola_out_rd = 0;
}

static void on_play_process(void *userdata) {
    OcAudioOut *o = (OcAudioOut *)userdata;
    struct pw_buffer *b = pw_stream_dequeue_buffer(o->stream);
    if (!b) return;
    struct spa_buffer *sb = b->buffer;
    float *dst = (float *)sb->datas[0].data;
    if (!dst) { pw_stream_queue_buffer(o->stream, b); return; }

    uint32_t max_frames = sb->datas[0].maxsize / 8;
    uint32_t n = b->requested > 0 && b->requested < max_frames ? (uint32_t)b->requested : 512;
    if (n > max_frames) n = max_frames;

    struct pw_time pwt;
    memset(&pwt, 0, sizeof(pwt));
    int has_pwt = (pw_stream_get_time_n(o->stream, &pwt, sizeof(pwt)) == 0);
    uint64_t now_ns = oc_mono_ns();

    pthread_mutex_lock(&o->lock);

    int has_data = o->stream_mode ? (o->stream_ntracks > 0) : (o->tracks[0] != NULL || o->has_parts);
    int active = (o->playing && o->ready && has_data);

    if (!active && o->env <= 0.0005f) {
        memset(dst, 0, n * 8);
        o->env = 0.0f;
        o->clock_valid = 0;
        pthread_mutex_unlock(&o->lock);
        sb->datas[0].chunk->offset = 0;
        sb->datas[0].chunk->stride = 8;
        sb->datas[0].chunk->size = n * 8;
        pw_stream_queue_buffer(o->stream, b);
        return;
    }

    size_t total = audio_total_samples(o);
    size_t la = o->loop_a;
    size_t lb = (o->loop_b > la && (total == 0 || o->loop_b <= total)) ? o->loop_b : total;
    if (lb <= la) lb = total > la ? total : la + 48000;

    /* Snapshot exact stream time at sample 0 of this output buffer for latency-compensated A/V clock */
    if (active) {
        double delay_s = 0.0;
        if (has_pwt && pwt.rate.denom > 0) {
            double graph_d = (double)pwt.delay * (double)pwt.rate.num / (double)pwt.rate.denom;
            double buf_d = (double)pwt.buffered / 48000.0;
            delay_s = graph_d + buf_d;
            if (delay_s < 0.0) delay_s = 0.0;
            if (delay_s > 0.25) delay_s = 0.25;
        } else {
            delay_s = (double)n / 48000.0;
        }
        o->clock_pos_s = o->pos_f / 48000.0;
        o->clock_mono_ns = now_ns;
        o->clock_delay_s = delay_s;
        o->clock_valid = 1;
    } else {
        o->clock_valid = 0;
    }

    const float env_step = 1.0f / 192.0f; /* 4ms click-free fade-in / fade-out */
    const float smooth = 0.004f;        /* ~5ms smooth slider interpolation */
    double sp = o->speed;
    int use_wsola = (sp >= 0.2 && sp <= 4.5 && fabs(sp - 1.0) >= 0.01);

    for (uint32_t i = 0; i < n; i++) {
        /* Smooth envelope & gain parameters per sample */
        if (active) {
            if (o->env < 1.0f) { o->env += env_step; if (o->env > 1.0f) o->env = 1.0f; }
        } else {
            if (o->env > 0.0f) { o->env -= env_step; if (o->env < 0.0f) o->env = 0.0f; }
        }
        o->cur_volume += (o->volume - o->cur_volume) * smooth;
        o->cur_master_gain += (o->master_gain - o->cur_master_gain) * smooth;
        for (int k = 0; k < OC_MAX_PLAY_PARTS; k++) {
            o->cur_part_gains[k] += (o->part_gains[k] - o->cur_part_gains[k]) * smooth;
        }

        if (o->env <= 0.0f) {
            dst[i * 2] = 0.0f;
            dst[i * 2 + 1] = 0.0f;
            continue;
        }

        float l = 0.0f, r = 0.0f;
        if (!use_wsola) {
            if (o->pos_f >= (double)lb) {
                o->pos_f = (double)la;
                o->env = 0.0f; /* smooth loop-wrap de-click */
                if (o->stream_mode) {
                    o->stream_seek_sample = (int64_t)la;
                    o->stream_seek_req = 1;
                    pthread_cond_signal(&o->stream_cond);
                }
            }
            audio_mix_sample_at(o, (int64_t)o->pos_f, la, lb, &l, &r);
            o->pos_f += 1.0;
        } else {
            if (o->wsola_out_rd >= OC_WSOLA_HOP) {
                wsola_synth_hop(o, la, lb);
            }
            l = o->wsola_out[o->wsola_out_rd * 2];
            r = o->wsola_out[o->wsola_out_rd * 2 + 1];
            o->wsola_out_rd++;
            o->pos_f += sp;
            if (o->pos_f >= (double)lb) {
                double span = (double)(lb - la);
                while (o->pos_f >= (double)lb) o->pos_f -= span;
                o->wsola_inited = 0;
                o->wsola_out_rd = OC_WSOLA_HOP;
                o->env = 0.0f;
                if (o->stream_mode) {
                    o->stream_seek_sample = (int64_t)o->pos_f;
                    o->stream_seek_req = 1;
                    pthread_cond_signal(&o->stream_cond);
                }
            }
        }

        float scale = o->cur_volume * o->env;
        l = soft_limit(l * o->cur_master_gain) * scale;
        r = soft_limit(r * o->cur_master_gain) * scale;
        if (l > 1.0f) l = 1.0f; else if (l < -1.0f) l = -1.0f;
        if (r > 1.0f) r = 1.0f; else if (r < -1.0f) r = -1.0f;
        dst[i * 2] = l;
        dst[i * 2 + 1] = r;
    }

    if (o->stream_mode) {
        /* Wake streaming decoder whenever lookahead drops below 2.0s */
        int64_t cur_s = (int64_t)o->pos_f;
        if (cur_s < o->stream_valid_start || cur_s + 48000 * 2 > o->stream_valid_end) {
            pthread_cond_signal(&o->stream_cond);
        }
    }

    pthread_mutex_unlock(&o->lock);

    sb->datas[0].chunk->offset = 0;
    sb->datas[0].chunk->stride = 8;
    sb->datas[0].chunk->size = n * 8;
    pw_stream_queue_buffer(o->stream, b);
}

static const struct pw_stream_events play_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_play_process,
};

/* Background multi-track FFmpeg audio streamer for long recordings (>300s) */
static void *audio_stream_thread_main(void *arg) {
    OcAudioOut *o = (OcAudioOut *)arg;
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, o->stream_path, NULL, NULL) < 0 || avformat_find_stream_info(fmt, NULL) < 0) {
        if (fmt) avformat_close_input(&fmt);
        return NULL;
    }

    int sidx[OC_MAX_PLAY_PARTS];
    AVCodecContext *dec[OC_MAX_PLAY_PARTS];
    SwrContext *swr[OC_MAX_PLAY_PARTS];
    int64_t wpos[OC_MAX_PLAY_PARTS];
    int ntr = o->stream_ntracks;
    if (ntr > OC_MAX_PLAY_PARTS) ntr = OC_MAX_PLAY_PARTS;
    for (int k = 0; k < OC_MAX_PLAY_PARTS; k++) {
        sidx[k] = -1; dec[k] = NULL; swr[k] = NULL; wpos[k] = 0;
    }

    /* Map 0-based audio track indices to AVFormatContext stream indices */
    for (int k = 0; k < ntr; k++) {
        int want = o->stream_aidx[k];
        int seen = 0, last_a = -1;
        for (unsigned i = 0; i < fmt->nb_streams; i++) {
            if (fmt->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
                last_a = (int)i;
                if (want >= 0 && seen == want) sidx[k] = (int)i;
                seen++;
            }
        }
        if (want < 0) sidx[k] = last_a;
        if (sidx[k] < 0) continue;
        AVStream *st = fmt->streams[sidx[k]];
        const AVCodec *c = avcodec_find_decoder(st->codecpar->codec_id);
        if (!c) { sidx[k] = -1; continue; }
        dec[k] = avcodec_alloc_context3(c);
        avcodec_parameters_to_context(dec[k], st->codecpar);
        if (avcodec_open2(dec[k], c, NULL) < 0) {
            avcodec_free_context(&dec[k]);
            sidx[k] = -1;
            continue;
        }
        AVChannelLayout out_ch = AV_CHANNEL_LAYOUT_STEREO;
        swr_alloc_set_opts2(&swr[k], &out_ch, AV_SAMPLE_FMT_FLT, 48000,
                            &dec[k]->ch_layout, dec[k]->sample_fmt, dec[k]->sample_rate, 0, NULL);
        if (swr[k]) {
            av_opt_set_int(swr[k], "filter_size", 32, 0);
            av_opt_set_int(swr[k], "phase_shift", 10, 0);
            av_opt_set_double(swr[k], "cutoff", 0.97, 0);
            av_opt_set_int(swr[k], "linear_interp", 1, 0);
            av_opt_set_double(swr[k], "rematrix_maxval", 1.0, 0);
        }
        if (!swr[k] || swr_init(swr[k]) < 0) {
            if (swr[k]) swr_free(&swr[k]);
            avcodec_free_context(&dec[k]);
            sidx[k] = -1;
        }
    }

    double file_start = fmt->start_time != AV_NOPTS_VALUE && fmt->start_time > 0
                        ? (double)fmt->start_time / AV_TIME_BASE : 0.0;
    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    size_t tmp_cap = 16384;
    float *tmp = malloc(tmp_cap * 2 * sizeof(float));

    int need_seek = 1;
    int64_t seek_target = 0;

    while (1) {
        pthread_mutex_lock(&o->lock);
        while (!o->stream_quit && !o->stream_seek_req && !need_seek) {
            int64_t cur_s = (int64_t)o->pos_f;
            if (cur_s < o->stream_valid_start || cur_s > o->stream_valid_end + 48000) {
                o->stream_seek_sample = cur_s;
                o->stream_seek_req = 1;
                break;
            }
            if (o->stream_valid_end - cur_s < 48000 * 3 && o->stream_valid_end < (int64_t)o->stream_total) {
                break;
            }
            struct timespec ts;
            clock_gettime(CLOCK_REALTIME, &ts);
            ts.tv_nsec += 25 * 1000 * 1000;
            if (ts.tv_nsec >= 1000000000L) { ts.tv_sec++; ts.tv_nsec -= 1000000000L; }
            pthread_cond_timedwait(&o->stream_cond, &o->lock, &ts);
        }
        if (o->stream_quit) {
            pthread_mutex_unlock(&o->lock);
            break;
        }
        if (o->stream_seek_req || need_seek) {
            seek_target = o->stream_seek_req ? o->stream_seek_sample : (int64_t)o->pos_f;
            if (seek_target < 0) seek_target = 0;
            o->stream_seek_req = 0;
            need_seek = 0;
            o->stream_valid_start = seek_target;
            o->stream_valid_end = seek_target;
            for (int k = 0; k < ntr; k++) {
                wpos[k] = seek_target;
                if (o->stream_ring[k]) memset(o->stream_ring[k], 0, OC_ASTREAM_RING * 2 * sizeof(float));
            }
            pthread_mutex_unlock(&o->lock);

            double t_s = (double)seek_target / 48000.0 - 0.1;
            if (t_s < 0.0) t_s = 0.0;
            av_seek_frame(fmt, -1, (int64_t)(t_s * (double)AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
            for (int k = 0; k < ntr; k++) {
                if (dec[k]) avcodec_flush_buffers(dec[k]);
            }
        } else {
            pthread_mutex_unlock(&o->lock);
        }

        int r = av_read_frame(fmt, pkt);
        if (r < 0) {
            /* EOF: pad remaining buffer to total so playback can reach loop_b cleanly */
            pthread_mutex_lock(&o->lock);
            if (!o->stream_seek_req) {
                int64_t cur_s = (int64_t)o->pos_f;
                int64_t want_end = cur_s + 48000 * 2;
                if (want_end > (int64_t)o->stream_total) want_end = (int64_t)o->stream_total;
                if (o->stream_valid_end < want_end) {
                    for (int64_t p = o->stream_valid_end; p < want_end; p++) {
                        size_t slot = (size_t)(p % OC_ASTREAM_RING);
                        for (int k = 0; k < ntr; k++) {
                            if (o->stream_ring[k]) {
                                o->stream_ring[k][slot * 2] = 0.0f;
                                o->stream_ring[k][slot * 2 + 1] = 0.0f;
                            }
                        }
                    }
                    o->stream_valid_end = want_end;
                    if (o->stream_valid_end - o->stream_valid_start > OC_ASTREAM_RING - 4096) {
                        o->stream_valid_start = o->stream_valid_end - (OC_ASTREAM_RING - 4096);
                    }
                }
            }
            pthread_mutex_unlock(&o->lock);
            struct timespec sl = {0, 10 * 1000 * 1000};
            nanosleep(&sl, NULL);
            continue;
        }

        int track_k = -1;
        for (int k = 0; k < ntr; k++) {
            if (sidx[k] == pkt->stream_index) { track_k = k; break; }
        }
        if (track_k < 0 || !dec[track_k] || !swr[track_k]) {
            av_packet_unref(pkt);
            continue;
        }

        if (avcodec_send_packet(dec[track_k], pkt) == 0) {
            AVStream *st = fmt->streams[sidx[track_k]];
            while (avcodec_receive_frame(dec[track_k], fr) == 0) {
                int64_t pts_val = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
                double t = pts_val != AV_NOPTS_VALUE ? (double)pts_val * av_q2d(st->time_base) - file_start
                                                     : (double)wpos[track_k] / 48000.0;
                int64_t frame_start = (int64_t)llround(t * 48000.0);
                int max_out = swr_get_out_samples(swr[track_k], fr->nb_samples) + 64;
                if ((size_t)max_out > tmp_cap) {
                    tmp_cap = (size_t)max_out * 2;
                    float *nt = realloc(tmp, tmp_cap * 2 * sizeof(float));
                    if (!nt) break;
                    tmp = nt;
                }
                uint8_t *dst_p[1] = { (uint8_t *)tmp };
                int got = swr_convert(swr[track_k], dst_p, max_out, (const uint8_t **)fr->extended_data, fr->nb_samples);
                if (got <= 0) continue;

                pthread_mutex_lock(&o->lock);
                if (!o->stream_seek_req && o->stream_ring[track_k]) {
                    int64_t s0 = frame_start;
                    if (llabs(s0 - wpos[track_k]) < 2400) {
                        /* Keep sample-contiguous unless a real timestamp gap (>50ms) occurred */
                        s0 = wpos[track_k];
                    }
                    int skip = 0;
                    if (s0 < o->stream_valid_start) {
                        int64_t diff = o->stream_valid_start - s0;
                        if (diff >= got) {
                            pthread_mutex_unlock(&o->lock);
                            continue;
                        }
                        skip = (int)diff;
                        s0 += skip;
                    }
                    int64_t count = got - skip;
                    /* Zero-fill small gaps if any */
                    if (s0 > wpos[track_k] && s0 - wpos[track_k] < OC_ASTREAM_RING) {
                        for (int64_t p = wpos[track_k]; p < s0; p++) {
                            size_t slot = (size_t)(p % OC_ASTREAM_RING);
                            o->stream_ring[track_k][slot * 2] = 0.0f;
                            o->stream_ring[track_k][slot * 2 + 1] = 0.0f;
                        }
                    }
                    for (int64_t i = 0; i < count; i++) {
                        size_t slot = (size_t)((s0 + i) % OC_ASTREAM_RING);
                        o->stream_ring[track_k][slot * 2] = tmp[(skip + i) * 2];
                        o->stream_ring[track_k][slot * 2 + 1] = tmp[(skip + i) * 2 + 1];
                    }
                    wpos[track_k] = s0 + count;
                    /* Advance shared valid_end up to max written (safe because unpopulated tracks are zeroed) */
                    if (wpos[track_k] > o->stream_valid_end) {
                        o->stream_valid_end = wpos[track_k];
                        if (o->stream_valid_end - o->stream_valid_start > OC_ASTREAM_RING - 8192) {
                            o->stream_valid_start = o->stream_valid_end - (OC_ASTREAM_RING - 8192);
                        }
                    }
                    o->ready = 1;
                }
                pthread_mutex_unlock(&o->lock);
            }
        }
        av_packet_unref(pkt);
    }

    free(tmp);
    av_frame_free(&fr);
    av_packet_free(&pkt);
    for (int k = 0; k < OC_MAX_PLAY_PARTS; k++) {
        if (swr[k]) swr_free(&swr[k]);
        if (dec[k]) avcodec_free_context(&dec[k]);
    }
    avformat_close_input(&fmt);
    return NULL;
}

OcAudioOut *oc_audio_out_open(void) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }
    OcAudioOut *o = calloc(1, sizeof(OcAudioOut));
    if (!o) return NULL;
    pthread_mutex_init(&o->lock, NULL);
    pthread_cond_init(&o->stream_cond, NULL);
    o->master_gain = 1.0f;
    o->cur_master_gain = 1.0f;
    o->volume = 0.8f;
    o->cur_volume = 0.8f;
    o->speed = 1.0;
    o->wsola_out_rd = OC_WSOLA_HOP;
    for (int i = 0; i < OC_MAX_PLAY_PARTS; i++) {
        o->part_gains[i] = 1.0f;
        o->cur_part_gains[i] = 1.0f;
    }
    for (int i = 0; i < OC_WSOLA_WIN; i++) {
        o->wsola_win[i] = 0.5f * (1.0f - cosf(2.0f * (float)M_PI * (float)i / (float)OC_WSOLA_WIN));
    }

    o->loop = pw_thread_loop_new("quantize-pw-play", NULL);
    if (!o->loop) {
        pthread_cond_destroy(&o->stream_cond);
        pthread_mutex_destroy(&o->lock);
        free(o);
        return NULL;
    }
    pw_thread_loop_lock(o->loop);
    if (pw_thread_loop_start(o->loop) < 0) {
        pw_thread_loop_unlock(o->loop);
        pw_thread_loop_destroy(o->loop);
        pthread_cond_destroy(&o->stream_cond);
        pthread_mutex_destroy(&o->lock);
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
        pthread_cond_destroy(&o->stream_cond);
        pthread_mutex_destroy(&o->lock);
        free(o);
        return NULL;
    }
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Movie",
        PW_KEY_APP_NAME, "Quantize",
        PW_KEY_NODE_LATENCY, "512/48000",
        NULL);
    o->stream = pw_stream_new(o->core, "Quantize Player", props);
    pw_stream_add_listener(o->stream, &o->listener, &play_events, o);
    uint8_t buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    struct spa_audio_info_raw info = {0};
    info.format = SPA_AUDIO_FORMAT_F32;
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
    if (pos_s >= 0.0) {
        o->pos_f = pos_s * 48000.0;
        o->clock_last_reported = pos_s;
        o->clock_valid = 0;
        o->wsola_inited = 0;
        o->wsola_out_rd = OC_WSOLA_HOP;
        o->env = 0.0f;
    }
    o->ready = 1;
    pthread_mutex_unlock(&o->lock);
}

/* Start low-RAM live streaming multi-track playback (used for long recordings > 300s). */
int oc_audio_out_start_stream(OcAudioOut *o, const char *path, const int *audio_idxs, int n_tracks, double dur_s, double pos_s) {
    if (!o || !path || n_tracks <= 0) return -1;
    if (n_tracks > OC_MAX_PLAY_PARTS) n_tracks = OC_MAX_PLAY_PARTS;
    pthread_mutex_lock(&o->lock);
    if (o->stream_started) {
        pthread_mutex_unlock(&o->lock);
        return 0;
    }
    o->stream_path = strdup(path);
    o->stream_ntracks = n_tracks;
    o->stream_total = (size_t)(dur_s * 48000.0);
    if (o->stream_total < 48000) o->stream_total = 48000;
    for (int k = 0; k < n_tracks; k++) {
        o->stream_aidx[k] = audio_idxs[k];
        o->stream_ring[k] = calloc(OC_ASTREAM_RING * 2, sizeof(float));
    }
    o->stream_mode = 1;
    o->has_parts = 1;
    o->pos_f = (pos_s >= 0.0 ? pos_s : 0.0) * 48000.0;
    o->stream_valid_start = (int64_t)o->pos_f;
    o->stream_valid_end = (int64_t)o->pos_f;
    o->stream_seek_sample = (int64_t)o->pos_f;
    o->stream_seek_req = 1;
    o->clock_last_reported = pos_s >= 0.0 ? pos_s : 0.0;
    o->clock_valid = 0;
    o->wsola_inited = 0;
    o->wsola_out_rd = OC_WSOLA_HOP;
    o->env = 0.0f;
    if (pthread_create(&o->stream_thread, NULL, audio_stream_thread_main, o) == 0) {
        o->stream_started = 1;
    }
    pthread_mutex_unlock(&o->lock);
    return o->stream_started ? 0 : -1;
}

void oc_audio_out_set_part_gain(OcAudioOut *o, int idx, float gain) {
    if (!o || idx < 0 || idx >= OC_MAX_PLAY_PARTS) return;
    pthread_mutex_lock(&o->lock);
    if (gain >= 0.0f) o->part_gains[idx] = gain;
    pthread_mutex_unlock(&o->lock);
}

void oc_audio_out_set_speed(OcAudioOut *o, double speed) {
    if (!o) return;
    if (speed < 0.25) speed = 0.25;
    if (speed > 4.0) speed = 4.0;
    pthread_mutex_lock(&o->lock);
    if (fabs(o->speed - speed) > 0.005) {
        o->speed = speed;
        o->wsola_inited = 0;
        o->wsola_out_rd = OC_WSOLA_HOP;
        o->clock_valid = 0;
    }
    pthread_mutex_unlock(&o->lock);
}

void oc_audio_out_control(OcAudioOut *o, int playing, double seek_s, float vol, float gain,
                          float g0, float g1, float g2, double loop_a, double loop_b) {
    if (!o) return;
    pthread_mutex_lock(&o->lock);
    if (playing >= 0) {
        if (!playing && o->playing) o->clock_valid = 0;
        o->playing = playing;
    }
    if (seek_s >= 0.0) {
        o->pos_f = seek_s * 48000.0;
        o->clock_last_reported = seek_s;
        o->clock_valid = 0;
        o->wsola_inited = 0;
        o->wsola_out_rd = OC_WSOLA_HOP;
        o->env = 0.0f; /* 4ms de-click ramp on seek */
        if (o->stream_mode) {
            o->stream_seek_sample = (int64_t)o->pos_f;
            o->stream_seek_req = 1;
            pthread_cond_signal(&o->stream_cond);
        }
    }
    if (vol >= 0.0f) o->volume = vol;
    if (gain >= 0.0f) o->master_gain = gain;
    if (g0 >= 0.0f) o->part_gains[0] = g0;
    if (g1 >= 0.0f) o->part_gains[1] = g1;
    if (g2 >= 0.0f) o->part_gains[2] = g2;
    if (loop_a >= 0.0) o->loop_a = (size_t)(loop_a * 48000.0);
    if (loop_b >= 0.0) o->loop_b = (size_t)(loop_b * 48000.0);
    pthread_mutex_unlock(&o->lock);
}

/* Smooth sub-millisecond latency-compensated audio presentation clock! */
double oc_audio_out_pos(OcAudioOut *o) {
    if (!o) return 0.0;
    uint64_t now_ns = oc_mono_ns();
    pthread_mutex_lock(&o->lock);
    double t;
    if (o->playing && o->ready && o->clock_valid) {
        double elapsed = (double)(now_ns - o->clock_mono_ns) * 1e-9;
        if (elapsed < 0.0) elapsed = 0.0;
        if (elapsed > 0.12) elapsed = 0.12;
        double est = o->clock_pos_s + (elapsed - o->clock_delay_s) * o->speed;
        double la_s = (double)o->loop_a / 48000.0;
        double lb_s = (double)o->loop_b / 48000.0;
        if (est < la_s) est = la_s;
        /* Keep clock monotonic between buffers (ignore tiny latency jitter) except across loop wraps */
        if (est < o->clock_last_reported && (o->clock_last_reported - est) < 0.20) {
            est = o->clock_last_reported;
        }
        if (lb_s > la_s + 0.05 && est > lb_s) est = lb_s;
        o->clock_last_reported = est;
        t = est;
    } else {
        t = o->pos_f / 48000.0;
    }
    pthread_mutex_unlock(&o->lock);
    return t;
}

double oc_audio_out_latency_ms(OcAudioOut *o) {
    if (!o) return 0.0;
    pthread_mutex_lock(&o->lock);
    double ms = o->clock_delay_s * 1000.0;
    pthread_mutex_unlock(&o->lock);
    return ms;
}

void oc_audio_out_close(OcAudioOut *o) {
    if (!o) return;
    if (o->stream_started) {
        pthread_mutex_lock(&o->lock);
        o->stream_quit = 1;
        pthread_cond_broadcast(&o->stream_cond);
        pthread_mutex_unlock(&o->lock);
        pthread_join(o->stream_thread, NULL);
    }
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
    for (int i = 0; i < OC_MAX_PLAY_PARTS; i++) free(o->stream_ring[i]);
    free(o->stream_path);
    pthread_cond_destroy(&o->stream_cond);
    pthread_mutex_destroy(&o->lock);
    free(o);
}
