//! The `mcp` builtin plugin (upstream
//! `packages/coding-agent/src/extensions/mcp/**`, ~3.5k lines):
//!
//! - server sources: `~/.pi/agent/mcp.json` + the trust-gated project
//!   `.pi/mcp.json` (via [`crate::config::mcp`]) + `pi.registerMcpServer()`
//!   calls from JS extensions (via the runtime's `mcp_server_defs` surface,
//!   mirroring the `registerProvider` pattern);
//! - lazy connections: registering the plugin never starts a server; servers
//!   connect on first use (a fresh `session_start`, direct tool calls, or
//!   `pir mcp check`), with per-server timeouts and HTTP retry backoff.
//!   `/reload` is a teardown, not a first use: the `session_start` it emits
//!   (`reason: "reload"`) leaves every server down, and the retained
//!   discovered snapshot keeps their bridges callable, so the next call
//!   reconnects from the reloaded entry. Only an entry the reload's config
//!   pass added or changed reconnects eagerly (the rebuild tail's reconcile);
//! - each server tool becomes a registry tool named `mcp__<server>__<tool>`
//!   (sanitized, hash-suffixed on collision) with the JSON-schema parameters
//!   from `tools/list`, sequential execution, and results mapped to pir
//!   `ToolResult` (content blocks: text/resource/embedded -> text/details);
//! - `mcp_servers_change` events are dispatched to JS extensions whenever
//!   servers register/unregister (queued at registration time and flushed by
//!   the host right after the registry rebuild that queues them; the
//!   `session_start` handler keeps a fallback flush for entries queued before
//!   the first rebuild);
//! - stderr + lifecycle events land in `<agentDir>/mcp.log`;
//! - **discovery auto-activation** (upstream `ensureDiscoveryActive`): a
//!   server configured with `codemode` exposure (the default) makes the
//!   session activate the `codemode` tool, and a `deferred` exposure makes it
//!   activate `tool_search` — otherwise the MCP tools would be callable only
//!   from tools that are themselves inactive. The activation *unions* the
//!   names into the session's active set (never replacing the user's
//!   `--tools`/`setActiveTools` choice), tracks which names this plugin added
//!   (`codemode` is removable again when no enabled server needs it; names the
//!   user chose are never removed), and is recomputed on every registry
//!   rebuild, `/reload`, `session_start`, `/mcp` changes, and the binding of a
//!   fresh session context. `autoEnableCodemode` (top-level in `mcp.json`,
//!   default `true`) suppresses the `codemode` half only.
//! - **direct-bridge activation is prunable** (upstream activates `direct`
//!   tools on registration and `hideTools`/`setExposure` remove them again):
//!   a default-tools session's direct bridges are unioned into the active set
//!   and their names are tracked as plugin-owned, so disabling a server,
//!   changing its exposure away from `direct`, or excluding a name (exact or
//!   `*` pattern) removes the bridge from the set. A disabled server's
//!   bridges are registered as `hidden` (upstream `hideTools`), so a stale
//!   set entry can neither declare nor call them. An explicit
//!   `--tools`/`--no-tools` selection is never widened or pruned.
//!
//! Documented gaps vs upstream: no aggregate resources/prompts *tools* (the
//! client protocol methods exist and `is_mcp_tool_name` already covers their
//! names; the `list_mcp_resources`-style tool set lands with the resource-tools
//! stream), and truncated output is not mirrored to a temp file. MCP OAuth is
//! implemented (`src/mcp/oauth.rs`, driven by `pir mcp login/logout` and the
//! in-session `/mcp login|logout` subcommands).
//!
//! ## `/mcp`
//!
//! Upstream's `pi.registerCommand("mcp", ...)` (index.ts:1258-1381) is ported
//! here: `login`/`logout`/`reconnect` with upstream's server-picking rules and
//! its usage string, the interactive manager (server list -> per-server action
//! menu -> exposure picker) in TUI mode, the plain `formatStatus` text in
//! print/RPC mode, upstream `getArgumentCompletions`, and the
//! `Run /mcp to fix.` startup report. Enable/disable and exposure changes to a
//! file-defined server are written through
//! [`crate::coding_agent::cli::mcp_config_upsert`] (the `pir mcp add/remove`
//! writer); extension-registered servers keep them session-only, like
//! upstream. `list`/`enable`/`disable`/`remove` are pir extras kept from the
//! earlier handler (`remove` is session-scoped; upstream has no removal).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use base64::Engine as _;
use serde_json::Value as JsonValue;

use crate::agent::tool_batch::{ToolExecutionMode, ToolResult};
use crate::agent::tool_execution::{
    AgentTool, BoxFuture, ToolContext, ToolExposure, ToolNamespace, ToolReach, ToolRegistry,
};
use crate::config::mcp::{McpExposure, McpServerConfig};
use crate::mcp::manager::{DiscoveredTool, McpManager, McpStatusSnapshot, MCP_OUTPUT_MAX_BYTES};
use crate::mcp::protocol::CallToolResult;
use crate::mcp::registry::{McpServerEntry, McpServerSource};
use crate::mcp::transport::frame_cap_label;

use crate::plugins::plugin::{
    AgentPlugin, EventInterest, PluginContext, PluginEvent, PluginEventOutcome, PluginFuture,
    RegistrationContext,
};
use crate::plugins::source::PluginInfo;
/// The manager-state follow-up of one registry rebuild's server passes
/// ([`McpPlugin::sync_config_files`] / [`McpPlugin::apply_js_server_defs`]):
/// which servers the manager must act on at the rebuild tail, because their
/// entry was added, changed, or removed since the previous rebuild.
///
/// Drained by [`McpPlugin::reconcile_config_servers`], which the host runs at
/// the rebuild's enqueue point ([`McpPlugin::flush_server_changes`]).
#[derive(Default)]
struct ConfigServerFollowUp {
    /// Entries added or changed: their live connection was created from the
    /// OLD entry, so it is released and the server re-discovered, publishing
    /// the tools of the current entry. Only an entry that REPLACES one the
    /// manager may already be serving queues an add (the config pass's
    /// mid-session file entry, the JS pass's re-registration of a name this
    /// rebuild removed or that a live connection was created from); a
    /// brand-new name is the session's initial configuration for its source
    /// and rides the session-start/lazy-wait discovery instead, so
    /// registration never starts a server.
    reconnected: BTreeSet<String>,
    /// Entries removed: their live connection is released (the removed
    /// entry's process must not outlive it, and a re-added entry must connect
    /// from its own config, never the removed one's).
    removed: BTreeSet<String>,
}

impl ConfigServerFollowUp {
    /// Queue one added/changed entry (the pass replaced its registry entry).
    pub(crate) fn mark_reconnected(&mut self, server: &str) {
        self.removed.remove(server);
        self.reconnected.insert(server.to_owned());
    }

    /// Queue one removed entry. A name a LATER pass re-added moves back to
    /// `reconnected` (release + re-discovery covers the re-add).
    pub(crate) fn mark_removed(&mut self, server: &str) {
        self.reconnected.remove(server);
        self.removed.insert(server.to_owned());
    }

    /// Absorb the follow-up of a later pass in the same rebuild (a rebuild
    /// runs the config pass and the JS-def pass); the last action per name
    /// wins.
    pub(crate) fn merge(&mut self, other: Self) {
        for server in other.reconnected {
            self.mark_reconnected(&server);
        }
        for server in other.removed {
            self.mark_removed(&server);
        }
    }
}

/// Who put one discovery tool (`codemode` / `tool_search`) into the session's
/// active set.
///
/// Upstream writes `pi.setActiveTools([...active, ...activate])` and never
/// removes anything; pir can outlive the reason for an activation (a server
/// removed or disabled mid-session), so it tracks ownership to remove **only**
/// the names it added. A name that was already active when this plugin first
/// looked — an explicit `--tools codemode`, a JS `setActiveTools`, a user's
/// `tool_search` load — is `External` and is never removed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DiscoveryToolOwnership {
    /// Not active, or not yet observed.
    #[default]
    Unowned,
    /// Added by this plugin's auto-activation.
    Owned,
    /// Already active before auto-activation; belongs to the user/another
    /// extension.
    External,
}

impl DiscoveryToolOwnership {
    /// The decision for one name: record ownership and update `next` in place.
    ///
    /// `desired` is the upstream gate (an enabled server needs the tool, the
    /// tool is registered with a reach, and — for codemode — the config flag
    /// allows it). Present-but-not-owned becomes `External` on first sight and
    /// stays there; desired-and-absent is appended and owned; no-longer-desired
    /// owned names are removed.
    pub(crate) fn reconcile(&mut self, next: &mut Vec<String>, name: &str, desired: bool) {
        let present = next.iter().any(|active| active == name);
        if present && *self != Self::Owned {
            *self = Self::External;
        }
        if desired && !present {
            next.push(name.to_owned());
            *self = Self::Owned;
        } else if !desired && *self == Self::Owned {
            if present {
                next.retain(|active| active != name);
            }
            *self = Self::Unowned;
        }
    }
}

/// Per-name ownership of the two discovery tools.
#[derive(Debug, Default)]
struct DiscoveryOwnership {
    codemode: DiscoveryToolOwnership,
    tool_search: DiscoveryToolOwnership,
}

/// An in-session `/mcp` override. Applied by
/// [`McpPlugin::sync_config_files`] and [`McpPlugin::apply_js_server_defs`] on
/// every registry rebuild, so a change is not undone by the next pass.
///
/// Config-file entries persist their enable/disable and exposure changes to
/// the defining `mcp.json` (through the same writer `pir mcp add/remove`
/// uses), so they need no override; the override carries the *session-only*
/// changes: extension-registered servers (which have no file) and the
/// `/mcp remove` action (pir's session-scoped removal; upstream has no
/// remove action).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ServerOverride {
    /// Hide the entry for the rest of the session.
    removed: bool,
    /// Force the entry's `enabled` flag.
    enabled: Option<bool>,
    /// Force the entry's base exposure.
    exposure: Option<McpExposure>,
}

impl ServerOverride {
    /// Whether the entry is hidden for the session.
    pub(crate) fn is_removed(self) -> bool {
        self.removed
    }
}

/// The session-facing half of the plugin, shared with the `/mcp` command
/// handler.
///
/// The handler is a `'static` closure and cannot capture `&self`; this cell
/// carries everything it needs. [`PluginContext`] clones are cheap and the
/// services inside hold weak session/host handles, so storing one does not
/// keep the session alive (no cycle).
struct McpSessionState {
    /// The context bound by [`AgentPlugin::on_context`], if any.
    context: RwLock<Option<PluginContext>>,
    /// The `mcp.json` top-level `autoEnableCodemode` (default `true`).
    auto_enable_codemode: AtomicBool,
    /// The `mcp.json` top-level `builtinTools` (default `true`). When true,
    /// a server without an explicit `exposure` defaults to `direct` instead
    /// of upstream's `codemode`. This is the file-level default; entries from
    /// a legacy flat-shaped file are pinned to `codemode` through
    /// [`Self::server_builtin_tools`].
    builtin_tools: AtomicBool,
    /// Per config-file server: whether the `builtinTools` default applies.
    /// Rebuilt by every config pass. A server from a legacy flat-shaped
    /// `mcp.json` maps to `false` (that shape has no flag slot, so it keeps
    /// upstream's `codemode`); a wrapper-shaped file's servers map to the
    /// merged file-level flag. Names absent here (extension registrations)
    /// fall back to [`Self::builtin_tools`].
    server_builtin_tools: RwLock<BTreeMap<String, bool>>,
    /// Which discovery tools this plugin added to the active set.
    discovery: Mutex<DiscoveryOwnership>,
    /// Direct-exposure MCP bridges this plugin unioned into a default-tools
    /// session's active set (upstream activation on registration).
    ///
    /// The active-set cell only holds names, so after this plugin MATERIALIZES
    /// the direct bridges into it (a recompute write for the discovery tools
    /// materializes the whole set) it must remember which of those names it is
    /// responsible for: the names are pruned when the server is disabled, its
    /// exposure stops resolving to `direct`, or a default-tools exclusion
    /// matches them. Names an explicit `--tools` selection or a JS
    /// `setActiveTools` put there are never pruned (see
    /// [`McpSessionState::recompute`]).
    bridge_owned: Mutex<BTreeSet<String>>,
    /// `/mcp` session overrides, applied on every registration pass.
    overrides: RwLock<BTreeMap<String, ServerOverride>>,
    /// Extension registrations an `mcp.json` entry of the same name shadows,
    /// as upstream-shaped lines (upstream `overridden`, index.ts:288/351-354),
    /// rebuilt by every JS-def pass and surfaced through
    /// [`McpPlugin::status`] / the `/mcp` report.
    overridden: RwLock<Vec<String>>,
    /// The outcome of the latest [`AgentPlugin::on_event`] session-start
    /// discovery (upstream `waitForDirectServers` + `reportProblems`): which
    /// servers failed and which were still connecting when the aggregate
    /// budget elapsed. Retained so a status consumer or a test can see them
    /// after startup; the per-server errors themselves live on the manager's
    /// connection states and in `mcp.log`.
    startup_report: RwLock<Option<crate::mcp::manager::StartupDiscoveryReport>>,
    /// The trusted project's `mcp.json`, where the manager saves project
    /// overrides of global servers (upstream `projectConfig`, index.ts:299-
    /// 311; `None` when the project is not trusted, exactly like upstream
    /// leaving it undefined). Rebuilt by every config pass.
    project_config: RwLock<Option<std::path::PathBuf>>,
}

/// The `mcp` builtin plugin.
pub struct McpPlugin {
    info: PluginInfo,
    manager: Arc<McpManager>,
    /// The agent directory this plugin resolved when it was built (the same
    /// one its manager's log, OAuth store and config root come from).
    ///
    /// Every config pass reads THIS value — [`Self::register`] and the
    /// `/mcp enable` restore path never re-resolve `PIR_AGENT_DIR` for a path,
    /// so the env cannot move discovery while the manager keeps its log and
    /// credentials on the construction-time directory (env audit §D5). A live
    /// env value that differs is still read, but only to surface the
    /// divergence as a diagnostic. [`AgentPlugin::on_reload`] is the one place
    /// a changed directory takes effect: it re-roots the manager and stores
    /// the new resolution here, both from the same read.
    agent_dir: RwLock<std::path::PathBuf>,
    /// Whether [`Self::agent_dir`] came from the PROCESS ENVIRONMENT
    /// ([`Self::new`]) rather than from the caller ([`Self::with_cwd`]).
    ///
    /// It decides whether [`divergent_live_dir_line`] may fire at all: only an
    /// environment-derived directory can drift away from the live variable.
    /// An explicit directory is the caller's choice (a session cwd, an SDK
    /// agent dir, a test scratch dir) and must never be reported as a
    /// misconfiguration just because the process-level variable points
    /// somewhere else. `on_reload` keeps it as constructed: a reload re-reads
    /// the environment only for the environment-derived form.
    env_scoped_agent_dir: bool,
    /// A caller's explicit directory for the NEXT reload (see
    /// [`Self::set_reload_agent_dir`]).
    ///
    /// `on_reload` resolves this first, then the process environment (only for
    /// an environment-derived plugin), then the current directory. It is how a
    /// host re-roots the plugin without touching shared process state.
    reload_agent_dir: RwLock<Option<std::path::PathBuf>>,
    /// The JS runtime handle, attached by [`crate::plugins::PluginHost::build`]
    /// so registration changes flush as `mcp_servers_change` events.
    js: RwLock<Option<crate::extensions::ExtensionHandle>>,
    /// Names registered from JS extensions during the previous registry
    /// rebuild; names that disappear by the next rebuild are unregistered
    /// (upstream `unregisterMcpServer` semantics), and a name whose deleted
    /// `mcp.json` entry used to shadow it is restored by the SAME rebuild:
    /// [`Self::sync_config_files`] unregisters stale config entries before
    /// the JS pass runs, so the JS registration lands again.
    extension_registered: RwLock<BTreeSet<String>>,
    /// Names whose `mcp.json` entry the latest [`Self::sync_config_files`]
    /// pass actually (re)registered. A rebuild re-runs `register()`, and the
    /// registry queues a `mcp_servers_change` per register call, so unchanged
    /// entries are kept out of the registry entirely; the JS pass below
    /// consults this set to emit its `overridden` change only when the
    /// shadowing config entry truly changed.
    config_changed: RwLock<BTreeSet<String>>,
    /// The manager-state follow-up of the latest registry rebuild's passes
    /// (see [`ConfigServerFollowUp`]): the servers whose config/JS entry was
    /// added, changed, or removed. Written by [`Self::sync_config_files`] and
    /// [`Self::apply_js_server_defs`] (merged, one pass each, in that order),
    /// drained by [`Self::reconcile_config_servers`] at the rebuild's
    /// enqueue point — the host calls [`Self::flush_server_changes`] right
    /// after the rebuild.
    config_follow_up: RwLock<ConfigServerFollowUp>,
    /// Whether [`Self::sync_config_files`] has run before. The FIRST pass
    /// registers the session's initial configuration, whose discovery rides
    /// the normal paths (session-start `McpManager::discover_all` and the
    /// lazy wait hooks), so it queues no re-discovery of its own entries; a
    /// name that is (re)registered by a LATER pass was added or changed
    /// mid-session (an `mcp.json` edit) and must be re-discovered.
    config_synced: AtomicBool,
    /// The session-facing state: the bound [`PluginContext`], the
    /// `autoEnableCodemode` flag, discovery-tool ownership, and `/mcp` session
    /// overrides. Shared with the `/mcp` handler (an `Arc`, no cycle).
    state: Arc<McpSessionState>,
    /// Servers whose live connection offers resources (upstream
    /// `serversWithResources()`): the exposure gate of the aggregate resource
    /// tools ([`crate::mcp::registry::MCP_RESOURCE_TOOLS`]) and the server set
    /// they list. Refreshed by [`Self::refresh_resource_servers`] on every
    /// event dispatch (a connection gained/lost between rebuilds changes the
    /// next `register()` pass).
    resource_servers: RwLock<BTreeSet<String>>,
    /// The set of CONNECTED servers the last [`Self::refresh_resource_servers`]
    /// probe ran against: the probe's `has_resources` check needs the live
    /// client (which can reconnect a dropped transport), so it only runs when
    /// this set changes.
    resource_probe_state: RwLock<Vec<String>>,
    /// The aggregate budget of the session-start discovery (upstream
    /// `startupWaitMs`, `DEFAULT_STARTUP_WAIT_MS = 10_000`,
    /// `extensions/mcp/index.ts:93`): the first prompt waits at most this
    /// long for the configured servers, then continues. A server still
    /// connecting is reported as pending and discovered in the background, so
    /// the cap never disables it. Set once at construction; tests shrink it
    /// through [`Self::with_startup_budget`].
    startup_budget: std::time::Duration,
}
/// The `overridden` line upstream builds for a registration that lost to an
/// `mcp.json` entry (index.ts:351-354), with pir's source spelling for the
/// config file path.
fn overridden_line(name: &str, extension_path: Option<&str>, source: &McpServerSource) -> String {
    let extension = extension_path
        .filter(|path| !path.is_empty())
        .unwrap_or("<js-extension>");
    format!(
        "\"{name}\" registered by {extension} is overridden by \"{name}\" in {}",
        source_text_of(source)
    )
}

/// The diagnostic for a live `PIR_AGENT_DIR` that moved away from the
/// directory this plugin resolved at construction (or at the last reload).
///
/// The plugin NEVER follows the live value: every path it derives (config
/// discovery through the manager's root, `mcp.log`, `mcp-auth.json`) comes
/// from its one resolved directory, and the move takes effect only through
/// [`AgentPlugin::on_reload`]. Reporting it keeps the env audit's diagnostics
/// contract — a split is surfaced, not silently honoured — with the same
/// "rooted at" wording the manager's own divergence line uses.
///
/// `env_scoped` says whether THIS plugin's directory came from the process
/// environment ([`McpPlugin::new`], the CLI path) or was supplied by its
/// caller ([`McpPlugin::with_cwd`]: the plugin host's session cwd, an SDK
/// agent, a test). Only the environment-derived form can diverge: an explicit
/// directory is chosen on purpose, so comparing it against the ambient one
/// would report every embedder as misconfigured.
fn divergent_live_dir_line(resolved_root: &std::path::Path, env_scoped: bool) -> Option<String> {
    if !env_scoped {
        return None;
    }
    let live = crate::coding_agent::context::agent_dir();
    if crate::mcp::manager::same_dir(&live, resolved_root) {
        return None;
    }
    Some(format!(
        "{}: ignored; this MCP plugin is rooted at {} (its config, log and credentials stay together; a changed agent dir takes effect on /reload)",
        live.display(),
        resolved_root.display()
    ))
}
mod payload;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use payload::*;

mod plugin_ctor;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_ctor::*;

mod plugin_sync;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_sync::*;

mod plugin_hooks;
#[allow(unused_imports)] // crate-visible items only
pub use plugin_hooks::*;

mod surface;
#[allow(unused_imports)] // crate-visible items only
pub use surface::*;

mod bridge;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use bridge::*;

mod result;
#[allow(unused_imports)] // crate-visible items only
pub use result::*;

mod resource_tool;
#[allow(unused_imports)] // crate-visible items only
pub use resource_tool::*;

// Sub-module surfaces: the MCP layers below the facade keep their historical
// paths through these glob re-exports; siblings reach them via `super::`.

mod bounded;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use bounded::*;
mod command_ui;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use command_ui::*;
mod commands;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use commands::*;
mod content;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use content::*;
mod convert;
pub use convert::*;
mod discovery;
pub use discovery::*;
mod manager;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use manager::*;
mod plugin_agent;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_agent::*;
mod plugin_config;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_config::*;
mod plugin_exposure;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use plugin_exposure::*;
mod reach;
pub use reach::*;
mod resources;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use resources::*;
mod state;
#[allow(unused_imports)] // crate-visible items only
pub(crate) use state::*;
mod tool_bridge;
pub use tool_bridge::*;

mod mcp_command;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use mcp_command::*;
