use super::*;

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
    pub(crate) fn with_bounds_cell(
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
            live_refresh_at: Mutex::new(None),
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
        self.refresh_for_terminal_reserving(term_width, term_height, 0, theme)
    }

    /// [`Self::refresh_for_terminal`] with `reserved_rows` the dock paints
    /// BELOW an inline overlay (the footer, pending rows, below-editor
    /// widgets).
    ///
    /// The overlay is not the whole dock: the footer always follows it. A
    /// component sized against `term_height` alone overflows and the frame
    /// clamps the TOP away — a real ConPTY run showed a page-sized plan panel
    /// losing its `Plan · 0/N steps` header while the footer stayed visible.
    /// Floating overlays ignore the budget: they composite over the frame and
    /// clip to their own rectangle.
    pub fn refresh_for_terminal_reserving(
        &self,
        term_width: usize,
        term_height: usize,
        reserved_rows: usize,
        theme: Option<&ThemeSnapshot>,
    ) -> bool {
        let width = self.render_width(term_width);
        let mut changed = false;
        if self.needs_render(width) {
            // Change detection without copying the frame: two full
            // `Vec<String>` clones per visible tick (previous + post-render)
            // were the old cost. A fingerprint over the cached lines is one
            // allocation-free pass; a render is the only writer, and the
            // fingerprint mismatch marks the frame dirty exactly as before.
            let previous = self.lines_fingerprint();
            let height = term_height
                .saturating_sub(reserved_rows)
                .saturating_sub(1)
                .max(1);
            let clipped = if self.options.is_none() {
                Some(height)
            } else {
                None
            };
            self.refresh_sized(width, clipped, theme);
            let mut lines = self
                .lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(options) = &self.options {
                if let Some(max_height) = options.max_height(term_height) {
                    lines.truncate(max_height);
                }
            } else if lines.len() > height && height > 0 {
                // Keep the component's own hint row (its last line) visible:
                // it names the keys that make the hidden rows reachable.
                let tail = lines.last().cloned();
                lines.truncate(height);
                if let (Some(tail), Some(last)) = (tail, lines.last_mut()) {
                    if *last != tail {
                        *last = tail;
                    }
                }
            }
            let rendered = fingerprint_lines(&lines);
            drop(lines);
            changed = rendered != previous;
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
    /// Claim the next host-driven live repaint for `now`.
    ///
    /// `live_refresh()` answers "this panel wants frames without input"; it
    /// does not mean every active-loop tick (16 ms) must rebuild the cached
    /// frame. A live component is re-rendered at most once per
    /// [`Self::LIVE_REFRESH_INTERVAL`] (4 Hz, the cadence the live panels
    /// document). Explicit repaints still bypass this: keys and
    /// `tui.requestRender()` set [`Self::repaint`], and a width change makes
    /// `needs_render` true regardless.
    ///
    /// Split out from [`Self::mark_dirty`] so the tick can decide before
    /// rendering, deterministic for tests that pass their own `now`.
    pub fn claim_live_refresh(&self, now: Instant) -> bool {
        let mut last = self
            .live_refresh_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|at| now.saturating_duration_since(at) < Self::LIVE_REFRESH_INTERVAL) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// The live cadence: 4 frames per second. The panels that need their
    /// elapsed clocks and journal counters to move chose this interval; a
    /// per-tick (60 Hz) rebuild re-reads the same files 15 times for no
    /// visible change.
    pub const LIVE_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

    /// Time until the next live rebuild may run, or `None` when no live
    /// refresh is pending.
    ///
    /// The event loop waits on this instead of holding the 16 ms active
    /// cadence while a live panel is open: the overlay only repaints at
    /// [`Self::LIVE_REFRESH_INTERVAL`], so a 60 Hz wakeup was pure overhead
    /// (theme snapshot, dock work checks, an idle CPU floor for the whole time
    /// the panel stayed visible). Input, worker events and an explicit
    /// `requestRender` still wake the loop immediately.
    pub fn next_live_refresh_in(&self, now: Instant) -> Option<Duration> {
        let last = *self
            .live_refresh_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match last {
            Some(at) => {
                let elapsed = now.saturating_duration_since(at);
                (elapsed < Self::LIVE_REFRESH_INTERVAL)
                    .then(|| Self::LIVE_REFRESH_INTERVAL - elapsed)
            }
            // Never refreshed: the next tick is due immediately.
            None => Some(Duration::ZERO),
        }
    }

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
        self.refresh_sized(width, None, theme);
    }

    /// [`Self::refresh`] with the visible row budget the host knows.
    ///
    /// `height` lets a paging component (the plan panel) render one screenful
    /// and keep its own scroll offset. `None` keeps the pre-height behavior
    /// for callers that render into an unbounded slot.
    pub fn refresh_sized(
        &self,
        width: usize,
        height: Option<usize>,
        theme: Option<&ThemeSnapshot>,
    ) {
        // Clear the request BEFORE the render: a `requestRender()` issued from
        // inside the component's own render then survives into the next tick
        // instead of being swallowed by this call.
        self.repaint.store(false, Ordering::SeqCst);
        let Some(component) = self.component() else {
            return;
        };
        let context = FactoryRenderContext {
            width,
            height,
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

    /// Allocation-free content fingerprint of the cached frame (see
    /// [`fingerprint_lines`]).
    fn lines_fingerprint(&self) -> u64 {
        fingerprint_lines(
            &self
                .lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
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
pub(crate) fn native_overlay_component(app: &App, id: u64) -> Option<Arc<dyn OverlayComponent>> {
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

/// Allocation-free content fingerprint of one cached overlay frame.
///
/// Replaces the previous `self.lines() != previous` comparison, which cloned
/// every line twice per visible tick just to answer "did the bytes change".
/// The fingerprint is only compared against the fingerprint of the same
/// cache, so a hash collision can at worst skip one redundant repaint.
fn fingerprint_lines(lines: &[String]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    lines.len().hash(&mut hasher);
    for line in lines {
        line.hash(&mut hasher);
    }
    hasher.finish()
}

/// Absolute dismissal instant for one external overlay: the request's own
/// `timeout` (ms) when it carried a positive one, else the runtime's global
/// dialog TTL — the same two bounds every typed dialog obeys, so a custom
/// overlay can never outlive the waiter behind it. The clamp keeps an absurd
/// JS timeout from panicking `Instant + Duration`.
pub(crate) fn external_overlay_deadline(options: &serde_json::Value, now: Instant) -> Instant {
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
            || self.tool_output.is_some()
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

/// The selector's enabled-first display order narrowed by the query
/// (upstream `getSortedIds` + `refresh`'s `fuzzyFilter` over the model search
/// text). pir's catalog is `provider/id` refs, so the ref is the search text;
/// it contains both the provider and the model id.
pub(crate) fn scoped_visible_ids(state: &ScopedModelsState) -> Vec<String> {
    let order = state.enabled.sorted_ids(&state.all_refs);
    if state.query.trim().is_empty() {
        return order;
    }
    crate::fuzzy::fuzzy_filter(&order, &state.query, String::as_str)
}

/// Clamp the highlight into the current filtered list (upstream
/// `selectedIndex = Math.min(selectedIndex, max(0, filtered.length - 1))`).
pub(crate) fn clamp_scoped_selection(state: &mut ScopedModelsState) {
    let len = scoped_visible_ids(state).len();
    state.selected = state.selected.min(len.saturating_sub(1));
}
