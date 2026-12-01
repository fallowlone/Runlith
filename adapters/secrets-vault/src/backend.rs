//! [`SecretBackend`] over the vault file with an explicit lock.
//!
//! Only the data key is held in memory, and only while unlocked. Every
//! operation re-reads the file; every change is written atomically.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use secrets::{SecretBackend, SecretBackendError, SecretRef};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::envelope::{random_array, Dek, Entries, Entry, Envelope, KdfParams, ROTATION_PROOF_LEN};
use crate::{Password, RecoveryPhrase, VaultError};

/// The v1 format tops out near 16.8 MiB; anything larger is not a vault.
const MAX_FILE_LEN: u64 = 32 * 1024 * 1024;

/// Stored entry metadata for operator status; carries no value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryInfo {
    pub name: String,
    /// Unix seconds when the value was stored.
    pub created_at: u64,
}

pub struct VaultBackend {
    path: PathBuf,
    dek: Mutex<Option<Dek>>,
}

impl VaultBackend {
    /// Writes a new vault and returns it unlocked with its recovery phrase,
    /// which the caller shows to the operator once. Refuses an existing file.
    pub fn create(
        path: impl Into<PathBuf>,
        password: &Password,
        word_count: usize,
    ) -> Result<(Self, RecoveryPhrase), VaultError> {
        Self::create_with_params(path.into(), password, word_count, KdfParams::V1)
    }

    /// Like [`Self::create`] with cheap KDF parameters that give no
    /// protection, for tests of crates that compose the vault.
    #[cfg(feature = "test-params")]
    pub fn create_with_test_params(
        path: impl Into<PathBuf>,
        password: &Password,
        word_count: usize,
    ) -> Result<(Self, RecoveryPhrase), VaultError> {
        Self::create_with_params(path.into(), password, word_count, KdfParams::new(8, 1, 1)?)
    }

    fn create_with_params(
        path: PathBuf,
        password: &Password,
        word_count: usize,
        params: KdfParams,
    ) -> Result<(Self, RecoveryPhrase), VaultError> {
        password.validate_for_setting()?;
        let phrase = RecoveryPhrase::generate(word_count)?;
        let (envelope, dek) = Envelope::create(password, &phrase, params)?;
        write_vault_file(
            &path,
            &envelope.to_bytes(),
            PublishMode::Create,
            File::sync_all,
        )?;
        let vault = Self {
            path,
            dek: Mutex::new(Some(dek)),
        };
        Ok((vault, phrase))
    }

    /// Opens an existing vault, locked.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, VaultError> {
        let path = path.into();
        read_envelope(&path)?;
        Ok(Self {
            path,
            dek: Mutex::new(None),
        })
    }

    pub fn unlock(&self, password: &Password) -> Result<(), VaultError> {
        let mut state = self.state();
        let dek = read_envelope(&self.path)?.unlock_with_password(password)?;
        *state = Some(dek);
        Ok(())
    }

    /// Unlocks with the recovery phrase and replaces the password.
    pub fn recover(&self, phrase: &RecoveryPhrase, password: &Password) -> Result<(), VaultError> {
        password.validate_for_setting()?;
        let mut state = self.state();
        let envelope = read_envelope(&self.path)?;
        let dek = envelope.unlock_with_recovery(phrase)?;
        replace_file(
            &self.path,
            &envelope.rewrap_password(&dek, password)?.to_bytes(),
        )?;
        *state = Some(dek);
        Ok(())
    }

    /// Replaces the password. Requires the current password even when
    /// unlocked.
    pub fn change_password(&self, current: &Password, new: &Password) -> Result<(), VaultError> {
        new.validate_for_setting()?;
        let mut state = self.state();
        let envelope = read_envelope(&self.path)?;
        let dek = envelope.unlock_with_password(current)?;
        replace_file(&self.path, &envelope.rewrap_password(&dek, new)?.to_bytes())?;
        *state = Some(dek);
        Ok(())
    }

    /// Generates a pending phrase while keeping the live vault and recovery phrase active.
    pub fn prepare_rotation(
        &self,
        current: &Password,
        word_count: usize,
    ) -> Result<RecoveryPhrase, VaultError> {
        let _state = self.state();
        let source = read_private_file(&self.path, MAX_FILE_LEN)?;
        let envelope = Envelope::parse(&source)?;
        let dek = envelope.unlock_with_password(current)?;
        let phrase = RecoveryPhrase::generate(word_count)?;
        let proof = dek.seal_rotation_proof(&Sha256::digest(&source), &phrase)?;
        replace_file(&self.rotation_path(), &proof)?;
        Ok(phrase)
    }

    /// Installs the encrypted replacement after the operator proves receipt of its recovery phrase.
    pub fn confirm_rotation(
        &self,
        current: &Password,
        phrase: &RecoveryPhrase,
    ) -> Result<(), VaultError> {
        let mut state = self.state();
        let source = read_private_file(&self.path, MAX_FILE_LEN)?;
        let envelope = Envelope::parse(&source)?;
        let dek = envelope.unlock_with_password(current)?;
        let path = self.rotation_path();
        let proof = read_private_file(&path, ROTATION_PROOF_LEN as u64).map_err(|error| {
            if error == VaultError::NotFound {
                VaultError::RotationUnavailable
            } else {
                error
            }
        })?;
        dek.check_rotation_proof(&proof, &Sha256::digest(&source), phrase)?;
        let (rotated, new_dek) = envelope.rotate(&dek, current, phrase)?;
        replace_file(&self.path, &rotated.to_bytes())?;
        *state = Some(new_dek);
        if let Err(error) = fs::remove_file(path) {
            eprintln!(
                "vault rotation committed; cannot remove staged file ({:?})",
                error.kind()
            );
        }
        Ok(())
    }

    fn rotation_path(&self) -> PathBuf {
        let mut path = self.path.as_os_str().to_owned();
        path.push(".rotation-pending");
        PathBuf::from(path)
    }

    /// Names and creation times of the stored entries, never their values.
    pub fn entries(&self) -> Result<Vec<EntryInfo>, VaultError> {
        let state = self.state();
        let dek = state.as_ref().ok_or(VaultError::Locked)?;
        let entries = read_envelope(&self.path)?.entries(dek)?;
        Ok(entries
            .0
            .iter()
            .map(|entry| EntryInfo {
                name: entry.name.clone(),
                created_at: entry.created_at,
            })
            .collect())
    }

    /// Drops (and so zeroizes) the data key.
    pub fn lock(&self) {
        *self.state() = None;
    }

    pub fn is_unlocked(&self) -> bool {
        self.state().is_some()
    }

    /// The key state stays coherent after a panic elsewhere (a single
    /// assignment), so a poisoned lock is still usable; `lock` must never
    /// fail to drop the key.
    fn state(&self) -> MutexGuard<'_, Option<Dek>> {
        self.dek.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read-modify-write of the entries under the state lock, so writes from
    /// this process are serialized.
    fn update(
        &self,
        change: impl FnOnce(Entries) -> Result<Entries, SecretBackendError>,
    ) -> Result<(), SecretBackendError> {
        let state = self.state();
        let dek = state.as_ref().ok_or(SecretBackendError::Locked)?;
        let envelope = read_envelope(&self.path).map_err(backend_error)?;
        let entries = change(envelope.entries(dek).map_err(backend_error)?)?;
        let updated = envelope
            .with_entries(dek, &entries)
            .map_err(backend_error)?;
        replace_file(&self.path, &updated.to_bytes()).map_err(backend_error)
    }
}

impl SecretBackend for VaultBackend {
    fn store(&self, secret: &SecretRef, value: &[u8]) -> Result<(), SecretBackendError> {
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| SecretBackendError::Failure)?
            .as_secs();
        self.update(|entries| {
            let mut kept: Vec<Entry> = entries
                .0
                .into_iter()
                .filter(|entry| entry.name != secret.as_str())
                .collect();
            kept.push(Entry {
                name: secret.as_str().to_owned(),
                created_at,
                value: Zeroizing::new(value.to_vec()),
            });
            Ok(Entries(kept))
        })
    }

    fn load(&self, secret: &SecretRef) -> Result<Vec<u8>, SecretBackendError> {
        let state = self.state();
        let dek = state.as_ref().ok_or(SecretBackendError::Locked)?;
        let entries = read_envelope(&self.path)
            .and_then(|envelope| envelope.entries(dek))
            .map_err(backend_error)?;
        entries
            .0
            .iter()
            .find(|entry| entry.name == secret.as_str())
            .map(|entry| entry.value.to_vec())
            .ok_or(SecretBackendError::NotFound)
    }

    fn delete(&self, secret: &SecretRef) -> Result<(), SecretBackendError> {
        self.update(|entries| {
            if !entries.0.iter().any(|entry| entry.name == secret.as_str()) {
                return Err(SecretBackendError::NotFound);
            }
            let kept = entries
                .0
                .into_iter()
                .filter(|entry| entry.name != secret.as_str())
                .collect();
            Ok(Entries(kept))
        })
    }
}

fn backend_error(error: VaultError) -> SecretBackendError {
    match error {
        VaultError::Locked => SecretBackendError::Locked,
        VaultError::Corrupt => SecretBackendError::Corrupt,
        VaultError::EntryRejected => SecretBackendError::Rejected,
        VaultError::NotFound | VaultError::Unavailable => SecretBackendError::Unavailable,
        VaultError::Io
        | VaultError::WeakPassword
        | VaultError::InvalidPhrase
        | VaultError::InvalidParams
        | VaultError::UnlockFailed
        | VaultError::AlreadyExists
        | VaultError::RotationUnavailable => SecretBackendError::Failure,
    }
}

fn read_envelope(path: &Path) -> Result<Envelope, VaultError> {
    Envelope::parse(&read_private_file(path, MAX_FILE_LEN)?)
}

fn read_private_file(path: &Path, max_length: u64) -> Result<Vec<u8>, VaultError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags =
            i32::try_from((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits())
                .map_err(|_| VaultError::Io)?;
        options.custom_flags(flags);
    }
    let file = options.open(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            VaultError::NotFound
        } else {
            VaultError::Io
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().map_err(|_| VaultError::Io)?;
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(VaultError::Io);
        }
    }
    let mut bytes = Vec::new();
    file.take(max_length + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| VaultError::Io)?;
    if bytes.len() as u64 > max_length {
        return Err(VaultError::Corrupt);
    }
    Ok(bytes)
}

fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    write_vault_file(path, bytes, PublishMode::Replace, File::sync_all)
}

enum PublishMode {
    Create,
    Replace,
}

fn write_vault_file(
    path: &Path,
    bytes: &[u8],
    mode: PublishMode,
    sync_directory: impl FnOnce(&File) -> io::Result<()>,
) -> Result<(), VaultError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = File::open(parent).map_err(|_| VaultError::Io)?;
    let suffix: String = random_array::<8>()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{suffix}"));
    let temp = PathBuf::from(temp);
    write_new_file(&temp, bytes).map_err(|_| VaultError::Io)?;
    let published = match mode {
        PublishMode::Create => publish_new_file(&temp, path),
        PublishMode::Replace => fs::rename(&temp, path),
    };
    if let Err(error) = published {
        let _ = fs::remove_file(&temp);
        return Err(match mode {
            PublishMode::Create if error.kind() == io::ErrorKind::AlreadyExists => {
                VaultError::AlreadyExists
            }
            _ => VaultError::Io,
        });
    }
    if let Err(error) = sync_directory(&directory) {
        eprintln!(
            "vault file published; directory sync failed ({:?})",
            error.kind()
        );
    }
    Ok(())
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    target_os = "redox"
))]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, temp, CWD, path, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    target_os = "redox"
)))]
fn publish_new_file(temp: &Path, path: &Path) -> io::Result<()> {
    fs::hard_link(temp, path)?;
    fs::remove_file(temp)
}

/// Creates `path` (never replacing), owner read/write only, and flushes it.
/// A partial file is removed on failure.
#[cfg(unix)]
fn write_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let result = file
        .set_permissions(fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

/// No owner-only file mode is enforced off unix, so writes fail closed
/// (same rule as the durable store admission, F12).
#[cfg(not(unix))]
fn write_new_file(_path: &Path, _bytes: &[u8]) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    const MATERIAL: &[u8] = b"material-0123456789";

    #[test]
    fn post_publish_sync_failure_keeps_the_acknowledged_vault_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vault");
        let failed_sync = |_: &File| Err(io::Error::other("fixture sync failure"));
        write_vault_file(
            &path,
            b"complete initial envelope",
            PublishMode::Create,
            failed_sync,
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"complete initial envelope");
        assert_eq!(
            write_vault_file(
                &path,
                b"must not overwrite",
                PublishMode::Create,
                File::sync_all
            ),
            Err(VaultError::AlreadyExists)
        );
        assert_eq!(fs::read(&path).unwrap(), b"complete initial envelope");
        write_vault_file(
            &path,
            b"complete replacement",
            PublishMode::Replace,
            failed_sync,
        )
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"complete replacement");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    fn password(value: &str) -> Password {
        Password::new(value.to_owned()).unwrap()
    }

    fn secret(name: &str) -> SecretRef {
        SecretRef::new(name).unwrap()
    }

    fn create(path: &Path) -> (VaultBackend, RecoveryPhrase) {
        VaultBackend::create_with_params(
            path.to_owned(),
            &password("correct-horse-battery"),
            crate::DEFAULT_PHRASE_WORDS,
            KdfParams::new(8, 1, 1).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn new_vaults_reject_repeated_common_and_sequential_passwords() {
        let dir = tempfile::tempdir().unwrap();
        for (index, weak) in [
            "aaaaaaaaaaaa",
            "abcdabcdabcd",
            "Password123!",
            "123456789012",
            "letmein123456",
            "éééééééééééé",
        ]
        .iter()
        .enumerate()
        {
            let path = dir.path().join(format!("weak-{index}"));
            let outcome = VaultBackend::create_with_params(
                path.clone(),
                &password(weak),
                crate::DEFAULT_PHRASE_WORDS,
                KdfParams::new(8, 1, 1).unwrap(),
            );
            assert!(
                matches!(outcome, Err(VaultError::WeakPassword)),
                "case {index}"
            );
            assert!(!path.exists());
        }
    }

    #[test]
    fn password_change_and_recovery_refuse_weak_replacements_without_mutation() {
        for recovery in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vault");
            let (vault, phrase) = create(&path);
            let before = fs::read(&path).unwrap();
            let weak = password("aaaaaaaaaaaa");
            let result = if recovery {
                vault.recover(&phrase, &weak)
            } else {
                vault.change_password(&password("correct-horse-battery"), &weak)
            };
            assert_eq!(result, Err(VaultError::WeakPassword));
            assert_eq!(fs::read(&path).unwrap(), before);
            vault.lock();
            vault.unlock(&password("correct-horse-battery")).unwrap();
        }
    }

    #[test]
    fn existing_weak_password_can_unlock_and_upgrade_to_a_stronger_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let weak = password("aaaaaaaaaaaa");
        let phrase = RecoveryPhrase::generate(crate::DEFAULT_PHRASE_WORDS).unwrap();
        let (legacy, _) =
            Envelope::create(&weak, &phrase, KdfParams::new(8, 1, 1).unwrap()).unwrap();
        write_new_file(&path, &legacy.to_bytes()).unwrap();
        let vault = VaultBackend::open(&path).unwrap();
        vault.unlock(&weak).unwrap();
        let strong = password("correct-horse-battery");
        vault.change_password(&weak, &strong).unwrap();
        vault.lock();
        assert_eq!(vault.unlock(&weak), Err(VaultError::UnlockFailed));
        vault.unlock(&strong).unwrap();
    }

    #[test]
    fn opening_vault_refuses_symlinks_hardlinks_and_public_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _) = create(&path);
        drop(vault);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(VaultBackend::open(&link), Err(VaultError::Io)));
        std::fs::remove_file(&link).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        assert!(matches!(VaultBackend::open(&path), Err(VaultError::Io)));
        std::fs::remove_file(&link).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(VaultBackend::open(&path), Err(VaultError::Io)));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(VaultBackend::open(&path).is_ok());
    }

    fn directory_names(path: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn vault_satisfies_the_shared_secret_backend_contract() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _phrase) = create(&dir.path().join("vault"));
        secret_backend_contract::run_secret_backend_contract(&vault);
    }

    #[test]
    fn create_returns_an_unlocked_vault_with_a_default_phrase_and_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");

        let (vault, phrase) = create(&path);

        assert!(vault.is_unlocked());
        assert_eq!(phrase.word_count(), crate::DEFAULT_PHRASE_WORDS);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn create_refuses_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        fs::write(&path, b"existing").unwrap();

        let error = VaultBackend::create_with_params(
            path.clone(),
            &password("correct-horse-battery"),
            crate::DEFAULT_PHRASE_WORDS,
            KdfParams::new(8, 1, 1).unwrap(),
        )
        .err()
        .unwrap();

        assert_eq!(error, VaultError::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"existing");
    }

    #[test]
    fn open_of_a_missing_file_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            VaultBackend::open(dir.path().join("vault")).err(),
            Some(VaultError::NotFound)
        );
    }

    #[test]
    fn opened_vault_is_locked_and_refuses_every_operation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();

        let reopened = VaultBackend::open(&path).unwrap();

        assert!(!reopened.is_unlocked());
        let name = secret("claude-token");
        assert_eq!(reopened.load(&name), Err(SecretBackendError::Locked));
        assert_eq!(reopened.store(&name, b"x"), Err(SecretBackendError::Locked));
        assert_eq!(reopened.delete(&name), Err(SecretBackendError::Locked));
    }

    #[test]
    fn unlock_requires_the_right_password_and_persists_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();
        let reopened = VaultBackend::open(&path).unwrap();

        assert_eq!(
            reopened.unlock(&password("incorrect-horse")),
            Err(VaultError::UnlockFailed)
        );
        assert!(!reopened.is_unlocked());
        reopened.unlock(&password("correct-horse-battery")).unwrap();

        assert_eq!(reopened.load(&secret("claude-token")).unwrap(), MATERIAL);
    }

    #[test]
    fn store_load_overwrite_and_delete_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _phrase) = create(&dir.path().join("vault"));
        let name = secret("claude-token");

        assert_eq!(vault.load(&name), Err(SecretBackendError::NotFound));
        vault.store(&name, b"first-value").unwrap();
        vault.store(&secret("other"), b"other-value").unwrap();
        vault.store(&name, b"second-value").unwrap();
        assert_eq!(vault.load(&name).unwrap(), b"second-value");

        vault.delete(&name).unwrap();
        assert_eq!(vault.load(&name), Err(SecretBackendError::NotFound));
        assert_eq!(vault.delete(&name), Err(SecretBackendError::NotFound));
        assert_eq!(vault.load(&secret("other")).unwrap(), b"other-value");
    }

    #[test]
    fn lock_refuses_further_access() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _phrase) = create(&dir.path().join("vault"));
        vault.store(&secret("claude-token"), MATERIAL).unwrap();

        vault.lock();

        assert!(!vault.is_unlocked());
        assert_eq!(
            vault.load(&secret("claude-token")),
            Err(SecretBackendError::Locked)
        );
    }

    #[test]
    fn recovery_phrase_replaces_a_forgotten_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, phrase) = create(&path);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();
        let reopened = VaultBackend::open(&path).unwrap();

        reopened
            .recover(&phrase, &password("a-new-long-password"))
            .unwrap();

        assert!(reopened.is_unlocked());
        assert_eq!(reopened.load(&secret("claude-token")).unwrap(), MATERIAL);
        let again = VaultBackend::open(&path).unwrap();
        assert_eq!(
            again.unlock(&password("correct-horse-battery")),
            Err(VaultError::UnlockFailed)
        );
        again.unlock(&password("a-new-long-password")).unwrap();
    }

    #[test]
    fn change_password_requires_the_current_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        let new = password("a-new-long-password");

        assert_eq!(
            vault.change_password(&password("incorrect-horse"), &new),
            Err(VaultError::UnlockFailed)
        );
        vault
            .change_password(&password("correct-horse-battery"), &new)
            .unwrap();

        let reopened = VaultBackend::open(&path).unwrap();
        reopened.unlock(&new).unwrap();
    }

    #[test]
    fn rotate_requires_the_current_password_and_leaves_the_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        let before = fs::read(&path).unwrap();

        let result =
            vault.prepare_rotation(&password("incorrect-horse"), crate::DEFAULT_PHRASE_WORDS);

        assert_eq!(result.err(), Some(VaultError::UnlockFailed));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// The reason rotation exists: a copy of the old file plus its password
    /// yields the old data key, which must not open the rotated file.
    #[test]
    fn rotate_replaces_the_data_key_and_both_slots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let current = password("correct-horse-battery");
        let (vault, old_phrase) = create(&path);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();
        let created_at = vault.entries().unwrap()[0].created_at;
        let old_copy = Envelope::parse(&fs::read(&path).unwrap()).unwrap();
        let old_dek = old_copy.unlock_with_password(&current).unwrap();

        let before = fs::read(&path).unwrap();
        let new_phrase = vault
            .prepare_rotation(&current, crate::DEFAULT_PHRASE_WORDS)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(Envelope::parse(&before)
            .unwrap()
            .unlock_with_recovery(&old_phrase)
            .is_ok());
        drop(vault);
        let vault = VaultBackend::open(&path).unwrap();
        assert_eq!(
            vault.confirm_rotation(&current, &old_phrase),
            Err(VaultError::UnlockFailed)
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        vault.confirm_rotation(&current, &new_phrase).unwrap();

        assert!(vault.is_unlocked());
        assert_ne!(new_phrase.as_bytes(), old_phrase.as_bytes());
        let rotated = Envelope::parse(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(rotated.entries(&old_dek).err(), Some(VaultError::Corrupt));
        assert_eq!(vault.load(&secret("claude-token")).unwrap(), MATERIAL);
        assert_eq!(vault.entries().unwrap()[0].created_at, created_at);
        let reopened = VaultBackend::open(&path).unwrap();
        assert_eq!(
            reopened.recover(&old_phrase, &password("a-new-long-password")),
            Err(VaultError::UnlockFailed)
        );
        reopened.unlock(&current).unwrap();
        reopened
            .recover(&new_phrase, &password("a-new-long-password"))
            .unwrap();
        assert_eq!(directory_names(&path), ["vault"]);
    }

    #[test]
    fn a_staged_rotation_cannot_overwrite_a_newer_vault_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let password = password("correct-horse-battery");
        let (vault, old_phrase) = create(&path);
        let proposed = vault
            .prepare_rotation(&password, crate::DEFAULT_PHRASE_WORDS)
            .unwrap();
        vault.store(&secret("new-entry"), MATERIAL).unwrap();
        let updated = fs::read(&path).unwrap();
        assert_eq!(
            vault.confirm_rotation(&password, &proposed),
            Err(VaultError::RotationUnavailable)
        );
        assert_eq!(fs::read(&path).unwrap(), updated);
        vault.recover(&old_phrase, &password).unwrap();
        assert_eq!(vault.load(&secret("new-entry")).unwrap(), MATERIAL);
    }

    #[test]
    fn entries_lists_names_and_times_only_while_unlocked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        assert_eq!(vault.entries().unwrap(), []);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();

        let entries = vault.entries().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "claude-token");
        assert!(entries[0].created_at > 0);
        vault.lock();
        assert_eq!(vault.entries().err(), Some(VaultError::Locked));
    }

    #[test]
    fn oversized_value_is_rejected_and_the_file_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        let before = fs::read(&path).unwrap();

        let result = vault.store(&secret("claude-token"), &vec![0; 64 * 1024 + 1]);

        assert_eq!(result, Err(SecretBackendError::Rejected));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn tampered_file_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);
        vault.store(&secret("claude-token"), MATERIAL).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&path, &bytes).unwrap();

        assert_eq!(
            vault.load(&secret("claude-token")),
            Err(SecretBackendError::Corrupt)
        );
    }

    #[test]
    fn writes_leave_no_temporary_files_and_no_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let (vault, _phrase) = create(&path);

        vault.store(&secret("claude-token"), MATERIAL).unwrap();
        vault.store(&secret("claude-token"), MATERIAL).unwrap();

        assert_eq!(directory_names(&path), ["vault"]);
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes
            .windows(MATERIAL.len())
            .any(|window| window == MATERIAL));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
