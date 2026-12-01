use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::Config as PgConfig;

use crate::error::{AppError, AppResult};
use crate::modules::postgres::params::SslMode;

/// Amazon RDS global CA bundle (see `assets/README.md` for provenance/refresh).
static RDS_CA_BUNDLE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/rds-global-bundle.pem"
));

static VERIFIED_FULL: OnceLock<Arc<ClientConfig>> = OnceLock::new();
static VERIFIED_CA: OnceLock<Arc<ClientConfig>> = OnceLock::new();

/// Parse every certificate in a PEM buffer. Unparseable entries are skipped
/// with a warning (never panics).
fn parse_pem_certs(pem: &[u8]) -> Vec<CertificateDer<'static>> {
    let mut out = Vec::new();
    for item in CertificateDer::pem_slice_iter(pem) {
        match item {
            Ok(cert) => out.push(cert),
            Err(e) => tracing::warn!("skipping unparseable certificate in PEM bundle: {e}"),
        }
    }
    out
}

/// Trust store used for `verify-ca` / `verify-full`: Mozilla roots + the
/// embedded Amazon RDS bundle (+ optional user-supplied CA certificates).
fn verified_root_store(extra_ca_pem: Option<&[u8]>) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in parse_pem_certs(RDS_CA_BUNDLE) {
        if let Err(e) = roots.add(cert) {
            tracing::warn!("skipping invalid RDS CA certificate: {e}");
        }
    }
    if let Some(pem) = extra_ca_pem {
        for cert in parse_pem_certs(pem) {
            if let Err(e) = roots.add(cert) {
                tracing::warn!("skipping invalid custom CA certificate: {e}");
            }
        }
    }
    roots
}

/// Read the optional `ssl_root_cert` PEM file referenced by the params.
pub fn read_extra_ca(path: Option<&str>) -> AppResult<Option<Vec<u8>>> {
    let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    std::fs::read(path)
        .map(Some)
        .map_err(|e| AppError::Validation(format!("cannot read ssl_root_cert '{path}': {e}")))
}

/// Validate that `pem` holds at least one certificate.
fn validate_extra_ca(pem: &[u8]) -> AppResult<()> {
    let mut count = 0usize;
    for item in CertificateDer::pem_slice_iter(pem) {
        item.map_err(|e| AppError::Validation(format!("invalid ssl_root_cert PEM: {e}")))?;
        count += 1;
    }
    if count == 0 {
        return Err(AppError::Validation(
            "invalid ssl_root_cert PEM: no certificates found".into(),
        ));
    }
    Ok(())
}

fn ensure_crypto_provider() {
    // Ensure rustls has a crypto provider installed for this process.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn build_verified(sslmode: SslMode, extra_ca_pem: Option<&[u8]>) -> AppResult<Arc<ClientConfig>> {
    let roots = Arc::new(verified_root_store(extra_ca_pem));
    let cfg = match sslmode {
        SslMode::VerifyCa => {
            let inner = WebPkiServerVerifier::builder_with_provider(
                roots,
                Arc::new(rustls::crypto::ring::default_provider()),
            )
            .build()
            .map_err(|e| AppError::Internal(format!("tls verifier: {e}")))?;
            ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(ChainOnlyVerifier { inner }))
                .with_no_client_auth()
        }
        _ => ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    };
    Ok(Arc::new(cfg))
}

/// Build a `rustls::ClientConfig` for the given sslmode.
///
/// - `Disable` returns `None` (no TLS).
/// - `Prefer` / `Require` return a config that does NOT verify CA or hostname.
/// - `VerifyCa` verifies the certificate chain against the trust store but not
///   the hostname (libpq semantics); `VerifyFull` verifies chain + hostname.
///   The trust store is Mozilla roots + the embedded Amazon RDS CA bundle +
///   the optional `extra_ca_pem` (custom `ssl_root_cert`).
///
/// The default (no extra CA) verified configs are built once and cached.
pub fn client_config_for(
    sslmode: SslMode,
    extra_ca_pem: Option<&[u8]>,
) -> AppResult<Option<Arc<ClientConfig>>> {
    if matches!(sslmode, SslMode::Disable) {
        return Ok(None);
    }

    ensure_crypto_provider();

    match sslmode {
        SslMode::Disable => unreachable!(),
        SslMode::Prefer | SslMode::Require => Ok(Some(Arc::new(
            ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth(),
        ))),
        SslMode::VerifyCa | SslMode::VerifyFull => {
            if let Some(pem) = extra_ca_pem {
                validate_extra_ca(pem)?;
                return build_verified(sslmode, Some(pem)).map(Some);
            }
            let cell = if sslmode == SslMode::VerifyCa {
                &VERIFIED_CA
            } else {
                &VERIFIED_FULL
            };
            if let Some(cfg) = cell.get() {
                return Ok(Some(cfg.clone()));
            }
            let cfg = build_verified(sslmode, None)?;
            Ok(Some(cell.get_or_init(|| cfg).clone()))
        }
    }
}

pub fn apply_tls_to_pg_config(pg: &mut PgConfig, sslmode: SslMode) {
    let mode = match sslmode {
        SslMode::Disable => PgSslMode::Disable,
        SslMode::Prefer => PgSslMode::Prefer,
        SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => PgSslMode::Require,
    };
    pg.ssl_mode(mode);
}

/// Map the "certificate is not valid for this name" failures to success, keep
/// every other verification error. This is what makes `verify-ca` chain-only.
fn ignore_name_mismatch(
    result: Result<ServerCertVerified, rustls::Error>,
) -> Result<ServerCertVerified, rustls::Error> {
    match result {
        Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        )) => Ok(ServerCertVerified::assertion()),
        other => other,
    }
}

/// `verify-ca` verifier: full chain / expiry / signature validation via
/// `WebPkiServerVerifier`, but a hostname mismatch is tolerated.
#[derive(Debug)]
struct ChainOnlyVerifier {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for ChainOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        ignore_name_mismatch(self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// rustls verifier that accepts any certificate. Used for `Prefer` / `Require`
/// sslmodes — encryption without authentication.
#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_parses_and_contains_amazon_rds() {
        let certs = parse_pem_certs(RDS_CA_BUNDLE);
        assert!(certs.len() >= 3, "only {} certs", certs.len());
        let needle = b"Amazon RDS";
        assert!(certs
            .iter()
            .any(|c| c.as_ref().windows(needle.len()).any(|w| w == needle)));
    }

    #[test]
    fn root_store_includes_rds_bundle() {
        let store = verified_root_store(None);
        assert!(store.len() > webpki_roots::TLS_SERVER_ROOTS.len());
    }

    #[test]
    fn custom_pem_adds_roots() {
        // Reuse a cert from the embedded bundle as a stand-in custom CA.
        let one = parse_pem_certs(RDS_CA_BUNDLE).remove(0);
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            base64_wrap(one.as_ref())
        );
        let base = verified_root_store(None).len();
        let with_extra = verified_root_store(Some(pem.as_bytes())).len();
        // Duplicate of an existing root: store must not shrink and the PEM
        // must parse to exactly one certificate.
        assert!(with_extra >= base);
        assert_eq!(parse_pem_certs(pem.as_bytes()).len(), 1);
        assert!(client_config_for(SslMode::VerifyFull, Some(pem.as_bytes()))
            .unwrap()
            .is_some());
    }

    fn base64_wrap(der: &[u8]) -> String {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(der);
        b64.as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn invalid_pem_is_validation_error() {
        for bad in [&b"not a pem"[..], &b""[..]] {
            let err = client_config_for(SslMode::VerifyFull, Some(bad)).unwrap_err();
            assert!(matches!(err, AppError::Validation(_)), "{err:?}");
        }
        let broken = b"-----BEGIN CERTIFICATE-----\n!!!notbase64!!!\n-----END CERTIFICATE-----\n";
        assert!(matches!(
            client_config_for(SslMode::VerifyCa, Some(broken)),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn read_extra_ca_errors_and_empty() {
        assert!(read_extra_ca(None).unwrap().is_none());
        assert!(read_extra_ca(Some("  ")).unwrap().is_none());
        match read_extra_ca(Some("/definitely/not/here.pem")).unwrap_err() {
            AppError::Validation(m) => {
                assert!(m.starts_with("cannot read ssl_root_cert '/definitely/not/here.pem': "))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn verified_config_is_cached() {
        let a = client_config_for(SslMode::VerifyFull, None)
            .unwrap()
            .unwrap();
        let b = client_config_for(SslMode::VerifyFull, None)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let c = client_config_for(SslMode::VerifyCa, None).unwrap().unwrap();
        let d = client_config_for(SslMode::VerifyCa, None).unwrap().unwrap();
        assert!(Arc::ptr_eq(&c, &d));
    }

    #[test]
    fn disable_none_and_require_some() {
        assert!(client_config_for(SslMode::Disable, None).unwrap().is_none());
        assert!(client_config_for(SslMode::Require, None).unwrap().is_some());
        assert!(client_config_for(SslMode::Prefer, None).unwrap().is_some());
    }

    #[test]
    fn verify_ca_ignores_only_name_mismatch() {
        let ok = ignore_name_mismatch(Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName,
        )));
        assert!(ok.is_ok());
        let ok = ignore_name_mismatch(Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForNameContext {
                expected: ServerName::try_from("localhost").unwrap(),
                presented: vec![],
            },
        )));
        assert!(ok.is_ok());
        for e in [
            rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer),
            rustls::Error::InvalidCertificate(CertificateError::Expired),
            rustls::Error::General("x".into()),
        ] {
            assert!(ignore_name_mismatch(Err(e)).is_err());
        }
        assert!(ignore_name_mismatch(Ok(ServerCertVerified::assertion())).is_ok());
    }
}
