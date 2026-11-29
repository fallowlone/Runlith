use agentd::human_decision::dispatch;
use app_services::{FixedClock, HumanDecisionService};
use ipc_contracts::proto::{
    human_decision_core_request::Payload as Request,
    human_decision_core_response::Payload as Response, GetHumanDecisionRequest,
    HumanContinuationDecision, HumanDecisionCoreRequest, ListHumanDecisionsRequest,
};
use plan_domain::{
    planning_evidence_key, EvidenceRef, HumanContinuation, HumanDecisionReason, PlanBranchId,
    PlanningInputSnapshot, RiskClass, ScopeBound,
};
use prost::Message;
use storage_sqlite::{NewHumanDecisionRequest, PlanningRunState, SqliteStore};
use task_domain::{Project, ProjectId, Task, TaskId};

const NOW: u64 = 1_800_000_000_000;

fn seed(
    store: &mut SqliteStore,
    number: usize,
    depth: usize,
) -> plan_domain::HumanDecisionRequestId {
    let project = ProjectId::new(format!("proj-takeover-read-{number}")).unwrap();
    store
        .create_project(
            &Project::new(project.clone(), "takeover compatibility".to_owned()).unwrap(),
        )
        .unwrap();
    let mut task = Task::draft(
        TaskId::new(format!("task-takeover-read-{number}")).unwrap(),
        project,
        "ship the widget".to_owned(),
    )
    .unwrap();
    task.mark_ready().unwrap();
    task.claim().unwrap();
    task.start().unwrap();
    store.create_task(&task).unwrap();
    let task_id = task.id().clone();

    let branch = PlanBranchId::new(format!("branch-takeover-read-{number}")).unwrap();
    let gate_evidence = vec![EvidenceRef::new("takeover-gate-audit").unwrap()];
    let scope = || ScopeBound::new(vec![format!("repo:{}src", "module/".repeat(depth))]).unwrap();
    let snapshot = PlanningInputSnapshot::new(
        branch.clone(),
        task_id.as_str().to_owned(),
        0,
        scope(),
        RiskClass::Low,
        vec![],
        gate_evidence.clone(),
        vec![],
        None,
        "policy:audit-chunk-17-3".to_owned(),
    )
    .unwrap();
    let run = store
        .start_human_gate_planning_run(&snapshot, &planning_evidence_key(&gate_evidence), NOW)
        .unwrap();
    let hdr = store
        .publish_planning_input_and_create_human_decision(
            &run,
            &snapshot,
            NewHumanDecisionRequest {
                task_id: task_id.clone(),
                plan_branch_id: branch,
                reason: HumanDecisionReason::PlannerBlocked,
                risk: RiskClass::Low,
                affected_scope: scope(),
                options: vec![
                    HumanContinuation::Replan,
                    HumanContinuation::Abort,
                    HumanContinuation::Takeover,
                ],
                recommendation: Some(HumanContinuation::Takeover),
                evidence: gate_evidence,
                proposal_hash: None,
                approved_proposal: None,
                plan_head: 0,
                planning_input_snapshot_id: snapshot.id.clone(),
                planning_input_fingerprint: snapshot.input_fingerprint.clone(),
                policy_fingerprint: "policy:audit-chunk-17-3".to_owned(),
                expires_at_ms: Some(NOW + 3_600_000),
            },
            NOW,
        )
        .unwrap();
    store
        .finish_planning_run(
            &run.id,
            run.generation,
            PlanningRunState::Succeeded,
            NOW + 20,
        )
        .unwrap();
    hdr.id
}

#[test]
fn decision_pages_cover_a_queue_larger_than_an_ipc_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SqliteStore::open(dir.path().join("state.sqlite3")).unwrap();
    let expected: Vec<_> = (0..70)
        .map(|number| seed(&mut store, number, 3200).as_str().to_owned())
        .collect();
    let mut service = HumanDecisionService::attach(store, FixedClock(NOW + 40));
    let mut list = |after_seq| {
        dispatch(
            &mut service,
            None,
            HumanDecisionCoreRequest {
                payload: Some(Request::ListPending(ListHumanDecisionsRequest {
                    after_seq,
                })),
            },
            8,
        )
    };
    assert!(matches!(list(None).payload, Some(Response::Error(_))));
    let mut after = 0;
    let mut ids = Vec::new();
    loop {
        let reply = list(Some(after));
        assert!(reply.encoded_len() + 128 <= ipc_transport::MAX_FRAME_BYTES);
        let Some(Response::ListPending(page)) = reply.payload else {
            panic!("expected a bounded pending decision page");
        };
        ids.extend(
            page.decisions
                .into_iter()
                .map(|decision| decision.request_id),
        );
        match page.next_after_seq {
            Some(next) => {
                assert!(next > after);
                after = next;
            }
            None => break,
        }
    }
    assert_eq!(ids, expected);
    assert!(after > 0 && after < 64);
}

#[test]
fn takeover_continuations_are_only_advertised_to_compatible_clients() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SqliteStore::open(dir.path().join("state.sqlite3")).unwrap();
    let id = seed(&mut store, 0, 0);
    let mut service = HumanDecisionService::attach(store, FixedClock(NOW + 40));
    let takeover = HumanContinuationDecision::Takeover as i32;
    let common = [
        HumanContinuationDecision::Replan as i32,
        HumanContinuationDecision::Abort as i32,
    ];

    for (version, supported) in [(7, false), (8, true)] {
        for request in [
            Request::ListPending(ListHumanDecisionsRequest::default()),
            Request::Get(GetHumanDecisionRequest {
                request_id: id.as_str().to_owned(),
            }),
        ] {
            let response = dispatch(
                &mut service,
                None,
                HumanDecisionCoreRequest {
                    payload: Some(request),
                },
                version,
            );
            let decision = match response.payload {
                Some(Response::ListPending(list)) => {
                    assert_eq!(list.decisions.len(), 1);
                    list.decisions.into_iter().next().unwrap()
                }
                Some(Response::Get(get)) => get.decision.unwrap(),
                other => panic!("expected one human decision, got {other:?}"),
            };
            assert_eq!(decision.options.contains(&takeover), supported);
            assert!(common
                .iter()
                .all(|option| decision.options.contains(option)));
            assert_eq!(decision.recommendation, supported.then_some(takeover));
        }
    }

    service
        .decide(&id, HumanContinuation::Takeover, "reviewer")
        .unwrap();
    for (version, supported) in [(7, false), (8, true)] {
        let response = dispatch(
            &mut service,
            None,
            HumanDecisionCoreRequest {
                payload: Some(Request::Get(GetHumanDecisionRequest {
                    request_id: id.as_str().to_owned(),
                })),
            },
            version,
        );
        let Some(Response::Get(get)) = response.payload else {
            panic!("expected a resolved human decision");
        };
        assert_eq!(
            get.decision.unwrap().selected,
            supported.then_some(takeover)
        );
    }
}
