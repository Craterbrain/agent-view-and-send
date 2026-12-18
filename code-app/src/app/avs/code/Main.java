package app.avs.code;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.Intent;
import android.content.SharedPreferences;
import android.graphics.Typeface;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.text.format.DateUtils;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.inputmethod.InputMethodManager;
import android.widget.BaseAdapter;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ListView;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * AVS Code: Claude Code on the PC, from the phone, in native views. Three screens in one activity: pairing, the chat list
 * and a conversation. Conversations come from the phone's own copy first (Store) and only new transcript lines are
 * fetched; while Claude works, new lines and the reply in progress arrive over the event stream (Net).
 */
public class Main extends Activity implements Net.Events {
    private Ui u;
    private Net net;
    private Store store;
    private SharedPreferences prefs;
    private FrameLayout root;

    // state from the PC
    private final Map<String, JSONObject> chats = new HashMap<>();          // running chats: busy, model, mode, effort, cost
    private final Map<String, JSONObject> asks = new LinkedHashMap<>();     // what Claude Code asks the person, by request id
    private JSONArray models = new JSONArray(), modes = new JSONArray(), efforts = new JSONArray(), commands = new JSONArray();

    /** The commands Claude Code last reported (saved when they arrive), for the "/" menu before the PC sends them again. */
    private JSONArray savedCommands() {
        try { return new JSONArray(prefs.getString("commands", "[]")); } catch (Exception e) { return new JSONArray(); }
    }
    private JSONObject sessions;
    private boolean online;
    private JSONObject terms;                                              // GET /api/term: terminal sessions on the PC
    private TermScreen termScreen;                                         // the open terminal, if any
    private CodexScreen codexScreen;                                       // the open Codex chat, if any
    private JSONArray codexThreads;                                        // Codex chats for the list

    // the open conversation
    private String sid;                                                    // null: a new chat not sent yet
    private String newCwd;
    private final List<Entry> entries = new ArrayList<>();
    private final Map<String, Entry> tools = new HashMap<>();
    private final StringBuilder live = new StringBuilder();
    private Adapter adapter;
    private ListView list;
    private TextView titleView, subView, liveView, statusView;
    private LinearLayout askBox, chipRow;
    private EditText input;
    private ImageView sendBtn;
    private View chatScreen, listScreen;
    private final Set<String> answered = new LinkedHashSet<>();
    private final List<String[]> attached = new ArrayList<>();             // {name, path on the PC}, sent with the next message
    private int uploading;
    private boolean sending;
    private LinearLayout attachRow;
    private static final int PICK = 7;
    static final int PICK_TERM = 8;
    static final int PICK_CODEX = 9;                                      // photos or files for the open Codex chat                                       // photos or files for the open terminal
    private ProgressBar throbber;
    private LinearLayout liveRow;
    private TextView procLine;
    private long procsAt;

    /** "N processes running" under the chat while Claude's commands (background ones too) run on the PC. */
    private void countProcs() {
        final String chat = sid;
        if (chat == null || procLine == null || System.currentTimeMillis() - procsAt < 2500) return;
        procsAt = System.currentTimeMillis();
        net.async("GET", "/api/cc/procs/" + chat, null, r -> {
            if (!chat.equals(sid)) return;
            int n = r.optInt("count");
            procLine.setVisibility(n > 0 ? View.VISIBLE : View.GONE);
            procLine.setText("⚙  " + n + (n == 1 ? " process" : " processes") + " running on the PC  ·  see");
        }, e -> { if (chat.equals(sid)) procLine.setVisibility(View.GONE); });
    }

    private final Runnable poll = new Runnable() {                         // a chat run elsewhere on the PC: follow it
        @Override public void run() {
            if (sid != null && chatScreen != null && chatScreen.getParent() != null) countProcs();
            if (sid != null && chatScreen != null && chatScreen.getParent() != null && (!ours() || !online)) fetch(sid);
            net.ui.postDelayed(this, 3000);
        }
    };

    // ---- lifecycle ---------------------------------------------------------------------------------------------------------
    @Override protected void onCreate(Bundle b) {
        super.onCreate(b);
        requestWindowFeature(android.view.Window.FEATURE_NO_TITLE);     // the screens draw their own title bars
        u = new Ui(this);
        prefs = getSharedPreferences("avs-code", MODE_PRIVATE);
        net = new Net(prefs);
        store = new Store(this);
        sessions = store.sessions();
        getWindow().setStatusBarColor(u.bg);
        getWindow().setNavigationBarColor(u.bg);
        if (!u.dark) getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR);
        root = new FrameLayout(this);
        root.setBackgroundColor(u.bg);
        root.setOnApplyWindowInsetsListener((v, ins) -> {
            int ime = android.os.Build.VERSION.SDK_INT >= 30 ? ins.getInsets(WindowInsets.Type.ime() | WindowInsets.Type.systemBars()).bottom : ins.getSystemWindowInsetBottom();
            v.setPadding(0, ins.getSystemWindowInsetTop(), 0, ime);
            return ins.consumeSystemWindowInsets();
        });
        setContentView(root);
        show();
        handle(getIntent());
    }

    @Override protected void onNewIntent(Intent i) { super.onNewIntent(i); handle(i); }

    private void handle(Intent i) {
        if (i != null && Intent.ACTION_VIEW.equals(i.getAction()) && i.getData() != null && net.pair(i.getData().toString())) show();
    }

    @Override protected void onResume() {
        super.onResume();
        if (net.paired()) { net.start(this); refreshSessions(); if (sid != null) fetch(sid); }
        if (termScreen != null) termScreen.resume();
        if (codexScreen != null) codexScreen.resume();
        net.ui.removeCallbacks(poll);
        if (chatScreen != null && chatScreen.getParent() != null) net.ui.postDelayed(poll, 3000);
    }

    @Override protected void onPause() { super.onPause(); net.stop(); connected(false, ""); net.ui.removeCallbacks(poll); if (termScreen != null) termScreen.pause(); if (codexScreen != null) codexScreen.pause(); }

    @Override public void onBackPressed() {
        if (chatScreen != null && chatScreen.getParent() != null) { showList(); return; }
        if (termScreen != null && termScreen.root.getParent() != null) { termScreen.back.run(); return; }
        if (codexScreen != null && codexScreen.root.getParent() != null) { showList(); return; }
        super.onBackPressed();
    }

    private void show() {
        if (!net.paired()) { pairScreen(); return; }
        if (sid != null || newCwd != null) showChat(); else showList();
    }

    // ---- events from the PC ------------------------------------------------------------------------------------------------
    @Override public void connected(boolean up, String why) {
        online = up;
        if (!up) {
            chats.clear();
            live.setLength(0);
            drawSend();
            drawLive();
            if (listScreen != null && listScreen.getParent() != null) drawList();
        }
        if (up) { refreshSessions(); if (sid != null) fetch(sid); }
        status();
    }

    @Override public void on(JSONObject e) {
        String t = e.optString("t");
        String s = e.optString("sid");
        switch (t) {
            case "hello":
                live.setLength(0);
                chats.clear();
                JSONArray cs = e.optJSONArray("chats");
                for (int i = 0; cs != null && i < cs.length(); i++) chats.put(cs.optJSONObject(i).optString("sid"), cs.optJSONObject(i));
                models = e.optJSONArray("models"); modes = e.optJSONArray("modes"); efforts = e.optJSONArray("efforts");
                JSONArray got = e.optJSONArray("commands");
                if (got != null && got.length() > 0) {                     // kept, so "/" has its list even before the PC has one
                    commands = got;
                    prefs.edit().putString("commands", got.toString()).apply();
                }
                asks.clear();
                break;
            case "state": case "result":
                chats.put(s, e);
                if (t.equals("result") && s.equals(sid)) {
                    live.setLength(0);
                    if (e.optBoolean("error") && !e.optString("text").isEmpty()) Toast.makeText(this, e.optString("text"), Toast.LENGTH_LONG).show();
                }
                break;
            case "ping": return;
            case "delta":
                if (s.equals(sid)) {
                    if (e.optBoolean("reset")) live.setLength(0); else live.append(e.optString("text"));
                    drawLive();
                }
                return;
            case "items":
                gotItems(s, e.optJSONArray("items"), e.optInt("last"), e.optInt("from", -1), e.optString("file"));
                return;
            case "reset":
                reload(s);
                return;
            case "moved": {                                              // /clear: the running chat went on in a new session
                String from = e.optString("from");
                chats.remove(from);
                chats.put(s, e);
                if (from.equals(sid)) {
                    String draft = prefs.getString("draft:" + from, null);
                    if (draft != null) prefs.edit().remove("draft:" + from).putString("draft:" + s, draft).apply();
                    sid = s; newCwd = null; showChat();                  // its items come from the new transcript
                    return;
                }
                break;
            }
            case "ask":
                if (!answered.contains(e.optString("id"))) asks.put(e.optString("id"), e);
                break;
            case "resolved":
                asks.remove(e.optString("id"));
                break;
        }
        drawAsks();
        drawChrome();
        if (listScreen != null && listScreen.getParent() != null) drawList();
    }

    /** True (and the copy is thrown away) when the PC's transcript is a different file than the one the copy came from. */
    private boolean staleFile(String s, String file) {
        if (file == null || file.isEmpty()) return false;
        String had = store.fileId(s);
        if (had.isEmpty()) { store.setFileId(s, file); return false; }
        if (had.equals(file)) return false;
        reload(s);
        return true;
    }

    private void gotItems(String s, JSONArray items, int last, int from, String file) {
        if (store.lastLine(s) > 0 && staleFile(s, file)) return;
        int have = store.lastLine(s);
        if (have > 0 && last < have) { reload(s); return; }               // the transcript got shorter: renumbered
        if (from > have) { if (s.equals(sid)) fetch(s); return; }       // a gap (the phone was away): ask for it
        if (have == 0 && !s.equals(sid)) return;                         // no copy of that chat yet: nothing to keep up to date
        List<JSONObject> added = store.append(s, items == null ? new JSONArray() : items, last);
        if (s.equals(sid) && !added.isEmpty()) addEntries(added, true);
    }

    // ---- pairing -----------------------------------------------------------------------------------------------------------
    private void pairScreen() {
        LinearLayout box = u.column();
        box.setPadding(u.dp(24), u.dp(48), u.dp(24), u.dp(24));
        box.addView(u.bold(u.text("Pair with your PC", 26, u.ink)));
        TextView t = u.text("AVS Code uses the AVS server on your PC. On the PC run  avs pair  and copy the avs://pair… link here.", 15, u.mute);
        box.addView(t, u.margins(-1, -2, 0, 12, 0, 20));
        EditText e = field("avs://pair?…");
        e.setMinLines(3);
        box.addView(e, u.margins(-1, -2, 0, 0, 0, 16));
        View spacer = new View(this);
        box.addView(spacer, new LinearLayout.LayoutParams(-1, 0, 1));
        box.addView(u.button("Pair", true, v -> {
            if (net.pair(e.getText().toString())) { show(); onResume(); }
            else Toast.makeText(this, "That is not an AVS pairing link.", Toast.LENGTH_LONG).show();
        }), u.margins(-1, u.dp(52), 0, 0, 0, 0));
        swap(box);
    }

    private EditText field(String hint) {
        EditText e = new EditText(this);
        e.setHint(hint);
        e.setTextColor(u.ink);
        e.setHintTextColor(u.mute);
        e.setTextSize(15);
        e.setBackground(u.round(u.surface2, 16));
        e.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
        return e;
    }

    private void swap(View v) {
        root.removeAllViews();
        root.addView(v, new FrameLayout.LayoutParams(-1, -1));
    }

    // ---- chat list ---------------------------------------------------------------------------------------------------------
    private ListView sessionList;
    private TextView listStatus;

    private void showList() {
        sid = null; newCwd = null;
        hideKeyboard();
        if (termScreen != null) { termScreen.destroy(); termScreen = null; }
        if (codexScreen != null) { codexScreen.destroy(); codexScreen = null; }
        LinearLayout box = u.column();
        LinearLayout bar = u.row();
        bar.setPadding(u.dp(20), u.dp(14), u.dp(8), u.dp(8));
        LinearLayout heads = u.column();
        heads.addView(u.bold(u.text("Chats", 24, u.ink)));
        listStatus = u.text("", 13, u.mute);
        heads.addView(listStatus);
        bar.addView(heads, Ui.weight(1));
        bar.addView(icon(R.drawable.ic_usage, "Usage", v -> showUsage()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_terminal, "Shell", v -> openShared()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        box.addView(bar);
        sessionList = new ListView(this);
        sessionList.setDivider(null);
        sessionList.setSelector(android.R.color.transparent);
        sessionList.setPadding(u.dp(10), 0, u.dp(10), u.dp(8));
        sessionList.setClipToPadding(false);
        box.addView(sessionList, new LinearLayout.LayoutParams(-1, 0, 1));
        LinearLayout bottom = u.row();
        bottom.setPadding(u.dp(16), u.dp(8), u.dp(16), u.dp(12));
        bottom.addView(u.button("New chat", true, v -> newChat()), new LinearLayout.LayoutParams(0, u.dp(52), 1));
        box.addView(bottom);
        listScreen = box;
        swap(box);
        drawList();
        status();
        refreshSessions();
    }

    private void refreshTerms() {
        net.async("GET", "/api/term", null, r -> { terms = r; if (listScreen != null && listScreen.getParent() != null) drawList(); }, null);
    }

    /**
     * New chat: a chat here, or a stand-alone terminal on the PC (Claude Code's own interface, or a shell) in a folder.
     * The shared shell is the header's button instead.
     */
    private void newChat() {
        JSONArray kinds = terms == null ? null : terms.optJSONArray("kinds");
        final List<String> ks = new ArrayList<>();
        for (int i = 0; kinds != null && i < kinds.length(); i++) ks.add(kinds.optString(i));
        if (terms == null) { ks.add("claude"); ks.add("shell"); }
        // two sections: a chat here (Claude Code or Codex), or a terminal on the PC (Claude Code, Codex or a shell)
        LinearLayout box = u.column();
        box.setPadding(0, u.dp(4), 0, u.dp(8));
        AlertDialog dlg = new AlertDialog.Builder(this).setTitle("New").setView(box).create();
        section(box, "Chat");
        menuRow(box, "Claude Code", () -> { dlg.dismiss(); pickFolder("Work in", this::startNew); });
        menuRow(box, "Codex", () -> { dlg.dismiss(); pickFolder("Work in", cwd -> openCodex(null, "", cwd)); });
        section(box, "Terminal");
        for (String k : ks) menuRow(box, TermScreen.kindName(k), () -> { dlg.dismiss(); pickFolder("Work in", cwd -> createTerminal(k, cwd)); });
        dlg.show();
    }

    private void section(LinearLayout box, String name) {
        TextView t = u.text(name.toUpperCase(), 12, u.acc);
        t.setLetterSpacing(0.06f);
        t.setPadding(u.dp(24), u.dp(14), u.dp(24), u.dp(4));
        box.addView(t);
    }

    private void menuRow(LinearLayout box, String label, Runnable r) {
        TextView t = u.text(label, 16, u.ink);
        t.setPadding(u.dp(24), u.dp(13), u.dp(24), u.dp(13));
        t.setBackground(u.round(0, 0));
        t.setOnClickListener(v -> r.run());
        box.addView(t, new LinearLayout.LayoutParams(-1, -2));
    }

    /** The shared shell (one per PC, the same from every chat); Back returns to where it was opened from. */
    private void openShared() {
        final String from = sid, fromCwd = newCwd;
        sharedShell(from != null ? () -> openChat(from) : fromCwd != null ? () -> startNew(fromCwd) : this::showList);
    }

    private void sharedShell(Runnable back) {
        net.async("POST", "/api/term/shared", sizeGuess(), r -> openTerminal(r.optString("id"), r.optString("kind"), r.optString("cwd"), back),
            e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show());
    }

    /** A first guess at a new terminal's size; the terminal view sends the real one when it connects. */
    private JSONObject sizeGuess() {
        android.util.DisplayMetrics m = getResources().getDisplayMetrics();
        float cell = getSharedPreferences("avs-code", MODE_PRIVATE).getFloat("term-font-dp", 16f) * m.density;
        return TermConn.json("cols", (int) (m.widthPixels / (cell * 0.6f)), "rows", (int) (m.heightPixels * 0.6f / (cell * 1.2f)));
    }

    private void pickFolder(String title, java.util.function.Consumer<String> then) {
        final List<String> dirs = new ArrayList<>();
        JSONArray d = sessions == null ? null : sessions.optJSONArray("dirs");
        for (int i = 0; d != null && i < d.length(); i++) dirs.add(d.optString(i));
        String home = terms != null ? terms.optString("directory") : "";
        if (!home.isEmpty() && !dirs.contains(home)) dirs.add(0, home);
        List<String> labels = new ArrayList<>();
        for (String x : dirs) labels.add(x.replaceFirst("^/home/[^/]+", "~"));
        labels.add("Another folder…");
        new AlertDialog.Builder(this).setTitle(title).setItems(labels.toArray(new String[0]), (dlg, w) -> {
            if (w < dirs.size()) then.accept(dirs.get(w));
            else {
                EditText e = field("~/Projects/…");
                e.setText("~/");
                new AlertDialog.Builder(this).setTitle("Folder on the PC").setView(e)
                    .setPositiveButton("Open", (a, b) -> then.accept(e.getText().toString().trim().replaceFirst("^~", home.isEmpty() ? "~" : home.replaceFirst("^(/home/[^/]+).*", "$1"))))
                    .setNegativeButton("Cancel", null).show();
            }
        }).show();
    }

    /** A Codex chat (id null: a new one in cwd). */
    private void openCodex(String id, String title, String cwd) {
        sid = null; newCwd = null;
        hideKeyboard();
        if (termScreen != null) { termScreen.destroy(); termScreen = null; }
        if (codexScreen != null) codexScreen.destroy();
        final CodexScreen[] self = new CodexScreen[1];
        codexScreen = self[0] = new CodexScreen(this, u, net, id, title, cwd, this::showList,
            () -> sharedShell(() -> { if (codexScreen == self[0]) { swap(self[0].root); self[0].resume(); } else showList(); }),
            () -> { showList(); refreshSessions(); });
        swap(codexScreen.root);
        codexScreen.resume();
    }

    private void createTerminal(String kind, String cwd) {
        JSONObject body = sizeGuess();
        try { body.put("kind", kind).put("cwd", cwd); } catch (Exception ignored) { }
        net.async("POST", "/api/term/new", body, r -> openTerminal(r.optString("id"), r.optString("kind"), r.optString("cwd"), this::showList),
            e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show());
    }

    private void openTerminal(String id, String kind, String cwd, Runnable back) {
        sid = null; newCwd = null;
        hideKeyboard();
        if (termScreen != null) termScreen.destroy();
        termScreen = new TermScreen(this, u, net, id, kind, cwd, () -> { if (termScreen != null) { termScreen.destroy(); termScreen = null; } back.run(); });
        swap(termScreen.root);
        termScreen.resume();
    }

    private void refreshSessions() {
        refreshTerms();
        net.async("GET", "/api/codex/threads", null, r -> { codexThreads = r.optJSONArray("threads"); if (listScreen != null && listScreen.getParent() != null) drawList(); }, null);
        net.async("GET", "/api/cc/sessions", null, r -> { sessions = r; store.saveSessions(r); store.prune(r.optJSONArray("sessions"), sid); if (listScreen != null && listScreen.getParent() != null) drawList(); },
            err -> { if (listStatus != null && listScreen.getParent() != null) listStatus.setText(err); });
    }

    private void status() {
        String s = online ? (net.encrypted() || net.base.startsWith("https:") ? "On your PC" : "On your PC · not encrypted on Wi-Fi: pair again with  avs pair")
            : net.keyChanged ? "Your PC's key changed. Pair again." : (net.paired() ? "Connecting to your PC…" : "");
        if (listStatus != null) listStatus.setText(s);
        if (statusView != null) { statusView.setText(online ? "" : "Connecting to your PC…"); statusView.setVisibility(online ? View.GONE : View.VISIBLE); }
    }

    private void drawList() {
        if (sessionList == null) return;
        final List<JSONObject> rows = new ArrayList<>();
        // chats waiting on the person first
        Set<String> waiting = new LinkedHashSet<>();
        for (JSONObject a : asks.values()) waiting.add(a.optString("sid"));
        JSONArray all = sessions == null ? null : sessions.optJSONArray("sessions");
        for (int i = 0; all != null && i < all.length(); i++) if (waiting.contains(all.optJSONObject(i).optString("id"))) rows.add(all.optJSONObject(i));
        for (int i = 0; all != null && i < all.length(); i++) if (!waiting.contains(all.optJSONObject(i).optString("id"))) rows.add(all.optJSONObject(i));
        for (int i = 0; codexThreads != null && i < codexThreads.length(); i++) {   // Codex chats among Claude's, by time
            try {
                JSONObject t = new JSONObject(codexThreads.optJSONObject(i).toString()).put("_codex", true);
                int at = rows.size();
                while (at > 0 && !waiting.contains(rows.get(at - 1).optString("id")) && rows.get(at - 1).optDouble("updated") < t.optDouble("updated")) at--;
                rows.add(at, t);
            } catch (Exception ignored) { }
        }
        JSONArray tl = terms == null ? null : terms.optJSONArray("sessions");
        for (int i = tl == null ? -1 : tl.length() - 1; i >= 0; i--) {
            JSONObject t = tl.optJSONObject(i);
            if (t.optBoolean("shared")) continue;                       // the header's button opens it
            try { rows.add(0, new JSONObject(t.toString()).put("_term", true)); } catch (Exception ignored) { }
        }
        sessionList.setAdapter(new BaseAdapter() {
            @Override public int getCount() { return rows.size(); }
            @Override public Object getItem(int p) { return rows.get(p); }
            @Override public long getItemId(int p) { return p; }
            @Override public View getView(int p, View old, ViewGroup parent) {
                JSONObject s = rows.get(p);
                String id = s.optString("id");
                if (s.optBoolean("_term")) return termRow(s);
                if (s.optBoolean("_codex")) return codexRow(s);
                LinearLayout r = u.column();
                r.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
                r.setBackground(u.round(u.card, 18));
                TextView title = u.text(s.optString("title"), 15.5f, u.ink);
                title.setMaxLines(2);
                r.addView(title);
                JSONObject st = chats.get(id);
                String where = s.optString("cwd").replaceFirst(".*/", "");
                String when = DateUtils.getRelativeTimeSpanString((long) (s.optDouble("updated") * 1000), System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS).toString();
                String state = waiting.contains(id) ? "Waiting for you" : st != null && st.optBoolean("busy") ? "Working…" : st != null && st.optBoolean("running") ? "Open" : "";
                TextView meta = u.text("Claude Code  ·  " + where + "  ·  " + when + (state.isEmpty() ? "" : "  ·  " + state), 12.5f, state.isEmpty() ? u.mute : u.acc);
                r.addView(meta, u.margins(-1, -2, 0, 3, 0, 0));
                FrameLayout wrap = new FrameLayout(Main.this);
                wrap.setPadding(0, u.dp(4), 0, u.dp(4));
                wrap.addView(r);
                wrap.setOnClickListener(v -> openChat(id));
                wrap.setOnLongClickListener(v -> { deleteChat(id, s.optString("title")); return true; });
                return wrap;
            }
        });
    }

    private View codexRow(JSONObject s) {
        LinearLayout r = u.column();
        r.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
        r.setBackground(u.round(u.card, 18));
        TextView title = u.text(s.optString("title"), 15.5f, u.ink);
        title.setMaxLines(2);
        r.addView(title);
        String where = s.optString("cwd").replaceFirst(".*/", "");
        String when = DateUtils.getRelativeTimeSpanString((long) (s.optDouble("updated") * 1000), System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS).toString();
        r.addView(u.text("Codex  ·  " + where + "  ·  " + when + (s.optBoolean("busy") ? "  ·  Working…" : ""), 12.5f, s.optBoolean("busy") ? u.acc : u.mute),
            u.margins(-1, -2, 0, 3, 0, 0));
        FrameLayout wrap = new FrameLayout(this);
        wrap.setPadding(0, u.dp(4), 0, u.dp(4));
        wrap.addView(r);
        wrap.setOnClickListener(v -> openCodex(s.optString("id"), s.optString("title"), s.optString("cwd")));
        wrap.setOnLongClickListener(v -> {
            new AlertDialog.Builder(this).setTitle("Delete this Codex chat?").setMessage(s.optString("title"))
                .setPositiveButton("Delete", (d, w) -> net.async("POST", "/api/codex/archive", TermConn.json("id", s.optString("id")),
                    ok -> refreshSessions(), e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show()))
                .setNegativeButton("Cancel", null).show();
            return true;
        });
        return wrap;
    }

    private View termRow(JSONObject s) {
        LinearLayout r = u.column();
        r.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
        r.setBackground(u.round(u.card, 18));
        TextView title = u.text(TermScreen.kindName(s.optString("kind")) + " terminal", 15.5f, u.ink);
        title.setTypeface(Typeface.MONOSPACE);
        r.addView(title);
        String where = s.optString("cwd").replaceFirst("^/home/[^/]+", "~");
        String state = s.optInt("sudo") > 0 ? "Sudo password needed" : s.optBoolean("running") ? (s.optInt("attached") > 0 ? "Open" : "Running") : "Ended";
        r.addView(u.text(where + "  ·  " + state, 12.5f, s.optBoolean("running") ? u.acc : u.mute), u.margins(-1, -2, 0, 3, 0, 0));
        FrameLayout wrap = new FrameLayout(this);
        wrap.setPadding(0, u.dp(4), 0, u.dp(4));
        wrap.addView(r);
        wrap.setOnClickListener(v -> openTerminal(s.optString("id"), s.optString("kind"), s.optString("cwd"), this::showList));
        wrap.setOnLongClickListener(v -> { closeTerminal(s); return true; });
        return wrap;
    }

    /** Long press on a chat: delete it (the PC keeps the transcript in a deleted-chats folder, so it can come back). */
    private void deleteChat(String id, String title) {
        new AlertDialog.Builder(this).setTitle("Delete this chat?").setMessage(title)
            .setPositiveButton("Delete", (d, w) -> net.async("POST", "/api/cc/delete", TermConn.json("sid", id), r -> {
                store.clear(id);
                Toast.makeText(this, "Deleted", Toast.LENGTH_SHORT).show();
                refreshSessions();
            }, e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show()))
            .setNegativeButton("Cancel", null).show();
    }

    /** Long press on a terminal: end it on the PC and take it off the list. */
    private void closeTerminal(JSONObject s) {
        String what = TermScreen.kindName(s.optString("kind")) + " terminal in " + s.optString("cwd").replaceFirst("^/home/[^/]+", "~");
        new AlertDialog.Builder(this).setTitle(s.optBoolean("running") ? "End this terminal?" : "Remove this terminal?").setMessage(what)
            .setPositiveButton(s.optBoolean("running") ? "End" : "Remove", (d, w) ->
                net.async("POST", "/api/term/" + s.optString("id") + "/close", new JSONObject(), r -> refreshSessions(),
                    e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show()))
            .setNegativeButton("Cancel", null).show();
    }

    private void startNew(String cwd) { sid = null; newCwd = cwd; showChat(); }

    private void openChat(String id) {
        sid = id; newCwd = null; showChat();
        startClaude(false);
    }

    private void startClaude(boolean restart) {
        final String chat = sid;
        if (chat == null) return;
        JSONObject b = TermConn.json("sid", chat, "action", restart ? "restart" : "start",
            "model", setting("model"), "mode", setting("mode"), "effort", setting("effort"));
        net.async("POST", "/api/cc/control", b, r -> {
            if (!chat.equals(sid)) return;
            if (r.optBoolean("external")) {
                if (restart) Toast.makeText(this, "This chat is running outside AVS chat", Toast.LENGTH_SHORT).show();
            } else if (restart) Toast.makeText(this, "Claude Code restarted", Toast.LENGTH_SHORT).show();
        }, err -> {
            if (chat.equals(sid)) Toast.makeText(this, err, Toast.LENGTH_LONG).show();
        });
    }

    // ---- a conversation ----------------------------------------------------------------------------------------------------
    private void showChat() {
        LinearLayout box = u.column();
        LinearLayout bar = u.row();
        bar.setPadding(u.dp(4), u.dp(6), u.dp(8), u.dp(6));
        ImageView back = icon(R.drawable.ic_back, "Back", v -> showList());
        bar.addView(back, new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        LinearLayout titles = u.column();
        titleView = u.bold(u.text("", 17, u.ink));
        titleView.setSingleLine(true);
        titleView.setEllipsize(android.text.TextUtils.TruncateAt.END);
        subView = u.text("", 12.5f, u.mute);
        subView.setSingleLine(true);
        titles.addView(titleView);
        titles.addView(subView);
        bar.addView(titles, Ui.weight(1));
        bar.addView(icon(R.drawable.ic_usage, "Usage", v -> showUsage()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_terminal, "Shell", v -> openShared()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_more, "More", v -> moreMenu()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        box.addView(bar);
        statusView = u.text("", 12.5f, u.mute);
        statusView.setGravity(Gravity.CENTER);
        statusView.setPadding(0, 0, 0, u.dp(4));
        box.addView(statusView);

        list = new ListView(this);
        list.setDivider(null);
        list.setSelector(android.R.color.transparent);
        list.setTranscriptMode(ListView.TRANSCRIPT_MODE_NORMAL);
        list.setStackFromBottom(true);
        list.setPadding(u.dp(14), u.dp(4), u.dp(14), u.dp(8));
        list.setClipToPadding(false);
        adapter = new Adapter();
        list.setAdapter(adapter);
        box.addView(ChatScroll.wrap(u, list), new LinearLayout.LayoutParams(-1, 0, 1));

        // Thumb reach: what needs an answer, then the reply in progress, then settings and the composer, all at the bottom
        procLine = u.text("", 13, u.dark ? 0xffe8b04c : 0xff9a5b00);       // its own colour: processes Claude left running
        procLine.setPadding(u.dp(18), u.dp(4), u.dp(18), u.dp(4));
        procLine.setVisibility(View.GONE);
        procLine.setOnClickListener(v -> showProcs());
        box.addView(procLine);
        askBox = u.column();
        askBox.setPadding(u.dp(12), 0, u.dp(12), 0);
        box.addView(u.capped(askBox, 0.6f));      // a long question scrolls instead of running off the screen
        liveRow = u.row();
        liveRow.setPadding(u.dp(16), u.dp(4), u.dp(16), u.dp(4));
        liveRow.setGravity(Gravity.TOP);
        throbber = new ProgressBar(this);
        throbber.setIndeterminate(true);
        throbber.setIndeterminateTintList(android.content.res.ColorStateList.valueOf(u.acc));
        liveRow.addView(throbber, u.margins(u.dp(20), u.dp(20), 0, 0, 10, 0));
        liveRow.setOnClickListener(v -> { if (sid != null) showProcs(); });
        liveView = u.text("", 13, u.mute);
        liveView.setMaxLines(6);
        liveRow.addView(liveView, Ui.weight(1));
        box.addView(liveRow);
        HorizontalChips chips = new HorizontalChips();
        chipRow = chips.row;
        box.addView(chips.scroll);
        android.widget.HorizontalScrollView attachScroll = new android.widget.HorizontalScrollView(this);
        attachScroll.setHorizontalScrollBarEnabled(false);
        attachRow = u.row();
        attachRow.setPadding(u.dp(12), u.dp(4), u.dp(12), 0);
        attachScroll.addView(attachRow);
        box.addView(attachScroll);
        LinearLayout comp = u.row();
        comp.setPadding(u.dp(8), u.dp(6), u.dp(12), u.dp(10));
        comp.setGravity(Gravity.BOTTOM);
        ImageView plus = icon(R.drawable.ic_add, "Attach photos or files", v -> attach());
        plus.setBackground(u.round(u.surface2, 24));
        comp.addView(plus, u.margins(u.dp(48), u.dp(48), 0, 0, 8, 0));
        input = field("Message Claude Code…");
        input.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES);
        input.setMaxLines(7);
        input.setText(prefs.getString("draft:" + key(), ""));
        input.addTextChangedListener(new TextWatcher() {
            public void beforeTextChanged(CharSequence s, int a, int b, int c) { }
            public void onTextChanged(CharSequence s, int a, int b, int c) { }
            public void afterTextChanged(Editable s) { prefs.edit().putString("draft:" + key(), s.toString()).apply(); drawSend(); }
        });
        comp.addView(input, Ui.weight(1));
        sendBtn = icon(R.drawable.ic_send, "Send", v -> sendOrStop());
        sendBtn.setBackground(u.round(u.acc, 24));
        sendBtn.setColorFilter(u.onAcc);
        comp.addView(sendBtn, u.margins(u.dp(48), u.dp(48), 8, 0, 0, 0));
        box.addView(comp);

        chatScreen = box;
        swap(box);
        net.ui.removeCallbacks(poll);
        net.ui.postDelayed(poll, 3000);
        entries.clear(); tools.clear(); pendingEcho.clear(); live.setLength(0);
        attached.clear(); drawAttached();
        if (sid != null) {
            addEntries(store.load(sid), false);                         // the phone's copy first: no waiting
            fetch(sid);                                                   // then only what is new
        }
        drawChrome();
        drawAsks();
        status();
        // no setSelection(last): that puts the top of the last item at the top of the screen, so a long last message
        // pulled the person up from the bottom. stackFromBottom opens at the end, and TRANSCRIPT_MODE_NORMAL keeps the
        // list at the end while it is there when items arrive or change.
    }

    private String key() { return sid != null ? sid : "new:" + newCwd; }

    private ImageView icon(int res, String desc, View.OnClickListener l) {
        ImageView i = new ImageView(this);
        i.setImageResource(res);
        i.setColorFilter(u.ink);
        i.setContentDescription(desc);
        i.setScaleType(ImageView.ScaleType.CENTER);
        i.setOnClickListener(l);
        i.setBackground(u.round(0, 24));
        return i;
    }

    private final Map<String, Integer> gens = new HashMap<>();           // bumped when a copy is thrown away

    /** Throws the phone's copy of a chat away and fetches it again (the PC's transcript was replaced or shortened). */
    private void reload(String s) {
        gens.put(s, gens.getOrDefault(s, 0) + 1);
        store.clear(s);
        if (s.equals(sid)) { entries.clear(); tools.clear(); pendingEcho.clear(); if (adapter != null) adapter.notifyDataSetChanged(); fetch(s); }
    }

    private void fetch(String s) {
        final int have = store.lastLine(s);
        final int gen = gens.getOrDefault(s, 0);
        net.async("GET", "/api/cc/items/" + s + "?after=" + have, null, r -> {
            if (gen != gens.getOrDefault(s, 0) || have != store.lastLine(s)) return;   // stale: a newer fetch or reload owns it
            if (have > 0 && (r.optInt("last") < have || staleFile(s, r.optString("file")))) { if (r.optInt("last") < have) reload(s); return; }
            if (have == 0) store.setFileId(s, r.optString("file"));
            List<JSONObject> added = store.append(s, r.optJSONArray("items"), r.optInt("last"));
            if (s.equals(sid)) { addEntries(added, true); drawLive(); }
        }, err -> { if (s.equals(sid) && entries.isEmpty()) Toast.makeText(this, err, Toast.LENGTH_LONG).show(); });
    }

    private void drawChrome() {
        if (titleView == null || chatScreen == null || chatScreen.getParent() == null) return;
        String title = "New chat", cwd = newCwd != null ? newCwd : "";
        JSONArray all = sessions == null ? null : sessions.optJSONArray("sessions");
        for (int i = 0; sid != null && all != null && i < all.length(); i++) {
            JSONObject s = all.optJSONObject(i);
            if (s.optString("id").equals(sid)) { title = s.optString("title"); cwd = s.optString("cwd"); }
        }
        if (sid != null && title.equals("New chat") && !entries.isEmpty() && entries.get(0).kind.equals("user")) title = entries.get(0).item.optString("text");
        JSONObject st = state();
        if (cwd.isEmpty() && st != null) cwd = st.optString("cwd");        // a chat too new for the list yet
        titleView.setText(title);
        String sub = "Claude Code  ·  " + cwd.replaceFirst("^/home/[^/]+", "~");   // which agent this chat is
        if (st != null && st.optDouble("cost") > 0) sub += String.format("  ·  $%.2f", st.optDouble("cost"));
        subView.setText(sub);
        chipRow.removeAllViews();
        chip(label(models, setting("model")), v -> pick("Model", models, "model"));
        chip(modeLabel(setting("mode")), v -> pickMode());
        chip(setting("effort").isEmpty() ? "Effort" : "Effort: " + setting("effort"), v -> pick("Effort", efforts, "effort"));
        chip("/", v -> pickCommand());                                       // always: the menu also has the interface's commands
        drawSend();
        drawLive();
    }

    private JSONObject state() { return sid == null ? null : chats.get(sid); }
    /** The bridge runs this chat's Claude Code right now (else it runs elsewhere or not at all: follow by polling). */
    private boolean ours() { JSONObject s = state(); return s != null && s.optBoolean("running"); }
    private boolean busy() { JSONObject s = state(); return s != null && s.optBoolean("busy"); }

    /** A setting for this chat: what the running process uses, else what the phone will start it with. */
    private String setting(String k) {
        JSONObject s = state();
        if (s != null && s.optBoolean("running") && !k.equals("effort")) {
            String v = s.optString(k);
            if (k.equals("model")) return prefs.getString(k + ":" + key(), v.replaceFirst("^claude-", "").replaceFirst("-\\d.*", ""));
            return v;
        }
        return prefs.getString(k + ":" + key(), k.equals("mode") ? "bypassPermissions" : "");
    }

    private void chip(String label, View.OnClickListener l) {
        chipRow.addView(u.chip(label, l), u.margins(-2, -2, 0, 0, 8, 0));
    }

    private String label(JSONArray pairs, String v) {
        for (int i = 0; pairs != null && i < pairs.length(); i++) {
            JSONArray p = pairs.optJSONArray(i);
            if (p != null && p.optString(0).equals(v)) return p.optString(1);
        }
        return v.isEmpty() ? "Default model" : v;
    }

    private static String modeLabel(String m) {
        switch (m) {
            case "auto": return "Safeguards decide";
            case "default": return "Ask me";
            case "acceptEdits": return "Accept edits";
            case "plan": return "Plan";
            case "bypassPermissions": return "Bypass (dangerous)";
            default: return m;
        }
    }

    private void pick(String title, JSONArray options, String k) {
        final List<String> values = new ArrayList<>(), labels = new ArrayList<>();
        for (int i = 0; options != null && i < options.length(); i++) {
            Object o = options.opt(i);
            if (o instanceof JSONArray) { values.add(((JSONArray) o).optString(0)); labels.add(((JSONArray) o).optString(1)); }
            else { values.add(String.valueOf(o)); labels.add(String.valueOf(o).isEmpty() ? "Default" : String.valueOf(o)); }
        }
        new AlertDialog.Builder(this).setTitle(title).setItems(labels.toArray(new String[0]), (d, w) -> set(k, values.get(w))).show();
    }

    private void pickMode() {
        final String[] ms = {"auto", "default", "acceptEdits", "plan", "bypassPermissions"};
        String[] labels = new String[ms.length];
        for (int i = 0; i < ms.length; i++) labels[i] = modeLabel(ms[i]);
        new AlertDialog.Builder(this).setTitle("Permissions").setItems(labels, (d, w) -> set("mode", ms[w])).show();
    }

    /** Commands only Claude Code's own interface has (the headless chat reports the rest); they open it (inInterface). */
    private static final String[] INTERFACE_ONLY = {"remote-control", "rc", "resume", "permissions", "memory", "hooks", "status",
        "statusline", "login", "logout", "help", "export", "add-dir", "rewind", "plugin", "ide", "theme", "vim", "tasks",
        "sandbox", "privacy-settings", "release-notes", "feedback", "terminal-setup"};

    private void pickCommand() {
        if (commands == null || commands.length() == 0) commands = savedCommands();
        final List<String> cs = new ArrayList<>();
        java.util.Set<String> here = new java.util.HashSet<>();
        for (int i = 0; i < commands.length(); i++) { cs.add("/" + commands.optString(i)); here.add(commands.optString(i)); }
        for (String c : INTERFACE_ONLY) if (!here.contains(c)) cs.add("/" + c + "   (Claude Code's interface)");
        new AlertDialog.Builder(this).setTitle("Commands").setItems(cs.toArray(new String[0]), (d, w) -> {
            input.setText(cs.get(w).replaceFirst(" {3}\\(Claude Code's interface\\)$", "") + " ");
            input.setSelection(input.getText().length());
        }).show();
    }

    private void set(String k, String v) {
        prefs.edit().putString(k + ":" + key(), v).apply();
        JSONObject s = state();
        if (s != null && s.optBoolean("running") && !k.equals("effort")) {
            try {
                net.async("POST", "/api/cc/control", new JSONObject().put("sid", sid).put("action", "set").put(k, v), null,
                    err -> Toast.makeText(this, err, Toast.LENGTH_LONG).show());
            } catch (Exception ignored) { }
        } else if (k.equals("effort") && s != null && s.optBoolean("running")) {
            Toast.makeText(this, "Effort applies when this chat next starts (More → Restart).", Toast.LENGTH_LONG).show();
        }
        drawChrome();
    }

    private void drawSend() {
        if (sendBtn == null) return;
        boolean stop = busy() && input.getText().toString().trim().isEmpty() && attached.isEmpty() && uploading == 0;
        sendBtn.setImageResource(stop ? R.drawable.ic_stop : R.drawable.ic_send);
        sendBtn.setContentDescription(stop ? "Stop" : "Send");
    }

    private void drawLive() {
        if (liveView == null) return;
        boolean b = busy();
        for (JSONObject ask : asks.values()) if (ask.optString("sid").equals(sid)) b = false;
        String t = live.toString().trim();
        liveRow.setVisibility(b || sending ? View.VISIBLE : View.GONE);
        if (sending && !b) liveView.setText("Sending…");
        else if (b) liveView.setText(t.isEmpty() ? "Working…" : t.length() > 600 ? "…" + t.substring(t.length() - 600) : t);
    }

    /** A slash command the chat's Claude Code takes here (the list it reported); true when the list is not known yet. */
    private boolean supported(String typed) {
        if (commands == null || commands.length() == 0) commands = savedCommands();
        if (commands.length() == 0) return true;
        String name = typed.substring(1).split("\\s", 2)[0];
        for (int i = 0; i < commands.length(); i++) if (commands.optString(i).equals(name)) return true;
        return false;
    }

    /**
     * Any other slash command (/rc, /permissions, ...) runs in Claude Code's own interface: the chat opens there, in a
     * terminal on the same conversation, with the command typed. Back returns to the chat; the next message ends it.
     */
    private void inInterface(String command) {
        final String chat = sid, cwd = newCwd;
        JSONObject b = sizeGuess();
        try { b.put("command", command); if (chat != null) b.put("sid", chat); else b.put("cwd", cwd); } catch (Exception ignored) { }
        input.setText("");
        Toast.makeText(this, "Opening Claude Code's own interface for " + command.split("\\s", 2)[0] + "…", Toast.LENGTH_SHORT).show();
        net.async("POST", "/api/cc/tui", b, r -> openTerminal(r.optString("id"), r.optString("kind"), r.optString("cwd"),
                chat != null ? () -> openChat(chat) : () -> startNew(cwd)),
            e -> { input.setText(command); Toast.makeText(this, e, Toast.LENGTH_LONG).show(); });
    }

    private void sendOrStop() {
        String typed = input.getText().toString().trim();
        if (uploading > 0) { Toast.makeText(this, "Still sending your files to the PC…", Toast.LENGTH_SHORT).show(); return; }
        if (typed.isEmpty() && !attached.isEmpty()) typed = "Have a look at the attached files.";
        if (typed.startsWith("/") && attached.isEmpty() && !supported(typed)) { inInterface(typed); return; }
        StringBuilder full = new StringBuilder(typed);
        if (!attached.isEmpty()) {
            full.append("\n\nAttached from my phone (saved on this PC):");
            for (String[] a : attached) full.append("\n- ").append(a[1]);
        }
        final String text = full.toString();
        final List<String[]> sentFiles = new ArrayList<>(attached);
        if (typed.isEmpty()) {
            if (busy()) try { net.async("POST", "/api/cc/control", new JSONObject().put("sid", sid).put("action", "interrupt"), null, null); } catch (Exception ignored) { }
            return;
        }
        try {
            JSONObject b = new JSONObject().put("text", text).put("model", setting("model")).put("mode", setting("mode")).put("effort", setting("effort"));
            if (sid != null) b.put("sid", sid); else b.put("cwd", newCwd);
            if (prefs.getBoolean("force:" + key(), false)) { b.put("force", true); prefs.edit().remove("force:" + key()).apply(); }
            final String draftKey = "draft:" + key();
            final String fromKey = key(), fromCwd = newCwd;
            final String[] fromSettings = {setting("model"), setting("mode"), setting("effort")};
            final String typedText = input.getText().toString();
            input.setText("");
            attached.clear(); drawAttached();
            prefs.edit().remove(draftKey).apply();
            sending = true; drawLive();
            // Shown at once with a temporary id, before the PC is asked: the real message (from the transcript) replaces
            // it when it comes, which is at once when Claude is idle and after its current step when it is working;
            // a failed send takes it away by that id
            final String cid = java.util.UUID.randomUUID().toString();
            try {
                Entry pe = new Entry("user", new JSONObject().put("text", text).put("pending", true).put("cid", cid).put("busy", busy()));
                pendingEcho.add(pe);
                entries.add(pe);
                adapter.notifyDataSetChanged();
                list.post(() -> list.setSelection(adapter.getCount() - 1));
            } catch (Exception ignored) { }
            net.async("POST", "/api/cc/send", b, r -> {
                sending = false;
                if (text.startsWith("/")) net.ui.postDelayed(() -> dropEcho(cid), 8000);   // a command may never show as a message
                String got = r.optString("sid");
                if (fromKey.startsWith("new:")) {                          // the new chat exists now: keep its settings under its id
                    SharedPreferences.Editor ed = prefs.edit();
                    String[] ks = {"model", "mode", "effort"};
                    for (int i = 0; i < 3; i++) ed.putString(ks[i] + ":" + got, fromSettings[i]);
                    ed.apply();
                    if (sid == null && fromCwd != null && fromCwd.equals(newCwd)) { sid = got; newCwd = null; }   // still on that screen
                }
                // Only the ordered event stream owns busy state. A slow POST can arrive after the result.
                if (got.equals(sid)) fetch(got);
                drawChrome();
            }, err -> {
                sending = false; drawLive();
                dropEcho(cid);
                if (!fromKey.equals(key())) {                              // the person moved on: keep it as that chat's draft
                    prefs.edit().putString(draftKey, typedText).apply();
                    Toast.makeText(this, err, Toast.LENGTH_LONG).show();
                    return;
                }
                input.setText(typedText);
                attached.addAll(sentFiles); drawAttached();
                Toast.makeText(this, err, Toast.LENGTH_LONG).show();
            });
        } catch (Exception ignored) { }
    }

    // ---- attachments: photos and files go to the PC's AVS inbox; the message says where -------------------------------
    void addPhoto(android.graphics.Bitmap bitmap, java.util.function.Consumer<Boolean> done) {
        String name = "AVS-" + System.currentTimeMillis() + ".png";
        TermScreen terminal = termScreen;
        CodexScreen codex = codexScreen;
        String chat = sid;
        net.pool.execute(() -> {
            try {
                String path = net.uploadPhoto(bitmap, name);
                net.ui.post(() -> {
                    if (terminal != termScreen || codex != codexScreen ||
                            (terminal == null && codex == null && !java.util.Objects.equals(chat, sid))) {
                        Toast.makeText(this, "Chat changed. Photo was not added.", Toast.LENGTH_LONG).show();
                        done.accept(false);
                        return;
                    }
                    if (terminal != null) terminal.addPhoto(path);
                    else if (codex != null) codex.addPhoto(path, name);
                    else { attached.add(new String[]{name, path}); drawAttached(); }
                    done.accept(true);
                });
            } catch (Exception e) {
                net.ui.post(() -> {
                    Toast.makeText(this, "Could not add photo: " + e.getMessage(), Toast.LENGTH_LONG).show();
                    done.accept(false);
                });
            }
        });
    }

    private void attach() {
        new AlertDialog.Builder(this).setItems(new String[]{"Photos", "Files"}, (d, w) -> pick(this, w == 0, PICK)).show();
    }

    @Override protected void onActivityResult(int req, int res, Intent data) {
        super.onActivityResult(req, res, data);
        if (req == PICK_TERM && res == RESULT_OK && data != null && termScreen != null) { termScreen.picked(pickedUris(data)); return; }
        if (req == PICK_CODEX && res == RESULT_OK && data != null && codexScreen != null) { codexScreen.picked(pickedUris(data)); return; }
        if (req != PICK || res != RESULT_OK || data == null) return;
        List<android.net.Uri> uris = pickedUris(data);
        for (android.net.Uri uri : uris) {
            final String name = displayName(uri);
            uploading++;
            drawAttached();
            net.pool.execute(() -> {
                try {
                    String path = net.upload(getContentResolver(), uri, name);
                    net.ui.post(() -> { uploading--; attached.add(new String[]{name, path}); drawAttached(); });
                } catch (Exception e) {
                    String m = e.getMessage() == null ? e.toString() : e.getMessage();
                    net.ui.post(() -> { uploading--; drawAttached(); Toast.makeText(this, name + ": " + m, Toast.LENGTH_LONG).show(); });
                }
            });
        }
    }

    static List<android.net.Uri> pickedUris(Intent data) {
        List<android.net.Uri> uris = new ArrayList<>();
        if (data.getClipData() != null) for (int i = 0; i < data.getClipData().getItemCount(); i++) uris.add(data.getClipData().getItemAt(i).getUri());
        else if (data.getData() != null) uris.add(data.getData());
        return uris;
    }

    /** The system photo picker (Android 13+) or the document picker, for photos (or any files) to send to the PC. */
    static void pick(Activity a, boolean photos, int request) {
        Intent i;
        if (photos && android.os.Build.VERSION.SDK_INT >= 33) {
            i = new Intent(android.provider.MediaStore.ACTION_PICK_IMAGES);
            i.putExtra(android.provider.MediaStore.EXTRA_PICK_IMAGES_MAX, 20);
        } else {
            i = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType(photos ? "image/*" : "*/*");
            i.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        }
        try { a.startActivityForResult(i, request); } catch (Exception e) { Toast.makeText(a, "No picker on this phone", Toast.LENGTH_LONG).show(); }
    }

    static String displayName(android.content.Context c, android.net.Uri uri) {
        try (android.database.Cursor cur = c.getContentResolver().query(uri, new String[]{android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cur != null && cur.moveToFirst() && cur.getString(0) != null) return cur.getString(0);
        } catch (Exception ignored) { }
        String last = uri.getLastPathSegment();
        return last == null ? "file" : last.replaceAll(".*/", "");
    }

    private String displayName(android.net.Uri uri) {
        try (android.database.Cursor c = getContentResolver().query(uri, new String[]{android.provider.OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) return c.getString(0);
        } catch (Exception ignored) { }
        String last = uri.getLastPathSegment();
        return last == null ? "file" : last.replaceAll(".*/", "");
    }

    private void drawAttached() {
        if (attachRow == null) return;
        attachRow.removeAllViews();
        for (String[] a : new ArrayList<>(attached)) {
            TextView c = u.chip(a[0] + "  ✕", v -> { attached.remove(a); drawAttached(); });
            c.setMaxWidth(u.dp(220));
            c.setSingleLine(true);
            c.setEllipsize(android.text.TextUtils.TruncateAt.MIDDLE);
            attachRow.addView(c, u.margins(-2, -2, 0, 0, 8, 0));
        }
        if (uploading > 0) {
            TextView c = u.chip("Sending " + uploading + "…", null);
            c.setTextColor(u.mute);
            attachRow.addView(c);
        }
        ((View) attachRow.getParent()).setVisibility(attached.isEmpty() && uploading == 0 ? View.GONE : View.VISIBLE);
        drawSend();
    }

    private void moreMenu() {
        String[] items = {"Restart Claude Code for this chat", "Reload this chat from the PC", "Pair again"};
        new AlertDialog.Builder(this).setItems(items, (d, w) -> {
            if (w == 0) {
                if (sid != null) startClaude(true);
                else Toast.makeText(this, "Send the first message to start this chat", Toast.LENGTH_SHORT).show();
            }
            if (w == 1 && sid != null) { store.clear(sid); showChat(); }
            if (w == 2) new AlertDialog.Builder(this).setMessage("Forget this PC and pair again?").setPositiveButton("Forget", (a, b) -> { net.forget(); show(); }).setNegativeButton("Cancel", null).show();
        }).show();
    }

    private void hideKeyboard() {
        View f = getCurrentFocus();
        if (f != null) ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(f.getWindowToken(), 0);
    }

    // ---- what Claude Code asks -----------------------------------------------------------------------------------------------
    private void drawAsks() {
        if (askBox == null || chatScreen == null || chatScreen.getParent() == null) return;
        askBox.removeAllViews();
        int elsewhere = 0;
        for (JSONObject a : asks.values()) {
            if (!a.optString("sid").equals(sid)) { elsewhere++; continue; }
            askBox.addView(a.optBoolean("question") ? questionCard(a) : permissionCard(a), u.margins(-1, -2, 0, 6, 0, 2));
        }
        if (elsewhere > 0) {
            TextView t = u.chip(elsewhere == 1 ? "Another chat is waiting for you" : elsewhere + " other chats are waiting for you", v -> {
                for (JSONObject a : asks.values()) if (!a.optString("sid").equals(sid)) { openChat(a.optString("sid")); return; }
            });
            t.setTextColor(u.acc);
            askBox.addView(t, u.margins(-2, -2, 0, 6, 0, 2));
        }
    }

    private LinearLayout card() {
        LinearLayout c = u.column();
        c.setPadding(u.dp(16), u.dp(14), u.dp(16), u.dp(12));
        c.setBackground(u.round(u.card, 20));
        return c;
    }

    private View permissionCard(JSONObject a) {
        LinearLayout c = card();
        String tool = a.optString("tool");
        c.addView(u.bold(u.text(a.optString("title").isEmpty() ? "Allow " + tool + "?" : a.optString("title"), 16, u.ink)));
        if (!a.optString("reason").isEmpty()) c.addView(u.text(a.optString("reason"), 13.5f, u.mute), u.margins(-1, -2, 0, 4, 0, 0));
        JSONObject in = a.optJSONObject("input");
        String preview = in == null ? "" : in.has("command") ? in.optString("command") : in.has("file_path") ? in.optString("file_path") : in.has("url") ? in.optString("url") : in.toString();
        if (!preview.isEmpty()) {
            TextView p = u.mono(preview.length() > 1200 ? preview.substring(0, 1200) + "…" : preview, 12.5f);
            p.setBackground(u.round(u.codeBg, 10));
            p.setPadding(u.dp(10), u.dp(8), u.dp(10), u.dp(8));
            p.setMaxLines(8);
            c.addView(p, u.margins(-1, -2, 0, 8, 0, 0));
        }
        LinearLayout btns = u.row();
        btns.setGravity(Gravity.END);
        String id = a.optString("id");
        btns.addView(u.button("Deny", false, v -> answer(id, json("allow", false))), u.margins(-2, -2, 0, 0, 8, 0));
        if (a.optBoolean("always")) btns.addView(u.button("Always", false, v -> answer(id, json("allow", true, "always", true))), u.margins(-2, -2, 0, 0, 8, 0));
        btns.addView(u.button("Allow", true, v -> answer(id, json("allow", true))));
        c.addView(btns, u.margins(-1, -2, 0, 10, 0, 0));
        return c;
    }

    private View questionCard(JSONObject a) {
        LinearLayout c = card();
        JSONArray qs = a.optJSONObject("input") == null ? null : a.optJSONObject("input").optJSONArray("questions");
        final Map<String, Set<String>> chosen = new HashMap<>();
        final Map<String, EditText> typed = new HashMap<>();
        for (int i = 0; qs != null && i < qs.length(); i++) {
            JSONObject q = qs.optJSONObject(i);
            final String question = q.optString("question");
            final boolean multi = q.optBoolean("multiSelect");
            chosen.put(question, new LinkedHashSet<>());
            if (!q.optString("header").isEmpty()) c.addView(u.text(q.optString("header").toUpperCase(), 11.5f, u.acc), u.margins(-1, -2, 0, i == 0 ? 0 : 12, 0, 2));
            c.addView(u.bold(u.text(question + (multi ? "  (choose any)" : ""), 15.5f, u.ink)));
            JSONArray opts = q.optJSONArray("options");
            final List<LinearLayout> rows = new ArrayList<>();
            for (int j = 0; opts != null && j < opts.length(); j++) {
                JSONObject o = opts.optJSONObject(j);
                final String label = o.optString("label");
                LinearLayout r = u.column();
                r.setPadding(u.dp(14), u.dp(10), u.dp(14), u.dp(10));
                r.setBackground(u.round(u.surface2, 14));
                r.addView(u.text(label, 15, u.ink));
                if (!o.optString("description").isEmpty()) r.addView(u.text(o.optString("description"), 12.5f, u.mute));
                r.setTag(label);
                rows.add(r);
                r.setOnClickListener(v -> {
                    Set<String> set = chosen.get(question);
                    if (multi) { if (!set.remove(label)) set.add(label); } else { set.clear(); set.add(label); }
                    for (LinearLayout x : rows) x.setBackground(u.round(set.contains((String) x.getTag()) ? u.accSoft : u.surface2, 14));
                });
                c.addView(r, u.margins(-1, -2, 0, 6, 0, 0));
            }
            EditText other = field("Or type an answer");
            typed.put(question, other);
            c.addView(other, u.margins(-1, -2, 0, 6, 0, 0));
        }
        LinearLayout btns = u.row();
        btns.setGravity(Gravity.END);
        String id = a.optString("id");
        btns.addView(u.button("Skip", false, v -> answer(id, json("allow", false, "message", "The person skipped this question."))), u.margins(-2, -2, 0, 0, 8, 0));
        btns.addView(u.button("Send", true, v -> {
            try {
                JSONObject answers = new JSONObject();
                for (String q : chosen.keySet()) {
                    String t = typed.get(q).getText().toString().trim();
                    String pick = String.join(", ", chosen.get(q));
                    if (!t.isEmpty() || !pick.isEmpty()) answers.put(q, t.isEmpty() ? pick : t);
                }
                if (answers.length() == 0) { Toast.makeText(this, "Choose or type an answer", Toast.LENGTH_SHORT).show(); return; }
                answer(id, new JSONObject().put("answers", answers));
            } catch (Exception ignored) { }
        }));
        c.addView(btns, u.margins(-1, -2, 0, 10, 0, 0));
        return c;
    }

    private static JSONObject json(Object... kv) {
        JSONObject o = new JSONObject();
        try { for (int i = 0; i < kv.length; i += 2) o.put((String) kv[i], kv[i + 1]); } catch (Exception ignored) { }
        return o;
    }

    private void answer(String id, JSONObject body) {
        try { body.put("id", id); } catch (Exception ignored) { }
        answered.add(id);
        final JSONObject was = asks.remove(id);
        drawAsks();
        hideKeyboard();
        net.async("POST", "/api/cc/answer", body, null, err -> {
            if (!err.contains("Already answered")) {                      // not delivered: show it again to retry
                answered.remove(id);
                if (was != null) asks.put(id, was);
                drawAsks();
            }
            Toast.makeText(this, err, Toast.LENGTH_LONG).show();
        });
    }

    // ---- the transcript ----------------------------------------------------------------------------------------------------
    private static final class Entry {
        final String kind;
        final JSONObject item;
        JSONObject result;
        boolean open;
        View view;
        Entry(String kind, JSONObject item) { this.kind = kind; this.item = item; }
    }

    private final List<Entry> pendingEcho = new ArrayList<>();               // sent, not in the transcript yet

    private void dropEcho(String cid) {
        for (java.util.Iterator<Entry> pi = pendingEcho.iterator(); pi.hasNext(); ) {
            Entry pe = pi.next();
            if (cid.equals(pe.item.optString("cid"))) { pi.remove(); entries.remove(pe); if (adapter != null) adapter.notifyDataSetChanged(); }
        }
    }

    private static String norm(String t) { return t == null ? "" : t.replaceAll("\\s+", " ").trim().replaceFirst("^/", ""); }

    private void addEntries(List<JSONObject> items, boolean scroll) {
        boolean textArrived = false;
        for (JSONObject it : items) {
            String k = it.optString("kind");
            if (k.equals("user") && !pendingEcho.isEmpty()) {            // the real message: the "Queued" copy goes
                String got = norm(it.optString("text"));
                for (java.util.Iterator<Entry> pi = pendingEcho.iterator(); pi.hasNext(); ) {
                    Entry pe = pi.next();
                    String want = norm(pe.item.optString("text"));
                    if (!want.isEmpty() && (got.equals(want) || got.startsWith(want.substring(0, Math.min(60, want.length()))))) {
                        entries.remove(pe);
                        pi.remove();
                        break;
                    }
                }
            }
            if (k.equals("result")) {
                Entry t = tools.get(it.optString("id"));
                if (t != null) { t.result = it; t.view = null; continue; }
            }
            Entry e = new Entry(k, it);
            if (k.equals("tool")) tools.put(it.optString("id"), e);
            if (k.equals("text")) textArrived = true;
            entries.add(e);
        }
        if (textArrived) live.setLength(0);
        if (adapter == null) return;
        adapter.notifyDataSetChanged();                               // at the end it stays there (transcript mode)
        drawChrome();
    }

    private final class Adapter extends BaseAdapter {
        @Override public int getCount() { return entries.size(); }
        @Override public Object getItem(int p) { return entries.get(p); }
        @Override public long getItemId(int p) { return p; }
        @Override public int getViewTypeCount() { return 1; }
        @Override public View getView(int p, View old, ViewGroup parent) {
            Entry e = entries.get(p);
            if (e.view == null) e.view = build(e);
            if (e.view.getParent() instanceof ViewGroup) ((ViewGroup) e.view.getParent()).removeView(e.view);
            return e.view;
        }
    }

    private View build(Entry e) {
        FrameLayout wrap = new FrameLayout(this);
        wrap.setPadding(0, u.dp(6), 0, u.dp(6));
        JSONObject it = e.item;
        switch (e.kind) {
            case "user": {
                TextView t = u.text(it.optString("text"), 15.5f, u.ink);
                t.setTextIsSelectable(true);
                t.setBackground(u.round(u.bubble, 20));
                t.setPadding(u.dp(14), u.dp(10), u.dp(14), u.dp(10));
                FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.END);
                lp.leftMargin = u.dp(48);
                if (it.optBoolean("pending")) {                              // sent; Claude takes it after its current step
                    LinearLayout col = u.column();
                    col.setGravity(Gravity.END);
                    t.setAlpha(0.7f);
                    col.addView(t);
                    col.addView(u.text(it.optBoolean("busy") ? "Queued: Claude reads it after its current step" : "Sending…", 11.5f, u.mute),
                        u.margins(-2, -2, 0, 3, 4, 0));
                    wrap.addView(col, lp);
                    break;
                }
                wrap.addView(t, lp);
                break;
            }
            case "image": {                                         // a photo the person attached
                FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.END);
                lp.leftMargin = u.dp(48);
                wrap.addView(thumb("/api/cc/image/" + sid + "/" + it.optInt("line") + "/" + it.optInt("b"), it.optInt("w"), it.optInt("h")), lp);
                break;
            }
            case "text":
                wrap.addView(Md.render(u, it.optString("text")));
                break;
            case "note": {
                TextView t = u.text(it.optString("text"), 12.5f, u.mute);
                t.setGravity(Gravity.CENTER);
                wrap.addView(t, new FrameLayout.LayoutParams(-1, -2));
                break;
            }
            case "thinking": {
                TextView t = u.text(e.open ? it.optString("text") : "Thinking", 13, u.mute);
                t.setTypeface(Typeface.create("sans-serif", Typeface.ITALIC));
                t.setOnClickListener(v -> { e.open = !e.open; e.view = null; adapter.notifyDataSetChanged(); });
                wrap.addView(t);
                break;
            }
            case "summary": {                                        // what a compaction kept: folded like thinking
                TextView t = u.text(e.open ? it.optString("text") : "Summary of the earlier conversation", 13, u.mute);
                t.setTypeface(Typeface.create("sans-serif", Typeface.ITALIC));
                t.setOnClickListener(v -> { e.open = !e.open; e.view = null; adapter.notifyDataSetChanged(); });
                wrap.addView(t);
                break;
            }
            case "tool":
                wrap.addView(toolView(e));
                break;
            default: {
                TextView t = u.text(it.optString("text"), 13, u.mute);
                wrap.addView(t);
            }
        }
        return wrap;
    }

    private View toolView(Entry e) {
        JSONObject it = e.item;
        String name = it.optString("name");
        JSONObject in = null;
        try { in = new JSONObject(it.optString("input")); } catch (Exception ignored) { }
        String summary = "";
        if (in == null) summary = it.optString("input").replaceAll("[{}\"]", " ").trim();   // cut short, so not JSON any more
        if (in != null) {
            for (String k : new String[]{"description", "command", "file_path", "pattern", "url", "query", "prompt", "skill", "subject"}) {
                if (!in.optString(k).isEmpty()) { summary = in.optString(k); break; }
            }
            if (name.equals("AskUserQuestion")) summary = "Asked you a question";
        }
        boolean err = e.result != null && e.result.optBoolean("error");
        LinearLayout c = u.column();
        c.setBackground(u.round(u.card, 14));
        c.setPadding(u.dp(12), u.dp(9), u.dp(12), u.dp(9));
        LinearLayout head = u.row();
        TextView n = u.bold(u.text(name, 13.5f, err ? u.danger : u.acc));
        head.addView(n);
        TextView s = u.text(summary.replace('\n', ' '), 13.5f, u.mute);
        s.setSingleLine(true);
        s.setEllipsize(android.text.TextUtils.TruncateAt.END);
        head.addView(s, u.margins(0, -2, 8, 0, 0, 0));
        ((LinearLayout.LayoutParams) s.getLayoutParams()).weight = 1;
        if (e.result == null) {
            ProgressBar pb = new ProgressBar(this);
            head.addView(pb, new LinearLayout.LayoutParams(u.dp(16), u.dp(16)));
        }
        c.addView(head);
        org.json.JSONArray imgs = e.result == null ? null : e.result.optJSONArray("images");   // an image Claude read
        for (int i = 0; imgs != null && i < imgs.length(); i++) {
            org.json.JSONArray at = imgs.optJSONArray(i);
            if (at == null) continue;
            c.addView(thumb("/api/cc/image/" + sid + "/" + e.result.optInt("line") + "/" + at.optInt(0) + "?sub=" + at.optInt(1),
                at.optInt(2), at.optInt(3)),
                u.margins(-2, -2, 0, 8, 0, 0));
        }
        if (e.open) {
            String body = in == null ? it.optString("input") : in.has("command") ? in.optString("command") : pretty(in);
            c.addView(block(body), u.margins(-1, -2, 0, 8, 0, 0));
            if (e.result != null && !e.result.optString("text").isEmpty()) {
                TextView r = block(e.result.optString("text"));
                if (err) r.setTextColor(u.danger);
                c.addView(r, u.margins(-1, -2, 0, 6, 0, 0));
            }
        }
        // still running: a tap shows what it is running on the PC (and can stop it); finished: a tap shows the details
        c.setOnClickListener(v -> {
            if (e.result == null && sid != null) { showProcs(); return; }
            e.open = !e.open; e.view = null; adapter.notifyDataSetChanged();
        });
        return c;
    }

    // ---- running processes (what this chat's Claude Code has started on the PC) -----------------------------------------------
    private void showProcs() {
        final String chat = sid;
        LinearLayout box = u.column();
        box.setPadding(u.dp(18), u.dp(6), u.dp(18), u.dp(4));
        android.widget.ScrollView sv = new android.widget.ScrollView(this);
        sv.addView(box);
        TextView wait = u.text("Asking your PC…", 14, u.mute);
        box.addView(wait);
        AlertDialog d = new AlertDialog.Builder(this).setTitle("Running on the PC").setView(sv).setPositiveButton("Close", null).show();
        final Runnable[] load = new Runnable[1];
        load[0] = () -> net.async("GET", "/api/cc/procs/" + chat, null, r -> {
            if (!d.isShowing()) return;
            box.removeAllViews();
            org.json.JSONArray ps = r.optJSONArray("processes");
            if (ps == null || ps.length() == 0) box.addView(u.text("Nothing is running for this chat right now.", 14, u.mute));
            for (int i = 0; ps != null && i < ps.length(); i++) {
                JSONObject pr = ps.optJSONObject(i);
                LinearLayout row = u.row();
                row.setPadding(u.dp(Math.min(3, pr.optInt("depth") - 1) * 12), u.dp(8), 0, u.dp(8));
                LinearLayout col = u.column();
                TextView cmd = u.mono(pr.optString("command"), 12.5f);
                cmd.setMaxLines(3);
                cmd.setEllipsize(android.text.TextUtils.TruncateAt.END);
                col.addView(cmd);
                col.addView(u.text(ago(pr.optInt("seconds")) + " · " + pr.optDouble("cpu") + "% CPU · " + Math.round(pr.optDouble("mb")) + " MB",
                    12, u.mute), u.margins(-1, -2, 0, 3, 0, 0));
                row.addView(col, Ui.weight(1));
                final int pid = pr.optInt("pid");
                TextView stop = u.text("Stop", 13.5f, u.danger);
                stop.setPadding(u.dp(12), u.dp(8), u.dp(4), u.dp(8));
                stop.setOnClickListener(v -> new AlertDialog.Builder(this).setMessage("Stop this process (and what it started)?")
                    .setPositiveButton("Stop", (a, b) -> net.async("POST", "/api/cc/procs/" + chat + "/stop", TermConn.json("pid", pid),
                        ok -> net.ui.postDelayed(load[0], 600), e -> Toast.makeText(this, e, Toast.LENGTH_LONG).show()))
                    .setNegativeButton("Cancel", null).show());
                row.addView(stop);
                box.addView(row);
            }
            net.ui.postDelayed(load[0], 2000);                       // live while the sheet is open
        }, e -> { if (d.isShowing()) { box.removeAllViews(); box.addView(u.text(e, 14, u.mute)); } });
        load[0].run();
        d.setOnDismissListener(x -> net.ui.removeCallbacks(load[0]));
    }

    private static String ago(int s) {
        return s < 60 ? s + " s" : s < 3600 ? (s / 60) + " min" : (s / 3600) + " h " + (s % 3600 / 60) + " min";
    }

    // ---- plan usage (what /usage shows on the PC) ----------------------------------------------------------------------------
    /** The list: both agents; a Claude chat: Claude Code's. */
    private void showUsage() {
        if (chatScreen != null && chatScreen.getParent() != null) Usage.show(this, u, net, Usage.CLAUDE);
        else Usage.show(this, u, net, Usage.CLAUDE, Usage.CODEX);
    }

    // ---- photos in the chat: small here, full screen on a tap ---------------------------------------------------------------
    private final android.util.LruCache<String, android.graphics.Bitmap> thumbs = new android.util.LruCache<String, android.graphics.Bitmap>(24 << 20) {
        @Override protected int sizeOf(String k, android.graphics.Bitmap b) { return b.getByteCount(); }
    };

    /**
     * A photo from the transcript, at most 220 dp tall and 70% of the width (never full size), loaded off the main thread.
     * With its size known (w, h from the PC) the box has its final size before the photo arrives, so nothing moves.
     */
    private View thumb(String path, int w, int h) {
        ImageView iv = new ImageView(this);
        int maxW = (int) (getResources().getDisplayMetrics().widthPixels * 0.7f), maxH = u.dp(220);
        if (w > 0 && h > 0) {
            float k = Math.min(Math.min((float) maxW / w, (float) maxH / h), getResources().getDisplayMetrics().density);
            int bw = Math.max(1, Math.round(w * k)), bh = Math.max(1, Math.round(h * k));
            iv.setScaleType(ImageView.ScaleType.FIT_XY);
            iv.setMinimumWidth(bw); iv.setMaxWidth(bw); iv.setMinimumHeight(bh); iv.setMaxHeight(bh);
            iv.setAdjustViewBounds(true);
        } else {
            iv.setAdjustViewBounds(true);
            iv.setScaleType(ImageView.ScaleType.FIT_START);
            iv.setMaxHeight(maxH);
            iv.setMaxWidth(maxW);
            iv.setMinimumHeight(u.dp(48));
            iv.setMinimumWidth(u.dp(48));
        }
        iv.setBackground(u.round(u.surface2, 12));
        iv.setClipToOutline(true);
        iv.setContentDescription("Photo");
        iv.setOnClickListener(v -> fullImage(path));
        android.graphics.Bitmap have = thumbs.get(path);
        if (have != null) { iv.setImageBitmap(have); return iv; }
        final int want = u.dp(220);
        net.pool.execute(() -> {
            android.graphics.Bitmap b = decode(path, want);
            if (b != null) net.ui.post(() -> { thumbs.put(path, b); iv.setImageBitmap(b); });
        });
        return iv;
    }

    /** Fetches and decodes an image no larger than needed for `px` pixels on its shorter side. */
    private android.graphics.Bitmap decode(String path, int px) {
        try {
            byte[] data = net.bytes(path);
            android.graphics.BitmapFactory.Options o = new android.graphics.BitmapFactory.Options();
            o.inJustDecodeBounds = true;
            android.graphics.BitmapFactory.decodeByteArray(data, 0, data.length, o);
            int s = 1;
            while (Math.min(o.outWidth, o.outHeight) / (s * 2) >= px) s *= 2;
            o = new android.graphics.BitmapFactory.Options();
            o.inSampleSize = s;
            return android.graphics.BitmapFactory.decodeByteArray(data, 0, data.length, o);
        } catch (Exception e) { return null; }
    }

    private void fullImage(String path) {
        PhotoView iv = PhotoView.open(this, null);
        final int want = getResources().getDisplayMetrics().widthPixels;
        net.pool.execute(() -> {
            android.graphics.Bitmap b = decode(path, want);
            if (b != null) net.ui.post(() -> iv.setImageBitmap(b));
        });
    }

    private TextView block(String s) {
        TextView t = u.mono(s, 12f);
        t.setBackground(u.round(u.codeBg, 10));
        t.setPadding(u.dp(10), u.dp(8), u.dp(10), u.dp(8));
        return t;
    }

    private static String pretty(JSONObject o) {
        try { return o.toString(2); } catch (Exception e) { return o.toString(); }
    }

    /** A horizontally scrolling row of chips (model, permissions, effort, commands). */
    private final class HorizontalChips {
        final android.widget.HorizontalScrollView scroll = new android.widget.HorizontalScrollView(Main.this);
        final LinearLayout row = u.row();
        HorizontalChips() {
            scroll.setHorizontalScrollBarEnabled(false);
            row.setPadding(u.dp(12), u.dp(4), u.dp(12), 0);
            scroll.addView(row);
        }
    }
}
