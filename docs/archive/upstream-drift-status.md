# Upstream drift status — audited through pi v1.5.2

Static code audit of the port against the upstream pi source tree.
Two baselines: the per-commit classification below covers
`HEAD = 38ff99177` ("fix(durable): continue runs after tool handoffs",
2026-10-24, tag `v1.4.0` + 62 commits), and a later section carries the
2026-11-15 sync audit against `v1.5.2` (`b4afdddf44e`, 2026-11-10, 641 commits).
Read-only: every row is **code evidence read from this tree**, not a test run.
Nothing here replaces `cargo check`, the test suites, ConPTY or release gates;
current gate evidence is [`../RESULTS.md`](../../RESULTS.md) and the port map is
[`../MAPPING.md`](../../MAPPING.md).

## Counts

| Range | Commits | Diff |
|---|---:|---|
| `3daa20280..38ff99177` — everything since the recorded baseline | **184** | 597 files, +44,149 −13,594 |
| `3daa20280..2ec55d808` — the 2026-10-19 audited window | 74 | (previous record) |
| `2ec55d808..38ff99177` — drift after that window | **110** | — |
| `v1.4.0..38ff99177` — drift after the v1.4.0 tag | **62** | 266 files, +12,716 −3,052 |

The baseline in `.migration-info` (`commit=3daa20280`, 2026-10-13) is
unchanged: this document refreshes the *drift* record, not the port baseline.
`v1.4.0` is `4a080252f`; `38ff99177` is the last commit of the audited set.

## Classification — all 62 commits in `v1.4.0..HEAD`

| # | Commit | Change | Status | Evidence / what is missing |
|---:|---|---|---|---|
| 1 | `38ff99177` | continue runs after tool handoffs | **Landed** | `durable/harness/generation.rs::finish_tool_round`: only `terminate` selects the final boundary; the handoff reset is appended first and every non-terminal round continues at `postTools` in the handoff's context; regression in `tests/suites/durable_generation.rs`. |
| 2 | `6c2fd73b0` | deferred storage of throttled commits | **Landed** | `session/line.rs` implements `CommitPersistence::Deferred`/hold/flush (already present, contrary to the earlier audit); `harness/generation.rs::commit_partial` and the `harness/tool.rs` progress writer now pass `CommitOptions::deferred()`, so throttled writes are adopted in memory and stored by the next commit/close/deadline. Test: `partial_throttle_commits_at_the_interval`. |
| 3 | `d0aa218cb` | cheaper container copies in Delta's tracker / applyImmutable | N/A | The chord tracker is not ported (replaced by the full-draft diff, `durable/chord/mod.rs:1-20`); `durable/chord/apply.rs` takes the revision by value and has no container-copy path to tune. |
| 4 | `f321e5bdd` | docs(chord) delta README, appendText | N/A | Documentation for the unported tracker; see row 3. |
| 5 | `1de2d7ade` | Kimi K3.1 Pro treated as K3 family | **Landed** | `catalog/moonshotai.json:1` — `kimi-k3.1-pro`/`-highspeed` carry the K3 compat (`thinkingFormat:"openai"`, `supportsReasoningEffort:true`, `supportsMidConvoToolAdditions`) and costs 2/10 and 4/20; `catalog/kimi-coding.json:1` — `k3.1-pro` priced 2/10 with the same compat. |
| 6 | `bdb151774` | PendingOps fuzz-test headroom | N/A | Test-only, and `PendingOps` itself is not ported. |
| 7 | `d8d99950a` | PendingOps folding; Watch delivers once per busy period | N/A | chord `watch` is out of scope by decision (`MAPPING.md:23`; `durable/chord/mod.rs:1-20`). |
| 8 | `1e42501bb` | keep `pi.live` cached in a cost test | N/A | Test-only. |
| 9 | `da412b039` | `appendText`; durable partial commits append | **Landed** | `durable/harness/partial_changes.rs` ports `PartialChanges`: text/thinking deltas commit through `AssignPlan::Append` and tool-call arguments replay the incremental `StreamingJsonMirror` changes; `harness/json.rs` gained the assign plan. The `pi.live` draft is no longer re-serialized whole on every flush. Chord `appendText` is N/A (row 3); durable half is covered. |
| 10 | `f715a15c1` | parse streamed tool-call arguments incrementally | **Landed** | `ai/api/anthropic.rs:2228` (`parse_streaming_tool_arguments` per `partial_json` delta), `ai/api/openai/sse.rs:121,442` (incremental JSON reader on `tool_call_delta`), `ai/api/bedrock.rs:1454`, `ai/api/mistral.rs:1131`. |
| 11 | `136b87e8a` | changelog policy docs | N/A | Docs/process only. |
| 12 | `acf83acfd` | restore changelog attributions | N/A | Docs only. |
| 13 | `e9c3ac9d9` | drop changelog author attribution | N/A | Docs only. |
| 14 | `a8fe8e0ad` | missing changelog entries | N/A | Docs only. |
| 15 | `1c8cb1781` | bound image line search by tallest image | **Landed** | The Kitty metadata registry ports upstream `kittyImageMetadata`/`maxKittyImageRows`: `register_kitty_image_metadata` (`tui/terminal_image.rs:585`, called from `render_image` at `:1141`), the monotonic `get_max_kitty_image_rows` (`:608`, upstream `terminal-image.ts:367-370`) and the registry lookup `get_kitty_image_metadata` (`:684`). The scrolled painter's backward search is bounded by `get_max_kitty_image_rows()` (`tui/core.rs:5174`, the upstream `layout.ts:364` bound). Pins: `tests/suites/tui_image_preview_units.rs::kitty_metadata_registry_evicts_the_oldest_entry_past_its_bound` (`:650`) and `scrolled_painter_repaints_a_partially_scrolled_image_with_the_crop_controls` (`:804`). |
| 16 | `4464442f9` | crop boxed images scrolled above the viewport | **Landed** | `crop_kitty_image_line` (`tui/terminal_image.rs:806`) ports upstream `cropKittyImageLine` (`terminal-image.ts:471-483`) with the exact no-op set, control order (`y=`,`h=`,`r=` appended after dropping existing `y`/`h`/`r`) and source-rect math. Wired into `render_scrolled` at both upstream call points: bottom clip inside the window (`tui/core.rs:5153-5166`, upstream `layout.ts:339-344`) and the image line above the viewport re-painted at the window top (`:5173-5197`, upstream `layout.ts:359-378`). Exact-byte pins incl. the upstream fixture `y=66,h=34,r=1` and the placement `\x1b_Ga=p,q=2,C=1,c=3,i=42,y=66,h=34,r=1\x1b\\`: `tests/suites/tui_image_preview_units.rs:471,502`; painter integration: `:804` (crop), `:843` (fully visible -> byte-identical), `:881` (unregistered -> untouched). |
| 17 | `a7b94a03f` | preserve literal data in Gemini tool schemas | **Landed** | `ai/api/google/shared.rs:717` (six name maps, incl. `dependencies`), `:728` (sixteen subschema keywords), `:753-782` (rewrite only in schema-bearing positions). |
| 18 | `7314819f0` | send `const` as `enum` in Gemini tool schemas | **Landed** | `ai/api/google/shared.rs:692` applies `rewrite_const_as_enum` to `parametersJsonSchema`; `:775-782` rewrites string/number `const` to a single-value `enum`. |
| 19 | `ed76cca69` | fork test asserts copied content | N/A | Test-only (behaviour covered by row 20). |
| 20 | `8ddc44ec8` | write a forked session through one fd | **Landed** | `session_manager/mod.rs:3567-3585` builds the whole fork body in memory and writes it once through a single handle (temp file, fsync, rename) — the per-entry reopen the commit removes cannot occur. |
| 21 | `f3fa8bd92` | do not count faux cache writes as input | N/A | pir has no `faux` provider in `src` (only JS shim names in `tests/ai_shims.rs`); the accounting path does not exist. |
| 22 | `606af8662` | show model names in model selectors | **Landed** | `tui/selector.rs::get_distinct_model_name` ports the upstream word rule; `/model` rows append ` (name)` only when it adds information (`new_with_names`), and the `/scoped-models` rows in `tui/terminal.rs` use the same helper. Tests: `tests/tui_model_names.rs`. |
| 23 | `5e106ab1c` | `NativeWatchable` | N/A | No watch layer in the port (rows 7, 36, 40). |
| 24 | `3953e9ef4` | todo example returns undefined on validation errors | N/A | Upstream ships it as `packages/coding-agent/examples/extensions/todo.ts`; `examples/` here holds Rust SDK examples only. |
| 25 | `c55972086` | changelog entry | N/A | Docs only. |
| 26 | `c8ec752cf` | skip fd/rg downloads on unsupported architectures | N/A | pir searches in-process with the `ignore`/`grep-*` crates (`coding_agent/tools/grep.rs:1-6`) and never downloads `fd`/`rg` binaries. |
| 27 | `ff6896471` | iTerm2 word characters for double-click selection | **Landed** | `tui/altscreen_search.rs:121` — `WORD_SELECTION_JOINERS = ["/","-","+","\\","~","_","."]`, used by `word_selection_columns` (`:3354-3365`). |
| 28 | `bc73eb8b1` | remove stale Rex comment | N/A | Comment removal in the image module. |
| 29 | `ede2c9b46` | docs + `--help` text fixes | N/A | Documentation/`--help` copy for the Node CLI; pir documents its own `--export <file> [output]` (`coding_agent/cli.rs:654`). |
| 30 | `36be9c612` | decode `pi.exec` output across UTF-8 chunk boundaries | N/A | Node-only defect. pir captures raw bytes and decodes once at the end (`extensions/runtime/exec.rs:161-176`), so a split code point cannot be replaced by U+FFFD. |
| 31 | `8a2ebd385` | stop nested blockquote rendering growing exponentially | **Landed** | `tui/markdown/render.rs` — both quote renderers (`render_block_range` and `render_markdown_block_one`) now take the upstream `width < 3` branch: children render at the current width with no border and no re-wrap, so nesting cannot triple per level. Widths `>= 3` use `width - 2` directly (no `.max(1)` clamp). |
| 32 | `6dfb54678` | start when a configured package fails to install | **Landed** | `coding_agent/package_manager.rs:2992-2996` — an install error is recorded in `failures`, the package is skipped, startup continues; `:2507` warns instead of failing. |
| 33 | `9ffd27cfa` | accept only http/https OAuth URLs | **Landed** | `mcp/oauth.rs` — `safe_url` accepts only `http`/`https` (upstream `oauth/types.ts:126-134`), so `issuer`, `authorization_endpoint`, `token_endpoint` and `registration_endpoint` are all validated before the URL handler sees them; `authorization_servers` entries go through the same helper instead of a bare `Url::parse`. |
| 34 | `e3bc05e87` | fixed low top-level effort with Anthropic per-message effort | **Landed** | `ai/api/anthropic.rs:1173` — `ANTHROPIC_MANAGED_EFFORT = "low"` with the upstream rationale (organizations cap effort and reject higher values) on the constant; the trailing marker replays the same constant. `tests/suites/ai_adapters_w11.rs`, `tests/suites/ai_adapter_fixes.rs` assert `"low"`. |
| 35 | `3141dfdcf` | merge commit (watchable) | N/A | Merge only; both sides are classified in rows 36 and 37. |
| 36 | `a2fd25f56` | `Watchable` | N/A | chord watch out of scope (`MAPPING.md:23`). |
| 37 | `a1836b06c` | npm 12 `pack --json` in preview-packages | N/A | Release script (`scripts/preview-packages.mjs`); no counterpart here. |
| 38 | `14c811841` | `responseModel` on pi-messages terminal events | **Landed** | `ai/types/messages.rs:477-481` (`responseModel` field); propagated at `agent/agent_loop.rs:4499-4531`, `extensions/runtime/dispatch.rs:400-437`, `protocol/schemas/types.rs:201`. |
| 39 | `906e1302f` | Bun 1.4.4 for standalone binaries | N/A | CI workflow only. |
| 40 | `42cb822f1` | shared watch-handle implementation | N/A | chord watch out of scope (rows 7, 36). |
| 41 | `936e5f40a` | drop `autoevals` dependency | N/A | `packages/evals` is not ported. |
| 42 | `8c03fef4d` | rank contiguous fuzzy matches; search session fields separately | **Landed** | Session search: tiered fields plus contiguous-occurrence scoring (`session_manager/search.rs:1117-1118`, `:1296-1390`). Shared selector scorer: `tui/fuzzy.rs` is now `score_positions` + greedy alignment + "score every contiguous occurrence, keep the best" (upstream `fuzzy.ts:88-115`), so `/model`, autocomplete and settings search share the ranking. |
| 43 | `90d5cf784` | shorter device-code guidance | N/A | Docs only. |
| 44 | `7151099d0` | confirm device-code browser and clipboard actions | **Landed** | `ai/auth/interaction.rs` `AuthEvent::DeviceCode` carries `open_browser_on_confirm`/`copy_code_on_confirm` (all provider flows updated; JS stream parses both); `tui/command_dialogs.rs::AuthSelector` shows the Enter hint and performs the one-shot clipboard/browser action (http/https only, failures non-fatal). Test: `tests/tui_commands_parity.rs::auth_selector_device_code_confirm_is_one_shot_and_optional`. |
| 45 | `c60de42e9` | preserve `pi.exec` spawn errors | **Landed** | `extensions/runtime/exec.rs:230-240` returns `stderr: "failed to spawn `<cmd>`: <err>"` with `code: 1` instead of an empty stderr. |
| 46 | `1c720d285` | HTML export deeper than the call stack | N/A | Node call-stack artifact in `template.js`; pir renders the export in Rust (`coding_agent/export_html.rs`) with no recursive JS tree walk. |
| 47 | `64627838b` | `messageId` + `timestamp` in markdown transformer context | **Landed** | `plugins/services/mod.rs::MarkdownTransformContext` carries type/streaming/width/message id/timestamp; `MarkdownTransformer::transform_with_context` and `RendererService::transform_markdown_with_context` plumb it to native transformers, and the TUI's `RendererRequest.options` adds `messageId`/`timestamp` for the JS chain. Test: `tests/plugin_renderer_completion.rs::native_markdown_transformer_receives_the_persisted_message_context`. |
| 48 | `9359adf0c` | render system messages in HTML export | **Landed** | `coding_agent/export_html.rs` now renders the leading system message as `System Prompt` + `Available Tools` and later ones as `System Prompt Update` with named section/tool changes (`system_message_text`, `system_message_update_text`, `describe_system_update`, `is_leading_system_entry`); system entries use the new `.system-entry` CSS. Test: `tests/suites/export_html.rs::export_renders_leading_system_prompt_and_later_system_updates`. |
| 49 | `27cc6bfc0` | stop macOS shell groups before killing them | **Landed** | `coding_agent/tools/bash.rs` (unix tree-kill) — `#[cfg(target_os = "macos")] killpg(SIGSTOP)` before `killpg(SIGKILL)`, best effort, with the upstream race note (`shell.ts:239-251`); Linux keeps the direct kill (`tasklist_lock`). |
| 50 | `74f468640` | trust bot in PR gate | N/A | CI config. |
| 51 | `be14d9732` | open a Harness read-only | **Landed** | `HarnessOptions.read_only` / `SessionOptions.read_only` / scheduler read-only open: `open` loads running tasks as committed without restart counting, `resume()` returns `ReadOnlySession`, commits with writes are refused before storage (empty commits succeed), and `wake()` is always inactive. Test: `tests/suites/durable_harness.rs::read_only_open_keeps_a_running_task_and_refuses_writes`. |
| 52 | `476a303c1` | drop `min-release-age` from managed `npm ci` | N/A | npm-invocation detail of the Node package manager. |
| 53 | `ac80dd88f` | approve contributors | N/A | Repository metadata. |
| 54 | `b9fb2b854` | renumber durable docs examples | N/A | Documentation/examples for `packages/durable`. |
| 55 | `92ab53602` | adopt callback inside the commit; watch types; explicit retirement | **Landed (native equivalent)** | The Rust kernel has one serialized writer: `session/line.rs::run_commit` calls `adopt` after `Storage::commit` returns and before the next line command can begin, so no later commit can observe or run against an unadopted batch (equivalent to the callback contract; documented in `assemble.rs`). Watch retirement is explicit: `session/observation.rs` has `WatchEnd::{Retired, SessionClosed, …}` and `advance_retirement`/`retirement_operations`; `DocumentWatch` is the native `WatchHandle` counterpart. |
| 56 | `3bc6eebac` | hold Anthropic system updates past dropped assistant messages | **Landed** | `ai/api/anthropic.rs:1692-1694` — held updates flush only once the assistant message converted to blocks, so an empty/dropped assistant cannot leave an update before a user message. |
| 57 | `db774055e` | preview packages setup | N/A | CI/scripts only. |
| 58 | `2685de7a1` | dependency security updates | N/A | `package.json`/`package-lock` only. |
| 59 | `cae8d69e5` | OpenRouter-reported total cost | **Landed** | `ai/util.rs:445-484` (`apply_openrouter_reported_cost`, sets `totalFromProvider`), wired at `ai/api/openai/sse.rs:915-917` and `ai/api/anthropic.rs:2350-2351`; `ai/provider.rs:3605-3615` never overwrites a provider-billed total. |
| 60 | `5884ee681` | `/ir` imports a session from a `.jsonl` URL | N/A | The commit touches only `.pi/extensions/import-repro.ts`, a project-local user extension script; it is not part of the ported surface. |
| 61 | `7c22a93d0` | `totalFromProvider` flag on usage cost | **Landed** | `ai/types/stream.rs:27-53` (`totalFromProvider` serde field, `is_provider_billed`), set in `ai/util.rs:445-484`, `ai/classify.rs:254`, `ai/images.rs:443`; honoured at `ai/provider.rs:3605-3615`. |
| 62 | `58c0b02ce` | `[Unreleased]` changelog sections | N/A | Docs only. |

Totals: **28 Landed (27 direct + 1 native-equivalent), 0 Partial, 0 Open, 34 N/A**.

## Open and Partial items

None remain. Rows **15** and **16** (the fullscreen Kitty/iTerm2 crop/re-emit,
upstream `4464442f9`+`1c8cb1781`) landed: the metadata registry and
`crop_kitty_image_line` live in `tui/terminal_image.rs` and the scrolled painter
crops at both upstream call points in `tui/core.rs::render_scrolled`; the
`y=66,h=34,r=1` fixture bytes and the scrolled re-paint are pinned in
`tests/suites/tui_image_preview_units.rs` — see the row evidence. The last pass
closed the nine other previously-open/partial rows (1, 2, 9, 22, 44, 47, 48,
51, 55); the evidence is in each row. The earlier 110-commit window is fully
covered: the 23 spot checks plus the 16 previously unchecked commits below are
classified, and `bd3c9b823` is complete after the `/tree` branch-loadout
restoration landed.

## Spot checks in `2ec55d808..v1.4.0` (110 commits)

Checked (23 of 110), all by the same method:

| Commit | Change | Verdict | Evidence |
|---|---|---|---|
| `7f225f25d` | image input for System One classifiers | Landed | `ai/classify/system_one.rs:166-230` (`SystemOneImageInput::{Assets,Images,StateImageUrls}`, per-service `add_images`, 4-image cap) |
| `02726086d` | recovery omits truncated call's tool results | Landed | `agent_session/prompt_loop.rs:322-345` `trailing_attempt_ordinals` pairs the trailing assistant with the tool results answering its calls (the #11227 shape), `:361-400` persists `replacement: null` context edits for the whole pair; callers `:2573`, `:2778`. |
| `8c4e87389` | grep ignores ripgrep config | N/A | in-process engine, no spawned `rg` (`tools/grep.rs:1-6`) |
| `bd3c9b823` | activate extension tools registered after the loadout | Landed | Resume: `agent_session/tools.rs::restore_recorded_active_tools` takes the plugin registry's `(name, defaultActive, activatesOnRegistration)` entries, activates unmentioned default-active extension tools and keeps branch-removed tools inactive. `/tree`: `AgentSession::restore_branch_active_tools` replays the target branch's system declarations and installs the branch loadout as the active-tools override. Tests: `resume_activates_unmentioned_extension_tools`, `tree_navigation_restores_the_target_branch_loadout`. |
| `04a93bad8` / `adc5fa9f8` | client identity / attribution in pi-ai | Landed | `ai/provider.rs:3004-3024` (`default_attribution_headers`), `:1914-1917` |
| `adfc14461` | `/compact` instructions on split-turn prefix | Landed | `compaction/branch_summarization.rs:343-412` |
| `612a172e6` | escape regex metacharacters in fd queries | N/A | pir matches with its own scanner, no JS regex (`tui/altscreen_search.rs:625-628`) |
| `6e491cfa9` | retryable status codes as standalone numbers | Landed | `ai/util.rs:318-345` (ASCII lookaround equivalent) |
| `29057ece3` | retry Codex stream disconnects | Landed | `ai/util.rs:296-299` |
| `cedefc532` | ChatGPT Business workspace usage limit | Landed | `ai/util.rs:205-217` |
| `bdd9f0399` | `mcp.json` with a UTF-8 BOM | Landed | `config/mcp.rs:479` |
| `22dc6c26f` | expose `@earendil-works/pi-ai/models` to extensions | Landed | `extensions/api/shims.rs:187` |
| `885a564b3` | queue codemode scripts at the worker limit | Landed | `plugins/codemode_worker.rs:1249-1362` (semaphore admission with queueing) |
| `38847563f` | stack concurrent extension dialogs | Landed | `tui/terminal.rs:2163,2340-2366` (FIFO `dialog_queue` promotion) |
| `9df819de3` | restore terminal modes on exit without `stop()` | Landed | `tui/terminal.rs:20972` (`TerminalRestoreGuard`) |
| `2ed3118b0` | unclosed display math swallowing tables | Landed | `tui/markdown/latex_scan.rs:193-240` |
| `396ecd7b8` | Kitty images for Rex | Landed | `tui/terminal_image.rs::detect_from_environment` has the Rex branch before the outer-terminal checks: Kitty images, truecolor, hyperlinks; test `tests/tui_drift_w1.rs::d21_rex_reports_kitty_images_and_hyperlinks` |
| `0ed1b0431` | detect Rex for OSC 8 hyperlinks | Landed | Same Rex branch enables hyperlinks; the `PI_HYPERLINKS` override still wins |
| `26293e74f` | CJK emphasis in HTML export | N/A | upstream fix is in the `marked`-based template; pir converts markdown itself (`coding_agent/export_html.rs`) |
| `b2d0da6fe` | CJK emphasis next to punctuation | N/A | upstream adds `marked-cjk-friendly`'s `emStrong` tokenizer; pir's inline parser scans `**` delimiters directly (`tui/markdown/inline.rs`) |
| `fbc456d82` | xhigh thinking for Grok 4.3/4.5 | N/A | test expectation only |
| `73f8de80b` | recover from Copilot request-size overflow | Landed | `ai/util.rs:52,83` and `ai/api/mod.rs:530-541` (any HTTP 413 is overflow) |
| `d2e7d8b7c` | add MiniMax-M3.1-Flash | Landed | `catalog/minimax.json` (`MiniMax-M3.1-Flash` present) |
| `5c1736f82` | `checkpointWhen` required on document definitions | Landed | `durable/documents.rs` takes a required `DocCheckpointWhen` (no `Option`); `DocCheckpointWhen::never()`/`always()` are the explicit policies and every built-in/test call site supplies one. Tests: `durable_definitions::checkpoint_when_is_required_and_never_is_explicit`, `durable_publication::an_explicit_never_policy_keeps_the_edit_a_delta`, `a_true_policy_upgrades_the_edit_to_a_base` |

Checked (the 16 previously unchecked commits):

| Commit(s) | Topic | Verdict | Evidence |
|---|---|---|---|
| `16f5f0af4` | IndexedDbStorage | N/A | Browser-only storage backend; pir is a native Rust binary with no IndexedDB surface. |
| `4759f09fb` / `89e309581` / `4c25119f5` / `cae9fd28a` | SQLite WAL replication + revert | N/A | Upstream added and then reverted the replication stack; HEAD carries no replication. |
| `48c8f3228` | Replicated SQLite connection wrapper | N/A | Chord's replication surface is not ported; pir's SQLite storage is local-only by design. |
| `d9025a5f5` | Shared TelemetryStore + trace renderer + SQLite store | Partial | `crates/pir-telemetry/src/store.rs` and `crates/pir-telemetry/src/render.rs` provide `TelemetryStore`/`MemoryTelemetryStore`/`render_trace` (telemetry is its own published crate; `pir-core` re-exports it); the chord-specific SQLite telemetry adapter is N/A (no chord sqlite). |
| `e5fe9777b` | Drop models retired upstream | Landed (default) | `ai/providers/resolution.rs` default for `github-copilot` is now `gpt-6.1-sol` (was `gpt-5.4`); the frozen 43-provider catalog remains a pinned snapshot, not a live models.dev mirror. |
| `fdce48eb4` | Drop Codex models rejected for ChatGPT accounts | N/A | Catalog/model data snapshot decision; no Codex account-gated lifecycle in the port. |
| `530015d93` | Only announced removals list as unavailable | N/A (covered by adapter) | pir's `resolve_transcript` has only the mid-convo-system-messages switch; the Responses adapter tracks `unavailable_tools` in `openai_responses/shared.rs` when it renders removal notices. |
| `caa6967b6` | Keep prompt cache across tool changes on Responses | Landed-equivalent | `ResponsesToolSupport::Additions` + `append_system_tool_additions` reuse a deterministic `pi_tool_load_*` call instead of re-declaring tools. |
| `61060ddf8` | Resolve Windows shells from installation directories | Landed | `tools/powershell.rs::resolve_powershell_executable` now checks `%ProgramFiles%\PowerShell\7` and `%SystemRoot%\System32\WindowsPowerShell\v1.0` after PATH. |
| `28bea006b` | Accept Windows Store shell aliases | Landed | `tools/bash.rs::shell_path_exists` uses `GetFileAttributesW` (the `access(F_OK)` equivalent) on Windows, and both the bash and PowerShell resolvers use it; runnable Store aliases no longer fail a stat-based check. |
| `ea25697e9` | Managed install marker with UTF-8 BOM | N/A | The Node managed-install marker/self-update flow is not ported. |
| `f8ab362cc` | Clipboard helpers out of pi's process group | Landed | `tui/clipboard.rs::run_clipboard_command` sets `process_group(0)` on Unix, so Ctrl+Z cannot suspend the clipboard daemon. |
| `e28e70804` | ignore `.pi/settings.json` | N/A | Repository metadata. |

## Method

1. `git log`/`git show` in the upstream clone `c:/wp/empty/pi` enumerated the
   three ranges and, for each commit, its message **and** its file list — the
   list decides whether the change can have a counterpart here at all
   (`scripts/*.mjs`, `package-lock.json`, CI workflows, `packages/evals`,
   `packages/chord/watch.ts`, `.pi/extensions/*` are N/A by construction).
2. For every non-obvious row, the *behaviour*, not the commit title, was
   grepped in `src/`: `append_text`/`appendText`, `Watchable`/`NativeWatchable`,
   `PendingOps`, `total_from_provider`, `response_model`, `read_only`,
   `rewrite_const_as_enum`, `parse_streaming_tool_arguments`,
   `WORD_SELECTION_JOINERS`, `safe_url`, `ANTHROPIC_MANAGED_EFFORT`,
   `checkpoint_when`, `dialog_queue`, `MAX_CONCURRENT_LIVE_WORKERS`,
   `contains_retryable_status_code`, `default_attribution_headers`, and the
   respective catalog JSON entries.
3. Where the grep hit, the definition and at least one caller were read and
   cited by `file:line`; where it missed, the nearest related code was read to
   distinguish *Open* (the surface exists and the change is missing) from *N/A*
   (the surface does not exist in this architecture).
4. **Rows are static code evidence, not test runs.** No compiler, test suite,
   ConPTY, soak, A/B or release gate was executed for this audit; a `Landed`
   row says the code is present and reads like the upstream change, not that it
   passes any gate. Gate evidence lives in [`../RESULTS.md`](../../RESULTS.md).
5. Deliberately not covered: `src/` and `tests/` were not modified by this
   audit, and no attempt was made to resolve the open items — they are recorded
   here so the next sync pass can be scoped from evidence.

## 2026-11-03 implementation pass (code-verified)

The earlier audit's nine Open/Partial rows were re-checked against the tree and
closed: handoff continuation, deferred throttled commits, partial text/tool-arg
appends, model-name suffixes, device-code confirmation, markdown-transformer
context, HTML system-message export, read-only Harness open, and the adoption
ordering. Two rows were **stale**: the deferred-commit API (`Session::commit_with_options`,
`CommitPersistence::Deferred`, holds/flush) already existed in `session/line.rs`,
and watch retirement already existed (`session/observation.rs::{WatchEnd, advance_retirement}`),
so those rows were reclassified on code evidence rather than reimplemented.

Follow-up (2026-11-04): `/tree` branch-loadout recomputation for `bd3c9b823`
landed (`AgentSession::restore_branch_active_tools`; test
`tree_navigation_restores_the_target_branch_loadout`), and the 16 previously
unchecked commits in the 110-commit window are classified in the table above;
`28bea006b` now uses the `access(F_OK)`-equivalent attribute check. No open
items remain in the 110-commit window; rows 15/16 above (the Kitty crop) are now
**Landed** too, so the `v1.4.0..HEAD` window carries **0 Open** rows. Gates for
this pass: full `test_fast.ps1`
**6774 passed / 0 real failures** (2 load-flaky suites passed on serial
retry), `g_durable` 747/747, `g_ai` 763/763, `g_tui` 777/777,
`d32_resume_active_tools` 11/11, `cargo clippy --all-targets --all-features
--locked -- -D warnings` EXIT 0, `cargo fmt --all -- --check` EXIT 0.

## 2026-11-15 v1.5.2 sync audit

Upstream moved from the audited `38ff99177` (2026-10-24, `v1.4.0+62`) to
`v1.5.2` (`b4afdddf44e`, 2026-11-10): **641 commits / 3,116 files / +472,293
−37,474**. Most of that range is out-of-scope platform work (Chord, the
views/settings UI, evals, docs, release plumbing); **130 non-merge commits
touch the ported source surfaces** (`packages/coding-agent/src` or
`packages/ai/src`). Every one of those 130 is classified below from the commit
diff plus the current tree.

| Verdict | Commits |
|---|---:|
| Landed | 12 |
| Partial | 22 |
| Open | 54 |
| N/A (docs/tests/Node-only/out-of-scope feature) | 40 |
| Unverified | 2 |
| **Total** | **130** |

Full per-commit tables with `file:line` evidence were written to
`.play/evidence/upstream-v152/audit-half1.md` and `audit-half2.md` — local
working evidence that is **not tracked in the repository** (`.play/` is
gitignored), so the counts in the table above are the durable record. The
12/22/2 landed-or-partial items are summarized in the "Landed since the audit"
paragraphs below.

**Landed since the audit (2026-11-16)**, each with a regression test:
LiteLLM `context window exceeded` overflow, Zhipu 1308 non-retryable and
mid-reply stream-cut-short retry patterns (#11494/#11572/#11885); project-trust
"do not trust" precedence (#10947); OpenRouter max-token input margin (#11712);
grep lone-CR alignment (#11465); hidden-thinking empty label (#11470); smaller
PNG/JPEG selection (#11577); npm `realpath` prefix (#11396); provider ids
containing `/` (#11397); active-tool order on same-set re-apply (#11495);
branch-summary thinking level and live thinking-level recording
(#11482/#11888); default-model map refresh (#11467); cache-warming
`idle` default; `CLAUDE_CODE_VERSION` bump; OpenCode endpoint catalog
(#11434); Copilot classifier (#11679); Codex display name (#36142c1c); the
`qwen-token-plan-individual-cn` provider; npm `--no-audit --no-fund` and the
unchanged-version warning (#11469/#11571); prompt-template apostrophes and
escaped quotes (#11873); tool-search name-first ranking (#11331); `pi.exec`
`maxBuffer`/`truncated` (#11546); MCP `login`/`logout` `-l` with a name
suggestion (upstream `be15fe3c1`); `requiresNonNullAssistantContent`
(#8118); `promptCacheKeyMode` (#9442); grep context/limit semantics from the
engine (#11705); branch-summary context edits (#11680); tool-search field
weighting and coverage ranking (#11625/#11632); WSL helper cwd and
external-editor failure reporting (#11627); the deleted-cwd startup
diagnostic (#11511); OpenAI Responses' `session-id` header (#11793); the
canonical `auth.json` lock across path aliases (#11787); Dart/Nix/Groovy
syntax highlighting (#11790); MCP `authProvider` reporting plus the
provider-login redirect for `auth.provider` servers (#11791);
`requiresToolsWithToolHistory` and the omitted empty `tools` array
(#11891); the Windows PowerShell 5.1 native exit-code suffix (#11964);
transport errors that retain the deepest cause (#11783); shared
indentation preserved in single-line edit diffs (#9274); the custom find
backend's `limit + 1` proof (#11747); case-folded Windows resource, package,
and project-trust path keys (#11588); local `$ref` following in tool search
(#11850); the refresh-only MCP refresh guard plus sign-in's stored-client
refresh (#11743); root `$defs`/`definitions` in non-strict Anthropic schemas
(#9557); Unicode word segmentation in both tool-search tokenizers (#11037);
and web-URL-only OAuth opening plus control-character stripping in the
CLI/TUI sign-in displays and Radius endpoints (#11849); SDK runtime disposal
that aborts and settles an in-flight run before extension shutdown (#9126);
and PageUp/PageDown in autocomplete and `/settings` (#7629); and host-resolved
`keyText`/`keyHint` hints injected into extension tool/message/entry render
contexts (#11630).

**Remaining work.** After the 2026-11-16 batches and the 2026-11-17 TUI work,
three buckets remain (per-item landing record in `CHANGELOG.md`; A/B numbers and
raw-data paths in [`../RESULTS.md`](../../RESULTS.md)).

*Wave B — medium, each needs a small design pass* (upstream citations in the
audit tables):

1. Fork option for a missing session cwd (#11060, `4ea88379`): extend the
   TUI/startup prompt to Continue/Fork/Cancel, write the fork with the current
   cwd and parent session id, and fix `/import` copying before the cwd check.
2. Prompt/tree navigation overlap (#9154): reserve a prompt-preflight count
   across input hooks/auth checks so `navigate_tree` refuses while a prompt sits
   between submit and `_startRun`.
3. `pi auth login/logout` flags (#11823): `--no-browser`, `--api-key`, and the
   Radius MCP credential hook.
4. Package update version summary (#53/#54): record per-source before/after
   versions and claim "up to date" only after an actual check.
5. Queued steer/follow-up image normalization (#11862): resize at delivery
   time, not only on the idle prompt path.
6. Strict-tool rejection memory (#11860): remember per-session strict-mode
   rejections instead of retrying blindly.
7. Bash timeout after shell exit (#11613): report the shell exit code in the
   timeout message when pipes stay open; Windows needs a design decision because
   the reader-grace loop already returns before the deadline.

*Wave C — deferred feature families* (not parity bugs; they need their own
design and data refresh): Anthropic message threads, Bedrock strict-tool
fallback, the pi-schema coercion/validation superset, extension-package
changelog UI, MCP client-ID metadata `auto`, temporary npm/git source scopes,
the edit-splice engine, and the views/settings/Chord families.


**Closed on 2026-11-23**: Markdown-transformer message surfaces (#11756,
`registerMarkdownTransformer(fn, { messageTypes })`) and `ctx.ui.custom()`
blocked program status (#11851/#11471, both component forms, retained while
hidden). The same pass added `ctx.sessionManager.getSessionDir()`.

Two rows are **Unverified** (`b2cb6292` credential-write settle on exit,
`80d4d3c8` overlay reset on reload): their surfaces do not exist in the Rust
architecture or could not be established from code alone. No row was left
unclassified.
