//! The one binding registry.
//!
//! Every id pir accepts is defined here exactly once: scope(s), default chords
//! (fixed or platform-dependent), description and whether the TUI owns a
//! handler. The old `TuiAction`, `TUI_KEYBINDING_DEFINITIONS`,
//! `default_keybinding_definitions`, `hint_default_keys` and
//! `ALT_SCREEN_KEYBINDINGS` tables collapse into this list.

use crate::definition::{BindingDef, BindingKind, DefaultKeys, KeyPlatform, KeyScope};

const GLOBAL: &[KeyScope] = &[KeyScope::Global];
const EDITOR: &[KeyScope] = &[KeyScope::Editor];
const OVERLAY: &[KeyScope] = &[KeyScope::Overlay];
const SESSION: &[KeyScope] = &[KeyScope::SessionPicker];
const MODEL_SELECTOR: &[KeyScope] = &[KeyScope::ModelSelector];
const SCOPED_MODELS: &[KeyScope] = &[KeyScope::ScopedModels];
const THINKING_SELECTOR: &[KeyScope] = &[KeyScope::ThinkingSelector];
const TREE: &[KeyScope] = &[KeyScope::Tree];
const ALT: &[KeyScope] = &[KeyScope::AltScreen];
const SEARCH: &[KeyScope] = &[KeyScope::Search];
const AUTOCOMPLETE: &[KeyScope] = &[KeyScope::Autocomplete];

macro_rules! fixed {
    ($id:literal, $scopes:expr, $keys:expr, $desc:literal) => {
        BindingDef {
            id: $id,
            scopes: $scopes,
            default_keys: DefaultKeys::Fixed($keys),
            description: $desc,
            kind: BindingKind::Builtin,
        }
    };
}

macro_rules! platform {
    ($id:literal, $scopes:expr, $resolve:expr, $desc:literal) => {
        BindingDef {
            id: $id,
            scopes: $scopes,
            default_keys: DefaultKeys::Platform($resolve),
            description: $desc,
            kind: BindingKind::Builtin,
        }
    };
}

macro_rules! display {
    ($id:literal, $scopes:expr, $keys:expr, $desc:literal) => {
        BindingDef {
            id: $id,
            scopes: $scopes,
            default_keys: DefaultKeys::Fixed($keys),
            description: $desc,
            kind: BindingKind::DisplayOnly,
        }
    };
}

/// The whole registry. Keep ids stable: they are the user's configuration
/// keys and the dispatch contract.
pub static KEYMAP_DEFINITIONS: &[BindingDef] = &[
    // Editor input / selection ------------------------------------------------
    fixed!("tui.input.submit", EDITOR, &["enter"], "Submit input"),
    fixed!(
        "tui.input.newLine",
        EDITOR,
        &["shift+enter", "ctrl+j"],
        "Insert newline"
    ),
    fixed!("tui.input.tab", EDITOR, &["tab"], "Tab / autocomplete"),
    fixed!(
        "tui.autocomplete.close",
        AUTOCOMPLETE,
        &["esc"],
        "Close the autocomplete popup"
    ),
    fixed!("tui.select.up", OVERLAY, &["up"], "Move selection up"),
    fixed!("tui.select.down", OVERLAY, &["down"], "Move selection down"),
    fixed!(
        "tui.select.pageUp",
        OVERLAY,
        &["pageup"],
        "Selection page up"
    ),
    fixed!(
        "tui.select.pageDown",
        OVERLAY,
        &["pagedown"],
        "Selection page down"
    ),
    fixed!(
        "tui.select.confirm",
        OVERLAY,
        &["enter"],
        "Confirm selection"
    ),
    fixed!(
        "tui.select.cancel",
        OVERLAY,
        &["escape", "ctrl+c"],
        "Cancel selection"
    ),
    // Editor navigation --------------------------------------------------------
    fixed!("tui.editor.cursorUp", EDITOR, &["up"], "Move cursor up"),
    fixed!(
        "tui.editor.cursorDown",
        EDITOR,
        &["down"],
        "Move cursor down"
    ),
    fixed!(
        "tui.editor.historyPrevious",
        EDITOR,
        &["alt+up"],
        "Select previous prompt history entry"
    ),
    fixed!(
        "tui.editor.historyNext",
        EDITOR,
        &["alt+down"],
        "Select next prompt history entry"
    ),
    fixed!(
        "tui.editor.cursorLeft",
        EDITOR,
        &["left", "ctrl+b"],
        "Move cursor left"
    ),
    fixed!(
        "tui.editor.cursorRight",
        EDITOR,
        &["right", "ctrl+f"],
        "Move cursor right"
    ),
    fixed!(
        "tui.editor.cursorWordLeft",
        EDITOR,
        &["alt+left", "ctrl+left", "alt+b"],
        "Move cursor word left"
    ),
    fixed!(
        "tui.editor.cursorWordRight",
        EDITOR,
        &["alt+right", "ctrl+right", "alt+f"],
        "Move cursor word right"
    ),
    fixed!(
        "tui.editor.cursorLineStart",
        EDITOR,
        &["home", "ctrl+a"],
        "Move to line start"
    ),
    fixed!(
        "tui.editor.cursorLineEnd",
        EDITOR,
        &["end", "ctrl+e"],
        "Move to line end"
    ),
    fixed!(
        "tui.editor.jumpForward",
        EDITOR,
        &["ctrl+]"],
        "Jump forward to character"
    ),
    fixed!(
        "tui.editor.jumpBackward",
        EDITOR,
        &["ctrl+alt+]"],
        "Jump backward to character"
    ),
    fixed!(
        "tui.editor.deleteCharBackward",
        EDITOR,
        &["backspace", "shift+backspace"],
        "Delete character backward"
    ),
    fixed!(
        "tui.editor.deleteCharForward",
        EDITOR,
        &["delete", "shift+delete"],
        "Delete character forward"
    ),
    fixed!(
        "tui.editor.deleteWordBackward",
        EDITOR,
        &["ctrl+w", "alt+backspace"],
        "Delete word backward"
    ),
    fixed!(
        "tui.editor.deleteWordForward",
        EDITOR,
        &["alt+d", "alt+delete"],
        "Delete word forward"
    ),
    fixed!(
        "tui.editor.deleteToLineStart",
        EDITOR,
        &["ctrl+u"],
        "Delete to line start"
    ),
    fixed!(
        "tui.editor.deleteToLineEnd",
        EDITOR,
        &["ctrl+k"],
        "Delete to line end"
    ),
    fixed!("tui.editor.yank", EDITOR, &["ctrl+y"], "Yank"),
    fixed!("tui.editor.yankPop", EDITOR, &["alt+y"], "Yank pop"),
    platform!("tui.editor.undo", EDITOR, undo_keys, "Undo"),
    fixed!(
        "tui.editor.pageUp",
        EDITOR,
        &["pageup", "ctrl+pageup"],
        "Page up"
    ),
    fixed!(
        "tui.editor.pageDown",
        EDITOR,
        &["pagedown", "ctrl+pagedown"],
        "Page down"
    ),
    // App-level editor actions ------------------------------------------------
    fixed!(
        "app.interrupt",
        GLOBAL,
        &["esc"],
        "Interrupt the current run"
    ),
    fixed!(
        "app.clear",
        GLOBAL,
        &["ctrl+c"],
        "Clear / start a new session"
    ),
    fixed!("app.exit", GLOBAL, &["ctrl+d"], "Exit pir"),
    platform!("app.suspend", GLOBAL, suspend_keys, "Suspend pir"),
    fixed!(
        "app.thinking.cycle",
        GLOBAL,
        &["shift+tab", "backtab"],
        "Cycle the thinking level"
    ),
    fixed!(
        "app.thinking.toggle",
        GLOBAL,
        &["ctrl+t"],
        "Toggle thinking display"
    ),
    fixed!(
        "app.thinking.select",
        GLOBAL,
        &["ctrl+shift+p"],
        "Open the thinking-level selector"
    ),
    fixed!(
        "app.thinking.save",
        THINKING_SELECTOR,
        &["ctrl+s"],
        "Save thinking level"
    ),
    fixed!(
        "app.model.cycleForward",
        GLOBAL,
        &["ctrl+p"],
        "Cycle to the next model"
    ),
    platform!(
        "app.model.cycleBackward",
        GLOBAL,
        cycle_backward_keys,
        "Cycle to the previous model"
    ),
    fixed!(
        "app.model.select",
        GLOBAL,
        &["ctrl+l"],
        "Select model (opens selector UI)"
    ),
    fixed!(
        "app.tools.expand",
        GLOBAL,
        &["ctrl+o"],
        "Expand tool output"
    ),
    fixed!(
        "app.tools.output",
        GLOBAL,
        &["alt+o", "ctrl+shift+o"],
        "Page the last finished tool output"
    ),
    platform!(
        "app.message.followUp",
        GLOBAL,
        follow_up_keys,
        "Queue the input as a follow-up"
    ),
    platform!(
        "app.message.dequeue",
        GLOBAL,
        dequeue_keys,
        "Restore queued messages"
    ),
    fixed!(
        "app.message.copy",
        GLOBAL,
        &["ctrl+x"],
        "Copy last assistant message"
    ),
    platform!(
        "app.clipboard.pasteImage",
        GLOBAL,
        paste_keys,
        "Paste image from the clipboard"
    ),
    fixed!(
        "app.editor.external",
        GLOBAL,
        &["ctrl+g"],
        "Open the external editor"
    ),
    fixed!(
        "app.view.agentCycle",
        GLOBAL,
        &["ctrl+shift+s"],
        "Cycle the transcript between the main agent and subagents"
    ),
    // Sessions -----------------------------------------------------------------
    fixed!("app.session.new", GLOBAL, &[], "Start a new session"),
    fixed!("app.session.tree", GLOBAL, &[], "Open the session tree"),
    fixed!("app.session.fork", GLOBAL, &[], "Fork from a message"),
    fixed!("app.session.resume", GLOBAL, &[], "Resume another session"),
    fixed!(
        "app.session.nextTab",
        GLOBAL,
        &["ctrl+tab"],
        "Next session tab"
    ),
    fixed!(
        "app.session.prevTab",
        GLOBAL,
        &["ctrl+shift+tab"],
        "Previous session tab"
    ),
    fixed!(
        "app.session.toggleNamedFilter",
        SESSION,
        &["ctrl+n"],
        "Toggle the named-session filter"
    ),
    fixed!(
        "app.session.togglePath",
        SESSION,
        &["ctrl+p"],
        "Toggle the session path column"
    ),
    fixed!(
        "app.session.toggleSort",
        SESSION,
        &["ctrl+s"],
        "Toggle session sort order"
    ),
    fixed!("app.session.rename", SESSION, &["ctrl+r"], "Rename session"),
    fixed!("app.session.delete", SESSION, &["ctrl+d"], "Delete session"),
    fixed!(
        "app.session.deleteNoninvasive",
        SESSION,
        &["ctrl+backspace"],
        "Delete session without confirmation"
    ),
    // Model selector / scoped models ------------------------------------------
    fixed!(
        "app.models.save",
        &[KeyScope::ModelSelector, KeyScope::ScopedModels],
        &["ctrl+s"],
        "Save model selection"
    ),
    fixed!(
        "app.models.enableAll",
        SCOPED_MODELS,
        &["ctrl+a"],
        "Enable all models"
    ),
    fixed!(
        "app.models.clearAll",
        SCOPED_MODELS,
        &["ctrl+x"],
        "Clear all models"
    ),
    fixed!(
        "app.models.toggleProvider",
        SCOPED_MODELS,
        &["ctrl+p"],
        "Toggle all models for a provider"
    ),
    fixed!(
        "app.models.reorderUp",
        MODEL_SELECTOR,
        &["alt+up"],
        "Move model up in order"
    ),
    fixed!(
        "app.models.reorderDown",
        MODEL_SELECTOR,
        &["alt+down"],
        "Move model down in order"
    ),
    // Tree ---------------------------------------------------------------------
    fixed!("app.tree.editLabel", TREE, &["shift+l"], "Edit tree label"),
    fixed!(
        "app.tree.toggleLabelTimestamp",
        TREE,
        &["shift+t"],
        "Toggle tree label timestamps"
    ),
    fixed!(
        "app.tree.foldOrUp",
        TREE,
        &["ctrl+left", "alt+left"],
        "Fold tree branch or move up"
    ),
    fixed!(
        "app.tree.unfoldOrDown",
        TREE,
        &["ctrl+right", "alt+right"],
        "Unfold tree branch or move down"
    ),
    fixed!(
        "app.tree.filter.default",
        TREE,
        &["ctrl+d"],
        "Tree filter: default view"
    ),
    fixed!(
        "app.tree.filter.noTools",
        TREE,
        &["ctrl+t"],
        "Tree filter: hide tool results"
    ),
    fixed!(
        "app.tree.filter.userOnly",
        TREE,
        &["ctrl+u"],
        "Tree filter: user messages only"
    ),
    fixed!(
        "app.tree.filter.labeledOnly",
        TREE,
        &["ctrl+l"],
        "Tree filter: labeled entries only"
    ),
    fixed!(
        "app.tree.filter.all",
        TREE,
        &["ctrl+a"],
        "Tree filter: show all entries"
    ),
    fixed!(
        "app.tree.filter.cycleForward",
        TREE,
        &["ctrl+o"],
        "Tree filter: cycle forward"
    ),
    fixed!(
        "app.tree.filter.cycleBackward",
        TREE,
        &["shift+ctrl+o"],
        "Tree filter: cycle backward"
    ),
    // Alt-screen viewport ------------------------------------------------------
    fixed!(
        "tui.altScreen.pageUp",
        ALT,
        &["pageup"],
        "Fullscreen page up"
    ),
    fixed!(
        "tui.altScreen.pageDown",
        ALT,
        &["pagedown"],
        "Fullscreen page down"
    ),
    fixed!(
        "tui.altScreen.halfPageUp",
        ALT,
        &[],
        "Fullscreen half page up"
    ),
    fixed!(
        "tui.altScreen.halfPageDown",
        ALT,
        &[],
        "Fullscreen half page down"
    ),
    fixed!("tui.altScreen.lineUp", ALT, &[], "Fullscreen line up"),
    fixed!("tui.altScreen.lineDown", ALT, &[], "Fullscreen line down"),
    platform!(
        "tui.altScreen.previousPrompt",
        ALT,
        alt_previous_prompt_keys,
        "Jump to the previous semantic prompt"
    ),
    platform!(
        "tui.altScreen.nextPrompt",
        ALT,
        alt_next_prompt_keys,
        "Jump to the next semantic prompt"
    ),
    platform!(
        "tui.altScreen.search",
        ALT,
        alt_search_keys,
        "Search the primary scroll view"
    ),
    fixed!(
        "tui.altScreen.searchNext",
        SEARCH,
        &["enter", "ctrl+g"],
        "Next search match"
    ),
    fixed!(
        "tui.altScreen.searchPrevious",
        SEARCH,
        &["shift+enter", "ctrl+shift+g"],
        "Previous search match"
    ),
    fixed!(
        "tui.altScreen.searchClose",
        SEARCH,
        &["escape"],
        "Close the search box"
    ),
    fixed!(
        "tui.altScreen.top",
        ALT,
        &["ctrl+home"],
        "Fullscreen jump to top"
    ),
    fixed!(
        "tui.altScreen.bottom",
        ALT,
        &["ctrl+end"],
        "Fullscreen jump to bottom"
    ),
    // Published but unsupported in pir (no editor selection). Kept as an
    // explicit display-only entry so an override is diagnosed instead of
    // silently ignored.
    display!(
        "tui.input.copy",
        EDITOR,
        &["ctrl+c"],
        "Copy editor selection (unsupported in pir)"
    ),
];

/// Find one definition by its canonical id.
pub fn definition_by_id(id: &str) -> Option<&'static BindingDef> {
    KEYMAP_DEFINITIONS
        .iter()
        .find(|definition| definition.id == id)
}

/// Legacy camelCase name -> canonical id. Mirrors the upstream migration table
/// plus pir's own action names.
pub fn legacy_alias(name: &str) -> Option<&'static str> {
    LEGACY_ALIASES
        .iter()
        .find(|(legacy, _)| *legacy == name)
        .map(|(_, id)| *id)
}

pub const LEGACY_ALIASES: &[(&str, &str)] = &[
    ("submit", "tui.input.submit"),
    ("newline", "tui.input.newLine"),
    ("newLine", "tui.input.newLine"),
    ("tab", "tui.input.tab"),
    ("autocompleteAccept", "tui.input.tab"),
    ("autocompleteClose", "tui.autocomplete.close"),
    ("autocompleteUp", "tui.select.up"),
    ("autocompleteDown", "tui.select.down"),
    ("abort", "app.interrupt"),
    ("clear", "app.clear"),
    ("exit", "app.exit"),
    ("suspend", "app.suspend"),
    ("historyPrevious", "tui.editor.historyPrevious"),
    ("historyNext", "tui.editor.historyNext"),
    ("thinkingCycle", "app.thinking.cycle"),
    ("cycleThinkingLevel", "app.thinking.cycle"),
    ("thinkingSelector", "app.thinking.select"),
    ("modelSelector", "app.model.select"),
    ("selectModel", "app.model.select"),
    ("cycleModelForward", "app.model.cycleForward"),
    ("cycleModelBackward", "app.model.cycleBackward"),
    ("toolExpand", "app.tools.expand"),
    ("expandTools", "app.tools.expand"),
    ("toolOutput", "app.tools.output"),
    ("paste", "app.clipboard.pasteImage"),
    ("pasteImage", "app.clipboard.pasteImage"),
    ("followUp", "app.message.followUp"),
    ("messageCopy", "app.message.copy"),
    ("copy", "app.message.copy"),
    ("dequeue", "app.message.dequeue"),
    ("agentViewCycle", "app.view.agentCycle"),
    ("externalEditor", "app.editor.external"),
    ("cursorUp", "tui.editor.cursorUp"),
    ("cursorDown", "tui.editor.cursorDown"),
    ("cursorLeft", "tui.editor.cursorLeft"),
    ("cursorRight", "tui.editor.cursorRight"),
    ("cursorWordLeft", "tui.editor.cursorWordLeft"),
    ("cursorWordRight", "tui.editor.cursorWordRight"),
    ("cursorLineStart", "tui.editor.cursorLineStart"),
    ("cursorLineEnd", "tui.editor.cursorLineEnd"),
    ("jumpForward", "tui.editor.jumpForward"),
    ("jumpBackward", "tui.editor.jumpBackward"),
    ("pageUp", "tui.editor.pageUp"),
    ("pageDown", "tui.editor.pageDown"),
    ("deleteCharBackward", "tui.editor.deleteCharBackward"),
    ("deleteCharForward", "tui.editor.deleteCharForward"),
    ("deleteWordBackward", "tui.editor.deleteWordBackward"),
    ("deleteWordForward", "tui.editor.deleteWordForward"),
    ("deleteToLineStart", "tui.editor.deleteToLineStart"),
    ("deleteToLineEnd", "tui.editor.deleteToLineEnd"),
    ("yank", "tui.editor.yank"),
    ("yankPop", "tui.editor.yankPop"),
    ("undo", "tui.editor.undo"),
    ("selectUp", "tui.select.up"),
    ("selectDown", "tui.select.down"),
    ("selectPageUp", "tui.select.pageUp"),
    ("selectPageDown", "tui.select.pageDown"),
    ("selectConfirm", "tui.select.confirm"),
    ("selectCancel", "tui.select.cancel"),
    ("interrupt", "app.interrupt"),
    ("toggleThinking", "app.thinking.toggle"),
    ("toggleSessionNamedFilter", "app.session.toggleNamedFilter"),
    ("newSession", "app.session.new"),
    ("tree", "app.session.tree"),
    ("fork", "app.session.fork"),
    ("resume", "app.session.resume"),
    ("treeFoldOrUp", "app.tree.foldOrUp"),
    ("treeUnfoldOrDown", "app.tree.unfoldOrDown"),
    ("treeEditLabel", "app.tree.editLabel"),
    ("treeToggleLabelTimestamp", "app.tree.toggleLabelTimestamp"),
    ("toggleSessionPath", "app.session.togglePath"),
    ("toggleSessionSort", "app.session.toggleSort"),
    ("renameSession", "app.session.rename"),
    ("deleteSession", "app.session.delete"),
    ("deleteSessionNoninvasive", "app.session.deleteNoninvasive"),
];

fn undo_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.native_windows {
        &["ctrl+z"]
    } else if platform.windows_keybindings {
        &["alt+z"]
    } else {
        &["ctrl+-"]
    }
}

fn suspend_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.native_windows {
        &[]
    } else {
        &["ctrl+z"]
    }
}

fn cycle_backward_keys(_platform: KeyPlatform) -> &'static [&'static str] {
    // Upstream only uses alt+p on Windows/WSL; the non-Windows
    // `shift+ctrl+p` collided with pir's thinking selector. Keep the one
    // conflict-free spelling everywhere.
    &["alt+p"]
}

fn follow_up_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.windows_keybindings {
        &["ctrl+q"]
    } else {
        &["alt+enter"]
    }
}

fn dequeue_keys(_platform: KeyPlatform) -> &'static [&'static str] {
    // `alt+up` is history in the editor; a single-chord resolver cannot
    // "fall through when the queue is empty", so dequeue gets the one
    // conflict-free spelling everywhere (upstream's Windows value).
    &["alt+q"]
}

fn paste_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.windows_keybindings {
        &["alt+v", "ctrl+v"]
    } else {
        &["ctrl+v"]
    }
}

fn alt_previous_prompt_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.windows_keybindings {
        &["ctrl+up"]
    } else {
        &["ctrl+shift+up", "ctrl+up"]
    }
}

fn alt_next_prompt_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.windows_keybindings {
        &["ctrl+down"]
    } else {
        &["ctrl+shift+down", "ctrl+down"]
    }
}

fn alt_search_keys(platform: KeyPlatform) -> &'static [&'static str] {
    if platform.windows_keybindings {
        &["ctrl+f"]
    } else {
        &["ctrl+shift+f"]
    }
}
