# Upstream drift status — audited through pi v1.8.0

Static code audit of the Rust port against the upstream TypeScript tree.
Read-only: every row is **code evidence read from this tree**, not a test run.
This page does not replace `cargo check`, the test harnesses, or the release
gates; current gate evidence is [`../RESULTS.md`](../RESULTS.md) and the
module-level port map is [`../MAPPING.md`](../MAPPING.md). The previous audit
(through v1.5.2) is archived at
[`archive/upstream-drift-status.md`](archive/upstream-drift-status.md).

## Counts

| Range | Commits | Diff |
|---|---:|---|
| `v1.5.2..v1.8.0` — the release range audited here | **2,632** (2,492 non-merge) | 3,868 files, +524,965 −31,353 |
| `v1.5.2..v1.8.0` — commits touching the ported surface (`packages/coding-agent/src`, `packages/ai/src`) | **162** (non-merge) | — |
| `v1.8.0..origin/main` — unreleased, recorded only | **1,019** (non-merge) | — |

Baselines this page moves: upstream `v1.5.2` (`b4afdddf44e`, 2026-11-10) →
`v1.8.0` (`867444aa64f6`, 2026-12-03). The unreleased window is recorded, not
ported: `v1.8.0..origin/main` (tip `10724db88`, 2026-12-08) stays out of scope
until it ships in a tag.

Most of the 2,632 commits are Chord, P2/P3 lanes, evals, scripts, CI and docs —
subsystems with no Rust counterpart. The 162 port-surface commits are the
audit set below.

## Breaking and user-visible changes

These are the items where v1.6–v1.8 changed behavior a `pir` user or extension
author can observe. Each is ported unless the row says otherwise.

| Upstream change | Status | `pir` evidence |
|---|---|---|
| MCP `protocol` policy: `auto` = `initialize` first, `server/discover` only on a stateless rejection (`-32020`/`-32021`/`-32022`); stdio restarted once, never after a timeout (`runtime.ts:355-400`, `client.ts:367-390`) | **Landed** | `mcp/client.rs::connect_http_with_auth_and_options` (per-lifecycle retry), `mcp/client.rs::initialize_rejection`, `mcp/client.rs::STATELESS_ERROR_CODES`, `mcp/manager.rs::connect_single_flight` (stdio restart arm); `mcp.json` `protocol` field in `config/mcp.rs`; `schemas/mcp.schema.json` |
| `notices.cacheMisses/cacheWarming/compactionCosts/reasoningDrops` replace `showCacheMissNotices` (v1.6.1) | **Landed** | `config/settings.rs:199` (`NoticeSettings`, legacy key migrates into all four), `schemas/settings.schema.json:661-686` |
| `blockedKind` on `ctx.ui` dialogs (v1.6.1) | **Landed** | `plugins/services/mod.rs:478-492` (`DialogBlockedKind`, `with_blocked_kind`) |
| `after_provider_response` fires per HTTP response before the retry decision (v1.6.1) | **Landed** | `ai/transport.rs:1525-1532` |
| `BashResult.fullOutputError` (v1.6.1) | **Landed** | `coding_agent/tools/bash.rs:501` (details), `:2254` (structured content), footer + TUI line |
| `pir auth login --api-key` / `--no-browser`, method skipping, Radius MCP upsert | **Landed** | `ai/auth/cli.rs::LoginRequest`, `login_select_step`, `cli.rs` `login_api_key`/`no_browser` flags, tests in `tests/suites/auth_cli.rs` |
| Windows Git Bash `commandTransport: "env"` (v1.8) | **Landed** | `coding_agent/tools/bash.rs:740-763` (`PI_BASH_COMMAND`, `WINDOWS_ENV_COMMAND_RUNNER`), `:872` spawn arm; jobs carry the command in the env on that transport (`jobs.rs`, `main_cli/run_mode.rs`) |
| Session dir semantics + `usesDefaultSessionDir()` (v1.8) | **Landed** | `session_manager/mod.rs:5320-5322`, exposed to extensions in `agent_session/ext_session_ops.rs:284-297` |
| `pi.appendUsage()` (v1.8) | **Landed** | `extensions/api/js/prelude.js.txt:3249-3265`, host op `host_functions/session_fns.rs:140-146` |
| GPT-6.2 Astra/Sol catalog + per-provider defaults (v1.6) | **Landed** | 8 new entries across `catalog/{openai,openai-codex,azure,github-copilot}.json`; defaults in `ai/providers/resolution.rs:32-49` (`github-copilot` deliberately stays on 6.1) |
| OpenRouter image API split: `openrouter-chat-images` vs `POST /images` (v1.8) | **Partial** | Both adapters exist (`ai/images.rs:54-60`, endpoint builder `:353`, client `:691`) and the catalog was renamed to `openrouter-chat-images`, but every openrouter image entry still carries the chat api: upstream picks the endpoint per model from models.dev `endpoints`, and the `pir` catalog does not retain that field, so `openrouter-images` has no entries yet |
| Queued steer/follow-up images normalized at delivery with the model current then (v1.8) | **Landed** | `agent_session/queue.rs::QueuedImageDelivery`, `prompt_loop.rs` delivery wiring, `tests/suites/queued_image_normalize.rs` |
| Radius `/v1/config` classifier key renamed `classifiers` → `decision`; decision + image models from the gateway config (v1.7) | **Open** | `ai/providers/radius.rs:49-70` parses only `baseUrl`/`models`; both `decision` and `images` are dropped, so a gateway's classifier/image models never enter the registry. `catalog/radius.json` carries chat entries only |
| Baseten decision models (`bison-1`, `groundhog-1`, `elephant-1`, `mammoth-1`, `joey-1`) on the System One endpoint (v1.8) | **Open** | `catalog/baseten.json` has 22 chat models and no classifier entries; the provider registers no `typesafe-system-one` API |
| `render()` returns `readonly string[]` (v1.6) | **Landed** (pre-existing) | `prelude.js.txt` already accepts string / array / component |
| Install telemetry removed (v1.7) | **Open** | `ai/provider.rs:2993-3018` still carries `PI_TELEMETRY` / `enableInstallTelemetry`; removal is a cleanup, not a port |

## Port-surface commits

Every non-merge commit in `v1.5.2..v1.8.0` that touches the ported surface
(`packages/coding-agent/src` or `packages/ai/src`), with the verdict read from
this tree. `Landed` is code evidence, not a test claim. `Partial` names the
half that is missing; `Open` names the pre-change shape that still stands.

### `packages/coding-agent/src` — 96 commits

| Upstream commit | Subject (trimmed) | Status | `pir` evidence / gap |
|---|---|---|---|
| `49e0b0065` | `pi.appendUsage()` | Landed | `agent_session/notifications.rs:1654` (`consume_append_usage`), `session_manager/mod.rs:5864` (`append_usage`), TUI totals `pir-tui/src/terminal.rs:11761` |
| `e1efbcd64` | `auth print --model` for env/models.json keys | Landed | `ai/auth/cli.rs:1073-1105` (stored + env + `models.json` apiKeys), consumed at `:984-1033` |
| `fad055892` | Copy skill name/description (retain SKILL.md) | N/A | V8 substring-slice leak; Rust `String` is owned and bounded |
| `84eddd7bb` | Shifted/CSI-u printable keys in Input and `/tree` | Partial | CSI-u decode exists `pir-tui/src/stdin_buffer.rs:828-860`; `modifyOtherKeys` is a documented unsupported deviation (`:169-176`) |
| `7fd39454b`, `b1f64e128` | llama.cpp context length / unloaded models | N/A | llama extension is not ported (`MAPPING.md:112`) |
| `9171697c0` | JSON schema for `mcp.json` | Landed | `schemas/mcp.schema.json`; loader `config/mcp.rs:1-5` |
| `a523974e3` | Migrate saved OpenRouter image models | Landed | `ai/providers/dynamic.rs:339-381`, called at `:894`, `:952` |
| `a5b95c121` | Defaults for removed catalog models (opencode) | Open | `ai/providers/resolution.rs:66` still `kimi-k2.7-code`; no `kimi-k3.1-pro` in `catalog/opencode.json` |
| `c0b022eb1` | Queue a prompt into a run another prompt started | Open | Same-tick race persists: `agent_session/prompt_loop.rs:939-982` (single claim), `:3444`; RPC second claim rejects `coding_agent/rpc.rs:1519-1523` |
| `4b9d057f0` | Windows bash commands via env var | Landed | `coding_agent/tools/bash.rs:739-740` (`PI_BASH_COMMAND`), `:934-958` (`ShellCommandTransport::Env`) |
| `402b2134e` | Clean exit when the terminal is lost | Open | No `terminal_lost` crash kind (`coding_agent/crash_log.rs:20-31`), no dead-terminal handler in the TUI |
| `9063e9d1f` | Keep a custom session directory | Landed | `session_manager/mod.rs:617`, `:5312` (`get_custom_session_dir`); TUI `pir-tui/src/terminal.rs:9960` |
| `12a7ca7ee` | Summarize the selected prompt on `/tree` navigation | Open | The range still uses `target_id`, not the new leaf: `agent_session/session_store.rs:505-527`, `session_commands.rs:578-591` |
| `0e2fa0b81` | Pass `sessionId` to codemode classifier/image calls | Open | No session id in `plugins/codemode_models.rs` (options are api_key/headers/temperature only) |
| `981a5ee96`, `356d346e4` | MCP 2026-07-28 / stateless protocol | Landed | `config/mcp.rs:23-79` (`McpProtocolMode`), `mcp/client.rs:234`; the initialize-first ladder is `connect_http_with_auth_and_options` |
| `d9ebb4125` | Revert stateless MCP | N/A | Revert; final state lands through `981a5ee96` |
| `41da1a524` | Keep `$` in exported HTML | N/A | pir renders HTML server-side (`coding_agent/export_html.rs`); no JS `String.replace` |
| `e4ed3d610` | Detect WSL without env vars | Partial | Keybindings are env-only (`config/keybindings.rs:89-93`); only the clipboard has a `/proc/version` fallback (`pir-tui/src/clipboard.rs:1030-1033`) |
| `ccda1f74b`, `a512c3fe2` | Image output tokens: pricing and usage | Open | `Usage` has no image split (`pir-ai-types/src/stream.rs:59-77`), cost model has no image rate (`pir-ai-types/src/model/cost.rs:42-66`) |
| `e3c632633` | Reword the `/bug` hint | Open | No such one-time hint; only the crash notice (`pir-tui/src/terminal.rs:10202`) |
| `145785f0d`, `cf419553d` | OSC 7577 resume: restriction flags and command | Open | Zero `7577` hits; no program-resume reporter (deferred P1) |
| `dd71a6fc7` | `--agent-dir` and carry it in resume | Open | No flag in `coding_agent/cli.rs:770-1024`; only `PIR_AGENT_DIR` / SDK `agent_dir()` |
| `e73029b8e` | Exclude `!!` output from the context estimate | Landed | `session_manager/projection.rs:715` (`BashExecution(excluded) => 0`), `:120` |
| `c863bdf19` | Image-generation `aspectRatio` / `size` options | Open | `ImagesOptions` has only api_key/headers (`pir-ai-types/src/image.rs:381-387`); codemode builds no options (`plugins/codemode_models.rs:219-222`) — deferred P1 |
| `484da3a86` | Remove install telemetry | Open | `ai/provider.rs:3016-3032` still carries `enableInstallTelemetry` — deferred P1 |
| `27157503e` | Apply autocomplete on follow-up submit | Open | Only Submit accepts a completion (`pir-tui/src/terminal.rs:14477-14488`); FollowUp maps straight to `Action::FollowUp` (`:14638`) |
| `d3f8d7545`, `31b407dc6` | Graceful Ctrl+Break / shutdown on Windows console close | Partial | Print host handles close/break (`coding_agent/print.rs:5895-5910`); the TUI has no ctrl-break path |
| `9627ebab8` | Load Ant Ling models from models.dev | Open | `ai/providers/resolution.rs:39` still `Ring-2.6-1T`; `catalog/ant-ling.json` has no Ling-3.1 |
| `22f5f2995` | Replace removed catalog models | Partial | Catalog has `@cf/zai-org/glm-5.3` but the default map is still Kimi (`resolution.rs:70-73`) |
| `eee9f85fc` | Report `models.json` errors in every mode | Partial | Print/JSON and list paths warn (`coding_agent/print.rs:3379`, `main_cli/run_mode.rs:1009`); RPC startup has no `take_models_json_load_warning` |
| `b882d08f3` | Name configured keys in key hints | Partial | Dynamic hints exist (`pir-tui/src/sdk_parity.rs:105-115`), but hardcoded ones remain (`session_cwd.rs:301`, `selector.rs:826`, `:963`) |
| `745338811` | Name the interrupt key in the `!` cancel hint | Open | `pir-tui/src/messages.rs:3813` still "Running... (escape/ctrl+c to cancel)" |
| `bfafd8ed5` | Confirm highlighted `/llama` result | N/A | llama extension is not ported |
| `e24c9d5f0`, `cba14324c` | Transcript notices default (revert pair) | N/A | Reverted upstream; net no-op |
| `88c6e00f7` | One setting per transcript notice | Landed | `config/settings/schema.rs:409-436`; menu `pir-tui/src/settings_menu.rs:804-836`; migration `config/settings/merge.rs:60-85` |
| `da7e26cc8` | Linear-time large streamed lines | N/A | JS string-concat class; pir readers are bounded `BufRead` (`session_manager/mod.rs:984-1022`) |
| `8a57d42a5` | Report HTTP error responses to `onResponse` | Landed | `ai/transport.rs:1532` (`apply_after_provider_response` on every response), consumed `ai/api/openai/mod.rs:428-430` |
| `e8ee38887` | Find Git Bash through `git` on PATH (Windows) | Open | `coding_agent/tools/bash.rs:1019-1085` probes Program Files/LOCALAPPDATA/PATH only; no `git var GIT_SHELL_PATH` |
| `642a705e1`, `27a40ea2a` | Trust / first-time setup as permission requests | Partial | Extension dialogs have `blockedKind` (`pir-tui/src/dialogs.rs:185-219`); startup trust/setup prompts are line-based text (`main_cli/cli_preprocess.rs:592-620`) |
| `0ab23c37b` | Rebuilt `!` output follows ctrl+o | Landed | Restored bash blocks read the live expansion flag (`pir-tui/src/messages.rs:4919-4928`) |
| `f8149d1ab` | Simplify first-time setup (logo, default theme) | Open | pir still asks for a theme (`config/first_run.rs:33-38`, prompt `:155-161`) |
| `8209929fb`, `943a99e3c` | Bash output fallbacks; temp-file failures must not crash | Landed | `coding_agent/tools/bash.rs:201-254`, `:487-500`; reason in `tools/spill.rs:171-207` |
| `713563870` | Auth: stored key resolution / cache clear | Partial | env + `models.json` candidates landed (`ai/auth/cli.rs:1073-1105`); no "stored key did not resolve" status and no per-key cache invalidation (`ai/auth/storage.rs:368`) |
| `e3fa711f4`, `e72551e19` | WSL update refusal / Node-verified managed updates | N/A | `pir update self` is a deliberate refusal (`coding_agent/package_manager.rs:56`) |
| `585648aaf` | Unresolved stored credentials as "not configured" | Open | `ai/auth/resolve.rs:145-175` returns plain `None` with no `source:"stored"` marker |
| `9034e8a89` | Explain an oversized Mermaid block | Partial | Only the generic `"Mermaid diagram not rendered: {message}"` (`pir-tui/src/markdown.rs:198`) |
| `4d6a37d08` | Replace retired Mistral models | Partial | `mistral-medium-latest` exists, but `resolution.rs:57` still defaults `devstral-medium-latest`/`pixtral-12b` |
| `2d8133085` | Explicit `text/plain` MIME to wl-copy | Open | `pir-tui/src/clipboard.rs:244` spawns `("wl-copy", Vec::new())` without `--type text/plain` |
| `1acc72acd`, `356798725` | P2 MCP CallToolResult to scripts / per-location MCP servers | N/A | P2 subsystem is not implemented |
| `cb1205e46` | Load sessions with many entries after compaction | N/A | JS argument-spread `RangeError`; Rust extends vectors (`session_manager/projection.rs`) |
| `9e9609216`, `935f0ac0c` | Over-long bash line followed by a blank line | Open | `coding_agent/truncate.rs:117-147` only keeps the partial suffix when `kept.is_empty()`; `bash.rs:487` feeds raw `tail_lossy` |
| `8c1afaae5` | Repaint after `pasteToEditor` / `setEditorText` | Landed | `pir-tui/src/terminal.rs:3740-3750` bumps `editor_rev` via `note_editor_change` (`:3293-3295`) |
| `562da75f9` | Tool preview text readable across themes | Open | Unscoped syntax text is emitted raw (`pir-tui/src/syntax.rs:2147-2165`) |
| `03de604b8` | Report OpenAI-dropped reasoning items | Partial | `notices.reasoningDrops` setting and row exist (`config/settings/schema.rs:425`, `settings_menu.rs:833`); no detection/notice |
| `b82477b7b` | `system` is the default instruction role in openai-completions | **Landed in this tree** | `ai/api/openai/compat_detect.rs::detect_compat` sets `supports_developer_role` only for `provider == "openai" \|\| base_url.contains("api.openai.com")`; `tests/suites/ai_provider.rs::detect_compat_table_cases` asserts both directions. Listed again under ai below |
| `e4f50d76d` | External SIGTSTP like Ctrl+Z | Open | Only the chord path raises SIGTSTP (`pir-tui/src/terminal.rs:13706-13718`); no external signal handler |
| `7c05885bc` | Flush stdout before exiting after TUI stop | N/A | Node async-stdout class; pir drains its bounded writer queue (`pir-tui/src/terminal.rs:23400-23457`) |
| `5799e217e` | Send images to llama.cpp decision classifiers | N/A | llama extension is not ported |
| `5bcf370a5` | Cursor keys in selector search keep selection | Open | Selector query has no cursor (`pir-tui/src/terminal.rs:17585-17605`); Left/Right do not edit it (`selector.rs:130-152`) |
| `37b74c546` | `/login` and `/logout` search selects the best match | Partial | `set_query` keeps a surviving previous item instead of moving to the top (`selector.rs:130-152`); session picker only clamps (`session_pick.rs:680-683`) |
| `63dec2621` | Print the resume command on its own line at exit | Open | No "To resume this session" output anywhere |
| `e56d35ce5` | GPT-6.2 Astra and Sol | Landed | Defaults `ai/providers/resolution.rs:41-43`; catalog entries in openai/azure/openai-codex |
| `b513b64d8` | Capture git/npm output while the TUI runs | Partial | npm capture exists (`coding_agent/package_manager.rs:1642`); no `GIT_TERMINAL_PROMPT`/`GIT_SSH_COMMAND` non-interactive env |
| `b7bb7ca90` | Fullscreen scroll frames O(viewport) | Landed | Windowed viewport `pir-tui/src/core.rs:2911`, `:3319`; exit band `terminal.rs:23431-23433` |
| `18e99051b` | Report `pi.events` handler errors | Open | The bus swallows handler throws (`extensions/api/js/prelude.js.txt:3341-3352`); no `reportError` wiring |
| `c8c456c85` | Report model fallback after `/resume` in every mode | Open | `fallback_message` exists (`ai/providers/resolution.rs:1187`) but every construction sets `None` (`:1104-1178`); the printer at `coding_agent/print.rs:3688` is dead |
| `e03dca7a3`, `beffcde92` | `session_start` on reload / once on RPC replacement | Landed | `session_commands.rs:1280-1295`, `session_store.rs:91-105`, `:1118-1138` |
| `6aab551a7` | Stream `session_start` events in JSON print mode | Partial | Sink installed at `coding_agent/print.rs:4335`, but the dispatch happens earlier at `:3814` |
| `c47ad0432` | Diagnostics on session replacement | Open | No replacement-scoped diagnostic dedupe; RPC emits only tool-selection warnings (`rpc.rs:3060`, `:3171`) |
| `ac78a6068` | Remove direct terminal writes | N/A | JS module-hygiene change; pir routes through `crate::logging`/`ext_diag` |
| `5b5be2c31` | Don't crash rendering very large tool results | Landed | Caps at `pir-tui/src/messages.rs:75`, `:237-263` |
| `4be4cb4f5` | Read the non-vision warning out of model content | Open | Note still appended to the model-facing result (`coding_agent/tools/read.rs:1044-1046`); no `imageUnsupportedByModel` details field |
| `ede360e4d` | `/copy` skips turns that ended without an answer | Partial | TUI copy drops every text-less assistant (`pir-tui/src/slash.rs:338-366`); core/`projection` still use the aborted-only rule (`agent_session/transcript.rs:489-500`) |
| `282b01c80`, `bbfc6c7ce` | Anchor find patterns / ignore leading `./` | Open | `coding_agent/tools/find.rs:100-109` still prefixes `**/{pattern}` and never strips `./` |
| `bacd45b9c` | Model scope warnings as startup diagnostics | Partial | Print host only (`coding_agent/print.rs:3479-3483`); no RPC/interactive equivalent |
| `139707002` | Qwen Token Plan gateways/model lists | Open | Env names unchanged (`ai/auth/mod.rs:639-642`); catalog baseUrl still `token-plan.ap-southeast-1.maas.aliyuncs.com` |
| `a635f3901` | Keep `/resume` selection while the list reloads | N/A | pir's picker lists synchronously and clamps (`pir-tui/src/session_pick.rs:680`) |
| `a83b75a07` | Signal-terminated `pi.exec` reported failed | Open | `extensions/runtime/exec.rs:463-468` maps `status.code().unwrap_or(0)` |
| `3345c2925` | Keep restored MCP tools when an extension hides its own | Landed | `agent_session/tools.rs:238-260` (`mcp_direct_tool_names`); regression `tests/mcp_auto_enable.rs:885-935` |
| `0e1e3fc81` | Convert OSC 8 hyperlinks in HTML export | Open | Export sanitizes escapes (`coding_agent/export_html.rs:42`) and converts only markdown links (`:52`) |
| `b3c2e4a6b` | llama.cpp default port | N/A | llama extension is not ported |
| `ef9361ab7` | Aborted signal destroying an unwatched Node stream | N/A | Node `Readable` error-event class; no equivalent |
| `e675a0d7f` | Explain that released clients receive new model catalogs | N/A | Docs-only (catalog README + one doc comment); no behavior |

### `packages/ai/src` — 76 commits

Full second-pass audit. 46 Open, 13 Partial, 5 Landed, 12 N/A.

| Upstream commit | Subject (trimmed) | Status | `pir` evidence / gap |
|---|---|---|---|
| `1a6fcaeb0` | Baseten decision models | Open | `catalog/baseten.json` is 22 `openai-completions` chat models only; `bison-1`/`groundhog-1`/`elephant-1`/`mammoth-1`/`joey-1` and any System One dispatch absent (no `baseten` classifier arm in `ai/providers/`) |
| `f6b8d974f` | OpenCode Zen/Go decision models | Partial | `catalog/opencode.json` has only `classifier:jev-1.13`/`jev-1.13-free`; missing `jev-1.14`, `gemini-decision-1`, `gpt-6-luna-decision`, the image-input/64k update to `jev-1.13`, and every `opencode-go` classifier |
| `268d21d13` | Close OAuth browser connections on loopback close | Partial | `ai/auth/callback_server.rs:371-390` closes the listener but never terminates spawned handler tasks; a keep-alive socket is still answered until the 10 s `CONNECTION_TIMEOUT` (`:27`, `:62-84`) |
| `c80b089fb` | `openrouter-images` API for `POST /images` | Partial | Adapter/type/registry landed (`ai/images.rs:353`, `:418`, `:691`; `pir-ai-types/src/image.rs:83-96`), but the retry default differs (upstream `maxRetries ?? 0`; pir uses `DEFAULT_PROVIDER_MAX_RETRIES = 2`, `ai/transport.rs:52`) and no catalog entry is `openrouter-images` (upstream v1.8.0 marks 63 image entries so) |
| `9a8156376` | Rename chat image API to `openrouter-chat-images` | Landed | Both wire names in `pir-ai-types/src/image.rs:85-96`; stored-list migration `ai/providers/dynamic.rs:328-374`; both APIs accepted by the catalog lint `tests/suites/ai_catalog_full_w10.rs:30` |
| `84975815b` | Retry Bedrock "Too many tokens" throttling | **Landed in this tree** | `^throttling error:` added to `pir-ai-types/src/util.rs::retryable_provider_error_pattern`; `tests/upstream_d34_retry.rs::v18_retry_taxonomy_additions` |
| `e2e8a4fb2` | OpenCode Go body limit as context overflow | **Landed in this tree** | `decoded body exceeds \d+ bytes` added to `overflow_patterns`; `tests/suites/ai_retry_overflow_d2.rs::v18_opencode_go_body_limit_and_request_too_large_boundary` |
| `4bd98dd63` | Narrow OpenRouter empty-stop retries to `MALFORMED_RESPONSE` | Open | No `native_finish_reason` handling; the OpenAI SSE parser stores `finish_reason` only (`ai/api/openai/sse.rs:344-362`) |
| `db5ee1b18` | Retry native Google `MALFORMED_RESPONSE` stops | Open | Google finalizer emits `Provider stopped with: {raw}` as `NonRetryable` (`ai/api/google/sse.rs:430-435`); `malformed_response` absent from the retry list |
| `5531da4d6` | URL-safe base64 Google thought signatures | Open | Validator accepts only `[A-Za-z0-9+/]` (`ai/api/google/shared.rs:374-385`) |
| `e67240c1f` | Retry "upstream SSE stream failed" | **Landed in this tree** | `upstream.?sse.?stream.?failed` added to the retry pattern; same test |
| `a9ee7a358` | Preserve `reasoning_details` signatures | Partial | Signature backfill exists (`ai/api/openai/reasoning.rs:304-330`), but `is_openai_reasoning_detail` requires non-null `text`, so signature-only deltas drop (`:289-295`); merging ignores differing `index` (`:308-327`) |
| `0e2fa0b81` | Pass `sessionId` to classifier/image calls | Open | No `session_id` in `ImagesOptions`/`ImagesRequestOptions` (`pir-ai-types/src/image.rs:381-420`) or `ClassifierOptions` (`:541-550`) |
| `b9aae3596` | Keep Codex WS continuation when max output tokens change | Open | `OMITTED` is still `["input","previous_response_id"]`; `max_output_tokens` is compared (`ai/api/openai_responses/codex_ws.rs:1192-1209`) |
| `1e7bc7213` | Preserve deprecated Ant Ling thinking format | Partial | `ant-ling` is still a first-class format rather than aliasing to `deepseek` (`pir-ai-types/src/model/formats.rs:84`; catalog entries `"thinkingFormat":"ant-ling"`) |
| `ccda1f74b` | Price image output tokens at the image rate | Open | `ModelCostRates` has no `image_output` (`pir-ai-types/src/model/cost.rs:70-85`); no catalog carries `imageOutput`; `price_usage` takes input/output only (`ai/images.rs:655-665`) |
| `5c0917b7a` | Radius decision and image models in the static catalog | Open | `ai/providers/radius.rs:34-46` models chat fields only; `catalog/radius.json` is 29 `pi-messages` chat entries, no `decision`/`images` |
| `a512c3fe2` | Report image output tokens in usage | Open | `Usage` has no `image_output` (`pir-ai-types/src/stream.rs:59-77`); OpenRouter usage parse sets `reasoning: None` (`ai/images.rs:528-545`) |
| `d02145c49` | Report reasoning tokens in image/decision usage | Open | Image usage `reasoning: None` (`ai/images.rs:535`); `parse_classifier_usage` never reads reasoning (`ai/classify.rs:221-252`) |
| `596540d43` | Check `finish_reason` and cost in `openrouter-images` | Open | Chat-image parser has no choice/response error, `finish_reason`, or `apply_openrouter_reported_cost` (`ai/images.rs:235-302`) |
| `f7470d066` | Radius image model support | Open | No gateway image struct/parse/listing in `radius.rs`; `ImageApi` has only the two OpenRouter variants (`image.rs:83-96`) |
| `39bfcfca1` | Add `pi-image` API | Open | `pi-image` absent from all crates; `ImageApi` lacks the variant (`image.rs:83-96`); `parse_pi_usage` absent |
| `ede8bdca0` | Replay Copilot `reasoning_opaque` | Open | `reasoning_opaque` absent; the thinking-signature code has no opaque encode/decode (`ai/api/openai/reasoning.rs:271-360`) |
| `c863bdf19` | Image generation options (`aspectRatio`/`size`) | Open | `ImagesRequestOptions` lacks `aspect_ratio`/`size`/`session_id` (`image.rs:394-420`); POST builder sends none (`images.rs:353-415`); chat builder sends no `image_config` (`:593-620`) |
| `f81d4bfda` | Stop replaying earlier reasoning to Bedrock Kimi K3 | Open | No `supports_reasoning_replay`; `reasoningContent` replays unconditionally for non-Claude (`ai/api/bedrock.rs:551-588`) |
| `c89effc72` | Bedrock flat `reasoning_effort` models | Open | Builder handles only Claude / gpt-oss / gpt- (`bedrock.rs:930-985`); kimi-k3/glm-5.3 carry no `thinkingLevelMap` |
| `9627ebab8` | Load Ant Ling from models.dev (Ling 3.x) | Open | `catalog/ant-ling.json` still Ling-2.6-1T/Ling-2.6-flash/Ring-2.6-1T |
| `9b911b409` | Retry OpenRouter empty stops with failing `native_finish_reason` | Open | No empty-stop flagging or native-finish-reason read (`ai/api/openai/sse.rs:344-362`) |
| `32c7f6d7b` | Avoid overflow matches inside longer identifiers | **Landed in this tree** | `request_too_large` now bounded by `(?:^|[^a-z0-9_])…(?:[^a-z0-9_]|$)`; negative cases in the overflow test |
| `da7e26cc8` | Read large streamed lines/events in linear time | Partial | Shared `sse_feed_lines` is linear and used by anthropic/openai/google/mistral/responses (`ai/api/mod.rs:169-215`); the pi-messages parser still drains a `VecDeque` and `rposition`s per feed (`ai/api/pi_messages.rs:737-757`) |
| `8a57d42a5` | Report HTTP error responses to `onResponse` | Partial | Hook fires per HTTP response incl. errors (`ai/transport.rs:1520-1545`); images/classifiers pass `ProviderStreamHooks::default()` (`images.rs:605`, `:747`; `classify.rs:176-177`) |
| `90ef46ffe` | Copilot `gpt-6-luna-decisions` + filter classifiers by account | Open | Catalog has only `classifier:microsoft-decision-1`; no `gpt-6-luna-decisions`; `filter_models` filters chat only (`ai/providers/construction.rs:470-495`) |
| `bff71c709` | Classifier `responseId` and reported cost | Open | `ClassifierResult` has no `response_id` (`image.rs:518-537`); System One applies catalog cost only (`ai/classify/system_one.rs:447`) |
| `ddf5868d2` | Record `native_finish_reason` | Open | Only `finish_reason` recorded (`ai/api/openai/sse.rs:344-362`) |
| `001ffff32` | `xhigh` on Gemini 4 Hydrogen/Neon | Partial | Unknown finish reasons map to error (`ai/api/google/shared.rs:345-352`), but no `XHIGH` wire value (resolver accepts minimal/low/medium/high, `:207-224`) and no Hydrogen/Neon catalog entries |
| `4f3d2be9a` | Classify `finish_reason "error"` in the retry classifier | **Landed in this tree** | `provider stopped with: error` added; same test |
| `a588a7bc4` | Pin Codex request effort to the initial selection | Open | Initial requests still send fixed `medium` with a configuration_update item (`ai/api/openai_responses/shared.rs:46`, `:1288-1298`); no `effortBaseline` |
| `0888fd79a` | Retry "request rate increased too quickly" | **Landed in this tree** | `rate increased too quickly` added; same test |
| `f25aecaa1` | Radius classifier model support | Open | Gateway struct/parse has no classifier arm (`radius.rs:34-100`) |
| `c2f3a5cea` | Add `pi-classifier` API | Open | `pi-classifier`/`pi-decision` absent; `ClassifierApi` has only typesafe-system-one / cloudflare-workers-ai-system-one / openai-decisions (`image.rs:120-152`) |
| `4245b07b4` | Preserve declared dialect in non-strict Anthropic tools | Partial | `legacy_input_schema` copies `$defs`/`definitions` but not `$schema` (`ai/api/anthropic.rs:1549-1566`) |
| `117eac3a0` | Distinguish Google prompt blocks from incomplete streams | Partial | Block path reports `Prompt blocked: {reason}` non-retryable (`google/sse.rs:191-198`) but drops `blockReasonMessage`/safety ratings; the incomplete path reports no chunk count (`:417-421`) |
| `69a699348` | Replay Responses tool calls with status `completed` | Open | Replayed `function_call` items have no `status` (`ai/api/openai_responses/shared.rs:971-990`) |
| `fe8a6f5dc` | Gemini 3+ detection for prefixed ids + Google `compat.supportsStrictMode` | Open | Version probe is anchored (`strip_prefix("gemini")`, `google/shared.rs:27-38`); `supports_google_strict_tool_sampling` takes only `model_id` (`:109`); no Google compat struct |
| `be269f57b` | Resolve Bedrock SSO through `HTTPS_PROXY` | Landed | Credential client uses the proxy-aware builder (`ai/api/bedrock/credentials.rs:2162-2167`, SSO call `:1273`), resolving `HTTPS_PROXY` (`transport.rs:185-195`) |
| `073b0bae8` | Merge `createProvider` catalog once per publish | Landed | Remote overlay merges only inside `apply_registration` (`ai/providers/dynamic.rs:994-1023`); `merged_models` has one caller (`:1030`) |
| `e5d93ea0a` | Decisions cache read/write tokens | Open | `parse_classifier_usage` forces `cache_read: 0, cache_write: 0` (`ai/classify.rs:238-252`) |
| `a00a5048d` | Retry more temporary provider failures | **Landed in this tree** | All six needles added (`admission ceiling`, `"type":"api_error"`, `provider finish_reason: error`, `returned an empty response`, `stopped before completing the response`, `repeat the request later`); same test |
| `25190b72c` | Retry gateway provider-unavailable/partial-response | **Landed in this tree** | All four needles added; same test |
| `fb62c069b` | Retry Cloudflare 525 | **Landed in this tree** | `525` added to `RETRYABLE_HTTP_STATUS_CODES`; `v18_cloudflare_525_is_retryable` |
| `03de604b8` | Report reasoning items OpenAI drops | Open | `input_transformations` / `openai_input_transformations` absent everywhere |
| `b82477b7b` | `system` default instruction role | **Landed in this tree** (was Open) | `ai/api/openai/compat_detect.rs::detect_compat` now `supports_developer_role = Some(provider == "openai" || base_url.contains("api.openai.com"))`; `tests/suites/ai_provider.rs::detect_compat_table_cases` asserts both directions |
| `fcc33744b` | Keep Codex prompt cache across thinking levels | Open | Codex body deliberately disables configuration_update (`ai/api/openai_responses/codex.rs:175-179`); body never sets `max_output_tokens` |
| `edfe6b2ef` | Send Codex system prompt as a leading developer item | Open | Still top-level `"instructions"` (`codex.rs:184-193`) |
| `bb1a2b354` | Recover Codex websocket 60-minute limit | Partial (pattern landed) | Retry needle `websocket.?connection.?limit.?reached` added; the 55-min age cap at `codex_ws.rs:183` still differs from upstream 45 |
| `2c2a77f9f` | Mistral tools non-strict unless `supportsStrictMode` | Open | Still `resolve_json_schema_strict_sampling(tool, true, None)` unconditionally (`ai/api/mistral.rs:381-383`) |
| `86918f9ee` | Copilot `reasoning_effort` + reasoning tokens | Open | Usage reads only `completion_tokens_details.reasoning_tokens` (`ai/api/openai/sse.rs:944-949`); Copilot gemini/kimi entries still `supportsReasoningEffort: false` |
| `4699b5b26` | Retry bare Node socket error codes | **Landed in this tree** | `(?:^|[^a-z0-9_])(?:ECONNRESET\|ECONNABORTED\|ECONNREFUSED\|ETIMEDOUT\|EPIPE)(?:[^a-z0-9_]\|$)` plus `connection reset by peer`; identifier-boundary negative case in the test |
| `139707002` | Move Qwen Token Plan to current gateways/lists | Partial | Base URLs still `token-plan.*.maas.aliyuncs.com`; per-plan env vars absent (`ai/auth/mod.rs:639-642`); individual lists 9/10 entries vs upstream 12 |
| `f72f799a4` | Pass custom fetch to Google adapters | Landed | Per-request transport injection (`ai/api/mod.rs:514-520`) called from `google/mod.rs:117`, `google_vertex.rs:134` |
| `aa47cedce` | Keep root `additionalProperties` in non-strict Anthropic schemas | Open | `legacy_input_schema` drops root `additionalProperties` (`anthropic.rs:1549-1566`) |
| `9b88b94e2` | Retry errors reading "Connection closed." | **Landed in this tree** | `connection.?closed` added; same test |
| `406e719a6` | Fall back from strict schemas with untyped nodes | Open | `make_node_strict` has no "schema without a type" rejection (`ai/api/constrained_sampling.rs:171-200`) |
| `49fe0a237` | Default Anthropic threads by endpoint | Open | No message-thread support at all (`supports_message_threads`/`"thread"` absent from the Anthropic adapter) |

N/A group: `867444aa6`, `fb0fe8235`, `ef4a1cfcc`, `faac58588` (release
commits touching only `utils/version.ts`); `e2cb38ac1`, `d91ac96a4` (docs and
comments); `7c6aa9112`, `47396cfb2` (internal refactors of the two
`openrouter-images` modules — pir implements both APIs in one file, behavior
covered by `596540d43`); `7bfc17716` (merge refactor; runtime behavior belongs
to `a9ee7a358`); `51ba3ab5b` (Node abort-listener leak; pir's backoff is a
`tokio::select!` over `signal.cancelled()`, `transport.rs:2072-2085`);
`9553d5834`, `604359311` (intermediate `pi-classifier`→`pi-decision` renames;
final API absence captured by `39bfcfca1`/`c2f3a5cea`).

Catalog caveat: `catalog/openrouter.json` has 60 `openrouter-chat-images` and
0 `openrouter-images` entries where upstream v1.8.0 data files all 63 image
entries as `openrouter-images`; `baseten.json`/`opencode-go.json` have no
classifier entries; `opencode.json` carries the pre-`f6b8d974f` classifier
set; `radius.json` has no `pi-image`/`pi-decision` models. The snapshot
absorbed the chat models but not the classifier/image entries introduced in
this range.

<!-- BEGIN PORT-SURFACE TABLE -->
Per-commit audit: 162 port-surface commits, 96 in `packages/coding-agent/src`
and 76 in `packages/ai/src` (10 touch both; 96 + 76 − 10 = 162). All 162
carry a verdict; both tables above are complete.
<!-- END PORT-SURFACE TABLE -->

### Verdict counts

Counting every commit in a multi-commit row:

| Verdict | coding-agent (96) | ai (76) |
|---|---:|---:|
| Landed | 21 | 16 |
| Partial | 18 | 12 |
| Open | 36 | 36 |
| N/A | 21 | 12 |
| Unclassified | 0 | 0 |

The union is 162 unique commits: 10 touch both paths and are counted in both
columns, so the columns sum to 172 rows. Zero commits are unclassified.

`Landed` includes the 11 ai-lane commits ported in this tree after the audit
pass: the retry-taxonomy cluster (`84975815b`, `e2e8a4fb2`, `e67240c1f`,
`4f3d2be9a`, `0888fd79a`, `a00a5048d`, `25190b72c`, `fb62c069b`, `9b88b94e2`,
`4699b5b26`, plus the pattern half of `bb1a2b354`) and the overflow boundary
fix `32c7f6d7b`. The coding-agent lane gained `b82477b7b` (instruction role).

The largest Open clusters in the ai lane are the `pi-image`/`pi-decision` API
family (with the Radius dynamic catalogs), image usage/cost accounting, Codex
Responses behavior, Gemini prefixed-id/xhigh and Anthropic non-strict schema
keys. None of them is a v1.8.0 release blocker; they are candidates for a
follow-up wave, ranked below.

### Recommended port order

| Priority | Item | Why | Effort |
|---|---|---|---|
| P0 | Radius `decision`/`images` in `/v1/config` (`5c0917b7a`) | A gateway's classifier and image models never enter the registry; the wire key silently changed | M |
| P0 | Baseten decision models (`1a6fcaeb0`) | Five model ids are absent from the catalog; System One adapter exists | S |
| P1 | OpenCode Zen/Go decision models (`f6b8d974f`) | Catalog snapshot refresh through `modelsDevClassifiers`; no new code path | S |
| P1 | `native_finish_reason` handling (`4bd98dd63`, `db5ee1b18`, `9b911b409`, `ddf5868d2`) | These read a structured field the SSE parser does not record yet; the message-pattern cluster is landed | S |
| P1 | `pi-image` / `pi-decision` API family (`39bfcfca1`, `c2f3a5cea`, `f7470d066`, `f25aecaa1`) | Radius dynamic image/decision catalogs need the two APIs; without them the gateway's non-chat models cannot dispatch | L |
| P1 | Image usage/cost accounting (`ccda1f74b`, `a512c3fe2`, `d02145c49`, `e5d93ea0a`, `bff71c709`) | Image-model spend is reported as text-token zero today | M |
| P1 | `--agent-dir` flag (`dd71a6fc7`) | Resume cannot pin the agent directory | M |
| P1 | OSC 7577 resume (`cf419553d`, `145785f0d`) | New terminal protocol; deferred by decision | L |
| P1 | Image-generation `aspectRatio`/`size` (`c863bdf19`) | Options type + request body; deferred by decision | M |
| P2 | Codex Responses behavior (`b9aae3596`, `a588a7bc4`, `fcc33744b`, `edfe6b2ef`, `bb1a2b354`, `69a699348`) | Prompt-cache continuity across thinking levels; developer-item system prompt | M |
| P2 | Prompt/run admission race (`c0b022eb1`) | Same-tick second prompt errors instead of queueing | M |
| P2 | `/tree` summary range (`12a7ca7ee`) | Summarizes the requested target, not the resulting leaf | S |
| P3 | Install telemetry removal (`484da3a86`) | Cleanup only | S |

Everything listed as Open but not in this table is a UI-text or polish item:
recorded here, not scheduled.

## Bulk N/A

The remaining commits in `v1.5.2..v1.8.0` group as follows. Each group maps to
nothing in `pir` by construction, not by omission:

- **Chord / durable chord** — `pir`'s durable kernel replaces the chord tracker
  wholesale (`durable/chord/mod.rs:1-20`); upstream chord work has no target.
- **P2 / P3 lanes and evals** — upstream-only harness plumbing; `pir` has no
  counterpart for the eval runner or the P-lane bookkeeping.
- **Scripts, CI, release tooling** — TypeScript build scripts, `scripts/` and
  `.github/` changes do not cross into a cargo workspace.
- **Docs and changelog** — tracked through `CHANGELOG.md` and this page instead.
- **Upstream test-only commits** — they test TypeScript internals; the port's
  equivalent coverage lives in `tests/`.

## Unreleased (`v1.8.0..origin/main`)

1,019 non-merge commits are recorded only. No port decision is made here: an
upstream change is absorbed after it ships in a tag, unless it is a critical
fix that cannot wait. The range is re-audited when the next release cuts.