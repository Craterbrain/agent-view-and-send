// AVS Code terminal: the JNI bridge to libghostty-vt (linked statically into libavsterm.so).
// Java side: app.avs.code.term.Ghostty. One handle = one terminal plus what drawing and input need:
// a render state, its row and cell iterators, a key encoder and a key event.
//
// Frame layout written by frame() into a direct ByteBuffer, native-order 32-bit ints:
//   header (HDR ints): version, dirty, cols, rows, cursor flags, cursor x, cursor y, cursor style,
//                      bg rgb, fg rgb, cursor rgb or -1, scroll total, scroll offset, scroll len, row count, held, flags
//   then per row written: y, cell count, then per cell: codepoint, fg, bg, attr [, extra codepoints]
//     attr = style flags (bits 0-15) | wide << 16 (2 bits) | fg default << 19 | bg default << 20 | (grapheme len) << 24
//     a cell whose grapheme has more than one codepoint is followed by (len - 1) more codepoint ints.
// cursor flags: 1 in viewport, 2 visible, 4 blinking, 8 on a wide tail.
// flags: 1 alternate screen, 2 mouse tracking, 4 bracketed paste, 8 SGR mouse format, 16 cursor keys application mode.
#include <jni.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <ghostty/vt.h>

#define HDR 17
#define VERSION 1
#define HOLD_CAP_NS 1000000000LL        // a program that never ends synchronized output still gets drawn after 1 s

typedef struct {
    GhosttyTerminal t;
    GhosttyRenderState rs;
    GhosttyRenderStateRowIterator it;
    GhosttyRenderStateRowCells cells;
    GhosttyKeyEncoder enc;
    GhosttyKeyEvent ev;
    int held;
    int64_t held_since;
} H;

static int64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static void on_hold(GhosttyTerminal t, void *u, bool held) {
    (void)t;
    H *h = u;
    h->held = held;
    if (held) h->held_since = now_ns();
}

static void setup_terminal(H *h) {
    ghostty_terminal_set(h->t, GHOSTTY_TERMINAL_OPT_USERDATA, h);
    ghostty_terminal_set(h->t, GHOSTTY_TERMINAL_OPT_RENDER_HOLD, (const void *)on_hold);
    size_t lines = 10000, bytes = SIZE_MAX;
    ghostty_terminal_set(h->t, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, &lines);
    ghostty_terminal_set(h->t, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, &bytes);
    h->held = 0;
}

static H *handle(jlong p) { return (H *)(intptr_t)p; }

JNIEXPORT jstring JNICALL Java_app_avs_code_term_Ghostty_version(JNIEnv *env, jclass c) {
    (void)c;
    return (*env)->NewStringUTF(env, ghostty_version());
}

JNIEXPORT jlong JNICALL Java_app_avs_code_term_Ghostty_create(JNIEnv *env, jclass c, jint cols, jint rows) {
    (void)env; (void)c;
    H *h = calloc(1, sizeof(H));
    if (!h) return 0;
    if (ghostty_terminal_new(NULL, &h->t, (uint16_t)cols, (uint16_t)rows) != GHOSTTY_SUCCESS ||
        ghostty_render_state_new(NULL, &h->rs) != GHOSTTY_SUCCESS ||
        ghostty_render_state_row_iterator_new(NULL, &h->it) != GHOSTTY_SUCCESS ||
        ghostty_render_state_row_cells_new(NULL, &h->cells) != GHOSTTY_SUCCESS ||
        ghostty_key_encoder_new(NULL, &h->enc) != GHOSTTY_SUCCESS ||
        ghostty_key_event_new(NULL, &h->ev) != GHOSTTY_SUCCESS) {
        free(h);
        return 0;
    }
    setup_terminal(h);
    return (jlong)(intptr_t)h;
}

JNIEXPORT void JNICALL Java_app_avs_code_term_Ghostty_destroy(JNIEnv *env, jclass c, jlong p) {
    (void)env; (void)c;
    H *h = handle(p);
    if (!h) return;
    ghostty_key_event_free(h->ev);
    ghostty_key_encoder_free(h->enc);
    ghostty_render_state_row_cells_free(h->cells);
    ghostty_render_state_row_iterator_free(h->it);
    ghostty_render_state_free(h->rs);
    ghostty_terminal_free(h->t);
    free(h);
}

JNIEXPORT void JNICALL Java_app_avs_code_term_Ghostty_write(JNIEnv *env, jclass c, jlong p, jbyteArray b, jint off, jint len) {
    (void)c;
    H *h = handle(p);
    jbyte *data = (*env)->GetPrimitiveArrayCritical(env, b, NULL);
    if (!data) return;
    ghostty_terminal_vt_write(h->t, (const uint8_t *)data + off, (size_t)len);
    (*env)->ReleasePrimitiveArrayCritical(env, b, data, JNI_ABORT);
}

JNIEXPORT void JNICALL Java_app_avs_code_term_Ghostty_resize(JNIEnv *env, jclass c, jlong p, jint cols, jint rows, jint cw, jint ch) {
    (void)env; (void)c;
    ghostty_terminal_resize(handle(p)->t, (uint16_t)cols, (uint16_t)rows, (uint32_t)cw, (uint32_t)ch);
}

// Replace the terminal with one restored from a snapshot. False (and the old terminal kept) if it does not decode.
JNIEXPORT jboolean JNICALL Java_app_avs_code_term_Ghostty_restore(JNIEnv *env, jclass c, jlong p, jbyteArray b, jint off, jint len) {
    (void)c;
    H *h = handle(p);
    jbyte *data = (*env)->GetByteArrayElements(env, b, NULL);
    if (!data) return JNI_FALSE;
    GhosttySnapshotDecoder d = NULL;
    GhosttyTerminal t = NULL;
    GhosttyResult r = ghostty_snapshot_decoder_new_buf(NULL, &d, (const uint8_t *)data + off, (size_t)len);
    if (r == GHOSTTY_SUCCESS) r = ghostty_snapshot_decoder_decode(d, &t);
    if (d) ghostty_snapshot_decoder_free(d);
    (*env)->ReleaseByteArrayElements(env, b, data, JNI_ABORT);
    if (r != GHOSTTY_SUCCESS || !t) return JNI_FALSE;
    ghostty_terminal_free(h->t);
    h->t = t;
    setup_terminal(h);
    // a fresh terminal: the next frame must redraw everything
    GhosttyRenderStateDirty full = GHOSTTY_RENDER_STATE_DIRTY_FULL;
    ghostty_render_state_set(h->rs, GHOSTTY_RENDER_STATE_OPT_DIRTY, &full);
    return JNI_TRUE;
}

static int mode_on(GhosttyTerminal t, GhosttyMode m) {
    GhosttyTerminalModeConfig q = {.mode = m, .value = false};
    return ghostty_terminal_get(t, GHOSTTY_TERMINAL_DATA_MODE, &q) == GHOSTTY_SUCCESS && q.value;
}

static int term_flags(GhosttyTerminal t) {
    int f = 0;
    GhosttyTerminalScreen screen = GHOSTTY_TERMINAL_SCREEN_PRIMARY;
    if (ghostty_terminal_get(t, GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN, &screen) == GHOSTTY_SUCCESS &&
        screen != GHOSTTY_TERMINAL_SCREEN_PRIMARY) f |= 1;
    bool mouse = false;
    if (ghostty_terminal_get(t, GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING, &mouse) == GHOSTTY_SUCCESS && mouse) f |= 2;
    if (mode_on(t, GHOSTTY_MODE_BRACKETED_PASTE)) f |= 4;
    if (mode_on(t, GHOSTTY_MODE_MOUSE_FORMAT_SGR)) f |= 8;
    if (mode_on(t, GHOSTTY_MODE_CURSOR_KEYS)) f |= 16;
    return f;
}

JNIEXPORT jint JNICALL Java_app_avs_code_term_Ghostty_flags(JNIEnv *env, jclass c, jlong p) {
    (void)env; (void)c;
    return term_flags(handle(p)->t);
}

static inline int rgb(GhosttyColorRgb c) { return (c.r << 16) | (c.g << 8) | c.b; }

// Fill buf with what changed since the last frame (everything if force). Returns the ints written, 0 if nothing to draw,
// or -(ints needed) if buf is too small (nothing is consumed then; call again with a bigger buffer).
JNIEXPORT jint JNICALL Java_app_avs_code_term_Ghostty_frame(JNIEnv *env, jclass c, jlong p, jobject buf, jboolean force) {
    (void)c;
    H *h = handle(p);
    int32_t *out = (*env)->GetDirectBufferAddress(env, buf);
    jlong cap = (*env)->GetDirectBufferCapacity(env, buf) / 4;
    if (!out || cap < HDR) return -(HDR + 1);
    if (h->held && !force && now_ns() - h->held_since < HOLD_CAP_NS) return 0;      // synchronized output: keep the last frame

    if (ghostty_render_state_update(h->rs, h->t) != GHOSTTY_SUCCESS) return 0;
    GhosttyRenderStateDirty dirty = GHOSTTY_RENDER_STATE_DIRTY_FALSE;
    ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_DIRTY, &dirty);
    if (force) dirty = GHOSTTY_RENDER_STATE_DIRTY_FULL;
    if (dirty == GHOSTTY_RENDER_STATE_DIRTY_FALSE) return 0;

    uint16_t cols = 0, rows = 0;
    ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_COLS, &cols);
    ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_ROWS, &rows);
    // worst case without extra grapheme codepoints; extras are checked as they come
    jlong need = HDR + (jlong)rows * (2 + (jlong)cols * 4);
    if (cap < need) return (jint)-(need + 1024);

    GhosttyRenderStateColors cs = GHOSTTY_INIT_SIZED(GhosttyRenderStateColors);
    ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_COLORS, &cs);
    GhosttyRenderStateCursor cur = GHOSTTY_INIT_SIZED(GhosttyRenderStateCursor);
    ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_CURSOR, &cur);
    GhosttyTerminalScrollbar sb = {0};
    ghostty_terminal_get(h->t, GHOSTTY_TERMINAL_DATA_SCROLLBAR, &sb);

    out[0] = VERSION;
    out[1] = (int32_t)dirty;
    out[2] = cols;
    out[3] = rows;
    out[4] = (cur.viewport_has_value ? 1 : 0) | (cur.visible ? 2 : 0) | (cur.blinking ? 4 : 0) | (cur.wide_tail ? 8 : 0);
    out[5] = cur.viewport_has_value ? cur.viewport_x : -1;
    out[6] = cur.viewport_has_value ? cur.viewport_y : -1;
    out[7] = (int32_t)cur.visual_style;
    out[8] = rgb(cs.background);
    out[9] = rgb(cs.foreground);
    out[10] = cs.cursor_has_value ? rgb(cs.cursor) : -1;
    out[11] = (int32_t)sb.total;
    out[12] = (int32_t)sb.offset;
    out[13] = (int32_t)sb.len;
    out[15] = h->held;
    out[16] = term_flags(h->t);
    jlong n = HDR;
    int written = 0;

    if (ghostty_render_state_get(h->rs, GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &h->it) != GHOSTTY_SUCCESS) return 0;
    int y = 0;
    bool no = false;
    while (ghostty_render_state_row_iterator_next(h->it)) {
        bool rdirty = true;
        if (dirty != GHOSTTY_RENDER_STATE_DIRTY_FULL)
            ghostty_render_state_row_get(h->it, GHOSTTY_RENDER_STATE_ROW_DATA_DIRTY, &rdirty);
        if (rdirty) {
            if (ghostty_render_state_row_get(h->it, GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &h->cells) != GHOSTTY_SUCCESS) { y++; continue; }
            out[n++] = y;
            jlong countAt = n++;
            int count = 0;
            while (ghostty_render_state_row_cells_next(h->cells)) {
                if (n + 4 + 16 > cap) return (jint)-(cap * 2);
                uint32_t glen = 0;
                ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN, &glen);
                uint32_t cps[17];
                GhosttyCodepointBuffer g = {.ptr = cps, .cap = 17};
                if (glen) ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF, &g);
                if (g.len > 17) g.len = 17;
                if (!glen) g.len = 0;
                GhosttyStyle st;
                ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &st);
                GhosttyColorRgb fg, bg;
                int fgd = ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR, &fg) != GHOSTTY_SUCCESS;
                int bgd = ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR, &bg) != GHOSTTY_SUCCESS;
                GhosttyCell raw = 0;
                GhosttyCellWide wide = GHOSTTY_CELL_WIDE_NARROW;
                if (ghostty_render_state_row_cells_get(h->cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_RAW, &raw) == GHOSTTY_SUCCESS)
                    ghostty_cell_get(raw, GHOSTTY_CELL_DATA_WIDE, &wide);
                out[n++] = g.len ? (int32_t)cps[0] : 0;
                out[n++] = fgd ? 0 : rgb(fg);
                out[n++] = bgd ? 0 : rgb(bg);
                out[n++] = (int32_t)(st.flags & 0xffff) | ((int32_t)wide << 16) | (fgd << 19) | (bgd << 20) | ((int32_t)(g.len > 255 ? 255 : g.len) << 24);
                for (size_t i = 1; i < g.len; i++) out[n++] = (int32_t)cps[i];
                count++;
            }
            out[countAt] = count;
            written++;
            ghostty_render_state_row_set(h->it, GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY, &no);
        }
        y++;
    }
    out[14] = written;
    GhosttyRenderStateDirty clean = GHOSTTY_RENDER_STATE_DIRTY_FALSE;
    ghostty_render_state_set(h->rs, GHOSTTY_RENDER_STATE_OPT_DIRTY, &clean);
    return (jint)n;
}

// A key press as the program expects it (cursor key mode, Kitty keyboard protocol and so on). text: what the key types, or null.
JNIEXPORT jbyteArray JNICALL Java_app_avs_code_term_Ghostty_key(JNIEnv *env, jclass c, jlong p, jint key, jint mods, jstring text) {
    (void)c;
    H *h = handle(p);
    ghostty_key_encoder_set_from_terminal(h->enc, h->t);
    ghostty_key_event_set_action(h->ev, GHOSTTY_KEY_ACTION_PRESS);
    ghostty_key_event_set_key(h->ev, (GhosttyKey)key);
    ghostty_key_event_set_mods(h->ev, (GhosttyMods)mods);
    ghostty_key_event_set_consumed_mods(h->ev, 0);
    const char *s = text ? (*env)->GetStringUTFChars(env, text, NULL) : NULL;
    GhosttyString u = {.ptr = (const uint8_t *)s, .len = s ? strlen(s) : 0};
    ghostty_key_event_set_utf8(h->ev, u);
    uint32_t unshifted = 0;
    if (s && s[0] && !(s[0] & 0x80)) unshifted = (uint32_t)(s[0] >= 'A' && s[0] <= 'Z' ? s[0] + 32 : s[0]);
    ghostty_key_event_set_unshifted_codepoint(h->ev, unshifted);
    uint8_t buf[128];
    size_t w = 0;
    GhosttyResult r = ghostty_key_encoder_encode(h->enc, h->ev, buf, sizeof buf, &w);
    ghostty_key_event_set_utf8(h->ev, (GhosttyString){0});
    if (s) (*env)->ReleaseStringUTFChars(env, text, s);
    if (r != GHOSTTY_SUCCESS) w = 0;
    jbyteArray a = (*env)->NewByteArray(env, (jsize)w);
    if (w) (*env)->SetByteArrayRegion(env, a, 0, (jsize)w, (const jbyte *)buf);
    return a;
}

// Pasted text framed for the program (bracketed paste when it asked for it, unsafe control bytes made harmless).
JNIEXPORT jbyteArray JNICALL Java_app_avs_code_term_Ghostty_paste(JNIEnv *env, jclass c, jlong p, jbyteArray text) {
    (void)c;
    H *h = handle(p);
    jsize len = (*env)->GetArrayLength(env, text);
    char *data = malloc((size_t)len + 1);
    if (!data) return (*env)->NewByteArray(env, 0);
    (*env)->GetByteArrayRegion(env, text, 0, len, (jbyte *)data);
    bool bracketed = mode_on(h->t, GHOSTTY_MODE_BRACKETED_PASTE);
    size_t need = 0;
    ghostty_paste_encode(data, (size_t)len, bracketed, NULL, 0, &need);
    uint8_t *out = malloc(need ? need : 1);
    size_t w = 0;
    if (out && ghostty_paste_encode(data, (size_t)len, bracketed, out, need, &w) != GHOSTTY_SUCCESS) w = 0;
    jbyteArray a = (*env)->NewByteArray(env, (jsize)w);
    if (w) (*env)->SetByteArrayRegion(env, a, 0, (jsize)w, (const jbyte *)out);
    free(out);
    free(data);
    return a;
}

// Scroll the viewport through scrollback: tag 0 top, 1 bottom, 2 by delta rows (negative = up).
JNIEXPORT void JNICALL Java_app_avs_code_term_Ghostty_scroll(JNIEnv *env, jclass c, jlong p, jint tag, jint delta) {
    (void)env; (void)c;
    GhosttyTerminalScrollViewport s = {.tag = (GhosttyTerminalScrollViewportTag)tag};
    s.value.delta = delta;
    ghostty_terminal_scroll_viewport(handle(p)->t, s);
}

static jbyteArray bytes(JNIEnv *env, const uint8_t *p, size_t n) {
    jbyteArray a = (*env)->NewByteArray(env, (jsize)n);
    if (a && n) (*env)->SetByteArrayRegion(env, a, 0, (jsize)n, (const jbyte *)p);
    return a;
}

// The title the program set (UTF-8), or null. (Bytes, not a jstring: NewStringUTF wants modified UTF-8.)
JNIEXPORT jbyteArray JNICALL Java_app_avs_code_term_Ghostty_title(JNIEnv *env, jclass c, jlong p) {
    (void)c;
    GhosttyString s = {0};
    if (ghostty_terminal_get(handle(p)->t, GHOSTTY_TERMINAL_DATA_TITLE, &s) != GHOSTTY_SUCCESS || !s.len) return NULL;
    return bytes(env, s.ptr, s.len);
}

// Plain text of the screen and scrollback (for copy), unwrapped, UTF-8.
JNIEXPORT jbyteArray JNICALL Java_app_avs_code_term_Ghostty_text(JNIEnv *env, jclass c, jlong p) {
    (void)c;
    GhosttyFormatter f = NULL;
    if (ghostty_formatter_terminal_new(NULL, &f, handle(p)->t) != GHOSTTY_SUCCESS) return NULL;
    bool unwrap = true;
    ghostty_formatter_set(f, GHOSTTY_FORMATTER_OPT_UNWRAP, &unwrap);
    uint8_t *ptr = NULL;
    size_t len = 0;
    jbyteArray r = NULL;
    if (ghostty_formatter_format_alloc(f, NULL, &ptr, &len) == GHOSTTY_SUCCESS) {
        r = bytes(env, ptr, len);
        ghostty_free(NULL, ptr, len);
    }
    ghostty_formatter_free(f);
    return r;
}

// ---- inline inserts: pin a row by the text on it ------------------------------------------------------------------------
// The newest line containing any of the needles (newline-separated bytes; ASCII letters case-insensitive), moved down
// `after` rows, pinned with a tracked reference that follows the content through scrolling, scrollback and reflow.
// 0 if none is on screen or in scrollback.
static int newest_match(GhosttyTerminal t, const uint8_t *needle, size_t n, uint32_t *row) {
    GhosttySearch s = NULL;
    int found = 0;
    if (ghostty_search_new(NULL, &s, t) != GHOSTTY_SUCCESS) return 0;
    GhosttyString str = {.ptr = needle, .len = n};
    ghostty_search_set(s, GHOSTTY_SEARCH_OPT_NEEDLE, &str);
    ghostty_search_run(s);
    GhosttySelectionBuffer b = {0};
    ghostty_search_get(s, GHOSTTY_SEARCH_DATA_MATCHES, &b);              // the count first (len), then the matches
    if (b.len > 0) {
        size_t want = b.len;
        b.ptr = calloc(want, sizeof(GhosttySelection));
        b.cap = want;
        GhosttyPointCoordinate at;
        if (b.ptr && ghostty_search_get(s, GHOSTTY_SEARCH_DATA_MATCHES, &b) == GHOSTTY_SUCCESS && b.len > 0 &&
            ghostty_terminal_point_from_grid_ref(t, &b.ptr[0].end, GHOSTTY_POINT_TAG_SCREEN, &at) == GHOSTTY_SUCCESS) {
            *row = at.y;                                                  // the match's last row (it may wrap)
            found = 1;
        }
        free(b.ptr);
    }
    ghostty_search_free(s);
    return found;
}

JNIEXPORT jlong JNICALL Java_app_avs_code_term_Ghostty_anchor(JNIEnv *env, jclass c, jlong p, jbyteArray needles, jint after) {
    (void)c;
    H *h = handle(p);
    jsize n = (*env)->GetArrayLength(env, needles);
    uint8_t *text = malloc((size_t)n + 1);
    if (!text) return 0;
    (*env)->GetByteArrayRegion(env, needles, 0, n, (jbyte *)text);
    int any = 0;
    uint32_t best = 0;
    for (jsize i = 0, start = 0; i <= n; i++) {
        if (i < n && text[i] != '\n') continue;
        uint32_t row;
        if (i > start && newest_match(h->t, text + start, (size_t)(i - start), &row) && (!any || row > best)) { best = row; any = 1; }
        start = i + 1;
    }
    free(text);
    if (!any) return 0;
    GhosttyTrackedGridRef ref = NULL;
    GhosttyPoint pt = {.tag = GHOSTTY_POINT_TAG_SCREEN};
    pt.value.coordinate.x = 0;
    pt.value.coordinate.y = best + (uint32_t)(after > 0 ? after : 0);
    if (ghostty_terminal_grid_ref_track(h->t, pt, &ref) != GHOSTTY_SUCCESS) {
        pt.value.coordinate.y = best;                                     // the line after it does not exist yet
        ref = NULL;
        if (ghostty_terminal_grid_ref_track(h->t, pt, &ref) != GHOSTTY_SUCCESS) return 0;
    }
    return (jlong)(intptr_t)ref;
}

// The viewport row a pinned line is on now: -1 when it is outside the viewport, -2 when its content is gone (cleared).
JNIEXPORT jint JNICALL Java_app_avs_code_term_Ghostty_anchorRow(JNIEnv *env, jclass c, jlong p, jlong ref) {
    (void)env; (void)c; (void)p;
    GhosttyTrackedGridRef r = (GhosttyTrackedGridRef)(intptr_t)ref;
    if (!r || !ghostty_tracked_grid_ref_has_value(r)) return -2;
    GhosttyPointCoordinate at;
    if (ghostty_tracked_grid_ref_point(r, GHOSTTY_POINT_TAG_VIEWPORT, &at) != GHOSTTY_SUCCESS) return -1;
    return (jint)at.y;
}

JNIEXPORT void JNICALL Java_app_avs_code_term_Ghostty_anchorFree(JNIEnv *env, jclass c, jlong ref) {
    (void)env; (void)c;
    if (ref) ghostty_tracked_grid_ref_free((GhosttyTrackedGridRef)(intptr_t)ref);
}

// Pins a viewport row directly (the fallback when no line matches: the end of the settled output). 0 if out of range.
JNIEXPORT jlong JNICALL Java_app_avs_code_term_Ghostty_anchorAt(JNIEnv *env, jclass c, jlong p, jint row) {
    (void)env; (void)c;
    H *h = handle(p);
    if (row < 0) return 0;
    GhosttyTrackedGridRef ref = NULL;
    GhosttyPoint pt = {.tag = GHOSTTY_POINT_TAG_VIEWPORT};
    pt.value.coordinate.x = 0;
    pt.value.coordinate.y = (uint32_t)row;
    if (ghostty_terminal_grid_ref_track(h->t, pt, &ref) != GHOSTTY_SUCCESS) return 0;
    return (jlong)(intptr_t)ref;
}
