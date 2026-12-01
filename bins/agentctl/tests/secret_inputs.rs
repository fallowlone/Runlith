#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};

fn binary() -> std::path::PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    path.pop();
    path.join("agentctl")
}

#[test]
fn failed_keygen_write_can_be_retried_without_replacing_an_existing_key() {
    use std::os::unix::fs::PermissionsExt;

    for kind in ["worker", "org"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("generated.key");
        let failure = Command::new("/bin/sh")
            .args(["-c", "trap '' XFSZ && ulimit -f 0 && exec \"$@\"", "keygen"])
            .arg(binary())
            .args([kind, "keygen", "--secret-out"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(failure.status.code(), Some(1));
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);

        let keygen = || {
            Command::new(binary())
                .args([kind, "keygen", "--secret-out"])
                .arg(&path)
                .output()
                .unwrap()
        };
        assert!(keygen().status.success());
        let key = std::fs::read(&path).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!keygen().status.success());
        assert_eq!(std::fs::read(&path).unwrap(), key);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}

#[test]
fn worker_sign_accepts_private_file_and_stdin_and_rejects_raw_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.key");
    let key = "ab".repeat(32);
    let nonce = "cd".repeat(32);
    let job = worker::mint::mint_job_id(1000, 1).to_string();
    let device = worker::mint::mint_device_id(1000, 1).to_string();
    let challenge = worker::mint::mint_challenge_id(1000, 1).to_string();
    let signing_args = [
        "--nonce",
        &nonce,
        "--job",
        &job,
        "--device",
        &device,
        "--challenge",
        &challenge,
        "--action",
        "claim",
    ];
    let expected = agentctl::worker_sign(&key, &signing_args.map(str::to_owned)).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    writeln!(file, "{key}").unwrap();
    let output = Command::new(binary())
        .args(["worker", "sign", "--secret-file"])
        .arg(&path)
        .args(signing_args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    let mut child = Command::new(binary())
        .args(["worker", "sign", "--secret-stdin"])
        .args(signing_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{key}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    let refused = Command::new(binary())
        .args(["worker", "sign", "--secret", &key])
        .args(signing_args)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains(&key));
    let mut malformed = signing_args.map(str::to_owned);
    malformed[1] = "\u{1f600}".repeat(16);
    assert!(agentctl::worker_sign(&key, &malformed).is_err());
}
