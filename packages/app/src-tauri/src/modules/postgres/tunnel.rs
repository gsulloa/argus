//! SSM tunnel wiring for Postgres connections (see `platform::aws::ssm_tunnel`).

use std::sync::Arc;
use std::time::Duration;

use crate::error::AppResult;
use crate::modules::postgres::iam::TunnelRoute;
use crate::modules::postgres::params::{PgTunnel, PostgresParams};
use crate::modules::postgres::pool::build_pg_config_base;
use crate::platform::aws::credentials::AwsAuthMethod;
use crate::platform::aws::ssm_tunnel::{
    build_ssm_tunnel, SsmTarget, SsmTunnel, SsmTunnelSpec, TUNNEL_OPEN_TIMEOUT,
};

/// Hard cap on a single test or eager-handshake operation without a tunnel.
pub const POSTGRES_TIMEOUT: Duration = Duration::from_secs(8);

/// Time budget for test / connect: the tunnel open timeout is added when the
/// connection goes through an SSM tunnel.
pub fn operation_timeout(params: &PostgresParams) -> Duration {
    if params.tunnel.is_some() {
        POSTGRES_TIMEOUT + TUNNEL_OPEN_TIMEOUT
    } else {
        POSTGRES_TIMEOUT
    }
}

/// The tunnel spec for `params`, or `None` for a direct connection.
pub fn tunnel_spec(params: &PostgresParams) -> AppResult<Option<SsmTunnelSpec>> {
    let Some(PgTunnel::AwsSsm { target, .. }) = &params.tunnel else {
        return Ok(None);
    };
    let (Some(aws), Some((remote_host, remote_port))) =
        (params.tunnel_aws()?, params.tunnel_remote())
    else {
        return Ok(None);
    };
    Ok(Some(SsmTunnelSpec {
        target: SsmTarget::parse(target)?,
        remote_host,
        remote_port,
        aws,
    }))
}

/// Build (but do not open) the connection's tunnel. `secret` is the
/// connection's keychain secret; it is only used when the tunnel inherits IAM
/// access keys (with password auth the secret is the DB password and the
/// tunnel always uses a profile).
pub async fn tunnel_for(
    params: &PostgresParams,
    secret: Option<&str>,
) -> AppResult<Option<Arc<SsmTunnel>>> {
    let Some(spec) = tunnel_spec(params)? else {
        return Ok(None);
    };
    let secret = match spec.aws.method {
        AwsAuthMethod::AccessKeys => secret,
        AwsAuthMethod::Profile => None,
    };
    build_ssm_tunnel(spec, secret).await.map(Some)
}

/// Connection route through `tunnel`. `password` is the static DB password
/// (password auth) or `None` (IAM: the token is set per connection).
pub fn route_for(
    params: &PostgresParams,
    password: Option<&str>,
    tunnel: Arc<SsmTunnel>,
) -> TunnelRoute {
    TunnelRoute {
        tunnel,
        base: build_pg_config_base(params, password),
        host: params.host.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::postgres::params::{PgAuth, SslMode};
    use crate::platform::aws::ssm_tunnel::TunnelAws;

    fn params(tunnel: Option<PgTunnel>) -> PostgresParams {
        PostgresParams {
            host: "mydb.abc123.us-east-1.rds.amazonaws.com".into(),
            port: 5432,
            database: "d".into(),
            username: "u".into(),
            sslmode: SslMode::VerifyFull,
            application_name: None,
            read_only: false,
            auth: PgAuth::Password,
            ssl_root_cert: None,
            tunnel,
        }
    }

    #[test]
    fn direct_connection_has_no_tunnel_and_short_timeout() {
        let p = params(None);
        assert!(tunnel_spec(&p).unwrap().is_none());
        assert_eq!(operation_timeout(&p), Duration::from_secs(8));
    }

    #[test]
    fn spec_uses_connection_endpoint_by_default() {
        let p = params(Some(PgTunnel::AwsSsm {
            target: "ssm:/network/bastion".into(),
            remote_host: None,
            remote_port: None,
            profile: Some("dev".into()),
            region: Some("us-east-1".into()),
        }));
        assert_eq!(
            tunnel_spec(&p).unwrap().unwrap(),
            SsmTunnelSpec {
                target: SsmTarget::Parameter("/network/bastion".into()),
                remote_host: "mydb.abc123.us-east-1.rds.amazonaws.com".into(),
                remote_port: 5432,
                aws: TunnelAws {
                    method: AwsAuthMethod::Profile,
                    profile: Some("dev".into()),
                    region: "us-east-1".into(),
                },
            }
        );
        assert_eq!(operation_timeout(&p), Duration::from_secs(38));
    }
}
