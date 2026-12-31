# Changelog

## Unreleased

- **`/approvals` is a key-driven panel.** The approval queue now opens through
  `ctx.ui.custom` with the same keys as the mode and plan panels: `a` approve,
  `d` deny, `r` deny with feedback, `w` approve & delegate a plan, and `Esc`
  closes (Ctrl+A approves every pending request after a confirmation). The
  marked plan's prose, approach, files, per-step acceptance, acceptance
  commands and diff preview render in the panel itself, so reviewing is part
  of deciding instead of a separate read-only editor. Hosts without
  `ctx.ui.custom` (the phone bridge, scripted shells) keep the selector menu,
  and `--json` plus `approve|deny <id>` are unchanged.
- **Paged TUI and tool-render fixes.**
  Loading an older page now shifts the block cache's absolute indices with the
  inserted entries, so the next install reuses the band instead of rebuilding
  it (a 512-entry paged fixture drops from 4,361 to 17 allocation events, with
  2,044/2,048 rows served from cached blocks). Attach replay sends the resident
  entries before the title's first-user scan, so a long paged prefix no longer
  delays first paint. Reused tool call ids no longer reuse a stale renderer
  digest, and a background completion's `{"background":true}` marker no longer
  replaces the card's real arguments for custom renderers.
- **Phone relay defaults and follow-up fixes.**
  `pir-phone-server serve` now defaults to `0.0.0.0:9989` (still overridable
  with `--listen`) and logs the actual bound address plus loopback/LAN URLs
  instead of advertising `0.0.0.0`. Phone snapshots reuse the `context_usage`
  already computed by `session_stats` instead of walking the projection twice.
  The session-manager test fixtures use process-unique temp paths, removing a
  same-tick parallel-test collision. The PWA probes `/api/me` after an abnormal
  WebSocket close so a revoked token opens the login view instead of retrying
  forever. Agent hellos advertise the live pool sessions, and the relay
  resyncs still-subscribed sessions after an agent reconnect while failing
  in-flight commands on a fast reconnect. PWA auto-select now waits for the
  `sessions/selected` ack, prompts stay queued until that ack, the mount base
  comes from `document.baseURI`, and generated `/phone-start` commands keep
  the real device token when the device name contains spaces.
- **Performance pass and reliability fixes: phone snapshot, relay, auth and
  TUI hot paths.**
  The phone snapshot now computes the whole projected message count from entry
  metadata but serializes only the trailing window
  (`build_session_context_json_tail`), instead of building the full transcript
  JSON and dropping all but 60 messages; on an 8000-message fixture the
  snapshot-window probe went from 136 ms / 17.9 MB allocated per call to
  11 ms / 1.4 MB (the bare `transcript_json` probe in `docs/sdk.md` records
  105 ms / 17.9 MB for the full read; the snapshot path adds its envelope).
  A paged manager is still widened once for the absolute total/page, so the
  saving is the serialization and allocations, not the initial file load (see
  the seventh-review entry for why). The phone
  `load-earlier-messages` page now serializes only its requested range
  through the same projection walk (`build_session_context_json_page`),
  instead of rebuilding the whole transcript JSON on every scroll. The relay
  broadcast path serializes a status frame for the cache only when the frame
  is actually a status, and moves the agent payload into the sequencer instead
  of deep-cloning it, so a snapshot is serialized once (bench `400 KiB
  snapshot` p95 42→22 ms, p50 6.8→5.3 ms; 50-client fan-out p95 28→12 ms).
  Per-frame WS auth resolves the token and its owner in one redb read, and
  `last_used_at` is touched at most once per 60 s instead of a durable write
  on every authenticated request (200 authenticated `GET /api/sessions`
  1741→1537 ms total, p50 2.73→2.34 ms). Catalog broadcasts skip the store
  read/serialize when the user has no connected client (the attempt metric is
  still counted), a reconnecting hello marks all stale sessions offline in one
  transaction with a per-session fallback, and the HTTP transcript page moves
  the messages array out of the agent reply instead of cloning it three times.
  A replaced agent connection is fenced under the same registry write lock
  that advances epoch/seq or mutates session metadata, so a reconnect cannot
  be rolled back by a frame still in flight. Frame sequencing now assigns
  seq/epoch under the write lock, serializes the payload outside it, and
  commits only after rechecking the connection, epoch and `published_seq`,
  so a multi-megabyte snapshot no longer stalls unrelated
  sessions; replay resumes from `published_seq`. Each session admits
  one in-flight frame at a time (a second reservation is refused, and the
  commit recheck prevents a lost frame from wedging the sequence), cached
  status is scoped to its epoch, a reconnect advances the session epoch and
  clears the replay ring/cache at registration time (not lazily at the first
  frame), so the window before that frame cannot serve the previous
  generation, and non-object payloads or another device's session are never
  sequenced. Session selection now
  subscribes, acknowledges, and queues replay under the same registry write
  lock, so `selected` is the first frame and a live frame cannot arrive before
  it or be replayed twice; a fresh or gap select gets the cached status after
  the ack but before replay; an oversized replay degrades to `resume-gap`
  and keeps the subscription when the control frames still fit (only a client
  whose queue cannot even take those is evicted), and a caught-up select still
  receives the epoch's cached status. HTTP user deletion now writes a sticky
  `UserDeleted` tombstone through the generation-gated store path, so a later
  agent hello/status cannot resurrect the session (agent-removed tombstones
  remain revivable by a newer connection). Every agent hello,
  status/snapshot update, session upsert/remove and disconnect cleanup now
  uses the same generation-gated store API: a superseded connection cannot
  overwrite, delete or mark offline a row written by a newer one. A row's
  `deleted_at` marker is authoritative even when a fence row exists, so a
  legacy delete cannot be resurrected by a later conditional upsert, and
  device revocation marks its sessions offline in one store transaction. Push
  delivery errors keep only the endpoint host (never the capability path or
  query); DEBUG request spans keep only the request path (never the query), so
  those values no longer reach `lastError` or logs. The
  catalog/count poll now asks the session manager for the
  projected message count directly (`projected_message_count_for_leaf`)
  instead of materializing the per-entry `ProjectionEntryMeta` vector first
  (the projection walk still allocates its path/context vectors). Numbers
  above are same-machine/profile probes, not CI gates; the zero-copy WS text
  and O(1) status-cache LRU candidates were measured and left for a
  follow-up.

  The same pass also removed three whole-payload copies on the TUI/RPC side:
  the TUI attach replay uses the resident branch window
  (`AgentSession::transcript_resident`) instead of `transcript()`, which used
  to widen a paged manager (a 100 MB tail-open session became a full in-memory
  load and the "opened paged" notice/load-more cursor never appeared); a tool
  result whose call sits in the skipped prefix now renders as a settled card
  and is rejoined with the pending call when the older page loads (a page
  boundary can no longer leave a permanent Running card or drop the output),
  and `/tree` navigation re-announces the paged cursor; the
  same paged open's tool-loadout restore now matches System declarations and
  compaction checkpoints directly while streaming the skipped prefix, instead
  of converting every prefix entry to `Vec<Message>` and filtering it (which
  cloned every stored assistant/tool-result body just to drop it);
  `get_entries` resolves `since` on entry metadata and serializes only the
  suffix (and moves the array into the response instead of a `json!` deep
  clone), with the same treatment for `get_messages`/`get_fork_messages`; the
  phone passthrough now shares the raw-entry fork walk (pre-compaction user
  turns survive, custom/bash records are no longer misreported as fork
  points, and multi-text user records join with the upstream empty separator
  so an empty pair is not a fork point), and phone `get_entries` honors
  `since` and widens a tail-first session like the RPC path; and
  the native tool-renderer path checks `has(tool)` before building the result
  JSON and stops cloning the renderer-definition map per block. Tool cards
  treat a reused call id as a new call (only a still-pending card is updated
  in place), and the paged orphan merge only fills an empty settled card
  instead of any same-id card. Streamed
  tool-call deltas whose mirrored argument snapshot did not move no longer
  serialize, clone or re-send the accumulated arguments, and
  `tool_execution_start` now applies the finalized
  (`message_end`/tool-repair) arguments before the block renders. Tool
  renderers no longer run on every streaming chunk: partial updates are
  coalesced per call into a 150 ms latest-wins slot (final/error/blocked and
  width/theme/expansion changes bypass it), and the flush shares the same
  install path so block state and identity are unchanged. The TUI
  worker's run-settle `AgentEnd` only skips a call rendered live when its
  arguments were confirmed by `toolcall_end`/`tool_execution_start` and the
  persisted result hashes to the same tool name, output, details, images,
  result lengths and `is_error`; results whose end event was missing, `message_end`
  rewrites, and efficient-profile truncations still replay, and the fallback
  args map stays lazy. A transcript sync keeps up to four exact changed
  ranges (a fifth falls back to their bounding box), so two distant
  one-entry edits revalidate two entries rather than everything between them.
  `AssistantDone`/`Idle`/`RunFailed` finalization now starts at the turn's
  first live segment (or skips the scan entirely when no live segment exists),
  so a 100k-entry transcript is no longer walked every turn. The settled
  assistant sanitizer scans for control bytes before cloning the message, so
  a clean turn (including large tool-call arguments) is no longer copied when
  its component is installed. The resize/theme/Ctrl+O pass rebuilds only the
  materialized transcript band instead of every renderer-produced `Raw` block
  in a 100k-entry session, and a user `!` bash orphaned by Esc is settled as
  cancelled when the next command starts. `TurnEnd` now
  hands the loop's `Arc<AssistantMessage>` through the worker event to the
  transcript entry instead of deep-cloning it per turn; only a registered
  markdown transformer takes a private copy, so the no-transformer build no
  longer duplicates text and tool-call arguments (whole file bodies) every
  turn. The markdown-transform path checks renderer registration under the
  lock instead of deep-cloning the renderer-definitions `Value` for the turn
  and again for every text block, and a streamed user `!` bash output update
  locates its pending block from the transcript tail (`rposition`) instead of
  scanning every entry for each chunk.

- **Seventh review pass: auth scope, approvals, checkpoints and Web Push.** A
  read-only review of the uncommitted tree (TUI split verified mechanically
  equivalent) found and fixed seven P2 defects, plus two follow-up P2 fixes
  (the 64-pending approval race and the provider-auth hook table). The phone snapshot's
  `totalMessageCount` is now the absolute count of the same whole-history
  projection `load-earlier-messages` slices into: a paged (tail-first or
  live-trimmed) manager is widened for that one read instead of reporting its
  resident window, which made the client request an ancient page or hide
  earlier history entirely; total and tail also come from one lock. Checkpoint
  retention now protects the snapshot it just created as well as the caller's
  id, so a clock step or same-millisecond tie can no longer evict the new undo
  point, and `restore`'s pre-image safety checkpoint survives the total-byte
  budget (the restore itself stays undoable). The MCP media bound covers
  embedded `resource` blobs too: an oversized image-MIME blob is replaced by
  the text marker at the transport conversion AND at the model-facing result
  sink, and `block_to_text` no longer base64-decodes an oversized blob just to
  measure it. A pending plan resubmission with a corrected task list updates
  the live approval record together with the `.plan.json` sidecar (an approval
  used to install the old checklist while `plan_step` validated against the
  new one), and an unchanged resubmission no longer rewrites anything. Web Push
  endpoint validation parses the URL instead of matching a string prefix (no
  userinfo, https or exact loopback only, no private/loopback IP literals
  including IPv4-mapped IPv6 and trailing-dot loopback names), the
  delivery client does not follow redirects, and a non-2xx response body is no
  longer read, persisted as `lastError` or returned by the subscriptions API
  (an authenticated SSRF read of whatever the target answered). Logout now
  unsubscribes before clearing the credential, and revoking a user token (or a
  device token) purges the push subscriptions registered with it through a
  reverse index, so a lost phone stops receiving session titles and approval
  text. The fully explicit agent-dir loader applies the same
  `same_agent_dir` rule as the settings loader, closing the C3 gap on the
  session/MCP/`has_auth` paths where `ANTHROPIC_*` still leaked into an explicit
  directory.

  Also fixed from the same pass: the 64-pending approval cap is enforced inside
  the lock that inserts/reopens the record (a check-then-act race could reach
  65), and the provider-auth hook table prunes dead owners, never evicts a live
  session's registration for a new one, and no longer lets a session-scoped
  lookup fall through to another session's hook.

  The same review's remaining P3s were then fixed in a follow-up batch: the
  push dedupe map is keyed by `(user, key)` (one user's constant tag can no
  longer suppress another's notification) and has a hard 1024-entry cap;
  VAPID key persistence writes a temp file + fsync + rename and refuses to
  rotate a corrupt/unreadable key file, while the PWA compares
  `applicationServerKey` and resubscribes when the relay's key changed; a
  notification body is shrunk until the encoded payload fits one 4096-byte
  `aes128gcm` record (and `encrypt` rejects anything larger); push
  subscriptions use a `user_id` range scan and all redb reads/writes in
  `notify` run on `spawn_blocking`; API-key login uses `store_async`; a native
  hook that answers `Unavailable` now falls back to the BUILTIN flow for a
  builtin provider — and `unavailable_fallback`/`is_native_hook_adapter` let
  the orchestrator run that flow directly, so an interactive hook is never
  consulted (or prompted) twice; the detached OAuth refresh now runs on its
  own thread + runtime, so the rotation is persisted even when the caller's
  tokio runtime is shut down mid-refresh; and the bridge trusts the host's
  declared `totalMessageCount`/`historyTruncated`, so a bridge window larger
  than the host's protocol window no longer erases the truncation markers.
  Still documented as an accepted display-only limit: `phone_status_json`
  reports the resident message count for a paged session (the snapshot total
  is correct).

- **Pi Phone daily-driver UI pass (v95).** The PWA now searches and exports the
  full transcript (not just the 60-message chat window), jumps into older
  history by paging `load-earlier-messages`, and merges a fresh snapshot tail
  with already-loaded pages instead of discarding them. The composer is more
  compact, disables Send when there is nothing to send, accepts pasted/dropped
  images and a camera input on coarse pointers, and downscales large images
  before base64 encoding. Plan/worker approval cards show their task list,
  verification commands, timestamps and a deny-feedback box; non-JSON slash
  command output (`/plan status`, `/foreman status`, `/check`, `/help`) opens a
  Command result page. Login failures render inline, page transitions preserve
  transcript scroll, connection state stays visible on pages, the reconnect
  auto-select now sends the replay cursor, and the service worker matches
  versioned asset URLs with `ignoreSearch`. UI tokens were consolidated and the
  shell, sidebar, quick actions and mobile touch targets were tightened.

- **Phone remote-control completeness.** The PWA can now delete a saved session
  file (the TUI's trash-first implementation moved to `pir-core`, exposed as
  `phone_delete_saved_session`, with current-session/outside-directory/live-pool
  guards), review per-file `edit`/`write` diffs, search the loaded transcript,
  export Markdown/JSON, and watch background calls update in real time. The
  relay gained Web Push (hand-written RFC 8291 `aes128gcm` + VAPID ES256,
  persisted `vapid.json`, redb subscriptions, approval/reply/background
  triggers, 404/410 pruning) and per-session replay (`seq`/`epoch`, 256-frame /
  2 MiB ring, `afterSeq` resume, `resume-gap` fallback). The PWA persists its
  cursor, drops duplicate frames, and stores prompts submitted while offline as
  **Pending offline** chips that are sent only when the user presses Send after
  reconnecting. Protocol and operator docs were updated; relay tests, the TUI
  delete regression, the replay round-trip test and both doc/PWA checks pass.

- **Gate cleanup and remaining P2 fixes.** `pir print --check` works without an
  extra `-e builtin:mode`: the CLI adds `builtin:mode` to exactly the runs whose
  verification floor needs it (and still refuses `--no-extensions`, a
  `disabledBuiltinExtensions` entry, a build without the plugin, or a replaced
  mode). Manual foreman approvals now also gate reviewer/judge delegations, so
  a reviewer carrying `bash` no longer runs in the main worktree on a worker's
  approval alone; the approval prompt names the reviewer delegation. The
  approval queue refuses a new request once 64 are pending instead of evicting
  the oldest pending record (which could never be decided), and only terminal
  history is trimmed. Resubmitting a denied plan reopens its approval record
  instead of appending a duplicate, so one plan chain owns one record.
  `load_pi_environment_with_settings` enables the process-global Claude Code
  compatibility layer only when the manager's global dir is the
  process-default agent dir, so an explicit SDK/embedder/TUI agent directory
  no longer inherits ambient `ANTHROPIC_*`/`CLAUDE_CODE_*` models or base URLs.
  The five embedded PWA scripts are now tracked and the tree is formatted.

  Same pass, previously deferred P2s now fixed: MCP image/audio results over
  the 4.5 MB wire budget are replaced by a text marker instead of being
  forwarded whole; the checkpoint store enforces a 256 MiB total referenced-
  blob budget by pruning the oldest unprotected checkpoints; a codemode
  `acknowledge` consumes exactly one delivered result and can no longer claim
  later deliveries; phone snapshots send only the last 60 messages plus
  `totalMessageCount`/`historyTruncated`, and the client slices by the declared
  total; native provider auth hooks are registered per session and resolve
  caller-own → global → newest, so concurrent sessions no longer shadow each
  other; and the two oversized TUI sources are split
  (`terminal/{overlays,transcript_window}.rs`, `editor/{types,actions}.rs`,
  with the existing glob re-exports preserving every path).

- **Sixth review pass: modes, scheduler and phone boundaries.** The durable
  scheduler gained the upstream `settleOutcome` hook: a scheduler-written
  `faulted`/`aborted`/`orphaned` generation task now ends `pi.live.run` and
  settles its inputs in the same commit, so a fault no longer leaves the
  conversation permanently busy (`TaskSchedulerOptions::settle_outcome`,
  `generation::settle_terminal_outcome`). Task-graph publications are queued
  under the mount lock and delivered by one FIFO drainer, so a blocked
  listener can no longer let an earlier revision overwrite a later settlement
  (and `refresh_blocked` cannot be delivered after a delete). Reset
  `TaskGraphWatch` now consumes the frame before calling its listener and
  takes the listener out of its slot, so a listener may replace itself
  reentrantly without deadlocking. Wake snapshots carry their deadline: a
  later deadline never replaces an earlier timer, and a stale `None` rechecks
  the live sleeping set before cancelling. Task/idle waiters register a
  cancellation token and an RAII guard, so a timed-out or `select!`-cancelled
  wait removes its entry; `abort_owned` also ends its wait when the caller's
  abort signal fires. The dispatch epoch is poll-scoped (`Cell<u64>`) instead
  of a lifetime stack, so overlapping dispatches cannot tag each other's side
  effects, and `command_with_deadline_for` counts `pending_commands` only
  after the mailbox accepted the send. A successful `BashOperations` reply is
  never marked abandoned merely because the deadline was probed just after it
  completed; unexecuted `user_bash` operation closures are released on claim
  failure, a queued-abandoned command and an aborted handler result, and the
  prelude's token table is capped at 64 with oldest-first eviction. A registry
  rebuild now filters every raw-list walk (hosted events, `on_context`,
  `on_session_context`, statuses, hidden/required tools, subagent rows, phone
  capability) by the survivor set, while shutdown/reload still walk the full
  list to release resources. `pi.registerMode` strings are interned across
  rebuilds instead of leaked per pass. The CLI `--check` handoff is a
  one-shot, read-only value (`check_handoff`) instead of a thread-unsafe
  `remove_var`, and subagent/phone child processes clear `PIR_CHECK`
  explicitly. The phone host confines folder browsing and `session-spawn` to
  the advertised workspaces (canonicalized, so `..`/symlinks cannot escape),
  restricts a `session_file` reference to the session directory, and caps
  detached client commands per bridge (32 by default) with a `client-error`
  over the cap.

- **Fifth main-path review: ownership, cancellation and scope.** Durable
  conversation/task-graph watches now consume a frame before invoking the
  listener, so a reentrant advance or a competing consumer can no longer drop
  the newest (collapsed) frame; a generation commit failure that is not a
  lifecycle rejection faults the run with its real cause instead of being
  swallowed. Login persistence awaits the auth lock instead of blocking the
  executor for up to 30 s, and a device flow without `expires_in` is bounded
  by a 15-minute default (`Some(0)` still means already expired). Remote
  catalog overlays are owned by their `ProviderRegistry` (weak back-reference,
  aborted task on drop), so SDK/env rebuilds stop leaking one refresh loop per
  provider. `load_pi_environment_with_settings` now reads `models.json`, auth
  and key templates from the manager's global dir; image and classifier
  requests take an explicit `agent_dir` and share the same stored-credential
  chain; attribution headers use the registry's recorded install-telemetry
  setting. Tool/command/shortcut/`BashOperations` calls carry the caller's
  dispatch epoch into the actor, so a caller timeout skips a still-queued
  command and drops a running body's late `pi.*`/`ctx.ui.*` side effects;
  `user_bash` operations tokens are host-minted and claimed once, and
  cancellation is structured (`AbortError`/timeout) instead of inferred from
  error text. A plugin registry rebuild re-derives the native event,
  terminal-input and MCP dispatch tables from its survivor set (and retains
  build candidates by source index, not path), so an omitted replaceable
  builtin stops receiving events and a failed same-path twin is never kept.
  On Windows the idle input wait blocks once on
  `WaitForMultipleObjects([console, wake semaphore], remaining)` instead of
  re-checking a flag every millisecond; without a semaphore it falls back to
  bounded 50 ms slices.

- **Phone QA pass: conditional static assets, honest offline rows, quieter
  `/` menu.** The relay now sends a strong `ETag` for embedded assets and
  answers `If-None-Match` with `304` (including `*`), so a reload only
  downloads changed files; unknown static paths still fall back to the shell
  but with `no-store` and no validator. The PWA hides desktop-only
  `/phone-*` bridge commands and the local CLI aliases from `/` suggestions
  and the Commands page unless Settings → CLI-only commands is enabled
  (the Actions counter counts only visible commands). Offline catalog rows no
  longer show their stale `working`/`needs input` flags in the sidebar,
  session switcher, Sessions page or Tasks center — they read `offline`, and
  the Activity/Tasks counters only consider live rows. The phone status object
  now includes `messageCount`, so the relay catalog and `/api/sessions` stop
  reporting 0 for a live parent session.

- **Phone UX pass from browser QA.** The model popover no longer offers
  thinking levels the current model cannot use (a non-reasoning model shows a
  one-line note), and when the agent clamps a requested level the applied
  level is shown with a toast instead of silently reverting. The
  jump-to-latest button is shown whenever the transcript is not at the bottom
  (including a boot at the top of a long history), and a forced jump scrolls
  synchronously instead of waiting for a rAF that a throttled renderer may
  never run. Short user messages
  keep a content-sized bubble (the duplicate outer bubble/padding made a
  five-letter message wrap one or two characters per line). The mobile footer
  reserves room for Steer and ellipsizes the token pill instead of painting
  the Steer label past the edge; the Saved-sessions heading and "Show more"
  follow the active filter; non-chat pages hide the chat Ready pill; the shell
  is hidden under the login view. Device presence refreshes when a catalog
  row's online flag changes, which also clears the stale "device offline"
  banner once that device returns.

- **Deploy freshness.** Embedded assets now also send
  `CDN-Cache-Control: no-store`, so a CDN cannot keep serving the previous
  build at the edge; the service worker install prefetches with
  `cache: "reload"` and runtime fetches revalidate (`cache: "no-cache"`),
  with the cache name at `pi-phone-v80`. A reload therefore gets the new
  modules instead of a CDN's Browser-Cache-TTL copy.

- **Catalog rows track the transcript, not the viewer.** The phone status and
  catalog now derive `lastActivityAt` from the newest transcript message
  (falling back to the publish time only for an empty session), so
  selecting/refreshing a session no longer reorders the list or labels a
  dormant row "just now" (and no longer emits a timestamp-only catalog frame
  per view). The relay also patches a session row's `messageCount` from the
  authoritative snapshot state, closing the race where a status publish ran
  before the session write left the row at 0 while `get_state` reported N.

- **The phone can decide plan/worker approvals.** The mode plugin's
  `/approvals` now accepts `--json` (a machine-readable pending queue) and
  `approve <id>` / `deny <id>` (the same `decide_approval` + `apply_decision`
  path as the TUI panel). The PWA's Approvals page fetches that queue and
  renders plan/worker cards with Approve/Deny, so a plan submitted from the
  phone is no longer stuck waiting for a desktop key; approving applies the
  execution contract and leaves plan mode exactly like the TUI decision. The
  Approvals page ignores requests whose device is offline (their flags are
  stale and unanswerable), and the Actions entry stays openable even when the
  extension-request count is zero, so a waiting mode approval is always
  reachable.

- **Remote-console parity and stability hardening.** The Shell page now
  renders streamed `bash_execution_update` output while a command runs, and a
  finished `background_tool_end` drops its row from the Background page (or
  toasts elsewhere). Pool children accept the same `phone_read_file` /
  `phone_list_dir` host reads as the parent, so Files works in parallel
  sessions through one shared cwd-confined implementation (not the model
  `read` tool; no transcript side effects). The gjl DeepSeek model is
  configured `reasoning: true` with the DeepSeek thinking format, so
  `set_thinking_level` is accepted instead of clamped to off. Stability: a
  pending command that expires, loses its session or loses its device now
  gets a client-visible `server/error` (command-timeout / session-gone /
  agent-offline) and the PWA clears its loading latches; slow-consumer
  evictions close the socket so the phone reconnects and reselects for a
  snapshot; an agent hello that drops a session broadcasts `session-gone`;
  the agent resets its reconnect backoff after a stable link; the PWA uses
  exponential backoff + jitter and a 150 s ping watchdog; `/api/metrics`
  exposes slow-client evictions and pending failures/timeouts.

- **Static/API edge fixes.** `If-None-Match` now uses the RFC 9110 weak
  comparison, so the `W/"…"` validator Cloudflare returns to public clients
  still revalidates to 304 instead of resending the asset body. Unknown
  `/api/sessions/{id}/messages` ids return 404 (not 502), non-GET/HEAD
  requests to the static fallback return 405, and catalog rows always carry
  `pendingUiRequest` (null when no dialog waits).

- **Default model table, thinking-off and image blocking now match pi
  1.8.0.** `DEFAULT_MODEL_PER_PROVIDER_ORDER` moves `ant-ling`, `mistral`,
  `opencode`, `cloudflare-workers-ai` and `cloudflare-ai-gateway` to the
  upstream ids (the two ids missing from the embedded snapshot are carried in
  the checked-in catalogs). `settings.defaultThinkingLevel: "off"` is applied
  verbatim on the print and SDK paths instead of being rewritten to `medium`.
  `settings.images.blockImages` is enforced at every request exit: image
  blocks in user/tool-result messages become the upstream
  `"Image reading is disabled."` placeholder, consecutive placeholders
  collapse, and the stored transcript keeps the real images. `read`/`bash`/
  `powershell` descriptions now interpolate the real `tool_output_limits()`
  budget instead of hard-coding 2000 lines / 50 KB under the efficient
  profile.
- **Builtin plumbing removed.** The unused protocol bridge
  (`plugins/builtin_bridge.rs`), the `pir-builtins` descriptor/instantiate
  projection and its ten optional implementation dependencies, the
  `builtin_plugin!` identity shells in every `pir-builtin-*` crate, and the
  `BuiltinPlugin`/`BuiltinDescriptor`/`PluginInfo`/`PluginEvent` machinery in
  `pir-plugin-api` are gone. `pir-builtins` is now only the feature-independent
  `KNOWN_BUILTINS` metadata table; `pir-plugin-api` keeps the shared name
  table, `builtin:<name>` path helpers and `SessionContextSnapshot`.
- **Surface convergence.** The inert `minimal` cargo feature (a marker in
  `full` with no `cfg` and no code behind it) is removed from both
  `Cargo.toml`s; the zero-feature profile is still `--no-default-features`
  (it builds `pir-minimal`), and the bare matrix row keeps the name. The four
  internal sizing knobs (`PIR_TOKIO_WORKERS`, `PIR_TOKIO_MAX_BLOCKING`,
  `PIR_ENV_DAEMON_WORKERS`, `PIR_ENV_DAEMON_MAX_LONG_REQUESTS`) leave the
  user-facing `pir --help` environment section and stay documented in
  `docs/environment-variables.md`.
- **codemode has its own cargo feature.** `codemode` now pulls only the
  QuickJS engine (`pir-js-runtime/engine`); the SWC transpiler, node:sqlite,
  node:zlib and the rest of the JS extension host stay behind `extensions`.
  `extensions` still implies `codemode`, so the default/full surface is
  unchanged, while a slim embed can build `codemode` alone. The root
  `extensions`, `mcp`, `mcp-sd` and `context-mode` features forward it too, so
  every profile that compiles the codemode builtin also keeps the hidden
  worker entry. The hidden
  `__codemode-worker` entry is gated on the same feature, and the builtin
  catalog now reports `codemode` (not `extensions`) when the tool is missing.
- **Main-path review fixes.** A stale MCP OAuth/store lock directory whose
  `owner` marker is missing (a crash between `create_dir` and the marker write,
  or a guard that removed the marker but failed to remove the directory) is
  now reclaimed once old enough, instead of waiting the full lock deadline and
  reporting `RefreshLockBusy` forever. The native provider auth-refresh
  single-flight slot is cleared even when the refresh task cannot be spawned.
  A `codemode` tool-selection diagnostic now names the `codemode` feature
  rather than `extensions`.
- **Second review pass fixes.** A provider-level `api` in `models.json` now
  also applies to the catalog/base models (previously only explicit `models[]`
  entries saw it). The provider-default fallback honors
  `defaultThinkingLevel`/`modelThinkingLevels` on the SDK path. Cache warming
  applies `images.blockImages` like the real request. JS extension tool image
  blocks survive the `ExtensionTool` bridge instead of being dropped. JS
  command and shortcut handlers that register tools/providers refresh the host
  registry immediately. The TUI happy-path teardown restores the host's
  original signal dispositions (SDK/interactive embedders keep their Ctrl-C).
  The source-hygiene and unsafe-code allowlists follow the split module paths.
- **Third review pass fixes.** Pooled shell script delivery now observes the
  caller/abort/deadline gates while writing (a wedged member cannot hold the
  slot or replay a partially delivered command). The codemode parent uses a
  bounded half-line reader, an over-cap init frame no longer permanently
  downgrades the worker, and transient handshake/spawn failures only memoize
  after three consecutive failures. The bash post-exit drain honours abort.
  A renewed OAuth token that still receives a 401 reports
  `NeedsAuth`/`LoginRequired` instead of leaving a disconnected state.
- **Fourth review pass fixes.** A startup `TerminalRestoreGuard` now covers
  `App::new` (raw mode/alternate screen) before the normal guard and panic hook
  exist. The phone relay subscribes the new session before unsubscribing the
  old one, so a rejected `session-select` keeps the current subscription.
  Ordered emits only run `on_init` once the service context is bound, matching
  `emit_native`. MCP bounded startup discovery drains already-completed tasks
  before reporting the rest as pending.
- **First large-file split pass.** The next tier of files above 3,000 lines now
  keeps its historical path as a thin facade over a same-named module
  directory, with public paths unchanged through glob re-exports:
  `phone/session.rs` 3.8k → 0.4k + 4, `cli.rs` 3.9k → 2.6k + 1,
  `print.rs` 7.8k → 1.5k + 16, `codemode.rs` 4.5k → 0.4k + 7,
  `harness/tool.rs` 4.0k → 0.8k + 4, `ai/provider.rs` 3.8k → 2.0k + 3,
  `mode/mod.rs` 7.9k → 1.8k + 29, `package_manager.rs` 4.5k → 1.6k + 6,
  `builtin/mcp.rs` 5.7k → 3.2k + 15 and `rpc.rs` 4.0k → 0.3k + 4.
- **Second large-file split pass.** The remainder of the 3,000-line tier
  (including the codemode runtime itself) now uses the same facade pattern:
  `plugin_services.rs` 3.5k → 0.4k + 6, `context_mode/index.rs` 3.5k → 0.1k + 8,
  `tools/bash.rs` 3.3k → 0.04k + 6, `tools/shell_pool.rs` 3.3k → 0.2k + 5,
  `stdin_buffer.rs` 3.4k → 0.3k + 6, `mcp/oauth.rs` 3.0k → 0.1k + 6,
  `mcp/manager.rs` 3.1k → 0.1k + 6, `agent_session/providers.rs` 3.3k → 0.02k + 6,
  `agent_session/session_ctx.rs` 3.3k → 0.05k + 6,
  `agent_session/prompt_loop.rs` 3.3k → 0.04k + 10,
  `harness/generation.rs` 3.1k → 0.2k + 6, `harness/engine/mod.rs` 3.1k → 0.9k + 6,
  `harness/scheduler/mod.rs` 3.4k → 0.2k + 17, `builtin/mcp.rs` 3.2k → 0.5k + 23,
  `session_manager/mod.rs` 3.2k → 0.5k + 32,
  `codemode/settings.rs` 2.0k → 0.01k + 4, `codemode/worker.rs` 1.8k → 0.09k + 4
  and `codemode/extension_route.rs` 1.1k → 0.03k + 8. Four files remain over
  3,000 lines (`terminal/event_loop.rs`, `terminal.rs`, `editor.rs`,
  `plugins/host.rs`); each is one giant function or inherent `impl` and is
  deliberately left for a separate behaviour-sensitive change. No behaviour
  changed.
- **Host assembly deduplicated.** The system-prompt override chain
  (`--system-prompt` > `PIR_SYSTEM_PROMPT_FILE` > discovered `SYSTEM.md`, with
  a CLI append list replacing the discovered `APPEND_SYSTEM.md`) now resolves
  through one function (`coding_agent::overrides::resolve_prompt_overrides`)
  shared by print, RPC and the TUI instead of three copies; `--append-system-prompt`
  entry resolution and the `${VAR}`/`$VAR` credential interpolation
  (`crate::util::interpolate_env_vars`) each have one implementation too
  (the print host no longer carries its own private copies).

- **Default surface now matches upstream pi 1.8.0.** A fresh `pir` declares
  exactly `read`, `bash`, `edit`, `write`; no builtin extension is enabled by
  default (`todo`, `subagent`, `mode`, `foreman`, `plan` and every other
  builtin load on demand via `-e builtin:<name>`, `settings.extensions`,
  `settings.defaultTools`, or `--tools <tool>`). The system prompt drops the
  pir-only `<rules>` bullets (literal paths, broad search, final self-check),
  the scheduler-level `background` argument is no longer injected into tool
  schemas, and the read-before-edit ledger defaults to `off` (opt in with
  `PIR_READ_BEFORE_EDIT`). Commands have no default timeout unless
  `tools.commandTimeoutMs` is set; the TUI/SDK turn cap is 1000 like the other
  hosts.
- **Retries and compaction follow pi.** A transport failure with zero provider
  retries keeps its original `RetryableTurn` verdict so the agent's own 3-step
  ladder (2/4/8 s) re-issues it; reqwest connect/DNS wording and
  "did not terminate" are classified as transient. Summarization retries use
  the same settings-driven policy on every path — manual/threshold/overflow
  compaction, `/tree` branch summaries, and print-mode compaction and
  navigation summaries — so `retry.enabled: false` means one summarizer
  attempt and the run's abort signal cancels a backoff sleep. Compaction
  now estimates with pi's `chars / 4` weight (CJK included) and a zero
  context window never triggers compaction.
- **Custom model parameters are honored.** `models.json` / `registerProvider`
  entries default `maxTokens` to 16384, reject non-positive
  `contextWindow`/`maxTokens`, and carry `samplingParams`,
  `samplingParamsByThinkingLevel` and `compat` (provider-level compat merges
  under the model's). `settings.thinkingBudgets` reaches every session and
  print request (prompt, compaction, branch summary).
- **The phone stack's finishing pass.** A positional `/phone-start` token now
  overrides an inherited `PI_PHONE_DEVICE_TOKEN` instead of being dropped
  silently; `pir-phone-server user list` lists every account instead of
  pointing at `/api/me`; the status and snapshot state carry
  `steeringMode`/`followUpMode`/`autoCompactionEnabled`/`autoRetryEnabled`, and
  the PWA exposes the queue modes, abort-retry and a background-calls page
  (the auto-compaction/auto-retry toggles no longer read "off" before the agent
  reports a value, and the service worker cache moves to v74).
  `scripts/phone_server_check.sh` now also gates `pir-builtin-phone` and
  `pir-sdk --features phone`, and `docs/phone.md` (+ zh) spells out the pi
  boundary: session data and RPC stay pi-compatible, while the `/agent` relay
  protocol is implemented only by the native pir builtin.
- **The phone PWA's chat surface catches up with the desktop client.** The
  full-page Models/Thinking pickers are gone: the model chip under the composer
  opens a searchable popover grouped by provider with the thinking-level chips
  in the same panel, and the topbar title opens a session switcher (live +
  recently saved sessions). Code fences now syntax-highlight via a
  dependency-free lexer with per-block copy buttons, tool output keeps ANSI
  colors instead of stripping them, edit diffs/read previews reuse the same
  highlighter, assistant images render, and messages get a copy action.
  Streaming repaints are throttled to ~80ms and skipped when the transcript
  signature is unchanged. The composer persists per-session drafts, no longer
  clears on a failed send, and autocomplete supports Up/Down/Tab/Enter.
  Icons moved from text glyphs to an inline SVG set, and the transcript design
  tokens now come from a single source (`shell.css`) so the light/dark ramps
  cannot drift.
  The relay now drops agent-local `sessions` frames (they carry bare ids such
  as `parent-session` and used to overwrite the device-prefixed catalog the
  moment a live session was selected), and the PWA handles the relay's
  `sessions/selected` acknowledgement so switching between devices actually
  changes the active session. Tool output keeps raw ANSI through the wire
  (display uses the colored text; copy still strips), a user-opened Thinking
  section no longer collapses on the next streamed repaint, a page renderer
  failure shows an inline error instead of leaving the previous page on
  screen, and the extension dialog now owns Escape above any open popover.
- **The phone PWA got a visual pass and a reconnect fix.** Richer dark/light
  surfaces, calmer typography, card-like tool panels, bordered/zebra tables,
  a solid composer bar with an accent send button, single-gutter sidebar, a
  dimming backdrop behind the model/session popovers, and pool children shown
  as `Session N` instead of the eight-character local id. The composer is one
  input row plus one footer row (model chip · token/context readout · Steer),
  which roughly halves its vertical footprint on a phone. Offline sessions can
  no longer blank the transcript, and the phone client now bounds both the
  relay connect and an idle read (15 s / 120 s) so a half-open tunnel socket
  reconnects instead of leaving the device offline forever.
  Hardening found by live testing: user-message image URLs are escaped before
  reaching `src`, a debounced draft save can no longer write the previous
  session's text into the newly selected session, an empty markdown parse is
  accepted instead of spinning the 80 ms repaint loop, tool output copy reads
  the output block rather than the command, session/tree/pending state resets
  on a switch, page inputs keep focus and caret across snapshot pushes, the
  model popover clamps itself to the space above the composer, and malformed
  agent payloads are ignored per field instead of aborting a frame halfway.

- **The RPC and server hosts now keep background tools alive and always answer
  a prompt.** Both hosts ran each prompt on a throw-away current-thread
  runtime without binding it to the session, so a `background: true` tool was
  cancelled the moment the prompt settled — the same bug the SDK stream path
  had. Both now call `AgentSession::set_background_runtime`. A prompt whose
  run thread or runtime could not start writes an explicit error frame
  instead of leaving the client waiting for a terminal event that was never
  going to arrive, and `compact`/`new_session`/`switch_session`/`fork`/`clone`
  flush queued session events before answering so a client never sees the next
  command's events before the previous command's reply.
- **Tearing a session down can no longer hang.** `abort`, session replacement,
  `AgentSessionRuntime::dispose` and `Agent::shutdown` now share one bounded
  `wait_until_idle_timeout`; a tool that ignores the abort signal used to
  park the host forever. A storage replacement that times out reports it and
  leaves the old session installed.
- **Image generation: oversized timeouts are validated, credentials resolve
  the same way everywhere, and aborts stay aborts.** `timeout_ms` is now
  validated against a shared one-day ceiling (`MAX_IMAGE_TIMEOUT_MS`) before
  any request is sent, and the `Instant + Duration` deadline is still checked
  arithmetically: on a platform whose `Instant` saturates, an absurd value
  would otherwise degrade into "poll forever" instead of failing. Both
  OpenRouter entry points go through the shared `resolve_image_api_key`
  chain, and the provider→env-var table is derived from
  `ai::auth::env_api_keys` (which also fixes `google-vertex` pointing at the
  wrong variable). Every adapter now reports `AiError::Aborted` for an
  aborted signal instead of a generic provider failure.
- **SDK statistics use the session's own fold.** The SDK's paged-prefix
  aggregation re-implemented the session's accounting and had drifted (it
  never recomputed `tokens.total`); both now share
  `agent_session::{add_stored_message_to_stats, add_usage_to_stats}`.
- **Resources and hot paths**
  - A live external overlay no longer pins the event loop at the 16 ms active
    cadence: it contributes its own 250 ms deadline to the wait, and the theme
    snapshot handed to native factories is cached by
    `(theme name, Theme::generation())` instead of being rebuilt every tick.
  - The todo overlay tracks a per-session `revision` instead of fingerprinting
    the whole state twice per tick.
  - Session-context pushes compute the base credential env-name set once
    instead of rebuilding it from `env_api_keys::all()` on every push. (A
    `(mtime, size)` content-read cache was tried and reverted: it hides a
    same-length rewrite that restores the timestamp, which the P3-新-2
    guarantee exists to catch.)
  - Session-event interest is an atomic bitmask on the handlers, so the append
    path no longer takes a global lock and `retain`s it.
  - SDK tool-update dedupe hashes `(tool_call_id, partial)` straight into two
    `DefaultHasher`s instead of formatting a large string per update.
  - `RenderScheduler` gained `forget`/`clear`/`slot_len`; a removed widget,
    a replaced footer/header, and a session reset now retire their slots
    instead of leaving one dead key per registration generation.
  - The overlay's line cache compares fingerprints instead of cloning the
    full line vector twice per refresh.
  - Journal temp files carry a process-wide sequence number, so two atomic
    writes in the same millisecond can no longer collide.
  - `home_dir` has one implementation in `pir_ai_types::paths`.
- **Structure: seven oversized modules were split behind unchanged public
  paths** (facade file + same-named directory + glob re-export), as mechanical
  moves with no behavior change: `agent_session/prompt_loop.rs` (4018 →
  3327 + `ephemeral`/`recovery`/`pending`/`projection`/`admission`),
  `pir-tui/src/editor.rs` (4262 → 3642 + `word`/`wrap`),
  `plugins/host.rs` (4073 → 2872 + `dialogs`/`terminal_input`/`dispatch`/
  `registry`), `plugins/codemode.rs` (4491 → 3946 + `output`/`source`/
  `events`), `sdk/agent.rs` (2751 → 2475 + `stream`/`stats`),
  `agent_session/plugin_services.rs` (4343 → 3529 + `native`), and
  `coding_agent/package_manager.rs` (4832 → 4506 + `version`).

- **Whole-workspace review: eleven defects fixed, each pinned by a test.**
  An independent read-only audit of every crate (engine, TUI, durable
  storage, JS runtime, provider layer) found the items below; every fix is
  covered by a regression that was verified to fail before it.
  - **A whitespace-only composer crashed the TUI on Enter.** `trim_in_place`
    derived `start` from the original length but `end` from the trimmed tail,
    so `"   "` gave `start = len, end = 0`; the old order truncated to `end`
    (emptying the buffer) and then ran `drain(..start)` on the empty string,
    panicking with "range end index out of range". The bounds are computed
    first now, and an all-whitespace input returns empty.
  - **A script could make the JS host allocate gigabytes outside the QuickJS
    heap cap.** `options.outputLength` (SHAKE XOF) accepted up to 2^32-1 and
    `randomBytes(n)` up to 2^31-1, both reaching `vec![0u8; n]` on the RUST
    heap where the 128 MiB engine cap does not apply. A shared
    `MAX_HOST_BUFFER_BYTES` (64 MiB) now bounds every crypto host allocation,
    in both the typed and the JSON entry points. The same class of bug in
    `zlib`: a caller `maxOutputLength` REPLACED the 32 MiB decompression
    budget instead of being clamped to it, so `inflateSync(bomb, {
    maxOutputLength: 1e15 })` expanded a small bomb into host OOM. The
    effective limit is now the smaller of the two.
  - **The extension bytecode cache could load planted bytes as bytecode.**
    Cache hits went straight to `unsafe Module::load` on whatever the
    extension-writable cache directory contained; the SAFETY comment claimed
    a validation that only the embedded-shim path performed. Every cache file
    now carries its own envelope (magic + format + length + SHA-256) and a
    hit is only accepted when all four check out, so a truncated, tampered or
    foreign file is a miss (and is removed). The read is also BOUNDED
    (`take`/metadata) instead of `fs::read`-ing a multi-GiB file before the
    16 MiB check.
  - **`fetch()` had no deadline at all.** The client had neither a total nor
    a connect timeout and the JS payload never sent `timeoutMs`, so a host
    that accepted the socket and never answered parked a worker (and one of
    the 64 fetch slots) forever. A 300 s default total deadline is applied
    when the caller states none, plus a 30 s connect timeout.
  - **`AWS_ACCESS_KEY_ID` was treated as a Bedrock API key.** It sat in the
    generic `env_api_keys::BEDROCK` list, so `ApiKeyAuth::resolve` handed it
    to the adapter as `options.api_key` and Bedrock sent `Authorization:
    Bearer <access-key-id>` instead of signing with SigV4 — the real
    credential chain (which also needs `AWS_SECRET_ACCESS_KEY`) never ran.
    Only the bearer token is a generic Bedrock credential now.
  - **Image/classifier POSTs retried twice by default.** The adapters
    documented "no automatic retries" (each generation bills and creates a
    resource) but left `max_retries = None`, inheriting the provider client's
    `DEFAULT_PROVIDER_MAX_RETRIES = 2`; a 503 or a dropped connection after
    acceptance resubmitted the generation up to two more times. The
    image/classifier seam now defaults to zero.
  - **A zero-byte writer lock locked a session out permanently.** `acquire_at`
    created the lock with `create_new` and then ignored the body write's
    result, so a full disk left an unparseable lock that
    `parse_lock_owner` classifies `Live` — never reclaimable. Publishing is
    all-or-nothing: a failed body write removes the file and reports "no
    lock".
  - **A torn sidecar tail could make a durable store unopenable.** A crashed
    write leaves an unterminated fragment that read-only recovery skips;
    appending the next record straight onto it fused both into one
    unparseable line. (Terminating the fragment with `
` is no better: it
    becomes a COMPLETE unparseable line, which recovery reports as
    corruption.) `append_file` now truncates back to the last newline before
    appending — on an append handle that carries only `FILE_APPEND_DATA` on
    Windows, so the repair reopens for writing and only a store that was
    already torn pays the extra open.
  - **Fork ancestry walks could spin forever holding the storage lock.**
    Nothing rejects a conversation whose `parent` names itself, but every
    read that materializes history walked `parent` in a bare loop — memory
    (three walks), SQLite (four) and the JSONL delegate. Each now stops at
    the first repeated conversation.
  - **A transient `metadata()` error poisoned a healthy durable store.**
    `open` and `commit` folded every stat failure to `0`; the next integrity
    check then read the real length and reported "changed externally",
    poisoning an instance that had written nothing. `NotFound` still maps to
    0 (an external delete IS an integrity change); any other error is
    propagated.
  - **TUI thread/correctness fixes.** `WorkerCommandSender::send` used
    `blocking_send` when the queue was full, but the loop runs inside
    `Runtime::block_on`, where Tokio's blocking-send PANICS ("Cannot block the
    current thread from within a runtime") — it is a `try_send` retry now.
    OSC 9;4 progress was written to `stdout()` directly from the UI thread
    (bypassing the writer queue and its stdout lock; it goes through
    `Terminal::write_owned`). Clipboard WRITES ran synchronously on the event
    loop (native lock, then a child process waiting up to 5 s), and the
    copy-on-select path even held the alt-screen mutex across that wait; both
    now hand the text to a side thread and report the outcome as a notice.
    A new session's transcript also syncs its parent directory, like the
    rewrite path already did.

- **Review round two: the same fixes, deduplicated.** Re-reading round one
  turned up two helpers written *next to* an existing correct implementation,
  and two defects the round-one work left open. Reuse first:
  - **`append_file` reuses `truncate_torn_tail`** instead of carrying its own
    back-scan (`complete_prefix_len`). Both answered "where does the last
    complete line end?"; the shared one also scans in a fixed-size chunk
    buffer and already owns the reopen-for-write that an append handle needs
    on Windows.
  - **`/copy` logic went back to `slash.rs`.** `actions.rs` had re-derived the
    four transcript strings from the raw text and a count, duplicating
    `CopyOutcome`. The enum now owns its notice (`CopyOutcome::notice`), and
    the action layer only supplies the clipboard sink.
  - **The seven fork-ancestry cycle guards are one `Ancestry`.** `memory`
    (three walks) and `sqlite` (four) each had their own `HashSet::insert`
    loop; `Ancestry::first_repeat` is the single implementation, and the
    SQLite walks — previously untested — got the same cycle regression.
  - **[HIGH] A clipboard failure no longer discards queued steering.**
    `WorkerEvent::Error` ends the run state, which CLEARS `pending_steering`
    and `pending_follow_up`: a failed copy would silently drop text the user
    had already queued. The report goes out as `WorkerEvent::Status`, which
    only appends a notice. The trade-off is that the failure renders with the
    neutral Status kind rather than Warning; adding a `Notice(kind, text)`
    event variant would touch 22 match sites, so it is recorded here instead.
    `copy_active_selection` (mouse gesture) now shares the same off-thread
    delivery helper rather than blocking the loop for up to 5 s itself.
  - **`transport` honours `NO_PROXY`.** The provider client built its proxy
    with `Proxy::all(url)` and silently dropped the environment exclusion
    list; it now passes `.no_proxy(reqwest::NoProxy::from_env())`, matching
    the other client in the same file.
  - **Five OAuth error paths route their body through
    `redact_oauth_body_text`.** Radius discovery + `oauth_error`, Kimi
    Coding, Meta and GitHub Copilot (models body and policy 429) used to
    embed the raw response body, which can carry an access token, a code or a
    refresh token into a log or a UI error.
  - **The phone server's subscriber gauge stops over-counting.**
    `broadcast_to` reports `(delivered, evicted)`; the two callers that keep
    the session alive now subtract `evicted`, and the session-removal caller
    is documented as exempt (it drops the counter wholesale). The non-Unix
    permission downgrade in `store.rs` now warns once instead of silently
    leaving a token file world-readable.
  - **The crypto shims reject an over-budget size before crossing into
    Rust.** `crypto_shim.js.txt` now carries the same 64 MiB
    `PIR_MAX_HOST_BUFFER_BYTES` as the host, in `pirParseHashOutputLength`,
    `pirOneShotOutputLength` and `randomBytes`, so `randomBytes(256 MiB)`
    raises `ERR_OUT_OF_RANGE` naming the limit instead of the generic
    `EINVAL` the Rust guard produced. Both embedded layers were regenerated
    and the deflate GOLDEN table updated; `node:crypto` is also served from
    its AOT bytecode blob, so `pir-gen-bytecode` had to run too — editing the
    JS source alone is silently ignored.

- **Review round three: the remaining backlog, re-checked before it was built.**
  Of the eleven items round two deferred, six turned out to be false positives
  or already-correct behaviour, and one (the MCP `Debug` derives) was real but
  in a different place than expected. Six defects were fixed; each has a
  regression that was verified to fail before the fix.
  - **Image models ignored a stored OAuth credential.** `resolve_image_api_key`
    read only the api-key shape (`resolve_provider_auth`, which maps a
    non-`ApiKey` credential to `None`) and its throwaway provider never
    implemented `oauth_flow()`. So `pir auth login openai` left every image
    request reporting "No API key for provider", while `docs/providers.md`
    promises "stored OAuth before a stored API key" for every request. The
    image path now mirrors the text path: a stored OAuth entry is refreshed
    through the provider's flow and turned into a request credential first, and
    only then does the api-key/env chain run. The flow comes from the registry's
    own `oauth_flow_for`, so there is no second list of image-capable OAuth
    providers.
  - **The restore guard painted queued frames onto the restored main screen.**
    `TerminalRestoreGuard` is a local declared after `app`, so on an early `?`
    return or a panic unwind it drops FIRST — leaving the alternate screen —
    and `Terminal::drop` only runs afterwards, where it merely sets the writer's
    `closed` flag. The still-running writer thread then drained its queue onto
    the main screen. The happy path never showed this because
    `cleanup_terminal_surface` calls `TuiCore::stop` (flush → cursor → close)
    before leaving the alternate screen. The guard now holds the frame writer
    and runs that same drain before restoring.
  - **Three agent-dir locks were reclaimed on age alone.** The auth, trust and
    settings/models locks all said "its owner process died" while only
    comparing mtime (30 s / 10 s / 10 s), so a process that held one while
    doing something slow had it deleted and two writers interleaved. Every one
    of those tokens already starts with the owner's pid; one shared predicate
    (`config::settings::lock_is_reclaimable`) now requires both the age window
    and a provably gone pid, through the existing `process_probe`. A body
    without a readable pid (an older build's format) keeps the age-only answer
    so legacy locks are not stranded.
  - **A custom provider claimed `OPENAI_API_KEY`.** The `else` arm of
    `build_provider_from_model_refs` serves every id the built-in table does not
    list (custom entries, `models.json`, dynamic registration) and advertised
    `OPENAI_API_KEY` as its env source — so an ambient OpenAI key, exported for
    the real provider or inherited from CI, was accepted as that endpoint's
    credential and sent to it. The name is now derived from the provider id
    (`ACME_GATEWAY_API_KEY`), the convention `CatalogProviderEntry::env_keys`
    already uses.
  - **Streaming zlib sessions leaked without bound.** `SESSIONS` is a
    process-global table with no cap and no generation tag. The JS shim closes a
    session only from `destroy()`/`close()`/`reset()`, and QuickJS has no
    finalizer, so `const s = zlib.createInflate(); s.write(chunk);` and a dropped
    handle left a decoder plus up to 64 KiB of buffered input resident forever;
    `/reload` reclaimed nothing. Sessions now carry the opening generation, the
    table is capped at 256 (`EMFILE`, like the fs/sqlite handle caps), and
    `release_host_generation` reclaims a torn-down runtime's sessions.
  - **MCP OAuth payloads printed live credentials through `{:?}`.**
    `OAuthTokens`, `OAuthClientInformation`, `McpOAuthState`, `McpOAuthSettings`,
    `McpOAuthConfig` and `ProviderAuth` derived `Debug` while holding the
    access/refresh/id token, the client secret, the PKCE verifier and the OAuth
    state nonce — and those types reach `{:?}` on failure paths. Each now has a
    manual redacting impl, matching what `OAuthCredential` and `ApiKeyCredential`
    already do in `ai::auth`.
  - **Documented `NO_PROXY`.** Round two made the provider client honour it but
    `docs/environment-variables.md` only listed `HTTPS_PROXY`/`HTTP_PROXY`.

- **Review round four: the lock story, finished.** Round three gave the three
  agent-dir lock stores a pid-liveness check but left two halves undone, and the
  MCP OAuth locks had never been touched at all.
  - **A takeover could delete a lock that had just been re-published.** All
    three stores decided "stale" and then called `remove_file` with nothing in
    between, so a peer that reclaimed the same lock in that window had its fresh
    lock deleted, leaving both writers believing they held it. The stores now
    call one atomic step, `reclaim_if_owner_is_gone`, which re-reads the body and
    only unlinks when it is byte-for-byte unchanged — the same
    read/decide/reread/remove shape as `pir-session`'s
    `reclaim_provably_dead_session_lock` (only the token FORMAT differs, so the
    parser is the one part not shared). A test hooks the exact window between
    decision and unlink and asserts the peer's lock survives.
  - **The auth store's sync and async lock loops were the same 35 lines twice.**
    They differed in exactly one line each (`std::thread::sleep` vs
    `tokio::time::sleep(..).await`). The waiting has to stay separate — a sync
    caller must not await and an async caller must not block its worker thread —
    so the split is a `LockStep` decision (`Acquired`/`Retry`/`Wait`/`Fatal`)
    that each loop drives with its own sleep. Everything worth getting right
    once now lives there: the atomic stale takeover, the timeout wording, the
    transient-retry cap.
  - **An MCP OAuth lock was reclaimed on age alone.** `acquire_lock` compared
    the lock directory's mtime and never read the `owner` marker it writes, so a
    second process could tombstone a healthy lock while the first refresh was
    still in flight. That is why `REFRESH_LOCK_STALE` had been stretched past
    the HTTP timeout, and why the sign-in lock passes `timeout + 60s` — a longer
    window was the only defence. The marker's first field is the owner pid, so
    the decision now needs the age AND a provably gone owner, and the owner is
    re-read before the rename so a lock re-published in that window is not moved
    into the tombstone. These locks had no test coverage at all; two now pin the
    owner decision and the age/owner combination.
  - **The image credential test seam follows the naming convention.**
    `resolve_image_api_key_with_storage` is now
    `resolve_image_api_key_for_test` with `#[doc(hidden)]`, like the other
    `_for_test` seams in `ai/`.

- **SDK: a streaming prompt no longer strands background work, and every
  stream terminates as documented.** Five lifecycle bugs in the embeddable
  facade:
  - `prompt_stream` ran each prompt on a throw-away runtime, so a
    `background: true` tool call was cancelled when the prompt settled (the
    non-streaming `prompt` path already used the long-lived worker). Detached
    calls are now spawned on that worker via
    `AgentSession::set_background_runtime`, so their `BackgroundToolEnd` and
    persisted `backgroundToolResult` still arrive after `AgentSettled`.
  - The busiest rejection path called `tokio::spawn` from a synchronous API,
    panicking when an embedder called `prompt_stream` (or hit the busy
    rejection) with no runtime on the thread. The terminal pair is now also
    deliverable from a plain thread.
  - A failed agent-thread/runtime spawn, or a panicking run, could end a
    stream without its terminal events. A witnessed terminal path now sends
    `PromptRejected`/`AgentOutcome` + `AgentSettled` exactly once on every
    exit, including panic unwinds.
  - `AgentSessionRuntime::dispose` waited unboundedly for an aborted run. The
    settle wait now shares `shutdown`'s 2 s budget, still tears extensions
    down, then reports the timeout.
  - The stream's event channel could stay open past `AgentSettled` when a
    detached tool kept the loop's event handler (and thus a `Sender`) alive;
    the handler now holds a weak sender and the run detaches its sink before
    the terminal sends, so `StreamExt::collect()` always terminates and the
    last event is always the terminal one. Docs now state that dropping a
    `prompt` future does not cancel the run, and that `reset` rejects
    `SessionMode::None` agents.
- **An idle TUI session no longer repaints at 60 fps.** Stale deferred block
  ids are pruned when their block disappears from the frame, and the writer's
  drop-keyframe recovery consumes the epoch its own enqueue produced, so a
  quiet session stops rebuilding the same frame. Live external overlays
  (plan/foreman/subagent/todo) now rebuild their cached frame at the 4 Hz live
  cadence instead of once per 16 ms active tick, and a paged `LoadOlder`
  request can no longer be dropped while its loading latch is set. Together
  these remove the self-sustaining idle loops that kept one CPU core busy
  overnight. A native custom renderer that panics now fails its own job
  instead of killing the render worker (which used to leave its slot busy and
  the loop re-issuing the job).
- **Docs: the handbook now covers the runtime internals, builtin contracts and
  settings details it used to link out for.** `docs/extensions.md` +
  `docs/zh/extensions.md` gained a "Runtime internals" chapter (native value
  bridge, Rust Node builtins, AOT shim bytecode, disk bytecode cache, module
  resolution and sandbox roots, timing phases, dispatch budgets, heap-cap
  behavior, queue bounds, `node:v8` diagnostics); `docs/builtins.md` +
  `docs/zh/builtins.md` gained the `todo` status machine and replay contract,
  `memory` policy keys, `context-mode` execution limits and a `tool-repair`
  configuration section; `docs/settings.md` (+ zh) spells out the retention /
  compaction / retry / terminal / images fields and the `efficient` prompt-rule
  change; `docs/providers.md` (+ zh) adds the `compat` knob list and virtual
  model registration fields. Every fact is checked against the current code.
- **Docs: the archive is gone and the handbook links only to pages it ships.**
  `docs/archive/` and `docs/zh/archive/` (63 tracked files of plans, audits and
  superseded specs) were deleted. Every live page, root file, test comment and
  site data comment that pointed there was rewritten to point at the shipped
  page or in-tree source instead (the `Upstream sync (pi v1.8.0)` changelog
  section, `docs/builtins.md`, `clients/pi-phone-pwa/PROTOCOL.md` →
  `docs/remote.md`, `scripts/which_harness.sh`).
  The catalog count that had drifted in five files (1,775 vs the pinned 1,780
  in `tests/suites/ai_catalog_full_w10.rs`) is now 1,780 in `README.md`,
  `docs/providers.md`, `docs/zh/providers.md`, `MAPPING.md` and the site
  fallback; `python -I scripts/check_docs.py` is clean.
- **Plan mode submits a decision-ready panel and a blocked, not-failed, tool
  call.** A new plan submission now opens the plan approval panel
  immediately (`plan_panel_open` bus channel → `builtin:plan`, skipped without
  a UI, once per approval id) instead of only posting a warning; the panel's
  `a`/`d`/`r` keys decide it in place. Gate-blocked calls (pending
  `submit_plan`, a direct mutation in plan/foreman mode, a pending worker
  delegation) carry `blocked` through `ToolResult`, the event JSON,
  `WorkerEvent` and the transcript, and render on a new amber `toolBlockedBg`
  theme token with a `· blocked` call suffix and a collapsed one-line summary
  (`ToolPhase::Blocked`) rather than the red error box; the system theme
  family maps `toolBlockedBg` to yellow and the token is optional for custom
  themes. The submit block reason was shortened to point at the plan panel
  while keeping the stop-and-wait instruction.
- **Foreman mode is visible and self-explaining in the TUI.** `/mode foreman`
  now shows what each worker is doing and what the run cost, makes the
  approval/verification path actionable from one place, and ends with a
  delivery report. The subagent activity board publishes its runs on a
  `subagents_progress` bus channel (with per-run input/output/cache tokens and
  cost); the foreman band adds `workers 1 running · 2 done` and `84k tok`
  segments and the `ctrl+shift+m` panel gains an `Action needed:` /
  `No action needed` banner, a `Workers:` section (one row per worker with
  state, elapsed, turns, tokens and latest line), a `Usage:` line splitting
  main vs worker tokens with cache hit, turns, cost and context percentage,
  and a `Last delivery:` pointer. `r` in the panel now denies with feedback for
  worker delegations as well as plans (same `Deny … with feedback…` row in
  `/approvals`), and the denial follow-up carries a `User feedback:` block. A
  foreman run that settles Verified or Unverified emits one delivery report per
  (worker generation, verdict) (`FOREMAN REPORT · VERIFIED|UNVERIFIED`, changed files,
  reviewer verdict/evidence, checks, worktree outcomes, worker/main/total
  usage, reason and next step), kept for `/foreman report` and journaled; the
  main agent's own usage is booked from `message_end` only while a mode or
  contract governs the session. Gate notices (`foreman_gate`,
  `verification_gate`, `foreman_report`) render through native message
  renderers as titled wrapped cards instead of `[customType]` JSON dumps. A
  bare `/foreman` opens the panel when a UI is attached, and `/mode foreman`
  points at `ctrl+shift+m`.
- **Hardening pass across the audit: lifecycle, compaction, JS shims and the
  vendored JIT.** A full pass over the issue list fixed the remaining
  correctness and robustness findings. Session-level fixes: `RpcClient::close`
  now closes its event receiver; paged compaction keeps evidence blocks across
  rounds; `set_session_file` drops the paged state; startup state appends are
  atomic and roll back on failure; overflow recovery persists its omission on
  every exit path. Agent fixes: scheduler failures keep the original
  arguments; degenerate turn endings run the normal finish path; nested tool
  calls book per-call usage; the subagent budget no longer double-counts.
  Extension/JS fixes: chord `prepareAll` runs under a deadline; stream
  predicates give `every` its own falsy flag; `pipeThrough` settles on an
  upstream rejection; durable `runCommand` settles after a timeout kill;
  `write` rejections surface from `readline`; `url` form encoding leaves `*`
  alone; abort listeners are removed on every settled path; the CodeMode shim
  detaches its run on failure; and `__pir_host.getExecutablePath` is
  registered. Vendored JIT (`quickjs-jit-core`): strings/atoms decode
  WTF-8/CESU-8 at the boundary instead of assuming UTF-8; `ALL_PREDEFS`
  covers every predefined atom; context owners release atomically under
  `parallel`; class finalizer/trace callbacks cannot unwind into QuickJS;
  failed C-string conversions drain their pending exception; `WithFuture`
  drains parked contexts before `Pending`; a rejected JIT detach still drops
  the backend; and builtin/native loaders allow repeated loads. Vendored JIT
  (`quickjs-jit-runtime`): guarded property lowering validates own-data
  observations; the generic CALL bridge clears the result output slot before
  operand cleanup can throw; direct scalar calls reject branching bodies;
  Tier-2 diagnostics are scoped per runtime; `element_layout` validates field
  bounds and class ids; the baseline duplicate release honors stress GC; and
  the verifier checks the last reachable instruction for the tail terminator.
- **`PIR_EXT_SHIM_SRC` works again (and now covers the prelude).** The
  development switch resolved shims from `crates/pir-core/src/extensions/api/js/`,
  the pre-split location; after the runtime moved to `pir-js-runtime` the path
  no longer existed, so every lookup silently fell back to the embedded blob.
  `tools/node-suite` runs with the switch on by default, which meant its
  "source-shim" runs were really embedded runs. The override now reads
  `crates/pir-js-runtime/assets/js/`, and the prelude plus the assembled
  globals bundle (`abort_global`, `fetch_global`, …) read through it too —
  they used `Shim::source()` directly, so editing those files never affected a
  running binary even before the move. `dev_shim_source_override_resolves_every_shim_on_disk`
  pins every shim's on-disk path and the unset-variable byte identity.
- **CI: the dhat heap-profiling tests no longer share `zz_merged_8`.** The
  merged harness 8 installed a `dhat::Alloc` global allocator at its crate
  root, so every ordinary test in that binary allocated through dhat's
  process-wide spin lock (`mintex::Mutex`). On Windows, libtest's process exit
  tears down FLS/TLS values while a test thread can still hold that lock;
  `ExitProcess` kills the worker, the lock is never released, and the main
  thread spins forever in `dhat::Alloc::dealloc`. The test prints `ok`, nextest
  reports `TIMEOUT [360s]`, and the release `publish`/`build` jobs are skipped
  (v0.3.5-rc.4 shard 8 timed out on
  `pi_phone_default_disabled::explicit_cli_extension_wins_over_the_default_policy`;
  v0.3.5-rc.2 hit `g_tools::tool_exposure_virtual_models`). The six ignored
  dhat tests now live in a dedicated `zz_merged_dhat` test target whose root
  installs the allocator, `zz_merged_8` no longer declares it, and
  `scripts/gen_merged_tests.ps1`, `Cargo.toml`, the CI target fallback, and the
  harness tooling know about the extra target.
- **Structure: the nine >5,000-line source files are now module trees.**
  `pir-tui/src/terminal.rs` (34.5k), `pir-core/src/plugins/builtin/mode/mod.rs`
  (7.9k), `pir-core/src/coding_agent/print.rs` (7.8k),
  `pir-session/src/session_manager/mod.rs` (7.7k), `pir-tui/src/messages.rs`
  (5.8k), `pir-core/src/plugins/builtin/mcp.rs` (5.7k),
  `pir-tui/src/core.rs` (5.5k), `pir-core/src/agent/agent_loop.rs` (5.5k) and
  `pir-tui/src/altscreen_search.rs` (5.3k) each keep their historical path as a
  facade of types/consts/imports plus `pub use <child>::*`, with the impl blocks
  and free functions in a same-named directory (`use super::*` in every child).
  No `crates/*/src` file is above 5,000 lines any more. Pure moves and
  visibility adjustments: no behavioural change, no public path change, and the
  `session` / `print` feature gates follow their items into the children.

## 0.3.5-rc.4 (2026-12-17)

Image UX: generation got a one-line path and a CLI command; pasted images
became `[image #N]` chips instead of temp-file paths, and the user's own
images finally render in the transcript. Also fixes five defects the new
tests exposed: an OpenRouter endpoint resolving the wrong credential, an
abort flattened into a non-retryable failure, `AssistantImages` missing
from the SDK surface, a duplicated render of an attached message, and a
CLI module gated on the wrong feature.

### Images: one-line generation, chips instead of paths

The image surface was the least ergonomic part of the product: generating one
required assembling a base-url/protocol/model/key tuple by hand, there was no
command for it, and pasting a screenshot put a UUID temp path into the composer
and the transcript while the user's own image never rendered at all.

- **`pir image`** — `models` lists every catalog image model with `key: yes` /
  `key: no` (the fastest way to see why a run would fail); `generate` writes the
  file and prints its path. `--dry-run` prints the resolved endpoint without
  sending a request. The output extension follows the returned MIME type, so a
  JPEG is no longer written to a `.png` name, and `--n > 1` writes
  `stem-1.ext`, `stem-2.ext` instead of overwriting one file.
- **`sdk::generate(prompt)`** — one line for the common case. Model selection
  is `PIR_IMAGE_MODEL=provider/id`, else the first shipped default whose
  credential resolves (`openai`, then `google`), else an authentication error
  naming the variables to set. `ImageEndpoint::openai()` / `::google()` are the
  presets behind that path. Nothing is written to disk: the SDK returns bytes
  and the caller decides.
- **`sdk::generate_many(endpoint, prompt, n)`** returns every billed image.
  `generate_image` used to keep the first block of an `n > 1` response and drop
  the rest; it now refuses that result and names `generate_many` instead.
- **Fixed: an OpenRouter endpoint resolved the wrong credential.**
  `ImageEndpoint::new` mapped both OpenRouter protocols onto the `openai`
  provider, so an endpoint without an explicit key read `OPENAI_API_KEY` and
  ignored `OPENROUTER_API_KEY`.
- **Fixed: an abort was reported as a non-retryable failure.** The dispatcher
  reports aborts in-band (`stop_reason: Aborted`); the SDK entry points now
  surface `AiError::Aborted` instead of flattening it into `NonRetryable`.
- **`pir::sdk::AssistantImages` is exported.** `generate_images` was re-exported
  without its return type, so an embedder could call it but not name the result.
- **Pasted images are `[image #1]` chips.** The clipboard path used to insert
  `@"<temp>/pi-clipboard-<uuid>.png"` into the composer — an unreadable temp
  path the user had to carry around. The chip is a paste-registry marker: it is
  atomic for cursor movement and backspace, undo restores it, and it expands to
  the same `@"…"` reference on submit, so the worker's expansion path is
  unchanged. A copied image *file* takes the same route instead of inserting a
  bare path the model read as literal text.
- **Your own images render, and paths stop leaking into the transcript.** A
  submitted image shows its preview rows under the user bubble; a `/resume`
  replay rebuilds them from the session's image blocks (`ChatEntry::User` used
  to drop image blocks entirely). Both the filter-namespace
  `@"<temp>/pi-clipboard-….png"` reference and the model-facing
  `<file name="…"></file>` marker fold to `[image <stem>]` **for display only** —
  the text sent to the model and the session file are untouched. The same
  folding makes the `entry_appended` dedupe compare two equal strings: the
  optimistic bubble and the expanded echo used to differ, so an attached image
  could render twice.
- **`/image` with no argument** previews the newest image the composer holds,
  which is the "check it before sending" step after a paste.

### Normal mode overhaul

Normal is the default entry point and was the least usable surface: nothing
persistent was visible (lane, `--check`, approvals, todos all hidden), the
editor was always three rows, queue text was clipped at 80 columns, Ctrl+C
dropped queued messages, `/clear` was mislabeled, `/approvals` defaulted its
cursor to Approve, and the extension select dialog overflowed a short terminal.

- **Session band (normal mode)**: a lightweight row above the footer shows the
  approved plan's `x/y steps`, verification checks (one segment — an approved
  plan's acceptance commands read `1 check (plan)`, a `--check` floor
  `1 check (flag)`), pending approvals, todo counts, a medium/large lane, and
  the running tool. Segments drop out when the terminal is narrow and the row
  clears when empty; the hint names `ctrl+shift+m`, or `ctrl+shift+n` while an
  approved plan is still executing (the checklist lives in the plan panel).
  Todo counts arrive over the new `todos_progress` bus channel; running tool
  state comes from `tool_execution_start`/`_end` (nested calls ignored). The
  mode band (foreman/plan) carries the same todo counts, so a checklist
  recorded in one mode does not vanish on `/mode normal`.
- **Session panel + decisions**: `ctrl+shift+m` opens the session panel in
  normal mode; its approval queue is decidable in place (`j`/`k`, `a`, `d`, and
  `r` for a plan denial with editor feedback). The foreman/plan panels gained
  the same selection marker.
- **Editor height scales with the terminal**: 15% clamped to 3..=8 rows
  (24→3, 40→6, 60+→8).
- **`/approvals` safe default**: `Cancel (Esc)` is the first row (Enter used to
  approve a delegation); plans add `Deny … with feedback…`, which opens the
  editor first and delivers the text to the model; worker rows name the
  directory the delegation will run in.
- **Input fixes**: queued-message lines follow the terminal width instead of a
  hard 80-column cap; Ctrl+C aborts like Esc and restores queued
  steering/follow-up text; `/clear` is documented and worded as "start a new
  session (same as /new)" and both `/new`/`/clear` warn before aborting a
  streaming run.
- **Tool output pager (`alt+o`, `ctrl+shift+o`)**: pages the most recent
  finished tool call in the editor slot (`↑/↓`, PgUp/PgDn, `g`/`G`, Esc), while
  Ctrl+O keeps its expand-everything meaning.
- **Discoverability**: `/help` now lists the live builtin, native
  (`/plan`, `/check`, `/todos`, …) and extension commands instead of a
  hardcoded string that omitted every plugin command; `/hotkeys` resolves all
  rows through the live keybindings and adds ctrl+x, ctrl+shift+s, dequeue,
  alt+o and the thinking toggle; `/mode --json` prints the mode registry as
  JSON and `mode_usage` no longer repeats `normal`.
- **`/check`**: inspect, replace or clear the declared verification command
  (`/check`, `/check set <cmd>`, `/check clear`). It persists to
  `<session>.checks.json`, refuses commands that can never fail, and `/check
  clear` retires a `--check` floor's contract (journaled as
  `contract_cancelled`) instead of leaving the file to re-arm on restart.
- **`/plan clear --force`**: abandons an executing plan's contract (journaled
  `contract_cancelled`, phase idle) while keeping the sidecar for audit. Plain
  `/plan clear` still refuses a running plan but now names the `--force` exit.
- **Extension select windows itself**: a long option list is cut around the
  cursor with `… N more` rows to the dock's row budget instead of pushing the
  dialog's own border and hint off screen; the render memo keys on the window
  so a resize re-windows.

### Build

- **SDK builds compile no C**: `pir-js-runtime`'s `rusqlite` (bundled SQLite)
  and `zstd` dependencies are now optional, behind new `sqlite` / `zstd`
  features that `js-engine` enables. A `--no-default-features --features sdk`
  build no longer compiles the SQLite amalgamation or zstd C sources. The
  default (`full`) profile is unchanged.
- **LLVM-only C toolchain**: the GNU target's C compiler is pinned to
  `clang`/`llvm-ar` in `.cargo/config.toml`; gcc is no longer required.

### Plan mode usability

- **Plan panel**: renders the plan prose (wrapped) before the checklist, scrolls
  with arrows/`PgUp`/`PgDn`/`g`/`G` while keeping the key hint on the last row,
  and decides an approval in place with `a` (approve), `d` (deny) and `r`
  (pre-fill a deny with feedback). The panel is bounded to one screenful
  instead of pushing the transcript off-screen, and the budget excludes the
  dock's footer/widget rows so the panel header is not clipped on a real
  terminal.
- **Fewer steps**: `alt+m` toggles plan mode from any mode; `/plan approve [id]`
  and `/plan deny [id] [feedback]` are typed equivalents of the panel keys; the
  plan submission notice names the panel and the commands instead of only
  `/approvals`.
- **Real progress**: a new `plan_step` tool writes checklist status back to
  `<session>.plan.json` (and the foreman journal), so the band's `x/y steps`
  follows the executing run instead of freezing at submission. The tool is
  unioned into the active set from the mode's contract — a default-inactive
  tool a mode requires used to be absent from the run's callable set.
- **Plan quality**: `submit_plan` now rejects an empty or duplicate checklist
  and the prompt requires deliverable-sized, distinct steps.
- **Honest errors**: an unreadable plan sidecar is reported in the panel and
  `/plan status` rather than shown as "no plan"; `/plan clear` withdraws a
  still-pending approval before deleting the file; a host without the mode
  approval gate no longer tells the model its plan was queued; `/plan
  approve`/`deny` confirm the journal recorded the decision instead of
  reporting success for a fire-and-forget event no subscriber applied.
- **Status spelling**: the plan sidecar serializes `in_progress` (the tool
  schema's spelling) instead of serde's folded `inprogress`, so the panel's
  glyph lookup sees the state `plan_step` just wrote.

## 0.3.5-rc.3 (2026-12-14)

Republish of `0.3.5-rc.2` under a fresh version so the release workflow can
upload GitHub Release assets cleanly: repeated tag re-creations for the same
version had exhausted the asset-upload retry budget. `0.3.5-rc.2` is already on
crates.io; `0.3.5-rc.3` carries the identical code (extension actor drop
teardown fix and all CI stabilization) and lets the full release gate finish
green.

## 0.3.5-rc.2 (2026-12-14)

This release lands the post-rc.1 structure cleanup and its follow-ups: the
`pir-session` / `pir-js-runtime` extraction, SDK feature gating, the Gemini
tool-schema sanitizer fix, the phone `response` event fix, persistent SDK
background tools, and the CI/test stabilization work below.

### Fixes

- **Gemini tool-schema sanitization**: the anchor-bleed sanitizer now also
  cleans `tools[].functionDeclarations[].parametersJsonSchema`, the full
  JSON-Schema key pir's Gemini converter actually emits (the legacy
  `parameters` key is still sanitized for upstream/older shapes). A dual-key
  regression test pins both.
- **JS-runtime host seams in tests**: `extensions_runtime` and
  `sdk_agent_session_errors` now install the front-end host seams before
  constructing `ExtensionRuntime`, so `pi.exec` / `execAbort` and the session
  host ops are present under nextest's per-test processes. This matches the
  production actor path and the other suites that already register the seams.
- **Phone bridge `response` events**: added `response` back to
  `PHONE_HOST_EVENT_NAMES`; the event-name centralization had dropped it, so
  the bridge classified `response` as a terminal but never mapped it and a
  slow consumer lost it.
- **SDK background tool calls**: non-streaming `Agent::prompt` now runs on a
  persistent large-stack runtime instead of a per-prompt throw-away runtime,
  so detached `background: true` tools survive past the prompt that started
  them and still deliver `BackgroundToolEnd`.
- **Extension actor teardown on handle drop**: the actor's mailbox-close tail
  now takes the same eager teardown path as an explicit `Shutdown` (drain
  accepted commands, then `shutdown_runtime` → `release_host_resources`).
  Previously dropping the last `ExtensionHandle` only emitted
  `session_shutdown` + `invalidate()`, deferring host-resource release to
  `ExtensionRuntime::drop()`; a suspended command holding an `Rc` past the
  test body left child/worker/net handles alive, so nextest's
  process-per-test harness could hang at process exit (the TEST-7 pattern).
  A regression test pins that drop-without-shutdown releases the generation's
  host tables.
- **CI stabilization**: the RPC writer-death test now kills its output writer
  deterministically instead of racing stdin EOF; the SDK examples runner uses
  the current `sdk-testkit` feature set; `response` was registered as a
  native-only event; and `run_examples.sh` / source-hygiene gates were aligned
  with the extracted crates.

### Crate extraction

- **`pir-session`**: the append-only JSONL session tree, its projections and
  search/retention, the `memmap2` tail-page reader, and the compaction
  algorithms built on them (~21.5k lines) moved out of `pir-core` into their
  own engine-free crate. `process_probe` and `file_identity` travel with it.
  `pir-core` re-exports every module at its historical path, so no call site
  changed. The crate depends only on `pir-ai-types` (verified by the engine
  back-edge gate and `cargo tree`). Its `session` feature drops the persistence
  plane — a working in-memory `SessionManager` remains — so
  `--no-default-features` is still a runnable agent.
- `pir-ai-types` gained the shared leaves this needed: agent/session `paths`,
  `seam::{CompactionFn, CompleteFn}`, the Unicode-aware `tokens` estimators,
  the `CompactionConfig`/`CompactionResult` data types, and the `PathEntry*`
  metadata. The settings adapters that name engine types stayed in
  `agent_session/compaction_settings.rs`.
- **`compaction` is not independently switchable.** Its engine-side glue is
  2,051 lines of `impl AgentSession` with 44 compile-time references into the
  algorithm API; stubbing it would fork six files. `compaction` is therefore a
  marker alias of `session` (both on together), documented in
  `docs/crate-extraction.md`. The two *supported* profiles are full and
  `--no-default-features`.
- Release/publish order, `scripts/feature_matrix.sh`, both source-hygiene and
  unsafe gates, and the unsafe allowlist were updated for the new crate.

The Rust SDK stopped re-growing the engine. Four helpers that duplicated core
implementations line-for-line are gone, the SDK's terminal-state type is the
only one, and the surface that every embedder was hand-writing moved into the
crate: a preset for offline runs, a one-call provider path, a text-returning
`ask`, a concrete event stream, and offline test doubles behind
`sdk-testkit`.

### Structure cleanup

- `pir-core` internals now name `pir_ai_types` directly for the shared value
  types (`Message`, `Model`, `Context`, token estimators, `AiError`, `now_ms`,
  the event stream) instead of routing through the engine's historical
  `crate::ai::*` re-exports; a hygiene test keeps the old paths from creeping
  back in. The public `pir::ai::…` surface is unchanged.
- De-duplicated the local `now_ms` / `SystemTime` copies (jobs, checkpoints,
  OAuth, phone presence, session build) and the SDK's hand-built default
  session path onto the `pir-ai-types` leaf helpers.
- Split the compaction JSON wire shapes out of the 2,051-line `impl
  AgentSession` module into `agent_session/compact_wire.rs`, and the print
  host's pure background-report formatters into
  `coding_agent/print/background_reports.rs`; all historical paths still
  resolve through re-exports.
- `pir-js-runtime/src` is now covered by both source gates; its unsafe
  inventory was generated and reviewed, and the stale allowlist rows from the
  earlier extraction were removed.

### Builtins

- **One metadata owner.** `pir_builtins::KNOWN_BUILTINS` is now the only
  table carrying every builtin fact — order, default-enable, replaceable and
  host feature — and `pir-core`'s factory table reads its flags from it
  (`known_or_panic`), so the two hand-maintained 12-row copies and the
  agreement test's duplicate assertions are gone. `BuiltinCatalog` is a static
  view: the unused `install_builtin_catalog` / `BuiltinResolver` seam (and its
  `_with_catalog` loader variants) is removed. This is an RC-internal API
  shrinkage; no in-tree caller existed.
- **Dead duplicates deleted.** `mode/mod.rs` dropped ~90 lines of byte-identical
  `FOREMAN_PROMPT` / `PLAN_PROMPT` / `FOREMAN_SECTION` copies; `todo`
  returns through `engine_result(build_response(...))` and uses
  `state.visible_tasks()` / `TaskStatus::glyph()`; `phone` delegates
  `quota_visible` and its host-event table to the crate; `tool-repair`'s
  engine wrapper now embeds the crate's protocol shell instead of keeping a
  second model-id cache and a duplicate gate rule.
- **Constants and names have one source.** `context-mode`'s query caps and
  `check_query_limits` live in the crate and the three `ctx_*` validation
  sites share them; `mcp`, `codemode` and `tool-search` are non-optional
  `pir-core` dependencies so their names are re-exported, not restated; the
  26 `PluginInfo::builtin("<literal>")` sites became crate `PLUGIN_NAME`
  constants through `builtin_plugin_info`.
- **One plugin shell.** `pir_plugin_api::builtin_plugin!` generates the
  identity shell (name, struct, `new`, `Default`, `BuiltinPlugin` impl,
  factory) for the nine stateless crates, and `PluginInfo::builtin_replaceable`
  keeps the `replaceable: true` rule in one call. `format_tokens` and the
  `truncate_chars*` family are single definitions (`truncate_chars_with_marker`,
  `truncate_chars_trimmed`, `truncate_chars_with_ellipsis`), and
  `plugins/subagent/results.rs` reads its typed result row directly instead of
  re-serializing the whole transcript per status check.

Behavior is unchanged: the builtin order, default set, model-visible text and
tool names are identical; the trimmed build still compiles out exactly the same
features.

A second cleanup pass removes the remaining hand-maintained name copies:
`pir_plugin_api::builtin_names` now owns the twelve builtin names and the
catalog rows, protocol shells and core factory table all reference it. The
`active_builtin_catalog` alias and the intermediate
`run_rpc_with_tool_selection` forwarder are gone (RC-internal API shrinkage;
`run_rpc_with_options` is the single entry). `context-mode` shares one query
extractor and one source-label helper; `ctx_batch` now keeps its reply within
the advertised 16 KiB and Windows source labels compare Unicode case folds
rather than only ASCII. `tool_search` no longer holds the active-set write lock
during BM25 ranking, and parallel searches union into the lock's current value
instead of overwriting each other. Subagent parallel summaries and the live
activity board no longer serialize the whole child transcript per update. The
builtin bridge preserves a protocol plugin's "handled" decision for every event
family and carries `timed_out` from protocol errors instead of hard-coding it.

### SDK

- **Image generation is a kernel capability now, with a zero-configuration SDK
  surface.** `pir` implemented only OpenRouter's two image surfaces and nothing
  for OpenAI's native API, Imagen, or async gateways; an embedder that wanted a
  sprite pipeline had to hand-write HTTP. Two protocols are added, both
  implemented in full:
  - `openai-images` — `POST /images/generations`, the RFC 7578 multipart
    `POST /images/edits` for image inputs, and **adaptive async**: a synchronous
    rejection that says the model needs async submission (`asynchronous` /
    `async submission` / `requires async` / `异步`) is resubmitted with
    `async: true` + `response_format: "url"` and polled on
    `GET /images/generations/{task_id}`. Only a never-accepted request is
    repeated, so a successful submit is billed once. Every other provider error
    is surfaced verbatim.
  - `google-imagen` — `POST /models/{model}:predict` with the key in
    `x-goog-api-key` (not a query parameter, which is the form that ends up in
    logs), `width`/`height` mapped onto Imagen's aspect ratios, and the
    `:predictLongRunning` + `:fetchPredictOperation` path for long-running
    models. `raiFilteredReason` surfaces as the error instead of a bare
    "no image".
- **`ImagesOptions` carries the request knobs** — `width`, `height`, `size`
  (native string, sent verbatim and preferred over width×height), `n`,
  `quality`, `background`, `output_format`, `negative_prompt`, `seed` — so the
  size parameters live with the image request, not the conversation context.
- **New: `pir::sdk::{ImageEndpoint, generate_image, generate_image_with,
  GeneratedImage}`** — the path that needs no configuration at all: an
  embedder supplies base URL, protocol and model id (plus key and knobs as
  needed) and gets decoded bytes back. It reads no agent directory, no
  `models.json` and no `auth.json`. Configuration therefore has three states,
  each overriding the one before it: built-in catalog → `models.json` provider
  entry → explicit `ImageEndpoint`.
- **`models.json` can declare image models** — a provider model entry gained
  `type` (`"chat"` / `"image"` / `"classifier"`, absent = chat) and `output`
  (`["image"]`, `["text","image"]`), matching upstream's `Model.type` /
  `ImageModel.output`. The generated `models.schema.json` documents both.
- **Image credentials use the normal chain** — explicit
  `ImagesOptions::api_key`, then the stored credential / OAuth resolution, then
  the provider's environment variable (`GEMINI_API_KEY` / `GOOGLE_API_KEY` for
  Google). `ImagesOptions::api_key` still wins.
- **Catalog: OpenAI and Google image entries** — `gpt-image-1`,
  `gpt-image-1-mini`, `imagen-4.0-generate-001` and its ultra/fast siblings, so
  `--list-models` and the image registry both see them.
- *Breaking for downstream `ImageApi` matches:* the enum is exhaustive by
  design, so a new variant is a compile error until an adapter handles it.
  OpenRouter's two variants are unchanged.
- *Breaking for downstream `ImagesOptions` literals:* the struct gained nine
  fields, so a struct literal without `..Default::default()` no longer compiles.
  It derives `Default`, and the fields are all `Option`, so adding the spread
  is the whole migration.
- **De-duplicated the builder against the core.** `AgentBuilder::build`'s
  explicit-agent-dir path re-implemented the whole pi environment loader
  (settings, `models.json`, credential templates, catalog, default seeding,
  ~150 lines) and had drifted from it: it never applied the Claude Code
  compatibility layer and turned settings diagnostics into build failures.
  It now calls one loader,
  `ai::providers::load_pi_environment_in_hermetic`, and the SDK documents the
  single intentional difference (no `ANTHROPIC_*` bootstrapping for an
  explicit directory) instead of maintaining it in a second copy. The
  `has_configured_auth_in`, `default_session_dir_in` and
  `tool_name_pattern_matches` copies went the same way — the core versions
  were already `pub`.
- **`AgentOutcome` is the only terminal-state type.** The intermediate
  `LoopOutcome` struct (a third representation of `LoopResult`) is deleted;
  `prompt` and the streaming capture both construct `AgentOutcome` directly
  from the loop result.
- **`core_registry()` is built once per process** instead of on every tool
  factory call (`create_coding_tools`, `create_tool`, ...).
- **New: `AgentBuilder::hermetic()`** — `no_session()` + `no_compaction()` +
  `thinking_level(Off)` in one call, the three-call block that appeared 30+
  times in this tree. Later setters still win.
- **New: `AgentBuilder::provider(arc)` / `provider_model(arc, "id")`** — wraps
  a `Provider` you already have in the private registry and picks its first
  declared model (or the named one). A provider declaring no usable model
  fails `build()` with `SdkError::NoModel` listing what it does declare,
  instead of falling through to environment resolution.
- **New: `Agent::ask(text)`** — `prompt()` plus `message_text()`.
- **`Agent::prompt` runs on the SDK's 16 MiB worker thread**, like
  `prompt_stream` already did. The boxed future is unchanged, so constructing
  it stays cheap (the 64 KiB small-stack assertion still holds); polling no
  longer nests the session state machine on the caller's stack, which removes
  the reason every example (and embedder) needed a `run_big_stack` wrapper on
  Windows in unoptimized builds.
- **New: `EventStream`** — `prompt_stream*` now returns a concrete `Unpin`
  stream with inherent `recv()` / `try_recv()`, so consumers no longer need
  `futures_util` (it still implements `Stream`, so `.next()` keeps working).
- **New: `SdkEvent::kind()` / `text_delta()` / `is_thinking()` /
  `is_terminal()`** — the stable wire name and the common projections, for
  consumers that do not want a 34-arm `match`.
- **New: `pir::sdk::testing` behind `sdk-testkit`** — `ScriptedProvider`,
  `AbortableProvider`, `text_message`, `tool_calls_message`, `user_texts`, and
  the mock `model()`. This block used to exist only in `examples/common/mod.rs`
  (~500 lines every embedder copied). The example module now re-exports it and
  keeps only `EchoTool` and the printing helpers.
- **`pir::sdk::{model, ModelSpec}` are exported** so an embedder builds a
  `Model` with the one shared constructor instead of the 30-field literal.
- `examples/quickstart.rs` is now a plain `#[tokio::main]` program with no
  `mod common`, no big-stack wrapper, and no three-call preset.
- `examples/mini_coding.rs` uses the bash tool's actual command transport
  (`PI_BASH_COMMAND` for Git Bash on Windows) when it re-runs the repaired
  project, instead of passing the command on argv to a shell that reads it from
  the environment.

## 0.3.5-rc.1 (2026-12-11)

Modes became plugins, a subagent call stopped blocking the parent's turn,
and foreman/plan grew a surface that says what the mode is doing. Packaging
gained a single version anchor: every intra-workspace edge now inherits
`[workspace.dependencies]`, so a release bump is one edit. The handbook was
re-layered by reader task, the site's numbers became generated from the run
that produced them, and the finish-line prompt rule stopped naming edge cases
no task states.

### Packaging

- **One version anchor.** Every intra-workspace dependency was declaring
  `path = "…", version = "0.3.4"` in twenty manifests. They now inherit
  `[workspace.dependencies]`, so a release bump is `[workspace.package]
  version` plus that one block — `scripts/bump_version.py 0.3.5` does the
  whole edit, `--check` verifies it. The release workflow still cross-checks
  the tag against the manifest and `.migration-info`.
- **`default-features = false` now actually applies.** On an inherited
  dependency, a member's `default-features = false` override is silently
  ignored ("requires Rust 1.99+ and the 2024 edition"), which would have
  turned every slim profile into a `full` one the moment the edges were
  unified. The flag is declared on the `pir-core`/`pir-builtins` aliases
  themselves, which is the shape cargo honours.
- `pir-ai-types` is off the `reqwest` graph. The crate is pure value types
  plus the transport *seam*, and it named `reqwest::Method`,
  `reqwest::header::HeaderMap` and `reqwest::Url` only for those types.
  `http` and `url` are the crates `reqwest` re-exports them from, so naming
  them directly drops hyper, the TLS stack and tokio-net from every embedder
  of the value types: the crate's normal-dependency closure goes 94 → 65
  packages. The concrete client stays in `pir-core`'s `ai::transport`.
- **Build break, fixed**: `pir-builtin-mode` is a non-optional `pir-core`
  dependency. `plugins::mode_registry` re-exports its
  `ModeDefinition`/`Settings`/`Phase` types unconditionally and the registry
  is always part of `PluginHost`, so the optional declaration was wrong the
  moment plugin-defined modes landed: `--features sdk` and even
  `--no-default-features` (the `pir-minimal` binary) did not compile at all —
  `unresolved import pir_builtin_mode`, six errors.
- `fix(build)`: the `image` module and its `ImageResizeLimitsSource` impl are
  gated `print | tool-read | image-resize`. `image-resize` alone normalizes
  queued images and needs both, but neither was compiled for it, so the
  `image-tools`/`image-resize` matrix rows failed with eleven errors.
- `fix(build)`: the `capabilities` plugin surface needed the `subagent` gate
  its only registrar requires; `bin(cli,subagent)` did not compile without it.
- Dropped a dead `strum` dependency from `pir-core` (no `strum::` reference
  in its sources; the derive is still used by `pir-ai-types`' `image` types).
- **19 dead dev-dependencies removed from the root package.** `pir-sdk`'s test
  build re-declared crates the engine already exports through `pir::…` (the
  whole `swc_*` family, `brush-core`/`brush-builtins`, `similar`, `ciborium`,
  `encoding_rs`, `grep-searcher`/`grep-regex`, `arboard`, `mermaid-text`,
  `cm-memory`, `getrandom`, `md-5`, `strum`). None had a single reference in
  `src/`, `tests/`, `benches/` or `examples/`, and `--all-targets` compiles
  without them; re-declaring them only made `pir-core`'s optional features look
  mandatory to the test build. The table's header now states the rule (tests
  reach those crates through `pir::`, not their own dev-dependency).
- `fix(ci)`: the Windows test job is eight parallel matrix shards instead of
  eight sequential groups on one runner. The partition is unchanged — group
  `N` owns the same `i % 8 == N-1` slice of the enumerated integration targets
  and group 1 still carries `--lib --bins` — so each shard runs exactly the
  tests its sequential slot used to, and the wall time is the slowest shard
  instead of the sum of eight. The nineteen workspace crates are partitioned by
  the same rule: previously **every** shard would have run all nineteen, so the
  slowest crate would have set each shard's wall time and parallelising only
  the integration step would have bought almost nothing. The crate list is
  load-balanced rather than alphabetical — index `i % 8` decides the group — so
  the cheap leaf crates share group 1 with its extra `rpc_export_off` run while
  `pir-core`, `pir-tui`, `pir-builtins` and `pir-phone-server` each head a group.
  `CI_FULL_SERIAL=1` collapses the matrix to one job that loops the same group
  list, so the fallback is the same code path instead of a second job that can
  drift. That is a matrix expression, not a job-level `if:`: the earlier draft
  gated the job off entirely and would have run no tests at all in serial mode.
  The variable is `TEST_GROUPS`, not `GROUPS`, because bash overwrites an
  inherited `GROUPS` with its own process-group ids, which silently turned the
  loop into a no-op (`GROUPS="1 2 3"` reads back as a single numeric id).
- `fix(matrix)`: `scripts/feature_matrix.sh` runs its 131 rows across
  `MATRIX_JOBS` (default 4) parallel shards, each with its own target dir so
  cargo's per-dir lock does not serialize them. Rows, flags, assertions and the
  final OK/FAIL transcript are unchanged; only the scheduling is. Measured:
  a row costs 22-26 s even warm (it rebuilds `pir-core` because the feature set
  changed, and `CARGO_INCREMENTAL=1` does not help across feature sets), so
  overlapping four rows is the only lever. `MATRIX_JOBS=1` restores the old
  strictly serial behaviour.

### Dead weight

- **Two orphaned files removed from `pir-tui`.** `src/terminal/run.rs` (4,073
  lines) and `src/terminal/overlay.rs` (1,892 lines) were a half-finished split
  of `terminal.rs`: they carry their own `TuiRunOptions`/`run`/`ExternalOverlay`/
  `Overlay`/`ScopedModelsSelector`, but no `mod` declaration ever named them, so
  nothing compiled them, and `terminal.rs` still held the originals the crate
  actually uses. Both were added by the same commit that landed the plugin-mode
  work and never touched again; removing them changed no compile unit.
- `pir-tui` declared `similar`, but only `pir-core` uses it (`tool-edit` /
  `ui-support`); the member-level declaration was dead and is gone.
- `pir-tui`'s `search_trace::Scope` was entirely unreferenced — `Timer`
  replaced it, and a `#[allow(dead_code)]` on `Scope::finish` was keeping a
  whole struct alive on paper. Removed, along with the stale attribute.
- Four `#[allow(dead_code)]` attributes whose stated reason had become false
  are gone, because the code is live: `JitStatus` (constructed and matched),
  `osc11::take_pending_stdin_bytes` (called by `terminal.rs`'s input gate;
  both the function and its `theme` re-export carried "no in-crate consumer
  yet"), and `BackgroundDelivery::with_plugins` (the comment claimed the call
  site "had not landed", but `agent_session/build.rs` had been chaining it).
- `run_mode.rs`'s shadowed `println!` lost its zero-argument arm: all 44 call
  sites pass format arguments, so the arm was unreachable (the compiler said
  so under `-W unused`).
- `ChildRuntime::session_id` was written and never read (the id that matters is
  the one copied into the child's config); `QuotaQuery::force` was parsed off
  the query string and silently discarded, and no layer below reads it either,
  so a client passing `?force=true` was being ignored — both removed rather
  than left as documentation of a feature that does not exist.
- `pi-phone-server` lost `protocol::HelloOk` (a serializable shape nothing
  serialized), `Store::count_users`/`count_devices`/`count_sessions` (no
  callers, no tests), and the `ReadableTableMetadata` import the last of those
  was the only user of.
- **The phone PWA's `/cd` path was dead end to end**, so it is gone. The
  autocomplete, the path-suggestion request, the `local-command` sender and a
  response handler were all present, but no host ever implemented the command:
  `phone_raw_command` has no `"cd"` arm, so the only reachable outcome was
  `Command \`cd\` is not supported by the live native session host`. The
  **Change directory** button could only fail. Its `PROTOCOL.md` rows and the
  `detectCdAutocompleteContext`/`insertCdCommand` helpers went with it.
- `handlers.js` waited for a `new_parent_session` response that nothing emits:
  `session-parent-new` is fire-and-forget (`expects_response()` is false, the
  host returns an empty reply), and `grep new_parent_session` over the Rust tree
  finds no producer. Removed, and `PROTOCOL.md` now says how the result actually
  arrives (the next snapshot) instead of documenting a frame that never comes.

### Phone

- **The PWA can rename a session.** `set_session_name` was implemented in the
  plugin — variant, wire name, parser, dispatch and handler all present — but
  the PWA never sent it, and the session name was display-only in the top bar,
  the details list and the session rows. The only way to rename a session was
  from the machine running it. The name row is now editable inline (Enter
  saves, Escape cancels), and the draft survives a snapshot landing mid-edit.

### Docs

- `check_docs.py` gained the checks that would have caught the drift this
  release fixed: dead `page.md#anchor` fragments (a renamed heading silently
  turned every cross-reference into a jump to the top), zh/en nav-row parity
  (a `../page.md` row is a working link the site sidebar cannot list), zh/en
  section-count parity (a whole section can go untranslated), coverage of
  every `PI_*`/`PIR_*` row in the zh env page, and the site's offline
  fallback (`SITE_INFO_FALLBACK`) quoting the workspace version and the pinned
  catalog count. Each was verified to fire by mutating the tree and watching it
  fail.
- Fixed what those checks found: the zh handbook had no `hooks`/`UPDATING.md`/
  v1.8-audit nav rows, was missing three environment variables (`PI_BASH_COMMAND`,
  `PIR_EXT_JIT`, `PIR_TEST_PROVIDER_STREAM_EVENT_TIMEOUT_MS`), and dropped the
  whole image-generation API section from `providers.md`. `docs/zh/README.md`
  claimed the two trees were one-to-one, which was not true.
- Removed the stale Chinese `hooks.md` copy: it still described `pi.on` as
  **fail-closed** while the live page says **fail-open**; the page is
  deliberately English-only.
- Stale pointers repaired: `docs/durable-spec.md` pointed at the v1.5.2 drift
  audit as if it were current (v1.8 supersedes it); `MAPPING.md`, `RESULTS.md`,
  the PWA `PROTOCOL.md` and `scripts/catalog-README.md` referenced archived
  paths, a `.audit` `.md` that only exists as `.log`, and a `1.3.0` catalog
  provenance while the tree is on 1.8.0. Two `#verification-floor-check`
  anchors resolved to nothing after the heading gained its `` (`--check`) ``
  suffix.
- Counts that had drifted: the root README and the site fallback said 1,767
  models (pinned test and `providers.md` say 1,775), the docs indexes said 67
  settings keys (the schema has 68 besides `$schema`), and the
  `terminal.rs` line count in `architecture.md` was 32.7k against 33.4k.
- **The handbook is now layered by reader task.** Both indexes group pages into
  six layers — get it running, sessions and long work, configure, extend, embed,
  phone — and each layer assumes only the ones above it, so a reader can stop as
  soon as their task is covered. The grouping is not cosmetic: the site
  navigation is *parsed* from these index files, so the markdown is the
  information architecture. `scripts/check_site.py` replays that parser to
  print what the sidebar will show.
- **`docs/phone.md` added** (and its `docs/zh/phone.md` twin): relay deployment,
  device pairing, the four `/phone-*` commands, the PWA's feature and command
  matrix, the session pool, configuration, and the security model. The phone
  material was previously only in `remote.md` and the superseded
  superseded phone-server page; the operational half now lives in one
  place there, and `remote.md` keeps the wire protocol, so the two cannot
  disagree about what a flag defaults to.
- `check_pwa.py` is new. The PWA has no bundler and there is no node on the
  build hosts, so an import of a symbol a module does not export was a
  `SyntaxError` only a browser would find. It resolves every relative import
  against the exporting module and checks bracket balance with a tokenizer that
  understands regex literals and `${...}` template expressions. Both checks were
  proven to fire by mutating the tree.
- The site landing page's evidence block stopped quoting a planning document.
  It now shows four values that `scripts/perf/site_facts.py` prints from any
  checkout — binary size, cold-start median, and two dependency-closure counts —
  next to the command that produces them and the date they were measured. The
  numbers it replaced had drifted to claiming 93 MB for a 77.5 MiB binary and
  152 ms for a 10.6 ms start, and could not be reproduced because the upstream
  npm tree is not vendored here.
- **`docs/field-verification.md` added** (and its zh twin): the record of the
  ConPTY campaign against a real gateway — sixteen scenarios, the artefact each
  one was gated on, the token and cache totals, the per-turn cache curve, and the
  actual screen frames from the plan → approve → verify composition. Every figure
  comes from a session JSONL or a file on disk; the page also records the one
  probe where the *model* declined to use a tool, so the report does not read as
  an unqualified pass.
- **The handbook gained a seventh layer, "See the evidence".** It sits after the
  six task layers and holds that page, so a reader who wants proof before
  choosing a tool does not have to know which of the six layers to search.
- **The landing page has a new `FieldEvidence` block**, between the measured
  numbers and the verification mechanism. It draws three things instead of
  describing them: a wave-by-wave scoreboard, an SVG cache curve that draws
  itself once on entry (per-turn hit rate against the cumulative line — the shape
  the average hides), and three real terminal frames from one session. Motion is
  one-way and opt-out: `data-motion="off"` renders the final state with no
  transition, the same rule every other animated section already follows.
- **None of that section's figures are typed into the site.** `scripts/perf/
  field_facts.py` reads the campaign's own artefacts — `report.json` for the
  per-scenario checks, `verify:` outcomes and pass/fail, `qa-report.json` for
  tokens and cache totals, and the session JSONL for the per-turn cache curve —
  and writes `site/web/src/data/field-facts.json`, which `data/field.ts` renders.
  `check_site.py` re-runs the generator in `--check` mode, so a re-run campaign
  whose JSON was not regenerated fails the gate instead of leaving the page
  quoting a previous run. Re-running a campaign is now the whole update
  procedure for the evidence page. The curve keeps its first four turns when it
  downsamples, because an evenly spaced stride drops turn 2 — the one point the
  chart exists to show.
- **The Features page gained the hidden-test quality table.** The existing A/B
  matrix answers what the same work *cost*; this one answers whether it *passed*,
  scored by eight hidden suites the agent cannot walk to. Both tables stay on the
  page because they measure different things, and the quality half is generated
  from the harness's `summary.json` rather than typed either.
- `scripts/check_pwa.py`-style guard for the new site section: `FieldEvidence.vue`
  and the two new data modules were added to `check_site.py`'s balance list, so a
  truncated edit to the SVG path arithmetic is caught without node.

### Measurement

- **A second A/B harness landed: `scripts/perf/harder_tasks_campaign.mjs`.** It
  runs eight tasks against both CLIs with a hidden verdict neither arm can see,
  gives each leg an isolated agent dir and a work dir outside the repository,
  refuses to score a run that never reached the model, and — with
  `--verify-fixtures` — proves the instrument first (reference 100%, fixture
  below 100% on all eight). This is a quality signal; the existing matrix is a
  cost signal, and the two disagree on direction, which is why they are reported
  separately.
- **A reusable real-TUI campaign runner landed: `scripts/tui_conpty/run_qa_campaign.py`**
  plus `models-template.real.json` and scenarios `r10`, `r11`, `r13`, `r14`. The
  template carries only a `${ZCODE_LLM_KEY}` placeholder, so a campaign can be
  re-run from the repository without a key ever being written next to the run:
  the summariser splits billable from hermetic runs and reports main-session and
  subagent usage separately.
- **The finish-line verification rule now names the task's own acceptance
  criteria.** It previously listed four edge cases of its own choosing ("empty
  input, trailing newlines, ranges, and error exits"), and no benchmark task
  stated them: the model built differential harnesses to satisfy the list,
  spending 66% of `textstats-split`'s tokens on 10 post-edit verification turns
  for a task whose criteria are line counts and export names. The rule now says
  to verify against the commands, tests and edge cases the task states, and to
  stop once those pass. A controlled comparison (previous wording rebuilt as a
  binary, both arms back to back on one model) moved the post-edit tail from 35
  turns to 22 and the per-task `pir`/`pi` token ratio from 1.63× to 1.38× across
  seven tasks, with hidden checks 80/82 → 82/82 — one task, `textstats-split`,
  got 27% more expensive, which is recorded rather than dropped.
  `PromptRuleOptions::self_check` still omits the rule on `efficient`.
- **The campaign harness has a sharp edge worth knowing**: `--pir` is resolved
  by each leg's process, whose cwd is the temporary work directory, so a
  relative path starts a binary that exits immediately and the leg scores near
  zero with `turns: 0, tokens: 0` — without an error. `RESULTS.md` now says to
  pass an absolute path.
- **Cross-run variance is larger than the arms' separation on some tasks.** The
  same pi binary scored 10/22 on `argparse-spec` in one run and 22/22 in another
  on the same day, and its `txn-store` total moved 3.13M → 0.45M tokens with no
  code change. `RESULTS.md` now carries that caveat on the table rather than
  leaving a reader to assume the `pir`/`pi` gaps are stable; quality comparisons
  are normalised per task against the same run's `pi` arm.

### Tools and builtins

- `fix(tools)`: `--tools memory` silently dropped the tool. `builtin:memory`
  owns the only `memory` tool in any shipped build and is not default-on, but
  the name was missing from both the tool→feature and tool→builtin maps, so
  the selection resolved to nothing and no plugin registered it. Added to
  both, with a regression test in `builtin_catalog_agreement`.
- `docs(builtins)`: the builtin table gained a **Default** column. "The
  default build enables all of them" was wrong: the default plan is
  `subagent`, `mode`, `foreman`, `plan`, `todo`; `mcp` joins on its own once
  `mcp.json` defines a server, and the rest join only when named.
- `docs(tool-search)`: `tool_search` is never default-active — it is loaded
  by `--tools`/`defaultTools` or by the MCP `deferred` reach layer. The page
  said "enabled by default".

### Foreman and modes

- `fix(cli)`: `pir foreman` is gated on the `foreman` builtin, not on the
  `subagent` tool it delegates through, so a build without `subagent` no
  longer exposes a subcommand group it cannot serve.
- `fix(tui)`: the mode band reserves its key hint in every width measurement
  (a wide mode setting could clip away the key), speaks one checks vocabulary
  across band and panel, and a decided plan record survives a capped approval
  history.

### Verification

- The feature matrix is 131 rows: 95 root-package rows (66 library, 19
  binary, 2 SDK-consumer, 8 runtime-smoke) and 36 support-crate rows. The
  library/binary counts are new rows for `catalog`, `durable`, `otel` and
  `bin(cli,mimalloc-alloc)` — every selectable root feature now has a row
  apart from `js-jit` (covered by `all-features`), the test-only
  `telemetry-testing`, and the inert `minimal` marker.
- `fix(test)`: the six `(cli,…)` smoke rows were failing because their
  compiled-out-tool diagnostics ran under print, and those profiles do not
  build the provider catalog, so the run died at model resolution before the
  loadout. They now run under `pir rpc`, which resolves the selection and
  exits cleanly on closed stdin.
- `fix(test)`: the `s57` foreman proof read the call row, not the result, so
  a still-running background subagent looked like success. It now holds the
  grep response and asserts the on-disk `worker.txt`.

### Subagents run in the background, and both agents can talk

A subagent call no longer blocks the parent's turn, and the two agents have a
channel of their own.

- **Behaviour change**: `subagent` defaults to `background: true` in the
  interactive TUI host — the call returns a placeholder immediately and the
  real result arrives as a follow-up message when the run settles. A host that
  cannot detach (print, a borrowed-hook host) still runs the child in the
  foreground rather than failing; an explicit `"background": false` keeps the
  in-turn wait anywhere.
- `feat(tui)`: the parent transcript shows a subagent run as a summary row
  (agent · state · elapsed · turns) plus a pointer, instead of inlining the
  child transcript; `ctrl+o` still expands the full body.
- `feat(tui)`: `ctrl+shift+s` switches the transcript area to one subagent's
  full conversation and cycles `main → run 1 → run 2 → main`; `Esc` returns to
  the main agent without aborting the run.
- `feat(subagent)`: `send_to_agent` lets the parent steer a running child, and
  the child's `send_to_parent` reports back mid-run. Both queue on the
  receiver's own session (`steer` lands before its next model request,
  `followUp` once it would otherwise stop); the exchange is recorded on the run
  board and rendered as its own thread in the subagent view, so a coordination
  message is visibly not a model turn.
- `feat(tui)`: `/subagents` and `ctrl+shift+a` stay the run list and now point
  at the full view instead of repeating an 8 KB output preview.

### Foreman has a surface of its own

Foreman is a different regime — worktree isolation, a reviewer gate, an
approval queue that can block a run — and the TUI showed it only as three
abbreviations on the generic status line. It now has a dedicated surface.

- `feat(tui)`: while foreman or plan mode is active, a band under the editor
  speaks the dock's language: `Foreman · delegating · review pending ·
  /approvals · ctrl+shift+m`. It names what the mode is *doing* rather than
  repeating the footer's `MODE:`/`PHASE:` cells, and it names `/approvals`
  rather than a count because the footer's `APPROVALS:` cell already carries
  the number. A setting appears only when it is non-default, so a default
  session's row is just the mode, its activity and the key. Built in priority
  order, so a narrow terminal drops the details before the mode. Normal
  sessions grow no row. In plan mode the row adds `1/2 steps`, and
  `awaiting approval` only while a decision is still queued; it points at
  `ctrl+shift+n`, the plan panel.
- `feat(tui)`: `ctrl+shift+m` (or `/foreman panel`) opens a full-screen panel
  ordered by what a user opens it for — `Now:` with the lane, worker round and
  checks, then the plan, then the approval queue, and `Settings:` last.
  `Esc` closes it; a UI-less host is pointed at `/foreman status`.
- `fix(tui)`: the pending-approval count had three homes (a static badge row,
  the footer cell, and the band's `N pending`). The badge is gone and the band
  names the action instead; one number, one row.
- `fix(mode)`: the band advertised `ctrl+shift+m` in plan mode, which opens the
  foreman panel — the wrong surface. The hint now follows the active mode.
- `fix(mode)`: a plan's acceptance commands and the declared checks were
  counted twice (`verification=1` beside `checks=1`). They are one segment,
  because a plan's commands *are* the checks.
- `fix(mode)`: the plan panel and `/plan status` claimed `awaiting approval`
  whenever the sidecar had no approval id, and claimed `approval <id>` whenever
  it had one. Neither is a decision: the id is written at *submission*, before
  anyone decides, and a **denial** only clears the in-memory submission — so a
  rejected plan was reported as `approval <id>`, indistinguishable from an
  approved one. Both surfaces now read the verdict from the journal and say
  `approved <id>` / `denied <id>`, or `not decided (<id>)` when the journal has
  no record. The panel and `/plan status` share one phrase helper; the band
  prints `awaiting approval` for the same pending record it already names.
- `fix(mode)`: the plan band suppressed `/approvals` whenever any plan record
  was queued, so with a plan *and* a worker waiting the row named only the plan
  decision and hid the worker's. It suppresses only when every queued decision
  is the one `awaiting approval` already named.
- `fix(mode)`: a finished foreman turn drops the phase to `idle`, and the panel
  gated its lane/worker/checks rows on the phase sentence, so it hid
  configuration the band still printed — and left two consecutive blank rows
  when there was no plan. Those rows describe the mode's setup, not the phase,
  so they always render now.
- `fix(mode)`: the reviewer gate's text fallback read a first line starting
  with `PASS` as a pass, then rejected it if the line contained `FAIL` anywhere
  — so `PASS: all criteria met; no failures found` was a *reversal* (the `FAIL`
  inside `failures`). The reversal markers are matched as words now; `PASS
  criteria not met` and a same-line `verdict FAIL` are still failures.
- `fix(mode)`: the band said the verdict twice once the gate passed (`Foreman ·
  verified · review passed`); the activity segment already *is* the verdict, so
  the separate `review passed` only appears while the phase says something
  else.
- `fix(mode)`: a foreman↔plan switch keeps the same initial `PLANNING` phase,
  so the phase-change check alone left the old mode label on screen; the mode
  change now repaints too. A journal restore publishes once at the end instead
  of rendering the band from half-restored state.
- `fix(mode)`: the reviewer gate could not see a verdict once `subagent`
  started running in the background, so a run whose reviewer passed still
  settled `UNVERIFIED`. The gate looked for the call's `toolCallId` in
  `llmMessages`, where only the synchronous "running in the background" shell
  lives; the real result arrives as a `backgroundToolResult` custom message,
  whose agent results sit one `details` level deeper still
  (`details.details.results`). The projection also renders a `custom_message`
  as plain user text, dropping `details`, so the structured form is only
  reachable through `contextEntries[].sourceEntry`. Both places are searched
  now, and the same fix restores the worker-failure check, which had silently
  gone quiet for the same reason.
- `fix(mode)`: the reviewer gate's structured-verdict parser scanned the whole
  message for `{…}`, so a reviewer whose first line said `FAIL` and whose later
  prose quoted the format example (`{"verdict":"PASS",…}`) — or an embedded CI
  result keyed `result`/`status` — was read as a pass. Only the first verdict
  line is parsed now, and only its `verdict` key.
- `fix(mode)`: a background worker's failure was invisible. The synchronous
  shell is always a successful result, so the entry-level `isError` check never
  fired; the notice's own `details.status` is the flag that carries it.
  Separately, `subagent`'s parameter and trust refusals answer `ok` with an
  **empty** child list, which read as a worker that ran fine — a later reviewer
  PASS then certified work nobody did. A present-but-empty result counts as
  failed now, and it is kept distinct from a missing one.
- `fix(mode)`: a projected `contextEntries` element wraps its entry as
  `{sourceEntry, messages}`, with the tool name and call id one level deeper at
  `sourceEntry.message.*`; the gate only read the `details` shapes, so such an
  entry never matched.

### Modes are plugins now: `foreman` and `plan` split apart

`plan` and `foreman` used to be two branches of one builtin whose mode set was
a closed engine enum. They are three builtins now, and a mode is something a
plugin can define.

- `feat(plugins)`: `builtin:mode` is the mode **host** — the active mode, the
  approval queue, the journal, the execution contract, the `MODE:`/`PHASE:`
  status cells, the band and the panel. It defines no mode itself.
- `feat(plugins)`: `builtin:foreman` and `builtin:plan` are ordinary plugins
  that each register a `ModeDefinition` (`plugins/mode_registry.rs`: label,
  read-only allowlist, prompt section, initial phase, subagent policy). Any
  native plugin can do the same with `ctx.register_mode(…)`, and `/mode <label>`
  enters it — `tests/mode_registry.rs` drives a plugin-defined `audit` mode to
  prove the engine names no mode.
- `feat(plan)`: the native plan mode **replaces the third-party `pi-plan`**
  package and is preferred over it (`NATIVE_PRECEDENCE`), so the two `/plan`
  commands no longer coexist. `pi-plan`'s `[DONE:n]` markers are not
  understood.
- `feat(plan)`: a submitted plan is written next to the transcript as
  `<session>.plan.json` (plan text, acceptance commands, an ordered `tasks`
  checklist, the approval id). `submit_plan` now requires `tasks` (its dead
  `questions` field is gone), the checklist rides into the execution contract,
  and a resume keeps it. A plan from before `tasks` existed still loads.
- `feat(tui)`: plan mode has its own full-screen panel on `ctrl+shift+n`
  (`/plan panel`), reading the sidecar every frame, and the band gains
  `1/2 steps`, `awaiting approval` and `1 check (plan)` segments — a plan's
  acceptance commands are its checks, so they are one segment, not two counts
  of the same thing. `/plan status` and `/plan clear` manage it without a UI.
- `feat`: `foreman` and `plan` are their own cargo features (`mode` implies
  both). Loading only one leaves the other's label reporting an unknown mode,
  and a host without `builtin:plan` has no `submit_plan` tool at all.
- `feat(otel)`: `otel` is a cargo feature and **off by default**. Without it no
  W3C `traceparent` is injected on outbound requests; inbound parsing, spans and
  metrics stay compiled. Enable with `--features otel`.

### Upstream sync (pi v1.8.0)

The port's upstream baseline moved from v1.5.2 to v1.8.0; this list is the
behavior a user can observe:

- `feat(mcp)`: `mcp.json` gained `protocol` (`auto` | `2026-07-28`). `auto`
  runs the `initialize` handshake first and retries with `server/discover`
  only when the server *answers* with a stateless rejection
  (`-32020`/`-32021`/`-32022`); a stdio child is restarted once on that
  rejection, never after a timeout. Regression suite: `mcp_integration`,
  `mcp_strict`. `schemas/mcp.schema.json` is generated and committed.

- `feat(auth)`: `pir auth login <provider>` accepts `--api-key` (store a key
  instead of a browser sign-in) and `--no-browser` (skip the browser method;
  the remaining methods are offered, or chosen when only one is left). The
  combination is refused, and a successful sign-in refreshes that provider's
  catalog and, for Radius, upserts its MCP server.

- `fix(shell)`: Git Bash on Windows uses the `env` command transport
  (`PI_BASH_COMMAND`): a long command no longer overflows the Win32 command
  line. `pir jobs start` carries the command in that variable instead of argv
  on the same transport.

- `fix(shell)`: a timed-out shell that had already exited now reports
  `The shell exited with code N after S seconds, but background processes it
  started kept writing output until the timeout.` — and a timeout that killed
  a still-running shell reports only `Command timed out after N seconds`.

- `fix(queue)`: a queued steer/follow-up image is normalized at *delivery*
  with the model current at that moment (a mid-run `/model` switch applies),
  honoring `images.autoResize`; resize hints — or the conversion failure — are
  appended to the first text block, and an undecodable payload is dropped with
  that hint, as upstream does.

- `fix(plugin)`: the `provider_stream_event` dispatch budget is read per call
  instead of cached once per process, so a budget override applies to every
  stream rather than whichever one resolved it first.

- `feat(catalog)`: the built-in catalog gained `gpt-6.2-astra`/`gpt-6.2-sol`
  for openai, openai-codex, azure and github-copilot (43 providers,
  1,775 entries), and OpenRouter's image models are labeled
  `openrouter-chat-images` (the v1.8.0 rename); `POST /images`
  (`openrouter-images`) is implemented for servers that reject the chat
  surface.

- `fix(runtime)`: a `pir js` script host evaluates the host prelude again.
  Skipping it saved ~1 ms but removed the Node-compat timers
  (`setTimeout`/`setInterval`/`setImmediate`) and `console` that a plain
  script needs; extensions still never see a `pi` object because none is
  loaded, not because the prelude is skipped.

- `fix(test)`: the shim-manifest literals (`structureHash`, per-file hashes,
  version) and the deflate/AOT blobs are regenerated after the catalog and
  prelude changes, so the pins match the sources again.

- `fix(ai)`: the retry classifier gained the provider-failure wording added
  between v1.5.2 and v1.8.0: throttling prefixes, queue `admission ceiling`s,
  Anthropic `api_error` events without a status, gateway `temporarily
  unavailable`/partial-response text, Mistral and Gemini `finish_reason`
  failures, empty/partial OpenRouter responses, `Connection closed.`, bare
  Node socket codes (`ECONNRESET`, `EPIPE`, …) behind an identifier boundary,
  and Cloudflare 525. These previously ended the turn with no retry.

- `fix(ai)`: `request_too_large` only matches as a standalone code (not inside
  a longer identifier), and OpenCode Go's `decoded body exceeds N bytes` now
  classifies as request-size overflow.

- `fix(ai)`: an OpenAI-compatible host is sent the `system` role by default;
  only OpenAI's own API gets `developer`. Other hosts' chat templates (Groq's
  Qwen, among others) reject `developer` with a 400.

## 0.3.4 (2026-12-04)

The release that gives a task a shape: `pir task` runs ordered phases with a
declared budget, sessions pick a lane by task size, and a run that claims
success must show a verification command that exited 0 after the last
mutation. Still **one binary** — there is no light profile, and no feature was
removed from `full`.

### Durable tasks (§B)

`pir task` now carries a real record instead of a single prompt:

- `feat(durable)`: a task record holds one objective, ordered phases and one
  budget (B1); a task can schedule its own continuation (B4).
- `feat(task)`: multi-phase tasks are wired into the full host, with the
  cancellation outcome separated into "stopped by the caller" and "the process
  went away".
- A parked task is recoverable: `--retry` restarts it, and every refusal now
  names why it could not (a restart-limit park, a stale checkpoint, a terminal
  record that is only resumable when it says so). The per-task pointer
  survives a restart.
- `fix(task)`: the repair turn draws from the task budget instead of a fresh
  one, declared checks are capped, the spec is validated before the store is
  created, and `--no-session` / session-selection flags the durable host cannot
  honour are refused rather than silently ignored.
- `fix(durable)`: `wait_for_task` no longer hangs on a parked task, and a parked
  task no longer keeps the host out of its idle wait.
- `fix(jobs)`: `jobs wait` exits non-zero when it hits its deadline.

### Task sizing lanes (§D)

- `feat(mode)`: task size is a regression-tested pure function (D2a), a lane
  declares its own tools (D5), and every normal run gets a verification floor
  with `--check` (D1). The floor is an **execution** contract: a lane is not
  done until a declared verification command exits 0 *after the last
  mutation* — a claim of "verified" does not count. Three nudges, then
  UNVERIFIED.
- `feat(mode)`: an ordinary session auto-selects Small/Large by task size with
  the guarantee attached (D3), Medium is a lane in its own right (D3-medium),
  a lane that fails twice escalates (D4), and a task that lost the gate makes
  the next one size up (D2b).

### CLI

- `feat(cli)`: a first-five-minutes path — a guided route from install to a
  first completed task (C1/C2).
- `feat(tui)`: 61 settings rows fold behind one keypress (C3), so `/config`
  starts on a category list instead of a 61-row scroll.

### Correctness and cross-platform

- `fix(rpc)`: the `abort` response could overtake the abort's own
  `agent_settled` under load, so a client that reacted to the response and
  prompted again was rejected with "Agent is already processing"
  (`PIR-BIN-073`). The response waited for the session to become idle, but
  idle and published are two different moments: the settled line travels
  `session subscriber → line_tx → forwarder thread → stdout writer`, and the
  barrier was posted straight to the writer — ahead of a line the forwarder
  still held. It now goes on the same bridge the event does, so the
  forwarder's FIFO order carries the sequencing into the writer. The
  failed-run path also emits `agent_settled` before releasing the run claim
  instead of after, closing the window where `wait_until_idle()` could return
  with the settlement not yet queued.
- `fix(node)`: the Windows `err.errno` table carried seven wrong libuv
  constants (`ENOTEMPTY` was `-4060`, which is `ENOBUFS`; `ELOOP` was `-4054`,
  which is `ENOSYS`). It is now verbatim from `uv/errno.h`, and the private
  override table `fs` kept as a workaround is gone.
- `fix`: cross-platform review gaps — the auth lock is released on every path,
  Windows session paths are fenced against the extended-prefix split, and
  inline `#[test]` modules left `src/`.
- `fix(retention)`: a symlink is no longer counted as a session file.
- `fix(cli)`: `preprocess_args` builds without the `cli` feature.
- `fix(shell)`: a truncated result whose full-output file could not be written
  now says why. `BashResult.fullOutputError` (upstream v1.6.1) rides the
  result's `structuredContent.full_output_error`, the plain `details`
  `fullOutputError`, the persisted `bashExecution` entry, the model-facing
  footer (`[Output truncated. Could not save the full output: <reason>]`, else
  the bare `[Output truncated]`), and the TUI warning line. The failure reason
  is the real OS error, so an unwritable temp directory is diagnosable instead
  of a silent loss.

### Refactors (no behaviour change unless stated)

- One process-liveness probe for the crate. The four copies had drifted: three
  asked the kernel, while the spill sweep spawned `tasklist.exe` once per pid.
- One libuv errno table, one `normalize_for_check`/`lexical_normalize` pair,
  one `GenerateContent` body builder for Gemini and Vertex, and the JS host ops
  now use `pir_node`'s error plumbing instead of a second copy of it.
- The fuzzy scoring kernel is shared, which fixed a byte-path drift between the
  two callers.
- `pir-durable`'s in-memory indexed scans walk the cursor once.
- 27 public items nothing in the workspace reached are deleted.

### Packaging

`catalog` and `pir-tui`'s `image` are now features instead of unconditional
dependencies:

- `catalog` gates the 44 embedded provider resources (852 KB of `include_str!`).
  `sdk` implies it and `full` reaches it through `sdk`, so every existing
  profile is unchanged; a zero-feature embed that builds its own `Model` saves
  0.83 MiB.
- `pir-tui/image` gates the codec crate and `arboard`'s `image-data`. It rides
  `image-protocol`, so the shipped `pir` is unchanged; a text-only front end
  saves 1.10 MiB and reports the `[Image: …]` fallback.

Measured with `scripts/size_matrix.sh` on `x86_64-pc-windows-gnu`, whose table
is now in `docs/sdk.md`:

| artifact | before | after |
|---|---:|---:|
| `pir-minimal` (zero features) | 18.62 MiB | 17.79 MiB |
| slim TUI without `image-protocol` | 43.22 MiB | 42.12 MiB |
| `pir` (`full`) | 92.58 MiB | 92.58 MiB |
## 0.3.3 (2026-11-27)


Post-0.3.2 backlog closure: every verified `reproduced` item in the local issue
board was fixed against upstream pi, the upstream tree was audited through
v1.5.2, and the generated test harnesses were rebuilt.

### `python` surface removed

The `python` name outlived two interpreter migrations (embedded RustPython,
then QuickJS behind the same name) and no longer carried a Python interpreter
in any build, so the whole surface is gone rather than kept as a compatibility
alias:

- `pir python` (the CLI subcommand) and `native_cli::python` are deleted; the
  native command surface is now `pir grep` / `pir sed` only.
- The `python` builtin is deleted: `plugins/builtin/python.rs`, the shared
  `plugins/builtin/js_vm.rs` session engine it was the only user of, its
  `BuiltinExtensionDef` row, and its `pir-builtins::KNOWN_BUILTINS` row.
  `builtin:python` now reports unknown-builtin.
- The `python` cargo feature is deleted from `pir-core` and the `pir-sdk`
  facade (`pir-core`'s `python = ["extensions"]` alias and the facade's
  `python = ["pir-core/python"]` forward are both gone).
- Unrelated python-adjacent code stays: `tool-repair`'s Llama `<|python_tag|>`
  protocol parser, and the `python -m …` / `python3` mentions in bash-tool
  docs.

### QuickJS AOT host (merged from `master`)

- The embedded JS engine now boots from ahead-of-time QuickJS bytecode instead
  of parsing the shims per runtime: `pir-gen-bytecode` compiles the prelude,
  the assembled Node-compat globals bundle, the builtin-import bootstrap and
  every virtual module (`@node/*`, `@juiceshark/*`, `typebox`, …) into guarded
  `.qc` blobs under `crates/pir-core/assets/bytecode/`, and
  `extensions::api::bytecode` embeds them. The inflated-source path remains as
  the `PIR_EXT_BYTECODE=0` fallback.
- `pir-node` (the structured Node/npm runtime surface behind the C-ABI bridge)
  moved into `pir-core` as `pir_node`: an unpublished `pir-node` path
  dependency blocks `cargo package`, so the source now lives in the package as
  a private module behind `extensions`. Its 20 modules, the `fs`/`http`/child
  process/worker host ops and the allocator moved with it.
- RustPython was gone for good at that point: `context-mode` and the (then
  still present) `python` builtin both ran on the shared embedded QuickJS
  runtime (`plugins/builtin/js_vm.rs`), so the sandbox, the extension host and
  `pir js` shared one engine, one module loader and one Node compatibility
  suite. The `python` tool name was kept for Settings/tool-selection
  compatibility; only the interpreter changed. Both the name and `js_vm.rs`
  were removed afterwards — see "`python` surface removed" above.
- Corrections made while landing the merge:
  - `__pir_host.exitProcess` is registered only when
    `ExtensionConfig::allow_process_exit` is set. It used to be unconditional,
    which let any extension, context-mode script or worker tear down the host
    agent through `process.exit(0)`; only the standalone `pir js` runner opts
    in.
  - `fs.truncateSync`/`ftruncateSync`/`truncate`/`ftruncate` reject a negative
    length with `ERR_OUT_OF_RANGE` instead of clamping it to `0`, which silently
    emptied the file.
  - The prelude keeps `ctx.sessionManager.getSessionDir()` (upstream
    `ReadonlySessionManager`); the merge had dropped it while the host accessor
    `getSessionDirJson` was still wired.
  - `pir-gen-bytecode` writes to `crates/pir-core/assets/bytecode` — the
    directory `include_bytes!` actually reads — instead of the repository root,
    and the ignored `regenerate_shim_deflate` test normalizes CRLF to LF like
    `scripts/gen_shims_deflate.py`, so a Windows-checkout regeneration still
    matches Linux CI.
  - The shim-deflate gate paths follow the crate layout
    (`crates/pir-core/src/extensions/api/js`, `crates/pir-core/assets/shims`).
  - `pir-builtins::KNOWN_BUILTINS` gained a `python` row at that time (and the
    engine factory table was pinned against it); `pir-builtins` projected every
    row it owned a factory for and documented that `python`'s factory stayed in
    `pir-core`, the only crate that can see the agent traits. The row was
    removed with the rest of the surface — see "`python` surface removed".
  - Native-first plugin precedence is the default (opt out with
    `PIR_PREFER_NATIVE=0`); the `tool-repair` and `phone` single-face rules
    apply regardless.

### builtin extraction (pure logic in publishable crates)

- The pure half of every builtin now lives in an engine-free, published crate:
  `pir-plugin-api` (protocol), `pir-builtins` (catalog/order), and one
  `pir-builtin-*` package per builtin (`subagent`, `mode`, `mcp`, `codemode`,
  `context-mode`, `tool-search`, `tool-repair`, `todo`, `memory`, `phone`).
  Each depends only on `pir-plugin-api` and third-party crates — never on
  `pir-core`, `pir-sdk` or `pir-tui`. `pir-core` keeps the runtime halves
  (QuickJS, SQLite/FTS5, rmcp transports, `AgentSession`, tool registration) and
  re-exports the crate modules at the historical `pir::plugins::...` paths, so
  no embedder or test had to change and there is exactly ONE implementation of
  each rule (the previous in-core copies are deleted).
- New seam `pir-core/src/plugins/builtin_bridge.rs`: `BuiltinPluginAdapter`
  presents an engine-free `pir_plugin_api::BuiltinPlugin` as an engine
  `AgentPlugin` (identity, session snapshot, event outcome). Catalog metadata
  has one source of truth (`pir_builtins::KNOWN_BUILTINS`), which the engine's
  factory table is pinned against by test.
- Host↔builtin needs the generic plugin hooks cannot express are now capability
  traits in `plugins/capabilities.rs` (`McpCapability`, `PhoneCapability`,
  `ToolRepairCapability`), reached through defaulted `AgentPlugin` accessors.
  Every concrete builtin downcast is gone from the host, the SDK builder,
  `mcp_reach`, print and the phone session path.
- Publishing order is dependency-ordered in the release workflow:
  `pir-plugin-api` → `pir-builtin-*` → `pir-builtins` → `pir-core` → `pir-tui`
  → `pir-sdk`, with a per-crate crates.io probe, a `.crate` size guard and an
  index-propagation retry, so a partially published release resumes instead of
  failing.
- CI runs the new crates' own test suites (they were previously compiled by
  `--all-targets` but never executed); the unsafe gate scans all 20 member
  source roots and the source-hygiene gate all 20 (the relay and the native
  shell were the last two missing, which is how seven inline `#[cfg(test)]`
  modules survived — they now live in each crate's `tests/`);
  `version_consistency` checks workspace-member version inheritance,
  path-dependency versions and "no publishable crate depends on an unpublished
  one"; `scripts/feature_matrix.sh` compiles every support crate standalone
  (no-default and all-features).
- Fixed while extracting: `mcp`/`memory` were re-rooted with the agent directory
  as the session cwd (the `rewire` hook's two paths were passed transposed);
  `PluginHost::build_with_agent_dir` discarded its own `agent_dir`; the
  `codemode` identifier helper dropped a leading digit instead of prefixing it;
  the subagent parallel summary used a blank line instead of the upstream
  horizontal rule between task blocks; the config loader had a second
  hand-copied `PIR_CODEMODE_MEMORY_MB` parser.

### workspace split (engine / TUI / facade)

- The workspace is split into a three-way engine/TUI/facade surface: `pir-core`
  (UI-agnostic engine), `pir-tui` (terminal front end), and `pir-sdk` facade;
  the workspace also contains opt-in `pir-native-shell` and `pir-phone-server`
  support crates. `cargo install pir-sdk` publishing requires the versioned
  support crates to be available first.
- Engine paths that need a UI half (export palette, theme registration, the
  migration keypress pause) go through `pir_core::host_hooks`; the terminal
  implementations live in `pir-tui` and are installed at startup.
- `session_pick`/`bug_report` moved to `pir-tui` (still reachable at
  `pir::coding_agent::*` through the facade), and the SDK's terminal parity
  helpers live in `pir_tui::sdk_parity`.
- Embedded shims/agent presets moved with the engine to
  `crates/pir-core/assets/`; source-hygiene and unsafe gates scan every source
  root (facade, engine, TUI, phone server, native shell, and the twelve
  plugin/builtin crates).

- Embedded RustPython was removed at that point; context-mode continues through
  the QuickJS/code-mode path. The feature matrix and docs reflected that
  removal. The `pir python` name itself survived on QuickJS until it was
  deleted outright — see "`python` surface removed" above.

- Added the opt-in `pir-native-shell` workspace crate. Its headless
  `GuiState`/`NativeShellBridge` reducer consumes `pir_core::sdk::SdkEvent` and
  is testable without desktop libraries; the `desktop` feature embeds a
  Native Shell/NSH GPUI window and JSON `nsh/host` boundary. The crate is
  workspace-only experimental and is not re-exported or published through
  `pir-sdk`.

### deduplication

- Tool loadout assembly has one implementation
  (`from_registry`, `from_active` and `rust_hook_changes`), and the declared /
  hidden prompt tool sets live once in `agent_session::prompt_tools` (the
  session build, session-context snapshot, subagent child and print mode all
  call it).
- The `find`/`grep` abort-watcher guard moved to
  `coding_agent::tools::abort_watcher`; each tool keeps its own liveness
  counter for the cancellation tests.
- The shell tools share one result finalizer
  (`finalize_shell_result_with_limits`) and one wait/stream/drain driver
  (`drive_shell_to_exit`), replacing the duplicated bash/powershell bodies.
- TUI selectors generate their list navigation from one macro
  (`selector_list_methods!`) and share `click_select_row`; the dialog input and
  editor share one editing-key dispatcher.
- `ls` and `find` share their result assembly; the classifier answer parser,
  partial-JSON number scanner, live-tool-update identity extraction, background
  control view, durable `TableName`/ID-claim rules, provider identity methods,
  legacy single-model synthesis, SQLite task indexes and the display-name API
  key auth entry each exist once.

### builtin:context-mode

- Added `ctx_execute_tool`: a restricted proxy that invokes one registered
  callable tool through the current call's nested scheduler, inheriting the
  exposure gate, mutation locks, hooks, abort signal and depth limit. It
  refuses `ctx_*` tools and is only available from inside a running tool call.
  `ctx_execute` keeps its original name (the proxy was briefly registered under
  the same name).
- Every session's stored material is now bounded per session, newest-survives:
  journal 2,000 rows / 32 MiB / 7 days, chunks 4,000 rows / 64 MiB, and the
  project fetch cache 256 rows / 64 MiB. Trimming happens inside the write
  transaction, so the SQLite database and its WAL cannot grow without bound.
  `ctx_doctor`/`ctx_stats` report the limits and the session's `overLimit`
  state; `IndexReport.evictedChunks` says what a write removed.
- Auto-indexed `tool_result` text can no longer collide across sessions: a
  write replaces only the same `(source, session)` rows, and plain-text
  chunking now splits by size even without blank lines.

### extensions (upstream v1.5.2 parity)

- `ctx.sessionManager.getSessionDir()` exists (upstream
  `ReadonlySessionManager`); it reads a dedicated scalar host function, so the
  accessor does not parse the whole session envelope. The host pushes the
  session directory from the session manager, and print mode does the same.
- `registerMarkdownTransformer(fn, { messageTypes })` honors the upstream
  surface filter (#11756): a transformer runs only on the named surfaces
  (`user`/`assistant`/`assistant-thinking`/`custom`/`summary`/`changelog`),
  defaulting to the transcript trio. The named form accepts the same option.
- `ctx.ui.custom(factory, { blocked: { kind, message } })` reports OSC 7501
  program status while the component waits for the user (#11471), for both
  inline components and floating overlays, and it stays reported while
  `setHidden()` hides the component. An unknown `kind` degrades to `question`.
- Per-session retention measures stored UTF-8 BYTES: SQLite's `LENGTH()` counts
  characters for TEXT, so the caps now cast to BLOB before measuring (a CJK body
  previously counted about a third of its real size).

### upstream parity (v1.5.2 follow-ups)

- Overflow/retry classification learns LiteLLM's pre-call
  `ContextWindowExceededError`, Zhipu's JSON code 1308, and gateway streams cut
  short after the reply began (`#11494`/`#11572`/`#11885`).
- A saved "Do not trust" wins over auto-trust for projects without
  trust-requiring resources (`#10947`).
- The default-model map and `CLAUDE_CODE_VERSION` follow upstream, the bundled
  catalog gains `qwen-token-plan-individual-cn` plus OpenCode's
  protocol-specific endpoints and Copilot's `microsoft-decision-1` classifier,
  the Codex provider drops its "(legacy)" name, and cache warming defaults to
  `idle` (`#11467`/`#11434`/`#11679`).
- `max_tokens` clamping leaves OpenRouter's input overcount a 15% margin
  (`#11712`); model cycling reaches the only model in scope (`#11832`); Windows
  accepts `ctrl+v` for paste (`#11780`).
- Branch summaries carry the live thinking level, and the level is recorded on
  the branch before each prompt so a resume after `/tree` no longer restores a
  stale one (`#11482`/`#11888`).
- `setActiveTools` treats the names as a set, so reordering the same tools no
  longer rewrites the prompt and loses the provider cache (`#11495`).
- grep context lines split on LF only, matching ripgrep's numbering for files
  with a lone CR (`#11465`); hidden thinking with an empty label renders no
  rows (`#11470`); resized images use whichever of PNG/JPEG is smaller
  (`#11577`); npm installs resolve a symlinked agent dir to its real `--prefix`
  (`#11396`).
- Every npm install/uninstall passes `--no-audit --no-fund` so npm cannot
  advise a fix that reinstalls pi's peers, and an update whose registry version
  did not actually install warns instead of claiming success
  (`#11469`/`#11571`).
- Prompt-template arguments keep apostrophes inside words, support escaped
  quotes, and read an unclosed quote as literal text (`#11873`); tool search
  ranks a tool first when the query names it, including a `__` suffix
  (`#11331`).
- `pi.exec` accepts `maxBuffer` (default 256 MiB, combined stdout+stderr),
  terminates oversized commands, and returns the required `truncated` flag
  with a nonzero exit code (`#11546`).
- `pir mcp login`/`logout` accept `-l`/`--local`, reject a server that is not
  defined in the project config, and suggest a configured name within edit
  distance 2 (upstream `be15fe3c1`).
- The provider compat block gains `requiresNonNullAssistantContent` (send `""`
  for a text-less replayed assistant message; `#8118`) and
  `promptCacheKeyMode` (`auto`/`enabled`/`disabled` for OpenRouter-style
  proxies; `#9442`), including Azure's retention-independent key.
- grep takes its context lines from the search engine instead of re-reading
  matched files, merges overlapping windows, keeps a lone CR as content, and
  reports the match limit only after proof of one more match; the public
  `GrepOperations` loses `read_file` as upstream did (`#11705`).
- Branch summaries apply the latest `context_edit` per target, so a failed
  attempt hidden by a retry or a replaced message no longer reaches the
  summarizer (`#11680`).
- Tool search scores the name, description/schema, and namespace as separate
  fields: more query-term coverage ranks first, a name term outweighs
  description mentions, and an exact-name query still ranks the tool first
  (`#11625`/`#11632`).
- Clipboard helpers and the browser launcher start from the filesystem root so
  WSL can launch Windows helpers from deep paths, and external-editor launch
  and exit failures are reported instead of discarded (`#11627`); starting in
  a deleted working directory prints one actionable error and exits 1
  (`#11511`).
- OpenAI Responses sends the session-affinity header as `session-id` rather
  than `session_id`, which nginx/Envoy configurations can drop or reject
  (`#11793`); the completions API keeps the underscore spelling.
- The `auth.json` lock resolves the file path first, so every alias (a
  symlinked agent dir, `.`/`..` spellings) shares one lock and two processes
  cannot refresh the same OAuth token concurrently (`#11787`).
- `.dart`, `.nix`, `.groovy`, and `.gradle` files highlight in read/write views
  and code fences instead of rendering as plain text (`#11790`).
- `pir mcp list` reports `authProvider` for `auth.provider` servers and points
  their sign-in hint at `/login <provider>`; `pir mcp login`/`logout` refuse
  those servers with the same redirect, since the token belongs to the
  provider store (`#11791`).
- OpenAI-completions requests omit `tools` when no tool is declared, even
  with tool calls/results in the transcript, so vLLM 0.20+ no longer rejects
  `"tools": []`; the new `requiresToolsWithToolHistory` compat flag restores
  the empty array for older LiteLLM proxies in front of Anthropic (`#11891`).
- Windows PowerShell 5.1 commands gain upstream's exit-code suffix: a native
  command that wrote to redirected stderr but exited 0 no longer reports
  failure, while real errors and unfinished statements keep their behavior;
  `pwsh.exe` is untouched (`#11964`).
- Transport failures keep the deepest `source()` cause in the error text, so
  a generic "Connection error." also names the refused/reset connection and
  its OS code (`#11783`).
- Single-line edit diffs split the shared indentation before word-diffing, so
  an insertion at the start of an indented line no longer drops that
  indentation from the removed row (`#9274`).
- A custom find backend is asked for `limit + 1` results; the tool shows at
  most `limit` and only prints the limit notice when the extra result exists
  (`#11747`).
- Windows resource dedupe, package source matching, and project-trust lookups
  fold path casing, so a directory reached through a differently-cased path is
  not loaded twice, treated as another package, or denied a saved trust
  decision; writing a decision through another casing replaces the old entry
  (`#11588`).
- Tool search follows local `$ref`s into `$defs` (escaped/percent segments
  included) once per definition, so MCP/Pydantic nested-model descriptions
  are searchable without recursive or shared definitions inflating BM25
  counts (`#11850`).
- A failed MCP token refresh is refresh-only: it never registers a client or
  replaces a pending sign-in's PKCE verifier/state, a sign-in first refreshes
  the stored tokens with the stored client even when the callback port changed,
  and a busy refresh lock falls back to the browser instead of failing the
  sign-in (`#11743`).
- Anthropic non-strict tool schemas keep root `$defs`/`definitions`, so
  property `$ref`s into shared definitions resolve; root combinators still
  stay out (`#9557`).
- Tool search, including codemode `searchTools()`, tokenizes any script with
  UAX #29 word boundaries and NFC normalization, so Chinese/Japanese/Thai
  queries and canonically equivalent accents (`café`/`cafe\u0301`) match; only
  ASCII words get the naive plural stem (`#10816`/`#11037`).
- OAuth sign-in only opens and prints http(s) URLs: Radius validates its
  authorization endpoint and device verification URI, and the CLI/TUI replace
  control characters in server-supplied sign-in, device-code, and info text
  before displaying it (`#11849`).
- Disposing an SDK session runtime aborts an in-flight run and waits for it to
  settle, so the interrupted tool result and final assistant message are
  persisted before extensions shut down (`#9124`/`#9126`).
- PageUp/PageDown move the editor autocomplete menu and the `/settings` list by
  one visible page, clamped at the list ends and honoring remapped
  `tui.select.pageUp`/`tui.select.pageDown` bindings (`#7629`).
- Extension tool, message, and entry renderers receive the host's resolved
  `keyText`/`keyHint` in `ToolRenderContext` / `MessageRenderOptions` /
  `EntryRenderOptions`, so a user's `app.tools.expand` or `tui.select.*` override
  renders instead of an extension-local static table (`#11630`).

### security / hardening

- The spill-file exemption (`is_registered_spill`) records each file's OS
  identity AT CREATION and compares it against a fresh probe of the requested
  path, so deleting a registered spill and writing a new file at the same name
  no longer inherits the outside-workspace read exemption (SPILL-1). The
  registry previously stored bare paths, which made the comparison read the
  same current path twice and always match. Identity is now the crate's single
  implementation, `pir_core::file_identity` (Unix `dev`/`ino`, Win32
  `FILE_ID_INFO` through `GetFileInformationByHandleEx`): `Metadata::created()`
  and `BY_HANDLE_FILE_INFORMATION`'s 64-bit file index were both measured
  identical after a delete-then-recreate on NTFS, so neither could detect the
  replacement; only the 128-bit id (record number plus the reuse sequence
  number) differs. The session manager's append-cache staleness check uses the
  same module, which removed its private copy of the probe (that file now has
  no `unsafe` and its gate entry is gone), and the Windows probe opens with
  `FILE_READ_ATTRIBUTES` only (~60 µs vs ~17 ms for a data read under a filter
  driver) because it runs on the append hot path.
- `jobs` and the session retention path share one `process_start_token`: macOS
  reads `libc::proc_pidinfo(PROC_PIDTBSDINFO)` instead of degrading to pid-only
  identity, and the duplicate probe in `session_manager::retention` (a second
  `/proc` parser plus its own `GetProcessTimes` call) is deleted — that copy is
  why macOS had silently degraded in both places (JOBS-1).
- The shell pool caches each member's root pid at spawn, so `terminate()` still
  signals the process group after `Child::wait()` has moved the inner child to
  its `Done` state and `id()` returns `None` forever (JOBS-2). A 20 ms
  size-only probe ticker, the lowest-priority arm of the wait loop, stops a
  runaway command whose output exceeds the cap without waiting for the next
  chunk (JOBS-3).
- Durable storage: the in-memory backend now discards a superseded submission
  when a different id claims the same `(conversation, request_id)` key, matching
  the SQLite and JSONL backends instead of leaving an orphaned record in the
  scans (P2-7).

### correctness

- Extension/RPC stream events use upstream's camelCase carrier fields
  (`contentIndex`, `toolCall`); the JS accumulator and every wire consumer
  moved with them (PIR-BIN-044).
- The `context` event hides system messages from handlers and re-heads a
  changed conversation with the replayed tool declaration; boundary events
  carry upstream's five-field preview (`contextEntries`, `contextMessages`,
  `llmMessages`, `pendingMessages`, `canContinue`), and `agent_end.messages`
  is the declaration + starting prompt + produced messages (PIR-BIN-043/046/047).
- A tool blocked without a reason now uses upstream's fixed
  `Tool execution was blocked` sentence (PIR-BIN-051).
- Resumed sessions restore their recorded model/thinking in print and RPC
  (PIR-BIN-032); RPC honors the CLI-resolved session directory instead of
  re-reading only `PIR_SESSION_DIR` (PIR-BIN-026/038).
- `auth check`/`print-api-key` resolve a `models.json` provider `apiKey`, and
  `--list-models` lists only authenticated providers (PIR-BIN-033).
- `settings.defaultThinkingLevel: "off"` is honored instead of rewritten to
  `medium` (PIR-BIN-034).
- Compaction summarizers apply upstream's context budget clamp and prompt
  text (PIR-BIN-055); Responses requests from print carry the session id and
  max output tokens (PIR-BIN-060).
- Session listing and `-c` order by the newest in-file activity timestamp,
  not the file mtime (PIR-BIN-056).
- Host registries install the pi client identity (detailed User-Agent +
  telemetry-gated attribution) (PIR-BIN-059).
- An explicit append source replaces the discovered `APPEND_SYSTEM.md` in
  print/RPC/TUI/SDK (PIR-BIN-065); prompt-template bodies are trimmed and
  LF-normalized like upstream `extractFrontmatter` (PIR-BIN-068).
- `pir print` accepts multiple positional prompts, each its own turn
  (PIR-BIN-029).

### tui

- A complete multi-key console batch / paste paints after one frame instead of
  the 120 ms run-quiet window (PIR-TUI-026).
- An extension-driven `pi.sendUserMessage` run under `--no-session` renders
  its user bubble from an in-memory `entry_appended` event (PIR-TUI-044).

### tests / docs

- `scripts/gen_merged_tests.ps1 -Check` is green again: the 8 harnesses were
  regenerated and `docs/test-harness-map.md` was re-derived from the real
  `#[path]` graph (PIR-QE-002 option 1).
- Runtime fork lifecycle fixture pins `session_before_fork` before the new
  `session_start` (PIR-SDK-014 residual).
- The v1.5.2 drift audit recorded 641 commits, 130
  touching ported source (12 Landed / 22 Partial / 54 Open / 40 N/A / 2
  Unverified), with the follow-up list and deferred feature families.
- Merged-harness env isolation (TEST-2): suites that re-point the process-global
  `PIR_AGENT_DIR` now share ONE per-binary lock
  (`tests/common::agent_dir_env_lock`) instead of a dozen private mutexes, so a
  sibling suite can no longer move the variable mid-test. Fixed:
  `d23_reach_consumption` (was completely unlocked — it is what made
  `codemode_exposure`'s `/reload` settings-load count read 1 instead of 2 on
  every full run), `bash_tree_kill_prompt`, `mcp_builtin_tools`,
  `mcp_builtin_tools_e2e`, `extensions_runtime`, `session_manager_ext`.
  `zz_merged_4` went from "a different test fails each run" to 799/799 on three
  consecutive runs. `session_resolve_units` additionally gets a file-local lock
  for the process-global `session_list_file_reads` counter.
- `bash_eviction_utf8` no longer poisons the process temp directory for every
  concurrent suite. It re-pointed `TMP`/`TEMP`/`TMPDIR` at a regular file for
  its whole run, so `std::env::temp_dir()` handed a blocked path to anything
  else running in `zz_merged_5` and their `create_dir_all` failed with EEXIST —
  311 of 806 tests red, spanning `fs_watch_real`, `builtin_disable_w13`,
  `ai_proxy`, `bash_abort_set`, `tui_search_whole_history` and more. Two
  narrower replacements were tried and rejected on measurement (a process-level
  spill-root override broke the other spill tests; a thread-local one is not
  carried into the context where the bash tool creates the spill file). The
  suite is now gated on an exclusive process, which is what `cargo nextest`
  gives it in CI, and `zz_merged_5` reaches 803/806 parallel and 804/804
  serialized.
- Two tests still need an exclusive process `cargo test --test` cannot provide
  (`plugin_services_hardening::has_auth_serves_warm_cache...` because the
  background refresh calls `load_pi_environment`, which resolves the agent dir
  from `PIR_AGENT_DIR` only and accepts no override; and
  `mcp_integration::reload_leaves_connections_lazy...`). Both pass alone and
  under `--test-threads=1`, and CI runs nextest (one process per test). Making
  them share-process safe needs an explicit agent dir threaded into
  `load_pi_environment` — a production-signature change, recorded in TEST-2
  rather than taken in a test pass.

## 0.3.2 (2026-11-15)

Stable release of the `0.3.1-rc.1` candidate: the full change list in the
`0.3.1-rc.1` section below applies unchanged. Since rc.1:

### performance

- The `efficient` profile omits only the advisory final self-check `<rules>`
  bullet; the three rules backed by a hard tool/agent gate (read-before-edit,
  literal paths, broad-search) stay in both profiles. `balanced` is unchanged.
  This removes the extra post-test verification turn that the clean A/B measured
  in roughly half of the coding runs.

### docs

- Removed superseded reports and rebuilt the docs index; every remaining link
  resolves.

## 0.3.1-rc.1 (2026-11-14)

Pre-release candidate carrying the post-0.3.1 batch: read-path performance work
(R1–R8 all landed; R5/R6/R7 in this batch), session-replacement semantics aligned
with upstream, and six real defects found by adversarial review. No breaking
changes except the durable `StorageWrite::Task` Rust API (now `Arc<TaskRecord>`;
the serialized wire shape is unchanged).

### performance

- Run-end park validation is O(delta) instead of two transcript-sized walks: the
  prompt-start projection leaves a park token (leaf + message count + slice
  identity) that the run-end park re-validates incrementally, with a
  full-validation fallback (R3, PIR-BIN-101 family).
- `context_usage()` walks the shared branch snapshot (1 622 → 21 allocations per
  call at N=800, R5) and the RPC `get_entries` poll no longer deep-clones the
  whole session (R6).
- The session-context snapshot's branch text is incremental: 16.7 ms / 5 283
  allocations → 1.06 ms / 35 per push at N=800, byte-identical (R7).
- The session and JSON event lines are pre-sized before serialization: 200 KB
  tool-result turn ~2.3 MB fewer allocations in the full host config, bytes
  unchanged (PIR-BIN-099, both faces); the session face alone −12.6 % (pse
  3 042 → 2 658 KB).
- A durable task commit keeps ONE `TaskRecord` payload: staging, assembly and
  publication share an `Arc` (alloc events 47 255 → 43 414, −8.1 %; bytes
  49 510 002 → 42 863 298, −13.4 % on the 40-task × 6-phase bench; the journal
  digest and every terminal state are identical, PIR-BIN-023).
- R1/R2/R4 read-path wins from the earlier post-0.3.1 pass are included.

### correctness

- Windowed sessions (paged / live-trimmed) no longer graft abandoned-branch
  rows into the model context: the broken-chain bridge is whole-file only and
  both projection walkers agree on the same window (PIR-BIN-101, with the two
  adversarial-review residuals PIR-BIN-102/103).
- The park guard compares the slice identity the token was minted under, so a
  widen followed by a re-trim into a new window can no longer accept a
  stale-base proof (PIR-BIN-104).
- The R7 snapshot cache can no longer splice stale text across a same-path
  reload or across manager instances (process-global storage generation, cache
  drop on swap), and an empty cached aggregate falls back to a full render
  (PIR-BIN-105/106/108).
- A session replacement reports upstream's per-operation reason on every event
  — `new` for a fresh session, `resume` for any opened file, including one
  parent-linked to the outgoing session — and emits neither `session_tree` nor
  a drain-time `queue_update`; the fork flavor is the clone/fork-at-current
  caller's explicit seam, never a file-shape inference (PIR-BIN-049,
  PIR-BIN-110). The clone seam runs upstream's FULL fork lifecycle —
  `session_before_fork {entryId: current leaf, position: "at"}`, cancel-able,
  then `session_shutdown`/`session_start` with reason `fork` — closing the
  recorded PIR-BIN-049 residual; no replacement emits `session_tree` at all
  (`navigateTree` owns it).
- The `--mode json` print host claims its session-control actions; ephemeral
  runs keep `ctx.newSession()` in memory and a storage-less fork rejects with
  upstream's message inside the call (PIR-BIN-052 residual, PIR-BIN-107).
- Extension `setStatus`/`setWidget` rows appear at interactive startup like pi,
  and a startup-queued `sendUserMessage` starts its turn at startup
  (PIR-TUI-042/043).

### tui

- Kitty image crop/re-emit for a scrolled placement is ported with byte parity
  (upstream `cropKittyImageLine`, `terminal-image.ts:471-483`), closing drift
  rows 15/16.
- A resumed session's transcript no longer appears a full second after the
  ready frame: the worker wake flag is cleared BEFORE the drain, so an attach
  replay queued during the first frame's paint renders on the next pass
  (ConPTY probe: gap 1.00 s → 0.12 s on the debug build, PIR-TUI-024).

### docs

- The default tool loadout is documented as the decided superset it is: 22
  tools in a full build (9 core + 13 default-active builtins), with the
  `efficient` profile / `--tools read,bash,edit,write` parity levers and
  `--no-extensions` spelled out (PIR-BIN-062/063 closed as documented
  deviations; the superseded feature contract, performance profiles and the
  system-prompt audit §4.1).

### tests and infrastructure

- The harness map was re-verified row-for-row, stale target counts corrected,
  and the generator's `-Check` now itemizes drift per artifact (PIR-QE-002).
- Timing flakes were root-caused with stronger contracts instead of widened
  timeouts (PIR-QE-001).
- Randomized adversarial wire corpora (776 events) pin byte identity across
  both event faces.
- `clipboard-win` 5.4.1 → 5.4.3 (PIR-BIN-025).

## 0.3.1 (2026-11-13)

A/B parity pass against upstream `pi` 1.4.0 (TUI, CLI, sessions, providers,
streaming, SDK) plus a Windows portability pass. No breaking changes;
The resource bounds this release makes visible are documented on the pages of
the features they apply to.

### performance

- Compaction decides on the same request-projected context floor pi uses: the
  declared tool schema and prompt units are counted once instead of twice. A
  26-turn script now compacts 8 times instead of 24 (pi: 8); at 1000 turns
  both sides compact 332 times at the same trigger point.
- The TUI no longer self-drives a repaint loop while scrolled up: a dirty
  frame whose windowed band did not move schedules no next timer (measured
  97–99% CPU sustained → idle).

### tui

- Terminal scrollback is no longer cleared while the TUI is in use. Repaints
  for a shrunk or windowed viewport emit `ESC[2J` + home but never the
  destructive `ESC[3J`; a frame that starts above the window renders the full
  transcript; the bounded transcript window (512 entries / 4 MiB) announces
  truncation instead of silently dropping rows (see `docs/tui.md`,
  "Intentional deviations from upstream").
- The startup header's key hints collapse to the single compact row again and
  still expand on demand; an extension `setHeader` widget still replaces the
  built-in header.
- `/hotkeys` reports the live bindings (for example `ctrl+p / alt+p` for the
  model cycle and `ctrl+q` for follow-up) instead of stale literals, and the
  footer renders the thinking level actually resolved for the session model.
- Provider failures no longer show the internal `non-retryable provider
  error:` marker in front of `HTTP 500:`/`HTTP 401:` text; retry behavior is
  unchanged.

### cli and sessions

- `pir print` with an explicitly selected print surface treats a bare
  positional argument as the prompt: `pir print --mode json "version"` issues
  a model request instead of running the `version` subcommand.
- A resumed session sends exactly one system prompt; a stored system row is no
  longer concatenated with the live rendering (request 2219 → 1731 chars).
- `abort` answers only after the run settles, so a prompt sent immediately
  afterwards is queued in order instead of being rejected during the
  14–230 ms settling window.
- `fork {entryId}` swaps in a new session file whose header carries
  `parentSession` = the source file and whose rows are the root→target path,
  instead of moving the leaf inside the source JSONL. The fork now survives a
  restart, `get_state.sessionFile`/`sessionId` change, and the source file is
  never appended to again; `/fork`, the RPC `fork` command and
  `AgentSessionRuntime::fork` all go through the same seam.
- A malformed `settings.json` degrades to defaults with exit 0 and one
  warning (previously every non-interactive command exited 1); per-subsystem
  detail for the same problem is now log-only (`--verbose` /
  `RUST_LOG=debug`) instead of repeating the line.
- Provider `maxRetries`, the retry delay cap and `timeoutMs` are wired:
  `maxRetries: 0` sends 1 request instead of 3, `maxRetries: 3` sends 4, and a
  1 s `timeoutMs` times out at ~1.1 s.
- A close-delimited SSE stream that ends without a finish reason is reported
  as `Stream ended without finish_reason` instead of a silent success.
- `--mode json` exits 1 when no provider can serve the request (pi parity).
- `--thinking` is applied without `--model` too, and clamped to the model's
  supported rungs before the first request (`max` → `high` on models without
  a `max` rung).
- `--no-session` history trimming (1024 messages / 100k tokens) is announced:
  one `history_trimmed` event carrying `droppedMessages`, `retainedMessages`
  and `totalDroppedMessages`, one matching stderr line, and no event for
  persisted sessions.
- `@file` mentions keep pi's rules: a missing file is an error, and skipped
  context files are reported instead of silently ignored.
- A context file that is skipped (over the 1 MiB cap, or not valid UTF-8) is
  now reported as a warning instead of vanishing silently.
- File tools accept workspace-internal `..` segments (`src/../src/main.rs`);
  paths that actually escape the workspace root remain refused.
- The request's `tools[]` array follows the active-set order instead of being
  re-sorted by name, so it matches the order the `<tools>` prompt section
  lists.
- `bash` composes `PATH` in the dialect of the consumer (POSIX for MSYS
  shells, native form for Windows executables), so `node` and other native
  programs are found from MSYS bash again.
- `--continue`, `--session <id>` and `--resume` match the session cwd
  case-insensitively on Windows, so a differently-cased drive letter or
  directory spelling no longer starts an empty history.

### windows

- `write`/`edit` preserve the spelling stored in the directory entry, so
  editing `MixedCase.txt` through `mixedcase.txt` no longer renames the file
  on disk.
- Tool errors use stable English text plus the OS code instead of localized
  system strings (`Cannot write 'x': permission denied (Access is denied; os
  error 5)`).
- A project file whose name collides only by case (`AGENTS.md` /
  `AGENTS.MD`) is diagnosed once, not twice.

## 0.3.0 (2026-11-11)

### performance

- Added the opt-in `performance.profile = "efficient"` (or
  `PIR_PERF_PROFILE=efficient`) with a core-four default tool loadout, bounded
  tool-result text, soft/hard turn budgets, a cumulative token budget, and
  prompt-cache support. The default `balanced` path keeps the historical
  behavior unchanged.
- Removed a per-turn completed-turn clone on the session hook path, made
  multi-tool batches participate in the degenerate-loop guard, and added a
  high-water resident-session cap to `pir-phone-server` (offline sessions
  hydrate from redb; online/subscribed sessions are never evicted).

### builtin:memory

- New native `memory` builtin embedding `cm-memory` 0.3.0: one `memory` tool
  over the full `cm` CLI action surface (recall/brief, remember/append/absorb,
  frames, governance, audit, explore/wiki, checkpoint/reindex/verify/import/
  export), the `/memory` command, adaptive `input` auto-recall
  (`auto|always|off`, score floor), optional stable `before_agent_start` brief,
  and checkpoint/shutdown flush. No external `cm` process is spawned.
- Per-session store defaults to `<session-file-dir>/cm`, with
  `workspace`/`agentDir`/`path` modes; settings live under the `memory` key.
- Hardened writes: model `remember`/`append` cannot self-assign `verified`
  trust or create `frame`/`feedback`/reserved-scope records; embedded imports
  enforce the source policy, cap trust at `imported`, regenerate ids and strip
  supersede/merge metadata. Source anchors/snippets/audit reads are confined to
  the canonical project root.
- Added memory_builtin integration tests plus a 3-agent cross-review pass and
  a post-fix A/B report (results summarized in `docs/memory-builtin.md` §8).

### pi-phone central relay

- New standalone `pir-phone-server` workspace member: a multi-user
  information proxy that stores users/devices/session metadata and relays
  phone commands/events to agent processes. It does **not** execute agents or
  tools; `pir` stays the local agent runtime.
- User personal access tokens and per-device tokens (`SHA-256(token+pepper)`,
  revocable), with user/device/session catalog API, paginated sessions, and
  per-user isolation.
- Agent protocol: outbound WSS `/agent` hello / `frame` / `command` / `resync`
  with request-id rewriting and targeted response routing; phone protocol:
  `/ws` with subprotocol auth, multi-client fan-out, and session selection.
- The native phone plugin now supports `/phone-start <ws(s)://server>
  [device-token] [--device-name]` as the remote-only agent client.
- New PWA login/setup flow stores the central server URL and token per server;
  chat/session frames are relayed through the central server.
- PWA device management page: list devices, create a device token (shown
  once), copy/revoke it; catalog pagination supports "Load more sessions".
- PWA v1 layout: restrained American-minimal surfaces, persistent session
  sidebar on desktop, drawer on mobile, sticky composer, no bottom navigation
  or header chip clutter. Session rows are single-line; settings, devices and
  session controls are center-column pages rather than modal sheets; login is
  a page. Light, dark and follow-system appearance plus a persisted
  Show/Hide Thinking preference are available in Settings.
- The phone `SessionPool` is wired end to end: parallel children register as
  `active-session-N` catalog rows, appear in the single-line session list, and
  prompt/model/thinking/abort/tree commands route to the selected child.
- Device revocation now closes the live agent WebSocket immediately; the new
  `device_revoke_closes_the_agent_socket` regression test covers it.
- Agent hello/status negotiate capabilities (`session-pool`,
  `extension-ui.v2`, `custom-events.v1`). Plugins can opt into namespaced
  `phone.custom.*` events via `PI_PHONE_CUSTOM_EVENTS`; frames are size-capped
  and re-emitted to the PWA as `pi-phone-custom` DOM events.
- `extension_ui_request` now covers status/title/widget/working-message/
  working-visibility/editor/theme/footer/header/working-indicator/
  hidden-thinking-label projections in addition to notify and dialogs.
- The `subagent` tool now renders a dedicated child-agent panel in both the
  TUI and PWA: agent/task/status plus the child transcript, tool calls, usage
  and errors stay inside the subagent block instead of being mistaken for the
  main assistant transcript.
- Server hot paths use shared `Arc<str>` broadcast lines, status-diff
  throttling, reverse B-tree catalog reads, `O(1)` health counts, compact
  bincode metadata rows and zero-copy static responses. `/api/metrics` exposes
  registry counters and RSS/VmHWM.
- Added `examples/load_test.rs` / `scripts/phone_server_load.sh`: 10k catalog,
  100-client fan-out, agent-resync reconnect, 1M-session RSS/peak RSS, cache
  and CPU measurements.
- HTTP proxy endpoints for session history and model lists through the agent's
  WebSocket (`/api/sessions/:id/messages`, `/api/models`); quota remains
  agent-side.
- Updated-at session index plus batch session upsert; 10k-session catalog
  page load is covered by `tests/load_catalog.rs`.
- Added repeatable server benchmarks (`examples/bench.rs`,
  `scripts/phone_server_bench.sh`) and stress/scenario tests: 50-client
  fan-out, 400 KiB and multi-MiB snapshots, slow-consumer isolation, client
  reconnect with agent resync, agent disconnect/reconnect.
- The relay stores only account/device/session metadata and the latest small
  status line; transcripts, snapshots, tool output and images are forwarded
  and dropped. Compact bincode rows keep a 1M-session catalog at ~617 MiB
  peak RSS. Agent connection ids prevent a stale socket from unregistering its
  replacement.
- Removed the legacy embedded HTTP/WS phone server, embedded browser assets,
  Tailscale Serve management, and runtime-state files. The native phone plugin
  is now remote-only; `phone` feature dependencies shrink accordingly.
- `--allowed-origin` now configures both WebSocket Origin checks and CORS for
  external PWA deployments; `/api/quota` proxies the agent-side quota RPC.
- Documentation: `docs/phone-server.md` and
  `scripts/phone_server_check.sh`.

### fixes

- Fixed the release-mode `python` crash: the tracing global allocator now
  returns a dangling pointer for zero-size layouts in `alloc`/`alloc_zeroed`
  and stops forwarding the matching `dealloc`/`realloc`, instead of tripping
  the non-zero-size `assert_unchecked` in core's blanket `GlobalAlloc` impl.
  `pir python -c "print(42)"` is now 10/10 EXIT 0 in release (previously
  EXIT 3221226505), with `PIR_ALLOC_TRACE` on or off.
- `LoopOptions::prepare_next_turn_needs_completed` now defaults to `true`,
  matching its own doc contract: `AgentTurnContext` always carries the
  completed `message`/`tool_results`, so a `prepare_next_turn` hook that reads
  them no longer gets an empty snapshot unless a caller opts out.
- The TUI search box now consumes burst input: a console burst of 8 or more
  characters, which the terminal coalescer rewrites into one paste event while
  a search is active, is inserted into the query character by character
  instead of being swallowed. Fast typing or pasting into the find bar no
  longer drops the input.
- Test contracts reconciled with the shipped behavior: inline `#[cfg(test)]`
  modules under `src/` are down to the original 8 grandfathered files (20
  files' modules moved to `tests/suites/*_units.rs`, 37 tests preserved
  verbatim); `tool_search` activation is asserted to be visible to the very
  next call of the same run, and paged `transcript()` is asserted to widen
  (2,288 total / 1,400 unique / 888 duplicate-by-id).

<!-- Add user-visible changes for the next release here. The release workflow
     requires the `v*` tag to equal the `[workspace.package].version` in
     Cargo.toml (v0.3.0 -> 0.3.0), and the same value is recorded in
     .migration-info. -->

## 0.0.2 (2026-11-08)

### 2026-11-02

**Memory**

- Session listing scans oversized single-line files through a 1 MiB line
  window (`memchr`, size-adaptive reader): peak RSS for 100 sessions with a
  256 MiB outlier drops from 799.4 MB to 2.12 MB (−99.7%), and median listing
  time from 636.77 ms to 407.60 ms (−36%).
- Printing a 100 MB session no longer clones the full projection or builds a
  request-sized JSON tree: paged prompt context is built without widening,
  OpenAI request bodies of 8 MiB or more stream from a temporary file, and
  messages replay lazily (16 B/element). Widen peak RSS falls from 973.6 MB to
  206.8–215.7 MB (−78%); compaction of a fully resident 100 MB session from
  563.2 MB to 426.3 MB (−24.3%).
- TUI startup peak for a 2 MB session falls from 81.9 MB to 72.1–72.6 MB
  (−11–12%) by deferring shell-pool prewarm and deduplicating the settings
  snapshot.
- A minimal JS extension adds about 25 MB (TUI peak 72.0–72.5 → 97.3–97.5 MB),
  but only 2.31 MB is live heap; the rest is QuickJS code pages and thread
  stack. Without JS plugins no QuickJS runtime is created, and the prelude
  inflate buffer is now exactly sized.
- Message slots shrink from 592 B to 408 B: `AssistantMessage.deferred` and
  `ToolResultMessage.nested_calls` are boxed optionals (400 B each), saving
  ~14 MB on a 100 MB transcript without changing the JSON wire shape.

**Performance**

- Eight SDK criterion benchmarks (`benches/sdk_benchmark.rs`) cover build,
  prompt roundtrip/streaming, transcript, attach and event paths.
- SDK fast paths: non-streaming prompts skip per-delta event projection, the
  session-event bridge subscribes on the first streamed prompt, and metadata
  reads use leaf-path accessors instead of building projections.
- Widen wall/CPU time is down 34%.

**Extensions and Hooks**

- All 49 native events are wired end to end, validated through one
  `is_known_event` that accepts pir's synthetic session-event names.
- Native fan-out honors `cancel`/`block`/`handled`; `before_provider_request`
  results chain into the request; `session_before_*` `Generic` results apply
  field overlays and respect `cancel: true`. A mutation-only handler that
  returns `None` no longer gets an earlier handler's replacement re-applied
  over its in-place payload edit.
- `/reload` runs exactly one lifecycle: `session_shutdown{reload}` →
  `on_reload` → JS reload → `session_start{reload}`.
- `terminal_input`, `on_init`/`on_reload`/`on_shutdown` and synchronous
  `on_context`/`on_session_context`/`status` callbacks are panic-isolated;
  `on_init` runs before the first terminal chunk and on read-only entry
  points.

**SDK and examples**

- Ten runnable SDK examples plus `scripts/run_examples.sh`: offline examples
  need no network or credentials, and each declares only its required
  features.
- Every example runs on a 64 MiB thread, so `cargo run --example …` works on
  Windows/GNU's 2 MiB main stack.
- `--no-default-features --features sdk` builds are clean again; the SDK
  quickstart is now a complete external-consumer program.

**CI**

- CI is split into lint (fmt, clippy, SDK feature matrix, doctests, examples),
  a Windows full test suite, and a Linux lib+bins subset; benchmarks run only
  manually via `scripts/run_benchmarks.sh`.
- Lint suppressions fall from 144 to 36 outer `#[allow]` in `src/`
  (`too_many_arguments` 70 → 0 across `src/` and `tests/`) via struct-based
  parameter refactors; new suppressions are not accepted.

### 2026-10-29

**Core**

- Print/RPC/server and the SDK `AgentBuilder` default to a 1,000-turn
  per-prompt cap (`PIR_MAX_TURNS` overrides the CLI hosts; raw
  `CreateAgentSessionOptions` stays at 100); the TUI keeps its 100-turn cap.
- Durable JSONL storage flushes each append before `commit` returns, so an
  immediate read or reopen always sees the complete commit marker even with
  `fsync` off.
- Extension shim blobs are embedded from canonical LF source bytes, so the
  byte-exact shim gate is identical on Windows and Linux checkouts.

**Performance**

- Provider catalog parses once and is not cloned/serialized for builtin-only
  startup (debug print/TUI first frame roughly halved); large-session
  projection/compaction peaks cut by 22–34%.

### 2026-10-27

**Packaging**

- The crates.io package is `pir-sdk`: the library is imported as `pir`, the
  executable is `pir`; `cargo install pir-sdk` installs the `pir` binary.

**Core**

- Server session listing snapshots metadata under the registry lock and scans
  the directory off-lock; persisted-session attach opens/parses/prepares in one
  blocking task, with the session cap checked at insert.
- A service-update receiver that falls behind the broadcast ring (`Lagged`)
  gets a full snapshot for every subscribed live session instead of a gap.
- Client pending-request ids are retired on response, error, timeout or caller
  drop; transport teardown clears buffered updates/frames and the pending table.
- Compaction widen/projection and server attach run on the blocking pool.
- Server security caps: 128 connections, 64 MiB connection body, 256 sessions,
  64 subscriptions; `PIR_SERVER_MAX_SESSIONS`/`PIR_SERVER_MAX_SUBSCRIPTIONS`
  raise the limits. Delta path dictionary capped at 4096 ids; provider event
  streams stay bounded (32 events, producer backpressure).

**Runtime**

- `env_client`: 60 s daemon start + `hello` deadline, 30 s per frame write,
  5 s ping / 30 s silence teardown.
- `pir rpc`: dedicated threads for the stdout writer and each prompt run;
  16 MiB per input line; at most 16 concurrent commands.
- TUI: idle poll sleeps 750 ms (16 ms while work is in flight);
  `PI_TUI_WRITE_LOG` stops at 64 MiB with one truncation marker.
- Env daemon admits 32 concurrent long requests, overridable 1..=256 with
  `PIR_ENV_DAEMON_MAX_LONG_REQUESTS`.

**Extensions and MCP**

- A runtime generation releases child processes, worker threads, fetches, HTTP
  servers, bodies, net sockets, `fs.watch` threads and fds on `/reload`/shutdown.
- MCP image blocks and image-MIME resource blobs become real image content;
  binary/over-cap text goes to owner-restricted spill files. Spill names carry
  the owning pid; sweep reclaims only this process's files or a dead pid's;
  stdio servers escalate to SIGKILL after the grace period.
- `terminal_input`: 5 ms inline wait, deferred decision (later input queues
  behind it), late answer applies to the original chunk, 5 s fail-open backstop
  (`PIR_TUI_TERMINAL_INPUT_BUDGET_MS`, capped 60 s).
- `provider:refreshModels` runs at most once per provider definition per
  10 minutes; first sight or a changed definition refreshes immediately.
- Phone bridge caches bounded (4000 messages, 64 live tool entries per
  session); image store capped at 64 MiB with a 2 h TTL, pruned on read.

**CI**

- Two workflows (`ci.yml`, `release.yml`); release version derived from the
  `v*` tag; the CI gate is one Linux+Windows matrix job running fmt, clippy,
  doctests and eight sequential nextest groups per OS (group 1 also runs the
  lib/bin unit harnesses).

## Older releases

- **0.0.1 (2026-10-28)** — first release under pir's own semantic version;
  upstream mapping in `.migration-info` (pir 0.0.1 = upstream pi 1.4.0).
- **1.4.0 (2026-10-26)** — version parity with upstream pi 1.4.0
  (`38ff99177f`); package version reaches every metadata surface. Fixed
  truncated-assistant/tool-result persistence pairing (upstream #11227),
  `/compact <instructions>` survival through paged compaction, per-leaf
  settings recovery, and a 1 MiB `RpcClient` stdout-line bound.
- **Unreleased (2026-10-19)** — added `pir grep|sed|python` with transparent
  system-tool fallback, the `brush` embedded-shell feature, and the
  `mcp.json` `builtinTools` flag.
- **1.1.0 (2026-10-10)** — full Rust equivalent of pi v1.1.0-era upstream
  (`ce950d78f..f1b2e77f5`): 42-provider catalog, 9 OAuth flows, all protocol
  adapters, session-format interop, QuickJS extensions, builtins, shell pool,
  TUI parity, typed SDK. Deviations are archived in MAPPING.md.
