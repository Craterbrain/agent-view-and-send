# AVS: Agent View and Send

Lets an AI agent running on your PC **show you things on your Android phone** (a Markdown report, a to-do list, an image, a PDF, a page served on the PC),
**send you files**, **receive files back**, and **read your comments** on what it showed, with no VPN account and no router port-forwarding.

- **View** tab: whatever the agent last showed. Markdown renders as a small e-reader with a Contents drawer, and follows the agent's edits live.
- **Files** tab: files from the agent (an `.apk` gets an Install button) and a place to send files back.
- **Comments**: every rendered Markdown page has a comment box, and every checklist item has its own. The agent reads them with `avs comments`.
- **AVS Code** (a second, native app): Claude Code and Codex chats, real terminals on the PC, and Claude's permission prompts and questions, all from the phone.

```
Android app (WebView shell) ──► home Wi-Fi: http://PC:8787
                            └─► anywhere: Cloudflare quick tunnel (cloudflared, no account)
                                the tunnel address is posted to a secret ntfy topic that the phone reads
PC:  avs.service (Rust, Tokio and Hyper)  +  `avs` command for the agent  +  ~/AVS/{outbox,inbox,view}
```

[Current security precautions](#safety) · [Device security diagram and guide](#device-security-preview)

## Requirements
- A Linux PC with a current stable [Rust toolchain](https://rustup.rs), a C compiler, make and OpenSSL. The daemon uses pidfds and `close_range` (Linux 5.11+).
- An Android phone (8.0+). Signed APKs of both apps are on the [Releases](https://github.com/Craterbrain/agent-view-and-send/releases) page. To build them
  yourself instead: a JDK (17+) and the Android SDK command-line tools (build-tools 35, platform 35, under `~/Android/sdk` or `$ANDROID_HOME`); AVS Code also
  needs the Android NDK.
- Optional: [Hugo](https://gohugo.io/) (rendering Markdown), [cloudflared](https://github.com/cloudflare/cloudflared) (reaching the PC away from home),
  `qrencode` (a QR code for pairing), `notify-send` (a desktop note when the phone sends something), the
  [Claude Code](https://docs.anthropic.com/en/docs/claude-code) and [Codex](https://github.com/openai/codex) CLIs (the chat tabs).

## Install
On the PC, from a clone of this repository:
```
cargo build --release --locked --manifest-path native/Cargo.toml --bin avs
mkdir -p ~/.local/bin
ln -s "$PWD/avs.sh" ~/.local/bin/avs
mkdir -p ~/.config/systemd/user && sed "s|@DIR@|$PWD|g" contrib/avs.service > ~/.config/systemd/user/avs.service
systemctl --user daemon-reload && systemctl --user enable --now avs
systemctl --user status avs           # running? (journalctl --user -u avs shows why if not)
avs pair                               # prints the pairing QR and avs://pair?… link (it is the key to your files; keep it private)
```
The first start writes `~/.config/avs/config.json` (mode 600) with a fresh token; see `native/src/store.rs` for defaults. For the home-Wi-Fi path
allow the ports once, for example `sudo ufw allow from 192.168.0.0/16 to any port 8787,8788 proto tcp` (8788 is AVS Code's encrypted port; the tunnel needs
neither). After pulling a new version, rebuild the binary and run `avs restart`.

### Upgrading an existing installation

Rebuild the binary, regenerate the systemd user unit with the `sed` command above, then run `systemctl --user daemon-reload` and `avs restart`. Check for old overrides with `systemctl --user cat avs`. The effective command should end in `native/target/release/avs serve`. Keep your existing config, pairing and data. Update external Claude hooks to the command below. The old virtual environment and shared AVS library can be removed once the new service is healthy.

For an MCP client, configure the absolute path to `avs.sh` as the executable with `["mcp"]` as its arguments. This provides send, show, html, inbox, comments, wait, status and clear over stdio.

On the phone: install `avs-<version>.apk` from [Releases](https://github.com/Craterbrain/agent-view-and-send/releases) (open it on the phone, or
`adb install` it; check it against the release's `SHA256SUMS`). Or build it with `android/build.sh` (plain SDK tools, no Gradle; it signs with a throwaway debug
key it creates on first run) and `adb install -r android/build/avs.apk`. Open the app and paste the `avs://pair?…` link once (or open that link on the phone).
Share any file to **AVS** from another app to send it to the PC.

Release APKs and your own builds are signed with different keys, so Android will not update one with the other: uninstall first when switching (pair again
afterwards). Release signing certificates (SHA-256):
- AVS `6d98da97686cc8fe8e60bc60edcdb8167a3a1e335b6c3ce67a53860a8329986c`
- AVS Code `32118ca466be03efd430ae1abc1b7196a750a7eb29142ea868911f82d6385ea5`

Check with `apksigner verify --print-certs FILE.apk`.

### AVS Code (optional)
Install `avs-code-<version>.apk` from [Releases](https://github.com/Craterbrain/agent-view-and-send/releases), then on the PC:
```
code-app/tools/fetch-libghostty.sh     # Ghostty's terminal library (phone and PC copies), checked against its SHA256SUMS
avs restart                            # picks up the PC copy
```
To build the app yourself, run the same fetch, then `code-app/build.sh` and `adb install -r code-app/build/avs-code.apk`.

`fetch-libghostty.sh` uses curl and jq to download prebuilt libghostty-vt from GitHub releases; `code-app/tools/build-libghostty.sh` builds it from Ghostty's signed source instead
(needs zig and minisign). The PC copy in `code-app/native/pc/` lets AVS keep a mirror of each terminal screen, so a phone that reconnects sees the screen as it
was; restart AVS after fetching it. Pair AVS Code with the same `avs pair` link.

To answer Claude Code's permission prompts and `AskUserQuestion` questions from the phone, for Claude sessions you start yourself, add the hook to
`~/.claude/settings.json` (sessions AVS starts get it automatically):
```json
{"hooks": {
  "PermissionRequest": [{"matcher": "*", "hooks": [{"type": "command", "command": "/path/to/avs/avs.sh hook claude", "timeout": 960}]}],
  "PreToolUse": [{"matcher": "AskUserQuestion", "hooks": [{"type": "command", "command": "/path/to/avs/avs.sh hook claude", "timeout": 960}]}]
}}
```
The hook waits up to 15 minutes (`AVS_CLAUDE_WAIT`) for an answer; "Answer on PC", no answer, or AVS not running all fall back to Claude Code's own prompt.

## Using it
These are the commands an agent runs. They use the folder `~/AVS` directly, so they need no network.
```
avs send FILE...            # the phone can download it from Files
avs show http://localhost:8090   # a page served on this PC; AVS passes it through, so it works from anywhere (use relative links)
avs show page.html | image.png | report.pdf | folder-with-index.html
avs show notes.md report.md      # Markdown: rendered with Hugo; pages add up behind a Contents drawer (--reset starts over, --once: no live updates)
avs show tool.md --api 8123      # a hybrid page: its own <script src="tool.js"> may call the live server on PC port 8123 (AVS.get(8123, "path"))
echo '# Note' | avs show --title Note
echo '<h1>hi</h1>' | avs html --title Test
avs inbox [--new] [--take DIR]   # files the phone sent
avs wait [--timeout S]      # blocks until the phone sends a file or writes a comment; run it in the background to be told
avs comments [--new] [--page TEXT] [--json]   # what the person wrote in the comment boxes (--new: not reported before)
avs clean [--days N] [--dry-run]   # delete outbox files older than N days (default: outbox_keep_days in the config)
avs clear | status
```

### Showing Markdown
`avs show` works out what it is given (a web address, Markdown, or any other file or folder; `avs view` is the same command). For Markdown it renders with Hugo into a
small static site laid out like an e-reader: a hamburger **Contents** drawer listing every page, the current position, and prev/next chapter links. The built page is
static, so it reaches the phone the same way a file does. Nothing is copied or edited: Hugo mounts each Markdown file, and only the image files that page names, from
where they live (it cannot see anything else in those folders), and a small watcher rebuilds when a source changes, so the phone follows your edits and keeps its
place; it stops by itself when something else is shown.

For a page that *does* something (buttons, live data) run a real server and `avs show http://localhost:PORT` instead, or make the page a **hybrid**: write the Markdown
with a plain `<script src="tool.js">` (and `<link href="look.css">`) next to it, run the live server on a port, and `avs show tool.md --api PORT`. Those script and style
files are mounted in place like images (only the ones the page names; a script's own imports are not followed). Each page has `AVS.url(port, path)` and
`AVS.get(port, path)`, which find the pass-through address and return the parsed JSON or text. The page may read only the port it was given with `--api` (the server
sends the CORS header for that port and nothing else; `--reset` forgets it). The pass-through is GET only, so an action that changes something should take a
one-time code.

### Comments
Every page `avs show` renders from Markdown gets a comment box at the end, and every checklist item (`- [ ]`) gets its own under it, so a to-do list is just a Markdown
file with checkboxes. The person types and taps Save comment; the app (which holds the login) stores it in `~/AVS/comments.json` with the page's title and source file,
shows it again on the next visit, and a PC notification appears. Read them with `avs comments --new`, or let `avs wait` wake you for them like a file. An empty comment
removes it; an item is matched by its bold title, so renaming an item starts it fresh. The boxes show only inside the app (a page opened in a plain browser tab has
nowhere to send them) and not on pages shown with `avs show FILE.html` or a web address.

### Housekeeping
Opt-in: set `"outbox_keep_days": 7` in `~/.config/avs/config.json` and the server removes outbox files older than that every hour (0, the default, keeps everything;
the inbox is never touched). Pages built from Markdown are scrapped automatically `"view_keep_hours"` (default 2) after their last use: being shown, rebuilt after an
edit, or opened on the phone. If the scrapped page was on screen, the View tab empties. The `.md` files are never touched, and `avs show` builds them again. 0 keeps them.
In the app's Files tab an `.apk` in "From your agent" has an **Install** button: the app downloads it and opens the system installer (the
first time, Android asks you to allow AVS to install apps).

The optional **Chat** tab is a phone-sized client for [OpenCode](https://opencode.ai) on the PC, laid out like the Claude app: a drawer of chats (search, grouped by day, long-press to rename or delete), replies rendered as Markdown with tool steps folded into one line ("3 steps", tap to see commands and output), cards to answer permission requests and questions, and a composer with attachments, the agent (Build/Plan) and a model picker; the send button becomes Stop while it works. Typing `/` opens a command menu that narrows as you type: `/new`, `/model`, `/agent`, `/compact`, `/undo`, `/redo`, `/fork`, `/rename`, `/usage` and `/reload` (OpenCode reads skills once, so a new skill appears after `/reload`) run in the app, and OpenCode's own commands and skills (`/review`, `/init`, …) are run by OpenCode; a message sent that way shows as the command you typed. The chart button in the bar shows usage (context, tokens, cost, the last limit notice). **OpenCode web** in the drawer opens OpenCode's own full UI. Run `opencode serve --hostname 127.0.0.1 --port 4096` on the PC and set `"opencode_url": "http://127.0.0.1:4096/"` plus `"opencode_directory": "/path/to/project"` in `~/.config/avs/config.json` (put `user:password@` in the URL when `OPENCODE_SERVER_PASSWORD` is set). AVS proxies everything under `/oc/`, so the pairing token protects it at home and through the tunnel and the phone never talks to OpenCode directly. Live events travel as WebSocket messages (`/oc-stream/…`), because the Cloudflare quick tunnel holds a streamed HTTP response back until tens of KB have built up, which kept OpenCode's replies from ever appearing away from home; the socket is closed whenever the app is in the background.

The **Codex** tab is the same kind of chat for the [Codex CLI](https://github.com/openai/codex) on the PC, and needs nothing but `codex` on the PATH (or `"codex": "/path/to/codex"` in the config); the tab is hidden when it is not found. AVS runs one `codex app-server` itself and relays it over a WebSocket (`/codex-ws`, same pairing cookie and tunnel as the rest), exposing only the chat methods. It has a drawer of chats (search, grouped by day), streamed replies with commands and file edits folded into steps, a composer with attachments (the + button, paste or drag: pictures go to Codex as images, other files are saved to the inbox and named in the message), a model picker, and Stop. Codex runs permissively: chats start with no approval policy and full access, and AVS answers Codex's command, file-edit, permission and MCP approval requests itself, so only Codex's own questions come up as cards (one nobody answered is shown again when the phone reconnects). Treat the tab as full control of the PC. The chart button shows usage: plan limit windows with when they reset, context and tokens for the open chat, and a banner above the composer once a limit is nearly or fully used. Typing `/` opens the command menu: `/new`, `/model`, `/compact`, `/review` (uncommitted changes, or `/review what to look for`), `/undo` (drops the last message from the chat; files are not reverted), `/fork`, `/rename`, `/stop`, `/usage` and `/reload`, plus every Codex skill (`/imagegen`, …) which starts a turn with that skill attached. `"codex_directory"` is where new chats start (default: the home folder).

### AVS Code
AVS Code is a native app for running agents on the PC from the phone. It talks to the same AVS server, at home over its own pinned-TLS port and away from home
through the tunnel.

- **Claude** chats run the `claude` CLI on the PC (`"claude"` in the config if it is not on the PATH; new chats start in `"claude_directory"`, default the home
  folder). Replies stream in, tool steps fold into one line, and permission prompts and questions appear as cards above the composer with the choices to tap.
  Chats from your own Claude sessions on the PC show up too, read from their transcripts.
- **Codex** chats work as in the Codex tab above.
- **Terminals**: the terminal button opens a real shell, `claude` or `codex` in a terminal on the PC (up to `"terminal": {"max": 8}` at once). They keep running
  while the phone is away and reconnect where they were; one shared shell is always a tap away. A terminal with no phone attached is closed after eight hours, and
  one whose program has exited after ten minutes.
- **sudo from the phone**: in an AVS terminal, `sudo` asks for the password in a secure sheet on the phone. The phone checks the PC's key from the pairing link
  and the password travels encrypted end to end, even through the tunnel.

### Restarting AVS
Use `avs restart` rather than restarting the service directly. It first checks for work a restart would break: running Codex turns and background commands,
Claude chats mid-turn, unanswered questions and live terminals. If an agent runs it from inside an AVS chat, it waits for that turn to finish and compacts
that chat before restarting unless it is unchanged since the last successful compaction. A separate unit then checks the new process answers (`journalctl --user -u avs-guarded-restart -f`).

```
avs restart --check        # list what would block a restart; changes nothing
avs restart                # restart when nothing is blocked
avs restart --no-compact   # keep the checks, skip compacting the requesting chat
avs restart --force        # skip checks and compaction; can interrupt other sessions
```

## Safety
AVS gives a paired phone access to a folder on your PC and lets an agent put pages in front of you, so read this before you use it.

- **The token is the key.** Everything needs the access token (192-bit, generated on first run, in `~/.config/avs/config.json`, mode 600). The pairing link and QR
  code contain it: treat them like a password. The tunnel address is public but useless without the token.
- **Who can connect.** Direct connections are limited to this PC and private home-network addresses (`allow` in the config). Away from home, traffic arrives through
  the tunnel from this machine, so the token is the only guard there.
- **Encryption in the AVS (WebView) app: not end to end, and not on the home network.** The access token is a password, not an encryption key; it does not encrypt anything. On the home
  network the phone talks to the PC over plain `http://`, which is **not encrypted**: anyone on the same Wi-Fi who can capture traffic can read it, including the token.
  Away from home the address is `https://…trycloudflare.com`, so the phone-to-Cloudflare leg is TLS, but Cloudflare ends the encryption and relays to your PC, so
  Cloudflare can see what passes through, token included. For real end-to-end encryption put the PC and phone on something like WireGuard or Tailscale and serve HTTPS
  yourself; AVS does not do that.
- **AVS Code** connects at home over TLS to port 8788 and checks the PC's certificate against the fingerprint in the pairing link. Away from home it goes through
  the tunnel like the other app, so Cloudflare sees that traffic, except sudo passwords, which are encrypted end to end.
- **The chat tabs and terminals are full control of the PC.** Anyone holding the pairing link can run commands as you. Pair only your own phone.
- **Tunnel only (opt-in).** If you would rather never use plain http, set `"tunnel_only": true` in `~/.config/avs/config.json`, restart the service and run `avs pair`
  again. The PC then listens on itself only (nothing on the home network can connect), the pairing link carries no home-network address, and the phone always uses the
  https tunnel. It needs cloudflared and `"relay": true`, is slower, and trusts Cloudflare as above. `avs status` says which mode is on. The default is unchanged.
- **Only show pages you trust.** A page the agent shows runs in a sandboxed iframe with no cookies and no access to the app's API, but its address contains the token
  (that is how its relative links work). A malicious page's script could use that address to make GET requests through the pass-through to any port on this PC except
  AVS's own, and to read the ones you gave it with `--api`. Treat what you `avs show` as code you are running.
- **The pass-through is GET only,** and `--api PORT` opens cross-origin reads for that one port only. Anything that changes state should be guarded by a one-time code.
- **Notifications** go through [ntfy.sh](https://ntfy.sh) (or your own UnifiedPush distributor) on a secret, per-install topic; they carry a title and a few words,
  not file contents. The tunnel address is also posted to that topic.
- **Not audited.** This is a personal tool shared as is. It has not had a security review. Run it on a machine and network where that is acceptable.

## Device security preview

The development build gives each pairing its own daily access key and limits plain HTTP to the PC. **The current public build still uses a shared token and allows plain HTTP on the LAN by default.** See [Safety](#safety) for the current settings.

[Download the dark-mode guide](https://raw.githubusercontent.com/Craterbrain/agent-view-and-send/main/docs/avs-security-guide.html) and open it in a browser, or run `avs show docs/avs-security-guide.html` from a clone.

![Development preview showing how AVS checks a phone’s daily access key over pinned LAN TLS or a Cloudflare tunnel, and how to revoke a pairing](docs/avs-security-guide.png)

## Tests
Build the release binary first, then run `cargo test --locked --manifest-path native/Cargo.toml`. Install Hugo for Markdown tests and a JDK for Android sudo interoperability tests. Run `code-app/tools/fetch-libghostty.sh` for terminal screen restoration coverage. See [the Rust guide](native/README.md) for details.

## License
MIT, see [LICENSE](LICENSE).
