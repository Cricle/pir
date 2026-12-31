//! pir's context-compaction policy, free of the session store.
//!
//! This crate is the **engine-free half** of `pir-session::compaction`
//! (architecture candidate C2): the trigger predicate and cut-point selection
//! ([`algorithm`]), the bounded chunk splitter and streaming chunker
//! ([`chunking`]), the summarization prompts ([`prompts`]), the deterministic
//! evidence block ([`evidence`]) and the summarization engine itself
//! ([`engine`], re-exported at this crate's root).
//!
//! Everything here is `Message`/`Model`/`Usage` math over
//! [`pir_ai_types`] value types: no session tree, no JSONL, no filesystem, no
//! terminal. `pir-session` depends on this crate and re-exports every name at
//! the historical `pir_session::compaction::…` paths, so existing call sites
//! (and the `pir::compaction::…` facade) are unchanged.
//!
//! The session-facing half — projection-backed preparation
//! (`prepare_compaction*`, `compact_with_preparation*`), branch summarization
//! (it walks `SessionManager`) and paged compaction (it reads the tail page) —
//! stays in `pir-session`, which owns the store those operations need.
//!
//! ## What moved, verbatim
//!
//! | from `pir-session/src/compaction/` | to |
//! |---|---|
//! | `algorithm.rs` | [`algorithm`] |
//! | `chunking.rs` | [`chunking`] |
//! | `evidence.rs` | [`evidence`] |
//! | `prompts.rs` | [`prompts`] |
//! | `mod.rs` lines 112–1746 + the file-operation ledger functions | [`engine`] |
//!
//! Two seams are injected instead of named, because the types they name belong
//! to the session data plane: [`algorithm::CutEntryMeta`] (implemented by
//! `ProjectionEntryMeta`) and [`algorithm::ProjectionEntrySource`] (implemented
//! by `ProjectedSessionEntry`). Both impls live in `pir-session`, so
//! `projection_cut_refs` / `CutEntryRef::from_projection` are called exactly as
//! before.

#![deny(unsafe_code)]

mod engine;

/// The summarization engine (moved verbatim from `pir-session`'s
/// `compaction/mod.rs`): message serialization, the chunk writer, span framing,
/// retry/usage plumbing and the file-operation ledger.
///
/// Glob re-exported at the crate root because `chunking` and `evidence`
/// address these items as `super::…`, exactly as they did inside
/// `pir-session`; that keeps both modules byte-identical to their previous
/// home.
pub use engine::*;

pub mod algorithm;
pub mod chunking;
pub mod evidence;
pub mod prompts;
