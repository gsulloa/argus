//! AWS error classification and credential-error mapping shared by all
//! AWS-backed engines.

use aws_credential_types::provider::error::CredentialsError;

use crate::error::AppError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwsErrorClass {
    ExpiredSessionToken,
    ExpiredSso,
    AccessDenied,
    NetworkOrEndpoint,
    Other,
}

/// Classify an SDK error by examining its code and message.
///
/// Generic over the operation error type `E` and the raw response type `R`;
/// we look at `ProvideErrorMetadata` to extract the code and message strings
/// without depending on the concrete error or response enum.
/// The default raw response type is `HttpResponse` (matching the
/// `aws_sdk_sts::error::SdkError<E>` type alias); tests pass `()` as `R`
/// to avoid constructing an `HttpResponse`.
pub fn classify_aws_error<E, R>(
    err: &aws_smithy_runtime_api::client::result::SdkError<E, R>,
) -> AwsErrorClass
where
    E: aws_sdk_sts::error::ProvideErrorMetadata + std::fmt::Debug,
    R: std::fmt::Debug,
{
    use aws_sdk_sts::error::ProvideErrorMetadata;
    use aws_smithy_runtime_api::client::result::SdkError;

    let code = err.meta().code().unwrap_or_default();
    let msg = err.meta().message().unwrap_or_default();
    let lower_msg = msg.to_ascii_lowercase();

    // --- Expired STS session token / static key error codes ---
    if matches!(
        code,
        "ExpiredToken" | "ExpiredTokenException" | "InvalidClientTokenId" | "RequestExpired"
    ) {
        return AwsErrorClass::ExpiredSessionToken;
    }

    // --- SSO-related: SDK wraps these as construction/dispatch errors or
    //     AccessDeniedException with a "token has expired" message. ---
    if code == "SsoTokenProviderError"
        || lower_msg.contains("sso session has expired")
        || lower_msg.contains("sso token has expired")
        || lower_msg.contains("the sso session associated with this profile has expired")
    {
        return AwsErrorClass::ExpiredSso;
    }

    if code == "AccessDeniedException" || code == "AccessDenied" {
        // AccessDenied with a "token has expired" body is SSO-expired in disguise.
        if lower_msg.contains("token has expired") {
            return AwsErrorClass::ExpiredSso;
        }
        return AwsErrorClass::AccessDenied;
    }

    // --- Network / endpoint failures ---
    if matches!(
        err,
        SdkError::DispatchFailure(_) | SdkError::TimeoutError(_)
    ) {
        return AwsErrorClass::NetworkOrEndpoint;
    }

    AwsErrorClass::Other
}

/// Lower-cased text of an error and its whole `source()` chain.
fn error_chain_lower(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut cur = err.source();
    while let Some(e) = cur {
        out.push_str(": ");
        out.push_str(&e.to_string());
        cur = e.source();
    }
    out.to_ascii_lowercase()
}

/// Map a credential-resolution failure to an actionable `AppError::Aws`.
///
/// * expired SSO session -> `aws sso login` hint
/// * missing profile -> profile-not-found message
/// * anything else -> the error's display text
pub fn credentials_error_to_app_error(err: &CredentialsError, profile: Option<&str>) -> AppError {
    let lower = error_chain_lower(err);
    let profile_name = profile.unwrap_or("<profile>");

    if lower.contains("sso session has expired")
        || lower.contains("sso token has expired")
        || lower.contains("the sso session associated with this profile has expired")
        || lower.contains("ssotokenprovidererror")
        || lower.contains("token has expired")
    {
        return AppError::aws(
            "SsoTokenExpired",
            format!("AWS SSO session expired. Run: aws sso login --profile {profile_name}"),
            false,
        );
    }

    if (lower.contains("profile") && lower.contains("not found"))
        || lower.contains("profilefileerror")
    {
        return AppError::aws(
            "ProfileNotFound",
            format!(
                "AWS profile '{profile_name}' not found in ~/.aws/config or ~/.aws/credentials"
            ),
            false,
        );
    }

    AppError::aws("CredentialsError", err.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(err: AppError) -> String {
        match err {
            AppError::Aws(b) => {
                assert!(!b.retryable);
                b.message
            }
            other => panic!("expected Aws, got {other:?}"),
        }
    }

    #[test]
    fn sso_expired_branch() {
        let err = CredentialsError::provider_error("the SSO session has expired");
        assert_eq!(
            message(credentials_error_to_app_error(&err, Some("ops"))),
            "AWS SSO session expired. Run: aws sso login --profile ops"
        );
    }

    #[test]
    fn profile_not_found_branch() {
        let err = CredentialsError::not_loaded("profile `ops` was not found");
        assert_eq!(
            message(credentials_error_to_app_error(&err, Some("ops"))),
            "AWS profile 'ops' not found in ~/.aws/config or ~/.aws/credentials"
        );
    }

    #[test]
    fn other_branch_uses_display_text() {
        let err = CredentialsError::provider_error("boom");
        let msg = message(credentials_error_to_app_error(&err, None));
        assert_eq!(msg, err.to_string());
        assert!(!msg.contains("sso login"));
    }
}
