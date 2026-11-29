//! A provider process must not outlive the supervisor that enforces its
//! deadline and cancellation (audit R029, dyn:fault-injection#2).
//!
//! The provider runs in its own process group, and its deadline and cancel
//! flag are checked only by the supervising thread. A supervisor that dies
//! without any chance to clean up (SIGKILL: no handler can run, and macOS has
//! no parent-death signal) must still not leave the provider group running
//! and editing the worktree.
//!
//! The test re-executes its own test binary as the supervisor (a stand-in for
//! agentd), SIGKILLs it while a fixture provider is running, and asserts the
//! provider is gone shortly after.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_runtime::{AttemptId, ExecutionId};
use provider_claude::{ClaudeConfig, ClaudeExecutor};
use scheduler::{ExecutionPort, WorkItem};
use task_domain::TaskId;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Case {
    dir: PathBuf,
}

impl Case {
    fn named(suite: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "runlith-claude-orphan-{suite}-{id}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("case dir");
        Self { dir }
    }

    fn fixture(&self, name: &str, body: &str) -> PathBuf {
        let path = self.dir.join(name);
        let mut file = std::fs::File::create(&path).expect("fixture file");
        file.write_all(b"#!/bin/sh\n").expect("shebang");
        file.write_all(body.as_bytes()).expect("fixture body");
        drop(file);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fixture chmod");
        path
    }

    fn workdir(&self) -> PathBuf {
        let workdir = self.dir.join("work");
        std::fs::create_dir_all(&workdir).expect("work dir");
        workdir
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn work() -> WorkItem {
    WorkItem {
        task_id: TaskId::new("T-1").unwrap(),
        execution_id: ExecutionId::new("E-1").unwrap(),
        attempt_id: AttemptId::new("A-1").unwrap(),
    }
}

fn executor_for(case: &Case, fixture: &Path, timeout: Duration) -> ClaudeExecutor {
    let config = ClaudeConfig::default()
        .with_executable(fixture)
        .unwrap()
        .with_timeout(timeout)
        .unwrap();
    ClaudeExecutor::bind_trusted_host(
        config,
        "fixture prompt",
        case.workdir(),
        case.dir.join("provider-env"),
    )
    .unwrap()
}

const ROLE_ENV: &str = "RUNLITH_ORPHAN_SUPERVISOR_DIR";
const TEST_NAME: &str = "provider_does_not_outlive_killed_supervisor";

fn process_alive(pid: i32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn provider_does_not_outlive_killed_supervisor() {
    // Supervisor role: run the provider and block until we are killed.
    if let Ok(dir) = std::env::var(ROLE_ENV) {
        let case_dir = PathBuf::from(dir);
        let case = Case {
            dir: case_dir.clone(),
        };
        let fixture = case_dir.join("provider.sh");
        let executor = executor_for(&case, &fixture, Duration::from_secs(120));
        let _ = executor.execute(&work());
        std::mem::forget(case); // the parent owns cleanup
        return;
    }

    let case = Case::named("killed-supervisor");
    let pidfile = case.dir.join("provider.pid");
    case.fixture(
        "provider.sh",
        &format!("echo $$ > {}\nexec sleep 100\n", pidfile.display()),
    );
    let mut supervisor = Command::new(std::env::current_exe().expect("test exe"))
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(ROLE_ENV, &case.dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn supervisor");

    let mut provider_pid = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pidfile) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                provider_pid = Some(pid);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let provider_pid = match provider_pid {
        Some(pid) => pid,
        None => {
            let _ = supervisor.kill();
            let _ = supervisor.wait();
            panic!("setup: provider fixture never reported its pid");
        }
    };

    // Simulate agentd dying without any chance to clean up.
    supervisor.kill().expect("SIGKILL supervisor");
    supervisor.wait().expect("reap supervisor");

    // Give any (hypothetical) orphan protection time to act.
    let mut gone = false;
    for _ in 0..50 {
        if !process_alive(provider_pid) {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Always tidy the provider group we started (leader pid == pgid).
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{provider_pid}")])
        .stderr(Stdio::null())
        .status();

    assert!(
        gone,
        "provider pid {provider_pid} survived 5 s after its supervisor was SIGKILLed"
    );
}
