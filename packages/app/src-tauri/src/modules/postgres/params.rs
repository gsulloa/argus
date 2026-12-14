use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::error::{AppError, AppResult};
use crate::platform::aws::credentials::AwsAuthMethod;
use crate::platform::aws::regions::is_known_region;
use crate::platform::aws::ssm_tunnel::{SsmTarget, TunnelAws};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    #[serde(rename = "verify-ca")]
    VerifyCa,
    #[serde(rename = "verify-full")]
    VerifyFull,
}

impl SslMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SslMode::Disable => "disable",
            SslMode::Prefer => "prefer",
            SslMode::Require => "require",
            SslMode::VerifyCa => "verify-ca",
            SslMode::VerifyFull => "verify-full",
        }
    }

    pub fn parse(input: &str) -> AppResult<Self> {
        match input.to_ascii_lowercase().as_str() {
            "disable" => Ok(SslMode::Disable),
            "prefer" => Ok(SslMode::Prefer),
            "require" => Ok(SslMode::Require),
            "verify-ca" | "verify_ca" | "verifyca" => Ok(SslMode::VerifyCa),
            "verify-full" | "verify_full" | "verifyfull" => Ok(SslMode::VerifyFull),
            other => Err(AppError::Validation(format!(
                "unknown sslmode '{other}'; expected one of: disable, prefer, require, verify-ca, verify-full"
            ))),
        }
    }
}

/// How the connection authenticates to the server.
///
/// Wire format: `{"method":"password"}` or
/// `{"method":"aws_iam","aws_auth":"profile"|"access_keys","profile"?:...,
/// "region":...,"signing_host"?:...,"signing_port"?:...}`.
/// Missing `auth` deserializes as `Password`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum PgAuth {
    /// Static password from the keychain (default, legacy behavior).
    #[default]
    Password,
    /// RDS / Aurora IAM database authentication: a short-lived SigV4 token is
    /// signed per physical connection and used as the password.
    AwsIam {
        aws_auth: AwsAuthMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        region: String,
        /// Host the token is signed for (tunnels / CNAMEs). Defaults to `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signing_host: Option<String>,
        /// Port the token is signed for. Defaults to `port`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signing_port: Option<u16>,
    },
}

impl PgAuth {
    pub fn is_aws_iam(&self) -> bool {
        matches!(self, PgAuth::AwsIam { .. })
    }

    /// `(host, port)` the RDS token is signed for: the signing overrides when
    /// present, otherwise the TCP endpoint from `params`.
    pub fn signing_endpoint(&self, params: &PostgresParams) -> (String, u16) {
        match self {
            PgAuth::AwsIam {
                signing_host,
                signing_port,
                ..
            } => (
                signing_host
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .unwrap_or(&params.host)
                    .to_string(),
                signing_port.unwrap_or(params.port),
            ),
            PgAuth::Password => (params.host.clone(), params.port),
        }
    }
}

/// How the connection reaches the server. Absent = direct TCP to `host:port`.
///
/// Wire format: `{"kind":"aws_ssm","target":...,"remote_host"?:...,
/// "remote_port"?:...,"profile"?:...,"region"?:...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PgTunnel {
    /// AWS Systems Manager port forwarding through a bastion / managed node
    /// (`AWS-StartPortForwardingSessionToRemoteHost`), opened by Argus.
    AwsSsm {
        /// `i-…` / `mi-…`, or `ssm:<parameter name>` holding the id.
        target: String,
        /// Host the bastion forwards to. Defaults to `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_host: Option<String>,
        /// Port the bastion forwards to. Defaults to `port`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_port: Option<u16>,
        /// AWS profile for the tunnel. Defaults to the IAM auth profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        /// AWS region for the tunnel. Defaults to the IAM auth region.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
    },
}

/// True when `host` is an RDS / Aurora / RDS Proxy endpoint.
pub fn is_rds_host(host: &str) -> bool {
    host.trim()
        .to_ascii_lowercase()
        .ends_with(".rds.amazonaws.com")
}

/// Extract the AWS region from an RDS endpoint host name.
pub fn region_from_rds_host(host: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"\.([a-z]{2}(?:-gov)?-[a-z]+-\d)\.rds\.amazonaws\.com$")
            .expect("static regex")
    });
    re.captures(&host.trim().to_ascii_lowercase())
        .map(|c| c[1].to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostgresParams {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub sslmode: SslMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_name: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    /// Authentication method. Missing in old saved connections => `Password`.
    #[serde(default)]
    pub auth: PgAuth,
    /// Optional path to a PEM file with extra CA certificates trusted for
    /// `verify-ca` / `verify-full` (in addition to Mozilla roots + RDS bundle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl_root_cert: Option<String>,
    /// Optional tunnel. Missing => direct connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<PgTunnel>,
}

/// Trimmed, non-empty value of an optional string.
fn non_empty(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

impl PostgresParams {
    /// Region hint for auto-detection: prefers the signing host (IAM) over the
    /// TCP host. Mirrors the frontend helper.
    pub fn detected_region(&self) -> Option<String> {
        if let PgAuth::AwsIam {
            signing_host: Some(h),
            ..
        } = &self.auth
        {
            if let Some(r) = region_from_rds_host(h) {
                return Some(r);
            }
        }
        region_from_rds_host(&self.host)
    }

    /// `(host, port)` the tunnel forwards to: the overrides, else `host:port`.
    /// `None` without a tunnel.
    pub fn tunnel_remote(&self) -> Option<(String, u16)> {
        self.tunnel.as_ref().map(
            |PgTunnel::AwsSsm {
                 remote_host,
                 remote_port,
                 ..
             }| {
                (
                    non_empty(remote_host).unwrap_or(&self.host).to_string(),
                    remote_port.unwrap_or(self.port),
                )
            },
        )
    }

    /// Effective AWS settings for the SSM tunnel: the tunnel's own
    /// profile/region, else the IAM auth ones. With IAM + access keys and no
    /// tunnel profile the tunnel reuses the access keys (same keychain
    /// secret). `Ok(None)` without a tunnel.
    pub fn tunnel_aws(&self) -> AppResult<Option<TunnelAws>> {
        let Some(PgTunnel::AwsSsm {
            profile, region, ..
        }) = &self.tunnel
        else {
            return Ok(None);
        };
        let (iam_method, iam_profile, iam_region) = match &self.auth {
            PgAuth::AwsIam {
                aws_auth,
                profile,
                region,
                ..
            } => (
                Some(*aws_auth),
                non_empty(profile),
                Some(region.trim()).filter(|r| !r.is_empty()),
            ),
            PgAuth::Password => (None, None, None),
        };

        let region = non_empty(region).or(iam_region).ok_or_else(|| {
            AppError::Validation(
                "tunnel region is required (set it or use AWS IAM authentication)".into(),
            )
        })?;
        if !is_known_region(region) {
            return Err(AppError::Validation(format!(
                "tunnel region is unknown: '{region}'"
            )));
        }

        let (method, profile) = match (non_empty(profile), iam_method) {
            (Some(p), _) => (AwsAuthMethod::Profile, Some(p)),
            (None, Some(AwsAuthMethod::Profile)) => (AwsAuthMethod::Profile, iam_profile),
            (None, Some(AwsAuthMethod::AccessKeys)) => (AwsAuthMethod::AccessKeys, None),
            (None, None) => {
                return Err(AppError::Validation(
                    "tunnel profile is required: an SSM tunnel needs an AWS profile when the connection uses password authentication"
                        .into(),
                ))
            }
        };
        if method == AwsAuthMethod::Profile && profile.is_none() {
            return Err(AppError::Validation(
                "tunnel profile is required when auth = profile".into(),
            ));
        }
        Ok(Some(TunnelAws {
            method,
            profile: profile.map(String::from),
            region: region.to_string(),
        }))
    }

    pub fn validate(&self) -> AppResult<()> {
        if self.host.trim().is_empty() {
            return Err(AppError::Validation("host must not be empty".into()));
        }
        if self.port == 0 {
            return Err(AppError::Validation("port must be in [1, 65535]".into()));
        }
        if self.database.trim().is_empty() {
            return Err(AppError::Validation("database must not be empty".into()));
        }
        if self.username.trim().is_empty() {
            return Err(AppError::Validation("username must not be empty".into()));
        }
        if let Some(app) = self.application_name.as_deref() {
            if app.trim().is_empty() {
                return Err(AppError::Validation(
                    "application_name must not be empty when provided".into(),
                ));
            }
        }
        if let PgAuth::AwsIam {
            aws_auth,
            profile,
            region,
            signing_host,
            signing_port,
        } = &self.auth
        {
            if matches!(self.sslmode, SslMode::Disable | SslMode::Prefer) {
                return Err(AppError::Validation(
                    "IAM authentication requires TLS (sslmode require, verify-ca or verify-full)"
                        .into(),
                ));
            }
            if let Some(h) = signing_host {
                if h.trim().is_empty() {
                    return Err(AppError::Validation(
                        "signing_host must not be empty when provided".into(),
                    ));
                }
            }
            if matches!(signing_port, Some(0)) {
                return Err(AppError::Validation(
                    "signing_port must be in [1, 65535]".into(),
                ));
            }
            if !is_known_region(region) {
                return Err(AppError::Validation(format!(
                    "region is required for IAM authentication (unknown region '{region}')"
                )));
            }
            if *aws_auth == AwsAuthMethod::Profile
                && profile.as_deref().map(str::trim).unwrap_or("").is_empty()
            {
                return Err(AppError::Validation(
                    "profile is required when auth = profile".into(),
                ));
            }
        }
        if let Some(PgTunnel::AwsSsm {
            target,
            remote_host,
            remote_port,
            ..
        }) = &self.tunnel
        {
            SsmTarget::parse(target)?;
            if let Some(h) = remote_host {
                if h.trim().is_empty() {
                    return Err(AppError::Validation(
                        "tunnel remote_host must not be empty when provided".into(),
                    ));
                }
            }
            if matches!(remote_port, Some(0)) {
                return Err(AppError::Validation(
                    "tunnel remote_port must be in [1, 65535]".into(),
                ));
            }
            self.tunnel_aws()?;
        }
        Ok(())
    }

    pub fn from_json(value: &JsonValue) -> AppResult<Self> {
        serde_json::from_value::<PostgresParams>(value.clone())
            .map_err(|e| AppError::Validation(format!("invalid postgres params: {e}")))
    }

    pub fn to_json(&self) -> AppResult<JsonValue> {
        serde_json::to_value(self).map_err(AppError::from)
    }

    pub fn effective_application_name(&self) -> &str {
        self.application_name.as_deref().unwrap_or("argus")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_params() -> PostgresParams {
        PostgresParams {
            host: "db.local".into(),
            port: 5432,
            database: "analytics".into(),
            username: "ana".into(),
            sslmode: SslMode::Require,
            application_name: Some("argus".into()),
            read_only: false,
            auth: PgAuth::Password,
            ssl_root_cert: None,
            tunnel: None,
        }
    }

    fn ssm(target: &str, profile: Option<&str>, region: Option<&str>) -> PgTunnel {
        PgTunnel::AwsSsm {
            target: target.into(),
            remote_host: None,
            remote_port: None,
            profile: profile.map(String::from),
            region: region.map(String::from),
        }
    }

    fn iam(profile: Option<&str>, region: &str) -> PgAuth {
        PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::Profile,
            profile: profile.map(String::from),
            region: region.into(),
            signing_host: None,
            signing_port: None,
        }
    }

    #[test]
    fn valid_params_pass() {
        ok_params().validate().unwrap();
    }

    #[test]
    fn empty_host_fails() {
        let mut p = ok_params();
        p.host = "  ".into();
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn zero_port_fails() {
        let mut p = ok_params();
        p.port = 0;
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn empty_database_fails() {
        let mut p = ok_params();
        p.database = "".into();
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn empty_username_fails() {
        let mut p = ok_params();
        p.username = "".into();
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn empty_application_name_fails() {
        let mut p = ok_params();
        p.application_name = Some(" ".into());
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn read_only_defaults_false_in_json() {
        let json = serde_json::json!({
            "host": "h",
            "port": 5432,
            "database": "d",
            "username": "u",
            "sslmode": "disable"
        });
        let p = PostgresParams::from_json(&json).unwrap();
        assert!(!p.read_only);
    }

    #[test]
    fn round_trip_through_json() {
        let p = ok_params();
        let j = p.to_json().unwrap();
        let p2 = PostgresParams::from_json(&j).unwrap();
        assert_eq!(p.host, p2.host);
        assert_eq!(p.port, p2.port);
        assert_eq!(p.sslmode, p2.sslmode);
        assert_eq!(p.application_name, p2.application_name);
        assert_eq!(p.read_only, p2.read_only);
    }

    #[test]
    fn sslmode_parse_known_values() {
        assert_eq!(SslMode::parse("disable").unwrap(), SslMode::Disable);
        assert_eq!(SslMode::parse("PREFER").unwrap(), SslMode::Prefer);
        assert_eq!(SslMode::parse("verify-ca").unwrap(), SslMode::VerifyCa);
        assert_eq!(SslMode::parse("verify-full").unwrap(), SslMode::VerifyFull);
    }

    #[test]
    fn sslmode_parse_unknown_rejected() {
        let err = SslMode::parse("allow").unwrap_err();
        match err {
            AppError::Validation(msg) => {
                assert!(msg.contains("disable"));
                assert!(msg.contains("verify-full"));
            }
            other => panic!("expected validation error, got {other:?}"),
        }
    }

    #[test]
    fn missing_auth_defaults_to_password() {
        let json = serde_json::json!({
            "host": "h", "port": 5432, "database": "d", "username": "u", "sslmode": "disable"
        });
        let p = PostgresParams::from_json(&json).unwrap();
        assert_eq!(p.auth, PgAuth::Password);
        assert!(p.ssl_root_cert.is_none());
    }

    #[test]
    fn iam_auth_json_round_trip() {
        let auth_json = serde_json::json!({
            "method": "aws_iam", "aws_auth": "profile", "profile": "ops", "region": "us-east-1"
        });
        let json = serde_json::json!({
            "host": "h", "port": 5432, "database": "d", "username": "u",
            "sslmode": "verify-full", "auth": auth_json.clone()
        });
        let p = PostgresParams::from_json(&json).unwrap();
        assert_eq!(serde_json::to_value(&p.auth).unwrap(), auth_json);
        assert_eq!(p.to_json().unwrap()["auth"], auth_json);
    }

    #[test]
    fn iam_rejects_prefer_and_disable_accepts_require_and_verify() {
        for mode in [SslMode::Disable, SslMode::Prefer] {
            let mut p = ok_params();
            p.auth = iam(Some("ops"), "us-east-1");
            p.sslmode = mode;
            match p.validate().unwrap_err() {
                AppError::Validation(m) => assert_eq!(
                    m,
                    "IAM authentication requires TLS (sslmode require, verify-ca or verify-full)"
                ),
                other => panic!("{other:?}"),
            }
        }
        for mode in [SslMode::Require, SslMode::VerifyCa, SslMode::VerifyFull] {
            let mut p = ok_params();
            p.auth = iam(Some("ops"), "us-east-1");
            p.sslmode = mode;
            p.validate().unwrap();
        }
    }

    #[test]
    fn signing_overrides_round_trip_and_fallback() {
        let mut p = ok_params();
        assert_eq!(p.auth.signing_endpoint(&p), ("db.local".to_string(), 5432));
        p.host = "localhost".into();
        p.port = 15432;
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::Profile,
            profile: Some("ops".into()),
            region: "sa-east-1".into(),
            signing_host: Some("mydb.abc.sa-east-1.rds.amazonaws.com".into()),
            signing_port: Some(5432),
        };
        assert_eq!(
            p.auth.signing_endpoint(&p),
            ("mydb.abc.sa-east-1.rds.amazonaws.com".to_string(), 5432)
        );
        let back = PostgresParams::from_json(&p.to_json().unwrap()).unwrap();
        assert_eq!(back.auth, p.auth);
        assert_eq!(p.detected_region().as_deref(), Some("sa-east-1"));
        // Only host set: fallback to host/port.
        p.auth = iam(Some("ops"), "sa-east-1");
        assert_eq!(
            p.auth.signing_endpoint(&p),
            ("localhost".to_string(), 15432)
        );
    }

    #[test]
    fn signing_overrides_validated() {
        let mut p = ok_params();
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::Profile,
            profile: Some("ops".into()),
            region: "us-east-1".into(),
            signing_host: Some("  ".into()),
            signing_port: None,
        };
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::Profile,
            profile: Some("ops".into()),
            region: "us-east-1".into(),
            signing_host: None,
            signing_port: Some(0),
        };
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
    }

    #[test]
    fn iam_verify_full_valid_accepted() {
        let mut p = ok_params();
        p.sslmode = SslMode::VerifyFull;
        p.auth = iam(Some("ops"), "us-east-1");
        p.validate().unwrap();
    }

    #[test]
    fn iam_unknown_region_rejected() {
        let mut p = ok_params();
        p.auth = iam(Some("ops"), "mars-north-1");
        match p.validate().unwrap_err() {
            AppError::Validation(m) => assert_eq!(
                m,
                "region is required for IAM authentication (unknown region 'mars-north-1')"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn iam_profile_mode_requires_profile() {
        let mut p = ok_params();
        p.auth = iam(None, "us-east-1");
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        p.auth = iam(Some(" "), "us-east-1");
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        // access_keys mode does not need a profile
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::AccessKeys,
            profile: None,
            region: "us-east-1".into(),
            signing_host: None,
            signing_port: None,
        };
        p.validate().unwrap();
    }

    #[test]
    fn rds_host_helpers() {
        assert_eq!(
            region_from_rds_host("mydb.abc123.sa-east-1.rds.amazonaws.com").as_deref(),
            Some("sa-east-1")
        );
        assert_eq!(
            region_from_rds_host("p.proxy-abc.us-east-1.rds.amazonaws.com").as_deref(),
            Some("us-east-1")
        );
        assert_eq!(region_from_rds_host("db.example.com"), None);
        assert!(is_rds_host("X.Y.US-EAST-1.RDS.AMAZONAWS.COM"));
        assert!(!is_rds_host("db.example.com"));
    }

    #[test]
    fn ssl_root_cert_round_trip_and_omitted_when_none() {
        let mut p = ok_params();
        assert!(p.to_json().unwrap().get("ssl_root_cert").is_none());
        p.ssl_root_cert = Some("/tmp/ca.pem".into());
        let back = PostgresParams::from_json(&p.to_json().unwrap()).unwrap();
        assert_eq!(back.ssl_root_cert.as_deref(), Some("/tmp/ca.pem"));
    }

    #[test]
    fn missing_tunnel_is_none_and_omitted() {
        let json = serde_json::json!({
            "host": "h", "port": 5432, "database": "d", "username": "u", "sslmode": "disable"
        });
        let p = PostgresParams::from_json(&json).unwrap();
        assert!(p.tunnel.is_none());
        assert!(p.to_json().unwrap().get("tunnel").is_none());
        assert_eq!(p.tunnel_remote(), None);
        assert_eq!(p.tunnel_aws().unwrap(), None);
    }

    #[test]
    fn ssm_tunnel_json_round_trip() {
        let tunnel_json = serde_json::json!({
            "kind": "aws_ssm", "target": "ssm:/network/bastion-instance-id",
            "remote_port": 6432, "profile": "dev", "region": "us-east-1"
        });
        let json = serde_json::json!({
            "host": "h", "port": 5432, "database": "d", "username": "u",
            "sslmode": "require", "tunnel": tunnel_json.clone()
        });
        let p = PostgresParams::from_json(&json).unwrap();
        assert_eq!(p.to_json().unwrap()["tunnel"], tunnel_json);
        p.validate().unwrap();
        assert_eq!(p.tunnel_remote(), Some(("h".to_string(), 6432)));
    }

    #[test]
    fn tunnel_target_validated() {
        for good in ["i-0123456789abcdef0", "mi-0123456789abcdef0", "ssm:/x/y"] {
            let mut p = ok_params();
            p.tunnel = Some(ssm(good, Some("dev"), Some("us-east-1")));
            p.validate().unwrap();
        }
        for bad in ["bastion", "ssm:", ""] {
            let mut p = ok_params();
            p.tunnel = Some(ssm(bad, Some("dev"), Some("us-east-1")));
            match p.validate().unwrap_err() {
                AppError::Validation(m) => assert!(m.contains("target"), "{m}"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn tunnel_remote_overrides_validated() {
        let mut p = ok_params();
        p.tunnel = Some(PgTunnel::AwsSsm {
            target: "i-0123456789abcdef0".into(),
            remote_host: Some(" ".into()),
            remote_port: None,
            profile: Some("dev".into()),
            region: Some("us-east-1".into()),
        });
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        p.tunnel = Some(PgTunnel::AwsSsm {
            target: "i-0123456789abcdef0".into(),
            remote_host: Some("db.internal.example".into()),
            remote_port: Some(0),
            profile: Some("dev".into()),
            region: Some("us-east-1".into()),
        });
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        p.tunnel = Some(PgTunnel::AwsSsm {
            target: "i-0123456789abcdef0".into(),
            remote_host: Some("db.internal.example".into()),
            remote_port: Some(6432),
            profile: Some("dev".into()),
            region: Some("us-east-1".into()),
        });
        p.validate().unwrap();
        assert_eq!(
            p.tunnel_remote(),
            Some(("db.internal.example".to_string(), 6432))
        );
    }

    #[test]
    fn tunnel_with_password_auth_requires_profile_and_region() {
        let mut p = ok_params();
        p.tunnel = Some(ssm("i-0123456789abcdef0", None, Some("us-east-1")));
        match p.validate().unwrap_err() {
            AppError::Validation(m) => assert!(m.contains("tunnel profile is required"), "{m}"),
            other => panic!("{other:?}"),
        }
        p.tunnel = Some(ssm("i-0123456789abcdef0", Some("dev"), None));
        match p.validate().unwrap_err() {
            AppError::Validation(m) => assert!(m.contains("tunnel region is required"), "{m}"),
            other => panic!("{other:?}"),
        }
        p.tunnel = Some(ssm(
            "i-0123456789abcdef0",
            Some("dev"),
            Some("mars-north-1"),
        ));
        assert!(matches!(p.validate(), Err(AppError::Validation(_))));
        p.tunnel = Some(ssm("i-0123456789abcdef0", Some("dev"), Some("us-east-1")));
        p.validate().unwrap();
        assert_eq!(
            p.tunnel_aws().unwrap(),
            Some(TunnelAws {
                method: AwsAuthMethod::Profile,
                profile: Some("dev".into()),
                region: "us-east-1".into(),
            })
        );
    }

    #[test]
    fn tunnel_inherits_iam_profile_and_region() {
        let mut p = ok_params();
        p.sslmode = SslMode::VerifyFull;
        p.auth = iam(Some("ops"), "us-east-1");
        p.tunnel = Some(ssm("i-0123456789abcdef0", None, None));
        p.validate().unwrap();
        assert_eq!(
            p.tunnel_aws().unwrap(),
            Some(TunnelAws {
                method: AwsAuthMethod::Profile,
                profile: Some("ops".into()),
                region: "us-east-1".into(),
            })
        );
        // Explicit tunnel values win over IAM ones.
        p.tunnel = Some(ssm("i-0123456789abcdef0", Some("net"), Some("eu-west-1")));
        assert_eq!(
            p.tunnel_aws().unwrap(),
            Some(TunnelAws {
                method: AwsAuthMethod::Profile,
                profile: Some("net".into()),
                region: "eu-west-1".into(),
            })
        );
    }

    #[test]
    fn tunnel_inherits_iam_access_keys() {
        let mut p = ok_params();
        p.sslmode = SslMode::VerifyFull;
        p.auth = PgAuth::AwsIam {
            aws_auth: AwsAuthMethod::AccessKeys,
            profile: None,
            region: "us-east-1".into(),
            signing_host: None,
            signing_port: None,
        };
        p.tunnel = Some(ssm("i-0123456789abcdef0", None, None));
        p.validate().unwrap();
        assert_eq!(
            p.tunnel_aws().unwrap(),
            Some(TunnelAws {
                method: AwsAuthMethod::AccessKeys,
                profile: None,
                region: "us-east-1".into(),
            })
        );
    }
}
