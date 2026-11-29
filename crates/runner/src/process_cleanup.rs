use std::io;
use std::process::{Child, ExitStatus};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{ChildStdin, Command, Stdio};
use std::time::Duration;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use rustix::process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};

/// Polls an owned group leader, terminating descendants before reaping it.
pub fn try_wait_process_tree(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        match observe(child) {
            Ok(None) => return Ok(None),
            Ok(Some(_)) => kill_process_tree(child),
            Err(rustix::io::Errno::CHILD) => {}
            Err(error) => return Err(error.into()),
        }
    }
    child.try_wait()
}

/// Terminates and reaps a child spawned in its own process group.
pub fn kill_process_tree(child: &mut Child) {
    terminate_process_tree(child, Duration::ZERO);
}

/// Gives the owned process group a bounded TERM grace before KILL and reap.
pub fn terminate_process_tree(child: &mut Child, grace: Duration) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if observe(child).is_err() {
            let _ = child.try_wait();
            return;
        }
        let group = Pid::from_child(child);
        if !grace.is_zero() {
            let _ = kill_process_group(group, Signal::TERM);
            // The leader's exit says nothing about its descendants.
            std::thread::sleep(grace);
        }
        // NOWAIT keeps the leader's PID reserved until every group signal is sent.
        let _ = kill_process_group(group, Signal::KILL);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = grace;
    let _ = child.kill();
    let _ = child.wait();
}

/// Shell body of the orphan guard. It blocks on stdin, which only the
/// supervisor holds open: the `disarm` line is a normal completion, while EOF
/// without it means the supervisor died (a SIGKILL cannot be handled and
/// macOS has no parent-death signal), so the provider group it was guarding
/// is killed. `$1` is the group id.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const ORPHAN_GUARD_SCRIPT: &str =
    r#"IFS= read -r line; if [ "$line" = disarm ]; then exit 0; fi; kill -s KILL -- "-$1""#;

/// Longest the supervisor waits for a disarmed guard to exit.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const GUARD_REAP_LIMIT: Duration = Duration::from_secs(2);

/// Kills an owned process group if its supervisor dies without disarming.
///
/// Process-group leaders spawned for provider work survive the death of the
/// daemon that enforces their deadline and cancellation. The guard is a tiny
/// sentinel in its own process group whose stdin pipe is held only by the
/// supervisor: when the supervisor disappears by any means (including
/// SIGKILL), the pipe closes and the sentinel kills the group. Call
/// [`OrphanGuard::disarm`] (or drop the guard) only after the group has been
/// terminated and reaped on every ordinary path.
pub struct OrphanGuard {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    sentinel: Option<(Child, ChildStdin)>,
}

impl OrphanGuard {
    /// Arms a guard for the process group led by `leader` (spawned with
    /// `process_group(0)`). Fails closed: an error means no guard exists and
    /// the caller must not leave the group running.
    pub fn arm(leader: &Child) -> io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::process::CommandExt;
            let mut sentinel = Command::new("/bin/sh")
                .arg("-c")
                .arg(ORPHAN_GUARD_SCRIPT)
                .arg("runlith-orphan-guard")
                .arg(leader.id().to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                // Its own group: a group-wide signal aimed at the supervisor
                // must not take the guard down with it.
                .process_group(0)
                .spawn()?;
            let stdin = sentinel.stdin.take().ok_or_else(|| {
                io::Error::new(io::ErrorKind::BrokenPipe, "orphan guard has no stdin")
            })?;
            Ok(Self {
                sentinel: Some((sentinel, stdin)),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = leader;
            Ok(Self {})
        }
    }

    /// Stands the guard down after the group is gone.
    pub fn disarm(self) {}
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for OrphanGuard {
    fn drop(&mut self) {
        use std::io::Write;
        let Some((mut sentinel, mut stdin)) = self.sentinel.take() else {
            return;
        };
        let _ = stdin.write_all(b"disarm\n");
        drop(stdin);
        let deadline = std::time::Instant::now() + GUARD_REAP_LIMIT;
        while matches!(sentinel.try_wait(), Ok(None)) {
            if std::time::Instant::now() >= deadline {
                let _ = sentinel.kill();
                let _ = sentinel.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn observe(child: &Child) -> rustix::io::Result<Option<rustix::process::WaitIdStatus>> {
    loop {
        match waitid(
            WaitId::Pid(Pid::from_child(child)),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Err(rustix::io::Errno::INTR) => continue,
            result => return result,
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    #[test]
    fn termination_reserves_the_whole_grace_even_after_leader_exit() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let grace = Duration::from_millis(80);
        let started = std::time::Instant::now();
        terminate_process_tree(&mut child, grace);
        assert!(started.elapsed() >= grace);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn exit_observation_retains_pid_until_descendants_are_terminated() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & exit 23"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while observe(&child).unwrap().is_none() {
            if std::time::Instant::now() >= deadline {
                kill_process_tree(&mut child);
                panic!("fixture leader did not exit");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            observe(&child).unwrap().is_some(),
            "observation must not reap"
        );
        let status = try_wait_process_tree(&mut child).unwrap().unwrap();
        assert_eq!(status.code(), Some(23));
        assert_eq!(observe(&child).unwrap_err(), rustix::io::Errno::CHILD);
        assert_eq!(try_wait_process_tree(&mut child).unwrap(), Some(status));
        kill_process_tree(&mut child);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut bytes = Vec::new();
            tx.send(stdout.read_to_end(&mut bytes)).unwrap();
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap(), 0);
    }

    #[test]
    fn orphan_guard_kills_the_group_when_the_supervisor_pipe_closes() {
        let mut leader = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let mut guard = OrphanGuard::arm(&leader).unwrap();
        // Closing the pipe without the disarm line is what a dead supervisor
        // looks like to the sentinel.
        let (mut sentinel, stdin) = guard.sentinel.take().unwrap();
        drop(stdin);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = leader.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "guard did not kill the group"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.signal(), Some(9));
        let _ = sentinel.wait();
    }

    #[test]
    fn orphan_guard_leaves_the_group_alone_when_disarmed() {
        let mut leader = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        OrphanGuard::arm(&leader).unwrap().disarm();
        // disarm reaps the sentinel, so a killed group would already show.
        std::thread::sleep(Duration::from_millis(100));
        assert!(leader.try_wait().unwrap().is_none());
        kill_process_tree(&mut leader);
    }
}
