use super::*;

impl InputLoopTrace {
    pub(crate) fn new() -> Self {
        let enabled = std::env::var_os("PIR_TUI_INPUT_TRACE")
            .is_some_and(|value| value != "0" && !value.is_empty());
        let now = Instant::now();
        Self {
            enabled,
            started: now,
            last_report: now,
            key_press: 0,
            key_release: 0,
            key_repeat: 0,
            paste_events: 0,
            paste_bytes: 0,
            other_events: 0,
            queued_max: 0,
            coalesced_runs: 0,
            coalesced_events: 0,
            processed_keys: 0,
            processed_chars: 0,
            processed_pastes: 0,
            frames: 0,
            burst_flushes: 0,
            burst_bytes: 0,
            batch_events: 0,
            batch_max: 0,
            batch_emitted: 0,
            batch_pastes: 0,
            loop_passes: 0,
            wake_signals: 0,
            last_wake_signals: 0,
            dropped_input: 0,
            shapes: Vec::new(),
        }
    }

    pub(crate) fn record_event(&mut self, event: &Event) {
        if !self.enabled {
            return;
        }
        match event {
            Event::Key(key) => match key.kind {
                crossterm::event::KeyEventKind::Press => self.key_press += 1,
                crossterm::event::KeyEventKind::Release => self.key_release += 1,
                crossterm::event::KeyEventKind::Repeat => self.key_repeat += 1,
            },
            Event::Paste(text) => {
                self.paste_events += 1;
                self.paste_bytes += text.len() as u64;
            }
            _ => self.other_events += 1,
        }
        if self.shapes.len() < 24 {
            self.shapes.push(format!("{event:?}"));
        }
    }

    pub(crate) fn note_queue(&mut self, len: usize) {
        self.queued_max = self.queued_max.max(len);
    }

    /// Count events discarded by the drop-oldest input overflow rule.
    pub(crate) fn note_dropped_input(&mut self, count: u64) {
        self.dropped_input = self.dropped_input.saturating_add(count);
    }

    #[cfg(windows)]
    pub(crate) fn record_batch(&mut self, len: usize) {
        if !self.enabled || len == 0 {
            return;
        }
        self.batch_events += len as u64;
        self.batch_max = self.batch_max.max(len);
    }

    #[cfg(windows)]
    pub(crate) fn note_batch(&mut self, raw: usize, emitted: usize) {
        if !self.enabled {
            return;
        }
        self.batch_emitted += emitted as u64;
        if emitted < raw {
            self.batch_pastes += 1;
        }
    }

    pub(crate) fn note_coalesce(&mut self, before: usize, after: usize, changed: bool) {
        if !self.enabled || !changed {
            return;
        }
        self.coalesced_runs += 1;
        self.coalesced_events += before.saturating_sub(after) as u64;
    }

    pub(crate) fn note_burst(&mut self, outcome: &PrintableBurstOutcome) {
        if !self.enabled || !outcome.pasted {
            return;
        }
        self.burst_flushes += 1;
        self.burst_bytes += outcome.bytes as u64;
    }

    pub(crate) fn record_processed(&mut self, event: &Event) {
        if !self.enabled {
            return;
        }
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.processed_keys += 1;
                if let KeyCode::Char(_) = key.code {
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    {
                        self.processed_chars += 1;
                    }
                }
            }
            Event::Paste(text) => {
                self.processed_pastes += 1;
                self.processed_chars += text.chars().count() as u64;
            }
            _ => {}
        }
    }

    pub(crate) fn maybe_report(
        &mut self,
        editor: &Editor,
        burst_blocked_by: Option<&str>,
        wake_signals: u64,
    ) {
        self.loop_passes += 1;
        self.wake_signals += wake_signals.saturating_sub(self.last_wake_signals);
        self.last_wake_signals = wake_signals;
        if !self.enabled || self.last_report.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_report = Instant::now();
        let io = editor.io_stats();
        let layout = editor.layout_cache_stats();
        pir_core::ext_diag!(
            "[tui] tui-input-trace t={:.1}s drained[p={} r={} rep={} paste={}/{}B other={}] queued_max={} coalesce[{}runs/{}ev] burst[{}f/{}B blocked={:?}] batch[{}ev max={} out={} merges={}] processed[key={} chars={} paste={}] editor[insert={} chars={} burst={}/{}ch paste={}/{}B undo={} snap={}/{}L] layout[full={} inc={} lines={} hits={} passes={}] frames={} wakes={} passes={} dropped={} shapes={:?}",
            self.started.elapsed().as_secs_f64(),
            self.key_press,
            self.key_release,
            self.key_repeat,
            self.paste_events,
            self.paste_bytes,
            self.other_events,
            self.queued_max,
            self.coalesced_runs,
            self.coalesced_events,
            self.burst_flushes,
            self.burst_bytes,
            burst_blocked_by,
            self.batch_events,
            self.batch_max,
            self.batch_emitted,
            self.batch_pastes,
            self.processed_keys,
            self.processed_chars,
            self.processed_pastes,
            io.insert_calls,
            io.insert_chars,
            io.insert_bursts,
            io.insert_burst_chars,
            io.paste_calls,
            io.paste_bytes,
            io.undo_pushes,
            io.snapshot_calls,
            io.snapshot_lines,
            layout.full_builds,
            layout.incremental_updates,
            layout.lines_built,
            layout.cache_hits,
            layout.render_passes,
            self.frames,
            self.wake_signals,
            self.loop_passes,
            self.dropped_input,
            self.shapes
        );
        self.wake_signals = 0;
        self.loop_passes = 0;
        self.dropped_input = 0;
    }
}

/// Coalesce a drained paste burst unless hook replacement events are still
/// waiting at the front of the queue.
///
/// A handler replacement is queued at the FRONT of `pending_input`, and each
/// of its events is exempted from the hook by position through the `bypass`
/// counter (`terminal_input::gate_event_deferred` / `apply_deferred_action`).
/// [`crate::stdin_buffer::coalesce_paste_burst`] merges a run of queue-front
/// key presses into ONE `Event::Paste`, so coalescing replacement events (or
/// merging them with the physical keys queued behind them) would consume
/// several bypass reservations with a single pop: the leftover count then
/// silently skips the hook for that many later physical inputs, and the
/// replacement is spliced into a user paste. While a replacement drains, the
/// queue is left alone. That window is at most
/// `TERMINAL_INPUT_REPLACEMENT_MAX_EVENTS` events with one consumed per loop
/// iteration, so coalescing resumes immediately afterwards.
pub fn coalesce_pending_input(pending: &mut VecDeque<Event>, bypass: usize) -> bool {
    if bypass > 0 {
        return false;
    }
    let burst = crate::stdin_buffer::coalesce_paste_burst(pending);
    let pastes = coalesce_adjacent_pastes(pending);
    burst || pastes
}

/// Merge a run of adjacent `Event::Paste` chunks into one insertion. A
/// bracketless paste larger than one terminal read is coalesced into several
/// events; applying them one by one made each chunk push a full editor undo
/// snapshot and re-run autocomplete (O(n²) on a long draft). One merged paste
/// keeps the user-visible semantics (same bytes, same final cursor) while the
/// editor takes one snapshot, one invalidation and one line-model splice.
/// The merged payload keeps the single-paste byte cap.
fn coalesce_adjacent_pastes(pending: &mut VecDeque<Event>) -> bool {
    if !matches!(pending.front(), Some(Event::Paste(_))) {
        return false;
    }
    let mut total_bytes = 0usize;
    let mut end = 0usize;
    for (index, event) in pending.iter().enumerate() {
        let Event::Paste(text) = event else {
            break;
        };
        if index > 0 && total_bytes + text.len() > crate::stdin_buffer::MAX_PASTE_BYTES {
            break;
        }
        total_bytes += text.len();
        end = index + 1;
    }
    if end < 2 {
        return false;
    }
    let mut merged = String::with_capacity(total_bytes);
    for _ in 0..end {
        if let Some(Event::Paste(text)) = pending.pop_front() {
            merged.push_str(&text);
        }
    }
    pending.push_front(Event::Paste(merged));
    true
}

/// Enforce [`PENDING_INPUT_MAX_EVENTS`] after a queue extension.
pub(crate) fn bound_pending_input(pending: &mut VecDeque<Event>) {
    if pending.len() > PENDING_INPUT_MAX_EVENTS {
        let excess = pending.len() - PENDING_INPUT_MAX_EVENTS;
        pir_core::ext_diag!(
            "[tui] input queue over cap: dropped {} newest of {} events (cap {})",
            excess,
            pending.len(),
            PENDING_INPUT_MAX_EVENTS
        );
        pending.truncate(PENDING_INPUT_MAX_EVENTS);
    }
}
