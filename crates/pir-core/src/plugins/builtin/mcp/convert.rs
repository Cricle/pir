#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// Which aggregate resource tool an [`McpResourceTool`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpResourceToolKind {
    ListResources,
    ListResourceTemplates,
    ReadResource,
}
