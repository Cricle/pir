//! The immutable snapshot the TUI dispatches against.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::chord::KeyChord;
use crate::definition::{KeyPlatform, KeyScope};
use crate::diagnostics::Diagnostic;
use crate::resolve::{resolve, Contribution, EffectiveBinding, ResolveInput, UserLayer};

/// One same-scope chord collision. The higher-priority source won.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub scope: KeyScope,
    pub chord: KeyChord,
    pub winner: String,
    pub shadowed: String,
}

/// Per-scope lookup tables.
#[derive(Debug, Clone, Default)]
pub struct ScopeTable {
    pub exact: BTreeMap<KeyChord, String>,
    /// Chords that also match via the terminal-tolerance rule; consulted only
    /// after every exact match in the scope chain failed.
    pub lenient: Vec<(KeyChord, String)>,
}

/// Immutable resolved keymap.
#[derive(Debug, Clone)]
pub struct KeymapSnapshot {
    pub version: u64,
    pub bindings: BTreeMap<String, EffectiveBinding>,
    pub diagnostics: Vec<Diagnostic>,
    pub conflicts: Vec<Conflict>,
    tables: BTreeMap<KeyScope, ScopeTable>,
}

impl KeymapSnapshot {
    pub fn build(
        version: u64,
        platform: KeyPlatform,
        user: &UserLayer,
        contributions: &[Contribution],
    ) -> Self {
        let output = resolve(ResolveInput {
            platform,
            user,
            contributions,
        });
        let mut bindings = BTreeMap::new();
        for binding in &output.bindings {
            bindings.insert(binding.id.clone(), binding.clone());
        }
        // Higher-priority sources are inserted first, so `or_insert` keeps the
        // winner the resolver reported.
        let mut ordered = output.bindings.clone();
        ordered.sort_by(|left, right| {
            right
                .source
                .cmp(&left.source)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut tables: BTreeMap<KeyScope, ScopeTable> = BTreeMap::new();
        for binding in &ordered {
            if !binding.dispatchable {
                continue;
            }
            for scope in &binding.scopes {
                let table = tables.entry(*scope).or_default();
                for chord in &binding.chords {
                    table
                        .exact
                        .entry(*chord)
                        .or_insert_with(|| binding.id.clone());
                    table.lenient.push((*chord, binding.id.clone()));
                }
            }
        }
        Self {
            version,
            bindings,
            diagnostics: output.diagnostics,
            conflicts: output.conflicts,
            tables,
        }
    }

    /// Look up one chord through a scope chain: exact matches first, then the
    /// terminal-tolerance fallback.
    pub fn lookup(&self, scopes: &[KeyScope], chord: KeyChord) -> Option<&str> {
        for scope in scopes {
            if let Some(id) = self
                .tables
                .get(scope)
                .and_then(|table| table.exact.get(&chord))
            {
                return Some(id.as_str());
            }
        }
        for scope in scopes {
            if let Some(table) = self.tables.get(scope) {
                for (combo, id) in &table.lenient {
                    if combo.matches_lenient(chord) {
                        return Some(id.as_str());
                    }
                }
            }
        }
        None
    }

    /// [`Self::lookup`] starting from one scope's implicit chain.
    pub fn lookup_scope(&self, scope: KeyScope, chord: KeyChord) -> Option<&str> {
        self.lookup(scope.chain(), chord)
    }

    pub fn binding(&self, id: &str) -> Option<&EffectiveBinding> {
        self.bindings.get(id)
    }

    /// The display text for one id (`ctrl+o`, `alt+v/ctrl+v`, or empty when
    /// unbound).
    pub fn display(&self, id: &str) -> String {
        self.bindings
            .get(id)
            .map(|binding| {
                binding
                    .chords
                    .iter()
                    .map(|chord| chord.canonical_text())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default()
    }

    /// `{ id: "ctrl+o", ... }` for every resolved binding.
    pub fn hints_json(&self) -> Value {
        let map: serde_json::Map<String, Value> = self
            .bindings
            .iter()
            .map(|(id, _)| (id.clone(), Value::String(self.display(id))))
            .collect();
        Value::Object(map)
    }
}
