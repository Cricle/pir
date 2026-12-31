# TUI

pir's interactive TUI is a crossterm port of upstream's pi-tui components (there is no `ratatui` dependency; the
frame is a hand-rolled diff painter over crossterm): multiline editor with kill-ring/undo, streaming transcript
(markdown + diff + tool renderers), dialogs, selectors, autocomplete, and alt-screen mode.

> **Source location (2026-11-21):** the TUI is the `pir-tui` crate
> (`crates/pir-tui/src/`); references below use the historical `src/tui/...`
> spelling. The facade re-exports it as `pir::tui` behind the `tui` feature.
> See [`architecture.md`](architecture.md).

## Layout

- **Editor**: multiline input, `!` prefix enters bash mode, kill-ring (ctrl+u/ctrl+k/ctrl+y, alt+y rotation), undo,
  `@file` autocomplete for paths, `/` autocomplete for commands, history (`up`/`down`), page scrolling.
- **Transcript**: assistant messages stream with markdown rendering; tool calls render as cards (title line + live
  output for shell tools + status tail `(exit N)` / `Took Xs`); compaction and notices render as bordered entries.
- **Alt-screen** (default fullscreen `tuiMode`; cycle the `tui-mode` row in `/settings`): scrollable viewport
  with search (`ctrl+f`, not `/`), selection copy, and a scrollbar; upstream scroll geometry (maxScrollTop clamps).
- **Image preview**: `/image <path>` renders a local PNG/JPEG/GIF/WebP with the resolved inline-image protocol when
  there is one (`terminal.images` or detection, including `PI_IMAGE_PROTOCOL`; Kitty transcodes non-PNG payloads),
  otherwise as a half-block truecolor preview (up to 20
  rows, `terminal.imageWidthCells`, default 60 cols). `terminal.showImages: false` (or a slim build without the
  `image-protocol` feature) renders the upstream text fallback `[Image: <path> [<mime>] <WxH>]`, with the read or
  decode error appended. A relative path resolves against the active session cwd. `/image` with **no** argument
  previews the newest attached image the composer still carries (`/image` after a paste is the "check it before
  sending" step); with no chip present it prints the usage line.
- **Attached images are chips, not paths**: a pasted bitmap (or a copied image *file*) enters the composer as an
  atomic `[image #1]` chip. The temp path stays in the editor's paste registry and is expanded back to the
  `@"…"` prompt reference only on submit, so the worker's `expand_prompt_file_args` path is unchanged. The chip
  behaves like a `[paste #N]` marker: arrow keys step over it as one unit, backspace deletes it whole and frees
  its id, and undo restores it.
- **Your own images render**: a submitted image appears in the transcript as its preview rows under the user
  bubble, and a `/resume` replay rebuilds the same previews from the session's image blocks. An attachment's
  path never appears in a transcript row: `@"<tmp>/pi-clipboard-<uuid>.png"` and the model-facing
  `<file name="…"></file>` marker both fold to `[image <stem>]` for display only — the text sent to the model and
  the session file are untouched.

## Mouse & selection

Mouse capture is enabled only in fullscreen alt-screen mode (upstream `EnableMouseCapture`: button + motion
tracking, SGR encoding, `?1000h/?1002h/?1003h/?1006h`); regular mode uses the terminal scrollback.

On Windows the console can drop the record carrying a mouse report's `ESC`, so `[<Cb;Cx;CyM|m` arrives as per-byte
key records. `StdinGate::claim_console_mouse` (default on Windows) holds plausible prefixes for the 50 ms sequence
window, ignores the paired key-up record, and emits `Event::Mouse`; a run that cannot become a report (`[x`, a
terminating byte before the third parameter, a shape outside the button grammar, window expiry) is released as
typed input, so no byte is swallowed or invented. Only Windows pays. Locked by
`scripts/tui_conpty/scenarios/s34_console_mouse_no_typing.py`.

What works:

- **Wheel** scrolls the transcript viewport: one notch moves `fullscreenWheelScrollLines` (`"auto"` accelerates a
  fast spin up to six lines, a number is fixed, clamped 1..=100); Alt+wheel moves 5×. A wheel over the dock still
  scrolls the transcript (upstream primary-scrollable fallback); with a dialog/selector overlay focused only the
  wheel is routed.
- **Drag selection**: press left and drag; selection copies on release (`fullscreenCopyOnSelect`, default on) with
  a `Copied!`/`Copy failed` flash. Double-click has no special behavior. Selection covers everything painted —
  transcript and dock rows (editor, footer, open dialog/selector) — via `TuiCore::screen_row_to_buffer_row`.
  Copied text matches on-screen cells: ANSI styling stripped, columns counted over grapheme clusters, wide CJK
  cells kept/dropped whole.
- **Scrollbar** (`fullscreenScrollbar`, fullscreen alt-screen only — regular mode keeps its terminal scrollback and
  never reserves a column or paints a bar, `"always"` included): `"always"` reserves the transcript's last column
  and paints track + thumb; `"hidden"` never paints; `"auto"` (default) shows the transient bar when the transcript
  overflows *and* a scroll gesture happened in the last second (1000 ms fade). The thumb moves with the viewport
  (wheel, page keys, search jumps).
- **Search** (fullscreen only; `ctrl+f` on native Windows/WSL, `ctrl+shift+f` elsewhere — `tui.altScreen.search`)
  highlights matches; the box renders at the top of the transcript. Windowed search caches the
  ANSI-stripped corpus per row keyed by content, so only changed rows are re-parsed and an unchanged frame does no
  corpus work (`SearchFrameCache` in `altscreen_search.rs`). Expanded shell-tool output previews read the spilled
  file as a read-only `memmap2::Mmap` (`tui/spill_preview.rs`, `session`-gated; empty/failed-map/non-UTF-8 or
  >8 MiB fallback bodies make the preview unavailable and the in-memory tail renders as before — a 58 MB spill
  previews in ~1.0 ms vs ~59 ms for a whole-file read).

Typing a complete `[<Cb;Cx;CyM` shape is claimed as mouse (the price of ESC-less support); the ESC-prefixed
spelling (`PIR_TUI_VT_INPUT` on, the Windows default; Unix terminals always) keeps the byte-decoder path.

**Fast typed bursts become one paste.** The Windows console delivers a fast run of keys as per-character records in
one drain window; a run of `CONSOLE_BURST_MIN_CHARS` (8) or more printable keys (or any run containing a line feed)
is rewritten as one `Event::Paste` so the editor inserts it once instead of re-running autocomplete per character.
The coalescing is skipped while a selector or an open transcript search owns the focus, and while a dialog that does
not accept text is open, so those surfaces keep per-key semantics. An open search box consumes a paste chunk by
expanding it into its query (`paste_into_search`, the upstream focused-component `handleInput` behavior) instead of
swallowing it — PIR-TUI-023 fixed the dropped-burst bug.

Mouse behaviors beyond wheel/selection:

- **Scrollbar scrubbing**: a left press on a visible track grabs it, jumps to the pointer, scrubs on move and ends
  on release; overlay focus blocks the family (wheel excepted); a press on a hidden `"auto"` bar reveals it and
  falls through to selection.
- **Hover-active thumb**: `█` is hover-only; hover keeps `"auto"` alive without a timer; leaving starts a fresh
  linger.
- **"↓ Jump to latest message"**: painted on the clip's last row when scrolled away or pinned by search; a click
  returns to the bottom and resumes follow.
- **Search box**: three-row top-right overlay with hover-underlined clickable prev/next (`↑ Shift+Enter · ↓
  Enter`, bare arrows when narrow).
- **Windows right-click paste**: a bare secondary press outside VS Code returns `AltMouseRoute::PasteClipboard`;
  the clipboard is fed through the gate as one bracketed paste into the focused component.

The `tui.altScreen.*` chords (`bottom: ctrl+end`, `top: ctrl+home`, `search: ctrl+f` on native Windows/WSL else
`ctrl+shift+f`, `searchNext: enter|ctrl+g`, `searchPrevious: shift+enter|ctrl+shift+g`, `searchClose: escape`, plus
half-page/line scroll and previous/next prompt) are registered ids in the keymap registry, so a settings override
resolves through the same snapshot as every other binding and `/reload` refreshes the alt-screen router. The
`ALT_SCREEN_KEYBINDINGS` table in `src/tui/altscreen_search.rs` keeps the upstream-verbatim default rows the router
applies when no keymap is installed (tests, hosts without settings); painted labels (`key_display_text`) show the
default spelling rather than a settings override (the label seam has no live map).

**Legacy X10 reports** (`ESC[M` + 3 bytes) are decoded like upstream's `parse_csi_normal_mouse` and fed through
`decode_input_sequence`. The **ESC-less** X10 tail is deliberately not claimed: `[M` + 3 bytes is indistinguishable
from typing, and the Windows console only drops the ESC whose loss matters in SGR mode.

**OSC-8 hyperlinks** are clickable: `osc8_link_at_column` finds the link at a column; the URL is captured on left
press, cleared by any drag, and opened only for a click (release cell == press cell; no modifier gating), consuming
the gesture (`AltMouseRoute::OpenUrl` → `open_browser`, the helper the MCP OAuth flow uses). The markdown
renderer emits the run when `global_hyperlinks()` is on (pinned by `terminal.hyperlinks` at TUI start), else `text
(url)`; wrapped links stay clickable and a link clipped mid-run closes before the ellipsis.

Still different from upstream: in the windowed transcript (huge sessions) the band stays bounded, so search needing
older history runs a **bounded backward walk** — probing resident unmaterialized entries, then paging older
history off disk (the `LoadOlder` read scrolling up uses) until it finds a matching page, reaches session start, or
hits its bound (16 pages / 4 MiB). The box shows `…` while a walk is live; "No matches" only when the whole
session was searched, "No match so far" when the bound stopped it; `n/m` counts matches brought into the band. A
new keystroke supersedes the walk, Esc aborts it, and a late page reply still loads as ordinary history but cannot
complete the walk (`altscreen_search::SearchWalk`). Prompt navigation stays over the materialized band; on Windows
a late reply-shaped run (`[?61;…c`) still reaches the editor (`stdin_buffer` docs).

## Tool cards

Each tool call renders via its renderer: `bash`/`powershell` (`$ cmd` / `PS> cmd`), `read` (path + line range),
`edit`/`write` (path + diff), `grep`, `find`, `ls`, MCP (`mcp__server__tool`), and extension renderers. Shell
output streams live (throttled rolling snapshots, upstream `emitOutputUpdate`). A background call (`background:
true` on any tool) keeps its card running past the turn; the status line carries `bg: N` and the card flips to real
output when the call settles.

Extension renderer, widget, footer and header factory callbacks run on the TUI main thread with async `ctx.ui`
suppressed (`has_ui=false`): `ctx.ui.select/confirm/input/editor` resolve `undefined` immediately instead of
queueing a dialog whose only drainer is the blocked renderer thread. Synchronous UI (`notify`, `setStatus`,
`setTitle`, editor text) keeps working.

## Activity overlays

Builtin activity surfaces use the same native `ctx.ui.custom` overlay slot as extensions, so they are modal only
while open and never take a permanent frame row beyond their compact dock widget.

- **`/todos`** opens the task list. `↑`/`↓` select, `enter` expands description/owner/dependencies, `space`
  advances `pending → in_progress → completed`, `d` tombstones the task, `esc` closes. The always-visible
  `todos` widget stays capped at 12 rows; `ctrl+shift+t` toggles its one-line summary.
- **`/subagents`** (or `ctrl+shift+a`) opens the live/recent subagent list. Rows show agent, mode step, state,
  elapsed time, turns and tokens. `↑`/`↓` select, `enter` expands the task/model/usage/output, `x` aborts the
  selected running child (a per-run `AbortSignal` combined with the parent's), `esc` closes. A compact
  `subagents` widget appears only while work is running or for 12s after a finish.
- **Notifications.** Subagent start/finish/abort and background tool completion append one-line transcript
  notices. A parallel batch emits one aggregated start notice instead of one per child. Native plugins queue
  presentation notifications even when the session has no JS runtime; with a JS runtime the same values ride
  its bounded notification queue. The full subagent/background result still lands in its normal transcript
  block.

## Session modes

`/mode` switches the current session's working mode. It is user-triggered; the model cannot enter or leave a
mode. The command is registered by the `mode` builtin — the mode *host*. The modes themselves are contributed
by plugins: `builtin:foreman` and `builtin:plan` ship as builtins, and any native plugin can register its own
with `ctx.register_mode(ModeDefinition::…)`, which `/mode <label>` then accepts. The host owns the active mode,
the approval queue, the journal, the execution contract and the `MODE:`/`PHASE:` cells; a definition says only
how the session behaves while its label is active (prompt section, read-only allowlist, initial phase).

`/mode --json` prints the registry as JSON (`{mode, labels, phase, phases, definitions}`), so a script can ask
what this build supports and what each mode may do without parsing prose.

### Normal mode: the session band

Normal is the baseline (no `MODE:` badge), but it is no longer a blank slate: a lightweight band appears under
the editor whenever the session has something to say. Its segments, in priority order, are the approved plan's
`x/y steps`, the verification checks (`1 check (flag)` for `--check`, `1 check (plan)` for an approved plan's
acceptance commands — one segment, never two counts), pending approvals (`2 approvals`), the todo widget's
`todos x/y`, a medium/large lane (`lane large`), and the running tool (`running bash`). A segment that does not
fit the terminal width is dropped rather than clipping the row, and the row always ends with its panel chord:
`ctrl+shift+m` for the session panel, or `ctrl+shift+n` while an approved plan is still executing (the
checklist the user wants to reread lives in the plan panel). When every segment is empty the band is cleared, so
an idle plain session stays one row shorter.

The todo counts arrive over the `todos_progress` bus channel (`builtin:todo` publishes `{done,total,
inProgress}` on every repaint), and the running tool comes from `tool_execution_start`/`tool_execution_end`;
nested subagent calls are ignored so the top-level tool that started them keeps its name.

`ctrl+shift+m` opens the session panel in normal mode. It reports what the band compresses — now/idle, lane,
checks with their source, plan status, todos, and the approval queue — and the queue is decidable in place:
`↑/↓` (or `j`/`k`) selects, `a` approves, `d` denies, and `r` opens the editor for a plan denial's feedback.
Esc closes. The same band and panel machinery serves foreman and plan, so the chord never moves.

The editor's visible height scales with the terminal instead of a fixed three rows: `editor_rows_for` keeps 15%
of the terminal height, clamped to 3..=8 (24 rows → 3, 40 rows → 6, 60+ → 8), so a tall terminal gets a usable
compose window and a short one keeps the dock in view.

While a mode is active the host also paints a band under the editor, and that row speaks the dock's language
rather than the footer's: `Foreman · delegating · review pending · /approvals · todos 1/3 · ctrl+shift+m` —
surface name, what it is doing now, then the details. It does not repeat `MODE:`/`PHASE:` (the footer cells one
row below) and names `/approvals` instead of a count (the footer's `APPROVALS:` carries the number). The todo
counts appear here too: the band is the one surface that stays put across `/mode` switches, so a checklist
recorded under foreman must not vanish while the work runs. A setting appears only when it is not the default,
so a default session's band is just the mode, its activity and the key. The full-screen panel lists the same
state under `Now:`, adds the live `Workers:`/`Usage:`/`Last delivery:` rows and an `Action needed:` banner, and
puts `Settings:` last, because configuration is reference rather than activity.
`ctrl+shift+m` (or a bare `/foreman`) opens the foreman panel, `ctrl+shift+n` the plan panel, and the band's
hint follows the active mode.

- **`/mode foreman`** — the main agent becomes a read-only foreman/router. It plans, delegates every workspace
  mutation or command to the existing `subagent` tool, inspects results with read-only tools, and must get an
  independent `reviewer` verdict before reporting completion. The host hides every non-allowlisted tool
  declaration from the model-facing tool list (so `bash`, `edit`, `write`, `codemode`, `ctx_execute`,
  `memory`, and MCP tools are not offered), and the `tool_call` seam still blocks them as an execution fence if a
  hidden name is guessed. Worker children keep their normal tool surface; the mode does not change `subagent`
  itself. The status line shows `MODE: FOREMAN`.
- **`/mode plan`** — read-only investigation and planning mode. Mutating tools are hidden and blocked; only
  `scout`, `planner`, and `reviewer` subagents may run. The model investigates, then calls the model-visible
  `submit_plan` tool with a concrete plan (ordered steps, files to change, risks) plus a required
  `verification` array of exact shell commands; free-form prose is rejected. For a deliverable that can run
  (a program, script, or page), at least one command should execute the delivered artifact's startup and first
  execution cycle; a parser, grep, or source inspection alone is not sufficient. That tool is blocked at the gate
  and creates a plan approval. Approving switches the session to normal mode and sends the approved plan back as
  a follow-up so it is executed with the full tool surface. The plan panel opens automatically the moment a new
  plan is submitted (same surface as `ctrl+shift+n`; skipped without a UI) and decides an approval in place
  (`a` approve, `d` deny, `r` request changes); `alt+m` toggles plan mode from any mode, `/plan approve [id]` and
  `/plan deny [id] [feedback]` are the typed equivalents, and `/approvals` still works. A call the gate blocks —
  `submit_plan` awaiting approval, a direct mutation in plan/foreman mode, a pending worker delegation — renders
  on the amber `toolBlockedBg` background with a `· blocked` suffix and only its first summary line when
  collapsed (`ToolPhase::Blocked`), never on the error red.
  The verification commands become an execution contract: the run may settle normally only after a successful
  tool call for one of the declared commands (zero exit status, no error). Otherwise the host injects an
  `EXECUTION CONTRACT` nudge, up to 3 times, then settles as `PHASE: UNVERIFIED`. The first success retires the
  contract (one-shot), while the pass id and call remain journalled for audit. Denying keeps plan mode and asks
  for a revision. The plan text and decision are journalled and survive resume. The status line shows
  `MODE: PLAN` until approval or an explicit mode switch.

  Plan mode is `builtin:plan`, so it is also a worked example of a plugin-defined mode: one
  `ModeDefinition` (read-only allowlist, `plan_mode` prompt section, `Planning` phase, read-only children,
  `accepts_plans`) plus the tools. `submit_plan` additionally takes a required `tasks` array of
  `{subject, status}` steps; the submission is written to `<session>.plan.json` next to the transcript, and an
  approved plan's steps ride into the execution contract so a resume keeps the checklist. An approved run
  updates that checklist through `plan_step` (`{steps: [{id, status}]}`), so the band's `x/y steps` reflects
  the real work rather than the submission snapshot. The plan has its own full-screen panel on `ctrl+shift+n`
  (or `/plan panel`): `Plan · 1/2 steps · awaiting approval` (then `· approved <id>` or `· denied <id>` — the
  verdict comes from the journal, because the sidecar records the id at submission), the sidecar path on its own
  row, the plan prose wrapped before the checklist, one `✓`/`◐`/`○` row per step, and the acceptance commands,
  re-read every frame. The panel scrolls with `↑/↓`, `PgUp/PgDn`, `g`/`G` and keeps its key hint on the last
  row. `/plan status` prints the same thing, `/plan clear` withdraws a plan (and any still-pending approval with
  it). An approved plan executing under its contract cannot be cleared by plain `/plan clear`; `/plan clear
  --force` abandons it — the contract is cancelled (journaled as `contract_cancelled`, phase back to idle) and
  the sidecar is kept for audit rather than deleted. While plan mode is active the band adds `1/2 steps`, and
  `awaiting approval` only while a decision is still queued. The checks segment reads `2 checks (plan)`: a plan's
  acceptance commands *are* the declared checks, so they are one segment rather than two counts of the same
  commands.
- **Reviewer gate** — after any non-judge `subagent` call, the `agent_before_settle` boundary checks the latest
  judge result. Foreman's judge is the `reviewer` agent, and the gate reads two independent signals rather than
  the reviewer's prose: the model must submit a verdict with the `submit_evidence` tool (`verdict` `pass`/`fail`
  plus a `summary`, optionally `checks[]` with the tool calls the claim rests on), and the latest reviewer call
  must have completed without an error, non-zero exit or stderr. A plain `PASS`/`FAIL` first line plus evidence
  bullets is the reviewer's recommended reply; it is quoted in the report, not parsed for the verdict.
  A `fail` submission, an errored child, a failed reviewer call, or no submission injects a visible
  `FOREMAN GATE` message and continues the run. A new worker invalidates both the submission and the earlier
  reviewer call. The gate nudges at most 3 times per worker generation; when the
  budget is exhausted the run may settle but the footer becomes `PHASE: UNVERIFIED` and a warning is posted.
  A `subagent` call runs in the background by default, so the reviewer result is read from both shapes it takes:
  the synchronous `toolResult` (which only says "running in the background") and the later
  `backgroundToolResult` custom message, whose agent results sit at `details.details.results` and whose structured
  form survives the projection only in `contextEntries[].sourceEntry`.
- **Phases** — while a mode is active the footer carries `PHASE: PLANNING|DELEGATING|REVIEW|REWORK|VERIFIED|
  UNVERIFIED`. This is advisory state, not a separate scheduler.
- **Boundary composition** — `turn_end`/`agent_before_settle` results from multiple plugins compose (`continue`
  is OR'ed, `entries` concatenate) instead of one plugin's result overwriting another's.
- **`/mode normal`** — clears the mode, gate state, pending approvals, and phase, and restores the baseline
  prompt, tools, and status line.
- **`/mode`** — prints the current mode.
- **`/foreman`** — the foreman panel and settings. With a UI attached, a bare `/foreman` opens the panel;
  `/foreman panel` does the same explicitly, and `/foreman status` prints the phase, settings and pending
  approvals as text (a UI-less host gets that text for a bare `/foreman`). `/foreman report` prints the last
  delivery report. `/foreman worktree on|off` requires a clean git repository, `/foreman router
  inline|process` selects the execution backend, `/foreman approvals auto|manual` selects the approval policy,
  and `/foreman clean` removes retained worktrees.
- **Live workers, usage and the report** — the subagent activity board publishes its runs on the
  `subagents_progress` bus channel; the band adds `workers 1 running · 2 done` and `84k tok` segments from
  those rows plus the main agent's `message_end` usage, and the panel lists one row per worker under
  `Workers:` (`◐ worker · task · running · 12.3s · 3 turns · 4.2k tok · last line`) and a `Usage:` line
  (`128k tok (main 42k · workers 86k · cache 46% · 7 turns · $0.42) · context 34%`). An `Action needed:` /
  `No action needed` banner heads the panel (pending approvals, an UNVERIFIED result, a ready report, or the
  foreman working). When a foreman run settles Verified or Unverified, one delivery report per
  (worker generation, verdict) is posted and kept for `/foreman report`: `FOREMAN REPORT · VERIFIED|UNVERIFIED`, `Changed:`
  files (from the workers' `write`/`edit`/`apply_patch` calls), `Verification:` reviewer verdict and evidence,
  `Checks:`, `Worktree:` branch outcomes, `Workers:`/`Main:`/`Total:` token, cache, cost and context lines,
  and `Next:`; the UNVERIFIED variant opens with `Reason:`. The gate notices (`foreman_gate`,
  `verification_gate`, `foreman_report`) render through native message renderers as titled wrapped cards
  instead of `[customType]` JSON dumps. While the panel is interactive, `j`/`k`/arrows move the marker, `a`
  approves, `d` denies and `r` denies with feedback — for worker delegations as well as plans.
- **`/approvals`** — lists pending worker delegations and opens the approve/deny dialogs when a UI is attached.
  The picker's first row is `Cancel (Esc)`: opening it to look and pressing Enter used to approve a delegation,
  the one irreversible default in the surface. Plan and worker rows both offer `Deny … with feedback…`, which
  opens the editor first and delivers the text to the model with the denial (a cancelled editor leaves the
  request queued; a bare denial still works). Worker rows name the directory the delegation will run in.
  Manual approvals block the worker at `tool_call` with a stable approval id; approving sends a trigger-turn
  custom message so the foreman retries the delegation. Denied calls do not create a worker generation; a
  denial with feedback reaches the foreman as a `User feedback:` block.
- **Durable journal** — `<session>.foreman.jsonl` stores the mode, phase, generation, reviewer call id, nudge
  count, settings, approvals, main-agent usage and the last delivery report. It is replayed on resume/reload
  and preferred over transcript scanning; a missing journal falls back to `<session>.mode.json` plus
  transcript reconstruction.
- **Worktrees** — with `worktree on`, each worker runs in a clean git worktree; successful changes are committed
  and merged back, conflicts keep the worktree and fail the task. Reviewer calls run against the merged workspace;
  FAIL is fix-forward, not an automatic rollback.
- **Process router** — with `router process`, each subagent task runs as a separate `pir --mode json --no-session`
  process with the agent body, model, and tool allowlist. The inline backend remains the default.
- Switching is rejected while a run is in progress. New and forked/cloned sessions start normal; a resumed or
  reloaded session restores its mode from the journal/sidecar. Ephemeral (`--no-session`) sessions keep the mode
  in memory only. Normal and plan sessions skip the settle payload entirely (the mode's dynamic event predicate
  only advertises `agent_before_settle` in foreman mode).

### Detached foreman

`pir foreman run "<task>"` starts a detached job (or `--foreground`) that restores foreman mode from the session
sidecar and writes the normal session transcript/journal. `status`, `logs [--follow]`, `abort`, `approve`, `deny`,
`resume`, and `clean` operate on that session. Background manual approvals are asynchronous: the first run may
settle at the blocked delegation, and `approve`/`deny` appends the decision and starts a new run. There is no
long-lived multi-client daemon or live TUI attach; use `logs --follow` while it runs and `resume` after it exits.
Both launch modes report an exhausted reviewer gate as failure: `--foreground` checks the journal before returning,
and the detached child carries `PIR_FOREMAN_STRICT_EXIT=1` so the print host exits nonzero when the phase is
`UNVERIFIED` (the job's exit status therefore fails too). A verified run still exits zero.

## Modes

- Steering: send messages while a run executes (queued, applied between tool batches).
- Esc and ctrl+c both abort a streaming run. Either chord first restores queued steering/follow-up text to the
  editor (the same `restoreQueuedMessagesToEditor` behaviour, main-screen only needs the editor); ctrl+c
  double-press exits when idle, and `/quit` exits. Esc does not cancel
  background tool calls — they end with the session (switch or exit).
- `alt+o` (or `ctrl+shift+o`) pages the most recent finished tool call's full output in the editor slot —
  `Tool output · bash · exit 0`, `Tool output · bash · done`, `↑/↓`, PgUp/PgDn, `g`/`G`, Esc. The status is
  `exit N` when the call recorded one (a user `!` block, or a truncated shell result), else `done`/`failed`;
  a finished call never reads `running`. Ctrl+O still expands every tool block; the pager
  is the targeted read for one long command. With no finished call it toggles the expansion instead of doing
  nothing.
- `/clear` is a hidden alias of `/new` (it is a session switch, not a transcript wipe; the menu shows
  only `/new`). `/new` prints `Starting a new session aborts the current run` when a run is streaming
  before it resets the transcript. `/session` is likewise a hidden info view; `/sessions` is the menu row.
- `/resume`, `/tree`, `/fork` (defaults to newest user message), `/clone`, `/export` (HTML), `/session`
  (usage/cost, hidden; `/sessions` is the menu row). `/fork` and `/clone` report upstream-verbatim status text (`Forked to new session` /
  `Cloned to new session`, PIR-TUI-019) and seed the composer with the forked-away user message.
  `/resume` lists the session directory once and filters the current cwd in memory (Tab switches to full list); it
  does not rescan files per scope. `/export` renders the session with the active theme's colors (upstream
  `themeName`) and needs a persisted session file: an ephemeral `--no-session` run keeps its transcript in
  `AgentSession.history` and has no `SessionManager` to render, so `/export` and RPC `export_html` report
  `cannot export an in-memory session (--no-session)` instead (upstream exports its live in-memory manager).
- Session tabs: `/sessions` opens a picker of open tabs and the cwd's persisted sessions; `/sessions
  new|next|prev|close|<index>|<path>` acts directly; ctrl+tab / ctrl+shift+tab cycle tabs. Only the active tab's
  session is live in the worker (switching reuses the `/resume` attach); a fresh tab's stem title becomes the first
  prompt's preview on its first run.
- Paged (huge) sessions: `/tree` and `/fork` list the whole history without widening — the skipped prefix streams
  one entry at a time and the transcript never becomes resident. The walk lives in
  `SessionManager::for_each_tree_row`; `tree_entries_streamed` maps row facts
  (`kind_hint`/`preview`/`tool_name`/labels) to the picker. Acting on a prefix row loads the file at that point;
  the session stays paged until a choice needs an entry.

## Terminal integration

OSC 11 background auto-detect for theme defaults; OSC 7501 program status (opt-in, `PI_PROGRAM_STATUS=1`);
bracketed paste; optional hardware cursor (`PI_HARDWARE_CURSOR` / the `Show hardware cursor` settings row).

`showHardwareCursor`, `terminal.showTerminalProgress` and `terminal.clearOnShrink` are read at startup and also
apply live from `/settings` (PIR-TUI-017/018): the cursor cell and the OSC 9;4 progress gate move on the next
frame/run, and `clearOnShrink` gates the main-screen diff painter's full repaint on a frame shorter than the
tallest one painted since the last clearing render (default false, upstream `SETTINGS_DEFAULTS` — the default is
unchanged). The alt-screen/windowed renderer clamps every frame to the visible rows, so `clearOnShrink` has no
visible effect there — the setting is main-screen only, matching the separate upstream alt-screen renderer.

The footer's git branch comes from `.git/HEAD` read directly — polled every 5 s (`GIT_BRANCH_POLL_INTERVAL`,
`crates/pir-tui/src/terminal.rs`), walking parent directories and following `gitdir:` indirection used by
worktrees/submodules. `git rev-parse --abbrev-ref HEAD` is a one-shot
fallback only when the direct read cannot answer (bare setups, unusual `GIT_DIR` layouts).

`terminal.hyperlinks` and `terminal.trueColor` are pinned at TUI start (`set_global_hyperlinks` +
`set_color_mode_override`). pir has no settings-reload hook yet, so a later change applies on the next TUI start.

## Keybindings

pir resolves keybindings from `<agentDir>/keybindings.json` plus the settings
`keybindings` map (settings win) over the single built-in registry in
`pir-keymap` (`KEYMAP_DEFINITIONS`, 96 ids). That registry replaced the old
per-surface tables: every id carries its scope set — the input surfaces it may
fire in — in one row, and a lookup walks the active surface's chain from the
innermost scope outward (`Editor → Global`,
`Dialog → Overlay → Editor → Global`, …).

```json
{
  "keybindings": {
    "tui.input.submit": "enter",
    "app.editor.external": "ctrl+g",
    "tui.select.up": ["up", "k"],
    "plugin:acme.tools:ctrl+shift+k": "f7"
  }
}
```

Values are a chord string or an array of chord strings. Unknown registry ids are
reported as diagnostics and ignored; an explicit empty list (`[]`) unbinds an
id's default. Plugin ids (`plugin:<owner>:<key>`) are ordinary user-layer
entries in the same resolver, so they rebind or disable plugin shortcuts with
the same precedence as built-ins.

Chord syntax: modifiers, then a key. Modifiers are `ctrl` (alias `control`),
`alt` (aliases `meta`, `opt`), `shift`, and `super` (aliases `cmd`, `command`,
`win`), in any order; the canonical spelling is `ctrl+alt+shift+super+key`.
Keys are the named keys (`enter`/`return`, `esc`/`escape`, `tab`, `backtab`,
`space`, `backspace`, `delete`/`del`, `insert`/`ins`, `home`, `end`,
`pageUp`/`pgup`, `pageDown`/`pgdn`, `up`/`down`/`left`/`right`), `f1`–`f12`, a
single character, or the literal `+` (`"+"`, `"ctrl++"`). `clear` is not a
supported key, and a repeated modifier (`ctrl+ctrl+x`, including aliases such
as `ctrl+control+x`) is rejected. `schemas/keybindings.schema.json` accepts the
same grammar, including the `super`/`cmd`/`command`/`win` aliases and `f1`–`f12`.

| Source | Precedence | Can rebind registry ids? |
|---|---|---|
| `settings.keybindings` | highest | yes |
| `<agentDir>/keybindings.json` | next | yes |
| `pi.registerShortcut` (extensions) | over built-in actions | own `plugin:<owner>:<key>` ids only (built-in chords are reserved) |
| built-in registry | lowest | — |

ID groups: `tui.editor.*` (movement, kill-ring, undo, and history as
`tui.editor.historyPrevious` / `historyNext`), `tui.input.*` (submit, newline,
tab), `tui.select.*` (up/down, page, confirm/cancel — shared by dialogs,
overlays and the autocomplete popup), `tui.altScreen.*` (the whole viewport
family: page/half-page/line scroll, previous/next prompt, search and
search-next/previous/close, top/bottom), `tui.autocomplete.close` (the one
autocomplete-specific id — there is no separate `tui.autocomplete.*` group),
and the `app.*` groups (interrupt/clear/exit, thinking, model, tools, messages,
clipboard, external editor, sessions, models, tree). `tui.input.copy` is
display-only: it resolves and lists, but pir has no editor selection for it to
copy.

Defaults intentionally collide across ids — `ctrl+d` is both
`tui.editor.deleteCharForward` and `app.exit`; `enter` is both
`tui.input.submit` and `tui.select.confirm`. A match is resolved by scope: each
surface looks up its scope chain, exact chords first, then the terminal's
lenient Shift fallback. Within one scope a same-chord collision is won by the
higher layer (user > built-in default > plugin), and the shadowed id is
diagnosed.

`/keys` inspects the live map: `/keys` or `/keys list` lists every effective
binding grouped by scope with its chords, source (`default` / `user` /
`plugin`) and description, marking shadowed ids; `/keys check` reports
conflicts, load diagnostics (invalid chords and unknown ids) and plugin-shortcut
diagnostics (and answers "no conflicts" when clean);
`/keys <id>` shows one id's chords, scopes, source and whether it is
dispatchable or display-only. `/hotkeys` renders the compact shortcut table
with your settings applied; extension shortcuts appear there, not in `--help`.

`/reload` re-reads both keybinding sources and swaps the live map atomically:
the startup header, the editor, the alt-screen router and the extension
renderer hints all pick up the new chords without a restart.

`tui.editor.undo` keeps the tui-package default (`ctrl+-`), but the
coding-agent layer rebinds it per platform: `ctrl+z` on native Windows, `alt+z`
on WSL, `ctrl+-` elsewhere.

`app.model.cycleBackward` uses upstream's Windows default `alt+p` on every
platform: upstream's non-Windows `ctrl+shift+p` is claimed by the thinking
selector (`app.thinking.select`), which would leave the upstream chord dead.

## Themes

Custom themes are JSON files in `<agentDir>/themes` and package contributions.
Files load at startup before theme resolution; invalid files are reported and
skipped; collisions resolve first-wins.

```json
{
  "name": "my-theme",
  "appearance": "dark",
  "vars": {
    "brand": "oklch(0.72 0.13 180)",
    "surface": "okhsl(229 8% 18%)"
  },
  "colors": {
    "accent": "brand",
    "toolTitle": "brand",
    "toolOutput": "surface",
    "error": "#ff5555"
  },
  "export": {
    "pageBg": "surface",
    "cardBg": "surface",
    "infoBg": "brand"
  }
}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | the theme id that `settings.theme` and `/theme` select |
| `appearance` | no | `"dark"` or `"light"`; omitted means detected from the theme's colors |
| `vars` | no | named color values other keys can reference |
| `colors` | yes | the semantic roles |
| `export` | no | the three background colors used by HTML export |

Colors accept `oklch()`, `okhsl()`, hex, and plain names; a role may name a
`vars` entry. Unknown fields are rejected (fail-closed). Six roles may be
omitted and inherit their default: `scrollbarTrack`, `scrollbarThumb`,
`searchMatchBg`, `searchMatchText`, `thinkingMax`, `toolBlockedBg`.

Role families: surfaces and text (`pageBg`, `cardBg`, `text`, `muted`, `dim`),
messages, tools (`toolPendingBg`, `toolSuccessBg`, `toolErrorBg`, `toolBlockedBg`, `toolTitle`,
`toolOutput`, diff colors), markdown (`mdHeading`, `mdLink`, `mdCode`, …),
syntax highlighting, one role per thinking level, and chrome (`accent`,
`error`, `scrollbar*`, `searchMatch*`).

A theme document is capped at 1 MiB, checked against file metadata before
reading. `settings.theme` selects the startup theme; OSC 11 auto-detect picks a
dark/light default when the terminal reports its background; extensions switch
with `ctx.ui.setTheme(name)`; `/theme` renders the current theme.

## Intentional deviations from upstream

These are deliberate and must not be "fixed" back by a parity pass. Each names the
upstream behavior, pir's behavior and the reason.

### 1. PIR-TUI-027 — full repaints never erase terminal scrollback (`3J`)

Upstream `packages/tui/src/tui-main-screen.ts` `fullRender(true)` emits
`ESC[2J ESC[H ESC[3J` ("clear screen, home, then clear scrollback"), and
`TuiCore::invalidate_frame` used to mirror that byte sequence exactly.

pir diverges: the main-screen full repaint clears the **screen only**
(`ESC[2J ESC[H`) and never emits `ESC[3J`. That covers every caller:

- the `clearOnShrink` gate (`src/tui/core.rs`, diverges from upstream
  `tui-main-screen.ts`'s `fullRender(true)`),
- a regular-mode transcript window slide
  (`TuiCore::invalidate_baseline_keep_scrollback`, PIR-TUI-027),
- writer-drop keyframes (`force_screen_clear`, which already worked this way).

`TuiCore::invalidate_frame` still emits `3J`; it is reserved for the cases where
the surface genuinely left and re-entered the main screen (`/resume` picker,
external editor, SIGCONT rebuild), where a stale scrollback above the frame would
be actively wrong (a duplicated startup header, per PIR-TUI-018).

Reason (PROTOCOL v8, "性能优化边界" §1/§5c): on the main screen the terminal's
scrollback **is** the user's transcript history. A bounded transcript window
rebase, a cosmetic shrink repaint, or a dropped write frame must not discard
rows the user already scrolled past — that is "trading user-visible information
for a cheaper repaint", which the protocol forbids. Upstream pays that cost;
pir does not.

### 2. PIR-TUI-027 — the bounded transcript window announces its truncation

pir materializes at most `TRANSCRIPT_WINDOW_MAX_ENTRIES` (512) /
`TRANSCRIPT_WINDOW_MAX_BYTES` (4 MiB) entries of a huge session
(`src/tui/terminal.rs`; upstream has no such cap). Whenever the band starts at a
non-zero absolute index, `ChatBlockCache` paints one lead row above the first
materialized entry:

```
... (<N> earlier entries, <load-key> to load)
```

`N` is the window's absolute start (the exact number of entries not on screen).
`<load-key>` is `tui.altScreen.top` (`Ctrl+Home`) in the fullscreen surface; the
regular-mode surface has no viewport binding, so the row says
`scroll up to load` instead. Scrolling to the band top keeps extending the window
one `TRANSCRIPT_WINDOW_STEP_ENTRIES` chunk per frame, and once the resident
prefix is fully materialized the paged load-more streams older pages off disk
(`LoadOlder`), so entry 1 is reachable. Before this change the truncation was
silent, which read to users as "the window history was reset".

Reason: PROTOCOL v8 §5(a)/(b) — a tail-only window is allowed, but it must
(a) tell the user how much was omitted and (b) keep the omitted content
reachable.

### 3. PIR-TUI-027 — the window extension only drives itself while it moves

The bounded transcript window extends one `TRANSCRIPT_WINDOW_STEP_ENTRIES`
chunk per frame, and a frame only happens while the interaction loop is dirty.
To let `Ctrl+Home` walk all the way to entry 0 without the user pressing the
key repeatedly, the loop keeps itself dirty while the scrolled view is still
near the band top **and entries remain above it**.

That self-driving condition is gated on the band having ACTUALLY moved during
the frame that just rendered (`transcript_window.start()` strictly below its
frame-start value). Dropping that gate reintroduces a permanent repaint loop:
`advance_window` refuses to extend once the band is over
`TRANSCRIPT_WINDOW_MAX_BYTES` (4 MiB), so at the top of a fat session the
"near the band top" answer stays true forever while the extension can never
happen. Measured before the gate: 97-99 % CPU sustained and a 19 MB write log
with nothing changing on screen; after: 14 % → 0 % and settling to single
digits once the materialization the user asked for is done
(`scripts/tui_conpty/round68_tui027_spin_probe.py`, PIR-TUI-028).

The byte cap is not negotiable to make the jump one-shot: it is the same
memory bound that makes windowing worth having. What the user gets instead is
the truncation lead row, which always states how many entries are still above
the band, so "is there more" is never ambiguous.
