/*
 * Thin PipeWire + Opus C shim for gliff-audio.
 *
 * Isolates libpipewire's inline SPA pod macros and variadic Opus ctl calls so
 * the workspace builds without clang or bindgen.
 */

#define _POSIX_C_SOURCE 200809L

#include <pthread.h>
#include <stdalign.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <opus.h>
#include <pipewire/extensions/metadata.h>
#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/props.h>
#include <spa/pod/builder.h>

#define GLIFF_AUDIO_RATE 48000
#define GLIFF_AUDIO_CHANNELS 2
#define GLIFF_AUDIO_FRAME_SAMPLES 480
/* Allow at most 4 default-sink re-asserts within any 2-second burst window so
 * a conflicting session manager cannot cause a ping-pong loop, while normal
 * device hotplug rescans over a long session keep working. */
#define GLIFF_REASSERT_BURST_MAX 4
#define GLIFF_REASSERT_WINDOW_NS (2LL * 1000000000LL)

enum gliff_capture_mode {
    GLIFF_CAPTURE_NONE = 0,
    GLIFF_CAPTURE_VIRTUAL_SINK = 1,
    GLIFF_CAPTURE_PASSIVE_MONITOR = 2,
};

struct gliff_probe_result {
    int ok;
    uint32_t cookie;
    int has_default_metadata;
};

typedef void (*gliff_capture_cb)(void *userdata, const float *samples, size_t n_frames);
typedef void (*gliff_playback_cb)(void *userdata, float *samples, size_t n_frames);

static pthread_once_t g_pw_once = PTHREAD_ONCE_INIT;
static atomic_uint g_node_seq = 0;

static void init_pipewire_once(void) {
    pw_init(NULL, NULL);
}

static void ensure_pw_init(void) {
    pthread_once(&g_pw_once, init_pipewire_once);
}

static int64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec;
}

/*
 * When spawned over ssh, XDG_RUNTIME_DIR and PIPEWIRE_RUNTIME_DIR may be unset.
 * Fall back to /run/user/<euid>/pipewire-0 via PW_KEY_REMOTE_NAME without
 * mutating the process environment.
 */
static struct pw_properties *connect_properties(void) {
    const char *pw_dir = getenv("PIPEWIRE_RUNTIME_DIR");
    const char *xdg_dir = getenv("XDG_RUNTIME_DIR");
    if ((pw_dir && pw_dir[0] != '\0') || (xdg_dir && xdg_dir[0] != '\0')) {
        return NULL;
    }
    char path[128];
    snprintf(path, sizeof(path), "/run/user/%u/pipewire-0", (unsigned)geteuid());
    return pw_properties_new(PW_KEY_REMOTE_NAME, path, NULL);
}

static const struct spa_pod *build_f32_stereo_format(uint8_t *buf, size_t buf_size) {
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, (uint32_t)buf_size);
    struct spa_audio_info_raw info;
    memset(&info, 0, sizeof(info));
    info.format = SPA_AUDIO_FORMAT_F32;
    info.rate = GLIFF_AUDIO_RATE;
    info.channels = GLIFF_AUDIO_CHANNELS;
    info.position[0] = SPA_AUDIO_CHANNEL_FL;
    info.position[1] = SPA_AUDIO_CHANNEL_FR;
    return spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &info);
}

/* -------------------------------------------------------------------------
 * Probe
 * ------------------------------------------------------------------------- */

struct probe_state {
    struct pw_main_loop *loop;
    int done;
    int sync_seq;
    uint32_t cookie;
    int has_cookie;
    int has_default_metadata;
};

static void probe_core_info(void *data, const struct pw_core_info *info) {
    struct probe_state *st = data;
    if (info) {
        st->cookie = info->cookie;
        st->has_cookie = 1;
    }
}

static void probe_core_done(void *data, uint32_t id, int seq) {
    struct probe_state *st = data;
    if (id == PW_ID_CORE && seq == st->sync_seq) {
        st->done = 1;
        pw_main_loop_quit(st->loop);
    }
}

static void probe_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)id;
    (void)seq;
    (void)res;
    (void)message;
    struct probe_state *st = data;
    pw_main_loop_quit(st->loop);
}

static const struct pw_core_events probe_core_events = {
    PW_VERSION_CORE_EVENTS,
    .info = probe_core_info,
    .done = probe_core_done,
    .error = probe_core_error,
};

static void probe_registry_global(
    void *data,
    uint32_t id,
    uint32_t permissions,
    const char *type,
    uint32_t version,
    const struct spa_dict *props
) {
    (void)id;
    (void)permissions;
    (void)version;
    struct probe_state *st = data;
    if (type && strcmp(type, PW_TYPE_INTERFACE_Metadata) == 0 && props) {
        const char *name = spa_dict_lookup(props, PW_KEY_METADATA_NAME);
        if (name && strcmp(name, "default") == 0) {
            st->has_default_metadata = 1;
        }
    }
}

static const struct pw_registry_events probe_registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = probe_registry_global,
};

static void probe_timeout(void *data, uint64_t expirations) {
    (void)expirations;
    struct probe_state *st = data;
    pw_main_loop_quit(st->loop);
}

struct gliff_probe_result gliff_pw_probe(void) {
    struct gliff_probe_result out;
    memset(&out, 0, sizeof(out));
    ensure_pw_init();

    struct pw_main_loop *loop = pw_main_loop_new(NULL);
    if (!loop) {
        return out;
    }
    struct pw_context *ctx = pw_context_new(pw_main_loop_get_loop(loop), NULL, 0);
    if (!ctx) {
        pw_main_loop_destroy(loop);
        return out;
    }
    struct pw_core *core = pw_context_connect(ctx, connect_properties(), 0);
    if (!core) {
        pw_context_destroy(ctx);
        pw_main_loop_destroy(loop);
        return out;
    }

    struct probe_state st;
    memset(&st, 0, sizeof(st));
    st.loop = loop;

    struct spa_hook core_listener;
    memset(&core_listener, 0, sizeof(core_listener));
    pw_core_add_listener(core, &core_listener, &probe_core_events, &st);

    struct pw_registry *reg = pw_core_get_registry(core, PW_VERSION_REGISTRY, 0);
    struct spa_hook reg_listener;
    memset(&reg_listener, 0, sizeof(reg_listener));
    if (reg) {
        pw_registry_add_listener(reg, &reg_listener, &probe_registry_events, &st);
    }

    struct spa_source *timer = pw_loop_add_timer(pw_main_loop_get_loop(loop), probe_timeout, &st);
    if (timer) {
        struct timespec timeout = { .tv_sec = 2, .tv_nsec = 0 };
        pw_loop_update_timer(pw_main_loop_get_loop(loop), timer, &timeout, NULL, false);
    }

    st.sync_seq = pw_core_sync(core, PW_ID_CORE, 0);
    pw_main_loop_run(loop);

    if (timer) {
        pw_loop_destroy_source(pw_main_loop_get_loop(loop), timer);
    }
    if (reg) {
        spa_hook_remove(&reg_listener);
        pw_proxy_destroy((struct pw_proxy *)reg);
    }
    spa_hook_remove(&core_listener);
    pw_core_disconnect(core);
    pw_context_destroy(ctx);
    pw_main_loop_destroy(loop);

    if (st.done && st.has_cookie) {
        out.ok = 1;
        out.cookie = st.cookie;
        out.has_default_metadata = st.has_default_metadata;
    }
    return out;
}

/* -------------------------------------------------------------------------
 * Server Capture (Virtual Audio/Sink + default.audio.sink, passive fallback)
 * ------------------------------------------------------------------------- */

struct gliff_pw_capture {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct spa_hook core_listener;
    struct pw_registry *registry;
    struct spa_hook registry_listener;
    struct pw_metadata *metadata;
    struct spa_hook metadata_listener;
    struct pw_stream *stream;
    struct spa_hook stream_listener;

    gliff_capture_cb cb;
    void *userdata;

    atomic_bool streaming;
    int mode;
    int sync_seq;
    int synced;
    int core_error;
    int stream_ready;
    int stream_error;

    char node_name[64];
    char node_json[96];
    char configured_sink[256];
    int asserting_default;
    int claimed_default;
    int user_overrode;
    int burst_reasserts;
    int64_t burst_start_ns;
};

static bool json_has_node_name(const char *json, const char *name) {
    if (!json || !name || name[0] == '\0') {
        return false;
    }
    char needle[80];
    snprintf(needle, sizeof(needle), "\"%s\"", name);
    return strstr(json, needle) != NULL;
}

static void cap_core_done(void *data, uint32_t id, int seq) {
    struct gliff_pw_capture *c = data;
    if (id == PW_ID_CORE && seq == c->sync_seq) {
        c->synced = 1;
        pw_thread_loop_signal(c->loop, false);
    }
}

static void cap_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq;
    (void)res;
    (void)message;
    struct gliff_pw_capture *c = data;
    if (id == PW_ID_CORE) {
        c->core_error = 1;
        pw_thread_loop_signal(c->loop, false);
    }
}

static const struct pw_core_events cap_core_events = {
    PW_VERSION_CORE_EVENTS,
    .done = cap_core_done,
    .error = cap_core_error,
};

static int cap_metadata_property(
    void *data,
    uint32_t subject,
    const char *key,
    const char *type,
    const char *value
) {
    (void)type;
    struct gliff_pw_capture *c = data;
    if (subject != 0 || !key) {
        return 0;
    }
    if (strcmp(key, "default.configured.audio.sink") == 0) {
        const char *val = value ? value : "";
        if (c->asserting_default && strcmp(c->configured_sink, val) != 0) {
            /* User explicitly changed configured sink on the host; respect it. */
            c->user_overrode = 1;
        }
        snprintf(c->configured_sink, sizeof(c->configured_sink), "%s", val);
        return 0;
    }
    if (strcmp(key, "default.audio.sink") == 0 && c->asserting_default) {
        if (json_has_node_name(value, c->node_name)) {
            c->claimed_default = 1;
            pw_thread_loop_signal(c->loop, false);
        } else if (!c->user_overrode && c->metadata) {
            int64_t now = monotonic_ns();
            if (c->burst_start_ns == 0 || now - c->burst_start_ns >= GLIFF_REASSERT_WINDOW_NS) {
                c->burst_start_ns = now;
                c->burst_reasserts = 0;
            }
            if (c->burst_reasserts < GLIFF_REASSERT_BURST_MAX) {
                c->burst_reasserts++;
                pw_metadata_set_property(
                    c->metadata,
                    0,
                    "default.audio.sink",
                    "Spa:String:JSON",
                    c->node_json
                );
            }
        }
    }
    return 0;
}

static const struct pw_metadata_events cap_metadata_events = {
    PW_VERSION_METADATA_EVENTS,
    .property = cap_metadata_property,
};

static void cap_registry_global(
    void *data,
    uint32_t id,
    uint32_t permissions,
    const char *type,
    uint32_t version,
    const struct spa_dict *props
) {
    (void)permissions;
    struct gliff_pw_capture *c = data;
    if (c->metadata || !type || strcmp(type, PW_TYPE_INTERFACE_Metadata) != 0 || !props) {
        return;
    }
    const char *name = spa_dict_lookup(props, PW_KEY_METADATA_NAME);
    if (!name || strcmp(name, "default") != 0) {
        return;
    }
    uint32_t bind_ver = version < PW_VERSION_METADATA ? version : PW_VERSION_METADATA;
    c->metadata = pw_registry_bind(c->registry, id, type, bind_ver, 0);
    if (c->metadata) {
        pw_metadata_add_listener(c->metadata, &c->metadata_listener, &cap_metadata_events, c);
    }
}

static const struct pw_registry_events cap_registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = cap_registry_global,
};

static void cap_stream_state_changed(
    void *data,
    enum pw_stream_state old_state,
    enum pw_stream_state state,
    const char *error
) {
    (void)error;
    struct gliff_pw_capture *c = data;
    if (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING) {
        c->stream_ready = 1;
        pw_thread_loop_signal(c->loop, false);
    } else if (state == PW_STREAM_STATE_ERROR) {
        c->stream_error = 1;
        pw_thread_loop_signal(c->loop, false);
    }
    if (old_state == PW_STREAM_STATE_STREAMING && state != PW_STREAM_STATE_STREAMING) {
        if (atomic_load_explicit(&c->streaming, memory_order_acquire) && c->cb) {
            c->cb(c->userdata, NULL, 0);
        }
    }
}

static void cap_stream_process(void *data) {
    struct gliff_pw_capture *c = data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(c->stream);
    if (!b) {
        return;
    }
    struct spa_buffer *buf = b->buffer;
    if (atomic_load_explicit(&c->streaming, memory_order_acquire) &&
        buf->n_datas > 0 &&
        buf->datas[0].data != NULL &&
        buf->datas[0].chunk != NULL)
    {
        struct spa_chunk *chunk = buf->datas[0].chunk;
        uint32_t maxsize = buf->datas[0].maxsize;
        uint32_t stride = GLIFF_AUDIO_CHANNELS * (uint32_t)sizeof(float);
        bool valid = (chunk->flags & SPA_CHUNK_FLAG_CORRUPTED) == 0 &&
            chunk->offset <= maxsize &&
            chunk->size <= maxsize - chunk->offset;
        if (valid && c->cb) {
            uint32_t n_frames = chunk->size / stride;
            const uint8_t *base = (const uint8_t *)buf->datas[0].data + chunk->offset;
            if (n_frames > 0 && ((uintptr_t)base % alignof(float)) == 0) {
                c->cb(c->userdata, (const float *)base, (size_t)n_frames);
            }
        }
    }
    pw_stream_queue_buffer(c->stream, b);
}

static const struct pw_stream_events cap_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = cap_stream_state_changed,
    .process = cap_stream_process,
};

static bool cap_sync_locked(struct gliff_pw_capture *c, int timeout_sec) {
    c->synced = 0;
    c->sync_seq = pw_core_sync(c->core, PW_ID_CORE, 0);
    struct timespec abstime;
    pw_thread_loop_get_time(c->loop, &abstime, (int64_t)timeout_sec * SPA_NSEC_PER_SEC);
    while (!c->synced && !c->core_error) {
        if (pw_thread_loop_timed_wait_full(c->loop, &abstime) != 0) {
            return false;
        }
    }
    return c->synced && !c->core_error;
}

static bool cap_wait_stream_ready_locked(struct gliff_pw_capture *c, int timeout_sec) {
    struct timespec abstime;
    pw_thread_loop_get_time(c->loop, &abstime, (int64_t)timeout_sec * SPA_NSEC_PER_SEC);
    while (!c->stream_ready && !c->stream_error && !c->core_error) {
        if (pw_thread_loop_timed_wait_full(c->loop, &abstime) != 0) {
            break;
        }
    }
    return c->stream_ready && !c->stream_error && !c->core_error;
}

static bool cap_try_virtual_sink_locked(struct gliff_pw_capture *c) {
    if (!c->metadata) {
        return false;
    }
    /* Wait for initial metadata properties before asserting default. */
    if (!cap_sync_locked(c, 1)) {
        return false;
    }

    unsigned seq = atomic_fetch_add(&g_node_seq, 1) + 1;
    snprintf(c->node_name, sizeof(c->node_name), "gliff-audio-%u-%u", (unsigned)getpid(), seq);
    snprintf(c->node_json, sizeof(c->node_json), "{\"name\":\"%s\"}", c->node_name);

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CLASS, "Audio/Sink",
        PW_KEY_NODE_NAME, c->node_name,
        PW_KEY_NODE_DESCRIPTION, "Gliff Remote Audio",
        PW_KEY_NODE_VIRTUAL, "true",
        PW_KEY_NODE_LATENCY, "480/48000",
        PW_KEY_AUDIO_CHANNELS, "2",
        NULL
    );
    if (!props) {
        return false;
    }

    c->stream_ready = 0;
    c->stream_error = 0;
    c->stream = pw_stream_new(c->core, "Gliff Remote Audio", props);
    if (!c->stream) {
        return false;
    }
    pw_stream_add_listener(c->stream, &c->stream_listener, &cap_stream_events, c);

    uint8_t pod_buf[1024];
    const struct spa_pod *params[1];
    params[0] = build_f32_stereo_format(pod_buf, sizeof(pod_buf));
    int res = pw_stream_connect(
        c->stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        PW_STREAM_FLAG_MAP_BUFFERS,
        params,
        1
    );
    if (res < 0 || !cap_wait_stream_ready_locked(c, 1)) {
        spa_hook_remove(&c->stream_listener);
        pw_stream_destroy(c->stream);
        c->stream = NULL;
        return false;
    }

    c->asserting_default = 1;
    c->claimed_default = 0;
    c->user_overrode = 0;
    c->burst_reasserts = 0;
    c->burst_start_ns = 0;
    pw_metadata_set_property(
        c->metadata,
        0,
        "default.audio.sink",
        "Spa:String:JSON",
        c->node_json
    );

    struct timespec abstime;
    pw_thread_loop_get_time(c->loop, &abstime, SPA_NSEC_PER_SEC);
    while (!c->claimed_default && !c->core_error && !c->stream_error) {
        if (pw_thread_loop_timed_wait_full(c->loop, &abstime) != 0) {
            break;
        }
    }
    if (!c->claimed_default) {
        c->asserting_default = 0;
        spa_hook_remove(&c->stream_listener);
        pw_stream_destroy(c->stream);
        c->stream = NULL;
        return false;
    }

    c->mode = GLIFF_CAPTURE_VIRTUAL_SINK;
    return true;
}

static bool cap_try_passive_monitor_locked(struct gliff_pw_capture *c) {
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_NODE_NAME, "gliff-audio-capture",
        PW_KEY_NODE_DESCRIPTION, "Gliff Remote Audio",
        PW_KEY_STREAM_CAPTURE_SINK, "true",
        PW_KEY_NODE_PASSIVE, "true",
        PW_KEY_NODE_LATENCY, "480/48000",
        NULL
    );
    if (!props) {
        return false;
    }

    c->stream_ready = 0;
    c->stream_error = 0;
    c->stream = pw_stream_new(c->core, "Gliff Remote Audio", props);
    if (!c->stream) {
        return false;
    }
    pw_stream_add_listener(c->stream, &c->stream_listener, &cap_stream_events, c);

    uint8_t pod_buf[1024];
    const struct spa_pod *params[1];
    params[0] = build_f32_stereo_format(pod_buf, sizeof(pod_buf));
    int res = pw_stream_connect(
        c->stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
        params,
        1
    );
    if (res < 0 || !cap_wait_stream_ready_locked(c, 1)) {
        spa_hook_remove(&c->stream_listener);
        pw_stream_destroy(c->stream);
        c->stream = NULL;
        return false;
    }

    c->mode = GLIFF_CAPTURE_PASSIVE_MONITOR;
    return true;
}

void gliff_pw_capture_stop(struct gliff_pw_capture *c) {
    if (!c) {
        return;
    }
    pw_thread_loop_lock(c->loop);
    c->asserting_default = 0;
    atomic_store_explicit(&c->streaming, false, memory_order_release);
    if (c->stream) {
        spa_hook_remove(&c->stream_listener);
        pw_stream_destroy(c->stream);
        c->stream = NULL;
    }
    if (c->metadata) {
        spa_hook_remove(&c->metadata_listener);
        pw_proxy_destroy((struct pw_proxy *)c->metadata);
        c->metadata = NULL;
    }
    if (c->registry) {
        spa_hook_remove(&c->registry_listener);
        pw_proxy_destroy((struct pw_proxy *)c->registry);
        c->registry = NULL;
    }
    if (c->core) {
        spa_hook_remove(&c->core_listener);
        pw_core_disconnect(c->core);
        c->core = NULL;
    }
    if (c->ctx) {
        pw_context_destroy(c->ctx);
        c->ctx = NULL;
    }
    pw_thread_loop_unlock(c->loop);
    pw_thread_loop_stop(c->loop);
    pw_thread_loop_destroy(c->loop);
    free(c);
}

struct gliff_pw_capture *gliff_pw_capture_start(
    int prefer_virtual,
    gliff_capture_cb cb,
    void *userdata,
    int *out_mode
) {
    if (out_mode) {
        *out_mode = GLIFF_CAPTURE_NONE;
    }
    ensure_pw_init();

    struct gliff_pw_capture *c = calloc(1, sizeof(*c));
    if (!c) {
        return NULL;
    }
    c->cb = cb;
    c->userdata = userdata;
    atomic_init(&c->streaming, true);

    c->loop = pw_thread_loop_new("gliff-audio-cap", NULL);
    if (!c->loop) {
        free(c);
        return NULL;
    }
    if (pw_thread_loop_start(c->loop) != 0) {
        pw_thread_loop_destroy(c->loop);
        free(c);
        return NULL;
    }

    pw_thread_loop_lock(c->loop);
    c->ctx = pw_context_new(pw_thread_loop_get_loop(c->loop), NULL, 0);
    if (!c->ctx) {
        pw_thread_loop_unlock(c->loop);
        gliff_pw_capture_stop(c);
        return NULL;
    }
    c->core = pw_context_connect(c->ctx, connect_properties(), 0);
    if (!c->core) {
        pw_thread_loop_unlock(c->loop);
        gliff_pw_capture_stop(c);
        return NULL;
    }
    pw_core_add_listener(c->core, &c->core_listener, &cap_core_events, c);
    c->registry = pw_core_get_registry(c->core, PW_VERSION_REGISTRY, 0);
    if (c->registry) {
        pw_registry_add_listener(c->registry, &c->registry_listener, &cap_registry_events, c);
    }

    bool ok = false;
    if (cap_sync_locked(c, 2)) {
        if (prefer_virtual) {
            ok = cap_try_virtual_sink_locked(c);
        }
        if (!ok && !c->core_error) {
            /* Clean up metadata proxy before falling back to passive monitor. */
            if (c->metadata) {
                spa_hook_remove(&c->metadata_listener);
                pw_proxy_destroy((struct pw_proxy *)c->metadata);
                c->metadata = NULL;
            }
            ok = cap_try_passive_monitor_locked(c);
        }
    }
    int mode = c->mode;
    pw_thread_loop_unlock(c->loop);

    if (!ok) {
        gliff_pw_capture_stop(c);
        return NULL;
    }
    if (out_mode) {
        *out_mode = mode;
    }
    return c;
}

void gliff_pw_capture_set_streaming(struct gliff_pw_capture *c, int enabled) {
    if (!c) {
        return;
    }
    bool en = enabled != 0;
    atomic_store_explicit(&c->streaming, en, memory_order_release);
    if (c->mode == GLIFF_CAPTURE_PASSIVE_MONITOR) {
        pw_thread_loop_lock(c->loop);
        if (c->stream) {
            pw_stream_set_active(c->stream, en);
        }
        pw_thread_loop_unlock(c->loop);
    }
}

/* -------------------------------------------------------------------------
 * Client Playback
 * ------------------------------------------------------------------------- */

struct gliff_pw_playback {
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook stream_listener;

    gliff_playback_cb cb;
    void *userdata;
};

static void play_stream_process(void *data) {
    struct gliff_pw_playback *p = data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(p->stream);
    if (!b) {
        return;
    }
    struct spa_buffer *buf = b->buffer;
    if (buf->n_datas > 0 && buf->datas[0].data != NULL && buf->datas[0].chunk != NULL) {
        uint32_t stride = GLIFF_AUDIO_CHANNELS * (uint32_t)sizeof(float);
        uint32_t cap_frames = buf->datas[0].maxsize / stride;
        uint32_t want = b->requested > 0 ? (uint32_t)b->requested : GLIFF_AUDIO_FRAME_SAMPLES;
        if (want > cap_frames) {
            want = cap_frames;
        }
        void *raw_dst = buf->datas[0].data;
        if (want > 0 && ((uintptr_t)raw_dst % alignof(float)) == 0) {
            float *dst = (float *)raw_dst;
            if (p->cb) {
                p->cb(p->userdata, dst, (size_t)want);
            } else {
                memset(dst, 0, (size_t)want * stride);
            }
            buf->datas[0].chunk->offset = 0;
            buf->datas[0].chunk->stride = (int32_t)stride;
            buf->datas[0].chunk->size = want * stride;
        } else {
            buf->datas[0].chunk->offset = 0;
            buf->datas[0].chunk->stride = (int32_t)stride;
            buf->datas[0].chunk->size = 0;
        }
    }
    pw_stream_queue_buffer(p->stream, b);
}

static const struct pw_stream_events play_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = play_stream_process,
};

void gliff_pw_playback_stop(struct gliff_pw_playback *p) {
    if (!p) {
        return;
    }
    pw_thread_loop_lock(p->loop);
    if (p->stream) {
        spa_hook_remove(&p->stream_listener);
        pw_stream_destroy(p->stream);
        p->stream = NULL;
    }
    if (p->core) {
        pw_core_disconnect(p->core);
        p->core = NULL;
    }
    if (p->ctx) {
        pw_context_destroy(p->ctx);
        p->ctx = NULL;
    }
    pw_thread_loop_unlock(p->loop);
    pw_thread_loop_stop(p->loop);
    pw_thread_loop_destroy(p->loop);
    free(p);
}

struct gliff_pw_playback *gliff_pw_playback_start(
    const char *media_name,
    gliff_playback_cb cb,
    void *userdata
) {
    ensure_pw_init();

    struct gliff_pw_playback *p = calloc(1, sizeof(*p));
    if (!p) {
        return NULL;
    }
    p->cb = cb;
    p->userdata = userdata;

    p->loop = pw_thread_loop_new("gliff-audio-play", NULL);
    if (!p->loop) {
        free(p);
        return NULL;
    }
    if (pw_thread_loop_start(p->loop) != 0) {
        pw_thread_loop_destroy(p->loop);
        free(p);
        return NULL;
    }

    pw_thread_loop_lock(p->loop);
    p->ctx = pw_context_new(pw_thread_loop_get_loop(p->loop), NULL, 0);
    if (!p->ctx) {
        pw_thread_loop_unlock(p->loop);
        gliff_pw_playback_stop(p);
        return NULL;
    }
    p->core = pw_context_connect(p->ctx, connect_properties(), 0);
    if (!p->core) {
        pw_thread_loop_unlock(p->loop);
        gliff_pw_playback_stop(p);
        return NULL;
    }

    const char *label = (media_name && media_name[0] != '\0') ? media_name : "Gliff";
    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Multimedia",
        PW_KEY_APP_NAME, "Gliff",
        PW_KEY_APP_ID, "gliff",
        PW_KEY_APP_ICON_NAME, "gliff",
        PW_KEY_NODE_NAME, "gliff-playback",
        PW_KEY_MEDIA_NAME, label,
        PW_KEY_NODE_LATENCY, "480/48000",
        NULL
    );
    if (!props) {
        pw_thread_loop_unlock(p->loop);
        gliff_pw_playback_stop(p);
        return NULL;
    }

    p->stream = pw_stream_new(p->core, label, props);
    if (!p->stream) {
        pw_thread_loop_unlock(p->loop);
        gliff_pw_playback_stop(p);
        return NULL;
    }
    pw_stream_add_listener(p->stream, &p->stream_listener, &play_stream_events, p);

    uint8_t pod_buf[1024];
    const struct spa_pod *params[1];
    params[0] = build_f32_stereo_format(pod_buf, sizeof(pod_buf));
    int res = pw_stream_connect(
        p->stream,
        PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_INACTIVE,
        params,
        1
    );
    pw_thread_loop_unlock(p->loop);

    if (res < 0) {
        gliff_pw_playback_stop(p);
        return NULL;
    }
    return p;
}

void gliff_pw_playback_set_active(struct gliff_pw_playback *p, int active) {
    if (!p) {
        return;
    }
    pw_thread_loop_lock(p->loop);
    if (p->stream) {
        pw_stream_set_active(p->stream, active != 0);
    }
    pw_thread_loop_unlock(p->loop);
}

void gliff_pw_playback_set_rate(struct gliff_pw_playback *p, float rate) {
    if (!p) {
        return;
    }
    pw_thread_loop_lock(p->loop);
    if (p->stream) {
        float val = rate;
        pw_stream_set_control(p->stream, SPA_PROP_rate, 1, &val, 0);
    }
    pw_thread_loop_unlock(p->loop);
}

/* -------------------------------------------------------------------------
 * Type-safe non-variadic wrappers for Opus ctl macros
 * ------------------------------------------------------------------------- */

int gliff_opus_encoder_set_bitrate(OpusEncoder *enc, int32_t bps) {
    return opus_encoder_ctl(enc, OPUS_SET_BITRATE(bps));
}

int gliff_opus_encoder_set_complexity(OpusEncoder *enc, int32_t complexity) {
    return opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY(complexity));
}

int gliff_opus_encoder_reset(OpusEncoder *enc) {
    return opus_encoder_ctl(enc, OPUS_RESET_STATE);
}

int gliff_opus_decoder_reset(OpusDecoder *dec) {
    return opus_decoder_ctl(dec, OPUS_RESET_STATE);
}
