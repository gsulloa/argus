//! Shared AWS credential resolution for every AWS-backed engine.

use aws_config::{BehaviorVersion, Region};
use aws_credential_types::Credentials;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};

/// How a connection obtains AWS credentials. Wire format: `"profile"` /
/// `"access_keys"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AwsAuthMethod {
    AccessKeys,
    Profile,
}

/// Resolve credentials and build an `SdkConfig`.
///
/// `secret` is the JSON keychain payload
/// `{ access_key_id, secret_access_key, session_token? }`, required for
/// `AccessKeys` and ignored for `Profile`.
pub async fn build_sdk_config(
    method: AwsAuthMethod,
    profile: Option<&str>,
    region: &str,
    secret: Option<&str>,
) -> AppResult<aws_config::SdkConfig> {
    let region = Region::new(region.to_string());

    let sdk_config = match method {
        AwsAuthMethod::AccessKeys => {
            let secret = secret.ok_or_else(|| {
                AppError::Validation("credentials are required when auth = access_keys".into())
            })?;
            let parsed: serde_json::Value = serde_json::from_str(secret).map_err(|_| {
                AppError::Validation("credentials payload is malformed JSON".into())
            })?;
            let access_key_id = parsed
                .get("access_key_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Validation("aws_access_key_id is required".into()))?
                .to_string();
            let secret_access_key = parsed
                .get("secret_access_key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Validation("aws_secret_access_key is required".into()))?
                .to_string();
            let session_token = parsed
                .get("session_token")
                .and_then(|v| v.as_str())
                .map(String::from);

            let creds = Credentials::new(
                access_key_id,
                secret_access_key,
                session_token,
                None,
                "argus-static",
            );

            aws_config::defaults(BehaviorVersion::latest())
                .region(region)
                .credentials_provider(creds)
                .load()
                .await
        }

        AwsAuthMethod::Profile => {
            let profile = profile.ok_or_else(|| {
                AppError::Validation("profile is required when auth = profile".into())
            })?;

            aws_config::defaults(BehaviorVersion::latest())
                .region(region)
                .profile_name(profile)
                .load()
                .await
        }
    };

    Ok(sdk_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validation_msg(err: AppError) -> String {
        match err {
            AppError::Validation(m) => m,
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn access_keys_builds_config_with_region_and_credentials() {
        let secret =
            r#"{"access_key_id":"AKIATEST","secret_access_key":"s3cret","session_token":"tok"}"#;
        let cfg = build_sdk_config(AwsAuthMethod::AccessKeys, None, "eu-west-1", Some(secret))
            .await
            .unwrap();
        assert!(cfg.credentials_provider().is_some());
        assert_eq!(cfg.region().map(|r| r.as_ref()), Some("eu-west-1"));
    }

    #[tokio::test]
    async fn access_keys_without_secret_is_validation_error() {
        let err = build_sdk_config(AwsAuthMethod::AccessKeys, None, "us-east-1", None)
            .await
            .unwrap_err();
        assert_eq!(
            validation_msg(err),
            "credentials are required when auth = access_keys"
        );
    }

    #[tokio::test]
    async fn access_keys_malformed_json() {
        let err = build_sdk_config(AwsAuthMethod::AccessKeys, None, "us-east-1", Some("{nope"))
            .await
            .unwrap_err();
        assert_eq!(validation_msg(err), "credentials payload is malformed JSON");
    }

    #[tokio::test]
    async fn access_keys_missing_fields() {
        let err = build_sdk_config(
            AwsAuthMethod::AccessKeys,
            None,
            "us-east-1",
            Some(r#"{"secret_access_key":"x"}"#),
        )
        .await
        .unwrap_err();
        assert_eq!(validation_msg(err), "aws_access_key_id is required");
        let err = build_sdk_config(
            AwsAuthMethod::AccessKeys,
            None,
            "us-east-1",
            Some(r#"{"access_key_id":"x"}"#),
        )
        .await
        .unwrap_err();
        assert_eq!(validation_msg(err), "aws_secret_access_key is required");
    }

    #[tokio::test]
    async fn profile_without_name_is_validation_error() {
        let err = build_sdk_config(AwsAuthMethod::Profile, None, "us-east-1", None)
            .await
            .unwrap_err();
        assert_eq!(
            validation_msg(err),
            "profile is required when auth = profile"
        );
    }

    #[test]
    fn auth_method_serde_round_trip() {
        assert_eq!(
            serde_json::to_string(&AwsAuthMethod::Profile).unwrap(),
            "\"profile\""
        );
        assert_eq!(
            serde_json::to_string(&AwsAuthMethod::AccessKeys).unwrap(),
            "\"access_keys\""
        );
        assert_eq!(
            serde_json::from_str::<AwsAuthMethod>("\"profile\"").unwrap(),
            AwsAuthMethod::Profile
        );
        assert_eq!(
            serde_json::from_str::<AwsAuthMethod>("\"access_keys\"").unwrap(),
            AwsAuthMethod::AccessKeys
        );
    }
}
