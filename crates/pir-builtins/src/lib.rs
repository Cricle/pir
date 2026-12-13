//! Aggregate catalog for the independent builtin implementation crates.
//!
//! This crate owns the builtin ORDER, the default-enable flags, the
//! replaceable flag and the host-feature mapping. It depends only on
//! `pir-plugin-api` and the builtin implementation crates — never on
//! `pir-core` or `pir-sdk`, so the engine can consume the catalog without any
//! dependency back into the implementations.
//!
//! The order matches the historical in-core table: `subagent, mode, foreman,
//! plan, mcp, codemode, context-mode, tool-search, tool-repair, todo, memory,
//! phone`.
//!
//! ## The default plan is deliberately small
//!
//! Only `subagent`, `mode`, `foreman`, `plan` and `todo` are default-on.
//! Everything else — `mcp`, `codemode`, `context-mode`, `tool-search`,
//! `tool-repair`, `memory`, `phone` — is default-off and joins a session only
//! when something names it (`-e builtin:<name>`, `settings.extensions`,
//! `+builtin:<name>`, or the `--tools` selection for a tool it registers). The
//! reason is a measured one: the full plan declared 25 tools at 39,530 bytes
//! of `tools[]` schema against upstream's 4 tools / 2,527 bytes, and 48% of
//! that payload was the twelve `ctx_*` tools, which produced **zero** calls
//! across six measured runs of a read-and-edit task. Paying for that much
//! schema on every request to expose tools the model declines is the cost this
//! default avoids. `phone` was already default-off for its own reason (it
//! binds a local port and holds a server task).
//!
//! ## One table, two projections
//!
//! [`KNOWN_BUILTINS`] is the feature-independent table: order, default-enable
//! flag, replaceable flag and the HOST engine's cargo feature for every
//! builtin this workspace knows about. A host reads it to explain a *missing*
//! builtin ("not compiled into this build: the `mcp` feature is off"), which
//! by definition needs rows this build does not have. `pir-core`'s factory
//! table reads the same rows through [`known_or_panic`], so the metadata has
//! exactly one owner.
//!
//! [`descriptors`] is the same table projected onto this crate's enabled
//! features: the subset that is actually instantiable here. Every field comes
//! from [`KNOWN_BUILTINS`]; a test pins that (`tests/catalog.rs`).

#![deny(unsafe_code)]

use pir_plugin_api::{BuiltinDescriptor, BuiltinPlugin};
use std::sync::Arc;

/// One row of the feature-independent builtin table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBuiltin {
    pub name: &'static str,
    /// The HOST engine's cargo feature that compiles this builtin into an
    /// engine build. This is `pir-core`'s feature name, not this crate's:
    /// `mode` rides `pir-core/subagent` and `codemode` rides
    /// `pir-core/extensions`.
    pub host_feature: &'static str,
    /// Whether a default extension plan includes this builtin when nothing
    /// names it explicitly.
    pub default_enabled: bool,
    /// Whether a non-replaceable plugin registering the same tool/command/flag
    /// name replaces (omits) this builtin (upstream `omitReplacedExtensions`).
    pub replaceable: bool,
    /// This crate's own feature gate (identical to `name` for every builtin
    /// today, but kept explicit so a rename cannot silently change the gate).
    pub feature: &'static str,
}

/// Every builtin this workspace knows about, in registration order, regardless
/// of which features are enabled.
pub const KNOWN_BUILTINS: [KnownBuiltin; 12] = [
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::SUBAGENT,
        host_feature: "subagent",
        default_enabled: true,
        replaceable: true,
        feature: "subagent",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MODE,
        host_feature: "subagent",
        default_enabled: true,
        replaceable: true,
        feature: "mode",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::FOREMAN,
        // Its own host feature: enabling it implies `subagent` (both modes
        // delegate or fence delegation), but the name stays one-to-one so a
        // build can drop one mode without dropping the other.
        host_feature: "foreman",
        default_enabled: true,
        replaceable: true,
        feature: "foreman",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::PLAN,
        host_feature: "plan",
        default_enabled: true,
        replaceable: true,
        feature: "plan",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MCP,
        host_feature: "mcp",
        default_enabled: false,
        replaceable: true,
        feature: "mcp",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::CODEMODE,
        host_feature: "extensions",
        default_enabled: false,
        replaceable: true,
        feature: "codemode",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::CONTEXT_MODE,
        host_feature: "context-mode",
        default_enabled: false,
        replaceable: true,
        feature: "context-mode",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TOOL_SEARCH,
        host_feature: "tool-search",
        default_enabled: false,
        replaceable: true,
        feature: "tool-search",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TOOL_REPAIR,
        host_feature: "tool-repair",
        default_enabled: false,
        replaceable: true,
        feature: "tool-repair",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TODO,
        host_feature: "todo",
        default_enabled: true,
        replaceable: true,
        feature: "todo",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MEMORY,
        host_feature: "memory",
        default_enabled: false,
        replaceable: true,
        feature: "memory",
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::PHONE,
        host_feature: "phone",
        default_enabled: false,
        replaceable: true,
        feature: "phone",
    },
];

/// The known-builtin row for `name`, whether or not this build has it.
pub const fn known(name: &str) -> Option<KnownBuiltin> {
    let mut index = 0;
    while index < KNOWN_BUILTINS.len() {
        let row = KNOWN_BUILTINS[index];
        if str_eq(row.name, name) {
            return Some(row);
        }
        index += 1;
    }
    None
}

/// [`known`] for a name the caller spells as a literal: a missing row is a
/// compile-time error rather than a `None` a host would have to handle.
///
/// This is how `pir-core`'s `BUILTIN_EXTENSION_FACTORIES` takes its
/// `default_enabled`/`replaceable` flags from this table.
pub const fn known_or_panic(name: &str) -> KnownBuiltin {
    match known(name) {
        Some(row) => row,
        None => panic!("unknown builtin name"),
    }
}

/// `PartialEq` for `&str` in a `const fn` (stable `str` comparison is not
/// const-callable).
const fn str_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut index = 0;
    while index < left.len() {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

/// The factory for one builtin, or `None` when this build disabled its
/// feature. The match is exhaustive on purpose: a row added to
/// [`KNOWN_BUILTINS`] without a factory (or vice versa) fails to compile.
fn factory_for(name: &str) -> Option<pir_plugin_api::BuiltinPluginFactory> {
    match name {
        #[cfg(feature = "subagent")]
        pir_plugin_api::builtin_names::SUBAGENT => Some(subagent),
        #[cfg(feature = "mode")]
        pir_plugin_api::builtin_names::MODE => Some(mode),
        #[cfg(feature = "foreman")]
        pir_plugin_api::builtin_names::FOREMAN => Some(foreman),
        #[cfg(feature = "plan")]
        pir_plugin_api::builtin_names::PLAN => Some(plan),
        #[cfg(feature = "mcp")]
        pir_plugin_api::builtin_names::MCP => Some(mcp),
        #[cfg(feature = "codemode")]
        pir_plugin_api::builtin_names::CODEMODE => Some(codemode),
        #[cfg(feature = "context-mode")]
        pir_plugin_api::builtin_names::CONTEXT_MODE => Some(context_mode),
        #[cfg(feature = "tool-search")]
        pir_plugin_api::builtin_names::TOOL_SEARCH => Some(tool_search),
        #[cfg(feature = "tool-repair")]
        pir_plugin_api::builtin_names::TOOL_REPAIR => Some(tool_repair),
        #[cfg(feature = "todo")]
        pir_plugin_api::builtin_names::TODO => Some(todo),
        #[cfg(feature = "memory")]
        pir_plugin_api::builtin_names::MEMORY => Some(memory),
        #[cfg(feature = "phone")]
        pir_plugin_api::builtin_names::PHONE => Some(phone),
        _ => None,
    }
}

/// Every builtin this crate can instantiate, in registration order.
///
/// The descriptor's order, `replaceable` flag, default-enable flag and host
/// feature all come from [`KNOWN_BUILTINS`]; only the factory is decided by the
/// feature gates. A row with no factory here is skipped; `pir-core` keeps the
/// authoritative factory table for the engine's own builtins.
pub fn descriptors() -> Vec<BuiltinDescriptor> {
    KNOWN_BUILTINS
        .iter()
        .filter_map(|row| {
            let factory = factory_for(row.name)?;
            Some(BuiltinDescriptor {
                name: row.name,
                feature: row.host_feature,
                replaceable: row.replaceable,
                default_enabled: row.default_enabled,
                factory,
            })
        })
        .collect()
}

/// Registered builtin names in order.
pub fn names() -> Vec<&'static str> {
    descriptors().iter().map(|entry| entry.name).collect()
}

/// Names the default plan enables: `todo`, `subagent`, `mode` and the two mode
/// plugins (`foreman`, `plan`). Every other builtin joins a session only when
/// something names it explicitly.
pub fn default_names() -> Vec<&'static str> {
    descriptors()
        .into_iter()
        .filter(|entry| entry.default_enabled)
        .map(|entry| entry.name)
        .collect()
}

/// Look up one descriptor by name, among the builtins this build has.
pub fn descriptor(name: &str) -> Option<BuiltinDescriptor> {
    descriptors().into_iter().find(|entry| entry.name == name)
}

/// Instantiate one builtin by name.
pub fn instantiate(name: &str) -> Option<Arc<dyn BuiltinPlugin>> {
    descriptor(name).map(|entry| (entry.factory)())
}

// ---------------------------------------------------------------------------
// Factories
// ---------------------------------------------------------------------------

#[cfg(feature = "subagent")]
fn subagent() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_subagent::new_subagent_plugin()
}
#[cfg(feature = "mode")]
fn mode() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_mode::new_mode_plugin()
}
// The two mode plugins are engine-side (`pir-core/src/plugins/builtin/`), so
// their protocol-facing shell is the domain crate's: this catalog only needs
// the identity a JS face asks about, and the domain crate owns that.
#[cfg(feature = "foreman")]
fn foreman() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_mode::new_foreman_plugin()
}
#[cfg(feature = "plan")]
fn plan() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_mode::new_plan_plugin()
}
#[cfg(feature = "mcp")]
fn mcp() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_mcp::new_mcp_plugin()
}
#[cfg(feature = "codemode")]
fn codemode() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_codemode::new_codemode_plugin()
}
#[cfg(feature = "context-mode")]
fn context_mode() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_context_mode::new_context_mode_plugin()
}
#[cfg(feature = "tool-search")]
fn tool_search() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_tool_search::new_tool_search_plugin()
}
#[cfg(feature = "tool-repair")]
fn tool_repair() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_tool_repair::new_tool_repair_plugin()
}
#[cfg(feature = "todo")]
fn todo() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_todo::new_todo_plugin()
}
#[cfg(feature = "memory")]
fn memory() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_memory::new_memory_plugin()
}
#[cfg(feature = "phone")]
fn phone() -> Arc<dyn BuiltinPlugin> {
    pir_builtin_phone::new_phone_plugin()
}
