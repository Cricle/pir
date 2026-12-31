//! The ONE shared plugin registry.
//!
//! Both Rust builtin plugins and QuickJS JS extensions register here. The
//! registry applies the upstream conflict semantics
//! (`packages/coding-agent/src/core/resource-loader.ts` +
//! `core/extensions/runner.ts`):
//!
//! - `omitReplacedExtensions`: a `replaceable` plugin is dropped when a
//!   non-replaceable plugin registers the same tool/command/flag name; a
//!   builtin victim produces the upstream warning message.
//! - Tools/flags: first registration per name wins (upstream
//!   `getAllRegisteredTools`/`getFlags` iteration order).
//! - Commands: duplicate names get `name:2`, `name:3`, ... invocation names
//!   (upstream `resolveRegisteredCommands`).
//! - Shortcuts are normalized into [`pir_keymap::Contribution`]s with stable
//!   `plugin:<owner>:<canonical-key>` ids ([`ShortcutSnapshot`]); a binding
//!   whose chord is a builtin default ([`reserved_shortcut_chords`], derived
//!   from [`pir_keymap::KEYMAP_DEFINITIONS`]) is skipped with a diagnostic,
//!   and a cross-plugin duplicate warns and the last registration wins
//!   (upstream `getShortcuts`).
//! - Tool/flag name clashes across plugins are reported as conflict
//!   diagnostics; precedence stays with load order (all plugins stay
//!   loaded).
//!
//! Renderer/markdown-transformer registrations are NOT part of this
//! registry: the JS runtime exports them through its own registry snapshot
//! (`ExtensionHandle::renderer_defs`) and the TUI consumes them there.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use pir_keymap::{Contribution, KeyChord, KeyPlatform, KeyScope};

use super::plugin::{CommandBackend, PluginRegistrations, ShortcutBackend, ToolBackend};
use super::source::PluginInfo;
use crate::extensions::{CommandDef, ShortcutDef, ToolDef};

/// Stable prefix of every plugin/extension shortcut id.
///
/// The full id is `plugin:<owner>:<canonical-key>`; `<owner>` is the plugin's
/// path (for a JS registration the extension's own path), so two extensions
/// that register the same chord never collide in the keymap.
pub const PLUGIN_SHORTCUT_ID_PREFIX: &str = "plugin:";

/// Severity of a load/conflict diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    Error,
    Warning,
}

/// One load/conflict diagnostic (upstream `ResourceDiagnostic`).
#[derive(Debug, Clone)]
pub struct PluginDiagnostic {
    pub kind: DiagnosticKind,
    pub path: String,
    pub message: String,
}

/// A plugin in the unified list with its captured registrations.
pub struct RegisteredPlugin {
    pub info: PluginInfo,
    pub registrations: PluginRegistrations,
    /// Position of this plugin in the INPUT list of the registration pass.
    ///
    /// Two candidates can share one `info.path` (an inline plugin and its
    /// on-disk twin, a duplicated load entry); the path cannot identify which
    /// one survived. The host retains its dispatch list by this index so a
    /// failed twin is not kept merely because its successful sibling shares
    /// the path.
    pub source: usize,
}

/// Keybinding ids a plugin/extension shortcut may never shadow: every id the
/// unified keymap registry ([`pir_keymap::KEYMAP_DEFINITIONS`]) defines.
///
/// This replaces the hand-maintained TUI id list that used to live here
/// (upstream `RESERVED_KEYBINDINGS_FOR_EXTENSION_CONFLICTS`): the reserved set
/// is now derived from the one binding registry, so a new builtin binding is
/// reserved the moment it is registered and the two lists cannot drift.
///
/// Kept as a lazily-built static slice for source compatibility with the
/// former `&'static [&'static str]` constant.
pub static RESERVED_KEYBINDING_IDS: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| {
        pir_keymap::KEYMAP_DEFINITIONS
            .iter()
            .map(|definition| definition.id)
            .collect()
    });

/// [`RESERVED_KEYBINDING_IDS`] as a slice.
pub fn reserved_keybinding_ids() -> &'static [&'static str] {
    &RESERVED_KEYBINDING_IDS
}

/// Resolved builtin default chord → owning builtin id, for the host platform.
///
/// A plugin shortcut that lands on one of these chords is skipped (with a
/// diagnostic): builtin bindings keep their terminal behavior, which upstream
/// expresses as `restrictOverride` on the reserved keybindings. Derived from
/// [`pir_keymap::KEYMAP_DEFINITIONS`] rather than a second hardcoded table.
pub fn reserved_shortcut_chords() -> &'static HashMap<KeyChord, &'static str> {
    static RESERVED: OnceLock<HashMap<KeyChord, &'static str>> = OnceLock::new();
    RESERVED.get_or_init(|| {
        let platform = KeyPlatform::host();
        let mut reserved: HashMap<KeyChord, &'static str> = HashMap::new();
        for definition in pir_keymap::KEYMAP_DEFINITIONS {
            for spec in definition.default_keys.resolve(platform) {
                if let Ok(chord) = pir_keymap::parse_chord(spec) {
                    reserved.entry(chord.normalized()).or_insert(definition.id);
                }
            }
        }
        reserved
    })
}

/// A slash command with its resolved invocation name and backend.
#[derive(Clone)]
pub struct ResolvedCommand {
    pub def: CommandDef,
    /// `name`, or `name:2`/`name:3`... when duplicated (upstream
    /// `invocationName`).
    pub invocation_name: String,
    pub backend: Option<CommandBackend>,
}

/// A keyboard shortcut with its backend.
#[derive(Clone)]
pub struct ResolvedShortcut {
    pub def: ShortcutDef,
    pub backend: Option<ShortcutBackend>,
}

/// Reserved-keybinding map handed to [`PluginRegistry::resolve_shortcuts`]:
/// normalized (lowercase) key combo → the owning builtin keybinding id with
/// its `restrictOverride` flag (upstream `buildBuiltinKeybindings`).
pub type ReservedKeys = BTreeMap<String, (String, bool)>;

/// How one accepted plugin shortcut dispatches.
///
/// Mirrors [`ShortcutBackend`] without the handler closure so the value can
/// travel to a UI thread ([`ShortcutSnapshot`]) and be compared/cloned freely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutBackendKind {
    /// A native Rust handler: the host runs it with the native call timeout.
    Rust,
    /// A JS handler: the host forwards the registered key to the runtime.
    Js,
}

impl ShortcutBackendKind {
    /// The backend kind of one registration (`None` is the JS adapter's
    /// registration shape, exactly like [`ShortcutBackend`]).
    pub fn of(backend: Option<&ShortcutBackend>) -> Self {
        match backend {
            Some(ShortcutBackend::Rust(_)) => Self::Rust,
            Some(ShortcutBackend::Js) | None => Self::Js,
        }
    }
}

/// One accepted shortcut registration after keymap normalization.
///
/// The id is stable (`plugin:<owner>:<canonical-key>`) and is what a UI
/// dispatches with; `registered_key` is the raw combo the runtime registered,
/// which is what the JS side looks up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutBinding {
    /// `plugin:<owner>:<canonical-key>`.
    pub id: String,
    /// Canonical chord text (`ctrl+shift+k`, `esc`, …).
    pub key: String,
    /// The combo string exactly as registered (JS lookups use this).
    pub registered_key: String,
    pub description: Option<String>,
    /// The plugin path, or the extension's own path for a JS registration.
    pub owner: String,
    pub backend: ShortcutBackendKind,
}

/// Generation-tagged, fully normalized shortcut set a host publishes.
///
/// `contributions` are ready for
/// [`KeymapSnapshot`](pir_keymap::KeymapSnapshot) resolution (the TUI layers
/// them over its user/`keybindings.json` layers); `bindings` is the id →
/// backend side map a UI dispatches with; `diagnostics` carries the parse,
/// reserved-collision and duplicate warnings this pass produced.
#[derive(Debug, Clone, Default)]
pub struct ShortcutSnapshot {
    /// The host's registry generation this snapshot was derived from. A
    /// consumer drops any snapshot whose generation is not newer than the one
    /// it already applied.
    pub generation: u64,
    pub contributions: Vec<Contribution>,
    pub bindings: Vec<ShortcutBinding>,
    pub diagnostics: Vec<PluginDiagnostic>,
}

impl ShortcutSnapshot {
    /// The binding for one keymap id.
    pub fn binding(&self, id: &str) -> Option<&ShortcutBinding> {
        self.bindings.iter().find(|binding| binding.id == id)
    }
}

/// The unified registry over the ordered plugin list.
pub struct PluginRegistry {
    plugins: Vec<RegisteredPlugin>,
    diagnostics: Vec<PluginDiagnostic>,
    /// First-wins tool resolution, computed on first use and retained for the
    /// life of this immutable registry snapshot. Lazy so a registry rebuild
    /// (which also runs at startup and on every JS/MCP definition change)
    /// does not pay for a resolution no consumer may request; once requested,
    /// [`Self::resolved_tools`] / [`Self::tool_backend`] are allocation-light
    /// instead of rebuilding a name set / scanning every registration.
    tools: OnceLock<ToolResolution>,
    /// Command resolution (`name:2` invocation dedup), likewise computed on
    /// first use. Each entry points at its registration and carries the
    /// derived invocation name; [`Self::resolved_commands`] materializes the
    /// owned [`ResolvedCommand`]s with the same clones the old algorithm
    /// performed, without re-running the `BTreeMap`/`format!` pass per call
    /// (the TUI reads this on every command-list refresh).
    resolved_commands: OnceLock<Vec<ResolvedCommandEntry>>,
    /// Keymap-normalized shortcut resolution ([`Self::shortcut_snapshot`] /
    /// [`Self::shortcut_by_id`]): stable ids, backends and the parse/reserved/
    /// duplicate diagnostics, computed once per registry snapshot.
    shortcuts: OnceLock<ShortcutResolution>,
}

/// First-wins tool positions in dispatch order, plus the name → position map
/// the hot backend lookup uses.
struct ToolResolution {
    resolved: Vec<(usize, usize)>,
    by_name: HashMap<String, (usize, usize)>,
}

/// One resolved command registration: the source position plus the derived
/// invocation name. Kept as indices so the registry does not duplicate every
/// [`CommandDef`]/backend pair in long-lived memory.
struct ResolvedCommandEntry {
    plugin: usize,
    command: usize,
    invocation_name: String,
}

impl PluginRegistry {
    /// Build the registry from candidates in dispatch order, applying the
    /// upstream omission + conflict rules. `initial` diagnostics (load
    /// errors such as unknown `builtin:` names) are carried through.
    pub fn build(candidates: Vec<RegisteredPlugin>, initial: Vec<PluginDiagnostic>) -> Self {
        let mut diagnostics: Vec<PluginDiagnostic> = initial;
        let plugins = omit_replaced(candidates, &mut diagnostics);
        detect_conflicts(&plugins, &mut diagnostics);
        Self {
            plugins,
            diagnostics,
            tools: OnceLock::new(),
            resolved_commands: OnceLock::new(),
            shortcuts: OnceLock::new(),
        }
    }

    /// The ordered plugin list after omission (dispatch order).
    pub fn plugins(&self) -> &[RegisteredPlugin] {
        &self.plugins
    }

    /// Source indices (into the registration pass's input list) of the
    /// plugins that survived omission. The host builds its native dispatch
    /// snapshot from exactly this set.
    pub fn survivor_sources(&self) -> Vec<usize> {
        self.plugins.iter().map(|plugin| plugin.source).collect()
    }

    /// Omission + conflict diagnostics.
    pub fn diagnostics(&self) -> &[PluginDiagnostic] {
        &self.diagnostics
    }

    /// First-wins tools across the ordered plugin list.
    pub fn resolved_tools(&self) -> Vec<&(ToolDef, ToolBackend)> {
        // The first-wins resolution is computed once per registry snapshot
        // (first call) with borrowed keys; this only materializes the
        // reference list the signature promises.
        self.tool_resolution()
            .resolved
            .iter()
            .map(|(plugin, tool)| &self.plugins[*plugin].registrations.tools[*tool])
            .collect()
    }

    /// The first-registered backend for `name`, or `None`.
    ///
    /// The hot lookup behind [`crate::plugins::PluginHost::call_tool_with_context`]:
    /// exactly the `resolved_tools().into_iter().find(...)` answer (first
    /// registration wins), served from the name index with no scan, `Vec`, or
    /// `ToolDef` clone.
    pub fn tool_backend(&self, name: &str) -> Option<&ToolBackend> {
        let (plugin, tool) = *self.tool_resolution().by_name.get(name)?;
        Some(&self.plugins[plugin].registrations.tools[tool].1)
    }

    fn tool_resolution(&self) -> &ToolResolution {
        self.tools.get_or_init(|| resolve_tool_index(&self.plugins))
    }

    fn command_entries(&self) -> &[ResolvedCommandEntry] {
        self.resolved_commands
            .get_or_init(|| resolve_command_entries(&self.plugins))
    }

    /// Commands with `name:2`-style invocation dedup (upstream
    /// `resolveRegisteredCommands`).
    ///
    /// The occurrence dedup is computed once per registry snapshot; the
    /// returned records own the same [`CommandDef`]/backend clones the
    /// previous on-demand resolution produced.
    pub fn resolved_commands(&self) -> Vec<ResolvedCommand> {
        self.command_entries()
            .iter()
            .map(|entry| {
                let (def, backend) =
                    &self.plugins[entry.plugin].registrations.commands[entry.command];
                ResolvedCommand {
                    def: def.clone(),
                    invocation_name: entry.invocation_name.clone(),
                    backend: backend.clone(),
                }
            })
            .collect()
    }

    /// The first resolved command matching `name` (invocation or declared),
    /// cloning only that one record. This is the per-dispatch lookup; the
    /// full [`Self::resolved_commands`] list remains the enumeration API.
    pub fn find_command(&self, name: &str) -> Option<ResolvedCommand> {
        let entry = self.command_entries().iter().find(|entry| {
            let (def, _) = &self.plugins[entry.plugin].registrations.commands[entry.command];
            entry.invocation_name == name || def.name == name
        })?;
        let (def, backend) = &self.plugins[entry.plugin].registrations.commands[entry.command];
        Some(ResolvedCommand {
            def: def.clone(),
            invocation_name: entry.invocation_name.clone(),
            backend: backend.clone(),
        })
    }

    /// The shortcut whose normalized key matches `key`, last registration
    /// wins (upstream `getShortcuts` with no reserved-key overrides — the
    /// [`crate::plugins::PluginHost::invoke_shortcut`] call). Borrowed so a
    /// keypress does not clone the whole shortcut set.
    pub fn shortcut(&self, key: &str) -> Option<(&ShortcutDef, Option<&ShortcutBackend>)> {
        let normalized = key.to_lowercase();
        let mut found = None;
        for plugin in &self.plugins {
            for (def, backend) in &plugin.registrations.shortcuts {
                if def.key.to_lowercase() == normalized {
                    found = Some((def, backend.as_ref()));
                }
            }
        }
        found
    }

    /// Rust-backed shortcuts with last-registration-wins semantics, keyed
    /// by the same normalized comparison [`Self::shortcut`] uses.
    ///
    /// Legacy enumeration: a UI should consume [`Self::shortcut_snapshot`]
    /// instead, which normalizes every registration (native AND JS) into
    /// keymap contributions with stable ids.
    pub fn rust_shortcuts(&self) -> Vec<(String, Option<String>)> {
        let mut resolved: std::collections::BTreeMap<String, Option<String>> =
            std::collections::BTreeMap::new();
        for plugin in &self.plugins {
            for (def, backend) in &plugin.registrations.shortcuts {
                if matches!(backend, Some(ShortcutBackend::Rust(_))) {
                    resolved.insert(def.key.to_lowercase(), def.description.clone());
                }
            }
        }
        resolved.into_iter().collect()
    }

    fn shortcut_resolution(&self) -> &ShortcutResolution {
        self.shortcuts
            .get_or_init(|| resolve_shortcut_entries(&self.plugins))
    }

    /// The normalized shortcut set: keymap contributions (native and JS) with
    /// stable `plugin:<owner>:<canonical-key>` ids, the id → backend side map,
    /// and this pass's diagnostics.
    ///
    /// `generation` is stamped by the caller (the host passes its registry
    /// generation) so a UI can drop a stale snapshot.
    pub fn shortcut_snapshot(&self, generation: u64) -> ShortcutSnapshot {
        let resolution = self.shortcut_resolution();
        ShortcutSnapshot {
            generation,
            contributions: resolution
                .entries
                .iter()
                .map(|entry| entry.contribution.clone())
                .collect(),
            bindings: resolution
                .entries
                .iter()
                .map(|entry| entry.binding.clone())
                .collect(),
            diagnostics: resolution.diagnostics.clone(),
        }
    }

    /// The registration behind one normalized shortcut id.
    ///
    /// This is what [`crate::plugins::PluginHost::invoke_shortcut_id`]
    /// dispatches with: the id names exactly one registration, so no
    /// chord-spelling comparison (case, modifier order, aliases) is involved.
    pub fn shortcut_by_id(&self, id: &str) -> Option<(&ShortcutDef, Option<&ShortcutBackend>)> {
        let resolution = self.shortcut_resolution();
        let entry = &resolution.entries[*resolution.by_id.get(id)?];
        let (def, backend) = &self.plugins[entry.plugin].registrations.shortcuts[entry.shortcut];
        Some((def, backend.as_ref()))
    }

    /// Every normalized shortcut binding (the snapshot's side map).
    pub fn shortcut_bindings(&self) -> Vec<ShortcutBinding> {
        self.shortcut_resolution()
            .entries
            .iter()
            .map(|entry| entry.binding.clone())
            .collect()
    }

    /// Parse / reserved-collision / duplicate diagnostics of the shortcut
    /// resolution.
    pub fn shortcut_diagnostics(&self) -> &[PluginDiagnostic] {
        &self.shortcut_resolution().diagnostics
    }

    /// Legacy shortcut conflict resolution (upstream `getShortcuts` shape):
    /// reserved builtin keybindings block extension shortcuts; other conflicts
    /// warn and last-wins.
    ///
    /// Kept for source compatibility with the pre-keymap callers. It is NOT
    /// wired into dispatch any more: the live path is
    /// [`Self::shortcut_snapshot`] (stable ids, contributions, backends) plus
    /// [`Self::shortcut_by_id`]. `reserved` may be built from
    /// [`reserved_shortcut_chords`]; pass an empty map to disable the reserved
    /// check.
    pub fn resolve_shortcuts(
        &self,
        reserved: &ReservedKeys,
    ) -> (Vec<ResolvedShortcut>, Vec<PluginDiagnostic>) {
        let mut diagnostics: Vec<PluginDiagnostic> = Vec::new();
        let mut resolved: std::collections::BTreeMap<String, ResolvedShortcut> =
            std::collections::BTreeMap::new();
        let mut owners: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();

        for plugin in &self.plugins {
            for (def, backend) in &plugin.registrations.shortcuts {
                let normalized = def.key.to_lowercase();
                match reserved.get(&normalized) {
                    Some((_keybinding, true)) => {
                        diagnostics.push(PluginDiagnostic {
                            kind: DiagnosticKind::Warning,
                            path: plugin.info.path.clone(),
                            message: format!(
                                "Extension shortcut '{}' from {} conflicts with built-in shortcut. Skipping.",
                                def.key, plugin.info.path
                            ),
                        });
                        continue;
                    }
                    Some((keybinding, false)) => {
                        diagnostics.push(PluginDiagnostic {
                            kind: DiagnosticKind::Warning,
                            path: plugin.info.path.clone(),
                            message: format!(
                                "Extension shortcut conflict: '{}' is built-in shortcut for {} and {}. Using {}.",
                                def.key, keybinding, plugin.info.path, plugin.info.path
                            ),
                        });
                    }
                    None => {}
                }
                if owners.contains_key(&normalized) {
                    diagnostics.push(PluginDiagnostic {
                        kind: DiagnosticKind::Warning,
                        path: plugin.info.path.clone(),
                        message: format!(
                            "Extension shortcut conflict: '{}' registered by both {} and {}. Using {}.",
                            def.key,
                            owners.get(&normalized).cloned().unwrap_or_default(),
                            plugin.info.path,
                            plugin.info.path
                        ),
                    });
                }
                owners.insert(normalized.clone(), plugin.info.path.clone());
                resolved.insert(
                    normalized,
                    ResolvedShortcut {
                        def: def.clone(),
                        backend: backend.clone(),
                    },
                );
            }
        }
        (resolved.into_values().collect(), diagnostics)
    }

    /// All provider definitions in plugin order.
    pub fn provider_defs(&self) -> Vec<serde_json::Value> {
        self.plugins
            .iter()
            .flat_map(|plugin| plugin.registrations.providers.clone())
            .collect()
    }

    /// All virtual-model definitions in plugin order (upstream
    /// `registerVirtualModel`).
    pub fn virtual_model_defs(&self) -> Vec<serde_json::Value> {
        self.plugins
            .iter()
            .flat_map(|plugin| plugin.registrations.virtual_models.clone())
            .collect()
    }
}

/// One normalized shortcut registration (see [`ShortcutSnapshot`]).
struct ResolvedShortcutEntry {
    /// Position in the registry's plugin list.
    plugin: usize,
    /// Position in that plugin's `shortcuts` list.
    shortcut: usize,
    binding: ShortcutBinding,
    contribution: Contribution,
}

/// The whole shortcut resolution for one registry snapshot.
struct ShortcutResolution {
    entries: Vec<ResolvedShortcutEntry>,
    by_id: HashMap<String, usize>,
    diagnostics: Vec<PluginDiagnostic>,
}

/// Normalize every shortcut registration into keymap contributions.
///
/// Rules (in application order, per registration in plugin order):
///
/// - an unparseable chord is a diagnostic and contributes NOTHING (never a
///   raw string stored for later matching);
/// - a chord that is a builtin default ([`reserved_shortcut_chords`]) is a
///   diagnostic and is skipped, so a builtin never loses its key to a plugin;
/// - a chord another plugin already registered warns and the LATER
///   registration wins (upstream `getShortcuts`), with the loser removed from
///   the id map so an id always names a live registration.
fn resolve_shortcut_entries(plugins: &[RegisteredPlugin]) -> ShortcutResolution {
    let reserved = reserved_shortcut_chords();
    let mut diagnostics: Vec<PluginDiagnostic> = Vec::new();
    // Registration sequence -> entry (BTreeMap keeps registration order).
    let mut accepted: BTreeMap<usize, ResolvedShortcutEntry> = BTreeMap::new();
    // Canonical chord -> the sequence number that currently owns it.
    let mut chord_owner: HashMap<KeyChord, usize> = HashMap::new();
    let mut sequence = 0usize;
    for (plugin_index, plugin) in plugins.iter().enumerate() {
        for (shortcut_index, (def, backend)) in plugin.registrations.shortcuts.iter().enumerate() {
            sequence += 1;
            // The extension's own path namespaces a JS registration: every JS
            // binding arrives through the ONE JS adapter plugin, so the
            // adapter's path alone would collide across extensions.
            let owner = if def.source_info.path.is_empty() {
                plugin.info.path.clone()
            } else {
                def.source_info.path.clone()
            };
            let chord = match pir_keymap::parse_chord(&def.key) {
                // Normalize BackTab to `tab+shift` before deriving the id,
                // the reserved lookup and the duplicate key, so `backtab` and
                // `shift+tab` are the same physical shortcut.
                Ok(chord) => chord.normalized(),
                Err(error) => {
                    diagnostics.push(PluginDiagnostic {
                        kind: DiagnosticKind::Warning,
                        path: owner.clone(),
                        message: format!(
                            "Extension shortcut '{}' from {} has an invalid key chord ({error}). Skipping.",
                            def.key, owner
                        ),
                    });
                    continue;
                }
            };
            let canonical = chord.canonical_text();
            if let Some(builtin) = reserved.get(&chord) {
                diagnostics.push(PluginDiagnostic {
                    kind: DiagnosticKind::Warning,
                    path: owner.clone(),
                    message: format!(
                        "Extension shortcut '{}' from {} conflicts with built-in shortcut for {}. Skipping.",
                        def.key, owner, builtin
                    ),
                });
                continue;
            }
            let id = format!("{PLUGIN_SHORTCUT_ID_PREFIX}{owner}:{canonical}");
            // Parse through the shared contribution parser so the keymap layer
            // and the registry agree on the chord grammar and error text.
            let (contribution, contribution_diagnostics) = Contribution::parse(
                id.clone(),
                owner.clone(),
                &[def.key.as_str()],
                vec![KeyScope::Global],
                def.description.clone().unwrap_or_default(),
            );
            for diagnostic in contribution_diagnostics {
                diagnostics.push(PluginDiagnostic {
                    kind: DiagnosticKind::Warning,
                    path: owner.clone(),
                    message: diagnostic.message,
                });
            }
            if contribution.chords.is_empty() {
                continue;
            }
            if let Some(previous) = chord_owner.get(&chord).copied() {
                if let Some(replaced) = accepted.remove(&previous) {
                    if replaced.binding.owner != owner {
                        diagnostics.push(PluginDiagnostic {
                            kind: DiagnosticKind::Warning,
                            path: owner.clone(),
                            message: format!(
                                "Extension shortcut conflict: '{}' registered by both {} and {}. Using {}.",
                                def.key, replaced.binding.owner, owner, owner
                            ),
                        });
                    }
                }
            }
            chord_owner.insert(chord, sequence);
            accepted.insert(
                sequence,
                ResolvedShortcutEntry {
                    plugin: plugin_index,
                    shortcut: shortcut_index,
                    binding: ShortcutBinding {
                        id,
                        key: canonical,
                        registered_key: def.key.clone(),
                        description: def.description.clone(),
                        owner,
                        backend: ShortcutBackendKind::of(backend.as_ref()),
                    },
                    contribution,
                },
            );
        }
    }
    let entries: Vec<ResolvedShortcutEntry> = accepted.into_values().collect();
    let by_id = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.binding.id.clone(), index))
        .collect();
    ShortcutResolution {
        entries,
        by_id,
        diagnostics,
    }
}

/// First-wins tool positions in dispatch order, plus the name → position map
/// the hot backend lookup uses.
fn resolve_tool_index(plugins: &[RegisteredPlugin]) -> ToolResolution {
    let mut resolved = Vec::new();
    let mut by_name: HashMap<String, (usize, usize)> = HashMap::new();
    for (plugin_index, plugin) in plugins.iter().enumerate() {
        for (tool_index, (def, _)) in plugin.registrations.tools.iter().enumerate() {
            if !by_name.contains_key(def.name.as_str()) {
                let position = (plugin_index, tool_index);
                by_name.insert(def.name.clone(), position);
                resolved.push(position);
            }
        }
    }
    ToolResolution { resolved, by_name }
}

/// Resolve command invocation names (upstream `resolveRegisteredCommands`).
/// Same algorithm the registry used to run per
/// [`PluginRegistry::resolved_commands`] call, but it now runs once per
/// registry snapshot and keeps only indices + the derived names.
fn resolve_command_entries(plugins: &[RegisteredPlugin]) -> Vec<ResolvedCommandEntry> {
    let mut commands: Vec<(usize, usize, &CommandDef)> = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (plugin_index, plugin) in plugins.iter().enumerate() {
        for (command_index, (def, _)) in plugin.registrations.commands.iter().enumerate() {
            commands.push((plugin_index, command_index, def));
            *counts.entry(def.name.clone()).or_insert(0) += 1;
        }
    }

    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut taken: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut resolved = Vec::with_capacity(commands.len());
    for (plugin, command, def) in commands {
        let occurrence = seen.get(&def.name).copied().unwrap_or(0) + 1;
        seen.insert(def.name.clone(), occurrence);

        let mut invocation_name = if counts.get(&def.name).copied().unwrap_or(0) > 1 {
            format!("{}:{}", def.name, occurrence)
        } else {
            def.name.clone()
        };
        if taken.contains(&invocation_name) {
            let mut suffix = occurrence;
            loop {
                suffix += 1;
                invocation_name = format!("{}:{}", def.name, suffix);
                if !taken.contains(&invocation_name) {
                    break;
                }
            }
        }
        taken.insert(invocation_name.clone());
        resolved.push(ResolvedCommandEntry {
            plugin,
            command,
            invocation_name,
        });
    }
    resolved
}

/// Claim-kind tags for [`claim_names`] (stable numeric order keeps the scan
/// order tool → command → flag, matching `claimed_names`).
const CLAIM_TOOL: u8 = 0;
const CLAIM_COMMAND: u8 = 1;
const CLAIM_FLAG: u8 = 2;

/// Borrowed form of [`PluginRegistrations::claimed_names`]: same order, no
/// `format!("tool:...")` allocation per name. Used by the build-time
/// omission/conflict passes, which only need to *compare* names.
fn claim_names(
    registrations: &super::plugin::PluginRegistrations,
) -> impl Iterator<Item = (u8, &str)> + '_ {
    registrations
        .tools
        .iter()
        .map(|(def, _)| (CLAIM_TOOL, def.name.as_str()))
        .chain(
            registrations
                .commands
                .iter()
                .map(|(def, _)| (CLAIM_COMMAND, def.name.as_str())),
        )
        .chain(
            registrations
                .flags
                .iter()
                .map(|flag| (CLAIM_FLAG, flag.name.as_str())),
        )
}

fn claim_kind_name(kind: u8) -> &'static str {
    match kind {
        CLAIM_COMMAND => "command",
        CLAIM_FLAG => "flag",
        _ => "tool",
    }
}

/// Drop replaceable plugins whose tool/command/flag names are claimed by a
/// non-replaceable plugin (upstream `omitReplacedExtensions`, including the
/// builtin-victim warning text).
fn omit_replaced(
    candidates: Vec<RegisteredPlugin>,
    diagnostics: &mut Vec<PluginDiagnostic>,
) -> Vec<RegisteredPlugin> {
    // Borrowed keys/owners: this runs on every registry rebuild, and the old
    // `claimed_names()` form allocated one `format!("kind:name")` string per
    // registered definition plus a cloned owner path per claim.
    let mut taken: HashMap<(u8, &str), &str> = HashMap::new();
    for plugin in &candidates {
        if plugin.info.replaceable {
            continue;
        }
        for (kind, name) in claim_names(&plugin.registrations) {
            taken.entry((kind, name)).or_insert(&plugin.info.path);
        }
    }
    let mut removed: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (index, plugin) in candidates.iter().enumerate() {
        if !plugin.info.replaceable {
            continue;
        }
        let replacement = claim_names(&plugin.registrations)
            .find_map(|(kind, name)| taken.get(&(kind, name)).map(|owner| (kind, name, *owner)));
        let Some((kind, name, owner)) = replacement else {
            continue;
        };
        let kind_label = claim_kind_name(kind);
        let registered_name = match kind_label {
            "command" => format!("/{name}"),
            "flag" => format!("--{name}"),
            _ => name.to_owned(),
        };
        if let Some(builtin_name) = super::source::builtin_name(&plugin.info.path) {
            diagnostics.push(PluginDiagnostic {
                kind: DiagnosticKind::Warning,
                path: plugin.info.path.clone(),
                message: format!(
                    "Extension {owner} registers {kind_label} `{registered_name}`, so built-in extension `{builtin_name}` was not loaded. To use `{builtin_name}`, run `pi config` and make sure it is enabled under Built-in extensions, then disable or remove the existing extension. We recommend only having one or the other loaded at a time."
                ),
            });
        }
        removed.insert(index);
    }
    candidates
        .into_iter()
        .enumerate()
        .filter_map(|(index, plugin)| (!removed.contains(&index)).then_some(plugin))
        .collect()
}

/// Report tool/flag name clashes across different plugins (upstream
/// `detectExtensionConflicts`); all plugins stay loaded, precedence follows
/// dispatch order.
fn detect_conflicts(plugins: &[RegisteredPlugin], diagnostics: &mut Vec<PluginDiagnostic>) {
    // Borrowed keys/owners (no per-tool/flag name or path clone per rebuild).
    let mut tool_owners: HashMap<&str, &str> = HashMap::new();
    let mut flag_owners: HashMap<&str, &str> = HashMap::new();
    for plugin in plugins {
        for (def, _) in &plugin.registrations.tools {
            match tool_owners.get(def.name.as_str()) {
                Some(owner) if *owner != plugin.info.path.as_str() => {
                    diagnostics.push(PluginDiagnostic {
                        kind: DiagnosticKind::Error,
                        path: plugin.info.path.clone(),
                        message: format!("Tool \"{}\" conflicts with {}", def.name, *owner),
                    });
                }
                _ => {
                    tool_owners.insert(def.name.as_str(), plugin.info.path.as_str());
                }
            }
        }
        for flag in &plugin.registrations.flags {
            match flag_owners.get(flag.name.as_str()) {
                Some(owner) if *owner != plugin.info.path.as_str() => {
                    diagnostics.push(PluginDiagnostic {
                        kind: DiagnosticKind::Error,
                        path: plugin.info.path.clone(),
                        message: format!("Flag \"--{}\" conflicts with {}", flag.name, *owner),
                    });
                }
                _ => {
                    flag_owners.insert(flag.name.as_str(), plugin.info.path.as_str());
                }
            }
        }
    }
}
