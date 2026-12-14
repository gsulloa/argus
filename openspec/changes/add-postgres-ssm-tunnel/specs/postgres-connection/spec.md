## MODIFIED Requirements

### Requirement: Postgres connection params shape

The Postgres module SHALL define and own a typed params shape: `{ host: string, port: u16, database: string, username: string, sslmode: "disable"|"prefer"|"require"|"verify-ca"|"verify-full", application_name?: string, read_only: boolean, auth?: PgAuth }` where `PgAuth` is a tagged union on `method`: `{ method: "password" }` or `{ method: "aws_iam", aws_auth: "profile"|"access_keys", profile?: string, region: string, signing_host?: string, signing_port?: u16 }`, plus an optional `ssl_root_cert?: string` (path to a PEM CA file) on the params in any auth mode, plus an optional `tunnel?: PgTunnel` where `PgTunnel` is a tagged union on `kind` with the single variant `{ kind: "aws_ssm", target: string, remote_host?: string, remote_port?: u16, profile?: string, region?: string }`. When `auth` is absent the connection MUST behave as `{ method: "password" }`, so connections persisted before IAM support load unchanged. When a connection is created or updated with `kind: "postgres"`, the Postgres module MUST validate the params before persistence and reject invalid values with `AppError::Validation`. In `aws_iam` mode validation MUST additionally require `sslmode` to be `require`, `verify-ca` or `verify-full`, a known AWS region, and a profile name when `aws_auth` is `profile`. When `tunnel` is absent the connection MUST connect directly, exactly as before. When `tunnel.kind` is `aws_ssm`, validation MUST require `target` to be an instance or managed-node id (`i-…` / `mi-…`) or `ssm:` followed by a non-empty SSM parameter name, `remote_host` to be non-empty and `remote_port` non-zero when present, an effective region (tunnel `region`, else the IAM `region`) that is a known AWS region, and — when `auth.method` is `password` — a tunnel `profile`. The platform's `connection-registry` continues to treat `params` as opaque JSON; only the Postgres module reads it.

#### Scenario: Valid params round-trip

- **WHEN** the user creates a Postgres connection with `host: "db.local"`, `port: 5432`, `database: "analytics"`, `username: "ana"`, `sslmode: "require"`, `application_name: "argus"`, `read_only: false`
- **THEN** the connection is persisted via `connections.create` and `connections.list` returns the same params shape

#### Scenario: Empty host rejected

- **WHEN** the user submits a Postgres params object with `host: ""` (empty or whitespace only)
- **THEN** the Postgres module returns `AppError::Validation` and no row is created

#### Scenario: Out-of-range port rejected

- **WHEN** the user submits a Postgres params object with `port: 0` or `port: 70000`
- **THEN** the Postgres module returns `AppError::Validation` and no row is created

#### Scenario: Unknown sslmode rejected

- **WHEN** the user submits a Postgres params object with `sslmode: "allow"` (a libpq value not in the supported enum)
- **THEN** the Postgres module returns `AppError::Validation` with a message naming the supported values

#### Scenario: read_only defaults to false

- **WHEN** the user submits Postgres params without an explicit `read_only` field
- **THEN** the persisted row has `read_only: false`

#### Scenario: auth defaults to password

- **WHEN** Postgres params JSON persisted before this change (no `auth` field) is deserialized
- **THEN** the params resolve to `auth: { method: "password" }` and connecting uses the keychain password exactly as before

#### Scenario: IAM params round-trip

- **WHEN** the user creates a Postgres connection with `sslmode: "verify-full"` and `auth: { method: "aws_iam", aws_auth: "profile", profile: "ops", region: "us-east-1" }`
- **THEN** `connections.list` returns the same `auth` object

#### Scenario: IAM with weaker sslmode rejected

- **WHEN** the user submits Postgres params with `auth.method: "aws_iam"` and `sslmode` `"disable"` or `"prefer"`
- **THEN** the Postgres module returns `AppError::Validation` with a message stating that IAM authentication requires TLS (`require`, `verify-ca` or `verify-full`)

#### Scenario: IAM without region rejected

- **WHEN** the user submits Postgres params with `auth.method: "aws_iam"` and an empty or unknown `region`
- **THEN** the Postgres module returns `AppError::Validation` naming the region field

#### Scenario: IAM profile mode without profile rejected

- **WHEN** the user submits Postgres params with `auth: { method: "aws_iam", aws_auth: "profile", region: "us-east-1" }` and no `profile`
- **THEN** the Postgres module returns `AppError::Validation` with the message `profile is required when auth = profile`

#### Scenario: tunnel defaults to none

- **WHEN** Postgres params JSON persisted before this change (no `tunnel` field) is deserialized
- **THEN** the params have no tunnel and connecting dials `host:port` directly exactly as before

#### Scenario: SSM tunnel params round-trip

- **WHEN** the user creates a Postgres connection with `tunnel: { kind: "aws_ssm", target: "ssm:/network/bastion-instance-id", profile: "dev", region: "us-east-1" }`
- **THEN** `connections.list` returns the same `tunnel` object

#### Scenario: Invalid tunnel target rejected

- **WHEN** the user submits Postgres params with `tunnel.target` set to `"bastion"` (neither an instance id nor `ssm:<name>`) or `"ssm:"`
- **THEN** the Postgres module returns `AppError::Validation` naming the `target` field

#### Scenario: Tunnel with password auth requires a profile

- **WHEN** the user submits Postgres params with `auth: { method: "password" }` and `tunnel: { kind: "aws_ssm", target: "i-0123456789abcdef0", region: "us-east-1" }` (no profile)
- **THEN** the Postgres module returns `AppError::Validation` stating that the tunnel needs an AWS profile with password authentication

#### Scenario: Tunnel inherits IAM profile and region

- **WHEN** the user submits Postgres params with `auth: { method: "aws_iam", aws_auth: "profile", profile: "ops", region: "us-east-1" }` and `tunnel: { kind: "aws_ssm", target: "i-0123456789abcdef0" }`
- **THEN** validation succeeds and the tunnel uses profile `ops` in `us-east-1`

### Requirement: Test connection command

The Postgres module SHALL expose a Tauri command `postgres.testConnection(params, secret?)` that opens a single Postgres connection (no pool), runs `SELECT version()`, closes it, and returns either `{ ok: true, latencyMs: number, serverVersion: string }` or `{ ok: false, error: AppError }`. The command MUST honor `sslmode` for TLS behavior, MUST timeout after 8 seconds total (38 seconds total when an SSM tunnel is configured, covering the 30-second tunnel open timeout), MUST open a temporary SSM tunnel when `tunnel` is set and close it before returning on every outcome including timeout, and MUST NOT persist anything. The command SHALL emit exactly one `argus:activity-log` event before returning, with `kind: "test_connection"`, `connection_id: null`, `origin: "user"`, `duration_ms` measuring the wall time spent in the command, `sql: null`, `params: null`, `metric: { kind: "server_version", value: serverVersion }` on success or `null` on failure, and `status` matching the result.

#### Scenario: Successful test against a reachable server

- **WHEN** the user fills the form for a reachable Postgres instance and clicks "Test"
- **THEN** the command returns `{ ok: true, latencyMs: <measured>, serverVersion: "PostgreSQL 16.x ..." }` within the timeout

#### Scenario: Wrong password reported as Postgres error

- **WHEN** the user tests a connection whose password is incorrect
- **THEN** the command returns `{ ok: false, error: AppError::Postgres }` with the SQLSTATE for invalid_password (28P01) preserved in the error code

#### Scenario: Unreachable host reported as Postgres error without code

- **WHEN** the user tests a connection whose host does not resolve
- **THEN** the command returns `{ ok: false, error: AppError::Postgres }` with `code: null` and a message indicating DNS or connect failure

#### Scenario: Timeout after 8 seconds

- **WHEN** the test takes longer than 8 seconds (network silently drops packets)
- **THEN** the command returns `{ ok: false, error: AppError::Postgres }` with a timeout message

#### Scenario: Test does not persist anything

- **WHEN** the user runs `postgres.testConnection` for a not-yet-saved form
- **AND** the user subsequently calls `connections.list`
- **THEN** the list does not contain a record for the tested params

#### Scenario: Successful test emits an activity-log entry

- **WHEN** the user runs `postgres.testConnection` and it succeeds
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "test_connection"`, `status: "ok"`, `metric: { kind: "server_version", value: <returned serverVersion> }`, `connection_id: null`

#### Scenario: Failing test emits an activity-log entry with error

- **WHEN** the user runs `postgres.testConnection` and the server rejects the password
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "test_connection"`, `status: "err"`, `error.code: "28P01"`, `metric: null`

#### Scenario: Test through an SSM tunnel leaves no process behind

- **WHEN** the user tests a connection with an `aws_ssm` tunnel, successfully or not
- **THEN** a temporary tunnel is opened for the test and, by the time the command returns, its `session-manager-plugin` process has exited and its SSM session was terminated

### Requirement: Connection form

The frontend SHALL provide a Postgres connection form, opened from the sidebar "+" button and from the `Connection: New Postgres…` palette command. The form MUST present two views switchable by a tab control: a "Form" view with fields `name`, `host`, `port`, `database`, `username`, an "Authentication" selector (`Password` | `AWS IAM`), `password` (only in `Password` mode), the shared AWS auth fields (auth method, profile or access keys) and `region` (only in `AWS IAM` mode), `sslmode`, `application_name`, `read_only`; and a "URL" view with a single text input plus a "Parse" button that fills the form fields and switches to the form view. In `AWS IAM` mode the `sslmode` select MUST default to `verify-full` and offer only `require`, `verify-ca`, `verify-full`; an "Advanced" section MUST expose optional `signing_host` / `signing_port`; an optional "CA certificate (PEM)" path field MUST be available in all modes; and the `region` field MUST be auto-filled from a host matching `*.<region>.rds.amazonaws.com` when the region is empty. A "Tunnel" section MUST offer `None` | `AWS SSM`; in `AWS SSM` mode it MUST show a target choice (`Instance ID` | `SSM parameter`) with one input, optional remote host/port under an advanced toggle (defaulting to the connection host/port), and profile and region selects that default to the IAM authentication settings ("Same as IAM authentication") and require a profile in `Password` mode; with a tunnel the signing-host warning MUST NOT be shown. The form MUST expose a "Test" button that invokes `postgres.testConnection` and shows the typed result inline, and "Save" / "Save & Connect" buttons that persist via `connections.create` (or `connections.update` in edit mode).

#### Scenario: Filling and saving a connection

- **WHEN** the user opens the form, fills valid fields, clicks "Save"
- **THEN** a row is created via `connections.create`, the dialog closes, and the connection appears in the sidebar

#### Scenario: Pasting a URL fills the form

- **WHEN** the user pastes a `postgresql://` URL in the URL view and clicks "Parse"
- **THEN** the form view becomes active with all parsed fields prefilled, and the password field contains the decoded password from the URL

#### Scenario: Test result shown inline

- **WHEN** the user clicks "Test" with valid form fields
- **THEN** the form shows either a green success row with `serverVersion` and `latencyMs`, or a red error row with the `AppError` message

#### Scenario: Save & Connect

- **WHEN** the user clicks "Save & Connect" with valid form fields
- **THEN** the connection is persisted, the dialog closes, `postgres.connect(id)` is invoked, and the sidebar reflects the connection as active

#### Scenario: Editing leaves the password unchanged when blank

- **WHEN** the user opens the form in edit mode, modifies `name`, leaves the password field empty, and clicks "Save"
- **THEN** `connections.update` is called with no `secret` field, the keychain entry is untouched, and the row is updated

#### Scenario: Switching to AWS IAM

- **WHEN** the user selects `AWS IAM` in the Authentication selector
- **THEN** the password field is hidden, the AWS auth fields and region are shown, and `sslmode` defaults to `verify-full` with only `require`, `verify-ca`, `verify-full` offered

#### Scenario: Region auto-filled from RDS host

- **WHEN** the user is in `AWS IAM` mode with an empty region and enters host `mydb.abc123.sa-east-1.rds.amazonaws.com`
- **THEN** the region field becomes `sa-east-1`

#### Scenario: Saving IAM with profile stores no secret

- **WHEN** the user saves an `AWS IAM` connection with `aws_auth: "profile"`
- **THEN** `connections.create` is called without a `secret`, and on update any previously stored password secret is cleared

#### Scenario: Saving IAM with access keys stores the AWS secret

- **WHEN** the user saves an `AWS IAM` connection with `aws_auth: "access_keys"` and fills the key fields
- **THEN** the `secret` sent to `connections.create` is the JSON `{ access_key_id, secret_access_key, session_token? }`

#### Scenario: Configuring an SSM tunnel by parameter

- **WHEN** the user selects `AWS SSM` in the Tunnel section, chooses `SSM parameter`, enters `/network/bastion-instance-id`, and saves
- **THEN** `connections.create` receives `params.tunnel = { kind: "aws_ssm", target: "ssm:/network/bastion-instance-id" }` plus any profile/region chosen

#### Scenario: Tunnel with password auth requires a profile in the form

- **WHEN** the user is in `Password` mode, selects `AWS SSM`, and leaves the tunnel profile empty
- **THEN** Save and Test are blocked with an inline error on the profile field

#### Scenario: No tunnel keeps the payload unchanged

- **WHEN** the user leaves the Tunnel section on `None` and saves
- **THEN** the `params` sent to `connections.create` contain no `tunnel` field

## ADDED Requirements

### Requirement: Physical connections through an SSM tunnel

When `tunnel.kind` is `aws_ssm`, the Postgres module SHALL route every new physical connection — the test connection, the pool's initial connection and every later growth or replacement — through the connection's `aws-ssm-tunnel`, by dialing TCP to `127.0.0.1:<tunnel local port>` while keeping `host` as the TLS server name (libpq `hostaddr` semantics). In `aws_iam` mode the token MUST still be signed for `signing_host`/`signing_port` when set, otherwise for `host`/`port`. `verify-full` MUST verify the server certificate against `host`, never against `127.0.0.1`. `postgres.connect` MUST open the tunnel before building the pool so tunnel errors are returned by the connect command, and MUST use a 38-second timeout when a tunnel is configured. Query cancellation MUST reach the server through the same tunnel.

#### Scenario: verify-full and IAM through the tunnel

- **WHEN** the user connects with `host: "mydb.abc123.us-east-1.rds.amazonaws.com"`, `port: 5432`, `sslmode: "verify-full"`, IAM auth and an `aws_ssm` tunnel
- **THEN** the TCP connection goes to `127.0.0.1:<local port>`, the certificate is verified against `mydb.abc123.us-east-1.rds.amazonaws.com`, the token is signed for `mydb.abc123.us-east-1.rds.amazonaws.com:5432`, and the connection succeeds

#### Scenario: New physical connection after the tunnel dropped

- **WHEN** the tunnel's plugin process exited (e.g. the SSM idle timeout ended the session) and a query needs a new physical connection
- **THEN** the tunnel is reopened on a new local port and the new connection succeeds without the user reconnecting

#### Scenario: Tunnel error reported on connect

- **WHEN** the user connects a connection whose tunnel target is offline
- **THEN** `postgres.connect` returns the tunnel's `AppError::Aws` (code `TargetNotConnected`) and no pool is registered

### Requirement: Tunnel closed with the connection

The tunnel of a Postgres connection SHALL live exactly as long as its pool: `postgres.disconnect`, `postgres.disconnectAll` / `disconnect_all_connections`, and application exit MUST close the tunnel (stop the `session-manager-plugin` process and terminate the SSM session). A failed `postgres.connect` MUST close any tunnel it opened.

#### Scenario: Disconnect closes the tunnel

- **WHEN** the user disconnects a connection that has an open SSM tunnel
- **THEN** its `session-manager-plugin` process exits and its SSM session is terminated

#### Scenario: Quitting the app closes every tunnel

- **WHEN** the user quits Argus with two tunneled Postgres connections open
- **THEN** no `session-manager-plugin` process started by Argus remains running

#### Scenario: Failed connect leaves no tunnel

- **WHEN** the tunnel opens but the database rejects authentication
- **THEN** `postgres.connect` returns the authentication error and the tunnel is closed
