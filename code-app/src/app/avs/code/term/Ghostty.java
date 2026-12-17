package app.avs.code.term;

import java.nio.ByteBuffer;

/**
 * libghostty-vt on the phone (native/jni/avsterm.c, libavsterm.so). A handle is one terminal; it is not thread-safe, so
 * callers hold one lock around every call on a handle. frame() writes what changed into a direct buffer (layout in avsterm.c).
 */
public final class Ghostty {
    static { System.loadLibrary("avsterm"); }

    private Ghostty() { }

    public static final int HDR = 17;
    // header fields
    public static final int H_DIRTY = 1, H_COLS = 2, H_ROWS = 3, H_CURSOR = 4, H_CX = 5, H_CY = 6, H_CSTYLE = 7, H_BG = 8, H_FG = 9,
        H_CCOLOR = 10, H_SB_TOTAL = 11, H_SB_OFFSET = 12, H_SB_LEN = 13, H_NROWS = 14, H_HELD = 15, H_FLAGS = 16;
    // flags()
    public static final int F_ALT = 1, F_MOUSE = 2, F_BRACKETED = 4, F_SGR_MOUSE = 8, F_CURSOR_KEYS = 16;
    // style flags in a cell's attr
    public static final int BOLD = 1, ITALIC = 2, FAINT = 4, BLINK = 8, INVERSE = 16, INVISIBLE = 32, STRIKE = 64, OVERLINE = 128;
    // keys (GhosttyKey)
    public static final int KEY_A = 20, KEY_BACKSPACE = 53, KEY_ENTER = 58, KEY_SPACE = 63, KEY_TAB = 64, KEY_DELETE = 68, KEY_END = 69,
        KEY_HOME = 71, KEY_INSERT = 72, KEY_PAGE_DOWN = 73, KEY_PAGE_UP = 74, KEY_DOWN = 75, KEY_LEFT = 76, KEY_RIGHT = 77, KEY_UP = 78,
        KEY_ESCAPE = 120, KEY_F1 = 121;
    public static final int MOD_SHIFT = 1, MOD_CTRL = 2, MOD_ALT = 4;

    public static native String version();
    public static native long create(int cols, int rows);
    public static native void destroy(long h);
    public static native void write(long h, byte[] b, int off, int len);
    public static native void resize(long h, int cols, int rows, int cw, int ch);
    public static native boolean restore(long h, byte[] b, int off, int len);
    public static native int flags(long h);
    /** Ints written (0: nothing changed, negative: the buffer must hold at least that many ints). */
    public static native int frame(long h, ByteBuffer buf, boolean force);
    public static native byte[] key(long h, int key, int mods, String text);
    public static native byte[] paste(long h, byte[] utf8);
    /** tag 0 top, 1 bottom, 2 by delta rows (negative is up). */
    public static native void scroll(long h, int tag, int delta);
    public static native byte[] title(long h);
    public static native byte[] text(long h);
    /** Pins the newest line containing needle (moved down `after` rows) with a tracked reference; 0 if not found. */
    public static native long anchor(long h, byte[] needle, int after);
    /** The viewport row of a pinned line; -1 outside the viewport, -2 when its content is gone. */
    public static native int anchorRow(long h, long ref);
    public static native void anchorFree(long ref);
    /** Pins a viewport row (the fallback when no line matches); 0 if out of range. */
    public static native long anchorAt(long h, int row);
}
