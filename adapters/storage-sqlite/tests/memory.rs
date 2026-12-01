//! SQLite memory seam contract run (TASK-0182).
//!
//! Real files only: the suite owns a temporary database file, and the
//! reopen proof drops the store and reopens the same file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use memory_contract::run_memory_store_contract;
use storage_sqlite::SqliteStore;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_db() -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("runlith-memory-{}-{id}.sqlite", std::process::id()))
}

#[test]
fn sqlite_satisfies_memory_contract() {
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        storage_sqlite::SUPPORTED_SCHEMA_VERSION
    );
    let path = db.clone();
    run_memory_store_contract(&mut store, || SqliteStore::open(&path).unwrap());
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn malformed_eligible_memory_does_not_hide_later_records() {
    use memory::mint::mint_memory_id;
    use memory::model::{
        MemoryError, MemoryKind, MemoryRecord, MemorySensitivity, SourceRef, SourceRefKind,
    };
    use memory::port::MemoryStorePort;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let records = std::array::from_fn::<_, 3, _>(|index| {
        let mut record = MemoryRecord::capture(
            mint_memory_id(1_000, index as u128),
            MemoryKind::Episodic,
            format!("eligible memory {index}"),
            vec![SourceRef::new(SourceRefKind::Task, "T-1", "r1").unwrap()],
            1,
            MemorySensitivity::Project,
            vec![],
            "author",
            1_000,
            None,
            None,
        )
        .unwrap();
        record.validate("reviewer", 2_000).unwrap();
        store.capture(&record).unwrap();
        record
    });
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute(
        "UPDATE memories SET content = 'corrupt' WHERE memory_id = ?1",
        [records[1].id.as_str()],
    )
    .unwrap();
    assert!(matches!(
        store.load(&records[1].id),
        Err(MemoryError::CorruptRecord { .. })
    ));
    assert_eq!(
        store.eligible_page(2_000, Some(&records[0].id), 1).unwrap(),
        std::slice::from_ref(&records[2])
    );
    assert_eq!(
        store.list_eligible(2_000).unwrap(),
        [records[0].clone(), records[2].clone()]
    );
    drop(raw);
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn sqlite_refuses_new_self_links_and_reads_legacy_records() {
    use memory::mint::mint_memory_id;
    use memory::model::{
        MemoryError, MemoryKind, MemoryRecord, MemorySensitivity, SourceRef, SourceRefKind,
    };
    use memory::port::MemoryStorePort;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let id = mint_memory_id(1_000, 1);
    let record = MemoryRecord::capture(
        id.clone(),
        MemoryKind::Episodic,
        "test fixture",
        vec![SourceRef::new(SourceRefKind::Task, "T-1", "r1").unwrap()],
        1,
        MemorySensitivity::Project,
        vec![],
        "author",
        1_000,
        None,
        None,
    )
    .unwrap();
    let mut rejected = record.clone();
    rejected.supersedes = Some(id.clone());
    assert!(matches!(
        store.capture(&rejected),
        Err(MemoryError::InvalidInput(_))
    ));
    store.capture(&record).unwrap();
    assert!(matches!(
        store.update(&rejected),
        Err(MemoryError::InvalidInput(_))
    ));

    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute(
            "UPDATE memories SET supersedes = memory_id WHERE memory_id = ?1",
            [id.as_str()],
        )
        .unwrap();
    assert_eq!(store.load(&id).unwrap(), Some(record));

    drop(connection);
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn anchorless_semantic_records_are_refused_on_write_and_ineligible_if_historical() {
    use memory::mint::mint_memory_id;
    use memory::model::{
        AnchorFingerprint, AnchorKind, MemoryError, MemoryKind, MemoryRecord, MemorySensitivity,
        SourceRef, SourceRefKind, TrustState,
    };
    use memory::port::MemoryStorePort;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let id = mint_memory_id(1_000, 1);
    let mut record = MemoryRecord::capture(
        id.clone(),
        MemoryKind::Semantic,
        "fact",
        vec![SourceRef::new(SourceRefKind::Task, "T-1", "r1").unwrap()],
        1,
        MemorySensitivity::Project,
        vec![AnchorFingerprint::new(
            AnchorKind::Code,
            "src/lib.rs",
            format!("sha256:{}", "ab".repeat(32)),
        )
        .unwrap()],
        "author",
        1_000,
        None,
        None,
    )
    .unwrap();
    record.validate("reviewer", 2_000).unwrap();
    store.capture(&record).unwrap();
    record.anchors.clear();
    assert!(matches!(
        store.update(&record),
        Err(MemoryError::InvalidInput(_))
    ));
    assert_eq!(store.list_eligible(2_000).unwrap().len(), 1);

    let old_schema_writer = rusqlite::Connection::open(&db).unwrap();
    old_schema_writer
        .execute(
            "DELETE FROM memory_anchors WHERE memory_id = ?1",
            [id.as_str()],
        )
        .unwrap();
    let historical = store.load(&id).unwrap().unwrap();
    assert_eq!(historical.trust_state, TrustState::Confirmed);
    assert!(historical.anchors.is_empty());
    assert!(store.list_eligible(2_000).unwrap().is_empty());
    record.id = mint_memory_id(1_000, 2);
    assert!(matches!(
        store.capture(&record),
        Err(MemoryError::InvalidInput(_))
    ));

    drop(old_schema_writer);
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn contradicting_sources_survive_update_and_reopen() {
    use memory::mint::mint_memory_id;
    use memory::model::{
        MemoryKind, MemoryRecord, MemorySensitivity, SourceRef, SourceRefKind, TrustState,
    };
    use memory::port::MemoryStorePort;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let id = mint_memory_id(1_000, 1);
    let source = SourceRef::new(SourceRefKind::Task, "T-1", "r1").unwrap();
    let counterexample = SourceRef::new(SourceRefKind::Task, "T-2", "r2").unwrap();
    let mut record = MemoryRecord::capture(
        id.clone(),
        MemoryKind::Episodic,
        "claim",
        vec![source.clone()],
        1,
        MemorySensitivity::Project,
        vec![],
        "author",
        1_000,
        None,
        None,
    )
    .unwrap();
    store.capture(&record).unwrap();
    let key = record.dedup_key();
    record
        .contradict(
            "reviewer",
            vec![counterexample.clone(), counterexample.clone()],
        )
        .unwrap();
    store.update(&record).unwrap();
    drop(store);

    let store = SqliteStore::open(&db).unwrap();
    let reopened = store.load(&id).unwrap().unwrap();
    assert_eq!(reopened.trust_state, TrustState::Contradicted);
    assert_eq!(reopened.dedup_key(), key);
    assert_eq!(reopened.source_refs, [source, counterexample]);
    drop(store);
    std::fs::remove_file(&db).ok();
}
