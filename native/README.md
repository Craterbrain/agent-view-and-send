# AVS native library

The same crate builds a reusable Rust library, the shared object `libavs_chat.so` that the Python daemon loads at import, and the standalone Rust host binaries. AVS does not start without the shared object: build it with `cargo build --release` before running or restarting AVS. The shared object borrows input during a call. Its event queue owns a copy of each queued frame, with a separate handle per listener. It starts no workers and needs no separate runtime. The Python daemon still owns network connections, session state, approvals and protocol writes.

The components below were migrated one at a time behind `AVS_*` switches (python, shadow, rust), checked in shadow mode, and switched to Rust on the live service on 2026-12-17. The Python implementations and the switches were then removed. A native library runs inside AVS, so a crash in it takes the daemon down. Run the tests below before restarting onto a new build.

## Native components

* Access: the credential check over normalized HTTP fields (`native/src/access.rs`). Python keeps the network allowlist, which runs first, and the upgrade check, early socket drop, replay cache and application middleware. A malformed request to the verifier is refused with 403.
* Chat filter: starting at 4096 bytes Rust skips decoding Codex JSON-RPC, Claude stream events and Claude transcript records the handlers ignore. Requests and replies with an ID always pass through for Codex. Smaller messages are decoded directly, which is cheaper than scanning them. Keep the event lists and tests in sync with provider handlers.
* Chat session check: decides whether a Claude chat changed since its last compaction. Rust inspects recent JSON records using borrowed fields and returns ignore, activity or summary. For a boundary record, or one it cannot classify, Python decodes it to read the boundary ID. Records are scanned backward in 64 KiB blocks. A later user message, assistant response or queued command prevents skipping. The Codex check still uses the full latest turn from its RPC.
* Chat retention: the shared history cutoff. Both providers keep the configured number of days or the window before the latest activity, whichever includes more chats. This only affects listings.
* Transcript projection: converts Claude records of 4096 bytes or more into phone items. It handles text, thinking, queued prompts, tool results, compaction notes and image references, borrowing embedded image strings and decoding only the header bytes for PNG, JPEG, GIF and WebP. Commands, tool input that needs Python's JSON formatting, unsupported images and output over 64 KiB go to the Python renderer for the whole record, as do all small records.
* Event queues: the bounded FIFO for Codex WebSocket events, both Claude streams and per-phone terminal delivery. Rust copies each frame into the listener's queue.
* Chat processes: Rust spawns the provider CLI directly, closes unrelated descriptors on exec, and hands two pipes and a Linux pidfd to the event loop. It signals and reaps through the pidfd. No shell, wrapper or polling thread. Requires Linux pidfds and close_range with CLOEXEC. A launch failure is reported, never retried, so a session is never started twice.
* Terminal processes: Rust opens the PTY master and slave close-on-exec, applies the initial window size, creates a new session and sets the controlling terminal before exec, then returns the master and a pidfd. The exit status is collected on the event loop. Requires TIOCGPTPEER, pidfds and close_range with CLOEXEC. Python owns readiness, process-group signal escalation, session restoration and the Ghostty mirror.
* Terminal I/O: nonblocking PTY reads, writes and window-size changes. Rust borrows the master descriptor for each operation and retries interrupted syscalls.
* Terminal replay: a circular buffer per terminal, allocated on demand up to the 4 MiB history limit. Reads copy just the requested range across either side of a wrap. Absolute offsets, resize marks and snapshot decisions stay in Python.
* Terminal registry: the running count against the terminal limit, the shared shell and which sessions are due to close (eight hours without a phone while running, ten minutes after exit). Rust keeps IDs, flags and timestamps in insertion order. Session IDs are twelve hexadecimal digits, checked when a session is created. Python keeps the live sessions and checks every proposed expiry against them before closing anything; an unconfirmed proposal is dropped with a warning.
* Both chat launchers share shutdown handling. AVS closes stdin, sends TERM, then escalates to KILL after five seconds if needed. A failed Codex handshake stops that child. After a crash the next client request can start a fresh process. AVS does not replay commands automatically.
* The shared Python request tracker owns each provider process's unanswered RPCs. It removes entries on failed sends, timeout and cancellation. Replacement processes get fresh trackers. Old readers cannot publish to the new session.
* Python reads complete Claude records up to the file size observed at entry. It leaves partial lines for the next poll. Memory still depends on the largest line and the response being assembled.

## Slow connections

The shared event path encodes each notification once. Each chat listener can retain up to 1,024 events and 4 MiB of UTF-8 payloads. An event exceeding either budget closes the subscription and releases all its queued frames. This applies even to a single oversized notification. Other subscribers continue independently. WebSockets request a retry with close code 1013 on overflow or a 30-second send timeout. SSE ends when the stream writer can resume. Reconnecting clients refresh chat state and receive still-pending questions from the provider. Uncommitted live deltas may disappear until the transcript catches up.

These limits apply to queued broadcasts. Initial state, pending question replay, the current send, network buffers, and Codex RPC responses are separate. Each Codex connection allows up to 16 concurrent RPC jobs. Clients pull large thread histories through RPC or the transcript API. A dropped connection never automatically resubmits a command.

Measured with the removed `queue_replay.py`: With one continuously consuming listener and one stalled listener, the active listener received all 8,192 synthetic 8 KiB messages. The old queue retained all 8,192 and peaked at 87.4 MiB. Both new queues reached 509 frames before the next frame crossed the byte limit. Python peaked at 25.1 MiB and Rust at 25.5 MiB. The saving came from bounding the backlog. These measurements exclude transport, providers and the rest of the daemon.

## Pipe buffering and compression

The stdout reader uses a 512 KiB asyncio flow-control limit, independent of the 64 MiB JSON record limit. Asyncio can read beyond the flow-control threshold. Long records are assembled in chunks. An oversized record is discarded up to its newline and logged without its contents. In the removed `process_replay.py`, 8,192 simulated messages with a 250 ms pause peaked at 121.5 MiB with the old window, 23.0 MiB with bounded Python and 23.7 MiB with Rust. These are parent process peaks, excluding the fake CLI.

Median elapsed times across three runs on this PC were 1.584 s Python and 1.591 s Rust for transcript replay, 120 ms and 95 ms for large images, and 214 ms and 228 ms for bounded queues. The Rust measurements include the Python host and calls across the library boundary.

`compression_replay.py` requires Python 3.14 and reads local Claude history. It constructs one event per displayable record and compares byte storage and verified round trips with a backlog of 128 events. For 33,916 frames, the plain path took 6 ms and processed 32.29 MiB. Zstandard level 1 took 247 ms for 17.42 MiB, or 112 ms for 20.53 MiB when applied only at 1 KiB and above. These totals describe cumulative payload, not peak RSS or network traffic. Live queues stay uncompressed.

## Terminal verification

`tests/test_terminal_native.py` checks terminal ownership, foreground group, Ctrl-C delivery, exit codes, working directory, argument boundaries, removal of AVS_TOKEN and failed launch cleanup. It runs without a Ghostty installation and covers asyncio and uvloop. The full terminal tests also exercise the phone protocol, screen snapshots, restore, shared sessions, encrypted sudo and escalation for a process that ignores hangup.

The removed `terminal_replay.py` ran eight synthetic histories in fresh processes and compares SHA-256 digests for partial reads and final replay. Each history receives about 32 MiB of uneven chunks and retains 4 MiB. Across three runs, median peak process RSS was 79.43 MiB for Python, 112.17 MiB for shadow and 58.60 MiB for Rust. Median elapsed times were 244, 365 and 100 ms respectively. This measures the history workload and interpreter overhead. Live PTYs, providers, screen mirrors and networking are excluded.

### Whole daemon

`daemon_replay.py` starts the real daemon entry point with temporary credentials, loopback-only listeners, relay off and synthetic chat and terminal data. It loads a 1,024-message Claude transcript, opens eight terminals (one the shared shell) that each print about 6 MiB, reconnects each from near its end, then closes them all. Median RSS of the daemon process across three runs, measured before the Python implementations were removed:

| MiB | idle | chat loaded | 8 terminals | reconnected | all closed | peak |
|---|---:|---:|---:|---:|---:|---:|
| Python | 64.2 | 65.2 | 115.5 | 115.5 | 71.3 | 114.6 |
| Rust | 64.8 | 65.9 | 102.5 | 103.1 | 69.2 | 102.0 |

The shells themselves add about 79 MiB and are not counted. Idle and chat memory are the interpreter and its libraries; the native library adds about 0.6 MiB. The saving while terminals are open comes from the replay buffers.

The first run of this test found that closing terminals freed nothing: RSS stayed at the loaded level in both modes. Two causes, both fixed. Each terminal's mirror registered its libghostty callbacks with `ctypes.cast`, whose result shares the callback's `_objects` dict and stores the callback in it. That cycle held the callback, its closure, `Session._reply` and so the whole session with its 4 MiB history until the cyclic garbage collector happened to run. The mirror now passes `c_void_p.from_buffer`, the same address with no cycle, and `test_closed_session_is_freed_without_cyclic_gc` checks with the collector disabled. Second, glibc keeps large freed blocks once its adaptive mmap threshold has risen, so the Python bytearrays went back to the heap but not the system. `Host.remove` now calls `malloc_trim(0)` after a session goes (glibc only, a few milliseconds, once per close). Before these fixes closing all eight left Python at 100 to 116 MiB and Rust at 71 to 103 MiB.

### Input and persistence

Phone input is serialized per terminal. The writer submits up to 64 KiB at a time and waits for writability after a partial write. Pending bytes are capped at 256 KiB including synchronous mirror replies and local commands. The WebSocket message being handled is separate. A 30-second stall while waiting for a chunk to drain ends the connection. Terminal shutdown removes the writer callback and wakes pending senders. The direct and relayed tests verify a 2 MiB binary paste against a SHA-256 digest from a slow PTY reader.

Checkpoints use the JSON and gzip VT format. Ghostty still allocates the formatted screen and scrollback once. Python feeds that buffer to gzip in 64 KiB slices and stages both files privately before replacing each individually. The two renames are not a single filesystem transaction. Restore validates the gzip stream and locates the final non-newline byte before rewinding and replaying bounded chunks. This trades a second decompression pass for bounded memory even with a long trailing run of blank lines. The program starts only after replay succeeds.

`checkpoint_replay.py` checks save and restore digests in fresh processes with 32 MiB of synthetic VT data. Across three runs median peak RSS for saving fell from 83.31 to 51.64 MiB and restoring from 83.38 to 19.88 MiB. The save test includes a simulated Ghostty formatter allocation. The restore test includes hashing the replayed bytes. Both exclude the live screen mirror, PTY processes and networking.

## Isolated Rust host

`avs-chat-host` reads bounded JSON lines over inherited streams. The harness connects a private Unix socket pair, with no public port, filesystem socket, provider launch or AVS credentials. It checks notification filtering, retention, overload, reconnect and transcript projection. The initial local run measured 2,552 KiB idle and 8,796 KiB peak for the Rust host alone. It matched Python for 9,481 large records and explicitly requested fallback for 2,269. This is a component test host. It cannot serve the phone or replace the daemon.

## Isolated HTTP and TLS listener

`avs-loopback` binds only to an ephemeral IPv4 loopback port. The test harness supplies a random pairing token and temporary inbox and outbox via stdin. The server reads no live configuration. It drops unauthorized requests without a response, verifies host-bound signed discovery with a two-minute clock window and replay protection, and issues the pairing cookie. The listener handles one request per connection, allows 32 concurrent connections, limits headers to 16 KiB and 64 fields, and applies a three-second header deadline.

The optional `tls_dir` points to a temporary AVS certificate directory containing `cert.pem` and `key.pem`. When configured, this listener requires TLS, uses the paired SPKI fingerprint format, and marks the pairing cookie Secure. A bad key or certificate prevents startup. Session tickets and the session cache are disabled. Without this option the loopback test listener uses plain HTTP.

When `chat_port` is configured, Rust accepts authenticated `/cc-ws` and `/codex-ws` connections and forwards messages to the trusted Python test daemon at that fixed port on 127.0.0.1. Rust supplies the same pairing cookie to the backend. Only use a private test token and a port owned by the test backend. The Python daemon owns provider sessions, pending approvals and reconnect snapshots. The Rust listener forwards one message at a time with a 30-second send deadline and a 32 MiB message cap. Direct AVS Code connections receive Claude events at `/api/cc/events` as server-sent events. Reconnecting after a drop reloads outstanding questions from Python.

Set `terminal_port` independently to enable authenticated terminal WebSockets with TLS. The test listener accepts only `/term-ws/` followed by twelve lowercase hexadecimal digits. The trusted loopback Python backend owns the PTY, replay buffer, resize handling and sudo channel. Both ends use the same temporary pairing identity. The backend receives a plain loopback WebSocket without forwarded scheme headers, so older phones that require direct TLS password submission cannot submit passwords through this relay. The current Android channel seals its replies end to end. Tests use a scripted PTY and synthetic password with the Android Java channel, including tampered replies, cancellation and replay. The listener also accepts the phone’s terminal HTTP requests over TLS. It forwards listing, new and shared sessions, kill, close and image downloads to the same fixed backend. Python keeps the session registry and the local tool event hook. A command must fit in 64 KiB and contain a JSON object, with empty bodies allowed for kill and close. Rust rebuilds backend requests, omits client-supplied forwarding headers and query parameters, streams image responses and never retries a command.

Terminal clients have an 8 MiB or 1,024-frame backlog limit, whichever comes first. The initial mirror snapshot and the frame being sent sit outside that budget. The 4 MiB PTY history remains shared by all phones. A full queue or a 30-second send timeout requests a reconnect with code 1013. The phone resumes from its last applied offset. Each session keeps up to 320 resize marks so a quiet PTY cannot grow its resize history indefinitely. A matching phone receives a snapshot if its offset needs a discarded mark. Without a compatible mirror it gets recent output at the current size.

Measured with the removed `queue_replay.py --terminal`, a stalled phone alongside a consuming phone: One run delivered all 4,096 frames of 16 KiB plus headers to the active phone. The prior unbounded queue peaked at 89.27 MiB and retained all frames. Both bounded implementations retained up to 511 frames, with peak RSS of 33.28 MiB for Python and 33.94 MiB for Rust. The memory reduction comes from bounding the queue. The benchmark excludes PTYs, screen mirrors, transports and provider processes.

Authenticated file operations include streamed downloads, `/api/upload` for the inbox and `/api/cc/upload` for the separate code-inbox. The AVS Code thumbnail route accepts only direct children of its box. Opening a download rejects hidden files and symlinks. Hyper handles both chunked and fixed-length requests after authentication. Uploads are limited to 64 parts, 120 seconds per request and `max_upload_mb` per file (default 2048). Each upload stages hidden files inside the destination directory. Malformed or oversized multipart data drops staged files. A completed batch publishes files with collision-safe names. A filesystem error during publication can leave already-published files in place. This test listener does not send desktop notifications or clean the code inbox.

The JVM test uses the real Android `Ws.java` with substitutes for the Android version and Base64 APIs. The host tests cover pinned TLS, chunked uploads, filename collisions, oversize rejection, reconnect and replay of unanswered questions. `upload_replay.py` verified a 32 MiB encrypted transfer in both directions by SHA-256. One run measured 4.77 MiB warm and 5.15 MiB peak RSS for the Rust listener alone, excluding the client and Python backend.

The state response remains minimal. Active views, the browser UI, chat control endpoints, terminal sessions, encrypted sudo, the public relay, deletion and restart coordination still require Python. The isolated listener cannot replace the production daemon.

`listener_replay.py` runs isolated servers one at a time, checks a 32 MiB download by SHA-256 and times 100 requests per route using fresh connections. Across three runs the median warm RSS was 58.72 MiB for the Python app and 2.81 MiB for the smaller Rust listener. Median round trips for authenticated ping were 0.468 ms and 0.110 ms respectively, and 0.515 ms and 0.163 ms for a one-file state response. The Python app includes other routes and framework machinery. These figures do not estimate full replacement memory, TLS or remote chat performance.

## Verify from the repository root

```sh
cargo build --manifest-path native/Cargo.toml --locked --release
cargo test --manifest-path native/Cargo.toml --locked
.venv/bin/python -m pytest -q tests
.venv/bin/python native/checkpoint_replay.py
.venv/bin/python native/compression_replay.py
.venv/bin/python native/host_replay.py --local
.venv/bin/python native/provider_smoke.py
.venv/bin/python native/listener_replay.py
.venv/bin/python native/upload_replay.py
.venv/bin/python native/daemon_replay.py
```

`daemon_replay.py` after the removal: idle 64.6, chat 65.6, 8 terminals 102.3, reconnected 102.6, all closed 69.2, peak 101.5 MiB (one run).

### Migration measurements

These compared the Python and Rust implementations while both existed. The comparison scripts (`replay.py`, `queue_replay.py`, `process_replay.py`, `terminal_replay.py`, `session_replay.py`) were removed with the Python paths; they are in the history before that commit.

The first local comparison covered 127,165 lines. The previous whole-file reader peaked at 489 MiB, streaming Python at 44 MiB and streaming with Rust at 43 MiB. The large reduction came from streaming.

With projection enabled, Rust handled 9,481 of 11,750 large records in the same local history and Python the rest and all small lines. The phone responses matched after normalizing JSON key order. A synthetic workload with four 16 MiB base64 images dropped from 86 MiB to 58 MiB peak.

The session check with one synthetic 16 MiB attachment peaked at 71.47 MiB with Python and 39.87 MiB with Rust (median of three); scan time 48.73 ms and 18.56 ms.

## Next stages

The plan is to move the rest of the daemon to Rust in stages, keeping the Python server until the Rust host can serve the phone.

1. Evaluate the remaining projection fallbacks, especially tool input. Preserve Python formatting and key order.
2. Extend provider tests beyond handshakes to simulated reconnects and interrupted work. `provider_smoke.py` initializes and stops the installed Codex and Claude CLIs through the Rust launcher with empty profiles, sending no model request.
3. Extend the isolated Rust host with the remaining AVS services. Keep one owner of each live session. Verify pairing, anonymous connection drops, encrypted sudo, restart protection, terminals and file transfers before any cutover.
