//! An auto-started daemon must outlive the CLI's terminal and foreground
//! process group (audit R072, chunk:13#1).
//!
//! `spawn_daemon` used to detach only stdio, so the daemon stayed in the
//! launcher's process group and session: a terminal Ctrl-C (SIGINT to the
//! foreground group) or hangup killed it together with the CLI, and with it
//! every execution it was supervising.
//!
//! A fake "agentd" script stands in for the daemon (`spawn_daemon` runs any
//! executable); the test compares its process group and session with the
//! launcher's. Single test in this binary because it sets a process-wide
//! environment override.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use agentctl::spawn_daemon;
use rustix::process::{getpgid, getsid, Pid};

fn pid_of(raw: u32) -> Pid {
    Pid::from_raw(i32::try_from(raw).expect("pid fits i32")).expect("non-zero pid")
}

#[test]
fn spawned_daemon_leaves_the_launchers_process_group_and_session() {
    let base = tempfile::Builder::new()
        .prefix("detach")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime = base.path().join("r");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("AI_ENGINEERING_OS_RUNTIME_DIR", &runtime);

    let fake = base.path().join("agentd");
    std::fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut daemon = spawn_daemon(&fake).expect("spawn fake daemon");
    let daemon_pid = pid_of(daemon.id());
    // The group and session are fixed at fork; the pause only lets the shell
    // exec `sleep` so the process is observable under its final image.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let launcher_group = getpgid(None).expect("launcher group");
    let launcher_session = getsid(None).expect("launcher session");
    let daemon_group = getpgid(Some(daemon_pid));
    let daemon_session = getsid(Some(daemon_pid));
    let _ = Command::new("kill").arg(daemon.id().to_string()).status();
    let _ = daemon.kill();
    let _ = daemon.wait();

    let daemon_group = daemon_group.expect("daemon group");
    let daemon_session = daemon_session.expect("daemon session");
    assert_ne!(
        daemon_group, launcher_group,
        "daemon shares the launcher's process group: terminal Ctrl-C kills it"
    );
    assert_ne!(
        daemon_session, launcher_session,
        "daemon shares the launcher's session and controlling terminal: hangup kills it"
    );
    assert_eq!(daemon_session, daemon_pid, "daemon leads its own session");
}
