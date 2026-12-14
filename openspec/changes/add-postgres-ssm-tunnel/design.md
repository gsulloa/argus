## Context

- Postgres connections go through `tokio-postgres 0.7.17` + `deadpool-postgres 0.14` (`modules/postgres/pool.rs`). IAM auth (`modules/postgres/iam.rs`) already uses a custom `deadpool_postgres::Connect` (`IamConnect`) that signs a fresh token per physical connection, with an `IamErrorSlot` side channel to carry `AppError`s out of `Connect::connect` (whose error type is `tokio_postgres::Error`).
- AWS credentials (profile incl. SSO, or access keys from the keychain) are resolved by `platform/aws/credentials.rs::build_sdk_config`; `platform/aws/errors.rs::credentials_error_to_app_error` turns expired SSO into the `aws sso login --profile X` hint. SigV4 signing is done with `aws-sigv4` directly (the IAM change rejected `aws-sdk-rds` for ~3m40s of clean-build time).
- The IAM change explicitly left tunnels out (its D10): users open `aws ssm start-session` by hand, point `host` at `localhost`, and set `signing_host` + `verify-ca` (chain-only verification).
- `tokio-postgres 0.7.17` supports `Config::hostaddr` with libpq semantics (`src/connect.rs`): `host` is used as the TLS server name, `hostaddr` as the TCP address. The `CancelToken` stores both, so cancellation follows the same path.
- Postgres connect / test are wrapped in an 8 s timeout (`POSTGRES_TIMEOUT`, `commands.rs`).
- Connection teardown: `PgPoolRegistry::disconnect` / `disconnect_all` drop the pool. There is no `RunEvent::Exit` cleanup in `lib.rs` today.
- Reference behavior: a team shell script that resolves a bastion id from an SSM parameter, runs `aws ssm start-session --document-name AWS-StartPortForwardingSessionToRemoteHost --parameters host=<endpoint>,portNumber=5432,localPortNumber=<port>`, waits for the port, connects with `host=<endpoint> hostaddr=127.0.0.1 sslmode=verify-full` and an IAM token signed for the endpoint, and kills the session's process tree on exit.

## Goals / Non-Goals

**Goals:**
- A Postgres connection can declare an AWS SSM tunnel; Argus opens it on connect/test, uses it for every physical connection, reopens it when it dies, and closes it on disconnect / app exit without leaving processes behind.
- `verify-full` and IAM signing are done against the real endpoint, never `127.0.0.1`.
- Errors tell the user exactly what to fix (install plugin, `aws sso login`, permissions, target, timeout).
- The tunnel code is engine-agnostic (`platform/aws`) so MySQL / MSSQL can adopt it later.
- No new crates; no change for connections without a tunnel.

**Non-Goals:**
- MySQL / MSSQL tunnels, SSH tunnels.
- Sharing one tunnel between several connections (one tunnel per active connection).
- AWS access keys for the tunnel when the connection uses password auth (needs a second keychain secret; follow-up in `TODOS.md`). With IAM + access keys the tunnel reuses the IAM keys.
- Implementing the Session Manager data-channel protocol (see D2).
- A tunnel status indicator in the UI beyond errors and the activity log.

## Decisions

### D1. `tunnel` as an optional tagged enum on `PostgresParams`

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PgTunnel {
    AwsSsm {
        target: String,                       // "i-0abc…", "mi-…" or "ssm:/path/param"
        #[serde(default, skip_serializing_if = "Option::is_none")] remote_host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] remote_port: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")] profile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] region: Option<String>,
    },
}
// PostgresParams: #[serde(default, skip_serializing_if = "Option::is_none")] pub tunnel: Option<PgTunnel>
```

- Same compatibility story as `auth`: missing field = no tunnel; older builds ignore the unknown field (they would try to connect directly and fail with a network error — no corruption).
- `target` is one string: an instance / managed-node id, or `ssm:<parameter name>` resolved with `GetParameter` **each time the tunnel opens**, so a replaced bastion is picked up on reconnect. The form exposes it as a two-way choice (Instance ID | SSM parameter).
- `remote_host` / `remote_port` default to `host` / `port`. `host` stays the TLS name in every case.
- Effective AWS settings (`TunnelAws { method, profile, region }`): `region` = tunnel region, else IAM region; `profile` = tunnel profile, else IAM profile; with IAM + `access_keys` and no tunnel profile, the tunnel uses the IAM access keys (same keychain secret). With password auth, a tunnel profile is required.
- Validation (`PostgresParams::validate`): `target` matches `^(i|mi)-[0-9a-f]{8,17}$` or `ssm:` + non-empty name; `remote_host` non-empty when present; `remote_port` non-zero; effective region known; effective credentials resolvable (password auth → `profile` required). Messages name the field.
- Alternative: a separate "network" object shared by all engines — deferred; the enum lives in Postgres params now and moves when a second engine adopts it.

### D2. Child process vs. protocol: Argus calls `StartSession`, then spawns `session-manager-plugin` directly

| Option | Pros | Cons |
|---|---|---|
| A. Spawn `aws ssm start-session …` (AWS CLI) | Proven (reference script); trivial to build | Requires AWS CLI v2 **and** the plugin; the CLI spawns the plugin as a grandchild (killing the CLI can orphan it); errors only as stderr text; credentials resolved by the CLI, not by Argus (different SSO cache path / messages than the IAM signer; access keys must be injected via env) |
| **B. Argus signs `StartSession` and spawns the plugin** | Only the plugin is required; one direct child process to supervise; credentials from the shared helper (same profile/SSO handling and hints as IAM signing); structured API errors (`TargetNotConnected`, `AccessDeniedException`, `ParameterNotFound`, …) | Depends on the plugin's command-line contract, which is not formally documented |
| C. Implement the Session Manager protocol (WebSocket data channel, message framing, acks/sequence numbers, handshake, smux multiplexing for port sessions) | No external binary | Large, undocumented, security-sensitive protocol to own; new WebSocket + smux dependencies; high regression risk on every AWS-side change |

**Choice: B.** The plugin contract is the one the AWS CLI itself uses (`awscli/customizations/sessionmanager.py`) and has been stable since 2018; third-party tools (Granted, aws-gate, …) rely on it too:

```
session-manager-plugin <StartSessionResponse JSON | "AWS_SSM_START_SESSION_RESPONSE"> <region> StartSession <profile or ""> <StartSessionRequest JSON> <ssm endpoint url>
```

- Plugin ≥ `1.2.497.0` (checked with `session-manager-plugin --version`): pass the response (`SessionId`, `TokenValue`, `StreamUrl`) in env var `AWS_SSM_START_SESSION_RESPONSE` and the env var **name** as argv[1], so the session token is not visible in `ps`. Older plugins: argv fallback plus a `tracing::warn!` recommending an upgrade.
- The plugin uses its profile / credentials only for its own `ResumeSession` / `TerminateSession` calls: profile mode passes the profile name; access-keys mode passes `""` and the keys as `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` in the child's env only.
- If the plugin cannot be spawned after `StartSession` succeeded, Argus calls `TerminateSession` (as the CLI does) so no session lingers on the agent.
- Fallback: if a future plugin breaks the contract, swapping to option A is local to the `TunnelLauncher` (D5).

### D3. Minimal SSM client over `aws-sigv4` + `reqwest`

`platform/aws/ssm.rs`: `POST https://ssm.<region>.amazonaws.com/` with `Content-Type: application/x-amz-json-1.1`, `X-Amz-Target: AmazonSSM.<Op>`, SigV4 header signing (service `ssm`), JSON body. Operations: `GetParameter { Name, WithDecryption: true }`, `StartSession { Target, DocumentName: "AWS-StartPortForwardingSessionToRemoteHost", Parameters: { host, portNumber, localPortNumber } }`, `TerminateSession { SessionId }`. Errors are parsed from `__type` (suffix after `#`) and `message` / `Message`. Credentials come from `build_sdk_config(...).credentials_provider()`; provider failures map through `credentials_error_to_app_error`. China regions (`cn-*`) use `amazonaws.com.cn`.

- Behind `#[async_trait] trait SsmApi` so the tunnel is testable without AWS.
- Alternative: `aws-sdk-ssm` — rejected for the same compile-time reason as `aws-sdk-rds` (generated crate of similar size); three JSON operations do not justify it.

### D4. `hostaddr` instead of `signing_host`

Through a tunnel each physical connection uses `host = <params.host>`, `hostaddr = 127.0.0.1`, `port = <local port>`. TLS (`verify-full`) checks the certificate against `host`; the IAM token is signed for `host:port` from params (the real endpoint and port) because `signing_endpoint` still derives from params. The existing `signing_host` / `signing_port` remain for user-managed tunnels and CNAMEs; the form hides that hint when an SSM tunnel is configured.

`tokio_postgres::Config::port()` *appends* to the port list, so the per-connection config cannot be derived by mutating deadpool's `PgConfig`. The connect implementation rebuilds it from `PostgresParams` each time (`build_pg_config_for(params, password, endpoint)`), with `endpoint = Direct | Tunnel { local_port }`.

### D5. Tunnel object, launcher and readiness (`platform/aws/ssm_tunnel.rs`)

```rust
pub struct SsmTunnelSpec { target: String, remote_host: String, remote_port: u16, aws: TunnelAws }
pub struct SsmTunnel { spec, api: Arc<dyn SsmApi>, launcher: Arc<dyn TunnelLauncher>, state: tokio::sync::Mutex<TunnelState> }
impl SsmTunnel {
    pub async fn ensure_open(&self) -> AppResult<u16>;   // local port; (re)opens if needed
    pub async fn close(&self);                            // kill child + TerminateSession (best effort, 3 s)
}
```

Open sequence: resolve target (`GetParameter` if `ssm:`) → reserve a port (`TcpListener::bind("127.0.0.1:0")`, read the port, drop the listener) → `StartSession` → launch plugin → wait for readiness → `Open { child, local_port, session_id }`.

- **Plugin discovery**: `PATH`, then well-known locations, because GUI apps on macOS do not inherit the shell `PATH`: `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/local/sessionmanagerplugin/bin`, `/usr/bin`, and on Windows `%ProgramFiles%\Amazon\SessionManagerPlugin\bin\session-manager-plugin.exe`.
- **Launcher**: `tokio::process::Command` with `stdin(null)`, stdout/stderr piped into a bounded ring buffer (last 20 lines, used in error messages), `kill_on_drop(true)`, and `CREATE_NO_WINDOW` on Windows. `TunnelLauncher` is a trait; tests use an in-process fake that binds the port and can be told to exit or hang.
- **Readiness**: ready when the plugin prints `Waiting for connections` or a TCP connect to `127.0.0.1:<port>` succeeds (polled every 100 ms); fails immediately if the child exits (error classified from its output), or after `TUNNEL_OPEN_TIMEOUT = 30 s`. On any failure the child is killed and `TerminateSession` is sent.
- **Port race**: if the plugin exits reporting the port is in use, retry once with a new port.

### D6. One connect implementation for IAM, tunnel, or both

`IamConnect` becomes `PgConnect { params: Arc<PostgresParams>, signer: Option<Arc<dyn TokenSigner>>, tunnel: Option<Arc<SsmTunnel>>, tls: PgTls (Rustls | NoTls), last_error: ConnectErrorSlot }`. For every new physical connection: `tunnel.ensure_open()` → `signer.sign()` → rebuild the config (D4) → connect → spawn the connection task. Any `AppError` goes into the slot (renamed `IamErrorSlot` → `ConnectErrorSlot`) and surfaces from `get_client()` exactly as IAM errors do today. Password mode without a tunnel keeps `Manager::from_config` unchanged.

`PgPoolRegistry::connect` opens the tunnel eagerly (like the eager IAM sign) so tunnel errors are reported on Connect, not on the first query. `ActivePool` owns `tunnel: Option<Arc<SsmTunnel>>`.

### D7. Reconnection

- A watcher task per open tunnel awaits the child; on exit it logs (`tracing::info!`) and marks the state `Closed` (keeping the last output).
- The pool uses `RecyclingMethod::Fast`, which discards clients whose socket is closed; once the plugin dies their sockets close, so the next checkout creates a new physical connection, and `ensure_open()` reopens the tunnel (re-resolving the target, on a new local port). Reopening is **lazy**: an idle connection does not keep a session alive or reopen one nobody uses (SSM sessions also end on the account's idle timeout, 20 min by default).
- Backoff: after a failed open, further `ensure_open()` calls within 5 s return the same error instead of hammering `StartSession`.
- A query issued on a client whose socket died but was not yet detected fails once with "connection closed"; the retry goes through the reopened tunnel. Documented in the README.

### D8. Lifecycle and orphan cleanup

- `disconnect` / `disconnect_all` call `tunnel.close().await` after removing the pool. `Drop for SsmTunnel` kills the child synchronously as a backstop.
- `lib.rs` `RunEvent::Exit`: `block_on` (with a 3 s cap) closing every tunnel through a managed `SsmTunnelSupervisor` that tracks all live tunnels, including the temporary ones used by Test connection.
- **Crash / force-quit**: each launched plugin writes `<app data>/ssm-tunnels/<pid>.json` (`pid`, `session_id`, `region`, `started_at`). On startup, `sweep_orphans()` kills every recorded pid whose command line still contains `session-manager-plugin` (`ps -p <pid> -o command=` on Unix, `tasklist /FI "PID eq <pid>"` on Windows), so a recycled pid is never killed, then deletes the file. Killing the plugin closes its WebSocket; the agent ends the session.
- Test connection: open a temporary tunnel, run the test, always close it (also on timeout, via a guard).
- Timeouts: with a tunnel, connect / test use `TUNNEL_OPEN_TIMEOUT + POSTGRES_TIMEOUT` instead of 8 s.

### D9. Error mapping

All errors are `AppError::Aws { code, message, retryable }` unless noted.

| Situation | Code | Message (essence) |
|---|---|---|
| Plugin not found | `SessionManagerPluginNotFound` | Install hint (macOS `brew install --cask session-manager-plugin`, link to the AWS install guide) and the paths searched |
| Expired SSO / missing profile | (existing) | Via `credentials_error_to_app_error` → `aws sso login --profile X` |
| `ExpiredTokenException`, `UnrecognizedClientException` | same | Same `aws sso login` hint |
| `ParameterNotFound` | `ParameterNotFound` | `SSM parameter '<name>' not found in <region>` |
| Parameter value is not an instance id | Validation | `SSM parameter '<name>' does not contain an instance id` |
| `TargetNotConnected` | `TargetNotConnected` | Target is stopped or its SSM agent is offline |
| `InvalidTarget` / `ValidationException` on target | `InvalidTarget` | Target id is invalid or not visible to this account/region |
| `AccessDeniedException` | `AccessDenied` | Names the missing action (`ssm:GetParameter` or `ssm:StartSession` on the target and the `AWS-StartPortForwardingSessionToRemoteHost` document) |
| Plugin exits before ready | `TunnelClosed` | Last plugin output lines |
| Not ready in 30 s | `TunnelTimeout` (retryable) | Target and last plugin output |

Tokens (`TokenValue`, IAM token, access keys) never appear in errors, logs or `Debug` output; structs holding them do not derive `Debug`.

### D10. Frontend

Postgres `ConnectionForm` gains a "Tunnel" section after the SSL settings: a segmented control `None | AWS SSM`. With AWS SSM:

- Target as a segmented choice (`Instance ID | SSM parameter`) plus one input (placeholders `i-0123456789abcdef0` / `/network/bastion-instance-id`).
- "Remote host / port" collapsed under "Advanced", placeholders showing the connection host and port.
- Profile select (from `useAwsProfiles()`) and region select; with IAM auth both show "Same as IAM authentication" as the empty choice; with password auth the profile is required.
- The host helper text changes to "Database endpoint as seen from the bastion (TLS and IAM use this name)", and the "set Signing host" warning is suppressed.
- `toParams` emits `tunnel` only when enabled; URL "Parse" leaves the tunnel untouched. Styles follow `DESIGN.md` and reuse the existing segmented control / advanced-section patterns of the form.

### D11. Testing strategy

- Rust unit tests: params serde and validation; effective AWS settings resolution; SSM request building (target header, body, signed headers present, endpoint per partition); SSM error classification from sample JSON bodies; plugin argv/env construction for both version modes; version comparison; plugin discovery with an injected search path; readiness / timeout / early exit / reopen after exit / backoff / close, all with the fake launcher and a fake `SsmApi`; orphan sweep with a real short-lived child process (Unix-only test).
- A gated live test (`live-pg-tests` feature + `ARGUS_PG_SSM_*` env vars, ignored by default) that connects through a real tunnel and runs `SELECT current_user`.
- Frontend: `ConnectionForm.test.tsx` cases for the Tunnel section and payload shape.

## Implementation notes

- The supervisor is a process-wide `OnceLock` (`ssm_tunnel::supervisor()`), not managed Tauri state. Tunnels register themselves when they are built, so the pool and the test command need no `AppHandle`. `lib.rs` calls `init()` (orphan sweep) in `setup` and `shutdown_all()` on `RunEvent::Exit`.
- Per-connection config: `pool.rs` builds a base `PgConfig` without host/port (`build_pg_config_base`), and `iam.rs::TunnelRoute::config_for(port)` adds `host`, `hostaddr = 127.0.0.1` and the tunnel port on every connect. This is needed because `Config::port()` appends instead of replacing.
- Host helper text in the form reads "Database endpoint as seen from the tunnel target — TLS and IAM use this name.", since the target is not always a bastion.
- Tunnel unit tests that bind loopback ports run one at a time behind a test-only mutex to avoid ephemeral-port collisions between parallel tests.

## Risks / Trade-offs

- [Plugin CLI contract changes] → it is the contract the AWS CLI depends on; version detection is already in place; the launcher trait keeps a swap to option A local.
- [Port reservation race between dropping the listener and the plugin binding] → one retry with a new port; the window is a few milliseconds.
- [Force-quit leaves a plugin running until next start] → startup sweep; the session also ends when the account's idle timeout expires. A later improvement could use Windows job objects / Linux `PR_SET_PDEATHSIG`.
- [First query after a silent tunnel drop fails once] → documented; the next attempt reopens. Proactive health checks were rejected to avoid keeping sessions alive indefinitely.
- [SSO credentials expire while the plugin runs] → the open session keeps working; the next reopen fails with the `aws sso login` hint.
- [The probe connection used for readiness opens a remote TCP connection to the database] → harmless (closed immediately, like `nc -z` in the reference script); only used when the stdout marker has not appeared yet.
- [Hand-rolled SSM client] → three operations with test vectors for request shape; error parsing covered by fixtures.

## Migration Plan

- No data migration: `tunnel` is optional.
- Rollout order: params → SSM client → tunnel + launcher + supervisor → pool / commands → lifecycle hooks → frontend → docs.
- Rollback: older builds ignore `tunnel` and connect directly, which fails with a network error on private databases; no data is corrupted.

## Open Questions

- Should a future version show tunnel status (open / reconnecting) in the sidebar row? Out of v1; errors and the activity log cover it.
- Configurable open timeout? Fixed at 30 s in v1 (the reference script's default); revisit if users report slow targets.
