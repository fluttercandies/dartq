//! Contract pins: round-trip, generation mismatch, corruption tolerance,
//! LRU eviction, atomic writes, and cache-root resolution.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use filetime::{FileTime, set_file_atime, set_file_mtime};
use serde::{Deserialize, Serialize};

use crate::{
    DEFAULT_CAPACITY_BYTES, Entry, EntryKey, EvictionReport, GenerationHeader, RemapTables,
    SNAPSHOT_FORMAT_VERSION, SaveError, SnapshotConfig, SnapshotFileId, SnapshotStats,
    SnapshotStore, SnapshotStringId,
};

fn test_header() -> GenerationHeader {
    GenerationHeader {
        format_version: SNAPSHOT_FORMAT_VERSION,
        semantic_version: 3,
        sdk_identity: "dart-sdk 3.15.0 (vm)".to_string(),
        package_graph_fingerprint: [7; 16],
        context_salt: [4; 16],
    }
}

fn key(content: u8, fingerprint: u64) -> EntryKey {
    EntryKey {
        content_hash: [content; 16],
        feature_fingerprint: fingerprint,
        semantic_version: 3,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestPayload {
    unit: String,
    diagnostics: Vec<u32>,
}

fn payload(unit: &str) -> TestPayload {
    TestPayload {
        unit: unit.to_string(),
        diagnostics: vec![1, 2, 3],
    }
}

fn tables() -> RemapTables {
    RemapTables {
        strings: vec![
            (SnapshotStringId(0), "main".to_string()),
            (SnapshotStringId(1), "dart:core".to_string()),
        ],
        files: vec![(SnapshotFileId(0), "/w/lib/main.dart".into())],
    }
}

/// A throwaway cache root that cleans up after itself, even on failure.
struct TempCache {
    path: PathBuf,
}

static TEMP_SEQ: AtomicU32 = AtomicU32::new(0);

impl TempCache {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "dartq-snapshot-{tag}-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp cache root");
        Self { path }
    }

    fn store(&self, capacity_bytes: u64) -> SnapshotStore {
        SnapshotStore::open(SnapshotConfig {
            root: Some(self.path.clone()),
            capacity_bytes,
        })
        .expect("open store")
    }
}

impl Drop for TempCache {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn gen_dir(root: &Path, header: &GenerationHeader) -> PathBuf {
    root.join("snapshots").join(hex::encode(header.dir_id()))
}

fn entries_dir(root: &Path, header: &GenerationHeader) -> PathBuf {
    gen_dir(root, header).join("entries")
}

fn save_one_entry(cache: &TempCache) -> GenerationHeader {
    let header = test_header();
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save(
            &header,
            &tables(),
            &[Entry {
                key: key(1, 10),
                payload: payload("main"),
            }],
        )
        .expect("save");
    header
}

/// `save_one_entry` plus a growing re-save: the generation claims both
/// keys and stays coherent — an entry set that only grows across re-saves
/// matches each new manifest exactly.
fn save_two_entries(cache: &TempCache) -> GenerationHeader {
    let header = save_one_entry(cache);
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save(
            &header,
            &tables(),
            &[
                Entry {
                    key: key(1, 10),
                    payload: payload("main"),
                },
                Entry {
                    key: key(2, 10),
                    payload: payload("other"),
                },
            ],
        )
        .expect("save sibling");
    header
}

fn assert_generation_miss(mutate: fn(&mut GenerationHeader)) {
    let cache = TempCache::new("mismatch");
    save_one_entry(&cache);
    let mut other = test_header();
    mutate(&mut other);
    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&other)
            .is_none()
    );
}

#[test]
fn entry_key_id_mixes_every_component() {
    let base = key(1, 10);
    let fingerprint = EntryKey {
        feature_fingerprint: 11,
        ..base
    };
    let semantic = EntryKey {
        semantic_version: 4,
        ..base
    };
    let content = EntryKey {
        content_hash: [2; 16],
        ..base
    };
    assert_ne!(base.id(), fingerprint.id());
    assert_ne!(base.id(), semantic.id());
    assert_ne!(base.id(), content.id());
}

#[test]
fn round_trip_preserves_entries_and_tables() {
    let cache = TempCache::new("round-trip");
    let header = test_header();
    // Same content hash under two fingerprints: both must persist
    // distinctly — the key is the full triple.
    let saved = vec![
        Entry {
            key: key(1, 10),
            payload: payload("main"),
        },
        Entry {
            key: key(1, 20),
            payload: payload("other"),
        },
    ];
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save(&header, &tables(), &saved)
        .expect("save");

    let reloaded = cache
        .store(DEFAULT_CAPACITY_BYTES)
        .load::<TestPayload>(&header)
        .expect("generation");
    assert_eq!(reloaded.header, header);
    assert_eq!(reloaded.tables, tables());

    let mut expected = saved.clone();
    expected.sort_by_key(|entry| entry.key.id());
    assert_eq!(reloaded.entries, expected);

    // Byte-exact round-trip: the stored binary segment is exactly the
    // re-encoding of the loaded entry (the frame's checksummed body).
    let main = reloaded
        .entries
        .iter()
        .find(|e| e.key == saved[0].key)
        .expect("main entry");
    let framed = fs::read(
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(main.key.id()))),
    )
    .expect("entry file");
    let body_at = framed.iter().position(|&b| b == b'\n').expect("framed") + 1;
    assert_eq!(
        &framed[body_at..],
        bincode_next::serde::encode_to_vec(main, bincode_next::config::standard())
            .expect("encode")
            .as_slice()
    );
}

#[test]
fn empty_generation_loads_with_no_entries() {
    let cache = TempCache::new("empty");
    let header = test_header();
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save::<TestPayload>(&header, &tables(), &[])
        .expect("save");
    let snapshot = cache
        .store(DEFAULT_CAPACITY_BYTES)
        .load::<TestPayload>(&header)
        .expect("generation");
    assert_eq!(snapshot.entries, Vec::<Entry<TestPayload>>::new());
    assert_eq!(snapshot.tables, tables());
}

#[test]
fn generation_misses_on_format_version_mismatch() {
    assert_generation_miss(|h| h.format_version += 1);
}

#[test]
fn generation_misses_on_semantic_version_mismatch() {
    assert_generation_miss(|h| h.semantic_version += 1);
}

#[test]
fn generation_misses_on_sdk_identity_mismatch() {
    assert_generation_miss(|h| h.sdk_identity.push_str(" (other)"));
}

#[test]
fn generation_misses_on_package_graph_mismatch() {
    assert_generation_miss(|h| h.package_graph_fingerprint = [9; 16]);
}

#[test]
fn generation_misses_on_context_salt_mismatch() {
    assert_generation_miss(|h| h.context_salt = [9; 16]);
}

/// The context salt is a first-class directory fork (#482): two contexts
/// differing on any fork dimension (the salt summarizes them) cannot name
/// one generation directory, while equal headers keep sharing theirs.
#[test]
fn context_salt_splits_generation_directories() {
    let base = test_header();
    let mut salted = test_header();
    salted.context_salt = [5; 16];
    assert_ne!(
        base.dir_id(),
        salted.dir_id(),
        "a salt change forks the dir"
    );
    assert_eq!(
        base.dir_id(),
        test_header().dir_id(),
        "equal headers share the dir"
    );
}

/// A single corrupt entry demotes the whole generation: a manifest-named
/// entry that fails its checksum is a mismatch, never a smaller `Some`.
#[test]
fn corrupt_entry_demotes_the_generation() {
    let cache = TempCache::new("corrupt-entry");
    let header = save_two_entries(&cache);
    let victim =
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(1, 10).id())));
    let mut bytes = fs::read(&victim).expect("read entry");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&victim, &bytes).expect("corrupt entry");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

/// Truncation is corruption to the frame checksum: the same whole-generation
/// demotion.
#[test]
fn truncated_entry_demotes_the_generation() {
    let cache = TempCache::new("truncated-entry");
    let header = save_two_entries(&cache);
    let victim =
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(1, 10).id())));
    let bytes = fs::read(&victim).expect("read entry");
    fs::write(&victim, &bytes[..bytes.len() / 2]).expect("truncate entry");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

#[test]
fn damaged_tables_miss_the_whole_generation() {
    let cache = TempCache::new("corrupt-tables");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);

    fs::write(generation.join("tables.json"), b"{oops").expect("corrupt tables");
    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );

    // A missing tables file (torn save) is equally a miss.
    fs::remove_file(generation.join("tables.json")).expect("remove tables");
    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

#[test]
fn damaged_header_misses_the_whole_generation() {
    let cache = TempCache::new("corrupt-header");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);

    fs::write(generation.join("header.json"), b"{").expect("corrupt header");
    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );

    // A well-formed header with a wrong field is the same miss.
    fs::write(
        generation.join("header.json"),
        br#"{"format_version":1,"semantic_version":999,"sdk_identity":"x","package_graph_fingerprint":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}"#,
    )
    .expect("rewrite header");
    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

#[test]
fn save_rejects_foreign_format_versions() {
    let cache = TempCache::new("foreign-format");
    let mut foreign = test_header();
    foreign.format_version = SNAPSHOT_FORMAT_VERSION + 1;
    let error = cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save::<TestPayload>(&foreign, &tables(), &[])
        .expect_err("rejected");
    assert!(matches!(error, SaveError::UnsupportedFormatVersion { .. }));
    assert!(!gen_dir(&cache.path, &foreign).exists(), "nothing written");
}

#[test]
fn save_is_atomic_and_temp_files_never_affect_loads() {
    let cache = TempCache::new("atomic");
    let header = test_header();
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let main = key(1, 10);
    store
        .save(
            &header,
            &tables(),
            &[Entry {
                key: main,
                payload: payload("v1"),
            }],
        )
        .expect("save");

    for file in fs::read_dir(entries_dir(&cache.path, &header))
        .expect("entries dir")
        .flatten()
    {
        let name = file.file_name().to_string_lossy().into_owned();
        let hex_ok = name.len() == 38
            && Path::new(&name).extension() == Some(std::ffi::OsStr::new("entry"))
            && name[..32].bytes().all(|b| b.is_ascii_hexdigit());
        assert!(hex_ok, "unexpected file: {name}");
    }

    // Overwrite the same key: the rename replacement wins.
    store
        .save(
            &header,
            &tables(),
            &[Entry {
                key: main,
                payload: payload("v2"),
            }],
        )
        .expect("resave");
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].payload.unit, "v2");

    // A crashed writer's temp file and frame garbage are ignored, never fatal.
    let dir = entries_dir(&cache.path, &header);
    fs::write(dir.join("deadbeef.entry.tmp-1-1"), b"half-written").expect("plant temp");
    fs::write(dir.join("zz.entry"), b"not a frame").expect("plant junk");
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].payload.unit, "v2");
}

#[test]
fn capacity_evicts_the_least_recent_generation() {
    let cache = TempCache::new("lru");
    let header_a = test_header();
    let mut header_b = test_header();
    header_b.package_graph_fingerprint = [8; 16];
    let fat = TestPayload {
        unit: "x".repeat(4096),
        diagnostics: Vec::new(),
    };
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    store
        .save(
            &header_a,
            &tables(),
            &[Entry {
                key: key(1, 1),
                payload: fat.clone(),
            }],
        )
        .expect("save a");
    store
        .save(
            &header_b,
            &tables(),
            &[Entry {
                key: key(2, 1),
                payload: fat,
            }],
        )
        .expect("save b");
    let dir_a = gen_dir(&cache.path, &header_a);
    let dir_b = gen_dir(&cache.path, &header_b);
    assert!(dir_a.exists() && dir_b.exists());

    // Make A strictly more recent than B's fresh writes.
    let newer = FileTime::from_system_time(SystemTime::now() + Duration::from_mins(10));
    for file in files_under(&dir_a) {
        let _ = set_file_atime(&file, newer);
        let _ = set_file_mtime(&file, newer);
    }

    // One generation fits; the older one must go whole.
    let capacity = dir_size(&dir_a);
    cache.store(capacity).enforce_capacity();
    assert!(!dir_b.exists(), "least recent generation evicted");
    assert!(dir_a.exists(), "most recent generation survives");
    let snapshot = cache
        .store(capacity)
        .load::<TestPayload>(&header_a)
        .expect("generation");
    assert_eq!(snapshot.entries.len(), 1);
}

/// The termination invariant: a symlinked cycle inside a generation's tree
/// must not recurse without bound during the capacity scan — `dir_stats`
/// keys recursion on the entry's own file type and never resolves a link
/// (the pre-fix code followed `path.is_dir()` into the cycle and overflowed
/// the stack). A generation-level symlink is likewise neither counted nor
/// evicted. The test itself is the regression: unbounded recursion aborts
/// the process instead of returning.
#[cfg(unix)]
#[test]
fn symlink_cycle_terminates_the_capacity_scan() {
    let cache = TempCache::new("symlink-cycle");
    let header = save_one_entry(&cache);
    let entries = entries_dir(&cache.path, &header);
    std::os::unix::fs::symlink(&entries, entries.join("cycle")).expect("plant cycle");
    let snapshots = cache.path.join("snapshots");
    std::os::unix::fs::symlink(gen_dir(&cache.path, &header), snapshots.join("linked"))
        .expect("plant generation-level link");

    cache.store(DEFAULT_CAPACITY_BYTES).enforce_capacity();

    assert!(
        gen_dir(&cache.path, &header).exists(),
        "scan completed; the generation is intact"
    );
    assert!(
        fs::symlink_metadata(snapshots.join("linked")).is_ok(),
        "the generation-level link is never followed"
    );
}

/// The union-of-saves semantic is gone in both directions. A torn re-save
/// — the new entry file landed, its manifest write never did — is a strict
/// miss: the entry is validly stamped but outside the manifest. A
/// completed re-save with a changed set is coherent in every shape: the
/// save-end sweep removes the entries the new claim drops, and the
/// generation loads with exactly the new set.
#[test]
fn shrinking_resave_sweeps_residue_and_loads() {
    let cache = TempCache::new("partial-resave");
    let header = save_two_entries(&cache);
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let dir = entries_dir(&cache.path, &header);
    let entry_file = |k: u8| dir.join(format!("{}.entry", hex::encode(key(k, 10).id())));

    // Torn re-save: v3's entry file lands, its manifest write never does.
    let v3 = Entry {
        key: key(3, 10),
        payload: payload("v3"),
    };
    fs::write(
        entry_file(3),
        crate::entry::encode(&v3, tables_stamp(&tables())).expect("encode v3"),
    )
    .expect("plant torn entry");
    assert!(
        store.load::<TestPayload>(&header).is_none(),
        "an entry outside the manifest is a miss"
    );

    // Completed shrinking re-save: the sweep removes {1, 2} and the
    // generation loads with exactly {3}.
    store
        .save(&header, &tables(), &[v3])
        .expect("shrinking re-save succeeds");
    let snapshot = store
        .load::<TestPayload>(&header)
        .expect("the swept generation loads whole");
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].key, key(3, 10));
    for k in [1u8, 2] {
        assert!(!entry_file(k).exists(), "stale entry swept: {k}");
    }
    assert!(entry_file(3).exists(), "the claimed entry stays");
}

/// #422 write amplification, pinned: with the stamp narrowed to the
/// remap-slices serialization, a re-save whose entry set only grows
/// re-frames the surviving entries byte-identically, and their files are
/// recognized and left untouched instead of rewritten (only the manifest
/// change lands in `tables.json`, plus the genuinely new entry file).
#[test]
fn growing_resave_leaves_unchanged_entry_files_untouched() {
    let cache = TempCache::new("skip-identical");
    let header = save_one_entry(&cache);
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let survivor =
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(1, 10).id())));
    let before = fs::read(&survivor).expect("entry bytes");
    // Park the file's mtime in the past: a rewrite (temp+rename) would
    // bump it; the save's read-compare must not.
    let parked = FileTime::from_system_time(SystemTime::now() - Duration::from_hours(1));
    let _ = set_file_mtime(&survivor, parked);

    store
        .save(
            &header,
            &tables(),
            &[
                Entry {
                    key: key(1, 10),
                    payload: payload("main"),
                },
                Entry {
                    key: key(2, 10),
                    payload: payload("other"),
                },
            ],
        )
        .expect("growing re-save");

    assert_eq!(
        fs::read(&survivor).expect("entry bytes"),
        before,
        "the unchanged entry's file is byte-identical"
    );
    let modified = fs::metadata(&survivor)
        .expect("entry metadata")
        .modified()
        .expect("mtime");
    assert_eq!(
        FileTime::from_system_time(modified),
        parked,
        "the unchanged entry's file is never rewritten"
    );
    assert!(
        entries_dir(&cache.path, &header)
            .join(format!("{}.entry", hex::encode(key(2, 10).id())))
            .exists(),
        "the added entry is written"
    );
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(snapshot.entries.len(), 2);
}

/// The wide fixture: 2000 entries with distinct keys (i % 256 bounds the
/// content byte; the fingerprint carries the counter) — the shape whose
/// save exercises the whole parallel write fan-out.
fn wide_entries() -> Vec<Entry<TestPayload>> {
    (0..2000u32)
        .map(|i| Entry {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "i % 256 is bounded to 0..=255"
            )]
            key: key((i % 256) as u8, u64::from(i)),
            payload: payload(&format!("unit-{i}")),
        })
        .collect()
}

/// A many-entry generation loads whole and in key order under the load
/// fan-out (#4204) and records every landed key under the write fan-out
/// (#4325): rayon's scheduling must not move a byte of the result — the
/// accepted set equals the claim exactly and the entries come back sorted
/// by key id, the same order the serial loop produced.
#[test]
fn wide_generation_loads_whole_under_the_fanout() {
    let cache = TempCache::new("wide");
    let header = test_header();
    let saved = wide_entries();
    let keys: Vec<EntryKey> = saved.iter().map(|entry| entry.key).collect();
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    store.save(&header, &tables(), &saved).expect("save");
    // The write fan-out records every key it landed: the flush face's skip
    // set is the whole changed set, never a scheduling artifact.
    assert_eq!(
        store.written_keys(&header, &tables(), &keys).len(),
        keys.len(),
        "every landed key is recorded"
    );

    let reloaded = cache
        .store(DEFAULT_CAPACITY_BYTES)
        .load::<TestPayload>(&header)
        .expect("generation");
    let mut expected = saved;
    expected.sort_by_key(|entry| entry.key.id());
    assert_eq!(reloaded.entries, expected);
}

/// The idempotent re-save under the write fan-out (#4325): the same entry
/// set saved twice re-frames every entry byte-identically, and the
/// incumbent read-compare skips every rewrite — no entry file's mtime
/// moves, exactly as the serial loop left them — while the generation
/// still loads the full set.
#[test]
fn wide_idempotent_resave_leaves_every_entry_file_untouched() {
    let cache = TempCache::new("wide-idempotent");
    let header = test_header();
    let saved = wide_entries();
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    store.save(&header, &tables(), &saved).expect("save");
    let dir = entries_dir(&cache.path, &header);
    // Park every file's mtime in the past: a rewrite (temp+rename) would
    // bump it; the save's read-compare must not.
    let parked = FileTime::from_system_time(SystemTime::now() - Duration::from_hours(1));
    for entry in &saved {
        set_file_mtime(
            dir.join(format!("{}.entry", hex::encode(entry.key.id()))),
            parked,
        )
        .expect("park entry mtime");
    }

    store
        .save(&header, &tables(), &saved)
        .expect("idempotent re-save");

    for entry in &saved {
        let id = hex::encode(entry.key.id());
        let path = dir.join(format!("{id}.entry"));
        let modified = fs::metadata(&path)
            .expect("entry metadata")
            .modified()
            .expect("mtime");
        assert_eq!(
            FileTime::from_system_time(modified),
            parked,
            "the unchanged entry's file is never rewritten: {id}"
        );
    }
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    let mut expected = saved;
    expected.sort_by_key(|entry| entry.key.id());
    assert_eq!(snapshot.entries, expected);
}

/// The stamp entry frames embed: blake3-128 over the remap-slices
/// serialization — the same derivation as `save` and `load` (#422).
fn tables_stamp(tables: &RemapTables) -> [u8; 16] {
    crate::blake3_128(&serde_json::to_vec(tables).expect("tables serialize"))
}

/// The save-group pairing gate (#338), stamp scope narrowed by #422:
/// entries only decode under the *remap slices* they were saved with.
/// Rewriting the slices — same manifest, same file shape, different value —
/// leaves every entry stale-stamped; they are discarded as absent and the
/// claimed set can no longer be met: a miss, never a mixture of one save's
/// tables with another's entries. (A manifest-only or whitespace rewrite
/// keeps the entries paired:
/// [`manifest_bytes_outside_the_stamp_keep_the_entries_paired`].)
#[test]
fn rewritten_tables_discard_the_entries_saved_under_the_old_ones() {
    let cache = TempCache::new("stamp-mismatch");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);
    // One extra interned string: a different remap-slices value under an
    // unchanged manifest.
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(generation.join("tables.json")).expect("tables"))
            .expect("parse tables");
    value["tables"]["strings"]
        .as_array_mut()
        .expect("strings array")
        .push(serde_json::json!([2, "dart:async"]));
    fs::write(
        generation.join("tables.json"),
        serde_json::to_vec(&value).expect("serialize tables"),
    )
    .expect("rewrite tables");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none(),
        "stale-stamped entries are discarded; the claim goes unmet"
    );
}

/// The other half of the narrowed stamp (#422): the entry-id manifest sits
/// outside the hash, so a `tables.json` rewrite that leaves the
/// remap-slices value unchanged (here: a trailing newline) keeps every
/// entry paired, and the generation still loads whole.
#[test]
fn manifest_bytes_outside_the_stamp_keep_the_entries_paired() {
    let cache = TempCache::new("manifest-outside-stamp");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);
    let mut tables_bytes = fs::read(generation.join("tables.json")).expect("tables");
    tables_bytes.push(b'\n');
    fs::write(generation.join("tables.json"), &tables_bytes).expect("rewrite tables");

    let snapshot = cache
        .store(DEFAULT_CAPACITY_BYTES)
        .load::<TestPayload>(&header)
        .expect("entries still pair with unchanged slices");
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(snapshot.entries[0].key, key(1, 10));
}

/// A stale-stamped file whose id the manifest never claimed is invisible
/// residue — an interrupted sweep's leftovers — not an extra: the
/// generation still loads with exactly its claimed entries.
#[test]
fn stale_stamped_residue_does_not_block_a_matching_generation() {
    let cache = TempCache::new("stale-residue");
    let header = save_two_entries(&cache);
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let outsider = Entry {
        key: key(9, 10),
        payload: payload("residue"),
    };
    fs::write(
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(9, 10).id()))),
        crate::entry::encode(&outsider, [0u8; 16]).expect("encode residue"),
    )
    .expect("plant stale residue");

    let snapshot = store
        .load::<TestPayload>(&header)
        .expect("residue is discarded, not fatal");
    assert_eq!(snapshot.entries.len(), 2);
}

/// An entry file missing from the claimed set — the eviction-vs-loader
/// race outcome — demotes the whole generation.
#[test]
fn missing_entry_demotes_the_generation() {
    let cache = TempCache::new("missing-entry");
    let header = save_two_entries(&cache);
    let victim =
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(2, 10).id())));
    fs::remove_file(&victim).expect("remove entry");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

/// The entries directory itself is part of the claim: even an empty
/// manifest requires its (empty) directory, so an eviction that raced a
/// saver cannot leave a valid-looking empty generation behind.
#[test]
fn missing_entries_directory_demotes_even_an_empty_generation() {
    let cache = TempCache::new("no-entries-dir");
    let header = test_header();
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save::<TestPayload>(&header, &tables(), &[])
        .expect("save");
    fs::remove_dir_all(entries_dir(&cache.path, &header)).expect("remove entries dir");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

/// An eviction racing a loader used to yield a partial `Some`; under the
/// manifest gate even a perfectly valid, correctly stamped entry file
/// outside the claimed set demotes the whole generation.
#[test]
fn extra_entry_demotes_the_generation() {
    let cache = TempCache::new("extra-entry");
    let header = save_one_entry(&cache);
    let outsider = Entry {
        key: key(9, 10),
        payload: payload("planted"),
    };
    fs::write(
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(9, 10).id()))),
        crate::entry::encode(&outsider, tables_stamp(&tables())).expect("encode outsider"),
    )
    .expect("plant valid entry");

    assert!(
        cache
            .store(DEFAULT_CAPACITY_BYTES)
            .load::<TestPayload>(&header)
            .is_none()
    );
}

/// Load-side hardening (#422): an entry file is served only under the key
/// its payload actually carries. A relabeled file — payload key ≠ filename
/// id — is *absent*: invisible residue under an unclaimed name, and a
/// demoted generation when it occupies a claimed name (without the
/// filename↔key cross-check, a validly stamped, checksummed impostor under
/// a claimed name would load in place of the real entry).
#[test]
fn relabeled_entry_is_rejected() {
    let cache = TempCache::new("relabeled");
    let header = save_two_entries(&cache);
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let dir = entries_dir(&cache.path, &header);
    let impostor = Entry {
        key: key(9, 10),
        payload: payload("impostor"),
    };
    let frame = crate::entry::encode(&impostor, tables_stamp(&tables())).expect("encode");

    // An unclaimed name: rejected as absent — residue, not an extra.
    fs::write(
        dir.join(format!("{}.entry", hex::encode(key(8, 10).id()))),
        &frame,
    )
    .expect("plant residue");
    let snapshot = store
        .load::<TestPayload>(&header)
        .expect("rejected entry is residue, not fatal");
    assert_eq!(snapshot.entries.len(), 2);
    assert!(!snapshot.entries.iter().any(|entry| entry.key == key(9, 10)));

    // A claimed name: the claim goes unmet — a miss, never the wrong key.
    fs::write(
        dir.join(format!("{}.entry", hex::encode(key(1, 10).id()))),
        &frame,
    )
    .expect("relabel claimed entry");
    assert!(
        store.load::<TestPayload>(&header).is_none(),
        "a relabeled claimed entry demotes the generation"
    );
}

/// F1's plain-IO-error window: a re-save that fails at its first write (the
/// tables — the save order writes tables first, since the entry frames
/// stamp them) leaves the previous coherent generation loadable — same
/// stamped entries, same tables — never a mixture. The surgery fails the
/// tables write without touching anything: the generation directory is
/// made read-only so the tables temp file cannot be created, and the save
/// aborts before any entry is replaced.
#[cfg(unix)]
#[test]
fn failed_tables_write_keeps_the_last_coherent_generation() {
    use std::os::unix::fs::PermissionsExt;

    let cache = TempCache::new("failed-tables");
    let header = save_two_entries(&cache);
    let generation = gen_dir(&cache.path, &header);

    // Block the tables write: no new file can be created in a read-only
    // generation directory. The previous tables.json survives untouched.
    let writable = fs::metadata(&generation)
        .expect("generation metadata")
        .permissions();
    fs::set_permissions(
        &generation,
        fs::Permissions::from_mode(writable.mode() & !0o200),
    )
    .expect("block tables write");

    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let error = store
        .save(
            &header,
            &tables(),
            &[Entry {
                key: key(1, 10),
                payload: payload("v2"),
            }],
        )
        .expect_err("tables write fails");
    assert!(matches!(error, SaveError::Io(_)));

    fs::set_permissions(&generation, writable).expect("unblock tables write");
    let snapshot = store.load::<TestPayload>(&header).expect("coherent v1");
    assert_eq!(snapshot.entries.len(), 2);
    let main = snapshot
        .entries
        .iter()
        .find(|entry| entry.key == key(1, 10))
        .expect("claimed entry");
    assert_eq!(
        main.payload.unit, "main",
        "the failed save wrote nothing: the previous payload survives"
    );
    assert!(snapshot.entries.iter().any(|entry| entry.key == key(2, 10)));
}

/// Recency beats fitting: the newest generation is never evicted, even
/// when the store cannot fit without it.
#[test]
fn enforce_never_evicts_the_newest_generation() {
    let cache = TempCache::new("protect-newest");
    let header_a = test_header();
    let mut header_b = test_header();
    header_b.package_graph_fingerprint = [8; 16];
    let fat = TestPayload {
        unit: "x".repeat(4096),
        diagnostics: Vec::new(),
    };
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    store
        .save(
            &header_a,
            &tables(),
            &[Entry {
                key: key(1, 1),
                payload: fat.clone(),
            }],
        )
        .expect("save a");
    store
        .save(
            &header_b,
            &tables(),
            &[Entry {
                key: key(2, 1),
                payload: fat,
            }],
        )
        .expect("save b");

    // Pin the recency order on both sides: A an hour back, B an hour
    // ahead. Recency reads atime, and a process outside the test (an
    // indexer or a file scanner opening the fresh files) can bump any
    // atime to the real now after the backdate — which still sits
    // between the two pins, so B stays the newest.
    let now = SystemTime::now();
    for (header, time) in [
        (&header_a, now - Duration::from_hours(1)),
        (&header_b, now + Duration::from_hours(1)),
    ] {
        let time = FileTime::from_system_time(time);
        for file in files_under(&gen_dir(&cache.path, header)) {
            let _ = set_file_atime(&file, time);
            let _ = set_file_mtime(&file, time);
        }
    }

    // Capacity smaller than either generation alone: A goes whole, B stays
    // even though the store remains over capacity. The survivor is intact
    // under the manifest gate — eviction never half-deletes a generation.
    cache.store(1).enforce_capacity();
    assert!(!gen_dir(&cache.path, &header_a).exists(), "older evicted");
    assert!(
        gen_dir(&cache.path, &header_b).exists(),
        "the newest generation survives over capacity"
    );
    let survivor = cache
        .store(1)
        .load::<TestPayload>(&header_b)
        .expect("survivor loads whole");
    assert_eq!(survivor.entries.len(), 1);
}

/// The enforce walk sweeps leaked temp files anywhere under the cache —
/// crash residue never accumulates, and real files are untouched.
#[test]
fn enforce_sweeps_leaked_temp_files() {
    let cache = TempCache::new("tmp-sweep");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);
    let entries = entries_dir(&cache.path, &header);
    fs::write(generation.join("header.json.tmp-7-3"), b"torn").expect("plant temp");
    fs::write(entries.join("feedbeef.entry.tmp-7-4"), b"torn").expect("plant temp");

    cache.store(DEFAULT_CAPACITY_BYTES).enforce_capacity();

    assert!(!generation.join("header.json.tmp-7-3").exists());
    assert!(!entries.join("feedbeef.entry.tmp-7-4").exists());
    assert!(generation.join("header.json").exists(), "real files intact");
    assert_eq!(
        fs::read_dir(entries).expect("entries").count(),
        1,
        "one entry left"
    );
}

/// Saves a second generation beside `test_header()`'s, carrying one entry.
fn save_sibling_generation(cache: &TempCache) -> GenerationHeader {
    let mut header = test_header();
    header.package_graph_fingerprint = [8; 16];
    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .save(
            &header,
            &tables(),
            &[Entry {
                key: key(3, 10),
                payload: payload("sibling"),
            }],
        )
        .expect("save sibling generation");
    header
}

/// The usage face counts what the capacity scan measures — every
/// generation, every entry file, the same byte total — and an unwritten
/// store stays unwritten.
#[test]
fn stats_counts_generations_entries_and_bytes() {
    let cache = TempCache::new("stats");
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    assert_eq!(store.stats(), SnapshotStats::default());
    assert!(!store.generations_dir().exists(), "stats creates nothing");

    let header_a = save_two_entries(&cache);
    let header_b = save_sibling_generation(&cache);

    assert_eq!(
        store.stats(),
        SnapshotStats {
            generations: 2,
            entries: 3,
            bytes: dir_size(&gen_dir(&cache.path, &header_a))
                + dir_size(&gen_dir(&cache.path, &header_b)),
        }
    );
}

/// A stats call changes nothing on disk: the temp residue the capacity
/// scan would sweep stays in place and uncounted, and no file's times
/// move — they are the LRU order.
#[test]
fn stats_is_read_only() {
    let cache = TempCache::new("stats-read-only");
    let header = save_one_entry(&cache);
    let generation = gen_dir(&cache.path, &header);
    let clean = cache.store(DEFAULT_CAPACITY_BYTES).stats();
    fs::write(generation.join("header.json.tmp-7-3"), b"torn").expect("plant temp");
    let listing = || {
        let mut files: Vec<(PathBuf, u64, SystemTime, SystemTime)> = files_under(&generation)
            .into_iter()
            .map(|path| {
                let meta = fs::metadata(&path).expect("metadata");
                let (mtime, atime) = (
                    meta.modified().expect("mtime"),
                    meta.accessed().expect("atime"),
                );
                (path, meta.len(), mtime, atime)
            })
            .collect();
        files.sort();
        files
    };
    let before = listing();

    let stats = cache.store(DEFAULT_CAPACITY_BYTES).stats();

    assert_eq!(stats, clean, "residue is not counted");
    assert_eq!(listing(), before, "nothing moved");
}

/// The read-only walk keeps the capacity scan's termination rule: a
/// symlinked cycle ends, and a generation-level link is no generation.
#[cfg(unix)]
#[test]
fn stats_never_follows_symlinks() {
    let cache = TempCache::new("stats-symlink");
    let header = save_one_entry(&cache);
    let clean = cache.store(DEFAULT_CAPACITY_BYTES).stats();
    let entries = entries_dir(&cache.path, &header);
    std::os::unix::fs::symlink(&entries, entries.join("cycle")).expect("plant cycle");
    std::os::unix::fs::symlink(
        gen_dir(&cache.path, &header),
        cache.path.join("snapshots").join("linked"),
    )
    .expect("plant generation-level link");

    let stats = cache.store(DEFAULT_CAPACITY_BYTES).stats();

    assert_eq!(stats.generations, clean.generations);
    assert_eq!(stats.entries, clean.entries);
}

/// A pass reports exactly what it removed: nothing under capacity, the
/// least recent generation and its bytes over it.
#[test]
fn enforce_reports_what_it_evicted() {
    let cache = TempCache::new("evict-report");
    let header_a = save_one_entry(&cache);
    let header_b = save_sibling_generation(&cache);
    let (dir_a, dir_b) = (
        gen_dir(&cache.path, &header_a),
        gen_dir(&cache.path, &header_b),
    );
    let newer = FileTime::from_system_time(SystemTime::now() + Duration::from_mins(10));
    for file in files_under(&dir_b) {
        let _ = set_file_atime(&file, newer);
        let _ = set_file_mtime(&file, newer);
    }

    assert_eq!(
        cache.store(DEFAULT_CAPACITY_BYTES).enforce_capacity(),
        EvictionReport {
            generations_before: 2,
            generations_evicted: 0,
            bytes_freed: 0,
        }
    );

    let freed = dir_size(&dir_a);
    assert_eq!(
        cache.store(dir_size(&dir_b)).enforce_capacity(),
        EvictionReport {
            generations_before: 2,
            generations_evicted: 1,
            bytes_freed: freed,
        }
    );
    assert!(!dir_a.exists() && dir_b.exists());
}

/// One load touches one marker: the generation gains a `recency` file —
/// the LRU handle the sweep reads — and its entries are never utimed
/// individually.
///
/// The guard splits along filesystem-portable lines. mtime is the portable
/// invariant: no read updates mtime on any platform, and a product-side
/// utimensat touch moves it too — asserted unconditionally. atime is
/// asserted on macOS only, where APFS's default mount does not update it
/// on read; on strictatime-class filesystems the load's own read moves it
/// (Linux CI round 12, run 43132550626: the entry's atime came back
/// exactly the parked 5 minutes later — kernel read semantics, not a
/// utime), so the probe cannot distinguish a legitimate read there and is
/// meaningless on that platform.
#[test]
fn load_touches_the_generation_recency_marker() {
    let cache = TempCache::new("recency");
    let header = save_one_entry(&cache);
    let marker = gen_dir(&cache.path, &header).join("recency");
    let entry =
        entries_dir(&cache.path, &header).join(format!("{}.entry", hex::encode(key(1, 10).id())));
    assert!(!marker.exists(), "saving never touches the marker");

    // Park the entry's times in the past: the load must leave them there.
    let past = FileTime::from_system_time(SystemTime::now() - Duration::from_mins(5));
    let _ = set_file_atime(&entry, past);
    let _ = set_file_mtime(&entry, past);

    cache
        .store(DEFAULT_CAPACITY_BYTES)
        .load::<TestPayload>(&header)
        .expect("load");

    assert!(marker.exists(), "the load created the marker");
    let meta = fs::metadata(&entry).expect("entry metadata");
    assert_eq!(
        FileTime::from_system_time(meta.modified().expect("mtime")),
        past,
        "entries are not utimed individually"
    );
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            FileTime::from_system_time(meta.accessed().expect("atime")),
            past,
            "entries are not utimed individually"
        );
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).expect("read dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn dir_size(dir: &Path) -> u64 {
    files_under(dir)
        .into_iter()
        .filter_map(|path| fs::metadata(&path).ok())
        .map(|meta| meta.len())
        .sum()
}

fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .expect("env lock")
}

#[test]
fn xdg_cache_home_selects_the_cache_root() {
    let _guard = env_lock();
    let base = TempCache::new("xdg-set");
    // SAFETY: tests run single-threaded; env access serialized by env_lock.
    unsafe { std::env::set_var("XDG_CACHE_HOME", &base.path) };
    let store = SnapshotStore::open(SnapshotConfig::default()).expect("open");
    assert_eq!(store.root(), base.path.join("dartq"));
}

#[test]
fn unset_xdg_cache_home_falls_back_to_home() {
    let _guard = env_lock();
    let base = TempCache::new("xdg-home");
    // SAFETY: tests run single-threaded; env access serialized by env_lock.
    unsafe { std::env::remove_var("XDG_CACHE_HOME") };
    unsafe { std::env::set_var("HOME", &base.path) };
    let store = SnapshotStore::open(SnapshotConfig::default()).expect("open");
    assert_eq!(store.root(), base.path.join(".cache").join("dartq"));
}

#[test]
fn relative_xdg_cache_home_is_ignored() {
    let _guard = env_lock();
    let base = TempCache::new("xdg-relative");
    // SAFETY: tests run single-threaded; env access serialized by env_lock.
    unsafe { std::env::set_var("XDG_CACHE_HOME", "relative/cache") };
    unsafe { std::env::set_var("HOME", &base.path) };
    let store = SnapshotStore::open(SnapshotConfig::default()).expect("open");
    assert_eq!(store.root(), base.path.join(".cache").join("dartq"));
}

/// The written-keys bookkeeping (#1386) tracks only landed writes, voids on
/// a stamp advance, and unrecords swept files: a delta save records exactly
/// the entries whose frames landed, a save under different tables makes
/// every key re-eligible (edge 1), an under-declared changed set records
/// only what it carried (edge 2 — the failed/partial flush shape), and a
/// shrinking re-save sweeps the unclaimed file and drops its record so a
/// rejoining key writes again. The generation stays loadable when the
/// manifest and the bookkeeping agree.
#[test]
fn written_keys_track_landed_writes_stamps_and_sweeps() {
    let cache = TempCache::new("written-keys");
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let header = test_header();
    let first = tables();
    let mut second = tables();
    second
        .strings
        .push((SnapshotStringId(2), "extra".to_string()));
    let keys = [key(1, 10), key(2, 10)];

    // Before any write, nothing is vouched: the flush face does full work.
    assert_eq!(
        store.written_keys(&header, &first, &keys),
        Vec::<EntryKey>::new()
    );

    // Both entries land; both are recorded.
    store
        .save_delta(
            &header,
            &first,
            &keys,
            &[
                Entry {
                    key: key(1, 10),
                    payload: payload("main"),
                },
                Entry {
                    key: key(2, 10),
                    payload: payload("other"),
                },
            ],
        )
        .expect("delta save");
    assert_eq!(store.written_keys(&header, &first, &keys).len(), 2);

    // A stamp advance voids every record for the generation: all keys are
    // re-eligible, and the sibling-stamp records stay void afterwards.
    assert_eq!(
        store.written_keys(&header, &second, &keys),
        Vec::<EntryKey>::new()
    );

    // A save carrying only one entry records only it — the partial-flush
    // shape must never vouch for a write that did not land.
    store
        .save_delta(
            &header,
            &second,
            &keys,
            &[Entry {
                key: key(1, 10),
                payload: payload("main"),
            }],
        )
        .expect("partial delta save");
    assert_eq!(
        store.written_keys(&header, &second, &keys),
        vec![key(1, 10)]
    );
    assert!(
        store.written_keys(&header, &first, &keys).is_empty(),
        "the second-stamp save voided the first-stamp records"
    );

    // A shrinking re-save sweeps the unclaimed file and unrecords it; the
    // surviving entry stays vouched and the generation loads exactly.
    let changed: Vec<Entry<TestPayload>> = Vec::new();
    store
        .save_delta(&header, &second, &[key(1, 10)], &changed)
        .expect("shrinking delta save");
    assert_eq!(
        store.written_keys(&header, &second, &keys),
        vec![key(1, 10)]
    );
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(snapshot.entries.len(), 1);

    // The swept key rejoins the claim: unrecorded, so a caller must (and
    // can) project it again — the record answers empty for it.
    assert_eq!(store.written_keys(&header, &second, &[key(2, 10)]), vec![]);
}

/// A fresh store instance (the daemon-restart shape) vouches for nothing
/// until it has evidence; a completed load is that evidence — the manifest
/// equality proved every entry file is on disk under the loaded stamp, so
/// the next flush skips all of it.
#[test]
fn load_seeds_the_written_keys_of_a_fresh_store() {
    let cache = TempCache::new("written-seed");
    let header = test_header();
    {
        let store = cache.store(DEFAULT_CAPACITY_BYTES);
        store
            .save(
                &header,
                &tables(),
                &[
                    Entry {
                        key: key(1, 10),
                        payload: payload("main"),
                    },
                    Entry {
                        key: key(2, 10),
                        payload: payload("other"),
                    },
                ],
            )
            .expect("save");
    }
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let keys = [key(1, 10), key(2, 10)];
    assert_eq!(
        store.written_keys(&header, &tables(), &keys),
        Vec::<EntryKey>::new()
    );
    store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(store.written_keys(&header, &tables(), &keys).len(), 2);
}

/// `save` stays authoritative over the bookkeeping: a recorded key with a
/// different payload is rewritten, never skipped — the entries passed to
/// `save` are the truth.
#[test]
fn save_rewrites_even_recorded_keys() {
    let cache = TempCache::new("written-authority");
    let store = cache.store(DEFAULT_CAPACITY_BYTES);
    let header = test_header();
    let entry = |unit: &str| Entry {
        key: key(1, 10),
        payload: payload(unit),
    };
    store
        .save(&header, &tables(), &[entry("first")])
        .expect("save");
    store
        .save(&header, &tables(), &[entry("second")])
        .expect("re-save");
    let snapshot = store.load::<TestPayload>(&header).expect("generation");
    assert_eq!(snapshot.entries[0].payload.unit, "second");
}
