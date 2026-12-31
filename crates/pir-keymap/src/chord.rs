//! The one key-chord grammar.
//!
//! Every consumer (settings loader, `keybindings.json`, schema, plugin
//! registration, TUI event matching) parses through this module, so aliases
//! (`return`/`enter`, `escape`/`esc`, `del`, `pgdn`, `pageUp`) and modifier
//! order cannot drift again.

use serde::{Deserialize, Serialize};

/// One physical key, independent of the terminal library.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum KeyCode {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Insert,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

impl KeyCode {
    /// The canonical spelling used in settings and display text.
    pub fn name(self) -> String {
        match self {
            // `space` keeps the parser's named-key spelling instead of a bare
            // space, so canonical text round-trips and plugin ids stay
            // addressable (`/keys <id>` trims its argument).
            Self::Char(' ') => "space".to_owned(),
            Self::Char(c) => c.to_string(),
            Self::Enter => "enter".to_owned(),
            Self::Esc => "esc".to_owned(),
            Self::Tab => "tab".to_owned(),
            Self::BackTab => "backtab".to_owned(),
            Self::Backspace => "backspace".to_owned(),
            Self::Delete => "delete".to_owned(),
            Self::Insert => "insert".to_owned(),
            Self::Up => "up".to_owned(),
            Self::Down => "down".to_owned(),
            Self::Left => "left".to_owned(),
            Self::Right => "right".to_owned(),
            Self::Home => "home".to_owned(),
            Self::End => "end".to_owned(),
            Self::PageUp => "pageup".to_owned(),
            Self::PageDown => "pagedown".to_owned(),
            Self::F(number) => format!("f{number}"),
        }
    }
}

/// A key plus its modifier flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeyChord {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// `super` / `cmd` / `win`.
    pub super_mod: bool,
}

impl KeyChord {
    pub fn new(code: KeyCode) -> Self {
        Self {
            code,
            ctrl: false,
            alt: false,
            shift: false,
            super_mod: false,
        }
    }

    /// BackTab normalizes to `tab + shift`: terminals report Shift+Tab as
    /// BackTab on every platform, and both spellings must compare equal.
    pub fn normalized(self) -> Self {
        if self.code == KeyCode::BackTab {
            Self {
                code: KeyCode::Tab,
                shift: true,
                ..self
            }
        } else {
            self
        }
    }

    /// Exact comparison: every modifier, including Shift, must match.
    pub fn matches_exact(self, other: Self) -> bool {
        self.normalized() == other.normalized()
    }

    /// The terminal-tolerance comparison the old `KeyCombo::matches` used:
    /// ctrl/alt/super must match, but an unshifted alphabetic chord also
    /// matches a press that reports Shift (terminals disagree on whether
    /// Ctrl+Shift+X reports SHIFT).
    ///
    /// Callers try [`Self::matches_exact`] first and only fall back here when
    /// no exact binding exists, so `ctrl+o` no longer swallows
    /// `ctrl+shift+o`.
    pub fn matches_lenient(self, other: Self) -> bool {
        let left = self.normalized();
        let right = other.normalized();
        if left.code != right.code
            || left.ctrl != right.ctrl
            || left.alt != right.alt
            || left.super_mod != right.super_mod
        {
            return false;
        }
        match left.code {
            KeyCode::Char(c) if c.is_ascii_alphabetic() => !left.shift || right.shift,
            _ => left.shift == right.shift,
        }
    }

    /// Canonical text: `ctrl+alt+shift+super+key`.
    pub fn canonical_text(self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("ctrl".to_owned());
        }
        if self.alt {
            parts.push("alt".to_owned());
        }
        if self.shift {
            parts.push("shift".to_owned());
        }
        if self.super_mod {
            parts.push("super".to_owned());
        }
        parts.push(self.code.name());
        parts.join("+")
    }
}

/// Parse a key string (`"ctrl+shift+p"`, `"enter"`, `"v"`, `"ctrl++"`).
///
/// Grammar: `mod+mod+key`, modifiers before the key, `ctrl`/`control`,
/// `alt`/`meta`/`opt`, `shift`, `super`/`cmd`/`command`/`win`. A trailing
/// literal `+` is supported (`"+"` and `"ctrl++"`).
pub fn parse_chord(spec: &str) -> Result<KeyChord, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("empty key chord".to_owned());
    }
    let (body, literal_plus) = if spec == "+" {
        ("", true)
    } else if let Some(prefix) = spec.strip_suffix("++") {
        (prefix, true)
    } else {
        (spec, false)
    };
    let parts: Vec<&str> = body
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut super_mod = false;
    let mut code = None;
    if literal_plus {
        code = Some(KeyCode::Char('+'));
    }
    for (index, part) in parts.iter().enumerate() {
        let key_position = !literal_plus && index + 1 == parts.len();
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" if !key_position => set_modifier(&mut ctrl, "ctrl")?,
            "alt" | "meta" | "opt" if !key_position => set_modifier(&mut alt, "alt")?,
            "shift" if !key_position => set_modifier(&mut shift, "shift")?,
            "super" | "cmd" | "command" | "win" if !key_position => {
                set_modifier(&mut super_mod, "super")?
            }
            key => {
                if !key_position {
                    return Err(format!("modifier expected before `{key}`"));
                }
                if code.is_some() {
                    return Err("more than one key in the chord".to_owned());
                }
                code = Some(parse_key_name(key)?);
            }
        }
    }
    let code = code.ok_or_else(|| "key chord has no key".to_owned())?;
    Ok(KeyChord {
        code,
        ctrl,
        alt,
        shift,
        super_mod,
    })
}

fn set_modifier(flag: &mut bool, name: &str) -> Result<(), String> {
    if *flag {
        return Err(format!("duplicate `{name}` modifier"));
    }
    *flag = true;
    Ok(())
}

fn parse_key_name(key: &str) -> Result<KeyCode, String> {
    let lower = key.to_ascii_lowercase();
    Ok(match lower.as_str() {
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "space" => KeyCode::Char(' '),
        // `clear` is published by the old schema but has no portable terminal
        // event in pir; reject it explicitly instead of silently dropping it.
        "clear" => return Err("`clear` is not a supported key in pir".to_owned()),
        other => {
            if let Some(number) = other.strip_prefix('f') {
                if let Ok(number) = number.parse::<u8>() {
                    if (1..=12).contains(&number) {
                        return Ok(KeyCode::F(number));
                    }
                }
            }
            let mut chars = key.chars();
            let first = chars.next().ok_or_else(|| "empty key name".to_owned())?;
            if chars.next().is_some() {
                return Err(format!("unknown key `{key}`"));
            }
            KeyCode::Char(first.to_ascii_lowercase())
        }
    })
}

/// Parse a list of chord specs, keeping the first error per spec.
pub fn parse_chords(specs: &[&str]) -> (Vec<KeyChord>, Vec<String>) {
    let mut chords = Vec::new();
    let mut errors = Vec::new();
    for spec in specs {
        match parse_chord(spec) {
            Ok(chord) => chords.push(chord),
            Err(error) => errors.push(format!("invalid key chord `{spec}`: {error}")),
        }
    }
    (chords, errors)
}
