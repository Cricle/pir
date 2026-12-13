//! pir's conversation storage, on its own.
//!
//! Two planes, two features:
//!
//! - **`session`** — [`session_manager`]: the append-only JSONL session tree
//!   (byte-interoperable with upstream pi's coding-agent format), its
//!   projection to model-visible messages, branch/session search, retention,
//!   and the `memmap2` tail-page reader. Without the feature the manager is a
//!   working in-memory session and every file-backed constructor returns
//!   [`session_manager::SESSION_PERSISTENCE_DISABLED`].
//! - **`compaction`** — [`compaction`]: the context-compaction algorithms
//!   (trigger predicate, projected cut points, summarizers, paged and branch
//!   summarization) built on that session tree.
//!
//! Both sit on `pir-ai-types` alone: the `Message`/`Usage` value types, the
//! on-disk record set (`pir_ai_types::session::types`) and the Unicode-aware
//! token estimators are all there, so this crate has **no** workspace
//! dependency other than that one. `pir-core` re-exports it at the historical
//! `crate::session_manager` / `crate::compaction` paths, so no engine call site
//! or embedder path changed when the 21k lines moved out.
//!
//! # What stays in the engine
//!
//! `AgentSession` and its 2k-line compaction glue (`agent_session::compact`)
//! are `impl AgentSession` files, not a package boundary — they name the whole
//! session struct. They stay in `pir-core` and call into this crate; the
//! engine-side stub when the feature is off lives there, not here.
//!
//! # Process identity and file identity
//!
//! [`process_probe`] (cross-platform pid liveness + start token) and
//! [`file_identity`] (`(dev, ino)` / `(volume serial, file id)`) travel with
//! the session manager because its append cache and session lock need them.
//! They are re-exported by `pir-core` at their historical paths, so the `jobs`
//! supervisor and the spill-file exception keep resolving.

#![deny(unsafe_code)]
// Front ends (`pir-tui`) and the engine read items that used to be
// crate-private. Widening those items also widens a few signatures whose
// helper types stay internal; they are not part of a stable API, so the leak
// lint is allowed here instead of making every helper a public type.
#![allow(private_interfaces, private_bounds)]
// Documentation gate: intra-doc links are checked, so a rename cannot leave
// them silently dangling. `warn` (not `deny`) mirrors the engine crate.
#![warn(rustdoc::broken_intra_doc_links)]

// The algorithms are ALWAYS compiled: the engine's `agent_session::compact`
// glue names the whole API and is not a package boundary, so the only
// switch that can actually strip code here is `session` (the persistence
// plane, whose in-memory stubs live in `session_manager`).
pub mod compaction;

pub mod file_identity;
pub mod process_probe;
/// The projection metadata types both planes share (always compiled — the
/// session manager builds them even with the algorithms compiled out).
pub mod projection_types;
pub mod session_manager;

/// Convenience alias matching the engine's `crate::Result`, so moved code keeps
/// its `crate::Result<T>` signatures unchanged and the engine can still use `?`
/// across the crate boundary (`anyhow::Error` is the engine's error type).
pub type Result<T> = anyhow::Result<T>;
