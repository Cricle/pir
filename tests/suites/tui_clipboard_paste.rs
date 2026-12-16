//! Clipboard paste parity (upstream `handleClipboardPaste`,
//! interactive-mode.ts:3154): file paths first, then images as temp-file
//! paths, then text.
//!
//! The platform readers are injected so every precedence rule and the
//! tri-state image backend fallback are pinned without touching the real
//! clipboard.

use std::sync::atomic::{AtomicBool, Ordering};

use pir::tui::clipboard::{
    contains_control_characters, extension_for_image_mime_type, format_paths_for_insert,
    insert_with_cursor_spacing, quote_if_needed, read_image_with, read_paste_with,
    select_preferred_image_mime_type, validate_clipboard_file_paths, write_clipboard_temp_file,
    ClipboardImage, ClipboardPaste, ImageAttempt, ImageRouteEnv, CLIPBOARD_PATH_CONTROL_ERROR,
};

fn route_env(linux: bool, wayland: bool, wsl: bool, termux: bool, display: bool) -> ImageRouteEnv {
    ImageRouteEnv {
        linux,
        wayland,
        wsl,
        termux,
        display,
    }
}

fn image(label: &str) -> ClipboardImage {
    ClipboardImage {
        bytes: label.as_bytes().to_vec(),
        mime_type: "image/png".to_owned(),
    }
}

#[test]
fn extension_follows_the_supported_mime_table() {
    assert_eq!(extension_for_image_mime_type("image/png"), Some("png"));
    assert_eq!(
        extension_for_image_mime_type("image/jpeg; charset=binary"),
        Some("jpg")
    );
    assert_eq!(extension_for_image_mime_type("IMAGE/WEBP"), Some("webp"));
    assert_eq!(extension_for_image_mime_type("image/gif"), Some("gif"));
    assert_eq!(extension_for_image_mime_type("image/bmp"), None);
    assert_eq!(extension_for_image_mime_type("text/plain"), None);
}

#[test]
fn preferred_mime_selection_matches_upstream_order() {
    let offered = vec![
        "text/html".to_owned(),
        "image/gif".to_owned(),
        "image/jpeg".to_owned(),
        "image/png".to_owned(),
    ];
    assert_eq!(
        select_preferred_image_mime_type(&offered).as_deref(),
        Some("image/png")
    );

    // Parameters are preserved in the requested type (upstream returns the
    // raw trimmed entry), while matching is done on the base type.
    let offered = vec![
        "  image/webp; charset=binary  ".to_owned(),
        "image/gif".to_owned(),
    ];
    assert_eq!(
        select_preferred_image_mime_type(&offered).as_deref(),
        Some("image/webp; charset=binary")
    );

    // No preferred type: the first image/* candidate wins, even unsupported.
    let offered = vec!["text/plain".to_owned(), "image/bmp".to_owned()];
    assert_eq!(
        select_preferred_image_mime_type(&offered).as_deref(),
        Some("image/bmp")
    );

    assert_eq!(select_preferred_image_mime_type(&[]), None);
    assert_eq!(
        select_preferred_image_mime_type(&["text/plain".to_owned()]),
        None
    );
}

#[test]
fn quote_if_needed_uses_posix_single_quotes() {
    // Safe characters pass through untouched.
    assert_eq!(quote_if_needed("AZaz09_-./~:@"), "AZaz09_-./~:@");
    assert_eq!(quote_if_needed("/tmp/a_b-c.rs"), "/tmp/a_b-c.rs");

    // Anything else is single-quoted; embedded quotes use '\''.
    assert_eq!(quote_if_needed("with space"), "'with space'");
    assert_eq!(quote_if_needed("it's"), "'it'\\''s'");
    assert_eq!(quote_if_needed("报告.md"), "'报告.md'");

    // The empty string becomes an explicit empty pair, not nothing.
    assert_eq!(quote_if_needed(""), "''");
}

#[test]
fn format_paths_joins_by_mode() {
    let paths = vec!["/tmp/a b".to_owned(), "/tmp/c'd".to_owned()];

    assert_eq!(format_paths_for_insert(&paths, false), "/tmp/a b\n/tmp/c'd");
    assert_eq!(
        format_paths_for_insert(&paths, true),
        "'/tmp/a b' '/tmp/c'\\''d'"
    );

    let safe = vec!["/tmp/a".to_owned(), "/tmp/b".to_owned()];
    assert_eq!(format_paths_for_insert(&safe, true), "/tmp/a /tmp/b");
}

#[test]
fn control_characters_are_detected_and_rejected() {
    assert!(contains_control_characters("bad\u{7}path"));
    // Newline is Unicode category Cc too (upstream /\p{Cc}/u).
    assert!(contains_control_characters("bad\npath"));
    assert!(!contains_control_characters("/tmp/报告.md"));
    assert!(!contains_control_characters(""));

    assert_eq!(
        validate_clipboard_file_paths(&["/tmp/ok".to_owned()]),
        Ok(())
    );
    assert_eq!(
        validate_clipboard_file_paths(&["/tmp/ok".to_owned(), "/tmp/bad\u{1b}".to_owned()]),
        Err(CLIPBOARD_PATH_CONTROL_ERROR.to_owned())
    );
    assert_eq!(
        CLIPBOARD_PATH_CONTROL_ERROR,
        "Clipboard file path contains control characters"
    );
}

#[test]
fn cursor_spacing_only_at_non_whitespace_neighbours() {
    assert_eq!(insert_with_cursor_spacing("x", Some('a'), Some('b')), " x ");
    assert_eq!(insert_with_cursor_spacing("x", Some('a'), None), " x");
    assert_eq!(insert_with_cursor_spacing("x", None, Some('b')), "x ");
    assert_eq!(insert_with_cursor_spacing("x", Some(' '), Some('\t')), "x");
    assert_eq!(insert_with_cursor_spacing("x", None, None), "x");
}

#[test]
fn temp_file_writes_unique_exact_bytes_and_survives() {
    let payload = b"\x89PNG\r\n\x1a\nclipboard-bytes";
    let first = write_clipboard_temp_file(payload, "png").expect("first temp file");
    let second = write_clipboard_temp_file(b"second", "jpg").expect("second temp file");

    assert_ne!(first, second, "every paste gets a unique file");
    assert_eq!(first.parent(), Some(std::env::temp_dir().as_path()));
    assert_eq!(std::fs::read(&first).expect("first file readable"), payload);
    assert!(
        first.exists(),
        "the temp file is never deleted by the writer"
    );

    let name = first.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("pi-clipboard-"), "name was {name}");
    assert!(name.ends_with(".png"), "name was {name}");
    assert!(second
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with(".jpg"));

    // Test hygiene only: production intentionally keeps these files.
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&second);
}

#[test]
fn paste_precedence_is_files_then_image_then_text() {
    let image_called = AtomicBool::new(false);
    let text_called = AtomicBool::new(false);
    let result = read_paste_with(
        || Some(vec!["/tmp/one".to_owned(), "/tmp/two".to_owned()]),
        || {
            image_called.store(true, Ordering::SeqCst);
            None
        },
        || {
            text_called.store(true, Ordering::SeqCst);
            None
        },
    )
    .expect("file paste succeeds");
    assert_eq!(
        result,
        Some(ClipboardPaste::FilePaths(vec![
            "/tmp/one".to_owned(),
            "/tmp/two".to_owned()
        ]))
    );
    assert!(!image_called.load(Ordering::SeqCst));
    assert!(!text_called.load(Ordering::SeqCst));

    // No files: the image wins over text.
    let text_called = AtomicBool::new(false);
    let result = read_paste_with(
        || None,
        || Some(image("from-image")),
        || {
            text_called.store(true, Ordering::SeqCst);
            None
        },
    )
    .expect("image paste succeeds")
    .expect("image present");
    match result {
        ClipboardPaste::ImagePath(path) => {
            assert!(path.ends_with(".png"), "path was {path}");
            assert_eq!(std::fs::read(&path).expect("image readable"), b"from-image");
            let _ = std::fs::remove_file(path);
        }
        other => panic!("expected image path, got {other:?}"),
    }
    assert!(!text_called.load(Ordering::SeqCst));

    // No files, no image: text fallback.
    let result =
        read_paste_with(|| None, || None, || Some("plain".to_owned())).expect("text paste");
    assert_eq!(result, Some(ClipboardPaste::Text("plain".to_owned())));

    // Nothing at all is silent.
    assert_eq!(
        read_paste_with(|| None, || None, || None).expect("empty paste"),
        None
    );
}

#[test]
fn control_character_error_stops_the_paste_chain() {
    // Neither the image nor the text reader may run after the path error.
    let result = read_paste_with(
        || Some(vec!["/tmp/bad\u{7}".to_owned()]),
        || panic!("image reader must not run"),
        || panic!("text reader must not run"),
    );
    assert_eq!(
        result,
        Err("Clipboard file path contains control characters".to_owned())
    );
}

#[test]
fn non_linux_uses_native_only() {
    let result = read_image_with(
        &route_env(false, false, true, false, true),
        || panic!("wl-paste must not run outside Linux"),
        || panic!("xclip must not run outside Linux"),
        || panic!("PowerShell must not run outside Linux"),
        || ImageAttempt::Data(image("native")),
    );
    assert_eq!(result, Some(image("native")));
}

#[test]
fn linux_x11_tries_xclip_then_native() {
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, false, false, false, true),
        || panic!("wl-paste requires Wayland/WSL"),
        || ImageAttempt::Unavailable,
        || panic!("PowerShell requires WSL"),
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, Some(image("native")));
    assert!(native_called.load(Ordering::SeqCst));

    // An xclip answer with image data ends the chain.
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, false, false, false, true),
        || panic!("wl-paste requires Wayland/WSL"),
        || ImageAttempt::Data(image("xclip")),
        || panic!("PowerShell requires WSL"),
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, Some(image("xclip")));
    assert!(!native_called.load(Ordering::SeqCst));
}

#[test]
fn linux_without_display_does_not_try_native_x11() {
    let result = read_image_with(
        &route_env(true, false, false, false, false),
        || panic!("wl-paste requires Wayland/WSL"),
        || ImageAttempt::Unavailable,
        || panic!("PowerShell requires WSL"),
        || panic!("native X11 requires DISPLAY"),
    );
    assert_eq!(result, None);
}

#[test]
fn wayland_empty_stops_x11_fallthrough() {
    let xclip_called = AtomicBool::new(false);
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, true, false, false, true),
        || ImageAttempt::Empty,
        || {
            xclip_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("stale-x11"))
        },
        || panic!("PowerShell requires WSL"),
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, None, "an empty Wayland clipboard is authoritative");
    assert!(!xclip_called.load(Ordering::SeqCst));
    assert!(!native_called.load(Ordering::SeqCst));
}

#[test]
fn wayland_unavailable_falls_through_to_xclip() {
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, true, false, false, true),
        || ImageAttempt::Unavailable,
        || ImageAttempt::Data(image("xclip")),
        || panic!("PowerShell requires WSL"),
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, Some(image("xclip")));
    assert!(!native_called.load(Ordering::SeqCst));
}

#[test]
fn wsl_uses_powershell_after_the_linux_backends() {
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, false, true, false, true),
        || ImageAttempt::Unavailable,
        || ImageAttempt::Unavailable,
        || Some(image("powershell")),
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, Some(image("powershell")));
    assert!(!native_called.load(Ordering::SeqCst));
}

#[test]
fn wsl_powershell_empty_does_not_fall_through_to_native() {
    let native_called = AtomicBool::new(false);
    let result = read_image_with(
        &route_env(true, false, true, false, true),
        || ImageAttempt::Unavailable,
        || ImageAttempt::Empty,
        || None,
        || {
            native_called.store(true, Ordering::SeqCst);
            ImageAttempt::Data(image("native"))
        },
    );
    assert_eq!(result, None);
    assert!(!native_called.load(Ordering::SeqCst));
}

#[test]
fn termux_never_reads_an_image() {
    let result = read_image_with(
        &route_env(true, true, false, true, true),
        || panic!("Termux has no image clipboard"),
        || panic!("Termux has no image clipboard"),
        || panic!("Termux has no image clipboard"),
        || panic!("Termux has no image clipboard"),
    );
    assert_eq!(result, None);
}

// ---------------------------------------------------------------------------
// Clipboard image attachment helper (Ctrl+V image path)
// ---------------------------------------------------------------------------

use pir::tui::clipboard_image::{
    image_content_from_clipboard_image, image_path_reference, image_references,
    powershell_save_png_script,
};

#[test]
fn clipboard_image_content_is_base64_with_its_mime() {
    use base64::Engine as _;
    let image = ClipboardImage {
        bytes: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        mime_type: "image/png".to_owned(),
    };
    let content = image_content_from_clipboard_image(&image);
    assert_eq!(content.mime_type, "image/png");
    assert_eq!(
        content.data,
        base64::engine::general_purpose::STANDARD.encode(&image.bytes)
    );
}

#[test]
fn image_path_reference_quotes_spaces_and_escapes_backslashes() {
    // CLI paths are already absolute; the reference must survive the shared
    // prompt scanner's quoted-token grammar.
    assert_eq!(
        image_path_reference("C:\\tmp\\a b.png"),
        "@\"C:\\\\tmp\\\\a b.png\""
    );
    assert_eq!(image_path_reference("/tmp/a b.png"), "@\"/tmp/a b.png\"");
    assert_eq!(image_path_reference("a\"b.png"), "@\"a\\\"b.png\"");
}

#[test]
fn image_path_reference_expands_back_to_the_original_path() {
    let dir = std::env::temp_dir().join(format!(
        "pir-clipboard-ref-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("shot one.png");
    let bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-body".to_vec();
    std::fs::write(&path, &bytes).expect("write png");

    let reference = image_path_reference(&path.to_string_lossy());
    let (text, images) =
        pir::coding_agent::context::expand_prompt_file_args(&reference, &dir).expect("expand");
    assert!(text.contains(&format!("<file name=\"{}\"></file>", path.display())));
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].mime_type, "image/png");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn windows_powershell_image_script_covers_dib_and_png_payloads() {
    let script = powershell_save_png_script("C:\\O'Brien\\clip.png");
    assert!(
        script.contains("$path = 'C:\\O''Brien\\clip.png'"),
        "single quotes must be doubled: {script}"
    );
    assert!(script.contains("Clipboard]::GetImage()"), "{script}");
    assert!(script.contains("GetData('PNG')"), "{script}");
    assert!(script.contains("MemoryStream"), "{script}");
}

// ---------------------------------------------------------------------------
// Image chips + display folding (the pasted image is shown as a chip, and an
// attachment path never appears in the transcript)
// ---------------------------------------------------------------------------

use pir::tui::attachment_display::fold_attachment_paths_for_display;

#[test]
fn display_folds_a_clipboard_reference_into_a_label() {
    // The composer reference is what an image paste used to insert verbatim,
    // double backslashes and all.
    assert_eq!(
        fold_attachment_paths_for_display(
            r#"describe @"C:\Users\me\AppData\Local\Temp\pi-clipboard-1a2b.png""#
        ),
        "describe [image pi-clipboard-1a2b]"
    );
}

#[test]
fn display_folds_a_resumed_attachment_block() {
    // What `expand_prompt_file_args` writes, and what a `/resume` replay reads.
    assert_eq!(
        fold_attachment_paths_for_display(
            &(r#"<file name="C:\Temp\shot.png"></file>"#.to_owned() + "\nwhat is this?")
        ),
        "[image shot]\nwhat is this?"
    );
}

#[test]
fn display_leaves_a_text_file_block_alone() {
    // The body is the file's CONTENT: folding it would delete what the user
    // sent.
    let text = "<file name=\"notes.txt\">hello</file>";
    assert_eq!(fold_attachment_paths_for_display(text), text);
}

#[test]
fn display_folds_a_resize_hint_body() {
    // An image that was resized carries bracketed notes between the tags.
    assert_eq!(
        fold_attachment_paths_for_display(
            "<file name=\"/tmp/a.png\">\
             [Image converted from image/png to image/jpeg.]\n\
             [Image: original 4000x3000, displayed at 2000x1500.]\
             </file>"
        ),
        "[image a]"
    );
}

#[test]
fn display_leaves_prose_and_non_image_paths_alone() {
    assert_eq!(
        fold_attachment_paths_for_display(r#"@"C:\tmp\notes.txt""#),
        r#"@"C:\tmp\notes.txt""#
    );
    assert_eq!(
        fold_attachment_paths_for_display("use @ here, mail a@b.com"),
        "use @ here, mail a@b.com"
    );
}

#[test]
fn display_folds_several_and_keeps_the_rest() {
    assert_eq!(
        fold_attachment_paths_for_display("@\"/t/a.png\" and @\"/t/b.jpg\" with words"),
        "[image a] and [image b] with words"
    );
}

#[test]
fn image_references_round_trips_the_reference_writer() {
    // `image_references` is the inverse of `image_path_reference`; the submit
    // path uses it to learn which files became attachments.
    for path in [r"C:\tmp\a b.png", "/tmp/a b.png", "a\"b.png"] {
        let reference = image_path_reference(path);
        assert_eq!(image_references(&reference), vec![path.to_owned()]);
    }
}

#[test]
fn image_chip_expands_to_the_prompt_reference_on_submit() {
    // The chip is a paste-registry marker: submit expands it back to the
    // `@"…"` reference, so the worker's `expand_prompt_file_args` path is
    // unchanged.
    let editor = pir::tui::editor::Editor::new();
    editor.insert_text("look at ");
    let marker = editor.insert_image_chip("/tmp/shot.png").expect("chip");
    assert_eq!(marker, "[image #1]");
    assert_eq!(editor.get_text(), "look at [image #1]");
    assert_eq!(
        editor.submit().as_deref(),
        Some("look at @\"/tmp/shot.png\"")
    );
}

#[test]
fn image_chip_is_one_atomic_unit_for_the_cursor() {
    // Backspace deletes the whole chip and frees its registry entry, the same
    // contract a `[paste #N]` marker has.
    let editor = pir::tui::editor::Editor::new();
    assert!(editor.insert_image_chip("/tmp/shot.png").is_some());
    assert_eq!(editor.get_text(), "[image #1]");
    editor.backspace();
    assert_eq!(editor.get_text(), "");
    // The freed id is reused: the next chip is #1 again.
    assert_eq!(
        editor.insert_image_chip("/tmp/other.png"),
        Some("[image #1]".to_owned())
    );
}

#[test]
fn latest_image_path_prefers_the_newest_chip() {
    let editor = pir::tui::editor::Editor::new();
    editor.insert_image_chip("/tmp/first.png");
    editor.insert_text(" ");
    editor.insert_image_chip("/tmp/second.png");
    assert_eq!(
        editor.latest_image_path().as_deref(),
        Some("/tmp/second.png")
    );
}

#[test]
fn latest_image_path_is_none_without_a_chip() {
    let editor = pir::tui::editor::Editor::new();
    editor.insert_text("just words and @\"/tmp/a.png\" text");
    assert_eq!(editor.latest_image_path(), None);
}
