//! Configurable keybindings — a minimal port of upstream
//! `packages/tui/src/keybindings.ts`.
//!
//! Scope is intentionally tight (not a full keymap DSL): a fixed set of
//! [`TuiAction`]s, each with one or more [`KeyCombo`] defaults matching the
//! previously hardcoded pir behavior, plus the upstream `tui.*` namespace
//! registry ([`TUI_KEYBINDING_DEFINITIONS`], `packages/tui/src/keybindings.ts`)
//! holding the ids pir's TUI owns a behavior for with upstream-verbatim
//! defaults. Users override bindings per action in `settings.json` under the
//! `keybindings` object, keyed either by the legacy camelCase name or the
//! canonical `tui.*` id (canonical wins); names that are neither, and key
//! strings that do not parse, are ignored.
//!
//! ```jsonc
//! // ~/.pi/agent/settings.json
//! {
//!   "keybindings": {
//!     "submit": "enter",
//!     "newline": ["shift+enter", "ctrl+j"],
//!     "followUp": "alt+enter",
//!     "abort": "esc",
//!     "historyPrevious": "alt+up",
//!     "autocompleteAccept": "tab"
//!   }
//! }
//! ```
//!
//! Key string grammar: `mod+mod+key` where mods are `ctrl`/`shift`/`alt`
//! and key is `enter`/`return`, `esc`/`escape`, `tab`, `backspace`,
//! `delete`/`del`, `up|down|left|right`, `home`, `end`, `pageup`,
//! `pagedown`, `space`, or a single character (`v`, `1`, …). The settings
//! value may be one string or an array of strings.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The engine-free keymap crate's scope enum, binding kinds and registry,
/// re-exported so the TUI's dispatch tables — and the wiring tests — can name
/// the same rows the snapshot resolves without depending on `pir-keymap`
/// directly.
pub use pir_keymap::{
    BindingDef, BindingKind, DiagnosticKind, KeyScope, ResolveSource, KEYMAP_DEFINITIONS,
};

/// Every bindable TUI action. The name string is the key used in the
/// settings `keybindings` object (camelCase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TuiAction {
    Submit,
    Newline,
    Abort,
    Clear,
    Exit,
    HistoryPrevious,
    HistoryNext,
    AutocompleteAccept,
    AutocompleteClose,
    AutocompleteUp,
    AutocompleteDown,
    ThinkingCycle,
    ModelSelector,
    ThinkingSelector,
    ToolExpand,
    Paste,
    /// Alt+Enter: queue the input as a follow-up while streaming (upstream
    /// `app.message.followUp`); behaves like submit when idle.
    FollowUp,
    /// Ctrl+X: copy the last assistant message to the clipboard (upstream
    /// `app.message.copy`; pir has no editor selection, so the
    /// prefer-selection half does not apply).
    CopyMessage,
    /// Ctrl+Shift+S: cycle the transcript area between the main agent and the
    /// known subagent runs (see [`AgentView`](super::app::AgentView)). A pir
    /// action with no upstream id: upstream has no subagent view switch.
    AgentViewCycle,
    /// Alt+O: page the most recent finished tool call's output. Ctrl+O expands
    /// every block at once; this chord opens the specific one, so a long
    /// command is readable without expanding the whole transcript.
    ToolOutput,
}

impl TuiAction {
    /// Settings key for this action.
    pub fn name(self) -> &'static str {
        match self {
            TuiAction::Submit => "submit",
            TuiAction::Newline => "newline",
            TuiAction::Abort => "abort",
            TuiAction::Clear => "clear",
            TuiAction::Exit => "exit",
            TuiAction::HistoryPrevious => "historyPrevious",
            TuiAction::HistoryNext => "historyNext",
            TuiAction::AutocompleteAccept => "autocompleteAccept",
            TuiAction::AutocompleteClose => "autocompleteClose",
            TuiAction::AutocompleteUp => "autocompleteUp",
            TuiAction::AutocompleteDown => "autocompleteDown",
            TuiAction::ThinkingCycle => "thinkingCycle",
            TuiAction::ModelSelector => "modelSelector",
            TuiAction::ThinkingSelector => "thinkingSelector",
            TuiAction::ToolExpand => "toolExpand",
            TuiAction::Paste => "paste",
            TuiAction::FollowUp => "followUp",
            TuiAction::CopyMessage => "messageCopy",
            TuiAction::AgentViewCycle => "agentViewCycle",
            TuiAction::ToolOutput => "toolOutput",
        }
    }

    /// All actions, in settings order.
    pub fn all() -> &'static [TuiAction] {
        &[
            TuiAction::Submit,
            TuiAction::Newline,
            TuiAction::Abort,
            TuiAction::Clear,
            TuiAction::Exit,
            TuiAction::HistoryPrevious,
            TuiAction::HistoryNext,
            TuiAction::AutocompleteAccept,
            TuiAction::AutocompleteClose,
            TuiAction::AutocompleteUp,
            TuiAction::AutocompleteDown,
            TuiAction::ThinkingCycle,
            TuiAction::ModelSelector,
            TuiAction::ThinkingSelector,
            TuiAction::ToolExpand,
            TuiAction::Paste,
            TuiAction::FollowUp,
            TuiAction::CopyMessage,
            TuiAction::AgentViewCycle,
            TuiAction::ToolOutput,
        ]
    }

    /// The registry id this action dispatches. The legacy camelCase name and
    /// the canonical id both resolve to it.
    pub fn binding_id(self) -> &'static str {
        match self {
            TuiAction::Submit => "tui.input.submit",
            TuiAction::Newline => "tui.input.newLine",
            TuiAction::Abort => "app.interrupt",
            TuiAction::Clear => "app.clear",
            TuiAction::Exit => "app.exit",
            TuiAction::HistoryPrevious => "tui.editor.historyPrevious",
            TuiAction::HistoryNext => "tui.editor.historyNext",
            TuiAction::AutocompleteAccept => "tui.input.tab",
            TuiAction::AutocompleteClose => "tui.autocomplete.close",
            TuiAction::AutocompleteUp => "tui.select.up",
            TuiAction::AutocompleteDown => "tui.select.down",
            TuiAction::ThinkingCycle => "app.thinking.cycle",
            TuiAction::ModelSelector => "app.model.select",
            TuiAction::ThinkingSelector => "app.thinking.select",
            TuiAction::ToolExpand => "app.tools.expand",
            TuiAction::Paste => "app.clipboard.pasteImage",
            TuiAction::FollowUp => "app.message.followUp",
            TuiAction::CopyMessage => "app.message.copy",
            TuiAction::AgentViewCycle => "app.view.agentCycle",
            TuiAction::ToolOutput => "app.tools.output",
        }
    }

    /// The scope the action is queried in. The snapshot resolves its chain.
    pub fn scope(self) -> pir_keymap::KeyScope {
        use pir_keymap::KeyScope;
        match self {
            TuiAction::Submit
            | TuiAction::Newline
            | TuiAction::HistoryPrevious
            | TuiAction::HistoryNext
            | TuiAction::ToolExpand => KeyScope::Editor,
            TuiAction::AutocompleteAccept
            | TuiAction::AutocompleteClose
            | TuiAction::AutocompleteUp
            | TuiAction::AutocompleteDown => KeyScope::Autocomplete,
            _ => KeyScope::Global,
        }
    }

    // Defaults live in the unified registry (`KEYMAP_DEFINITIONS`); this
    // action enum only names the ids the TUI dispatches.

    /// Resolve an action from its settings name.
    pub fn from_name(name: &str) -> Option<TuiAction> {
        TuiAction::all().iter().copied().find(|a| a.name() == name)
    }

    /// The upstream `tui.*` action id this action mirrors, when the semantics
    /// match one-to-one (`packages/tui/src/keybindings.ts`). Pir-specific
    /// actions and the app-layer actions have none; the latter map through
    /// [`TuiAction::app_upstream_id`]. Overrides under the canonical id win
    /// over the legacy camelCase name.
    pub fn upstream_id(self) -> Option<&'static str> {
        match self {
            TuiAction::Submit => Some("tui.input.submit"),
            TuiAction::Newline => Some("tui.input.newLine"),
            TuiAction::AutocompleteAccept => Some("tui.input.tab"),
            // Upstream routes autocomplete navigation through the generic
            // selection ids too (editor.ts:764).
            TuiAction::AutocompleteUp => Some("tui.select.up"),
            TuiAction::AutocompleteDown => Some("tui.select.down"),
            TuiAction::HistoryPrevious => Some("tui.editor.historyPrevious"),
            TuiAction::HistoryNext => Some("tui.editor.historyNext"),
            _ => None,
        }
    }

    /// Resolve an action from its canonical upstream `tui.*` id (the inverse
    /// of [`TuiAction::upstream_id`]).
    pub fn from_upstream_id(id: &str) -> Option<TuiAction> {
        TuiAction::all()
            .iter()
            .copied()
            .find(|action| action.upstream_id() == Some(id))
    }

    /// The upstream `app.*` id this action mirrors when the app-layer
    /// keybinding owns the same behavior (`core/keybindings.ts:26-78`).
    ///
    /// These ids are not cosmetic: the app layer dispatches `app.interrupt`,
    /// `app.clear`, `app.exit`, `app.thinking.cycle`, `app.model.select`,
    /// `app.tools.expand`, `app.message.followUp`, `app.message.copy` and
    /// `app.clipboard.pasteImage` through the default editor, so a
    /// `keybindings.json` (or settings) override for the canonical id must
    /// move the action — exactly like [`TuiAction::upstream_id`] for the
    /// `tui.*` namespace. Actions whose behavior is registered separately
    /// (`app.suspend`, `app.editor.external`, `app.message.dequeue`, the
    /// selector ids) stay out and are matched by `matches_app_id` at their
    /// dispatch site.
    pub fn app_upstream_id(self) -> Option<&'static str> {
        match self {
            TuiAction::Abort => Some("app.interrupt"),
            TuiAction::Clear => Some("app.clear"),
            TuiAction::Exit => Some("app.exit"),
            TuiAction::ThinkingCycle => Some("app.thinking.cycle"),
            TuiAction::ModelSelector => Some("app.model.select"),
            TuiAction::ToolExpand => Some("app.tools.expand"),
            TuiAction::Paste => Some("app.clipboard.pasteImage"),
            TuiAction::FollowUp => Some("app.message.followUp"),
            TuiAction::CopyMessage => Some("app.message.copy"),
            // pir-only id: no upstream action pages a single tool's output,
            // but the chord must still resolve through the settings map (and
            // the `/hotkeys` surface reads it by this id).
            TuiAction::ToolOutput => Some("app.tools.output"),
            _ => None,
        }
    }
}

/// The [`TuiAction`] whose canonical id is `id` (binding id, `tui.*` id or
/// `app.*` id). Used by layer merging so a newer spelling of one action wins
/// across namespaces.
/// Normalize a freshly parsed settings/`keybindings.json` layer to canonical
/// ids. Legacy camelCase names are inserted first so a canonical spelling
/// always wins regardless of the object's iteration order; unknown ids are
/// kept (not filtered) so [`pir_keymap::resolve`] can report them.
fn canonical_user_layer(raw: pir_keymap::UserLayer) -> pir_keymap::UserLayer {
    let mut layer = pir_keymap::UserLayer::new();
    for (name, entry) in &raw {
        if let Some(id) = pir_keymap::legacy_alias(name) {
            layer.entry(id.to_owned()).or_insert_with(|| entry.clone());
        }
    }
    for (name, entry) in raw {
        if pir_keymap::legacy_alias(&name).is_none() {
            layer.insert(name, entry);
        }
    }
    layer
}

/// One upstream `tui.*` keybinding definition (upstream `TUI_KEYBINDINGS`,
/// `packages/tui/src/keybindings.ts:71-210`): the action id, its default
/// chords verbatim from upstream and the user-facing description.
///
/// The registry only carries ids pir's TUI actually owns a behavior for —
/// editor navigation/deletion, the character jumps, kill-ring/yank/undo, page
/// scrolling, prompt-history browsing, generic input and the windowed
/// selection lists (`crates/pir-tui/src/selector.rs`). Ids whose behavior pir does not
/// implement (`tui.input.copy`, `tui.altScreen.searchNext`/`searchPrevious`
/// (routed through `altscreen_search.rs` rather than this registry) and the
/// whole `tui.altScreen.*` viewport family, which is an app-layer concern in
/// pir) are deliberately absent.
///
/// Note the upstream conflict semantics apply here too: default chords
/// intentionally collide across ids (e.g. `ctrl+d` is both
/// `tui.editor.deleteCharForward` and pir's `exit`; `enter` is
/// `tui.input.submit` and `tui.select.confirm`) because a match is resolved
/// by focus context — only the focused component queries the ids it owns.
/// The registry must not be used as a global chord → action table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiKeybindingDefinition {
    /// The canonical `tui.*` action id (upstream-verbatim).
    pub id: &'static str,
    /// The upstream-verbatim default chords (empty when upstream keeps an
    /// empty default, as for the two history ids).
    pub default_keys: &'static [&'static str],
    /// The user-facing description (upstream-verbatim).
    pub description: &'static str,
}

/// The `tui.*` namespace registry (upstream-verbatim defaults; the two empty
/// history ids keep upstream's empty default — pir's live `alt+up`/`alt+down`
/// defaults stay on the [`TuiAction`] layer).
///
/// The `tui.editor.undo` row carries the **tui-package** default (`ctrl+-`,
/// keybindings.ts:142). The coding-agent layer rebinds it per platform
/// (`ctrl+z` on native win32, `alt+z` on WSL, `ctrl+-` elsewhere) — that
/// override lives in [`tui_effective_default_keys_for`], exactly like
/// upstream's `KEYBINDINGS = { ...TUI_KEYBINDINGS, "tui.editor.undo": … }`
/// (core/keybindings.ts:180-199).
pub const TUI_KEYBINDING_DEFINITIONS: &[TuiKeybindingDefinition] = &[
    TuiKeybindingDefinition {
        id: "tui.editor.cursorUp",
        default_keys: &["up"],
        description: "Move cursor up",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorDown",
        default_keys: &["down"],
        description: "Move cursor down",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.historyPrevious",
        default_keys: &[],
        description: "Select previous prompt history entry",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.historyNext",
        default_keys: &[],
        description: "Select next prompt history entry",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorLeft",
        default_keys: &["left", "ctrl+b"],
        description: "Move cursor left",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorRight",
        default_keys: &["right", "ctrl+f"],
        description: "Move cursor right",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorWordLeft",
        default_keys: &["alt+left", "ctrl+left", "alt+b"],
        description: "Move cursor word left",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorWordRight",
        default_keys: &["alt+right", "ctrl+right", "alt+f"],
        description: "Move cursor word right",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorLineStart",
        default_keys: &["home", "ctrl+a"],
        description: "Move to line start",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.cursorLineEnd",
        default_keys: &["end", "ctrl+e"],
        description: "Move to line end",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.jumpForward",
        default_keys: &["ctrl+]"],
        description: "Jump forward to character",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.jumpBackward",
        default_keys: &["ctrl+alt+]"],
        description: "Jump backward to character",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteCharBackward",
        default_keys: &["backspace"],
        description: "Delete character backward",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteCharForward",
        default_keys: &["delete", "ctrl+d"],
        description: "Delete character forward",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteWordBackward",
        default_keys: &["ctrl+w", "alt+backspace"],
        description: "Delete word backward",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteWordForward",
        default_keys: &["alt+d", "alt+delete"],
        description: "Delete word forward",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteToLineStart",
        default_keys: &["ctrl+u"],
        description: "Delete to line start",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.deleteToLineEnd",
        default_keys: &["ctrl+k"],
        description: "Delete to line end",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.yank",
        default_keys: &["ctrl+y"],
        description: "Yank",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.yankPop",
        default_keys: &["alt+y"],
        description: "Yank pop",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.undo",
        default_keys: &["ctrl+-"],
        description: "Undo",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.pageUp",
        default_keys: &["pageUp", "ctrl+pageUp"],
        description: "Page up",
    },
    TuiKeybindingDefinition {
        id: "tui.editor.pageDown",
        default_keys: &["pageDown", "ctrl+pageDown"],
        description: "Page down",
    },
    TuiKeybindingDefinition {
        id: "tui.input.newLine",
        default_keys: &["shift+enter", "ctrl+j"],
        description: "Insert newline",
    },
    TuiKeybindingDefinition {
        id: "tui.input.submit",
        default_keys: &["enter"],
        description: "Submit input",
    },
    TuiKeybindingDefinition {
        id: "tui.input.tab",
        default_keys: &["tab"],
        description: "Tab / autocomplete",
    },
    TuiKeybindingDefinition {
        id: "tui.select.up",
        default_keys: &["up"],
        description: "Move selection up",
    },
    TuiKeybindingDefinition {
        id: "tui.select.down",
        default_keys: &["down"],
        description: "Move selection down",
    },
    TuiKeybindingDefinition {
        id: "tui.select.pageUp",
        default_keys: &["pageUp"],
        description: "Selection page up",
    },
    TuiKeybindingDefinition {
        id: "tui.select.pageDown",
        default_keys: &["pageDown"],
        description: "Selection page down",
    },
    TuiKeybindingDefinition {
        id: "tui.select.confirm",
        default_keys: &["enter"],
        description: "Confirm selection",
    },
    TuiKeybindingDefinition {
        id: "tui.select.cancel",
        default_keys: &["escape", "ctrl+c"],
        description: "Cancel selection",
    },
];

/// Look up one registered `tui.*` definition.
pub fn tui_keybinding_definition(id: &str) -> Option<&'static TuiKeybindingDefinition> {
    TUI_KEYBINDING_DEFINITIONS.iter().find(|d| d.id == id)
}

/// The upstream-verbatim default chords for one registered `tui.*` id
/// (upstream `KeybindingsManager.getKeys` over `TUI_KEYBINDINGS`).
///
/// This is the **tui-package** layer (`packages/tui/src/keybindings.ts`). The
/// coding-agent layer rebinds four ids on top of it
/// (`core/keybindings.ts:180-199`); for the live/effective chords use
/// [`tui_effective_default_keys_for`].
pub fn tui_default_keys_for(id: &str) -> Option<Vec<String>> {
    tui_keybinding_definition(id).map(|definition| {
        definition
            .default_keys
            .iter()
            .map(|key| (*key).to_string())
            .collect()
    })
}

/// The effective default chords for one registered `tui.*` id after the
/// coding-agent layer's overrides — upstream
/// `KEYBINDINGS = { ...TUI_KEYBINDINGS, overrides }`
/// (`core/keybindings.ts:180-199`). Only one id is rebound there:
///
/// ```text
/// tui.editor.undo:
///   native win32            -> "ctrl+z"   (process.platform === "win32")
///   WSL (windowsKeybindings)-> "alt+z"
///   otherwise               -> "ctrl+-"   (the tui default)
/// ```
///
/// The three `tui.altScreen.*` ids upstream also overrides
/// (`previousPrompt` / `nextPrompt` / `search`) are resolved in
/// [`pir_core::config::keybindings::default_keybinding_definitions_for`], because
/// pir routes that family from the app layer (`altscreen_search.rs`).
///
/// `None` for unregistered ids.
pub fn tui_effective_default_keys_for(
    id: &str,
    platform: pir_core::config::keybindings::KeybindingPlatform,
) -> Option<Vec<&'static str>> {
    match id {
        // keybindings.ts:182-185 — native win32 wins over the WSL branch.
        "tui.editor.undo" if platform.native_windows => Some(vec!["ctrl+z"]),
        "tui.editor.undo" if platform.windows_keybindings => Some(vec!["alt+z"]),
        _ => tui_keybinding_definition(id).map(|definition| definition.default_keys.to_vec()),
    }
}

/// [`tui_effective_default_keys_for`] for the live host.
pub fn tui_effective_default_keys(id: &str) -> Option<Vec<&'static str>> {
    tui_effective_default_keys_for(
        id,
        pir_core::config::keybindings::KeybindingPlatform::host(),
    )
}

/// One key chord: a `crossterm` key code plus modifier flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The `super`/`cmd`/`win` modifier (upstream grammar accepts `super`).
    pub super_mod: bool,
}

impl KeyCombo {
    /// This combo with `BackTab` normalized to `Tab + SHIFT`: crossterm
    /// reports Shift+Tab as `BackTab` on every platform (Windows VK_TAB+SHIFT,
    /// Unix `\x1b[Z`), so both spellings must compare equal.
    fn normalized(&self) -> KeyCombo {
        if self.code == KeyCode::BackTab {
            KeyCombo {
                code: KeyCode::Tab,
                shift: true,
                ..self.clone()
            }
        } else {
            self.clone()
        }
    }

    /// Does this combo match a key event? Shift is ignored for letter
    /// characters (terminals differ on whether Ctrl+Shift+X reports SHIFT).
    pub fn matches(&self, key: &KeyEvent) -> bool {
        let combo = self.normalized();
        // Normalize the event the same way (`BackTab` → `Tab + SHIFT`).
        let (code, shift) = if key.code == KeyCode::BackTab {
            (KeyCode::Tab, true)
        } else {
            (key.code, key.modifiers.contains(KeyModifiers::SHIFT))
        };
        let code_matches = code == combo.code
            || match (code, combo.code) {
                (KeyCode::Char(left), KeyCode::Char(right)) => left.eq_ignore_ascii_case(&right),
                _ => false,
            };
        if !code_matches {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_mod = key.modifiers.contains(KeyModifiers::SUPER);
        if ctrl != combo.ctrl || alt != combo.alt || super_mod != combo.super_mod {
            return false;
        }
        match combo.code {
            // Letter keys: a declared SHIFT is meaningful (otherwise
            // ctrl+shift+p would also swallow the ctrl+p model-cycle chord);
            // an unshifted combo still tolerates terminals that omit/extra-
            // report SHIFT for ctrl/alt+letter.
            KeyCode::Char(c) if c.is_ascii_alphabetic() => !combo.shift || shift,
            _ => shift == combo.shift,
        }
    }
}

/// Parse a key string (`"ctrl+shift+p"`, `"enter"`, `"v"`, `"ctrl++"`, …).
///
/// This is a thin adapter over the one shared grammar
/// ([`pir_keymap::parse_chord`]): the settings loader, `keybindings.json`,
/// the schema, plugin registration and terminal event matching all accept
/// exactly the same spellings (`pgup`, a literal `+`, duplicate-modifier
/// rejection, alias names). Keeping a second parser here is what let
/// schema-valid chords be silently dropped.
pub fn parse_key(spec: &str) -> Option<KeyCombo> {
    pir_keymap::parse_chord(spec)
        .ok()
        .map(|chord| combo_from_chord(&chord))
}

/// The canonical spelling of one chord spec: parse through [`parse_key`] and
/// render through the shared chord renderer (`terminal::combo_text`).
///
/// Upstream's literal tables spell some keys differently from pir's canonical
/// tables; the alias table is exactly `parse_key`'s name table, so only pure
/// spellings collapse and two different keys can never canonicalize equal:
///
/// | upstream literal (pi) | pir canonical | alias source |
/// |---|---|---|
/// | `escape` | `esc` | `parse_key` key names |
/// | `return` | `enter` | idem |
/// | `del` / `ins` / `pgdn` | `delete` / `insert` / `pagedown` | idem |
/// | `pageUp` / `pageDown` | `pageup` / `pagedown` | idem (case-insensitive) |
/// | `control` / `meta` / `opt` | `ctrl` / `alt` | idem |
/// | `shift+ctrl+p` | `ctrl+shift+p` | fixed render order `ctrl+alt+shift+key` |
///
/// `None` for unparseable specs. Used by the upstream-parity suite to compare
/// pir's resolved tables against the verbatim upstream tables without relaxing
/// the comparison to set-size or alias-blind equality.
pub fn canonical_key_spec(spec: &str) -> Option<String> {
    parse_key(spec).map(|combo| super::terminal::combo_text(&combo))
}

fn combo_from_chord(chord: &pir_keymap::KeyChord) -> KeyCombo {
    use pir_keymap::KeyCode as KC;
    let code = match chord.code {
        KC::Char(c) => KeyCode::Char(c),
        KC::Enter => KeyCode::Enter,
        KC::Esc => KeyCode::Esc,
        KC::Tab => KeyCode::Tab,
        KC::BackTab => KeyCode::BackTab,
        KC::Backspace => KeyCode::Backspace,
        KC::Delete => KeyCode::Delete,
        KC::Insert => KeyCode::Insert,
        KC::Up => KeyCode::Up,
        KC::Down => KeyCode::Down,
        KC::Left => KeyCode::Left,
        KC::Right => KeyCode::Right,
        KC::Home => KeyCode::Home,
        KC::End => KeyCode::End,
        KC::PageUp => KeyCode::PageUp,
        KC::PageDown => KeyCode::PageDown,
        KC::F(number) => KeyCode::F(number),
    };
    KeyCombo {
        code,
        ctrl: chord.ctrl,
        alt: chord.alt,
        shift: chord.shift,
        super_mod: chord.super_mod,
    }
}

/// Convert one terminal key event into the shared chord grammar.
fn event_chord(key: &KeyEvent) -> Option<pir_keymap::KeyChord> {
    use pir_keymap::KeyCode as KC;
    let code = match key.code {
        KeyCode::Char(c) => KC::Char(c.to_ascii_lowercase()),
        KeyCode::Enter => KC::Enter,
        KeyCode::Esc => KC::Esc,
        KeyCode::Tab => KC::Tab,
        KeyCode::BackTab => KC::BackTab,
        KeyCode::Backspace => KC::Backspace,
        KeyCode::Delete => KC::Delete,
        KeyCode::Insert => KC::Insert,
        KeyCode::Up => KC::Up,
        KeyCode::Down => KC::Down,
        KeyCode::Left => KC::Left,
        KeyCode::Right => KC::Right,
        KeyCode::Home => KC::Home,
        KeyCode::End => KC::End,
        KeyCode::PageUp => KC::PageUp,
        KeyCode::PageDown => KC::PageDown,
        KeyCode::F(number) => KC::F(number),
        _ => return None,
    };
    Some(pir_keymap::KeyChord {
        code,
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
        super_mod: key.modifiers.contains(KeyModifiers::SUPER),
    })
}

/// One focused-list action, resolved from the generic `tui.select.*` ids
/// (upstream `SelectList.handleInput`). Every windowed list in the TUI —
/// dialogs, selector overlays, the session picker, the settings menu, the
/// tool-output pager, the trust/auth/import prompts — routes through this
/// enum, so a `tui.select.*` override moves the key in all of them at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectKey {
    Up,
    Down,
    PageUp,
    PageDown,
    Confirm,
    Cancel,
}

impl SelectKey {
    /// The action one resolved binding id names, or `None` for ids outside the
    /// `tui.select.*` family.
    pub fn from_id(id: &str) -> Option<SelectKey> {
        Some(match id {
            "tui.select.up" => SelectKey::Up,
            "tui.select.down" => SelectKey::Down,
            "tui.select.pageUp" => SelectKey::PageUp,
            "tui.select.pageDown" => SelectKey::PageDown,
            "tui.select.confirm" => SelectKey::Confirm,
            "tui.select.cancel" => SelectKey::Cancel,
            _ => return None,
        })
    }

    /// The canonical id this action dispatches.
    pub fn id(self) -> &'static str {
        match self {
            SelectKey::Up => "tui.select.up",
            SelectKey::Down => "tui.select.down",
            SelectKey::PageUp => "tui.select.pageUp",
            SelectKey::PageDown => "tui.select.pageDown",
            SelectKey::Confirm => "tui.select.confirm",
            SelectKey::Cancel => "tui.select.cancel",
        }
    }
}

/// The surfaces that can own the focus for one key press.
///
/// Every dispatch site builds the context it is in and resolves the key
/// through [`Self::scope_chain`] — the innermost focused scope first — so the
/// same chord can mean different things per surface without any global chord
/// table. The flags are ordered by focus priority: a modal dialog outranks an
/// overlay, which outranks the search box, the alt-screen viewport, the
/// autocomplete popup and finally the plain editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyContext {
    /// A modal extension/internal dialog owns the input.
    pub dialog: bool,
    /// A typed selector overlay (model/thinking/tree/scoped-models) is open.
    pub overlay: bool,
    /// The autocomplete popup is open over the editor.
    pub autocomplete: bool,
    /// The alternate-screen transcript (fullscreen) is the focused surface.
    pub alt_screen: bool,
    /// The alt-screen transcript search box owns the input.
    pub search: bool,
}

impl KeyContext {
    /// The plain editor over the global app actions.
    pub fn editor() -> Self {
        Self::default()
    }

    pub fn with_dialog(mut self, open: bool) -> Self {
        self.dialog = open;
        self
    }

    pub fn with_overlay(mut self, open: bool) -> Self {
        self.overlay = open;
        self
    }

    pub fn with_autocomplete(mut self, open: bool) -> Self {
        self.autocomplete = open;
        self
    }

    pub fn with_alt_screen(mut self, open: bool) -> Self {
        self.alt_screen = open;
        self
    }

    pub fn with_search(mut self, open: bool) -> Self {
        self.search = open;
        self
    }

    /// The active scope chain, innermost first.
    pub fn scope_chain(&self) -> &'static [pir_keymap::KeyScope] {
        use pir_keymap::KeyScope;
        if self.dialog {
            KeyScope::Dialog.chain()
        } else if self.overlay {
            KeyScope::Overlay.chain()
        } else if self.search {
            KeyScope::Search.chain()
        } else if self.alt_screen {
            KeyScope::AltScreen.chain()
        } else if self.autocomplete {
            KeyScope::Autocomplete.chain()
        } else {
            KeyScope::Editor.chain()
        }
    }

    /// [`Keybindings::lookup_chain`] over the active surface.
    pub fn lookup<'a>(&self, kb: &'a Keybindings, key: &KeyEvent) -> Option<&'a str> {
        kb.lookup_chain(self.scope_chain(), key)
    }

    /// [`Keybindings::select_action`] over the active surface.
    pub fn select_action(&self, kb: &Keybindings, key: &KeyEvent) -> Option<SelectKey> {
        kb.select_action(self.scope_chain(), key)
    }
}

/// The resolved keybinding map (upstream `KeybindingsManager`, minimized).
#[derive(Debug, Clone)]
pub struct Keybindings {
    /// The explicit user layer, alias-normalized to canonical ids. Unknown ids
    /// are kept (not filtered here) so the resolver can diagnose them; plugin
    /// ids are kept for the same reason and resolve once contributions are
    /// layered in.
    user: pir_keymap::UserLayer,
    /// Parse diagnostics from the raw settings value (invalid chords,
    /// non-string entries). `resolve` adds unknown-id and shadowing
    /// diagnostics when the snapshot is built.
    load_diagnostics: Vec<pir_keymap::Diagnostic>,
    /// The resolved registry view all lookups use — the single dispatch truth.
    snapshot: pir_keymap::KeymapSnapshot,
}

impl Default for Keybindings {
    fn default() -> Self {
        Self::new()
    }
}

impl Keybindings {
    /// Defaults only (the unified registry's platform defaults).
    pub fn new() -> Self {
        let mut bindings = Self {
            user: pir_keymap::UserLayer::new(),
            load_diagnostics: Vec::new(),
            snapshot: pir_keymap::KeymapSnapshot::build(
                0,
                pir_keymap::KeyPlatform::host(),
                &pir_keymap::UserLayer::new(),
                &[],
            ),
        };
        bindings.snapshot = bindings.build_snapshot();
        bindings
    }

    /// Build the registry snapshot from the explicit user layer.
    fn build_snapshot(&self) -> pir_keymap::KeymapSnapshot {
        self.build_snapshot_with(&[])
    }

    /// Build the registry snapshot with plugin/extension contributions layered
    /// over the built-ins and user overrides.
    pub fn with_contributions(&self, contributions: &[pir_keymap::Contribution]) -> Self {
        let mut next = self.clone();
        next.snapshot = next.build_snapshot_with(contributions);
        next
    }

    fn build_snapshot_with(
        &self,
        contributions: &[pir_keymap::Contribution],
    ) -> pir_keymap::KeymapSnapshot {
        let mut snapshot = pir_keymap::KeymapSnapshot::build(
            0,
            pir_keymap::KeyPlatform::host(),
            &self.user,
            contributions,
        );
        snapshot
            .diagnostics
            .extend(self.load_diagnostics.iter().cloned());
        snapshot
    }

    /// Same-scope chord collisions from the current snapshot.
    pub fn conflicts(&self) -> &[pir_keymap::Conflict] {
        &self.snapshot.conflicts
    }

    /// Non-fatal resolution diagnostics (unknown ids, invalid chords,
    /// shadowed bindings).
    pub fn diagnostics(&self) -> &[pir_keymap::Diagnostic] {
        &self.snapshot.diagnostics
    }

    /// The effective binding for one id (default/override/plugin), if any.
    pub fn keymap_binding(&self, id: &str) -> Option<&pir_keymap::EffectiveBinding> {
        self.snapshot.binding(id)
    }

    /// Resolve from the raw settings `keybindings` value (an object mapping
    /// [`TuiAction::name`] or a registered upstream `tui.*` id to a key
    /// string or array of key strings). Unknown names and unparseable key
    /// strings are ignored; a non-object value returns the error (settings
    /// are still usable via [`Keybindings::new`]).
    ///
    /// When both the legacy camelCase name and the canonical `tui.*` id of
    /// one action are present, the canonical id wins (upstream treats the
    /// dotted ids as the primary namespace).
    pub fn from_settings(value: Option<&serde_json::Value>) -> Result<Self, String> {
        let Some(value) = value else {
            return Ok(Self::new());
        };
        if !value.is_object() {
            return Err(format!(
                "keybindings must be an object, got {}",
                type_name_of(value)
            ));
        }
        // One grammar, one parser: the settings layer is parsed by
        // `pir_keymap::user_layer_from_value`, the same entry point the plugin
        // layer and `/keys` validation use. Invalid chords and non-string
        // values become diagnostics instead of vanishing here.
        let (raw, load_diagnostics) = pir_keymap::user_layer_from_value(value);
        let mut bindings = Self::new();
        bindings.user = canonical_user_layer(raw);
        bindings.load_diagnostics = load_diagnostics;
        bindings.snapshot = bindings.build_snapshot();
        Ok(bindings)
    }

    /// Resolve from `<agentDir>/keybindings.json` plus the settings
    /// `keybindings` object (upstream `KeybindingsManager.create` reads the
    /// file; pir additionally accepts the settings object as a per-scope
    /// override).
    ///
    /// Precedence, lowest to highest:
    ///
    /// 1. the [`pir_keymap::KEYMAP_DEFINITIONS`] registry defaults;
    /// 2. every action named in `keybindings.json` (the file loader has
    ///    already migrated legacy names and dropped invalid chords);
    /// 3. the `settings.json` `keybindings` object.
    ///
    /// Settings win over the file because they are the more specific (project
    /// or user settings) scope in pir's configuration model; upstream only
    /// has the file, so a pi user's file reproduces upstream behavior
    /// exactly.
    pub fn from_settings_and_file(
        settings: Option<&serde_json::Value>,
        file: Option<&pir_core::config::keybindings::LoadedKeybindings>,
    ) -> Result<Self, String> {
        if let Some(settings) = settings {
            if !settings.is_object() && !settings.is_null() {
                return Err(format!(
                    "keybindings must be an object, got {}",
                    type_name_of(settings)
                ));
            }
        }
        // Build the file layer through the same parser (it migrates legacy
        // names and keeps explicit empty lists; unknown ids are retained so
        // the resolver can diagnose them), then overlay the settings layer.
        // Overlaying — instead of merging the raw objects — keeps the
        // documented precedence: a settings entry wins for its ACTION even
        // when the file spelled the canonical id and the settings entry used
        // the legacy camelCase name.
        let file_value = file.map(|file| {
            let mut object = serde_json::Map::new();
            for (name, chords) in &file.bindings {
                let value = if chords.len() == 1 {
                    serde_json::Value::String(chords[0].clone())
                } else {
                    serde_json::Value::Array(
                        chords
                            .iter()
                            .map(|chord| serde_json::Value::String(chord.clone()))
                            .collect(),
                    )
                };
                object.insert(name.clone(), value);
            }
            serde_json::Value::Object(object)
        });
        let mut bindings = match file_value.as_ref() {
            Some(value) => Self::from_settings(Some(value))?,
            None => Self::new(),
        };
        if let Some(settings) = settings.filter(|value| !value.is_null()) {
            let overrides = Self::from_settings(Some(settings))?;
            bindings.apply_layer(&overrides);
        }
        Ok(bindings)
    }

    /// Overlay one resolved layer on this one. Both layers are already
    /// canonicalized, so a newer layer's entry simply replaces the older one
    /// for the same id — including an explicit `[]` unbind.
    fn apply_layer(&mut self, layer: &Self) {
        for (id, entry) in &layer.user {
            self.user.insert(id.clone(), entry.clone());
        }
        self.load_diagnostics
            .extend(layer.load_diagnostics.iter().cloned());
        self.snapshot = self.build_snapshot();
    }

    /// Does `key` trigger `action`?
    pub fn matches(&self, action: TuiAction, key: &KeyEvent) -> bool {
        let Some(chord) = event_chord(key) else {
            return false;
        };
        self.snapshot.lookup_scope(action.scope(), chord) == Some(action.binding_id())
    }

    /// The resolved chords for one registered id (either namespace). The
    /// snapshot is the single source: defaults, platform variants, user
    /// overrides, explicit unbinds and plugin ids all resolve there.
    pub fn keys_for_id(&self, id: &str) -> Option<Vec<KeyCombo>> {
        let binding = self.snapshot.binding(id)?;
        Some(binding.chords.iter().map(combo_from_chord).collect())
    }

    /// The settings override for one `tui.altScreen.*` viewport id, if the
    /// settings value named it (W11-C). `None` means "no override".
    pub fn alt_id_combos(&self, id: &str) -> Option<Vec<KeyCombo>> {
        let entry = self.user.get(id)?;
        Some(match entry {
            pir_keymap::UserEntry::Unbound => Vec::new(),
            pir_keymap::UserEntry::Chords(chords) => chords.iter().map(combo_from_chord).collect(),
        })
    }

    /// Does `key` match one registered id? (`None`-safe: unknown ids never
    /// match. The id's declared scope supplies the lookup chain.)
    pub fn matches_id(&self, id: &str, key: &KeyEvent) -> bool {
        let Some(definition) = pir_keymap::definition_by_id(id) else {
            return false;
        };
        let Some(chord) = event_chord(key) else {
            return false;
        };
        // Multi-scope ids (`app.models.save` is valid in both the model and
        // scoped-models selectors) must match in every declared scope.
        definition
            .scopes
            .iter()
            .any(|scope| self.snapshot.lookup_scope(*scope, chord) == Some(id))
    }

    /// Does the settings value install an EXPLICIT override for `id`? `false`
    /// for ids no override names.
    pub fn has_id_override(&self, id: &str) -> bool {
        self.user.contains_key(id)
    }

    /// The resolved chords for one `app.*` id (same snapshot lookup).
    pub fn keys_for_app_id(&self, id: &str) -> Option<Vec<KeyCombo>> {
        self.keys_for_id(id)
    }

    /// Does `key` match one `app.*` id? (`None`-safe.)
    pub fn matches_app_id(&self, id: &str, key: &KeyEvent) -> bool {
        self.matches_id(id, key)
    }

    /// Resolve one key press to the binding id that WINS in `scopes`
    /// (innermost scope first), or `None` when no scope in the chain binds it.
    ///
    /// This is the dispatch primitive: every key handler builds the active
    /// surface's chain ([`KeyContext::scope_chain`] or a `KeyScope::chain`)
    /// and matches on the returned id, so one chord can mean different things
    /// per focused component without any global chord table.
    pub fn lookup_chain(&self, scopes: &[pir_keymap::KeyScope], key: &KeyEvent) -> Option<&str> {
        let chord = event_chord(key)?;
        self.snapshot.lookup(scopes, chord)
    }

    /// [`Self::lookup_chain`] over one scope's implicit chain
    /// ([`pir_keymap::KeyScope::chain`]).
    pub fn lookup(&self, scope: pir_keymap::KeyScope, key: &KeyEvent) -> Option<&str> {
        self.lookup_chain(scope.chain(), key)
    }

    /// The focused-list action one key press maps to in `scopes`, resolved
    /// from the `tui.select.*` ids (`up`/`down`/`pageUp`/`pageDown`/
    /// `confirm`/`cancel`).
    ///
    /// `None` means the key is not a list action for the focused surface —
    /// including an id the user REBOUND away from its upstream default: an
    /// override replaces the default chords (upstream `rebuild`), so a
    /// rebound `tui.select.confirm` really stops Enter from confirming.
    pub fn select_action(
        &self,
        scopes: &[pir_keymap::KeyScope],
        key: &KeyEvent,
    ) -> Option<SelectKey> {
        SelectKey::from_id(self.lookup_chain(scopes, key)?)
    }

    /// The display text for one `app.*` id's first binding (the startup
    /// header / `/hotkeys` labels; empty when unregistered or unbound).
    pub fn app_id_display(&self, id: &str) -> String {
        self.keys_for_app_id(id)
            .and_then(|combos| combos.first().map(super::terminal::combo_text))
            .unwrap_or_default()
    }

    /// The startup-header key text for one hint id. Resolves through the same
    /// snapshot every other lookup uses, so a header hint can never disagree
    /// with the key that actually dispatches.
    pub fn hint_key_text(&self, id: &str) -> String {
        self.key_text_for(id)
    }

    /// The resolved display text for ONE keybinding id, in either namespace:
    /// registered `tui.*` ids resolve through [`Self::keys_for_id`], `app.*`
    /// ids (and the `tui.altScreen.*` family) through
    /// [`Self::keys_for_app_id`]. Multiple chords join with `/`; an unbound or
    /// unknown id yields the empty string. This is the single lookup behind
    /// the extension-facing `keyText`/`keyHint` injected into render contexts
    /// (upstream #11630 `KeybindingHints`).
    pub fn key_text_for(&self, id: &str) -> String {
        self.keys_for_id(id)
            .or_else(|| self.keys_for_app_id(id))
            .map(|combos| {
                combos
                    .iter()
                    .map(super::terminal::combo_text)
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default()
    }

    /// The resolved key text for every id the host knows, keyed by binding id
    /// (`{ "app.tools.expand": "ctrl+o", "tui.select.confirm": "enter", ... }`).
    ///
    /// The TUI pushes this map into the extension runtime
    /// (`ExtensionHandle::update_keybinding_hints`) so renderers can format
    /// hints from the HOST's settings overrides instead of a static table —
    /// matching upstream #11630, where `keyText`/`keyHint` are passed into
    /// `ToolRenderContext` / `MessageRenderOptions` / `EntryRenderOptions`.
    pub fn keybinding_hints_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        // The snapshot is the one id set: every builtin (including the ids
        // the old hint tables omitted) plus any plugin contributions, with
        // the user's effective chords.
        for id in self.snapshot.bindings.keys() {
            map.insert(id.clone(), serde_json::Value::String(self.key_text_for(id)));
        }
        serde_json::Value::Object(map)
    }
}

/// Default chords for the startup-header hint ids and the `app.*` ids that
/// pir's config registry does not register (upstream `APP_KEYBINDINGS`,
/// `core/keybindings.ts:26-171`):
/// `app.interrupt`/`clear`/`exit`/`suspend`, the thinking-cycle/toggle/save
/// ids, the model cycle/select ids, `app.tools.expand`, the message
/// follow-up/dequeue/copy ids, `app.clipboard.pasteImage`, the tree label/fold
/// ids and the whole `app.session.*` family (new/tree/fork/resume, the
/// session-selector toggles and the session mutation ids). Windows/WSL
/// variants resolve at call time (keybindings.ts:29-32, 45-48, 67-78):
/// follow-up `ctrl+q`, dequeue `alt+q`, paste `alt+v`+`ctrl+v`, model
/// backward `alt+p`;
/// `app.suspend` keeps an EMPTY default on native win32 (its hint renders
/// with an empty key text).
///
/// The four `app.session.new/tree/fork/resume` ids keep upstream's EMPTY
/// default (keybindings.ts:79-82): they are gesture-free until the user binds
/// them in `keybindings.json` / settings, but the ids resolve and the override
/// is live.
///
/// The `cfg!(windows)` gate on `app.suspend` mirrors upstream's
/// `process.platform === "win32"` (NOT `useWindowsKeybindings()`): a WSL host
/// keeps `ctrl+z` (core/keybindings.ts:29-32).
pub fn hint_default_keys(id: &str) -> Option<Vec<String>> {
    hint_default_keys_for(
        id,
        pir_core::config::keybindings::KeybindingPlatform::host(),
    )
}

/// [`hint_default_keys`] with the platform predicates supplied explicitly
/// (tests pin the win32 / WSL / other rows on any host).
pub fn hint_default_keys_for(
    id: &str,
    platform: pir_core::config::keybindings::KeybindingPlatform,
) -> Option<Vec<String>> {
    // The unified registry is the only default table: the old hand-written
    // match drifted (model-backward, thinking-cycle, tools.output, dequeue).
    let definition = pir_keymap::definition_by_id(id)?;
    let key_platform = pir_keymap::KeyPlatform {
        native_windows: platform.native_windows,
        windows_keybindings: platform.windows_keybindings,
        darwin: false,
    };
    let mut keys = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for key in definition.default_keys.resolve(key_platform) {
        let Some(chord) = pir_keymap::parse_chord(key).ok() else {
            continue;
        };
        // Display one spelling per physical chord: `shift+tab` and `backtab`
        // are the same key.
        if seen.insert(chord.normalized()) {
            keys.push((*key).to_string());
        }
    }
    Some(keys)
}

fn type_name_of(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}
