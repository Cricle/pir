use super::*;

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

/// Env hatch for upstream's `enableWindowsVTInput` console mode
/// (`PIR_TUI_VT_INPUT`). Upstream reads stdin as raw VT bytes and parses the
/// console's translation itself, so it can afford the flag; pir reads stdin
/// through crossterm's Windows `INPUT_RECORD` parser, which cannot
/// round-trip that translation (special keys arrive as literal characters or
/// vanish — see the call site in [`App::new`]), so the flag stays off unless
/// the environment explicitly asks for it. `"1"` is the house spelling
/// (`PIR_VERBOSE`, `PI_EXPERIMENTAL`); any other value is off. Pure so the
/// decision is testable without a console.
pub fn vt_input_opt_in(value: Option<&str>) -> bool {
    matches!(value, Some("1"))
}

/// Whether the TUI should install `ENABLE_VIRTUAL_TERMINAL_INPUT` on a
/// Windows console.
///
/// The Windows reader now owns the console's VT byte stream
/// ([`ConsoleVtInputDecoder`]), so the flag is enabled by DEFAULT: upstream
/// `enableWindowsVTInput` behavior, and the only mode in which a bracketed
/// paste's markers reach the app instead of being swallowed by ConPTY.
/// `PIR_TUI_VT_INPUT=0` (or `false`) is the explicit escape hatch back to
/// crossterm's `INPUT_RECORD` parser for a console that misbehaves under VT
/// input; unset, `1`, and every other value keep the default. The install
/// itself is best-effort — a console that refuses the mode falls back to the
/// record path in [`win_batch_input`] automatically.
pub fn vt_input_enabled(value: Option<&str>) -> bool {
    !matches!(value, Some("0") | Some("false"))
}

/// Move every currently queued crossterm event into
/// [`EARLY_CROSSTERM_EVENTS`]. Runs while the console is still in
/// `INPUT_RECORD` mode, so the parser's output is the same one the pre-VT
/// default produced.
#[cfg(windows)]
pub(crate) fn drain_early_crossterm_events() {
    let mut events = Vec::new();
    while events.len() < PENDING_INPUT_MAX_EVENTS {
        match event::poll(Duration::ZERO) {
            Ok(true) => match event::read() {
                Ok(event) => events.push(event),
                Err(_) => break,
            },
            Ok(false) | Err(_) => break,
        }
    }
    if !events.is_empty() {
        let mut queued = EARLY_CROSSTERM_EVENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queued.extend(events);
    }
}

/// Take the events [`drain_early_crossterm_events`] parked for the loop.
#[cfg(windows)]
pub(crate) fn take_early_crossterm_events() -> Vec<Event> {
    std::mem::take(
        &mut *EARLY_CROSSTERM_EVENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// Take the visible dialog out of `slot` — when `predicate` accepts it — and
/// promote the queue head under the SAME slot-lock acquisition, so the slot is
/// never observable as empty between the two steps.
///
/// That single acquisition is what keeps the take → promote → blocked-status
/// funnel atomic against the login thread's installs and against extension
/// admissions from another thread: a prompt that lands after the take cannot
/// slip AHEAD of an overlay that was already queued, and a queued overlay is
/// never stranded behind an empty slot. Callers route the returned overlay's
/// reply AFTER this returns: reply routing takes the extension/native reply
/// channels (a different lock order), so holding the slot lock across it
/// would be a deadlock risk.
pub(crate) fn take_dialog_and_promote(
    dialog: &Mutex<Option<DialogOverlay>>,
    dialog_queue: &Mutex<VecDeque<DialogOverlay>>,
    predicate: impl FnOnce(&DialogOverlay) -> bool,
) -> Option<DialogOverlay> {
    let mut slot = dialog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !slot.as_ref().is_some_and(predicate) {
        return None;
    }
    let taken = slot.take();
    promote_queued_dialog_locked(&mut slot, dialog_queue);
    taken
}

/// Fill an EMPTY dialog slot with the queue head. Callers hold the slot lock
/// (`dialog -> dialog_queue` is the lock order everywhere), so a login prompt
/// installed on the background thread is never clobbered by a promotion that
/// raced it: if a prompt landed first, the queued overlay stays queued behind
/// it. Returns whether a queued overlay was promoted.
pub(crate) fn promote_queued_dialog_locked(
    slot: &mut Option<DialogOverlay>,
    dialog_queue: &Mutex<VecDeque<DialogOverlay>>,
) -> bool {
    if slot.is_some() {
        return false;
    }
    let mut queue = dialog_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    while let Some(next) = queue.pop_front() {
        // Skip entries whose waiter already resolved (`timeout`/runtime
        // TTL): promoting one would show a dialog nobody is waiting for.
        if next.queue_expired(now) {
            continue;
        }
        *slot = Some(next);
        return true;
    }
    false
}

/// Admit one dialog overlay into the shared slot/queue.
///
/// The slot lock is held across the queue mutation so an install/settle race
/// cannot leave an overlay queued behind an empty slot. Expired queued
/// overlays are swept on every admission (including internal ones), then the
/// applicable cap is enforced:
/// - extension dialogs: [`MAX_QUEUED_DIALOGS`];
/// - internal built-in prompts: [`MAX_QUEUED_INTERNAL_DIALOGS`].
///
/// `Ok(true)` means the overlay became visible, `Ok(false)` means it was
/// queued, and `Err(overlay)` returns the rejected overlay to the caller for
/// reply/cancel handling.
// `Err` deliberately carries the rejected overlay back (its reply/cancel
// handling needs the owned `DialogOverlay`); boxing it would force every
// caller to unwrap one more layer for a cold rejection path.
#[allow(clippy::result_large_err)]
#[doc(hidden)]
pub fn admit_dialog(
    dialog: &Mutex<Option<DialogOverlay>>,
    dialog_queue: &Mutex<VecDeque<DialogOverlay>>,
    overlay: DialogOverlay,
) -> Result<bool, DialogOverlay> {
    let mut slot = dialog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut queue = dialog_queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Sweep at EVERY admission, including when the slot is free: a direct
    // open is exactly the point where the queue's stale waiters should not
    // survive to be promoted next time.
    let now = Instant::now();
    queue.retain(|queued| !queued.queue_expired(now));
    if slot.is_none() {
        *slot = Some(overlay);
        return Ok(true);
    }
    if overlay.internal {
        let internal_queued = queue.iter().filter(|queued| queued.internal).count();
        if internal_queued >= MAX_QUEUED_INTERNAL_DIALOGS {
            return Err(overlay);
        }
    } else if queue.len() >= MAX_QUEUED_DIALOGS {
        return Err(overlay);
    }
    queue.push_back(overlay);
    Ok(false)
}

/// Extract the text of a dialog reply: internal flows submit a plain string,
/// extension select dialogs answer with `{ value }`, other kinds with a
/// scalar. Non-string/non-object replies cancel with the empty string.
pub(crate) fn dialog_reply_text(reply: &serde_json::Value) -> String {
    match reply {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(object) => object
            .get("value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    }
}

/// Apply one `ctx.ui.setStatus` update to the extension status line.
/// `None` clears the key; a new distinct key joins the FIFO and evicts the
/// oldest once [`MAX_EXTENSION_STATUSES`] is reached.
#[doc(hidden)]
pub fn apply_extension_status(
    statuses: &mut Vec<(String, String)>,
    key: String,
    text: Option<String>,
) {
    match text {
        Some(text) => {
            if let Some(slot) = statuses.iter_mut().find(|(existing, _)| *existing == key) {
                slot.1 = text;
                return;
            }
            statuses.push((key, text));
            if statuses.len() > MAX_EXTENSION_STATUSES {
                statuses.remove(0);
            }
        }
        None => statuses.retain(|(existing, _)| *existing != key),
    }
}
