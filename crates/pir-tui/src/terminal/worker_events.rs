use super::*;

use std::hash::Hasher as _;

use super::actions::hash_json_into;

/// Identity of the block `ToolExecutionEnd` rendered for one call. `AgentEnd`
/// recomputes it from the persisted [`ToolResultMessage`]; a signature match
/// (plus confirmed arguments) is the only case where the settle replay can
/// safely skip the call. Output/details/images are hashed, never cloned, so a
/// multi-megabyte result costs hashing passes instead of a second `ToolUpdate`
/// and UI rebuild; the length fields come from one scan shared with the
/// settle replay's fast-path comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderedToolSignature {
    tool_name: u64,
    output: u64,
    /// Joined output byte length: a truncation/replacement usually changes
    /// this, letting `AgentEnd` replay without hashing the whole result.
    output_len: usize,
    details: u64,
    images: u64,
    image_bytes: usize,
    is_error: bool,
}

/// What the live block showed when `ToolExecutionEnd` rendered it.
#[derive(Clone, Copy, Debug)]
struct RenderedToolCall {
    signature: RenderedToolSignature,
    /// The args came from `toolcall_end` or a non-null
    /// `tool_execution_start` frame (post-repair), not merely from partial
    /// stream deltas. Without this, `AgentEnd` must replay to publish the
    /// authoritative arguments.
    args_confirmed: bool,
}

/// Hash a sequence of text blocks without building the joined output string.
/// Length-prefixing keeps `["a", "b"]` distinct from `["ab"]` and matches how
/// the same sequence is hashed on both sides of the settle replay.
fn hash_text_sequence<'a>(texts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for text in texts {
        hasher.write_usize(text.len());
        hasher.write(text.as_bytes());
    }
    hasher.finish()
}

/// Hash the text blocks of a JSON tool-result `content` array (the same
/// `block["text"]` sequence [`tool_images_from_json`]'s caller joins).
fn hash_json_content_text(content: Option<&serde_json::Value>) -> u64 {
    hash_text_sequence(
        content
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str)),
    )
}

/// Hash the text blocks of a typed tool-result content list.
fn hash_typed_content_text(content: &[pir_core::ai::types::ContentBlock]) -> u64 {
    hash_text_sequence(content.iter().filter_map(|block| match block {
        pir_core::ai::types::ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    }))
}

fn hash_image_fields<'a>(images: impl IntoIterator<Item = (&'a str, &'a str)>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (mime_type, data) in images {
        hasher.write_usize(mime_type.len());
        hasher.write(mime_type.as_bytes());
        hasher.write_usize(data.len());
        hasher.write(data.as_bytes());
    }
    hasher.finish()
}

fn hash_typed_images(images: &[pir_core::ai::types::ImageContent]) -> u64 {
    hash_image_fields(
        images
            .iter()
            .map(|image| (image.mime_type.as_str(), image.data.as_str())),
    )
}

fn hash_typed_content_images(content: &[pir_core::ai::types::ContentBlock]) -> u64 {
    hash_image_fields(content.iter().filter_map(|block| match block {
        pir_core::ai::types::ContentBlock::Image(image) => {
            Some((image.mime_type.as_str(), image.data.as_str()))
        }
        _ => None,
    }))
}

fn hash_optional_json(value: Option<&serde_json::Value>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match value {
        None => hasher.write_u8(0),
        Some(value) => {
            hasher.write_u8(1);
            hash_json_into(value, &mut hasher);
        }
    }
    hasher.finish()
}

fn joined_text_len<'a>(texts: impl IntoIterator<Item = &'a str>) -> usize {
    let mut len = 0usize;
    for (index, text) in texts.into_iter().enumerate() {
        if index > 0 {
            len = len.saturating_add(1);
        }
        len = len.saturating_add(text.len());
    }
    len
}

fn typed_content_text_len(content: &[pir_core::ai::types::ContentBlock]) -> usize {
    joined_text_len(content.iter().filter_map(|block| match block {
        pir_core::ai::types::ContentBlock::Text(text) => Some(text.text.as_str()),
        _ => None,
    }))
}

fn typed_image_bytes(content: &[pir_core::ai::types::ContentBlock]) -> usize {
    content
        .iter()
        .filter_map(|block| match block {
            pir_core::ai::types::ContentBlock::Image(image) => Some(image.data.len()),
            _ => None,
        })
        .fold(0usize, usize::saturating_add)
}

/// Signature of the JSON result `ToolExecutionEnd` renders.
fn rendered_result_signature(
    tool_name: &str,
    content: Option<&serde_json::Value>,
    output_len: usize,
    details: Option<&serde_json::Value>,
    images: &[pir_core::ai::types::ImageContent],
    is_error: bool,
) -> RenderedToolSignature {
    RenderedToolSignature {
        tool_name: hash_text_sequence(std::iter::once(tool_name)),
        output: hash_json_content_text(content),
        output_len,
        details: hash_optional_json(details),
        images: hash_typed_images(images),
        image_bytes: images
            .iter()
            .map(|image| image.data.len())
            .fold(0usize, usize::saturating_add),
        is_error,
    }
}

/// Signature of the persisted tool result `AgentEnd` carries. The caller
/// computes `output_len`/`image_bytes` for its length fast-path check and
/// hands them in, so the result content is scanned for lengths exactly once
/// per result instead of the same two length passes being repeated here.
fn stored_result_signature(
    result: &pir_core::ai::types::ToolResultMessage,
    output_len: usize,
    image_bytes: usize,
) -> RenderedToolSignature {
    RenderedToolSignature {
        tool_name: hash_text_sequence(std::iter::once(result.tool_name.as_str())),
        output: hash_typed_content_text(&result.content),
        output_len,
        details: hash_optional_json(result.details.as_ref()),
        images: hash_typed_content_images(&result.content),
        image_bytes,
        is_error: result.is_error,
    }
}

/// Outcome of [`finalize_streaming_segments_tracked_from`]: the finalized
/// segment count, the entry range whose content moved in place (or was shifted
/// by a removal), and the number of entries the bounded scan actually examined
/// (the test seam proving the work does not grow with the transcript prefix).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FinalizeStreamingOutcome {
    pub finalized: usize,
    pub changed: Option<(usize, usize)>,
    /// Entries examined from `live_start` through the tail. Zero when
    /// `live_start` is `None` (the turn never created a live segment).
    pub scanned: usize,
}

/// [`finalize_streaming_segments`] plus the entry range whose content moved
/// in place (or was shifted by a removal). The app publishes that exact
/// range instead of a `0..entries.len()` delta: the live segment sits at the
/// turn's tail, so `AssistantDone` / `Idle` must not re-read a 100k-entry
/// transcript.
///
/// The range is expressed against the FINAL list; removals mark
/// `first_changed..old_len` (the caller clamps to the new length), because
/// every entry after the removed segment shifted down.
///
/// Compatibility signature: this scans the WHOLE list, exactly as before the
/// bounded variant existed. The event loop calls
/// [`finalize_streaming_segments_tracked_arc_from`] with the turn's first live
/// index instead, so a settled turn never pays an O(transcript) scan.
#[doc(hidden)]
pub fn finalize_streaming_segments_tracked(
    entries: &mut Vec<ChatEntry>,
    message: Option<pir_core::ai::types::AssistantMessage>,
) -> (usize, Option<(usize, usize)>) {
    let outcome = finalize_streaming_segments_tracked_from(entries, message, Some(0));
    (outcome.finalized, outcome.changed)
}

/// [`finalize_streaming_segments_tracked_arc`] over a typed message and a
/// caller-supplied scan floor.
#[doc(hidden)]
pub fn finalize_streaming_segments_tracked_from(
    entries: &mut Vec<ChatEntry>,
    message: Option<pir_core::ai::types::AssistantMessage>,
    live_start: Option<usize>,
) -> FinalizeStreamingOutcome {
    finalize_streaming_segments_tracked_arc_from(entries, message.map(Arc::new), live_start)
}

/// [`finalize_streaming_segments_tracked_arc`] bounded below by `live_start`:
/// the event loop's known first live segment of the current turn. Only
/// `entries[live_start..]` is scanned — the live segments (and the interleaved
/// tool cards between them) sit at the turn's tail, so the scan cost follows
/// the turn, not the 100k-entry transcript. `None` means the turn never
/// created a live segment and scans NOTHING (it never falls back to the whole
/// list; a message still appends, exactly as the unbounded path does for a
/// tool-only turn).
#[doc(hidden)]
pub fn finalize_streaming_segments_tracked_arc_from(
    entries: &mut Vec<ChatEntry>,
    message: Option<Arc<pir_core::ai::types::AssistantMessage>>,
    live_start: Option<usize>,
) -> FinalizeStreamingOutcome {
    let start = match live_start {
        Some(start) => start.min(entries.len()),
        // No live segment was created this turn: nothing to find, and the
        // 100k-entry prefix must not be walked to prove it.
        None => entries.len(),
    };
    let mut scanned = 0usize;
    let live: Vec<usize> = entries[start..]
        .iter()
        .enumerate()
        .filter_map(|(offset, entry)| {
            scanned += 1;
            matches!(entry, ChatEntry::Streaming { live: true, .. }).then_some(start + offset)
        })
        .collect();
    let mut changed = None;
    match message {
        Some(message) => {
            match live.split_first() {
                Some((&first, rest)) => {
                    let old_len = entries.len();
                    // High index first: removing a later entry never shifts
                    // the surviving first slot.
                    for &index in rest.iter().rev() {
                        entries.remove(index);
                    }
                    entries[first] = ChatEntry::Assistant(message);
                    changed = Some((first, old_len));
                }
                // No deltas at all (a tool-only message): append, exactly as
                // the pre-fix shape did.
                None => entries.push(ChatEntry::Assistant(message)),
            }
        }
        None => {
            if let (Some(first), Some(last)) = (live.first(), live.last()) {
                changed = Some((*first, last + 1));
            }
            for index in &live {
                if let ChatEntry::Streaming { live, .. } = &mut entries[*index] {
                    *live = false;
                }
            }
        }
    }
    FinalizeStreamingOutcome {
        finalized: live.len(),
        changed,
        scanned,
    }
}

/// [`finalize_streaming_segments_tracked_arc_from`] scanning the WHOLE list
/// (`live_start = Some(0)`): the pre-bounded signature kept for the existing
/// tests and external callers. The event loop uses the bounded variant.
#[doc(hidden)]
pub fn finalize_streaming_segments_tracked_arc(
    entries: &mut Vec<ChatEntry>,
    message: Option<Arc<pir_core::ai::types::AssistantMessage>>,
) -> (usize, Option<(usize, usize)>) {
    let outcome = finalize_streaming_segments_tracked_arc_from(entries, message, Some(0));
    (outcome.finalized, outcome.changed)
}

/// The transcript index of the live streaming entry, when `entries` still ends
/// with it: the index must exist, still name a
/// [`ChatEntry::Streaming`], and be the LAST entry — an interleaved tool card
/// appended after the entry means continuing deltas belong to a fresh entry
/// BELOW the card (see the `WorkerEvent::StreamDelta` arm).
pub(crate) fn live_streaming_index(
    streaming_entry: &Option<usize>,
    entries: &[ChatEntry],
) -> Option<usize> {
    streaming_entry.filter(|index| {
        *index < entries.len()
            && *index == entries.len().saturating_sub(1)
            && matches!(entries[*index], ChatEntry::Streaming { live: true, .. })
    })
}

/// Whether a tool update's arguments are the background-completion marker the
/// worker's session-event bridge emits (`TOOL-BACKGROUND-SCOPE.md` §2.4.5):
/// exactly `{"background": true}`. The block replacement keeps the previous
/// arguments on it (see the `WorkerEvent::ToolUpdate` arm); no other producer
/// can emit that object, because the scheduler strips the `background` key
/// before a tool ever sees its arguments.
pub(crate) fn is_background_completion_marker(args: &serde_json::Value) -> bool {
    args.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("background")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
    })
}

impl ToolArgCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the latest arguments for `call_id` (streamed or finalized).
    pub fn insert(&mut self, call_id: impl Into<String>, args: serde_json::Value) {
        self.known_args.insert(call_id.into(), args);
    }

    /// The arguments cached for `call_id`, if any.
    pub fn get(&self, call_id: &str) -> Option<&serde_json::Value> {
        self.known_args.get(call_id)
    }

    /// The raw JSON buffer accumulating `call_id`'s streamed deltas.
    pub fn raw_buffer(&mut self, call_id: &str) -> &mut String {
        self.raw_json.entry(call_id.to_string()).or_default()
    }

    /// Drop the raw buffer of a call whose `toolcall_end` arrived (its parsed
    /// arguments are authoritative from then on).
    pub fn remove_raw(&mut self, call_id: &str) {
        self.raw_json.remove(call_id);
    }

    /// Release every cached entry; called once a run settles.
    pub fn clear(&mut self) {
        self.known_args.clear();
        self.raw_json.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.known_args.is_empty() && self.raw_json.is_empty()
    }

    /// Number of cached entries across both maps (test seam).
    pub fn len(&self) -> usize {
        self.known_args.len() + self.raw_json.len()
    }

    /// Number of raw JSON buffers (test seam).
    pub fn raw_len(&self) -> usize {
        self.raw_json.len()
    }

    /// Append one `toolcall_delta` fragment and resolve the live arguments,
    /// recording the result in `known_args`.
    ///
    /// Returns the snapshot to forward only when it moved since the last
    /// delivery for this call. The fragment is accumulated for EVERY delta
    /// (the truncated-stream fallback parses `raw_json`); the mirrored
    /// snapshot is serialized/cached/sent only on a change. Borrows both maps
    /// at once (disjoint fields) so a delta costs one lock.
    fn record_streamed_delta(
        &mut self,
        call: &pir_core::ai::types::ToolCall,
        delta: &str,
    ) -> Option<serde_json::Value> {
        let raw_json = &mut self.raw_json;
        let raw = match raw_json.get_mut(&call.id) {
            Some(raw) => raw,
            None => raw_json.entry(call.id.clone()).or_default(),
        };
        let parsed =
            streamed_tool_call_args_changed(call, delta, raw, self.known_args.get(&call.id))?;
        self.known_args.insert(call.id.clone(), parsed.clone());
        Some(parsed)
    }
}

#[doc(hidden)]
impl WorkerEventBridgeProbe {
    pub fn new() -> Self {
        let (tx, events) = std::sync::mpsc::sync_channel(WORKER_EVENT_QUEUE_BOUND);
        let tool_args = Arc::new(Mutex::new(ToolArgCache::new()));
        let handler = worker_event_handler_with_cache(
            WorkerEventSender::new(tx),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| 0),
            StatusPulse::new(),
            Arc::clone(&tool_args),
        );
        Self {
            handler,
            tool_args,
            events,
        }
    }

    /// Feed one agent-loop event through the production handler.
    pub fn handle(&self, event: pir_core::agent::agent_loop::AgentEvent) {
        (self.handler)(event);
    }

    /// The live cache the handler mutates (seed it with the state a run's
    /// streaming events would leave behind, or inspect it after an event).
    pub fn tool_args(&self) -> &Arc<Mutex<ToolArgCache>> {
        &self.tool_args
    }

    /// Drain the emitted `ToolUpdate` frames as
    /// `(call_id, args, output, tool_name)`, the block identity and payload
    /// the D9 assertions need from the private `WorkerEvent` contract.
    pub fn take_tool_updates(
        &mut self,
    ) -> Vec<(Option<String>, serde_json::Value, String, String)> {
        let mut updates = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let WorkerEvent::ToolUpdate {
                call_id,
                tool_name,
                args,
                output,
                ..
            } = event
            {
                updates.push((call_id, args, output, tool_name));
            }
        }
        updates
    }

    /// Drain the emitted `ToolCallArgs` frames as `(call_id, tool_name, args)`:
    /// the live snapshots the handler forwarded for streamed calls, so a test
    /// can pin "an unchanged mirrored snapshot is not re-sent".
    pub fn take_tool_call_args(&mut self) -> Vec<(String, String, serde_json::Value)> {
        let mut emitted = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let WorkerEvent::ToolCallArgs {
                call_id,
                tool_name,
                args,
            } = event
            {
                emitted.push((call_id, tool_name, args));
            }
        }
        emitted
    }

    /// Drain one emitted `AssistantDone` frame, returning the shared message
    /// handle so a test can assert the worker forwarded the loop's `Arc`
    /// instead of deep-cloning the turn.
    pub fn take_assistant_done(&mut self) -> Option<Arc<pir_core::ai::types::AssistantMessage>> {
        let mut done = None;
        while let Ok(event) = self.events.try_recv() {
            if let WorkerEvent::AssistantDone(message) = event {
                done = Some(message);
            }
        }
        done
    }
}

impl Default for WorkerEventBridgeProbe {
    fn default() -> Self {
        Self::new()
    }
}

#[doc(hidden)]
impl SessionEventBridgeProbe {
    pub fn new() -> Self {
        let (tx, events) = std::sync::mpsc::sync_channel(WORKER_EVENT_QUEUE_BOUND);
        let background_count: Arc<dyn Fn() -> usize + Send + Sync> = Arc::new(|| 0);
        let handler = session_event_bridge(
            WorkerEventSender::new(tx),
            StatusPulse::new(),
            background_count,
        );
        Self { handler, events }
    }

    /// Feed one session-level event through the production bridge.
    pub fn handle(&self, event: pir_core::agent_session::SessionEvent) {
        (self.handler)(event);
    }

    /// Drain the `ToolUpdate` frames this bridge queued as
    /// `(call_id, output, is_error)` — the completion surfaces a background
    /// `BackgroundToolEnd` must produce.
    pub fn take_tool_updates(&mut self) -> Vec<(Option<String>, String, bool)> {
        let mut updates = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let WorkerEvent::ToolUpdate {
                call_id,
                output,
                is_error,
                ..
            } = event
            {
                updates.push((call_id, output, is_error));
            }
        }
        updates
    }

    /// Drain every queued `WorkerEvent` as its test-visible projection.
    pub fn take_events(&mut self) -> Vec<SessionBridgeEvent> {
        let mut mapped = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            mapped.push(match event {
                WorkerEvent::CompactionStarted => SessionBridgeEvent::CompactionStarted,
                WorkerEvent::CompactionEnded {
                    aborted,
                    error,
                    manual,
                } => SessionBridgeEvent::CompactionEnded {
                    aborted,
                    error,
                    manual,
                },
                WorkerEvent::EntryAppended { entry } => SessionBridgeEvent::EntryAppended { entry },
                WorkerEvent::SessionInfoChanged { name } => {
                    SessionBridgeEvent::SessionInfoChanged { name }
                }
                _ => SessionBridgeEvent::Other,
            });
        }
        mapped
    }
}

impl Default for SessionEventBridgeProbe {
    fn default() -> Self {
        Self::new()
    }
}

/// Release the streamed tool-argument cache once `AgentEvent::AgentEnd` has
/// emitted every `ToolUpdate` that needs it. Extracted from the handler so the
/// lifecycle has one named production operation; the probe test drives that
/// handler rather than calling this directly.
fn release_tool_args_on_agent_end(tool_args: &Mutex<ToolArgCache>) {
    tool_args
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// Map `AgentSession`'s loop events onto the TUI `WorkerEvent` contract:
/// per-turn assistant messages (with usage) become `AssistantDone`, streamed
/// tool-call arguments become live pending blocks, tool progress becomes live
/// `ToolExecutionStart`/`End` updates, final results (with their output text)
/// arrive once the run settles, and compactions/aborts surface as status
/// notices.
pub(crate) fn worker_event_handler(
    events: WorkerEventSender,
    run_settled: Arc<AtomicBool>,
    background_count: Arc<dyn Fn() -> usize + Send + Sync>,
    pulse: Arc<StatusPulse>,
) -> pir_core::agent_session::EventHandler {
    worker_event_handler_with_cache(
        events,
        run_settled,
        background_count,
        pulse,
        Arc::new(Mutex::new(ToolArgCache::new())),
    )
}

/// [`worker_event_handler`] over an externally owned tool-argument cache.
///
/// Split out so the D9 lifecycle test can build the REAL handler and observe
/// the same cache the production closure mutates (`WorkerEventBridgeProbe`),
/// instead of re-testing [`ToolArgCache`]'s methods in isolation.
fn worker_event_handler_with_cache(
    events: WorkerEventSender,
    run_settled: Arc<AtomicBool>,
    background_count: Arc<dyn Fn() -> usize + Send + Sync>,
    pulse: Arc<StatusPulse>,
    tool_args: Arc<Mutex<ToolArgCache>>,
) -> pir_core::agent_session::EventHandler {
    use pir_core::agent::agent_loop::AgentEvent;
    use pir_core::ai::types::{AssistantMessageEvent, ContentBlock, StopReason};
    // Live tool-call args seen on the stream, keyed by call id. Upstream keeps
    // them on the streaming message; pir's event surface delivers them on
    // `toolcall_start`/`delta`/`end`, so the handler caches them for
    // `tool_execution_start` (its event carries no args) and for calls whose
    // `toolcall_end` was cut off (length-terminated streams). The cache is
    // cleared when the run settles (see the `AgentEnd` arm).
    // Tool calls whose finalized block was already rendered by
    // `ToolExecutionEnd`, with the block's result signature. `AgentEnd`
    // replays the run's tool results for calls whose end event was missing
    // (nested/aborted streams) and for results the persisted message rewrote
    // (tool-repair / message_end / truncation); a matching signature is the
    // only case where the settle replay can skip a block.
    let rendered_calls: Mutex<std::collections::HashMap<String, RenderedToolCall>> =
        Mutex::new(std::collections::HashMap::new());
    // Calls whose args came from a finalized source (`toolcall_end` or a
    // non-null `tool_execution_start` args frame), not just partial deltas.
    let authoritative_args: Mutex<std::collections::HashSet<String>> =
        Mutex::new(std::collections::HashSet::new());
    Arc::new(move |event| {
        match event {
            AgentEvent::AgentStart { .. } => {
                // OSC 7501: an agent run began (upstream reporter
                // `agent_start`; resets the pending run outcome).
                rendered_calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                authoritative_args
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                let _ = events.send(WorkerEvent::RunStarted);
            }
            AgentEvent::TurnEnd { message, .. } => {
                // One assistant message per turn; its usage feeds the footer
                // totals (multi-turn runs now count every turn). Its tool
                // calls refresh the args cache (the finalized call is the
                // authoritative argument source, tool-execution.ts).
                {
                    let mut args_cache = tool_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for call in tool_calls_of(&message) {
                        args_cache.insert(call.id.clone(), tool_args_json(call));
                    }
                }
                // Share the loop's finalized turn rather than deep-cloning
                // it: the transcript entry keeps this `Arc`, and only a
                // registered markdown transformer (event loop) makes a
                // private copy. Large tool-call arguments (whole file
                // bodies) no longer cross the worker channel twice.
                let _ = events.send(WorkerEvent::AssistantDone(Arc::clone(&message)));
                // Turn boundary: a plugin tracking turns/todos may have
                // flipped its status as the assistant message settled.
                pulse.signal();
            }
            AgentEvent::StreamEvent {
                event: AssistantMessageEvent::TextDelta { delta, .. },
                ..
            } => {
                // P0-3: live assistant rendering — text deltas stream into the
                // in-progress transcript entry (upstream message_start/delta).
                let _ = events.send(WorkerEvent::StreamDelta { text: delta });
            }
            AgentEvent::StreamEvent {
                event: AssistantMessageEvent::ThinkingDelta { delta, .. },
                ..
            } => {
                // Live thinking streaming (upstream `message_update` →
                // the live assistant component's thinking block). Without
                // this arm a thinking-only reply produced no transcript event
                // at all: the region stayed blank until `message_done`, which
                // reads as a hung UI on thinking-heavy turns.
                let _ = events.send(WorkerEvent::ThinkingDelta { text: delta });
            }
            AgentEvent::StreamEvent {
                event: AssistantMessageEvent::ToolCallStart { partial, .. },
                ..
            } => {
                for call in tool_calls_of(&partial) {
                    // A new stream for this id invalidates both the previous
                    // render signature and the earlier arg confirmation: a
                    // retry must not inherit the old block's skip decision.
                    rendered_calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&call.id);
                    authoritative_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&call.id);
                    let args = tool_args_json(call);
                    tool_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(call.id.clone(), args.clone());
                    let _ = events.send(WorkerEvent::ToolCallArgs {
                        call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        args,
                    });
                }
            }
            AgentEvent::StreamEvent {
                event:
                    AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta,
                        partial,
                    },
                ..
            } => {
                // Resolve the in-flight call from the partial block (only
                // present once the adapter materializes it): keep accumulating
                // the raw arguments JSON so a pending block updates live.
                //
                // Every in-tree adapter mirrors its parsed in-flight arguments
                // into that block on each delta (anthropic.rs
                // `input_json_delta`, openai/sse.rs `response.arguments.delta`,
                // bedrock, mistral, pi_messages, openai_responses, google), so
                // re-parsing the accumulated raw JSON here duplicates work the
                // provider already did — O(accumulated args) per delta. When
                // the block carries arguments, use its parsed snapshot; the
                // raw-buffer repair/parse stays as the fallback for adapters
                // that do not mirror (their block stays an empty object).
                //
                // The mirror itself moves at a bounded cadence (first
                // fragment / root close / every 8 KiB), so most deltas present
                // the previous snapshot: `record_streamed_delta` appends the
                // fragment unconditionally (the truncated-stream fallback
                // parses the raw buffer) and only serializes/forwards the
                // snapshot when it changed.
                if let Some(ContentBlock::ToolCall(call)) = partial.content.get(content_index) {
                    // Deltas mean this id is streaming again; the prior
                    // confirmation belongs to an older attempt.
                    rendered_calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&call.id);
                    authoritative_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&call.id);
                    let parsed = tool_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .record_streamed_delta(call, &delta);
                    if let Some(parsed) = parsed {
                        // The cache still feeds `tool_execution_start`, whose
                        // event carries no args: on a length-truncated stream
                        // the call can execute without a preceding
                        // `toolcall_end`, so this live write is its only
                        // source (the completed-stream case is covered by
                        // `toolcall_end`/`turn_end`). `record_streamed_delta`
                        // already recorded the snapshot it returns.
                        let _ = events.send(WorkerEvent::ToolCallArgs {
                            call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            args: parsed,
                        });
                    }
                }
            }
            AgentEvent::StreamEvent {
                event: AssistantMessageEvent::ToolCallEnd { tool_call, .. },
                ..
            } => {
                let args = tool_args_json(&tool_call);
                {
                    let mut cache = tool_args
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.insert(tool_call.id.clone(), args.clone());
                    cache.remove_raw(&tool_call.id);
                }
                authoritative_args
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(tool_call.id.clone());
                let _ = events.send(WorkerEvent::ToolCallArgs {
                    call_id: tool_call.id,
                    tool_name: tool_call.name,
                    args,
                });
            }
            AgentEvent::ToolExecutionStart {
                event:
                    pir_core::agent::tool_batch::ToolExecutionEvent::Start {
                        call_id,
                        tool_name,
                        parent_call_id,
                        ..
                    },
                args,
                ..
            } => {
                // Nested calls (parentToolCallId set) are not transcript
                // entries (upstream `tool_execution_start` skips them).
                if parent_call_id.is_none() {
                    let _ =
                        events.send(WorkerEvent::Working(Some(format!("Running {tool_name}…"))));
                    // The frame carries the finalized arguments from the assistant
                    // message (after `message_end`/tool-repair; upstream
                    // `tool_execution_start.args`), unlike the Start event
                    // itself. Record them before `ToolExecutionEnd` reads the
                    // cache: otherwise the block showed the pre-repair
                    // arguments from the partial stream.
                    let mut confirmed = false;
                    let live_args = {
                        let mut cache = tool_args
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if args.is_null() {
                            cache.get(&call_id).cloned()
                        } else {
                            confirmed = true;
                            if cache.get(&call_id) != Some(&args) {
                                cache.insert(call_id.clone(), args.clone());
                            }
                            Some(args)
                        }
                    };
                    if confirmed {
                        authoritative_args
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(call_id.clone());
                    }
                    if let Some(args) = live_args {
                        let _ = events.send(WorkerEvent::ToolCallArgs {
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            args,
                        });
                    }
                    let _ = events.send(WorkerEvent::ToolExecutionStarted { call_id, tool_name });
                }
            }
            AgentEvent::ToolExecutionEnd {
                event:
                    pir_core::agent::tool_batch::ToolExecutionEvent::End {
                        call_id,
                        tool_name,
                        is_error,
                        duration_ms,
                        parent_call_id,
                        ..
                    },
                result,
                ..
            } => {
                if parent_call_id.is_none() {
                    // Upstream `tool_execution_end` (interactive-mode.ts:3642-3651).
                    let blocked = result
                        .get("blocked")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let _ = events.send(WorkerEvent::ToolExecutionFinished {
                        call_id: call_id.clone(),
                        tool_name: tool_name.clone(),
                        is_error,
                        blocked,
                        duration_ms,
                    });
                    // The turn continues after a tool: drop the tool-specific
                    // working text back to the generic turn state (upstream
                    // keeps showing `workingMessage ?? "Working"` while the
                    // turn runs; the end event itself only updates the block,
                    // interactive-mode.ts:2354/3642-3651).
                    let _ = events.send(WorkerEvent::Working(Some("Working".to_string())));
                    // The event carries the finalized result, so render the
                    // output in place immediately instead of waiting for the
                    // run's batch-end result replay. The call is recorded so
                    // `AgentEnd` can skip it: that replay exists for calls
                    // whose execution end event was missing, not to rebuild
                    // every block a second time. A background
                    // placeholder (`details.background`) is skipped: its block
                    // stays the live background call until the out-of-band
                    // completion replaces it.
                    let details = result.get("details").cloned();
                    let images = tool_images_from_json(result.get("content"));
                    let background_placeholder = details
                        .as_ref()
                        .and_then(|details| details.get("background"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if !background_placeholder {
                        let output = result
                            .get("content")
                            .and_then(serde_json::Value::as_array)
                            .map(|blocks| {
                                blocks
                                    .iter()
                                    .filter_map(|block| {
                                        block.get("text").and_then(serde_json::Value::as_str)
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        let args = tool_args
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get(&call_id)
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        // Snapshot what this block is about to show. `AgentEnd`
                        // only skips the call when the persisted result hashes
                        // to the same signature, so a message_end rewrite or
                        // a truncation still reaches the UI.
                        let signature = rendered_result_signature(
                            &tool_name,
                            result.get("content"),
                            output.len(),
                            details.as_ref(),
                            &images,
                            is_error,
                        );
                        let args_confirmed = authoritative_args
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains(&call_id);
                        let _ = events.send(WorkerEvent::ToolUpdate {
                            call_id: Some(call_id.clone()),
                            request_id: None,
                            tool_name: tool_name.clone(),
                            args,
                            output,
                            is_error,
                            blocked,
                            details,
                            images,
                            partial: false,
                        });
                        rendered_calls
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                call_id.clone(),
                                RenderedToolCall {
                                    signature,
                                    args_confirmed,
                                },
                            );
                    }
                }
                // `bg: N` refresh: a background call the batch just started
                // (model-issued OR nested — the placeholder's end event lands
                // only after the detach sink reserved it) is in the session
                // registry by the time this arrives.
                let _ = events.send(WorkerEvent::BackgroundCalls(background_count()));
            }
            AgentEvent::AgentEnd { result } => {
                // Finished tool results (with output text) render as tool
                // entries once the run settles; their arguments come from the
                // run's assistant messages (the finalized call carries them,
                // tool-batch `FinalizedToolCall`), so each block shows the
                // command it actually ran. Build the map lazily: when every
                // result was already rendered by `ToolExecutionEnd` (the
                // normal path), the settle replay skips them all and must not
                // clone every call's arguments (potentially whole file
                // bodies) just to drop the map.
                let mut args_by_call: Option<std::collections::HashMap<String, serde_json::Value>> =
                    None;
                // Take the signatures once: every result consumes at most one
                // signature, and a second settle sees an empty map (replaying
                // all results, the pre-optimization behavior).
                let mut rendered_snapshot = std::mem::take(
                    &mut *rendered_calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                for tool_result in &result.tool_results {
                    // A background call's transcript result is the
                    // synthesized PLACEHOLDER, not the real output. Its card
                    // flips through `SessionEvent::BackgroundToolEnd`; replaying
                    // the placeholder here (with `partial: false`) would set
                    // the block back to the placeholder text and pending
                    // phase, losing a completion that arrived before this
                    // run-settle replay. `ToolExecutionEnd` above already
                    // skips the same marker.
                    let background_placeholder = tool_result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("background"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if background_placeholder {
                        continue;
                    }
                    // `ToolExecutionEnd` may already have rendered this call.
                    // Skip only when its result signature matches the
                    // persisted message AND the arguments it used were
                    // authoritative: a message_end rewrite, tool-repair or
                    // truncation must still reach the block, and a partial
                    // stream snapshot must be replaced by the final args.
                    // Lengths are compared first so the common truncation
                    // case never hashes the whole result; the same two length
                    // scans feed the full signature below (no second pass).
                    if let Some(rendered) = rendered_snapshot.remove(&tool_result.tool_call_id) {
                        let output_len = typed_content_text_len(&tool_result.content);
                        let image_bytes = typed_image_bytes(&tool_result.content);
                        if rendered.args_confirmed
                            && output_len == rendered.signature.output_len
                            && image_bytes == rendered.signature.image_bytes
                            && rendered.signature
                                == stored_result_signature(tool_result, output_len, image_bytes)
                        {
                            continue;
                        }
                    }
                    let output = tool_result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let args = args_by_call
                        .get_or_insert_with(|| tool_args_from_run(&result.new_messages))
                        .get(&tool_result.tool_call_id)
                        .cloned()
                        .or_else(|| {
                            tool_args
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(&tool_result.tool_call_id)
                                .cloned()
                        })
                        .unwrap_or(serde_json::Value::Null);
                    let _ = events.send(WorkerEvent::ToolUpdate {
                        call_id: Some(tool_result.tool_call_id.clone()),
                        request_id: None,
                        tool_name: tool_result.tool_name.clone(),
                        args,
                        output,
                        is_error: tool_result.is_error,
                        blocked: false,
                        // The stored result's details (truncation/diff/…)
                        // feed the final block's warnings and diff body.
                        details: tool_result.details.clone(),
                        images: tool_images_from_blocks(&tool_result.content),
                        partial: false,
                    });
                }
                // The run settled: the replay above covered every result this
                // run did not render live, and `rendered_snapshot` took the
                // signature map. Drop the arg-confirmation set now (mirroring
                // the args release below). A later run starts from
                // `AgentStart`'s clear; this keeps an event stream that skips
                // it from carrying stale state into the next settle.
                authoritative_args
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
                // Error/aborted turn ends fill every pending block with the
                // error message (upstream message_end, interactive-mode.ts:3575-3585).
                if result.aborted
                    || matches!(
                        result.terminal.stop_reason,
                        StopReason::Error | StopReason::Aborted
                    )
                {
                    let message = if result.aborted {
                        "Operation aborted".to_string()
                    } else {
                        result
                            .terminal
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "Error".to_string())
                    };
                    let _ = events.send(WorkerEvent::ToolCallsAborted { message });
                }
                if result.terminal.stop_reason == StopReason::Error {
                    // F4: the run-level notice is suppressed for an aborted
                    // run — the settled assistant entry already renders the
                    // abort's error, and reporting it again here printed the
                    // same `Error: Request was aborted` row twice (play p09;
                    // see [`settled_run_error_notice`]).
                    if let Some(error) = settled_run_error_notice(
                        result.aborted,
                        result.terminal.stop_reason,
                        result.terminal.error_message.as_deref(),
                    ) {
                        let _ = events.send(WorkerEvent::Error(error));
                    }
                }
                if result.aborted {
                    let _ = events.send(WorkerEvent::Status("Interrupted".to_string()));
                }
                // Run ended: every `ToolUpdate` above has consumed the live
                // arguments it needed, so release the whole cache now. The
                // handler closure outlives the run, and without this reset each
                // call's full arguments (whole file bodies for `write`/`edit`)
                // stayed resident for the rest of the TUI session. Do NOT
                // remove entries per `ToolExecutionEnd` instead: a call whose
                // result is only rendered at `AgentEnd` relies on the
                // `args_by_call.or_else(known_args)` fallback above.
                release_tool_args_on_agent_end(&tool_args);
                // OSC 7501: the agent loop settled (upstream reporter
                // `agent_settled` with the abort flag). F12: mark the run
                // settled BEFORE the event goes out so run_prompt's
                // RunFailed guard sees it even on an immediate Err return.
                run_settled.store(true, Ordering::SeqCst);
                let _ = events.send(WorkerEvent::RunSettled {
                    aborted: result.aborted,
                });
                // Run settle (agent_end): the last status chance of a turn.
                pulse.signal();
            }
            AgentEvent::Compaction { .. } => {
                // The agent loop only emits the post-compaction loop event;
                // the faithful `compaction_start`/`compaction_end` pair rides
                // the session-event bridge (`session_event_bridge`). Keep the
                // transcript status line for the automatic threshold run.
                let _ = events.send(WorkerEvent::Status("Context compacted".to_string()));
            }
            _ => {}
        }
    })
}

pub(crate) fn worker_event_from_notification(
    notification: pir_core::extensions::Notification,
) -> WorkerEvent {
    match notification {
        pir_core::extensions::Notification::Notify { message, level } => {
            if level == "error" {
                WorkerEvent::Error(message)
            } else {
                WorkerEvent::Status(message)
            }
        }
        pir_core::extensions::Notification::WorkingMessage(message) => {
            WorkerEvent::Working(Some(message))
        }
        pir_core::extensions::Notification::WorkingVisible(visible) => {
            WorkerEvent::WorkingVisible(visible)
        }
        _ => WorkerEvent::Idle,
    }
}

/// Register the `/skill:<name>` and `/template` autocomplete commands from
/// the discovered resources (upstream `skillCommands` + `templateCommands` in
/// `createBaseAutocompleteProvider`). `/skill:` entries are gated by
/// `settings.enableSkillCommands` (default true).
pub(crate) fn register_resource_commands(
    configured: &Option<PiConfiguredModel>,
    resources: &pir_core::coding_agent::resources::DiscoveredResources,
) {
    let enable_skill_commands = configured
        .as_ref()
        .map(|configured| configured.settings.enable_skill_commands.unwrap_or(true))
        .unwrap_or(true);
    let mut commands: Vec<crate::autocomplete::SlashCommand> = Vec::new();
    for (name, description) in resources.skill_commands(enable_skill_commands) {
        commands.push(crate::autocomplete::SlashCommand::new(name, description));
    }
    for (name, description, argument_hint) in resources.template_commands() {
        let mut command = crate::autocomplete::SlashCommand::new(name, description);
        command.argument_hint = argument_hint;
        commands.push(command);
    }
    // Register Some(...) with the discovered commands, or None when nothing
    // is left: `/reload` must also be able to CLEAR a previously registered
    // provider — a deleted skill/template would otherwise stay in the
    // autocomplete (the `None` path unregisters; autocomplete.rs:219).
    let provider: Option<Arc<dyn CommandProvider>> = if commands.is_empty() {
        None
    } else {
        Some(Arc::new(ResourceCommandProvider { commands }))
    };
    crate::autocomplete::register_resource_command_provider(provider);
}

impl crate::autocomplete::CommandProvider for ResourceCommandProvider {
    fn commands(&self) -> Vec<crate::autocomplete::SlashCommand> {
        self.commands.clone()
    }
}
