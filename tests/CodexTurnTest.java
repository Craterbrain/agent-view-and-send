package app.avs.code;

public class CodexTurnTest {
    public static void main(String[] args) {
        CodexTurn state = new CodexTurn();
        assert state.activity(false, false).isEmpty();
        assert state.activity(true, false).equals("Sending…");
        state.set("a");
        assert state.activity(true, false).equals("Working…");
        assert state.activity(false, true).isEmpty();
        assert state.activity(false, false).equals("Working…");
        assert state.showStop("", false);
        assert !state.showStop("send", false);
        assert !state.showStop("", true);
        long loading = state.version();
        state.completed("a");
        assert state.activity(false, false).isEmpty();
        state.restore(loading, "active", "a", true);
        assert !state.showStop("", false);
        state.restore(state.version(), "idle", "a", true);
        assert !state.active();
        state.restore(state.version(), "active", "b", true);
        state.completed("a");
        assert state.id().equals("b");
        assert state.activity(false, false).equals("Working…");
        state.restore(state.version(), "active", "b", false);
        assert !state.active();
    }
}
