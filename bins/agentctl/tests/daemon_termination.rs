//! A daemon that stops must not leave provider process groups running
//! unsupervised (audit R099, R029, dyn:fault-injection#2).
//!
//! Provider children run in their own process groups, so the daemon's death
//! does not take them along, and their deadline and cancel flag live only in
//! the daemon. Two stops are covered:
//!
//! - SIGTERM (`kill <agentd>`, a service-manager stop) must wind down: cancel
//!   and reap the in-flight provider run before the daemon exits.
//! - SIGKILL cannot be handled, so the provider group must be killed by its
//!   out-of-process orphan guard instead.
//!
//! The daemon is the `confirmed-daemon-fixture` example of agentctl: the same
//! `agentd::run` composition as the shipped binary, with the OS presence prompt
//! replaced by a test confirmation. Build it first:
//! `cargo build --locked -p agentctl --example confirmed-daemon-fixture`.
//! No network, no real provider; state and socket live in a private sandbox.

#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ipc_contracts::proto::{
    control_request, control_response, execution_core_request, execution_core_response,
    ControlRequest, ControlResponse, ExecutionCoreRequest, RunExecutionRequest,
};
use ipc_control::{ClientConfig, ClientSession};
use ipc_transport::platform::unix::{connect, UnixEndpoint};
use ipc_transport::FramedTransport;
use prost::Message;

struct Sandbox {
    root: PathBuf,
    daemon: Option<Child>,
    provider_pid: Option<u32>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // Only processes this test started: the daemon child, and the provider
        // process group it spawned (known pid, own group).
        if let Some(pid) = self.provider_pid {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .stderr(Stdio::null())
                .status();
        }
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=fixture"])
        .args(["-c", "user.email=fixture@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("fixture git");
    assert!(output.status.success(), "git {args:?} failed");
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

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

async fn start_run(endpoint: &UnixEndpoint, repo: &Path) {
    let stream = connect(endpoint).await.expect("connect");
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::execution_default(ipc_control::CLIENT_KIND_AGENTCTL),
    );
    session.perform_handshake().await.expect("handshake");
    let mut transport = session.into_inner();
    transport
        .write_frame(Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::ExecutionCore(
                    ExecutionCoreRequest {
                        payload: Some(execution_core_request::Payload::Run(RunExecutionRequest {
                            task_id: "T-TERM".to_owned(),
                            execution_id: "E-TERM".to_owned(),
                            attempt_id: "A-TERM".to_owned(),
                            repository_ref: "repo-local:term".to_owned(),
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
    let reply = transport.read_frame().await.expect("run reply");
    let response = ControlResponse::decode(&reply[..]).expect("decode");
    assert!(
        matches!(
            response.payload,
            Some(control_response::Payload::ExecutionCore(ref body))
                if matches!(body.payload, Some(execution_core_response::Payload::Run(_)))
        ),
        "expected run reply, got {response:?}"
    );
}

async fn provider_group_is_gone_after_daemon_receives(signal: &str) {
    let root = PathBuf::from("/tmp").join(format!("add-daemon-{signal}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).expect("sandbox root");
    let mut sandbox = Sandbox {
        root: root.clone(),
        daemon: None,
        provider_pid: None,
    };

    // Install the confirmed daemon (same composition as agentd) privately.
    let mut profile = std::env::current_exe().expect("test executable");
    profile.pop();
    profile.pop();
    let source = profile.join("examples/confirmed-daemon-fixture");
    assert!(
        source.is_file(),
        "build it first: cargo build --locked -p agentctl --example confirmed-daemon-fixture \
         ({source:?})"
    );
    let installed = root.join("installed");
    std::fs::create_dir(&installed).unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let daemon_exe = installed.join("agentd");
    std::fs::copy(&source, &daemon_exe).expect("install daemon");
    std::fs::File::create(installed.join(".confirmed-test-daemon")).unwrap();

    std::fs::create_dir(root.join("run")).unwrap();
    std::fs::create_dir(root.join("data")).unwrap();
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    // Fixture provider named `claude`: runs "forever" (its pid is its process
    // group id, the daemon starts it with process_group(0)).
    let bindir = root.join("bin");
    std::fs::create_dir(&bindir).unwrap();
    let claude = bindir.join("claude");
    let mut file = std::fs::File::create(&claude).unwrap();
    write!(
        file,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo fixture; exit 0; fi\n\
         while :; do sleep 1; done\n"
    )
    .unwrap();
    drop(file);
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!(
        "{}:{}",
        bindir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let daemon = Command::new(&daemon_exe)
        .env("AI_ENGINEERING_OS_RUNTIME_DIR", root.join("run"))
        .env("AI_ENGINEERING_OS_DATA_DIR", root.join("data"))
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(root.join("daemon.log")).expect("daemon log"))
        .spawn()
        .expect("spawn daemon");
    let daemon_pid = daemon.id();
    sandbox.daemon = Some(daemon);

    let runtime_dir = root.join("run/ai-engineering-os");
    let endpoint = UnixEndpoint {
        socket_path: runtime_dir.join("agentd.sock"),
        runtime_dir,
    };
    let db = root.join("data/ai-engineering-os/state.sqlite3");
    wait_until(
        "daemon socket and database",
        Duration::from_secs(20),
        || endpoint.socket_path.exists() && db.exists(),
    );
    seed_ready_task(&db, "P-TERM", "T-TERM");
    start_run(&endpoint, &repo).await;

    // The confined provider cannot write outside its workspace, so find it by
    // its unique command line (the sandbox path is private to this test).
    let needle = format!("{}/bin/claude -p", root.display());
    let mut provider_pid = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while provider_pid.is_none() {
        assert!(
            Instant::now() < deadline,
            "provider never started; daemon log: {}",
            std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
        );
        provider_pid = Command::new("pgrep")
            .args(["-f", &needle])
            .output()
            .ok()
            .and_then(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .and_then(|line| line.trim().parse::<u32>().ok())
            });
        std::thread::sleep(Duration::from_millis(50));
    }
    let provider_pid = provider_pid.unwrap();
    sandbox.provider_pid = Some(provider_pid);
    assert!(process_alive(provider_pid), "provider must be running");

    // `kill <agentd>` / service-manager stop.
    let status = Command::new("kill")
        .args([format!("-{signal}"), daemon_pid.to_string()])
        .status()
        .expect("kill");
    assert!(status.success(), "kill -{signal} daemon");
    let daemon = sandbox.daemon.as_mut().unwrap();
    let mut exit = None;
    wait_until(
        "daemon to exit after the signal",
        Duration::from_secs(20),
        || {
            exit = daemon.try_wait().expect("try_wait");
            exit.is_some()
        },
    );
    if signal == "TERM" {
        // Orderly stop, not death by signal: the wind-down ran to completion.
        let exit = exit.expect("daemon exited");
        assert!(
            exit.success(),
            "daemon must exit cleanly after SIGTERM, got {exit:?}; daemon log: {}",
            std::fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
        );
    }

    // SIGTERM: the daemon winds down, cancelling and reaping the provider run
    // within the TERM grace. SIGKILL: the orphan guard kills the group.
    // Either way the group must be gone; give it generous time.
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(provider_pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !process_alive(provider_pid),
        "provider process group (pid {provider_pid}) is still running 10 s after its daemon \
         received SIG{signal}: it is orphaned, with no deadline, cancel flag or tracker"
    );
}

#[tokio::test]
async fn provider_group_is_reaped_when_the_daemon_receives_sigterm() {
    provider_group_is_gone_after_daemon_receives("TERM").await;
}

#[tokio::test]
async fn provider_group_is_killed_when_the_daemon_is_sigkilled() {
    provider_group_is_gone_after_daemon_receives("KILL").await;
}
