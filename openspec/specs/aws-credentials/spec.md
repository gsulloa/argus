# aws-credentials Specification

## Purpose
TBD - created by archiving change add-postgres-rds-iam-auth. Update Purpose after archive.
## Requirements
### Requirement: Shared AWS auth shape

The backend SHALL define a single shared AWS auth type used by every AWS-backed feature (DynamoDB, Athena, CloudWatch, and Postgres IAM auth): an auth method `"profile" | "access_keys"` (snake_case on the wire), an optional `profile: string` (required when the method is `profile`), and a `region: string`. Engine-specific params MAY embed or mirror these fields, but they MUST resolve credentials exclusively through the shared helper. The wire format of existing DynamoDB / Athena / CloudWatch params MUST NOT change.

#### Scenario: Existing DynamoDB params still deserialize

- **WHEN** a DynamoDB connection persisted before this change (with `auth: "profile"`, `profile: "dev"`, `region: "us-east-1"`) is loaded
- **THEN** it deserializes without error and resolves credentials through the shared helper using profile `dev` and region `us-east-1`

#### Scenario: Profile method without a profile name rejected

- **WHEN** the shared helper is asked to build credentials with method `profile` and no profile name
- **THEN** it returns `AppError::Validation` with the message `profile is required when auth = profile`

### Requirement: Access-key secret shape in the keychain

When the auth method is `access_keys`, the connection's keychain secret (service `argus`, account `connection:{id}`) SHALL be a JSON string `{ "access_key_id": string, "secret_access_key": string, "session_token"?: string }`. When the method is `profile`, no secret is required and any stored secret MUST be ignored. The shared helper MUST reject a missing or malformed secret in `access_keys` mode with `AppError::Validation`.

#### Scenario: Access keys resolved from the secret

- **WHEN** the shared helper builds credentials with method `access_keys` and secret `{"access_key_id":"AKIA…","secret_access_key":"…","session_token":"…"}`
- **THEN** the resulting `SdkConfig` uses static credentials with that key id, secret and session token

#### Scenario: Missing secret in access-keys mode

- **WHEN** the shared helper builds credentials with method `access_keys` and no secret
- **THEN** it returns `AppError::Validation` with the message `credentials are required when auth = access_keys`

#### Scenario: Malformed secret in access-keys mode

- **WHEN** the shared helper builds credentials with method `access_keys` and secret `"not-json"`
- **THEN** it returns `AppError::Validation` with the message `credentials payload is malformed JSON`

### Requirement: SdkConfig construction

The shared helper SHALL build an `aws_config::SdkConfig` with `BehaviorVersion::latest()`, the given region, and either static credentials (`access_keys`) or the named profile (`profile`). Profile resolution MUST support everything `aws_config` supports for named profiles in `~/.aws/config` / `~/.aws/credentials` (static keys, SSO, `role_arn` + `source_profile`, `credential_process`) without engine-specific code. The helper MUST NOT perform any network call itself; identity verification (STS `GetCallerIdentity`) remains the caller's responsibility.

#### Scenario: Profile with SSO resolves lazily

- **WHEN** the helper builds an `SdkConfig` for profile `ops-sso` whose SSO session is expired
- **THEN** the helper returns `Ok(SdkConfig)` and the credential failure surfaces only when a caller first requests credentials

#### Scenario: Region applied

- **WHEN** the helper builds an `SdkConfig` with region `sa-east-1`
- **THEN** `sdk_config.region()` equals `sa-east-1`

### Requirement: Credential error classification

The shared helper SHALL expose a classification of credential-resolution failures into at least `ExpiredSso`, `ExpiredSessionToken`, `AccessDenied`, `ProfileNotFound` and `Other`, and a mapping to `AppError::Aws` whose message is actionable. For `ExpiredSso` the message MUST include the literal command `aws sso login --profile <profile>` using the connection's profile name. The existing `classify_aws_error` behavior for SDK operation errors MUST be preserved.

#### Scenario: Expired SSO produces an actionable message

- **WHEN** credential resolution for profile `ops-sso` fails because the SSO token has expired
- **THEN** the caller receives `AppError::Aws` whose message contains `aws sso login --profile ops-sso`

#### Scenario: Unknown profile

- **WHEN** credential resolution fails because profile `nope` does not exist in the AWS config files
- **THEN** the caller receives `AppError::Aws` whose message names the missing profile `nope`

