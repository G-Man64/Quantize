#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/shm.h>
#include <time.h>
#include <unistd.h>

#include <libdrm/drm_fourcc.h>
#include <pipewire/pipewire.h>
#include <spa/debug/types.h>
#include <spa/param/video/format-utils.h>
#include <spa/utils/result.h>
#include <systemd/sd-bus.h>

#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>

/* Frame passed out to Rust on grab */
typedef struct {
    uint32_t width;
    uint32_t height;
    uint32_t fourcc;      /* DRM_FORMAT_ARGB8888, XRGB8888, ABGR8888, XBGR8888 */
    uint64_t modifier;    /* DRM modifier when is_dmabuf == 1 */
    uint32_t is_dmabuf;   /* 1 = DMA-BUF FDs valid, 0 = cpu_data valid */
    uint32_t n_planes;
    int32_t  fds[4];      /* borrowed until pw_cap_release_frame() */
    uint32_t strides[4];
    uint32_t offsets[4];
    const uint8_t *cpu_data;
    uint32_t cpu_stride;
    uint32_t swap_rb;     /* 1 if RGBA/RGBx, 0 if BGRA/BGRx */
} OcFrame;

typedef struct {
    /* PipeWire mode */
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    int pw_fd;
    sd_bus *bus;
    char session_handle[256];
    char restore_token[256];

    struct spa_video_info_raw format;
    uint64_t modifier;
    uint32_t target_fps;
    bool has_format;
    bool use_dmabuf;
    bool ever_streamed;
    char last_err[256];
    uint64_t *allowed_mods;
    size_t n_allowed_mods;

    pthread_mutex_t lock;
    pthread_cond_t cond;
    struct pw_buffer *held_buf;     /* currently checked out to caller */
    struct pw_buffer *pending_buf;  /* newest unconsumed buffer from PipeWire */
    uint8_t *cpu_staging;
    size_t cpu_staging_cap;
    uint32_t cpu_w, cpu_h, cpu_stride, cpu_fourcc, cpu_swap_rb;
    bool has_new_frame;
    bool lost;
    bool closed;
    uint32_t init_w, init_h;

    /* X11 fallback */
    bool is_x11;
    Display *xdisplay;
    XImage *ximg;
    XShmSegmentInfo xshm;
    int x_x, x_y, x_w, x_h;
} OcCapture;

/* ------------------------- Portal ScreenCast via sd-bus ------------------------- */

typedef struct {
    int done;
    uint32_t response;
    uint32_t node_id;
    int32_t width;
    int32_t height;
    char session_handle[256];
    char restore_token[256];
} PortalWait;

static int on_portal_response(sd_bus_message *m, void *userdata, sd_bus_error *ret_error) {
    (void)ret_error;
    PortalWait *w = (PortalWait *)userdata;
    int r = sd_bus_message_read(m, "u", &w->response);
    if (r < 0) {
        w->done = 1;
        return 0;
    }
    if (sd_bus_message_enter_container(m, 'a', "{sv}") >= 0) {
        while (sd_bus_message_enter_container(m, 'e', "sv") > 0) {
            const char *key = NULL;
            if (sd_bus_message_read(m, "s", &key) > 0 && key) {
                if (strcmp(key, "session_handle") == 0) {
                    const char *val = NULL;
                    if (sd_bus_message_enter_container(m, 'v', "s") >= 0) {
                        if (sd_bus_message_read(m, "s", &val) > 0 && val) {
                            snprintf(w->session_handle, sizeof(w->session_handle), "%s", val);
                        }
                        sd_bus_message_exit_container(m);
                    } else {
                        sd_bus_message_skip(m, "v");
                    }
                } else if (strcmp(key, "restore_token") == 0) {
                    const char *val = NULL;
                    if (sd_bus_message_enter_container(m, 'v', "s") >= 0) {
                        if (sd_bus_message_read(m, "s", &val) > 0 && val) {
                            snprintf(w->restore_token, sizeof(w->restore_token), "%s", val);
                        }
                        sd_bus_message_exit_container(m);
                    } else {
                        sd_bus_message_skip(m, "v");
                    }
                } else if (strcmp(key, "streams") == 0) {
                    if (sd_bus_message_enter_container(m, 'v', "a(ua{sv})") >= 0) {
                        if (sd_bus_message_enter_container(m, 'a', "(ua{sv})") >= 0) {
                            if (sd_bus_message_enter_container(m, 'r', "ua{sv}") > 0) {
                                uint32_t nid = 0;
                                sd_bus_message_read(m, "u", &nid);
                                w->node_id = nid;
                                if (sd_bus_message_enter_container(m, 'a', "{sv}") >= 0) {
                                    while (sd_bus_message_enter_container(m, 'e', "sv") > 0) {
                                        const char *sk = NULL;
                                        sd_bus_message_read(m, "s", &sk);
                                        if (sk && strcmp(sk, "size") == 0) {
                                            if (sd_bus_message_enter_container(m, 'v', "(ii)") >= 0) {
                                                sd_bus_message_read(m, "(ii)", &w->width, &w->height);
                                                sd_bus_message_exit_container(m);
                                            } else {
                                                sd_bus_message_skip(m, "v");
                                            }
                                        } else {
                                            sd_bus_message_skip(m, "v");
                                        }
                                        sd_bus_message_exit_container(m);
                                    }
                                    sd_bus_message_exit_container(m);
                                }
                                sd_bus_message_exit_container(m);
                            }
                            sd_bus_message_exit_container(m);
                        }
                        sd_bus_message_exit_container(m);
                    } else {
                        sd_bus_message_skip(m, "v");
                    }
                } else {
                    sd_bus_message_skip(m, "v");
                }
            }
            sd_bus_message_exit_container(m);
        }
        sd_bus_message_exit_container(m);
    }
    w->done = 1;
    return 0;
}

/* A portal call must be shorter than the watchdog of the recorder (8 s). */
#define PORTAL_CALL_US 5000000
/* The time the user has to pick a screen. */
#define PICK_SEC 60

/* Wait for the answer to a request. The user can need a while to pick a screen, so `beat` tells the watchdog
 * that this is not a hang, and `quit` ends the wait. */
static int portal_wait(sd_bus *bus, PortalWait *w, int timeout_sec, uint32_t *beat, const bool *quit) {
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    while (!w->done) {
        if (__atomic_load_n(quit, __ATOMIC_RELAXED)) return -ECANCELED;
        __atomic_fetch_add(beat, 1, __ATOMIC_RELAXED);
        int r = sd_bus_process(bus, NULL);
        if (r < 0) return r;
        if (r > 0) continue;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (now.tv_sec - start.tv_sec >= timeout_sec) return -ETIMEDOUT;
        sd_bus_wait(bus, 100000);
    }
    /* 1: the user cancelled. 2: it ended in another way, for example an old restore token. */
    return w->response == 0 ? 0 : (w->response == 1 ? -ECANCELED : -EACCES);
}

/* Close a picker that nobody waits for any more. The backend can be busy with it, so do not wait for an answer. */
static void portal_close(sd_bus *bus, const char *path, const char *iface) {
    sd_bus_message *m = NULL;
    if (sd_bus_message_new_method_call(bus, &m, "org.freedesktop.portal.Desktop", path, iface, "Close") >= 0) {
        sd_bus_message_set_expect_reply(m, 0);
        sd_bus_send(bus, m, NULL);
        sd_bus_flush(bus);
        sd_bus_message_unref(m);
    }
}

static void make_sender_id(sd_bus *bus, char *out, size_t n) {
    const char *uniq = NULL;
    sd_bus_get_unique_name(bus, &uniq);
    if (!uniq) {
        snprintf(out, n, "unknown");
        return;
    }
    if (uniq[0] == ':') uniq++;
    size_t i = 0;
    for (; uniq[i] && i + 1 < n; i++) {
        out[i] = (uniq[i] == '.') ? '_' : uniq[i];
    }
    out[i] = '\0';
}

static int portal_screencast_start(OcCapture *cap, const char *in_token, uint32_t *out_node_id, uint32_t *beat, const bool *quit, char *err_buf, size_t err_cap) {
    static unsigned counter = 0;
    sd_bus *bus = NULL;
    sd_bus_error err = SD_BUS_ERROR_NULL;
    sd_bus_message *msg = NULL, *reply = NULL;
    int r = sd_bus_open_user(&bus);
    if (r < 0) {
        snprintf(err_buf, err_cap, "sd_bus_open_user failed: %s", strerror(-r));
        return r;
    }
    cap->bus = bus;

    char sender[128];
    make_sender_id(bus, sender, sizeof(sender));
    unsigned pid = (unsigned)getpid();

    /* 1. CreateSession */
    char tok1[64], ses_tok[64], req1[256];
    snprintf(tok1, sizeof(tok1), "oc_cs_%u_%u", pid, ++counter);
    snprintf(ses_tok, sizeof(ses_tok), "oc_ses_%u_%u", pid, counter);
    snprintf(req1, sizeof(req1), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok1);

    PortalWait w1 = {0};
    sd_bus_slot *slot1 = NULL;
    char rule1[512];
    snprintf(rule1, sizeof(rule1),
             "type='signal',sender='org.freedesktop.portal.Desktop',"
             "interface='org.freedesktop.portal.Request',member='Response',path='%s'", req1);
    sd_bus_add_match(bus, &slot1, rule1, on_portal_response, &w1);

    r = sd_bus_message_new_method_call(bus, &msg,
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "CreateSession");
    if (r < 0) goto fail;
    sd_bus_message_open_container(msg, 'a', "{sv}");
    sd_bus_message_append(msg, "{sv}", "handle_token", "s", tok1);
    sd_bus_message_append(msg, "{sv}", "session_handle_token", "s", ses_tok);
    sd_bus_message_close_container(msg);

    r = sd_bus_call(bus, msg, PORTAL_CALL_US, &err, &reply);
    sd_bus_message_unref(msg); msg = NULL;
    if (r < 0) {
        sd_bus_slot_unref(slot1);
        snprintf(err_buf, err_cap, "CreateSession failed: %s", err.message ? err.message : strerror(-r));
        goto fail;
    }
    r = portal_wait(bus, &w1, 15, beat, quit);
    sd_bus_slot_unref(slot1);
    sd_bus_message_unref(reply); reply = NULL;
    if (r < 0 || !w1.session_handle[0]) {
        snprintf(err_buf, err_cap, "CreateSession response error (%d)", r);
        goto fail;
    }
    snprintf(cap->session_handle, sizeof(cap->session_handle), "%s", w1.session_handle);

    /* 2. SelectSources */
    char tok2[64], req2[256];
    snprintf(tok2, sizeof(tok2), "oc_ss_%u_%u", pid, ++counter);
    snprintf(req2, sizeof(req2), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok2);
    PortalWait w2 = {0};
    sd_bus_slot *slot2 = NULL;
    char rule2[512];
    snprintf(rule2, sizeof(rule2),
             "type='signal',sender='org.freedesktop.portal.Desktop',"
             "interface='org.freedesktop.portal.Request',member='Response',path='%s'", req2);
    sd_bus_add_match(bus, &slot2, rule2, on_portal_response, &w2);

    r = sd_bus_message_new_method_call(bus, &msg,
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "SelectSources");
    if (r < 0) { sd_bus_slot_unref(slot2); goto fail; }
    sd_bus_message_append(msg, "o", cap->session_handle);
    sd_bus_message_open_container(msg, 'a', "{sv}");
    sd_bus_message_append(msg, "{sv}", "handle_token", "s", tok2);
    sd_bus_message_append(msg, "{sv}", "types", "u", (uint32_t)1);       /* MONITOR */
    sd_bus_message_append(msg, "{sv}", "multiple", "b", 0);
    sd_bus_message_append(msg, "{sv}", "cursor_mode", "u", (uint32_t)2); /* Embedded on GPU */
    sd_bus_message_append(msg, "{sv}", "persist_mode", "u", (uint32_t)2);/* Persist until revoked */
    if (in_token && in_token[0]) {
        sd_bus_message_append(msg, "{sv}", "restore_token", "s", in_token);
    }
    sd_bus_message_close_container(msg);

    r = sd_bus_call(bus, msg, PORTAL_CALL_US, &err, &reply);
    sd_bus_message_unref(msg); msg = NULL;
    if (r < 0) {
        sd_bus_slot_unref(slot2);
        snprintf(err_buf, err_cap, "SelectSources failed: %s", err.message ? err.message : strerror(-r));
        goto fail;
    }
    /* Hyprland shows its picker here, KDE and GNOME show it in Start */
    r = portal_wait(bus, &w2, PICK_SEC, beat, quit);
    sd_bus_slot_unref(slot2);
    if (r == -ECANCELED || r == -ETIMEDOUT) portal_close(bus, req2, "org.freedesktop.portal.Request");
    sd_bus_message_unref(reply); reply = NULL;
    if (r < 0) {
        snprintf(err_buf, err_cap, "SelectSources rejected (%d)", r);
        goto fail;
    }

    /* 3. Start (may show KDE screen picker on first run if no restore_token) */
    char tok3[64], req3[256];
    snprintf(tok3, sizeof(tok3), "oc_st_%u_%u", pid, ++counter);
    snprintf(req3, sizeof(req3), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok3);
    PortalWait w3 = {0};
    sd_bus_slot *slot3 = NULL;
    char rule3[512];
    snprintf(rule3, sizeof(rule3),
             "type='signal',sender='org.freedesktop.portal.Desktop',"
             "interface='org.freedesktop.portal.Request',member='Response',path='%s'", req3);
    sd_bus_add_match(bus, &slot3, rule3, on_portal_response, &w3);

    r = sd_bus_message_new_method_call(bus, &msg,
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "Start");
    if (r < 0) { sd_bus_slot_unref(slot3); goto fail; }
    sd_bus_message_append(msg, "os", cap->session_handle, "");
    sd_bus_message_open_container(msg, 'a', "{sv}");
    sd_bus_message_append(msg, "{sv}", "handle_token", "s", tok3);
    sd_bus_message_close_container(msg);

    r = sd_bus_call(bus, msg, PORTAL_CALL_US, &err, &reply);
    sd_bus_message_unref(msg); msg = NULL;
    if (r < 0) {
        sd_bus_slot_unref(slot3);
        snprintf(err_buf, err_cap, "Start failed: %s", err.message ? err.message : strerror(-r));
        goto fail;
    }
    r = portal_wait(bus, &w3, PICK_SEC, beat, quit);
    sd_bus_slot_unref(slot3);
    if (r == -ECANCELED || r == -ETIMEDOUT) portal_close(bus, req3, "org.freedesktop.portal.Request");
    sd_bus_message_unref(reply); reply = NULL;
    if (r < 0 || w3.node_id == 0) {
        snprintf(err_buf, err_cap, "ScreenCast Start cancelled or no stream (%d)", r);
        goto fail;
    }
    *out_node_id = w3.node_id;
    cap->init_w = w3.width > 0 ? (uint32_t)w3.width : 0;
    cap->init_h = w3.height > 0 ? (uint32_t)w3.height : 0;
    if (w3.restore_token[0]) {
        snprintf(cap->restore_token, sizeof(cap->restore_token), "%s", w3.restore_token);
    }

    /* 4. OpenPipeWireRemote */
    r = sd_bus_message_new_method_call(bus, &msg,
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast", "OpenPipeWireRemote");
    if (r < 0) goto fail;
    sd_bus_message_append(msg, "o", cap->session_handle);
    sd_bus_message_open_container(msg, 'a', "{sv}");
    sd_bus_message_close_container(msg);

    r = sd_bus_call(bus, msg, PORTAL_CALL_US, &err, &reply);
    sd_bus_message_unref(msg); msg = NULL;
    if (r < 0) {
        snprintf(err_buf, err_cap, "OpenPipeWireRemote failed: %s", err.message ? err.message : strerror(-r));
        goto fail;
    }
    int fd = -1;
    r = sd_bus_message_read(reply, "h", &fd);
    if (r < 0 || fd < 0) {
        snprintf(err_buf, err_cap, "OpenPipeWireRemote returned invalid fd");
        sd_bus_message_unref(reply);
        goto fail;
    }
    cap->pw_fd = fcntl(fd, F_DUPFD_CLOEXEC, 3);
    sd_bus_message_unref(reply);
    sd_bus_error_free(&err);
    return cap->pw_fd >= 0 ? 0 : -errno;

fail:
    if (msg) sd_bus_message_unref(msg);
    if (reply) sd_bus_message_unref(reply);
    sd_bus_error_free(&err);
    return r < 0 ? r : -1;
}

/* ------------------------- PipeWire Video Stream ------------------------- */

static uint32_t spa_fmt_to_drm(uint32_t fmt, uint32_t *swap_rb) {
    *swap_rb = 0;
    switch (fmt) {
        case SPA_VIDEO_FORMAT_BGRA: return DRM_FORMAT_ARGB8888;
        case SPA_VIDEO_FORMAT_BGRx: return DRM_FORMAT_XRGB8888;
        case SPA_VIDEO_FORMAT_RGBA: *swap_rb = 1; return DRM_FORMAT_ABGR8888;
        case SPA_VIDEO_FORMAT_RGBx: *swap_rb = 1; return DRM_FORMAT_XBGR8888;
        default: return DRM_FORMAT_XRGB8888;
    }
}

static const struct spa_pod *build_video_format_pod(
    struct spa_pod_builder *b, uint32_t fps,
    const uint64_t *mods, size_t n_mods, bool with_modifiers, bool dont_fixate
);

static void on_pw_state_changed(void *userdata, enum pw_stream_state old, enum pw_stream_state state, const char *error) {
    (void)old;
    OcCapture *cap = (OcCapture *)userdata;
    pthread_mutex_lock(&cap->lock);
    if (state == PW_STREAM_STATE_STREAMING) {
        cap->ever_streamed = true;
        cap->lost = false;
        pthread_cond_broadcast(&cap->cond);
    } else if (state == PW_STREAM_STATE_ERROR) {
        cap->lost = true;
        if (error && error[0]) {
            snprintf(cap->last_err, sizeof(cap->last_err), "PipeWire stream error: %s", error);
        } else {
            snprintf(cap->last_err, sizeof(cap->last_err), "PipeWire stream error");
        }
        pthread_cond_broadcast(&cap->cond);
    } else if (state == PW_STREAM_STATE_UNCONNECTED && cap->ever_streamed) {
        cap->lost = true;
        snprintf(cap->last_err, sizeof(cap->last_err), "PipeWire stream disconnected");
        pthread_cond_broadcast(&cap->cond);
    }
    pthread_mutex_unlock(&cap->lock);
}

static void on_pw_param_changed(void *userdata, uint32_t id, const struct spa_pod *param) {
    OcCapture *cap = (OcCapture *)userdata;
    if (!param || id != SPA_PARAM_Format) return;

    struct spa_video_info info = {0};
    if (spa_format_parse(param, &info.media_type, &info.media_subtype) < 0) return;
    if (info.media_type != SPA_MEDIA_TYPE_video || info.media_subtype != SPA_MEDIA_SUBTYPE_raw) return;
    if (spa_format_video_raw_parse(param, &info.info.raw) < 0) return;

    uint64_t mod = DRM_FORMAT_MOD_INVALID;
    bool has_mod = false;
    const struct spa_pod_prop *mod_prop = spa_pod_find_prop(param, NULL, SPA_FORMAT_VIDEO_modifier);
    if (mod_prop) {
        uint32_t n_vals = 0, choice = 0;
        const struct spa_pod *val = spa_pod_get_values(&mod_prop->value, &n_vals, &choice);

        /* If PipeWire left the modifier unfixated (DONT_FIXATE), pick one concrete modifier and fixate now! */
        if (mod_prop->flags & SPA_POD_PROP_FLAG_DONT_FIXATE) {
            uint64_t chosen = DRM_FORMAT_MOD_LINEAR;
            bool picked = false;
            if (val && val->type == SPA_TYPE_Long && n_vals > 0) {
                const int64_t *mvals = (const int64_t *)SPA_POD_BODY_CONST(val);
                /* Prefer a concrete non-INVALID, non-LINEAR tiled GPU modifier when available */
                for (uint32_t i = 0; i < n_vals; i++) {
                    uint64_t m = (uint64_t)mvals[i];
                    if (m != (uint64_t)DRM_FORMAT_MOD_INVALID && m != (uint64_t)DRM_FORMAT_MOD_LINEAR) {
                        chosen = m;
                        picked = true;
                        break;
                    }
                }
                if (!picked) {
                    for (uint32_t i = 0; i < n_vals; i++) {
                        uint64_t m = (uint64_t)mvals[i];
                        if (m != (uint64_t)DRM_FORMAT_MOD_INVALID) {
                            chosen = m;
                            picked = true;
                            break;
                        }
                    }
                }
                if (!picked) {
                    chosen = (uint64_t)mvals[0];
                    picked = true;
                }
            }
            uint8_t fbuf[2048];
            struct spa_pod_builder fb = SPA_POD_BUILDER_INIT(fbuf, sizeof(fbuf));
            const struct spa_pod *fparams[2];
            int fn = 0;
            if (picked) {
                fparams[fn++] = build_video_format_pod(&fb, cap->target_fps, &chosen, 1, true, false);
            }
            fparams[fn++] = build_video_format_pod(&fb, cap->target_fps, NULL, 0, false, false);
            pw_stream_update_params(cap->stream, fparams, fn);
            return;
        }

        /* Fixated modifier: PipeWire may wrap a single Long inside SPA_TYPE_Choice (SPA_CHOICE_None). */
        if (val && val->type == SPA_TYPE_Long && n_vals > 0) {
            const int64_t *mvals = (const int64_t *)SPA_POD_BODY_CONST(val);
            mod = (uint64_t)mvals[0];
            has_mod = true;
        }
    }

    pthread_mutex_lock(&cap->lock);
    cap->format = info.info.raw;
    cap->modifier = mod;
    cap->has_format = true;
    cap->use_dmabuf = has_mod;
    pthread_cond_broadcast(&cap->cond);
    pthread_mutex_unlock(&cap->lock);

    uint8_t buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[2];
    int n_params = 0;

    uint32_t data_types = has_mod
        ? ((1u << SPA_DATA_DmaBuf) | (1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr))
        : ((1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr));

    params[n_params++] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_CHOICE_RANGE_Int(1, 1, 4),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(data_types));

    params[n_params++] = spa_pod_builder_add_object(
        &b, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_header)));

    pw_stream_update_params(cap->stream, params, n_params);
}

static void on_pw_process(void *userdata) {
    OcCapture *cap = (OcCapture *)userdata;
    struct pw_buffer *b = NULL, *latest = NULL;
    while ((b = pw_stream_dequeue_buffer(cap->stream)) != NULL) {
        if (latest) pw_stream_queue_buffer(cap->stream, latest);
        latest = b;
    }
    if (!latest) return;

    struct spa_buffer *sb = latest->buffer;
    if (!sb || sb->n_datas == 0 ||
        (sb->datas[0].chunk && (sb->datas[0].chunk->flags & SPA_CHUNK_FLAG_CORRUPTED))) {
        pw_stream_queue_buffer(cap->stream, latest);
        return;
    }

    pthread_mutex_lock(&cap->lock);
    if (!cap->has_format || cap->closed) {
        pthread_mutex_unlock(&cap->lock);
        pw_stream_queue_buffer(cap->stream, latest);
        return;
    }

    if (sb->datas[0].type == SPA_DATA_DmaBuf && sb->datas[0].fd >= 0) {
        /* Hold the newest PipeWire buffer directly (zero-copy!) */
        if (cap->pending_buf) {
            pw_stream_queue_buffer(cap->stream, cap->pending_buf);
        }
        cap->pending_buf = latest;
        cap->has_new_frame = true;
        pthread_cond_signal(&cap->cond);
        pthread_mutex_unlock(&cap->lock);
        return;
    }

    /* MemFd / MemPtr fallback */
    uint8_t *src = sb->datas[0].data;
    uint32_t stride = sb->datas[0].chunk ? (uint32_t)sb->datas[0].chunk->stride : cap->format.size.width * 4;
    uint32_t size = sb->datas[0].chunk ? sb->datas[0].chunk->size : 0;
    uint32_t offset = sb->datas[0].chunk ? sb->datas[0].chunk->offset : 0;
    void *mapped = NULL;
    size_t map_len = 0;
    if (!src && sb->datas[0].type == SPA_DATA_MemFd && sb->datas[0].fd >= 0 && size > 0) {
        map_len = sb->datas[0].maxsize;
        mapped = mmap(NULL, map_len, PROT_READ, MAP_SHARED, sb->datas[0].fd, 0);
        if (mapped != MAP_FAILED) {
            src = (uint8_t *)mapped + offset;
        } else {
            mapped = NULL;
        }
    } else if (src) {
        src += offset;
    }

    if (src && stride > 0 && cap->format.size.height > 0) {
        size_t need = (size_t)stride * cap->format.size.height;
        if (need > cap->cpu_staging_cap) {
            uint8_t *nb = realloc(cap->cpu_staging, need);
            if (nb) { cap->cpu_staging = nb; cap->cpu_staging_cap = need; }
        }
        if (cap->cpu_staging && need <= cap->cpu_staging_cap) {
            size_t copy_n = size > 0 && size < need ? size : need;
            memcpy(cap->cpu_staging, src, copy_n);
            cap->cpu_w = cap->format.size.width;
            cap->cpu_h = cap->format.size.height;
            cap->cpu_stride = stride;
            cap->cpu_fourcc = spa_fmt_to_drm(cap->format.format, &cap->cpu_swap_rb);
            if (cap->pending_buf) {
                pw_stream_queue_buffer(cap->stream, cap->pending_buf);
                cap->pending_buf = NULL;
            }
            cap->has_new_frame = true;
            pthread_cond_signal(&cap->cond);
        }
    }

    if (mapped) munmap(mapped, map_len);
    pthread_mutex_unlock(&cap->lock);
    pw_stream_queue_buffer(cap->stream, latest);
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_pw_state_changed,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

static const struct spa_pod *build_video_format_pod(
    struct spa_pod_builder *b, uint32_t fps,
    const uint64_t *mods, size_t n_mods, bool with_modifiers, bool dont_fixate
) {
    struct spa_pod_frame f[2];
    spa_pod_builder_push_object(b, &f[0], SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
    spa_pod_builder_add(b,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(5,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_RGBA,
            SPA_VIDEO_FORMAT_RGBx),
        0);

    if (with_modifiers && n_mods > 0) {
        if (dont_fixate && n_mods > 1) {
            spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier,
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE);
            spa_pod_builder_push_choice(b, &f[1], SPA_CHOICE_Enum, 0);
            spa_pod_builder_long(b, (int64_t)mods[0]);
            for (size_t i = 0; i < n_mods; i++) {
                spa_pod_builder_long(b, (int64_t)mods[i]);
            }
            spa_pod_builder_pop(b, &f[1]);
        } else {
            spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier, SPA_POD_PROP_FLAG_MANDATORY);
            spa_pod_builder_long(b, (int64_t)mods[0]);
        }
    }

    spa_pod_builder_add(b,
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
            &SPA_RECTANGLE(1920, 1080),
            &SPA_RECTANGLE(1, 1),
            &SPA_RECTANGLE(16384, 16384)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(fps, 1),
            &SPA_FRACTION(0, 1),
            &SPA_FRACTION(240, 1)),
        0);
    return spa_pod_builder_pop(b, &f[0]);
}

/* ------------------------- Public C API ------------------------- */

OcCapture *oc_cap_open_wayland(
    uint32_t fps,
    const char *restore_token,
    const uint64_t *mods,
    size_t n_mods,
    char *out_token,
    size_t out_token_cap,
    uint32_t *beat,
    const bool *quit,
    int *given_up, /* 1: the user cancelled, nobody answered, or `quit`. Do not ask again at once. */
    char *err_buf,
    size_t err_cap
) {
    static int pw_inited = 0;
    if (!pw_inited) {
        pw_init(NULL, NULL);
        pw_inited = 1;
    }

    OcCapture *cap = calloc(1, sizeof(OcCapture));
    if (!cap) return NULL;
    cap->pw_fd = -1;
    cap->target_fps = fps;
    pthread_mutex_init(&cap->lock, NULL);
    pthread_cond_init(&cap->cond, NULL);

    uint32_t node_id = 0;
    int r = portal_screencast_start(cap, restore_token, &node_id, beat, quit, err_buf, err_cap);
    if (r < 0) {
        *given_up = r == -ECANCELED || r == -ETIMEDOUT;
        if (cap->bus) sd_bus_unref(cap->bus);
        free(cap);
        return NULL;
    }
    if (out_token && out_token_cap > 0) {
        snprintf(out_token, out_token_cap, "%s", cap->restore_token);
    }

    cap->loop = pw_thread_loop_new("quantize-pw-video", NULL);
    if (!cap->loop) {
        snprintf(err_buf, err_cap, "pw_thread_loop_new failed");
        goto fail;
    }
    pw_thread_loop_lock(cap->loop);
    if (pw_thread_loop_start(cap->loop) < 0) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_cap, "pw_thread_loop_start failed");
        goto fail;
    }

    cap->context = pw_context_new(pw_thread_loop_get_loop(cap->loop), NULL, 0);
    cap->core = pw_context_connect_fd(cap->context, cap->pw_fd, NULL, 0);
    if (!cap->core) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_cap, "pw_context_connect_fd failed");
        goto fail;
    }
    cap->pw_fd = -1; /* owned by pw_core now */

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_APP_NAME, "Quantize",
        NULL);
    cap->stream = pw_stream_new(cap->core, "Quantize Screen", props);
    if (!cap->stream) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_cap, "pw_stream_new failed");
        goto fail;
    }
    pw_stream_add_listener(cap->stream, &cap->stream_listener, &stream_events, cap);

    uint8_t buf[4096];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[2];
    int n_params = 0;
    if (mods && n_mods > 0) {
        params[n_params++] = build_video_format_pod(&b, fps, mods, n_mods, true, true);
    }
    params[n_params++] = build_video_format_pod(&b, fps, NULL, 0, false, false);

    /* Never set PW_STREAM_FLAG_MAP_BUFFERS with DMA-BUF: tiled VRAM buffers are not CPU-mappable! */
    if (pw_stream_connect(cap->stream, PW_DIRECTION_INPUT, node_id,
            PW_STREAM_FLAG_AUTOCONNECT,
            params, n_params) < 0) {
        pw_thread_loop_unlock(cap->loop);
        snprintf(err_buf, err_cap, "pw_stream_connect failed");
        goto fail;
    }
    pw_thread_loop_unlock(cap->loop);

    /* Wait up to 4 seconds for negotiated format AND buffer allocation (PW_STREAM_STATE_STREAMING) */
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += 4;
    pthread_mutex_lock(&cap->lock);
    while ((!cap->has_format || !cap->ever_streamed) && !cap->lost) {
        if (pthread_cond_timedwait(&cap->cond, &cap->lock, &deadline) == ETIMEDOUT) break;
    }
    bool failed = cap->lost || !cap->has_format;
    if (failed) {
        snprintf(err_buf, err_cap, "%s",
                 cap->last_err[0] ? cap->last_err
                                  : (!cap->has_format ? "Timed out waiting for PipeWire video format"
                                                      : "PipeWire stream failed during negotiation"));
    }
    pthread_mutex_unlock(&cap->lock);
    if (failed) {
        goto fail;
    }
    return cap;

fail:
    if (cap->loop) {
        pw_thread_loop_stop(cap->loop);
        if (cap->stream) pw_stream_destroy(cap->stream);
        if (cap->core) pw_core_disconnect(cap->core);
        if (cap->context) pw_context_destroy(cap->context);
        pw_thread_loop_destroy(cap->loop);
    }
    if (cap->pw_fd >= 0) close(cap->pw_fd);
    if (cap->bus) sd_bus_unref(cap->bus);
    free(cap);
    return NULL;
}

OcCapture *oc_cap_open_x11(int x, int y, int w, int h, char *err_buf, size_t err_cap) {
    Display *dpy = XOpenDisplay(NULL);
    if (!dpy) {
        snprintf(err_buf, err_cap, "XOpenDisplay failed");
        return NULL;
    }
    int scr = DefaultScreen(dpy);
    if (w <= 0 || h <= 0) {
        x = 0; y = 0;
        w = DisplayWidth(dpy, scr);
        h = DisplayHeight(dpy, scr);
    }
    OcCapture *cap = calloc(1, sizeof(OcCapture));
    if (!cap) { XCloseDisplay(dpy); return NULL; }
    cap->is_x11 = true;
    cap->xdisplay = dpy;
    cap->x_x = x; cap->x_y = y; cap->x_w = w; cap->x_h = h;
    cap->init_w = (uint32_t)w; cap->init_h = (uint32_t)h;

    cap->ximg = XShmCreateImage(dpy, DefaultVisual(dpy, scr), DefaultDepth(dpy, scr),
                                ZPixmap, NULL, &cap->xshm, (unsigned)w, (unsigned)h);
    if (!cap->ximg) {
        snprintf(err_buf, err_cap, "XShmCreateImage failed");
        XCloseDisplay(dpy);
        free(cap);
        return NULL;
    }
    cap->xshm.shmid = shmget(IPC_PRIVATE, (size_t)cap->ximg->bytes_per_line * (size_t)cap->ximg->height, IPC_CREAT | 0600);
    cap->xshm.shmaddr = cap->ximg->data = shmat(cap->xshm.shmid, NULL, 0);
    cap->xshm.readOnly = False;
    XShmAttach(dpy, &cap->xshm);
    shmctl(cap->xshm.shmid, IPC_RMID, NULL);
    return cap;
}

void oc_cap_size(OcCapture *cap, uint32_t *w, uint32_t *h, uint32_t *is_dmabuf) {
    if (!cap) return;
    if (cap->is_x11) {
        *w = (uint32_t)cap->x_w;
        *h = (uint32_t)cap->x_h;
        *is_dmabuf = 0;
        return;
    }
    pthread_mutex_lock(&cap->lock);
    *w = cap->has_format ? cap->format.size.width : cap->init_w;
    *h = cap->has_format ? cap->format.size.height : cap->init_h;
    *is_dmabuf = cap->use_dmabuf ? 1 : 0;
    pthread_mutex_unlock(&cap->lock);
}

int oc_cap_is_lost(OcCapture *cap) {
    if (!cap) return 1;
    if (cap->is_x11) return 0;
    pthread_mutex_lock(&cap->lock);
    int lost = cap->lost ? 1 : 0;
    pthread_mutex_unlock(&cap->lock);
    return lost;
}

void oc_cap_release_frame(OcCapture *cap) {
    if (!cap || cap->is_x11) return;
    struct pw_buffer *old = NULL;
    pthread_mutex_lock(&cap->lock);
    old = cap->held_buf;
    cap->held_buf = NULL;
    pthread_mutex_unlock(&cap->lock);
    if (old && cap->loop && cap->stream) {
        pw_thread_loop_lock(cap->loop);
        pw_stream_queue_buffer(cap->stream, old);
        pw_thread_loop_unlock(cap->loop);
    }
}

/* Returns 1 if new frame populated in `out`, 0 if still/timeout, -1 if lost */
int oc_cap_grab(OcCapture *cap, uint32_t wait_ms, OcFrame *out) {
    if (!cap || !out) return -1;
    memset(out, 0, sizeof(*out));
    for (int i = 0; i < 4; i++) out->fds[i] = -1;

    if (cap->is_x11) {
        if (!XShmGetImage(cap->xdisplay, DefaultRootWindow(cap->xdisplay), cap->ximg, cap->x_x, cap->x_y, AllPlanes)) {
            return -1;
        }
        out->width = (uint32_t)cap->x_w;
        out->height = (uint32_t)cap->x_h;
        out->fourcc = DRM_FORMAT_XRGB8888;
        out->is_dmabuf = 0;
        out->cpu_data = (const uint8_t *)cap->ximg->data;
        out->cpu_stride = (uint32_t)cap->ximg->bytes_per_line;
        out->swap_rb = 0;
        return 1;
    }

    oc_cap_release_frame(cap);

    pthread_mutex_lock(&cap->lock);
    if (!cap->has_new_frame && wait_ms > 0 && !cap->lost) {
        struct timespec ts;
        clock_gettime(CLOCK_REALTIME, &ts);
        uint64_t ns = (uint64_t)ts.tv_nsec + (uint64_t)wait_ms * 1000000ULL;
        ts.tv_sec += (time_t)(ns / 1000000000ULL);
        ts.tv_nsec = (long)(ns % 1000000000ULL);
        pthread_cond_timedwait(&cap->cond, &cap->lock, &ts);
    }
    if (cap->lost) {
        pthread_mutex_unlock(&cap->lock);
        return -1;
    }
    if (!cap->has_new_frame) {
        pthread_mutex_unlock(&cap->lock);
        return 0;
    }
    cap->has_new_frame = false;

    if (cap->pending_buf) {
        cap->held_buf = cap->pending_buf;
        cap->pending_buf = NULL;
        struct spa_buffer *sb = cap->held_buf->buffer;
        out->width = cap->format.size.width;
        out->height = cap->format.size.height;
        out->fourcc = spa_fmt_to_drm(cap->format.format, &out->swap_rb);
        out->modifier = cap->modifier;
        out->is_dmabuf = 1;
        out->n_planes = sb->n_datas > 4 ? 4 : sb->n_datas;
        for (uint32_t i = 0; i < out->n_planes; i++) {
            out->fds[i] = (int32_t)sb->datas[i].fd;
            out->strides[i] = (sb->datas[i].chunk && sb->datas[i].chunk->stride > 0)
                ? (uint32_t)sb->datas[i].chunk->stride
                : out->width * 4;
            out->offsets[i] = sb->datas[i].chunk ? sb->datas[i].chunk->offset : 0;
        }
        pthread_mutex_unlock(&cap->lock);
        return 1;
    }

    if (cap->cpu_staging && cap->cpu_w > 0 && cap->cpu_h > 0) {
        out->width = cap->cpu_w;
        out->height = cap->cpu_h;
        out->fourcc = cap->cpu_fourcc;
        out->is_dmabuf = 0;
        out->cpu_data = cap->cpu_staging;
        out->cpu_stride = cap->cpu_stride;
        out->swap_rb = cap->cpu_swap_rb;
        pthread_mutex_unlock(&cap->lock);
        return 1;
    }

    pthread_mutex_unlock(&cap->lock);
    return 0;
}

void oc_cap_close(OcCapture *cap) {
    if (!cap) return;
    if (cap->is_x11) {
        if (cap->ximg) {
            XShmDetach(cap->xdisplay, &cap->xshm);
            shmdt(cap->xshm.shmaddr);
            cap->ximg->data = NULL;
            XDestroyImage(cap->ximg);
        }
        if (cap->xdisplay) XCloseDisplay(cap->xdisplay);
        free(cap);
        return;
    }

    oc_cap_release_frame(cap);
    pthread_mutex_lock(&cap->lock);
    cap->closed = true;
    struct pw_buffer *pend = cap->pending_buf;
    cap->pending_buf = NULL;
    pthread_mutex_unlock(&cap->lock);

    if (cap->loop) {
        pw_thread_loop_lock(cap->loop);
        if (pend && cap->stream) pw_stream_queue_buffer(cap->stream, pend);
        if (cap->stream) pw_stream_destroy(cap->stream);
        if (cap->core) pw_core_disconnect(cap->core);
        if (cap->context) pw_context_destroy(cap->context);
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_thread_loop_destroy(cap->loop);
    }
    if (cap->bus) {
        if (cap->session_handle[0]) {
            sd_bus_call_method(cap->bus, "org.freedesktop.portal.Desktop",
                cap->session_handle, "org.freedesktop.portal.Session", "Close",
                NULL, NULL, "");
        }
        sd_bus_unref(cap->bus);
    }
    free(cap->cpu_staging);
    pthread_mutex_destroy(&cap->lock);
    pthread_cond_destroy(&cap->cond);
    free(cap);
}
