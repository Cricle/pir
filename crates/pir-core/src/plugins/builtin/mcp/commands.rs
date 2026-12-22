#[allow(unused_imports)] // the facade scope carries the shared types
use super::*;

/// One `/mcp` action. `Login`/`Logout`/`Reconnect` are upstream's subcommands;
/// `Enable`/`Disable`/`Remove`/`List` are pir's session-scoped extras (upstream
/// reaches enable/disable through the manager and has no removal at all).
///
/// `Tools`/`Exposure`/`EnableProject`/`DisableProject` are MANAGER-ONLY
/// (upstream `serverMenu`, index.ts:834-857): [`Self::parse`] deliberately
/// does not accept them, so they add no `/mcp` subcommand surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpAction {
    Login,
    Logout,
    Reconnect,
    Enable,
    Disable,
    Remove,
    List,
    Tools,
    Exposure,
    EnableProject,
    DisableProject,
}
