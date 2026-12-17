# AVS Code terminal: design

2026-12-15. Started on the user's go the same day (see Status). The brief is [TERMINAL-BRIEF.md](TERMINAL-BRIEF.md). Facts about libghostty come from its C headers at ghostty-org/ghostty `1364e5a` (`include/ghostty/vt/*.h`). Facts about AVS come from `avs/server.py`, `avs/relay.py` and `avs/claudecode.py`.

## Status (2026-12-16)

Built, working on the phone, and committed (AVS Code 0.7).

- **M1, libghostty for both sides.** Built by the public repo Craterbrain/libghostty-vt-builds, whose daily Action publishes a release for each `vt-*` tag. `tools/fetch-libghostty.sh` downloads one.
- **M2, the PC session host.** `avs/term.py`, with routes in `server.py`. Tested in `tests/test_term.py`:
  - drops, stale offsets, resize marks, queries answered by the mirror, two phones at once;
  - inserts;
  - closing a program that ignores SIGHUP.
- **M3, the phone terminal.** `native/jni/avsterm.c`, `TermConn`, `TermView`, `TermScreen` and `Ws`. Checked on the phone:
  - a shell and the Claude Code interface;
  - `less` and scrollback;
  - resume and snapshot restore.
- **M4, photos.** The Photo key uploads the picture, then pastes its path; Claude shows `[Image #1]`. The interface's own `/` menu works, so no native sheet has been built yet.
- **M4a, inline inserts, images only.**
  - A PostToolUse hook, passed through `claude --settings`, reports reads. The host sends `{insert, w, h, needle}`.
  - The phone pins the newest line matching any needle with a tracked reference, and draws the image in a box sized in advance.
  - Blank rows below the insert give up their height, from the bottom up.
  - Claude Code 2.1 folds finished reads into "Read N files", so those lines are needles too.
  - No diff cards: Claude Code's interface already shows a coloured diff, so it stays as is (the user, 2026-12-16).
- **Placement and size (the user, 2026-12-16).**
  - A terminal button in the header of the list and of every chat opens one **shared shell** (`POST /api/term/shared`, `Host.shared`). It is the same shell from every chat, it is left out of the list, and Back returns to where it was opened from.
  - New chat offers Chat, Claude Code in a terminal, or Shell in a terminal, each a stand-alone session in a folder.
  - Text is 16 dp, the same as the AVS app's Codex tab, measured in dp like its web page. Pinch and the menu still change it.
- **More (2026-12-16):**
  - Shells start without their welcome message (fish's greeting is fastfetch on CachyOS); `terminal.greeting` / `terminal.shell`.
  - Codex is a session kind (`codex --no-alt-screen`).
  - Inserts whose line never appears go under the end of the settled output after 5 s (`Ghostty.anchorAt`).
  - §6b: TLS on `tls_port` 8788 with AVS's own key, pinned by the pairing link (`lans`, `fp`). The PC's firewall needs 8788 open to the home network.
  - §6a: the sudo sheet (`avs/askpass.py`, `avs/bin/sudo`, `hooks/avs_askpass.py`, `Sudo.java`), with an optional fingerprint-unlocked copy in the Android Keystore. Cancel ends the waiting sudo first, because a failed askpass counts toward `pam_faillock` (3 failures lock the account for 10 minutes).
- **Restarts without tmux (the user, 2026-12-16):** every running session is saved every 20 s and when AVS stops, as gzip VT text of its screen and scrollback plus a small JSON (`~/.config/avs/terms/`, 0700). On start each comes back with its id: the old text first, then a "resumed" line, then the program again. Claude Code starts with `--session-id` and comes back with `--resume`; the SessionStart hook keeps the id current after `/clear`. A shell starts in the folder it was in; Codex starts anew. Phones reconnect and get a snapshot, because the restored offsets start past the old ones. `terminal.restore: false` turns it off.
- **Known issues:** a quick reconnect over TLS sometimes gets no handshake answer (about 1 in 6 test runs, with both uvicorn websockets backends). The phone retries after its timeout, and the test retries too.
- **Not yet:** a notification that opens AVS Code itself (the sudo alert goes through AVS's push, to the AVS app).

## 0. Direction (the user's, 2026-12-15)

**The terminal is the interface.** AVS Code's main view becomes a libghostty terminal with three kinds of session:
- a shell;
- the real Claude Code interface;
- later, the Codex interface.

**Why the terminal:**
- libghostty keeps the screen state exactly in step with the PC.
- Everything the PC prints reaches the phone: messages that bypass the model, CLI warnings, login prompts, `/doctor` output and other tools. Rebuilding a chat view from structured events would drop those.

**What makes it richer than a plain terminal:** images and code edits are **inserted between terminal rows** at known places, with placeholders sized in advance, so the view never jumps (§5a).

## 1. The shape of it

```
PC                                                         phone (AVS Code)
pty (claude, shell, tmux) ──► session host (AVS server) ══ WebSocket ══► libghostty-vt ──► our renderer (Canvas)
                               ├ byte ring buffer (offsets)               ▲      │
                               └ mirror terminal (libghostty-vt)          │      └ images (Kitty graphics)
                                                                         keys / paste / mouse / resize
```

- **One session host per terminal session**, inside the AVS server process. It owns the pseudo-terminal, keeps the cache (§2) and serves any number of phone connections.
- **The transport is a WebSocket**, never a streamed HTTP response. AVS already found that Cloudflare's quick tunnel holds a streamed response back "until tens of KB have built up", while WebSocket frames go through at once (`server.py`, `/oc-stream`). That's what the away path uses: the address changes on each start and is posted to the ntfy topic (`relay.py`).
- **The same libghostty-vt commit is built for both sides:** x86_64 Linux for the PC's mirror, arm64 and x86_64 Android for the phone. The handshake checks this (§3).

## 2. Do we need a buffer cache on the PC? Yes, in two layers

1. **A raw byte ring buffer**, for example 4 MB per session.
   - Every byte the pty produces gets a monotonic offset (a 64-bit count of bytes since the session started).
   - A phone that drops for a moment reconnects with "I have everything up to offset N" and gets exactly the bytes after N.
   - That's cheap and exact, and it covers the common case: a blip, the screen turning off, or the tunnel address changing.
2. **A mirror terminal on the PC:** a libghostty-vt terminal fed the same bytes. It's needed when the phone's offset is older than the ring buffer, or the phone has nothing (a new device, a reinstall, a long time away).
   - The host encodes the mirror with `snapshot.h`, which libghostty describes as "encode and restore the complete state of a terminal". That covers the screen, scrollback, modes, cursor, colours and Kitty images.
   - The phone restores it in one call and then continues with live bytes.

**Why not tmux alone?** tmux keeps the session alive but redraws the screen in its own way on reattach. That changes scrollback and can't carry Kitty images. Our own mirror reproduces exactly what the program drew. tmux stays an option for running a session inside, so it survives an AVS restart.

**Surviving an AVS restart:** the host saves a mirror snapshot and the current offset every 30 s, and when it shuts down. The pty itself dies with AVS unless the session runs inside tmux. If it does, the restarted host reattaches to tmux and starts a fresh mirror.

**Limits:**
- The ring buffer size and scrollback rows are settings.
- An idle session with no phone attached ends after a timeout: 8 h, a setting.
- The snapshot format "isn't covered by the ABI promise" (`snapshot.h`), which is why both sides pin the same commit.

## 3. Connecting without jitter or desync

### The handshake

```
phone → {hello, session, offset: N | none, cols, rows, cellPx, ghosttyBuild}
host  → resize the pty to cols×rows first (the program redraws for the real size)
host  → under the session lock: either
          {bytes, from: N, ...}                   if N is still in the ring, or
          {snapshot, at: M, data}                 otherwise (taken at offset M)
        then stream {bytes, from: M, ...} live, all from the same lock, so nothing is lost or doubled between them
phone → applies the snapshot or bytes in order and drops any frame whose offset it already has
```

- **Resize before replay.** If the phone sends its size after the replay, the program draws twice: once for the old size and once for the new. You'd see a jump on every connect.
- **One lock for snapshot and live stream.** The host stops forwarding pty bytes while it takes the snapshot at offset M, then streams from M. Without that, bytes written during the snapshot would be lost or applied twice.
- **Offsets make everything idempotent.** A duplicate or overlapping frame after a reconnect is cut at the phone's last offset. A gap, where the frame starts after what the phone has, makes the phone ask again from its offset. It never draws a desynchronised screen.
- **Version check.** If `ghosttyBuild` differs, for example after a phone update without a PC update, the host falls back from the binary snapshot to `formatter.h`'s VT output of the mirror's screen and scrollback. It's slower and has no images, but it works across versions, and the phone shows a notice to update.

### Smooth drawing (jitter)

- **Draw once per display frame.** Bytes go to libghostty as they arrive, and drawing happens on Android's Choreographer vsync. Ten frames of bytes in 16 ms become one draw.
- **Draw only what changed.** The render state reports dirty `FALSE`, `PARTIAL` or `FULL` (`render.h`) and gives every row an identity across updates. Scrolling moves cached row bitmaps instead of redrawing them.
- **Respect render holds.** Programs like Claude Code's interface wrap redraws in synchronized output (mode 2026, `GHOSTTY_MODE_SYNCHRONIZED_OUTPUT`). While it's on, the phone keeps showing the last full frame, so half-drawn screens never show. libghostty's render guide covers render holds, with a cap in case a program never ends one.
- **Batch on the PC.** The host coalesces pty reads for up to 4 ms or 16 KB before sending a WebSocket frame. That avoids a stream of tiny frames over the tunnel, at no visible latency cost.
- **Input echo:** keys go out as soon as they're typed, and the screen updates when the program echoes them. There's no local prediction in version 1, because a TUI like Claude Code doesn't echo predictably. A mosh-style prediction layer could come later.
- **Network health:** a ping every 10 s with the round-trip time shown in the bar. On a drop: reconnect with backoff, keep the screen visible and dimmed with "Reconnecting…", and re-read the tunnel address from ntfy if the old one fails. Typing during a drop is held, up to 64 KB, and sent after the replay.
- **Resizing** (keyboard open or closed, rotation): debounced by 150 ms, so the pty gets one resize, not a burst.

## 4. Slash commands as first-class citizens

The bridge already gets the full command list from Claude Code. `claudecode.py:213` sends `initialize`, and the response's `commands` covers built-ins, `~/.claude/commands`, the project's `.claude/commands`, plugin commands and skills, with descriptions and argument hints. The terminal reuses it.

- **A `/` key at the start of the extra-keys row** opens a searchable sheet of every command: name, description and argument hint.
  - A command without arguments sends `/name` + Enter.
  - A command with arguments inserts `/name ` and leaves the cursor there.
  - Both go in through `paste.h`'s bracketed-paste encoding, so the TUI receives them as one paste.
- **Recent and pinned commands** appear as chips in the extra-keys row, for one-tap `/compact`, `/clear`, `/model` and the like. Pinning is per machine, synced through AVS.
- **Freshness:** the host refreshes the list when a session starts and when the command folders change on disk (inotify), and the phone caches it per project.
- **Same list in chat mode:** chat mode shows the same sheet from the same list, so commands work the same way in both views.
- **Other programs:** the sheet only appears when the session runs `claude`. In a shell session the `/` key is just `/`.

## 5. Photos

### Showing photos inline

- **Mechanism:** the Kitty graphics protocol, which libghostty implements.
  - The terminal stores images and their placements (`kitty_graphics.h`).
  - The render state says where to draw them.
  - We supply the PNG decoder, which libghostty leaves to the app (`sys.h`): on Android, `BitmapFactory` decodes to RGBA in a decode callback.
  - Decoded bitmaps are cached by image id, invalidated by the storage `GENERATION` value (never reused, so it's a safe cache key), and capped at 64 MB with least-recently-used eviction.
- **What works inline:** anything that speaks the Kitty protocol: `kitten icat`, `chafa -f kitty`, `timg`, `yazi` previews, and a small `avs img <file>` helper we add that prints an image inline.
- **Files that don't exist on the phone:** Kitty lets a program send an image by file path or shared memory on the PC (`t=f`, `t=t`, `t=s`). The phone can't read those. The session host already parses everything for its mirror, so it rewrites those transmissions into inline data (`t=d`, PNG kept as PNG) before forwarding them. Without that, every `icat` of a file would draw nothing on the phone.
- **Bandwidth:** large images are resized on the PC to fit the phone's screen width in pixels, which is known from the handshake.
- **Claude Code's own interface doesn't draw images,** and writing images into its screen would corrupt its drawing, so they're added as inline inserts instead (§5a). For full-screen programs, a **photo strip** sits above the extra-keys row. The host watches the session's transcript for images Claude reads, makes or mentions as files, and shows thumbnails there. A tap opens a full-screen viewer with zoom and Save to phone. This is the same transcript watching chat mode already does.

### Sending photos

- **The "+" button** in the extra-keys row offers Photos, Camera and Files. It reuses AVS Code's existing picker and upload code (Photos via `ACTION_PICK_IMAGES`, Files via `OPEN_DOCUMENT`, multipart `/api/upload`).
- **Before upload:** resize to at most 2048 px on the long side, which is inside what Claude accepts. Re-encode as JPEG at 90 %, or keep PNG for screenshots, and strip location metadata. A setting keeps originals.
- **Destination:** a per-session folder, `~/AVS/inbox/<session>/`, not the shared inbox, so files don't mix between sessions.
- **Into the prompt:** after the upload, the absolute path is pasted into the TUI with bracketed paste. Claude Code turns a pasted image path into an image attachment. Verify this against the installed version during the build; if it doesn't, use an `@path` mention.
- **A chip in the bar** shows the thumbnail and upload progress, and a failed upload can be retried.
- **Several photos** upload in parallel and are pasted in the order they were picked.
- **Shell sessions:** the same path is pasted, so `ls`, `cp` and the like work on it.

## 5a. Inline inserts: images and code edits in the Claude and Codex interfaces

**The idea:** Claude Code's interface doesn't draw images, and its diffs are plain coloured text. We know *what* happened from structured events and *where* it shows in the terminal from libghostty. So the phone draws a rich insert there: an image, or a proper diff.

**Never into the grid:**
- An insert is a block of our own drawing between two terminal rows. libghostty's grid, cursor and scrollback are untouched, so the program's cursor positions stay right and the PC mirror and the phone stay byte-for-byte identical.
- Inserts are purely a drawing layer, like a find bar or selection.

**Where the events come from (what happened):**
- **Claude Code hooks** (fastest).
  - The session host starts `claude` with `AVS_TERM_SESSION=<id>` in its environment. A `PostToolUse` hook, beside AVS's existing `hooks/claude_hook.py`, posts `{session, tool, input, result summary}` to the host for these tools:
    - `Read` of an image, which carries the image file's path;
    - `Edit`, `MultiEdit` and `Write`, which carry the file and its old and new text;
    - a prompt with attached images, which carries the image paths.
  - The host notes the pty offset at that moment.
- **Transcript tailing** as the fallback and for Codex. AVS already tails Claude transcripts (`Transcripts` in `claudecode.py`). Codex writes a similar session log (`~/.codex/sessions/*.jsonl`). The same tool calls appear there, with no hook needed.

**Where they go in the terminal (the anchor):**
- The tool call shows as a header line in the interface, for example `Update(src/app.kt)`, `Read(shot.png)` or `Write(notes.md)`.
- After the event, the host runs `search.h` on its mirror for that header, from the event's offset onwards, and pins the match with a **tracked grid reference** (`grid_ref_tracked.h`). That reference moves with the content as it scrolls into scrollback or reflows on resize.
- The phone gets `{insert, id, anchor: row identity at offset M, kind, size}` and pins the same row in its own terminal. Both run the same bytes through the same libghostty, so the rows match.
- If the program later clears that content (`/clear`, a full redraw), the tracked reference loses its value and the insert is removed with it.

**Only static rows:**
- Claude Code's interface (Ink) prints finished output once, above a live area at the bottom that it keeps redrawing: the spinner, the prompt and a tool still running.
- An anchor is only placed on a row that has left that live area, meaning its row identity has been stable with no dirty updates for 300 ms and it's above the cursor's region.
- Until then the insert waits, so nothing ever attaches to a line that's about to be redrawn.
- **Full-screen programs** that use the alternate screen and redraw everything have no static rows. Their inserts go in a strip above the extra-keys row instead (§5).

**No jumping, ever:**
- **The size is known before the content.**
  - For an image, the host reads the width and height from the file header (PNG, JPEG or WebP) and sends them with the insert. The placeholder is drawn at the exact final height, scaled to the view width, with a capped maximum height.
  - For a diff, the line count is known from the event, so the collapsed card's height is fixed. Expanding it is a tap, so the user caused that jump.
- **Content loads into the reserved box:** a thumbnail first, then the full image, cached like §5's Kitty images.
- **Scrolling:** when following the bottom, an insert above the viewport pushes older lines up, never the line you're reading. When scrolled up reading, the view keeps its first visible row fixed as inserts arrive.

**What a code edit shows:**
- A card under the interface's own `Update(...)` block: the file, +/− line counts and a syntax-coloured unified diff.
- Collapsed by default to a few lines; a tap expands it.
- For `Write`, the PC works out the diff against the file's previous contents, from git or a copy taken by the hook.
- Whether the card *replaces* the interface's text diff by hiding those rows, or sits under it, is a design choice for the user (§7). Hiding rows is also drawing-only.

**Fallback:** when no header line is found within 5 s, for example because the interface's wording changed, the insert goes at the end of the static output at that moment. It's never lost.

## 6. Security

The session host is a remote shell into the PC, so:

- **Auth:** the same AVS cookie and network allow-list as every route (`core.allowed`). It honours `tunnel_only`.
- **Off by default:** the terminal is turned on per paired device in AVS's config. The default command is `claude` in a chosen project. A free shell is a separate switch.
- **Limits:** idle timeout, a cap on how many sessions run at once, and an audit log of session start, stop and which device.
- **Input caps:** the host caps image sizes and rejects snapshot and continuation data above libghostty's limits. The `snapshot.h` decoder already has `MAX_CONTINUATION_BYTES`.

### 6a. Sudo password requests

When sudo needs a password, **alert the phone and wait for the user**. The requesting command pauses. Other sessions remain usable. If sudo already has valid authorization, it runs without an alert.

1. **Alert.** In the active session, open a secure password sheet. In another session or in the background, show a notification saying “Sudo password needed”. Tapping it opens the requesting session after unlock. Keep a pending indicator in the session list even if notifications are muted.
2. **Review.** Show the paired PC, account, session and verified command details where available. Keep sensitive details off the lock screen. Offer a masked password field, **Submit** and **Cancel**. Dismissing the notification leaves the request pending.
3. **Wait.** Keep the request open while sudo is waiting. On reconnect, restore only live requests with an empty field. Cancel, expiry or process exit closes the prompt and invalidates the request. Never submit automatically. A rejected password gets a fresh prompt only if sudo asks again.
4. **Submit once.** Bind each response to the requesting PC, session, paired device and single-use request ID. Clear the field immediately. Reject stale or duplicate submissions. Show the result in the originating session.

Use a trusted PC-side sudo askpass integration for AVS-managed commands that need interactive authentication. A line of terminal output must never trigger a credential sheet. Cover shell and agent-launched commands explicitly. Setting `SUDO_ASKPASS` alone does not redirect ordinary interactive sudo in a PTY. Commands outside the integration retain their normal terminal behavior.

Send the password directly to the waiting helper over an authenticated, end-to-end encrypted channel. If that channel is unavailable, keep submission disabled. Never put the password in chat, agent input, terminal bytes, scrollback, snapshots, notifications, logs, clipboard or saved state. Exclude the sheet from screenshots and recent-app previews.

AVS Code uses direct pinned TLS on the LAN. On both pinned LAN and relay HTTPS connections, the phone offers an ephemeral P-256 public key in the terminal hello. This also covers a pinned listener forwarding to a local terminal host. Legacy direct TLS servers can still use the pinned socket if they omit the channel proof. The PC signs the terminal ID and both ephemeral keys with its paired TLS identity. The phone checks the pairing fingerprint and signature before accepting the channel. Each side derives separate prompt and reply keys with ECDH and HKDF-SHA256. AES-GCM protects the prompt and binds the answer to the request ID. A reconnect exchanges fresh keys. The helper consumes one reply per live request. General terminal traffic and the AVS session cookie still use the relay’s standard TLS connection.

**Acceptance checks.** Test foreground and background alerts, cached authorization, wrong password, cancellation, simultaneous sessions, reconnect, timeout, forged terminal text and late replies. Verify that no password appears in recordings or logs.

### 6b. Encrypted local connections

On the same Wi-Fi, AVS Code opens a direct TLS tunnel to the paired PC. Use secure WebSockets (`wss://`) for the terminal and HTTPS for related requests, including photos. The PC terminates TLS locally. No external relay, VPN or internet connection is needed on the LAN.

- **Pair once.** The phone scans a QR code displayed on the PC containing its local address and TLS public-key fingerprint. Save the fingerprint with the pairing. Verify the PC key before sending credentials or session data, even if the address changes.
- **Connect automatically.** Reuse the encrypted connection for terminal input, output, snapshots and control messages. Keep the existing AVS authentication and device permissions. Respect `tunnel_only` when direct access is disabled.
- **Fail closed.** Never fall back to plaintext HTTP or WebSockets. If the PC key changes, stop and require the user to verify the new pairing. Keep sudo replies out of the normal input queue and reconnect buffer. On the away path, a relay-terminated TLS connection alone does not satisfy §6a.

**Acceptance checks.** Connect with internet access disabled, reconnect after a LAN address change, and confirm that an unexpected key or plaintext endpoint is rejected before any credentials leave the phone.

### 6c. Tunnel discovery through ntfy

AVS Code uses ntfy to set up remote connections the same way AVS does today (`avs/relay.py`). Pairing gives the phone the ntfy server and secret topic alongside the PC identity.

1. When the PC opens a tunnel or gets a new tunnel URL, it publishes the address to the paired topic. It refreshes the announcement every 30 minutes so a phone that was offline can find it later.
2. When connecting remotely, the phone retrieves the latest address from ntfy. If the tunnel changes, the phone uses the new address to reconnect and resume the existing session through the §3 handshake. The user never needs to copy a URL.
3. Treat the address as a connection hint. Verify the paired PC before sending credentials or session data. Only the tunnel address goes into the discovery message. Terminal traffic and sudo replies stay on the encrypted connection.

Direct LAN connections remain usable when ntfy is offline. A new remote address does not interrupt a healthy local session.

**Acceptance checks.** Restart the tunnel while the phone is connected and again while it is offline. Verify automatic recovery in both cases, rejection of an untrusted endpoint and uninterrupted local use without ntfy.

## 7. Open questions for the user

1. **Session persistence:** should sessions run inside tmux by default, so they survive an AVS restart (with the redraw trade-off in §2), or as a plain pty?
2. **Shell access:** offer a free shell, or only `claude`?
3. **Keeping photos:** keep original photos (with location) as an option, or always strip?
4. **Code-edit cards:** should they sit under Claude Code's own text diff, or replace it (hide its rows)?
5. **Visual design:** the font, the palette, and the extra-keys row's contents and order. That's the user's call; a mock comes first.

## 8. Milestones (refines the brief)

1. **libghostty for both sides:** a pinned build for x86_64 Linux (PC mirror) and Android (phone), plus a snapshot round-trip test from PC to phone.
2. **The PC session host:**
   - the pty, the ring buffer, the mirror and the WebSocket handshake;
   - resize-first, the lock and offsets;
   - Kitty file-to-inline rewriting;
   - tested with a scripted client: drops, gaps and stale offsets.
3. **The AVS Code terminal view:**
   - vsync drawing, dirty rows, render holds;
   - keys, paste, the extra-keys row and resize;
   - screenshots of a shell, htop and the `claude` interface.
4. **Commands and photos:** the `/` sheet and chips, Kitty images inline, the photo strip and viewer, and photo upload into the prompt.
4a. **Inline inserts:**
   - the `PostToolUse` hook and transcript tailing;
   - anchor search with tracked references and the static-row rule;
   - sized placeholders;
   - image and diff cards;
   - checked by replaying recorded Claude sessions, so that inserts land on the right line every time and nothing moves.
4b. **The Codex interface** as a session type, with its session-log events.
5. **Hardening:**
   - reconnect through the tunnel with a changing address;
   - the AVS-restart path;
   - the security switches;
   - memory caps.

## 9. A prebuilt Android libghostty (checked 2026-12-15)

**Official releases:** only source tarballs, plus prebuilt Apple (XCFramework), WebAssembly and Windows builds (`PACKAGING-LIBGHOSTTY.md`). There's no Android build.

**Maintained: `io.github.xchacha20-poly1305:libghostty-android`**, source at github.com/xchacha20-poly1305/libghostty-cmp, MIT.
- 0.6.0, released 2026-12-03; 10 releases since 2026-10; 70 commits in the last 3 months; last push 2026-12-10.
- One maintainer, no stars.
- The AAR (2.2 MB) has `libghostty_jni.so` for arm64-v8a, armeabi-v7a, x86_64 and x86, from API 21.
- It pins Ghostty `83fb956` (2026-10-27) with four Android and 32-bit patches.
- It covers sessions, dirty-row render frames, Kitty graphics placements and pixels (Android, not web), key encoding, scrollback, selection, the clipboard and OSC 8. It also has a Compose terminal component.

**Caveats:**
1. **Kotlin:** it needs `kotlin-stdlib` 2.5.0 and `kotlinx-coroutines` 1.11.0. AVS Code's `build.sh` (plain Java) would bundle those jars.
2. **Its "snapshot" is a render-frame buffer**, not Ghostty's `snapshot.h` terminal save and restore. The §3 reconnect needs either a small added binding (patch it; offer it upstream) or the formatter-VT replay fallback, which is version-tolerant and re-sends images separately.
3. **The PC mirror:** build upstream libghostty-vt at the **same commit `83fb956`** (Zig, x86_64 Linux) so both sides match.

**Not usable as libraries:**
- composetty: unpublished alpha, idle for about 4 months, no Kitty images;
- expo-libghostty: tied to Expo, ships static `.a` files;
- Chuchu: an app, not a library, quiet since May.

**Decision (the user's, 2026-12-15): build from source, and borrow wrapper ideas.**
- **Build our own:** libghostty-vt from Ghostty's source at a pinned commit, with Zig and the Android NDK. Phone targets are `arm64-v8a` and `x86_64` (for the emulator); the PC mirror is x86_64 Linux at the same commit. No Maven dependency and no Kotlin runtime, so AVS Code stays plain Java.
- **Borrow from libghostty-cmp** where it saves work. It's MIT: any copied code keeps its copyright notice, recorded in AVS Code's licence notes.
  - **The Android build patches** (`patches/ghostty/`): `0002-lib-vt-android-preadv` likely applies to 64-bit Android too; the 32-bit ones (`0001`, `0004`) don't apply to our targets. Check each against the pinned commit before using it.
  - **The JNI layout:** a session object holding the terminal and render state, a `jni.map` symbol export list, and calls grouped into one `Operations` module.
  - **The frame buffer:** a little-endian direct `ByteBuffer` of a header, dirty rows only, and per-cell records plus UTF-16 text (`native/src/snapshot.zig`). The Java renderer reads it without per-cell JNI calls. Adopt the same idea.
  - **Kitty placements** flattened into fixed-size records for the renderer (`native/src/kitty.zig`).
- **Add what it lacks:** a binding for Ghostty's `snapshot.h` save and restore, for §3's reconnect.
- **Versions:** build from libghostty-vt **releases** (`vt-X.Y.Z` tags), starting with the current one (1.1.0 on 2026-12-15).
  - The C ABI is stable from 1.0, so we can take each new release as it comes. `plait-os/scripts/check-upstreams.py` flags new `vt-*` tags daily.
  - The **PC mirror and the phone always move to a new release together.** The snapshot format is versioned separately and isn't covered by the ABI promise (`snapshot.h`).
  - If they ever differ anyway, the §3 handshake falls back to VT replay.
