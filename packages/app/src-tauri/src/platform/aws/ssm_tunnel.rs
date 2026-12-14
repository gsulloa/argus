//! AWS Systems Manager port-forwarding tunnels owned by Argus.
//!
//! Engine-agnostic: an engine describes the tunnel with an [`SsmTunnelSpec`]
//! and asks it for a local port before opening each physical connection.

use crate::error::{AppError, AppResult};
use crate::platform::aws::credentials::AwsAuthMethod;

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
}
