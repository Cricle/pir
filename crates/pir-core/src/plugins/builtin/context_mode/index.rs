//! SQLite/FTS5 knowledge base for the `context-mode` builtin.
//!
//! ## Storage
//!
//! One SQLite database per project at
//! `<agent_dir>/context-mode/<project-hash>.db` (`agent_dir` is the shared
//! agent-dir resolution; the hash is a stable FNV-1a of the canonical cwd).
//! The connection is opened lazily on the first index/search/stats/purge and
//! lives behind one `Mutex`; every database operation runs on
//! `spawn_blocking`, so the async executor never blocks on SQLite. WAL mode +
//! a busy timeout let a second pir process read while this one writes.
//!
//! `chunks` is the metadata table (source, content type, title, line range);
//! `chunks_fts` is a standalone FTS5 table (`porter unicode61`, so "caching"
//! finds "cached"/"caches") whose `rowid` equals `chunks.id`. Inserts/deletes
//! touch both in one transaction, so the pair never drifts.
//!
//! ## Chunking
//!
//! Markdown is split at ATX headings; fenced code blocks are opaque (a `#`
//! line inside a fence never starts a section, and fences are never split
//! across chunks). Sections larger than ~4 KiB are split at blank lines
//! outside fences, keeping the heading title with a `(part N)` suffix. Other
//! content is split at blank lines around ~2 KiB. Every chunk records its
//! 1-based line range.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::tool_batch::ToolResult;
use crate::agent::tool_execution::{AgentTool, BoxFuture, ToolContext};
use anyhow::{anyhow, Context as _};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

mod model;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use model::*;
mod store;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use store::*;
mod search;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use search::*;
mod retention;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use retention::*;
mod paths;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use paths::*;
mod walk;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use walk::*;
mod tools;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tools::*;
mod doctor;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use doctor::*;
