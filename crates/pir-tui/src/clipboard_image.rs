//! Clipboard-image attachment helper for the TUI's Ctrl+V path.
//!
//! [`crate::clipboard::read_paste`] is the upstream-shaped paste
//! pipeline (file list → image as a temp-file PATH → text). That shape keeps a
//! pasted image as a plain path in the editor, which the model only sees if it
//! chooses to call `read`; it is not an image *attachment*. This module adds
//! the attachment half without changing the public paste enum:
//!
//! - [`read_image_attachment`] returns the clipboard image already encoded for
//!   an `ImageContent` block (base64 + MIME), so a host can attach it to the
//!   next prompt;
//! - [`image_path_reference`] renders a paste-pipeline temp path as an
//!   `@"…"` prompt reference. The shared prompt expander
//!   (`coding_agent::context::expand_prompt_file_args`) then turns it into an
//!   image attachment on submit — the minimal TUI hunk documented in
//!   `fix/IMGREF.md`.
//!
//! Windows retry route: `arboard::Clipboard::get_image` (CF_DIB / CF_DIBV5)
//! is the fast path. Some Windows clipboard owners only publish the legacy
//! DIB (or a registered `PNG` payload) that arboard rejects; when that fast
//! path returns nothing, [`read_image_attachment`] falls back to PowerShell's
//! `System.Windows.Forms.Clipboard::GetImage()` / `GetData('PNG')`, saving the
//! result as a real PNG temp file. PowerShell is already a dependency-free
//! Windows built-in and the same mechanism the WSL route in `clipboard.rs`
//! uses, so no new crate is added.

use base64::Engine as _;

use crate::clipboard::ClipboardImage;
use pir_core::ai::types::ImageContent;

/// Encode one clipboard image as the inline `ImageContent` attachment shape
/// (base64 payload + MIME type). Pure so tests can pin the wire shape without
/// touching the real clipboard.
pub fn image_content_from_clipboard_image(image: &ClipboardImage) -> ImageContent {
    ImageContent {
        data: base64::engine::general_purpose::STANDARD.encode(&image.bytes),
        mime_type: image.mime_type.clone(),
    }
}

/// Render one file path as a prompt `@"…"` reference understood by
/// `coding_agent::context::expand_prompt_file_args`.
///
/// Backslashes and double quotes are escaped for the prompt scanner's quoted
/// token grammar (inside a quoted token `\\` → `\` and `\"` → `"`); the
/// surrounding quotes keep spaces and Windows separators intact.
pub fn image_path_reference(path: &str) -> String {
    let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
    format!("@\"{escaped}\"")
}

/// Every `@"…"` path a prompt carries, unescaped.
///
/// The inverse of [`image_path_reference`]: it accepts exactly the quoted-token
/// grammar that function writes — `\\` and `\"` are escapes, so a quote inside a
/// path does not end the reference — and it never crosses a line boundary (a `"`
/// in prose is not a reference). Used by the submit path to learn which files
/// became attachments, and by the tests to pin the round trip.
pub fn image_references(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("@\"") {
        let body = &rest[start + 2..];
        let mut raw = String::new();
        let mut chars = body.chars();
        let mut closed = false;
        while let Some(character) = chars.next() {
            match character {
                // A reference is one prompt token: neither a newline nor a CR
                // can appear inside it.
                '\n' | '\r' => break,
                // `\"` / `\\` keep the escaped character in the path.
                '\\' => match chars.next() {
                    Some(escaped @ ('"' | '\\')) => raw.push(escaped),
                    // Any other escape is not this grammar; keep both chars.
                    Some(other) => {
                        raw.push('\\');
                        raw.push(other);
                    }
                    None => break,
                },
                '"' => {
                    closed = true;
                    break;
                }
                other => raw.push(other),
            }
        }
        if !closed {
            break;
        }
        paths.push(raw);
        // Continue after the closing quote.
        rest = &body[body.len() - chars.as_str().len()..];
    }
    paths
}

/// Read the clipboard image as an inline attachment for Ctrl+V.
///
/// Route order: the existing platform reader first (arboard on Windows/macOS,
/// wl-paste/xclip/PowerShell-WSL on Linux), then — on native Windows only —
/// the PowerShell PNG/CF_DIB retry. Unsupported formats were already
/// normalized to PNG by [`crate::clipboard::read_image`]; the Windows
/// retry always produces PNG.
pub fn read_image_attachment() -> Option<ImageContent> {
    let image = crate::clipboard::read_image()?;
    Some(image_content_from_clipboard_image(&image))
}

/// The PowerShell script that saves the Windows clipboard image (CF_DIB,
/// CF_DIBV5 or the registered `PNG` format) to `path`. The path is
/// single-quoted with `''` escaping. Pure so tests can pin the quoting and the
/// two format routes.
pub fn powershell_save_png_script(path: &str) -> String {
    let escaped = path.replace('\'', "''");
    [
        "Add-Type -AssemblyName System.Windows.Forms".to_owned(),
        "Add-Type -AssemblyName System.Drawing".to_owned(),
        format!("$path = '{escaped}'"),
        "$img = [System.Windows.Forms.Clipboard]::GetImage()".to_owned(),
        "if ($img) { $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output 'ok' }".to_owned(),
        "else { $data = [System.Windows.Forms.Clipboard]::GetData('PNG'); if ($data -is [System.IO.MemoryStream]) { [System.IO.File]::WriteAllBytes($path, $data.ToArray()); Write-Output 'ok' } elseif ($data -is [byte[]]) { [System.IO.File]::WriteAllBytes($path, $data); Write-Output 'ok' } else { Write-Output 'empty' } }".to_owned(),
    ]
    .join("; ")
}

/// Windows-only PowerShell fallback (CF_DIB / registered PNG): save the
/// clipboard image to a temp PNG and read it back. Returns `None` when the
/// clipboard holds no image, PowerShell fails, or the saved file is not a
/// non-empty PNG.
#[cfg(windows)]
pub(super) fn read_windows_png_image() -> Option<ClipboardImage> {
    use std::time::{Duration, Instant};

    let temp_path =
        std::env::temp_dir().join(format!("pir-clipboard-{}.png", uuid::Uuid::new_v4()));
    let temp_text = temp_path.to_string_lossy().into_owned();
    let result = (|| {
        let script = powershell_save_png_script(&temp_text);
        let mut command = std::process::Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-STA", "-Command", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // CREATE_NO_WINDOW: no console flash while Ctrl+V runs on the reader
        // thread.
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().ok()?;
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        };
        let reader = match std::thread::Builder::new()
            .name("pir-clipboard-image".to_owned())
            .spawn(move || {
                use std::io::Read as _;
                let mut output = String::new();
                let mut handle = stdout.take(64 * 1024);
                handle.read_to_string(&mut output).ok()?;
                Some(output)
            }) {
            Ok(reader) => reader,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
            }
        };
        let output = reader.join().ok()??;
        if !status.success() || output.trim() != "ok" {
            return None;
        }
        let bytes = std::fs::read(&temp_path).ok()?;
        if bytes.is_empty() {
            return None;
        }
        // The save route always writes PNG; verify the signature so a broken
        // `GetData('PNG')` payload is not attached as an unreadable image.
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return None;
        }
        Some(ClipboardImage {
            bytes,
            mime_type: "image/png".to_owned(),
        })
    })();
    let _ = std::fs::remove_file(&temp_path);
    result
}

#[cfg(not(windows))]
pub(super) fn read_windows_png_image() -> Option<ClipboardImage> {
    None
}

/// Whether the clipboard advertises a format [`read_windows_png_image`] can
/// read: the legacy bitmap formats (`CF_BITMAP`, `CF_DIB`, `CF_DIBV5`) that
/// `System.Windows.Forms.Clipboard::GetImage()` accepts, or the registered
/// `PNG` payload its `GetData('PNG')` branch handles.
///
/// `IsClipboardFormatAvailable` answers from the clipboard's format list
/// without opening it, so this probe is cheap enough to run on every paste.
/// It is the gate for the PowerShell retry: spawning `powershell.exe` with
/// `System.Windows.Forms`/`System.Drawing` costs ~1.7 s on a warm host, and a
/// text-only clipboard made every plain `alt+v` pay that cost before the text
/// was inserted. Formats are queried in the same order the retry reads them.
#[cfg(windows)]
pub(super) fn clipboard_has_image_format() -> bool {
    mod format_probe {
        #![allow(unsafe_code)]

        #[link(name = "user32")]
        extern "system" {
            /// `IsClipboardFormatAvailable(format)` (winuser.h): nonzero when
            /// the clipboard's format list contains `format`. Does NOT open
            /// the clipboard and never blocks on its owner.
            fn IsClipboardFormatAvailable(format: u32) -> i32;
            /// `RegisterClipboardFormatW(name)`: the id of the registered
            /// format `name`, creating it if needed (0 on failure).
            fn RegisterClipboardFormatW(name: *const u16) -> u32;
        }

        /// `CF_BITMAP` — a device-dependent `HBITMAP` handle.
        const CF_BITMAP: u32 = 2;
        /// `CF_DIB` — a device-independent bitmap (the common screen-copy
        /// format).
        const CF_DIB: u32 = 8;
        /// `CF_DIBV5` — DIB with the v5 header (alpha-aware copies).
        const CF_DIBV5: u32 = 17;

        pub(super) fn available() -> bool {
            // The `PNG` registered format is per-session: ask for its id once;
            // a host with no such registration (0) cannot hold one.
            let png = unsafe { RegisterClipboardFormatW(PNG_NAME.as_ptr()) };
            // `IsClipboardFormatAvailable` is safe to call with any format id
            // and does not touch a clipboard the caller does not own.
            let is_available = |format: u32| unsafe { IsClipboardFormatAvailable(format) } != 0;
            is_available(CF_BITMAP)
                || is_available(CF_DIB)
                || is_available(CF_DIBV5)
                || (png != 0 && is_available(png))
        }

        /// `"PNG"` as a NUL-terminated UTF-16 literal.
        const PNG_NAME: [u16; 4] = [
            b'P' as u16,
            b'N' as u16,
            b'G' as u16,
            0,
        ];
    }

    format_probe::available()
}

#[cfg(not(windows))]
pub(super) fn clipboard_has_image_format() -> bool {
    false
}
