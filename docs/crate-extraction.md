# Further crate extraction & SDK feature control

This is the follow-up to the `pir-js-runtime` extraction. The goal there was a
runnable JS runtime usable without `pir`; the goal here is different: **an SDK
embedder should be able to compile a subsystem out entirely** — "压缩我不要
了", "session 我不要了" — and have its code *and* dependencies disappear from
the build.

The state on the ground, measured before any edit (`pir-core/src` ≈ 294k
lines):

- Most large subsystems were **already** feature-gated: `mcp`, `env-daemon`,
  `client`, `server`, `jobs`, `shell_embed`, `skills`, `sdk`, `foreman`,
  `native_cli`, `subagent`, the builtins, `extensions`, `brush`, `context-mode`.
  A feature-off build already omits them.
- The modules with **no switch at all** were `session_manager/` (14.1k lines —
  `session` gated only `memmap2`, not the module), `compaction/` (7k — no
  feature existed anywhere), `env_client/` (7.3k), `checkpoints.rs` (1k), and
  `diagnostics.rs`/`cache_warmer.rs` (663/272).

## What was extracted

### 1. `pir-session` — conversation storage (21.5k lines)

A new workspace member owning:

| Module | Lines | What it is |
|---|---|---|
| `session_manager/` | 14,115 | The append-only JSONL session tree, projections, branch/session search, retention, tail-page reader |
| `compaction/` | 7,014 | Trigger predicate, cut points, summarizers, paged + branch compaction |
| `process_probe.rs` | 195 | Cross-platform pid liveness + start token |
| `file_identity.rs` | 234 | `(dev, ino)` / `(volume serial, file id)` file identity |

Dependencies: `pir-ai-types`, `serde`, `serde_json`, `regex`, `tokio`, `tracing`,
`uuid`, `memchr`, `libc` (Unix), `windows-sys` (Windows). **No `pir-core` edge**
— verified by `cargo tree -p pir-session | grep -c pir-core` → `0`, and by
`tests/version_consistency.rs::extracted_crates_never_depend_on_the_engine`.

`pir-core` re-exports it at every historical path
(`crate::session_manager::…`, `crate::compaction::…`, `crate::process_probe::…`,
`crate::file_identity::…`) with `pub use`, so no call site and no `pir::…`
consumer changed. The 275 `AgentSessionConfig { … }` literal sites are
untouched.

### 2. `pir-ai-types` — three leaf pieces that had to move first

The extraction required breaking three edges that would otherwise have become
crate cycles. All three landed in the existing `pir-ai-types` crate (no new
crate):

- **`paths`** — `agent_dir`, `home_dir`, `resolve_path_str*`,
  `encode_cwd_dir_name`, `sessions_dir*`, `default_session_dir_path*`. Pure path
  math; the four historical wrappers (`ai::providers::agent_dir`,
  `coding_agent::context::agent_dir`, `session_manager::agent_dir`,
  `pir_js_runtime::paths::agent_dir`) now delegate to it.
- **`seam::{CompactionFn, CompleteFn}`** — the loop's compaction hook and the
  summarizer callback. Pure signatures over existing types; they break the
  `compaction ↔ agent::agent_loop` cycle.
- **`tokens`** — the Unicode-aware token estimators
  (`estimate_request_context_tokens`, `estimate_message_tokens`, …) plus the
  `CompactionConfig` / `CompactionResult` data types. The estimators broke the
  `ai::provider → compaction` reverse edge (`clamp_max_tokens_to_context` calls
  one on every request); the data types keep an `AgentSessionConfig` literal
  nameable in every build.

`threshold_model_for` and `settings_compaction_config` could not move: they
name `ProviderRegistry` and `Settings`, both engine-only. They now live in
`agent_session/compaction_settings.rs` and keep their historical re-exports in
`coding_agent::print`.

## The feature story — and one honest limitation

The user's two worked examples get different answers:

| Want | Switch | Result |
|---|---|---|
| "session 我不要了" | `--no-default-features` (or omit `session`) | ✅ `SessionManager` still exists as a working **in-memory** session (the existing `session`-off stubs inside `pir-session`, 57 `cfg` sites); JSONL persistence, discovery, retention and the `memmap2` tail-page reader are gone. No call site changes shape. |
| "压缩我不要了" | — | ⚠️ **Not independently switchable.** `compaction` is a marker alias of `session`; both come on together. |
| "两个都不要" | `--no-default-features` | ✅ Minimal SDK profile; the persistence plane is stripped to in-memory stubs and the compaction user-facing paths are disabled. Note: the compaction *algorithm modules* remain compiled — `pir-session::compaction` is exported unconditionally because the engine's `AgentSession` glue still names its types (see below). Only the persistence code is actually removed from the build graph. |

**Why compaction cannot be switched off alone.** The engine's
`agent_session/compact.rs` is 2,051 lines of `impl AgentSession`, not a package
boundary — it names the whole session struct. A feature-off measurement found
**44 compile-time references** from `prompt_loop`, `stats`, `events`,
`session_store`, `session_commands` and `agent_session.rs` into about **25
algorithm types** (`BorrowedCompactionPreparation<'a>`, `CutEntryRef<'a>`,
`ProjectedEntry`, `SummarizationRetryObserver`, the `CompactionFn` hook, …).
Every one of those call sites sits inside a branch that is unreachable when
compaction is disabled (`compaction_config() == None`), but Rust still requires
the types to exist. Making that combination compile would mean either
duplicating the whole algorithm type system into a stub or adding dozens of
`#[cfg]` forks across six files — code forking that defeats the point of a
clean extraction. Per the decision recorded during this work, that combination
is **not supported**; `compaction` shares the `session` switch instead.

The `compaction` feature name is retained as an alias so no manifest breaks;
enabling it alone enables `session` too.

## Everything else — deliberately not extracted

| Subsystem | Size | Why it stays |
|---|---|---|
| `mcp/` + `plugins/builtin/mcp.rs` | 12.7k + 5.7k | Already fully feature-gated. The `mcp` feature's `extensions` implication is spurious (zero `crate::extensions` code refs) but harmless: removing it would save nothing the `mcp` flag does not already control. The host-side bridge stays in the engine. |
| `ai/` | 50.2k | The engine's body: provider wire adapters, auth flows, config_value resolution all reach into `plugins`, `agent`, `coding_agent`. Extraction would recreate the monolith. Individual providers are already feature-gated. |
| `coding_agent/` | 45.2k | The CLI/RPC/print hosts and the tool implementations — the engine itself, not a leaf. |
| `agent/`, `agent_session/` | 10.9k / 38.5k | `agent_session` is `impl AgentSession` files; `agent` is the loop. Both are the engine. |
| `config/` | 9.7k | Settings schema/migrations are cross-cutting and already partially gated. |
| `checkpoints.rs`, `diagnostics.rs`, `cache_warmer.rs` | 1k / 663 / 272 | Small, deeply inlined into tools and the agent loop; a feature here would save little and fork many call sites. Left in place. |
| `client/`, `server/`, `jobs.rs`, `shell_embed/` | various | Already feature-gated (`client`, `server`, `jobs`, `brush`). |

## Registration & gates

The new crate is wired into everything the previous extraction established:

- `Cargo.toml` `[workspace].members` + `[workspace.dependencies]`.
- `crates/pir-core/Cargo.toml`: `pir-session` dependency; `session =
  ["pir-session/session"]`; `compaction = ["session"]`.
- `.github/workflows/release.yml` `PUBLISH_ORDER`: `pir-session` after
  `pir-ai-types`, before `pir-core`.
- `scripts/feature_matrix.sh`: `SUPPORT_CRATES` += `pir-session`
  (`EXPECTED_SUPPORT_ROWS` 38 → 40, total 135 → 136; 96 root-package rows +
  40 support-crate rows).
- `tests/suites/source_hygiene.rs` and `tests/unsafe_gate.rs`: the new source
  root is walked by both.
- `tests/unsafe_gate_allowlist.txt`: the four moved unsafe files were
  re-keyed from `crates/pir-core/src/…` to `crates/pir-session/src/…`
  (`file_identity.rs 4`, `process_probe.rs 9`, `session_manager/retention.rs 4`,
  `session_manager/tail_page.rs 1`). `jobs.rs` keeps its 7-block allowance in
  core (the supervisor stayed behind).

## Verification

Aligned with the `pir-js-runtime` round:

```bash
# independence (the gate that actually matters)
cargo tree -p pir-session | grep -c pir-core              # 0
cargo check -p pir-session --lib --no-default-features    # in-memory only
cargo check -p pir-session --lib                          # full crate

# the two supported profiles
cargo check -p pir-core --lib                             # default/full
cargo check -p pir-core --lib --no-default-features       # minimal SDK

# gates
cargo test -p pir-sdk --test zz_merged_8 \
    version_consistency::extracted_crates_never_depend_on_the_engine -- --exact
# unsafe_gate + source_hygiene (zz_merged_2)
bash scripts/feature_matrix.sh
```

All independence and build checks above pass on this tree. Note: this
worktree carried unrelated unfinished changes from other refactors when this
work started (in `pir-builtin-context-mode`, `pir-builtin-tool-search`,
`coding_agent/rpc.rs`, `plugins/tool_repair.rs`, `tool_selection.rs`); those
were repaired minimally so the compiler could reach this work, and should be
committed separately from the extraction.

## Follow-up: in-place cohesion cleanup

A later pass made the structure clearer without adding crates or changing
feature semantics:

- `pir-core` internals use `pir_ai_types` directly (a hygiene test enforces
  it), and the local `now_ms` / path-resolution duplicates were removed.
- The compaction JSON wire shapes moved into `agent_session/compact_wire.rs`
  so the `impl AgentSession` module owns only session behaviour.
- `pir-js-runtime/src` joined the source and unsafe gates; its unsafe inventory
  was generated by the gate's own helper and reviewed.

The remaining god modules (`agent_session.rs`'s `use super::*` children and
`coding_agent/print.rs`) were deliberately left intact: splitting them safely
needs per-file import analysis far larger than a mechanical move, and would
risk behaviour changes in the cleanup pass. They are documented here rather
than left looking overlooked.
