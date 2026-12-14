# Argus

A desktop tool for inspecting and editing data across multiple sources. Built on Tauri 2 (Rust backend + React frontend).

## Supported Sources

- **PostgreSQL** — Full feature set: connection management, schema browser, virtualized data grid with inline editing, SQL editor, table structure viewer.
- **MySQL / MariaDB** — MySQL ≥ 5.7, MariaDB ≥ 10.5. Supports schema browsing, virtualized data grid with inline editing, SQL editor with multi-statement runs, table structure viewer.
- **Microsoft SQL Server** — SQL Server 2017+, Azure SQL Database, Azure SQL Managed Instance. Supports schema browsing, virtualized data grid with inline editing, SQL editor with `GO` batch support, table structure viewer. SQL Authentication only in v1.
- **DynamoDB** — Table browsing and item scanning.
- **Amazon CloudWatch Logs** — Connection management (region, AWS auth via profile or access keys); log-group → log-stream browser (paginated groups, lazy streams newest-first); raw event tail viewer (`GetLogEvents` with older/newer paging); Logs Insights editor (`.cwlogs` queries, toolbar log-group multi-select + time-range picker, async `StartQuery` → poll → fetch lifecycle, dynamic columns, records/bytes-scanned cost display, and CSV/JSONL/XLSX export); context-folder schema sync of log groups via `CloudwatchIntrospector`. No inline-editing data grid — logs are immutable. AWS credentials stored in the OS keychain like DynamoDB.
- **Amazon Athena** — Serverless SQL over S3. Connection management (region, workgroup, S3 output location, AWS auth via profile or access keys); Glue-backed schema browser (databases → tables/views → columns); SQL editor running queries through the async Athena lifecycle (`StartQueryExecution` → poll → paginated fetch) with cancellation, multi-statement runs, bytes-scanned (cost) display, and CSV/JSONL/XLSX export; context-folder schema sync via Glue introspection; and context-folder-grounded AI SQL generation. No inline-editing data grid — clicking a table opens a `SELECT … LIMIT 100` preview. Default `AwsDataCatalog` catalog only in v1. AWS credentials stored in the OS keychain like DynamoDB.

## Result row limit

Every SQL/query editor caps how many rows it materialises for one statement. Two things
control that cap:

- **An explicit limit in the statement wins.** `SELECT … LIMIT 30000` returns 30,000 rows.
  Recognised per dialect: `LIMIT n` / `FETCH FIRST|NEXT n ROWS ONLY` (Postgres), `LIMIT n` and
  `LIMIT offset, n` (MySQL), `TOP (n)` and `OFFSET … FETCH NEXT n ROWS ONLY` (SQL Server),
  `LIMIT n` (Athena). Detection is conservative on purpose — a limit inside a subquery, a
  string literal, a comment, or written as a placeholder (`LIMIT $1`) never raises the cap, so
  an unbounded query is never mistaken for a bounded one. DynamoDB PartiQL has no `LIMIT`
  clause and so has no per-statement override.
- **The `Limit` control in the editor toolbar** governs everything else — queries with no limit
  of their own. Presets are 1k / 10k / 50k / 100k plus a custom value; it persists globally as
  the `sql.rowCap` setting and defaults to 10,000.

A non-configurable ceiling of **1,000,000 rows** backstops both, so a runaway `LIMIT 999999999`
cannot exhaust memory. Whenever a result is cut short, a banner above the grid names the exact
limit that applied and says whether raising the setting would help. Two engines have lower
ceilings of their own: CloudWatch Logs Insights returns at most 10,000 records per query (an AWS
limit), and the banner says so.

## Context folders

Each connection can optionally link to a **context folder** on disk — a
structured directory of documentation and prefab queries that lives in the
service's git repo and can be shared across related connections (e.g. prod +
staging of the same service).

**One folder per project.** The recommended model is one shared root per
project, not one folder per connection. A project is simply the set of
connections that point at the same canonical root — a Postgres connection, a
DynamoDB connection, and an Athena connection for the same service all point at
`~/code/billing-service/argus-context/`; each engine's docs live in its own
subtree under that root (`postgres/`, `dynamo/`, `athena/`). When you link a
new connection to a context folder, Argus offers existing known folders first so
the natural path is to reuse an existing root rather than create a new one. The
folder is independent of connection groups — a connection keeps its context
folder regardless of which group it belongs to.

Layout (engine-segregated under a neutral root):

```
~/code/billing-service/argus-context/
├── context.yaml         # required: schema_version, name
├── README.md            # free-form prose for humans + AI
├── postgres/
│   ├── public/
│   │   └── users.md     # frontmatter + body, one per documented relation
│   └── queries/
│       ├── top-customers.sql
│       └── top-customers.meta.yaml
├── dynamo/
│   └── tables/
│       └── AppTable/
│           ├── table.md         # physical-table doc (kind: dynamo_table)
│           └── models/
│               ├── Order.md    # entity doc (kind: dynamo_model)
│               └── User.md
├── cloudwatch/groups/...
└── ai/{overview.md,glossary.md}
```

Object docs split frontmatter into two blocks: a `system:` block regenerated
by **Sync schema** (live introspection) and a `human:` block plus Markdown
body that the tool never touches. Sharing a folder across connections costs
one filesystem watcher (path-keyed registry); edits in your editor refresh
the UI within ~250 ms. Postgres, MySQL, MSSQL, DynamoDB, Athena, and CloudWatch ship with full sync support.
CloudWatch log groups sync to `cloudwatch/groups/<name>.md`, with `/` in group names folded to `__` in the filename (e.g. `/aws/lambda/fn` → `__aws__lambda__fn.md`).

### Query authoring

Prefab queries can now be created, renamed, and deleted from within Argus —
you no longer need to write the files by hand.

**Where to create a query:** use **Save query** in the SQL editor toolbar, or
the **+** button in the **Saved Queries** panel. Both write the new query into
the connection's linked context folder at `<root>/<engine>/queries/`. If the
connection has no linked folder, the action first guides you to link or create
one.

**File format.** Each query is stored as a pair of sibling files under
`<root>/<engine>/queries/`:

| File | Purpose |
|------|---------|
| `<slug>.<ext>` | Query body (`sql` for Postgres/MySQL/MSSQL/Athena; `partiql` for DynamoDB; `cwlogs` for CloudWatch) |
| `<slug>.meta.yaml` | Metadata: `name`, `description`, `params`, `tags` |

The slug is derived from the query name by keeping `[A-Za-z0-9_-]`, collapsing
other character runs to `-`, and trimming leading/trailing `-`.

**Shared across workspaces.** Because the files live on disk inside your
project repo, any other Argus connection linked to the same context folder sees
the query immediately — no sync step needed.

**Rename and delete** are available from the **Saved Queries** panel context
menu. Renaming a query renames both sibling files atomically. Deleting removes
both files from disk.

**Legacy local saved queries** (queries saved before context folders existed, or
when no folder was linked) remain visible in the Saved Queries panel and fully
editable. New saves always go to the context folder.

### DynamoDB model docs (Single-Table Design)

For Single-Table Design tables, you can add **model docs** that describe the
logical entities stored in the table and how to query them. Model docs live at
`dynamo/tables/<table>/models/<Model>.md`, alongside (not replacing) the
physical-table doc at `dynamo/tables/<table>/table.md`.

Model docs can be created and edited two ways: **in-app** — open a Single-Table
Design table in the data-view, switch the query builder to **By model**, and use
the **＋ New** / **Edit** affordance next to the entity selector (on a table with
no models yet, a **Define a model** button bootstraps the first one). The editor
lets you name the entity, add/remove/reorder access patterns (index dropdown
sourced from the live table, `pk`/`sk` template inputs), edit a Markdown body,
and shows a compiled-key preview plus inline validation against the live table
schema before it writes — or **by hand**, editing the Markdown directly. Saving
from the editor preserves any hand-written `human:` block and Markdown body
byte-for-byte; if the connection has no linked context folder, the editor first
guides you to link or create one. When the table is offline, the editor falls
back to template-syntax checks only and warns that schema checks were skipped.

A model doc's `system:` block must contain:

| Field | Required | Description |
|-------|----------|-------------|
| `kind` | yes | `dynamo_model` |
| `name` | yes | Entity name (e.g. `Order`) |
| `access_patterns` | yes (non-empty) | List of access patterns — see below |

`physical_table` is **not** authored in frontmatter; Argus derives it from the
parent directory name (the `<table>` path segment) so it can never drift from
the file's location.

Each access pattern:

| Field | Required | Description |
|-------|----------|-------------|
| `index` | yes | `"table"` for the primary key, or the GSI/LSI name |
| `pk` | yes | Partition-key value template |
| `sk` | no | Sort-key value template |
| `name` | no | Human label shown in the UI (recommended when two patterns share an index) |

**Template syntax:** literal text with zero or more `${ident}` placeholders,
where `ident` matches `[A-Za-z_][A-Za-z0-9_]*`. A `$` not followed by `{`
is literal. An unterminated `${` is malformed and surfaces a load warning.

**How filtering works:** selecting an entity and access pattern in the
data-view exposes one input per distinct `${param}` across the pattern's `pk`
and `sk` templates. Filling all inputs produces an equality query. Leaving a
**trailing** parameter empty produces a `begins_with` prefix scan on string
(`S`) keys. Leaving the sort-key empty altogether (or supplying no `sk`) runs
a partition-only query. Numeric (`N`) keys do not support prefix matching;
a partially-filled numeric template is an error. Tables with no model docs
show only the raw query builder, unchanged.

A worked example lives in
`docs/context-folder-example/dynamo/tables/events/models/`.

### DynamoDB logical-name matching (CDK / per-environment tables)

By default Argus matches a DynamoDB context doc to a live table by **exact table
name**. That breaks when a tool like the AWS CDK gives the same logical table an
environment-specific stack prefix and a random per-deploy suffix
(`MyApp-dev-EventsTable-1A2B3C…`, `MyApp-prod-EventsTable-3M4N…`): one shared
context folder can't match across environments, and every deploy's new suffix
makes schema-sync create a brand-new file.

To fix this, a DynamoDB connection can carry an optional **table-name
normalization rule** that folds a live physical name to a stable **logical
name** before any context lookup. Configure it in the connection form under
**Table name matching** (collapsed by default; empty = today's exact match).
Two mutually-exclusive forms:

- **Simple** — a literal `prefix` to strip plus a regex `suffix_pattern` to strip
  from the end. For the CDK example: prefix `MyApp-prod-`, suffix pattern
  `-[A-Z0-9]+$` folds `MyApp-prod-EventsTable-3M4N…` → `EventsTable`.
- **Advanced** — a single `regex` containing a named capture group `logical`,
  e.g. `^MyApp-prod-(?<logical>.+?)-[A-Z0-9]+$`.

The rule lives **on the connection**, not in the shared folder, because the
prefix is environment-specific — so the same folder
(`dynamo/tables/EventsTable/`, its `table.md` and `models/`, etc.) is reused by `dev`,
`staging`, and `prod` connections, each with its own prefix. A malformed regex
(or an advanced rule missing the `logical` group) is rejected when you test/save
the connection. A rule that doesn't match a given name degrades to exact match,
so a misconfiguration never hides every doc.

Normalization applies to every Dynamo context touch-point: the `📄` documented
badge in the schema tree, model listing (**By model** filtering), and
schema-sync (which writes `dynamo/tables/<logical>/table.md`, so a re-deploy with a new
suffix updates the same file instead of creating a duplicate). Legacy flat
`dynamo/tables/<logical>.md` files are still read and are automatically migrated
into the folder layout on the next sync. If two live tables
fold to the same logical name during one sync, the first wins and the rest are
skipped (surfaced in the sync report) rather than aborting the sync.

**Migration note:** enabling a rule does not rename files already on disk.
Folders synced before configuring a rule keep their old suffix-named files
(`MyApp-prod-EventsTable-XXXX.md`); remove those by hand after the first
logical-name re-sync.

A minimal example folder lives in `docs/context-folder-example/`.

## Amazon CloudWatch Logs setup

### IAM permissions

The IAM identity used to connect (either a named profile or static access keys) must have the following minimum permissions. Logs Insights queries are billed by bytes scanned; the time range and selected log groups set in the toolbar before each run directly bound that cost.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "CloudWatchLogsBrowseAndTail",
      "Effect": "Allow",
      "Action": [
        "logs:DescribeLogGroups",
        "logs:DescribeLogStreams",
        "logs:GetLogEvents"
      ],
      "Resource": "*"
    },
    {
      "Sid": "CloudWatchLogsInsights",
      "Effect": "Allow",
      "Action": [
        "logs:StartQuery",
        "logs:GetQueryResults",
        "logs:StopQuery"
      ],
      "Resource": "*"
    },
    {
      "Sid": "StsIdentityCheck",
      "Effect": "Allow",
      "Action": [
        "sts:GetCallerIdentity"
      ],
      "Resource": "*"
    }
  ]
}
```

If an `access denied` error appears on test connection, the most common cause is a missing `logs:DescribeLogGroups` or `sts:GetCallerIdentity` permission.

## Amazon Athena setup

### IAM permissions

The IAM identity used to connect (either a named profile or static access keys) must have the following minimum permissions. The S3 actions are needed on both the query-result output bucket and any data buckets Athena reads.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "AthenaQueryExecution",
      "Effect": "Allow",
      "Action": [
        "athena:StartQueryExecution",
        "athena:GetQueryExecution",
        "athena:StopQueryExecution",
        "athena:GetQueryResults",
        "athena:GetWorkGroup"
      ],
      "Resource": "*"
    },
    {
      "Sid": "AthenaNamedQueries",
      "Effect": "Allow",
      "Action": [
        "athena:ListWorkGroups",
        "athena:ListNamedQueries",
        "athena:BatchGetNamedQuery",
        "athena:GetNamedQuery",
        "athena:CreateNamedQuery",
        "athena:UpdateNamedQuery",
        "athena:DeleteNamedQuery"
      ],
      "Resource": "*"
    },
    {
      "Sid": "GlueSchemaRead",
      "Effect": "Allow",
      "Action": [
        "glue:GetDatabases",
        "glue:GetTables",
        "glue:GetTable"
      ],
      "Resource": "*"
    },
    {
      "Sid": "S3QueryOutputAndData",
      "Effect": "Allow",
      "Action": [
        "s3:GetObject",
        "s3:PutObject",
        "s3:ListBucket"
      ],
      "Resource": [
        "arn:aws:s3:::your-query-results-bucket",
        "arn:aws:s3:::your-query-results-bucket/*",
        "arn:aws:s3:::your-data-bucket",
        "arn:aws:s3:::your-data-bucket/*"
      ]
    }
  ]
}
```

Replace `your-query-results-bucket` with the bucket backing the workgroup's S3 output location, and `your-data-bucket` with every bucket that holds the underlying table data. If an `access denied` error appears on test connection, the most common cause is a missing `athena:GetWorkGroup` or `s3:ListBucket` permission.

The `AthenaNamedQueries` statement powers the **Named Queries** sidebar branch: the read verbs (`ListWorkGroups`, `ListNamedQueries`, `BatchGetNamedQuery`, `GetNamedQuery`) list and open saved queries, while the write verbs (`CreateNamedQuery`, `UpdateNamedQuery`, `DeleteNamedQuery`) back the save / update / delete actions. The write verbs are only exercised by those actions — read-only connections never invoke them, and a missing write permission surfaces as an inline AWS error at the point of action rather than being detected up front.

## AWS IAM authentication (RDS / Aurora PostgreSQL)

PostgreSQL connections can authenticate with a short-lived AWS IAM token instead of a stored password. Use it when your RDS instance, Aurora cluster or RDS Proxy has IAM database authentication enabled and you already sign in to AWS with SSO or access keys. Argus signs a fresh token (valid 15 minutes) every time the pool opens a new connection, so long sessions keep working without any password on disk.

### Argus setup

In the Postgres connection form set **Authentication** to **AWS IAM**, then fill in:

- **AWS auth** — a named profile (SSO profiles work) or access keys. Credentials are resolved through the same shared helper as DynamoDB, Athena and CloudWatch (`platform/aws`); access keys live in the OS keychain.
- **Region** — auto-detected from RDS endpoint hostnames (`*.<region>.rds.amazonaws.com`); set it manually for custom hostnames.
- **Username** — your database role (for example `ops_alice`), not the IAM user.
- **Host / Port** — the RDS, Aurora or RDS Proxy endpoint.
- **SSL mode** — defaults to `verify-full`. IAM authentication requires TLS, so `disable` and `prefer` are rejected.

The RDS CA bundle is embedded in the app (`packages/app/src-tauri/assets/rds-global-bundle.pem`, see the `README.md` next to it for the source, hash and refresh steps: re-download, update the hash and certificate count, run `cargo test`). Mozilla roots are trusted too, so RDS Proxy (ACM certificates) works.

### Server prerequisites

1. Enable **IAM database authentication** on the instance or cluster (RDS console, Modify, Database authentication).
2. Create a database role and grant it `rds_iam`, plus whatever schema grants it needs:

   ```sql
   CREATE ROLE ops_alice LOGIN;
   GRANT rds_iam TO ops_alice;
   GRANT USAGE ON SCHEMA public TO ops_alice;
   GRANT SELECT ON ALL TABLES IN SCHEMA public TO ops_alice;
   ```

3. Allow the IAM identity to connect as that role:

   ```json
   {
     "Version": "2012-10-17",
     "Statement": [
       {
         "Effect": "Allow",
         "Action": "rds-db:connect",
         "Resource": "arn:aws:rds-db:<region>:<account>:dbuser:<dbi-resource-id>/ops_alice"
       }
     ]
   }
   ```

   `<dbi-resource-id>` is the instance's `DbiResourceId` (`db-ABCDEFGHIJKLMNOPQRSTUVWXYZ`), not its name. For Aurora use the cluster's resource id (`cluster-...`). Find it in the RDS console under Configuration, or with `aws rds describe-db-instances --query 'DBInstances[].[DBInstanceIdentifier,DbiResourceId]'` (clusters: `describe-db-clusters`, field `DbClusterResourceId`).

With an SSO profile, sign in first: `aws sso login --profile <profile>`.

### Connecting through a tunnel or CNAME

IAM tokens are signed for a specific host and port. When the address Argus connects to differs from the RDS endpoint (SSM or SSH port forwarding, a CNAME), set **Signing host** and, if it differs, **Signing port** under the IAM options. The token is signed for `signing_host:signing_port` while the TCP connection still goes to **Host** / **Port**. Region auto-detection looks at the signing host first.

Example with SSM port forwarding:

```sh
aws ssm start-session --target i-0123456789abcdef0 \
  --document-name AWS-StartPortForwardingSessionToRemoteHost \
  --parameters '{"host":["mydb.abc123.us-east-1.rds.amazonaws.com"],"portNumber":["5432"],"localPortNumber":["5433"]}'
```

Then in Argus: Host `localhost`, Port `5433`, SSL mode `verify-ca`, Signing host `mydb.abc123.us-east-1.rds.amazonaws.com`, Signing port `5432`.

To let Argus open and manage the SSM tunnel itself, use the connection's **Tunnel** option instead; see [AWS SSM tunnel](#aws-ssm-tunnel-postgresql). No signing-host override is needed then.

### Custom CA and `verify-ca` semantics

The optional **CA certificate (PEM path)** field (`ssl_root_cert`, available for every auth mode) is a path to a PEM file whose certificates are trusted in addition to the Mozilla roots and the embedded RDS bundle. The file is read when you test or connect; a missing or invalid file is reported as a validation error.

`verify-ca` follows libpq / `psql` semantics: the certificate chain is verified against the trust store but the hostname is not checked, which is what makes `host = localhost` through a tunnel work. `verify-full` also verifies the hostname. This loosens the previous `verify-ca` behaviour for all Postgres connections (it used to check the hostname as well).

### Troubleshooting

- **`aws sso login` hint / token provider error** — the SSO session expired. Run `aws sso login --profile <profile>` and retry.
- **`28P01` (password authentication failed)** — the token was rejected: the database role lacks `GRANT rds_iam`, the IAM policy does not cover that `dbuser` ARN, IAM auth is not enabled on the instance, or the signing host/region does not match the server. Argus appends an IAM hint to this error.
- **Custom CNAME** — without a signing host override the token is signed for the CNAME and the server rejects it. Set **Signing host** to the real RDS endpoint.
- **Clock skew** — a system clock more than about 5 minutes off makes AWS reject the signature. Resync the clock.
- **Password login stops working** — a role granted `rds_iam` can no longer log in with a password; use IAM auth or a separate role.

## AWS SSM tunnel (PostgreSQL)

A Postgres connection can open its own AWS Systems Manager port-forwarding tunnel to a database that is only reachable from inside a VPC (an RDS instance, an Aurora cluster or RDS Proxy behind a bastion or any SSM-managed instance). No SSH keys, no open inbound ports, and no `aws ssm start-session` running in another terminal.

### Prerequisites

- The **AWS Session Manager plugin** (`session-manager-plugin`). macOS: `brew install --cask session-manager-plugin`; other platforms: see the [AWS install guide](https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html). Argus looks in `PATH` and the usual install directories (`/opt/homebrew/bin`, `/usr/local/bin`, `/usr/local/sessionmanagerplugin/bin`, `/usr/bin`, `C:\Program Files\Amazon\SessionManagerPlugin\bin`). The AWS CLI itself is not required.
- An instance registered with SSM (SSM Agent running, instance profile with `AmazonSSMManagedInstanceCore`) that can reach the database on its port.
- An IAM identity allowed to start the port-forwarding session:

  ```json
  {
    "Version": "2012-10-17",
    "Statement": [
      {
        "Effect": "Allow",
        "Action": "ssm:StartSession",
        "Resource": [
          "arn:aws:ec2:<region>:<account>:instance/<instance-id>",
          "arn:aws:ssm:<region>::document/AWS-StartPortForwardingSessionToRemoteHost"
        ]
      },
      {
        "Effect": "Allow",
        "Action": "ssm:TerminateSession",
        "Resource": "arn:aws:ssm:*:*:session/${aws:userid}-*"
      },
      {
        "Effect": "Allow",
        "Action": "ssm:GetParameter",
        "Resource": "arn:aws:ssm:<region>:<account>:parameter/network/bastion-instance-id"
      }
    ]
  }
  ```

  `ssm:GetParameter` is only needed when the target is read from a parameter.

### Argus setup

In the Postgres connection form, under **Tunnel**, choose **AWS SSM**:

- **Target** — an instance id (`i-0123456789abcdef0`, or `mi-…` for hybrid nodes), or the name of an SSM parameter that holds it (`/network/bastion-instance-id`). A parameter is read every time the tunnel opens, so replacing the bastion only needs the parameter updated. Stored as `ssm:<name>` in the connection params.
- **Tunnel profile / Tunnel region** — with AWS IAM authentication they default to the IAM profile and region (access keys are inherited too). With password authentication pick a named profile (SSO profiles work) and a region.
- **Remote endpoint** (optional) — the host and port the target forwards to. They default to **Host** / **Port**.

Keep **Host** set to the real database endpoint (for example `mydb.abc123.us-east-1.rds.amazonaws.com`). Argus connects TCP to the tunnel on `127.0.0.1:<ephemeral port>` but still uses **Host** as the TLS server name and as the IAM signing host, so `verify-full` and IAM tokens work without a signing-host override (libpq's `hostaddr` behaviour).

### Lifecycle

- The tunnel opens on **Test** and **Connect**, on a free ephemeral local port bound to `127.0.0.1` only. **Test** closes it when done.
- It lives as long as the connection: **Disconnect** and quitting Argus kill the plugin process and terminate the SSM session.
- If the tunnel drops (idle timeout, network change, bastion restart), the next query that needs a new database connection reopens it on a fresh port. After a failed reopen Argus waits 5 seconds before trying again, and reports the last error in the meantime.
- Argus records the pid of every plugin it starts. If Argus crashes, the next launch kills leftover plugins (only processes that are still `session-manager-plugin`).
- Opening a tunnel adds up to 30 seconds to the connect timeout.

### Why Argus runs the plugin directly

SSM port forwarding speaks a proprietary WebSocket protocol (framing, acknowledgements, sequence numbers, multiplexed streams) that AWS only implements in `session-manager-plugin`. Argus calls `ssm:StartSession` itself (SigV4-signed, with the credentials it already resolves for the connection) and hands the session to the plugin, exactly like `aws ssm start-session` does. That avoids depending on the AWS CLI and keeps credential handling in Argus, without reimplementing and maintaining an undocumented protocol. The trade-off is one external binary to install.

### Troubleshooting

- **`SessionManagerPluginNotFound`** — install the Session Manager plugin (see above), then retry. On macOS, apps launched from Finder do not see your shell `PATH`; the standard install directories are searched anyway.
- **`ExpiredToken` / "aws sso login"** — the SSO session expired. Run `aws sso login --profile <profile>` and retry.
- **`AccessDenied`** — the identity lacks `ssm:StartSession` on the instance or the `AWS-StartPortForwardingSessionToRemoteHost` document, or `ssm:GetParameter` on the parameter. The error names the missing action.
- **`ParameterNotFound`** — the parameter does not exist in the tunnel region. A parameter whose value is not an instance id is reported as a validation error.
- **`TargetNotConnected` / `InvalidTarget`** — the instance is stopped, not registered with SSM, or in another region/account.
- **`TunnelTimeout`** — the plugin did not start listening within 30 seconds. Check network access to the SSM endpoints.
- **`TunnelClosed`** — the plugin exited; the error includes its last output lines. A tunnel that opens but then fails the Postgres connection usually means the instance cannot reach the remote host/port (security group).

## AI providers

Four providers are supported. CLI providers (Claude Code, Codex) are spawned as local processes and can read context-folder content from disk. API providers (Anthropic, OpenAI) receive a serialised context payload over HTTP.

| Provider | Kind | Install |
|----------|------|---------|
| Claude Code | CLI | [anthropic.com/claude-code](https://www.anthropic.com/claude-code) |
| OpenAI Codex CLI | CLI | [github.com/openai/codex](https://github.com/openai/codex) |
| Anthropic API | API | No install — API key required |
| OpenAI API | API | No install — API key required |

**API keys** are stored in the OS keychain under service `argus`, accounts `ai:anthropic` and `ai:openai`. Keys are set (or cleared) via the **AI: Configure providers** command-palette entry — never stored on disk in plaintext.

**Configure providers:** open the command palette (⌘K / Ctrl+K), search for `AI: Configure providers`. The settings modal lists all four providers with live validation status, model dropdowns, and API key fields for the API providers. CLI providers show an install hint when the binary is not found on `PATH`.

**✨ Generate button:** is always present in the Postgres SQL editor toolbar. A small status dot on the button reflects readiness — green when AI is ready, amber when setup is still required. Clicking it always opens a docked chat panel on the right side of the SQL editor.

Chatting requires **both** prerequisites: a configured AI provider **and** a linked context folder. Until both are met, the panel opens in a setup mode showing a two-item checklist (AI provider, context folder), each with a direct call-to-action — *Configure providers* opens the AI settings modal, *Link context folder* opens the connection form. The chat input is hidden until both are satisfied; there is no longer a degraded "no context folder" chat mode (CLI/API providers are never invoked with an empty or temp-directory payload). Once both are configured the panel transitions to chat automatically.

The panel supports multi-turn conversation; CLI providers (Claude Code, Codex) show their reasoning and tool calls as they work. Use **AI: Focus chat panel** from the command palette (⌘K / Ctrl+K) to open the panel from anywhere.

**Per-conversation provider selector:** the panel header shows the active provider and model as an interactive selector. A new chat starts on the resolved provider (per-connection override if set, otherwise the global default), but you can switch provider or model for just that conversation from the header menu. The choice is scoped to the current chat session — it never changes your global `default_provider` or the per-connection override, so other chats and the rest of the app are unaffected. Switching mid-conversation keeps the existing history and answers the next turn with the newly chosen provider. Only ready providers are selectable; providers that still need setup appear disabled with a hint and a *Configure providers…* shortcut. To make a preference stable, change it in the AI settings panel instead.

**Attach query results:** after running a query, the chat composer offers an "Attach result" chip that hands the executed result rows (first 100 rows / 50 KB, larger results marked truncated) to the next message as context — useful for drill-down follow-ups. Multiple results can be attached and removed individually; attachments live only in the current chat session and are never written to disk.

Current scope: the ✨ button is wired into the Postgres editor only. MySQL, MSSQL, DynamoDB, and CloudWatch editors follow in a subsequent change.

**DynamoDB AI model inspector:** CLI providers (Claude Code and Codex) can scan an application source repository and propose `dynamo_model` drafts automatically. This is separate from the context folder — it reads a `project_source_path` pointing to the root of your application repo (e.g. `~/code/my-service`). That path is **local, per-connection state** stored in the app database, never in the shared, committable `context.yaml` (an absolute machine-specific path does not belong in a file you commit). Set it via `context_set_project_source` (exposed in the UI as a field in the context-folder settings); the picker prompts for it on first inspect. Folders created by older builds that still carry a `project_source_path` in `context.yaml` are migrated automatically on first use — the value moves into local storage and the key is stripped from `context.yaml`. When triggered, the agent Reads/Globs/Greps the repo for DynamoDB entity definitions — classes with `PK()`/`SK()` key-composition methods, ElectroDB entity schemas, dynamodb-toolbox schemas — and returns a JSON block of model proposals. The proposals are streamed to the frontend on the `ai-inspect-delta:<session_id>` channel as `InspectDelta` events and displayed in the model editor for review before any save; nothing is written automatically. API providers (Anthropic API, OpenAI API) cannot use this feature because they have no filesystem access.

**Troubleshooting `claude`/`codex` not found:** macOS does not pass your shell `PATH` to apps launched from Finder, the Dock, or the auto-updater — only `/usr/bin:/bin:/usr/sbin:/sbin` is available. Argus automatically inherits the login-shell PATH at startup by running `$SHELL -l`, so any `export PATH=…` in your `~/.zprofile` or `~/.bash_profile` will be picked up. If your CLI is only exported from an interactive `.zshrc`, move the `export` to `.zprofile` (or create a symlink in `/usr/local/bin`). As a last resort, launch the app with the binary path set explicitly: `ARGUS_CLAUDE_BIN=/abs/path/to/claude open -a Argus` (likewise `ARGUS_CODEX_BIN` for Codex).

## Prerequisites

- **Node.js** 20+
- **pnpm** 10+
- **Rust** stable (install via [rustup](https://rustup.rs))
- **Platform tooling** for Tauri 2 — see the [Tauri prerequisites guide](https://v2.tauri.app/start/prerequisites/)
- **Linux only**: `libsecret` for OS keychain integration. On Debian/Ubuntu: `sudo apt install libsecret-1-dev`. Without it, secret storage fails at startup.

## Run

```sh
pnpm install
pnpm tauri:dev
```

## Build

```sh
pnpm tauri:build
```

The bundle lands under `src-tauri/target/release/bundle/`.

## Release pipeline

Builds are produced automatically by GitHub Actions on every merge to `master`,
signed and notarized for macOS, and distributed to the team via auto-updater. The
one-time setup (Apple Developer cert, AWS release hosting via `ArgusReleasesStack`,
updater keypair, GH Secrets) is documented in [docs/release-setup.md](docs/release-setup.md).

### Changelog

The single source of truth for release notes is `CHANGELOG.md` at the repo root,
following [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format with
[Semantic Versioning](https://semver.org/spec/v2.0.0/) headers
(`## [X.Y.Z] - YYYY-MM-DD`).

**Contributing**: changelog entries are auto-generated from Conventional-Commit PR titles at release time. Hand-write a bullet under `## [Unreleased]` only when you want better prose than the PR title; hand-written entries take precedence and are never duplicated by auto-generation.

**Release flow**: `scripts/release.sh` calls `bump-version.mjs`, which promotes
`## [Unreleased]` to a dated version section and inserts a fresh empty
`## [Unreleased]` above it — all within the single `chore: release vX.Y.Z`
commit. The GitHub Actions "Extract release notes" step reads the same file to
populate the GitHub Release body.

**In-app viewer**: the changelog is bundled at build time
(`packages/app/src/generated/changelog.md`, gitignored) and surfaced through the
command palette as **Help: Show changelog**. Users who have just auto-updated see
it automatically on first launch after an update.

## Traffic & download analytics

CloudFront standard access logs are written to a private S3 bucket provisioned by
`ArgusAnalyticsStack`. Logs are retained for 90 days and then automatically
expired by a lifecycle rule.

- **Landing visits** — `landing/` prefix, covering every page request to `argusdb.app`.
- **Installer downloads** — `releases/` prefix, covering every file GET from `releases.argusdb.app`.

A Glue database (`argus_analytics`) with two external tables (`landing_logs`,
`releases_logs`) and an Athena workgroup (`argus-analytics`) are provisioned in
the same region as the deploy. To query metrics, open Argus's Athena connection
pointed at **that same region** and select the `argus-analytics` workgroup —
the two named queries are ready to run:

- **visits-per-day** — successful HTML requests to the landing page, grouped by
  day with a distinct-IP approximation (bots filtered).
- **downloads-by-platform-version** — successful installer downloads (HTTP 200/206
  for `.dmg`, `.msi`, `.AppImage`), grouped by platform and semver string.

There is no client-side analytics script, cookie banner, or third-party tracker.

## Project layout

```
argus/
├── src/                    # React frontend
│   ├── app/                # top-level composition
│   ├── platform/           # shell, command palette, connection registry
│   ├── modules/            # data-source modules (empty in V1)
│   └── components/         # primitive UI atoms
└── src-tauri/              # Rust backend
    ├── src/
    │   ├── error.rs        # shared AppError enum
    │   └── platform/       # storage, secrets, connections
    └── migrations/         # SQLite migrations
```

## Data locations

- **SQLite database**: `<app_data_dir>/argus.db`
- **Secrets**: OS keychain under service `argus`, account `connection:<id>`
- **Logs (release)**: rotating files in `<app_log_dir>`

## Running live integration tests

Unit tests run without any live server:

```sh
cd src-tauri && cargo test --lib
```

Live integration tests require a reachable server and are opt-in via Cargo features:

```sh
# PostgreSQL live tests
PG_TEST_URL="postgresql://user:pass@localhost/testdb" cargo test --features live-pg-tests

# MySQL / MariaDB live tests
MYSQL_TEST_URL="mysql://user:pass@localhost/testdb" cargo test --features live-mysql-tests

# MS SQL Server live tests (Docker recommended: mcr.microsoft.com/mssql/server:2022-latest)
# Set MSSQL_TEST_TRUST_CERT=1 when using a self-signed certificate (e.g., local Docker image).
MSSQL_TEST_URL="mssql://sa:YourPassword@localhost:1433/master" \
  MSSQL_TEST_TRUST_CERT=1 \
  cargo test --features live-mssql-tests
```
