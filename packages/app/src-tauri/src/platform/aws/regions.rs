/// Canonical list of standard AWS commercial regions supported by Argus V2.1.
pub const AWS_REGIONS: &[&str] = &[
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
    "af-south-1",
    "ap-east-1",
    "ap-south-1",
    "ap-south-2",
    "ap-southeast-1",
    "ap-southeast-2",
    "ap-southeast-3",
    "ap-southeast-4",
    "ap-northeast-1",
    "ap-northeast-2",
    "ap-northeast-3",
    "ca-central-1",
    "ca-west-1",
    "eu-central-1",
    "eu-central-2",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "eu-north-1",
    "eu-south-1",
    "eu-south-2",
    "il-central-1",
    "me-central-1",
    "me-south-1",
    "sa-east-1",
];

/// Returns `true` when `r` is one of the known commercial AWS regions.
pub fn is_known_region(r: &str) -> bool {
    AWS_REGIONS.contains(&r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_regions() {
        assert!(is_known_region("us-east-1"));
        assert!(is_known_region("sa-east-1"));
        assert!(!is_known_region("mars-north-1"));
        assert!(!is_known_region(""));
    }
}
