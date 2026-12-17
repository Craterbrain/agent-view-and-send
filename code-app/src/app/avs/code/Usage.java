package app.avs.code;

import android.app.Activity;
import android.app.AlertDialog;
import android.widget.LinearLayout;
import android.widget.ProgressBar;
import android.widget.TextView;

import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Plan usage, as /usage shows it: bars for each window (the 5-hour session, the week) with reset times. Claude Code's
 * comes from the PC's Claude login (/api/cc/usage), Codex's from its app-server (/api/codex/usage); both have the shape
 * {plan, limits: [{name, percent, resets}]}. The list shows both; a chat shows its own agent's.
 */
final class Usage {
    static final String CLAUDE = "/api/cc/usage", CODEX = "/api/codex/usage";

    private Usage() { }

    static void show(Activity a, Ui u, Net net, String... sources) {
        LinearLayout box = u.column();
        box.setPadding(u.dp(22), u.dp(8), u.dp(22), u.dp(4));
        new AlertDialog.Builder(a).setTitle("Usage").setView(box).setPositiveButton("Close", null).show();
        for (String src : sources) {
            LinearLayout part = u.column();
            box.addView(part);
            if (sources.length > 1) part.addView(u.text((CODEX.equals(src) ? "Codex" : "Claude Code").toUpperCase(), 12, u.acc),
                u.margins(-1, -2, 0, box.indexOfChild(part) == 0 ? 0 : 20, 0, 2));
            LinearLayout body = u.column();
            part.addView(body);
            load(a, u, net, body, src);
        }
    }

    private static void load(Activity a, Ui u, Net net, LinearLayout body, String src) {
        body.removeAllViews();
        TextView wait = u.text("Asking your PC…", 14, u.mute);
        body.addView(wait);
        net.async("GET", src, null, r -> { body.removeAllViews(); draw(a, u, net, body, src, r); }, e -> wait.setText(e));
    }

    private static void draw(Activity a, Ui u, Net net, LinearLayout box, String src, JSONObject r) {
        if (r.optBoolean("reached")) box.addView(u.bold(u.text("Limit reached: it will not run until the window resets.", 14, u.danger)),
            u.margins(-1, -2, 0, 4, 0, 4));
        JSONArray ls = r.optJSONArray("limits");
        if (ls == null || ls.length() == 0) box.addView(u.text("No usage data yet.", 14, u.mute));
        for (int i = 0; ls != null && i < ls.length(); i++) {
            JSONObject l = ls.optJSONObject(i);
            double pct = l.optDouble("percent", 0);
            box.addView(u.bold(u.text(l.optString("name"), 15, u.ink)), u.margins(-1, -2, 0, 8, 0, 6));
            ProgressBar pb = new ProgressBar(a, null, android.R.attr.progressBarStyleHorizontal);
            pb.setMax(1000);
            pb.setProgress((int) Math.round(Math.max(0, Math.min(100, pct)) * 10));
            pb.setProgressTintList(android.content.res.ColorStateList.valueOf(pct >= 90 ? u.danger : u.acc));
            box.addView(pb, new LinearLayout.LayoutParams(-1, u.dp(8)));
            box.addView(u.text(String.format(java.util.Locale.US, "%.0f%% used", pct) + resets(l.optString("resets")), 13, u.mute),
                u.margins(-1, -2, 0, 6, 0, 0));
        }
        String plan = r.optString("plan");
        int credits = r.optInt("resetCredits");
        if (!plan.isEmpty())
            box.addView(u.text("Plan: " + plan, 12.5f, u.mute), u.margins(-1, -2, 0, 12, 0, 0));
        if (CODEX.equals(src) && credits > 0) {
            // Codex's free limit resets: used only on a tap and a yes, with one attempt id so a retry never spends two
            String title = r.optString("resetTitle").isEmpty() ? "Weekly + 5 hr" : r.optString("resetTitle");
            final String attempt = java.util.UUID.randomUUID().toString();
            box.addView(u.button("Use free reset  ·  " + credits + " left", true, v -> new AlertDialog.Builder(a)
                .setTitle("Use a free reset?").setMessage(title + "\n\nThis resets Codex's usage now. You have " + credits + ".")
                .setPositiveButton("Reset", (d, w) -> net.async("POST", "/api/codex/reset", TermConn.json("key", attempt), res -> {
                    String o = res.optString("outcome");
                    android.widget.Toast.makeText(a, "reset".equals(o) || "alreadyRedeemed".equals(o) ? "Codex usage reset"
                        : "nothingToReset".equals(o) ? "Nothing to reset right now: no window is eligible." : "noCredit".equals(o)
                        ? "No free resets left." : "Codex answered: " + o, android.widget.Toast.LENGTH_LONG).show();
                    load(a, u, net, box, src);
                }, e -> android.widget.Toast.makeText(a, e, android.widget.Toast.LENGTH_LONG).show()))
                .setNegativeButton("Cancel", null).show()), u.margins(-1, u.dp(46), 0, 12, 0, 0));
        }
        if (CLAUDE.equals(src)) {
            // Claude has no free resets; extra usage is set up (and paid for) on claude.ai, by the person
            TextView more = u.text("Manage usage on claude.ai", 14, u.acc);
            more.setPadding(0, u.dp(12), 0, u.dp(4));
            more.setOnClickListener(v -> a.startActivity(new android.content.Intent(android.content.Intent.ACTION_VIEW,
                android.net.Uri.parse("https://claude.ai/settings/usage"))));
            box.addView(more);
        }
    }

    /** The fullest window at 90% or more, as one line ("Week 98% used · resets Mon 5:00 PM"); "" when all are below. */
    static String warning(JSONObject r) {
        if (r.optBoolean("reached")) return "Usage limit reached";
        JSONArray ls = r.optJSONArray("limits");
        JSONObject top = null;
        for (int i = 0; ls != null && i < ls.length(); i++)
            if (top == null || ls.optJSONObject(i).optDouble("percent") > top.optDouble("percent")) top = ls.optJSONObject(i);
        if (top == null || top.optDouble("percent") < 90) return "";
        return String.format(java.util.Locale.US, "%s %.0f%% used", top.optString("name"), top.optDouble("percent")) + resets(top.optString("resets"));
    }

    /** "· resets 3:50 PM", or with the day when it is not today. */
    static String resets(String iso) {
        if (iso == null || iso.isEmpty() || "null".equals(iso)) return "";
        try {
            java.time.ZonedDateTime t = java.time.OffsetDateTime.parse(iso).atZoneSameInstant(java.time.ZoneId.systemDefault());
            boolean today = t.toLocalDate().equals(java.time.LocalDate.now());
            return " · resets " + t.format(java.time.format.DateTimeFormatter.ofPattern(today ? "h:mm a" : "EEE h:mm a", java.util.Locale.getDefault()));
        } catch (Exception e) { return ""; }
    }
}
