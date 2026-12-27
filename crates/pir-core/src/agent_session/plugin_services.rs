//! Live, Rust-native [`PluginContext`] binding for an [`AgentSession`].
//!
//! This module is the production implementation of the service spine declared
//! in [`crate::plugins::plugin::services`]: it builds one [`PluginServices`]
//! set from the live session and
//! [`PluginHost::bind_context`](crate::plugins::PluginHost::bind_context) hands
//! it to every native plugin once per construction. The JS face keeps its
//! existing host functions; nothing here re-serializes typed values.
//!
//! # What is live
//!
//! | Service | Backing |
//! |---|---|
//! | [`SessionService`] | session `Arc`s (cwd, model/thinking cells, idle/pending cells, scoped models, tool registry) plus the plugin host's live registry |
//! | [`MessageService`] | a bounded native-action queue on [`AgentSession`] drained by `apply_extension_notifications` through the SAME `consume_send_message` / `consume_send_user_message` / `consume_append_entry` handlers as the JS host functions; the queued payloads are byte-identical to the JS wire shapes |
//! | [`ToolService`] | `callable_tools` from the session's merged-registry memo; `execute_tool` through a session-rooted [`NestedToolExecutor`] so the FIRST call runs the same scheduler/gate path as a model-issued call (`tool_call`/`tool_result` hooks, execution mode, per-file mutation queue, `background: true` detach) with the session's live abort signal, session environment and update channel; image blocks survive into the returned result; `exec` as a direct subprocess with cwd/timeout/abort; `update` through the one `tool_execution_update` dispatcher |
//! | [`UiService`] | the JS runtime's bounded notification queue (shared with `ctx.ui.*`), bound only when that presentation sink exists; `select`/`confirm`/`input`/`editor` enqueue the SAME `DialogRequest` notification the JS host fn produces and await a one-shot reply registered on the host's native dialog cell, resolved by the SAME TUI overlay responder (`respond_dialog`'s native branch); native widget/footer/header factories write the host-scoped factory registries and emit the SAME registration/removal notifications as the JS prelude; terminal input stays on the TUI boundary |
//! | [`ProviderService`] | the session's `Arc<ProviderRegistry>` (physical model, auth environment), its plugin-owned typed-provider table, the shared dynamic overlay for runtime JSON registrations, the virtual-model overlay, the `mcp` builtin's shared registry, and the process-wide native provider-auth hook table (login/refresh/logout seam; registrations are last-wins, bounded, and removed on this binding's teardown) |
//! | [`RendererService`] | host-owned native renderer registries (message/entry by custom type, markdown transformers in registration order, tool resolver chains + fallback); panic-isolated and exposed to the TUI through the bound context |
//! | [`CompletionService`] | host-owned native completion registries (per-command argument providers, global autocomplete providers); `suggest` merges/dedupes in provider order and isolates panics |
//! | [`FlagService`] | the JS runtime's flag store (CLI value > default) or the unified registry's native `FlagDef`s |
//! | [`StatusService`] | a process-local live cell; [`PluginHost::statuses`](crate::plugins::PluginHost::statuses) merges it |
//! | [`EventService`] | a bounded synchronous `pi.events` bus |
//!
//! The two renderer/completion services are **host-scoped**: the registries
//! live in a weak per-`PluginHost` cell owned by this module, so rebinding the
//! same host (`bind_context` is the documented invalidation point) reuses the
//! plugin registrations instead of recreating them, and the TUI reads the
//! same services through `PluginHost::context()`. Native widget/header/footer
//! factories are written by [`LiveUiService`] into the same host-scoped cell
//! and resolved by [`NativeRendererService`]: one `FactoryWidget` cache in the
//! TUI, one refresh path, no second cache. Native factories win at a slot the
//! JS face also registered; removing the native registration reveals the JS
//! one (see `tui::renderers`).
//! `ProviderService` registration and completion are live here. A typed
//! [`ProviderBox`](crate::ai::provider::ProviderBox) registered through
//! `register_provider_impl` lands in a plugin-owned table keyed by this
//! binding's owner id: the registry immediately lists its models and every
//! session stream/complete path dispatches through it, while teardown removes
//! only this binding's slots (parent/sibling registrations of the same id are
//! revealed again instead of being deleted). Runtime JSON
//! `register_provider`/`unregister_provider` use the shared dynamic overlay
//! with the same identity-checked teardown and restore the displaced entry;
//! `register_virtual_model` writes the virtual overlay and restores the
//! displaced registration/route callback on teardown; and `complete` projects
//! virtual selections exactly like a session request (physical route, route
//! callback, system prompt, token override) and streams through the session
//! registry (resolved credentials included). Declarative
//! [`RegistrationContext`](crate::plugins::RegistrationContext) provider
//! definitions still flow through the unified plugin registry's next sync.
//! On [`SessionService`], every mutator with a
//! real backing is live: `abort` and `set_active_tools` write synchronously,
//! while `set_model`, `set_thinking_level`, `set_session_name`, `set_label`,
//! `compact` and `shutdown` schedule the existing async session operation on
//! the caller's tokio runtime (never blocking the caller). `wait_for_idle`
//! polls the run claim on a 25 ms tick. `new_session`, `fork`,
//! `navigate_tree` and `switch_session` are bound too: each records the SAME
//! [`SessionCommandAction`] the JS `commandAction` host fn builds, stamped
//! with this binding's [`SessionOrigin`], and the owning session host applies
//! it after the handler settles
//! ([`AgentSession::apply_session_command_actions`]). A storage-less session
//! records nothing — its session-control plane has no storage to replace.
//! The trait still returns `()` and carries no cancellation channel, so typed
//! results and caller cancellation remain
//! [`NativeSessionHost`](crate::agent_session::NativeSessionHost)'s job.
//! `reload` IS bound: it schedules [`AgentSession::reload`], which reloads
//! extensions, native plugins, tools, skills, prompts and themes in place
//! without moving the session (a refusal while a run is in flight is logged).
//!
//! # Native action queue
//!
//! `MessageService` is synchronous by contract (the JS face enqueues and
//! returns). A native call therefore builds the exact JSON payload
//! `sendMessageJson` / `sendUserMessageJson` / `appendEntryJson` receive,
//! queues it in [`AgentSession`]'s bounded
//! [`NATIVE_ACTION_QUEUE_CAP`](crate::agent_session::NATIVE_ACTION_QUEUE_CAP)
//! FIFO, and schedules `flush_native_actions` on the caller's runtime (no
//! runtime: the action waits for the next drain). The flush is also called
//! from `apply_extension_notifications`, so run boundaries and idle drains
//! apply native and JS actions through the same handlers and produce identical
//! persisted entries.
//!
//! # Native dialogs
//!
//! `UiService::select/confirm/input/editor` ride the SAME interactive dialog
//! channel as the JS `ctx.ui.*` methods:
//!
//! 1. the call builds the exact `{title, ...}` options payload the JS prelude
//!    spreads into `__pir_host.uiDialog`, and allocates an id from the host's
//!    [`NativeDialogCell`] (top-half `u64` range; JS ids are the low sequential
//!    range, so the two can never collide);
//! 2. it pushes ONE [`Notification::DialogRequest`] with those fields and that
//!    id onto the JS runtime's presentation queue — the queue the TUI drains
//!    and promotes in arrival order;
//! 3. it awaits the cell's one-shot reply. The TUI's existing dialog responder
//!    routes a native id to [`NativeDialogCell::respond`] instead of the JS
//!    `respond_dialog` channel, so submit, Esc/`Ctrl+C` cancel and the overlay
//!    timeout all resolve the native future through the same result mapping.
//!
//! The renderer re-entrancy rule is shared too: the check runs synchronously
//! at call time against the runtime's `has_ui`, the exact value the
//! `RendererUiGuard` clears while a renderer/factory callback owns the UI
//! thread. A dialog requested in that window resolves `None` immediately,
//! like the JS host fn's `null`, instead of parking a request only the blocked
//! thread could drain. A session configured without a UI sink keeps failing
//! closed with [`PluginServiceError::capability`].
//!
//! # Native provider auth hooks
//!
//! `ProviderService::register_auth_hooks` installs a typed
//! [`ProviderAuthHooks`] implementation for one provider id into the
//! process-wide [`provider_auth_hook_registry`]. The auth entry points
//! (`ai::auth::login_and_store`, `refresh_stored_oauth_credential`,
//! `cli::logout`) consult that table first:
//!
//! - **Precedence:** a native hook wins over the builtin flow and over a JS
//!   `providerConfig.oauth` callback (`JsOAuthFlow`) for the same provider.
//!   Exactly one login flow runs; the fallback runs only when no hook is
//!   registered or the hook reports `ProviderAuthError::Unavailable`.
//! - **Credential writes:** native login/refresh results are persisted through
//!   the same `FileAuthStorage` (`auth.json`) read-modify-write path as
//!   builtins, as `StoredCredential::ApiKey` or `StoredCredential::OAuth`.
//!   `Failed`/`Cancelled` return before the write, so the previous credential
//!   remains in place.
//! - **Ownership:** the table is bounded (`MAX_PROVIDER_AUTH_HOOKS`, last-wins
//!   per provider, insertion-order eviction) and stores only the hook `Arc` —
//!   never this session or its `PluginHost`. Dropping this service removes the
//!   registrations it still owns, and
//!   `ProviderService::unregister_auth_hooks` removes one explicitly.
//!
//! Unsupported flows and their exact reasons are documented on
//! [`ProviderAuthHooks`](crate::plugins::services::ProviderAuthHooks): custom
//! component/browser UI has no shared TUI ABI, host-owned device-code polling
//! does not exist (the hook must poll itself), and the TUI `/login` provider
//! selector enumerates the static OAuth provider list, so a hook-only provider
//! is reachable through `pir auth login <id>` but is not listed there.
//!
//! # Remaining capabilities: exact host seams
//!
//! These capabilities are either bound below or need one of these seams
//! before a native adapter can be honest.
//!
//! - `UiService::on_terminal_input` is bound: the handler joins the host's
//!   registration-order registry (`PluginHost::on_terminal_input`), which the
//!   TUI's raw-input producer consults on the same `terminal_input` dispatch
//!   as the JS face (`PluginHost::dispatch_terminal_input`).
//! - Message/entry/markdown/tool native resolution IS bound here; the TUI
//!   reads the service from the host context (`PluginHost::context()`) and
//!   invokes it at the same seam as the JS renderer bridge (see
//!   `tui::renderers` for the precedence table).
//! - Native completion providers ARE bound here; the TUI's extension
//!   dispatcher merges them with the JS chain (`tui::autocomplete`).
//! - `SessionService::reload` is bound to [`AgentSession::reload`]
//!   (fire-and-forget on the caller's runtime). `SessionService::new_session`
//!   / `fork` / `navigate_tree` / `switch_session` are bound to the SAME
//!   recording seam the JS `commandAction` host fn uses: each call queues one
//!   [`SessionCommandAction`] stamped with this session's [`SessionOrigin`],
//!   applied by the owning host after the handler settles
//!   ([`AgentSession::apply_session_command_actions`]); a storage-less session
//!   records nothing. The trait still returns `()` (no verdict) and carries
//!   no cancellation channel, so the typed native face remains
//!   [`crate::agent_session::NativeSessionHost`] (resolved from a
//!   `PluginContext` with
//!   [`native_session_host`](crate::agent_session::native_session_host)):
//!   typed [`SessionReplacement`](crate::agent_session::SessionReplacement)
//!   results, caller `AbortSignal` cancellation, and an explicit
//!   `capability()` probe that reports `Unsupported` instead of a silent
//!   success.
//! - Native floating `ctx.ui.custom` carries `overlayOptions`: a factory
//!   wrapped with
//!   [`NativeOverlayFactory`](crate::agent_session::NativeOverlayFactory)
//!   hands its typed options to this service, which emits the exact
//!   `overlay: true` + `overlayOptions` wire the TUI already parses.
//!   `NativeSessionHost::custom_overlay` is the explicit
//!   result-returning/capability-checked variant; see
//!   [`crate::extensions::overlay`].
//!
//! The [`EventService`] bus is native-only: the QuickJS `pi.events` face is
//! not bridged here (the trait contract leaves cross-face delivery to the
//! host), and plugin lifecycle events never ride it — those stay on the one
//! ordered [`AgentPlugin::on_event`](crate::plugins::AgentPlugin::on_event)
//! dispatch.
//!
//! # Zero-copy / ABI guarantees
//!
//! - `cwd` is one shared `Arc<Path>`; every read is an `Arc` clone.
//! - `scoped_models` moves the session's `Vec<ScopedModel>` into an
//!   `Arc<[ScopedModel]>` (one allocation, never JSON).
//! - `commands`, `all_tools` and `active_tools` are built from the live typed
//!   `CommandDef` / `ToolDef` / `AgentTool` values; no `JsonValue` is parsed
//!   on the read path. `commands`/`all_tools` memoize the materialized
//!   `Arc<[CommandInfo]>`/`Arc<[ToolInfo]>` per binding and invalidate it on
//!   the host's registry generation, so a repeated read is one `u64` compare
//!   plus an `Arc` clone (the schema-building `parameters()` pass runs once
//!   per generation, not once per read).
//! - `model` is the session's typed [`Model`] clone wrapped in one `Arc` (the
//!   session stores `RwLock<Model>`, not `Arc<Model>`); no serialization.
//! - `thinking_level` is the typed enum.
//! - `physical_model` returns the registry's typed [`Model`].
//! - `FlagService` returns the typed [`FlagValue`].
//! - status cells are `Arc<str>` pairs.
//! - JSON crosses only where the data is inherently JSON: the MCP server
//!   configs (`RegisteredMcpServer::config`) and the event bus payload.
//!
//! `snapshot()` / `entries()` return the `Arc`s the plugin host retains for
//! the last pushed [`SessionContextSnapshot`]: the host wraps each push in one
//! `Arc` and stores the snapshot's `entries` field as a second `Arc`, so a
//! repeated read is one weak-host upgrade plus an `Arc` clone — never a
//! re-serialization. The snapshot value is cloned exactly once per push, and
//! only when a JS runtime consumes it; a Rust-only host never clones.
//!
//! # Lifetime / cycle rules
//!
//! Adapters hold `Arc`s to the small session-owned cells (provider registry,
//! tool registry, atomic state cells, override cell) and a `Weak` reference to
//! the [`AgentSession`] only for the values that have no shareable cell
//! (`session_id`, `session_path`, `model`, `thinking`, scoped models, system
//! prompt). The plugin host is held as a `Weak` too, so the
//! `host -> context -> services -> host` chain never forms a cycle.
//!
//! The weak session slot is filled by
//! [`AgentSession::new_arc_with_plugins`](crate::agent_session::AgentSession::new_arc_with_plugins)
//! after the `Arc` exists and before [`PluginHost::bind_context`] runs, so the
//! very first `on_context` already sees a live session. Constructors returning
//! `Self` (`new`/`new_with_plugins`) still bind a context (status, events,
//! flags, providers, cwd, mode, idle/pending are live), but the
//! session-identity reads report their honest absence until the caller uses
//! the `Arc` constructor — a by-value constructor cannot hand out a `Weak` to
//! an `Arc` that does not exist yet.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;
use tokio::io::AsyncReadExt;
use tokio::sync::Notify;

use crate::agent::nested_tool_calls::{
    NestedShared, NestedSharedConfig, NestedToolExecutor, NestedToolOutcome,
};
use crate::agent::tool_execution::{ToolExposure, ToolRegistry, ToolSessionEnv};
use crate::agent_session::{
    record_session_command_action, AgentSession, NativeActionKind, SessionCommandAction,
    SessionOrigin, SESSION_COMPACTING, SESSION_IDLE, SESSION_RUNNING,
};
use crate::ai::provider::{ProviderBox, ProviderRegistry};
use crate::ai::providers::RegisterDynamicProviderShared as _;
use crate::ai::virtual_::VirtualModelRegistration;
use crate::extensions::{
    ExtensionHandle, FlagValue, NativeOverlayHandle, NativeOverlayOptions, Notification,
    RendererCallOutcome, RendererOutcome, SessionContextSnapshot,
};
use crate::plugins::host::NativeDialogCell;
use crate::plugins::plugin::services::{
    provider_auth_hook_registry, ArgumentCompletions, AutocompleteItem, AutocompleteProvider,
    BarFactory, CancellationHandle, CommandInfo, CompletionContext, CompletionService,
    CustomMessage, DialogOptions, EntryRenderer, EventCallback, EventService, ExecOptions,
    ExecResult, ExecuteToolOptions, ExtensionMode, FactoryRenderContext, FlagService, ForkOptions,
    MarkdownTransformContext, MarkdownTransformer, MessageRenderer, MessageService,
    NavigateTreeOptions, NewSessionOptions, NotifyLevel, OverlayComponent, OverlayComponentFactory,
    OverlayDone, PluginServiceError, PluginServices, ProviderAuthHooks, ProviderService,
    RegisteredMcpServer, RendererKind, RendererService, ScopedModel, SelectOption,
    SendMessageOptions, SendUserMessageOptions, ServiceFuture, ServiceResult, SessionService,
    StatusEntry, StatusService, StatusSnapshot, Subscription, SystemPromptOptions, ThemeInfo,
    ThemeSetResult, ThemeSnapshot, ToolCallRef, ToolInfo, ToolRenderRequest, ToolRendererResolver,
    ToolService, UiService, UserContent, WidgetFactory, WidgetPlacement, WorkingIndicator,
    CUSTOM_OVERLAY_EVENT_KEY, FACTORY_RENDER_REQUEST_KEY,
};
use crate::plugins::plugin::PluginContext;
use crate::plugins::PluginHost;
use pir_ai_types::{AbortSignal, Model, StreamOptions, ThinkingLevel};

/// Upper bound on subscribers per event-bus channel. `subscribe` beyond the
/// bound returns a no-op [`Subscription`] instead of growing the fan-out
/// without limit; an `emit` therefore costs at most this many callbacks.
const MAX_EVENT_SUBSCRIBERS_PER_CHANNEL: usize = 256;

/// How long the provider-auth oracle reuses one credential-environment read.
/// `has_auth` can be polled per model row; `load_pi_environment` reads settings
/// and `models.json` (and `has_configured_auth` may read `auth.json`), so a
/// short bounded-staleness cache keeps the read path cheap while still
/// observing a `/login` on the next refresh.
///
/// Refresh discipline: the first call (no cached answer yet) may block on the
/// read; every later call is served from the snapshot. Once the TTL expires,
/// the caller gets the stale snapshot immediately and at most one background
/// task performs the read. A refresh in flight suppresses further reads until
/// it completes, so N hot-path calls cost one background read per TTL window.
const AUTH_CACHE_TTL: Duration = Duration::from_secs(1);

/// Safety-net re-check for [`LiveSessionService::wait_for_idle`]. The wait is
/// event-driven (`idle_notify` fires when the run claim releases), so a waiter
/// normally costs ZERO wake-ups while the session is busy; this coarse timer
/// only keeps a session dropped without a claim release from parking the
/// waiter forever.
const IDLE_WAIT_FALLBACK: Duration = Duration::from_secs(5);

/// `commands()` memo: `(host registry generation, materialized commands)`.
/// `None` in the tuple slot means the host is gone (the typed set is empty).
type CommandsCache = Mutex<Option<(Option<u64>, Arc<[CommandInfo]>)>>;

/// `all_tools()` memo: `(host registry generation, materialized tool defs)`.
type ToolsCache = Mutex<Option<(Option<u64>, Arc<[ToolInfo]>)>>;

/// One `pi.events` subscriber: `(subscription id, callback)`.
type EventSubscriber = (u64, EventCallback);

/// The `pi.events` channel map: channel name → subscribers in subscription
/// order.
type EventChannels = Arc<Mutex<HashMap<String, Vec<EventSubscriber>>>>;

#[path = "plugin_services/binding.rs"]
mod binding;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use binding::*;
#[path = "plugin_services/session_service.rs"]
mod session_service;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use session_service::*;
#[path = "plugin_services/message_tool.rs"]
mod message_tool;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use message_tool::*;
#[path = "plugin_services/ui_service.rs"]
mod ui_service;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use ui_service::*;
#[path = "plugin_services/provider_service.rs"]
mod provider_service;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use provider_service::*;

// ---------------------------------------------------------------------------
// FlagService
// ---------------------------------------------------------------------------

struct LiveFlagService {
    state: Arc<LiveSessionState>,
}

impl FlagService for LiveFlagService {
    fn get(&self, name: &str) -> Option<FlagValue> {
        // A JS-registered flag carries the effective CLI value in the runtime
        // store (`CLI > default`); it is already typed.
        if let Some(js) = &self.state.js {
            if let Some(value) = js.get_flag(name) {
                return Some(value);
            }
        }
        // Native registrations: first flag def in plugin order, then the CLI
        // override collected by the host's argument preprocessing (the same
        // `--flag[=value]` map the JS loader applies).
        let host = self.state.host()?;
        let registry = host.registry();
        let def = registry
            .plugins()
            .iter()
            .flat_map(|plugin| plugin.registrations.flags.iter())
            .find(|flag| flag.name == name)?;
        if let Some(raw) = crate::coding_agent::cli::collected_unknown_flags().get(name) {
            if let Some(value) = parse_flag_value(&def.flag_type, raw) {
                return Some(value);
            }
        }
        def.default.clone()
    }
}

// This file is included via `#[path = "plugin_services.rs"]` from build.rs, so
// its child modules resolve relative to `agent_session/`; name the directory
// explicitly to keep the sibling `plugin_services/` layout.
#[path = "plugin_services/native.rs"]
mod native;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use native::*;
