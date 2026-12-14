//! Minimal AWS Systems Manager client: `GetParameter`, `StartSession` and
//! `TerminateSession` over the JSON 1.1 protocol, signed with `aws-sigv4`.
//!
//! `aws-sdk-ssm` is deliberately not used: like `aws-sdk-rds` (see the
//! `add-postgres-rds-iam-auth` change) it is a large generated crate that adds
//! minutes of clean-build time for three operations.

use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::Credentials;
use aws_sigv4::http_request::{self, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use aws_smithy_runtime_api::client::identity::Identity;
use serde_json::{json, Value as JsonValue};

use crate::error::{AppError, AppResult};
use crate::platform::aws::errors::credentials_error_to_app_error;
use crate::platform::aws::ssm_tunnel::is_instance_id;

/// SSM document used for port forwarding to a host reachable from the target.
pub const PORT_FORWARD_DOCUMENT: &str = "AWS-StartPortForwardingSessionToRemoteHost";

const SERVICE: &str = "ssm";
const CONTENT_TYPE: &str = "application/x-amz-json-1.1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// `StartSession` input for the port-forwarding document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSessionRequest {
    pub target: String,
    pub remote_host: String,
    pub remote_port: u16,
    pub local_port: u16,
}

impl StartSessionRequest {
    /// JSON body of the API call; also handed to `session-manager-plugin`.
    pub fn to_json(&self) -> JsonValue {
        json!({
            "Target": self.target,
            "DocumentName": PORT_FORWARD_DOCUMENT,
            "Parameters": {
                "host": [self.remote_host],
                "portNumber": [self.remote_port.to_string()],
                "localPortNumber": [self.local_port.to_string()],
            }
        })
    }
}

/// `StartSession` output. Holds the session token: no `Debug`, never logged.
pub struct StartSessionOutput {
    pub session_id: String,
    pub token_value: String,
    pub stream_url: String,
}

impl StartSessionOutput {
    /// The JSON `session-manager-plugin` expects as its first argument.
    pub fn plugin_json(&self) -> String {
        json!({
            "SessionId": self.session_id,
            "TokenValue": self.token_value,
            "StreamUrl": self.stream_url,
        })
        .to_string()
    }
}

/// The SSM operations a tunnel needs. Faked in tests.
#[async_trait]
pub trait SsmApi: Send + Sync {
    /// Value of a `String` / `SecureString` parameter.
    async fn get_parameter(&self, name: &str) -> AppResult<String>;
    async fn start_session(&self, req: &StartSessionRequest) -> AppResult<StartSessionOutput>;
    async fn terminate_session(&self, session_id: &str) -> AppResult<()>;
    fn region(&self) -> &str;
    /// Regional endpoint URL, also handed to `session-manager-plugin`.
    fn endpoint(&self) -> String {
        ssm_endpoint(self.region())
    }
}

/// `https://ssm.<region>.amazonaws.com` (`.com.cn` in China regions).
pub fn ssm_endpoint(region: &str) -> String {
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    format!("https://ssm.{region}.{suffix}")
}

/// Resolve the instance id stored in an SSM parameter.
pub async fn resolve_parameter_target(api: &dyn SsmApi, name: &str) -> AppResult<String> {
    let value = api.get_parameter(name).await?;
    let value = value.trim();
    if is_instance_id(value) {
        Ok(value.to_string())
    } else {
        Err(AppError::Validation(format!(
            "SSM parameter '{name}' does not contain an instance id (i-… / mi-…)"
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsmOp {
    GetParameter,
    StartSession,
    TerminateSession,
}

impl SsmOp {
    fn name(self) -> &'static str {
        match self {
            SsmOp::GetParameter => "GetParameter",
            SsmOp::StartSession => "StartSession",
            SsmOp::TerminateSession => "TerminateSession",
        }
    }
}

/// A signed request, ready to send. Contains signature headers: no `Debug`.
pub struct SignedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Build and SigV4-sign a JSON 1.1 request for `op`.
pub fn sign_request(
    op: SsmOp,
    body: &JsonValue,
    region: &str,
    creds: &Credentials,
    now: SystemTime,
) -> AppResult<SignedRequest> {
    let err = |msg: String| AppError::aws("SsmSigning", msg, false);
    let url = format!("{}/", ssm_endpoint(region));
    let body = serde_json::to_vec(body).map_err(|e| err(format!("encode request: {e}")))?;
    let target = format!("AmazonSSM.{}", op.name());
    let mut headers = vec![
        ("content-type".to_string(), CONTENT_TYPE.to_string()),
        ("x-amz-target".to_string(), target),
    ];

    let identity: Identity = creds.clone().into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(SERVICE)
        .time(now)
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| err(format!("could not build signing params: {e}")))?;
    let signable = SignableRequest::new(
        "POST",
        &url,
        headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        SignableBody::Bytes(&body),
    )
    .map_err(|e| err(format!("could not build signable request: {e}")))?;
    let (instructions, _sig) = http_request::sign(signable, &params.into())
        .map_err(|e| err(format!("could not sign SSM request: {e}")))?
        .into_parts();
    for (name, value) in instructions.headers() {
        headers.push((name.to_string(), value.to_string()));
    }
    Ok(SignedRequest { url, headers, body })
}

/// What the failing call was about, for error messages.
#[derive(Debug, Clone, Default)]
pub struct ErrorContext<'a> {
    pub profile: Option<&'a str>,
    pub region: &'a str,
    pub parameter: Option<&'a str>,
    pub target: Option<&'a str>,
}

/// Map an SSM error response to an actionable `AppError::Aws`.
pub fn classify_ssm_error(op: SsmOp, status: u16, body: &str, ctx: &ErrorContext<'_>) -> AppError {
    let parsed: JsonValue = serde_json::from_str(body).unwrap_or(JsonValue::Null);
    let raw_type = parsed
        .get("__type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let error_type = raw_type.rsplit('#').next().unwrap_or(raw_type);
    let message = parsed
        .get("message")
        .or_else(|| parsed.get("Message"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let lower = message.to_ascii_lowercase();
    let region = ctx.region;
    let target = ctx.target.unwrap_or("<target>");

    let expired = |code: &str| {
        let msg = match ctx.profile {
            Some(p) => format!(
                "AWS session expired or credentials are invalid. Run: aws sso login --profile {p}"
            ),
            None => "AWS access keys are invalid or expired".to_string(),
        };
        AppError::aws(code, msg, false)
    };

    match error_type {
        "ExpiredTokenException" | "ExpiredToken" | "UnrecognizedClientException"
        | "InvalidClientTokenId" | "InvalidSignatureException" => expired("ExpiredToken"),
        "AccessDeniedException" | "AccessDenied" if lower.contains("token has expired") => {
            expired("ExpiredToken")
        }
        "AccessDeniedException" | "AccessDenied" => {
            let what = match op {
                SsmOp::GetParameter => format!(
                    "not allowed to read SSM parameter '{}' in {region}: your IAM principal needs ssm:GetParameter on it",
                    ctx.parameter.unwrap_or("<parameter>")
                ),
                SsmOp::StartSession => format!(
                    "not allowed to start an SSM session on {target} in {region}: your IAM principal needs ssm:StartSession on the target and on the {PORT_FORWARD_DOCUMENT} document"
                ),
                SsmOp::TerminateSession => {
                    "not allowed to terminate the SSM session: your IAM principal needs ssm:TerminateSession".to_string()
                }
            };
            AppError::aws("AccessDenied", with_aws_message(what, &message), false)
        }
        "ParameterNotFound" => AppError::aws(
            "ParameterNotFound",
            format!(
                "SSM parameter '{}' not found in {region}",
                ctx.parameter.unwrap_or("<parameter>")
            ),
            false,
        ),
        "TargetNotConnected" => AppError::aws(
            "TargetNotConnected",
            format!(
                "SSM target {target} is not connected in {region}: the instance is stopped or its SSM agent is offline"
            ),
            false,
        ),
        "InvalidTarget" | "InvalidInstanceId" => AppError::aws(
            "InvalidTarget",
            format!(
                "SSM target {target} is invalid or not visible to this account in {region}"
            ),
            false,
        ),
        "ValidationException" if op == SsmOp::StartSession && lower.contains("target") => {
            AppError::aws(
                "InvalidTarget",
                with_aws_message(
                    format!("SSM target {target} is invalid in {region}"),
                    &message,
                ),
                false,
            )
        }
        "ThrottlingException" => AppError::aws(
            "Throttling",
            with_aws_message(format!("SSM {} was throttled", op.name()), &message),
            true,
        ),
        other => {
            let code = if other.is_empty() { "SsmError" } else { other };
            AppError::aws(
                code,
                with_aws_message(format!("SSM {} failed (HTTP {status})", op.name()), &message),
                status >= 500,
            )
        }
    }
}

fn with_aws_message(base: String, aws_message: &str) -> String {
    if aws_message.is_empty() {
        base
    } else {
        format!("{base} (AWS: {aws_message})")
    }
}

/// `SsmApi` over HTTPS with credentials from an `SdkConfig`.
pub struct HttpSsmApi {
    client: reqwest::Client,
    sdk_config: aws_config::SdkConfig,
    region: String,
    profile: Option<String>,
}

impl HttpSsmApi {
    pub fn new(sdk_config: aws_config::SdkConfig, region: String, profile: Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_default();
        Self {
            client,
            sdk_config,
            region,
            profile,
        }
    }

    async fn credentials(&self) -> AppResult<Credentials> {
        let provider = self.sdk_config.credentials_provider().ok_or_else(|| {
            AppError::aws(
                "CredentialsError",
                "AWS credentials are required to open an SSM tunnel",
                false,
            )
        })?;
        provider
            .provide_credentials()
            .await
            .map_err(|e| credentials_error_to_app_error(&e, self.profile.as_deref()))
    }

    async fn call(
        &self,
        op: SsmOp,
        body: JsonValue,
        ctx: ErrorContext<'_>,
    ) -> AppResult<JsonValue> {
        let creds = self.credentials().await?;
        let signed = sign_request(op, &body, &self.region, &creds, SystemTime::now())?;
        let mut req = self.client.post(&signed.url).body(signed.body);
        for (k, v) in &signed.headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| {
            AppError::aws(
                "NetworkError",
                format!("could not reach {}: {e}", ssm_endpoint(&self.region)),
                true,
            )
        })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(classify_ssm_error(op, status, &text, &ctx));
        }
        serde_json::from_str(&text).map_err(|e| {
            AppError::aws(
                "SsmError",
                format!("SSM {} returned an unreadable response: {e}", op.name()),
                false,
            )
        })
    }

    fn ctx(&self) -> ErrorContext<'_> {
        ErrorContext {
            profile: self.profile.as_deref(),
            region: &self.region,
            ..Default::default()
        }
    }
}

#[async_trait]
impl SsmApi for HttpSsmApi {
    async fn get_parameter(&self, name: &str) -> AppResult<String> {
        let ctx = ErrorContext {
            parameter: Some(name),
            ..self.ctx()
        };
        let out = self
            .call(
                SsmOp::GetParameter,
                json!({ "Name": name, "WithDecryption": true }),
                ctx,
            )
            .await?;
        out.pointer("/Parameter/Value")
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| {
                AppError::aws(
                    "SsmError",
                    format!("SSM parameter '{name}' has no value"),
                    false,
                )
            })
    }

    async fn start_session(&self, req: &StartSessionRequest) -> AppResult<StartSessionOutput> {
        let ctx = ErrorContext {
            target: Some(&req.target),
            ..self.ctx()
        };
        let out = self.call(SsmOp::StartSession, req.to_json(), ctx).await?;
        let field = |k: &str| out.get(k).and_then(|v| v.as_str()).map(String::from);
        match (field("SessionId"), field("TokenValue"), field("StreamUrl")) {
            (Some(session_id), Some(token_value), Some(stream_url)) => Ok(StartSessionOutput {
                session_id,
                token_value,
                stream_url,
            }),
            _ => Err(AppError::aws(
                "SsmError",
                "SSM StartSession response is missing SessionId, TokenValue or StreamUrl",
                false,
            )),
        }
    }

    async fn terminate_session(&self, session_id: &str) -> AppResult<()> {
        self.call(
            SsmOp::TerminateSession,
            json!({ "SessionId": session_id }),
            self.ctx(),
        )
        .await
        .map(|_| ())
    }

    fn region(&self) -> &str {
        &self.region
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> Credentials {
        Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            None,
            None,
            "test",
        )
    }

    fn header<'a>(req: &'a SignedRequest, name: &str) -> Option<&'a str> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn aws_err(e: AppError) -> (String, String, bool) {
        match e {
            AppError::Aws(b) => (b.code, b.message, b.retryable),
            other => panic!("expected Aws, got {other:?}"),
        }
    }

    fn ctx() -> ErrorContext<'static> {
        ErrorContext {
            profile: Some("dev"),
            region: "us-east-1",
            parameter: Some("/network/bastion-instance-id"),
            target: Some("i-0123456789abcdef0"),
        }
    }

    #[test]
    fn endpoint_per_partition() {
        assert_eq!(
            ssm_endpoint("us-east-1"),
            "https://ssm.us-east-1.amazonaws.com"
        );
        assert_eq!(
            ssm_endpoint("cn-north-1"),
            "https://ssm.cn-north-1.amazonaws.com.cn"
        );
    }

    #[test]
    fn start_session_body_shape() {
        let req = StartSessionRequest {
            target: "i-0123456789abcdef0".into(),
            remote_host: "db.internal.example".into(),
            remote_port: 5432,
            local_port: 54321,
        };
        assert_eq!(
            req.to_json(),
            json!({
                "Target": "i-0123456789abcdef0",
                "DocumentName": "AWS-StartPortForwardingSessionToRemoteHost",
                "Parameters": {
                    "host": ["db.internal.example"],
                    "portNumber": ["5432"],
                    "localPortNumber": ["54321"],
                }
            })
        );
    }

    #[test]
    fn plugin_json_has_session_fields_only() {
        let out = StartSessionOutput {
            session_id: "s-1".into(),
            token_value: "tok".into(),
            stream_url: "wss://example".into(),
        };
        let v: JsonValue = serde_json::from_str(&out.plugin_json()).unwrap();
        assert_eq!(
            v,
            json!({"SessionId":"s-1","TokenValue":"tok","StreamUrl":"wss://example"})
        );
    }

    #[test]
    fn signed_request_has_protocol_and_signature_headers() {
        for (op, target) in [
            (SsmOp::GetParameter, "AmazonSSM.GetParameter"),
            (SsmOp::StartSession, "AmazonSSM.StartSession"),
            (SsmOp::TerminateSession, "AmazonSSM.TerminateSession"),
        ] {
            let body = json!({ "Name": "x" });
            let req =
                sign_request(op, &body, "us-east-1", &creds(), SystemTime::UNIX_EPOCH).unwrap();
            assert_eq!(req.url, "https://ssm.us-east-1.amazonaws.com/");
            assert_eq!(header(&req, "x-amz-target"), Some(target));
            assert_eq!(header(&req, "content-type"), Some(CONTENT_TYPE));
            assert_eq!(header(&req, "x-amz-date"), Some("19700101T000000Z"));
            let auth = header(&req, "authorization").unwrap();
            assert!(auth.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/19700101/us-east-1/ssm/aws4_request"
            ));
            assert!(auth.contains("SignedHeaders=content-type;host;x-amz-date;x-amz-target"));
            assert_eq!(
                serde_json::from_slice::<JsonValue>(&req.body).unwrap(),
                body
            );
        }
    }

    #[test]
    fn session_token_is_sent_when_present() {
        let c = Credentials::new("AKID", "secret", Some("session-tok".into()), None, "t");
        let req = sign_request(
            SsmOp::GetParameter,
            &json!({}),
            "eu-west-1",
            &c,
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(header(&req, "x-amz-security-token"), Some("session-tok"));
    }

    #[test]
    fn classifies_parameter_not_found() {
        let (code, msg, _) = aws_err(classify_ssm_error(
            SsmOp::GetParameter,
            400,
            r#"{"__type":"ParameterNotFound","message":""}"#,
            &ctx(),
        ));
        assert_eq!(code, "ParameterNotFound");
        assert_eq!(
            msg,
            "SSM parameter '/network/bastion-instance-id' not found in us-east-1"
        );
    }

    #[test]
    fn classifies_target_not_connected() {
        let (code, msg, _) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            400,
            r#"{"__type":"com.amazonaws.ssm#TargetNotConnected","Message":"i-0123456789abcdef0 is not connected."}"#,
            &ctx(),
        ));
        assert_eq!(code, "TargetNotConnected");
        assert!(msg.contains("i-0123456789abcdef0"));
        assert!(msg.contains("stopped or its SSM agent is offline"));
    }

    #[test]
    fn classifies_invalid_target() {
        let (code, _, _) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            400,
            r#"{"__type":"InvalidTarget"}"#,
            &ctx(),
        ));
        assert_eq!(code, "InvalidTarget");
        let (code, msg, _) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            400,
            r#"{"__type":"ValidationException","message":"1 validation error detected: Value at 'target' failed"}"#,
            &ctx(),
        ));
        assert_eq!(code, "InvalidTarget");
        assert!(msg.contains("AWS: 1 validation error"));
    }

    #[test]
    fn classifies_access_denied_per_operation() {
        let body = r#"{"__type":"AccessDeniedException","Message":"User is not authorized"}"#;
        let (code, msg, _) = aws_err(classify_ssm_error(SsmOp::StartSession, 400, body, &ctx()));
        assert_eq!(code, "AccessDenied");
        assert!(msg.contains("ssm:StartSession"));
        assert!(msg.contains(PORT_FORWARD_DOCUMENT));
        let (_, msg, _) = aws_err(classify_ssm_error(SsmOp::GetParameter, 400, body, &ctx()));
        assert!(msg.contains("ssm:GetParameter"));
        assert!(msg.contains("/network/bastion-instance-id"));
    }

    #[test]
    fn classifies_expired_credentials_with_sso_hint() {
        for body in [
            r#"{"__type":"ExpiredTokenException","message":"The security token included in the request is expired"}"#,
            r#"{"__type":"UnrecognizedClientException","message":"The security token included in the request is invalid."}"#,
            r#"{"__type":"AccessDeniedException","message":"The SSO token has expired"}"#,
        ] {
            let (code, msg, _) =
                aws_err(classify_ssm_error(SsmOp::StartSession, 400, body, &ctx()));
            assert_eq!(code, "ExpiredToken");
            assert_eq!(
                msg,
                "AWS session expired or credentials are invalid. Run: aws sso login --profile dev"
            );
        }
        let no_profile = ErrorContext {
            profile: None,
            ..ctx()
        };
        let (_, msg, _) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            400,
            r#"{"__type":"ExpiredTokenException"}"#,
            &no_profile,
        ));
        assert_eq!(msg, "AWS access keys are invalid or expired");
    }

    #[test]
    fn classifies_unknown_and_server_errors() {
        let (code, msg, retryable) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            500,
            r#"{"__type":"InternalServerError","message":"boom"}"#,
            &ctx(),
        ));
        assert_eq!(code, "InternalServerError");
        assert!(msg.contains("HTTP 500") && msg.contains("boom"));
        assert!(retryable);
        let (code, _, retryable) = aws_err(classify_ssm_error(
            SsmOp::StartSession,
            403,
            "not json",
            &ctx(),
        ));
        assert_eq!(code, "SsmError");
        assert!(!retryable);
    }

    struct FixedParam(&'static str);

    #[async_trait]
    impl SsmApi for FixedParam {
        async fn get_parameter(&self, _name: &str) -> AppResult<String> {
            Ok(self.0.to_string())
        }
        async fn start_session(&self, _req: &StartSessionRequest) -> AppResult<StartSessionOutput> {
            unreachable!()
        }
        async fn terminate_session(&self, _id: &str) -> AppResult<()> {
            unreachable!()
        }
        fn region(&self) -> &str {
            "us-east-1"
        }
    }

    #[tokio::test]
    async fn parameter_value_must_be_an_instance_id() {
        assert_eq!(
            resolve_parameter_target(&FixedParam(" i-0123456789abcdef0\n"), "/p")
                .await
                .unwrap(),
            "i-0123456789abcdef0"
        );
        match resolve_parameter_target(&FixedParam("bastion.example"), "/p").await {
            Err(AppError::Validation(m)) => assert!(m.contains("'/p'")),
            Err(other) => panic!("{other:?}"),
            Ok(v) => panic!("unexpected {v}"),
        }
    }
}
