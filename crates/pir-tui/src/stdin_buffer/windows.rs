use super::*;

// ---------------------------------------------------------------------------
// Windows VT input (upstream terminal.ts:414-427)
// ---------------------------------------------------------------------------

/// Upstream `enableWindowsVTInput`'s platform gate: `win32` only.
pub fn should_enable_windows_vt_input(platform: &str) -> bool {
    platform == "win32"
}

/// Upstream native helper `enableVirtualTerminalInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VtInputOutcome {
    /// Not a Windows console: upstream returns before touching anything.
    UnsupportedPlatform,
    /// The console mode could not be read or set (upstream's `catch`: Shift+Tab
    /// then arrives as plain Tab).
    Unavailable,
    /// The flag was already part of the console mode.
    AlreadySet,
    /// `ENABLE_VIRTUAL_TERMINAL_INPUT` was added.
    Enabled,
}

/// Read-only view of the console input mode: safe to call without changing
/// anything (the TUI's own enable/restore pair is exercised at startup).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VtInputStatus {
    /// Not a Windows console.
    UnsupportedPlatform,
    /// No console input mode could be read (stdin is a pipe, or the console
    /// refuses access — upstream's `catch`).
    Unavailable,
    /// The console is available and VT input is off.
    FlagAbsent,
    /// The console is available and VT input is on.
    FlagSet,
}

/// Pure decision table behind [`enable_windows_vt_input`]: the mode to install
/// (current mode plus `ENABLE_VIRTUAL_TERMINAL_INPUT`), or `None` when the
/// flag is already set (upstream `mode | ENABLE_VIRTUAL_TERMINAL_INPUT`).
pub fn vt_input_mode_change(current: u32) -> Option<u32> {
    (current & ENABLE_VIRTUAL_TERMINAL_INPUT == 0)
        .then_some(current | ENABLE_VIRTUAL_TERMINAL_INPUT)
}

/// The `ENABLE_VIRTUAL_TERMINAL_INPUT` bit before
/// [`enable_windows_vt_input`] changed it: `-1` when nothing was captured,
/// otherwise `0`/`1` for the saved bit. Only the flag is saved — the rest of
/// the console mode belongs to raw mode and must not be written back (see
/// [`restore_vt_input_bits`]).
#[cfg(windows)]
pub(crate) fn previous_vt_input_enabled() -> &'static std::sync::atomic::AtomicI64 {
    static PREVIOUS_VT_INPUT_ENABLED: std::sync::atomic::AtomicI64 =
        std::sync::atomic::AtomicI64::new(-1);
    &PREVIOUS_VT_INPUT_ENABLED
}

/// The `ENABLE_QUICK_EDIT_MODE` bit before [`disable_windows_quick_edit`]
/// cleared it: `-1` when nothing was captured, otherwise `0`/`1` for the saved
/// bit. Saving the whole mode would write the raw-mode bits back on restore
/// (see [`restore_quick_edit_bits`]).
#[cfg(windows)]
pub(crate) fn previous_quick_edit_enabled() -> &'static std::sync::atomic::AtomicI64 {
    static PREVIOUS_QUICK_EDIT_ENABLED: std::sync::atomic::AtomicI64 =
        std::sync::atomic::AtomicI64::new(-1);
    &PREVIOUS_QUICK_EDIT_ENABLED
}

/// The mode [`disable_windows_quick_edit`] installs: clear QuickEdit and keep
/// every other bit.
pub fn quick_edit_disabled_mode(current: u32) -> u32 {
    (current | ENABLE_EXTENDED_FLAGS) & !ENABLE_QUICK_EDIT_MODE
}

/// Read-modify-write the QuickEdit bit onto a freshly read console mode.
///
/// Only the saved bit is re-applied: `current` keeps every other flag,
/// including the `ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT |
/// ENABLE_PROCESSED_INPUT` bits `disable_raw_mode` has just restored. Writing
/// back a full mode captured under raw mode would clear those bits again and
/// leave the user's shell without echo or line editing.
#[doc(hidden)]
pub fn restore_quick_edit_bits(current: u32, saved_enabled: bool) -> u32 {
    if saved_enabled {
        current | ENABLE_QUICK_EDIT_MODE
    } else {
        current & !ENABLE_QUICK_EDIT_MODE
    }
}

/// Read-modify-write the `ENABLE_VIRTUAL_TERMINAL_INPUT` bit onto a freshly
/// read console mode; every other bit is preserved for the same reason as
/// [`restore_quick_edit_bits`].
#[doc(hidden)]
pub fn restore_vt_input_bits(current: u32, saved_enabled: bool) -> u32 {
    if saved_enabled {
        current | ENABLE_VIRTUAL_TERMINAL_INPUT
    } else {
        current & !ENABLE_VIRTUAL_TERMINAL_INPUT
    }
}

/// Clear `ENABLE_QUICK_EDIT_MODE` on the console input handle.
///
/// With QuickEdit enabled (classic conhost default) a mouse selection suspends
/// all console output until the user presses Esc, which blocks
/// `Terminal::write` forever and looks like a dead TUI. `enable_raw_mode` only
/// clears LINE/ECHO/PROCESSED, so the TUI clears this flag itself and restores
/// it on cleanup. Best-effort: a non-console stdin is left untouched.
#[cfg(windows)]
pub fn disable_windows_quick_edit() -> bool {
    use std::sync::atomic::Ordering;

    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return false;
    };
    let console = ConsoleMode::from(handle);
    let Ok(mode) = console.mode() else {
        return false;
    };
    if mode & ENABLE_QUICK_EDIT_MODE == 0 {
        return false;
    }
    if console.set_mode(quick_edit_disabled_mode(mode)).is_err() {
        return false;
    }
    previous_quick_edit_enabled().store(1, Ordering::Relaxed);
    true
}

/// Non-Windows: QuickEdit is a Windows console concept.
#[cfg(not(windows))]
pub fn disable_windows_quick_edit() -> bool {
    false
}

/// Restore the QuickEdit bit captured by [`disable_windows_quick_edit`].
///
/// Reads the *current* console mode first and toggles only the QuickEdit bit
/// ([`restore_quick_edit_bits`]): cleanup runs after `disable_raw_mode()`, so
/// the current mode already carries the restored line/echo/processed bits and
/// those must survive.
#[cfg(windows)]
pub fn restore_windows_quick_edit() {
    use std::sync::atomic::Ordering;

    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    let previous = previous_quick_edit_enabled().swap(-1, Ordering::Relaxed);
    if previous < 0 {
        return;
    }
    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return;
    };
    let console = ConsoleMode::from(handle);
    let Ok(current) = console.mode() else {
        return;
    };
    let _ = console.set_mode(restore_quick_edit_bits(current, previous != 0));
}

/// Restore the console mode captured by [`disable_windows_quick_edit`].
#[cfg(not(windows))]
pub fn restore_windows_quick_edit() {}

/// The mode [`disable_windows_mouse_input`] installs: clear
/// `ENABLE_MOUSE_INPUT`, keep every other bit. Extended flags stay set so the
/// write is accepted by consoles that require the flag for mode changes.
#[doc(hidden)]
pub fn mouse_input_disabled_mode(current: u32) -> u32 {
    (current | ENABLE_EXTENDED_FLAGS) & !ENABLE_MOUSE_INPUT
}

/// Clear the console's `ENABLE_MOUSE_INPUT` bit on teardown (best-effort).
///
/// ConPTY's default input mode has the bit set, so crossterm's
/// `DisableMouseCapture` (restore-the-saved-mode) is a no-op and conhost keeps
/// the host terminal in SGR mouse-reporting mode after pir exits. Clearing the
/// bit makes conhost emit its `ESC[?1003;1006l` on the way out, which is the
/// state change the outer terminal observes.
#[cfg(windows)]
pub fn disable_windows_mouse_input() -> bool {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return false;
    };
    let console = ConsoleMode::from(handle);
    let Ok(mode) = console.mode() else {
        return false;
    };
    if mode & ENABLE_MOUSE_INPUT == 0 {
        return false;
    }
    console.set_mode(mouse_input_disabled_mode(mode)).is_ok()
}

/// Non-Windows: mouse capture is not a console input mode.
#[cfg(not(windows))]
pub fn disable_windows_mouse_input() -> bool {
    false
}

/// Probe the console input mode without changing it.
#[cfg(windows)]
pub fn windows_vt_input_status() -> VtInputStatus {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return VtInputStatus::Unavailable;
    };
    let Ok(mode) = ConsoleMode::from(handle).mode() else {
        return VtInputStatus::Unavailable;
    };
    if mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0 {
        VtInputStatus::FlagSet
    } else {
        VtInputStatus::FlagAbsent
    }
}

/// Probe the console input mode without changing it.
#[cfg(not(windows))]
pub fn windows_vt_input_status() -> VtInputStatus {
    VtInputStatus::UnsupportedPlatform
}

/// Temporarily switch a Windows console to INPUT_RECORD mode while a
/// synchronous crossterm picker owns stdin. The guard restores the exact VT
/// flag that was present on entry, including a flag inherited from the parent
/// terminal (which startup's one-shot capture intentionally does not own).
pub struct WindowsVtInputPickerGuard {
    pub(crate) previous_enabled: Option<bool>,
}

impl Drop for WindowsVtInputPickerGuard {
    fn drop(&mut self) {
        if let Some(previous_enabled) = self.previous_enabled {
            restore_windows_vt_input_state(previous_enabled);
        }
    }
}

/// Enter the console mode expected by synchronous crossterm pickers.
#[cfg(windows)]
pub fn suspend_windows_vt_input_for_picker() -> WindowsVtInputPickerGuard {
    let previous_enabled = match windows_vt_input_status() {
        VtInputStatus::FlagSet => set_windows_vt_input_enabled(false).then_some(true),
        VtInputStatus::FlagAbsent => Some(false),
        VtInputStatus::Unavailable | VtInputStatus::UnsupportedPlatform => None,
    };
    WindowsVtInputPickerGuard { previous_enabled }
}

/// Non-Windows pickers do not have a console VT mode to change.
#[cfg(not(windows))]
pub fn suspend_windows_vt_input_for_picker() -> WindowsVtInputPickerGuard {
    WindowsVtInputPickerGuard {
        previous_enabled: None,
    }
}

#[cfg(windows)]
pub(crate) fn set_windows_vt_input_enabled(enabled: bool) -> bool {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return false;
    };
    let console = ConsoleMode::from(handle);
    let Ok(current) = console.mode() else {
        return false;
    };
    let next = restore_vt_input_bits(current, enabled);
    next == current || console.set_mode(next).is_ok()
}

#[cfg(windows)]
pub(crate) fn restore_windows_vt_input_state(enabled: bool) {
    let _ = set_windows_vt_input_enabled(enabled);
}

#[cfg(not(windows))]
pub(crate) fn restore_windows_vt_input_state(_enabled: bool) {}

///
/// The TUI reaches this only through the `PIR_TUI_VT_INPUT=1` opt-in:
/// crossterm's Windows `INPUT_RECORD` parser cannot round-trip the console's
/// VT translation, so the default startup path leaves the flag off (see the
/// call site in `crate::terminal`).
#[cfg(windows)]
pub fn enable_windows_vt_input() -> VtInputOutcome {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};
    use std::sync::atomic::Ordering;

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return VtInputOutcome::Unavailable;
    };
    let console = ConsoleMode::from(handle);
    let Ok(mode) = console.mode() else {
        return VtInputOutcome::Unavailable;
    };
    let Some(next) = vt_input_mode_change(mode) else {
        return VtInputOutcome::AlreadySet;
    };
    if console.set_mode(next).is_err() {
        return VtInputOutcome::Unavailable;
    }
    previous_vt_input_enabled().store(
        i64::from(mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0),
        Ordering::Relaxed,
    );
    VtInputOutcome::Enabled
}

/// Enable `ENABLE_VIRTUAL_TERMINAL_INPUT` on stdin, best-effort.
#[cfg(not(windows))]
pub fn enable_windows_vt_input() -> VtInputOutcome {
    VtInputOutcome::UnsupportedPlatform
}

/// Restore the `ENABLE_VIRTUAL_TERMINAL_INPUT` bit captured by
/// [`enable_windows_vt_input`] (upstream never does this; pir restores it so
/// the flag cannot leak to the parent console). Like
/// [`restore_windows_quick_edit`], this reads the current mode and toggles
/// only the saved bit.
#[cfg(windows)]
pub fn restore_windows_vt_input() {
    use crossterm_winapi::{ConsoleMode, Handle, HandleType};
    use std::sync::atomic::Ordering;

    let previous = previous_vt_input_enabled().swap(-1, Ordering::Relaxed);
    if previous < 0 {
        return;
    }
    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return;
    };
    let console = ConsoleMode::from(handle);
    let Ok(current) = console.mode() else {
        return;
    };
    let _ = console.set_mode(restore_vt_input_bits(current, previous != 0));
}

/// Restore the console mode captured by [`enable_windows_vt_input`].
#[cfg(not(windows))]
pub fn restore_windows_vt_input() {}

// ---------------------------------------------------------------------------
// Windows console input peek (the startup color query's non-consuming reader)
// ---------------------------------------------------------------------------

/// One console input record (`INPUT_RECORD`, `wincon.h`) as far as the color
/// query's reader needs it. The reader only ever looks at `KEY_EVENT` records;
/// the other variants (mouse, resize, focus, menu) are 4- to 16-byte payloads
/// in the same place, so their bytes are read as the key fields and reported as
/// "not a key" by [`Self::key_bytes`].
///
/// The layout is the documented one — a `WORD` `EventType`, two bytes of
/// padding to the event union's alignment, then the 16-byte union whose first
/// member is `KEY_EVENT_RECORD` — and is pinned by the compile-time assertion
/// in `console_peek` plus the offset tests in
/// `tests/suites/tui_stdin_decoding.rs`.
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConsoleInputRecord {
    /// `INPUT_RECORD.EventType` ([`KEY_EVENT_TYPE`] for a key press).
    pub event_type: u16,
    /// Padding to the event union's four-byte alignment.
    pub padding: u16,
    /// `KEY_EVENT_RECORD.bKeyDown` (a `BOOL`: nonzero while the key is held).
    pub key_down: i32,
    /// `KEY_EVENT_RECORD.wRepeatCount`.
    pub repeat_count: u16,
    /// `KEY_EVENT_RECORD.wVirtualKeyCode` (unused by the reader).
    pub virtual_key_code: u16,
    /// `KEY_EVENT_RECORD.wVirtualScanCode` (unused by the reader).
    pub virtual_scan_code: u16,
    /// `KEY_EVENT_RECORD.uChar.UnicodeChar` (one UTF-16 unit).
    pub u_char: u16,
    /// `KEY_EVENT_RECORD.dwControlKeyState` (unused by the reader).
    pub control_key_state: u32,
}

/// `KEY_EVENT` (`INPUT_RECORD.EventType`).
#[cfg(windows)]
pub const KEY_EVENT_TYPE: u16 = 0x0001;

#[cfg(windows)]
impl ConsoleInputRecord {
    /// The input bytes this record stands for: the pressed character, repeated
    /// `repeat_count` times. `None` for every other record — a key release, a
    /// key without a character, a UTF-16 surrogate half (a non-BMP character
    /// arrives as two records and is not reply material on its own), or a
    /// mouse/resize/focus/menu record. The reader treats those as "not reply
    /// material" and leaves them in the console queue.
    pub fn key_bytes(&self) -> Option<Vec<u8>> {
        if self.event_type != KEY_EVENT_TYPE || self.key_down == 0 || self.repeat_count == 0 {
            return None;
        }
        // `u_char == 0` is the "no character" key (arrows/function keys carry a
        // VK and no `UnicodeChar`) — not reply material, and a NUL byte must
        // never enter the reply walk.
        if self.u_char == 0 {
            return None;
        }
        let character = char::from_u32(u32::from(self.u_char))?;
        let mut bytes = Vec::with_capacity(usize::from(self.repeat_count) * character.len_utf8());
        let mut buffer = [0u8; 4];
        for _ in 0..self.repeat_count {
            bytes.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
        }
        Some(bytes)
    }
}

/// Peek at the console's pending input records **without consuming them**
/// (`PeekConsoleInputW`; see [`ConsoleInputRecord`]).
///
/// Returns at most `max_records` records, and an empty vector when stdin is not
/// a console, when nothing is pending, or when a call fails. A caller that
/// looks at pending input this way can decide what is a terminal reply before
/// taking anything out of the console queue — which is what keeps the startup
/// color query from swallowing keyboard input on a console that never answers
/// it (nothing is pending there, so nothing is ever taken).
#[cfg(windows)]
pub fn peek_pending_console_input(max_records: usize) -> Vec<ConsoleInputRecord> {
    use crossterm_winapi::{Console, Handle, HandleType};

    if max_records == 0 {
        return Vec::new();
    }
    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return Vec::new();
    };
    let console = Console::from(handle.clone());
    let Ok(pending) = console.number_of_console_input_events() else {
        return Vec::new();
    };
    let capacity = (pending as usize).min(max_records);
    if capacity == 0 {
        return Vec::new();
    }
    let mut records = vec![ConsoleInputRecord::default(); capacity];
    let read = console_peek::peek(*handle as usize, &mut records);
    records.truncate(read as usize);
    records
}

/// Consume `count` input records from the console queue (`ReadConsoleInputW`,
/// reached through `crossterm_winapi`'s safe wrapper).
///
/// Each record is checked to be pending immediately before it is read, so this
/// never blocks — not even when the console's input changed since the caller
/// peeked. Reading stops at the first record that is not pending, and the
/// number of records actually taken is returned, so a caller that mirrored its
/// buffer from a peek never records a byte that is still queued.
#[cfg(windows)]
pub fn consume_console_records(count: usize) -> usize {
    use crossterm_winapi::{Console, Handle, HandleType};

    let Ok(handle) = Handle::new(HandleType::InputHandle) else {
        return 0;
    };
    let console = Console::from(handle);
    let mut taken = 0;
    for _ in 0..count {
        if console.number_of_console_input_events().unwrap_or(0) == 0 {
            break;
        }
        if console.read_single_input_event().is_err() {
            break;
        }
        taken += 1;
    }
    taken
}

/// The one raw Win32 call the TUI makes: `PeekConsoleInputW` (`wincon.h`).
///
/// `crossterm_winapi` wraps `GetNumberOfConsoleInputEvents` and
/// `ReadConsoleInputW`, but not the peek — and the peek is the whole point of
/// [`peek_pending_console_input`]: it is the only way to inspect the records a
/// console has queued without taking them. The crate denies `unsafe_code`; this
/// module is its documented TUI exception, mirroring `src/env_daemon/pty.rs`.
#[cfg(windows)]
mod console_peek {
    #![allow(unsafe_code)]

    use std::ffi::c_void;

    use super::ConsoleInputRecord;

    /// The `INPUT_RECORD` layout this module mirrors: `WORD` `EventType`, two
    /// bytes of padding to the union's four-byte alignment, 16-byte union.
    const _: () = assert!(std::mem::size_of::<ConsoleInputRecord>() == 20);

    #[link(name = "kernel32")]
    extern "system" {
        /// `PeekConsoleInputW(console_input, buffer, length, events_read)`
        /// (`wincon.h`): copies up to `length` pending records into `buffer`
        /// **without** removing them from the console's input queue.
        fn PeekConsoleInputW(
            console_input: *mut c_void,
            buffer: *mut ConsoleInputRecord,
            length: u32,
            events_read: *mut u32,
        ) -> i32;
    }

    /// Peek up to `records.len()` records through the console input handle,
    /// returning how many were read (0 when the call fails).
    pub(super) fn peek(handle: usize, records: &mut [ConsoleInputRecord]) -> u32 {
        let mut read = 0u32;
        // SAFETY: `handle` is the process' console input handle, obtained from
        // `crossterm_winapi::Handle`; `records` is a live slice whose element
        // type mirrors `INPUT_RECORD` (asserted above); the call only copies
        // pending records into that buffer and reports how many it wrote.
        let ok = unsafe {
            PeekConsoleInputW(
                handle as *mut c_void,
                records.as_mut_ptr(),
                records.len() as u32,
                &mut read,
            )
        };
        if ok == 0 {
            0
        } else {
            read.min(records.len() as u32)
        }
    }
}

#[cfg(test)]
mod mouse_mode_tests {
    use super::{mouse_input_disabled_mode, ENABLE_EXTENDED_FLAGS, ENABLE_MOUSE_INPUT};

    /// Teardown clears the mouse-input bit and preserves every other flag.
    /// `0x01f7` is the mode a bare ConPTY child actually observes (measured),
    /// i.e. the bit crossterm's restore-the-saved-mode disable leaves set.
    #[test]
    fn teardown_clears_mouse_input_and_keeps_the_rest() {
        let current = 0x01f7u32;
        assert_ne!(current & ENABLE_MOUSE_INPUT, 0);
        let next = mouse_input_disabled_mode(current);
        assert_eq!(next & ENABLE_MOUSE_INPUT, 0);
        assert_eq!(next & ENABLE_EXTENDED_FLAGS, ENABLE_EXTENDED_FLAGS);
        assert_eq!(
            next & !ENABLE_MOUSE_INPUT,
            current & !ENABLE_MOUSE_INPUT,
            "no other console mode bit may change"
        );
        // Idempotent on a mode that already has it clear.
        assert_eq!(mouse_input_disabled_mode(next), next);
    }
}
