#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include <pipewire/pipewire.h>
#include <pipewire/thread-loop.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/audio/raw.h>
#include <spa/param/audio/raw-utils.h>

typedef void (*PsrPwDataCb)(void *user, const uint8_t *data, size_t len);
typedef void (*PsrPwEventCb)(void *user, int code);

struct PsrPwCapture {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    PsrPwDataCb data_cb;
    PsrPwEventCb event_cb;
    void *user;

    int rate;
    int channels;

    pthread_mutex_t lock;
    pthread_cond_t cond;
    int format_ok;
    int ready;
    int failed;
    char error[256];

    atomic_int started;
    atomic_int stopping;
    atomic_int cb_active;
};

static pthread_once_t pw_once = PTHREAD_ONCE_INIT;

static void pw_init_once(void) {
    int argc = 1;
    char arg0[] = "phonespeaker-sender";
    char *argv[] = { arg0, NULL };
    char **argvp = argv;
    pw_init(&argc, &argvp);
}

static void copy_error(struct PsrPwCapture *c, const char *msg) {
    if (!msg || !*msg) msg = "PipeWire capture failed";
    snprintf(c->error, sizeof(c->error), "%s", msg);
}

static void mark_failed(struct PsrPwCapture *c, const char *msg) {
    int notify = 0;
    pthread_mutex_lock(&c->lock);
    if (!c->failed) {
        copy_error(c, msg);
        c->failed = 1;
        notify = atomic_load_explicit(&c->started, memory_order_acquire);
    }
    pthread_cond_broadcast(&c->cond);
    pthread_mutex_unlock(&c->lock);
    if (notify && c->event_cb && !atomic_load_explicit(&c->stopping, memory_order_acquire)) {
        c->event_cb(c->user, -1);
    }
}

static void mark_ready(struct PsrPwCapture *c) {
    pthread_mutex_lock(&c->lock);
    if (!c->failed) {
        c->ready = 1;
        pthread_cond_broadcast(&c->cond);
    }
    pthread_mutex_unlock(&c->lock);
}

static int state_is_running(enum pw_stream_state state) {
    return state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING;
}

static void on_state_changed(void *data, enum pw_stream_state old,
                             enum pw_stream_state state, const char *error) {
    struct PsrPwCapture *c = data;
    (void)old;
    if (atomic_load_explicit(&c->stopping, memory_order_acquire)) return;

    if (state == PW_STREAM_STATE_ERROR) {
        mark_failed(c, error ? error : "PipeWire stream error");
        return;
    }
    if (state == PW_STREAM_STATE_UNCONNECTED &&
        atomic_load_explicit(&c->started, memory_order_acquire)) {
        mark_failed(c, "PipeWire capture stream disconnected");
        return;
    }

    int ready = 0;
    pthread_mutex_lock(&c->lock);
    ready = c->format_ok && !c->failed;
    pthread_mutex_unlock(&c->lock);
    if (ready && state_is_running(state)) {
        mark_ready(c);
    }
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct PsrPwCapture *c = data;
    if (id != SPA_PARAM_Format) return;
    if (param == NULL) {
        pthread_mutex_lock(&c->lock);
        c->format_ok = 0;
        pthread_mutex_unlock(&c->lock);
        return;
    }

    struct spa_audio_info_raw info;
    if (spa_format_audio_raw_parse(param, &info) < 0) {
        mark_failed(c, "PipeWire sent an invalid raw audio format");
        return;
    }
    if (info.format != SPA_AUDIO_FORMAT_S16_LE ||
        (int)info.channels != c->channels || (int)info.rate != c->rate) {
        char msg[192];
        snprintf(msg, sizeof(msg),
                 "PipeWire negotiated format mismatch (fmt=%u ch=%u rate=%u)",
                 (unsigned)info.format, (unsigned)info.channels, (unsigned)info.rate);
        mark_failed(c, msg);
        return;
    }

    pthread_mutex_lock(&c->lock);
    c->format_ok = 1;
    pthread_mutex_unlock(&c->lock);

    const char *err = NULL;
    enum pw_stream_state st = pw_stream_get_state(c->stream, &err);
    if (state_is_running(st)) mark_ready(c);
}

static void on_process(void *data) {
    struct PsrPwCapture *c = data;
    atomic_fetch_add_explicit(&c->cb_active, 1, memory_order_acq_rel);

    struct pw_buffer *b;
    while ((b = pw_stream_dequeue_buffer(c->stream)) != NULL) {
        if (!atomic_load_explicit(&c->stopping, memory_order_acquire)) {
            struct spa_buffer *buf = b->buffer;
            if (buf && buf->n_datas > 0) {
                struct spa_data *d = &buf->datas[0];
                if (d->data && d->chunk) {
                    uint32_t off = d->chunk->offset;
                    uint32_t size = d->chunk->size;
                    if (off <= d->maxsize && size > d->maxsize - off && size > 0) {
                        size = d->maxsize - off;
                    }
                    size_t frame_bytes = (size_t)c->channels * 2u;
                    if (frame_bytes > 0) size -= size % frame_bytes;
                    if (size > 0 && c->data_cb) {
                        c->data_cb(c->user, (const uint8_t *)d->data + off, size);
                    }
                }
            }
        }
        pw_stream_queue_buffer(c->stream, b);
    }

    atomic_fetch_sub_explicit(&c->cb_active, 1, memory_order_acq_rel);
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .process = on_process,
};

static void cleanup_capture(struct PsrPwCapture *c) {
    if (!c) return;
    atomic_store_explicit(&c->stopping, 1, memory_order_release);

    if (c->loop) {
        if (c->stream) {
            pw_thread_loop_lock(c->loop);
            pw_stream_set_active(c->stream, false);
            pw_stream_disconnect(c->stream);
            pw_stream_destroy(c->stream);
            c->stream = NULL;
            pw_thread_loop_unlock(c->loop);
        }
        pw_thread_loop_stop(c->loop);
        pw_thread_loop_destroy(c->loop);
        c->loop = NULL;
    }

    while (atomic_load_explicit(&c->cb_active, memory_order_acquire) > 0) {
        sched_yield();
    }

    pthread_cond_destroy(&c->cond);
    pthread_mutex_destroy(&c->lock);
    free(c);
}

struct PsrPwCapture *psr_pw_capture_start(
    int rate, int channels, int latency_frames,
    const char *target, int capture_sink, int resample_quality,
    PsrPwDataCb data_cb, PsrPwEventCb event_cb, void *user,
    char *errbuf, size_t errlen) {
    pthread_once(&pw_once, pw_init_once);

    struct PsrPwCapture *c = calloc(1, sizeof(*c));
    if (!c) {
        if (errbuf && errlen) snprintf(errbuf, errlen, "out of memory");
        return NULL;
    }
    c->data_cb = data_cb;
    c->event_cb = event_cb;
    c->user = user;
    c->rate = rate;
    c->channels = channels;
    pthread_mutex_init(&c->lock, NULL);
    pthread_cond_init(&c->cond, NULL);

    c->loop = pw_thread_loop_new("phonespeaker-capture", NULL);
    if (!c->loop) {
        if (errbuf && errlen) snprintf(errbuf, errlen, "pw_thread_loop_new failed");
        cleanup_capture(c);
        return NULL;
    }
    if (pw_thread_loop_start(c->loop) < 0) {
        if (errbuf && errlen) snprintf(errbuf, errlen, "pw_thread_loop_start failed");
        c->loop = NULL;
        cleanup_capture(c);
        return NULL;
    }

    pw_thread_loop_lock(c->loop);

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Music",
        PW_KEY_NODE_NAME, "phonespeaker-sender",
        PW_KEY_NODE_DESCRIPTION, "PhoneSpeaker low-latency capture",
        NULL);
    if (!props) {
        pw_thread_loop_unlock(c->loop);
        if (errbuf && errlen) snprintf(errbuf, errlen, "pw_properties_new failed");
        cleanup_capture(c);
        return NULL;
    }

    pw_properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, capture_sink ? "true" : "false");
    char latency[64];
    snprintf(latency, sizeof(latency), "%d/%d", latency_frames, rate);
    pw_properties_set(props, PW_KEY_NODE_LATENCY, latency);
    if (target && *target) pw_properties_set(props, PW_KEY_TARGET_OBJECT, target);
    if (resample_quality >= 0) {
        char q[32];
        snprintf(q, sizeof(q), "%d", resample_quality);
        pw_properties_set(props, "resample.quality", q);
    }

    c->stream = pw_stream_new_simple(pw_thread_loop_get_loop(c->loop),
                                     "phonespeaker-capture", props,
                                     &stream_events, c);
    if (!c->stream) {
        pw_thread_loop_unlock(c->loop);
        if (errbuf && errlen) snprintf(errbuf, errlen, "pw_stream_new_simple failed");
        cleanup_capture(c);
        return NULL;
    }

    uint8_t pod_buffer[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(pod_buffer, sizeof(pod_buffer));
    const struct spa_pod *params[1];
    struct spa_audio_info_raw info = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_S16_LE,
        .rate = (uint32_t)rate,
        .channels = (uint32_t)channels);
    params[0] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    if (!params[0]) {
        pw_thread_loop_unlock(c->loop);
        if (errbuf && errlen) snprintf(errbuf, errlen, "failed to build audio format");
        cleanup_capture(c);
        return NULL;
    }

    int res = pw_stream_connect(
        c->stream, PW_DIRECTION_INPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params, 1);
    pw_thread_loop_unlock(c->loop);
    if (res < 0) {
        if (errbuf && errlen) snprintf(errbuf, errlen, "pw_stream_connect failed: %s", strerror(-res));
        cleanup_capture(c);
        return NULL;
    }

    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += 2;

    pthread_mutex_lock(&c->lock);
    int timed_out = 0;
    while (!c->ready && !c->failed) {
        if (pthread_cond_timedwait(&c->cond, &c->lock, &deadline) == ETIMEDOUT) {
            timed_out = 1;
            break;
        }
    }
    int ok = c->ready && !c->failed && !timed_out;
    if (!ok) {
        if (timed_out) copy_error(c, "timed out waiting for PipeWire capture stream");
        if (errbuf && errlen) snprintf(errbuf, errlen, "%s", c->error[0] ? c->error : "PipeWire capture did not start");
    } else {
        atomic_store_explicit(&c->started, 1, memory_order_release);
    }
    pthread_mutex_unlock(&c->lock);

    if (!ok) {
        cleanup_capture(c);
        return NULL;
    }
    return c;
}

void psr_pw_capture_stop(struct PsrPwCapture *c) {
    if (!c) return;
    cleanup_capture(c);
}
