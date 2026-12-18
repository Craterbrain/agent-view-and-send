# AVS for Linux

Build from the repository root with a recent stable Rust toolchain and a C build toolchain for the TLS dependencies.

```sh
cargo build --release --locked --manifest-path native/Cargo.toml --bin avs
cargo test --locked --manifest-path native/Cargo.toml
./avs.sh --help
```

Keep the binary in this checkout. It locates the browser assets in `web/`, the terminal sudo wrapper in `bin/`, and the askpass launcher in `hooks/` relative to the checkout. Set `AVS_REPO` to the repository root if the binary lives elsewhere. Build the release binary before testing so terminal sessions can use the askpass launcher.

## Entry points

- `avs serve` starts the HTTP and TLS listeners, chat providers, file and view routes, terminal sessions and relay. The service reads the existing AVS configuration and data directory.
- `avs hook claude` handles Claude permission requests and questions. `avs hook term` delivers terminal events.
- `avs mcp` exposes send, show, html, inbox, comments, wait, status and clear over local standard input and output. Configure the MCP client with the absolute path to `avs.sh` and the single argument `mcp`.
- `avs tunnel-check` reads the latest relay address from the paired topic and verifies a fresh signed response. It exits successfully only if the remote endpoint proves it knows the pairing secret.
- `avs __health` checks the running daemon. `avs restart --check` previews blockers. Use `avs restart` to check other sessions and compact the requesting chat after its turn finishes. Unchanged chats skip repeat compaction. An explicit `--no-compact` keeps the checks. An explicit `--force` bypasses both and can interrupt work.

The library in `src/` shares storage, authorization, transcript, event, child process and PTY operations. The production binary lives in `src/bin/avs/`. The separate offline chat and loopback hosts are test utilities.

## Verification

The CLI and daemon integration tests use temporary profiles. They cover file handling, chat events, terminal replay, authorization and the Android sudo protocol. Install Hugo and a JDK for the Markdown and phone interoperability tests. Run `code-app/tools/fetch-libghostty.sh` for screen restoration. Without the mirror library the test checks that no stale terminal is listed after restart.

## Historical memory measurements

Before retiring the migration harness we compared both daemons using temporary loopback profiles with the relay off. Each run loaded 1,024 synthetic Claude messages with about 32 MiB of progress records and opened eight PTYs. Each PTY produced 6 MiB and replayed 4 KiB on reconnect.

Median resident memory in MiB over three alternating runs on this PC

| Daemon | Idle | After chat | Eight terminals | Reconnected | After close |
|---|---:|---:|---:|---:|---:|
| Python with Rust library | 64.74 | 65.77 | 102.45 | 103.29 | 68.65 |
| Rust | 7.12 | 9.26 | 46.54 | 46.55 | 8.44 |

These numbers exclude the clients and child processes. The eight synthetic terminal children summed to about 79 MiB RSS in either mode, including shared pages. No live model provider, personal transcript or public tunnel was used. Rust restores checkpoints in 64 KiB chunks directly into the mirror and bounded replay ring before launching the new program. Closing a session releases the ring even when an asynchronous task still references the session.
