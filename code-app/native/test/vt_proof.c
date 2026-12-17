// AVS Code terminal, milestone 1: proves libghostty-vt works the same on the PC and on Android.
//   vt_proof red-hi                 writes "\e[31mhi\e[0m", reads a red "hi" back from the render state
//   vt_proof make-snapshot FILE     feeds a sample session, writes a snapshot to FILE, prints the screen signature
//   vt_proof check-snapshot FILE    restores FILE, prints the screen signature (must match make-snapshot's)
// The signature hashes every visible cell's text, resolved colours and style flags, so equal signatures mean the
// restored terminal shows exactly what the original did.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <ghostty/vt.h>

#define CHECK(x) do { GhosttyResult r_ = (x); if (r_ != GHOSTTY_SUCCESS) { \
    fprintf(stderr, "FAIL %s -> %d (line %d)\n", #x, (int)r_, __LINE__); exit(2); } } while (0)

static GhosttyColorRgb resolve(GhosttyStyleColor c, const GhosttyRenderStateColors *cs, GhosttyColorRgb dflt) {
    if (c.tag == GHOSTTY_STYLE_COLOR_RGB) return c.value.rgb;
    if (c.tag == GHOSTTY_STYLE_COLOR_PALETTE) return cs->palette[c.value.palette];
    return dflt;
}

// FNV-1a over the visible screen: text, fg, bg, flags, plus the cursor position.
static uint64_t signature(GhosttyTerminal t, int verbose) {
    GhosttyRenderState rs = NULL;
    CHECK(ghostty_render_state_new(NULL, &rs));
    CHECK(ghostty_render_state_update(rs, t));
    GhosttyRenderStateColors cs = GHOSTTY_INIT_SIZED(GhosttyRenderStateColors);
    CHECK(ghostty_render_state_get(rs, GHOSTTY_RENDER_STATE_DATA_COLORS, &cs));
    GhosttyRenderStateCursor cur = GHOSTTY_INIT_SIZED(GhosttyRenderStateCursor);
    CHECK(ghostty_render_state_get(rs, GHOSTTY_RENDER_STATE_DATA_CURSOR, &cur));
    GhosttyRenderStateRowIterator it = NULL;
    CHECK(ghostty_render_state_row_iterator_new(NULL, &it));
    CHECK(ghostty_render_state_get(rs, GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &it));
    GhosttyRenderStateRowCells cells = NULL;
    CHECK(ghostty_render_state_row_cells_new(NULL, &cells));
    uint64_t h = 1469598103934665603ULL;
#define MIX(v) do { uint64_t v_ = (uint64_t)(v); for (int i_ = 0; i_ < 8; i_++) { h ^= (v_ >> (8 * i_)) & 0xff; h *= 1099511628211ULL; } } while (0)
    int row = 0;
    while (ghostty_render_state_row_iterator_next(it)) {
        CHECK(ghostty_render_state_row_get(it, GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &cells));
        if (verbose) printf("  %2d|", row);
        while (ghostty_render_state_row_cells_next(cells)) {
            uint32_t n = 0, cp[16];
            ghostty_render_state_row_cells_get(cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN, &n);
            GhosttyStyle st;
            ghostty_render_state_row_cells_get(cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &st);
            GhosttyColorRgb fg = resolve(st.fg_color, &cs, cs.foreground), bg = resolve(st.bg_color, &cs, cs.background);
            if (n) {
                GhosttyCodepointBuffer g = {.ptr = cp, .cap = 16};
                ghostty_render_state_row_cells_get(cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF, &g);
                for (size_t i = 0; i < g.len && i < g.cap; i++) MIX(cp[i]);
                if (verbose) putchar(cp[0] < 128 ? (int)cp[0] : '?');
            } else {
                MIX(0x20);
                if (verbose) putchar(' ');
            }
            MIX((fg.r << 16) | (fg.g << 8) | fg.b);
            MIX((bg.r << 16) | (bg.g << 8) | bg.b);
            MIX(st.flags);
        }
        if (verbose) printf("|\n");
        row++;
    }
    MIX(cur.viewport_has_value ? (cur.viewport_x << 16 | cur.viewport_y) : 0xffffffff);
    ghostty_render_state_row_cells_free(cells);
    ghostty_render_state_row_iterator_free(it);
    ghostty_render_state_free(rs);
    return h;
}

static void sample_session(GhosttyTerminal t) {
    // Scrollback, 16 colours, 256 colours, true colour, bold/italic/underline, a cursor move and an overwrite.
    for (int i = 0; i < 60; i++) {
        char line[96];
        snprintf(line, sizeof line, "\033[3%dmline %02d\033[0m \033[38;5;%dmpalette\033[0m \033[38;2;%d;128;64mtrue\033[0m\r\n",
                 i % 8, i, 16 + i, i * 4);
        ghostty_terminal_vt_write(t, (const uint8_t *)line, strlen(line));
    }
    const char *tail = "\033[1mbold\033[0m \033[3mitalic\033[0m \033[4munder\033[0m\r\n"
                       "\033[5;10H\033[41;97mOVER\033[0m\033[24;1Hprompt> ";
    ghostty_terminal_vt_write(t, (const uint8_t *)tail, strlen(tail));
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: vt_proof red-hi | make-snapshot FILE | check-snapshot FILE\n"); return 1; }
    if (!strcmp(argv[1], "red-hi")) {
        GhosttyTerminal t = NULL;
        CHECK(ghostty_terminal_new(NULL, &t, 20, 3));
        const char *s = "\033[31mhi\033[0m";
        ghostty_terminal_vt_write(t, (const uint8_t *)s, strlen(s));
        GhosttyRenderState rs = NULL;
        CHECK(ghostty_render_state_new(NULL, &rs));
        CHECK(ghostty_render_state_update(rs, t));
        GhosttyRenderStateColors cs = GHOSTTY_INIT_SIZED(GhosttyRenderStateColors);
        CHECK(ghostty_render_state_get(rs, GHOSTTY_RENDER_STATE_DATA_COLORS, &cs));
        GhosttyRenderStateRowIterator it = NULL;
        CHECK(ghostty_render_state_row_iterator_new(NULL, &it));
        CHECK(ghostty_render_state_get(rs, GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR, &it));
        GhosttyRenderStateRowCells cells = NULL;
        CHECK(ghostty_render_state_row_cells_new(NULL, &cells));
        if (!ghostty_render_state_row_iterator_next(it)) { puts("FAIL no row"); return 2; }
        CHECK(ghostty_render_state_row_get(it, GHOSTTY_RENDER_STATE_ROW_DATA_CELLS, &cells));
        char text[3] = {0};
        int red = 1;
        GhosttyColorRgb want = cs.palette[1];
        for (int i = 0; i < 2 && ghostty_render_state_row_cells_next(cells); i++) {
            uint32_t cp[4];
            GhosttyCodepointBuffer g = {.ptr = cp, .cap = 4};
            ghostty_render_state_row_cells_get(cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF, &g);
            text[i] = g.len ? (char)cp[0] : '?';
            GhosttyStyle st;
            ghostty_render_state_row_cells_get(cells, GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE, &st);
            GhosttyColorRgb fg = resolve(st.fg_color, &cs, cs.foreground);
            red &= fg.r == want.r && fg.g == want.g && fg.b == want.b;
        }
        int ok = !strcmp(text, "hi") && red;
        printf("%s red-hi: text=\"%s\" fg=palette red #%02x%02x%02x: %s\n", ok ? "PASS" : "FAIL", text,
               want.r, want.g, want.b, red ? "yes" : "no");
        return ok ? 0 : 2;
    }
    if (!strcmp(argv[1], "make-snapshot") && argc > 2) {
        GhosttyTerminal t = NULL;
        CHECK(ghostty_terminal_new(NULL, &t, 80, 24));
        sample_session(t);
        uint8_t *buf = NULL;
        size_t len = 0;
        CHECK(ghostty_snapshot_encode_alloc(t, NULL, &buf, &len));
        FILE *f = fopen(argv[2], "wb");
        if (!f || fwrite(buf, 1, len, f) != len) { perror(argv[2]); return 2; }
        fclose(f);
        printf("snapshot %zu bytes, signature %016llx\n", len, (unsigned long long)signature(t, getenv("VERBOSE") != NULL));
        ghostty_free(NULL, buf, len);
        ghostty_terminal_free(t);
        return 0;
    }
    if (!strcmp(argv[1], "check-snapshot") && argc > 2) {
        FILE *f = fopen(argv[2], "rb");
        if (!f) { perror(argv[2]); return 2; }
        fseek(f, 0, SEEK_END);
        long len = ftell(f);
        fseek(f, 0, SEEK_SET);
        uint8_t *buf = malloc(len);
        if (fread(buf, 1, len, f) != (size_t)len) { perror("read"); return 2; }
        fclose(f);
        GhosttySnapshotDecoder d = NULL;
        CHECK(ghostty_snapshot_decoder_new_buf(NULL, &d, buf, len));
        GhosttyTerminal t = NULL;
        CHECK(ghostty_snapshot_decoder_decode(d, &t));
        ghostty_snapshot_decoder_free(d);
        printf("restored %ld bytes, signature %016llx\n", len, (unsigned long long)signature(t, getenv("VERBOSE") != NULL));
        ghostty_terminal_free(t);
        free(buf);
        return 0;
    }
    fprintf(stderr, "unknown command\n");
    return 1;
}
