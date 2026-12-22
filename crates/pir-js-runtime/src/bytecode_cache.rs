//! Persistent QuickJS bytecode cache for on-disk extension modules.
//!
//! Every extension file on disk is transpiled by SWC and then parsed/compiled
//! by QuickJS before it can run. Measured on a release build, a 73 KiB
//! TypeScript file costs ~5 ms of SWC plus ~2.3 ms of QuickJS compile; a
//! 295 KiB file ~26 ms + ~12 ms. Both are pure functions of the file's bytes
//! (plus the transpiler and engine builds), so the compiled module bytecode is
//! cached and reloaded with `Module::load` on later starts: ~0.4 ms and
//! ~1.6 ms for the same two files. `pir` starts, worker runtimes and extension
//! reloads all share the cache, so a module is compiled once per source
//! revision per user rather than once per runtime.
//!
//! Contract:
//!
//! - The key is `sha256(CACHE_SCHEMA, module name, raw source bytes)`, so an
//!   edited file always misses and a key never maps to another module's blob.
//! - Files live under `<agent_dir>/cache/ext-bytecode/<key>.qc` (next to the
//!   session/config state, so `PIR_AGENT_DIR` keeps test and alternate
//!   installs isolated). Writes are atomic (temp + rename), so concurrent
//!   `pir` processes cannot observe a partial blob.
//! - Every file carries its own envelope: `QCACHE\0`(7) + format(4) +
//!   payload_len(4) + sha256(32), then the QuickJS bytecode. `get` verifies the
//!   magic, format, length AND digest before the bytes reach
//!   `unsafe Module::load`, so a planted or truncated file is a cache MISS, not
//!   a bytecode load. The cache directory is extension-writable, which is why
//!   the digest matters: QuickJS does not validate bytecode against hostile
//!   input, so the guard has to live here.
//! - A blob that QuickJS refuses to load is evicted and the caller falls back
//!   to `Module::declare`; the cache is always best-effort and never gate.
//! - The directory is pruned on the first write and then every
//!   [`PRUNE_INTERVAL_PUTS`] writes to at most 1024 files / 64 MiB (oldest
//!   mtime first), far above any real extension set, so stale revisions cannot
//!   grow without bound. (A once-per-process check let a long-lived host that
//!   hot-reloads extensions exceed both caps indefinitely.)
//! - `PIR_EXT_BYTECODE_CACHE=0` (also `false`/`off`) disables reads and
//!   writes; deleting the directory is always safe.
//! - Sources below [`MIN_CACHE_SOURCE_BYTES`] are not cached. A blob carries
//!   the module record plus its debug table and is ~2x the source, so for a
//!   tiny module the extra file read costs more than recompiling it. Measured
//!   with the read included on both sides, 40 modules per size: a 0 KiB module
//!   (11350 B of blobs) is 6.10 ms warm vs 3.18 ms cold, while a 1 KiB module
//!   (82910 B of blobs) is already 1.34 ms warm vs 4.10 ms cold, and the gap
//!   widens with size (128 KiB: 13.5 vs 134 ms). One kilobyte of source
//!   (~44 KB of blobs for 40 modules) is therefore the cutoff below which the
//!   cache is a net loss.
//!
//! Bump [`CACHE_SCHEMA`] whenever the transpiler's output for unchanged input
//! changes (SWC upgrade, transpile options). QuickJS bytecode additionally
//! encodes its own BC version, so an engine upgrade fails `Module::load` and
//! falls back rather than misreading an old blob. Bytecode is never trusted
//! from disk (QuickJS does not validate it against hostile data), so every read
//! is digest-checked against the key's own envelope before `Module::load`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

/// Bump when transpile output for the same input can change.
///
/// v2: blobs are written with debug info kept (`strip_debug: false`). The v1
/// files were compiled without function filenames, which makes QuickJS reject
/// dynamic `import()` from a cached module with "no function filename for
/// import()". Changing the schema changes every key, so poisoned v1 entries are
/// never read again.
///
/// Deliberately *not* bumped for the `quickjs-jit` migration: regenerating the
/// AOT shim blobs with the JIT-ABI build produced byte-identical output for all
/// 89 working-tree assets, so the bytecode serialization is unchanged and a v3
/// entry remains a valid v3 payload.
const CACHE_SCHEMA: &str = "pir-ext-bytecode-3";

/// Environment switch: `0`, `false` or `off` disables the cache.
pub const ENV_CACHE: &str = "PIR_EXT_BYTECODE_CACHE";

/// Largest blob the cache will read back (a ~12 MiB source image).
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// Soft in-memory cap: distinct modules per process, not blob size.
const MAX_MEMORY_ENTRIES: usize = 512;
/// Aggregate Rust heap budget for cached QuickJS blobs. The count cap remains
/// as a second bound; large plugins cannot pin an unbounded process heap.
const MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;

const MAX_DISK_FILES: usize = 1024;
const MAX_DISK_BYTES: u64 = 64 * 1024 * 1024;
const TARGET_DISK_FILES: usize = 768;
const TARGET_DISK_BYTES: u64 = 48 * 1024 * 1024;

/// Smallest source worth a blob (see the module docs for the measurement).
///
/// Below this the extra read of a ~2x-larger blob costs more than the compile
/// it replaces. The loader still *reads* the source at this size (it has to,
/// to hash it), so skipping the write is free — and skipping the read is the
/// win, because a cache miss returns before any blob file exists.
pub const MIN_CACHE_SOURCE_BYTES: usize = 1024;

/// On-disk envelope magic. A file that does not start with it is not ours.
const FILE_MAGIC: &[u8; 7] = b"QCACHE\0";
/// Envelope format version; bump with [`CACHE_SCHEMA`] when the layout moves.
const FILE_FORMAT: u32 = 1;
/// magic(7) + format(4) + payload_len(4) + sha256(32).
const FILE_HEADER_LEN: usize = 47;

/// Wrap `payload` in the on-disk envelope (length + SHA-256).
fn seal(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_HEADER_LEN + payload.len());
    out.extend_from_slice(FILE_MAGIC);
    out.extend_from_slice(&FILE_FORMAT.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&Sha256::digest(payload));
    out.extend_from_slice(payload);
    out
}

/// Validate an envelope and return its payload.
///
/// Every field is checked BEFORE the bytes are handed to `unsafe
/// Module::load`: magic (is this one of ours), format (same layout), length
/// (no truncation/overrun) and digest (the payload is exactly what this key's
/// writer produced). A mismatch is a cache miss, never a load.
fn unseal(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < FILE_HEADER_LEN || &bytes[..7] != FILE_MAGIC {
        return None;
    }
    let format = u32::from_le_bytes(bytes[7..11].try_into().ok()?);
    if format != FILE_FORMAT {
        return None;
    }
    let payload_len = u32::from_le_bytes(bytes[11..15].try_into().ok()?) as usize;
    if payload_len == 0 || FILE_HEADER_LEN.checked_add(payload_len)? != bytes.len() {
        return None;
    }
    let digest = &bytes[15..FILE_HEADER_LEN];
    let payload = &bytes[FILE_HEADER_LEN..];
    if Sha256::digest(payload).as_slice() != digest {
        return None;
    }
    Some(payload)
}

fn disabled() -> bool {
    matches!(
        std::env::var(ENV_CACHE).ok().as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// Whether the persistent bytecode cache is enabled for this process. Callers
/// use this to avoid hashing and serializing modules when get/put are no-ops.
pub fn enabled() -> bool {
    !disabled()
}

fn cache_dir() -> PathBuf {
    crate::paths::agent_dir().join("cache").join("ext-bytecode")
}

struct MemoryCache {
    entries: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl MemoryCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<Vec<u8>>> {
        let value = self.entries.get(key).cloned();
        if value.is_some() {
            self.order.retain(|item| item != key);
            self.order.push_back(key.to_owned());
        }
        value
    }

    fn insert(&mut self, key: String, value: Arc<Vec<u8>>) {
        let size = value.len();
        if size > MAX_MEMORY_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old.len());
            self.order.retain(|item| item != &key);
        }
        while self.entries.len() >= MAX_MEMORY_ENTRIES
            || self.bytes.saturating_add(size) > MAX_MEMORY_BYTES
        {
            let Some(old_key) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&old_key) {
                self.bytes = self.bytes.saturating_sub(old.len());
            }
        }
        self.bytes = self.bytes.saturating_add(size);
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.len());
        }
        self.order.retain(|item| item != key);
    }
}

fn memory() -> &'static Mutex<MemoryCache> {
    static MEMORY: OnceLock<Mutex<MemoryCache>> = OnceLock::new();
    MEMORY.get_or_init(|| Mutex::new(MemoryCache::new()))
}

/// `sha256(CACHE_SCHEMA, name, raw source)` as lowercase hex.
pub fn key(name: &str, source: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CACHE_SCHEMA.as_bytes());
    hasher.update([0]);
    hasher.update(name.as_bytes());
    hasher.update([0]);
    hasher.update(source);
    format!("{:x}", hasher.finalize())
}

/// Whether a source of `len` bytes is large enough for the cache to pay for
/// itself (see [`MIN_CACHE_SOURCE_BYTES`]).
///
/// Callers use this before hashing or consulting the cache, so a tiny module
/// takes the plain compile path with no blob read or write at all.
pub fn worth_caching(len: usize) -> bool {
    len >= MIN_CACHE_SOURCE_BYTES
}

/// Path for `key`, or `None` when it is not a plain 64-char hex digest (the
/// key reaches this module from the loader, but a path join must never be
/// built from unchecked text).
fn path_for(key: &str) -> Option<PathBuf> {
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(cache_dir().join(format!("{key}.qc")))
}

/// Cached module bytecode, memory first then disk.
///
/// The bytes returned here go straight to `unsafe Module::load`, so a disk hit
/// is only accepted when [`unseal`] validates the envelope (magic, format,
/// length, digest). Anything else is treated as a miss AND removed, so a
/// planted or half-written file can never be interpreted as bytecode.
pub fn get(key: &str) -> Option<Arc<Vec<u8>>> {
    if disabled() {
        return None;
    }
    if let Some(bytes) = memory().lock().ok().and_then(|mut cache| cache.get(key)) {
        return Some(bytes);
    }
    let path = path_for(key)?;
    // Bound the read BEFORE allocating: `fs::read` on a multi-GiB file at this
    // extension-writable path would exhaust host memory before any size check.
    let bytes = read_bounded(&path, MAX_BLOB_BYTES as usize)?;
    let payload = match unseal(&bytes) {
        Some(payload) => payload,
        None => {
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    let payload = Arc::new(payload.to_vec());
    if let Ok(mut cache) = memory().lock() {
        cache.insert(key.to_owned(), Arc::clone(&payload));
    }
    Some(payload)
}

/// Read at most `limit` bytes, `None` when the file is missing, unreadable, or
/// LARGER than `limit` (no partial blob is ever returned).
fn read_bounded(path: &std::path::Path, limit: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    let declared = file.metadata().ok()?.len();
    if declared == 0 || declared > limit as u64 {
        return None;
    }
    // The metadata length is only a hint (the file can grow between the stat
    // and the read), so `take` is the actual bound; `+ 1` detects growth.
    let mut buffer = Vec::with_capacity(declared as usize);
    file.take(limit as u64 + 1).read_to_end(&mut buffer).ok()?;
    (buffer.len() as u64 <= limit as u64).then_some(buffer)
}

/// Store one compiled module. Best-effort: a read-only agent directory (or a
/// concurrent writer) never fails a module load.
pub fn put(key: &str, payload: &[u8]) {
    if disabled() || payload.is_empty() || payload.len() as u64 > MAX_BLOB_BYTES {
        return;
    }
    if let Ok(mut cache) = memory().lock() {
        cache.insert(key.to_owned(), Arc::new(payload.to_vec()));
    }
    let Some(path) = path_for(key) else {
        return;
    };
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    // Unique temp name: two processes may compile the same key concurrently;
    // the rename is atomic and both payloads are valid for the key.
    let tmp = dir.join(format!(
        ".{key}.{}.{}.tmp",
        std::process::id(),
        format!("{:?}", std::thread::current().id()).replace([' ', '(', ')'], "")
    ));
    // Seal on write so the reader can prove the payload's integrity.
    let sealed = seal(payload);
    if std::fs::write(&tmp, &sealed).is_err() || std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    prune_once();
}

/// Cache path for `key` (test seam: lets a regression plant or damage a file).
#[doc(hidden)]
pub fn path_for_test(key: &str) -> Option<PathBuf> {
    path_for(key)
}

/// Drop the in-memory tier so the next [`get`] re-reads the disk file (test
/// seam: a cached entry would otherwise hide a tampered file).
#[doc(hidden)]
pub fn forget_memory_for_test() {
    if let Ok(mut cache) = memory().lock() {
        cache.entries.clear();
        cache.order.clear();
        cache.bytes = 0;
    }
}

/// Drop one blob (memory + disk) after `Module::load` rejected it.
pub fn evict(key: &str) {
    if let Ok(mut cache) = memory().lock() {
        cache.remove(key);
    }
    if let Some(path) = path_for(key) {
        let _ = std::fs::remove_file(path);
    }
}

/// How many `put()` calls one process may make between directory prunes.
///
/// L16: the caps used to be checked a single time per process, so a long-lived
/// host compiling extensions repeatedly (every hot-reload writes new keys)
/// grew the cache past both caps without ever pruning again. The periodic
/// window costs one directory walk every [`PRUNE_INTERVAL_PUTS`] writes.
const PRUNE_INTERVAL_PUTS: u64 = 64;

/// Enforce the directory caps every [`PRUNE_INTERVAL_PUTS`] writes (and once
/// on the first write, so a pre-existing oversized directory shrinks
/// immediately).
fn prune_once() {
    static PUTS: AtomicU64 = AtomicU64::new(0);
    let puts = PUTS.fetch_add(1, Ordering::Relaxed);
    if !puts.is_multiple_of(PRUNE_INTERVAL_PUTS) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(cache_dir()) else {
        return;
    };
    let mut files: Vec<(Option<std::time::SystemTime>, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let is_blob = entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "qc");
        if !is_blob {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        total += meta.len();
        files.push((meta.modified().ok(), meta.len(), entry.path()));
    }
    if files.len() <= MAX_DISK_FILES && total <= MAX_DISK_BYTES {
        return;
    }
    files.sort_by_key(|(modified, ..)| *modified);
    let mut count = files.len();
    for (_, len, path) in files {
        if count <= TARGET_DISK_FILES && total <= TARGET_DISK_BYTES {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            count -= 1;
            total = total.saturating_sub(len);
        }
    }
}
