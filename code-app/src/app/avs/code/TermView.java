package app.avs.code;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Typeface;
import android.text.InputType;
import android.view.Choreographer;
import android.view.GestureDetector;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.ScaleGestureDetector;
import android.view.View;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.IntBuffer;
import java.nio.charset.StandardCharsets;

import app.avs.code.term.Ghostty;

/**
 * Draws a TermConn's libghostty terminal and turns touch and keyboard into input for the PC.
 *
 * Bytes are applied as they arrive (TermConn's thread); drawing happens once per display frame (Choreographer), and only
 * the rows libghostty reports dirty are read back. While a program holds synchronized output (mode 2026) the last full
 * frame stays up (the bridge returns nothing new), so half-drawn screens never show.
 */
final class TermView extends View implements Choreographer.FrameCallback {
    interface Host { void cellSize(int cols, int rows, int cw, int ch); void longPress(); }

    private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG | Paint.SUBPIXEL_TEXT_FLAG);
    private final Paint fill = new Paint();
    private final Typeface regular = Typeface.MONOSPACE, bold = Typeface.create(Typeface.MONOSPACE, Typeface.BOLD);
    private float fontPx;
    private int cw = 1, chh = 1, baseline;
    private TermConn conn;
    private Host host;
    private ByteBuffer buf = ByteBuffer.allocateDirect(1 << 20).order(ByteOrder.nativeOrder());
    private boolean posted, force = true;

    // the model: what is on screen, per row and cell
    private int cols, rows;
    private int[][] cp = new int[0][], fg = new int[0][], bg = new int[0][], attr = new int[0][];
    private String[][] ext = new String[0][];
    private int curFlags, curX = -1, curY = -1, curStyle, sbTotal, sbOffset, sbLen, termFlags;
    final int defaultFg, defaultBg, cursorColor, selectBg;

    // ---- inline inserts (design §5a): drawn between terminal rows, never written into the grid -------------------------
    Net net;
    private static final class Insert {
        String id, sid, needle, name;
        int after, w, h;
        long ref, born, retryUntil, lastTry;
        int row = -1;                                  // viewport row the insert sits under; -1 off screen
        boolean dead, loading;
        android.graphics.Bitmap bmp;
        final android.graphics.RectF box = new android.graphics.RectF();
    }
    private final java.util.List<Insert> inserts = new java.util.ArrayList<>();
    private final Runnable anchorRetry = this::requestFrame;

    void addInsert(org.json.JSONObject j, String sid) {
        String id = j.optString("id");
        for (Insert i : inserts) if (i.id.equals(id)) return;
        Insert i = new Insert();
        i.id = id; i.sid = sid; i.needle = j.optString("needle"); i.name = j.optString("name");
        i.after = j.optInt("after"); i.w = Math.max(1, j.optInt("w")); i.h = Math.max(1, j.optInt("h"));
        i.born = android.os.SystemClock.uptimeMillis();
        i.retryUntil = i.born + 30000;
        inserts.add(i);
        load(i);
        requestFrame();
    }

    /** Frees the pinned lines (before the terminal itself goes). */
    void release() {
        if (conn == null) return;
        synchronized (conn.lock) { for (Insert i : inserts) if (i.ref != 0) { Ghostty.anchorFree(i.ref); i.ref = 0; } }
        inserts.clear();
        removeCallbacks(anchorRetry);
    }

    private void load(Insert i) {
        if (net == null || i.loading || i.bmp != null) return;
        i.loading = true;
        final int want = Math.max(200, getWidth());
        net.pool.execute(() -> {
            android.graphics.Bitmap b = null;
            try {
                byte[] data = net.bytes("/api/term/" + i.sid + "/image/" + i.id);
                android.graphics.BitmapFactory.Options o = new android.graphics.BitmapFactory.Options();
                o.inSampleSize = 1;
                while (i.w / (o.inSampleSize * 2) >= want) o.inSampleSize *= 2;
                b = android.graphics.BitmapFactory.decodeByteArray(data, 0, data.length, o);
            } catch (Exception ignored) { }
            final android.graphics.Bitmap got = b;
            post(() -> { i.loading = false; i.bmp = got; invalidate(); });
        });
    }

    /** Height of an insert's box: known from the image's size before it loads, so nothing moves when it arrives. */
    private int insertHeight(Insert i) {
        float pad = getResources().getDisplayMetrics().density * 6;
        float maxW = getWidth() - 2 * pad, maxH = getHeight() * 0.55f;
        float scale = Math.min(maxW / i.w, maxH / i.h);
        return (int) (i.h * Math.min(scale, 3f * getResources().getDisplayMetrics().density) + 2 * pad);
    }

    private static final long FALLBACK_MS = 5000, SETTLED_MS = 1000;
    private long[] changedAt = new long[0];                // when each viewport row's content last changed

    /**
     * The last row of the output that has settled, for an insert whose line was never found: just above the part at the
     * bottom the program keeps redrawing (a spinner, the input box), past the blank rows between them. -1 while the
     * picture is still moving (scrolled up, or output still streaming over most of the screen).
     */
    private int settledEnd(long now) {
        if (rows == 0 || changedAt.length != rows || sbOffset + sbLen < sbTotal) return -1;
        int live = -1;
        for (int r = 0; r < rows; r++) if (now - changedAt[r] < SETTLED_MS) { live = r; break; }
        int r;
        if (live >= 0) {
            if (live < rows / 3) return -1;                // most of the screen is still changing: wait
            r = live - 1;
        } else {                                           // all quiet: skip the block holding the cursor (the input box)
            r = Math.min(Math.max(curY, 0), rows - 1);
            while (r >= 0 && !blank(r)) r--;
        }
        while (r >= 0 && blank(r)) r--;
        return r;
    }

    /** Pins new inserts (after their lines have settled), re-pins after a snapshot, and reads where each one is now. */
    private boolean updateAnchors() {
        boolean moved = false, waiting = false;
        long now = android.os.SystemClock.uptimeMillis();
        for (Insert i : inserts) {
            if (i.dead) continue;
            if (i.ref != 0) {
                int r = Ghostty.anchorRow(conn.h, i.ref);
                if (r == -2) { Ghostty.anchorFree(i.ref); i.ref = 0; i.retryUntil = now + 3000; r = -1; }
                if (r != i.row) { i.row = r; moved = true; }
            }
            if (i.ref == 0) {
                if (now > i.retryUntil) { i.dead = true; if (i.row != -1) { i.row = -1; moved = true; } continue; }
                // only rows that have settled: the line was drawn a moment ago and the program has moved on
                if (now - i.born >= 400 && now - i.lastTry >= 250) {
                    i.lastTry = now;
                    i.ref = Ghostty.anchor(conn.h, i.needle.getBytes(StandardCharsets.UTF_8), i.after);
                    // no line matched in 5 s (the interface's wording changed?): under the end of the settled output
                    if (i.ref == 0 && now - i.born >= FALLBACK_MS) i.ref = Ghostty.anchorAt(conn.h, settledEnd(now));
                    if (i.ref != 0) { i.row = Ghostty.anchorRow(conn.h, i.ref); moved = true; }
                }
                if (i.ref == 0) waiting = true;
            }
        }
        removeCallbacks(anchorRetry);
        if (waiting) postDelayed(anchorRetry, 260);
        return moved;
    }

    // sticky modifiers from the extra-keys row
    boolean ctrl, alt;
    Runnable modsChanged;

    TermView(Context c, int fgColor, int bgColor, int cursor) {
        super(c);
        defaultFg = fgColor;
        defaultBg = bgColor;
        cursorColor = cursor;
        selectBg = cursor & 0x55ffffff;
        setFocusable(true);
        setFocusableInTouchMode(true);
        applyFont(c.getSharedPreferences("avs-code", 0).getFloat("term-font-dp", 16f));
    }

    void attach(TermConn c, Host h) { conn = c; host = h; force = true; requestFrame(); }

    // ---- sizes -------------------------------------------------------------------------------------------------------------
    /** The person's choice (pinch, or the menu): kept for next time. */
    void setFontSp(float sp) {                  // in dp, like the AVS app's web pages (16 = the Codex tab's text)
        sp = Math.max(7f, Math.min(28f, sp));
        getContext().getSharedPreferences("avs-code", 0).edit().putFloat("term-font-dp", sp).apply();
        applyFont(sp);
    }

    private void applyFont(float sp) {
        sp = Math.max(7f, Math.min(28f, sp));
        fontPx = sp * getResources().getDisplayMetrics().density;
        paint.setTextSize(fontPx);
        paint.setTypeface(regular);
        Paint.FontMetrics fm = paint.getFontMetrics();
        cw = Math.max(1, (int) Math.ceil(paint.measureText("M")));
        chh = Math.max(1, (int) Math.ceil(fm.descent - fm.ascent));
        baseline = (int) Math.ceil(-fm.ascent);
        reportSize();
        invalidate();
    }

    float fontSp() { return fontPx / getResources().getDisplayMetrics().density; }

    @Override protected void onSizeChanged(int w, int h, int ow, int oh) { reportSize(); }

    private final Runnable sizeReport = () -> {
        if (host != null && getWidth() > 0 && getHeight() > 0)
            host.cellSize(Math.max(2, getWidth() / cw), Math.max(1, getHeight() / chh), cw, chh);
    };

    private void reportSize() {                    // debounced: the keyboard sliding in is one resize, not twenty
        removeCallbacks(sizeReport);
        postDelayed(sizeReport, 150);
    }

    int[] wanted() { return new int[]{Math.max(2, getWidth() / cw), Math.max(1, getHeight() / chh), cw, chh}; }

    // ---- frames ------------------------------------------------------------------------------------------------------------
    void requestFrame() {
        if (posted) return;
        posted = true;
        Choreographer.getInstance().postFrameCallback(this);
    }

    /** Called from TermConn's thread when bytes landed. */
    void changedFromAnyThread() { post(this::requestFrame); }

    @Override public void doFrame(long t) {
        posted = false;
        if (conn == null) return;
        int n;
        boolean moved;
        synchronized (conn.lock) {
            if (conn.h == 0) return;
            n = Ghostty.frame(conn.h, buf, force);
            if (n < 0) {
                buf = ByteBuffer.allocateDirect(-n * 4 + 4096).order(ByteOrder.nativeOrder());
                n = Ghostty.frame(conn.h, buf, true);
            }
            moved = !inserts.isEmpty() && updateAnchors();
        }
        if (n > 0) {
            force = false;
            read(buf.asIntBuffer(), n);
        }
        if (n > 0 || moved) invalidate();
    }

    private void read(IntBuffer b, int n) {
        int c = b.get(Ghostty.H_COLS), r = b.get(Ghostty.H_ROWS);
        if (c != cols || r != rows) {
            cols = c; rows = r;
            cp = new int[r][c]; fg = new int[r][c]; bg = new int[r][c]; attr = new int[r][c]; ext = new String[r][c];
            changedAt = new long[r];
        }
        long now = android.os.SystemClock.uptimeMillis();
        curFlags = b.get(Ghostty.H_CURSOR);
        curX = b.get(Ghostty.H_CX);
        curY = b.get(Ghostty.H_CY);
        curStyle = b.get(Ghostty.H_CSTYLE);
        sbTotal = b.get(Ghostty.H_SB_TOTAL);
        sbOffset = b.get(Ghostty.H_SB_OFFSET);
        sbLen = b.get(Ghostty.H_SB_LEN);
        termFlags = b.get(Ghostty.H_FLAGS);
        int nrows = b.get(Ghostty.H_NROWS);
        int p = Ghostty.HDR;
        for (int i = 0; i < nrows && p < n; i++) {
            int y = b.get(p++), count = b.get(p++);
            boolean ok = y >= 0 && y < rows, diff = false;
            for (int x = 0; x < count; x++) {
                int code = b.get(p++), f = b.get(p++), g = b.get(p++), a = b.get(p++);
                int glen = (a >>> 24) & 0xff;
                String e = null;
                if (glen > 1) {
                    StringBuilder sb = new StringBuilder().appendCodePoint(code);
                    for (int k = 1; k < glen; k++) sb.appendCodePoint(b.get(p++));
                    e = sb.toString();
                }
                if (ok && x < cols) {
                    if (cp[y][x] != code || attr[y][x] != a) diff = true;
                    cp[y][x] = code; fg[y][x] = f; bg[y][x] = g; attr[y][x] = a; ext[y][x] = e;
                }
            }
            if (ok) for (int x = count; x < cols; x++) {
                if (cp[y][x] != 0) diff = true;
                cp[y][x] = 0; attr[y][x] = (1 << 19) | (1 << 20); ext[y][x] = null;
            }
            if (ok && diff) changedAt[y] = now;          // rewritten with the same text is not a change
        }
    }

    // ---- drawing -----------------------------------------------------------------------------------------------------------
    private final char[] one = new char[2];

    private int[] rowTop = new int[0], give = new int[0];

    /**
     * Where each row starts. An insert opens a gap under its row; blank rows below it give up their height first (Claude
     * Code leaves blank rows between its output and its input box, a shell below its prompt), and only what is left
     * moves the rows above upward, so the bottom (the live area) never moves.
     */
    private void layoutRows() {
        if (rowTop.length != rows + 1) rowTop = new int[rows + 1];
        if (give.length != rows) give = new int[rows];
        int debt = 0, first = rows;
        for (Insert i : inserts) if (!i.dead && i.row >= 0 && i.row < rows - 1) { debt += insertHeight(i); first = Math.min(first, i.row); }
        // blank rows give up their height from the bottom up, so spacing inside the output stays as it is
        for (int r = rows - 1; r >= 0; r--) {
            give[r] = 0;
            if (debt > 0 && r > first && r != curY && blank(r)) { give[r] = Math.min(debt, chh); debt -= give[r]; }
        }
        int y = -debt;                                      // not enough blank rows: everything moves up by the rest
        for (int r = 0; r < rows; r++) {
            rowTop[r] = y - give[r];
            y += chh - give[r];
            if (r < rows - 1) for (Insert i : inserts) if (!i.dead && i.row == r) {
                int ih = insertHeight(i);
                i.box.set(0, y, getWidth(), y + ih);
                y += ih;
            }
        }
        rowTop[rows] = y;
    }

    private boolean blank(int r) {
        for (int x = 0; x < cols; x++) {
            int c = cp[r][x];
            if ((c != 0 && c != ' ') || (attr[r][x] & (1 << 20)) == 0) return false;
        }
        return true;
    }

    private final Paint label = new Paint(Paint.ANTI_ALIAS_FLAG);

    private void drawInserts(Canvas canvas) {
        float d = getResources().getDisplayMetrics().density, pad = 6 * d;
        for (Insert i : inserts) {
            if (i.dead || i.row < 0 || i.row >= rows - 1 || i.box.bottom < 0) continue;
            android.graphics.RectF r = new android.graphics.RectF(i.box.left + pad, i.box.top + pad, i.box.right - pad, i.box.bottom - pad);
            float w = Math.min(r.width(), r.height() * i.w / i.h);
            r.right = r.left + w;
            fill.setColor(selectBg);
            canvas.drawRoundRect(r, 10 * d, 10 * d, fill);
            if (i.bmp != null) {
                canvas.save();
                android.graphics.Path clip = new android.graphics.Path();
                clip.addRoundRect(r, 10 * d, 10 * d, android.graphics.Path.Direction.CW);
                canvas.clipPath(clip);
                canvas.drawBitmap(i.bmp, null, r, null);
                canvas.restore();
            } else {
                label.setColor(defaultFg);
                label.setTextSize(12 * getResources().getDisplayMetrics().scaledDensity);
                canvas.drawText(i.loading ? "Loading " + i.name + "…" : i.name, r.left + 12 * d, r.top + 24 * d, label);
            }
        }
    }

    @Override protected void onDraw(Canvas canvas) {
        canvas.drawColor(defaultBg);
        layoutRows();
        drawInserts(canvas);
        for (int y = 0; y < rows; y++) {
            int top = rowTop[y];
            if (top + chh < 0) continue;
            if (top > getHeight()) break;
            for (int x = 0; x < cols; x++) {
                int a = attr[y][x];
                boolean inverse = (a & Ghostty.INVERSE) != 0;
                int f = (a & (1 << 19)) != 0 ? defaultFg : 0xff000000 | fg[y][x];
                int g = (a & (1 << 20)) != 0 ? defaultBg : 0xff000000 | bg[y][x];
                if (inverse) { int t = f; f = g; g = t; }
                boolean cursorHere = (curFlags & 3) == 3 && x == curX && y == curY && curStyle != 0 && curStyle != 2 && curStyle != 3;
                if (cursorHere) { g = cursorColor; f = defaultBg; }
                int wide = (a >> 16) & 3;
                int span = wide == 1 ? 2 : 1;
                if (g != defaultBg) { fill.setColor(g); canvas.drawRect(x * cw, top, (x + span) * cw, top + chh, fill); }
                int code = cp[y][x];
                if (code == 0 || code == ' ' || wide == 2 || (a & Ghostty.INVISIBLE) != 0) continue;
                paint.setColor((a & Ghostty.FAINT) != 0 ? (f & 0x00ffffff) | 0x99000000 : f);
                paint.setTypeface((a & Ghostty.BOLD) != 0 ? bold : regular);
                paint.setTextSkewX((a & Ghostty.ITALIC) != 0 ? -0.2f : 0f);
                String e = ext[y][x];
                float px = x * cw;
                if (e == null) code = drawable(code);
                if (e != null) canvas.drawText(e, px, top + baseline, paint);
                else if (code < 0x10000) { one[0] = (char) code; drawGlyph(canvas, one, 1, px, top, span); }
                else { int k = Character.toChars(code, one, 0); drawGlyph(canvas, one, k, px, top, span); }
                int ul = (a >> 8) & 7;
                if (ul != 0) { fill.setColor(paint.getColor()); canvas.drawRect(px, top + chh - Math.max(2, chh / 14), px + span * cw, top + chh - 1, fill); }
                if ((a & Ghostty.STRIKE) != 0) { fill.setColor(paint.getColor()); canvas.drawRect(px, top + chh / 2f, px + span * cw, top + chh / 2f + Math.max(1, chh / 16), fill); }
            }
        }
        // bar, underline and hollow cursors on top
        if ((curFlags & 3) == 3 && curX >= 0 && curY >= 0) {
            fill.setColor(cursorColor);
            float l = curX * cw, t = curY < rowTop.length ? rowTop[curY] : curY * chh;
            if (curStyle == 0) canvas.drawRect(l, t, l + Math.max(2, cw / 6), t + chh, fill);
            else if (curStyle == 2) canvas.drawRect(l, t + chh - Math.max(2, chh / 8), l + cw, t + chh, fill);
            else if (curStyle == 3) { fill.setStyle(Paint.Style.STROKE); fill.setStrokeWidth(2); canvas.drawRect(l + 1, t + 1, l + cw - 1, t + chh - 1, fill); fill.setStyle(Paint.Style.FILL); }
        }
        // where the view is in the scrollback, while looking back
        if (sbTotal > sbLen && sbOffset + sbLen < sbTotal) {
            float h = getHeight(), len = Math.max(h * sbLen / sbTotal, getResources().getDisplayMetrics().density * 24);
            float top = (h - len) * sbOffset / Math.max(1, sbTotal - sbLen);
            fill.setColor(selectBg);
            canvas.drawRect(getWidth() - getResources().getDisplayMetrics().density * 4, top, getWidth(), top + len, fill);
        }
    }

    /** One glyph in its cell(s): squeezed to fit if the font's glyph is wider than the cell (fallback fonts often are). */
    private void drawGlyph(Canvas canvas, char[] c, int n, float x, float top, int span) {
        float w = paint.measureText(c, 0, n), room = span * cw;
        if (w > room * 1.05f) {
            canvas.save();
            canvas.scale(room / w, 1f, x, 0);
            canvas.drawText(c, 0, n, x, top + baseline, paint);
            canvas.restore();
        } else canvas.drawText(c, 0, n, x + (room - w) / 2f * (span == 2 ? 1 : 0), top + baseline, paint);
    }

    /**
     * Symbols the phone draws badly (Claude Code uses several: ⏺ for tool calls, ⎿ for results, ⏵⏵ for modes) are drawn
     * as the nearest plain shape: some are missing from the fonts, and ⏺ ⏸ ⏹ would come out as colour emoji.
     */
    private static final int[][] SUBST = {
        {0x23FA, 0x25CF}, {0x23F5, 0x25B8}, {0x23F4, 0x25C2}, {0x23F6, 0x25B4}, {0x23F7, 0x25BE}, {0x23F8, 0x2016},
        {0x23F9, 0x25A0}, {0x23BF, 0x2514}, {0x23BE, 0x250C}, {0x23B8, 0x2502}, {0x23B9, 0x2502}, {0x23FB, 0x25CB},
        {0x23FC, 0x25CB}, {0x23FD, 0x2502}, {0x2B58, 0x25CB}, {0x23CE, 0x21B5}};
    private final android.util.SparseIntArray glyphs = new android.util.SparseIntArray();   // codepoint -> what to draw
    private final Paint probe = new Paint();

    private int drawable(int code) {
        if (code < 0x2000) return code;
        int i = glyphs.indexOfKey(code);
        if (i >= 0) return glyphs.valueAt(i);
        int use = code;
        for (int[] m : SUBST) if (m[0] == code) { use = m[1]; break; }    // always: the emoji font would draw ⏺ ⏸ ⏹ in colour
        probe.setTypeface(regular);
        if (use == code && !probe.hasGlyph(new String(Character.toChars(code)))) use = 0x25A1;   // a plain square, not tofu
        glyphs.put(code, use);
        return use;
    }

    // ---- touch -------------------------------------------------------------------------------------------------------------
    private float scrollAcc;
    private final GestureDetector gestures = new GestureDetector(getContext(), new GestureDetector.SimpleOnGestureListener() {
        @Override public boolean onDown(MotionEvent e) { scrollAcc = 0; return true; }
        @Override public boolean onSingleTapUp(MotionEvent e) {
            for (Insert i : inserts) if (!i.dead && i.row >= 0 && i.bmp != null && i.box.contains(e.getX(), e.getY())) { showImage(i); return true; }
            showKeyboard();
            return true;
        }
        @Override public void onLongPress(MotionEvent e) { if (host != null) host.longPress(); }
        @Override public boolean onScroll(MotionEvent a, MotionEvent b, float dx, float dy) {
            scrollAcc += dy;
            int lines = (int) (scrollAcc / chh);
            if (lines != 0) { scrollAcc -= lines * chh; scrollLines(lines, (int) (b.getX() / cw), (int) (b.getY() / chh)); }
            return true;
        }
    });
    private final ScaleGestureDetector pinch = new ScaleGestureDetector(getContext(), new ScaleGestureDetector.SimpleOnScaleGestureListener() {
        @Override public boolean onScale(ScaleGestureDetector d) {
            float f = d.getScaleFactor();
            if (Math.abs(f - 1f) > 0.08f) { setFontSp(fontSp() * f); return true; }
            return false;
        }
    });

    @Override public boolean onTouchEvent(MotionEvent e) {
        pinch.onTouchEvent(e);
        if (!pinch.isInProgress()) gestures.onTouchEvent(e);
        return true;
    }

    /** Positive lines: toward newer output. Full-screen programs get wheel events (or arrow keys); a shell scrolls back. */
    private void scrollLines(int lines, int col, int row) {
        if (conn == null) return;
        if ((termFlags & Ghostty.F_MOUSE) != 0) {
            boolean sgr = (termFlags & Ghostty.F_SGR_MOUSE) != 0;
            int button = lines < 0 ? 64 : 65;
            StringBuilder s = new StringBuilder();
            for (int i = 0; i < Math.min(Math.abs(lines), 5); i++) {
                if (sgr) s.append("\033[<").append(button).append(';').append(col + 1).append(';').append(row + 1).append('M');
                else s.append("\033[M").append((char) (32 + button)).append((char) (33 + Math.min(col, 222))).append((char) (33 + Math.min(row, 222)));
            }
            conn.input(s.toString().getBytes(StandardCharsets.ISO_8859_1));
        } else if ((termFlags & Ghostty.F_ALT) != 0) {
            for (int i = 0; i < Math.min(Math.abs(lines), 5); i++) sendKey(lines < 0 ? Ghostty.KEY_UP : Ghostty.KEY_DOWN, 0, false);
        } else {
            synchronized (conn.lock) { if (conn.h != 0) Ghostty.scroll(conn.h, 2, lines); }
            requestFrame();
        }
    }

    private void showImage(Insert i) {
        PhotoView.open(getContext(), i.bmp);
    }

    void showKeyboard() {
        requestFocus();
        InputMethodManager imm = (InputMethodManager) getContext().getSystemService(Context.INPUT_METHOD_SERVICE);
        imm.showSoftInput(this, 0);
    }

    // ---- keys --------------------------------------------------------------------------------------------------------------
    /** A key through libghostty's encoder (so cursor-key mode and the Kitty keyboard protocol are honoured). */
    void sendKey(int key, int mods, boolean useSticky) {
        if (conn == null) return;
        if (useSticky) mods |= stickyMods();
        byte[] b;
        synchronized (conn.lock) { if (conn.h == 0) return; b = Ghostty.key(conn.h, key, mods, null); Ghostty.scroll(conn.h, 1, 0); }
        conn.input(b);
        if (useSticky) clearSticky();
    }

    void sendText(String s) {
        if (conn == null || s.isEmpty()) return;
        int mods = stickyMods();
        if (mods != 0 && s.codePointCount(0, s.length()) == 1) {
            char c = s.charAt(0);
            int key = c >= 'a' && c <= 'z' ? Ghostty.KEY_A + (c - 'a') : c >= 'A' && c <= 'Z' ? Ghostty.KEY_A + (c - 'A') : c == ' ' ? Ghostty.KEY_SPACE : 0;
            byte[] b;
            synchronized (conn.lock) { if (conn.h == 0) return; b = Ghostty.key(conn.h, key, mods, s); Ghostty.scroll(conn.h, 1, 0); }
            if ((b == null || b.length == 0) && (mods & Ghostty.MOD_CTRL) != 0 && c >= '@' && c <= '~') b = new byte[]{(byte) (c & 0x1f)};
            conn.input(b);
            clearSticky();
            return;
        }
        byte[] b = s.replace("\n", "\r").getBytes(StandardCharsets.UTF_8);
        if ((mods & Ghostty.MOD_ALT) != 0) { byte[] e = new byte[b.length + 1]; e[0] = 27; System.arraycopy(b, 0, e, 1, b.length); b = e; }
        synchronized (conn.lock) { if (conn.h != 0) Ghostty.scroll(conn.h, 1, 0); }
        conn.input(b);
        clearSticky();
    }

    void paste(String s) {
        if (conn == null || s == null || s.isEmpty()) return;
        byte[] b;
        synchronized (conn.lock) { if (conn.h == 0) return; b = Ghostty.paste(conn.h, s.getBytes(StandardCharsets.UTF_8)); Ghostty.scroll(conn.h, 1, 0); }
        conn.input(b);
    }

    String allText() {
        if (conn == null) return "";
        byte[] b;
        synchronized (conn.lock) { if (conn.h == 0) return ""; b = Ghostty.text(conn.h); }
        return b == null ? "" : new String(b, StandardCharsets.UTF_8);
    }

    private int stickyMods() { return (ctrl ? Ghostty.MOD_CTRL : 0) | (alt ? Ghostty.MOD_ALT : 0); }

    private void clearSticky() {
        if (ctrl || alt) { ctrl = alt = false; if (modsChanged != null) modsChanged.run(); }
    }

    private static int keyFor(int code) {
        switch (code) {
            case KeyEvent.KEYCODE_ENTER: case KeyEvent.KEYCODE_NUMPAD_ENTER: return Ghostty.KEY_ENTER;
            case KeyEvent.KEYCODE_DEL: return Ghostty.KEY_BACKSPACE;
            case KeyEvent.KEYCODE_FORWARD_DEL: return Ghostty.KEY_DELETE;
            case KeyEvent.KEYCODE_TAB: return Ghostty.KEY_TAB;
            case KeyEvent.KEYCODE_ESCAPE: return Ghostty.KEY_ESCAPE;
            case KeyEvent.KEYCODE_DPAD_UP: return Ghostty.KEY_UP;
            case KeyEvent.KEYCODE_DPAD_DOWN: return Ghostty.KEY_DOWN;
            case KeyEvent.KEYCODE_DPAD_LEFT: return Ghostty.KEY_LEFT;
            case KeyEvent.KEYCODE_DPAD_RIGHT: return Ghostty.KEY_RIGHT;
            case KeyEvent.KEYCODE_MOVE_HOME: return Ghostty.KEY_HOME;
            case KeyEvent.KEYCODE_MOVE_END: return Ghostty.KEY_END;
            case KeyEvent.KEYCODE_PAGE_UP: return Ghostty.KEY_PAGE_UP;
            case KeyEvent.KEYCODE_PAGE_DOWN: return Ghostty.KEY_PAGE_DOWN;
            case KeyEvent.KEYCODE_INSERT: return Ghostty.KEY_INSERT;
            default:
                if (code >= KeyEvent.KEYCODE_F1 && code <= KeyEvent.KEYCODE_F12) return Ghostty.KEY_F1 + (code - KeyEvent.KEYCODE_F1);
                return 0;
        }
    }

    @Override public boolean onKeyDown(int code, KeyEvent e) {
        if (code == KeyEvent.KEYCODE_BACK) return super.onKeyDown(code, e);
        int mods = (e.isShiftPressed() ? Ghostty.MOD_SHIFT : 0) | (e.isCtrlPressed() ? Ghostty.MOD_CTRL : 0) | (e.isAltPressed() ? Ghostty.MOD_ALT : 0);
        int k = keyFor(code);
        if (k != 0) { sendKey(k, mods, true); return true; }
        int u = e.getUnicodeChar(e.getMetaState() & ~(KeyEvent.META_CTRL_MASK | KeyEvent.META_ALT_MASK));
        if (u > 0) {
            if ((mods & (Ghostty.MOD_CTRL | Ghostty.MOD_ALT)) != 0) {
                ctrl |= (mods & Ghostty.MOD_CTRL) != 0;
                alt |= (mods & Ghostty.MOD_ALT) != 0;
            }
            sendText(new String(Character.toChars(u)));
            return true;
        }
        return super.onKeyDown(code, e);
    }

    @Override public boolean onCheckIsTextEditor() { return true; }

    @Override public InputConnection onCreateInputConnection(EditorInfo out) {
        // "visible password": no suggestions or composing, so every key reaches the terminal as it is typed
        out.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
        out.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_ACTION_NONE;
        return new BaseInputConnection(this, false) {
            @Override public boolean commitText(CharSequence t, int pos) { sendText(t.toString()); return true; }
            @Override public boolean setComposingText(CharSequence t, int pos) { return true; }      // shown when committed
            @Override public boolean finishComposingText() { return true; }
            @Override public boolean deleteSurroundingText(int before, int after) {
                for (int i = 0; i < Math.max(1, before); i++) sendKey(Ghostty.KEY_BACKSPACE, 0, false);
                return true;
            }
            @Override public boolean sendKeyEvent(KeyEvent e) {
                if (e.getAction() == KeyEvent.ACTION_DOWN) onKeyDown(e.getKeyCode(), e);
                return true;
            }
        };
    }
}
