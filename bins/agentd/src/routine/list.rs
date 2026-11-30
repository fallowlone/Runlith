use background::model::{BackgroundError, RoutineId, RunId};
use background::port::RoutineStorePort;
use ipc_contracts::proto::{RoutineListRequest, RoutineListResponse};
use prost::Message;

const BYTE_BUDGET: usize = ipc_transport::MAX_FRAME_BYTES - 1024;

pub(super) fn list<S: RoutineStorePort>(
    store: &S,
    request: &RoutineListRequest,
) -> Result<RoutineListResponse, BackgroundError> {
    if request.paginated {
        return page(store, &request.cursor);
    }
    if !request.cursor.is_empty() {
        return Err(BackgroundError::InvalidInput(
            "cursor requires pagination".into(),
        ));
    }
    let mut result = RoutineListResponse::default();
    let mut cursor = String::new();
    loop {
        let next = page(store, &cursor)?;
        if result.encoded_len() + next.encoded_len() > BYTE_BUDGET {
            return Err(BackgroundError::InvalidInput(
                "routine list exceeds one frame; use pagination".into(),
            ));
        }
        result.routines.extend(next.routines);
        result.runs.extend(next.runs);
        cursor = next.next_cursor;
        if cursor.is_empty() {
            return Ok(result);
        }
    }
}

// Eight maximum-sized Unicode definitions fit below the 1 MiB transport limit.
const PAGE_SIZE: u32 = 8;

pub(super) fn page<S: RoutineStorePort>(
    store: &S,
    cursor: &str,
) -> Result<RoutineListResponse, BackgroundError> {
    let mut page = RoutineListResponse::default();
    if cursor.is_empty() || cursor.starts_with("definitions:") {
        let after = cursor
            .strip_prefix("definitions:")
            .map(RoutineId::new)
            .transpose()?;
        let definitions = store.definitions_page(after.as_ref(), PAGE_SIZE)?;
        page.next_cursor = if definitions.len() == usize::try_from(PAGE_SIZE).unwrap_or(0) {
            definitions
                .last()
                .map(|d| format!("definitions:{}", d.id))
                .unwrap_or_default()
        } else {
            "runs:".to_owned()
        };
        page.routines = definitions.iter().map(super::record_response).collect();
    } else if let Some(after) = cursor.strip_prefix("runs:") {
        let after = if after.is_empty() {
            None
        } else {
            Some(RunId::new(after)?)
        };
        let runs = store.history_page(after.as_ref(), PAGE_SIZE)?;
        if runs.len() == usize::try_from(PAGE_SIZE).unwrap_or(0) {
            page.next_cursor = runs
                .last()
                .map(|r| format!("runs:{}", r.id))
                .unwrap_or_default();
        }
        page.runs = runs.iter().map(super::run_response).collect();
    } else {
        return Err(BackgroundError::InvalidInput(
            "invalid routine list cursor".to_owned(),
        ));
    }
    if page.encoded_len() > BYTE_BUDGET {
        return Err(BackgroundError::InvalidInput(
            "routine page exceeds frame budget".into(),
        ));
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use background::mint::{mint_routine_id, mint_run_id};
    use background::model::{CapabilityScope, RoutineDefinition, RoutineRun};
    use storage_sqlite::SqliteStore;

    #[test]
    fn persisted_history_larger_than_a_frame_is_complete_through_bounded_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routines.sqlite");
        let mut store = SqliteStore::open(&path).unwrap();
        let mut expected_defs = Vec::new();
        let mut expected_runs = Vec::new();
        for n in 0..24 {
            let def = RoutineDefinition::define(
                mint_routine_id(1000, n),
                "routine",
                "🦀".repeat(16_384),
                60,
                CapabilityScope::ReadOnly,
                10,
                "author",
                1000,
            )
            .unwrap();
            store.define(&def).unwrap();
            expected_defs.push(def.id.to_string());
            for j in 0..16 {
                let mut run =
                    RoutineRun::start(mint_run_id(2000, n * 16 + j), def.id.clone(), 2000).unwrap();
                store.start_run(&run).unwrap();
                run.block_with_reason(&"🦀".repeat(1024), 2000).unwrap();
                store.update_run(&run).unwrap();
                expected_runs.push(run.id.to_string());
            }
        }
        drop(store);
        let store = SqliteStore::open(path).unwrap();
        assert!(list(&store, &RoutineListRequest::default()).is_err());
        let mut request = RoutineListRequest {
            paginated: true,
            ..Default::default()
        };
        let mut defs = Vec::new();
        let mut runs = Vec::new();
        let mut total_bytes = 0;
        for _ in 0..100 {
            let reply = list(&store, &request).unwrap();
            let envelope = ipc_contracts::proto::ControlResponse {
                payload: Some(
                    ipc_contracts::proto::control_response::Payload::RoutineCore(
                        ipc_contracts::proto::RoutineCoreResponse {
                            payload: Some(
                                ipc_contracts::proto::routine_core_response::Payload::List(
                                    reply.clone(),
                                ),
                            ),
                        },
                    ),
                ),
            };
            assert!(envelope.encoded_len() <= ipc_transport::MAX_FRAME_BYTES);
            total_bytes += envelope.encoded_len();
            defs.extend(reply.routines.iter().map(|d| d.routine_id.clone()));
            runs.extend(reply.runs.iter().map(|r| r.run_id.clone()));
            if reply.next_cursor.is_empty() {
                break;
            }
            assert_ne!(reply.next_cursor, request.cursor);
            request.cursor = reply.next_cursor;
        }
        assert!(total_bytes > ipc_transport::MAX_FRAME_BYTES * 2);
        assert_eq!(defs, expected_defs);
        assert_eq!(runs, expected_runs);
        assert!(page(&store, "garbage").is_err());
    }

    #[test]
    fn legacy_client_receives_both_definitions_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SqliteStore::open(dir.path().join("r.sqlite")).unwrap();
        let def = RoutineDefinition::define(
            mint_routine_id(1000, 0),
            "routine",
            "objective",
            60,
            CapabilityScope::ReadOnly,
            10,
            "author",
            1000,
        )
        .unwrap();
        store.define(&def).unwrap();
        let run = RoutineRun::start(mint_run_id(2000, 0), def.id.clone(), 2000).unwrap();
        store.start_run(&run).unwrap();
        let reply = list(&store, &RoutineListRequest::default()).unwrap();
        assert_eq!(reply.routines.len(), 1);
        assert_eq!(reply.runs.len(), 1);
        assert!(reply.next_cursor.is_empty());
    }
}
