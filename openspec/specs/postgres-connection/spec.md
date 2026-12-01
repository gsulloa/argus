# postgres-connection Specification

## Purpose
TBD - created by archiving change add-postgres-connection. Update Purpose after archive.
## Requirements
### Requirement: Postgres connection params shape

The Postgres module SHALL define and own a typed params shape: `{ host: string, port: u16, database: string, username: string, sslmode: "disable"|"prefer"|"require"|"verify-ca"|"verify-full", application_name?: string, read_only: boolean, auth?: PgAuth }` where `PgAuth` is a tagged union on `method`: `{ method: "password" }` or `{ method: "aws_iam", aws_auth: "profile"|"access_keys", profile?: string, region: string, signing_host?: string, signing_port?: u16 }`, plus an optional `ssl_root_cert?: string` (path to a PEM CA file) on the params in any auth mode. When `auth` is absent the connection MUST behave as `{ method: "password" }`, so connections persisted before IAM support load unchanged. When a connection is created or updated with `kind: "postgres"`, the Postgres module MUST validate the params before persistence and reject invalid values with `AppError::Validation`. In `aws_iam` mode validation MUST additionally require `sslmode` to be `require`, `verify-ca` or `verify-full`, a known AWS region, and a profile name when `aws_auth` is `profile`. The platform's `connection-registry` continues to treat `params` as opaque JSON; only the Postgres module reads it.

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

### Requirement: Postgres connection URL parsing

The Postgres module SHALL expose a pure function `parsePostgresUrl(url: string)` that accepts `postgresql://` and `postgres://` URLs and returns `{ params: PostgresParams, password?: string }`. The function MUST URL-decode user info, default the port to `5432` when absent, map the `sslmode` query parameter to the typed enum, copy `application_name` from query params, and return a typed error for malformed URLs or unknown `sslmode` values.

#### Scenario: Full URL parses

- **WHEN** the user pastes `postgresql://ana:s3cret@db.local:5433/analytics?sslmode=require&application_name=argus`
- **THEN** `parsePostgresUrl` returns params `{ host: "db.local", port: 5433, database: "analytics", username: "ana", sslmode: "require", application_name: "argus", read_only: false }` and `password: "s3cret"`

#### Scenario: Missing port defaults to 5432

- **WHEN** the user pastes `postgresql://ana@db.local/analytics`
- **THEN** the returned params have `port: 5432`

#### Scenario: URL-encoded credentials are decoded

- **WHEN** the user pastes `postgresql://us%40r:p%2Fss@db.local/analytics`
- **THEN** the returned `username` is `us@r` and the returned `password` is `p/ss`

#### Scenario: Malformed URL rejected

- **WHEN** the user pastes a string that is not a valid URL (for example `not-a-url`)
- **THEN** `parsePostgresUrl` returns a typed error and the form shows a clear message

#### Scenario: Unknown sslmode in URL rejected

- **WHEN** the user pastes a URL with `?sslmode=allow`
- **THEN** `parsePostgresUrl` returns a typed error naming the supported sslmode values

### Requirement: Test connection command

The Postgres module SHALL expose a Tauri command `postgres.testConnection(params, secret?)` that opens a single Postgres connection (no pool), runs `SELECT version()`, closes it, and returns either `{ ok: true, latencyMs: number, serverVersion: string }` or `{ ok: false, error: AppError }`. The command MUST honor `sslmode` for TLS behavior, MUST timeout after 8 seconds total, and MUST NOT persist anything. The command SHALL emit exactly one `argus:activity-log` event before returning, with `kind: "test_connection"`, `connection_id: null`, `origin: "user"`, `duration_ms` measuring the wall time spent in the command, `sql: null`, `params: null`, `metric: { kind: "server_version", value: serverVersion }` on success or `null` on failure, and `status` matching the result.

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

### Requirement: Connect command and pool registry

The Postgres module SHALL expose a Tauri command `postgres.connect(connectionId)` that loads the params and secret for the given id, builds a `deadpool-postgres` pool with min=1, max=4, eagerly fetches one connection to verify the handshake, and registers the pool in a backend `PgPoolRegistry` keyed by connection id. If a pool already exists for the id, the existing pool MUST be returned without rebuilding. On success the command returns `{ serverVersion: string, readOnly: boolean }`. The command SHALL emit exactly one `argus:activity-log` event before returning, with `kind: "connect"`, `connection_id: <id>`, `origin: "user"`, `sql: null`, `params: null`, `metric: { kind: "server_version", value: serverVersion }` on success (`null` on failure), `status` matching the result, and `duration_ms` covering the entire command.

#### Scenario: Connect succeeds and exposes server version

- **WHEN** the user invokes `postgres.connect(id)` for a valid Postgres connection
- **THEN** the command returns `{ serverVersion: "PostgreSQL 16.x ...", readOnly: false }` and the pool is now registered under `id`

#### Scenario: Idempotent connect

- **WHEN** the user invokes `postgres.connect(id)` for an id that already has a registered pool
- **THEN** the command returns the same `{ serverVersion, readOnly }` without rebuilding the pool

#### Scenario: Connect with handshake failure returns AppError

- **WHEN** the user invokes `postgres.connect(id)` and the handshake fails (auth, TLS, network)
- **THEN** the command returns `AppError::Postgres` and no pool is registered under `id`

#### Scenario: Connect for unknown id

- **WHEN** the user invokes `postgres.connect(id)` for an id not present in the connections table
- **THEN** the command returns `AppError::NotFound` and no pool is registered

#### Scenario: Successful connect emits an activity-log entry

- **WHEN** `postgres.connect(id)` succeeds
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "connect"`, `status: "ok"`, `connection_id: <id>`, `origin: "user"`, `metric: { kind: "server_version", value: <returned serverVersion> }`

#### Scenario: Failing connect emits an activity-log entry with error

- **WHEN** `postgres.connect(id)` fails because the host is unreachable
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "connect"`, `status: "err"`, `connection_id: <id>`, `metric: null`, `error.message` describing the failure

### Requirement: Disconnect command

The Postgres module SHALL expose a Tauri command `postgres.disconnect(connectionId)` that removes the pool registered under the given id from the registry. Idle connections in the pool MUST be closed; in-flight queries MUST be allowed to complete. Disconnecting an id that has no registered pool MUST return success silently. The command SHALL emit exactly one `argus:activity-log` event before returning, with `kind: "disconnect"`, `connection_id: <id>`, `origin: "user"`, `sql: null`, `params: null`, `metric: null`, `status: "ok"`, and `duration_ms` covering the command.

#### Scenario: Disconnecting an active connection

- **WHEN** the user invokes `postgres.disconnect(id)` for an id that has a registered pool
- **THEN** the pool is removed from the registry and `postgres.listActive` no longer includes the id

#### Scenario: Disconnect when not connected is a no-op

- **WHEN** the user invokes `postgres.disconnect(id)` for an id that has no registered pool
- **THEN** the command returns success without error

#### Scenario: Disconnect emits an activity-log entry

- **WHEN** the user invokes `postgres.disconnect(id)`
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "disconnect"`, `status: "ok"`, `connection_id: <id>`, `origin: "user"`

### Requirement: Active connections enumeration and event

The Postgres module SHALL expose a Tauri command `postgres.listActive()` that returns the currently registered pools as `Array<{ id: UUID, serverVersion: string, readOnly: boolean, connectedAt: ISO8601 }>`. After every successful `connect` or `disconnect`, the module SHALL emit a Tauri event `postgres:active-changed` with no payload, allowing the frontend to refresh.

#### Scenario: List active is empty initially

- **WHEN** no connections have been opened in the current app session
- **THEN** `postgres.listActive` returns `[]`

#### Scenario: Connect emits active-changed

- **WHEN** the user invokes `postgres.connect(id)` and it succeeds
- **THEN** the event `postgres:active-changed` is emitted exactly once

#### Scenario: Disconnect emits active-changed

- **WHEN** the user invokes `postgres.disconnect(id)` for a registered pool
- **THEN** the event `postgres:active-changed` is emitted exactly once

### Requirement: Read-only enforcement at the module boundary

When a connection's `params.read_only` is `true`, every Postgres session acquired from its pool SHALL execute `SET SESSION default_transaction_read_only = on; SET SESSION transaction_read_only = on;` immediately after handshake. The Postgres module SHALL provide two execution helpers — `executeQuery` (always allowed) and `executeMutation` (rejected at the Rust boundary if the pool is read-only) — and MUST NOT expose a generic raw-pool accessor that bypasses these helpers.

`executeMutation(connection_id, sql, params)` MUST be implemented as a real, callable helper (not a stub or contract-only). It MUST:

1. Look up the pool for `connection_id` in `PgPoolRegistry`. Return `AppError::NotFound` if absent.
2. Check the pool's `read_only` flag BEFORE acquiring a client. If `true`, return `AppError::Validation { message: "connection is read-only" }` without dispatching any statement to the wire.
3. Acquire a client from the pool, execute the statement with bound `params`, and return the row count or affected-rows count.
4. Honor the same 15s timeout + cancel-token pattern used by `executeQuery`.

Higher-level commands that need transactional control (e.g. `postgres_apply_table_edits`) MAY acquire a client directly from the pool to manage the transaction lifetime explicitly — but MUST first perform the same `read_only` check that `executeMutation` performs.

#### Scenario: Mutation rejected before reaching the wire

- **WHEN** any module calls `executeMutation(id, "UPDATE t SET x = 1", [])` for a connection with `read_only: true`
- **THEN** the helper returns `AppError::Validation` with message `"connection is read-only"` and no SQL is sent to the server

#### Scenario: Mutation executes on writable connection

- **WHEN** any module calls `executeMutation(id, "UPDATE t SET x = $1 WHERE id = $2", ["a", 1])` for a writable connection
- **THEN** the statement is dispatched, the bound parameters are used, and the helper returns the affected-row count

#### Scenario: Read query allowed on read-only connection

- **WHEN** any module calls `executeQuery(id, "SELECT 1", [])` for a connection with `read_only: true`
- **THEN** the query executes successfully

#### Scenario: Mutation rejected by server if it slips through

- **WHEN** a stored procedure or trigger fires a write on a read-only session
- **THEN** Postgres rejects it with SQLSTATE 25006 (`read_only_sql_transaction`) and the error surfaces as `AppError::Postgres` with that code

#### Scenario: Transactional caller skips executeMutation but still checks read-only

- **WHEN** `postgres_apply_table_edits` runs against a connection with `read_only: true`
- **THEN** the command returns `AppError::Validation { message: "connection is read-only" }` BEFORE any `BEGIN` is dispatched

### Requirement: Connection form

The frontend SHALL provide a Postgres connection form, opened from the sidebar "+" button and from the `Connection: New Postgres…` palette command. The form MUST present two views switchable by a tab control: a "Form" view with fields `name`, `host`, `port`, `database`, `username`, an "Authentication" selector (`Password` | `AWS IAM`), `password` (only in `Password` mode), the shared AWS auth fields (auth method, profile or access keys) and `region` (only in `AWS IAM` mode), `sslmode`, `application_name`, `read_only`; and a "URL" view with a single text input plus a "Parse" button that fills the form fields and switches to the form view. In `AWS IAM` mode the `sslmode` select MUST default to `verify-full` and offer only `require`, `verify-ca`, `verify-full`; an "Advanced" section MUST expose optional `signing_host` / `signing_port`; an optional "CA certificate (PEM)" path field MUST be available in all modes; and the `region` field MUST be auto-filled from a host matching `*.<region>.rds.amazonaws.com` when the region is empty. The form MUST expose a "Test" button that invokes `postgres.testConnection` and shows the typed result inline, and "Save" / "Save & Connect" buttons that persist via `connections.create` (or `connections.update` in edit mode).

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

### Requirement: Sidebar Postgres connection rows

The sidebar's "Connections" section SHALL render each Postgres connection as a row containing a Postgres icon, the connection name, a status indicator (green dot when `useActiveConnections()` reports the id as connected, neutral dot when inactive, spinner while a connect call is in flight), and an "RO" badge when `params.read_only` is true.

The row's primary click handler SHALL behave as follows: on an inactive row it initiates `postgres.connect`; on a row whose connection is in flight (`postgres.connect` not yet resolved) it is a no-op; on an active row it performs no destructive action (no-op or non-destructive subtree affordance). The row click MUST NOT dispatch `postgres.disconnect`.

Disconnect MUST be reachable only from a dedicated `⏻` (power) button rendered on every active row, always visible (not hover-only) and sized to be a deliberate target distinct from the row body, or from the row's right-click context menu's `Disconnect` entry, or from the section-level "Disconnect all" affordance.

Right-clicking a row opens a context menu. On an active row the menu includes `New SQL Query`, `Disconnect`, then a separator, then `Edit`, `Duplicate`, and `Delete`. On an inactive row the menu includes only `Edit`, `Duplicate`, and `Delete`.

#### Scenario: Click on an inactive row connects

- **WHEN** the user clicks an inactive connection row
- **THEN** `postgres.connect(id)` is invoked; on success the active indicator turns green

#### Scenario: Click on an active row does not disconnect

- **WHEN** the user clicks the body of a connection row whose connection is currently active
- **THEN** no `postgres.disconnect` command is dispatched and the active state of the connection is unchanged

#### Scenario: Click on a connecting row does not disconnect or re-connect

- **WHEN** the user clicks the body of a connection row while `postgres.connect` for that row is still pending
- **THEN** no additional `postgres.connect` or `postgres.disconnect` is dispatched until the in-flight call resolves

#### Scenario: Disconnect button is always visible on active rows

- **WHEN** any connection is active in the sidebar
- **THEN** that row renders a `⏻` button regardless of hover state, with a `title`/`aria-label` of "Disconnect"

#### Scenario: Disconnect button is hidden on inactive rows

- **WHEN** a connection is not active
- **THEN** the row does not render a `⏻` button

#### Scenario: RO badge visible when read-only

- **WHEN** a connection has `params.read_only: true`
- **THEN** the row displays an "RO" badge next to the name

#### Scenario: Right-click context menu on active row

- **WHEN** the user right-clicks an active connection row
- **THEN** a menu appears with `New SQL Query`, `Disconnect`, `Edit`, `Duplicate`, and `Delete`; choosing `Edit` opens the form prefilled with the connection's params and an empty password field

#### Scenario: Right-click context menu on inactive row

- **WHEN** the user right-clicks an inactive connection row
- **THEN** a menu appears with `Edit`, `Duplicate`, and `Delete`

#### Scenario: Delete confirmation

- **WHEN** the user chooses `Delete` from the context menu and confirms
- **THEN** `connections.delete(id)` is invoked, the row disappears, and any active pool for that id is dropped via `postgres.disconnect`

### Requirement: Disconnect requires a confirmation step

Activating the per-row `⏻` Disconnect button SHALL open a confirmation dialog before any `postgres.disconnect` is dispatched. The dialog MUST always be shown (it MUST NOT be skipped when there is no apparent state at risk). The dialog body MUST adapt to what is open for that connection at the moment the dialog opens:

- A "Disconnect `<name>`?" heading line is always present.
- When one or more tabs belong to that connection, a "N tab(s) will close." line is shown with the exact count.
- When one or more dirty edit buffers belong to that connection, a strong-warning line "M unsaved edit(s) will be discarded:" is shown followed by the list of affected `<table>` names. The strong-warning line MUST be visually distinct from the tab-count line.

The dialog footer MUST present a non-destructive Cancel action and a destructive-styled Disconnect action. Cancel MUST close the dialog without dispatching any command. Disconnect MUST dispatch `postgres.disconnect(connectionId)` and close the dialog.

The dialog MUST source the dirty-buffer summary from the same registry that gates per-tab close confirmation; a tab whose close confirmation reports clean MUST NOT contribute a "unsaved edit" line.

#### Scenario: Confirm shows even with nothing at risk

- **WHEN** the user clicks `⏻` on an active connection that has zero open tabs and zero dirty buffers
- **THEN** the confirmation dialog opens with only the heading line and a [Cancel] [Disconnect] footer
- **AND** no `postgres.disconnect` is dispatched until Disconnect is clicked

#### Scenario: Confirm lists tab count when tabs are open

- **WHEN** the user clicks `⏻` on a connection that has 3 open tabs and zero dirty buffers
- **THEN** the dialog body includes a line stating "3 tabs will close."

#### Scenario: Confirm warns and names tables when buffers are dirty

- **WHEN** the user clicks `⏻` on a connection that has 2 open tabs, of which 1 has a dirty edit buffer for the `users` table
- **THEN** the dialog body includes "2 tabs will close." and a separate strong-warning line "1 unsaved edit will be discarded:" followed by `users`

#### Scenario: Cancel does not disconnect

- **WHEN** the confirmation dialog is open and the user clicks Cancel
- **THEN** no `postgres.disconnect` is dispatched and the dialog closes

#### Scenario: Disconnect proceeds and closes the dialog

- **WHEN** the confirmation dialog is open and the user clicks Disconnect
- **THEN** `postgres.disconnect(connectionId)` is dispatched exactly once and the dialog closes

### Requirement: Connecting visual state ignores further clicks

While `postgres.connect` is in flight for a given connection row, the row SHALL display a busy indicator in place of the active dot (a spinner or equivalent) and its primary click handler MUST be a no-op. The busy state begins when `postgres.connect` is dispatched and ends when the promise resolves or rejects.

#### Scenario: Connecting row shows a busy indicator

- **WHEN** the user clicks an inactive connection row and `postgres.connect` is dispatched
- **THEN** until the call resolves, the row's active dot is replaced with a busy indicator

#### Scenario: Click during connecting is a no-op

- **WHEN** the user clicks the body of a row that is in the connecting state
- **THEN** no additional `postgres.connect` or `postgres.disconnect` is dispatched

### Requirement: Disconnect-all command and trigger

The sidebar Connections section header SHALL render a "Disconnect all" affordance that is visible only when at least one connection is active. Activating it MUST open the same confirmation dialog defined for per-row disconnect, with the body aggregating across every active connection: total connection count, total tab count across those connections, and a strong-warning line when any of those tabs has a dirty edit buffer (listing each affected `<connection>.<table>` pair).

The Postgres module SHALL expose a Tauri command `postgres.disconnect_all()` that snapshots the set of currently active pool ids under the registry's write lock, removes all of them, and returns the number of pools that were dropped. After the command completes the module SHALL emit exactly one `postgres:active-changed` event and exactly one `argus:activity-log` event with `kind: "disconnect"`, `connection_id: null`, `origin: "user"`, `status: "ok"`, `duration_ms` covering the whole command, `sql: null`, `params: null`, and a metric describing the count of dropped pools.

The frontend "Disconnect all" Disconnect action MUST dispatch `postgres.disconnect_all()` once rather than looping per-id `postgres.disconnect` calls.

#### Scenario: Disconnect-all affordance hidden when no connection is active

- **WHEN** zero connections are active
- **THEN** the Connections section header does not render a Disconnect-all affordance

#### Scenario: Disconnect-all affordance visible when one or more are active

- **WHEN** at least one connection is active
- **THEN** the Connections section header renders a Disconnect-all affordance with a `title`/`aria-label` of "Disconnect all"

#### Scenario: Disconnect-all dialog aggregates counts

- **WHEN** the user activates Disconnect-all with 3 active connections that together have 5 open tabs and 1 dirty buffer for `analytics.users`
- **THEN** the confirmation dialog shows the connection count, "5 tabs will close.", and a strong-warning line listing `analytics.users`

#### Scenario: Disconnect-all dispatches one command

- **WHEN** the user confirms the Disconnect-all dialog with 3 active connections
- **THEN** exactly one `postgres.disconnect_all()` Tauri command is dispatched
- **AND** zero per-id `postgres.disconnect()` commands are dispatched as part of this gesture

#### Scenario: disconnect_all removes all pools

- **WHEN** the backend receives `postgres.disconnect_all()` with 3 registered pools
- **THEN** all 3 pools are removed from `PgPoolRegistry` and `postgres.list_active()` subsequently returns an empty list

#### Scenario: disconnect_all emits one active-changed event

- **WHEN** `postgres.disconnect_all()` completes successfully with N ≥ 1 pools dropped
- **THEN** exactly one `postgres:active-changed` event is emitted

#### Scenario: disconnect_all emits one activity-log entry

- **WHEN** `postgres.disconnect_all()` completes with N pools dropped
- **THEN** exactly one `argus:activity-log` event is emitted with `kind: "disconnect"`, `status: "ok"`, `connection_id: null`, and a metric whose value equals N

#### Scenario: disconnect_all with no active pools is a no-op

- **WHEN** `postgres.disconnect_all()` is invoked while `PgPoolRegistry` is empty
- **THEN** the command returns 0, no `postgres:active-changed` event is emitted, and no `argus:activity-log` event is emitted

### Requirement: Palette commands for Postgres connections

The Postgres module SHALL register the following commands in the `command-palette` registry on app start: `Connection: New Postgres…` (opens the form), `Connection: Test…` (tests the currently selected connection or, if none selected, opens a chooser), `Connection: Connect…` (connects the currently selected connection), and `Connection: Disconnect…` (disconnects the currently selected connection).

#### Scenario: New Postgres command opens the form

- **WHEN** the user opens the palette and activates `Connection: New Postgres…`
- **THEN** the connection form opens in "Form" view with empty fields

#### Scenario: Test command without a selection shows a chooser

- **WHEN** the user activates `Connection: Test…` with no sidebar selection
- **THEN** the palette transitions to a chooser listing existing Postgres connections, and selecting one runs the test

### Requirement: Postgres icon visual identity

The `PostgresIcon` component exported from `src/modules/postgres/index.ts` SHALL render an organic, rounded silhouette that reads as an elephant head-and-trunk profile, designed so that at 14px (the sidebar connection-row size) it is unambiguously distinguishable from the `DynamoIcon` silhouette without color cues.

The icon MUST:
- Use a 24×24 viewBox.
- Use hairline strokes only (`stroke-width` 1.5, `stroke="currentColor"`, no `fill` other than `currentColor` on tiny detail nodes ≤1px radius such as the eye).
- Inherit color via `currentColor`. The component MUST NOT hardcode any color value, gradient, brand color, or duotone fill.
- Expose the same component contract as today: a named export `PostgresIcon` accepting `{ size?: number; className?: string }` with `size` defaulting to 16.
- Carry `role="img"` and `aria-label="Postgres"` on the root `<svg>`.

The silhouette's primary shape category SHALL be "rounded organic blob with a clearly identifiable curving trunk extending from the head mass" — it MUST NOT be a rectangle, a rounded rectangle, a cylinder, a stack of horizontal bands, a hexagon, or any other primarily-geometric form that could collide with another source-kind icon.

#### Scenario: Sidebar shows the icon at 14px next to a DynamoDB row

- **WHEN** the sidebar's Connections section renders a Postgres row immediately above or below a DynamoDB row at the default 14px icon size
- **THEN** the Postgres row's icon presents the elephant head-and-trunk silhouette, the DynamoDB row's icon presents the stacked-cylinder silhouette, and a user can identify each row's kind by icon alone (no name, no badge) at normal reading distance

#### Scenario: Icon inherits muted text color

- **WHEN** `PostgresIcon` is rendered inside the sidebar where the parent applies `color: var(--text-muted)`
- **THEN** every stroked path and any tiny filled detail node in the SVG renders in the muted text color, with no hardcoded color string anywhere in the component

#### Scenario: Icon component contract is preserved

- **WHEN** a caller renders `<PostgresIcon />`, `<PostgresIcon size={14} />`, `<PostgresIcon size={20} />`, or `<PostgresIcon className="foo" />`
- **THEN** the SVG renders at the requested square size (defaulting to 16), applies the optional className to the root `<svg>`, and exposes `role="img"` with `aria-label="Postgres"`

### Requirement: IAM token per physical connection

When `auth.method` is `aws_iam`, the Postgres module SHALL authenticate every new physical connection — the single connection opened by `postgres.testConnection`, each connection created by the `postgres.connect` pool (initial and later growth or replacement), and any other path that opens an authenticated session — with a freshly generated Amazon RDS IAM auth token signed for the connection's `host`, `port`, `username` and `region` using credentials resolved through the shared `aws-credentials` helper. Tokens MUST NOT be cached across physical connections and MUST NOT be persisted or logged. Already-open connections MUST NOT be torn down when a token's validity window elapses. In `password` mode behavior is unchanged.

#### Scenario: Pool growth after 15 minutes succeeds

- **WHEN** an IAM connection's pool was created more than 15 minutes ago and a query requires opening a new physical connection
- **THEN** the new connection authenticates with a newly signed token and the query succeeds

#### Scenario: Token not leaked to logs or activity log

- **WHEN** an IAM connection is tested or connected
- **THEN** no `argus:activity-log` event, tracing log line, or error message contains the token string

#### Scenario: Test connection signs one token

- **WHEN** the user tests an IAM connection
- **THEN** exactly one token is signed and used for the single test connection, and nothing is persisted

#### Scenario: Credential failure surfaces as AWS error

- **WHEN** the user tests or connects an IAM connection whose AWS profile has an expired SSO session
- **THEN** the command returns `AppError::Aws` whose message contains `aws sso login --profile <profile>`, and no pool is registered

### Requirement: Amazon RDS CA trust for verified TLS

For `sslmode` `verify-ca` and `verify-full`, the Postgres module SHALL trust the bundled Mozilla roots plus the Amazon RDS global CA bundle embedded in the application binary, plus the certificates in `ssl_root_cert` when set. `verify-full` MUST verify the hostname against the configured `host`; `verify-ca` MUST verify the certificate chain but NOT the hostname (libpq semantics). The rustls client configuration used to open a pool MUST be the same configuration used by query-cancellation requests for that pool.

#### Scenario: verify-full against an RDS endpoint

- **WHEN** the user connects with `sslmode: "verify-full"` to an RDS instance using an `rds-ca-rsa2048-g1` server certificate and its endpoint hostname
- **THEN** the TLS handshake succeeds

#### Scenario: verify-full against a publicly trusted server still works

- **WHEN** the user connects with `sslmode: "verify-full"` to a server whose certificate chains to a Mozilla root (e.g. RDS Proxy / ACM, or another managed Postgres)
- **THEN** the TLS handshake succeeds

#### Scenario: Hostname mismatch rejected

- **WHEN** the user connects with `sslmode: "verify-full"` using a CNAME that is not present in the RDS server certificate
- **THEN** the connection fails with `AppError::Postgres` whose message indicates a certificate/hostname verification failure

#### Scenario: Cancellation uses the pool's TLS config

- **WHEN** a running query on a `verify-full` RDS connection is cancelled
- **THEN** the cancel request is sent over TLS using the same root store (including the RDS CA) as the pool

### Requirement: Actionable IAM authentication errors

When `auth.method` is `aws_iam` and the server rejects authentication with SQLSTATE `28P01` or `28000`, the returned `AppError::Postgres` SHALL preserve the SQLSTATE code and its message MUST append a hint stating that the database role needs `GRANT rds_iam`, that the IAM principal needs `rds-db:connect` on the role's `dbuser` ARN, and that the host must be the RDS endpoint.

#### Scenario: Role without rds_iam

- **WHEN** the user tests an IAM connection whose database role was not granted `rds_iam`
- **THEN** the command returns `{ ok: false, error: AppError::Postgres }` with `code: "28P01"` (or `"28000"`) and a message containing `rds_iam` and `rds-db:connect`

#### Scenario: Password mode error unchanged

- **WHEN** the user tests a password connection with a wrong password
- **THEN** the error message is the server message only, with no IAM hint

### Requirement: IAM token signing endpoint override

When `auth.method` is `aws_iam`, the Postgres module SHALL sign the token for `signing_host` / `signing_port` when present, falling back to `host` / `port`, while the TCP connection always targets `host` / `port`.

#### Scenario: IAM through a local port-forward

- **WHEN** the user connects with `host: "localhost"`, `port: 15432`, `sslmode: "verify-ca"`, `auth.signing_host: "mydb.abc.us-east-1.rds.amazonaws.com"`, `auth.signing_port: 5432`
- **THEN** the token is signed for `mydb.abc.us-east-1.rds.amazonaws.com:5432`, the connection goes to `localhost:15432`, and the RDS certificate chain is verified without hostname check

#### Scenario: Unreadable custom CA

- **WHEN** the user tests a connection whose `ssl_root_cert` points to a missing file
- **THEN** the result is `AppError::Validation` naming the path

