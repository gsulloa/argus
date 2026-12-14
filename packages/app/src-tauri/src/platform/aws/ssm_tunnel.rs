//! AWS Systems Manager port-forwarding tunnels owned by Argus.
//!
//! Engine-agnostic: an engine describes the tunnel with an [`SsmTunnelSpec`]
//! and asks [`SsmTunnel::ensure_open`] for a local port before opening each
//! physical connection.
//!
//! Argus calls SSM `StartSession` itself ([`crate::platform::aws::ssm`]) and
//! runs `session-manager-plugin` as a direct child process with the same
//! command-line contract the AWS CLI uses
//! (`awscli/customizations/sessionmanager.py`), so only the plugin has to be
//! installed. See the `add-postgres-ssm-tunnel` change, design D2.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::Credentials;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{oneshot, watch};

use crate::error::{AppError, AppResult};
use crate::platform::aws::credentials::{build_sdk_config, AwsAuthMethod};
use crate::platform::aws::errors::credentials_error_to_app_error;
use crate::platform::aws::ssm::{
    resolve_parameter_target, HttpSsmApi, SsmApi, StartSessionOutput, StartSessionRequest,
};

/// Prefix marking a target that is read from an SSM parameter.
pub const SSM_PARAMETER_PREFIX: &str = "ssm:";

/// Where the tunnel goes: a literal instance / managed-node id, or the name of
/// an SSM parameter holding that id (read every time the tunnel opens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsmTarget {
    Instance(String),
    Parameter(String),
}

impl SsmTarget {
    /// Parse `i-…` / `mi-…` or `ssm:<parameter name>`.
    pub fn parse(raw: &str) -> AppResult<Self> {
        let raw = raw.trim();
        if let Some(name) = raw.strip_prefix(SSM_PARAMETER_PREFIX) {
            let name = name.trim();
            if name.is_empty() {
                return Err(AppError::Validation(
                    "tunnel target 'ssm:' needs an SSM parameter name (e.g. ssm:/network/bastion-instance-id)"
                        .into(),
                ));
            }
            return Ok(SsmTarget::Parameter(name.to_string()));
        }
        if is_instance_id(raw) {
            return Ok(SsmTarget::Instance(raw.to_string()));
        }
        Err(AppError::Validation(format!(
            "tunnel target '{raw}' must be an instance id (i-… / mi-…) or ssm:<parameter name>"
        )))
    }
}

/// True for an EC2 instance id (`i-` + 8 or 17 hex) or a hybrid managed-node
/// id (`mi-` + 17 hex). Lengths are accepted in the 8–17 range.
pub fn is_instance_id(s: &str) -> bool {
    let hex = match s.strip_prefix("mi-").or_else(|| s.strip_prefix("i-")) {
        Some(h) => h,
        None => return false,
    };
    (8..=17).contains(&hex.len()) && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// Effective AWS settings used to open the tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelAws {
    pub method: AwsAuthMethod,
    pub profile: Option<String>,
    pub region: String,
}

/// What to open: target, remote endpoint and AWS settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsmTunnelSpec {
    pub target: SsmTarget,
    pub remote_host: String,
    pub remote_port: u16,
    pub aws: TunnelAws,
}

// ---------------------------------------------------------------------------
// Plugin discovery, version gate and invocation
// ---------------------------------------------------------------------------

/// Environment variable the plugin reads the `StartSession` response from.
pub const SESSION_RESPONSE_ENV: &str = "AWS_SSM_START_SESSION_RESPONSE";
/// First plugin version that accepts [`SESSION_RESPONSE_ENV`] (exclusive),
/// same threshold as the AWS CLI.
const LAST_PLUGIN_VERSION_WITHOUT_ENV_VAR: [u64; 4] = [1, 2, 497, 0];
/// Printed by the plugin once the local port listens.
const READY_MARKER: &str = "Waiting for connections";
/// Plugin output lines kept for error messages.
const OUTPUT_LINES: usize = 20;

#[cfg(windows)]
const PLUGIN_BINARY: &str = "session-manager-plugin.exe";
#[cfg(not(windows))]
const PLUGIN_BINARY: &str = "session-manager-plugin";

/// Directories searched after `PATH`: desktop apps on macOS do not inherit
/// the login shell's `PATH`, so Homebrew / installer locations are explicit.
pub fn default_plugin_dirs() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| "C:\\Program Files".into());
        vec![PathBuf::from(base).join("Amazon\\SessionManagerPlugin\\bin")]
    }
    #[cfg(not(windows))]
    {
        [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/usr/local/sessionmanagerplugin/bin",
            "/usr/bin",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    }
}

/// Where to look for `session-manager-plugin`.
#[derive(Debug, Clone)]
pub struct PluginSearch {
    pub path_env: Option<OsString>,
    pub extra_dirs: Vec<PathBuf>,
}

impl Default for PluginSearch {
    fn default() -> Self {
        Self {
            path_env: std::env::var_os("PATH"),
            extra_dirs: default_plugin_dirs(),
        }
    }
}

impl PluginSearch {
    fn dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .path_env
            .as_ref()
            .map(|p| std::env::split_paths(p).collect())
            .unwrap_or_default();
        for d in &self.extra_dirs {
            if !dirs.contains(d) {
                dirs.push(d.clone());
            }
        }
        dirs
    }

    /// First existing plugin executable, or the actionable not-found error.
    pub fn find(&self) -> AppResult<PathBuf> {
        let dirs = self.dirs();
        if let Some(found) = dirs
            .iter()
            .map(|d| d.join(PLUGIN_BINARY))
            .find(|p| p.is_file())
        {
            return Ok(found);
        }
        let searched: Vec<String> = self
            .extra_dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect();
        Err(AppError::aws(
            "SessionManagerPluginNotFound",
            format!(
                "The AWS Session Manager plugin (session-manager-plugin) is required for SSM tunnels but was not found in PATH or {}. Install it (macOS: brew install --cask session-manager-plugin) — see https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html",
                searched.join(", ")
            ),
            false,
        ))
    }
}

/// Parse `1.2.896.0` (whitespace tolerated) into four numbers.
pub fn parse_plugin_version(raw: &str) -> Option<[u64; 4]> {
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let parts: Vec<&str> = cleaned.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut out = [0u64; 4];
    for (i, p) in parts.iter().enumerate() {
        out[i] = p.parse().ok()?;
    }
    Some(out)
}

/// True when the plugin reads the response from [`SESSION_RESPONSE_ENV`].
/// Unknown / unparseable versions use the argv fallback, like the AWS CLI.
pub fn supports_env_response(version: Option<[u64; 4]>) -> bool {
    version.is_some_and(|v| v > LAST_PLUGIN_VERSION_WITHOUT_ENV_VAR)
}

/// What a launcher needs to start the plugin for one session.
pub struct LaunchContext<'a> {
    pub session: &'a StartSessionOutput,
    pub request: &'a StartSessionRequest,
    pub region: &'a str,
    pub endpoint: &'a str,
    /// Profile mode: passed to the plugin for its own SSM calls.
    pub profile: Option<&'a str>,
    /// Access-keys mode: passed to the plugin in its environment only.
    pub env_credentials: Option<&'a Credentials>,
}

/// Program, arguments and environment for one plugin run. Holds the session
/// token (in `env` or `args`): no `Debug`, never logged.
pub struct PluginInvocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<&'static str>,
}

const AWS_CREDENTIAL_ENV: [&str; 4] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
];

/// Build the plugin command line (`<response> <region> StartSession <profile>
/// <request JSON> <endpoint>`).
pub fn build_invocation(
    program: PathBuf,
    env_mode: bool,
    ctx: &LaunchContext<'_>,
) -> PluginInvocation {
    let mut env = Vec::new();
    let response = ctx.session.plugin_json();
    let first = if env_mode {
        env.push((SESSION_RESPONSE_ENV.to_string(), response));
        SESSION_RESPONSE_ENV.to_string()
    } else {
        response
    };
    // Never let ambient credentials override the ones this connection chose.
    let env_remove = AWS_CREDENTIAL_ENV.to_vec();
    if let Some(c) = ctx.env_credentials {
        env.push(("AWS_ACCESS_KEY_ID".into(), c.access_key_id().to_string()));
        env.push((
            "AWS_SECRET_ACCESS_KEY".into(),
            c.secret_access_key().to_string(),
        ));
        if let Some(t) = c.session_token() {
            env.push(("AWS_SESSION_TOKEN".into(), t.to_string()));
        }
    }
    PluginInvocation {
        program,
        args: vec![
            first,
            ctx.region.to_string(),
            "StartSession".to_string(),
            ctx.profile.unwrap_or("").to_string(),
            ctx.request.to_json().to_string(),
            ctx.endpoint.to_string(),
        ],
        env,
        env_remove,
    }
}

// ---------------------------------------------------------------------------
// Launcher abstraction
// ---------------------------------------------------------------------------

/// Last lines printed by the plugin, for error messages.
#[derive(Clone, Default)]
pub struct OutputLog(Arc<StdMutex<VecDeque<String>>>);

impl OutputLog {
    pub fn push(&self, line: impl Into<String>) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() == OUTPUT_LINES {
            g.pop_front();
        }
        g.push_back(line.into());
    }

    pub fn contains(&self, needle: &str) -> bool {
        let needle = needle.to_ascii_lowercase();
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().any(|l| l.to_ascii_lowercase().contains(&needle))
    }

    /// Last `n` non-empty lines joined with ` | `.
    pub fn tail(&self, n: usize) -> String {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let lines: Vec<&str> = g
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        lines[lines.len().saturating_sub(n)..].join(" | ")
    }
}

/// A running plugin process (or a test fake).
pub trait ProcessHandle: Send + 'static {
    fn pid(&self) -> Option<u32>;
    /// Non-blocking: has the process exited?
    fn try_exited(&mut self) -> bool;
    fn start_kill(&mut self);
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub struct LaunchedProcess {
    pub handle: Box<dyn ProcessHandle>,
    pub output: OutputLog,
}

#[async_trait]
pub trait TunnelLauncher: Send + Sync {
    async fn launch(&self, ctx: &LaunchContext<'_>) -> AppResult<LaunchedProcess>;
}

/// Runs the real `session-manager-plugin`.
#[derive(Default)]
pub struct PluginLauncher {
    pub search: PluginSearch,
}

struct ChildHandle(tokio::process::Child);

impl ProcessHandle for ChildHandle {
    fn pid(&self) -> Option<u32> {
        self.0.id()
    }
    fn try_exited(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }
    fn start_kill(&mut self) {
        let _ = self.0.start_kill();
    }
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.0.wait().await;
        })
    }
}

fn command(program: &Path) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

async fn plugin_version(program: &Path) -> Option<[u64; 4]> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        command(program)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    parse_plugin_version(&String::from_utf8_lossy(&out.stdout))
}

fn pipe_lines<R: AsyncRead + Unpin + Send + 'static>(reader: R, log: OutputLog) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            log.push(line);
        }
    });
}

#[async_trait]
impl TunnelLauncher for PluginLauncher {
    async fn launch(&self, ctx: &LaunchContext<'_>) -> AppResult<LaunchedProcess> {
        let program = self.search.find()?;
        let version = plugin_version(&program).await;
        let env_mode = supports_env_response(version);
        if !env_mode {
            tracing::warn!(
                target: "ssm_tunnel",
                ?version,
                "session-manager-plugin is older than 1.2.497.0 (or its version is unknown): the session token is passed on the command line; upgrade the plugin"
            );
        }
        let inv = build_invocation(program, env_mode, ctx);
        let mut cmd = command(&inv.program);
        cmd.args(&inv.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for k in &inv.env_remove {
            cmd.env_remove(k);
        }
        cmd.envs(inv.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut child = cmd.spawn().map_err(|e| {
            AppError::aws(
                "TunnelClosed",
                format!("could not start {}: {e}", inv.program.display()),
                false,
            )
        })?;
        let output = OutputLog::default();
        if let Some(out) = child.stdout.take() {
            pipe_lines(out, output.clone());
        }
        if let Some(err) = child.stderr.take() {
            pipe_lines(err, output.clone());
        }
        Ok(LaunchedProcess {
            handle: Box::new(ChildHandle(child)),
            output,
        })
    }
}

// ---------------------------------------------------------------------------
// Tunnel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct TunnelTimings {
    /// How long the local port may take to accept connections.
    pub open_timeout: Duration,
    pub poll_interval: Duration,
    /// After a failed open, callers get the same error for this long.
    pub failure_backoff: Duration,
    /// Cap for stopping the plugin and for `TerminateSession`.
    pub close_timeout: Duration,
}

/// Default time the local port may take to come up.
pub const TUNNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

impl Default for TunnelTimings {
    fn default() -> Self {
        Self {
            open_timeout: TUNNEL_OPEN_TIMEOUT,
            poll_interval: Duration::from_millis(100),
            failure_backoff: Duration::from_secs(5),
            close_timeout: Duration::from_secs(3),
        }
    }
}

struct OpenTunnel {
    local_port: u16,
    session_id: String,
    exited: Arc<AtomicBool>,
    /// Dropping or sending stops the plugin (the watcher task owns it).
    kill_tx: Option<oneshot::Sender<()>>,
    done_rx: watch::Receiver<bool>,
}

enum TunnelState {
    Idle,
    Open(OpenTunnel),
    Failed { at: Instant, error: AppError },
    ShutDown,
}

/// Recreate an error for the backoff window (`AppError` is not `Clone`).
fn replay(e: &AppError) -> AppError {
    match e {
        AppError::Aws(b) => AppError::Aws(b.clone()),
        AppError::Validation(m) => AppError::Validation(m.clone()),
        other => AppError::Internal(other.to_string()),
    }
}

/// Bind `127.0.0.1:0`, read the port the OS picked, release it.
fn reserve_local_port() -> AppResult<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| AppError::Internal(format!("could not reserve a local port: {e}")))?;
    l.local_addr()
        .map(|a| a.port())
        .map_err(|e| AppError::Internal(format!("could not reserve a local port: {e}")))
}

async fn port_accepts(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(500),
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// An SSM port-forwarding tunnel. Opens lazily, reopens after the plugin
/// exits, closes on [`SsmTunnel::close`] or when dropped.
pub struct SsmTunnel {
    spec: SsmTunnelSpec,
    api: Arc<dyn SsmApi>,
    launcher: Arc<dyn TunnelLauncher>,
    env_credentials: Option<Credentials>,
    timings: TunnelTimings,
    state: tokio::sync::Mutex<TunnelState>,
}

struct ReadyFailure {
    error: AppError,
    port_in_use: bool,
}

impl SsmTunnel {
    pub fn new(
        spec: SsmTunnelSpec,
        api: Arc<dyn SsmApi>,
        launcher: Arc<dyn TunnelLauncher>,
        env_credentials: Option<Credentials>,
        timings: TunnelTimings,
    ) -> Arc<Self> {
        let tunnel = Arc::new(Self {
            spec,
            api,
            launcher,
            env_credentials,
            timings,
            state: tokio::sync::Mutex::new(TunnelState::Idle),
        });
        supervisor().register(&tunnel);
        tunnel
    }

    pub fn spec(&self) -> &SsmTunnelSpec {
        &self.spec
    }

    /// Local port of the open tunnel, opening (or reopening) it if needed.
    pub async fn ensure_open(&self) -> AppResult<u16> {
        let mut state = self.state.lock().await;
        match &*state {
            TunnelState::Open(o) if !o.exited.load(Ordering::Acquire) => return Ok(o.local_port),
            TunnelState::Open(o) => {
                tracing::info!(
                    target: "ssm_tunnel",
                    session_id = %o.session_id,
                    "SSM tunnel closed by the remote side or the plugin exited; reopening"
                );
                let old = o.session_id.clone();
                let api = self.api.clone();
                let cap = self.timings.close_timeout;
                tokio::spawn(async move { terminate_best_effort(&*api, &old, cap).await });
            }
            TunnelState::Failed { at, error } if at.elapsed() < self.timings.failure_backoff => {
                return Err(replay(error));
            }
            TunnelState::ShutDown => {
                return Err(AppError::aws(
                    "TunnelClosed",
                    "the SSM tunnel for this connection was closed",
                    false,
                ))
            }
            _ => {}
        }
        match self.open_once().await {
            Ok(open) => {
                let port = open.local_port;
                *state = TunnelState::Open(open);
                Ok(port)
            }
            Err(e) => {
                *state = TunnelState::Failed {
                    at: Instant::now(),
                    error: replay(&e),
                };
                Err(e)
            }
        }
    }

    /// Stop the plugin and terminate the session. The tunnel cannot be
    /// reopened afterwards.
    pub async fn close(&self) {
        let previous = {
            let mut state = self.state.lock().await;
            std::mem::replace(&mut *state, TunnelState::ShutDown)
        };
        if let TunnelState::Open(mut open) = previous {
            if let Some(tx) = open.kill_tx.take() {
                let _ = tx.send(());
            }
            let _ = tokio::time::timeout(
                self.timings.close_timeout,
                open.done_rx.wait_for(|done| *done),
            )
            .await;
            terminate_best_effort(&*self.api, &open.session_id, self.timings.close_timeout).await;
        }
    }

    /// True while a plugin process is running for this tunnel.
    pub async fn is_open(&self) -> bool {
        matches!(&*self.state.lock().await, TunnelState::Open(o) if !o.exited.load(Ordering::Acquire))
    }

    async fn resolve_target(&self) -> AppResult<String> {
        match &self.spec.target {
            SsmTarget::Instance(id) => Ok(id.clone()),
            SsmTarget::Parameter(name) => resolve_parameter_target(&*self.api, name).await,
        }
    }

    async fn open_once(&self) -> AppResult<OpenTunnel> {
        let target = self.resolve_target().await?;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let local_port = reserve_local_port()?;
            let request = StartSessionRequest {
                target: target.clone(),
                remote_host: self.spec.remote_host.clone(),
                remote_port: self.spec.remote_port,
                local_port,
            };
            let session = self.api.start_session(&request).await?;
            let endpoint = self.api.endpoint();
            let ctx = LaunchContext {
                session: &session,
                request: &request,
                region: &self.spec.aws.region,
                endpoint: &endpoint,
                profile: self.spec.aws.profile.as_deref(),
                env_credentials: self.env_credentials.as_ref(),
            };
            let mut launched = match self.launcher.launch(&ctx).await {
                Ok(l) => l,
                Err(e) => {
                    terminate_best_effort(
                        &*self.api,
                        &session.session_id,
                        self.timings.close_timeout,
                    )
                    .await;
                    return Err(e);
                }
            };
            let pid = launched.handle.pid();
            if let Some(pid) = pid {
                supervisor().write_record(pid, &session.session_id, &self.spec.aws.region);
            }
            match self.wait_ready(&mut launched, local_port, &target).await {
                Ok(()) => {
                    tracing::info!(
                        target: "ssm_tunnel",
                        session_id = %session.session_id,
                        %target,
                        local_port,
                        "SSM tunnel open"
                    );
                    return Ok(spawn_watcher(launched, local_port, session.session_id, pid));
                }
                Err(failure) => {
                    launched.handle.start_kill();
                    let _ =
                        tokio::time::timeout(self.timings.close_timeout, launched.handle.wait())
                            .await;
                    if let Some(pid) = pid {
                        supervisor().remove_record(pid);
                    }
                    terminate_best_effort(
                        &*self.api,
                        &session.session_id,
                        self.timings.close_timeout,
                    )
                    .await;
                    if failure.port_in_use && attempt == 1 {
                        tracing::info!(target: "ssm_tunnel", local_port, "local port taken; retrying with another");
                        continue;
                    }
                    return Err(failure.error);
                }
            }
        }
    }

    async fn wait_ready(
        &self,
        launched: &mut LaunchedProcess,
        port: u16,
        target: &str,
    ) -> Result<(), ReadyFailure> {
        let deadline = Instant::now() + self.timings.open_timeout;
        loop {
            if launched.output.contains(READY_MARKER) || port_accepts(port).await {
                return Ok(());
            }
            if launched.handle.try_exited() {
                // Let the output readers drain the last lines.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let output = launched.output.tail(3);
                let port_in_use = launched.output.contains("address already in use")
                    || launched
                        .output
                        .contains("only one usage of each socket address");
                let detail = if output.is_empty() {
                    "no output".to_string()
                } else {
                    output
                };
                return Err(ReadyFailure {
                    error: AppError::aws(
                        "TunnelClosed",
                        format!("the SSM tunnel to {target} closed before it was ready. Plugin output: {detail}"),
                        false,
                    ),
                    port_in_use,
                });
            }
            if Instant::now() >= deadline {
                let output = launched.output.tail(3);
                let detail = if output.is_empty() {
                    String::new()
                } else {
                    format!(" Plugin output: {output}")
                };
                return Err(ReadyFailure {
                    error: AppError::aws(
                        "TunnelTimeout",
                        format!(
                            "the SSM tunnel to {target} was not ready after {}s.{detail}",
                            self.timings.open_timeout.as_secs()
                        ),
                        true,
                    ),
                    port_in_use: false,
                });
            }
            tokio::time::sleep(self.timings.poll_interval).await;
        }
    }
}

fn spawn_watcher(
    launched: LaunchedProcess,
    local_port: u16,
    session_id: String,
    pid: Option<u32>,
) -> OpenTunnel {
    let exited = Arc::new(AtomicBool::new(false));
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = watch::channel(false);
    let exited_flag = exited.clone();
    let sid = session_id.clone();
    let LaunchedProcess { mut handle, output } = launched;
    tokio::spawn(async move {
        // A dropped sender (tunnel dropped) also means "stop".
        let killed = tokio::select! {
            _ = handle.wait() => false,
            _ = kill_rx => true,
        };
        if killed {
            handle.start_kill();
            handle.wait().await;
        } else {
            tracing::info!(
                target: "ssm_tunnel",
                session_id = %sid,
                output = %output.tail(3),
                "session-manager-plugin exited"
            );
        }
        exited_flag.store(true, Ordering::Release);
        if let Some(pid) = pid {
            supervisor().remove_record(pid);
        }
        let _ = done_tx.send(true);
    });
    OpenTunnel {
        local_port,
        session_id,
        exited,
        kill_tx: Some(kill_tx),
        done_rx,
    }
}

async fn terminate_best_effort(api: &dyn SsmApi, session_id: &str, cap: Duration) {
    match tokio::time::timeout(cap, api.terminate_session(session_id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::debug!(target: "ssm_tunnel", %session_id, "TerminateSession failed: {e}")
        }
        Err(_) => tracing::debug!(target: "ssm_tunnel", %session_id, "TerminateSession timed out"),
    }
}

/// Build a tunnel backed by the real SSM API and plugin. `secret` is the
/// connection's keychain secret (the AWS access-key JSON in access-keys mode).
pub async fn build_ssm_tunnel(
    spec: SsmTunnelSpec,
    secret: Option<&str>,
) -> AppResult<Arc<SsmTunnel>> {
    let aws = &spec.aws;
    let sdk_config =
        build_sdk_config(aws.method, aws.profile.as_deref(), &aws.region, secret).await?;
    let env_credentials = match aws.method {
        AwsAuthMethod::AccessKeys => {
            let provider = sdk_config.credentials_provider().ok_or_else(|| {
                AppError::aws(
                    "CredentialsError",
                    "AWS credentials are required for the SSM tunnel",
                    false,
                )
            })?;
            Some(
                provider
                    .provide_credentials()
                    .await
                    .map_err(|e| credentials_error_to_app_error(&e, None))?,
            )
        }
        AwsAuthMethod::Profile => None,
    };
    let api = HttpSsmApi::new(sdk_config, aws.region.clone(), aws.profile.clone());
    Ok(SsmTunnel::new(
        spec,
        Arc::new(api),
        Arc::new(PluginLauncher::default()),
        env_credentials,
        TunnelTimings::default(),
    ))
}

// ---------------------------------------------------------------------------
// Supervisor: every tunnel of the process, pid records, orphan sweep
// ---------------------------------------------------------------------------

/// Process-wide registry of tunnels, so app exit can close all of them
/// (including temporary test-connection tunnels) and a crashed run's plugins
/// can be stopped on the next start.
pub struct SsmTunnelSupervisor {
    tunnels: StdMutex<Vec<Weak<SsmTunnel>>>,
    records_dir: StdMutex<Option<PathBuf>>,
}

pub fn supervisor() -> &'static SsmTunnelSupervisor {
    static SUPERVISOR: OnceLock<SsmTunnelSupervisor> = OnceLock::new();
    SUPERVISOR.get_or_init(SsmTunnelSupervisor::new)
}

impl SsmTunnelSupervisor {
    fn new() -> Self {
        Self {
            tunnels: StdMutex::new(Vec::new()),
            records_dir: StdMutex::new(None),
        }
    }

    /// Set the directory for pid records and stop plugins left by a previous
    /// run. Called once at startup. Returns the number of processes stopped.
    pub fn init(&self, records_dir: PathBuf) -> usize {
        if let Err(e) = std::fs::create_dir_all(&records_dir) {
            tracing::warn!(target: "ssm_tunnel", "cannot create {}: {e}", records_dir.display());
        }
        let stopped = sweep_orphans(&records_dir);
        *self.records_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(records_dir);
        stopped
    }

    fn register(&self, tunnel: &Arc<SsmTunnel>) {
        let mut g = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|w| w.strong_count() > 0);
        g.push(Arc::downgrade(tunnel));
    }

    /// Close every live tunnel, bounded by `cap`.
    pub async fn shutdown_all(&self, cap: Duration) {
        let live: Vec<Arc<SsmTunnel>> = {
            let g = self.tunnels.lock().unwrap_or_else(|e| e.into_inner());
            g.iter().filter_map(Weak::upgrade).collect()
        };
        if live.is_empty() {
            return;
        }
        let closing = futures::future::join_all(live.iter().map(|t| t.close()));
        if tokio::time::timeout(cap, closing).await.is_err() {
            tracing::warn!(target: "ssm_tunnel", "closing SSM tunnels timed out at exit");
        }
    }

    fn record_path(&self, pid: u32) -> Option<PathBuf> {
        self.records_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.join(format!("{pid}.json")))
    }

    fn write_record(&self, pid: u32, session_id: &str, region: &str) {
        let Some(path) = self.record_path(pid) else {
            return;
        };
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let body = serde_json::json!({
            "pid": pid,
            "session_id": session_id,
            "region": region,
            "started_at_unix_ms": started,
        });
        if let Err(e) = std::fs::write(&path, body.to_string()) {
            tracing::warn!(target: "ssm_tunnel", "cannot write {}: {e}", path.display());
        }
    }

    fn remove_record(&self, pid: u32) {
        if let Some(path) = self.record_path(pid) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Command line of a running process, if any.
fn process_command(pid: u32) -> Option<String> {
    #[cfg(unix)]
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    #[cfg(windows)]
    let out = {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .ok()?
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn stop_process(pid: u32) {
    #[cfg(unix)]
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .creation_flags(0x0800_0000)
            .status();
    }
}

/// Stop the recorded plugin processes that are still running and delete all
/// records. A pid whose command line is not `session-manager-plugin` (pid
/// reused by another program) is left alone.
pub fn sweep_orphans(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut stopped = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let pid = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
            .and_then(|p| u32::try_from(p).ok());
        if let Some(pid) = pid {
            if process_command(pid).is_some_and(|c| c.contains("session-manager-plugin")) {
                tracing::info!(target: "ssm_tunnel", pid, "stopping session-manager-plugin left by a previous run");
                stop_process(pid);
                stopped += 1;
            }
        }
        let _ = std::fs::remove_file(&path);
    }
    stopped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_instance_and_parameter_targets() {
        assert_eq!(
            SsmTarget::parse("i-0123456789abcdef0").unwrap(),
            SsmTarget::Instance("i-0123456789abcdef0".into())
        );
        assert_eq!(
            SsmTarget::parse("i-0123abcd").unwrap(),
            SsmTarget::Instance("i-0123abcd".into())
        );
        assert_eq!(
            SsmTarget::parse("mi-0123456789abcdef0").unwrap(),
            SsmTarget::Instance("mi-0123456789abcdef0".into())
        );
        assert_eq!(
            SsmTarget::parse(" ssm:/network/bastion-instance-id ").unwrap(),
            SsmTarget::Parameter("/network/bastion-instance-id".into())
        );
        assert_eq!(
            SsmTarget::parse("ssm:bastion-id").unwrap(),
            SsmTarget::Parameter("bastion-id".into())
        );
    }

    #[test]
    fn rejects_malformed_targets() {
        for bad in [
            "",
            "bastion",
            "ssm:",
            "ssm:  ",
            "i-xyz12345",
            "i-0123",
            "I-0123456789ABCDEF0",
        ] {
            assert!(
                matches!(SsmTarget::parse(bad), Err(AppError::Validation(_))),
                "{bad:?} should be rejected"
            );
        }
    }

    // ----- plugin discovery / version / invocation -----

    #[test]
    fn version_parsing_and_env_gate() {
        assert_eq!(parse_plugin_version("1.2.896.0\n"), Some([1, 2, 896, 0]));
        assert_eq!(parse_plugin_version(" 1.2 "), Some([1, 2, 0, 0]));
        assert_eq!(parse_plugin_version("v1.2"), None);
        assert_eq!(parse_plugin_version("1.2.3.4.5"), None);
        assert!(supports_env_response(Some([1, 2, 896, 0])));
        assert!(supports_env_response(Some([1, 2, 497, 1])));
        assert!(!supports_env_response(Some([1, 2, 497, 0])));
        assert!(!supports_env_response(Some([1, 2, 398, 0])));
        assert!(!supports_env_response(None));
    }

    #[test]
    fn plugin_found_in_extra_dir_or_reported_missing() {
        let dir = std::env::temp_dir().join(format!("argus-ssm-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let search = PluginSearch {
            path_env: Some(OsString::from("/nonexistent-a")),
            extra_dirs: vec![dir.clone()],
        };
        match search.find() {
            Err(AppError::Aws(b)) => {
                assert_eq!(b.code, "SessionManagerPluginNotFound");
                assert!(b
                    .message
                    .contains("brew install --cask session-manager-plugin"));
                assert!(b.message.contains(&dir.display().to_string()));
            }
            other => panic!("{other:?}"),
        }
        std::fs::write(dir.join(PLUGIN_BINARY), b"").unwrap();
        assert_eq!(search.find().unwrap(), dir.join(PLUGIN_BINARY));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn session() -> StartSessionOutput {
        StartSessionOutput {
            session_id: "sess-1".into(),
            token_value: "SECRET-TOKEN".into(),
            stream_url: "wss://ssmmessages.us-east-1.amazonaws.com/v1/data-channel/sess-1".into(),
        }
    }

    fn request() -> StartSessionRequest {
        StartSessionRequest {
            target: "i-0123456789abcdef0".into(),
            remote_host: "db.internal.example".into(),
            remote_port: 5432,
            local_port: 50001,
        }
    }

    #[test]
    fn invocation_passes_token_via_env_for_modern_plugins() {
        let (s, r) = (session(), request());
        let ctx = LaunchContext {
            session: &s,
            request: &r,
            region: "us-east-1",
            endpoint: "https://ssm.us-east-1.amazonaws.com",
            profile: Some("dev"),
            env_credentials: None,
        };
        let inv = build_invocation(PathBuf::from("/bin/plugin"), true, &ctx);
        assert_eq!(inv.args[0], SESSION_RESPONSE_ENV);
        assert_eq!(&inv.args[1..4], ["us-east-1", "StartSession", "dev"]);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&inv.args[4]).unwrap(),
            r.to_json()
        );
        assert_eq!(inv.args[5], "https://ssm.us-east-1.amazonaws.com");
        assert!(inv.args.iter().all(|a| !a.contains("SECRET-TOKEN")));
        let (k, v) = &inv.env[0];
        assert_eq!(k, SESSION_RESPONSE_ENV);
        assert!(v.contains("SECRET-TOKEN"));
        assert!(inv.env_remove.contains(&"AWS_PROFILE"));
    }

    #[test]
    fn invocation_falls_back_to_argv_and_passes_access_keys_in_env() {
        let (s, r) = (session(), request());
        let creds = Credentials::new("AKIDTEST", "secretkey", Some("tok".into()), None, "t");
        let ctx = LaunchContext {
            session: &s,
            request: &r,
            region: "eu-west-1",
            endpoint: "https://ssm.eu-west-1.amazonaws.com",
            profile: None,
            env_credentials: Some(&creds),
        };
        let inv = build_invocation(PathBuf::from("/bin/plugin"), false, &ctx);
        assert!(inv.args[0].contains("SECRET-TOKEN"));
        assert_eq!(inv.args[3], "");
        let env: std::collections::HashMap<_, _> = inv.env.iter().cloned().collect();
        assert_eq!(
            env.get("AWS_ACCESS_KEY_ID").map(String::as_str),
            Some("AKIDTEST")
        );
        assert_eq!(
            env.get("AWS_SECRET_ACCESS_KEY").map(String::as_str),
            Some("secretkey")
        );
        assert_eq!(
            env.get("AWS_SESSION_TOKEN").map(String::as_str),
            Some("tok")
        );
        assert!(inv.args.iter().all(|a| !a.contains("secretkey")));
    }

    #[test]
    fn output_log_keeps_last_lines() {
        let log = OutputLog::default();
        for i in 0..30 {
            log.push(format!("line {i}"));
        }
        assert_eq!(log.tail(2), "line 28 | line 29");
        assert!(log.contains("LINE 29"));
        assert!(!log.contains("line 5"));
    }

    // ----- tunnel lifecycle with fakes -----

    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct FakeApi {
        param_value: StdMutex<String>,
        starts: AtomicUsize,
        terminated: StdMutex<Vec<String>>,
        local_ports: StdMutex<Vec<u16>>,
        targets: StdMutex<Vec<String>>,
        fail_start: StdMutex<Option<AppError>>,
    }

    #[async_trait]
    impl SsmApi for FakeApi {
        async fn get_parameter(&self, _name: &str) -> AppResult<String> {
            Ok(self.param_value.lock().unwrap().clone())
        }
        async fn start_session(&self, req: &StartSessionRequest) -> AppResult<StartSessionOutput> {
            if let Some(e) = self.fail_start.lock().unwrap().as_ref() {
                self.starts.fetch_add(1, Ordering::SeqCst);
                return Err(replay(e));
            }
            let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            self.local_ports.lock().unwrap().push(req.local_port);
            self.targets.lock().unwrap().push(req.target.clone());
            Ok(StartSessionOutput {
                session_id: format!("sess-{n}"),
                token_value: "tok".into(),
                stream_url: "wss://x".into(),
            })
        }
        async fn terminate_session(&self, id: &str) -> AppResult<()> {
            self.terminated.lock().unwrap().push(id.to_string());
            Ok(())
        }
        fn region(&self) -> &str {
            "us-east-1"
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Behavior {
        /// Listen on the local port and print the ready marker.
        Ready,
        /// Exit immediately with an error line.
        Exit,
        /// Exit reporting the port is in use, then behave as `Ready`.
        PortInUseOnce,
        /// Keep running without listening.
        Hang,
    }

    struct FakeHandle {
        exited: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
        listener: Option<tokio::task::JoinHandle<()>>,
    }

    impl FakeHandle {
        fn finish(&mut self) {
            if let Some(l) = self.listener.take() {
                l.abort();
            }
            self.exited.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
        }
    }

    impl ProcessHandle for FakeHandle {
        fn pid(&self) -> Option<u32> {
            None
        }
        fn try_exited(&mut self) -> bool {
            self.exited.load(Ordering::SeqCst)
        }
        fn start_kill(&mut self) {
            self.finish();
        }
        fn wait(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                loop {
                    let notified = self.notify.notified();
                    if self.exited.load(Ordering::SeqCst) {
                        return;
                    }
                    notified.await;
                }
            })
        }
    }

    struct FakeLauncher {
        behavior: Behavior,
        launches: AtomicUsize,
        /// Exit switches of launched processes, to simulate a dropped tunnel.
        exits: StdMutex<Vec<(Arc<AtomicBool>, Arc<tokio::sync::Notify>)>>,
    }

    impl FakeLauncher {
        fn new(behavior: Behavior) -> Arc<Self> {
            Arc::new(Self {
                behavior,
                launches: AtomicUsize::new(0),
                exits: StdMutex::new(Vec::new()),
            })
        }

        fn kill_last(&self) {
            let (flag, notify) = self.exits.lock().unwrap().last().cloned().unwrap();
            flag.store(true, Ordering::SeqCst);
            notify.notify_waiters();
        }
    }

    #[async_trait]
    impl TunnelLauncher for FakeLauncher {
        async fn launch(&self, ctx: &LaunchContext<'_>) -> AppResult<LaunchedProcess> {
            let n = self.launches.fetch_add(1, Ordering::SeqCst);
            let output = OutputLog::default();
            let exited = Arc::new(AtomicBool::new(false));
            let notify = Arc::new(tokio::sync::Notify::new());
            let behavior = match self.behavior {
                Behavior::PortInUseOnce if n == 0 => Behavior::Exit,
                Behavior::PortInUseOnce => Behavior::Ready,
                b => b,
            };
            let mut listener = None;
            match behavior {
                Behavior::Ready => {
                    match tokio::net::TcpListener::bind(("127.0.0.1", ctx.request.local_port)).await
                    {
                        Ok(l) => {
                            listener = Some(tokio::spawn(async move {
                                while let Ok((_s, _)) = l.accept().await {}
                            }));
                            output.push(format!(
                                "Port {} opened for sessionId {}.",
                                ctx.request.local_port, ctx.session.session_id
                            ));
                            output.push("Waiting for connections...");
                        }
                        // Another test grabbed the reserved port: behave like the
                        // real plugin so the tunnel's port-in-use retry kicks in.
                        Err(_) => {
                            output.push("listen tcp 127.0.0.1:1: bind: address already in use");
                            exited.store(true, Ordering::SeqCst);
                        }
                    }
                }
                Behavior::Exit => {
                    if self.behavior == Behavior::PortInUseOnce {
                        output.push("listen tcp 127.0.0.1:1: bind: address already in use");
                    } else {
                        output.push("An error occurred (TargetNotConnected) when calling the StartSession operation");
                    }
                    exited.store(true, Ordering::SeqCst);
                }
                Behavior::Hang | Behavior::PortInUseOnce => {}
            }
            self.exits
                .lock()
                .unwrap()
                .push((exited.clone(), notify.clone()));
            Ok(LaunchedProcess {
                handle: Box::new(FakeHandle {
                    exited,
                    notify,
                    listener,
                }),
                output,
            })
        }
    }

    fn spec(target: SsmTarget) -> SsmTunnelSpec {
        SsmTunnelSpec {
            target,
            remote_host: "db.internal.example".into(),
            remote_port: 5432,
            aws: TunnelAws {
                method: AwsAuthMethod::Profile,
                profile: Some("dev".into()),
                region: "us-east-1".into(),
            },
        }
    }

    /// Tunnel tests reserve real loopback ports and bind fake listeners on
    /// them; run them one at a time so one test cannot grab another's port.
    async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        LOCK.lock().await
    }

    fn fast() -> TunnelTimings {
        TunnelTimings {
            open_timeout: Duration::from_millis(400),
            poll_interval: Duration::from_millis(10),
            failure_backoff: Duration::from_millis(300),
            close_timeout: Duration::from_millis(500),
        }
    }

    fn tunnel(
        api: &Arc<FakeApi>,
        launcher: &Arc<FakeLauncher>,
        target: SsmTarget,
    ) -> Arc<SsmTunnel> {
        SsmTunnel::new(spec(target), api.clone(), launcher.clone(), None, fast())
    }

    fn instance() -> SsmTarget {
        SsmTarget::Instance("i-0123456789abcdef0".into())
    }

    fn code(e: AppError) -> String {
        match e {
            AppError::Aws(b) => b.code,
            other => panic!("expected Aws, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn opens_and_reuses_the_local_port() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(&api, &launcher, instance());
        let port = t.ensure_open().await.unwrap();
        assert_eq!(api.local_ports.lock().unwrap().as_slice(), [port]);
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok());
        assert_eq!(t.ensure_open().await.unwrap(), port);
        assert_eq!(api.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            api.targets.lock().unwrap().as_slice(),
            ["i-0123456789abcdef0"]
        );
        t.close().await;
    }

    #[tokio::test]
    async fn target_parameter_is_reread_on_reopen() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        *api.param_value.lock().unwrap() = "i-0aaaaaaaaaaaaaaaa".into();
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(
            &api,
            &launcher,
            SsmTarget::Parameter("/network/bastion".into()),
        );
        let first = t.ensure_open().await.unwrap();
        *api.param_value.lock().unwrap() = "i-0bbbbbbbbbbbbbbbb".into();
        launcher.kill_last();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t.is_open().await);
        let second = t.ensure_open().await.unwrap();
        assert_ne!(first, second, "reopen uses a new local port");
        let targets = api.targets.lock().unwrap().clone();
        assert_eq!(
            targets.first().map(String::as_str),
            Some("i-0aaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            targets.last().map(String::as_str),
            Some("i-0bbbbbbbbbbbbbbbb")
        );
        // The dropped session is terminated in the background.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(api
            .terminated
            .lock()
            .unwrap()
            .contains(&"sess-1".to_string()));
        t.close().await;
    }

    #[tokio::test]
    async fn early_exit_reports_plugin_output_and_terminates_session() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Exit);
        let t = tunnel(&api, &launcher, instance());
        match t.ensure_open().await.unwrap_err() {
            AppError::Aws(b) => {
                assert_eq!(b.code, "TunnelClosed");
                assert!(b.message.contains("TargetNotConnected"), "{}", b.message);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(api.terminated.lock().unwrap().as_slice(), ["sess-1"]);
    }

    #[tokio::test]
    async fn timeout_when_port_never_opens() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Hang);
        let t = tunnel(&api, &launcher, instance());
        let started = Instant::now();
        match t.ensure_open().await.unwrap_err() {
            AppError::Aws(b) => {
                assert_eq!(b.code, "TunnelTimeout");
                assert!(b.retryable);
                assert!(b.message.contains("i-0123456789abcdef0"));
            }
            other => panic!("{other:?}"),
        }
        assert!(started.elapsed() >= Duration::from_millis(400));
        assert!(
            launcher.exits.lock().unwrap()[0].0.load(Ordering::SeqCst),
            "plugin stopped"
        );
        assert_eq!(api.terminated.lock().unwrap().as_slice(), ["sess-1"]);
    }

    #[tokio::test]
    async fn port_in_use_is_retried_once() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::PortInUseOnce);
        let t = tunnel(&api, &launcher, instance());
        t.ensure_open().await.unwrap();
        assert_eq!(api.starts.load(Ordering::SeqCst), 2);
        assert_eq!(api.terminated.lock().unwrap().as_slice(), ["sess-1"]);
        t.close().await;
    }

    #[tokio::test]
    async fn failure_backoff_avoids_hammering_start_session() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        *api.fail_start.lock().unwrap() =
            Some(AppError::aws("TargetNotConnected", "offline", false));
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(&api, &launcher, instance());
        assert_eq!(
            code(t.ensure_open().await.unwrap_err()),
            "TargetNotConnected"
        );
        assert_eq!(
            code(t.ensure_open().await.unwrap_err()),
            "TargetNotConnected"
        );
        assert_eq!(api.starts.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(350)).await;
        *api.fail_start.lock().unwrap() = None;
        t.ensure_open().await.unwrap();
        assert_eq!(api.starts.load(Ordering::SeqCst), 2);
        t.close().await;
    }

    #[tokio::test]
    async fn close_stops_plugin_terminates_session_and_is_final() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(&api, &launcher, instance());
        let port = t.ensure_open().await.unwrap();
        t.close().await;
        assert!(launcher.exits.lock().unwrap()[0].0.load(Ordering::SeqCst));
        assert_eq!(api.terminated.lock().unwrap().as_slice(), ["sess-1"]);
        assert!(!t.is_open().await);
        // The fake listener stopped with the "process".
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err());
        assert_eq!(code(t.ensure_open().await.unwrap_err()), "TunnelClosed");
    }

    #[tokio::test]
    async fn dropping_the_tunnel_stops_the_plugin() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(&api, &launcher, instance());
        t.ensure_open().await.unwrap();
        drop(t);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(launcher.exits.lock().unwrap()[0].0.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn supervisor_shutdown_closes_live_tunnels() {
        let _serial = serial().await;
        let api = Arc::new(FakeApi::default());
        let launcher = FakeLauncher::new(Behavior::Ready);
        let t = tunnel(&api, &launcher, instance());
        t.ensure_open().await.unwrap();
        // A private supervisor: the global one would close other tests' tunnels.
        let sup = SsmTunnelSupervisor::new();
        sup.register(&t);
        sup.shutdown_all(Duration::from_secs(2)).await;
        assert!(!t.is_open().await);
        assert!(api
            .terminated
            .lock()
            .unwrap()
            .contains(&"sess-1".to_string()));
    }

    // ----- orphan sweep -----

    #[cfg(unix)]
    #[test]
    fn sweep_leaves_unrelated_processes_alone_and_removes_records() {
        let dir = std::env::temp_dir().join(format!("argus-ssm-sweep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        std::fs::write(
            dir.join(format!("{pid}.json")),
            format!(r#"{{"pid":{pid}}}"#),
        )
        .unwrap();
        // A record for a pid that does not exist.
        std::fs::write(dir.join("4194000.json"), r#"{"pid":4194000}"#).unwrap();
        assert_eq!(sweep_orphans(&dir), 0);
        assert!(
            child.try_wait().unwrap().is_none(),
            "unrelated process must survive"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sweep_stops_a_recorded_plugin_process() {
        let dir = std::env::temp_dir().join(format!("argus-ssm-sweep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // A stand-in whose command line contains `session-manager-plugin`.
        let fake = dir.join("session-manager-plugin");
        std::fs::write(&fake, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = std::process::Command::new(&fake).spawn().unwrap();
        let pid = child.id();
        std::fs::write(
            dir.join(format!("{pid}.json")),
            format!(r#"{{"pid":{pid}}}"#),
        )
        .unwrap();
        assert_eq!(sweep_orphans(&dir), 1);
        let status = child.wait().unwrap();
        assert!(!status.success());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
