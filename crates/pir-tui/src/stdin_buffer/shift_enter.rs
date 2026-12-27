use super::*;

// ---------------------------------------------------------------------------
// Shift+Enter synthesis (upstream terminal.ts:44-73, :390-400)
// ---------------------------------------------------------------------------

/// Upstream `isAppleTerminalSession`: macOS running Apple's Terminal.app.
///
/// Node spells the platform `darwin`, Rust's [`std::env::consts::OS`] spells
/// it `macos`; both are accepted so the environment caller is not a dead gate.
pub fn is_apple_terminal_session(platform: &str, term_program: Option<&str>) -> bool {
    matches!(platform, "darwin" | "macos") && term_program == Some("Apple_Terminal")
}

/// Whether native Shift+Enter detection runs on this platform (upstream
/// `forwardInputSequence`: `isAppleTerminalSession() || process.platform ===
/// "win32"`).
///
/// Both platform spellings are accepted: Node's (`win32`, `darwin`) and the
/// one [`std::env::consts::OS`] produces (`windows`, `macos`), which is what
/// [`StdinGate::from_env`] passes.
pub fn native_shift_detection_enabled(platform: &str, term_program: Option<&str>) -> bool {
    platform == "win32"
        || platform == "windows"
        || is_apple_terminal_session(platform, term_program)
}

/// Upstream `normalizeNativeShiftEnterInput`: a bare Return becomes the
/// CSI-u Shift+Enter sequence when native Shift detection is enabled and the
/// physical Shift key is down.
pub fn normalize_native_shift_enter_input(
    data: &str,
    should_detect_native_shift_enter: bool,
    is_shift_pressed: bool,
) -> String {
    if should_detect_native_shift_enter && data == "\r" && is_shift_pressed {
        return NATIVE_SHIFT_ENTER_SEQUENCE.to_string();
    }
    data.to_string()
}

/// Upstream `normalizeAppleTerminalInput`.
pub fn normalize_apple_terminal_input(
    data: &str,
    is_apple_terminal: bool,
    is_shift_pressed: bool,
) -> String {
    normalize_native_shift_enter_input(data, is_apple_terminal, is_shift_pressed)
}

/// Whether a `GetAsyncKeyState` result reports the key as down: the high bit
/// of the returned `SHORT` (`KEY_PRESSED_MASK 0x8000`, upstream
/// `native/win32/src/win32-platform.c`).
pub fn key_state_is_down(state: i16) -> bool {
    (state as u16 & 0x8000) != 0
}

/// Whether `kCGEventFlagMaskShift` is set in a `CGEventSourceFlagsState`
/// result (upstream `native/darwin/src/darwin-platform.m`).
pub fn shift_flag_set(flags: u64) -> bool {
    const KCG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    flags & KCG_EVENT_FLAG_MASK_SHIFT != 0
}

/// Upstream `isNativeModifierPressed("shift")`: the physical Shift key state
/// from the platform's native API.
///
/// Windows reads `GetAsyncKeyState` for the generic and both side-specific
/// Shift keys; macOS reads `CGEventSourceFlagsState` with the combined session
/// state. Every other platform — and any call that cannot observe the state —
/// reports `false`, upstream's fallback when its native helper is unavailable.
pub fn native_shift_pressed() -> bool {
    native_shift::shift_pressed()
}

/// The raw platform call behind [`native_shift_pressed`].
///
/// The workspace denies `unsafe_code`; this module is the documented
/// exception for this feature (the same pattern as the `console_peek` module
/// below).
#[cfg(windows)]
mod native_shift {
    #![allow(unsafe_code)]

    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LSHIFT, VK_RSHIFT, VK_SHIFT,
    };

    pub(super) fn shift_pressed() -> bool {
        // SAFETY: `GetAsyncKeyState` reads the process-global asynchronous key
        // state for one virtual-key code; it dereferences no pointer and has
        // no failure mode this feature must observe.
        unsafe {
            [VK_SHIFT, VK_LSHIFT, VK_RSHIFT]
                .into_iter()
                .any(|key| super::key_state_is_down(GetAsyncKeyState(i32::from(key))))
        }
    }
}

/// The macOS half of the `native_shift` exception: `CGEventSourceFlagsState`
/// is the modifier source upstream's native helper reads.
#[cfg(target_os = "macos")]
mod native_shift {
    #![allow(unsafe_code)]

    /// `kCGEventSourceStateCombinedSessionState` (`CGEventSource.h`).
    const COMBINED_SESSION_STATE: i32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        /// `CGEventFlags CGEventSourceFlagsState(CGEventSourceStateID stateID)`.
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }

    pub(super) fn shift_pressed() -> bool {
        // SAFETY: the call takes an enum value and returns the current
        // modifier flags; it dereferences no pointer.
        super::shift_flag_set(unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) })
    }
}

/// No native modifier query outside Windows/macOS (upstream's helper is
/// `undefined` there, and `isNativeModifierPressed` then reports `false`).
#[cfg(not(any(windows, target_os = "macos")))]
mod native_shift {
    pub(super) fn shift_pressed() -> bool {
        false
    }
}

/// Apply the synthesis to a parsed event (the pir shape of upstream's
/// byte-level rewrite: `\x1b[13;2u` is what its key layer reads as
/// Shift+Enter, which pir represents as Return + SHIFT).
///
/// Upstream's rule is byte-exact: only a bare `"\r"` is rewritten. The event
/// must therefore encode to exactly that byte — an LF (`KeyCode::Char('\n')`)
/// or any modified Enter is not a candidate.
pub fn synthesize_shift_enter(
    event: Event,
    should_detect_native_shift_enter: bool,
    is_shift_pressed: bool,
) -> Event {
    if should_detect_native_shift_enter
        && is_shift_pressed
        && event_input_bytes(&event).as_deref() == Some(b"\r".as_slice())
    {
        if let Event::Key(key) = &event {
            return Event::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::SHIFT,
                key.kind,
            ));
        }
    }
    event
}
