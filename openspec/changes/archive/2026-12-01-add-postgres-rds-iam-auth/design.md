## Context

Argus connects to PostgreSQL through `tokio-postgres 0.7` + `deadpool-postgres 0.14` with rustls 0.23 (`packages/app/src-tauri/src/modules/postgres/`). Today:

- `PostgresParams` (`params.rs:43-54`) has no auth concept; the password is the connection's keychain secret (`argus` / `connection:{id}`, `platform/secrets.rs`).
- `build_pg_config` (`pool.rs:231-243`) bakes the password into a `tokio_postgres::Config` once; `build_pool` (`pool.rs:247-280`) uses `Manager::from_config` (max 4 connections, lazily created, broken ones replaced on recycle). Every later physical connection reuses that static password.
- `client_config_for` (`tls.rs:19-43`) trusts only `webpki_roots` for `verify-ca` / `verify-full`. Amazon RDS server certificates (`rds-ca-rsa2048-g1`, `rds-ca-rsa4096-g1`, `rds-ca-ecc384-g1`) chain to Amazon RDS private roots distributed in `global-bundle.pem`, so `verify-full` against RDS fails today. RDS Proxy uses ACM certificates that chain to publicly trusted Amazon roots.
- Query cancellation rebuilds TLS from the stored `SslMode` (`ActivePool.sslmode`, `pool.rs:23-32`; `sslmode_for` at `pool.rs:171-177`; `fire_cancel` in `schema_commands.rs:59` and `data.rs:835`, called from `schema_commands.rs`, `data.rs`, `edit.rs`, `columns.rs`).
- AWS credentials for DynamoDB / Athena / CloudWatch are resolved by three copies of the same code (`dynamo/client.rs:148-205`, `athena/client.rs:64-127`, `cloudwatch/client.rs:137-196`): profile → `aws_config::defaults().profile_name()`, access keys → static `Credentials` from a JSON keychain secret. `classify_aws_error` lives in `dynamo/client.rs:261`. The frontend auth UI is likewise copy-pasted across the three connection forms.

The requester wants each operator to log into RDS Postgres with their own IAM-mapped role (`ops_<name>`) using their AWS identity (typically SSO), with `sslmode=verify-full`.

RDS IAM auth facts that shape the design: the token is a SigV4 presigned `rds-db:connect` URL (valid ≤ 900 s) sent as the password; it is only checked at authentication time, so open sessions survive expiry; it is bound to `host:port`, the DB user and the region; RDS requires TLS for IAM logins.

## Goals / Non-Goals

**Goals:**
- Postgres connections can authenticate with RDS IAM tokens using an AWS profile (incl. SSO / assume-role) or access keys.
- Every new physical connection gets a fresh token; long-lived pools keep working past 15 minutes.
- `verify-full` works against RDS (direct instances, Aurora, and RDS Proxy).
- One shared AWS credential helper and one shared frontend auth component, adopted by the three existing AWS engines with no behavior change.
- Zero migration: existing Postgres connections are untouched.

**Non-Goals:**
- MySQL / Aurora MySQL IAM auth. (Future path: sqlx `MySqlConnectOptions::enable_cleartext_plugin(true)` + `ssl_ca_from_pem` + a refresh task calling `Pool::set_connect_options` every ~10 min, since sqlx has no per-connection password callback; the MySQL cancel path in `mysql/cancel.rs` also opens its own connection.)
- MSSQL / Azure AD auth.
- SSH tunnels (none exist; tracked as `add-ssh-tunnel` in the roadmap).
- Shareable connection templates across teammates.
- Deriving the DB username automatically from the caller identity.
- Opening the tunnel itself (SSM / SSH port forwarding): Argus only supports connecting through one the user already opened (see D10).

## Decisions

### D1. `auth` as an optional tagged enum on `PostgresParams`

```rust
#[derive(Serialize, Deserialize, Default)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum PgAuth {
    #[default]
    Password,
    AwsIam { aws_auth: AwsAuthMethod, #[serde(default)] profile: Option<String>, region: String },
}
// PostgresParams: #[serde(default)] pub auth: PgAuth
```

- `#[serde(default)]` keeps old `params_json` loading as `Password` — consistent with how `read_only` was added; `params_json` has no schema version and needs none.
- `auth` is always serialized. Older Argus builds ignore the unknown field because `PostgresParams` does not use `deny_unknown_fields` (checked), so downgrade keeps password connections working; IAM connections on an old build fall back to password auth and fail cleanly with 28P01.
- `AwsAuthMethod` is the shared enum from `platform/aws` (D4), serialized `"profile" | "access_keys"` like `DynamoAuth`.
- Alternative considered: a separate `kind: "postgres-rds"` connection kind — rejected; it would duplicate every Postgres feature (grid, editor, schema, context sync) for a difference that is purely in authentication.

### D2. Token signing with `aws-sdk-rds::auth_token::AuthTokenGenerator`

```rust
let cfg = auth_token::Config::builder()
    .hostname(host).port(port as u64).username(user).region(Region::new(region))
    .expires_in(900).build()?;
let token = AuthTokenGenerator::new(cfg).auth_token(&sdk_config).await?;
```

- Maintained by AWS, correct canonicalization, ~10 lines of glue. Credentials come from the `SdkConfig` built by the shared helper, so SSO / role chaining "just works" and the SDK's credentials cache refreshes underlying credentials.
- Hide it behind a small trait so the pool can be unit-tested without AWS:

```rust
#[async_trait] pub trait TokenSigner: Send + Sync { async fn sign(&self) -> AppResult<String>; }
pub struct RdsTokenSigner { sdk_config: SdkConfig, host: String, port: u16, user: String, region: String }
```

- Alternative: hand-rolled presign with `aws-sigv4` (already in the lockfile transitively). Smaller compile footprint, but we own canonicalization correctness. **Fallback** if task 1.1's measured clean-build delta of `aws-sdk-rds` is unacceptable (> ~60 s or > ~15 % on a clean `cargo build`); the `TokenSigner` trait makes the swap local.
- No token cache: signing is local CPU work (no network) once credentials are resolved; at most 4 connections per pool. Caching would add expiry bookkeeping for no gain.

### D3. Per-connection token via `deadpool_postgres::Manager::from_connect`

deadpool-postgres 0.14 exposes `trait Connect { fn connect(&self, pg_config: &PgConfig) -> BoxFuture<Result<(Client, JoinHandle<()>), Error>> }` and `Manager::from_connect(pg_config, impl Connect + 'static, ManagerConfig)`. It is invoked for every new physical connection.

```rust
struct IamConnect { signer: Arc<dyn TokenSigner>, tls: MakeRustlsConnect }
impl Connect for IamConnect {
    fn connect(&self, cfg: &PgConfig) -> BoxFuture<...> {
        let mut cfg = cfg.clone();
        // sign → cfg.password(token) → cfg.connect(tls) → spawn connection task → (client, handle)
    }
}
```

- Must mirror what deadpool's default `ConfigConnectImpl` does (spawn the connection future with `tokio::spawn`, return its `JoinHandle`) — read the 0.14.1 source for `ConfigConnectImpl` when implementing.
- The `Connect` error type is `tokio_postgres::Error`, which has no public constructor and cannot carry an AWS error. Two-part approach:
  1. **Sign once eagerly in `PgPoolRegistry::connect()` and `run_test()`** before touching the pool / socket, so the common case (SSO expired when the user clicks Connect/Test) returns a proper `AppError::Aws`.
  2. For signing failures **inside** `IamConnect` (pool growth mid-session), store the `AppError` in a shared slot `Arc<StdMutex<Option<AppError>>>` owned by `IamConnect` and also held on `ActivePool`, and fail the attempt with a placeholder `tokio_postgres::Error` obtained without I/O from a deliberately invalid parse (e.g. `"port=not-a-number".parse::<tokio_postgres::Config>().unwrap_err()`). The placeholder never reaches the user: `PgPoolRegistry::acquire` (`pool.rs:155`, the single choke point for `pool.get()`) checks (and clears) the slot when `pool.get()` fails and returns the stored `AppError::Aws` instead.
  Acceptance criterion (task 4.6): a mid-session signing failure yields `AppError::Aws` with the `aws sso login` hint at the query call site, not a generic pool error.
- Password mode keeps `Manager::from_config` — no behavior change.
- Alternative: rebuild the pool every ~10 min — rejected; drops live sessions, breaks open transactions / in-progress edits.
- Alternative: deadpool `pre_create` hook — rejected; it does not receive the `PgConfig`.

### D4. Shared `platform/aws` module

New `src-tauri/src/platform/aws/mod.rs` (+ `credentials.rs`, `errors.rs`):

```rust
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum AwsAuthMethod { AccessKeys, Profile }
pub struct AwsAuthInput<'a> { pub method: AwsAuthMethod, pub profile: Option<&'a str>, pub region: &'a str }
pub async fn build_sdk_config(input: AwsAuthInput<'_>, secret: Option<&str>) -> AppResult<SdkConfig>;
pub fn credentials_error_to_app_error(err: &CredentialsError, profile: Option<&str>) -> AppError;
```

- Body is the existing Athena `build_sdk_config` (`athena/client.rs:64-127`) generalized; error strings kept verbatim (existing tests assert them).
- `DynamoAuth` / `AthenaAuth` / `CloudwatchAuth` become `pub type X = AwsAuthMethod;` aliases (or are replaced) — wire format identical (`snake_case`). Dynamo keeps its `endpoint_url` override in its own client builder after calling the shared helper.
- `classify_aws_error` moves to `platform/aws/errors.rs`; `dynamo/client.rs` re-exports it so other call sites compile unchanged.
- Region list (`AWS_REGIONS`, `is_known_region` in `dynamo/params.rs:13-48`) moves to `platform/aws/regions.rs` with re-export.
- Alternative: keep duplication and add a fourth copy for Postgres — rejected (the user explicitly asked to consolidate).

### D5. Embedded RDS CA bundle

- Asset `src-tauri/assets/rds-global-bundle.pem`, downloaded from `https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem`, with a sibling `README.md` recording source URL, download date and SHA-256, and how to refresh.
- `tls.rs`: `static RDS_BUNDLE: &[u8] = include_bytes!("../../../assets/rds-global-bundle.pem");` parsed with `rustls-pemfile` (or `rustls_pki_types::pem::PemObject` — whichever is already available with rustls-pki-types 1.x) and added to the `RootCertStore` together with `webpki_roots` for **all** `verify-ca` / `verify-full` connections (not only IAM). Rationale: password users on RDS also benefit; adding extra trusted roots only widens trust to Amazon RDS CAs.
- Parse once (`OnceLock<Arc<ClientConfig>>` per verify mode) to avoid re-parsing ~100 certs per connection.
- Alternative: user-supplied `sslrootcert` path — deferred (non-goal); embedding covers the requested use case with zero configuration.

### D6. Store the TLS config on `ActivePool`

Replace `ActivePool.sslmode: SslMode` with `tls: Option<Arc<rustls::ClientConfig>>`, and `sslmode_for()` with `tls_for()`. `fire_cancel(cancel_token, tls)` in `schema_commands.rs:59` / `data.rs:835` uses it directly. All call sites (`schema_commands.rs:190,298,461,643,852`, `data.rs:898,1046`, `edit.rs:334,449`, `columns.rs:87`) switch mechanically. Guarantees cancel uses the same trust store as the pool. Cancel requests carry the backend key, not the password, so no token is needed.

### D7. Validation rules

`PostgresParams::validate()` adds, for `AwsIam`: `sslmode == VerifyFull` else `Validation("IAM authentication requires sslmode verify-full")`; `is_known_region(region)`; `profile` non-empty when `aws_auth == Profile`. A **warning** (not an error) is logged / surfaced in the form when the host does not end in `.rds.amazonaws.com` (custom CNAMEs break both token binding and `verify-full`; RDS Proxy endpoints end in `.proxy-….rds.amazonaws.com` and pass). Pre-existing gap, out of scope: `validate_postgres_kind` (`pool.rs:322-328`) is never called by `connections.create` / `update`, so validation actually runs at test/connect time and in the form. This change does not fix that; it is recorded as a follow-up.

### D8. Error mapping

- Credential resolution / signing failure → `AppError::Aws` via `platform/aws::credentials_error_to_app_error`, message includes `aws sso login --profile <p>` for expired SSO.
- Server 28P01 / 28000 in IAM mode → keep `AppError::Postgres { code }`, append hint: `IAM auth failed: ensure the role has "GRANT rds_iam TO <user>", your IAM principal allows rds-db:connect on arn:aws:rds-db:<region>:<account>:dbuser:<resource-id>/<user>, and host is the RDS endpoint.` Implemented in a helper `iam::decorate_auth_error(err, &params)` applied in `run_test` and `PgPoolRegistry::connect`.
- Token never appears in errors: `tokio_postgres` does not echo passwords; do not `Debug`-print `PgConfig` (its `Debug` redacts password — verify) and never log the token.

### D9. Frontend

- New `src/platform/aws/AwsAuthFields.tsx` (+ `regions.ts` moved from `modules/dynamo/regions`, re-exported from the old path) rendering: method radios, access-key fields (id, secret, session token), profile select with SSO badge (uses existing `dynamo_list_aws_profiles` command). Controlled props: `{ value: { method, profile, accessKeyId, secretAccessKey, sessionToken }, onChange, profiles, profilesLoading, disabled? }`. Styles: move the relevant rules from `modules/dynamo/ConnectionForm.module.css` into `AwsAuthFields.module.css`; follow `DESIGN.md`.
- Dynamo / Athena / CloudWatch forms swap their inline markup for the component; their existing tests (e.g. `modules/dynamo/ConnectionForm.test.tsx`) must stay green unchanged.
- Postgres `ConnectionForm.tsx`: `FormState` gains `authMethod: "password" | "aws_iam"` + AWS fields + `region`. Segmented control "Password | AWS IAM" above the password row. In IAM mode: hide password (`:414-443`), render `<AwsAuthFields>` + region select, force `sslmode = "verify-full"` and disable the SSL select (`:445-458`), username helper text "Your IAM-enabled database role (e.g. ops_yourname)". Region auto-fill: regex `/\.([a-z]{2}(?:-gov)?-[a-z]+-\d)\.rds\.amazonaws\.com$/` on host change when region empty. `toParams` (`:104-115`) emits `auth`. `persist` (`:240-270`): IAM+profile → in edit mode send `secret: null` (delete stale password; tri-state `Some(None)` in `ConnectionUpdate`), create mode omit; IAM+access_keys → JSON secret like Dynamo (`dynamo/ConnectionForm.tsx:289-298`). `handleTest` sends the same secret.
- URL view: `postgres_parse_url` unchanged; parsing a URL resets auth to `password`.

## Risks / Trade-offs

- [`aws-sdk-rds` compile time / binary size] → measure in task 1.1; swap to `aws-sigv4` behind `TokenSigner` if too costly.
- [`tokio_postgres::Error` cannot carry AWS errors from inside `Connect`] → eager signing in `connect()` covers the common case; side-channel slot for mid-session failures (D3). Acceptance test required.
- [Embedded RDS bundle goes stale when AWS adds CAs] → provenance README + refresh instructions; current roots are valid until 2061+; a future `sslrootcert` option is the escape hatch.
- [Trusting RDS roots for every verify-full connection widens trust] → limited to Amazon RDS CAs, which only issue RDS endpoint certs; acceptable.
- [Custom CNAME hosts] → token bound to the connected host and cert SAN mismatch; form warning + README note.
- [SSO expiry mid-session] → existing sessions keep working; new physical connections fail with actionable hint; user runs `aws sso login` and retries (credentials provider re-reads cache).
- [Shared helper refactor regresses Dynamo/Athena/CloudWatch] → refactor first, as a separate phase, with the existing test suites as the gate; error strings kept verbatim.
- [Clock skew] → SigV4 tokens fail if the local clock is skewed > 5 min; mention in README troubleshooting.

## Migration Plan

- No data migration. New field is optional with a default.
- Rollout order follows tasks: shared AWS helper refactor (no behavior change) → params → TLS → signer + pool → commands → frontend → docs.
- Rollback: reverting the change leaves IAM connections stored with an `auth` field that older builds ignore; they would attempt password auth and fail with a clear 28P01, no corruption.

### D10. Configurability (added before implementation)

The feature is made general rather than tailored to one RDS setup:

1. **Custom CA (`ssl_root_cert`)** — optional `ssl_root_cert: Option<String>` on `PostgresParams` (all auth modes), a path to a PEM file. Its certificates are added to the trust store *in addition to* Mozilla roots + the embedded RDS bundle for `verify-ca` / `verify-full`. Read at connect/test time (not at save), so a missing/invalid file is `AppError::Validation("cannot read ssl_root_cert '<path>': …")`. Because the trust store now depends on params, the verified `ClientConfig` is built per pool (cheap) — the `OnceLock` cache only covers the default store (no custom CA).
2. **Signing endpoint override** — `PgAuth::AwsIam` gains `#[serde(default)] signing_host: Option<String>` and `signing_port: Option<u16>`. The token is signed for `signing_host.unwrap_or(host):signing_port.unwrap_or(port)`; the TCP connection still goes to `host:port`. This supports SSM / SSH port-forwarding (`host = localhost`) and CNAMEs. Region auto-detect (`region_from_rds_host`) looks at `signing_host` first, then `host`.
3. **SSL floor for IAM is `require`, default `verify-full`** — IAM validation rejects `disable` / `prefer` only. The form defaults IAM to `verify-full` but keeps the select enabled (options `disable`/`prefer` hidden in IAM mode).
4. **`verify-ca` gets libpq semantics** — chain is verified against the trust store but the hostname is not (custom `ServerCertVerifier` wrapping `WebPkiServerVerifier` that ignores `CertificateError::NotValidForName` / `NotValidForNameContext` only). This is what makes `host = localhost` through a tunnel work securely. `verify-full` keeps hostname verification. This loosens today's `verify-ca` (which verified hostname too) to match libpq/psql; documented in README.

## Open Questions

- **Username derivation**: should the form suggest `ops_<something>` from STS `GetCallerIdentity` (SSO `RoleSessionName` / email)? Needs the team's naming convention. Out of v1; username stays manual.
- **RDS Proxy vs direct**: which endpoints will the requesting team use? Both are supported by design (ACM certs via webpki roots, RDS certs via bundle) but only the direct path is validated in the manual QA task unless a proxy is available.
- **Build-cost threshold** for `aws-sdk-rds` vs `aws-sigv4` (task 1.1) — proposed: accept if clean-build delta < 60 s.

- **Measured (task 1.1, 2026-12-01, macOS dev profile)**: warm `cargo build` baseline 5m26s (everything else); adding `aws-sdk-rds` 1.132.0 added 3m44s wall (about 196 s net of the 28 s argus recompile and download). That exceeds the 180 s acceptance limit, so **D2 fallback was taken**: `RdsTokenSigner` uses `aws-sigv4` (+ `aws-credential-types`) directly, replicating `aws_sdk_rds::auth_token` (presigned `GET https://host:port/?Action=connect&DBUser=<user>`, service `rds-db`, query-param signature, 900 s). The implementation is checked against the aws-sdk-rds test vector. `aws-sdk-rds` is not a dependency.

- **Implementation notes (backend)**: (1) `RdsTokenSigner` uses `aws-sigv4` and is verified against the `aws-sdk-rds` test vector. (2) `verify-ca` and `verify-full` have separate cached default `ClientConfig`s (`OnceLock` each). (3) `PoolError::Backend` now keeps the SQLSTATE in `AppError::Postgres.code` (needed so `decorate_auth_error` sees 28P01); message text is unchanged. (4) Added `PostgresParams::detected_region()` (signing_host first, then host) as the backend mirror of the frontend region helper. (5) `cargo clippy --all-targets -D warnings` already fails on the base commit with the local toolchain (rust 1.95, 111 errors in untouched files); no new findings come from changed files.
