//! `agentd` G2 control server: secure endpoint ownership, OS peer
//! authentication (ADR-0020), accept loop, handshake/ping via
//! `ipc-control`, version-gated business dispatch (ADR-0021), and graceful
//! shutdown.
//!
//! Daemon process lifecycle + control-server integration plus the G2
//! composition root (database-path resolver → `storage-sqlite` open and
//! migrations → trusted `TaskService` → bounded business dispatcher).
//! No providers, Runner, Memory, Context, Policy Engine (G6),
//! Execution/Attempt/Session runtimes, or AI of any kind. Internal
//! process-lifecycle state below is NOT Task lifecycle state.
//!
//! Connection pipeline: transport → OS-authenticated peer → handshake →
//! READY → (v1 only) typed business dispatch. Peer authentication is
//! connection-local and never durable. Business dispatch never bypasses
//! the trusted application service: `agentd` owns composition, never
//! business rules.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use app_services::{
    background_service::BackgroundService, org_service::OrgService, worker_service::WorkerService,
    ApprovalService, FinderService, HumanDecisionService, MemoryService, SystemClock, TaskService,
};
use bytes::BytesMut;
#[cfg(all(unix, test))]
use ipc_control::{ClientConfig, ClientSession};
use ipc_control::{ControlError, ReadyRequest, ServerConfig, ServerSession};
#[cfg(unix)]
use ipc_transport::TransportResult;
use ipc_transport::{
    same_local_principal, FramedTransport, PeerIdentity, TransportError, MAX_CONTROL_CLIENTS,
};
use tokio::io::{AsyncRead, AsyncWrite};

pub mod approval;
#[cfg(target_os = "macos")]
mod candidate_authorization;
#[cfg(target_os = "macos")]
mod candidate_helper;
pub mod data_dir;
pub mod dispatch;
pub mod execution;
pub mod finder;
pub mod human_decision;
mod list_page;
pub mod memory;
pub mod org;
pub mod planning;
#[cfg(unix)]
mod process_security;
mod provider_credential;
pub mod routine;
#[cfg(all(test, unix))]
mod service_lock_scope_tests;
#[cfg(all(test, unix))]
mod shutdown_singleton_tests;
pub mod startup_log;
#[cfg(unix)]
mod termination;
mod user_presence;
#[cfg(test)]
mod user_presence_dispatch_tests;
pub mod vault;
pub mod widget;
pub mod worker;

#[doc(hidden)]
pub fn run_candidate_helper(args: &[String]) -> std::process::ExitCode {
    #[cfg(target_os = "macos")]
    {
        if let Err(error) = harden_process() {
            eprintln!("agentd: {error}");
            return std::process::ExitCode::FAILURE;
        }
        candidate_helper::run(args)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
        std::process::ExitCode::FAILURE
    }
}

pub use data_dir::{resolve_data_dir, resolve_database_path};
#[cfg(unix)]
#[doc(hidden)]
pub use process_security::harden as harden_process;

#[cfg(unix)]
use ipc_transport::platform::unix::{
    bind_server, current_uid, ensure_runtime_dir, inspect_endpoint, remove_endpoint_if_unchanged,
    resolve_endpoint, snapshot_endpoint, EndpointState, UnixEndpoint,
};
#[cfg(windows)]
use ipc_transport::platform::windows::PipeListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// G1 daemon lifecycle errors. Local taxonomy only; never in Protobuf.
#[derive(Debug)]
pub enum DaemonError {
    /// Byte transport/framing/endpoint failure (preserved, not flattened).
    Transport(TransportError),
    /// Control-protocol failure (preserved, not flattened).
    Control(ControlError),
    /// Endpoint admission failed: insecure, unexpected, or foreign object.
    /// Never degraded, never bypassed.
    EndpointSecurity(String),
    /// Endpoint path unusable without a security implication.
    InvalidEndpoint(String),
    /// Another live daemon owns the canonical endpoint.
    AlreadyRunning,
    /// OS peer authentication denied the connection: identity mismatch.
    /// The connection is closed with no handshake, no READY, no mutation.
    PeerDenied,
    /// Durable storage failure: open, migration, or data-directory fault.
    /// The daemon fails clearly rather than serving without its database
    /// or silently creating an alternate one elsewhere.
    Storage(storage_sqlite::StorageError),
    RoutineReconciliation(background::model::BackgroundError),
    /// Canonical data path unusable (missing home, unsafe directory,
    /// relative override, non-directory object). Fail closed, no fallback
    /// to /tmp, the working directory, or an in-memory database.
    DataDir(String),
    /// OS/runtime I/O failure.
    Io(io::Error),
}

/// Convenience alias for daemon operations.
pub type DaemonResult<T> = Result<T, DaemonError>;

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "daemon transport failure: {error}"),
            Self::Control(error) => write!(f, "daemon protocol failure: {error}"),
            Self::EndpointSecurity(detail) => {
                write!(f, "daemon endpoint security failure: {detail}")
            }
            Self::InvalidEndpoint(detail) => write!(f, "daemon invalid endpoint: {detail}"),
            Self::AlreadyRunning => write!(f, "daemon already running (endpoint owned)"),
            Self::PeerDenied => write!(f, "peer authentication denied (identity mismatch)"),
            Self::Storage(error) => write!(f, "daemon storage failure: {error}"),
            Self::RoutineReconciliation(error) => {
                write!(f, "daemon routine reconciliation failed: {error}")
            }
            Self::DataDir(detail) => write!(f, "daemon data directory failure: {detail}"),
            Self::Io(error) => write!(f, "daemon I/O failure: {error}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Control(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::RoutineReconciliation(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<storage_sqlite::StorageError> for DaemonError {
    fn from(error: storage_sqlite::StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<TransportError> for DaemonError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<ControlError> for DaemonError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

impl From<io::Error> for DaemonError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Daemon configuration: protocol behavior plus the durable database
/// composition. `database_path = None` is the control-only mode (G1
/// behavior and existing tests): v1 business and v2 execution requests
/// answer with a typed unavailable error and never touch storage.
/// Production always sets a path via [`DaemonConfig::with_database`].
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Handshake negotiation parameters.
    pub server_config: ServerConfig,
    /// Durable database file. The daemon owns the store lifecycle built
    /// on it; `agentctl` never opens SQLite directly.
    pub database_path: Option<PathBuf>,
    /// Composition-owned provider executable override. `None` resolves
    /// `claude` via `PATH` at `run` time; `Some` pins an explicit binary
    /// (tests inject fixture doubles). Never client-supplied.
    pub provider_executable: Option<PathBuf>,
    /// Turns SIGTERM, SIGHUP and SIGINT into the orderly stop (unix). Set by
    /// the canonical [`run`] entry only, so in-process test daemons never
    /// take over the host process's signal dispositions.
    handle_termination_signals: bool,
    user_presence: Arc<user_presence::UserPresence>,
}

impl DaemonConfig {
    /// Accepted G1 daemon configuration: protocol 0, no database.
    pub fn g1_default() -> Self {
        Self {
            server_config: ServerConfig::g1_default(),
            database_path: None,
            provider_executable: None,
            handle_termination_signals: false,
            user_presence: Arc::new(user_presence::UserPresence::system()),
        }
    }

    /// G2 daemon configuration (ADR-0021): protocols `[0, 1]` with the
    /// durable database at `path`. Old `[0]` clients negotiate 0 and keep
    /// the G1 surface; new `[0, 1]` clients negotiate 1 for business IPC.
    pub fn with_database(path: impl Into<PathBuf>) -> Self {
        Self {
            server_config: ServerConfig::g2_default(),
            database_path: Some(path.into()),
            provider_executable: None,
            handle_termination_signals: false,
            user_presence: Arc::new(user_presence::UserPresence::system()),
        }
    }

    /// G5 daemon configuration (TASK-0047): protocols `[0, 1, 2]` with
    /// the durable database at `path`, enabling the execution surface
    /// (`run`/`status`/`cancel`) through the real-provider composition.
    /// Production default from TASK-0047 on; G11 negotiates through v10
    /// (TASK-0193 routine rollout) while preserving every older surface.
    pub fn with_execution(path: impl Into<PathBuf>) -> Self {
        Self {
            server_config: ServerConfig::g17_default(),
            database_path: Some(path.into()),
            provider_executable: None,
            handle_termination_signals: false,
            user_presence: Arc::new(user_presence::UserPresence::system()),
        }
    }

    /// Pins the provider executable for this daemon (test seam for
    /// fixture doubles; production leaves `None` for `PATH` resolution).
    #[must_use]
    pub fn with_provider_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.provider_executable = Some(executable.into());
        self
    }

    /// Enables SIGTERM/SIGHUP/SIGINT handling: each becomes the orderly
    /// stop that cancels and reaps in-flight provider runs. The canonical
    /// [`run`] entry applies this itself.
    #[cfg(unix)]
    #[must_use]
    fn with_termination_signals(mut self) -> Self {
        self.handle_termination_signals = true;
        self
    }

    #[cfg(test)]
    fn with_test_user_presence(
        mut self,
        authenticate: fn(&str) -> Result<(), user_presence::Error>,
    ) -> Self {
        self.user_presence = Arc::new(user_presence::UserPresence::for_test(authenticate));
        self
    }

    #[cfg(feature = "test-support")]
    pub fn with_confirmed_user_presence_for_tests(mut self) -> Self {
        self.user_presence = Arc::new(user_presence::UserPresence::for_test(|_| Ok(())));
        self
    }
}

/// Shared trusted business service for the serve loop. One store, one
/// connection, guarded by an async mutex: connections stay sequential
/// per session (one in flight) while concurrent sessions serialize
/// through the single SQLite connection.
pub type BusinessHandle = Arc<tokio::sync::Mutex<TaskService>>;

/// Shared trusted G6 approval service. It owns a separate short-lived SQLite
/// connection over the same canonical database file as the other contexts.
pub type ApprovalHandle = Arc<tokio::sync::Mutex<ApprovalService<SystemClock>>>;
pub type HumanDecisionHandle = Arc<tokio::sync::Mutex<HumanDecisionService<SystemClock>>>;

/// Shared trusted G9 finder service. Stateless and `Sync`: no mutex,
/// no database — every handle and token is self-describing, so pages
/// and reopens serve from any connection concurrently.
pub type FinderHandle = Arc<FinderService>;

/// Shared trusted G10 memory service over its own SQLite connection.
pub type MemoryHandle = Arc<tokio::sync::Mutex<MemoryService<storage_sqlite::SqliteStore>>>;

/// Shared trusted G11 background service over its own SQLite connection.
pub type RoutineHandle = Arc<tokio::sync::Mutex<BackgroundService<storage_sqlite::SqliteStore>>>;

/// Shared trusted G12 worker service over its own SQLite connection.
pub type WorkerHandle = Arc<tokio::sync::Mutex<WorkerService<storage_sqlite::SqliteStore>>>;

/// Shared trusted G13 org service over its own SQLite connection.
pub type OrgHandle = Arc<tokio::sync::Mutex<OrgService<storage_sqlite::SqliteStore>>>;

#[derive(Clone)]
struct ConnectionServices {
    user_presence: Arc<user_presence::UserPresence>,
    business: Option<BusinessHandle>,
    execution: Option<execution::ExecutionHandle>,
    approval: Option<ApprovalHandle>,
    human_decision: Option<HumanDecisionHandle>,
    vault: Option<vault::VaultHandle>,
    finder: FinderHandle,
    memory: Option<MemoryHandle>,
    routine: Option<RoutineHandle>,
    worker: Option<WorkerHandle>,
    org: Option<OrgHandle>,
    widget: Option<widget::WidgetHandle>,
}

/// Terminal outcome of a daemon run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// A post-handshake `ShutdownRequest` drove the accepted sequence:
    /// stop admission, acknowledge, wind down, release endpoint, exit.
    ShutdownCompleted {
        /// Control connections served during this run.
        connections_served: u64,
    },
}

/// Per-connection outcome. Malformed/invalid sessions end the connection,
/// never the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionOutcome {
    /// This connection requested shutdown; daemon wind-down follows.
    ShutdownInitiated,
    /// Connection ended without shutdown (close, violation, timeout).
    Ended,
}

/// Opens the durable business service for a database-backed daemon:
/// validates (creating, 0700) the data directory, opens and migrates the
/// SQLite store, and wraps it in the trusted application service. Any
/// failure — missing home, unsafe directory, permission denied, future
/// schema, corrupt migration state — fails the daemon startup clearly:
/// no silent alternate database, no /tmp fallback, no in-memory
/// substitute, no serving business IPC without durable state.
fn open_business_service(config: &DaemonConfig) -> Result<Option<BusinessHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    let parent = path.parent().ok_or_else(|| {
        DaemonError::DataDir(format!(
            "database path {} has no parent directory",
            path.display()
        ))
    })?;
    data_dir::ensure_data_dir(parent)?;
    let store = storage_sqlite::SqliteStore::open(path)?;
    let mut service = TaskService::attach(store, app_services::SystemClock);
    // F1: recover tasks stranded mid-chain by a prior crash before serving.
    let report = service
        .reconcile_stranded()
        .map_err(|error| DaemonError::DataDir(format!("stranded-task sweep failed: {error}")))?;
    for id in &report.routed {
        eprintln!("agentd: routed stranded task {id} SUBMITTED -> AWAITING_REVIEW");
    }
    for interrupted in &report.interrupted {
        eprintln!(
            "agentd: attempt {} of execution {} (task {}) was left open by a dead daemon; \
             concluded FAILED as interrupted and the task parked BLOCKED",
            interrupted.attempt_id, interrupted.execution_id, interrupted.task_id,
        );
    }
    for (id, state) in &report.needs_operator {
        eprintln!("agentd: task {id} is stranded in {state}; operator action required");
    }
    for (id, error) in &report.failed {
        eprintln!("agentd: recovery refused for task {id}; operator action required: {error}");
    }
    Ok(Some(Arc::new(tokio::sync::Mutex::new(service))))
}

/// Opens the execution composition for a database-backed daemon: shares
/// the database path (services open their own short-lived connections
/// per operation) plus a fresh cancel registry, process tracker, and the
/// configured provider executable override. No I/O: the managed workspace
/// root is ensured per `run`. Control-only daemons (`None` database)
/// get no execution composition — execution requests answer typed
/// unavailable, exactly like business requests.
fn open_execution(
    config: &DaemonConfig,
    vault: Option<&vault::VaultHandle>,
) -> Option<execution::ExecutionHandle> {
    config.database_path.as_ref().map(|db| {
        let composition =
            execution::ExecutionComposition::new(db.clone(), config.provider_executable.clone());
        #[cfg(target_os = "macos")]
        let composition = composition.pin_candidate_evaluator();
        Arc::new(match vault {
            Some(vault) => composition.with_vault(vault.clone()),
            None => composition,
        })
    })
}

/// ADR-0039: the operator vault lives beside the database and is shared by
/// `vault_core` and brokered provider launches; control-only daemons have
/// none.
fn open_vault(config: &DaemonConfig) -> Option<vault::VaultHandle> {
    vault::vault_path(config.database_path.as_deref()).map(vault::open_handle)
}

fn open_approval_service(config: &DaemonConfig) -> Result<Option<ApprovalHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    Ok(Some(Arc::new(tokio::sync::Mutex::new(
        ApprovalService::open(path, SystemClock).map_err(|error| match error {
            app_services::ServiceError::Storage(storage) => DaemonError::Storage(storage),
            other => DaemonError::DataDir(format!("approval service startup failed: {other}")),
        })?,
    ))))
}

/// Opens the finder composition: snapshot-indexed engine plus Git
/// revision backend behind the trusted service, with INV-008
/// redaction on all display bytes. No database, no provider — always
/// present, including on control-only daemons.
fn open_finder() -> FinderHandle {
    let revision: Arc<dyn repo_finder::RepoRevisionPort> = Arc::new(git_cli::GitCli::new());
    let engine = Arc::new(finder_local::IndexedFinder::new(revision.clone()));
    let search: Arc<dyn repo_finder::RepoSearchPort> = engine.clone();
    let read: Arc<dyn repo_finder::RepoReadPort> = engine;
    Arc::new(
        FinderService::new(search, read, revision)
            .with_filter(Arc::new(app_services::RedactingFilter)),
    )
}

fn open_routine_service(config: &DaemonConfig) -> Result<Option<RoutineHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    let store = storage_sqlite::SqliteStore::open(path)?;
    let mut service = BackgroundService::new(store);
    // Restart reconciliation (ADR-0045 B-9): runs left RUNNING by a
    // dead daemon become INTERRUPTED, never silently re-executed.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    service
        .reconcile(now)
        .map_err(DaemonError::RoutineReconciliation)?;
    Ok(Some(Arc::new(tokio::sync::Mutex::new(service))))
}

fn open_worker_service(config: &DaemonConfig) -> Result<Option<WorkerHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    let store = storage_sqlite::SqliteStore::open(path)?;
    Ok(Some(Arc::new(tokio::sync::Mutex::new(WorkerService::new(
        store,
    )))))
}

fn open_org_service(config: &DaemonConfig) -> Result<Option<OrgHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    let store = storage_sqlite::SqliteStore::open(path)?;
    Ok(Some(Arc::new(tokio::sync::Mutex::new(OrgService::new(
        store,
    )))))
}

fn open_memory_service(config: &DaemonConfig) -> Result<Option<MemoryHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    let store = storage_sqlite::SqliteStore::open(path)?;
    Ok(Some(Arc::new(tokio::sync::Mutex::new(MemoryService::new(
        store,
    )))))
}

fn open_human_decision_service(
    config: &DaemonConfig,
) -> Result<Option<HumanDecisionHandle>, DaemonError> {
    let Some(path) = config.database_path.as_ref() else {
        return Ok(None);
    };
    Ok(Some(Arc::new(tokio::sync::Mutex::new(
        HumanDecisionService::open(path).map_err(|error| match error {
            app_services::ServiceError::Storage(storage) => DaemonError::Storage(storage),
            other => {
                DaemonError::DataDir(format!("human decision service startup failed: {other}"))
            }
        })?,
    ))))
}

/// Local authentication policy (ADR-0020 §12, §13): the peer is allowed
/// only when its OS identity is the same local principal as the daemon's.
/// Shared by the Unix and Windows admission paths so exactly one policy
/// exists. `client_kind`, PID, names, and paths never enter this decision.
pub(crate) fn authorize_peer(
    daemon: &PeerIdentity,
    peer: &PeerIdentity,
) -> Result<(), DaemonError> {
    if same_local_principal(daemon, peer) {
        Ok(())
    } else {
        Err(DaemonError::PeerDenied)
    }
}

async fn blocking_service<S, R>(
    handle: &Arc<tokio::sync::Mutex<S>>,
    operation: impl FnOnce(&mut S) -> R + Send + 'static,
) -> Result<R, tokio::task::JoinError>
where
    S: Send + 'static,
    R: Send + 'static,
{
    let mut service = handle.clone().lock_owned().await;
    tokio::task::spawn_blocking(move || operation(&mut service)).await
}

/// Daemon-resolved facts of the task a Run request names (ADR-0050
/// amendment): a one-line summary for the OS dialog plus a digest of the
/// authority-bearing fields, re-read after confirmation so the approved
/// snapshot is the one that runs.
async fn run_task_snapshot(
    business: &Option<BusinessHandle>,
    task_id: &str,
) -> Result<(String, String), (ipc_contracts::proto::BusinessErrorCode, &'static str)> {
    use ipc_contracts::proto::BusinessErrorCode;
    let unavailable = (
        BusinessErrorCode::Internal,
        "task snapshot is unavailable for confirmation",
    );
    let handle = business.as_ref().ok_or(unavailable)?;
    let id = task_domain::TaskId::new(task_id.to_owned())
        .map_err(|_| (BusinessErrorCode::InvalidArgument, "invalid task id"))?;
    blocking_service(handle, move |service| {
        let task = service
            .get_task(&id)
            .map_err(|_| unavailable)?
            .ok_or((BusinessErrorCode::NotFound, "task does not exist"))?;
        let facts = task.snapshot();
        let objective: String = facts.objective.chars().take(80).collect();
        let summary = format!(
            "{objective:?}, risk {}, {} scope path(s)",
            facts.risk.as_deref().unwrap_or("unset"),
            facts.allowed_paths.len()
        );
        let digest = format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{}",
            facts.objective,
            facts.state,
            facts.allowed_paths,
            facts.acceptance,
            facts.risk,
            facts.requires_workspace_change
        );
        Ok((summary, digest))
    })
    .await
    .map_err(|_| unavailable)?
}

async fn confirm_operation(
    presence: Arc<user_presence::UserPresence>,
    reason: String,
) -> Result<(), user_presence::Error> {
    tokio::task::spawn_blocking(move || presence.confirm(&reason))
        .await
        .unwrap_or(Err(user_presence::Error::Unavailable))
}

/// Serves one authenticated stream: handshake, then the READY loop. Ping
/// is answered inside `ipc-control`; shutdown is acknowledged and
/// surfaced; version-1 business requests dispatch through the shared
/// trusted service with typed responses; version-2 execution requests
/// dispatch through the shared execution composition (`run` commits its
/// durable entry synchronously and continues in a detached background
/// thread — the connection never carries the provider session).
///
/// `prefetched` carries a frame read before authentication (Windows
/// first-frame staging): it is interpreted here only because the caller
/// already authenticated the peer. `None` reads the handshake live.
async fn serve_connection<S>(
    stream: S,
    config: &ServerConfig,
    services: ConnectionServices,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    prefetched: Option<BytesMut>,
) -> ConnectionOutcome
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ServerSession::new(FramedTransport::new(stream), config.clone());
    let mut shutting_down = shutdown_tx.subscribe();
    if *shutting_down.borrow() {
        return ConnectionOutcome::Ended;
    }
    let handshake = tokio::select! {
        biased;
        _ = shutting_down.changed() => return ConnectionOutcome::Ended,
        result = tokio::time::timeout(Duration::from_secs(5), async { match prefetched {
        Some(frame) => session.run_handshake_from_frame(frame).await,
        None => session.run_handshake().await,
        } }) => match result { Ok(result) => result, Err(_) => return ConnectionOutcome::Ended },
    };
    let Ok(handshake) = handshake else {
        return ConnectionOutcome::Ended;
    };
    let list_pages = handshake
        .accepted_capabilities
        .iter()
        .any(|capability| capability == ipc_contracts::TASK_LIST_PAGES_V1);
    loop {
        let next = tokio::select! {
            biased;
            _ = shutting_down.changed() => return ConnectionOutcome::Ended,
            next = session.next_request() => next,
        };
        match next {
            Ok(ReadyRequest::Ping) => continue,
            Ok(ReadyRequest::Shutdown) => {
                if let Err(error) = confirm_operation(
                    services.user_presence.clone(),
                    "stop the Runlith daemon and cancel its active runs".to_owned(),
                )
                .await
                {
                    if session
                        .respond_shutdown_denied(error.cause())
                        .await
                        .is_err()
                    {
                        return ConnectionOutcome::Ended;
                    }
                    continue;
                }
                // Acknowledge best-effort, then initiate shutdown even if
                // the acknowledgement itself failed to flush.
                let _ = session.respond_shutdown().await;
                let _ = shutdown_tx.send(true);
                return ConnectionOutcome::ShutdownInitiated;
            }
            Ok(ReadyRequest::Business(request)) => {
                let paged = ipc_contracts::is_paged_list_request(&request);
                if paged && !list_pages {
                    let response = ipc_contracts::proto::TaskCoreResponse {
                        payload: Some(ipc_contracts::proto::task_core_response::Payload::Error(
                            ipc_contracts::proto::BusinessError {
                                code: ipc_contracts::proto::BusinessErrorCode::UnsupportedProtocol
                                    as i32,
                                message: "task-list-pages-v1 was not negotiated".to_owned(),
                            },
                        )),
                    };
                    if session.respond_business(response).await.is_err() {
                        return ConnectionOutcome::Ended;
                    }
                    continue;
                }
                let response = match &services.business {
                    Some(handle) => {
                        // The policy fingerprint spawns the provider CLI
                        // (up to 10 s): derive it before the business mutex
                        // is taken so a slow probe stalls only this request.
                        let current_policy = dispatch::current_policy_fingerprint(
                            &request,
                            services.execution.clone(),
                        )
                        .await;
                        let Ok(response) = blocking_service(handle, move |service| {
                            dispatch::dispatch(service, request, current_policy.as_deref())
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => dispatch::unavailable(),
                };
                if session.respond_business(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Execution(request)) => {
                use ipc_contracts::proto::BusinessErrorCode;
                if services.execution.is_some() {
                    let run_task = match request.payload.as_ref() {
                        Some(ipc_contracts::proto::execution_core_request::Payload::Run(run)) => {
                            Some(run.task_id.clone())
                        }
                        _ => None,
                    };
                    let confirmation = match user_presence::execution_reason(&request) {
                        Ok(Some(mut reason)) => {
                            async {
                                let before = match &run_task {
                                    Some(id) => {
                                        Some(run_task_snapshot(&services.business, id).await?)
                                    }
                                    None => None,
                                };
                                if let Some((summary, _)) = &before {
                                    reason = format!("{reason}: {summary}");
                                }
                                confirm_operation(services.user_presence.clone(), reason)
                                    .await
                                    .map_err(|error| {
                                        (BusinessErrorCode::UserPresenceRequired, error.cause())
                                    })?;
                                if let (Some((_, digest)), Some(id)) = (before, &run_task) {
                                    let after = run_task_snapshot(&services.business, id).await;
                                    if !after.is_ok_and(|(_, current)| current == digest) {
                                        return Err((
                                            BusinessErrorCode::Conflict,
                                            "task changed while awaiting confirmation",
                                        ));
                                    }
                                }
                                Ok(())
                            }
                            .await
                        }
                        Ok(None) => Ok(()),
                        Err(message) => Err((BusinessErrorCode::InvalidArgument, message)),
                    };
                    if let Err((code, message)) = confirmation {
                        if session
                            .respond_execution(execution::exec_error(code, message))
                            .await
                            .is_err()
                        {
                            return ConnectionOutcome::Ended;
                        }
                        continue;
                    }
                }
                let (response, job) = match &services.execution {
                    Some(composition) => {
                        let composition = composition.clone();
                        let Ok(result) = tokio::task::spawn_blocking(move || {
                            execution::dispatch_execution(&composition, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        result
                    }
                    None => (execution::execution_unavailable(), None),
                };
                // Retained by design (F17, see `execution::run_background`):
                // the serve loop never blocks on provider time, but the
                // handle is kept in the composition registry; on daemon
                // shutdown wind-down cancels in-flight runs first and
                // then joins them, so runs conclude their bookkeeping
                // through the cancel path instead of dying mid-write.
                // A spawn failure is reported honestly with the
                // committed execution named.
                let response = match job {
                    Some(job) => {
                        let id = job.work_execution_id();
                        let owner = job.owner_token();
                        let composition = services
                            .execution
                            .clone()
                            .expect("job exists only with execution composition");
                        match composition.spawn_background(job) {
                            Ok(()) => response,
                            Err(_) => execution::abort_start(&composition, &id, owner),
                        }
                    }
                    None => response,
                };
                if session.respond_execution(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Policy(request)) => {
                let response = match &services.approval {
                    Some(handle) => {
                        let Ok(response) = blocking_service(handle, move |service| {
                            approval::dispatch(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => approval::unavailable(),
                };
                if session.respond_policy(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::HumanDecision(request)) => {
                let negotiated = session.negotiated_version().unwrap_or(0);
                let response = match &services.human_decision {
                    Some(handle) => match &services.business {
                        Some(business) => {
                            let tasks = business.clone().lock_owned().await;
                            let mut service = handle.clone().lock_owned().await;
                            let Ok(response) = tokio::task::spawn_blocking(move || {
                                human_decision::dispatch(
                                    &mut service,
                                    Some(&tasks),
                                    request,
                                    negotiated,
                                )
                            })
                            .await
                            else {
                                return ConnectionOutcome::Ended;
                            };
                            response
                        }
                        None => {
                            let Ok(response) = blocking_service(handle, move |service| {
                                human_decision::dispatch(service, None, request, negotiated)
                            })
                            .await
                            else {
                                return ConnectionOutcome::Ended;
                            };
                            response
                        }
                    },
                    None => human_decision::unavailable(),
                };
                if session.respond_human_decision(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Planning(request)) => {
                {
                    let refusal = match user_presence::planning_reason(&request) {
                        Ok(Some(reason)) => {
                            confirm_operation(services.user_presence.clone(), reason)
                                .await
                                .err()
                                .map(|error| planning::presence_refusal(error.cause()))
                        }
                        Ok(None) => None,
                        Err(message) => Some(planning::invalid_argument(message)),
                    };
                    if let Some(response) = refusal {
                        if session.respond_planning(response).await.is_err() {
                            return ConnectionOutcome::Ended;
                        }
                        continue;
                    }
                }
                // No shared service mutex is held here: the planner call and
                // the provider probe behind it last up to minutes, and a held
                // human-decision or business mutex would stall every other
                // request class for that long.
                let response = match (&services.execution, &services.human_decision) {
                    (Some(composition), Some(_)) => {
                        let composition = composition.clone();
                        let Ok(response) = tokio::task::spawn_blocking(move || {
                            planning::dispatch_control(&composition, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    _ => planning::unavailable(),
                };
                if session.respond_planning(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::TaskAuthoring(request)) => {
                let response = match &services.business {
                    Some(handle) => {
                        let Ok(response) = blocking_service(handle, move |service| {
                            dispatch::dispatch_task_authoring(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => dispatch::task_authoring_unavailable(),
                };
                if session.respond_task_authoring(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Finder(request)) => {
                // Scans are seconds-long filesystem work: off the serve
                // loop onto the blocking pool (safe on either runtime
                // flavor), so other connections never stall behind one.
                let service = services.finder.clone();
                let response =
                    match tokio::task::spawn_blocking(move || finder::dispatch(&service, request))
                        .await
                    {
                        Ok(response) => response,
                        Err(_) => finder::failed(),
                    };
                if session.respond_finder(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Memory(request)) => {
                let response = match &services.memory {
                    Some(handle) => {
                        let Ok(response) = blocking_service(handle, move |service| {
                            memory::dispatch(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => memory::unavailable(),
                };
                if session.respond_memory(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Routine(request)) => {
                let response = match &services.routine {
                    Some(handle) => {
                        let confirmation = async {
                            let Some((action, id)) = routine::confirmation_target(&request)
                                .map_err(|error| routine::map_error(&error))?
                            else {
                                return Ok(None);
                            };
                            let before = blocking_service(handle, move |service| service.get(&id))
                                .await
                                .map_err(|_| routine::unavailable())?
                                .map_err(|error| routine::map_error(&error))?;
                            let reason = routine::confirmation_reason(action, &before);
                            confirm_operation(services.user_presence.clone(), reason)
                                .await
                                .map_err(|error| routine::presence_refusal(error.cause()))?;
                            Ok(Some(before))
                        }
                        .await;
                        let confirmed = match confirmation {
                            Ok(confirmed) => confirmed,
                            Err(response) => {
                                if session.respond_routine(response).await.is_err() {
                                    return ConnectionOutcome::Ended;
                                }
                                continue;
                            }
                        };
                        let Ok(response) = blocking_service(handle, move |service| {
                            if let Some(before) = confirmed {
                                match service.get(&before.id) {
                                    Ok(after) if after == before => {}
                                    Ok(_) => {
                                        return routine::map_error(
                                            &background::model::BackgroundError::Conflict(
                                                "routine changed while awaiting confirmation"
                                                    .to_owned(),
                                            ),
                                        )
                                    }
                                    Err(error) => return routine::map_error(&error),
                                }
                            }
                            routine::dispatch(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => routine::unavailable(),
                };
                if session.respond_routine(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Worker(request)) => {
                if services.worker.is_some() {
                    let confirmation = match worker::confirmation_reason(&request) {
                        Ok(Some(reason)) => {
                            confirm_operation(services.user_presence.clone(), reason)
                                .await
                                .map_err(|error| worker::presence_refusal(error.cause()))
                        }
                        Ok(None) => Ok(()),
                        Err(error) => Err(worker::map_error(&error)),
                    };
                    if let Err(response) = confirmation {
                        if session.respond_worker(response).await.is_err() {
                            return ConnectionOutcome::Ended;
                        }
                        continue;
                    }
                }
                let response = match &services.worker {
                    Some(handle) => {
                        let Ok(response) = blocking_service(handle, move |service| {
                            worker::dispatch(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => worker::unavailable(),
                };
                if session.respond_worker(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Org(request)) => {
                let response = match &services.org {
                    Some(handle) => {
                        let Ok(response) = blocking_service(handle, move |service| {
                            org::dispatch(service, request)
                        })
                        .await
                        else {
                            return ConnectionOutcome::Ended;
                        };
                        response
                    }
                    None => org::unavailable(),
                };
                if session.respond_org(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Widget(request)) => {
                {
                    if let Some(reason) = user_presence::widget_reason(&request) {
                        if let Err(error) =
                            confirm_operation(services.user_presence.clone(), reason).await
                        {
                            if session
                                .respond_widget(widget::presence_refusal(error.cause()))
                                .await
                                .is_err()
                            {
                                return ConnectionOutcome::Ended;
                            }
                            continue;
                        }
                    }
                }
                // Never blocks: the provider call runs on its own thread.
                let response = match &services.widget {
                    Some(handle) => widget::dispatch(handle, request),
                    None => widget::unavailable(),
                };
                if session.respond_widget(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Ok(ReadyRequest::Vault(request)) => {
                let response = match &services.vault {
                    Some(handle) => vault::dispatch(handle.clone(), request).await,
                    None => dispatch::vault_unavailable(),
                };
                if session.respond_vault(response).await.is_err() {
                    return ConnectionOutcome::Ended;
                }
            }
            Err(_) => return ConnectionOutcome::Ended,
        }
    }
}

/// G11 routine tick: due authorized routines run without any client
/// connected (ADR-0045). Shutdown-safe via the same watch channel.
async fn routine_tick_loop(
    handle: RoutineHandle,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                    .unwrap_or(0);
                match blocking_service(&handle, move |service| service.tick_blocked(now, user_presence::REQUIRED_CAUSE)).await {
                    Ok(Ok(runs)) if !runs.is_empty() => {
                        eprintln!("agentd: routine tick recorded {} run(s)", runs.len());
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => eprintln!("agentd: routine tick failed: {error}"),
                    Err(error) => eprintln!("agentd: routine tick task failed: {error}"),
                }
            }
        }
    }
}

/// Bounded cadence for the daemon TAKEOVER expiry tick (TASK-0177).
const TAKEOVER_EXPIRY_TICK: Duration = Duration::from_secs(1);

/// Reconciles expired ACTIVE takeovers without any service call.
/// Finishes an in-flight reconciliation before shutdown; failures are logged.
async fn takeover_expiry_loop(
    handle: HumanDecisionHandle,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(TAKEOVER_EXPIRY_TICK) => {
                match blocking_service(&handle, |service| service.reconcile_takeover_expiry(None)).await {
                    Ok(Ok(abandoned)) if !abandoned.is_empty() => {
                        eprintln!(
                            "agentd: takeover expiry abandoned {} record(s)",
                            abandoned.len()
                        );
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        eprintln!("agentd: takeover expiry reconcile failed: {error}");
                    }
                    Err(error) => eprintln!("agentd: takeover expiry task failed: {error}"),
                }
            }
        }
    }
}

/// Shared serve loop: admits authenticated streams from the accept pump
/// until a shutdown is initiated, then winds down. Each item carries an
/// optional prefetched first frame (Windows staging; `None` on Unix).
/// Admission is bounded: past [`MAX_CONTROL_CLIENTS`] the extra
/// connection is closed, never a daemon failure. Only peer-authenticated
/// streams ever arrive here — the pumps authenticate before sending.
///
/// Pre-attempt strands are reported at startup for explicit resume
/// (TASK-0054).
async fn serve_streams<S>(
    mut accepted: tokio::sync::mpsc::Receiver<(S, Option<BytesMut>)>,
    acceptor: tokio::task::JoinHandle<()>,
    config: &DaemonConfig,
    services: ConnectionServices,
) -> RunOutcome
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let vault_idle = services
        .vault
        .clone()
        .map(|handle| tokio::spawn(vault::idle_watch(handle)));
    let takeover_tick = services
        .human_decision
        .clone()
        .map(|handle| tokio::spawn(takeover_expiry_loop(handle, shutdown_rx.clone())));
    let routine_tick = services
        .routine
        .clone()
        .map(|handle| tokio::spawn(routine_tick_loop(handle, shutdown_rx.clone())));
    #[cfg(target_os = "macos")]
    let snapshot_reaper = config.database_path.clone().map(|db| {
        let mut shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(60));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = ticks.tick() => {
                        let db = db.clone();
                        if let Err(error) = tokio::task::spawn_blocking(move || execution::reap_candidate_snapshots(&db)).await {
                            eprintln!("agentd: candidate snapshot maintenance failed: {error}");
                        }
                    }
                }
            }
        })
    });
    let admissions = Arc::new(tokio::sync::Semaphore::new(MAX_CONTROL_CLIENTS));
    let mut joins = tokio::task::JoinSet::new();
    let mut connections_served: u64 = 0;
    // Installed before the first accept so a signal that arrives while the
    // loop is busy is queued, not lost to the default (immediate) death.
    #[cfg(unix)]
    let mut termination = if config.handle_termination_signals {
        match termination::TerminationSignals::install() {
            Ok(signals) => Some(signals),
            Err(error) => {
                eprintln!("agentd: cannot install termination signal handlers: {error}");
                None
            }
        }
    } else {
        None
    };

    loop {
        while let Some(result) = joins.try_join_next() {
            if let Err(error) = result {
                eprintln!(
                    "agentd: connection task failed ({})",
                    if error.is_panic() {
                        "panic"
                    } else {
                        "cancelled"
                    }
                );
            }
        }
        debug_assert!(joins.len() <= MAX_CONTROL_CLIENTS * 2);
        #[cfg(unix)]
        let termination_signal = async {
            match termination.as_mut() {
                Some(signals) => signals.recv().await,
                None => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let termination_signal = std::future::pending::<&'static str>();
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            name = termination_signal => {
                eprintln!("agentd: received {name}; winding down");
                // The background loops stop on the same flag an IPC request
                // raises; without it the wind-down below waits on them.
                let _ = shutdown_tx.send(true);
                break;
            }
            result = joins.join_next(), if !joins.is_empty() => {
                if let Some(Err(error)) = result {
                    eprintln!("agentd: connection task failed ({})", if error.is_panic() { "panic" } else { "cancelled" });
                }
            }
            next = accepted.recv() => {
                let Some((stream, prefetched)) = next else {
                    // Accept pump gone: keep serving existing sessions,
                    // retry admission shortly instead of hot-spinning.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let permit = match admissions.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => continue,
                };
                connections_served += 1;
                let sender = shutdown_tx.clone();
                let server_config = config.server_config.clone();
                let services = services.clone();
                joins.spawn(async move {
                    let _permit = permit;
                    serve_connection(stream, &server_config, services, sender, prefetched).await
                });
            }
        }
    }

    // The accept task (F19) is stopped first so the listener closes
    // before the endpoint is released.
    acceptor.abort();
    let _ = acceptor.await;
    while joins.join_next().await.is_some() {}
    if let Some(task) = vault_idle {
        task.abort();
        let _ = task.await;
    }
    if let Some(task) = takeover_tick {
        let _ = task.await;
    }
    if let Some(task) = routine_tick {
        let _ = task.await;
    }
    #[cfg(target_os = "macos")]
    if let Some(task) = snapshot_reaper {
        let _ = task.await;
    }
    if let Some(widget) = services.widget.as_ref() {
        let widget = widget.clone();
        let _ = tokio::task::spawn_blocking(move || widget.shutdown()).await;
    }
    if let Some(handle) = services.vault.as_ref() {
        vault::lock_handle(handle);
    }
    if let Some(composition) = services.execution.as_ref() {
        let composition = composition.clone();
        let _ = tokio::task::spawn_blocking(move || {
            composition.cancel_inflight_runs();
            composition.join_background_runs();
        })
        .await;
    }
    RunOutcome::ShutdownCompleted { connections_served }
}

#[cfg(unix)]
mod unix_daemon {
    use super::*;
    use ipc_transport::platform::peer::{daemon_identity, peer_identity};

    /// Source of peer identity for one accepted connection. Production
    /// composition always uses [`OsPeerSource`] (kernel credentials);
    /// tests inject fixed identities through this narrow seam. The seam
    /// can only choose *which* identity is presented — never skip the
    /// [`authorize_peer`] decision.
    pub(crate) trait PeerSource: Send + Sync {
        fn peer_of(&self, stream: &UnixStream) -> TransportResult<PeerIdentity>;
    }

    /// Production peer source: kernel socket credentials.
    #[derive(Debug, Default)]
    pub(crate) struct OsPeerSource;

    impl PeerSource for OsPeerSource {
        fn peer_of(&self, stream: &UnixStream) -> TransportResult<PeerIdentity> {
            peer_identity(stream)
        }
    }

    /// Ownership acquisition result.
    enum Acquisition {
        /// This process owns the endpoint.
        Owned(UnixListener),
        LiveDaemon,
    }

    async fn endpoint_is_stale(endpoint: &UnixEndpoint) -> Result<bool, DaemonError> {
        match tokio::time::timeout(
            Duration::from_secs(1),
            UnixStream::connect(&endpoint.socket_path),
        )
        .await
        {
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                Ok(true)
            }
            Ok(Ok(_)) | Err(_) => Ok(false),
            Ok(Err(error)) => Err(error.into()),
        }
    }

    fn lock_data_directory(config: &DaemonConfig) -> DaemonResult<Option<std::fs::File>> {
        let Some(path) = config.database_path.as_ref() else {
            return Ok(None);
        };
        let parent = path.parent().ok_or_else(|| {
            DaemonError::DataDir("database path has no parent directory".to_owned())
        })?;
        data_dir::ensure_data_dir(parent)?;
        lock_private_file(&parent.join("agentd.lock")).map(Some)
    }

    fn lock_private_file(path: &std::path::Path) -> DaemonResult<std::fs::File> {
        use rustix::fs::{open, Mode, OFlags};
        use std::fs::{File, TryLockError};
        use std::os::unix::fs::MetadataExt;

        let lock = File::from(
            open(
                path,
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(std::io::Error::from)?,
        );
        let metadata = lock.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != current_uid()
            || metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(DaemonError::EndpointSecurity(format!(
                "unsafe daemon lock file {}",
                path.display()
            )));
        }
        match lock.try_lock() {
            Ok(()) => Ok(lock),
            Err(TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Attempts to bind an endpoint whose runtime directory is already
    /// admitted. A bind race lost to another daemon maps to `LiveDaemon`.
    async fn bind_owned(endpoint: &UnixEndpoint) -> Result<Acquisition, DaemonError> {
        match bind_server(endpoint) {
            Ok(listener) => Ok(Acquisition::Owned(listener)),
            Err(TransportError::EndpointOwned { .. }) => Ok(Acquisition::LiveDaemon),
            Err(other) => Err(other.into()),
        }
    }

    /// Full safe stale-socket recovery: inspect → snapshot identity →
    /// liveness probe → remove only if unchanged → bind. Foreign-owned or
    /// non-socket nodes fail closed; a changed identity aborts removal.
    async fn recover_stale(endpoint: &UnixEndpoint) -> Result<Acquisition, DaemonError> {
        let snapshot = match snapshot_endpoint(&endpoint.socket_path) {
            Ok(snapshot) => snapshot,
            // Vanished between inspection and snapshot: try a fresh bind.
            Err(_) => return bind_owned(endpoint).await,
        };
        if !snapshot.is_socket || snapshot.uid != current_uid() {
            return Err(DaemonError::EndpointSecurity(format!(
                "refusing stale recovery of non-socket or foreign node at {}",
                endpoint.socket_path.display()
            )));
        }
        if !endpoint_is_stale(endpoint).await? {
            return Ok(Acquisition::LiveDaemon);
        }
        match remove_endpoint_if_unchanged(&endpoint.socket_path, &snapshot)? {
            true => bind_owned(endpoint).await,
            false => {
                // Identity changed under us: re-probe before giving up.
                if !endpoint_is_stale(endpoint).await? {
                    return Ok(Acquisition::LiveDaemon);
                }
                Err(DaemonError::InvalidEndpoint(format!(
                    "endpoint at {} changed during stale recovery; refusing to proceed",
                    endpoint.socket_path.display()
                )))
            }
        }
    }

    /// Resolves startup into ownership or a live-daemon collision.
    /// Never deletes blindly, never renames, never chmods foreign objects,
    /// never falls back to another endpoint.
    async fn acquire_endpoint(endpoint: &UnixEndpoint) -> Result<Acquisition, DaemonError> {
        match inspect_endpoint(&endpoint.socket_path) {
            EndpointState::Absent => bind_owned(endpoint).await,
            EndpointState::SocketOwnedByCurrentUser => recover_stale(endpoint).await,
            EndpointState::SocketOwnedByOtherUser => Err(DaemonError::EndpointSecurity(format!(
                "foreign-owned socket at {}; failing closed",
                endpoint.socket_path.display()
            ))),
            state => Err(DaemonError::EndpointSecurity(format!(
                "unexpected {state:?} at {}; failing closed, never removing",
                endpoint.socket_path.display()
            ))),
        }
    }

    /// Starts the daemon on an explicit endpoint (production passes the
    /// canonical resolved endpoint; tests pass sandboxes).
    pub async fn run_on_endpoint(
        endpoint: &UnixEndpoint,
        config: DaemonConfig,
    ) -> Result<RunOutcome, DaemonError> {
        run_on_endpoint_with(endpoint, config, OsPeerSource).await
    }

    /// Test-seam entry: identical to [`run_on_endpoint`] except peer
    /// identity comes from `source`. Production callers use
    /// [`run_on_endpoint`], which hardcodes [`OsPeerSource`].
    pub(crate) async fn run_on_endpoint_with(
        endpoint: &UnixEndpoint,
        config: DaemonConfig,
        source: impl PeerSource + 'static,
    ) -> Result<RunOutcome, DaemonError> {
        harden_process()?;
        let _data_lock = lock_data_directory(&config)?;
        ensure_runtime_dir(&endpoint.runtime_dir)?;
        let _endpoint_lock = lock_private_file(&endpoint.runtime_dir.join("agentd.lock"))?;
        let listener = match acquire_endpoint(endpoint).await? {
            Acquisition::Owned(listener) => listener,
            Acquisition::LiveDaemon => return Err(DaemonError::AlreadyRunning),
        };
        let owned = snapshot_endpoint(&endpoint.socket_path).ok();
        let result = serve_owned_listener(listener, config, source).await;
        if let Some(snapshot) = owned.as_ref() {
            let _ = remove_endpoint_if_unchanged(&endpoint.socket_path, snapshot);
        }
        result
    }

    async fn serve_owned_listener(
        listener: UnixListener,
        config: DaemonConfig,
        source: impl PeerSource + 'static,
    ) -> DaemonResult<RunOutcome> {
        let vault = open_vault(&config);
        let execution = open_execution(&config, vault.as_ref());
        let business = open_business_service(&config)?;
        // Startup reconciliation surface (TASK-0054, G5 B-RS): report
        // stranded pre-attempt entries for explicit operator resume.
        // Read-only and best-effort — never a boot gate.
        if let Some(db) = config.database_path.as_ref() {
            execution::log_pre_attempt_strands(db);
        }
        // Daemon principal once, from the OS — never from configuration.
        let daemon = daemon_identity().map_err(DaemonError::from)?;
        let approval = open_approval_service(&config)?;
        let human_decision = open_human_decision_service(&config)?;
        let memory = open_memory_service(&config)?;
        let routine = open_routine_service(&config)?;
        let worker = open_worker_service(&config)?;
        let org = open_org_service(&config)?;
        let widget = execution
            .clone()
            .map(crate::widget::WidgetAuthoring::production);
        let (accepted_tx, accepted_rx) =
            tokio::sync::mpsc::channel::<(UnixStream, Option<BytesMut>)>(MAX_CONTROL_CLIENTS + 2);
        let acceptor = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        // Admission order: extract peer → authorize → serve.
                        // Denied or unidentifiable peers are closed here:
                        // no handshake, no READY, no response, no event.
                        let admitted = source
                            .peer_of(&stream)
                            .map_err(DaemonError::from)
                            .and_then(|peer| authorize_peer(&daemon, &peer));
                        if admitted.is_err() {
                            continue;
                        }
                        if accepted_tx.send((stream, None)).await.is_err() {
                            break;
                        }
                    }
                    // Transient accept failure must not kill the daemon.
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
        let outcome = serve_streams(
            accepted_rx,
            acceptor,
            &config,
            ConnectionServices {
                user_presence: config.user_presence.clone(),
                business,
                execution,
                widget,
                approval,
                human_decision,
                vault,
                finder: open_finder(),
                memory,
                routine,
                worker,
                org,
            },
        )
        .await;
        Ok(outcome)
    }

    /// Canonical production entry: resolve, acquire, serve, clean up.
    pub async fn run(config: DaemonConfig) -> Result<RunOutcome, DaemonError> {
        let endpoint = resolve_endpoint()?;
        run_on_endpoint(&endpoint, config.with_termination_signals()).await
    }
}

#[cfg(unix)]
pub use unix_daemon::{run, run_on_endpoint};

#[cfg(windows)]
mod windows_daemon {
    use super::*;
    use ipc_transport::framing::read_authentication_frame;
    use ipc_transport::platform::peer::{daemon_identity, pipe_client_identity};

    /// Canonical production entry: first-instance bind, staged
    /// authenticate-then-serve, exit. No stale-socket deletion exists on
    /// Windows; a lost singleton race terminates as `AlreadyRunning`. No
    /// alternate pipe names.
    ///
    /// Binding precedes durable startup work so reconciliation has a
    /// single owner. The outer listener reference keeps that ownership
    /// until shutdown has joined the remaining work.
    ///
    /// Staged admission (ADR-0020 §8): the accept pump reads exactly one
    /// bounded frame as opaque bytes, authenticates the peer SID, and only
    /// then hands the server plus the still-undecoded frame to the serve
    /// loop. Denied peers are closed with no response. The pump handles
    /// one connection at a time through read+auth, so no unbounded
    /// pre-auth pool exists; post-auth connections share the
    /// `MAX_CONTROL_CLIENTS` bound, and a silent client is bounded by the
    /// frame read timeout.
    pub async fn run(config: DaemonConfig) -> Result<RunOutcome, DaemonError> {
        let listener = match PipeListener::bind_first() {
            Ok(listener) => listener,
            Err(TransportError::EndpointOwned { .. }) => {
                return Err(DaemonError::AlreadyRunning);
            }
            Err(other) => return Err(other.into()),
        };
        let business = super::open_business_service(&config)?;
        // Startup reconciliation surface (TASK-0054, G5 B-RS): report
        // stranded pre-attempt entries for explicit operator resume.
        // Read-only and best-effort — never a boot gate.
        if let Some(db) = config.database_path.as_ref() {
            super::execution::log_pre_attempt_strands(db);
        }
        // Daemon principal once, from the OS — never from configuration.
        let daemon = daemon_identity().map_err(DaemonError::from)?;
        let (accepted_tx, accepted_rx) = tokio::sync::mpsc::channel::<(
            NamedPipeServer,
            Option<BytesMut>,
        )>(MAX_CONTROL_CLIENTS + 2);
        let listener = Arc::new(tokio::sync::Mutex::new(listener));
        let accepting = listener.clone();
        let acceptor = tokio::spawn(async move {
            let mut listener = accepting.lock().await;
            loop {
                match listener.accept().await {
                    Ok(mut server) => {
                        // Stage 1: one bounded frame as opaque bytes.
                        // Framing rules apply; nothing is decoded here.
                        let frame = match read_authentication_frame(&mut server).await {
                            Ok(frame) => frame,
                            Err(_) => continue,
                        };
                        // Stage 2: authenticate before any decode. The
                        // frame stays undecoded until the serve loop runs
                        // the prefetched handshake below.
                        let admitted = pipe_client_identity(&server)
                            .map_err(DaemonError::from)
                            .and_then(|peer| authorize_peer(&daemon, &peer));
                        if admitted.is_err() {
                            continue;
                        }
                        if accepted_tx.send((server, Some(frame))).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        });
        let approval = super::open_approval_service(&config)?;
        let human_decision = super::open_human_decision_service(&config)?;
        let vault = super::open_vault(&config);
        let execution = open_execution(&config, vault.as_ref());
        let widget = execution
            .clone()
            .map(crate::widget::WidgetAuthoring::production);
        let outcome = serve_streams(
            accepted_rx,
            acceptor,
            &config,
            ConnectionServices {
                user_presence: config.user_presence.clone(),
                business,
                execution,
                widget,
                approval,
                human_decision,
                vault,
                finder: super::open_finder(),
                memory: super::open_memory_service(&config)?,
                routine: super::open_routine_service(&config)?,
                worker: super::open_worker_service(&config)?,
                org: super::open_org_service(&config)?,
            },
        )
        .await;
        drop(listener);
        Ok(outcome)
    }
}

#[cfg(windows)]
pub use windows_daemon::run;

#[cfg(all(test, unix))]
mod tests {
    use super::unix_daemon::{run_on_endpoint_with, OsPeerSource, PeerSource};
    use super::*;
    use bytes::Bytes;
    use ipc_contracts::proto::{
        control_request, control_response, ControlRequest, ControlResponse, ShutdownRequest,
    };
    use ipc_transport::platform::peer::{daemon_identity, from_uid};
    use ipc_transport::platform::unix::{
        bind_server as transport_bind, connect as transport_connect,
    };
    use prost::Message;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Audit R085/R077/R129: a daemon killed mid provider run leaves a
    /// RUNNING task with an OPEN attempt. The next startup (the singleton
    /// guarantees no live owner) must conclude that attempt with a recorded
    /// reason and park the task BLOCKED, so cancel, takeover and an
    /// operator resume are no longer refused for good.
    #[test]
    fn startup_concludes_attempt_left_open_by_dead_daemon_and_parks_the_task() {
        use agent_runtime::{AttemptId, AttemptOutcome, ExecutionId, ProviderRef};
        use task_domain::{Project, ProjectId, Task, TaskId, TaskState};

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data").join("state.sqlite3");
        let task_id = TaskId::new("T-OPEN").unwrap();
        let execution_id = ExecutionId::new("E-OPEN").unwrap();
        let attempt_id = AttemptId::new("A-OPEN").unwrap();
        {
            let config = DaemonConfig::with_database(&db);
            drop(open_business_service(&config).unwrap());
            let mut tasks =
                app_services::TaskService::open(&db, app_services::SystemClock).unwrap();
            let project = ProjectId::new("P-1").unwrap();
            tasks
                .create_project(&Project::new(project.clone(), "p").unwrap())
                .unwrap();
            tasks
                .create_task(&Task::draft(task_id.clone(), project, "objective").unwrap())
                .unwrap();
            tasks.mark_ready(&task_id).unwrap();
            tasks.claim(&task_id).unwrap();
            tasks.start(&task_id).unwrap();
            let mut runtime =
                app_services::RuntimeService::open(&db, app_services::SystemClock).unwrap();
            runtime
                .create_execution(execution_id.clone(), task_id.clone())
                .unwrap();
            runtime
                .create_attempt(
                    &execution_id,
                    attempt_id.clone(),
                    ProviderRef::new("fixture").unwrap(),
                )
                .unwrap();
            // The process dies here: no conclude_attempt.
        }

        let config = DaemonConfig::with_database(&db);
        drop(open_business_service(&config).unwrap());

        let store = storage_sqlite::SqliteStore::open(&db).unwrap();
        let attempt = store.get_attempt(&attempt_id).unwrap().unwrap();
        assert_eq!(attempt.outcome(), Some(AttemptOutcome::Failed));
        assert!(attempt.detail().unwrap().contains("interrupted"));
        assert_eq!(
            store.get_task(&task_id).unwrap().unwrap().state(),
            TaskState::Blocked
        );
        // The cancel surface now answers from concluded durable history
        // instead of "attempt remains open".
        assert!(store.list_open_attempts().unwrap().is_empty());
    }

    #[tokio::test]
    async fn blocked_database_write_keeps_other_control_connections_responsive() {
        use ipc_contracts::proto::{task_core_request, CreateProjectRequest, TaskCoreRequest};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data").join("state.sqlite3");
        let config = DaemonConfig::with_database(&db);
        let services = ConnectionServices {
            user_presence: Arc::new(user_presence::UserPresence::for_test(|_| Ok(()))),
            business: open_business_service(&config).unwrap(),
            execution: None,
            approval: None,
            human_decision: None,
            vault: None,
            finder: open_finder(),
            memory: None,
            routine: None,
            worker: None,
            org: None,
            widget: None,
        };
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let (first_client, first_server) = tokio::io::duplex(8192);
        let (second_client, second_server) = tokio::io::duplex(8192);
        let first = {
            let services = services.clone();
            let config = config.server_config.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                serve_connection(first_server, &config, services, shutdown, None).await
            })
        };
        let second = {
            let services = services.clone();
            let config = config.server_config.clone();
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                serve_connection(second_server, &config, services, shutdown, None).await
            })
        };
        let mut writer = ClientSession::new(
            FramedTransport::new(first_client),
            ClientConfig::business_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        writer.perform_handshake().await.unwrap();
        let mut control = ClientSession::new(
            FramedTransport::new(second_client),
            ClientConfig::business_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        control.perform_handshake().await.unwrap();
        let mut writer = writer.into_inner();
        let lock = rusqlite::Connection::open(&db).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            lock.execute_batch("ROLLBACK").unwrap();
        });
        let started = std::time::Instant::now();
        writer
            .write_frame(Bytes::from(
                ControlRequest {
                    payload: Some(control_request::Payload::TaskCore(TaskCoreRequest {
                        payload: Some(task_core_request::Payload::CreateProject(
                            CreateProjectRequest {
                                id: "project".to_owned(),
                                name: "project".to_owned(),
                            },
                        )),
                    })),
                }
                .encode_to_vec(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        control.ping().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "control stalled behind the database writer"
        );
        tokio::task::spawn_blocking(move || holder.join().unwrap())
            .await
            .unwrap();
        let response = ControlResponse::decode(writer.read_frame().await.unwrap()).unwrap();
        assert!(matches!(
            response.payload,
            Some(control_response::Payload::TaskCore(_))
        ));
        shutdown.send(true).unwrap();
        first.await.unwrap();
        second.await.unwrap();
    }

    struct Sandbox {
        root: PathBuf,
        endpoint: UnixEndpoint,
    }

    impl Sandbox {
        fn new(suite: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let root =
                PathBuf::from("/tmp").join(format!("add-{}-{}-{}", std::process::id(), suite, id));
            std::fs::create_dir(&root).expect("sandbox root");
            let runtime_dir = root.join("run");
            let endpoint = UnixEndpoint {
                socket_path: runtime_dir.join(ipc_transport::platform::unix::SOCKET_FILE_NAME),
                runtime_dir,
            };
            Self { root, endpoint }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn spawn_daemon(
        endpoint: &UnixEndpoint,
    ) -> tokio::task::JoinHandle<Result<RunOutcome, DaemonError>> {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            run_on_endpoint(
                &endpoint,
                DaemonConfig::g1_default().with_test_user_presence(|_| Ok(())),
            )
            .await
        })
    }

    async fn admin_session(endpoint: &UnixEndpoint) -> ClientSession<UnixStream> {
        let stream = transport_connect(endpoint).await.expect("connect");
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::new(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        session.perform_handshake().await.expect("handshake");
        assert!(session.is_ready());
        session
    }

    /// One admission attempt that reports refusal instead of panicking.
    ///
    /// A client is refused either by the kernel (the accept backlog is full)
    /// or by the daemon (it accepts, then closes because no admission permit
    /// is free). Both are the same observable fact — the client does not
    /// become ready — and a capacity test must not care which one happened.
    async fn try_admin_session(endpoint: &UnixEndpoint) -> Option<ClientSession<UnixStream>> {
        let stream = transport_connect(endpoint).await.ok()?;
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::new(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        session.perform_handshake().await.ok()?;
        session.is_ready().then_some(session)
    }

    /// Readiness that keeps the session it proved readiness with.
    ///
    /// A control slot is released when the *daemon* observes the close, which
    /// is asynchronous with the client-side drop. A test that probes readiness
    /// and then saturates `MAX_CONTROL_CLIENTS` can therefore race its own
    /// probe: under load the probe's slot is still held when the last holder
    /// connects, and that holder is refused instead of the test's intended
    /// extra client. Keeping the probe as the first holder makes occupancy
    /// deterministic — the slot is never released, so it cannot be released
    /// late.
    async fn wait_ready_session(endpoint: &UnixEndpoint) -> ClientSession<UnixStream> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(stream) = transport_connect(endpoint).await {
                let mut session = ClientSession::new(
                    FramedTransport::new(stream),
                    ClientConfig::new(ipc_control::CLIENT_KIND_AGENTCTL),
                );
                if session.perform_handshake().await.is_ok() {
                    return session;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("daemon never became ready");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_ready(endpoint: &UnixEndpoint) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(stream) = transport_connect(endpoint).await {
                let mut session = ClientSession::new(
                    FramedTransport::new(stream),
                    ClientConfig::new(ipc_control::CLIENT_KIND_AGENTCTL),
                );
                if session.perform_handshake().await.is_ok() {
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("daemon never became ready");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn shutdown_frame() -> Bytes {
        Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::Shutdown(ShutdownRequest {})),
            }
            .encode_to_vec(),
        )
    }

    async fn shutdown_and_await(
        handle: tokio::task::JoinHandle<Result<RunOutcome, DaemonError>>,
        endpoint: &UnixEndpoint,
    ) -> RunOutcome {
        let session = admin_session(endpoint).await;
        let mut transport = session.into_inner();
        transport
            .write_frame(shutdown_frame())
            .await
            .expect("write shutdown");
        let frame = transport.read_frame().await.expect("read ack");
        let response = ControlResponse::decode(&frame[..]).expect("decode");
        assert!(
            matches!(
                response.payload,
                Some(control_response::Payload::Shutdown(_))
            ),
            "expected ShutdownResponse, got {response:?}"
        );
        drop(transport);
        tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("daemon exits promptly")
            .expect("task joins")
            .expect("clean shutdown")
    }

    #[tokio::test]
    async fn daemon_serves_handshake_ping_and_shutdown() {
        let sandbox = Sandbox::new("serve");
        let handle = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        let mut session = admin_session(&sandbox.endpoint).await;
        session.ping().await.expect("ping");
        session.ping().await.expect("second ping");
        drop(session);
        let outcome = shutdown_and_await(handle, &sandbox.endpoint).await;
        assert!(
            matches!(outcome, RunOutcome::ShutdownCompleted { connections_served } if connections_served >= 2),
            "got {outcome:?}"
        );
        assert!(
            !sandbox.endpoint.socket_path.exists(),
            "owned endpoint must be released"
        );
    }

    #[tokio::test]
    async fn second_daemon_reports_already_running() {
        let sandbox = Sandbox::new("second");
        let handle_a = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        match run_on_endpoint(&sandbox.endpoint, DaemonConfig::g1_default()).await {
            Err(DaemonError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        // First daemon is alive and serving.
        admin_session(&sandbox.endpoint)
            .await
            .ping()
            .await
            .expect("ping");
        let outcome = shutdown_and_await(handle_a, &sandbox.endpoint).await;
        assert!(matches!(outcome, RunOutcome::ShutdownCompleted { .. }));
    }

    #[tokio::test]
    async fn listener_without_a_handshake_is_still_owned() {
        let sandbox = Sandbox::new("slow-owner");
        let listener = transport_bind(&sandbox.endpoint).unwrap();
        let before = snapshot_endpoint(&sandbox.endpoint.socket_path).unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_on_endpoint(&sandbox.endpoint, DaemonConfig::g1_default()),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(DaemonError::AlreadyRunning)));
        let after = snapshot_endpoint(&sandbox.endpoint.socket_path).unwrap();
        assert_eq!(before, after);
        drop(listener);
    }

    #[tokio::test]
    async fn second_daemon_cannot_open_the_same_data_from_another_endpoint() {
        let first = Sandbox::new("first-db-owner");
        let second = Sandbox::new("second-db-owner");
        let db = first.root.join("data/state.sqlite3");
        let endpoint = first.endpoint.clone();
        let config = DaemonConfig::with_execution(&db).with_test_user_presence(|_| Ok(()));
        let owner = tokio::spawn(async move { run_on_endpoint(&endpoint, config).await });
        wait_ready(&first.endpoint).await;
        assert!(matches!(
            run_on_endpoint(&second.endpoint, DaemonConfig::with_execution(&db)).await,
            Err(DaemonError::AlreadyRunning)
        ));
        assert!(!second.endpoint.socket_path.exists());
        shutdown_and_await(owner, &first.endpoint).await;

        let endpoint = second.endpoint.clone();
        let config = DaemonConfig::with_execution(&db).with_test_user_presence(|_| Ok(()));
        let next = tokio::spawn(async move { run_on_endpoint(&endpoint, config).await });
        wait_ready(&second.endpoint).await;
        shutdown_and_await(next, &second.endpoint).await;
    }

    #[tokio::test]
    async fn stale_socket_is_recovered() {
        let sandbox = Sandbox::new("stale");
        // Bind (creating the runtime dir at 0700) then drop: stale node remains.
        let stale = transport_bind(&sandbox.endpoint).expect("bind");
        drop(stale);
        assert!(sandbox.endpoint.socket_path.exists());
        let handle = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        admin_session(&sandbox.endpoint)
            .await
            .ping()
            .await
            .expect("ping");
        shutdown_and_await(handle, &sandbox.endpoint).await;
        assert!(!sandbox.endpoint.socket_path.exists());
    }

    #[tokio::test]
    async fn stale_socket_recovery_waits_for_the_endpoint_owner_to_release_its_lock() {
        let sandbox = Sandbox::new("recovery-lock");
        let listener = transport_bind(&sandbox.endpoint).unwrap();
        let before = snapshot_endpoint(&sandbox.endpoint.socket_path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .mode(0o600)
            .create_new(true)
            .write(true)
            .open(sandbox.endpoint.runtime_dir.join("agentd.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        drop(listener);
        assert!(matches!(
            run_on_endpoint(&sandbox.endpoint, DaemonConfig::g1_default()).await,
            Err(DaemonError::AlreadyRunning)
        ));
        assert_eq!(
            snapshot_endpoint(&sandbox.endpoint.socket_path).unwrap(),
            before
        );
        drop(lock);
        let daemon = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        shutdown_and_await(daemon, &sandbox.endpoint).await;
    }

    fn fixture_git(repo: &std::path::Path) {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "init",
                "-q",
            ])
            .current_dir(repo)
            .stdin(std::process::Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("fixture git init");
        assert!(output.status.success(), "git init failed");
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ])
            .current_dir(repo)
            .stdin(std::process::Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("fixture git commit");
        assert!(output.status.success(), "git commit failed");
    }

    fn fixture_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::io::Write;
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).expect("fixture file");
        file.write_all(b"#!/bin/sh\n").expect("shebang");
        file.write_all(body.as_bytes()).expect("fixture body");
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("fixture chmod");
        path
    }

    /// Seeds a READY task through an accepted fixture plan, mirroring the
    /// execution-composition fixtures: a planning parent carrying the
    /// objective, published with this task as its only child.
    fn seed_ready_task(db: &std::path::Path, project: &str, task: &str) {
        let mut tasks = app_services::TaskService::open(db, app_services::SystemClock)
            .expect("open task service");
        let project_id = task_domain::ProjectId::new(project).unwrap();
        tasks
            .create_project(
                &task_domain::Project::new(project_id.clone(), format!("project {project}"))
                    .unwrap(),
            )
            .unwrap();
        let parent_id = task_domain::TaskId::new(format!("{task}-PARENT")).unwrap();
        tasks
            .create_task(
                &task_domain::Task::draft(
                    parent_id.clone(),
                    project_id,
                    format!("objective {task}"),
                )
                .unwrap(),
            )
            .unwrap();
        tasks.mark_ready(&parent_id).unwrap();
        let mut planning = app_services::PlanningService::open(db, app_services::SystemClock)
            .expect("open planning service");
        let scope = plan_domain::ScopeBound::new(vec!["repo:src".to_owned()]).unwrap();
        let evidence = plan_domain::EvidenceRef::new(format!("fixture-plan:{task}")).unwrap();
        let branch = plan_domain::PlanBranchId::new(format!("fixture-plan-{task}")).unwrap();
        let planner =
            fake_planner::FakePlanner::for_single_leaf(plan_domain::PlanNodeId::new(task).unwrap());
        let request = plan_domain::DecompositionRequest {
            parent_task_ref: format!("{task}-PARENT"),
            base_plan_revision: 0,
            acceptance_criteria_refs: vec![],
            scope_bound: scope.clone(),
            evidence_refs: vec![evidence],
            resolved_evidence: Vec::new(),
            depth_remaining: plan_domain::MAX_DECOMPOSITION_DEPTH,
            baseline_risk: plan_domain::RiskClass::Low,
            budget_remaining: plan_domain::PlanningBudget {
                calls_remaining: plan_domain::MAX_PLANNER_CALLS_PER_EVENT_PER_BRANCH,
                input_tokens_remaining: plan_domain::MAX_PLANNER_CUMULATIVE_INPUT_TOKENS,
            },
        };
        let policy = app_services::PlanningPolicyContext {
            scope_bound: scope,
            baseline_risk: plan_domain::RiskClass::Low,
            affected_parent_criteria: vec![],
            parent_task_ref: format!("{task}-PARENT"),
            canonical_task_authority: false,
            lineage_fingerprints: vec![],
            risk_grant: None,
            risk_decision_id: None,
            policy_fingerprint: format!("policy:fixture:{task}"),
        };
        let outcome = planning
            .propose_decomposition(&planner, &branch, request, &policy)
            .expect("seed accepted plan");
        assert!(
            matches!(outcome, app_services::PlanningProposalOutcome::Accepted(_)),
            "fixture plan must be accepted"
        );
    }

    fn wait_for_attempt(db: &std::path::Path, execution_id: &agent_runtime::ExecutionId) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let store = storage_sqlite::SqliteStore::open(db).expect("open test db");
            if let Ok(Some(execution)) = store.get_execution(execution_id) {
                if !execution.attempts().is_empty() {
                    return;
                }
            }
            if std::time::Instant::now() >= deadline {
                panic!("provider run never went in flight");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Shutdown with an in-flight provider run must release the endpoint
    /// promptly instead of pinning the daemon until the provider finishes.
    /// The fixture provider never exits on its own, so without a
    /// wind-down cancel this hangs past the shutdown budget below.
    #[tokio::test]
    async fn shutdown_with_inflight_provider_run_exits_promptly() {
        use ipc_contracts::proto::{
            control_request, control_response, execution_core_request, execution_core_response,
            ControlRequest, ControlResponse, ExecutionCoreRequest, RunExecutionRequest,
        };

        let sandbox = Sandbox::new("shutdown-inflight");
        let db = test_db_path(&sandbox.root);
        let db_parent = db.parent().expect("db parent");
        std::fs::create_dir_all(db_parent).expect("db parent dir");
        std::fs::set_permissions(db_parent, std::fs::Permissions::from_mode(0o700))
            .expect("db parent mode");
        let repo = sandbox.root.join("repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        fixture_git(&repo);
        let fixture = fixture_script(&sandbox.root, "slow-provider.sh", "while :; do :; done\n");
        seed_ready_task(&db, "P-SHUT", "T-SHUT");
        let endpoint = sandbox.endpoint.clone();
        let config = DaemonConfig::with_execution(db.clone())
            .with_provider_executable(fixture)
            .with_test_user_presence(|_| Ok(()));
        let handle =
            tokio::spawn(
                async move { run_on_endpoint_with(&endpoint, config, OsPeerSource).await },
            );
        wait_ready(&sandbox.endpoint).await;

        let stream = transport_connect(&sandbox.endpoint).await.expect("connect");
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::execution_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        session.perform_handshake().await.expect("v2 handshake");
        assert!(session.execution_allowed());
        let mut transport = session.into_inner();
        let frame = Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::ExecutionCore(
                    ExecutionCoreRequest {
                        payload: Some(execution_core_request::Payload::Run(RunExecutionRequest {
                            task_id: "T-SHUT".to_owned(),
                            execution_id: "E-SHUT".to_owned(),
                            attempt_id: "A-SHUT".to_owned(),
                            repository_ref: "repo-local:shutdown-test".to_owned(),
                            repository_path: repo.to_string_lossy().into_owned(),
                            base_revision: "HEAD".to_owned(),
                        })),
                    },
                )),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.expect("write run");
        let reply = transport.read_frame().await.expect("run reply");
        let response = ControlResponse::decode(&reply[..]).expect("decode");
        let run = match response.payload {
            Some(control_response::Payload::ExecutionCore(body)) => match body.payload {
                Some(execution_core_response::Payload::Run(run)) => run,
                other => panic!("expected run payload, got {other:?}"),
            },
            other => panic!("expected execution envelope, got {other:?}"),
        };
        assert_eq!(run.task_state, "RUNNING");
        drop(transport);

        let execution_id =
            agent_runtime::ExecutionId::new(run.execution_id.clone()).expect("execution id");
        wait_for_attempt(&db, &execution_id);
        shutdown_and_await(handle, &sandbox.endpoint).await;
        assert!(
            !sandbox.endpoint.socket_path.exists(),
            "owned endpoint must be released"
        );
    }

    #[tokio::test]
    async fn unexpected_objects_fail_closed_and_preserved() {
        let sandbox = Sandbox::new("objects");
        std::fs::create_dir(&sandbox.endpoint.runtime_dir).expect("setup");
        std::fs::set_permissions(
            &sandbox.endpoint.runtime_dir,
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("setup");
        std::fs::write(&sandbox.endpoint.socket_path, b"precious").expect("setup");
        match run_on_endpoint(&sandbox.endpoint, DaemonConfig::g1_default()).await {
            Err(DaemonError::EndpointSecurity(_)) => {}
            other => panic!("expected EndpointSecurity, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&sandbox.endpoint.socket_path).expect("read"),
            b"precious"
        );

        std::fs::remove_file(&sandbox.endpoint.socket_path).expect("setup");
        let target = sandbox.root.join("real");
        std::fs::write(&target, b"real").expect("setup");
        std::os::unix::fs::symlink(&target, &sandbox.endpoint.socket_path).expect("setup");
        match run_on_endpoint(&sandbox.endpoint, DaemonConfig::g1_default()).await {
            Err(DaemonError::EndpointSecurity(_)) => {}
            other => panic!("expected EndpointSecurity, got {other:?}"),
        }
        assert!(std::fs::symlink_metadata(&sandbox.endpoint.socket_path)
            .expect("stat")
            .file_type()
            .is_symlink());
    }

    #[tokio::test]
    async fn malformed_client_does_not_kill_daemon() {
        let sandbox = Sandbox::new("malformed");
        let handle = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        // Garbage framed payload, then abandon the connection.
        let stream = transport_connect(&sandbox.endpoint).await.expect("connect");
        let mut raw = FramedTransport::new(stream);
        raw.write_frame(Bytes::from_static(b"garbage-bytes"))
            .await
            .expect("write");
        drop(raw);
        // Daemon still serves healthy clients.
        admin_session(&sandbox.endpoint)
            .await
            .ping()
            .await
            .expect("ping");
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    /// Admission is bounded and a refused client is not fatal.
    ///
    /// Formerly `ninth_concurrent_client_is_closed_not_fatal`, which held
    /// exactly `MAX_CONTROL_CLIENTS` sessions and asserted that the next
    /// handshake fails. That assumed the test controls occupancy, and it does
    /// not: admission is a semaphore whose permit is released when the
    /// daemon's connection task ends, which is asynchronous with the client
    /// dropping its side. Under full-run load a saturating client could
    /// therefore be refused instead of the intended extra one — the panic
    /// landed in the saturating loop, not on the assertion — and the earlier
    /// hardening in `wait_ready_session` only removed one instance of that
    /// race, not the assumption behind it (G5 TEST-H2).
    ///
    /// The bound itself is the contract, so this saturates by observation:
    /// admit until one client is refused. With capacity `MAX_CONTROL_CLIENTS`
    /// and `MAX_CONTROL_CLIENTS + 1` attempts a refusal is guaranteed, so the
    /// loop terminates without a timeout, and nothing here depends on when a
    /// permit is returned.
    #[tokio::test]
    async fn admission_is_bounded_and_a_refused_client_is_not_fatal() {
        let sandbox = Sandbox::new("ninth");
        let handle = spawn_daemon(&sandbox.endpoint);
        let mut holders = vec![wait_ready_session(&sandbox.endpoint).await];

        let mut refused = false;
        for _ in 0..MAX_CONTROL_CLIENTS {
            match try_admin_session(&sandbox.endpoint).await {
                Some(session) => holders.push(session),
                None => {
                    refused = true;
                    break;
                }
            }
        }

        assert!(
            refused,
            "admission must refuse a client within {} attempts against a bound of {MAX_CONTROL_CLIENTS}",
            MAX_CONTROL_CLIENTS + 1
        );
        assert!(
            holders.len() <= MAX_CONTROL_CLIENTS,
            "more ready sessions ({}) than the admission bound allows",
            holders.len()
        );
        // The refusal harmed neither an existing session nor the daemon.
        holders[0].ping().await.expect("ping");
        drop(holders);
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    // -- OS peer authentication (ADR-0020) ----------------------------------

    /// Narrow test seam: presents a fixed peer identity (and counts
    /// presentations) instead of reading kernel credentials. It can only
    /// choose *which* identity the policy sees — never skip the decision.
    struct FixedPeerSource {
        peer: PeerIdentity,
        calls: Arc<AtomicUsize>,
    }

    impl PeerSource for FixedPeerSource {
        fn peer_of(&self, _stream: &UnixStream) -> TransportResult<PeerIdentity> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.peer.clone())
        }
    }

    /// Production source that carries a liveness token: the token drops
    /// only when the acceptor task (the sole owner of the source) ends.
    struct TokenOsSource(#[allow(dead_code)] Arc<()>);

    impl PeerSource for TokenOsSource {
        fn peer_of(&self, stream: &UnixStream) -> TransportResult<PeerIdentity> {
            OsPeerSource.peer_of(stream)
        }
    }

    /// F19: shutdown must stop and reap the accept task, not leave it
    /// detached holding the listener after the daemon reports completion.
    #[tokio::test]
    async fn shutdown_reaps_acceptor_task() {
        let sandbox = Sandbox::new("f19-acceptor");
        let token = Arc::new(());
        let handle = spawn_daemon_with(&sandbox.endpoint, TokenOsSource(token.clone()));
        wait_ready(&sandbox.endpoint).await;
        shutdown_and_await(handle, &sandbox.endpoint).await;
        assert_eq!(Arc::strong_count(&token), 1, "acceptor task still alive");
    }

    /// Production source plus a presentation counter, for reconnect tests.
    struct CountingOsSource {
        calls: Arc<AtomicUsize>,
    }

    impl PeerSource for CountingOsSource {
        fn peer_of(&self, stream: &UnixStream) -> TransportResult<PeerIdentity> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            OsPeerSource.peer_of(stream)
        }
    }

    fn mismatched_uid() -> u32 {
        // Guaranteed different from the daemon's own euid on any host.
        current_uid().wrapping_add(1)
    }

    fn spawn_daemon_with(
        endpoint: &UnixEndpoint,
        source: impl PeerSource + 'static,
    ) -> tokio::task::JoinHandle<Result<RunOutcome, DaemonError>> {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            run_on_endpoint_with(
                &endpoint,
                DaemonConfig::g1_default().with_test_user_presence(|_| Ok(())),
                source,
            )
            .await
        })
    }

    async fn handshake_as(endpoint: &UnixEndpoint, kind: &str) -> bool {
        let stream = transport_connect(endpoint).await.expect("connect");
        let mut session = ClientSession::new(FramedTransport::new(stream), ClientConfig::new(kind));
        let ok = session.perform_handshake().await.is_ok() && session.is_ready();
        ok
    }

    #[test]
    fn same_principal_policy_allows_self_denies_other() {
        let daemon = daemon_identity().expect("daemon principal");
        assert!(authorize_peer(&daemon, &daemon.clone()).is_ok());
        let other = from_uid(mismatched_uid());
        match authorize_peer(&daemon, &other) {
            Err(DaemonError::PeerDenied) => {}
            other => panic!("expected PeerDenied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn real_same_user_connection_passes_auth() {
        // Full production path (`OsPeerSource` + kernel credentials):
        // a genuine local client handshakes and pings.
        let sandbox = Sandbox::new("authsame");
        let handle = spawn_daemon(&sandbox.endpoint);
        wait_ready(&sandbox.endpoint).await;
        admin_session(&sandbox.endpoint)
            .await
            .ping()
            .await
            .expect("ping");
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    #[tokio::test]
    async fn mismatched_peer_is_rejected_before_handshake() {
        let sandbox = Sandbox::new("authdeny");
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_daemon_with(
            &sandbox.endpoint,
            FixedPeerSource {
                peer: from_uid(mismatched_uid()),
                calls: calls.clone(),
            },
        );
        // Give the daemon a moment to bind (no handshake can succeed).
        tokio::time::sleep(Duration::from_millis(300)).await;
        // A valid-looking handshake with the genuine `agentctl` kind is
        // still rejected: kind is not authentication.
        for kind in [
            ipc_control::CLIENT_KIND_AGENTCTL,
            ipc_control::CLIENT_KIND_TAURI_HOST,
        ] {
            assert!(
                !handshake_as(&sandbox.endpoint, kind).await,
                "mismatched peer must never reach READY (kind {kind})"
            );
        }
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "each connection must present (and fail) authentication"
        );
        // The daemon itself is unharmed by denied peers.
        assert!(
            !handle.is_finished(),
            "denied peers must not kill the daemon"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn reconnect_reauthenticates_every_connection() {
        let sandbox = Sandbox::new("authre");
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_daemon_with(
            &sandbox.endpoint,
            CountingOsSource {
                calls: calls.clone(),
            },
        );
        wait_ready(&sandbox.endpoint).await;
        // Connection 1: auth + handshake + close.
        assert!(handshake_as(&sandbox.endpoint, ipc_control::CLIENT_KIND_AGENTCTL).await);
        // Connection 2: authentication runs again, nothing inherited.
        assert!(handshake_as(&sandbox.endpoint, ipc_control::CLIENT_KIND_AGENTCTL).await);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "wait_ready probe + two reconnects each authenticate once"
        );
        // Production path still shuts down cleanly afterwards.
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    fn test_db_path(root: &std::path::Path) -> PathBuf {
        // Parent absent on purpose: the daemon admits it by creating it
        // at 0700, exactly like the canonical application directory.
        root.join("db").join("state.sqlite3")
    }

    fn spawn_daemon_with_db(
        endpoint: &UnixEndpoint,
        db: PathBuf,
        source: impl PeerSource + 'static,
    ) -> tokio::task::JoinHandle<Result<RunOutcome, DaemonError>> {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            run_on_endpoint_with(
                &endpoint,
                DaemonConfig::with_database(db).with_test_user_presence(|_| Ok(())),
                source,
            )
            .await
        })
    }

    #[tokio::test]
    async fn denied_peer_cannot_reach_business_dispatch_or_storage() {
        let sandbox = Sandbox::new("denybiz");
        let db = test_db_path(&sandbox.root);
        let handle = spawn_daemon_with_db(
            &sandbox.endpoint,
            db.clone(),
            FixedPeerSource {
                peer: from_uid(mismatched_uid()),
                calls: Arc::new(AtomicUsize::new(0)),
            },
        );
        // Give the daemon a moment to bind (no handshake can succeed).
        tokio::time::sleep(Duration::from_millis(300)).await;
        // A valid-looking v1 handshake is still rejected before READY:
        // kind and version never substitute for authentication.
        assert!(
            !handshake_as(&sandbox.endpoint, ipc_control::CLIENT_KIND_AGENTCTL).await,
            "mismatched peer must never reach READY"
        );
        // The database the daemon composed stays empty: no project, no
        // task, no journal record was minted for the denied peer.
        let store = storage_sqlite::SqliteStore::open(&db).expect("open test db");
        assert!(store.list_events_ordered().expect("journal").is_empty());
        drop(store);
        assert!(
            !handle.is_finished(),
            "denied peers must not kill the daemon"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn v1_business_round_trip_through_daemon_dispatch() {
        use ipc_contracts::proto::{
            control_request, control_response, task_core_request, task_core_response,
            ControlRequest, ControlResponse, CreateProjectRequest, TaskCoreRequest,
        };
        use prost::Message;

        let sandbox = Sandbox::new("dispatch");
        let db = test_db_path(&sandbox.root);
        let handle = spawn_daemon_with_db(&sandbox.endpoint, db.clone(), OsPeerSource);
        wait_ready(&sandbox.endpoint).await;
        // Drive one business request over a live v1 session: the daemon
        // dispatches through the trusted service and answers typed.
        let stream = transport_connect(&sandbox.endpoint).await.expect("connect");
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::business_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        let accepted = session.perform_handshake().await.expect("v1 handshake");
        assert_eq!(accepted.selected_version, 1);
        let mut transport = session.into_inner();
        let frame = bytes::Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::TaskCore(TaskCoreRequest {
                    payload: Some(task_core_request::Payload::CreateProject(
                        CreateProjectRequest {
                            id: "P-1".to_owned(),
                            name: "Dispatched".to_owned(),
                        },
                    )),
                })),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.expect("write");
        let reply = transport.read_frame().await.expect("reply");
        let response = ControlResponse::decode(&reply[..]).expect("decode");
        match response.payload {
            Some(control_response::Payload::TaskCore(business)) => match business.payload {
                Some(task_core_response::Payload::CreateProject(created)) => {
                    assert_eq!(created.project.expect("dto").id, "P-1");
                }
                other => panic!("expected create_project, got {other:?}"),
            },
            other => panic!("expected task_core envelope, got {other:?}"),
        }
        // The session survives a business exchange: ping still works.
        drop(transport);
        admin_session(&sandbox.endpoint)
            .await
            .ping()
            .await
            .expect("ping");
        // And the mutation is journaled exactly once.
        let store = storage_sqlite::SqliteStore::open(&db).expect("open test db");
        let history = store.list_events_ordered().expect("journal");
        assert_eq!(history.len(), 1);
        assert_eq!(
            history[0].fact.event_type,
            storage_sqlite::EventType::ProjectCreated
        );
        drop(store);
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    #[tokio::test]
    async fn control_only_daemon_reports_business_unavailable() {
        use ipc_contracts::proto::{
            control_request, control_response, task_core_request, task_core_response,
            ControlRequest, ControlResponse, ListProjectsRequest, TaskCoreRequest,
        };
        use prost::Message;

        // Bespoke composition: v1 offered, no database. The version gate
        // passes but handling answers typed-unavailable, never touching
        // storage (which does not exist here).
        let sandbox = Sandbox::new("nounavailable");
        let endpoint = sandbox.endpoint.clone();
        let handle = tokio::spawn(async move {
            run_on_endpoint_with(
                &endpoint,
                DaemonConfig {
                    server_config: ServerConfig::g2_default(),
                    database_path: None,
                    provider_executable: None,
                    handle_termination_signals: false,
                    user_presence: Arc::new(user_presence::UserPresence::for_test(|_| Ok(()))),
                },
                OsPeerSource,
            )
            .await
        });
        wait_ready(&sandbox.endpoint).await;
        let stream = transport_connect(&sandbox.endpoint).await.expect("connect");
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::business_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        session.perform_handshake().await.expect("v1 handshake");
        let mut transport = session.into_inner();
        let frame = bytes::Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::TaskCore(TaskCoreRequest {
                    payload: Some(task_core_request::Payload::ListProjects(
                        ListProjectsRequest::default(),
                    )),
                })),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.expect("write");
        let reply = transport.read_frame().await.expect("reply");
        let response = ControlResponse::decode(&reply[..]).expect("decode");
        match response.payload {
            Some(control_response::Payload::TaskCore(business)) => match business.payload {
                Some(task_core_response::Payload::Error(error)) => {
                    assert_eq!(
                        error.code,
                        ipc_contracts::proto::BusinessErrorCode::Internal as i32
                    );
                }
                other => panic!("expected typed unavailable error, got {other:?}"),
            },
            other => panic!("expected task_core envelope, got {other:?}"),
        }
        drop(transport);
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    /// ADR-0039 P5c: the vault round trip over a negotiated v7 session.
    /// No response frame ever carries the stored value, and the file sits
    /// beside the database, owner-only.
    #[tokio::test]
    async fn vault_round_trip_over_v7_never_returns_the_value() {
        use ipc_contracts::proto::{
            vault_core_request::Payload as Request, vault_core_response::Payload as Response,
            VaultCoreRequest, VaultCreateRequest, VaultLockRequest, VaultState, VaultStatusRequest,
            VaultStoreRequest, VaultUnlockRequest,
        };

        const PASSWORD: &[u8] = b"correct-horse-battery";
        const TOKEN: &[u8] = b"sk-ant-oat01-TOKEN-MARKER-91b2";
        let sandbox = Sandbox::new("vault");
        let db = test_db_path(&sandbox.root);
        let endpoint = sandbox.endpoint.clone();
        let config = DaemonConfig {
            server_config: ServerConfig::g7_default(),
            database_path: Some(db.clone()),
            provider_executable: None,
            handle_termination_signals: false,
            user_presence: Arc::new(user_presence::UserPresence::for_test(|_| Ok(()))),
        };
        let handle =
            tokio::spawn(
                async move { run_on_endpoint_with(&endpoint, config, OsPeerSource).await },
            );
        wait_ready(&sandbox.endpoint).await;
        let stream = transport_connect(&sandbox.endpoint).await.expect("connect");
        let mut session = ClientSession::new(
            FramedTransport::new(stream),
            ClientConfig::vault_default(ipc_control::CLIENT_KIND_AGENTCTL),
        );
        session.perform_handshake().await.expect("v7 handshake");
        assert!(session.vault_allowed());
        let mut transport = session.into_inner();
        async fn exchange(
            transport: &mut FramedTransport<UnixStream>,
            request: Request,
        ) -> Response {
            let frame = Bytes::from(
                ControlRequest {
                    payload: Some(control_request::Payload::VaultCore(VaultCoreRequest {
                        payload: Some(request),
                    })),
                }
                .encode_to_vec(),
            );
            transport.write_frame(frame).await.expect("write");
            let reply = transport.read_frame().await.expect("reply");
            assert!(
                !reply.windows(TOKEN.len()).any(|window| window == TOKEN),
                "a response frame carried the stored value"
            );
            match ControlResponse::decode(&reply[..]).expect("decode").payload {
                Some(control_response::Payload::VaultCore(vault)) => {
                    vault.payload.expect("vault payload")
                }
                other => panic!("expected vault_core envelope, got {other:?}"),
            }
        }
        let state = |response: Response| match response {
            Response::Status(status) => status,
            Response::Phrase(phrase) => phrase.status.expect("status"),
            Response::Error(error) => panic!("unexpected vault error: {}", error.message),
        };

        let absent = state(exchange(&mut transport, Request::Status(VaultStatusRequest {})).await);
        assert_eq!(absent.state(), VaultState::VaultAbsent);
        let created = exchange(
            &mut transport,
            Request::Create(VaultCreateRequest {
                password: PASSWORD.to_vec(),
                idle_minutes: 0,
            }),
        )
        .await;
        assert!(matches!(&created, Response::Phrase(phrase) if !phrase.recovery_phrase.is_empty()));
        exchange(
            &mut transport,
            Request::Store(VaultStoreRequest {
                password: PASSWORD.to_vec(),
                name: vault::PROVIDER_CREDENTIAL_ENTRY.to_owned(),
                value: TOKEN.to_vec(),
            }),
        )
        .await;
        let locked = state(exchange(&mut transport, Request::Lock(VaultLockRequest {})).await);
        assert_eq!(locked.state(), VaultState::VaultLocked);
        let unlocked = state(
            exchange(
                &mut transport,
                Request::Unlock(VaultUnlockRequest {
                    password: PASSWORD.to_vec(),
                    idle_minutes: 5,
                }),
            )
            .await,
        );

        assert_eq!(unlocked.state(), VaultState::VaultUnlocked);
        assert_eq!(unlocked.entries.len(), 1);
        assert_eq!(unlocked.entries[0].name, vault::PROVIDER_CREDENTIAL_ENTRY);
        let file = db.with_file_name(vault::VAULT_FILE_NAME);
        let mode = std::fs::metadata(&file)
            .expect("vault file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let bytes = std::fs::read(&file).expect("read vault");
        assert!(!bytes.windows(TOKEN.len()).any(|window| window == TOKEN));
        drop(transport);
        shutdown_and_await(handle, &sandbox.endpoint).await;
    }

    #[tokio::test]
    async fn database_failure_fails_startup_clearly() {
        // A regular file where the data directory must be: fail closed,
        // never repaired, never bypassed.
        let sandbox = Sandbox::new("dbfail");
        let blocker = sandbox.root.join("blocker");
        std::fs::write(&blocker, b"not a dir").expect("setup");
        let db = blocker.join("state.sqlite3");
        match run_on_endpoint(&sandbox.endpoint, DaemonConfig::with_database(&db)).await {
            Err(DaemonError::DataDir(_)) => {}
            other => panic!("expected DataDir failure, got {other:?}"),
        }
        // Corrupt database content fails as storage failure, never as a
        // silently created alternate database.
        let dir = sandbox.root.join("data");
        std::fs::create_dir(&dir).expect("setup");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("setup");
        let db = dir.join("state.sqlite3");
        std::fs::write(&db, b"definitely-not-sqlite").expect("setup");
        match run_on_endpoint(&sandbox.endpoint, DaemonConfig::with_database(&db)).await {
            Err(DaemonError::Storage(_)) => {}
            other => panic!("expected Storage failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn routine_reconciliation_failure_is_reported_during_startup() {
        let sandbox = Sandbox::new("routine-reconcile");
        let db = sandbox.root.join("data/state.sqlite3");
        data_dir::ensure_data_dir(db.parent().unwrap()).unwrap();
        drop(storage_sqlite::SqliteStore::open(&db).unwrap());
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch("ALTER TABLE routine_runs RENAME TO unavailable_routine_runs")
            .unwrap();
        drop(connection);

        let startup = run_on_endpoint(&sandbox.endpoint, DaemonConfig::with_database(&db));
        match tokio::time::timeout(Duration::from_secs(3), startup).await {
            Ok(Err(DaemonError::RoutineReconciliation(_))) => {}
            other => panic!("expected a routine reconciliation error, got {other:?}"),
        }
    }
}

/// Windows peer-auth policy tests (ADR-0020 §17, §23).
///
/// Compiled by the native Windows CI job;
/// runtime execution requires Windows CI/host (recorded honestly in the
/// task result — never claimed here). Impersonation-path and live-pipe
/// tests are platform coverage debt for Windows CI:
///
/// ```text
/// same-user real agentctl → accepted
/// different-user process → rejected
/// ImpersonateNamedPipeClient real path
/// token-query failure path
/// server remains self after RevertToSelf
/// reconnect authenticates again
/// ```
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use ipc_transport::platform::peer::from_sid;

    /// Minimal well-formed SID (`S-1-5-21/22`): revision 1, one
    /// sub-authority, NT authority. Hand-built so policy tests need no OS.
    fn test_sid(last: u8) -> PeerIdentity {
        from_sid(vec![1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, last])
    }

    #[test]
    fn same_sid_authorizes_different_sid_denies() {
        let daemon = test_sid(1);
        assert!(authorize_peer(&daemon, &test_sid(1)).is_ok());
        match authorize_peer(&daemon, &test_sid(2)) {
            Err(DaemonError::PeerDenied) => {}
            other => panic!("expected PeerDenied, got {other:?}"),
        }
        // Truncated SIDs never compare equal.
        match authorize_peer(&daemon, &from_sid(vec![1, 1])) {
            Err(DaemonError::PeerDenied) => {}
            other => panic!("expected PeerDenied, got {other:?}"),
        }
    }

    #[test]
    fn extraction_failure_is_not_authorized() {
        // Stage-2 decision table: extraction failure OR mismatch both deny
        // before any handshake exists. This pins the fail-closed mapping
        // the staged pump relies on.
        let daemon = test_sid(1);
        let denied: Result<(), DaemonError> =
            Err(TransportError::PeerAuth("test: impersonation failed".to_owned()).into());
        assert!(matches!(denied, Err(DaemonError::Transport(_))));
        // A denied peer yields no session: authorize_peer is the only gate,
        // and it rejects here.
        assert!(authorize_peer(&daemon, &test_sid(9)).is_err());
    }

    #[test]
    fn system_is_not_special_cased() {
        // LOCAL SYSTEM (`S-1-5-18`) against a user daemon (`S-1-5-21-...`)
        // denies by the same-user rule: DACL transport access is not
        // application authentication, and no SYSTEM exception exists.
        let daemon = test_sid(1);
        let system = from_sid(vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]);
        assert!(authorize_peer(&daemon, &system).is_err());
    }
}
