use super::*;

#[test]
fn source_only_cycle_discovers_package_and_executes_in_package_directory() {
    for (directory, source, manifest, lock, program) in [
        (
            "",
            "index.js",
            "package.json",
            Some("package-lock.json"),
            "npm",
        ),
        (
            "apps/web",
            "src/index.ts",
            "package.json",
            Some("package-lock.json"),
            "npm",
        ),
        ("libs/core", "src/lib.rs", "Cargo.toml", None, "cargo"),
    ] {
        let env = TestEnv::new("source-only");
        let package = env.repo.join(directory);
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(package.join(manifest), "fixture metadata only").unwrap();
        std::fs::write(package.join(source), "original source").unwrap();
        if let Some(lock) = lock {
            std::fs::write(package.join(lock), "fixture lock").unwrap();
        }
        git(&env.repo, &["add", "."]);
        git(&env.repo, &["commit", "-qm", "package baseline"]);
        let script = env.script("check-cwd.sh", &format!(
            "#!/bin/sh\ntest -f {manifest} || exit 11\ntest -f {source} || exit 12\ntest \"$1\" = test || exit 13\n"
        ));
        let mut runner = env.runner(Arc::new(move |actual| {
            assert_eq!(actual, program);
            Ok(script.clone())
        }));
        let mut orchestration = env.orchestration();
        let task = seed_ready(orchestration.tasks_mut(), "P-1", "T-1");
        let outcome = orchestration
            .schedule_in_workspace(
                &mut env.workspace_service(),
                &task,
                ids("E-1", "A-1"),
                workspace_request(&env, &ExecutionId::new("E-1").unwrap()),
                |_, lease| {
                    let candidate = Path::new(lease.worktree_ref()).join(directory).join(source);
                    std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
                    std::fs::write(candidate, "source change").unwrap();
                    StubExecutor
                },
                &FakeEvaluator::new(EvaluatorMode::AlwaysVerified),
                None,
                Some(verification_request(&mut runner)),
            )
            .unwrap();
        assert!(
            matches!(
                outcome,
                OrchestrationOutcome::ExecutionSucceededAndVerified {
                    advisory: Some(AdvisoryVerification::Completed {
                        commands_executed: 1
                    }),
                    ..
                }
            ),
            "{directory}: {outcome:?}"
        );
        assert_eq!(env.effect_count(), 1);
    }
}

#[test]
fn source_only_cycle_without_manager_reports_unresolved() {
    let env = TestEnv::new("unresolved-source");
    std::fs::write(env.repo.join("package.json"), "fixture metadata only").unwrap();
    std::fs::write(env.repo.join("index.ts"), "original source").unwrap();
    git(&env.repo, &["add", "."]);
    git(&env.repo, &["commit", "-qm", "package without manager"]);
    let mut runner = env.runner(Arc::new(|_| panic!("unresolved manager must not launch")));
    let mut orchestration = env.orchestration();
    let task = seed_ready(orchestration.tasks_mut(), "P-1", "T-1");
    let outcome = orchestration
        .schedule_in_workspace(
            &mut env.workspace_service(),
            &task,
            ids("E-1", "A-1"),
            workspace_request(&env, &ExecutionId::new("E-1").unwrap()),
            |_, lease| {
                std::fs::write(
                    Path::new(lease.worktree_ref()).join("index.ts"),
                    "source change",
                )
                .unwrap();
                StubExecutor
            },
            &FakeEvaluator::new(EvaluatorMode::AlwaysVerified),
            None,
            Some(verification_request(&mut runner)),
        )
        .unwrap();
    assert!(
        matches!(outcome, OrchestrationOutcome::ExecutionSucceededAndVerified {
        advisory: Some(AdvisoryVerification::Failed { ref reason }), ..
    } if reason.contains("ecosystem could not be resolved")),
        "{outcome:?}"
    );
    assert_eq!(env.effect_count(), 0);
}
