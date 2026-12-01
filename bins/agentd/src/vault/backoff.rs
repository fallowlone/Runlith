use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{wire, VaultError, VaultErrorCode, WireError};

pub(super) type BootId = [u8; 36];

#[derive(Clone, Copy, Default)]
pub(super) struct State {
    pub failures: u32,
    pub retry_at_ms: u64,
    pub boot_id: Option<BootId>,
}

pub(super) struct Guard {
    _lock: File,
    path: PathBuf,
}

impl Guard {
    pub fn open(vault: &Path) -> Result<Self, WireError> {
        admit_parent(vault.parent().unwrap_or_else(|| Path::new(".")))
            .map_err(|_| unavailable())?;
        let lock_path = sidecar(vault, ".unlock.lock");
        let mut options = private_options().map_err(|_| unavailable())?;
        let (lock, created) = match options.write(true).create_new(true).open(&lock_path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (
                options
                    .create_new(false)
                    .open(&lock_path)
                    .map_err(|_| unavailable())?,
                false,
            ),
            Err(_) => return Err(unavailable()),
        };
        admit_file(&lock).map_err(|_| unavailable())?;
        // A concurrent owner is refused, but a forking thread can briefly
        // keep a just-closed descriptor alive until its exec; a short bounded
        // retry keeps that window from reading as a real concurrent attempt.
        // ponytail: fixed 10 x 10 ms wait, event-driven wakeup if it matters.
        let mut attempts = 0;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempts < 10 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => return Err(limited(1000)),
                Err(TryLockError::Error(_)) => return Err(unavailable()),
            }
        }
        let guard = Self {
            _lock: lock,
            path: sidecar(vault, ".unlock-state"),
        };
        match guard.read_state() {
            Ok(_) => {}
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && (created
                        || fs::symlink_metadata(vault)
                            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)) =>
            {
                guard.save(State::default())?
            }
            Err(_) => return Err(unavailable()),
        }
        Ok(guard)
    }

    pub fn load(&self) -> Result<State, WireError> {
        self.read_state().map_err(|_| unavailable())
    }

    fn read_state(&self) -> io::Result<State> {
        let file = private_options()?.open(&self.path)?;
        admit_file(&file)?;
        let mut bytes = Vec::with_capacity(57);
        file.take(57).read_to_end(&mut bytes)?;
        let boot_id = match (bytes.get(..8), bytes.len()) {
            (Some(b"RLVBAK01"), 20) => None,
            (Some(b"RLVBAK02"), 56) => {
                Some(parse_boot_id(&bytes[20..]).ok_or(io::ErrorKind::InvalidData)?)
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        Ok(State {
            failures: u32::from_be_bytes(
                bytes[8..12]
                    .try_into()
                    .map_err(|_| io::ErrorKind::InvalidData)?,
            ),
            retry_at_ms: u64::from_be_bytes(
                bytes[12..20]
                    .try_into()
                    .map_err(|_| io::ErrorKind::InvalidData)?,
            ),
            boot_id,
        })
    }

    pub fn save(&self, state: State) -> Result<(), WireError> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let temp = sidecar(
            &self.path,
            &format!(
                ".tmp-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ),
        );
        let mut bytes = [0; 56];
        bytes[..8].copy_from_slice(if state.boot_id.is_some() {
            b"RLVBAK02"
        } else {
            b"RLVBAK01"
        });
        bytes[8..12].copy_from_slice(&state.failures.to_be_bytes());
        bytes[12..20].copy_from_slice(&state.retry_at_ms.to_be_bytes());
        let length = if let Some(boot_id) = state.boot_id {
            bytes[20..].copy_from_slice(&boot_id);
            bytes.len()
        } else {
            20
        };
        let mut file = private_options()
            .map_err(|_| unavailable())?
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|_| unavailable())?;
        let result = (|| {
            file.write_all(&bytes[..length])?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)?;
            File::open(self.path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()
        })();
        if result.is_err() {
            match fs::remove_file(&temp) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => eprintln!(
                    "agentd: vault backoff staging cleanup failed ({:?})",
                    error.kind()
                ),
            }
        }
        result.map_err(|_: io::Error| unavailable())
    }
}

pub(super) fn boot_id() -> Option<BootId> {
    static ID: std::sync::OnceLock<BootId> = std::sync::OnceLock::new();
    ID.get().copied().or_else(|| {
        let id = platform_boot_id()?;
        Some(*ID.get_or_init(|| id))
    })
}

fn parse_boot_id(bytes: &[u8]) -> Option<BootId> {
    let id: BootId = bytes.try_into().ok()?;
    id.iter()
        .enumerate()
        .all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        .then_some(id)
}

#[cfg(target_os = "macos")]
fn platform_boot_id() -> Option<BootId> {
    let mut buffer = [0u8; 37];
    let mut length = buffer.len();
    // Darwin writes the boot-session UUID and its terminator into this buffer.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || length != buffer.len() || buffer[36] != 0 {
        return None;
    }
    parse_boot_id(&buffer[..36])
}

#[cfg(target_os = "linux")]
fn platform_boot_id() -> Option<BootId> {
    let bytes = fs::read("/proc/sys/kernel/random/boot_id").ok()?;
    parse_boot_id(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_boot_id() -> Option<BootId> {
    None
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(unix)]
fn private_options() -> io::Result<OpenOptions> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = i32::try_from((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits())
        .map_err(|_| io::ErrorKind::Unsupported)?;
    let mut options = OpenOptions::new();
    options.read(true).mode(0o600).custom_flags(flags);
    Ok(options)
}

#[cfg(not(unix))]
fn private_options() -> io::Result<OpenOptions> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
fn admit_file(file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != ipc_transport::platform::unix::current_uid()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(not(unix))]
fn admit_file(_: &File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
fn admit_parent(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != ipc_transport::platform::unix::current_uid()
        || metadata.mode() & 0o7777 != 0o700
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(not(unix))]
fn admit_parent(_: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub(super) fn limited(delay: u64) -> WireError {
    WireError {
        code: VaultErrorCode::VaultErrorRateLimited as i32,
        message: "too many failed attempts; retry later".to_owned(),
        retry_after_ms: Some(delay),
    }
}

pub(super) fn unavailable() -> WireError {
    wire(VaultError::Io)
}

#[cfg(all(test, unix))]
mod tests;
