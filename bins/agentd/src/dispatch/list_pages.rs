use super::*;
use app_services::Clock;
use ipc_contracts::proto::{ListProjectsRequest, ListTasksForProjectRequest};
use prost::Message;

const BYTE_BUDGET: usize = ipc_transport::MAX_FRAME_BYTES - 1024;
/// Per-row encoding slack (tag and length prefix) counted on top of a DTO.
const ROW_OVERHEAD: usize = 10;
/// Appended to a name clipped to fit one list page.
const NAME_CLIPPED_MARKER: &str = "\n[name truncated: too large for one list page]";
const CLIPPED_MARKER: &str = "\n[objective truncated: too large for one list page]";

/// Shortens `text` to at most `max` bytes on a char boundary.
fn clip_to(text: &mut String, max: usize) {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

fn valid_page(after: &str, size: u32) -> bool {
    if size == 0 {
        return after.is_empty();
    }
    size > 0
        && size <= ipc_contracts::MAX_LIST_PAGE_ITEMS
        && (after.is_empty() || TaskId::new(after).is_ok_and(|id| id.as_str() == after))
}

pub(super) fn projects<C: Clock>(
    service: &TaskService<C>,
    request: ListProjectsRequest,
) -> TaskCoreResponse {
    if !valid_page(&request.after_id, request.page_size) {
        return invalid_argument("invalid list page size or cursor");
    }
    let legacy = request.page_size == 0;
    let fetch_limit = if legacy {
        u32::MAX
    } else {
        request.page_size + 1
    };
    let available = match service.list_projects_page(&request.after_id, fetch_limit, BYTE_BUDGET) {
        Ok(items) => items,
        Err(error) => return error_response(error),
    };
    let mut reply = ListProjectsResponse::default();
    let mut bytes = 0;
    let mut more = false;
    for project in available {
        let mut dto = project_dto(&project);
        let cost = dto.encoded_len() + ROW_OVERHEAD;
        if !legacy && reply.projects.is_empty() && cost > BYTE_BUDGET {
            let fixed = cost - dto.name.len();
            clip_to(
                &mut dto.name,
                BYTE_BUDGET.saturating_sub(fixed + NAME_CLIPPED_MARKER.len() + ROW_OVERHEAD),
            );
            dto.name.push_str(NAME_CLIPPED_MARKER);
            reply.projects.push(dto);
            more = true;
            break;
        }
        if (!legacy && reply.projects.len() == request.page_size as usize)
            || bytes + cost > BYTE_BUDGET
        {
            more = true;
            break;
        }
        bytes += cost;
        reply.projects.push(dto);
    }
    if more {
        if legacy {
            return invalid_argument("list exceeds one frame; use task-list-pages-v1");
        }
        let Some(last) = reply.projects.last() else {
            return invalid_argument("project exceeds the list frame budget");
        };
        reply.next_after_id.clone_from(&last.id);
    }
    success(task_core_response::Payload::ListProjects(reply))
}

pub(super) fn tasks<C: Clock>(
    service: &TaskService<C>,
    request: ListTasksForProjectRequest,
) -> TaskCoreResponse {
    if !valid_page(&request.after_id, request.page_size) {
        return invalid_argument("invalid list page size or cursor");
    }
    let legacy = request.page_size == 0;
    let fetch_limit = if legacy {
        u32::MAX
    } else {
        request.page_size + 1
    };
    let project = match ProjectId::new(request.project_id) {
        Ok(id) => id,
        Err(error) => return error_response(ServiceError::Domain(error)),
    };
    let available = match service.list_task_summaries_page(
        &project,
        &request.after_id,
        fetch_limit,
        BYTE_BUDGET,
    ) {
        Ok(items) => items,
        Err(error) => return error_response(error),
    };
    let mut reply = ListTasksResponse::default();
    let mut bytes = 0;
    let mut more = false;
    for task in available {
        let mut dto = TaskDto {
            id: task.id.to_string(),
            project_id: task.project_id.to_string(),
            objective: task.objective,
            state: task.state.as_str().to_owned(),
            depends_on: task.depends_on.iter().map(ToString::to_string).collect(),
            depends_on_truncated: false,
        };
        let cost = dto.encoded_len() + ROW_OVERHEAD;
        // A row stored before admission bounded objectives can exceed a
        // whole page by itself. A paged reply must still move the cursor
        // past it, so the first row of a page is clipped to fit instead of
        // failing every page that reaches it.
        if !legacy && reply.tasks.is_empty() && cost > BYTE_BUDGET {
            let fixed = cost - dto.objective.len();
            if fixed + CLIPPED_MARKER.len() + ROW_OVERHEAD > BYTE_BUDGET {
                if !request.allow_dependency_truncation {
                    return invalid_argument(
                        "task dependencies exceed the list frame budget; opt in to dependency summaries",
                    );
                }
                // Reserve half the row only when objective clipping cannot
                // preserve the full dependency list.
                let mut dependency_bytes = 0;
                let keep = dto
                    .depends_on
                    .iter()
                    .take_while(|id| {
                        dependency_bytes += id.len() + ROW_OVERHEAD;
                        dependency_bytes <= BYTE_BUDGET / 2
                    })
                    .count();
                dto.depends_on_truncated = keep < dto.depends_on.len();
                dto.depends_on.truncate(keep);
            }
            let cost = dto.encoded_len() + ROW_OVERHEAD;
            if cost > BYTE_BUDGET {
                let fixed = cost - dto.objective.len();
                clip_to(
                    &mut dto.objective,
                    BYTE_BUDGET.saturating_sub(fixed + CLIPPED_MARKER.len() + ROW_OVERHEAD),
                );
                dto.objective.push_str(CLIPPED_MARKER);
            }
            // The clipped row fills the page and the storage read stops at
            // the oversized row, so whether more rows follow is unknown:
            // hand out the cursor (a last page then ends with an empty one).
            reply.tasks.push(dto);
            more = true;
            break;
        }
        if (!legacy && reply.tasks.len() == request.page_size as usize)
            || bytes + cost > BYTE_BUDGET
        {
            more = true;
            break;
        }
        bytes += cost;
        reply.tasks.push(dto);
    }
    if more {
        if legacy {
            return invalid_argument("list exceeds one frame; use task-list-pages-v1");
        }
        let Some(last) = reply.tasks.last() else {
            return invalid_argument("task exceeds the list frame budget");
        };
        reply.next_after_id.clone_from(&last.id);
    }
    success(task_core_response::Payload::ListTasks(reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc_contracts::proto::{CreateProjectRequest, CreateTaskRequest};

    fn service(dir: &std::path::Path) -> TaskService<app_services::FixedClock> {
        TaskService::attach(
            storage_sqlite::SqliteStore::open(dir.join("state.sqlite3")).unwrap(),
            app_services::FixedClock(1000),
        )
    }

    #[test]
    fn large_objectives_are_retrieved_through_bounded_pages_and_legacy_fails_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let project = ProjectId::new("project").unwrap();
        service
            .create_project(&Project::new(project.clone(), "project").unwrap())
            .unwrap();
        for id in ["a", "b"] {
            service
                .create_task(
                    &Task::draft(
                        TaskId::new(id).unwrap(),
                        project.clone(),
                        "x".repeat(600_000),
                    )
                    .unwrap(),
                )
                .unwrap();
        }
        service.mark_ready(&TaskId::new("a").unwrap()).unwrap();
        let other = ProjectId::new("other").unwrap();
        service
            .create_project(&Project::new(other.clone(), "other").unwrap())
            .unwrap();
        service
            .create_task(
                &Task::draft(TaskId::new("aa").unwrap(), other, "must not appear").unwrap(),
            )
            .unwrap();
        let legacy = dispatch(
            &mut service,
            TaskCoreRequest {
                payload: Some(task_core_request::Payload::ListTasksForProject(
                    ListTasksForProjectRequest {
                        project_id: project.to_string(),
                        ..Default::default()
                    },
                )),
            },
            None,
        );
        assert!(matches!(
            legacy.payload,
            Some(task_core_response::Payload::Error(_))
        ));
        let mut after_id = String::new();
        let mut ids = Vec::new();
        for page in 0..2 {
            let response = tasks(
                &service,
                ListTasksForProjectRequest {
                    project_id: project.to_string(),
                    after_id: after_id.clone(),
                    page_size: 256,
                    ..Default::default()
                },
            );
            let envelope = ipc_contracts::proto::ControlResponse {
                payload: Some(ipc_contracts::proto::control_response::Payload::TaskCore(
                    response.clone(),
                )),
            };
            assert!(envelope.encoded_len() <= ipc_transport::MAX_FRAME_BYTES);
            let Some(task_core_response::Payload::ListTasks(reply)) = response.payload else {
                panic!("page failed");
            };
            assert_eq!(reply.tasks.len(), 1);
            assert_eq!(reply.tasks[0].objective, "x".repeat(600_000));
            assert_eq!(reply.tasks[0].project_id, project.as_str());
            assert!(!reply.tasks[0].depends_on_truncated);
            assert_eq!(
                reply.tasks[0].state,
                if page == 0 { "READY" } else { "DRAFT" }
            );
            ids.push(reply.tasks[0].id.clone());
            assert_eq!(reply.next_after_id.is_empty(), page == 1);
            after_id = reply.next_after_id;
        }
        assert_eq!(ids, ["a", "b"]);
    }

    /// Audit chunk:15#1: an objective that fits one create-request frame
    /// but not one list row must not be accepted, because a stored row the
    /// listing cannot send would hide every later task of the project.
    #[test]
    fn objective_too_large_for_one_list_row_is_refused_at_creation() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let project = ProjectId::new("p").unwrap();
        service
            .create_project(&Project::new(project.clone(), "project").unwrap())
            .unwrap();
        let oversized = task_domain::MAX_TASK_OBJECTIVE_BYTES + 1;
        let mut created = Vec::new();
        for (id, objective) in [("a", "x".repeat(oversized)), ("b", "small".to_owned())] {
            let response = dispatch(
                &mut service,
                TaskCoreRequest {
                    payload: Some(task_core_request::Payload::CreateTask(CreateTaskRequest {
                        id: id.into(),
                        project_id: "p".into(),
                        objective,
                    })),
                },
                None,
            );
            created.push(matches!(
                response.payload,
                Some(task_core_response::Payload::CreateTask(_))
            ));
        }
        assert_eq!(created, [false, true], "only the oversized create fails");

        let response = tasks(
            &service,
            ListTasksForProjectRequest {
                project_id: "p".into(),
                after_id: String::new(),
                page_size: 256,
                ..Default::default()
            },
        );
        let Some(task_core_response::Payload::ListTasks(reply)) = response.payload else {
            panic!("listing failed: {response:?}");
        };
        assert_eq!(
            reply
                .tasks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
    }

    #[test]
    fn project_name_too_large_for_one_list_row_is_refused_at_creation() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let response = dispatch(
            &mut service,
            TaskCoreRequest {
                payload: Some(task_core_request::Payload::CreateProject(
                    CreateProjectRequest {
                        id: "p".into(),
                        name: "n".repeat(task_domain::MAX_PROJECT_NAME_BYTES + 1),
                    },
                )),
            },
            None,
        );
        assert!(matches!(
            response.payload,
            Some(task_core_response::Payload::Error(_))
        ));
        assert!(service.list_projects().unwrap().is_empty());
    }

    /// A row stored before the admission limit existed (or by a future
    /// writer) must not stop pagination either: the listing clips the
    /// oversized objective and the cursor moves past it.
    #[test]
    fn stored_oversized_objective_is_clipped_so_pagination_advances() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let project = ProjectId::new("p").unwrap();
        service
            .create_project(&Project::new(project.clone(), "project").unwrap())
            .unwrap();
        for id in ["a", "b"] {
            service
                .create_task(&Task::draft(TaskId::new(id).unwrap(), project.clone(), "x").unwrap())
                .unwrap();
        }
        let mut connection = rusqlite::Connection::open(dir.path().join("state.sqlite3")).unwrap();
        let dependencies: Vec<_> = (0..3000)
            .map(|i| format!("z{i:04}{}", "x".repeat(230)))
            .collect();
        let transaction = connection.transaction().unwrap();
        for id in &dependencies {
            transaction.execute("INSERT INTO tasks(id,project_id,objective,state) VALUES(?1,'p','dependency','DRAFT')", [id]).unwrap();
            transaction
                .execute(
                    "INSERT INTO task_dependencies(task_id,depends_on_id) VALUES('a',?1)",
                    [id],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        connection
            .execute(
                "UPDATE tasks SET objective = ?1 WHERE id = 'a'",
                [&"x".repeat(1_047_800)],
            )
            .unwrap();

        let mut after_id = String::new();
        let mut seen = Vec::new();
        for _ in 0..16 {
            let response = tasks(
                &service,
                ListTasksForProjectRequest {
                    project_id: "p".into(),
                    after_id: after_id.clone(),
                    page_size: 256,
                    ..Default::default()
                },
            );
            let envelope = ipc_contracts::proto::ControlResponse {
                payload: Some(ipc_contracts::proto::control_response::Payload::TaskCore(
                    response.clone(),
                )),
            };
            assert!(envelope.encoded_len() <= ipc_transport::MAX_FRAME_BYTES);
            let Some(task_core_response::Payload::ListTasks(reply)) = response.payload else {
                panic!("listing failed at cursor {after_id:?}: {response:?}");
            };
            for task in reply.tasks {
                if task.id == "a" {
                    assert_eq!(task.depends_on, dependencies);
                    assert!(!task.depends_on_truncated);
                    assert!(task.objective.ends_with(CLIPPED_MARKER));
                }
                seen.push(task.id);
            }
            if reply.next_after_id.is_empty() {
                break;
            }
            after_id = reply.next_after_id;
        }
        assert_eq!(
            seen,
            ["a".to_owned(), "b".to_owned()]
                .into_iter()
                .chain(dependencies)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn stored_oversized_project_name_does_not_block_later_projects() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        for id in ["a", "b"] {
            service
                .create_project(&Project::new(ProjectId::new(id).unwrap(), id).unwrap())
                .unwrap();
        }
        let original = "界".repeat(400_000);
        let connection = rusqlite::Connection::open(dir.path().join("state.sqlite3")).unwrap();
        connection
            .execute("UPDATE projects SET name=?1 WHERE id='a'", [&original])
            .unwrap();
        let response = projects(
            &service,
            ListProjectsRequest {
                page_size: 256,
                ..Default::default()
            },
        );
        assert!(response.encoded_len() < BYTE_BUDGET + 32);
        let Some(task_core_response::Payload::ListProjects(first)) = response.payload else {
            panic!("oversized project blocked listing");
        };
        assert_eq!(first.projects[0].id, "a");
        assert!(first.projects[0]
            .name
            .ends_with("[name truncated: too large for one list page]"));
        let response = projects(
            &service,
            ListProjectsRequest {
                page_size: 256,
                after_id: first.next_after_id,
            },
        );
        let Some(task_core_response::Payload::ListProjects(second)) = response.payload else {
            panic!("later project hidden");
        };
        assert_eq!(second.projects[0].id, "b");
        let stored: String = connection
            .query_row("SELECT name FROM projects WHERE id='a'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, original);
    }

    #[test]
    fn stored_oversized_dependencies_do_not_block_later_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let project = ProjectId::new("p").unwrap();
        service
            .create_project(&Project::new(project.clone(), "p").unwrap())
            .unwrap();
        for id in ["a", "b"] {
            service
                .create_task(
                    &Task::draft(TaskId::new(id).unwrap(), project.clone(), "objective").unwrap(),
                )
                .unwrap();
        }
        let mut connection = rusqlite::Connection::open(dir.path().join("state.sqlite3")).unwrap();
        let transaction = connection.transaction().unwrap();
        for i in 0..5000 {
            let id = format!("z{i:04}{}", "x".repeat(230));
            transaction.execute("INSERT INTO tasks(id,project_id,objective,state) VALUES(?1,'p','dependency','DRAFT')", [&id]).unwrap();
            transaction
                .execute(
                    "INSERT INTO task_dependencies(task_id,depends_on_id) VALUES('a',?1)",
                    [&id],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        let old_client_response = tasks(
            &service,
            ListTasksForProjectRequest::decode(&b"\x0a\x01p\x18\x01"[..]).unwrap(),
        );
        let Some(task_core_response::Payload::Error(error)) = old_client_response.payload else {
            panic!("old paged client silently received incomplete dependencies");
        };
        assert_eq!(error.code, BusinessErrorCode::InvalidArgument as i32);
        let response = tasks(
            &service,
            ListTasksForProjectRequest {
                project_id: "p".into(),
                page_size: 1,
                allow_dependency_truncation: true,
                ..Default::default()
            },
        );
        let envelope = ipc_contracts::proto::ControlResponse {
            payload: Some(ipc_contracts::proto::control_response::Payload::TaskCore(
                response.clone(),
            )),
        };
        assert!(
            envelope.encoded_len() <= ipc_transport::MAX_FRAME_BYTES,
            "oversized dependency frame: {}",
            envelope.encoded_len()
        );
        let Some(task_core_response::Payload::ListTasks(first)) = response.payload else {
            panic!("oversized dependencies blocked listing");
        };
        assert_eq!(first.tasks[0].id, "a");
        assert!(first.tasks[0].depends_on_truncated);
        assert!(!first.tasks[0].depends_on.is_empty());
        assert!(first.tasks[0].depends_on.len() < 5000);
        let response = tasks(
            &service,
            ListTasksForProjectRequest {
                project_id: "p".into(),
                page_size: 1,
                after_id: first.next_after_id,
                allow_dependency_truncation: true,
            },
        );
        let Some(task_core_response::Payload::ListTasks(second)) = response.payload else {
            panic!("later task hidden");
        };
        assert_eq!(second.tasks[0].id, "b");
        assert_eq!(
            service
                .list_dependencies(&TaskId::new("a").unwrap())
                .unwrap()
                .len(),
            5000
        );
    }

    #[test]
    fn task_pages_carry_dependency_ids_for_their_own_tasks_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        let project = ProjectId::new("project").unwrap();
        service
            .create_project(&Project::new(project.clone(), "project").unwrap())
            .unwrap();
        for id in ["a", "b", "c"] {
            service
                .create_task(&Task::draft(TaskId::new(id).unwrap(), project.clone(), "x").unwrap())
                .unwrap();
        }
        for (task, target) in [("c", "b"), ("c", "a"), ("b", "a")] {
            service
                .add_dependency(&TaskId::new(task).unwrap(), &TaskId::new(target).unwrap())
                .unwrap();
        }
        let mut seen = Vec::new();
        let mut after_id = String::new();
        loop {
            let response = tasks(
                &service,
                ListTasksForProjectRequest {
                    project_id: project.to_string(),
                    after_id: after_id.clone(),
                    page_size: 2,
                    ..Default::default()
                },
            );
            let Some(task_core_response::Payload::ListTasks(reply)) = response.payload else {
                panic!("page failed");
            };
            seen.extend(reply.tasks.into_iter().map(|t| (t.id, t.depends_on)));
            if reply.next_after_id.is_empty() {
                break;
            }
            after_id = reply.next_after_id;
        }
        let response = dispatch(
            &mut service,
            TaskCoreRequest {
                payload: Some(task_core_request::Payload::ListDependencies(
                    ipc_contracts::proto::ListDependenciesRequest {
                        task_id: "c".into(),
                    },
                )),
            },
            None,
        );
        let Some(task_core_response::Payload::ListDependencies(detail)) = response.payload else {
            panic!("dependency detail failed");
        };
        assert_eq!(detail.depends_on_ids, ["a", "b"]);
        assert_eq!(
            seen,
            [
                ("a".to_owned(), vec![]),
                ("b".to_owned(), vec!["a".to_owned()]),
                ("c".to_owned(), vec!["a".to_owned(), "b".to_owned()]),
            ]
        );
    }

    #[test]
    fn count_pages_preserve_order_and_reject_invalid_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service(dir.path());
        for id in ["a", "b", "c"] {
            service
                .create_project(&Project::new(ProjectId::new(id).unwrap(), id).unwrap())
                .unwrap();
        }
        let first = projects(
            &service,
            ListProjectsRequest {
                after_id: String::new(),
                page_size: 2,
            },
        );
        let Some(task_core_response::Payload::ListProjects(first)) = first.payload else {
            panic!("page failed");
        };
        assert_eq!(
            first
                .projects
                .iter()
                .map(|project| project.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(first.next_after_id, "b");
        let next = projects(
            &service,
            ListProjectsRequest {
                after_id: first.next_after_id,
                page_size: 2,
            },
        );
        let Some(task_core_response::Payload::ListProjects(next)) = next.payload else {
            panic!("page failed");
        };
        assert_eq!(next.projects[0].id, "c");
        assert!(next.next_after_id.is_empty());
        let legacy = projects(&service, ListProjectsRequest::default());
        let Some(task_core_response::Payload::ListProjects(legacy)) = legacy.payload else {
            panic!("legacy list failed");
        };
        assert_eq!(legacy.projects.len(), 3);
        assert!(legacy.next_after_id.is_empty());
        for (after_id, page_size) in [(" bad ", 1), ("", 257), ("a", 0)] {
            let reply = projects(
                &service,
                ListProjectsRequest {
                    after_id: after_id.to_owned(),
                    page_size,
                },
            );
            assert!(matches!(
                reply.payload,
                Some(task_core_response::Payload::Error(_))
            ));
        }
    }
}
