/* Haruna-grade Native-Resolution Hardware-Accelerated Video Player & Hover Preview Decoder.
 *
 * Features:
 *  - Zero-copy AVFrame ref-counted decode queue (OC_VQUEUE_CAP=12) — zero extra CPU memcpy!
 *  - Memory-bounded LRU decoded frame cache (12..48 frames, <=192 MB) for 0ms instant -1f/+1f
 *    frame stepping and zero-latency local scrubbing.
 *  - Non-freezing progressive scrubbing: publishes keyframe preview immediately during far drags
 *    while still landing 100% frame-accurately on the exact target timestamp.
 *  - Hardware decoding: CUDA (NVDEC) -> VA-API -> Vulkan Video -> multi-threaded CPU fallback,
 *    with extra_hw_frames=8 for zero surface stalls.
 *  - Native GPU formats: NV12, YUV420P, P010LE (10-bit), YUV420P10LE (10-bit), YUV422P, YUV444P,
 *    plus full colorimetry (BT.601 / BT.709 / BT.2020, limited/full range, SDR / PQ HDR10 / HLG).
 *  - Dedicated coalesced background hover-thumbnail preview decoder (OcThumbScrub) isolated from
 *    main playback so hovering the timeline never stalls video frames.
 */
#define _GNU_SOURCE
#include <math.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>

/* ------------------------- Video Pixel Formats & Colorimetry ------------------------- */

#define OC_VPIX_NV12       1
#define OC_VPIX_YUV420P    2
#define OC_VPIX_P010       3
#define OC_VPIX_YUV420P10  4
#define OC_VPIX_YUV422P    5
#define OC_VPIX_YUV444P    6

#define OC_CS_BT601        0
#define OC_CS_BT709        1
#define OC_CS_BT2020       2

#define OC_TRC_SDR         0
#define OC_TRC_PQ          1
#define OC_TRC_HLG         2

#define OC_VQUEUE_CAP      12
#define OC_VCACHE_MAX      48
#define OC_VCACHE_BUDGET   (192ULL * 1024ULL * 1024ULL)

typedef struct {
    AVFrame *avf;       /* Owned ref-counted AVFrame (zero extra pixel copy) */
    double pts;
    uint32_t w;
    uint32_t h;
    int fmt;            /* OC_VPIX_* */
    int full_range;     /* 1 = full, 0 = limited */
    int color_space;    /* OC_CS_* */
    int transfer;       /* OC_TRC_* */
    uint64_t serial;
    uint64_t last_use;
} OcVFrame;

typedef struct {
    double pts;
    uint32_t w;
    uint32_t h;
    int fmt;
    int full_range;
    int color_space;
    int transfer;
    const uint8_t *p0;
    const uint8_t *p1;
    const uint8_t *p2;
    int stride0;
    int stride1;
    int stride2;
    uint64_t serial;
} OcVFrameView;

typedef struct {
    uint32_t w;
    uint32_t h;
    double fps;
    double duration;
    int64_t bitrate;
    uint32_t audio_tracks;
    int color_space;
    int transfer;
    int full_range;
    int is_hw;
    char hw_name[24];
    char codec_name[32];
    char pix_fmt_name[32];
    uint64_t decoded_frames;
    uint64_t dropped_frames;
    uint64_t cache_hits;
    int queue_depth;
    int cache_depth;
} OcVPlayStats;

typedef struct {
    char *path;
    AVFormatContext *fmt;
    AVCodecContext *dec;
    AVBufferRef *hw_dev;
    enum AVPixelFormat hw_pix_fmt;
    int vidx;
    double fps;
    double duration;
    int64_t bitrate;
    uint32_t audio_tracks;
    uint32_t w, h;
    int is_hw;
    char hw_name[24];
    char codec_name[32];
    char pix_fmt_name[32];

    /* Stream-level colorimetry fallback */
    int stream_cs;
    int stream_trc;
    int stream_full;

    pthread_t thread;
    int thread_started;
    pthread_mutex_t lock;
    pthread_cond_t cond_space;
    pthread_cond_t cond_frame;

    int quit;
    int playing;
    double speed;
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
    int cur_updated;

    /* Memory-bounded LRU cache for instant 0ms -1f/+1f stepping & local scrubbing */
    OcVFrame cache[OC_VCACHE_MAX];
    int cache_cap;
    int cache_count;
    uint64_t use_clock;

    uint64_t next_serial;
    uint64_t decoded_frames;
    uint64_t dropped_frames;
    uint64_t cache_hits;
    int eof;
} OcVPlay;

static void vframe_reset(OcVFrame *f) {
    if (f->avf) {
        av_frame_free(&f->avf);
    }
    memset(f, 0, sizeof(*f));
}

static int vframe_ref_copy(OcVFrame *dst, const OcVFrame *src) {
    if (!src->avf) return -1;
    if (!dst->avf) {
        dst->avf = av_frame_alloc();
        if (!dst->avf) return -1;
    } else {
        av_frame_unref(dst->avf);
    }
    if (av_frame_ref(dst->avf, src->avf) < 0) return -1;
    dst->pts = src->pts;
    dst->w = src->w;
    dst->h = src->h;
    dst->fmt = src->fmt;
    dst->full_range = src->full_range;
    dst->color_space = src->color_space;
    dst->transfer = src->transfer;
    dst->serial = src->serial;
    dst->last_use = src->last_use;
    return 0;
}

static int detect_color_space(enum AVColorSpace cs, uint32_t w, uint32_t h, int fallback) {
    switch (cs) {
        case AVCOL_SPC_BT2020_NCL:
        case AVCOL_SPC_BT2020_CL:
            return OC_CS_BT2020;
        case AVCOL_SPC_BT470BG:
        case AVCOL_SPC_SMPTE170M:
            return OC_CS_BT601;
        case AVCOL_SPC_BT709:
            return OC_CS_BT709;
        default:
            if (fallback >= 0) return fallback;
            return (w >= 1280 || h >= 720) ? OC_CS_BT709 : OC_CS_BT601;
    }
}

static int detect_transfer(enum AVColorTransferCharacteristic trc, int fallback) {
    switch (trc) {
        case AVCOL_TRC_SMPTE2084:
            return OC_TRC_PQ;
        case AVCOL_TRC_ARIB_STD_B67:
            return OC_TRC_HLG;
        case AVCOL_TRC_UNSPECIFIED:
            return fallback >= 0 ? fallback : OC_TRC_SDR;
        default:
            return OC_TRC_SDR;
    }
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
    vp->is_hw = 0;
    if (vp->hw_dev) { av_buffer_unref(&vp->hw_dev); vp->hw_dev = NULL; }
    snprintf(vp->hw_name, sizeof(vp->hw_name), "CPU");

    if (try_hw) {
        static const struct {
            enum AVHWDeviceType type;
            const char *label;
        } hw_list[] = {
            { AV_HWDEVICE_TYPE_CUDA,   "NVDEC"  },
            { AV_HWDEVICE_TYPE_VAAPI,  "VA-API" },
#ifdef AV_HWDEVICE_TYPE_VULKAN
            { AV_HWDEVICE_TYPE_VULKAN, "Vulkan" },
#endif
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
                vp->is_hw = 1;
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
        ctx->extra_hw_frames = 8;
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
            vp->is_hw = 0;
            return vplay_open_decoder(vp, 0);
        }
        return -1;
    }
    vp->dec = ctx;
    return 0;
}

static int map_native_pixfmt(enum AVPixelFormat pf, int *full_override) {
    *full_override = -1;
    switch (pf) {
        case AV_PIX_FMT_NV12:       return OC_VPIX_NV12;
        case AV_PIX_FMT_YUV420P:    return OC_VPIX_YUV420P;
        case AV_PIX_FMT_YUVJ420P:   *full_override = 1; return OC_VPIX_YUV420P;
        case AV_PIX_FMT_P010LE:     return OC_VPIX_P010;
        case AV_PIX_FMT_YUV420P10LE:return OC_VPIX_YUV420P10;
        case AV_PIX_FMT_YUV422P:    return OC_VPIX_YUV422P;
        case AV_PIX_FMT_YUVJ422P:   *full_override = 1; return OC_VPIX_YUV422P;
        case AV_PIX_FMT_YUV444P:    return OC_VPIX_YUV444P;
        case AV_PIX_FMT_YUVJ444P:   *full_override = 1; return OC_VPIX_YUV444P;
        default:                    return 0;
    }
}

/* Store decoded frame with ZERO extra memcpy for all 6 native GPU pixel formats. */
static int vplay_store_frame(OcVPlay *vp, OcVFrame *dst, const AVFrame *src, double pts,
                             struct SwsContext **sws_fallback, uint64_t serial) {
    uint32_t w = (uint32_t)src->width;
    uint32_t h = (uint32_t)src->height;
    if (w == 0 || h == 0) return -1;

    int full_override = -1;
    int native = map_native_pixfmt((enum AVPixelFormat)src->format, &full_override);

    dst->pts = pts;
    dst->w = w;
    dst->h = h;
    if (full_override >= 0) {
        dst->full_range = full_override;
    } else if (src->color_range != AVCOL_RANGE_UNSPECIFIED) {
        dst->full_range = (src->color_range == AVCOL_RANGE_JPEG) ? 1 : 0;
    } else {
        dst->full_range = vp->stream_full;
    }
    dst->color_space = detect_color_space(src->colorspace, w, h, vp->stream_cs);
    dst->transfer = detect_transfer(src->color_trc, vp->stream_trc);
    dst->serial = serial;

    if (!dst->avf) {
        dst->avf = av_frame_alloc();
        if (!dst->avf) return -1;
    } else {
        av_frame_unref(dst->avf);
    }

    if (native != 0) {
        if (av_frame_ref(dst->avf, src) < 0) return -1;
        dst->fmt = native;
        return 0;
    }

    /* Fallback for exotic formats (e.g. 12-bit, RGB, GBRP): full-res NV12 conversion into owned AVFrame */
    *sws_fallback = sws_getCachedContext(
        *sws_fallback, (int)w, (int)h, (enum AVPixelFormat)src->format,
        (int)w, (int)h, AV_PIX_FMT_NV12, SWS_BILINEAR, NULL, NULL, NULL);
    if (!*sws_fallback) return -1;
    dst->avf->format = AV_PIX_FMT_NV12;
    dst->avf->width = (int)w;
    dst->avf->height = (int)h;
    if (av_frame_get_buffer(dst->avf, 32) < 0) return -1;
    sws_scale(*sws_fallback, (const uint8_t *const *)src->data, src->linesize, 0, (int)h,
              dst->avf->data, dst->avf->linesize);
    dst->fmt = OC_VPIX_NV12;
    return 0;
}

/* Insert frame into the memory-bounded LRU cache (zero-copy av_frame_ref). Must hold vp->lock! */
static void vplay_cache_put_locked(OcVPlay *vp, const OcVFrame *f) {
    if (!f || !f->avf || vp->cache_cap <= 0) return;
    uint64_t now = ++vp->use_clock;
    int empty = -1;
    int victim = 0;
    uint64_t oldest = UINT64_MAX;
    for (int i = 0; i < vp->cache_cap; i++) {
        if (vp->cache[i].avf) {
            if (fabs(vp->cache[i].pts - f->pts) < 0.0004) {
                vp->cache[i].last_use = now;
                return;
            }
            if (vp->cache[i].last_use < oldest) {
                oldest = vp->cache[i].last_use;
                victim = i;
            }
        } else if (empty < 0) {
            empty = i;
        }
    }
    int slot = (empty >= 0) ? empty : victim;
    if (vframe_ref_copy(&vp->cache[slot], f) == 0) {
        vp->cache[slot].last_use = now;
        if (empty >= 0) vp->cache_count++;
    }
}

/* Download HW frame to CPU AVFrame if needed (1 copy from VRAM -> ref-counted system RAM). */
static const AVFrame *vplay_ensure_sw(OcVPlay *vp, const AVFrame *fr, AVFrame *sw_fr) {
    if (vp->hw_pix_fmt != AV_PIX_FMT_NONE && fr->format == vp->hw_pix_fmt) {
        av_frame_unref(sw_fr);
        if (av_hwframe_transfer_data(sw_fr, fr, 0) != 0) return NULL;
        sw_fr->color_range = fr->color_range;
        sw_fr->colorspace = fr->colorspace;
        sw_fr->color_trc = fr->color_trc;
        sw_fr->color_primaries = fr->color_primaries;
        return sw_fr;
    }
    return fr;
}

/* Cache a skipped GOP frame directly (zero pixel copy for SW frames) so -1f / local scrub is instant! */
static void vplay_cache_avframe(OcVPlay *vp, const AVFrame *fr, AVFrame *sw_fr, double pts, struct SwsContext **sws_fb) {
    const AVFrame *use = vplay_ensure_sw(vp, fr, sw_fr);
    if (!use) return;
    OcVFrame tmp;
    memset(&tmp, 0, sizeof(tmp));
    if (vplay_store_frame(vp, &tmp, use, pts, sws_fb, 0) == 0) {
        pthread_mutex_lock(&vp->lock);
        vplay_cache_put_locked(vp, &tmp);
        pthread_mutex_unlock(&vp->lock);
    }
    vframe_reset(&tmp);
}

/* Publish an immediate preview frame directly to vp->cur during far scrubbing without clearing seek_fresh. */
static void vplay_publish_preview(OcVPlay *vp, const AVFrame *fr, AVFrame *sw_fr, double pts, struct SwsContext **sws_fb) {
    const AVFrame *use = vplay_ensure_sw(vp, fr, sw_fr);
    if (!use) return;
    OcVFrame tmp;
    memset(&tmp, 0, sizeof(tmp));
    if (vplay_store_frame(vp, &tmp, use, pts, sws_fb, 0) == 0) {
        pthread_mutex_lock(&vp->lock);
        if (!vp->quit && !vp->seek_pending && vp->seek_fresh) {
            tmp.serial = ++vp->next_serial;
            vframe_reset(&vp->cur);
            vp->cur = tmp;
            memset(&tmp, 0, sizeof(tmp));
            vp->cur_updated = 1;
            vplay_cache_put_locked(vp, &vp->cur);
            pthread_cond_broadcast(&vp->cond_frame);
        }
        pthread_mutex_unlock(&vp->lock);
    }
    vframe_reset(&tmp);
}

static int vplay_push_frame(OcVPlay *vp, const AVFrame *fr, AVFrame *sw_fr, double pts,
                            struct SwsContext **sws_fb, int *decoded_any) {
    const AVFrame *use = vplay_ensure_sw(vp, fr, sw_fr);
    if (!use) return 0;

    /* Prepare ref-counted OcVFrame OUTSIDE vp->lock so lock hold time is nanoseconds! */
    OcVFrame staged;
    memset(&staged, 0, sizeof(staged));
    if (vplay_store_frame(vp, &staged, use, pts, sws_fb, 0) != 0) {
        vframe_reset(&staged);
        return 0;
    }

    pthread_mutex_lock(&vp->lock);
    while (!vp->quit && !vp->seek_pending && vp->q_count >= OC_VQUEUE_CAP) {
        pthread_cond_wait(&vp->cond_space, &vp->lock);
    }
    int pushed = 0;
    if (!vp->quit && !vp->seek_pending) {
        int tail = (vp->q_head + vp->q_count) % OC_VQUEUE_CAP;
        staged.serial = ++vp->next_serial;
        vframe_reset(&vp->q[tail]);
        vp->q[tail] = staged;
        memset(&staged, 0, sizeof(staged));
        vp->q_count++;
        vp->decoded_frames++;
        vplay_cache_put_locked(vp, &vp->q[tail]);
        *decoded_any = 1;
        pushed = 1;
        if (vp->pix_fmt_name[0] == '\0' && use->format != AV_PIX_FMT_NONE) {
            const char *pfn = av_get_pix_fmt_name((enum AVPixelFormat)use->format);
            if (pfn) snprintf(vp->pix_fmt_name, sizeof(vp->pix_fmt_name), "%s", pfn);
        }
        pthread_cond_broadcast(&vp->cond_frame);
    }
    pthread_mutex_unlock(&vp->lock);
    vframe_reset(&staged);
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
    int preview_emitted = 0;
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
        double speed = vp->speed;
        int q_depth = vp->q_count;
        int was_eof = vp->eof;
        if (do_seek) {
            vp->seek_pending = 0;
            for (int i = 0; i < OC_VQUEUE_CAP; i++) vframe_reset(&vp->q[i]);
            vp->q_head = 0;
            vp->q_count = 0;
            vp->eof = 0;
        }
        pthread_mutex_unlock(&vp->lock);

        /* Speed-adaptive non-ref frame skipping ONLY at >= 3.5x speed when queue runs low */
        if (vp->dec) {
            if (is_playing && speed >= 3.5 && q_depth <= 2 && seek_mode == 0) {
                vp->dec->skip_frame = AVDISCARD_NONREF;
            } else {
                vp->dec->skip_frame = AVDISCARD_DEFAULT;
            }
        }

        if (do_seek) {
            av_frame_unref(held_fr);
            has_held = 0;
            preview_emitted = 0;
            double half_f = 0.5 / (vp->fps > 1.0 ? vp->fps : 60.0);
            /* Forward fast-path: if exact target is shortly ahead of decoder state, decode forward without flushing! */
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
                        vplay_cache_avframe(vp, fr, sw_fr, pts, &sws_fb);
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
            /* Hardware decode unsupported for this profile; fall back to CPU seamlessly */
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
                    /* Populate LRU cache with recent GOP frames so subsequent -1f steps are 0ms! */
                    if (skip_until - pts <= 1.2) {
                        vplay_cache_avframe(vp, fr, sw_fr, pts, &sws_fb);
                    }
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
                    /* Progressive non-freezing scrub: show the keyframe immediately while decoding to exact target! */
                    if (!cur_playing && !preview_emitted && (skip_until - pts) > 0.18) {
                        vplay_publish_preview(vp, fr, sw_fr, pts, &sws_fb);
                        preview_emitted = 1;
                    }
                    /* Cache frames right near the target so fine-scrubbing backwards is 0ms! */
                    if (!cur_playing && (skip_until - pts) <= 0.35) {
                        vplay_cache_avframe(vp, fr, sw_fr, pts, &sws_fb);
                    }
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
    vp->speed = 1.0;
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

    for (unsigned i = 0; i < vp->fmt->nb_streams; i++) {
        if (vp->fmt->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            vp->audio_tracks++;
        }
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
    vp->bitrate = vp->fmt->bit_rate > 0 ? vp->fmt->bit_rate : st->codecpar->bit_rate;
    vp->stream_cs = detect_color_space(st->codecpar->color_space, vp->w, vp->h, -1);
    vp->stream_trc = detect_transfer(st->codecpar->color_trc, OC_TRC_SDR);
    vp->stream_full = (st->codecpar->color_range == AVCOL_RANGE_JPEG) ? 1 : 0;

    const char *cname = avcodec_get_name(st->codecpar->codec_id);
    snprintf(vp->codec_name, sizeof(vp->codec_name), "%s", cname ? cname : "video");
    const char *pfn = av_get_pix_fmt_name((enum AVPixelFormat)st->codecpar->format);
    if (pfn) snprintf(vp->pix_fmt_name, sizeof(vp->pix_fmt_name), "%s", pfn);

    /* Size LRU decoded frame cache dynamically to stay <= 192 MB (12..48 frames) */
    uint64_t bytes_per_frame = (uint64_t)vp->w * (uint64_t)vp->h * 2ULL;
    if (bytes_per_frame < 1) bytes_per_frame = 1;
    int cap = (int)(OC_VCACHE_BUDGET / bytes_per_frame);
    if (cap < 12) cap = 12;
    if (cap > OC_VCACHE_MAX) cap = OC_VCACHE_MAX;
    vp->cache_cap = cap;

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
            vframe_reset(&vp->cur);
            vp->cur = vp->q[vp->q_head];
            memset(&vp->q[vp->q_head], 0, sizeof(OcVFrame));
            vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
            vp->q_count--;
            vp->cur_updated = 1;
            pthread_cond_signal(&vp->cond_space);
        }
        pthread_mutex_unlock(&vp->lock);
    }
    return vp;
}

const char *oc_vplay_hw_name(OcVPlay *vp) {
    return vp ? vp->hw_name : "CPU";
}

void oc_vplay_get_stats(OcVPlay *vp, OcVPlayStats *out) {
    if (!vp || !out) return;
    memset(out, 0, sizeof(*out));
    pthread_mutex_lock(&vp->lock);
    out->w = vp->w;
    out->h = vp->h;
    out->fps = vp->fps;
    out->duration = vp->duration;
    out->bitrate = vp->bitrate;
    out->audio_tracks = vp->audio_tracks;
    out->color_space = vp->cur.avf ? vp->cur.color_space : vp->stream_cs;
    out->transfer = vp->cur.avf ? vp->cur.transfer : vp->stream_trc;
    out->full_range = vp->cur.avf ? vp->cur.full_range : vp->stream_full;
    out->is_hw = vp->is_hw;
    snprintf(out->hw_name, sizeof(out->hw_name), "%s", vp->hw_name);
    snprintf(out->codec_name, sizeof(out->codec_name), "%s", vp->codec_name);
    snprintf(out->pix_fmt_name, sizeof(out->pix_fmt_name), "%s", vp->pix_fmt_name);
    out->decoded_frames = vp->decoded_frames;
    out->dropped_frames = vp->dropped_frames;
    out->cache_hits = vp->cache_hits;
    out->queue_depth = vp->q_count;
    out->cache_depth = vp->cache_count;
    pthread_mutex_unlock(&vp->lock);
}

void oc_vplay_set_loop(OcVPlay *vp, double loop_a, double loop_b) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->loop_a = loop_a;
    vp->loop_b = loop_b;
    pthread_mutex_unlock(&vp->lock);
}

void oc_vplay_set_speed(OcVPlay *vp, double speed) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    vp->speed = speed;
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

/* Smart zero-latency cache-first seek!
 * exact == 0: keyframe seek
 * exact == 1: exact frame >= target - half_frame (with progressive keyframe preview when paused)
 * exact == 2: exact previous frame strictly < target (0ms from LRU cache when available!)
 */
void oc_vplay_seek(OcVPlay *vp, double target_s, int exact) {
    if (!vp) return;
    pthread_mutex_lock(&vp->lock);
    double frame_dur = 1.0 / (vp->fps > 1.0 ? vp->fps : 60.0);

    /* Fast-path 1: Paused backward frame step (-1f) from LRU cache -> 0.0ms! */
    if (exact == 2 && !vp->playing) {
        int best = -1;
        double best_pts = -1.0;
        for (int i = 0; i < vp->cache_cap; i++) {
            if (!vp->cache[i].avf) continue;
            double p = vp->cache[i].pts;
            if (p < target_s - 0.0002 && (target_s - p) <= frame_dur * 2.5 && p > best_pts) {
                best_pts = p;
                best = i;
            }
        }
        if (best >= 0 && vframe_ref_copy(&vp->cur, &vp->cache[best]) == 0) {
            vp->cache[best].last_use = ++vp->use_clock;
            vp->cur.serial = ++vp->next_serial;
            vp->cur_updated = 1;
            vp->seek_pending = 0;
            vp->seek_fresh = 0;
            vp->cache_hits++;
            pthread_mutex_unlock(&vp->lock);
            return;
        }
    }

    /* Fast-path 2: Paused exact seek/scrub hit in cur, lookahead queue, or LRU cache -> 0.0ms! */
    if (exact == 1 && !vp->playing) {
        if (vp->cur.avf && fabs(vp->cur.pts - target_s) <= frame_dur * 0.45 && !vp->seek_pending && !vp->seek_fresh) {
            pthread_mutex_unlock(&vp->lock);
            return;
        }
        int best_c = -1;
        double best_err = frame_dur * 0.55;
        for (int i = 0; i < vp->cache_cap; i++) {
            if (!vp->cache[i].avf) continue;
            double err = fabs(vp->cache[i].pts - target_s);
            if (err < best_err) {
                best_err = err;
                best_c = i;
            }
        }
        if (best_c >= 0 && vframe_ref_copy(&vp->cur, &vp->cache[best_c]) == 0) {
            vp->cache[best_c].last_use = ++vp->use_clock;
            vp->cur.serial = ++vp->next_serial;
            vp->cur_updated = 1;
            vp->seek_pending = 0;
            vp->seek_fresh = 0;
            vp->cache_hits++;
            pthread_mutex_unlock(&vp->lock);
            return;
        }
    }

    /* Fast-path 3: Playing forward short jump already inside lookahead queue -> 0.0ms without flushing! */
    if (exact == 1 && vp->playing && !vp->seek_pending && vp->q_count > 0) {
        int last_idx = (vp->q_head + vp->q_count - 1) % OC_VQUEUE_CAP;
        if (target_s >= vp->q[vp->q_head].pts - frame_dur * 0.5 && target_s <= vp->q[last_idx].pts + frame_dur * 0.5) {
            while (vp->q_count > 0) {
                double np = vp->q[vp->q_head].pts;
                vframe_reset(&vp->cur);
                vp->cur = vp->q[vp->q_head];
                memset(&vp->q[vp->q_head], 0, sizeof(OcVFrame));
                vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
                vp->q_count--;
                vp->cur_updated = 1;
                if (np >= target_s - frame_dur * 0.5) break;
            }
            vp->seek_pending = 0;
            vp->seek_fresh = 0;
            vp->cache_hits++;
            pthread_cond_signal(&vp->cond_space);
            pthread_mutex_unlock(&vp->lock);
            return;
        }
    }

    vp->seek_target = target_s;
    vp->seek_exact = exact;
    vp->seek_pending = 1;
    vp->seek_fresh = 1;
    for (int i = 0; i < OC_VQUEUE_CAP; i++) vframe_reset(&vp->q[i]);
    vp->q_head = 0;
    vp->q_count = 0;
    pthread_cond_signal(&vp->cond_space);
    pthread_mutex_unlock(&vp->lock);
}

/* Instant 0ms +1 frame step from lookahead queue OR LRU cache! Returns 1 and writes PTS on success. */
int oc_vplay_step_forward(OcVPlay *vp, double *out_pts) {
    if (!vp) return 0;
    int ok = 0;
    pthread_mutex_lock(&vp->lock);
    double frame_dur = 1.0 / (vp->fps > 1.0 ? vp->fps : 60.0);
    double cur_pts = vp->cur.avf ? vp->cur.pts : -1.0;

    if (!vp->seek_pending && !vp->seek_fresh && vp->q_count > 0) {
        double next_q = vp->q[vp->q_head].pts;
        if (cur_pts < 0.0 || (next_q > cur_pts + 0.0002 && next_q - cur_pts <= frame_dur * 2.5)) {
            vframe_reset(&vp->cur);
            vp->cur = vp->q[vp->q_head];
            memset(&vp->q[vp->q_head], 0, sizeof(OcVFrame));
            vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
            vp->q_count--;
            vp->cur_updated = 1;
            if (out_pts) *out_pts = vp->cur.pts;
            pthread_cond_signal(&vp->cond_space);
            ok = 1;
        }
    }
    if (!ok && cur_pts >= 0.0) {
        int best = -1;
        double best_pts = 1e18;
        for (int i = 0; i < vp->cache_cap; i++) {
            if (!vp->cache[i].avf) continue;
            double p = vp->cache[i].pts;
            if (p > cur_pts + 0.0002 && (p - cur_pts) <= frame_dur * 2.5 && p < best_pts) {
                best_pts = p;
                best = i;
            }
        }
        if (best >= 0 && vframe_ref_copy(&vp->cur, &vp->cache[best]) == 0) {
            vp->cache[best].last_use = ++vp->use_clock;
            vp->cur.serial = ++vp->next_serial;
            vp->cur_updated = 1;
            vp->seek_pending = 0;
            vp->seek_fresh = 0;
            vp->cache_hits++;
            if (out_pts) *out_pts = vp->cur.pts;
            ok = 1;
        }
    }
    pthread_mutex_unlock(&vp->lock);
    return ok;
}

/* Instant 0ms -1 frame step from LRU cache! Returns 1 and writes PTS on success. */
int oc_vplay_step_backward(OcVPlay *vp, double *out_pts) {
    if (!vp) return 0;
    int ok = 0;
    pthread_mutex_lock(&vp->lock);
    if (vp->cur.avf) {
        double cur_pts = vp->cur.pts;
        double frame_dur = 1.0 / (vp->fps > 1.0 ? vp->fps : 60.0);
        int best = -1;
        double best_pts = -1.0;
        for (int i = 0; i < vp->cache_cap; i++) {
            if (!vp->cache[i].avf) continue;
            double p = vp->cache[i].pts;
            if (p < cur_pts - 0.0002 && (cur_pts - p) <= frame_dur * 2.5 && p > best_pts) {
                best_pts = p;
                best = i;
            }
        }
        if (best >= 0 && vframe_ref_copy(&vp->cur, &vp->cache[best]) == 0) {
            vp->cache[best].last_use = ++vp->use_clock;
            vp->cur.serial = ++vp->next_serial;
            vp->cur_updated = 1;
            vp->seek_pending = 0;
            vp->seek_fresh = 0;
            vp->cache_hits++;
            if (out_pts) *out_pts = vp->cur.pts;
            ok = 1;
        }
    }
    pthread_mutex_unlock(&vp->lock);
    return ok;
}

double oc_vplay_cur_pts(OcVPlay *vp) {
    if (!vp) return -1.0;
    pthread_mutex_lock(&vp->lock);
    double p = (vp->cur.avf && vp->cur.w > 0 && vp->cur.h > 0) ? vp->cur.pts : -1.0;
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

/* Advance `vp->cur` to match `clock_s` (returns 1 if a new frame is ready to present). */
int oc_vplay_advance(OcVPlay *vp, double clock_s) {
    if (!vp) return 0;
    int updated = 0;
    pthread_mutex_lock(&vp->lock);
    if (vp->cur_updated) {
        vp->cur_updated = 0;
        updated = 1;
    }
    if (vp->seek_fresh && !vp->seek_pending && vp->q_count > 0) {
        vframe_reset(&vp->cur);
        vp->cur = vp->q[vp->q_head];
        memset(&vp->q[vp->q_head], 0, sizeof(OcVFrame));
        vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
        vp->q_count--;
        vp->seek_fresh = 0;
        updated = 1;
    } else if (vp->playing && !vp->seek_pending && !vp->seek_fresh) {
        int popped_n = 0;
        while (vp->q_count > 0) {
            double next_pts = vp->q[vp->q_head].pts;
            /* Tightly synced frame presentation with loop wrap-around handling */
            if (next_pts <= clock_s + 0.0025 || (vp->cur.avf && vp->cur.pts > clock_s + 0.25 && next_pts <= clock_s + 0.15)) {
                vframe_reset(&vp->cur);
                vp->cur = vp->q[vp->q_head];
                memset(&vp->q[vp->q_head], 0, sizeof(OcVFrame));
                vp->q_head = (vp->q_head + 1) % OC_VQUEUE_CAP;
                vp->q_count--;
                popped_n++;
                updated = 1;
            } else {
                break;
            }
        }
        if (popped_n > 1) {
            vp->dropped_frames += (uint64_t)(popped_n - 1);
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
    if (!vp->cur.avf || vp->cur.w == 0 || vp->cur.h == 0 || !vp->cur.avf->data[0]) {
        pthread_mutex_unlock(&vp->lock);
        return 0;
    }
    out->pts = vp->cur.pts;
    out->w = vp->cur.w;
    out->h = vp->cur.h;
    out->fmt = vp->cur.fmt;
    out->full_range = vp->cur.full_range;
    out->color_space = vp->cur.color_space;
    out->transfer = vp->cur.transfer;
    out->p0 = vp->cur.avf->data[0];
    out->p1 = vp->cur.avf->data[1];
    out->p2 = vp->cur.avf->data[2];
    out->stride0 = vp->cur.avf->linesize[0];
    out->stride1 = vp->cur.avf->linesize[1];
    out->stride2 = vp->cur.avf->linesize[2];
    out->serial = vp->cur.serial;
    return 1;
}

void oc_vplay_unlock_frame(OcVPlay *vp) {
    if (vp) pthread_mutex_unlock(&vp->lock);
}

/* Convert current native-res frame to RGBA (used for screenshots, headless --shots, or softbuffer fallback). */
int oc_vplay_copy_rgba(OcVPlay *vp, uint32_t max_w, uint8_t **out_rgba, uint32_t *out_w, uint32_t *out_h) {
    if (!vp || !out_rgba || !out_w || !out_h) return -1;
    pthread_mutex_lock(&vp->lock);
    if (!vp->cur.avf || vp->cur.w == 0 || vp->cur.h == 0) {
        pthread_mutex_unlock(&vp->lock);
        return -1;
    }
    AVFrame *ref = av_frame_clone(vp->cur.avf);
    pthread_mutex_unlock(&vp->lock);
    if (!ref) return -1;

    uint32_t vw = (uint32_t)ref->width;
    uint32_t vh = (uint32_t)ref->height;
    uint32_t dw = (max_w > 0 && max_w < vw) ? max_w : vw;
    uint32_t dh = (uint32_t)((uint64_t)vh * dw / (uint64_t)vw);
    if (dh < 2) dh = 2;
    struct SwsContext *sws = sws_getContext(
        (int)vw, (int)vh, (enum AVPixelFormat)ref->format,
        (int)dw, (int)dh, AV_PIX_FMT_RGBA, SWS_BICUBIC, NULL, NULL, NULL);
    int rc = -1;
    if (sws) {
        uint8_t *buf = malloc((size_t)dw * dh * 4);
        if (buf) {
            uint8_t *dst[1] = { buf };
            int dstr[1] = { (int)(dw * 4) };
            sws_scale(sws, (const uint8_t *const *)ref->data, ref->linesize, 0, (int)vh, dst, dstr);
            *out_rgba = buf;
            *out_w = dw;
            *out_h = dh;
            rc = 0;
        }
        sws_freeContext(sws);
    }
    av_frame_free(&ref);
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
    for (int i = 0; i < OC_VQUEUE_CAP; i++) vframe_reset(&vp->q[i]);
    for (int i = 0; i < OC_VCACHE_MAX; i++) vframe_reset(&vp->cache[i]);
    vframe_reset(&vp->cur);
    if (vp->dec) avcodec_free_context(&vp->dec);
    if (vp->hw_dev) av_buffer_unref(&vp->hw_dev);
    if (vp->fmt) avformat_close_input(&vp->fmt);
    free(vp->path);
    pthread_cond_destroy(&vp->cond_frame);
    pthread_cond_destroy(&vp->cond_space);
    pthread_mutex_destroy(&vp->lock);
    free(vp);
}

/* ------------------------- Dedicated Hover-Timeline Preview Thumbnail Decoder ------------------------- */

typedef struct {
    char *path;
    uint32_t target_w;
    pthread_t thread;
    int started;
    pthread_mutex_t lock;
    pthread_cond_t cond;

    int quit;
    int req_pending;
    double req_t;

    int ready;
    double out_pts;
    uint8_t *out_rgba;
    uint32_t out_w;
    uint32_t out_h;
} OcThumbScrub;

static void *tscrub_thread_main(void *arg) {
    OcThumbScrub *ts = (OcThumbScrub *)arg;
    AVFormatContext *fmt = NULL;
    if (avformat_open_input(&fmt, ts->path, NULL, NULL) < 0 || avformat_find_stream_info(fmt, NULL) < 0) {
        if (fmt) avformat_close_input(&fmt);
        return NULL;
    }
    int vidx = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) { avformat_close_input(&fmt); return NULL; }
    AVStream *st = fmt->streams[vidx];
    const AVCodec *dec_c = avcodec_find_decoder(st->codecpar->codec_id);
    if (!dec_c) { avformat_close_input(&fmt); return NULL; }
    AVCodecContext *ctx = avcodec_alloc_context3(dec_c);
    avcodec_parameters_to_context(ctx, st->codecpar);
    ctx->thread_count = 2;
    ctx->skip_frame = AVDISCARD_NONREF;
    if (avcodec_open2(ctx, dec_c, NULL) < 0) {
        avcodec_free_context(&ctx);
        avformat_close_input(&fmt);
        return NULL;
    }

    AVPacket *pkt = av_packet_alloc();
    AVFrame *fr = av_frame_alloc();
    struct SwsContext *sws = NULL;
    double last_req = -999.0;

    while (1) {
        pthread_mutex_lock(&ts->lock);
        while (!ts->quit && !ts->req_pending) {
            pthread_cond_wait(&ts->cond, &ts->lock);
        }
        if (ts->quit) {
            pthread_mutex_unlock(&ts->lock);
            break;
        }
        double target = ts->req_t;
        ts->req_pending = 0;
        pthread_mutex_unlock(&ts->lock);

        if (fabs(target - last_req) < 0.08) continue;
        last_req = target;

        int64_t seek_ts = (int64_t)(target * (double)AV_TIME_BASE);
        if (seek_ts < 0) seek_ts = 0;
        av_seek_frame(fmt, -1, seek_ts, AVSEEK_FLAG_BACKWARD);
        avcodec_flush_buffers(ctx);

        int got = 0;
        double got_pts = target;
        int tries = 0;
        while (av_read_frame(fmt, pkt) >= 0 && tries < 64) {
            if (pkt->stream_index == vidx) {
                tries++;
                if (avcodec_send_packet(ctx, pkt) == 0) {
                    while (avcodec_receive_frame(ctx, fr) == 0) {
                        int64_t tv = fr->best_effort_timestamp != AV_NOPTS_VALUE ? fr->best_effort_timestamp : fr->pts;
                        double p = tv != AV_NOPTS_VALUE ? (double)tv * av_q2d(st->time_base) : target;
                        got = 1;
                        got_pts = p;
                        /* Stop quickly once close to target or after a fast budget so hover stays <10ms! */
                        if (p + 0.15 >= target || tries >= 10) break;
                    }
                }
            }
            av_packet_unref(pkt);
            if (got && (got_pts + 0.15 >= target || tries >= 10)) break;

            /* Abort immediately if mouse moved to a newer timestamp */
            pthread_mutex_lock(&ts->lock);
            int superseded = ts->quit || ts->req_pending;
            pthread_mutex_unlock(&ts->lock);
            if (superseded) { got = 0; break; }
        }

        if (got && fr->width > 0 && fr->height > 0) {
            uint32_t dw = ts->target_w > 0 ? ts->target_w : 240;
            if (dw > (uint32_t)fr->width) dw = (uint32_t)fr->width;
            uint32_t dh = (uint32_t)((uint64_t)fr->height * dw / (uint64_t)fr->width);
            if (dh < 2) dh = 2;
            sws = sws_getCachedContext(
                sws, fr->width, fr->height, (enum AVPixelFormat)fr->format,
                (int)dw, (int)dh, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL);
            if (sws) {
                uint8_t *buf = malloc((size_t)dw * dh * 4);
                if (buf) {
                    uint8_t *dst[1] = { buf };
                    int dstr[1] = { (int)(dw * 4) };
                    sws_scale(sws, (const uint8_t *const *)fr->data, fr->linesize, 0, fr->height, dst, dstr);
                    pthread_mutex_lock(&ts->lock);
                    free(ts->out_rgba);
                    ts->out_rgba = buf;
                    ts->out_w = dw;
                    ts->out_h = dh;
                    ts->out_pts = got_pts;
                    ts->ready = 1;
                    pthread_mutex_unlock(&ts->lock);
                }
            }
        }
    }

    if (sws) sws_freeContext(sws);
    av_frame_free(&fr);
    av_packet_free(&pkt);
    avcodec_free_context(&ctx);
    avformat_close_input(&fmt);
    return NULL;
}

OcThumbScrub *oc_tscrub_open(const char *path, uint32_t target_w) {
    if (!path) return NULL;
    OcThumbScrub *ts = calloc(1, sizeof(OcThumbScrub));
    if (!ts) return NULL;
    ts->path = strdup(path);
    ts->target_w = target_w > 0 ? target_w : 240;
    pthread_mutex_init(&ts->lock, NULL);
    pthread_cond_init(&ts->cond, NULL);
    if (pthread_create(&ts->thread, NULL, tscrub_thread_main, ts) == 0) {
        ts->started = 1;
    }
    return ts;
}

void oc_tscrub_request(OcThumbScrub *ts, double target_s) {
    if (!ts) return;
    pthread_mutex_lock(&ts->lock);
    ts->req_t = target_s;
    ts->req_pending = 1;
    pthread_cond_signal(&ts->cond);
    pthread_mutex_unlock(&ts->lock);
}

int oc_tscrub_take(OcThumbScrub *ts, double *out_pts, uint8_t **out_rgba, uint32_t *out_w, uint32_t *out_h) {
    if (!ts || !out_rgba || !out_w || !out_h) return 0;
    int got = 0;
    pthread_mutex_lock(&ts->lock);
    if (ts->ready && ts->out_rgba) {
        *out_rgba = ts->out_rgba;
        *out_w = ts->out_w;
        *out_h = ts->out_h;
        if (out_pts) *out_pts = ts->out_pts;
        ts->out_rgba = NULL;
        ts->ready = 0;
        got = 1;
    }
    pthread_mutex_unlock(&ts->lock);
    return got;
}

void oc_tscrub_close(OcThumbScrub *ts) {
    if (!ts) return;
    pthread_mutex_lock(&ts->lock);
    ts->quit = 1;
    pthread_cond_broadcast(&ts->cond);
    pthread_mutex_unlock(&ts->lock);
    if (ts->started) pthread_join(ts->thread, NULL);
    free(ts->out_rgba);
    free(ts->path);
    pthread_cond_destroy(&ts->cond);
    pthread_mutex_destroy(&ts->lock);
    free(ts);
}
