//! Regression test: cancel and the daemon-shutdown join reach the advisory
//! verification stage. After the provider has succeeded and the stage is
//! running a (slow) derived command, `cancel` (which answers
//! LIVE_SIGNALLED) followed by `join_background_runs` must return promptly
//! instead of waiting out the command (DEFAULT_VERIFICATION_TIMEOUT_SECS =
//! 600 s per command).
//!
//! Setup: the fixture provider succeeds at once and writes `go.mod`, so the
//! advisory stage derives `gofmt -l .` (V3 / Go). A stand-in `gofmt` first
//! on PATH records that it started, then keeps running. The test mutates
//! PATH, so it must stay the only test in this binary.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agentd::execution::{dispatch_execution, ExecutionComposition};
use ipc_contracts::proto::{
    execution_core_request, execution_core_response, CancelExecutionRequest, ExecutionCoreRequest,
    RunExecutionRequest,
};

/// How long the stand-in verification command runs.
const COMMAND_SECONDS: u64 = 20;
/// Bound the shutdown join must meet once cancel was signalled.
const JOIN_BOUND: Duration = Duration::from_secs(6);

const PROVIDER_BODY: &str = r#"[ "$1" = "--version" ] && { echo fixture; exit 0; }; echo 'module fixture' > go.mod; printf '{"type":"result","subtype":"success","is_error":false,"result":"finished","session_id":"ffffffff-ffff-ffff-ffff-ffffffffffff"}'; exit 0
"#;

fn write_script(path: &Path, body: &str) {
    let mut file = std::fs::File::create(path).expect("script file");
    file.write_all(b"#!/bin/sh\n").expect("shebang");
    file.write_all(body.as_bytes()).expect("script body");
    drop(file);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn git(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("fixture git");
    assert!(output.status.success(), "git {args:?} failed");
}

/// Publishes an accepted plan whose only child is `task`; acceptance
/// materializes it as a new READY Task under `<task>-PARENT` (TASK-0087).
fn seed_accepted_plan(db: &Path, task: &str) {
    let mut planning = app_services::PlanningService::open(db, app_services::SystemClock)
        .expect("open planning service");
    let scope = plan_domain::ScopeBound::new(vec!["repo:src".to_owned()]).unwrap();
    let branch = plan_domain::PlanBranchId::new(format!("fixture-plan-{task}")).unwrap();
    let planner =
        fake_planner::FakePlanner::for_single_leaf(plan_domain::PlanNodeId::new(task).unwrap());
    let request = plan_domain::DecompositionRequest {
        parent_task_ref: fixture_parent(task),
        base_plan_revision: 0,
        acceptance_criteria_refs: vec![],
        scope_bound: scope.clone(),
        evidence_refs: vec![plan_domain::EvidenceRef::new(format!("fixture-plan:{task}")).unwrap()],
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
        parent_task_ref: fixture_parent(task),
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

fn fixture_parent(task: &str) -> String {
    format!("{task}-PARENT")
}

#[test]
fn cancel_and_shutdown_join_reach_the_advisory_verification_stage() {
    let root = PathBuf::from("/tmp").join(format!("agentd-advisory-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data")).unwrap();
    let db = root.join("data").join("state.sqlite3");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let provider = root.join("claude-fixture.sh");
    write_script(&provider, PROVIDER_BODY);
    // Stand-in toolchain command the advisory stage resolves through PATH.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // The seatbelt profile allows exec of the command itself and its
    // interpreter only, so the stand-in stays inside the shell: it records
    // that it started in its own workspace, then spins on a builtin loop.
    write_script(
        &bin.join("gofmt"),
        &format!(": > gofmt-started\nwhile [ \"$SECONDS\" -lt {COMMAND_SECONDS} ]; do :; done\n"),
    );
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![bin];
    dirs.extend(std::env::split_paths(&path));
    // Single test in this binary: no other thread reads the environment yet.
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());

    // Seed one READY task through an accepted plan.
    {
        let mut tasks =
            app_services::TaskService::open(&db, app_services::SystemClock).expect("open");
        let project_id = task_domain::ProjectId::new("P-1").unwrap();
        tasks
            .create_project(&task_domain::Project::new(project_id.clone(), "project").unwrap())
            .unwrap();
        let parent = task_domain::TaskId::new(fixture_parent("T-1")).unwrap();
        tasks
            .create_task(
                &task_domain::Task::draft(parent.clone(), project_id, "objective").unwrap(),
            )
            .unwrap();
        tasks.mark_ready(&parent).unwrap();
    }
    seed_accepted_plan(&db, "T-1");

    let composition = ExecutionComposition::new(db.clone(), Some(provider));
    let (response, job) = dispatch_execution(
        &composition,
        ExecutionCoreRequest {
            payload: Some(execution_core_request::Payload::Run(RunExecutionRequest {
                task_id: "T-1".to_owned(),
                execution_id: "E-1".to_owned(),
                attempt_id: "A-1".to_owned(),
                repository_ref: "repo-local:T-1".to_owned(),
                repository_path: repo.to_string_lossy().into_owned(),
                base_revision: "HEAD".to_owned(),
            })),
        },
    );
    assert!(
        matches!(
            response.payload,
            Some(execution_core_response::Payload::Run(_))
        ),
        "run was not accepted: {response:?}"
    );
    composition
        .spawn_background(job.expect("accepted run yields a job"))
        .unwrap();

    // Wait until the provider has succeeded and the advisory command runs.
    let deadline = Instant::now() + Duration::from_secs(20);
    let started = || {
        std::fs::read_dir(root.join("data/workspaces"))
            .map(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.path().join("gofmt-started").exists())
            })
            .unwrap_or(false)
    };
    while !started() {
        assert!(
            Instant::now() < deadline,
            "advisory verification command never started (setup)"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Operator cancel: the registry still holds the run, so it is signalled.
    let (cancelled, _) = dispatch_execution(
        &composition,
        ExecutionCoreRequest {
            payload: Some(execution_core_request::Payload::Cancel(
                CancelExecutionRequest {
                    execution_id: "E-1".to_owned(),
                },
            )),
        },
    );
    let Some(execution_core_response::Payload::Cancel(cancelled)) = cancelled.payload else {
        panic!("cancel failed: {cancelled:?}");
    };
    assert_eq!(cancelled.run_state, "LIVE_SIGNALLED");

    // Daemon-shutdown join: bounded once the run was cancelled.
    let (done_tx, done_rx) = mpsc::channel();
    let joiner = composition.clone();
    std::thread::spawn(move || {
        joiner.join_background_runs();
        let _ = done_tx.send(());
    });
    let joined = done_rx.recv_timeout(JOIN_BOUND);
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        joined.is_ok(),
        "cancelled run still not concluded after {JOIN_BOUND:?}: the advisory verification \
         stage ignores cancel and join_background_runs waits for the {COMMAND_SECONDS}s command"
    );
}
