//! [`McpManager`]: one MCP server registry plus its live connections.
//!
//! Shared by the `mcp` builtin plugin (session lifetime) and the `pir mcp`
//! CLI (one-shot checks). Servers connect lazily on first use (upstream
//! behavior - server processes start when needed, not at startup) and stay
//! alive for the session; a dropped connection reconnects on the next call.
//!
//! # One root per manager
//!
//! The agent directory handed to [`McpManager::new`] is resolved once, at
//! construction, and is this manager's single source of truth for every path
//! it derives outside a server process:
//!
//! * the global `mcp.json` read by [`McpManager::load_config_files`],
//! * the MCP log (`<root>/mcp.log`), and
//! * the OAuth credential store (`<root>/mcp-auth.json`).
//!
//! A runtime agent-dir change (`PIR_AGENT_DIR` edited while a manager lives)
//! never moves a live manager by itself: every derivation reads the ONE root,
//! so config discovery cannot follow the environment while the log and the
//! credentials stay on the construction-time directory (the split-brain this
//! module used to allow). A caller that pushes a different directory into
//! [`McpManager::load_config_files`] is reported and pinned back to the root
//! instead of silently splitting the two.
//!
//! A changed agent dir takes effect through [`McpManager::re_root`] — the
//! plugin's `/reload` path. It runs the same teardown as
//! [`McpManager::shutdown`] (every live connection is closed, so no transport
//! keeps using the old sign-in state or diagnostics) and then replaces the
//! root, its log and its credential store as ONE unit. Re-rooting only the log
//! and the credential store would split servers (discovered from the new
//! directory) from the state they were opened with, so the three move together
//! or not at all.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use crate::config::mcp::{McpExposure, McpHttpServerConfig, McpServerConfig, McpStdioServerConfig};

use super::client::{
    DiscoveryInvalidation, McpClient, McpClientOptions, ServerEvent, STATELESS_ERROR_CODES,
};
use super::error::McpError;
use super::http;
use super::log::McpLog;
use super::protocol::{CallToolResult, McpTool};
use super::registry::{get_mcp_tool_exposure, McpServerEntry, McpServerRegistry, McpServerSource};

mod types;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use types::*;
mod core;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use core::*;
mod status;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use status::*;
mod connection;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use connection::*;
mod guards;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use guards::*;
mod config;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use config::*;
mod failure_cache;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use failure_cache::*;
