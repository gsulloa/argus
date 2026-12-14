Paths are relative to `packages/app/` unless they start with `openspec/` or name a repo-root file. Read `design.md` (D1–D11) before each phase.

## 1. Params (backend)

- [x] 1.1 `src-tauri/src/modules/postgres/params.rs`: add `PgTunnel` (D1) and `#[serde(default, skip_serializing_if = "Option::is_none")] pub tunnel: Option<PgTunnel>` on `PostgresParams`. Add `PostgresParams::tunnel_aws() -> AppResult<Option<TunnelAws>>` resolving the effective method / profile / region (tunnel values, else IAM values; IAM + access keys → access keys).
- [x] 1.2 Extend `validate()` with the tunnel rules from D1 (target format, remote host/port, known effective region, profile required with password auth). Messages name the field.
- [x] 1.3 Tests: missing `tunnel` → `None`; round-trip; target validation (`i-…`, `mi-…`, `ssm:/x` ok; `bastion`, `ssm:`, empty rejected); password auth without profile rejected; IAM inheritance of profile / region; IAM access keys inheritance; existing params tests untouched.
- [x] 1.4 Confirm `postgres_parse_url` yields `tunnel: None` (one assertion in an existing URL test).

## 2. SSM API client (backend)

- [x] 2.1 New `src-tauri/src/platform/aws/ssm.rs` (register in `platform/aws/mod.rs`): `#[async_trait] trait SsmApi { get_parameter(name) -> String; start_session(target, host, port, local_port) -> StartSessionOutput; terminate_session(id) }` and `HttpSsmApi` built from an `SdkConfig` + region + profile, using `aws-sigv4` header signing and `reqwest` (D3). `StartSessionOutput` holds `session_id`, `token_value`, `stream_url` and does not derive `Debug`.
- [x] 2.2 Error classification `fn classify_ssm_error(status, body, ctx) -> AppError` per the table in D9; credential-provider failures via `credentials_error_to_app_error`.
- [x] 2.3 Tests: request building (URL per region incl. `cn-*`, `X-Amz-Target`, content type, JSON body for each op, `Authorization` header present); error fixtures for `ParameterNotFound`, `TargetNotConnected`, `InvalidTarget`, `AccessDeniedException`, `ExpiredTokenException`, unknown `__type`; parameter value validation (`i-…` / `mi-…`).

## 3. Tunnel, launcher and supervisor (backend)

- [x] 3.1 New `src-tauri/src/platform/aws/ssm_tunnel.rs`: plugin discovery (`PATH` + well-known dirs, injectable for tests), version parsing / comparison against `1.2.497.0`, argv / env construction (D2).
- [x] 3.2 `TunnelLauncher` trait + `PluginLauncher` (tokio `Command`, `stdin(null)`, piped output into a 20-line ring buffer, `kill_on_drop(true)`, `CREATE_NO_WINDOW` on Windows).
- [x] 3.3 `SsmTunnel` with `ensure_open()` / `close()` per D5 + D7: port reservation, readiness (stdout marker or TCP probe, 100 ms poll, 30 s timeout), early-exit detection, one retry on port-in-use, `TerminateSession` on every failure path, watcher task marking the tunnel closed, 5 s failure backoff.
- [x] 3.4 `SsmTunnelSupervisor` (managed Tauri state): tracks live tunnels, `shutdown_all()` with a 3 s cap, pid records under `<app data>/ssm-tunnels/`, `sweep_orphans()` with command-line verification (D8).
- [x] 3.5 Tests with a fake `SsmApi` and a fake launcher: open success returns the port; target from parameter; parameter re-read on reopen; early exit → `TunnelClosed` with output and `TerminateSession` called; hang → `TunnelTimeout` (use a short timeout in tests); reopen after exit gives a new port; backoff returns the cached error without a second `StartSession`; `close()` kills and terminates. Unit tests for discovery, version gate and argv/env (token only in env for new plugins). Unix-only test: `sweep_orphans()` leaves a non-plugin process alone and removes its record.

## 4. Pool and commands (backend)

- [x] 4.1 `modules/postgres/iam.rs`: generalize `IamConnect` into `PgConnect` (D6): optional signer, optional tunnel, rustls or `NoTls`; rename `IamErrorSlot` → `ConnectErrorSlot`; rebuild the per-connection `PgConfig` from params (D4) with `hostaddr = 127.0.0.1` and the tunnel port when tunneled. Keep existing IAM tests green; add tests: tunnel error goes to the slot; tunneled config has `host` = params host, `hostaddr` = 127.0.0.1, single port = local port.
- [x] 4.2 `pool.rs`: `build_pg_config_for(params, password, endpoint)`; `build_pool` uses `PgConnect` whenever there is a signer or a tunnel; `ActivePool.tunnel: Option<Arc<SsmTunnel>>`; `connect()` opens the tunnel eagerly, closes it on any failure; `disconnect` / `disconnect_all` close tunnels.
- [x] 4.3 `commands.rs`: `run_test` opens a temporary tunnel and always closes it (guard, also on timeout); timeouts become `TUNNEL_OPEN_TIMEOUT + POSTGRES_TIMEOUT` when a tunnel is configured (test and connect).
- [x] 4.4 `lib.rs`: manage `SsmTunnelSupervisor`; call `sweep_orphans()` in `setup`; on `RunEvent::Exit` close every tunnel (3 s cap). Check `platform/open_connections.rs::disconnect_all_connections` goes through `PgPoolRegistry::disconnect_all`.
- [x] 4.5 Gated live test (`live-pg-tests` feature, ignored by default) with `ARGUS_PG_SSM_HOST`, `_PORT`, `_DB`, `_USER`, `_REGION`, `_PROFILE`, `_TARGET`: IAM + `verify-full` through the tunnel, `SELECT current_user`; documented in the test's doc comment.
- [x] 4.6 Gate: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` (no new findings in changed files), `cargo test`.

## 5. Frontend

- [x] 5.1 `src/modules/postgres/types.ts`: `PgTunnel` type and `tunnel?: PgTunnel` on `PostgresParams`.
- [x] 5.2 `src/modules/postgres/ConnectionForm.tsx`: Tunnel section per D10 (state, init from params in edit mode, validation, `toParams`); host helper text and signing-host warning suppression when tunneled. Read `DESIGN.md` first; reuse existing segmented control / advanced patterns; no new tokens.
- [x] 5.3 `src/modules/postgres/ConnectionForm.test.tsx`: tunnel by instance id and by parameter (payload shape), inherited profile/region omitted from payload, password auth without profile blocked, `None` leaves payload without `tunnel`, existing tests unchanged.
- [x] 5.4 Gate: `pnpm typecheck`, `pnpm lint`, `pnpm test:run`.

## 6. Docs

- [x] 6.1 `README.md`: "AWS SSM tunnel" subsection under Postgres — when to use it, plugin install, form fields, IAM policy example (`ssm:StartSession` on the instance and on `arn:aws:ssm:<region>::document/AWS-StartPortForwardingSessionToRemoteHost`, `ssm:TerminateSession`, `ssm:GetParameter` on the parameter), how TLS/IAM use the real endpoint, reconnection behavior, troubleshooting (each error from D9), and why Argus uses the plugin directly (short version of D2).
- [x] 6.2 `CLAUDE.md` Postgres bullet: mention the optional SSM tunnel (`platform/aws/ssm_tunnel`, plugin child process, `hostaddr` semantics).
- [x] 6.3 `TODOS.md`: follow-ups — access keys for the tunnel with password auth (second keychain entry), MySQL / MSSQL adoption, tunnel status in the sidebar.

## 7. Verification

- [x] 7.1 Full suite from repo root: `pnpm rust:fmt:check`, clippy, `cargo test`, `pnpm typecheck`, `pnpm lint`, `pnpm test:run`.
- [x] 7.2 Manual QA (`pnpm tauri:dev`) against a real private RDS behind an SSM bastion, read-only: Test, Save & Connect, browse schema and run a `SELECT`; cancel a `pg_sleep`; kill the plugin process by hand and run another query (reopens); disconnect and quit (no `session-manager-plugin` left, checked with `ps`); target from a parameter; plugin temporarily removed from search paths (error); expired SSO (error).
- [x] 7.3 `openspec validate add-postgres-ssm-tunnel --strict` passes.

Note on 7.2: done in `tauri dev` against a private RDS instance behind an SSM-managed instance, read-only, target from a parameter. Test, Save & Connect, schema browsing, `SELECT`, cancelling `pg_sleep`, reopen after killing the plugin by hand (the query succeeded on the first try, about 5 s slower), Disconnect, Cmd+Q with an open tunnel and `kill -9` of the app followed by the startup sweep all behaved as specified. Not exercised: plugin missing and expired SSO (covered by unit tests). QA found two pre-existing races that the tunnel made costly, fixed in this change: a double click on Save & Connect created a duplicate connection, and a connection deleted while connecting kept its pool (and tunnel) alive.
