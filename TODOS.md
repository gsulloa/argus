# TODOS

## ai-setup-readiness

### Stale `argus.ai.panelOpen` is global across tabs/connections
**Priority:** P2
The AI chat panel open/closed state persists to a single global localStorage key
(`argus.ai.panelOpen`) read/written by every `QueryTab`. Opening the panel in one
tab makes newly opened query tabs auto-open it too, and each tab's persistence
effect races to write the key. With the `aiConfigured` gate removed, this now also
fires for connections that aren't ready (showing the setup checklist unprompted).
Consider scoping the key per connection/tab.
Noticed on branch `gsulloa/explore-issue-71` (pre-landing review).

### ChatSession torn down on transient readiness flips
**Priority:** P2
`ChatPanel`'s session effect depends on `[open, ready, connectionId]`. A transient
readiness downgrade (e.g. an event-bus re-check briefly going `unknown`/`missing`)
closes the live `ChatSession` and mints a new one mid-conversation, discarding
turns. The `useAiReadiness` stale-result guard (added this branch) reduces the race
window but does not prevent a genuine downgrade from tearing down an active stream.
Consider not tearing down an active streaming session on readiness downgrade.
Noticed on branch `gsulloa/explore-issue-71` (pre-landing review).

### Confirm readiness dot color against DESIGN.md
**Priority:** P2
The SQL editor toolbar readiness dot uses `--warning` (amber) for the "setup
needed" state (`QueryTab.module.css` `.aiDotSetup`). DESIGN.md mandates a single
violet accent with restrained color. Confirm a persistent amber status dot on the
primary toolbar is allowed; if not, switch to the violet accent or a muted/neutral
dot for the unmet state.
Noticed on branch `gsulloa/explore-issue-71` (pre-landing review).

## dynamo

### Flaky concurrency-cap test in CacheProvider
**Priority:** P2
`src/modules/dynamo/tables/CacheProvider.test.tsx` →
"dispatches at most 8 concurrent describe calls when 20 are queued" fails
intermittently (~1 in 3 runs) with `expected "vi.fn()" to be called at least
once`. Timing-dependent assertion on concurrency dispatch; pre-existing, unrelated
to AI/welcome work. Make the test deterministic (await scheduling instead of
relying on microtask timing).
Noticed on branch `gsulloa/explore-issue-71` (full test run during /ship).

## add-postgres-ssm-tunnel

### SSM tunnel with password auth only accepts a named profile
**Priority:** P3
With password authentication the tunnel requires an AWS profile; access keys are
only inherited from IAM auth. Supporting tunnel access keys with password auth
needs a second keychain entry per connection (the password already uses the
connection's secret slot). Deferred in `add-postgres-ssm-tunnel`.

### SSM tunnel for MySQL and MSSQL
**Priority:** P3
`platform/aws/ssm_tunnel.rs` is engine-agnostic. MySQL and MSSQL connections
could reuse it the same way Postgres does (route the TCP address to
`127.0.0.1:<port>`, keep the real host for TLS). Out of scope for the Postgres
change.

### Pools of connections deleted while connecting (other engines)
**Priority:** P3
The UI only disconnects before deleting when a connection is already active.
Postgres now drops a pool whose row was deleted while `connect` was in flight
(`PgPoolRegistry::discard_if_deleted`); MySQL, MSSQL, DynamoDB, Athena and
CloudWatch still keep such a pool until the workspace closes. Apply the same
check after their connect commands.

### Tunnel status in the sidebar
**Priority:** P3
A dropped tunnel only surfaces on the next query that needs a new connection.
Show tunnel state (open / reconnecting / failed) on the connection row.

## Completed

## add-postgres-rds-iam-auth

### `validate_postgres_kind` is never called before persistence
**Priority:** P2
`validate_postgres_kind` in `packages/app/src-tauri/src/modules/postgres/pool.rs`
exists but is not invoked before a Postgres connection is persisted, so invalid
params (e.g. an IAM connection missing region/username) can be saved and only fail
at connect time. Pre-existing gap, deliberately not fixed in the IAM auth change.
Call it from the create/update connection commands.
Noticed while implementing `add-postgres-rds-iam-auth`.
