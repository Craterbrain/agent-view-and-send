package app.avs.code;

public class CodexTurnTest {
    public static void main(String[] args) {
        CodexTurn state = new CodexTurn();
        state.set("a");
        assert state.showStop("", false);
        assert !state.showStop("send", false);
        assert !state.showStop("", true);
        long loading = state.version();
        state.completed("a");
        state.restore(loading, "active", "a", true);
        assert !state.showStop("", false);
        state.restore(state.version(), "idle", "a", true);
        assert !state.active();
        state.restore(state.version(), "active", "b", true);
        state.completed("a");
        assert state.id().equals("b");
        state.restore(state.version(), "active", "b", false);
        assert !state.active();
    }
}
