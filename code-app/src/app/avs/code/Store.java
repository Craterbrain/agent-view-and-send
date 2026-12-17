package app.avs.code;

import android.content.Context;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;

/**
 * The phone's copy of each conversation, so opening one never reloads it: items (one JSON per line, in order) in
 * chats/<session>.jsonl and the number of transcript lines they cover in chats/<session>.last. The PC is asked only for
 * lines after that (GET /api/cc/items/<session>?after=N); new items are appended, never rewritten. The chat list is kept
 * too (sessions.json), so it shows at once and is refreshed behind it.
 */
final class Store {
    private final File dir;

    Store(Context c) {
        dir = new File(c.getFilesDir(), "chats");
        dir.mkdirs();
        // The items' format changed (4: messages sent while Claude worked; 3: photos' place and size): the copies are only a cache of
        // the PC's transcripts, so drop them and fetch each chat again when it is opened.
        File fmt = new File(dir, "format");
        String had = "";
        try { had = new String(Files.readAllBytes(fmt.toPath())).trim(); } catch (Exception ignored) { }
        if (!FORMAT.equals(had)) {
            File[] old = dir.listFiles((d, n) -> n.endsWith(".jsonl") || n.endsWith(".last"));
            if (old != null) for (File f : old) f.delete();
            try { Files.write(fmt.toPath(), FORMAT.getBytes()); } catch (Exception ignored) { }
        }
    }

    private static final String FORMAT = "4";

    private File items(String sid) { return new File(dir, safe(sid) + ".jsonl"); }
    private File last(String sid) { return new File(dir, safe(sid) + ".last"); }
    private static String safe(String sid) { return sid.replaceAll("[^0-9a-f-]", ""); }

    int lastLine(String sid) {
        try { return Integer.parseInt(new String(Files.readAllBytes(last(sid).toPath())).trim()); } catch (Exception e) { return 0; }
    }

    List<JSONObject> load(String sid) {
        List<JSONObject> out = new ArrayList<>();
        File f = items(sid);
        if (!f.exists()) return out;
        try {
            java.util.Set<String> seen = new java.util.HashSet<>();      // rows written twice (killed between the two files)
            for (String l : new String(Files.readAllBytes(f.toPath()), StandardCharsets.UTF_8).split("\n")) {
                if (l.isEmpty()) continue;
                JSONObject it = new JSONObject(l);
                if (seen.add(it.optInt("line") + ":" + it.optInt("i"))) out.add(it);
            }
        } catch (Exception e) {                                        // a damaged copy: start over from the PC
            clear(sid);
            out.clear();
        }
        return out;
    }

    /** Appends the items that start at or after the cached line count, and records the new count. Returns what was added. */
    synchronized List<JSONObject> append(String sid, JSONArray items, int newLast) {
        int have = lastLine(sid);
        List<JSONObject> added = new ArrayList<>();
        if (newLast <= have) return added;
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < items.length(); i++) {
            JSONObject it = items.optJSONObject(i);
            if (it == null || it.optInt("line", -1) < have) continue;  // already in the copy
            added.add(it);
            sb.append(it.toString()).append('\n');
        }
        try (FileOutputStream o = new FileOutputStream(items(sid), true)) {
            o.write(sb.toString().getBytes(StandardCharsets.UTF_8));
            Files.write(last(sid).toPath(), String.valueOf(newLast).getBytes());
        } catch (Exception ignored) { }
        return added;
    }

    void clear(String sid) { items(sid).delete(); last(sid).delete(); new File(dir, safe(sid) + ".file").delete(); }

    /** Drops the copies of chats the PC no longer lists (older than the week / 20 hours it keeps), except `open`. */
    void prune(JSONArray listed, String open) {
        java.util.Set<String> keep = new java.util.HashSet<>();
        for (int i = 0; listed != null && i < listed.length(); i++) keep.add(safe(listed.optJSONObject(i).optString("id")));
        if (open != null) keep.add(safe(open));
        File[] fs = dir.listFiles((d, n) -> n.endsWith(".jsonl") || n.endsWith(".last") || n.endsWith(".file"));
        if (fs == null || listed == null) return;
        for (File f : fs) {
            String id = f.getName().replaceFirst("\\.(jsonl|last|file)$", "");
            if (!keep.contains(id)) f.delete();
        }
    }

    /** Which transcript file (its inode on the PC) the copy came from: a different one means the copy is stale. */
    String fileId(String sid) {
        try { return new String(Files.readAllBytes(new File(dir, safe(sid) + ".file").toPath())).trim(); } catch (Exception e) { return ""; }
    }

    void setFileId(String sid, String id) {
        try { Files.write(new File(dir, safe(sid) + ".file").toPath(), id.getBytes()); } catch (Exception ignored) { }
    }

    JSONObject sessions() {
        try { return new JSONObject(new String(Files.readAllBytes(new File(dir, "sessions.json").toPath()), StandardCharsets.UTF_8)); }
        catch (Exception e) { return null; }
    }

    void saveSessions(JSONObject s) {
        try { Files.write(new File(dir, "sessions.json").toPath(), s.toString().getBytes(StandardCharsets.UTF_8)); } catch (Exception ignored) { }
    }
}
