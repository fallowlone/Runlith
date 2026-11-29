//! Regression tests: a slow provider call or provider probe must not hold a
//! shared service mutex (the business mutex or the human-decision mutex), so
//! requests on unrelated connections stay responsive.
//!
//! Each test parks one connection inside a stand-in provider (a planner call
//! or the `--version` probe that derives the policy fingerprint) and then
//! requires a request on another connection to be answered within one second.

use super::*;
use ipc_contracts::proto::{
    control_request, control_response, human_decision_core_request, planning_core_request,
    planning_core_response, task_core_request, ApplyHumanContinuationRequest, BusinessErrorCode,
    ControlRequest, ControlResponse, HumanDecisionCoreRequest, LifecycleRequest,
    ListHumanDecisionsRequest, ListProjectsRequest, PlanningContext, PlanningCoreRequest,
    TaskCoreRequest, TaskLifecycleOp, TriggerPlanningRequest,
};
use ipc_control::{ClientConfig, ClientSession};
use prost::Message;
use std::os::unix::fs::PermissionsExt;

type Client = FramedTransport<tokio::io::DuplexStream>;

/// How long the stand-in provider stays inside one call.
const PROVIDER_SECONDS: u64 = 6;
/// Head start that lets the first request reach the provider call.
const REACH_PROVIDER: Duration = Duration::from_millis(1500);
/// Bound within which an unrelated request must be answered.
const PROMPT: Duration = Duration::from_secs(1);

async fn connect(services: ConnectionServices) -> Client {
    let (shutdown, _receiver) = tokio::sync::watch::channel(false);
    let (client, server) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        serve_connection(
            server,
            &ServerConfig::g17_default(),
            services,
            shutdown,
            None,
        )
        .await
    });
    let mut client = ClientSession::new(
        FramedTransport::new(client),
        ClientConfig::workspace_intent_default(ipc_control::CLIENT_KIND_AGENTCTL),
    );
    client.perform_handshake().await.unwrap();
    client.into_inner()
}

async fn send(client: &mut Client, payload: control_request::Payload) {
    client
        .write_frame(bytes::Bytes::from(
            ControlRequest {
                payload: Some(payload),
            }
            .encode_to_vec(),
        ))
        .await
        .unwrap();
}

async fn reply_within_bound(client: &mut Client, stalled: &str) -> ControlResponse {
    let frame = tokio::time::timeout(PROMPT, client.read_frame())
        .await
        .unwrap_or_else(|_| panic!("{stalled}"))
        .unwrap();
    ControlResponse::decode(&frame[..]).unwrap()
}

fn list_projects() -> control_request::Payload {
    control_request::Payload::TaskCore(TaskCoreRequest {
        payload: Some(task_core_request::Payload::ListProjects(
            ListProjectsRequest::default(),
        )),
    })
}

fn trigger_planning(task: &str) -> control_request::Payload {
    control_request::Payload::PlanningCore(PlanningCoreRequest {
        payload: Some(planning_core_request::Payload::Trigger(
            TriggerPlanningRequest {
                context: Some(PlanningContext {
                    task_id: task.into(),
                    plan_branch_id: "branch-plan".into(),
                    evidence_ref: "evidence-plan".into(),
                    ..Default::default()
                }),
            },
        )),
    })
}

fn list_pending_decisions() -> control_request::Payload {
    control_request::Payload::HumanDecisionCore(HumanDecisionCoreRequest {
        payload: Some(human_decision_core_request::Payload::ListPending(
            ListHumanDecisionsRequest::default(),
        )),
    })
}

fn executable_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn services(
    db: &std::path::Path,
    config: &DaemonConfig,
    business: Option<BusinessHandle>,
    provider: std::path::PathBuf,
) -> ConnectionServices {
    ConnectionServices {
        user_presence: Arc::new(user_presence::UserPresence::for_test(|_| Ok(()))),
        business,
        execution: Some(Arc::new(execution::ExecutionComposition::new(
            db.to_path_buf(),
            Some(provider),
        ))),
        approval: None,
        human_decision: open_human_decision_service(config).unwrap(),
        vault: None,
        finder: open_finder(),
        memory: None,
        routine: None,
        worker: None,
        org: None,
        widget: None,
    }
}

async fn seed_planning_task(business: &BusinessHandle) {
    let mut tasks = business.lock().await;
    let project = task_domain::ProjectId::new("P-1").unwrap();
    tasks
        .create_project(&task_domain::Project::new(project.clone(), "p").unwrap())
        .unwrap();
    tasks
        .create_planning_task(
            task_domain::TaskId::new("T-PLAN").unwrap(),
            project,
            "inspect the parser",
            vec!["repo:src".to_owned()],
            vec!["c1".to_owned()],
            "low",
            true,
        )
        .unwrap();
}

/// Planner stand-in: the `--version` probe is instant and the planner call
/// itself stays in flight. The G6 confinement forbids executing
/// `/bin/sleep`, so the delay is a shell-builtin busy wait.
fn slow_planner(dir: &std::path::Path) -> std::path::PathBuf {
    executable_script(
        dir,
        "slow-planner.sh",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\n\
             while [ \"$SECONDS\" -lt {PROVIDER_SECONDS} ]; do :; done\n"
        ),
    )
}

/// While a planning trigger is inside the planner call, a human-decision
/// request must not hold the business mutex waiting for a human-decision
/// mutex the planner holds, so an unrelated task request is still answered.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn task_request_is_not_stalled_behind_planner_call_and_decision_poll() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data/state.sqlite3");
    let config = DaemonConfig::with_execution(&db);
    let business = open_business_service(&config).unwrap();
    seed_planning_task(business.as_ref().unwrap()).await;
    let services = services(&db, &config, business, slow_planner(dir.path()));

    let mut planning_client = connect(services.clone()).await;
    send(&mut planning_client, trigger_planning("T-PLAN")).await;
    tokio::time::sleep(REACH_PROVIDER).await;

    // Desktop-style poll: takes the business mutex, then the human-decision
    // mutex.
    let mut decision_client = connect(services.clone()).await;
    send(&mut decision_client, list_pending_decisions()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut task_client = connect(services).await;
    send(&mut task_client, list_projects()).await;
    let reply = reply_within_bound(
        &mut task_client,
        "TaskCore ListProjects was not answered within 1s: it is stalled behind the planner call",
    )
    .await;
    assert!(matches!(
        reply.payload,
        Some(control_response::Payload::TaskCore(_))
    ));
}

/// While a planning trigger is inside the planner call, a human-decision
/// list on another connection must be answered promptly.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn human_decision_list_is_not_stalled_behind_planner_call() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data/state.sqlite3");
    let config = DaemonConfig::with_execution(&db);
    {
        let business = open_business_service(&config).unwrap();
        seed_planning_task(business.as_ref().unwrap()).await;
    }
    let services = services(&db, &config, None, slow_planner(dir.path()));

    let mut planning_client = connect(services.clone()).await;
    send(&mut planning_client, trigger_planning("T-PLAN")).await;
    tokio::time::sleep(REACH_PROVIDER).await;

    let mut decision_client = connect(services).await;
    send(&mut decision_client, list_pending_decisions()).await;
    let reply = reply_within_bound(
        &mut decision_client,
        "HumanDecision list was not answered within 1s: it is stalled behind the planner call",
    )
    .await;
    assert!(matches!(
        reply.payload,
        Some(control_response::Payload::HumanDecisionCore(_))
    ));
}

/// A `VerificationSucceeded` lifecycle request derives the policy
/// fingerprint, which probes `claude --version`. A slow probe must not run
/// under the business mutex and stall an unrelated task request.
#[tokio::test]
async fn task_request_is_not_stalled_behind_verification_policy_probe() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data/state.sqlite3");
    let config = DaemonConfig::with_execution(&db);
    let business = open_business_service(&config).unwrap();
    {
        let handle = business.as_ref().unwrap();
        let mut tasks = handle.lock().await;
        let project = task_domain::ProjectId::new("P-1").unwrap();
        tasks
            .create_project(&task_domain::Project::new(project.clone(), "p").unwrap())
            .unwrap();
        tasks
            .create_task(
                &task_domain::Task::draft(
                    task_domain::TaskId::new("T-1").unwrap(),
                    project,
                    "objective",
                )
                .unwrap(),
            )
            .unwrap();
    }
    // First run after an upgrade, keychain prompt, network-mounted PATH.
    let provider = executable_script(
        dir.path(),
        "slow-claude.sh",
        &format!("#!/bin/sh\n/bin/sleep {PROVIDER_SECONDS}\n"),
    );
    let services = services(&db, &config, business, provider);

    let mut lifecycle_client = connect(services.clone()).await;
    send(
        &mut lifecycle_client,
        control_request::Payload::TaskCore(TaskCoreRequest {
            payload: Some(task_core_request::Payload::Lifecycle(LifecycleRequest {
                task_id: "T-1".into(),
                op: TaskLifecycleOp::VerificationSucceeded as i32,
                reason: "ok".into(),
            })),
        }),
    )
    .await;
    tokio::time::sleep(REACH_PROVIDER).await;

    let mut list_client = connect(services).await;
    send(&mut list_client, list_projects()).await;
    let reply = reply_within_bound(
        &mut list_client,
        "ListProjects was not answered within 1s: it is stalled behind the provider --version probe",
    )
    .await;
    assert!(matches!(
        reply.payload,
        Some(control_response::Payload::TaskCore(_))
    ));
}

/// Planner calls no longer serialize behind a shared mutex, so a second
/// trigger for a plan branch whose planner call is still in flight is
/// refused at once instead of starting a duplicate (paid) provider call.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn second_trigger_for_a_branch_in_flight_is_refused_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data/state.sqlite3");
    let config = DaemonConfig::with_execution(&db);
    {
        let business = open_business_service(&config).unwrap();
        seed_planning_task(business.as_ref().unwrap()).await;
    }
    let services = services(&db, &config, None, slow_planner(dir.path()));

    let mut first = connect(services.clone()).await;
    send(&mut first, trigger_planning("T-PLAN")).await;
    tokio::time::sleep(REACH_PROVIDER).await;

    let mut second = connect(services).await;
    send(&mut second, trigger_planning("T-PLAN")).await;
    let reply = reply_within_bound(
        &mut second,
        "a duplicate trigger was not refused within 1s while the branch's planner call is in flight",
    )
    .await;
    let Some(control_response::Payload::PlanningCore(planning)) = reply.payload else {
        panic!("expected a planning response");
    };
    let Some(planning_core_response::Payload::Error(refusal)) = planning.payload else {
        panic!("expected a refusal, got {planning:?}");
    };
    assert_eq!(refusal.code, BusinessErrorCode::Conflict as i32);
}

/// Applying a continuation runs without the shared human-decision handle (it
/// opens its own service over the database), and still reports a missing
/// decision as a typed not-found error.
#[tokio::test]
async fn apply_continuation_for_an_unknown_decision_reports_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data/state.sqlite3");
    let config = DaemonConfig::with_execution(&db);
    // Creates the data directory and the schema, as daemon startup does.
    drop(open_business_service(&config).unwrap());
    let services = services(&db, &config, None, dir.path().join("unused-claude"));

    let mut client = connect(services).await;
    send(
        &mut client,
        control_request::Payload::PlanningCore(PlanningCoreRequest {
            payload: Some(planning_core_request::Payload::ApplyHumanContinuation(
                ApplyHumanContinuationRequest {
                    request_id: "HDR-missing".into(),
                    context: None,
                },
            )),
        }),
    )
    .await;
    let reply = reply_within_bound(&mut client, "apply continuation was not answered").await;
    let Some(control_response::Payload::PlanningCore(planning)) = reply.payload else {
        panic!("expected a planning response");
    };
    let Some(planning_core_response::Payload::Error(refusal)) = planning.payload else {
        panic!("expected an error, got {planning:?}");
    };
    assert_eq!(refusal.code, BusinessErrorCode::NotFound as i32);
}
