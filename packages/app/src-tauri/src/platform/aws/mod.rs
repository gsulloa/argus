//! Shared AWS helpers: credential resolution, region list and error mapping.
//!
//! Used by every AWS-backed engine (DynamoDB, Athena, CloudWatch Logs) and by
//! Postgres RDS IAM authentication.

pub mod credentials;
pub mod errors;
pub mod regions;
