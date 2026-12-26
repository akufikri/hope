//! Cache architecture basics (H16, `docs/CACHE-ARCH.md`).
//!
//! - Content-addressed keys: `derive_key(&inputs)` = BLAKE3 over a canonical
//!   JSON encoding of the complete declared inputs (adapter/toolchain/flags/
//!   ABI/variant/environment allowlist). `digest_bytes` = BLAKE3 of content.
//! - Singleflight per key: concurrent callers of `get_or_insert_with` for the
//!   same key run the builder once and share the committed object.
//! - Staging + atomic rename: bytes are written to a private staging file,
//!   the staged file's digest is re-read and verified, then renamed into
//!   `objects/<key>`; metadata is committed to SQLite `cache_entries`.
//! - Tamper detection: every hit re-hashes the object and compares with the
//!   stored digest; a mismatch invalidates the entry and reports
//!   `DigestMismatch` (never silently returns poisoned bytes).
//! - Leases prevent eviction of in-use entries; LRU eviction runs only under
//!   `PressureState::Normal` and is bounded by entry count, skipping leased
//!   entries.
//! - `recover_staging` removes orphaned staging files and metadata rows whose
//!   object file disappeared.
//!
//! This is intentionally minimal but real: callers can use it for artifacts or
//! metadata blobs; the Gradle build cache itself is still delegated to Gradle.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use hope_governor::PressureState;
use hope_state::{fsutil, CacheEntryRecord, Journal, StateError};

pub const CACHE_KEY_VERSION: &str = "v1";
pub const MAX_KEY_BYTES: usize = 128;
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheError {
    Io { path: PathBuf, message: String },
    State(String),
    InvalidKey(String),
    DigestMismatch {
        key: String,
        expected: String,
        actual: String,
    },
    Serialization(String),
}

impl CacheError {
    pub fn code(&self) -> &'static str {
        match self {
            CacheError::InvalidKey(_) => "HOPE_REQUEST_INVALID",
            CacheError::DigestMismatch { .. } => "HOPE_CACHE_CORRUPT",
            _ => "HOPE_INTERNAL",
        }
    }

    fn io(path: &Path, err: std::io::Error) -> CacheError {
        CacheError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CacheError::Io { path, message } => {
                write!(f, "cache I/O error at {}: {message}", path.display())
            }
            CacheError::State(message) => write!(f, "cache metadata error: {message}"),
            CacheError::InvalidKey(message) => write!(f, "invalid cache key: {message}"),
            CacheError::DigestMismatch {
                key,
                expected,
                actual,
            } => write!(
                f,
                "cache object {key} digest mismatch: expected {expected}, got {actual}"
            ),
            CacheError::Serialization(message) => write!(f, "cache key serialization: {message}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<StateError> for CacheError {
    fn from(err: StateError) -> Self {
        CacheError::State(err.to_string())
    }
}

/// BLAKE3 digest of `bytes`, encoded as `b3-<hex>`.
pub fn digest_bytes(bytes: &[u8]) -> String {
    format!("b3-{}", blake3::hash(bytes).to_hex())
}

/// Derives a content-addressed cache key from declared inputs. `serde_json`
/// object maps are sorted (BTreeMap) so equivalent input maps produce the same
/// canonical JSON regardless of insertion order.
pub fn derive_key(inputs: &Value) -> String {
    let canonical = serde_json::to_vec(inputs).unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(CACHE_KEY_VERSION.as_bytes());
    hasher.update(&[0u8]);
    hasher.update(&canonical);
    format!("b3-{}", hasher.finalize().to_hex())
}

pub fn validate_key(key: &str) -> Result<(), CacheError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(CacheError::InvalidKey(format!(
            "key length must be 1..={MAX_KEY_BYTES} bytes"
        )));
    }
    if key == "." || key == ".." {
        return Err(CacheError::InvalidKey("key must not be . or ..".into()));
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(CacheError::InvalidKey(format!(
            "key {key:?} contains characters outside [A-Za-z0-9_-]"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedObject {
    pub key: String,
    pub path: PathBuf,
    pub digest: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    pub entries: u64,
    pub total_bytes: u64,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvictionReport {
    /// True when pressure was not `Normal` and no eviction ran.
    pub pressure_refused: bool,
    pub entries_before: u64,
    pub entries_after: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub bytes_freed: u64,
    pub evicted: Vec<String>,
    pub skipped_leased: Vec<String>,
    pub expired_leases_purged: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingRecovery {
    pub staging_files_removed: u64,
    pub missing_objects_removed: u64,
}

pub struct Cache {
    root: PathBuf,
    objects_dir: PathBuf,
    staging_dir: PathBuf,
    journal: Arc<Journal>,
    max_bytes: u64,
    key_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

fn file_digest(path: &Path) -> Result<(String, u64), CacheError> {
    let mut file = File::open(path).map_err(|e| CacheError::io(path, e))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CacheError::io(path, e)),
        }
    }
    Ok((format!("b3-{}", hasher.finalize().to_hex()), total))
}

fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

impl Cache {
    /// Opens (creating if needed) private root/objects/staging directories and
    /// attaches the SQLite metadata journal.
    pub fn open(root: &Path, journal: Arc<Journal>, max_bytes: u64) -> Result<Cache, CacheError> {
        fsutil::ensure_private_dir(root).map_err(|e| CacheError::io(root, e))?;
        let root = fs::canonicalize(root).map_err(|e| CacheError::io(root, e))?;
        let objects_dir = root.join("objects");
        let staging_dir = root.join("staging");
        fsutil::ensure_private_dir(&objects_dir).map_err(|e| CacheError::io(&objects_dir, e))?;
        fsutil::ensure_private_dir(&staging_dir).map_err(|e| CacheError::io(&staging_dir, e))?;
        Ok(Cache {
            root,
            objects_dir,
            staging_dir,
            journal,
            max_bytes,
            key_locks: Mutex::new(HashMap::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.key_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn object_path(&self, key: &str) -> PathBuf {
        self.objects_dir.join(key)
    }

    fn invalidate(&self, key: &str) -> Result<(), CacheError> {
        let path = self.object_path(key);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(CacheError::io(&path, e)),
        }
        self.journal.delete_cache_entry(key)?;
        Ok(())
    }

    /// Looks up a cached object: verifies metadata + content digest. A tampered
    /// or truncated object is removed and reported as `DigestMismatch`.
    fn get_inner(&self, key: &str, now_ms: u64) -> Result<Option<CachedObject>, CacheError> {
        validate_key(key)?;
        let Some(entry) = self.journal.get_cache_entry(key)? else {
            return Ok(None);
        };
        let path = self.object_path(key);
        let meta = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => {
                self.invalidate(key)?;
                return Err(CacheError::DigestMismatch {
                    key: key.to_string(),
                    expected: entry.digest,
                    actual: "not a regular file".to_string(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Metadata without a blob: clean up and treat as a miss.
                self.journal.delete_cache_entry(key)?;
                return Ok(None);
            }
            Err(e) => return Err(CacheError::io(&path, e)),
        };
        if meta.len() != entry.size {
            let actual = format!("size:{}", meta.len());
            self.invalidate(key)?;
            return Err(CacheError::DigestMismatch {
                key: key.to_string(),
                expected: entry.digest,
                actual,
            });
        }
        let (digest, _size) = file_digest(&path)?;
        if digest != entry.digest {
            self.invalidate(key)?;
            return Err(CacheError::DigestMismatch {
                key: key.to_string(),
                expected: entry.digest,
                actual: digest,
            });
        }
        self.journal.touch_cache_entry(key, now_ms)?;
        Ok(Some(CachedObject {
            key: key.to_string(),
            path,
            digest: entry.digest,
            size: entry.size,
        }))
    }

    fn put_inner(&self, key: &str, bytes: &[u8], now_ms: u64) -> Result<CachedObject, CacheError> {
        validate_key(key)?;
        if bytes.is_empty() {
            return Err(CacheError::InvalidKey(
                "refusing to cache an empty object".to_string(),
            ));
        }
        let expected_digest = digest_bytes(bytes);
        // First committed writer wins: if a valid object already exists for
        // this key, return it unchanged (same declared inputs => same content;
        // nondeterministic content is resolved by the first commit).
        match self.get_inner(key, now_ms) {
            Ok(Some(existing)) => return Ok(existing),
            Ok(None) => {}
            Err(CacheError::DigestMismatch { .. }) => {
                // Corrupt existing entry was invalidated by get_inner.
            }
            Err(e) => return Err(e),
        }

        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let staging_path = self
            .staging_dir
            .join(format!("{key}.{}.{seq}.tmp", std::process::id()));
        let write_result = (|| -> Result<(), CacheError> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&staging_path)
                .map_err(|e| CacheError::io(&staging_path, e))?;
            file.write_all(bytes)
                .map_err(|e| CacheError::io(&staging_path, e))?;
            file.sync_all()
                .map_err(|e| CacheError::io(&staging_path, e))?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&staging_path);
            return Err(err);
        }

        // Verify the staged file digest before committing.
        let (staged_digest, staged_size) = match file_digest(&staging_path) {
            Ok(info) => info,
            Err(err) => {
                let _ = fs::remove_file(&staging_path);
                return Err(err);
            }
        };
        if staged_digest != expected_digest || staged_size != bytes.len() as u64 {
            let _ = fs::remove_file(&staging_path);
            return Err(CacheError::DigestMismatch {
                key: key.to_string(),
                expected: expected_digest,
                actual: staged_digest,
            });
        }

        let final_path = self.object_path(key);
        if let Err(err) = fs::rename(&staging_path, &final_path) {
            let _ = fs::remove_file(&staging_path);
            return Err(CacheError::io(&final_path, err));
        }
        let _ = fs::set_permissions(&final_path, fs::Permissions::from_mode(0o600));
        sync_dir(&self.objects_dir);

        let entry = CacheEntryRecord {
            key: key.to_string(),
            digest: expected_digest.clone(),
            size: bytes.len() as u64,
            last_access: now_ms,
        };
        if let Err(err) = self.journal.put_cache_entry(&entry) {
            // Metadata failed: do not leave an uncommitted blob behind.
            let _ = fs::remove_file(&final_path);
            return Err(err.into());
        }
        Ok(CachedObject {
            key: key.to_string(),
            path: final_path,
            digest: expected_digest,
            size: entry.size,
        })
    }

    /// Stores `bytes` under `key` and commits metadata. Returns the existing
    /// valid object when another writer committed the same key first.
    pub fn put_bytes(&self, key: &str, bytes: &[u8], now_ms: u64) -> Result<CachedObject, CacheError> {
        validate_key(key)?;
        let lock = self.lock_for(key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.put_inner(key, bytes, now_ms)
    }

    /// Returns a verified cached object, or `None` on a miss.
    pub fn get(&self, key: &str, now_ms: u64) -> Result<Option<CachedObject>, CacheError> {
        validate_key(key)?;
        let lock = self.lock_for(key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        self.get_inner(key, now_ms)
    }

    /// Returns verified cached bytes, or `None` on a miss.
    pub fn get_bytes(&self, key: &str, now_ms: u64) -> Result<Option<Vec<u8>>, CacheError> {
        validate_key(key)?;
        let lock = self.lock_for(key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(object) = self.get_inner(key, now_ms)? else {
            return Ok(None);
        };
        let bytes = fs::read(&object.path).map_err(|e| CacheError::io(&object.path, e))?;
        // Re-verify after reading to close the get->read tamper window.
        let actual = digest_bytes(&bytes);
        if actual != object.digest || bytes.len() as u64 != object.size {
            self.invalidate(key)?;
            return Err(CacheError::DigestMismatch {
                key: key.to_string(),
                expected: object.digest,
                actual,
            });
        }
        Ok(Some(bytes))
    }

    /// Singleflight: returns the cached object if present, otherwise runs
    /// `builder` exactly once across concurrent callers for the same key, stages
    /// + verifies + commits the result, and shares it with the waiting callers.
    pub fn get_or_insert_with<F>(
        &self,
        key: &str,
        now_ms: u64,
        builder: F,
    ) -> Result<CachedObject, CacheError>
    where
        F: FnOnce() -> Result<Vec<u8>, CacheError>,
    {
        validate_key(key)?;
        let lock = self.lock_for(key);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match self.get_inner(key, now_ms) {
            Ok(Some(object)) => return Ok(object),
            Ok(None) => {}
            Err(CacheError::DigestMismatch { .. }) => {
                // Corrupt object removed; rebuild below.
            }
            Err(err) => return Err(err),
        }
        let bytes = builder()?;
        self.put_inner(key, &bytes, now_ms)
    }

    /// Registers a lease protecting `key` for `session_id` until `now_ms + ttl_ms`.
    pub fn acquire_lease(
        &self,
        key: &str,
        session_id: &str,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<(), CacheError> {
        validate_key(key)?;
        self.journal
            .insert_lease(key, session_id, now_ms.saturating_add(ttl_ms))?;
        Ok(())
    }

    /// Releases one lease.
    pub fn release_lease(&self, key: &str, session_id: &str) -> Result<bool, CacheError> {
        validate_key(key)?;
        Ok(self.journal.delete_lease(key, session_id)?)
    }

    /// LRU eviction bounded by `max_entries`, only under `PressureState::Normal`.
    /// Leased (unexpired) entries are never evicted.
    pub fn evict_if_low_pressure(
        &self,
        pressure: PressureState,
        now_ms: u64,
        target_bytes: u64,
        max_entries: usize,
    ) -> Result<EvictionReport, CacheError> {
        let entries = self.journal.list_cache_entries()?;
        let bytes_before: u64 = entries.iter().map(|e| e.size).sum();
        if pressure != PressureState::Normal {
            return Ok(EvictionReport {
                pressure_refused: true,
                entries_before: entries.len() as u64,
                entries_after: entries.len() as u64,
                bytes_before,
                bytes_after: bytes_before,
                bytes_freed: 0,
                evicted: Vec::new(),
                skipped_leased: Vec::new(),
                expired_leases_purged: 0,
            });
        }
        let expired_leases_purged = self.journal.purge_expired_leases(now_ms)?;
        let mut report = EvictionReport {
            pressure_refused: false,
            entries_before: entries.len() as u64,
            entries_after: 0,
            bytes_before,
            bytes_after: bytes_before,
            bytes_freed: 0,
            evicted: Vec::new(),
            skipped_leased: Vec::new(),
            expired_leases_purged,
        };
        let mut total = bytes_before;
        for entry in entries {
            if total <= target_bytes || report.evicted.len() >= max_entries {
                break;
            }
            if self.journal.key_has_active_lease(&entry.key, now_ms)? {
                report.skipped_leased.push(entry.key);
                continue;
            }
            let lock = self.lock_for(&entry.key);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.journal.key_has_active_lease(&entry.key, now_ms)? {
                report.skipped_leased.push(entry.key);
                continue;
            }
            let path = self.object_path(&entry.key);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(CacheError::io(&path, e)),
            }
            self.journal.delete_cache_entry(&entry.key)?;
            total = total.saturating_sub(entry.size);
            report.evicted.push(entry.key);
        }
        let remaining = self.journal.list_cache_entries()?;
        report.entries_after = remaining.len() as u64;
        report.bytes_after = remaining.iter().map(|e| e.size).sum();
        report.bytes_freed = bytes_before.saturating_sub(report.bytes_after);
        Ok(report)
    }

    /// Removes every unleased entry regardless of system pressure. Active
    /// leases are preserved and reported in `skipped_leased`; stale metadata
    /// rows and orphan staging files are cleaned by `recover_staging` separately.
    pub fn clear(&self, now_ms: u64) -> Result<EvictionReport, CacheError> {
        let entries = self.journal.list_cache_entries()?;
        let bytes_before: u64 = entries.iter().map(|e| e.size).sum();
        let expired_leases_purged = self.journal.purge_expired_leases(now_ms)?;
        let mut report = EvictionReport {
            pressure_refused: false,
            entries_before: entries.len() as u64,
            entries_after: 0,
            bytes_before,
            bytes_after: bytes_before,
            bytes_freed: 0,
            evicted: Vec::new(),
            skipped_leased: Vec::new(),
            expired_leases_purged,
        };
        for entry in entries {
            if self.journal.key_has_active_lease(&entry.key, now_ms)? {
                report.skipped_leased.push(entry.key);
                continue;
            }
            let lock = self.lock_for(&entry.key);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.journal.key_has_active_lease(&entry.key, now_ms)? {
                report.skipped_leased.push(entry.key);
                continue;
            }
            let path = self.object_path(&entry.key);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(CacheError::io(&path, e)),
            }
            self.journal.delete_cache_entry(&entry.key)?;
            report.evicted.push(entry.key);
        }
        let remaining = self.journal.list_cache_entries()?;
        report.entries_after = remaining.len() as u64;
        report.bytes_after = remaining.iter().map(|e| e.size).sum();
        report.bytes_freed = bytes_before.saturating_sub(report.bytes_after);
        Ok(report)
    }

    /// Runs LRU eviction toward this cache's configured `max_bytes`.
    pub fn enforce_capacity(
        &self,
        pressure: PressureState,
        now_ms: u64,
        max_entries: usize,
    ) -> Result<EvictionReport, CacheError> {
        self.evict_if_low_pressure(pressure, now_ms, self.max_bytes, max_entries)
    }

    /// Removes orphaned staging files and metadata rows whose object is gone.
    pub fn recover_staging(&self) -> Result<StagingRecovery, CacheError> {
        let mut recovery = StagingRecovery::default();
        if let Ok(entries) = fs::read_dir(&self.staging_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
                if is_file && fs::remove_file(&path).is_ok() {
                    recovery.staging_files_removed += 1;
                }
            }
        }
        for entry in self.journal.list_cache_entries()? {
            if !self.object_path(&entry.key).is_file() {
                self.journal.delete_cache_entry(&entry.key)?;
                recovery.missing_objects_removed += 1;
            }
        }
        Ok(recovery)
    }

    pub fn stats(&self) -> Result<CacheStats, CacheError> {
        let entries = self.journal.list_cache_entries()?;
        Ok(CacheStats {
            entries: entries.len() as u64,
            total_bytes: entries.iter().map(|e| e.size).sum(),
            max_bytes: self.max_bytes,
        })
    }
}
