package app.avs.code;

/** UI-thread turn state. Live notifications take priority over older history and status requests. */
final class CodexTurn {
    private String id = "";
    private long version;

    String id() { return id; }
    long version() { return version; }
    boolean active() { return !id.isEmpty(); }

    void set(String next) {
        version++;
        id = next;
    }

    void completed(String finished) {
        if (finished.isEmpty() || !active() || finished.equals(id)) set("");
    }

    void restore(long requested, String status, String lastTurn, boolean inProgress) {
        if (version == requested) set("active".equals(status) && inProgress ? lastTurn : "");
    }

    boolean showStop(String text, boolean hasFiles) {
        return active() && text.trim().isEmpty() && !hasFiles;
    }
}
