//! Routine IPC dispatch (TASK-0193, G11): RoutineCoreRequest in,
//! RoutineCoreResponse out over BackgroundService (ADR-0045).
mod list;

use app_services::background_service::{BackgroundService, DefineRequest};
use app_services::{Clock, SystemClock};
use background::model::{
    BackgroundError, CapabilityScope, RoutineDefinition, RoutineId, RoutineRun,
};
use background::port::RoutineStorePort;
use ipc_contracts::proto::{
    routine_core_request, routine_core_response, RoutineCoreRequest, RoutineCoreResponse,
    RoutineErrorResponse, RoutineListResponse, RoutineRecordResponse, RoutineRunResponse,
};

fn error_response(code: &str, detail: &str) -> RoutineCoreResponse {
    RoutineCoreResponse {
        payload: Some(routine_core_response::Payload::Error(
            RoutineErrorResponse {
                code: code.to_owned(),
                detail: detail.chars().take(2048).collect(),
            },
        )),
    }
}

pub fn unavailable() -> RoutineCoreResponse {
    error_response("unavailable", "background composition is not available")
}

pub(crate) fn presence_refusal(cause: &str) -> RoutineCoreResponse {
    error_response("user_presence_required", cause)
}

pub(crate) fn confirmation_target(
    request: &RoutineCoreRequest,
) -> Result<Option<(&'static str, RoutineId)>, BackgroundError> {
    let (action, id) = match request.payload.as_ref() {
        Some(routine_core_request::Payload::Authorize(request)) => {
            ("authorize", &request.routine_id)
        }
        Some(routine_core_request::Payload::Run(request)) => ("run", &request.routine_id),
        _ => return Ok(None),
    };
    Ok(Some((action, parse_id(id)?)))
}

pub(crate) fn confirmation_reason(action: &str, definition: &RoutineDefinition) -> String {
    let name: String = definition.name.chars().take(80).collect();
    let objective: String = definition.objective.chars().take(120).collect();
    let shortened = if objective == definition.objective {
        ""
    } else {
        " (preview)"
    };
    format!(
        "{action} Runlith routine {:?} {name:?}: {} every {}s, at most {} runs, objective {objective:?}{shortened}",
        definition.id.as_str(),
        definition.capability_scope.as_str(),
        definition.interval_seconds,
        definition.budget_max_runs,
    )
}

fn local_authorizer() -> Result<String, BackgroundError> {
    #[cfg(unix)]
    {
        Ok(format!(
            "os:uid:{}",
            ipc_transport::platform::unix::current_uid()
        ))
    }
    #[cfg(windows)]
    {
        ipc_transport::platform::windows::current_user_sid()
            .map(|sid| format!("os:sid:{sid}"))
            .map_err(|error| BackgroundError::BackendFailure {
                detail: error.to_string(),
            })
    }
}

pub(crate) fn map_error(error: &BackgroundError) -> RoutineCoreResponse {
    let code = match error {
        BackgroundError::InvalidInput(_) => "invalid_input",
        BackgroundError::UnknownKind(_) => "unknown_kind",
        BackgroundError::SelfAuthorization(_) => "self_authorization",
        BackgroundError::Unauthorized(_) => "unauthorized",
        BackgroundError::NotDue(_) => "not_due",
        BackgroundError::BudgetExhausted(_) => "budget_exhausted",
        BackgroundError::Draining(_) => "draining",
        BackgroundError::Conflict(_) => "conflict",
        BackgroundError::NotFound(_) => "not_found",
        BackgroundError::BackendFailure { .. } => "backend_failure",
    };
    error_response(code, &error.to_string())
}

fn record_response(d: &RoutineDefinition) -> RoutineRecordResponse {
    RoutineRecordResponse {
        routine_id: d.id.to_string(),
        name: d.name.clone(),
        objective: d.objective.clone(),
        interval_seconds: d.interval_seconds,
        capability_scope: d.capability_scope.as_str().to_owned(),
        budget_max_runs: d.budget_max_runs,
        author_ref: d.author_ref.clone(),
        authorized_by: d.authorized_by.clone().unwrap_or_default(),
        state: d.state.as_str().to_owned(),
        created_at: d.created_at,
        next_run_at: d.next_run_at,
        runs_completed: d.runs_completed,
    }
}

fn run_response(r: &RoutineRun) -> RoutineRunResponse {
    RoutineRunResponse {
        run_id: r.id.to_string(),
        routine_id: r.routine_id.to_string(),
        status: r.status.as_str().to_owned(),
        started_at: r.started_at,
        finished_at: r.finished_at.unwrap_or(0),
        evidence_ref: r.evidence_ref.clone().unwrap_or_default(),
    }
}

fn parse_id(raw: &str) -> Result<RoutineId, BackgroundError> {
    RoutineId::new(raw.to_owned())
}

pub fn dispatch<S: RoutineStorePort>(
    service: &mut BackgroundService<S>,
    request: RoutineCoreRequest,
) -> RoutineCoreResponse {
    let now = SystemClock.now_millis();
    match request.payload {
        Some(routine_core_request::Payload::Define(define)) => {
            let scope = match CapabilityScope::parse(&define.capability_scope) {
                Ok(v) => v,
                Err(e) => return map_error(&e),
            };
            match service.define(
                DefineRequest {
                    name: define.name,
                    objective: define.objective,
                    interval_seconds: define.interval_seconds,
                    capability_scope: scope,
                    budget_max_runs: define.budget_max_runs,
                    author_ref: define.author_ref,
                },
                now,
            ) {
                Ok(def) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::Record(record_response(
                        &def,
                    ))),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::Authorize(auth)) => {
            let id = match parse_id(&auth.routine_id) {
                Ok(v) => v,
                Err(e) => return map_error(&e),
            };
            let authorizer = match local_authorizer() {
                Ok(authorizer) => authorizer,
                Err(error) => return map_error(&error),
            };
            match service.authorize(&id, &authorizer, now) {
                Ok(def) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::Record(record_response(
                        &def,
                    ))),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::Disable(req)) => {
            let id = match parse_id(&req.routine_id) {
                Ok(v) => v,
                Err(e) => return map_error(&e),
            };
            match service.disable(&id) {
                Ok(def) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::Record(record_response(
                        &def,
                    ))),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::Get(req)) => {
            let id = match parse_id(&req.routine_id) {
                Ok(v) => v,
                Err(e) => return map_error(&e),
            };
            match service.get(&id) {
                Ok(def) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::Record(record_response(
                        &def,
                    ))),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::Run(req)) => {
            let id = match parse_id(&req.routine_id) {
                Ok(v) => v,
                Err(e) => return map_error(&e),
            };
            match service.run_now(&id, now, &req.evidence_ref) {
                Ok(run) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::Run(run_response(&run))),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::Tick(_)) => {
            match service.tick_blocked(now, crate::user_presence::REQUIRED_CAUSE) {
                Ok(runs) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::List(RoutineListResponse {
                        next_cursor: String::new(),
                        routines: Vec::new(),
                        runs: runs.iter().map(run_response).collect(),
                    })),
                },
                Err(e) => map_error(&e),
            }
        }
        Some(routine_core_request::Payload::List(request)) => {
            match list::list(service.store(), &request) {
                Ok(page) => RoutineCoreResponse {
                    payload: Some(routine_core_response::Payload::List(page)),
                },
                Err(error) => map_error(&error),
            }
        }
        None => error_response("invalid_input", "missing routine payload"),
    }
}
