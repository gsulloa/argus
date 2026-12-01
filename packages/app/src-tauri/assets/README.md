# Embedded assets

## rds-global-bundle.pem

Amazon RDS global CA bundle, embedded in the binary (`modules/postgres/tls.rs`)
and trusted for `verify-ca` / `verify-full` Postgres connections.

- Source: https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem
- Downloaded: 2026-12-01
- SHA-256: `90a6f1a7978a1b1b096dca6c57511ca48d3b8cf052f8e704baf358f34ea2f21b`
- Certificates: 114 (`grep -c 'BEGIN CERTIFICATE' rds-global-bundle.pem`)

### Refresh procedure

1. Re-download the file from the source URL above, overwriting it.
2. Update the date, SHA-256 (`shasum -a 256`) and certificate count here.
3. Run `cargo test` (the TLS tests in `modules/postgres/tls.rs` validate the bundle).
