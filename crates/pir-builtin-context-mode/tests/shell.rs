// Integration tests (kept out of src/).

use pir_builtin_context_mode::*;
use pir_plugin_api::BuiltinPlugin;

#[test]
fn truncate_utf8_keeps_char_boundary() {
    let text = "aé"; // é is two bytes; byte index 2 is inside it
    assert_eq!(truncate_utf8(text, 2), "a");
    assert_eq!(truncate_utf8(text, 3), text);
    assert_eq!(truncate_utf8("", 4), "");
}

#[test]
fn truncate_chars_trimmed_counts_chars_not_bytes() {
    assert_eq!(truncate_chars_trimmed("aébc", 2), "aé");
    assert_eq!(truncate_chars_trimmed("short", 10), "short");
    assert_eq!(truncate_chars_trimmed("abcdef", 3), "abc");
    assert_eq!(truncate_chars_trimmed("a b ", 3), "a b");
}

#[test]
fn plugin_uses_builtin_path() {
    let plugin = ContextModePlugin::new();
    assert_eq!(plugin.info().name, "context-mode");
    assert_eq!(plugin.info().path, "builtin:context-mode");
    // Every catalog builtin is replaceable (upstream `omitReplacedExtensions`).
    assert!(plugin.info().replaceable);
}
