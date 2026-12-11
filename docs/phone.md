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

# 3. Serve. Bind loopback and terminate TLS in front of it.
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
```

`init` also creates an `admin` user with a `user` token, and prints it — that is
your first way in if you would rather not create a second user. Running `init`
twice is safe: it reports the existing admin id and mints nothing new.

TLS is not optional for a public deployment, and the server does not terminate
it. Put Caddy or Nginx in front:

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

Two CLI rough edges worth knowing before you script against it: `user list` is a
stub that prints a pointer to `/api/me` rather than listing users, and
`token revoke` is a soft flag (`revoked_at`), not a delete — history stays in the
database. There is no `user delete`; revoke that user's tokens instead.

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
hello, which is persisted in `<agent-dir>/phone-device.json`.

`/phone-start` refuses to run when a connection already exists. Use
`/phone-stop` first — it tears the connection down and shuts down the session
pool.

## The four `/phone-*` commands

All four are native Rust commands: they work in the TUI and in print mode, and
they do not go through the JS extension runtime.

| Command | Arguments | What it does |
|---|---|---|
| `/phone-start` | `<ws(s)://server> [device-token] [--device-name NAME] [--device-id ID] [--no-reconnect]` | Connect to the relay. Also accepts `--server=`, `--url=`, `--token=`, `--device-name=`, `--device-id=` |
| `/phone-stop` | none | Disconnect, stop the pool, mark the device offline |
| `/phone-status` | none | One line of connection state |
| `/phone-token` | none | Show the device token and device id currently in use |

`/phone-start` resolves its arguments in this order: positional or flagged
argument, then the environment (`PI_PHONE_SERVER_URL`, `PI_PHONE_DEVICE_TOKEN` /
`PI_PHONE_TOKEN`, `PI_PHONE_DEVICE_NAME`, `PI_PHONE_DEVICE_ID`, documented in
[`environment-variables.md`](environment-variables.md)), then persisted state in
`phone-device.json`. A missing URL or token is an error with an explanation, never
a silent no-op.

One parsing detail that has bitten people: the positional token slot is only
consumed while the resolved token is still empty, so when `PI_PHONE_DEVICE_TOKEN`
is set, a token passed positionally is **dropped silently**. If you keep a token
in the environment, pass `--token <token>` instead of relying on the position.

`--no-reconnect` turns off the client's own reconnect loop, which is useful when
a supervisor above it is already restarting things.

## What the PWA can do

The PWA is served by the relay at `/` — open the server URL in a phone browser,
enter the URL and your user token, and connect. On desktop it is a persistent
sidebar; on a phone the sidebar becomes a drawer. Settings, devices, sessions,
models, thinking and stats are centre-column pages, not modal sheets, so the
transcript stays one back-button away.

| Page | What it does |
|---|---|
| Session | Transcript, prompt box, abort, steer, quota row, image attachments |
| Settings | Account, connected devices, appearance, thinking visibility |
| Devices | Pair, inspect and revoke devices; issue a device token |
| Sessions | Saved sessions for the project, search, select, delete metadata |
| Models | Choose the session's model |
| Thinking | Reasoning depth for the session |
| Commands | Installed commands, skills and prompt templates |
| Session tree | Conversation branches, forks, branch navigation |

What it sends to the agent is the same JSON Lines RPC surface a local client
uses, plus a small set of phone-only commands:

| Command | Effect |
|---|---|
| `prompt` | Send a user message, optionally with images and `streaming_behavior` (`steer` / `followUp`) |
| `abort` | Stop the running turn |
| `set_model` / `set_thinking_level` | Change provider/model or reasoning level |
| `compact` | Compact the session, with optional custom instructions |
| `reload` | Reload extensions, skills, prompts and themes |
| `get_session_stats` | Token, cost and turn stats |
| `get_available_models` / `get_commands` | Populate the model and command pages |
| `fork` | Fork at an entry |
| `phone_get_tree` | Read the branch tree |
| `phone_list_sessions` | List sessions, optionally including subagents |
| `new_session` / `switch_session` | Start or switch sessions |
| `set_session_name` | Rename the current session |
| `refresh` | Ask the agent for a fresh snapshot |
| `load_earlier_messages` | Page older history (up to 200 per page) |
| `session-spawn` | Spawn a parallel session process |
| `session-select` | Bind this client to a catalog session |
| `session-parent-new` | Create a new mirrored parent session |
| `extension_ui_response` | Answer a pending extension dialog |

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
| `--listen` | `127.0.0.1:8787` | HTTP/WS bind address |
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

## Development and benchmarks

```bash
bash scripts/phone_server_check.sh

# A mock agent — exercises the PWA without an AgentSession.
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:8787 --token <device-token>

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

Reference numbers and methodology are in
[`archive/phone-server-performance.md`](archive/phone-server-performance.md);
they are not restated here because they move with the host.

## See also

- [`remote.md`](remote.md) — the RPC surface, server/client commands, and the
  full security model including project trust and filesystem confinement.
- [`environment-variables.md`](environment-variables.md) — every `PI_PHONE_*`
  and `PIR_PHONE_SERVER_*` variable.
- [`builtins.md`](builtins.md) — the `phone` builtin and its cargo feature.
- [`cli.md`](cli.md) — `pir rpc`, `pir server`, `pir client`.