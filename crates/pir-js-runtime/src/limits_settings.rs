//! The global `extensionLimits` object shape, owned by this crate.
//!
//! `pir-core`'s settings schema carries the same shape and converts into this
//! one; keeping the definition here is what lets the runtime resolve its own
//! resource limits without knowing where a host stores settings. Field names
//! and defaults are identical to the pir settings schema (`extensionLimits` is
//! camelCase upstream), so the two cannot drift silently: the conversion is a
//! field-by-field move.

use serde::{Deserialize, Serialize};

/// QuickJS resource limits of the runtime.
///
/// Every field is optional; unset fields keep the engine defaults (16 MiB
/// stack, 30 s call timeout, 30 min hook timeout, no heap cap). A host is
/// expected to read it from a GLOBAL settings scope only — a project must not
/// be able to loosen the host's engine limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionLimitsSettings {
    /// QuickJS heap cap in MiB; `0` = no cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// JS stack in MiB; `0` keeps the default, values above 16 are clamped to
    /// 16 (rquickjs treats larger stacks as "no stack check").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack_mb: Option<u64>,
    /// GC threshold in MiB; `0` = no threshold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gc_threshold_mb: Option<u64>,
    /// Per-call dispatch/tool timeout in milliseconds; `0` keeps the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_timeout_ms: Option<u64>,
    /// Reserved-prefix hook timeout in milliseconds; `0` keeps the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_timeout_ms: Option<u64>,
    /// Budget for the `before_agent_start` lifecycle dispatch in milliseconds;
    /// `0` keeps the default (10 s). When it elapses the host stops waiting,
    /// the run proceeds, and the late handler's completion is discarded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_agent_start_timeout_ms: Option<u64>,
}
