//! Overlay, selector and paste-route state owned by the terminal facade.
//!
//! Extracted from `terminal.rs`; the facade re-exports every item so the
//! historical `pir_tui::terminal::…` paths keep working.

use super::*;

/// One externally supplied overlay component living in the [`Overlay`] slot —
/// the TUI half of `ctx.ui.custom` (upstream `showExtensionCustom`,
/// interactive-mode.ts:2966-3026).
///
/// # Why this slot exists (and why it is not a `ctx.ui.custom` special case)
///
/// Upstream's `custom` factory produces a pi-tui `Component` and swaps it into
/// the editor container (or shows it as an overlay): a keyboard-focused,
/// self-rendering panel. pir's [`Overlay`] container is exactly that surface —
/// the editor-slot selector stack — so the general mechanism is one more slot
/// there, not a tracker for one API:
///
/// - any externally supplied component ([`OverlayComponent`]) can occupy it;
///   `ctx.ui.custom` is simply the first producer (the JS face and a native
///   `UiService::custom` factory both build the same value);
/// - focus, keyboard routing, painting and session-switch clearing are the
///   existing [`Overlay::any_open`] / `handle_overlay_key` /
///   `render_active_overlay` / [`App::clear_dialog_state`] rules — there is no
///   second focus system and no second key-routing path;
/// - admission keeps the dialog invariants: one visible overlay, a FIFO
///   bounded by [`MAX_QUEUED_DIALOGS`], the same queue-expiry sweep, and the
///   same 600 s runtime dialog TTL as a deadline (the JS waiter resolves
///   `null` at that TTL, so the slot may not outlive it);
/// - settlement is one funnel: take the visible entry **and** promote the
///   queue head under a single lock (the `take_dialog_and_promote` rule), then
///   route the reply through the same native-cell/JS-dialog router the typed
///   dialogs use.
///
/// Rendering is cached (`lines`) because the component may be a JS callback:
/// the frame path must never run a QuickJS round trip under the dock's locks,
/// so the tick refreshes the cache outside them and the dock only copies it.
pub struct ExternalOverlay {
    /// Reply-correlation id (`Notification::DialogRequest::id`): the JS
    /// dialog waiter, or a native [`NativeDialogCell`] waiter.
    pub id: u64,
    /// Component registry key (the JS face's prelude entry, or the native
    /// registry key). Also the correlation key for completion/repaint events.
    pub key: String,
    /// The paint/input face, or `None` once disposed.
    pub(crate) component: Mutex<Option<Arc<dyn OverlayComponent>>>,
    /// Last rendered lines plus the width they were rendered at. Painting
    /// reads this cache; the tick refreshes it.
    pub(crate) lines: Mutex<Vec<String>>,
    /// Width `lines` was rendered at; `None` = never rendered.
    pub(crate) rendered_width: Mutex<Option<usize>>,
    /// A repaint was requested (component `tui.requestRender()`, a key, or a
    /// resize) since the last refresh.
    pub(crate) repaint: Arc<AtomicBool>,
    /// Last host-driven `live_refresh` repaint. The active loop ticks at
    /// 16 ms, but a panel whose clock/counters move does not need a new
    /// parse/render every tick: one live frame per
    /// [`ExternalOverlay::LIVE_REFRESH_INTERVAL`] is the 4 Hz cadence the
    /// plan/foreman/subagent panels were designed around. Explicit repaints
    /// (keys, `requestRender`, resize) bypass this throttle.
    pub(crate) live_refresh_at: Mutex<Option<Instant>>,
    /// Upstream `OverlayHandle.setHidden`: a hidden overlay paints nothing
    /// and releases the keyboard/paste focus to the editor while it stays
    /// admitted (the `done` waiter and the deadline keep running).
    pub(crate) hidden: Arc<AtomicBool>,
    /// Absolute deadline: the request-level `timeout`, else the runtime's
    /// global dialog TTL. The overlay is dismissed when it passes.
    pub(crate) deadline: Instant,
    /// Floating placement (`ctx.ui.custom(..., { overlay: true })`). `None`
    /// keeps the default editor-slot path: the component paints full width in
    /// the dock's editor slot.
    pub(crate) options: Option<OverlayOptions>,
    /// Most recent terminal-relative rectangle (upstream
    /// `OverlayHandle.getBounds` via `entry.bounds`). Shared with the JS
    /// bridge component so each render request reports the last geometry.
    pub(crate) bounds: Arc<Mutex<Option<OverlayBounds>>>,
    /// Native `getBounds()` echo: the extension runtime that admitted this
    /// component through `UiService::custom`. Every floating rectangle is
    /// published to the [`pir_core::extensions::NativeOverlayHandle`] bound to
    /// [`Self::id`]; hiding clears the published rectangle and
    /// [`Self::dispose`] clears it once more before dropping the sender, so a
    /// hidden or settled overlay reports no geometry. `None` for the JS face
    /// (its bounds ride the render request) and for editor-slot components
    /// (they have no rectangle).
    pub(crate) native_bounds: Mutex<Option<Arc<ExtensionHandle>>>,
    /// Upstream `ctx.ui.custom(..., { blocked: {kind, message} })` (#11471):
    /// while this INLINE component is the visible external overlay, pi reports
    /// itself blocked on the user through OSC 7501. `None` (the default, and
    /// the only value a floating overlay can have) reports nothing.
    pub(crate) blocked: Option<BlockedStatus>,
}

/// The generic slot + bounded FIFO behind it for externally supplied
/// overlays. One instance lives in [`Overlay`]; admission and promotion follow
/// the dialog rules (see [`ExternalOverlay`]).
#[derive(Default)]
pub struct ExternalOverlaySlot {
    pub(crate) visible: Option<Arc<ExternalOverlay>>,
    pub(crate) queue: VecDeque<Arc<ExternalOverlay>>,
}

/// What one key press means for the external overlay slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalOverlayKey {
    /// Deliver this canonical terminal chunk to the component.
    Input(String),
    /// Dismiss the overlay (Ctrl+C, the dialog family's cancel chord).
    Dismiss,
    /// The event has no canonical encoding; the focused modal still owns it.
    Consumed,
}

/// The JS face's [`OverlayComponent`]: the factory-produced component stays in
/// the prelude and every render/input call rides the existing
/// `__pir_callRenderer` mailbox bridge (`CUSTOM_OVERLAY_RENDER_KIND`).
///
/// This is the SAME bridge the widget/footer/header factories use: bounded by
/// [`CUSTOM_OVERLAY_CALL_TIMEOUT`], run under the renderer UI guard, and
/// degrading to an `Err` the overlay surfaces as one honest error row.
pub(crate) struct JsOverlayComponent {
    /// The per-overlay token allocated by the prelude (the `customOverlays`
    /// registry key).
    pub(crate) key: String,
    pub(crate) extensions: Arc<ExtensionHandle>,
    /// Last floating rectangle, mirrored into every render request so the
    /// prelude's `OverlayHandle.getBounds()` can report real geometry.
    pub(crate) bounds: Arc<Mutex<Option<OverlayBounds>>>,
}

#[doc(hidden)]
#[derive(Default)]
pub struct Overlay {
    pub(crate) model: Option<ModelSelector>,
    pub(crate) thinking: Option<ThinkingSelector>,
    pub(crate) tree: Option<TreeSelector>,
    /// `/scoped-models`: the session-only enable/disable list (upstream
    /// `ScopedModelsSelectorComponent`).
    pub(crate) scoped_models: Option<ScopedModelsSelector>,
    /// `/settings`: the interactive settings menu (upstream
    /// `SettingsSelectorComponent`).
    pub(crate) settings: Option<SettingsMenu>,
    /// `/fork`: the history user-message picker (upstream
    /// `UserMessageSelectorComponent`).
    pub(crate) fork: Option<ForkSelector>,
    /// `/sessions`: the open-tab + persisted-session picker.
    pub(crate) sessions: Option<SessionsSelector>,
    /// `/trust`: the project-trust decision selector (upstream
    /// `TrustSelectorComponent`).
    pub(crate) trust: Option<TrustSelector>,
    /// `/import`: the replace-session confirmation (upstream
    /// `showExtensionConfirm` in `handleImportCommand`).
    pub(crate) confirm: Option<(ConfirmDialog, PendingConfirm)>,
    /// `/login` + `/logout`: the OAuth provider selector (upstream
    /// `OAuthSelectorComponent`).
    pub(crate) auth: Option<AuthSelector>,
    /// `/login`: the auth-type selector (upstream
    /// `showLoginAuthTypeSelector`) — the stage before the provider list.
    pub(crate) auth_type: Option<crate::command_dialogs::AuthTypeSelector>,
    /// `/tree` label editor (upstream `LabelInput`).
    pub(crate) tree_label: Option<TreeLabelEditor>,
    /// `alt+o`: the tool-output pager over the most recent finished tool
    /// call. A TUI-native surface (no plugin owns it): the transcript block
    /// is the source, and the pager exists so a 300-line bash output does not
    /// force Ctrl+O's expand-everything.
    pub(crate) tool_output: Option<crate::tool_output::ToolOutputOverlay>,
    /// The ONE generic slot for externally supplied (extension) overlays —
    /// upstream `ctx.ui.custom`'s focused component. Additive: the typed
    /// selector fields above are untouched and keep their paint/key priority.
    /// See [`ExternalOverlay`] for the invariants it keeps (single settlement
    /// funnel, bounded queue, dialog TTL deadline, `take_dialog_and_promote`
    /// style promotion).
    pub(crate) external: ExternalOverlaySlot,
}

/// What the `/import` confirmation executes on Yes (upstream
/// `handleImportCommand` proceeds to `importFromJsonl`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingConfirm {
    ImportSession { path: String },
}

/// The `/scoped-models` overlay state (upstream
/// `scoped-models-selector.ts`): every registry model with a session-only
/// enabled flag; the enabled order drives model cycling.
/// The `/scoped-models` overlay (upstream `ScopedModelsSelectorComponent`);
/// public so the in-selector live-refresh seam is render-testable from
/// `tests/`.
pub struct ScopedModelsSelector {
    pub(crate) state: Mutex<ScopedModelsState>,
}

/// Live catalog-refresh status line of the `/scoped-models` overlay
/// (upstream `ModelsConfig.refreshStatus` + `setRefreshStatus`,
/// scoped-models-selector.ts:96/190).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedModelsRefreshKind {
    /// The initial "Refreshing model catalogs…" placeholder (muted).
    Pending,
    /// Success (success color, `scoped-models-selector.ts:191`).
    Success,
    /// Per-provider failure or the 15 s timeout (warning color).
    Warning,
}

pub(crate) struct ScopedModelsState {
    /// Every `(provider, id)` ref the registry can serve, in registry order.
    pub(crate) all_refs: Vec<String>,
    /// `provider/id` → display name, for the `(name)` suffix.
    pub(crate) names: std::collections::BTreeMap<String, String>,
    /// The session-only enabled set (`None` = all enabled).
    pub(crate) enabled: crate::slash::EnabledModels,
    /// Highlighted row (an index into the filtered display order).
    pub(crate) selected: usize,
    /// Type-to-filter query (upstream `searchInput.getValue()`; the filtered
    /// list is what Enter/toggle and enable-all/clear-all operate on).
    pub(crate) query: String,
    /// Live refresh status: the message plus its color kind (upstream
    /// `refreshStatusText`).
    pub(crate) refresh_status: Option<(String, ScopedModelsRefreshKind)>,
}

/// What selecting a `/sessions` row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionPickTarget {
    /// `+ New session`: start a fresh session (and tab).
    New,
    /// Switch to an already-open tab.
    Tab(String),
    /// Attach a persisted session (not open as a tab yet).
    Session(String),
}

/// One row of the `/sessions` selector.
pub(crate) struct SessionPickRow {
    pub(crate) target: SessionPickTarget,
    pub(crate) label: String,
    pub(crate) detail: String,
    /// The active tab's row (`✓` marker).
    pub(crate) current: bool,
    /// The session carries a user-set name (upstream `nameFilter` "named").
    /// Open tabs and the `+ New session` row are always treated as named.
    pub(crate) named: bool,
}

/// The `/sessions` selector (bare command): `+ New session` first, then the
/// open tabs (the active one marked), then the cwd's persisted sessions not
/// already open. Purely a list over the tab model; Enter switches through the
/// same session-attach machinery `/resume` uses.
pub(crate) struct SessionsSelector {
    pub(crate) rows: Vec<SessionPickRow>,
    /// Indices into `rows` after the query/named filter and the sort mode.
    pub(crate) visible: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) query: String,
    /// `app.session.toggle*` display state.
    pub(crate) view: SessionsViewOptions,
    /// Pending delete confirmation (upstream `confirmingDeletePath`).
    pub(crate) confirm_delete: Option<std::path::PathBuf>,
    /// Active rename input (upstream `mode == "rename"`).
    pub(crate) rename: Option<crate::session_pick::RenameState>,
    /// Transient in-selector status line + whether it is an error (upstream
    /// `header.setStatusMessage`).
    pub(crate) status: Option<(String, bool)>,
}

/// What an `Event::Paste` does given the overlay state (upstream routes
/// paste through the focused component, `packages/tui/src/terminal.ts`):
/// while ANY overlay (extension dialog OR model/thinking selector) owns the
/// focus the paste must not leak into the hidden main editor, where it would
/// silently land in the next submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteRoute {
    /// A buffer dialog (input/editor) is open: paste into its buffer.
    DialogBuffer,
    /// A non-buffer dialog (select/confirm), a selector, or an externally
    /// supplied component is open: consume the paste. The external overlay's
    /// focused component receives keys through its own `handleInput`; a paste
    /// chunk is delivered there by [`external_overlay_paste_route`].
    Swallowed,
    /// No overlay is open: paste into the main editor.
    Editor,
}

/// Delivery of one `Event::Paste` while the generic external-overlay slot owns
/// the focus. Upstream hands the paste to the focused component in the same
/// bracketed-paste form its other input arrives in, so the component sees one
/// `handleInput` chunk; the main editor is never touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalPasteRoute {
    /// Deliver this chunk to the component as its next `handleInput`.
    Component(String),
    /// No external overlay is open.
    None,
}

/// Cached subscription-billing flag for the footer's current model provider
/// (upstream `isUsingSubscription`, model-runtime.ts:540-542). The auth file
/// is read and JSON-parsed only when this metadata stamp changes.
#[derive(Default)]
pub(crate) struct FooterSubscriptionCache {
    pub(crate) provider: String,
    pub(crate) auth_path: std::path::PathBuf,
    /// `None` = the file could not be stat'ed (missing/unreadable); the inner
    /// pair is (modified time, length). Both move on a credential write.
    pub(crate) stamp: Option<(Option<std::time::SystemTime>, u64)>,
    pub(crate) is_subscription: bool,
    pub(crate) valid: bool,
}
