package app.avs.code;

import android.app.Activity;
import android.net.Uri;
import android.graphics.Typeface;
import android.view.Gravity;
import android.view.View;
import android.view.inputmethod.EditorInfo;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.ScrollView;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Consumer;

/**
 * A Codex chat, native in AVS Code: the same codex app-server AVS's Codex tab uses, over /codex-ws (JSON-RPC requests
 * answered by id; Codex's notifications and questions pushed). It shows the thread's turns, streams Codex's reply,
 * shows commands and file edits as cards (a tap opens their output or diff), asks for approvals, and sends a message
 * as a new turn, or steers the running one when Codex is working. Settings match the Codex tab: no approval prompts,
 * full access.
 */
final class CodexScreen {
    private final Activity a;
    private final Ui u;
    private final Net net;
    private final Runnable back;
    final View root;
    private String threadId;                                     // null until the first message starts a thread
    private final String newCwd;
    private final CodexTurn turn = new CodexTurn();
    private int openGeneration;
    private final LinearLayout msgs, asks, liveRow;
    private final TextView liveLabel;
    private final java.util.Set<Integer> sending = new java.util.HashSet<>();
    private final ScrollView scroll;
    private final TextView titleView, status, limit;
    private final EditText input;
    private final ImageView sendBtn;
    private final Map<String, JSONObject> items = new LinkedHashMap<>();
    private final Map<String, View> views = new HashMap<>();
    private final java.util.Set<String> open = new java.util.HashSet<>();
    private final Map<Integer, Consumer<JSONObject>> calls = new HashMap<>();
    private final Map<Integer, JSONObject> pendingAsks = new LinkedHashMap<>();
    private final ExecutorService sender = Executors.newSingleThreadExecutor();
    private volatile Ws ws;
    private volatile boolean wanted;
    private int nextId = 1;
    private volatile Thread reader;
    private final Runnable deleted;
    private final android.content.SharedPreferences prefs;
    private final TextView procLine, attachedLine;
    private final android.widget.HorizontalScrollView chips;
    private final LinearLayout chipRow;
    private JSONArray models = new JSONArray(), skills = new JSONArray();
    private final java.util.List<String[]> attached = new java.util.ArrayList<>();   // {PC path, name, "image"|"file"}
    private int uploading;

    /** shell: opens the shared shell (Back returns here); deleted: after the chat is deleted (archived). */
    CodexScreen(Activity a, Ui u, Net net, String threadId, String title, String cwd, Runnable back, Runnable shell, Runnable deleted) {
        this.a = a; this.u = u; this.net = net; this.threadId = threadId; this.newCwd = cwd; this.back = back; this.deleted = deleted;
        this.prefs = a.getSharedPreferences("avs-code", 0);
        LinearLayout box = u.column();
        LinearLayout bar = u.row();
        bar.setPadding(u.dp(4), u.dp(6), u.dp(8), u.dp(6));
        bar.addView(icon(R.drawable.ic_back, "Back", v -> back.run()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        LinearLayout titles = u.column();
        titleView = u.bold(u.text(title == null || title.isEmpty() ? "New Codex chat" : title, 17, u.ink));
        titleView.setSingleLine(true);
        titleView.setEllipsize(android.text.TextUtils.TruncateAt.END);
        titles.addView(titleView);
        TextView sub = u.text("Codex" + (cwd == null || cwd.isEmpty() ? "" : " · " + cwd.replaceFirst("^/home/[^/]+", "~")), 12.5f, u.mute);
        sub.setSingleLine(true);
        titles.addView(sub);
        bar.addView(titles, Ui.weight(1));
        bar.addView(icon(R.drawable.ic_usage, "Usage", v -> Usage.show(a, u, net, Usage.CODEX)), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_terminal, "Shell", v -> shell.run()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        bar.addView(icon(R.drawable.ic_more, "More", v -> more()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        box.addView(bar);
        status = u.text("Connecting to Codex…", 12.5f, u.mute);
        status.setGravity(Gravity.CENTER);
        box.addView(status);

        msgs = u.column();
        msgs.setPadding(u.dp(14), u.dp(4), u.dp(14), u.dp(8));
        scroll = new ScrollView(a);
        scroll.setFillViewport(true);
        scroll.addView(msgs);
        box.addView(ChatScroll.wrap(u, scroll), new LinearLayout.LayoutParams(-1, 0, 1));
        limit = u.text("", 13, u.danger);                           // only when a Codex limit is at 90% or more
        limit.setPadding(u.dp(18), u.dp(4), u.dp(18), u.dp(4));
        limit.setVisibility(View.GONE);
        limit.setOnClickListener(v -> Usage.show(a, u, net, Usage.CODEX));
        box.addView(limit);
        procLine = u.text("", 13, u.dark ? 0xffe8b04c : 0xff9a5b00);       // its own colour, as in Claude chats
        procLine.setPadding(u.dp(18), u.dp(4), u.dp(18), u.dp(4));
        procLine.setVisibility(View.GONE);
        procLine.setOnClickListener(v -> showRunning());
        box.addView(procLine);
        asks = u.column();
        asks.setPadding(u.dp(12), 0, u.dp(12), 0);
        box.addView(u.capped(asks, 0.6f));      // a long question scrolls instead of running off the screen
        liveRow = u.row();
        liveRow.setPadding(u.dp(16), u.dp(4), u.dp(16), u.dp(4));
        liveRow.setGravity(Gravity.CENTER_VERTICAL);
        ProgressBar throbber = new ProgressBar(a);
        throbber.setIndeterminate(true);
        throbber.setIndeterminateTintList(android.content.res.ColorStateList.valueOf(u.acc));
        throbber.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        liveRow.addView(throbber, u.margins(u.dp(20), u.dp(20), 0, 0, 10, 0));
        liveLabel = u.text("", 13, u.mute);
        liveLabel.setAccessibilityLiveRegion(View.ACCESSIBILITY_LIVE_REGION_POLITE);
        liveRow.addView(liveLabel, Ui.weight(1));
        liveRow.setVisibility(View.GONE);
        box.addView(liveRow);
        attachedLine = u.text("", 13, u.acc);
        attachedLine.setPadding(u.dp(18), u.dp(2), u.dp(18), u.dp(2));
        attachedLine.setVisibility(View.GONE);
        attachedLine.setOnClickListener(v -> { attached.clear(); drawAttached(); });
        box.addView(attachedLine);
        chips = new android.widget.HorizontalScrollView(a);
        chips.setHorizontalScrollBarEnabled(false);
        chipRow = u.row();
        chipRow.setPadding(u.dp(12), u.dp(2), u.dp(12), 0);
        chips.addView(chipRow);
        box.addView(chips);
        drawChips();

        LinearLayout composer = u.row();
        composer.setPadding(u.dp(12), u.dp(6), u.dp(12), u.dp(10));
        composer.setGravity(Gravity.BOTTOM);
        ImageView plus = icon(R.drawable.ic_add, "Attach photos or files", v -> new android.app.AlertDialog.Builder(a)
            .setItems(new String[]{"Photos", "Files"}, (d, w) -> Main.pick(a, w == 0, Main.PICK_CODEX)).show());
        plus.setBackground(u.round(u.surface2, 26));
        LinearLayout.LayoutParams pp = new LinearLayout.LayoutParams(u.dp(52), u.dp(52));
        pp.rightMargin = u.dp(8);
        composer.addView(plus, pp);
        input = new EditText(a);
        input.setHint("Message Codex…");
        input.setTextColor(u.ink);
        input.setHintTextColor(u.mute);
        input.setTextSize(15.5f);
        input.setMaxLines(6);
        input.setBackground(u.round(u.surface2, 22));
        input.setPadding(u.dp(16), u.dp(12), u.dp(16), u.dp(12));
        input.setImeOptions(EditorInfo.IME_FLAG_NO_ENTER_ACTION);
        composer.addView(input, Ui.weight(1));
        sendBtn = icon(R.drawable.ic_send, "Send", v -> sendOrStop());
        input.addTextChangedListener(new android.text.TextWatcher() {
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
            public void onTextChanged(CharSequence s, int start, int before, int count) {}
            public void afterTextChanged(android.text.Editable s) { drawSend(); }
        });
        sendBtn.setColorFilter(u.onAcc);
        sendBtn.setBackground(u.round(u.acc, 26));
        LinearLayout.LayoutParams sp = new LinearLayout.LayoutParams(u.dp(52), u.dp(52));
        sp.leftMargin = u.dp(8);
        composer.addView(sendBtn, sp);
        box.addView(composer);
        root = box;
    }

    private ImageView icon(int res, String desc, View.OnClickListener l) {
        ImageView i = new ImageView(a);
        i.setImageResource(res);
        i.setColorFilter(u.ink);
        i.setContentDescription(desc);
        i.setScaleType(ImageView.ScaleType.CENTER);
        i.setOnClickListener(l);
        i.setBackground(u.round(0, 24));
        return i;
    }

    // ---- the connection ----------------------------------------------------------------------------------------------------
    void resume() {
        if (wanted && reader != null && reader.isAlive()) return;
        wanted = true;
        net.ui.removeCallbacks(checkTurn);
        net.ui.postDelayed(checkTurn, 8000);
        reader = new Thread(this::run, "codex");
        reader.start();
    }

    void pause() {
        wanted = false;
        net.ui.removeCallbacks(checkTurn);
        clearConnection();
        Ws w = ws;
        ws = null;
        if (w != null) sender.execute(w::close);
    }

    void destroy() { pause(); sender.shutdown(); }

    private void clearConnection() {
        openGeneration++;
        calls.clear();
        sending.clear();
        pendingAsks.clear();
        drawAsks();
        turn.set("");
        drawSend();
    }

    // Recover even if a terminal event was missed. This reads metadata only, never the transcript.
    private final Runnable checkTurn = new Runnable() {
        public void run() {
            if (!wanted) return;
            if (ws != null && threadId != null && turn.active()) {
                long version = turn.version();
                rpc("thread/read", TermConn.json("threadId", threadId, "includeTurns", false), r -> {
                    JSONObject th = r.optJSONObject("thread");
                    if (turn.version() == version && th != null && th.optString("id").equals(threadId))
                        statusChanged(th.optJSONObject("status"));
                });
            }
            net.ui.postDelayed(this, 8000);
        }
    };

    private void statusChanged(JSONObject state) {
        if (state != null && java.util.Arrays.asList("idle", "notLoaded", "systemError").contains(state.optString("type"))) {
            turn.set("");
            drawSend();
        }
    }

    private void run() {
        final Thread owner = Thread.currentThread();
        int wait = 500;
        while (wanted && owner == reader) {
            Ws w = null;
            try {
                String base = net.find();
                if (base.isEmpty()) throw new java.io.IOException("Cannot reach your PC");
                w = new Ws(base, "/codex-ws", "avs=" + app.avs.shared.PairedPing.access(net.prefs.getString("token", "")), 15000, net.factoryFor(base));
                w.setTimeout(60000);
                if (!wanted || owner != reader) break;
                final Ws current = w;
                ws = current;
                net.ui.post(() -> { if (wanted && ws == current) connected(); });
                wait = 500;
                while (wanted && owner == reader) {
                    Object m = w.read();
                    if (!(m instanceof String)) continue;
                    JSONObject j = new JSONObject((String) m);
                    net.ui.post(() -> { if (wanted && ws == current) incoming(j); });
                }
            } catch (Exception e) {
                if (!wanted || owner != reader) break;
                String why = e.getMessage() == null ? "Disconnected" : e.getMessage();
                net.ui.post(() -> { if (!wanted || reader != owner) return; clearConnection(); status.setVisibility(View.VISIBLE); status.setText("Reconnecting… " + why); });
            } finally {
                if (w != null) w.close();
                if (ws == w) ws = null;
            }
            try { Thread.sleep(wait); } catch (InterruptedException ie) { break; }
            wait = Math.min(wait * 2, 8000);
        }
    }

    private void rpc(String method, JSONObject params, Consumer<JSONObject> ok) {
        Ws w = ws;
        if (w == null) { Toast.makeText(a, "Not connected to Codex yet", Toast.LENGTH_SHORT).show(); return; }
        int id = nextId++;
        if (ok != null) calls.put(id, ok);
        if ("thread/start".equals(method) || "turn/start".equals(method)) {
            sending.add(id);
            drawLive();
        }
        String m = TermConn.json("id", id, "method", method, "params", params == null ? new JSONObject() : params).toString();
        sender.execute(() -> { try { w.sendText(m); } catch (Exception ignored) { } });
    }

    private void checkLimit() {
        net.async("GET", Usage.CODEX, null, r -> {
            String w = Usage.warning(r);
            limit.setText(w);
            limit.setVisibility(w.isEmpty() ? View.GONE : View.VISIBLE);
        }, null);
    }

    private void connected() {
        status.setVisibility(View.GONE);
        checkLimit();
        rpc("model/list", new JSONObject(), r -> { models = r.optJSONArray("data") == null ? new JSONArray() : r.optJSONArray("data"); drawChips(); });
        loadSkills(false);
        if (threadId != null) open();
    }

    // ---- events ------------------------------------------------------------------------------------------------------------
    private void incoming(JSONObject m) {
        if (m.has("id") && !m.has("method") && !m.has("ask")) {
            if (sending.remove(m.optInt("id"))) drawLive();
            Consumer<JSONObject> c = calls.remove(m.optInt("id"));
            JSONObject err = m.optJSONObject("error");
            if (err != null) { Toast.makeText(a, err.optString("message", "Codex failed"), Toast.LENGTH_LONG).show(); return; }
            if (c != null) c.accept(m.optJSONObject("result") == null ? new JSONObject() : m.optJSONObject("result"));
            return;
        }
        if (m.has("ask")) { pendingAsks.put(m.optInt("ask"), m); drawAsks(); return; }
        JSONObject p = m.optJSONObject("params") == null ? new JSONObject() : m.optJSONObject("params");
        String method = m.optString("method");
        boolean mine = threadId != null && threadId.equals(p.optString("threadId"));
        switch (method) {
            case "serverRequest/resolved": pendingAsks.remove(p.optInt("requestId")); drawAsks(); break;
            case "avs/stopped": sending.clear(); turn.set(""); drawSend(); status.setVisibility(View.VISIBLE); status.setText("Codex stopped on the PC"); break;
            case "avs/started": status.setVisibility(View.GONE); break;
            case "account/rateLimits/updated": checkLimit(); break;
            case "thread/status/changed": if (mine) statusChanged(p.optJSONObject("status")); break;
            case "turn/started": if (mine) { turn.set(p.optJSONObject("turn").optString("id")); drawSend(); } break;
            case "turn/completed":
                if (!mine) break;
                JSONObject t = p.optJSONObject("turn");
                turn.completed(t == null ? "" : t.optString("id"));
                drawRunning();
                if (t != null && "failed".equals(t.optString("status")) && t.optJSONObject("error") != null)
                    Toast.makeText(a, t.optJSONObject("error").optString("message", "The turn failed"), Toast.LENGTH_LONG).show();
                drawSend();
                break;
            case "item/started": case "item/completed":
                if (!mine) break;
                JSONObject item = p.optJSONObject("item");
                if (item != null && "userMessage".equals(item.optString("type"))) dropLocal();   // the real one replaces the copy
                put(item);
                drawRunning();
                break;
            case "item/agentMessage/delta":
                if (!mine) break;
                JSONObject it = items.get(p.optString("itemId"));
                try {
                    if (it == null) put(new JSONObject().put("type", "agentMessage").put("id", p.optString("itemId")).put("text", p.optString("delta")));
                    else { it.put("text", it.optString("text") + p.optString("delta")); redraw(it); }
                } catch (Exception ignored) { }
                break;
            case "item/commandExecution/outputDelta": {
                JSONObject c = items.get(p.optString("itemId"));
                if (c != null) try { c.put("aggregatedOutput", c.optString("aggregatedOutput") + p.optString("delta")); if (open.contains(c.optString("id"))) redraw(c); } catch (Exception ignored) { }
                break;
            }
            case "thread/name/updated": if (mine) titleView.setText(p.optString("threadName", titleView.getText().toString())); break;
            case "error":
                if (!p.has("threadId") || mine) {
                    JSONObject e = p.optJSONObject("error");
                    Toast.makeText(a, e != null ? e.optString("message") : p.optString("message", "Codex reported an error"), Toast.LENGTH_LONG).show();
                }
                break;
        }
    }

    // ---- the thread --------------------------------------------------------------------------------------------------------
    private void open() {
        final int generation = ++openGeneration;
        turn.set("");
        drawSend();
        long version = turn.version();
        rpc("thread/resume", TermConn.json("threadId", threadId, "excludeTurns", true), null);
        rpc("thread/read", TermConn.json("threadId", threadId, "includeTurns", true), r -> {
            if (generation != openGeneration) return;
            items.clear(); views.clear(); previews.clear(); msgs.removeAllViews();
            JSONObject th = r.optJSONObject("thread");
            JSONArray turns = th == null ? null : th.optJSONArray("turns");
            for (int i = 0; turns != null && i < turns.length(); i++) {
                JSONObject t = turns.optJSONObject(i);
                JSONArray its = t.optJSONArray("items");
                for (int k = 0; its != null && k < its.length(); k++) put(its.optJSONObject(k));
            }
            JSONObject last = turns == null ? null : turns.optJSONObject(turns.length() - 1);
            JSONObject state = th == null ? null : th.optJSONObject("status");
            turn.restore(version, state == null ? "" : state.optString("type"), last == null ? "" : last.optString("id"),
                last != null && "inProgress".equals(last.optString("status")));
            drawSend();
            scroll.post(() -> scroll.fullScroll(View.FOCUS_DOWN));
        });
    }

    private void sendOrStop() {
        String text = input.getText().toString().trim();
        if (uploading > 0) { Toast.makeText(a, "Still sending your files to the PC…", Toast.LENGTH_SHORT).show(); return; }
        if (text.isEmpty() && attached.isEmpty()) {
            if (turn.active()) rpc("turn/interrupt", TermConn.json("threadId", threadId, "turnId", turn.id()), null);
            return;
        }
        if (text.startsWith("/") && attached.isEmpty() && command(text)) { input.setText(""); return; }
        input.setText("");
        StringBuilder full = new StringBuilder(text.isEmpty() ? "Have a look at the attached files." : text);
        JSONArray in = new JSONArray(), shown = new JSONArray();
        StringBuilder files = new StringBuilder();
        for (String[] f : attached) if (!"image".equals(f[2])) files.append(files.length() > 0 ? ", " : "").append(f[0]);
        if (files.length() > 0) full.append("\n\n[Attached files: ").append(files).append("]");
        in.put(TermConn.json("type", "text", "text", full.toString(), "text_elements", new JSONArray()));
        for (String[] f : attached) if ("image".equals(f[2])) {           // photos go to Codex as images (it can see them)
            in.put(TermConn.json("type", "localImage", "path", f[0]));
            shown.put(TermConn.json("type", "localImage", "path", f[0]));
        }
        shown.put(TermConn.json("type", "text", "text", full.toString()));
        attached.clear(); drawAttached();
        try { put(new JSONObject().put("type", "userMessage").put("id", "local-" + java.util.UUID.randomUUID()).put("content", shown).put("local", true)); }
        catch (Exception ignored) { }
        if (turn.active()) {                                    // Codex is working: add it to the running turn
            rpc("turn/steer", TermConn.json("threadId", threadId, "expectedTurnId", turn.id(), "input", in), null);
            return;
        }
        if (threadId == null) newThreadThen(in);
        else startTurn(in);
    }

    private void startTurn(JSONArray in) {
        JSONObject t = TermConn.json("threadId", threadId, "approvalPolicy", "never",
            "sandboxPolicy", TermConn.json("type", "dangerFullAccess"), "input", in);
        try {
            if (!setting("model").isEmpty()) t.put("model", setting("model"));
            if (!setting("effort").isEmpty()) t.put("effort", setting("effort"));
        } catch (Exception ignored) { }
        rpc("turn/start", t, null);
    }

    /** The copy shown while sending (id "local-…") goes when Codex's own userMessage arrives. */
    private void dropLocal() {
        for (java.util.Iterator<Map.Entry<String, JSONObject>> i = items.entrySet().iterator(); i.hasNext(); ) {
            Map.Entry<String, JSONObject> e = i.next();
            if (!e.getKey().startsWith("local-")) continue;
            View v = views.remove(e.getKey());
            if (v != null) msgs.removeView(v);
            i.remove();
        }
    }

    // ---- settings: model and effort (kept per chat; a new chat uses the last ones) ------------------------------------------
    private String key() { return threadId == null ? "codex-new" : "codex:" + threadId; }

    private String setting(String k) {
        String v = prefs.getString(k + ":" + key(), null);
        return v != null ? v : prefs.getString(k + ":codex-last", "");
    }

    private void set(String k, String v) {
        prefs.edit().putString(k + ":" + key(), v).putString(k + ":codex-last", v).apply();
        drawChips();
    }

    private JSONObject model() {
        String id = setting("model");
        JSONObject def = null;
        for (int i = 0; i < models.length(); i++) {
            JSONObject m = models.optJSONObject(i);
            if (m.optString("id").equals(id)) return m;
            if (m.optBoolean("isDefault")) def = m;
        }
        return def;
    }

    private void drawChips() {
        chipRow.removeAllViews();
        JSONObject m = model();
        chip(m == null ? "Model" : m.optString("displayName", m.optString("id")), v -> pickModel());
        String eff = setting("effort");
        chip(eff.isEmpty() ? "Effort" : "Effort: " + eff, v -> pickEffort());
        chip("/", v -> pickCommand());
    }

    private void chip(String label, View.OnClickListener l) {
        TextView t = u.text(label, 13.5f, u.ink);
        t.setPadding(u.dp(14), u.dp(7), u.dp(14), u.dp(7));
        t.setBackground(u.round(u.surface2, 16));
        t.setOnClickListener(l);
        LinearLayout.LayoutParams lp = new LinearLayout.LayoutParams(-2, -2);
        lp.rightMargin = u.dp(8);
        chipRow.addView(t, lp);
    }

    private void pickModel() {
        final java.util.List<JSONObject> ms = new java.util.ArrayList<>();
        java.util.List<String> labels = new java.util.ArrayList<>();
        for (int i = 0; i < models.length(); i++) {
            JSONObject m = models.optJSONObject(i);
            if (m.optBoolean("hidden")) continue;
            ms.add(m);
            labels.add(m.optString("displayName", m.optString("id")) + (m.optBoolean("isDefault") ? "  (default)" : ""));
        }
        if (ms.isEmpty()) { Toast.makeText(a, "Codex has not listed its models yet", Toast.LENGTH_SHORT).show(); return; }
        new android.app.AlertDialog.Builder(a).setTitle("Model").setItems(labels.toArray(new String[0]), (d, w) -> set("model", ms.get(w).optString("id"))).show();
    }

    private void pickEffort() {
        JSONObject m = model();
        JSONArray es = m == null ? null : m.optJSONArray("supportedReasoningEfforts");
        final java.util.List<String> opts = new java.util.ArrayList<>();
        opts.add("");
        for (int i = 0; es != null && i < es.length(); i++) opts.add(es.optJSONObject(i).optString("reasoningEffort"));
        java.util.List<String> labels = new java.util.ArrayList<>();
        for (String o : opts) labels.add(o.isEmpty() ? "Model's default" + (m == null ? "" : " (" + m.optString("defaultReasoningEffort") + ")") : o);
        new android.app.AlertDialog.Builder(a).setTitle("Effort").setItems(labels.toArray(new String[0]), (d, w) -> set("effort", opts.get(w))).show();
    }

    // ---- slash commands: Codex's own (as in AVS's Codex tab) and its skills -----------------------------------------------
    private static final String[][] BUILTIN = {
        {"model", "Choose the model"}, {"effort", "Choose the reasoning effort"}, {"compact", "Summarize the chat to free up context"},
        {"review", "Review uncommitted changes (or: /review what to look for)"}, {"rename", "Rename this chat (/rename new name)"},
        {"fork", "Copy this chat into a new one"}, {"stop", "Stop the current reply"}, {"usage", "Plan limits"},
        {"reload", "Pick up new or changed skills"}};

    private void loadSkills(boolean say) {
        JSONObject q = TermConn.json("forceReload", say);
        try { String c = threadCwd(); if (!c.isEmpty()) q.put("cwds", new JSONArray().put(c)); } catch (Exception ignored) { }
        rpc("skills/list", q, r -> {
            JSONArray out = new JSONArray();
            java.util.Set<String> seen = new java.util.HashSet<>();
            JSONArray d = r.optJSONArray("data");
            for (int i = 0; d != null && i < d.length(); i++) {
                JSONArray ks = d.optJSONObject(i).optJSONArray("skills");
                for (int k = 0; ks != null && k < ks.length(); k++) {
                    JSONObject sk = ks.optJSONObject(k);
                    if (sk.optBoolean("enabled", true) && seen.add(sk.optString("name"))) out.put(sk);
                }
            }
            skills = out;
            if (say) Toast.makeText(a, "Reloaded: " + out.length() + " skills", Toast.LENGTH_SHORT).show();
        });
    }

    private String threadCwd() { return newCwd == null ? "" : newCwd; }

    private void pickCommand() {
        final java.util.List<String> names = new java.util.ArrayList<>();
        java.util.List<String> labels = new java.util.ArrayList<>();
        for (String[] b : BUILTIN) { names.add(b[0]); labels.add("/" + b[0] + "  ·  " + b[1]); }
        for (int i = 0; i < skills.length(); i++) {
            JSONObject k = skills.optJSONObject(i);
            names.add(k.optString("name"));
            String dsc = k.optString("shortDescription", k.optString("description"));
            labels.add("/" + k.optString("name") + "  ·  skill" + (dsc.isEmpty() ? "" : ": " + dsc.split("\n")[0]));
        }
        new android.app.AlertDialog.Builder(a).setTitle("Commands").setItems(labels.toArray(new String[0]), (d, w) -> {
            input.setText("/" + names.get(w) + " ");
            input.setSelection(input.getText().length());
        }).show();
    }

    /** A typed /command: true when it was one (run here, or a skill turn started); false to send it as a message. */
    private boolean command(String text) {
        String[] parts = text.substring(1).split("\\s+", 2);
        String name = parts[0], args = parts.length > 1 ? parts[1].trim() : "";
        boolean chat = threadId != null;
        switch (name) {
            case "model": pickModel(); return true;
            case "effort": pickEffort(); return true;
            case "usage": Usage.show(a, u, net, Usage.CODEX); return true;
            case "reload": loadSkills(true); return true;
            case "stop": if (turn.active()) rpc("turn/interrupt", TermConn.json("threadId", threadId, "turnId", turn.id()), null); return true;
            case "compact":
                if (!chat) break;
                rpc("thread/compact/start", TermConn.json("threadId", threadId), r -> Toast.makeText(a, "Compacting…", Toast.LENGTH_SHORT).show());
                return true;
            case "review":
                if (!chat) break;
                rpc("review/start", TermConn.json("threadId", threadId, "target", args.isEmpty() ? TermConn.json("type", "uncommittedChanges")
                    : TermConn.json("type", "custom", "instructions", args), "delivery", "inline"), null);
                return true;
            case "rename":
                if (!chat || args.isEmpty()) break;
                rpc("thread/name/set", TermConn.json("threadId", threadId, "name", args), r -> titleView.setText(args));
                return true;
            case "fork":
                if (!chat) break;
                rpc("thread/fork", TermConn.json("threadId", threadId), r -> {
                    JSONObject th = r.optJSONObject("thread");
                    if (th != null) { threadId = th.optString("id"); titleView.setText(th.optString("name", "Fork")); open(); Toast.makeText(a, "Forked: you are in the copy", Toast.LENGTH_SHORT).show(); }
                });
                return true;
        }
        for (int i = 0; i < skills.length(); i++) {                 // a skill: a turn with it attached
            JSONObject k = skills.optJSONObject(i);
            if (!k.optString("name").equals(name)) continue;
            if (turn.active()) { Toast.makeText(a, "Wait for the reply, or /stop it", Toast.LENGTH_SHORT).show(); return true; }
            JSONArray in = new JSONArray().put(TermConn.json("type", "text", "text", "$" + name + (args.isEmpty() ? "" : " " + args), "text_elements", new JSONArray()))
                .put(TermConn.json("type", "skill", "name", name, "path", k.optString("path")));
            try { put(new JSONObject().put("type", "userMessage").put("id", "local-" + java.util.UUID.randomUUID())
                .put("content", new JSONArray().put(TermConn.json("type", "text", "text", text)))); } catch (Exception ignored) { }
            if (threadId == null) newThreadThen(in); else startTurn(in);
            return true;
        }
        if (!chat && java.util.Arrays.asList("compact", "review", "rename", "fork").contains(name)) {
            Toast.makeText(a, "Start the chat first", Toast.LENGTH_SHORT).show();
            return true;
        }
        return false;
    }

    private void newThreadThen(JSONArray in) {
        JSONObject start = TermConn.json("approvalPolicy", "never", "sandbox", "danger-full-access");
        try {
            if (newCwd != null && !newCwd.isEmpty()) start.put("cwd", newCwd);
            if (!setting("model").isEmpty()) start.put("model", setting("model"));
        } catch (Exception ignored) { }
        rpc("thread/start", start, r -> {
            JSONObject th = r.optJSONObject("thread");
            if (th == null) return;
            String prevKey = key();
            threadId = th.optString("id");
            for (String k : new String[]{"model", "effort"}) {          // the new chat keeps what was chosen before it existed
                String v = prefs.getString(k + ":" + prevKey, null);
                if (v != null) prefs.edit().putString(k + ":" + key(), v).apply();
            }
            startTurn(in);
        });
    }

    // ---- More --------------------------------------------------------------------------------------------------------------
    private void more() {
        String[] items = {"Reload this chat", "Rename…", "Compact", "Review uncommitted changes", "Delete this chat"};
        new android.app.AlertDialog.Builder(a).setItems(items, (d, w) -> {
            if (threadId == null) { Toast.makeText(a, "Start the chat first", Toast.LENGTH_SHORT).show(); return; }
            if (w == 0) open();
            else if (w == 1) {
                EditText e = new EditText(a);
                e.setText(titleView.getText());
                new android.app.AlertDialog.Builder(a).setTitle("Rename").setView(e).setPositiveButton("Rename", (x, y) -> command("/rename " + e.getText()))
                    .setNegativeButton("Cancel", null).show();
            } else if (w == 2) command("/compact");
            else if (w == 3) command("/review");
            else new android.app.AlertDialog.Builder(a).setTitle("Delete this Codex chat?").setMessage(titleView.getText())
                .setPositiveButton("Delete", (x, y) -> net.async("POST", "/api/codex/archive", TermConn.json("id", threadId), r -> deleted.run(),
                    e2 -> Toast.makeText(a, e2, Toast.LENGTH_LONG).show())).setNegativeButton("Cancel", null).show();
        }).show();
    }

    // ---- what Codex is running: commands still in progress in this chat -------------------------------------------------
    private java.util.List<JSONObject> runningCommands() {
        java.util.List<JSONObject> out = new java.util.ArrayList<>();
        for (JSONObject it : items.values())
            if ("commandExecution".equals(it.optString("type")) && "inProgress".equals(it.optString("status"))) out.add(it);
        return out;
    }

    private void drawRunning() {
        int n = runningCommands().size();
        procLine.setVisibility(n > 0 ? View.VISIBLE : View.GONE);
        procLine.setText("⚙  " + n + (n == 1 ? " command" : " commands") + " running on the PC  ·  see");
    }

    private void showRunning() {
        LinearLayout box = u.column();
        box.setPadding(u.dp(18), u.dp(6), u.dp(18), u.dp(4));
        for (JSONObject it : runningCommands()) {
            TextView c = u.mono(it.optString("command").replaceFirst("^\\S*/(?:ba|z)?sh -lc '?", "").replaceFirst("'$", ""), 12.5f);
            c.setMaxLines(4);
            box.addView(c, u.margins(-1, -2, 0, 6, 0, 6));
        }
        if (box.getChildCount() == 0) box.addView(u.text("Nothing is running for this chat right now.", 14, u.mute));
        android.app.AlertDialog.Builder b = new android.app.AlertDialog.Builder(a).setTitle("Running on the PC").setView(box).setPositiveButton("Close", null);
        if (turn.active()) b.setNegativeButton("Stop the reply", (d, w) -> rpc("turn/interrupt", TermConn.json("threadId", threadId, "turnId", turn.id()), null));
        b.show();
    }

    // ---- attachments: photos go to Codex as images, other files are named in the message -------------------------------
    void picked(java.util.List<android.net.Uri> uris) {
        for (android.net.Uri uri : uris) {
            final String name = Main.displayName(a, uri);
            String type = a.getContentResolver().getType(uri);
            final boolean image = type != null && type.startsWith("image/");
            uploading++;
            drawAttached();
            net.pool.execute(() -> {
                try {
                    String path = net.upload(a.getContentResolver(), uri, name);
                    net.ui.post(() -> { uploading--; attached.add(new String[]{path, name, image ? "image" : "file"}); drawAttached(); });
                } catch (Exception e) {
                    net.ui.post(() -> { uploading--; drawAttached(); Toast.makeText(a, name + ": " + e.getMessage(), Toast.LENGTH_LONG).show(); });
                }
            });
        }
    }

    void addPhoto(String path, String name) {
        attached.add(new String[]{path, name, "image"});
        drawAttached();
        drawSend();
    }

    private void drawAttached() {
        drawSend();
        int n = attached.size();
        attachedLine.setVisibility(n > 0 || uploading > 0 ? View.VISIBLE : View.GONE);
        attachedLine.setText(uploading > 0 ? "Sending " + uploading + (uploading == 1 ? " file" : " files") + " to the PC…"
            : n + (n == 1 ? " attachment" : " attachments") + " ready  ·  tap to remove");
    }

    private void drawLive() {
        boolean waiting = false;
        for (JSONObject ask : pendingAsks.values()) {
            JSONObject params = ask.optJSONObject("params");
            if (threadId != null && params != null && threadId.equals(params.optString("threadId"))) {
                waiting = true;
                break;
            }
        }
        String label = turn.activity(!sending.isEmpty(), waiting);
        if (!label.contentEquals(liveLabel.getText())) liveLabel.setText(label);
        liveRow.setVisibility(label.isEmpty() ? View.GONE : View.VISIBLE);
    }

    private void drawSend() {
        drawLive();
        boolean busy = turn.active();
        boolean stop = turn.showStop(input.getText().toString(), !attached.isEmpty() || uploading > 0);
        sendBtn.setImageResource(stop ? R.drawable.ic_stop : R.drawable.ic_send);
        sendBtn.setContentDescription(stop ? "Stop" : "Send");
        input.setHint(busy ? "Add to what Codex is doing…" : "Message Codex…");
    }

    // ---- items -------------------------------------------------------------------------------------------------------------
    private void put(JSONObject it) {
        if (it == null) return;
        String id = it.optString("id");
        JSONObject old = items.get(id);
        if (old != null) {
            try { for (java.util.Iterator<String> k = it.keys(); k.hasNext(); ) { String key = k.next(); old.put(key, it.get(key)); } } catch (Exception ignored) { }
            redraw(old);
            return;
        }
        items.put(id, it);
        View v = build(it);
        if (v == null) return;
        boolean atEnd = !scroll.canScrollVertically(1);
        views.put(id, v);
        msgs.addView(v);
        if (atEnd) scroll.post(() -> scroll.fullScroll(View.FOCUS_DOWN));
    }

    private void redraw(JSONObject it) {
        View old = views.get(it.optString("id"));
        View v = build(it);
        if (old == null || v == null) return;
        int at = msgs.indexOfChild(old);
        if (at < 0) return;
        boolean atEnd = !scroll.canScrollVertically(1);
        msgs.removeViewAt(at);
        msgs.addView(v, at);
        views.put(it.optString("id"), v);
        if (atEnd) scroll.post(() -> scroll.fullScroll(View.FOCUS_DOWN));
    }

    private View build(JSONObject it) {
        FrameLayout wrap = new FrameLayout(a);
        wrap.setPadding(0, u.dp(6), 0, u.dp(6));
        switch (it.optString("type")) {
            case "userMessage": {
                StringBuilder sb = new StringBuilder();
                JSONArray c = it.optJSONArray("content");
                for (int i = 0; c != null && i < c.length(); i++) if ("text".equals(c.optJSONObject(i).optString("type"))) {
                    if (sb.length() > 0) sb.append('\n');
                    sb.append(c.optJSONObject(i).optString("text"));
                }
                LinearLayout col = u.column();
                col.setGravity(Gravity.END);
                for (int i = 0; c != null && i < c.length(); i++) {        // photos: small, full screen on a tap
                    JSONObject ci = c.optJSONObject(i);
                    String kind = ci.optString("type");
                    if ("localImage".equals(kind)) col.addView(thumb("/api/cc/file?path=" + Uri.encode(ci.optString("path")), null), u.margins(-2, -2, 0, 0, 0, 6));
                    else if ("image".equals(kind) && ci.optString("url").startsWith("data:image")) col.addView(thumb(null, ci.optString("url")), u.margins(-2, -2, 0, 0, 0, 6));
                }
                TextView t = u.text(sb.toString(), 15.5f, u.ink);
                t.setTextIsSelectable(true);
                t.setBackground(u.round(u.bubble, 20));
                t.setPadding(u.dp(14), u.dp(10), u.dp(14), u.dp(10));
                if (it.optBoolean("local")) t.setAlpha(0.7f);
                if (sb.length() > 0) col.addView(t);
                if (it.optBoolean("local")) col.addView(u.text(!turn.active() ? "Sending…" : "Added to what Codex is doing", 11.5f, u.mute), u.margins(-2, -2, 0, 3, 4, 0));
                FrameLayout.LayoutParams lp = new FrameLayout.LayoutParams(-2, -2, Gravity.END);
                lp.leftMargin = u.dp(48);
                wrap.addView(col, lp);
                return wrap;
            }
            case "agentMessage": case "plan":
                int[] index = {0};
                wrap.addView(Md.render(u, it.optString("text"), (src, alt) ->
                    preview(it.optString("id") + ":" + index[0]++, src, alt)));
                return wrap;
            case "imageView": {
                String path = it.optString("path");
                View photo = preview(it.optString("id"), path, new java.io.File(path).getName());
                if (photo == null) return null;
                wrap.addView(photo, new FrameLayout.LayoutParams(-2, -2));
                return wrap;
            }
            case "imageGeneration":
                if (it.optString("result").isEmpty()) { wrap.setVisibility(View.GONE); return wrap; }
                wrap.addView(thumb(null, "data:image/png;base64," + it.optString("result")));
                return wrap;
            case "commandExecution": {
                String cmd = it.optString("command").replaceFirst("^\\S*/(?:ba|z)?sh -lc '?", "").replaceFirst("'$", "");
                boolean run = "inProgress".equals(it.optString("status"));
                String body = "$ " + it.optString("command") + (it.optString("aggregatedOutput").isEmpty() ? "" : "\n" + tail(it.optString("aggregatedOutput")))
                    + (it.optInt("exitCode", 0) != 0 ? "\nexit " + it.optInt("exitCode") : "");
                wrap.addView(card(it, run ? "Running" : "Ran", cmd, run, body));
                return wrap;
            }
            case "fileChange": {
                JSONArray ch = it.optJSONArray("changes");
                int n = ch == null ? 0 : ch.length();
                String what = n == 1 ? ch.optJSONObject(0).optString("path").replaceFirst(".*/", "") : n + " files";
                StringBuilder diff = new StringBuilder();
                for (int i = 0; i < n; i++) diff.append(ch.optJSONObject(i).optString("path")).append('\n').append(ch.optJSONObject(i).optString("diff")).append('\n');
                wrap.addView(card(it, "Edited", what, "inProgress".equals(it.optString("status")), diff.toString()));
                return wrap;
            }
            case "mcpToolCall":
                wrap.addView(card(it, it.optString("server"), it.optString("tool"), "inProgress".equals(it.optString("status")), String.valueOf(it.opt("arguments"))));
                return wrap;
            case "reasoning": {                                         // "Thinking", collapsed as in Claude chats
                StringBuilder sb = new StringBuilder();
                for (String k : new String[]{"summary", "content"}) {
                    JSONArray xs = it.optJSONArray(k);
                    for (int i = 0; xs != null && i < xs.length(); i++) {
                        Object x = xs.opt(i);
                        String tx = x instanceof JSONObject ? ((JSONObject) x).optString("text") : String.valueOf(x);
                        if (!tx.trim().isEmpty()) sb.append(sb.length() > 0 ? "\n\n" : "").append(tx.trim());
                    }
                    if (sb.length() > 0) break;
                }
                if (sb.length() == 0) return null;
                String id = it.optString("id");
                TextView t = u.text(open.contains(id) ? sb.toString() : "Thinking", 13, u.mute);
                t.setTypeface(Typeface.create("sans-serif", Typeface.ITALIC));
                t.setOnClickListener(v -> { if (!open.remove(id)) open.add(id); redraw(it); });
                wrap.addView(t);
                return wrap;
            }
            default:
                return null;                                         // the rest: not shown
        }
    }

    // A streaming reply is rebuilt on each delta. Reuse the view and its in-flight request.
    private final java.util.Map<String, View> previews = new java.util.HashMap<>();

    private View preview(String key, String src, String alt) {
        String path = src.startsWith("file:///") || src.startsWith("sandbox:/") ? Uri.parse(src).getPath() : src;
        if (path == null || !path.startsWith("/") || !path.contains("/code-inbox/")) return null;
        // The host resolves the path and enforces the inbox boundary. Never fetch arbitrary Markdown URLs.
        View photo = previews.get(key);
        if (photo == null || !path.equals(photo.getTag())) {
            photo = thumb("/api/cc/file?path=" + Uri.encode(path), null);
            photo.setTag(path);
            previews.put(key, photo);
        }
        if (photo.getParent() instanceof android.view.ViewGroup parent) parent.removeView(photo);
        photo.setContentDescription(alt);
        return photo;
    }

    /** A photo: from the PC (path, AVS Code's inbox) or inline (a data: URL); at most 220 dp tall; full screen on a tap. */
    private View thumb(String path, String dataUrl) {
        ImageView iv = new ImageView(a);
        iv.setAdjustViewBounds(true);
        iv.setMaxHeight(u.dp(220));
        iv.setMaxWidth((int) (a.getResources().getDisplayMetrics().widthPixels * 0.7f));
        iv.setMinimumHeight(u.dp(48));
        iv.setMinimumWidth(u.dp(48));
        iv.setBackground(u.round(u.surface2, 12));
        iv.setClipToOutline(true);
        final android.graphics.Bitmap[] full = new android.graphics.Bitmap[1];
        iv.setOnClickListener(v -> {
            if (full[0] == null) return;
            PhotoView.open(a, full[0]);
        });
        net.pool.execute(() -> {
            try {
                byte[] data = path != null ? net.bytes(path)
                    : android.util.Base64.decode(dataUrl.substring(dataUrl.indexOf(',') + 1), android.util.Base64.DEFAULT);
                android.graphics.BitmapFactory.Options o = new android.graphics.BitmapFactory.Options();
                o.inSampleSize = 1;
                android.graphics.BitmapFactory.Options b = new android.graphics.BitmapFactory.Options();
                b.inJustDecodeBounds = true;
                android.graphics.BitmapFactory.decodeByteArray(data, 0, data.length, b);
                int want = a.getResources().getDisplayMetrics().widthPixels;
                while (Math.min(b.outWidth, b.outHeight) / (o.inSampleSize * 2) >= want) o.inSampleSize *= 2;
                android.graphics.Bitmap bm = android.graphics.BitmapFactory.decodeByteArray(data, 0, data.length, o);
                net.ui.post(() -> { full[0] = bm; iv.setImageBitmap(bm); });
            } catch (Exception ignored) { }
        });
        return iv;
    }

    private static String tail(String s) { return s.length() > 6000 ? "…" + s.substring(s.length() - 6000) : s; }

    private View card(JSONObject it, String verb, String what, boolean run, String body) {
        String id = it.optString("id");
        boolean bad = "failed".equals(it.optString("status")) || "declined".equals(it.optString("status"));
        LinearLayout c = u.column();
        c.setBackground(u.round(u.card, 14));
        c.setPadding(u.dp(12), u.dp(9), u.dp(12), u.dp(9));
        LinearLayout head = u.row();
        head.addView(u.bold(u.text(verb, 13.5f, bad ? u.danger : u.acc)));
        TextView s = u.text(what.replace('\n', ' '), 13.5f, u.mute);
        s.setSingleLine(true);
        s.setEllipsize(android.text.TextUtils.TruncateAt.END);
        head.addView(s, u.margins(0, -2, 8, 0, 0, 0));
        ((LinearLayout.LayoutParams) s.getLayoutParams()).weight = 1;
        if (run) head.addView(new ProgressBar(a), new LinearLayout.LayoutParams(u.dp(16), u.dp(16)));
        c.addView(head);
        if (open.contains(id)) {
            TextView b = u.mono(body, 12f);
            b.setBackground(u.round(u.codeBg, 10));
            b.setPadding(u.dp(10), u.dp(8), u.dp(10), u.dp(8));
            b.setTextIsSelectable(true);
            c.addView(b, u.margins(-1, -2, 0, 8, 0, 0));
        }
        c.setOnClickListener(v -> { if (!open.remove(id)) open.add(id); redraw(it); });
        return c;
    }

    // ---- Codex's questions (approvals; with "never" they rarely come) -----------------------------------------------------
    private void drawAsks() {
        drawLive();
        asks.removeAllViews();
        for (Map.Entry<Integer, JSONObject> e : pendingAsks.entrySet()) {
            int id = e.getKey();
            JSONObject m = e.getValue(), p = m.optJSONObject("params") == null ? new JSONObject() : m.optJSONObject("params");
            String method = m.optString("method");
            LinearLayout c = u.column();
            c.setBackground(u.round(u.card, 16));
            c.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
            boolean cmd = method.endsWith("commandExecution/requestApproval"), file = method.endsWith("fileChange/requestApproval");
            if (method.endsWith("tool/requestUserInput")) { asks.addView(questions(id, p), u.margins(-1, -2, 0, 4, 0, 4)); continue; }
            c.addView(u.bold(u.text(cmd ? "Run a command?" : file ? "Edit files?" : "Codex is asking", 15, u.ink)));
            String detail = cmd ? p.optString("command") : file ? p.optString("reason", "Codex wants to change files.") : method;
            TextView d = u.mono(detail, 12.5f);
            c.addView(d, u.margins(-1, -2, 0, 6, 0, 8));
            LinearLayout btns = u.row();
            btns.addView(u.button("Decline", false, v -> answer(id, "decline")), Ui.weight(1));
            if (cmd || file) {
                LinearLayout.LayoutParams lp = Ui.weight(1);
                lp.leftMargin = u.dp(8);
                btns.addView(u.button("Allow", true, v -> answer(id, "accept")), lp);
            }
            c.addView(btns, new LinearLayout.LayoutParams(-1, u.dp(46)));
            asks.addView(c, u.margins(-1, -2, 0, 4, 0, 4));
        }
    }

    /** Codex asks the person something (requestUserInput): each question with its options and a text box. */
    private View questions(int id, JSONObject p) {
        LinearLayout c = u.column();
        c.setBackground(u.round(u.card, 16));
        c.setPadding(u.dp(14), u.dp(12), u.dp(14), u.dp(12));
        JSONArray qs = p.optJSONArray("questions");
        final Map<String, EditText> typed = new HashMap<>();
        final Map<String, String> picked = new HashMap<>();
        for (int i = 0; qs != null && i < qs.length(); i++) {
            JSONObject q = qs.optJSONObject(i);
            String qid = q.optString("id");
            if (!q.optString("header").isEmpty()) c.addView(u.text(q.optString("header").toUpperCase(), 11.5f, u.acc), u.margins(-1, -2, 0, i == 0 ? 0 : 12, 0, 2));
            c.addView(u.text(q.optString("question"), 15, u.ink));
            JSONArray os = q.optJSONArray("options");
            final java.util.List<TextView> opts = new java.util.ArrayList<>();
            for (int k = 0; os != null && k < os.length(); k++) {
                JSONObject o = os.optJSONObject(k);
                TextView ot = u.text(o.optString("label") + (o.optString("description").isEmpty() ? "" : "\n" + o.optString("description")), 14, u.ink);
                ot.setPadding(u.dp(12), u.dp(9), u.dp(12), u.dp(9));
                ot.setBackground(u.round(u.surface2, 12));
                ot.setOnClickListener(v -> {
                    picked.put(qid, o.optString("label"));
                    for (TextView x : opts) x.setBackground(u.round(x == ot ? u.accSoft : u.surface2, 12));
                });
                opts.add(ot);
                c.addView(ot, u.margins(-1, -2, 0, 6, 0, 0));
            }
            EditText e = new EditText(a);
            e.setHint(os != null && os.length() > 0 ? "Or type an answer" : "Your answer");
            e.setTextColor(u.ink);
            e.setHintTextColor(u.mute);
            if (q.optBoolean("isSecret")) e.setInputType(android.text.InputType.TYPE_CLASS_TEXT | android.text.InputType.TYPE_TEXT_VARIATION_PASSWORD);
            typed.put(qid, e);
            c.addView(e, u.margins(-1, -2, 0, 4, 0, 0));
        }
        c.addView(u.button("Send", true, v -> {
            JSONObject answers = new JSONObject();
            try {
                for (Map.Entry<String, EditText> e : typed.entrySet()) {
                    String val = e.getValue().getText().toString().trim();
                    if (val.isEmpty() && picked.containsKey(e.getKey())) val = picked.get(e.getKey());
                    if (!val.isEmpty()) answers.put(e.getKey(), TermConn.json("answers", new JSONArray().put(val)));
                }
            } catch (Exception ignored) { }
            reply(id, TermConn.json("answers", answers));
        }), u.margins(-1, u.dp(46), 0, 10, 0, 0));
        return c;
    }

    private void reply(int id, JSONObject result) {
        Ws w = ws;
        pendingAsks.remove(id);
        drawAsks();
        if (w == null) return;
        String m = TermConn.json("answer", id, "result", result).toString();
        sender.execute(() -> { try { w.sendText(m); } catch (Exception ignored) { } });
    }

    private void answer(int id, String decision) {
        Ws w = ws;
        pendingAsks.remove(id);
        drawAsks();
        if (w == null) return;
        String m = TermConn.json("answer", id, "result", TermConn.json("decision", decision)).toString();
        sender.execute(() -> { try { w.sendText(m); } catch (Exception ignored) { } });
    }
}
