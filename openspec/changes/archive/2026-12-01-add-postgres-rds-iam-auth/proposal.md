## Why

Teams running PostgreSQL on Amazon RDS / Aurora want every operator to connect with their **personal IAM-mapped database role** (e.g. `ops_<name>`) instead of sharing `postgres` or nominal password accounts. RDS supports this natively via **IAM database authentication** — a short-lived (≤15 min) SigV4-signed token used as the password, over TLS with full certificate verification. Argus already resolves AWS credentials (profile incl. SSO / assume-role, or access keys) for DynamoDB, Athena and CloudWatch, so the missing pieces are narrow: sign a token per physical connection, and trust the Amazon RDS CA so `sslmode=verify-full` works against RDS endpoints (today `verify-full` only trusts Mozilla roots and fails against RDS).

## What Changes

- **New Postgres auth mode `aws_iam`**: `PostgresParams` gains an optional `auth` field (tagged enum) — `password` (default, current behavior) or `aws_iam { aws_auth: profile|access_keys, profile?, region }`. Existing saved connections deserialize unchanged as `password` (no SQLite migration).
- **Per-connection token signing**: in IAM mode, every new physical connection (pool growth, recycle replacement, test connection) signs a fresh RDS auth token for `host:port:username:region` using `aws-sdk-rds`'s `AuthTokenGenerator`. No token cache. The pool is built with `deadpool_postgres::Manager::from_connect` and a custom `Connect` implementation; password mode keeps the current `Manager::from_config` path.
- **Amazon RDS CA trust**: the RDS global CA bundle is embedded in the binary and added to the rustls root store for `verify-ca` / `verify-full` (alongside webpki roots, so RDS Proxy / ACM certificates keep working). IAM mode **requires** `sslmode = verify-full` (backend validation + locked UI select).
- **TLS config reused for query cancellation**: the active pool stores its rustls client config so cancel requests use the same trust store instead of rebuilding it from `sslmode`.
- **Shared AWS credentials helper**: the `SdkConfig` builder duplicated in the DynamoDB, Athena and CloudWatch clients is extracted into a shared `platform/aws` module (shared `AwsAuth` type, same keychain JSON secret shape). The three existing engines migrate without behavior change.
- **Shared `<AwsAuthFields>` frontend component**: the auth-method radios + access-key fields + profile select, duplicated across the DynamoDB / Athena / CloudWatch forms, become one component reused by the Postgres form.
- **Postgres form**: new "Authentication" selector (Password | AWS IAM). IAM hides the password field, shows `<AwsAuthFields>` + region (auto-filled from `*.<region>.rds.amazonaws.com` hosts), locks SSL to `verify-full`, and labels the username as the personal IAM-enabled DB role.
- **Actionable errors**: credential failures (expired SSO, missing profile) surface as `AppError::Aws` with a "run `aws sso login --profile X`" hint; server-side rejection (28P01 / 28000) in IAM mode carries a hint about the `rds_iam` grant and the `rds-db:connect` IAM policy.
- **Docs**: README section describing server/IAM prerequisites.
- **Dependency**: add `aws-sdk-rds` (auth-token module only used).

## Capabilities

### New Capabilities
- `aws-credentials`: the shared AWS credential resolution used by every AWS-backed feature — auth methods (profile / access keys), keychain secret shape, `SdkConfig` construction, and credential error classification.

### Modified Capabilities
- `postgres-connection`: params shape gains `auth` (password | aws_iam) with IAM-specific validation (verify-full required, region required); test/connect sign an IAM token per physical connection; `verify-ca`/`verify-full` trust the Amazon RDS CA bundle; the connection form gains the authentication selector.

## Impact

- **Backend (`packages/app/src-tauri/`)**: `modules/postgres/{params.rs,tls.rs,pool.rs,commands.rs,schema_commands.rs,data.rs}`, new `modules/postgres/iam.rs`, new `platform/aws/` module, `modules/{dynamo,athena,cloudwatch}/client.rs` refactored onto it, new embedded asset `assets/rds-global-bundle.pem`, `Cargo.toml` (+`aws-sdk-rds`).
- **Frontend (`packages/app/src/`)**: `modules/postgres/{types.ts,ConnectionForm.tsx}`, new `platform/aws/AwsAuthFields.tsx` (or equivalent shared location), `modules/{dynamo,athena,cloudwatch}/ConnectionForm.tsx` migrated to the shared component.
- **No change** to connection persistence schema, secret storage keys, IPC command names, or MySQL / MSSQL behavior.
- **Build**: `aws-sdk-rds` is a large generated crate; clean-build time delta must be measured (fallback: hand-rolled `aws-sigv4` presign).
- **External prerequisites (operator side)**: RDS instance with IAM auth enabled; DB role with `GRANT rds_iam`; IAM policy allowing `rds-db:connect` on `arn:aws:rds-db:<region>:<account>:dbuser:<dbi-resource-id>/<db-user>`.
