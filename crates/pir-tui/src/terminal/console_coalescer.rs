use super::*;

impl ConsoleBatchCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_paste_open(&self) -> bool {
        self.paste_open
    }

    /// When the held marker prefix must be released as keys, for the event
    /// loop's poll timeout. `None` when nothing is held. While a bracketed
    /// paste is open the held suffix is the paste END marker: releasing its
    /// `Esc` as a normal key would dispatch `Action::Interrupt` and abort the
    /// running agent, so it must wait for the rest of `[201~` regardless of
    /// how long the producer takes.
    pub fn marker_tail_deadline(&self) -> Option<Instant> {
        if self.paste_open {
            return None;
        }
        self.marker_tail_since
            .map(|at| at + CONSOLE_MARKER_TAIL_TIMEOUT)
    }

    /// Release a held marker prefix once its sequence window has elapsed.
    /// Returns the held keys (releases stripped) in their original order.
    /// The event loop calls this every iteration; a new console batch also
    /// ages the tail out at the top of [`Self::coalesce`]. While a paste is
    /// open the tail is an end-marker fragment and is never released as keys.
    pub fn poll_marker_tail(&mut self, now: Instant) -> Vec<Event> {
        if self.paste_open || self.marker_tail.is_empty() {
            return Vec::new();
        }
        if !self
            .marker_tail_since
            .is_some_and(|at| now.saturating_duration_since(at) >= CONSOLE_MARKER_TAIL_TIMEOUT)
        {
            return Vec::new();
        }
        self.marker_tail_since = None;
        let mut held = std::mem::take(&mut self.marker_tail);
        held.retain(|event| !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release));
        held
    }

    /// When a held batch-final CR must be released as a submit. `None` while
    /// no CR is held (or while a paste is open: its CR is payload).
    pub fn pending_enter_deadline(&self) -> Option<Instant> {
        if self.paste_open {
            return None;
        }
        self.pending_enter_since
            .map(|at| at + CONSOLE_CRLF_PAIR_TIMEOUT)
    }

    /// Release a held batch-final CR once its CRLF window elapsed without a
    /// following LF half.
    pub fn poll_pending_enter(&mut self, now: Instant) -> Vec<Event> {
        if self.paste_open {
            return Vec::new();
        }
        if !self
            .pending_enter_since
            .is_some_and(|at| now.saturating_duration_since(at) >= CONSOLE_CRLF_PAIR_TIMEOUT)
        {
            return Vec::new();
        }
        self.pending_enter_since = None;
        self.pending_enter.take().into_iter().collect()
    }

    /// A CR was seen recently enough that a following LF chord can be its
    /// CRLF partner. Older state is stale and must not swallow a Ctrl+Enter.
    fn has_recent_plain_enter(&self) -> bool {
        self.last_was_plain_enter
            && self.last_plain_enter_at.is_some_and(|at| {
                Instant::now().saturating_duration_since(at) <= CONSOLE_CRLF_PAIR_TIMEOUT
            })
    }

    /// Rewrite one raw console batch. The returned vector preserves the input
    /// order; only adjacent printable records are merged.
    pub fn coalesce(&mut self, events: Vec<Event>) -> Vec<Event> {
        let mut events = events;
        let mut expired_tail: Vec<Event> = Vec::new();
        // A CR that ended the previous batch: if this batch begins with its
        // LF half (or we are inside a paste), join them so CRLF contributes
        // one newline. Otherwise the CR was a real submit; dispatch it before
        // this batch's content so a fast follow-up keystroke cannot turn it
        // into a pasted newline.
        if let Some(pending) = self.pending_enter.take() {
            let since = self.pending_enter_since.take();
            let expired = since.is_some_and(|at| {
                Instant::now().saturating_duration_since(at) >= CONSOLE_CRLF_PAIR_TIMEOUT
            });
            let next_is_lf = events
                .iter()
                .any(|event| matches!(event, Event::Key(key) if is_lf_chord(key)));
            if next_is_lf || self.paste_open {
                events.insert(0, pending);
            } else if expired || !events.is_empty() {
                expired_tail.push(pending);
            } else {
                self.pending_enter = Some(pending);
                self.pending_enter_since = since;
            }
        }
        if !self.marker_tail.is_empty() {
            if !self.paste_open
                && self.marker_tail_since.is_some_and(|at| {
                    Instant::now().saturating_duration_since(at) >= CONSOLE_MARKER_TAIL_TIMEOUT
                })
            {
                // The sequence window closed before this batch arrived: the
                // held run was ordinary typed keys, never a marker prefix.
                expired_tail = std::mem::take(&mut self.marker_tail);
                self.marker_tail_since = None;
                expired_tail.retain(
                    |event| !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release),
                );
            } else {
                let mut joined = std::mem::take(&mut self.marker_tail);
                self.marker_tail_since = None;
                joined.append(&mut events);
                events = joined;
            }
        }
        // A marker may straddle the batch boundary. Hold a matching suffix
        // for the next batch instead of letting its digits fall into the
        // payload (the observed `201~` tail).
        let marker: &[u8] = if self.paste_open { b"[201~" } else { b"[200~" };
        if let Some(start) = marker_prefix_suffix(&events, marker) {
            // A suffix that is ONLY a bare Esc press (plus its release) is the
            // user pressing Esc, not a split paste start. Holding it until the
            // next console batch made a lone Esc look dead until another key
            // arrived (`/settings` needed two Esc presses). A genuinely split
            // `ESC [ 2 0 0 ~` is reassembled by the input gate's escape window.
            let lone_escape = !self.paste_open
                && matches!(
                    events.get(start),
                    Some(Event::Key(key))
                        if key.kind == KeyEventKind::Press
                            && key.code == KeyCode::Esc
                            && key.modifiers.is_empty()
                )
                && advance_releases(&events, start + 1) == events.len();
            // A lone plain `[` is typing, not a marker prefix: a genuinely
            // split `ESC [ 2 0 0 ~` keeps its Esc for the gate window, and a
            // marker whose ESC record the console dropped arrives with the
            // digits in the same batch (`[200~`), where `bracket_marker_end`
            // consumes it without any hold. Withholding only `[` until the
            // NEXT batch made the key vanish on Windows whenever no further
            // console record arrived.
            let lone_bracket = !self.paste_open
                && matches!(
                    events.get(start),
                    Some(Event::Key(key))
                        if key.kind == KeyEventKind::Press
                            && key.code == KeyCode::Char('[')
                            && key.modifiers.is_empty()
                )
                && advance_releases(&events, start + 1) == events.len();
            if !lone_escape && !lone_bracket {
                self.marker_tail = events.split_off(start);
                self.marker_tail_since = Some(Instant::now());
            }
        }
        let mut out = Vec::with_capacity(8 + expired_tail.len());
        out.extend(expired_tail);
        // Inside an open paste the payload may itself contain end markers (a
        // pasted log/source/binary). Only the LAST end marker in the batch can
        // be the terminal's own terminator; every earlier one is followed by
        // more payload in the same batch and stays literal payload text. When
        // the start marker opened the paste in this same batch, the scan starts
        // after it.
        let mut paste_end_start = self
            .paste_open
            .then(|| last_paste_terminator_start(&events))
            .flatten();
        let mut run_events: Vec<Event> = Vec::new();
        let mut run_text = String::new();
        let mut paste_text = std::mem::take(&mut self.paste_buffer);
        // One reverse scan per batch instead of a forward scan per Enter:
        // a 10k-line bracketless paste has 10k enters and ~600k records, so
        // the per-enter `events[index..]` scans were quadratic.
        let last_effective = events.iter().rposition(
            |event| !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release),
        );
        let last_lf_chord = events
            .iter()
            .rposition(|event| matches!(event, Event::Key(key) if is_lf_chord(key)));
        let mut index = 0usize;
        while index < events.len() {
            if !self.paste_open {
                // Accept the prefix-less `[200~` spelling only at the start
                // of a batch: a pasted document containing that literal in
                // the middle must stay payload instead of opening a paste.
                if let Some(next) = bracket_marker_end(&events, index, b"[200~", index == 0) {
                    flush_plain_run(&mut run_events, &mut run_text, &mut out);
                    self.paste_open = true;
                    self.last_was_plain_enter = false;
                    paste_end_start =
                        last_paste_terminator_start(&events[next..]).map(|at| next + at);
                    index = next;
                    continue;
                }
            } else if paste_end_start == Some(index) {
                if let Some(next) = bracket_marker_end(&events, index, b"[201~", true) {
                    flush_paste_chunk(&mut paste_text, &mut out);
                    self.paste_open = false;
                    self.last_was_plain_enter = false;
                    paste_end_start = None;
                    index = next;
                    continue;
                }
            }
            let event = events[index].clone();
            index += 1;
            match &event {
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Release {
                        // Releases carry no text and the loop only dispatches
                        // presses. Dropping them here also prevents a key-up
                        // between two printable runs from splitting a paste.
                        continue;
                    }
                    if self.paste_open {
                        if is_lf_chord(key) && self.has_recent_plain_enter() {
                            // The LF half of a CRLF pair: the CR already
                            // contributed this newline.
                            self.last_was_plain_enter = false;
                            continue;
                        }
                        if let Some(c) = plain_text_char(key) {
                            paste_text.push(c);
                            self.last_was_plain_enter = false;
                        } else if is_plain_enter(key) || is_line_feed_chord(key) {
                            paste_text.push('\n');
                            self.last_was_plain_enter = is_cr_enter(key);
                            self.last_plain_enter_at = self.last_was_plain_enter.then(Instant::now);
                        } else if is_plain_tab(key) {
                            paste_text.push('\t');
                            self.last_was_plain_enter = false;
                        } else {
                            self.last_was_plain_enter = false;
                        }
                        // Other keys inside a paste are not payload (the
                        // gate's collect_paste drops them too).
                        if paste_text.len() >= CONSOLE_PASTE_CHUNK_BYTES {
                            flush_paste_chunk(&mut paste_text, &mut out);
                        }
                        continue;
                    }
                    if let Some(c) = plain_text_char(key) {
                        run_events.push(event);
                        run_text.push(c);
                        self.last_was_plain_enter = false;
                        continue;
                    }
                    if is_lf_chord(key) && self.has_recent_plain_enter() {
                        // Stray LF chord after a CR that already terminated
                        // its batch (the CR was emitted as a submit key):
                        // swallow it so the prompt does not get a second,
                        // spurious line break.
                        self.last_was_plain_enter = false;
                        continue;
                    }
                    if is_plain_enter(key) || is_line_feed_chord(key) {
                        // An Enter with nothing but releases behind it is the
                        // final effective event of the batch: the user pressed
                        // Enter to submit, not to paste a newline. Folding it
                        // into the printable run would produce
                        // `Paste("text\n")`, and the editor would insert a
                        // line break instead of dispatching the submission.
                        // Flush the run before the Enter and keep the Enter as
                        // its own Key event. An Enter with content after it is
                        // an internal newline (a multiline paste) and stays
                        // part of the run.
                        let followed_by_lf = last_lf_chord.is_some_and(|at| at >= index);
                        let has_following_content = last_effective.is_some_and(|at| at >= index);
                        if followed_by_lf || has_following_content {
                            run_events.push(event.clone());
                            run_text.push('\n');
                        } else if is_cr_enter(key)
                            && self.pending_enter.is_none()
                            && !run_text.is_empty()
                        {
                            // A batch-final CR can still be the first half of a
                            // CRLF split across batches. Flush the text now and
                            // hold the CR until the next batch (or the 40 ms
                            // deadline) decides submit vs newline.
                            flush_plain_run(&mut run_events, &mut run_text, &mut out);
                            self.pending_enter = Some(event.clone());
                            self.pending_enter_since = Some(Instant::now());
                        } else {
                            flush_plain_run(&mut run_events, &mut run_text, &mut out);
                            out.push(event.clone());
                        }
                        self.last_was_plain_enter = is_cr_enter(key);
                        self.last_plain_enter_at = self.last_was_plain_enter.then(Instant::now);
                        continue;
                    }
                    if is_plain_tab(key) {
                        run_events.push(event);
                        run_text.push('\t');
                        self.last_was_plain_enter = false;
                        continue;
                    }
                    flush_plain_run(&mut run_events, &mut run_text, &mut out);
                    self.last_was_plain_enter = false;
                    out.push(event);
                }
                Event::Paste(text) => {
                    if self.paste_open {
                        paste_text.push_str(text);
                        if paste_text.len() >= CONSOLE_PASTE_CHUNK_BYTES {
                            flush_paste_chunk(&mut paste_text, &mut out);
                        }
                    } else {
                        flush_plain_run(&mut run_events, &mut run_text, &mut out);
                        out.push(event);
                    }
                    self.last_was_plain_enter = false;
                }
                _ => {
                    flush_plain_run(&mut run_events, &mut run_text, &mut out);
                    if self.paste_open && !paste_text.is_empty() {
                        flush_paste_chunk(&mut paste_text, &mut out);
                    }
                    out.push(event);
                }
            }
        }
        flush_plain_run(&mut run_events, &mut run_text, &mut out);
        if self.paste_open && paste_text.len() >= CONSOLE_PASTE_CHUNK_BYTES {
            flush_paste_chunk(&mut paste_text, &mut out);
        }
        if self.paste_open {
            self.paste_buffer = paste_text;
        }
        out
    }
}

fn flush_paste_chunk(text: &mut String, out: &mut Vec<Event>) {
    if !text.is_empty() {
        out.push(Event::Paste(std::mem::take(text)));
    }
}

fn flush_plain_run(run_events: &mut Vec<Event>, run_text: &mut String, out: &mut Vec<Event>) {
    if run_text.is_empty() {
        run_events.clear();
        return;
    }
    let chars = run_text.chars().count();
    if chars >= CONSOLE_BURST_MIN_CHARS || run_text.contains('\n') {
        out.push(Event::Paste(std::mem::take(run_text)));
    } else {
        out.append(run_events);
    }
    run_events.clear();
    run_text.clear();
}

/// A plain (or SHIFT-composed) printable key. CONTROL/ALT chords are never
/// text: they are keybindings (word motion, editor actions) or terminal
/// sequences and must reach the gate untouched.
fn plain_text_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}

/// A key that the printable-burst collector treats as paste payload (and may
/// therefore consume/drop after the run's byte cap).
fn is_burst_payload_key(key: &KeyEvent) -> bool {
    plain_text_char(key).is_some()
        || is_plain_enter(key)
        || is_line_feed_chord(key)
        || is_plain_tab(key)
}

fn is_plain_enter(key: &KeyEvent) -> bool {
    (matches!(key.code, KeyCode::Enter)
        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL))
        || (matches!(key.code, KeyCode::Char('\r') | KeyCode::Char('\n'))
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL))
}

/// The CR half of a console CRLF pair: a plain Enter/`\r` record.
fn is_cr_enter(key: &KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n')
    ) && key.modifiers.is_empty()
}

/// The LF half of a console CRLF pair. ConPTY's non-VT input mode has no `\n`
/// key: it synthesizes a Ctrl+Enter record for the byte (crossterm mirrors
/// the control state, see `stdin_buffer::resolve_console_line_feed`), which
/// the gate later rewrites to the `ctrl+j` LF shape. Accept both spellings.
fn is_lf_chord(key: &KeyEvent) -> bool {
    (key.code == KeyCode::Enter && key.modifiers == KeyModifiers::CONTROL)
        || (key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL)
}

fn is_line_feed_chord(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL
}

fn is_plain_tab(key: &KeyEvent) -> bool {
    key.code == KeyCode::Tab && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
}

/// Match a bracketed-paste marker (`marker` is `[digits]~`, e.g. `[200~`)
/// starting at `start`, accepting the spellings the Windows console
/// produces:
///
/// * `Esc`, `[`, `2`, `0`, `0`, `~` (crossterm's byte parser path);
/// * `Alt+[`, `2`, `0`, `0`, `~` (the `INPUT_RECORD` path folds the record
///   that carries ESC into the following `[`);
/// * `[`, `2`, `0`, `0`, `~` (an ESC record the console dropped entirely).
///
/// Releases between presses are skipped and consumed with the marker.
fn bracket_marker_end(
    events: &[Event],
    start: usize,
    marker: &[u8],
    allow_bare: bool,
) -> Option<usize> {
    let mut presses: Vec<(usize, &KeyEvent)> = Vec::with_capacity(marker.len() + 2);
    let mut index = start;
    while index < events.len() && presses.len() < marker.len() + 2 {
        match &events[index] {
            Event::Key(key) if key.kind == KeyEventKind::Release => {
                index += 1;
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                presses.push((index, key));
                index += 1;
            }
            _ => break,
        }
    }
    let digits = &marker[1..];
    // Esc + '[' + digits.
    if presses.len() >= digits.len() + 2 {
        let esc = presses[0].1;
        let bracket = presses[1].1;
        if esc.code == KeyCode::Esc
            && esc.modifiers.is_empty()
            && bracket.code == KeyCode::Char('[')
            && !bracket
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && keys_match_digits(&presses[2..], digits)
        {
            let last = presses[1 + digits.len()].0;
            return Some(advance_releases(events, last + 1));
        }
    }
    // Bare digits + '~': the console can drop the whole `ESC [` prefix of
    // the closing marker (not just the ESC record), leaving `2 0 1 ~` in the
    // payload. Only accepted where the caller allows it (inside an open
    // paste); a literal `[200~` in pasted text must stay text.
    if allow_bare && presses.len() >= digits.len() && keys_match_digits(&presses[..], digits) {
        let last = presses[digits.len() - 1].0;
        return Some(advance_releases(events, last + 1));
    }
    // '[' (plain or ALT-folded) + digits.
    if allow_bare && presses.len() > digits.len() {
        let bracket = presses[0].1;
        let bracket_ok = bracket.code == KeyCode::Char('[')
            && !bracket.modifiers.intersects(KeyModifiers::CONTROL)
            && (bracket.modifiers.is_empty() || bracket.modifiers == KeyModifiers::ALT);
        if bracket_ok && keys_match_digits(&presses[1..], digits) {
            let last = presses[digits.len()].0;
            return Some(advance_releases(events, last + 1));
        }
    }
    None
}

/// Start index of the last end marker (`ESC [ 2 0 1 ~`) in `events` whose
/// suffix is empty (the marker ends the batch) or begins with a line ending
/// (the Enter that followed the paste), accepting every spelling
/// [`bracket_marker_end`] accepts.
///
/// While a bracketed paste is open, an end marker followed by more payload is
/// literal text; only such a terminal marker may close the paste. Scanning
/// backwards keeps the cost linear in the batch and, unlike calling
/// `bracket_marker_end` at every index, allocates nothing for the hundreds of
/// thousands of records a paste can carry.
fn last_paste_terminator_start(events: &[Event]) -> Option<usize> {
    const END: &[u8] = b"[201~";
    let digits = &END[1..]; // `201~`
    let last_digit = *digits.last()?;
    let mut index = events.len();
    while index > 0 {
        index -= 1;
        let Event::Key(key) = &events[index] else {
            continue;
        };
        if key.kind != KeyEventKind::Press || key.code != KeyCode::Char(last_digit as char) {
            continue;
        }
        // Collect the presses ending here, newest first, skipping the release
        // records the console interleaves.
        let mut presses: [Option<(usize, &KeyEvent)>; 8] = [None; 8];
        let mut count = 0usize;
        let mut cursor = index + 1;
        while cursor > 0 && count < presses.len() {
            cursor -= 1;
            match &events[cursor] {
                Event::Key(key) if key.kind == KeyEventKind::Release => continue,
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    presses[count] = Some((cursor, key));
                    count += 1;
                }
                _ => break,
            }
        }
        let digits_ok = digits.iter().rev().enumerate().all(|(offset, byte)| {
            presses
                .get(offset)
                .and_then(|entry| *entry)
                .is_some_and(|(_, key)| {
                    (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                        && matches!(key.code, KeyCode::Char(c) if c == *byte as char)
                })
        });
        if !digits_ok {
            continue;
        }
        // Prefer `ESC [` + digits, then `[` + digits (plain or ALT-folded),
        // then the bare digits spelling.
        let start = if let Some((bracket_index, bracket)) =
            presses.get(digits.len()).and_then(|entry| *entry)
        {
            let bracket_ok = bracket.code == KeyCode::Char('[')
                && !bracket.modifiers.intersects(KeyModifiers::CONTROL)
                && (bracket.modifiers.is_empty() || bracket.modifiers == KeyModifiers::ALT);
            if bracket_ok {
                if let Some((escape_index, escape)) =
                    presses.get(digits.len() + 1).and_then(|entry| *entry)
                {
                    if escape.code == KeyCode::Esc && escape.modifiers.is_empty() {
                        escape_index
                    } else {
                        bracket_index
                    }
                } else {
                    bracket_index
                }
            } else {
                presses[digits.len() - 1]?.0
            }
        } else {
            presses[digits.len() - 1]?.0
        };
        // A marker with payload after it is an inner marker, not the
        // terminator. Only the chunk-final marker, or one immediately followed
        // by a line ending, closes the paste.
        let next = advance_releases(events, index + 1);
        let suffix_is_line_ending = events.get(next).is_some_and(
            |event| matches!(event, Event::Key(key) if is_cr_enter(key) || is_lf_chord(key)),
        );
        if next >= events.len() || suffix_is_line_ending {
            return Some(start);
        }
    }
    None
}

fn keys_match_digits(presses: &[(usize, &KeyEvent)], digits: &[u8]) -> bool {
    presses.len() >= digits.len()
        && presses
            .iter()
            .take(digits.len())
            .zip(digits)
            .all(|((_, key), byte)| {
                (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && matches!(key.code, KeyCode::Char(c) if c == *byte as char)
            })
}

/// Index at which a suffix of `events` starts that is a proper prefix of a
/// bracketed-paste marker (`marker` is `[200~` / `[201~`). Returns `None`
/// when the batch ends with unrelated presses or a complete marker (the
/// complete case is consumed by [`bracket_marker_end`]).
fn marker_prefix_suffix(events: &[Event], marker: &[u8]) -> Option<usize> {
    let mut presses: Vec<(usize, &KeyEvent)> = Vec::new();
    for (index, event) in events.iter().enumerate().rev() {
        if let Event::Key(key) = event {
            if key.kind == KeyEventKind::Press {
                presses.push((index, key));
                if presses.len() > marker.len() + 2 {
                    break;
                }
            }
        }
    }
    presses.reverse();
    let digits = &marker[1..];
    for start in 0..presses.len() {
        let seq = &presses[start..];
        if seq.is_empty() {
            continue;
        }
        let base = if seq[0].1.code == KeyCode::Esc && seq[0].1.modifiers.is_empty() {
            if seq.len() == 1 {
                return Some(seq[0].0);
            }
            if !matches!(seq[1].1.code, KeyCode::Char('[')) {
                continue;
            }
            2
        } else if seq[0].1.code == KeyCode::Char('[')
            && !seq[0].1.modifiers.intersects(KeyModifiers::CONTROL)
            && (seq[0].1.modifiers.is_empty() || seq[0].1.modifiers == KeyModifiers::ALT)
        {
            1
        } else {
            continue;
        };
        if seq.len() < base {
            continue;
        }
        let mut matched = 0usize;
        while matched < digits.len()
            && base + matched < seq.len()
            && matches!(seq[base + matched].1.code, KeyCode::Char(c) if c == digits[matched] as char)
            && (seq[base + matched].1.modifiers.is_empty()
                || seq[base + matched].1.modifiers == KeyModifiers::SHIFT)
        {
            matched += 1;
        }
        if base + matched == seq.len() && matched < digits.len() {
            return Some(seq[0].0);
        }
    }
    None
}

fn advance_releases(events: &[Event], mut index: usize) -> usize {
    while matches!(
        events.get(index),
        Some(Event::Key(key)) if key.kind == KeyEventKind::Release
    ) {
        index += 1;
    }
    index
}

impl PrintableBurst {
    /// Flush threshold inside one quiet run. 256 KiB keeps a 10k-line
    /// (339 KB) paste to two bounded chunks; the editor folds each into its
    /// own marker and the event loop can render between them.
    pub const FLUSH_BYTES: usize = 256 * 1024;
    /// Maximum time a multi-press run may stay unflushed. A terminal that
    /// trickles a paste one record at a time never produces the quiet gap the
    /// old collector waited for, so without this deadline the whole paste sat
    /// invisible in `text` until the sender stopped.
    pub const FLUSH_INTERVAL: Duration = Duration::from_millis(50);
    /// Hard per-run cap: beyond 64 MiB the run is truncated with an explicit
    /// notice instead of growing without bound.
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;
    /// Quiet window after a single press before it is replayed as a key. Keeps
    /// ordinary typing/keybindings exact while giving a fast terminal a chance
    /// to deliver the second character of a paste.
    pub const SINGLE_QUIET: Duration = Duration::from_millis(6);
    /// Quiet window after a multi-key run whose drained batch is already
    /// complete (the input queue is empty). PIR-TUI-026: a tool/terminal that
    /// writes a whole short payload in one go (one console batch, one
    /// bracketed paste) is DONE when it stops; waiting [`Self::RUN_QUIET`]
    /// there delayed the insertion and paint by ~140 ms (measured) while
    /// upstream pi inserts and paints a complete batch in 17-30 ms
    /// (`stdin-buffer.ts:200-279` dispatches each complete sequence
    /// immediately; `terminal.ts:240-266` forwards them one by one, and the
    /// 16 ms `requestRender` clamp is the only wait). One frame is that
    /// whole-batch settle window: a second read inside it still joins the
    /// same run, so a terminal that splits a paste across adjacent batches
    /// keeps its one-insertion coalescing.
    pub const BATCH_QUIET: Duration = Duration::from_millis(16);
    /// Quiet window for a multi-key run that keeps receiving payload across
    /// drains (a slow paste: the terminal or winpty pauses between console
    /// records). A human cannot produce the second character inside
    /// [`Self::SINGLE_QUIET`], so once a run has two presses it is machine
    /// input; this longer window keeps coalescing its continuation chunks
    /// into one insertion and is also the "still hot" bound that lets a
    /// pasted newline/tab join the run. It is NOT the tail wait after a
    /// complete batch — that is [`Self::BATCH_QUIET`].
    pub const RUN_QUIET: Duration = Duration::from_millis(120);
    /// A newline joins the run only while the previous key is this recent.
    pub const NEWLINE_GAP: Duration = Duration::from_millis(25);

    pub fn new() -> Self {
        Self {
            text: String::new(),
            single: None,
            last_was_enter: false,
            presses: 0,
            last_at: Instant::now(),
            last_flush_at: Instant::now(),
            total_bytes: 0,
            chunks: 0,
            truncated: false,
            drop_remaining: false,
            has_line_break: false,
            blocked_by: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.presses > 0
    }

    /// Diagnostic: the event that ended the last non-empty run.
    pub fn blocked_by(&self) -> Option<&str> {
        self.blocked_by.as_deref()
    }

    /// Time until the next flush decision, for the loop's poll timeout.
    ///
    /// A multi-key run waits only [`Self::BATCH_QUIET`] (one frame) for its
    /// drained batch to be complete, and never past [`Self::FLUSH_INTERVAL`]
    /// while it keeps receiving payload — PIR-TUI-026: the old
    /// [`Self::RUN_QUIET`] wait slept through the deadline at which
    /// [`Self::should_flush`] would already have released a complete batch.
    pub fn time_until_flush(&self, now: Instant) -> Option<Duration> {
        if self.presses == 0 {
            return None;
        }
        let quiet = if self.presses == 1 {
            Self::SINGLE_QUIET
        } else {
            Self::BATCH_QUIET
        };
        let mut wait = quiet.saturating_sub(now.saturating_duration_since(self.last_at));
        if self.presses > 1 {
            let interval = Self::FLUSH_INTERVAL
                .saturating_sub(now.saturating_duration_since(self.last_flush_at));
            wait = wait.min(interval);
        }
        Some(wait)
    }

    fn push_char(&mut self, c: char, key: &KeyEvent, now: Instant) {
        if self.presses == 0 {
            self.single = Some(*key);
            self.last_flush_at = now;
        }
        self.text.push(c);
        self.presses += 1;
        self.last_was_enter = false;
        self.last_at = now;
    }

    /// Absorb the printable run at the front of `queue`.
    ///
    /// Returns `true` when the run stopped at a non-absorbable event (the
    /// caller must flush before that event is processed). `allowed` is false
    /// while a selector/search/confirm owns the focus: those components read
    /// keys (not pastes), so the run must stay as keys.
    pub fn absorb(&mut self, queue: &mut VecDeque<Event>, now: Instant, allowed: bool) -> bool {
        if !allowed {
            if let Some(front) = queue.front() {
                self.blocked_by = Some(format!("{front:?}"));
                return true;
            }
            return false;
        }
        loop {
            if self.drop_remaining {
                let Some(front) = queue.front() else {
                    // The run paused/ended after the cap: reset so the next
                    // run starts clean instead of dropping future typing.
                    self.reset_run_state();
                    return false;
                };
                match front {
                    Event::Paste(_) => {
                        queue.pop_front();
                        continue;
                    }
                    Event::Key(key) if key.kind == KeyEventKind::Release => {
                        queue.pop_front();
                        continue;
                    }
                    Event::Key(key)
                        if (key.kind == KeyEventKind::Press
                            || key.kind == KeyEventKind::Repeat)
                            && is_burst_payload_key(key) =>
                    {
                        queue.pop_front();
                        continue;
                    }
                    // A non-payload key ends the capped run; dispatch it.
                    _ => {
                        self.reset_run_state();
                        return true;
                    }
                }
            }
            let Some(front) = queue.front() else {
                return false;
            };
            match front {
                // A batch coalescer (or crossterm's own bracketed-paste
                // parser) may already have turned a run into `Event::Paste`
                // chunks. Merge them into this run too: a slow producer
                // interleaves key batches and paste chunks, and flushing each
                // chunk separately was one editor insertion (and one
                // autocomplete snapshot) per 20 characters.
                Event::Paste(text) if !text.is_empty() => {
                    let text = text.clone();
                    queue.pop_front();
                    if self.presses == 0 {
                        self.last_flush_at = now;
                        self.single = None;
                    }
                    self.text.push_str(&text);
                    // A paste is machine input even if it carries one char:
                    // never replay a merged run as an original key.
                    self.presses = self
                        .presses
                        .saturating_add(text.chars().count().max(1))
                        .max(2);
                    self.last_was_enter = false;
                    self.has_line_break |= text.contains('\n');
                    self.last_at = now;
                    if self.text.len() >= Self::FLUSH_BYTES
                        || self.text.len() + self.total_bytes >= Self::MAX_BYTES
                    {
                        if self.text.len() + self.total_bytes >= Self::MAX_BYTES {
                            self.truncated = true;
                            self.drop_remaining = true;
                        }
                        return true;
                    }
                    continue;
                }
                // Releases carry no text: skip any that pair with the run.
                // (The gate rewrites the LF chord's press to `Char('j')` but
                // leaves its release as `Enter`, so matching codes is not
                // reliable; a release in an active printable run can only
                // belong to a press already absorbed.)
                Event::Key(key) if key.kind == KeyEventKind::Release && self.presses > 0 => {
                    queue.pop_front();
                }
                Event::Key(key)
                    if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat =>
                {
                    let plain_char = matches!(key.code, KeyCode::Char(_))
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    let line_feed =
                        key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL;
                    let carriage_return = key.code == KeyCode::Char('\r')
                        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL);
                    let enter = key.code == KeyCode::Enter
                        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL);
                    let tab = key.code == KeyCode::Tab
                        && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT);
                    // Whether a newline/tab is payload of the run rather than a
                    // key. A completed batch is flushed after
                    // [`Self::BATCH_QUIET`], so a run surviving this long is
                    // one still receiving payload across drains; RUN_QUIET is
                    // the cross-batch join bound, not the flush tail.
                    let hot = now.saturating_duration_since(self.last_at)
                        <= if self.presses > 1 {
                            Self::RUN_QUIET
                        } else {
                            Self::SINGLE_QUIET
                        };
                    if plain_char {
                        let KeyCode::Char(c) = key.code else {
                            unreachable!()
                        };
                        let key = *key;
                        queue.pop_front();
                        self.push_char(c, &key, now);
                        if self.text.len() >= Self::FLUSH_BYTES {
                            return true;
                        }
                        if self.text.len() + self.total_bytes >= Self::MAX_BYTES {
                            self.truncated = true;
                            self.drop_remaining = true;
                            return true;
                        }
                        continue;
                    }
                    if (enter || line_feed || carriage_return) && self.presses > 0 && hot {
                        // TUI-PERF2 P1-1: an Enter that is the last effective
                        // event of the queue is a submit, not paste payload.
                        // Absorbing it produced `Paste("text\n")` and the
                        // editor inserted a line break; leave it in the queue
                        // (blocked) so `flush` emits the run first and the
                        // loop dispatches the Enter as its own key. A later
                        // non-release event makes this an internal newline of
                        // a multiline paste and keeps it inside the run.
                        let only_releases_after = queue.iter().skip(1).all(|next| {
                            matches!(next, Event::Key(next_key) if next_key.kind == KeyEventKind::Release)
                        });
                        if only_releases_after {
                            self.blocked_by = Some(format!("{front:?} (final enter)"));
                            return true;
                        }
                        // A CRLF pair: the console may deliver Enter then the
                        // LF chord. Collapse the LF half to the same newline.
                        if !(line_feed && self.last_was_enter) {
                            self.text.push('\n');
                        }
                        self.presses += 1;
                        self.has_line_break = true;
                        self.last_was_enter = enter || carriage_return;
                        self.last_at = now;
                        queue.pop_front();
                        continue;
                    }
                    if tab && self.presses > 1 && hot {
                        // Pasted tabs are payload (the cleaner expands them to
                        // four spaces). A human Tab never has a multi-key run
                        // in progress, so the autocomplete action is safe.
                        self.text.push('\t');
                        self.presses += 1;
                        self.last_was_enter = false;
                        self.last_at = now;
                        queue.pop_front();
                        continue;
                    }
                    self.blocked_by = Some(format!("{front:?}"));
                    return true;
                }
                _ => {
                    self.blocked_by = Some(format!("{front:?}"));
                    return true;
                }
            }
        }
    }

    /// Whether the caller should flush now. `blocked` is the value returned
    /// by [`Self::absorb`], `queue_empty` says whether any event is still
    /// queued after absorption.
    pub fn should_flush(&self, now: Instant, blocked: bool, queue_empty: bool) -> bool {
        if self.presses == 0 {
            // A capped run whose payload has been drained still needs one
            // flush(finished = true) to reset the whole-run accounting.
            return self.truncated;
        }
        if self.truncated || self.text.len() >= Self::FLUSH_BYTES {
            return true;
        }
        // A slow paste keeps `last_at` fresh on every character; the flush
        // interval is measured from the start of the run instead.
        if self.presses > 1
            && now.saturating_duration_since(self.last_flush_at) >= Self::FLUSH_INTERVAL
        {
            return true;
        }
        if blocked {
            return true;
        }
        // PIR-TUI-026: a run whose drained batch is already complete flushes
        // at the next frame, not after [`Self::RUN_QUIET`]. A follow-up read
        // inside [`Self::BATCH_QUIET`] joins the run before this is evaluated,
        // so adjacent console batches of one paste still coalesce; only a
        // genuinely quiet run is released.
        queue_empty
            && now.saturating_duration_since(self.last_at)
                >= if self.presses == 1 {
                    Self::SINGLE_QUIET
                } else {
                    Self::BATCH_QUIET
                }
    }

    /// Forget the whole-run accounting. Called when a run truly ends (or when
    /// a capped run drains), never between the chunk flushes of one run.
    fn reset_run_state(&mut self) {
        self.total_bytes = 0;
        self.chunks = 0;
        self.truncated = false;
        self.drop_remaining = false;
        self.has_line_break = false;
        self.last_was_enter = false;
    }

    /// Hand the run to the normal input path. A one-press run is replayed as
    /// its original `Key`; everything else becomes one `Event::Paste` at the
    /// queue front. Returns what happened (the caller emits the large-paste
    /// notice when `finished && total_bytes` crossed the notice threshold).
    pub fn flush(&mut self, queue: &mut VecDeque<Event>, finished: bool) -> PrintableBurstOutcome {
        if self.presses == 0 {
            if finished {
                // A capped run may have drained its final chunk in a previous
                // flush; this empty flush is where the run truly ends. Report
                // the accumulated totals so the large-paste/truncation notice
                // still fires, then reset.
                let outcome = PrintableBurstOutcome {
                    pasted: false,
                    replayed_key: false,
                    bytes: 0,
                    finished: true,
                    truncated: self.truncated,
                    total_bytes: self.total_bytes,
                    chunks: self.chunks,
                };
                self.reset_run_state();
                return outcome;
            }
            return PrintableBurstOutcome::default();
        }
        let bytes = self.text.len();
        let outcome = if self.presses == 1 && !self.has_line_break {
            let Some(key) = self.single.take() else {
                self.text.clear();
                return PrintableBurstOutcome::default();
            };
            queue.push_front(Event::Key(key));
            // A replayed single press is dispatched as its key, so its text
            // must not survive into the NEXT run: otherwise a later multi-key
            // burst flushes the earlier keys a second time (`/`, pause,
            // `quit` used to become `Paste("/quit")` on top of the inserted
            // `/` → `//quit`).
            self.text.clear();
            PrintableBurstOutcome {
                pasted: false,
                replayed_key: true,
                bytes,
                finished,
                truncated: self.truncated,
                total_bytes: self.total_bytes,
                chunks: self.chunks,
            }
        } else {
            let text = std::mem::take(&mut self.text);
            queue.push_front(Event::Paste(text));
            self.total_bytes += bytes;
            self.chunks += 1;
            PrintableBurstOutcome {
                pasted: true,
                replayed_key: false,
                bytes,
                finished,
                truncated: self.truncated,
                total_bytes: self.total_bytes,
                chunks: self.chunks,
            }
        };
        self.presses = 0;
        self.single = None;
        self.has_line_break = false;
        self.last_flush_at = Instant::now();
        if finished {
            self.reset_run_state();
        }
        outcome
    }

    /// Drop an active run (focus changed to a component that must not receive
    /// a paste). A one-press run is replayed; a multi-key run is delivered as
    /// a paste so no typed content is lost.
    pub fn flush_now(&mut self, queue: &mut VecDeque<Event>) -> PrintableBurstOutcome {
        self.flush(queue, true)
    }
}

impl Default for PrintableBurst {
    fn default() -> Self {
        Self::new()
    }
}
