//! Durable storage for provider-neutral Executions and Attempts plus
//! their ADR-0022 journal evidence.
//!
//! Write discipline mirrors the Task core: only validated domain values
//! are persisted, and every authoritative runtime mutation commits its
//! relational state change together with its journal record in one
//! SQLite transaction. There is no untyped `INSERT INTO executions`
//! path outside these methods and no journal append outside the same
//! transaction. Reads rebuild aggregates exclusively through
//! [`Execution::restore`](agent_runtime::Execution::restore), so stored
//! content can never bypass domain validation; current state stays
//! authoritative in `executions` / `execution_attempts` and is never
//! reconstructed by replaying the journal.

use agent_runtime::{
    Attempt, AttemptId, AttemptSnapshot, Execution, ExecutionId, ExecutionSnapshot, ProviderRef,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use task_domain::{Task, TaskId, TaskState};

use crate::error::{map_constraint, StorageError, StorageResult};
use crate::event::{AttemptOutcome, EventType, JournalEvent, NewJournalEvent};
use crate::journal_store::{insert_journal_event, require_envelope};

impl crate::task_store::SqliteStore {
    // -- reads ----------------------------------------------------------

    /// Loads one execution with its full ordered attempt history, or
    /// `None` when absent. Read-only: emits no journal evidence.
    /// Stored content that cannot form a valid domain object fails as
    /// corruption/reconstruction error — never silently repaired.
    pub fn get_execution(&self, id: &ExecutionId) -> StorageResult<Option<Execution>> {
        Ok(match self.load_execution_snapshot(id.as_str())? {
            None => None,
            Some(snapshot) => Some(Execution::restore(snapshot).map_err(|error| {
                StorageError::Corrupt(format!("stored execution {id}: {error}"))
            })?),
        })
    }

    /// Loads one attempt by identity, or `None` when absent. Read-only.
    /// An attempt whose execution row is gone (possible only when the
    /// database was mutated behind the adapter's back — foreign keys
    /// stop this on write) is corruption, never a detached attempt.
    pub fn get_attempt(&self, id: &AttemptId) -> StorageResult<Option<Attempt>> {
        let row: Option<AttemptRow> = self
            .connection()
            .query_row(
                "SELECT attempt_id, execution_id, position, provider_ref, outcome, detail
                 FROM execution_attempts WHERE attempt_id = ?1",
                params![id.as_str()],
                AttemptRow::read,
            )
            .optional()?;
        let row = match row {
            None => return Ok(None),
            Some(row) => row,
        };
        let execution_exists: bool = self.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM executions WHERE id = ?1)",
            params![row.execution_id],
            |row| row.get(0),
        )?;
        if !execution_exists {
            return Err(StorageError::Corrupt(format!(
                "attempt {} references missing execution {}",
                row.attempt_id, row.execution_id
            )));
        }
        self.restore_attempt(row).map(Some)
    }

    /// Lists every attempt that has no recorded outcome, with its owning
    /// execution and task, in stable (task, execution, position) order.
    /// Read-only. Strict decode: stored content that cannot form valid
    /// domain ids fails instead of being skipped. Used by the daemon
    /// startup sweep, which runs under the single-instance guarantee, so an
    /// open attempt then has no live owner.
    pub fn list_open_attempts(&self) -> StorageResult<Vec<OpenAttempt>> {
        let mut statement = self.connection().prepare(
            "SELECT e.task_id, a.execution_id, a.attempt_id
             FROM execution_attempts a
             JOIN executions e ON e.id = a.execution_id
             WHERE a.outcome IS NULL
             ORDER BY e.task_id, a.execution_id, a.position",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut open = Vec::new();
        for row in rows {
            let (task_id, execution_id, attempt_id) = row?;
            open.push(OpenAttempt {
                task_id: TaskId::new(task_id).map_err(|error| {
                    StorageError::DomainReconstruction(format!("stored open-attempt task: {error}"))
                })?,
                execution_id: ExecutionId::new(execution_id).map_err(|error| {
                    StorageError::DomainReconstruction(format!(
                        "stored open-attempt execution id: {error}"
                    ))
                })?,
                attempt_id: AttemptId::new(attempt_id).map_err(|error| {
                    StorageError::DomainReconstruction(format!("stored open-attempt id: {error}"))
                })?,
            });
        }
        Ok(open)
    }

    /// Detects a historical gap where the latest execution succeeded before
    /// its task submission was persisted. An execution with no attempts is
    /// left to the existing explicit pre-attempt recovery path.
    pub fn latest_execution_has_succeeded(&self, task_id: &TaskId) -> StorageResult<bool> {
        Ok(self.connection().query_row(
            "SELECT COALESCE((
                SELECT a.outcome = ?2 FROM execution_attempts a
                WHERE a.execution_id = (
                    SELECT id FROM executions WHERE task_id = ?1 ORDER BY rowid DESC LIMIT 1
                ) ORDER BY a.position DESC LIMIT 1
             ), 0)",
            params![task_id.as_str(), AttemptOutcome::Succeeded.as_str()],
            |row| row.get(0),
        )?)
    }

    // -- atomic commits ---------------------------------------------------

    /// Persists a new validated execution together with its authoritative
    /// `execution.created` journal evidence in one transaction. The
    /// referenced Task must already be stored; the event scope must
    /// describe exactly this execution under that task's project.
    pub fn create_execution_with_event(
        &mut self,
        execution: &Execution,
        event: &NewJournalEvent,
    ) -> StorageResult<JournalEvent> {
        let task = self.get_task(execution.task_id())?.ok_or_else(|| {
            StorageError::NotFound(format!(
                "task {} does not exist for execution {}",
                execution.task_id(),
                execution.id()
            ))
        })?;
        if self.get_execution(execution.id())?.is_some() {
            return Err(StorageError::Duplicate(format!(
                "execution {} already exists",
                execution.id()
            )));
        }
        require_execution_created_envelope(execution, &task.project_id().clone(), event)?;
        let transaction = self
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction
            .execute(
                "INSERT INTO executions (id, task_id) VALUES (?1, ?2)",
                params![execution.id().as_str(), execution.task_id().as_str()],
            )
            .map_err(|error| map_constraint(error, "create execution"))?;
        let committed = insert_journal_event(&transaction, event)?;
        transaction.commit()?;
        Ok(committed)
    }

    /// Persists a new validated open attempt together with its
    /// authoritative `attempt.created` journal evidence in one
    /// transaction. Sequential-attempt discipline is enforced inside the
    /// transaction: an open sibling rejects the write with no attempt
    /// and no event. Position is assigned from the stored history
    /// length, so aggregate order survives regardless of identifier
    /// spelling.
    pub fn create_attempt_with_event(
        &mut self,
        attempt: &Attempt,
        event: &NewJournalEvent,
    ) -> StorageResult<JournalEvent> {
        if !attempt.is_open() {
            return Err(StorageError::ConstraintViolation(format!(
                "attempt {} is not open; only an open attempt can be created",
                attempt.id()
            )));
        }
        require_attempt_created_envelope(attempt, event)?;
        let transaction = self
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_attempt_scope(&transaction, attempt.execution_id().as_str(), event)?;
        // Attempt-identity reservation discipline (TASK-0051, G5): the
        // atomic entry boundary reserves the future Attempt identity for
        // its owning execution. A reservation held by another execution
        // refuses this write with no attempt and no event — this is what
        // keeps a concurrent duplicate-Attempt race from detonating here
        // after both entries committed. A reservation held by THIS
        // execution is consumed below together with the Attempt insert.
        // No reservation row (legacy/test-direct creation without entry)
        // keeps the historical behavior: global Attempt uniqueness still
        // holds through the PRIMARY KEY.
        let reserved_owner: Option<String> = transaction
            .query_row(
                "SELECT execution_id FROM attempt_reservations WHERE attempt_id = ?1",
                params![attempt.id().as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(owner) = &reserved_owner {
            if owner != attempt.execution_id().as_str() {
                return Err(StorageError::Duplicate(format!(
                    "attempt {} is reserved by execution {owner}; \
                     execution {} cannot create it",
                    attempt.id(),
                    attempt.execution_id()
                )));
            }
        }
        let open: Option<String> = transaction
            .query_row(
                "SELECT attempt_id FROM execution_attempts
                 WHERE execution_id = ?1 AND outcome IS NULL",
                params![attempt.execution_id().as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(open) = open {
            return Err(StorageError::ConstraintViolation(format!(
                "execution {} still runs open attempt {open}; conclude it first",
                attempt.execution_id()
            )));
        }
        let position: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM execution_attempts WHERE execution_id = ?1",
            params![attempt.execution_id().as_str()],
            |row| row.get(0),
        )?;
        transaction
            .execute(
                "INSERT INTO execution_attempts
                 (attempt_id, execution_id, position, provider_ref, outcome, detail)
                 VALUES (?1, ?2, ?3, ?4, NULL, NULL)",
                params![
                    attempt.id().as_str(),
                    attempt.execution_id().as_str(),
                    position,
                    attempt.provider().as_str(),
                ],
            )
            .map_err(|error| map_constraint(error, "create attempt"))?;
        if reserved_owner.is_some() {
            transaction.execute(
                "DELETE FROM attempt_reservations WHERE attempt_id = ?1",
                params![attempt.id().as_str()],
            )?;
        }
        let committed = insert_journal_event(&transaction, event)?;
        transaction.commit()?;
        Ok(committed)
    }

    /// Records the single terminal outcome of an open attempt together
    /// with its authoritative `attempt.concluded` journal evidence in
    /// one transaction. The write is guarded: only an open row updates,
    /// so a second conclusion fails explicitly with state and history
    /// unchanged and no event appended.
    pub fn conclude_attempt_with_event(
        &mut self,
        attempt_id: &AttemptId,
        outcome: agent_runtime::AttemptOutcome,
        detail: &str,
        event: &NewJournalEvent,
    ) -> StorageResult<JournalEvent> {
        let transaction = self
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let committed =
            Self::write_attempt_conclusion(&transaction, attempt_id, outcome, detail, event)?;
        transaction.commit()?;
        Ok(committed)
    }

    fn write_attempt_conclusion(
        transaction: &rusqlite::Connection,
        attempt_id: &AttemptId,
        outcome: agent_runtime::AttemptOutcome,
        detail: &str,
        event: &NewJournalEvent,
    ) -> StorageResult<JournalEvent> {
        if detail.trim().is_empty() {
            return Err(StorageError::ConstraintViolation(
                "attempt conclusion requires a non-blank detail".to_owned(),
            ));
        }
        require_attempt_concluded_envelope(attempt_id, outcome, event)?;
        let execution_id: Option<String> = transaction
            .query_row(
                "UPDATE execution_attempts SET outcome = ?1, detail = ?2
             WHERE attempt_id = ?3 AND outcome IS NULL RETURNING execution_id",
                params![
                    AttemptOutcome::from(outcome).as_str(),
                    detail.trim(),
                    attempt_id.as_str(),
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(execution_id) = execution_id else {
            let current: Option<Option<String>> = transaction
                .query_row(
                    "SELECT outcome FROM execution_attempts WHERE attempt_id = ?1",
                    params![attempt_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            return Err(match current {
                None => StorageError::NotFound(format!("attempt {attempt_id} does not exist")),
                Some(_) => StorageError::ConstraintViolation(format!(
                    "attempt {attempt_id} is already concluded; history is immutable"
                )),
            });
        };
        require_attempt_scope(transaction, &execution_id, event)?;
        insert_journal_event(transaction, event)
    }

    /// Concludes an attempt and makes its submission visible to verification
    /// in one transaction. Each lifecycle transition retains its journal event.
    pub fn conclude_attempt_and_begin_verification(
        &mut self,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        detail: &str,
        event: &NewJournalEvent,
        transitions: [(&Task, &NewJournalEvent); 3],
    ) -> StorageResult<()> {
        if event.task_id.as_ref() != Some(task_id) {
            return Err(StorageError::ConstraintViolation(
                "attempt submission targets a different task".to_owned(),
            ));
        }
        let transaction = self
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::write_attempt_conclusion(
            &transaction,
            attempt_id,
            agent_runtime::AttemptOutcome::Succeeded,
            detail,
            event,
        )?;
        let expected = [
            (
                TaskState::Running,
                TaskState::Submitted,
                EventType::Submitted,
            ),
            (
                TaskState::Submitted,
                TaskState::AwaitingReview,
                EventType::RoutedToReview,
            ),
            (
                TaskState::AwaitingReview,
                TaskState::Verifying,
                EventType::VerificationBegan,
            ),
        ];
        for ((task, event), (from, to, kind)) in transitions.into_iter().zip(expected) {
            if task.state() != to || event.event_type != kind {
                return Err(StorageError::ConstraintViolation(
                    "attempt submission carries an unexpected lifecycle transition".to_owned(),
                ));
            }
            Self::write_lifecycle_transition(&transaction, task_id, from, task, event)?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Startup reconciliation of a task stranded by a dead daemon: records
    /// the conclusion of every listed open attempt AND moves the task
    /// `RUNNING -> BLOCKED` in one transaction, each with its journal
    /// evidence. Either everything commits or nothing does, so a crash in
    /// the middle can never leave the attempt concluded with the task
    /// still looking live.
    ///
    /// Guards, all inside the write transaction: every attempt must still
    /// be open and belong to an execution of `task_id` (a conclusion
    /// recorded by someone else first, or an attempt of another task,
    /// rolls the whole write back), and the task must still be `RUNNING`
    /// (a concurrent writer that moved it first yields
    /// [`StorageError::Stale`]). The caller owns the claim that no live
    /// owner exists; this write cannot know it.
    pub fn conclude_interrupted_attempts_and_block_task(
        &mut self,
        task_id: &TaskId,
        blocked: &Task,
        block_event: &NewJournalEvent,
        attempts: &[InterruptedAttempt],
    ) -> StorageResult<Vec<JournalEvent>> {
        if attempts.is_empty() {
            return Err(StorageError::ConstraintViolation(
                "interrupted-attempt reconciliation requires at least one attempt".to_owned(),
            ));
        }
        if blocked.id() != task_id || blocked.state() != TaskState::Blocked {
            return Err(StorageError::ConstraintViolation(format!(
                "interrupted-attempt reconciliation must carry task {task_id} in BLOCKED"
            )));
        }
        if block_event.event_type.is_project_scoped()
            || block_event.event_type.is_runtime_scoped()
            || block_event.task_id.as_ref() != Some(task_id)
            || block_event.project_id.as_ref() != Some(blocked.project_id())
            || block_event.from_state != Some(TaskState::Running)
            || block_event.to_state != Some(TaskState::Blocked)
        {
            return Err(StorageError::ConstraintViolation(
                "interrupted-attempt block event does not describe RUNNING -> BLOCKED \
                 for the reconciled task"
                    .to_owned(),
            ));
        }
        require_envelope(block_event)?;
        for attempt in attempts {
            if attempt.detail.trim().is_empty() {
                return Err(StorageError::ConstraintViolation(
                    "attempt conclusion requires a non-blank detail".to_owned(),
                ));
            }
            require_attempt_concluded_envelope(
                &attempt.attempt_id,
                attempt.outcome,
                &attempt.event,
            )?;
            if attempt.event.task_id.as_ref() != Some(task_id) {
                return Err(StorageError::ConstraintViolation(
                    "attempt.concluded event references a different task than the \
                     reconciled task"
                        .to_owned(),
                ));
            }
        }
        let transaction = self
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut committed = Vec::with_capacity(attempts.len() + 1);
        for attempt in attempts {
            let execution_id: Option<String> = transaction
                .query_row(
                    "SELECT execution_id FROM execution_attempts WHERE attempt_id = ?1",
                    params![attempt.attempt_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let execution_id = execution_id.ok_or_else(|| {
                StorageError::NotFound(format!("attempt {} does not exist", attempt.attempt_id))
            })?;
            require_attempt_scope(&transaction, &execution_id, &attempt.event)?;
            let updated = transaction.execute(
                "UPDATE execution_attempts SET outcome = ?1, detail = ?2
                 WHERE attempt_id = ?3 AND outcome IS NULL",
                params![
                    AttemptOutcome::from(attempt.outcome).as_str(),
                    attempt.detail.trim(),
                    attempt.attempt_id.as_str(),
                ],
            )?;
            if updated == 0 {
                return Err(StorageError::ConstraintViolation(format!(
                    "attempt {} is already concluded; history is immutable",
                    attempt.attempt_id
                )));
            }
            committed.push(insert_journal_event(&transaction, &attempt.event)?);
        }
        let blocked_rows = transaction.execute(
            "UPDATE tasks SET state = ?1 WHERE id = ?2 AND state = ?3",
            params![
                TaskState::Blocked.as_str(),
                task_id.as_str(),
                TaskState::Running.as_str(),
            ],
        )?;
        if blocked_rows == 0 {
            let current: Option<String> = transaction
                .query_row(
                    "SELECT state FROM tasks WHERE id = ?1",
                    params![task_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            return Err(match current {
                None => StorageError::NotFound(format!("task {task_id} does not exist")),
                Some(found) => StorageError::Stale {
                    task: task_id.to_string(),
                    expected: TaskState::Running.as_str().to_owned(),
                    found,
                },
            });
        }
        committed.push(insert_journal_event(&transaction, block_event)?);
        transaction.commit()?;
        Ok(committed)
    }

    // -- internals --------------------------------------------------------

    fn load_execution_snapshot(&self, id: &str) -> StorageResult<Option<ExecutionSnapshot>> {
        let row: Option<(String, String)> = self
            .connection()
            .query_row(
                "SELECT id, task_id FROM executions WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (execution_id, task_id) = match row {
            None => return Ok(None),
            Some(row) => row,
        };
        let execution_id = ExecutionId::new(execution_id).map_err(|error| {
            StorageError::DomainReconstruction(format!("stored execution id: {error}"))
        })?;
        let task_id = task_domain::TaskId::new(task_id).map_err(|error| {
            StorageError::DomainReconstruction(format!("stored execution task reference: {error}"))
        })?;
        // An execution in a task that has no row is corrupt data
        // (foreign keys stop this on write; this stops it on read when
        // the database was mutated behind the adapter's back).
        if self.get_task(&task_id)?.is_none() {
            return Err(StorageError::Corrupt(format!(
                "execution {execution_id} references missing task {task_id}"
            )));
        }
        let mut statement = self.connection().prepare(
            "SELECT attempt_id, execution_id, position, provider_ref, outcome, detail
             FROM execution_attempts WHERE execution_id = ?1 ORDER BY position",
        )?;
        let rows = statement.query_map(params![execution_id.as_str()], AttemptRow::read)?;
        let mut attempts = Vec::new();
        for (expected_position, row) in (0_i64..).zip(rows) {
            let row = row?;
            if row.position != expected_position {
                return Err(StorageError::Corrupt(format!(
                    "execution {execution_id} stores non-contiguous attempt order \
                     (expected position {expected_position}, found {})",
                    row.position
                )));
            }
            attempts.push(self.restore_attempt_snapshot(row)?);
        }
        Ok(Some(ExecutionSnapshot {
            id: execution_id,
            task_id,
            attempts,
        }))
    }

    fn restore_attempt(&self, row: AttemptRow) -> StorageResult<Attempt> {
        let snapshot = self.restore_attempt_snapshot(row)?;
        Attempt::restore(snapshot).map_err(|error| {
            StorageError::Corrupt(format!("stored attempt violates discipline: {error}"))
        })
    }

    fn restore_attempt_snapshot(&self, row: AttemptRow) -> StorageResult<AttemptSnapshot> {
        let id = AttemptId::new(row.attempt_id).map_err(|error| {
            StorageError::DomainReconstruction(format!("stored attempt id: {error}"))
        })?;
        let execution_id = ExecutionId::new(row.execution_id).map_err(|error| {
            StorageError::DomainReconstruction(format!(
                "stored attempt execution reference: {error}"
            ))
        })?;
        let provider = ProviderRef::new(row.provider_ref).map_err(|error| {
            StorageError::DomainReconstruction(format!("stored provider reference: {error}"))
        })?;
        let outcome = row
            .outcome
            .map(|raw| AttemptOutcome::parse(&raw).map(agent_runtime::AttemptOutcome::from))
            .transpose()?;
        Ok(AttemptSnapshot {
            id,
            execution_id,
            provider,
            outcome,
            detail: row.detail,
        })
    }
}

struct AttemptRow {
    attempt_id: String,
    execution_id: String,
    position: i64,
    provider_ref: String,
    outcome: Option<String>,
    detail: Option<String>,
}

impl AttemptRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            attempt_id: row.get(0)?,
            execution_id: row.get(1)?,
            position: row.get(2)?,
            provider_ref: row.get(3)?,
            outcome: row.get(4)?,
            detail: row.get(5)?,
        })
    }
}

/// Validates that `event` is the `execution.created` evidence for
/// exactly `execution` under the authoritative owning project.
pub(crate) fn require_execution_created_envelope(
    execution: &Execution,
    project_id: &task_domain::ProjectId,
    event: &NewJournalEvent,
) -> StorageResult<()> {
    if event.event_type != EventType::ExecutionCreated {
        return Err(StorageError::ConstraintViolation(
            "execution creation requires an execution.created event".to_owned(),
        ));
    }
    if event.execution_id.as_ref() != Some(execution.id())
        || event.task_id.as_ref() != Some(execution.task_id())
        || event.project_id.as_ref() != Some(project_id)
    {
        return Err(StorageError::ConstraintViolation(
            "execution.created event references a different execution, task, or project \
             than the state write"
                .to_owned(),
        ));
    }
    if event.attempt_id.is_some()
        || event.attempt_outcome.is_some()
        || event.from_state.is_some()
        || event.to_state.is_some()
    {
        return Err(StorageError::ConstraintViolation(
            "execution.created event must not carry attempt scope, an outcome, \
             or Task lifecycle states"
                .to_owned(),
        ));
    }
    require_envelope(event)
}

/// Validates that `event` is the `attempt.created` evidence for exactly
/// `attempt` (which must still be open).
fn require_attempt_scope(
    connection: &rusqlite::Connection,
    execution_id: &str,
    event: &NewJournalEvent,
) -> StorageResult<()> {
    let (task_id, project_id): (String, String) = connection
        .query_row(
            "SELECT e.task_id, t.project_id FROM executions e JOIN tasks t ON t.id = e.task_id
         WHERE e.id = ?1",
            params![execution_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| {
            StorageError::NotFound(format!("execution {execution_id} does not exist"))
        })?;
    if event.execution_id.as_ref().map(|id| id.as_str()) != Some(execution_id)
        || event.task_id.as_ref().map(|id| id.as_str()) != Some(task_id.as_str())
        || event.project_id.as_ref().map(|id| id.as_str()) != Some(project_id.as_str())
    {
        return Err(StorageError::ConstraintViolation(
            "attempt event scope does not match the persisted execution, task and project"
                .to_owned(),
        ));
    }
    Ok(())
}

fn require_attempt_created_envelope(
    attempt: &Attempt,
    event: &NewJournalEvent,
) -> StorageResult<()> {
    if event.event_type != EventType::AttemptCreated {
        return Err(StorageError::ConstraintViolation(
            "attempt creation requires an attempt.created event".to_owned(),
        ));
    }
    if event.execution_id.as_ref() != Some(attempt.execution_id())
        || event.attempt_id.as_ref() != Some(attempt.id())
    {
        return Err(StorageError::ConstraintViolation(
            "attempt.created event references a different execution or attempt \
             than the state write"
                .to_owned(),
        ));
    }
    if event.attempt_outcome.is_some() || event.from_state.is_some() || event.to_state.is_some() {
        return Err(StorageError::ConstraintViolation(
            "attempt.created event must not carry an outcome or Task lifecycle states".to_owned(),
        ));
    }
    require_envelope(event)
}

/// Validates that `event` is the `attempt.concluded` evidence recording
/// exactly `outcome` for `attempt_id`.
fn require_attempt_concluded_envelope(
    attempt_id: &AttemptId,
    outcome: agent_runtime::AttemptOutcome,
    event: &NewJournalEvent,
) -> StorageResult<()> {
    if event.event_type != EventType::AttemptConcluded {
        return Err(StorageError::ConstraintViolation(
            "attempt conclusion requires an attempt.concluded event".to_owned(),
        ));
    }
    if event.attempt_id.as_ref() != Some(attempt_id)
        || event.attempt_outcome != Some(AttemptOutcome::from(outcome))
    {
        return Err(StorageError::ConstraintViolation(
            "attempt.concluded event records a different attempt or outcome \
             than the state write"
                .to_owned(),
        ));
    }
    if event.execution_id.is_none() || event.from_state.is_some() || event.to_state.is_some() {
        return Err(StorageError::ConstraintViolation(
            "attempt.concluded event requires execution scope and must not carry \
             Task lifecycle states"
                .to_owned(),
        ));
    }
    require_envelope(event)
}

/// One attempt with no recorded outcome, with its owning execution and
/// task: the durable shape a daemon death mid-run leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAttempt {
    /// Task owning the execution.
    pub task_id: TaskId,
    /// Execution holding the open attempt.
    pub execution_id: ExecutionId,
    /// The attempt with `outcome IS NULL`.
    pub attempt_id: AttemptId,
}

/// One open attempt to conclude during startup reconciliation, with the
/// reason recorded as its detail and the `attempt.concluded` evidence the
/// trusted service minted for it.
#[derive(Debug, Clone)]
pub struct InterruptedAttempt {
    /// The attempt to conclude.
    pub attempt_id: AttemptId,
    /// Outcome the reconciler records.
    pub outcome: agent_runtime::AttemptOutcome,
    /// Recorded reason (non-blank).
    pub detail: String,
    /// `attempt.concluded` journal evidence committed with the write.
    pub event: NewJournalEvent,
}
