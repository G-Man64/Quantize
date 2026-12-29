#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>
#include <pipewire/extensions/metadata.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

static int64_t mono_ns_now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

/* ------------------------- AAC-LC 48kHz Stereo Encoder ------------------------- */

typedef void (*OcAacCb)(const uint8_t *data, int size, void *userdata);

typedef struct {
    AVCodecContext *ctx;
    AVFrame *frame;
    AVPacket *pkt;
    int64_t pts;
} OcAac;

OcAac *oc_aac_open(uint32_t bitrate) {
    av_log_set_level(AV_LOG_ERROR);
    const AVCodec *codec = avcodec_find_encoder_by_name("aac");
    if (!codec) codec = avcodec_find_encoder(AV_CODEC_ID_AAC);
    if (!codec) return NULL;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) return NULL;
    ctx->sample_rate = 48000;
    av_channel_layout_default(&ctx->ch_layout, 2);
    ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
    ctx->bit_rate = bitrate > 0 ? (int64_t)bitrate : 320000;
    ctx->profile = AV_PROFILE_AAC_LOW;
    ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER; /* raw AAC frames without ADTS */

    if (avcodec_open2(ctx, codec, NULL) < 0) {
        avcodec_free_context(&ctx);
        return NULL;
    }

    OcAac *a = calloc(1, sizeof(OcAac));
    if (!a) { avcodec_free_context(&ctx); return NULL; }
    a->ctx = ctx;
    a->pkt = av_packet_alloc();
    a->frame = av_frame_alloc();
    a->frame->nb_samples = 1024;
    a->frame->format = AV_SAMPLE_FMT_FLTP;
    a->frame->sample_rate = 48000;
    av_channel_layout_default(&a->frame->ch_layout, 2);
    if (av_frame_get_buffer(a->frame, 0) < 0) {
        av_frame_free(&a->frame);
        av_packet_free(&a->pkt);
        avcodec_free_context(&a->ctx);
        free(a);
        return NULL;
    }
    return a;
}

int oc_aac_encode(OcAac *a, const int16_t *pcm, int samples, OcAacCb cb, void *userdata) {
    if (!a || !pcm || samples != 1024) return -EINVAL;
    av_frame_make_writable(a->frame);
    float *l = (float *)a->frame->data[0];
    float *r = (float *)a->frame->data[1];
    const float inv = 1.0f / 32768.0f;
    for (int i = 0; i < 1024; i++) {
        l[i] = (float)pcm[i * 2] * inv;
        r[i] = (float)pcm[i * 2 + 1] * inv;
    }
    a->frame->pts = a->pts;
    a->pts += 1024;

    int rc = avcodec_send_frame(a->ctx, a->frame);
    if (rc < 0) return rc;
    while (1) {
        rc = avcodec_receive_packet(a->ctx, a->pkt);
        if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF) return 0;
        if (rc < 0) return rc;
        if (cb && a->pkt->size > 0) cb(a->pkt->data, a->pkt->size, userdata);
        av_packet_unref(a->pkt);
    }
}

void oc_aac_close(OcAac *a) {
    if (!a) return;
    if (a->ctx) {
        avcodec_send_frame(a->ctx, NULL);
        while (avcodec_receive_packet(a->ctx, a->pkt) == 0) {
            av_packet_unref(a->pkt);
        }
        avcodec_free_context(&a->ctx);
    }
    av_frame_free(&a->frame);
    av_packet_free(&a->pkt);
    free(a);
}

/* ------------------------- PipeWire Device Enumeration ------------------------- */

typedef void (*OcDevCb)(const char *id, const char *desc, void *userdata);

typedef struct {
    int want_mic;
    OcDevCb cb;
    void *userdata;
    struct pw_main_loop *loop;
    int sync_seq;
} DevListCtx;

static void on_dev_global(void *data, uint32_t id, uint32_t permissions,
                          const char *type, uint32_t version, const struct spa_dict *props) {
    (void)id; (void)permissions; (void)version;
    DevListCtx *c = (DevListCtx *)data;
    if (!props || strcmp(type, PW_TYPE_INTERFACE_Node) != 0) return;
    const char *media_class = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!media_class) return;
    bool match = c->want_mic
        ? (strcmp(media_class, "Audio/Source") == 0 || strcmp(media_class, "Audio/Source/Virtual") == 0)
        : (strcmp(media_class, "Audio/Sink") == 0);
    if (!match) return;
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *desc = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
    if (!desc) desc = spa_dict_lookup(props, PW_KEY_NODE_NICK);
    if (!desc) desc = name;
    if (name && desc && c->cb) {
        c->cb(name, desc, c->userdata);
    }
}

static void on_dev_done(void *data, uint32_t id, int seq) {
    (void)id;
    DevListCtx *c = (DevListCtx *)data;
    if (seq == c->sync_seq) {
        pw_main_loop_quit(c->loop);
    }
}

static const struct pw_registry_events dev_reg_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_dev_global,
};

static const struct pw_core_events dev_core_events = {
    PW_VERSION_CORE_EVENTS,
    .done = on_dev_done,
};

void oc_audio_list_devices(int want_mic, OcDevCb cb, void *userdata) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }

    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    if (!loop) return;
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    struct pw_core *core = pw_context_connect(ctx, NULL, 0);
    if (!core) {
        pw_context_destroy(ctx);
        pw_main_loop_destroy(loop);
        return;
    }
    struct pw_registry *reg = pw_core_get_registry(core, PW_VERSION_REGISTRY, 0);
    struct spa_hook reg_l = {0}, core_l = {0};
    DevListCtx dl = { want_mic, cb, userdata, loop, 0 };
    pw_registry_add_listener(reg, &reg_l, &dev_reg_events, &dl);
    pw_core_add_listener(core, &core_l, &dev_core_events, &dl);
    dl.sync_seq = pw_core_sync(core, PW_ID_CORE, 0);
    pw_main_loop_run(loop);

    spa_hook_remove(&reg_l);
    spa_hook_remove(&core_l);
    pw_proxy_destroy((struct pw_proxy *)reg);
    pw_core_disconnect(core);
    pw_context_destroy(ctx);
    pw_main_loop_destroy(loop);
}

/* ------------------------- PipeWire Multi-Track Audio Capture ------------------------- */

/*
 * Lanes passed to Rust callback:
 *   0 = Desktop sink monitor (full system mix or chosen sound device)
 *   1 = Voice chat streams (Discord, Vesktop, TeamSpeak, Mumble, VOIP sinks, Communication role)
 *   2 = Microphone input
 *   3 = Non-voice Game/Desktop streams feeding default sink (clean zero-bleed Game track)
 */
typedef void (*OcAudioPktCb)(int lane, uint32_t stream_id, int64_t ts_ns, const int16_t *pcm, int frames, void *userdata);

static const char *VOICE_APPS[] = {
    "discord", "discordptb", "discordcanary", "vesktop", "equibop",
    "armcord", "webcord", "legcord", "dorc", "ripcord",
    "teamspeak", "ts3client", "mumble", "guilded", "revolt",
    "element", "telegram", "skype", "zoom", "slack",
    "webrtc", "voip", "voiceengine", "steam voice",
    NULL
};

static bool str_contains_ci(const char *hay, const char *needle) {
    if (!hay || !hay[0] || !needle || !needle[0]) return false;
    char low[256];
    size_t i = 0;
    for (; hay[i] && i + 1 < sizeof(low); i++) low[i] = (char)tolower((unsigned char)hay[i]);
    low[i] = '\0';
    return strstr(low, needle) != NULL;
}

static bool is_voice_text(const char *s) {
    if (!s || !s[0]) return false;
    char low[256];
    size_t i = 0;
    for (; s[i] && i + 1 < sizeof(low); i++) low[i] = (char)tolower((unsigned char)s[i]);
    low[i] = '\0';
    for (int k = 0; VOICE_APPS[k]; k++) {
        if (strstr(low, VOICE_APPS[k]) != NULL) return true;
    }
    return false;
}

static bool is_voice_props(const struct spa_dict *props) {
    const char *role = spa_dict_lookup(props, PW_KEY_MEDIA_ROLE);
    if (role && strcasecmp(role, "Communication") == 0) return true;
    const char *bin = spa_dict_lookup(props, PW_KEY_APP_PROCESS_BINARY);
    const char *app = spa_dict_lookup(props, PW_KEY_APP_NAME);
    const char *node_name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *desc = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
    const char *mname = spa_dict_lookup(props, PW_KEY_MEDIA_NAME);
    return is_voice_text(bin) || is_voice_text(app) || is_voice_text(node_name) ||
           is_voice_text(desc) || is_voice_text(mname);
}

static bool is_self_props(const struct spa_dict *props) {
    const char *app = spa_dict_lookup(props, PW_KEY_APP_NAME);
    const char *node_name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    const char *bin = spa_dict_lookup(props, PW_KEY_APP_PROCESS_BINARY);
    return str_contains_ci(app, "quantize") || str_contains_ci(node_name, "quantize") ||
           str_contains_ci(bin, "quantize");
}

/* Extract `"name":"..."` from WirePlumber default.audio.sink JSON metadata */
static bool parse_json_name(const char *json, char *out, size_t cap) {
    if (!json) return false;
    const char *p = strstr(json, "\"name\"");
    if (!p) return false;
    p = strchr(p + 6, ':');
    if (!p) return false;
    while (*p && (*p == ':' || *p == ' ' || *p == '\t')) p++;
    if (*p != '"') return false;
    p++;
    size_t i = 0;
    while (*p && *p != '"' && i + 1 < cap) {
        if (*p == '\\' && p[1]) p++;
        out[i++] = *p++;
    }
    out[i] = '\0';
    return i > 0;
}

#define MAX_TRACKED_NODES 64
#define MAX_TRACKED_LINKS 256
#define MAX_GRAPH_NODES 128
#define MAX_SUB_STREAMS 16
#define MAX_CUSTOM_TRACKS 6

typedef struct OcAudioCap OcAudioCap;

typedef struct {
    OcAudioCap *owner;
    int lane; /* 0 = desktop, 1 = voice, 2 = mic, 3 = game */
    uint32_t stream_id;
    struct pw_stream *stream;
    struct spa_hook listener;
    bool active;
} AudioLaneStream;

typedef struct {
    uint32_t id;
    char name[256];
} SinkInfo;

typedef struct {
    uint32_t id;
    char serial[64];
    char name[256];
    bool is_voice;
    bool is_self;
} OutNodeInfo;

typedef struct {
    uint32_t id;
    uint32_t out_node;
    uint32_t in_node;
} LinkInfo;

/* Every node with a media class. `group` joins the two ends of a loopback, filter-chain or combined
 * sink; it is only in the full node info, not in the registry, so each node is bound. */
typedef struct {
    OcAudioCap *owner;
    uint32_t id;
    struct pw_proxy *proxy; /* NULL = free slot */
    struct spa_hook listener;
    char mclass[48];
    char group[96];
} GraphNode;

struct OcAudioCap {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_registry *reg;
    struct spa_hook reg_listener;
    struct pw_metadata *meta;
    struct spa_hook meta_listener;
    uint32_t meta_id;

    AudioLaneStream desktop;
    AudioLaneStream mic;
    AudioLaneStream voice_streams[MAX_SUB_STREAMS];
    AudioLaneStream game_streams[MAX_SUB_STREAMS];
    AudioLaneStream custom_streams[MAX_CUSTOM_TRACKS];
    bool custom_mode;
    int custom_n;
    int custom_voice_lane; /* -1 if none */

    SinkInfo sinks[MAX_TRACKED_NODES];
    size_t n_sinks;
    OutNodeInfo outputs[MAX_TRACKED_NODES];
    size_t n_outputs;
    LinkInfo links[MAX_TRACKED_LINKS];
    size_t n_links;
    GraphNode nodes[MAX_GRAPH_NODES];
    char default_sink_name[256];

    bool want_desktop;
    bool want_mic;
    bool want_voice_sep; /* true only when desktop_dev is empty ("Same as system") */
    bool watch_graph;    /* the registry is needed: voice separation, or >=2 custom tracks */
    char desktop_dev[256];
    char mic_dev[256];

    volatile int active_voice_count;
    volatile int active_game_count;

    OcAudioPktCb cb;
    void *userdata;
    pthread_mutex_t lock;
};

static void on_audio_process(void *userdata) {
    AudioLaneStream *ls = (AudioLaneStream *)userdata;
    OcAudioCap *cap = ls->owner;
    struct pw_buffer *b = pw_stream_dequeue_buffer(ls->stream);
    if (!b) return;

    struct spa_buffer *sb = b->buffer;
    if (sb && sb->n_datas > 0 && sb->datas[0].data && sb->datas[0].chunk) {
        uint32_t off = sb->datas[0].chunk->offset;
        uint32_t size = sb->datas[0].chunk->size;
        int frames = (int)(size / 4); /* 2 channels * 2 bytes (S16 stereo) */
        if (frames > 0 && cap->cb) {
            /* The time of the graph cycle, not of this callback: all streams of one cycle share it */
            struct pw_time t = {0};
            int64_t now = pw_stream_get_time_n(ls->stream, &t, sizeof(t)) == 0 && t.now > 0 ? t.now : mono_ns_now();
            int64_t ts = now - ((int64_t)frames * 1000000000LL / 48000LL);
            const int16_t *pcm = (const int16_t *)((const uint8_t *)sb->datas[0].data + off);
            cap->cb(ls->lane, ls->stream_id, ts, pcm, frames, cap->userdata);
        }
    }
    pw_stream_queue_buffer(ls->stream, b);
}

static const struct pw_stream_events audio_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_audio_process,
};

static int connect_audio_stream(
    OcAudioCap *cap, AudioLaneStream *ls, int lane, uint32_t stream_id,
    const char *stream_name, bool capture_sink, bool dont_reconnect, const char *target_obj
) {
    memset(ls, 0, sizeof(*ls));
    ls->owner = cap;
    ls->lane = lane;
    ls->stream_id = stream_id;
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_APP_NAME, "Quantize",
        PW_KEY_NODE_LATENCY, "1024/48000",
        NULL);
    if (capture_sink) {
        pw_properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, "true");
    }
    if (dont_reconnect) {
        pw_properties_set(props, "node.dont-reconnect", "true");
    }
    if (target_obj && target_obj[0]) {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_obj);
    }

    ls->stream = pw_stream_new(cap->core, stream_name, props);
    if (!ls->stream) return -1;
    pw_stream_add_listener(ls->stream, &ls->listener, &audio_stream_events, ls);

    uint8_t buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    struct spa_audio_info_raw info = {0};
    info.format = SPA_AUDIO_FORMAT_S16;
    info.rate = 48000;
    info.channels = 2;
    info.position[0] = SPA_AUDIO_CHANNEL_FL;
    info.position[1] = SPA_AUDIO_CHANNEL_FR;
    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);

    int r = pw_stream_connect(ls->stream, PW_DIRECTION_INPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params, 1);
    if (r < 0) {
        pw_stream_destroy(ls->stream);
        ls->stream = NULL;
        return r;
    }
    ls->active = true;
    return 0;
}

static void disconnect_audio_stream(AudioLaneStream *ls) {
    if (ls->stream) {
        spa_hook_remove(&ls->listener);
        pw_stream_destroy(ls->stream);
        ls->stream = NULL;
    }
    ls->active = false;
    ls->stream_id = 0;
}

static uint32_t resolve_default_sink_id(OcAudioCap *cap) {
    if (cap->default_sink_name[0]) {
        for (size_t i = 0; i < cap->n_sinks; i++) {
            if (strcmp(cap->sinks[i].name, cap->default_sink_name) == 0) {
                return cap->sinks[i].id;
            }
        }
    }
    /* Fallback: if our desktop capture stream is linked from a sink, use that sink */
    if (cap->desktop.stream) {
        uint32_t did = pw_stream_get_node_id(cap->desktop.stream);
        if (did != SPA_ID_INVALID) {
            for (size_t i = 0; i < cap->n_links; i++) {
                if (cap->links[i].in_node == did) {
                    uint32_t src = cap->links[i].out_node;
                    for (size_t j = 0; j < cap->n_sinks; j++) {
                        if (cap->sinks[j].id == src) return src;
                    }
                }
            }
        }
    }
    /* Second fallback: sink receiving the most links from Stream/Output/Audio nodes */
    uint32_t best = 0;
    size_t best_cnt = 0;
    for (size_t i = 0; i < cap->n_sinks; i++) {
        size_t cnt = 0;
        for (size_t j = 0; j < cap->n_links; j++) {
            if (cap->links[j].in_node == cap->sinks[i].id) cnt++;
        }
        if (cnt > best_cnt) {
            best_cnt = cnt;
            best = cap->sinks[i].id;
        }
    }
    return best;
}

static bool node_links_to(OcAudioCap *cap, uint32_t out_node, uint32_t in_node) {
    for (size_t i = 0; i < cap->n_links; i++) {
        if (cap->links[i].out_node == out_node && cap->links[i].in_node == in_node) {
            return true;
        }
    }
    return false;
}

static GraphNode *graph_node(OcAudioCap *cap, uint32_t id) {
    for (size_t i = 0; i < MAX_GRAPH_NODES; i++) {
        if (cap->nodes[i].proxy && cap->nodes[i].id == id) return &cap->nodes[i];
    }
    return NULL;
}

/* Does sound that enters `a` come out of `b`, another node of the same module? */
static bool group_carries(const GraphNode *a, const GraphNode *b) {
    if (a == b || !a->group[0] || strcmp(a->group, b->group) != 0) return false;
    if (strncmp(a->group, "echo-cancel", 11) == 0) {
        /* Two separate paths: sink -> playback and capture -> source */
        return (strcmp(a->mclass, "Audio/Sink") == 0 && strcmp(b->mclass, "Stream/Output/Audio") == 0) ||
               (strcmp(a->mclass, "Stream/Input/Audio") == 0 && strcmp(b->mclass, "Audio/Source") == 0);
    }
    return true;
}

/* Does the sound of node `from` flow into node `to`, directly or through loopbacks and filters?
 * Applications are not crossed: what one plays is not what it records. */
static bool sound_reaches(OcAudioCap *cap, uint32_t from, uint32_t to) {
    uint32_t todo[MAX_GRAPH_NODES];
    size_t n = 0;
    todo[n++] = from;
    for (size_t at = 0; at < n; at++) {
        uint32_t x = todo[at];
        if (at > 0 && x == to) return true;
#define VISIT(node) do { \
            uint32_t v_ = (node); \
            bool seen_ = false; \
            for (size_t q = 0; q < n && !seen_; q++) seen_ = todo[q] == v_; \
            if (!seen_ && n < MAX_GRAPH_NODES) todo[n++] = v_; \
        } while (0)
        for (size_t i = 0; i < cap->n_links; i++) {
            if (cap->links[i].out_node == x) VISIT(cap->links[i].in_node);
        }
        GraphNode *gn = graph_node(cap, x);
        if (!gn || !gn->group[0]) continue;
        for (size_t i = 0; i < MAX_GRAPH_NODES; i++) {
            if (cap->nodes[i].proxy && group_carries(gn, &cap->nodes[i])) VISIT(cap->nodes[i].id);
        }
#undef VISIT
    }
    return false;
}

/* Is this output a voice app, or a loopback that carries only voice apps? */
static bool carries_voice(OcAudioCap *cap, const OutNodeInfo *o) {
    if (o->is_self) return false;
    if (o->is_voice) return true;
    bool voice = false;
    for (size_t i = 0; i < cap->n_outputs; i++) {
        const OutNodeInfo *v = &cap->outputs[i];
        if (v == o || v->is_self || !sound_reaches(cap, v->id, o->id)) continue;
        if (!v->is_voice) return false;
        voice = true;
    }
    return voice;
}

static void sync_sub_pool(
    OcAudioCap *cap, AudioLaneStream *pool, int lane, const char *label,
    const uint32_t *want_ids, const char **want_targets, size_t n_want
) {
    /* Disconnect streams no longer in want_ids */
    for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
        if (!pool[s].active) continue;
        bool keep = false;
        for (size_t w = 0; w < n_want; w++) {
            if (pool[s].stream_id == want_ids[w]) { keep = true; break; }
        }
        if (!keep) disconnect_audio_stream(&pool[s]);
    }
    /* Connect newly wanted streams */
    for (size_t w = 0; w < n_want; w++) {
        bool exists = false;
        for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
            if (pool[s].active && pool[s].stream_id == want_ids[w]) { exists = true; break; }
        }
        if (exists) continue;
        for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
            if (!pool[s].active) {
                connect_audio_stream(cap, &pool[s], lane, want_ids[w], label, false, true, want_targets[w]);
                break;
            }
        }
    }
}

static void reconcile_separated_streams(OcAudioCap *cap) {
    if (!cap->want_voice_sep) return;

    uint32_t def_sink = resolve_default_sink_id(cap);
    bool have_def_links = false;
    if (def_sink != 0) {
        for (size_t i = 0; i < cap->n_outputs; i++) {
            if (node_links_to(cap, cap->outputs[i].id, def_sink)) {
                have_def_links = true;
                break;
            }
        }
    }

    uint32_t want_voice_ids[MAX_SUB_STREAMS];
    const char *want_voice_targets[MAX_SUB_STREAMS];
    size_t n_want_voice = 0;

    uint32_t want_game_ids[MAX_SUB_STREAMS];
    const char *want_game_targets[MAX_SUB_STREAMS];
    size_t n_want_game = 0;

    /* 1. Find voice streams directly feeding default sink (e.g. Discord or streamdeck_voip_out) */
    bool voice_on_default = false;
    for (size_t i = 0; i < cap->n_outputs; i++) {
        OutNodeInfo *o = &cap->outputs[i];
        if (!carries_voice(cap, o)) continue;
        if (!have_def_links || node_links_to(cap, o->id, def_sink)) {
            voice_on_default = true;
            if (n_want_voice < MAX_SUB_STREAMS) {
                want_voice_ids[n_want_voice] = o->id;
                want_voice_targets[n_want_voice] = o->serial[0] ? o->serial : o->name;
                n_want_voice++;
            }
        }
    }
    /* If no voice stream feeds default sink directly (e.g. dedicated headset Chat device), still capture voice apps */
    if (!voice_on_default) {
        for (size_t i = 0; i < cap->n_outputs; i++) {
            OutNodeInfo *o = &cap->outputs[i];
            if (o->is_self || !o->is_voice) continue;
            /* Already inside the Game track, mixed with other apps in a virtual sink: do not add it twice */
            if (!cap->custom_mode && def_sink != 0 && sound_reaches(cap, o->id, def_sink)) continue;
            if (n_want_voice < MAX_SUB_STREAMS) {
                want_voice_ids[n_want_voice] = o->id;
                want_voice_targets[n_want_voice] = o->serial[0] ? o->serial : o->name;
                n_want_voice++;
            }
        }
    }

    /* 2. Only in Auto mode when >=1 voice stream exists, also capture clean non-voice Game streams feeding default sink */
    if (!cap->custom_mode && n_want_voice > 0 && have_def_links) {
        for (size_t i = 0; i < cap->n_outputs; i++) {
            OutNodeInfo *o = &cap->outputs[i];
            if (o->is_self || carries_voice(cap, o)) continue;
            if (node_links_to(cap, o->id, def_sink)) {
                if (n_want_game < MAX_SUB_STREAMS) {
                    want_game_ids[n_want_game] = o->id;
                    want_game_targets[n_want_game] = o->serial[0] ? o->serial : o->name;
                    n_want_game++;
                }
            }
        }
    }

    int voice_lane = cap->custom_mode ? cap->custom_voice_lane : 1;
    if (voice_lane >= 0) {
        sync_sub_pool(cap, cap->voice_streams, voice_lane, "Quantize Voice", want_voice_ids, want_voice_targets, n_want_voice);
    }
    if (!cap->custom_mode) {
        sync_sub_pool(cap, cap->game_streams, 3, "Quantize Game", want_game_ids, want_game_targets, n_want_game);
    }

    int vc = 0, gc = 0;
    for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
        if (cap->voice_streams[s].active) vc++;
        if (cap->game_streams[s].active) gc++;
    }
    cap->active_voice_count = vc;
    cap->active_game_count = gc;
}

/* The nodes whose sound custom track `t` records now. */
static size_t track_sources(OcAudioCap *cap, int t, uint32_t *out) {
    size_t n = 0;
    if (t == cap->custom_voice_lane) {
        for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
            if (cap->voice_streams[s].active) out[n++] = cap->voice_streams[s].stream_id;
        }
        return n;
    }
    AudioLaneStream *ls = &cap->custom_streams[t];
    uint32_t self = ls->stream ? pw_stream_get_node_id(ls->stream) : SPA_ID_INVALID;
    if (self == SPA_ID_INVALID) return 0;
    for (size_t i = 0; i < cap->n_links; i++) {
        if (cap->links[i].in_node == self) {
            out[n++] = cap->links[i].out_node;
            break;
        }
    }
    return n;
}

/* Does this stream of custom track `t` belong in the Full Mix? No if another track already carries the
 * same sound: adding it again, a few samples or a loopback later, makes a comb filter ("metallic"). */
int oc_audio_in_mix(OcAudioCap *cap, int t, uint32_t stream_id) {
    if (!cap || !cap->custom_mode || t < 0 || t >= cap->custom_n) return 1;
    int in = 1;
    pw_thread_loop_lock(cap->loop);
    uint32_t src[MAX_SUB_STREAMS];
    uint32_t from = stream_id;
    if (t != cap->custom_voice_lane) from = track_sources(cap, t, src) ? src[0] : 0;
    for (int u = 0; from != 0 && in && u < cap->custom_n; u++) {
        size_t n = track_sources(cap, u, src);
        for (size_t i = 0; i < n && in; i++) {
            if (u == t) {
                /* two voice streams in a row: only the last one */
                if (src[i] != from && sound_reaches(cap, from, src[i]) && !sound_reaches(cap, src[i], from)) in = 0;
            } else if (src[i] == from) {
                if (u < t) in = 0;
            } else if (sound_reaches(cap, from, src[i])) {
                if (u < t || !sound_reaches(cap, src[i], from)) in = 0;
            }
        }
    }
    pw_thread_loop_unlock(cap->loop);
    return in;
}

static void on_node_info(void *data, const struct pw_node_info *info) {
    GraphNode *gn = (GraphNode *)data;
    const char *g = info->props ? spa_dict_lookup(info->props, PW_KEY_NODE_LINK_GROUP) : NULL;
    if (g && strcmp(g, gn->group) != 0) {
        snprintf(gn->group, sizeof(gn->group), "%s", g);
        reconcile_separated_streams(gn->owner);
    }
}

static const struct pw_node_events node_events = {
    PW_VERSION_NODE_EVENTS,
    .info = on_node_info,
};

static void watch_node(OcAudioCap *cap, uint32_t id, const char *type, const char *mclass) {
    for (size_t i = 0; i < MAX_GRAPH_NODES; i++) {
        GraphNode *gn = &cap->nodes[i];
        if (gn->proxy) continue;
        memset(gn, 0, sizeof(*gn));
        gn->owner = cap;
        gn->id = id;
        snprintf(gn->mclass, sizeof(gn->mclass), "%s", mclass);
        gn->proxy = pw_registry_bind(cap->reg, id, type, PW_VERSION_NODE, 0);
        if (gn->proxy) pw_node_add_listener((struct pw_node *)gn->proxy, &gn->listener, &node_events, gn);
        return;
    }
}

static void unwatch_node(GraphNode *gn) {
    if (!gn->proxy) return;
    spa_hook_remove(&gn->listener);
    pw_proxy_destroy(gn->proxy);
    gn->proxy = NULL;
}

static int on_meta_property(void *data, uint32_t subject, const char *key, const char *type, const char *value) {
    (void)subject; (void)type;
    OcAudioCap *cap = (OcAudioCap *)data;
    if (key && (strcmp(key, "default.audio.sink") == 0 || strcmp(key, "default.configured.audio.sink") == 0)) {
        char parsed[256];
        if (value && parse_json_name(value, parsed, sizeof(parsed))) {
            snprintf(cap->default_sink_name, sizeof(cap->default_sink_name), "%s", parsed);
            reconcile_separated_streams(cap);
        }
    }
    return 0;
}

static const struct pw_metadata_events meta_events = {
    PW_VERSION_METADATA_EVENTS,
    .property = on_meta_property,
};

static void on_cap_global(void *data, uint32_t id, uint32_t permissions,
                          const char *type, uint32_t version, const struct spa_dict *props) {
    (void)permissions; (void)version;
    OcAudioCap *cap = (OcAudioCap *)data;
    if (!cap->watch_graph || !props) return;

    if (strcmp(type, PW_TYPE_INTERFACE_Metadata) == 0) {
        const char *mname = spa_dict_lookup(props, "metadata.name");
        if (mname && strcmp(mname, "default") == 0 && !cap->meta) {
            cap->meta = pw_registry_bind(cap->reg, id, type, PW_VERSION_METADATA, 0);
            if (cap->meta) {
                cap->meta_id = id;
                pw_metadata_add_listener(cap->meta, &cap->meta_listener, &meta_events, cap);
            }
        }
        return;
    }

    if (strcmp(type, PW_TYPE_INTERFACE_Node) == 0) {
        const char *mclass = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
        const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
        if (!mclass) return;
        if (strstr(mclass, "Audio")) watch_node(cap, id, type, mclass);

        if (strcmp(mclass, "Audio/Sink") == 0 && name && cap->n_sinks < MAX_TRACKED_NODES) {
            SinkInfo *si = &cap->sinks[cap->n_sinks++];
            si->id = id;
            snprintf(si->name, sizeof(si->name), "%s", name);
            reconcile_separated_streams(cap);
        } else if (strcmp(mclass, "Stream/Output/Audio") == 0 && cap->n_outputs < MAX_TRACKED_NODES) {
            OutNodeInfo *oi = &cap->outputs[cap->n_outputs++];
            memset(oi, 0, sizeof(*oi));
            oi->id = id;
            const char *ser = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
            if (ser) snprintf(oi->serial, sizeof(oi->serial), "%s", ser);
            if (name) snprintf(oi->name, sizeof(oi->name), "%s", name);
            oi->is_self = is_self_props(props);
            oi->is_voice = !oi->is_self && is_voice_props(props);
            reconcile_separated_streams(cap);
        }
        return;
    }

    if (strcmp(type, PW_TYPE_INTERFACE_Link) == 0) {
        const char *out_s = spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_NODE);
        const char *in_s = spa_dict_lookup(props, PW_KEY_LINK_INPUT_NODE);
        if (out_s && in_s && cap->n_links < MAX_TRACKED_LINKS) {
            LinkInfo *li = &cap->links[cap->n_links++];
            li->id = id;
            li->out_node = (uint32_t)strtoul(out_s, NULL, 10);
            li->in_node = (uint32_t)strtoul(in_s, NULL, 10);
            reconcile_separated_streams(cap);
        }
    }
}

static void on_cap_global_remove(void *data, uint32_t id) {
    OcAudioCap *cap = (OcAudioCap *)data;
    bool changed = false;

    if (cap->meta && cap->meta_id == id) {
        spa_hook_remove(&cap->meta_listener);
        pw_proxy_destroy((struct pw_proxy *)cap->meta);
        cap->meta = NULL;
        cap->meta_id = 0;
    }
    GraphNode *gn = graph_node(cap, id);
    if (gn) unwatch_node(gn);
    for (size_t i = 0; i < cap->n_sinks; i++) {
        if (cap->sinks[i].id == id) {
            cap->sinks[i] = cap->sinks[--cap->n_sinks];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < cap->n_outputs; i++) {
        if (cap->outputs[i].id == id) {
            cap->outputs[i] = cap->outputs[--cap->n_outputs];
            changed = true;
            break;
        }
    }
    for (size_t i = 0; i < cap->n_links; i++) {
        if (cap->links[i].id == id) {
            cap->links[i] = cap->links[--cap->n_links];
            changed = true;
            break;
        }
    }
    if (changed) {
        reconcile_separated_streams(cap);
    }
}

static const struct pw_registry_events cap_reg_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_cap_global,
    .global_remove = on_cap_global_remove,
};

OcAudioCap *oc_audio_open(
    int want_desktop, const char *desktop_dev,
    int want_mic, const char *mic_dev,
    OcAudioPktCb cb, void *userdata
) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }

    OcAudioCap *cap = calloc(1, sizeof(OcAudioCap));
    if (!cap) return NULL;
    pthread_mutex_init(&cap->lock, NULL);
    cap->want_desktop = want_desktop != 0;
    cap->want_mic = want_mic != 0;
    cap->want_voice_sep = want_desktop && (!desktop_dev || !desktop_dev[0]);
    cap->watch_graph = cap->want_voice_sep;
    cap->custom_voice_lane = -1;
    if (desktop_dev) snprintf(cap->desktop_dev, sizeof(cap->desktop_dev), "%s", desktop_dev);
    if (mic_dev) snprintf(cap->mic_dev, sizeof(cap->mic_dev), "%s", mic_dev);
    cap->cb = cb;
    cap->userdata = userdata;

    cap->loop = pw_thread_loop_new("quantize-pw-audio", NULL);
    if (!cap->loop) { free(cap); return NULL; }
    pw_thread_loop_lock(cap->loop);
    if (pw_thread_loop_start(cap->loop) < 0) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    cap->ctx = pw_context_new(pw_thread_loop_get_loop(cap->loop), NULL, 0);
    cap->core = pw_context_connect(cap->ctx, NULL, 0);
    if (!cap->core) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_context_destroy(cap->ctx);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    if (cap->want_desktop) {
        connect_audio_stream(cap, &cap->desktop, 0, 0, "Quantize Desktop", true, false,
            cap->desktop_dev[0] ? cap->desktop_dev : NULL);
    }
    if (cap->want_mic) {
        connect_audio_stream(cap, &cap->mic, 2, 0, "Quantize Mic", false, false,
            cap->mic_dev[0] ? cap->mic_dev : NULL);
    }
    if (cap->want_voice_sep) {
        cap->reg = pw_core_get_registry(cap->core, PW_VERSION_REGISTRY, 0);
        pw_registry_add_listener(cap->reg, &cap->reg_listener, &cap_reg_events, cap);
    }

    pw_thread_loop_unlock(cap->loop);
    return cap;
}

int oc_audio_has_voice(OcAudioCap *cap) {
    if (!cap) return 0;
    return cap->active_voice_count > 0 ? 1 : 0;
}

int oc_audio_has_game_sep(OcAudioCap *cap) {
    if (!cap) return 0;
    return cap->active_game_count > 0 ? 1 : 0;
}

/* Open 1..=6 user-assigned PipeWire tracks. Each spec is:
 *   ""             -> default system sink monitor
 *   "auto:voice"   -> automatic PipeWire voice-chat stream capture
 *   "sink:<name>"  -> specific Audio/Sink monitor
 *   "mic:"         -> default Audio/Source microphone
 *   "mic:<name>"   -> specific Audio/Source or Audio/Source/Virtual microphone
 */
OcAudioCap *oc_audio_open_custom(
    int n_tracks, const char **specs,
    OcAudioPktCb cb, void *userdata
) {
    static int pw_inited = 0;
    if (!pw_inited) { pw_init(NULL, NULL); pw_inited = 1; }
    if (n_tracks <= 0 || !specs) return NULL;
    if (n_tracks > MAX_CUSTOM_TRACKS) n_tracks = MAX_CUSTOM_TRACKS;

    OcAudioCap *cap = calloc(1, sizeof(OcAudioCap));
    if (!cap) return NULL;
    pthread_mutex_init(&cap->lock, NULL);
    cap->custom_mode = true;
    cap->custom_n = n_tracks;
    cap->custom_voice_lane = -1;
    cap->cb = cb;
    cap->userdata = userdata;

    cap->loop = pw_thread_loop_new("quantize-pw-audio", NULL);
    if (!cap->loop) { free(cap); return NULL; }
    pw_thread_loop_lock(cap->loop);
    if (pw_thread_loop_start(cap->loop) < 0) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    cap->ctx = pw_context_new(pw_thread_loop_get_loop(cap->loop), NULL, 0);
    cap->core = pw_context_connect(cap->ctx, NULL, 0);
    if (!cap->core) {
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_context_destroy(cap->ctx);
        pw_thread_loop_destroy(cap->loop);
        free(cap);
        return NULL;
    }

    for (int t = 0; t < n_tracks; t++) {
        const char *spec = specs[t] ? specs[t] : "";
        char label[64];
        snprintf(label, sizeof(label), "Quantize Track %d", t + 1);
        if (strcmp(spec, "auto:voice") == 0) {
            cap->want_voice_sep = true;
            cap->custom_voice_lane = t;
        } else if (strncmp(spec, "mic:", 4) == 0) {
            const char *dev = spec + 4;
            connect_audio_stream(cap, &cap->custom_streams[t], t, 0, label, false, dev[0] != '\0', dev[0] ? dev : NULL);
        } else if (strncmp(spec, "sink:", 5) == 0) {
            const char *dev = spec + 5;
            connect_audio_stream(cap, &cap->custom_streams[t], t, 0, label, true, dev[0] != '\0', dev[0] ? dev : NULL);
        } else {
            connect_audio_stream(cap, &cap->custom_streams[t], t, 0, label, true, spec[0] != '\0', spec[0] ? spec : NULL);
        }
    }

    cap->watch_graph = cap->want_voice_sep || n_tracks >= 2;
    if (cap->watch_graph) {
        cap->reg = pw_core_get_registry(cap->core, PW_VERSION_REGISTRY, 0);
        pw_registry_add_listener(cap->reg, &cap->reg_listener, &cap_reg_events, cap);
    }

    pw_thread_loop_unlock(cap->loop);
    return cap;
}

void oc_audio_close(OcAudioCap *cap) {
    if (!cap) return;
    if (cap->loop) {
        pw_thread_loop_lock(cap->loop);
        if (cap->meta) {
            spa_hook_remove(&cap->meta_listener);
            pw_proxy_destroy((struct pw_proxy *)cap->meta);
            cap->meta = NULL;
        }
        for (size_t i = 0; i < MAX_GRAPH_NODES; i++) unwatch_node(&cap->nodes[i]);
        if (cap->reg) {
            spa_hook_remove(&cap->reg_listener);
            pw_proxy_destroy((struct pw_proxy *)cap->reg);
        }
        for (size_t s = 0; s < MAX_SUB_STREAMS; s++) {
            disconnect_audio_stream(&cap->voice_streams[s]);
            disconnect_audio_stream(&cap->game_streams[s]);
        }
        for (int t = 0; t < MAX_CUSTOM_TRACKS; t++) {
            disconnect_audio_stream(&cap->custom_streams[t]);
        }
        disconnect_audio_stream(&cap->desktop);
        disconnect_audio_stream(&cap->mic);
        if (cap->core) pw_core_disconnect(cap->core);
        if (cap->ctx) pw_context_destroy(cap->ctx);
        pw_thread_loop_unlock(cap->loop);
        pw_thread_loop_stop(cap->loop);
        pw_thread_loop_destroy(cap->loop);
    }
    pthread_mutex_destroy(&cap->lock);
    free(cap);
}
