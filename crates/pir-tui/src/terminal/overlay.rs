//! Overlay/selector layer extracted from `terminal.rs`.
//!
//! Holds the external (extension-supplied) overlay slot, the model/thinking
//! selectors, the session selector, and the pure paste-routing decisions. The
//! parent module re-exports the public surface, so every existing
//! `terminal::...` path is unchanged.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
    component: Mutex<Option<Arc<dyn OverlayComponent>>>,
    /// Last rendered lines plus the width they were rendered at. Painting
    /// reads this cache; the tick refreshes it.
    lines: Mutex<Vec<String>>,
    /// Width `lines` was rendered at; `None` = never rendered.
    rendered_width: Mutex<Option<usize>>,
    /// A repaint was requested (component `tui.requestRender()`, a key, or a
    /// resize) since the last refresh.
    repaint: Arc<AtomicBool>,
    /// Upstream `OverlayHandle.setHidden`: a hidden overlay paints nothing
    /// and releases the keyboard/paste focus to the editor while it stays
    /// admitted (the `done` waiter and the deadline keep running).
    hidden: Arc<AtomicBool>,
    /// Absolute deadline: the request-level `timeout`, else the runtime's
    /// global dialog TTL. The overlay is dismissed when it passes.
    deadline: Instant,
    /// Floating placement (`ctx.ui.custom(..., { overlay: true })`). `None`
    /// keeps the default editor-slot path: the component paints full width in
    /// the dock's editor slot.
    options: Option<OverlayOptions>,
    /// Most recent terminal-relative rectangle (upstream
    /// `OverlayHandle.getBounds` via `entry.bounds`). Shared with the JS
    /// bridge component so each render request reports the last geometry.
    bounds: Arc<Mutex<Option<OverlayBounds>>>,
    /// Native `getBounds()` echo: the extension runtime that admitted this
    /// component through `UiService::custom`. Every floating rectangle is
    /// published to the [`pir_core::extensions::NativeOverlayHandle`] bound to
    /// [`Self::id`]; hiding clears the published rectangle and
    /// [`Self::dispose`] clears it once more before dropping the sender, so a
    /// hidden or settled overlay reports no geometry. `None` for the JS face
    /// (its bounds ride the render request) and for editor-slot components
    /// (they have no rectangle).
    native_bounds: Mutex<Option<Arc<ExtensionHandle>>>,
    /// Upstream `ctx.ui.custom(..., { blocked: {kind, message} })` (#11471):
    /// while this INLINE component is the visible external overlay, pi reports
    /// itself blocked on the user through OSC 7501. `None` (the default, and
    /// the only value a floating overlay can have) reports nothing.
    pub(super) blocked: Option<BlockedStatus>,
}

impl ExternalOverlay {
    /// Build one overlay entry. `deadline` is the absolute dismissal instant
    /// (already clamped by the caller).
    pub fn new(
        id: u64,
        key: impl Into<String>,
        component: Arc<dyn OverlayComponent>,
        deadline: Instant,
    ) -> Self {
        Self::with_bounds_cell(id, key, component, deadline, Arc::new(Mutex::new(None)))
    }

    /// [`ExternalOverlay::new`] over a caller-owned bounds cell (the JS bridge
    /// shares it to report `getBounds()`).
    pub(super) fn with_bounds_cell(
        id: u64,
        key: impl Into<String>,
        component: Arc<dyn OverlayComponent>,
        deadline: Instant,
        bounds: Arc<Mutex<Option<OverlayBounds>>>,
    ) -> Self {
        Self {
            id,
            key: key.into(),
            component: Mutex::new(Some(component)),
            lines: Mutex::new(Vec::new()),
            rendered_width: Mutex::new(None),
            repaint: Arc::new(AtomicBool::new(true)),
            hidden: Arc::new(AtomicBool::new(false)),
            deadline,
            options: None,
            bounds,
            native_bounds: Mutex::new(None),
            blocked: None,
        }
    }

    /// Make this component report pi as blocked on the user while it owns the
    /// focus (upstream `ctx.ui.custom`'s `blocked` option).
    ///
    /// v1.5.2 semantics (#11471 + the overlay follow-up): an INLINE component
    /// joins the dialog stack with its status, and a FLOATING overlay reports
    /// under its own source. Both keep reporting while `setHidden()` hides
    /// them — a hidden overlay still waits for the user — and stop when the
    /// interaction ends.
    pub fn with_blocked(mut self, blocked: Option<BlockedStatus>) -> Self {
        self.blocked = blocked;
        self
    }

    /// Make this a floating overlay placed by `options` (upstream
    /// `showOverlay(component, options)`). Without it the overlay keeps the
    /// full-width editor slot.
    pub fn with_position(mut self, options: OverlayOptions) -> Self {
        self.options = Some(options);
        self
    }

    /// The blocked status this overlay reports, for
    /// `tests/terminal_overlay_frame.rs` to assert that `setHidden()` keeps it
    /// (v1.5.2: a hidden overlay still waits for the user, so the terminal must
    /// still see `blocked`). Not part of the supported surface.
    #[doc(hidden)]
    pub fn blocked_status(&self) -> Option<&BlockedStatus> {
        self.blocked.as_ref()
    }

    /// Attach the native `getBounds()` echo for a component opened through
    /// the native [`UiService::custom`](pir_core::plugins::plugin::services::UiService::custom)
    /// face. The UI service binds its [`pir_core::extensions::NativeOverlayHandle`]
    /// to this overlay's dialog id and the same runtime handle, so every
    /// rectangle [`Self::update_bounds`] computes is published there and
    /// `get_bounds()` reports the real terminal geometry instead of `None`.
    /// Hiding or closing clears the echo, so a non-painting overlay reports
    /// no geometry.
    ///
    /// A JS-face component does not need this: its bounds travel inside every
    /// render request ([`JsOverlayComponent`]).
    pub fn with_native_bounds(self, extensions: Arc<ExtensionHandle>) -> Self {
        *self
            .native_bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(extensions);
        self
    }

    /// Publish `bounds` to the native handle bound to [`Self::id`], when this
    /// overlay was opened for one. A component that is not floating (no
    /// `overlay: true`) publishes nothing: [`Self::update_bounds`] returns
    /// before reaching here.
    fn publish_native_bounds(&self, bounds: OverlayBounds) {
        let extensions = self
            .native_bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(extensions) = extensions else {
            return;
        };
        // `false` means the native caller already dropped its handle (a
        // cancelled or timed-out request): the geometry has no reader and
        // must not be treated as an error.
        extensions.publish_native_overlay_bounds(
            self.id,
            NativeOverlayBounds {
                row: bounds.row,
                col: bounds.col,
                width: bounds.width,
                height: bounds.height,
            },
        );
    }

    /// Clear the native `getBounds()` rectangle bound to [`Self::id`], when
    /// this overlay was opened for one. The binding itself stays live, so the
    /// first visible frame after [`Self::set_hidden`]`(false)` publishes the
    /// current rectangle again. No-op for the JS face (its bounds ride the
    /// render request) and for editor-slot components (they have none).
    fn clear_native_bounds(&self) {
        let extensions = self
            .native_bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(extensions) = extensions else {
            return;
        };
        // `false` = no live handle behind the id (already settled); the same
        // benign no-reader case `publish_native_bounds` tolerates.
        extensions.clear_native_overlay_bounds(self.id);
    }

    /// Whether the overlay floats over the frame instead of occupying the
    /// editor slot.
    pub fn is_floating(&self) -> bool {
        self.options.is_some()
    }

    /// Whether the overlay captures keyboard/paste focus (upstream
    /// `OverlayOptions.nonCapturing`).
    pub fn captures_focus(&self) -> bool {
        !self
            .options
            .as_ref()
            .is_some_and(|options| options.non_capturing)
    }

    /// Whether this overlay currently owns focus: visible and capturing.
    pub fn owns_focus(&self) -> bool {
        !self.is_hidden() && self.captures_focus()
    }

    /// The most recently rendered bounds (upstream
    /// `OverlayHandle.getBounds`), `None` before the first floating render.
    pub fn bounds(&self) -> Option<OverlayBounds> {
        *self
            .bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Width the component should render at for `term_width`: the floating
    /// width when positioned, else the full editor-slot width.
    pub fn render_width(&self, term_width: usize) -> usize {
        self.options
            .as_ref()
            .map(|options| options.render_width(term_width))
            .unwrap_or(term_width)
    }

    /// Refresh the cached frame for the current terminal size and recompute
    /// the floating bounds. Returns whether the painted bytes changed.
    pub fn refresh_for_terminal(
        &self,
        term_width: usize,
        term_height: usize,
        theme: Option<&ThemeSnapshot>,
    ) -> bool {
        let width = self.render_width(term_width);
        let mut changed = false;
        if self.needs_render(width) {
            let previous = self.lines();
            self.refresh(width, theme);
            if let Some(options) = &self.options {
                if let Some(max_height) = options.max_height(term_height) {
                    let mut lines = self
                        .lines
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    lines.truncate(max_height);
                }
            }
            changed = self.lines() != previous;
        }
        let previous_bounds = self.bounds();
        self.update_bounds(term_width, term_height);
        // The JS face receives the geometry with its NEXT render request, so a
        // moved rectangle schedules one more round trip. The follow-up render
        // recomputes the same bounds and stops the chain.
        if self.bounds() != previous_bounds {
            self.mark_dirty();
        }
        changed
    }

    /// Recompute and store the terminal-relative rectangle from the cached
    /// frame height. Cheap on a steady frame (one mutex + length).
    ///
    /// A changed rectangle is also the native `getBounds()` update point: it
    /// is published to the runtime handle when this overlay came from
    /// [`UiService::custom`](pir_core::plugins::plugin::services::UiService::custom).
    /// Publishing only on change keeps a steady frame at one mutex + one
    /// length read.
    pub fn update_bounds(&self, term_width: usize, term_height: usize) {
        let Some(options) = &self.options else {
            return;
        };
        let height = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let bounds = options.layout(term_width, term_height, height);
        let previous = {
            let mut cell = self
                .bounds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = *cell;
            *cell = Some(bounds);
            previous
        };
        // Hidden overlays publish nothing (upstream clears `entry.bounds`
        // while hidden; the first visible frame reports geometry again).
        if previous != Some(bounds) && !self.is_hidden() {
            self.publish_native_bounds(bounds);
        }
    }

    /// `OverlayHandle.setHidden` / `hide` / `focus` / `unfocus` (upstream
    /// tui.ts:309-321): hide or show this overlay. A hidden overlay keeps its
    /// slot (so `done()` still settles it) but stops painting and releasing
    /// focus, exactly like upstream's non-capturing hidden entry.
    ///
    /// Hiding clears BOTH rectangles — this entry's own geometry and the
    /// native `getBounds()` cell written by
    /// [`ExtensionHandle::publish_native_overlay_bounds`] — so a native
    /// caller observes `None` while the overlay paints nothing. The first
    /// visible frame after showing republishes geometry for the current size.
    pub fn set_hidden(&self, hidden: bool) {
        self.hidden.store(hidden, Ordering::SeqCst);
        if hidden {
            // Upstream clears `entry.bounds` while an overlay is hidden; the
            // first frame after showing reports real geometry again.
            *self
                .bounds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.clear_native_bounds();
        }
        self.mark_dirty();
    }

    /// Whether the overlay is temporarily/permanently hidden.
    pub fn is_hidden(&self) -> bool {
        self.hidden.load(Ordering::SeqCst)
    }

    /// The flag a component's `tui.requestRender()` hook should set.
    pub fn repaint_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.repaint)
    }

    /// Ask for a repaint (a key was delivered, the width moved, or the
    /// component requested one).
    pub fn mark_dirty(&self) {
        self.repaint.store(true, Ordering::SeqCst);
    }

    /// Whether the cached frame must be rebuilt for `width`.
    pub fn needs_render(&self, width: usize) -> bool {
        // Both operands are evaluated on purpose: the flag must be consumed
        // even when the width already forced a re-render, or a component that
        // calls `requestRender()` during its own render would re-render on
        // every frame.
        let requested = self.repaint.swap(false, Ordering::SeqCst);
        let width_moved = *self
            .rendered_width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            != Some(width);
        width_moved || requested
    }

    /// The component, when it has not been disposed.
    pub fn component(&self) -> Option<Arc<dyn OverlayComponent>> {
        self.component
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Rebuild the cached frame at `width` (called from the tick, never from
    /// the dock's render path). A panicking component is isolated: the last
    /// good frame is kept, or one honest error row when it never rendered.
    pub fn refresh(&self, width: usize, theme: Option<&ThemeSnapshot>) {
        // Clear the request BEFORE the render: a `requestRender()` issued from
        // inside the component's own render then survives into the next tick
        // instead of being swallowed by this call.
        self.repaint.store(false, Ordering::SeqCst);
        let Some(component) = self.component() else {
            return;
        };
        let context = FactoryRenderContext {
            width,
            theme,
            footer_data: None,
            request_render: None,
        };
        let rendered = catch_contained(|| component.render(&context));
        let mut lines = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match rendered {
            Ok(next) => *lines = next,
            Err(_) => {
                if lines.is_empty() {
                    lines.push("Custom component failed to render (Ctrl+C to dismiss)".to_string());
                }
            }
        }
        *self
            .rendered_width
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(width);
    }

    /// The last rendered frame (the dock's paint source).
    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Deliver one canonical terminal input chunk to the component.
    pub fn handle_input(&self, data: &str) {
        if let Some(component) = self.component() {
            let _ = catch_contained(|| component.handle_input(data));
        }
        self.mark_dirty();
    }

    /// Whether the request deadline passed (dismissal sweep).
    pub fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// Dispose the component exactly once. Every settlement path calls this
    /// (submit, Esc, deadline, queue overflow, session switch), so a
    /// component's `dispose()` can never leak.
    ///
    /// This is also the close point of the native `getBounds()` echo: the
    /// published rectangle is cleared (a closed overlay has no geometry) and
    /// the runtime handle is dropped before the component is released, so no
    /// later bounds update from a stale entry can reach the native caller's
    /// handle.
    pub fn dispose(&self) {
        self.clear_native_bounds();
        *self
            .native_bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let component = self
            .component
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(component) = component {
            let _ = catch_contained(|| component.dispose());
        }
    }
}

/// The generic slot + bounded FIFO behind it for externally supplied
/// overlays. One instance lives in [`Overlay`]; admission and promotion follow
/// the dialog rules (see [`ExternalOverlay`]).
#[derive(Default)]
pub struct ExternalOverlaySlot {
    visible: Option<Arc<ExternalOverlay>>,
    queue: VecDeque<Arc<ExternalOverlay>>,
}

impl ExternalOverlaySlot {
    /// Whether an external overlay owns the focus.
    pub fn is_open(&self) -> bool {
        self.visible.is_some()
    }

    /// The visible overlay, when any.
    pub fn visible(&self) -> Option<&Arc<ExternalOverlay>> {
        self.visible.as_ref()
    }

    /// Number of overlays waiting behind the visible one.
    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }

    /// Admit one overlay: install it when the slot is free, otherwise queue it
    /// behind the visible one while the queue is under [`MAX_QUEUED_DIALOGS`].
    /// Expired queued entries are swept first, exactly like [`admit_dialog`].
    /// `Err` returns the overlay for the caller's cancel reply.
    ///
    /// A typed `ctx.ui.select` dialog needs no `blocked` flag here: it lives
    /// in its own slot and already wins both paint (`dock` skips the selector
    /// slot while a dialog is open) and key order (`handle_key` step 0), so an
    /// external overlay admitted behind it simply becomes interactive when the
    /// dialog settles — the same rule the typed selectors follow.
    pub fn admit(
        &mut self,
        overlay: Arc<ExternalOverlay>,
        now: Instant,
    ) -> Result<bool, Arc<ExternalOverlay>> {
        self.queue.retain(|queued| !queued.expired(now));
        if self.visible.is_none() {
            self.visible = Some(overlay);
            return Ok(true);
        }
        if self.queue.len() >= MAX_QUEUED_DIALOGS {
            return Err(overlay);
        }
        self.queue.push_back(overlay);
        Ok(false)
    }

    /// The single settlement funnel: take the visible overlay — when
    /// `predicate` accepts it — and promote the queue head under the SAME
    /// lock, mirroring [`take_dialog_and_promote`]. Callers route the reply
    /// after this returns (routing takes other locks).
    pub fn settle(
        &mut self,
        predicate: impl FnOnce(&ExternalOverlay) -> bool,
    ) -> Option<Arc<ExternalOverlay>> {
        let visible = self.visible.as_ref()?;
        if !predicate(visible) {
            return None;
        }
        let taken = self.visible.take();
        self.visible = self.queue.pop_front();
        taken
    }

    /// Settle the visible overlay when its component key matches (the JS
    /// face's completion event is keyed by component, not by dialog id).
    pub fn settle_key(&mut self, key: &str) -> Option<Arc<ExternalOverlay>> {
        if self
            .visible
            .as_ref()
            .is_some_and(|overlay| overlay.key == key)
        {
            return self.settle(|_| true);
        }
        // A queued overlay can also complete before it surfaces (a component
        // that finishes on its own); it is removed from the queue and answered
        // exactly like the visible one, so its caller never waits for a
        // promotion it no longer needs.
        let index = self.queue.iter().position(|overlay| overlay.key == key)?;
        self.queue.remove(index)
    }

    /// Drop the visible overlay when it expired, promoting the queue head.
    /// Returns the dismissed entry for its cancel reply.
    pub fn sweep_expired(&mut self, now: Instant) -> Option<Arc<ExternalOverlay>> {
        self.queue.retain(|queued| !queued.expired(now));
        self.settle(|overlay| overlay.expired(now))
    }

    /// Every live entry (visible first), for session switches: the caller
    /// routes a cancel reply and disposes each.
    pub fn clear(&mut self) -> Vec<Arc<ExternalOverlay>> {
        let mut entries: Vec<Arc<ExternalOverlay>> = self.visible.take().into_iter().collect();
        entries.extend(std::mem::take(&mut self.queue));
        entries
    }

    /// Find a live entry by component key (repaint events from the JS face).
    pub fn find_key(&self, key: &str) -> Option<&Arc<ExternalOverlay>> {
        self.visible
            .as_ref()
            .filter(|overlay| overlay.key == key)
            .or_else(|| self.queue.iter().find(|overlay| overlay.key == key))
    }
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

/// Route one key to the visible external overlay (pure; `handle_overlay_key`
/// calls exactly this before the selector arms, so the external slot is part
/// of the ONE overlay key path).
///
/// Every key is forwarded to the component as the canonical terminal chunk
/// upstream's focused component receives — Esc included, because components
/// legitimately use it for "go back". Ctrl+C is the host's guaranteed way out
/// (the `tui.select.cancel` chord every dialog already honors), and the
/// request deadline bounds a component that never finishes.
pub fn external_overlay_key_route(
    slot: &ExternalOverlaySlot,
    key: &KeyEvent,
) -> Option<ExternalOverlayKey> {
    let overlay = slot.visible()?;
    // Upstream `OverlayHandle.setHidden`: a hidden overlay releases the
    // keyboard to the editor (it is not focused). `nonCapturing` overlays
    // (floating panels that only paint) release it too.
    if !overlay.owns_focus() {
        return None;
    }
    if matches!(key.code, KeyCode::Char('c')) && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Some(ExternalOverlayKey::Dismiss);
    }
    match crate::terminal_input::key_event_data(key) {
        Some(data) => Some(ExternalOverlayKey::Input(data)),
        None => Some(ExternalOverlayKey::Consumed),
    }
}

/// Load a native custom-overlay component published by the worker's plugin
/// host, when one is waiting for dialog `id`.
pub(super) fn native_overlay_component(app: &App, id: u64) -> Option<Arc<dyn OverlayComponent>> {
    let service = app
        .native_renderers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    service.take_overlay_component(id)
}

/// Test seam: perform the ONE host-side binding the native `UiService::custom`
/// path does (`NativeOverlayHandle::bind`, called by `start_custom_overlay`
/// after allocating the dialog id).
///
/// `bind` is crate-private in `extensions` by design — hosts go through the
/// UI service. The integration suite cannot reach it, so this re-exports
/// exactly that call for the TUI-side `getBounds()` tests, where the binding
/// is the precondition, not the behavior under test (the native host suite
/// owns the UI-service half).
#[doc(hidden)]
pub fn bind_native_overlay_handle(
    handle: &NativeOverlayHandle,
    id: u64,
    extensions: &ExtensionHandle,
) {
    handle.bind(id, extensions);
}

/// Absolute dismissal instant for one external overlay: the request's own
/// `timeout` (ms) when it carried a positive one, else the runtime's global
/// dialog TTL — the same two bounds every typed dialog obeys, so a custom
/// overlay can never outlive the waiter behind it. The clamp keeps an absurd
/// JS timeout from panicking `Instant + Duration`.
pub(super) fn external_overlay_deadline(options: &serde_json::Value, now: Instant) -> Instant {
    options
        .get("timeout")
        .and_then(serde_json::Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| now + Duration::from_millis(ms.min(u32::MAX as f64) as u64))
        .unwrap_or(now + pir_core::extensions::runtime::DIALOG_TIMEOUT)
}

/// `ctx.ui.custom`'s `{blocked: {kind, message}}` option (upstream #11471).
/// Only the three spec kinds are honored; an unknown kind degrades to
/// `question` rather than dropping the report, and an empty message still
/// reports the state (the spec allows a missing message).
///
/// Public under `#[doc(hidden)]` so `tests/terminal_overlay_frame.rs` can
/// assert the mapping; not part of the supported surface.
#[doc(hidden)]
pub fn custom_overlay_blocked(options: &serde_json::Value) -> Option<BlockedStatus> {
    let blocked = options.get("blocked")?.as_object()?;
    let kind = match blocked.get("kind").and_then(serde_json::Value::as_str) {
        Some("permission") => ProgramStatusKind::Permission,
        Some("auth") => ProgramStatusKind::Auth,
        _ => ProgramStatusKind::Question,
    };
    let message = blocked
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some(BlockedStatus { kind, message })
}

/// The JS face's [`OverlayComponent`]: the factory-produced component stays in
/// the prelude and every render/input call rides the existing
/// `__pir_callRenderer` mailbox bridge (`CUSTOM_OVERLAY_RENDER_KIND`).
///
/// This is the SAME bridge the widget/footer/header factories use: bounded by
/// [`CUSTOM_OVERLAY_CALL_TIMEOUT`], run under the renderer UI guard, and
/// degrading to an `Err` the overlay surfaces as one honest error row.
pub(super) struct JsOverlayComponent {
    /// The per-overlay token allocated by the prelude (the `customOverlays`
    /// registry key).
    pub(super) key: String,
    pub(super) extensions: Arc<ExtensionHandle>,
    /// Last floating rectangle, mirrored into every render request so the
    /// prelude's `OverlayHandle.getBounds()` can report real geometry.
    pub(super) bounds: Arc<Mutex<Option<OverlayBounds>>>,
}

impl JsOverlayComponent {
    fn call(
        &self,
        payload: serde_json::Value,
        width: Option<usize>,
    ) -> anyhow::Result<RendererOutcome> {
        let mut options = serde_json::Map::new();
        if let Some(width) = width {
            options.insert("width".to_string(), serde_json::json!(width));
        }
        if let Some(bounds) = *self
            .bounds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            options.insert("bounds".to_string(), bounds.to_json());
        }
        let request = serde_json::json!({
            "kind": pir_core::plugins::plugin::services::CUSTOM_OVERLAY_RENDER_KIND,
            "key": self.key,
            "payload": payload,
            "options": serde_json::Value::Object(options),
        });
        self.extensions
            .invoke_renderer_sync(&request, CUSTOM_OVERLAY_CALL_TIMEOUT)
    }
}

impl OverlayComponent for JsOverlayComponent {
    fn render(&self, context: &FactoryRenderContext<'_>) -> Vec<String> {
        match self.call(serde_json::json!({ "op": "render" }), Some(context.width)) {
            Ok(outcome) => outcome.lines.unwrap_or_default(),
            Err(error) => vec![format!(
                "Custom component failed to render: {error} (Ctrl+C to dismiss)"
            )],
        }
    }

    fn handle_input(&self, data: &str) {
        self.call(serde_json::json!({ "op": "input", "data": data }), None)
            .ok();
    }

    fn dispose(&self) {
        let _ = self.call(serde_json::json!({ "op": "dispose" }), None);
    }
}

#[doc(hidden)]
#[derive(Default)]
pub struct Overlay {
    pub(super) model: Option<ModelSelector>,
    pub(super) thinking: Option<ThinkingSelector>,
    pub(super) tree: Option<TreeSelector>,
    /// `/scoped-models`: the session-only enable/disable list (upstream
    /// `ScopedModelsSelectorComponent`).
    pub(super) scoped_models: Option<ScopedModelsSelector>,
    /// `/settings`: the interactive settings menu (upstream
    /// `SettingsSelectorComponent`).
    pub(super) settings: Option<SettingsMenu>,
    /// `/fork`: the history user-message picker (upstream
    /// `UserMessageSelectorComponent`).
    pub(super) fork: Option<ForkSelector>,
    /// `/sessions`: the open-tab + persisted-session picker.
    pub(super) sessions: Option<SessionsSelector>,
    /// `/trust`: the project-trust decision selector (upstream
    /// `TrustSelectorComponent`).
    pub(super) trust: Option<TrustSelector>,
    /// `/import`: the replace-session confirmation (upstream
    /// `showExtensionConfirm` in `handleImportCommand`).
    pub(super) confirm: Option<(ConfirmDialog, PendingConfirm)>,
    /// `/login` + `/logout`: the OAuth provider selector (upstream
    /// `OAuthSelectorComponent`).
    pub(super) auth: Option<AuthSelector>,
    /// `/login`: the auth-type selector (upstream
    /// `showLoginAuthTypeSelector`) — the stage before the provider list.
    pub(super) auth_type: Option<crate::command_dialogs::AuthTypeSelector>,
    /// `/tree` label editor (upstream `LabelInput`).
    pub(super) tree_label: Option<TreeLabelEditor>,
    /// The ONE generic slot for externally supplied (extension) overlays —
    /// upstream `ctx.ui.custom`'s focused component. Additive: the typed
    /// selector fields above are untouched and keep their paint/key priority.
    /// See [`ExternalOverlay`] for the invariants it keeps (single settlement
    /// funnel, bounded queue, dialog TTL deadline, `take_dialog_and_promote`
    /// style promotion).
    pub(super) external: ExternalOverlaySlot,
}

/// What the `/import` confirmation executes on Yes (upstream
/// `handleImportCommand` proceeds to `importFromJsonl`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingConfirm {
    ImportSession { path: String },
}

impl Overlay {
    /// Whether ANY selector overlay is open (owns the focus; keys and pastes
    /// route to it instead of the main editor). Public so the external-overlay
    /// tests can pin that a custom overlay takes the focus like any selector.
    #[doc(hidden)]
    pub fn any_open(&self) -> bool {
        self.model.is_some()
            || self.thinking.is_some()
            || self.tree.is_some()
            || self.scoped_models.is_some()
            || self.settings.is_some()
            || self.fork.is_some()
            || self.sessions.is_some()
            || self.trust.is_some()
            || self.confirm.is_some()
            || self.auth.is_some()
            || self.auth_type.is_some()
            || self.tree_label.is_some()
            || self
                .external
                .visible()
                .is_some_and(|overlay| overlay.owns_focus())
    }

    /// The generic external-overlay slot (test seam and the tick's accessor).
    #[doc(hidden)]
    pub fn external(&self) -> &ExternalOverlaySlot {
        &self.external
    }

    /// Mutable access to the generic external-overlay slot.
    #[doc(hidden)]
    pub fn external_mut(&mut self) -> &mut ExternalOverlaySlot {
        &mut self.external
    }
}

/// The `/scoped-models` overlay state (upstream
/// `scoped-models-selector.ts`): every registry model with a session-only
/// enabled flag; the enabled order drives model cycling.
/// The `/scoped-models` overlay (upstream `ScopedModelsSelectorComponent`);
/// public so the in-selector live-refresh seam is render-testable from
/// `tests/`.
pub struct ScopedModelsSelector {
    state: Mutex<ScopedModelsState>,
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

struct ScopedModelsState {
    /// Every `(provider, id)` ref the registry can serve, in registry order.
    all_refs: Vec<String>,
    /// `provider/id` → display name, for the `(name)` suffix.
    names: std::collections::BTreeMap<String, String>,
    /// The session-only enabled set (`None` = all enabled).
    enabled: crate::slash::EnabledModels,
    /// Highlighted row (an index into the filtered display order).
    selected: usize,
    /// Type-to-filter query (upstream `searchInput.getValue()`; the filtered
    /// list is what Enter/toggle and enable-all/clear-all operate on).
    query: String,
    /// Live refresh status: the message plus its color kind (upstream
    /// `refreshStatusText`).
    refresh_status: Option<(String, ScopedModelsRefreshKind)>,
}

/// The selector's enabled-first display order narrowed by the query
/// (upstream `getSortedIds` + `refresh`'s `fuzzyFilter` over the model search
/// text). pir's catalog is `provider/id` refs, so the ref is the search text;
/// it contains both the provider and the model id.
fn scoped_visible_ids(state: &ScopedModelsState) -> Vec<String> {
    let order = state.enabled.sorted_ids(&state.all_refs);
    if state.query.trim().is_empty() {
        return order;
    }
    crate::fuzzy::fuzzy_filter(&order, &state.query, String::as_str)
}

/// Clamp the highlight into the current filtered list (upstream
/// `selectedIndex = Math.min(selectedIndex, max(0, filtered.length - 1))`).
fn clamp_scoped_selection(state: &mut ScopedModelsState) {
    let len = scoped_visible_ids(state).len();
    state.selected = state.selected.min(len.saturating_sub(1));
}

impl ScopedModelsSelector {
    /// `pairs`: the cached `(provider, id)` catalog; `enabled`: the
    /// session-only enabled set.
    pub fn new(pairs: &[(String, String)], enabled: crate::slash::EnabledModels) -> Self {
        Self::new_with_names(pairs, &std::collections::BTreeMap::new(), enabled)
    }

    /// [`Self::new`] with `provider/id` → display-name entries.
    pub fn new_with_names(
        pairs: &[(String, String)],
        names: &std::collections::BTreeMap<String, String>,
        enabled: crate::slash::EnabledModels,
    ) -> Self {
        Self {
            state: Mutex::new(ScopedModelsState {
                all_refs: pairs
                    .iter()
                    .map(|(provider, id)| format!("{provider}/{id}"))
                    .collect(),
                names: names.clone(),
                enabled,
                selected: 0,
                query: String::new(),
                refresh_status: None,
            }),
        }
    }

    /// Replace the model catalog in place (upstream `updateModels`,
    /// scoped-models-selector.ts:139-159): the highlighted row follows the
    /// same ref across the swap when it survives; the enabled set is only
    /// replaced when the caller passes one. Called while the selector is
    /// open by the live catalog refresh reply.
    pub fn update_models(
        &self,
        pairs: &[(String, String)],
        enabled: Option<crate::slash::EnabledModels>,
    ) {
        self.update_models_with_names(pairs, &std::collections::BTreeMap::new(), enabled);
    }

    /// [`Self::update_models`] with display names.
    pub fn update_models_with_names(
        &self,
        pairs: &[(String, String)],
        names: &std::collections::BTreeMap<String, String>,
        enabled: Option<crate::slash::EnabledModels>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected_ref = scoped_visible_ids(&state).get(state.selected).cloned();
        state.all_refs = pairs
            .iter()
            .map(|(provider, id)| format!("{provider}/{id}"))
            .collect();
        state.names = names.clone();
        if let Some(enabled) = enabled {
            state.enabled = enabled;
        }
        let visible = scoped_visible_ids(&state);
        state.selected = selected_ref
            .and_then(|reference| visible.iter().position(|candidate| *candidate == reference))
            .unwrap_or_else(|| state.selected.min(visible.len().saturating_sub(1)));
    }

    /// `setRefreshStatus` (upstream scoped-models-selector.ts:190-192).
    pub fn set_refresh_status(&self, message: String, kind: ScopedModelsRefreshKind) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh_status = Some((message, kind));
    }

    /// The live refresh status (test seam).
    pub fn refresh_status(&self) -> Option<(String, ScopedModelsRefreshKind)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh_status
            .clone()
    }

    /// Apply the type-to-filter query (upstream `refresh()` after the search
    /// input changes): the visible list narrows and the highlight clamps.
    pub fn set_query(&self, query: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.query = query.to_owned();
        clamp_scoped_selection(&mut state);
    }

    /// The active filter query (test seam).
    pub fn query(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query
            .clone()
    }

    /// The refs currently matching the query, in display order (test seam;
    /// upstream `filteredItems`).
    pub fn visible_refs(&self) -> Vec<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scoped_visible_ids(&state)
    }

    /// The highlighted ref in the enabled-first display order (test seam).
    pub fn selected_ref(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        scoped_visible_ids(&state).get(state.selected).cloned()
    }

    /// The catalog refs the selector serves (test seam).
    pub fn refs(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .all_refs
            .clone()
    }

    pub(super) fn move_up(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible_len = scoped_visible_ids(&state).len();
        if visible_len == 0 {
            state.selected = 0;
            return;
        }
        // Wrap to the last row (upstream `selectedIndex === 0 ? length - 1`).
        state.selected = if state.selected == 0 {
            visible_len - 1
        } else {
            state.selected - 1
        };
    }

    /// Move the highlight down one row (overlay key routing; test seam).
    pub fn move_down(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let visible_len = scoped_visible_ids(&state).len();
        if visible_len == 0 {
            state.selected = 0;
            return;
        }
        state.selected = if state.selected + 1 >= visible_len {
            0
        } else {
            state.selected + 1
        };
    }

    pub(super) fn page_up(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.selected = state.selected.saturating_sub(8);
    }

    pub(super) fn page_down(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last = scoped_visible_ids(&state).len().saturating_sub(1);
        state.selected = (state.selected + 8).min(last);
    }

    /// W11-C main-screen mouse: highlight the model on click row `row`
    /// (relative to the overlay; border/title/hint/search/blank precede the
    /// list, 12 visible rows). Consumed when the row is a catalog row.
    pub fn click_row(&self, row: usize) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        const HEADER_ROWS: usize = 5;
        const MAX_VISIBLE: usize = 12;
        let Some(offset) = row.checked_sub(HEADER_ROWS) else {
            return false;
        };
        let visible = scoped_visible_ids(&state);
        let count = visible.len();
        let start = state
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(count.saturating_sub(MAX_VISIBLE.min(count)));
        let index = start + offset;
        if index >= (start + MAX_VISIBLE).min(count) {
            return false;
        }
        state.selected = index;
        true
    }

    /// Toggle the highlighted model (upstream Enter → `toggle`); returns the
    /// enabled refs to push to the worker (empty = no scope).
    pub fn toggle_selected(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reference) = scoped_visible_ids(&state).get(state.selected).cloned() {
            let all = state.all_refs.clone();
            state.enabled.toggle(&reference, &all);
        }
        enabled_refs(&state.enabled, &state.all_refs)
    }

    /// Enable every VISIBLE model (upstream `app.models.enableAll`: with a
    /// search query only the filtered ids are targeted).
    pub(super) fn enable_all(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let all = state.all_refs.clone();
        let targets = (!state.query.trim().is_empty()).then(|| scoped_visible_ids(&state));
        state.enabled.enable_all(targets.as_deref(), &all);
        enabled_refs(&state.enabled, &all)
    }

    /// Disable every VISIBLE model (upstream `app.models.clearAll`, filtered
    /// like `enable_all` when a query is active).
    pub(super) fn clear_all(&self) -> Vec<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let all = state.all_refs.clone();
        let targets = (!state.query.trim().is_empty()).then(|| scoped_visible_ids(&state));
        state.enabled.clear_all(targets.as_deref(), &all);
        enabled_refs(&state.enabled, &all)
    }

    /// Move the highlighted ENABLED model one slot up/down in the enabled
    /// order (upstream `app.models.reorderUp`/`reorderDown`,
    /// scoped-models-selector.ts:299-319). `None` when the highlight is not
    /// an enabled model or the move would leave the list — exactly upstream's
    /// no-op arms; otherwise the new enabled refs to push to the worker.
    pub(super) fn reorder(&self, delta: isize) -> Option<Vec<String>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = scoped_visible_ids(&state).get(state.selected).cloned()?;
        // Reordering requires an explicit enabled list (`enabledIds === null`
        // is upstream's all-enabled state and is not reorderable).
        let enabled_ids = state.enabled.enabled_ids()?.to_vec();
        let current = enabled_ids.iter().position(|id| *id == selected)?;
        let new_index = current as isize + delta;
        if new_index < 0 || new_index >= enabled_ids.len() as isize {
            return None;
        }
        let mut reordered = enabled_ids;
        reordered.swap(current, new_index as usize);
        state.enabled = crate::slash::EnabledModels::explicit(reordered);
        let all = state.all_refs.clone();
        state.selected = (state.selected as isize + delta).max(0) as usize;
        clamp_scoped_selection(&mut state);
        Some(enabled_refs(&state.enabled, &all))
    }

    /// Toggle every model of the highlighted model's provider (upstream
    /// `app.models.toggleProvider`, scoped-models-selector.ts:353-368). The
    /// provider is enabled only when every one of its models is already
    /// enabled; otherwise the whole provider is enabled.
    pub(super) fn toggle_provider(&self) -> Option<Vec<String>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = scoped_visible_ids(&state).get(state.selected).cloned()?;
        let (provider, _) = selected.split_once('/')?;
        let all = state.all_refs.clone();
        let provider_ids: Vec<String> = all
            .iter()
            .filter(|reference| {
                reference
                    .split_once('/')
                    .is_some_and(|(candidate, _)| candidate == provider)
            })
            .cloned()
            .collect();
        if provider_ids.is_empty() {
            return None;
        }
        let all_enabled = provider_ids.iter().all(|id| state.enabled.is_enabled(id));
        if all_enabled {
            state.enabled.clear_all(Some(&provider_ids), &all);
        } else {
            state.enabled.enable_all(Some(&provider_ids), &all);
        }
        Some(enabled_refs(&state.enabled, &all))
    }

    /// The overlay's lines (border, hint, catalog rows, live refresh status,
    /// count, border). Public: the live-refresh render seam.
    pub fn render(&self, width: usize) -> Vec<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let order = scoped_visible_ids(&state);
        let enabled_count = order
            .iter()
            .filter(|reference| state.enabled.is_enabled(reference))
            .count();
        let count_text = if state.enabled.is_all_enabled() {
            "all enabled".to_string()
        } else {
            format!("{}/{} enabled", enabled_count, state.all_refs.len())
        };
        let mut lines = vec![
            ansi::pad_to_width("─".repeat(width.max(2)).as_str(), width),
            ansi::pad_to_width(" Model Configuration (session-only)", width),
            ansi::pad_to_width(
                " Enter toggle · ctrl+a all · ctrl+x clear · Esc close · type to filter",
                width,
            ),
            // Upstream renders a focused search input between the hint and
            // the list; pir shows the shared query buffer (filtered on every
            // keystroke).
            ansi::pad_to_width(&format!(" Search: {}", state.query), width),
            String::new(),
        ];
        const MAX_VISIBLE: usize = 12;
        if order.is_empty() {
            lines.push(ansi::pad_to_width("  No matching models", width));
        }
        let start = state
            .selected
            .saturating_sub(MAX_VISIBLE / 2)
            .min(order.len().saturating_sub(MAX_VISIBLE.min(order.len())));
        let end = (start + MAX_VISIBLE).min(order.len());
        for (index, reference) in order.iter().enumerate().skip(start).take(end - start) {
            let cursor = if index == state.selected {
                "→ "
            } else {
                "  "
            };
            let check = if state.enabled.is_enabled(reference) {
                "✓ "
            } else {
                "  "
            };
            let name = reference
                .split_once('/')
                .and_then(|(_, id)| state.names.get(reference).map(|name| (id, name)))
                .and_then(|(id, name)| crate::selector::get_distinct_model_name(id, name))
                .map(|name| format!(" ({name})"))
                .unwrap_or_default();
            lines.push(ansi::pad_to_width(
                &format!("{cursor}{check}{reference}{name}"),
                width,
            ));
        }
        if order.len() > MAX_VISIBLE {
            lines.push(ansi::pad_to_width(
                &format!("  ({}/{})", state.selected + 1, order.len()),
                width,
            ));
        }
        lines.push(String::new());
        // Live refresh status (upstream refreshStatusText, muted while the
        // refresh runs, success/warning once it settles).
        if let Some((message, kind)) = &state.refresh_status {
            let color = match kind {
                ScopedModelsRefreshKind::Pending => crate::theme::ThemeColor::Muted,
                ScopedModelsRefreshKind::Success => crate::theme::ThemeColor::Success,
                ScopedModelsRefreshKind::Warning => crate::theme::ThemeColor::Warning,
            };
            lines.push(ansi::pad_to_width(
                &crate::theme::with_theme(|theme| theme.fg(color, &format!(" {message}"))),
                width,
            ));
        }
        lines.push(ansi::pad_to_width(&format!(" {count_text}"), width));
        lines.push(ansi::pad_to_width("─".repeat(width.max(2)).as_str(), width));
        lines
    }
}

/// What selecting a `/sessions` row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SessionPickTarget {
    /// `+ New session`: start a fresh session (and tab).
    New,
    /// Switch to an already-open tab.
    Tab(String),
    /// Attach a persisted session (not open as a tab yet).
    Session(String),
}

/// One row of the `/sessions` selector.
pub(super) struct SessionPickRow {
    pub(super) target: SessionPickTarget,
    pub(super) label: String,
    pub(super) detail: String,
    /// The active tab's row (`✓` marker).
    pub(super) current: bool,
    /// The session carries a user-set name (upstream `nameFilter` "named").
    /// Open tabs and the `+ New session` row are always treated as named.
    pub(super) named: bool,
}

impl SessionPickRow {
    /// The session file behind this row (`None` for the `+ New session`
    /// action row).
    fn session_path(&self) -> Option<&str> {
        match &self.target {
            SessionPickTarget::New => None,
            SessionPickTarget::Tab(path) | SessionPickTarget::Session(path) => Some(path),
        }
    }
}

/// Inline rename input for the `/sessions` selector (upstream
/// `SessionSelectorComponent.mode == "rename"`).
#[derive(Debug, Clone)]
pub(super) struct SessionRenameState {
    pub(super) path: std::path::PathBuf,
    pub(super) buffer: String,
}

/// The `/sessions` selector (bare command): `+ New session` first, then the
/// open tabs (the active one marked), then the cwd's persisted sessions not
/// already open. Purely a list over the tab model; Enter switches through the
/// same session-attach machinery `/resume` uses.
pub(super) struct SessionsSelector {
    rows: Vec<SessionPickRow>,
    /// Indices into `rows` after the query/named filter and the sort mode.
    visible: Vec<usize>,
    selected: usize,
    pub(super) query: String,
    /// `app.session.toggle*` display state.
    view: SessionsViewOptions,
    /// Pending delete confirmation (upstream `confirmingDeletePath`).
    pub(super) confirm_delete: Option<std::path::PathBuf>,
    /// Active rename input (upstream `mode == "rename"`).
    pub(super) rename: Option<SessionRenameState>,
    /// Transient in-selector status line + whether it is an error (upstream
    /// `header.setStatusMessage`).
    pub(super) status: Option<(String, bool)>,
}

impl SessionsSelector {
    pub(super) fn new(rows: Vec<SessionPickRow>) -> Self {
        let mut selector = Self {
            rows,
            visible: Vec::new(),
            selected: 0,
            query: String::new(),
            view: SessionsViewOptions::default(),
            confirm_delete: None,
            rename: None,
            status: None,
        };
        selector.apply_filter();
        selector
    }

    pub(super) fn apply_filter(&mut self) {
        let tokens: Vec<String> = self
            .query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut visible: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !self.view.named_only || row.named)
            .filter(|(_, row)| {
                if tokens.is_empty() {
                    return true;
                }
                let text = format!("{} {}", row.label, row.detail).to_lowercase();
                tokens.iter().all(|token| text.contains(token))
            })
            .map(|(index, _)| index)
            .collect();
        if self.view.sort_by_name {
            // The `+ New session` action stays first; the rest of the rows
            // are ordered by their display label (case-insensitive).
            visible.sort_by(|a, b| {
                if *a == 0 {
                    std::cmp::Ordering::Less
                } else if *b == 0 {
                    std::cmp::Ordering::Greater
                } else {
                    self.rows[*a]
                        .label
                        .to_lowercase()
                        .cmp(&self.rows[*b].label.to_lowercase())
                }
            });
        }
        self.visible = visible;
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
    }

    pub(super) fn set_query(&mut self, query: &str) {
        self.query = query.to_owned();
        self.apply_filter();
    }

    /// Apply one `app.session.toggle*` action and re-filter.
    pub(super) fn toggle_view(&mut self, action: SessionsKeyAction) {
        self.view = self.view.toggled(action);
        self.apply_filter();
    }

    pub(super) fn move_up(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.visible.len() - 1
        } else {
            self.selected - 1
        };
    }

    pub(super) fn move_down(&mut self) {
        if self.visible.is_empty() {
            return;
        }
        self.selected = if self.selected + 1 >= self.visible.len() {
            0
        } else {
            self.selected + 1
        };
    }

    pub(super) fn page_up(&mut self) {
        self.selected = self.selected.saturating_sub(10);
    }

    pub(super) fn page_down(&mut self) {
        if !self.visible.is_empty() {
            self.selected = (self.selected + 10).min(self.visible.len() - 1);
        }
    }

    pub(super) fn selected_target(&self) -> Option<&SessionPickTarget> {
        self.visible
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
            .map(|row| &row.target)
    }

    /// The selected row as a management target (`app.session.rename` /
    /// `delete` / `deleteNoninvasive`).
    pub(super) fn selected_manage_target(&self) -> Option<SessionManageTarget> {
        self.visible
            .get(self.selected)
            .and_then(|index| self.rows.get(*index))
            .map(|row| match &row.target {
                SessionPickTarget::New => SessionManageTarget::NewSession,
                SessionPickTarget::Tab(path) | SessionPickTarget::Session(path) => {
                    SessionManageTarget::File(std::path::PathBuf::from(path))
                }
            })
    }

    /// Enter the inline rename editor with the stored display name prefilled
    /// (upstream `enterRenameMode`: `renameInput.setValue(currentName ?? "")`).
    pub(super) fn begin_rename(&mut self, path: std::path::PathBuf) {
        let buffer = crate::session_pick::stored_session_name(&path).unwrap_or_default();
        self.status = None;
        self.rename = Some(SessionRenameState { path, buffer });
    }

    /// Persist the renamed display name and refresh the matching row(s)
    /// (upstream `confirmRename` → `renameSession` → `refreshSessionsAfterMutation`).
    pub(super) fn apply_rename(
        &mut self,
        path: &std::path::Path,
        name: &str,
    ) -> Result<(), String> {
        crate::session_pick::rename_session(path, name)?;
        let next = name.trim().to_string();
        for row in &mut self.rows {
            if row
                .session_path()
                .is_some_and(|candidate| std::path::Path::new(candidate) == path)
            {
                row.named = true;
                if matches!(row.target, SessionPickTarget::Session(_)) {
                    row.label = next.clone();
                }
            }
        }
        self.apply_filter();
        Ok(())
    }

    /// Delete the session behind `path` and drop its row(s) from the list
    /// (upstream `onDeleteSession` + `refreshSessionsAfterMutation`).
    pub(super) fn apply_delete(
        &mut self,
        path: &std::path::Path,
    ) -> Result<crate::session_pick::SessionDeleteMethod, String> {
        let method = crate::session_pick::delete_session(path)?;
        self.rows.retain(|row| {
            !row.session_path()
                .is_some_and(|candidate| std::path::Path::new(candidate) == path)
        });
        self.apply_filter();
        Ok(method)
    }

    /// Recompute the `[i/n] title` labels of tab rows after a tab was closed
    /// or renamed.
    pub(super) fn rebuild_tab_labels(&mut self, tabs: &[SessionTab]) {
        for row in &mut self.rows {
            if let SessionPickTarget::Tab(path) = &row.target {
                if let Some(index) = tabs.iter().position(|tab| &tab.path == path) {
                    row.label = format!("[{}/{}] {}", index + 1, tabs.len(), tabs[index].title);
                }
            }
        }
        self.apply_filter();
    }
}

impl Component for SessionsSelector {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = vec![
            with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, &theme.bold("Sessions"))),
            with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    "Enter to switch or start a new session · type to filter · Esc to cancel",
                )
            }),
            with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    &format!(
                        "  Sort: {} · named: {} · path: {}",
                        if self.view.sort_by_name {
                            "name"
                        } else {
                            "recent"
                        },
                        if self.view.named_only { "named" } else { "all" },
                        if self.view.show_path { "on" } else { "off" }
                    ),
                )
            }),
            with_theme(|theme| {
                if self.query.is_empty() {
                    theme.fg(crate::theme::ThemeColor::Muted, "Type to search:")
                } else {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        &format!(
                            "Type to search: {}",
                            theme.fg(crate::theme::ThemeColor::Accent, &self.query)
                        ),
                    )
                }
            }),
        ];
        // Management hints mirror the full-screen picker: delete confirmation
        // intercepts every key, then the rename editor, then a transient
        // status message (upstream `SessionSelectorComponent` mode/header).
        match (&self.confirm_delete, &self.rename, &self.status) {
            (Some(path), _, _) => lines.push(with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Error,
                    &format!(
                        "Delete {}? Enter to confirm · Esc to cancel",
                        path.display()
                    ),
                )
            })),
            (_, Some(rename), _) => {
                lines.push(with_theme(|theme| {
                    theme.fg(crate::theme::ThemeColor::Accent, "Rename Session")
                }));
                lines.push(format!("> {}", rename.buffer));
                lines.push(with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        "Enter to save · Esc to cancel",
                    )
                }));
            }
            (_, None, Some((message, is_error))) => lines.push(with_theme(|theme| {
                theme.fg(
                    if *is_error {
                        crate::theme::ThemeColor::Error
                    } else {
                        crate::theme::ThemeColor::Accent
                    },
                    message,
                )
            })),
            _ => lines.push(with_theme(|theme| {
                theme.fg(
                    crate::theme::ThemeColor::Muted,
                    "ctrl+r rename · ctrl+d delete · ctrl+s sort · ctrl+n named · ctrl+p path",
                )
            })),
        }
        if self.visible.is_empty() {
            lines.push(with_theme(|theme| {
                theme.fg(crate::theme::ThemeColor::Muted, "  No sessions found")
            }));
            lines.push(with_theme(|theme| {
                theme.fg(crate::theme::ThemeColor::Muted, "  (0/0)")
            }));
            return lines;
        }
        const MAX_VISIBLE: usize = 12;
        let start = self.selected.saturating_sub(MAX_VISIBLE / 2).min(
            self.visible
                .len()
                .saturating_sub(MAX_VISIBLE.min(self.visible.len())),
        );
        let end = (start + MAX_VISIBLE).min(self.visible.len());
        for index in start..end {
            let row = &self.rows[self.visible[index]];
            let is_selected = index == self.selected;
            let cursor = if is_selected {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, "→ "))
            } else {
                "  ".to_string()
            };
            let current = if row.current {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, "✓ "))
            } else {
                "  ".to_string()
            };
            let confirming = self.confirm_delete.as_deref().is_some_and(|path| {
                row.session_path()
                    .is_some_and(|candidate| std::path::Path::new(candidate) == path)
            });
            let label = if confirming {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Error, &row.label))
            } else if is_selected {
                with_theme(|theme| theme.fg(crate::theme::ThemeColor::Accent, &row.label))
            } else {
                row.label.clone()
            };
            let detail = if self.view.show_path {
                with_theme(|theme| {
                    theme.fg(
                        crate::theme::ThemeColor::Muted,
                        &format!("  {}", row.detail),
                    )
                })
            } else {
                String::new()
            };
            lines.push(crate::ansi::truncate_to_width(
                &format!("{cursor}{current}{label}{detail}"),
                width,
                "…",
            ));
        }
        lines.push(with_theme(|theme| {
            theme.fg(
                crate::theme::ThemeColor::Muted,
                &format!("  ({}/{})", self.selected + 1, self.visible.len()),
            )
        }));
        lines
    }

    fn invalidate(&self) {}
}

/// The upstream `/scoped-models` live-refresh status line
/// (`showModelsSelector`, interactive-mode.ts:5450/5472-5494):
///
/// - pending: `Refreshing model catalogs…`
/// - ready: `Model catalogs refreshed.` (success)
/// - timeout: `Model refresh timed out; showing cached models.` (warning)
/// - failure: `Could not refresh model catalogs: {error}` (warning)
///
/// `error` carries the provider detail only, so the text keeps upstream's
/// single `Could not refresh model catalogs:` prefix.
pub fn scoped_models_refresh_status(
    error: Option<&str>,
    timed_out: bool,
) -> (String, ScopedModelsRefreshKind) {
    if timed_out {
        return (
            "Model refresh timed out; showing cached models.".to_string(),
            ScopedModelsRefreshKind::Warning,
        );
    }
    match error {
        Some(error) => (
            format!("Could not refresh model catalogs: {error}"),
            ScopedModelsRefreshKind::Warning,
        ),
        None => (
            "Model catalogs refreshed.".to_string(),
            ScopedModelsRefreshKind::Success,
        ),
    }
}

/// The status line shown the moment the selector opens, before the refresh
/// reply lands (upstream `refreshStatus: "Refreshing model catalogs…"`,
/// interactive-mode.ts:5450).
pub fn scoped_models_refresh_pending() -> (String, ScopedModelsRefreshKind) {
    (
        "Refreshing model catalogs…".to_string(),
        ScopedModelsRefreshKind::Pending,
    )
}

/// Merge the persisted remote-catalog ids over the registry pairs (upstream
/// `getAvailableSnapshot()` after `refreshModelCatalogs`): registry order
/// first, then the overlay-only ids the refresh persisted into
/// `models-store.json`. `store` is `(provider, model ids)` per provider.
pub fn merged_catalog_pairs(
    registry: &[(String, String)],
    store: &[(String, Vec<String>)],
) -> Vec<(String, String)> {
    let mut merged = registry.to_vec();
    for (provider, ids) in store {
        for id in ids {
            if !merged
                .iter()
                .any(|(pair_provider, pair_id)| pair_provider == provider && pair_id == id)
            {
                merged.push((provider.clone(), id.clone()));
            }
        }
    }
    merged
}

/// Read the persisted remote-catalog ids for the providers the registry
/// serves (plus the built-in catalog provider ids), in registry order.
pub(super) fn catalog_store_ids(
    agent_dir: &std::path::Path,
    registry: &[(String, String)],
) -> Vec<(String, Vec<String>)> {
    let mut providers: Vec<String> = Vec::new();
    for (provider, _) in registry {
        if !providers.iter().any(|candidate| candidate == provider) {
            providers.push(provider.clone());
        }
    }
    for (provider_id, _) in pir_core::ai::providers::catalog::CATALOG_FILES {
        if !providers
            .iter()
            .any(|provider| provider.as_str() == *provider_id)
        {
            providers.push((*provider_id).to_string());
        }
    }
    providers
        .iter()
        .filter_map(|provider| {
            let entry = pir_core::ai::providers::read_models_store_entry(agent_dir, provider)?;
            let ids = entry
                .models
                .iter()
                .filter_map(|model| model.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>();
            Some((provider.clone(), ids))
        })
        .filter(|(_, ids)| !ids.is_empty())
        .collect()
}

/// The refs to push to the worker for the current enabled set (upstream
/// `updateSessionModels`: "all enabled" collapses to no scope, so the empty
/// vec clears the session scope).
fn enabled_refs(enabled: &crate::slash::EnabledModels, all_refs: &[String]) -> Vec<String> {
    if enabled.is_all_enabled() {
        Vec::new()
    } else {
        enabled
            .sorted_ids(all_refs)
            .into_iter()
            .filter(|reference| enabled.is_enabled(reference))
            .collect()
    }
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

/// P1-1 paste-routing decision (pure; regression-tested).
pub fn paste_route(
    dialog_open: bool,
    dialog_accepts_text: bool,
    selector_open: bool,
) -> PasteRoute {
    if dialog_open {
        if dialog_accepts_text {
            PasteRoute::DialogBuffer
        } else {
            PasteRoute::Swallowed
        }
    } else if selector_open {
        // The model/thinking selector overlay seizes the focus like a
        // dialog; a paste must not reach the main editor behind it.
        PasteRoute::Swallowed
    } else {
        PasteRoute::Editor
    }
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

/// Route a paste to the visible external overlay (pure). A paste is delivered
/// as the canonical bracketed-paste chunk every upstream component already
/// parses, exactly like a key.
pub fn external_overlay_paste_route(slot: &ExternalOverlaySlot, text: &str) -> ExternalPasteRoute {
    match slot.visible() {
        Some(overlay) if overlay.owns_focus() => {
            ExternalPasteRoute::Component(crate::terminal_input::paste_event_data(text))
        }
        _ => ExternalPasteRoute::None,
    }
}

/// Whether a rapid raw-key run may be rewritten into `Event::Paste` for speed.
///
/// Only the main editor (and a dialog that accepts pasted text) turns a paste
/// into the same edit a key run would produce. A selector/menu, a non-text
/// confirm, or the transcript search owns the focus and consumes a paste
/// chunk instead of feeding it to a filter, so coalescing there would turn a
/// typed search term (`warnings`, exactly eight keys) into text the focused
/// component never sees. Keep the keys as keys in those states.
pub fn coalesce_paste_allowed(
    selector_open: bool,
    dialog_open: bool,
    dialog_accepts_text: bool,
    search_open: bool,
) -> bool {
    !selector_open && !search_open && (!dialog_open || dialog_accepts_text)
}
