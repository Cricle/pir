use super::*;

/// Decode one Windows console `KEY_EVENT_RECORD.uChar` code unit into a key
/// code, pairing UTF-16 surrogate halves across records.
///
/// The console repeats a character's UTF-16 unit on the matching key-up
/// record. Pairing on a release would consume the pending high half and then
/// fail to decode `[high, high]`, clearing the state before the low half
/// arrives — which is why every non-BMP emoji used to vanish. Only a key-down
/// record may complete a pair; surrogate releases leave `surrogate` untouched.
/// BMP units decode directly (release records keep their key code, as before).
#[doc(hidden)]
pub fn decode_console_char(
    unit: u16,
    key_down: bool,
    surrogate: &mut Option<u16>,
) -> Option<KeyCode> {
    if !(0xD800..=0xDFFF).contains(&unit) {
        return char::from_u32(unit as u32).map(KeyCode::Char);
    }
    if !key_down {
        return None;
    }
    match surrogate.take() {
        Some(high) => char::decode_utf16([high, unit])
            .next()
            .and_then(Result::ok)
            .map(KeyCode::Char),
        None => {
            *surrogate = Some(unit);
            None
        }
    }
}

impl ConsoleBatchDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode one console record, appending every event it produces.
    pub fn push(&mut self, record: ConsoleBatchRecord, out: &mut Vec<Event>) {
        match record {
            ConsoleBatchRecord::Key {
                key_down,
                virtual_key_code,
                u_char,
                modifiers,
            } => {
                if let Some(code) = self.decode_key(key_down, virtual_key_code, u_char, modifiers) {
                    let kind = if key_down {
                        KeyEventKind::Press
                    } else {
                        KeyEventKind::Release
                    };
                    out.push(Event::Key(KeyEvent::new_with_kind(code, modifiers, kind)));
                }
            }
            ConsoleBatchRecord::Resize { x, y } => out.push(Event::Resize(
                (x as i32 + 1).max(0) as u16,
                (y as i32 + 1).max(0) as u16,
            )),
            ConsoleBatchRecord::Focus { focused } => {
                out.push(if focused {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
            }
        }
    }

    fn decode_key(
        &mut self,
        key_down: bool,
        vk: u16,
        unit: u16,
        modifiers: KeyModifiers,
    ) -> Option<KeyCode> {
        // Crossterm drops bare modifier records; the state they carry is
        // already folded into every following record.
        match vk {
            0x10..=0x12 => return None,
            0x08 => return Some(KeyCode::Backspace),
            0x09 if modifiers.contains(KeyModifiers::SHIFT) => return Some(KeyCode::BackTab),
            0x09 => return Some(KeyCode::Tab),
            0x0D => return Some(KeyCode::Enter),
            0x1B => return Some(KeyCode::Esc),
            0x21 => return Some(KeyCode::PageUp),
            0x22 => return Some(KeyCode::PageDown),
            0x23 => return Some(KeyCode::End),
            0x24 => return Some(KeyCode::Home),
            0x25 => return Some(KeyCode::Left),
            0x26 => return Some(KeyCode::Up),
            0x27 => return Some(KeyCode::Right),
            0x28 => return Some(KeyCode::Down),
            0x2D => return Some(KeyCode::Insert),
            0x2E => return Some(KeyCode::Delete),
            0x70..=0x87 => return Some(KeyCode::F((vk - 0x70 + 1) as u8)),
            _ => {}
        }
        if unit == 0 {
            // No character: recover Ctrl+letter / Ctrl+digit.
            return match vk {
                0x41..=0x5A => Some(KeyCode::Char((b'a' + (vk as u8 - b'A')) as char)),
                0x30..=0x39 => Some(KeyCode::Char(vk as u8 as char)),
                0x20 => Some(KeyCode::Char(' ')),
                _ => None,
            };
        }
        if (0xD800..=0xDFFF).contains(&unit) {
            return decode_console_char(unit, key_down, &mut self.surrogate);
        }
        if unit < 0x20 {
            // Control code: map the key that produced it back to its
            // letter/digit (crossterm uses ToUnicodeEx for this; VK+control
            // code is equivalent for the ASCII chords the TUI binds).
            return Some(match vk {
                0x41..=0x5A => KeyCode::Char((b'a' + (vk as u8 - b'A')) as char),
                0x30..=0x39 => KeyCode::Char(vk as u8 as char),
                0x20 => KeyCode::Char(' '),
                _ => match char::from_u32(unit as u32 + 0x40) {
                    Some(ch) if ch.is_ascii_graphic() => KeyCode::Char(ch),
                    _ => return None,
                },
            });
        }
        let code = KeyCode::Char(char::from_u32(unit as u32).unwrap_or('\0'));
        if matches!(code, KeyCode::Char('\0')) {
            return None;
        }
        Some(code)
    }
}

/// Decode one batch of [`ConsoleBatchRecord`]s exactly as the Windows batch
/// reader would. Test seam for the first-record path; the live loop keeps one
/// [`ConsoleBatchDecoder`] so a surrogate pair may straddle drains.
#[doc(hidden)]
pub fn decode_console_batch(records: &[ConsoleBatchRecord]) -> Vec<Event> {
    let mut decoder = ConsoleBatchDecoder::new();
    let mut out = Vec::new();
    for record in records {
        decoder.push(*record, &mut out);
    }
    out
}

impl ConsoleVtInputDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Buffer one console record, appending every event that becomes ready.
    pub fn push(&mut self, record: ConsoleBatchRecord, out: &mut Vec<Event>) {
        match record {
            ConsoleBatchRecord::Key {
                key_down, u_char, ..
            } => {
                if let Some(character) = self.decode_char(key_down, u_char) {
                    let mut buffer = [0u8; 4];
                    self.pending
                        .extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                }
            }
            ConsoleBatchRecord::Resize { x, y } => {
                // Resize/focus are console-level, never paste payload: flush
                // the bytes read before them first so input order is exact.
                self.finish(Instant::now(), out);
                out.push(Event::Resize(
                    (x as i32 + 1).max(0) as u16,
                    (y as i32 + 1).max(0) as u16,
                ));
            }
            ConsoleBatchRecord::Focus { focused } => {
                self.finish(Instant::now(), out);
                out.push(if focused {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
            }
        }
    }

    fn decode_char(&mut self, key_down: bool, unit: u16) -> Option<char> {
        if unit == 0 {
            return None;
        }
        if (0xD800..=0xDFFF).contains(&unit) {
            if (0xDC00..=0xDFFF).contains(&unit) {
                let high = self.high_surrogate.take()?;
                return char::decode_utf16([high, unit]).next().and_then(Result::ok);
            }
            self.high_surrogate = Some(unit);
            return None;
        }
        if !key_down {
            return None;
        }
        char::from_u32(u32::from(unit))
    }

    /// Feed the buffered VT bytes through the byte buffer, then flush a
    /// sequence window that already expired. The event loop calls this once
    /// per drained console batch and from the poll deadline.
    pub fn finish(&mut self, now: Instant, out: &mut Vec<Event>) {
        if !self.pending.is_empty() {
            let bytes = std::mem::take(&mut self.pending);
            let sequences = self.stdin.process(&bytes, now);
            out.extend(crate::stdin_buffer::stdin_events_to_events(sequences));
        }
        let due = self.stdin.flush_due(now);
        out.extend(crate::stdin_buffer::stdin_events_to_events(due));
    }

    /// The pending sequence-timeout deadline, for the loop's poll timeout.
    pub fn pending_deadline(&self) -> Option<Instant> {
        self.stdin.pending_deadline()
    }
}

/// Decode one batch of [`ConsoleBatchRecord`]s through the VT byte model
/// exactly as the Windows VT reader would. Test seam mirroring
/// [`decode_console_batch`].
#[doc(hidden)]
pub fn decode_console_vt_batch(records: &[ConsoleBatchRecord]) -> Vec<Event> {
    let mut decoder = ConsoleVtInputDecoder::new();
    let mut out = Vec::new();
    for record in records {
        decoder.push(*record, &mut out);
    }
    let now = Instant::now();
    decoder.finish(now, &mut out);
    decoder.finish(now + Duration::from_secs(1), &mut out);
    out
}

/// Windows console input batch reader (TUI-P4).
///
/// Crossterm's Windows source reads `INPUT_RECORD`s one at a time: each
/// `event::read` is a `WaitForSingleObject` + `GetNumberOfConsoleInputEvents`
/// + `ReadConsoleInputW` round trip. A 10k-line paste arrives as ~600k
///
/// records (press+release per character), so that path capped at ~9k
/// events/s — 30 s for the payload. `crossterm_winapi::Console::read_console_input`
/// drains every queued record in one call; this module converts those
/// records to the same `Event` shapes crossterm would have produced.
///
/// Used only on Windows. It is the primary reader while it is available: the
/// main loop waits on [`BatchReader::pending`] instead of `event::poll`, so
/// crossterm's parser never consumes the first console record (see
/// [`wait_for_win_batch_input`]). Ordering and the per-event gate stay
/// unchanged.
#[cfg(windows)]
pub(crate) mod win_batch_input {
    use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use crossterm_winapi::{
        Console, ControlKeyState, EventFlags, Handle, HandleType, InputRecord, ScreenBuffer,
    };

    use super::{ConsoleBatchDecoder, ConsoleBatchRecord, ConsoleVtInputDecoder};

    const SHIFT_PRESSED: u32 = 0x0010;
    const LEFT_ALT_PRESSED: u32 = 0x0002;
    const RIGHT_ALT_PRESSED: u32 = 0x0001;
    const LEFT_CTRL_PRESSED: u32 = 0x0008;
    const RIGHT_CTRL_PRESSED: u32 = 0x0004;

    pub(crate) struct BatchReader {
        console: Console,
        /// The same (shared) console input handle, kept for the idle wait's
        /// `WaitForMultipleObjects` call. `Console` does not expose its
        /// handle; a shared `Handle` clone does not close it on drop.
        input_handle: Handle,
        decoder: ConsoleBatchDecoder,
        /// `Some` when `ENABLE_VIRTUAL_TERMINAL_INPUT` is installed: the
        /// console then queues the terminal's VT byte stream as per-unit
        /// `KEY_EVENT` records, which must go through the byte model rather
        /// than the key-record decoder (see [`ConsoleVtInputDecoder`]).
        vt: Option<ConsoleVtInputDecoder>,
        left: bool,
        right: bool,
        middle: bool,
    }

    impl BatchReader {
        pub(crate) fn new() -> Option<Self> {
            let handle = Handle::new(HandleType::InputHandle).ok()?;
            let input_handle = handle.clone();
            let console = Console::from(handle);
            // This reader is the PRIMARY input source while it exists, so it
            // must only exist for a real console input buffer. A redirected
            // stdin (pipe/file) has no console queue to wait on; the caller
            // falls back to crossterm's event source, exactly as before.
            console.number_of_console_input_events().ok()?;
            let vt = matches!(
                crate::stdin_buffer::windows_vt_input_status(),
                crate::stdin_buffer::VtInputStatus::FlagSet
            )
            .then(ConsoleVtInputDecoder::new);
            Some(Self {
                console,
                input_handle,
                decoder: ConsoleBatchDecoder::new(),
                vt,
                left: false,
                right: false,
                middle: false,
            })
        }

        /// Whether the console delivers the raw VT byte stream (VT input
        /// mode). The event loop uses this to skip crossterm's record parser.
        pub(crate) fn uses_vt_bytes(&self) -> bool {
            self.vt.is_some()
        }

        /// Records already queued in the console input buffer.
        pub(crate) fn pending(&self) -> usize {
            self.console.number_of_console_input_events().unwrap_or(0) as usize
        }

        /// Raw console input HANDLE for the idle wait's
        /// `WaitForMultipleObjects` (windows-sys' HANDLE is `isize`).
        pub(crate) fn input_handle_raw(&self) -> isize {
            *self.input_handle as isize
        }

        /// Drain every currently queued record (never blocks; returns empty
        /// when another reader won the race).
        pub(crate) fn drain(&mut self, out: &mut Vec<Event>) {
            let Ok(records) = self.console.read_console_input() else {
                return;
            };
            for record in records {
                if let Some(vt) = self.vt.as_mut() {
                    match record {
                        InputRecord::KeyEvent(key) => vt.push(
                            ConsoleBatchRecord::Key {
                                key_down: key.key_down,
                                virtual_key_code: key.virtual_key_code,
                                u_char: key.u_char,
                                modifiers: Self::modifiers(&key.control_key_state),
                            },
                            out,
                        ),
                        // In VT mode the terminal's mouse reports arrive in
                        // the byte stream (SGR sequences, decoded by the byte
                        // model). A MOUSE_EVENT record is still handled for a
                        // console that reports both.
                        InputRecord::MouseEvent(mouse) => {
                            vt.finish(std::time::Instant::now(), out);
                            self.push_mouse(&mouse, out);
                        }
                        InputRecord::WindowBufferSizeEvent(size) => vt.push(
                            ConsoleBatchRecord::Resize {
                                x: size.size.x,
                                y: size.size.y,
                            },
                            out,
                        ),
                        InputRecord::FocusEvent(focus) => vt.push(
                            ConsoleBatchRecord::Focus {
                                focused: focus.set_focus,
                            },
                            out,
                        ),
                        InputRecord::MenuEvent(_) => {}
                    }
                    continue;
                }
                match record {
                    InputRecord::KeyEvent(key) => self.decoder.push(
                        ConsoleBatchRecord::Key {
                            key_down: key.key_down,
                            virtual_key_code: key.virtual_key_code,
                            u_char: key.u_char,
                            modifiers: Self::modifiers(&key.control_key_state),
                        },
                        out,
                    ),
                    InputRecord::MouseEvent(mouse) => self.push_mouse(&mouse, out),
                    InputRecord::WindowBufferSizeEvent(size) => self.decoder.push(
                        ConsoleBatchRecord::Resize {
                            x: size.size.x,
                            y: size.size.y,
                        },
                        out,
                    ),
                    InputRecord::FocusEvent(focus) => self.decoder.push(
                        ConsoleBatchRecord::Focus {
                            focused: focus.set_focus,
                        },
                        out,
                    ),
                    InputRecord::MenuEvent(_) => {}
                }
            }
            if let Some(vt) = self.vt.as_mut() {
                vt.finish(std::time::Instant::now(), out);
            }
        }

        /// Release a VT sequence window that expired with no new record.
        pub(crate) fn flush_vt_due(&mut self, now: std::time::Instant) -> Vec<Event> {
            let Some(vt) = self.vt.as_mut() else {
                return Vec::new();
            };
            let mut out = Vec::new();
            vt.finish(now, &mut out);
            out
        }

        /// The VT byte buffer's pending sequence deadline, for the event
        /// loop's poll timeout (a lone ESC must flush on its own schedule).
        pub(crate) fn vt_deadline(&self) -> Option<std::time::Instant> {
            self.vt
                .as_ref()
                .and_then(ConsoleVtInputDecoder::pending_deadline)
        }

        fn modifiers(state: &ControlKeyState) -> KeyModifiers {
            let mut modifiers = KeyModifiers::empty();
            if state.has_state(SHIFT_PRESSED) {
                modifiers |= KeyModifiers::SHIFT;
            }
            if state.has_state(LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) {
                modifiers |= KeyModifiers::CONTROL;
            }
            if state.has_state(LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) {
                modifiers |= KeyModifiers::ALT;
            }
            modifiers
        }

        fn push_mouse(&mut self, mouse: &crossterm_winapi::MouseEvent, out: &mut Vec<Event>) {
            let modifiers = Self::modifiers(&mouse.control_key_state);
            let x = mouse.mouse_position.x.max(0) as u16;
            let y = ScreenBuffer::current()
                .ok()
                .and_then(|buffer| buffer.info().ok())
                .map(|info| info.terminal_window().top)
                .map_or(mouse.mouse_position.y.max(0) as u16, |top| {
                    (mouse.mouse_position.y - top).max(0) as u16
                });
            let buttons = mouse.button_state;
            let kind = match mouse.event_flags {
                EventFlags::PressOrRelease | EventFlags::DoubleClick => {
                    if buttons.left_button() && !self.left {
                        Some(MouseEventKind::Down(MouseButton::Left))
                    } else if !buttons.left_button() && self.left {
                        Some(MouseEventKind::Up(MouseButton::Left))
                    } else if buttons.right_button() && !self.right {
                        Some(MouseEventKind::Down(MouseButton::Right))
                    } else if !buttons.right_button() && self.right {
                        Some(MouseEventKind::Up(MouseButton::Right))
                    } else if buttons.middle_button() && !self.middle {
                        Some(MouseEventKind::Down(MouseButton::Middle))
                    } else if !buttons.middle_button() && self.middle {
                        Some(MouseEventKind::Up(MouseButton::Middle))
                    } else {
                        None
                    }
                }
                EventFlags::MouseMoved => {
                    let button = if buttons.right_button() {
                        MouseButton::Right
                    } else if buttons.middle_button() {
                        MouseButton::Middle
                    } else {
                        MouseButton::Left
                    };
                    Some(if buttons.release_button() {
                        MouseEventKind::Moved
                    } else {
                        MouseEventKind::Drag(button)
                    })
                }
                EventFlags::MouseWheeled => {
                    if buttons.scroll_down() {
                        Some(MouseEventKind::ScrollDown)
                    } else if buttons.scroll_up() {
                        Some(MouseEventKind::ScrollUp)
                    } else {
                        None
                    }
                }
                EventFlags::MouseHwheeled => {
                    if buttons.scroll_left() {
                        Some(MouseEventKind::ScrollLeft)
                    } else if buttons.scroll_right() {
                        Some(MouseEventKind::ScrollRight)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            self.left = buttons.left_button();
            self.right = buttons.right_button();
            self.middle = buttons.middle_button();
            if let Some(kind) = kind {
                out.push(Event::Mouse(MouseEvent {
                    kind,
                    column: x,
                    row: y,
                    modifiers,
                }));
            }
        }
    }
}
