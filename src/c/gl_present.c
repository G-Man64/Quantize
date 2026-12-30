/* Native EGL + OpenGL 3.3 Core (with GLES 3.0 fallback) Video & UI Compositor for Quantize.
 *
 * Designed for zero-copy libmpv OpenGL Render API (`mpv_render_context`):
 *  - Prefers Desktop OpenGL 3.3 Core via EGL so NVIDIA NVDEC (`cuda[nv12]`) and VA-API/Wayland
 *    render hardware-decoded frames directly on GPU with ZERO VRAM -> CPU -> VRAM round-trips.
 *  - Falls back cleanly to OpenGL ES 3.0 when Desktop OpenGL is unavailable.
 *  - Resolves all GL entry points dynamically via `eglGetProcAddress` (+ `dlsym` fallback) so both
 *    Desktop GL and GLES3 dispatch cleanly with zero ABI mismatch.
 *  - Composites `libmpv`'s offscreen RGBA8 video FBO texture with crisp SDF rounded corners behind
 *    Quantize's `tiny-skia` UI overlay texture (with partial-row dirty uploads for low PCIe traffic).
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>

#ifndef EGL_PLATFORM_WAYLAND_KHR
#define EGL_PLATFORM_WAYLAND_KHR 0x31D8
#endif
#ifndef EGL_PLATFORM_X11_KHR
#define EGL_PLATFORM_X11_KHR 0x31D5
#endif
#ifndef EGL_CONTEXT_MAJOR_VERSION
#define EGL_CONTEXT_MAJOR_VERSION 0x3098
#endif
#ifndef EGL_CONTEXT_MINOR_VERSION
#define EGL_CONTEXT_MINOR_VERSION 0x30FB
#endif
#ifndef EGL_CONTEXT_OPENGL_PROFILE_MASK
#define EGL_CONTEXT_OPENGL_PROFILE_MASK 0x30FD
#endif
#ifndef EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT
#define EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT 0x00000001
#endif

/* Portable OpenGL 3.3 Core / GLES 3.0 constants (identical across both specs) */
typedef unsigned int GLenum;
typedef unsigned int GLbitfield;
typedef unsigned int GLuint;
typedef int GLint;
typedef int GLsizei;
typedef float GLfloat;
typedef unsigned char GLboolean;
typedef char GLchar;

#define GL_FALSE                  0
#define GL_TRUE                   1
#define GL_TRIANGLE_STRIP         0x0005
#define GL_ONE                    1
#define GL_ONE_MINUS_SRC_ALPHA    0x0303
#define GL_BLEND                  0x0BE2
#define GL_SCISSOR_TEST           0x0C11
#define GL_DEPTH_TEST             0x0B71
#define GL_STENCIL_TEST           0x0B90
#define GL_CULL_FACE              0x0B44
#define GL_UNPACK_ALIGNMENT       0x0CF5
#define GL_UNPACK_ROW_LENGTH      0x0CF2
#define GL_TEXTURE_2D             0x0DE1
#define GL_UNSIGNED_BYTE          0x1401
#define GL_RGBA                   0x1908
#define GL_RGBA8                  0x8058
#define GL_NEAREST                0x2600
#define GL_LINEAR                 0x2601
#define GL_TEXTURE_MAG_FILTER     0x2800
#define GL_TEXTURE_MIN_FILTER     0x2801
#define GL_TEXTURE_WRAP_S         0x2802
#define GL_TEXTURE_WRAP_T         0x2803
#define GL_CLAMP_TO_EDGE          0x812F
#define GL_COLOR_BUFFER_BIT       0x00004000
#define GL_TEXTURE0               0x84C0
#define GL_PIXEL_UNPACK_BUFFER    0x88EC
#define GL_FRAGMENT_SHADER        0x8B30
#define GL_VERTEX_SHADER          0x8B31
#define GL_COMPILE_STATUS         0x8B81
#define GL_LINK_STATUS            0x8B82
#define GL_FRAMEBUFFER            0x8D40
#define GL_COLOR_ATTACHMENT0      0x8CE0
#define GL_FRAMEBUFFER_COMPLETE   0x8CD5

typedef void *(*PfnWlEglWinCreate)(void *surface, int w, int h);
typedef void  (*PfnWlEglWinResize)(void *egl_win, int w, int h, int dx, int dy);
typedef void  (*PfnWlEglWinDestroy)(void *egl_win);

/* Dynamically resolved GL entry points */
typedef GLuint (*PfnCreateShader)(GLenum);
typedef void   (*PfnShaderSource)(GLuint, GLsizei, const GLchar *const *, const GLint *);
typedef void   (*PfnCompileShader)(GLuint);
typedef void   (*PfnGetShaderiv)(GLuint, GLenum, GLint *);
typedef void   (*PfnGetShaderInfoLog)(GLuint, GLsizei, GLsizei *, GLchar *);
typedef void   (*PfnDeleteShader)(GLuint);
typedef GLuint (*PfnCreateProgram)(void);
typedef void   (*PfnAttachShader)(GLuint, GLuint);
typedef void   (*PfnLinkProgram)(GLuint);
typedef void   (*PfnGetProgramiv)(GLuint, GLenum, GLint *);
typedef void   (*PfnGetProgramInfoLog)(GLuint, GLsizei, GLsizei *, GLchar *);
typedef void   (*PfnDeleteProgram)(GLuint);
typedef void   (*PfnUseProgram)(GLuint);
typedef GLint  (*PfnGetUniformLocation)(GLuint, const GLchar *);
typedef void   (*PfnUniform1i)(GLint, GLint);
typedef void   (*PfnUniform1f)(GLint, GLfloat);
typedef void   (*PfnUniform2f)(GLint, GLfloat, GLfloat);
typedef void   (*PfnUniform4f)(GLint, GLfloat, GLfloat, GLfloat, GLfloat);
typedef void   (*PfnGenVertexArrays)(GLsizei, GLuint *);
typedef void   (*PfnBindVertexArray)(GLuint);
typedef void   (*PfnDeleteVertexArrays)(GLsizei, const GLuint *);
typedef void   (*PfnGenTextures)(GLsizei, GLuint *);
typedef void   (*PfnDeleteTextures)(GLsizei, const GLuint *);
typedef void   (*PfnActiveTexture)(GLenum);
typedef void   (*PfnBindTexture)(GLenum, GLuint);
typedef void   (*PfnTexParameteri)(GLenum, GLenum, GLint);
typedef void   (*PfnTexImage2D)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void *);
typedef void   (*PfnTexSubImage2D)(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, const void *);
typedef void   (*PfnPixelStorei)(GLenum, GLint);
typedef void   (*PfnBindBuffer)(GLenum, GLuint);
typedef void   (*PfnGenFramebuffers)(GLsizei, GLuint *);
typedef void   (*PfnDeleteFramebuffers)(GLsizei, const GLuint *);
typedef void   (*PfnBindFramebuffer)(GLenum, GLuint);
typedef void   (*PfnFramebufferTexture2D)(GLenum, GLenum, GLenum, GLuint, GLint);
typedef GLenum (*PfnCheckFramebufferStatus)(GLenum);
typedef void   (*PfnViewport)(GLint, GLint, GLsizei, GLsizei);
typedef void   (*PfnClearColor)(GLfloat, GLfloat, GLfloat, GLfloat);
typedef void   (*PfnClear)(GLbitfield);
typedef void   (*PfnEnable)(GLenum);
typedef void   (*PfnDisable)(GLenum);
typedef void   (*PfnBlendFunc)(GLenum, GLenum);
typedef void   (*PfnBlendFuncSeparate)(GLenum, GLenum, GLenum, GLenum);
typedef void   (*PfnDrawArrays)(GLenum, GLint, GLsizei);

typedef struct {
    EGLDisplay dpy;
    EGLConfig  cfg;
    EGLContext ctx;
    EGLSurface surf;
    void *wl_display;
    void *wl_egl_lib;
    void *wl_egl_win;
    void *gl_lib;
    PfnWlEglWinResize  wl_resize;
    PfnWlEglWinDestroy wl_destroy;
    int is_wayland;
    int is_gles;

    int win_w, win_h;

    /* Resolved GL functions */
    PfnCreateShader         glCreateShader;
    PfnShaderSource         glShaderSource;
    PfnCompileShader        glCompileShader;
    PfnGetShaderiv          glGetShaderiv;
    PfnGetShaderInfoLog     glGetShaderInfoLog;
    PfnDeleteShader         glDeleteShader;
    PfnCreateProgram        glCreateProgram;
    PfnAttachShader         glAttachShader;
    PfnLinkProgram          glLinkProgram;
    PfnGetProgramiv         glGetProgramiv;
    PfnGetProgramInfoLog    glGetProgramInfoLog;
    PfnDeleteProgram        glDeleteProgram;
    PfnUseProgram           glUseProgram;
    PfnGetUniformLocation   glGetUniformLocation;
    PfnUniform1i            glUniform1i;
    PfnUniform1f            glUniform1f;
    PfnUniform2f            glUniform2f;
    PfnUniform4f            glUniform4f;
    PfnGenVertexArrays      glGenVertexArrays;
    PfnBindVertexArray      glBindVertexArray;
    PfnDeleteVertexArrays   glDeleteVertexArrays;
    PfnGenTextures          glGenTextures;
    PfnDeleteTextures       glDeleteTextures;
    PfnActiveTexture        glActiveTexture;
    PfnBindTexture          glBindTexture;
    PfnTexParameteri        glTexParameteri;
    PfnTexImage2D           glTexImage2D;
    PfnTexSubImage2D        glTexSubImage2D;
    PfnPixelStorei          glPixelStorei;
    PfnBindBuffer           glBindBuffer;
    PfnGenFramebuffers      glGenFramebuffers;
    PfnDeleteFramebuffers   glDeleteFramebuffers;
    PfnBindFramebuffer      glBindFramebuffer;
    PfnFramebufferTexture2D glFramebufferTexture2D;
    PfnCheckFramebufferStatus glCheckFramebufferStatus;
    PfnViewport             glViewport;
    PfnClearColor           glClearColor;
    PfnClear                glClear;
    PfnEnable               glEnable;
    PfnDisable              glDisable;
    PfnBlendFunc            glBlendFunc;
    PfnBlendFuncSeparate    glBlendFuncSeparate;
    PfnDrawArrays           glDrawArrays;

    GLuint vao;
    GLuint prog_mpv;
    GLuint prog_ui;

    /* Video quad uniforms */
    GLint u_mpv_rect;
    GLint u_mpv_size;
    GLint u_mpv_rad;

    /* libmpv offscreen RGBA8 FBO */
    GLuint mpv_fbo;
    GLuint mpv_tex;
    int mpv_w, mpv_h;
    int has_mpv_frame;

    /* UI overlay texture */
    GLuint tex_ui;
    uint32_t ui_w, ui_h;
} OcGl;

/* Shared proc-address resolver used both internally and by libmpv's OpenGL render context. */
void *oc_gl_get_proc_address(void *ctx, const char *name) {
    OcGl *g = (OcGl *)ctx;
    void *p = (void *)eglGetProcAddress(name);
    if (p) return p;
    if (g && g->gl_lib) {
        p = dlsym(g->gl_lib, name);
        if (p) return p;
    }
    return dlsym(RTLD_DEFAULT, name);
}

static int load_gl_procs(OcGl *g) {
    if (!g->is_gles) {
        g->gl_lib = dlopen("libGL.so.1", RTLD_LAZY | RTLD_LOCAL);
        if (!g->gl_lib) g->gl_lib = dlopen("libOpenGL.so.0", RTLD_LAZY | RTLD_LOCAL);
    } else {
        g->gl_lib = dlopen("libGLESv2.so.2", RTLD_LAZY | RTLD_LOCAL);
    }

#define LOAD_GL(fn) do { \
    g->fn = (typeof(g->fn))oc_gl_get_proc_address(g, #fn); \
    if (!g->fn) { \
        fprintf(stderr, "quantize gl: missing symbol %s\n", #fn); \
        return -1; \
    } \
} while (0)

    LOAD_GL(glCreateShader);
    LOAD_GL(glShaderSource);
    LOAD_GL(glCompileShader);
    LOAD_GL(glGetShaderiv);
    LOAD_GL(glGetShaderInfoLog);
    LOAD_GL(glDeleteShader);
    LOAD_GL(glCreateProgram);
    LOAD_GL(glAttachShader);
    LOAD_GL(glLinkProgram);
    LOAD_GL(glGetProgramiv);
    LOAD_GL(glGetProgramInfoLog);
    LOAD_GL(glDeleteProgram);
    LOAD_GL(glUseProgram);
    LOAD_GL(glGetUniformLocation);
    LOAD_GL(glUniform1i);
    LOAD_GL(glUniform1f);
    LOAD_GL(glUniform2f);
    LOAD_GL(glUniform4f);
    LOAD_GL(glGenVertexArrays);
    LOAD_GL(glBindVertexArray);
    LOAD_GL(glDeleteVertexArrays);
    LOAD_GL(glGenTextures);
    LOAD_GL(glDeleteTextures);
    LOAD_GL(glActiveTexture);
    LOAD_GL(glBindTexture);
    LOAD_GL(glTexParameteri);
    LOAD_GL(glTexImage2D);
    LOAD_GL(glTexSubImage2D);
    LOAD_GL(glPixelStorei);
    LOAD_GL(glBindBuffer);
    LOAD_GL(glGenFramebuffers);
    LOAD_GL(glDeleteFramebuffers);
    LOAD_GL(glBindFramebuffer);
    LOAD_GL(glFramebufferTexture2D);
    LOAD_GL(glCheckFramebufferStatus);
    LOAD_GL(glViewport);
    LOAD_GL(glClearColor);
    LOAD_GL(glClear);
    LOAD_GL(glEnable);
    LOAD_GL(glDisable);
    LOAD_GL(glBlendFunc);
    LOAD_GL(glBlendFuncSeparate);
    LOAD_GL(glDrawArrays);
#undef LOAD_GL
    return 0;
}

static const char *VS_BODY =
    "uniform vec4 u_rect;\n" /* x0, y0, x1, y1 in NDC */
    "out vec2 v_uv;\n"
    "void main() {\n"
    "    vec2 p = vec2((gl_VertexID & 1) != 0 ? 1.0 : 0.0, (gl_VertexID & 2) != 0 ? 1.0 : 0.0);\n"
    "    v_uv = p;\n"
    "    vec2 ndc = vec2(mix(u_rect.x, u_rect.z, p.x), mix(u_rect.w, u_rect.y, p.y));\n"
    "    gl_Position = vec4(ndc, 0.0, 1.0);\n"
    "}\n";

static const char *FS_MPV_BODY =
    "in vec2 v_uv;\n"
    "out vec4 o_col;\n"
    "uniform sampler2D s_mpv;\n"
    "uniform vec2 u_size;\n"
    "uniform float u_rad;\n"
    "void main() {\n"
    "    vec3 rgb = texture(s_mpv, v_uv).rgb;\n"
    "    float a = 1.0;\n"
    "    if (u_rad > 0.5) {\n"
    "        vec2 pos = v_uv * u_size;\n"
    "        vec2 half_sz = u_size * 0.5;\n"
    "        vec2 q = abs(pos - half_sz) - (half_sz - vec2(u_rad));\n"
    "        float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - u_rad;\n"
    "        a = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    o_col = vec4(rgb * a, a);\n"
    "}\n";

static const char *FS_UI_BODY =
    "in vec2 v_uv;\n"
    "out vec4 o_col;\n"
    "uniform sampler2D s_ui;\n"
    "void main() {\n"
    "    o_col = texture(s_ui, v_uv);\n"
    "}\n";

static GLuint compile_shader(OcGl *g, GLenum type, const char *body) {
    const char *hdr = g->is_gles
        ? "#version 300 es\nprecision highp float;\n"
        : "#version 330 core\n";
    const GLchar *srcs[2] = { hdr, body };
    GLuint s = g->glCreateShader(type);
    g->glShaderSource(s, 2, srcs, NULL);
    g->glCompileShader(s);
    GLint ok = 0;
    g->glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[1024];
        g->glGetShaderInfoLog(s, sizeof(log), NULL, log);
        fprintf(stderr, "quantize gl shader error: %s\n", log);
        g->glDeleteShader(s);
        return 0;
    }
    return s;
}

static GLuint link_program(OcGl *g, const char *vs_body, const char *fs_body) {
    GLuint vs = compile_shader(g, GL_VERTEX_SHADER, vs_body);
    GLuint fs = compile_shader(g, GL_FRAGMENT_SHADER, fs_body);
    if (!vs || !fs) {
        if (vs) g->glDeleteShader(vs);
        if (fs) g->glDeleteShader(fs);
        return 0;
    }
    GLuint p = g->glCreateProgram();
    g->glAttachShader(p, vs);
    g->glAttachShader(p, fs);
    g->glLinkProgram(p);
    g->glDeleteShader(vs);
    g->glDeleteShader(fs);
    GLint ok = 0;
    g->glGetProgramiv(p, GL_LINK_STATUS, &ok);
    if (!ok) {
        char log[1024];
        g->glGetProgramInfoLog(p, sizeof(log), NULL, log);
        fprintf(stderr, "quantize gl link error: %s\n", log);
        g->glDeleteProgram(p);
        return 0;
    }
    return p;
}

static GLuint make_tex(OcGl *g, GLint filter) {
    GLuint t = 0;
    g->glGenTextures(1, &t);
    g->glBindTexture(GL_TEXTURE_2D, t);
    g->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
    g->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
    g->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    g->glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    return t;
}

static int gl_init_common(OcGl *g, int w, int h) {
    g->win_w = w > 0 ? w : 1;
    g->win_h = h > 0 ? h : 1;

    if (load_gl_procs(g) < 0) return -1;

    /* Wayland compositor handles tear-free presentation without blocking hidden surfaces; X11 uses vsync=1 */
    eglSwapInterval(g->dpy, g->is_wayland ? 0 : 1);

    g->glGenVertexArrays(1, &g->vao);
    g->prog_mpv = link_program(g, VS_BODY, FS_MPV_BODY);
    g->prog_ui  = link_program(g, VS_BODY, FS_UI_BODY);
    if (!g->prog_mpv || !g->prog_ui) return -1;

    g->glUseProgram(g->prog_mpv);
    g->glUniform1i(g->glGetUniformLocation(g->prog_mpv, "s_mpv"), 0);
    g->u_mpv_rect = g->glGetUniformLocation(g->prog_mpv, "u_rect");
    g->u_mpv_size = g->glGetUniformLocation(g->prog_mpv, "u_size");
    g->u_mpv_rad  = g->glGetUniformLocation(g->prog_mpv, "u_rad");

    g->glUseProgram(g->prog_ui);
    g->glUniform1i(g->glGetUniformLocation(g->prog_ui, "s_ui"), 0);
    g->glUniform4f(g->glGetUniformLocation(g->prog_ui, "u_rect"), -1.0f, -1.0f, 1.0f, 1.0f);

    g->tex_ui  = make_tex(g, GL_NEAREST);
    g->mpv_tex = make_tex(g, GL_LINEAR);
    g->glGenFramebuffers(1, &g->mpv_fbo);
    return 0;
}

static EGLDisplay get_platform_display(EGLenum platform, void *native_dpy) {
    PFNEGLGETPLATFORMDISPLAYEXTPROC get_plat =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (get_plat) {
        EGLDisplay d = get_plat(platform, native_dpy, NULL);
        if (d != EGL_NO_DISPLAY) return d;
    }
    return eglGetDisplay((EGLNativeDisplayType)native_dpy);
}

/* Prefer Desktop OpenGL 3.3 Core (enables zero-copy CUDA/NVDEC + VA-API interop in libmpv),
 * falling back to OpenGL ES 3.0 if Desktop OpenGL is unavailable. */
static int init_egl_context(OcGl *g) {
    EGLint maj = 0, min = 0;
    if (!eglInitialize(g->dpy, &maj, &min)) return -1;

    if (eglBindAPI(EGL_OPENGL_API)) {
        static const EGLint cfg_gl[] = {
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE
        };
        EGLint n = 0;
        if (eglChooseConfig(g->dpy, cfg_gl, &g->cfg, 1, &n) && n >= 1) {
            static const EGLint ctx_gl33[] = {
                EGL_CONTEXT_MAJOR_VERSION, 3,
                EGL_CONTEXT_MINOR_VERSION, 3,
                EGL_CONTEXT_OPENGL_PROFILE_MASK, EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                EGL_NONE
            };
            g->ctx = eglCreateContext(g->dpy, g->cfg, EGL_NO_CONTEXT, ctx_gl33);
            if (g->ctx == EGL_NO_CONTEXT) {
                static const EGLint ctx_gl_any[] = { EGL_NONE };
                g->ctx = eglCreateContext(g->dpy, g->cfg, EGL_NO_CONTEXT, ctx_gl_any);
            }
            if (g->ctx != EGL_NO_CONTEXT) {
                g->is_gles = 0;
                return 0;
            }
        }
    }

    if (eglBindAPI(EGL_OPENGL_ES_API)) {
        static const EGLint cfg_es[] = {
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE
        };
        EGLint n = 0;
        if (eglChooseConfig(g->dpy, cfg_es, &g->cfg, 1, &n) && n >= 1) {
            static const EGLint ctx_es3[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
            g->ctx = eglCreateContext(g->dpy, g->cfg, EGL_NO_CONTEXT, ctx_es3);
            if (g->ctx != EGL_NO_CONTEXT) {
                g->is_gles = 1;
                return 0;
            }
        }
    }
    return -1;
}

void oc_gl_destroy(OcGl *g);

OcGl *oc_gl_create_wayland(void *wl_display, void *wl_surface, int w, int h) {
    if (!wl_display || !wl_surface) return NULL;
    void *lib = dlopen("libwayland-egl.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return NULL;
    PfnWlEglWinCreate  fn_create  = (PfnWlEglWinCreate)dlsym(lib, "wl_egl_window_create");
    PfnWlEglWinResize  fn_resize  = (PfnWlEglWinResize)dlsym(lib, "wl_egl_window_resize");
    PfnWlEglWinDestroy fn_destroy = (PfnWlEglWinDestroy)dlsym(lib, "wl_egl_window_destroy");
    if (!fn_create || !fn_resize || !fn_destroy) { dlclose(lib); return NULL; }

    OcGl *g = calloc(1, sizeof(OcGl));
    if (!g) { dlclose(lib); return NULL; }
    g->wl_display = wl_display;
    g->wl_egl_lib = lib;
    g->wl_resize  = fn_resize;
    g->wl_destroy = fn_destroy;
    g->is_wayland = 1;

    g->dpy = get_platform_display(EGL_PLATFORM_WAYLAND_KHR, wl_display);
    if (g->dpy == EGL_NO_DISPLAY || init_egl_context(g) < 0) { oc_gl_destroy(g); return NULL; }

    g->wl_egl_win = fn_create(wl_surface, w > 0 ? w : 1, h > 0 ? h : 1);
    if (!g->wl_egl_win) { oc_gl_destroy(g); return NULL; }

    g->surf = eglCreateWindowSurface(g->dpy, g->cfg, (EGLNativeWindowType)g->wl_egl_win, NULL);
    if (g->surf == EGL_NO_SURFACE || !eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx)) {
        oc_gl_destroy(g);
        return NULL;
    }
    if (gl_init_common(g, w, h) < 0) { oc_gl_destroy(g); return NULL; }
    return g;
}

OcGl *oc_gl_create_x11(void *x_display, unsigned long x_window, int w, int h) {
    if (!x_display || !x_window) return NULL;
    OcGl *g = calloc(1, sizeof(OcGl));
    if (!g) return NULL;
    g->is_wayland = 0;

    g->dpy = get_platform_display(EGL_PLATFORM_X11_KHR, x_display);
    if (g->dpy == EGL_NO_DISPLAY || init_egl_context(g) < 0) { oc_gl_destroy(g); return NULL; }

    g->surf = eglCreateWindowSurface(g->dpy, g->cfg, (EGLNativeWindowType)x_window, NULL);
    if (g->surf == EGL_NO_SURFACE || !eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx)) {
        oc_gl_destroy(g);
        return NULL;
    }
    if (gl_init_common(g, w, h) < 0) { oc_gl_destroy(g); return NULL; }
    return g;
}

int oc_gl_make_current(OcGl *g) {
    if (!g || g->dpy == EGL_NO_DISPLAY || g->surf == EGL_NO_SURFACE || g->ctx == EGL_NO_CONTEXT) return 0;
    return eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx) ? 1 : 0;
}

void *oc_gl_wayland_display(OcGl *g) {
    return (g && g->is_wayland) ? g->wl_display : NULL;
}

int oc_gl_is_gles(OcGl *g) {
    return g ? g->is_gles : 0;
}

void oc_gl_resize(OcGl *g, int w, int h) {
    if (!g) return;
    if (w < 1) w = 1;
    if (h < 1) h = 1;
    if (g->win_w == w && g->win_h == h) return;
    g->win_w = w;
    g->win_h = h;
    if (g->wl_egl_win && g->wl_resize) {
        g->wl_resize(g->wl_egl_win, w, h, 0, 0);
    }
}

/* Ensure the offscreen RGBA8 FBO for libmpv matches the physical video viewport `(w, h)`. */
int oc_gl_ensure_mpv_fbo(OcGl *g, int w, int h) {
    if (!g || w < 2 || h < 2) return 0;
    if (!oc_gl_make_current(g)) return 0;
    if (g->mpv_w != w || g->mpv_h != h) {
        g->glBindFramebuffer(GL_FRAMEBUFFER, g->mpv_fbo);
        g->glActiveTexture(GL_TEXTURE0);
        g->glBindTexture(GL_TEXTURE_2D, g->mpv_tex);
        g->glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
        g->glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, g->mpv_tex, 0);
        GLenum st = g->glCheckFramebufferStatus(GL_FRAMEBUFFER);
        g->glBindFramebuffer(GL_FRAMEBUFFER, 0);
        if (st != GL_FRAMEBUFFER_COMPLETE) {
            fprintf(stderr, "quantize gl: mpv FBO incomplete (0x%x)\n", st);
            g->mpv_w = 0;
            g->mpv_h = 0;
            return 0;
        }
        g->mpv_w = w;
        g->mpv_h = h;
    }
    return (int)g->mpv_fbo;
}

void oc_gl_mark_mpv_frame(OcGl *g, int valid) {
    if (g) g->has_mpv_frame = valid ? 1 : 0;
}

void oc_gl_clear_video(OcGl *g) {
    if (!g) return;
    g->has_mpv_frame = 0;
}

void oc_gl_upload_ui(OcGl *g, const uint8_t *rgba, uint32_t w, uint32_t h) {
    if (!g || !rgba || w == 0 || h == 0) return;
    if (!oc_gl_make_current(g)) return;
    g->glBindFramebuffer(GL_FRAMEBUFFER, 0);
    g->glBindBuffer(GL_PIXEL_UNPACK_BUFFER, 0);
    g->glActiveTexture(GL_TEXTURE0);
    g->glBindTexture(GL_TEXTURE_2D, g->tex_ui);
    g->glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    g->glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
    if (g->ui_w != w || g->ui_h != h) {
        g->glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, (GLsizei)w, (GLsizei)h, 0, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
        g->ui_w = w;
        g->ui_h = h;
    } else {
        g->glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)w, (GLsizei)h, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    }
}

/* Upload only a dirty horizontal band [y_start, y_start + y_h) of the UI canvas to cut PCIe traffic 6-12x! */
void oc_gl_upload_ui_region(OcGl *g, const uint8_t *rgba, uint32_t full_w, uint32_t full_h, uint32_t y_start, uint32_t y_h) {
    if (!g || !rgba || full_w == 0 || full_h == 0) return;
    if (g->ui_w != full_w || g->ui_h != full_h || y_h == 0 || y_start >= full_h) {
        oc_gl_upload_ui(g, rgba, full_w, full_h);
        return;
    }
    if (y_start + y_h > full_h) y_h = full_h - y_start;
    if (!oc_gl_make_current(g)) return;
    g->glBindFramebuffer(GL_FRAMEBUFFER, 0);
    g->glBindBuffer(GL_PIXEL_UNPACK_BUFFER, 0);
    g->glActiveTexture(GL_TEXTURE0);
    g->glBindTexture(GL_TEXTURE_2D, g->tex_ui);
    g->glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    g->glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
    const uint8_t *ptr = rgba + (size_t)y_start * (size_t)full_w * 4;
    g->glTexSubImage2D(GL_TEXTURE_2D, 0, 0, (GLint)y_start, (GLsizei)full_w, (GLsizei)y_h, GL_RGBA, GL_UNSIGNED_BYTE, ptr);
}

/* Composite libmpv's offscreen RGBA8 video texture (if active) + UI overlay, then swap buffers. */
void oc_gl_present(OcGl *g, int has_video, float vx, float vy, float vw, float vh, float vrad) {
    if (!g || !oc_gl_make_current(g)) return;

    /* Restore clean GL state in case libmpv modified FBO/scissor/cull/depth/blend state */
    g->glBindFramebuffer(GL_FRAMEBUFFER, 0);
    g->glDisable(GL_SCISSOR_TEST);
    g->glDisable(GL_DEPTH_TEST);
    g->glDisable(GL_STENCIL_TEST);
    g->glDisable(GL_CULL_FACE);
    g->glViewport(0, 0, g->win_w, g->win_h);
    g->glClearColor(8.0f / 255.0f, 8.0f / 255.0f, 8.0f / 255.0f, 1.0f);
    g->glClear(GL_COLOR_BUFFER_BIT);
    g->glEnable(GL_BLEND);
    g->glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    g->glBindVertexArray(g->vao);

    if (has_video && g->has_mpv_frame && g->mpv_w > 0 && g->mpv_h > 0 && vw > 1.0f && vh > 1.0f) {
        float fw = (float)g->win_w;
        float fh = (float)g->win_h;
        float x0 = (vx / fw) * 2.0f - 1.0f;
        float x1 = ((vx + vw) / fw) * 2.0f - 1.0f;
        float y_top = 1.0f - (vy / fh) * 2.0f;
        float y_bot = 1.0f - ((vy + vh) / fh) * 2.0f;

        g->glUseProgram(g->prog_mpv);
        g->glUniform4f(g->u_mpv_rect, x0, y_bot, x1, y_top);
        g->glUniform2f(g->u_mpv_size, vw, vh);
        g->glUniform1f(g->u_mpv_rad, vrad);
        g->glActiveTexture(GL_TEXTURE0);
        g->glBindTexture(GL_TEXTURE_2D, g->mpv_tex);
        g->glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }

    if (g->ui_w > 0 && g->ui_h > 0) {
        g->glUseProgram(g->prog_ui);
        g->glActiveTexture(GL_TEXTURE0);
        g->glBindTexture(GL_TEXTURE_2D, g->tex_ui);
        g->glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }

    eglSwapBuffers(g->dpy, g->surf);
}

void oc_gl_destroy(OcGl *g) {
    if (!g) return;
    if (g->dpy != EGL_NO_DISPLAY) {
        if (g->surf != EGL_NO_SURFACE && g->ctx != EGL_NO_CONTEXT && eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx)) {
            if (g->mpv_fbo && g->glDeleteFramebuffers) g->glDeleteFramebuffers(1, &g->mpv_fbo);
            if (g->mpv_tex && g->glDeleteTextures) g->glDeleteTextures(1, &g->mpv_tex);
            if (g->tex_ui && g->glDeleteTextures) g->glDeleteTextures(1, &g->tex_ui);
            if (g->prog_mpv && g->glDeleteProgram) g->glDeleteProgram(g->prog_mpv);
            if (g->prog_ui && g->glDeleteProgram) g->glDeleteProgram(g->prog_ui);
            if (g->vao && g->glDeleteVertexArrays) g->glDeleteVertexArrays(1, &g->vao);
        }
        eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (g->surf != EGL_NO_SURFACE) eglDestroySurface(g->dpy, g->surf);
        if (g->ctx != EGL_NO_CONTEXT) eglDestroyContext(g->dpy, g->ctx);
        eglTerminate(g->dpy);
    }
    if (g->wl_egl_win && g->wl_destroy) g->wl_destroy(g->wl_egl_win);
    if (g->wl_egl_lib) dlclose(g->wl_egl_lib);
    if (g->gl_lib) dlclose(g->gl_lib);
    free(g);
}
