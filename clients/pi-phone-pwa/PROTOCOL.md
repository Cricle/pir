# pi-phone browser client protocol (native port wire spec)

> **Central relay:** this copy is the standalone PWA client. The central
> multi-user relay protocol (accounts, devices, `/agent`, multi-client catalog)
> is documented in [`../../docs/remote.md`](../../docs/remote.md) (Phone relay).
> The browser-facing envelopes below are still used by the relay, with the
> additional `sessions/catalog`, `sessions/selected`, `server/device-offline`,
> `server/session-gone`, `server/ping`/`server/pong`, and `server/error`
> frames. Broadcast transcript/status frames carry a top-level `seq` and
> `epoch`; `session-select` may resume with `afterSeq`/`epoch`, and an unusable
> cursor produces `server/error` code `resume-gap` (a fresh snapshot follows).
> The relay also exposes the Web Push endpoints described in 2.7.

This document describes the browser client in this directory. The client is
served by `pir-phone-server`; the old embedded-asset path is gone. File
references below refer to the upstream `pi-phone/public/` layout unless they
name a file in this directory.

## Provenance

- Source: `https://github.com/MaliNamNam/pi-phone`, npm package
  `@malinamnam/pi-phone`, version **0.0.13** (`pi-phone/package.json:2-3`).
- Initially copied from the upstream client, then extended for the central
  relay (server URL, PAT login, device/session shell, responsive sidebar).
- The manifest below records the original import (27 files, 308,354 bytes).
  Current files have since diverged from upstream; `PROTOCOL.md` is the only
  file in this directory that did not come from the source tree.
- License: the upstream package contains **no LICENSE/COPYING file and no
  `license` field in `package.json`**. The only license text shipped is
  `vendor/marked.LICENSE` (MIT, for the vendored `marked` parser:
  `vendor/marked.LICENSE:1-20`). The pi-phone client code itself carries no
  license grant; this port exists because the user owns/requested it, and
  redistribution licensing of that code is the user's responsibility.

### Asset manifest (original import)

| Path | Bytes | Referenced by |
|---|---:|---|
| `index.html` | 10204 | `/`, `sw.js:3` |
| `app.js` | 24 | `index.html:230`, `sw.js:5` |
| `styles.css` | 49122 | `index.html:23`, `sw.js:4` |
| `sw.js` | 2286 | `transport.js:277` |
| `manifest.webmanifest` | 393 | `index.html:20`, `sw.js:26` |
| `icon.svg` | 757 | `index.html:21-22`, `manifest.webmanifest:12`, `sw.js:27` |
| `vendor/marked.esm.js` | 42042 | `markdown.js:109`, `sw.js:6` |
| `vendor/marked.LICENSE` | 2942 | license text (not fetched at runtime) |
| `app/attachments.js` | 7344 | `index.html:62`, `sw.js:7` |
| `app/autocomplete-controller.js` | 2264 | `index.html:61`, `sw.js:8` |
| `app/autocomplete.js` | 4246 | `index.html:60`, `sw.js:9` |
| `app/bindings.js` | 9716 | `index.html:46`, `sw.js:10` |
| `app/command-catalog.js` | 2454 | `index.html:59`, `sw.js:11` |
| `app/commands.js` | 10909 | `index.html:58`, `sw.js:12` |
| `app/constants.js` | 1870 | `index.html:63`, `sw.js:13` |
| `app/formatters.js` | 4661 | `index.html:52`, `sw.js:14` |
| `app/handlers.js` | 22246 | `index.html:47`, `sw.js:15` |
| `app/main.js` | 263 | `index.html:45`, `sw.js:16` |
| `app/markdown.js` | 5794 | `index.html:53`, `sw.js:17` |
| `app/messages.js` | 48585 | `index.html:50`, `sw.js:18` |
| `app/sheet-actions.js` | 5018 | `index.html:56`, `sw.js:19` |
| `app/sheet-navigation.js` | 993 | `index.html:57`, `sw.js:20` |
| `app/sheets-view.js` | 16874 | `index.html:55`, `sw.js:21` |
| `app/state.js` | 5863 | `index.html:51`, `sw.js:22` |
| `app/tool-rendering.js` | 25162 | `index.html:54`, `sw.js:23` |
| `app/transport.js` | 8903 | `index.html:48`, `sw.js:24` |
| `app/ui.js` | 17419 | `index.html:49`, `sw.js:25` |

No client request points at a missing file. The service-worker precache list
(`sw.js:2-28`) names `/` plus 25 files; all resolve through `assets::lookup`.
`vendor/marked.LICENSE` is not fetched by the browser but lives under the
served tree, so it is embedded and served as `text/plain`.

## 1. Mount path and boot

- The base path comes from `document.baseURI` (`app/config.js`); the relay
  serves the PWA at `/`, and a reverse proxy that mounts it under a prefix
  must strip that prefix before forwarding (or route the prefixed paths to the
  same handler). There is no `window.PI_PHONE_BASE` server rewrite.
- Every client URL goes through `apiUrl()` (`app/transport.js:9-13`).
- Static subresources are relative (`styles.css`, `app/*.js`, etc.), so they
  inherit the document's mount path. Query strings are cache-busters
  (`?v=20260323-2` at `index.html:20,23`; `?v=20260323-20` at
  `index.html:230`), never part of the asset identity.
- Boot (`app/main.js:1-6`): initialize DOM bindings, then `boot()`:
  1. `GET /api/health` (`app/transport.js:233-239`, called at `:243`).
  2. If `health.hasToken && !state.token`, open the token modal instead of
     connecting (`app/transport.js:254`).
  3. Otherwise open the WebSocket (`:255`).
  4. Register the service worker at `<base>/sw.js` (`:276-278`).
- Service worker: network-first for navigations and the app shell, cache-first
  otherwise; it never intercepts `/api/*` or `/ws`
  (`sw.js:52-81`, skip rule at `:61`). The shell list is `sw.js:2-28`.

## 2. HTTP surface

### 2.1 Static files

| Request | Expected response |
|---|---|
| `GET /` | `index.html` (200, `text/html`) |
| `GET /index.html` | same |
| `GET /<any embedded path>` | that file, 200 with the MIME type from `assets.rs` |
| `GET /<missing>` | client tolerates a fallback `index.html` (server lane behavior) |

The client issues these exact static requests:

- `GET /` and `GET /sw.js` (`app/transport.js:277`; nav requests hit `/`).
- `GET /styles.css?v=...`, `/manifest.webmanifest?v=...`, `/icon.svg`
  (`index.html:20-23`).
- `GET /app.js?v=...` (`index.html:230`), which imports
  `./app/main.js` (`app.js:1`).
- `GET /app/{main,bindings,handlers,transport,ui,messages,state,formatters,markdown,tool-rendering,sheets-view,sheet-actions,sheet-navigation,commands,command-catalog,autocomplete,autocomplete-controller,attachments,constants}.js`
  via module preload (`index.html:45-63`) and transitive imports.
- `GET /vendor/marked.esm.js` lazily, on the first markdown render
  (`app/markdown.js:109-111`).
- `GET /icon.svg` also via manifest (`manifest.webmanifest:10-17`).

`assets::lookup` strips `?query`/`#fragment`, normalizes leading `/`, maps `/`
to `index.html`, and rejects any `..` segment or backslash/NUL. The server
must apply ETag/304 and caching headers itself; `assets::etag` returns a
quoted strong ETag (`"<16 hex FNV-1a>"`).

### 2.2 `GET /api/health`

Client: `app/transport.js:233-239` (`fetch(apiUrl("/api/health"), { cache: "no-store" })`).
No query, no body. Response JSON becomes both `state.health` and `state.status` (`:236-237`).
The relay-compatible fields currently used from this response are:

| Field | Use |
|---|---|
| `hasToken: boolean` | decides token modal vs. connect (`transport.js:254`) |
| `serverUrl: string|null` | displays the selected relay URL (`ui.js:373`) |
| `ok`, `version`, `protocolVersion` | liveness and version information |

The richer `isStreaming`, `cwd`, `controlOwner`, `theme`, and
`pendingMessages` fields come from authenticated WebSocket status frames, not
from the anonymous health response.

### 2.3 `GET /api/quota`

Client: `app/transport.js:54-91`. Only called when the snapshot model is
`provider === "openai-codex"` and `id` matches `/^gpt-/i` (`:63`); otherwise
the client clears the quota and makes no request (`:63-67`).

Request:

```
GET <base>/api/quota?provider=openai-codex&modelId=<id>[&force=1]
cache: "no-store"
```

`force=1` is added on explicit refresh (`transport.js:75`). Response JSON:

```jsonc
{
  "visible": true,                       // ui.js:285
  "primaryWindow":   { "label": "...", "text": "...", "leftPercent": 42.0 },
  "secondaryWindow": { "label": "...", "text": "...", "leftPercent": 80.0 }
}
```

Windows are optional (`ui.js:283-309`). A failed request leaves `visible`
false/clears quota (`transport.js:83-88`).

### 2.4 Images

The relay does not cache or serve transcript images. User-message image parts
arrive as inline `data` + `mimeType` and the client renders a data URL; the
`previewUrl`/`url` branches remain for upstream compatibility only:

```js
// app/messages.js:34-41
if (typeof part.previewUrl === "string" && part.previewUrl) return part.previewUrl;
if (typeof part.url === "string" && part.url) return part.url;
if (typeof part.data === "string" && ...) return `data:${mimeType};base64,${data}`;
```

There is no server-side `/api/image/<key>` route.

### 2.5 WebSocket upgrade

```
GET <base>/ws
Upgrade: websocket
Sec-WebSocket-Protocol: pi-phone.v1, bearer.<base64url(user-token)>
```

Constructed at `app/transport.js`:

```js
const protocols = state.token
  ? ["pi-phone.v1", `bearer.${encodeWsToken(state.token)}`]
  : ["pi-phone.v1"];
const socket = new WebSocket(url, protocols);
```

The server also accepts `Authorization: Bearer` as a fallback; a one-use
`/api/auth/ws-ticket` is available for clients that cannot set subprotocols.

### 2.6 Other API routes (server-side, from the baseline report)

- `GET /api/health` is method-agnostic in the reference server; the client
  only uses GET.
- `POST /api/quota` returns 405 (client only GETs).
- `POST /__pi_phone__/control/stop` always 403 (not called by the client).
- Non-GET/HEAD unknown routes: 405 JSON.
- Unknown static paths fall back to `index.html` with `no-store`.

### 2.7 Web Push

All push routes use the same `Authorization: Bearer <user token>` as the rest
of the authenticated API; there is no account or login system.

| Request | Body | Response |
|---|---|---|
| `GET /api/push/vapid` | — | `{ "enabled": true, "publicKey": "<base64url P-256 public key>" }`, or `enabled: false` when the relay has no push service |
| `POST /api/push/subscribe` | `{ endpoint, p256dh, auth }` (the browser `PushSubscription.toJSON()` keys; base64url) | `{ "ok": true }`; 400 `invalid-subscription`, 503 `push-disabled` |
| `DELETE /api/push/subscribe` | `{ endpoint }` | `{ "ok": true }` |
| `GET /api/push/subscriptions` | — | `{ "enabled": bool, "count": n, "subscriptions": [{ createdAt, lastError }] }` (never returns the endpoint or keys) |

The relay sends RFC 8291 `aes128gcm` payloads signed with VAPID (ES256) and
`TTL: 86400`. Triggers are relay-side and best-effort: `agent_end` ("Reply
ready", 30-second per-session dedupe), `extension_ui_request` ("Approval
needed"), a `foreman_approvals` status transition, and
`background_tool_end` ("Background task finished"). A push service answering
404/410 prunes the subscription. The service worker listens for `push` and
shows a notification; clicking it focuses the PWA and opens `?session=<id>`.

## 3. Authentication and token placement

- Token storage key: `pi-phone-token` (`app/constants.js:21`); read at startup
  (`app/state.js:48`), written/cleared by `storeToken`/`resetToken`
  (`app/ui.js:14-23`).
- The token is sent in the WebSocket **subprotocol**, not the query string:
  `Sec-WebSocket-Protocol: pi-phone.v1, bearer.<base64url(token)>`
  (`app/transport.js:192-194`). The relay does **not** accept `?token=`;
  it also accepts `Authorization: Bearer` and a one-use `?ticket=` from
  `/api/auth/ws-ticket`. HTTP API calls carry `Authorization: Bearer` for
  account routes and no token for the static/PWA shell.
- `health.hasToken === true` without a stored token opens the login modal
  (`app/transport.js:254`, modal at `index.html:191-200`).
- Actual auth failure happens **before the WebSocket upgrade**: the relay
  answers HTTP **401**, and the browser reports the failed connection as close
  code **1006** (`app/transport.js:218-226` still clears the token and shows
  the banner for any unexpected close). The relay does not send **1008**,
  **4009**, or **4010**; the PWA's handlers for 4001/4002 are vestigial.
- Reconnect policy: foreground 1.2 s, background 10 s
  (`app/transport.js:131-135,165-174`); no reconnect after a manual close
  (`bindings.js:237-241`).
- Reconnect policy: foreground 1.2 s, background 10 s
  (`app/transport.js:131-135,165-174`); no reconnect after a manual close
  (`bindings.js:237-241`).

## 4. WebSocket envelopes, client -> server

Every client frame is a JSON object with a `kind` discriminator. There is no
request/response correlation at the transport layer except `requestId` inside
specific payloads.

### 4.1 `refresh`

```jsonc
{ "kind": "refresh" }
```

Sent on socket open (`transport.js:118-122`), on visibility return (`:264-266`),
and by the Refresh button (`bindings.js:90`). The relay answers with a fresh
`snapshot` only when a session is selected; before selection (`refresh`,
`rpc get_commands`, `rpc get_available_models` are sent on open) it returns
`server/error code="no-session"`, which `handlers.js:721-727` ignores. On open
the client also immediately sends `rpc get_commands` and
`rpc get_available_models` (`transport.js:120-121`).

### 4.2 `load-earlier-messages`

```jsonc
{
  "kind": "load-earlier-messages",
  "before": 120,          // Math.max(0, totalMessageCount - loadedMessageCount)
  "count": 60,            // fixed page size
  "requestId": 1729000000000
}
```

`app/transport.js:94-113` (values at `:108-110`). `before` is an absolute
index into the full transcript. Response is a `snapshot` frame with
`event: "earlier-messages"` (see 5.2).

### 4.3 Session selection / lifecycle

```jsonc
{ "kind": "session-select", "sessionId": "<worker-id>" }   // commands.js
{ "kind": "session-select", "sessionId": "<worker-id>",
  "afterSeq": 42, "epoch": 3 }                             // resume (both required)
{ "kind": "session-parent-new" }                           // commands.js
{ "kind": "session-spawn", "workspace": "/repo/app" }      // commands.js: optional workspace/cwd
```

`session-select` binds this client to a pool worker. `afterSeq`/`epoch` are the
PWA's persisted cursor (`localStorage` key `pi-phone-cursor:<sessionId>`,
written from the top-level `seq`/`epoch` that every broadcast transcript
frame carries). When the epoch matches and the ring still covers the gap, the
relay replays the missed broadcast frames before the normal cached
status/resync. Otherwise it sends `server/error` with code `resume-gap` and the
PWA clears the cursor and waits for a fresh snapshot. Responses stay
origin-only and are never part of the replay ring. See §5.6.

`session-parent-new`
starts a fresh parent session and is fire-and-forget — `expects_response()` is
false for it, the host returns an empty reply, and the client observes the
result through the next snapshot rather than an rpc response;
`session-spawn` starts a parallel `pir --mode rpc` worker (server announces it
with `server/session-spawned`). The optional `workspace` (or `cwd`) field picks
the child's working directory; when omitted the agent's default cwd is used.
After a catalog upsert for a pending new session, the client selects that row
and applies the model chosen on the new-session page (`set_model`).

The new-session page also sends `rpc` `{ "type": "phone_browse_dirs", "path": "<abs path>" }`
to the agent; the response is `{ "path", "parent", "dirs": [{ "name", "path" }], "error"? }`.

### 4.4 `local-command`

```jsonc
{ "kind": "local-command", "command": <string | object> }
```

Wrapped at `app/transport.js:30-38`. Server-side local commands:

| `command` | Fields | Source |
|---|---|---|
| `"reload"` | string, not an object | `transport.js:40-52` |
| `{"type":"path-suggestions","mode":"mention","query":"...","requestId":N}` | | `autocomplete-controller.js:28-41` |
| `{"type":"slash-command","text":"/name ...","images":[...]?,"streamingBehavior":"steer"\|"followUp"?}` | | `commands.js:50-71` |

Slash-command notes:

- `images` entries are `{ "type": "image", "data": "<base64>", "mimeType": "image/png" }`
  (`attachments.js:220-232`).
- `streamingBehavior` is only added for non-extension commands that can queue:
  `"steer"` for the Steer button, otherwise `"followUp"` while streaming, and
  omitted when idle (`commands.js:56-68`).
- The client refuses images for extension-source commands (`commands.js:51-54`).
- The server answers through the rpc channel with
  `payload.command === "slash_command"` and optional
  `payload.data.source === "extension"` (`handlers.js:190-195`).

### 4.5 `rpc`

```jsonc
{ "kind": "rpc", "command": { "type": "<command>", ... } }
```

Wrapped at `app/transport.js:21-28`. Commands the client sends:

| `type` | Extra fields | Source |
|---|---|---|
| `get_commands` | — | `transport.js:120`, `sheet-navigation.js:12` |
| `get_available_models` | — | `transport.js:121`, `commands.js:201,206`, `sheet-navigation.js:11` |
| `get_state` | — | *not sent by this client; response handler exists* (`handlers.js:97-101`) |
| `get_messages` | — | Full transcript for Review, Search and Export; the chat window is a separate 60-message snapshot (`full-transcript.js`) |
| `get_session_stats` | — | `commands.js:165-168`, `sheet-navigation.js:10`, `sheet-actions.js:33` |
| `abort` | — | `bindings.js:91-92` |
| `new_session` | — | `commands.js:150-152`, `sheet-actions.js:31` |
| `compact` | — | `commands.js:153-156`, `sheet-actions.js:32` |
| `set_thinking_level` | `level`: `"off"\|"minimal"\|"low"\|"medium"\|"high"\|"xhigh"` | `commands.js:185-192`, `sheet-actions.js:58`, `constants.js:1` |
| `set_model` | `provider: string`, `modelId: string` | `commands.js:193-209`, `sheet-actions.js:62` |
| `prompt` | `message: string`, `images?: ImagePart[]`, `streamingBehavior?: "steer"\|"followUp"` | `commands.js:274-300` |
| `extension_ui_response` | `id: string`, plus exactly one of `value`, `confirmed`, `cancelled` | `handlers.js:39-42`, `ui.js:410,419,427,431,441` |
| `phone_cancel_pending_message` | `id: string`, `text: string` | `bindings.js:122-130` |
| `reload` | — | `transport.js:104-116`, `change` command |
| `bash` | `command: string`, `excludeFromContext?: boolean`, `id?: string` | shell page |
| `abort_bash` | — | shell page |
| `background_calls` | — | background tool calls (array, empty while none in flight) |
| `abort_background` | `callId: string` | abort one in-flight background tool call |
| `abort_all_background` | — | abort every in-flight background tool call |
| `phone_list_dir` | `path: string` | files page (entries + parent path) |
| `phone_read_file` | `path: string`, `offset?: number`, `limit?: number` | files page (bounded read under the session cwd) |
| `cycle_model` | — | next model (`{model, thinkingLevel, isScoped}` or null) |
| `cycle_thinking_level` | — | next thinking level (`{level}` or null) |
| `set_steering_mode` / `set_follow_up_mode` | `mode: "all"\|"one-at-a-time"` | steering/follow-up queue mode; the Actions page steps either with its row button |
| `set_auto_compaction` / `set_auto_retry` | `enabled: boolean` | automatic compaction / retry toggle |
| `abort_retry` | — | cancel an in-flight retry wait (Actions row, enabled between `auto_retry_start` and `auto_retry_end`) |
| `phone_list_sessions` | `includeSubagents: boolean` | `sheet-actions.js:47-54`, `sheet-navigation.js:20` |
| `phone_delete_saved_session` | `path: string` (a saved session file inside the agent's sessions directory) | Saved-session row's two-step Delete; response `{ deleted: true, method: "trash"\|"unlink" }`. The agent refuses the current session, paths outside the sessions directory, and files owned by a live pool child. |
| `phone_get_tree` | — | `sheet-navigation.js:22` |
| `switch_session` | `sessionPath: string` | `sheet-actions.js:74` |
| `phone_open_branch_path` | `entryId: string` | `sheet-actions.js:77` |
| `fork` | `entryId: string` | `sheet-actions.js:80` |

Prompt notes: `message` is the raw composer text (may be empty for an
image-only prompt); image `data` is bare base64 (no `data:` prefix)
`attachments.js:166-177,220-232`. When not queueing, the client optimistically
adds the user message locally (`commands.js:302-311`), so the server must not
echo an extra user copy for that frame (it will arrive via the next snapshot
after pi commits it).

`extension_ui_response` answers the request `id`; `select` sends `value`,
`confirm` sends `confirmed`, `input`/`editor` send `value`, Cancel sends
`cancelled: true` (`ui.js:406-445`).

### 4.6 Offline prompt queue

If the socket is not open when the user submits a text prompt (no attachments,
not a steer, not a remote slash command), the PWA stores it in
`localStorage` under `pi-phone-offline:<sessionId>` and renders a
**Pending offline** chip instead of dropping it. The queue is per session,
survives reloads, and is never sent automatically: after a reconnect the
chip's Send button becomes enabled and the user must press it (or `×` to
discard). This is deliberately not an at-least-once queue; reconnects cannot
re-run a prompt. Attachments, steer messages and remote slash commands keep
the ordinary draft instead, because they need a live socket or a different
RPC kind.

Sending a chip issues the same `rpc` `prompt` frame as the composer and then
removes the chip; while the agent is streaming the server queue echo is the
only visible copy, exactly like a normal follow-up.

## 5. WebSocket envelopes, server -> client

All frames are JSON with either `{channel, event?, data?, ...}` for
channels/events or `{channel:"rpc", payload:{...}}` for rpc payloads.
The catalog agent (`window`) is not used.

### 5.1 `sessions` / `catalog`

The central relay emits richer rows than the standalone server. Current shape
(all fields are always present on relay rows):

```jsonc
{
  "channel": "sessions",
  "event": "catalog",
  "data": {
    "activeSessionId": "<worker-id>",
    "sessions": [
      {
        "id": "<deviceId>:<localId>",     // catalog id
        "deviceId": "<device-id>",
        "localId": "<worker-id>",          // e.g. "parent-session"
        "sessionId": "<native id|null>",   // stable agent session id; null if unknown
        "label": "Display name",
        "kind": "parent",                  // or "parallel"
        "cwd": "/work",
        "model": { "provider": "...", "id": "...", "name": "..." },
        "thinkingLevel": "medium",
        "isStreaming": false,
        "isCompacting": false,
        "hasPendingUiRequest": false,
        "pendingUiRequest": null,          // optional summary while a dialog waits: {id, method, title, message, options, placeholder}
        "messageCount": 0,
        "lastError": null,
        "online": true,
        "lastActivityAt": 1729000000000,   // epoch ms; falls back to updatedAt
        "updatedAt": 1729000000000          // relay bookkeeping time (ms)
      }
    ],
    "workspaces": [
      {
        "deviceId": "<device-id>",
        "deviceName": "MacBook",
        "id": "/repo/app",
        "path": "/repo/app",
        "label": "app",
        "isDefault": true
      }
    ],
    "nextCursor": null,
    "hasMore": false
  }
}
```

Field sources: `sessionId`/`lastActivityAt`/`hasPendingUiRequest` come from
the agent's hello/status/session-upsert when it reports them. `lastActivityAt`
falls back to the relay `updatedAt`; `hasPendingUiRequest` defaults to `false`
when absent. A native parent row reports its real pending UI-request state
(`phone_status_json` / `phone_catalog_json`, pinned by
`tests/phone_live_session.rs::parent_pending_ui_request_reports_through_catalog_and_status`),
and pool children report theirs. `pendingUiRequest` is live-only
(never persisted by the relay): present while the agent tracks a blocking
dialog (`confirm` / `select` / `input` / `editor`) and cleared when
`hasPendingUiRequest` turns `false`. The Tasks and Approvals pages also combine
it with live `extension_ui_request` events; `sessions/list` returns the same
rows plus `nextCursor`/`hasMore`.

Consumed at `handlers.js:439-454`; field uses at `sheets-view.js:230-248`
(live row: `label`, `lastActivityAt`, `isStreaming`,
`hasPendingUiRequest`, `model.name`, `kind`) and `:310-323` (sorting).

### 5.2 `snapshot`

Normal snapshot:

```jsonc
{
  "channel": "snapshot",
  "sessionWorkerId": "<worker-id>",       // optional; frames for non-active workers are dropped
  "state": {
    "sessionId": "...",
    "sessionName": "...",
    "model": { "provider": "...", "id": "...", "name": "...", "contextWindow": 200000 },
    "thinkingLevel": "medium",
    "isStreaming": false,
    "isCompacting": false,
    "steeringMode": "one-at-a-time",
    "followUpMode": "one-at-a-time",
    "autoCompactionEnabled": true,
    "autoRetryEnabled": true,
    "usageTotals": { "input": 0, "output": 0, "reasoning": 0, "cacheRead": 0, "cacheWrite": 0 },
    "contextUsage": { "tokens": 0, "contextWindow": 200000, "percent": 0.0 }
  },
  "messages": [ /* pi transcript messages, roles below */ ],
  "historyTruncated": true,
  "totalMessageCount": 240,
  "commands": [ { "name": "...", "description": "...", "source": "extension|prompt|skill" } ],
  "liveAssistantMessage": { "role": "assistant", "content": [...], "timestamp": 1729000000000 },
  "liveTools": [
    {
      "toolCallId": "...",
      "toolName": "bash",
      "args": { },
      "partialResult": { "content": [...], "details": { } },
      "result": { "content": [...], "details": { } },
      "isError": false,
      "durationMs": 1234
    }
  ]
}
```

Consumed at `handlers.js:456-534`:

- Drop rule: if `sessionWorkerId` is present and differs from
  `state.activeSessionId`, the frame is ignored (`:457-459`).
- `commands` may be omitted when unchanged; an explicit array replaces the
  catalogue (`:488-490`).
- `historyTruncated`/`totalMessageCount` drive the "Load earlier" button
  (`:483-487`).
- `liveAssistantMessage` and `liveTools` restore in-flight state after a
  reconnect (`:493-526`).

Earlier-messages page:

```jsonc
{
  "channel": "snapshot",
  "sessionWorkerId": "<worker-id>",
  "event": "earlier-messages",
  "messages": [ /* older pi messages */ ],
  "startIndex": 60,
  "hasMore": true,
  "totalMessageCount": 240
}
```

Consumed at `handlers.js:461-474`; `hasMore !== false` means truncated, and
the page is prepended (`messages.js:1075-1090`).

### 5.3 `server` events

| `event` | Shape | Client action | Citation |
|---|---|---|---|
| `status` | `data`: status object. Relay boot frame: `serverVersion`, `protocolVersion`, `capabilities`, `user`, `deviceCount`, `onlineDevices`, `onlineSessions`, `connectedClients`, `hasToken`, `isRunning`, `serverRunning`, `singleClientMode`, `serverUrl`, `pendingMessages`, `host`, `port`, `cwd:null`, `model:null`, `isStreaming:false`, `controlOwner:"server"`. Agent frames add `sessionId`, `sessionName`, `cwd`, `model`, `thinkingLevel`, `pendingMessageCount`, real `pendingMessages`, `lastActivityAt`. `theme` is **absent** on relay frames (optional; PWA keeps CSS defaults). `controlOwner` ∈ `"cli"\|"phone"\|"server"`. | header/composer/quota | `handlers.js:536-547`; `ui.js:334-368` |
| `ping` | no `data` (sent immediately on connect, then every 60 s) | ignored / keeps connection alive | `ws.rs` heartbeat |
| `pong` | no `data`; answers a client `{"kind":"ping"}` | ignored | `ws.rs` |
| `error` | `data: { code, message }`; codes seen: `no-session`, `session-not-found`, `unknown-message`, `invalid-json`, `agent-offline`, `resume-gap` | error toast/banner; `resume-gap` clears the replay cursor | `ws.rs` |
| `queue-update` | `data: { steering: string[], followUp: string[], mode: "replace"\|"delivery" }` | merge pending chips | `handlers.js:548-584` |
| `stderr` | `data: { text: string }` | error banner | `handlers.js:585-588` |
| `reloading` | `data: { message?: string }` | banner | `handlers.js:589-592` |
| `session-spawned` | `data: { message?: string }` | toast | `handlers.js:593-596` |
| `single-client-replaced` | `data: { message?: string }` | banner | `handlers.js:597-600` |
| `idle-timeout` | `data: { message?: string }` | banner | `handlers.js:601-604` |
| `startup-error` | `data: { message?: string }` | error toast | `handlers.js:605-608` |
| `snapshot-error` | `data: { message?: string }` | error toast | `handlers.js:605-608` |
| `client-error` | `data: { message?: string }` | error toast | `handlers.js:605-608` |
| `agent-exit` | `data: { message?: string }` | error banner | `handlers.js:609-612` |

Session selection is acknowledged before the cached status replay:

```jsonc
{ "channel": "sessions", "event": "selected", "data": { "sessionId": "<worker-id>" } }
```

`PendingMessage` shape: `{ id, text, kind: "steer"|"followUp", imageCount?: number }`
(`messages.js:373-391`; ids are also used for cancellation at
`bindings.js:122-130`).

### 5.4 `rpc` payloads

Envelope: `{ "channel": "rpc", "payload": { "type": ... } }`
(`handlers.js:615-617`).

#### Response

```jsonc
{
  "channel": "rpc",
  "payload": {
    "type": "response",
    "command": "<request type>",
    "success": true,
    "data": { },             // command-specific, see table
    "error": "message"       // when success is false
  }
}
```

Handler: `handlers.js:84-238`. Command-specific `data` the client reads:

| `command` | `data` shape | Citation |
|---|---|---|
| `get_state` | state object (as in 5.2) | `handlers.js:97-101` |
| `get_messages` | `{ messages: [...] }` (full transcript; Search/Export keep it outside the chat window) | `full-transcript.js`, `handlers.js` |
| `get_commands` | `{ commands: [{ name, description?, source? }] }`; sources `local`, `extension`, `prompt`, `skill` | `handlers.js:111-115`; `constants.js:19`; `sheets-view.js:160-163` |
| `path_suggestions` | `{ requestId, mode, query, suggestions: [{ value, isDirectory, description?, kind?: "previous" }] }` | `handlers.js:118-135` |
| `phone_browse_dirs` | `{ path, parent, dirs: [{ name, path }], error? }` | new-session folder picker |
| `get_available_models` | `{ models: [{ provider, id, name? }] }` | `handlers.js:144-147`; `sheets-view.js:126-131` |
| `get_session_stats` | `{ tokens: { input, cacheRead, cacheWrite, output, reasoning }, toolCalls, totalMessages, cost }` | `handlers.js:150-154`; `sheets-view.js:6-32` |
| `phone_list_sessions` | `{ sessions: [{ id, name, firstMessage, path, modified, isSubagent, sizeBytes? }], subagentCount }` | `handlers.js:156-162`; `sheets-view.js:192-208,250-260` |
| `phone_get_tree` | `{ sessionFile, currentLeafId, currentPathIds: [], nodes: [{ id, depth, timestamp, label?, summary: { kind, role?, preview? } }] }` | `handlers.js:164-168`; `sheets-view.js:326-358` |
| `new_session` | any | `handlers.js:214-219` |
| `compact` | any | `handlers.js:184-188` |
| `slash_command` | `{ source?: "extension" }` | `handlers.js:190-195` |
| `reload` | any | `handlers.js:197-202` |
| `set_model` | any | `handlers.js:204-208` |
| `set_thinking_level` | any | `handlers.js:210-214` |
| `set_session_name` | any (the host returns no payload; the new name arrives in the next snapshot) | `handlers.js:216-224` |
| `switch_session` | any | `handlers.js:226-231` |
| `fork` | any | `handlers.js:233-238` |
| `phone_open_branch_path` | any | `handlers.js:240-245` |

A failed response shows `error` as a toast (or clears path autocomplete when
`command === "path_suggestions"`) (`handlers.js:88-95`).

`message_update` also carries lifecycle deltas the PWA does not need:
`start`, `text_start`, `text_end`, `toolcall_start`, `toolcall_delta` and a
terminal `done` whose envelope `message.timestamp` may be `null` (the real
timestamp is in `assistantMessageEvent.message`). The handler ignores anything
it does not recognize, and live items keep the id/timestamp from their earlier
envelopes.

#### Streaming/agent events

| `payload.type` | Fields | Citation |
|---|---|---|
| `agent_start` | — | `handlers.js:240-249` |
| `agent_end` | — | `handlers.js:251-260` |
| `message_update` | `assistantMessageEvent: { type: "text_delta"\|"thinking_delta", delta } \| { type: "toolcall_end", toolCall: { id, name, arguments } } \| { type: "error", message }`, `message: { role, timestamp }` | `handlers.js:262-267`; `messages.js:1016-1046` |
| `message_end` | `message`: assistant message (`role`, `timestamp`, `content`, `model`, `usage`, `stopReason`) | `handlers.js:270-282`; `messages.js:104-121` |
| `tool_execution_start` | `toolCallId`, `toolName`, `args` | `handlers.js:284-301` |
| `tool_execution_update` | `toolCallId`, `toolName`, `args`, `partialResult: { content, details }` | `handlers.js:303-322` |
| `tool_execution_end` | `toolCallId`, `toolName`, `result: { content, details?, structuredContent?, blocked?, terminate? }`, `isError`, `durationMs`, `parentToolCallId?` (the PWA merges `args` from the matching start/update) | `handlers.js:324-345` |
| `extension_ui_request` | `id`, `method`, `title?`, `message?`, `options?: (string \| {value, label})[]`, `placeholder?`, `prefill?`, `statusText?`, `widgetKey?`, `widgetLines?: string[]`, `text?` | `handlers.js:44-82`; `ui.js:397-451`; `{value,label}` answers with `value` (native `UiService` select, e.g. `approve:p3`) |
| `compaction_start` | — | `handlers.js:352-359` |
| `compaction_end` | `errorMessage?`, `aborted?` | `handlers.js:361-374` |
| `queue_update` | `steering: string[]`, `followUp: string[]`, `mode?: "delivery"` (any other value = replace) | `handlers.js:376-413` |
| `auto_retry_start` | `errorMessage?` | `handlers.js:415-418` |
| `auto_retry_end` | `success: boolean`, `finalError?` | `handlers.js:420-422` |

`extension_ui_request.method` handling: `notify` (toast), `setStatus`
(`statusText`), `setWidget` (`widgetKey`, `widgetLines`), `setTitle` (`title`),
`set_editor_text` (`text`), and the modal methods `select` (`options`),
`confirm`, `input`, `editor` (`placeholder`, `prefill`) — `handlers.js:44-82`,
`ui.js:397-451`. Any other method produces an "Unsupported UI request" toast
(`handlers.js:76-79`).

### 5.5 Transcript message shapes

Snapshots carry pi's own messages; the client renders these roles:
`user` (content parts `text`/`image`), `assistant` (parts `text`, `thinking`,
`toolCall { id, name, arguments }`), `toolResult` (`toolCallId`, `toolName`,
`content`, `details`, `isError`, `durationMs`), `bashExecution` (`command`,
`output`, `exitCode`, `truncated`, `fullOutputPath`, `cancelled`), `custom`
(`customType`, `display`, `content`, `details`; `phone-inline-user-message` is
rendered as a user message), `branchSummary` (`summary`, `fromId`),
`compactionSummary` (`summary`, `tokensBefore`) — `messages.js:90-208`.

### 5.6 Replay cursor (`seq` / `epoch`)

Broadcast session frames (`server/status`, `snapshot`, agent event frames,
`server/queue-update`, …) carry two extra top-level fields:

```jsonc
{ "channel": "rpc", "payload": { "type": "message_end", ... },
  "seq": 47, "epoch": 3 }
```

- `seq` is monotonic within one session runtime and resets to 0 when the
  agent connection generation changes.
- `epoch` identifies that generation (agent reconnect). The relay clears the
  replay ring and resets `seq` when the epoch changes.
- The relay keeps a bounded ring of the most recent broadcast frames per
  session: 256 frames or 2 MiB, whichever is hit first. Old frames are
  dropped; the ring is not persisted across relay restarts.
- Response frames (`channel:"rpc"` `payload.type:"response"`) are origin-only
  and are not sequenced, cached or replayed.

Reconnect flow:

1. The PWA stores the latest `{ epoch, seq }` per session in localStorage.
2. On selection (including after a socket reconnect) it sends
   `session-select` with `afterSeq` and `epoch`.
3. If both match and the ring covers `afterSeq + 1`, the relay first sends
   `sessions/selected`, then the missed frames in order.
4. When no replay frames were queued (fresh, caught-up, or after a gap), the
   relay then sends the cached status; a non-empty replay supersedes it. It
   also asks the agent for a fresh snapshot (`resync`,
   `reason: "client-joined"`). The snapshot is authoritative; replay makes the
   gap visible immediately while the snapshot is being produced.
5. If the epoch differs, `afterSeq` is ahead, the gap predates the ring, or
   the attach batch does not fit the outbound queue, the relay sends
   `{ "channel": "server", "event": "error", "data": { "code": "resume-gap",
   "message": "resume cursor is stale; a fresh snapshot follows" } }`.
   The PWA clears the stored cursor and refreshes; it does not retry the old
   cursor. A queue-budget gap keeps the subscription when the
   `selected` and `resume-gap` control frames still fit.

The PWA drops a received frame whose `(epoch, seq)` is not newer than its
stored cursor, so a duplicated replay or a late frame cannot append the same
transcript item twice. A snapshot replaces the transcript rather than
appending to it; the reload/reconnect test (offline during a reply, then
reload) shows exactly one user bubble and one assistant reply.

### 5.7 PWA-only behavior (v95)

- **Full transcript search/export.** Search and Markdown/JSON export request
  `get_messages`; results are searched in-memory and the chat's 60-message
  snapshot is left untouched. Jumping to an older result calls
  `load-earlier-messages` (up to 200 at a time) until the target is in the DOM,
  then highlights it. A snapshot that arrives later merges its fresh tail with
  the already-loaded older messages by item id instead of dropping history.
- **Approval inbox.** Mode/plan cards render `tasks`, `verification`,
  `createdAtMs`, `call` and an optional deny-feedback box; `/plan deny <id>
  <feedback>` is used when the `plan` command exists. Mode approvals are cached
  per session so switching sessions does not erase a pending count.
- **Slash results.** Non-JSON slash output from `/plan status`, `/foreman
  status`, `/check`, `/help`, etc. opens a Command result page instead of being
  discarded.
- **Images.** Composer accepts paste, drag/drop, gallery and (on coarse
  pointers) camera input; large images are downscaled before base64 encoding.
- **Reconnect cursor.** Both manual selection and the catalog-driven reconnect
  auto-select use `sessionSelectFrame()`, so `afterSeq`/`epoch` are always sent.
- **Service worker.** Precache lookup uses `ignoreSearch: true`, so the
  versioned HTML URLs (`styles.css?v=13`, `app.js?v=10`) still resolve offline.

## 6. Server-lane checklist derived from this spec

1. Serve `assets::lookup` for GET/HEAD; `/` -> `index.html`; ignore query
   strings; return 304 on matching ETag; gzip is optional but expected for
   text assets.
2. Serve `index.html` as-is; its relative subresources resolve under the
   document base. A reverse proxy that mounts the relay under a prefix must
   strip the prefix before forwarding.
3. `GET /api/health` returns at least `hasToken` (the only field this client
   requires). The relay health payload is server-oriented; `isStreaming`,
   `cwd`, `controlOwner`, `host`, `port`, `pendingMessages`, `theme` are
   optional there. The boot `server/status` frame carries `host`/`port` and an
   empty `pendingMessages`; `theme` is optional and absent on the relay.
4. `GET /api/quota` parses `provider`, `modelId`, `force`; non-GPT/codex
   models should return `{visible:false}` without upstream calls.
5. Upgrade `/ws` (a prefixed mount is rewritten by the proxy); authenticate via
   `Sec-WebSocket-Protocol: pi-phone.v1, bearer.<b64url(token)>` (or
   `Authorization: Bearer` / one-use `?ticket=`). Invalid/missing auth is
   rejected with HTTP **401 before the upgrade** (the browser surfaces 1006).
   The relay does not emit 1008/4009/4010.
6. On connect send `server/status` + `sessions/catalog`; send `snapshot` only
   after a session is selected (the relay does not cache transcripts). Answer
   `rpc` with `response` frames and stream the repo event payloads above.
7. Accept all four `local-command` forms, including the bare `"reload"`
   string.
8. Snapshot images arrive as inline data URLs (`previewUrl`/`url` may carry
   them); the relay has no `/api/image/<key>` route.
