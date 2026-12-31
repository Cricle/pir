//! Detached in-memory reference implementation of [`Storage`].
//!
//! Mirrors upstream `src/storage/memory.ts`, including its validation rules:
//! global ID ownership, document incarnation/address invariants, version
//! transitions and retirement. Reads and retained writes are cloned to match
//! the ownership boundary of serialization-backed stores — that is backend
//! conformance, not defensive copying.
//!
//! Concurrency: every operation takes one `tokio::sync::Mutex` over the whole
//! state, so commits are serialized and the sequence is strictly increasing.
//! [`MemoryStorage::prepare_commit`] and [`MemoryStorage::apply_prepared`] are
//! the two halves the JSONL backend uses to validate a batch before it reaches
//! the log and to apply it only after the main marker is durable. A caller
//! using them directly must serialize the prepare/apply pair itself (the JSONL
//! backend holds its own commit mutex for exactly that reason).

use crate::delta::apply_immutable_batches;
use crate::errors::{StorageError, StorageRequestError};
use crate::ids::{
    ConversationId, DocumentId, EntryId, Seq, SubmissionId, TaskId, MAX_WIRE_INTEGER,
};
use crate::storage::scan::{page_of_owned, scan_start, ScanStart};
use crate::types::{
    ConversationQuery, ConversationRecord, Cursor, DocumentAddress, DocumentContent,
    DocumentCreate, DocumentPoint, DocumentQuery, DocumentRecord, DocumentScope, EntryQuery,
    EntryRecord, EntryWithSeq, JsonObject, Page, ScanOrder, StorageFuture, StorageWrite,
    StoredDocument, SubmissionQuery, SubmissionRecord, SubmissionStatus, TaskQuery, TaskRecord,
    TaskStatus,
};
use crate::Storage;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;

use super::{check_claimed_id, TableName};

#[derive(Clone, Debug)]
struct Revision {
    content: DocumentContent,
    seq: Seq,
}

#[derive(Clone, Debug)]
struct StoredDocumentState {
    record: DocumentRecord,
    revisions: Vec<Revision>,
}

#[derive(Clone, Debug, Default)]
struct DocumentAddressIndex {
    ids: Vec<DocumentId>,
    current_id: Option<DocumentId>,
}

#[derive(Clone, Debug, Default)]
struct DocumentAction {
    create: Option<DocumentCreate>,
    content: Option<DocumentContent>,
    retire: bool,
}

#[derive(Debug, Default)]
struct State {
    record_types: HashMap<i64, TableName>,
    conversations: HashMap<ConversationId, ConversationRecord>,
    conversation_ids: Vec<ConversationId>,
    conversation_ids_by_owner_conversation: HashMap<ConversationId, Vec<ConversationId>>,
    conversation_ids_by_owner_task: HashMap<TaskId, Vec<ConversationId>>,
    entries: HashMap<EntryId, EntryRecord>,
    entry_ids: HashMap<ConversationId, Vec<EntryId>>,
    head_entry_ids: HashMap<ConversationId, Vec<EntryId>>,
    entry_commit_seqs: HashMap<EntryId, Seq>,
    tasks: HashMap<TaskId, TaskRecord>,
    task_ids: Vec<TaskId>,
    task_ids_by_status: HashMap<TaskStatus, Vec<TaskId>>,
    submissions: HashMap<SubmissionId, SubmissionRecord>,
    submission_ids: Vec<SubmissionId>,
    submission_ids_by_status: HashMap<SubmissionStatus, Vec<SubmissionId>>,
    submission_ids_by_request: HashMap<(ConversationId, String), SubmissionId>,
    documents: HashMap<DocumentId, StoredDocumentState>,
    document_addresses: HashMap<String, DocumentAddressIndex>,
    document_ids_by_scope: HashMap<String, Vec<DocumentId>>,
}

#[derive(Debug)]
struct Inner {
    state: State,
    next_id: i64,
    next_seq: i64,
    closed: bool,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            state: State::default(),
            // The root conversation ID (1) is reserved.
            next_id: 2,
            next_seq: 1,
            closed: false,
        }
    }
}

/// A validated, detached commit that has not changed observable state yet.
#[derive(Clone, Debug)]
pub struct PreparedCommit {
    /// The sequence the commit will carry.
    pub seq: Seq,
    /// Deeply detached writes, with document copies resolved to creates.
    pub writes: Vec<StorageWrite>,
}

/// Detached in-memory reference implementation of [`Storage`].
#[derive(Debug, Default)]
pub struct MemoryStorage {
    inner: Mutex<Inner>,
    /// Serializes `prepare_commit` + `apply_prepared` pairs issued through
    /// [`Storage::commit`], so two concurrent commits cannot prepare the same
    /// sequence. Callers that drive the two halves themselves own this.
    commit_lock: Mutex<()>,
    /// Test seam (R1-L3-002): visible entries materialized by a scan since the
    /// last reset. Every materialized entry is exactly one deep clone of an
    /// `EntryRecord` — the old O(n^2) shape materialized the whole remaining
    /// fork chain per page, the fixed shape only `limit + 1`.
    entry_scan_materialized: AtomicUsize,
}

impl MemoryStorage {
    /// How many visible entries the scans on this storage materialized since
    /// the last [`Self::reset_entry_scan_materialized`] (test seam, R1-L3-002).
    ///
    /// Each increment corresponds to one deep `EntryRecord` clone handed to the
    /// `limit + 1` over-fetch window. A paged scan over a fork chain must
    /// materialize `limit + 1` records per page, not the whole remaining set.
    #[doc(hidden)]
    pub fn entry_scan_materialized(&self) -> usize {
        self.entry_scan_materialized.load(Ordering::Relaxed)
    }

    /// Reset [`Self::entry_scan_materialized`] (test seam, R1-L3-002).
    #[doc(hidden)]
    pub fn reset_entry_scan_materialized(&self) {
        self.entry_scan_materialized.store(0, Ordering::Relaxed);
    }

    /// Create an empty storage. The root conversation ID is reserved, so the
    /// first minted ID is 2.
    pub fn new() -> Self {
        Self::default()
    }

    /// Raise the mint watermark so the next [`Storage::mint_id`] returns an
    /// ID greater than `id`.
    ///
    /// The JSONL backend calls this on reopen to restore IDs that were minted
    /// but never stored in a commit (they are not discoverable from the
    /// records, so the backend journals them separately).
    pub(crate) async fn seed_minted_id(&self, id: i64) {
        let mut inner = self.inner.lock().await;
        // Only the largest ID the wire format can carry may raise the
        // watermark, and it raises it to the first ID PAST the ceiling so the
        // exhausted state is explicit. The previous `id.saturating_add(1)` at
        // `i64::MAX` seeded exactly the exhausted value: `mint_id` returned it
        // and then failed its own `checked_add`, wedging the store one ID below
        // exhaustion instead of clamping the corrupt journal line away.
        let seeded_next = id.clamp(0, MAX_WIRE_INTEGER).saturating_add(1);
        inner.next_id = inner.next_id.max(seeded_next);
    }

    /// Validate and detach one commit without changing observable state.
    ///
    /// The caller must serialize the matching [`Self::apply_prepared`] against
    /// every other commit.
    pub async fn prepare_commit(
        &self,
        writes: Vec<StorageWrite>,
    ) -> Result<PreparedCommit, StorageError> {
        let seq = {
            let inner = self.inner.lock().await;
            // The ceiling is the wire-safe integer, not `i64::MAX`: a sequence
            // above it cannot be read back exactly (and would be rejected on
            // the next recovery), so exhausting the space must fail the commit
            // rather than write a number no reader can reproduce.
            if inner.next_seq > MAX_WIRE_INTEGER {
                return Err(StorageError::Io(
                    "Memory sequence space is exhausted".to_owned(),
                ));
            }
            Seq::from_raw(inner.next_seq)
        };
        self.prepare_commit_at(writes, seq).await
    }

    /// Validate and detach one commit that must carry `seq`.
    ///
    /// Recovery uses this to replay markers with the sequence they were
    /// written with (gaps are permitted). The caller must serialize the
    /// matching [`Self::apply_prepared`] against every other commit.
    pub async fn prepare_commit_at(
        &self,
        writes: Vec<StorageWrite>,
        seq: Seq,
    ) -> Result<PreparedCommit, StorageError> {
        let inner = self.inner.lock().await;
        assert_open(&inner)?;
        if seq.as_i64() < inner.next_seq {
            return Err(StorageError::invalid(format!(
                "Commit sequence {} does not strictly increase",
                seq
            )));
        }
        let writes = resolve_document_copies(&inner.state, writes)?;
        check_global_ids(&inner.state, &writes)?;
        let actions = prepare_document_actions(&writes)?;
        check_document_actions(&inner.state, &actions)?;
        Ok(PreparedCommit { seq, writes })
    }

    /// Apply a commit produced by [`Self::prepare_commit`].
    pub async fn apply_prepared(&self, prepared: PreparedCommit) -> Result<Seq, StorageError> {
        let mut inner = self.inner.lock().await;
        assert_open(&inner)?;
        if prepared.seq.as_i64() < inner.next_seq {
            return Err(StorageError::invalid(format!(
                "Commit sequence {} does not strictly increase",
                prepared.seq
            )));
        }
        let following_seq = prepared
            .seq
            .as_i64()
            .checked_add(1)
            .ok_or_else(|| StorageError::Io("Memory sequence space is exhausted".to_owned()))?;
        let actions = prepare_document_actions(&prepared.writes)?;
        apply_commit(&mut inner.state, prepared.writes, &actions, prepared.seq);
        inner.next_seq = following_seq;
        Ok(prepared.seq)
    }

    fn materialize_document(
        state: &State,
        id: DocumentId,
        at: DocumentPoint,
    ) -> Result<Option<StoredDocument>, StorageError> {
        let Some(stored) = state.documents.get(&id) else {
            return Ok(None);
        };
        if at != DocumentPoint::Current && stored.record.is_current_only() {
            return Err(StorageError::Request(StorageRequestError::new(format!(
                "Document {id} does not retain historical content"
            ))));
        }
        if !is_alive_at(&stored.record, at) {
            return Ok(None);
        }
        let revisions: Vec<&Revision> = match at {
            DocumentPoint::Current => stored.revisions.iter().collect(),
            DocumentPoint::Seq(seq) => stored
                .revisions
                .iter()
                .filter(|revision| revision.seq <= seq)
                .collect(),
        };
        let base_index = revisions
            .iter()
            .rposition(|revision| matches!(revision.content, DocumentContent::Base { .. }))
            .ok_or_else(|| {
                StorageError::invalid(format!("Document {id} is missing a required base"))
            })?;
        let (version, value) = match &revisions[base_index].content {
            DocumentContent::Base { version, value } => (*version, value.clone()),
            DocumentContent::Delta { .. } => {
                return Err(StorageError::invalid(format!(
                    "Document {id} is missing a required base"
                )));
            }
        };
        let mut batches = Vec::new();
        for revision in &revisions[base_index + 1..] {
            match &revision.content {
                DocumentContent::Delta {
                    version: delta_version,
                    ops,
                } if *delta_version == version => batches.push(ops.clone()),
                _ => {
                    return Err(StorageError::invalid(format!(
                        "Document {id} crosses a stored version boundary without a base"
                    )));
                }
            }
        }
        let materialized = apply_immutable_batches(&serde_json::Value::Object(value), batches)
            .map_err(|error| {
                StorageError::invalid(format!("Document {id} cannot be materialized: {error}"))
            })?;
        let serde_json::Value::Object(value) = materialized else {
            return Err(StorageError::invalid(format!(
                "Document {id} materialized to a non-object value"
            )));
        };
        Ok(Some(StoredDocument {
            record: stored.record.clone(),
            version,
            value,
            deltas_since_base: revisions.len() - base_index - 1,
        }))
    }

    fn conversation_ids_for_query<'a>(
        state: &'a State,
        query: &ConversationQuery,
    ) -> &'a [ConversationId] {
        if let Some(task_id) = query.owner_task_id {
            state
                .conversation_ids_by_owner_task
                .get(&task_id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        } else if let Some(conversation_id) = query.owner_conversation_id {
            state
                .conversation_ids_by_owner_conversation
                .get(&conversation_id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        } else {
            &state.conversation_ids
        }
    }

    /// Visible entries newest first: the fork chain's segments from the
    /// requested conversation back to the root.
    ///
    /// Returns borrowed records and stops as soon as `max_items` visible
    /// entries were collected, so a paged scan never copies the whole chain.
    fn visible_entries<'a>(
        state: &'a State,
        conversation_id: ConversationId,
        min_entry_id: Option<EntryId>,
        max_entry_id: Option<EntryId>,
        max_items: usize,
        materialized: &AtomicUsize,
    ) -> Result<Vec<&'a EntryRecord>, StorageError> {
        require_conversation(state, conversation_id)?;
        let min = min_entry_id.map_or(i64::MIN, |id| id.as_i64());
        let max = max_entry_id.map_or(i64::MAX, |id| id.as_i64());
        let mut out = Vec::new();
        if max_items == 0 {
            return Ok(out);
        }
        let mut current = conversation_id;
        let mut upper = max;
        // Parent links are not validated for acyclicity on write, so a
        // self-referential or two-node cycle would spin forever here; the
        // shared guard stops at the first repeat.
        let mut ancestry = super::Ancestry::new();
        'segments: loop {
            if ancestry.first_repeat(current) {
                break;
            }
            let ids = state
                .entry_ids
                .get(&current)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let raw: Vec<i64> = ids.iter().map(|id| id.as_i64()).collect();
            let end = upper_bound(&raw, upper);
            for index in (0..end).rev() {
                let id = ids[index];
                if id.as_i64() < min {
                    break;
                }
                if let Some(entry) = state.entries.get(&id) {
                    materialized.fetch_add(1, Ordering::Relaxed);
                    out.push(entry);
                    if out.len() >= max_items {
                        break 'segments;
                    }
                }
            }
            let Some(parent) = state
                .conversations
                .get(&current)
                .and_then(|conversation| conversation.parent.as_ref())
            else {
                break;
            };
            upper = upper.min(parent.at.as_i64());
            if upper < min {
                break;
            }
            current = parent.conversation_id;
        }
        Ok(out)
    }

    /// Visible entries oldest first: the fork chain's segments from the root
    /// conversation forward.
    ///
    /// Like [`Self::visible_entries`], it returns borrowed records and stops
    /// once `max_items` entries were collected.
    fn visible_entries_ascending<'a>(
        state: &'a State,
        conversation_id: ConversationId,
        min_entry_id: Option<EntryId>,
        max_entry_id: Option<EntryId>,
        max_items: usize,
        materialized: &AtomicUsize,
    ) -> Result<Vec<&'a EntryRecord>, StorageError> {
        require_conversation(state, conversation_id)?;
        let min = min_entry_id.map_or(i64::MIN, |id| id.as_i64());
        let max = max_entry_id.map_or(i64::MAX, |id| id.as_i64());
        let mut segments: Vec<(ConversationId, i64)> = Vec::new();
        if max_items == 0 {
            return Ok(Vec::new());
        }
        let mut current = conversation_id;
        let mut upper = max;
        // Same shared cycle guard as the descending walk.
        let mut ancestry = super::Ancestry::new();
        loop {
            if ancestry.first_repeat(current) {
                break;
            }
            segments.push((current, upper));
            let Some(parent) = state
                .conversations
                .get(&current)
                .and_then(|conversation| conversation.parent.as_ref())
            else {
                break;
            };
            upper = upper.min(parent.at.as_i64());
            if upper < min {
                break;
            }
            current = parent.conversation_id;
        }
        let mut out = Vec::new();
        for (current, upper) in segments.into_iter().rev() {
            let ids = state
                .entry_ids
                .get(&current)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let raw: Vec<i64> = ids.iter().map(|id| id.as_i64()).collect();
            let start = lower_bound(&raw, min);
            for id in ids.iter().skip(start) {
                if id.as_i64() > upper {
                    break;
                }
                if let Some(entry) = state.entries.get(id) {
                    materialized.fetch_add(1, Ordering::Relaxed);
                    out.push(entry);
                    if out.len() >= max_items {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }
}

fn assert_open(inner: &Inner) -> Result<(), StorageError> {
    if inner.closed {
        return Err(StorageError::closed("MemoryStorage"));
    }
    Ok(())
}

fn require_conversation(
    state: &State,
    conversation_id: ConversationId,
) -> Result<(), StorageError> {
    if state.conversations.contains_key(&conversation_id) {
        Ok(())
    } else {
        Err(StorageError::Request(StorageRequestError::new(format!(
            "Unknown conversation: {conversation_id}"
        ))))
    }
}

fn is_alive_at(record: &DocumentRecord, at: DocumentPoint) -> bool {
    match at {
        DocumentPoint::Current => record.retired_at.is_none(),
        DocumentPoint::Seq(seq) => {
            record.created_at <= seq && record.retired_at.is_none_or(|retired| seq < retired)
        }
    }
}

fn scope_key(scope: &DocumentScope) -> String {
    match scope {
        DocumentScope::Session => "[\"session\"]".to_owned(),
        DocumentScope::Conversation { conversation_id } => {
            format!("[\"conversation\",{}]", conversation_id.as_i64())
        }
        DocumentScope::Task { task_id } => format!("[\"task\",{}]", task_id.as_i64()),
    }
}

fn address_key(address: &DocumentAddress) -> String {
    // `{:?}` is a stable, injective rendering for these strings and cannot
    // fail, so the identity of an address never depends on serialization.
    let family = match &address.key {
        Some(key) => format!("[\"family\",{key:?}]"),
        None => "[\"singleton\"]".to_owned(),
    };
    format!(
        "[{:?}, {}, {}]",
        address.kind,
        scope_key(&address.scope),
        family
    )
}

fn record_address_key(record: &DocumentCreate) -> String {
    address_key(&DocumentAddress {
        kind: record.kind.clone(),
        scope: record.scope,
        key: record.key.clone(),
    })
}

fn record_address_key_of(record: &DocumentRecord) -> String {
    address_key(&DocumentAddress {
        kind: record.kind.clone(),
        scope: record.scope,
        key: record.key.clone(),
    })
}

fn lower_bound<T: Copy + Ord>(values: &[T], target: T) -> usize {
    values.partition_point(|value| *value < target)
}

fn upper_bound<T: Copy + Ord>(values: &[T], target: T) -> usize {
    values.partition_point(|value| *value <= target)
}

fn insert_sorted<T: Copy + Ord>(values: &mut Vec<T>, value: T) {
    if values.last().is_none_or(|last| *last < value) {
        values.push(value);
    } else {
        let index = lower_bound(values, value);
        values.insert(index, value);
    }
}

fn remove_sorted<T: Copy + Ord>(values: &mut Vec<T>, value: T) {
    let index = lower_bound(values, value);
    if values.get(index) == Some(&value) {
        values.remove(index);
    }
}

/// Drop one submission record and every index entry that names it, keeping the
/// three submission indexes consistent.
///
/// This is the memory backend's counterpart to the SQLite backend's
/// `DELETE FROM submissions WHERE conversation_id = ? AND request_id = ?
/// AND id <> ?`: a duplicate request key replaces the previous holder inside
/// the same commit, so a scan, `submission_by_request` and the status index
/// must all stop naming it (P2-7).
///
/// The record's ID claim in `record_types` stays, matching SQLite: the
/// `record_ids` row is written with `INSERT OR IGNORE` and a replaced record
/// keeps its claim there too, so an ID is never handed to a second record of a
/// different type.
fn discard_submission(state: &mut State, id: SubmissionId) {
    let Some(record) = state.submissions.remove(&id) else {
        return;
    };
    remove_sorted(&mut state.submission_ids, id);
    if let Some(ids) = state.submission_ids_by_status.get_mut(&record.status) {
        remove_sorted(ids, id);
    }
    if let Some(request_id) = &record.request_id {
        let key = (record.conversation_id, request_id.clone());
        if state.submission_ids_by_request.get(&key) == Some(&id) {
            state.submission_ids_by_request.remove(&key);
        }
    }
}

fn insert_map_id<K: std::hash::Hash + Eq, I: Copy + Ord>(
    index: &mut HashMap<K, Vec<I>>,
    key: K,
    id: I,
) {
    insert_sorted(index.entry(key).or_default(), id);
}

/// Indexes of sorted IDs in scan order, after the cursor's ID when there is one.
fn scan_indexes(ids: &[i64], start: ScanStart) -> Vec<usize> {
    match start.order {
        ScanOrder::Ascending => {
            let first = start
                .after
                .map(|after| upper_bound(ids, after))
                .unwrap_or(0);
            (first..ids.len()).collect()
        }
        ScanOrder::Descending => {
            let end = start
                .after
                .map(|after| lower_bound(ids, after))
                .unwrap_or(ids.len());
            (0..end).rev().collect()
        }
    }
}

/// One page of a sorted in-memory index, filtered by `keep` and cut to `limit`.
///
/// `scan_conversations`, `scan_tasks` and `scan_submissions` are the same
/// cursor walk over a sorted id list: resolve the start, walk the indexes,
/// drop ids the map no longer holds, apply the query's filters, then hand the
/// survivors to `page_of_owned`. The callers differ only in the index, the
/// map, the id accessor and the filter.
fn scan_indexed_page<'a, K, T>(
    ids: &'a [K],
    start: ScanStart,
    limit: usize,
    id_of: impl Fn(&K) -> i64,
    lookup: impl Fn(&K) -> Option<&'a T>,
    mut keep: impl FnMut(&T) -> bool,
    record_id: impl Fn(&T) -> i64,
) -> (Vec<T>, Option<Cursor>)
where
    K: Copy,
    T: Clone + 'a,
{
    let raw: Vec<i64> = ids.iter().map(&id_of).collect();
    let mut values = Vec::new();
    for index in scan_indexes(&raw, start) {
        if values.len() > limit {
            break;
        }
        let Some(value) = lookup(&ids[index]) else {
            continue;
        };
        if keep(value) {
            values.push(value.clone());
        }
    }
    page_of_owned(values, limit, start.order, record_id)
}

fn resolve_document_copies(
    state: &State,
    writes: Vec<StorageWrite>,
) -> Result<Vec<StorageWrite>, StorageError> {
    if !writes
        .iter()
        .any(|write| matches!(write, StorageWrite::DocumentCopy { .. }))
    {
        return Ok(writes);
    }
    let mut changed = Vec::new();
    for write in &writes {
        match write {
            StorageWrite::DocumentCreate { record, .. }
            | StorageWrite::DocumentCopy { record, .. } => {
                changed.push(record.id);
            }
            StorageWrite::DocumentChange { id, .. } | StorageWrite::DocumentRetire { id } => {
                changed.push(*id)
            }
            _ => {}
        }
    }
    let mut resolved = Vec::with_capacity(writes.len());
    for write in writes {
        let StorageWrite::DocumentCopy { record, source } = write else {
            resolved.push(write);
            continue;
        };
        if changed.contains(&source.id) {
            return Err(StorageError::invalid(format!(
                "Document copy {} was rejected: fork source document {} is changed in the copy batch",
                record.id, source.id
            )));
        }
        let stored =
            MemoryStorage::materialize_document(state, source.id, source.at).map_err(|error| {
                StorageError::invalid(format!("Document copy {} was rejected: {error}", record.id))
            })?;
        let stored = stored.ok_or_else(|| {
            StorageError::invalid(format!(
                "Document copy {} was rejected: fork source document {} cannot be read",
                record.id, source.id
            ))
        })?;
        let source_is_conversation =
            matches!(stored.record.scope, DocumentScope::Conversation { .. });
        let target_is_conversation = matches!(record.scope, DocumentScope::Conversation { .. });
        if !source_is_conversation
            || !target_is_conversation
            || stored.record.kind != record.kind
            || stored.record.key != record.key
            || stored.record.history != record.history
            || stored.record.fork != record.fork
        {
            return Err(StorageError::invalid(format!(
                "Document copy {} was rejected: fork source document {} does not match the copied record",
                record.id, source.id
            )));
        }
        resolved.push(StorageWrite::DocumentCreate {
            record,
            content: DocumentContent::Base {
                version: stored.version,
                value: stored.value,
            },
        });
    }
    Ok(resolved)
}

fn check_global_ids(state: &State, writes: &[StorageWrite]) -> Result<(), StorageError> {
    let mut claimed: HashMap<i64, TableName> = HashMap::new();
    for write in writes {
        let (table, id) = match write {
            StorageWrite::Conversation { value } => (TableName::Conversation, value.id.as_i64()),
            StorageWrite::Entry { value } => (TableName::Entry, value.id.as_i64()),
            StorageWrite::Task { value } => (TableName::Task, value.id.as_i64()),
            StorageWrite::Submission { value } => (TableName::Submission, value.id.as_i64()),
            StorageWrite::DocumentCreate { record, .. }
            | StorageWrite::DocumentCopy { record, .. } => {
                (TableName::Document, record.id.as_i64())
            }
            StorageWrite::DocumentChange { .. } | StorageWrite::DocumentRetire { .. } => continue,
        };
        let existing = state.record_types.get(&id).copied();
        check_claimed_id(id, table, existing, &mut claimed)?;
    }
    Ok(())
}

fn prepare_document_actions(
    writes: &[StorageWrite],
) -> Result<BTreeMap<DocumentId, DocumentAction>, StorageError> {
    let mut actions: BTreeMap<DocumentId, DocumentAction> = BTreeMap::new();
    for write in writes {
        match write {
            StorageWrite::DocumentCreate { record, content } => {
                let action = actions.entry(record.id).or_default();
                if action.create.is_some() || action.content.is_some() {
                    return Err(StorageError::invalid(format!(
                        "Document {} has more than one content command",
                        record.id
                    )));
                }
                action.create = Some(record.clone());
                action.content = Some(content.clone());
            }
            StorageWrite::DocumentChange { id, content } => {
                let action = actions.entry(*id).or_default();
                if action.content.is_some() {
                    return Err(StorageError::invalid(format!(
                        "Document {id} has more than one content command"
                    )));
                }
                action.content = Some(content.clone());
            }
            StorageWrite::DocumentRetire { id } => {
                let action = actions.entry(*id).or_default();
                if action.retire {
                    return Err(StorageError::invalid(format!(
                        "Document {id} is retired more than once"
                    )));
                }
                action.retire = true;
            }
            _ => {}
        }
    }
    Ok(actions)
}

fn check_document_actions(
    state: &State,
    actions: &BTreeMap<DocumentId, DocumentAction>,
) -> Result<(), StorageError> {
    let mut live_counts: HashMap<String, i64> = HashMap::new();
    for (id, action) in actions {
        let existing = state.documents.get(id);
        if action.create.is_none() && existing.is_none() {
            return Err(StorageError::invalid(format!("Unknown document: {id}")));
        }
        if action.create.is_some() && existing.is_some() {
            return Err(StorageError::invalid(format!(
                "Document {id} already exists"
            )));
        }
        if existing
            .and_then(|stored| stored.record.retired_at)
            .is_some()
        {
            return Err(StorageError::invalid(format!("Document {id} is retired")));
        }
        if action.create.is_some()
            && action
                .content
                .as_ref()
                .is_some_and(|content| !matches!(content, DocumentContent::Base { .. }))
        {
            return Err(StorageError::invalid(format!(
                "Document {id} creation requires a base"
            )));
        }
        if let Some(DocumentContent::Delta { version, .. }) = &action.content {
            let Some(previous) = existing.and_then(|stored| stored.revisions.last()) else {
                return Err(StorageError::invalid(format!(
                    "Document {id} delta has no base"
                )));
            };
            if previous.content.version() != *version {
                return Err(StorageError::invalid(format!(
                    "Document {id} version transition requires a base"
                )));
            }
        }

        let key = match (&action.create, existing) {
            (Some(create), _) => record_address_key(create),
            (None, Some(stored)) => record_address_key_of(&stored.record),
            (None, None) => continue,
        };
        let current_id = state
            .document_addresses
            .get(&key)
            .and_then(|index| index.current_id);
        let mut live = live_counts
            .get(&key)
            .copied()
            .unwrap_or_else(|| i64::from(current_id.is_some()));
        if action.retire && current_id == Some(*id) {
            live -= 1;
        }
        if action.create.is_some() && !action.retire {
            live += 1;
        }
        live_counts.insert(key, live);
    }

    for live in live_counts.values() {
        if *live > 1 {
            return Err(StorageError::invalid(
                "Document address already has a current incarnation",
            ));
        }
    }
    Ok(())
}

fn apply_commit(
    state: &mut State,
    writes: Vec<StorageWrite>,
    actions: &BTreeMap<DocumentId, DocumentAction>,
    seq: Seq,
) {
    // Consume the batch so each record moves into the state exactly once.
    // Recovery replays markers that may hold a whole 100 MB transcript; a
    // clone here would keep every record alive twice until the batch drops.
    for write in writes {
        match write {
            StorageWrite::Conversation { value } => {
                let id = value.id;
                state
                    .record_types
                    .insert(id.as_i64(), TableName::Conversation);
                if let Some(owner) = &value.owner {
                    insert_map_id(
                        &mut state.conversation_ids_by_owner_conversation,
                        owner.conversation_id,
                        id,
                    );
                    insert_map_id(&mut state.conversation_ids_by_owner_task, owner.task_id, id);
                }
                state.conversations.insert(id, value);
                insert_sorted(&mut state.conversation_ids, id);
            }
            StorageWrite::Entry { value } => {
                let id = value.id;
                let conversation_id = value.conversation_id;
                let is_head = value.head.is_some();
                state.record_types.insert(id.as_i64(), TableName::Entry);
                state.entries.insert(id, value);
                state.entry_commit_seqs.insert(id, seq);
                insert_sorted(state.entry_ids.entry(conversation_id).or_default(), id);
                if is_head {
                    insert_sorted(state.head_entry_ids.entry(conversation_id).or_default(), id);
                }
            }
            StorageWrite::Task { value } => {
                let id = value.id;
                state.record_types.insert(id.as_i64(), TableName::Task);
                let status = value.state.status();
                match state.tasks.get(&id) {
                    None => {
                        insert_sorted(&mut state.task_ids, id);
                        insert_sorted(state.task_ids_by_status.entry(status).or_default(), id);
                    }
                    Some(previous) => {
                        let previous_status = previous.state.status();
                        if previous_status != status {
                            if let Some(ids) = state.task_ids_by_status.get_mut(&previous_status) {
                                remove_sorted(ids, id);
                            }
                            insert_sorted(state.task_ids_by_status.entry(status).or_default(), id);
                        }
                    }
                }
                state.tasks.insert(id, value.as_ref().clone());
            }
            StorageWrite::Submission { value } => {
                let id = value.id;
                state
                    .record_types
                    .insert(id.as_i64(), TableName::Submission);
                // A request key resolves to exactly one record. The SQLite
                // backend enforces that with a partial unique index over
                // `(conversation_id, request_id)` and, inside one commit,
                // deletes the previous holder before inserting the new id. Do
                // the same here so both backends answer the same way: a scan
                // must not return the superseded submission, and
                // `submission_by_request` must name the same record either
                // backend stores (P2-7).
                if let Some(request_id) = &value.request_id {
                    let key = (value.conversation_id, request_id.clone());
                    if let Some(previous_id) = state.submission_ids_by_request.get(&key).copied() {
                        if previous_id != id {
                            discard_submission(state, previous_id);
                        }
                    }
                }
                let previous = state.submissions.get(&id).cloned();
                match &previous {
                    None => {
                        insert_sorted(&mut state.submission_ids, id);
                        insert_sorted(
                            state
                                .submission_ids_by_status
                                .entry(value.status)
                                .or_default(),
                            id,
                        );
                    }
                    Some(previous) => {
                        if previous.status != value.status {
                            if let Some(ids) =
                                state.submission_ids_by_status.get_mut(&previous.status)
                            {
                                remove_sorted(ids, id);
                            }
                            insert_sorted(
                                state
                                    .submission_ids_by_status
                                    .entry(value.status)
                                    .or_default(),
                                id,
                            );
                        }
                    }
                }
                if let Some(previous) = &previous {
                    if let Some(request_id) = &previous.request_id {
                        let key = (previous.conversation_id, request_id.clone());
                        if state.submission_ids_by_request.get(&key) == Some(&id) {
                            state.submission_ids_by_request.remove(&key);
                        }
                    }
                }
                let conversation_id = value.conversation_id;
                let request_id = value.request_id.clone();
                state.submissions.insert(id, value);
                if let Some(request_id) = request_id {
                    state
                        .submission_ids_by_request
                        .insert((conversation_id, request_id), id);
                }
            }
            StorageWrite::DocumentCreate { .. }
            | StorageWrite::DocumentCopy { .. }
            | StorageWrite::DocumentChange { .. }
            | StorageWrite::DocumentRetire { .. } => {}
        }
    }

    apply_document_actions(state, actions, seq);
}

fn apply_document_actions(
    state: &mut State,
    actions: &BTreeMap<DocumentId, DocumentAction>,
    seq: Seq,
) {
    for (id, action) in actions {
        if let Some(create) = &action.create {
            let record = DocumentRecord {
                id: create.id,
                kind: create.kind.clone(),
                key: create.key.clone(),
                created_at: seq,
                retired_at: action.retire.then_some(seq),
                scope: create.scope,
                history: create.history,
                fork: create.fork,
            };
            let content = action.content.clone().unwrap_or(DocumentContent::Base {
                version: 1,
                value: JsonObject::new(),
            });
            state.record_types.insert(id.as_i64(), TableName::Document);
            state.documents.insert(
                *id,
                StoredDocumentState {
                    record: record.clone(),
                    revisions: vec![Revision { content, seq }],
                },
            );
            let address = state
                .document_addresses
                .entry(record_address_key_of(&record))
                .or_default();
            insert_sorted(&mut address.ids, *id);
            insert_sorted(
                state
                    .document_ids_by_scope
                    .entry(scope_key(&record.scope))
                    .or_default(),
                *id,
            );
        } else if let Some(content) = &action.content {
            if let Some(stored) = state.documents.get_mut(id) {
                if matches!(content, DocumentContent::Base { .. })
                    && stored.record.is_current_only()
                {
                    stored.revisions = vec![Revision {
                        content: content.clone(),
                        seq,
                    }];
                } else {
                    stored.revisions.push(Revision {
                        content: content.clone(),
                        seq,
                    });
                }
            }
        }

        if action.retire && action.create.is_none() {
            if let Some(stored) = state.documents.get_mut(id) {
                stored.record.retired_at = Some(seq);
                if stored.record.is_current_only() {
                    stored.revisions.clear();
                }
            }
        }

        if action.create.is_some() || action.retire {
            let Some(record) = state.documents.get(id).map(|stored| stored.record.clone()) else {
                continue;
            };
            let key = record_address_key_of(&record);
            let retired = record.retired_at.is_some();
            if let Some(address) = state.document_addresses.get_mut(&key) {
                if action.retire && address.current_id == Some(*id) {
                    address.current_id = None;
                }
                if action.create.is_some() && !retired {
                    address.current_id = Some(*id);
                }
            }
        }
    }
}

impl Storage for MemoryStorage {
    fn commit(&self, writes: Vec<StorageWrite>) -> StorageFuture<'_, Result<Seq, StorageError>> {
        Box::pin(async move {
            let _guard = self.commit_lock.lock().await;
            let prepared = self.prepare_commit(writes).await?;
            self.apply_prepared(prepared).await
        })
    }

    fn mint_id(&self) -> StorageFuture<'_, Result<i64, StorageError>> {
        // Raw number: brands are compile-time only, so the caller brands it at
        // the trusted boundary with `decode_id`.
        Box::pin(async move {
            let mut inner = self.inner.lock().await;
            assert_open(&inner)?;
            let watermark = match inner.state.record_types.keys().copied().max() {
                Some(max) => max
                    .checked_add(1)
                    .filter(|next| *next <= MAX_WIRE_INTEGER + 1)
                    .ok_or_else(|| StorageError::Io("Memory ID space is exhausted".to_owned()))?,
                None => 2,
            };
            inner.next_id = inner.next_id.max(watermark);
            // The ceiling is the wire-safe integer, not `i64::MAX`: an ID a
            // JavaScript reader cannot represent exactly must never be minted.
            if inner.next_id > MAX_WIRE_INTEGER {
                return Err(StorageError::Io("Memory ID space is exhausted".to_owned()));
            }
            let id = inner.next_id;
            inner.next_id = id + 1;
            Ok(id)
        })
    }

    fn conversation(
        &self,
        id: ConversationId,
    ) -> StorageFuture<'_, Result<Option<ConversationRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            Ok(inner.state.conversations.get(&id).cloned())
        })
    }

    fn scan_conversations(
        &self,
        query: ConversationQuery,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> StorageFuture<'_, Result<Page<ConversationRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let ids = Self::conversation_ids_for_query(state, &query);
            let start = scan_start(query.order, cursor.as_ref(), ScanOrder::Ascending)?;
            let (items, next) = scan_indexed_page(
                ids,
                start,
                limit,
                |id| id.as_i64(),
                |id| state.conversations.get(id),
                |value| match query.owner_conversation_id {
                    Some(owner) => {
                        value.owner.as_ref().map(|owner| owner.conversation_id) == Some(owner)
                    }
                    None => true,
                },
                |value| value.id.as_i64(),
            );
            Ok(Page { items, next })
        })
    }

    fn entry(&self, id: EntryId) -> StorageFuture<'_, Result<Option<EntryWithSeq>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let Some(entry) = state.entries.get(&id) else {
                return Ok(None);
            };
            Ok(Some(EntryWithSeq {
                entry: entry.clone(),
                commit_seq: state
                    .entry_commit_seqs
                    .get(&id)
                    .copied()
                    .unwrap_or_default(),
            }))
        })
    }

    fn entry_in(
        &self,
        conversation_id: ConversationId,
        id: EntryId,
    ) -> StorageFuture<'_, Result<Option<EntryWithSeq>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let visible = Self::visible_entries(
                state,
                conversation_id,
                Some(id),
                Some(id),
                1,
                &self.entry_scan_materialized,
            )?;
            let Some(entry) = visible.into_iter().next() else {
                return Ok(None);
            };
            Ok(Some(EntryWithSeq {
                entry: entry.clone(),
                commit_seq: state
                    .entry_commit_seqs
                    .get(&id)
                    .copied()
                    .unwrap_or_default(),
            }))
        })
    }

    fn find_latest_head_marker(
        &self,
        conversation_id: ConversationId,
        at_or_before_entry_id: Option<EntryId>,
    ) -> StorageFuture<'_, Result<Option<EntryRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            require_conversation(state, conversation_id)?;
            let mut current = conversation_id;
            let mut upper = at_or_before_entry_id.map_or(i64::MAX, |id| id.as_i64());
            // An acyclic parent chain is not enforced on write; a cycle would
            // spin forever while holding the state mutex and wedge every later
            // storage call. Report "no head marker" at the first repeat.
            let mut ancestry = super::Ancestry::new();
            loop {
                if ancestry.first_repeat(current) {
                    return Ok(None);
                }
                let ids = state
                    .head_entry_ids
                    .get(&current)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let raw: Vec<i64> = ids.iter().map(|id| id.as_i64()).collect();
                let index = upper_bound(&raw, upper);
                if index > 0 {
                    let id = ids[index - 1];
                    if let Some(entry) = state.entries.get(&id) {
                        return Ok(Some(entry.clone()));
                    }
                }
                let Some(parent) = state
                    .conversations
                    .get(&current)
                    .and_then(|conversation| conversation.parent.as_ref())
                else {
                    return Ok(None);
                };
                upper = upper.min(parent.at.as_i64());
                current = parent.conversation_id;
            }
        })
    }

    fn scan_entries(
        &self,
        query: EntryQuery,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> StorageFuture<'_, Result<Page<EntryRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let start = scan_start(query.order, cursor.as_ref(), ScanOrder::Descending)?;
            let mut min_entry_id = query.min_entry_id;
            let mut max_entry_id = query.max_entry_id;
            if let Some(after) = start.after {
                match start.order {
                    ScanOrder::Descending => {
                        let bound = EntryId::from_raw(after.saturating_sub(1));
                        max_entry_id = Some(max_entry_id.map_or(bound, |max| max.min(bound)));
                    }
                    ScanOrder::Ascending => {
                        let bound = EntryId::from_raw(after.saturating_add(1));
                        min_entry_id = Some(min_entry_id.map_or(bound, |min| min.max(bound)));
                    }
                }
            }
            let max_items = limit.saturating_add(1);
            let entries = match start.order {
                ScanOrder::Descending => Self::visible_entries(
                    state,
                    query.conversation_id,
                    min_entry_id,
                    max_entry_id,
                    max_items,
                    &self.entry_scan_materialized,
                )?,
                ScanOrder::Ascending => Self::visible_entries_ascending(
                    state,
                    query.conversation_id,
                    min_entry_id,
                    max_entry_id,
                    max_items,
                    &self.entry_scan_materialized,
                )?,
            };
            let values: Vec<EntryRecord> = entries.into_iter().cloned().collect();
            let (items, next) =
                page_of_owned(values, limit, start.order, |entry| entry.id.as_i64());
            Ok(Page { items, next })
        })
    }

    fn task(&self, id: TaskId) -> StorageFuture<'_, Result<Option<TaskRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            Ok(inner.state.tasks.get(&id).cloned())
        })
    }

    fn scan_tasks(
        &self,
        query: TaskQuery,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> StorageFuture<'_, Result<Page<TaskRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let start = scan_start(query.order, cursor.as_ref(), ScanOrder::Ascending)?;
            let ids = match query.status {
                Some(status) => state
                    .task_ids_by_status
                    .get(&status)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                None => &state.task_ids,
            };
            let (items, next) = scan_indexed_page(
                ids,
                start,
                limit,
                |id| id.as_i64(),
                |id| state.tasks.get(id),
                |value| {
                    query
                        .conversation_id
                        .is_none_or(|conversation_id| value.conversation_id == conversation_id)
                        && query.kind.as_ref().is_none_or(|kind| &value.kind == kind)
                        && query
                            .abort_requested
                            .is_none_or(|flag| value.abort_requested == flag)
                        && query.background.is_none_or(|flag| value.background == flag)
                },
                |value| value.id.as_i64(),
            );
            Ok(Page { items, next })
        })
    }

    fn submission(
        &self,
        id: SubmissionId,
    ) -> StorageFuture<'_, Result<Option<SubmissionRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            Ok(inner.state.submissions.get(&id).cloned())
        })
    }

    fn scan_submissions(
        &self,
        query: SubmissionQuery,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> StorageFuture<'_, Result<Page<SubmissionRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let start = scan_start(query.order, cursor.as_ref(), ScanOrder::Ascending)?;
            let ids = match query.status {
                Some(status) => state
                    .submission_ids_by_status
                    .get(&status)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                None => &state.submission_ids,
            };
            let (items, next) = scan_indexed_page(
                ids,
                start,
                limit,
                |id| id.as_i64(),
                |id| state.submissions.get(id),
                |value| {
                    query
                        .conversation_id
                        .is_none_or(|conversation_id| value.conversation_id == conversation_id)
                },
                |value| value.id.as_i64(),
            );
            Ok(Page { items, next })
        })
    }

    fn submission_by_request(
        &self,
        conversation_id: ConversationId,
        request_id: &str,
    ) -> StorageFuture<'_, Result<Option<SubmissionRecord>, StorageError>> {
        // Own the key so the returned future borrows only `self`.
        let request_id = request_id.to_owned();
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let Some(id) = state
                .submission_ids_by_request
                .get(&(conversation_id, request_id))
            else {
                return Ok(None);
            };
            Ok(state.submissions.get(id).cloned())
        })
    }

    fn find_document(
        &self,
        address: DocumentAddress,
        at: DocumentPoint,
    ) -> StorageFuture<'_, Result<Option<DocumentRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let Some(index) = state.document_addresses.get(&address_key(&address)) else {
                return Ok(None);
            };
            match at {
                DocumentPoint::Current => Ok(index
                    .current_id
                    .and_then(|id| state.documents.get(&id))
                    .map(|stored| stored.record.clone())),
                DocumentPoint::Seq(_) => {
                    for id in &index.ids {
                        if let Some(stored) = state.documents.get(id) {
                            if is_alive_at(&stored.record, at) {
                                return Ok(Some(stored.record.clone()));
                            }
                        }
                    }
                    Ok(None)
                }
            }
        })
    }

    fn document(
        &self,
        id: DocumentId,
        at: DocumentPoint,
    ) -> StorageFuture<'_, Result<Option<StoredDocument>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            Self::materialize_document(&inner.state, id, at)
        })
    }

    fn scan_documents(
        &self,
        query: DocumentQuery,
        limit: usize,
        cursor: Option<Cursor>,
    ) -> StorageFuture<'_, Result<Page<DocumentRecord>, StorageError>> {
        Box::pin(async move {
            let inner = self.inner.lock().await;
            assert_open(&inner)?;
            let state = &inner.state;
            let at = query.at.to_point();
            let ids = state
                .document_ids_by_scope
                .get(&scope_key(&query.scope))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let start = match cursor.as_ref() {
                None => 0,
                Some(cursor) => {
                    if cursor.after < 0 {
                        return Err(StorageError::Request(StorageRequestError::new(
                            "Invalid storage cursor",
                        )));
                    }
                    upper_bound(
                        &ids.iter().map(|id| id.as_i64()).collect::<Vec<_>>(),
                        cursor.after,
                    )
                }
            };
            let mut values = Vec::new();
            for id in ids.iter().skip(start) {
                if values.len() > limit {
                    break;
                }
                let Some(stored) = state.documents.get(id) else {
                    continue;
                };
                if let Some(kind) = &query.kind {
                    if &stored.record.kind != kind {
                        continue;
                    }
                }
                if is_alive_at(&stored.record, at) {
                    values.push(stored.record.clone());
                }
            }
            let (items, next) = page_of_owned(values, limit, ScanOrder::Ascending, |value| {
                value.id.as_i64()
            });
            Ok(Page { items, next })
        })
    }

    fn close(&self) -> StorageFuture<'_, Result<(), StorageError>> {
        Box::pin(async move {
            // Wait for an in-flight commit to finish before declaring the storage
            // closed, so no commit can apply after `close` returned.
            let _guard = self.commit_lock.lock().await;
            self.inner.lock().await.closed = true;
            Ok(())
        })
    }
}
