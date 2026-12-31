//! Token estimation for contexts, messages and the request's leading prompt.
//!
//! TOKEN ESTIMATION (pir extension): upstream's `chars / 4` heuristic severely
//! under-estimates CJK transcripts — a Han character is roughly one token, not
//! a quarter token. Every production estimator in pir (the compaction trigger,
//! chunking, the `max_tokens` clamps, `context_usage`, cost projection) runs
//! through the SAME Unicode-aware unit counter defined here:
//!
//! - ASCII: 1 unit/char (4 chars per token);
//! - CJK (Han, Hiragana, Katakana, Hangul): 4 units/char (≈1 token/char);
//! - emoji: 8 units/char (≈2 tokens/char), other symbols: 4 units/char;
//! - other non-ASCII (Cyrillic, Greek, accented Latin, …): 2 units/char.
//!
//! Units are quarter-tokens, so `tokens = ceil(units / 4)`. The conservative
//! path divides by 3.5 instead, which keeps the old `estimate.ts` safety
//! margin for every character class (and is never below the normal estimate).
//! This stays dependency-free (no tokenizer crate required offline).
//!
//! The estimators live in this crate, not in the engine's compaction module,
//! because the request path needs them even when compaction is compiled out:
//! `ai::provider`'s `clamp_max_tokens_to_context` calls
//! [`estimate_request_context_tokens_conservative`] on every request, and it
//! must not depend on the compaction subsystem to do so.

use std::collections::BTreeSet;

use crate::messages::{ContentBlock, Context, Message, Tool};
use crate::stream::{StopReason, Usage};

/// Estimated character weight of an image content block (upstream
/// `ESTIMATED_IMAGE_CHARS`). Images are charged as if they were this many
/// ASCII characters.
pub const ESTIMATED_IMAGE_CHARS: usize = 4800;

/// Legacy chars-per-token constant, retained for API compatibility. New code
/// must use [`estimate_text_tokens`] / [`estimate_message_tokens`]: plain
/// character counts are not token counts for CJK content.
pub const CHARS_PER_TOKEN: f64 = 4.0;

/// Upstream's AI-side estimator (`estimateTextTokens`, `utils/estimate.ts`)
/// uses 3.5 chars/token; the compaction estimator uses 4.0. The
/// `max_tokens` clamp is a safety boundary, so it uses the MORE
/// conservative 3.5 for the prompt prefix (an under-estimate there lets a
/// request exceed the window; the transcript estimate already carries
/// usage-grounded numbers when a usage record exists).
pub const CONSERVATIVE_CHARS_PER_TOKEN: f64 = 3.5;

/// Quarter-token units in an ASCII character (4 chars/token).
const ASCII_UNITS: u64 = 1;
/// Quarter-token units in a CJK character (≈1 token/char).
const CJK_UNITS: u64 = 4;
/// Quarter-token units in a non-CJK non-ASCII letter (≈0.5 token/char).
const OTHER_UNITS: u64 = 2;
/// Quarter-token units in a symbol (≈1 token/char).
const SYMBOL_UNITS: u64 = 4;
/// Quarter-token units in an emoji / pictograph (≈2 tokens/char).
const EMOJI_UNITS: u64 = 8;

// ---------------------------------------------------------------------------
// Token calculation
// ---------------------------------------------------------------------------

/// Total context tokens from a usage record.  Uses the native `totalTokens`
/// field when available, falls back to computing from components (upstream
/// `calculateContextTokens`).
pub fn calculate_context_tokens(usage: &Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    }
}

/// Usage from an assistant message if available.  Skips aborted, error, and
/// all-zero usage messages as they don't have valid usage data (upstream
/// `getAssistantUsage`).
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn assistant_usage(message: &Message) -> Option<&Usage> {
    if let Message::Assistant(assistant) = message {
        if !matches!(
            assistant.stop_reason,
            StopReason::Aborted | StopReason::Error
        ) && calculate_context_tokens(&assistant.usage) > 0
        {
            return Some(&assistant.usage);
        }
    }
    None
}

/// Every message variant carries an upstream `timestamp` (Unix ms).
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn message_timestamp(message: &Message) -> u64 {
    match message {
        Message::User(message) | Message::System(message) | Message::Developer(message) => {
            message.timestamp
        }
        Message::Assistant(message) => message.timestamp,
        Message::ToolResult(message) => message.timestamp,
    }
}

/// Upstream `getLastAssistantUsageInfo` (`estimate.ts:71-95`): scan forward,
/// keeping the newest prefix timestamp; an assistant usage only applies when
/// its own timestamp is at least that prefix timestamp. This rejects a usage
/// captured before a later-inserted prefix message (e.g. a compaction summary)
/// describes the current prefix.
///
/// System messages are prompt state, not conversation: their timestamps record
/// when the prompt/declaration was materialized (a tool declaration is stamped
/// `now_ms` on the request that first needs it), not a position in the
/// conversational prefix, and they carry no usage of their own. Counting them
/// would let a declaration inserted before a response invalidate that
/// response's usage — the print host's threshold check then missed the very
/// usage its next request had just produced.
fn last_assistant_usage_info<M: MessageSequence + ?Sized>(messages: &M) -> Option<(usize, &Usage)> {
    let mut latest_prefix_timestamp = 0u64;
    let mut usage_info: Option<(usize, &Usage)> = None;
    for index in 0..messages.message_count() {
        let message = messages.message_at(index);
        let timestamp = message_timestamp(message);
        if let Some(usage) = assistant_usage(message) {
            if timestamp >= latest_prefix_timestamp {
                usage_info = Some((index, usage));
            }
        }
        if !matches!(message, Message::System(_)) {
            latest_prefix_timestamp = latest_prefix_timestamp.max(timestamp);
        }
    }
    usage_info
}

/// Detailed result of [`estimate_context_tokens`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsageEstimate {
    /// Estimated total context tokens.
    pub tokens: u64,
    /// Tokens reported by the last assistant usage record.
    pub usage_tokens: u64,
    /// Estimated tokens of the messages trailing that usage record.
    pub trailing_tokens: u64,
    /// Index of the message the usage was taken from, when any.
    pub last_usage_index: Option<usize>,
}

/// Whether `ch` belongs to a CJK script (Han, Hiragana, Katakana, Hangul and
/// their punctuation/compatibility blocks).
fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF // Hangul Jamo
            | 0x2E80..=0x2FFF // CJK radicals / Kangxi
            | 0x3000..=0x303F // CJK symbols and punctuation
            | 0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3130..=0x318F // Hangul compatibility Jamo
            | 0x31F0..=0x31FF // Katakana phonetic extensions
            | 0x3400..=0x4DBF // CJK Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xA960..=0xA97F // Hangul Jamo Extended-A
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xD7B0..=0xD7FF // Hangul Jamo Extended-B
            | 0xF900..=0xFAFF // CJK compatibility ideographs
            | 0xFE30..=0xFE4F // CJK compatibility forms
            | 0xFF00..=0xFFEF // Halfwidth/fullwidth forms
            | 0x1AFF0..=0x1B16F // Kana supplement / extended
            | 0x20000..=0x2FA1F // CJK Extensions B–F
            | 0x30000..=0x3134F // CJK Extension G
    )
}

/// Whether `ch` is an emoji / pictographic symbol (charged at [`EMOJI_UNITS`]).
fn is_emoji(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1F000..=0x1FAFF // emoji, pictographs, regional indicators
            | 0x2600..=0x27BF // misc symbols / dingbats
    )
}

/// Whether `ch` is a non-emoji symbol/punctuation outside ASCII
/// (charged at [`SYMBOL_UNITS`]).
fn is_symbol(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    if is_emoji(ch) || is_cjk(ch) {
        return false;
    }
    matches!(
        ch as u32,
        0x2000..=0x206F // general punctuation
            | 0x2070..=0x209F // super/subscripts
            | 0x20A0..=0x20CF // currency symbols
            | 0x2100..=0x214F // letterlike symbols
            | 0x2150..=0x218F // number forms
            | 0x2190..=0x21FF // arrows
            | 0x2200..=0x22FF // mathematical operators
            | 0x2300..=0x23FF // misc technical
            | 0x2460..=0x24FF // enclosed alphanumerics
            | 0x2500..=0x259F // box drawing / block elements
            | 0x25A0..=0x25FF // geometric shapes
            | 0x2900..=0x297F // supplemental arrows-B
    )
}

/// Quarter-token units of one character (see the module docs).
pub fn char_token_units(ch: char) -> u64 {
    if ch.is_ascii() {
        ASCII_UNITS
    } else if is_cjk(ch) {
        CJK_UNITS
    } else if is_emoji(ch) {
        EMOJI_UNITS
    } else if is_symbol(ch) {
        SYMBOL_UNITS
    } else {
        OTHER_UNITS
    }
}

/// Quarter-token weight of `text` under the shared Unicode-aware estimator.
/// Zero-width joiner/variation selectors contribute nothing (they ride along
/// with the emoji that owns them).
///
/// ASCII fast path: every ASCII char is [`ASCII_UNITS`] (1) and ASCII chars
/// equal bytes, so the sum is just the byte length. `str::is_ascii` is
/// word/SIMD-vectorised, and this function is the per-byte inner loop of
/// every estimate the compaction trigger, cut-point selection and cost
/// projection run per turn (measured on the endurance script: pure-ASCII
/// transcripts dominate, and the char `match` costs ~10x the vectorised
/// scan). Non-ASCII text takes the exact same per-char path as before —
/// the returned value is identical for every input.
pub fn text_token_units(text: &str) -> u64 {
    if text.is_ascii() {
        return text.len() as u64;
    }
    text.chars()
        .map(|ch| match ch as u32 {
            0x200D | 0xFE0E | 0xFE0F => 0,
            _ => char_token_units(ch),
        })
        .sum()
}

/// The per-text weight function an estimator runs. [`text_token_units`] is
/// the Unicode-aware production weight; [`text_pi_units`] is upstream pi's
/// compaction weight.
pub type TextUnitsFn = fn(&str) -> u64;

/// pi's compaction estimate weight of `text`: one unit per UTF-16 code unit
/// (upstream `String.length`), so `ceil(units / 4)` is exactly upstream
/// `Math.ceil(text.length / 4)` (`compaction/compaction.ts:298-346`). CJK
/// counts like ASCII — pi's compaction estimator has no script weighting, so
/// a Chinese transcript must not compact four times earlier than it does
/// upstream. This weight is for the COMPACTION decision only; the request
/// path's conservative clamp keeps [`text_token_units`].
pub fn text_pi_units(text: &str) -> u64 {
    // ASCII fast path: every ASCII char is exactly one UTF-16 code unit, and
    // ASCII chars equal bytes, so the sum is the byte length. `str::is_ascii`
    // is word/SIMD-vectorised; the UTF-16 iterator costs ~2.8x per MB on the
    // pure-ASCII transcripts that dominate, and this weight runs per message
    // in every compaction cut-point/chunking estimate. Non-ASCII takes the
    // unchanged iterator (`encode_utf16` is 2x faster than `chars()` +
    // `len_utf16` on CJK, measured in `token_bench_breakdown`), so the
    // returned value is identical for every input.
    if text.is_ascii() {
        return text.len() as u64;
    }
    // Non-ASCII keeps the iterator the compiler already vectorises well
    // (`encode_utf16` is 2x faster than `chars() + len_utf16` on CJK, measured
    // in `token_bench_breakdown`); the sum is the same either way.
    text.encode_utf16().count() as u64
}

/// Normal (4 chars/token for ASCII) token estimate of `text`.
pub fn estimate_text_tokens(text: &str) -> u64 {
    ceil_units(text_token_units(text))
}

/// Conservative (`3.5 chars/token` for ASCII) token estimate of `text`.
pub fn estimate_text_tokens_conservative(text: &str) -> u64 {
    ceil_units_conservative(text_token_units(text))
}

/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn ceil_units(units: u64) -> u64 {
    units.div_ceil(4)
}

/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn ceil_units_conservative(units: u64) -> u64 {
    (units as f64 / 3.5).ceil() as u64
}

/// Quarter-token weight of user-side content (upstream
/// `estimateTextAndImageContentChars`): text blocks contribute their weighted
/// length, image blocks a fixed [`ESTIMATED_IMAGE_CHARS`] ASCII characters,
/// everything else nothing.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn estimate_text_and_image_units(content: &[ContentBlock]) -> u64 {
    estimate_text_and_image_units_with(content, text_token_units)
}

/// [`estimate_text_and_image_units`] with an explicit text weight
/// ([`TextUnitsFn`]; the compaction paths pass [`text_pi_units`]).
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn estimate_text_and_image_units_with(
    content: &[ContentBlock],
    text_units: TextUnitsFn,
) -> u64 {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text_units(&text.text),
            ContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS as u64,
            _ => 0,
        })
        .sum()
}

/// Quarter-token weight of the request's leading prompt state: the prompt text
/// plus the JSON-serialized tool declarations.
///
/// `Context.system_prompt` and `Context.tools` live outside `messages` in pir,
/// while upstream folds them into a leading system message before the provider
/// sees the context. Callers that estimate a request must add this prefix
/// exactly when the message list does not already carry a usage record (a
/// usage record includes the leading prompt).
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn prompt_token_units(system_prompt: Option<&str>, tools: Option<&[Tool]>) -> u64 {
    prompt_token_units_with(system_prompt, tools, text_token_units)
}

/// [`prompt_token_units`] with an explicit text weight.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn prompt_token_units_with(
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
    text_units: TextUnitsFn,
) -> u64 {
    let prompt_units = system_prompt.map_or(0, text_units);
    prompt_units.saturating_add(tool_declaration_units_with(tools, text_units))
}

/// Quarter-token weight of a tool declaration list, JSON-serialized exactly as
/// the request's `tools[]` field carries it.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn tool_declaration_units(tools: Option<&[Tool]>) -> u64 {
    tool_declaration_units_with(tools, text_token_units)
}

/// [`tool_declaration_units`] with an explicit text weight.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn tool_declaration_units_with(tools: Option<&[Tool]>, text_units: TextUnitsFn) -> u64 {
    tools
        .filter(|tools| !tools.is_empty())
        .and_then(|tools| serde_json::to_string(tools).ok())
        .map_or(0, |json| text_units(&json))
}

/// Whether the newest system message already carries `prompt` verbatim in its
/// text blocks or its named prompt sections.
///
/// pir keeps the prompt in `Context::system_prompt` and its session system
/// entries have empty `content`/`sections`, so this is `false` for the normal
/// session-backed request and the prompt text is charged. A message that DOES
/// carry the prompt (an upstream-shaped checkpoint whose `sections` hold it, a
/// replayed initial system message) already pays for it inside
/// [`estimate_message_units`], and charging the out-of-band copy again would
/// count the prompt twice.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn system_describes_prompt(system: Option<&Message>, prompt: &str) -> bool {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return true;
    }
    let Some(Message::System(system)) = system else {
        return false;
    };
    let in_content = system
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(text) if text.text.contains(prompt)));
    in_content
        || system
            .sections
            .iter()
            .flat_map(|sections| sections.values())
            .flatten()
            .any(|text| text.contains(prompt))
}

/// Quarter-token weight of the request's tool declarations that the newest
/// system message does NOT already describe.
///
/// TOOL DECLARATIONS ARE COUNTED ONCE (PIR-BIN-070). A content floor charges
/// the newest system message in full via [`estimate_message_units`], whose
/// `Message::System` arm includes `toolsAdded` — the definitions the session
/// entry records and the request passes in `tools[]` are the same
/// declarations. Adding [`prompt_token_units`]' `tools` term on top charged
/// that block twice: measured at 790 tokens on a 3-tool allowlist
/// (`toolsAdded` 3 160 B vs wire `tools[]` 3 127 B) and 1 906 tokens on the
/// default 9-tool loadout, so the threshold fired 781 tokens early and
/// compacted 24 times over 26 turns where upstream compacted 8.
///
/// The wire is authoritative, so the request's `tools[]` stays charged and only
/// the names the newest system message already declares are subtracted. A
/// mid-run `declareToolChanges` delta declares a SUBSET of the live loadout, so
/// subtracting by name (rather than dropping the whole term) keeps the floor at
/// the full request size; conversely, an entry without a declaration record (a
/// prompt-only checkpoint after a resume) charges every tool. The subset is
/// weighed as its own JSON array (`[` + separators + `]`), which is exactly the
/// text the full array would carry for those entries, so the floor is never
/// below the real request.
///
/// `full_list_units` is the request's FULL tool-declaration weight
/// ([`tool_declaration_units`], array framing included) when the caller already
/// computed it: the `declared == None` branch charges the whole `tools[]`
/// array, so a caller that weighed that same array for the usage-grounded
/// estimate's prefix passes the value here and one request serializes the
/// declarations once instead of once per estimator. The declarations the
/// newest system message DOES carry still serialize their undeclared subset —
/// a different byte string, nothing to reuse.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn undeclared_tool_units(
    system: Option<&Message>,
    tools: Option<&[Tool]>,
    full_list_units: Option<u64>,
) -> u64 {
    undeclared_tool_units_with(system, tools, full_list_units, text_token_units)
}

/// [`undeclared_tool_units`] with an explicit text weight.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn undeclared_tool_units_with(
    system: Option<&Message>,
    tools: Option<&[Tool]>,
    full_list_units: Option<u64>,
    text_units: TextUnitsFn,
) -> u64 {
    let Some(tools) = tools.filter(|tools| !tools.is_empty()) else {
        return 0;
    };
    let declared = match system {
        Some(Message::System(system)) => system
            .tools_added
            .as_deref()
            .filter(|declared| !declared.is_empty()),
        _ => None,
    };
    let Some(declared) = declared else {
        return full_list_units
            .unwrap_or_else(|| tool_declaration_units_with(Some(tools), text_units));
    };
    let declared_names: BTreeSet<&str> = declared.iter().map(|tool| tool.name.as_str()).collect();
    let mut units = 0u64;
    let mut undeclared = 0u64;
    for tool in tools {
        if declared_names.contains(tool.name.as_str()) {
            continue;
        }
        units =
            units.saturating_add(serde_json::to_string(tool).map_or(0, |json| text_units(&json)));
        undeclared = undeclared.saturating_add(1);
    }
    if undeclared == 0 {
        return 0;
    }
    // Array framing: `[` + (n-1) separators + `]`.
    units.saturating_add(undeclared.saturating_add(1))
}

/// Quarter-token weight of the leading prompt state a content floor has NOT
/// already charged through the newest system message: the prompt text (unless
/// that message carries it — [`system_describes_prompt`]) plus only the tool
/// declarations it does not describe ([`undeclared_tool_units`]).
///
/// This is PIR-BIN-070's single-count rule, shared by both floor entry points
/// so the projected and the ephemeral bases can never diverge.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn request_floor_prompt_units(
    system: Option<&Message>,
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> u64 {
    request_floor_prompt_units_precomputed(system, system_prompt, tools, None, None)
}

/// [`request_floor_prompt_units`] with the request's prompt-text weight and
/// full tool-declaration weight already computed (`(prompt_text_units,
/// tool_list_units)`; see the projected-context pair entry point).
/// Identical numbers — the leading prompt is simply weighed once per request
/// instead of once per estimator.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn request_floor_prompt_units_precomputed(
    system: Option<&Message>,
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
    prompt_text_units: Option<u64>,
    tool_list_units: Option<u64>,
) -> u64 {
    request_floor_prompt_units_precomputed_with(
        system,
        system_prompt,
        tools,
        prompt_text_units,
        tool_list_units,
        text_token_units,
    )
}

/// [`request_floor_prompt_units_precomputed`] with an explicit text weight.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn request_floor_prompt_units_precomputed_with(
    system: Option<&Message>,
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
    prompt_text_units: Option<u64>,
    tool_list_units: Option<u64>,
    text_units_fn: TextUnitsFn,
) -> u64 {
    let text_units = system_prompt.map_or(0, |prompt| {
        if system_describes_prompt(system, prompt) {
            0
        } else {
            prompt_text_units.unwrap_or_else(|| text_units_fn(prompt))
        }
    });
    text_units.saturating_add(undeclared_tool_units_with(
        system,
        tools,
        tool_list_units,
        text_units_fn,
    ))
}

/// [`request_floor_prompt_units`] with pi's compaction text weight.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn request_floor_prompt_units_pi(
    system: Option<&Message>,
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> u64 {
    request_floor_prompt_units_precomputed_with(
        system,
        system_prompt,
        tools,
        None,
        None,
        text_pi_units,
    )
}

/// Estimated tokens of the request's leading prompt state: the prompt text
/// plus the JSON-serialized tool declarations, using the same Unicode-aware
/// estimator as the transcript.
pub fn estimate_prompt_tokens(system_prompt: Option<&str>, tools: Option<&[Tool]>) -> u64 {
    ceil_units(prompt_token_units(system_prompt, tools))
}

/// [`estimate_prompt_tokens`] under pi's compaction weight (`chars / 4`, CJK
/// included).
pub fn estimate_prompt_tokens_pi(system_prompt: Option<&str>, tools: Option<&[Tool]>) -> u64 {
    ceil_units(prompt_token_units_with(system_prompt, tools, text_pi_units))
}

/// [`estimate_prompt_tokens`] at the conservative 3.5-units-per-token rate.
pub fn estimate_prompt_tokens_conservative(
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> u64 {
    ceil_units_conservative(prompt_token_units(system_prompt, tools))
}

/// Add the leading prompt estimate (`system_prompt` + `tools`) to a
/// transcript estimate unless a usage record already covers the prompt (a
/// usage record includes the leading prompt).
pub fn add_request_prompt_prefix(
    estimate: &mut ContextUsageEstimate,
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) {
    if estimate.last_usage_index.is_none() {
        let prefix = estimate_prompt_tokens(system_prompt, tools);
        estimate.tokens = estimate.tokens.saturating_add(prefix);
        estimate.trailing_tokens = estimate.trailing_tokens.saturating_add(prefix);
    }
}

/// Estimate a full request from a message list plus the out-of-band leading
/// prompt ([`Context::system_prompt`] / [`Context::tools`]): the messages-only
/// [`estimate_context_tokens`] plus the prompt prefix exactly when the
/// transcript carries no usage record. Callers that genuinely need only the
/// transcript (e.g. summary chunking) keep using
/// [`estimate_context_tokens`].
pub fn estimate_request_messages_tokens(
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> ContextUsageEstimate {
    let mut estimate = estimate_context_tokens(messages);
    add_request_prompt_prefix(&mut estimate, system_prompt, tools);
    estimate
}

/// Estimate a full request [`Context`]: the transcript estimate plus the
/// leading prompt (`system_prompt` + `tools`) exactly when the transcript
/// carries no usage record (a usage record already includes the leading
/// prompt).
pub fn estimate_request_context_tokens(context: &Context) -> ContextUsageEstimate {
    estimate_request_messages_tokens(
        &context.messages,
        context.system_prompt.as_deref(),
        context.tools.as_deref(),
    )
}

/// [`estimate_request_context_tokens`] with the conservative 3.5
/// units/token rate — the variant the `max_tokens` clamp uses.
pub fn estimate_request_context_tokens_conservative(context: &Context) -> ContextUsageEstimate {
    let mut estimate = estimate_context_tokens_conservative(&context.messages);
    if estimate.last_usage_index.is_none() {
        let prefix = estimate_prompt_tokens_conservative(
            context.system_prompt.as_deref(),
            context.tools.as_deref(),
        );
        estimate.tokens = estimate.tokens.saturating_add(prefix);
        estimate.trailing_tokens = estimate.trailing_tokens.saturating_add(prefix);
    }
    estimate
}

/// Message-content token floor that deliberately IGNORES usage records, plus
/// the newest system message that floor charged in full (the caller needs it to
/// avoid charging the request's leading prompt a second time).
///
/// A provider usage record is normally the exact size of the request that
/// produced it, but it can be stale, bogus, or (in mocked/relay setups) far
/// below the transcript actually sent. The compaction trigger takes the
/// maximum of the usage-grounded estimate and this content floor so a large
/// transcript can never hide behind an understated usage chunk and disable
/// compaction forever.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn content_token_units<M: MessageSequence + ?Sized>(messages: &M) -> (u64, Option<&Message>) {
    let mut units = 0u64;
    let mut current_system: Option<&Message> = None;
    for index in 0..messages.message_count() {
        let message = messages.message_at(index);
        if matches!(message, Message::System(_)) {
            // Like the stale-usage branch above: only the CURRENT system
            // message (the last one) is prompt state; older checkpoints'
            // system replays are history.
            current_system = Some(message);
        } else {
            units = units.saturating_add(estimate_message_units(message));
        }
    }
    if let Some(system) = current_system {
        units = units.saturating_add(estimate_message_units(system));
    }
    (units, current_system)
}

/// [`estimate_request_messages_tokens`] ignoring any usage record: the
/// content-derived token floor of the request (messages + leading prompt).
///
/// The leading prompt is charged ONCE (PIR-BIN-070): when the newest system
/// message in `messages` records its tool declarations, the request's
/// `tools[]` contributes only the declarations that message does not
/// describe — otherwise the same block is charged both through the system
/// message and through `prompt_token_units`.
pub fn estimate_request_messages_tokens_floor(
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> u64 {
    let (units, system) = content_token_units(messages);
    ceil_units(units.saturating_add(request_floor_prompt_units(system, system_prompt, tools)))
}

/// Quarter-token weight of a single message, before the final rounding.
///
/// A system message counts its text/image content PLUS its named prompt
/// sections and its declared tool definitions, exactly like upstream
/// (`estimateTokens`'s `system` case: every non-null section's length plus
/// `JSON.stringify(toolsAdded).length`). Leaving those out under-estimated a
/// session whose prompt is mostly tool declarations, so a compaction could
/// trigger late; `toolsRemoved` is not counted upstream either.
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn estimate_message_units(message: &Message) -> u64 {
    estimate_message_units_with(message, text_token_units)
}

/// [`estimate_message_units`] with an explicit text weight (the compaction
/// paths pass [`text_pi_units`], which reproduces upstream's `chars / 4`
/// compaction estimate including CJK).
/// Internal estimator step shared with the compaction crate.
#[doc(hidden)]
pub fn estimate_message_units_with(message: &Message, text_units: TextUnitsFn) -> u64 {
    match message {
        Message::System(system) => {
            let sections: u64 = system
                .sections
                .iter()
                .flat_map(|sections| sections.values())
                .filter_map(|text| text.as_ref())
                .map(|text| text_units(text))
                .sum();
            let tools = system
                .tools_added
                .as_ref()
                .and_then(|tools| serde_json::to_string(tools).ok())
                .map_or(0, |json| text_units(&json));
            estimate_text_and_image_units_with(&system.content, text_units) + sections + tools
        }
        Message::User(user) | Message::Developer(user) => {
            estimate_text_and_image_units_with(&user.content, text_units)
        }
        Message::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text_units(&text.text),
                ContentBlock::Thinking(thinking) => text_units(&thinking.thinking),
                ContentBlock::ToolCall(call) => {
                    let arguments = serde_json::to_string(&call.arguments).unwrap_or_default();
                    text_units(&call.name) + text_units(&arguments)
                }
                _ => 0,
            })
            .sum(),
        Message::ToolResult(result) => {
            estimate_text_and_image_units_with(&result.content, text_units)
        }
    }
}

// Estimator internals below are `pub` because the engine's compaction module
// composes the same per-message weights (its projected-context estimator must
// produce identical numbers). They are not part of the documented surface: the
// crate root re-exports them under `#[doc(hidden)]`.

/// Estimate the token count of a single message with the shared Unicode-aware
/// estimator (CJK ≈1 token/char, ASCII ≈4 chars/token).
pub fn estimate_message_tokens(message: &Message) -> u64 {
    ceil_units(estimate_message_units(message))
}

/// [`estimate_message_tokens`] with an explicit text weight
/// ([`estimate_message_tokens_pi`] is the compaction-parity shortcut).
pub fn estimate_message_tokens_with(message: &Message, text_units: TextUnitsFn) -> u64 {
    ceil_units(estimate_message_units_with(message, text_units))
}

/// The compaction estimate of one message under upstream pi's rule: per-role
/// character length (UTF-16 code units, images as
/// [`ESTIMATED_IMAGE_CHARS`]) divided by 4 and rounded up, CJK included.
/// This is exactly `compaction/compaction.ts::estimateTokens`.
pub fn estimate_message_tokens_pi(message: &Message) -> u64 {
    estimate_message_tokens_with(message, text_pi_units)
}

/// [`estimate_message_tokens`] at the conservative 3.5-units-per-token rate.
pub fn estimate_message_tokens_conservative(message: &Message) -> u64 {
    ceil_units_conservative(estimate_message_units(message))
}

/// Borrowed message-sequence view: either a contiguous owned message slice or
/// a slice of message references (a projection's virtual concatenation of
/// projected-entry messages plus a not-yet-projected context tail, or a
/// borrowed summarization span). ONE estimator/serializer implementation runs
/// over both — no message is cloned to walk a span.
pub trait MessageSequence {
    fn message_count(&self) -> usize;
    fn message_at(&self, index: usize) -> &Message;

    fn is_empty(&self) -> bool {
        self.message_count() == 0
    }
}

impl MessageSequence for [Message] {
    fn message_count(&self) -> usize {
        self.len()
    }
    fn message_at(&self, index: usize) -> &Message {
        &self[index]
    }
}

impl MessageSequence for [&Message] {
    fn message_count(&self) -> usize {
        self.len()
    }
    fn message_at(&self, index: usize) -> &Message {
        self[index]
    }
}

/// Estimate context tokens from messages, using the last assistant usage when
/// available. Messages after the last usage record are estimated with
/// [`estimate_message_tokens`] (upstream `estimateContextTokens`).
///
/// The usage scan is upstream's `getLastAssistantUsageInfo`
/// (`packages/ai/src/utils/estimate.ts:71-95`): a forward scan guarded by the
/// newest prefix timestamp. An assistant usage only applies when its message
/// timestamp is at least the newest timestamp seen so far, so a compaction
/// summary inserted after a response invalidates that response's usage for
/// the current prefix. (The earlier reverse scan was wrong: upstream does
/// have this guard.) Callers that need a post-compaction check still apply
/// the projection-level invalidation in the compaction module's
/// projected-context estimate (compaction.ts:227-262).
pub fn estimate_context_tokens(messages: &[Message]) -> ContextUsageEstimate {
    estimate_context_tokens_over(messages, false)
}

/// [`estimate_context_tokens`] at the conservative 3.5-units-per-token rate.
pub fn estimate_context_tokens_conservative(messages: &[Message]) -> ContextUsageEstimate {
    estimate_context_tokens_over(messages, true)
}

/// [`estimate_context_tokens`] over any borrowed [`MessageSequence`]: the same
/// estimate with no message materialization. The projection estimator feeds it
/// the entry messages plus the live context tail as one virtual sequence.
pub fn estimate_context_tokens_over<M: MessageSequence + ?Sized>(
    messages: &M,
    conservative: bool,
) -> ContextUsageEstimate {
    let usage_info = last_assistant_usage_info(messages);

    let Some((index, usage)) = usage_info else {
        // No usage record describes this context: estimate the WHOLE context
        // by weighted units and round once. Rounding per message instead
        // adds up to a token of rounding slack per message, systematically
        // inflating a long transcript; the context is a single token budget.
        let units: u64 = (0..messages.message_count())
            .map(|i| estimate_message_units(messages.message_at(i)))
            .sum();
        let estimated = if conservative {
            ceil_units_conservative(units)
        } else {
            ceil_units(units)
        };
        return ContextUsageEstimate {
            tokens: estimated,
            usage_tokens: 0,
            trailing_tokens: estimated,
            last_usage_index: None,
        };
    };

    let usage_tokens = calculate_context_tokens(usage);
    let trailing_tokens: u64 = (index + 1..messages.message_count())
        .map(|i| {
            let message = messages.message_at(i);
            if conservative {
                estimate_message_tokens_conservative(message)
            } else {
                estimate_message_tokens(message)
            }
        })
        .sum();
    ContextUsageEstimate {
        tokens: usage_tokens.saturating_add(trailing_tokens),
        usage_tokens,
        trailing_tokens,
        last_usage_index: Some(index),
    }
}

/// [`estimate_context_tokens_over`] under upstream pi's COMPACTION weight:
/// per-message `ceil(chars / 4)` (CJK included) summed, exactly
/// `estimateContextTokens` in `compaction/compaction.ts:193-224`. The request
/// path keeps the Unicode-aware estimate; only the compaction decision uses
/// this one.
pub fn estimate_context_tokens_over_pi<M: MessageSequence + ?Sized>(
    messages: &M,
) -> ContextUsageEstimate {
    let usage_info = last_assistant_usage_info(messages);
    let tokens_at = |index: usize| estimate_message_tokens_pi(messages.message_at(index));
    let Some((index, usage)) = usage_info else {
        let tokens: u64 = (0..messages.message_count()).map(tokens_at).sum();
        return ContextUsageEstimate {
            tokens,
            usage_tokens: 0,
            trailing_tokens: tokens,
            last_usage_index: None,
        };
    };
    let usage_tokens = calculate_context_tokens(usage);
    let trailing_tokens: u64 = (index + 1..messages.message_count()).map(tokens_at).sum();
    ContextUsageEstimate {
        tokens: usage_tokens.saturating_add(trailing_tokens),
        usage_tokens,
        trailing_tokens,
        last_usage_index: Some(index),
    }
}

/// [`estimate_request_context_tokens`] under pi's compaction weight: the
/// transcript estimate plus the leading prompt when no usage record covers it
/// (a usage record includes the prompt).
pub fn estimate_request_context_tokens_pi(context: &Context) -> ContextUsageEstimate {
    let mut estimate = estimate_context_tokens_over_pi(context.messages.as_slice());
    if estimate.last_usage_index.is_none() {
        let prefix = ceil_units(prompt_token_units_with(
            context.system_prompt.as_deref(),
            context.tools.as_deref(),
            text_pi_units,
        ));
        estimate.tokens = estimate.tokens.saturating_add(prefix);
        estimate.trailing_tokens = estimate.trailing_tokens.saturating_add(prefix);
    }
    estimate
}

// ---------------------------------------------------------------------------
// Compaction settings + result data types
// ---------------------------------------------------------------------------
//
// These live here, not behind a `compaction` feature, because
// `AgentSessionConfig` names `Option<CompactionConfig>` at every one of its 275
// construction sites: keeping the type available means a build with the
// subsystem compiled out changes no call site's shape, only its behaviour.

/// Compaction settings (upstream `CompactionSettings` / pi
/// `settings.compaction`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    /// Whether automatic compaction is enabled.
    pub enabled: bool,
    /// Token head-room reserved for the next model response (upstream
    /// `reserveTokens`).
    pub reserve_tokens: u64,
    /// Approximate token budget kept verbatim at the tail of the context
    /// (upstream `keepRecentTokens`).
    pub keep_recent_tokens: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
        }
    }
}

impl CompactionConfig {
    /// The keep-recent budget actually usable for a cut on `context_window`.
    ///
    /// The upstream default (20 000) can exceed the whole window of a small
    /// model (e.g. 8 192 or 2 000 tokens). The cut-point search only exhausts
    /// its budget when the transcript itself exceeds `keep_recent_tokens`, so
    /// such a session always reported "nothing to compact" even while its
    /// request was already over the window. Capping the retained tail at half
    /// the window guarantees a cut becomes possible while leaving the other
    /// half for the summary, the prompt/tool declarations, and the response
    /// reserve.
    pub fn effective_keep_recent_tokens(&self, context_window: u64) -> u64 {
        self.keep_recent_tokens
            .min((context_window.max(1) / 2).max(1))
    }
}

/// Result of a successful compaction (upstream `CompactionResult`, plus the
/// fields pir's callers need to rebuild the live context).
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionResult {
    /// The generated summary text (including the formatted file-operation
    /// sections and the split-turn context block, like upstream).
    pub summary: String,
    /// Estimated context tokens before compaction.
    pub tokens_before: u64,
    /// Usage from the summarizer call(s), when the response carried one.
    pub usage: Usage,
    /// Index into the summarized message list where the kept messages start
    /// (surfaces as the RPC `firstKeptIndex`).
    pub first_kept_index: usize,
    /// Session entry id of the first kept entry (upstream
    /// `firstKeptEntryId`). `None` when the cut lands on a not-yet-persisted
    /// message (the compaction entry then stores its own id: self-retaining)
    /// or when there is no session storage.
    pub first_kept_entry_id: Option<String>,
    /// Messages kept verbatim after the cut point (upstream reloads them from
    /// the session; pir returns them so the caller can rebuild the context).
    pub retained_tail: Vec<Message>,
    /// Files only read (never modified) by the summarized span (upstream
    /// `details.readFiles`).
    pub read_files: Vec<String>,
    /// Files read AND written/edited by the summarized span (upstream
    /// `details.modifiedFiles`).
    pub modified_files: Vec<String>,
}

/// Check whether compaction should trigger for this context: `contextTokens >
/// contextWindow - reserveTokens` (upstream `shouldCompact`).
///
/// The estimate is the FULL request: transcript messages plus the context's
/// out-of-band `system_prompt` and `tools` when no usage record covers them.
///
/// The predicate lives here rather than in the compaction module because it is
/// a pure function of the estimator plus two settings scalars — a host that
/// compiles compaction out still reports its context usage with the same
/// numbers. `enabled` / `reserve_tokens` are the caller's
/// `CompactionConfig` fields; `CompactionConfig` itself stays with the
/// compaction feature.
pub fn should_compact(
    context: &Context,
    context_window: u64,
    reserve_tokens: u64,
    enabled: bool,
) -> bool {
    should_compact_tokens(
        estimate_request_context_tokens(context).tokens,
        context_window,
        reserve_tokens,
        enabled,
    )
}

/// [`should_compact`] over a precomputed token count (upstream
/// `shouldCompact(contextTokens, contextWindow, settings)`).
pub fn should_compact_tokens(
    context_tokens: u64,
    context_window: u64,
    reserve_tokens: u64,
    enabled: bool,
) -> bool {
    if !enabled || context_window == 0 {
        return false;
    }
    context_tokens > context_window.saturating_sub(reserve_tokens)
}

#[cfg(test)]
mod depth_bench {
    //! Measurement-only harness for the per-turn token estimators at
    //! single-conversation depth (~1000 turns). Ignored by default; run with
    //! `cargo test -p pir-ai-types --lib tokens::depth_bench -- --ignored --nocapture`.
    //!
    //! The estimator functions are pure, so this bench is the before/after
    //! instrument for changes in this file: it builds the same message list
    //! the depth harness generates (user + assistant tool call + tool result
    //! per turn) and times each production entry point once per turn.

    use super::*;
    use std::time::Instant;

    fn turn_messages(index: usize, filler: usize) -> Vec<Message> {
        let user_text = format!(
            "Turn {index}: inspect module src/module_{}.rs and explain why the assertion fails. ",
            index % 40
        ) + &"Walk the call chain from the entry point down to the helper; "
            .repeat(filler / 70);
        let assistant = serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": format!(
                    "Reading module_{}.rs to locate the failing assertion. The total is \
                     accumulated before the fallible step, so the expected value differs. ",
                    index % 40) + &"I will compare the two branches. ".repeat(filler / 40)},
                {"type": "toolCall", "id": format!("call_{index:04}"), "name": "read",
                 "arguments": {"path": format!("src/module_{}.rs", index % 40),
                               "offset": (index % 700) + 1, "limit": 120}},
            ],
            "api": "openai-completions",
            "provider": "gjl",
            "model": "deepseek-v4.1-flash-1017",
            "usage": {
                "input": 900 + index * 260, "output": 48,
                "cacheRead": 0, "cacheWrite": 0, "reasoning": 0,
                "totalTokens": 948 + index * 260,
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0,
                         "cacheWrite": 0.0, "total": 0.0},
            },
            "stopReason": "toolUse",
            "timestamp": 1_798_300_000_000u64 + index as u64,
        });
        let result = serde_json::json!({
            "role": "toolResult",
            "toolCallId": format!("call_{index:04}"),
            "toolName": "read",
            "content": [{"type": "text", "text":
                "  1  pub fn accumulate(values: &[u64]) -> u64 {\n  2      let mut total = 0;\n"
                    .to_string()
                + &"     // context: the fallible conversion below can swallow a partial sum. "
                    .repeat(filler / 80)}],
            "isError": false,
            "durationMs": 9,
            "timestamp": 1_798_300_000_000u64 + index as u64,
        });
        let user = serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": user_text}],
            "timestamp": 1_798_300_000_000u64 + index as u64,
        });
        [user, assistant, result]
            .iter()
            .map(|value| serde_json::from_value(value.clone()).expect("message fixture"))
            .collect()
    }

    fn transcript(turns: usize, filler: usize) -> Vec<Message> {
        let mut messages = Vec::with_capacity(turns * 3);
        for index in 0..turns {
            messages.extend(turn_messages(index, filler));
        }
        messages
    }

    fn text_bytes(message: &Message) -> usize {
        let blocks = match message {
            Message::User(m) | Message::System(m) | Message::Developer(m) => &m.content,
            Message::Assistant(m) => &m.content,
            Message::ToolResult(m) => &m.content,
        };
        blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.text.len(),
                ContentBlock::Thinking(thinking) => thinking.thinking.len(),
                _ => 0,
            })
            .sum()
    }

    fn best_ms(mut run: impl FnMut() -> u64, reps: usize) -> f64 {
        let mut best = f64::MAX;
        for _ in 0..reps {
            let started = Instant::now();
            std::hint::black_box(run());
            best = best.min(started.elapsed().as_secs_f64() * 1000.0);
        }
        best
    }

    #[test]
    fn text_pi_units_equals_utf16_length_for_every_script() {
        // The ASCII fast path must be invisible: pi's compaction weight is the
        // UTF-16 code-unit count of the text for every character class.
        for text in [
            "",
            "ascii only 123 !@#",
            "汉字仮名한글",
            "café naïve résumé",
            "emoji 😀🧑‍🚀🎉",
            "a\u{200d}b\u{fe0f}",
            "𝕳𝖊𝖑𝖑𝖔 (astral)",
        ] {
            assert_eq!(
                text_pi_units(text),
                text.encode_utf16().count() as u64,
                "{text:?}"
            );
        }
        let mixed = "abc".repeat(1000) + &"汉字".repeat(500) + &"😀".repeat(100);
        assert_eq!(text_pi_units(&mixed), mixed.encode_utf16().count() as u64);
    }

    #[test]
    #[ignore = "measurement harness; run explicitly with --nocapture"]
    fn token_bench_breakdown() {
        let turns: usize = std::env::var("PIR_BENCH_TURNS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000);
        let messages = transcript(turns, 360);
        let transcript_bytes: usize = messages.iter().map(text_bytes).sum();
        let prompt = "system prompt ".repeat(250);
        let replays = 5;
        println!(
            "[bench] turns={turns} messages={} text_bytes={transcript_bytes}",
            messages.len()
        );

        let floor = best_ms(
            || estimate_request_messages_tokens_floor(&messages, Some(&prompt), None),
            replays,
        );
        let conservative = best_ms(
            || estimate_context_tokens_conservative(&messages).tokens,
            replays,
        );
        let normal = best_ms(|| estimate_context_tokens(&messages).tokens, replays);
        let pi = best_ms(
            || estimate_context_tokens_over_pi(messages.as_slice()).tokens,
            replays,
        );
        let wire = best_ms(
            || serde_json::to_vec(&messages).expect("serialize").len() as u64,
            replays,
        );
        // No-usage worst case for the usage-grounded estimators (every message
        // walks text): strip usage from the assistant messages.
        let stripped: Vec<Message> = messages
            .iter()
            .map(|message| match message {
                Message::Assistant(assistant) => {
                    let mut assistant = assistant.clone();
                    assistant.usage = Usage::default();
                    Message::Assistant(assistant)
                }
                other => other.clone(),
            })
            .collect();
        let stripped_est = best_ms(|| estimate_context_tokens(&stripped).tokens, replays);

        let ascii = "abcdefghij".repeat(transcript_bytes / 10);
        let cjk = "汉字仮名한글".repeat(transcript_bytes / 12);
        let pi_ascii = best_ms(|| text_pi_units(&ascii), 20);
        let uni_ascii = best_ms(|| text_token_units(&ascii), 20);
        let pi_cjk = best_ms(|| text_pi_units(&cjk), 20);
        let uni_cjk = best_ms(|| text_token_units(&cjk), 20);

        println!("[bench] floor_estimate            {floor:.3} ms");
        println!("[bench] estimate_conservative     {conservative:.3} ms");
        println!("[bench] estimate_normal           {normal:.3} ms");
        println!("[bench] estimate_pi               {pi:.3} ms");
        println!("[bench] estimate_no_usage         {stripped_est:.3} ms");
        println!("[bench] wire_serialize            {wire:.3} ms");
        println!(
            "[bench] text_pi_units    ascii {pi_ascii:.3} ms ({} MB)",
            ascii.len() / 1_000_000
        );
        println!("[bench] text_token_units ascii {uni_ascii:.3} ms");
        println!(
            "[bench] text_pi_units    cjk   {pi_cjk:.3} ms ({} MB)",
            cjk.len() / 1_000_000
        );
        println!("[bench] text_token_units cjk   {uni_cjk:.3} ms");
    }
}
