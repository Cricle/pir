use super::*;

// ---------------------------------------------------------------------------
// Event-level gate (pir's stand-in for the byte-level buffer)
// ---------------------------------------------------------------------------

/// The reply grammar's verdict on the gate's held run (see
/// [`StdinGate::settle_reply_run`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyRun {
    /// The run is not (and cannot become) a claimed reply: the sequence
    /// machinery owns it.
    Foreign,
    /// A recognized reply header whose string has not terminated: hold it
    /// (bounded by the sequence window and [`MAX_HELD_BYTES`]) and consume it
    /// whole when it does.
    Open,
    /// `len` bytes of the held run are a complete reply token: consume them
    /// (they are never dispatched) and keep looking at what trails.
    Token { len: usize },
}

/// Event-level escape-timeout gate: crossterm hands over already-parsed
/// events, so the gate reassembles the *bytes* those events stand for and
/// applies upstream's rules to them. The same reassembly recognizes the
/// bracketed-paste markers on Windows, where crossterm's record parser has no
/// paste handling (see [`Self::collect_paste`]), and the terminal replies the
/// console hands over as key records (see [`Self::settle_reply_run`]).
#[derive(Debug)]
pub struct StdinGate {
    pub(crate) held: Vec<u8>,
    pub(crate) held_events: VecDeque<Event>,
    /// Byte offset in `held` where each held event ends (parallel to
    /// `held_events`, the last entry is `held.len()`), so a claimed reply
    /// token can be dropped event-whole: units are never split.
    pub(crate) held_ends: Vec<usize>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) sequence_timeout: Duration,
    pub(crate) escape_timeout: Duration,
    pub(crate) detect_native_shift_enter: bool,
    pub(crate) shift_pressed: fn() -> bool,
    /// `Some(payload)` while a bracketed paste is open: the start marker
    /// arrived and the payload's bytes are collected here until the end
    /// marker (upstream `pasteMode` + `pasteBuffer`). An open paste has no
    /// deadline — only `ESC [ 2 0 1 ~` closes it — but its payload is capped
    /// at [`MAX_PASTE_BYTES`].
    pub(crate) paste: Option<Vec<u8>>,
    /// Claim ESC-less SGR mouse tails (`[<Cb;Cx;CyM|m`) as [`Event::Mouse`]
    /// (see the module docs). On by default on Windows, where crossterm drops
    /// the console record that carries the report's `ESC`; off elsewhere,
    /// where crossterm's byte parser synthesizes the mouse event itself and a
    /// held `[` would only delay typed text.
    pub(crate) claim_console_mouse: bool,
    /// The key-up partner of the last byte the console claim consumed. The
    /// console synthesizes one press and one release record per byte of a
    /// report; once the press that ended a run is claimed, its release no
    /// longer belongs to any run and must be swallowed with it (nothing else
    /// recognizes the record — it is a bare `M` key-up).
    ///
    /// SOUNDNESS: the match below is by key code only, so *a* same-code
    /// release is swallowed regardless of which press it belongs to. That is
    /// safe only while no consumer acts on [`KeyEventKind::Release`] events:
    /// the TUI input loop matches `Press` exclusively (`terminal.rs`), and
    /// everywhere else in the gate a release is ignored. If a Release
    /// consumer is ever added, this pairing must become exact (match by
    /// timestamp/code instead of "the next same-code release"), or that
    /// consumer would lose a key-up.
    pub(crate) pending_byte_release: Option<KeyCode>,
}

impl Default for StdinGate {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(DEFAULT_SEQUENCE_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_ESCAPE_TIMEOUT_MS),
        )
    }
}

impl StdinGate {
    /// A gate with explicit windows and no native Shift+Enter detection.
    pub fn new(sequence_timeout: Duration, escape_timeout: Duration) -> Self {
        Self {
            held: Vec::new(),
            held_events: VecDeque::new(),
            held_ends: Vec::new(),
            deadline: None,
            sequence_timeout,
            escape_timeout,
            detect_native_shift_enter: false,
            shift_pressed: native_shift_pressed,
            paste: None,
            claim_console_mouse: cfg!(windows),
            pending_byte_release: None,
        }
    }

    /// A gate with the Shift+Enter synthesis seam configured (upstream
    /// `shouldDetectNativeShiftEnter` + `isNativeModifierPressed("shift")`).
    pub fn with_native_shift_enter(
        sequence_timeout: Duration,
        escape_timeout: Duration,
        detect_native_shift_enter: bool,
        shift_pressed: fn() -> bool,
    ) -> Self {
        let mut gate = Self::new(sequence_timeout, escape_timeout);
        gate.detect_native_shift_enter = detect_native_shift_enter;
        gate.shift_pressed = shift_pressed;
        gate
    }

    /// A gate configured from the environment: `PI_TUI_ESC_TIMEOUT` (or the
    /// SSH default) plus the Apple Terminal / Windows Shift+Enter gate
    /// (upstream `setupStdinBuffer` + `forwardInputSequence`).
    pub fn from_env() -> Self {
        Self::with_native_shift_enter(
            Duration::from_millis(DEFAULT_SEQUENCE_TIMEOUT_MS),
            Duration::from_millis(escape_timeout_ms_from_env()),
            native_shift_detection_enabled(
                std::env::consts::OS,
                std::env::var("TERM_PROGRAM").ok().as_deref(),
            ),
            native_shift_pressed,
        )
    }

    /// Force the ESC-less console-mouse claim on or off (see
    /// [`Self::claim_console_mouse`]; the default is per platform). Tests use
    /// it to exercise the Windows shape on any host.
    pub fn with_console_mouse_claim(mut self, claim: bool) -> Self {
        self.claim_console_mouse = claim;
        self
    }

    /// Apply the configured native Shift+Enter synthesis to one event.
    ///
    /// Mirrors upstream `forwardInputSequence`'s short-circuit order: the
    /// platform gate is checked first, then the byte rule
    /// (`sequence === "\r"`), and only when both hold is the native provider
    /// consulted. A gate with detection disabled therefore never touches the
    /// platform API, for any event.
    pub(crate) fn synthesize_shift_enter_if_enabled(&self, event: Event) -> Event {
        if !self.detect_native_shift_enter
            || event_input_bytes(&event).as_deref() != Some(b"\r".as_slice())
        {
            return event;
        }
        synthesize_shift_enter(event, true, (self.shift_pressed)())
    }

    /// Feed one parsed event; returns the events to dispatch in order.
    pub fn push(&mut self, event: Event, now: Instant) -> Vec<Event> {
        // The key-up that pairs with the last byte the console claim consumed
        // goes with it: the console reports a report's bytes as press/release
        // pairs, so a release arriving with nothing held is that partner (the
        // claim already dispatched the byte it belonged to). Anything else
        // clears the expectation and takes the ordinary path.
        if let Some(code) = self.pending_byte_release.take() {
            if matches!(
                &event,
                Event::Key(key)
                    if key.kind == KeyEventKind::Release && key.code == code
            ) {
                return Vec::new();
            }
        }
        let event = resolve_console_line_feed(event);
        if self.paste.is_some() {
            // An open bracketed paste consumes raw text only: no Shift+Enter
            // synthesis and no sequence decode — the end marker closes it.
            return self.collect_paste(event, now);
        }
        let mut out = Vec::new();
        let event = self.synthesize_shift_enter_if_enabled(event);
        // An in-flight console mouse tail (Windows: the report's ESC record
        // was dropped by crossterm, so the run is plain `Char` events). The
        // console synthesizes one key *press* record per byte, each followed
        // by its key-up record; the release carries no byte and must not end
        // the run.
        if self.claim_console_mouse && classify_sgr_mouse_tail(&self.held) == SgrMouseTail::Open {
            if let Some(bytes) = mouse_tail_bytes(&event) {
                self.pending_byte_release = key_code_of(&event);
                if self.hold_bytes(bytes, event) {
                    // The claimed run outgrew any report shape: release the
                    // staged events as ordinary input and forget the pending
                    // key-up (the press is no longer part of a claimed report).
                    self.pending_byte_release = None;
                    return self.flush_held();
                }
                out.extend(self.settle_mouse_run(now));
                return out;
            }
            if is_key_release(&event) {
                return out;
            }
            // Not mouse material (a key chord, an already-parsed sequence, a
            // non-character event): release the run as its typed events and
            // dispatch this event through the ordinary path below.
            out.extend(self.flush_held());
        }
        if self.held.is_empty() {
            if is_bare_escape(&event) {
                self.hold_bytes(vec![ESC], event);
                self.deadline = Some(now + self.escape_timeout);
                return out;
            }
            // A single typed `[` may be the start of an ESC-less mouse
            // report: hold it for the sequence window (a report's records
            // reach the gate one console read at a time, inside that
            // window; a `[` that goes nowhere is released by it, and any
            // byte that cannot continue a report releases it at once).
            if self.claim_console_mouse
                && mouse_tail_bytes(&event).as_deref() == Some(b"[".as_slice())
            {
                self.pending_byte_release = key_code_of(&event);
                self.hold_bytes(vec![b'['], event);
                self.deadline = Some(now + self.sequence_timeout);
                return out;
            }
            out.push(event);
            return out;
        }
        // A multi-byte character is ONE key event, not a run of single-byte
        // keys: never feed its UTF-8 bytes into the escape-sequence walk.
        // A held ESC would turn `ESC` + the first UTF-8 byte into a legacy
        // meta chord (`decode_legacy_meta`) and the continuation bytes into
        // further garbage, losing/mangling IME-committed text. Release the
        // held prefix as its own key(s) and dispatch the character whole.
        if !self.held.is_empty() && is_multibyte_char_event(&event) {
            out.extend(self.flush_held());
            out.push(event);
            return out;
        }
        match event_input_bytes(&event) {
            // An already-parsed sequence (arrow, BackTab, mouse, paste, focus)
            // ends the held prefix: upstream splits `ESC ESC [A` into ESC and
            // the sequence.
            None => {
                // A key release carries no byte: the console's per-byte record
                // synthesis pairs every press with its release, so ignoring it
                // keeps the held run (ESC window, reply claim, mouse tail)
                // assembling instead of splitting on every key-up.
                if is_key_release(&event) {
                    return out;
                }
                out.extend(self.flush_held());
                out.push(self.synthesize_shift_enter_if_enabled(event));
            }
            Some(bytes) => {
                if self.hold_bytes(bytes, event) {
                    // Over the cap the run can no longer become any recognized
                    // sequence or reply: release it as ordinary input instead
                    // of waiting for a terminator that will never come.
                    out.extend(self.flush_held());
                } else {
                    out.extend(self.settle_reply_run(now));
                }
            }
        }
        out
    }

    /// Stage one event's bytes as the held run's next unit. Returns `true`
    /// when the run has outgrown [`MAX_HELD_BYTES`] or [`MAX_HELD_EVENTS`]:
    /// the caller must then release it as ordinary input ([`Self::flush_held`])
    /// instead of letting it wait for a terminator — every byte of an open run
    /// refreshes its deadline, so without this cap it would grow for as long
    /// as the stream continues.
    pub(crate) fn hold_bytes(&mut self, bytes: Vec<u8>, event: Event) -> bool {
        self.held.extend_from_slice(&bytes);
        self.held_events.push_back(event);
        self.held_ends.push(self.held.len());
        self.held_over_cap()
    }

    /// Whether the held run exceeds its byte or event cap.
    pub(crate) fn held_over_cap(&self) -> bool {
        self.held.len() > MAX_HELD_BYTES || self.held_events.len() > MAX_HELD_EVENTS
    }

    /// Apply the terminal-reply grammar to the held run
    /// ([`Self::classify_reply_run`]) and act on its verdict. Returns the
    /// events to dispatch.
    ///
    /// The rule: a run is a *claimed reply* exactly when the walker in
    /// [`crate::terminal_reply`] recognizes it — a device-attributes answer
    /// (`ESC [ ? `…`c` / `ESC [ > `…`c`), or a control string whose header is
    /// one of the reply headers (OSC 10/11/4/7501, XTVersion `ESC P >|`, Kitty
    /// `ESC _G k=n;`) that has terminated, was cancelled, or is still waiting
    /// for its terminator (`ReplyScan::Open`). The header needs the run's own
    /// `ESC`; a run without one is never claimed (see the module docs: the
    /// console's ESC-stripped tail is indistinguishable from typing).
    ///
    /// Everything else is handed to the sequence machinery unchanged. That is
    /// what keeps the gate's pre-existing behavior: a bare `ESC`, `ESC [`, an
    /// arrow `ESC [ A`, a paste marker `ESC [ 2 0 0 ~`, an Alt chord `ESC x`,
    /// `ESC ] 12` — none of those is a recognized reply header, and the two
    /// fragments that are prefixes of one (`ESC [ ? 6 1 ; 6`, `ESC ] 1`) stay
    /// with the sequence machinery, which holds them for its own window and
    /// resolves them by upstream's rules (an unparseable partial is dropped, a
    /// control-string prefix becomes the Alt chord plus its tail).
    ///
    /// Claimed reply bytes are never dispatched: a terminal answers the
    /// startup color query with up to 19 replies, and upstream consumes *every*
    /// reply string out of its stdin buffer, whether or not it is a color reply.
    pub(crate) fn settle_reply_run(&mut self, now: Instant) -> Vec<Event> {
        loop {
            match self.classify_reply_run() {
                ReplyRun::Token { len } => {
                    let dropped = self.drop_held_bytes(len);
                    if self.held.is_empty() {
                        self.deadline = None;
                        return Vec::new();
                    }
                    if dropped == 0 {
                        // Defensive: the claimed token does not end on an event
                        // boundary (a multi-byte key event straddles it), so it
                        // cannot be dropped unit-whole — hand the rest to the
                        // sequence machinery rather than spin here.
                        return self.settle_sequence_run(now);
                    }
                    // The bytes behind the token may hold another reply (a
                    // coalesced batch), or ordinary input.
                    continue;
                }
                ReplyRun::Open => {
                    // A run past the cap cannot be a terminal reply any more
                    // (nothing real is this large): release it as ordinary
                    // input — the path a run that cannot begin a recognized
                    // reply takes — rather than refresh a deadline that its
                    // own growth may keep pushing away forever.
                    if self.held_over_cap() {
                        return self.flush_held();
                    }
                    // The same window the sequence machinery would have given
                    // this run (its own would expire the string of a reply that
                    // is still arriving), refreshed by every byte that lands:
                    // a claimed string is therefore never released earlier than
                    // it would have been before the claim existed.
                    self.deadline = Some(now + self.sequence_timeout);
                    return Vec::new();
                }
                ReplyRun::Foreign => return self.settle_sequence_run(now),
            }
        }
    }

    /// Classify the held run against the reply grammar. A run that is not
    /// (and cannot become) reply material is [`ReplyRun::Foreign`].
    pub(crate) fn classify_reply_run(&self) -> ReplyRun {
        // Every recognized reply header starts at the run's own `ESC`
        // (`is_control_string` in `has_terminal_reply_header`, and the
        // `ESC [ ?`/`ESC [ >` prefix in `device_attributes_reply_len`), so a
        // run that does not start with one can never be a claim. No
        // synthesized `ESC`: a run without it is a console tail whose ESC
        // crossterm already dropped, and the remaining bytes are
        // indistinguishable from typed text (see the module docs).
        if self.held.first() != Some(&ESC) {
            return ReplyRun::Foreign;
        }
        match scan_reply(&self.held) {
            ReplyScan::Complete { len }
            | ReplyScan::Cancelled { len }
            | ReplyScan::Aborted { len } => ReplyRun::Token { len },
            ReplyScan::Open => ReplyRun::Open,
            ReplyScan::NotAReply => ReplyRun::Foreign,
        }
    }

    /// Upstream's sequence rules, applied to a run the reply grammar did not
    /// claim.
    pub(crate) fn settle_sequence_run(&mut self, now: Instant) -> Vec<Event> {
        match is_complete_sequence(&self.held) {
            SequenceStatus::Complete => self.complete_held(now),
            SequenceStatus::Incomplete => {
                self.deadline = Some(now + self.sequence_timeout);
                Vec::new()
            }
            SequenceStatus::NotEscape => self.flush_held(),
        }
    }

    /// The console-mouse claim's state machine, applied after a byte landed in
    /// an ESC-less `[<…` run (see the module docs). Returns the events to
    /// dispatch.
    ///
    /// * [`SgrMouseTail::Open`] — hold: every plausible prefix (a lone `[`
    ///   included) waits out the sequence window, and each arriving byte
    ///   re-arms it. The console hands the report's records to crossterm one
    ///   read at a time and the gaps between them exceed the 10 ms escape
    ///   window — a `[` held for only that window is flushed as typing and the
    ///   rest of the report lands in the editor as literal text (measured on
    ///   the ConPTY by `scripts/tui_conpty/scenarios/s34_console_mouse_no_typing.py`,
    ///   where the 10 ms default failed and a longer window passed).
    /// * [`SgrMouseTail::Complete`] — decode with the shared SGR decoder and
    ///   emit the `Event::Mouse`. A complete shape outside crossterm's button
    ///   grammar (an unknown button code) is not dropped: the staged events
    ///   are released unchanged.
    /// * [`SgrMouseTail::Invalid`] — the run is ordinary input: released
    ///   unchanged, immediately (never held to the window, never swallowed).
    pub(crate) fn settle_mouse_run(&mut self, now: Instant) -> Vec<Event> {
        match classify_sgr_mouse_tail(&self.held) {
            SgrMouseTail::Open => {
                if self.held_over_cap() {
                    // No mouse report is this large: release the run as the
                    // typed input it must be (including the pending key-up,
                    // whose press is dispatched with the rest).
                    self.pending_byte_release = None;
                    return self.flush_held();
                }
                self.deadline = Some(now + self.sequence_timeout);
                Vec::new()
            }
            SgrMouseTail::Complete => match decode_sgr_mouse_tail(&self.held) {
                Some(mouse) => {
                    self.take_held();
                    vec![Event::Mouse(mouse)]
                }
                None => self.flush_held(),
            },
            SgrMouseTail::Invalid => self.flush_held(),
            // Defensive: only `Open` runs are ever held under the claim, so a
            // NotTail run reaches the sequence machinery instead.
            SgrMouseTail::NotTail => self.settle_sequence_run(now),
        }
    }

    /// Drop the first `len` bytes of the held run, together with the events
    /// that spell them (those bytes are claimed reply bytes and must never be
    /// dispatched). Returns how many bytes were dropped; an event is never
    /// split, so a token end inside one leaves that event for the caller.
    pub(crate) fn drop_held_bytes(&mut self, len: usize) -> usize {
        let mut dropped = 0;
        while dropped < len {
            let Some(end) = self.held_ends.first().copied() else {
                break;
            };
            if end > len {
                break;
            }
            dropped = end;
            self.held_ends.remove(0);
            self.held_events.pop_front();
        }
        self.held.drain(..dropped);
        for end in &mut self.held_ends {
            *end -= dropped;
        }
        dropped
    }

    /// Events whose window expired by `now` (upstream's timer callback).
    pub fn flush_due(&mut self, now: Instant) -> Vec<Event> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            return self.flush_expired();
        }
        Vec::new()
    }

    /// Flush everything still held (loop teardown). An open bracketed paste is
    /// not affected (upstream `flush()` leaves `pasteBuffer` alone): an
    /// unterminated paste is never typed and its payload goes away with the
    /// loop.
    pub fn flush_all(&mut self) -> Vec<Event> {
        self.deadline = None;
        self.pending_byte_release = None;
        self.flush_expired()
    }

    /// The held prefix (diagnostics/tests).
    pub fn held(&self) -> &[u8] {
        &self.held
    }

    /// The pending flush deadline, when bytes are held (the sequence window a
    /// partial escape sequence is waiting out). The event loop clamps its poll
    /// timeout to this so a held ESC/sequence tail still flushes on its own
    /// schedule — a longer idle wait must never delay it.
    pub fn pending_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Whether a bracketed paste is open — its start marker arrived and the
    /// end marker is still outstanding (diagnostics/tests).
    pub fn paste_open(&self) -> bool {
        self.paste.is_some()
    }

    pub(crate) fn take_held(&mut self) -> (Vec<u8>, VecDeque<Event>) {
        self.deadline = None;
        self.held_ends.clear();
        (
            std::mem::take(&mut self.held),
            std::mem::take(&mut self.held_events),
        )
    }

    /// Upstream's expiry flush, resolved to the events its key layer would
    /// produce: a bare ESC is Escape, a two-byte control-string prefix is an
    /// Alt chord, a longer control-string prefix replays its tail as keys, and
    /// an unparseable multi-byte partial is dropped.
    ///
    /// A claimed reply string that never terminated expires here too: for a
    /// control string that is upstream's Alt-prefix split (so `Alt+]` typing is
    /// not eaten), for anything else the staged events are released.
    ///
    /// A console mouse tail that never completed is released as its staged
    /// events as well: the claim exists to turn a report into a mouse event,
    /// and a run that stopped mid-report is the user's `[<…` typing — it must
    /// never be swallowed.
    pub(crate) fn flush_expired(&mut self) -> Vec<Event> {
        let (held, events) = self.take_held();
        if held.is_empty() {
            return Vec::new();
        }
        if held == [ESC] {
            return events.into_iter().collect();
        }
        if held.len() == 2 {
            return decode_input_sequence(&held).unwrap_or_else(|| events.into_iter().collect());
        }
        if is_control_string(&held) {
            let mut out = decode_input_sequence(&held[..2])
                .unwrap_or_else(|| events.front().cloned().into_iter().collect::<Vec<_>>());
            out.extend(events.into_iter().skip(2));
            return out;
        }
        if self.claim_console_mouse && classify_sgr_mouse_tail(&held) != SgrMouseTail::NotTail {
            return events.into_iter().collect();
        }
        Vec::new()
    }

    pub(crate) fn flush_held(&mut self) -> Vec<Event> {
        self.deadline = None;
        let (held, events) = self.take_held();
        if held.is_empty() {
            return Vec::new();
        }
        if held == [ESC] {
            return events.into_iter().collect();
        }
        decode_input_sequence(&held).unwrap_or_else(|| events.into_iter().collect())
    }

    /// A complete sequence was assembled: decode it, or apply upstream's
    /// ESC+ESC restart when a new escape sequence follows.
    pub(crate) fn complete_held(&mut self, now: Instant) -> Vec<Event> {
        if self.held == BRACKETED_PASTE_START {
            // Bracketed-paste start (`ESC [ 2 0 0 ~`). Unix crossterm parses
            // this into `Event::Paste` before the gate ever sees it; its
            // Windows record parser has no paste handling, so the marker
            // arrives as separate key events and is recognized here. The
            // marker is not a key: nothing is dispatched, and the payload is
            // collected until the end marker.
            self.take_held();
            self.paste = Some(Vec::new());
            return Vec::new();
        }
        if self.held == NATIVE_SHIFT_ENTER_LEGACY {
            // Upstream's editor also accepts this Shift+F3-shaped sequence as
            // a newline (`components/editor.ts:895`). The mapping is
            // intentionally shadowing: the gate treats Shift+F3 as Shift+Enter
            // exactly like upstream, which never sees the raw F3 key.
            self.take_held();
            return vec![Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::SHIFT,
            ))];
        }
        if self.held == [ESC, ESC] {
            let mut events: VecDeque<Event> = std::mem::take(&mut self.held_events);
            self.held_ends.clear();
            self.held.clear();
            let first = events.pop_front();
            if let Some(second) = events.pop_front() {
                self.held.push(ESC);
                self.held_events.push_back(second);
                self.held_ends.push(1);
                self.deadline = Some(now + self.escape_timeout);
            }
            return first.into_iter().collect();
        }
        // Complete but outside the modeled subset: upstream's key layer
        // resolves those to no key at all, so the staged events are dropped
        // with the sequence (they were never dispatched).
        let (held, _events) = self.take_held();
        decode_input_sequence(&held).unwrap_or_default()
    }

    /// Collect one event of an open bracketed paste (upstream `pasteMode`):
    /// the payload is raw bytes and `ESC [ 2 0 1 ~` ends it, or
    /// [`MAX_PASTE_BYTES`] caps it.
    ///
    /// No deadline runs while the paste is open (upstream sets no timer for
    /// `pasteMode`), so the payload may arrive over any span of time — but it
    /// is bounded: an unterminated paste must not grow without limit. Nothing
    /// is dispatched as a keystroke: the payload leaves as one
    /// [`Event::Paste`] once the end marker arrives (or once the cap is
    /// reached). Console-level events (resize, mouse, focus) are not paste
    /// content and pass through immediately; a key whose bytes cannot be
    /// reconstructed (arrows, function keys, Alt/Ctrl chords, key releases) is
    /// dropped — it was never plain text and must not be typed.
    pub(crate) fn collect_paste(&mut self, event: Event, now: Instant) -> Vec<Event> {
        let mut out = Vec::new();
        if let Event::Key(key) = &event {
            let Some(bytes) = paste_payload_bytes(key) else {
                return out;
            };
            self.append_paste_bytes(bytes, now, &mut out);
            return out;
        }
        if let Event::Paste(text) = &event {
            // A Unix `Event::Paste` cannot nest inside a gate-collected paste
            // (crossterm consumes both markers itself); its text is payload
            // either way, faithful to the byte model.
            self.append_paste_bytes(text.as_bytes().to_vec(), now, &mut out);
            return out;
        }
        // Resize / mouse / focus: console-level, not paste content.
        out.push(event);
        out
    }

    /// Append payload bytes and close the paste once the end marker is in
    /// range (upstream `finishPaste`), or once the payload reached
    /// [`MAX_PASTE_BYTES`].
    ///
    /// The cap is a deliberate deviation from upstream (`stdin-buffer.ts`
    /// grows `pasteBuffer` until the terminator): a paste whose `ESC [ 2 0 1 ~`
    /// never arrives — a terminal that drops it, a truncated payload — would
    /// otherwise grow the buffer without bound for as long as the app runs.
    /// Reaching the cap ends the paste exactly like the end marker does: what
    /// was collected is delivered as one [`Event::Paste`] (the user's data is
    /// not lost), the gate returns to normal mode, and everything after it
    /// goes through the normal input path. The check runs once per append, so
    /// the payload can exceed the cap only by the bytes of the append that
    /// crossed it, and the cap is per paste: the next start marker opens a
    /// fresh buffer.
    pub(crate) fn append_paste_bytes(
        &mut self,
        bytes: Vec<u8>,
        now: Instant,
        out: &mut Vec<Event>,
    ) {
        let Some(payload) = self.paste.as_mut() else {
            return;
        };
        payload.extend_from_slice(&bytes);
        // The end marker closes the paste wherever it landed in the payload —
        // including on the very append that also crossed the cap.
        let end = find_subslice(payload, BRACKETED_PASTE_END);
        if let Some(end) = end {
            // Move the collected prefix out instead of copying it: the gate
            // buffer is the only owner of the bytes here.
            let mut content = self.paste.take().unwrap_or_default();
            let remaining = content[end + BRACKETED_PASTE_END.len()..].to_vec();
            content.truncate(end);
            out.push(Event::Paste(paste_text_from_bytes(content)));
            if !remaining.is_empty() {
                out.extend(self.reabsorb_bytes(remaining, now));
            }
            return;
        }
        if self
            .paste
            .as_ref()
            .is_some_and(|payload| payload.len() >= MAX_PASTE_BYTES)
        {
            // An unterminated paste is capped (see the doc above): flush what
            // was collected — this append included — as the paste payload and
            // return the gate to normal mode. Nothing collected is dropped.
            let content = self.paste.take().unwrap_or_default();
            out.push(Event::Paste(paste_text_from_bytes(content)));
        }
    }

    /// Bytes that trailed the end marker in one append (upstream
    /// `finishPaste` re-processes the remainder): hand them back to the normal
    /// reassembly. With crossterm's event granularity a key event contributes
    /// at most one character, so this is a defensive path.
    pub(crate) fn reabsorb_bytes(&mut self, bytes: Vec<u8>, now: Instant) -> Vec<Event> {
        if bytes.first() != Some(&ESC) {
            // Plain text: dispatch it as its own character events (the paste
            // that carried it is already closed).
            return String::from_utf8_lossy(&bytes)
                .chars()
                .map(|c| key_event(KeyCode::Char(c), KeyModifiers::empty()))
                .collect();
        }
        // A run with no event behind it: nothing can be replayed from it, so
        // the parallel event state is empty too.
        self.held_ends.clear();
        self.held = bytes;
        match is_complete_sequence(&self.held) {
            SequenceStatus::Complete => self.complete_held(now),
            SequenceStatus::Incomplete => {
                self.deadline = Some(now + self.sequence_timeout);
                Vec::new()
            }
            SequenceStatus::NotEscape => self.flush_held(),
        }
    }
}

pub(crate) fn is_bare_escape(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.kind != KeyEventKind::Release
                && key.code == KeyCode::Esc
                && key.modifiers == KeyModifiers::empty()
    )
}

/// Whether the event is a key *release* record. The Windows console synthesizes
/// one press and one release record per byte of an incoming VT sequence (the
/// probe in `scripts/tui_conpty/probe_paste_records.py`), so a release carries
/// no byte and must not end a held run.
pub(crate) fn is_key_release(event: &Event) -> bool {
    matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release)
}

/// Whether the event is one multi-byte character key press (a CJK character,
/// an emoji, any non-ASCII text). Such an event is a single logical key: its
/// UTF-8 bytes must never be treated as a run of one-byte keys by the
/// escape-sequence machinery (see `StdinGate::push`).
pub(crate) fn is_multibyte_char_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Key(key)
            if key.kind != KeyEventKind::Release
                && matches!(key.code, KeyCode::Char(c) if !c.is_ascii())
    )
}

/// The key code of a key event — the pairing key of the console's per-byte
/// press/release record synthesis (see `StdinGate::pending_byte_release`).
pub(crate) fn key_code_of(event: &Event) -> Option<KeyCode> {
    match event {
        Event::Key(key) => Some(key.code),
        _ => None,
    }
}

/// The bytes a key event contributes to an ESC-less console mouse tail: plain
/// characters whose modifiers are at most SHIFT. The console reports the
/// characters of a synthesized report the way a keyboard would — `<` and `M`
/// carry `SHIFT_PRESSED` (`to_string`'s UTF-8 bytes are still just those
/// characters) — while `[`, the digits and `;` are unshifted. Control/Alt
/// chords are never mouse material (and must not be eaten as if they were).
pub(crate) fn mouse_tail_bytes(event: &Event) -> Option<Vec<u8>> {
    let Event::Key(key) = event else {
        return None;
    };
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Char(c) if c.is_ascii() => Some(c.to_string().into_bytes()),
        _ => None,
    }
}

/// The bytes a parsed event stands for, when the parse was 1:1 with single
/// bytes. Multi-byte sequences (arrows, function keys, mouse reports, paste)
/// return `None`: crossterm already consumed their bytes.
pub(crate) fn event_input_bytes(event: &Event) -> Option<Vec<u8>> {
    let Event::Key(key) = event else {
        return None;
    };
    key_input_bytes(key)
}

/// [`event_input_bytes`] for a key event.
pub(crate) fn key_input_bytes(key: &KeyEvent) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let modifiers = key.modifiers;
    match key.code {
        KeyCode::Esc if modifiers.is_empty() => Some(vec![ESC]),
        KeyCode::Enter if modifiers.is_empty() => Some(vec![b'\r']),
        KeyCode::Tab if modifiers.is_empty() => Some(vec![b'\t']),
        KeyCode::Backspace if modifiers.is_empty() => Some(vec![0x7f]),
        KeyCode::Char('\r') if modifiers.is_empty() => Some(vec![b'\r']),
        KeyCode::Char('\n') if modifiers.is_empty() => Some(vec![b'\n']),
        KeyCode::Char('\t') if modifiers.is_empty() => Some(vec![b'\t']),
        KeyCode::Char(c) if modifiers == KeyModifiers::CONTROL => {
            control_byte(c).map(|byte| vec![byte])
        }
        KeyCode::Char(c) if modifiers.is_empty() => Some(c.to_string().into_bytes()),
        _ => None,
    }
}

/// Resolve the console's spelling of a line feed to the LF key shape.
///
/// A raw `\n` has no console key of its own, so ConPTY's legacy (non-VT-input)
/// translation synthesizes a Ctrl+Enter chord for it: a `VK_CONTROL` down/up
/// pair bracketing a `VK_RETURN` record whose `uChar` is `\n` and whose
/// `dwControlKeyState` has `LEFT_CTRL_PRESSED` (observed with
/// `scripts/tui_conpty/probe_paste_records.py`). crossterm's record parser
/// yields no event for the `VK_CONTROL` records (`VK_SHIFT | VK_CONTROL |
/// VK_MENU => None`, `event/sys/windows/parse.rs:243`) and maps `VK_RETURN` to
/// [`KeyCode::Enter`] with the control state mirrored into the modifiers
/// (`:246`), so the chord arrives as `Enter` + [`KeyModifiers::CONTROL`] — a
/// shape no editor or dialog binding matches. Left alone it inserts nothing,
/// which is how a multi-line paste loses every line break on Windows.
///
/// A line feed *is* `ctrl+j` (`0x0a`), which this codebase already spells as
/// `Char('j')` + CONTROL: [`crate::terminal::plain_enter_key`] and
/// `should_submit_on_backslash_enter` call that shape "the LF shape", the
/// input editor binds its `newline` action to `ctrl+j`
/// (`keybindings.rs:19`, `:124`), and a dialog's text input reads it as
/// `DialogKey::Newline` (`dialogs.rs:991`). It is also exactly what
/// crossterm's Unix byte parser produces for the byte `0x0a`, so rewriting the
/// console record to this shape makes the Windows path behave like a
/// byte-oriented terminal: a pasted or typed line feed inserts a line break,
/// and inside an open bracketed paste the same event contributes the byte
/// `0x0a` ([`key_input_bytes`] maps it through [`control_byte`]) — the byte a
/// Unix parser carries between the paste markers.
///
/// CR needs no rewrite: the console sends it as a bare `Return` (`uChar` `\r`,
/// no control state), [`key_input_bytes`] still maps it to `b"\r"`, and a CRLF
/// ending therefore keeps both bytes for the editor's newline normalization to
/// collapse into the single line break Unix produces.
/// Coalesce a drained input batch's leading rapid-text run into one
/// `Event::Paste`. A terminal without bracketed-paste markers delivers a paste
/// as one Key event per character; inserting each character separately is what
/// makes a pasted paragraph appear one glyph at a time (and re-run the file
/// scan per character). Returns `true` when the queue was rewritten.
///
/// The run's final plain Enter stays a key, not paste payload, when the run has
/// no line break before it: `"/compact\r"` and a submitted prompt are one line
/// of text plus a submit, and swallowing that Enter into the paste would leave
/// the command sitting in the editor.
///
/// A run containing a line break is a real multi-line paste and coalesces
/// regardless of its length: the whole run (trailing line break included)
/// becomes one `Event::Paste`, so a pasted block keeps its newlines instead of
/// auto-submitting. Every spelling of a line break counts — plain Enter,
/// `Char('\r')`/`Char('\n')`, and the console's `ctrl+j` LF chord (a Windows
/// CRLF paste delivers a plain Enter followed by this chord). A run that is
/// only line breaks is key repeat, never a paste. ctrl+Enter always
/// contributes a newline and never acts as a submit.
///
/// Tab is paste payload inside such a run but never turns a single-line run
/// into a paste: `tui.input.tab` is an editor action (accept the autocomplete
/// item / Tab completion), so a lone Tab or a typed prefix followed by Tab
/// must stay key events. Coalescing it into `Event::Paste("\t")` bypasses
/// `handle_key` and types a literal tab instead of accepting the completion.
pub fn coalesce_paste_burst(queue: &mut VecDeque<Event>) -> bool {
    let mut presses = 0usize;
    let mut printable = 0usize;
    let mut end = 0usize;
    let mut text = String::new();
    let mut last_plain_enter: Option<usize> = None;
    let mut pending_line_break = false;
    let mut internal_line_break = false;
    let mut saw_line_break = false;
    // A Tab was part of the run. Inside a real paste it is payload; without a
    // real line break the run stays ordinary typing (see the final gate).
    let mut has_tab = false;
    // The previous contributing key was a plain Enter. A following LF chord is
    // the second half of a CRLF pair and must not add a second newline.
    let mut previous_plain_enter = false;
    for (index, event) in queue.iter().enumerate() {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Release => {
                // Windows consoles report a release after every press.
                end = index + 1;
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let control = key.modifiers == KeyModifiers::CONTROL;
                let text_char = matches!(key.code, KeyCode::Char(_))
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                // The Windows LF chord (`Ctrl+Enter` resolved by the gate, or
                // a typed Ctrl+J): bytes 0x0a. Never a submit.
                let line_feed = key.code == KeyCode::Char('j') && control;
                // The console CR spelling (a plain Enter normally arrives as
                // KeyCode::Enter, but a bare `\r` can be a Char).
                let carriage_return = (key.code == KeyCode::Char('\r')
                    || key.code == KeyCode::Char('m') && control)
                    && (key.modifiers.is_empty() || control);
                let tab = key.code == KeyCode::Tab && key.modifiers.is_empty();
                let enter = key.code == KeyCode::Enter && (key.modifiers.is_empty() || control);
                if !text_char && !line_feed && !tab && !enter && !carriage_return {
                    break;
                }
                presses += 1;
                match key.code {
                    KeyCode::Enter => {
                        text.push('\n');
                        pending_line_break = true;
                        saw_line_break = true;
                        last_plain_enter = key.modifiers.is_empty().then_some(index);
                        previous_plain_enter = key.modifiers.is_empty();
                    }
                    KeyCode::Char('j') if line_feed => {
                        // A CRLF pair contributes ONE line break: the LF half
                        // immediately after a plain Enter is the same newline.
                        if !previous_plain_enter {
                            text.push('\n');
                        }
                        pending_line_break = true;
                        saw_line_break = true;
                        last_plain_enter = None;
                        previous_plain_enter = false;
                    }
                    KeyCode::Char('\r') | KeyCode::Char('m') if carriage_return => {
                        text.push('\n');
                        pending_line_break = true;
                        saw_line_break = true;
                        last_plain_enter = Some(index);
                        previous_plain_enter = true;
                    }
                    KeyCode::Char(character) => {
                        if pending_line_break {
                            internal_line_break = true;
                            pending_line_break = false;
                        }
                        printable += 1;
                        text.push(character);
                        last_plain_enter = None;
                        previous_plain_enter = false;
                    }
                    KeyCode::Tab => {
                        // Inside a real pasted block (the run already has a
                        // line break) the tab is payload and a separator: a
                        // trailing Enter after it belongs to the block.
                        // `has_tab` keeps a single-line run (no real line
                        // break) as key events so Tab reaches `handle_key`.
                        has_tab = true;
                        internal_line_break = true;
                        printable += 1;
                        text.push('\t');
                        last_plain_enter = None;
                        previous_plain_enter = false;
                    }
                    _ => break,
                }
                end = index + 1;
            }
            _ => break,
        }
    }
    if presses == 0 || end == 0 || printable == 0 {
        return false;
    }
    // A one-line run ending in a plain Enter: coalesce only the text before
    // that Enter and leave the submit key in the queue.
    if !internal_line_break {
        if let Some(enter_index) = last_plain_enter {
            if enter_index == 0 || presses - 1 < PASTE_COALESCE_RUN {
                return false;
            }
            text.pop();
            for _ in 0..enter_index {
                queue.pop_front();
            }
            queue.push_front(Event::Paste(text));
            return true;
        }
    }
    // A Tab without a real line break is an editor action key, not paste
    // payload: a lone Tab or a typed prefix followed by Tab must reach
    // `handle_key` (`tui.input.tab` → accept the highlighted autocomplete
    // item / Tab completion), not become `Event::Paste("\t")`.
    if has_tab && !saw_line_break {
        return false;
    }
    // A run with a line break is a paste at any length; a single-line run is
    // ordinary typing unless it is a rapid burst.
    if !saw_line_break && !internal_line_break && presses < PASTE_COALESCE_RUN {
        return false;
    }
    for _ in 0..end {
        queue.pop_front();
    }
    queue.push_front(Event::Paste(text));
    true
}

pub(crate) fn resolve_console_line_feed(event: Event) -> Event {
    let Event::Key(key) = &event else {
        return event;
    };
    if key.kind == KeyEventKind::Release
        || key.code != KeyCode::Enter
        || key.modifiers != KeyModifiers::CONTROL
    {
        return event;
    }
    Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('j'),
        KeyModifiers::CONTROL,
        key.kind,
    ))
}

/// The payload bytes a key event contributes to an open bracketed paste: plain
/// text only, never a key. [`key_input_bytes`] covers the unmodified shapes;
/// a character the console reported together with its case modifier
/// (`SHIFT_PRESSED` accompanies pasted uppercase text, crossterm's Windows
/// parser mirrors `dwControlKeyState` into [`KeyModifiers`]) is still that
/// character.
pub(crate) fn paste_payload_bytes(key: &KeyEvent) -> Option<Vec<u8>> {
    if let Some(bytes) = key_input_bytes(key) {
        return Some(bytes);
    }
    match key.code {
        KeyCode::Char(c)
            if key.kind != KeyEventKind::Release && key.modifiers == KeyModifiers::SHIFT =>
        {
            Some(c.to_string().into_bytes())
        }
        _ => None,
    }
}

/// `ctrl+<letter>` as the control byte crossterm's parser would have read.
pub(crate) fn control_byte(c: char) -> Option<u8> {
    if c.is_ascii_alphabetic() {
        Some(c.to_ascii_uppercase() as u8 & 0x1f)
    } else {
        match c {
            ' ' => Some(0x00),
            '[' => Some(0x1b),
            '\\' => Some(0x1c),
            ']' => Some(0x1d),
            '^' => Some(0x1e),
            '_' => Some(0x1f),
            _ => None,
        }
    }
}
