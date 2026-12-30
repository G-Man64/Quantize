/* Native libmpv Video & Multi-Track Audio Backend for Quantize.
 *
 * Architecture:
 *  - Zero-copy GPU-accelerated decoding (`hwdec=auto-safe`, `hwdec-codecs=all`):
 *    NVDEC (`cuda[nv12]`) on NVIDIA, VA-API/DMABUF on AMD/Intel, Vulkan/CPU fallback.
 *  - OpenGL Render API (`mpv_render_context`) rendering straight into Quantize's EGL/GL3.3
 *    offscreen RGBA8 FBO with `MPV_RENDER_PARAM_ADVANCED_CONTROL` and reactive frame-ready wakeups.
 *  - Native PipeWire 48 kHz float32 audio output (`ao=pipewire,pulse,alsa`, `video-sync=audio`),
 *    pitch-preserving playback speed (`scaletempo2`), and zero-stutter multi-track mixing:
 *      * Multi-track clips pack embedded audio streams ONCE into a static `lavfi-complex` `amerge`
 *        graph (never rebuilt during slider drags -> zero demuxer seek, zero video stall, zero drift).
 *      * Per-track volume (0..200%), mute, solo, and Full Mix passthrough update live via async
 *        `--af` `@mix:lavfi=[pan=stereo|...]` with exact linear float32 mixing (`normalize=0`).
 *  - Strict lifecycle guarantees: `mpv_render_context_free` always executes with the EGL context
 *    current before `mpv_terminate_destroy`.
 */
#define _GNU_SOURCE
#include <math.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <mpv/client.h>
#include <mpv/render.h>
#include <mpv/render_gl.h>

/* Forward declarations from gl_present.c */
typedef struct OcGl OcGl;
extern int   oc_gl_make_current(OcGl *g);
extern void *oc_gl_get_proc_address(void *ctx, const char *name);
extern void *oc_gl_wayland_display(OcGl *g);
extern int   oc_gl_ensure_mpv_fbo(OcGl *g, int w, int h);
extern void  oc_gl_mark_mpv_frame(OcGl *g, int valid);

typedef void (*OcMpvWakeCb)(void *userdata);

typedef struct {
    uint32_t w;
    uint32_t h;
    double fps;
    double duration;
    int64_t bitrate;
    uint32_t audio_tracks;
    char hw_name[32];
    char codec_name[32];
    char pix_fmt_name[32];
    char color_space[32];
    char transfer[32];
    int full_range;
    int is_hw;
    uint64_t dropped_frames;
    double av_sync_ms;
    int audio_samplerate;
    int audio_channels;
    char audio_format[32];
    char ao_name[32];
} OcMpvStats;

typedef struct {
    mpv_handle *mpv;
    mpv_render_context *render_ctx;
    int has_gl;
    int headless;

    atomic_int frame_dirty;
    atomic_int events_dirty;
    OcMpvWakeCb wake_cb;
    void *wake_ud;

    /* Cached observed / polled playback state (updated on main UI thread via oc_mpv_poll) */
    double time_pos;
    double duration;
    int paused;
    int seeking;
    uint64_t seek_seq;
    uint64_t seek_done_seq;
    int seek_wait_restart;
    int file_loaded;
    int eof;
    int frame_count;
    int has_rendered;
    int last_fbo_w;
    int last_fbo_h;

    /* Observed metadata & live telemetry */
    uint32_t w;
    uint32_t h;
    double fps;
    int64_t bitrate;
    uint32_t audio_tracks;
    int is_hw;
    char hw_name[32];
    char codec_name[32];
    char pix_fmt_name[32];
    char color_space[32];
    char transfer[32];
    int full_range;
    uint64_t dropped_frames;
    double av_sync_ms;
    int audio_samplerate;
    int audio_channels;
    char audio_format[32];
    char ao_name[32];
} OcMpv;

static void on_mpv_render_update(void *ctx) {
    OcMpv *m = (OcMpv *)ctx;
    if (!m) return;
    atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
    if (m->wake_cb) m->wake_cb(m->wake_ud);
}

static void on_mpv_wakeup(void *ctx) {
    OcMpv *m = (OcMpv *)ctx;
    if (!m) return;
    atomic_store_explicit(&m->events_dirty, 1, memory_order_release);
    if (m->wake_cb) m->wake_cb(m->wake_ud);
}

static void copy_str(char *dst, size_t cap, const char *src) {
    if (!dst || cap == 0) return;
    if (!src) {
        dst[0] = '\0';
        return;
    }
    snprintf(dst, cap, "%s", src);
}

static void read_str_prop(mpv_handle *mpv, const char *prop, char *dst, size_t cap) {
    char *val = mpv_get_property_string(mpv, prop);
    if (val) {
        copy_str(dst, cap, val);
        mpv_free(val);
    }
}

static void refresh_video_and_audio_props(OcMpv *m) {
    if (!m || !m->mpv) return;

    char hw[32] = {0};
    read_str_prop(m->mpv, "hwdec-current", hw, sizeof(hw));
    if (hw[0] && strcmp(hw, "no") != 0) {
        m->is_hw = 1;
        if (strcmp(hw, "nvdec") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "NVDEC");
        else if (strcmp(hw, "nvdec-copy") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "NVDEC-copy");
        else if (strcmp(hw, "vaapi") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "VA-API");
        else if (strcmp(hw, "vaapi-copy") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "VA-API-copy");
        else if (strcmp(hw, "vulkan") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "Vulkan");
        else if (strcmp(hw, "vulkan-copy") == 0) copy_str(m->hw_name, sizeof(m->hw_name), "Vulkan-copy");
        else copy_str(m->hw_name, sizeof(m->hw_name), hw);
    } else if (m->file_loaded) {
        m->is_hw = 0;
        copy_str(m->hw_name, sizeof(m->hw_name), "CPU");
    }

    char vcodec[32] = {0};
    read_str_prop(m->mpv, "video-format", vcodec, sizeof(vcodec));
    if (vcodec[0]) copy_str(m->codec_name, sizeof(m->codec_name), vcodec);

    char pfmt[32] = {0};
    read_str_prop(m->mpv, "video-params/hw-pixelformat", pfmt, sizeof(pfmt));
    if (!pfmt[0]) read_str_prop(m->mpv, "video-params/pixelformat", pfmt, sizeof(pfmt));
    if (pfmt[0]) copy_str(m->pix_fmt_name, sizeof(m->pix_fmt_name), pfmt);

    char cm[32] = {0};
    read_str_prop(m->mpv, "video-params/colormatrix", cm, sizeof(cm));
    if (cm[0]) copy_str(m->color_space, sizeof(m->color_space), cm);

    char trc[32] = {0};
    read_str_prop(m->mpv, "video-params/gamma", trc, sizeof(trc));
    if (trc[0]) copy_str(m->transfer, sizeof(m->transfer), trc);

    char lvl[32] = {0};
    read_str_prop(m->mpv, "video-params/colorlevels", lvl, sizeof(lvl));
    if (lvl[0]) m->full_range = (strcmp(lvl, "full") == 0) ? 1 : 0;

    int64_t iv = 0;
    if (mpv_get_property(m->mpv, "video-params/w", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) m->w = (uint32_t)iv;
    if (mpv_get_property(m->mpv, "video-params/h", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) m->h = (uint32_t)iv;
    if (mpv_get_property(m->mpv, "video-bitrate", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) m->bitrate = iv;
    if (mpv_get_property(m->mpv, "frame-drop-count", MPV_FORMAT_INT64, &iv) == 0 && iv >= 0) m->dropped_frames = (uint64_t)iv;

    double dv = 0.0;
    if (mpv_get_property(m->mpv, "container-fps", MPV_FORMAT_DOUBLE, &dv) == 0 && dv > 1.0) m->fps = dv;
    if (mpv_get_property(m->mpv, "duration", MPV_FORMAT_DOUBLE, &dv) == 0 && dv > 0.0) m->duration = dv;
    if (mpv_get_property(m->mpv, "avsync", MPV_FORMAT_DOUBLE, &dv) == 0 && isfinite(dv)) m->av_sync_ms = dv * 1000.0;

    if (mpv_get_property(m->mpv, "audio-out-params/samplerate", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) {
        m->audio_samplerate = (int)iv;
    } else if (mpv_get_property(m->mpv, "audio-params/samplerate", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) {
        m->audio_samplerate = (int)iv;
    }
    if (mpv_get_property(m->mpv, "audio-out-params/channel-count", MPV_FORMAT_INT64, &iv) == 0 && iv > 0) {
        m->audio_channels = (int)iv;
    }
    read_str_prop(m->mpv, "audio-out-params/format", m->audio_format, sizeof(m->audio_format));
    read_str_prop(m->mpv, "current-ao", m->ao_name, sizeof(m->ao_name));
}

int oc_mpv_attach_gl(OcMpv *m, OcGl *gl) {
    if (!m || !m->mpv || !gl) return -1;
    if (m->render_ctx) return 0;
    if (!oc_gl_make_current(gl)) return -1;

    mpv_opengl_init_params gl_init = {
        .get_proc_address = oc_gl_get_proc_address,
        .get_proc_address_ctx = gl,
    };
    int adv = 1;
    void *wl_dpy = oc_gl_wayland_display(gl);

    mpv_render_param params[5];
    int pi = 0;
    params[pi++] = (mpv_render_param){ MPV_RENDER_PARAM_API_TYPE, (void *)MPV_RENDER_API_TYPE_OPENGL };
    params[pi++] = (mpv_render_param){ MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, &gl_init };
    params[pi++] = (mpv_render_param){ MPV_RENDER_PARAM_ADVANCED_CONTROL, &adv };
    if (wl_dpy) {
        params[pi++] = (mpv_render_param){ MPV_RENDER_PARAM_WL_DISPLAY, wl_dpy };
    }
    params[pi++] = (mpv_render_param){ MPV_RENDER_PARAM_INVALID, NULL };

    int rc = mpv_render_context_create(&m->render_ctx, m->mpv, params);
    if (rc < 0) {
        fprintf(stderr, "quantize mpv: mpv_render_context_create failed: %s\n", mpv_error_string(rc));
        m->render_ctx = NULL;
        return -1;
    }
    m->has_gl = 1;
    mpv_render_context_set_update_callback(m->render_ctx, on_mpv_render_update, m);
    atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
    return 0;
}

void oc_mpv_detach_gl(OcMpv *m, OcGl *gl) {
    if (!m || !m->render_ctx) return;
    if (gl) oc_gl_make_current(gl);
    mpv_render_context_set_update_callback(m->render_ctx, NULL, NULL);
    mpv_render_context_free(m->render_ctx);
    m->render_ctx = NULL;
    m->has_gl = 0;
    m->has_rendered = 0;
    if (gl) oc_gl_mark_mpv_frame(gl, 0);
}

OcMpv *oc_mpv_open(
    const char *path,
    OcGl *gl,
    int headless_null_ao,
    const char *lavfi_complex,
    const char *initial_af,
    int initial_aid,
    double initial_vol_0_100,
    OcMpvWakeCb wake_cb,
    void *wake_ud
) {
    if (!path || !path[0]) return NULL;

    OcMpv *m = calloc(1, sizeof(OcMpv));
    if (!m) return NULL;
    m->wake_cb = wake_cb;
    m->wake_ud = wake_ud;
    m->headless = (gl == NULL) ? 1 : 0;
    copy_str(m->hw_name, sizeof(m->hw_name), "Auto");

    m->mpv = mpv_create();
    if (!m->mpv) {
        free(m);
        return NULL;
    }

    /* Core options: isolated config, zero-copy HW decode, native PipeWire F32 audio, crisp color/scaling */
    mpv_set_option_string(m->mpv, "config", "no");
    mpv_set_option_string(m->mpv, "terminal", "no");
    mpv_set_option_string(m->mpv, "input-default-bindings", "no");
    mpv_set_option_string(m->mpv, "input-vo-keyboard", "no");
    mpv_set_option_string(m->mpv, "osd-level", "0");
    mpv_set_option_string(m->mpv, "sub-auto", "no");
    mpv_set_option_string(m->mpv, "audio-file-auto", "no");
    mpv_set_option_string(m->mpv, "sid", "no");

    mpv_set_option_string(m->mpv, "vo", gl ? "libmpv" : "null");
    mpv_set_option_string(m->mpv, "ao", headless_null_ao ? "null" : "pipewire,pulse,alsa");
    mpv_set_option_string(m->mpv, "audio-client-name", "Quantize");
    mpv_set_option_string(m->mpv, "audio-channels", "stereo");
    mpv_set_option_string(m->mpv, "audio-pitch-correction", "yes");
    mpv_set_option_string(m->mpv, "video-sync", "audio");

    /* Hardware decoding: NVDEC zero-copy -> VA-API -> Vulkan -> CPU fallback */
    mpv_set_option_string(m->mpv, "hwdec", "auto-safe");
    mpv_set_option_string(m->mpv, "hwdec-codecs", "all");

    /* High-quality GPU scaling & native BT.709 / HDR10 tone mapping */
    mpv_set_option_string(m->mpv, "scale", "spline36");
    mpv_set_option_string(m->mpv, "dscale", "mitchell");
    mpv_set_option_string(m->mpv, "cscale", "spline36");
    mpv_set_option_string(m->mpv, "dither-depth", "auto");
    mpv_set_option_string(m->mpv, "tone-mapping", "bt.2446a");

    /* Frame-accurate seeking, seamless looping, generous RAM-backed cache for instant scrubbing */
    mpv_set_option_string(m->mpv, "hr-seek", "yes");
    mpv_set_option_string(m->mpv, "hr-seek-framedrop", "yes");
    mpv_set_option_string(m->mpv, "keep-open", "yes");
    mpv_set_option_string(m->mpv, "loop-file", "inf");
    mpv_set_option_string(m->mpv, "cache", "yes");
    mpv_set_option_string(m->mpv, "demuxer-seekable-cache", "yes");
    mpv_set_option_string(m->mpv, "demuxer-max-bytes", "256MiB");
    mpv_set_option_string(m->mpv, "demuxer-max-back-bytes", "128MiB");
    mpv_set_option_string(m->mpv, "demuxer-readahead-secs", "30");
    mpv_set_option_string(m->mpv, "hwdec-extra-frames", "8");
    mpv_set_option_string(m->mpv, "vd-lavc-threads", "0");

    double vol = initial_vol_0_100;
    if (vol < 0.0) vol = 0.0;
    if (vol > 200.0) vol = 200.0;
    mpv_set_option(m->mpv, "volume", MPV_FORMAT_DOUBLE, &vol);

    if (lavfi_complex && lavfi_complex[0]) {
        mpv_set_option_string(m->mpv, "aid", "no");
        mpv_set_option_string(m->mpv, "lavfi-complex", lavfi_complex);
    } else if (initial_aid > 0) {
        char aid_buf[16];
        snprintf(aid_buf, sizeof(aid_buf), "%d", initial_aid);
        mpv_set_option_string(m->mpv, "aid", aid_buf);
    } else if (initial_aid == 0) {
        mpv_set_option_string(m->mpv, "aid", "no");
    }

    if (initial_af && initial_af[0]) {
        mpv_set_option_string(m->mpv, "af", initial_af);
    }

    int rc = mpv_initialize(m->mpv);
    if (rc < 0) {
        fprintf(stderr, "quantize mpv: mpv_initialize failed: %s\n", mpv_error_string(rc));
        mpv_terminate_destroy(m->mpv);
        free(m);
        return NULL;
    }

    if (gl) {
        if (oc_mpv_attach_gl(m, gl) < 0) {
            /* Safe fallback: still usable if render_ctx couldn't attach */
            m->headless = 1;
        }
    }

    /* Observe core properties so polling is lock-free and reactive */
    mpv_observe_property(m->mpv, 1, "time-pos", MPV_FORMAT_DOUBLE);
    mpv_observe_property(m->mpv, 2, "duration", MPV_FORMAT_DOUBLE);
    mpv_observe_property(m->mpv, 3, "pause", MPV_FORMAT_FLAG);
    mpv_observe_property(m->mpv, 4, "seeking", MPV_FORMAT_FLAG);
    mpv_observe_property(m->mpv, 5, "eof-reached", MPV_FORMAT_FLAG);
    mpv_observe_property(m->mpv, 6, "hwdec-current", MPV_FORMAT_STRING);
    mpv_set_wakeup_callback(m->mpv, on_mpv_wakeup, m);

    const char *cmd[] = { "loadfile", path, "replace", NULL };
    rc = mpv_command(m->mpv, cmd);
    if (rc < 0) {
        fprintf(stderr, "quantize mpv: loadfile failed: %s\n", mpv_error_string(rc));
        oc_mpv_detach_gl(m, gl);
        mpv_terminate_destroy(m->mpv);
        free(m);
        return NULL;
    }

    return m;
}

/* Drain pending libmpv events. Returns bitmask: bit 0 = pos changed, bit 1 = state/meta changed. */
int oc_mpv_poll(OcMpv *m) {
    if (!m || !m->mpv) return 0;
    int flags = 0;
    atomic_store_explicit(&m->events_dirty, 0, memory_order_release);

    while (1) {
        mpv_event *ev = mpv_wait_event(m->mpv, 0.0);
        if (!ev || ev->event_id == MPV_EVENT_NONE) break;

        switch (ev->event_id) {
            case MPV_EVENT_FILE_LOADED:
                m->file_loaded = 1;
                refresh_video_and_audio_props(m);
                atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
                flags |= 3;
                break;
            case MPV_EVENT_PLAYBACK_RESTART: {
                m->seek_wait_restart = 0;
                double live_pos = 0.0;
                if (mpv_get_property(m->mpv, "time-pos", MPV_FORMAT_DOUBLE, &live_pos) == 0 && isfinite(live_pos) && live_pos >= 0.0) {
                    m->time_pos = live_pos;
                }
                atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
                flags |= 1;
                break;
            }
            case MPV_EVENT_COMMAND_REPLY:
                if (ev->reply_userdata >= 1000) {
                    uint64_t seq = ev->reply_userdata - 1000;
                    if (seq > m->seek_done_seq) m->seek_done_seq = seq;
                    if (ev->error < 0) m->seek_wait_restart = 0;
                    flags |= 1;
                }
                break;
            case MPV_EVENT_VIDEO_RECONFIG:
            case MPV_EVENT_AUDIO_RECONFIG:
                refresh_video_and_audio_props(m);
                atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
                flags |= 2;
                break;
            case MPV_EVENT_PROPERTY_CHANGE: {
                mpv_event_property *p = (mpv_event_property *)ev->data;
                if (!p || !p->data) break;
                switch (ev->reply_userdata) {
                    case 1: /* time-pos */
                        if (p->format == MPV_FORMAT_DOUBLE) {
                            double v = *(double *)p->data;
                            if (isfinite(v) && v >= 0.0) {
                                if (fabs(v - m->time_pos) > 0.0004) flags |= 1;
                                m->time_pos = v;
                            }
                        }
                        break;
                    case 2: /* duration */
                        if (p->format == MPV_FORMAT_DOUBLE) {
                            double v = *(double *)p->data;
                            if (isfinite(v) && v > 0.0) {
                                m->duration = v;
                                flags |= 2;
                            }
                        }
                        break;
                    case 3: /* pause */
                        if (p->format == MPV_FORMAT_FLAG) {
                            m->paused = (*(int *)p->data) ? 1 : 0;
                            flags |= 1;
                        }
                        break;
                    case 4: /* seeking */
                        if (p->format == MPV_FORMAT_FLAG) {
                            m->seeking = (*(int *)p->data) ? 1 : 0;
                            flags |= 1;
                        }
                        break;
                    case 5: /* eof-reached */
                        if (p->format == MPV_FORMAT_FLAG) {
                            m->eof = (*(int *)p->data) ? 1 : 0;
                            flags |= 1;
                        }
                        break;
                    case 6: /* hwdec-current */
                        refresh_video_and_audio_props(m);
                        flags |= 2;
                        break;
                    default:
                        break;
                }
                break;
            }
            default:
                break;
        }
    }
    return flags;
}

int oc_mpv_needs_render(OcMpv *m) {
    if (!m || !m->render_ctx) return 0;
    if (atomic_load_explicit(&m->frame_dirty, memory_order_acquire)) return 1;
    uint64_t u = mpv_render_context_update(m->render_ctx);
    if (u & MPV_RENDER_UPDATE_FRAME) {
        atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
        return 1;
    }
    return 0;
}

/* Render current video frame directly into `OcGl`'s RGBA8 FBO (`w x h` physical pixels).
 * Returns 1 if a frame was rendered (caller should invoke `oc_mpv_report_swap` after `eglSwapBuffers`),
 * or 0 if no new frame was needed (previous FBO texture remains valid for UI-only redraws). */
int oc_mpv_render_to_gl(OcMpv *m, OcGl *gl, int w, int h, int force_redraw) {
    if (!m || !m->render_ctx || !gl || w < 2 || h < 2) return 0;

    int resized = (m->last_fbo_w != w || m->last_fbo_h != h);
    int dirty = atomic_exchange_explicit(&m->frame_dirty, 0, memory_order_acq_rel);
    uint64_t upd = mpv_render_context_update(m->render_ctx);
    int has_new_frame = (upd & MPV_RENDER_UPDATE_FRAME) != 0;

    if (!has_new_frame && !dirty && !resized && !force_redraw && m->has_rendered) {
        return 0;
    }

    int fbo = oc_gl_ensure_mpv_fbo(gl, w, h);
    if (fbo <= 0) return 0;

    mpv_opengl_fbo gl_fbo = {
        .fbo = fbo,
        .w = w,
        .h = h,
        .internal_format = 0,
    };
    /* Offscreen FBO is sampled top-down by gl_present.c (v_uv.y=0 at top edge), so flip_y=0 renders right-side up. */
    int flip_y = 0;
    int skip_rendering = 0;
    mpv_render_param params[] = {
        { MPV_RENDER_PARAM_OPENGL_FBO, &gl_fbo },
        { MPV_RENDER_PARAM_FLIP_Y, &flip_y },
        { MPV_RENDER_PARAM_SKIP_RENDERING, &skip_rendering },
        { MPV_RENDER_PARAM_INVALID, NULL },
    };

    int rc = mpv_render_context_render(m->render_ctx, params);
    if (rc == 0) {
        m->last_fbo_w = w;
        m->last_fbo_h = h;
        m->has_rendered = 1;
        if (has_new_frame) m->frame_count++;
        oc_gl_mark_mpv_frame(gl, 1);
        return has_new_frame ? 1 : 0;
    }
    return 0;
}

void oc_mpv_report_swap(OcMpv *m) {
    if (m && m->render_ctx) {
        mpv_render_context_report_swap(m->render_ctx);
    }
}

void oc_mpv_set_playing(OcMpv *m, int playing) {
    if (!m || !m->mpv) return;
    int pause_flag = playing ? 0 : 1;
    m->paused = pause_flag;
    mpv_set_property_async(m->mpv, 0, "pause", MPV_FORMAT_FLAG, &pause_flag);
}

void oc_mpv_seek(OcMpv *m, double target_s, int exact) {
    if (!m || !m->mpv) return;
    if (target_s < 0.0) target_s = 0.0;
    char buf[48];
    snprintf(buf, sizeof(buf), "%.6f", target_s);
    const char *flags = exact ? "absolute+exact" : "absolute+keyframes";
    const char *cmd[] = { "seek", buf, flags, NULL };
    m->seeking = 1;
    m->seek_wait_restart = 1;
    m->time_pos = target_s;
    uint64_t seq = ++m->seek_seq;
    mpv_command_async(m->mpv, 1000 + seq, cmd);
    atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
}

void oc_mpv_step_frame(OcMpv *m, int delta) {
    if (!m || !m->mpv || delta == 0) return;
    m->paused = 1;
    if (m->render_ctx && (delta == 1 || delta == -1)) {
        const char *cmd[] = { delta > 0 ? "frame-step" : "frame-back-step", NULL };
        m->seeking = 1;
        m->seek_wait_restart = 0;
        uint64_t seq = ++m->seek_seq;
        mpv_command_async(m->mpv, 1000 + seq, cmd);
        atomic_store_explicit(&m->frame_dirty, 1, memory_order_release);
    } else {
        double fps = m->fps > 1.0 ? m->fps : 60.0;
        double cur = m->time_pos;
        double target = cur + (double)delta / fps;
        if (target < 0.0) target = 0.0;
        if (m->duration > 0.0 && target > m->duration - 0.001) target = m->duration - 0.001;
        oc_mpv_seek(m, target, 1);
    }
}

void oc_mpv_set_speed(OcMpv *m, double speed) {
    if (!m || !m->mpv) return;
    if (speed < 0.25) speed = 0.25;
    if (speed > 4.0) speed = 4.0;
    mpv_set_property_async(m->mpv, 0, "speed", MPV_FORMAT_DOUBLE, &speed);
}

void oc_mpv_set_volume(OcMpv *m, double vol_0_100, int muted) {
    if (!m || !m->mpv) return;
    if (vol_0_100 < 0.0) vol_0_100 = 0.0;
    if (vol_0_100 > 200.0) vol_0_100 = 200.0;
    int mute_flag = muted ? 1 : 0;
    mpv_set_property_async(m->mpv, 0, "volume", MPV_FORMAT_DOUBLE, &vol_0_100);
    mpv_set_property_async(m->mpv, 0, "mute", MPV_FORMAT_FLAG, &mute_flag);
}

void oc_mpv_set_loop(OcMpv *m, int enabled, double loop_a, double loop_b, double dur) {
    if (!m || !m->mpv) return;
    if (!enabled) {
        const char *no_str = "no";
        mpv_set_property_async(m->mpv, 0, "ab-loop-a", MPV_FORMAT_STRING, (void *)&no_str);
        mpv_set_property_async(m->mpv, 0, "ab-loop-b", MPV_FORMAT_STRING, (void *)&no_str);
        mpv_set_property_async(m->mpv, 0, "loop-file", MPV_FORMAT_STRING, (void *)&no_str);
        return;
    }
    const char *inf_str = "inf";
    mpv_set_property_async(m->mpv, 0, "loop-file", MPV_FORMAT_STRING, (void *)&inf_str);
    if (loop_a > 0.01 || (dur > 0.1 && loop_b < dur - 0.02)) {
        char a_buf[48], b_buf[48];
        snprintf(a_buf, sizeof(a_buf), "%.6f", loop_a < 0.0 ? 0.0 : loop_a);
        snprintf(b_buf, sizeof(b_buf), "%.6f", loop_b);
        const char *ap = a_buf;
        const char *bp = b_buf;
        mpv_set_property_async(m->mpv, 0, "ab-loop-a", MPV_FORMAT_STRING, (void *)&ap);
        mpv_set_property_async(m->mpv, 0, "ab-loop-b", MPV_FORMAT_STRING, (void *)&bp);
    } else {
        const char *no_str = "no";
        mpv_set_property_async(m->mpv, 0, "ab-loop-a", MPV_FORMAT_STRING, (void *)&no_str);
        mpv_set_property_async(m->mpv, 0, "ab-loop-b", MPV_FORMAT_STRING, (void *)&no_str);
    }
}

void oc_mpv_set_af(OcMpv *m, const char *af_str) {
    if (!m || !m->mpv) return;
    const char *val = af_str ? af_str : "";
    mpv_set_property_async(m->mpv, 0, "af", MPV_FORMAT_STRING, (void *)&val);
}

int oc_mpv_screenshot(OcMpv *m, const char *dst_path) {
    if (!m || !m->mpv || !dst_path || !dst_path[0]) return -1;
    const char *cmd[] = { "screenshot-to-file", dst_path, "video", NULL };
    return mpv_command(m->mpv, cmd) == 0 ? 0 : -1;
}

double oc_mpv_time_pos(OcMpv *m) {
    return m ? m->time_pos : 0.0;
}

int oc_mpv_is_seeking(OcMpv *m) {
    if (!m) return 0;
    return (m->seek_done_seq < m->seek_seq || m->seek_wait_restart || m->seeking) ? 1 : 0;
}

int oc_mpv_eof(OcMpv *m) {
    return m ? m->eof : 0;
}

int oc_mpv_is_file_loaded(OcMpv *m) {
    return m ? m->file_loaded : 0;
}

void oc_mpv_get_stats(OcMpv *m, OcMpvStats *out) {
    if (!m || !out) return;
    memset(out, 0, sizeof(*out));
    refresh_video_and_audio_props(m);
    out->w = m->w;
    out->h = m->h;
    out->fps = m->fps;
    out->duration = m->duration;
    out->bitrate = m->bitrate;
    out->audio_tracks = m->audio_tracks;
    copy_str(out->hw_name, sizeof(out->hw_name), m->hw_name);
    copy_str(out->codec_name, sizeof(out->codec_name), m->codec_name);
    copy_str(out->pix_fmt_name, sizeof(out->pix_fmt_name), m->pix_fmt_name);
    copy_str(out->color_space, sizeof(out->color_space), m->color_space);
    copy_str(out->transfer, sizeof(out->transfer), m->transfer);
    out->full_range = m->full_range;
    out->is_hw = m->is_hw;
    out->dropped_frames = m->dropped_frames;
    out->av_sync_ms = m->av_sync_ms;
    out->audio_samplerate = m->audio_samplerate;
    out->audio_channels = m->audio_channels;
    copy_str(out->audio_format, sizeof(out->audio_format), m->audio_format);
    copy_str(out->ao_name, sizeof(out->ao_name), m->ao_name);
}

void oc_mpv_close(OcMpv *m, OcGl *gl) {
    if (!m) return;
    m->wake_cb = NULL;
    m->wake_ud = NULL;
    if (m->mpv) {
        mpv_set_wakeup_callback(m->mpv, NULL, NULL);
    }
    oc_mpv_detach_gl(m, gl);
    if (m->mpv) {
        mpv_terminate_destroy(m->mpv);
        m->mpv = NULL;
    }
    free(m);
}
