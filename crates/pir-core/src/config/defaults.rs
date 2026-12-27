//! Runtime defaults shared by the settings accessors and the published JSON
//! Schema (upstream `core/settings-defaults.ts`).

/// Default HTTP idle timeout (upstream `core/http-dispatcher.ts`
/// `DEFAULT_HTTP_IDLE_TIMEOUT_MS = 300_000`): bounds the wait for response
/// headers and the wait between body reads; `0` (and `"disabled"`) disables
/// the timeout at the transport layer.
pub const HTTP_IDLE_TIMEOUT_MS: u64 = 300_000;

/// Default per-prompt agent-loop turn cap of the non-interactive hosts
/// (print, RPC, server, SDK).
///
/// A "turn" is one model request (one assistant message); every tool call in
/// that message executes in ONE batch and consumes no extra turn. The cap is
/// therefore a runaway guard for a model that keeps requesting tools, not a
/// tool-call budget: a prompt whose model emits one call per assistant
/// message spends one turn per call (the measured soak shape — 100 calls per
/// prompt hit the old 100 cap exactly and never produced a final answer).
///
/// 1000 keeps the old guard's intent while giving a 100-call prompt ~10×
/// headroom for retries/follow-up requests. The interactive TUI uses the same
/// cap ([`INTERACTIVE_AGENT_MAX_TURNS`]): upstream's loop has no cap and a
/// 100-turn limit truncated ordinary long sessions. `PIR_MAX_TURNS` overrides
/// this value for every non-interactive host (see [`crate::config::env::max_turns`]).
pub const DEFAULT_AGENT_MAX_TURNS: usize = 1_000;

/// The interactive TUI's per-prompt turn cap. Same value as the
/// non-interactive hosts: upstream's loop has no cap at all, and the old
/// 100-turn interactive limit truncated ordinary long sessions (one turn is
/// one model request, so a 100-call prompt hit it and never produced a final
/// answer). It stays a runaway guard, not a budget.
pub const INTERACTIVE_AGENT_MAX_TURNS: usize = 1_000;

/// Upstream `SETTINGS_DEFAULTS` (settings-defaults.ts:4-66).
///
/// Each constant is the value its settings key takes when the user has not set
/// it; the key is the lowerCamelCase form of the name (`TRANSPORT` →
/// `transport`), and `schemas/settings.schema.json` mirrors the values.
pub mod settings_defaults {
    pub const TRANSPORT: &str = "auto";
    /// Destination of `/share` uploads (upstream
    /// `SETTINGS_DEFAULTS.sessionShareDestination`, `cea257439`): Radius when
    /// authenticated, otherwise a secret GitHub gist.
    pub const SESSION_SHARE_DESTINATION: &str = "auto";
    pub const STEERING_MODE: &str = "one-at-a-time";
    pub const FOLLOW_UP_MODE: &str = "one-at-a-time";
    pub const COMPACTION_ENABLED: bool = true;
    pub const COMPACTION_RESERVE_TOKENS: u64 = 16_384;
    pub const COMPACTION_KEEP_RECENT_TOKENS: u64 = 20_000;
    /// Session retention is opt-in: a startup pass never deletes anything
    /// unless `sessionRetention.enabled` is explicitly true.
    pub const SESSION_RETENTION_ENABLED: bool = false;
    pub const SESSION_RETENTION_MAX_AGE_DAYS: u64 = 30;
    pub const SESSION_RETENTION_MAX_SESSIONS: usize = 500;
    pub const SESSION_RETENTION_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    pub const BRANCH_SUMMARY_RESERVE_TOKENS: u64 = 16_384;
    pub const BRANCH_SUMMARY_SKIP_PROMPT: bool = false;
    pub const RETRY_ENABLED: bool = true;
    pub const RETRY_MAX_RETRIES: u32 = 3;
    pub const RETRY_BASE_DELAY_MS: u64 = 2_000;
    pub const RETRY_MAX_AGENT_DELAY_MS: u64 = pir_ai_types::util::DEFAULT_MAX_AGENT_RETRY_DELAY_MS;
    pub const RETRY_PROVIDER_MAX_RETRY_DELAY_MS: u64 = 60_000;
    pub const HIDE_THINKING_BLOCK: bool = false;
    pub const COLLAPSE_CHANGELOG: bool = false;
    pub const ENABLE_INSTALL_TELEMETRY: bool = true;
    pub const ENABLE_ANALYTICS: bool = false;
    pub const ENABLE_SKILL_COMMANDS: bool = true;
    pub const EDITOR_PADDING_X: u32 = 0;
    pub const OUTPUT_PAD: u8 = 1;
    pub const AUTOCOMPLETE_MAX_VISIBLE: u32 = 5;
    /// M16: `SettingsManager::cache_warming_mode` falls back to
    /// `CacheWarmingMode::Idle` when the key is absent, but the schema
    /// advertised "streaming" — a settings UI built from the schema showed one
    /// default and the runtime used another. The published default now names
    /// what the runtime actually does.
    pub const CACHE_WARMING: &str = "idle";
    pub const TUI_MODE: &str = "fullscreen";
    pub const FULLSCREEN_EXIT_OUTPUT: &str = "transcript";
    /// `auto` shows the scrollbar only on overflow; no effect in regular TUI mode.
    pub const FULLSCREEN_SCROLLBAR: &str = "auto";
    pub const FULLSCREEN_COPY_ON_SELECT: bool = true;
    /// A numeric value is clamped to 1–100; no effect in regular TUI mode.
    pub const FULLSCREEN_WHEEL_SCROLL_LINES: &str = "auto";
}
