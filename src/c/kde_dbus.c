#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <systemd/sd-bus.h>
#include <unistd.h>
#include "tray_logo.h"

/*
 * Native KDE Plasma 6 / FreeDesktop D-Bus integration via libsystemd sd-bus:
 *  1. org.kde.StatusNotifierItem + com.canonical.dbusmenu (tray icon, dynamic state pixmaps, tooltip, menu)
 *  2. org.freedesktop.portal.GlobalShortcuts (Wayland global hotkeys on KWin)
 *  3. org.freedesktop.Notifications (OS-native desktop notifications with desktop-entry & image-data)
 */

typedef void (*OcTrayCmdCb)(int cmd, void *userdata);
typedef void (*OcShortcutCb)(const char *shortcut_id, void *userdata);

typedef struct {
    sd_bus *bus;
    sd_bus_slot *sni_slot;
    sd_bus_slot *menu_slot;
    sd_bus_slot *gs_slot;
    pthread_t thread;
    pthread_mutex_t lock;
    volatile int quit;
    volatile int dirty;

    /* Tray state */
    int state;        /* 0=starting, 2=recording, 3=error, 4=paused, 5=waiting for a game */
    int filming;
    int flash;
    int autostart;
    char tooltip[256];
    char status_label[128];
    char save_label[128];
    char rec_label[128];
    uint32_t menu_rev;

    /* Icon ARGB32 (big-endian network byte order for StatusNotifierItem IconPixmap) */
    uint8_t icon_argb[32 * 32 * 4];

    /* GlobalShortcuts portal session */
    char gs_session[256];
    char gs_ids[8][32];
    char gs_descs[8][96];
    char gs_trigs[8][64];
    int gs_count;
    volatile int gs_rebind;

    OcTrayCmdCb on_cmd;
    OcShortcutCb on_shortcut;
    void *userdata;
} OcKdeDbus;

/* Composite the 32x32 Quantize Lucide clapperboard icon into ARGB32 with a status badge:
 * mode: 0=on (full color + green dot), 1=off (dimmed), 2=paused (dimmed + amber dot), 3=recording/saved (bright red dot)
 */
static void render_tray_icon(uint8_t *out, int mode) {
    memset(out, 0, 32 * 32 * 4);
    for (int y = 0; y < 32; y++) {
        for (int x = 0; x < 32; x++) {
            size_t idx = ((size_t)y * 32 + (size_t)x) * 4;
            uint8_t r = QUANTIZE_TRAY_RGBA[idx + 0];
            uint8_t g = QUANTIZE_TRAY_RGBA[idx + 1];
            uint8_t b = QUANTIZE_TRAY_RGBA[idx + 2];
            uint8_t a = QUANTIZE_TRAY_RGBA[idx + 3];

            if (mode == 1 || mode == 2) {
                /* Dimmed / desaturated for Off or Paused */
                uint8_t lum = (uint8_t)((r * 77 + g * 150 + b * 29) >> 8);
                r = (uint8_t)((lum * 3 + r) / 4);
                g = (uint8_t)((lum * 3 + g) / 4);
                b = (uint8_t)((lum * 3 + b) / 4);
                a = (uint8_t)((a * 175) / 255);
            }

            /* Bottom-right status indicator badge (center 24.5, 24.5) */
            float dx = (float)x - 24.5f;
            float dy = (float)y - 24.5f;
            float dist = __builtin_sqrtf(dx * dx + dy * dy);
            if (dist <= 6.2f) {
                if (dist <= 4.3f) {
                    a = 255;
                    if (mode == 3) { r = 255; g = 82; b = 74; }       /* Recording / Saved */
                    else if (mode == 0) { r = 64; g = 216; b = 122; } /* Replay active */
                    else if (mode == 2) { r = 245; g = 185; b = 66; } /* Paused */
                    else { r = 125; g = 125; b = 125; }               /* Off */
                } else {
                    /* Crisp dark halo around badge for contrast over the clapperboard */
                    float edge = dist > 5.2f ? (6.2f - dist) : 1.0f;
                    uint8_t ha = (uint8_t)(edge * 235.0f);
                    if (ha > a) a = ha;
                    r = (uint8_t)((r * (255 - ha) + 12 * ha) / 255);
                    g = (uint8_t)((g * (255 - ha) + 12 * ha) / 255);
                    b = (uint8_t)((b * (255 - ha) + 12 * ha) / 255);
                }
            }

            out[idx + 0] = a;
            out[idx + 1] = r;
            out[idx + 2] = g;
            out[idx + 3] = b;
        }
    }
}

/* ------------------------- StatusNotifierItem properties & methods ------------------------- */

static int prop_str(sd_bus *bus, const char *path, const char *iface, const char *prop,
                    sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    if (strcmp(prop, "Category") == 0) return sd_bus_message_append(reply, "s", "ApplicationStatus");
    if (strcmp(prop, "Id") == 0) return sd_bus_message_append(reply, "s", "quantize");
    if (strcmp(prop, "Title") == 0) return sd_bus_message_append(reply, "s", "Quantize");
    if (strcmp(prop, "Status") == 0) return sd_bus_message_append(reply, "s", "Active");
    if (strcmp(prop, "IconName") == 0) return sd_bus_message_append(reply, "s", "");
    if (strcmp(prop, "AttentionIconName") == 0) return sd_bus_message_append(reply, "s", "");
    if (strcmp(prop, "OverlayIconName") == 0) return sd_bus_message_append(reply, "s", "");
    (void)k;
    return sd_bus_message_append(reply, "s", "");
}

static int prop_window_id(sd_bus *bus, const char *path, const char *iface, const char *prop,
                          sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)prop; (void)userdata; (void)err;
    return sd_bus_message_append(reply, "u", (uint32_t)0);
}

static int prop_item_is_menu(sd_bus *bus, const char *path, const char *iface, const char *prop,
                             sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)prop; (void)userdata; (void)err;
    return sd_bus_message_append(reply, "b", 0);
}

static int prop_menu_path(sd_bus *bus, const char *path, const char *iface, const char *prop,
                          sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)prop; (void)userdata; (void)err;
    return sd_bus_message_append(reply, "o", "/MenuBar");
}

static int prop_icon_pixmap(sd_bus *bus, const char *path, const char *iface, const char *prop,
                            sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)prop; (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    pthread_mutex_lock(&k->lock);
    int r = sd_bus_message_open_container(reply, 'a', "(iiay)");
    if (r >= 0) {
        sd_bus_message_open_container(reply, 'r', "iiay");
        sd_bus_message_append(reply, "ii", (int32_t)32, (int32_t)32);
        sd_bus_message_append_array(reply, 'y', k->icon_argb, sizeof(k->icon_argb));
        sd_bus_message_close_container(reply);
        sd_bus_message_close_container(reply);
    }
    pthread_mutex_unlock(&k->lock);
    return r;
}

static int prop_tooltip(sd_bus *bus, const char *path, const char *iface, const char *prop,
                        sd_bus_message *reply, void *userdata, sd_bus_error *err) {
    (void)bus; (void)path; (void)iface; (void)prop; (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    pthread_mutex_lock(&k->lock);
    int r = sd_bus_message_open_container(reply, 'r', "sa(iiay)ss");
    if (r >= 0) {
        sd_bus_message_append(reply, "s", "");
        sd_bus_message_open_container(reply, 'a', "(iiay)");
        sd_bus_message_close_container(reply);
        sd_bus_message_append(reply, "ss", "Quantize", k->tooltip);
        sd_bus_message_close_container(reply);
    }
    pthread_mutex_unlock(&k->lock);
    return r;
}

static int method_activate(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    if (k->on_cmd) k->on_cmd(3 /* CMD_SETTINGS / open UI */, k->userdata);
    return sd_bus_reply_method_return(m, "");
}

static int method_secondary(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    if (k->on_cmd) k->on_cmd(1 /* CMD_SAVE */, k->userdata);
    return sd_bus_reply_method_return(m, "");
}

static int method_noop(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)userdata; (void)err;
    return sd_bus_reply_method_return(m, "");
}

static const sd_bus_vtable sni_vtable[] = {
    SD_BUS_VTABLE_START(0),
    SD_BUS_PROPERTY("Category", "s", prop_str, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("Id", "s", prop_str, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("Title", "s", prop_str, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("Status", "s", prop_str, 0, 0),
    SD_BUS_PROPERTY("WindowId", "u", prop_window_id, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("IconName", "s", prop_str, 0, 0),
    SD_BUS_PROPERTY("IconPixmap", "a(iiay)", prop_icon_pixmap, 0, 0),
    SD_BUS_PROPERTY("OverlayIconName", "s", prop_str, 0, 0),
    SD_BUS_PROPERTY("AttentionIconName", "s", prop_str, 0, 0),
    SD_BUS_PROPERTY("ToolTip", "(sa(iiay)ss)", prop_tooltip, 0, 0),
    SD_BUS_PROPERTY("ItemIsMenu", "b", prop_item_is_menu, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("Menu", "o", prop_menu_path, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_METHOD("Activate", "ii", "", method_activate, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("SecondaryActivate", "ii", "", method_secondary, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("ContextMenu", "ii", "", method_noop, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("Scroll", "is", "", method_noop, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_SIGNAL("NewIcon", "", 0),
    SD_BUS_SIGNAL("NewToolTip", "", 0),
    SD_BUS_SIGNAL("NewStatus", "s", 0),
    SD_BUS_VTABLE_END
};

/* ------------------------- com.canonical.dbusmenu ------------------------- */

static void append_menu_item(sd_bus_message *reply, int32_t id, const char *label, bool enabled, bool separator, int check_state) {
    sd_bus_message_open_container(reply, 'v', "(ia{sv}av)");
    sd_bus_message_open_container(reply, 'r', "ia{sv}av");
    sd_bus_message_append(reply, "i", id);
    sd_bus_message_open_container(reply, 'a', "{sv}");
    if (separator) {
        sd_bus_message_append(reply, "{sv}", "type", "s", "separator");
    } else {
        sd_bus_message_append(reply, "{sv}", "label", "s", label);
        sd_bus_message_append(reply, "{sv}", "enabled", "b", enabled ? 1 : 0);
        if (check_state >= 0) {
            sd_bus_message_append(reply, "{sv}", "toggle-type", "s", "checkmark");
            sd_bus_message_append(reply, "{sv}", "toggle-state", "i", check_state);
        }
    }
    sd_bus_message_close_container(reply);
    sd_bus_message_open_container(reply, 'a', "v");
    sd_bus_message_close_container(reply);
    sd_bus_message_close_container(reply);
    sd_bus_message_close_container(reply);
}

static int menu_get_layout(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    int32_t parent = 0, depth = 0;
    sd_bus_message_read(m, "ii", &parent, &depth);
    sd_bus_message_skip(m, "as");

    sd_bus_message *reply = NULL;
    int r = sd_bus_message_new_method_return(m, &reply);
    if (r < 0) return r;

    pthread_mutex_lock(&k->lock);
    sd_bus_message_append(reply, "u", k->menu_rev);
    sd_bus_message_open_container(reply, 'r', "ia{sv}av");
    sd_bus_message_append(reply, "i", (int32_t)0);
    sd_bus_message_open_container(reply, 'a', "{sv}");
    sd_bus_message_append(reply, "{sv}", "children-display", "s", "submenu");
    sd_bus_message_close_container(reply);
    sd_bus_message_open_container(reply, 'a', "v");

    if (parent == 0) {
        append_menu_item(reply, 100, k->status_label, false, false, -1);
        append_menu_item(reply, 101, "", false, true, -1);
        append_menu_item(reply, 1, k->save_label, k->state == 2, false, -1);
        append_menu_item(reply, 9, k->rec_label, true, false, -1);
        append_menu_item(reply, 7, k->state == 4 ? "Resume replay" : "Pause replay", true, false, -1);
        append_menu_item(reply, 102, "", false, true, -1);
        append_menu_item(reply, 3, "Open Quantize", true, false, -1);
        append_menu_item(reply, 2, "Clips folder", true, false, -1);
        append_menu_item(reply, 103, "", false, true, -1);
        append_menu_item(reply, 5, "Start on login", true, false, k->autostart ? 1 : 0);
        append_menu_item(reply, 6, "Quit", true, false, -1);
    }

    sd_bus_message_close_container(reply);
    sd_bus_message_close_container(reply);
    pthread_mutex_unlock(&k->lock);

    r = sd_bus_send(NULL, reply, NULL);
    sd_bus_message_unref(reply);
    return r;
}

static int menu_event(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    int32_t id = 0;
    const char *ev = NULL;
    if (sd_bus_message_read(m, "is", &id, &ev) >= 0 && ev && strcmp(ev, "clicked") == 0) {
        if (id > 0 && id < 50 && k->on_cmd) {
            k->on_cmd(id, k->userdata);
        }
    }
    return sd_bus_reply_method_return(m, "");
}

static int menu_about_to_show(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)userdata; (void)err;
    return sd_bus_reply_method_return(m, "b", 1);
}

static int menu_prop_ver(sd_bus *bus, const char *p, const char *i, const char *pr,
                         sd_bus_message *reply, void *ud, sd_bus_error *err) {
    (void)bus; (void)p; (void)i; (void)pr; (void)ud; (void)err;
    return sd_bus_message_append(reply, "u", (uint32_t)3);
}

static int menu_prop_status(sd_bus *bus, const char *p, const char *i, const char *pr,
                            sd_bus_message *reply, void *ud, sd_bus_error *err) {
    (void)bus; (void)p; (void)i; (void)pr; (void)ud; (void)err;
    return sd_bus_message_append(reply, "s", "normal");
}

static const sd_bus_vtable menu_vtable[] = {
    SD_BUS_VTABLE_START(0),
    SD_BUS_PROPERTY("Version", "u", menu_prop_ver, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_PROPERTY("Status", "s", menu_prop_status, 0, SD_BUS_VTABLE_PROPERTY_CONST),
    SD_BUS_METHOD("GetLayout", "iias", "u(ia{sv}av)", menu_get_layout, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("Event", "isvu", "", menu_event, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_METHOD("AboutToShow", "i", "b", menu_about_to_show, SD_BUS_VTABLE_UNPRIVILEGED),
    SD_BUS_SIGNAL("LayoutUpdated", "ui", 0),
    SD_BUS_VTABLE_END
};

/* ------------------------- GlobalShortcuts Portal ------------------------- */

static int on_gs_activated(sd_bus_message *m, void *userdata, sd_bus_error *err) {
    (void)err;
    OcKdeDbus *k = (OcKdeDbus *)userdata;
    const char *session = NULL, *shortcut_id = NULL;
    uint64_t ts = 0;
    if (sd_bus_message_read(m, "ost", &session, &shortcut_id, &ts) >= 0 && shortcut_id) {
        if (k->on_shortcut) k->on_shortcut(shortcut_id, k->userdata);
    }
    return 0;
}

typedef struct {
    int done;
    char session[256];
} GsResp;

static int on_gs_resp(sd_bus_message *m, void *ud, sd_bus_error *err) {
    (void)err;
    GsResp *r = (GsResp *)ud;
    uint32_t code = 1;
    sd_bus_message_read(m, "u", &code);
    if (sd_bus_message_enter_container(m, 'a', "{sv}") >= 0) {
        while (sd_bus_message_enter_container(m, 'e', "sv") > 0) {
            const char *key = NULL;
            sd_bus_message_read(m, "s", &key);
            if (key && strcmp(key, "session_handle") == 0) {
                const char *val = NULL;
                if (sd_bus_message_enter_container(m, 'v', "s") >= 0) {
                    if (sd_bus_message_read(m, "s", &val) > 0 && val) {
                        snprintf(r->session, sizeof(r->session), "%s", val);
                    }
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
    r->done = 1;
    return 0;
}

static void gs_bind_now(OcKdeDbus *k) {
    if (!k->bus || k->gs_count <= 0) return;
    if (!k->gs_session[0]) {
        const char *uniq = NULL;
        sd_bus_get_unique_name(k->bus, &uniq);
        char sender[128] = "oc";
        if (uniq) {
            if (uniq[0] == ':') uniq++;
            size_t j = 0;
            for (; uniq[j] && j + 1 < sizeof(sender); j++) sender[j] = (uniq[j] == '.') ? '_' : uniq[j];
            sender[j] = '\0';
        }
        char tok[64], st[64], req[256], rule[512];
        snprintf(tok, sizeof(tok), "oc_gs_%u", (unsigned)getpid());
        snprintf(st, sizeof(st), "oc_gss_%u", (unsigned)getpid());
        snprintf(req, sizeof(req), "/org/freedesktop/portal/desktop/request/%s/%s", sender, tok);
        snprintf(rule, sizeof(rule),
                 "type='signal',sender='org.freedesktop.portal.Desktop',"
                 "interface='org.freedesktop.portal.Request',member='Response',path='%s'", req);
        GsResp gr = {0};
        sd_bus_slot *sl = NULL;
        sd_bus_add_match(k->bus, &sl, rule, on_gs_resp, &gr);

        sd_bus_message *msg = NULL, *rep = NULL;
        if (sd_bus_message_new_method_call(k->bus, &msg,
                "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.GlobalShortcuts", "CreateSession") >= 0) {
            sd_bus_message_open_container(msg, 'a', "{sv}");
            sd_bus_message_append(msg, "{sv}", "handle_token", "s", tok);
            sd_bus_message_append(msg, "{sv}", "session_handle_token", "s", st);
            sd_bus_message_close_container(msg);
            if (sd_bus_call(k->bus, msg, 3000000, NULL, &rep) >= 0) {
                for (int i = 0; i < 30 && !gr.done; i++) {
                    sd_bus_process(k->bus, NULL);
                    if (!gr.done) sd_bus_wait(k->bus, 50000);
                }
                sd_bus_message_unref(rep);
            }
            sd_bus_message_unref(msg);
        }
        sd_bus_slot_unref(sl);
        if (!gr.session[0]) return;
        snprintf(k->gs_session, sizeof(k->gs_session), "%s", gr.session);
        sd_bus_add_match(k->bus, &k->gs_slot,
            "type='signal',sender='org.freedesktop.portal.Desktop',"
            "interface='org.freedesktop.portal.GlobalShortcuts',member='Activated'",
            on_gs_activated, k);
    }

    sd_bus_message *msg = NULL, *rep = NULL;
    if (sd_bus_message_new_method_call(k->bus, &msg,
            "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts", "BindShortcuts") >= 0) {
        sd_bus_message_append(msg, "o", k->gs_session);
        sd_bus_message_open_container(msg, 'a', "(sa{sv})");
        pthread_mutex_lock(&k->lock);
        for (int i = 0; i < k->gs_count; i++) {
            sd_bus_message_open_container(msg, 'r', "sa{sv}");
            sd_bus_message_append(msg, "s", k->gs_ids[i]);
            sd_bus_message_open_container(msg, 'a', "{sv}");
            sd_bus_message_append(msg, "{sv}", "description", "s", k->gs_descs[i]);
            if (k->gs_trigs[i][0]) {
                sd_bus_message_append(msg, "{sv}", "preferred_trigger", "s", k->gs_trigs[i]);
            }
            sd_bus_message_close_container(msg);
            sd_bus_message_close_container(msg);
        }
        pthread_mutex_unlock(&k->lock);
        sd_bus_message_close_container(msg);
        sd_bus_message_append(msg, "s", "");
        sd_bus_message_open_container(msg, 'a', "{sv}");
        sd_bus_message_close_container(msg);
        if (sd_bus_call(k->bus, msg, 3000000, NULL, &rep) >= 0) {
            sd_bus_message_unref(rep);
        }
        sd_bus_message_unref(msg);
    }
}

static void *kde_dbus_thread(void *arg) {
    OcKdeDbus *k = (OcKdeDbus *)arg;
    if (sd_bus_open_user(&k->bus) < 0) return NULL;

    char svc[128];
    snprintf(svc, sizeof(svc), "org.kde.StatusNotifierItem-%u-1", (unsigned)getpid());
    sd_bus_add_object_vtable(k->bus, &k->sni_slot, "/StatusNotifierItem", "org.kde.StatusNotifierItem", sni_vtable, k);
    sd_bus_add_object_vtable(k->bus, &k->menu_slot, "/MenuBar", "com.canonical.dbusmenu", menu_vtable, k);
    sd_bus_request_name(k->bus, svc, 0);

    sd_bus_call_method(k->bus,
        "org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher", "RegisterStatusNotifierItem",
        NULL, NULL, "s", svc);

    while (!k->quit) {
        if (k->gs_rebind) {
            k->gs_rebind = 0;
            gs_bind_now(k);
        }
        if (k->dirty) {
            k->dirty = 0;
            pthread_mutex_lock(&k->lock);
            k->menu_rev++;
            uint32_t rev = k->menu_rev;
            pthread_mutex_unlock(&k->lock);
            sd_bus_emit_signal(k->bus, "/StatusNotifierItem", "org.kde.StatusNotifierItem", "NewIcon", "");
            sd_bus_emit_signal(k->bus, "/StatusNotifierItem", "org.kde.StatusNotifierItem", "NewToolTip", "");
            sd_bus_emit_signal(k->bus, "/MenuBar", "com.canonical.dbusmenu", "LayoutUpdated", "ui", rev, (int32_t)0);
        }
        int r = sd_bus_process(k->bus, NULL);
        if (r > 0) continue;
        if (r < 0) break;
        sd_bus_wait(k->bus, 100000); /* 100 ms */
    }

    if (k->gs_session[0]) {
        sd_bus_call_method(k->bus, "org.freedesktop.portal.Desktop", k->gs_session,
            "org.freedesktop.portal.Session", "Close", NULL, NULL, "");
    }
    if (k->gs_slot) sd_bus_slot_unref(k->gs_slot);
    if (k->sni_slot) sd_bus_slot_unref(k->sni_slot);
    if (k->menu_slot) sd_bus_slot_unref(k->menu_slot);
    sd_bus_unref(k->bus);
    k->bus = NULL;
    return NULL;
}

OcKdeDbus *oc_kde_start(OcTrayCmdCb on_cmd, OcShortcutCb on_shortcut, void *userdata) {
    OcKdeDbus *k = calloc(1, sizeof(OcKdeDbus));
    if (!k) return NULL;
    pthread_mutex_init(&k->lock, NULL);
    k->on_cmd = on_cmd;
    k->on_shortcut = on_shortcut;
    k->userdata = userdata;
    k->menu_rev = 1;
    snprintf(k->tooltip, sizeof(k->tooltip), "Quantize — Starting");
    snprintf(k->status_label, sizeof(k->status_label), "Starting");
    snprintf(k->save_label, sizeof(k->save_label), "Save clip");
    snprintf(k->rec_label, sizeof(k->rec_label), "Start recording");
    render_tray_icon(k->icon_argb, 1);
    pthread_create(&k->thread, NULL, kde_dbus_thread, k);
    return k;
}

void oc_kde_update_tray(
    OcKdeDbus *k, int state, int filming, int flash, int autostart,
    const char *tooltip, const char *status_label, const char *save_label, const char *rec_label
) {
    if (!k) return;
    pthread_mutex_lock(&k->lock);
    k->state = state;
    k->filming = filming;
    k->flash = flash;
    k->autostart = autostart;
    if (tooltip) snprintf(k->tooltip, sizeof(k->tooltip), "%s", tooltip);
    if (status_label) snprintf(k->status_label, sizeof(k->status_label), "%s", status_label);
    if (save_label) snprintf(k->save_label, sizeof(k->save_label), "%s", save_label);
    if (rec_label) snprintf(k->rec_label, sizeof(k->rec_label), "%s", rec_label);
    int mode = flash || filming ? 3 : (state == 4 ? 2 : (state == 2 ? 0 : 1));
    render_tray_icon(k->icon_argb, mode);
    k->dirty = 1;
    pthread_mutex_unlock(&k->lock);
}

void oc_kde_set_shortcuts(OcKdeDbus *k, int count, const char **ids, const char **descs, const char **trigs) {
    if (!k) return;
    pthread_mutex_lock(&k->lock);
    k->gs_count = count > 8 ? 8 : count;
    for (int i = 0; i < k->gs_count; i++) {
        snprintf(k->gs_ids[i], sizeof(k->gs_ids[i]), "%s", ids[i] ? ids[i] : "");
        snprintf(k->gs_descs[i], sizeof(k->gs_descs[i]), "%s", descs[i] ? descs[i] : "");
        snprintf(k->gs_trigs[i], sizeof(k->gs_trigs[i]), "%s", trigs[i] ? trigs[i] : "");
    }
    k->gs_rebind = 1;
    pthread_mutex_unlock(&k->lock);
}

void oc_kde_stop(OcKdeDbus *k) {
    if (!k) return;
    k->quit = 1;
    pthread_join(k->thread, NULL);
    pthread_mutex_destroy(&k->lock);
    free(k);
}

/* OS-native notification via org.freedesktop.Notifications (supports optional RGBA thumbnail or app icon). */
int oc_kde_notify_ex(
    const char *summary,
    const char *body,
    int urgent,
    const uint8_t *rgba,
    int img_w,
    int img_h
) {
    sd_bus *bus = NULL;
    if (sd_bus_open_user(&bus) < 0) return -1;
    sd_bus_message *msg = NULL, *rep = NULL;
    int r = sd_bus_message_new_method_call(bus, &msg,
        "org.freedesktop.Notifications", "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications", "Notify");
    if (r >= 0) {
        sd_bus_message_append(msg, "susss", "Quantize", (uint32_t)0, "quantize",
            summary ? summary : "Quantize", body ? body : "");
        sd_bus_message_open_container(msg, 'a', "s");
        sd_bus_message_close_container(msg);
        sd_bus_message_open_container(msg, 'a', "{sv}");
        sd_bus_message_append(msg, "{sv}", "desktop-entry", "s", "quantize");
        sd_bus_message_append(msg, "{sv}", "category", "s", urgent ? "device.error" : "transfer.complete");
        sd_bus_message_append(msg, "{sv}", "urgency", "y", (uint8_t)(urgent ? 2 : 1));
        sd_bus_message_append(msg, "{sv}", "transient", "b", 1);

        const uint8_t *px = (rgba && img_w > 0 && img_h > 0) ? rgba : QUANTIZE_TRAY_RGBA;
        int pw = (rgba && img_w > 0 && img_h > 0) ? img_w : 32;
        int ph = (rgba && img_w > 0 && img_h > 0) ? img_h : 32;
        int stride = pw * 4;
        size_t len = (size_t)stride * (size_t)ph;

        sd_bus_message_open_container(msg, 'e', "sv");
        sd_bus_message_append(msg, "s", "image-data");
        sd_bus_message_open_container(msg, 'v', "(iiibiiay)");
        sd_bus_message_open_container(msg, 'r', "iiibiiay");
        sd_bus_message_append(msg, "iiibii",
            (int32_t)pw, (int32_t)ph, (int32_t)stride,
            1 /* has_alpha */, (int32_t)8 /* bits_per_sample */, (int32_t)4 /* channels */);
        sd_bus_message_append_array(msg, 'y', px, len);
        sd_bus_message_close_container(msg);
        sd_bus_message_close_container(msg);
        sd_bus_message_close_container(msg);

        sd_bus_message_close_container(msg);
        sd_bus_message_append(msg, "i", (int32_t)4000);
        r = sd_bus_call(bus, msg, 2000000, NULL, &rep);
        if (rep) sd_bus_message_unref(rep);
        sd_bus_message_unref(msg);
    }
    sd_bus_unref(bus);
    return r >= 0 ? 0 : -1;
}

int oc_kde_notify(const char *summary, const char *body, int urgent) {
    return oc_kde_notify_ex(summary, body, urgent, NULL, 0, 0);
}

/* Notify KDE Plasma / KIconLoader that hicolor icons changed so launchers & panels refresh live. */
void oc_kde_notify_icon_changed(void) {
    sd_bus *bus = NULL;
    if (sd_bus_open_user(&bus) < 0) return;
    for (int grp = 0; grp <= 5; grp++) {
        sd_bus_emit_signal(bus, "/KIconLoader", "org.kde.KIconLoader", "iconChanged", "i", (int32_t)grp);
    }
    sd_bus_flush(bus);
    sd_bus_unref(bus);
}
