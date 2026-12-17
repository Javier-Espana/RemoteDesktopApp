/* PipeWire screen capture with a composited cursor.
 *
 * GNOME does not produce a new frame on a virtual monitor when only the cursor
 * moves, and GStreamer's pipewiresrc drops the cursor-only buffers it sends in
 * "metadata" mode. This consumer keeps the last frame and the cursor
 * separately, and emits the composed image at a fixed pace when either changed.
 *
 * Everything except start/stop runs on the PipeWire loop thread.
 */
#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/buffers.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define MAX_CURSOR 384
#define CURSOR_META_SIZE(w, h) \
    (sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + (w) * (h) * 4)
#define KEEPALIVE_MS 100

/* event: 0 = frame (BGRx, tightly packed), 1 = error, 2 = trace (both text) */
typedef void (*se_callback)(void *user, int event, const void *data, size_t size);

struct se_capture {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    struct spa_source *timer;
    se_callback cb;
    void *user;

    int width, height, fps;
    uint8_t *base, *out;
    bool have_frame, dirty;
    int idle_ticks;

    bool cursor_visible;
    int cx, cy, hot_x, hot_y, cw, ch;
    uint8_t *cursor; /* BGRA, premultiplied */
};

/* The compositor sends the cursor image once per portal session, not once per
 * capture, so it has to survive from one client connection to the next. */
static pthread_mutex_t saved_lock = PTHREAD_MUTEX_INITIALIZER;
static struct { int w, h, hot_x, hot_y; uint8_t *px; } saved;

static void save_cursor(struct se_capture *c) {
    if (c->cw == 0 || c->ch == 0) return;
    pthread_mutex_lock(&saved_lock);
    size_t size = (size_t)c->cw * c->ch * 4;
    uint8_t *px = realloc(saved.px, size);
    if (px) {
        memcpy(px, c->cursor, size);
        saved.px = px;
        saved.w = c->cw; saved.h = c->ch;
        saved.hot_x = c->hot_x; saved.hot_y = c->hot_y;
    }
    pthread_mutex_unlock(&saved_lock);
}

static void restore_cursor(struct se_capture *c) {
    pthread_mutex_lock(&saved_lock);
    if (saved.px) {
        memcpy(c->cursor, saved.px, (size_t)saved.w * saved.h * 4);
        c->cw = saved.w; c->ch = saved.h;
        c->hot_x = saved.hot_x; c->hot_y = saved.hot_y;
    }
    pthread_mutex_unlock(&saved_lock);
}

static void trace(struct se_capture *c, const char *fmt, ...) {
    char msg[200];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(msg, sizeof(msg), fmt, ap);
    va_end(ap);
    if (n > 0) c->cb(c->user, 2, msg, SPA_MIN((size_t)n, sizeof(msg) - 1));
}

static void read_cursor(struct se_capture *c, struct spa_buffer *buf) {
    struct spa_meta *meta = spa_buffer_find_meta(buf, SPA_META_Cursor);
    if (!meta || meta->size < sizeof(struct spa_meta_cursor)) return;
    struct spa_meta_cursor *cur = meta->data;

    bool visible = spa_meta_cursor_is_valid(cur);
    trace(c, "cursor id=%u pos=%d,%d bitmap_offset=%u frame=%u", cur->id,
          cur->position.x, cur->position.y, cur->bitmap_offset,
          buf->n_datas ? buf->datas[0].chunk->size : 0);
    if (visible != c->cursor_visible) c->dirty = true;
    c->cursor_visible = visible;
    if (!visible) return;

    if (cur->position.x != c->cx || cur->position.y != c->cy) c->dirty = true;
    c->cx = cur->position.x;
    c->cy = cur->position.y;

    size_t off = cur->bitmap_offset;
    if (off < sizeof(*cur) || off + sizeof(struct spa_meta_bitmap) > meta->size) return;
    struct spa_meta_bitmap *bm = SPA_PTROFF(cur, off, struct spa_meta_bitmap);
    if (!spa_meta_bitmap_is_valid(bm)) return;
    trace(c, "cursor bitmap %ux%u format=%u offset=%u", bm->size.width,
          bm->size.height, bm->format, bm->offset);
    c->dirty = true;
    c->hot_x = cur->hotspot.x;
    c->hot_y = cur->hotspot.y;
    uint32_t w = bm->size.width, h = bm->size.height;
    if (bm->offset == 0 || w == 0 || h == 0) { c->cw = c->ch = 0; return; }
    if (w > MAX_CURSOR || h > MAX_CURSOR || bm->stride < (int32_t)(w * 4) ||
        off + bm->offset + (size_t)bm->stride * h > meta->size)
        return;
    bool rgba = bm->format == SPA_VIDEO_FORMAT_RGBA;
    if (!rgba && bm->format != SPA_VIDEO_FORMAT_BGRA) return;

    const uint8_t *src = SPA_PTROFF(bm, bm->offset, uint8_t);
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++) {
            const uint8_t *s = src + (size_t)y * bm->stride + x * 4;
            uint8_t *d = c->cursor + ((size_t)y * w + x) * 4;
            d[0] = s[rgba ? 2 : 0]; d[1] = s[1]; d[2] = s[rgba ? 0 : 2]; d[3] = s[3];
        }
    c->cw = w;
    c->ch = h;
    save_cursor(c);
}

static void read_frame(struct se_capture *c, struct spa_buffer *buf) {
    if (buf->n_datas < 1) return;
    struct spa_data *d = &buf->datas[0];
    if (!d->data || !d->chunk || d->chunk->size == 0 ||
        (d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED))
        return; /* cursor-only update */
    size_t row = (size_t)c->width * 4;
    int32_t stride = d->chunk->stride ? d->chunk->stride : (int32_t)row;
    if (stride < (int32_t)row ||
        (size_t)d->chunk->offset + (size_t)stride * (c->height - 1) + row > d->maxsize)
        return;
    const uint8_t *src = SPA_PTROFF(d->data, d->chunk->offset, uint8_t);
    for (int y = 0; y < c->height; y++)
        memcpy(c->base + y * row, src + (size_t)y * stride, row);
    c->have_frame = c->dirty = true;
}

static void on_process(void *data) {
    struct se_capture *c = data;
    struct pw_buffer *b;
    /* In order: a cursor bitmap is only sent once, in the buffer where it changed. */
    while ((b = pw_stream_dequeue_buffer(c->stream))) {
        read_cursor(c, b->buffer);
        read_frame(c, b->buffer);
        pw_stream_queue_buffer(c->stream, b);
    }
}

static void draw_cursor(struct se_capture *c) {
    int ox = c->cx - c->hot_x, oy = c->cy - c->hot_y;
    for (int y = 0; y < c->ch; y++) {
        int ty = oy + y;
        if (ty < 0 || ty >= c->height) continue;
        for (int x = 0; x < c->cw; x++) {
            int tx = ox + x;
            if (tx < 0 || tx >= c->width) continue;
            const uint8_t *s = c->cursor + ((size_t)y * c->cw + x) * 4;
            uint8_t *d = c->out + ((size_t)ty * c->width + tx) * 4;
            for (int i = 0; i < 3; i++) {
                int v = s[i] + d[i] * (255 - s[3]) / 255;
                d[i] = v > 255 ? 255 : v;
            }
        }
    }
}

static void on_timer(void *data, uint64_t expirations) {
    struct se_capture *c = data;
    (void)expirations;
    if (!c->have_frame) return;
    /* Repeat the image now and then so that lost packets get noticed. */
    if (!c->dirty && ++c->idle_ticks * 1000 / c->fps < KEEPALIVE_MS) return;
    size_t size = (size_t)c->width * c->height * 4;
    if (c->dirty) {
        memcpy(c->out, c->base, size);
        if (c->cursor_visible) draw_cursor(c);
    }
    c->dirty = false;
    c->idle_ticks = 0;
    c->cb(c->user, 0, c->out, size);
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct se_capture *c = data;
    if (!param || id != SPA_PARAM_Format) return;
    struct spa_video_info_raw info;
    spa_zero(info);
    if (spa_format_video_raw_parse(param, &info) < 0) return;
    if ((int)info.size.width != c->width || (int)info.size.height != c->height) {
        static const char msg[] = "compositor negotiated an unexpected size";
        c->cb(c->user, 1, msg, sizeof(msg) - 1);
        return;
    }
    uint8_t mem[1024];
    struct spa_pod_builder pb = SPA_POD_BUILDER_INIT(mem, sizeof(mem));
    const struct spa_pod *params[2];
    /* CPU-readable memory only (no DMA-BUF). */
    params[0] = spa_pod_builder_add_object(&pb,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 16),
        SPA_PARAM_BUFFERS_dataType,
        SPA_POD_CHOICE_FLAGS_Int((1 << SPA_DATA_MemFd) | (1 << SPA_DATA_MemPtr)));
    params[1] = spa_pod_builder_add_object(&pb,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            CURSOR_META_SIZE(64, 64), CURSOR_META_SIZE(1, 1),
            CURSOR_META_SIZE(MAX_CURSOR, MAX_CURSOR)));
    pw_stream_update_params(c->stream, params, 2);
}

static void on_state_changed(void *data, enum pw_stream_state old,
                             enum pw_stream_state state, const char *error) {
    struct se_capture *c = data;
    (void)old;
    if (state == PW_STREAM_STATE_ERROR) {
        const char *msg = error ? error : "unknown stream error";
        c->cb(c->user, 1, msg, strlen(msg));
    }
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .process = on_process,
};

void se_capture_stop(struct se_capture *c) {
    if (!c) return;
    if (c->loop) pw_thread_loop_stop(c->loop);
    if (c->timer) pw_loop_destroy_source(pw_thread_loop_get_loop(c->loop), c->timer);
    if (c->stream) pw_stream_destroy(c->stream);
    if (c->core) pw_core_disconnect(c->core);
    if (c->context) pw_context_destroy(c->context);
    if (c->loop) pw_thread_loop_destroy(c->loop);
    free(c->base);
    free(c->out);
    free(c->cursor);
    free(c);
}

/* Takes ownership of fd. Returns NULL on failure. */
struct se_capture *se_capture_start(int fd, uint32_t node, int width, int height,
                                    int fps, se_callback cb, void *user) {
    pw_init(NULL, NULL);
    struct se_capture *c = calloc(1, sizeof(*c));
    if (!c) { close(fd); return NULL; }
    c->width = width; c->height = height; c->fps = fps;
    c->cb = cb; c->user = user;
    size_t size = (size_t)width * height * 4;
    c->base = malloc(size);
    c->out = malloc(size);
    c->cursor = malloc((size_t)MAX_CURSOR * MAX_CURSOR * 4);
    c->loop = pw_thread_loop_new("screenextend-capture", NULL);
    if (c->loop) c->context = pw_context_new(pw_thread_loop_get_loop(c->loop), NULL, 0);
    if (!c->base || !c->out || !c->cursor || !c->context) { close(fd); goto fail; }
    restore_cursor(c);
    c->core = pw_context_connect_fd(c->context, fd, NULL, 0);
    if (!c->core) goto fail;
    c->stream = pw_stream_new(c->core, "screenextend",
        pw_properties_new(PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY, "Capture",
                          PW_KEY_MEDIA_ROLE, "Screen", NULL));
    if (!c->stream) goto fail;
    pw_stream_add_listener(c->stream, &c->stream_listener, &stream_events, c);

    uint8_t mem[1024];
    struct spa_pod_builder pb = SPA_POD_BUILDER_INIT(mem, sizeof(mem));
    /* The virtual monitor is created with the size requested here. */
    const struct spa_pod *params[1] = { spa_pod_builder_add_object(&pb,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(3, SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA),
        SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&SPA_RECTANGLE(width, height)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(0, 1)),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(fps, 1), &SPA_FRACTION(1, 1), &SPA_FRACTION(fps, 1))) };
    if (pw_stream_connect(c->stream, PW_DIRECTION_INPUT, node,
                          PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                          params, 1) < 0)
        goto fail;

    struct pw_loop *loop = pw_thread_loop_get_loop(c->loop);
    c->timer = pw_loop_add_timer(loop, on_timer, c);
    if (!c->timer) goto fail;
    struct timespec ts = { 0, 1000000000L / (fps > 1 ? fps : 2) };
    pw_loop_update_timer(loop, c->timer, &ts, &ts, false);
    if (pw_thread_loop_start(c->loop) < 0) goto fail;
    return c;
fail:
    se_capture_stop(c);
    return NULL;
}
