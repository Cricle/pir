use super::*;

/// `formatDuration` (renderers/bash.ts:20-30): `3.2s` → `1m 5s` → `1h 2m 5s`.
fn format_duration(ms: u64) -> String {
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let total_seconds = seconds.floor() as u64;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {remainder}s", minutes / 60, minutes % 60)
}

/// The `Elapsed X` / `Took X` footer of a timed tool row (upstream
/// `toolTimerText`, render-utils.ts:125-140). While the row is partial the
/// live clock from `startedAt` drives it; once settled the recorded
/// `durationMs` wins (monotonic, survives reloads) and the clock is the
/// fallback. `elapsed_ms` is the resolved `started_at` tick — read once by
/// [`cached_timer_tail`], so the memo's key and this text come from the same
/// instant.
fn tool_timer_tail(
    pending: bool,
    duration_ms: Option<u64>,
    elapsed_ms: Option<u64>,
) -> Option<String> {
    if pending {
        elapsed_ms.map(|ms| format!("Elapsed {}", format_duration(ms)))
    } else {
        duration_ms
            .or(elapsed_ms)
            .map(|ms| format!("Took {}", format_duration(ms)))
    }
}

/// [`tool_timer_tail`] behind the block's memo (see [`TimerTailCache`]): a
/// settled block answers with its stored `Arc<str>` — the result-rows key no
/// longer includes the tail, so a clock tick only repaints the single tail
/// row. Only a moved input re-renders the text.
pub(crate) fn cached_timer_tail(state: &mut ToolState) -> Option<Arc<str>> {
    let pending = state.pending;
    let duration_ms = state.duration_ms;
    // The clock is an input only while the tail ticks: a pending row, or a
    // settled one whose duration was never recorded (the `started_at`
    // fallback). `format_duration` renders sub-minute durations at 0.1 s
    // precision, so the memo keys on the same quantum: every spinner tick
    // inside one 0.1 s window is a hit, and crossing a boundary rebuilds the
    // text exactly once.
    let elapsed_ms = if pending || duration_ms.is_none() {
        state
            .started_at
            .map(|started| timer_display_tick(started.elapsed().as_millis() as u64))
    } else {
        None
    };
    let hit = state.timer_tail.as_ref().is_some_and(|cache| {
        cache.pending == pending
            && cache.duration_ms == duration_ms
            && cache.elapsed_ms == elapsed_ms
    });
    if !hit {
        bump_memo_work!(tail_rebuilds);
        let text = tool_timer_tail(pending, duration_ms, elapsed_ms);
        state.timer_tail = Some(TimerTailCache {
            pending,
            duration_ms,
            elapsed_ms,
            text: text.map(Arc::<str>::from),
        });
    }
    state
        .timer_tail
        .as_ref()
        .and_then(|cache| cache.text.clone())
}

/// Quantize a live elapsed time to the precision `format_duration` displays:
/// tenths of a second below a minute, whole seconds above it. The quantized
/// value drives both the memo key and the rendered text, so a cached tail is
/// byte-identical to what a fresh render at that tick would produce.
fn timer_display_tick(elapsed_ms: u64) -> u64 {
    if elapsed_ms < 60_000 {
        elapsed_ms / 100 * 100
    } else {
        elapsed_ms / 1_000 * 1_000
    }
}
