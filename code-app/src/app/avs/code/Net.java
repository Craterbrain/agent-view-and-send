package app.avs.code;

import android.content.SharedPreferences;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;

import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Consumer;

/**
 * The AVS server on the PC: paired with the same avs://pair link as the AVS app, found on the home network first and
 * then through the relay (a tunnel address the PC posts to a secret ntfy topic). Requests carry the access token as the
 * AVS cookie. Events come as one long response (/api/cc/events, "data: {json}" lines), read on its own thread.
 */
final class Net {
    interface Events { void on(JSONObject e); void connected(boolean up, String why); }

    final SharedPreferences prefs;
    final Handler ui = new Handler(Looper.getMainLooper());
    final ExecutorService pool = Executors.newFixedThreadPool(4);
    volatile String base = "";
    private volatile Thread stream;
    private volatile boolean wanted;
    private volatile HttpURLConnection live;
    private volatile Ws events;
    private volatile int generation;                                         // a reader from before a pause must stay silent

    Net(SharedPreferences prefs) { this.prefs = prefs; }

    /** InputStream.readAllBytes() is Android 13+; the app runs from Android 8. */
    static byte[] readAll(InputStream in) throws java.io.IOException {
        java.io.ByteArrayOutputStream o = new java.io.ByteArrayOutputStream();
        byte[] buf = new byte[1 << 14];
        int n;
        while ((n = in.read(buf)) > 0) o.write(buf, 0, n);
        return o.toByteArray();
    }

    boolean paired() { return !app.avs.shared.PairedPing.access(prefs.getString("token", "")).isEmpty(); }

    boolean pair(String link) {
        Uri u;
        try { u = Uri.parse(link.trim()); } catch (Exception e) { return false; }
        if (!"avs".equals(u.getScheme())) return false;
        String seed = u.getQueryParameter("seed");
        String credential = u.getQueryParameter("token");
        if (seed != null && seed.matches("[A-Za-z0-9_-]{43}")) credential = "seed:" + seed;
        else if (seed != null || credential == null || credential.isEmpty() || credential.startsWith("seed:")) return false;
        prefs.edit().putString("token", credential).putString("lan", nz(u.getQueryParameter("lan")))
            .putString("lans", nz(u.getQueryParameter("lans"))).putString("fp", nz(u.getQueryParameter("fp")))
            .putString("topic", nz(u.getQueryParameter("topic"))).putString("ntfy", nz(u.getQueryParameter("ntfy"))).apply();
        base = "";
        keyChanged = false;
        return true;
    }

    // ---- the encrypted home-network connection (design §6b) ----------------------------------------------------------------
    /** True when the PC answered on its encrypted address with a key other than the paired one: pairing again is needed. */
    volatile boolean keyChanged;
    private javax.net.ssl.SSLSocketFactory pinnedFactory;
    private String pinnedFor = "";

    /** Paired with a PC key (a newer pairing link): home-network traffic goes only over TLS to that key, never plain http. */
    boolean encrypted() { return !prefs.getString("fp", "").isEmpty() && !prefs.getString("lans", "").isEmpty(); }

    /** The home-network address to use: the pinned https one, or (an older pairing) the plain one. */
    private String lanAddress() { return encrypted() ? prefs.getString("lans", "") : prefs.getString("lan", ""); }

    /**
     * A socket factory that accepts exactly the paired PC's key (SHA-256 of its public key, as the pairing link has it) and
     * nothing else, for addresses on the home network; null for anything else (the tunnel uses normal certificate checks).
     */
    synchronized javax.net.ssl.SSLSocketFactory factoryFor(String url) {
        if (!encrypted() || !url.startsWith(prefs.getString("lans", ""))) return null;
        final String fp = prefs.getString("fp", "");
        if (pinnedFactory != null && pinnedFor.equals(fp)) return pinnedFactory;
        javax.net.ssl.X509TrustManager tm = new javax.net.ssl.X509TrustManager() {
            @Override public void checkClientTrusted(java.security.cert.X509Certificate[] c, String a) throws java.security.cert.CertificateException {
                throw new java.security.cert.CertificateException("no client certificates");
            }
            @Override public void checkServerTrusted(java.security.cert.X509Certificate[] c, String a) throws java.security.cert.CertificateException {
                String got = "";
                try {
                    byte[] h = java.security.MessageDigest.getInstance("SHA-256").digest(c[0].getPublicKey().getEncoded());
                    got = android.util.Base64.encodeToString(h, android.util.Base64.URL_SAFE | android.util.Base64.NO_PADDING | android.util.Base64.NO_WRAP);
                } catch (Exception ignored) { }
                if (c.length == 0 || !java.security.MessageDigest.isEqual(got.getBytes(), fp.getBytes())) {
                    keyChanged = true;
                    throw new java.security.cert.CertificateException("This is not your paired PC (its key changed). Pair again.");
                }
                keyChanged = false;
            }
            @Override public java.security.cert.X509Certificate[] getAcceptedIssuers() { return new java.security.cert.X509Certificate[0]; }
        };
        try {
            javax.net.ssl.SSLContext ctx = javax.net.ssl.SSLContext.getInstance("TLS");
            ctx.init(null, new javax.net.ssl.TrustManager[]{tm}, new java.security.SecureRandom());
            pinnedFactory = ctx.getSocketFactory();
            pinnedFor = fp;
        } catch (Exception e) { throw new IllegalStateException(e); }
        return pinnedFactory;
    }

    /** Opens a connection, pinned to the PC's key when it is the encrypted home-network address. */
    private HttpURLConnection connect(String url) throws java.io.IOException {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        javax.net.ssl.SSLSocketFactory f = factoryFor(url);
        if (f != null && c instanceof javax.net.ssl.HttpsURLConnection) {
            javax.net.ssl.HttpsURLConnection h = (javax.net.ssl.HttpsURLConnection) c;
            h.setSSLSocketFactory(f);
            h.setHostnameVerifier((host, session) -> true);              // the key itself is checked; the address may change
        }
        return c;
    }

    void forget() { prefs.edit().clear().apply(); base = ""; stop(); }

    private static String nz(String s) { return s == null ? "" : s; }

    // ---- finding the PC ----------------------------------------------------------------------------------------------------
    /** Blocking: the address that answers, or "" (also remembered in base). */
    String find() {
        String b = base;
        if (!b.isEmpty() && ping(b, 4000)) return b;
        String lan = lanAddress();
        String found = "";
        if (!lan.isEmpty() && ping(lan, 1500)) found = lan;
        if (found.isEmpty() && keyChanged) { base = ""; return ""; }     // something else answered with the PC's address: stop
        if (found.isEmpty()) {
            String relay = latestRelay();
            if (!relay.isEmpty() && ping(relay, 8000)) found = relay;
        }
        base = found;
        return found;
    }

    private boolean ping(String url, int ms) {
        try {
            HttpURLConnection c = connect(url + "/api/ping");
            return app.avs.shared.PairedPing.check(c, app.avs.shared.PairedPing.access(prefs.getString("token", "")), ms);
        } catch (Exception e) { return false; }
    }

    private String latestRelay() {
        String ntfy = prefs.getString("ntfy", ""), topic = prefs.getString("topic", "");
        if (ntfy.isEmpty() || topic.isEmpty()) return "";
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(ntfy + "/" + topic + "/json?poll=1&since=12h").openConnection();
            c.setConnectTimeout(8000); c.setReadTimeout(8000);
            String last = "";
            try (InputStream in = c.getInputStream()) {
                for (String line : new String(readAll(in)).split("\n")) {
                    java.util.regex.Matcher m = java.util.regex.Pattern.compile("\"message\":\"(https://[a-z0-9-]+\\.trycloudflare\\.com)\"").matcher(line);
                    if (m.find()) last = m.group(1);
                }
            }
            return last;
        } catch (Exception e) { return ""; }
    }

    // ---- requests ----------------------------------------------------------------------------------------------------------
    private HttpURLConnection open(String path, int readMs) throws java.io.IOException {
        String b = base.isEmpty() ? find() : base;
        if (b.isEmpty()) throw new java.io.IOException(keyChanged ? "This is not your paired PC (its key changed). Pair again." : "Cannot reach your PC");
        HttpURLConnection c = connect(b + path);
        c.setConnectTimeout(8000);
        c.setReadTimeout(readMs);
        c.setRequestProperty("Cookie", "avs=" + app.avs.shared.PairedPing.access(prefs.getString("token", "")));
        return c;
    }

    /** Blocking JSON request; throws with the server's message on an error status. */
    JSONObject call(String method, String path, JSONObject body) throws Exception {
        HttpURLConnection c = open(path, path.startsWith("/api/cc/send") ? 90000 : 30000);   // typing into a session takes a while
        c.setRequestMethod(method);
        if (body != null) {
            c.setDoOutput(true);
            c.setRequestProperty("Content-Type", "application/json");
            try (OutputStream o = c.getOutputStream()) { o.write(body.toString().getBytes(StandardCharsets.UTF_8)); }
        }
        int code = c.getResponseCode();
        InputStream in = code < 400 ? c.getInputStream() : c.getErrorStream();
        String text = in == null ? "" : new String(readAll(in), StandardCharsets.UTF_8);
        if (code >= 400) {
            String msg = text;
            try { msg = new JSONObject(text).optString("detail", text); } catch (Exception ignored) { }
            if (code == 401) msg = "This phone is not paired with the PC any more. Pair again.";
            throw new Exception(msg.isEmpty() ? "Error " + code : msg);
        }
        return text.isEmpty() ? new JSONObject() : new JSONObject(text);
    }

    /** Blocking GET of raw bytes (an image an insert shows). */
    byte[] bytes(String path) throws Exception {
        HttpURLConnection c = open(path, 60000);
        if (c.getResponseCode() != 200) throw new java.io.IOException("Error " + c.getResponseCode());
        try (InputStream in = c.getInputStream()) { return readAll(in); }
    }

    /** Runs a request off the main thread; the result (or the error) comes back on it. */
    void async(String method, String path, JSONObject body, Consumer<JSONObject> ok, Consumer<String> fail) {
        pool.execute(() -> {
            try {
                JSONObject r = call(method, path, body);
                if (ok != null) ui.post(() -> ok.accept(r));
            } catch (Exception e) {
                String m = e.getMessage() == null ? e.toString() : e.getMessage();
                if (fail != null) ui.post(() -> fail.accept(m));
            }
        });
    }

    /**
     * Blocking: sends one file (a photo, a document) to the PC's AVS inbox (POST /api/upload, multipart, streamed so a large
     * file is never held in memory) and returns where it was saved on the PC.
     */
    String upload(android.content.ContentResolver cr, Uri uri, String name) throws Exception {
        return upload(name, cr.getType(uri), out -> {
            try (InputStream in = cr.openInputStream(uri)) {
                byte[] buf = new byte[1 << 16];
                int n;
                while ((n = in.read(buf)) > 0) out.write(buf, 0, n);
            }
        });
    }

    String uploadPhoto(android.graphics.Bitmap photo, String name) throws Exception {
        return upload(name, "image/png", out -> {
            if (!photo.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, out))
                throw new java.io.IOException("Image encoding failed");
        });
    }

    private interface UploadBody { void write(OutputStream out) throws Exception; }

    private String upload(String name, String type, UploadBody body) throws Exception {
        HttpURLConnection c = open("/api/cc/upload", 120000);          // AVS Code's own inbox, which cleans itself
        String boundary = "avscode" + System.nanoTime();
        c.setRequestMethod("POST");
        c.setDoOutput(true);
        c.setChunkedStreamingMode(1 << 16);
        c.setRequestProperty("Content-Type", "multipart/form-data; boundary=" + boundary);
        String head = "--" + boundary + "\r\nContent-Disposition: form-data; name=\"files\"; filename=\"" + name.replaceAll("[\"\\r\\n\\\\]", "_")
            + "\"\r\nContent-Type: " + (type == null ? "application/octet-stream" : type) + "\r\n\r\n";
        try (OutputStream o = c.getOutputStream()) {
            o.write(head.getBytes(StandardCharsets.UTF_8));
            body.write(o);
            o.write(("\r\n--" + boundary + "--\r\n").getBytes(StandardCharsets.UTF_8));
        }
        int code = c.getResponseCode();
        InputStream in = code < 400 ? c.getInputStream() : c.getErrorStream();
        String text = in == null ? "" : new String(readAll(in), StandardCharsets.UTF_8);
        if (code >= 400) {
            String msg = text;
            try { msg = new JSONObject(text).optString("detail", text); } catch (Exception ignored) { }
            throw new Exception(msg.isEmpty() ? "Upload failed (" + code + ")" : msg);
        }
        return new JSONObject(text).getJSONArray("paths").getString(0);
    }

    // ---- the event stream --------------------------------------------------------------------------------------------------
    private boolean remoteEvents(Events sink, int gen) throws Exception {
        String b = base.isEmpty() ? find() : base;
        if (!b.startsWith("https:") || factoryFor(b) != null) return false;
        Ws socket;
        try {
            socket = new Ws(b, "/cc-ws", "avs=" + app.avs.shared.PairedPing.access(prefs.getString("token", "")), 15000, null);
        } catch (java.io.IOException e) {
            // Older daemons have only the HTTP event stream.
            if (String.valueOf(e.getMessage()).matches(".*HTTP/1[.]1 (403|404) .*")) return false;
            throw e;
        }
        try {
            if (!wanted || gen != generation) return true;
            events = socket;
            socket.setTimeout(40000);
            ui.post(() -> { if (gen == generation) sink.connected(true, ""); });
            while (wanted && gen == generation) {
                JSONObject event = new JSONObject((String) socket.read());
                ui.post(() -> { if (gen == generation) sink.on(event); });
            }
            return true;
        } finally {
            socket.close();
            if (events == socket) events = null;
        }
    }

    /** Direct connections use SSE. Relay connections use one WebSocket frame per event. */
    void start(Events sink) {
        wanted = true;
        if (stream != null && stream.isAlive()) return;
        final int gen = ++generation;
        stream = new Thread(() -> {
            int wait = 1000;
            while (wanted && gen == generation) {
                try {
                    if (remoteEvents(sink, gen)) break;
                    HttpURLConnection old = live;
                    if (old != null) old.disconnect();                    // never two connections from this app
                    HttpURLConnection c = open("/api/cc/events", 45000);   // a ping comes every 15 s
                    live = c;
                    if (!wanted || gen != generation) { c.disconnect(); break; }
                    if (c.getResponseCode() != 200) throw new java.io.IOException("Error " + c.getResponseCode());
                    ui.post(() -> { if (gen == generation) sink.connected(true, ""); });
                    wait = 1000;
                    BufferedReader r = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));
                    String line;
                    while (wanted && gen == generation && (line = r.readLine()) != null) {
                        if (!line.startsWith("data: ")) continue;
                        final JSONObject e = new JSONObject(line.substring(6));
                        ui.post(() -> { if (gen == generation) sink.on(e); });
                    }
                    if (wanted && gen == generation) throw new java.io.EOFException("Disconnected");
                } catch (Exception e) {
                    if (!wanted || gen != generation) break;
                    final String why = e.getMessage() == null ? "Disconnected" : e.getMessage();
                    ui.post(() -> { if (gen == generation) sink.connected(false, why); });
                    base = "";                                            // the next attempt looks for the PC again
                }
                try { Thread.sleep(wait); } catch (InterruptedException ie) { break; }
                wait = Math.min(wait * 2, 15000);
            }
        }, "events");
        stream.start();
    }

    void stop() {
        wanted = false;
        generation++;
        Ws socket = events;
        if (socket != null) new Thread(socket::close).start();
        HttpURLConnection c = live;
        if (c != null) new Thread(c::disconnect).start();                    // not the pool: uploads may fill it
        Thread t = stream;
        if (t != null) t.interrupt();
        stream = null;
    }
}
