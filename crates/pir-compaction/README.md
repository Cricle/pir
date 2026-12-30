# pir-compaction

pir's context-compaction **policy**, with no session store attached.

This crate is the engine-free half of `pir-session::compaction`:

- `algorithm` — the trigger predicate (`should_compact`), the token estimators
  over projected entries, and the cut-point selection that decides what a
  compaction keeps, summarizes or drops.
- `chunking` — the bounded splitter and the streaming chunker: the exact
  serialized-weight math that keeps every summarizer request inside the model
  window.
- `prompts` — the upstream-verbatim summarization prompts and framing limits.
- `evidence` — the deterministic evidence block (goals, progress, file
  operations) appended to a summary.
- the crate root (`engine`) — message serialization, the chunk writer, span
  framing, the retry/usage plumbing and the file-operation ledger.

Everything depends only on `pir-ai-types` value types (`Message`, `Model`,
`Usage`, the session entry types). `pir-session` re-exports every item at the
historical `pir_session::compaction::…` paths, so consumers keep their imports;
the session-facing half (projection-backed preparation, branch summarization,
paged compaction) stays in `pir-session` because it owns the store.
