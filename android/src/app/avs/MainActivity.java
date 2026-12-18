package app.avs;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.view.Gravity;
import android.view.View;
import android.view.Window;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONObject;

import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;

/**
 * AVS: View and Send, native. Pairs once (the link from `avs pair`), finds the PC at home or through the relay (a tunnel
 * address the PC posts to a secret ntfy topic), and has two places, in thumb reach at the bottom: View, what the agent
 * shows (ViewPane: native image, PDF and text views, web pages and the Markdown reader in a WebView, all kept on the
 * phone so they still open when the PC is away), and Files, what the agent sent and what this phone sent (FilesPane,
 * with Install for APKs, system apps included). Files shared to AVS from any app go to the PC's inbox.
 *
 * Chats (Claude Code, Codex) live in AVS Code now; this app only views and sends.
 */
public class MainActivity extends Activity implements ViewPane.Host, FilesPane.Host {
    private SharedPreferences prefs;
    private Ui u;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private String base = "", appVersion = "", openUrl = "";
    private boolean resolving;
    private PageCache cache;
    private ViewPane viewPane;
    private FilesPane filesPane;
    private FrameLayout stage;
    private LinearLayout pairView, mainView;
    private TextView title, pos, status, navView, navFiles;
    private ImageView burger;
    private View dotView, dotFiles;
    private String tab = "view", pendingTab = "";
    private long seenRev = -1;
    private String seenFiles = null;
    private static final int PICK = 7;

    @Override protected void onCreate(Bundle b) {
        super.onCreate(b);
        requestWindowFeature(Window.FEATURE_NO_TITLE);
        try { appVersion = getPackageManager().getPackageInfo(getPackageName(), 0).versionName; } catch (PackageManager.NameNotFoundException ignored) { }
        prefs = getSharedPreferences("avs", MODE_PRIVATE);
        u = new Ui(this);
        cache = new PageCache(this);
        getWindow().setStatusBarColor(u.bg);
        getWindow().setNavigationBarColor(u.bg);
        if (!u.dark) getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR);
        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(u.bg);
        root.setFitsSystemWindows(true);
        pairView = pairingScreen();
        mainView = mainScreen();
        root.addView(mainView, new FrameLayout.LayoutParams(-1, -1));
        root.addView(pairView, new FrameLayout.LayoutParams(-1, -1));
        setContentView(root);
        handle(getIntent());
    }

    // ---- the main screen: a bar, the stage, View / Files at the bottom -----------------------------------------------------
    private LinearLayout mainScreen() {
        LinearLayout box = u.column();
        LinearLayout bar = u.row();
        bar.setGravity(Gravity.CENTER_VERTICAL);
        bar.setPadding(u.dp(4), u.dp(4), u.dp(4), u.dp(4));
        burger = icon(R.drawable.ic_menu, "Contents", v -> viewPane.toggleContents());
        burger.setVisibility(View.GONE);
        bar.addView(burger, new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        LinearLayout titles = u.column();
        titles.setPadding(u.dp(12), 0, 0, 0);
        title = u.bold(u.text("AVS", 19, u.ink));
        title.setSingleLine(true);
        title.setEllipsize(android.text.TextUtils.TruncateAt.END);
        pos = u.text("", 12.5f, u.mute);
        pos.setSingleLine(true);
        titles.addView(title);
        titles.addView(pos);
        bar.addView(titles, Ui.weight(1));
        bar.addView(icon(R.drawable.ic_refresh, "Refresh", v -> refresh(true)), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_more_vert, "More", this::more), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        box.addView(bar);
        status = u.text("", 13, u.ink);
        status.setBackground(u.round(u.surface2, 12));
        status.setPadding(u.dp(14), u.dp(8), u.dp(14), u.dp(8));
        status.setVisibility(View.GONE);
        status.setOnClickListener(v -> { base = ""; connect(); });
        box.addView(status, u.margins(-1, -2, 12, 0, 12, 6));
        stage = new FrameLayout(this);
        viewPane = new ViewPane(this, u, cache, this);
        filesPane = new FilesPane(this, u, this);
        stage.addView(viewPane.root, new FrameLayout.LayoutParams(-1, -1));
        stage.addView(filesPane.root, new FrameLayout.LayoutParams(-1, -1));
        box.addView(stage, new LinearLayout.LayoutParams(-1, 0, 1));
        LinearLayout nav = u.row();
        nav.setPadding(u.dp(12), u.dp(4), u.dp(12), u.dp(6));
        FrameLayout v1 = navItem("View", R.drawable.ic_visibility, () -> show("view"));
        FrameLayout v2 = navItem("Files", R.drawable.ic_folder, () -> show("files"));
        navView = (TextView) v1.getTag(); dotView = (View) v1.getTag(R.id.dot);
        navFiles = (TextView) v2.getTag(); dotFiles = (View) v2.getTag(R.id.dot);
        nav.addView(v1, Ui.weight(1));
        nav.addView(v2, Ui.weight(1));
        box.addView(nav);
        show("view");
        return box;
    }

    private ImageView icon(int res, String desc, View.OnClickListener l) {
        ImageView i = new ImageView(this);
        i.setImageResource(res);
        i.setColorFilter(u.ink);
        i.setContentDescription(desc);
        i.setScaleType(ImageView.ScaleType.CENTER);
        i.setBackground(u.round(0, 24));
        i.setOnClickListener(l);
        return i;
    }

    /** A bottom bar item: icon over label, a tonal pill when selected, a dot when something new is there. */
    private FrameLayout navItem(String label, int res, Runnable go) {
        FrameLayout f = new FrameLayout(this);
        LinearLayout col = u.column();
        col.setGravity(Gravity.CENTER_HORIZONTAL);
        col.setPadding(0, u.dp(6), 0, u.dp(4));
        ImageView i = new ImageView(this);
        i.setImageResource(res);
        i.setColorFilter(u.ink);
        i.setPadding(u.dp(18), u.dp(4), u.dp(18), u.dp(4));
        col.addView(i, new LinearLayout.LayoutParams(-2, u.dp(32)));
        TextView t = u.text(label, 12.5f, u.ink);
        t.setGravity(Gravity.CENTER);
        t.setTag(i);
        col.addView(t);
        f.addView(col, new FrameLayout.LayoutParams(-1, -2));
        View dot = new View(this);
        dot.setBackground(u.round(u.acc, 4));
        dot.setVisibility(View.GONE);
        FrameLayout.LayoutParams dp = new FrameLayout.LayoutParams(u.dp(8), u.dp(8), Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        dp.topMargin = u.dp(6);
        dp.leftMargin = u.dp(22);
        f.addView(dot, dp);
        f.setTag(t);
        f.setTag(R.id.dot, dot);
        f.setOnClickListener(v -> go.run());
        return f;
    }

    private void show(String t) {
        tab = t;
        boolean v = t.equals("view");
        viewPane.root.setVisibility(v ? View.VISIBLE : View.GONE);
        filesPane.root.setVisibility(v ? View.GONE : View.VISIBLE);
        for (TextView n : new TextView[]{navView, navFiles}) {
            if (n == null) continue;
            boolean on = (n == navView) == v;
            ((ImageView) n.getTag()).setBackground(u.round(on ? u.accSoft : 0, 16));
            n.setTypeface(on ? android.graphics.Typeface.create("sans-serif-medium", android.graphics.Typeface.NORMAL) : android.graphics.Typeface.DEFAULT);
        }
        if (v && dotView != null) dotView.setVisibility(View.GONE);
        if (!v && dotFiles != null) dotFiles.setVisibility(View.GONE);
        drawBar();
    }

    private String viewTitle = "", viewPos = "";
    private boolean viewNav;

    private void drawBar() {
        if (tab.equals("files")) {
            title.setText("Files");
            pos.setText("");
            burger.setVisibility(View.GONE);
        } else {
            title.setText(viewTitle.isEmpty() ? "AVS " + appVersion : viewTitle);
            pos.setText(viewPos);
            burger.setVisibility(viewNav ? View.VISIBLE : View.GONE);
        }
        pos.setVisibility(pos.getText().length() > 0 ? View.VISIBLE : View.GONE);
    }

    @Override public void page(String t, String p, boolean nav) {
        if (t != null) viewTitle = t;
        viewPos = p == null ? "" : p;
        viewNav = nav;
        drawBar();
    }

    @Override public void offline(boolean saved) {
        if (saved) say("A saved copy: the PC no longer has this page, or cannot be reached right now.");
        else if (!base.isEmpty()) say(null);
    }

    private void more(View anchor) {
        PopupMenu m = new PopupMenu(this, anchor);
        if (!openUrl.isEmpty()) m.getMenu().add(0, 3, 0, "Open in browser");
        m.getMenu().add(0, 1, 1, "Reconnect");
        m.getMenu().add(0, 2, 2, "Pair again");
        m.setOnMenuItemClickListener(i -> {
            if (i.getItemId() == 1) { base = ""; connect(); }
            if (i.getItemId() == 3) startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(openUrl)));
            if (i.getItemId() == 2) new AlertDialog.Builder(this).setMessage("Forget this PC and pair again?").setPositiveButton("Forget", (d, w) -> {
                prefs.edit().clear().apply(); base = ""; showMode(); }).setNegativeButton("Cancel", null).show();
            return true;
        });
        m.show();
    }

    // ---- what the PC has: polled every 2 s while the app is on screen -----------------------------------------------------
    private final Runnable poll = new Runnable() {
        @Override public void run() { refresh(false); ui.postDelayed(this, 2000); }
    };

    private void refresh(boolean force) {
        if (!paired()) return;
        if (base.isEmpty()) { if (force) connect(); return; }
        final String b = base;
        new Thread(() -> {
            JSONObject st = null;
            try {
                HttpURLConnection c = (HttpURLConnection) new URL(b + "/api/state").openConnection();
                c.setConnectTimeout(5000); c.setReadTimeout(8000);
                c.setRequestProperty("Cookie", cookie());
                if (c.getResponseCode() == 200) st = new JSONObject(new String(PageCache.readAll(c.getInputStream()), "UTF-8"));
            } catch (Exception ignored) { }
            final JSONObject s = st;
            ui.post(() -> {
                if (!b.equals(base)) return;
                if (s == null) { base = ""; connect(); return; }
                render(s, b, force);
            });
        }).start();
    }

    private void render(JSONObject s, String b, boolean force) {
        JSONObject v = s.optJSONObject("view");
        if (v != null) {
            long rev = v.optLong("rev");
            if (rev != seenRev && seenRev != -1 && !tab.equals("view")) dotView.setVisibility(View.VISIBLE);
            seenRev = rev;
            openUrl = v.optString("kind").equals("url") ? v.optString("url") : v.optString("src").isEmpty() ? "" : b + v.optString("src");
            prefs.edit().putString("lastState", v.toString()).apply();      // what View shows when the PC is away
            viewPane.show(v, b, token(), force);
        }
        String files = String.valueOf(s.optJSONArray("outbox"));
        if (seenFiles != null && !files.equals(seenFiles) && !tab.equals("files") && s.optJSONArray("outbox") != null && s.optJSONArray("outbox").length() > 0)
            dotFiles.setVisibility(View.VISIBLE);
        seenFiles = files;
        filesPane.update(s.optJSONArray("outbox"), s.optJSONArray("inbox"));
    }

    /** No PC: View shows the last page from the phone's copy. */
    private void showSaved() {
        try {
            JSONObject v = new JSONObject(prefs.getString("lastState", "{}"));
            String b = prefs.getString("lastBase", "");
            if (!b.isEmpty() && v.has("rev") && seenRev == -1) { seenRev = v.optLong("rev"); viewPane.show(v, b, token(), true); }
        } catch (Exception ignored) { }
    }

    // ---- FilesPane.Host -----------------------------------------------------------------------------------------------------
    @Override public String base() { return base; }
    @Override public String cookie() { return "avs=" + token(); }
    @Override public void pick() {
        Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT).setType("*/*").addCategory(Intent.CATEGORY_OPENABLE).putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        startActivityForResult(i, PICK);
    }
    @Override public void refresh() { refresh(false); }

    private String token() { return app.avs.shared.PairedPing.access(prefs.getString("token", "")); }

    // ---- lifecycle ---------------------------------------------------------------------------------------------------------
    @Override protected void onNewIntent(Intent i) { super.onNewIntent(i); setIntent(i); handle(i); }

    // In the background the app holds no connection to the PC; alerts reach the phone through ListenService / UnifiedPush.
    @Override protected void onResume() {
        super.onResume();
        if (paired() && base.isEmpty()) connect();
        ui.removeCallbacks(poll);
        ui.post(poll);
    }

    @Override protected void onPause() {
        ui.removeCallbacks(poll);
        super.onPause();
    }

    @Override protected void onDestroy() { viewPane.destroy(); super.onDestroy(); }

    private boolean paired() { return !token().isEmpty(); }

    private LinearLayout pairingScreen() {
        LinearLayout l = u.column();
        l.setPadding(u.dp(24), u.dp(48), u.dp(24), u.dp(24));
        l.setBackgroundColor(u.bg);
        l.addView(u.bold(u.text("Pair with your PC", 26, u.ink)));
        l.addView(u.text("On the PC run  avs pair  and copy the avs://pair… link here, or open it on this phone.", 15, u.mute), u.margins(-1, -2, 0, 12, 0, 20));
        EditText e = new EditText(this);
        e.setHint("avs://pair?…");
        e.setTextColor(u.ink);
        e.setHintTextColor(u.mute);
        e.setMinLines(3);
        e.setBackground(u.round(u.surface2, 16));
        e.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
        l.addView(e, u.margins(-1, -2, 0, 0, 0, 12));
        l.addView(u.button("Paste from clipboard", false, v -> {
            ClipData d = ((ClipboardManager) getSystemService(CLIPBOARD_SERVICE)).getPrimaryClip();
            if (d != null && d.getItemCount() > 0 && d.getItemAt(0).getText() != null) e.setText(d.getItemAt(0).getText());
        }), u.margins(-1, u.dp(48), 0, 0, 0, 0));
        View spacer = new View(this);
        l.addView(spacer, new LinearLayout.LayoutParams(-1, 0, 1));
        l.addView(u.button("Pair", true, v -> { if (!pair(e.getText().toString().trim())) Toast.makeText(this, "That is not an AVS pairing link.", Toast.LENGTH_LONG).show(); }),
            u.margins(-1, u.dp(52), 0, 0, 0, 0));
        return l;
    }

    private void handle(Intent i) {
        if (i == null) { showMode(); return; }
        String t = i.getStringExtra("tab");
        if ("files".equals(t) || "view".equals(t)) show(t);
        if (Intent.ACTION_VIEW.equals(i.getAction()) && i.getData() != null) { pair(i.getData().toString()); return; }
        if (Intent.ACTION_SEND.equals(i.getAction()) || Intent.ACTION_SEND_MULTIPLE.equals(i.getAction())) {
            ArrayList<Uri> uris = new ArrayList<>();
            if (Intent.ACTION_SEND.equals(i.getAction())) { Uri x = i.getParcelableExtra(Intent.EXTRA_STREAM, Uri.class); if (x != null) uris.add(x); }
            else { ArrayList<Uri> m = i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri.class); if (m != null) uris.addAll(m); }
            if (!uris.isEmpty()) share(uris);
        }
        showMode();
    }

    private boolean pair(String link) {
        Uri x;
        try { x = Uri.parse(link); } catch (Exception e) { return false; }
        if (!"avs".equals(x.getScheme())) return false;
        String seed = x.getQueryParameter("seed");
        String credential = x.getQueryParameter("token");
        if (seed != null && seed.matches("[A-Za-z0-9_-]{43}")) credential = "seed:" + seed;
        else if (seed != null || credential == null || credential.isEmpty() || credential.startsWith("seed:")) return false;
        prefs.edit().putString("token", credential).putString("lan", nz(x.getQueryParameter("lan")))
            .putString("topic", nz(x.getQueryParameter("topic"))).putString("ntfy", nz(x.getQueryParameter("ntfy"))).apply();
        base = "";
        showMode();
        Toast.makeText(this, "Paired", Toast.LENGTH_SHORT).show();
        return true;
    }

    private static String nz(String s) { return s == null ? "" : s; }

    private void listen() {
        if (!paired()) return;
        if (checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS}, 9);   // the service starts when this is answered
            return;
        }
        Push.ensure(this);
    }

    @Override public void onRequestPermissionsResult(int code, String[] perms, int[] res) { Push.ensure(this); }

    private void showMode() {
        boolean p = paired();
        if (p) listen();
        pairView.setVisibility(p ? View.GONE : View.VISIBLE);
        mainView.setVisibility(p ? View.VISIBLE : View.GONE);
        if (p) { showSaved(); if (base.isEmpty()) connect(); }
    }

    // ---- finding the PC: the home network first, then the relay address from ntfy -----------------------------------------
    private void connect() {
        if (resolving || !paired()) return;
        resolving = true;
        if (status.getVisibility() != View.VISIBLE) say("Looking for your PC…");
        new Thread(() -> {
            String found = "";
            String lan = prefs.getString("lan", "");
            if (!lan.isEmpty() && ping(lan, 1500)) found = lan;
            if (found.isEmpty()) {
                String relay = latestRelay();
                if (!relay.isEmpty() && ping(relay, 8000)) found = relay;
            }
            final String f = found;
            ui.post(() -> {
                resolving = false;
                if (f.isEmpty()) {
                    say("Cannot reach your PC. View shows the saved copy. Tap to try again.");
                    showSaved();
                    return;
                }
                base = f;
                prefs.edit().putString("lastBase", f).apply();
                Push.syncAsync(this);
                say(null);
                refresh(true);
            });
        }).start();
    }

    private void say(String s) { status.setText(s == null ? "" : s); status.setVisibility(s == null ? View.GONE : View.VISIBLE); }

    private boolean ping(String url, int ms) {
        try {
            HttpURLConnection c = (HttpURLConnection) new URL(url + "/api/ping").openConnection();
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
                for (String line : new String(PageCache.readAll(in)).split("\n")) {
                    java.util.regex.Matcher m = java.util.regex.Pattern.compile("\"message\":\"(https://[a-z0-9-]+\\.trycloudflare\\.com)\"").matcher(line);
                    if (m.find()) last = m.group(1);
                }
            }
            return last;
        } catch (Exception e) { return ""; }
    }

    // ---- sending files (picked here, or shared from other apps) ------------------------------------------------------------
    private void share(List<Uri> uris) {
        if (!paired()) { Toast.makeText(this, "Pair with your PC first, then share again.", Toast.LENGTH_LONG).show(); return; }
        Toast.makeText(this, uris.size() == 1 ? "Sending 1 file…" : "Sending " + uris.size() + " files…", Toast.LENGTH_SHORT).show();
        new Thread(() -> {
            String msg;
            try {
                String where = base;
                if (where.isEmpty()) {
                    String lan = prefs.getString("lan", "");
                    if (!lan.isEmpty() && ping(lan, 1500)) where = lan;
                    else {
                        String relay = latestRelay();
                        if (!relay.isEmpty() && ping(relay, 8000)) where = relay;
                    }
                }
                if (where.isEmpty()) throw new Exception("the PC is not reachable");
                upload(where, uris);
                msg = "Sent to your PC";
            } catch (Exception e) { msg = "Not sent: " + e.getMessage(); }
            final String m = msg;
            ui.post(() -> { Toast.makeText(this, m, Toast.LENGTH_LONG).show(); refresh(false); });
        }).start();
    }

    private void upload(String where, List<Uri> uris) throws Exception {
        String bd = "----avs" + UUID.randomUUID();
        HttpURLConnection c = (HttpURLConnection) new URL(where + "/api/upload").openConnection();
        c.setDoOutput(true); c.setRequestMethod("POST"); c.setChunkedStreamingMode(1 << 16);
        c.setConnectTimeout(10000); c.setReadTimeout(120000);
        c.setRequestProperty("Cookie", cookie());
        c.setRequestProperty("Content-Type", "multipart/form-data; boundary=" + bd);
        try (OutputStream out = c.getOutputStream()) {
            for (Uri x : uris) {
                String name = "file";
                try (Cursor q = getContentResolver().query(x, null, null, null, null)) {
                    if (q != null && q.moveToFirst()) { int i = q.getColumnIndex(OpenableColumns.DISPLAY_NAME); if (i >= 0) name = q.getString(i); }
                }
                String type = getContentResolver().getType(x);
                out.write(("--" + bd + "\r\nContent-Disposition: form-data; name=\"files\"; filename=\"" + name.replace("\"", "_") + "\"\r\nContent-Type: "
                    + (type == null ? "application/octet-stream" : type) + "\r\n\r\n").getBytes());
                try (InputStream in = getContentResolver().openInputStream(x)) { in.transferTo(out); }
                out.write("\r\n".getBytes());
            }
            out.write(("--" + bd + "--\r\n").getBytes());
        }
        if (c.getResponseCode() != 200) throw new Exception("the PC said " + c.getResponseCode());
    }

    @Override protected void onActivityResult(int req, int res, Intent d) {
        if (req != PICK || res != RESULT_OK || d == null) return;
        List<Uri> r = new ArrayList<>();
        if (d.getClipData() != null) for (int i = 0; i < d.getClipData().getItemCount(); i++) r.add(d.getClipData().getItemAt(i).getUri());
        else if (d.getData() != null) r.add(d.getData());
        if (!r.isEmpty()) share(r);
    }

    /** Back: inside the page first, then from Files to View, then out of the app. */
    @Override public void onBackPressed() {
        if (pairView.getVisibility() == View.VISIBLE) { moveTaskToBack(true); return; }
        if (tab.equals("view") && viewPane.back()) return;
        if (tab.equals("files")) { show("view"); return; }
        moveTaskToBack(true);
    }
}
