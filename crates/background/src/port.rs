//! Durable routine seam: definitions and runs behind a port.
//! Lifecycle decisions stay pure (crate::model); the store never
//! invents authorization, eligibility or budgets.
use crate::model::{BackgroundError, RoutineDefinition, RoutineId, RoutineRun, RunId};

pub trait RoutineStorePort {
    /// Persists one definition. Conflict on differing payload under id.
    fn define(&mut self, def: &RoutineDefinition) -> Result<(), BackgroundError>;
    fn load(&self, id: &RoutineId) -> Result<Option<RoutineDefinition>, BackgroundError>;
    fn update(&mut self, def: &RoutineDefinition) -> Result<(), BackgroundError>;
    /// Advance only an unchanged, authorized schedule after a suppressed tick.
    fn defer_tick(&mut self, id: &RoutineId, due: u64, next: u64) -> Result<(), BackgroundError>;
    /// All definitions, sorted by id.
    fn list(&self) -> Result<Vec<RoutineDefinition>, BackgroundError>;
    /// Due definitions at `now` (domain predicate), sorted by id.
    fn list_due(&self, now: u64) -> Result<Vec<RoutineDefinition>, BackgroundError>;
    fn start_run(&mut self, run: &RoutineRun) -> Result<(), BackgroundError>;
    /// Record a blocked attempt and advance its schedule in one write.
    fn record_blocked_attempt(
        &mut self,
        def: &RoutineDefinition,
        expected_due: u64,
        run: &RoutineRun,
    ) -> Result<(), BackgroundError>;
    /// Persists the finished `run` and the updated `def` ATOMICALLY (F07):
    /// either both land or neither does.
    fn finish_run(
        &mut self,
        def: &RoutineDefinition,
        run: &RoutineRun,
    ) -> Result<(), BackgroundError>;
    fn load_run(&self, id: &RunId) -> Result<Option<RoutineRun>, BackgroundError>;
    fn update_run(&mut self, run: &RoutineRun) -> Result<(), BackgroundError>;
    /// Runs of one routine, sorted by id.
    fn list_runs(&self, routine_id: &RoutineId) -> Result<Vec<RoutineRun>, BackgroundError>;
    /// Definition page in id order, excluding the cursor.
    fn definitions_page(
        &self,
        after: Option<&RoutineId>,
        limit: u32,
    ) -> Result<Vec<RoutineDefinition>, BackgroundError>;
    /// All historical runs in id order, excluding the cursor.
    fn history_page(
        &self,
        after: Option<&RunId>,
        limit: u32,
    ) -> Result<Vec<RoutineRun>, BackgroundError>;
    /// Latest attempt by start time, breaking ties by run id.
    fn latest_run(&self, id: &RoutineId) -> Result<Option<RoutineRun>, BackgroundError>;
    /// Runs left RUNNING (restart reconciliation input), sorted by id.
    fn list_running(&self) -> Result<Vec<RoutineRun>, BackgroundError>;
}
