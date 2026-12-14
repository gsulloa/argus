//! RDS / Aurora IAM database authentication for Postgres.
//!
//! A short-lived SigV4-presigned `rds-db:connect` URL is used as the password.
//! A fresh token is signed for every new physical connection (see
//! [`PgConnect`], which also routes connections through an SSM tunnel);
//! tokens are never cached, logged or `Debug`-printed.
//!
//! The token is produced with `aws-sigv4` directly (mirroring
//! `aws_sdk_rds::auth_token`) because `aws-sdk-rds` added ~3m of clean-build
//! time (see the change's design.md, Open Questions).

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    self, SignableBody, SignableRequest, SignatureLocation, SigningSettings,
};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use deadpool_postgres::Connect;
use tokio::task::JoinHandle;
use tokio_postgres::{Client as PgClient, Config as PgConfig, Error as PgError, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::{AppError, AppResult};
use crate::modules::postgres::params::{PgAuth, PostgresParams};
use crate::platform::aws::credentials::build_sdk_config;
use crate::platform::aws::errors::credentials_error_to_app_error;
use crate::platform::aws::ssm_tunnel::SsmTunnel;

const SERVICE: &str = "rds-db";
const ACTION: &str = "connect";
/// RDS caps IAM auth token lifetime at 15 minutes.
const TOKEN_TTL_SECS: u64 = 900;

/// Shared slot used to carry an `AppError` out of [`PgConnect::connect`],
/// whose error type (`tokio_postgres::Error`) cannot hold one.
pub type ConnectErrorSlot = Arc<StdMutex<Option<AppError>>>;

/// Produces a fresh RDS auth token on every call.
#[async_trait]
pub trait TokenSigner: Send + Sync {
    async fn sign(&self) -> AppResult<String>;
}

/// Signs RDS auth tokens from the credentials in an `SdkConfig`. No `Debug`.
pub struct RdsTokenSigner {
    sdk_config: aws_config::SdkConfig,
    /// Host/port the token is signed for (may differ from the TCP endpoint).
    hostname: String,
    port: u16,
    username: String,
    region: String,
    profile: Option<String>,
}

impl RdsTokenSigner {
    pub fn new(
        sdk_config: aws_config::SdkConfig,
        hostname: String,
        port: u16,
        username: String,
        region: String,
        profile: Option<String>,
    ) -> Self {
        Self {
            sdk_config,
            hostname,
            port,
            username,
            region,
            profile,
        }
    }
}

#[async_trait]
impl TokenSigner for RdsTokenSigner {
    async fn sign(&self) -> AppResult<String> {
        let provider = self.sdk_config.credentials_provider().ok_or_else(|| {
            AppError::aws(
                "RdsAuthToken",
                "credentials are required to sign an RDS auth token",
                false,
            )
        })?;
        let creds = provider
            .provide_credentials()
            .await
            .map_err(|e| credentials_error_to_app_error(&e, self.profile.as_deref()))?;
        presign_rds_token(
            &creds,
            &self.region,
            &self.hostname,
            self.port,
            &self.username,
            SystemTime::now(),
            TOKEN_TTL_SECS,
        )
    }
}

/// Build the RDS IAM auth token: a SigV4 query-presigned
/// `GET https://host:port/?Action=connect&DBUser=<user>` (service `rds-db`)
/// with the `https://` prefix removed.
fn presign_rds_token(
    creds: &Credentials,
    region: &str,
    hostname: &str,
    port: u16,
    username: &str,
    now: SystemTime,
    expires_in_secs: u64,
) -> AppResult<String> {
    let token_err = |msg: String| AppError::aws("RdsAuthToken", msg, false);

    let identity: Identity = creds.clone().into();
    let mut settings = SigningSettings::default();
    settings.expires_in = Some(Duration::from_secs(expires_in_secs.min(TOKEN_TTL_SECS)));
    settings.signature_location = SignatureLocation::QueryParams;

    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(SERVICE)
        .time(now)
        .settings(settings)
        .build()
        .map_err(|e| token_err(format!("could not build signing params: {e}")))?;

    let url = format!("https://{hostname}:{port}/?Action={ACTION}&DBUser={username}");
    let signable = SignableRequest::new("GET", &url, std::iter::empty(), SignableBody::empty())
        .map_err(|e| token_err(format!("could not build signable request: {e}")))?;
    let (instructions, _sig) = http_request::sign(signable, &params.into())
        .map_err(|e| token_err(format!("could not sign RDS auth token: {e}")))?
        .into_parts();

    let mut parsed =
        url::Url::parse(&url).map_err(|e| token_err(format!("invalid signing endpoint: {e}")))?;
    for (name, value) in instructions.params() {
        parsed.query_pairs_mut().append_pair(name, value);
    }
    Ok(parsed.to_string().split_off("https://".len()))
}

/// Build the signer for `params`: `None` for password auth.
pub async fn signer_for(
    params: &PostgresParams,
    secret: Option<&str>,
) -> AppResult<Option<Arc<dyn TokenSigner>>> {
    let PgAuth::AwsIam {
        aws_auth,
        profile,
        region,
        ..
    } = &params.auth
    else {
        return Ok(None);
    };
    let sdk_config = build_sdk_config(*aws_auth, profile.as_deref(), region, secret).await?;
    let (hostname, port) = params.auth.signing_endpoint(params);
    Ok(Some(Arc::new(RdsTokenSigner::new(
        sdk_config,
        hostname,
        port,
        params.username.clone(),
        region.clone(),
        profile.clone(),
    ))))
}

/// TLS connector used by [`PgConnect`].
#[derive(Clone)]
pub enum PgTls {
    Rustls(MakeRustlsConnect),
    NoTls,
}

/// Route every physical connection through an SSM tunnel: TCP goes to
/// `127.0.0.1:<local port>` (`hostaddr`) while `host` stays the real endpoint,
/// so TLS verification and the IAM token use the real name (libpq semantics).
pub struct TunnelRoute {
    pub tunnel: Arc<SsmTunnel>,
    /// Connection settings without host/port (`tokio_postgres::Config::port`
    /// appends, so the per-connection config is built from this base).
    pub base: PgConfig,
    /// TLS server name: the connection's `host`.
    pub host: String,
}

impl TunnelRoute {
    /// Config for one physical connection through the tunnel's local port.
    pub fn config_for(&self, local_port: u16) -> PgConfig {
        let mut cfg = self.base.clone();
        cfg.host(&self.host)
            .hostaddr(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .port(local_port);
        cfg
    }
}

/// `deadpool_postgres::Connect` used when a connection needs per-connection
/// work: a fresh IAM token (`signer`) and/or an SSM tunnel (`route`).
/// Mirrors deadpool's `ConfigConnectImpl` otherwise.
pub struct PgConnect {
    signer: Option<Arc<dyn TokenSigner>>,
    route: Option<TunnelRoute>,
    tls: PgTls,
    last_error: ConnectErrorSlot,
}

impl PgConnect {
    pub fn new(
        signer: Option<Arc<dyn TokenSigner>>,
        route: Option<TunnelRoute>,
        tls: PgTls,
    ) -> Self {
        Self {
            signer,
            route,
            tls,
            last_error: Arc::new(StdMutex::new(None)),
        }
    }

    /// Handle to the shared error slot (also stored on `ActivePool`).
    pub fn error_slot(&self) -> ConnectErrorSlot {
        self.last_error.clone()
    }

    /// Take (and clear) the last stored error, if any.
    pub fn take_last_error(&self) -> Option<AppError> {
        take_slot(&self.last_error)
    }

    fn fail(&self, e: AppError) -> PgError {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = Some(e);
        }
        placeholder_pg_error()
    }
}

/// Take (and clear) an error stored in a [`ConnectErrorSlot`].
pub fn take_slot(slot: &ConnectErrorSlot) -> Option<AppError> {
    slot.lock().ok().and_then(|mut g| g.take())
}

/// A `tokio_postgres::Error` produced without any I/O; only used as a
/// placeholder when the real (AWS) error travels through the side channel.
fn placeholder_pg_error() -> PgError {
    "port=not-a-number"
        .parse::<PgConfig>()
        .expect_err("invalid port must not parse")
}

impl Connect for PgConnect {
    fn connect(
        &self,
        pg_config: &PgConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(PgClient, JoinHandle<()>), PgError>> + Send + '_>>
    {
        let direct = pg_config.clone();
        Box::pin(async move {
            let mut cfg = match &self.route {
                Some(route) => match route.tunnel.ensure_open().await {
                    Ok(port) => route.config_for(port),
                    Err(e) => return Err(self.fail(e)),
                },
                None => direct,
            };
            if let Some(signer) = &self.signer {
                match signer.sign().await {
                    Ok(token) => {
                        cfg.password(token);
                    }
                    Err(e) => return Err(self.fail(e)),
                }
            }
            let (client, handle) = match &self.tls {
                PgTls::Rustls(tls) => {
                    let (client, connection) = cfg.connect(tls.clone()).await?;
                    (client, spawn_connection(connection))
                }
                PgTls::NoTls => {
                    let (client, connection) = cfg.connect(NoTls).await?;
                    (client, spawn_connection(connection))
                }
            };
            Ok((client, handle))
        })
    }
}

fn spawn_connection<F>(connection: F) -> JoinHandle<()>
where
    F: Future<Output = Result<(), PgError>> + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!(target: "deadpool.postgres", "Connection error: {}", e);
        }
    })
}

/// Append an actionable hint to authentication failures (SQLSTATE 28P01 /
/// 28000) when the connection uses IAM auth. Other errors pass through.
pub fn decorate_auth_error(err: AppError, params: &PostgresParams) -> AppError {
    let PgAuth::AwsIam { region, .. } = &params.auth else {
        return err;
    };
    match err {
        AppError::Postgres(mut body)
            if matches!(body.code.as_deref(), Some("28P01") | Some("28000")) =>
        {
            body.message.push_str(&format!(
                " — IAM auth failed: the database role needs \"GRANT rds_iam TO {user}\", \
                 your IAM principal needs rds-db:connect on \
                 arn:aws:rds-db:{region}:<account>:dbuser:<dbi-resource-id>/{user}, \
                 and host must be the RDS endpoint.",
                user = params.username,
            ));
            AppError::Postgres(body)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::postgres::params::SslMode;
    use crate::modules::postgres::tls::client_config_for;
    use crate::platform::aws::credentials::AwsAuthMethod;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::UNIX_EPOCH;

    struct FakeSigner {
        calls: AtomicUsize,
        fail: bool,
    }

    #[async_trait]
    impl TokenSigner for FakeSigner {
        async fn sign(&self) -> AppResult<String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(AppError::aws(
                    "SsoTokenExpired",
                    "AWS SSO session expired. Run: aws sso login --profile ops",
                    false,
                ))
            } else {
                Ok(format!("fake-token-{n}"))
            }
        }
    }

    fn password_params() -> PostgresParams {
        PostgresParams {
            host: "db.local".into(),
            port: 5432,
            database: "d".into(),
            username: "ops_ana".into(),
            sslmode: SslMode::Require,
            application_name: None,
            read_only: false,
            auth: PgAuth::Password,
            ssl_root_cert: None,
            tunnel: None,
        }
    }

    fn iam_params() -> PostgresParams {
        let mut p = password_params();
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::Profile,
            profile: Some("ops".into()),
            region: "us-east-1".into(),
            signing_host: None,
            signing_port: None,
        };
        p
    }

    fn connector(fail: bool) -> (Arc<FakeSigner>, PgConnect) {
        let signer = Arc::new(FakeSigner {
            calls: AtomicUsize::new(0),
            fail,
        });
        let tls = client_config_for(SslMode::Require, None).unwrap().unwrap();
        let ic = PgConnect::new(
            Some(signer.clone()),
            None,
            PgTls::Rustls(MakeRustlsConnect::new((*tls).clone())),
        );
        (signer, ic)
    }

    fn unreachable_cfg() -> PgConfig {
        let mut cfg = PgConfig::new();
        cfg.host("127.0.0.1")
            .port(1)
            .user("u")
            .dbname("d")
            .connect_timeout(Duration::from_secs(2));
        cfg
    }

    /// Same vector as `aws_sdk_rds::auth_token` tests.
    #[test]
    fn token_matches_aws_sdk_rds_vector() {
        let creds = Credentials::new("akid", "secret", None, None, "test");
        let token = presign_rds_token(
            &creds,
            "us-east-1",
            "prod-instance.us-east-1.rds.amazonaws.com",
            3306,
            "peccy",
            UNIX_EPOCH + Duration::from_secs(1724709600),
            900,
        )
        .unwrap();
        assert_eq!(
            token,
            "prod-instance.us-east-1.rds.amazonaws.com:3306/?Action=connect&DBUser=peccy&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=akid%2F20240826%2Fus-east-1%2Frds-db%2Faws4_request&X-Amz-Date=20240826T220000Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host&X-Amz-Signature=dd0cba843009474347af724090233265628ace491ea17ce3eb3da098b983ad89"
        );
    }

    #[tokio::test]
    async fn signer_for_is_none_for_password_params() {
        assert!(signer_for(&password_params(), None)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn signer_for_iam_access_keys_signs_with_signing_endpoint() {
        let mut p = iam_params();
        p.host = "localhost".into();
        p.port = 15432;
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::AccessKeys,
            profile: None,
            region: "us-east-1".into(),
            signing_host: Some("mydb.abc.us-east-1.rds.amazonaws.com".into()),
            signing_port: Some(5432),
        };
        let secret = r#"{"access_key_id":"AKIATEST","secret_access_key":"s3cret"}"#;
        let signer = signer_for(&p, Some(secret)).await.unwrap().unwrap();
        let token = signer.sign().await.unwrap();
        assert!(token.starts_with(
            "mydb.abc.us-east-1.rds.amazonaws.com:5432/?Action=connect&DBUser=ops_ana&"
        ));
        assert!(token.contains("X-Amz-Expires=900"));
    }

    #[test]
    fn decorate_adds_hint_only_for_iam_auth_failures() {
        let e = AppError::postgres_with_code("28P01", "password authentication failed");
        match decorate_auth_error(e, &iam_params()) {
            AppError::Postgres(b) => {
                assert!(b.message.contains("GRANT rds_iam TO ops_ana"));
                assert!(b.message.contains(
                    "arn:aws:rds-db:us-east-1:<account>:dbuser:<dbi-resource-id>/ops_ana"
                ));
            }
            other => panic!("{other:?}"),
        }
        let e = AppError::postgres_with_code("28000", "x");
        assert!(matches!(
            decorate_auth_error(e, &iam_params()),
            AppError::Postgres(b) if b.message.contains("IAM auth failed")
        ));
        // password mode untouched
        let e = AppError::postgres_with_code("28P01", "bad");
        assert!(matches!(
            decorate_auth_error(e, &password_params()),
            AppError::Postgres(b) if b.message == "bad"
        ));
        // other codes untouched
        let e = AppError::postgres_with_code("42P01", "bad");
        assert!(matches!(
            decorate_auth_error(e, &iam_params()),
            AppError::Postgres(b) if b.message == "bad"
        ));
    }

    #[tokio::test]
    async fn failing_signer_fills_slot_without_network() {
        let (signer, ic) = connector(true);
        let res = ic.connect(&unreachable_cfg()).await;
        assert!(res.is_err());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
        match ic.take_last_error() {
            Some(AppError::Aws(b)) => assert!(b.message.contains("aws sso login")),
            other => panic!("expected stored Aws error, got {other:?}"),
        }
        assert!(ic.take_last_error().is_none());
    }

    #[tokio::test]
    async fn succeeding_signer_signs_once_per_connect() {
        let (signer, ic) = connector(false);
        let _ = ic.connect(&unreachable_cfg()).await;
        let _ = ic.connect(&unreachable_cfg()).await;
        assert_eq!(signer.calls.load(Ordering::SeqCst), 2);
        assert!(ic.take_last_error().is_none());
    }

    // ----- SSM tunnel route -----

    use crate::platform::aws::ssm::{SsmApi, StartSessionOutput, StartSessionRequest};
    use crate::platform::aws::ssm_tunnel::{
        LaunchContext, LaunchedProcess, SsmTarget, SsmTunnelSpec, TunnelAws, TunnelLauncher,
        TunnelTimings,
    };

    struct OfflineTarget;

    #[async_trait]
    impl SsmApi for OfflineTarget {
        async fn get_parameter(&self, _name: &str) -> AppResult<String> {
            unreachable!()
        }
        async fn start_session(&self, _req: &StartSessionRequest) -> AppResult<StartSessionOutput> {
            Err(AppError::aws("TargetNotConnected", "target offline", false))
        }
        async fn terminate_session(&self, _id: &str) -> AppResult<()> {
            Ok(())
        }
        fn region(&self) -> &str {
            "us-east-1"
        }
    }

    struct NeverLaunch;

    #[async_trait]
    impl TunnelLauncher for NeverLaunch {
        async fn launch(&self, _ctx: &LaunchContext<'_>) -> AppResult<LaunchedProcess> {
            unreachable!("StartSession fails first")
        }
    }

    fn route(params: &PostgresParams) -> TunnelRoute {
        let tunnel = SsmTunnel::new(
            SsmTunnelSpec {
                target: SsmTarget::Instance("i-0123456789abcdef0".into()),
                remote_host: params.host.clone(),
                remote_port: params.port,
                aws: TunnelAws {
                    method: AwsAuthMethod::Profile,
                    profile: Some("dev".into()),
                    region: "us-east-1".into(),
                },
            },
            Arc::new(OfflineTarget),
            Arc::new(NeverLaunch),
            None,
            TunnelTimings::default(),
        );
        crate::modules::postgres::tunnel::route_for(params, None, tunnel)
    }

    #[test]
    fn tunneled_config_keeps_real_host_for_tls_and_dials_loopback() {
        let mut p = iam_params();
        p.host = "mydb.abc123.us-east-1.rds.amazonaws.com".into();
        let cfg = route(&p).config_for(54321);
        assert_eq!(
            cfg.get_hosts(),
            [tokio_postgres::config::Host::Tcp(
                "mydb.abc123.us-east-1.rds.amazonaws.com".into()
            )]
        );
        assert_eq!(cfg.get_hostaddrs(), [IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        assert_eq!(cfg.get_ports(), [54321]);
        assert_eq!(cfg.get_dbname(), Some("d"));
        assert_eq!(cfg.get_user(), Some("ops_ana"));
        // Each call starts from the base: no accumulated ports.
        assert_eq!(route(&p).config_for(1).get_ports(), [1]);
    }

    #[tokio::test]
    async fn tunnel_failure_fills_slot_before_signing() {
        let p = iam_params();
        let signer = Arc::new(FakeSigner {
            calls: AtomicUsize::new(0),
            fail: false,
        });
        let tls = client_config_for(SslMode::Require, None).unwrap().unwrap();
        let ic = PgConnect::new(
            Some(signer.clone()),
            Some(route(&p)),
            PgTls::Rustls(MakeRustlsConnect::new((*tls).clone())),
        );
        assert!(ic.connect(&unreachable_cfg()).await.is_err());
        assert_eq!(signer.calls.load(Ordering::SeqCst), 0);
        match ic.take_last_error() {
            Some(AppError::Aws(b)) => assert_eq!(b.code, "TargetNotConnected"),
            other => panic!("expected stored tunnel error, got {other:?}"),
        }
    }
}
