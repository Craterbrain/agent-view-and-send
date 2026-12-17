# AVS Code: a real terminal through libghostty

Brief, 2026-12-15. **Started 2026-12-15 (the user said go).** Codex builds it in milestones and Claude reviews each, as with Connect.

## The idea (the user's)

**PC tty → AVS tunnel → libghostty on the phone.** The PC runs a real terminal program in a pseudo-terminal. Its raw bytes travel over AVS's existing connection: the LAN, or the tunnel when away. On the phone, libghostty-vt turns them into terminal state, and AVS Code draws that state with its own renderer. libghostty-vt keeps the screen, cursor and scrollback but does no drawing, so "almost any rendering solution" can sit on top. That's why it fits.

What this adds: the real Claude Code interface on the phone, and any other terminal program (a shell, tmux, htop), beside AVS Code's existing chat view, which stays as it is.

## What is known about libghostty-vt (2026-12-15)

- Ghostty's terminal engine as a C library, currently version 1.1.0. Its docs say "the C ABI is stable from 1.0".
- It needs only libc, and its docs list Android among the platforms it's built and tested for.
- Calls named in the docs' own example: `ghostty_terminal_new`, `ghostty_terminal_vt_write`, `ghostty_terminal_free`, and a formatter (`ghostty_formatter_terminal_new` / `ghostty_formatter_format_alloc`).
- The docs mention input encoders ("the parsers and encoders work without a terminal"). The cell-iteration and render-state API and the key-encoding API weren't readable: those reference pages returned 404. **Read the C headers in ghostty-org/ghostty first.**
- Android projects already embed it: composetty (Kotlin/Compose, JNI), libghostty-android (Maven), Chuchu (SSH client, Zig + NDK) and expo-libghostty (arm64 builds).
- Build: Zig (not installed yet: `pacman -S zig`) plus the Android NDK, which is installed (26.3, 28.2, 30.0).

## Design

**PC side (AVS server, `~/Documents/agent-view-send/avs/`):**
- A WebSocket route, e.g. `/api/tty`, using the AVS cookie auth like the other routes.
- One pseudo-terminal per session (`os.openpty` / `pty`) running a chosen command: `claude`, the login shell, or `tmux new -A -s avs`.
- Bytes stream both ways unchanged; resize messages go to `TIOCSWINSZ`.
- A session survives a phone disconnect for a while, then the client reattaches. tmux makes this easy; decide whether tmux is the default.
- It works through the same LAN and away paths as AVS's other live traffic. Check that the away path carries a long-lived WebSocket; if not, design an equivalent.

**Phone side (AVS Code, `code-app/`, plain Java, `build.sh`, no Gradle):**
- libghostty-vt, built from Ghostty's source at a pinned commit and tag as `arm64-v8a` (and `x86_64` for the emulator) shared libraries, with 16 KB page alignment.
- A script, `tools/build-libghostty.sh`, rebuilds them. The built `.so` files are checked in, so `build.sh` only packages them (`lib/<abi>/`). No Gradle, and no Maven artifact: we build from Ghostty's own source and don't take a third party's binding.
- A small JNI bridge: create, write bytes, resize, read the screen state (cells, styles, cursor), encode keys and mouse, free.
- A terminal view in Java: draws the grid with a monospace font on a Canvas, redraws only what changed if the API supports that, and takes colours from Plait's theme for the default palette. The keyboard goes through an InputConnection, with key and mouse encoding by libghostty. Scrollback, selection and copy are included, and the view resizes to its size and font.
- A "Terminal" entry in AVS Code beside the chats, which picks the command when a session starts.

## Rules

- Plait look and thumb reach: terminal actions such as extra keys (Esc, Tab, Ctrl, arrows) sit in a row at the bottom, above the keyboard.
- No new dependencies beyond libghostty-vt itself, built from source. Zig is a build tool on the PC only.
- Security: the PTY route must require AVS auth and must never be reachable without it, because it's a remote shell. Review it like Broker's checks.

## Milestones (proposed)

1. **libghostty-vt builds for Android:**
   - the pinned source and build script;
   - an `.so` per ABI;
   - a JNI smoke test that writes `"\e[31mhi"` and reads back a red "hi".
2. **The PC PTY route:** auth, spawn, the byte stream and resize, plus reattach. Tested with a local WebSocket client.
3. **The AVS Code terminal view:** rendering, the keyboard, the extra-keys row and resize. Screenshots of a shell, `htop` and the `claude` interface.
4. **Polish:**
   - scrollback, selection and copy;
   - reattach after network loss;
   - the away path through the tunnel;
   - the light and dark palettes.
