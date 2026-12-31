//! Contract for the session writer fence: boot epochs, `writer()` packaging,
//! the zero-writer reading of rows written before `SESSION_WRITERS`, the three
//! conditional session APIs (`upsert_session_if_current`,
//! `soft_delete_session_if_current`, `soft_delete_session_by_user`), and their
//! batch/offline counterparts (`upsert_sessions_batch_if_current`,
//! `mark_sessions_offline_if_current`,
//! `mark_device_sessions_offline_if_current`).

use pir_phone_server::protocol::{ModelDescriptor, SessionDescriptor, SessionRow};
use pir_phone_server::store::{
    decode_writer_row, encode_writer_row, SessionDeleteOutcome, SessionDiscardReason,
    SessionTombstone, SessionWriteOutcome, SessionWriter, SessionWriterRow, Store, TombstoneReason,
};
use redb::ReadableTable;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "pir-phone-generations-{tag}-{}",
        uuid::Uuid::new_v4()
    ))
}

#[test]
fn writer_epoch_advances_across_reopen() -> anyhow::Result<()> {
    let dir = temp_dir("epoch");

    let first = Store::open(&dir)?;
    let first_epoch = first.writer_epoch();
    assert!(first_epoch > 0, "the first open takes a nonzero epoch");

    let writer = first.writer(7);
    assert_eq!(
        writer,
        SessionWriter {
            writer_epoch: first_epoch,
            connection_id: 7,
        }
    );

    // No `SESSION_WRITERS` row: a pre-fencing session reads as the zero
    // writer, so the next conditional write adopts it.
    let missing = first.session_writer_row("phone:session-a")?;
    assert_eq!(missing, SessionWriterRow::default());
    assert_eq!(missing.generation, 0);
    assert!(missing.tombstone.is_none());
    assert_eq!(
        missing.writer(),
        SessionWriter {
            writer_epoch: 0,
            connection_id: 0,
        }
    );
    drop(first);

    // Every reopen takes a strictly larger epoch in the same data directory.
    let second = Store::open(&dir)?;
    let second_epoch = second.writer_epoch();
    assert!(
        second_epoch > first_epoch,
        "reopen must bump the epoch: {second_epoch} vs {first_epoch}"
    );
    drop(second);

    let third = Store::open(&dir)?;
    assert!(
        third.writer_epoch() > second_epoch,
        "each open takes a fresh epoch"
    );
    drop(third);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn writer_row_json_roundtrip_and_defaults() -> anyhow::Result<()> {
    let row = SessionWriterRow {
        writer_epoch: 4,
        connection_id: 9,
        generation: 3,
        tombstone: Some(SessionTombstone {
            reason: TombstoneReason::AgentRemoved,
            at_generation: 3,
            writer_epoch: 4,
            connection_id: 9,
            deleted_at_ms: 1_700_000_000_000,
        }),
    };
    let bytes = encode_writer_row(&row)?;
    assert_eq!(decode_writer_row(&bytes)?, row);
    // Persisted reason names are part of the on-disk format.
    let json = String::from_utf8(bytes)?;
    assert!(
        json.contains("\"AgentRemoved\""),
        "unexpected tombstone encoding: {json}"
    );

    // Fields added after a row was written default instead of failing to
    // decode; unknown/missing tombstone means "not deleted".
    let minimal: SessionWriterRow = decode_writer_row(br#"{"writerEpoch":2}"#)?;
    assert_eq!(
        minimal,
        SessionWriterRow {
            writer_epoch: 2,
            ..SessionWriterRow::default()
        }
    );
    assert_eq!(minimal.tombstone_reason(), None);

    let full: SessionWriterRow = decode_writer_row(
        br#"{"writerEpoch":5,"connectionId":11,"generation":2,
             "tombstone":{"reason":"UserDeleted","atGeneration":2,
                          "writerEpoch":5,"connectionId":11,"deletedAtMs":17}}"#,
    )?;
    assert_eq!(
        full.writer(),
        SessionWriter {
            writer_epoch: 5,
            connection_id: 11
        }
    );
    assert_eq!(full.generation, 2);
    assert_eq!(full.tombstone_reason(), Some(TombstoneReason::UserDeleted));

    Ok(())
}

// ---------------------------------------------------------------------------
// Conditional writes: `upsert_session_if_current`
// ---------------------------------------------------------------------------

fn descriptor(id: &str) -> SessionDescriptor {
    SessionDescriptor {
        id: id.to_owned(),
        ..SessionDescriptor::default()
    }
}

fn labeled(id: &str, label: &str) -> SessionDescriptor {
    SessionDescriptor {
        label: Some(label.to_owned()),
        ..descriptor(id)
    }
}

fn catalog_id(device_id: &str, local_id: &str) -> String {
    format!("{device_id}:{local_id}")
}

fn expect_written(outcome: SessionWriteOutcome) -> (SessionRow, SessionWriterRow, bool) {
    match outcome {
        SessionWriteOutcome::Written {
            row,
            writer,
            revived,
        } => (*row, writer, revived),
        other => panic!("expected a written row, got {other:?}"),
    }
}

fn expect_discard(outcome: SessionWriteOutcome) -> SessionDiscardReason {
    match outcome {
        SessionWriteOutcome::Discarded(reason) => reason,
        other => panic!("expected a discarded write, got {other:?}"),
    }
}

fn expect_deleted(outcome: SessionDeleteOutcome) -> (SessionRow, SessionWriterRow) {
    match outcome {
        SessionDeleteOutcome::Deleted { row, writer } => (*row, writer),
        other => panic!("expected a deleted row, got {other:?}"),
    }
}

fn live_session_ids(store: &Store, user_id: &str) -> anyhow::Result<Vec<String>> {
    Ok(store
        .list_sessions(user_id, 0, 100, None, None)?
        .into_iter()
        .map(|row| row.id)
        .collect())
}

#[test]
fn stale_upsert_is_discarded_and_newer_writer_lands() -> anyhow::Result<()> {
    let dir = temp_dir("stale-upsert");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "s1");
    let older = store.writer(1);
    let newer = store.writer(2);

    let initial = SessionDescriptor {
        session_id: Some("native-s1".to_owned()),
        model: Some(ModelDescriptor {
            provider: "provider".to_owned(),
            id: "model".to_owned(),
            name: Some("Model".to_owned()),
        }),
        ..labeled("s1", "initial")
    };
    let (first_row, first_fence, revived) =
        expect_written(store.upsert_session_if_current("user", "device", older, &initial, true)?);
    assert!(!revived);
    assert_eq!(first_fence.writer(), older);
    assert_eq!(first_fence.tombstone, None);

    let (row, fence, revived) = expect_written(store.upsert_session_if_current(
        "user",
        "device",
        newer,
        &labeled("s1", "new"),
        false,
    )?);
    assert!(!revived);
    assert_eq!(row.label.as_deref(), Some("new"));
    assert!(!row.online);
    // Merge semantics are unchanged: fields the descriptor omitted survive.
    assert_eq!(row.session_id.as_deref(), Some("native-s1"));
    assert_eq!(row.model_provider.as_deref(), Some("provider"));
    assert_eq!(row.model_id.as_deref(), Some("model"));
    assert_eq!(row.model_name.as_deref(), Some("Model"));
    assert_eq!(row.created_at, first_row.created_at);
    assert_eq!(fence.writer(), newer);
    assert!(fence.generation > first_fence.generation);
    assert_eq!(fence.tombstone, None);

    let outcome =
        store.upsert_session_if_current("user", "device", older, &labeled("s1", "stale"), true)?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::StaleWriter);

    let stored = store.get_session("user", &id)?.expect("row remains");
    assert_eq!(stored.label.as_deref(), Some("new"));
    assert!(!stored.online);
    assert_eq!(stored.session_id.as_deref(), Some("native-s1"));
    assert_eq!(store.session_writer_row(&id)?, fence);
    assert_eq!(live_session_ids(&store, "user")?, vec![id.clone()]);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn agent_removed_revived_only_by_writer_at_least_as_new() -> anyhow::Result<()> {
    let dir = temp_dir("revive-fence");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "s1");
    let first = store.writer(1);
    let second = store.writer(2);

    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        first,
        &labeled("s1", "first"),
        true,
    )?);
    expect_deleted(store.soft_delete_session_if_current("user", first, &id)?);
    assert!(store.get_session("user", &id)?.is_none());
    assert_eq!(
        store.session_writer_row(&id)?.tombstone_reason(),
        Some(TombstoneReason::AgentRemoved)
    );

    // An older connection under the same boot epoch cannot revive the row.
    let stale = SessionWriter {
        writer_epoch: first.writer_epoch,
        connection_id: 0,
    };
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        stale,
        &labeled("s1", "stale-revive"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::StaleWriter);
    assert!(store.get_session("user", &id)?.is_none());
    assert_eq!(
        store.session_writer_row(&id)?.tombstone_reason(),
        Some(TombstoneReason::AgentRemoved)
    );

    // A newer writer revives it and clears the tombstone.
    let (row, fence, revived) = expect_written(store.upsert_session_if_current(
        "user",
        "device",
        second,
        &labeled("s1", "revived"),
        true,
    )?);
    assert!(revived);
    assert!(row.deleted_at.is_none());
    assert_eq!(row.label.as_deref(), Some("revived"));
    assert_eq!(fence.tombstone, None);
    let stored = store.get_session("user", &id)?.expect("revived row");
    assert_eq!(stored.label.as_deref(), Some("revived"));

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Conditional deletes: agent (`if_current`) and user (sticky)
// ---------------------------------------------------------------------------

#[test]
fn agent_delete_fences_stale_writers() -> anyhow::Result<()> {
    let dir = temp_dir("agent-delete");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "s1");
    let stale = store.writer(1);
    let current = store.writer(2);

    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        current,
        &labeled("s1", "live"),
        true,
    )?);

    let outcome = store.soft_delete_session_if_current("user", stale, &id)?;
    assert!(matches!(
        outcome,
        SessionDeleteOutcome::Discarded(SessionDiscardReason::StaleWriter)
    ));
    let alive = store.get_session("user", &id)?.expect("row survives");
    assert!(alive.deleted_at.is_none());
    assert!(alive.online);

    let (row, fence) = expect_deleted(store.soft_delete_session_if_current("user", current, &id)?);
    assert!(row.deleted_at.is_some());
    assert!(!row.online);
    assert_eq!(fence.writer(), current);
    assert_eq!(
        fence.tombstone_reason(),
        Some(TombstoneReason::AgentRemoved)
    );
    assert!(store.get_session("user", &id)?.is_none());

    // The tombstone makes a second (even newer) agent delete a no-op.
    let newer = store.writer(3);
    assert!(matches!(
        store.soft_delete_session_if_current("user", newer, &id)?,
        SessionDeleteOutcome::AlreadyDeleted
    ));
    assert_eq!(store.session_writer_row(&id)?, fence);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn same_writer_revives_its_own_agent_remove() -> anyhow::Result<()> {
    let dir = temp_dir("same-writer-revive");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "s1");
    let writer = store.writer(1);

    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("s1", "before"),
        true,
    )?);
    expect_deleted(store.soft_delete_session_if_current("user", writer, &id)?);
    assert!(store.get_session("user", &id)?.is_none());

    // Same rule as the in-memory registry: a remove followed by an upsert on
    // the same connection brings the row back.
    let (row, fence, revived) = expect_written(store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("s1", "after"),
        true,
    )?);
    assert!(revived);
    assert_eq!(row.label.as_deref(), Some("after"));
    assert!(row.deleted_at.is_none());
    assert_eq!(fence.tombstone, None);
    let stored = store.get_session("user", &id)?.expect("revived row");
    assert_eq!(stored.label.as_deref(), Some("after"));
    assert_eq!(live_session_ids(&store, "user")?, vec![id.clone()]);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn user_delete_is_sticky_for_newer_writers() -> anyhow::Result<()> {
    let dir = temp_dir("user-delete");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "s1");
    let first = store.writer(1);
    let higher = store.writer(9);

    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        first,
        &labeled("s1", "live"),
        true,
    )?);
    let (row, fence) = expect_deleted(store.soft_delete_session_by_user("user", &id)?);
    assert!(row.deleted_at.is_some());
    assert_eq!(fence.tombstone_reason(), Some(TombstoneReason::UserDeleted));
    assert!(store.get_session("user", &id)?.is_none());

    // Sticky: no comparison happens, a much newer writer is still discarded.
    let outcome =
        store.upsert_session_if_current("user", "device", higher, &labeled("s1", "newer"), true)?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::Deleted);
    assert!(store.get_session("user", &id)?.is_none());
    assert_eq!(store.session_writer_row(&id)?, fence);

    // Both delete paths are idempotent against a UserDeleted tombstone.
    assert!(matches!(
        store.soft_delete_session_by_user("user", &id)?,
        SessionDeleteOutcome::AlreadyDeleted
    ));
    assert!(matches!(
        store.soft_delete_session_if_current("user", higher, &id)?,
        SessionDeleteOutcome::AlreadyDeleted
    ));
    assert!(live_session_ids(&store, "user")?.is_empty());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn legacy_deleted_rows_stay_deleted() -> anyhow::Result<()> {
    let dir = temp_dir("legacy-deleted");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "legacy");

    store.upsert_session("user", "device", &labeled("legacy", "legacy"), true)?;
    assert_eq!(store.session_writer_row(&id)?, SessionWriterRow::default());
    assert!(store.soft_delete_session("user", &id)?);
    // The old, unconditional delete leaves no fence behind.
    assert_eq!(store.session_writer_row(&id)?, SessionWriterRow::default());

    // The first conditional upsert adopts the row as LegacyDeleted and drops
    // the incoming write instead of resurrecting it.
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        store.writer(5),
        &labeled("legacy", "revive"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::Deleted);
    assert!(store.get_session("user", &id)?.is_none());
    let fence = store.session_writer_row(&id)?;
    assert_eq!(
        fence.tombstone_reason(),
        Some(TombstoneReason::LegacyDeleted)
    );
    assert_eq!(
        fence.writer(),
        SessionWriter {
            writer_epoch: 0,
            connection_id: 0,
        }
    );
    assert!(fence.generation >= 1);

    // Even a much newer writer cannot revive it.
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        store.writer(6),
        &labeled("legacy", "revive-again"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::Deleted);
    assert!(store.get_session("user", &id)?.is_none());
    assert!(matches!(
        store.soft_delete_session_if_current("user", store.writer(6), &id)?,
        SessionDeleteOutcome::AlreadyDeleted
    ));

    // Only the user can still move it, by upgrading it to UserDeleted.
    let (_, fence) = expect_deleted(store.soft_delete_session_by_user("user", &id)?);
    assert_eq!(fence.tombstone_reason(), Some(TombstoneReason::UserDeleted));
    assert!(store.get_session("user", &id)?.is_none());
    assert!(live_session_ids(&store, "user")?.is_empty());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A fenced row soft-deleted by the LEGACY force API has `deleted_at` but no
/// tombstone. The conditional upsert must treat `deleted_at` as authoritative
/// even though a fence row exists (otherwise it returns `Written`, rewrites
/// the row and bumps the catalog for a deleted session).
#[test]
fn fenced_row_deleted_by_legacy_api_is_not_resurrected() -> anyhow::Result<()> {
    let dir = temp_dir("fenced-legacy-delete");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "mixed");
    let writer = store.writer(1);

    store.upsert_session("user", "device", &labeled("mixed", "initial"), true)?;
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("mixed", "fenced"),
        true,
    )?;
    assert!(matches!(outcome, SessionWriteOutcome::Written { .. }));
    let fenced = store.session_writer_row(&id)?;
    assert!(fenced.tombstone.is_none());
    assert_eq!(fenced.writer(), writer);
    assert!(fenced.generation >= 1);

    // The legacy unconditional delete runs after the fenced write: it sets
    // `deleted_at` but cannot update the fence row.
    assert!(store.soft_delete_session("user", &id)?);
    let fence = store.session_writer_row(&id)?;
    assert_eq!(fence, fenced, "the legacy delete must not touch the fence");
    assert_eq!(fence.writer(), writer);
    assert!(fence.generation >= 1);
    assert!(fence.tombstone.is_none());
    assert!(store.get_session("user", &id)?.is_none());

    // A newer conditional writer must adopt the legacy tombstone and drop.
    let newer = store.writer(2);
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        newer,
        &labeled("mixed", "revive"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::Deleted);
    assert!(store.get_session("user", &id)?.is_none());
    let fence = store.session_writer_row(&id)?;
    assert_eq!(
        fence.tombstone_reason(),
        Some(TombstoneReason::LegacyDeleted)
    );
    assert_eq!(fence.writer(), writer, "adoption keeps the stored writer");
    assert_ne!(fence.writer(), newer);
    assert!(
        fence.generation > fenced.generation,
        "adoption bumps the generation: {} -> {}",
        fenced.generation,
        fence.generation
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Index bookkeeping and corruption
// ---------------------------------------------------------------------------

const RAW_SESSIONS: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("sessions");
const RAW_SESSION_WRITERS: redb::TableDefinition<&str, &[u8]> =
    redb::TableDefinition::new("session_writers");
const RAW_SESSIONS_BY_USER: redb::TableDefinition<&str, &str> =
    redb::TableDefinition::new("sessions_by_user");
const RAW_SESSIONS_BY_USER_UPDATED: redb::TableDefinition<&str, &str> =
    redb::TableDefinition::new("sessions_by_user_updated");
const RAW_SESSIONS_BY_DEVICE: redb::TableDefinition<&str, &str> =
    redb::TableDefinition::new("sessions_by_device");

/// Inject one catalog row plus its three index keys and writer fence, the way
/// a pre-fencing build left data behind. The row's `updated_at` is a fixed old
/// timestamp so an index key that is not removed on delete shows up as a
/// duplicate id in `list_sessions` after a revive (no wall clock involved).
fn write_raw_indexed_session(
    dir: &std::path::Path,
    row: &SessionRow,
    fence: &SessionWriterRow,
) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    let row_bytes = serde_json::to_vec(row)?;
    let fence_bytes = encode_writer_row(fence)?;
    {
        let mut sessions = txn.open_table(RAW_SESSIONS)?;
        sessions.insert(row.id.as_str(), row_bytes.as_slice())?;
    }
    {
        let mut by_user = txn.open_table(RAW_SESSIONS_BY_USER)?;
        let key = format!("{}\0{}", row.user_id, row.id);
        by_user.insert(key.as_str(), row.id.as_str())?;
    }
    {
        let mut by_updated = txn.open_table(RAW_SESSIONS_BY_USER_UPDATED)?;
        let key = format!("{}\0{:020}\0{}", row.user_id, row.updated_at, row.id);
        by_updated.insert(key.as_str(), row.id.as_str())?;
    }
    {
        let mut by_device = txn.open_table(RAW_SESSIONS_BY_DEVICE)?;
        let key = format!("{}\0{}", row.device_id, row.id);
        by_device.insert(key.as_str(), row.id.as_str())?;
    }
    {
        let mut writers = txn.open_table(RAW_SESSION_WRITERS)?;
        writers.insert(row.id.as_str(), fence_bytes.as_slice())?;
    }
    txn.commit()?;
    Ok(())
}

fn indexed_session_row(id: &str) -> SessionRow {
    SessionRow {
        id: id.to_owned(),
        user_id: "user".to_owned(),
        device_id: "device".to_owned(),
        local_id: "indexed".to_owned(),
        session_id: None,
        has_pending_ui_request: None,
        last_activity_at: None,
        label: Some("seed".to_owned()),
        kind: "parent".to_owned(),
        cwd: None,
        model_provider: None,
        model_id: None,
        model_name: None,
        thinking_level: None,
        is_streaming: false,
        is_compacting: false,
        message_count: 0,
        last_error: None,
        online: true,
        created_at: 900,
        updated_at: 1_000,
        last_seen_at: Some(900),
        deleted_at: None,
    }
}

fn write_corrupt_rows(
    dir: &std::path::Path,
    session_id: &str,
    session_bytes: &[u8],
    writer_session_id: &str,
    writer_bytes: &[u8],
) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut sessions = txn.open_table(RAW_SESSIONS)?;
        sessions.insert(session_id, session_bytes)?;
    }
    {
        let mut writers = txn.open_table(RAW_SESSION_WRITERS)?;
        writers.insert(writer_session_id, writer_bytes)?;
    }
    txn.commit()?;
    Ok(())
}

/// Overwrite only the writer fence of an existing session with undecodable
/// bytes, keeping the catalog row valid: the agent write paths must fail
/// closed on it instead of adopting a bogus writer.
fn corrupt_writer_row(dir: &std::path::Path, session_id: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut writers = txn.open_table(RAW_SESSION_WRITERS)?;
        writers.insert(session_id, bytes)?;
    }
    txn.commit()?;
    Ok(())
}

/// Raw-write one undecodable `SESSIONS` value together with the user and
/// updated-at index keys a previous build would have left behind, so
/// `list_sessions` reaches it on both the unfiltered (`BY_USER_UPDATED`) and
/// filtered (`BY_USER`) scan paths.
fn write_raw_bad_indexed_session(
    dir: &std::path::Path,
    user_id: &str,
    session_id: &str,
    bytes: &[u8],
    updated_at: i64,
) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut sessions = txn.open_table(RAW_SESSIONS)?;
        sessions.insert(session_id, bytes)?;
    }
    {
        let mut by_user = txn.open_table(RAW_SESSIONS_BY_USER)?;
        let key = format!("{user_id}\0{session_id}");
        by_user.insert(key.as_str(), session_id)?;
    }
    {
        let mut by_updated = txn.open_table(RAW_SESSIONS_BY_USER_UPDATED)?;
        let key = format!("{user_id}\0{updated_at:020}\0{session_id}");
        by_updated.insert(key.as_str(), session_id)?;
    }
    txn.commit()?;
    Ok(())
}

/// Raw-write one `SESSIONS` value, optionally together with its
/// `SESSIONS_BY_DEVICE` index key. The device cleanup enumerates ids through
/// that index, so a bad row only reaches it when both are injected.
fn write_raw_session_row(
    dir: &std::path::Path,
    session_id: &str,
    bytes: &[u8],
    device_id: Option<&str>,
) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut sessions = txn.open_table(RAW_SESSIONS)?;
        sessions.insert(session_id, bytes)?;
    }
    if let Some(device_id) = device_id {
        let mut by_device = txn.open_table(RAW_SESSIONS_BY_DEVICE)?;
        let key = format!("{device_id}\0{session_id}");
        by_device.insert(key.as_str(), session_id)?;
    }
    txn.commit()?;
    Ok(())
}

/// Drop every `SESSIONS_BY_USER_UPDATED` key so the next `Store::open` takes
/// the rebuild path.
fn clear_updated_index(dir: &std::path::Path) -> anyhow::Result<()> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let txn = db.begin_write()?;
    {
        let mut index = txn.open_table(RAW_SESSIONS_BY_USER_UPDATED)?;
        let mut keys = Vec::new();
        for item in index.iter()? {
            let (key, _) = item?;
            keys.push(key.value().to_owned());
        }
        for key in keys {
            index.remove(key.as_str())?;
        }
    }
    txn.commit()?;
    Ok(())
}

/// Raw view of the tables the unconditional device cleanup must never touch:
/// the updated-at index keys and the writer fences.
#[derive(Debug, PartialEq, Eq)]
struct RawOfflineSnapshot {
    updated_keys: Vec<String>,
    fences: Vec<(String, Vec<u8>)>,
}

fn raw_offline_snapshot(dir: &std::path::Path) -> anyhow::Result<RawOfflineSnapshot> {
    let db = redb::Database::create(dir.join("phone.redb"))?;
    let read = db.begin_read()?;
    let mut updated_keys = Vec::new();
    {
        let index = read.open_table(RAW_SESSIONS_BY_USER_UPDATED)?;
        for item in index.iter()? {
            let (key, _) = item?;
            updated_keys.push(key.value().to_owned());
        }
    }
    let mut fences = Vec::new();
    {
        let writers = read.open_table(RAW_SESSION_WRITERS)?;
        for item in writers.iter()? {
            let (key, value) = item?;
            fences.push((key.value().to_owned(), value.value().to_vec()));
        }
    }
    Ok(RawOfflineSnapshot {
        updated_keys,
        fences,
    })
}

#[test]
fn index_has_no_duplicates_after_stale_write_and_delete() -> anyhow::Result<()> {
    let dir = temp_dir("index-duplicates");
    let first_epoch = {
        let store = Store::open(&dir)?;
        store.writer_epoch()
    };

    let id = catalog_id("device", "indexed");
    write_raw_indexed_session(
        &dir,
        &indexed_session_row(&id),
        &SessionWriterRow {
            writer_epoch: first_epoch,
            connection_id: 1,
            generation: 1,
            tombstone: None,
        },
    )?;

    let store = Store::open(&dir)?;
    let current = SessionWriter {
        writer_epoch: store.writer_epoch(),
        connection_id: 2,
    };
    assert_eq!(live_session_ids(&store, "user")?, vec![id.clone()]);

    // The delete must drop the index key at the row's OLD updated_at (1000).
    expect_deleted(store.soft_delete_session_if_current("user", current, &id)?);
    assert!(live_session_ids(&store, "user")?.is_empty());

    // A revive inserts a key at the current `updated_at`. Had the delete left
    // the old key behind, this row would be listed twice.
    let (_, _, revived) = expect_written(store.upsert_session_if_current(
        "user",
        "device",
        current,
        &labeled("indexed", "revived"),
        true,
    )?);
    assert!(revived);
    let listed = store.list_sessions("user", 0, 100, None, None)?;
    assert_eq!(listed.len(), 1, "duplicate index keys: {listed:?}");
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].label.as_deref(), Some("revived"));

    // A stale write after the revive changes nothing and adds no index key.
    let stale = SessionWriter {
        writer_epoch: first_epoch,
        connection_id: 1,
    };
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        stale,
        &labeled("indexed", "stale"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::StaleWriter);
    let listed = store.list_sessions("user", 0, 100, None, None)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label.as_deref(), Some("revived"));

    expect_deleted(store.soft_delete_session_by_user("user", &id)?);
    assert!(live_session_ids(&store, "user")?.is_empty());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn corrupt_rows_and_writers_fail_closed() -> anyhow::Result<()> {
    let dir = temp_dir("corrupt");
    {
        let store = Store::open(&dir)?;
        let writer = store.writer(1);
        // Seed one healthy row that stays untouched and one row whose writer
        // fence is corrupted after this block. Both go through the fenced
        // upsert so the updated index is populated, though `Store::open` no
        // longer needs that: `rebuild_session_updated_index` skips
        // undecodable SESSIONS rows instead of aborting the open.
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("seed", "seed"),
            true,
        )?);
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("writer-bad", "ok"),
            true,
        )?);
    }

    // A bincode length prefix of 2 followed by invalid UTF-8: both the bincode
    // and the legacy-JSON decode paths must reject it.
    let bad_session: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";
    let bad_writer: &[u8] = b"{not a writer row";
    write_corrupt_rows(
        &dir,
        "device:bad",
        bad_session,
        "device:writer-bad",
        bad_writer,
    )?;

    let store = Store::open(&dir)?;
    let writer = store.writer(9);

    // Corrupt SESSIONS rows are never overwritten by any write path.
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("bad", "overwrite"),
        true,
    )?;
    assert_eq!(
        expect_discard(outcome),
        SessionDiscardReason::CorruptSession
    );
    assert!(matches!(
        store.soft_delete_session_if_current("user", writer, "device:bad")?,
        SessionDeleteOutcome::Discarded(SessionDiscardReason::CorruptSession)
    ));
    assert!(matches!(
        store.soft_delete_session_by_user("user", "device:bad")?,
        SessionDeleteOutcome::Discarded(SessionDiscardReason::CorruptSession)
    ));
    assert_eq!(
        store.session_writer_row("device:bad")?,
        SessionWriterRow::default(),
        "a discarded conditional write must not touch the fence"
    );

    // A corrupt fence fails agent writes closed ...
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("writer-bad", "changed"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::CorruptWriter);
    assert!(matches!(
        store.soft_delete_session_if_current("user", writer, "device:writer-bad")?,
        SessionDeleteOutcome::Discarded(SessionDiscardReason::CorruptWriter)
    ));
    let unchanged = store
        .get_session("user", "device:writer-bad")?
        .expect("row survives a failed agent write");
    assert_eq!(unchanged.label.as_deref(), Some("ok"));
    assert!(unchanged.deleted_at.is_none());

    // ... while a user delete repairs the fence into a sticky tombstone.
    let (row, fence) =
        expect_deleted(store.soft_delete_session_by_user("user", "device:writer-bad")?);
    assert!(row.deleted_at.is_some());
    assert_eq!(fence.tombstone_reason(), Some(TombstoneReason::UserDeleted));
    assert!(store.get_session("user", "device:writer-bad")?.is_none());
    let outcome = store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("writer-bad", "revive"),
        true,
    )?;
    assert_eq!(expect_discard(outcome), SessionDiscardReason::Deleted);
    assert!(matches!(
        store.soft_delete_session_by_user("user", "device:writer-bad")?,
        SessionDeleteOutcome::AlreadyDeleted
    ));

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A database created before the updated-at index existed (or one whose
/// rebuild was interrupted) takes the rebuild path on `Store::open`. One
/// undecodable `SESSIONS` row must not abort the open: it is skipped, the
/// healthy rows are indexed, and they remain listable.
#[test]
fn rebuild_updated_index_skips_corrupt_rows_instead_of_failing_open() -> anyhow::Result<()> {
    let dir = temp_dir("rebuild-skips-corrupt");
    let healthy = catalog_id("device", "healthy");
    {
        let store = Store::open(&dir)?;
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            store.writer(1),
            &labeled("healthy", "healthy"),
            true,
        )?);
    }
    // Simulate the pre-index state: empty updated index plus one undecodable
    // SESSIONS row next to the healthy one.
    clear_updated_index(&dir)?;
    let bad_session: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";
    write_raw_session_row(&dir, "device:bad", bad_session, None)?;

    let store = Store::open(&dir)?;
    assert_eq!(live_session_ids(&store, "user")?, vec![healthy.clone()]);
    let listed = store.list_sessions("user", 0, 100, None, None)?;
    assert_eq!(listed.len(), 1, "the corrupt row stays out of the catalog");
    assert_eq!(listed[0].id, healthy);
    assert_eq!(listed[0].label.as_deref(), Some("healthy"));
    // The undecodable row is still present and still fails closed when
    // addressed directly (it was skipped, not repaired or removed).
    assert!(store.get_session("user", "device:bad").is_err());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Audit P2 regression: one undecodable `SESSIONS` row used to `?` out of
/// `list_sessions`, blanking the whole catalog (and turning every HTTP
/// catalog request into a 500). Bad rows are now warned about and skipped
/// while the healthy rows keep the same ordering/pagination/filter semantics.
#[test]
fn list_sessions_skips_corrupt_rows_instead_of_failing_the_catalog() -> anyhow::Result<()> {
    let dir = temp_dir("list-skips-corrupt");
    let healthy = catalog_id("device", "healthy");
    {
        let store = Store::open(&dir)?;
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            store.writer(1),
            &labeled("healthy", "healthy"),
            true,
        )?);
    }
    // The bad row sorts above the healthy one in the updated index, so a
    // failing decode would poison the very first page.
    let bad_session: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";
    write_raw_bad_indexed_session(&dir, "user", "device:bad", bad_session, i64::MAX)?;

    let store = Store::open(&dir)?;

    // Unfiltered path: walks `SESSIONS_BY_USER_UPDATED` in reverse order.
    // The bad row is visited first and must not consume the page slot.
    let listed = store.list_sessions("user", 0, 1, None, None)?;
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec![healthy.as_str()],
        "the healthy row must still be listed: {listed:?}"
    );
    assert!(
        store.list_sessions("user", 1, 1, None, None)?.is_empty(),
        "the skipped row must not shift pagination"
    );

    // Filtered path: walks `SESSIONS_BY_USER` and decodes every row.
    let filtered = store.list_sessions("user", 0, 100, Some("healthy"), None)?;
    assert_eq!(filtered.len(), 1, "{filtered:?}");
    assert_eq!(filtered[0].id, healthy);

    // Device filtering uses the same per-row decode path.
    let by_device = store.list_sessions("user", 0, 100, None, Some("device"))?;
    assert_eq!(by_device.len(), 1, "{by_device:?}");
    assert_eq!(by_device[0].id, healthy);

    // The corrupt row was skipped, not repaired or removed.
    assert!(store.get_session("user", "device:bad").is_err());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Batch upserts: `upsert_sessions_batch_if_current`
// ---------------------------------------------------------------------------

#[test]
fn batch_upsert_keeps_going_past_stale_deleted_and_corrupt_rows() -> anyhow::Result<()> {
    let dir = temp_dir("batch-mixed");
    let keep = catalog_id("device", "keep");
    let removed = catalog_id("device", "removed");
    let user_deleted = catalog_id("device", "user-deleted");
    let corrupt = catalog_id("device", "corrupt");
    let writer_bad = catalog_id("device", "writer-bad");
    let fresh = catalog_id("device", "fresh");
    let fresh_stale = catalog_id("device", "fresh-stale");

    let stale_writer;
    {
        let store = Store::open(&dir)?;
        let writer = store.writer(1);
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("keep", "keep"),
            true,
        )?);
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("removed", "removed"),
            true,
        )?);
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("user-deleted", "user-deleted"),
            true,
        )?);
        expect_written(store.upsert_session_if_current(
            "user",
            "device",
            writer,
            &labeled("writer-bad", "writer-bad"),
            true,
        )?);
        expect_deleted(store.soft_delete_session_if_current("user", writer, &removed)?);
        expect_deleted(store.soft_delete_session_by_user("user", &user_deleted)?);
        stale_writer = writer;
    }

    // A bincode length prefix of 2 followed by invalid UTF-8: both the bincode
    // and the legacy-JSON decode paths must reject it. The injected writer row
    // for the same id decodes, so the failure is a corrupt catalog row.
    let bad_session: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";
    write_corrupt_rows(
        &dir,
        &corrupt,
        bad_session,
        &corrupt,
        &encode_writer_row(&SessionWriterRow::default())?,
    )?;
    // Keep the catalog row valid but make its fence undecodable: the batch must
    // fail that descriptor closed instead of adopting a bogus writer.
    corrupt_writer_row(&dir, &writer_bad, b"{not a writer row")?;

    let store = Store::open(&dir)?;
    let current = store.writer(2);
    let descriptors = vec![
        labeled("keep", "keep-2"),
        labeled("removed", "removed-2"),
        labeled("user-deleted", "user-deleted-2"),
        labeled("corrupt", "corrupt-2"),
        labeled("writer-bad", "writer-bad-2"),
        labeled("fresh", "fresh"),
    ];
    let report =
        store.upsert_sessions_batch_if_current("user", "device", current, &descriptors, true)?;
    assert_eq!(report.written, 3, "{report:?}");
    assert_eq!(report.revived, 1, "{report:?}");
    assert_eq!(report.discarded_stale, 0, "{report:?}");
    assert_eq!(report.discarded_deleted, 1, "{report:?}");
    assert_eq!(report.corrupt, 2, "{report:?}");

    let revived = store
        .get_session("user", &removed)?
        .expect("agent-removed row is revived");
    assert!(revived.deleted_at.is_none());
    assert_eq!(revived.label.as_deref(), Some("removed-2"));
    assert!(revived.online);
    assert_eq!(store.session_writer_row(&removed)?.tombstone_reason(), None);
    assert!(store.get_session("user", &user_deleted)?.is_none());
    assert_eq!(
        store.session_writer_row(&user_deleted)?.tombstone_reason(),
        Some(TombstoneReason::UserDeleted)
    );
    let writer_bad_row = store
        .get_session("user", &writer_bad)?
        .expect("a corrupt fence fails the write, not the row");
    assert_eq!(writer_bad_row.label.as_deref(), Some("writer-bad"));

    let mut live = live_session_ids(&store, "user")?;
    live.sort();
    let mut expected = vec![
        keep.clone(),
        removed.clone(),
        writer_bad.clone(),
        fresh.clone(),
    ];
    expected.sort();
    assert_eq!(
        live, expected,
        "deleted/corrupt rows stay out of the catalog"
    );

    // A stale writer batch keeps processing: each later descriptor is still
    // judged on its own, and a brand-new id still lands (its stored fence is
    // the zero writer, which any boot epoch outranks).
    let stale_descriptors = vec![
        labeled("keep", "stale-keep"),
        labeled("removed", "stale-removed"),
        labeled("user-deleted", "stale-user-deleted"),
        labeled("corrupt", "stale-corrupt"),
        labeled("writer-bad", "stale-writer-bad"),
        labeled("fresh-stale", "fresh-stale"),
    ];
    let report = store.upsert_sessions_batch_if_current(
        "user",
        "device",
        stale_writer,
        &stale_descriptors,
        true,
    )?;
    assert_eq!(report.written, 1, "{report:?}");
    assert_eq!(report.revived, 0, "{report:?}");
    assert_eq!(report.discarded_stale, 2, "{report:?}");
    assert_eq!(report.discarded_deleted, 1, "{report:?}");
    assert_eq!(report.corrupt, 2, "{report:?}");

    let kept = store.get_session("user", &keep)?.expect("row remains");
    assert_eq!(kept.label.as_deref(), Some("keep-2"));
    let still_revived = store.get_session("user", &removed)?.expect("row remains");
    assert_eq!(still_revived.label.as_deref(), Some("removed-2"));
    assert_eq!(store.session_writer_row(&keep)?.writer(), current);
    assert_eq!(store.session_writer_row(&removed)?.writer(), current);
    assert!(store.get_session("user", &fresh_stale)?.is_some());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A fenced row later soft-deleted through the LEGACY force API keeps its
/// fence row (the old delete cannot update it). The batch upsert must adopt
/// the stored `deleted_at` as a `LegacyDeleted` tombstone in place: the
/// generation advances, but the stored writer (the fenced connection) must not
/// be replaced by the incoming batch writer, and nothing may be written.
#[test]
fn batch_upsert_adopts_legacy_delete_without_replacing_the_fence_writer() -> anyhow::Result<()> {
    let dir = temp_dir("batch-legacy-mixed");
    let store = Store::open(&dir)?;
    let id = catalog_id("device", "mixed");
    let writer = store.writer(1);
    let newer = store.writer(2);

    let (_, fenced, _) = expect_written(store.upsert_session_if_current(
        "user",
        "device",
        writer,
        &labeled("mixed", "fenced"),
        true,
    )?);
    assert_eq!(fenced.writer(), writer);
    assert_eq!(fenced.tombstone_reason(), None);

    // The legacy unconditional delete runs after the fenced write: it sets
    // `deleted_at` but leaves the fence row alone.
    assert!(store.soft_delete_session("user", &id)?);
    assert_eq!(store.session_writer_row(&id)?, fenced);

    let report = store.upsert_sessions_batch_if_current(
        "user",
        "device",
        newer,
        &[labeled("mixed", "revive")],
        true,
    )?;
    assert_eq!(report.written, 0, "{report:?}");
    assert_eq!(report.revived, 0, "{report:?}");
    assert_eq!(report.discarded_stale, 0, "{report:?}");
    assert_eq!(report.discarded_deleted, 1, "{report:?}");
    assert_eq!(report.corrupt, 0, "{report:?}");
    assert!(store.get_session("user", &id)?.is_none());

    let fence = store.session_writer_row(&id)?;
    assert_eq!(
        fence.tombstone_reason(),
        Some(TombstoneReason::LegacyDeleted)
    );
    assert_eq!(fence.writer(), writer, "adoption keeps the stored writer");
    assert_ne!(fence.writer(), newer);
    assert_eq!(
        fence.tombstone.map(|tombstone| tombstone.writer()),
        Some(writer),
        "the adopted tombstone is owned by the fenced writer"
    );
    assert!(
        fence.generation > fenced.generation,
        "adoption bumps the generation: {} -> {}",
        fenced.generation,
        fence.generation
    );

    // A later batch (its writer now outranks the fence) still drops the
    // descriptor and leaves the adopted fence byte-for-byte untouched.
    let report = store.upsert_sessions_batch_if_current(
        "user",
        "device",
        newer,
        &[labeled("mixed", "revive-again")],
        true,
    )?;
    assert_eq!(report.written, 0, "{report:?}");
    assert_eq!(report.discarded_deleted, 1, "{report:?}");
    assert_eq!(store.session_writer_row(&id)?, fence);
    assert!(store.get_session("user", &id)?.is_none());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn batch_upsert_rebuilds_the_updated_index_without_duplicates() -> anyhow::Result<()> {
    let dir = temp_dir("batch-index");
    let first_epoch = {
        let store = Store::open(&dir)?;
        store.writer_epoch()
    };
    let id = catalog_id("device", "indexed");
    write_raw_indexed_session(
        &dir,
        &indexed_session_row(&id),
        &SessionWriterRow {
            writer_epoch: first_epoch,
            connection_id: 1,
            generation: 1,
            tombstone: None,
        },
    )?;

    let store = Store::open(&dir)?;
    let current = store.writer(2);

    // The seeded row's updated index key sits at the fixed timestamp 1000; the
    // batch must remove it before inserting above the wall-clock read, so the
    // row is listed exactly once.
    let report = store.upsert_sessions_batch_if_current(
        "user",
        "device",
        current,
        &[labeled("indexed", "batch")],
        true,
    )?;
    assert_eq!(report.written, 1, "{report:?}");
    assert_eq!(report.revived, 0, "{report:?}");
    let listed = store.list_sessions("user", 0, 100, None, None)?;
    assert_eq!(listed.len(), 1, "duplicate index keys: {listed:?}");
    assert_eq!(listed[0].id, id);
    assert_eq!(listed[0].label.as_deref(), Some("batch"));
    // Old batch semantics survive: only `created_at` is carried over from the
    // stored row, the descriptor's empty fields are not merged.
    assert_eq!(listed[0].created_at, 900);

    // Reviving through the batch leaves exactly one index key too.
    expect_deleted(store.soft_delete_session_if_current("user", current, &id)?);
    let report = store.upsert_sessions_batch_if_current(
        "user",
        "device",
        current,
        &[labeled("indexed", "revived")],
        true,
    )?;
    assert_eq!(report.written, 1, "{report:?}");
    assert_eq!(report.revived, 1, "{report:?}");
    let listed = store.list_sessions("user", 0, 100, None, None)?;
    assert_eq!(listed.len(), 1, "duplicate index keys: {listed:?}");
    assert_eq!(listed[0].label.as_deref(), Some("revived"));
    assert!(listed[0].deleted_at.is_none());

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

// ---------------------------------------------------------------------------
// Conditional offline marks
// ---------------------------------------------------------------------------

#[test]
fn offline_mark_skips_stale_and_deleted_rows_but_claims_offline_ones() -> anyhow::Result<()> {
    let dir = temp_dir("offline-fence");
    let store = Store::open(&dir)?;
    let older = store.writer(1);
    let newer = store.writer(2);
    let online = catalog_id("device", "online");
    let already_offline = catalog_id("device", "already-offline");
    let deleted = catalog_id("device", "deleted");
    let missing = catalog_id("device", "missing");

    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        older,
        &labeled("online", "online"),
        true,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        older,
        &labeled("already-offline", "already"),
        false,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        older,
        &labeled("deleted", "deleted"),
        true,
    )?);
    let deleted_fence =
        expect_deleted(store.soft_delete_session_if_current("user", older, &deleted)?).1;
    let online_fence = store.session_writer_row(&online)?;
    let offline_fence = store.session_writer_row(&already_offline)?;

    let ids = vec![
        online.clone(),
        already_offline.clone(),
        deleted.clone(),
        missing.clone(),
    ];
    let report = store.mark_sessions_offline_if_current("user", older, &ids)?;
    assert_eq!(report.changed, 1, "{report:?}");
    assert_eq!(report.claimed, 1, "{report:?}");
    assert_eq!(report.skipped_stale, 0, "{report:?}");
    assert_eq!(report.skipped_deleted, 1, "{report:?}");
    assert_eq!(report.missing, 1, "{report:?}");
    assert_eq!(report.corrupt, 0, "{report:?}");

    assert!(
        !store
            .get_session("user", &online)?
            .expect("row remains")
            .online
    );
    let claimed = store.session_writer_row(&online)?;
    assert_eq!(claimed.writer(), older);
    assert_eq!(claimed.generation, online_fence.generation + 1);
    assert_eq!(claimed.tombstone, None);
    // Already offline still claims: the generation advances even though the
    // row's visible state does not change.
    assert!(
        !store
            .get_session("user", &already_offline)?
            .expect("row remains")
            .online
    );
    let reclaimed = store.session_writer_row(&already_offline)?;
    assert_eq!(reclaimed.writer(), older);
    assert_eq!(reclaimed.generation, offline_fence.generation + 1);
    // Tombstones hold: the deleted row and its fence are untouched.
    assert!(store.get_session("user", &deleted)?.is_none());
    assert_eq!(store.session_writer_row(&deleted)?, deleted_fence);

    // A newer connection re-upserts the row online; the old connection's
    // offline mark then loses and changes nothing.
    expect_written(store.upsert_session_if_current(
        "user",
        "device",
        newer,
        &labeled("online", "online-again"),
        true,
    )?);
    let newer_fence = store.session_writer_row(&online)?;
    assert_eq!(newer_fence.writer(), newer);
    let report =
        store.mark_sessions_offline_if_current("user", older, std::slice::from_ref(&online))?;
    assert_eq!(report.skipped_stale, 1, "{report:?}");
    assert_eq!(report.changed, 0, "{report:?}");
    assert_eq!(report.claimed, 0, "{report:?}");
    let row = store.get_session("user", &online)?.expect("row remains");
    assert!(row.online);
    assert_eq!(row.label.as_deref(), Some("online-again"));
    assert_eq!(store.session_writer_row(&online)?, newer_fence);

    // A newer writer still cannot touch a tombstoned row.
    let report =
        store.mark_sessions_offline_if_current("user", newer, std::slice::from_ref(&deleted))?;
    assert_eq!(report.skipped_deleted, 1, "{report:?}");
    assert_eq!(store.session_writer_row(&deleted)?, deleted_fence);

    // Another user's session id is not ours to mark offline.
    let report = store.mark_sessions_offline_if_current(
        "other-user",
        older,
        std::slice::from_ref(&online),
    )?;
    assert_eq!(report.missing, 1, "{report:?}");
    assert!(
        store
            .get_session("user", &online)?
            .expect("row remains")
            .online
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// `mark_device_sessions_offline` is the unconditional legacy device cleanup:
/// it reads and rewrites the SESSIONS rows inside one transaction and must not
/// touch the writer fences or the updated-at index. A `SESSIONS` row it cannot
/// decode aborts the whole transaction, so the healthy rows already rewritten
/// in that transaction keep their previous state.
#[test]
fn device_offline_mark_is_one_transaction_and_rolls_back_on_corrupt_row() -> anyhow::Result<()> {
    let dir = temp_dir("device-offline-transaction");
    let device = "phone";
    let first = catalog_id(device, "a-online");
    let second = catalog_id(device, "b-online");

    // Seed two online rows: both have a fence and an updated-at index key.
    let (fences_before, listed_before) = {
        let store = Store::open(&dir)?;
        let writer = store.writer(1);
        expect_written(store.upsert_session_if_current(
            "user",
            device,
            writer,
            &labeled("a-online", "first"),
            true,
        )?);
        expect_written(store.upsert_session_if_current(
            "user",
            device,
            writer,
            &labeled("b-online", "second"),
            true,
        )?);
        let fences = vec![
            store.session_writer_row(&first)?,
            store.session_writer_row(&second)?,
        ];
        let listed: Vec<(String, i64)> = store
            .list_sessions("user", 0, 100, None, None)?
            .into_iter()
            .map(|row| (row.id, row.updated_at))
            .collect();
        (fences, listed)
    };
    assert_eq!(listed_before.len(), 2);
    let raw_before = raw_offline_snapshot(&dir)?;
    assert_eq!(
        raw_before.updated_keys.len(),
        2,
        "two updated index keys seeded"
    );
    assert_eq!(raw_before.fences.len(), 2, "two fences seeded");

    let store = Store::open(&dir)?;
    store.mark_device_sessions_offline(device)?;
    for id in [&first, &second] {
        assert!(
            !store.get_session("user", id)?.expect("row remains").online,
            "{id} must be offline after the device cleanup"
        );
    }
    // Fences and updated-at index entries survive the mark untouched.
    assert_eq!(store.session_writer_row(&first)?, fences_before[0]);
    assert_eq!(store.session_writer_row(&second)?, fences_before[1]);
    let listed: Vec<(String, i64)> = store
        .list_sessions("user", 0, 100, None, None)?
        .into_iter()
        .map(|row| (row.id, row.updated_at))
        .collect();
    assert_eq!(
        listed, listed_before,
        "the cleanup must not move catalog order or timestamps"
    );

    // A second call changes nothing at all.
    store.mark_device_sessions_offline(device)?;
    for id in [&first, &second] {
        assert!(!store.get_session("user", id)?.expect("row remains").online);
    }
    assert_eq!(store.session_writer_row(&first)?, fences_before[0]);
    assert_eq!(store.session_writer_row(&second)?, fences_before[1]);
    drop(store);
    assert_eq!(
        raw_offline_snapshot(&dir)?,
        raw_before,
        "the cleanup must not rewrite fences or index keys"
    );

    // Inject one undecodable SESSIONS row behind the device index. The bad id
    // sorts last, so the cleanup rewrites the two healthy rows before it hits
    // the decode error; dropping the uncommitted transaction must roll those
    // writes back.
    let bad_session: &[u8] = b"\x02\x00\x00\x00\x00\x00\x00\x00\xff\xfe";
    write_raw_session_row(
        &dir,
        &catalog_id(device, "zzz-bad"),
        bad_session,
        Some(device),
    )?;

    let store = Store::open(&dir)?;
    let writer = store.writer(1);
    expect_written(store.upsert_session_if_current(
        "user",
        device,
        writer,
        &labeled("a-online", "first-again"),
        true,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        device,
        writer,
        &labeled("b-online", "second-again"),
        true,
    )?);
    let fences = [
        store.session_writer_row(&first)?,
        store.session_writer_row(&second)?,
    ];
    let rows_before = [
        store.get_session("user", &first)?.expect("row remains"),
        store.get_session("user", &second)?.expect("row remains"),
    ];
    assert!(rows_before.iter().all(|row| row.online));

    assert!(
        store.mark_device_sessions_offline(device).is_err(),
        "an undecodable SESSIONS row must fail the call"
    );
    for (id, before) in [(&first, &rows_before[0]), (&second, &rows_before[1])] {
        let after = store.get_session("user", id)?.expect("row remains");
        assert!(after.online, "{id}: the failed cleanup must roll back");
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.label, before.label);
    }
    assert_eq!(store.session_writer_row(&first)?, fences[0]);
    assert_eq!(store.session_writer_row(&second)?, fences[1]);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn device_cleanup_fences_out_the_old_connection() -> anyhow::Result<()> {
    let dir = temp_dir("device-cleanup");
    let store = Store::open(&dir)?;
    let older = store.writer(1);
    let newer = store.writer(2);
    let old_online = catalog_id("phone", "old-online");
    let new_online = catalog_id("phone", "new-online");
    let old_offline = catalog_id("phone", "old-offline");
    let other_device = catalog_id("tablet", "new-online");

    expect_written(store.upsert_session_if_current(
        "user",
        "phone",
        older,
        &labeled("old-online", "old-online"),
        true,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        "phone",
        newer,
        &labeled("new-online", "new-online"),
        true,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        "phone",
        older,
        &labeled("old-offline", "old-offline"),
        false,
    )?);
    expect_written(store.upsert_session_if_current(
        "user",
        "tablet",
        newer,
        &labeled("new-online", "tablet"),
        true,
    )?);
    let new_fence = store.session_writer_row(&new_online)?;
    let old_offline_fence = store.session_writer_row(&old_offline)?;

    let report = store.mark_device_sessions_offline_if_current("phone", older)?;
    assert_eq!(report.changed, 1, "{report:?}");
    assert_eq!(report.claimed, 1, "{report:?}");
    assert_eq!(report.skipped_stale, 1, "{report:?}");
    assert_eq!(report.skipped_deleted, 0, "{report:?}");
    assert_eq!(report.missing, 0, "{report:?}");
    assert_eq!(report.corrupt, 0, "{report:?}");

    assert!(
        !store
            .get_session("user", &old_online)?
            .expect("row remains")
            .online
    );
    // The superseded connection must not take the newer row offline, and its
    // fence stays exactly as the newer writer left it.
    assert!(
        store
            .get_session("user", &new_online)?
            .expect("row remains")
            .online
    );
    assert_eq!(store.session_writer_row(&new_online)?, new_fence);
    // Already-offline rows are still claimed.
    assert!(
        !store
            .get_session("user", &old_offline)?
            .expect("row remains")
            .online
    );
    assert_eq!(
        store.session_writer_row(&old_offline)?.generation,
        old_offline_fence.generation + 1
    );
    // Another device's rows are outside the prefix and stay untouched.
    assert!(
        store
            .get_session("user", &other_device)?
            .expect("tablet row remains")
            .online
    );
    assert_eq!(store.session_writer_row(&other_device)?.writer(), newer);

    // The successor connection finishes the cleanup: it flips the row the old
    // connection could not touch and reclaims the two already-offline rows.
    let report = store.mark_device_sessions_offline_if_current("phone", newer)?;
    assert_eq!(report.changed, 1, "{report:?}");
    assert_eq!(report.claimed, 2, "{report:?}");
    assert_eq!(report.skipped_stale, 0, "{report:?}");
    for id in [&old_online, &new_online, &old_offline] {
        assert!(
            !store.get_session("user", id)?.expect("row remains").online,
            "{id} must be offline after the successor cleanup"
        );
    }
    assert!(
        store
            .get_session("user", &other_device)?
            .expect("tablet row remains")
            .online
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
