/* Dedicated Coalesced Background Hover-Timeline Preview Thumbnail Decoder for Quantize.
 *
 * Isolated from main libmpv playback so hovering across the timeline produces fast (<10ms)
 * thumbnails without ever stalling or seeking the active video decoder.
 */
#define _GNU_SOURCE
#include <math.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libswscale/swscale.h>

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
    av_log_set_level(AV_LOG_ERROR);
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
                        if (p + 0.15 >= target || tries >= 10) break;
                    }
                }
            }
            av_packet_unref(pkt);
            if (got && (got_pts + 0.15 >= target || tries >= 10)) break;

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
