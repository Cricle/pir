# pir-session

Conversation storage for pir, on its own: the append-only JSONL session tree,
its projections, branch/session search and retention, the `memmap2` tail-page
reader, and the context-compaction algorithms built on them.

It depends only on `pir-ai-types` — **not** on `pir-core` — so an embedder can
use session storage without linking the engine. `pir-core` re-exports it at the
historical `crate::session_manager` and `crate::compaction` paths, so no call
site or `pir::…` consumer changed when the code moved out.

## Features

- `session` *(default)* — the persistence plane: JSONL reader/writer, session
  discovery, retention and the tail-page reader. Off, `SessionManager` is a
  working **in-memory** session and every file-backed constructor returns
  `SESSION_PERSISTENCE_DISABLED`.
- `compaction` *(default; marker)* — the algorithms are always compiled: the
  engine's `agent_session::compact` glue is 2,051 lines of `impl AgentSession`
  and is too entangled with the prompt loop to stub independently. `compaction`
  is therefore a marker alias of `session` in `pir-core`; both come on
  together. A direct `pir-session` dependency with `default-features = false`
  can enable either feature independently (`compaction` stays a no-op marker
  there). See `docs/crate-extraction.md` in the workspace root.

## License

MIT OR Apache-2.0.
