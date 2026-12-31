use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use redb::{Database, ReadableTable, TableDefinition};
use serde::Serialize;
use uuid::Uuid;

use crate::auth::{generate_token, hash_token};
use crate::protocol::{now_ms, SessionDescriptor, SessionRow};

mod generation;

pub use generation::{
    decode_writer_row, encode_writer_row, SessionBatchReport, SessionDeleteOutcome,
    SessionDiscardReason, SessionOfflineReport, SessionTombstone, SessionWriteOutcome,
    SessionWriter, SessionWriterRow, TombstoneReason,
};

const USERS: TableDefinition<&str, &[u8]> = TableDefinition::new("users");
const USERS_BY_NAME: TableDefinition<&str, &str> = TableDefinition::new("users_by_name");
const TOKENS: TableDefinition<&str, &[u8]> = TableDefinition::new("tokens");
const TOKENS_BY_ID: TableDefinition<&str, &[u8]> = TableDefinition::new("tokens_by_id");
const TOKENS_BY_USER: TableDefinition<&str, &str> = TableDefinition::new("tokens_by_user");
const DEVICES: TableDefinition<&str, &[u8]> = TableDefinition::new("devices");
const DEVICES_BY_USER: TableDefinition<&str, &str> = TableDefinition::new("devices_by_user");
const SESSIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("sessions");
const SESSIONS_BY_USER: TableDefinition<&str, &str> = TableDefinition::new("sessions_by_user");
const SESSIONS_BY_USER_UPDATED: TableDefinition<&str, &str> =
    TableDefinition::new("sessions_by_user_updated");
const SESSIONS_BY_DEVICE: TableDefinition<&str, &str> = TableDefinition::new("sessions_by_device");
const PUSH_SUBSCRIPTIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("push_subscriptions");
/// Reverse index `token_id\x1fuser_id\x1fendpoint -> user_id\x1fendpoint`.
/// A separate table (instead of a new field in the bincode row) keeps existing
/// subscription rows decodable while letting token revocation purge exactly
/// the pushes registered with that credential.
const PUSH_BY_TOKEN: TableDefinition<&str, &str> = TableDefinition::new("push_by_token");
const AUDIT: TableDefinition<&str, &[u8]> = TableDefinition::new("audit");
/// Small key/value metadata table. Today it holds only `writer_epoch`, the
/// boot epoch every `Store::open` takes (strictly increasing per data
/// directory), which fences session writes by process generation.
const STORE_META: TableDefinition<&str, u64> = TableDefinition::new("store_meta");
/// Per-session writer fence: `session id -> JSON SessionWriterRow`. Kept out
/// of the bincode `SessionRow` on purpose so the row format stays stable.
const SESSION_WRITERS: TableDefinition<&str, &[u8]> = TableDefinition::new("session_writers");
const WRITER_EPOCH_KEY: &str = "writer_epoch";

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscriptionRow {
    pub user_id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub created_at: i64,
    pub last_error: Option<String>,
}

fn push_subscription_key(user_id: &str, endpoint: &str) -> String {
    format!("{user_id}\u{1f}{endpoint}")
}

fn push_token_key(token_id: &str, user_id: &str, endpoint: &str) -> String {
    format!("{token_id}\u{1f}{user_id}\u{1f}{endpoint}")
}

/// Interval at which a token's `last_used_at` is persisted. Mirrors the
/// inline window in `auth::validate_token`.
pub const TOKEN_TOUCH_INTERVAL_MS: i64 = 60_000;

/// Whether a token's usage timestamp is stale enough to be rewritten.
pub fn should_touch_token(last_used_at: Option<i64>, now: i64) -> bool {
    last_used_at.is_none_or(|last| now.saturating_sub(last) >= TOKEN_TOUCH_INTERVAL_MS)
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub display_name: Option<String>,
    pub created_at: i64,
    pub disabled_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRow {
    pub id: String,
    pub user_id: String,
    pub kind: String,
    pub name: Option<String>,
    pub token_hash: String,
    pub device_id: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRow {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub platform: Option<String>,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

#[derive(Clone)]
pub struct Store {
    db: Arc<Database>,
    pub data_dir: PathBuf,
    pub pepper: String,
    /// Boot epoch this store instance took from `STORE_META`. Session writes
    /// are fenced by it so a writer from a previous process (or a previous
    /// open) can never outrank a current connection.
    writer_epoch: u64,
}

impl Store {
    pub fn open(data_dir: impl AsRef<Path>) -> anyhow::Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        create_private_dir(&data_dir)?;
        let secret_path = data_dir.join("secret");
        let pepper = if let Some(secret) = std::env::var("PIR_PHONE_SERVER_PEPPER")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            secret
        } else if let Some(secret) = std::fs::read_to_string(&secret_path)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            set_private_permissions(&secret_path)?;
            secret
        } else {
            // The secret is a long-lived credential root. Do not continue
            // with an in-memory fallback if durable creation fails.
            let secret = generate_token();
            create_private_secret(&secret_path, &secret)
                .with_context(|| format!("create {}", secret_path.display()))?;
            secret
        };
        if pepper.len() < 32 {
            anyhow::bail!("server secret is too short: {}", secret_path.display());
        }
        let db_path = data_dir.join("phone.redb");
        ensure_private_file(&db_path)?;
        let db =
            Database::create(&db_path).with_context(|| format!("open {}", db_path.display()))?;
        set_private_permissions(&db_path)?;
        let db = Arc::new(db);
        // The epoch bump happens in the same write transaction that opens
        // every table, so a half-initialized database can never expose a
        // writer fence: either the tables and the new epoch commit together
        // or neither does.
        let writer_epoch = Self::init_tables(db.as_ref())?;
        let store = Self {
            db,
            data_dir,
            pepper,
            writer_epoch,
        };
        store.rebuild_session_updated_index()?;
        Ok(store)
    }

    /// Boot epoch of this store instance. Strictly increases on every
    /// `Store::open` of the same data directory, including reopens inside one
    /// process, so fences from earlier boots always sort below this one.
    pub fn writer_epoch(&self) -> u64 {
        self.writer_epoch
    }

    /// Fencing identity for one relay connection under this boot epoch.
    pub fn writer(&self, connection_id: u64) -> SessionWriter {
        SessionWriter {
            writer_epoch: self.writer_epoch,
            connection_id,
        }
    }

    /// Stored fence for one session row. A session written before
    /// `SESSION_WRITERS` existed has no row and reads as the zero writer
    /// (epoch 0, connection 0, generation 0, no tombstone), which the next
    /// conditional write adopts.
    pub fn session_writer_row(&self, session_id: &str) -> anyhow::Result<SessionWriterRow> {
        let read = self.db.begin_read()?;
        let table = read.open_table(SESSION_WRITERS)?;
        let Some(value) = table.get(session_id)? else {
            return Ok(SessionWriterRow::default());
        };
        decode_writer_row(value.value())
    }

    /// Create every table and take a fresh writer epoch in one write
    /// transaction. Returns the epoch this `Store` instance must use.
    fn init_tables(db: &Database) -> anyhow::Result<u64> {
        let txn = db.begin_write()?;
        let writer_epoch = {
            txn.open_table(USERS)?;
            txn.open_table(USERS_BY_NAME)?;
            txn.open_table(TOKENS)?;
            txn.open_table(TOKENS_BY_ID)?;
            txn.open_table(TOKENS_BY_USER)?;
            txn.open_table(DEVICES)?;
            txn.open_table(DEVICES_BY_USER)?;
            txn.open_table(SESSIONS)?;
            txn.open_table(SESSIONS_BY_USER)?;
            txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            txn.open_table(SESSIONS_BY_DEVICE)?;
            txn.open_table(SESSION_WRITERS)?;
            txn.open_table(PUSH_SUBSCRIPTIONS)?;
            txn.open_table(PUSH_BY_TOKEN)?;
            txn.open_table(AUDIT)?;
            // One handle per table per transaction: read the previous epoch,
            // let the guard drop, then insert the successor.
            let mut meta = txn.open_table(STORE_META)?;
            let previous = match meta.get(WRITER_EPOCH_KEY)? {
                Some(value) => value.value(),
                None => 0,
            };
            let epoch = previous.checked_add(1).context("writer epoch overflow")?;
            meta.insert(WRITER_EPOCH_KEY, epoch)?;
            epoch
        };
        txn.commit()?;
        Ok(writer_epoch)
    }

    /// Backfill the updated-at index for databases created before the index
    /// existed (or after an interrupted write). Idempotent.
    fn rebuild_session_updated_index(&self) -> anyhow::Result<()> {
        let read = self.db.begin_read()?;
        let existing = read.open_table(SESSIONS_BY_USER_UPDATED)?;
        if existing.iter()?.next().is_some() {
            return Ok(());
        }
        drop(existing);
        let sessions = read.open_table(SESSIONS)?;
        let mut rows = Vec::new();
        for item in sessions.iter()? {
            let (_, value) = item?;
            // One undecodable legacy row must not prevent the relay from
            // opening: skip it (it stays invisible until repaired) and
            // rebuild the index for the healthy rows.
            if let Ok(row) = decode_session(value.value()) {
                rows.push(row);
            }
        }
        drop(sessions);
        drop(read);
        let txn = self.db.begin_write()?;
        {
            let mut index = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            for row in rows {
                index.insert(
                    session_updated_key(&row.user_id, row.updated_at, &row.id).as_str(),
                    row.id.as_str(),
                )?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    pub fn create_user(
        &self,
        username: &str,
        display_name: Option<&str>,
    ) -> anyhow::Result<UserRow> {
        let read = self.db.begin_read()?;
        let names = read.open_table(USERS_BY_NAME)?;
        if names.get(username)?.is_some() {
            anyhow::bail!("user already exists: {username}");
        }
        drop(names);
        drop(read);

        let row = UserRow {
            id: Uuid::new_v4().to_string(),
            username: username.to_owned(),
            display_name: display_name.map(str::to_owned),
            created_at: now_ms(),
            disabled_at: None,
        };
        let txn = self.db.begin_write()?;
        {
            let mut users = txn.open_table(USERS)?;
            let mut names = txn.open_table(USERS_BY_NAME)?;
            let bytes = serde_json::to_vec(&row)?;
            users.insert(row.id.as_str(), bytes.as_slice())?;
            names.insert(row.username.as_str(), row.id.as_str())?;
        }
        txn.commit()?;
        Ok(row)
    }

    pub fn find_user_by_id(&self, id: &str) -> anyhow::Result<Option<UserRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(USERS)?;
        let Some(value) = table.get(id)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    pub fn find_user_by_username(&self, username: &str) -> anyhow::Result<Option<UserRow>> {
        let read = self.db.begin_read()?;
        let names = read.open_table(USERS_BY_NAME)?;
        let Some(id) = names.get(username)? else {
            return Ok(None);
        };
        let id = id.value().to_owned();
        drop(names);
        drop(read);
        self.find_user_by_id(&id)
    }

    /// Every account, oldest first (the order `init`/`user create` minted
    /// them). Equal millisecond timestamps fall back to the id so the order is
    /// deterministic. Backs the `user list` CLI subcommand.
    pub fn list_users(&self) -> anyhow::Result<Vec<UserRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(USERS)?;
        let mut rows = Vec::new();
        for item in table.iter()? {
            let (_, value) = item?;
            rows.push(serde_json::from_slice(value.value())?);
        }
        rows.sort_by(|a: &UserRow, b: &UserRow| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows)
    }

    pub fn create_token(
        &self,
        user_id: &str,
        kind: &str,
        name: Option<&str>,
        device_id: Option<&str>,
    ) -> anyhow::Result<(String, TokenRow)> {
        let plaintext = generate_token();
        let row = TokenRow {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_owned(),
            kind: kind.to_owned(),
            name: name.map(str::to_owned),
            token_hash: hash_token(&self.pepper, &plaintext),
            device_id: device_id.map(str::to_owned),
            created_at: now_ms(),
            last_used_at: None,
            revoked_at: None,
        };
        let bytes = serde_json::to_vec(&row)?;
        let user_key = format!("{user_id}\0{}", row.id);
        let txn = self.db.begin_write()?;
        {
            let mut tokens = txn.open_table(TOKENS)?;
            let mut by_id = txn.open_table(TOKENS_BY_ID)?;
            let mut by_user = txn.open_table(TOKENS_BY_USER)?;
            tokens.insert(row.token_hash.as_str(), bytes.as_slice())?;
            by_id.insert(row.id.as_str(), bytes.as_slice())?;
            by_user.insert(user_key.as_str(), user_id)?;
        }
        txn.commit()?;
        Ok((plaintext, row))
    }

    pub fn find_token_by_hash(&self, hash: &str) -> anyhow::Result<Option<TokenRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(TOKENS)?;
        let Some(value) = table.get(hash)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    pub fn find_token_by_id(&self, token_id: &str) -> anyhow::Result<Option<TokenRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(TOKENS_BY_ID)?;
        let Some(value) = table.get(token_id)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    /// Whether a token may still be used: it exists, is not revoked, and its
    /// owner is not disabled. Both rows are read in ONE transaction (the WS
    /// per-frame liveness check used to pay for two).
    pub fn token_active(&self, token_id: &str) -> anyhow::Result<bool> {
        let read = self.db.begin_read()?;
        let tokens = read.open_table(TOKENS_BY_ID)?;
        let Some(value) = tokens.get(token_id)? else {
            return Ok(false);
        };
        let token: TokenRow = serde_json::from_slice(value.value())?;
        if token.revoked_at.is_some() {
            return Ok(false);
        }
        let users = read.open_table(USERS)?;
        let Some(user) = users.get(token.user_id.as_str())? else {
            return Ok(false);
        };
        let user: UserRow = serde_json::from_slice(user.value())?;
        Ok(user.disabled_at.is_none())
    }

    pub fn touch_token(&self, token_id: &str) -> anyhow::Result<()> {
        let read = self.db.begin_read()?;
        let table = read.open_table(TOKENS_BY_ID)?;
        let Some(value) = table.get(token_id)? else {
            return Ok(());
        };
        let mut row: TokenRow = serde_json::from_slice(value.value())?;
        drop(value);
        drop(table);
        drop(read);
        // Authentication already applies this window before calling; keeping
        // the check here too makes a direct `touch_token` idempotent inside
        // the interval instead of paying a second durable commit.
        let now = now_ms();
        if !should_touch_token(row.last_used_at, now) {
            return Ok(());
        }
        row.last_used_at = Some(now);
        self.put_token(&row)
    }

    fn put_token(&self, row: &TokenRow) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(row)?;
        let txn = self.db.begin_write()?;
        {
            // Authentication reads `TOKENS` by hash; admin listings read
            // `TOKENS_BY_ID`. Both copies must change or a revoked token keeps
            // authenticating.
            let mut tokens = txn.open_table(TOKENS)?;
            tokens.insert(row.token_hash.as_str(), bytes.as_slice())?;
            let mut by_id = txn.open_table(TOKENS_BY_ID)?;
            by_id.insert(row.id.as_str(), bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn revoke_token(&self, user_id: &str, token_id: &str) -> anyhow::Result<bool> {
        let read = self.db.begin_read()?;
        let table = read.open_table(TOKENS_BY_ID)?;
        let Some(value) = table.get(token_id)? else {
            return Ok(false);
        };
        let mut row: TokenRow = serde_json::from_slice(value.value())?;
        drop(value);
        drop(table);
        drop(read);
        if row.user_id != user_id || row.revoked_at.is_some() {
            return Ok(false);
        }
        row.revoked_at = Some(now_ms());
        self.put_token(&row)?;
        // A revoked credential must not keep receiving lock-screen
        // notifications: remove the push subscriptions registered with it.
        let _ = self.purge_push_subscriptions_for_token(token_id);
        Ok(true)
    }

    pub fn list_tokens(&self, user_id: &str) -> anyhow::Result<Vec<TokenRow>> {
        let read = self.db.begin_read()?;
        let index = read.open_table(TOKENS_BY_USER)?;
        let tokens = read.open_table(TOKENS_BY_ID)?;
        let prefix = format!("{user_id}\0");
        let upper = format!("{prefix}\u{10FFFF}");
        let mut rows = Vec::new();
        // `TOKENS_BY_USER` values are only a membership marker; the token id
        // is the key suffix. Reading the values used to return the user id and
        // silently produced an empty list, which also made device revocation
        // skip every token.
        for item in index.range::<&str>(prefix.as_str()..upper.as_str())? {
            let (key, _) = item?;
            let Some(id) = key.value().strip_prefix(&prefix) else {
                continue;
            };
            if let Some(value) = tokens.get(id)? {
                rows.push(serde_json::from_slice(value.value())?);
            }
        }
        rows.sort_by_key(|row: &TokenRow| std::cmp::Reverse(row.created_at));
        Ok(rows)
    }

    pub fn create_device(
        &self,
        user_id: &str,
        name: &str,
        platform: Option<&str>,
    ) -> anyhow::Result<DeviceRow> {
        let row = DeviceRow {
            id: Uuid::new_v4().to_string(),
            user_id: user_id.to_owned(),
            name: name.to_owned(),
            platform: platform.map(str::to_owned),
            created_at: now_ms(),
            last_seen_at: None,
            revoked_at: None,
        };
        let bytes = serde_json::to_vec(&row)?;
        let key = format!("{user_id}\0{}", row.id);
        let txn = self.db.begin_write()?;
        {
            let mut devices = txn.open_table(DEVICES)?;
            let mut by_user = txn.open_table(DEVICES_BY_USER)?;
            devices.insert(row.id.as_str(), bytes.as_slice())?;
            by_user.insert(key.as_str(), row.id.as_str())?;
        }
        txn.commit()?;
        Ok(row)
    }

    pub fn find_device(&self, user_id: &str, device_id: &str) -> anyhow::Result<Option<DeviceRow>> {
        let Some(row) = self.find_device_by_id(device_id)? else {
            return Ok(None);
        };
        if row.user_id != user_id {
            return Ok(None);
        }
        Ok(Some(row))
    }

    pub fn find_device_by_id(&self, device_id: &str) -> anyhow::Result<Option<DeviceRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(DEVICES)?;
        let Some(value) = table.get(device_id)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(value.value())?))
    }

    /// Register an agent-reported device on first connect. Device tokens may be
    /// unbound (the agent generates its own stable device id), so the relay
    /// creates the device row on the first hello instead of requiring a
    /// pre-created device.
    pub fn ensure_device(
        &self,
        user_id: &str,
        device_id: &str,
        name: &str,
        platform: Option<&str>,
    ) -> anyhow::Result<DeviceRow> {
        let now = now_ms();
        let mut row = if let Some(existing) = self.find_device_by_id(device_id)? {
            if existing.user_id != user_id {
                anyhow::bail!("device id already belongs to another user");
            }
            existing
        } else {
            DeviceRow {
                id: device_id.to_owned(),
                user_id: user_id.to_owned(),
                name: name.to_owned(),
                platform: platform.map(str::to_owned),
                created_at: now,
                last_seen_at: None,
                revoked_at: None,
            }
        };
        if row.revoked_at.is_some() {
            anyhow::bail!("device is revoked");
        }
        row.name = name.to_owned();
        if platform.is_some() {
            row.platform = platform.map(str::to_owned);
        }
        row.last_seen_at = Some(now);
        let bytes = serde_json::to_vec(&row)?;
        let key = format!("{user_id}\0{}", row.id);
        let txn = self.db.begin_write()?;
        {
            let mut devices = txn.open_table(DEVICES)?;
            let mut by_user = txn.open_table(DEVICES_BY_USER)?;
            devices.insert(row.id.as_str(), bytes.as_slice())?;
            by_user.insert(key.as_str(), row.id.as_str())?;
        }
        txn.commit()?;
        Ok(row)
    }

    pub fn list_devices(&self, user_id: &str) -> anyhow::Result<Vec<DeviceRow>> {
        let read = self.db.begin_read()?;
        let index = read.open_table(DEVICES_BY_USER)?;
        let ids = prefix_values(&index, &format!("{user_id}\0"))?;
        let devices = read.open_table(DEVICES)?;
        let mut rows = Vec::new();
        for id in ids {
            if let Some(value) = devices.get(id.as_str())? {
                rows.push(serde_json::from_slice(value.value())?);
            }
        }
        rows.sort_by_key(|row: &DeviceRow| row.created_at);
        Ok(rows)
    }

    pub fn revoke_device(&self, user_id: &str, device_id: &str) -> anyhow::Result<bool> {
        let Some(mut device) = self.find_device(user_id, device_id)? else {
            return Ok(false);
        };
        if device.revoked_at.is_some() {
            return Ok(false);
        }
        device.revoked_at = Some(now_ms());
        let txn = self.db.begin_write()?;
        {
            let mut devices = txn.open_table(DEVICES)?;
            let bytes = serde_json::to_vec(&device)?;
            devices.insert(device.id.as_str(), bytes.as_slice())?;
        }
        txn.commit()?;
        for token in self.list_tokens(user_id)? {
            if token.device_id.as_deref() == Some(device_id) && token.revoked_at.is_none() {
                let mut token = token;
                token.revoked_at = Some(now_ms());
                self.put_token(&token)?;
                // The device's credentials are revoked; its push
                // subscriptions go with them.
                let _ = self.purge_push_subscriptions_for_token(&token.id);
            }
        }
        Ok(true)
    }

    pub fn touch_device(&self, device_id: &str) -> anyhow::Result<()> {
        let read = self.db.begin_read()?;
        let table = read.open_table(DEVICES)?;
        let Some(value) = table.get(device_id)? else {
            return Ok(());
        };
        let mut row: DeviceRow = serde_json::from_slice(value.value())?;
        drop(value);
        drop(table);
        drop(read);
        row.last_seen_at = Some(now_ms());
        let bytes = serde_json::to_vec(&row)?;
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(DEVICES)?;
            table.insert(row.id.as_str(), bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn upsert_session(
        &self,
        user_id: &str,
        device_id: &str,
        descriptor: &SessionDescriptor,
        online: bool,
    ) -> anyhow::Result<SessionRow> {
        let id = format!("{device_id}:{}", descriptor.id);
        // Use the unfiltered row so a soft-deleted session cannot be
        // resurrected by a later status frame from the agent.
        let existing = self.get_session_any(&id)?;
        let previous_updated = existing.as_ref().map(|row| row.updated_at);
        let now = now_ms();
        let model = descriptor.model.as_ref();
        let previous = existing.as_ref();
        let row = SessionRow {
            id: id.clone(),
            user_id: user_id.to_owned(),
            device_id: device_id.to_owned(),
            local_id: descriptor.id.clone(),
            session_id: descriptor
                .session_id
                .clone()
                .or_else(|| previous.and_then(|row| row.session_id.clone())),
            has_pending_ui_request: descriptor
                .has_pending_ui_request
                .or_else(|| previous.and_then(|row| row.has_pending_ui_request)),
            last_activity_at: descriptor
                .last_activity_at
                .or_else(|| previous.and_then(|row| row.last_activity_at)),
            label: descriptor
                .label
                .clone()
                .or_else(|| previous.and_then(|row| row.label.clone())),
            kind: descriptor
                .kind
                .clone()
                .or_else(|| previous.map(|row| row.kind.clone()))
                .unwrap_or_else(|| "parent".to_owned()),
            cwd: descriptor
                .cwd
                .clone()
                .or_else(|| previous.and_then(|row| row.cwd.clone())),
            model_provider: model
                .map(|model| model.provider.clone())
                .or_else(|| previous.and_then(|row| row.model_provider.clone())),
            model_id: model
                .map(|model| model.id.clone())
                .or_else(|| previous.and_then(|row| row.model_id.clone())),
            model_name: model
                .and_then(|model| model.name.clone())
                .or_else(|| previous.and_then(|row| row.model_name.clone())),
            thinking_level: descriptor
                .thinking_level
                .clone()
                .or_else(|| previous.and_then(|row| row.thinking_level.clone())),
            is_streaming: descriptor
                .is_streaming
                .unwrap_or_else(|| previous.is_some_and(|row| row.is_streaming)),
            is_compacting: descriptor
                .is_compacting
                .unwrap_or_else(|| previous.is_some_and(|row| row.is_compacting)),
            message_count: descriptor
                .message_count
                .unwrap_or_else(|| previous.map(|row| row.message_count).unwrap_or(0)),
            last_error: descriptor
                .last_error
                .clone()
                .or_else(|| previous.and_then(|row| row.last_error.clone())),
            online,
            created_at: previous.map(|row| row.created_at).unwrap_or(now),
            updated_at: now,
            last_seen_at: Some(now),
            deleted_at: previous.and_then(|row| row.deleted_at),
        };
        let bytes = encode_session(&row)?;
        let user_key = format!("{user_id}\0{id}");
        let device_key = format!("{device_id}\0{id}");
        let updated_key = session_updated_key(user_id, now, &id);
        let previous_updated_key =
            previous_updated.map(|updated| session_updated_key(user_id, updated, &id));
        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut by_user = txn.open_table(SESSIONS_BY_USER)?;
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            let mut by_device = txn.open_table(SESSIONS_BY_DEVICE)?;
            sessions.insert(id.as_str(), bytes.as_slice())?;
            by_user.insert(user_key.as_str(), id.as_str())?;
            if let Some(previous) = previous_updated_key {
                by_user_updated.remove(previous.as_str())?;
            }
            by_user_updated.insert(updated_key.as_str(), id.as_str())?;
            by_device.insert(device_key.as_str(), id.as_str())?;
        }
        txn.commit()?;
        Ok(row)
    }

    /// Conditional upsert fenced by `writer` (see [`SessionWriter`]).
    ///
    /// Reads the catalog row and its writer fence inside ONE write
    /// transaction, decides against the stored fence, and writes the row, the
    /// three catalog indexes and the fence together. A stale connection (its
    /// registry entry was already replaced) therefore cannot land a status
    /// frame; a `UserDeleted`/`LegacyDeleted` row is never revived; and an
    /// `AgentRemoved` row is revived only by a writer at least as new as the
    /// tombstone (the same rule the in-memory registry applies to `agent
    /// remove` followed by an upsert on the same connection).
    pub fn upsert_session_if_current(
        &self,
        user_id: &str,
        device_id: &str,
        writer: SessionWriter,
        descriptor: &SessionDescriptor,
        online: bool,
    ) -> anyhow::Result<SessionWriteOutcome> {
        let id = format!("{device_id}:{}", descriptor.id);
        let txn = self.db.begin_write()?;
        let stored = read_session_and_writer(&txn, &id)?;
        let stored_writer = match stored.writer {
            Some(bytes) => match decode_writer_row(&bytes) {
                Ok(row) => row,
                Err(_) => {
                    return Ok(SessionWriteOutcome::Discarded(
                        SessionDiscardReason::CorruptWriter,
                    ));
                }
            },
            None => SessionWriterRow::default(),
        };
        let stored_session = match stored.session {
            Some(bytes) => match decode_session(&bytes) {
                Ok(row) => Some(row),
                Err(_) => {
                    return Ok(SessionWriteOutcome::Discarded(
                        SessionDiscardReason::CorruptSession,
                    ));
                }
            },
            None => None,
        };

        // A row soft-deleted before writer fences existed has no tombstone.
        // Adopt it as a LegacyDeleted tombstone so the old delete keeps
        // holding against every agent write from now on; the incoming row is
        // dropped. `deleted_at` is authoritative even when a fence row exists
        // (the legacy force delete could have run after a fenced upsert), so
        // the marker, not the fence presence, chooses this branch.
        if stored_writer.tombstone.is_none() {
            if let Some(previous) = stored_session.as_ref() {
                if let Some(deleted_at) = previous.deleted_at {
                    let generation = stored_writer.generation.saturating_add(1);
                    let mut fence = stored_writer.clone();
                    fence.generation = generation;
                    fence.tombstone = Some(SessionTombstone {
                        reason: TombstoneReason::LegacyDeleted,
                        at_generation: generation,
                        writer_epoch: stored_writer.writer_epoch,
                        connection_id: stored_writer.connection_id,
                        deleted_at_ms: deleted_at,
                    });
                    let fence_bytes = encode_writer_row(&fence)?;
                    {
                        let mut writers = txn.open_table(SESSION_WRITERS)?;
                        writers.insert(id.as_str(), fence_bytes.as_slice())?;
                    }
                    txn.commit()?;
                    return Ok(SessionWriteOutcome::Discarded(
                        SessionDiscardReason::Deleted,
                    ));
                }
            }
        }

        let revived = match stored_writer.tombstone_reason() {
            Some(TombstoneReason::UserDeleted) | Some(TombstoneReason::LegacyDeleted) => {
                return Ok(SessionWriteOutcome::Discarded(
                    SessionDiscardReason::Deleted,
                ));
            }
            Some(TombstoneReason::AgentRemoved) => {
                if writer < stored_writer.writer() {
                    return Ok(SessionWriteOutcome::Discarded(
                        SessionDiscardReason::StaleWriter,
                    ));
                }
                true
            }
            None => {
                if writer < stored_writer.writer() {
                    return Ok(SessionWriteOutcome::Discarded(
                        SessionDiscardReason::StaleWriter,
                    ));
                }
                false
            }
        };

        let now = now_ms();
        let mut row = merge_session_row(
            user_id,
            device_id,
            descriptor,
            online,
            stored_session.as_ref(),
            now,
        );
        if revived {
            row.deleted_at = None;
        }
        let generation = stored_writer.generation.saturating_add(1);
        let fence = SessionWriterRow {
            writer_epoch: writer.writer_epoch,
            connection_id: writer.connection_id,
            generation,
            tombstone: None,
        };
        let bytes = encode_session(&row)?;
        let fence_bytes = encode_writer_row(&fence)?;
        let user_key = format!("{user_id}\0{id}");
        let device_key = format!("{device_id}\0{id}");
        let updated_key = session_updated_key(user_id, now, &id);
        let previous_updated_key = stored_session
            .as_ref()
            .map(|previous| session_updated_key(user_id, previous.updated_at, &id));
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            sessions.insert(id.as_str(), bytes.as_slice())?;
        }
        {
            let mut by_user = txn.open_table(SESSIONS_BY_USER)?;
            by_user.insert(user_key.as_str(), id.as_str())?;
        }
        {
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            if let Some(previous) = previous_updated_key.as_deref() {
                by_user_updated.remove(previous)?;
            }
            by_user_updated.insert(updated_key.as_str(), id.as_str())?;
        }
        {
            let mut by_device = txn.open_table(SESSIONS_BY_DEVICE)?;
            by_device.insert(device_key.as_str(), id.as_str())?;
        }
        {
            let mut writers = txn.open_table(SESSION_WRITERS)?;
            writers.insert(id.as_str(), fence_bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(SessionWriteOutcome::Written {
            row: Box::new(row),
            writer: fence,
            revived,
        })
    }

    /// Batch variant used by agent hello and load tests. One write transaction
    /// instead of one per session.
    pub fn upsert_sessions_batch(
        &self,
        user_id: &str,
        device_id: &str,
        descriptors: &[SessionDescriptor],
        online: bool,
    ) -> anyhow::Result<Vec<SessionRow>> {
        let now = now_ms();
        let read = self.db.begin_read()?;
        let sessions = read.open_table(SESSIONS)?;
        let mut rows = Vec::with_capacity(descriptors.len());
        let mut previous = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let id = format!("{device_id}:{}", descriptor.id);
            let existing = sessions
                .get(id.as_str())?
                .map(|value| decode_session(value.value()))
                .transpose()?;
            let created_at = existing.as_ref().map(|row| row.created_at).unwrap_or(now);
            let deleted_at = existing.as_ref().and_then(|row| row.deleted_at);
            previous.push(existing.map(|row| row.updated_at));
            let mut row =
                build_session_row(user_id, device_id, descriptor, online, created_at, now);
            row.deleted_at = deleted_at;
            rows.push(row);
        }
        drop(sessions);
        drop(read);

        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut by_user = txn.open_table(SESSIONS_BY_USER)?;
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            let mut by_device = txn.open_table(SESSIONS_BY_DEVICE)?;
            for (row, previous_updated) in rows.iter().zip(previous) {
                let bytes = encode_session(row)?;
                sessions.insert(row.id.as_str(), bytes.as_slice())?;
                by_user.insert(format!("{user_id}\0{}", row.id).as_str(), row.id.as_str())?;
                if let Some(previous_updated) = previous_updated {
                    by_user_updated
                        .remove(session_updated_key(user_id, previous_updated, &row.id).as_str())?;
                }
                by_user_updated.insert(
                    session_updated_key(user_id, row.updated_at, &row.id).as_str(),
                    row.id.as_str(),
                )?;
                by_device.insert(format!("{device_id}\0{}", row.id).as_str(), row.id.as_str())?;
            }
        }
        txn.commit()?;
        Ok(rows)
    }

    /// Batch variant of [`Self::upsert_session_if_current`] for agent hello.
    ///
    /// Every descriptor is judged against its own stored fence inside one
    /// write transaction: the same tombstone/writer rules as the per-row call
    /// apply (a stale writer is dropped, `UserDeleted`/`LegacyDeleted` rows
    /// never revive, an `AgentRemoved` tombstone is cleared only by a writer at
    /// least as new as it, and a legacy soft-deleted row is adopted as a
    /// `LegacyDeleted` tombstone before the incoming row is dropped). A bad
    /// `SESSIONS` row or writer fence only costs that one descriptor: it is
    /// skipped and counted, never overwritten. Field construction keeps the
    /// old batch semantics (`build_session_row`, with only `created_at` and
    /// `deleted_at` carried over from the stored row; descriptor gaps are not
    /// merged), and the updated-at index key of the previous row is removed
    /// before the new one is inserted.
    pub fn upsert_sessions_batch_if_current(
        &self,
        user_id: &str,
        device_id: &str,
        writer: SessionWriter,
        descriptors: &[SessionDescriptor],
        online: bool,
    ) -> anyhow::Result<SessionBatchReport> {
        let mut report = SessionBatchReport::default();
        if descriptors.is_empty() {
            return Ok(report);
        }
        let now = now_ms();
        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut writers = txn.open_table(SESSION_WRITERS)?;
            let mut by_user = txn.open_table(SESSIONS_BY_USER)?;
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            let mut by_device = txn.open_table(SESSIONS_BY_DEVICE)?;
            for descriptor in descriptors {
                let id = format!("{device_id}:{}", descriptor.id);
                let session_bytes = sessions
                    .get(id.as_str())?
                    .map(|value| value.value().to_vec());
                let writer_bytes = writers
                    .get(id.as_str())?
                    .map(|value| value.value().to_vec());
                let stored_writer = match writer_bytes {
                    Some(bytes) => match decode_writer_row(&bytes) {
                        Ok(row) => row,
                        Err(_) => {
                            report.corrupt += 1;
                            continue;
                        }
                    },
                    None => SessionWriterRow::default(),
                };
                let stored_session = match session_bytes {
                    Some(bytes) => match decode_session(&bytes) {
                        Ok(row) => Some(row),
                        Err(_) => {
                            report.corrupt += 1;
                            continue;
                        }
                    },
                    None => None,
                };

                // A row soft-deleted before writer fences existed has no
                // tombstone. Adopt it as a LegacyDeleted tombstone so the old
                // delete keeps holding; `deleted_at` is authoritative even
                // when a fence row exists (a legacy force delete can run
                // after a fenced upsert).
                if stored_writer.tombstone.is_none() {
                    if let Some(previous) = stored_session.as_ref() {
                        if let Some(deleted_at) = previous.deleted_at {
                            let generation = stored_writer.generation.saturating_add(1);
                            let mut fence = stored_writer.clone();
                            fence.generation = generation;
                            fence.tombstone = Some(SessionTombstone {
                                reason: TombstoneReason::LegacyDeleted,
                                at_generation: generation,
                                writer_epoch: stored_writer.writer_epoch,
                                connection_id: stored_writer.connection_id,
                                deleted_at_ms: deleted_at,
                            });
                            let fence_bytes = encode_writer_row(&fence)?;
                            writers.insert(id.as_str(), fence_bytes.as_slice())?;
                            report.discarded_deleted += 1;
                            report.discarded_deleted_ids.push(id);
                            continue;
                        }
                    }
                }

                let revived = match stored_writer.tombstone_reason() {
                    Some(TombstoneReason::UserDeleted) | Some(TombstoneReason::LegacyDeleted) => {
                        report.discarded_deleted += 1;
                        report.discarded_deleted_ids.push(id);
                        continue;
                    }
                    Some(TombstoneReason::AgentRemoved) => {
                        if writer < stored_writer.writer() {
                            report.discarded_stale += 1;
                            continue;
                        }
                        true
                    }
                    None => {
                        if writer < stored_writer.writer() {
                            report.discarded_stale += 1;
                            continue;
                        }
                        false
                    }
                };

                let created_at = stored_session
                    .as_ref()
                    .map(|previous| previous.created_at)
                    .unwrap_or(now);
                let deleted_at = stored_session
                    .as_ref()
                    .and_then(|previous| previous.deleted_at);
                let mut row =
                    build_session_row(user_id, device_id, descriptor, online, created_at, now);
                row.deleted_at = deleted_at;
                if revived {
                    row.deleted_at = None;
                }
                let generation = stored_writer.generation.saturating_add(1);
                let fence = SessionWriterRow {
                    writer_epoch: writer.writer_epoch,
                    connection_id: writer.connection_id,
                    generation,
                    tombstone: None,
                };
                let bytes = encode_session(&row)?;
                let fence_bytes = encode_writer_row(&fence)?;
                let user_key = format!("{user_id}\0{id}");
                let device_key = format!("{device_id}\0{id}");
                sessions.insert(id.as_str(), bytes.as_slice())?;
                by_user.insert(user_key.as_str(), id.as_str())?;
                if let Some(previous_updated) =
                    stored_session.as_ref().map(|previous| previous.updated_at)
                {
                    by_user_updated
                        .remove(session_updated_key(user_id, previous_updated, &id).as_str())?;
                }
                by_user_updated
                    .insert(session_updated_key(user_id, now, &id).as_str(), id.as_str())?;
                by_device.insert(device_key.as_str(), id.as_str())?;
                writers.insert(id.as_str(), fence_bytes.as_slice())?;
                report.written += 1;
                if revived {
                    report.revived += 1;
                }
            }
        }
        txn.commit()?;
        Ok(report)
    }

    pub fn get_session(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> anyhow::Result<Option<SessionRow>> {
        let Some(row) = self.get_session_any(session_id)? else {
            return Ok(None);
        };
        if row.user_id != user_id || row.deleted_at.is_some() {
            return Ok(None);
        }
        Ok(Some(row))
    }

    fn get_session_any(&self, session_id: &str) -> anyhow::Result<Option<SessionRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(SESSIONS)?;
        let Some(value) = table.get(session_id)? else {
            return Ok(None);
        };
        Ok(Some(decode_session(value.value())?))
    }

    pub fn list_sessions(
        &self,
        user_id: &str,
        offset: usize,
        limit: usize,
        query: Option<&str>,
        device_id: Option<&str>,
    ) -> anyhow::Result<Vec<SessionRow>> {
        let read = self.db.begin_read()?;
        let needle = query
            .filter(|value| !value.is_empty())
            .map(|value| value.to_ascii_lowercase());
        let sessions = read.open_table(SESSIONS)?;

        // Unfiltered catalog: walk the updated-at index in descending order and
        // materialize only the requested page. This keeps a 10k-session
        // catalog from parsing every JSON row.
        if needle.is_none() && device_id.is_none() {
            let index = read.open_table(SESSIONS_BY_USER_UPDATED)?;
            // Walk the B-tree in reverse order instead of materializing and
            // sorting every key for each catalog page.
            let prefix = format!("{user_id}\0");
            let upper = format!("{prefix}\u{10FFFF}");
            let mut rows = Vec::new();
            let mut live_seen = 0usize;
            let iterator = index.range::<&str>(prefix.as_str()..upper.as_str())?;
            for item in iterator.rev() {
                let (_, id) = item?;
                let Some(value) = sessions.get(id.value())? else {
                    continue;
                };
                // One undecodable row must not blank the whole catalog: skip
                // it (it stays invisible until repaired) and keep serving the
                // healthy rows around it.
                let Some(row) = decode_session_or_skip(id.value(), value.value()) else {
                    continue;
                };
                if row.deleted_at.is_some() {
                    continue;
                }
                if live_seen < offset {
                    live_seen += 1;
                    continue;
                }
                rows.push(row);
                if rows.len() >= limit {
                    break;
                }
            }
            return Ok(rows);
        }

        let index = read.open_table(SESSIONS_BY_USER)?;
        let ids = prefix_values(&index, &format!("{user_id}\0"))?;
        let mut rows = Vec::new();
        for id in ids {
            if let Some(value) = sessions.get(id.as_str())? {
                let Some(row) = decode_session_or_skip(&id, value.value()) else {
                    continue;
                };
                if row.deleted_at.is_some() {
                    continue;
                }
                if let Some(device_id) = device_id {
                    if row.device_id != device_id {
                        continue;
                    }
                }
                if let Some(needle) = &needle {
                    let haystack = format!(
                        "{} {}",
                        row.label.as_deref().unwrap_or(""),
                        row.cwd.as_deref().unwrap_or("")
                    )
                    .to_ascii_lowercase();
                    if !haystack.contains(needle) {
                        continue;
                    }
                }
                rows.push(row);
            }
        }
        rows.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(rows.into_iter().skip(offset).take(limit).collect())
    }

    pub fn upsert_push_subscription(
        &self,
        user_id: &str,
        token_id: Option<&str>,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
    ) -> anyhow::Result<()> {
        let row = PushSubscriptionRow {
            user_id: user_id.to_owned(),
            endpoint: endpoint.to_owned(),
            p256dh: p256dh.to_owned(),
            auth: auth.to_owned(),
            created_at: now_ms(),
            last_error: None,
        };
        let key = push_subscription_key(user_id, endpoint);
        let bytes = bincode::serialize(&row)?;
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PUSH_SUBSCRIPTIONS)?;
            table.insert(key.as_str(), bytes.as_slice())?;
            if let Some(token_id) = token_id {
                let mut by_token = txn.open_table(PUSH_BY_TOKEN)?;
                let token_key = push_token_key(token_id, user_id, endpoint);
                let target = key.clone();
                by_token.insert(token_key.as_str(), target.as_str())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    pub fn list_push_subscriptions(
        &self,
        user_id: &str,
    ) -> anyhow::Result<Vec<PushSubscriptionRow>> {
        let read = self.db.begin_read()?;
        let table = read.open_table(PUSH_SUBSCRIPTIONS)?;
        let prefix = format!("{user_id}\u{1f}");
        let upper = format!("{prefix}\u{10FFFF}");
        let mut rows = Vec::new();
        // Keys are `user_id\x1fendpoint`, so a range scan touches only this
        // user's subscriptions instead of every row in the table.
        for item in table.range::<&str>(prefix.as_str()..upper.as_str())? {
            let (_, value) = item?;
            rows.push(bincode::deserialize(value.value())?);
        }
        Ok(rows)
    }

    pub fn remove_push_subscription(&self, user_id: &str, endpoint: &str) -> anyhow::Result<bool> {
        let key = push_subscription_key(user_id, endpoint);
        let txn = self.db.begin_write()?;
        let removed = {
            let mut table = txn.open_table(PUSH_SUBSCRIPTIONS)?;
            let removed = table.remove(key.as_str())?.is_some();
            removed
        };
        // Drop the reverse-index entries that pointed at this subscription.
        // A few tokens may have registered the same endpoint; all of them are
        // stale once the subscription row is gone.
        let index_keys: Vec<String> = {
            let by_token = txn.open_table(PUSH_BY_TOKEN)?;
            let mut keys = Vec::new();
            for entry in by_token.iter()? {
                let (index_key, value) = entry?;
                if value.value() == key.as_str() {
                    keys.push(index_key.value().to_owned());
                }
            }
            keys
        };
        {
            let mut by_token = txn.open_table(PUSH_BY_TOKEN)?;
            for index_key in &index_keys {
                by_token.remove(index_key.as_str())?;
            }
        }
        txn.commit()?;
        Ok(removed)
    }

    /// Remove every push subscription registered with `token_id` (used when a
    /// user token is revoked: the phone must stop receiving notifications even
    /// though its browser subscription still exists).
    pub fn purge_push_subscriptions_for_token(&self, token_id: &str) -> anyhow::Result<usize> {
        let prefix = format!("{token_id}\u{1f}");
        let txn = self.db.begin_write()?;
        let mut targets: Vec<(String, String)> = Vec::new();
        {
            let by_token = txn.open_table(PUSH_BY_TOKEN)?;
            for entry in by_token.iter()? {
                let (index_key, value) = entry?;
                if index_key.value().starts_with(&prefix) {
                    targets.push((index_key.value().to_owned(), value.value().to_owned()));
                }
            }
        }
        {
            let mut by_token = txn.open_table(PUSH_BY_TOKEN)?;
            let mut subscriptions = txn.open_table(PUSH_SUBSCRIPTIONS)?;
            for (index_key, subscription_key) in &targets {
                by_token.remove(index_key.as_str())?;
                subscriptions.remove(subscription_key.as_str())?;
            }
        }
        txn.commit()?;
        Ok(targets.len())
    }

    pub fn mark_push_error(
        &self,
        user_id: &str,
        endpoint: &str,
        error: &str,
    ) -> anyhow::Result<()> {
        let key = push_subscription_key(user_id, endpoint);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(PUSH_SUBSCRIPTIONS)?;
            let Some(value) = table.get(key.as_str())? else {
                return Ok(());
            };
            let mut row: PushSubscriptionRow = bincode::deserialize(value.value())?;
            drop(value);
            // Bound what is persisted and later returned by the API; callers
            // must never be able to store a full remote response body here.
            row.last_error = Some(error.chars().take(200).collect());
            let bytes = bincode::serialize(&row)?;
            table.insert(key.as_str(), bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn soft_delete_session(&self, user_id: &str, session_id: &str) -> anyhow::Result<bool> {
        let Some(mut row) = self.get_session(user_id, session_id)? else {
            return Ok(false);
        };
        let index_key = session_updated_key(&row.user_id, row.updated_at, &row.id);
        row.deleted_at = Some(now_ms());
        row.online = false;
        let bytes = encode_session(&row)?;
        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            sessions.insert(row.id.as_str(), bytes.as_slice())?;
            by_user_updated.remove(index_key.as_str())?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// Agent-initiated soft delete fenced by `writer`.
    ///
    /// Reads the row and its fence in one write transaction. A stale writer
    /// (below the stored one) is discarded. An `AgentRemoved` tombstone is
    /// written with `generation + 1`; `UserDeleted` and `LegacyDeleted` rows
    /// (and rows already carrying an `AgentRemoved` tombstone) report
    /// [`SessionDeleteOutcome::AlreadyDeleted`] and are never rewritten.
    pub fn soft_delete_session_if_current(
        &self,
        user_id: &str,
        writer: SessionWriter,
        session_id: &str,
    ) -> anyhow::Result<SessionDeleteOutcome> {
        let txn = self.db.begin_write()?;
        let stored = read_session_and_writer(&txn, session_id)?;
        let stored_writer = match stored.writer {
            Some(bytes) => match decode_writer_row(&bytes) {
                Ok(row) => row,
                Err(_) => {
                    return Ok(SessionDeleteOutcome::Discarded(
                        SessionDiscardReason::CorruptWriter,
                    ));
                }
            },
            None => SessionWriterRow::default(),
        };
        let Some(session_bytes) = stored.session else {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        };
        let mut row = match decode_session(&session_bytes) {
            Ok(row) => row,
            Err(_) => {
                return Ok(SessionDeleteOutcome::Discarded(
                    SessionDiscardReason::CorruptSession,
                ));
            }
        };
        if row.user_id != user_id {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        }
        match stored_writer.tombstone_reason() {
            Some(TombstoneReason::AgentRemoved)
            | Some(TombstoneReason::UserDeleted)
            | Some(TombstoneReason::LegacyDeleted) => {
                return Ok(SessionDeleteOutcome::AlreadyDeleted)
            }
            None => {}
        }
        // A row soft-deleted before fences existed counts as deleted too.
        if stored_writer.tombstone.is_none() && row.deleted_at.is_some() {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        }
        if writer < stored_writer.writer() {
            return Ok(SessionDeleteOutcome::Discarded(
                SessionDiscardReason::StaleWriter,
            ));
        }

        let now = now_ms();
        row.deleted_at = Some(now);
        row.online = false;
        let generation = stored_writer.generation.saturating_add(1);
        let fence = SessionWriterRow {
            writer_epoch: writer.writer_epoch,
            connection_id: writer.connection_id,
            generation,
            tombstone: Some(SessionTombstone {
                reason: TombstoneReason::AgentRemoved,
                at_generation: generation,
                writer_epoch: writer.writer_epoch,
                connection_id: writer.connection_id,
                deleted_at_ms: now,
            }),
        };
        let index_key = session_updated_key(&row.user_id, row.updated_at, &row.id);
        let bytes = encode_session(&row)?;
        let fence_bytes = encode_writer_row(&fence)?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            sessions.insert(row.id.as_str(), bytes.as_slice())?;
        }
        {
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            by_user_updated.remove(index_key.as_str())?;
        }
        {
            let mut writers = txn.open_table(SESSION_WRITERS)?;
            writers.insert(row.id.as_str(), fence_bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(SessionDeleteOutcome::Deleted {
            row: Box::new(row),
            writer: fence,
        })
    }

    /// User-initiated soft delete. Sticky and not writer-comparable: it
    /// upgrades an `AgentRemoved` tombstone to `UserDeleted` (so no agent write
    /// can revive the row) and is idempotent against an existing
    /// `UserDeleted` tombstone. A corrupt writer fence is repaired into a
    /// `UserDeleted` one instead of failing the delete.
    pub fn soft_delete_session_by_user(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> anyhow::Result<SessionDeleteOutcome> {
        let txn = self.db.begin_write()?;
        let stored = read_session_and_writer(&txn, session_id)?;
        let Some(session_bytes) = stored.session else {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        };
        let mut row = match decode_session(&session_bytes) {
            Ok(row) => row,
            Err(_) => {
                return Ok(SessionDeleteOutcome::Discarded(
                    SessionDiscardReason::CorruptSession,
                ));
            }
        };
        if row.user_id != user_id {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        }
        let stored_writer = match stored.writer {
            Some(bytes) => decode_writer_row(&bytes).unwrap_or_default(),
            None => SessionWriterRow::default(),
        };
        if stored_writer.tombstone_reason() == Some(TombstoneReason::UserDeleted) {
            return Ok(SessionDeleteOutcome::AlreadyDeleted);
        }

        let now = now_ms();
        // Upgrading an AgentRemoved tombstone (or adopting a legacy delete)
        // keeps the original deletion timestamp.
        let deleted_at = row.deleted_at.unwrap_or(now);
        row.deleted_at = Some(deleted_at);
        row.online = false;
        let generation = stored_writer.generation.saturating_add(1);
        let fence = SessionWriterRow {
            writer_epoch: stored_writer.writer_epoch,
            connection_id: stored_writer.connection_id,
            generation,
            tombstone: Some(SessionTombstone {
                reason: TombstoneReason::UserDeleted,
                at_generation: generation,
                writer_epoch: stored_writer.writer_epoch,
                connection_id: stored_writer.connection_id,
                deleted_at_ms: deleted_at,
            }),
        };
        let index_key = session_updated_key(&row.user_id, row.updated_at, &row.id);
        let bytes = encode_session(&row)?;
        let fence_bytes = encode_writer_row(&fence)?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            sessions.insert(row.id.as_str(), bytes.as_slice())?;
        }
        {
            let mut by_user_updated = txn.open_table(SESSIONS_BY_USER_UPDATED)?;
            by_user_updated.remove(index_key.as_str())?;
        }
        {
            let mut writers = txn.open_table(SESSION_WRITERS)?;
            writers.insert(row.id.as_str(), fence_bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(SessionDeleteOutcome::Deleted {
            row: Box::new(row),
            writer: fence,
        })
    }

    pub fn mark_sessions_offline(
        &self,
        user_id: &str,
        session_ids: &[String],
    ) -> anyhow::Result<()> {
        if session_ids.is_empty() {
            return Ok(());
        }
        let read = self.db.begin_read()?;
        let sessions = read.open_table(SESSIONS)?;
        let mut rows = Vec::new();
        for id in session_ids {
            if let Some(value) = sessions.get(id.as_str())? {
                let mut row: SessionRow = decode_session(value.value())?;
                if row.user_id == user_id && row.online {
                    row.online = false;
                    rows.push(row);
                }
            }
        }
        drop(sessions);
        drop(read);
        if rows.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            for row in rows {
                let bytes = encode_session(&row)?;
                sessions.insert(row.id.as_str(), bytes.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Conditional offline mark fenced by `writer`.
    ///
    /// All ids are judged inside one write transaction. A row that carries any
    /// tombstone (or a `deleted_at` recorded before writer fences existed) is
    /// skipped untouched; a writer below the stored one is skipped; every other
    /// row is persisted offline and its fence claimed to `writer` with
    /// `generation + 1`, even when the row was already offline so a later stale
    /// write still loses. A bad `SESSIONS` row is skipped and counted; a bad
    /// writer fence is never adopted (agent writes fail closed).
    pub fn mark_sessions_offline_if_current(
        &self,
        user_id: &str,
        writer: SessionWriter,
        session_ids: &[String],
    ) -> anyhow::Result<SessionOfflineReport> {
        let mut report = SessionOfflineReport::default();
        if session_ids.is_empty() {
            return Ok(report);
        }
        let txn = self.db.begin_write()?;
        for id in session_ids {
            mark_one_session_offline(&txn, Some(user_id), writer, id, &mut report)?;
        }
        txn.commit()?;
        Ok(report)
    }

    pub fn mark_all_sessions_offline(&self) -> anyhow::Result<()> {
        let read = self.db.begin_read()?;
        let sessions = read.open_table(SESSIONS)?;
        let mut rows = Vec::new();
        for item in sessions.iter()? {
            let (_, value) = item?;
            let row: SessionRow = decode_session(value.value())?;
            if row.online {
                rows.push(row);
            }
        }
        drop(sessions);
        drop(read);
        if rows.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            for mut row in rows {
                row.online = false;
                let bytes = encode_session(&row)?;
                sessions.insert(row.id.as_str(), bytes.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    pub fn mark_device_sessions_offline(&self, device_id: &str) -> anyhow::Result<()> {
        // Read and write in ONE transaction: a concurrent fenced upsert
        // between the old read and write snapshot would otherwise be
        // overwritten by the stale row.
        let txn = self.db.begin_write()?;
        let ids = {
            let index = txn.open_table(SESSIONS_BY_DEVICE)?;
            prefix_values(&index, &format!("{device_id}\0"))?
        };
        {
            let mut sessions = txn.open_table(SESSIONS)?;
            for id in ids {
                let Some(value) = sessions.get(id.as_str())? else {
                    continue;
                };
                let mut row: SessionRow = decode_session(value.value())?;
                drop(value);
                if row.online {
                    row.online = false;
                    let bytes = encode_session(&row)?;
                    sessions.insert(row.id.as_str(), bytes.as_slice())?;
                }
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Conditional device cleanup fenced by `writer`.
    ///
    /// Collects the device's session ids from `SESSIONS_BY_DEVICE` and judges
    /// each row like [`Self::mark_sessions_offline_if_current`], all inside one
    /// write transaction. A cleanup from a superseded connection therefore
    /// cannot take a row a newer connection already owns offline.
    pub fn mark_device_sessions_offline_if_current(
        &self,
        device_id: &str,
        writer: SessionWriter,
    ) -> anyhow::Result<SessionOfflineReport> {
        let txn = self.db.begin_write()?;
        let ids = {
            let index = txn.open_table(SESSIONS_BY_DEVICE)?;
            prefix_values(&index, &format!("{device_id}\0"))?
        };
        let mut report = SessionOfflineReport::default();
        if ids.is_empty() {
            return Ok(report);
        }
        for id in &ids {
            mark_one_session_offline(&txn, None, writer, id, &mut report)?;
        }
        txn.commit()?;
        Ok(report)
    }

    pub fn audit(&self, user_id: Option<&str>, action: &str, detail: Option<&str>) {
        let row = serde_json::json!({
            "userId": user_id,
            "action": action,
            "detail": detail,
            "createdAt": now_ms(),
        });
        let Ok(bytes) = serde_json::to_vec(&row) else {
            return;
        };
        let key = format!("{:020}\0{}", now_ms(), Uuid::new_v4());
        if let Ok(txn) = self.db.begin_write() {
            if let Ok(mut table) = txn.open_table(AUDIT) {
                let _ = table.insert(key.as_str(), bytes.as_slice());
            }
            let _ = txn.commit();
        }
    }
}

fn encode_session(row: &SessionRow) -> anyhow::Result<Vec<u8>> {
    Ok(bincode::serialize(row)?)
}

fn decode_session(bytes: &[u8]) -> anyhow::Result<SessionRow> {
    // Read databases written before the compact bincode row format.
    bincode::deserialize(bytes)
        .or_else(|_| serde_json::from_slice(bytes))
        .map_err(Into::into)
}

/// Decode one `SESSIONS` row for the catalog, skipping (and warning about)
/// an undecodable row instead of failing the whole listing. Corrupt rows stay
/// untouched and keep failing closed when addressed directly.
fn decode_session_or_skip(session_id: &str, bytes: &[u8]) -> Option<SessionRow> {
    match decode_session(bytes) {
        Ok(row) => Some(row),
        Err(error) => {
            tracing::warn!(
                session_id,
                "skipping undecodable session row in catalog: {error}"
            );
            None
        }
    }
}

/// Raw values read back from a write transaction, kept as bytes so the table
/// handles can be dropped before the caller opens the same tables for writing.
struct StoredSessionRows {
    session: Option<Vec<u8>>,
    writer: Option<Vec<u8>>,
}

/// Read the raw `SESSIONS` and `SESSION_WRITERS` values for one id inside a
/// write transaction. Bytes are copied out so both table handles are dropped
/// before the caller opens the same tables for writing (redb allows one table
/// handle per table per transaction).
fn read_session_and_writer(
    txn: &redb::WriteTransaction,
    session_id: &str,
) -> anyhow::Result<StoredSessionRows> {
    let session = {
        let sessions = txn.open_table(SESSIONS)?;
        let value = sessions.get(session_id)?;
        value.map(|value| value.value().to_vec())
    };
    let writer = {
        let writers = txn.open_table(SESSION_WRITERS)?;
        let value = writers.get(session_id)?;
        value.map(|value| value.value().to_vec())
    };
    Ok(StoredSessionRows { session, writer })
}

/// Apply one fenced offline mark inside `txn` and tally it into `report`.
///
/// Table handles are opened and dropped per row so the same transaction can
/// both read the stored row/fence and rewrite them. `owner` restricts the mark
/// to rows of one user; device cleanup passes `None` because
/// `SESSIONS_BY_DEVICE` already scopes the ids.
fn mark_one_session_offline(
    txn: &redb::WriteTransaction,
    owner: Option<&str>,
    writer: SessionWriter,
    session_id: &str,
    report: &mut SessionOfflineReport,
) -> anyhow::Result<()> {
    let session_bytes = {
        let sessions = txn.open_table(SESSIONS)?;
        let value = sessions.get(session_id)?;
        value.map(|value| value.value().to_vec())
    };
    let Some(session_bytes) = session_bytes else {
        report.missing += 1;
        return Ok(());
    };
    let mut row = match decode_session(&session_bytes) {
        Ok(row) => row,
        Err(_) => {
            report.corrupt += 1;
            return Ok(());
        }
    };
    if let Some(owner) = owner {
        if row.user_id != owner {
            report.missing += 1;
            return Ok(());
        }
    }
    let writer_bytes = {
        let writers = txn.open_table(SESSION_WRITERS)?;
        let value = writers.get(session_id)?;
        value.map(|value| value.value().to_vec())
    };
    let stored_writer = match writer_bytes {
        Some(bytes) => match decode_writer_row(&bytes) {
            Ok(row) => row,
            Err(_) => {
                // Fail closed: never adopt a fence we cannot compare against.
                report.corrupt += 1;
                return Ok(());
            }
        },
        None => SessionWriterRow::default(),
    };
    // Any tombstone holds (and so does a pre-fence soft delete, which the
    // conditional upsert adopts as `LegacyDeleted`): never touch a deleted row.
    if stored_writer.tombstone.is_some() || row.deleted_at.is_some() {
        report.skipped_deleted += 1;
        return Ok(());
    }
    if writer < stored_writer.writer() {
        report.skipped_stale += 1;
        return Ok(());
    }

    let was_online = row.online;
    row.online = false;
    let generation = stored_writer.generation.saturating_add(1);
    let fence = SessionWriterRow {
        writer_epoch: writer.writer_epoch,
        connection_id: writer.connection_id,
        generation,
        tombstone: None,
    };
    let bytes = encode_session(&row)?;
    let fence_bytes = encode_writer_row(&fence)?;
    {
        let mut sessions = txn.open_table(SESSIONS)?;
        sessions.insert(session_id, bytes.as_slice())?;
    }
    {
        let mut writers = txn.open_table(SESSION_WRITERS)?;
        writers.insert(session_id, fence_bytes.as_slice())?;
    }
    if was_online {
        report.changed += 1;
    } else {
        report.claimed += 1;
    }
    Ok(())
}

/// Build a catalog row from `descriptor`, merging fields the descriptor did
/// not report from `previous`. Used by the fenced upsert; the legacy
/// unconditional upsert keeps its historical construction (test-only now).
fn merge_session_row(
    user_id: &str,
    device_id: &str,
    descriptor: &SessionDescriptor,
    online: bool,
    previous: Option<&SessionRow>,
    now: i64,
) -> SessionRow {
    let model = descriptor.model.as_ref();
    SessionRow {
        id: format!("{device_id}:{}", descriptor.id),
        user_id: user_id.to_owned(),
        device_id: device_id.to_owned(),
        local_id: descriptor.id.clone(),
        session_id: descriptor
            .session_id
            .clone()
            .or_else(|| previous.and_then(|row| row.session_id.clone())),
        has_pending_ui_request: descriptor
            .has_pending_ui_request
            .or_else(|| previous.and_then(|row| row.has_pending_ui_request)),
        last_activity_at: descriptor
            .last_activity_at
            .or_else(|| previous.and_then(|row| row.last_activity_at)),
        label: descriptor
            .label
            .clone()
            .or_else(|| previous.and_then(|row| row.label.clone())),
        kind: descriptor
            .kind
            .clone()
            .or_else(|| previous.map(|row| row.kind.clone()))
            .unwrap_or_else(|| "parent".to_owned()),
        cwd: descriptor
            .cwd
            .clone()
            .or_else(|| previous.and_then(|row| row.cwd.clone())),
        model_provider: model
            .map(|model| model.provider.clone())
            .or_else(|| previous.and_then(|row| row.model_provider.clone())),
        model_id: model
            .map(|model| model.id.clone())
            .or_else(|| previous.and_then(|row| row.model_id.clone())),
        model_name: model
            .and_then(|model| model.name.clone())
            .or_else(|| previous.and_then(|row| row.model_name.clone())),
        thinking_level: descriptor
            .thinking_level
            .clone()
            .or_else(|| previous.and_then(|row| row.thinking_level.clone())),
        is_streaming: descriptor
            .is_streaming
            .unwrap_or_else(|| previous.is_some_and(|row| row.is_streaming)),
        is_compacting: descriptor
            .is_compacting
            .unwrap_or_else(|| previous.is_some_and(|row| row.is_compacting)),
        message_count: descriptor
            .message_count
            .unwrap_or_else(|| previous.map(|row| row.message_count).unwrap_or(0)),
        last_error: descriptor
            .last_error
            .clone()
            .or_else(|| previous.and_then(|row| row.last_error.clone())),
        online,
        created_at: previous.map(|row| row.created_at).unwrap_or(now),
        updated_at: now,
        last_seen_at: Some(now),
        deleted_at: previous.and_then(|row| row.deleted_at),
    }
}

fn prefix_values(
    table: &impl ReadableTable<&'static str, &'static str>,
    prefix: &str,
) -> anyhow::Result<Vec<String>> {
    let upper = format!("{prefix}\u{10FFFF}");
    let mut values = Vec::new();
    for item in table.range::<&str>(prefix..upper.as_str())? {
        let (key, value) = item?;
        if key.value().starts_with(prefix) {
            values.push(value.value().to_owned());
        }
    }
    Ok(values)
}

fn session_updated_key(user_id: &str, updated_at: i64, session_id: &str) -> String {
    format!("{user_id}\0{updated_at:020}\0{session_id}")
}

fn build_session_row(
    user_id: &str,
    device_id: &str,
    descriptor: &SessionDescriptor,
    online: bool,
    created_at: i64,
    updated_at: i64,
) -> SessionRow {
    let model = descriptor.model.as_ref();
    SessionRow {
        id: format!("{device_id}:{}", descriptor.id),
        user_id: user_id.to_owned(),
        device_id: device_id.to_owned(),
        local_id: descriptor.id.clone(),
        session_id: descriptor.session_id.clone(),
        has_pending_ui_request: descriptor.has_pending_ui_request,
        last_activity_at: descriptor.last_activity_at,
        label: descriptor.label.clone(),
        kind: descriptor
            .kind
            .clone()
            .unwrap_or_else(|| "parent".to_owned()),
        cwd: descriptor.cwd.clone(),
        model_provider: model.map(|model| model.provider.clone()),
        model_id: model.map(|model| model.id.clone()),
        model_name: model.and_then(|model| model.name.clone()),
        thinking_level: descriptor.thinking_level.clone(),
        is_streaming: descriptor.is_streaming.unwrap_or(false),
        is_compacting: descriptor.is_compacting.unwrap_or(false),
        message_count: descriptor.message_count.unwrap_or(0),
        last_error: descriptor.last_error.clone(),
        online,
        created_at,
        updated_at,
        last_seen_at: Some(updated_at),
        deleted_at: None,
    }
}

fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

fn ensure_private_file(path: &Path) -> anyhow::Result<()> {
    if path.exists() {
        return set_private_permissions(path);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.sync_all()?;
    Ok(())
}

fn create_private_secret(path: &Path, secret: &str) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(secret.as_bytes())?;
    file.sync_all()?;
    set_private_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path)?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Windows has no `chmod`; restricting these files needs a protected DACL,
/// which this crate cannot express without `windows-sys` and an `unsafe` module
/// (`[lints.rust] unsafe_code = "deny"`). The files therefore keep whatever
/// ACL they inherit from the data directory.
///
/// That is safe only when the data directory is already user-private (the
/// normal per-user location). A server started with `--data-dir` inside a
/// shared or world-readable directory stores the pepper and the token database
/// with those wider permissions, so this says so once instead of silently
/// reporting success.
#[cfg(not(unix))]
fn set_private_permissions(path: &Path) -> anyhow::Result<()> {
    use std::sync::Once;
    static WARNED: Once = Once::new();
    WARNED.call_once(|| {
        eprintln!(
            "pir-phone-server: private file permissions are not enforced on this platform;              {} relies on the data directory's ACLs",
            path.display()
        );
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("pir-phone-store-{tag}-{}", Uuid::new_v4()));
        let store = Store::open(&dir).expect("open store");
        (store, dir)
    }

    fn descriptor(id: &str) -> SessionDescriptor {
        SessionDescriptor {
            id: id.to_owned(),
            label: Some(format!("{id} label")),
            ..SessionDescriptor::default()
        }
    }

    /// `SessionBatchReport::discarded_deleted_ids` must name every descriptor
    /// the batch refused because the row is deleted -- both an explicit
    /// `UserDeleted` tombstone and a pre-fence legacy delete adopted as a
    /// `LegacyDeleted` tombstone during the batch. Agent hello relies on those
    /// ids to drop the registry rows `register_device` just inserted.
    #[test]
    fn batch_report_lists_deleted_ids_it_discarded() -> anyhow::Result<()> {
        let (store, dir) = temp_store("batch-deleted-ids");
        let user = store.create_user("alice", None)?;
        let device_id = "device-1";

        let live = descriptor("live");
        let user_deleted = descriptor("user-deleted");
        let legacy = descriptor("legacy");

        // Seed every row exactly as the first relay connection would.
        for descriptor in [&live, &user_deleted, &legacy] {
            let outcome = store.upsert_session_if_current(
                &user.id,
                device_id,
                store.writer(1),
                descriptor,
                true,
            )?;
            assert!(
                matches!(outcome, SessionWriteOutcome::Written { .. }),
                "seed upsert must land: {outcome:?}"
            );
        }

        // One row is user-deleted (sticky `UserDeleted` tombstone)...
        let deleted =
            store.soft_delete_session_by_user(&user.id, &format!("{device_id}:user-deleted"))?;
        assert!(
            matches!(deleted, SessionDeleteOutcome::Deleted { .. }),
            "{deleted:?}"
        );
        // ...and one is a legacy delete: `deleted_at` set by the unconditional
        // path, no tombstone, so the batch adopts it as `LegacyDeleted`.
        assert!(store.soft_delete_session(&user.id, &format!("{device_id}:legacy"))?);

        let report = store.upsert_sessions_batch_if_current(
            &user.id,
            device_id,
            store.writer(2),
            &[live, user_deleted, legacy],
            true,
        )?;

        assert_eq!(
            report.written, 1,
            "only the live row may be rewritten: {report:?}"
        );
        assert_eq!(report.discarded_deleted, 2, "{report:?}");
        assert_eq!(
            report.discarded_deleted_ids,
            vec![
                format!("{device_id}:user-deleted"),
                format!("{device_id}:legacy"),
            ],
            "the report must name the deleted rows in descriptor order"
        );
        for id in &report.discarded_deleted_ids {
            assert!(
                store.get_session(&user.id, id)?.is_none(),
                "{id} must stay deleted in the catalog"
            );
        }

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    /// The HTTP device revoke fences its offline cleanup with the maximum
    /// connection id of the current store epoch. A status frame already in
    /// flight on the still-open connection (`writer(5)`) carries a lower
    /// writer, so its upsert must be discarded instead of flipping the row
    /// back to `online = true` after the device left the registry.
    #[test]
    fn admin_offline_mark_fences_out_the_live_connection() -> anyhow::Result<()> {
        let (store, dir) = temp_store("device-offline-fence");
        let user = store.create_user("alice", None)?;
        let device_id = "device-1";
        let session_id = format!("{device_id}:s1");
        let session = descriptor("s1");

        let seeded = store.upsert_session_if_current(
            &user.id,
            device_id,
            store.writer(5),
            &session,
            true,
        )?;
        assert!(
            matches!(seeded, SessionWriteOutcome::Written { .. }),
            "{seeded:?}"
        );

        // Admin revoke cleanup: current epoch, maximum connection id.
        let report =
            store.mark_device_sessions_offline_if_current(device_id, store.writer(u64::MAX))?;
        assert_eq!(report.changed, 1, "{report:?}");
        assert!(
            !store
                .get_session(&user.id, &session_id)?
                .expect("row")
                .online,
            "the admin mark persists the row offline"
        );

        // The live connection's in-flight status frame can no longer win.
        let stale = store.upsert_session_if_current(
            &user.id,
            device_id,
            store.writer(5),
            &session,
            true,
        )?;
        assert!(
            matches!(
                stale,
                SessionWriteOutcome::Discarded(SessionDiscardReason::StaleWriter)
            ),
            "a pre-revoke writer must be discarded as stale: {stale:?}"
        );
        assert!(
            !store
                .get_session(&user.id, &session_id)?
                .expect("row")
                .online,
            "the admin offline mark must hold"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    /// The server secret has exactly one loader (`Store::open`): the file is
    /// created once, every reopen reads the same bytes, and token hashes stay
    /// stable. `Config` keeps no copy of it (a second loader with a different
    /// failure mode used to live there and was never read for hashing).
    #[test]
    fn secret_is_created_once_and_reused_by_every_open() -> anyhow::Result<()> {
        let (store, dir) = temp_store("secret-single-loader");
        let on_disk = std::fs::read_to_string(dir.join("secret"))?;
        assert_eq!(store.pepper, on_disk.trim());
        assert!(
            store.pepper.len() >= 32,
            "the created secret must satisfy the minimum length"
        );
        let pepper = store.pepper.clone();
        drop(store);

        let reopened = Store::open(&dir)?;
        assert_eq!(reopened.pepper, pepper, "reopen must reuse the file bytes");
        assert_eq!(
            hash_token(&reopened.pepper, "token"),
            hash_token(&pepper, "token"),
            "the same secret must produce the same token hash"
        );

        drop(reopened);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
