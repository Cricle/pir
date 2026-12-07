# Remote: RPC, server, security, and the phone relay

pir has three remote surfaces:

- `pir rpc` — JSON Lines over stdin/stdout, for a process that drives one agent.
- `pir server` / `pir client` — the same command surface over framed CBOR, for
  remote session access.
- `pir-phone-server` — a separate relay that connects phones to agent processes
  without executing anything itself.

## RPC

`pir rpc` speaks one JSON object per line in, one per line out. The wire
protocol lives in the standalone `pir-protocol` crate (`PROTOCOL_VERSION = 8`),
re-exported at `crate::protocol`. Field names and missing/null semantics match
upstream pi (camelCase).

### Request and response

```json
{ "id": "<optional correlation id>", "type": "<command>", ... }
```

```json
{ "type": "response", "command": "<command>", "id": "<id>", "success": true, "data": { ... } }
{ "type": "response", "command": "<command>", "id": "<id>", "success": false, "error": "..." }
```

`id` is echoed; a request without one produces a response with no `id` field. An
unknown `type` is answered with an error and does not end the loop. `data` is
omitted when the command returns nothing. `prompt` acknowledges **before** the
run starts, so the response line precedes the event stream.

### Commands

45 command arms, grouped:

| Group | Commands |
|---|---|
| Session lifecycle | `hello`, `list`, `create`, `attach`, `new_session`, `switch_session`, `fork`, `clone`, `get_fork_messages`, `set_session_name` |
| Running | `prompt`, `steer`, `follow_up`, `abort`, `compact`, `clear_queue` |
| Model and thinking | `set_model`, `cycle_model`, `get_available_models`, `set_thinking_level`, `cycle_thinking_level`, `get_available_thinking_levels`, `set_steering_mode`, `set_follow_up_mode`, `set_auto_compaction`, `set_auto_retry`, `abort_retry` |
| Shell and background | `bash`, `abort_bash`, `background_calls`, `abort_background`, `abort_all_background` |
| Inspection and export | `get_state`, `get_session_stats`, `get_messages`, `get_entries`, `get_tree`, `get_last_assistant_text`, `get_commands`, `export_html` |

`extension_ui_response` is not a command: it carries a dialog reply and is
correlated by `id` back to the pending `ctx.ui` promise. Unknown ids, or no
attached extension runtime, are dropped silently. The host emits
`extension_ui_request` frames with `method` values `select`, `confirm`, `input`,
`editor`, `notify`, and `set_editor_text`.

### Events

After `prompt`, the host streams event frames on stdout, interleaved with
responses and distinguished by `type`:

- `message_update` — an assistant stream delta:
  `{ type, turn, assistantMessageEvent, usage? }`. The cumulative `partial`
  mirror is stripped from the wire.
- The remaining `agent_event_to_json` / `to_session_event_json` shapes follow
  upstream's camelCase names, including `contentIndex` / `toolCall` on stream
  events.

`abort` cancels the run; the same command surface backs the TUI and the
server/client transports.

## Server and client

`pir server` requires `PIR_SERVER_AUTH_TOKEN`. `pir client` connects and prints
the remote session count. The token is compared in constant time, never logged,
and checked **before** the handshake completes.

It provides authentication, **not transport encryption**. Keep
`PIR_SERVER_ADDRESS` on loopback or a private network, or put it behind an
authenticated TLS proxy or VPN.

### `--allow-unauthenticated` is local-development only

Without a token, **any local process** can create sessions, use the server's
model credentials, and read/write files under its working directory. Loopback
binding does **not** isolate other local users. Never use the flag on a shared
host: it requires `PIR_SERVER_AUTH_TOKEN` to be unset, so setting the token is
the way to close it again.

### Limits

| Variable | Purpose |
|---|---|
| `PIR_SERVER_ALLOWED_ROOTS` | Workspace roots the server may touch |
| `PIR_SERVER_MAX_CONNECTIONS` | Concurrent connections |
| `PIR_SERVER_MAX_CONNECTION_BODY_BYTES` / `PIR_SERVER_MAX_REQUEST_BODY_BYTES` | Body caps |
| `PIR_SERVER_MAX_SESSIONS` | Live session cap (default 256) |
| `PIR_SERVER_MAX_SUBSCRIPTIONS` | `pir.session` subscriptions per connection (default 64) |
| `PIR_SERVER_IDLE_TIMEOUT_SECS` | Per-read idle timeout after handshake (default 300) |

Out-of-range or malformed values keep the default rather than failing open.

### Remote execution gates

| Variable | Default | Effect |
|---|---|---|
| `PIR_ALLOW_REMOTE_AGENT` | **on** | Whether a remote client may send a prompt at all. Set to `false` to refuse prompt execution |
| `PIR_ALLOW_REMOTE_BASH` | off | When off, the bash tool is excluded from every session's registry, so a remote prompt can never run a shell command |
| `PIR_ALLOW_PARALLEL_SIDE_EFFECTS` | off | Gates parallel side-effecting tool calls |

Each accepts exactly `true` or `1`; anything else (including `yes`, `on`, `2`)
leaves the value off — except that `PIR_ALLOW_REMOTE_AGENT`'s unset default is
on, so a typo there disables execution rather than enabling it. Authentication
is a separate axis: an authenticated client that cannot execute the agent can
still read and write session state.

## Security model

### Project trust

Project-scoped resources — `.pi/extensions`, `.pi/skills`, project settings —
are **trust-gated**. A project is trusted when any of these holds:

1. `--approve` / `-a` on the command line,
2. `PIR_TRUST_PROJECT=1` in the environment,
3. a recorded decision in `<agentDir>/trust.json`.

`--no-approve` (`-na`) forces the untrusted path for a run.
`defaultProjectTrust` in settings sets the default for projects with no recorded
decision. Untrusted projects skip project-scope discovery; user-scope resources
are never gated. `AGENTS.md` / `CLAUDE.md` loading is separate: it is controlled
by `--no-context-files`, not by trust.

### Filesystem confinement

- `read`, `write`, and `edit` re-establish confinement against open handles so a
  rename between check and use cannot escape the workspace.
- Spill files are created `create_new` (never following a symlink or overwriting
  a pre-planted file in the shared temp directory) with mode `0600` on Unix, and
  are swept. On Windows the mode flag does not apply, so a spill file is only as
  private as the temp directory it lands in.
- The outside-workspace exemption for an advertised spill path (`Full output:
  <path>`) is bound to the file's OS identity at creation, not to its name.
- Remote `write` / `edit` are atomic.
- An out-of-loop bash command arms `ShellTreeKill` so a killed command cannot
  leave orphaned children.
- `tools.commandTimeoutMs` (default 120 s) kills the process tree on timeout.
  Set `0` to restore upstream's no-default-timeout behavior.

### Credentials

Stored at `~/.pi/agent/auth.json`. On Unix the file is created `0o600` and its
directory `0o700`; **Windows applies no equivalent ACL**, so there the file
inherits the ordinary per-user profile permissions. Precedence: stored OAuth >
stored API key > environment. Tokens are never written to session transcripts
and never logged; `pir auth print-api-key` is the only command that prints one.

### Subagents and the process executor

`router=process` runs each task as a child `pir` process. The parent's
provider-scoped credential is passed through `PIR_SUBAGENT_API_KEY` — an
environment variable, never an argv secret. `PIR_SUBAGENT_DEPTH` carries the
nesting depth so the global cap stays effective across the process boundary.

### Extension limits

JS extension resource limits come from the **global** `extensionLimits` plus
`PI_EXT_*`; project settings cannot loosen them. Extension code never runs
during plain `--help` — only `--help-extensions` loads it.

### Telemetry

`enableAnalytics` is **opt-in** (default `false`). `enableInstallTelemetry` is
**on by default** and sends an anonymous version and update ping after a
changelog-detected update; set it to `false` to disable. Neither sends prompt,
transcript, or file content.

## Phone relay

`pir-phone-server` is the central information proxy for pi-phone. It does not
execute the agent, run tools, or read user files. Agent sessions stay in the
user's own `pir` process; the server authenticates users/devices, stores session
metadata, relays commands/events, and fans out one session to many phones.

```text
user machine A ── pir + pi-phone plugin ── WSS /agent ─┐
user machine B ── pir + pi-phone plugin ── WSS /agent ─┤   pir-phone-server
                                                       ├── users/devices/sessions
phone PWA ─────────────── WSS /ws ─────────────────────┘   static PWA
```

The relay stores only account/device/session **metadata** (and a small latest
status line for reconnect). Transcripts, snapshots, tool output and images are
forwarded and then dropped; the server never persists session content.

### Quick start

```bash
pir-phone-server init --data-dir /var/lib/pir-phone
pir-phone-server user create alice --data-dir /var/lib/pir-phone
pir-phone-server token create --user alice --kind user --name phone \
  --data-dir /var/lib/pir-phone
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 0.0.0.0:8787 --public-url https://phone.example.com
```

Open the server URL in a phone browser, enter the server URL and the user token,
and connect. For a device, create a device token:

```bash
pir-phone-server token create --user alice --kind device --name MacBook \
  --data-dir /var/lib/pir-phone
```

On the user's machine:

```text
/phone-start wss://phone.example.com <device-token> --device-name MacBook
```

The builtin also registers `/phone-stop`, `/phone-status`, and `/phone-token`;
all four are native Rust commands, so they run in the TUI and print mode, not
through the JS runtime. If the token is bound to a device created via the
API/PWA, pass `--device-id <device-id>` as well. An unbound device token lets the
agent register its own stable device id on first hello. The agent opens an
outbound WebSocket to `/agent`; the server never dials the user's machine.

### Data model

- `users` — accounts; a user owns devices, tokens, and session metadata.
- `tokens` — `user` tokens for the PWA, `device` tokens for `pir` agents. Only
  `SHA-256(token || pepper)` is stored.
- `devices` — one per `pir` installation; a stable id lives in
  `<agent-dir>/phone-device.json`.
- `sessions` — metadata only: catalog id `deviceId:localSessionId`, label, kind,
  cwd, model, thinking level, streaming/compacting flags, message count, online
  state. Transcripts stay in the local session JSONL.

A user can have many devices; a device can register many sessions. The plugin
registers the live parent session and, when the phone session pool is enabled,
each `active-session-N` child as a parallel catalog row (capped at 16 live
children per device).

### HTTP API

| Method | Path | Auth | Purpose |
|---|---|---|---|
| GET | `/` `/assets/*` | none | PWA static files |
| GET | `/api/health` | none | version/protocol liveness |
| GET | `/api/metrics` | metrics token | process and relay counters; 404 unless configured |
| GET | `/api/version` | none | protocol version |
| GET | `/api/me` | user | current user |
| GET | `/api/devices` | user | paginated devices |
| POST | `/api/devices` | user | create a device + token (shown once) |
| DELETE | `/api/devices/:id` | user | revoke a device and close its agent socket |
| GET | `/api/sessions` | user | paginated session catalog |
| GET | `/api/sessions/:id` | user | session metadata |
| GET | `/api/sessions/:id/messages` | user | earlier messages via the agent's `get_messages` RPC |
| GET | `/api/models?sessionId=` | user | the session's models via RPC |
| GET | `/api/quota?sessionId=` | user | quota via `get_quota`; `{ "visible": false }` when offline |
| DELETE | `/api/sessions/:id` | user | soft-delete catalog metadata |
| POST | `/api/auth/ws-ticket` | user | 30-second one-use WebSocket ticket |

Authenticated requests use `Authorization: Bearer <user-token>`.

### WebSocket protocols

**Phone PWA — `/ws`**: authenticate with
`Sec-WebSocket-Protocol: pi-phone.v1, bearer.<base64url(user-token)>`, or a
one-use ticket from `POST /api/auth/ws-ticket` via `?ticket=...`. Boot frames
are `server/status` and `sessions/catalog`; `snapshot` follows a
`session-select` resync, not connect. Client messages include `sessions/list`,
`session-select`, `refresh`, `load-earlier-messages`, `rpc`, `local-command`,
`ping`. Multiple phones may subscribe to the same session.

**Agent — `/agent`**: authenticate with `Authorization: Bearer
<device-token>` and send a `hello` frame with `deviceId`, `deviceName`,
`platform`, and a `sessions` array. Server → agent frames are `command`,
`resync`, and `ping`; agent → server frames wrap the phone envelope in a
`frame` message. The server rewrites client request ids to a unique
`forwardId`, forwards the command, and restores the original id when routing
the response back.

### Configuration

| Variable / flag | Default | Purpose |
|---|---|---|
| `--data-dir` | `./pir-phone-data` | database, secret, and sidecars |
| `--listen` | `127.0.0.1:8787` | HTTP/WS bind address |
| `--public-url` | none | canonical URL shown in the PWA/health |
| `--allowed-origin` | same-origin | extra browser origins (repeatable) |
| `PIR_PHONE_SERVER_PEPPER` | `<data-dir>/secret` | token-hash pepper (rotate by reissuing tokens) |
| `PIR_PHONE_SERVER_METRICS_TOKEN` | none | bearer token for `/api/metrics` |
| `PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS` | `100000` | resident session runtimes; only offline, unsubscribed sessions are evicted |
| `PIR_PHONE_SERVER_URL` | none | plugin default server URL |
| `PIR_PHONE_DEVICE_TOKEN` / `PIR_PHONE_DEVICE_NAME` / `PIR_PHONE_DEVICE_ID` | none / hostname / generated | plugin defaults |
| `PI_PHONE_CUSTOM_EVENTS` | none | comma-separated `phone.custom.*` events; max 64 KiB each |

Use TLS for any public deployment: put it behind Caddy/Nginx/Tailscale or
terminate TLS in the process in a future revision. A Caddy reverse proxy is
enough:

```caddy
phone.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

The data directory contains `phone.redb` and `secret`. Keep the secret stable —
changing it invalidates every issued token.

### Limitations

- The server stores no session content: only metadata plus the latest small
  status line. Reconnecting clients ask the agent for a fresh snapshot.
- One node is targeted first; no cross-node routing is implemented.
- Team sharing, billing, and a web admin console are out of scope; users/tokens
  are managed with the CLI.
- `/api/quota` proxies the local agent's `get_quota` RPC; it returns
  `visible: false` when the agent is offline or the provider has no quota
  surface.
- A `pir` process registers its live parent session plus up to 16 session-pool
  children; arbitrary subagent processes are not catalog rows.

### Development

```bash
bash scripts/phone_server_check.sh
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:8787 --token <device-token>
cargo run --example phone_relay_demo --features phone
```

`phone_relay_demo` prints the server URL and a user token; open the URL, log in,
and send a prompt through the PWA. Benchmarks:
`scripts/phone_server_bench.sh` and `scripts/phone_server_load.sh`; methodology
and reference numbers are in
[`archive/phone-server-performance.md`](archive/phone-server-performance.md).

## See also

- [`cli.md`](cli.md) — `pir rpc`, `pir server`, `pir client`.
- [`environment-variables.md`](environment-variables.md) — every `PIR_SERVER_*`
  and `PIR_PHONE_*` variable.
- [`extensions.md`](extensions.md) — extension UI requests over RPC.
