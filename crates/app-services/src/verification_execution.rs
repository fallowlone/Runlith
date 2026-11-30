//! Verification-plan execution through the G6 runner boundary
//! (TASK-0162): runner-adapter consumer of [`VerificationPlan`].
//!
//! Every command must exactly equal a [`crate::derive_commands`] derivation
//! for the plan's ecosystems and level — anything else (including a
//! hand-built plan smuggling `sh -c`) is refused before any process
//! exists. Execution is argv-only (never a shell), stdout/stderr are
//! captured bounded, and only digests+sizes persist as
//! `ProcessExit` observed effects — raw output bytes never reach the
//! database, the journal, or a typed error, so a secret-shaped output
//! cannot leak through this path by construction.

use crate::preflight_service::is_executable_file;
use crate::verification_levels::{derive_plan_commands, VerificationCommand, VerificationPlan};
use crate::{G6Authorization, G6SecurityService};

/// Why a plan was refused before any process existed. Carries positions
/// and derived counts only — never command bytes beyond the static
/// derivation table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanRefusal {
    NotDerived { position: usize },
    UnresolvedEcosystem,
}

/// Every plan command must exactly equal a [`crate::derive_commands`]
/// derivation for the plan's ecosystems and level, in order. Any
/// deviation — smuggled program, appended/swapped arg, command under
/// V0/Unknown — refuses the whole plan before anything executes.
pub fn validate_plan_commands(plan: &VerificationPlan) -> Result<(), PlanRefusal> {
    if plan.ecosystem == crate::Ecosystem::Mixed
        && crate::verification_levels::detect_ecosystems(&plan.scope)
            .contains(&crate::Ecosystem::Unknown)
    {
        return Err(PlanRefusal::UnresolvedEcosystem);
    }
    let detected = crate::detect_ecosystem(&plan.scope);
    if detected != crate::Ecosystem::Unknown && detected != plan.ecosystem {
        return Err(PlanRefusal::NotDerived { position: 0 });
    }
    let derived = derive_plan_commands(plan);
    if plan.commands.len() != derived.len() {
        return Err(PlanRefusal::NotDerived {
            position: plan.commands.len().min(derived.len()),
        });
    }
    for (position, (actual, expected)) in plan.commands.iter().zip(derived.iter()).enumerate() {
        if !commands_equal(actual, expected) {
            return Err(PlanRefusal::NotDerived { position });
        }
    }
    Ok(())
}

fn commands_equal(actual: &VerificationCommand, expected: &VerificationCommand) -> bool {
    actual == expected
}

/// Default wall-clock budget per verification command.
pub const DEFAULT_VERIFICATION_TIMEOUT_SECS: u64 = 600;
/// Default retained prefix per output stream. Digests cover exactly the
/// retained bytes; excess output is drained and dropped, never stored.
pub const DEFAULT_STREAM_CAP_BYTES: u64 = 65536;
/// Provenance identity stamped on verification-runner effects.
pub use evaluation::VERIFICATION_RUNNER_REF;

/// Caller-supplied cancellation probe for a plan execution: polled while a
/// command runs and before each command starts. Cloneable and cheap; the
/// closure must be non-blocking.
#[derive(Clone)]
pub struct CancelCheck(std::sync::Arc<dyn Fn() -> bool + Send + Sync>);

impl CancelCheck {
    pub fn new(probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(probe))
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        (self.0)()
    }
}

impl std::fmt::Debug for CancelCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CancelCheck")
    }
}

/// Owned inputs to one plan execution.
#[derive(Debug)]
pub struct VerificationExecutionRequest {
    pub plan: VerificationPlan,
    pub task_id: String,
    pub execution_id: agent_runtime::ExecutionId,
    pub attempt_id: agent_runtime::AttemptId,
    pub workspace: std::path::PathBuf,
    pub captured_at: String,
    pub timeout: std::time::Duration,
    pub per_stream_cap: u64,
    /// Stops the execution when it reports cancelled (operator cancel or
    /// daemon shutdown): the running command's process tree is killed and
    /// no further command starts. `None` means uncancellable.
    pub cancel: Option<CancelCheck>,
}

/// One executed command plus its recorded `ProcessExit` effect.
#[derive(Debug)]
pub struct VerifiedCommand {
    pub position: usize,
    pub effect_id: evaluation::EffectId,
}

/// Typed execution failures. Variants carry positions, exit codes, and
/// static reasons only — never command output bytes, so a secret-shaped
/// output cannot leak through an error, a log line, or a journal fact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerificationExecutionError {
    PlanRefused(PlanRefusal),
    ExecutableUnresolved,
    InvalidWorkspace,
    AuthorizationFailed,
    LaunchRefused,
    SpawnFailed,
    Timeout,
    /// Cancelled by the caller; a command that was already running was
    /// killed and recorded like a timed-out one.
    Cancelled,
    NonZeroExit {
        code: Option<i32>,
    },
    StoreFailed,
}

impl std::fmt::Display for VerificationExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PlanRefused(refusal) => {
                write!(f, "verification plan refused: {refusal:?}")
            }
            Self::ExecutableUnresolved => write!(f, "verification executable unresolved"),
            Self::InvalidWorkspace => write!(f, "verification workspace invalid"),
            Self::AuthorizationFailed => write!(f, "verification authorization failed"),
            Self::LaunchRefused => write!(f, "runner refused verification launch"),
            Self::SpawnFailed => write!(f, "verification spawn failed"),
            Self::Timeout => write!(f, "verification command timed out"),
            Self::Cancelled => write!(f, "verification cancelled"),
            Self::NonZeroExit { code } => {
                write!(f, "verification command failed with exit {code:?}")
            }
            Self::StoreFailed => write!(f, "verification evidence store failed"),
        }
    }
}

impl std::error::Error for VerificationExecutionError {}

/// Executes verification plans through the G6 runner boundary.
/// The backend and isolation requirements are injected: callers on a
/// sandboxing backend pass strict requirements, callers on the native
/// trusted-host backend pass [`runner::IsolationRequirements::trusted_host`]
/// (exact process authorization still mandatory, ambient environment
/// still cleared). No network capability is ever granted.
/// Program-name resolver injected for testability; production uses
/// [`default_resolve_verification_program`].
pub type ExecutableResolver =
    std::sync::Arc<dyn Fn(&str) -> Result<std::path::PathBuf, String> + Send + Sync>;

pub struct VerificationRunner<C> {
    store: storage_sqlite::SqliteStore,
    security: G6SecurityService<C>,
    backend: std::sync::Arc<dyn runner::IsolationBackend>,
    requirements: runner::IsolationRequirements,
    resolve_executable: ExecutableResolver,
}

impl<C: crate::Clock + Clone> VerificationRunner<C> {
    pub fn new(
        store: storage_sqlite::SqliteStore,
        security: G6SecurityService<C>,
        backend: std::sync::Arc<dyn runner::IsolationBackend>,
        requirements: runner::IsolationRequirements,
        resolve_executable: ExecutableResolver,
    ) -> Self {
        Self {
            store,
            security,
            backend,
            requirements,
            resolve_executable,
        }
    }

    /// Executes every plan command in order, fail-fast: the first
    /// non-executing or failing command returns its typed error. A
    /// command that ran always records its `ProcessExit` effect first —
    /// including nonzero exits and timeouts (killed runs record a
    /// signal exit) — so evidence is complete for whatever executed.
    /// Pre-execution failures record nothing.
    pub fn execute(
        &mut self,
        request: VerificationExecutionRequest,
    ) -> Result<Vec<VerifiedCommand>, VerificationExecutionError> {
        validate_plan_commands(&request.plan).map_err(VerificationExecutionError::PlanRefused)?;
        let workspace = canonical_workspace(&request.workspace)?;
        for command in &request.plan.commands {
            command_directory(&workspace, &command.directory)?;
        }
        let mut verified = Vec::with_capacity(request.plan.commands.len());
        for (position, command) in request.plan.commands.iter().enumerate() {
            if request
                .cancel
                .as_ref()
                .is_some_and(CancelCheck::is_cancelled)
            {
                return Err(VerificationExecutionError::Cancelled);
            }
            let effect_id = self.execute_command(&request, &workspace, position, command)?;
            verified.push(VerifiedCommand {
                position,
                effect_id,
            });
        }
        Ok(verified)
    }

    fn execute_command(
        &mut self,
        request: &VerificationExecutionRequest,
        workspace: &str,
        position: usize,
        command: &VerificationCommand,
    ) -> Result<evaluation::EffectId, VerificationExecutionError> {
        let executable = (self.resolve_executable)(&command.program)
            .map_err(|_| VerificationExecutionError::ExecutableUnresolved)?;
        let executable = executable
            .canonicalize()
            .map_err(|_| VerificationExecutionError::ExecutableUnresolved)?;
        if !is_executable_file(&executable) {
            return Err(VerificationExecutionError::ExecutableUnresolved);
        }
        let executable = executable
            .to_str()
            .ok_or(VerificationExecutionError::ExecutableUnresolved)?;
        let launch = self.authorize_command(request, workspace, position, executable)?;
        let spec = runner::CommandSpec::new(
            std::ffi::OsString::from(executable),
            command.args.iter().map(std::ffi::OsString::from),
        );
        let prepared = runner::prepare_process_launch(
            std::sync::Arc::clone(&self.backend),
            &launch.effective,
            workspace.to_owned(),
            launch.executable_scope,
            self.requirements,
            runner::ChildEnvironment::empty(),
        )
        .map_err(|_| VerificationExecutionError::LaunchRefused)?;
        let bound = prepared
            .bind(spec)
            .map_err(|_| VerificationExecutionError::LaunchRefused)?;
        let workspace_path = command_directory(workspace, &command.directory)?;
        let mut child = bound
            .spawn(|wire| {
                wire.current_dir(&workspace_path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                #[cfg(unix)]
                wire.process_group(0);
            })
            .map_err(|_| VerificationExecutionError::SpawnFailed)?;
        let outcome = wait_bounded(
            &mut child,
            request.timeout,
            request.per_stream_cap,
            request.cancel.as_ref(),
        );
        let timed_out = matches!(outcome.status, ChildStatus::TimedOut);
        let cancelled = matches!(outcome.status, ChildStatus::Cancelled);
        let exit_code = match outcome.status {
            ChildStatus::Exited(status) => status.code(),
            ChildStatus::TimedOut | ChildStatus::Cancelled => None,
        };
        let subject = format!(
            "verification:{}:{position}:{}",
            request.plan.level.as_str(),
            command.program
        );
        let effect = self.record_effect(request, &subject, command, exit_code, &outcome)?;
        if timed_out {
            return Err(VerificationExecutionError::Timeout);
        }
        if cancelled {
            return Err(VerificationExecutionError::Cancelled);
        }
        match exit_code {
            Some(0) => Ok(effect),
            _ => Err(VerificationExecutionError::NonZeroExit { code: exit_code }),
        }
    }

    fn authorize_command(
        &mut self,
        request: &VerificationExecutionRequest,
        workspace: &str,
        position: usize,
        executable: &str,
    ) -> Result<AuthorizedLaunch, VerificationExecutionError> {
        let executable_scope = policy::ScopeId::new(executable.to_owned())
            .map_err(|_| VerificationExecutionError::ExecutableUnresolved)?;
        let capabilities = vec![
            policy::Capability::FilesystemRead(
                policy::FileScope::new(workspace, ".")
                    .map_err(|_| VerificationExecutionError::InvalidWorkspace)?,
            ),
            policy::Capability::FilesystemWrite(
                policy::FileScope::new(workspace, ".")
                    .map_err(|_| VerificationExecutionError::InvalidWorkspace)?,
            ),
            policy::Capability::ProcessExecute(executable_scope.clone()),
        ];
        let policy_request = policy::PolicyRequest::new(
            format!(
                "verification.{}:{}:{}:{}:{position}",
                request.plan.level.as_str(),
                request.task_id,
                request.execution_id.as_str(),
                request.attempt_id.as_str(),
            ),
            "verification-runner",
            policy::RequestOrigin::new(
                request.task_id.clone(),
                Some(request.execution_id.as_str().to_owned()),
                Some(request.attempt_id.as_str().to_owned()),
            )
            .map_err(|_| VerificationExecutionError::AuthorizationFailed)?,
            policy::RequestedCapabilities::new(capabilities.clone()),
        )
        .map_err(|_| VerificationExecutionError::AuthorizationFailed)?;
        let rules = capabilities
            .iter()
            .enumerate()
            .map(|(index, capability)| {
                policy::PolicyRule::new(
                    format!("builtin.verification.{index}"),
                    "trusted_verification_runner_operation",
                    policy::PolicyLayer::BuiltInHard,
                    policy::PolicyOutcome::Allow,
                    capability.clone(),
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| VerificationExecutionError::AuthorizationFailed)?;
        let policy = policy::CompiledPolicy::compile(rules)
            .map_err(|_| VerificationExecutionError::AuthorizationFailed)?;
        let parent = policy::EffectiveCapabilities::new(capabilities);
        match self
            .security
            .authorize(&policy_request, &parent, &policy, u64::MAX)
            .map_err(|_| VerificationExecutionError::AuthorizationFailed)?
        {
            G6Authorization::Authorized { effective, .. } => Ok(AuthorizedLaunch {
                effective,
                executable_scope,
            }),
            _ => Err(VerificationExecutionError::AuthorizationFailed),
        }
    }

    fn record_effect(
        &mut self,
        request: &VerificationExecutionRequest,
        subject: &str,
        command: &VerificationCommand,
        exit_code: Option<i32>,
        outcome: &ChildOutcome,
    ) -> Result<evaluation::EffectId, VerificationExecutionError> {
        let stdout_digest = digest_bytes(&outcome.stdout);
        let stderr_digest = digest_bytes(&outcome.stderr);
        let command_digest = digest_text(&format!(
            "{}:{} {}",
            command.directory,
            command.program,
            command.args.join(" ")
        ));
        let payload = evaluation::EffectPayload::ProcessExit {
            exit_code,
            stdout_bytes: outcome.stdout.len() as u64,
            stdout_sha256: evaluation::Sha256Digest::new(stdout_digest.clone())
                .map_err(|_| VerificationExecutionError::StoreFailed)?,
            stderr_bytes: outcome.stderr.len() as u64,
            stderr_sha256: evaluation::Sha256Digest::new(stderr_digest.clone())
                .map_err(|_| VerificationExecutionError::StoreFailed)?,
        };
        let subject_ref = evaluation::EffectSubjectRef::new(subject)
            .map_err(|_| VerificationExecutionError::StoreFailed)?;
        let fingerprint = evaluation::subject_fingerprint(
            evaluation::EffectKind::ProcessExit,
            subject,
            &[
                ("command", command_digest.as_str()),
                ("stdout", stdout_digest.as_str()),
                ("stderr", stderr_digest.as_str()),
            ],
        )
        .map_err(|_| VerificationExecutionError::StoreFailed)?;
        let provenance = evaluation::EffectProvenance::new(
            request.execution_id.clone(),
            request.attempt_id.clone(),
            VERIFICATION_RUNNER_REF,
        )
        .map_err(|_| VerificationExecutionError::StoreFailed)?;
        let observed = self
            .store
            .append_observed_effect(
                subject_ref,
                fingerprint,
                payload,
                request.captured_at.clone(),
                provenance,
            )
            .map_err(|_| VerificationExecutionError::StoreFailed)?;
        Ok(observed.effect_id().clone())
    }
}

struct AuthorizedLaunch {
    effective: policy::EffectiveCapabilities,
    executable_scope: policy::ScopeId,
}

/// Production executable resolver: bounded program name, `PATH` lookup,
/// canonicalized file. Anything else fails closed.
pub fn default_resolve_verification_program(program: &str) -> Result<std::path::PathBuf, String> {
    if program.is_empty()
        || program.len() > 256
        || program.contains('/')
        || program.contains('\\')
        || program.contains('\0')
    {
        return Err("verification program name is invalid".to_owned());
    }
    let path_var = std::env::var_os("PATH").ok_or_else(|| "PATH is unavailable".to_owned())?;
    resolve_program_on_path(program, std::env::split_paths(&path_var))
        .ok_or_else(|| "verification program not found on PATH".to_owned())
}

fn resolve_program_on_path(
    program: &str,
    paths: impl Iterator<Item = std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    paths
        .filter_map(|dir| dir.join(program).canonicalize().ok())
        .find(|canonical| is_executable_file(canonical))
}

fn command_directory(
    workspace: &str,
    directory: &str,
) -> Result<std::path::PathBuf, VerificationExecutionError> {
    let relative = std::path::Path::new(directory);
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(VerificationExecutionError::InvalidWorkspace);
    }
    let root = std::path::Path::new(workspace);
    let path = root
        .join(relative)
        .canonicalize()
        .map_err(|_| VerificationExecutionError::InvalidWorkspace)?;
    if !path.starts_with(root) || !path.is_dir() {
        return Err(VerificationExecutionError::InvalidWorkspace);
    }
    Ok(path)
}

fn canonical_workspace(workspace: &std::path::Path) -> Result<String, VerificationExecutionError> {
    let canonical = workspace
        .canonicalize()
        .map_err(|_| VerificationExecutionError::InvalidWorkspace)?;
    if !canonical.is_absolute() || !canonical.is_dir() {
        return Err(VerificationExecutionError::InvalidWorkspace);
    }
    canonical
        .to_str()
        .map(str::to_owned)
        .ok_or(VerificationExecutionError::InvalidWorkspace)
}

#[derive(Debug)]
enum ChildStatus {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

struct ChildOutcome {
    status: ChildStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl ChildOutcome {
    fn with_capture(status: ChildStatus, stdout: StreamCapture, stderr: StreamCapture) -> Self {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        Self {
            status,
            stdout: stdout.finish(deadline),
            stderr: stderr.finish(deadline),
        }
    }
}

struct StreamCapture {
    prefix: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    finished: std::sync::mpsc::Receiver<()>,
}

impl StreamCapture {
    fn start(mut pipe: Option<impl std::io::Read + Send + 'static>, cap: u64) -> Self {
        let (done, finished) = std::sync::mpsc::channel();
        let prefix = std::sync::Arc::new(std::sync::Mutex::new(Some(Vec::new())));
        let output = prefix.clone();
        std::thread::spawn(move || {
            if let Some(pipe) = pipe.as_mut() {
                let mut chunk = [0u8; 8192];
                while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                    let mut locked = output
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(retained) = locked.as_mut() else {
                        break;
                    };
                    let room = cap.saturating_sub(retained.len() as u64) as usize;
                    retained.extend_from_slice(&chunk[..read.min(room)]);
                }
            }
            let _ = done.send(());
        });
        Self { prefix, finished }
    }

    fn finish(self, deadline: std::time::Instant) -> Vec<u8> {
        let _ = self
            .finished
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
        self.prefix
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_default()
    }
}

/// Waits for the child up to `timeout` or until `cancel` reports
/// cancelled, draining both pipes on
/// detached threads (sequential reads could deadlock once a pipe
/// fills) while retaining only the first `cap` bytes per stream. On
/// timeout or cancel the child tree is killed and reaped; the drain threads are NOT
/// joined because orphaned grandchildren may hold the pipes open —
/// output collected within a short grace still lands in the
/// signal-exit evidence record, the rest is dropped.
fn wait_bounded(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
    cap: u64,
    cancel: Option<&CancelCheck>,
) -> ChildOutcome {
    let stdout = StreamCapture::start(child.stdout.take(), cap);
    let stderr = StreamCapture::start(child.stderr.take(), cap);
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match runner::try_wait_process_tree(child) {
            Ok(Some(status)) => break ChildStatus::Exited(status),
            Ok(None) => {
                if cancel.is_some_and(CancelCheck::is_cancelled) {
                    runner::kill_process_tree(child);
                    break ChildStatus::Cancelled;
                }
                if std::time::Instant::now() >= deadline {
                    runner::kill_process_tree(child);
                    break ChildStatus::TimedOut;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => {
                runner::kill_process_tree(child);
                break ChildStatus::TimedOut;
            }
        }
    };
    runner::kill_process_tree(child);
    ChildOutcome::with_capture(status, stdout, stderr)
}

fn digest_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn digest_text(text: &str) -> String {
    digest_bytes(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification_levels::{derive_commands, Ecosystem, VerificationLevel};

    #[cfg(unix)]
    #[test]
    fn capture_at_the_deadline_preserves_success_and_observed_bytes_without_eof() {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(0);
        let (not_finished_yet, finished) = std::sync::mpsc::channel();
        let stdout = StreamCapture {
            prefix: std::sync::Arc::new(std::sync::Mutex::new(Some(b"observed".to_vec()))),
            finished,
        };
        let stderr = StreamCapture::start(None::<std::io::Empty>, 1024);
        let outcome = ChildOutcome::with_capture(ChildStatus::Exited(status), stdout, stderr);
        drop(not_finished_yet);
        assert!(matches!(outcome.status, ChildStatus::Exited(status) if status.success()));
        assert_eq!(outcome.stdout, b"observed");
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_exit_does_not_wait_for_pipe_holding_descendants() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 3 & exit 0"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let outcome = wait_bounded(&mut child, std::time::Duration::from_secs(5), 1024, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(matches!(outcome.status, ChildStatus::Exited(status) if status.success()));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_stops_descendants_before_they_can_write() {
        use std::os::unix::process::CommandExt;
        let marker = std::env::temp_dir().join(format!(
            "runlith-verifier-descendant-{}",
            std::process::id()
        ));
        let mut child = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "(sleep 0.3; printf leaked > \"$1\") & sleep 3",
                "fixture",
            ])
            .arg(&marker)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let outcome = wait_bounded(&mut child, std::time::Duration::from_millis(50), 1024, None);
        assert!(matches!(outcome.status, ChildStatus::TimedOut));
        std::thread::sleep(std::time::Duration::from_millis(400));
        let leaked = marker.exists();
        let _ = std::fs::remove_file(&marker);
        assert!(!leaked);
    }

    fn plan_with(
        ecosystem: Ecosystem,
        level: VerificationLevel,
        commands: Vec<VerificationCommand>,
    ) -> VerificationPlan {
        VerificationPlan {
            level,
            ecosystem,
            scope: vec!["src/main.rs".to_owned()],
            commands,
        }
    }

    #[test]
    fn derived_commands_validate() {
        for level in [
            VerificationLevel::V1,
            VerificationLevel::V2,
            VerificationLevel::V3,
        ] {
            let commands = derive_commands(Ecosystem::Cargo, level);
            assert!(!commands.is_empty());
            validate_plan_commands(&plan_with(Ecosystem::Cargo, level, commands)).unwrap();
        }
        validate_plan_commands(&plan_with(Ecosystem::Cargo, VerificationLevel::V0, vec![]))
            .unwrap();
    }

    #[test]
    fn non_derived_commands_refuse() {
        let smuggled = VerificationCommand {
            directory: String::new(),
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), "evil".to_owned()],
        };
        assert!(matches!(
            validate_plan_commands(&plan_with(
                Ecosystem::Cargo,
                VerificationLevel::V2,
                vec![smuggled]
            )),
            Err(PlanRefusal::NotDerived { .. })
        ));
        // Exact argv: appended or swapped args refuse even for the right program.
        let tampered = VerificationCommand {
            directory: String::new(),
            program: "cargo".to_owned(),
            args: vec![
                "test".to_owned(),
                "--locked".to_owned(),
                "--".to_owned(),
                "evil".to_owned(),
            ],
        };
        assert!(matches!(
            validate_plan_commands(&plan_with(
                Ecosystem::Cargo,
                VerificationLevel::V2,
                vec![tampered]
            )),
            Err(PlanRefusal::NotDerived { .. })
        ));
        // V0 and unknown ecosystems derive nothing: any command refuses.
        let any = VerificationCommand {
            directory: String::new(),
            program: "cargo".to_owned(),
            args: vec!["check".to_owned()],
        };
        assert!(validate_plan_commands(&plan_with(
            Ecosystem::Cargo,
            VerificationLevel::V0,
            vec![any.clone()]
        ))
        .is_err());
        assert!(validate_plan_commands(&plan_with(
            Ecosystem::Unknown,
            VerificationLevel::V2,
            vec![any]
        ))
        .is_err());
    }
}
#[cfg(unix)]
#[test]
fn path_lookup_skips_a_non_executable_before_a_valid_tool() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("runlith-verifier-path-{}", std::process::id()));
    let first = dir.join("first");
    let second = dir.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    for (path, mode) in [(&first, 0o644), (&second, 0o755)] {
        let candidate = path.join("tool");
        std::fs::write(&candidate, b"fixture").unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let expected = second.join("tool").canonicalize().unwrap();
    let resolved = resolve_program_on_path("tool", [first, second].into_iter());
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(resolved, Some(expected));
}
