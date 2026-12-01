//! SQLite continuity seam contract run (TASK-0171).
//!
//! Real files only: the suite owns a temporary database file, and the
//! reopen proof drops the store and reopens the same file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use continuity_contract::run_continuity_store_contract;
use storage_sqlite::SqliteStore;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_db() -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "runlith-continuity-{}-{id}.sqlite",
        std::process::id()
    ))
}

#[test]
fn sqlite_satisfies_continuity_contract() {
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let path = db.clone();
    run_continuity_store_contract(&mut store, || SqliteStore::open(&path).unwrap());
    drop(store);
    std::fs::remove_file(&db).ok();
}

#[test]
fn recording_budget_telemetry_caps_retained_events() {
    use context_engine::mint::mint_plan_id;
    use continuity::model::BudgetEvent;
    use continuity::port::ContinuityStorePort;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let raw = rusqlite::Connection::open(&db).unwrap();
    let plan = mint_plan_id(1, 0);
    raw.execute(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < 4096)
         INSERT INTO continuity_budget_events (plan_ref, hard, recorded_at)
         SELECT ?1, 0, n FROM seq",
        [plan.as_str()],
    )
    .unwrap();
    store
        .record_budget_event(&BudgetEvent {
            plan_ref: plan,
            hard: true,
            recorded_at: 1,
        })
        .unwrap();
    let retained = raw
        .query_row(
            "SELECT count(*), min(event_id), sum(hard) FROM continuity_budget_events",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(retained, (4096, 2, 1));
    drop(raw);
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn one_committed_checkpoint_owns_the_epoch_recovery() {
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures::{checkpoint, epoch};

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let root = epoch(101, "T-R", "E-R", 0);
    let first = checkpoint(101, &root, vec![]);
    let second = checkpoint(102, &root, vec![]);
    store.open_chain(&root).unwrap();
    store.stage_checkpoint(&first, &[]).unwrap();
    store.stage_checkpoint(&second, &[]).unwrap();
    let receipt = store.commit_checkpoint(&first.id, 5_000).unwrap();
    assert!(store.commit_checkpoint(&second.id, 5_001).is_err());
    assert_eq!(store.commit_checkpoint(&first.id, 5_002).unwrap(), receipt);
    let pending = store.pending_activations().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].checkpoint_id, first.id);
    let successor = epoch(102, "T-R", "E-R", 1);
    store
        .activate_successor(&first.id, &successor, 6_000)
        .unwrap();
    assert!(store.pending_activations().unwrap().is_empty());
    drop(store);
    // Model an outstanding activation written by the old store for a
    // second checkpoint that never owned the epoch.
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute(
        "UPDATE continuity_checkpoints SET state = 'COMMITTED', committed_at = 5001,
         store_revision = 2 WHERE checkpoint_id = ?1",
        [second.id.as_str()],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO continuity_activations (checkpoint_id, started_at) VALUES (?1, 5001)",
        [second.id.as_str()],
    )
    .unwrap();
    drop(raw);
    let reopened = SqliteStore::open(&db).unwrap();
    assert!(reopened.pending_activations().unwrap().is_empty());
    drop(reopened);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn checkpoints_do_not_cross_epoch_note_boundaries_or_parent_chains() {
    use continuity::model::ContinuityError;
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures::{checkpoint, epoch, note};

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let first = epoch(900, "T-FIRST", "E-FIRST", 0);
    let second = epoch(901, "T-SECOND", "E-SECOND", 0);
    for genesis in [&first, &second] {
        store.open_chain(genesis).unwrap();
    }
    let source = note(900, &first.id);
    let parent = checkpoint(900, &first, vec![source.id.clone()]);
    store
        .stage_checkpoint(&parent, std::slice::from_ref(&source))
        .unwrap();
    store.commit_checkpoint(&parent.id, 5_000).unwrap();
    let foreign_note = checkpoint(901, &second, vec![source.id.clone()]);
    assert!(matches!(
        store.stage_checkpoint(&foreign_note, &[]),
        Err(ContinuityError::InvalidInput(_))
    ));
    let next = epoch(902, "T-FIRST", "E-FIRST", 1);
    store.activate_successor(&parent.id, &next, 6_000).unwrap();
    let previous_epoch_note = checkpoint(902, &next, vec![source.id]);
    assert!(matches!(
        store.stage_checkpoint(&previous_epoch_note, &[]),
        Err(ContinuityError::InvalidInput(_))
    ));
    let mut foreign_parent = checkpoint(903, &second, vec![]);
    foreign_parent.parent_checkpoint = Some(parent.id.clone());
    store.stage_checkpoint(&foreign_parent, &[]).unwrap();
    assert!(matches!(
        store.commit_checkpoint(&foreign_parent.id, 7_000),
        Err(ContinuityError::MissingCheckpoint(_))
    ));
    assert!(store.load_checkpoint(&foreign_parent.id).unwrap().is_none());

    let mut valid = checkpoint(904, &next, vec![]);
    valid.parent_checkpoint = Some(parent.id);
    store.stage_checkpoint(&valid, &[]).unwrap();
    store.commit_checkpoint(&valid.id, 7_000).unwrap();
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn history_search_filters_notes_and_checkpoints_by_sensitivity() {
    use continuity::history::{HistoryKind, SearchFilters};
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures::{checkpoint, epoch, note};

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let genesis = epoch(100, "T-H", "E-H", 0);
    store.open_chain(&genesis).unwrap();
    let note = note(100, &genesis.id);
    let point = checkpoint(100, &genesis, vec![note.id.clone()]);
    store.stage_checkpoint(&point, &[note]).unwrap();
    store.commit_checkpoint(&point.id, 5_000).unwrap();

    let filters = |sensitivity: &str, kind: HistoryKind| SearchFilters {
        epoch: Some(genesis.id.clone()),
        metadata: vec![
            ("sensitivity".to_owned(), sensitivity.to_owned()),
            ("kind".to_owned(), kind.as_str().to_owned()),
        ],
        ..Default::default()
    };
    for kind in [HistoryKind::Note, HistoryKind::Checkpoint] {
        let hits = store
            .search_history("", &filters("PROJECT", kind), 6_000)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, kind);
        assert!(store
            .search_history("", &filters("PUBLIC", kind), 6_000)
            .unwrap()
            .is_empty());
    }
    drop(store);
    std::fs::remove_file(db).unwrap();
}

#[test]
fn strongest_history_match_can_precede_a_thousand_newer_matches() {
    use continuity::history::{HistoryKind, SearchFilters, HISTORY_SEARCH_LIMIT};
    use continuity::model::NoteBody;
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures::{checkpoint, epoch, note};

    const HOUR_MS: u64 = 3_600_000;
    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let old = epoch(400, "T-rank", "E-rank", 0);
    store.open_chain(&old).unwrap();
    let mut best = note(400, &old.id);
    best.body = NoteBody::Inline("migration migration migration migration".to_owned());
    let first = checkpoint(400, &old, vec![best.id.clone()]);
    store.stage_checkpoint(&first, &[best]).unwrap();
    store.commit_checkpoint(&first.id, HOUR_MS).unwrap();
    let recent = epoch(401, "T-rank", "E-rank", 1);
    store
        .activate_successor(&first.id, &recent, 2 * HOUR_MS)
        .unwrap();
    let notes = (0..1_001)
        .map(|index| {
            let mut candidate = note(index + 500, &recent.id);
            candidate.body = NoteBody::Inline(format!("migration entry {index}"));
            candidate
        })
        .collect::<Vec<_>>();
    let ids = notes.iter().map(|entry| entry.id.clone()).collect();
    let second = checkpoint(401, &recent, ids);
    store.stage_checkpoint(&second, &notes).unwrap();
    store.commit_checkpoint(&second.id, 9 * HOUR_MS).unwrap();

    let hits = store
        .search_history("migration", &SearchFilters::default(), 100 * HOUR_MS)
        .unwrap();
    drop(store);
    std::fs::remove_file(db).unwrap();

    assert_eq!(hits.len(), HISTORY_SEARCH_LIMIT);
    assert_eq!(hits[0].kind, HistoryKind::Note);
    assert_eq!(hits[0].epoch_id, old.id);
}

// Budget events and session links have no read path through the seam
// (append-only evidence), so a raw-SQL probe asserts the rows land.
#[test]
fn append_only_rows_land() {
    use agent_runtime::AttemptId;
    use context_engine::model::ContextPlanId;
    use continuity::model::{BudgetEvent, SessionLink};
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let genesis = fixtures::epoch(900, "T-PROBE", "E-PROBE", 0);
    store.open_chain(&genesis).unwrap();
    store
        .link_session(&SessionLink {
            session_ref: "probe:ses".to_owned(),
            epoch_id: genesis.id.clone(),
            attempt_ref: AttemptId::new("A-PROBE").unwrap(),
            provider_id: agent_runtime::ProviderRef::new("probe").unwrap(),
            linked_at: 1000,
        })
        .unwrap();
    store
        .record_budget_event(&BudgetEvent {
            plan_ref: ContextPlanId::new(fixtures::PLAN_ID).unwrap(),
            hard: true,
            recorded_at: 1000,
        })
        .unwrap();
    drop(store);

    let raw = rusqlite::Connection::open(&db).unwrap();
    let links: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM continuity_session_links
             WHERE session_ref = 'probe:ses' AND attempt_ref = 'A-PROBE'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(links, 1);
    let events: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM continuity_budget_events WHERE hard = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(events, 1);
    std::fs::remove_file(&db).ok();
}

// CR-10: unknown-major rows refuse on read paths. Staging refuses v2
// at write, so the probe hand-inserts a committed v2 row.
#[test]
fn unknown_major_refuses_on_read() {
    use continuity::model::{CheckpointId, ContinuityError};
    use continuity::port::ContinuityStorePort;
    use continuity_contract::fixtures;

    let db = fresh_db();
    let mut store = SqliteStore::open(&db).unwrap();
    let genesis = fixtures::epoch(910, "T-V2", "E-V2", 0);
    store.open_chain(&genesis).unwrap();
    drop(store);

    let raw = rusqlite::Connection::open(&db).unwrap();
    let id = "ctxckpt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    raw.execute(
        "INSERT INTO continuity_checkpoints
         (checkpoint_id, epoch_ref, task_ref, execution_ref, created_at,
          format_version, parent_checkpoint, continuation, context_plan_ref,
          sensitivity_ceiling, state, staged_hash, committed_at, store_revision)
         VALUES (?1, ?2, 'T-V2', 'E-V2', 1000, 131072, NULL, '', ?3,
                 'PUBLIC', 'COMMITTED', ?4, 1000, 1)",
        rusqlite::params![
            id,
            genesis.id.as_str(),
            fixtures::PLAN_ID,
            format!("sha256:{}", "a".repeat(64)),
        ],
    )
    .unwrap();
    drop(raw);

    let store = SqliteStore::open(&db).unwrap();
    let err = store
        .load_checkpoint(&CheckpointId::new(id).unwrap())
        .unwrap_err();
    assert!(
        matches!(err, ContinuityError::UnknownVersion(_)),
        "unknown majors must refuse on read, got {err}"
    );
    std::fs::remove_file(&db).ok();
}
