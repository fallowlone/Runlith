use background::model::{
    BackgroundError, RoutineDefinition, RoutineId, RoutineRun, RunId, RunStatus,
};
use background::port::RoutineStorePort;
use background_contract::run_routine_store_contract;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Inner {
    defs: BTreeMap<RoutineId, RoutineDefinition>,
    runs: BTreeMap<RunId, RoutineRun>,
}
#[derive(Default, Clone)]
struct InMemory {
    inner: Arc<Mutex<Inner>>,
}

impl RoutineStorePort for InMemory {
    fn define(&mut self, def: &RoutineDefinition) -> Result<(), BackgroundError> {
        def.revalidate()?;
        let mut inner = self.inner.lock().unwrap();
        match inner.defs.get(&def.id) {
            Some(existing) if existing == def => Ok(()),
            Some(_) => Err(BackgroundError::Conflict(def.id.to_string())),
            None => {
                inner.defs.insert(def.id.clone(), def.clone());
                Ok(())
            }
        }
    }
    fn load(&self, id: &RoutineId) -> Result<Option<RoutineDefinition>, BackgroundError> {
        Ok(self.inner.lock().unwrap().defs.get(id).cloned())
    }
    fn update(&mut self, def: &RoutineDefinition) -> Result<(), BackgroundError> {
        def.revalidate()?;
        let mut inner = self.inner.lock().unwrap();
        if !inner.defs.contains_key(&def.id) {
            return Err(BackgroundError::NotFound(def.id.to_string()));
        }
        inner.defs.insert(def.id.clone(), def.clone());
        Ok(())
    }
    fn defer_tick(&mut self, id: &RoutineId, due: u64, next: u64) -> Result<(), BackgroundError> {
        if let Some(def) = self.inner.lock().unwrap().defs.get_mut(id) {
            if def.state == background::model::RoutineState::Authorized && def.next_run_at == due {
                def.next_run_at = next;
            }
        }
        Ok(())
    }
    fn list(&self) -> Result<Vec<RoutineDefinition>, BackgroundError> {
        Ok(self.inner.lock().unwrap().defs.values().cloned().collect())
    }
    fn list_due(&self, now: u64) -> Result<Vec<RoutineDefinition>, BackgroundError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .defs
            .values()
            .filter(|d| d.is_due(now))
            .cloned()
            .collect())
    }
    fn start_run(&mut self, run: &RoutineRun) -> Result<(), BackgroundError> {
        run.revalidate()?;
        let mut inner = self.inner.lock().unwrap();
        if !inner.defs.contains_key(&run.routine_id) {
            return Err(BackgroundError::NotFound(run.routine_id.to_string()));
        }
        inner.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }
    fn record_blocked_attempt(
        &mut self,
        def: &RoutineDefinition,
        expected_due: u64,
        run: &RoutineRun,
    ) -> Result<(), BackgroundError> {
        def.revalidate()?;
        run.revalidate()?;
        if run.routine_id != def.id
            || run.status != background::model::RunStatus::Blocked
            || def.state != background::model::RoutineState::Authorized
        {
            return Err(BackgroundError::InvalidInput(
                "invalid blocked attempt".to_owned(),
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        let current = inner
            .defs
            .get(&def.id)
            .ok_or_else(|| BackgroundError::NotFound(def.id.to_string()))?;
        if current.state != def.state
            || current.next_run_at != expected_due
            || current.runs_completed != def.runs_completed
            || current.budget_max_runs != def.budget_max_runs
            || inner.runs.contains_key(&run.id)
        {
            return Err(BackgroundError::Conflict(run.id.to_string()));
        }
        let mut updated = current.clone();
        updated.next_run_at = def.next_run_at;
        inner.defs.insert(def.id.clone(), updated);
        inner.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }
    fn finish_run(
        &mut self,
        def: &RoutineDefinition,
        run: &RoutineRun,
    ) -> Result<(), BackgroundError> {
        def.revalidate()?;
        run.revalidate()?;
        let mut inner = self.inner.lock().unwrap();
        if !inner.defs.contains_key(&def.id) || !inner.runs.contains_key(&run.id) {
            return Err(BackgroundError::NotFound(run.id.to_string()));
        }
        inner.defs.insert(def.id.clone(), def.clone());
        inner.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }
    fn load_run(&self, id: &RunId) -> Result<Option<RoutineRun>, BackgroundError> {
        Ok(self.inner.lock().unwrap().runs.get(id).cloned())
    }
    fn update_run(&mut self, run: &RoutineRun) -> Result<(), BackgroundError> {
        run.revalidate()?;
        let mut inner = self.inner.lock().unwrap();
        if !inner.runs.contains_key(&run.id) {
            return Err(BackgroundError::NotFound(run.id.to_string()));
        }
        inner.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }
    fn list_runs(&self, routine_id: &RoutineId) -> Result<Vec<RoutineRun>, BackgroundError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .runs
            .values()
            .filter(|r| &r.routine_id == routine_id)
            .cloned()
            .collect())
    }
    fn definitions_page(
        &self,
        after: Option<&RoutineId>,
        limit: u32,
    ) -> Result<Vec<RoutineDefinition>, BackgroundError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .defs
            .values()
            .filter(|d| after.is_none_or(|a| &d.id > a))
            .take(usize::try_from(limit).unwrap())
            .cloned()
            .collect())
    }
    fn history_page(
        &self,
        after: Option<&RunId>,
        limit: u32,
    ) -> Result<Vec<RoutineRun>, BackgroundError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .runs
            .values()
            .filter(|r| after.is_none_or(|a| &r.id > a))
            .take(usize::try_from(limit).unwrap())
            .cloned()
            .collect())
    }
    fn latest_run(&self, id: &RoutineId) -> Result<Option<RoutineRun>, BackgroundError> {
        Ok(self
            .list_runs(id)?
            .into_iter()
            .max_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id))))
    }
    fn list_running(&self) -> Result<Vec<RoutineRun>, BackgroundError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .runs
            .values()
            .filter(|r| r.status == RunStatus::Running)
            .cloned()
            .collect())
    }
}

#[test]
fn in_memory_store_satisfies_routine_contract() {
    let mut store = InMemory::default();
    let reopened = store.clone();
    run_routine_store_contract(&mut store, move || reopened.clone());
}
