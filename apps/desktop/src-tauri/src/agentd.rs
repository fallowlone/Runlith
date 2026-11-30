//! Bridge from Tauri commands to agentd.
//!
//! Each command opens one local IPC connection, handshakes as the recognized
//! `tauri-host` client kind, sends exactly one request and drops the
//! connection. The host never starts agentd: a missing daemon is reported as
//! `unavailable`, not spawned. Requests are pure reads, safe for the UI to
//! retry. Widget draft start and cancel change in-memory job state, so a
//! timeout can leave their outcome unknown.

#[cfg(not(unix))]
compile_error!(
    "the Runlith desktop host talks to agentd over a Unix socket; Windows is not wired yet"
);

use std::time::Duration;

use bytes::Bytes;
use ipc_contracts::proto::{
    control_request, control_response, human_decision_core_request, human_decision_core_response,
    task_core_request, task_core_response, widget_core_request, widget_core_response,
    BusinessError, ControlRequest, ControlResponse, GetTaskRequest, HumanDecisionCoreRequest,
    ListDependenciesRequest, ListHumanDecisionsRequest, ListProjectsRequest,
    ListTasksForProjectRequest, TaskCoreRequest, WidgetCoreRequest, WidgetDraftCancelRequest,
    WidgetDraftStartRequest, WidgetDraftStatusRequest,
};
use ipc_control::{ClientConfig, ClientSession, ControlError, CLIENT_KIND_TAURI_HOST};
use ipc_transport::TransportError;
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::dto::{
    ConnectionDto, ConnectionState, DecisionDto, ProjectDto, TaskDto, UiError, UiErrorKind,
    WidgetDraftDto,
};

/// Same budget agentctl uses for business replies.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for ids accepted from the webview (trust boundary).
const MAX_ID_LEN: usize = ipc_contracts::MAX_WIRE_ID_LEN;

#[tauri::command]
pub async fn connection_status() -> ConnectionDto {
    let client_build = ipc_control::default_client_build_version();
    match open_session().await {
        Ok(session) => ConnectionDto {
            state: ConnectionState::Connected,
            protocol: Some(session.protocol),
            daemon_build: Some(session.daemon_build),
            client_build,
            detail: None,
        },
        Err(error) => ConnectionDto {
            state: connection_state(error.kind),
            protocol: None,
            daemon_build: None,
            client_build,
            detail: Some(error.message),
        },
    }
}

#[tauri::command]
pub async fn list_projects() -> Result<Vec<ProjectDto>, UiError> {
    let mut after_id = String::new();
    let mut projects = Vec::new();
    loop {
        let request = ListProjectsRequest {
            after_id: after_id.clone(),
            page_size: ipc_contracts::MAX_LIST_PAGE_ITEMS,
        };
        let task_core_response::Payload::ListProjects(reply) =
            task_core(task_core_request::Payload::ListProjects(request)).await?
        else {
            return Err(unexpected_reply("ListProjects"));
        };
        if !reply.next_after_id.is_empty()
            && (reply.next_after_id <= after_id
                || reply
                    .projects
                    .last()
                    .is_none_or(|last| last.id != reply.next_after_id))
        {
            return Err(unexpected_reply("ListProjects cursor"));
        }
        projects.extend(reply.projects.into_iter().map(ProjectDto::from));
        if reply.next_after_id.is_empty() {
            return Ok(projects);
        }
        after_id = reply.next_after_id;
    }
}

#[tauri::command]
pub async fn list_tasks(project_id: String) -> Result<Vec<TaskDto>, UiError> {
    let project_id = validate_id("project_id", &project_id)?;
    let mut after_id = String::new();
    let mut tasks = Vec::new();
    loop {
        let request = ListTasksForProjectRequest {
            project_id: project_id.clone(),
            after_id: after_id.clone(),
            page_size: ipc_contracts::MAX_LIST_PAGE_ITEMS,
            allow_dependency_truncation: true,
        };
        let task_core_response::Payload::ListTasks(reply) =
            task_core(task_core_request::Payload::ListTasksForProject(request)).await?
        else {
            return Err(unexpected_reply("ListTasksForProject"));
        };
        if !reply.next_after_id.is_empty()
            && (reply.next_after_id <= after_id
                || reply
                    .tasks
                    .last()
                    .is_none_or(|last| last.id != reply.next_after_id))
        {
            return Err(unexpected_reply("ListTasks cursor"));
        }
        tasks.extend(reply.tasks.into_iter().map(TaskDto::from));
        if reply.next_after_id.is_empty() {
            return Ok(tasks);
        }
        after_id = reply.next_after_id;
    }
}

#[tauri::command]
pub async fn get_task(task_id: String) -> Result<TaskDto, UiError> {
    let id = validate_id("task_id", &task_id)?;
    let reply = task_core(task_core_request::Payload::GetTask(GetTaskRequest { id })).await?;
    match reply {
        task_core_response::Payload::GetTask(reply) => reply
            .task
            .map(TaskDto::from)
            .ok_or_else(|| unexpected_reply("GetTask missing task")),
        _ => Err(unexpected_reply("GetTask")),
    }
}

#[tauri::command]
pub async fn list_dependencies(task_id: String) -> Result<Vec<String>, UiError> {
    let task_id = validate_id("task_id", &task_id)?;
    let request = task_core_request::Payload::ListDependencies(ListDependenciesRequest { task_id });
    match task_core(request).await? {
        task_core_response::Payload::ListDependencies(reply) => Ok(reply.depends_on_ids),
        _ => Err(unexpected_reply("ListDependencies")),
    }
}

#[tauri::command]
pub async fn list_human_decisions() -> Result<Vec<DecisionDto>, UiError> {
    let mut after_seq = 0;
    let mut decisions = Vec::new();
    loop {
        let session = open_session().await?;
        if !session.inner.human_decision_allowed() {
            return Err(unsupported("Human Decision", session.protocol));
        }
        let request = HumanDecisionCoreRequest {
            payload: Some(human_decision_core_request::Payload::ListPending(
                ListHumanDecisionsRequest {
                    after_seq: Some(after_seq),
                },
            )),
        };
        let reply = exchange(
            session.inner,
            control_request::Payload::HumanDecisionCore(request),
        )
        .await?;
        let control_response::Payload::HumanDecisionCore(reply) = reply else {
            return Err(unexpected_reply("HumanDecisionCore"));
        };
        match reply.payload {
            Some(human_decision_core_response::Payload::ListPending(list)) => {
                let empty = list.decisions.is_empty();
                decisions.extend(list.decisions.into_iter().map(DecisionDto::from));
                match list.next_after_seq {
                    None => return Ok(decisions),
                    Some(next) if next > after_seq && !empty => after_seq = next,
                    Some(_) => return Err(unexpected_reply("ListPending cursor")),
                }
            }
            Some(human_decision_core_response::Payload::Error(error)) => {
                return Err(business_error(error))
            }
            _ => return Err(unexpected_reply("ListPending")),
        }
    }
}

async fn widget_core(payload: widget_core_request::Payload) -> Result<WidgetDraftDto, UiError> {
    let session = open_session().await?;
    if !session.inner.widget_allowed() {
        return Err(unsupported("Widget authoring", session.protocol));
    }
    let request = WidgetCoreRequest {
        payload: Some(payload),
    };
    let reply = exchange(session.inner, control_request::Payload::WidgetCore(request)).await?;
    let control_response::Payload::WidgetCore(reply) = reply else {
        return Err(unexpected_reply("WidgetCore"));
    };
    match reply.payload {
        Some(widget_core_response::Payload::Status(status)) => WidgetDraftDto::try_from(status),
        Some(widget_core_response::Payload::Error(error)) => Err(business_error(error)),
        None => Err(unexpected_reply("WidgetCore")),
    }
}

#[tauri::command]
pub async fn widget_draft_start(description: String) -> Result<WidgetDraftDto, UiError> {
    let description = widget_spec::validate_description(&description)
        .map_err(|error| UiError::new(UiErrorKind::Invalid, error.to_string()))?
        .to_owned();
    widget_core(widget_core_request::Payload::Start(
        WidgetDraftStartRequest { description },
    ))
    .await
}

#[tauri::command]
pub async fn widget_draft_status(job_id: String) -> Result<WidgetDraftDto, UiError> {
    let job_id = validate_job_id(&job_id)?;
    widget_core(widget_core_request::Payload::Status(
        WidgetDraftStatusRequest { job_id },
    ))
    .await
}

#[tauri::command]
pub async fn widget_draft_cancel(job_id: String) -> Result<WidgetDraftDto, UiError> {
    let job_id = validate_job_id(&job_id)?;
    widget_core(widget_core_request::Payload::Cancel(
        WidgetDraftCancelRequest { job_id },
    ))
    .await
}

struct OpenSession<S> {
    inner: ClientSession<S>,
    protocol: u32,
    daemon_build: String,
}

#[cfg(unix)]
async fn open_session() -> Result<OpenSession<impl AsyncRead + AsyncWrite + Unpin>, UiError> {
    use ipc_transport::platform::unix::{connect, resolve_endpoint};

    let endpoint = resolve_endpoint().map_err(|error| transport_error(&error))?;
    let stream = connect(&endpoint)
        .await
        .map_err(|error| transport_error(&error))?;
    let mut config = ClientConfig::widget_default(CLIENT_KIND_TAURI_HOST);
    config
        .requested_capabilities
        .push(ipc_contracts::TASK_LIST_PAGES_V1.to_owned());
    let mut inner = ClientSession::new(ipc_transport::FramedTransport::new(stream), config);
    let info = inner
        .perform_handshake()
        .await
        .map_err(|error| control_error(&error))?;
    Ok(OpenSession {
        inner,
        protocol: info.selected_version,
        daemon_build: info.daemon_build_version,
    })
}

async fn task_core(
    payload: task_core_request::Payload,
) -> Result<task_core_response::Payload, UiError> {
    let session = open_session().await?;
    if !session.inner.business_allowed() {
        return Err(unsupported("Task", session.protocol));
    }
    let request = TaskCoreRequest {
        payload: Some(payload),
    };
    if ipc_contracts::is_paged_list_request(&request)
        && !session
            .inner
            .has_capability(ipc_contracts::TASK_LIST_PAGES_V1)
    {
        return Err(control_error(&ControlError::UnsupportedCapability(
            ipc_contracts::TASK_LIST_PAGES_V1.to_owned(),
        )));
    }
    let reply = exchange(session.inner, control_request::Payload::TaskCore(request)).await?;
    let control_response::Payload::TaskCore(reply) = reply else {
        return Err(unexpected_reply("TaskCore"));
    };
    match reply.payload {
        Some(task_core_response::Payload::Error(error)) => Err(business_error(error)),
        Some(payload) => Ok(payload),
        None => Err(unexpected_reply("TaskCore")),
    }
}

/// One request frame out, one response frame back, then the connection drops.
async fn exchange<S>(
    session: ClientSession<S>,
    request: control_request::Payload,
) -> Result<control_response::Payload, UiError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (response_timeout, outcome) = match &request {
        control_request::Payload::WidgetCore(WidgetCoreRequest {
            payload: Some(widget_core_request::Payload::Start(_)),
        }) => (
            ipc_control::USER_PRESENCE_RESPONSE_TIMEOUT,
            "the widget draft outcome is unknown",
        ),
        control_request::Payload::WidgetCore(WidgetCoreRequest {
            payload: Some(widget_core_request::Payload::Cancel(_)),
        }) => (RESPONSE_TIMEOUT, "the widget draft outcome is unknown"),
        _ => (RESPONSE_TIMEOUT, "this read is safe to retry"),
    };
    let timeout = |after: Duration| {
        UiError::new(
            UiErrorKind::Ambiguous,
            format!("agentd did not complete its response within {after:?}. {outcome}"),
        )
    };
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(request),
        }
        .encode_to_vec(),
    );
    transport
        .write_frame(frame)
        .await
        .map_err(|error| transport_error(&error))?;
    let reply = tokio::time::timeout(response_timeout, transport.read_frame())
        .await
        .map_err(|_| timeout(response_timeout))?
        .map_err(|error| match error {
            TransportError::Timeout { after } => timeout(after),
            other => transport_error(&other),
        })?;
    ControlResponse::decode(reply.as_ref())
        .map_err(|error| {
            UiError::new(UiErrorKind::Internal, format!("undecodable reply: {error}"))
        })?
        .payload
        .ok_or_else(|| unexpected_reply("empty ControlResponse"))
}

/// Match the task/project ID domain so existing stored IDs remain readable.
fn validate_id(label: &str, value: &str) -> Result<String, UiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_LEN {
        return Err(UiError::new(
            UiErrorKind::Invalid,
            format!("{label} must be 1 to {MAX_ID_LEN} UTF-8 bytes"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_job_id(value: &str) -> Result<String, UiError> {
    let id = validate_id("job_id", value)?;
    if id.chars().any(char::is_control) {
        return Err(UiError::new(
            UiErrorKind::Invalid,
            "job_id must not contain control characters",
        ));
    }
    Ok(id)
}

fn connection_state(kind: UiErrorKind) -> ConnectionState {
    match kind {
        UiErrorKind::Unavailable => ConnectionState::Unavailable,
        UiErrorKind::Incompatible => ConnectionState::Incompatible,
        UiErrorKind::Security => ConnectionState::Security,
        UiErrorKind::Invalid
        | UiErrorKind::Business
        | UiErrorKind::Ambiguous
        | UiErrorKind::Internal => ConnectionState::Error,
    }
}

fn transport_error(error: &TransportError) -> UiError {
    match error {
        TransportError::EndpointUnavailable { .. } => UiError::new(
            UiErrorKind::Unavailable,
            "agentd is not running; start it with `agentctl start`",
        ),
        TransportError::EndpointSecurity(detail) => UiError::new(
            UiErrorKind::Security,
            format!("the agentd endpoint failed its security check: {detail}"),
        ),
        other => UiError::new(UiErrorKind::Internal, other.to_string()),
    }
}

fn control_error(error: &ControlError) -> UiError {
    match error {
        ControlError::Transport(transport) => transport_error(transport),
        ControlError::IncompatibleProtocol { .. }
        | ControlError::HandshakeRejected { .. }
        | ControlError::UnsupportedProtocol { .. }
        | ControlError::UnsupportedCapability(_)
        | ControlError::UnknownClientKind(_) => {
            UiError::new(UiErrorKind::Incompatible, error.to_string())
        }
        ControlError::Timeout { .. } => UiError::new(UiErrorKind::Unavailable, error.to_string()),
        ControlError::MalformedProtobuf(_)
        | ControlError::UnexpectedMessage(_)
        | ControlError::HandshakeRequired
        | ControlError::DuplicateHandshake
        | ControlError::InvalidHandshake(_)
        | ControlError::SessionTerminated => UiError::new(UiErrorKind::Internal, error.to_string()),
    }
}

fn business_error(error: BusinessError) -> UiError {
    UiError::new(UiErrorKind::Business, error.message)
}

fn unsupported(surface: &str, protocol: u32) -> UiError {
    UiError::new(
        UiErrorKind::Incompatible,
        format!("protocol {protocol} does not carry {surface} reads"),
    )
}

fn unexpected_reply(what: &str) -> UiError {
    UiError::new(
        UiErrorKind::Internal,
        format!("agentd answered with an unexpected message for {what}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn widget_start_returns_job_after_slow_confirmation() {
        use ipc_contracts::proto::{WidgetCoreResponse, WidgetDraftStatus};
        use ipc_transport::FramedTransport;

        let (client, peer) = tokio::io::duplex(1024);
        let server = tokio::spawn(async move {
            let mut transport = FramedTransport::new(peer);
            transport.read_frame().await.unwrap();
            tokio::time::sleep(Duration::from_secs(6)).await;
            let response = ControlResponse {
                payload: Some(control_response::Payload::WidgetCore(WidgetCoreResponse {
                    payload: Some(widget_core_response::Payload::Status(WidgetDraftStatus {
                        job_id: "draft-confirmed".to_owned(),
                        ..Default::default()
                    })),
                })),
            };
            transport.write_frame(response.encode_to_vec().into()).await
        });
        let session = ClientSession::new(
            FramedTransport::new(client),
            ClientConfig::widget_default(CLIENT_KIND_TAURI_HOST),
        );
        let reply = exchange(
            session,
            control_request::Payload::WidgetCore(WidgetCoreRequest {
                payload: Some(widget_core_request::Payload::Start(
                    WidgetDraftStartRequest {
                        description: "repository stars".to_owned(),
                    },
                )),
            }),
        )
        .await
        .unwrap();
        let control_response::Payload::WidgetCore(WidgetCoreResponse {
            payload: Some(widget_core_response::Payload::Status(draft)),
        }) = reply
        else {
            panic!("expected the newly started draft");
        };
        assert_eq!(draft.job_id, "draft-confirmed");
        server.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn widget_timeouts_distinguish_mutations_from_a_status_read() {
        use ipc_transport::FramedTransport;
        use widget_core_request::Payload;

        async fn timed_out(payload: Payload) -> UiError {
            let (client, peer) = tokio::io::duplex(1024);
            let server = tokio::spawn(async move {
                let mut transport = FramedTransport::new(peer);
                transport.read_frame().await.unwrap();
                std::future::pending::<()>().await;
            });
            let session = ClientSession::new(
                FramedTransport::new(client),
                ClientConfig::widget_default(CLIENT_KIND_TAURI_HOST),
            );
            let error = exchange(
                session,
                control_request::Payload::WidgetCore(WidgetCoreRequest {
                    payload: Some(payload),
                }),
            )
            .await
            .unwrap_err();
            server.abort();
            error
        }

        let (start, cancel, status) = tokio::join!(
            timed_out(Payload::Start(WidgetDraftStartRequest {
                description: "weather".to_owned()
            })),
            timed_out(Payload::Cancel(WidgetDraftCancelRequest {
                job_id: "draft-id".to_owned()
            })),
            timed_out(Payload::Status(WidgetDraftStatusRequest {
                job_id: "draft-id".to_owned()
            })),
        );
        for mutation in [start, cancel] {
            assert_eq!(mutation.kind, UiErrorKind::Ambiguous);
            assert!(
                mutation.message.contains("outcome is unknown"),
                "{mutation:?}"
            );
        }
        assert_eq!(status.kind, UiErrorKind::Ambiguous);
        assert!(status.message.contains("safe to retry"), "{status:?}");
    }

    #[test]
    fn task_and_project_ids_match_the_domain_bounds() {
        assert_eq!(validate_id("task_id", "  TASK-0229 ").unwrap(), "TASK-0229");
        for length in [128, 129, 256] {
            let id = "x".repeat(length);
            assert_eq!(validate_id("task_id", &id).unwrap(), id);
            assert_eq!(validate_id("project_id", &id).unwrap(), id);
        }
        assert_eq!(validate_id("task_id", "a\nb").unwrap(), "a\nb");
        assert_eq!(validate_id("project_id", "a\nb").unwrap(), "a\nb");
        assert_eq!(
            validate_job_id("a\nb").unwrap_err().kind,
            UiErrorKind::Invalid
        );
        for bad in ["", "   ", &"x".repeat(MAX_ID_LEN + 1)] {
            let error = validate_id("task_id", bad).unwrap_err();
            assert_eq!(error.kind, UiErrorKind::Invalid, "accepted {bad:?}");
        }
    }

    #[test]
    fn missing_daemon_and_version_mismatch_map_to_distinct_states() {
        let missing = transport_error(&TransportError::EndpointUnavailable {
            endpoint: "/tmp/agentd.sock".to_owned(),
        });
        assert_eq!(connection_state(missing.kind), ConnectionState::Unavailable);

        let mismatch = control_error(&ControlError::UnsupportedProtocol {
            negotiated: 3,
            required: 4,
        });
        assert_eq!(
            connection_state(mismatch.kind),
            ConnectionState::Incompatible
        );

        let security = transport_error(&TransportError::EndpointSecurity("owner".to_owned()));
        assert_eq!(connection_state(security.kind), ConnectionState::Security);
    }
}
