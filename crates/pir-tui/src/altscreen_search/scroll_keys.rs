use super::*;

/// The upstream-verbatim defaults for one `tui.altScreen.*` id
/// ([`ALT_SCREEN_KEYBINDINGS`]); `None` for ids outside the family.
pub fn alt_screen_default_keys(id: &str) -> Option<&'static [&'static str]> {
    ALT_SCREEN_KEYBINDINGS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, keys)| *keys)
}

/// The `'static` registry spelling of an alt-screen id (W11-C: settings
/// overrides key on the canonical id string, so the registry lookup must hand
/// back the table's own `'static` slice).
pub fn alt_screen_id(name: &str) -> Option<&'static str> {
    ALT_SCREEN_KEYBINDINGS
        .iter()
        .find(|(id, _)| *id == name)
        .map(|(id, _)| *id)
}

/// Upstream `formatKeys(keys, { capitalize: true })` / the search component's
/// local `formatKey`: the first resolved chord for a `tui.*` id, title-cased
/// per `+` part (`ctrl+end` → `Ctrl+End`; `alt` renders as `Option` on macOS).
/// Empty when the id is unbound.
///
/// Resolution order: the config layer (`config/keybindings.rs`, which carries
/// the three rebinding ids and the settings-registered ones) → the
/// upstream-verbatim rows this module routes ([`alt_screen_default_keys`]) →
/// the tui-package registry (`tui/keybindings.rs`, for any remaining
/// registered id). Settings overrides for the routed family are applied by
/// [`AltScreenState::matches_alt_key`]; the labels keep the default spelling
/// because the free-function label seam has no access to the live map.
fn key_display_text(id: &str) -> String {
    if let Some(first) = pir_core::config::keybindings::default_keys_for(id)
        .and_then(|keys| keys.into_iter().next().map(|key| format_key_spec(&key)))
    {
        return first;
    }
    if let Some(first) =
        alt_screen_default_keys(id).and_then(|keys| keys.first().map(|key| format_key_spec(key)))
    {
        return first;
    }
    crate::keybindings::tui_effective_default_keys(id)
        .and_then(|keys| keys.first().map(|key| format_key_spec(key)))
        .unwrap_or_default()
}

fn format_key_spec(spec: &str) -> String {
    spec.split('+')
        .map(|part| {
            if cfg!(target_os = "macos") && part.eq_ignore_ascii_case("alt") {
                return "Option".to_string();
            }
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// The jump-to-end label's plain text (upstream `modes/interactive/tui-renderer.ts`
/// `scrollToEndIndicator`): `" ↓ Jump to latest message · <tui.altScreen.bottom
/// shortcut> "`. The shortcut segment is dropped when the id is unbound.
pub fn scroll_to_end_indicator_text() -> String {
    let shortcut = key_display_text("tui.altScreen.bottom");
    if shortcut.is_empty() {
        format!(" {SCROLL_TO_END_ARROW} {SCROLL_TO_END_LABEL} ")
    } else {
        format!(" {SCROLL_TO_END_ARROW} {SCROLL_TO_END_LABEL} \u{b7} {shortcut} ")
    }
}

/// The search box's button key text: `keyDisplayText` for the id, with the
/// search component's `formatKey` fallback when it is unbound.
pub(crate) fn button_key_text(id: &str) -> String {
    let text = key_display_text(id);
    if text.is_empty() {
        "Unbound".to_string()
    } else {
        text
    }
}

/// [`scroll_to_end_indicator_text`] painted with the theme's
/// `selectedBg`/`text` colors (upstream `theme.bg("selectedBg",
/// theme.fg("text", label))`).
pub fn scroll_to_end_indicator_label() -> String {
    super::paint_scroll_to_end_label(&scroll_to_end_indicator_text())
}

/// The `tui.altScreen.top` chord's plain key text (`Ctrl+Home` by default),
/// or `None` when the id is unbound. PIR-TUI-027's transcript truncation row
/// names this chord: in the windowed (fullscreen) surface it is the binding
/// that jumps to the earliest content and therefore triggers the older-page
/// load; a regular-mode caller gets `None` and says "scroll up to load"
/// instead (that surface's history lives in the terminal's own scrollback).
pub fn load_older_key_text() -> Option<String> {
    let text = key_display_text("tui.altScreen.top");
    (!text.is_empty()).then_some(text)
}

/// Paint one already-truncated label text (the caller clips the PLAIN string,
/// so a label clamped at the scrollbar column cannot leak the highlight
/// background past its closes).
pub(crate) fn paint_scroll_to_end_label(text: &str) -> String {
    with_theme(|theme| {
        let painted = theme.fg(ThemeColor::Text, text);
        theme.bg(ThemeColor::SelectedBg, &painted)
    })
}

// ---------------------------------------------------------------------------
// ScrollView state + wheel chain (upstream components/scroll-view.ts and
// TuiAltScreen.routeWheel)
// ---------------------------------------------------------------------------
