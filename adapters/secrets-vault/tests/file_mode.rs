#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use secrets_vault::{Password, VaultBackend, DEFAULT_PHRASE_WORDS};

#[test]
fn a_restrictive_umask_does_not_make_a_new_vault_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault");
    let password = Password::new("test password for a temporary vault".to_owned()).unwrap();

    let previous = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o277));
    let result = VaultBackend::create(&path, &password, DEFAULT_PHRASE_WORDS);
    rustix::process::umask(previous);
    drop(result.unwrap());

    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(VaultBackend::open(&path).is_ok());
}
