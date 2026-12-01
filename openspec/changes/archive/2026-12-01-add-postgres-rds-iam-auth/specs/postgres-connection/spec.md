## MODIFIED Requirements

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

## ADDED Requirements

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
