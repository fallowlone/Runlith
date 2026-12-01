//! `agentctl` G2 client: connect-first launcher behavior, daemon
//! spawning, bounded startup/reconnect retry, ping, graceful shutdown
//! against an existing daemon only, plus version-1 business requests
//! (`project ...`, `task ...`) through the trusted daemon dispatcher.
//!
//! Launcher/client integration only. No Task APIs of its own, no SQLite,
//! no storage access, no reconnect state reuse (every reconnect is a new
//! transport plus a new handshake), and never a blind replay of a
//! business mutation after an ambiguous failure.

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ipc_contracts::proto::{
    control_request, control_response, ControlRequest, ControlResponse, ExecutionCoreRequest,
    ExecutionCoreResponse, FinderCoreRequest, FinderCoreResponse, HumanDecisionCoreRequest,
    HumanDecisionCoreResponse, MemoryCoreRequest, MemoryCoreResponse, OrgCoreRequest,
    OrgCoreResponse, PlanningCoreRequest, PlanningCoreResponse, PolicyCoreRequest,
    PolicyCoreResponse, RoutineCoreRequest, RoutineCoreResponse, ShutdownRequest,
    TaskAuthoringCoreRequest, TaskAuthoringCoreResponse, TaskCoreRequest, TaskCoreResponse,
    VaultCoreRequest, VaultCoreResponse, WidgetCoreRequest, WidgetCoreResponse, WorkerCoreRequest,
    WorkerCoreResponse,
};
use ipc_control::{ClientConfig, ClientSession, ControlError, CLIENT_KIND_AGENTCTL};
use ipc_transport::{FramedTransport, TransportError};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite};

mod secret_input;
pub use secret_input::{read_key_input, read_seal_plaintext};

#[cfg(unix)]
use ipc_transport::platform::unix::{
    connect as transport_connect, inspect_endpoint, resolve_endpoint, EndpointState, UnixEndpoint,
};
#[cfg(windows)]
use ipc_transport::platform::windows::{connect_client, pipe_name};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(unix)]
use tokio::net::UnixStream;

/// Total startup/reconnect budget: 10 seconds, monotonic clock.
pub const STARTUP_BUDGET: Duration = Duration::from_secs(10);

/// Includes the daemon's bounded OS confirmation before shutdown.
pub const SHUTDOWN_RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);

/// Deadline for daemon endpoint/process disappearance after acknowledgement.
pub const DISAPPEAR_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for a business response after the request is written.
pub const BUSINESS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for a vault response: an Argon2id derivation (256 MiB) is part
/// of most requests and is slow in unoptimized builds.
pub const VAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

/// Deadline for an execution response after the request is written.
/// `run` commits its durable entry synchronously (service open plus
/// three atomic commits) before the provider half starts in the
/// background, so this stays a fast-exchange bound — never provider
/// time. Terminal results arrive via `status` polling.
pub const EXECUTION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);

/// Deadline for one local approval control-plane exchange.
pub const POLICY_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for one local Human Decision Queue exchange.
pub const HUMAN_DECISION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Planning requests may cross the provider boundary, but never replay.
pub const PLANNING_RESPONSE_TIMEOUT: Duration = Duration::from_secs(125);

/// Poll interval while waiting for endpoint disappearance.
const ABSENCE_POLL: Duration = Duration::from_millis(50);

/// Accepted retry delays: 50ms, 100ms, 200ms, 400ms, 800ms, then 1000ms
/// until the budget expires. No jitter in G1.
pub fn backoff_sequence() -> impl Iterator<Item = Duration> {
    std::iter::successors(Some(Duration::from_millis(50)), |previous| {
        Some((*previous * 2).min(Duration::from_millis(1000)))
    })
}

/// Concrete delay schedule that fits inside `budget` (pure, deterministic,
/// unit-tested). Production timing constants are never weakened for tests.
#[must_use]
pub fn planned_delays(budget: Duration) -> Vec<Duration> {
    let mut delays = Vec::new();
    let mut spent = Duration::ZERO;
    for delay in backoff_sequence() {
        if spent + delay > budget {
            break;
        }
        spent += delay;
        delays.push(delay);
    }
    delays
}

/// G1 client lifecycle errors. Local taxonomy only; never in Protobuf.
#[derive(Debug)]
pub enum ClientError {
    /// Byte transport/framing/endpoint failure (preserved, not flattened).
    Transport(TransportError),
    /// Control-protocol failure (preserved, not flattened).
    Control(ControlError),
    /// No listener reachable (absent or refused) where one was expected.
    DaemonUnavailable(String),
    /// Shutdown requested but no daemon is running. Never spawns.
    NotRunning,
    /// The daemon process could not be spawned.
    SpawnFailed(String),
    /// The startup/reconnect budget expired without a usable daemon.
    StartupTimeout(String),
    /// Endpoint security, ownership, or permission failure. Fail closed:
    /// never retried, never bypassed with another endpoint.
    Security(String),
    /// A shutdown deadline expired (acknowledgement or disappearance).
    /// Never silently claimed as success, never replayed.
    ShutdownTimeout {
        /// Which stage expired: `"response"` or `"disappearance"`.
        stage: &'static str,
    },
    /// The shutdown command was sent (or may have been sent) but its
    /// outcome is unconfirmed. The command is NOT replayed: callers must
    /// re-probe daemon state instead. Anticipates the broader
    /// no-blind-side-effect-replay invariant.
    ShutdownAmbiguous(String),
    /// A business mutation was sent (or may have been sent) but its
    /// outcome is unconfirmed: lost reply, undecodable reply, wrong
    /// variant, or timeout after the write. The mutation is NOT replayed:
    /// callers must re-probe with a read (get/list/events) instead.
    /// G2 provides no generic automatic mutation retry.
    BusinessAmbiguous(String),
    /// An execution exchange was sent (or may have been sent) but its
    /// outcome is unconfirmed. `run` is NOT replayed: the caller re-probes
    /// with `status` on the client-minted execution id instead (the id is
    /// known even when the reply is lost). `status` is a pure read and
    /// may be retried freely; `cancel` is idempotent and may be re-issued.
    ExecutionAmbiguous(String),
    /// A G6 approval request may have reached the daemon but its reply is
    /// unconfirmed. Human decisions are never replayed automatically.
    PolicyAmbiguous(String),
    /// A G7 human-decision request may have reached the daemon but its
    /// reply is unconfirmed. A decision mutation is never replayed
    /// automatically; callers must re-probe the request by id.
    HumanDecisionAmbiguous(String),
    PlanningAmbiguous(String),
    /// A G9 finder exchange was sent (or may have been sent) but its
    /// reply is unconfirmed. Finder reads are side-effect-free, so the
    /// operator may re-issue explicitly; the client never retries
    /// automatically because the revision may move between attempts.
    FinderAmbiguous(String),
    /// A G10 memory exchange was sent (or may have been sent) but its
    /// reply is unconfirmed. Memory mutations are never replayed
    /// automatically; callers re-probe with `memory get` instead.
    MemoryAmbiguous(String),
    RoutineAmbiguous(String),
    WorkerAmbiguous(String),
    OrgAmbiguous(String),
    /// A widget request whose reply was lost; a draft may still be running.
    WidgetAmbiguous(String),
    /// OS/runtime I/O failure.
    Io(io::Error),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "client transport failure: {error}"),
            Self::Control(error) => write!(f, "client protocol failure: {error}"),
            Self::DaemonUnavailable(endpoint) => write!(f, "daemon unavailable at {endpoint}"),
            Self::NotRunning => write!(f, "daemon not running"),
            Self::SpawnFailed(detail) => write!(f, "failed to spawn daemon: {detail}"),
            Self::StartupTimeout(detail) if detail.is_empty() => {
                write!(f, "daemon startup timed out")
            }
            Self::StartupTimeout(detail) => {
                write!(f, "daemon startup timed out; agentd log:\n{detail}")
            }
            Self::Security(detail) => write!(f, "client security failure: {detail}"),
            Self::ShutdownTimeout { stage } => {
                write!(f, "shutdown timed out waiting for {stage}")
            }
            Self::ShutdownAmbiguous(detail) => {
                write!(f, "ambiguous shutdown (not replayed): {detail}")
            }
            Self::BusinessAmbiguous(detail) => {
                write!(f, "ambiguous business result (not replayed): {detail}")
            }
            Self::ExecutionAmbiguous(detail) => {
                write!(f, "ambiguous execution result (run not replayed): {detail}")
            }
            Self::PolicyAmbiguous(detail) => {
                write!(f, "ambiguous approval result (not replayed): {detail}")
            }
            Self::FinderAmbiguous(detail) => {
                write!(f, "ambiguous finder result (re-issue explicitly): {detail}")
            }
            Self::MemoryAmbiguous(detail) => {
                write!(f, "ambiguous memory result (not replayed): {detail}")
            }
            Self::RoutineAmbiguous(detail) => {
                write!(f, "ambiguous routine result (not replayed): {detail}")
            }
            Self::WorkerAmbiguous(detail) => {
                write!(f, "ambiguous worker result (not replayed): {detail}")
            }
            Self::OrgAmbiguous(detail) => {
                write!(f, "ambiguous org result (not replayed): {detail}")
            }
            Self::WidgetAmbiguous(detail) => {
                write!(f, "ambiguous widget result (not replayed): {detail}")
            }
            Self::PlanningAmbiguous(detail) => {
                write!(f, "ambiguous planning result (not replayed): {detail}")
            }
            Self::HumanDecisionAmbiguous(detail) => {
                write!(
                    f,
                    "ambiguous human-decision result (not replayed): {detail}"
                )
            }
            Self::Io(error) => write!(f, "client I/O failure: {error}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Control(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<TransportError> for ClientError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<ControlError> for ClientError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Maps transport failures to security versus plain-transport errors.
/// Security failures fail closed and are never retried.
fn classify_transport(error: TransportError) -> ClientError {
    match error {
        TransportError::EndpointSecurity(detail) => ClientError::Security(detail),
        TransportError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            ClientError::Security(format!("permission denied: {error}"))
        }
        other => ClientError::Transport(other),
    }
}

/// Maps protocol failures, preserving transport security signals.
fn classify_control(error: ControlError) -> ClientError {
    match error {
        ControlError::Transport(inner) => classify_transport(inner),
        other => ClientError::Control(other),
    }
}

/// Reports whether a failure can plausibly resolve during daemon
/// startup/reconnect. Security, ownership, permission, incompatibility,
/// and malformed-configuration failures are never retried.
fn is_retryable(error: &ClientError) -> bool {
    match error {
        ClientError::DaemonUnavailable(_) => true,
        ClientError::Transport(inner) => is_retryable_transport(inner),
        ClientError::Control(ControlError::Transport(inner)) => is_retryable_transport(inner),
        ClientError::Control(ControlError::Timeout { .. }) => true,
        _ => false,
    }
}

/// Retryable transport subset: endpoint-not-ready races and transient I/O.
/// Frame-limit, security, ownership, and malformed signals stay fatal.
fn is_retryable_transport(error: &TransportError) -> bool {
    match error {
        TransportError::EndpointUnavailable { .. } => true,
        TransportError::Timeout { .. } => true,
        TransportError::Io(error) => matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::TimedOut
                | io::ErrorKind::Interrupted
        ),
        _ => false,
    }
}

/// Performs handshake over a connected stream with a fresh session.
/// Reconnects always build a new session: no socket-local state is reused.
async fn handshake_stream<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::new(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    Ok(session)
}

/// Connects to an existing daemon and handshakes. No spawning, no retries.
#[cfg(unix)]
pub async fn connect_and_handshake(
    endpoint: &UnixEndpoint,
) -> Result<ClientSession<UnixStream>, ClientError> {
    let stream = transport_connect(endpoint)
        .await
        .map_err(|error| match error {
            TransportError::EndpointUnavailable { endpoint } => {
                ClientError::DaemonUnavailable(endpoint)
            }
            other => classify_transport(other),
        })?;
    handshake_stream(stream).await
}

/// Connects to an existing daemon and handshakes. No spawning, no retries.
#[cfg(windows)]
pub async fn connect_and_handshake(
    pipe_name: &str,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    let stream = connect_client(pipe_name).map_err(|error| match error {
        TransportError::EndpointUnavailable { endpoint } => {
            ClientError::DaemonUnavailable(endpoint)
        }
        other => classify_transport(other),
    })?;
    handshake_stream(stream).await
}

/// Performs a version-1 handshake over a connected stream with a fresh
/// session. Reconnects always build a new session: no socket-local state
/// is reused, and v1/auth state is never inherited from a dead session.
async fn handshake_stream_v1<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut config = ClientConfig::business_default(CLIENT_KIND_AGENTCTL);
    config
        .requested_capabilities
        .push(ipc_contracts::TASK_LIST_PAGES_V1.to_owned());
    let mut session = ClientSession::new(FramedTransport::new(stream), config);
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.business_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: 1,
        }));
    }
    Ok(session)
}

/// Connects to an existing daemon and handshakes at protocol v1. No
/// spawning, no retries.
#[cfg(unix)]
pub async fn connect_and_handshake_v1(
    endpoint: &UnixEndpoint,
) -> Result<ClientSession<UnixStream>, ClientError> {
    let stream = transport_connect(endpoint)
        .await
        .map_err(|error| match error {
            TransportError::EndpointUnavailable { endpoint } => {
                ClientError::DaemonUnavailable(endpoint)
            }
            other => classify_transport(other),
        })?;
    handshake_stream_v1(stream).await
}

/// Connects to an existing daemon and handshakes at protocol v1. No
/// spawning, no retries.
#[cfg(windows)]
pub async fn connect_and_handshake_v1(
    pipe_name: &str,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    let stream = connect_client(pipe_name).map_err(|error| match error {
        TransportError::EndpointUnavailable { endpoint } => {
            ClientError::DaemonUnavailable(endpoint)
        }
        other => classify_transport(other),
    })?;
    handshake_stream_v1(stream).await
}

fn business_request_frame(request: TaskCoreRequest) -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::TaskCore(request)),
        }
        .encode_to_vec(),
    )
}

/// Sends one business request and validates the business reply. Shared
/// across platforms over any connected v1 session.
///
/// Connect/handshake failures happen before any business byte is written
/// and stay retryable under the existing policy. After the request is
/// written, any failure (lost response, undecodable reply, wrong
/// variant, timeout) is [`ClientError::BusinessAmbiguous`] and the
/// mutation is never replayed — callers re-probe with a read instead.
/// A well-formed reply — including a typed business-error payload — is a
/// successful exchange, not an ambiguity.
async fn business_session<S>(
    session: ClientSession<S>,
    request: TaskCoreRequest,
    absence: &str,
) -> Result<TaskCoreResponse, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if ipc_contracts::is_paged_list_request(&request)
        && !session.has_capability(ipc_contracts::TASK_LIST_PAGES_V1)
    {
        return Err(ClientError::Control(ControlError::UnsupportedCapability(
            ipc_contracts::TASK_LIST_PAGES_V1.to_owned(),
        )));
    }
    let mut transport = session.into_inner();
    transport
        .write_frame(business_request_frame(request))
        .await
        .map_err(|error| {
            ClientError::BusinessAmbiguous(format!(
                "TaskCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let frame = tokio::time::timeout(BUSINESS_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::BusinessAmbiguous(format!(
                "business response timeout; endpoint {absence}; not replaying"
            ))
        })?;
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            return Err(ClientError::BusinessAmbiguous(format!(
                "business response lost ({error}); endpoint {absence}; not replaying"
            )));
        }
    };
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::BusinessAmbiguous(format!(
            "business response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::TaskCore(business)) => Ok(business),
        other => Err(ClientError::BusinessAmbiguous(format!(
            "unexpected business reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

/// Runs one business request against the daemon, starting it first when
/// genuinely missing (connect-first plus bounded retry, exactly like the
/// G1 lifecycle). The request executes at most once per call.
#[cfg(unix)]
pub async fn business_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: TaskCoreRequest,
) -> Result<TaskCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v1(endpoint)).await?;
    business_session(session, request, absence_note(endpoint)).await
}

/// Runs one business request against the daemon, starting it first when
/// genuinely missing.
#[cfg(windows)]
pub async fn business_request(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: TaskCoreRequest,
) -> Result<TaskCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v1(pipe_name)).await?;
    business_session(session, request, absence_note(pipe_name)).await
}

/// Performs a version-2 handshake over a connected stream with a fresh
/// session. Execution (`execution_core`) authority requires the
/// negotiated version to be exactly 2; anything lower is a typed error
/// here (before any execution byte is written), never a silent fallback.
async fn handshake_stream_v2<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::execution_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.execution_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: 2,
        }));
    }
    Ok(session)
}

/// Connects to an existing daemon and handshakes at protocol v2. No
/// spawning, no retries.
#[cfg(unix)]
pub async fn connect_and_handshake_v2(
    endpoint: &UnixEndpoint,
) -> Result<ClientSession<UnixStream>, ClientError> {
    let stream = transport_connect(endpoint)
        .await
        .map_err(|error| match error {
            TransportError::EndpointUnavailable { endpoint } => {
                ClientError::DaemonUnavailable(endpoint)
            }
            other => classify_transport(other),
        })?;
    handshake_stream_v2(stream).await
}

/// Connects to an existing daemon and handshakes at protocol v2. No
/// spawning, no retries.
#[cfg(windows)]
pub async fn connect_and_handshake_v2(
    pipe_name: &str,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    let stream = connect_client(pipe_name).map_err(|error| match error {
        TransportError::EndpointUnavailable { endpoint } => {
            ClientError::DaemonUnavailable(endpoint)
        }
        other => classify_transport(other),
    })?;
    handshake_stream_v2(stream).await
}

fn execution_request_frame(request: ExecutionCoreRequest) -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::ExecutionCore(request)),
        }
        .encode_to_vec(),
    )
}

/// Sends one execution request and validates the execution reply. Shared
/// across platforms over any connected v2 session.
///
/// After the request is written, any failure (lost response, undecodable
/// reply, wrong variant, timeout) is [`ClientError::ExecutionAmbiguous`]:
/// `run` is never replayed — the caller re-probes with `status` on the
/// client-minted execution id. A well-formed reply — including a typed
/// execution-error payload — is a successful exchange, not an ambiguity.
async fn execution_session<S>(
    session: ClientSession<S>,
    request: ExecutionCoreRequest,
    absence: &str,
) -> Result<ExecutionCoreResponse, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = session.into_inner();
    transport
        .write_frame(execution_request_frame(request))
        .await
        .map_err(|error| {
            ClientError::ExecutionAmbiguous(format!(
                "ExecutionCoreRequest send failed ({error}); endpoint {absence}; run not replayed — re-probe status"
            ))
        })?;
    let frame = tokio::time::timeout(EXECUTION_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::ExecutionAmbiguous(format!(
                "execution response timeout; endpoint {absence}; run not replayed — re-probe status"
            ))
        })?;
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            return Err(ClientError::ExecutionAmbiguous(format!(
                "execution response lost ({error}); endpoint {absence}; run not replayed — re-probe status"
            )));
        }
    };
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::ExecutionAmbiguous(format!(
            "execution response undecodable ({error}); endpoint {absence}; run not replayed — re-probe status"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::ExecutionCore(business)) => Ok(business),
        other => Err(ClientError::ExecutionAmbiguous(format!(
            "unexpected execution reply ({other:?}); endpoint {absence}; run not replayed — re-probe status"
        ))),
    }
}

/// Runs one execution request against the daemon, starting it first when
/// genuinely missing (connect-first plus bounded retry, exactly like the
/// G1 lifecycle). `run` executes at most once per call.
#[cfg(unix)]
pub async fn execution_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: ExecutionCoreRequest,
) -> Result<ExecutionCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v2(endpoint)).await?;
    execution_session(session, request, absence_note(endpoint)).await
}

/// Runs one execution request against the daemon, starting it first when
/// genuinely missing.
#[cfg(windows)]
pub async fn execution_request(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: ExecutionCoreRequest,
) -> Result<ExecutionCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v2(pipe_name)).await?;
    execution_session(session, request, absence_note(pipe_name)).await
}

/// Performs a protocol-v3 handshake for the bounded G6 approval surface.
async fn handshake_stream_v3<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::policy_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.policy_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V3,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn connect_and_handshake_v3(
    endpoint: &UnixEndpoint,
) -> Result<ClientSession<UnixStream>, ClientError> {
    let stream = transport_connect(endpoint)
        .await
        .map_err(|error| match error {
            TransportError::EndpointUnavailable { endpoint } => {
                ClientError::DaemonUnavailable(endpoint)
            }
            other => classify_transport(other),
        })?;
    handshake_stream_v3(stream).await
}

#[cfg(windows)]
pub async fn connect_and_handshake_v3(
    pipe_name: &str,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    let stream = connect_client(pipe_name).map_err(|error| match error {
        TransportError::EndpointUnavailable { endpoint } => {
            ClientError::DaemonUnavailable(endpoint)
        }
        other => classify_transport(other),
    })?;
    handshake_stream_v3(stream).await
}

fn policy_request_frame(request: PolicyCoreRequest) -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::PolicyCore(request)),
        }
        .encode_to_vec(),
    )
}

async fn policy_session<S>(
    session: ClientSession<S>,
    request: PolicyCoreRequest,
    absence: &str,
) -> Result<PolicyCoreResponse, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = session.into_inner();
    transport
        .write_frame(policy_request_frame(request))
        .await
        .map_err(|error| {
            ClientError::PolicyAmbiguous(format!(
                "PolicyCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let frame = tokio::time::timeout(POLICY_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::PolicyAmbiguous(format!(
                "approval response timeout; endpoint {absence}; not replaying"
            ))
        })?;
    let frame = frame.map_err(|error| {
        ClientError::PolicyAmbiguous(format!(
            "approval response lost ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::PolicyAmbiguous(format!(
            "approval response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::PolicyCore(policy)) => Ok(policy),
        other => Err(ClientError::PolicyAmbiguous(format!(
            "unexpected approval reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

#[cfg(unix)]
pub async fn policy_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: PolicyCoreRequest,
) -> Result<PolicyCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v3(endpoint)).await?;
    policy_session(session, request, absence_note(endpoint)).await
}

#[cfg(windows)]
pub async fn policy_request(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: PolicyCoreRequest,
) -> Result<PolicyCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v3(pipe_name)).await?;
    policy_session(session, request, absence_note(pipe_name)).await
}

/// Performs a handshake for the bounded G7 Human Decision Queue
/// surface. TASK-0177 offers through protocol v8 so TAKEOVER can
/// negotiate; older daemons negotiate down (v4-v7 keep list/get/decide
/// for the older continuations and refuse TAKEOVER typed).
async fn handshake_stream_v4<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::takeover_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.human_decision_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V4,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn connect_and_handshake_v4(
    endpoint: &UnixEndpoint,
) -> Result<ClientSession<UnixStream>, ClientError> {
    let stream = transport_connect(endpoint)
        .await
        .map_err(|error| match error {
            TransportError::EndpointUnavailable { endpoint } => {
                ClientError::DaemonUnavailable(endpoint)
            }
            other => classify_transport(other),
        })?;
    handshake_stream_v4(stream).await
}

#[cfg(windows)]
pub async fn connect_and_handshake_v4(
    pipe_name: &str,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    let stream = connect_client(pipe_name).map_err(|error| match error {
        TransportError::EndpointUnavailable { endpoint } => {
            ClientError::DaemonUnavailable(endpoint)
        }
        other => classify_transport(other),
    })?;
    handshake_stream_v4(stream).await
}

fn human_decision_request_frame(request: HumanDecisionCoreRequest) -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::HumanDecisionCore(request)),
        }
        .encode_to_vec(),
    )
}

async fn human_decision_session<S>(
    session: ClientSession<S>,
    request: HumanDecisionCoreRequest,
    absence: &str,
) -> Result<HumanDecisionCoreResponse, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = session.into_inner();
    transport
        .write_frame(human_decision_request_frame(request))
        .await
        .map_err(|error| {
            ClientError::HumanDecisionAmbiguous(format!(
                "HumanDecisionCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let frame = tokio::time::timeout(HUMAN_DECISION_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::HumanDecisionAmbiguous(format!(
                "human-decision response timeout; endpoint {absence}; not replaying"
            ))
        })?;
    let frame = frame.map_err(|error| {
        ClientError::HumanDecisionAmbiguous(format!(
            "human-decision response lost ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::HumanDecisionAmbiguous(format!(
            "human-decision response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::HumanDecisionCore(response)) => Ok(response),
        other => Err(ClientError::HumanDecisionAmbiguous(format!(
            "unexpected human-decision reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

#[cfg(unix)]
pub async fn human_decision_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: HumanDecisionCoreRequest,
) -> Result<HumanDecisionCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v4(endpoint)).await?;
    human_decision_session(session, request, absence_note(endpoint)).await
}

/// Performs a protocol-v5 handshake for trusted planning operations.
async fn handshake_stream_v5<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::human_decision_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.planning_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V5,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn planning_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: PlanningCoreRequest,
) -> Result<PlanningCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_v5(stream).await
    })
    .await?;
    planning_session(session, request, absence_note(endpoint)).await
}

fn planning_request_frame(request: PlanningCoreRequest) -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::PlanningCore(request)),
        }
        .encode_to_vec(),
    )
}

async fn planning_session<S>(
    session: ClientSession<S>,
    request: PlanningCoreRequest,
    absence: &str,
) -> Result<PlanningCoreResponse, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = session.into_inner();
    transport
        .write_frame(planning_request_frame(request))
        .await
        .map_err(|error| {
            ClientError::PlanningAmbiguous(format!(
                "PlanningCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let frame = tokio::time::timeout(PLANNING_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::PlanningAmbiguous(format!(
                "planning response timeout; endpoint {absence}; not replaying"
            ))
        })?
        .map_err(|error| {
            ClientError::PlanningAmbiguous(format!(
                "planning response lost ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::PlanningAmbiguous(format!(
            "planning response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::PlanningCore(response)) => Ok(response),
        other => Err(ClientError::PlanningAmbiguous(format!(
            "unexpected planning reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

/// Performs a protocol-v7 handshake for the ADR-0039 operator vault.
#[cfg(unix)]
async fn handshake_stream_vault<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::vault_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.vault_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V7,
        }));
    }
    Ok(session)
}

/// Sends one protocol-v7 vault request. A lost or ambiguous reply is
/// [`ClientError::BusinessAmbiguous`] and is never replayed; the caller
/// re-probes with `vault status`.
#[cfg(unix)]
pub async fn vault_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: VaultCoreRequest,
) -> Result<VaultCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_vault(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::VaultCore(request)),
        }
        .encode_to_vec(),
    );
    transport.write_frame(frame).await.map_err(|error| {
        ClientError::BusinessAmbiguous(format!(
            "VaultCoreRequest send failed ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let frame = tokio::time::timeout(VAULT_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::BusinessAmbiguous(format!(
                "vault response timeout; endpoint {absence}; not replaying"
            ))
        })?
        .map_err(|error| {
            ClientError::BusinessAmbiguous(format!(
                "vault response lost ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::BusinessAmbiguous(format!(
            "vault response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::VaultCore(response)) => Ok(response),
        _ => Err(ClientError::BusinessAmbiguous(format!(
            "unexpected vault reply; endpoint {absence}; not replaying"
        ))),
    }
}

/// Performs a protocol-v6 handshake for Task planning-metadata authoring.
#[cfg(unix)]
async fn handshake_stream_v6<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::task_authoring_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.task_authoring_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V6,
        }));
    }
    Ok(session)
}

/// Performs a protocol-v14 handshake for a request that carries the ADR-0051
/// workspace-change intent. An older daemon is refused here, so the field is
/// never sent to a peer that would silently ignore it.
#[cfg(unix)]
async fn handshake_stream_workspace_intent<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::workspace_intent_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    let negotiated = session.negotiated_version().unwrap_or(0);
    if !ipc_contracts::supports_workspace_change_intent_ipc(negotiated) {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated,
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V14,
        }));
    }
    Ok(session)
}

/// Sends one protocol-v6 Task authoring mutation. A lost or ambiguous reply
/// is [`ClientError::BusinessAmbiguous`]; creation is never replayed, and the
/// caller re-probes with `task get`.
#[cfg(unix)]
pub async fn task_authoring_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: TaskAuthoringCoreRequest,
) -> Result<TaskAuthoringCoreResponse, ClientError> {
    let carries_intent = matches!(
        &request.payload,
        Some(ipc_contracts::proto::task_authoring_core_request::Payload::CreatePlanningTask(create))
            if create.requires_workspace_change.is_some()
    );
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        if carries_intent {
            handshake_stream_workspace_intent(stream).await
        } else {
            handshake_stream_v6(stream).await
        }
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::TaskAuthoringCore(request)),
        }
        .encode_to_vec(),
    );
    transport.write_frame(frame).await.map_err(|error| {
        ClientError::BusinessAmbiguous(format!(
            "TaskAuthoringCoreRequest send failed ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let frame = tokio::time::timeout(BUSINESS_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::BusinessAmbiguous(format!(
                "task authoring response timeout; endpoint {absence}; not replaying"
            ))
        })?
        .map_err(|error| {
            ClientError::BusinessAmbiguous(format!(
                "task authoring response lost ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::BusinessAmbiguous(format!(
            "task authoring response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::TaskAuthoringCore(response)) => Ok(response),
        other => Err(ClientError::BusinessAmbiguous(format!(
            "unexpected task authoring reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

/// Performs a protocol-v7 handshake for repository finder reads.
#[cfg(unix)]
async fn handshake_stream_finder<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::finder_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.finder_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V7,
        }));
    }
    Ok(session)
}

/// Sends one protocol-v7 finder read (query page or span reopen). A
/// lost or ambiguous reply is [`ClientError::FinderAmbiguous`]; reads
/// carry no side effects, so the operator may re-issue explicitly,
/// but the client never retries automatically.
#[cfg(unix)]
pub async fn finder_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: FinderCoreRequest,
) -> Result<FinderCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_finder(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::FinderCore(request)),
        }
        .encode_to_vec(),
    );
    transport.write_frame(frame).await.map_err(|error| {
        ClientError::FinderAmbiguous(format!(
            "FinderCoreRequest send failed ({error}); endpoint {absence}; re-issue explicitly"
        ))
    })?;
    let frame = tokio::time::timeout(BUSINESS_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::FinderAmbiguous(format!(
                "finder response timeout; endpoint {absence}; re-issue explicitly"
            ))
        })?
        .map_err(|error| {
            ClientError::FinderAmbiguous(format!(
                "finder response lost ({error}); endpoint {absence}; re-issue explicitly"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::FinderAmbiguous(format!(
            "finder response undecodable ({error}); endpoint {absence}; re-issue explicitly"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::FinderCore(response)) => Ok(response),
        other => Err(ClientError::FinderAmbiguous(format!(
            "unexpected finder reply ({other:?}); endpoint {absence}; re-issue explicitly"
        ))),
    }
}

/// Performs a protocol-v9 handshake for structured memory.
#[cfg(unix)]
async fn handshake_stream_memory<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::memory_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.memory_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V9,
        }));
    }
    Ok(session)
}

/// Sends one protocol-v9 memory exchange. A lost or ambiguous reply is
/// [`ClientError::MemoryAmbiguous`]; mutations are never replayed.
#[cfg(unix)]
pub async fn memory_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    mut request: MemoryCoreRequest,
) -> Result<MemoryCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_memory(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    use ipc_contracts::proto::{
        memory_core_request::Payload as Request, memory_core_response::Payload as Response,
    };
    let mut collected = Vec::new();
    loop {
        let listing = match &request.payload {
            Some(Request::ListEligible(list)) => Some(list.clone()),
            _ => None,
        };
        let frame = Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::MemoryCore(request)),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.map_err(|error| {
            ClientError::MemoryAmbiguous(format!(
                "MemoryCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        let frame = tokio::time::timeout(BUSINESS_RESPONSE_TIMEOUT, transport.read_frame())
            .await
            .map_err(|_| {
                ClientError::MemoryAmbiguous(format!(
                    "memory response timeout; endpoint {absence}; not replaying"
                ))
            })?
            .map_err(|error| {
                ClientError::MemoryAmbiguous(format!(
                    "memory response lost ({error}); endpoint {absence}; not replaying"
                ))
            })?;
        let response = ControlResponse::decode(&frame[..]).map_err(|error| {
            ClientError::MemoryAmbiguous(format!(
                "memory response undecodable ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        match response.payload {
            Some(control_response::Payload::MemoryCore(mut response)) => {
                if let (Some(mut listing), Some(Response::List(page))) =
                    (listing, response.payload.as_mut())
                {
                    let next = std::mem::take(&mut page.next_after_id);
                    let is_empty = page.records.is_empty();
                    collected.append(&mut page.records);
                    if !next.is_empty() {
                        if is_empty
                            || listing
                                .after_id
                                .as_ref()
                                .is_some_and(|previous| &next <= previous)
                        {
                            return Err(ClientError::MemoryAmbiguous(
                                "memory list cursor did not advance".to_owned(),
                            ));
                        }
                        listing.after_id = Some(next);
                        request = MemoryCoreRequest {
                            payload: Some(Request::ListEligible(listing)),
                        };
                        continue;
                    }
                    page.records = collected;
                }
                return Ok(response);
            }
            other => {
                return Err(ClientError::MemoryAmbiguous(format!(
                    "unexpected memory reply ({other:?}); endpoint {absence}; not replaying"
                )))
            }
        }
    }
}

#[cfg(not(unix))]
pub async fn memory_request(
    _endpoint: &str,
    _spawn: impl FnOnce() -> io::Result<Child>,
    _request: MemoryCoreRequest,
) -> Result<MemoryCoreResponse, ClientError> {
    Err(ClientError::NotRunning)
}

/// Performs a protocol-v10 handshake for background routines.
#[cfg(unix)]
async fn handshake_stream_routine<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::routine_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.routine_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V10,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn routine_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    mut request: RoutineCoreRequest,
) -> Result<RoutineCoreResponse, ClientError> {
    use ipc_contracts::proto::routine_core_request::Payload;

    let response_timeout = if matches!(
        &request.payload,
        Some(Payload::Authorize(_) | Payload::Run(_))
    ) {
        ipc_control::USER_PRESENCE_RESPONSE_TIMEOUT
    } else {
        BUSINESS_RESPONSE_TIMEOUT
    };
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_routine(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let mut collected = ipc_contracts::proto::RoutineListResponse::default();
    loop {
        let cursor = match &request.payload {
            Some(Payload::List(page)) => Some(page.cursor.clone()),
            _ => None,
        };
        let frame = Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::RoutineCore(request.clone())),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.map_err(|error| {
            ClientError::RoutineAmbiguous(format!(
                "RoutineCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        let frame = tokio::time::timeout(response_timeout, transport.read_frame())
            .await
            .map_err(|_| {
                ClientError::RoutineAmbiguous(format!(
                    "routine response timeout; endpoint {absence}; not replaying"
                ))
            })?
            .map_err(|error| {
                ClientError::RoutineAmbiguous(format!(
                    "routine response lost ({error}); endpoint {absence}; not replaying"
                ))
            })?;
        let response = ControlResponse::decode(&frame[..]).map_err(|error| {
            ClientError::RoutineAmbiguous(format!(
                "routine response undecodable ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        match response.payload {
            Some(control_response::Payload::RoutineCore(mut response)) => {
                if let (
                    Some(cursor),
                    Some(ipc_contracts::proto::routine_core_response::Payload::List(page)),
                ) = (cursor, response.payload.as_mut())
                {
                    collected.routines.append(&mut page.routines);
                    collected.runs.append(&mut page.runs);
                    if !page.next_cursor.is_empty() {
                        if page.next_cursor <= cursor {
                            return Err(ClientError::RoutineAmbiguous(
                                "routine list cursor did not advance".to_owned(),
                            ));
                        }
                        request.payload =
                            Some(Payload::List(ipc_contracts::proto::RoutineListRequest {
                                cursor: page.next_cursor.clone(),
                                paginated: true,
                            }));
                        continue;
                    }
                    *page = collected;
                }
                return Ok(response);
            }
            other => {
                return Err(ClientError::RoutineAmbiguous(format!(
                    "unexpected routine reply ({other:?}); endpoint {absence}; not replaying"
                )))
            }
        }
    }
}

#[cfg(not(unix))]
pub async fn routine_request(
    _endpoint: &str,
    _spawn: impl FnOnce() -> io::Result<Child>,
    _request: RoutineCoreRequest,
) -> Result<RoutineCoreResponse, ClientError> {
    Err(ClientError::NotRunning)
}

/// Performs a protocol-v11 handshake for remote worker.
#[cfg(unix)]
async fn handshake_stream_worker<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::worker_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.worker_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V11,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn worker_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: WorkerCoreRequest,
) -> Result<WorkerCoreResponse, ClientError> {
    let response_timeout = if matches!(
        request.payload,
        Some(ipc_contracts::proto::worker_core_request::Payload::TerminateJob(_))
    ) {
        ipc_control::USER_PRESENCE_RESPONSE_TIMEOUT
    } else {
        BUSINESS_RESPONSE_TIMEOUT
    };
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_worker(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::WorkerCore(request)),
        }
        .encode_to_vec(),
    );
    transport.write_frame(frame).await.map_err(|error| {
        ClientError::WorkerAmbiguous(format!(
            "WorkerCoreRequest send failed ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let frame = tokio::time::timeout(response_timeout, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::WorkerAmbiguous(format!(
                "worker response timeout; endpoint {absence}; not replaying"
            ))
        })?
        .map_err(|error| {
            ClientError::WorkerAmbiguous(format!(
                "worker response lost ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::WorkerAmbiguous(format!(
            "worker response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::WorkerCore(response)) => Ok(response),
        other => Err(ClientError::WorkerAmbiguous(format!(
            "unexpected worker reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

#[cfg(not(unix))]
pub async fn worker_request(
    _endpoint: &str,
    _spawn: impl FnOnce() -> io::Result<Child>,
    _request: WorkerCoreRequest,
) -> Result<WorkerCoreResponse, ClientError> {
    Err(ClientError::NotRunning)
}

/// Performs a protocol-v12 handshake for cloud/team organizations.
#[cfg(unix)]
async fn handshake_stream_org<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::org_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.org_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V12,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn org_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    mut request: OrgCoreRequest,
) -> Result<OrgCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_org(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    use ipc_contracts::proto::{
        org_core_request::Payload as Request, org_core_response::Payload as Response,
    };
    let mut collected = Vec::new();
    loop {
        let listing = match &request.payload {
            Some(Request::ListUsage(list)) => Some(list.clone()),
            _ => None,
        };
        let frame = Bytes::from(
            ControlRequest {
                payload: Some(control_request::Payload::OrgCore(request)),
            }
            .encode_to_vec(),
        );
        transport.write_frame(frame).await.map_err(|error| {
            ClientError::OrgAmbiguous(format!(
                "OrgCoreRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        let frame = tokio::time::timeout(BUSINESS_RESPONSE_TIMEOUT, transport.read_frame())
            .await
            .map_err(|_| {
                ClientError::OrgAmbiguous(format!(
                    "org response timeout; endpoint {absence}; not replaying"
                ))
            })?
            .map_err(|error| {
                ClientError::OrgAmbiguous(format!(
                    "org response lost ({error}); endpoint {absence}; not replaying"
                ))
            })?;
        let response = ControlResponse::decode(&frame[..]).map_err(|error| {
            ClientError::OrgAmbiguous(format!(
                "org response undecodable ({error}); endpoint {absence}; not replaying"
            ))
        })?;
        match response.payload {
            Some(control_response::Payload::OrgCore(mut response)) => {
                if let (Some(mut listing), Some(Response::List(page))) =
                    (listing, response.payload.as_mut())
                {
                    let next = std::mem::take(&mut page.next_cursor);
                    let is_empty = page.usage.is_empty();
                    collected.append(&mut page.usage);
                    if !next.is_empty() {
                        if is_empty
                            || listing
                                .cursor
                                .as_ref()
                                .is_some_and(|previous| &next <= previous)
                        {
                            return Err(ClientError::OrgAmbiguous(
                                "org list cursor did not advance".to_owned(),
                            ));
                        }
                        listing.cursor = Some(next);
                        request = OrgCoreRequest {
                            payload: Some(Request::ListUsage(listing)),
                        };
                        continue;
                    }
                    page.usage = collected;
                }
                return Ok(response);
            }
            other => {
                return Err(ClientError::OrgAmbiguous(format!(
                    "unexpected org reply ({other:?}); endpoint {absence}; not replaying"
                )))
            }
        }
    }
}

#[cfg(not(unix))]
pub async fn org_request(
    _endpoint: &str,
    _spawn: impl FnOnce() -> io::Result<Child>,
    _request: OrgCoreRequest,
) -> Result<OrgCoreResponse, ClientError> {
    Err(ClientError::NotRunning)
}

#[cfg(unix)]
async fn handshake_stream_widget<S>(stream: S) -> Result<ClientSession<S>, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = ClientSession::new(
        FramedTransport::new(stream),
        ClientConfig::widget_default(CLIENT_KIND_AGENTCTL),
    );
    session
        .perform_handshake()
        .await
        .map_err(classify_control)?;
    if !session.widget_allowed() {
        return Err(ClientError::Control(ControlError::UnsupportedProtocol {
            negotiated: session.negotiated_version().unwrap_or(0),
            required: ipc_contracts::IPC_PROTOCOL_VERSION_V13,
        }));
    }
    Ok(session)
}

#[cfg(unix)]
pub async fn widget_request(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: WidgetCoreRequest,
) -> Result<WidgetCoreResponse, ClientError> {
    let response_timeout = if matches!(
        &request.payload,
        Some(ipc_contracts::proto::widget_core_request::Payload::Start(_))
    ) {
        ipc_control::USER_PRESENCE_RESPONSE_TIMEOUT
    } else {
        BUSINESS_RESPONSE_TIMEOUT
    };
    let session = connect_or_start_with(spawn, || async {
        let stream = transport_connect(endpoint)
            .await
            .map_err(classify_transport)?;
        handshake_stream_widget(stream).await
    })
    .await?;
    let absence = absence_note(endpoint);
    let mut transport = session.into_inner();
    let frame = Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::WidgetCore(request)),
        }
        .encode_to_vec(),
    );
    transport.write_frame(frame).await.map_err(|error| {
        ClientError::WidgetAmbiguous(format!(
            "WidgetCoreRequest send failed ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    let frame = tokio::time::timeout(response_timeout, transport.read_frame())
        .await
        .map_err(|_| {
            ClientError::WidgetAmbiguous(format!(
                "widget response timeout; endpoint {absence}; not replaying"
            ))
        })?
        .map_err(|error| {
            ClientError::WidgetAmbiguous(format!(
                "widget response lost ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::WidgetAmbiguous(format!(
            "widget response undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::WidgetCore(response)) => Ok(response),
        other => Err(ClientError::WidgetAmbiguous(format!(
            "unexpected widget reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

#[cfg(not(unix))]
pub async fn widget_request(
    _endpoint: &str,
    _spawn: impl FnOnce() -> io::Result<Child>,
    _request: WidgetCoreRequest,
) -> Result<WidgetCoreResponse, ClientError> {
    Err(ClientError::NotRunning)
}

/// Writes a fresh device secret to `path` (0600, worker-side local)
/// and returns the public key hex. The secret is never printed or
/// sent to a daemon (CodeQL rust/cleartext-logging).
#[cfg(unix)]
pub fn worker_keygen_to_file(path: &std::path::Path) -> Result<String, String> {
    let (secret, public) = worker_keygen()?;
    write_private_key(path, secret.as_bytes())?;
    Ok(public)
}

/// Generates a device keypair from OS randomness (worker-side, local).
/// Returns (secret_hex, public_hex); the secret never goes to a daemon.
pub fn worker_keygen() -> Result<(String, String), String> {
    let mut secret = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut secret))
        .map_err(|e| format!("keygen randomness failed: {e}"))?;
    let (secret_bytes, public) =
        worker::model::keypair_from_secret(&secret).map_err(|e| e.to_string())?;
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    Ok((hex(&secret_bytes), hex(&public)))
}

/// Signs a challenge locally (worker-side): secret stays in the CLI.
pub fn worker_sign(secret_hex: &str, args: &[String]) -> Result<String, String> {
    use worker::model::{Challenge, ChallengeAction, ChallengeId, DeviceId, JobId};

    let usage = || WORKER_USAGE.to_owned();
    let flag = |name| flag_value(args, name).ok_or_else(usage);
    let action = match (flag("--action")?, flag_value(args, "--evidence")) {
        ("claim", None) => ChallengeAction::Claim,
        ("complete", Some(evidence)) => ChallengeAction::Complete { evidence },
        _ => return Err(usage()),
    };
    let challenge = Challenge::issue(
        ChallengeId::new(flag("--challenge")?).map_err(|error| error.to_string())?,
        DeviceId::new(flag("--device")?).map_err(|error| error.to_string())?,
        JobId::new(flag("--job")?).map_err(|error| error.to_string())?,
        hex_decode::<32>(flag("--nonce")?, "nonce")?,
        0,
    );
    let secret = zeroize::Zeroizing::new(hex_decode::<32>(secret_hex, "secret key")?);
    let sig = worker::model::sign_challenge(&secret, &challenge, action)
        .map_err(|error| error.to_string())?;
    Ok(hex_encode(&sig))
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode<const N: usize>(raw: &str, what: &str) -> Result<[u8; N], String> {
    if raw.len() != N * 2 {
        return Err(format!("{what} must be {} hex chars", N * 2));
    }
    if !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{what} is not hex"));
    }
    let bytes: Vec<u8> = (0..N)
        .map(|i| {
            u8::from_str_radix(&raw[i * 2..i * 2 + 2], 16).map_err(|_| format!("{what} is not hex"))
        })
        .collect::<Result<Vec<u8>, String>>()?;
    bytes
        .try_into()
        .map_err(|_| format!("{what} has wrong length"))
}

/// Writes a fresh account secret to `path` (0600, local only) and
/// returns the public key hex. The secret is never printed or sent.
#[cfg(unix)]
pub fn org_keygen_to_file(path: &std::path::Path) -> Result<String, String> {
    let (secret, public) = org_keygen()?;
    write_private_key(path, secret.as_bytes())?;
    Ok(public)
}

#[cfg(unix)]
fn write_private_key(path: &std::path::Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| format!("cannot create secret file {}: {e}", path.display()))?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .and_then(|()| file.write_all(contents))
        .and_then(|()| file.as_file().sync_all())
        .map_err(|e| format!("cannot write secret file: {e}"))?;
    file.persist_noclobber(path)
        .map_err(|e| format!("cannot install secret file {}: {}", path.display(), e.error))?;
    Ok(())
}

/// Generates an account keypair from OS randomness (local).
/// Returns (secret_hex, public_hex); the secret never goes to a daemon.
pub fn org_keygen() -> Result<(String, String), String> {
    let mut secret = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut secret))
        .map_err(|e| format!("keygen randomness failed: {e}"))?;
    let (secret_bytes, public) =
        org::model::keypair_from_secret(&secret).map_err(|e| e.to_string())?;
    Ok((hex_encode(&secret_bytes), hex_encode(&public)))
}

/// Seals one sync envelope locally (ADR-0047 §3): the account secret
/// and org key stay in the CLI; only the sealed envelope crosses IPC.
#[allow(clippy::too_many_arguments)]
pub fn org_seal_local(
    account_id: &str,
    display_name: &str,
    public_key_hex: &str,
    account_created_at: u64,
    secret_hex: &str,
    org_id: &str,
    org_key_hex: &str,
    kind: &str,
    sensitivity: &str,
    plaintext: &[u8],
    base_revision: u64,
    now: u64,
) -> Result<ipc_contracts::proto::OrgEnvelopeMessage, String> {
    use org::model::{
        AccountId, AccountRecord, EnvelopeKind, OrganizationId, SealRequest, Sensitivity,
        SyncEnvelope,
    };
    let public = hex_decode::<32>(public_key_hex, "public_key")?;
    let secret = zeroize::Zeroizing::new(hex_decode::<32>(secret_hex, "secret")?);
    let org_key = zeroize::Zeroizing::new(hex_decode::<32>(org_key_hex, "org_key")?);
    let author = AccountRecord::register(
        AccountId::new(account_id.to_owned()).map_err(|e| e.to_string())?,
        display_name,
        &public,
        account_created_at,
    )
    .map_err(|e| e.to_string())?;
    let envelope = SyncEnvelope::seal(SealRequest {
        org_id: OrganizationId::new(org_id.to_owned()).map_err(|e| e.to_string())?,
        author: &author,
        author_secret: &secret,
        org_key: &org_key,
        kind: EnvelopeKind::parse(kind).map_err(|e| e.to_string())?,
        revision: base_revision.checked_add(1).ok_or("revision overflow")?,
        base_revision,
        max_sensitivity: Sensitivity::parse(sensitivity).map_err(|e| e.to_string())?,
        plaintext,
        created_at: now,
    })
    .map_err(|e| e.to_string())?;
    Ok(ipc_contracts::proto::OrgEnvelopeMessage {
        envelope_id: envelope.id.to_string(),
        org_id: envelope.org_id.to_string(),
        author_account_id: envelope.author_account_id.to_string(),
        kind: envelope.kind.as_str().to_owned(),
        revision: envelope.revision,
        base_revision: envelope.base_revision,
        max_sensitivity: envelope.max_sensitivity.as_str().to_owned(),
        nonce_hex: hex_encode(&envelope.nonce),
        ciphertext_hex: hex_encode(&envelope.ciphertext),
        signature_hex: hex_encode(&envelope.signature),
        created_at: envelope.created_at,
    })
}

#[cfg(windows)]
pub async fn human_decision_request(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
    request: HumanDecisionCoreRequest,
) -> Result<HumanDecisionCoreResponse, ClientError> {
    let session = connect_or_start_with(spawn, || connect_and_handshake_v4(pipe_name)).await?;
    human_decision_session(session, request, absence_note(pipe_name)).await
}

/// Shared connect-first + spawn-once + bounded-retry lifecycle.
/// `spawn` runs at most once and only after a retryable connect failure;
/// non-retryable failures (security, incompatibility, malformed) return
/// immediately without spawning.
async fn connect_or_start_with<S, F, Fut>(
    spawn: impl FnOnce() -> io::Result<Child>,
    mut connect: F,
) -> Result<ClientSession<S>, ClientError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<ClientSession<S>, ClientError>>,
{
    match connect().await {
        Ok(session) => return Ok(session),
        Err(error) if !is_retryable(&error) => return Err(error),
        Err(_) => {}
    }
    let mut child = spawn()
        .map_err(|error| ClientError::SpawnFailed(format!("failed to spawn agentd: {error}")))?;
    let deadline = Instant::now() + STARTUP_BUDGET;
    for delay in backoff_sequence() {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| ClientError::SpawnFailed(error.to_string()))?
        {
            if status.code() != Some(2) {
                return Err(ClientError::SpawnFailed(format!(
                    "agentd exited during startup ({status}); {}",
                    startup_log_tail()
                )));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        let remaining = deadline - Instant::now();
        tokio::time::sleep(delay.min(remaining)).await;
        match connect().await {
            Ok(session) => return Ok(session),
            Err(error) if !is_retryable(&error) => {
                return Err(startup_exit_or(error, &mut child).await);
            }
            Err(_) => continue,
        }
    }
    match connect().await {
        Ok(session) => Ok(session),
        Err(error) if !is_retryable(&error) => Err(startup_exit_or(error, &mut child).await),
        Err(_) => Err(ClientError::StartupTimeout(startup_log_tail())),
    }
}

/// Grace for a daemon that closed its socket while dying to be reaped.
const STARTUP_EXIT_GRACE: Duration = Duration::from_millis(500);

/// A daemon that dies mid-handshake closes the socket before it exits, so the
/// client first sees a closed connection. When the spawned daemon turns out to
/// have exited with a failure, report that (with its log) instead of the
/// closed-connection symptom. Any other error is returned unchanged.
async fn startup_exit_or(error: ClientError, child: &mut Child) -> ClientError {
    let closed_mid_handshake = matches!(
        &error,
        ClientError::Transport(TransportError::MalformedFrame(_))
            | ClientError::Control(ControlError::Transport(TransportError::MalformedFrame(_)))
    );
    if !closed_mid_handshake {
        return error;
    }
    let deadline = Instant::now() + STARTUP_EXIT_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.code() != Some(2) => {
                return ClientError::SpawnFailed(format!(
                    "agentd exited during startup ({status}); {}",
                    startup_log_tail()
                ));
            }
            Ok(None) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            _ => return error,
        }
    }
}

/// Connects to the daemon, starting it first when genuinely missing.
/// Idempotent: an already-running daemon is reused, never duplicated.
#[cfg(unix)]
pub async fn connect_or_start(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
) -> Result<ClientSession<UnixStream>, ClientError> {
    connect_or_start_with(spawn, || connect_and_handshake(endpoint)).await
}

/// Connects to the daemon, starting it first when genuinely missing.
#[cfg(windows)]
pub async fn connect_or_start(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
) -> Result<ClientSession<NamedPipeClient>, ClientError> {
    connect_or_start_with(spawn, || connect_and_handshake(pipe_name)).await
}

/// Pings the daemon, starting it first when genuinely missing.
#[cfg(unix)]
pub async fn ping(
    endpoint: &UnixEndpoint,
    spawn: impl FnOnce() -> io::Result<Child>,
) -> Result<(), ClientError> {
    let mut session = connect_or_start(endpoint, spawn).await?;
    session.ping().await.map_err(classify_control)
}

/// Pings the daemon, starting it first when genuinely missing.
#[cfg(windows)]
pub async fn ping(
    pipe_name: &str,
    spawn: impl FnOnce() -> io::Result<Child>,
) -> Result<(), ClientError> {
    let mut session = connect_or_start(pipe_name, spawn).await?;
    session.ping().await.map_err(classify_control)
}

fn shutdown_request_frame() -> Bytes {
    Bytes::from(
        ControlRequest {
            payload: Some(control_request::Payload::Shutdown(ShutdownRequest {})),
        }
        .encode_to_vec(),
    )
}

/// Human-readable endpoint presence for ambiguity diagnostics.
#[cfg(unix)]
fn absence_note(endpoint: &UnixEndpoint) -> &'static str {
    if endpoint_absent(endpoint) {
        "endpoint absent"
    } else {
        "endpoint still present"
    }
}

/// Human-readable endpoint presence for ambiguity diagnostics.
#[cfg(windows)]
fn absence_note(pipe_name: &str) -> &'static str {
    if endpoint_absent(pipe_name) {
        "endpoint absent"
    } else {
        "endpoint still present"
    }
}

/// Reports whether the daemon endpoint is gone (Unix).
#[cfg(unix)]
fn endpoint_absent(endpoint: &UnixEndpoint) -> bool {
    inspect_endpoint(&endpoint.socket_path) == EndpointState::Absent
}

/// Reports whether the daemon endpoint is gone (Windows: unopenable as
/// missing means no listener owns the name).
#[cfg(windows)]
fn endpoint_absent(pipe_name: &str) -> bool {
    matches!(
        connect_client(pipe_name),
        Err(TransportError::EndpointUnavailable { .. })
    )
}

/// Waits for endpoint disappearance after an acknowledged shutdown.
#[cfg(unix)]
async fn wait_for_absence(endpoint: &UnixEndpoint) -> Result<(), ClientError> {
    let deadline = Instant::now() + DISAPPEAR_TIMEOUT;
    while Instant::now() < deadline {
        if endpoint_absent(endpoint) {
            return Ok(());
        }
        tokio::time::sleep(ABSENCE_POLL).await;
    }
    if endpoint_absent(endpoint) {
        Ok(())
    } else {
        Err(ClientError::ShutdownTimeout {
            stage: "disappearance",
        })
    }
}

/// Waits for endpoint disappearance after an acknowledged shutdown.
#[cfg(windows)]
async fn wait_for_absence(pipe_name: &str) -> Result<(), ClientError> {
    let deadline = Instant::now() + DISAPPEAR_TIMEOUT;
    while Instant::now() < deadline {
        if endpoint_absent(pipe_name) {
            return Ok(());
        }
        tokio::time::sleep(ABSENCE_POLL).await;
    }
    if endpoint_absent(pipe_name) {
        Ok(())
    } else {
        Err(ClientError::ShutdownTimeout {
            stage: "disappearance",
        })
    }
}

/// Requests graceful shutdown of an existing daemon.
///
/// Never spawns a missing daemon: absence maps to [`ClientError::NotRunning`].
/// After the request is written, any failure (lost response, undecodable
/// reply, wrong variant) is [`ClientError::ShutdownAmbiguous`] and the
/// command is never replayed — callers re-probe daemon state instead.
#[cfg(unix)]
pub async fn shutdown(endpoint: &UnixEndpoint) -> Result<(), ClientError> {
    let session = match connect_and_handshake(endpoint).await {
        Ok(session) => session,
        Err(ClientError::DaemonUnavailable(_)) => return Err(ClientError::NotRunning),
        Err(other) => return Err(other),
    };
    shutdown_session(session, absence_note(endpoint)).await?;
    wait_for_absence(endpoint).await
}

/// Requests graceful shutdown of an existing daemon. Never spawns.
#[cfg(windows)]
pub async fn shutdown(pipe_name: &str) -> Result<(), ClientError> {
    let session = match connect_and_handshake(pipe_name).await {
        Ok(session) => session,
        Err(ClientError::DaemonUnavailable(_)) => return Err(ClientError::NotRunning),
        Err(other) => return Err(other),
    };
    shutdown_session(session, absence_note(pipe_name)).await?;
    wait_for_absence(pipe_name).await
}

/// Sends `ShutdownRequest` and validates the acknowledgement. Shared across
/// platforms over any connected ready session.
async fn shutdown_session<S>(session: ClientSession<S>, absence: &str) -> Result<(), ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = session.into_inner();
    transport
        .write_frame(shutdown_request_frame())
        .await
        .map_err(|error| {
            ClientError::ShutdownAmbiguous(format!(
                "ShutdownRequest send failed ({error}); endpoint {absence}; not replaying"
            ))
        })?;
    let frame = tokio::time::timeout(SHUTDOWN_RESPONSE_TIMEOUT, transport.read_frame())
        .await
        .map_err(|_| ClientError::ShutdownTimeout { stage: "response" })?;
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            return Err(ClientError::ShutdownAmbiguous(format!(
                "ShutdownResponse lost ({error}); endpoint {absence}; not replaying ShutdownRequest"
            )));
        }
    };
    let response = ControlResponse::decode(&frame[..]).map_err(|error| {
        ClientError::ShutdownAmbiguous(format!(
            "ShutdownResponse undecodable ({error}); endpoint {absence}; not replaying"
        ))
    })?;
    match response.payload {
        Some(control_response::Payload::ShutdownDenied(response)) => Err(ClientError::Security(
            format!("shutdown requires OS confirmation: {}", response.reason),
        )),
        Some(control_response::Payload::Shutdown(response)) => match response.denial_reason {
            Some(reason) => Err(ClientError::Security(format!(
                "shutdown requires OS confirmation: {reason}"
            ))),
            None => Ok(()),
        },
        other => Err(ClientError::ShutdownAmbiguous(format!(
            "unexpected shutdown reply ({other:?}); endpoint {absence}; not replaying"
        ))),
    }
}

/// Resolves the sibling `agentd` executable next to the running `agentctl`.
/// Pure and unit-tested; tests inject explicit paths instead.
pub fn daemon_executable_next_to(current_exe: &Path) -> io::Result<PathBuf> {
    let name = if cfg!(windows) {
        "agentd.exe"
    } else {
        "agentd"
    };
    let dir = current_exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "agentctl executable has no parent directory for sibling agentd",
            )
        })?;
    Ok(dir.join(name))
}

/// Spawns the daemon executable directly: no shell, no command strings,
/// no `sh -c`. Stdio is detached so the launcher can exit, and on Unix the
/// daemon starts its own session (its own process group, no controlling
/// terminal): a terminal Ctrl-C or hangup aimed at the launcher's foreground
/// group must not take the daemon and its in-flight executions with it.
pub fn spawn_daemon(exe: &Path) -> io::Result<Child> {
    let mut command = Command::new(exe);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    #[cfg(unix)]
    detach_session(&mut command);
    // stderr goes to a private log in the runtime dir so a failed startup
    // is diagnosable; falls back to /dev/null if the log cannot be opened.
    match open_stderr_log() {
        Some(file) => command.stderr(Stdio::from(file)),
        None => command.stderr(Stdio::null()),
    };
    command.spawn()
}

#[cfg(unix)]
fn detach_session(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: runs between fork and exec in the child; `setsid` is a plain
    // async-signal-safe syscall wrapper that allocates nothing and takes no
    // locks. A failure (the child is already a group leader) aborts the spawn
    // with the OS error instead of silently leaving the daemon attached.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()
                .map(|_| ())
                .map_err(io::Error::from)
        });
    }
}

#[cfg(unix)]
fn open_stderr_log() -> Option<std::fs::File> {
    let endpoint = resolve_endpoint().ok()?;
    ipc_transport::platform::unix::ensure_runtime_dir(&endpoint.runtime_dir).ok()?;
    ipc_transport::platform::unix::open_runtime_log(
        &endpoint,
        ipc_transport::STDERR_LOG_FILE_NAME,
        true,
    )
    .ok()
}

#[cfg(not(unix))]
fn open_stderr_log() -> Option<std::fs::File> {
    None
}

const LOG_TAIL_LINES: usize = 20;
const LOG_LINE_MAX_CHARS: usize = 300;

/// Last lines of the daemon's startup/stderr logs for the timeout error.
/// Best effort: empty when nothing is readable. Lines are length-capped;
/// agentd never logs secret material in these messages.
fn startup_log_tail() -> String {
    #[cfg(unix)]
    {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(endpoint) = resolve_endpoint() else {
            return String::new();
        };
        let mut lines: Vec<String> = Vec::new();
        for name in [
            ipc_transport::STARTUP_LOG_FILE_NAME,
            ipc_transport::STDERR_LOG_FILE_NAME,
        ] {
            if let Ok(mut file) =
                ipc_transport::platform::unix::open_runtime_log(&endpoint, name, false)
            {
                let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
                let start = length.saturating_sub(64 * 1024);
                if file.seek(SeekFrom::Start(start)).is_err() {
                    continue;
                }
                let mut bytes = Vec::new();
                if file.take(64 * 1024).read_to_end(&mut bytes).is_err() {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                lines.extend(text.lines().filter(|l| !l.trim().is_empty()).map(|l| {
                    l.chars()
                        .filter(|ch| !ch.is_control() || *ch == '\t')
                        .take(LOG_LINE_MAX_CHARS)
                        .collect::<String>()
                }));
            }
        }
        // agentd's own log line and the redirected stderr carry the same
        // message; show each distinct message once (stderr has no timestamp).
        let stamped: Vec<String> = lines
            .iter()
            .filter_map(|l| l.rsplit_once(" (unix time ").map(|(m, _)| m.to_owned()))
            .collect();
        lines.retain(|l| l.contains(" (unix time ") || !stamped.contains(l));
        let skip = lines.len().saturating_sub(LOG_TAIL_LINES);
        lines.split_off(skip).join("\n")
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// Spawns the installed sibling `agentd` next to this `agentctl`.
pub fn spawn_sibling_daemon() -> io::Result<Child> {
    let current = std::env::current_exe()?;
    spawn_daemon(&daemon_executable_next_to(&current)?)
}

/// Resolves the canonical production endpoint (Unix).
#[cfg(unix)]
pub fn resolve_production_endpoint() -> Result<UnixEndpoint, ClientError> {
    resolve_endpoint().map_err(classify_transport)
}

/// Resolves the canonical production endpoint (Windows).
#[cfg(windows)]
pub fn resolve_production_endpoint() -> Result<String, ClientError> {
    pipe_name().map_err(classify_transport)
}

/// Output shape for finder results. Identical bytes regardless of
/// TTY: formatting follows only this explicit choice, never the
/// output device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinderFormat {
    Text,
    Json,
}

/// Canonical `find` usage, shared by the parser and `main`.
/// Makes a repository path argument mean the same thing in the daemon as in
/// this invocation. The daemon is long-lived and resolves relative paths
/// against its own working directory, so the CLI sends an absolute path
/// resolved against the CLI's cwd, canonical when the path exists. A path
/// that cannot be canonicalized (missing, unreadable) is still joined onto
/// the cwd so the daemon reports the real error for the intended location.
#[must_use]
pub fn resolve_repository_path(raw: &str) -> String {
    if raw.trim().is_empty() {
        return raw.to_owned();
    }
    let path = Path::new(raw);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return raw.to_owned(),
        }
    };
    absolute
        .canonicalize()
        .unwrap_or(absolute)
        .to_string_lossy()
        .into_owned()
}

pub const FINDER_USAGE: &str = "usage: agentctl find query <repository-path> <text...> [--scope <dir>] [--limit <n>] [--continuation <token>] [--format text|json] | show <repository-path> <evidence-id> [--context <n>] [--format text|json]";

/// Parses `find` argv (after the `find` word) into a wire request plus
/// the output format. Strict: unknown flags, missing values, and
/// stray positionals are usage errors, never guesses.
pub fn parse_finder_args(args: &[String]) -> Result<(FinderCoreRequest, FinderFormat), String> {
    use ipc_contracts::proto::{finder_core_request, FinderQueryRequest, FinderShowRequest};
    let verb = args.first().map(String::as_str).ok_or(FINDER_USAGE)?;
    match verb {
        "query" => {
            let repository_path = resolve_repository_path(args.get(1).ok_or(FINDER_USAGE)?);
            let mut text: Vec<String> = Vec::new();
            let mut scope = String::new();
            let mut limit: u32 = 0;
            let mut continuation = String::new();
            let mut format = FinderFormat::Text;
            let mut rest = &args[2..];
            while let Some((head, tail)) = rest.split_first() {
                if let Some(flag) = head.strip_prefix("--") {
                    let value = tail.first().cloned().ok_or(FINDER_USAGE)?;
                    match flag {
                        "scope" => scope = value,
                        "limit" => {
                            limit = value.parse::<u32>().map_err(|_| FINDER_USAGE)?;
                        }
                        "continuation" => continuation = value,
                        "format" => {
                            format = match value.as_str() {
                                "text" => FinderFormat::Text,
                                "json" => FinderFormat::Json,
                                _ => return Err(FINDER_USAGE.to_owned()),
                            };
                        }
                        _ => return Err(FINDER_USAGE.to_owned()),
                    }
                    rest = &tail[1..];
                } else {
                    text.push(head.clone());
                    rest = tail;
                }
            }
            if text.is_empty() {
                return Err(FINDER_USAGE.to_owned());
            }
            Ok((
                FinderCoreRequest {
                    payload: Some(finder_core_request::Payload::Query(FinderQueryRequest {
                        repository_path,
                        text: text.join(" "),
                        scope,
                        limit,
                        continuation,
                    })),
                },
                format,
            ))
        }
        "show" => {
            let repository_path = resolve_repository_path(args.get(1).ok_or(FINDER_USAGE)?);
            let evidence_id = args.get(2).cloned().ok_or(FINDER_USAGE)?;
            let mut format = FinderFormat::Text;
            let mut context: u32 = 0;
            let mut rest = &args[3..];
            while let Some((head, tail)) = rest.split_first() {
                if head == "--format" {
                    let value = tail.first().cloned().ok_or(FINDER_USAGE)?;
                    format = match value.as_str() {
                        "text" => FinderFormat::Text,
                        "json" => FinderFormat::Json,
                        _ => return Err(FINDER_USAGE.to_owned()),
                    };
                    rest = &tail[1..];
                } else if head == "--context" {
                    let value = tail.first().cloned().ok_or(FINDER_USAGE)?;
                    context = value.parse::<u32>().map_err(|_| FINDER_USAGE)?;
                    rest = &tail[1..];
                } else {
                    return Err(FINDER_USAGE.to_owned());
                }
            }
            Ok((
                FinderCoreRequest {
                    payload: Some(finder_core_request::Payload::Show(FinderShowRequest {
                        repository_path,
                        evidence_id,
                        context_before: context,
                        context_after: context,
                    })),
                },
                format,
            ))
        }
        _ => Err(FINDER_USAGE.to_owned()),
    }
}

/// Renders a finder response for the CLI. `Ok` is stdout text (no
/// trailing newline; the caller terminates the line); `Err` is the
/// stderr message for a FAILURE exit. Errors — including empty
/// payloads — never render as blank success.
pub fn format_finder_response(
    response: &FinderCoreResponse,
    format: FinderFormat,
) -> Result<String, String> {
    use ipc_contracts::proto::finder_core_response;
    match &response.payload {
        Some(finder_core_response::Payload::Page(page)) => Ok(match format {
            FinderFormat::Text => format_text_page(page),
            FinderFormat::Json => format_json_page(page),
        }),
        Some(finder_core_response::Payload::Span(span)) => Ok(match format {
            FinderFormat::Text => format_text_span(span),
            FinderFormat::Json => format_json_span(span),
        }),
        Some(finder_core_response::Payload::Error(error)) => Err(match format {
            FinderFormat::Text => format_text_error(error),
            FinderFormat::Json => format_json_error(error),
        }),
        None => Err(match format {
            FinderFormat::Text => "finder: empty response".to_owned(),
            FinderFormat::Json => "{\"code\":\"empty_response\",\"detail\":\"empty response\",\
                 \"expected_rev\":\"\",\"actual_rev\":\"\"}"
                .to_owned(),
        }),
    }
}

/// Usage text for the `memory` command family.
pub const MEMORY_USAGE: &str = "usage: agentctl memory <capture|get|validate|supersede|retire|list> ...\n  capture --kind SEMANTIC --content <text> --source KIND:REF:REV --confidence 0..1000 --sensitivity PROJECT --anchor KIND:REF:sha256:<hex> --author <ref> [--expires <millis>] [--supersedes <mem_id>]\n  get <mem_id> | validate <mem_id> --validator <ref> | supersede <old_id> <successor_id> | retire <mem_id> | list";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

/// Parses `memory` CLI arguments into one wire request.
pub fn parse_memory_args(args: &[String]) -> Result<MemoryCoreRequest, String> {
    use ipc_contracts::proto::{
        memory_core_request, MemoryAnchor, MemoryCaptureRequest, MemoryGetRequest,
        MemoryListEligibleRequest, MemoryRetireRequest, MemorySourceRef, MemorySupersedeRequest,
        MemoryValidateRequest,
    };
    let usage = || MEMORY_USAGE.to_owned();
    let verb = args.first().map(String::as_str).ok_or_else(usage)?;
    let payload = match verb {
        "capture" => {
            let kind = flag_value(args, "--kind").ok_or_else(usage)?.to_owned();
            let content = flag_value(args, "--content").ok_or_else(usage)?.to_owned();
            let author = flag_value(args, "--author").ok_or_else(usage)?.to_owned();
            let confidence: u32 = flag_value(args, "--confidence")
                .ok_or_else(usage)?
                .parse()
                .map_err(|_| usage())?;
            let sensitivity = flag_value(args, "--sensitivity")
                .unwrap_or("PROJECT")
                .to_owned();
            let mut source_refs = Vec::new();
            let mut anchors = Vec::new();
            let mut expires_at = None;
            let mut rest = &args[1..];
            while let Some((head, tail)) = rest.split_first() {
                let value = tail.first().cloned().ok_or_else(usage)?;
                match head.as_str() {
                    "--source" => {
                        let parts: Vec<&str> = value.splitn(3, ':').collect();
                        if parts.len() != 3 {
                            return Err(usage());
                        }
                        source_refs.push(MemorySourceRef {
                            kind: parts[0].to_owned(),
                            reference: parts[1].to_owned(),
                            revision: parts[2].to_owned(),
                        });
                    }
                    "--anchor" => {
                        let parts: Vec<&str> = value.splitn(3, ':').collect();
                        if parts.len() != 3 {
                            return Err(usage());
                        }
                        anchors.push(MemoryAnchor {
                            kind: parts[0].to_owned(),
                            reference: parts[1].to_owned(),
                            fingerprint: parts[2].to_owned(),
                        });
                    }
                    "--expires" => {
                        expires_at.get_or_insert(value.parse().map_err(|_| usage())?);
                    }
                    _ => {}
                }
                rest = if head.starts_with("--") {
                    &tail[1..]
                } else {
                    tail
                };
            }
            if source_refs.is_empty() {
                return Err(usage());
            }
            memory_core_request::Payload::Capture(MemoryCaptureRequest {
                kind,
                content,
                source_refs,
                confidence,
                sensitivity,
                anchors,
                author_ref: author,
                now_millis: now_millis(),
                expires_at: expires_at.unwrap_or(0),
                supersedes: flag_value(args, "--supersedes").unwrap_or("").to_owned(),
            })
        }
        "get" => memory_core_request::Payload::Get(MemoryGetRequest {
            memory_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "validate" => memory_core_request::Payload::Validate(MemoryValidateRequest {
            memory_id: args.get(1).cloned().ok_or_else(usage)?,
            validator_ref: flag_value(args, "--validator")
                .ok_or_else(usage)?
                .to_owned(),
            now_millis: now_millis(),
        }),
        "supersede" => memory_core_request::Payload::Supersede(MemorySupersedeRequest {
            old_memory_id: args.get(1).cloned().ok_or_else(usage)?,
            successor_id: args.get(2).cloned().ok_or_else(usage)?,
        }),
        "retire" => memory_core_request::Payload::Retire(MemoryRetireRequest {
            memory_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "list" => memory_core_request::Payload::ListEligible(MemoryListEligibleRequest {
            now_millis: now_millis(),
            after_id: Some(String::new()),
        }),
        _ => return Err(usage()),
    };
    Ok(MemoryCoreRequest {
        payload: Some(payload),
    })
}

/// Renders a memory response for the CLI. Errors never render as
/// blank success.
pub fn format_memory_response(response: &MemoryCoreResponse) -> Result<String, String> {
    use ipc_contracts::proto::memory_core_response;
    fn line(r: &ipc_contracts::proto::MemoryRecordResponse) -> String {
        terminal_line(format_args!(
            "{} {} {} conf={} sens={} author={} dedup={} {}",
            r.memory_id,
            r.kind,
            r.trust_state,
            r.confidence,
            r.sensitivity,
            r.author_ref,
            r.deduplicated,
            r.content
        ))
    }
    match &response.payload {
        Some(memory_core_response::Payload::Record(r)) => Ok(line(r)),
        Some(memory_core_response::Payload::List(list)) => {
            let mut out = format!("# memory eligible {}", list.records.len());
            for r in &list.records {
                out.push('\n');
                out.push_str(&line(r));
            }
            Ok(out)
        }
        Some(memory_core_response::Payload::Error(e)) => Err(terminal_line(format_args!(
            "memory {}: {}",
            e.code, e.detail
        ))),
        None => Err("memory: empty response".to_owned()),
    }
}

pub const ROUTINE_USAGE: &str = "usage: agentctl routine <define|authorize|disable|get|run|tick|list> ...\n  define --name <n> --objective <text> --interval <seconds> --scope READ_ONLY --budget <n> --author <ref>\n  authorize <rou_id> --authorizer <ref> | disable <rou_id> | get <rou_id> | run <rou_id> [--evidence <ref>] | tick [--evidence <ref>] | list\n  agentctl daemon <start|status|stop>";

pub fn parse_routine_args(args: &[String]) -> Result<RoutineCoreRequest, String> {
    use ipc_contracts::proto::{
        routine_core_request, RoutineAuthorizeRequest, RoutineDefineRequest, RoutineIdRequest,
        RoutineListRequest, RoutineRunRequest, RoutineTickRequest,
    };
    let usage = || ROUTINE_USAGE.to_owned();
    let verb = args.first().map(String::as_str).ok_or_else(usage)?;
    let payload = match verb {
        "define" => routine_core_request::Payload::Define(RoutineDefineRequest {
            name: flag_value(args, "--name").ok_or_else(usage)?.to_owned(),
            objective: flag_value(args, "--objective")
                .ok_or_else(usage)?
                .to_owned(),
            interval_seconds: flag_value(args, "--interval")
                .ok_or_else(usage)?
                .parse()
                .map_err(|_| usage())?,
            capability_scope: flag_value(args, "--scope")
                .unwrap_or("READ_ONLY")
                .to_owned(),
            budget_max_runs: flag_value(args, "--budget")
                .ok_or_else(usage)?
                .parse()
                .map_err(|_| usage())?,
            author_ref: flag_value(args, "--author").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        "authorize" => routine_core_request::Payload::Authorize(RoutineAuthorizeRequest {
            routine_id: args.get(1).cloned().ok_or_else(usage)?,
            authorizer_ref: flag_value(args, "--authorizer")
                .ok_or_else(usage)?
                .to_owned(),
            now_millis: now_millis(),
        }),
        "disable" => routine_core_request::Payload::Disable(RoutineIdRequest {
            routine_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "get" => routine_core_request::Payload::Get(RoutineIdRequest {
            routine_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "run" => routine_core_request::Payload::Run(RoutineRunRequest {
            routine_id: args.get(1).cloned().ok_or_else(usage)?,
            now_millis: now_millis(),
            evidence_ref: flag_value(args, "--evidence")
                .unwrap_or("evidence:cli-run")
                .to_owned(),
        }),
        "tick" => routine_core_request::Payload::Tick(RoutineTickRequest {
            now_millis: now_millis(),
            evidence_ref: flag_value(args, "--evidence")
                .unwrap_or("evidence:cli-tick")
                .to_owned(),
        }),
        "list" => routine_core_request::Payload::List(RoutineListRequest {
            paginated: true,
            ..Default::default()
        }),
        _ => return Err(usage()),
    };
    Ok(RoutineCoreRequest {
        payload: Some(payload),
    })
}

pub fn format_routine_response(response: &RoutineCoreResponse) -> Result<String, String> {
    use ipc_contracts::proto::routine_core_response;
    fn line(r: &ipc_contracts::proto::RoutineRecordResponse) -> String {
        format!(
            "{} {} {} scope={} budget={} runs={} author={} by={} next={}",
            r.routine_id,
            r.name,
            r.state,
            r.capability_scope,
            r.budget_max_runs,
            r.runs_completed,
            r.author_ref,
            r.authorized_by,
            r.next_run_at
        )
    }
    match &response.payload {
        Some(routine_core_response::Payload::Record(r)) => Ok(line(r)),
        Some(routine_core_response::Payload::Run(r)) => Ok(format!(
            "{} {} {} evidence={}",
            r.run_id, r.routine_id, r.status, r.evidence_ref
        )),
        Some(routine_core_response::Payload::List(list)) => {
            let mut out = format!(
                "# routines {} runs {}",
                list.routines.len(),
                list.runs.len()
            );
            for r in &list.routines {
                out.push('\n');
                out.push_str(&line(r));
            }
            for r in &list.runs {
                out.push_str(&format!(
                    "\n{} {} {} evidence={}",
                    r.run_id, r.routine_id, r.status, r.evidence_ref
                ));
            }
            Ok(out)
        }
        Some(routine_core_response::Payload::Error(e)) => {
            Err(format!("routine {}: {}", e.code, e.detail))
        }
        None => Err("routine: empty response".to_owned()),
    }
}

pub const WORKER_USAGE: &str = "usage: agentctl worker <enroll|revoke|device|devices|offer|jobs|challenge|claim|complete|terminate|keygen|sign> ...\n  enroll --name <n> --public-key <hex64> --by <operator> | revoke <dev_id> | device <dev_id> | devices\n  offer --objective <text> --scope EXECUTION --by <operator> | jobs\n  challenge --device <dev_id> --job <job_id> | claim --job <id> --device <id> --challenge <id> --signature <hex128>\n  complete --job <id> --device <id> --challenge <id> --signature <hex128> --evidence <ref>\n  terminate --job <id> --outcome FAILED|BLOCKED (requires local confirmation)\n  keygen --secret-out <path> (local, secret never printed)\n  sign --secret-file <path> (or --secret-stdin) --challenge <id> --device <id> --nonce <hex64> --job <id> --action claim|complete [--evidence <ref> for complete]";

pub fn parse_worker_args(args: &[String]) -> Result<WorkerCoreRequest, String> {
    use ipc_contracts::proto::{
        worker_core_request, WorkerChallengeRequest, WorkerClaimRequest, WorkerCompleteRequest,
        WorkerDeviceIdRequest, WorkerEnrollRequest, WorkerJobTermination, WorkerListRequest,
        WorkerOfferRequest, WorkerTerminateJobRequest,
    };
    let usage = || WORKER_USAGE.to_owned();
    let verb = args.first().map(String::as_str).ok_or_else(usage)?;
    let payload = match verb {
        "enroll" => worker_core_request::Payload::Enroll(WorkerEnrollRequest {
            name: flag_value(args, "--name").ok_or_else(usage)?.to_owned(),
            public_key_hex: flag_value(args, "--public-key")
                .ok_or_else(usage)?
                .to_owned(),
            enrolled_by: flag_value(args, "--by").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        "revoke" => worker_core_request::Payload::Revoke(WorkerDeviceIdRequest {
            device_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "device" => worker_core_request::Payload::GetDevice(WorkerDeviceIdRequest {
            device_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        "devices" => worker_core_request::Payload::ListDevices(WorkerListRequest {}),
        "offer" => worker_core_request::Payload::Offer(WorkerOfferRequest {
            objective: flag_value(args, "--objective")
                .ok_or_else(usage)?
                .to_owned(),
            capability_scope: flag_value(args, "--scope")
                .unwrap_or("EXECUTION")
                .to_owned(),
            authorized_by: flag_value(args, "--by").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        "jobs" => worker_core_request::Payload::ListJobs(WorkerListRequest {}),
        "terminate" => worker_core_request::Payload::TerminateJob(WorkerTerminateJobRequest {
            job_id: flag_value(args, "--job").ok_or_else(usage)?.to_owned(),
            outcome: match flag_value(args, "--outcome") {
                Some("FAILED") => WorkerJobTermination::Failed as i32,
                Some("BLOCKED") => WorkerJobTermination::Blocked as i32,
                _ => return Err(usage()),
            },
        }),
        "challenge" => worker_core_request::Payload::IssueChallenge(WorkerChallengeRequest {
            device_id: flag_value(args, "--device").ok_or_else(usage)?.to_owned(),
            job_id: flag_value(args, "--job").ok_or_else(usage)?.to_owned(),
            nonce_hex: flag_value(args, "--nonce").unwrap_or_default().to_owned(),
            now_millis: 0,
        }),
        "claim" => worker_core_request::Payload::Claim(WorkerClaimRequest {
            job_id: flag_value(args, "--job").ok_or_else(usage)?.to_owned(),
            device_id: flag_value(args, "--device").ok_or_else(usage)?.to_owned(),
            challenge_id: flag_value(args, "--challenge")
                .ok_or_else(usage)?
                .to_owned(),
            signature_hex: flag_value(args, "--signature")
                .ok_or_else(usage)?
                .to_owned(),
            now_millis: now_millis(),
        }),
        "complete" => worker_core_request::Payload::Complete(WorkerCompleteRequest {
            job_id: flag_value(args, "--job").ok_or_else(usage)?.to_owned(),
            device_id: flag_value(args, "--device").ok_or_else(usage)?.to_owned(),
            challenge_id: flag_value(args, "--challenge")
                .ok_or_else(usage)?
                .to_owned(),
            signature_hex: flag_value(args, "--signature")
                .ok_or_else(usage)?
                .to_owned(),
            evidence_ref: flag_value(args, "--evidence").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        _ => return Err(usage()),
    };
    Ok(WorkerCoreRequest {
        payload: Some(payload),
    })
}

pub const ORG_USAGE: &str = "usage: agentctl org <create|get|archive|account|account-show|team|teams|member|policy|usage|sync|keygen> ...\n  create --name <n> --creator <acc_id> | get <org_id> | archive --org <id> --actor <mem_id> | account --name <n> --public-key <hex64> | account-show <acc_id>\n  team --org <id> --actor <mem_id> --name <n> | teams --org <id>\n  member add --org <id> --actor <mem_id> --account <acc_id> --role <OWNER|ADMIN|MEMBER|VIEWER> [--team <team_id>] | member role --actor <mem_id> --membership <mem_id> --role <R> | member revoke --actor <mem_id> --membership <mem_id> | member list --org <id>\n  policy set --org <id> --actor <mem_id> --ceiling <READ_ONLY|WORKSPACE_WRITE|EXECUTION> --sync-max <PUBLIC|PROJECT|PRIVATE> [--quota <microusd>] --window <seconds> | policy show --org <id>\n  usage record --org <id> --account <acc_id> --kind <EXECUTION|PLANNING|EVALUATION> --units <n> --cost <microusd> --key <k> [--project <ref>] | usage list --org <id> | usage check --org <id> --estimate <microusd>\n  sync head --org <id> | sync seal --account <acc_id> --secret-file <path> (or --secret-stdin) --org <id> --org-key-file <path> (or --org-key-stdin) --kind <KIND> --sensitivity <S> --text-file <path> (or --text-stdin) | sync accept --id <env_id> --org <id> --author <acc_id> --kind <KIND> --revision <n> --base <n> --sensitivity <S> --nonce <hex48> --ciphertext <hex> --signature <hex128> --created <millis> --org-key-file <path> (or --org-key-stdin)\n  keygen --secret-out <path> (local, secret never printed)";

pub const WIDGET_USAGE: &str =
    "usage: agentctl widget <draft <text>|start <text>|status <job>|cancel <job>>";

/// Parses `widget ...`; the flag says whether to wait for the provider.
pub fn parse_widget_args(args: &[String]) -> Result<(WidgetCoreRequest, bool), String> {
    use ipc_contracts::proto::{
        widget_core_request::Payload, WidgetDraftCancelRequest, WidgetDraftStartRequest,
        WidgetDraftStatusRequest,
    };
    let rest = args.get(1..).unwrap_or_default();
    let (payload, wait) = match (args.first().map(String::as_str), rest) {
        (Some("draft"), [_, ..]) => (
            Payload::Start(WidgetDraftStartRequest {
                description: rest.join(" "),
            }),
            true,
        ),
        (Some("start"), [_, ..]) => (
            Payload::Start(WidgetDraftStartRequest {
                description: rest.join(" "),
            }),
            false,
        ),
        (Some("status"), [job_id]) => (
            Payload::Status(WidgetDraftStatusRequest {
                job_id: job_id.clone(),
            }),
            false,
        ),
        (Some("cancel"), [job_id]) => (
            Payload::Cancel(WidgetDraftCancelRequest {
                job_id: job_id.clone(),
            }),
            false,
        ),
        _ => return Err(WIDGET_USAGE.to_owned()),
    };
    Ok((
        WidgetCoreRequest {
            payload: Some(payload),
        },
        wait,
    ))
}

#[must_use]
pub fn widget_is_running(response: &WidgetCoreResponse) -> bool {
    use ipc_contracts::proto::{widget_core_response::Payload, WidgetDraftState};
    matches!(&response.payload, Some(Payload::Status(status))
        if status.state == WidgetDraftState::WidgetDraftRunning as i32)
}

/// The status request for the job this response is about.
#[must_use]
pub fn widget_status_request(response: &WidgetCoreResponse) -> WidgetCoreRequest {
    use ipc_contracts::proto::{
        widget_core_request, widget_core_response::Payload, WidgetDraftStatusRequest,
    };
    let job_id = match &response.payload {
        Some(Payload::Status(status)) => status.job_id.clone(),
        _ => String::new(),
    };
    WidgetCoreRequest {
        payload: Some(widget_core_request::Payload::Status(
            WidgetDraftStatusRequest { job_id },
        )),
    }
}

/// One `key=value` line, stable enough for scripts and the live eval.
pub fn format_widget_response(response: &WidgetCoreResponse) -> Result<String, String> {
    use ipc_contracts::proto::{widget_core_response::Payload, WidgetDraftState};
    match &response.payload {
        Some(Payload::Status(status)) => {
            let job = terminal_field(&status.job_id);
            let state =
                WidgetDraftState::try_from(status.state).unwrap_or(WidgetDraftState::Unspecified);
            Ok(match state {
                WidgetDraftState::WidgetDraftRunning => format!("job={job} state=running"),
                WidgetDraftState::WidgetDraftProposed => format!(
                    "job={job} state=proposed source={} repo={}",
                    terminal_field(&status.source_type),
                    terminal_field(if status.repo.is_empty() {
                        "-"
                    } else {
                        &status.repo
                    })
                ),
                WidgetDraftState::WidgetDraftRefused => format!("job={job} state=refused"),
                WidgetDraftState::WidgetDraftCancelled => format!("job={job} state=cancelled"),
                WidgetDraftState::WidgetDraftFailed => format!(
                    "job={job} state=failed code={} detail={}",
                    terminal_field(&status.failure_code),
                    terminal_field(&status.failure_detail)
                ),
                WidgetDraftState::Unspecified => format!("job={job} state=unknown"),
            })
        }
        Some(Payload::Error(error)) => Err(terminal_line(format_args!(
            "widget request refused: {}",
            error.message
        ))),
        None => Err("empty widget reply".to_owned()),
    }
}

pub fn parse_org_args(args: &[String]) -> Result<OrgCoreRequest, String> {
    use ipc_contracts::proto::{
        org_core_request, OrgAcceptEnvelopeRequest, OrgAccountIdRequest, OrgAddMemberRequest,
        OrgArchiveRequest, OrgChangeRoleRequest, OrgCheckQuotaRequest, OrgCreateRequest,
        OrgCreateTeamRequest, OrgEnvelopeMessage, OrgIdRequest, OrgRecordUsageRequest,
        OrgRegisterAccountRequest, OrgRevokeMemberRequest, OrgWritePolicyRequest,
    };
    let usage = || ORG_USAGE.to_owned();
    let verb = args.first().map(String::as_str).ok_or_else(usage)?;
    let sub = args.get(1).map(String::as_str);
    let payload = match (verb, sub) {
        ("create", _) => org_core_request::Payload::CreateOrg(OrgCreateRequest {
            creator_account_id: flag_value(args, "--creator").ok_or_else(usage)?.to_owned(),
            name: flag_value(args, "--name").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        ("get", _) => org_core_request::Payload::GetOrg(OrgIdRequest {
            org_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        ("archive", _) => org_core_request::Payload::ArchiveOrg(OrgArchiveRequest {
            actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
        }),
        ("account", _) => org_core_request::Payload::RegisterAccount(OrgRegisterAccountRequest {
            display_name: flag_value(args, "--name").ok_or_else(usage)?.to_owned(),
            public_key_hex: flag_value(args, "--public-key")
                .ok_or_else(usage)?
                .to_owned(),
            now_millis: now_millis(),
        }),
        ("account-show", _) => org_core_request::Payload::GetAccount(OrgAccountIdRequest {
            account_id: args.get(1).cloned().ok_or_else(usage)?,
        }),
        ("team", _) => org_core_request::Payload::CreateTeam(OrgCreateTeamRequest {
            actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
            name: flag_value(args, "--name").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        ("teams", _) => org_core_request::Payload::ListTeams(OrgIdRequest {
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
        }),
        ("member", Some("add")) => org_core_request::Payload::AddMember(OrgAddMemberRequest {
            actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
            account_id: flag_value(args, "--account").ok_or_else(usage)?.to_owned(),
            team_id: flag_value(args, "--team").unwrap_or("").to_owned(),
            role: flag_value(args, "--role").ok_or_else(usage)?.to_owned(),
            now_millis: now_millis(),
        }),
        ("member", Some("role")) => org_core_request::Payload::ChangeRole(OrgChangeRoleRequest {
            actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
            membership_id: flag_value(args, "--membership")
                .ok_or_else(usage)?
                .to_owned(),
            role: flag_value(args, "--role").ok_or_else(usage)?.to_owned(),
        }),
        ("member", Some("revoke")) => {
            org_core_request::Payload::RevokeMember(OrgRevokeMemberRequest {
                actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
                membership_id: flag_value(args, "--membership")
                    .ok_or_else(usage)?
                    .to_owned(),
            })
        }
        ("member", Some("list")) => org_core_request::Payload::ListMemberships(OrgIdRequest {
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
        }),
        ("policy", Some("set")) => org_core_request::Payload::WritePolicy(OrgWritePolicyRequest {
            actor_membership_id: flag_value(args, "--actor").ok_or_else(usage)?.to_owned(),
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
            hard_capability_ceiling: flag_value(args, "--ceiling").ok_or_else(usage)?.to_owned(),
            sync_max_sensitivity: flag_value(args, "--sync-max").ok_or_else(usage)?.to_owned(),
            quota_max_cost_microusd: match flag_value(args, "--quota") {
                Some(v) => Some(v.parse().map_err(|_| usage())?),
                None => None,
            },
            quota_window_seconds: flag_value(args, "--window")
                .ok_or_else(usage)?
                .parse()
                .map_err(|_| usage())?,
            now_millis: now_millis(),
        }),
        ("policy", Some("show")) => org_core_request::Payload::GetPolicy(OrgIdRequest {
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
        }),
        ("usage", Some("record")) => {
            org_core_request::Payload::RecordUsage(OrgRecordUsageRequest {
                org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
                account_id: flag_value(args, "--account").ok_or_else(usage)?.to_owned(),
                project_ref: flag_value(args, "--project").unwrap_or("").to_owned(),
                kind: flag_value(args, "--kind").ok_or_else(usage)?.to_owned(),
                units: flag_value(args, "--units")
                    .ok_or_else(usage)?
                    .parse()
                    .map_err(|_| usage())?,
                cost_microusd: flag_value(args, "--cost")
                    .ok_or_else(usage)?
                    .parse()
                    .map_err(|_| usage())?,
                idempotency_key: flag_value(args, "--key").ok_or_else(usage)?.to_owned(),
                now_millis: now_millis(),
            })
        }
        ("usage", Some("list")) => {
            org_core_request::Payload::ListUsage(ipc_contracts::proto::OrgListUsageRequest {
                org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
                cursor: Some(String::new()),
            })
        }
        ("usage", Some("check")) => org_core_request::Payload::CheckQuota(OrgCheckQuotaRequest {
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
            requested_estimate: flag_value(args, "--estimate")
                .ok_or_else(usage)?
                .parse()
                .map_err(|_| usage())?,
            now_millis: now_millis(),
        }),
        ("sync", Some("head")) => org_core_request::Payload::SyncHead(OrgIdRequest {
            org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
        }),
        ("sync", Some("accept")) => {
            org_core_request::Payload::AcceptEnvelope(OrgAcceptEnvelopeRequest {
                envelope: Some(OrgEnvelopeMessage {
                    envelope_id: flag_value(args, "--id").ok_or_else(usage)?.to_owned(),
                    org_id: flag_value(args, "--org").ok_or_else(usage)?.to_owned(),
                    author_account_id: flag_value(args, "--author").ok_or_else(usage)?.to_owned(),
                    kind: flag_value(args, "--kind").ok_or_else(usage)?.to_owned(),
                    revision: flag_value(args, "--revision")
                        .ok_or_else(usage)?
                        .parse()
                        .map_err(|_| usage())?,
                    base_revision: flag_value(args, "--base")
                        .ok_or_else(usage)?
                        .parse()
                        .map_err(|_| usage())?,
                    max_sensitivity: flag_value(args, "--sensitivity")
                        .ok_or_else(usage)?
                        .to_owned(),
                    nonce_hex: flag_value(args, "--nonce").ok_or_else(usage)?.to_owned(),
                    ciphertext_hex: flag_value(args, "--ciphertext")
                        .ok_or_else(usage)?
                        .to_owned(),
                    signature_hex: flag_value(args, "--signature")
                        .ok_or_else(usage)?
                        .to_owned(),
                    created_at: flag_value(args, "--created")
                        .ok_or_else(usage)?
                        .parse()
                        .map_err(|_| usage())?,
                }),
                org_key_hex: read_key_input(args, "--org-key-file")?.to_string(),
            })
        }
        _ => return Err(usage()),
    };
    Ok(OrgCoreRequest {
        payload: Some(payload),
    })
}

pub fn format_org_response(response: &OrgCoreResponse) -> Result<String, String> {
    use ipc_contracts::proto::org_core_response;
    match &response.payload {
        Some(org_core_response::Payload::Account(a)) => Ok(terminal_line(format_args!(
            "{} {} fp={} public={} created={}",
            a.account_id, a.display_name, a.fingerprint, a.public_key_hex, a.created_at
        ))),
        Some(org_core_response::Payload::Organization(o)) => Ok(terminal_line(format_args!(
            "{} {} {} owner_membership={}",
            o.org_id, o.name, o.state, o.owner_membership_id
        ))),
        Some(org_core_response::Payload::Team(t)) => Ok(terminal_line(format_args!(
            "{} {} org={}",
            t.team_id, t.name, t.org_id
        ))),
        Some(org_core_response::Payload::Membership(m)) => Ok(terminal_line(format_args!(
            "{} {} {} role={} team={}",
            m.membership_id, m.account_id, m.state, m.role, m.team_id
        ))),
        Some(org_core_response::Payload::Policy(p)) => Ok(terminal_line(format_args!(
            "{} v{} ceiling={} sync_max={} quota={} window={} by={}",
            p.policy_id,
            p.version,
            p.hard_capability_ceiling,
            p.sync_max_sensitivity,
            p.quota_max_cost_microusd
                .map(|q| q.to_string())
                .unwrap_or_else(|| "none".to_owned()),
            p.quota_window_seconds,
            p.updated_by
        ))),
        Some(org_core_response::Payload::Usage(u)) => Ok(terminal_line(format_args!(
            "{} {} {} units={} cost={} key={}",
            u.usage_id, u.account_id, u.kind, u.units, u.cost_microusd, u.idempotency_key
        ))),
        Some(org_core_response::Payload::List(list)) => {
            let mut out = format!(
                "# teams {} memberships {} usage {}",
                list.teams.len(),
                list.memberships.len(),
                list.usage.len()
            );
            for t in &list.teams {
                out.push('\n');
                out.push_str(&terminal_line(format_args!(
                    "{} {} org={}",
                    t.team_id, t.name, t.org_id
                )));
            }
            for m in &list.memberships {
                out.push('\n');
                out.push_str(&terminal_line(format_args!(
                    "{} {} {} role={} team={}",
                    m.membership_id, m.account_id, m.state, m.role, m.team_id
                )));
            }
            for u in &list.usage {
                out.push('\n');
                out.push_str(&terminal_line(format_args!(
                    "{} {} {} cost={} key={}",
                    u.usage_id, u.account_id, u.kind, u.cost_microusd, u.idempotency_key
                )));
            }
            Ok(out)
        }
        Some(org_core_response::Payload::Head(h)) => {
            Ok(terminal_line(format_args!("{} head={}", h.org_id, h.head)))
        }
        Some(org_core_response::Payload::Quota(q)) => Ok(terminal_line(format_args!(
            "{} quota-ok estimate={}",
            q.org_id, q.requested_estimate
        ))),
        Some(org_core_response::Payload::Plaintext(p)) => {
            const MALFORMED: &str = "org: daemon returned malformed plaintext hex";
            if !p.plaintext_hex.len().is_multiple_of(2) || !p.plaintext_hex.is_ascii() {
                return Err(MALFORMED.to_owned());
            }
            let bytes = (0..p.plaintext_hex.len() / 2)
                .map(|i| {
                    u8::from_str_radix(&p.plaintext_hex[i * 2..i * 2 + 2], 16)
                        .map_err(|_| MALFORMED.to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(terminal_line(format_args!(
                "accepted revision={} plaintext={}",
                p.revision,
                String::from_utf8_lossy(&bytes)
            )))
        }
        Some(org_core_response::Payload::Error(e)) => {
            Err(terminal_line(format_args!("org {}: {}", e.code, e.detail)))
        }
        None => Err("org: empty response".to_owned()),
    }
}

pub fn format_worker_response(response: &WorkerCoreResponse) -> Result<String, String> {
    use ipc_contracts::proto::worker_core_response;
    match &response.payload {
        Some(worker_core_response::Payload::Device(d)) => Ok(format!(
            "{} {} {} fp={} by={}",
            d.device_id, d.name, d.state, d.fingerprint, d.enrolled_by
        )),
        Some(worker_core_response::Payload::Job(j)) => Ok(format!(
            "{} {} {} by={} claimed={} evidence={}",
            j.job_id, j.status, j.capability_scope, j.authorized_by, j.claimed_by, j.evidence_ref
        )),
        Some(worker_core_response::Payload::Challenge(c)) => Ok(format!(
            "{} device={} job={} nonce={}",
            c.challenge_id, c.device_id, c.job_id, c.nonce_hex
        )),
        Some(worker_core_response::Payload::List(list)) => {
            let mut out = format!("# devices {} jobs {}", list.devices.len(), list.jobs.len());
            for d in &list.devices {
                out.push_str(&format!(
                    "\n{} {} {} fp={}",
                    d.device_id, d.name, d.state, d.fingerprint
                ));
            }
            for j in &list.jobs {
                out.push_str(&format!(
                    "\n{} {} claimed={} evidence={}",
                    j.job_id, j.status, j.claimed_by, j.evidence_ref
                ));
            }
            Ok(out)
        }
        Some(worker_core_response::Payload::Error(e)) => {
            Err(format!("worker {}: {}", e.code, e.detail))
        }
        None => Err("worker: empty response".to_owned()),
    }
}

fn dirty_marker(dirty: bool) -> &'static str {
    if dirty {
        "+dirty"
    } else {
        ""
    }
}

fn terminal_control(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
}

pub fn terminal_field(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(terminal_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if terminal_control(ch) => out.extend(ch.escape_unicode()),
            ch => out.push(ch),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn terminal_line(args: std::fmt::Arguments<'_>) -> String {
    let line = args.to_string();
    match terminal_field(&line) {
        std::borrow::Cow::Owned(safe) => safe,
        std::borrow::Cow::Borrowed(_) => line,
    }
}

fn format_text_page(page: &ipc_contracts::proto::FinderPageResponse) -> String {
    let mut out = format!(
        "# finder rev {}{} backend {}/{} total {} returned {}",
        terminal_field(&page.revision),
        dirty_marker(page.dirty),
        terminal_field(&page.backend_name),
        terminal_field(&page.backend_version),
        page.total_hits,
        page.hits.len()
    );
    for hit in &page.hits {
        out.push_str(&format!(
            "\n{}:{}-{}\t{}\t{}",
            terminal_field(&hit.path),
            hit.start_line,
            hit.end_line,
            terminal_field(&hit.evidence_id),
            terminal_field(&hit.excerpt)
        ));
    }
    for skipped in &page.skipped {
        out.push_str(&format!(
            "\n# skip {} {}",
            terminal_field(&skipped.path),
            terminal_field(&skipped.reason)
        ));
        if !skipped.detail.is_empty() {
            out.push_str(&format!(" {}", terminal_field(&skipped.detail)));
        }
    }
    if page.skipped_omitted > 0 {
        out.push_str(&format!(
            "\n# skip {} more sources omitted from this list",
            page.skipped_omitted
        ));
    }
    if !page.continuation.is_empty() {
        out.push_str(&format!("\n# next {}", terminal_field(&page.continuation)));
    }
    out
}

fn format_text_span(span: &ipc_contracts::proto::FinderSpanResponse) -> String {
    // The window names the displayed lines, the core names the
    // verified span inside it. An unset window (both zero, e.g. a
    // historical peer) falls back to the core span; a window that
    // equals the core keeps the exact-span header.
    let (window_start, window_end) = if span.window_start_line == 0 && span.window_end_line == 0 {
        (span.start_line, span.end_line)
    } else {
        (span.window_start_line, span.window_end_line)
    };
    let mut out = if window_start == span.start_line && window_end == span.end_line {
        format!(
            "# finder {}:{}-{} rev {}{} hash {}",
            terminal_field(&span.path),
            span.start_line,
            span.end_line,
            terminal_field(&span.revision),
            dirty_marker(span.dirty),
            terminal_field(&span.content_hash)
        )
    } else {
        format!(
            "# finder {}:{}-{} core {}-{} rev {}{} hash {}",
            terminal_field(&span.path),
            window_start,
            window_end,
            span.start_line,
            span.end_line,
            terminal_field(&span.revision),
            dirty_marker(span.dirty),
            terminal_field(&span.content_hash)
        )
    };
    for line in &span.lines {
        out.push('\n');
        out.push_str(&terminal_field(line));
    }
    out
}

fn format_text_error(error: &ipc_contracts::proto::FinderErrorResponse) -> String {
    if error.expected_rev.is_empty() {
        terminal_line(format_args!("finder {}: {}", error.code, error.detail))
    } else {
        terminal_line(format_args!(
            "finder {}: {} (expected {}, now {})",
            error.code, error.detail, error.expected_rev, error.actual_rev
        ))
    }
}

fn format_json_page(page: &ipc_contracts::proto::FinderPageResponse) -> String {
    let hits: Vec<String> = page
        .hits
        .iter()
        .map(|hit| {
            let terms: Vec<String> = hit
                .matched_terms
                .iter()
                .map(|term| format!("\"{}\"", escape_json(term)))
                .collect();
            format!(
                "{{\"evidence_id\":\"{}\",\"path\":\"{}\",\"start_line\":{},\"end_line\":{},\
                 \"excerpt\":\"{}\",\"matched_terms\":[{}],\"field\":\"{}\",\"rank_score\":{}}}",
                escape_json(&hit.evidence_id),
                escape_json(&hit.path),
                hit.start_line,
                hit.end_line,
                escape_json(&hit.excerpt),
                terms.join(","),
                escape_json(&hit.field),
                hit.rank_score
            )
        })
        .collect();
    let skipped: Vec<String> = page
        .skipped
        .iter()
        .map(|skip| {
            format!(
                "{{\"path\":\"{}\",\"reason\":\"{}\",\"detail\":\"{}\"}}",
                escape_json(&skip.path),
                escape_json(&skip.reason),
                escape_json(&skip.detail)
            )
        })
        .collect();
    // Present only when the daemon bounded the list, so complete pages keep
    // their exact shape.
    let omitted = if page.skipped_omitted > 0 {
        format!(",\"skipped_omitted\":{}", page.skipped_omitted)
    } else {
        String::new()
    };
    format!(
        "{{\"query_text\":\"{}\",\"revision\":\"{}\",\"dirty\":{},\
         \"backend\":{{\"name\":\"{}\",\"version\":\"{}\"}},\
         \"hits\":[{}],\"total_hits\":{},\"skipped\":[{}]{},\"continuation\":\"{}\"}}",
        escape_json(&page.query_text),
        escape_json(&page.revision),
        page.dirty,
        escape_json(&page.backend_name),
        escape_json(&page.backend_version),
        hits.join(","),
        page.total_hits,
        skipped.join(","),
        omitted,
        escape_json(&page.continuation)
    )
}

fn format_json_span(span: &ipc_contracts::proto::FinderSpanResponse) -> String {
    let lines: Vec<String> = span
        .lines
        .iter()
        .map(|line| format!("\"{}\"", escape_json(line)))
        .collect();
    format!(
        "{{\"path\":\"{}\",\"start_line\":{},\"end_line\":{},\
         \"window_start_line\":{},\"window_end_line\":{},\"lines\":[{}],\
         \"content_hash\":\"{}\",\"revision\":\"{}\",\"dirty\":{}}}",
        escape_json(&span.path),
        span.start_line,
        span.end_line,
        span.window_start_line,
        span.window_end_line,
        lines.join(","),
        escape_json(&span.content_hash),
        escape_json(&span.revision),
        span.dirty
    )
}

fn format_json_error(error: &ipc_contracts::proto::FinderErrorResponse) -> String {
    format!(
        "{{\"code\":\"{}\",\"detail\":\"{}\",\"expected_rev\":\"{}\",\"actual_rev\":\"{}\"}}",
        escape_json(&error.code),
        escape_json(&error.detail),
        escape_json(&error.expected_rev),
        escape_json(&error.actual_rev)
    )
}

fn escape_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if terminal_control(ch) => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn finder_display_escapes_fields_and_preserves_record_boundaries() {
        let span = ipc_contracts::proto::FinderSpanResponse {
            path: "some\nfile.txt".to_owned(),
            lines: vec!["a\tb\u{2028}c".to_owned(), "héllo".to_owned()],
            ..Default::default()
        };
        let rendered = format_text_span(&span);
        assert!(rendered.contains("some\\nfile.txt"));
        assert!(rendered.ends_with("\na\\tb\\u{2028}c\nhéllo"));
        assert_eq!(escape_json(&span.lines[0]), "a\\tb\\u2028c");
    }

    #[test]
    fn widget_ambiguity_diagnostic_identifies_the_widget_operation() {
        let message = ClientError::WidgetAmbiguous("reply lost".to_owned()).to_string();
        assert!(message.starts_with("ambiguous widget result"), "{message}");
    }

    #[tokio::test]
    async fn lost_planning_reply_is_reported_as_planning_ambiguity() {
        use ipc_contracts::proto::{planning_core_request, ApplyHumanContinuationRequest};

        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut server = ipc_control::ServerSession::new(
                FramedTransport::new(server),
                ipc_control::ServerConfig::g7_default(),
            );
            server.run_handshake().await.unwrap();
            assert!(matches!(
                server.next_request().await.unwrap(),
                ipc_control::ReadyRequest::Planning(_)
            ));
        });
        let client = handshake_stream_v5(client).await.unwrap();
        let request = PlanningCoreRequest {
            payload: Some(planning_core_request::Payload::ApplyHumanContinuation(
                ApplyHumanContinuationRequest {
                    request_id: "decision-1".to_owned(),
                    context: None,
                },
            )),
        };

        let error = planning_session(client, request, "duplex fixture")
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("ambiguous planning result"),
            "{message}"
        );
        server.await.unwrap();
    }

    #[test]
    fn memory_capture_rejects_invalid_expiry_and_preserves_valid_expiry() {
        use ipc_contracts::proto::memory_core_request::Payload;

        let args = [
            "capture",
            "--kind",
            "SEMANTIC",
            "--content",
            "content",
            "--author",
            "author",
            "--confidence",
            "5",
            "--source",
            "kind:ref:revision",
        ]
        .map(str::to_owned);

        for invalid in ["abc", "-1", "18446744073709551616"] {
            let input = [
                args.as_slice(),
                &["--expires".to_owned(), invalid.to_owned()],
            ]
            .concat();
            assert!(parse_memory_args(&input).is_err(), "accepted {invalid:?}");
        }
        let missing_value = [args.as_slice(), &["--expires".to_owned()]].concat();
        assert!(parse_memory_args(&missing_value).is_err());
        let valid = [args.as_slice(), &["--expires".to_owned(), "123".to_owned()]].concat();
        for (input, expected) in [(args.as_slice(), 0), (valid.as_slice(), 123)] {
            let Some(Payload::Capture(capture)) = parse_memory_args(input).unwrap().payload else {
                panic!("expected a capture request");
            };
            assert_eq!(capture.expires_at, expected);
        }
    }

    #[test]
    fn malformed_org_plaintext_hex_is_refused_without_partial_output() {
        use ipc_contracts::proto::org_core_response;
        let response = |hex: &str| OrgCoreResponse {
            payload: Some(org_core_response::Payload::Plaintext(
                ipc_contracts::proto::OrgPlaintextResponse {
                    plaintext_hex: hex.to_owned(),
                    revision: 7,
                },
            )),
        };
        for malformed in ["\u{1f4a5}", "0", "6fZZ"] {
            assert!(format_org_response(&response(malformed)).is_err());
        }
        assert_eq!(
            format_org_response(&response("6f6b")).unwrap(),
            "accepted revision=7 plaintext=ok"
        );
        assert_eq!(
            format_org_response(&response("")).unwrap(),
            "accepted revision=7 plaintext="
        );
    }

    #[tokio::test]
    async fn shutdown_denial_is_an_error_without_replay() {
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut server = ipc_control::ServerSession::new(
                FramedTransport::new(server),
                ipc_control::ServerConfig::g1_default(),
            );
            server.run_handshake().await.unwrap();
            assert!(matches!(
                server.next_request().await.unwrap(),
                ipc_control::ReadyRequest::Shutdown
            ));
            server
                .respond_shutdown_denied("user_presence_denied")
                .await
                .unwrap();
            assert!(server.is_ready());
            assert!(server.next_request().await.is_err());
        });
        let mut client = ClientSession::new(
            FramedTransport::new(client),
            ClientConfig::execution_default(CLIENT_KIND_AGENTCTL),
        );
        client.perform_handshake().await.unwrap();
        assert!(
            matches!(shutdown_session(client, "duplex fixture").await, Err(ClientError::Security(message)) if message.contains("user_presence_denied"))
        );
        server.await.unwrap();
    }

    #[test]
    fn archive_command_requires_both_organization_and_actor() {
        let args = ["archive", "--org", "org-fixture", "--actor", "mem-owner"].map(str::to_owned);
        let request = parse_org_args(&args).unwrap();
        let Some(ipc_contracts::proto::org_core_request::Payload::ArchiveOrg(request)) =
            request.payload
        else {
            panic!("archive argument did not produce an ArchiveOrg request");
        };
        assert_eq!(request.org_id, "org-fixture");
        assert_eq!(request.actor_membership_id, "mem-owner");
        assert!(parse_org_args(&args[..3]).is_err());
    }

    #[tokio::test]
    async fn missing_page_capability_refuses_before_sending_the_request() {
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut config = ipc_control::ServerConfig::g2_default();
            config.supported_capabilities.clear();
            let mut session = ipc_control::ServerSession::new(FramedTransport::new(server), config);
            session.run_handshake().await.unwrap();
            assert!(session.next_request().await.is_err());
        });
        let session = handshake_stream_v1(client).await.unwrap();
        let request = TaskCoreRequest {
            payload: Some(
                ipc_contracts::proto::task_core_request::Payload::ListProjects(
                    ipc_contracts::proto::ListProjectsRequest {
                        page_size: 1,
                        ..Default::default()
                    },
                ),
            ),
        };
        let error = business_session(session, request, "duplex fixture")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ClientError::Control(ControlError::UnsupportedCapability(_))
        ));
        server.await.unwrap();
    }
    use ipc_contracts::proto::{handshake_response, HandshakeAccepted, HandshakeResponse};
    use ipc_transport::platform::unix::{bind_server as transport_bind, SOCKET_FILE_NAME};
    use std::sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc,
    };

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

    struct Sandbox {
        root: PathBuf,
        endpoint: UnixEndpoint,
    }

    impl Sandbox {
        fn new(suite: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let root =
                PathBuf::from("/tmp").join(format!("acl-{}-{}-{}", std::process::id(), suite, id));
            std::fs::create_dir(&root).expect("sandbox root");
            let runtime_dir = root.join("run");
            let endpoint = UnixEndpoint {
                socket_path: runtime_dir.join(SOCKET_FILE_NAME),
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

    fn spawn_counter() -> Arc<AtomicU32> {
        Arc::new(AtomicU32::new(0))
    }

    /// Fake spawn: counts invocations and spawns a benign process.
    fn inert_spawn(counter: &Arc<AtomicU32>) -> impl FnOnce() -> io::Result<Child> {
        let counter = counter.clone();
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Command::new("true").spawn()
        }
    }

    /// Fake spawn that starts a real in-process daemon on `endpoint`
    /// (plus a benign process handle to satisfy the spawn contract).
    fn daemon_spawn(
        counter: &Arc<AtomicU32>,
        endpoint: &UnixEndpoint,
    ) -> impl FnOnce() -> io::Result<Child> {
        let counter = counter.clone();
        let endpoint = endpoint.clone();
        move || {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = agentd::run_on_endpoint(
                    &endpoint,
                    agentd::DaemonConfig::g1_default().with_confirmed_user_presence_for_tests(),
                )
                .await;
            });
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        }
    }

    async fn wait_ready(endpoint: &UnixEndpoint) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if connect_and_handshake(endpoint).await.is_ok() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("daemon never became ready");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn accept_frame(version: u32) -> Bytes {
        Bytes::from(
            ControlResponse {
                payload: Some(control_response::Payload::Handshake(HandshakeResponse {
                    outcome: Some(handshake_response::Outcome::Accepted(HandshakeAccepted {
                        selected_protocol_version: version,
                        daemon_build_version: "test-daemon".to_owned(),
                        accepted_capabilities: Vec::new(),
                    })),
                })),
            }
            .encode_to_vec(),
        )
    }

    #[test]
    fn backoff_sequence_matches_accepted_profile() {
        let first: Vec<Duration> = backoff_sequence().take(8).collect();
        assert_eq!(
            first,
            vec![
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1000),
                Duration::from_millis(1000),
                Duration::from_millis(1000),
            ]
        );
    }

    #[test]
    fn planned_delays_fit_budget_without_weakening_constants() {
        assert_eq!(STARTUP_BUDGET, Duration::from_secs(10));
        let delays = planned_delays(STARTUP_BUDGET);
        assert_eq!(
            &delays[..6],
            &[
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(800),
                Duration::from_millis(1000),
            ]
        );
        let total: Duration = delays.iter().sum();
        assert!(total <= STARTUP_BUDGET);
        let last = *delays.last().expect("non-empty schedule");
        let next = (last * 2).min(Duration::from_millis(1000));
        assert!(
            total + next > STARTUP_BUDGET,
            "schedule must fill the budget"
        );
    }

    #[test]
    fn retry_classification_fails_closed() {
        assert!(is_retryable(&ClientError::DaemonUnavailable(
            "x".to_owned()
        )));
        assert!(is_retryable(&ClientError::Transport(
            TransportError::EndpointUnavailable {
                endpoint: "x".to_owned()
            }
        )));
        assert!(is_retryable(&ClientError::Control(ControlError::Timeout {
            op: "handshake",
            after: Duration::from_secs(5),
        })));
        assert!(!is_retryable(&ClientError::Security("x".to_owned())));
        assert!(!is_retryable(&ClientError::Transport(
            TransportError::EndpointSecurity("x".to_owned())
        )));
        assert!(!is_retryable(&ClientError::Control(
            ControlError::HandshakeRejected {
                reason: "x".to_owned(),
                daemon_versions: vec![0],
            }
        )));
        assert!(!is_retryable(&ClientError::Control(
            ControlError::UnknownClientKind("x".to_owned())
        )));
        assert!(!is_retryable(&ClientError::StartupTimeout(String::new())));
        assert!(!is_retryable(&ClientError::NotRunning));
        assert!(!is_retryable(&ClientError::SpawnFailed("x".to_owned())));
        // A possibly-committed business mutation is never retried: the
        // caller re-probes with a read instead. G2 has no generic
        // automatic mutation retry.
        assert!(!is_retryable(&ClientError::BusinessAmbiguous(
            "x".to_owned()
        )));
        // Same rule for execution exchanges: `run` is never replayed
        // (re-probe `status` on the client-minted execution id instead).
        assert!(!is_retryable(&ClientError::ExecutionAmbiguous(
            "x".to_owned()
        )));
    }

    /// A daemon that closes the socket while dying is reported by its own
    /// startup failure, not by the closed-connection symptom (F6 race).
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn daemon_that_dies_mid_handshake_reports_its_startup_failure() {
        let mut calls = 0_u32;
        let result = connect_or_start_with::<tokio::io::DuplexStream, _, _>(
            || {
                // Still running at the first liveness check, exits 1 shortly after.
                Command::new("sh").args(["-c", "sleep 0.3; exit 1"]).spawn()
            },
            || {
                calls += 1;
                let first = calls == 1;
                async move {
                    Err(if first {
                        ClientError::DaemonUnavailable("not yet".to_owned())
                    } else {
                        ClientError::Transport(TransportError::MalformedFrame(
                            "connection closed before a frame completed".to_owned(),
                        ))
                    })
                }
            },
        )
        .await;
        let Err(ClientError::SpawnFailed(detail)) = result else {
            panic!("expected SpawnFailed, got {:?}", result.err());
        };
        assert!(detail.contains("agentd exited during startup"), "{detail}");
    }

    #[test]
    fn daemon_executable_resolution_is_explicit_and_testable() {
        assert_eq!(
            daemon_executable_next_to(Path::new("/foo/bar/agentctl")).unwrap(),
            PathBuf::from("/foo/bar/agentd")
        );
        assert!(daemon_executable_next_to(Path::new("agentctl")).is_err());
        let _ = TEST_COUNTER.fetch_add(0, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn connect_first_reuses_running_daemon_without_spawning() {
        let sandbox = Sandbox::new("connectfirst");
        let endpoint = sandbox.endpoint.clone();
        tokio::spawn(async move {
            let _ = agentd::run_on_endpoint(
                &endpoint,
                agentd::DaemonConfig::g1_default().with_confirmed_user_presence_for_tests(),
            )
            .await;
        });
        wait_ready(&sandbox.endpoint).await;
        let counter = spawn_counter();
        let mut session = connect_or_start(&sandbox.endpoint, inert_spawn(&counter))
            .await
            .expect("connect");
        session.ping().await.expect("ping");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "no spawn when daemon runs"
        );
        shutdown(&sandbox.endpoint).await.expect("shutdown");
    }

    #[tokio::test]
    async fn missing_daemon_is_spawned_once_then_converges() {
        let sandbox = Sandbox::new("spawnonce");
        let counter = spawn_counter();
        let mut session =
            connect_or_start(&sandbox.endpoint, daemon_spawn(&counter, &sandbox.endpoint))
                .await
                .expect("converge");
        session.ping().await.expect("ping");
        assert_eq!(counter.load(Ordering::SeqCst), 1, "exactly one spawn");
        shutdown(&sandbox.endpoint).await.expect("shutdown");
    }

    #[tokio::test]
    async fn concurrent_racers_converge_on_one_owner() {
        let sandbox = Sandbox::new("racers");
        let counter = spawn_counter();
        let (first, second) = tokio::join!(
            connect_or_start(&sandbox.endpoint, daemon_spawn(&counter, &sandbox.endpoint)),
            connect_or_start(&sandbox.endpoint, daemon_spawn(&counter, &sandbox.endpoint)),
        );
        let mut first = first.expect("racer one converges");
        let mut second = second.expect("racer two converges");
        first.ping().await.expect("ping one");
        second.ping().await.expect("ping two");
        drop((first, second));
        shutdown(&sandbox.endpoint).await.expect("shutdown");
        assert!(endpoint_absent(&sandbox.endpoint));
    }

    #[tokio::test]
    async fn shutdown_without_daemon_never_spawns() {
        let sandbox = Sandbox::new("notrunning");
        let counter = spawn_counter();
        // No daemon started; shutdown must report absence, not spawn.
        match shutdown(&sandbox.endpoint).await {
            Err(ClientError::NotRunning) => {}
            other => panic!("expected NotRunning, got {other:?}"),
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn shutdown_happy_path_ends_with_absent_endpoint() {
        let sandbox = Sandbox::new("shutdownok");
        let endpoint = sandbox.endpoint.clone();
        let daemon = tokio::spawn(async move {
            agentd::run_on_endpoint(
                &endpoint,
                agentd::DaemonConfig::g1_default().with_confirmed_user_presence_for_tests(),
            )
            .await
        });
        wait_ready(&sandbox.endpoint).await;
        shutdown(&sandbox.endpoint).await.expect("shutdown");
        assert!(endpoint_absent(&sandbox.endpoint));
        let outcome = tokio::time::timeout(Duration::from_secs(10), daemon)
            .await
            .expect("daemon exits")
            .expect("join")
            .expect("clean shutdown");
        assert!(matches!(
            outcome,
            agentd::RunOutcome::ShutdownCompleted { .. }
        ));
    }

    #[tokio::test]
    async fn ambiguous_shutdown_is_never_replayed() {
        let sandbox = Sandbox::new("ambig");
        let listener = transport_bind(&sandbox.endpoint).expect("bind");
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut transport = FramedTransport::new(stream);
            let frame = transport.read_frame().await.expect("read hello");
            let request = ControlRequest::decode(&frame[..]).expect("decode");
            assert!(matches!(
                request.payload,
                Some(control_request::Payload::Handshake(_))
            ));
            transport
                .write_frame(accept_frame(0))
                .await
                .expect("accept");
            // Read exactly one post-handshake frame, then go silent forever.
            let frame = transport.read_frame().await.expect("read shutdown");
            let request = ControlRequest::decode(&frame[..]).expect("decode");
            assert!(matches!(
                request.payload,
                Some(control_request::Payload::Shutdown(_))
            ));
            let frames_seen = 1u32;
            // Catch any (forbidden) replay within a bounded window.
            let replayed = tokio::time::timeout(Duration::from_millis(300), transport.read_frame())
                .await
                .is_ok();
            (frames_seen, replayed)
        });
        match shutdown(&sandbox.endpoint).await {
            Err(ClientError::ShutdownAmbiguous(_)) => {}
            other => panic!("expected ShutdownAmbiguous, got {other:?}"),
        }
        let (frames_seen, replayed) = server_task.await.expect("join");
        assert_eq!(frames_seen, 1, "exactly one ShutdownRequest may be sent");
        assert!(!replayed, "ShutdownRequest must not be replayed");
    }

    #[tokio::test]
    async fn routine_list_follows_cursors_and_aggregates_definitions_and_runs() {
        use ipc_contracts::proto::{
            routine_core_request, routine_core_response, RoutineListResponse,
            RoutineRecordResponse, RoutineRunResponse,
        };
        let sandbox = Sandbox::new("routine-pages");
        let listener = transport_bind(&sandbox.endpoint).unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport = FramedTransport::new(stream);
            transport.read_frame().await.unwrap();
            transport
                .write_frame(accept_frame(ipc_contracts::IPC_PROTOCOL_VERSION_V10))
                .await
                .unwrap();
            for (cursor, page) in [
                (
                    "",
                    RoutineListResponse {
                        routines: vec![RoutineRecordResponse {
                            routine_id: "r".into(),
                            ..Default::default()
                        }],
                        next_cursor: "runs:".into(),
                        ..Default::default()
                    },
                ),
                (
                    "runs:",
                    RoutineListResponse {
                        runs: vec![RoutineRunResponse {
                            run_id: "run".into(),
                            routine_id: "r".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ),
            ] {
                let frame = transport.read_frame().await.unwrap();
                let request = ControlRequest::decode(&frame[..]).unwrap();
                let Some(control_request::Payload::RoutineCore(RoutineCoreRequest {
                    payload: Some(routine_core_request::Payload::List(request)),
                })) = request.payload
                else {
                    panic!("expected list");
                };
                assert_eq!(request.cursor, cursor);
                assert!(request.paginated);
                let response = ControlResponse {
                    payload: Some(control_response::Payload::RoutineCore(
                        RoutineCoreResponse {
                            payload: Some(routine_core_response::Payload::List(page)),
                        },
                    )),
                };
                transport
                    .write_frame(Bytes::from(response.encode_to_vec()))
                    .await
                    .unwrap();
            }
        });
        let request = parse_routine_args(&["list".to_owned()]).unwrap();
        let response = routine_request(&sandbox.endpoint, || panic!("peer is listening"), request)
            .await
            .unwrap();
        peer.await.unwrap();
        let Some(routine_core_response::Payload::List(page)) = response.payload else {
            panic!("expected list");
        };
        assert_eq!(page.routines[0].routine_id, "r");
        assert_eq!(page.runs[0].run_id, "run");
        assert!(page.next_cursor.is_empty());
    }

    #[tokio::test]
    async fn confirmation_requests_wait_for_the_daemon_after_five_seconds() {
        use ipc_contracts::proto::{
            routine_core_response::Payload as RoutineReply,
            widget_core_response::Payload as WidgetReply, RoutineRecordResponse,
            RoutineRunResponse, WidgetDraftStatus,
        };

        let authorize = parse_routine_args(
            &["authorize", "routine-1", "--authorizer", "operator"].map(str::to_owned),
        )
        .unwrap();
        let run = parse_routine_args(&["run", "routine-1"].map(str::to_owned)).unwrap();
        let (start, _) =
            parse_widget_args(&["start", "repository stars"].map(str::to_owned)).unwrap();
        let authorized = RoutineCoreResponse {
            payload: Some(RoutineReply::Record(RoutineRecordResponse {
                routine_id: "routine-1".to_owned(),
                ..Default::default()
            })),
        };
        let ran = RoutineCoreResponse {
            payload: Some(RoutineReply::Run(RoutineRunResponse {
                run_id: "run-confirmed".to_owned(),
                ..Default::default()
            })),
        };
        let started = WidgetCoreResponse {
            payload: Some(WidgetReply::Status(WidgetDraftStatus {
                job_id: "draft-confirmed".to_owned(),
                ..Default::default()
            })),
        };

        let routine_exchange = |request: RoutineCoreRequest, reply: RoutineCoreResponse| async move {
            let sandbox = Sandbox::new("slow-routine");
            let peer = slow_confirmation_peer(
                &sandbox.endpoint,
                ipc_contracts::IPC_PROTOCOL_VERSION_V10,
                control_request::Payload::RoutineCore(request.clone()),
                control_response::Payload::RoutineCore(reply.clone()),
            );
            let response =
                routine_request(&sandbox.endpoint, || panic!("peer is listening"), request)
                    .await
                    .unwrap();
            peer.await.unwrap().unwrap();
            assert_eq!(response, reply);
        };
        let widget_exchange = async {
            let sandbox = Sandbox::new("slow-widget");
            let peer = slow_confirmation_peer(
                &sandbox.endpoint,
                ipc_contracts::IPC_PROTOCOL_VERSION_V13,
                control_request::Payload::WidgetCore(start.clone()),
                control_response::Payload::WidgetCore(started.clone()),
            );
            let response = widget_request(&sandbox.endpoint, || panic!("peer is listening"), start)
                .await
                .unwrap();
            peer.await.unwrap().unwrap();
            assert_eq!(response, started);
        };

        tokio::join!(
            routine_exchange(authorize, authorized),
            routine_exchange(run, ran),
            widget_exchange
        );
    }

    fn slow_confirmation_peer(
        endpoint: &UnixEndpoint,
        protocol: u32,
        expected: control_request::Payload,
        reply: control_response::Payload,
    ) -> tokio::task::JoinHandle<Result<(), TransportError>> {
        let listener = transport_bind(endpoint).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut transport = FramedTransport::new(stream);
            let hello = transport.read_frame().await.unwrap();
            assert!(matches!(
                ControlRequest::decode(&hello[..]).unwrap().payload,
                Some(control_request::Payload::Handshake(_))
            ));
            transport.write_frame(accept_frame(protocol)).await.unwrap();
            let request = transport.read_frame().await.unwrap();
            assert_eq!(
                ControlRequest::decode(&request[..]).unwrap().payload,
                Some(expected)
            );
            tokio::time::sleep(Duration::from_secs(6)).await;
            transport
                .write_frame(
                    ControlResponse {
                        payload: Some(reply),
                    }
                    .encode_to_vec()
                    .into(),
                )
                .await
        })
    }

    #[test]
    fn finder_relative_repository_path_is_resolved_against_the_cli_cwd() {
        let expected = std::env::current_dir()
            .unwrap()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (query, _) = parse_finder_args(&finder_args(&["query", ".", "foo"])).unwrap();
        let (show, _) = parse_finder_args(&finder_args(&["show", ".", "ev-1"])).unwrap();
        match (query.payload, show.payload) {
            (
                Some(ipc_contracts::proto::finder_core_request::Payload::Query(query)),
                Some(ipc_contracts::proto::finder_core_request::Payload::Show(show)),
            ) => {
                assert_eq!(query.repository_path, expected);
                assert_eq!(show.repository_path, expected);
            }
            other => panic!("unexpected payloads {other:?}"),
        }
    }

    #[test]
    fn resolve_repository_path_keeps_missing_absolute_paths_and_blank_input() {
        assert_eq!(
            resolve_repository_path("/definitely/not/here"),
            "/definitely/not/here"
        );
        assert_eq!(resolve_repository_path(""), "");
    }

    fn finder_args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn parses_query_with_joined_text() {
        let (request, format) =
            parse_finder_args(&finder_args(&["query", "/repo", "foo", "bar"])).unwrap();
        match request.payload {
            Some(ipc_contracts::proto::finder_core_request::Payload::Query(query)) => {
                assert_eq!(query.repository_path, "/repo");
                assert_eq!(query.text, "foo bar");
                assert_eq!(query.limit, 0);
                assert!(query.scope.is_empty());
                assert!(query.continuation.is_empty());
            }
            other => panic!("expected query payload, got {other:?}"),
        }
        assert_eq!(format, FinderFormat::Text);
    }

    #[test]
    fn parses_query_flags() {
        let (request, format) = parse_finder_args(&finder_args(&[
            "query",
            "/repo",
            "needle",
            "--scope",
            "src",
            "--limit",
            "5",
            "--continuation",
            "tok",
            "--format",
            "json",
        ]))
        .unwrap();
        match request.payload {
            Some(ipc_contracts::proto::finder_core_request::Payload::Query(query)) => {
                assert_eq!(query.text, "needle");
                assert_eq!(query.scope, "src");
                assert_eq!(query.limit, 5);
                assert_eq!(query.continuation, "tok");
            }
            other => panic!("expected query payload, got {other:?}"),
        }
        assert_eq!(format, FinderFormat::Json);
    }

    #[test]
    fn rejects_bad_finder_argv() {
        for argv in [
            vec![],
            vec!["query"],
            vec!["query", "/repo"],
            vec!["query", "/repo", "x", "--limit", "x"],
            vec!["query", "/repo", "x", "--bogus", "y"],
            vec!["query", "/repo", "x", "--format", "yaml"],
            vec!["show"],
            vec!["show", "/repo"],
            vec!["show", "/repo", "id", "extra"],
            vec!["show", "/repo", "id", "--context", "x"],
            vec!["show", "/repo", "id", "--context"],
            vec!["show", "/repo", "id", "--format"],
            vec!["delete", "/repo"],
        ] {
            let words: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
            assert!(
                parse_finder_args(&words).is_err(),
                "argv {argv:?} must be rejected"
            );
        }
    }

    #[test]
    fn parses_show() {
        let (request, format) =
            parse_finder_args(&finder_args(&["show", "/repo", "rf1.id"])).unwrap();
        match request.payload {
            Some(ipc_contracts::proto::finder_core_request::Payload::Show(show)) => {
                assert_eq!(show.repository_path, "/repo");
                assert_eq!(show.evidence_id, "rf1.id");
                assert_eq!(show.context_before, 0);
                assert_eq!(show.context_after, 0);
            }
            other => panic!("expected show payload, got {other:?}"),
        }
        assert_eq!(format, FinderFormat::Text);
    }

    #[test]
    fn parses_show_context() {
        let (request, _) =
            parse_finder_args(&finder_args(&["show", "/repo", "rf1.id", "--context", "3"]))
                .unwrap();
        match request.payload {
            Some(ipc_contracts::proto::finder_core_request::Payload::Show(show)) => {
                // Symmetric: one flag widens both sides equally.
                assert_eq!(show.context_before, 3);
                assert_eq!(show.context_after, 3);
            }
            other => panic!("expected show payload, got {other:?}"),
        }
    }

    fn sample_page() -> FinderCoreResponse {
        use ipc_contracts::proto::{
            finder_core_response, FinderHit, FinderPageResponse, FinderSkipped,
        };
        FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Page(FinderPageResponse {
                query_text: "needle".to_owned(),
                revision: "abc123".to_owned(),
                dirty: true,
                backend_name: "finder-local".to_owned(),
                backend_version: "0.1.0".to_owned(),
                hits: vec![FinderHit {
                    evidence_id: "rf1.ev".to_owned(),
                    path: "src/a.rs".to_owned(),
                    start_line: 3,
                    end_line: 3,
                    excerpt: "let needle = 1;".to_owned(),
                    matched_terms: vec!["needle".to_owned()],
                    field: "content".to_owned(),
                    rank_score: 1,
                }],
                total_hits: 3,
                skipped: vec![FinderSkipped {
                    path: "bin/blob".to_owned(),
                    reason: "binary".to_owned(),
                    detail: String::new(),
                }],
                continuation: "rfc1.tok".to_owned(),
                skipped_omitted: 0,
            })),
        }
    }

    #[test]
    fn formats_text_page() {
        let text = format_finder_response(&sample_page(), FinderFormat::Text).unwrap();
        assert_eq!(
            text,
            "# finder rev abc123+dirty backend finder-local/0.1.0 total 3 returned 1\n\
             src/a.rs:3-3\trf1.ev\tlet needle = 1;\n\
             # skip bin/blob binary\n\
             # next rfc1.tok"
        );
    }

    #[test]
    fn formats_omitted_skipped_count_in_text_and_json() {
        let mut response = sample_page();
        match response.payload.as_mut().unwrap() {
            ipc_contracts::proto::finder_core_response::Payload::Page(page) => {
                page.skipped_omitted = 41;
            }
            _ => unreachable!(),
        }
        let text = format_finder_response(&response, FinderFormat::Text).unwrap();
        assert!(
            text.contains("# skip 41 more sources omitted from this list\n# next rfc1.tok"),
            "{text}"
        );
        let json = format_finder_response(&response, FinderFormat::Json).unwrap();
        assert!(
            json.contains("\"skipped_omitted\":41,\"continuation\":\"rfc1.tok\""),
            "{json}"
        );
    }

    #[test]
    fn formats_text_span() {
        use ipc_contracts::proto::{finder_core_response, FinderSpanResponse};
        let response = FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Span(FinderSpanResponse {
                path: "src/a.rs".to_owned(),
                start_line: 3,
                end_line: 4,
                window_start_line: 3,
                window_end_line: 4,
                lines: vec!["let a = 1;".to_owned(), "let b = 2;".to_owned()],
                content_hash: "0123abcd".to_owned(),
                revision: "abc123".to_owned(),
                dirty: false,
            })),
        };
        let text = format_finder_response(&response, FinderFormat::Text).unwrap();
        assert_eq!(
            text,
            "# finder src/a.rs:3-4 rev abc123 hash 0123abcd\nlet a = 1;\nlet b = 2;"
        );
    }

    #[test]
    fn formats_text_span_with_window() {
        use ipc_contracts::proto::{finder_core_response, FinderSpanResponse};
        let response = FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Span(FinderSpanResponse {
                path: "src/a.rs".to_owned(),
                start_line: 3,
                end_line: 3,
                window_start_line: 1,
                window_end_line: 5,
                lines: vec![
                    "l1".to_owned(),
                    "l2".to_owned(),
                    "l3".to_owned(),
                    "l4".to_owned(),
                    "l5".to_owned(),
                ],
                content_hash: "0123abcd".to_owned(),
                revision: "abc123".to_owned(),
                dirty: false,
            })),
        };
        let text = format_finder_response(&response, FinderFormat::Text).unwrap();
        assert_eq!(
            text,
            "# finder src/a.rs:1-5 core 3-3 rev abc123 hash 0123abcd\nl1\nl2\nl3\nl4\nl5"
        );
    }

    #[test]
    fn formats_text_error_with_revs() {
        use ipc_contracts::proto::{finder_core_response, FinderErrorResponse};
        for (code, detail, expected, actual, message) in [
            (
                "stale",
                "evidence revision moved",
                "r1",
                "r2",
                "finder stale: evidence revision moved (expected r1, now r2)",
            ),
            (
                "unknown_evidence",
                "file cannot be read",
                "",
                "",
                "finder unknown_evidence: file cannot be read",
            ),
        ] {
            let response = FinderCoreResponse {
                payload: Some(finder_core_response::Payload::Error(FinderErrorResponse {
                    code: code.to_owned(),
                    detail: detail.to_owned(),
                    expected_rev: expected.to_owned(),
                    actual_rev: actual.to_owned(),
                })),
            };
            assert_eq!(
                format_finder_response(&response, FinderFormat::Text).unwrap_err(),
                message
            );
        }
    }

    #[test]
    fn formats_json_page_with_escaping() {
        use ipc_contracts::proto::{finder_core_response, FinderHit, FinderPageResponse};
        let response = FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Page(FinderPageResponse {
                query_text: "a\"b".to_owned(),
                revision: "r".to_owned(),
                dirty: false,
                backend_name: "b".to_owned(),
                backend_version: "v".to_owned(),
                hits: vec![FinderHit {
                    evidence_id: "e".to_owned(),
                    path: "p".to_owned(),
                    start_line: 1,
                    end_line: 1,
                    excerpt: "x\"y\nz\t\\u{1}é".to_owned(),
                    matched_terms: vec!["m".to_owned()],
                    field: "content".to_owned(),
                    rank_score: 2,
                }],
                total_hits: 1,
                skipped: Vec::new(),
                continuation: String::new(),
                skipped_omitted: 0,
            })),
        };
        let json = format_finder_response(&response, FinderFormat::Json).unwrap();
        assert_eq!(
            json,
            "{\"query_text\":\"a\\\"b\",\"revision\":\"r\",\"dirty\":false,\
             \"backend\":{\"name\":\"b\",\"version\":\"v\"},\
             \"hits\":[{\"evidence_id\":\"e\",\"path\":\"p\",\"start_line\":1,\"end_line\":1,\
             \"excerpt\":\"x\\\"y\\nz\\t\\\\u{1}é\",\"matched_terms\":[\"m\"],\
             \"field\":\"content\",\"rank_score\":2}],\
             \"total_hits\":1,\"skipped\":[],\"continuation\":\"\"}"
        );
    }

    #[test]
    fn formats_json_span_and_error() {
        use ipc_contracts::proto::{finder_core_response, FinderErrorResponse, FinderSpanResponse};
        let span = FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Span(FinderSpanResponse {
                path: "p".to_owned(),
                start_line: 2,
                end_line: 2,
                window_start_line: 1,
                window_end_line: 3,
                lines: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
                content_hash: "h".to_owned(),
                revision: "r".to_owned(),
                dirty: true,
            })),
        };
        assert_eq!(
            format_finder_response(&span, FinderFormat::Json).unwrap(),
            "{\"path\":\"p\",\"start_line\":2,\"end_line\":2,\
             \"window_start_line\":1,\"window_end_line\":3,\"lines\":[\"a\",\"b\",\"c\"],\
             \"content_hash\":\"h\",\"revision\":\"r\",\"dirty\":true}"
        );
        let error = FinderCoreResponse {
            payload: Some(finder_core_response::Payload::Error(FinderErrorResponse {
                code: "stale".to_owned(),
                detail: "moved".to_owned(),
                expected_rev: "r1".to_owned(),
                actual_rev: "r2".to_owned(),
            })),
        };
        assert_eq!(
            format_finder_response(&error, FinderFormat::Json).unwrap_err(),
            "{\"code\":\"stale\",\"detail\":\"moved\",\"expected_rev\":\"r1\",\"actual_rev\":\"r2\"}"
        );
        let empty = FinderCoreResponse { payload: None };
        assert!(
            format_finder_response(&empty, FinderFormat::Text).is_err(),
            "empty payload must fail, never render blank success"
        );
    }
}
