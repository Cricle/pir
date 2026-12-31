//! The feature-independent builtin catalog: registration order, default-enable
//! flags, replaceable flags and host-feature names for every builtin this
//! workspace knows about.
//!
//! This crate depends only on `pir-plugin-api` — never on `pir-core` or any
//! implementation crate — so an engine can consume the metadata without a
//! dependency back into the implementations. The concrete `AgentPlugin`
//! factories live in `pir-core` (`BUILTIN_EXTENSION_FACTORIES`); the pure
//! per-builtin logic lives in the `pir-builtin-*` crates.
//!
//! The order matches the historical in-core table: `subagent, mode, foreman,
//! plan, mcp, codemode, context-mode, tool-search, tool-repair, todo, memory,
//! phone`.
//!
//! ## The default plan matches upstream pi: no builtins
//!
//! Every builtin is default-off — `subagent`, `mode`, `foreman`, `plan`,
//! `todo`, `mcp`, `codemode`, `context-mode`, `tool-search`, `tool-repair`,
//! `memory` and `phone`. A bare `pir` run therefore declares exactly the
//! upstream default tool set (`read`, `bash`, `edit`, `write`) instead of the
//! 25-tool / 39,530-byte `tools[]` payload an earlier default plan paid for on
//! every request (upstream's four tools are 2,527 bytes; 48% of the extra
//! payload was the twelve `ctx_*` tools, which produced **zero** calls across
//! six measured runs of a read-and-edit task).
//!
//! A builtin joins a session only when something names it: `-e
//! builtin:<name>`, `settings.extensions`, `+builtin:<name>`, or a `--tools`
//! selection naming a tool it registers (`--tools todo` pulls `builtin:todo`
//! in). `pir foreman` passes the three builtins it needs explicitly. `phone`
//! has its own reason to stay off (it binds a local port and holds a server
//! task).

#![deny(unsafe_code)]

/// One row of the feature-independent builtin table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownBuiltin {
    pub name: &'static str,
    /// The HOST engine's cargo feature that compiles this builtin into an
    /// engine build. This is `pir-core`'s feature name, not this crate's:
    /// `mode` rides `pir-core/subagent` and `codemode` rides
    /// `pir-core/codemode`.
    pub host_feature: &'static str,
    /// Whether a default extension plan includes this builtin when nothing
    /// names it explicitly.
    pub default_enabled: bool,
    /// Whether a non-replaceable plugin registering the same tool/command/flag
    /// name replaces (omits) this builtin (upstream `omitReplacedExtensions`).
    pub replaceable: bool,
}

/// Every builtin this workspace knows about, in registration order, regardless
/// of which features are enabled.
pub const KNOWN_BUILTINS: [KnownBuiltin; 12] = [
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::SUBAGENT,
        host_feature: "subagent",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MODE,
        host_feature: "subagent",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::FOREMAN,
        // Its own host feature: enabling it implies `subagent` (both modes
        // delegate or fence delegation), but the name stays one-to-one so a
        // build can drop one mode without dropping the other.
        host_feature: "foreman",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::PLAN,
        host_feature: "plan",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MCP,
        host_feature: "mcp",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::CODEMODE,
        host_feature: "codemode",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::CONTEXT_MODE,
        host_feature: "context-mode",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TOOL_SEARCH,
        host_feature: "tool-search",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TOOL_REPAIR,
        host_feature: "tool-repair",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::TODO,
        host_feature: "todo",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::MEMORY,
        host_feature: "memory",
        default_enabled: false,
        replaceable: true,
    },
    KnownBuiltin {
        name: pir_plugin_api::builtin_names::PHONE,
        host_feature: "phone",
        default_enabled: false,
        replaceable: true,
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
///
/// # `const` context only
///
/// Use this ONLY in a `const`/`static` initializer (or another `const fn`
/// that is itself only const-called), where an unknown name aborts
/// COMPILATION and can never reach a running process. A `const fn` cannot
/// interpolate a runtime `&str` into `panic!` (E0015: formatting is not
/// const-callable), so the message is fixed and does NOT name the offender —
/// the compiler shows the failing constant and its initializer instead.
///
/// A RUNTIME caller must use [`try_known`]: it returns the offending name as
/// an error a host can report, instead of unwinding the thread.
///
/// # Panics
///
/// Panics when `name` is not a row of [`KNOWN_BUILTINS`] — at compile time in
/// a const context, at call time otherwise.
pub const fn known_or_panic(name: &str) -> KnownBuiltin {
    match known(name) {
        Some(row) => row,
        None => {
            panic!("unknown builtin name passed to known_or_panic (const-only API; use try_known at runtime)")
        }
    }
}

/// [`known`] with an explicit failure value for RUNTIME callers: the same
/// lookup as [`known_or_panic`], but an `Err` carrying the offending name
/// instead of a panic.
///
/// A host that resolves a builtin from user input (`-e builtin:<name>`, a
/// settings row, a CLI flag) must use this: an unknown name is a user error to
/// report, not a reason to abort the process. `known_or_panic` stays for const
/// tables, where the same mistake cannot survive compilation.
pub fn try_known(name: &str) -> Result<KnownBuiltin, UnknownBuiltin> {
    known(name).ok_or_else(|| UnknownBuiltin {
        name: name.to_owned(),
    })
}

/// The name a lookup missed, as a [`Display`](std::fmt::Display)-able error.
///
/// A distinct type (rather than `Result<_, String>`) keeps the failure
/// matchable while still printing the offending name and the valid set for a
/// CLI/settings diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownBuiltin {
    name: String,
}

impl UnknownBuiltin {
    /// The offending name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl std::fmt::Display for UnknownBuiltin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "unknown builtin name `{}` (known:", self.name)?;
        for row in KNOWN_BUILTINS {
            write!(formatter, " {}", row.name)?;
        }
        formatter.write_str(")")
    }
}

impl std::error::Error for UnknownBuiltin {}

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
