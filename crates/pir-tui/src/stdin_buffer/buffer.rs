use super::*;

// ---------------------------------------------------------------------------
// Sequence completeness (upstream stdin-buffer.ts:38-188)
// ---------------------------------------------------------------------------

/// How complete an escape sequence is (upstream `isCompleteSequence`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceStatus {
    /// The bytes do not start an escape sequence.
    NotEscape,
    /// More bytes are needed before the sequence can be dispatched.
    Incomplete,
    /// The sequence is complete.
    Complete,
}

/// Classify an accumulated buffer (upstream `isCompleteSequence`).
pub fn is_complete_sequence(data: &[u8]) -> SequenceStatus {
    if data.first() != Some(&ESC) {
        return SequenceStatus::NotEscape;
    }
    if data.len() == 1 {
        return SequenceStatus::Incomplete;
    }
    let after_esc = &data[1..];
    match after_esc[0] {
        b'[' => {
            // Old-style mouse: `ESC [ M` plus three payload bytes.
            if after_esc.starts_with(b"[M") {
                return if data.len() >= 6 {
                    SequenceStatus::Complete
                } else {
                    SequenceStatus::Incomplete
                };
            }
            is_complete_csi_sequence(data)
        }
        b']' => is_complete_osc_sequence(data),
        b'P' => is_complete_dcs_sequence(data),
        b'_' => is_complete_apc_sequence(data),
        b'O' => {
            if after_esc.len() >= 2 {
                SequenceStatus::Complete
            } else {
                SequenceStatus::Incomplete
            }
        }
        // Meta key (`ESC` + one character) or an unknown escape sequence:
        // upstream treats both as complete.
        _ => SequenceStatus::Complete,
    }
}

/// CSI sequences end with a byte in `0x40..=0x7e`; SGR mouse reports are held
/// until their `[<b;x;yM|m]` shape is complete (upstream
/// `isCompleteCsiSequence`).
pub(crate) fn is_complete_csi_sequence(data: &[u8]) -> SequenceStatus {
    let Some(payload) = data.strip_prefix(b"\x1b[".as_slice()) else {
        return SequenceStatus::Complete;
    };
    if data.len() < 3 {
        return SequenceStatus::Incomplete;
    }
    let Some(&last) = payload.last() else {
        return SequenceStatus::Incomplete;
    };
    if !(0x40..=0x7e).contains(&last) {
        return SequenceStatus::Incomplete;
    }
    if payload.starts_with(b"<") && !is_complete_sgr_mouse_payload(payload) {
        return SequenceStatus::Incomplete;
    }
    SequenceStatus::Complete
}

/// `<\d+;\d+;\d+[Mm]` (upstream's SGR-mouse shape check).
pub(crate) fn is_complete_sgr_mouse_payload(payload: &[u8]) -> bool {
    if !payload.starts_with(b"<") || payload.len() < 2 {
        return false;
    }
    let last = *payload.last().unwrap_or(&0);
    if last != b'M' && last != b'm' {
        return false;
    }
    let body = &payload[1..payload.len() - 1];
    let parts: Vec<&[u8]> = body.split(|byte| *byte == b';').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
}

/// OSC strings end with `BEL` or ST (`ESC \`).
pub(crate) fn is_complete_osc_sequence(data: &[u8]) -> SequenceStatus {
    if data.ends_with(&[ESC, b'\\']) || data.ends_with(&[BEL]) {
        SequenceStatus::Complete
    } else {
        SequenceStatus::Incomplete
    }
}

/// DCS strings end with ST (`ESC \`).
pub(crate) fn is_complete_dcs_sequence(data: &[u8]) -> SequenceStatus {
    if data.ends_with(&[ESC, b'\\']) {
        SequenceStatus::Complete
    } else {
        SequenceStatus::Incomplete
    }
}

/// APC strings end with ST (`ESC \`).
pub(crate) fn is_complete_apc_sequence(data: &[u8]) -> SequenceStatus {
    if data.ends_with(&[ESC, b'\\']) {
        SequenceStatus::Complete
    } else {
        SequenceStatus::Incomplete
    }
}

// ---------------------------------------------------------------------------
// Byte-level reassembly (upstream StdinBuffer)
// ---------------------------------------------------------------------------

/// One sequence (or paste payload) the buffer emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinEvent {
    /// A complete input sequence (upstream `data` event).
    Data(Vec<u8>),
    /// Bracketed-paste content (upstream `paste` event).
    Paste(Vec<u8>),
}

/// Buffers stdin bytes and emits complete sequences (upstream `StdinBuffer`).
///
/// The upstream constructor's `setTimeout` callbacks are modelled as explicit
/// deadlines: [`Self::process`] flushes anything that expired before the new
/// chunk (what the event loop would already have done) and [`Self::flush_due`]
/// plays the timer callback.
#[derive(Debug)]
pub struct StdinBuffer {
    pub(crate) buffer: Vec<u8>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) sequence_timeout: Duration,
    pub(crate) escape_timeout: Duration,
    pub(crate) paste_mode: bool,
    pub(crate) paste_buffer: Vec<u8>,
    /// First byte of `paste_buffer` not yet searched for an end-marker start.
    /// The search only has to cover newly arrived bytes plus the marker-length
    /// overlap, so a paste that is fed in many chunks stays linear.
    pub(crate) paste_scanned: usize,
    pub(crate) pending_kitty_printable: Option<u32>,
}

impl Default for StdinBuffer {
    fn default() -> Self {
        Self::with_timeouts(
            Duration::from_millis(DEFAULT_SEQUENCE_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_ESCAPE_TIMEOUT_MS),
        )
    }
}

impl StdinBuffer {
    /// Upstream `StdinBufferOptions` (`timeout` / `escapeTimeout`).
    pub fn with_timeouts(sequence_timeout: Duration, escape_timeout: Duration) -> Self {
        Self {
            buffer: Vec::new(),
            deadline: None,
            sequence_timeout,
            escape_timeout,
            paste_mode: false,
            paste_buffer: Vec::new(),
            paste_scanned: 0,
            pending_kitty_printable: None,
        }
    }

    /// A buffer whose windows come from the environment (upstream
    /// `new StdinBuffer({ escapeTimeout: resolveEscapeTimeoutMs() })`).
    pub fn from_env() -> Self {
        Self::with_timeouts(
            Duration::from_millis(DEFAULT_SEQUENCE_TIMEOUT_MS),
            Duration::from_millis(escape_timeout_ms_from_env()),
        )
    }

    /// Feed a raw stdin chunk; returns the sequences ready to dispatch.
    pub fn process(&mut self, data: &[u8], now: Instant) -> Vec<StdinEvent> {
        let mut out = Vec::new();
        self.process_into(data, now, &mut out);
        out
    }

    pub(crate) fn process_into(&mut self, data: &[u8], now: Instant, out: &mut Vec<StdinEvent>) {
        // Upstream's entry `clearTimeout`: a timer that already came due has
        // fired by now, so its flush precedes this chunk.
        self.expire_into(now, out);

        // Upstream's high-byte conversion: a lone byte above 127 is the meta
        // (ESC-prefixed) form of the byte minus 128.
        //
        // pir reads raw bytes, so the rule must not fire for a byte that is
        // the START of a UTF-8 character (or a continuation byte that belongs
        // to one already buffered): doing so turns a Windows IME / UTF-8
        // character split across reads into `ESC` + a garbage metakey. Lead
        // bytes and their continuations stay in `buffer` until the character
        // is complete (see `extract_complete_sequences`); a truly lone
        // high byte (0x80..=0xC1, 0xF5..=0xFF) keeps upstream's conversion.
        let chunk: Vec<u8> = if data.len() == 1
            && data[0] > 127
            && !is_utf8_lead_byte(data[0])
            && !buffer_holds_partial_utf8(&self.buffer)
        {
            vec![ESC, data[0] - 128]
        } else {
            data.to_vec()
        };

        if chunk.is_empty() && self.buffer.is_empty() {
            out.push(StdinEvent::Data(Vec::new()));
            return;
        }

        self.buffer.extend_from_slice(&chunk);

        if self.paste_mode {
            let buffer = std::mem::take(&mut self.buffer);
            self.paste_buffer.extend_from_slice(&buffer);
            self.finish_paste_if_closed(now, out);
            return;
        }

        if let Some(start) = find_subslice(&self.buffer, BRACKETED_PASTE_START) {
            if start > 0 {
                let before = self.buffer[..start].to_vec();
                let (sequences, _) = extract_complete_sequences(&before);
                for sequence in sequences {
                    self.emit_data_sequence(sequence, out);
                }
            }
            self.pending_kitty_printable = None;
            let rest = self.buffer[start + BRACKETED_PASTE_START.len()..].to_vec();
            self.buffer = rest;
            self.paste_mode = true;
            self.paste_buffer = std::mem::take(&mut self.buffer);
            self.paste_scanned = 0;
            self.finish_paste_if_closed(now, out);
            return;
        }

        let (sequences, remainder) = extract_complete_sequences(&self.buffer);
        self.buffer = remainder;
        for sequence in sequences {
            self.emit_data_sequence(sequence, out);
        }

        if self.buffer.is_empty() {
            self.deadline = None;
            return;
        }
        // A recognized terminal-reply header waits for its terminator with no
        // timer at all: flushing it would type the tail as text and turn an
        // OSC's BEL into Ctrl+G.
        if has_terminal_reply_header(&self.buffer) {
            self.deadline = None;
            return;
        }
        let window = if self.buffer.len() == 1 {
            self.escape_timeout
        } else {
            self.sequence_timeout
        };
        self.deadline = Some(now + window);
    }

    /// Close an in-flight paste once the terminal's own `ESC [ 2 0 1 ~`
    /// arrives.
    ///
    /// A paste payload may itself contain the end-marker bytes (a pasted log,
    /// source file or binary). A marker followed by more paste bytes in the
    /// same chunk is therefore literal payload; only a marker whose suffix is
    /// empty (it ends the chunk) or starts with the Enter that followed the
    /// paste closes it. Of several such markers the last one wins, so multiple
    /// inner markers stay inside one paste. Text after the real terminator in
    /// the same chunk is ordinary input (the suffix is reprocessed below).
    pub(crate) fn finish_paste_if_closed(&mut self, now: Instant, out: &mut Vec<StdinEvent>) {
        // Only scan bytes not searched before (plus the marker-length overlap
        // so a marker split across chunks is still found once complete).
        let len = self.paste_buffer.len();
        let search_from = self.paste_scanned.min(len);
        let end = find_paste_terminator(&self.paste_buffer[search_from..])
            .map(|offset| search_from + offset);
        self.paste_scanned = len.saturating_sub(BRACKETED_PASTE_END.len() - 1);
        let Some(end) = end else {
            self.deadline = None;
            return;
        };
        // Hand the collected bytes out without a second full-size copy: the
        // prefix stays in `paste_buffer`'s allocation, the (usually tiny)
        // remainder is copied off and the marker dropped from the front.
        let mut content = std::mem::take(&mut self.paste_buffer);
        self.paste_mode = false;
        let remaining = content[end + BRACKETED_PASTE_END.len()..].to_vec();
        content.truncate(end);
        self.paste_scanned = 0;
        // A finished large paste must not pin its accumulation capacity for
        // the rest of the session (A28-F02: a 10 MB paste retained ~18 MB
        // here after the reply).
        shrink_after_paste(&mut self.buffer);
        self.pending_kitty_printable = None;
        out.push(StdinEvent::Paste(content));
        if !remaining.is_empty() {
            self.process_into(&remaining, now, out);
        }
    }

    /// Emit one sequence through the Kitty duplicate filter (upstream
    /// `emitDataSequence`).
    pub(crate) fn emit_data_sequence(&mut self, sequence: Vec<u8>, out: &mut Vec<StdinEvent>) {
        let raw_codepoint = single_codepoint(&sequence);
        if raw_codepoint.is_some() && raw_codepoint == self.pending_kitty_printable {
            self.pending_kitty_printable = None;
            return;
        }
        self.pending_kitty_printable = kitty_printable_codepoint(&sequence);
        out.push(StdinEvent::Data(sequence));
    }

    /// Emit whatever the pending timeout would have emitted by `now`.
    pub fn flush_due(&mut self, now: Instant) -> Vec<StdinEvent> {
        let mut out = Vec::new();
        self.expire_into(now, &mut out);
        out
    }

    /// The pending flush deadline, when bytes are held.
    pub fn pending_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn expire_into(&mut self, now: Instant, out: &mut Vec<StdinEvent>) {
        match self.deadline {
            Some(deadline) if now >= deadline => {}
            _ => return,
        }
        self.deadline = None;
        let sequences = self.flush();
        for sequence in sequences {
            if sequence.len() > 2 && is_control_string(&sequence) {
                // Upstream's recovery: emit the two-byte Alt prefix and reparse
                // the tail so batched text, Enter and control keys are not
                // swallowed as one event.
                self.emit_data_sequence(sequence[..2].to_vec(), out);
                let tail = sequence[2..].to_vec();
                if !tail.is_empty() {
                    let mut tail_out = Vec::new();
                    self.process_into(&tail, now, &mut tail_out);
                    out.append(&mut tail_out);
                }
            } else {
                self.emit_data_sequence(sequence, out);
            }
        }
    }

    /// Emit the held bytes as they are (upstream `flush`).
    pub fn flush(&mut self) -> Vec<Vec<u8>> {
        self.deadline = None;
        if self.buffer.is_empty() {
            return Vec::new();
        }
        self.pending_kitty_printable = None;
        vec![std::mem::take(&mut self.buffer)]
    }

    /// Currently held bytes.
    pub fn buffer(&self) -> &[u8] {
        &self.buffer
    }

    /// Drop buffered bytes without emitting (upstream `clear`).
    pub fn clear(&mut self) {
        self.deadline = None;
        self.buffer.clear();
        self.paste_mode = false;
        self.paste_buffer.clear();
        self.paste_scanned = 0;
        self.pending_kitty_printable = None;
    }

    /// Sequence / escape windows this buffer was built with.
    pub fn timeouts(&self) -> (Duration, Duration) {
        (self.sequence_timeout, self.escape_timeout)
    }
}

/// Split an accumulated buffer into complete sequences (upstream
/// `extractCompleteSequences`). The remainder is what must stay buffered.
pub(crate) fn extract_complete_sequences(buffer: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut sequences = Vec::new();
    let mut pos = 0;
    while pos < buffer.len() {
        let remaining = &buffer[pos..];
        if remaining[0] != ESC {
            // Not an escape sequence: emit one whole character. A UTF-8
            // character split across reads is held until its continuation
            // bytes arrive (never emitted as a partial byte run).
            let len = utf8_char_len(remaining[0]);
            if len > 1 && remaining.len() < len {
                return (sequences, remaining.to_vec());
            }
            let len = len.min(remaining.len());
            sequences.push(remaining[..len].to_vec());
            pos += len;
            continue;
        }

        if has_terminal_reply_header(remaining) {
            // A claimed reply string: terminator, cancel (CAN/SUB) or an
            // aborting new escape sequence decides where it ends.
            match scan_reply(remaining) {
                ReplyScan::Complete { len } => {
                    sequences.push(remaining[..len].to_vec());
                    pos += len;
                }
                ReplyScan::Cancelled { len } | ReplyScan::Aborted { len } => pos += len,
                ReplyScan::Open => return (sequences, remaining.to_vec()),
                ReplyScan::NotAReply => {}
            }
            if pos >= buffer.len() {
                break;
            }
            if &buffer[pos..] == remaining {
                // The reply is open (handled above); keep the rest buffered.
                return (sequences, remaining.to_vec());
            }
            continue;
        }

        let mut seq_end = 1usize;
        let mut emitted = false;
        while seq_end <= remaining.len() {
            let candidate = &remaining[..seq_end];
            match is_complete_sequence(candidate) {
                SequenceStatus::Complete => {
                    // WezTerm sends the Escape key press as a raw ESC and its
                    // release as a CSI-u sequence, concatenated: `ESC ESC [`.
                    // Only the first ESC is a key when a new escape sequence
                    // follows it.
                    if candidate == b"\x1b\x1b" {
                        if let Some(next) = remaining.get(seq_end) {
                            if matches!(next, b'[' | b']' | b'O' | b'P' | b'_') {
                                sequences.push(vec![ESC]);
                                pos += 1;
                                emitted = true;
                                break;
                            }
                        }
                    }
                    sequences.push(candidate.to_vec());
                    pos += seq_end;
                    emitted = true;
                    break;
                }
                SequenceStatus::Incomplete => seq_end += 1,
                SequenceStatus::NotEscape => {
                    sequences.push(candidate.to_vec());
                    pos += seq_end;
                    emitted = true;
                    break;
                }
            }
        }
        if !emitted {
            return (sequences, remaining.to_vec());
        }
    }
    (sequences, Vec::new())
}

/// Length of the UTF-8 character starting with `first` (1 for stray
/// continuation bytes).
pub(crate) fn utf8_char_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// Whether `byte` can start a multi-byte UTF-8 sequence (`C2..=F4`; C0/C1
/// are overlong leads and F5.. are invalid, so they are not treated as
/// partial UTF-8).
pub(crate) fn is_utf8_lead_byte(byte: u8) -> bool {
    (0xc2..=0xf4).contains(&byte)
}

/// Whether the held buffer starts with the lead byte of a UTF-8 character
/// whose continuation bytes have not all arrived. `extract_complete_sequences`
/// only leaves such a partial character behind (everything before it is
/// complete), so a continuation byte arriving next belongs to it rather than
/// being an 8-bit meta byte.
pub(crate) fn buffer_holds_partial_utf8(buffer: &[u8]) -> bool {
    match buffer.first() {
        Some(&first) if first != ESC => is_utf8_lead_byte(first),
        _ => false,
    }
}

/// The codepoint of a one-character sequence, when there is exactly one.
pub(crate) fn single_codepoint(sequence: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(sequence).ok()?;
    let mut chars = text.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(first as u32)
}

/// `ESC [ <digits>[:<digits>][:<digits>] u` with a printable codepoint
/// (upstream `parseUnmodifiedKittyPrintableCodepoint`).
pub(crate) fn kitty_printable_codepoint(sequence: &[u8]) -> Option<u32> {
    let body = sequence.strip_prefix(b"\x1b[".as_slice())?;
    let body = body.strip_suffix(b"u")?;
    let first_end = body
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(body.len());
    if first_end == 0 {
        return None;
    }
    // Whatever follows the leading digits may only be `:`-separated digits.
    let rest = &body[first_end..];
    let mut parts = rest.split(|byte| *byte == b':');
    if parts.next() != Some(&b""[..]) {
        return None;
    }
    let mut sub_groups = 0;
    for part in parts {
        sub_groups += 1;
        if sub_groups > 2 || !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
    }
    let codepoint: u32 = std::str::from_utf8(&body[..first_end]).ok()?.parse().ok()?;
    (codepoint >= 32).then_some(codepoint)
}

/// Convert one complete paste payload into a `String`, moving the bytes when
/// they are valid UTF-8 (the common case) instead of always copying through
/// `from_utf8_lossy`.
pub(crate) fn paste_text_from_bytes(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

/// Release a paste-sized accumulation capacity once the payload has been
/// handed off. Small buffers keep their allocation (the steady-state case).
pub(crate) fn shrink_after_paste(buffer: &mut Vec<u8>) {
    if buffer.capacity() > PASTE_BUFFER_RETAIN_BYTES {
        buffer.shrink_to(PASTE_BUFFER_RETAIN_BYTES);
    }
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Last bracketed-paste terminator in `haystack` whose suffix is empty or
/// begins with a line ending (the Enter that followed the paste). A marker
/// followed by other bytes is payload (see
/// [`StdinBuffer::finish_paste_if_closed`]).
pub(crate) fn find_paste_terminator(haystack: &[u8]) -> Option<usize> {
    let marker = BRACKETED_PASTE_END;
    let mut found = None;
    let mut index = 0usize;
    while index + marker.len() <= haystack.len() {
        if &haystack[index..index + marker.len()] == marker {
            let suffix = &haystack[index + marker.len()..];
            if suffix.is_empty() || matches!(suffix.first(), Some(b'\r' | b'\n')) {
                found = Some(index);
            }
            index += marker.len();
        } else {
            index += 1;
        }
    }
    found
}
