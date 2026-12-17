package app.avs.code;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.view.Gravity;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.HorizontalScrollView;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import android.widget.Toast;

import org.json.JSONObject;

import app.avs.code.term.Ghostty;

/**
 * A terminal session on the PC, full screen: title bar, the terminal, and an extra-keys row in thumb reach above the
 * keyboard (Esc, Tab, sticky Ctrl and Alt, arrows, the characters phone keyboards hide).
 */
final class TermScreen implements TermConn.Listener, TermView.Host {
    private final Activity a;
    private final Ui u;
    private final Net net;
    final String id;
    final Runnable back;                                                  // where Back goes (the chat it was opened from, or the list)
    final View root;
    private final TermView term;
    private final TermConn conn;
    private final TextView title, sub, status;
    private TextView ctrlKey, altKey;
    private boolean ended;
    private final Sudo sudo;

    TermScreen(Activity a, Ui u, Net net, String id, String kind, String cwd, Runnable back) {
        this.a = a; this.u = u; this.net = net; this.id = id; this.back = back;
        LinearLayout box = u.column();
        LinearLayout bar = u.row();
        bar.setPadding(u.dp(4), u.dp(4), u.dp(8), u.dp(4));
        bar.addView(icon(R.drawable.ic_back, "Back", v -> back.run()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        LinearLayout titles = u.column();
        title = u.bold(u.text("shell".equals(kind) ? "Terminal" : kindName(kind), 17, u.ink));
        title.setSingleLine(true);
        title.setEllipsize(android.text.TextUtils.TruncateAt.END);
        sub = u.text(cwd == null ? "" : cwd.replaceFirst("^/home/[^/]+", "~"), 12.5f, u.mute);
        sub.setSingleLine(true);
        titles.addView(title);
        titles.addView(sub);
        bar.addView(titles, Ui.weight(1));
        bar.addView(icon(R.drawable.ic_more, "More", v -> more()), new LinearLayout.LayoutParams(u.dp(48), u.dp(48)));
        box.addView(bar);

        FrameLayout stage = new FrameLayout(a);
        int termBg = u.dark ? 0xff101214 : 0xfffbfbfc;
        term = new TermView(a, u.dark ? 0xffe4e7eb : 0xff1b1d21, termBg, u.acc);
        stage.setBackgroundColor(termBg);
        stage.setPadding(u.dp(4), u.dp(2), u.dp(2), 0);
        stage.addView(term, new FrameLayout.LayoutParams(-1, -1));
        status = u.text("Connecting…", 12.5f, u.ink);
        status.setBackground(u.round(u.surface2, 14));
        status.setPadding(u.dp(12), u.dp(6), u.dp(12), u.dp(6));
        FrameLayout.LayoutParams sp = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.CENTER_HORIZONTAL);
        sp.topMargin = u.dp(8);
        stage.addView(status, sp);
        box.addView(stage, new LinearLayout.LayoutParams(-1, 0, 1));
        box.addView(extraKeys());

        conn = new TermConn(net, id, 80, 24, this);
        sudo = new Sudo(a, u, net.prefs, new Sudo.Conn() {
            @Override public boolean encrypted() { return conn.encrypted(); }
            @Override public boolean reply(String rid, String password) { return conn.sudoReply(rid, password); }
            @Override public void cancel(String rid) { conn.sudoCancel(rid); }
        }, this::drawSudo);
        status.setOnClickListener(v -> { if (sudo.waiting()) sudo.show(); });
        term.attach(conn, this);
        term.net = net;
        term.modsChanged = this::drawMods;
        root = box;
    }

    /** What a session kind is called on screen. */
    static String kindName(String kind) { return "claude".equals(kind) ? "Claude Code" : "codex".equals(kind) ? "Codex" : "Shell"; }

    private ImageView icon(int res, String desc, View.OnClickListener l) {
        ImageView i = new ImageView(a);
        i.setImageResource(res);
        i.setColorFilter(u.ink);
        i.setContentDescription(desc);
        i.setScaleType(ImageView.ScaleType.CENTER);
        i.setOnClickListener(l);
        i.setBackground(u.round(0, 24));
        i.setFocusable(false);
        return i;
    }

    // ---- the extra-keys row ------------------------------------------------------------------------------------------------
    private View extraKeys() {
        HorizontalScrollView scroll = new HorizontalScrollView(a);
        scroll.setHorizontalScrollBarEnabled(false);
        LinearLayout row = u.row();
        row.setPadding(u.dp(6), u.dp(6), u.dp(6), u.dp(6));
        key(row, "Photo", () -> Main.pick(a, true, Main.PICK_TERM));
        key(row, "Esc", () -> term.sendKey(Ghostty.KEY_ESCAPE, 0, true));
        key(row, "Tab", () -> term.sendKey(Ghostty.KEY_TAB, 0, true));
        ctrlKey = key(row, "Ctrl", () -> { term.ctrl = !term.ctrl; drawMods(); });
        altKey = key(row, "Alt", () -> { term.alt = !term.alt; drawMods(); });
        key(row, "←", () -> term.sendKey(Ghostty.KEY_LEFT, 0, true));
        key(row, "↓", () -> term.sendKey(Ghostty.KEY_DOWN, 0, true));
        key(row, "↑", () -> term.sendKey(Ghostty.KEY_UP, 0, true));
        key(row, "→", () -> term.sendKey(Ghostty.KEY_RIGHT, 0, true));
        key(row, "⏎", () -> term.sendKey(Ghostty.KEY_ENTER, 0, true));
        for (String s : new String[]{"/", "|", "~", "-", "_", "`", "\\"}) key(row, s, () -> term.sendText(s));
        key(row, "Home", () -> term.sendKey(Ghostty.KEY_HOME, 0, true));
        key(row, "End", () -> term.sendKey(Ghostty.KEY_END, 0, true));
        key(row, "PgUp", () -> term.sendKey(Ghostty.KEY_PAGE_UP, 0, true));
        key(row, "PgDn", () -> term.sendKey(Ghostty.KEY_PAGE_DOWN, 0, true));
        key(row, "Paste", this::paste);
        scroll.addView(row);
        return scroll;
    }

    private TextView key(LinearLayout row, String label, Runnable r) {
        TextView t = u.text(label, 14, u.ink);
        t.setGravity(Gravity.CENTER);
        t.setMinWidth(u.dp(44));
        t.setPadding(u.dp(10), 0, u.dp(10), 0);
        t.setBackground(u.round(u.surface2, 12));
        t.setOnClickListener(v -> r.run());
        t.setFocusable(false);                                            // keys stay with the terminal
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(-2, u.dp(40));
        p.setMargins(u.dp(3), 0, u.dp(3), 0);
        row.addView(t, p);
        return t;
    }

    private void drawMods() {
        ctrlKey.setBackground(u.round(term.ctrl ? u.acc : u.surface2, 12));
        ctrlKey.setTextColor(term.ctrl ? u.onAcc : u.ink);
        altKey.setBackground(u.round(term.alt ? u.acc : u.surface2, 12));
        altKey.setTextColor(term.alt ? u.onAcc : u.ink);
    }

    // ---- menu --------------------------------------------------------------------------------------------------------------
    private void paste() {
        ClipboardManager cm = (ClipboardManager) a.getSystemService(Context.CLIPBOARD_SERVICE);
        ClipData c = cm.getPrimaryClip();
        if (c != null && c.getItemCount() > 0) {
            CharSequence t = c.getItemAt(0).coerceToText(a);
            if (t != null) term.paste(t.toString());
        }
    }

    private void more() {
        String[] items = {"Paste", "Copy all text", "Bigger text", "Smaller text", "Show keyboard", ended ? "Close session" : "End session", "Send a file"};
        new AlertDialog.Builder(a).setItems(items, (d, w) -> {
            if (w == 6) Main.pick(a, false, Main.PICK_TERM);
            else if (w == 0) paste();
            else if (w == 1) copyAll();
            else if (w == 2) term.setFontSp(term.fontSp() + 1f);
            else if (w == 3) term.setFontSp(term.fontSp() - 1f);
            else if (w == 4) term.showKeyboard();
            else if (w == 5) endSession();
        }).show();
    }

    private void copyAll() {
        ClipboardManager cm = (ClipboardManager) a.getSystemService(Context.CLIPBOARD_SERVICE);
        cm.setPrimaryClip(ClipData.newPlainText("Terminal", term.allText()));
        Toast.makeText(a, "Copied", Toast.LENGTH_SHORT).show();
    }

    private void endSession() {
        if (ended) {
            net.async("POST", "/api/term/" + id + "/close", new JSONObject(), r -> back.run(), e -> back.run());
            return;
        }
        new AlertDialog.Builder(a).setMessage("End this session on the PC?").setPositiveButton("End", (d, w) ->
            net.async("POST", "/api/term/" + id + "/kill", new JSONObject(), null, e -> Toast.makeText(a, e, Toast.LENGTH_LONG).show()))
            .setNegativeButton("Cancel", null).show();
    }

    @Override public void longPress() {
        new AlertDialog.Builder(a).setItems(new String[]{"Paste", "Copy all text"}, (d, w) -> { if (w == 0) paste(); else copyAll(); }).show();
    }

    // ---- photos and files ------------------------------------------------------------------------------------------------
    /**
     * Sends what the person picked to the PC (the AVS inbox) and pastes the paths into the terminal, as a drag and drop on
     * the PC would: Claude Code turns a pasted image path into an attached image; a shell just gets the path.
     */
    void addPhoto(String path) {
        term.paste(quotePath(path) + " ");
        term.showKeyboard();
    }

    private static String quotePath(String p) {
        return p.matches("[\\w./~+-]+") ? p : "'" + p.replace("'", "'\\''") + "'";
    }

    void picked(java.util.List<android.net.Uri> uris) {
        if (uris.isEmpty()) return;
        status.setVisibility(View.VISIBLE);
        status.setText(uris.size() == 1 ? "Sending 1 file…" : "Sending " + uris.size() + " files…");
        net.pool.execute(() -> {
            StringBuilder paths = new StringBuilder();
            String failed = null;
            for (android.net.Uri uri : uris) {
                String name = Main.displayName(a, uri);
                try {
                    String p = net.upload(a.getContentResolver(), uri, name);
                    if (paths.length() > 0) paths.append(' ');
                    paths.append(quotePath(p));
                } catch (Exception e) { failed = name + ": " + (e.getMessage() == null ? e.toString() : e.getMessage()); }
            }
            final String f = failed;
            net.ui.post(() -> {
                if (paths.length() > 0) term.paste(paths + " ");
                if (f != null) Toast.makeText(a, f, Toast.LENGTH_LONG).show();
                if (conn.connected()) status.setVisibility(View.GONE);
                term.showKeyboard();
            });
        });
    }

    // ---- lifecycle ---------------------------------------------------------------------------------------------------------
    private boolean resumed, sized;

    /** Connects once the view knows its size, so the hello carries the real size and the program draws once. */
    void resume() { resumed = true; term.requestFocus(); if (sized) conn.start(); }

    void pause() { resumed = false; sudo.reset(); conn.stop(); }

    void destroy() { sudo.reset(); term.release(); conn.destroy(); }

    // ---- TermConn.Listener / TermView.Host ---------------------------------------------------------------------------------
    @Override public void changed() { term.changedFromAnyThread(); }

    @Override public void state(boolean up, String message) {
        if (!up) sudo.reset();                                         // the PC asks again on reconnect, with an empty field
        if (up && message.isEmpty()) { status.setVisibility(View.GONE); term.setAlpha(1f); return; }
        status.setVisibility(View.VISIBLE);
        status.setText(up ? message : "Reconnecting… " + message);
        term.setAlpha(up ? 1f : 0.6f);
    }

    @Override public void ended(int code) {
        ended = true;
        status.setVisibility(View.VISIBLE);
        status.setText(code == -1 ? "This session is gone from the PC" : "Ended" + (code != 0 ? " (exit " + code + ")" : ""));
    }

    @Override public void info(JSONObject s) {
        String t = s.optString("title");
        if (!t.isEmpty() && "shell".equals(s.optString("kind"))) title.setText(t);
        String cwd = s.optString("cwd");
        if (!cwd.isEmpty()) sub.setText(cwd.replaceFirst("^/home/[^/]+", "~"));
    }

    @Override public void insert(JSONObject j) { term.addInsert(j, id); }

    @Override public void sudo(JSONObject j) { sudo.message(j); }

    /** While a sudo request waits behind a closed sheet, the pill says so and reopens it. */
    private void drawSudo() {
        if (sudo.waiting()) { status.setVisibility(View.VISIBLE); status.setText("Sudo password needed · tap"); }
        else if (conn.connected() && !ended) status.setVisibility(View.GONE);
    }

    @Override public void cellSize(int cols, int rows, int cw, int ch) {
        conn.resize(cols, rows, cw, ch);
        if (!sized) { sized = true; if (resumed) conn.start(); }
    }
}
