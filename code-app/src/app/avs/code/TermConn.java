package app.avs.code;

import android.os.Handler;
import android.os.Looper;

import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

import app.avs.code.term.Ghostty;

/**
 * One terminal session on the PC (native/src/bin/avs/serve/term.rs), mirrored into a libghostty-vt terminal here.
 *
 * The phone keeps `have`: the stream offset it has applied up to. On every (re)connect it says hello with that offset and
 * its size; the PC replays from there, or sends a snapshot if the offset has left its ring. Frames carry offsets, so an
 * overlap is cut and a gap makes the phone reconnect from `have`: it never shows a screen out of step with the PC.
 * Resizes apply only when the stream's resize marks say so, at the same offset as on the PC.
 */
final class TermConn {
    interface Listener {
        void changed();                                  // the terminal has new content: draw on the next frame
        void state(boolean up, String message);          // connected / reconnecting (message says why)
        void ended(int code);                            // the program on the PC exited
        void info(JSONObject session);                   // the PC's description of the session (title, folder, ...)
        void insert(JSONObject insert);                  // something to draw between rows (an image Claude read)
        void sudo(JSONObject message);                   // a sudo password request, its end, or how a reply went (Sudo)
    }

    static final int BYTES = 1, SNAPSHOT = 2, RESIZE = 3;
    private static final int HELD_INPUT = 64 << 10;

    final String id;
    final Object lock = new Object();                    // around every Ghostty call on h
    long h;
    private final Net net;
    private final Listener listener;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final ExecutorService sender = Executors.newSingleThreadExecutor();
    private volatile Ws ws;
    private volatile boolean wanted;
    private volatile boolean up;
    private volatile Thread reader;
    private long have = -1;
    private int cols, rows, cw, ch;                      // the size this phone wants (sent in the hello and on resize)
    private final ByteArrayOutputStream held = new ByteArrayOutputStream();   // typing while disconnected
    private long lastHeard;
    final String build = Ghostty.version();

    TermConn(Net net, String id, int cols, int rows, Listener l) {
        this.net = net;
        this.id = id;
        this.listener = l;
        this.cols = cols;
        this.rows = rows;
        h = Ghostty.create(Math.max(2, cols), Math.max(1, rows));
    }

    boolean connected() { return up; }

    void start() {
        if (wanted) return;
        wanted = true;
        reader = new Thread(this::run, "term-" + id);
        reader.start();
        ui.postDelayed(pinger, 10000);
    }

    void stop() {
        if (!wanted) return;
        wanted = false;
        up = false;
        passwordSocket = null;
        passwordChannel = null;
        ui.removeCallbacks(pinger);
        Ws w = ws;
        if (w != null) sender.execute(w::close);
        Thread t = reader;
        if (t != null) t.interrupt();
    }

    void destroy() {
        stop();
        sender.execute(() -> { synchronized (lock) { if (h != 0) { Ghostty.destroy(h); h = 0; } } });
        sender.shutdown();
    }

    private final Runnable pinger = new Runnable() {
        @Override public void run() {
            if (!wanted) return;
            Ws w = ws;
            if (w != null && up) {
                if (System.currentTimeMillis() - lastHeard > 25000) sender.execute(w::close);   // silent too long: reconnect
                else sendJson(json("t", "ping", "at", System.currentTimeMillis()));
            }
            ui.postDelayed(this, 10000);
        }
    };

    // ---- the connection ----------------------------------------------------------------------------------------------------
    private void run() {
        int wait = 500;
        while (wanted && reader == Thread.currentThread()) {
            Ws w = null;
            try {
                String base = net.find();
                if (base.isEmpty()) throw new java.io.IOException(net.keyChanged ? "This is not your paired PC (its key changed). Pair again." : "Cannot reach your PC");
                javax.net.ssl.SSLSocketFactory pin = net.factoryFor(base);
                w = new Ws(base, "/term-ws/" + id, "avs=" + app.avs.shared.PairedPing.access(net.prefs.getString("token", "")), 15000, pin);
                final Ws current = w;
                final String fp = net.prefs.getString("fp", "");
                SudoChannel offer = null, verified = null;
                // A pinned TLS listener can also forward to a loopback terminal host.
                // Offer end-to-end sealing on every paired HTTPS connection.
                if (base.startsWith("https:") && !fp.isEmpty()) {
                    try { offer = new SudoChannel(); } catch (java.security.GeneralSecurityException ignored) { }
                }
                if (!wanted || reader != Thread.currentThread()) break;
                w.setTimeout(40000);
                ws = w;
                JSONObject hello;
                synchronized (lock) {
                    hello = json("t", "hello", "offset", have, "cols", cols, "rows", rows, "cw", cw, "ch", ch, "build", build);
                }
                if (offer != null) hello.put("sudoKey", offer.hello());
                w.sendText(hello.toString());
                lastHeard = System.currentTimeMillis();
                while (wanted && reader == Thread.currentThread()) {
                    Object m = w.read();
                    if (reader != Thread.currentThread() || !wanted) break;
                    lastHeard = System.currentTimeMillis();
                    if (m instanceof byte[]) {
                        if (!apply((byte[]) m)) break;                     // a gap: reconnect from what we have
                    } else {
                        JSONObject j = new JSONObject((String) m);
                        String t = j.optString("t");
                        if ("welcome".equals(t)) {
                            JSONObject s = j.optJSONObject("session");
                            if (up || ws != current) break;
                            JSONObject proof = j.optJSONObject("sudoChannel");
                            if (offer != null && proof != null) {
                                offer.verify(id, fp, proof.getString("identity"), proof.getString("key"), proof.getString("signature"));
                                verified = offer;
                            }
                            up = true;
                            wait = 500;
                            ui.post(() -> { listener.state(true, ""); if (s != null) listener.info(s); });
                            flushHeld();
                        } else if ("exit".equals(t)) {
                            int code = j.optInt("code");
                            ui.post(() -> listener.ended(code));
                        } else if (t.startsWith("sudo")) {
                            JSONObject event = j;
                            if ("sudo-sealed".equals(t)) {
                                if (verified == null) continue;
                                event = new JSONObject(verified.prompt(j.getString("sealed")));
                                if (!"sudo".equals(event.optString("t"))) continue;
                            } else if ("sudo".equals(t) && verified != null) continue;
                            final JSONObject request = event;
                            final SudoChannel channel = verified;
                            ui.post(() -> {
                                if (ws != current || !up) return;
                                if ("sudo".equals(request.optString("t"))) {
                                    passwordSocket = pin != null || channel != null ? current : null;
                                    passwordChannel = channel;
                                    passwordId = request.optString("id");
                                }
                                listener.sudo(request);
                            });
                        } else if ("insert".equals(t)) {
                            ui.post(() -> listener.insert(j));
                        } else if ("error".equals(t)) {
                            String e = j.optString("error");
                            ui.post(() -> listener.state(true, e));
                        }
                    }
                }
            } catch (Exception e) {
                if (!wanted || reader != Thread.currentThread()) break;
                String why = e.getMessage() == null ? "Disconnected" : e.getMessage();
                if (why.contains("(4404)")) { wanted = false; ui.post(() -> listener.ended(-1)); break; }   // the session is gone
                ui.post(() -> listener.state(false, why));
                net.base = "";                                            // look for the PC again (the tunnel may have moved)
            } finally {
                if (ws == w) {
                    up = false;
                    ws = null;
                    final Ws ended = w;
                    ui.post(() -> {
                        if (passwordSocket == ended) {
                            passwordSocket = null;
                            passwordChannel = null;
                        }
                    });
                }
                if (w != null) w.close();
            }
            if (!wanted) break;
            try { Thread.sleep(wait); } catch (InterruptedException ie) { break; }
            wait = Math.min(wait * 2, 8000);
        }
    }

    /** Applies one frame. False when it starts after what we have (a gap): the caller reconnects. */
    private boolean apply(byte[] m) {
        if (m.length < 9) return true;
        ByteBuffer b = ByteBuffer.wrap(m).order(ByteOrder.BIG_ENDIAN);
        int kind = b.get() & 0xff;
        long off = b.getLong();
        synchronized (lock) {
            if (h == 0) return true;
            if (kind == SNAPSHOT) {
                if (!Ghostty.restore(h, m, 9, m.length - 9)) return false;
                have = off;
            } else if (kind == RESIZE) {
                int c = b.getShort() & 0xffff, r = b.getShort() & 0xffff, w = b.getInt(), hh = b.getInt();
                if (have < 0) have = off;                                 // a fresh replay starts with its size mark
                Ghostty.resize(h, c, r, w, hh);
            } else if (kind == BYTES) {
                if (have < 0) return true;                                // bytes before a size or snapshot: ignore
                if (off > have) return false;
                long skip = have - off;
                int n = m.length - 9;
                if (skip < n) {
                    Ghostty.write(h, m, 9 + (int) skip, n - (int) skip);
                    have = off + n;
                }
            }
        }
        listener.changed();
        return true;
    }

    // ---- input and size ----------------------------------------------------------------------------------------------------
    void input(byte[] b) {
        if (b == null || b.length == 0) return;
        Ws w = ws;
        if (w != null && up) {
            sender.execute(() -> { try { w.sendBinary(b); } catch (Exception e) { hold(b); } });
        } else hold(b);
    }

    private void hold(byte[] b) {
        synchronized (held) { if (held.size() + b.length <= HELD_INPUT) held.write(b, 0, b.length); }
    }

    private void flushHeld() {
        byte[] b;
        synchronized (held) { b = held.toByteArray(); held.reset(); }
        if (b.length > 0) input(b);
    }

    void resize(int c, int r, int cellW, int cellH) {
        if (c == cols && r == rows && cellW == cw && cellH == ch) return;
        cols = c; rows = r; cw = cellW; ch = cellH;
        if (up) sendJson(json("t", "resize", "cols", c, "rows", r, "cw", cellW, "ch", cellH));
    }

    // UI thread only. Bind the reply to the socket and verified prompt that opened the sheet.
    private Ws passwordSocket;
    private SudoChannel passwordChannel;
    private String passwordId;

    boolean encrypted() { return up && passwordSocket != null && passwordSocket == ws; }

    boolean sudoReply(String rid, String password) {
        Ws w = passwordSocket;
        if (!encrypted() || !rid.equals(passwordId)) return false;
        final String m;
        try {
            m = (passwordChannel == null
                ? json("t", "sudo-reply", "id", rid, "password", password)
                : json("t", "sudo-reply", "id", rid, "sealed", passwordChannel.seal(rid, password))).toString();
        } catch (java.security.GeneralSecurityException e) { return false; }
        passwordSocket = null;
        sender.execute(() -> { try { w.sendText(m); } catch (Exception ignored) { } });
        return true;
    }

    void sudoCancel(String rid) { sendJson(json("t", "sudo-reply", "id", rid, "cancel", true)); }

    private void sendJson(JSONObject j) {
        Ws w = ws;
        if (w != null) sender.execute(() -> { try { w.sendText(j.toString()); } catch (Exception ignored) { } });
    }

    static JSONObject json(Object... kv) {
        JSONObject j = new JSONObject();
        try { for (int i = 0; i < kv.length; i += 2) j.put((String) kv[i], kv[i + 1]); } catch (Exception ignored) { }
        return j;
    }
}
