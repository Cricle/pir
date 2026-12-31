# Phone: the relay, the plugin, and the PWA

pir can be driven from a phone. The setup has three parts and exactly one of
them is a server:

```text
user machine A ── pir + phone plugin ── WSS /agent ─┐
user machine B ── pir + phone plugin ── WSS /agent ─┤   pir-phone-server
                                                     ├── users / devices / sessions
phone PWA ─────────────── WSS /ws ───────────────────┘   static PWA
```

The relay (`pir-phone-server`) is an **information proxy only**. It never
executes an agent, runs a tool, or reads a user file. Sessions stay in the
`pir` process on your machine; the relay authenticates users and devices, keeps
session *metadata*, and forwards frames between phones and agents.

- [Why a relay instead of a port forward](#why-a-relay-instead-of-a-port-forward)
- [Deploy the relay](#deploy-the-relay)
- [Pair a device](#pair-a-device)
- [The four `/phone-*` commands](#the-four-phone--commands)
- [What the PWA can do](#what-the-pwa-can-do)
- [Session pool: several live sessions per device](#session-pool-several-live-sessions-per-device)
- [Configuration](#configuration)
- [Security model](#security-model)
- [Limits](#limits)
- [Compatibility with pi](#compatibility-with-pi)
- [Development and benchmarks](#development-and-benchmarks)

## Why a relay instead of a port forward

The agent dials **out** to the relay; the relay never dials your machine. That
is what makes the arrangement work behind NAT, CGNAT and a laptop that sleeps:
whoever wants to reach your session only needs to reach one public host, and
your machine needs no inbound port, no port forward, and no VPN.

The cost of that choice is what the relay is allowed to store: metadata and one
small status line per session, never a transcript, snapshot, tool output or
image. Those are forwarded and dropped. A phone that reconnects asks the agent
for a fresh snapshot, which is why `snapshot` follows `session-select` rather
than connect.

## Deploy the relay

`pir-phone-server` ships in the same release archives as `pir`
([`getting-started.md`](getting-started.md#install)).

```bash
# 1. Create the data directory: database, secret, and a bootstrap admin token.
pir-phone-server init --data-dir /var/lib/pir-phone

# 2. Create a user, and a user token for the PWA. Printed once.
pir-phone-server user create alice --data-dir /var/lib/pir-phone
pir-phone-server token create --user alice --kind user --name phone \
  --data-dir /var/lib/pir-phone

# 3. Serve. The default bind is 0.0.0.0:9989, so phones on the same LAN can
#    reach it directly; --listen overrides it.
pir-phone-server serve --data-dir /var/lib/pir-phone --listen 0.0.0.0:9989
```

On startup the server logs the bound address and, for a wildcard bind, the
loopback and LAN URLs to dial — never `0.0.0.0` itself.

`init` also creates an `admin` user with a `user` token, and prints it — that is
your first way in if you would rather not create a second user. Running `init`
twice is safe: it reports the existing admin id and mints nothing new.

Public deployments should bind loopback instead and terminate TLS in front.
TLS is not optional for a public deployment, and the server does not terminate
it. Put Caddy or Nginx in front:

```bash
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
```

```caddy
phone.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

A systemd unit:

```ini
[Unit]
Description=pir-phone-server
After=network.target

[Service]
User=pir-phone
ExecStart=/usr/local/bin/pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
Environment=RUST_LOG=info
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

The data directory holds `phone.redb` and `secret`. **Keep `secret` stable** — it
is the token-hash pepper, and changing it invalidates every issued token at
once. Back up by stopping the service or taking a filesystem snapshot; `redb`
does not tolerate a copied open file.

`--data-dir` is a global flag: it works before or after any subcommand.
`--allowed-origin` (repeatable) adds browser origins beyond the server's own,
for the CORS and WebSocket `Origin` checks — only needed when the PWA is served
from a different origin than the relay.

Two CLI behaviours worth knowing before you script against it: `user list`
prints every account (`id  username  displayName  createdAt  disabled`) in
creation order, and `token revoke` is a soft flag (`revoked_at`), not a delete —
history stays in the database. There is no `user delete`; revoke that user's
tokens instead.

## Pair a device

A **device** is one `pir` installation. A **user token** is what the PWA logs in
with; a **device token** is what the agent authenticates with. They are not
interchangeable.

```bash
pir-phone-server token create --user alice --kind device --name MacBook \
  --data-dir /var/lib/pir-phone
```

That prints a token id, a device id, and the token itself — once. Copy it
somewhere before the terminal scrolls.

Then, in a `pir` session on that machine:

```text
/phone-start wss://phone.example.com <device-token> --device-name MacBook
```

The agent opens an outbound WebSocket to `/agent`. If the token was bound to a
device created through the PWA or the API, pass `--device-id <device-id>` as
well; an unbound device token lets the agent register its own stable id on first
hello, which is persisted in `<agent-dir>/phone-device.json`. The PWA's
**Devices** page prints the full `/phone-start <server> <token> --device-id <id>`
command for a new token; omitting `--device-id` makes the relay reject the
hello as `device-mismatch`, so the device never appears online.

`/phone-start` refuses to run when a connection already exists. Use
`/phone-stop` first — it tears the connection down and shuts down the session
pool.

## The four `/phone-*` commands

All four are native Rust commands: they work in the TUI and in print mode, and
they do not go through the JS extension runtime.

| Command | Arguments | What it does |
|---|---|---|
| `/phone-start` | `<ws(s)://server> [device-token] [--device-name NAME] [--device-id ID] [--workspace DIR]… [--no-reconnect]` | Connect to the relay. Also accepts `--server=`, `--url=`, `--token=`, `--device-name=`, `--device-id=`, `--workspace=`/`--cwd=` |
| `/phone-stop` | none | Disconnect, stop the pool, mark the device offline |
| `/phone-status` | none | One line of connection state |
| `/phone-token` | none | Show the device token and device id currently in use |

`/phone-start` resolves its arguments in this order: an argument, then the
environment (`PI_PHONE_SERVER_URL`, `PI_PHONE_DEVICE_TOKEN` /
`PI_PHONE_TOKEN`, `PI_PHONE_DEVICE_NAME`, `PI_PHONE_DEVICE_ID`, documented in
[`environment-variables.md`](environment-variables.md)), then persisted state in
`phone-device.json`. Both argument forms count: `--token <value>` / `--token=<value>`
and a bare positional token. A positional token **overrides** a token inherited
from the environment; the last of the two forms given wins. A missing URL or
token is an error with an explanation, never a silent no-op.

`--no-reconnect` turns off the client's own reconnect loop, which is useful when
a supervisor above it is already restarting things.

`--workspace <dir>` advertises extra project folders to the phone (repeatable;
relative paths resolve against the process working directory, which is always
advertised first as the default). The PWA shows these folders in its **New
session** page; a new session spawned there starts a parallel `pir --mode rpc`
child with that folder as its `cwd`. The phone can also browse folders through
the agent's `phone_browse_dirs` command (`{ "dirs": [...], "path": "...", "parent": "..." }`).

## What the PWA can do

The PWA is served by the relay at `/` — open the server URL in a phone browser,
enter the URL and your user token, and connect. On desktop it is a persistent
sidebar; on a phone the sidebar becomes a drawer. Settings, devices, sessions,
stats and the session tree are centre-column pages, not modal sheets; the
model/thinking picker and the session switcher are popovers anchored to the
composer and the topbar, so the transcript stays one tap away. Code fences are
syntax highlighted with a copy button, tool output keeps its ANSI colors, and
messages carry a copy action.

| Page | What it does |
|---|---|
| Session | Transcript, prompt box, abort, steer, quota row, image attachments (paste/drag/gallery/camera), full-transcript search, complete Markdown/JSON export from Actions |
| Tasks | Live sessions across your devices, most urgent first (needs input → working → compacting → idle) |
| Approvals | Pending dialog requests across sessions plus Plan/worker cards; tasks, verification, created time and optional deny feedback are shown |
| New session | Pick a workspace folder (with folder browser), a model and a mode, then start a parallel session in that folder |
| Settings | Account, connected devices, appearance, thinking visibility, CLI-only command visibility, system notifications and Web Push |
| Devices | Pair, inspect and revoke devices; issue a device token and a ready-to-copy `/phone-start … --device-id …` command |
| Sessions | Live sessions plus saved sessions for the project, search, select, truly delete a saved session file (trash-first, two-step confirm), delete relay metadata for a live session (the topbar title also opens a quick switcher) |
| Review | Aggregate every `edit`/`write` tool call in the transcript into per-file diffs with added/removed counts and jump-to-message |
| Background | Live background tool calls, their status, and abort actions; updates as `background_tool_end` arrives |
| Models | Choose the session's model and thinking level: the model chip below the composer opens a searchable popover grouped by provider (the full-page picker is gone) |
| Mode | Choose the session's mode (`/mode`) |
| Thinking | Reasoning depth for the session (chips at the bottom of the same model popover) |
| Commands | Installed commands, skills and prompt templates; desktop-only `/phone-*` bridge commands and the local CLI aliases are hidden unless Settings → CLI-only commands is on. Non-JSON slash output (`/plan status`, `/foreman status`, `/check`, `/help`) opens a Command result page. |
| Session tree | Conversation branches, forks, branch navigation |

What it sends to the agent is the same JSON Lines RPC surface a local client
uses, plus a small set of phone-only commands:

The sidebar's **Activity** block links Tasks and Approvals with live counts.
Catalog rows carry a compact `pendingUiRequest` summary (`id`, `method`,
`title`, `message`, `options`) while an agent has a blocking dialog waiting, so
the inbox can show and answer requests that arrived before the phone
reconnected. **System notifications** are opt-in in Settings and fire when a
session starts waiting for input or a background task stops working.

| Command | Effect |
|---|---|
| `prompt` | Send a user message, optionally with images and `streaming_behavior` (`steer` / `followUp`) |
| `abort` | Stop the running turn |
| `set_model` / `set_thinking_level` | Change provider/model or reasoning level |
| `compact` | Compact the session, with optional custom instructions |
| `reload` | Reload extensions, skills, prompts and themes |
| `get_session_stats` | Token, cost and turn stats |
| `get_available_models` / `get_commands` | Populate the model and command pages (models load once a session is selected; offline pages explain instead of spinning) |
| `slash-command` | Run a plugin slash command; the PWA uses `/mode --json` to list modes and `/mode <label>` to switch |
| `fork` | Fork at an entry |
| `phone_get_tree` | Read the branch tree |
| `phone_list_sessions` | List sessions, optionally including subagents |
| `phone_delete_saved_session` | Delete one saved session file (`path`), trash-first; refuses the current session, paths outside the sessions directory, and live pool-child files |
| `new_session` / `switch_session` | Start or switch sessions |
| `set_session_name` | Rename the current session |
| `refresh` | Ask the agent for a fresh snapshot |
| `load_earlier_messages` | Page older history (up to 200 per page) |
| `session-spawn` | Spawn a parallel session process (optional `workspace`/`cwd` working directory) |
| `session-select` | Bind this client to a catalog session |
| `session-parent-new` | Create a new mirrored parent session |
| `phone_browse_dirs` | List sub-directories for the workspace folder picker |
| `phone_read_file` / `phone_list_dir` | Read a file (bounded, lines/bytes) or list a directory in the session workspace; paths outside it are refused |
| `bash` / `abort_bash` | Run a user shell command (the `!` path: hooks, transcript record, streamed output) or stop it |
| `background_calls` / `abort_background` / `abort_all_background` | List or abort in-flight background tool calls |
| `cycle_model` / `cycle_thinking_level` | Step to the next model / thinking level |
| `set_steering_mode` / `set_follow_up_mode` | Queue mode (`all` / `one-at-a-time`) |
| `set_auto_compaction` / `set_auto_retry` / `abort_retry` | Toggle auto-compaction / auto-retry, cancel a retry wait |
| `extension_ui_response` | Answer a pending extension dialog (JS or native, by its id) |

Extension UI requests arriving from the agent are rendered as real dialogs for
`notify`, `select`, `confirm`, `input`, `editor`, `setStatus`, `setTitle`,
`setWidget`, `setWorkingMessage`, `setWorkingVisible`, `setWorkingIndicator`,
`setHiddenThinkingLabel`, `setEditorText`, `setTheme`, `setFooter` and
`setHeader`. Methods with no visual equivalent in a compact shell are
acknowledged and ignored — the agent is never left waiting on a dialog the
phone could not draw.

Custom plugin events are opt-in: a plugin must be listed in
`PI_PHONE_CUSTOM_EVENTS`, only names beginning with `phone.custom.` are
forwarded, each frame is capped at 64 KiB, and the PWA re-emits accepted frames
as a DOM `pi-phone-custom` event while keeping the last 100 in
`state.customEvents`.

## Weak networks, replay, and offline prompts

The relay adds a top-level `seq` and `epoch` to every relayed agent session
frame (status, snapshot, agent events). The cached status is the one
unsequenced exception: it is epoch-scoped (`cached_status_epoch`) and is not
part of the replay cursor. The PWA stores the latest cursor per session
in `localStorage` and sends it with `session-select` (`afterSeq` + `epoch`)
after a reconnect. When the agent generation still matches and the gap is
inside the per-session ring (256 frames / 2 MiB), the relay replays the missed
frames before the normal resync snapshot; otherwise it answers
`server/error` code `resume-gap` and the PWA clears the cursor and refreshes.
The same code is used when the attach batch does not fit the client's
outbound queue; that queue-budget gap keeps the subscription when the
`selected` and `resume-gap` control frames still fit (an even fuller queue
evicts the slow client).
Response frames stay origin-only and are not replayed. Duplicate or stale
`seq` values are dropped by the PWA, and an authoritative snapshot replaces
the transcript, so a replay cannot double-render a message. The relay's replay
ring is in memory only; a relay restart falls back to a fresh snapshot.
Frames are assigned `seq` under the registry write lock, serialized outside
it, and become replayable only after the commit re-check, so an in-flight
frame is invisible to a resuming client. Sequencing is single-flight per
session and agent epoch: a begun frame holds the slot until it commits, so a
dropped frame cannot leave a permanent hole in the sequence. The relay's
cached status is epoch-scoped as well: a new agent generation discards it, so
a fresh select never receives a status line from a previous epoch. A single
frame larger than the 2 MiB ring is delivered live but cannot be replayed; a
resume that needs it gets `resume-gap` and a fresh snapshot. `/api/metrics`
exposes `replayedFrames`, `replayGaps`, and `frameReorderDropped` (a committed
forward gap: the frame was not the direct successor of `published_seq`, so
that session's ring was cleared and clients resync; duplicate/old commits are
ignored and a frame refused at begin because another is in flight is not
counted), plus the push counters.

The reconnect auto-select uses the same persisted cursor as manual selection, so a socket reconnect also resumes from `afterSeq`/`epoch`. Prompts submitted while the socket is down become **Pending offline** chips
instead of being lost or auto-sent. They are stored per session in
`localStorage` (`pi-phone-offline:<sessionId>`), survive reloads, and never
replay automatically: after reconnecting the user presses **Send** on the chip
(or `×` to discard), so a flaky link cannot run the same prompt twice.
Attachments, steer messages and remote slash commands keep the normal draft
instead.

**Web Push** (Settings → Notifications) is optional and has no account system:
the PWA fetches the relay's VAPID public key with its user token, subscribes at
the browser push service, and POSTs the subscription to
`/api/push/subscribe`. The relay pushes "Reply ready", "Approval needed" and
"Background task finished" through RFC 8291 `aes128gcm`; subscription
endpoints/keys are stored per user in the relay database and never returned by
the API. A 404/410 from the push service prunes the subscription.
`GET /api/push/vapid` returns `{enabled, publicKey}`;
`GET /api/push/subscriptions` returns counts and last errors. If the browser
denies notification permission or has no `PushManager`, the PWA keeps local
notifications and shows the unsupported/denied state instead of pretending
push is active.

## Session pool: several live sessions per device

A `pir` process with the phone plugin registers its live parent session in the
catalog. With the session pool in use it also registers each
`active-session-N` child as a parallel row, capped at 16 live children per
device. Selecting a child updates the same catalog subscription and routes
commands to that child, so one phone can hold several independent conversations
against one machine.

The pool is created lazily on the first `/phone-start` and torn down by
`/phone-stop`. `PI_PHONE_SESSION_POOL_EXECUTABLE` points the children at a
different binary; each child is marked with `PI_PHONE_CHILD` so the idle-message
path can tell a pooled child from a parent.

Arbitrary subagent processes are **not** catalog rows — only the live parent and
pool children are.

## Configuration

Server flags:

| Flag | Default | Purpose |
|---|---|---|
| `--data-dir` | `./pir-phone-data` | Database, secret, sidecars |
| `--listen` | `0.0.0.0:9989` | HTTP/WS bind address |
| `--public-url` | none | Canonical URL shown in the PWA and `/api/health` |
| `--allowed-origin` | same-origin | Extra browser origins (repeatable) |

Environment:

| Variable | Default | Purpose |
|---|---|---|
| `PIR_PHONE_SERVER_PEPPER` | `<data-dir>/secret` | Token-hash pepper; must be ≥ 32 characters |
| `PIR_PHONE_SERVER_METRICS_TOKEN` | none | Separate bearer token for `/api/metrics`; unset disables it |
| `PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS` | `100000` | Resident session runtimes; online or subscribed sessions are never evicted |
| `PIR_PHONE_SERVER_MAX_OUTBOUND_QUEUE_BYTES` | `16777216` | Per-client outbound queue cap |
| `PIR_PHONE_SERVER_MAX_PENDING_COMMANDS` | `100000` | Cap on commands awaiting an agent reply |
| `PIR_PHONE_VAPID_PRIVATE_KEY` | `<data-dir>/vapid.json` | Web Push VAPID private key (base64url P-256 scalar); the relay generates it on first start |
| `PIR_PHONE_VAPID_SUBJECT` | `mailto:admin@localhost` | VAPID `sub` claim sent to the push service |
| `PI_PHONE_SERVER_URL` | none | `/phone-start` server URL default |
| `PI_PHONE_DEVICE_TOKEN` / `PI_PHONE_TOKEN` | none | `/phone-start` device token default (the former wins) |
| `PI_PHONE_DEVICE_NAME` | hostname | Device name default |
| `PI_PHONE_DEVICE_ID` | generated | Device id default |
| `PI_PHONE_CUSTOM_EVENTS` | none | Comma-separated `phone.custom.*` names to forward |
| `PI_PHONE_SESSION_POOL_EXECUTABLE` | running binary | Binary the session pool spawns |

Fixed internal limits, for capacity planning: 20,000 connections, 10 devices per
user, 500 sessions per user, 256 clients per session, 8 MiB WebSocket message,
90-second idle timeout.

## Security model

- **The relay is a relay.** No agent, tool, shell or filesystem execution. The
  blast radius of a compromised relay is metadata plus whatever it can observe
  in transit — which is why TLS is required.
- **Tokens are opaque and hashed.** Only `SHA-256(token ‖ pepper)` is stored;
  the token itself is printed once and cannot be recovered.
- **PWA WebSocket auth uses a subprotocol header**, not a query parameter, so a
  token does not end up in proxy logs. Alternatively request a 30-second,
  single-use ticket with `POST /api/auth/ws-ticket` and connect via `?ticket=…`.
- **Cross-origin browser requests are rejected** unless the origin is allowed.
- **Cross-user session ids return 404**, and there is no global session
  broadcast, so a session id alone is not a capability.
- **Quotas are per user and per client**: bounded queues, capped devices and
  sessions, and idle eviction of offline sessions.
- A revoked device closes its live agent socket immediately rather than on the
  next heartbeat.
- Set a CSP at the reverse proxy in production. The built-in shell already
  escapes markdown and raw HTML, but a CSP is the only thing that covers a
  mistake you have not made yet.

Server operators holding the data directory can see session *metadata*, not
transcripts. The `secret` file is the root of token trust: losing it is a
rotation event, not a backup loss.

## Limits

- The relay stores no session content. An offline session shows metadata only;
  reconnecting is what restores the transcript.
- One node is targeted. The protocol reserves room for a `nodeId`/shared-bus
  layer, but there is no cross-node routing.
- Team sharing, billing and a web admin console are out of scope. Users and
  tokens are managed with the CLI.
- `/api/quota` proxies the local agent's `get_quota` RPC and returns
  `{"visible": false}` when the agent is offline or the provider has no quota
  surface.
- A `pir` process registers its live parent session plus up to 16 pool children.
- The legacy local HTTP server, embedded assets and Tailscale Serve management
  were removed. The plugin is remote-only.
- The `/agent` relay protocol is implemented only by pir's native `phone`
  builtin. Upstream `pi` (Node) has no relay agent client, so a stock `pi`
  process cannot `/phone-start` to `pir-phone-server` — see
  [Compatibility with pi](#compatibility-with-pi).

## Compatibility with pi

The phone stack sits on three compatibility layers, and they do not all reach
upstream `pi` equally:

- **Data and RPC: compatible.** Session files are the same version-3 JSONL that
  `pi` writes, and the relay forwards the pi-style camelCase JSON-lines RPC
  (`prompt`, `compact`, `fork`, `extension_ui_response`, …). The PWA was
  originally ported from upstream `@malinamnam/pi-phone@0.0.13`'s `public/`
  tree and then extended for the central relay; `clients/pi-phone-pwa/PROTOCOL.md`
  records the provenance.
- **Agent protocol: pir-only.** The `/agent` handshake (hello / frame / command
  / resync) is implemented by `crates/pir-core/src/plugins/builtin/phone/remote.rs`.
  Upstream `pi` ships no relay agent client, and the upstream JS package
  `@malinamnam/pi-phone` is a different design — a local HTTP/WS server
  extension, not an `/agent` client.
- **Package policy: the JS package is disabled by default and shadowed.** pir
  lists `@malinamnam/pi-phone` in `DEFAULT_DISABLED_PACKAGE_NAMES`
  (`crates/pir-core/src/plugins/loader.rs`), and when the native `phone` builtin
  is on the load plan the JS entry is dropped (`NATIVE_PRECEDENCE`), so two
  phone servers can never run at once.

The practical consequence: **`pir-phone-server` is a pir-to-phone relay today.**
Bridging upstream `pi` into it would take a separate TypeScript extension that
adapts pi's RPC surface to the `/agent` frame protocol; that client does not
exist in this tree and is not planned here.

## Development and benchmarks

```bash
bash scripts/phone_server_check.sh

# A mock agent — exercises the PWA without an AgentSession.
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:9989 --token <device-token>

# Real AgentSession + phone plugin + relay + PWA, on a scripted local model.
cargo run --example phone_relay_demo --features phone
```

`phone_relay_demo` prints the server URL and a user token; open the URL, log in,
and send a prompt through the same PWA used in production.

Load and scenario harnesses use fixed counts and deterministic ids and print a
Markdown table plus one `BENCH_JSON` line per scenario:

```bash
bash scripts/phone_server_bench.sh --iterations 5
bash scripts/phone_server_load.sh \
  --sessions 10000 --clients 100 --events 500 --iterations 20
```

Run the scripts to produce reference numbers and methodology; they are not
restated here because they move with the host.

## See also

- [`remote.md`](remote.md) — the RPC surface, server/client commands, and the
  full security model including project trust and filesystem confinement.
- [`environment-variables.md`](environment-variables.md) — every `PI_PHONE_*`
  and `PIR_PHONE_SERVER_*` variable.
- [`builtins.md`](builtins.md) — the `phone` builtin and its cargo feature.
- [`cli.md`](cli.md) — `pir rpc`, `pir server`, `pir client`.