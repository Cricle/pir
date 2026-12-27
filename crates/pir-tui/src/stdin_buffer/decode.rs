use super::*;

// ---------------------------------------------------------------------------
// Sequence decoding (the subset crossterm parses out of one read)
// ---------------------------------------------------------------------------

/// Decode one complete input sequence into the events crossterm would have
/// produced, had the bytes arrived in a single read. Sequences outside the
/// ported subset (Kitty specials, unmodeled CSI finals, reply strings) return
/// `None`: upstream's key layer resolves those to no key either.
pub fn decode_input_sequence(data: &[u8]) -> Option<Vec<Event>> {
    if data.len() < 2 || data[0] != ESC {
        return None;
    }
    // Two bytes are the legacy meta rule for *every* second byte: `ESC [` is
    // `alt+[`, `ESC ]` is `alt+]`, `ESC 1` is `alt+1` (upstream keys.ts:1346).
    if data.len() == 2 {
        return decode_legacy_meta(data[1], &[]);
    }
    // The legacy X10 mouse report (`ESC [ M` + three payload bytes) is handled
    // before the CSI branch: its payload bytes are not CSI parameters, and the
    // generic path must not read a key sequence out of them (a payload byte
    // can spell a CSI final byte). See [`decode_x10_mouse`].
    if let Some(mouse) = decode_x10_mouse(data) {
        return Some(vec![Event::Mouse(mouse)]);
    }
    match data[1] {
        b'[' => decode_csi(&data[2..]),
        b'O' => decode_ss3(&data[2..]),
        // Control strings (OSC/DCS/APC) are reply strings or paste markers.
        b']' | b'P' | b'_' | b'\\' => None,
        byte => decode_legacy_meta(byte, &data[2..]),
    }
}

/// Decode raw stdin bytes a pre-TUI startup reader had to take out of the
/// terminal but could not put back (the Unix OSC 11 reader's hand-back queue;
/// see [`crate::theme::take_pending_stdin_bytes`]).
///
/// The bytes are reassembled with [`StdinBuffer`] — the same sequence model
/// the live input path documents — and each complete sequence is decoded with
/// [`decode_input_sequence`]. Plain text becomes one key press per character;
/// `\r`/`\n`, Tab and Backspace keep their usual key shapes. This is the
/// startup bridge that keeps a keystroke typed before the event loop exists
/// from being lost.
pub fn decode_startup_input_bytes(bytes: &[u8]) -> Vec<Event> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let now = Instant::now();
    let mut buffer = StdinBuffer::default();
    let mut sequences = buffer.process(bytes, now);
    sequences.extend(buffer.flush_due(now + Duration::from_secs(1)));
    stdin_events_to_events(sequences)
}

/// Decode one [`StdinBuffer`] pass into the key/event shapes the TUI's input
/// layer consumes (upstream `terminal.ts` `handleInput`).
///
/// A complete escape sequence goes through [`decode_input_sequence`] (the
/// crossterm subset); anything else is plain text and becomes one key press
/// per character, with the console-compatible shapes for `\r`/`\n`, Tab,
/// Backspace and the C0 control chords. A [`StdinEvent::Paste`] stays one
/// `Event::Paste` — its control bytes are the editor's `clean_paste_text`
/// input, never key dispatch (this is what keeps a pasted Ctrl+C from
/// clearing the editor).
pub fn stdin_events_to_events(sequences: Vec<StdinEvent>) -> Vec<Event> {
    let mut events = Vec::new();
    for sequence in sequences {
        match sequence {
            StdinEvent::Data(data) => {
                if data == [ESC] {
                    // A lone ESC is the Escape key, not `ctrl+[`: the
                    // generic C0 mapping below would spell 0x1b as the
                    // `{` control chord, so dialogs (settings, menus) could
                    // not close in the Windows VT byte path.
                    events.push(key_event(KeyCode::Esc, KeyModifiers::empty()));
                    continue;
                }
                if data.first() == Some(&ESC) {
                    if let Some(decoded) = decode_input_sequence(&data) {
                        events.extend(decoded);
                        continue;
                    }
                }
                for character in String::from_utf8_lossy(&data).chars() {
                    let key = match character {
                        '\r' => key_event(KeyCode::Enter, KeyModifiers::empty()),
                        '\n' => key_event(KeyCode::Char('j'), KeyModifiers::CONTROL),
                        '\t' => key_event(KeyCode::Tab, KeyModifiers::empty()),
                        '\x7f' | '\x08' => key_event(KeyCode::Backspace, KeyModifiers::empty()),
                        character if (character as u32) < 0x20 => key_event(
                            KeyCode::Char(
                                char::from_u32(character as u32 + 0x60).unwrap_or(character),
                            ),
                            KeyModifiers::CONTROL,
                        ),
                        character => key_event(KeyCode::Char(character), KeyModifiers::empty()),
                    };
                    events.push(key);
                }
            }
            StdinEvent::Paste(payload) => {
                events.push(Event::Paste(paste_text_from_bytes(payload)));
            }
        }
    }
    events
}

/// Decode one chunk of the raw VT stdin byte stream exactly like the Windows
/// VT input path does: run it through a fresh [`StdinBuffer`] and resolve the
/// resulting sequences with [`stdin_events_to_events`].
///
/// A live reader keeps one [`StdinBuffer`] across console reads instead (so
/// markers and escape sequences may straddle reads); this one-shot form is
/// the test/inspection seam for the stream ConPTY delivers under
/// `ENABLE_VIRTUAL_TERMINAL_INPUT`.
pub fn decode_vt_input_bytes(bytes: &[u8]) -> Vec<Event> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let now = Instant::now();
    let mut buffer = StdinBuffer::default();
    let mut sequences = buffer.process(bytes, now);
    sequences.extend(buffer.flush_due(now + Duration::from_secs(1)));
    stdin_events_to_events(sequences)
}

/// Upstream's legacy meta rule (`keys.ts:1346-1356`): `ESC` + one byte is an
/// Alt chord for letters, digits and symbol keys, `alt+space` /
/// `alt+backspace` for space and DEL, and `ctrl+alt+letter` for control bytes.
pub(crate) fn decode_legacy_meta(byte: u8, tail: &[u8]) -> Option<Vec<Event>> {
    if !tail.is_empty() {
        // `ESC` + a multi-byte character: an Alt chord for that character.
        let text = std::str::from_utf8(tail).ok()?;
        let mut chars = text.chars();
        let ch = chars.next()?;
        if chars.next().is_some() {
            return None;
        }
        return Some(vec![key_event(KeyCode::Char(ch), KeyModifiers::ALT)]);
    }
    match byte {
        b'a'..=b'z' | b'0'..=b'9' => Some(vec![key_event(
            KeyCode::Char(byte as char),
            KeyModifiers::ALT,
        )]),
        b' ' => Some(vec![key_event(KeyCode::Char(' '), KeyModifiers::ALT)]),
        b'\r' => Some(vec![key_event(KeyCode::Enter, KeyModifiers::ALT)]),
        0x7f | 0x08 => Some(vec![key_event(KeyCode::Backspace, KeyModifiers::ALT)]),
        1..=26 => Some(vec![key_event(
            KeyCode::Char((byte - 1 + b'a') as char),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        )]),
        byte if is_symbol_key(byte) => Some(vec![key_event(
            KeyCode::Char(byte as char),
            KeyModifiers::ALT,
        )]),
        _ => None,
    }
}

/// Upstream `SYMBOL_KEYS` (`keys.ts:258-290`).
pub(crate) fn is_symbol_key(byte: u8) -> bool {
    matches!(
        byte,
        b'`' | b'-'
            | b'='
            | b'['
            | b']'
            | b'\\'
            | b';'
            | b'\''
            | b','
            | b'.'
            | b'/'
            | b'!'
            | b'@'
            | b'#'
            | b'$'
            | b'%'
            | b'^'
            | b'&'
            | b'*'
            | b'('
            | b')'
            | b'_'
            | b'+'
            | b'|'
            | b'~'
            | b'{'
            | b'}'
            | b':'
            | b'<'
            | b'>'
            | b'?'
    )
}

pub(crate) fn decode_csi(body: &[u8]) -> Option<Vec<Event>> {
    let first = *body.first()?;
    match first {
        b'I' if body.len() == 1 => return Some(vec![Event::FocusGained]),
        b'O' if body.len() == 1 => return Some(vec![Event::FocusLost]),
        b'<' => return decode_sgr_mouse(body),
        _ => {}
    }
    let final_byte = *body.last()?;
    let params = &body[..body.len() - 1];
    let (primary, modifiers, kind) = parse_csi_params(params)?;
    let modifiers = modifiers
        .map(decode_modifier_mask)
        .unwrap_or_else(KeyModifiers::empty);
    let kind = kind
        .map(decode_key_event_kind)
        .unwrap_or(KeyEventKind::Press);
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => return Some(vec![key_event(KeyCode::BackTab, KeyModifiers::SHIFT)]),
        b'~' => decode_tilde_key(primary?)?,
        b'u' => {
            let codepoint = primary?;
            return Some(vec![Event::Key(KeyEvent::new_with_kind(
                decode_codepoint(codepoint)?,
                modifiers,
                kind,
            ))]);
        }
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    Some(vec![Event::Key(KeyEvent::new_with_kind(
        code, modifiers, kind,
    ))])
}

/// `ESC [ < Cb ; Cx ; Cy (M|m)` (crossterm `parse_csi_sgr_mouse`).
pub(crate) fn decode_sgr_mouse(body: &[u8]) -> Option<Vec<Event>> {
    let last = *body.last()?;
    if last != b'M' && last != b'm' {
        return None;
    }
    let text = std::str::from_utf8(&body[1..body.len() - 1]).ok()?;
    let mut parts = text.split(';');
    let cb: u8 = parts.next()?.parse().ok()?;
    let column: u16 = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    let row: u16 = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
    let (kind, modifiers) = decode_mouse_cb(cb)?;
    let kind = if last == b'm' {
        match kind {
            MouseEventKind::Down(button) => MouseEventKind::Up(button),
            other => other,
        }
    } else {
        kind
    };
    Some(vec![Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })])
}

/// `ESC [ M Cb Cx Cy` — the legacy ("X10") mouse report, decoded exactly as
/// crossterm's Unix byte parser reads it (`event/sys/unix/parse.rs:690-716`
/// `parse_csi_normal_mouse`). pir keeps crossterm as its byte parser, so this
/// is the shape a fragmented report decodes to at the gate; the complete
/// 6-byte rule itself is upstream's ([`is_complete_sequence`]'s old-style
/// mouse branch, `stdin-buffer.ts:51-55`).
///
/// The grammar: the button byte carries `Cb = byte - 32` (crossterm's
/// `checked_sub(32)`, so anything below 32 is not a report) and the two
/// coordinates are `byte - 33` — the encoded position is one-based and the
/// wire byte is `value + 32`, so the 0-based cell is exactly `byte - 33`.
/// The button/modifier/drag bits are the ones the SGR grammar shares, so the
/// decode runs through [`decode_mouse_cb`] (crossterm's `parse_cb` port) just
/// like [`decode_sgr_mouse`] does.
///
/// Release-marker semantics: this encoding has no per-button release and no
/// `M`/`m` suffix — a release is the *third* button code, decoded as
/// `Event::Mouse` with kind `Up(MouseButton::Left)` (crossterm's
/// `(3, false)` arm; the specific button is unrecoverable by design). Motion
/// sets bit 32 (`Cb & 32` → drags and the button-less move), and `Cb` 4..=7
/// (bit 32 clear) are the wheel directions and the no-button move.
///
/// `None` for every shape the grammar does not model, and for an out-of-range
/// coordinate byte (below 33). That rejection is a **deliberate deviation from
/// crossterm's observable behavior**, called out here so the parity note stays
/// honest: `byte - 33` cannot be a cell, and the vendored parser's own
/// arithmetic for such a byte is `u16::from(byte.saturating_sub(32)) - 1`
/// (`event/sys/unix/parse.rs:707-708`), which panics with an arithmetic
/// overflow in debug builds and wraps to coordinate 65535 in release builds
/// (its tests never exercise a byte below 33). pir reproduces neither — no
/// coordinate is invented and no overflow is reproduced — and the sequence is
/// still consumed: the 6-byte shape is never typed as text.
///
/// Only this ESC-prefixed spelling is decoded. The ESC-less X10 tail
/// (`[M` + 3 bytes) is deliberately **not** claimed: unlike `[<Cb;Cx;CyM|m`
/// it is not self-identifying — a user typing `[M` plus three characters
/// produces the same bytes — and the SGR claim exists only because the
/// Windows console drops the record that carries the report's `ESC` while the
/// terminal is in the SGR encoding `EnableMouseCapture` asks for, so no X10
/// report can arrive that way (see the module docs, and
/// [`classify_sgr_mouse_tail`]).
pub fn decode_x10_mouse(report: &[u8]) -> Option<MouseEvent> {
    let payload = report.strip_prefix(b"\x1b[M".as_slice())?;
    if payload.len() != 3 {
        return None;
    }
    let cb = payload[0].checked_sub(32)?;
    let (kind, modifiers) = decode_mouse_cb(cb)?;
    let column = u16::from(payload[1]).checked_sub(33)?;
    let row = u16::from(payload[2]).checked_sub(33)?;
    Some(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    })
}

/// crossterm's `parse_cb`: button number, dragging bit, wheel codes.
pub(crate) fn decode_mouse_cb(cb: u8) -> Option<(MouseEventKind, KeyModifiers)> {
    let button_number = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 == 0b0010_0000;
    let kind = match (button_number, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b0000_1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b0001_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    Some((kind, modifiers))
}

/// State of an *ESC-less* SGR mouse tail — the bytes the Windows console
/// leaves when crossterm drops the record that carries the report's `ESC`
/// (see the module docs and [`StdinGate`]'s `claim_console_mouse`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgrMouseTail {
    /// Not (and never) an SGR-mouse tail: the run does not start `[`.
    NotTail,
    /// A strict prefix of `[<Cb;Cx;CyM|m` (`[`, `[<`, `[<64`, `[<64;40`, …):
    /// more bytes may complete it, so the run is held.
    Open,
    /// A complete `[<Cb;Cx;CyM|m` report.
    Complete,
    /// Started like a tail but can no longer become one (`[a`, `[<1;2;3;4M`,
    /// an unterminated `[<`): ordinary input that must be released unchanged,
    /// never swallowed.
    Invalid,
}

/// Classify an accumulated run against the ESC-less SGR mouse grammar
/// `[<Cb;Cx;CyM|m` (the report `EnableMouseCapture` enables, with the ESC
/// record already dropped). The shape rules are upstream's
/// ([`is_complete_sgr_mouse_payload`] decides the complete form); this
/// function adds the prefix/invalid split the claim needs: only a run that
/// could still become a report is held, and everything else is released.
pub fn classify_sgr_mouse_tail(bytes: &[u8]) -> SgrMouseTail {
    if bytes.first() != Some(&b'[') {
        return SgrMouseTail::NotTail;
    }
    let mut introducer = true;
    let mut parameters = 0usize;
    let mut digits = 0usize;
    for (index, byte) in bytes[1..].iter().enumerate() {
        if introducer {
            if *byte != b'<' {
                return SgrMouseTail::Invalid;
            }
            introducer = false;
            continue;
        }
        match byte {
            b'0'..=b'9' => digits += 1,
            b';' => {
                // Three parameters exactly: a fourth `;` can never complete.
                if digits == 0 || parameters >= 2 {
                    return SgrMouseTail::Invalid;
                }
                parameters += 1;
                digits = 0;
            }
            b'M' | b'm' => {
                let last = index + 2 == bytes.len();
                return if last && is_complete_sgr_mouse_payload(&bytes[1..]) {
                    SgrMouseTail::Complete
                } else {
                    // A terminator before the third parameter, or bytes after
                    // it: a run like that never becomes a report.
                    SgrMouseTail::Invalid
                };
            }
            _ => return SgrMouseTail::Invalid,
        }
    }
    // Ran out of bytes without a terminator: still a valid prefix (`[` alone
    // included — the introducer simply has not arrived yet).
    SgrMouseTail::Open
}

/// Decode a complete ESC-less SGR mouse tail (`[<Cb;Cx;CyM|m`) into the mouse
/// event the ESC-prefixed [`decode_sgr_mouse`] would produce. `None` for a
/// shape outside crossterm's button grammar (an unknown button code), which
/// the gate releases as typed input instead of swallowing.
pub fn decode_sgr_mouse_tail(tail: &[u8]) -> Option<MouseEvent> {
    let body = tail.strip_prefix(b"[".as_slice())?;
    let events = decode_sgr_mouse(body)?;
    match events.into_iter().next()? {
        Event::Mouse(mouse) => Some(mouse),
        _ => None,
    }
}

/// `ESC O <final>` (crossterm's `parse_ss3`).
pub(crate) fn decode_ss3(body: &[u8]) -> Option<Vec<Event>> {
    if body.len() != 1 {
        return None;
    }
    let code = match body[0] {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        b'M' => KeyCode::Enter,
        _ => return None,
    };
    Some(vec![key_event(code, KeyModifiers::empty())])
}

/// `ESC [ <n> ~` / `ESC [ <n> ; <mods> ~`.
pub(crate) fn decode_tilde_key(primary: u32) -> Option<KeyCode> {
    Some(match primary {
        1 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        7 => KeyCode::Home,
        8 => KeyCode::End,
        11 => KeyCode::F(1),
        12 => KeyCode::F(2),
        13 => KeyCode::F(3),
        14 => KeyCode::F(4),
        15 => KeyCode::F(5),
        17 => KeyCode::F(6),
        18 => KeyCode::F(7),
        19 => KeyCode::F(8),
        20 => KeyCode::F(9),
        21 => KeyCode::F(10),
        23 => KeyCode::F(11),
        24 => KeyCode::F(12),
        _ => return None,
    })
}

/// CSI-u (`ESC [ <codepoint> ; <mods> [ : <kind> ] u`) codepoints.
pub(crate) fn decode_codepoint(codepoint: u32) -> Option<KeyCode> {
    Some(match codepoint {
        9 => KeyCode::Tab,
        13 => KeyCode::Enter,
        27 => KeyCode::Esc,
        32 => KeyCode::Char(' '),
        127 => KeyCode::Backspace,
        // Kitty's keypad Enter (upstream `keys.ts:311` `kpEnter: 57414`);
        // decoded as Enter like every other Kitty functional codepoint it has
        // an equivalent for.
        57414 => KeyCode::Enter,
        33..=126 => KeyCode::Char(char::from_u32(codepoint)?),
        128.. => KeyCode::Char(char::from_u32(codepoint)?),
        _ => return None,
    })
}

/// Split CSI parameters into `(primary, modifiers, event kind)`, accepting the
/// `a;b:c` CSI-u shape.
pub(crate) fn parse_csi_params(params: &[u8]) -> Option<(Option<u32>, Option<u32>, Option<u32>)> {
    if params.is_empty() {
        return Some((None, None, None));
    }
    let groups: Vec<&[u8]> = params.split(|byte| *byte == b';').collect();
    if groups.len() > 3 {
        return None;
    }
    let mut values = (None, None, None);
    for (index, group) in groups.iter().enumerate() {
        let (number, sub) = match group.iter().position(|byte| *byte == b':') {
            Some(colon) => (&group[..colon], Some(&group[colon + 1..])),
            None => (*group, None),
        };
        let value = if number.is_empty() {
            None
        } else {
            Some(std::str::from_utf8(number).ok()?.parse::<u32>().ok()?)
        };
        match index {
            0 => values.0 = value,
            1 => {
                values.1 = value;
                if let Some(sub) = sub {
                    if !sub.is_empty() {
                        values.2 = Some(std::str::from_utf8(sub).ok()?.parse::<u32>().ok()?);
                    }
                }
            }
            2 => {
                if !group.is_empty() {
                    values.2 = Some(std::str::from_utf8(group).ok()?.parse::<u32>().ok()?);
                }
            }
            _ => return None,
        }
    }
    Some(values)
}

/// crossterm's `parse_modifiers`: the mask minus one, bit 0 shift, 1 alt,
/// 2 ctrl, 3 super, 4 hyper, 5 meta.
pub(crate) fn decode_modifier_mask(mask: u32) -> KeyModifiers {
    let mask = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if mask & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if mask & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if mask & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if mask & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if mask & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if mask & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

/// crossterm's `parse_key_event_kind`.
pub(crate) fn decode_key_event_kind(kind: u32) -> KeyEventKind {
    match kind {
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

pub(crate) fn key_event(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}
