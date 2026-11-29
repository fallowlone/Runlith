//! Deterministic Claude CLI discovery (TASK-0046, G5).
//!
//! Discovery never mutates repository state, never starts coding work,
//! never triggers interactive login, and never interpolates through a
//! shell: one fixed executable plus fixed argv (`--version`), PATH lookup
//! by explicit directory scan, bounded capture, short timeout.
//!
//! Authentication is deliberately NOT probed here: no probe can observe
//! subscription state without burning quota or risking an interactive
//! login prompt, so auth surfaces at execution time as a bounded
//! [`crate::ClaudeFailure`] instead. Detection answers installation and
//! version compatibility only.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::config::{bounded_detail, MINIMUM_VERSION, TESTED_MAJOR_VERSION};

/// Timeout for the `--version` probe: version output is instant and local;
/// anything slower is a broken backend, not a slow one.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Bound for `--version` stdout: a version line, never a dump.
const PROBE_MAX_BYTES: usize = 4096;

/// Provider-neutral availability vocabulary, exactly the closed set from
/// providers.md §9 — no additions (`AUTH_REQUIRED` is intentionally NOT a
/// status: auth state is execution-time failure evidence, not an
/// installation fact, and the accepted vocabulary must not grow per
/// provider).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderAvailability {
    /// CLI present, version compatible.
    Available,
    /// No executable found.
    Missing,
    /// Present but answering wrongly (probe failed, output unusable).
    Degraded,
    /// Provider reports quota exhaustion.
    QuotaExhausted,
    /// Provider reports rate limiting.
    RateLimited,
    /// Provider reports policy refusal.
    PolicyBlocked,
    /// Present but version-incompatible.
    Incompatible,
    /// None of the above could be established.
    Unknown,
}

impl ProviderAvailability {
    /// Stable machine-readable name (the providers.md vocabulary).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "AVAILABLE",
            Self::Missing => "MISSING",
            Self::Degraded => "DEGRADED",
            Self::QuotaExhausted => "QUOTA_EXHAUSTED",
            Self::RateLimited => "RATE_LIMITED",
            Self::PolicyBlocked => "POLICY_BLOCKED",
            Self::Incompatible => "INCOMPATIBLE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Parsed CLI version (plain data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CliVersion {
    /// Major component.
    pub major: u64,
    /// Minor component.
    pub minor: u64,
    /// Patch component.
    pub patch: u64,
}

impl CliVersion {
    /// Whether this version satisfies the adapter's compatibility policy:
    /// same tested major, at least the minimum minor. Patch drift never
    /// gates (future patches stay tolerated; schema drift fails closed at
    /// parse time instead).
    #[must_use]
    pub fn is_compatible(self) -> bool {
        self.major == TESTED_MAJOR_VERSION && self.minor >= MINIMUM_VERSION.minor
    }
}

/// Detection outcome: availability plus optional version evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    /// The observed availability status.
    pub status: ProviderAvailability,
    /// Parsed version, present when the probe answered parseably.
    pub version: Option<CliVersion>,
    /// Bounded diagnostic note (never a credential, never a transcript).
    pub detail: String,
}

/// Resolves an executable name through `PATH` by explicit directory scan
/// (no shell, no `which` subprocess). Returns the first executable file
/// found. An explicit path (containing a separator) is returned as-is
/// when it names an existing file.
#[must_use]
pub fn find_on_path(name: &OsStr) -> Option<PathBuf> {
    let raw = name.as_encoded_bytes();
    if raw.is_empty() || raw.contains(&0) {
        return None;
    }
    let candidate = PathBuf::from(name);
    if raw.contains(&b'/') || raw.contains(&b'\\') {
        return candidate.is_file().then_some(candidate);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    // Execute-bit heuristic for PATH lookup only: the spawn itself is the
    // real check (permission errors surface as bounded probe failures).
    // No new dependency for a lookup heuristic.
    path.is_file()
        && std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Runs `<executable> --version` and classifies the outcome.
///
/// Never triggers login, never starts work: `--version` is a local,
/// non-interactive probe. `executable` may be a bare name (resolved via
/// [`find_on_path`]) or an explicit path.
#[must_use]
pub fn detect(executable: &OsStr) -> Detection {
    detect_with_cancel(executable, None)
}

pub fn detect_with_cancel(executable: &OsStr, cancel: Option<&crate::CancelFlag>) -> Detection {
    let resolved = match find_on_path(executable) {
        Some(path) => path.into_os_string(),
        None => {
            return Detection {
                status: ProviderAvailability::Missing,
                version: None,
                detail: bounded_detail(format!(
                    "claude executable not found: {}",
                    executable.to_string_lossy()
                )),
            };
        }
    };
    match probe_version(&resolved, cancel) {
        Ok((version, raw)) => {
            if version.is_compatible() {
                Detection {
                    status: ProviderAvailability::Available,
                    version: Some(version),
                    detail: bounded_detail(format!("claude CLI {raw}")),
                }
            } else {
                Detection {
                    status: ProviderAvailability::Incompatible,
                    version: Some(version),
                    detail: bounded_detail(format!(
                        "claude CLI {raw} is outside the tested {}.{} line",
                        MINIMUM_VERSION.major, MINIMUM_VERSION.minor
                    )),
                }
            }
        }
        Err(detail) => Detection {
            status: ProviderAvailability::Unknown,
            version: None,
            detail,
        },
    }
}

/// Builds a host-probe child with a cleared environment (F21): probes run
/// the operator-configured executable, so they must not inherit ambient
/// daemon state (exported credentials, cloud keys, agent variables). Only
/// `PATH` survives — the executable is already resolved — plus the Windows
/// spawn prerequisites, which the OS loader requires. The daemon working
/// directory is still inherited; probes take no path arguments, so it
/// carries no authority.
pub(crate) fn probe_command(executable: &OsStr, arg: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR", "PATHEXT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

pub(crate) fn capture_probe(
    command: &mut Command,
    timeout: Duration,
    bound: usize,
    cancel: Option<&crate::CancelFlag>,
) -> io::Result<(ExitStatus, Vec<u8>)> {
    let check_cancellation = || {
        if cancel.is_some_and(crate::CancelFlag::is_cancelled) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "probe cancelled",
            ))
        } else {
            Ok(())
        }
    };
    check_cancellation()?;
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    let result = (|| {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("probe stdout is not piped"))?;
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new().spawn(move || {
            let mut output = Vec::new();
            let result = stdout
                .take(bound as u64 + 1)
                .read_to_end(&mut output)
                .and_then(|_| {
                    if output.len() > bound {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "stdout exceeded bound",
                        ));
                    }
                    Ok(output)
                });
            let _ = sender.send(result);
        })?;
        let status = loop {
            check_cancellation()?;
            if let Some(status) = runner::try_wait_process_tree(&mut child)? {
                break status;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        };
        // A process outside the owned group can still hold stdout open.
        let output = loop {
            check_cancellation()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "stdout timed out"));
            }
            let wait = if cancel.is_some() {
                remaining.min(Duration::from_millis(5))
            } else {
                remaining
            };
            match receiver.recv_timeout(wait) {
                Ok(output) => break output?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("stdout reader stopped"))
                }
            }
        };
        Ok((status, output))
    })();
    if result.is_err() {
        runner::kill_process_tree(&mut child);
    }
    result
}

/// Runs the version probe with a short timeout and parses the answer.
fn probe_version(
    executable: &OsString,
    cancel: Option<&crate::CancelFlag>,
) -> Result<(CliVersion, String), String> {
    let (status, output) = capture_probe(
        &mut probe_command(executable, "--version"),
        PROBE_TIMEOUT,
        PROBE_MAX_BYTES,
        cancel,
    )
    .map_err(|error| bounded_detail(format!("claude version probe failed: {error}")))?;
    if !status.success() {
        return Err("claude version probe exited non-zero; treating as unknown".to_owned());
    }
    let raw = String::from_utf8_lossy(&output).trim().to_owned();
    let version = parse_version(&raw)
        .ok_or_else(|| bounded_detail(format!("claude version unparseable: {raw}")))?;
    Ok((version, raw))
}

/// Parses the first `major.minor.patch` triple in `raw`.
///
/// Tolerant by design: `2.1.263 (Claude Code)`, `2.1.263`, and
/// `claude 2.1.263` all parse; future patch releases parse without
/// adapter changes. Non-numeric or missing triples return `None`.
#[must_use]
pub fn parse_version(raw: &str) -> Option<CliVersion> {
    let bytes = raw.as_bytes();
    bytes.iter().enumerate().find_map(|(i, byte)| {
        if !byte.is_ascii_digit() || (i > 0 && bytes[i - 1].is_ascii_digit()) {
            return None;
        }
        let (major, next) = take_number(bytes, i)?;
        let (minor, next) = take_number(bytes, skip_dot(bytes, next)?)?;
        let (patch, _) = take_number(bytes, skip_dot(bytes, next)?)?;
        Some(CliVersion {
            major,
            minor,
            patch,
        })
    })
}

fn take_number(bytes: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start || i - start > 10 {
        return None;
    }
    std::str::from_utf8(&bytes[start..i])
        .ok()?
        .parse()
        .ok()
        .map(|n| (n, i))
}

fn skip_dot(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) == Some(&b'.') {
        Some(i + 1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn cancellation_interrupts_a_running_probe() {
        let mut command = probe_command(OsStr::new("/bin/sleep"), "10");
        let cancel = crate::CancelFlag::fresh();
        let sender = cancel.clone();
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            sender.cancel();
        });
        let started = Instant::now();
        let error =
            capture_probe(&mut command, Duration::from_secs(4), 128, Some(&cancel)).unwrap_err();
        signal.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn version_parsing_tolerates_vendor_suffixes() {
        assert_eq!(
            parse_version("2.1.263 (Claude Code)"),
            Some(CliVersion {
                major: 2,
                minor: 1,
                patch: 263
            })
        );
        assert_eq!(
            parse_version("2.1.263"),
            Some(CliVersion {
                major: 2,
                minor: 1,
                patch: 263
            })
        );
        assert_eq!(
            parse_version("claude version 10.20.30"),
            Some(CliVersion {
                major: 10,
                minor: 20,
                patch: 30
            })
        );
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("2.1"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("v2.x.3"), None);
    }

    #[test]
    fn version_parsing_skips_numbers_that_are_not_version_triples() {
        let expected = Some(CliVersion {
            major: 2,
            minor: 1,
            patch: 300,
        });
        for raw in [
            "build 2025 version 2.1.300 (Claude Code)",
            "previous 1.9, version 2.1.300; next 2.1.301",
            "build 12345678901.1.2, version 2.1.300",
        ] {
            assert_eq!(parse_version(raw), expected, "{raw}");
        }
    }

    #[test]
    fn compatibility_pins_tested_major_tolerates_patches() {
        let current = CliVersion {
            major: 2,
            minor: 1,
            patch: 263,
        };
        assert!(current.is_compatible());
        assert!(CliVersion {
            major: 2,
            minor: 5,
            patch: 0
        }
        .is_compatible());
        assert!(CliVersion {
            major: 2,
            minor: 2,
            patch: 0
        }
        .is_compatible());
        assert!(!CliVersion {
            major: 2,
            minor: 0,
            patch: 9
        }
        .is_compatible());
        assert!(!CliVersion {
            major: 1,
            minor: 9,
            patch: 9
        }
        .is_compatible());
        assert!(!CliVersion {
            major: 3,
            minor: 0,
            patch: 0
        }
        .is_compatible());
    }

    #[test]
    fn availability_vocabulary_matches_providers_md() {
        let statuses = [
            ProviderAvailability::Available,
            ProviderAvailability::Missing,
            ProviderAvailability::Degraded,
            ProviderAvailability::QuotaExhausted,
            ProviderAvailability::RateLimited,
            ProviderAvailability::PolicyBlocked,
            ProviderAvailability::Incompatible,
            ProviderAvailability::Unknown,
        ];
        let names: Vec<&str> = statuses.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            names,
            [
                "AVAILABLE",
                "MISSING",
                "DEGRADED",
                "QUOTA_EXHAUSTED",
                "RATE_LIMITED",
                "POLICY_BLOCKED",
                "INCOMPATIBLE",
                "UNKNOWN",
            ]
        );
    }

    #[test]
    fn missing_executable_is_missing_never_unknown() {
        let detection = detect(OsStr::new("runlith-definitely-not-a-binary-xyz"));
        assert_eq!(detection.status, ProviderAvailability::Missing);
        assert_eq!(detection.version, None);
    }

    #[test]
    fn find_on_path_rejects_empty_and_nul() {
        assert!(find_on_path(OsStr::new("")).is_none());
        assert!(find_on_path(OsStr::new("a\0b")).is_none());
    }

    #[test]
    fn real_claude_detection_reports_available_here() {
        // Environment-coupled documentation test: when a CLI is installed
        // it must satisfy the compatibility policy (fails loudly on
        // INCOMPATIBLE/UNKNOWN so drift is visible). A missing
        // installation skips gracefully — deterministic CI without the
        // CLI must stay green.
        let detection = detect(OsStr::new("claude"));
        if detection.status == ProviderAvailability::Missing {
            return;
        }
        assert_eq!(detection.status, ProviderAvailability::Available);
        assert!(detection.version.is_some_and(|v| v.is_compatible()));
    }

    /// F21: the `--version` probe must not inherit the daemon environment
    /// (ambient exported credentials). The stub dumps its own environment
    /// to a file; the sentinel must not reach it, while PATH survives.
    #[cfg(unix)]
    #[test]
    fn version_probe_runs_with_a_cleared_environment() {
        use std::os::unix::fs::PermissionsExt;

        const SENTINEL_NAME: &str = "RUNLITH_F21_PROBE_SENTINEL";
        const SENTINEL_VALUE: &str = "operator-exported-secret";
        let dir = std::env::temp_dir().join(format!("runlith-f21-version-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("probe.env");
        let stub = dir.join("fake-claude");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\nexport -p > '{}'\necho '2.1.99'\n",
                dump.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::env::set_var(SENTINEL_NAME, SENTINEL_VALUE);
        let detection = detect(stub.as_os_str());
        std::env::remove_var(SENTINEL_NAME);

        assert_eq!(detection.status, ProviderAvailability::Available);
        let dumped = std::fs::read_to_string(&dump).unwrap();
        assert!(
            !dumped.contains(SENTINEL_VALUE),
            "probe child inherited the daemon environment"
        );
        assert!(dumped.contains("PATH="), "probe child keeps PATH");
        std::fs::remove_dir_all(&dir).ok();
    }
}
