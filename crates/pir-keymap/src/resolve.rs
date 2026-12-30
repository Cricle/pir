//! Layer resolution: defaults → keybindings.json/settings → plugin
//! contributions.

use std::collections::BTreeMap;

use crate::chord::{parse_chord, KeyChord};
use crate::definition::{BindingKind, KeyPlatform, KeyScope};
use crate::diagnostics::{Diagnostic, DiagnosticKind};
use crate::registry::{definition_by_id, legacy_alias, KEYMAP_DEFINITIONS};
use crate::snapshot::Conflict;

/// One user layer entry: explicit chords, or an explicit unbind (`[]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserEntry {
    Chords(Vec<KeyChord>),
    Unbound,
}

/// Canonical id (or legacy name, mapped here) -> entry.
pub type UserLayer = BTreeMap<String, UserEntry>;

/// Parse a settings/`keybindings.json` object into a [`UserLayer`].
///
/// Values are a string or an array of strings; `[]` is an explicit unbind. A
/// non-empty list whose chords all fail to parse is reported and the default
/// is kept (a typo must not silently unbind). Unknown ids are left in the
/// layer and diagnosed by [`resolve`], which knows the plugin ids too.
pub fn user_layer_from_value(value: &serde_json::Value) -> (UserLayer, Vec<Diagnostic>) {
    let mut layer = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let Some(object) = value.as_object() else {
        diagnostics.push(Diagnostic {
            kind: DiagnosticKind::InvalidChord,
            id: None,
            message: "keybindings must be an object".to_owned(),
        });
        return (layer, diagnostics);
    };
    for (name, spec) in object {
        let specs: Vec<&str> = match spec {
            serde_json::Value::String(text) => vec![text.as_str()],
            serde_json::Value::Array(list) => {
                list.iter().filter_map(serde_json::Value::as_str).collect()
            }
            _ => {
                diagnostics.push(Diagnostic {
                    kind: DiagnosticKind::InvalidChord,
                    id: Some(name.clone()),
                    message: format!("keybinding `{name}` must be a string or array of strings"),
                });
                continue;
            }
        };
        let explicit_empty = matches!(spec, serde_json::Value::Array(list) if list.is_empty());
        let (chords, errors) = crate::chord::parse_chords(&specs);
        for error in errors {
            diagnostics.push(Diagnostic {
                kind: DiagnosticKind::InvalidChord,
                id: Some(name.clone()),
                message: format!("keybinding `{name}`: {error}"),
            });
        }
        if chords.is_empty() && !explicit_empty {
            continue;
        }
        layer.insert(
            name.clone(),
            if chords.is_empty() {
                UserEntry::Unbound
            } else {
                UserEntry::Chords(chords)
            },
        );
    }
    (layer, diagnostics)
}

/// One dynamic binding contributed by a plugin or JS extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contribution {
    /// Stable id: `plugin:<owner>:<key>`.
    pub id: String,
    pub chords: Vec<KeyChord>,
    pub scopes: Vec<KeyScope>,
    pub description: String,
    pub owner: String,
}

impl Contribution {
    /// Parse a registration from raw chord strings; invalid chords are
    /// returned as diagnostics and dropped.
    pub fn parse(
        id: impl Into<String>,
        owner: impl Into<String>,
        specs: &[&str],
        scopes: Vec<KeyScope>,
        description: impl Into<String>,
    ) -> (Self, Vec<Diagnostic>) {
        let mut chords = Vec::new();
        let mut diagnostics = Vec::new();
        let id = id.into();
        for spec in specs {
            match parse_chord(spec) {
                Ok(chord) => chords.push(chord),
                Err(error) => diagnostics.push(Diagnostic {
                    kind: DiagnosticKind::InvalidChord,
                    id: Some(id.clone()),
                    message: format!("plugin shortcut `{spec}`: {error}"),
                }),
            }
        }
        (
            Self {
                id,
                chords,
                scopes: if scopes.is_empty() {
                    vec![KeyScope::Global]
                } else {
                    scopes
                },
                description: description.into(),
                owner: owner.into(),
            },
            diagnostics,
        )
    }
}

/// Which layer produced one effective binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResolveSource {
    /// Plugin/extension default.
    Plugin,
    /// Built-in default.
    Builtin,
    /// Explicit user entry (wins over both).
    User,
}

/// One binding after layer resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveBinding {
    pub id: String,
    pub scopes: Vec<KeyScope>,
    pub chords: Vec<KeyChord>,
    pub description: String,
    pub source: ResolveSource,
    /// A `DisplayOnly` builtin resolves and can be displayed, but the TUI has
    /// no handler for it.
    pub dispatchable: bool,
}

/// Input to [`resolve`].
#[derive(Debug, Clone, Copy)]
pub struct ResolveInput<'a> {
    pub platform: KeyPlatform,
    pub user: &'a UserLayer,
    pub contributions: &'a [Contribution],
}

/// The resolved layers plus diagnostics and conflicts.
#[derive(Debug, Clone, Default)]
pub struct ResolveOutput {
    pub bindings: Vec<EffectiveBinding>,
    pub diagnostics: Vec<Diagnostic>,
    pub conflicts: Vec<Conflict>,
}

/// Resolve every layer into effective bindings.
///
/// Precedence for the same id: user > builtin default > plugin contribution.
/// Within one scope, the same chord from a higher-priority source wins; ties
/// keep the first registered and emit a `Shadowed` diagnostic.
pub fn resolve(input: ResolveInput<'_>) -> ResolveOutput {
    let mut output = ResolveOutput::default();
    let mut user: BTreeMap<String, UserEntry> = BTreeMap::new();
    for (name, entry) in input.user {
        let canonical = legacy_alias(name).unwrap_or(name.as_str()).to_owned();
        if definition_by_id(&canonical).is_none()
            && !input
                .contributions
                .iter()
                .any(|contribution| contribution.id == canonical)
        {
            output.diagnostics.push(Diagnostic {
                kind: DiagnosticKind::UnknownId,
                id: Some(name.clone()),
                message: format!("unknown keybinding id `{name}`"),
            });
            continue;
        }
        // Canonical spellings win over legacy aliases regardless of the
        // settings object's iteration order (the map is sorted, so `clear`
        // would otherwise land after `app.clear`).
        if canonical == *name {
            user.insert(canonical, entry.clone());
        } else {
            user.entry(canonical).or_insert_with(|| entry.clone());
        }
    }

    // Built-ins.
    for definition in KEYMAP_DEFINITIONS {
        let override_entry = user.get(definition.id);
        let chords = match override_entry {
            Some(UserEntry::Unbound) => Vec::new(),
            Some(UserEntry::Chords(chords)) => chords.clone(),
            None => definition
                .default_keys
                .resolve(input.platform)
                .iter()
                .filter_map(|spec| parse_chord(spec).ok())
                .collect(),
        };
        let source = if override_entry.is_some() {
            ResolveSource::User
        } else {
            ResolveSource::Builtin
        };
        if override_entry.is_some() && definition.kind == BindingKind::DisplayOnly {
            output.diagnostics.push(Diagnostic {
                kind: DiagnosticKind::UnsupportedId,
                id: Some(definition.id.to_owned()),
                message: format!(
                    "`{}` is published for display but has no handler in pir; the override has no effect",
                    definition.id
                ),
            });
        }
        output.bindings.push(EffectiveBinding {
            id: definition.id.to_owned(),
            scopes: definition.scopes.to_vec(),
            chords,
            description: definition.description.to_owned(),
            source,
            dispatchable: definition.kind != BindingKind::DisplayOnly,
        });
    }

    // Plugin contributions.
    for contribution in input.contributions {
        let override_entry = user.get(&contribution.id);
        let chords = match override_entry {
            Some(UserEntry::Unbound) => Vec::new(),
            Some(UserEntry::Chords(chords)) => chords.clone(),
            None => contribution.chords.clone(),
        };
        let source = if override_entry.is_some() {
            ResolveSource::User
        } else {
            ResolveSource::Plugin
        };
        output.bindings.push(EffectiveBinding {
            id: contribution.id.clone(),
            scopes: contribution.scopes.clone(),
            chords,
            description: contribution.description.clone(),
            source,
            dispatchable: true,
        });
    }

    // Conflicts: higher source wins; equal source keeps the first.
    let mut winners: BTreeMap<(KeyScope, KeyChord), (ResolveSource, String)> = BTreeMap::new();
    let mut ordered = output.bindings.clone();
    ordered.sort_by(|left, right| {
        right
            .source
            .cmp(&left.source)
            .then_with(|| left.id.cmp(&right.id))
    });
    for binding in &ordered {
        if !binding.dispatchable {
            continue;
        }
        for scope in &binding.scopes {
            for chord in &binding.chords {
                let key = (*scope, *chord);
                match winners.get(&key) {
                    Some((source, winner)) if *source >= binding.source => {
                        output.conflicts.push(Conflict {
                            scope: *scope,
                            chord: *chord,
                            winner: winner.clone(),
                            shadowed: binding.id.clone(),
                        });
                        output.diagnostics.push(Diagnostic {
                            kind: DiagnosticKind::Shadowed,
                            id: Some(binding.id.clone()),
                            message: format!(
                                "`{}` in {:?} is shadowed by `{}`",
                                chord.canonical_text(),
                                scope,
                                winner
                            ),
                        });
                    }
                    _ => {
                        winners.insert(key, (binding.source, binding.id.clone()));
                    }
                }
            }
        }
    }
    output
}
