//! Cache crate tests: content keys, staging/atomic commit, tamper detection,
//! singleflight, concurrent writes, leases + LRU eviction, orphan recovery.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use hope_cache::{
    derive_key, digest_bytes, validate_key, Cache, CacheError, CACHE_KEY_VERSION,
};
use hope_governor::PressureState;
use hope_state::{Journal, NewSession, RegisterOutcome};

fn setup(max_bytes: u64) -> (tempfile::TempDir, Arc<Journal>, Cache, String) {
    let dir = tempfile::tempdir().unwrap();
    let journal = Arc::new(Journal::open(&dir.path().join("journal.db")).unwrap());
    let session = match journal
        .register_session(NewSession {
            id: "s-cache".into(),
            workspace_id: "/w".into(),
            request_id: None,
            spec: json!({}),
            now_ms: 1,
        })
        .unwrap()
    {
        RegisterOutcome::Created { session, .. } => session,
        RegisterOutcome::Existing(session) => session,
    };
    let cache = Cache::open(&dir.path().join("cache"), journal.clone(), max_bytes).unwrap();
    (dir, journal, cache, session.id)
}

fn object_path(cache: &Cache, key: &str) -> std::path::PathBuf {
    cache.root().join("objects").join(key)
}

#[test]
fn keys_are_canonical_blake3_and_validated() {
    let inputs = json!({
        "adapter": "rn-expo",
        "adapter_version": "1",
        "variant": "release",
        "artifact": "apk",
        "abi": ["arm64-v8a"],
        "toolchain": {"java": "17", "sdk": "34"},
        "flags": ["--no-daemon"],
    });
    let key = derive_key(&inputs);
    assert!(key.starts_with("b3-"));
    assert_eq!(key.len(), 3 + 64);
    assert_eq!(key, derive_key(&inputs), "deterministic");
    assert_ne!(key, derive_key(&json!({"adapter": "rn-expo", "adapter_version": "1"})));
    // Nested/key order differences canonicalize identically.
    let a = derive_key(&json!({"a": {"y": 1, "x": 2}, "b": 3}));
    let b = derive_key(&json!({"b": 3, "a": {"x": 2, "y": 1}}));
    assert_eq!(a, b);
    assert_eq!(CACHE_KEY_VERSION, "v1");
    assert!(digest_bytes(b"hello").starts_with("b3-"));
    assert_eq!(digest_bytes(b"hello"), digest_bytes(b"hello"));
    assert_ne!(digest_bytes(b"hello"), digest_bytes(b"hello2"));
    assert_eq!(digest_bytes(b"").len(), 3 + 64);

    assert!(validate_key(&key).is_ok());
    for bad in ["", "..", ".", "a/b", "../escape", "has space", "semi;colon", "star*", &"x".repeat(129)] {
        assert!(validate_key(bad).is_err(), "should reject {bad:?}");
    }
}

#[test]
fn put_get_roundtrip_updates_metadata_and_permissions() {
    let (dir, journal, cache, _sid) = setup(1024 * 1024);
    let key = derive_key(&json!({"project": "fixture", "variant": "release"}));
    let payload = b"PK-VALID-APK cached artifact bytes";
    assert_eq!(cache.get(&key, 100).unwrap(), None);

    let stored = cache.put_bytes(&key, payload, 100).unwrap();
    assert_eq!(stored.key, key);
    assert_eq!(stored.digest, digest_bytes(payload));
    assert_eq!(stored.size, payload.len() as u64);
    assert_eq!(stored.path, object_path(&cache, &key));
    assert!(stored.path.is_file());
    let mode = fs::metadata(&stored.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "object files are private to the user");

    let entry = journal.get_cache_entry(&key).unwrap().unwrap();
    assert_eq!(entry.digest, stored.digest);
    assert_eq!(entry.size, payload.len() as u64);
    assert_eq!(entry.last_access, 100);

    let hit = cache.get(&key, 250).unwrap().unwrap();
    assert_eq!(hit, stored);
    assert_eq!(
        journal.get_cache_entry(&key).unwrap().unwrap().last_access,
        250,
        "hit updates LRU last_access"
    );
    assert_eq!(cache.get_bytes(&key, 300).unwrap().unwrap(), payload);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.total_bytes, payload.len() as u64);
    assert_eq!(stats.max_bytes, 1024 * 1024);
    // Staging directory is empty after a committed put.
    assert_eq!(fs::read_dir(cache.root().join("staging")).unwrap().count(), 0);

    // Empty object and unsafe keys are rejected without touching the filesystem.
    assert!(matches!(
        cache.put_bytes(&key, b"", 1).unwrap_err(),
        CacheError::InvalidKey(_)
    ));
    assert!(matches!(
        cache.get("../escape", 1).unwrap_err(),
        CacheError::InvalidKey(_)
    ));
    assert!(!dir.path().join("escape").exists());

    // Second put for the same key with identical bytes returns the same object.
    let again = cache.put_bytes(&key, payload, 400).unwrap();
    assert_eq!(again, stored);
}

#[test]
fn tampered_or_truncated_object_is_rejected_and_invalidated() {
    let (_dir, journal, cache, _sid) = setup(1024);
    let key = derive_key(&json!({"tamper": 1}));
    let original = b"PK-VALID-APK original content";
    let stored = cache.put_bytes(&key, original, 10).unwrap();
    let path = stored.path.clone();

    // Same length, different content.
    let tampered = b"PK-VALID-APK TAMPERED content";
    assert_eq!(tampered.len(), original.len());
    fs::write(&path, tampered).unwrap();
    match cache.get(&key, 20) {
        Err(CacheError::DigestMismatch { key: k, expected, actual }) => {
            assert_eq!(k, key);
            assert_eq!(expected, digest_bytes(original));
            assert_eq!(actual, digest_bytes(tampered));
        }
        other => panic!("expected DigestMismatch, got {other:?}"),
    }
    // Entry and blob are removed; next lookup is a clean miss.
    assert!(journal.get_cache_entry(&key).unwrap().is_none());
    assert!(!path.exists());
    assert_eq!(cache.get(&key, 30).unwrap(), None);

    // Truncated file is detected via size mismatch.
    let stored = cache.put_bytes(&key, original, 40).unwrap();
    fs::write(&stored.path, &original[..5]).unwrap();
    match cache.get(&key, 50) {
        Err(CacheError::DigestMismatch { actual, .. }) => assert!(actual.starts_with("size:"), "{actual}"),
        other => panic!("expected size DigestMismatch, got {other:?}"),
    }
    assert_eq!(cache.get(&key, 60).unwrap(), None);

    // Metadata digest tampering is also detected.
    let stored = cache.put_bytes(&key, original, 70).unwrap();
    let _ = journal
        .put_cache_entry(&hope_state::CacheEntryRecord {
            key: key.clone(),
            digest: digest_bytes(b"other content").replace("PK", "XX"),
            size: stored.size,
            last_access: 70,
        })
        .unwrap();
    assert!(matches!(cache.get(&key, 80), Err(CacheError::DigestMismatch { .. })));

    // get_or_insert_with replaces a corrupt object via the builder.
    let stored = cache.put_bytes(&key, original, 90).unwrap();
    fs::write(&stored.path, b"corrupted").unwrap();
    let calls = AtomicUsize::new(0);
    let rebuilt = cache
        .get_or_insert_with(&key, 100, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(original.to_vec())
        })
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(rebuilt.digest, digest_bytes(original));
    assert_eq!(cache.get_bytes(&key, 110).unwrap().unwrap(), original);
}

#[test]
fn concurrent_get_or_insert_runs_builder_once() {
    let (_dir, _journal, cache, _sid) = setup(1024 * 1024);
    let cache = Arc::new(cache);
    let key = derive_key(&json!({"singleflight": true}));
    let payload = b"shared build output".to_vec();
    let calls = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let cache = Arc::clone(&cache);
        let calls = Arc::clone(&calls);
        let barrier = Arc::clone(&barrier);
        let key = key.clone();
        let payload = payload.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            cache.get_or_insert_with(&key, 100, || {
                calls.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(80));
                Ok(payload)
            })
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap().unwrap()).collect();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "builder must run once");
    let digest = digest_bytes(&payload);
    for result in &results {
        assert_eq!(result.digest, digest);
        assert_eq!(result.path, results[0].path);
        assert_eq!(result.size, payload.len() as u64);
    }
    assert_eq!(cache.stats().unwrap().entries, 1);
    assert_eq!(cache.get_bytes(&key, 200).unwrap().unwrap(), payload);
}

#[test]
fn concurrent_puts_commit_one_object_per_key_and_all_keys_survive() {
    let (_dir, journal, cache, _sid) = setup(1024 * 1024);
    let cache = Arc::new(cache);
    // Same key, different payloads: first committed writer wins, everyone
    // observes the same stored digest and valid content.
    let key = derive_key(&json!({"concurrent": "same"}));
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        let key = key.clone();
        handles.push(thread::spawn(move || {
            let payload = format!("payload from writer {i}").into_bytes();
            barrier.wait();
            cache.put_bytes(&key, &payload, 100 + i as u64).unwrap()
        }));
    }
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let first = &results[0];
    for result in &results {
        assert_eq!(result.digest, first.digest);
        assert_eq!(result.path, first.path);
    }
    let entry = journal.get_cache_entry(&key).unwrap().unwrap();
    assert_eq!(entry.digest, first.digest);
    assert_eq!(entry.size, first.size);
    let actual = fs::read(&first.path).unwrap();
    assert_eq!(digest_bytes(&actual), first.digest);
    assert_eq!(actual.len() as u64, first.size);
    assert_eq!(cache.stats().unwrap().entries, 1);

    // Distinct keys in parallel all commit and verify.
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let key = derive_key(&json!({"concurrent": "distinct", "i": i}));
            let payload = format!("distinct payload {i}").into_bytes();
            barrier.wait();
            let stored = cache.put_bytes(&key, &payload, 500 + i as u64).unwrap();
            (key, payload, stored)
        }));
    }
    for handle in handles {
        let (key, payload, stored) = handle.join().unwrap();
        assert_eq!(cache.get_bytes(&key, 600).unwrap().unwrap(), payload);
        assert_eq!(stored.digest, digest_bytes(&payload));
    }
    assert_eq!(cache.stats().unwrap().entries, 1 + 8);
}

#[test]
fn leases_block_eviction_until_released_or_expired_and_eviction_is_lru() {
    let (_dir, _journal, cache, sid) = setup(1024 * 1024);
    let keys: Vec<String> = (0..4).map(|i| derive_key(&json!({"lru": i}))).collect();
    let sizes = [100usize, 200, 300, 400];
    for (i, key) in keys.iter().enumerate() {
        let payload = vec![b'x' + i as u8; sizes[i]];
        cache.put_bytes(key, &payload, 10 * (i as u64 + 1)).unwrap();
    }
    let total: u64 = sizes.iter().map(|s| *s as u64).sum();
    assert_eq!(cache.stats().unwrap().total_bytes, total);

    // Lease k0 (oldest) for a long time and k1 briefly.
    cache.acquire_lease(&keys[0], &sid, 2_000, 50).unwrap(); // expires 2050
    cache.acquire_lease(&keys[1], &sid, 100, 50).unwrap(); // expires 150

    // Elevated pressure refuses eviction entirely.
    for pressure in [PressureState::Elevated, PressureState::High, PressureState::Critical] {
        let report = cache
            .evict_if_low_pressure(pressure, 100, 0, 10)
            .unwrap();
        assert!(report.pressure_refused, "{pressure:?} must refuse eviction");
        assert!(report.evicted.is_empty());
        assert_eq!(report.bytes_freed, 0);
        assert_eq!(cache.stats().unwrap().entries, 4);
    }

    // Normal pressure at t=100: k0 leased, k1 leased, k2/k3 evicted (LRU).
    let report = cache.evict_if_low_pressure(PressureState::Normal, 100, 0, 10).unwrap();
    assert!(!report.pressure_refused);
    assert_eq!(report.entries_before, 4);
    assert_eq!(report.evicted, vec![keys[2].clone(), keys[3].clone()]);
    assert_eq!(
        report.skipped_leased,
        vec![keys[0].clone(), keys[1].clone()]
    );
    assert_eq!(report.entries_after, 2);
    assert_eq!(report.bytes_after, 300);
    assert_eq!(report.bytes_freed, total - 300);
    assert_eq!(report.expired_leases_purged, 0);
    assert!(cache.get(&keys[2], 110).unwrap().is_none());
    assert!(cache.get(&keys[3], 110).unwrap().is_none());
    assert!(cache.get(&keys[0], 110).unwrap().is_some());
    assert!(cache.get(&keys[1], 110).unwrap().is_some());

    // At t=200, k1's lease expired: only k0 (leased) is protected.
    let report = cache.evict_if_low_pressure(PressureState::Normal, 200, 0, 10).unwrap();
    assert_eq!(report.expired_leases_purged, 1);
    assert_eq!(report.evicted, vec![keys[1].clone()]);
    assert_eq!(report.skipped_leased, vec![keys[0].clone()]);
    assert_eq!(report.entries_after, 1);
    assert_eq!(report.bytes_after, 100);

    // Release the lease explicitly: now k0 can be evicted.
    assert!(cache.release_lease(&keys[0], &sid).unwrap());
    let report = cache.evict_if_low_pressure(PressureState::Normal, 210, 0, 10).unwrap();
    assert_eq!(report.evicted, vec![keys[0].clone()]);
    assert_eq!(report.entries_after, 0);
    assert_eq!(report.bytes_after, 0);
    assert_eq!(report.bytes_freed, 100);

    // max_entries bounds the number of evictions per call.
    for i in 0..3 {
        let key = derive_key(&json!({"bounded": i}));
        cache.put_bytes(&key, &vec![b'y'; 10], 1000 + i as u64).unwrap();
    }
    let report = cache
        .evict_if_low_pressure(PressureState::Normal, 2000, 0, 1)
        .unwrap();
    assert_eq!(report.evicted.len(), 1);
    assert_eq!(report.entries_after, 2);
}

#[test]
fn recover_staging_removes_orphans_and_stale_metadata() {
    let (_dir, journal, cache, _sid) = setup(1024);
    let staging = cache.root().join("staging");
    fs::write(staging.join("orphan.123.tmp"), b"partial write").unwrap();
    fs::write(staging.join("another.456.tmp"), b"partial").unwrap();

    let kept_key = derive_key(&json!({"kept": true}));
    let missing_key = derive_key(&json!({"gone": true}));
    cache.put_bytes(&kept_key, b"still here", 1).unwrap();
    let stored = cache.put_bytes(&missing_key, b"will vanish", 2).unwrap();
    fs::remove_file(&stored.path).unwrap();

    let recovery = cache.recover_staging().unwrap();
    assert_eq!(recovery.staging_files_removed, 2);
    assert_eq!(recovery.missing_objects_removed, 1);
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    assert!(journal.get_cache_entry(&missing_key).unwrap().is_none());
    assert_eq!(cache.get_bytes(&kept_key, 3).unwrap().unwrap(), b"still here");
    // Second run is a no-op.
    let again = cache.recover_staging().unwrap();
    assert_eq!(again, Default::default());
}

#[test]
fn enforce_capacity_uses_configured_max_bytes() {
    let (_dir, _journal, cache, _sid) = setup(250);
    let k1 = derive_key(&json!({"cap": 1}));
    let k2 = derive_key(&json!({"cap": 2}));
    let k3 = derive_key(&json!({"cap": 3}));
    cache.put_bytes(&k1, &vec![b'a'; 100], 10).unwrap();
    cache.put_bytes(&k2, &vec![b'b'; 100], 20).unwrap();
    cache.put_bytes(&k3, &vec![b'c'; 100], 30).unwrap();
    assert_eq!(cache.stats().unwrap().total_bytes, 300);

    let report = cache.enforce_capacity(PressureState::Normal, 40, 10).unwrap();
    assert_eq!(report.evicted, vec![k1]);
    assert_eq!(report.entries_after, 2);
    assert_eq!(report.bytes_after, 200);
    assert_eq!(cache.stats().unwrap().total_bytes, 200);
    assert_eq!(
        cache.enforce_capacity(PressureState::Elevated, 50, 10).unwrap().pressure_refused,
        true
    );
    // 200 bytes already fit the configured 250-byte capacity, so enforcing it
    // is a no-op; an explicit 0-byte target evicts everything remaining.
    let noop = cache.enforce_capacity(PressureState::Normal, 55, 10).unwrap();
    assert!(noop.evicted.is_empty());
    assert_eq!(noop.entries_after, 2);
    let report = cache
        .evict_if_low_pressure(PressureState::Normal, 60, 0, 10)
        .unwrap();
    assert_eq!(report.evicted, vec![k2, k3]);
    assert_eq!(report.entries_after, 0);
    assert_eq!(report.bytes_freed, 200);
    let _: Value = json!({});
}


#[test]
fn clear_removes_unleased_entries_and_preserves_active_leases() {
    let (_dir, _journal, cache, sid) = setup(4096);
    let keep = derive_key(&json!({"clear": "leased"}));
    let remove = derive_key(&json!({"clear": "free"}));
    cache.put_bytes(&keep, b"leased", 1).unwrap();
    cache.put_bytes(&remove, b"free!", 2).unwrap();
    cache.acquire_lease(&keep, &sid, 60_000, 10).unwrap();
    let report = cache.clear(20).unwrap();
    assert_eq!(report.evicted, vec![remove.clone()]);
    assert_eq!(report.skipped_leased, vec![keep.clone()]);
    assert_eq!(report.entries_before, 2);
    assert_eq!(report.entries_after, 1);
    assert_eq!(report.bytes_freed, 5);
    assert!(cache.get_bytes(&remove, 30).unwrap().is_none());
    assert_eq!(cache.get_bytes(&keep, 30).unwrap().unwrap(), b"leased");
    cache.release_lease(&keep, &sid).unwrap();
    let report2 = cache.clear(40).unwrap();
    assert_eq!(report2.evicted, vec![keep]);
    assert_eq!(cache.stats().unwrap().entries, 0);
}
