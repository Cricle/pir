//! Interactive entry point: raw-mode terminal + event loop driving the
//! pi-compatible chat surface.
//!
//! Layout mirrors upstream `createChatViewport`: transcript (scroll view,
//! follows end) above a fixed bottom dock (pending messages → status →
//! widgets-above → editor → widgets-below → footer). Keybindings match the
//! upstream defaults: Enter submit, Shift+Enter newline (bracketed paste /
//! shift detection), Esc interrupt, Ctrl+C clear, Ctrl+D exit, Shift+Tab
//! thinking cycle, Ctrl+P/Shift+Ctrl+P model cycle, Ctrl+L model selector,
//! Ctrl+O tool expand, `!`/`!!` bash mode, `/` commands.

// Pre-existing baseline lints (tui is frozen for the parity batch).
#![allow(clippy::collapsible_if)]
#![allow(clippy::large_enum_variant)]

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::cursor::MoveTo;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;

use super::altscreen_search::{self, AltKeyRoute, AltScreenConfig, AltScreenState, ScrollbarMode};
use super::ansi;
use super::app::{
    apply_queue_snapshot, render_pending_messages, render_working_indicator_with, terminal_title,
    working_frame_text, ChatContainer, ChatEntry, Footer, FooterState, SessionTab, UsageTotals,
    WorkingIndicatorFrames,
};
use super::autocomplete::{
    autocomplete_item_from_json, autocomplete_item_from_service, autocomplete_item_to_json,
    completion_response_is_current_for, merge_suggestion_items, AutocompleteItem,
    AutocompletePopup, AutocompleteSuggestions, CombinedAutocompleteProvider, CommandProvider,
    SlashCommand,
};
use super::command_dialogs::{
    AuthKey, AuthMode, AuthOutcome, AuthProviderOption, AuthSelector, ConfirmDialog, ConfirmKey,
    ConfirmOutcome, TrustKey, TrustOutcome, TrustSelector,
};
use super::core::{Component, Container, Rows, TuiCore};
use super::dialogs::{DialogOutcome, DialogOverlay};
use super::editor::{parse_bash_submission, Editor, EditorState};
use super::keybindings::{Keybindings, TuiAction};
use super::overlay_position::{OverlayBounds, OverlayOptions};
use super::program_status::{BlockedStatus, ProgramStatusKind};
use super::renderers::{
    collect_factory_widget_render_keys, factory_bar_slots_need_render, install_factory_slot_lines,
    install_factory_widget_lines, mark_factory_slot_dirty, mark_factory_widget_dirty,
    mark_factory_widgets_dirty, native_markdown, native_tool_outcome, parse_factory_render_request,
    remove_factory_widget, renderer_registered, serve_render_jobs, set_factory_slot,
    upsert_factory_widget, CustomRenderOutcome, ExtensionRendererInvoker, FactoryRenderOutcome,
    FactorySlotKey, FactoryWidget, OwnedCustomRenderExecutor, OwnedFactoryRendererInvoker,
    RenderInputs, RenderScheduler, RendererInvoker, RendererKind, RendererOutcome, RendererRequest,
    ScheduledRender, WIDGET_RENDER_REQUEST_KEY,
};
use super::selector::{
    ForkSelector, ModelSelector, ThinkingSelector, TreeEntry, TreeEntryKind, TreeFilterMode,
    TreeLabelEditor, TreeSelector,
};
use super::settings_menu::{
    apply_settings_action, MenuKey, MenuOutcome, SettingsAction, SettingsMenu, SettingsMenuContext,
};
use super::terminal_input::{
    apply_deferred_action, gate_event_deferred, GateOutcome, TerminalInputPending,
    TerminalInputRouter,
};
use super::theme::{
    all_theme_entries, current_theme_name, load_custom_themes, set_color_mode_override, set_theme,
    set_theme_from_settings, theme_snapshot, with_theme,
};
use pir_core::agent_session::BranchSummaryAbort;
use pir_core::agent_session::ForkEntryOutcome;
use pir_core::agent_session::ForkPosition;
use pir_core::ai::providers::PiConfiguredModel;
use pir_core::config::settings::{FullscreenExitOutput, TuiMode};
use pir_core::extensions::{ExtensionHandle, NativeOverlayBounds, NativeOverlayHandle};
use pir_core::plugins::host::NativeDialogCell;
use pir_core::plugins::plugin::services::{
    CompletionContext, CompletionService, FactoryRenderContext, OverlayComponent,
    RendererKind as ServiceRendererKind, RendererService, ThemeSnapshot, ToolRenderRequest,
};

/// Pending key action resolved per frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Submit,
    FollowUp,
    Interrupt,
    Clear,
    Exit,
    ThinkingCycle,
    /// `app.model.cycleForward` / `app.model.cycleBackward` (upstream
    /// `cycleModel(direction)`): switch to the next/previous model in the
    /// session's scope (or the full registry).
    ModelCycle {
        forward: bool,
    },
    ModelSelector,
    ThinkingSelector,
    ToolExpand,
    CopyMessage,
    /// `ctrl+shift+s`: cycle the transcript area between the main agent and
    /// the known subagent runs (see [`AgentView`](super::app::AgentView)).
    AgentViewCycle,
    /// `alt+o`: open the tool-output pager over the newest finished call.
    ToolOutput,
}

/// Bound for extension dialogs waiting behind the visible modal. Each queued
/// overlay pins an `Editor` buffer and a live `ctx.ui.*` waiter, and a
/// well-behaved extension never has more than a handful outstanding; 32
/// leaves generous headroom for fan-out while keeping a runaway extension
/// from growing the queue without bound. Overflow requests are answered with
/// the cancel reply (`null`, the same shape Esc/timeout produce) instead of
/// being queued.
pub const MAX_QUEUED_DIALOGS: usize = 32;

/// Bound for INTERNAL (built-in flow) dialogs waiting behind the visible
/// modal. Internal prompts already carry their own state machine, but a
/// runaway flow must not grow the shared queue without bound either; eight
/// leaves room for the login/tree/bug nesting a normal flow can produce.
#[doc(hidden)]
pub const MAX_QUEUED_INTERNAL_DIALOGS: usize = 8;

/// Bound for distinct extension status keys (`ctx.ui.setStatus`). The status
/// line is a tiny footer widget; 64 distinct keys is far beyond any
/// well-behaved extension set. Overflow evicts the oldest inserted key
/// (FIFO), keeping one of the keys that are actually live.
#[doc(hidden)]
pub const MAX_EXTENSION_STATUSES: usize = 64;

/// `Notification::DialogRequest` kind carrying an externally supplied
/// overlay component (upstream `ctx.ui.custom`). The same kind is produced by
/// the JS face (`__pir_host.uiDialog("custom", …)`) and by the native
/// [`UiService::custom`](pir_core::plugins::plugin::services::UiService::custom)
/// seam, so both faces converge on ONE TUI mechanism.
pub const CUSTOM_OVERLAY_DIALOG_KIND: &str =
    pir_core::plugins::plugin::services::CUSTOM_OVERLAY_DIALOG_KIND;

/// Reserved `ctx.ui.setStatus` key the JS face's custom-overlay component
/// uses for host-directed events (repaint requests, visibility changes and
/// completion). The TUI drain intercepts it exactly like the factory repaint
/// key, so it never reaches the status line.
///
/// Payload: `{"component": "<key>", "op": "repaint"}`,
/// `{"component": "<key>", "op": "hidden", "hidden": <bool>}` (upstream
/// `OverlayHandle.setHidden`/`focus`/`unfocus`/`hide`), or
/// `{"component": "<key>", "op": "done", "result": <json>}`.
pub const CUSTOM_OVERLAY_EVENT_KEY: &str =
    pir_core::plugins::plugin::services::CUSTOM_OVERLAY_EVENT_KEY;

/// Deadline applied to a component render / input round trip. The round trip
/// is a QuickJS callback invoked from the TUI loop (interactive: a hung
/// component must not stall typing for the full renderer budget), so it gets
/// a tighter bound than [`RENDERER_CALL_TIMEOUT`]. The bridge adds its own
/// one second of reply slack; a miss degrades to the failure path (dismiss +
/// notice), never a retry loop.
pub const CUSTOM_OVERLAY_CALL_TIMEOUT: Duration = Duration::from_millis(250);

/// One plugin/extension shortcut after keymap resolution, as the key router
/// sees it: the stable keybinding id and which backend owns the handler.
///
/// The id is `plugin:<owner>:<canonical-key>` (see
/// [`pir_core::plugins::host::ShortcutSnapshot`]); dispatch goes through
/// [`WorkerHandle::invoke_plugin_shortcut`] with THIS id, so no chord-string
/// comparison happens on the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginShortcutBinding {
    pub(crate) id: String,
    /// The plugin path, or the extension's own path for a JS registration
    /// (`/keys` / `/hotkeys` provenance).
    pub(crate) owner: String,
    pub(crate) description: Option<String>,
    pub(crate) backend: pir_core::plugins::host::ShortcutBackendKind,
}

/// One `/keys` / `/hotkeys` row for a plugin binding: everything a display
/// surface needs, already resolved against the live keymap.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginShortcutRow {
    pub id: String,
    pub owner: String,
    pub description: Option<String>,
    /// The resolved chord text (`ctrl+shift+k`, `ctrl+k/alt+k`); EMPTY when
    /// the user disabled the id with `[]`.
    pub chords: String,
    /// Whether the id is currently unbound (an explicit `[]` disable).
    pub disabled: bool,
    pub backend: pir_core::plugins::host::ShortcutBackendKind,
}

/// The applied plugin/extension shortcut set.
///
/// `contributions` are the host-normalized keymap contributions (native AND
/// JS); `bindings` is the id → backend side map the key router dispatches
/// with. Both are re-layered over the live user bindings on every change, so
/// a `/reload` that rewrites `app.keybindings` keeps the plugin bindings.
#[derive(Debug, Clone, Default)]
pub(crate) struct PluginShortcuts {
    /// Host registry generation that produced `contributions`; a snapshot is
    /// dropped unless it is NEWER than this.
    pub(crate) generation: u64,
    /// Whether a snapshot was applied at all (generation 0 is a valid first
    /// snapshot, so `generation` alone cannot answer this).
    pub(crate) applied: bool,
    /// The accepted contributions, before the TUI's user layer is applied.
    pub(crate) contributions: Vec<pir_keymap::Contribution>,
    /// id → backend (+ description), in host registration order.
    pub(crate) bindings: Vec<PluginShortcutBinding>,
    /// Parse / reserved-collision / duplicate diagnostics from the host.
    pub(crate) diagnostics: Vec<pir_core::plugins::registry::PluginDiagnostic>,
    /// `keybindings` settings entries naming a plugin id (user rebind or
    /// disable of a plugin default), kept so the plugin layer can apply them
    /// even to contributions the host publishes later.
    pub(crate) user_layer: pir_keymap::UserLayer,
}

/// The chat application state. `pub(crate)` so the display-layer seam
/// [`apply_fork_selected_text`] can take it without a `private_interfaces`
/// lint (the crate-private type is the honest visibility for a struct the
/// whole terminal module owns).
pub(crate) struct App {
    core: TuiCore,
    chat: Arc<Mutex<ChatContainer>>,
    /// Per-entry block cache behind `SharedChat` (see [`ChatBlockCache`]):
    /// updated on slice installs and live-stream patches, so a content frame
    /// re-renders only the changed entry blocks.
    chat_blocks: Arc<Mutex<ChatBlockCache>>,
    /// Monotone content revision of the `ChatContainer` behind `chat`.
    /// Bumped by every path that changes what the transcript renders —
    /// `set_entries` installs, in-place streaming patches, hide-thinking /
    /// hidden-label toggles, tool-expansion state moves. `SharedChat` exposes
    /// it as [`super::core::Component::content_revision`], so the frame
    /// renderer re-renders the transcript only when this moved (a spinner
    /// tick leaves it untouched and reuses the cached band rows).
    chat_revision: Arc<AtomicU64>,
    /// Monotone revision of the ENTRY LIST (not of frame-time rendering).
    /// Bumped whenever a drained worker event may have appended, replaced or
    /// mutated an entry (and by the in-place streaming patch / reset paths).
    /// `TranscriptWindow` keys its payload-byte and render-identity memos on
    /// this, so a settled transcript answers `tail_start` / `window_bytes` /
    /// `install_key` without scanning entries, while a cursor tick does not
    /// invalidate them.
    transcript_epoch: Arc<AtomicU64>,
    /// Per-entry mutations since the last transcript sync (see
    /// [`EntryDelta`]): the cache re-reads only these entries plus appended
    /// ones instead of revalidating the whole band on every epoch move.
    entry_delta: EntryDelta,
    /// Last quantized live-tool timer tick published into `chat_revision`
    /// (pending tool blocks render an `Elapsed` tail from `Instant::now`; a
    /// content-revision cache must still refresh them ~10x/s).
    live_timer_tick: u64,
    editor: Arc<Editor>,
    /// Monotone revision of the editor text, bumped by every edit path
    /// (keys, paste, programmatic `set_text`). The notification drain pushes
    /// the `ctx.ui.getEditorText()` snapshot only when it moved, so idle
    /// ticks no longer rebuild `lines.join("\n")`.
    editor_rev: AtomicU64,
    /// Clipboard reads in flight on their side threads. While non-zero the
    /// loop polls at the active cadence so a fast reply is applied on the
    /// next frame instead of waiting out the idle tick. `Arc`-shared with the
    /// reader threads: each one retires its own slot from its exit hook
    /// ([`super::clipboard::spawn_read_text_with_exit`]), so a reader that
    /// panics or whose event send fails cannot leave the flag stuck high.
    clipboard_pending: Arc<AtomicUsize>,
    /// The (width, palette generation, Ctrl+O expansion) triple the cached
    /// renderer output was last validated against. The event loop re-renders
    /// stale [`ChatEntry::Raw`] tool blocks only when this moves, so a steady
    /// frame pays one compare instead of a transcript scan.
    raw_render_epoch: std::sync::Mutex<Option<(usize, u64, bool)>>,
    /// The [`Self::editor_rev`] value last pushed to the extension runtime.
    editor_snapshot_rev: u64,
    autocomplete_provider: Arc<CombinedAutocompleteProvider>,
    autocomplete: Arc<Mutex<Option<AutocompletePopup>>>,
    /// `autocompleteMaxVisible` (upstream `editor.ts:380-381`): the visible
    /// item window for every autocomplete popup, injected at construction and
    /// refreshed live by the `/settings` row. `None` = unset → upstream
    /// default 5 through [`super::autocomplete::clamp_max_visible`].
    autocomplete_max_visible: Option<u32>,
    keybindings: Keybindings,
    /// Shared header view of the live keymap: `(revision, bindings)`. The
    /// header is a child component with no handle from `App`, so reload writes
    /// through this cell; the revision is part of the header cache key.
    header_keybindings: Arc<std::sync::RwLock<(u64, Keybindings)>>,
    extension_widgets_above: Arc<Mutex<Vec<(String, String)>>>,
    extension_widgets_below: Arc<Mutex<Vec<(String, String)>>>,
    /// Factory-backed extension widgets (`ctx.ui.setWidget(key, factory)`,
    /// prelude `widgetRenderers`): one shared registry read by the dock's
    /// render and refreshed through the renderer callback (see
    /// `renderers::refresh_factory_widgets`).
    factory_widgets: Arc<Mutex<Vec<FactoryWidget>>>,
    /// Factory-backed extension footer (`ctx.ui.setFooter(factory)`, prelude
    /// `footerFactory`): when registered, the component's cached lines
    /// REPLACE the built-in footer (upstream clears the footer container and
    /// adds the custom child). Refreshed through the `footerRenderers`
    /// round-trip with the live footerData snapshot.
    factory_footer: Arc<Mutex<Option<FactoryWidget>>>,
    /// Factory-backed extension header (`ctx.ui.setHeader(factory)`), rendered
    /// at the top of the content in place of the built-in startup header.
    factory_header: Arc<Mutex<Option<FactoryWidget>>>,
    /// Latest-wins scheduler for factory widget/footer/header renders. The
    /// loop only snapshots dirty slots into it; a dedicated worker thread
    /// invokes the renderer and posts [`WorkerEvent::FactoryRenderReady`].
    factory_renders: RenderScheduler<FactorySlotKey>,
    /// Latest-wins scheduler for custom message/entry renders, keyed by the
    /// payload allocation identity ([`std::sync::Arc::as_ptr`]).
    custom_renders: RenderScheduler<u64>,
    /// Job queue into the factory render worker (`None` until
    /// [`start_render_workers`] runs, or on a host with no renderers).
    factory_jobs: Mutex<Option<std::sync::mpsc::SyncSender<ScheduledRender<FactorySlotKey>>>>,
    /// Job queue into the custom-entry render worker.
    custom_jobs: Mutex<Option<std::sync::mpsc::SyncSender<ScheduledRender<u64>>>>,
    /// `ctx.ui.setWorkingIndicator(options?)` (upstream types.ts:176-184):
    /// custom frames + interval for the streaming indicator; `None` = the
    /// built-in spinner. `frames: []` hides the indicator entirely.
    working_indicator: Arc<Mutex<Option<WorkingIndicatorFrames>>>,
    extension_statuses: Arc<Mutex<Vec<(String, String)>>>,
    /// Native plugin statuses (`AgentPlugin::statuses` → `PluginHost::statuses`)
    /// published by the worker's plugin host, as `(key, text)` pairs. Merged
    /// with `extension_statuses` at footer assembly (see
    /// [`App::merged_extension_statuses`]); native wins on a same-key
    /// collision. Empty until the worker's first status snapshot lands.
    native_statuses: Arc<Mutex<Vec<(String, String)>>>,
    /// The last `native_statuses` snapshot the UI merged. Change detection
    /// for the per-tick drain (a new snapshot repaints the footer; an
    /// unchanged one is a single comparison).
    native_statuses_seen: Mutex<Vec<(String, String)>>,
    working_message: Arc<Mutex<Option<String>>>,
    /// `ctx.ui.setWorkingVisible` (upstream types.ts:171-172): whether the
    /// built-in working loader row is painted while streaming. The RUN state
    /// stays derived from `working_message` — hiding the row must not stop
    /// Esc from aborting or the turn from settling.
    working_visible: Arc<Mutex<bool>>,
    /// Queued steering / follow-up display lines (upstream
    /// `updatePendingMessagesDisplay`); shared with the dock.
    pending_steering: Arc<Mutex<Vec<String>>>,
    pending_follow_up: Arc<Mutex<Vec<String>>>,
    /// Display spellings of prompts submitted in this run that the optimistic
    /// `submit_prompt` bubble already painted, consumed one-for-one by the
    /// matching `WorkerEvent::EntryAppended` echo.
    ///
    /// Text-only dedupe (`user_message_already_rendered`) scans the trailing
    /// RUN of `ChatEntry::User` rows, so any row appended between the
    /// optimistic bubble and the echo — a `Status`/`Warning` notice from a
    /// `session_start` handler, a retry line, a compaction notice — makes it
    /// answer `false` and the input renders a SECOND time. Identity survives
    /// interleaving: the entry is registered here at submit and spent by the
    /// echo, so no inserted row can defeat it. Insertion order is the run's
    /// prompt order, which is the order the echoes arrive in.
    pending_echoes: Arc<Mutex<std::collections::VecDeque<String>>>,
    /// The live `app.message.dequeue` chord text shown by the pending list
    /// (upstream `getAppKeyDisplay`): `alt+q` on Windows, `alt+up` elsewhere.
    /// Shared with the dock so `/reload`'s keybinding swap repaints the hint.
    dequeue_hint: Arc<Mutex<String>>,
    /// The footer component (shared with the dock; refreshed via
    /// [`App::refresh_footer`]).
    footer: Arc<Footer>,
    /// The process cwd shown in the footer, captured once at startup (the
    /// process never chdirs: `set_current_dir` appears nowhere in `src/`).
    /// Avoids a `current_dir()` syscall on every footer refresh.
    footer_cwd: String,
    /// Cached subscription-billing flag for the footer's current provider,
    /// keyed by the auth file's (mtime, len).
    footer_subscription: Mutex<FooterSubscriptionCache>,
    /// Git branch of the cwd, probed once at startup (upstream footer).
    git_branch: Option<String>,
    /// Pauses the git-branch watcher while the built-in footer is not
    /// displayed (an extension `ctx.ui.setFooter` component replaced it), so
    /// an idle session does not read `HEAD` for a value nothing renders.
    git_branch_watcher_paused: Arc<AtomicBool>,
    /// Current context usage percent (worker-reported after each turn).
    context_percent: Option<f64>,
    /// Session token/cost totals (feeds the footer stats line).
    usage_totals: UsageTotals,
    /// Session display name (worker-reported on `/name`).
    session_name: Option<String>,
    /// Open session tabs (in-memory only). Only the tab whose path equals
    /// `active_path` is live in the worker; switching reuses the attach path.
    tabs: Vec<SessionTab>,
    /// The session file of the active tab (`None` before the first attach or
    /// for an in-memory session such as `--no-session`).
    active_path: Option<String>,
    /// Which agent's conversation the transcript shows (main vs subagent).
    agent_view: super::app::AgentView,
    /// Session plugin host, handed over once by
    /// [`WorkerEvent::PluginServicesReady`]. The agent-view cycle reads the
    /// subagent run board through it (`subagent_run_rows`); `None` before the
    /// handoff or on a host without plugins.
    plugin_host: Option<Arc<pir_core::plugins::PluginHost>>,
    /// Which arm the transcript component renders (`None` = no switchable
    /// transcript installed yet). The component reads it every frame, so a
    /// switch needs no component-tree rebuild.
    agent_view_cell: Arc<std::sync::RwLock<Option<super::app::AgentView>>>,
    /// The subagent view's rendered state, rebuilt by the app when the focused
    /// run or its transcript changes.
    agent_view_subagent: Arc<Mutex<SubagentChatView>>,
    /// Running background tool calls, reported by the worker as the session
    /// registry's snapshot (`bg: N` status marker; shared with the dock).
    background_running: Arc<AtomicUsize>,
    /// A `!` bash command is in flight (Esc aborts it, upstream `abortBash`).
    bash_running: Arc<AtomicBool>,
    /// Monotone id assigned to each UI `!`/`!!` submission; the completion
    /// echoes it back so a stale one cannot clear the Esc state or overwrite a
    /// newer command's block.
    bash_request_seq: u64,
    /// The request id of the `!` bash command currently on screen (`None`
    /// after a session switch reset, which invalidates every in-flight one).
    active_bash_request: Option<u64>,
    /// In-flight session switches: events belonging to the outgoing run are
    /// dropped until the worker acknowledges the switch (see
    /// [`SessionSwitchGate`]).
    session_switch: SessionSwitchGate,
    /// A `/reload` is in flight (see [`ReloadGuard`]): the source of truth
    /// for every reload guard, independent of the display label.
    reload: ReloadGuard,
    /// The provider catalog + active model the RUNNING session was built
    /// with. Deliberately NOT re-resolved at a session switch or `/reload`
    /// (D8): the worker's `AgentSession` owns the registry/model snapshot it
    /// streams with (`AgentSessionConfig.provider_registry`), so moving only
    /// this UI copy would make the footer and model selector advertise models
    /// the live session cannot run (the split-brain D1 describes). The
    /// root-sensitive views that CAN follow do so per call already: auth
    /// (`default_auth_path`), the model catalog store
    /// (`update_model_catalogs`) and settings.
    configured: Option<PiConfiguredModel>,
    /// The shared `ctx.ui.getToolsExpanded` / `setToolsExpanded` cell
    /// (the extension runtime's `RuntimeState::tools_expanded` when a handle
    /// exists). Ctrl+O writes it, tool blocks read it, extensions read/write
    /// it through their host fns.
    tools_expanded: Arc<AtomicBool>,
    /// Last value observed by the drain; a difference (an extension
    /// `setToolsExpanded` between frames) marks the frame dirty so the live
    /// transcript restyles without waiting for another input event.
    tools_expanded_seen: bool,
    /// `ctx.shutdown()` asked the host to exit (upstream `shutdownRequested`,
    /// interactive-mode.ts:550/2030-2035): the loop leaves through the
    /// normal teardown once no prompt run is in flight, so a run raised
    /// mid-stream settles normally instead of being cancelled.
    shutdown_requested: bool,
    thinking_level: Arc<Mutex<String>>,
    overlay: Arc<Mutex<Overlay>>,
    selector_query: Arc<Mutex<String>>,
    spinner_frame: Arc<Mutex<usize>>,
    /// Open extension dialog (key-seizing modal overlay; shared with the
    /// dock, which renders it while present).
    dialog: Arc<Mutex<Option<DialogOverlay>>>,
    /// Dialog requests that arrived while another dialog was open (burst of
    /// `ctx.ui.select` calls); promoted in arrival order and bounded by
    /// [`MAX_QUEUED_DIALOGS`] (overflow is answered with a cancel reply).
    dialog_queue: Arc<Mutex<VecDeque<DialogOverlay>>>,
    /// Argument prefix of the in-flight async extension completion request
    /// (debounce: one request per distinct prefix).
    pending_completions: Arc<Mutex<Option<String>>>,
    /// Renderer consumption bridge (extension JS renderers to transcript
    /// lines); `None` without extensions.
    renderer: Option<Arc<dyn RendererInvoker>>,
    /// Cached exported renderer registry (refreshed by the per-tick drain
    /// only when [`Self::renderer_defs_generation`] moves).
    renderer_defs: Arc<Mutex<serde_json::Value>>,
    /// The `ExtensionHandle::defs_gen()` that produced the cached
    /// [`Self::renderer_defs`] snapshot: `renderer_defs()` deep-clones the
    /// whole JSON tree, so an unchanged generation must not re-export it.
    renderer_defs_generation: u64,
    /// Native renderer service bound by the worker's session
    /// (`PluginHost::context().renderers_arc()`), published as
    /// [`WorkerEvent::PluginRenderers`]. `None` until the worker reports it
    /// (and on sessions without a plugin host), preserving the JS-only path.
    native_renderers: Arc<Mutex<Option<Arc<dyn RendererService>>>>,
    /// Native completion service bound by the worker, shared with the
    /// extension dispatcher thread. `None` keeps the JS-only completion path.
    native_completions: Arc<Mutex<Option<Arc<dyn CompletionService>>>>,
    /// Native `UiService` dialog reply cell (`PluginHost::native_dialogs`),
    /// delivered with the other native services. [`App::settle_dialog`]
    /// routes the ids in the reserved native range through it; JS dialog ids
    /// keep the runtime's `respond_dialog` channel.
    native_dialogs: Arc<Mutex<Option<Arc<NativeDialogCell>>>>,
    /// Shared extension runtime front (loaded once in `run`, owned by the
    /// actor thread; this handle is the Send+Sync command mailbox). The
    /// worker's `AgentSession` is built around the same handle, so the UI and
    /// the agent share ONE extension runtime.
    ext: Option<Arc<ExtensionHandle>>,
    /// Non-blocking dispatcher for async extension calls (slash commands,
    /// completions); shortcut dispatch goes through the worker
    /// ([`WorkerCommand::InvokePluginShortcut`]) so native and JS handlers
    /// share one timeout/error/session-action path.
    ext_dispatcher: Option<ExtDispatcher>,
    /// Native (Rust backend) plugin command names reported by the worker once
    /// the session's `PluginHost` exists ([`WorkerEvent::NativeCommands`]).
    /// The slash router consults this so `/todos`, `/phone-start`, ... reach
    /// their native handler through [`WorkerCommand::DispatchPluginCommand`]
    /// instead of being submitted to the model as a prompt.
    native_commands: Arc<Mutex<Vec<String>>>,
    /// The host-normalized plugin/extension shortcut set ([`PluginShortcuts`],
    /// delivered as [`WorkerEvent::ShortcutSnapshot`] and re-derived from the
    /// live `PluginHost` when its registry generation moves). The key router
    /// resolves a keypress to a binding id through the live keymap and
    /// dispatches the id through the worker's
    /// [`WorkerCommand::InvokePluginShortcut`].
    plugin_shortcuts: Arc<Mutex<PluginShortcuts>>,
    /// The worker's one live `AgentSession`, published once after construction
    /// ([`WorkerEvent::AgentSessionReady`]). Session-scoped `/login`, provider
    /// model refresh and Radius token auth resolve through this session's
    /// provider overlay, so a live subagent child sharing the registry cannot
    /// redirect the parent's OAuth flow. `None` before the session exists;
    /// those callers keep the static/native path.
    session: Option<std::sync::Weak<pir_core::agent_session::AgentSession>>,
    /// Where the session storage root comes from (`/resume` and `/sessions`
    /// list under it). Kept as the SOURCE, not as a resolved string, so a
    /// runtime agent-dir change cannot leave the pickers on the old root
    /// (D8; see [`SessionDirSource`]).
    session_dir: SessionDirSource,
    /// The session's model scope as `provider/id` refs (upstream
    /// `session.scopedModels`, the `/scoped-models` toggles + `--models`).
    /// Empty = no scope. Drives the model-selector scope view and
    /// `/scoped-models`.
    scoped_refs: Arc<Mutex<Vec<String>>>,
    /// The `/tree` branch-summarization cancellation latch, handed over by
    /// the worker once the session exists (`WorkerEvent::BranchSummaryAbortHandle`);
    /// Esc fires it directly while the worker command loop is blocked inside
    /// `navigate_tree` (upstream `defaultEditor.onEscape = () =>
    /// session.abortBranchSummary()`, interactive-mode.ts:5653-5655).
    branch_summary_abort: Arc<Mutex<Option<BranchSummaryAbort>>>,
    /// Whether a `/tree` branch summarization is in flight (set/cleared by
    /// the worker's `BranchSummaryRunning` events): routes Esc to the
    /// summarization cancel instead of the run interrupt.
    branch_summary_running: Arc<AtomicBool>,
    /// The selection to restore when the next `/tree` listing opens
    /// (upstream `showTreeSelector(initialSelectedId)`, used by the aborted
    /// summarization's re-open).
    tree_initial_selection: Arc<Mutex<Option<String>>>,
    /// The active transport-retry countdown (upstream
    /// `RetryStatusIndicator`): while set, the editor border shows the
    /// countdown text and Esc cancels the retry wait instead of interrupting
    /// the run.
    retry_countdown: Arc<Mutex<Option<RetryCountdown>>>,
    /// Upstream `tuiMode`: fullscreen (default) enters the alternate screen
    /// and owns the viewport; regular stays on the main screen (native
    /// terminal scrollback) and disables the alt-screen interaction family.
    /// Mutable at runtime through the `/settings` `tui-mode` row (upstream
    /// `switchTuiMode`, interactive-mode.ts:892-928).
    fullscreen: bool,
    /// The decorator's live mode flag; `switch_tui_mode` keeps it in step
    /// with [`App::fullscreen`].
    fullscreen_flag: Arc<AtomicBool>,
    /// The transcript scrollbar column's live reserve flag
    /// (`fullscreen && fullscreenScrollbar == "always"`).
    transcript_reserves_scrollbar: Arc<AtomicBool>,
    /// Shared alt-screen interaction state (search/selection/flash), read by
    /// the frame decorator installed on [`TuiCore`].
    alt: Arc<Mutex<AltScreenState>>,
    /// Resolved `fullscreen*` settings (upstream `TuiAltScreenOptions`),
    /// shared and read live: a `/settings` change after a runtime mode switch
    /// must apply on the next frame instead of staying on the startup
    /// snapshot.
    alt_config: Arc<altscreen_search::LiveAltScreenConfig>,
    /// Wheel-event → line-count accelerator (upstream
    /// `WheelScrollAccelerator`, `fullscreenWheelScrollLines`).
    wheel: super::wheel_scroll::WheelScrollAccelerator,
    /// Bottom dock height in rows, updated by the dock component each render
    /// (the windowed scroll path keeps the dock visible).
    dock_height: Arc<std::sync::atomic::AtomicUsize>,
    /// Live terminal height in rows (startup + `Event::Resize`). Shared with
    /// the dock so the editor's visible-line budget can grow on a tall
    /// terminal instead of the old fixed three content rows.
    terminal_rows: Arc<std::sync::atomic::AtomicUsize>,
    /// Runtime thinking-block visibility (`app.thinking.toggle`).
    hide_thinking: bool,
    /// `outputPad` (upstream `this.outputPad`, `SETTINGS_DEFAULTS` 1): the
    /// transcript's horizontal inset. Startup reads it once; the `/settings`
    /// row updates it live through [`App::set_output_pad`].
    output_pad: usize,
    /// `terminal.showTerminalProgress` (upstream reads
    /// `getShowTerminalProgress()` per event): gates the OSC 9;4 progress
    /// bar. The `/settings` row updates it live.
    osc_progress: bool,
    /// `fullscreenExitOutput`: what the primary screen shows on exit
    /// (transcript dump vs the shell's own content).
    exit_output: FullscreenExitOutput,
    /// CLI resource path inputs (`--skill`/`--prompt-template` + the disable
    /// flags), kept for the `/reload` re-discovery.
    resource_paths: pir_core::coding_agent::resources::ResourcePathOptions,
    /// One-shot: a session switch (`/new`, `/clone`, `/resume`, `/import`,
    /// fork, `/tree` navigation, `/clear`) wiped the transcript; the event
    /// loop drops its loop-local live-streaming slots (in-progress assistant
    /// entry, streamed text, pending tool blocks) on the next tick.
    transcript_reset: bool,
    /// The `/tree` listing rows of the open selector (the ctrl+x copy source;
    /// upstream `app.message.copy` copies the selected `/tree` message).
    tree_entries: Vec<TreeEntry>,
    /// Latest assistant turn's cache-hit rate (upstream `latestCacheHitRate`,
    /// footer.ts:130-133), fed to [`FooterState::cache_hit_rate`].
    cache_hit_rate: Option<f64>,
    /// The physical model the latest assistant response routed to (upstream
    /// `session.routedModel`, footer.ts:240-245) — set only when the assistant
    /// message's model differs from the selected (virtual) model.
    last_routed: Option<(String, Option<String>)>,
    /// Dirty flag background threads (the login flow's internal dialogs)
    /// raise so the render loop repaints.
    ui_dirty: Arc<AtomicBool>,
    /// Pending INTERNAL dialogs ([`DialogOverlay::internal`]): the built-in
    /// flows (`/login` API-key paste, the interactive code-paste prompt, the
    /// `/tree` summarize prompt) resolve through these instead of the
    /// extension reply channel.
    internal_replies: Arc<Mutex<std::collections::HashMap<u64, InternalReply>>>,
    /// Settled internal-dialog replies awaiting the loop's dispatch (the
    /// reply text pairs with the flow kind).
    internal_settled: Arc<Mutex<Vec<(InternalKind, String)>>>,
    /// Id counter for internal dialogs (offset far past the extension ids).
    internal_next_id: std::sync::atomic::AtomicU64,
    /// The loop's worker-event sender (background threads + slash handlers
    /// reply through it).
    event_tx: std::sync::Mutex<Option<WorkerEventSender>>,
    /// W11-C main-screen mouse: where the last frame painted the editor block
    /// and any overlay in its slot (absolute screen rows). The dock republishes
    /// it on every render; a plain-screen click resolves against it.
    mouse_layout: Arc<Mutex<super::core::DockMouseLayout>>,
}

/// Crossterm events parsed before the Windows VT input switch.
///
/// `App::new` drains crossterm's queue immediately before installing
/// `ENABLE_VIRTUAL_TERMINAL_INPUT`: after the switch crossterm's record parser
/// can no longer round-trip console input, but whatever it already parsed
/// (trust-prompt type-ahead) is valid and must not be dropped. [`run`]'s
/// input-loop setup replays these through the gate once.
#[cfg(windows)]
static EARLY_CROSSTERM_EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

/// Timing state for the double-press key semantics (Ctrl+C exit, double-Esc
/// resume picker; both use upstream's 500ms window).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct KeyTimingState {
    last_ctrl_c: Option<Instant>,
    last_escape: Option<Instant>,
}

/// Idle poll interval of the git-branch watcher. HEAD changes are user
/// actions (a checkout) or a `git status`-driven ref update, so a few seconds
/// of latency is invisible; the upstream 1 s `watchFile` tick is 5x the wakeup
/// budget this device class allows.
#[doc(hidden)]
pub const GIT_BRANCH_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The active transport-retry countdown (upstream `RetryStatusIndicator` +
/// `CountdownTimer`, status-indicator.ts:51-69 / countdown-timer.ts:16-25):
/// the retry ordinal and budget plus the deadline the wait ends at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryCountdown {
    /// 1-based retry ordinal (upstream `auto_retry_start.attempt`).
    pub attempt: u32,
    /// The configured retry budget (upstream `maxAttempts`).
    pub max_attempts: u32,
    /// When the wait started (`CountdownTimer` construction).
    pub started: Instant,
    /// The wait's total delay (`CountdownTimer` `timeoutMs`).
    pub delay: Duration,
    /// The resolved `app.interrupt` key text (upstream
    /// `keyText("app.interrupt")`), captured when the countdown started.
    pub cancel_key: String,
}

/// A static header line component. Holds the UNSTYLED header kind; the
/// theme styling is applied inside `render`, so a live theme swap
/// (`ctx.ui.setTheme`) restyles the startup header on the next frame
/// (P2-12).
pub struct HeaderLine(pub super::app::HeaderLineKind);

/// The content-top header slot: the built-in startup header lines, replaced
/// by the `ctx.ui.setHeader` factory's cached lines once registered (upstream
/// swaps the header container's child, interactive-mode.ts:2554-2580).
/// `setHeader(undefined)` restores the built-in header.
struct ExtensionHeaderSlot {
    /// The built-in startup header's rows (`quietStartup` may leave this
    /// empty). Rebuilt when [`Self::expanded`] moves or the frame width /
    /// palette changes (PIR-TUI-030): the startup line advertises `ctrl+o
    /// more`, and upstream's ctrl+o expands the key list — before this the
    /// header was frozen collapsed at construction, so the advertised key
    /// repainted a byte-identical screen.
    builtin: Mutex<Vec<String>>,
    /// `quietStartup`: when false the slot paints no built-in header at all.
    show_builtin: bool,
    /// The live `App::tools_expanded` cell (ctrl+o writes it, extensions write
    /// `ctx.ui.setToolsExpanded`).
    expanded: Arc<AtomicBool>,
    /// `(expanded, width, theme generation)` the cached rows were built for;
    /// `None` before the first build. The three inputs fully determine the
    /// rows — `builtin_header_rows` is a pure function of the first input
    /// plus the construction-fixed registry and `pad_to_width` pads by width.
    built_for: Mutex<Option<(bool, usize, u64, u64)>>,
    /// The keybinding registry the built-in hints resolve through.
    keybindings: Arc<std::sync::RwLock<(u64, Keybindings)>>,
    /// The custom factory slot (cached lines refreshed by the tick loop).
    custom: Arc<Mutex<Option<FactoryWidget>>>,
}

/// The fixed bottom dock: extension dialog overlay (while open) → pending →
/// status → widgets-above → editor → autocomplete popup → widgets-below →
/// footer (upstream VStack dock order; the popup renders below the editor
/// like upstream's editor component). The dialog renders on top of the dock
/// so the transcript keeps rendering behind it. An open selector overlay
/// (model/thinking/tree) renders in the editor slot — upstream
/// `showSelector` swaps it into `editorContainer` while open
/// (interactive-mode.ts:4903-4905, restored at :4894-4896) — and the active
/// working status is spliced into the editor top border (upstream
/// `CustomEditor.renderTopBorder`, custom-editor.ts:36-79).
struct DockComponent {
    editor: Arc<Editor>,
    footer: Arc<Footer>,
    autocomplete: Arc<Mutex<Option<AutocompletePopup>>>,
    widgets_above: Arc<Mutex<Vec<(String, String)>>>,
    widgets_below: Arc<Mutex<Vec<(String, String)>>>,
    /// Factory-backed extension widget registry (cached lines per key; the
    /// tick loop refreshes dirty entries through the renderer callback).
    factory_widgets: Arc<Mutex<Vec<FactoryWidget>>>,
    /// Factory-backed extension footer (`ctx.ui.setFooter`): its cached lines
    /// replace the built-in footer while registered.
    factory_footer: Arc<Mutex<Option<FactoryWidget>>>,
    /// `ctx.ui.setWorkingIndicator` frames (None = built-in spinner).
    working_indicator: Arc<Mutex<Option<WorkingIndicatorFrames>>>,
    pending_steering: Arc<Mutex<Vec<String>>>,
    pending_follow_up: Arc<Mutex<Vec<String>>>,
    /// The live `app.message.dequeue` chord the pending list advertises
    /// (shared with the App, so `/reload` swaps it in place).
    dequeue_hint: Arc<Mutex<String>>,
    working: Arc<Mutex<Option<String>>>,
    /// The active transport-retry countdown (shared with the App): its text
    /// REPLACES the working indicator's while the retry wait runs (upstream
    /// swaps the `RetryStatusIndicator` into the status slot).
    retry_countdown: Arc<Mutex<Option<RetryCountdown>>>,
    /// Whether the working indicator is painted (shared with the App;
    /// `ctx.ui.setWorkingVisible` flips it at runtime).
    working_visible: Arc<Mutex<bool>>,
    spinner: Arc<Mutex<usize>>,
    /// Running background tool calls (shared with the App): rendered as the
    /// compact `bg: N` status marker.
    background_running: Arc<AtomicUsize>,
    dialog: Arc<Mutex<Option<DialogOverlay>>>,
    /// The model/thinking/tree selector state (key/paste routing stays in
    /// the run loop); the ACTIVE selector renders in the editor slot.
    overlay: Arc<Mutex<Overlay>>,
    /// Reported row count (the windowed scroll path keeps the dock visible).
    dock_height: Arc<AtomicUsize>,
    /// Live terminal height in rows: the editor's visible content-row budget
    /// scales with it (see [`editor_rows_for`]).
    terminal_rows: Arc<AtomicUsize>,
    /// Editor cursor cell (dock-relative row, column) recorded on every
    /// render; `None` while a selector overlay replaces the editor. The
    /// renderer positions (or hides) the hardware cursor from it — upstream
    /// `extractCursorPosition` + `positionHardwareCursor` on the editor's
    /// CURSOR_MARKER.
    cursor_cell: Arc<Mutex<Option<(usize, usize)>>>,
    /// W11-C main-screen mouse geometry, republished on every render: the
    /// editor block's rows and whether an overlay replaced it. `None` on a
    /// host without the main-screen mouse path.
    mouse_layout: Option<Arc<Mutex<super::core::DockMouseLayout>>>,
    /// Live thinking level: the editor border returns to its thinking color
    /// when bash mode exits.
    thinking_level: Arc<Mutex<String>>,
}

/// Where the interactive session root came from.
///
/// The TUI receives ONE resolved root from the CLI
/// (`main_cli::cli_preprocess::resolve_session_dir`: `--session-dir`, then
/// `PI_CODING_AGENT_SESSION_DIR` / `PIR_SESSION_DIR`, then settings
/// `sessionDir`, then the `<agent-dir>/sessions/<encoded-cwd>` default). The
/// D8 defect was keeping that resolved STRING for the whole process: the
/// default layout embeds the agent dir, yet `/new`, `/fork` and the session
/// pickers kept using the startup one after a runtime agent-dir change. The
/// source is kept instead of the value, and every session-facing command
/// resolves it again — at that command seam only, never on a timer and never
/// per frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionDirSource {
    /// An explicit startup choice: `--session-dir`, the session-dir env
    /// override, or settings `sessionDir`. These NAME a directory instead of
    /// deriving one from the agent dir, so they stay fixed for the process
    /// (env-audit W14 §5: "an explicit session-dir override is
    /// deliberately startup configuration").
    Pinned(String),
    /// The default layout `<agent-dir>/sessions/<encoded-cwd>`: it follows
    /// the resolved agent dir, so it is re-resolved at every session-facing
    /// command (`/new`, `/fork`, `/resume`, `/sessions`).
    AgentDirDefault,
}

/// Maximum resource diagnostics rendered as individual warning notices; a
/// large tree otherwise floods the transcript at startup (and on `/reload`).
/// The remainder is summarized in one trailing notice.
const MAX_RESOURCE_DIAGNOSTIC_NOTICES: usize = 20;

/// UI-thread liveness probe (diagnostics only).
///
/// The event loop bumps `tick` at every phase boundary. A parked watchdog
/// thread notices a stale tick and writes the last phase to `pir.log`, so a
/// live freeze on a user's machine leaves a precise location instead of a
/// blank screen with no evidence. Zero-cost when the loop is healthy: two
/// relaxed atomic stores per phase.
#[derive(Debug)]
pub(crate) struct UiHeartbeat {
    tick: AtomicU64,
    phase: AtomicU64,
}

const UI_PHASE_STARTUP: u64 = 0;
const UI_PHASE_DRAIN: u64 = 1;
const UI_PHASE_EXTENSION_RENDER: u64 = 2;
const UI_PHASE_INPUT: u64 = 3;
const UI_PHASE_RENDER: u64 = 4;
const UI_PHASE_IDLE: u64 = 5;

/// How often the liveness watchdog samples the heartbeat. A stall is only
/// reported after [`UI_WATCHDOG_STALL_AFTER`], so a coarse 5 s sample (0.2
/// wakeups/s) still reports within 15 s while keeping the thread inside the
/// process-wide idle-wakeup budget.
#[doc(hidden)]
pub const UI_WATCHDOG_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// How long the heartbeat must stay unchanged before the watchdog reports it.
const UI_WATCHDOG_STALL_AFTER: Duration = Duration::from_secs(10);

pub struct TuiRunOptions<'a> {
    pub extension_paths: Vec<std::path::PathBuf>,
    pub theme: Option<String>,
    pub session: pir_core::coding_agent::session_resolve::SessionPlan,
    pub session_dir: String,
    pub resource_paths: pir_core::coding_agent::resources::ResourcePathOptions,
    pub initial_messages: Vec<String>,
    pub tool_selection: Option<pir_core::coding_agent::ToolSelection>,
    pub cli_tui_mode: Option<String>,
    pub settings: &'a pir_core::config::settings::SettingsManager,
    pub package_themes: &'a [std::path::PathBuf],
    pub settings_diagnostics: Vec<pir_core::config::settings::SettingsDiagnostic>,
    pub overrides: super::TuiOverrides,
}

/// What an INTERNAL dialog resolves into (built-in flows; the extension
/// reply channel never sees these).
enum InternalReply {
    /// `/tree` "Summarize branch?" choice — the settled text dispatches the
    /// navigation (upstream interactive-mode.ts:5582-5617).
    TreeSummary { entry_id: String },
    /// `/tree` custom summarization instructions editor (the second step of
    /// the "Summarize with custom prompt" choice).
    TreeCustomInstructions { entry_id: String },
    /// `/login` API-key paste — the settled text stores the credential.
    ApiKeyLogin { provider: String },
    /// `/bug` transcript-consent choice (the bundled hint rides along).
    BugReport { hint: Option<String> },
    /// Forwarded to the OAuth login thread's async prompt. The receiver is
    /// awaited (not blocked on), so the login runtime keeps driving the OAuth
    /// callback server while the dialog is pending.
    ForwardedAsync(tokio::sync::oneshot::Sender<String>),
}

/// The built-in kind of a SETTLED internal dialog (the reply text rides
/// alongside; drained by the loop).
enum InternalKind {
    TreeSummary {
        entry_id: String,
    },
    TreeCustomInstructions {
        entry_id: String,
    },
    ApiKeyLogin {
        provider: String,
    },
    /// `/bug` transcript-consent answer (the bundled hint rides along).
    BugReport {
        hint: Option<String>,
    },
    /// An internal dialog could not be admitted (queue cap) and its waiter
    /// was dropped; surface the failure in the transcript.
    DialogOverflow {
        message: String,
    },
}

/// The shared progress sink for the background TUI login thread: notify()
/// events land in the selector's progress line (the CLI login writes them to
/// stderr, which would corrupt the TUI). Prompts (the API-key paste, the
/// device-flow code paste) open an INTERNAL input dialog and await its reply
/// on a tokio oneshot — the dialog renders in the shared dock slot while the
/// OAuth flow awaits the channel, leaving the login runtime free to serve the
/// browser callback.
struct TuiLoginInteraction {
    /// The selector overlay (the progress line lives on `overlay.auth`).
    overlay: Arc<Mutex<Overlay>>,
    /// The dialog slot (shared with the dock) — `prompt` pushes the internal
    /// input dialog here from the login thread.
    dialog: Arc<Mutex<Option<DialogOverlay>>>,
    /// Dialog queue (a login prompt can open while another dialog shows).
    dialog_queue: Arc<Mutex<std::collections::VecDeque<DialogOverlay>>>,
    /// Internal-dialog waiters: `prompt` registers its reply channel here;
    /// `settle_dialog` forwards the submitted text.
    internal_replies: Arc<Mutex<std::collections::HashMap<u64, InternalReply>>>,
    /// Settled internal-dialog outcomes awaiting the loop's dispatch. The
    /// login thread uses this to report queue-overflow cancellations.
    internal_settled: Arc<Mutex<Vec<(InternalKind, String)>>>,
    internal_next_id: Arc<std::sync::atomic::AtomicU64>,
    /// Repaint request (the loop's dirty flag) — a prompt/progress update
    /// from this thread must wake the render loop.
    ui_dirty: Arc<AtomicBool>,
}

/// Dismisses a login prompt's internal dialog if the prompt future is dropped
/// without a reply (the callback branch of `wait_callback_or_manual` won the
/// race). Without this the stale "paste the code" dialog would stay in the
/// dock after a successful browser sign-in.
struct LoginPromptGuard {
    dialog: Arc<Mutex<Option<DialogOverlay>>>,
    dialog_queue: Arc<Mutex<std::collections::VecDeque<DialogOverlay>>>,
    internal_replies: Arc<Mutex<std::collections::HashMap<u64, InternalReply>>>,
    ui_dirty: Arc<AtomicBool>,
    id: u64,
}

/// Interaction for a settled `/login` API-key paste: the key is already in
/// hand, so `AgentSession::login_provider(AuthType::ApiKey, ..)` only needs the
/// `Secret` prompt answered (and validates `provider.api_key_auth()` through
/// the session overlay first).
struct PasteApiKeyInteraction {
    key: String,
}

/// One off-thread auth-file write requested from the UI thread.
pub(crate) enum AuthStorageWrite {
    Store(pir_core::ai::auth::StoredCredential),
    Delete,
}

/// The `/fork` selector keys (decoupled from crossterm for tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForkKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Esc,
    Backspace,
    Char(char),
    Ignore,
}

/// One selector-navigation action resolved from a `tui.select.*` keybinding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectorNav {
    Up,
    Down,
    PageUp,
    PageDown,
}

/// The tree-selector key actions owned by the `app.tree.filter.*` /
/// `app.message.copy` ids (upstream `tree-selector.ts:1030-1078`). Public so
/// the keybinding wiring is testable without an `App`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeFilterKeyAction {
    /// `app.message.copy`: copy the selected entry.
    Copy,
    /// `app.tree.filter.default`: switch to the default view.
    Default,
    /// `app.tree.filter.noTools`: toggle the hide-tool-results view.
    NoTools,
    /// `app.tree.filter.userOnly`: toggle the user-messages-only view.
    UserOnly,
    /// `app.tree.filter.labeledOnly`: toggle the labeled-entries-only view.
    LabeledOnly,
    /// `app.tree.filter.all`: toggle the show-everything view.
    All,
    /// `app.tree.filter.cycleForward`: next filter mode.
    CycleForward,
    /// `app.tree.filter.cycleBackward`: previous filter mode.
    CycleBackward,
}

/// The session-selector management actions owned by the `app.session.*` ids
/// (upstream `session-selector.ts:566-608`). Public for the wiring tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionsKeyAction {
    ToggleSort,
    ToggleNamedFilter,
    TogglePath,
    Delete,
    Rename,
    DeleteNoninvasive,
}

/// The `/sessions` row a management action applies to: the `+ New session`
/// action row or a session file (an open tab or a persisted session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionManageTarget {
    NewSession,
    File(std::path::PathBuf),
}

/// What one `app.session.rename` / `delete` / `deleteNoninvasive` press does
/// in the tab picker (upstream `session-selector.ts:583-609`).
///
/// Pure so the wiring is testable without a terminal-bound [`App`]: the
/// handler only executes the returned decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionManageDecision {
    /// Enter the inline rename editor for this session file.
    Rename(std::path::PathBuf),
    /// Arm delete confirmation for this session file.
    Delete(std::path::PathBuf),
    /// `deleteNoninvasive` with a non-empty query is ordinary filter deletion
    /// upstream (`searchInput.handleInput`), not a session delete.
    ClearQuery,
    /// The selected row cannot be managed; the text is the in-picker error.
    Unavailable(&'static str),
    /// Display-only actions (`toggle*`) never reach the management path.
    None,
}

/// The `/sessions` picker's display toggles (`app.session.toggleSort`,
/// `app.session.toggleNamedFilter`, `app.session.togglePath`).
///
/// Delta vs upstream: the flat tab picker has no threaded/relevance views, so
/// `toggleSort` cycles the persisted-session rows between activity order
/// (default) and name order; the named filter hides unnamed persisted
/// sessions (open tabs and the `+ New session` row stay visible); the path
/// toggle hides the path detail column. Public for the wiring tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionsViewOptions {
    /// Show the row's path detail (pir showed it unconditionally before the
    /// keybinding).
    pub show_path: bool,
    /// Hide persisted sessions without a user-set name.
    pub named_only: bool,
    /// Sort the visible rows by label instead of activity order.
    pub sort_by_name: bool,
}

/// The session navigation actions owned by the `app.session.*` ids upstream
/// registers on the default editor (`interactive-mode.ts:3075-3078`). All
/// four have an EMPTY default chord, so this only fires for a user binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionActionKey {
    New,
    Tree,
    Fork,
    Resume,
}

/// The `/scoped-models` actions owned by the `app.models.*` ids (upstream
/// `scoped-models-selector.ts:299-376`). Public for the wiring tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedModelsKeyAction {
    ReorderUp,
    ReorderDown,
    EnableAll,
    ClearAll,
    ToggleProvider,
    /// Persist the enabled set to settings (upstream); pir's selector remains
    /// session-only, so this resolves but has no effect there yet.
    Save,
}

/// P1-2 contract: what a user submit displays vs what the model receives.
/// The transcript shows the markdown-transformer output; the worker gets
/// the RAW prompt (upstream applies markdown transformers only in display
/// components, `user-message.ts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitTexts {
    pub display: String,
    pub to_model: String,
}

/// Upper bound on the user text a transcript [`ChatEntry::User`] retains.
///
/// The rendered component already caps its painted prefix at 128 K chars
/// (`USER_MESSAGE_DISPLAY_MAX_CHARS`), but the entry itself is the string the
/// window/search/tab-title paths hold. Keeping a 50 MB pasted prompt there
/// costs a whole-payload allocation for the session lifetime; the model copy
/// and the session file remain exact. Display-only truncation (A28-F02).
pub const USER_ENTRY_DISPLAY_MAX_BYTES: usize = 1024 * 1024;

const USER_ENTRY_DISPLAY_OMISSION: &str = "\n… [truncated for display; the full message was sent]";

/// Cheap digest of every input that decides a JS tool-renderer result: the
/// exported renderer generation (a registration/unregistration moves it), the
/// tool name (the renderer lookup key), the call arguments, the output, the
/// remaining request options and the native face's identity. The `ToolUpdate`
/// arm uses it to skip the renderer bridge when a repeated update would
/// reproduce the same lines.
/// The renderer-visible tool-call fields the digest covers.
pub(crate) struct ToolRenderDigest<'a> {
    tool_name: &'a str,
    args: &'a serde_json::Value,
    output: &'a str,
    is_error: bool,
    blocked: bool,
    details: Option<&'a serde_json::Value>,
    images: &'a [pir_core::ai::types::ImageContent],
    partial: bool,
}

/// `call_id` → `(transcript index, digest)` for the extension tool renderer's
/// visible output (see [`install_tool_render`]): the digest of the renderer
/// inputs the block AT THAT INDEX was last rendered from.
///
/// The index is part of the value, not just the key: a provider can reuse a
/// call id after its earlier block settled, and
/// [`upsert_pending_tool_entry`] then appends a NEW pending card for the same
/// id. A digest cached for the earlier block must not answer for the new card
/// (the final `ToolUpdate` would be skipped and the card would stay empty), so
/// the gate compares the cached block index with the call's CURRENT block; the
/// normal same-block case (stream snapshots of one call) still hits.
#[doc(hidden)]
pub type ToolRenderDigests = std::collections::HashMap<String, (usize, u64)>;

/// The tool-call payload both render paths paint.
pub(crate) struct ToolRenderPayload {
    call_id: Option<String>,
    tool_name: String,
    args: Arc<serde_json::Value>,
    output: Arc<str>,
    is_error: bool,
    blocked: bool,
    details: Option<Arc<serde_json::Value>>,
    images: Arc<Vec<pir_core::ai::types::ImageContent>>,
    pending: bool,
}

/// Install one completed custom-entry render: locate the entry by payload
/// identity (the provenance keeps the `Arc` alive), re-validate the token in
/// the scheduler, then replace the lines IN PLACE (transcript order is
/// never disturbed). A failure degrades to the warning line + default body
/// and appends the same warning notice the synchronous path produced.
#[doc(hidden)]
pub struct CustomRenderResult {
    pub entry_key: u64,
    pub token: u64,
    pub inputs: RenderInputs,
    pub outcome: CustomRenderOutcome,
}

/// What the built-in dispatch did with one submitted `/name args` text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlashCommandOutcome {
    /// The built-in action ran (or an extension command was dispatched).
    Handled,
    /// `/quit`: the event loop must end.
    Quit,
    /// The text is not a command: the caller submits it as a normal prompt
    /// (upstream's fall-through — see [`unknown_command_route`]).
    SubmitAsPrompt,
}

/// Route for a submitted `/name args` whose name is NOT a built-in action.
///
/// Upstream `setupEditorSubmitHandler` (interactive-mode.js:2540-2700) checks
/// a fixed list of built-in texts and then falls through: extension commands
/// execute through `session.prompt()` (→ `_tryExecuteExtensionCommand`), and
/// EVERYTHING else is submitted as a plain user prompt — upstream has no
/// "unknown command" notice at all. That fall-through is also how
/// `/skill:<name>` works: the skill command is only an AUTOCOMPLETE entry
/// (`createBaseAutocompleteProvider` → `skillCommandList`), and a submitted
/// `/skill:name args` text is expanded by the session's prompt path
/// (`AgentSession._expandSkillCommand`, agent-session.js:1661-1687; an
/// unknown skill returns the text verbatim — "Unknown skill, pass through" —
/// and is sent to the model as-is). Prompt templates (`/template-name`) take
/// the same path (`expandPromptTemplate`).
///
/// pir used to warn `Unknown command: /skill:<name>` and swallow the text,
/// which both diverged from upstream and broke the autocomplete entry the
/// resource loader registers for every discovered skill. Keep the decision
/// pure (the dispatch tests pin it without a terminal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownCommandRoute {
    /// The name is a NATIVE plugin command (a Rust backend in the session's
    /// `PluginHost` registry: `/todos`, `/phone-start`, ...): dispatch through
    /// [`WorkerCommand::DispatchPluginCommand`].
    NativePlugin,
    /// The name is registered by a JS extension: dispatch through the shared
    /// extension runtime (`ExtDispatcher`).
    Extension,
    /// Not a command: submit the ORIGINAL text as a prompt.
    Prompt,
}

/// `/image` preview row budget (the caller's `max_height`; upstream sizes the
/// preview from the terminal height, pir keeps a fixed 20-row block).
const IMAGE_PREVIEW_MAX_ROWS: usize = 20;

/// Resolve the missing-cwd decision for a switch target. `Ok(None)` = stored
/// cwd exists; `Ok(Some(cwd))` = continue with this override; `Err(())` = the
/// user cancelled (the status notice is already pushed and the outgoing
/// session stays live).
/// What a missing-cwd prompt resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CwdRecovery {
    /// Attach this path, with this cwd override (`None` = the stored cwd
    /// exists or the fork already carries the current one).
    Attach {
        path: String,
        cwd_override: Option<String>,
    },
    /// The user cancelled: the outgoing session stays live.
    Cancelled,
}

/// The transcript-side effect of one `/sessions` switch attach reply.
///
/// Pure so the contract is regression-tested without a terminal-bound
/// [`App`] (`tests/suites/tui_sessions.rs`): the outgoing transcript/view
/// state is reset ONLY after the target session opened, and the abort-warning
/// flag is the one captured when the user requested the switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSwitchEffect {
    /// Reset the outgoing transcript + per-session view state.
    pub reset_transcript: bool,
    /// Notices to append, in display order.
    pub notices: Vec<(super::app::NoticeKind, String)>,
}

/// UI-side gate for in-flight session switches.
///
/// A switch command takes effect on the worker only after the outgoing run
/// has settled (the deferred `handle_session_command`); until then the event
/// channel still delivers the outgoing run's `StreamDelta`/`AssistantDone`/
/// tool/usage/queue events. Those must not mutate the transcript that was
/// already reset for the incoming session (and a blocking `/resume` picker
/// makes a whole backlog).
///
/// Every switch command carries the epoch returned by [`Self::begin`]; the
/// worker acknowledges it with [`WorkerEvent::SessionSwitchSettled`] BEFORE
/// the incoming session's replay events, so the gate opens exactly at the
/// new transcript's first event. Epochs (instead of a counter) make an
/// abandoned request harmless: a later switch's acknowledgement settles past
/// it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionSwitchGate {
    /// Epoch of the most recently issued switch command.
    latest: u64,
    /// Epoch of the most recently acknowledged switch command.
    settled: u64,
}

/// The Status notice shown when a prompt is submitted while a compaction
/// owns the session (COMPACT-INPUT §5). The text is queued, never dropped.
pub const COMPACTION_QUEUED_NOTICE: &str =
    "Compaction in progress — message queued; it will run when compaction completes.";

/// Where `submit_prompt` routes one non-command prompt. Pure so the
/// streaming/compaction/idle matrix stays pinned without a live worker.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptRoute {
    /// A run is streaming: Enter steers the active run.
    Steer,
    /// A run is streaming: Alt+Enter queues a follow-up behind it.
    FollowUp,
    /// A compaction (manual or automatic) owns the session with no run: hold
    /// the text in the worker command channel and show
    /// [`COMPACTION_QUEUED_NOTICE`]; `run_prompt` waits out any compaction the
    /// worker command loop did not observe and then starts it.
    QueueDuringCompaction,
    /// Idle: start a new run.
    Submit,
}

#[derive(Clone)]
pub(crate) struct ExtDispatcher {
    tx: std::sync::mpsc::Sender<ExtRequest>,
    /// Newest completion consultation not yet picked up by the dispatcher.
    /// A later request overwrites it (stale prefixes are dropped instead of
    /// queued).
    pending_completion: Arc<Mutex<Option<ExtRequest>>>,
    /// Whether a `CompletionWake` token is already in flight. Ensures at most
    /// one wake per pending slot instead of one per keystroke.
    wake_queued: Arc<AtomicBool>,
}

enum ExtRequest {
    Command {
        name: String,
        args: String,
    },
    /// Async slash-command argument completions (JS `getArgumentCompletions`).
    ArgCompletions {
        command: String,
        prefix: String,
    },
    /// Async `ui.addAutocompleteProvider` suggester consultation.
    Suggestions {
        context_json: String,
    },
    /// Payload-free nudge telling the dispatcher that `pending_completion`
    /// holds work. At most one is queued at a time.
    CompletionWake,
}

/// Supplies extension-registered slash commands to the autocomplete popup
/// (see `register_extension_command_provider`).
struct ExtensionCommandProvider {
    handle: Arc<ExtensionHandle>,
}

/// Supplies the session's NATIVE (Rust-backed) plugin commands to the
/// autocomplete popup. The list is the live `PluginRegistry` snapshot sent by
/// the worker (`WorkerEvent::NativeCommands`) — no command name is hardcoded
/// here, so a new builtin command shows up without touching the TUI.
struct NativeCommandProvider {
    commands: Vec<SlashCommand>,
}

/// One console-mode transition the TUI performs around raw mode. The
/// recorder seam [`cleanup_terminal_surface`] uses; kept tiny so a test can
/// assert the startup/teardown ORDER without a real console.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalModeStep {
    EnableRawMode,
    DisableQuickEdit,
    EnableVtInput,
    DisableRawMode,
    RestoreVtInput,
    RestoreQuickEdit,
}

/// The console-mode operations `App::new`/`cleanup` drive. Production uses
/// [`RealTerminalModeOps`]; integration tests inject a recorder and assert the
/// sequence without a console (the event loop itself needs a TTY, so
/// `App::new`/`cleanup` cannot be driven end-to-end in CI).
#[doc(hidden)]
pub trait TerminalModeOps {
    fn enable_raw_mode(&mut self) -> std::io::Result<()>;
    fn disable_raw_mode(&mut self) -> std::io::Result<()>;
    fn disable_quick_edit(&mut self);
    fn restore_quick_edit(&mut self);
    fn enable_vt_input(&mut self);
    fn restore_vt_input(&mut self);
}

/// The real console operations behind [`TerminalModeOps`].
struct RealTerminalModeOps;

/// Bytes accumulated before an intermediate `write_all` in
/// [`write_transcript_dump`] (PIR-TUI-040).
const TRANSCRIPT_DUMP_CHUNK_BYTES: usize = 64 * 1024;

/// Pending termination signal raised while the TUI owns the terminal.
///
/// A `kill`/`SIGHUP` used to leave raw mode and the alternate screen behind:
/// only the panic hook restored the surface, and a signal is not a panic. The
/// handler stores the signal number here (async-signal-safe: one atomic
/// store) and the event loop exits through its NORMAL teardown — restoring the
/// terminal, disarming the guard and joining the worker — instead of running
/// cleanup from inside the handler.
#[cfg(unix)]
static TERMINATION_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// L10: dispositions replaced by [`install_termination_signal_handlers`], so
/// [`restore_termination_signal_handlers`] can put them back.
#[cfg(unix)]
static PREVIOUS_SIGNAL_ACTIONS: std::sync::Mutex<Vec<(libc::c_int, libc::sigaction)>> =
    std::sync::Mutex::new(Vec::new());

/// P2-6: restores the terminal state on drop, covering every early exit
/// out of the event loop (`?` on poll/read errors, worker setup failures)
/// and panic unwinds — the previous code only cleaned up on the happy path.
/// Disarmed after the happy-path `cleanup` ran so the restore sequences
/// (notably `ESC[?2004l`) are emitted exactly once per exit.
///
/// The guard also owns a handle to the frame writer so it can DRAIN before
/// restoring. Without it the drop order worked against us: the guard is a
/// local declared after `app` (event_loop.rs), so it drops FIRST, restoring the
/// alternate screen; `Terminal::drop` only runs afterwards and merely sets the
/// writer's `closed` flag, after which the still-running writer thread drains
/// its queue onto the freshly restored MAIN screen. The happy path does not hit
/// this because `cleanup_terminal_surface` calls `TuiCore::stop` (flush →
/// cursor → close) before leaving the alternate screen; this is that same
/// order for the abnormal paths.
struct TerminalRestoreGuard {
    armed: std::cell::Cell<bool>,
    writer: Option<std::sync::Arc<crate::core::OutputWriter>>,
}

/// Scope marker for a `catch_unwind` whose panic is handled by the caller
/// (component render/input/dispose, extension providers). The global panic
/// hook checks it and leaves the terminal alone; the unwind still reaches the
/// catch and the TUI keeps running.
pub(crate) struct ContainedPanicScope;

/// Upper bound on the worker→UI event queue.
///
/// The worker applies backpressure for every non-streaming event
/// ([`WorkerEventSender::send`] blocks on `send`), so the queue can never
/// exceed this many events. Streaming deltas are coalesced into the
/// pending-text buffers below: while the queue is saturated a provider can
/// add no new event at all, it only extends the two buffers.
const WORKER_EVENT_QUEUE_BOUND: usize = 1024;

/// Minimum spacing between queued provider-delta events (and therefore between
/// worker-wake semaphore releases). The event loop paints at most once per
/// 33 ms frame while a run streams, so a delta that arrives earlier than the
/// next frame slot cannot change the screen: it is accumulated into
/// [`PendingDeltas`] and rides the next queued delta or the UI's own
/// frame-paced flush (`WorkerEventSender::flush_ui_deltas`). 30 ms keeps the
/// text within one frame slot of its arrival while cutting the per-token wake
/// (measured ~1002 context switches/s at 200 tok/s) to ~one per frame.
const DELTA_QUEUE_WINDOW: std::time::Duration = std::time::Duration::from_millis(30);

/// Hard cap on the worker→UI overflow lane.
///
/// The bounded event channel is drained ONLY by the UI thread. If the UI ever
/// blocks (a must-send command waiting for the worker's command queue), the
/// worker can be stuck inside `send` on a full event channel — a mutual
/// deadlock. Non-delta events therefore SPILL into this ordered overflow lane
/// instead of blocking the worker; the UI drains the channel first, then the
/// lane, so ordering is preserved. The cap is the memory backstop: only that
/// many events can be pending in the lane before the worker blocks (with the
/// UI's must-send now deadline-bounded, so no permanent freeze).
const WORKER_EVENT_OVERFLOW_BOUND: usize = 4 * WORKER_EVENT_QUEUE_BOUND;

/// Bounded worker→UI event sender with per-kind coalescing of provider
/// deltas.
///
/// `StreamDelta`/`ThinkingDelta` are the only per-token producers: the text
/// is appended to a shared pending buffer and the buffer is handed to the
/// bounded channel as ONE event whenever there is room. If the queue is full
/// the text stays in the buffer (it is never dropped) and is retried by the
/// next delta or flushed ahead of the next non-delta event. Queue memory is
/// therefore capped by [`WORKER_EVENT_QUEUE_BOUND`]; past the cap a delta
/// costs only its bytes in the pending buffer, never one queued heap event
/// per token. Flushing before every non-delta event preserves provider
/// ordering with tool/lifecycle events.
///
/// Every other event — run start/settled/failed, turn end, tool, usage,
/// status and error — uses the blocking `send`: lifecycle events are never
/// dropped; a slow frame applies backpressure to the worker instead.
///
/// Drop rule: none for deltas and lifecycle events. The only non-blocking
/// path is [`WorkerEventSender::try_send_notice`], reserved for a notice
/// whose producer thread could not be started from the UI thread (where a
/// blocking send would deadlock the queue's own consumer).
#[derive(Clone)]
pub(crate) struct WorkerEventSender {
    tx: std::sync::mpsc::SyncSender<WorkerEvent>,
    /// Text accumulated from deltas that could not be queued yet. Shared by
    /// every clone so the channel has exactly one pending buffer per kind.
    pending_deltas: Arc<Mutex<PendingDeltas>>,
    /// Set after every successful queue push; the event loop's input wait
    /// polls it so a worker event never waits out the poll timeout (the
    /// channel is not a pollable handle). Set AFTER the push and cleared
    /// BEFORE the drain (PIR-TUI-024 — clearing after the drain erased a
    /// wake that landed during the frame work, stranding the event until the
    /// idle timeout): an event queued before the clear is consumed by the
    /// drain, one queued after it leaves the flag set.
    wake: Arc<WorkerWake>,
    /// Ordered spill lane for non-delta events the bounded channel could not
    /// take (see [`WORKER_EVENT_OVERFLOW_BOUND`]). Shared with the UI, which
    /// drains it after the channel is empty.
    overflow: Arc<Mutex<std::collections::VecDeque<WorkerEvent>>>,
}

#[derive(Default)]
struct PendingDeltas {
    stream: String,
    thinking: String,
    /// When the last delta event was handed to the channel. `None` means
    /// nothing was queued yet, so the first delta of a stream queues (and
    /// wakes the loop) immediately. Deltas that arrive inside
    /// [`DELTA_QUEUE_WINDOW`] are accumulated instead: the UI already wakes on
    /// its frame cadence, so one event per window carries the same text with
    /// a fraction of the wakeups (measured ~1002 context switches/s during a
    /// 200 tok/s stream, ~5 per delta, with one wake per token).
    last_queued: Option<std::time::Instant>,
}

#[derive(Clone, Copy)]
enum DeltaKind {
    Stream,
    Thinking,
}

/// Which UI path asked for an off-thread text-only clipboard read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardPasteTarget {
    /// Fullscreen right-click paste (upstream `handleRightClickPaste`):
    /// re-enter the stdin gate as a bracketed `Event::Paste`. Ctrl+V uses the
    /// full file/image/text paste path instead.
    AltScreen,
}

/// Dedicated `/reload` in-progress state.
///
/// The visible "Reloading…" label (`working_message`) is display-only: the
/// run-end paths (`Idle`/`Error`, `end_run_state`) and `Working` events clear
/// or overwrite it, which used to silently disarm the reload guards. This
/// latch is set only when `/reload` starts and cleared only by
/// [`apply_reload_outcome`] (every outcome, including a discovery panic).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReloadGuard {
    active: bool,
}

/// Result of the off-thread half of `/reload`: settings parsing, custom theme
/// loading and skills/prompt-template discovery. Upstream runs the same work
/// behind an async reload box (`handleReloadCommand`: paint "Reloading…",
/// `await nextTick`, then `session.reload()`), so a large repository or agent
/// dir never blocks input/repaint. The UI applies this on its own thread.
pub(crate) struct ReloadOutcome {
    keybindings: Result<Keybindings, String>,
    /// Settings `keybindings` entries naming a plugin id, re-parsed with the
    /// same discovery pass (a plugin binding rebound/disabled while the TUI
    /// ran applies on the reload).
    plugin_shortcuts: pir_keymap::UserLayer,
    theme_errors: Vec<(String, String)>,
    theme_dir_error: Option<String>,
    resources: pir_core::coding_agent::resources::DiscoveredResources,
    /// A thread-level failure (panic): the partial fields are not applied.
    error: Option<String>,
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum WorkerEvent {
    /// Off-thread `/reload` discovery finished (see [`discover_reload_inputs`]).
    /// The UI applies it on the render thread; the heavy settings/theme/
    /// resource reads happened on the helper thread.
    Reloaded(ReloadOutcome),
    /// The worker's unified `/reload` (`AgentSession::reload`) finished. The
    /// registered command list may have moved; the UI re-queries an open
    /// autocomplete popup so extension commands appear/disappear at once.
    ExtensionsReloaded,
    /// One off-thread TEXT-ONLY clipboard read finished (alt-screen
    /// right-click paste). `text` is [`super::clipboard::read_text`]'s result
    /// — normalized text, or `None` when the clipboard is unavailable or
    /// holds no text. Ctrl+V uses [`WorkerEvent::ClipboardPaste`] instead.
    ClipboardText {
        target: ClipboardPasteTarget,
        text: Option<String>,
    },
    /// One off-thread FULL clipboard paste finished (Ctrl+V /
    /// `app.clipboard.pasteImage`): file list → image temp path → text, with
    /// errors carried as the exact message the TUI notice prefixes with
    /// `Failed to paste from clipboard: `.
    ClipboardPaste {
        result: Result<Option<super::clipboard::ClipboardPaste>, String>,
    },
    /// One off-thread `/image` preview finished. Reading, base64 and decode
    /// run on the helper thread so a large image cannot freeze the UI loop.
    ImagePreview {
        path: std::path::PathBuf,
        result: Result<Vec<String>, String>,
    },
    /// One stored transcript entry replayed on resume/attach (upstream
    /// `renderInitialMessages` → `renderSessionItems`, interactive-mode.ts:
    /// 4208/3991). The worker builds the `ChatEntry` directly, so replayed
    /// turns never pass through the live markdown/usage paths.
    TranscriptEntry(ChatEntry),
    /// Paged load-more: the cursor of the on-disk prefix, sent once after the
    /// attach replay. `Some` only for a session opened tail-first with a
    /// skipped prefix; `None` (the common case) keeps the UI from ever asking
    /// for older pages, so a session that fits the page caps behaves exactly
    /// as before.
    OlderCursor(Option<u64>),
    /// Paged load-more: the next older chunk of transcript entries.
    /// `cursor` is the follow-up cursor (`None` with an empty `entries` means
    /// the session file start was reached); `failed` marks a read error that
    /// is reported separately, so the view keeps its state and the user can
    /// retry instead of being told the session started here.
    OlderTranscript {
        entries: Vec<ChatEntry>,
        cursor: Option<u64>,
        failed: bool,
    },
    /// The turn's finalized assistant message, shared with the agent loop's
    /// `TurnEnd`/`LoopResult` (no deep clone per turn). A registered markdown
    /// transformer clones it in the event loop; the common no-transformer
    /// build hands the same `Arc` to the transcript entry.
    AssistantDone(std::sync::Arc<pir_core::ai::types::AssistantMessage>),
    /// Live streaming text delta (upstream message_start/delta events mapped
    /// onto the in-progress assistant transcript entry).
    StreamDelta {
        text: String,
    },
    /// Live streaming thinking delta (upstream's live assistant component
    /// renders the `thinking` block as its deltas arrive; a thinking-only
    /// reply must show progress instead of a silent screen until
    /// `message_done`).
    ThinkingDelta {
        text: String,
    },
    /// Context usage after a turn (feeds the footer's context percentage).
    Usage {
        context_percent: Option<f64>,
        context_window: u64,
    },
    /// `pi.appendUsage` drained from the extension queue: the footer's totals
    /// count the recorded usage (upstream `_emit({type: "entry_appended"})`
    /// for a usage entry requests a render, interactive-mode.ts:3825-3829).
    /// The payload is the same `{kind, provider, model, usage, note}` the
    /// session host persists, so the two faces never see different numbers.
    ExtensionUsage(serde_json::Value),
    ToolUpdate {
        /// Provider tool-call id when the update pairs with a live pending
        /// block (upstream `pendingTools` lookup by `toolCallId`); `None` for
        /// `!` bash, which has no assistant tool call behind it.
        call_id: Option<String>,
        /// `!`/`!!` bash only: the UI request id assigned at submission. A
        /// completion whose id no longer matches the active request (a switch
        /// reset it, or a newer command owns the block) is dropped instead of
        /// clearing the Esc state or overwriting the block.
        request_id: Option<u64>,
        tool_name: String,
        args: serde_json::Value,
        output: String,
        is_error: bool,
        /// A plugin gate refused the call: renders as "blocked", not failed.
        blocked: bool,
        /// Final result `details` (truncation/diff); `None` on live partials.
        details: Option<serde_json::Value>,
        /// Result image blocks (`ContentBlock::Image`): the block renders them
        /// through the shared Kitty/iTerm2 path after its text output.
        images: Vec<pir_core::ai::types::ImageContent>,
        /// A live partial snapshot (`tool_execution_update`, upstream
        /// `isPartial`): the block stays pending; only the final update (and
        /// `ToolExecutionFinished`) leaves the pending phase.
        partial: bool,
    },
    /// Edit preview computed off-thread (`compute_edits_diff`): applied when
    /// the block still waits with the same args key (stale previews are
    /// dropped). `Ok((diff, firstChangedLine))` / `Err(error)`.
    ToolPreviewReady {
        call_id: String,
        args_key: String,
        result: Result<(String, Option<usize>), String>,
    },
    /// One off-thread factory widget/footer/header render finished. The
    /// scheduler validates `token` + `inputs` before the lines install, so a
    /// stale (superseded) result is dropped silently.
    FactoryRenderReady {
        slot: FactorySlotKey,
        token: u64,
        inputs: RenderInputs,
        outcome: FactoryRenderOutcome,
    },
    /// One off-thread custom message/entry render finished. `entry_key` is
    /// the payload allocation identity ([`std::sync::Arc::as_ptr`]).
    CustomRenderReady {
        entry_key: u64,
        token: u64,
        inputs: RenderInputs,
        outcome: CustomRenderOutcome,
    },
    /// Incremental tool-call arguments while the assistant message streams
    /// (upstream `message_update` → `pendingTools.set` / `updateArgs`).
    ToolCallArgs {
        call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    /// `tool_execution_start`: create/mark the block at call start (upstream
    /// `markExecutionStarted`).
    ToolExecutionStarted {
        call_id: String,
        tool_name: String,
    },
    /// `tool_execution_end`: flip the block's phase and record `durationMs`
    /// (upstream `updateResult`); the output text arrives with the run's final
    /// `ToolUpdate` because the end event itself carries no content.
    ToolExecutionFinished {
        call_id: String,
        tool_name: String,
        is_error: bool,
        /// A plugin gate refused the call (the tool never ran).
        blocked: bool,
        duration_ms: Option<u64>,
    },
    /// Snapshot of the session's in-flight background tool calls
    /// (`AgentSession::background_calls().len()`), reported by the worker
    /// after every tool lifecycle edge and after each `BackgroundToolEnd`.
    /// Feeds the compact `bg: N` status marker.
    BackgroundCalls(usize),
    /// One background tool call settled out of band. Appended as a one-line
    /// transcript notice (the full result still replaces its tool block).
    BackgroundFinished {
        tool_name: String,
        is_error: bool,
        duration_ms: Option<u64>,
    },
    /// The run ended with tool calls still pending (error/abort): upstream
    /// fills their blocks with the error message (interactive-mode.ts:3575-3585).
    ToolCallsAborted {
        message: String,
    },
    Status(String),
    Error(String),
    Working(Option<String>),
    /// `ctx.ui.setWorkingVisible` forwarded through the extension dispatcher
    /// (the UI tick usually drains it directly; this variant closes the
    /// dispatcher race so `false` never lands as a spurious `Idle`).
    WorkingVisible(bool),
    Idle,
    /// A custom entry / custom message from an extension (`appendEntry` /
    /// `sendMessage` with a customType) for renderer-aware transcript
    /// rendering. `is_message` marks a `sendMessage` payload (upstream
    /// `CustomMessageEntry` → messageRenderers); `appendEntry` payloads are
    /// display-only entries (upstream `CustomEntry` → entryRenderers).
    CustomEntry {
        payload: serde_json::Value,
        is_message: bool,
    },
    /// Arrived extension completions (argument completions or
    /// `addAutocompleteProvider` suggester items).
    AutocompleteItems {
        prefix: String,
        items: Vec<serde_json::Value>,
    },
    /// `/tree` listing: one row per session-tree entry (id, display, label,
    /// timestamp, kind).
    TreeEntries {
        entries: Vec<TreeEntry>,
    },
    /// `/fork` listing: `(entry_id, user_text)` pairs, oldest first.
    UserMessages {
        messages: Vec<(String, String)>,
    },
    /// `session_info_changed` (upstream `AgentSessionEvent`): the session's
    /// display name moved — including a clear (`None`) made by an extension
    /// or an RPC caller, not just the local `/name` command. The terminal
    /// title, footer and active tab follow.
    SessionInfoChanged {
        name: Option<String>,
    },
    /// A session attach finished (startup, `/resume`, `/new`, `/fork`,
    /// `/clone`, `/import`, or a tab switch): the newly live session's file
    /// and tab title. Emitted AFTER the transcript replay + paged announce,
    /// so the UI's tab list, draft restore and footer update describe the
    /// session that is actually on screen.
    SessionAttached {
        path: String,
        title: String,
    },
    /// `/sessions` tab switch: the worker finished opening/parsing the target
    /// session FILE. Emitted BEFORE the storage swap and the replay (FIFO on
    /// this channel) so the UI resets the outgoing transcript and shows the
    /// switch notices exactly where the replay begins.
    ///
    /// `warn_abort` is the `is_streaming` snapshot taken when the user
    /// requested the switch, not when the open finished: the
    /// "Switching aborts the current run" warning describes the run the user
    /// switched away from, exactly like the old synchronous open.
    SessionOpened {
        path: String,
        warn_abort: bool,
    },
    /// `/sessions` tab switch: the worker-side open failed. NOTHING was
    /// reset — the outgoing transcript and per-session view state stay live,
    /// and the UI only reports the failure.
    SessionOpenFailed {
        error: String,
    },
    /// A session-switch command finished (storage swapped or the switch
    /// failed): clears the UI's stale-event gate for `switch_epoch`.
    ///
    /// Emitted BEFORE the attached session's replay events on every switch
    /// path (`/new`, `/resume`, `/clone`, `/fork`, `/import`, `/tree`, a
    /// `/sessions` tab switch) and on every failure, so the gate can never
    /// stay armed.
    SessionSwitchSettled {
        switch_epoch: u64,
    },
    /// The fork's selected user-message text (upstream `fork`'s
    /// `selectedText`, agent-session-runtime.ts:272-286): the `/fork` picker
    /// (`Before` position) branches at the message's parent, so the picked
    /// text is NOT in the branched transcript — the composer is re-seeded
    /// with it (interactive-mode.ts:5518 `editor.setText(result.selectedText ?? "")`).
    /// Sent after the branch replay so the text survives the tab draft restore.
    ForkSelectedText {
        text: Option<String>,
    },
    /// OSC 7501: an agent run started (upstream `agent_start` →
    /// `programStatus.agentStart`).
    RunStarted,
    /// OSC 7501: the agent run settled (upstream `agent_settled`); the
    /// outcome reported after this is the last `AssistantDone`'s result.
    RunSettled {
        aborted: bool,
    },
    /// OSC 7501: the run died before the agent loop could emit its end
    /// event (dead prompt task); reported as an error outcome + settle.
    RunFailed {
        error: String,
    },
    /// OSC 7501: compaction started (upstream `compaction_start`).
    CompactionStarted,
    /// OSC 7501: compaction ended (upstream `compaction_end`).
    CompactionEnded {
        aborted: bool,
        error: Option<String>,
        manual: bool,
    },
    /// `app.message.dequeue`: the queued steering/follow-up texts were
    /// drained out of the session for re-editing (upstream
    /// `restoreQueuedMessagesToEditor` / `clearAllQueues`).
    Dequeued {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    /// `queue_update`: the session's authoritative steering/follow-up queues
    /// changed (enqueue, drain or clear). The TUI REPLACES its pending display
    /// with this snapshot, so a queued message appears and a delivered one
    /// disappears without waiting for the run to end.
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
        /// Texts delivered by this update (internal host signal): the user
        /// bubble enters the transcript exactly now, not on submission.
        delivered_steering: Vec<String>,
        delivered_follow_up: Vec<String>,
    },
    /// `entry_appended` for a USER message: the one persisted-entry shape the
    /// live `AgentEvent` stream does not already render. Assistant and
    /// tool-result entries arrive through `AssistantDone`/`ToolUpdate`, and
    /// custom/compaction/session-info entries have their own paths (or no
    /// transcript row), so the worker forwards only user messages here.
    /// `entry` is the upstream `{id, message}` wire entry.
    EntryAppended {
        entry: serde_json::Value,
    },
    /// `app.thinking.cycle` through the worker: the capability-aware result
    /// (`None` = the model does not reason, upstream's "Current model does
    /// not support thinking").
    ThinkingCycled(Option<String>),
    /// `SessionEvent::ThinkingLevelChanged`: the session's EFFECTIVE level
    /// moved (local apply clamped it, or an extension/plugin/RPC caller
    /// changed it out of band). Mirrors upstream `thinking_level_changed` →
    /// `footer.invalidate()` (interactive-mode.ts:3452).
    ThinkingLevelChanged(String),
    /// `app.model.cycleForward` / `app.model.cycleBackward` through the
    /// worker (upstream `session.cycleModel`): the applied cycle, or `None`
    /// when the effective model set has fewer than two entries ("Only one
    /// model available" / "Only one model in scope").
    ModelCycled(Option<pir_core::agent_session::ModelCycle>),
    /// `update_model_catalogs` finished in the background (the `/model
    /// <term>` miss path reopens the selector with the query).
    CatalogRefreshed {
        error: Option<String>,
        query: String,
    },
    /// `/scoped-models` live catalog refresh reply (upstream
    /// `showModelsSelector`'s `selector.updateModels(...)` /
    /// `setRefreshStatus(...)` calls, interactive-mode.ts:5465-5494): the
    /// refreshed `(provider, id)` catalog (empty on failure — the cached
    /// list stays) plus the settled status. `error` carries the provider
    /// detail only; `timed_out` is the 15 s deadline.
    ScopedModelsRefreshed {
        pairs: Vec<(String, String)>,
        error: Option<String>,
        timed_out: bool,
    },
    /// A transport retry was scheduled (upstream `auto_retry_start` /
    /// `summarization_retry_scheduled`): the TUI starts the
    /// `RetryStatusIndicator` countdown.
    RetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
    },
    /// The retry wait settled (proceeded or cancelled): clear the countdown
    /// (upstream `auto_retry_end` / `summarization_retry_attempt_start`).
    RetryFinished,
    /// Native (Rust backend) plugin command names from the session's
    /// `PluginHost`, sent once after the session is built. The slash router
    /// stores this snapshot so `/todos`, `/phone-start`, ... dispatch
    /// natively instead of falling through to the prompt.
    NativeCommands(Vec<SlashCommand>),
    /// The host-normalized plugin/extension shortcut set
    /// ([`pir_core::plugins::host::ShortcutSnapshot`]): native AND JS
    /// bindings as keymap contributions with stable ids, the id → backend
    /// side map and the host diagnostics.
    ///
    /// Sent after the session is built and re-sent whenever the host's
    /// registry generation moves (`/reload`, a native plugin reload, a JS
    /// definition change, a session bind). The UI applies it as
    /// `keybindings.with_contributions(...)` (user layers preserved) and
    /// drops a snapshot whose generation is not newer than the applied one.
    ShortcutSnapshot(pir_core::plugins::host::ShortcutSnapshot),
    /// The session's live native renderer/completion services and native
    /// dialog reply cell (`PluginHost::context()` / `PluginHost::native_dialogs`),
    /// sent once after the session is built. The UI stores the renderer and
    /// completion services as the native half of the renderer/completion
    /// resolution seams and the cell as the reply half of native
    /// `UiService` dialogs; absent services keep the JS-only behavior.
    PluginServicesReady {
        renderers: Option<Arc<dyn RendererService>>,
        completions: Option<Arc<dyn CompletionService>>,
        /// The session host's native dialog reply cell (the request half
        /// rides the shared `Notification::DialogRequest` queue).
        dialogs: Option<Arc<NativeDialogCell>>,
        /// The session's unified plugin host. The TUI keeps it behind
        /// [`TerminalInputRouter`] so raw-input hooks
        /// (`ctx.ui.onTerminalInput`, both faces) dispatch off the render
        /// thread.
        plugins: Option<Arc<pir_core::plugins::PluginHost>>,
    },
    /// The worker's one live session, handed to the TUI once after it is
    /// built. `/login`, provider model refresh and Radius token auth upgrade
    /// this weak handle and call the session-scoped registry entry points, so
    /// a subagent child's provider overlay cannot redirect the parent's OAuth
    /// flow (SNAP10 P2-S8-2). `None` (no event yet) keeps the static path.
    AgentSessionReady(std::sync::Weak<pir_core::agent_session::AgentSession>),
    /// The session's `/tree` branch-summarization cancellation latch
    /// (upstream `_branchSummaryAbortController`), handed to the TUI once
    /// after the session is built.
    BranchSummaryAbortHandle(BranchSummaryAbort),
    /// A `/tree` branch summarization started (`true`) / settled (`false`):
    /// while running, Esc cancels the summarization instead of interrupting
    /// the run (upstream's per-summary escape handler).
    BranchSummaryRunning(bool),
    /// The branch summarization was cancelled (upstream `result.aborted`,
    /// interactive-mode.ts:5676-5680): show the status and re-open the tree
    /// selector on the same entry.
    BranchSummaryAborted {
        entry_id: String,
    },
    /// Git branch changed (the footer's HEAD watcher, upstream
    /// `FooterDataProvider.onBranchChange`); `Some("detached")` on a
    /// detached HEAD.
    GitBranch(Option<String>),
}

/// The worker's `/debug enable|disable` latch.
///
/// v1 decision: SESSION-scoped and never persisted to settings. An enabled
/// mode appends a metrics block to EVERY completed run, so a persisted flag
/// would silently make future sessions noisy with no off switch in sight —
/// the user turns it on for the session being debugged and it dies with that
/// TUI session. Nothing here writes to disk; a persisted setting (with its
/// own menu entry) can come later if the mode proves useful. The last
/// reported summary is kept so a run that recorded no new turn does not
/// re-append the previous block (`AgentSession::last_run_diagnostics()`
/// leaves the previous summary in place then).
#[derive(Clone, Default)]
pub(crate) struct DebugMode {
    enabled: Arc<AtomicBool>,
    /// The summary last appended by the auto-report; equality means the run
    /// recorded nothing new.
    reported: Arc<Mutex<Option<pir_core::diagnostics::RunDiagnostics>>>,
}

/// Commands the UI may have queued for the worker before the channel is
/// considered stalled.
///
/// The UI thread must never block on a wedged worker (it owns the frame loop),
/// so the channel is bounded and COALESCING commands are sent with a
/// non-blocking `try_send`: past this depth the newest such command is refused
/// (logged once per [`WORKER_COMMAND_REPORT_EVERY`] refusals) instead of
/// growing the queue without bound. Accepted commands keep their arrival
/// order; 256 commands already mean the worker has not serviced the UI for
/// minutes.
const WORKER_COMMAND_QUEUE_BOUND: usize = 256;
/// Diagnostic cadence for refused commands (see
/// [`WORKER_COMMAND_QUEUE_BOUND`]).
const WORKER_COMMAND_REPORT_EVERY: u64 = 64;
/// Retry step while [`WorkerCommandSender::send`] waits for queue room.
///
/// The wait must not use `blocking_send`: the TUI loop runs inside
/// `Runtime::block_on`, and Tokio's blocking-send panics there ("Cannot block
/// the current thread from within a runtime"). A short sleep keeps the wait
/// cheap — the worker services a command in microseconds, so this only costs a
/// fraction of one step per handoff.
const WORKER_COMMAND_WAIT_STEP: Duration = Duration::from_millis(2);
/// Upper bound on one UI-thread must-send wait. The worker services a command
/// in microseconds, so reaching this means it is wedged (a hung tool, a
/// provider that never returns, a deadlock in the extension runtime). The UI
/// then gives the command back as an error — the caller surfaces a notice and
/// the loop keeps running (Esc/quit stay responsive) instead of freezing
/// forever.
const WORKER_COMMAND_SEND_DEADLINE: Duration = Duration::from_secs(10);

/// The UI side of the worker command channel.
///
/// Two send paths: [`Self::send`] for user input and aborts (waits for room,
/// never drops), [`Self::try_send`] for coalescing control commands (refuses
/// the newest with a diagnostic so the UI can never back up without bound).
struct WorkerCommandSender {
    sender: tokio::sync::mpsc::Sender<WorkerCommand>,
    refused: Arc<AtomicU64>,
}

/// UI-side mirror of the session's `isCompacting` (COMPACT-INPUT §5).
///
/// Set from `WorkerEvent::CompactionStarted` and cleared from
/// `WorkerEvent::CompactionEnded`; a prompt submitted while it is raised is
/// held in the worker command channel (FIFO) instead of being handed to a
/// session that would reject it synchronously. Cloneable so the worker side
/// and the UI share one bit if the wiring ever needs it.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct CompactionLatch {
    compacting: Arc<AtomicBool>,
}

/// Outcome of a droppable worker command. `Full` and `Closed` used to
/// collapse into "refused", so a `NewSession` that was never delivered still
/// printed "New session started" over a wiped transcript. Callers now choose
/// the user-visible outcome per variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandDelivery {
    /// Queued for the worker.
    Delivered,
    /// The bounded command queue is full; nothing was queued. Retry later.
    Refused,
    /// The worker thread is gone; nothing will ever be delivered.
    Gone,
}

pub(crate) struct WorkerHandle {
    /// `None` when the worker thread could not be spawned (P2-11: degrade to
    /// a headless UI with an Error notice instead of panicking inside raw
    /// mode); commands are no-ops then.
    submit_tx: Option<WorkerCommandSender>,
    /// Whether an agent run is in flight (set by the worker around
    /// `session.prompt`); decides steer-vs-submit and Esc semantics.
    streaming: Arc<AtomicBool>,
    /// Mirrors the session's `isCompacting`; set by
    /// `CompactionStarted`/`CompactionEnded`. Decides whether a submitted
    /// prompt is queued behind a compaction instead of starting a run.
    compacting: CompactionLatch,
    /// Fires (sender dropped) when the worker thread finished — its command
    /// loop plus the bounded `session.shutdown()`. The UI exit path waits on
    /// it, bounded, so a normal Ctrl+D does not kill the process out from
    /// under the plugin `on_shutdown` / mcp teardown.
    done_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// The UI-bound event lane, kept so a FAILED command send (the worker is
    /// gone or wedged) can still surface a visible notice instead of dropping
    /// user text/abort silently (M3).
    events: WorkerEventSender,
}

pub(crate) enum WorkerCommand {
    Prompt(String),
    /// Steering input while a run is in flight (upstream `session.steer`).
    Steer(String),
    /// Follow-up input queued behind the current run (upstream
    /// Alt+Enter → `session.followUp`).
    FollowUp(String),
    /// `!`/`!!` command text plus the UI request id echoed back on the
    /// completion (see [`WorkerEvent::ToolUpdate`]'s `request_id`).
    Bash {
        command_line: String,
        request_id: u64,
    },
    Abort,
    /// Cancel a running `!` bash (upstream `session.abortBash`).
    AbortBash,
    /// `/compact [instructions]` — instructions pass through.
    Compact(Option<String>),
    /// Apply a model selection (upstream `session.setModel`). `persist` also
    /// writes the global `defaultProvider`/`defaultModel` (upstream
    /// `setModel(model, { persist: true })`): explicit selector/command
    /// picks persist, Ctrl+P cycling does not.
    SetModel {
        provider: String,
        model_id: String,
        persist: bool,
    },
    /// `app.model.cycleForward` / `app.model.cycleBackward` (upstream
    /// `session.cycleModel(direction)`).
    CycleModel {
        forward: bool,
    },
    /// Apply a thinking level (upstream `session.setThinkingLevel`).
    /// `persist` also writes the global `defaultThinkingLevel`; explicit
    /// selector/command picks persist, Shift+Tab cycling does not.
    SetThinking {
        level: String,
        persist: bool,
    },
    /// `/export [path]`: render the live session to a self-contained HTML
    /// file (upstream `handleExportCommand` → `exportToHtml`); the outcome is
    /// reported as a Status/Error worker event.
    Export(Option<String>),
    /// `/new`: swap in fresh session storage (upstream newSession).
    /// `switch_epoch` identifies the UI-side switch request (see
    /// [`SessionSwitchGate`]); the worker echoes it on
    /// [`WorkerEvent::SessionSwitchSettled`].
    NewSession {
        switch_epoch: u64,
    },
    /// `/fork` / `/clone`: duplicate the current session file into a new
    /// session (new id, `parentSession` link; upstream `fork`/`clone`).
    ForkSession {
        /// Status label: "Forked" or "Cloned".
        label: &'static str,
        switch_epoch: u64,
    },
    /// `/name <name>`: set the session display name.
    SetSessionName(String),
    /// `/session`: report session info and stats.
    SessionInfo,
    /// `/resume`: attach the picked session file.
    OpenSession {
        session: Box<pir_core::session_manager::SessionManager>,
        switch_epoch: u64,
    },
    /// `/sessions` tab switch: open the session FILE at `path` on the worker
    /// thread and attach it (the same storage swap + replay as
    /// [`WorkerCommand::OpenSession`]). The parse runs HERE so the UI thread
    /// never blocks on it — a large session can take seconds to parse.
    /// `warn_abort` says whether a run was streaming when the switch was
    /// requested; the reply carries it back for the abort warning.
    OpenSessionPath {
        path: String,
        /// TUI recovery for a target whose stored cwd vanished: open the file
        /// with THIS cwd (upstream `switchSession`'s `cwdOverride`). `None`
        /// keeps the header cwd.
        cwd_override: Option<String>,
        warn_abort: bool,
        switch_epoch: u64,
    },
    /// `/tree`: list the session tree entries.
    TreeList,
    /// `/tree` selection: branch the session from the picked entry.
    NavigateTree {
        entry_id: String,
        switch_epoch: u64,
    },
    /// `/debug [enable|disable|last]`: read or set the session-scoped debug
    /// mode and/or report the last run's timing metrics (the reply arrives
    /// as a Status notice).
    DebugInfo(super::slash::DebugArgument),
    /// `/share`: upload the session branch to the `sessionShareDestination`
    /// destination — a Radius artifact or a secret GitHub gist (upstream
    /// `shareSession`; the outcome arrives as Status/Error).
    Share,
    /// `/import <path.jsonl>`: open the file as session storage and attach
    /// it (upstream `importFromJsonl`).
    Import {
        path: String,
        switch_epoch: u64,
    },
    /// `/scoped-models`: apply the session-only enabled-model set (upstream
    /// `updateSessionModels` → `session.setScopedModels`; empty = no scope).
    SetScopedModels {
        /// `provider/id` refs to keep enabled for cycling.
        refs: Vec<String>,
    },
    /// `/fork` listing: the branch's user messages (id + text).
    UserMessageList,
    /// `/fork` selection: fork a NEW session from the picked user-message
    /// entry (upstream `runtimeHost.fork(entryId)`).
    ForkFromEntry {
        entry_id: String,
        switch_epoch: u64,
    },
    /// Settings menu live key (upstream `session.setAutoCompactionEnabled`).
    SetAutoCompact {
        enabled: bool,
    },
    /// Settings menu live key (upstream `session.setSteeringMode`).
    SetSteeringMode {
        all: bool,
    },
    /// Settings menu live key (upstream `session.setFollowUpMode`).
    SetFollowUpMode {
        all: bool,
    },
    /// `/tree` label save (upstream `sessionManager.appendLabelChange`).
    SetLabel {
        target_id: String,
        label: Option<String>,
    },
    /// `app.message.dequeue`: drain the queued steering/follow-up texts back
    /// to the editor (upstream `restoreQueuedMessagesToEditor`).
    Dequeue,
    /// `app.thinking.cycle` via the worker: the capability-aware cycle
    /// ([`AgentSession::cycle_thinking_level`]).
    CycleThinking,
    /// `app.models.save`: persist the selection as the default model
    /// (upstream `selectModel(model, true)` → `setModel(model, { persist:
    /// true })` → settings defaultProvider/defaultModel).
    SetDefaultModel {
        provider: String,
        model_id: String,
    },
    /// `app.thinking.save`: persist the level as the default thinking level
    /// (upstream thinking-selector's `onSelectAsDefault`).
    SetDefaultThinking {
        level: String,
    },
    /// Cancel the pending transport retry wait (upstream
    /// `session.abortRetry()` on Esc during the countdown).
    AbortRetry,
    /// `/reload`: hot-refresh the running session's discovered skills +
    /// prompt templates (upstream `session.reload` re-discovery) and run the
    /// ONE unified cross-face plugin reload (`AgentSession::reload`).
    ReloadResources {
        resources: std::sync::Arc<pir_core::coding_agent::resources::DiscoveredResources>,
    },
    /// `/tree` navigation with the summarize choice (upstream
    /// `navigateTree(entryId, { summarize, customInstructions })`).
    NavigateTreeWithSummary {
        entry_id: String,
        summarize: bool,
        custom_instructions: Option<String>,
        switch_epoch: u64,
    },
    /// `/bug`: upload the assembled bundle to the Radius bug-report
    /// endpoint (upstream `reportBug`'s upload leg); the worker falls back
    /// to the local markdown export when no Radius auth exists or the
    /// upload fails.
    BugReportUpload {
        hint: Option<String>,
        include_session: bool,
    },
    /// Paged load-more: stream the next older chunk of the session file
    /// (`AgentSession::older_transcript_messages`) starting at `cursor`. The
    /// reply is [`WorkerEvent::OlderTranscript`]; the UI triggers this while
    /// scrolling up at the materialized top of a tail-window session.
    LoadOlder {
        cursor: u64,
    },
    /// Paged load-more, optimistic half: parse the page at `cursor` on the
    /// session manager's background thread and leave it in the bounded page
    /// cache, without producing a reply. Issued while the view approaches the
    /// materialized top so the later [`Self::LoadOlder`] is a cache hit. The
    /// command is idempotent: the cache dedupes a repeated cursor.
    PrefetchOlder {
        cursor: u64,
    },
    /// A NATIVE plugin slash command (`/phone-start 8799`, `/todos`, ...):
    /// run it through the session's `PluginHost`
    /// ([`pir_core::agent_session::AgentSession::dispatch_plugin_command`]),
    /// which resolves `CommandBackend::Rust` handlers natively and JS
    /// commands through the runtime. The slash router sends this instead of a
    /// prompt when the name is in the session's native command snapshot.
    DispatchPluginCommand {
        name: String,
        args: String,
    },
    /// A plugin/extension shortcut: run the registered handler through the
    /// session's `PluginHost`
    /// ([`pir_core::agent_session::AgentSession::invoke_plugin_shortcut`] →
    /// [`pir_core::plugins::PluginHost::invoke_shortcut_id`]) on the worker,
    /// never on the UI thread.
    ///
    /// `key` is the resolved keybinding id
    /// (`plugin:<owner>:<canonical-key>`); a raw combo string is still
    /// accepted for source compatibility. One path serves both backends: the
    /// host runs a Rust handler under the native call timeout and forwards a
    /// JS registration to the runtime.
    InvokePluginShortcut {
        key: String,
    },
}

/// Session-shaping overrides the UI thread resolved from the CLI flags and
/// hands to the worker (the worker owns the one `AgentSession`).
#[derive(Debug, Clone, Default)]
pub(crate) struct WorkerOverrides {
    /// The resolved starting thinking level (`--thinking` / `--model` suffix /
    /// settings chain). `None` falls back to the settings-derived level.
    thinking: Option<pir_core::ai::types::ThinkingLevel>,
    /// `--name`: applied to the attached session storage.
    session_name: Option<String>,
    /// `provider/id` refs from `--models` / `settings.enabledModels`.
    scoped_refs: Vec<String>,
    /// `--system-prompt` (already resolved to text).
    system_prompt: Option<String>,
    /// `--append-system-prompt` entries (already resolved to text).
    append_system_prompt: Vec<String>,
    /// TUI recovery for a resumed session whose stored cwd vanished: reopen the
    /// planned session with THIS cwd (upstream `switchSession`'s
    /// `cwdOverride`) instead of the header's missing directory.
    session_cwd_override: Option<String>,
}

/// The session/build inputs handed from the UI thread to the worker thread.
pub(crate) struct WorkerParts {
    configured: Option<PiConfiguredModel>,
    extensions: Option<Arc<ExtensionHandle>>,
    session_plan: pir_core::coding_agent::session_resolve::SessionPlan,
    session_dir: SessionDirSource,
    resources: std::sync::Arc<pir_core::coding_agent::resources::DiscoveredResources>,
    tool_selection: Option<pir_core::coding_agent::ToolSelection>,
    native_statuses: Arc<Mutex<Vec<(String, String)>>>,
    overrides: WorkerOverrides,
}

/// Stack budget for the worker thread that hosts the whole `AgentSession`
/// (agent loop, provider serialization, MCP tool results). Windows gives
/// spawned threads 2 MiB by default; the main thread gets 64 MiB through
/// `env_daemon::stack_budget_bytes`, and the worker needs the same headroom
/// for a debug build's deeply nested render/serialize frames.
///
/// Public so the MCP stack regression test can pin the budget and the spawn
/// site (`tests/tui_mcp_stack_overflow.rs`); changing/removing the
/// `.stack_size(..)` application must fail that test.
pub const WORKER_THREAD_STACK_BYTES: usize = 12 * 1024 * 1024;

/// Status text for session commands when the run has no durable storage
/// (`--no-session`).
const NO_SESSION_STORAGE: &str = "no session storage for this run (--no-session)";

/// F13 (pure; regression-tested): what the worker-loop head probes while
/// prompts are queued. Models `commands.try_recv()` in the loop's
/// queue-draining branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerQueueProbe {
    /// Channel open and empty: keep draining the queue.
    Empty,
    /// A command arrived while prompts were queued.
    Arrived,
    /// The UI dropped the command channel (it exited).
    Disconnected,
}

/// The action [`worker_queue_step`] decided for one worker-loop iteration
/// (F13; regression-tested).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerQueueStep {
    /// Run this queued prompt (popped from the queue front, FIFO).
    RunQueued(String),
    /// Handle the command that just arrived (it beats the queue).
    RunArrived,
    /// Nothing runnable right now.
    Wait,
    /// The UI exited: terminate the loop, discarding queued prompts —
    /// draining them would keep burning tokens and appending to the
    /// session with no consumer for their events.
    ExitDiscardQueue,
}

/// Poll timeout while the loop has work in flight: the frame cadence the
/// streaming render path was tuned for (16 ms ≈ 60 fps, upstream's
/// `requestRender` clamp — `TuiCore::min_frame`).
pub const ACTIVE_POLL_TIMEOUT: Duration = Duration::from_millis(16);

/// Poll timeout when nothing is in flight. The loop is event-driven for
/// INPUT — `event::poll` returns the moment a key/mouse/resize record is
/// available, whatever the timeout — but the worker's events, extension
/// notifications, `ui_dirty` signals from background threads and the
/// countdowns all arrive off the pollable handles, so the timeout is what
/// bounds their pickup. With no run/dialog/countdown pending, the next event
/// that matters is a user action (which wakes the poll immediately) or a
/// non-latency-bound background edge, so the loop can sleep instead of
/// waking 62.5×/s (the pre-fix constant `Duration::from_millis(16)` — the
/// idle wake-up rate, and with it the per-tick lock sweep, was a pure cost).
///
/// 1 s keeps the idle loop at one wakeup per second — the process-wide
/// budget (under two per second on a 1-2 core device that runs for days) also
/// has to cover the git-branch watcher, the UI watchdog and an optional theme
/// watcher, so the loop's own share has to sit well below the limit. It still
/// bounds a non-pollable background edge (paged load, extension dialog
/// request, OAuth progress) to about a second. Latency-sensitive states
/// (streaming, the `Working` label, dialogs/countdowns, clipboard, search
/// walks, render workers, a dirty frame) take the 16 ms cadence instead.
pub const IDLE_POLL_TIMEOUT: Duration = Duration::from_millis(1000);

/// The event loop's next poll timeout: [`ACTIVE_POLL_TIMEOUT`] while anything
/// must reach the screen promptly, [`IDLE_POLL_TIMEOUT`] otherwise, clamped
/// to `next_deadline` (the input gate's pending sequence window) so a held
/// ESC/sequence tail is never delayed past its own flush deadline.
///
/// `work_in_flight` is true when `worker.is_streaming()` (a run in flight —
/// its deltas are the frames the 16 ms cadence exists for), when the
/// optimistic `Working` label is armed (`submit_prompt` sets it
/// synchronously, so the first delta of a new run is never in the idle
/// regime), when a dialog is open or its countdown ticks, when a
/// transport-retry countdown is running (its per-second repaint), or when the
/// frame is already dirty (an event drained this tick renders at the frame
/// cadence, exactly as the pre-fix loop did).
/// Hard cap on the loop's decoded-input queue (`pending_input`).
///
/// Every producer already bounds its own batch — the stdin gate's held run
/// (`MAX_HELD_EVENTS`), the paste cap (`MAX_PASTE_BYTES`), a handler
/// replacement (`TERMINAL_INPUT_REPLACEMENT_MAX_EVENTS`). This is the
/// queue-level backstop for the case where the loop drains one event per
/// iteration while a burst keeps being enqueued: the excess is consumed with a
/// diagnostic instead of growing the queue (and the per-frame work ahead of
/// the user's next keystroke) without bound. Truncating keeps the NEWEST
/// events only in the sense that the oldest queued events stay in order; the
/// dropped tail never reorders what remains.
pub const PENDING_INPUT_MAX_EVENTS: usize = 8 * 1024;

/// Byte cap for ONE queued input event. A bracketed paste stays a single
/// `Event::Paste` (it is never decoded per key), so this only stops one
/// pathological payload from parking megabytes in the input queue.
pub const PENDING_INPUT_MAX_EVENT_BYTES: usize = super::stdin_buffer::MAX_PASTE_BYTES;

/// Windows console batches: how long the reader lets the producer get ahead
/// before taking the queued records. One 1 ms step suffices for a single key
/// (the press and release records are already there); a paste keeps growing
/// for a few ms and then leaves in one `ReadConsoleInputW` call.
#[cfg(windows)]
pub const INPUT_BATCH_SETTLE: Duration = Duration::from_millis(8);

/// Per-event-loop-iteration cap for batch draining, so a continuously fed
/// console cannot starve rendering. The records left in the console queue are
/// genuine OS-level backpressure (the console buffer is bounded).
#[cfg(windows)]
pub const INPUT_BATCH_MAX_READS: usize = 256 * 1024;

/// Minimum printable characters in one drained batch before the run is
/// rewritten as one `Event::Paste`. A human cannot type this many keys inside
/// one batch window (the Windows reader settles for ~8 ms), so ordinary typing
/// keeps its key semantics while a pasted burst becomes one insertion.
pub const CONSOLE_BURST_MIN_CHARS: usize = 8;

/// Partial bracketed-paste payload handed to the editor once it reaches this
/// many bytes. The payload of a slow paste is therefore visible (and memory
/// bounded) before its end marker arrives; a fast paste is still delivered as
/// one event because the whole batch is coalesced in one pass.
pub const CONSOLE_PASTE_CHUNK_BYTES: usize = 64 * 1024;

/// How long a possible bracketed-paste marker prefix (`[`, `[2`, `[20`,
/// `Alt+[`, an `Esc`+`[` pair, …) may sit in
/// [`ConsoleBatchCoalescer`] before it is released as ordinary keys.
///
/// The marker itself is delivered in one burst, so the window only has to
/// bridge the console reader's batch split. A user typing `[` (or `[2` on the
/// way to a literal `[2`) must not have the keys withheld indefinitely just
/// because no later console batch arrives — the exact bug the lone-Esc
/// special case fixed, now with a deadline for every other prefix.
pub const CONSOLE_MARKER_TAIL_TIMEOUT: Duration = Duration::from_millis(40);

/// How long a batch-final CR waits for the next batch's LF half before it is
/// dispatched as a submit. The console splits a bracketed-less paste into
/// reads, and a line ending can land on the seam; dispatching the CR
/// immediately submitted half the paste. 40 ms matches the marker window and
/// stays under the perception threshold for a real Enter.
pub const CONSOLE_CRLF_PAIR_TIMEOUT: Duration = Duration::from_millis(40);

/// Coalesce one drained console batch into the fewest events the gate and the
/// editor need.
///
/// The Windows console (ConPTY and the winpty console agent alike) reports a
/// paste as one key press + release per character. Feeding those records
/// through the gate, the printable-burst collector and the editor one by one
/// costs a lock, an allocation and often a frame per character; a 10k-line
/// paste is ~600k records. This runs at the batch seam *before* the gate:
///
/// * bracketed-paste markers (`ESC [ 2 0 0 ~` / `ESC [ 2 0 1 ~`) are
///   recognized in every spelling the Windows parser produces — `Esc` + `[`
///   + digits (crossterm byte path) and `Alt+[` + digits (crossterm's
///     `INPUT_RECORD` parser folds the dropped ESC record into the `[` key);
/// * a run of plain printable presses (and Enters/Tabs) becomes ONE
///   `Event::Paste`, so a fast paste costs one editor splice;
/// * a bracketed payload is emitted in bounded chunks while it is still
///   arriving, so a slow paste makes progress instead of staying invisible
///   until its end marker;
/// * key releases of printable characters are dropped (the loop only acts on
///   presses); non-text keys, mouse, resize and focus pass through untouched.
#[derive(Debug, Default)]
pub struct ConsoleBatchCoalescer {
    /// A bracketed-paste start marker was consumed and the end marker has not
    /// arrived yet. Persists across batches (a paste can span reads).
    paste_open: bool,
    /// Payload collected since the last emitted chunk. Kept here (not as a
    /// local) because a paste spans console batches, and a chunk boundary
    /// must not lose the tail of the previous batch.
    paste_buffer: String,
    /// Trailing events that may be the beginning of a paste marker split
    /// across two console batches (`Alt+[`, `Alt+[2`, …). Held until the
    /// next batch so a marker is never typed as payload, but never longer
    /// than [`CONSOLE_MARKER_TAIL_TIMEOUT`].
    marker_tail: Vec<Event>,
    /// When [`Self::marker_tail`] was stored. `None` while the tail is empty;
    /// the event loop polls [`Self::poll_marker_tail`] at this deadline.
    marker_tail_since: Option<Instant>,
    /// The previous effective event was a plain CR (console Enter). A
    /// following LF chord (`Enter`+CONTROL, the console's spelling of `\n`)
    /// is the second half of one CRLF pair and must not add a second
    /// newline. Kept across batches: a paste ending in CRLF can split there.
    last_was_plain_enter: bool,
    /// When [`Self::last_was_plain_enter`] became true. The pair is only
    /// plausible for a short window; a Ctrl+Enter typed minutes later must
    /// not be swallowed as the LF half of an old CRLF.
    last_plain_enter_at: Option<Instant>,
    /// A CR that ended a batch with no visible successor. It may be the CR
    /// half of a CRLF pair split across batches (a paste line ending) or a
    /// real submit. Held briefly so the next batch can disambiguate; released
    /// as an Enter key at [`CONSOLE_MARKER_TAIL_TIMEOUT`].
    pending_enter: Option<Event>,
    /// When [`Self::pending_enter`] was stored.
    pending_enter_since: Option<Instant>,
}

/// A printable-key run that is coalesced across event-loop drains.
///
/// The Windows console hands the TUI one `Key` event per character (and a
/// release per press); a bracketless paste therefore arrived as tens of
/// thousands of events, each triggering one editor insertion and one frame —
/// 18 s for 1k lines in the winpty harness. [`super::stdin_buffer::coalesce_paste_burst`]
/// only merges keys that are queued in the SAME drain; a terminal that
/// delivers a partial line per read left up to half the characters as
/// individual events.
///
/// This collector keeps a run across drains: printable presses (plain or
/// SHIFT) append to `text`, a plain Enter/LF joins as `\n` while the stream is
/// still hot, and the accumulated text is handed to the normal
/// `Event::Paste` path in ONE insertion (one undo snapshot, one autocomplete
/// invalidation, one frame). A lone press is replayed as its original key so
/// ordinary typing keeps keybinding/autocomplete semantics and a single
/// character never becomes a paste.
pub struct PrintableBurst {
    text: String,
    /// The original key for a one-press run (replayed as a key, not a paste).
    single: Option<KeyEvent>,
    /// The last absorbed press was a plain Enter (CRLF collapse).
    last_was_enter: bool,
    presses: usize,
    last_at: Instant,
    /// Start of the current flush interval (TUI-P5): a slow producer may keep
    /// a run "hot" for minutes without a quiet gap. Flushing on this deadline
    /// keeps the editor and the screen making progress instead of holding the
    /// whole paste invisible until the stream ends.
    last_flush_at: Instant,
    /// Bytes across every flush of this burst (the whole raw run), for the
    /// large-paste notice.
    total_bytes: usize,
    chunks: usize,
    truncated: bool,
    /// The run crossed [`Self::MAX_BYTES`]: the rest of this run's printable
    /// payload is consumed and dropped, so the cap is a real bound and the
    /// large-paste notice is truthful.
    drop_remaining: bool,
    has_line_break: bool,
    /// Diagnostic: the event that ended the last non-empty run.
    blocked_by: Option<String>,
}

/// What [`PrintableBurst::flush`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PrintableBurstOutcome {
    /// True when a synthetic `Event::Paste` was queued.
    pub pasted: bool,
    /// A one-press run was replayed as its original key instead.
    pub replayed_key: bool,
    /// Bytes handed to the paste path.
    pub bytes: usize,
    /// True when this flush ended a quiet run (not a size-triggered chunk).
    pub finished: bool,
    /// The run crossed [`PrintableBurst::MAX_BYTES`]; later input was dropped.
    pub truncated: bool,
    /// Total bytes in all flushes of this run.
    pub total_bytes: usize,
    /// Number of flushes that inserted paste chunks.
    pub chunks: usize,
}

/// A finished raw-key run at least this large surfaces a status notice: the
/// user should know the paste crossed the folded/streamed path (and whether
/// it was complete) rather than silently accepting a partial edit.
const LARGE_PASTE_NOTICE_BYTES: usize = 1024 * 1024;

/// One console input record at the granularity the Windows batch reader
/// decodes.
///
/// This is the pure seam of the batch path: [`win_batch_input::BatchReader`]
/// reduces the `INPUT_RECORD`s it drains to these values, and
/// [`ConsoleBatchDecoder`] maps them to crossterm `Event`s exactly as the live
/// reader does. Keeping the mapping platform-independent lets regression
/// tests feed the same records the console delivers — including a lone high
/// surrogate press — without a real console handle.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleBatchRecord {
    /// `KEY_EVENT_RECORD`: `u_char` is one UTF-16 unit.
    Key {
        key_down: bool,
        virtual_key_code: u16,
        u_char: u16,
        modifiers: KeyModifiers,
    },
    /// `WINDOW_BUFFER_SIZE_EVENT` (zero-based, as Win32 reports it).
    Resize { x: i16, y: i16 },
    /// `FOCUS_EVENT`.
    Focus { focused: bool },
}

/// Stateful record → event decoder shared by the Windows batch reader and the
/// tests. The only state is the pending surrogate half; pairing follows
/// [`decode_console_char`] (key-down records only).
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ConsoleBatchDecoder {
    surrogate: Option<u16>,
}

/// Decoder for the Windows console's VT input mode.
///
/// With `ENABLE_VIRTUAL_TERMINAL_INPUT` installed the console stops
/// synthesizing key records from the terminal's VT byte stream and instead
/// queues the stream itself: one `KEY_EVENT` record per UTF-16 unit, carrying
/// the byte in `u_char` with `VK 0` (a bracketed-paste marker arrives as six
/// such records, and `\x03` arrives as the literal control byte — not as a
/// Ctrl+C key record). This decoder reassembles that stream and runs it
/// through [`super::stdin_buffer::StdinBuffer`], so bracketed paste,
/// sequence framing and the control bytes inside a paste are handled by the
/// same upstream byte model the Unix path uses.
///
/// Non-BMP characters: ConPTY reports the surrogate pair as two `u_char`
/// records whose `bKeyDown` flags are both false (probed 2026-11-07), so
/// surrogate units are paired regardless of `key_down`; every other unit is
/// taken from its key-down record only (the paired key-up record repeats the
/// character and would otherwise dispatch twice).
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ConsoleVtInputDecoder {
    stdin: super::stdin_buffer::StdinBuffer,
    high_surrogate: Option<u16>,
    pending: Vec<u8>,
}

/// How the Windows batch input wait ended.
#[cfg(windows)]
pub(crate) enum WinBatchWake {
    /// At least one console record is queued for [`win_batch_input::BatchReader`].
    Ready,
    /// A worker event reached the (non-pollable) event channel: return so the
    /// loop drains and renders it instead of waiting out the poll timeout.
    WorkerEvent,
    /// The timeout elapsed with an empty console queue.
    Timeout,
}

/// One step of the input wait's decision (pure; pinned by
/// `tests/tui_input_wakeup.rs`).
///
/// Priority is console record → worker event → expiry → sleep one step. A
/// console record or a queued worker event must never lose to the deadline: the
/// deadline path is the only one that leaves the record (or the event) waiting
/// for another poll timeout.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchWaitStep {
    /// Console records are queued: drain them now (they wake the poll anyway).
    Ready,
    /// A worker event is queued: return so the loop drains/renders it.
    WorkerEvent,
    /// The timeout elapsed with nothing queued: end the wait.
    Expired,
    /// Nothing is queued and the deadline is in the future: sleep one step.
    Idle,
}

/// How the Unix input wait ended (the sibling of `WinBatchWake`).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixWaitWake {
    /// crossterm has an input event ready: the loop's read path takes it.
    Ready,
    /// A worker event reached the (non-pollable) event channel: return so the
    /// loop drains and renders it instead of waiting out the poll timeout.
    WorkerEvent,
    /// The timeout elapsed with no input event.
    Timeout,
}

/// Env-gated input-loop accounting for paste/typing performance probes.
///
/// Set `PIR_TUI_INPUT_TRACE=1` to emit one `tui-input-trace` line per second
/// through the extension diagnostic log (`<agent dir>/pir.log`): drained
/// event shapes, coalescer effectiveness, processed keys/pastes, editor
/// insertion calls and render frames. Off by default; every counter is a
/// relaxed atomic-free local, so the disabled path costs one bool test per
/// drained event.
struct InputLoopTrace {
    enabled: bool,
    started: Instant,
    last_report: Instant,
    key_press: u64,
    key_release: u64,
    key_repeat: u64,
    paste_events: u64,
    paste_bytes: u64,
    other_events: u64,
    queued_max: usize,
    coalesced_runs: u64,
    coalesced_events: u64,
    processed_keys: u64,
    processed_chars: u64,
    processed_pastes: u64,
    frames: u64,
    burst_flushes: u64,
    burst_bytes: u64,
    batch_events: u64,
    batch_max: usize,
    batch_emitted: u64,
    batch_pastes: u64,
    /// Event-loop passes and worker-wake signals since the last report. The
    /// pair separates "the loop spins" (`passes` high without `wakes`) from
    /// "the wake path is per-event" (`wakes` tracking the provider delta
    /// rate).
    loop_passes: u64,
    wake_signals: u64,
    last_wake_signals: u64,
    /// Decoded input events discarded by the drop-OLDEST overflow rule.
    dropped_input: u64,
    shapes: Vec<String>,
}

/// F3 (pure; regression-tested): ctrl+d's decision at the editor — upstream
/// `custom-editor.ts:117-125` verbatim. With an EMPTY editor the app exits
/// (`handleCtrlD` → `shutdown()`, interactive-mode.ts:4291-4294: "Only called
/// when editor is empty"); with any text the key falls through to the editor's
/// own `tui.editor.deleteCharForward` binding (its default chords are `delete`
/// and `ctrl+d`), so the app stays and the text is NOT cleared — the startup
/// header's `ctrl+c/ctrl+d clear/exit` hint names `app.clear`/`app.exit`,
/// where `app.exit` is described as "Exit when editor is empty"
/// (interactive-mode.ts:1052, core/keybindings.ts:27-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlDAction {
    /// End the run loop (the caller's `Action::Exit`).
    Exit,
    /// The editor handles the key: delete the character after the cursor.
    DeleteCharForward,
}

/// F2 (pure; regression-tested): the signals a WORKER-LEVEL failure emits
/// before its command drain — the two early exits of [`worker_loop`] (no model
/// configured, session construction failed). The UI arms its `Working` label
/// optimistically when a prompt is submitted (`submit_prompt`) and only a
/// run-end signal turns it off, so a worker that never starts a run has to end
/// that state itself: the same tail the whole-run failure path emits
/// (`Error` → `ToolCallsAborted` → `Idle`) and the one the compaction path
/// already resets explicitly ("Reset the working indicator"). Without it the
/// spinner marks time forever behind the error notice (play p01:
/// `Error: No pi model configured…` followed by a `⠏ Working` row that is still
/// animating — `⠹` in the next snapshot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerFailureSignal {
    /// The `WorkerEvent::Error` notice (the transcript row).
    Error,
    /// The `WorkerEvent::Idle` run-end signal: working label off, retry
    /// countdown dropped, pending steering/follow-up queues cleared.
    RunEnd,
}

/// Safety-net re-read interval for the native plugin status publisher.
///
/// Worker-side status changes (commands, run settle, session events) are
/// signalled through [`StatusPulse`] and published immediately. Some changes
/// happen fully out of band — the phone builtin's HTTP stop endpoint, plugin
/// timers — with no worker call to signal from, so the publisher also re-reads
/// the snapshot at this slow cadence. A re-read publishes only on an actual
/// change, so an idle plugin host costs one snapshot comparison per interval
/// and never repaints the TUI.
pub const NATIVE_STATUS_SAFETY_INTERVAL: Duration = Duration::from_secs(2);

/// Event-driven wake for the native plugin status publisher.
///
/// The publisher waits on this handle instead of polling the plugin host at a
/// fixed cadence. [`StatusPulse::signal`] is cheap and rides any worker
/// boundary that can mutate plugin status; concurrent signals coalesce into a
/// single wakeup (waiters observe the generation, not a queued permit), so a
/// burst of commands causes at most one extra snapshot read — and a publish
/// only when the snapshot actually changed.
#[derive(Debug, Default)]
pub struct StatusPulse {
    generation: AtomicU64,
    notify: tokio::sync::Notify,
}

/// The publisher's last-published native status snapshot (the change
/// detector that keeps an unchanged read from repainting).
#[derive(Debug, Default)]
pub struct NativeStatusCache {
    snapshot: Vec<(String, String)>,
}

/// What the worker starts a run from: a submitted prompt, or a custom message
/// an extension sent with `pi.sendMessage(..., {triggerTurn: true})` while
/// idle (upstream starts that run immediately, with the custom message as its
/// starting message).
pub(crate) enum WorkerRun {
    Prompt(String),
    Custom(pir_core::agent_session::CustomRunMessage),
}

/// Run one prompt run while CONTINUING to service worker commands: steering /
/// follow-up input and aborts must reach the running agent (upstream
/// `session.steer` during streaming); further prompts queue behind the
/// active run.
/// The shared worker services one run borrows (everything except the run
/// input and the command queues it also services).
pub(crate) struct RunServices<'a> {
    session: &'a std::sync::Arc<pir_core::agent_session::AgentSession>,
    events: &'a WorkerEventSender,
    streaming: &'a AtomicBool,
    session_dir: &'a SessionDirSource,
    debug_mode: &'a DebugMode,
    pulse: &'a Arc<StatusPulse>,
}

/// Minimum spacing between live `!`-bash output snapshots. The bash tool's
/// streamed snapshots use the same 100 ms cadence (upstream
/// `BASH_UPDATE_THROTTLE_MS`, renderers/bash.ts); pi's user-bash component
/// appends every chunk and repaints, but its frame loop coalesces — 100 ms at
/// the producer is the same observable cadence without handing the worker→UI
/// channel a burst of full-tail snapshots.
#[doc(hidden)]
pub const LIVE_BASH_UPDATE_THROTTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// Minimum spacing between two RENDERER-BACKED partial tool updates for the
/// same call.
///
/// A partial `ToolUpdate` carries every streamed snapshot of a tool call
/// (live bash output, edit progress, MCP progress), and with a registered JS
/// tool renderer each one used to invoke `invoke_renderer_sync` on the TUI
/// thread — a deep copy of the payload plus up to the 2 s callback deadline.
/// The TUI never needs more than a handful of repaints per second while a
/// tool streams, so partials are coalesced through [`ToolRenderThrottle`]: the
/// FIRST partial (and any update carrying an error / blocked phase / moved
/// render inputs) renders immediately, the rest replace a single pending
/// payload that the event loop flushes at its own deadline. Final updates
/// (`partial: false`) are never throttled.
pub(crate) const TOOL_PARTIAL_RENDER_WINDOW: Duration = Duration::from_millis(150);

/// Maximum number of due partial tool renders ONE flush installs.
///
/// The throttle window above coalesces each CALL's stream, but a single
/// `flush_tool_renders` used to install EVERY call whose window closed at
/// once: with up to 8 concurrent calls and one `invoke_renderer_sync` per
/// call (a mailbox spin plus up to the 2 s callback deadline) that is a ~16 s
/// stall of the TUI thread, with no heartbeat between the installs. A budget
/// of 2 caps one flush at two renderer runs (~4 s worst case, well under the
/// 10 s watchdog threshold) and still drains an 8-call burst in four loop
/// iterations: the leftover due payloads keep `next_due_in` at `Some(0)`, so
/// the loop repaints the frame, services input and flushes again immediately
/// — and every install beats the UI heartbeat. 4 would halve the iteration
/// count but leave an ~8 s worst-case stall, close enough to the watchdog
/// threshold and to the user's patience to be indistinguishable from a hang.
pub(crate) const TOOL_RENDER_FLUSH_BUDGET: usize = 2;

/// Rolling window the live `!`-bash snapshots retain: 2× the truncation cap,
/// the same window the bash tool's capture keeps (`ShellCapture::keep`). The
/// block renders at most the last `DEFAULT_MAX_LINES`/`DEFAULT_MAX_BYTES`
/// (`render_user_bash_rows`), so a longer tail can never change a painted row.
const LIVE_BASH_TAIL_BYTES: usize = 2 * pir_core::coding_agent::truncate::DEFAULT_MAX_BYTES;

/// Accumulator behind the live `!`/`!!` output snapshots (upstream
/// `BashExecutionComponent.appendOutput` + its frame coalescing): appends the
/// decoded chunks into a rolling tail and — at most once per
/// [`LIVE_BASH_UPDATE_THROTTLE`] — hands out the accumulated tail to paint.
/// The first chunk always emits immediately, so a fast command is visible at
/// once. Test seam over the sink's state machine (no channel involved).
#[doc(hidden)]
pub struct LiveBashTail {
    /// Rolling tail of the decoded output, bounded by [`LIVE_BASH_TAIL_BYTES`].
    tail: String,
    /// When the last snapshot was emitted; `None` before the first chunk.
    last_emit: Option<std::time::Instant>,
}

/// The worker-side live-output sink of one `!`/`!!` command (upstream
/// `handleBashCommand`'s `onChunk` → `BashExecutionComponent.appendOutput`):
/// accumulates decoded chunks and forwards PARTIAL `ToolUpdate` snapshots for
/// the pending block. The completion (`partial: false`) is sent by
/// [`run_user_bash`] itself and carries the final recorded result.
struct UserBashStreamSink {
    events: WorkerEventSender,
    request_id: u64,
    /// The pending block's args (`{command, userBash, excludeFromContext}`):
    /// the completion later adds `exitCode`/`cancelled`.
    args: serde_json::Value,
    state: std::sync::Mutex<LiveBashTail>,
}

/// Per-session cache of streamed tool-call arguments used by the worker event
/// bridge, keyed by call id.
///
/// `known_args` holds the latest arguments seen for a call (from
/// `toolcall_start`/`delta`/`end` and finalized turns); `raw_json` accumulates
/// the raw JSON fragments of in-flight calls for adapters that do not mirror
/// their parsed arguments into the partial block. Both maps are cleared when a
/// run settles (`AgentEvent::AgentEnd`): the handler closure lives for the
/// whole TUI session, so without the reset every historical call's arguments
/// (a `write`/`edit` call carries file bodies) stayed resident forever.
///
/// Public as a test seam: the cache lifecycle is plain map bookkeeping, and
/// the TUI event loop itself is not unit-testable.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ToolArgCache {
    known_args: std::collections::HashMap<String, serde_json::Value>,
    raw_json: std::collections::HashMap<String, String>,
}

/// Live worker-event bridge for the D9 lifecycle test.
///
/// The TUI event loop is not unit-testable, so this `#[doc(hidden)]` probe
/// constructs the REAL [`worker_event_handler`] over a fresh cache and a
/// drained event queue. Feeding an `AgentEvent` through [`Self::handle`]
/// exercises the production match arms — including the `AgentEnd` cleanup —
/// so deleting that cleanup makes the test fail instead of silently passing.
#[doc(hidden)]
pub struct WorkerEventBridgeProbe {
    handler: pir_core::agent_session::EventHandler,
    tool_args: Arc<Mutex<ToolArgCache>>,
    events: std::sync::mpsc::Receiver<WorkerEvent>,
}

/// One UI-facing event produced by `session_event_bridge`, projected into a
/// test-visible shape (the `WorkerEvent` enum itself stays private).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub enum SessionBridgeEvent {
    CompactionStarted,
    CompactionEnded {
        aborted: bool,
        error: Option<String>,
        manual: bool,
    },
    EntryAppended {
        entry: serde_json::Value,
    },
    SessionInfoChanged {
        name: Option<String>,
    },
    Other,
}

/// Deterministic harness for the production `session_event_bridge`: feed a
/// `SessionEvent` and inspect the `WorkerEvent`s it queued. The TUI event loop
/// itself is not unit-testable (it owns the terminal), so this pins the
/// worker-side mapping of the events that create a frame/refresh.
#[doc(hidden)]
pub struct SessionEventBridgeProbe {
    handler: pir_core::agent_session::SessionEventHandler,
    events: std::sync::mpsc::Receiver<WorkerEvent>,
}

/// The skill/prompt-template slash commands (upstream `SlashCommandInfo`
/// entries contributed by the resource loader).
struct ResourceCommandProvider {
    commands: Vec<super::autocomplete::SlashCommand>,
}

// ---------------------------------------------------------------------------
// Plugin/extension shortcut snapshot plumbing (Phase 3)
// ---------------------------------------------------------------------------

/// The settings `keybindings` object restricted to the entries that name a
/// plugin id (`plugin:<owner>:<canonical-key>`).
///
/// The plugin layer keeps those entries and applies them to the host's
/// contributions, including ids the host has not published yet.
pub(crate) fn plugin_shortcut_user_layer(
    value: Option<&serde_json::Value>,
) -> pir_keymap::UserLayer {
    let Some(value) = value else {
        return pir_keymap::UserLayer::new();
    };
    let (layer, diagnostics) = pir_keymap::user_layer_from_value(value);
    for diagnostic in diagnostics {
        if let Some(id) = &diagnostic.id {
            // Only plugin ids are this layer's business; a builtin typo is
            // reported by `Keybindings`.
            if id.starts_with(pir_core::plugins::registry::PLUGIN_SHORTCUT_ID_PREFIX) {
                eprintln!("pir: {id}: {}", diagnostic.message);
            }
        }
    }
    layer
        .into_iter()
        .filter(|(id, _)| id.starts_with(pir_core::plugins::registry::PLUGIN_SHORTCUT_ID_PREFIX))
        .collect()
}

/// Layer the user's plugin-id entries over the host's contributions: a
/// `Chords` entry replaces the plugin default, an `Unbound` (explicit `[]`)
/// entry drops it entirely.
///
/// This is the TUI half of "a `keybindings` entry for a plugin id works":
/// the host publishes the plugin DEFAULTS, the user layer applies here, and
/// the result is resolved through
/// [`Keybindings::with_contributions`].
#[doc(hidden)]
pub fn apply_plugin_shortcut_user_layer(
    contributions: &[pir_keymap::Contribution],
    user: &pir_keymap::UserLayer,
) -> Vec<pir_keymap::Contribution> {
    contributions
        .iter()
        .map(|contribution| match user.get(&contribution.id) {
            None => contribution.clone(),
            // An explicit disable keeps the id in the resolved snapshot with
            // NO chords: it never matches a keypress, while `/keys` can still
            // list it as disabled (dropping the contribution would make the
            // id silently vanish).
            Some(pir_keymap::UserEntry::Unbound) => {
                let mut next = contribution.clone();
                next.chords = Vec::new();
                next
            }
            Some(pir_keymap::UserEntry::Chords(chords)) => {
                let mut next = contribution.clone();
                next.chords = chords.clone();
                next
            }
        })
        .collect()
}

/// Settings-level convenience over [`apply_plugin_shortcut_user_layer`]: parse
/// the raw `keybindings` object, keep its plugin-id entries and layer them
/// over `contributions`.
#[doc(hidden)]
pub fn plugin_shortcut_contributions_for_settings(
    contributions: &[pir_keymap::Contribution],
    settings_keybindings: Option<&serde_json::Value>,
) -> Vec<pir_keymap::Contribution> {
    apply_plugin_shortcut_user_layer(
        contributions,
        &plugin_shortcut_user_layer(settings_keybindings),
    )
}

impl App {
    /// Replace the settings-derived plugin-id user layer and re-layer it over
    /// the applied contributions.
    pub(crate) fn set_plugin_shortcut_user_layer(&mut self, user: pir_keymap::UserLayer) {
        {
            let mut state = self
                .plugin_shortcuts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.user_layer == user {
                return;
            }
            state.user_layer = user;
        }
        self.rebuild_plugin_shortcuts();
    }

    /// Apply one host shortcut snapshot. A snapshot that is not NEWER than the
    /// applied generation is dropped (a reload's in-flight reply must never
    /// resurrect an older keymap).
    ///
    /// Returns `true` when the snapshot was applied.
    pub(crate) fn apply_shortcut_snapshot(
        &mut self,
        snapshot: pir_core::plugins::host::ShortcutSnapshot,
    ) -> bool {
        {
            let mut state = self
                .plugin_shortcuts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.applied && snapshot.generation <= state.generation {
                return false;
            }
            state.applied = true;
            state.generation = snapshot.generation;
            state.contributions = snapshot.contributions;
            state.bindings = snapshot
                .bindings
                .into_iter()
                .map(|binding| PluginShortcutBinding {
                    id: binding.id,
                    owner: binding.owner,
                    description: binding.description,
                    backend: binding.backend,
                })
                .collect();
            state.diagnostics = snapshot.diagnostics;
        }
        self.rebuild_plugin_shortcuts();
        true
    }

    /// Rebuild `keybindings` from the current user layers plus the applied
    /// contributions (the id → backend side map is untouched).
    ///
    /// `Keybindings::with_contributions` rebuilds from the layer maps, so this
    /// is idempotent and keeps every user override (settings, keybindings.json,
    /// a live `/reload` swap).
    pub(crate) fn rebuild_plugin_shortcuts(&mut self) {
        let contributions = {
            let state = self
                .plugin_shortcuts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.contributions.clone()
        };
        // The plugin-id user entries are already part of `Keybindings`' user
        // layer (settings/`keybindings.json` keep unknown ids), so the
        // resolver applies user > builtin > plugin itself. Mutating the
        // contributions here would hide the User source and break that
        // precedence.
        self.keybindings = self.keybindings.with_contributions(&contributions);
    }

    /// The host registry generation whose contributions are applied.
    pub(crate) fn applied_shortcut_generation(&self) -> u64 {
        self.plugin_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    /// Every plugin binding as a display row (`/keys`, `/hotkeys`): the id,
    /// owner, description, the RESOLVED chord text and the disabled state.
    ///
    /// Chord resolution goes through the live keymap
    /// ([`Keybindings::key_text_for`]), so a user rebind shows the user's
    /// chord and an explicit `[]` disable shows an empty chord text with
    /// `disabled: true`.
    ///
    /// Display seam for the `/keys` and `/hotkeys` surfaces (Phase 4); those
    /// currently read [`PluginShortcuts::bindings`] and resolve the chords
    /// themselves, so this helper has no in-crate caller yet.
    #[allow(dead_code)]
    pub(crate) fn plugin_shortcut_rows(&self) -> Vec<PluginShortcutRow> {
        let bindings = self
            .plugin_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bindings
            .clone();
        bindings
            .into_iter()
            .map(|binding| {
                let chords = self.keybindings.key_text_for(&binding.id);
                PluginShortcutRow {
                    id: binding.id,
                    owner: binding.owner,
                    description: binding.description,
                    disabled: chords.is_empty(),
                    chords,
                    backend: binding.backend,
                }
            })
            .collect()
    }

    /// Resolve a keypress to the plugin binding it triggers through the ONE
    /// snapshot lookup every other surface uses. The active context is the
    /// editor (plus the autocomplete popup when open); the winner must be a
    /// plugin id, so a user-rebound builtin or a narrower-scope id always
    /// outranks a plugin's lenient chord match. A user rebind/disable and a
    /// plugin-id override both apply because they live in the same snapshot.
    pub(crate) fn plugin_shortcut_for_key(&self, key: &KeyEvent) -> Option<PluginShortcutBinding> {
        let popup_open = self
            .autocomplete
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|popup| !popup.suggestions.items.is_empty());
        let context = crate::keybindings::KeyContext::editor().with_autocomplete(popup_open);
        let state = self
            .plugin_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugin_shortcut_for_context(&self.keybindings, &state.bindings, context, key).cloned()
    }
}

/// The pure routing rule behind [`App::plugin_shortcut_for_key`]: resolve the
/// active keymap context ONCE and dispatch only when the winning id is a
/// plugin id. This is what makes a user-rebound builtin (or a narrower-scope
/// id) outrank a plugin's terminal-lenient chord match.
fn plugin_shortcut_for_context<'a>(
    keybindings: &crate::keybindings::Keybindings,
    bindings: &'a [PluginShortcutBinding],
    context: crate::keybindings::KeyContext,
    key: &KeyEvent,
) -> Option<&'a PluginShortcutBinding> {
    let winner = keybindings.lookup_chain(context.scope_chain(), key)?;
    if !winner.starts_with(pir_core::plugins::registry::PLUGIN_SHORTCUT_ID_PREFIX) {
        return None;
    }
    bindings.iter().find(|binding| binding.id == winner)
}

#[cfg(test)]
mod live_turn_memory;

#[cfg(test)]
mod plugin_shortcut_route_tests {
    use super::*;
    use crate::keybindings::{KeyContext, KeyScope, Keybindings};

    fn binding(id: &str) -> PluginShortcutBinding {
        PluginShortcutBinding {
            id: id.to_owned(),
            owner: "p".to_owned(),
            description: None,
            backend: pir_core::plugins::host::ShortcutBackendKind::Js,
        }
    }

    #[test]
    fn user_rebound_editor_id_outranks_a_plugin_lenient_chord() {
        let contributions = vec![
            pir_keymap::Contribution::parse(
                "plugin:p:ctrl+h",
                "p",
                &["ctrl+h"],
                vec![KeyScope::Global],
                "plugin",
            )
            .0,
        ];
        let kb = Keybindings::from_settings(Some(&serde_json::json!({
            "tui.editor.deleteWordForward": "ctrl+shift+h"
        })))
        .expect("valid settings")
        .with_contributions(&contributions);
        let bindings = [binding("plugin:p:ctrl+h")];
        let shift_h = KeyEvent::new(
            KeyCode::Char('h'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        // Exact snapshot lookup finds the user-rebound editor id; the plugin's
        // lenient `ctrl+h` must not pre-empt it.
        assert_eq!(
            kb.lookup_chain(KeyContext::editor().scope_chain(), &shift_h),
            Some("tui.editor.deleteWordForward")
        );
        assert!(
            plugin_shortcut_for_context(&kb, &bindings, KeyContext::editor(), &shift_h).is_none()
        );
    }
}

mod actions;
mod app_impl;
mod auth;
mod chrome;
mod commands;
mod console_coalescer;
mod console_decode;
mod console_windows;
mod event_loop;
mod input_batch;
mod input_loop;
mod keys_loop;
mod keys_route;
mod keys_session;
mod lifecycle;
mod live_view;
mod menus;
mod models;
mod overlay_impl;
mod overlays;
mod paste;
mod prompt;
mod screen_helpers;
mod selectors_impl;
mod session_commands;
mod sessions;
mod status_helpers;
mod transcript_cache;
mod transcript_older;
mod transcript_payload;
mod transcript_state;
mod transcript_walk;
mod transcript_window;
mod worker_bridge;
mod worker_build;
mod worker_events;
mod worker_run;

// Sub-module surfaces: every public and `pub(crate)` item keeps its
// historical `pir_tui::terminal::…` path through these glob re-exports, and
// each child imports the facade's types with `use super::*`.
pub use actions::*;
pub(crate) use auth::*;
pub use chrome::*;
pub use commands::*;
pub use console_decode::*;
pub use console_windows::*;
pub use event_loop::*;
pub use input_batch::*;
pub use input_loop::*;
pub use keys_loop::*;
pub use keys_route::*;
pub use keys_session::*;
pub use lifecycle::*;
pub use live_view::*;
pub use menus::*;
pub use models::*;
pub use overlay_impl::*;
pub use overlays::*;
pub use paste::*;
pub use prompt::*;
pub use screen_helpers::*;
pub use selectors_impl::*;
pub use session_commands::*;
pub use sessions::*;
pub use status_helpers::*;
pub use transcript_cache::*;
pub use transcript_older::*;
pub use transcript_payload::*;
pub(crate) use transcript_state::*;
pub use transcript_walk::*;
pub use transcript_window::*;
pub use worker_bridge::*;
pub use worker_build::*;
pub use worker_events::*;
pub use worker_run::*;
