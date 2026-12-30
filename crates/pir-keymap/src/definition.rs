//! Binding definitions and their scopes.

/// The host platform predicates the default table branches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPlatform {
    /// `process.platform === "win32"`.
    pub native_windows: bool,
    /// Upstream `useWindowsKeybindings()`: win32 or WSL on Linux.
    pub windows_keybindings: bool,
    pub darwin: bool,
}

impl KeyPlatform {
    pub fn host() -> Self {
        Self {
            native_windows: cfg!(windows),
            windows_keybindings: cfg!(windows)
                || std::env::var_os("WSL_DISTRO_NAME").is_some()
                || std::env::var_os("WSL_INTEROP").is_some(),
            darwin: cfg!(target_os = "macos"),
        }
    }
}

/// Where a binding may fire. A lookup walks the active scope's chain from the
/// innermost scope outward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyScope {
    Global,
    Editor,
    Autocomplete,
    Dialog,
    Overlay,
    Settings,
    SessionPicker,
    Pager,
    ModelSelector,
    ScopedModels,
    ThinkingSelector,
    Tree,
    AltScreen,
    Search,
    Prompt,
}

impl KeyScope {
    /// The scope chain, innermost first.
    pub fn chain(self) -> &'static [KeyScope] {
        match self {
            Self::Global => &[Self::Global],
            Self::Editor => &[Self::Editor, Self::Global],
            Self::Autocomplete => &[
                Self::Autocomplete,
                Self::Overlay,
                Self::Editor,
                Self::Global,
            ],
            Self::Dialog => &[Self::Dialog, Self::Overlay, Self::Editor, Self::Global],
            Self::Overlay => &[Self::Overlay, Self::Global],
            Self::Settings => &[Self::Settings, Self::Overlay, Self::Global],
            Self::SessionPicker => &[Self::SessionPicker, Self::Overlay, Self::Global],
            Self::Pager => &[Self::Pager, Self::Overlay, Self::Global],
            Self::ModelSelector => &[Self::ModelSelector, Self::Overlay, Self::Global],
            Self::ScopedModels => &[Self::ScopedModels, Self::Overlay, Self::Global],
            Self::ThinkingSelector => &[Self::ThinkingSelector, Self::Overlay, Self::Global],
            Self::Tree => &[Self::Tree, Self::Overlay, Self::Global],
            Self::AltScreen => &[Self::AltScreen, Self::Global],
            Self::Search => &[Self::Search, Self::AltScreen, Self::Global],
            Self::Prompt => &[Self::Prompt, Self::Dialog, Self::Overlay, Self::Global],
        }
    }
}

/// How a binding's default chords resolve.
#[derive(Debug, Clone, Copy)]
pub enum DefaultKeys {
    Fixed(&'static [&'static str]),
    Platform(fn(KeyPlatform) -> &'static [&'static str]),
}

impl DefaultKeys {
    pub fn resolve(self, platform: KeyPlatform) -> &'static [&'static str] {
        match self {
            Self::Fixed(keys) => keys,
            Self::Platform(resolve) => resolve(platform),
        }
    }
}

/// What owns a binding. Plugin contributions are added at resolve time; this
/// enum is for static definitions (builtin behavior or display-only rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    /// A built-in action the TUI dispatches.
    Builtin,
    /// Resolves and displays, but has no handler in this build (kept explicit
    /// so a dead binding is a documented state, never an accident).
    DisplayOnly,
}

/// One registered binding.
#[derive(Debug, Clone, Copy)]
pub struct BindingDef {
    pub id: &'static str,
    /// Every scope this binding is eligible in. Most have one; the generic
    /// selection ids serve overlays, dialogs and autocomplete.
    pub scopes: &'static [KeyScope],
    pub default_keys: DefaultKeys,
    pub description: &'static str,
    pub kind: BindingKind,
}
