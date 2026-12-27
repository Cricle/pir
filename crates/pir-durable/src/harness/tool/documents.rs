use super::*;

// ─── Document staging ───────────────────────────────────────────────────────

/// The documents a tool task stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DocKind {
    Live,
    Usage,
    NestedCall,
}

/// The address of the conversation's `pi.live` document.
pub fn live_address(conversation: ConversationId) -> Result<ResolvedAddress, String> {
    ResolvedAddress::new(
        LIVE_KIND,
        DocumentSemantics::ConversationLatest {
            fork: DocumentFork::Initial,
        },
        Some(DocOwner::Conversation(conversation)),
        None,
    )
    .map_err(|error| error.to_string())
}

/// The address of the conversation's `pi.usage` document.
pub fn usage_address(conversation: ConversationId) -> Result<ResolvedAddress, String> {
    ResolvedAddress::new(
        USAGE_KIND,
        DocumentSemantics::ConversationLatest {
            fork: DocumentFork::Initial,
        },
        Some(DocOwner::Conversation(conversation)),
        None,
    )
    .map_err(|error| error.to_string())
}

pub(super) fn doc_identity(kind: DocKind) -> DocDefinition {
    match kind {
        DocKind::Live => DocDefinition {
            kind: LIVE_KIND.to_owned(),
            version: LIVE_VERSION,
            semantics: DocumentSemantics::ConversationLatest {
                fork: DocumentFork::Initial,
            },
        },
        DocKind::Usage => DocDefinition {
            kind: USAGE_KIND.to_owned(),
            version: USAGE_VERSION,
            semantics: DocumentSemantics::ConversationLatest {
                fork: DocumentFork::Initial,
            },
        },
        DocKind::NestedCall => DocDefinition {
            kind: NESTED_CALL_KIND.to_owned(),
            version: NESTED_CALL_VERSION,
            semantics: DocumentSemantics::Task,
        },
    }
}

/// Split a committed read into the mutable draft and the loaded baseline the
/// plan diffs against.
///
/// The draft and the baseline must both own the value, so this is the one copy
/// a read costs: the record, the versions and the delta count move out of the
/// read, and the baseline keeps a clone of the map the caller edits.
pub(super) fn split_stored(
    stored: StoredDocument,
    address_id: &str,
    version: i64,
) -> (JsonObject, LoadedDocument) {
    let StoredDocument {
        record,
        version: stored_version,
        value,
        deltas_since_base,
    } = stored;
    let loaded = LoadedDocument {
        address_id: address_id.to_owned(),
        record,
        stored_version,
        value_version: version,
        deltas_since_base,
        value: value.clone(),
    };
    (value, loaded)
}

/// One document read just before the commit that writes it.
///
/// A read is a read-modify-write: [`Draft::read`] pays exactly one copy of the
/// document (the draft, against the baseline the plan diffs), and
/// [`Draft::into_staged`] moves the draft into the transaction, so staging adds
/// no further copy.
pub(super) struct Draft {
    pub(super) address_id: String,
    pub(super) address: DocumentAddress,
    pub(super) value: JsonObject,
    pub(super) created: bool,
    pub(super) loaded: Option<LoadedDocument>,
    pub(super) kind: DocKind,
    pub(super) family: Option<DocFamilyDefinition>,
}

impl Draft {
    /// Read a conversation document, or start from its initial value.
    pub(super) async fn read(
        runtime: &TaskRuntime,
        address: &ResolvedAddress,
        kind: DocKind,
    ) -> Result<Self, TaskRuntimeError> {
        // A deferred progress commit lives in the session's document cache
        // before storage; staging from it keeps the held changes.
        if let Some(loaded) = runtime.cached_document(address).await? {
            return Ok(Self {
                address_id: address.id.clone(),
                address: address.address.clone(),
                value: loaded.value.clone(),
                created: false,
                loaded: Some(loaded),
                kind,
                family: None,
            });
        }
        let stored = runtime.document(address).await?;
        let version = match kind {
            DocKind::Live => LIVE_VERSION,
            DocKind::Usage => USAGE_VERSION,
            DocKind::NestedCall => NESTED_CALL_VERSION,
        };
        let (value, created, loaded) = match stored {
            Some(stored) => {
                let (value, loaded) = split_stored(stored, &address.id, version);
                (value, false, Some(loaded))
            }
            None => (
                if kind == DocKind::Usage {
                    usage_initial_value()
                } else {
                    JsonObject::new()
                },
                true,
                None,
            ),
        };
        Ok(Self {
            address_id: address.id.clone(),
            address: address.address.clone(),
            value,
            created,
            loaded,
            kind,
            family: None,
        })
    }

    /// Read one member of the caller's nested-call family, or start from `{}`.
    pub(super) async fn read_member(
        runtime: &TaskRuntime,
        parent: TaskId,
        key: &str,
    ) -> Result<Self, TaskRuntimeError> {
        let address = nested_call_address(parent, key).map_err(TaskRuntimeError::Invalid)?;
        if let Some(loaded) = runtime.cached_document(&address).await? {
            return Ok(Self {
                address_id: address.id.clone(),
                address: address.address.clone(),
                value: loaded.value.clone(),
                created: false,
                loaded: Some(loaded),
                kind: DocKind::NestedCall,
                family: Some(nested_call_identity()),
            });
        }
        let stored = runtime.document(&address).await?;
        let (value, created, loaded) = match stored {
            Some(stored) => {
                let (value, loaded) = split_stored(stored, &address.id, NESTED_CALL_VERSION);
                (value, false, Some(loaded))
            }
            None => (JsonObject::new(), true, None),
        };
        Ok(Self {
            address_id: address.id.clone(),
            address: address.address.clone(),
            value,
            created,
            loaded,
            kind: DocKind::NestedCall,
            family: Some(nested_call_identity()),
        })
    }

    /// Move this draft into the transaction's staged document.
    pub(super) fn into_staged(self) -> StagedDocument {
        StagedDocument {
            address: self.address,
            address_id: self.address_id,
            definition: Some(doc_identity(self.kind)),
            family: self.family,
            value: self.value,
            created: self.created,
            loaded: self.loaded,
            retire: false,
        }
    }

    /// Stage this draft on a transaction, moving its value and baseline.
    pub(super) fn stage(self, tx: &mut Transaction) {
        tx.stage_document(self.into_staged());
    }
}

pub(super) fn usage_initial_value() -> JsonObject {
    let mut value = JsonObject::new();
    value.insert("models".to_owned(), json!({}));
    value.insert("tools".to_owned(), json!({}));
    value
}

// ─── `pi.live` slot helpers on the raw document ─────────────────────────────

pub(super) fn slot_mut(
    raw: &mut JsonObject,
    location: SlotLocation,
) -> Option<&mut serde_json::Map<String, Value>> {
    let (list, index) = match location {
        SlotLocation::Tools(index) => ("tools", index),
        SlotLocation::Nested(index) => ("nestedTools", index),
    };
    raw.get_mut(list)?
        .as_array_mut()?
        .get_mut(index)?
        .as_object_mut()
}

/// The call's slot as committed, for building a result from durable partial
/// output.
pub(super) fn slot_progress(raw: &JsonObject, task_id: TaskId) -> Option<SlotProgress> {
    let state = live_from_object(raw);
    match find_tool_slot(&state, task_id)? {
        SlotLocation::Tools(index) => state.tools?.get(index).map(|slot| slot.progress.clone()),
        SlotLocation::Nested(index) => state
            .nested_tools?
            .get(index)
            .map(|slot| slot.progress.clone()),
    }
}

/// Upstream `removeNestedSlots`: drop every nested slot below `task_id`,
/// transitively. The parent's own tool slot stays.
pub(super) fn remove_nested_slots(raw: &mut JsonObject, task_id: TaskId) {
    let Some(nested) = raw.get_mut("nestedTools").and_then(Value::as_array_mut) else {
        return;
    };
    let mut removed = vec![task_id];
    let mut index = 0usize;
    while index < nested.len() {
        let parent = nested[index]
            .get("parentTaskId")
            .and_then(Value::as_i64)
            .map(TaskId::from_raw);
        if parent.is_some_and(|parent| removed.contains(&parent)) {
            if let Some(child) = nested[index].get("taskId").and_then(Value::as_i64) {
                removed.push(TaskId::from_raw(child));
            }
            nested.remove(index);
        } else {
            index += 1;
        }
    }
    if nested.is_empty() {
        raw.remove("nestedTools");
    }
}

/// Mark a slot done and clear its running progress.
pub(super) fn finish_slot(slot: &mut serde_json::Map<String, Value>) {
    slot.insert("status".to_owned(), Value::String("done".to_owned()));
    for key in [
        "output",
        "droppedBytes",
        "droppedLines",
        "details",
        "diagnostics",
    ] {
        slot.remove(key);
    }
}

// ─── Diagnostics and the tool-result entry ──────────────────────────────────

/// Render the diagnostics block the model sees at the end of a result.
#[must_use]
pub fn render_diagnostics(diagnostics: &[ToolDiagnostic]) -> String {
    let body = diagnostics
        .iter()
        .map(|diagnostic| format!("[{}] {}", diagnostic.severity, diagnostic.message))
        .collect::<Vec<_>>()
        .join("\n");
    format!("<harness>\n{body}\n</harness>")
}

/// Metadata of one appended result entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolResultMeta {
    /// Harness-clock milliseconds of the result.
    pub timestamp: i64,
    /// Execution time of the attempt that produced it.
    pub duration_ms: Option<u64>,
}

/// Append a `pi.tool-result` entry to the transcript.
///
/// The content ends with the rendered diagnostics, so the stored message is
/// exactly what the model sees; `data` keeps the structured list. The entry id
/// is passed in because a [`Transaction`] cannot mint one; the caller mints it
/// through its host first.
pub fn append_tool_result(
    tx: &mut Transaction,
    conversation_id: ConversationId,
    entry_id: EntryId,
    call: &ToolCall,
    result: &ToolExecutionResult,
    meta: ToolResultMeta,
    by_task_id: Option<TaskId>,
) -> Result<EntryRecord, String> {
    let diagnostics = result.diagnostics.clone();
    let mut content = result.output.clone();
    if !diagnostics.is_empty() {
        content.push(ContentBlock::Text(TextContent {
            text: render_diagnostics(&diagnostics),
            text_signature: None,
        }));
    }
    let message = Message::ToolResult(ToolResultMessage {
        role: ToolResultRole::ToolResult,
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content,
        details: result.details.clone(),
        usage: result.usage,
        added_tool_names: Vec::new(),
        structured_content: None,
        nested_calls: None,
        is_error: result.is_error(),
        duration_ms: meta.duration_ms,
        timestamp: meta.timestamp.max(0) as u64,
    });
    let model = serde_json::to_value(&message).map_err(|error| error.to_string())?;
    let data = serde_json::to_value(ToolResultData {
        diagnostics: diagnostics
            .iter()
            .map(|diagnostic| serde_json::to_value(diagnostic).unwrap_or(Value::Null))
            .collect(),
    })
    .map_err(|error| error.to_string())?;
    let record = EntryRecord {
        id: entry_id,
        conversation_id,
        kind: ToolResultEntry::KIND.kind.to_owned(),
        model: Some(vec![model]),
        data: Some(data),
        head: None,
        edits: None,
        by_task_id,
    };
    tx.push_write(StorageWrite::Entry {
        value: record.clone(),
    });
    Ok(record)
}

/// Add `usage` to `pi.usage.tools[tool]` in the commit that stores the result.
/// A ledger whose stored value cannot be read is replaced rather than failing
/// the call.
pub(super) fn record_tool_usage(value: &mut JsonObject, tool: &str, usage: &Usage) {
    let mut state: UsageState =
        serde_json::from_value(Value::Object(value.clone())).unwrap_or_else(|_| UsageState::new());
    usage_add(&mut state, UsageScope::Tools, tool, usage);
    if let Ok(Value::Object(updated)) = serde_json::to_value(&state) {
        *value = updated;
    }
}
