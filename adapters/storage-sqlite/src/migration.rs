//! Deterministic checked-in migrations with an explicit schema version.
//!
//! Versioning uses SQLite `PRAGMA user_version`: 0 means a fresh database,
//! 43 is the supported version (`0001_task_core.sql`, then
//! `0002_event_journal.sql`, then `0003_event_scope.sql`, then
//! `0004_runtime_core.sql`, then `0005_workspace_leases.sql`, then
//! `0006_attempt_reservations.sql`, then
//! `0007_managed_identity_reservations.sql`, then `0008_approvals.sql`, then
//! `0009_secret_refs.sql`, then `0010_security_audit.sql`, then
//! `0011_workspace_trusted_anchor.sql`, then `0012_plan_persistence.sql`, then
//! `0013_plan_cost_receipts.sql`, then `0014_plan_guardrails.sql`, then
//! `0015_human_decisions.sql`, then `0016_g7_closure_remediation.sql`, then
//! `0017_evidence_requirements.sql`, then
//! `0018_planning_input_evidence_requirements.sql`, then
//! `0019_observed_effects.sql`, then `0020_task_prerequisites.sql`, then
//! `0021_test_mutation_policy.sql`, then `0022_candidate_input_assessments.sql`,
//! then `0023_claim_verification.sql`, then `0024_candidate_operations_hardening.sql`,
//! then `0025_review_authority.sql`, then `0026_binding_proof_consumption.sql`, then
//! `0027_side_effect_intents.sql`, then `0028_context_selection.sql`, then
//! `0029_continuity.sql`, then `0030_takeover.sql`, then `0031_journal_append_only.sql`,
//! then `0032_journal_hash_chain.sql`, then `0033_observed_effect_fingerprint.sql`,
//! then `0034_memory.sql`, then
//! `0035_routines.sql`, then `0036_workers.sql`, then
//! `0037_organizations.sql`, then `0038_task_acceptance_statements.sql`, then
//! `0039_task_requires_workspace_change.sql`, then
//! `0040_requirement_statement.sql`, `0041_candidate_deletion_capacity.sql`
//! `0042_review_supersession_scope.sql` and `0043_task_transition_guard.sql`). Newer
//! versions fail closed; re-opening the current version is a no-op (never
//! destructively re-applied). Executing migrations inside one SQLite
//! transaction is storage consistency only — not TASK-0024 event atomicity.

use rusqlite::{Connection, OptionalExtension};

use crate::error::{StorageError, StorageResult};

/// Schema version this adapter understands.
pub const SUPPORTED_SCHEMA_VERSION: u32 = 43;

const MIGRATION_0001: &str = include_str!("../migrations/0001_task_core.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_event_journal.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_event_scope.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_runtime_core.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_workspace_leases.sql");
const MIGRATION_0006: &str = include_str!("../migrations/0006_attempt_reservations.sql");
const MIGRATION_0007: &str = include_str!("../migrations/0007_managed_identity_reservations.sql");
const MIGRATION_0008: &str = include_str!("../migrations/0008_approvals.sql");
const MIGRATION_0009: &str = include_str!("../migrations/0009_secret_refs.sql");
const MIGRATION_0010: &str = include_str!("../migrations/0010_security_audit.sql");
const MIGRATION_0011: &str = include_str!("../migrations/0011_workspace_trusted_anchor.sql");
const MIGRATION_0012: &str = include_str!("../migrations/0012_plan_persistence.sql");
const MIGRATION_0013: &str = include_str!("../migrations/0013_plan_cost_receipts.sql");
const MIGRATION_0014: &str = include_str!("../migrations/0014_plan_guardrails.sql");
const MIGRATION_0015: &str = include_str!("../migrations/0015_human_decisions.sql");
const MIGRATION_0016: &str = include_str!("../migrations/0016_g7_closure_remediation.sql");
const MIGRATION_0017: &str = include_str!("../migrations/0017_evidence_requirements.sql");
const MIGRATION_0018: &str =
    include_str!("../migrations/0018_planning_input_evidence_requirements.sql");
const MIGRATION_0019: &str = include_str!("../migrations/0019_observed_effects.sql");
const MIGRATION_0020: &str = include_str!("../migrations/0020_task_prerequisites.sql");
const MIGRATION_0021: &str = include_str!("../migrations/0021_test_mutation_policy.sql");
const MIGRATION_0022: &str = include_str!("../migrations/0022_candidate_input_assessments.sql");
const MIGRATION_0023: &str = include_str!("../migrations/0023_claim_verification.sql");
const MIGRATION_0024: &str = include_str!("../migrations/0024_candidate_operations_hardening.sql");
const MIGRATION_0025: &str = include_str!("../migrations/0025_review_authority.sql");
const MIGRATION_0026: &str = include_str!("../migrations/0026_binding_proof_consumption.sql");
const MIGRATION_0027: &str = include_str!("../migrations/0027_side_effect_intents.sql");
const MIGRATION_0028: &str = include_str!("../migrations/0028_context_selection.sql");
const MIGRATION_0029: &str = include_str!("../migrations/0029_continuity.sql");
const MIGRATION_0030: &str = include_str!("../migrations/0030_takeover.sql");
const MIGRATION_0031: &str = include_str!("../migrations/0031_journal_append_only.sql");
const MIGRATION_0032: &str = include_str!("../migrations/0032_journal_hash_chain.sql");
const MIGRATION_0033: &str = include_str!("../migrations/0033_observed_effect_fingerprint.sql");
const MIGRATION_0034: &str = include_str!("../migrations/0034_memory.sql");
const MIGRATION_0035: &str = include_str!("../migrations/0035_routines.sql");
const MIGRATION_0036: &str = include_str!("../migrations/0036_workers.sql");
const MIGRATION_0037: &str = include_str!("../migrations/0037_organizations.sql");
const MIGRATION_0038: &str = include_str!("../migrations/0038_task_acceptance_statements.sql");
const MIGRATION_0039: &str = include_str!("../migrations/0039_task_requires_workspace_change.sql");
const MIGRATION_0040: &str = include_str!("../migrations/0040_requirement_statement.sql");
const MIGRATION_0041: &str = include_str!("../migrations/0041_candidate_deletion_capacity.sql");
const MIGRATION_0042: &str = include_str!("../migrations/0042_review_supersession_scope.sql");
const MIGRATION_0043: &str = include_str!("../migrations/0043_task_transition_guard.sql");
pub(crate) const MIGRATION_0032_GUARD: &str =
    include_str!("../migrations/0032_journal_hash_chain_guard.sql");

mod guard;

/// Applies pending migrations to `connection`, which must already have
/// `PRAGMA foreign_keys = ON`. Migrations run in order inside one SQLite
/// transaction; each applies at most once. Historical migrations are never
/// modified. Returns the resulting schema version. Concurrent first-time
/// openers serialize inside (see body).
pub(crate) fn migrate(connection: &mut Connection) -> StorageResult<u32> {
    let found: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if found > SUPPORTED_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            found,
            supported: SUPPORTED_SCHEMA_VERSION,
        });
    }
    if found == SUPPORTED_SCHEMA_VERSION {
        return Ok(found);
    }
    if found > 0 {
        guard::verify_schema_matches_version(connection, found)?;
        guard::backup_before_migrate(connection, found)?;
    }
    // IMMEDIATE like every other write transaction in this adapter:
    // concurrent opens on a fresh database must serialize at BEGIN.
    // The version is re-checked *inside*: the loser observes the
    // winner's version and stops instead of re-applying DDL onto
    // existing tables (TASK-0047 found two racing opens both running
    // 0001 on a fresh database).
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: u32 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current > SUPPORTED_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            found: current,
            supported: SUPPORTED_SCHEMA_VERSION,
        });
    }
    if current == SUPPORTED_SCHEMA_VERSION {
        transaction.rollback()?;
        return Ok(current);
    }
    let fk_baseline = guard::foreign_key_violations(&transaction)?;
    if current < 1 {
        transaction.execute_batch(MIGRATION_0001).map_err(|error| {
            StorageError::Migration(format!("0001_task_core.sql failed: {error}"))
        })?;
    }
    if current < 2 {
        transaction.execute_batch(MIGRATION_0002).map_err(|error| {
            StorageError::Migration(format!("0002_event_journal.sql failed: {error}"))
        })?;
    }
    if current < 3 {
        transaction.execute_batch(MIGRATION_0003).map_err(|error| {
            StorageError::Migration(format!("0003_event_scope.sql failed: {error}"))
        })?;
    }
    if current < 4 {
        transaction.execute_batch(MIGRATION_0004).map_err(|error| {
            StorageError::Migration(format!("0004_runtime_core.sql failed: {error}"))
        })?;
    }
    if current < 5 {
        transaction.execute_batch(MIGRATION_0005).map_err(|error| {
            StorageError::Migration(format!("0005_workspace_leases.sql failed: {error}"))
        })?;
    }
    if current < 6 {
        transaction.execute_batch(MIGRATION_0006).map_err(|error| {
            StorageError::Migration(format!("0006_attempt_reservations.sql failed: {error}"))
        })?;
    }
    if current < 7 {
        transaction.execute_batch(MIGRATION_0007).map_err(|error| {
            StorageError::Migration(format!(
                "0007_managed_identity_reservations.sql failed: {error}"
            ))
        })?;
    }
    if current < 8 {
        transaction.execute_batch(MIGRATION_0008).map_err(|error| {
            StorageError::Migration(format!("0008_approvals.sql failed: {error}"))
        })?;
    }
    if current < 9 {
        transaction.execute_batch(MIGRATION_0009).map_err(|error| {
            StorageError::Migration(format!("0009_secret_refs.sql failed: {error}"))
        })?;
    }
    if current < 10 {
        transaction.execute_batch(MIGRATION_0010).map_err(|error| {
            StorageError::Migration(format!("0010_security_audit.sql failed: {error}"))
        })?;
    }
    if current < 11 {
        transaction.execute_batch(MIGRATION_0011).map_err(|error| {
            StorageError::Migration(format!("0011_workspace_trusted_anchor.sql failed: {error}"))
        })?;
    }
    if current < 12 {
        transaction.execute_batch(MIGRATION_0012).map_err(|error| {
            StorageError::Migration(format!("0012_plan_persistence.sql failed: {error}"))
        })?;
    }
    if current < 13 {
        transaction.execute_batch(MIGRATION_0013).map_err(|error| {
            StorageError::Migration(format!("0013_plan_cost_receipts.sql failed: {error}"))
        })?;
    }
    if current < 14 {
        transaction.execute_batch(MIGRATION_0014).map_err(|error| {
            StorageError::Migration(format!("0014_plan_guardrails.sql failed: {error}"))
        })?;
    }
    if current < 15 {
        transaction.execute_batch(MIGRATION_0015).map_err(|error| {
            StorageError::Migration(format!("0015_human_decisions.sql failed: {error}"))
        })?;
    }
    if current < 16 {
        transaction.execute_batch(MIGRATION_0016).map_err(|error| {
            StorageError::Migration(format!("0016_g7_closure_remediation.sql failed: {error}"))
        })?;
    }
    if current < 17 {
        transaction.execute_batch(MIGRATION_0017).map_err(|error| {
            StorageError::Migration(format!("0017_evidence_requirements.sql failed: {error}"))
        })?;
    }
    if current < 18 {
        transaction.execute_batch(MIGRATION_0018).map_err(|error| {
            StorageError::Migration(format!(
                "0018_planning_input_evidence_requirements.sql failed: {error}"
            ))
        })?;
    }
    if current < 19 {
        transaction.execute_batch(MIGRATION_0019).map_err(|error| {
            StorageError::Migration(format!("0019_observed_effects.sql failed: {error}"))
        })?;
    }
    if current < 20 {
        transaction.execute_batch(MIGRATION_0020).map_err(|error| {
            StorageError::Migration(format!("0020_task_prerequisites.sql failed: {error}"))
        })?;
    }
    if current < 21 {
        transaction.execute_batch(MIGRATION_0021).map_err(|error| {
            StorageError::Migration(format!("0021_test_mutation_policy.sql failed: {error}"))
        })?;
    }
    if current < 22 {
        transaction.execute_batch(MIGRATION_0022).map_err(|error| {
            StorageError::Migration(format!(
                "0022_candidate_input_assessments.sql failed: {error}"
            ))
        })?;
    }
    if current < 23 {
        transaction.execute_batch(MIGRATION_0023).map_err(|error| {
            StorageError::Migration(format!("0023_claim_verification.sql failed: {error}"))
        })?;
    }
    if current < 24 {
        // TASK-0151 finding 14: 0022 was edited in place, gaining nine
        // assessment columns after some databases recorded version 22.
        // Backfilling evidence columns would fabricate audit data, so a
        // database with the pre-column shape fails closed here with a
        // recreate directive instead of migrating silently.
        let table: Option<String> = transaction
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name = 'candidate_input_assessments'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if table.is_some() {
            let columns: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('candidate_input_assessments')
                 WHERE name = 'deletions'",
                [],
                |row| row.get(0),
            )?;
            if columns == 0 {
                return Err(StorageError::Migration(
                    "candidate_input_assessments predates the in-place 0022 \
                     column fix; this development database cannot be repaired \
                     without fabricating evidence — recreate it"
                        .to_owned(),
                ));
            }
        }
        transaction.execute_batch(MIGRATION_0024).map_err(|error| {
            StorageError::Migration(format!(
                "0024_candidate_operations_hardening.sql failed: {error}"
            ))
        })?;
    }
    if current < 25 {
        transaction.execute_batch(MIGRATION_0025).map_err(|error| {
            StorageError::Migration(format!("0025_review_authority.sql failed: {error}"))
        })?;
    }
    if current < 26 {
        transaction.execute_batch(MIGRATION_0026).map_err(|error| {
            StorageError::Migration(format!(
                "0026_binding_proof_consumption.sql failed: {error}"
            ))
        })?;
    }
    if current < 27 {
        transaction.execute_batch(MIGRATION_0027).map_err(|error| {
            StorageError::Migration(format!("0027_side_effect_intents.sql failed: {error}"))
        })?;
    }
    if current < 28 {
        transaction.execute_batch(MIGRATION_0028).map_err(|error| {
            StorageError::Migration(format!("0028_context_selection.sql failed: {error}"))
        })?;
    }
    if current < 29 {
        transaction.execute_batch(MIGRATION_0029).map_err(|error| {
            StorageError::Migration(format!("0029_continuity.sql failed: {error}"))
        })?;
    }
    if current < 30 {
        transaction.execute_batch(MIGRATION_0030).map_err(|error| {
            StorageError::Migration(format!("0030_takeover.sql failed: {error}"))
        })?;
    }
    if current < 31 {
        transaction.execute_batch(MIGRATION_0031).map_err(|error| {
            StorageError::Migration(format!("0031_journal_append_only.sql failed: {error}"))
        })?;
    }
    if current < 32 {
        transaction.execute_batch(MIGRATION_0032).map_err(|error| {
            StorageError::Migration(format!("0032_journal_hash_chain.sql failed: {error}"))
        })?;
        crate::journal_store::backfill_journal_chain(&transaction)?;
        transaction
            .execute_batch(MIGRATION_0032_GUARD)
            .map_err(|error| {
                StorageError::Migration(format!(
                    "0032_journal_hash_chain_guard.sql failed: {error}"
                ))
            })?;
    }
    if current < 33 {
        transaction.execute_batch(MIGRATION_0033).map_err(|error| {
            StorageError::Migration(format!(
                "0033_observed_effect_fingerprint.sql failed: {error}"
            ))
        })?;
        crate::observed_effect_store::backfill_effect_fingerprints(&transaction)?;
    }
    if current < 34 {
        transaction
            .execute_batch(MIGRATION_0034)
            .map_err(|error| StorageError::Migration(format!("0034_memory.sql failed: {error}")))?;
    }
    if current < 35 {
        transaction.execute_batch(MIGRATION_0035).map_err(|error| {
            StorageError::Migration(format!("0035_routines.sql failed: {error}"))
        })?;
    }
    if current < 36 {
        transaction.execute_batch(MIGRATION_0036).map_err(|error| {
            StorageError::Migration(format!("0036_workers.sql failed: {error}"))
        })?;
    }
    if current < 37 {
        transaction.execute_batch(MIGRATION_0037).map_err(|error| {
            StorageError::Migration(format!("0037_organizations.sql failed: {error}"))
        })?;
    }
    if current < 38 {
        transaction.execute_batch(MIGRATION_0038).map_err(|error| {
            StorageError::Migration(format!(
                "0038_task_acceptance_statements.sql failed: {error}"
            ))
        })?;
    }
    if current < 39 {
        transaction.execute_batch(MIGRATION_0039).map_err(|error| {
            StorageError::Migration(format!(
                "0039_task_requires_workspace_change.sql failed: {error}"
            ))
        })?;
    }
    if current < 40 {
        transaction.execute_batch(MIGRATION_0040).map_err(|error| {
            StorageError::Migration(format!("0040_requirement_statement.sql failed: {error}"))
        })?;
    }
    if current < 41 {
        transaction.execute_batch(MIGRATION_0041).map_err(|error| {
            StorageError::Migration(format!(
                "0041_candidate_deletion_capacity.sql failed: {error}"
            ))
        })?;
    }
    if current < 42 {
        transaction.execute_batch(MIGRATION_0042).map_err(|error| {
            StorageError::Migration(format!(
                "0042_review_supersession_scope.sql failed: {error}"
            ))
        })?;
    }
    if current < 43 {
        transaction.execute_batch(MIGRATION_0043).map_err(|error| {
            StorageError::Migration(format!("0043_task_transition_guard.sql failed: {error}"))
        })?;
    }
    guard::verify_integrity(&transaction, fk_baseline)?;
    transaction.pragma_update(None, "user_version", SUPPORTED_SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(SUPPORTED_SCHEMA_VERSION)
}

/// Reads the schema version without migrating.
pub(crate) fn schema_version(connection: &Connection) -> StorageResult<u32> {
    Ok(connection.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Confirms foreign-key enforcement is really active on this connection.
/// SQLite does not enable it by default; assuming otherwise would silently
/// lose every relational guarantee below.
pub(crate) fn verify_foreign_keys(connection: &Connection) -> StorageResult<()> {
    let enabled: u32 = connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if enabled != 1 {
        return Err(StorageError::Migration(
            "PRAGMA foreign_keys is not active; refusing to proceed".to_owned(),
        ));
    }
    Ok(())
}
