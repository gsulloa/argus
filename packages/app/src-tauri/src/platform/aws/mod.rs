//! Shared AWS helpers: credential resolution, region list, error mapping and
//! SSM port-forwarding tunnels.
//!
//! Used by every AWS-backed engine (DynamoDB, Athena, CloudWatch Logs) and by
//! Postgres (RDS IAM authentication, SSM tunnels).

pub mod credentials;
pub mod errors;
pub mod regions;
pub mod ssm;
pub mod ssm_tunnel;
