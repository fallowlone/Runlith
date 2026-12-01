//! Migration integrity (audit F6): schema is verified against the claimed
//! version, a backup precedes real migrations, and healthy DBs are untouched.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use storage_sqlite::{SqliteStore, SUPPORTED_SCHEMA_VERSION};

struct TempDir(PathBuf);

static DIRECTORY_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl TempDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "runlith-migration-integrity-{}-{nanos}-{}",
            std::process::id(),
            DIRECTORY_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fresh_db(dir: &Path) -> PathBuf {
    let path = dir.join("state.sqlite3");
    drop(SqliteStore::open(&path).unwrap());
    path
}

fn raw(path: &Path, sql: &str) {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}

fn version(path: &Path) -> u32 {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

fn backups(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains(".pre-migrate-"))
        .collect()
}

#[test]
fn stale_version_with_missing_tables_fails_clearly_without_changes() {
    let dir = TempDir::new();
    let path = fresh_db(dir.0.as_path());
    raw(
        &path,
        "DROP TRIGGER binding_proof_consumption_no_update; \
         DROP TRIGGER binding_proof_consumption_no_delete; \
         DROP TABLE binding_proof_consumption; PRAGMA user_version = 27;",
    );

    let error = SqliteStore::open(&path)
        .err()
        .expect("must refuse")
        .to_string();

    assert!(error.contains("binding_proof_consumption"), "{error}");
    assert!(error.contains("version 27"), "{error}");
    assert_eq!(version(&path), 27);
    assert!(backups(dir.0.as_path()).is_empty());
}

#[test]
fn index_and_column_drift_refuse_before_backup_or_migration() {
    for (sql, object) in [
        (
            "DROP INDEX event_journal_task_seq",
            "event_journal_task_seq",
        ),
        (
            "ALTER TABLE projects ADD COLUMN unexpected TEXT",
            "columns of projects",
        ),
    ] {
        let dir = TempDir::new();
        let path = fresh_db(&dir.0);
        raw(&path, &format!("{sql}; PRAGMA user_version=36;"));
        let error = SqliteStore::open(&path)
            .err()
            .expect("must refuse drift")
            .to_string();
        assert!(error.contains(object), "{error}");
        assert_eq!(version(&path), 36);
        assert!(backups(&dir.0).is_empty());
    }
}

#[test]
fn healthy_old_version_migrates_with_private_backup_and_keeps_three() {
    let dir = TempDir::new();
    let path = fresh_db(dir.0.as_path());
    for round in 0..5 {
        raw(
            &path,
            "DROP TRIGGER task_transition_guard; DROP TRIGGER review_record_supersession_scope; \
             DROP TABLE org_usage_entries; DROP TABLE org_sync_envelopes; DROP TABLE org_policies; \
             DROP TABLE task_acceptance_statements; ALTER TABLE tasks DROP COLUMN requires_workspace_change; ALTER TABLE task_evidence_requirements DROP COLUMN statement; DROP TABLE org_memberships; DROP TABLE org_teams; DROP TABLE organizations; \
             DROP TABLE org_accounts; PRAGMA user_version = 36;",
        );
        drop(SqliteStore::open(&path).unwrap());
        assert_eq!(version(&path), SUPPORTED_SCHEMA_VERSION, "round {round}");
        std::thread::sleep(std::time::Duration::from_millis(3));
    }

    let found = backups(dir.0.as_path());
    assert_eq!(found.len(), 3);
    #[cfg(unix)]
    for backup in &found {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(backup).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(backup.to_string_lossy().contains("pre-migrate-v36-"));
    }
}

#[test]
fn current_version_database_is_untouched() {
    let dir = TempDir::new();
    let path = fresh_db(dir.0.as_path());
    drop(SqliteStore::open(&path).unwrap());
    assert_eq!(version(&path), SUPPORTED_SCHEMA_VERSION);
    assert!(backups(dir.0.as_path()).is_empty());
}

#[test]
fn schema_39_is_recognized_and_upgraded_to_current() {
    let dir = TempDir::new();
    let path = fresh_db(&dir.0);
    raw(
        &path,
        "DROP TRIGGER task_transition_guard; DROP TRIGGER review_record_supersession_scope;
         ALTER TABLE task_evidence_requirements DROP COLUMN statement; PRAGMA user_version = 39;",
    );

    drop(SqliteStore::open(&path).unwrap());
    assert_eq!(version(&path), SUPPORTED_SCHEMA_VERSION);
    let before = backups(&dir.0);
    assert_eq!(before.len(), 1);
    assert_eq!(version(&before[0]), 39);
}

#[test]
fn migration_keeps_the_new_backup_when_clock_is_behind_old_names() {
    let dir = TempDir::new();
    let path = fresh_db(&dir.0);
    raw(
        &path,
        "DROP TRIGGER task_transition_guard; DROP TRIGGER review_record_supersession_scope; \
         ALTER TABLE tasks DROP COLUMN requires_workspace_change; \
         ALTER TABLE task_evidence_requirements DROP COLUMN statement; PRAGMA user_version = 38;",
    );
    let older: Vec<_> = (0..3)
        .map(|index| {
            dir.0.join(format!(
                "state.sqlite3.pre-migrate-v37-999999999999999{index}"
            ))
        })
        .collect();
    for backup in &older {
        std::fs::copy(&path, backup).unwrap();
    }

    drop(SqliteStore::open(&path).unwrap());
    let kept = backups(&dir.0);
    assert_eq!(kept.len(), 3);
    let just_created = kept.iter().find(|path| !older.contains(path)).unwrap();
    assert_eq!(version(just_created), 38);
}

/// Checked-in migration files grouped by the schema version they bring the
/// database to, read from disk so the next migration is covered without
/// touching this test. A version may span several files (0032 plus its guard).
fn migration_files_by_version() -> Vec<(u32, Vec<PathBuf>)> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
        .collect();
    files.sort();
    let mut grouped: Vec<(u32, Vec<PathBuf>)> = Vec::new();
    for file in files {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let version: u32 = name[..4].parse().expect("migration files start with NNNN");
        match grouped.last_mut() {
            Some((last, paths)) if *last == version => paths.push(file),
            _ => grouped.push((version, vec![file])),
        }
    }
    grouped
}

/// Replays the checked-in migrations `0001..=version` onto a raw database and
/// stamps `user_version`, reproducing a database the adapter left at `version`.
fn raw_database_at(path: &Path, version: u32) -> Connection {
    let connection = Connection::open(path).unwrap();
    for (_, files) in migration_files_by_version()
        .iter()
        .filter(|(number, _)| *number <= version)
    {
        for file in files {
            connection
                .execute_batch(&std::fs::read_to_string(file).unwrap())
                .unwrap();
        }
    }
    connection
        .pragma_update(None, "user_version", version)
        .unwrap();
    // The store refuses a database file that is not private.
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    connection
}

/// One human decision with children in every table that references it.
fn insert_human_decision(connection: &Connection) {
    let fingerprint = format!("sha256:{}", "a".repeat(64));
    connection
        .execute_batch(
            "INSERT INTO projects (id, name) VALUES ('p1', 'project');
             INSERT INTO tasks (id, project_id, objective, state)
                 VALUES ('t1', 'p1', 'objective', 'BLOCKED');",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO planning_input_snapshots
             (snapshot_id, plan_branch_id, task_ref, expected_plan_head, baseline_risk,
              policy_fingerprint, input_fingerprint, created_at_ms)
             VALUES ('snap-1', 'branch-1', 't1', 0, 'low', 'policy:1', ?1, 1)",
            rusqlite::params![fingerprint],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO human_decision_requests
             (request_id, request_version, task_id, plan_branch_id, reason, risk_class,
              status, created_at_ms, task_state, task_event_seq, plan_head,
              planning_input_snapshot_id, planning_input_fingerprint, policy_fingerprint)
             VALUES ('req-1', 1, 't1', 'branch-1', 'NO_PROGRESS', 'low',
                     'PENDING', 1, 'BLOCKED', 0, 0, 'snap-1', ?1, 'policy:1')",
            rusqlite::params![fingerprint],
        )
        .unwrap();
    connection
        .execute_batch(
            "INSERT INTO human_decision_scope_roots (request_id, position, scope_root)
                 VALUES ('req-1', 0, 'repo:src'), ('req-1', 1, 'repo:docs');
             INSERT INTO human_decision_options (request_id, position, continuation)
                 VALUES ('req-1', 0, 'RESUME'), ('req-1', 1, 'ABORT');
             INSERT INTO human_decision_evidence (request_id, position, evidence_ref)
                 VALUES ('req-1', 0, 'evidence:1');",
        )
        .unwrap();
}

fn count(connection: &Connection, sql: &str) -> i64 {
    connection.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn assert_human_decision_survived(path: &Path) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys = ON")
        .unwrap();
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM human_decision_requests WHERE request_id = 'req-1' AND task_id = 't1' AND status = 'PENDING'"),
        1
    );
    assert_eq!(
        count(
            &connection,
            "SELECT COUNT(*) FROM human_decision_scope_roots"
        ),
        2
    );
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM human_decision_options"),
        2
    );
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM human_decision_evidence"),
        1
    );
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    // Every child still points at the canonical parent, never at the
    // temporary rebuild name, and enforcement is live.
    for child in [
        "human_decision_scope_roots",
        "human_decision_options",
        "human_decision_evidence",
    ] {
        let parents: Vec<String> = connection
            .prepare(&format!(
                "SELECT \"table\" FROM pragma_foreign_key_list('{child}')"
            ))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(parents, ["human_decision_requests"], "{child}");
    }
    assert!(connection
        .execute(
            "INSERT INTO human_decision_scope_roots (request_id, position, scope_root) \
             VALUES ('missing', 0, 'x')",
            [],
        )
        .is_err());
}

#[test]
fn populated_v29_database_with_human_decisions_upgrades_to_the_latest_version() {
    let dir = TempDir::new();
    let path = dir.0.join("state.sqlite3");
    {
        let connection = raw_database_at(&path, 29);
        insert_human_decision(&connection);
    }

    let store = SqliteStore::open(&path).expect("populated v29 database must migrate");
    assert_eq!(store.schema_version().unwrap(), SUPPORTED_SCHEMA_VERSION);
    drop(store);

    assert_eq!(version(&path), SUPPORTED_SCHEMA_VERSION);
    assert_human_decision_survived(&path);
    assert_eq!(backups(&dir.0).len(), 1);
}

#[test]
fn populated_database_upgrades_to_the_latest_version_from_every_version_after_29() {
    for from in 29..SUPPORTED_SCHEMA_VERSION {
        let dir = TempDir::new();
        let path = dir.0.join("state.sqlite3");
        {
            let connection = raw_database_at(&path, from);
            insert_human_decision(&connection);
        }

        let opened = SqliteStore::open(&path);
        let error = opened.as_ref().err().map(ToString::to_string);
        assert!(
            error.is_none(),
            "v{from} refused: {}",
            error.unwrap_or_default()
        );
        drop(opened);

        assert_eq!(version(&path), SUPPORTED_SCHEMA_VERSION, "from v{from}");
        assert_human_decision_survived(&path);
    }
}

#[test]
fn populated_v40_candidate_assessment_survives_rebuild_with_selection_guard() {
    let dir = TempDir::new();
    let path = dir.0.join("state.sqlite3");
    let digest = format!("sha256:{}", "a".repeat(64));
    let oid = "b".repeat(40);
    let deletions = format!("candidate-deletions/v1\n7372632f6f6c64|100644|{digest}\n");
    let before = {
        let connection = raw_database_at(&path, 40);
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             INSERT INTO projects (id, name) VALUES ('p1', 'project');
             INSERT INTO tasks (id, project_id, objective, state) VALUES ('t1', 'p1', 'candidate', 'DRAFT');
             INSERT INTO executions (id, task_id) VALUES ('e1', 't1');
             INSERT INTO execution_attempts (attempt_id, execution_id, position, provider_ref)
                 VALUES ('a1', 'e1', 0, 'fixture');"
        ).unwrap();
        connection
            .execute(
                "INSERT INTO observed_effects
             (effect_id, subject_ref, subject_fingerprint, effect_kind, captured_by, captured_at,
              payload_ref, execution_id, attempt_id, runtime_ref, record_fingerprint)
             VALUES ('effect1', 'subject', ?1, 'TEST_SUITE_RESULT', 'runlith.local-harness.v1',
                     '2026-11-29T00:00:00Z', 'result', 'e1', 'a1', 'runtime', ?1)",
                [&digest],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO candidate_input_operations
             (execution_id, attempt_id, task_id, operation_id, base_revision, selected_commit_oid,
              requirement_revision, policy_revision, policy_fingerprint, criterion_id, selector,
              selector_path, selector_literal, status, started_at_ms, updated_at_ms)
             VALUES ('e1', 'a1', 't1', 'op1', ?1, ?1, 'req1', 1, ?2, 'c1',
                     'candidate.file-contains.v1', 'src/lib.rs', 'accepted', 'RESULT_ADMITTED', 1, 2)",
            rusqlite::params![oid, digest],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO candidate_input_assessments VALUES
             ('assessment1', 'effect1', 't1', 'e1', 'a1', 'subject', 'req1', 1, ?1, 'c1',
              'candidate.file-contains.v1', 'src/lib.rs', 'accepted', 'invocation', 'evaluator',
              'runtime', 'enforcement', ?2, ?2, ?1, ?2, ?2, ?1, 'checkpoint', 'INTACT', 1, 2,
              ?3, 1, ?1, '/trusted/evaluator', 'toolchain', 'native', ?1, 3, 1)",
                rusqlite::params![digest, oid, deletions],
            )
            .unwrap();
        connection
            .query_row("SELECT * FROM candidate_input_assessments", [], |row| {
                (0..row.as_ref().column_count())
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
    };

    let store = SqliteStore::open(&path).expect("populated v40 candidate table must migrate");
    assert_eq!(store.schema_version().unwrap(), SUPPORTED_SCHEMA_VERSION);
    drop(store);
    let connection = Connection::open(&path).unwrap();
    let after = connection
        .query_row("SELECT * FROM candidate_input_assessments", [], |row| {
            (0..row.as_ref().column_count())
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    assert_eq!(before, after);
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(count(&connection, "SELECT COUNT(*) FROM pragma_index_list('candidate_input_assessments') WHERE name = 'candidate_input_assessments_task_idx'"), 1);
    let error = connection.execute(
        "INSERT INTO candidate_input_assessments
         SELECT 'assessment2', effect_id, task_id, 'missing-execution', attempt_id, subject_ref,
                requirement_revision, policy_revision, policy_fingerprint, criterion_id, selector,
                selector_path, selector_literal, invocation_id, evaluator_ref, runtime_ref,
                enforcement_ref, base_commit_oid, base_tree_oid, base_manifest_sha256,
                candidate_commit_oid, candidate_tree_oid, candidate_manifest_sha256, checkpoints,
                integrity_outcome, started_at_ms, completed_at_ms, deletions,
                invocation_descriptor_version, invocation_descriptor_sha256, evaluator_executable,
                toolchain_ref, runner_backend, runner_plan_sha256, runner_enforced_axes, runner_env_isolated
         FROM candidate_input_assessments",
        [],
    ).unwrap_err();
    assert!(error
        .to_string()
        .contains("candidate assessment requires its selection row"));
    let backup = backups(&dir.0);
    assert_eq!(backup.len(), 1);
    assert_eq!(version(&backup[0]), 40);
    drop(SqliteStore::open(&path).expect("upgraded database reopens"));
}

#[test]
fn every_migration_file_is_covered_by_the_supported_schema_version() {
    let versions: Vec<u32> = migration_files_by_version()
        .iter()
        .map(|(number, _)| *number)
        .collect();
    let expected: Vec<u32> = (1..=SUPPORTED_SCHEMA_VERSION).collect();
    assert_eq!(
        versions, expected,
        "migrations must be contiguous and end at SUPPORTED_SCHEMA_VERSION"
    );
}
