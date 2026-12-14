## ADDED Requirements

### Requirement: Opening an SSM port-forwarding tunnel

The platform SHALL open an AWS Systems Manager port-forwarding tunnel from a spec `{ target, remote_host, remote_port, aws: { auth method, profile?, region } }` by: resolving the target (a literal instance or managed-node id, or the value of the SSM parameter named after an `ssm:` prefix, read with `GetParameter` on every open); reserving a free ephemeral TCP port on `127.0.0.1`; calling SSM `StartSession` with document `AWS-StartPortForwardingSessionToRemoteHost` and parameters `host = remote_host`, `portNumber = remote_port`, `localPortNumber = <reserved port>`, signed with credentials from the shared `aws-credentials` helper; and launching `session-manager-plugin` as a direct child process. The tunnel MUST be reported open only once the local port accepts connections. The AWS CLI MUST NOT be required.

#### Scenario: Tunnel opens on an ephemeral port

- **WHEN** a tunnel is opened for target `i-0123456789abcdef0`, remote `db.internal.example:5432`
- **THEN** `StartSession` is called for that target with `host = db.internal.example`, `portNumber = 5432` and a free local port, and the tunnel reports that local port once it accepts TCP connections

#### Scenario: Target read from an SSM parameter

- **WHEN** a tunnel is opened with target `ssm:/network/bastion-instance-id` and that parameter holds `i-0fedcba9876543210`
- **THEN** `GetParameter` is called for `/network/bastion-instance-id` and `StartSession` targets `i-0fedcba9876543210`

#### Scenario: Parameter re-read on every open

- **WHEN** the parameter's value changes between two opens of the same tunnel
- **THEN** the second open targets the new value

### Requirement: Session token handed to the plugin privately

The platform SHALL pass the `StartSession` response to `session-manager-plugin` using the same argument contract as the AWS CLI (`<response> <region> StartSession <profile> <request JSON> <endpoint>`). When the plugin version is `1.2.497.0` or later, the response MUST be passed in the environment variable `AWS_SSM_START_SESSION_RESPONSE` (argv carries only the variable name), so the session token is not visible in the process list. In access-keys mode the keys MUST be passed only in the child's environment. Session tokens, access keys and IAM tokens MUST NOT appear in logs, activity-log events or error messages.

#### Scenario: Modern plugin receives the response via environment

- **WHEN** the installed plugin reports version `1.2.896.0`
- **THEN** argv[1] is `AWS_SSM_START_SESSION_RESPONSE` and the JSON response is only in that environment variable

#### Scenario: Old plugin falls back to argv

- **WHEN** the installed plugin reports version `1.2.398.0`
- **THEN** the response JSON is passed as argv[1] and a warning recommending a plugin upgrade is logged

### Requirement: Tunnel reopened after it drops

When the plugin process of an open tunnel exits, the tunnel SHALL be marked closed, and the next request for its local port SHALL open a new session (re-resolving the target, on a new local port). Reopening MUST be on demand only — an unused tunnel is not reopened proactively. After a failed open, requests within the next 5 seconds MUST return the same error without calling `StartSession` again.

#### Scenario: Reopen on demand

- **WHEN** the plugin process of an open tunnel exits and a caller then asks the tunnel for its port
- **THEN** a new session is started and the caller receives the new local port

#### Scenario: Backoff after a failure

- **WHEN** opening fails with `TargetNotConnected` and a second caller asks for the port 2 seconds later
- **THEN** the second caller receives the same error and `StartSession` is not called again

### Requirement: Tunnel closing and orphan cleanup

Closing a tunnel SHALL stop its plugin process and call SSM `TerminateSession` (best effort, bounded to 3 seconds). If the plugin fails to start after `StartSession` succeeded, or does not become ready, the session MUST also be terminated. The platform MUST close every tunnel it opened when the application exits. Each running plugin MUST be recorded under the application data directory, and on startup the platform MUST stop every recorded plugin process that is still running — verifying the process command line contains `session-manager-plugin` so a recycled pid is never killed — and remove the records.

#### Scenario: Close stops the process and the session

- **WHEN** an open tunnel is closed
- **THEN** its plugin process has exited and `TerminateSession` was called with its session id

#### Scenario: Orphan from a crashed run is stopped on startup

- **WHEN** Argus starts and finds a record for a pid that is a running `session-manager-plugin`
- **THEN** that process is stopped and the record is removed

#### Scenario: Recycled pid is left alone

- **WHEN** Argus starts and finds a record whose pid now belongs to a process that is not `session-manager-plugin`
- **THEN** the process is not signalled and the record is removed

### Requirement: Actionable tunnel errors

Tunnel failures SHALL be returned as `AppError::Aws` (or `AppError::Validation` for malformed input) with a message that states the cause and the fix:

- plugin not found — code `SessionManagerPluginNotFound`, with install instructions and the locations searched (the search MUST include well-known install directories in addition to `PATH`, because desktop apps on macOS do not inherit the shell `PATH`);
- expired SSO session or missing profile — the `aws sso login --profile <profile>` hint from the shared credential helper, also for `ExpiredTokenException` / `UnrecognizedClientException`;
- `ParameterNotFound` — naming the parameter and region;
- parameter value that is not an instance or managed-node id — `AppError::Validation` naming the parameter;
- `TargetNotConnected` — the target is stopped or its SSM agent is offline;
- invalid target — code `InvalidTarget`;
- `AccessDeniedException` — naming the missing action (`ssm:GetParameter`, or `ssm:StartSession` on the target and the `AWS-StartPortForwardingSessionToRemoteHost` document);
- plugin exited before the port was ready — code `TunnelClosed`, including the plugin's last output lines;
- port not ready within 30 seconds — code `TunnelTimeout`, retryable, naming the target and including the plugin's last output lines.

#### Scenario: Plugin missing

- **WHEN** a tunnel is opened and no `session-manager-plugin` executable exists in `PATH` or the well-known install directories
- **THEN** the error has code `SessionManagerPluginNotFound` and its message explains how to install the plugin

#### Scenario: Expired SSO session

- **WHEN** a tunnel is opened with profile `dev` whose SSO session expired
- **THEN** the error message contains `aws sso login --profile dev`

#### Scenario: Offline target

- **WHEN** `StartSession` fails with `TargetNotConnected`
- **THEN** the error has code `TargetNotConnected` and says the target is stopped or its SSM agent is offline

#### Scenario: Missing permission

- **WHEN** `StartSession` fails with `AccessDeniedException`
- **THEN** the error has code `AccessDenied` and names `ssm:StartSession`

#### Scenario: Timeout opening

- **WHEN** the plugin keeps running but the local port does not accept connections within 30 seconds
- **THEN** the error has code `TunnelTimeout`, the plugin process is stopped, and the session is terminated
