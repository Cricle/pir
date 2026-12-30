//! Stdin decoding — the port of upstream `packages/tui/src/stdin-buffer.ts`
//! (`StdinBuffer`) together with the input half of
//! `packages/tui/src/terminal.ts`.
//!
//! # Upstream anchors
//!
//! * `stdin-buffer.ts:22-29` — `ESC`, the 50 ms sequence / 10 ms escape
//!   timeouts, bracketed-paste markers and the terminal-reply header pattern.
//! * `stdin-buffer.ts:38-188` — `isCompleteSequence` (CSI / OSC / DCS / APC /
//!   SS3 / meta-key completeness, including the SGR-mouse shape check).
//! * `stdin-buffer.ts:201-279` — `extractCompleteSequences` (reply-string
//!   scan, ESC+ESC+CSI split, per-character fallback).
//! * `stdin-buffer.ts:320-471` — `process` / `flush` / paste handling, the
//!   "lone ESC uses `escapeTimeout`, everything else the sequence timeout"
//!   rule, and the expiry flush split for control-string prefixes.
//! * `terminal.ts:128-145` — `resolveEscapeTimeoutMs` (`PI_TUI_ESC_TIMEOUT`,
//!   100 ms over SSH, 10 ms otherwise).
//! * `terminal.ts:62-73`, `:390-400` — `normalizeNativeShiftEnterInput` /
//!   `normalizeAppleTerminalInput` / `isAppleTerminalSession` and the
//!   `shouldDetectNativeShiftEnter` gate.
//! * `terminal.ts:170-183`, `:521-530` — `PI_TUI_WRITE_LOG` resolution and
//!   the `appendFileSync` on every `terminal.write()`.
//! * `terminal.ts:414-427` — `enableWindowsVTInput`
//!   (`native/win32/src/win32-platform.c:33-48`).
//! * `crossterm-0.29.0/src/event/sys/unix/parse.rs:690-716` —
//!   `parse_csi_normal_mouse`, the legacy X10 report (`ESC [ M` + 3 bytes)
//!   the Unix byte parser decodes; [`decode_x10_mouse`] is its port, sharing
//!   that file's `parse_cb` port ([`decode_mouse_cb`]) with the SGR decoder
//!   (`:718-761` `parse_csi_sgr_mouse`, `:776-810` `parse_cb`). pir keeps
//!   crossterm as the byte parser, so the X10 shape is decoded in the same
//!   reassembly seam that reproduces crossterm's other parses.
//!
//! # pir wiring and deliberate deviations
//!
//! pir keeps crossterm as the byte parser (replacing it with a hand-written
//! escape parser would put every existing terminal behavior at risk), so the
//! live input loop cannot feed raw bytes into [`StdinBuffer`]. Instead:
//!
//! * [`StdinGate`] applies the same decision table to crossterm's *parsed*
//!   events: a bare Escape is held for the escape window, a following
//!   introducer byte keeps the sequence open for the sequence window, and the
//!   held bytes are reassembled with [`decode_input_sequence`] — the subset of
//!   sequences crossterm would have produced had the bytes arrived in one
//!   read. This is wired into `tui::terminal::run`'s input loop.
//! * A recognized *terminal reply* is consumed at the same gate, whenever it
//!   arrives: the reply grammar of [`super::terminal_reply`] is applied to the
//!   held run ([`StdinGate::settle_reply_run`]), so a color/DA1/XTVersion/Kitty
//!   answer that arrives outside the startup query's window is consumed through
//!   its terminator — the late DA1 the boot query no longer waits for included
//!   — instead of reaching the editor, fragmented replies included. Only a run
//!   that still carries its own `ESC` can be claimed, and only when the walker
//!   recognizes its header (a complete device-attributes answer, or a control
//!   string whose header is one of the reply headers); everything the grammar
//!   does not claim — arrows, Alt chords, paste markers, fragments that are not
//!   yet a full header — passes through the sequence machinery unchanged. The
//!   boundary is the *ESC-stripped* tail: the Windows console queues a reply as
//!   one record per byte and crossterm drops the record that carries the ESC
//!   (`VK 0`, no character), so the tail (`[?61;…c`) arrives as plain `Char`
//!   keys — bytes indistinguishable from a user typing them, which this gate
//!   therefore does **not** eat (upstream has no such rule either: it owns the
//!   byte stream, so it never sees the shape). Claiming that tail needs the
//!   console input to be owned at the *record* level (the `PeekConsoleInputW`
//!   machinery [`peek_pending_console_input`] already provides for the boot
//!   query, driven from `tui::terminal::run`'s loop before crossterm's reader),
//!   where the dropped ESC record is still visible; until then the tail reaches
//!   the editor, as pinned by
//!   `tests/suites/tui_stdin_decoding.rs::stdin_gate_leaves_an_esc_stripped_reply_tail_alone`.
//!   A claimed reply whose terminator never arrives is held for the sequence
//!   window and then released by the sequence machinery's own rule (for a
//!   control string that is upstream's Alt-prefix split, so `Alt+]` typing is
//!   not eaten). A run that outgrows [`MAX_HELD_BYTES`]/[`MAX_HELD_EVENTS`]
//!   is released as ordinary input instead of waiting for a terminator that
//!   never comes.
//! * *Console mouse reports* are claimed at the same gate ([`StdinGate`]'s
//!   `claim_console_mouse`, on by default on Windows). The same dropped-ESC
//!   record that leaves the DA1 tail as `Char` keys leaves an SGR mouse report
//!   (`ESC [ < Cb ; Cx ; Cy M|m`, the shape `EnableMouseCapture` asks the
//!   terminal for) as the ESC-less tail `[<Cb;Cx;CyM|m` — one key press record
//!   per byte, each followed by its key-up record. The gate holds a run that
//!   starts with `[` (the sequence window — see [`StdinGate::settle_mouse_run`])
//!   while
//!   [`classify_sgr_mouse_tail`] reports [`SgrMouseTail::Open`], ignores the
//!   key-up records that belong to the same burst (they carry no bytes), and
//!   on [`SgrMouseTail::Complete`] emits the `Event::Mouse` the ESC-prefixed
//!   decoder would have produced ([`decode_sgr_mouse_tail`], sharing
//!   `decode_sgr_mouse`/`decode_mouse_cb` with the byte path). The claimed
//!   shapes are exactly crossterm's SGR grammar: wheel up/down/left/right,
//!   left/middle/right press and release, drags and motion, with the
//!   shift/alt/control bits. A run that turns out not to be a report
//!   ([`SgrMouseTail::Invalid`], a complete shape whose button code the grammar
//!   does not model, a run that times out) is released as its staged key
//!   events unchanged — the claim never swallows, and never types, a byte of
//!   it. Only the *ESC-less* tail is claimed here; a run that still carries its
//!   own `ESC` stays with the sequence machinery (`ESC [ < … M|m` is held by
//!   `is_complete_sgr_mouse_payload` and decoded by `decode_input_sequence`,
//!   upstream's rule for that spelling). The cost of claiming without the ESC
//!   is a typed `[` waiting out the sequence window before it is dispatched
//!   (it is released immediately when the next event cannot continue a
//!   report); the gain is that the whole interaction family (wheel scroll,
//!   drag selection, scrollbar) works on the default Windows input path.
//! * *Legacy X10 mouse reports* (`ESC [ M` + 3 bytes) are decoded on the
//!   ESC-prefixed byte path only ([`decode_x10_mouse`], the port of
//!   crossterm's `parse_csi_normal_mouse`): upstream's parser decodes them on
//!   Unix, and the completeness rule already holds the 6-byte shape
//!   ([`is_complete_sequence`], upstream `stdin-buffer.ts:51-55`), so a
//!   fragmented report that reaches the gate as `ESC` + characters used to be
//!   *dropped* by `complete_held` (no decoder modeled the shape) and now
//!   becomes the same [`Event::Mouse`] crossterm would have produced. The
//!   ESC-less X10 tail (`[M` + 3 bytes) is deliberately **not** claimed by
//!   [`SgrMouseTail`]: unlike `[<Cb;Cx;CyM|m` it is not self-identifying —
//!   `[M` followed by three typed characters is byte-for-byte the same input
//!   — and the SGR claim exists only because the Windows console drops the
//!   record that carries the report's `ESC` while the terminal is in the SGR
//!   mouse mode `EnableMouseCapture` asks for, so no X10 report arrives that
//!   way. An out-of-range coordinate byte (below 33) is rejected — `None`
//!   rather than crossterm's debug panic / release wrap to 65535 — a
//!   deliberate deviation recorded in [`decode_x10_mouse`]'s docs.
//! * Bracketed paste behind the same seam. On Unix crossterm parses
//!   `ESC [ 2 0 0 ~ … ESC [ 2 0 1 ~` into one `Event::Paste`, which the gate
//!   forwards untouched. Its Windows `INPUT_RECORD` parser has no paste
//!   handling at all (`event/sys/windows/parse.rs` translates one console
//!   record per char), so whenever the console forwards the markers they
//!   arrive as separate key events; the gate reassembles the start marker
//!   through the same byte walk as every escape sequence, collects the payload
//!   as raw bytes until the end marker, and emits the Unix path's
//!   `Event::Paste(String)` — the markers are never decoded (they are not key
//!   sequences) and the payload is never typed as keystrokes. Upstream's
//!   byte-level `pasteMode` (`stdin-buffer.ts:346-410`) is the model: a paste
//!   has no timer while it is open, so its payload may take arbitrarily long;
//!   an unterminated paste is never flushed (upstream `flush()` leaves
//!   `pasteBuffer` alone), so its content is dropped at teardown rather than
//!   typed — and its payload is capped at [`MAX_PASTE_BYTES`] (pir's
//!   deviation, upstream grows it unbounded), at which point it is delivered
//!   as one paste and the gate returns to normal mode.
//!   ConPTY itself, though, does not forward them: in the console mode pir
//!   runs in (`PIR_TUI_VT_INPUT` off) a bracketed paste written into the
//!   pseudoconsole arrives as synthesized key records with the markers
//!   swallowed — `scripts/tui_conpty/probe_paste_records.py` records nothing
//!   at all for `ESC [ 2 0 0 ~` alone, and an `ESC [ A` between the markers
//!   comes back as a real Up arrow. Pasted text is therefore no different from
//!   typed text on this path and the collector stays dormant there; what such
//!   a payload leaves behind is the line feed shape below.
//! * Line feed from the console: ConPTY synthesizes a Ctrl+Enter chord for a
//!   raw `\n`, which [`StdinGate::push`] resolves to the LF key shape
//!   (`ctrl+j`) so a pasted or typed line feed inserts a line break instead of
//!   vanishing — see [`resolve_console_line_feed`].
//! * [`StdinBuffer`] itself stays the byte-level model of the same rules (the
//!   `PI_TUI_WRITE_LOG`-era upstream code path) and is the seam the tests
//!   drive; the reply-string rules are shared with
//!   [`super::terminal_reply`], the port of the same upstream functions.
//! * Expiry flush: upstream emits the whole held buffer as one sequence, which
//!   the key layer then resolves (`\x1b]` → `alt+]`, `\x1b[<35` → nothing).
//!   pir reproduces those resolutions instead of re-entering crossterm's
//!   parser: a two-byte control-string prefix becomes an Alt chord, a
//!   control-string prefix plus tail replays the tail as its own keys, and an
//!   unparseable multi-byte partial is dropped (never typed as text). Anything
//!   pir cannot model is flushed *unsplit* rather than swallowed, so no key is
//!   lost relative to the pre-port eager parse.
//! * The Shift+Enter synthesis reads the physical Shift state like upstream's
//!   native helper (`isNativeModifierPressed`): `GetAsyncKeyState` on Windows
//!   (any of `VK_SHIFT`/`VK_LSHIFT`/`VK_RSHIFT`) and `CGEventSourceFlagsState`
//!   with the combined session state on macOS (`kCGEventFlagMaskShift`), both
//!   behind the documented `native_shift` `unsafe_code` exception; every other
//!   platform reports `false`. The gate takes the provider as a parameter too,
//!   so the port stays testable. On Windows crossterm additionally reports
//!   `VK_RETURN` + `SHIFT_PRESSED` records as Shift+Enter already
//!   (`event/sys/windows/parse.rs:258`).
//! * Upstream's `enableModifyOtherKeys` (`ESC [ > 4 ; 2 m`) is a deliberate
//!   deviation: crossterm's parser has no modifyOtherKeys support, so enabling
//!   it would turn Shift+Enter into a `CSI 27 ; 2 ; 13 ~` sequence the parser
//!   drops. The gate accepts the spellings crossterm can parse instead — CSI-u
//!   `ESC [ 13 ; 2 u` (also keypad `57414;2u`) and `ESC [ 13 ; 2 ~`.
//! * `PI_TUI_WRITE_LOG` is resolved like upstream and appended on every
//!   [`super::core::Terminal::write`] chunk (the single output choke point);
//!   upstream's direct `process.stdout.write` calls (progress, cleanup dump)
//!   are not logged there either. The generated file name uses UTC instead of
//!   JS local time.
//! * [`enable_windows_vt_input`] performs upstream's console-mode change
//!   (`GetStdHandle` / `GetConsoleMode` / `SetConsoleMode |
//!   ENABLE_VIRTUAL_TERMINAL_INPUT`) and the TUI restores only that flag on
//!   cleanup (a read-modify-write of the current mode, so the line/echo/
//!   processed bits `disable_raw_mode` just restored are kept), which upstream
//!   does not do; a console that refuses the call
//!   reports [`VtInputOutcome::Unavailable`] — the degradation upstream
//!   swallows (Shift+Tab would then arrive as plain Tab). The TUI installs the
//!   flag only behind the `PIR_TUI_VT_INPUT=1` opt-in: upstream parses the
//!   console's own VT translation, while crossterm's Windows `INPUT_RECORD`
//!   parser cannot round-trip it, so the default startup path leaves the
//!   console mode untouched (see the call site in [`super::terminal`]).
//! * [`peek_pending_console_input`] adds the one raw Win32 call the TUI makes
//!   (`PeekConsoleInputW`, via the `console_peek` module): the startup color
//!   query must judge the console's pending input *before* taking anything out
//!   of the queue, and `crossterm_winapi` wraps no peek. It is the documented
//!   `unsafe_code` exception of this module.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use super::terminal_reply::{has_terminal_reply_header, is_control_string, scan_reply, ReplyScan};

/// `ESC`.
pub const ESC: u8 = 0x1b;
/// `BEL`, the OSC terminator.
pub const BEL: u8 = 0x07;
/// Upstream `stdin-buffer.ts:23` `DEFAULT_SEQUENCE_TIMEOUT_MS`.
pub const DEFAULT_SEQUENCE_TIMEOUT_MS: u64 = 50;
/// Upstream `stdin-buffer.ts:24` `DEFAULT_ESCAPE_TIMEOUT_MS`.
pub const DEFAULT_ESCAPE_TIMEOUT_MS: u64 = 10;
/// Upstream `terminal.ts:129` `DEFAULT_SSH_ESCAPE_TIMEOUT_MS`.
pub const DEFAULT_SSH_ESCAPE_TIMEOUT_MS: u64 = 100;
/// `ESC [ 2 0 0 ~` — bracketed-paste start (`stdin-buffer.ts:25`).
pub const BRACKETED_PASTE_START: &[u8] = b"\x1b[200~";
/// `ESC [ 2 0 1 ~` — bracketed-paste end (`stdin-buffer.ts:26`).
pub const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";
/// Byte cap for an open bracketed paste on the event gate (pir's deviation;
/// upstream `stdin-buffer.ts:346-410` has no bound). A payload is collected
/// until this many bytes have arrived; the paste is then treated as ended —
/// what was collected is delivered as one [`Event::Paste`] and the gate
/// returns to normal mode, so the bytes still reach the editor while the
/// buffer stays bounded.
///
/// 64 MiB is the memory upper bound for a *real* 10 MB-class paste: the cap
/// exists to bound an unterminated paste, not to guess a plausible paste
/// size. At the old 8 MiB the payload of a 10 MB paste was delivered early
/// and the remainder fell back to the per-key path; 64 MiB leaves room for
/// the whole paste with a wide margin. An unterminated paste still costs at
/// most this much.
pub const MAX_PASTE_BYTES: usize = 64 * 1024 * 1024;

/// Accumulation capacity kept by the input buffers after a paste closes.
/// Anything larger is released: a completed 10–50 MB paste must not pin its
/// scratch buffer for the whole session (A28-F02).
const PASTE_BUFFER_RETAIN_BYTES: usize = 64 * 1024;

/// The event-loop coalescer's threshold: a run of at least this many rapid
/// text key events in one drained input batch becomes one `Event::Paste`.
/// Kept in the event loop (not the per-key gate) so key-sequence parsing and
/// its tests keep their one-event-per-key contract.
pub const PASTE_COALESCE_RUN: usize = 8;
/// Byte cap for the gate's held escape/reply run (pir's deviation: upstream
/// reassembles its sequence buffer without a bound). A legitimate reply, mouse
/// report or escape sequence is at most a few dozen bytes; a continuous
/// unterminated run (an OSC/CSI that never terminates, a console mouse tail
/// that never completes) would otherwise grow `held`/`held_events` for as long
/// as the input keeps arriving, because every byte refreshes its deadline. On
/// reaching the cap the run is released as ordinary input — the same path a
/// run that cannot begin a recognized reply takes — so nothing is dropped and
/// the buffer stays bounded. 64 KiB is orders of magnitude above any real held
/// run and far below a size that would threaten the process.
pub const MAX_HELD_BYTES: usize = 64 * 1024;
/// Event-count cap for the gate's held run: the byte cap alone still allows
/// 65K one-byte key events, and every staged event also costs a `held_ends`
/// entry. 4096 events is far above any real held run and bounds that
/// per-event bookkeeping.
pub const MAX_HELD_EVENTS: usize = 4 * 1024;
/// Upstream `terminal.ts:17` `NATIVE_SHIFT_ENTER_SEQUENCE`.
pub const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";
/// The legacy `Shift`+`F3`-shaped spelling upstream's editor also accepts as
/// Shift+Enter (`components/editor.ts:895`); the gate shadows Shift+F3 with it.
const NATIVE_SHIFT_ENTER_LEGACY: &[u8] = b"\x1b[13;2~";
/// The Shift+Tab byte a console in VT-input mode delivers
/// (`terminal.ts:414-419`; plain Tab arrives as `\t` when the mode cannot be
/// enabled).
pub const SHIFT_TAB_VT_SEQUENCE: &[u8] = b"\x1b[Z";
/// `ENABLE_VIRTUAL_TERMINAL_INPUT` (`native/win32/src/win32-platform.c:40`).
pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
/// `ENABLE_QUICK_EDIT_MODE` (`wincon.h`): with it set, a mouse selection
/// suspends console output until Esc, which freezes the TUI.
pub const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
/// `ENABLE_EXTENDED_FLAGS` (`wincon.h`): required for the QuickEdit bit to
/// take effect.
pub const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
/// `ENABLE_MOUSE_INPUT` (`wincon.h`). ConPTY's default input mode has this bit
/// set (measured 0x01f7 in a bare child), so crossterm's `DisableMouseCapture`
/// — which restores the console mode it saved at enable time — leaves the
/// console reporting mouse events and conhost keeps SGR mouse tracking on in
/// the host terminal after pir exits. The TUI clears the bit on teardown.
pub const ENABLE_MOUSE_INPUT: u32 = 0x0010;

// ---------------------------------------------------------------------------
// Timeouts (upstream terminal.ts:128-145)
// ---------------------------------------------------------------------------

/// Resolve the escape-reassembly window (upstream `resolveEscapeTimeoutMs`):
/// `PI_TUI_ESC_TIMEOUT` when it parses to a positive number, else 100 ms when
/// the session is remote (`SSH_CONNECTION` / `SSH_TTY`), else 10 ms.
/// Fractional values truncate to whole milliseconds.
pub fn resolve_escape_timeout_ms(get: impl FnMut(&str) -> Option<String>) -> u64 {
    let mut get = get;
    if let Some(raw) = get("PI_TUI_ESC_TIMEOUT") {
        if let Ok(configured) = raw.trim().parse::<f64>() {
            if configured.is_finite() && configured > 0.0 {
                return configured as u64;
            }
        }
    }
    if get("SSH_CONNECTION").is_some() || get("SSH_TTY").is_some() {
        return DEFAULT_SSH_ESCAPE_TIMEOUT_MS;
    }
    DEFAULT_ESCAPE_TIMEOUT_MS
}

/// [`resolve_escape_timeout_ms`] over the process environment.
pub fn escape_timeout_ms_from_env() -> u64 {
    resolve_escape_timeout_ms(|key| std::env::var(key).ok())
}

mod buffer;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use buffer::*;
mod shift_enter;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use shift_enter::*;
mod write_log;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use write_log::*;
mod windows;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use windows::*;
mod decode;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use decode::*;
mod gate;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use gate::*;
