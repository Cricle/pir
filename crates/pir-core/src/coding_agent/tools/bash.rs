//! Bash tool: runs shell commands with interleaved stdout/stderr capture into
//! a bounded rolling buffer that spills oversized output to a temp file.
//!
//! Only [`BashTool`] is part of the `tool-bash` leaf feature (the `powershell`
//! leaf reuses the same spawn/capture machinery). The rest of this module — the
//! shell resolution ([`ShellConfig`], [`resolve_shell_config`],
//! [`apply_command_prefix`]), the process-tree kill handles, the pipe readers
//! and the rolling [`ShellCapture`] — is core: `agent_session::bash`, the
//! provider config-value executor, the TUI and the shell pool compile without
//! either tool.
#![cfg_attr(
    not(all(feature = "tool-bash", feature = "tool-powershell")),
    allow(dead_code)
)]

#[cfg(feature = "tool-bash")]
use crate::agent::tool_batch::ToolExecutionMode;
use crate::agent::tool_batch::ToolResult;
use crate::agent::tool_execution::BoxFuture;
#[cfg(feature = "tool-bash")]
use crate::agent::tool_execution::{AgentTool, ToolContext};
use crate::coding_agent::truncate::{
    format_shell_output, tool_output_limits, tool_output_max_bytes, truncate_tail, TruncationResult,
};

mod backend;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use backend::*;
mod config;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use config::*;
mod process_tree;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use process_tree::*;
mod payloads;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use payloads::*;
mod tool;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use tool::*;
mod run;
#[allow(unused_imports)] // glob re-export keeps each item's own visibility
pub use run::*;
