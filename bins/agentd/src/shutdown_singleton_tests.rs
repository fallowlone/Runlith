//! Regression tests: after an IPC `Shutdown` is acknowledged, the endpoint
//! (and the data-directory lock) keep refusing a second `agentd` until the
//! first daemon has finished winding down, so two daemons never reconcile
//! and conclude runs on the same database at once.
//!
//! The provider fixture ignores SIGTERM, so the first daemon's wind-down
//! lasts the runner's 2 s TERM grace before SIGKILL.

use super::unix_daemon::{run_on_endpoint_with, OsPeerSource};
use super::*;
use bytes::Bytes;
use ipc_contracts::proto::{
    control_request, control_response, execution_core_request, execution_core_response,
    ControlRequest, ControlResponse, ExecutionCoreRequest, RunExecutionRequest, ShutdownRequest,
};
use ipc_control::{ClientConfig, ClientSession};
use ipc_transport::platform::unix::connect as transport_connect;
use prost::Message;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn fixture_git(repo: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=fixture"])
            .args(["-c", "user.email=fixture@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(&args)
            .current_dir(repo)
            .stdin(std::process::Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("fixture git");
        assert!(output.status.success(), "git {args:?} failed");
    }
}

fn fixture_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("fixture file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn seed_ready_task(db: &Path, project: &str, task: &str) {
    let mut tasks =
        app_services::TaskService::open(db, app_services::SystemClock).expect("open tasks");
    let project_id = task_domain::ProjectId::new(project).unwrap();
    tasks
        .create_project(
            &task_domain::Project::new(project_id.clone(), format!("project {project}")).unwrap(),
        )
        .unwrap();
    let parent_id = task_domain::TaskId::new(format!("{task}-PARENT")).unwrap();
    tasks
        .create_task(
            &task_domain::Task::draft(parent_id.clone(), project_id, format!("objective {task}"))
                .unwrap(),
        )
        .unwrap();
    tasks.mark_ready(&parent_id).unwrap();
    let mut planning =
        app_services::PlanningService::open(db, app_services::SystemClock).expect("open planning");
    let scope = plan_domain::ScopeBound::new(vec!["repo:src".to_owned()]).unwrap();
    let evidence = plan_domain::EvidenceRef::new(format!("fixture-plan:{task}")).unwrap();
    let branch = plan_domain::PlanBranchId::new(format!("fixture-plan-{task}")).unwrap();
    let planner =
        fake_planner::FakePlanner::for_single_leaf(plan_domain::PlanNodeId::new(task).unwrap());
    let request = plan_domain::DecompositionRequest {
        parent_task_ref: format!("{task}-PARENT"),
        base_plan_revision: 0,
        acceptance_criteria_refs: vec![],
        scope_bound: scope.clone(),
        evidence_refs: vec![evidence],
        resolved_evidence: Vec::new(),
        depth_remaining: plan_domain::MAX_DECOMPOSITION_DEPTH,
        baseline_risk: plan_domain::RiskClass::Low,
        budget_remaining: plan_domain::PlanningBudget {
            calls_remaining: plan_domain::MAX_PLANNER_CALLS_PER_EVENT_PER_BRANCH,
            input_tokens_remaining: plan_domain::MAX_PLANNER_CUMULATIVE_INPUT_TOKENS,
        },
    };
    let policy = app_services::PlanningPolicyContext {
        scope_bound: scope,
        baseline_risk: plan_domain::RiskClass::Low,
        affected_parent_criteria: vec![],
        parent_task_ref: format!("{task}-PARENT"),
        canonical_task_authority: false,
        lineage_fingerprints: vec![],
        risk_grant: None,
        risk_decision_id: None,
        policy_fingerprint: format!("policy:fixture:{task}"),
    };
    let outcome = planning
        .propose_decomposition(&planner, &branch, request, &policy)
        .expect("seed accepted plan");
    assert!(matches!(
        outcome,
        app_services::PlanningProposalOutcome::Accepted(_)
    ));
}

fn wait_for_attempt(db: &Path, execution_id: &agent_runtime::ExecutionId) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let store = storage_sqlite::SqliteStore::open(db).expect("open test db");
        if let Ok(Some(execution)) = store.get_execution(execution_id) {
            if !execution.attempts().is_empty() {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "provider run never went in flight"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

async fn open_session(
    endpoint: &UnixEndpoint,
    config: ClientConfig,
) -> Option<FramedTransport<UnixStream>> {
    let stream = transport_connect(endpoint).await.ok()?;
    let mut session = ClientSession::new(FramedTransport::new(stream), config);
    session.perform_handshake().await.ok()?;
    Some(session.into_inner())
}

#[tokio::test]
async fn second_daemon_is_refused_while_the_first_winds_down_after_shutdown() {
    let root =
        PathBuf::from("/tmp").join(format!("agentd-shutdown-singleton-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).expect("sandbox root");
    let runtime_dir = root.join("run");
    let endpoint = UnixEndpoint {
        socket_path: runtime_dir.join(ipc_transport::platform::unix::SOCKET_FILE_NAME),
        runtime_dir,
    };
    let db_parent = root.join("db");
    std::fs::create_dir_all(&db_parent).unwrap();
    std::fs::set_permissions(&db_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    let db = db_parent.join("state.sqlite3");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    fixture_git(&repo);
    // Provider ignores SIGTERM, so wind-down lasts the 2 s TERM grace
    // (runner::terminate_process_tree) before SIGKILL.
    let fixture = fixture_script(
        &root,
        "slow-provider.sh",
        "trap '' TERM\nwhile :; do :; done\n",
    );
    seed_ready_task(&db, "P-SINGLETON", "T-SINGLETON");

    let config = DaemonConfig::with_execution(db.clone())
        .with_provider_executable(fixture.clone())
        .with_test_user_presence(|_| Ok(()));
    let first = {
        let endpoint = endpoint.clone();
        tokio::spawn(async move { run_on_endpoint_with(&endpoint, config, OsPeerSource).await })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut run_client = loop {
        if let Some(client) = open_session(
            &endpoint,
            ClientConfig::execution_default(ipc_control::CLIENT_KIND_AGENTCTL),
        )
        .await
        {
            break client;
        }
        assert!(tokio::time::Instant::now() < deadline, "daemon never ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    run_client
        .write_frame(Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::ExecutionCore(
                    ExecutionCoreRequest {
                        payload: Some(execution_core_request::Payload::Run(RunExecutionRequest {
                            task_id: "T-SINGLETON".to_owned(),
                            execution_id: "E-SINGLETON".to_owned(),
                            attempt_id: "A-SINGLETON".to_owned(),
                            repository_ref: "repo-local:singleton".to_owned(),
                            repository_path: repo.to_string_lossy().into_owned(),
                            base_revision: "HEAD".to_owned(),
                        })),
                    },
                )),
            }
            .encode_to_vec(),
        ))
        .await
        .expect("write run");
    let reply = run_client.read_frame().await.expect("run reply");
    let response = ControlResponse::decode(&reply[..]).expect("decode");
    assert!(
        matches!(
            response.payload,
            Some(control_response::Payload::ExecutionCore(ref body))
                if matches!(body.payload, Some(execution_core_response::Payload::Run(_)))
        ),
        "expected run reply, got {response:?}"
    );
    drop(run_client);
    wait_for_attempt(
        &db,
        &agent_runtime::ExecutionId::new("E-SINGLETON".to_owned()).unwrap(),
    );

    // Stop request and read the ack.
    let mut admin = open_session(
        &endpoint,
        ClientConfig::new(ipc_control::CLIENT_KIND_AGENTCTL),
    )
    .await
    .expect("admin session");
    admin
        .write_frame(Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::Shutdown(ShutdownRequest {})),
            }
            .encode_to_vec(),
        ))
        .await
        .expect("write stop request");
    let ack = admin.read_frame().await.expect("ack");
    assert!(matches!(
        ControlResponse::decode(&ack[..]).unwrap().payload,
        Some(control_response::Payload::Shutdown(_))
    ));
    drop(admin);

    // Wait until the listener is gone (acceptor aborted): the first daemon
    // is now winding down, blocked in join_background_runs for the 2 s grace.
    let listener_gone = tokio::time::Instant::now() + Duration::from_millis(1500);
    while transport_connect(&endpoint).await.is_ok() {
        assert!(
            tokio::time::Instant::now() < listener_gone,
            "listener never closed after the stop request"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !first.is_finished(),
        "first daemon must still be winding down for this scenario"
    );

    // A second daemon (what agentctl spawns after ECONNREFUSED).
    let second_config = DaemonConfig::with_execution(db.clone())
        .with_provider_executable(fixture)
        .with_test_user_presence(|_| Ok(()));
    let second = {
        let endpoint = endpoint.clone();
        tokio::spawn(
            async move { run_on_endpoint_with(&endpoint, second_config, OsPeerSource).await },
        )
    };
    let verdict = tokio::time::timeout(Duration::from_millis(800), async {
        while !second.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let second_started_serving = verdict.is_err();
    let second_result = if second_started_serving {
        second.abort();
        None
    } else {
        Some(second.await.expect("second joins"))
    };

    let first_finished_during_check = first.is_finished();
    let first_outcome = tokio::time::timeout(Duration::from_secs(15), first)
        .await
        .expect("first daemon finishes wind-down")
        .expect("first joins");
    let _ = std::fs::remove_dir_all(&root);
    drop(first_outcome);

    assert!(
        matches!(second_result, Some(Err(DaemonError::AlreadyRunning))),
        "a second daemon must be refused with AlreadyRunning while the first is still winding \
         down (first_finished={first_finished_during_check}); got serving={second_started_serving}, \
         result={second_result:?}"
    );
}
