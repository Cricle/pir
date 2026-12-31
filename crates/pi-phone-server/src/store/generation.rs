//! Generation fencing for persisted session rows.
//!
//! The relay persists session state out of band from the in-memory registry:
//! a connection that already lost ownership (its registry entry was replaced
//! by a reconnect) can still land an upsert, an offline mark, or a soft delete
//! after the successor claimed the same catalog row. `SESSION_WRITERS`
//! therefore records, per session id, which writer last touched the row:
//!
//! * `writer_epoch` — the server boot; every `Store::open` of a data directory
//!   takes a strictly larger epoch, so writers from a previous process (or a
//!   previous open of this one) sort below current writers.
//! * `connection_id` — the agent connection inside that boot.
//! * `generation` — a per-session counter bumped by conditionally applied
//!   writes; a fence never moves backwards.
//! * `tombstone` — why the row was soft-deleted, so an agent delete and a
//!   sticky user delete can be told apart (an agent delete is revivable by a
//!   newer writer, a user delete is not).
//!
//! Rows are JSON rather than the bincode `SessionRow` encoding so fields can
//! be added later without breaking existing databases: `SessionWriterRow`'s
//! fields carry `#[serde(default)]`; a tombstone's fields are required once a
//! tombstone exists.

use serde::{Deserialize, Serialize};

use crate::protocol::SessionRow;

/// Identity of the writer that last touched one session row.
///
/// The derived `Ord` compares `writer_epoch` first and `connection_id`
/// second; that is exactly the order conditional writes use to decide whether
/// an incoming write is newer than (or equal to) the stored one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWriter {
    pub writer_epoch: u64,
    pub connection_id: u64,
}

/// Why a session row is soft-deleted.
///
/// Variant names are the persisted JSON strings; keep them stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TombstoneReason {
    /// The agent reported `session-remove` on a live connection. A writer at
    /// least as new as the tombstone may revive the row.
    AgentRemoved,
    /// The user deleted the session from a phone. Sticky: only an explicit
    /// user delete handler may touch the row again, no agent write revives it.
    UserDeleted,
    /// The row was already soft-deleted before generation fencing existed
    /// (`deleted_at` set, no writer row). Adopted as a tombstone so the old
    /// delete keeps holding against stale writes.
    LegacyDeleted,
}

/// Tombstone recorded on a session writer row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTombstone {
    pub reason: TombstoneReason,
    /// `generation` the tombstone was written at.
    pub at_generation: u64,
    pub writer_epoch: u64,
    pub connection_id: u64,
    pub deleted_at_ms: i64,
}

impl SessionTombstone {
    /// Writer that owns this tombstone.
    pub fn writer(&self) -> SessionWriter {
        SessionWriter {
            writer_epoch: self.writer_epoch,
            connection_id: self.connection_id,
        }
    }
}

/// Persisted fence for one session id (`SESSION_WRITERS` value).
///
/// `SessionWriterRow::default()` is the zero writer: epoch 0, connection 0,
/// generation 0, no tombstone. It is what a session written before this table
/// existed reads as, so the first conditional write adopts it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWriterRow {
    #[serde(default)]
    pub writer_epoch: u64,
    #[serde(default)]
    pub connection_id: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub tombstone: Option<SessionTombstone>,
}

impl SessionWriterRow {
    /// Writer stored on this row (the zero writer when no write is fenced).
    pub fn writer(&self) -> SessionWriter {
        SessionWriter {
            writer_epoch: self.writer_epoch,
            connection_id: self.connection_id,
        }
    }

    /// Reason of the stored tombstone, if the row is soft-deleted.
    pub fn tombstone_reason(&self) -> Option<TombstoneReason> {
        self.tombstone.map(|tombstone| tombstone.reason)
    }

    /// Record `writer` as the last writer; does not touch `generation` or the
    /// tombstone. Callers bump those explicitly.
    pub fn set_writer(&mut self, writer: SessionWriter) {
        self.writer_epoch = writer.writer_epoch;
        self.connection_id = writer.connection_id;
    }
}

/// Why a conditional session write was not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDiscardReason {
    /// The incoming writer sorts below the writer stored on the row.
    StaleWriter,
    /// The row carries a `UserDeleted` or `LegacyDeleted` tombstone, so no
    /// agent write may touch it again.
    Deleted,
    /// The stored `SESSIONS` row could not be decoded. Refuse to overwrite
    /// (or reinterpret) bytes we do not understand.
    CorruptSession,
    /// The stored `SESSION_WRITERS` row could not be decoded and the caller
    /// requires its fence (agent writes). Fail closed instead of adopting a
    /// bogus writer.
    CorruptWriter,
}

/// Result of a conditionally applied upsert.
#[derive(Debug)]
pub enum SessionWriteOutcome {
    /// The row was written; `revived` is true when an `AgentRemoved`
    /// tombstone was cleared.
    Written {
        row: Box<SessionRow>,
        writer: SessionWriterRow,
        revived: bool,
    },
    /// Nothing was written.
    Discarded(SessionDiscardReason),
}

/// Result of a conditionally applied soft delete.
#[derive(Debug)]
pub enum SessionDeleteOutcome {
    /// The row was soft-deleted (or upgraded from `AgentRemoved` to
    /// `UserDeleted`) and the tombstone was written.
    Deleted {
        row: Box<SessionRow>,
        writer: SessionWriterRow,
    },
    /// The row is already deleted (or does not exist for this owner).
    AlreadyDeleted,
    /// Nothing was written.
    Discarded(SessionDiscardReason),
}

/// Tally of a fenced batch upsert
/// (`Store::upsert_sessions_batch_if_current`).
///
/// Every descriptor is judged on its own inside one write transaction, so one
/// stale, deleted or corrupt row never stops the rows behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionBatchReport {
    /// Rows persisted by the batch (including the `revived` ones).
    pub written: usize,
    /// Subset of `written` that cleared an `AgentRemoved` tombstone.
    pub revived: usize,
    /// Rows discarded because the incoming writer sorts below the stored one.
    pub discarded_stale: usize,
    /// Rows discarded because they are deleted: a `UserDeleted`/`LegacyDeleted`
    /// tombstone, or a legacy row adopted as `LegacyDeleted` during the batch.
    /// The ids behind the count are in [`Self::discarded_deleted_ids`].
    pub discarded_deleted: usize,
    /// Catalog ids (`device:local`) counted by [`Self::discarded_deleted`], in
    /// descriptor order. A caller that mirrored the descriptors into an
    /// in-memory registry (agent hello) must remove these ids again: the store
    /// says the row is deleted, so the registry copy is a ghost the catalog
    /// will never serve.
    pub discarded_deleted_ids: Vec<String>,
    /// Rows skipped because the catalog row or its writer fence did not decode.
    /// A corrupt fence fails the agent write closed instead of adopting a bogus
    /// writer.
    pub corrupt: usize,
}

/// Tally of a fenced offline mark (`Store::mark_sessions_offline_if_current`
/// and `Store::mark_device_sessions_offline_if_current`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionOfflineReport {
    /// Rows that were online and are now persisted offline.
    pub changed: usize,
    /// Rows already offline whose writer fence was still claimed (no visible
    /// change, but the fence advanced).
    pub claimed: usize,
    /// Rows skipped because the incoming writer sorts below the stored one.
    pub skipped_stale: usize,
    /// Rows skipped because they are deleted: any tombstone, or a legacy row
    /// whose `deleted_at` predates writer fences.
    pub skipped_deleted: usize,
    /// Ids with no catalog row for this owner.
    pub missing: usize,
    /// Rows skipped because the catalog row or its writer fence did not decode.
    /// A corrupt fence fails the agent write closed.
    pub corrupt: usize,
}

/// Serialize a writer row for `SESSION_WRITERS`.
pub fn encode_writer_row(row: &SessionWriterRow) -> anyhow::Result<Vec<u8>> {
    serde_json::to_vec(row).map_err(Into::into)
}

/// Decode a `SESSION_WRITERS` value. Missing fields default, so rows written
/// by an older build stay readable.
pub fn decode_writer_row(bytes: &[u8]) -> anyhow::Result<SessionWriterRow> {
    serde_json::from_slice(bytes).map_err(Into::into)
}
