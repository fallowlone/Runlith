# IPC — Local Control Contract

> Architecture semantics for versioned local IPC between local clients
> (Tauri host, `agentctl`) and `agentd`. The machine-readable message shape
> is canonical in
> [`../../crates/ipc-contracts/proto/agentd_control.proto`](../../crates/ipc-contracts/proto/agentd_control.proto);
> this document explains what Protobuf alone cannot express, and records the
> accepted G1 implementation profile. Documents accepted architecture;
> implements nothing.
>
> - Binding rules: [`INVARIANTS.md`](./INVARIANTS.md) (esp. INV-026)
> - Decision: [`adr/ADR-0003-local-ipc.md`](./adr/ADR-0003-local-ipc.md) (with G1 implementation profile)
> - Privilege boundary: [`../security/TRUST_BOUNDARIES.md`](../security/TRUST_BOUNDARIES.md) (TB2)
> - IPC threat: [`../security/THREAT_MODEL.md`](../security/THREAT_MODEL.md) (THR-003)
> - Locality: [`../privacy/PRIVACY_ARCHITECTURE.md`](../privacy/PRIVACY_ARCHITECTURE.md) (§1)
> - Baseline: `AI_ENGINEERING_OS_ARCHITECTURE_SOURCE_OF_TRUTH.md` §9

## 1. Purpose and topology

```text
Tauri Host / agentctl
 |
 | local typed IPC
 v
 agentd
```

Local clients need a versioned, typed, language-independent channel to the
local daemon (Rust now, Go tooling later). IPC here is the TB2 privilege
boundary, not a trusted backplane.

## 2. Transport

```text
macOS/Linux → Unix Domain Socket
Windows     → Named Pipe
```

Canonical message serialization is Protobuf. Protobuf does NOT imply gRPC:
no `service` definition exists, none is added, and G1 introduces no
`tonic`, gRPC, or HTTP/2 — G1 uses Protobuf messages over our local framed
byte transport. Core desktop IPC never uses localhost HTTP, WebSocket,
REST, gRPC, or TCP sockets.

Both transports are normalized as a full-duplex byte stream: UDS stream on
Unix, Named Pipe Byte mode on Windows. Windows message-mode framing is
never relied upon, so both platforms share the same application-level
framing contract.

## 3. Control-plane scope (G1 bootstrap)

The G1 flow is limited to start, handshake, ping, version negotiation,
reconnect, and shutdown — nothing here expands that surface. The Protobuf
contract covers only the IPC-visible subset: handshake, ping, shutdown.
`start` is process/lifecycle behavior (detect daemon unavailable → start
`agentd` → connect → handshake), never a Protobuf message to a daemon
that is not running — no `StartDaemonRequest` exists. `reconnect` is
connection lifecycle behavior (re-establish transport, then handshake
again), never an IPC message — no `ReconnectRequest` exists, and
reconnect must not assume old in-memory connection state survived. No
Task, project, scheduler, provider, runner, memory, context, Git,
worktree, event, security-runner, browser, document, cloud, or telemetry
messages exist at this stage.

G1 protocol behavior is sequential: one in-flight request per connection
(`request → response → next request`). G1 therefore needs no `request_id`,
`response_id`, multiplexing, or out-of-order responses; the proto is not
modified to add them. Future protocol versions may add multiplexing if
justified.

## 4. Handshake semantics

Every newly connected stream must begin with `HandshakeRequest` before any
`PingRequest` or `ShutdownRequest`: new connection → handshake → accepted
→ normal G1 control requests. No successful handshake means no normal
control operations. Within one connection exactly one initial handshake is
allowed — a second `HandshakeRequest` after successful negotiation is a
protocol violation. A reconnect is a new transport plus a new handshake,
never restoration of socket-local state.

The client advertises `supported_protocol_versions`, a descriptive
`client_kind`, a diagnostic `client_build_version`, and
`requested_capabilities`; the daemon selects one compatible version or
rejects. Rejection carries a diagnostic `reason` plus
`daemon_supported_protocol_versions` so a wrong-version peer is observable
and testable.

Initial G1 versions: the existing bootstrap protocol number `0` is
preserved — no version bump merely because negotiation is now
implemented. Initial daemon supported set is `{0}`; initial clients
support `{0}`. Later versions may coexist during migrations. When multiple
versions eventually exist, the daemon selects the highest numeric protocol
version present in both sets; with no intersection it sends
`HandshakeRejected` followed by connection termination.

G1 recognized client kinds are exactly `tauri-host` and `agentctl`. An
unknown client kind yields `HandshakeRejected` for bootstrap compatibility
control. `client_kind` is descriptive metadata and MUST NOT authorize
privileged operations — a caller claiming `tauri-host` does not prove it
is Tauri, and `client_kind` is never used as an authorization credential.

G1 has no mandatory optional capability identifiers, so
`requested_capabilities` may be empty. Unknown requested capabilities are
not accepted, but do not by themselves require handshake rejection;
`accepted_capabilities` is the recognized supported subset. No closed
capability registry is invented in G1. A claimed or negotiated capability
is neither permission nor authentication, and grants no Policy authority.

## 5. Protocol version vs build version

Protocol version (wire compatibility) is distinct from daemon/client build
versions (diagnostic metadata). Two builds may remain protocol compatible;
a build-number mismatch never automatically implies IPC incompatibility,
and daemon build version never implicitly gates protocol compatibility.
For G1, build-version strings use package/application semantic version
metadata — conceptually `env!("CARGO_PKG_VERSION")` for Rust
binaries/crates where appropriate. Build-version mismatch alone never
rejects a compatible protocol.

## 6. Ping and shutdown

Ping proves basic control-channel responsiveness only: empty request and
reply, no timestamps, latency figures, or server state. Client-side G1
ping response deadline is 2 seconds. A ping timeout is connectivity
evidence only — not Task failure, database corruption, or daemon
process proof-of-death; the client may reconnect/probe per lifecycle
logic.

Shutdown is an empty request; no force flag or client-chosen grace period
exists. The reply acknowledges an accepted shutdown or carries an optional
`denial_reason`. During
G1, a client may send `ShutdownRequest` only after successful handshake
over the secured per-user IPC endpoint. Authorization basis for G1 is
OS/user-private endpoint admission plus successful protocol handshake —
not `client_kind`. This is the historical bootstrap local-user policy.
Since [ADR-0050](./adr/ADR-0050-os-user-presence-for-local-control.md),
Shutdown also requires a fresh daemon-owned OS confirmation. A refusal
returns `denial_reason`, leaves the daemon running and does not acknowledge
shutdown. Run/Resume execution requests require the same confirmation;
refusal is `USER_PRESENCE_REQUIRED` without execution admission. Read-only
queries stay available. A missing interactive OS session fails closed.

On accepted `ShutdownRequest`, `agentd` enters internal `SHUTTING_DOWN`
lifecycle state (daemon process terminology, not a Task lifecycle state —
never added to the Task schema), stops admitting new control clients,
initiates graceful control-plane shutdown, sends `ShutdownResponse`,
closes remaining G1 control connections, exits cleanly, and its endpoint
disappears/is cleaned up. Shutdown is idempotency-aware: once shutdown
has begun, no new work/control session becomes authoritative, and
concurrent clients cannot restart or cancel shutdown by racing requests —
no distributed consensus is invented; the single daemon process owns
shutdown state. There is no `ForceKillRequest`: if graceful shutdown
times out, failure is surfaced, and launcher-side process-force-termination
stays a separate OS lifecycle concern, never a generic IPC command.

Timing: the client waits 45 seconds for `ShutdownResponse`, including the
30-second OS confirmation bound; after
acknowledgement, launcher/client allows another 5 seconds for daemon
process/endpoint disappearance. If either deadline expires, a shutdown
timeout is reported — success is never silently claimed.

## 7. Security boundary

TB2 applies in full: local machine never equals authenticated trusted
caller. `HandshakeRequest.client_kind` is descriptive metadata and MUST
NOT authorize privileged operations; future OS peer credentials,
installation authentication, and capability policy remain separate. Exact
cryptographic/per-installation peer authentication remains unresolved —
it is NOT a G1 blocker (secure per-user endpoint access suffices for the
G1 surface) and is classified PRE-G2 SECURITY REQUIREMENT before any
general Task/business mutation IPC, since a same-user arbitrary process
must not inherit full control-plane authority merely by knowing the
endpoint. TASK-0014 implements no peer authentication. The G2 peer-auth
decision is now accepted in
[`adr/ADR-0020-local-ipc-peer-authentication.md`](./adr/ADR-0020-local-ipc-peer-authentication.md):
transport → OS peer authentication (same OS-user principal) →
handshake → READY, with the Windows first-frame staging exception
(one bounded frame read as opaque bytes before token authentication;
no protocol authority until authentication succeeds).

Unix clients also authenticate the daemon before sending a handshake or
business data: the runtime directory and socket must have the expected owner
and private permissions, and the connected socket's kernel peer UID must
match the current user. Both the CLI and native desktop client use this
transport check. Installation identity and human presence remain separate
authority requirements. ADR-0050 implements the latter on macOS for
protected operations; no same-UID-readable file token substitutes for it.

Even after handshake, a client request is not automatic authorization:
future business/privileged operations still require relevant
Policy/application authorization. Handshake establishes protocol, not
universal permission. Control messages carry no secrets, and
implementation must safely reject malformed Protobuf,
unknown/unsupported protocols, invalid handshake ordering, oversized
messages, and invalid semantic values. Unknown-field tolerance alone
never proves compatibility — negotiated protocol version governs.
Application messages stay independent of socket/pipe APIs, Tauri/Tokio
types, and file descriptors, and remain usable from Rust and future Go
tooling without Rust-specific representations. No Task/provider/domain
structs enter the bootstrap proto: IPC DTOs are boundary representations,
never the domain model.

Implementation must expose distinguishable local failures for at least:
daemon missing, wrong protocol version, permission denied, endpoint
security invalid, stale endpoint, already running, connect timeout,
handshake timeout, malformed frame, oversized frame, malformed protobuf,
shutdown timeout. No giant Protobuf error enum is added — most of these
are local transport/application errors, not new wire messages.
Security-relevant failures (insecure endpoint permissions, foreign-owned
socket, unexpected symlink, pipe security setup failure) must fail
closed: never degrade to a less secure endpoint, localhost HTTP, or a
world-accessible pipe.

## 8. Endpoints, singleton, and races

Linux preferred endpoint parent is `$XDG_RUNTIME_DIR/ai-engineering-os/`,
only when valid for the current user; otherwise
`${TMPDIR:-/tmp}/ai-engineering-os-$UID/`. macOS uses the current user's
temporary runtime location `$TMPDIR/ai-engineering-os/` (platform
`temp_dir()` equivalent as resolution fallback). The application-owned
child directory must be owned by the current effective UID, must not be a
symlink, and must have mode `0700` — violations fail closed, never
reused. Inside the secure runtime directory the socket node is
`agentd.sock` (`<private-runtime-dir>/ai-engineering-os/agentd.sock`),
restricted to `0600` where Unix socket permissions apply. Before
using/removing an existing endpoint, implementation verifies parent
directory owner and permissions, absence of endpoint symlink
substitution, and socket file type and owner; unexpected symlinks,
regular files, foreign-owned sockets, or insecure directories produce
visible failure — arbitrary filesystem objects are never unlinked. The
endpoint builder preflights platform UDS path length: a too-long path is
an explicit endpoint configuration error, never a localhost TCP
fallback, and path components are never silently truncated.

Windows canonical pipe name is conceptually
`\\.\pipe\ai-engineering-os-agentd-<CURRENT_USER_SID>`, using the
normalized current Windows user SID string — never username, email, or
display name, and the SID is not hashed for aesthetics. No default Named
Pipe security descriptor: an explicit DACL grants full required pipe
access only to the current user SID and LOCAL SYSTEM — never Everyone or
Anonymous — and remote clients are rejected. `PipeMode::Byte` is used so
the same explicit length framing applies on every platform, with
`reject_remote_clients(true)` set explicitly even where a library
defaults that way. Max pipe instances is 8, matching
`MAX_CONTROL_CLIENTS = 8`; the accept loop keeps a listening pipe
instance available while connected clients are handed off, never relying
on one permanent single-connected instance. The first listening pipe
instance uses the platform first-instance mechanism
(`first_pipe_instance(true)`): a second `agentd` attempting to own the
same user pipe fails `AlreadyRunning` instead of creating an alternate
endpoint. On Unix the canonical UDS endpoint is the singleton authority:
endpoint absent → attempt bind → bind winner becomes daemon; a bind loss
because the endpoint became owned means treating it as an existing or
racing daemon. No PID file serves as the sole singleton mechanism.

Stale Unix socket cleanup never blindly removes: `lstat` the existing
node; verify socket file type, current-user ownership, and secure parent
directory; probe the endpoint with a bounded connection attempt; a
compatible/live daemon response means `AlreadyRunning`; only a proven
stale/unbound endpoint is removed after re-checking filesystem identity
pre-change, then the new socket binds — any ownership/type/identity
change fails closed.

Client startup flow connects first; if the daemon is missing it attempts
to spawn `agentd`. Concurrent spawns may race — acceptable, because
endpoint ownership decides the winner: daemon A binds, daemon B loses
the singleton race and exits `AlreadyRunning`, and both clients retry
against daemon A. No unreliable shared PID file.

## 9. Transport profile, framing, and timing

G1 local IPC implementation uses Tokio (`tokio ~1.51.4` LTS family, held
through G1 absent a security/correctness reason for an explicit update).
Protobuf codegen uses the `prost = 0.14.4` / `prost-build = 0.14.4`
family with build-time generation, pinned via `protoc-bin-vendored =
3.2.0` so normal Cargo builds need no separately installed protoc and
never depend on whichever global `protoc` exists. Pinning holds until an
explicit dependency-update task changes it; Cargo.lock stays part of
reproducible builds. Exact Cargo changes belong to TASK-0017/0018, not
here. Canonical IPC source remains
`crates/ipc-contracts/proto/agentd_control.proto`; `prost-build`
generates into Cargo `OUT_DIR` and generated Rust is never committed and
never becomes a second manually edited contract (the crate may later
expose generated types through a stable Rust module — TASK-0017's work,
not this document's).

Every IPC frame is a 4-byte big-endian `payload_length: u32` (payload
bytes only, prefix excluded) followed by exactly one encoded
`ControlRequest` or `ControlResponse`. Maximum frame size is
`MAX_FRAME_BYTES = 1 MiB = 1_048_576 bytes`, deliberately below larger
library defaults: G1 control messages are tiny, hostile local clients
must not force huge allocations, and future large artifacts must never
travel as giant control messages (raising the bound later requires
explicit protocol evolution). Oversized declarations are invalid.
Zero-length application frames are invalid — a valid envelope always
carries an actual Protobuf message; a zero-length frame is a protocol
violation and the connection is closed without resynchronization
attempts. Framing implementation should use `tokio-util
LengthDelimitedCodec` or a behaviorally equivalent minimal codec; the
accepted contract is the wire format, not the library type — configure
u32, big-endian, 1 MiB max explicitly, never relying on undocumented
defaults. On oversized frames, invalid lengths, truncated frames,
malformed Protobuf, or unexpected message ordering, implementation
rejects the connection with no byte-stream resynchronization: the
connection is local and cheap to reconnect, and resynchronization only
grows parser complexity and attack surface.

G1 supports multiple simultaneous local control clients (e.g. Tauri host,
`agentctl`) up to `MAX_CONTROL_CLIENTS = 8`; a ninth concurrent client
may be rejected/closed. Each connection carries independent handshake
state and one request in flight, with no authority over another
connection's protocol state and no cross-client session state.

Budgets and timeouts: bounded total startup/reconnect budget of 10
seconds, with retry delays 50 ms, 100 ms, 200 ms, 400 ms, 800 ms, 1000
ms, 1000 ms, … until the budget expires (no random jitter required for
G1 local IPC); expiry yields an explicit connection/start failure.
Complete frame read and write timeouts are 5 seconds each — an
incomplete frame must never be held forever, while healthy idle
connections carry no timeout (G1 has no automatic idle disconnect;
liveness uses explicit `PingRequest` when needed). After transport
accept, `HandshakeRequest` must arrive within 5 seconds and the client
waits at most 5 seconds for `HandshakeResponse`; failure closes the
connection.

## 10. No network fallback

Mandatory: if UDS/Named Pipe setup fails, core desktop IPC must NOT
silently become `127.0.0.1` HTTP. Endpoint permission failures stay
explicit, as do stale-socket conditions. Connection loss never implies
Task state loss: connection-local state may disappear, but durable state
belongs to `agentd` persistence/domain layers — G1 has no Task
persistence yet, and the boundary is preserved regardless. The contract
supports crash recovery by making reconnection plus fresh handshake
possible; crash recovery itself is not implemented here.

## 11. G1 failure scenarios and contract tests

The six canonical scenarios keep their expected behavior: daemon missing
→ connect-first, bounded spawn attempt, explicit failure on budget
expiry; wrong protocol version → `HandshakeRejected` with daemon
versions, then termination; daemon crash → connection loss, fresh
reconnect with new handshake, no assumed state; stale socket → verified
stale-endpoint cleanup (§8) before bind; permission error → explicit
failure, fail closed, no fallback; reconnect → new transport plus new
handshake. None are implemented here. Later tests additionally cover:
oversized frame rejected; zero-length frame rejected; malformed protobuf
closes connection; non-handshake first message rejected; second
handshake rejected; unknown `client_kind` rejected; unsupported
capability omitted from the accepted set; second daemon loses the
singleton race; shutdown timeout visible; more than 8 concurrent clients
bounded.

## 12. Explicitly outside G1

Task/project/provider/runner IPC, event or log streaming, terminal/PTY
protocol, file/artifact transfer, browser/cloud/remote-worker/plugin
protocols, and authentication/authorization implementation are all out of
scope for this skeleton.

## 13. Accepted G1 implementation profile vs remaining open items

Sections 2–11 above are the accepted G1 implementation profile: Tokio
LTS direction, prost/prost-build family with vendored pinned protoc,
OUT_DIR-only codegen, no gRPC, byte-stream normalization, u32
big-endian framing, 1 MiB cap, zero-length invalid, sequential
one-in-flight model without correlation IDs, 8-client bound, handshake
ordering and single-handshake rule, protocol 0 with highest-common
selection, CARGO_PKG_VERSION-concept build versions, two-kind client
registry with `client_kind` never authentication, empty-allowed
capabilities without closed registry, Unix endpoint strategy and 0700 /
0600 enforcement, Windows SID naming with explicit user+SYSTEM DACL and
remote rejection, byte mode, 8-instance accept loop, first-instance
singleton on both platforms, verified stale-socket cleanup, connect-first
start races, 10-second reconnect budget with staged backoff, 5-second
frame/handshake/shutdown timings, 2-second ping deadline, no idle
disconnect, G1 shutdown authorization basis with idempotent semantics
and no force-kill command, PRE-G2 peer-auth classification, and the
distinguishable-failure set. These items are therefore no longer listed
as unresolved. The G2 OS-user peer-authentication decision
([`adr/ADR-0020-local-ipc-peer-authentication.md`](./adr/ADR-0020-local-ipc-peer-authentication.md):
transport → peer authentication → handshake → READY, Windows
first-frame staging) is likewise accepted; only its implementation
(TASK-0026) is pending before mutable business IPC.

Still open: cryptographic/per-installation IPC peer authentication
implementation (future remote/device identity, explicitly not the G2
local mechanism); future protocol deprecation window; future protocol
version coexistence duration; future request multiplexing; future
business IPC; future event streaming; future Task commands; future
remote worker transport.

## 14. Relation to existing bootstrap code

`crates/ipc-contracts/src/lib.rs` holds bootstrap-only protocol-version
primitives (`IPC_PROTOCOL_VERSION = 0`, exact-match helper), explicitly
deferring negotiation policy to a future IPC task. That code is left
unchanged: it does not contradict this message-shape contract, and G1 may
replace it. Any genuine future contradiction must escalate as
`ARCHITECTURE_BLOCKER`, never as opportunistic G1 implementation.

## 15. G2 protocol v1: versioned business IPC (implemented)

Accepted in
[`adr/ADR-0021-g2-business-ipc-and-local-data-composition.md`](./adr/ADR-0021-g2-business-ipc-and-local-data-composition.md);
implemented in TASK-0028 (see
[`../development/G2_BUSINESS_IPC_IMPLEMENTATION.md`](../development/G2_BUSINESS_IPC_IMPLEMENTATION.md)):
`agentd` dispatches the `task_core` envelope through the trusted
application service against the daemon-owned database, and `agentctl`
exposes the Project/Task commands. What follows is the accepted
contract in its implemented form.

Protocol `0` (handshake, ping, shutdown) stays supported; protocol `1`
adds the bounded `task_core` envelope
(`crates/ipc-contracts/proto/task_core.proto`, carried as
`ControlRequest.task_core = 4` / `ControlResponse.task_core = 4`; G1
field numbers 1–3 are frozen). Highest-common negotiation is
unchanged: old `[0]` clients negotiate `0` and keep the full G1
surface, new `[0,1]` clients negotiate `1` against a `[0,1]` daemon.
Build versions stay diagnostic metadata and never gate compatibility.

A version-0 session is bootstrap-only: a business frame on it is
rejected as unsupported for the negotiated protocol and never
executes — successful Protobuf decoding is never authority. Business
authority additionally requires OS peer authentication (ADR-0020) plus
a successful handshake; `client_kind` stays descriptive metadata and
never authorizes anything. The sequential one-in-flight model is
preserved: no request IDs, multiplexing, streaming, gRPC, or HTTP.

The v1 surface is exactly: `ProjectDto { id, name }` with
Create/Get/List; `TaskDto { id, project_id, objective, state }` with
Create/Get/List-for-project; ID-only `AddDependency` /
`ListDependencies` (removal deferred); nine semantic lifecycle ops
mapping 1:1 onto the trusted `TaskService` methods with no generic
set-state and no complete-task request (`submit_result !=
verification_succeeded` on the wire); bounded human `reason` text
(`MAX_REASON_LEN = 4096`); and the typed business-error codes
`INVALID_ARGUMENT / NOT_FOUND / ALREADY_EXISTS / INVALID_TRANSITION /
CONFLICT / STALE_STATE / CORRUPT_STATE / UNSUPPORTED_PROTOCOL /
INTERNAL` with sanitized detail.

Composition stays
`agentctl → IPC → agentd → app-services → storage-sqlite`: the durable
database is owned by the `agentd` composition root at the canonical
`ai-engineering-os/state.sqlite3` application-data location (per-OS
paths in ADR-0021 §15; the IPC runtime directory is explicitly
rejected), and `agentctl` never opens SQLite. TASK-0028 implemented
this contract atomically — including the three new journal types
(`project.created`, `task.created`, `task.dependency_added`) — before
any CLI command shipped, and old-G1-client compatibility is preserved
and tested.

### Optional bounded list pages

`task-list-pages-v1` extends the existing business envelope without changing
the protocol number. Clients request it in the handshake and use page fields
only after the daemon accepts it. The daemon rejects page requests from a
session without that capability before dispatch.

`ListProjectsRequest` and `ListTasksForProjectRequest` accept `after_id` and
`page_size` (1–256). Results are ordered by ID, restricted to the requested
project for tasks, and bounded by both item count and the 1 MiB frame cap.
Responses carry `next_after_id`: empty means finished; otherwise the client
passes the last returned ID into its next request. Each page is a separate
read, so concurrent changes can require restarting the list.

Creation limits task objectives to 900,000 bytes and project names to 4,096
bytes. A list page can shorten a historical oversized name or objective and
append a visible marker. Clients that set `allow_dependency_truncation`
also accept a prefix of a task's direct dependency IDs when the full set
cannot fit one frame. The response sets `depends_on_truncated` in that case.
Clients requesting complete dependency IDs get a typed error if the set is
too large. Summarizing a row does not change the stored record.

Omitted page fields preserve the legacy single-response list. A legacy list
that exceeds one frame returns a typed error requesting pagination; it never
silently returns a prefix. The CLI and native desktop client collect every
page and reject a cursor that does not advance.

## 16. G5 protocol v2: provider-neutral execution IPC (implemented)

Accepted in
[`adr/ADR-0024-g5-provider-execution-seam.md`](./adr/ADR-0024-g5-provider-execution-seam.md);
implemented in TASK-0047 (see
[`../development/G5_CLAUDE_COMPOSITION.md`](../development/G5_CLAUDE_COMPOSITION.md)):
`agentd` dispatches the `execution_core` envelope through the
production execution composition, and `agentctl` exposes
`execution run/status/cancel`. What follows is the accepted contract in
its implemented form.

Protocol `0` (handshake, ping, shutdown) and protocol `1` (task_core)
stay supported; protocol `2` adds the bounded `execution_core`
envelope (`crates/ipc-contracts/proto/execution_core.proto`, carried
as `ControlRequest.execution_core = 5` /
`ControlResponse.execution_core = 5`; G1 field numbers 1–3 and the
`task_core = 4` allocation are frozen). Highest-common negotiation is
unchanged: old `[0]` / `[0,1]` clients negotiate down and keep their
exact surfaces (an execution frame on a sub-v2 session is rejected as
unsupported for the negotiated protocol and never executes), new
`[0,1,2]` clients negotiate `2` against a `[0,1,2]` daemon. Build
versions stay diagnostic metadata and never gate compatibility.

The v2 surface is exactly: `RunExecution { task_id, execution_id?,
attempt_id?, repository_ref, repository_path, base_revision? }` with
`RunExecutionResponse { task_id, execution_id, attempt_id,
task_state }`; `GetExecution { execution_id }` with
`GetExecutionResponse { task_id, execution_id, task_state, attempts[],
provider_ref, workspace_path, execution_live }` (`AttemptView {
attempt_id, outcome, provider_ref, detail }`, outcome one of
`OPEN/SUCCEEDED/FAILED/TIMED_OUT/CANCELLED`); `CancelExecution {
execution_id }` with `CancelExecutionResponse { execution_id,
cancel_requested, run_state, detail }` (`run_state` one of
`LIVE_SIGNALLED/ALREADY_CONCLUDED/NO_LIVE_RUN/AWAITING_RESUME`,
not-found context in `detail`; `AWAITING_RESUME` names a committed entry
with zero attempts and points at the resume invocation — cancel never
claims such a strand already concluded). Responses reuse the v1
`BusinessError` taxonomy plus one additive code
`PROVIDER_UNAVAILABLE = 10` (execution surface only; old clients never
observe it on task_core paths); success variants stay fields 1–3 plus
`resume = 5` with `error = 4`.

Business semantics and compatibility rules (what Protobuf alone cannot
express):

- Operations are provider-neutral: durable Task/Execution/Attempt
  identities, workspace binding inputs, opaque `provider_ref`
  identity, bounded detail. No provider name, model, flag, credential,
  session, prompt, transcript, outcome, or verdict travels on the wire;
  there is no provider-selection field (the daemon runs its configured
  default) and no complete-task request (provider success becomes
  attempt evidence; only verification completes).
- `run` is async `start → status → cancel`, not one blocking call: it
  commits the durable entry synchronously (claim → start → execution,
  refusing identity conflicts before any mutation) and returns the
  identities immediately; the provider half runs detached. The entry
  commits atomically — claim, start, execution insert, attempt-identity
  reservation, and journal facts in one transaction (TASK-0051) — so a
  concurrent duplicate identity loses with zero mutations and a typed
  conflict. A client
  disconnect never redefines the outcome; `status` re-observes it;
  `cancel` targets the durable execution identity (never a PID).
- `run` validates workspace inputs before admission (TASK-0054): a
  repository path that is not a working repository, or a base revision
  that does not resolve to a commit, refuses with `INVALID_ARGUMENT`
  and zero mutation (read-only Git preflight — diagnostic, not a
  concurrency boundary). Deterministic failures never strand a Task
  `RUNNING` in the background.
- `resume` recovers an admitted-but-not-attempted execution (TASK-0054,
  decided in ADR-0025): `ResumeExecution { execution_id,
  repository_path, repository_ref?, base_revision? }` with
  `ResumeExecutionResponse { task_id, execution_id, attempt_id,
  task_state }`. It re-drives the SAME execution with its reserved
  attempt on a detached background (the same half `run` uses): no Task
  transition, no new execution, no fresh attempt identity. `status` on a
  strand reads `RUNNING` with `live=false` and zero attempts — honest
  and recoverable, never silently successful. Refusals are typed
  (`NOT_FOUND` for a missing execution, `INVALID_TRANSITION` outside
  the pre-attempt posture — including executions that already record
  attempts, which the startup sweep concludes as interrupted and which
  an operator continues through the task lifecycle, not through
  `resume` — `INVALID_ARGUMENT` for
  unusable workspace inputs, `CONFLICT` when this daemon already has a
  live owner for the execution — the loser spawns nothing and disturbs
  no registry entry, TASK-0056) with no mutation. For TASK-0057's
  lease-backed branch-only crash class, resume also performs a read-only
  workspace-state proof before the live-owner claim: a provably owned
  exact-base branch may continue in the background, while an already
  deterministically ambiguous branch/path/ownership state returns the
  existing `CONFLICT`/`CORRUPT_STATE` taxonomy synchronously and spawns
  nothing. The background repeats the authoritative proof before mutation.
- Identity fields left blank are minted server-side
  (`E-<millis>-<counter>` / `A-<millis>-<counter>`); supplied
  identities are validated as bounded identifiers and refused with
  `ALREADY_EXISTS` before any mutation when already owned.
- Error detail is bounded and char-boundary safe (validated
  identifiers may be multibyte); raw storage errors, paths, SQL, and
  provider output beyond domain-bounded attempt detail never cross.
- Unknown `execution_core` oneof payloads and empty execution payloads
  are typed errors; the sequential one-in-flight model is preserved
  (no request IDs, multiplexing, streaming, gRPC, or HTTP).

## 17. G10 protocol v9: structured memory IPC (implemented)

Implemented in TASK-0184 (contract: ADR-0044): protocol `9` adds the
bounded `memory_core` envelope (`crates/ipc-contracts/proto/memory_core.proto`,
carried as `ControlRequest.memory_core = 12` /
`ControlResponse.memory_core = 12`; all earlier field allocations are
frozen). Every earlier surface is preserved: a memory frame on a
sub-v9 session is rejected as unsupported for the negotiated protocol
and never executes; V9 clients negotiate down against older daemons
and refuse memory with a typed `UnsupportedProtocol`.

The v9 surface is exactly: `MemoryCaptureRequest` (kind, content,
typed revision-bound source refs, per-mille confidence, sensitivity,
anchor fingerprints, author, optional expiry/supersession),
`MemoryGetRequest`, `MemoryValidateRequest`,
`MemorySupersedeRequest`, `MemoryRetireRequest`, and
`MemoryListEligibleRequest`. Responses carry the full record shape
(id, kind, content, content hash, confidence, sensitivity, trust
state, author, timestamps, supersession, dedup flag), a list shape,
or a typed `MemoryErrorResponse` (`invalid_input`, `unknown_kind`,
`unbound_source_ref`, `sensitivity_refusal`, `untrusted_promotion`,
`stale_anchor`, `already_superseded`, `conflict`, `not_found`,
`backend_failure`, `unavailable`).

Business semantics: the server mints ids and owns every lifecycle
transition; the record's author can never validate their own memory
(INV-029, refused as `untrusted_promotion`); SECRET sensitivity is
refused at capture (INV-008) so no read path can leak it; only
`CONFIRMED`, unexpired, anchor-fresh memory is listed as eligible.
Memory mutations are never replayed automatically by the client —
an ambiguous reply is re-probed with `memory get`.

Clients can list eligible memory by setting `after_id` to an empty string
and then following `next_after_id` while keeping the same eligibility time.
The response's empty cursor marks the end.

## 18. G11 protocol v10: background routine IPC (implemented)

Protocol version 10 adds the bounded `routine_core` envelope
(`routine_core = 13`, ADR-0045). Verbs: `define`, `authorize`,
`disable`, `get`, `run`, `tick`, `list`. Sessions below V10 receive a
typed `UnsupportedProtocol` refusal and never execute routine requests.
The server mints ids, owns the authorization lifecycle, and refuses
author self-authorization typed (`self_authorization`). `agentctl
daemon start|status|stop` maps to the existing start/ping/shutdown
lifecycle; `agentd` ticks due AUTHORIZED routines once per second with
no client connected, and restart reconciliation marks leftover RUNNING
runs INTERRUPTED instead of re-executing them.

The routine list accepts `paginated` and an opaque `cursor`. A client
collects definitions and historical runs until the response's `next_cursor`
is empty. An older client receives the complete list if it fits a single
frame and a typed size error otherwise.

`agentctl` waits up to 45 seconds for `authorize` and `run`, including
up to 30 seconds for the daemon's OS confirmation.

## 19. G12 protocol v11: remote worker IPC (implemented)

Protocol version 11 adds the bounded `worker_core` envelope
(`worker_core = 14`, ADR-0046). Verbs: `enroll`, `revoke`,
`get_device`, `list_devices`, `offer`, `issue_challenge`, `claim`,
`complete`, `list_jobs`, `terminate_job`. Sessions below V11 receive a typed
`UnsupportedProtocol` refusal. Claim and complete require a fresh,
single-use ed25519-signed challenge bound to device and job; private
keys never cross the wire (`agentctl worker keygen|sign` are local).
Revoking a device blocks all its outstanding claims in the same transaction.
Repeating the revoke also resolves claims left open by an older coordinator.
Revoked devices receive no challenges and their results refuse.
An operator can mark a claimed job `FAILED` or `BLOCKED` with
`agentctl worker terminate --job <id> --outcome <status>`. The daemon
asks for local confirmation and preserves the claimant and previous
history. Use a new offer to retry the work.

## 20. G13 protocol v12: cloud/team organization IPC (implemented)

Protocol version 12 adds the bounded `org_core` envelope
(`org_core = 15`, ADR-0047). Verbs: `register_account`, `get_account`,
`create_org`, `get_org`, `create_team`, `list_teams`, `add_member`,
`change_role`, `revoke_member`, `list_memberships`, `write_policy`,
`get_policy`, `record_usage`, `list_usage`, `check_quota`, `sync_head`,
`accept_envelope`. Sessions below V12 receive a typed
`UnsupportedProtocol` refusal. `OrgService` in `agentd` is the only
mutation authority; role authority, revocation, policy weakening, and
quota are enforced there, never in the CLI. Account private keys never
cross the wire: envelope sealing is local (`agentctl org sync seal`,
`org keygen`), and the org AEAD key is presented per accept call over
the authenticated local IPC only — never stored or logged.

Clients can page `list_usage` by starting with an empty `cursor` and
following `next_cursor`. Usage is ordered by recorded time and ID. Memory
and usage requests that omit their cursor get the complete list if it fits
one frame and a typed size error otherwise.
For `org sync seal`, supply plaintext as a private file with
`--text-file <path>` or send its raw bytes to `--text-stdin`. Only one
of the two keys and the plaintext can use stdin in a single invocation.
Sealing generates a fresh nonce. Supply the printed nonce to `org sync accept`.

## 21. G16 protocol v13: widget authoring IPC (implemented)

Protocol version 13 adds the bounded `widget_core` envelope
(`widget_core = 16`, TASK-0230). Verbs: `start`, `status`, `cancel`.
Sessions below V13 receive a typed `UnsupportedProtocol` refusal.

A control channel handles one request at a time. For `start`, the desktop
host and `agentctl` wait up to 45 seconds, including up to 30 seconds for
the daemon's OS confirmation. After confirmation, `start` returns a
`job_id`, the provider runs on its own thread, and the client polls `status`.
`status` and `cancel` have a 5-second response budget. Other connections are
served meanwhile, so `connection_status` stays responsive during a draft
(`bins/agentctl/tests/widget_control.rs`). At most one draft runs at a time;
jobs live in memory only and do not survive a daemon restart. `cancel` reaches
the running call through its `CancelFlag`.

Terminal states are `PROPOSED`, `REFUSED`, `FAILED` and `CANCELLED`. `FAILED`
carries one `failure_code`: `provider_missing`, `provider_incompatible`,
`provider_unavailable`, `not_authenticated`, `timed_out`, `bad_output` or
`failed`.

The provider receives only the person's text and the list of sources, with
no tools, no files, an empty working directory, and output limited by
`--json-schema`. Its answer is untrusted (INV-093): `crates/widget-spec`
parses it, and only a `source` from the closed list and a valid `repo` cross
the wire. Provider prose never does. `failure_detail` is a bounded diagnostic
for `agentctl`; the desktop UI shows fixed wording per code instead.

agentd does not call GitHub and does not store layouts. Both belong to the
desktop host (`apps/desktop/src-tauri`), which validates a layout again on save.

## 22. ADR-0051 protocol v14: workspace-change intent (implemented)

Protocol version 14 lets `CreatePlanningTaskRequest` carry
`optional bool requires_workspace_change = 7`. `false` declares scoped
work that may finish with an unchanged worktree (it does not restrict
writes; scope, confinement and verification still apply); absent keeps the default obligation (a scoped attempt must
change the worktree). The daemon stores it as Task intent (DRAFT-only) and
`PlanningTaskDto.requires_workspace_change` echoes it. A session below V14
that sends the field receives a typed `UnsupportedProtocol` refusal; the
field is never silently dropped. `agentctl task create-planned ... --allow-no-change`
negotiates V14 and fails against an older daemon instead of sending it.
