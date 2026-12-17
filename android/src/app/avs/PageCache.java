package app.avs;

import android.content.Context;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;

/**
 * The phone's copy of what View has shown: every page, image, stylesheet and script fetched for it, kept so the page still
 * opens when the PC cannot be reached or has dropped it (a Markdown build is scrapped after its idle timeout on the PC).
 *
 * A file is fetched from the PC first; a good answer is stored and used, and when the PC does not answer, or answers that
 * the file is gone, the stored copy is used instead. Entries are keyed by the path without the access token or the PC's
 * address (the home network and the tunnel give the same pages). The cache keeps the most recently used 200 MB.
 */
final class PageCache {
    static final class Page {
        final byte[] body; final String type; final boolean saved;   // saved: from the copy, not from the PC
        Page(byte[] body, String type, boolean saved) { this.body = body; this.type = type; this.saved = saved; }
    }

    private static final long LIMIT = 200L << 20;
    private final File dir;

    PageCache(Context c) {
        dir = new File(c.getCacheDir(), "view");
        dir.mkdirs();
    }

    /** "v/<rest>" or "p/<port>/<rest>" for a View address, without the token and the host; null for anything else. */
    static String key(String url) {
        int i = url.indexOf("/v/");
        int j = url.indexOf("/p/");
        String rest;
        if (i >= 0 && (j < 0 || i < j)) rest = "v/" + after(url.substring(i + 3));
        else if (j >= 0) rest = "p/" + after(url.substring(j + 3));
        else return null;
        int h = rest.indexOf('#');
        return h >= 0 ? rest.substring(0, h) : rest;
    }

    private static String after(String s) { int k = s.indexOf('/'); return k >= 0 ? s.substring(k + 1) : ""; }

    private File file(String key, String ext) {
        try {
            byte[] h = MessageDigest.getInstance("SHA-256").digest(key.getBytes(StandardCharsets.UTF_8));
            StringBuilder sb = new StringBuilder();
            for (int i = 0; i < 16; i++) sb.append(String.format("%02x", h[i]));
            return new File(dir, sb + ext);
        } catch (Exception e) { throw new IllegalStateException(e); }
    }

    /** The PC's answer when it has one, else the saved copy; null when neither. */
    Page get(String url, String cookie) {
        String key = key(url);
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
            c.setConnectTimeout(6000);
            c.setReadTimeout(20000);
            if (cookie != null) c.setRequestProperty("Cookie", cookie);
            int code = c.getResponseCode();
            if (code == 200) {
                byte[] body = readAll(c.getInputStream());
                String type = c.getContentType() == null ? "application/octet-stream" : c.getContentType();
                if (key != null) put(key, body, type);
                return new Page(body, type, false);
            }
            if (code >= 300 && code < 400) return null;                  // let the WebView follow it
        } catch (Exception ignored) { }
        return key == null ? null : saved(key);
    }

    /** The saved copy only. */
    Page saved(String key) {
        File body = file(key, ".body"), meta = file(key, ".type");
        if (!body.isFile()) return null;
        try {
            byte[] b = readAll(new FileInputStream(body));
            String type = meta.isFile() ? new String(readAll(new FileInputStream(meta)), StandardCharsets.UTF_8) : "application/octet-stream";
            body.setLastModified(System.currentTimeMillis());          // recently used
            return new Page(b, type, true);
        } catch (Exception e) { return null; }
    }

    private void put(String key, byte[] body, String type) {
        try {
            File b = file(key, ".body"), t = file(key, ".type");
            File tmp = new File(dir, b.getName() + ".tmp");
            try (FileOutputStream o = new FileOutputStream(tmp)) { o.write(body); }
            if (!tmp.renameTo(b)) return;
            try (FileOutputStream o = new FileOutputStream(t)) { o.write(type.getBytes(StandardCharsets.UTF_8)); }
            trim();
        } catch (Exception ignored) { }
    }

    private long lastTrim;

    private void trim() {
        if (System.currentTimeMillis() - lastTrim < 60000) return;
        lastTrim = System.currentTimeMillis();
        File[] fs = dir.listFiles((d, n) -> n.endsWith(".body"));
        if (fs == null) return;
        long total = 0;
        for (File f : fs) total += f.length();
        if (total <= LIMIT) return;
        java.util.Arrays.sort(fs, (x, y) -> Long.compare(x.lastModified(), y.lastModified()));
        for (File f : fs) {
            if (total <= LIMIT * 3 / 4) break;
            total -= f.length();
            f.delete();
            new File(dir, f.getName().replace(".body", ".type")).delete();
        }
    }

    static byte[] readAll(InputStream in) throws java.io.IOException {
        try (InputStream i = in) {
            ByteArrayOutputStream o = new ByteArrayOutputStream();
            byte[] buf = new byte[1 << 16];
            int n;
            while ((n = i.read(buf)) > 0) o.write(buf, 0, n);
            return o.toByteArray();
        }
    }
}
