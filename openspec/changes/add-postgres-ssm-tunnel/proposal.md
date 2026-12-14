## Why

More and more RDS / Aurora databases are not publicly reachable: the only path in is an **AWS Systems Manager (SSM) port-forwarding session** through a bastion instance in the VPC (`AWS-StartPortForwardingSessionToRemoteHost`). Today an Argus user has to open that session by hand in a terminal (`aws ssm start-session …`), keep it alive, pick a free local port, and then point the connection at `localhost` with `signing_host` + `verify-ca` — the workaround recorded in the IAM change (D10). That is fragile (the session dies on idle timeout and Argus cannot reopen it), weakens TLS (`verify-ca` instead of `verify-full`), and leaves orphaned `session-manager-plugin` processes behind. Argus already resolves AWS credentials (incl. SSO) and signs IAM tokens, so it can own the tunnel end to end.

## What Changes

- **New optional `tunnel` on `PostgresParams`**: `{ kind: "aws_ssm", target, remote_host?, remote_port?, profile?, region? }`. `target` is an EC2 instance / managed node id (`i-…`, `mi-…`) or an SSM parameter reference (`ssm:/path/to/param`) whose value is the id, resolved every time the tunnel opens. `remote_host` / `remote_port` default to the connection's `host` / `port`. `profile` / `region` default to the IAM auth settings. Missing `tunnel` = direct connection (current behavior); no migration.
- **Argus opens the tunnel itself**: it calls SSM `StartSession` (SigV4 with the shared AWS credential helper) and spawns `session-manager-plugin` as a direct child process on a free ephemeral `127.0.0.1` port. No AWS CLI needed — only the Session Manager plugin.
- **`hostaddr` semantics**: through a tunnel, TCP goes to `127.0.0.1:<local port>` while `host` stays the real endpoint, so `verify-full` validates the certificate against the RDS endpoint and the IAM token is signed for it (tokio-postgres `Config::hostaddr`, same as libpq). `signing_host` is no longer needed for SSM.
- **Tunnel lifecycle**: one tunnel per active connection; lives while the pool lives; closed on disconnect, disconnect-all and app exit; plugin processes left behind by a crash are reaped on next start. **Reconnection**: if the session ends (idle timeout, network loss), the next physical connection reopens the tunnel transparently. Test connection opens a temporary tunnel and closes it.
- **Actionable errors**: plugin not installed (with install hint), expired SSO session (`aws sso login --profile …`), access denied to `ssm:StartSession` / `ssm:GetParameter`, invalid or offline target, SSM parameter not found, tunnel not ready within the timeout (with the plugin's last output).
- **Connection form**: new "Tunnel" section (None | AWS SSM) with target, optional remote host/port, profile and region (inheriting IAM settings).
- **Docs**: README section on SSM tunnels (prerequisites, IAM policy, troubleshooting) and the CLAUDE.md Postgres bullet.

## Capabilities

### New Capabilities
- `aws-ssm-tunnel`: opening, monitoring, reopening and closing an SSM port-forwarding tunnel owned by Argus — target resolution, `StartSession` + plugin process contract, local port allocation, readiness, lifecycle / orphan cleanup, and error classification. Engine-agnostic so MySQL / MSSQL can adopt it later.

### Modified Capabilities
- `postgres-connection`: params shape gains `tunnel`; test / connect / disconnect / disconnect-all open and close the tunnel; physical connections dial `127.0.0.1:<local port>` with the real endpoint as TLS / IAM host; connection form gains the Tunnel section.

## Impact

- **Backend (`packages/app/src-tauri/`)**: new `platform/aws/ssm.rs` (SigV4 JSON-1.1 client for `StartSession` / `TerminateSession` / `GetParameter` via `aws-sigv4` + `reqwest`, both already dependencies) and `platform/aws/ssm_tunnel.rs` (tunnel + registry); `modules/postgres/{params.rs,iam.rs,pool.rs,commands.rs}`; `lib.rs` (exit hook, startup orphan sweep). No new crates (`aws-sdk-ssm` avoided for the same compile-time reason as `aws-sdk-rds`).
- **Frontend (`packages/app/src/`)**: `modules/postgres/{types.ts,ConnectionForm.tsx,ConnectionForm.test.tsx}`.
- **No change** to persistence schema, keychain layout, IPC command names, MySQL / MSSQL / DynamoDB / Athena / CloudWatch behavior.
- **Runtime prerequisite (user side)**: `session-manager-plugin` installed; IAM permissions `ssm:StartSession` on the target and the `AWS-StartPortForwardingSessionToRemoteHost` document, `ssm:TerminateSession`, and `ssm:GetParameter` when a parameter reference is used.
- **Out of scope (v1)**: MySQL / MSSQL tunnels, SSH tunnels, sharing one tunnel between connections, AWS access keys for the tunnel when the connection uses password auth (tracked in `TODOS.md`).
