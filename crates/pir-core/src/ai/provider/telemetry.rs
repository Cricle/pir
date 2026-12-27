use super::*;

//
// The upstream schema (`AI_TELEMETRY_SCHEMA`) is one `pi.ai.request` span per
// logical request — provider/model/api attributes, `pi.ai.first_chunk` and
// `pi.ai.block` events, terminal usage/cost attributes, and the
// request/first-chunk duration histograms plus the token and fractional USD
// cost counters. pir's portable telemetry core (W10-H) provides the
// span/metric/propagation surface; this section is the integration into the
// AI dispatch path.

/// Span name for one logical model request (upstream `pi.ai.request`).
pub const AI_REQUEST_SPAN_NAME: &str = "pi.ai.request";
/// First normalized stream event delivered.
pub const AI_FIRST_CHUNK_EVENT: &str = "pi.ai.first_chunk";
/// A completed content block; content is never recorded.
pub const AI_BLOCK_EVENT: &str = "pi.ai.block";
/// Logical request duration histogram, unit `ms`.
pub const AI_REQUEST_DURATION_METRIC: &str = "pi.ai.request.duration";
/// Time to the first normalized stream event histogram, unit `ms`.
pub const AI_FIRST_CHUNK_DURATION_METRIC: &str = "pi.ai.first_chunk.duration";
/// Reported model token usage counter, unit `token`.
pub const AI_TOKENS_METRIC: &str = "pi.ai.tokens";
/// Reported model cost counter, unit `USD` (upstream `pi.ai.cost`). USD
/// totals are fractional, so this instrument is the f64-valued
/// [`FloatCounter`](crate::telemetry::FloatCounter), not the integer
/// [`Counter`].
pub const AI_COST_METRIC: &str = "pi.ai.cost";

/// Per-request telemetry observer (upstream `observeModelRequest`).
///
/// Created only when [`StreamOptions::telemetry`] holds an enabled parent
/// span. The disabled path is `None`: no span is started, no instrument is
/// created, and the forwarding loops' per-event hook is one `Option` check.
pub(super) struct ModelRequestObserver {
    pub(super) span: Span,
    pub(super) started: Instant,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) first_chunk_seen: bool,
    /// Accumulated `toolcall_delta` length per content block (UTF-16 units,
    /// matching upstream `delta.length`), emitted on `toolcall_end`.
    pub(super) tool_chars: BTreeMap<usize, u64>,
    pub(super) request_duration: Histogram,
    pub(super) first_chunk_duration: Histogram,
    pub(super) tokens: Counter,
    pub(super) cost: crate::telemetry::FloatCounter,
    pub(super) finished: bool,
}

impl ModelRequestObserver {
    pub(super) fn start(model: &Model, options: &StreamOptions) -> Option<Self> {
        // A noop parent span means no adapter is installed: stay on the
        // disabled path rather than allocating a span node that records
        // nothing.
        let parent = options.telemetry.as_ref().filter(|span| !span.is_noop())?;
        let telemetry = parent.telemetry();
        let mut attributes = Attributes::new()
            .with("provider", model.provider.clone())
            .with("model", model.id.clone())
            .with("api", model.api.clone());
        if let Some(reasoning) = options.reasoning {
            attributes.insert("reasoning", reasoning.wire_key());
        }
        // Child of the caller's context span on the same recorder (upstream
        // `createTypedSpanStarter(options.telemetry, …)`), so the request
        // joins the caller's trace and keeps its adapter capabilities.
        let span =
            parent.start_child(SpanOptions::new(AI_REQUEST_SPAN_NAME).with_attributes(attributes));
        Some(Self {
            span,
            started: Instant::now(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            first_chunk_seen: false,
            tool_chars: BTreeMap::new(),
            request_duration: telemetry.histogram(
                AI_REQUEST_DURATION_METRIC,
                &HistogramOptions::new()
                    .with_description("Logical request duration.")
                    .with_unit("ms"),
            ),
            first_chunk_duration: telemetry.histogram(
                AI_FIRST_CHUNK_DURATION_METRIC,
                &HistogramOptions::new()
                    .with_description("Time to the first normalized stream event.")
                    .with_unit("ms"),
            ),
            tokens: telemetry.counter(
                AI_TOKENS_METRIC,
                &InstrumentOptions::new()
                    .with_description("Reported model token usage.")
                    .with_unit("token"),
            ),
            cost: telemetry.float_counter(
                AI_COST_METRIC,
                &InstrumentOptions::new()
                    .with_description("Reported model cost.")
                    .with_unit("USD"),
            ),
            finished: false,
        })
    }

    /// Observe one normalized stream event (upstream `onEvent`).
    pub(super) fn observe(&mut self, event: &AssistantMessageEvent) {
        if self.finished {
            return;
        }
        if !self.first_chunk_seen {
            self.first_chunk_seen = true;
            self.span
                .add_event(AI_FIRST_CHUNK_EVENT, &Attributes::EMPTY);
            self.first_chunk_duration
                .record(self.elapsed_ms(), &self.identity_attributes());
        }
        match event {
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => self.record_block("text", *content_index, utf16_len(content), None),
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                ..
            } => self.record_block("thinking", *content_index, utf16_len(content), None),
            AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta,
                ..
            } => {
                let chars = self.tool_chars.entry(*content_index).or_insert(0);
                *chars = chars.saturating_add(utf16_len(delta));
            }
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                let chars = self.tool_chars.remove(content_index).unwrap_or(0);
                self.record_block(
                    "tool_call",
                    *content_index,
                    chars,
                    Some(tool_call.name.as_str()),
                );
            }
            AssistantMessageEvent::Done { message, .. }
            | AssistantMessageEvent::Error { error: message, .. } => {
                self.finish_with_message(message)
            }
            _ => {}
        }
    }

    /// Record a completed content block; block content is never captured.
    pub(super) fn record_block(
        &self,
        block_type: &'static str,
        index: usize,
        chars: u64,
        tool: Option<&str>,
    ) {
        let mut attributes = Attributes::new()
            .with("type", block_type)
            .with(
                "index",
                count_attr(u64::try_from(index).unwrap_or(u64::MAX)),
            )
            .with("chars", count_attr(chars));
        if let Some(tool) = tool {
            attributes.insert("tool", tool.to_owned());
        }
        self.span.add_event(AI_BLOCK_EVENT, &attributes);
    }

    /// Terminal event (upstream `onResult`): end attributes, bounded error
    /// status, one request-duration measurement, and the token counter.
    pub(super) fn finish_with_message(&mut self, message: &AssistantMessage) {
        if self.finished {
            return;
        }
        self.finished = true;
        let stop = message.stop_reason.to_string();
        let mut attributes = Attributes::new();
        attributes.insert("stop", stop.clone());
        attributes.insert("usage.input", count_attr(message.usage.input));
        attributes.insert("usage.output", count_attr(message.usage.output));
        attributes.insert("usage.cache_read", count_attr(message.usage.cache_read));
        attributes.insert("usage.cache_write", count_attr(message.usage.cache_write));
        attributes.insert("cost.total", message.usage.cost.total);
        if let Some(response_id) = &message.response_id {
            attributes.insert("response.id", response_id.clone());
        }
        self.span.set_attributes(&attributes);
        if message.stop_reason == StopReason::Error {
            // Bounded error status (upstream `errorMessage?.slice(0, 500)`).
            let error = message
                .error_message
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(500)
                .collect::<String>();
            self.span.set_status(&SpanStatus::Error {
                error: Some(SpanError::new("provider_error", error)),
            });
        }
        let mut stop_attributes = self.identity_attributes();
        stop_attributes.insert("stop", stop);
        self.request_duration
            .record(self.elapsed_ms(), &stop_attributes);

        let identity = self.identity_attributes();
        self.tokens
            .add(message.usage.input, &identity.clone().with("kind", "input"));
        self.tokens.add(
            message.usage.output,
            &identity.clone().with("kind", "output"),
        );
        self.tokens.add(
            message.usage.cache_read,
            &identity.clone().with("kind", "cache_read"),
        );
        self.tokens.add(
            message.usage.cache_write,
            &identity.clone().with("kind", "cache_write"),
        );
        // Upstream records `pi.ai.cost` (unit USD) through a numeric counter;
        // the value is fractional, so it goes through the f64-valued
        // `FloatCounter` instead of the integer token counter.
        self.cost.add(message.usage.cost.total, &identity);
        self.span.end();
    }

    /// End the span without a terminal message (upstream
    /// `observeResult(undefined)`): no duration histogram is recorded.
    pub(super) fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.span.end();
    }

    pub(super) fn identity_attributes(&self) -> Attributes {
        Attributes::new()
            .with("provider", self.provider.clone())
            .with("model", self.model.clone())
    }

    pub(super) fn elapsed_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }
}

/// Inject the request span's W3C trace context into provider request headers
/// (upstream spans expose `propagation.inject(span)`).
///
/// `None`/invalid context is the disabled path: the caller's header set is
/// returned untouched, with no allocation and no header added. The W3C
/// `traceparent`/`tracestate` rendering is [`W3cPropagator`]'s — this function
/// never parses or formats trace context itself.
pub fn inject_trace_headers(
    headers: Option<ProviderHeaders>,
    context: Option<&TraceContext>,
) -> Option<ProviderHeaders> {
    // No collector is wired in this build, so a request leaves with no trace
    // header. The early return is before every allocation, which is also the
    // cheapest path.
    if !cfg!(feature = "otel") {
        return headers;
    }
    let Some(context) = context.filter(|context| context.is_valid()) else {
        return headers;
    };
    // `Carrier` and `ProviderHeaders` are both `BTreeMap<String, String>`.
    let mut carrier = ProviderHeaders::new();
    if !W3cPropagator.inject(context, &mut carrier) {
        return headers;
    }
    let mut headers = headers.unwrap_or_default();
    headers.extend(carrier);
    Some(headers)
}

/// Read the W3C trace context a caller sent on provider headers (the extract
/// half of propagation; upstream `TelemetryPropagation.extract`).
///
/// `None` when no valid `traceparent` is present. A host can turn this into a
/// parent [`Span`] via
/// [`Telemetry::start_span`](crate::telemetry::Telemetry::start_span) with
/// [`SpanOptions::with_parent`].
pub fn extract_trace_context(headers: &ProviderHeaders) -> Option<TraceContext> {
    W3cPropagator.extract(headers)
}

/// JS `String.length` semantics (UTF-16 code units), matching the upstream
/// `chars` event attribute.
pub(super) fn utf16_len(value: &str) -> u64 {
    u64::try_from(value.encode_utf16().count()).unwrap_or(u64::MAX)
}

/// u64 counter value as a telemetry attribute.
pub(super) fn count_attr(value: u64) -> AttributeValue {
    AttributeValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

/// One content block accumulated from a stream's delta events.
pub(super) enum StreamedBlock {
    Text(String),
    Thinking(String),
    ToolCall(pir_ai_types::ToolCall),
}

/// Carries the accumulated streamed content into the terminal message of a
/// failed/aborted stream.
///
/// Upstream keeps the parser's accumulated output on failure: the adapter's
/// `catch` block mutates the SAME object whose content was streamed —
/// `output.stopReason = signal.aborted ? "aborted" : "error"`, `errorMessage`
/// set, `content` untouched (`pi/packages/ai/src/api/openai-completions.ts:
/// 708-730`; the same shape in `anthropic-messages.ts:923-932`,
/// `bedrock-converse-stream.ts:345-355`, `google-generative-ai.ts:288-296`,
/// `mistral-conversations.ts:165-177`, `azure-openai-responses.ts:112-124`).
/// pir's adapter-side finalizer (`api::finish_provider_stream`) only sees the
/// sink — the parser lives inside each adapter's stream function — so it can
/// build nothing but an empty message.
///
/// Every adapter's events pass through the registry forwarding loops that use
/// this type, so accumulating the block content from those events gives the
/// FINAL message of a failed stream the text/live blocks the provider had
/// produced, with no change to the streaming events themselves. The
/// accumulation deliberately rebuilds the blocks from the delta protocol
/// instead of retaining the previous event's `partial` snapshot: a retained
/// `Arc` would keep the parser's accumulator shared, turning every subsequent
/// delta into a full-message `Arc::make_mut` copy — the exact O(n²) the
/// parsers' copy-on-write accumulation exists to avoid.
#[derive(Default)]
pub(super) struct StreamedContent {
    /// Blocks by content index (BTreeMap keeps the protocol's order).
    pub(super) blocks: BTreeMap<usize, StreamedBlock>,
}

impl StreamedContent {
    /// Record one streamed delta / finalized block. Terminal events and the
    /// `Start` snapshot carry nothing to accumulate.
    pub(super) fn observe(&mut self, event: &AssistantMessageEvent) {
        match event {
            AssistantMessageEvent::TextStart { content_index, .. } => {
                self.blocks
                    .entry(*content_index)
                    .or_insert_with(|| StreamedBlock::Text(String::new()));
            }
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
                ..
            } => {
                if let StreamedBlock::Text(text) = self
                    .blocks
                    .entry(*content_index)
                    .or_insert_with(|| StreamedBlock::Text(String::new()))
                {
                    text.push_str(delta);
                }
            }
            // `text_end` carries the block's full text (upstream
            // `ensureTextBlock` finalization).
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => {
                self.blocks
                    .insert(*content_index, StreamedBlock::Text(content.clone()));
            }
            AssistantMessageEvent::ThinkingStart { content_index, .. } => {
                self.blocks
                    .entry(*content_index)
                    .or_insert_with(|| StreamedBlock::Thinking(String::new()));
            }
            AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
                ..
            } => {
                if let StreamedBlock::Thinking(thinking) = self
                    .blocks
                    .entry(*content_index)
                    .or_insert_with(|| StreamedBlock::Thinking(String::new()))
                {
                    thinking.push_str(delta);
                }
            }
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                ..
            } => {
                self.blocks
                    .insert(*content_index, StreamedBlock::Thinking(content.clone()));
            }
            // Only a finalized call has complete arguments; an in-progress
            // call has none to execute and is dropped (the aborted turn never
            // runs tools, and upstream deletes the streaming scratch fields
            // before persisting).
            AssistantMessageEvent::ToolCallEnd {
                content_index,
                tool_call,
                ..
            } => {
                self.blocks
                    .insert(*content_index, StreamedBlock::ToolCall(tool_call.clone()));
            }
            AssistantMessageEvent::ToolCallStart { .. }
            | AssistantMessageEvent::ToolCallDelta { .. }
            | AssistantMessageEvent::Start { .. }
            | AssistantMessageEvent::Done { .. }
            | AssistantMessageEvent::Error { .. } => {}
        }
    }

    /// The accumulated blocks in content order; empty text/thinking blocks
    /// (started but never streamed) are omitted.
    pub(super) fn content(&self) -> Vec<pir_ai_types::ContentBlock> {
        use pir_ai_types::{ContentBlock, TextContent, ThinkingContent};
        self.blocks
            .values()
            .filter_map(|block| match block {
                StreamedBlock::Text(text) if !text.is_empty() => {
                    Some(ContentBlock::Text(TextContent {
                        text: text.clone(),
                        text_signature: None,
                    }))
                }
                StreamedBlock::Thinking(thinking) if !thinking.is_empty() => {
                    Some(ContentBlock::Thinking(ThinkingContent {
                        thinking: thinking.clone(),
                        thinking_signature: None,
                        redacted: false,
                    }))
                }
                StreamedBlock::ToolCall(call) => Some(ContentBlock::ToolCall(call.clone())),
                _ => None,
            })
            .collect()
    }

    /// Return `event` with a terminal `Error` aligned to the stream outcome:
    /// a user abort records `stop_reason: aborted`, a transport/server failure
    /// `stop_reason: error` (upstream maps both from the abort signal), and an
    /// EMPTY terminal message adopts the accumulated content. A message that
    /// already carries its own content (the proxy decoder, pi-messages) and
    /// every successful `Done` event are left untouched.
    pub(super) fn finalize(&self, event: AssistantMessageEvent) -> AssistantMessageEvent {
        match event {
            AssistantMessageEvent::Error { reason, mut error } => {
                let stop_reason = match reason {
                    ErrorReason::Aborted => StopReason::Aborted,
                    ErrorReason::Error => StopReason::Error,
                };
                if error.content.is_empty() {
                    let content = self.content();
                    if !content.is_empty() {
                        error.content = content;
                    }
                }
                error.stop_reason = stop_reason;
                AssistantMessageEvent::Error { reason, error }
            }
            other => other,
        }
    }
}

/// Resolve the model-derived defaults every upstream API applies in its
/// `streamSimple` wrapper: clamp the requested thinking level to the levels
/// the model supports (`getSupportedThinkingLevels`/`clampThinkingLevel`).
///
/// The budget/`max_tokens` coupling stays in the adapters — each owns the
/// provider-specific rule (Anthropic adaptive vs. budget-based, Bedrock
/// `additionalModelRequestFields`, OpenAI reasoning token budgets) — and reads
/// the same [`StreamOptions::thinking_budgets`] this helper leaves untouched.
pub fn simple_stream_options(model: &Model, mut options: StreamOptions) -> StreamOptions {
    if let Some(level) = options.reasoning {
        options.reasoning = Some(pir_ai_types::clamp_thinking_level(model, level));
    }
    options
}

/// Tokens always reserved for the answer when clamping `max_tokens` to the
/// remaining context (upstream `simple-options.ts` `CONTEXT_SAFETY_TOKENS`).
pub const CONTEXT_SAFETY_TOKENS: u64 = 4096;

/// Share of the estimated input left unused when clamping `max_tokens`
/// (upstream `CONTEXT_SAFETY_RATIO`): OpenRouter counts the input with its
/// own tokenizer, which measured up to 12% above the provider's count, and
/// rejects `input + max_tokens` above the window before routing (#11712).
pub const CONTEXT_SAFETY_RATIO: f64 = 0.15;

/// The ratio margin is kept only while it leaves at least this much output;
/// otherwise (a nearly full large window, or any small window such as a 32k
/// local model) only the fixed margin is kept and output is capped here, so
/// an OpenRouter overcount still fits for a while before compaction
/// (upstream `MIN_OUTPUT_WITH_RATIO_MARGIN`).
pub const MIN_OUTPUT_WITH_RATIO_MARGIN: u64 = 32_768;

/// Floor for a context-clamped `max_tokens` (upstream `MIN_MAX_TOKENS`).
pub const MIN_MAX_TOKENS: u64 = 1;

/// Clamp a requested `max_tokens` to the context window left after the
/// estimated transcript (upstream `clampMaxTokensToContext`,
/// `simple-options.ts:19-33`). The safety reserve is the larger of 4096 and
/// 15% of the estimated input; when that leaves less than 32768 tokens of
/// output, only the fixed 4096 reserve is used and output is capped at
/// 32768. A non-positive context window disables the clamp (the model
/// declares no limit), matching upstream's early return. Public for tests/.
pub fn clamp_max_tokens_to_context(model: &Model, context: &Context, max_tokens: u64) -> u64 {
    if model.context_window == 0 {
        return max_tokens.max(MIN_MAX_TOKENS);
    }
    let input = pir_ai_types::tokens::estimate_request_context_tokens(context).tokens;
    let ratio_margin = (input as f64 * CONTEXT_SAFETY_RATIO).ceil() as u64;
    let margin = CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut room = model
        .context_window
        .saturating_sub(input)
        .saturating_sub(margin);
    if room < MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MIN_OUTPUT_WITH_RATIO_MARGIN.min(
            model
                .context_window
                .saturating_sub(input)
                .saturating_sub(CONTEXT_SAFETY_TOKENS),
        );
    }
    max_tokens.min(room.max(MIN_MAX_TOKENS))
}

/// [`simple_stream_options`] plus the context clamp every simple entry applies
/// (upstream `buildBaseOptions`: `maxTokens: clampMaxTokensToContext(model,
/// context, options?.maxTokens ?? model.maxTokens)`). The resulting
/// `max_tokens` is always explicit, so an adapter cannot fall back to the
/// unclamped `model.max_tokens`.
pub fn simple_stream_options_for_context(
    model: &Model,
    context: &Context,
    options: StreamOptions,
) -> StreamOptions {
    let mut options = simple_stream_options(model, options);
    let requested = options.max_tokens.unwrap_or(model.max_tokens);
    options.max_tokens = Some(clamp_max_tokens_to_context(model, context, requested));
    options
}

/// Apply model-rate cost to a terminal stream event's message when the
/// provider did not report a cost (upstream adapters call `calculateCost`
/// when usage is finalized; the terminal message is the usage record every
/// consumer — footer totals, session persistence — reads).
///
/// A provider-billed total (`totalFromProvider == true`, e.g. OpenRouter's
/// accounting) is never overwritten by the catalog estimate — even when the
/// billed total happens to be zero.
pub(super) fn apply_model_cost(
    model: &Model,
    event: AssistantMessageEvent,
) -> AssistantMessageEvent {
    let compute = |message: &mut AssistantMessage| {
        if message.usage.cost.total == 0.0 && !message.usage.cost.is_provider_billed() {
            calculate_cost(model, &mut message.usage);
        }
    };
    match event {
        AssistantMessageEvent::Done {
            reason,
            mut message,
        } => {
            compute(&mut message);
            AssistantMessageEvent::Done { reason, message }
        }
        AssistantMessageEvent::Error { reason, mut error } => {
            compute(&mut error);
            AssistantMessageEvent::Error { reason, error }
        }
        other => other,
    }
}

/// Build an error `AssistantMessage` for the given model.
pub fn error_message(model: &Model, message: &str) -> AssistantMessage {
    AssistantMessage {
        role: pir_ai_types::AssistantRole::Assistant,
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        diagnostics: Vec::new(),
        usage: Default::default(),
        stop_reason: StopReason::Error,
        deferred: None,
        error_message: Some(message.to_string()),
        raw_stop_reason: None,
        end_turn: None,
        provider_thinking_level: None,
        thinking_level: None,
        duration_ms: None,
        timestamp: pir_ai_types::util::now_ms(),
    }
}
