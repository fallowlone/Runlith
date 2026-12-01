//! SQLite routine seam contract run (TASK-0191).
use background_contract::run_routine_store_contract;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use storage_sqlite::SqliteStore;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn stale_deferred_tick_preserves_the_newer_due_time() {
    use background::port::RoutineStorePort;

    let path = fresh_db();
    let mut store = SqliteStore::open(&path).unwrap();
    let def = background_contract::fixtures::authorized(1);
    store.define(&def).unwrap();
    let mut other = SqliteStore::open(&path).unwrap();
    store
        .defer_tick(&def.id, def.next_run_at, def.next_run_at + 1000)
        .unwrap();
    other
        .defer_tick(&def.id, def.next_run_at, def.next_run_at + 2000)
        .unwrap();
    assert_eq!(
        other.load(&def.id).unwrap().unwrap().next_run_at,
        def.next_run_at + 1000
    );
    drop((store, other));
    std::fs::remove_file(path).unwrap();
}

fn fresh_db() -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "runlith-routines-{}-{id}.sqlite",
        std::process::id()
    ))
}

#[test]
fn sqlite_satisfies_routine_contract() {
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        storage_sqlite::SUPPORTED_SCHEMA_VERSION
    );
    let path = db.clone();
    run_routine_store_contract(&mut store, || SqliteStore::open(&path).unwrap());
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn finish_run_is_atomic_when_run_update_fails() {
    use background::model::{CapabilityScope, RoutineDefinition, RoutineRun, RunStatus};
    use background::{
        mint::{mint_routine_id, mint_run_id},
        port::RoutineStorePort,
    };
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let mut def = RoutineDefinition::define(
        mint_routine_id(1_000, 1),
        "r",
        "o",
        60,
        CapabilityScope::ReadOnly,
        3,
        "author",
        1_000,
    )
    .unwrap();
    def.authorize("operator", 1_000).unwrap();
    store.define(&def).unwrap();
    let mut run = RoutineRun::start(mint_run_id(2_000, 1), def.id.clone(), 2_000).unwrap();
    store.start_run(&run).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER boom BEFORE UPDATE ON routine_runs BEGIN SELECT RAISE(ABORT,'boom'); END;",
        )
        .unwrap();
    run.complete("e", 2_000).unwrap();
    def.record_completion(2_000).unwrap();
    assert!(store.finish_run(&def, &run).is_err());
    drop(store);
    let store = SqliteStore::open(&db).unwrap();
    let stored = store.load_run(&run.id).unwrap().unwrap();
    assert_eq!(stored.status, RunStatus::Running, "run must roll back");
    assert_eq!(store.load(&def.id).unwrap().unwrap().runs_completed, 0);
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn completion_cannot_spend_the_same_remaining_budget_twice() {
    use background::model::{RoutineRun, RunStatus};
    use background::port::RoutineStorePort;
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let mut definition = background_contract::fixtures::authorized(10);
    definition.budget_max_runs = 1;
    store.define(&definition).unwrap();
    let mut first = RoutineRun::start(
        background::mint::mint_run_id(2000, 1),
        definition.id.clone(),
        2000,
    )
    .unwrap();
    let mut second = RoutineRun::start(
        background::mint::mint_run_id(2000, 2),
        definition.id.clone(),
        2000,
    )
    .unwrap();
    store.start_run(&first).unwrap();
    store.start_run(&second).unwrap();
    first.complete("receipt:first", 2001).unwrap();
    second.complete("receipt:second", 2001).unwrap();
    definition.record_completion(2001).unwrap();
    store.finish_run(&definition, &first).unwrap();
    assert!(store.finish_run(&definition, &second).is_err());
    drop(store);
    let store = SqliteStore::open(&db).unwrap();
    assert_eq!(
        store.load(&definition.id).unwrap().unwrap().runs_completed,
        1
    );
    assert_eq!(
        store.load_run(&first.id).unwrap().unwrap().status,
        RunStatus::Completed
    );
    assert_eq!(
        store.load_run(&second.id).unwrap().unwrap().status,
        RunStatus::Running
    );
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn routine_pages_exclude_cursor_and_do_not_decode_later_rows() {
    use background::mint::mint_run_id;
    use background::model::RoutineRun;
    use background::port::RoutineStorePort;
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let first = background_contract::fixtures::authorized(1);
    let second = background_contract::fixtures::authorized(2);
    store.define(&first).unwrap();
    store.define(&second).unwrap();
    let earlier = RoutineRun::start(mint_run_id(2000, 1), first.id.clone(), 3000).unwrap();
    let later = RoutineRun::start(mint_run_id(2000, 2), first.id.clone(), 2000).unwrap();
    store.start_run(&earlier).unwrap();
    store.start_run(&later).unwrap();
    assert_eq!(store.latest_run(&first.id).unwrap(), Some(earlier.clone()));
    assert_eq!(
        store.definitions_page(None, 1).unwrap(),
        std::slice::from_ref(&first)
    );
    assert_eq!(
        store.definitions_page(Some(&first.id), 1).unwrap(),
        std::slice::from_ref(&second)
    );
    assert!(store
        .definitions_page(Some(&second.id), 1)
        .unwrap()
        .is_empty());
    assert_eq!(
        store.history_page(None, 1).unwrap(),
        std::slice::from_ref(&earlier)
    );
    assert_eq!(
        store.history_page(Some(&earlier.id), 1).unwrap(),
        std::slice::from_ref(&later)
    );
    assert!(store.history_page(Some(&later.id), 1).unwrap().is_empty());
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    raw.execute(
        "UPDATE routines SET created_at = -1 WHERE routine_id = ?1",
        [second.id.as_str()],
    )
    .unwrap();
    raw.execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    raw.execute(
        "UPDATE routine_runs SET started_at = -1 WHERE run_id = ?1",
        [later.id.as_str()],
    )
    .unwrap();
    assert!(store.list().is_err());
    assert!(store.list_runs(&first.id).is_err());
    assert_eq!(store.definitions_page(None, 1).unwrap(), [first]);
    assert_eq!(store.history_page(None, 1).unwrap(), [earlier]);
    drop(raw);
    drop(store);
    std::fs::remove_file(db).unwrap();
}
