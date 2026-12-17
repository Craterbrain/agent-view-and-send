package app.avs;

import android.app.Activity;
import android.app.AlertDialog;
import android.app.DownloadManager;
import android.content.Intent;
import android.net.Uri;
import android.os.Environment;
import android.view.Gravity;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.net.URLEncoder;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Map;
import java.util.Set;

/**
 * Files and Send, native: what the agent sent (the PC's outbox) with Download, Install for an APK and Delete; what this
 * phone sent (the PC's inbox); and Send at the bottom, in thumb reach. An APK sent with its v4 signature beside it
 * (name.apk.idsig) installs with that signature in the same session, which GrapheneOS requires to update a system app.
 */
final class FilesPane {
    interface Host { String base(); String cookie(); void pick(); void refresh(); }

    private final Activity a;
    private final Ui u;
    private final Host host;
    final View root;
    private final LinearLayout list;
    private JSONArray outbox = new JSONArray(), inbox = new JSONArray();
    private final Map<String, String> installing = new HashMap<>();   // apk name -> progress text

    FilesPane(Activity a, Ui u, Host host) {
        this.a = a; this.u = u; this.host = host;
        LinearLayout box = u.column();
        list = u.column();
        list.setPadding(u.dp(14), u.dp(4), u.dp(14), u.dp(12));
        ScrollView sv = new ScrollView(a);
        sv.addView(list);
        box.addView(sv, new LinearLayout.LayoutParams(-1, 0, 1));
        LinearLayout bottom = u.row();
        bottom.setPadding(u.dp(16), u.dp(8), u.dp(16), u.dp(12));
        bottom.addView(u.button("Send to your PC", true, v -> host.pick()), new LinearLayout.LayoutParams(-1, u.dp(52)));
        box.addView(bottom);
        root = box;
        draw();
    }

    void update(JSONArray out, JSONArray in) {
        String before = outbox.toString() + inbox.toString();
        outbox = out == null ? new JSONArray() : out;
        inbox = in == null ? new JSONArray() : in;
        if (!before.equals(outbox.toString() + inbox.toString())) draw();
    }

    private void draw() {
        list.removeAllViews();
        Set<String> names = new HashSet<>();
        for (int i = 0; i < outbox.length(); i++) names.add(outbox.optJSONObject(i).optString("name"));
        section("From your agent");
        int shown = 0;
        for (int i = 0; i < outbox.length(); i++) {
            JSONObject f = outbox.optJSONObject(i);
            String n = f.optString("name");
            if (n.endsWith(".idsig") && names.contains(n.substring(0, n.length() - 6))) continue;   // goes with its APK
            list.addView(row("outbox", f, names.contains(n + ".idsig")));
            shown++;
        }
        if (shown == 0) list.addView(u.text("Nothing yet. Files your agent sends with  avs send  appear here.", 14, u.mute), u.margins(-1, -2, 4, 4, 4, 8));
        section("Sent from this phone");
        for (int i = 0; i < inbox.length(); i++) list.addView(row("inbox", inbox.optJSONObject(i), false));
        if (inbox.length() == 0) list.addView(u.text("Nothing yet. Send a file with the button below, or share one to AVS from any app.", 14, u.mute), u.margins(-1, -2, 4, 4, 4, 8));
    }

    private void section(String name) {
        TextView t = u.text(name.toUpperCase(), 12, u.acc);
        t.setLetterSpacing(0.06f);
        list.addView(t, u.margins(-1, -2, 4, 16, 4, 6));
    }

    private View row(String box, JSONObject f, boolean signed) {
        String name = f.optString("name");
        LinearLayout r = u.row();
        r.setGravity(Gravity.CENTER_VERTICAL);
        r.setBackground(u.round(u.card, 16));
        r.setPadding(u.dp(14), u.dp(10), u.dp(6), u.dp(10));
        LinearLayout col = u.column();
        TextView t = u.text(name, 15, u.ink);
        t.setMaxLines(2);
        t.setEllipsize(android.text.TextUtils.TruncateAt.MIDDLE);
        col.addView(t);
        long when = f.optLong("created", f.optLong("time"));
        String meta = size(f.optLong("size")) + (when > 0 ? "  ·  " + android.text.format.DateUtils.getRelativeTimeSpanString(when * 1000) : "")
            + (signed ? "  ·  with its v4 signature" : "");
        col.addView(u.text(meta, 12.5f, u.mute), u.margins(-1, -2, 0, 2, 0, 0));
        r.addView(col, Ui.weight(1));
        if ("outbox".equals(box) && name.toLowerCase().endsWith(".apk")) {
            String p = installing.get(name);
            TextView ins = u.text(p == null ? "Install" : p, 14, u.acc);
            ins.setPadding(u.dp(12), u.dp(10), u.dp(12), u.dp(10));
            ins.setEnabled(p == null);
            ins.setOnClickListener(v -> install(name, signed));
            r.addView(ins);
        }
        r.addView(icon(R.drawable.ic_download, "Download", v -> download(box, name)));
        r.addView(icon(R.drawable.ic_delete, "Delete", v -> new AlertDialog.Builder(a).setMessage("Delete " + name + " from the PC?")
            .setPositiveButton("Delete", (d, w) -> delete(box, name, signed)).setNegativeButton("Cancel", null).show()));
        FrameLayout wrap = new FrameLayout(a);
        wrap.setPadding(0, u.dp(4), 0, u.dp(4));
        wrap.addView(r);
        return wrap;
    }

    private ImageView icon(int res, String desc, View.OnClickListener l) {
        ImageView i = new ImageView(a);
        i.setImageResource(res);
        i.setColorFilter(u.mute);
        i.setContentDescription(desc);
        i.setScaleType(ImageView.ScaleType.CENTER);
        i.setOnClickListener(l);
        i.setLayoutParams(new LinearLayout.LayoutParams(u.dp(44), u.dp(44)));
        return i;
    }

    static String size(long n) {
        return n > 1e9 ? String.format("%.1f GB", n / 1e9) : n > 1e6 ? String.format("%.1f MB", n / 1e6) : Math.max(1, Math.round(n / 1e3)) + " KB";
    }

    private String url(String box, String name) {
        try { return host.base() + "/api/files/" + box + "/" + URLEncoder.encode(name, "UTF-8").replace("+", "%20"); }
        catch (Exception e) { return ""; }
    }

    private void download(String box, String name) {
        if (host.base().isEmpty()) { Toast.makeText(a, "Not connected to your PC", Toast.LENGTH_SHORT).show(); return; }
        DownloadManager.Request r = new DownloadManager.Request(Uri.parse(url(box, name)));
        r.addRequestHeader("Cookie", host.cookie());
        r.setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED);
        r.setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, name);
        ((DownloadManager) a.getSystemService(Activity.DOWNLOAD_SERVICE)).enqueue(r);
        Toast.makeText(a, "Downloading " + name + "…", Toast.LENGTH_SHORT).show();
    }

    private void delete(String box, String name, boolean signed) {
        final String b = host.base();
        new Thread(() -> {
            String err = null;
            for (String n : signed ? new String[]{name, name + ".idsig"} : new String[]{name}) {
                try {
                    HttpURLConnection c = (HttpURLConnection) new URL(url(box, n)).openConnection();
                    c.setRequestMethod("DELETE");
                    c.setRequestProperty("Cookie", host.cookie());
                    if (c.getResponseCode() >= 400 && err == null) err = "the PC said " + c.getResponseCode();
                } catch (Exception e) { if (err == null) err = e.getMessage(); }
            }
            final String e = err;
            a.runOnUiThread(() -> { if (e != null) Toast.makeText(a, "Not deleted: " + e, Toast.LENGTH_LONG).show(); host.refresh(); });
        }).start();
    }

    // ---- installing an APK: straight into a package-installer session; the system asks to confirm -------------------------
    private void progress(String name, String text) {
        a.runOnUiThread(() -> { if (text == null) installing.remove(name); else installing.put(name, text); draw(); });
    }

    private HttpURLConnection open(String url, long from) throws java.io.IOException {
        HttpURLConnection c = (HttpURLConnection) new URL(url).openConnection();
        c.setConnectTimeout(15000); c.setReadTimeout(20000);
        c.setRequestProperty("Cookie", host.cookie());
        if (from > 0) c.setRequestProperty("Range", "bytes=" + from + "-");
        return c;
    }

    private void install(String name, boolean signed) {
        if (host.base().isEmpty()) { Toast.makeText(a, "Not connected to your PC", Toast.LENGTH_SHORT).show(); return; }
        if (!a.getPackageManager().canRequestPackageInstalls()) {
            Toast.makeText(a, "Allow AVS to install apps, then tap Install again", Toast.LENGTH_LONG).show();
            a.startActivity(new Intent(android.provider.Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + a.getPackageName())));
            return;
        }
        progress(name, "Downloading…");
        new Thread(() -> {
            android.content.pm.PackageInstaller pi = a.getPackageManager().getPackageInstaller();
            int id = -1;
            try {
                id = pi.createSession(new android.content.pm.PackageInstaller.SessionParams(android.content.pm.PackageInstaller.SessionParams.MODE_FULL_INSTALL));
                try (android.content.pm.PackageInstaller.Session ses = pi.openSession(id)) {
                    write(ses, url("outbox", name), "base.apk", name, true);
                    // The APK's v4 signature, when it came with one: GrapheneOS checks it (fs-verity) before it lets an update
                    // replace a system app, and only an install session that carries it can provide it.
                    if (signed) write(ses, url("outbox", name + ".idsig"), "base.apk.idsig", name, false);
                    progress(name, "Installing…");
                    android.app.PendingIntent done = android.app.PendingIntent.getBroadcast(a, id,
                        new Intent(a, InstallResult.class).setPackage(a.getPackageName()), android.app.PendingIntent.FLAG_MUTABLE | android.app.PendingIntent.FLAG_UPDATE_CURRENT);
                    ses.commit(done.getIntentSender());
                }
                progress(name, null);                                  // the system installer takes over from here
            } catch (Exception e) {
                progress(name, null);
                if (id >= 0) try { pi.abandonSession(id); } catch (Exception ignored) { }
                a.runOnUiThread(() -> Toast.makeText(a, "Could not install: " + e.getMessage(), Toast.LENGTH_LONG).show());
            }
        }).start();
    }

    /** Copies one file from the PC into the session; a dropped connection carries on from where it was (Range). */
    private void write(android.content.pm.PackageInstaller.Session ses, String url, String as, String name, boolean show) throws Exception {
        HttpURLConnection c = open(url, 0);
        if (c.getResponseCode() != 200) throw new java.io.IOException(as + ": HTTP " + c.getResponseCode());
        long total = c.getContentLengthLong(), got = 0;
        try (OutputStream out = ses.openWrite(as, 0, total)) {
            byte[] buf = new byte[1 << 16];
            int shown = -1, fails = 0;
            while (total <= 0 || got < total) {
                try {
                    if (c == null) {
                        c = open(url, got);
                        if (c.getResponseCode() != 206) throw new java.io.IOException("HTTP " + c.getResponseCode());
                    }
                    InputStream in = c.getInputStream();
                    int n;
                    while ((n = in.read(buf)) > 0) {
                        out.write(buf, 0, n); got += n; fails = 0;
                        int pct = total > 0 ? (int) (got * 100 / total) : -1;
                        if (show && pct != shown) { shown = pct; progress(name, pct >= 0 ? "Downloading " + pct + "%" : "Downloading " + (got >> 20) + " MB"); }
                    }
                    if (total <= 0 || got >= total) break;
                    throw new java.io.IOException("connection closed early");
                } catch (java.io.IOException e) {
                    if (c != null) c.disconnect();
                    c = null;
                    if (++fails > 20) throw e;
                    if (show) progress(name, "Reconnecting…");
                    Thread.sleep(Math.min(5000, 500L * fails));
                }
            }
            ses.fsync(out);
        }
    }
}
