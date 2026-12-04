//! TLS configuration and acceptor.

use crate::config::{ReplicationConfig, TlsConfig};
use crate::error::ServerError;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Loads TLS certificates and creates a TLS acceptor.
pub fn create_tls_acceptor(config: &TlsConfig) -> Result<TlsAcceptor, ServerError> {
    // Validate configuration before loading files
    let cert_path = config
        .cert_path
        .as_ref()
        .ok_or_else(|| ServerError::TlsConfig("cert_path not set".into()))?;
    let key_path = config
        .key_path
        .as_ref()
        .ok_or_else(|| ServerError::TlsConfig("key_path not set".into()))?;

    // Check mTLS config early
    if config.require_client_cert && config.client_ca_path.is_none() {
        return Err(ServerError::TlsConfig(
            "client_ca_path not set for mTLS".into(),
        ));
    }

    // Load server certificate chain
    let certs = load_certs(cert_path)?;
    let key = load_private_key(key_path)?;

    // Build server config
    let server_config = if config.require_client_cert {
        // mTLS: require and verify client certificates
        let client_ca_path = config.client_ca_path.as_ref().expect("already validated");

        let client_certs = load_certs(client_ca_path)?;
        let mut root_store = RootCertStore::empty();
        for cert in client_certs {
            root_store
                .add(cert)
                .map_err(|e| ServerError::TlsConfig(format!("invalid client CA cert: {}", e)))?;
        }

        let client_verifier = WebPkiClientVerifier::builder(Arc::new(root_store))
            .build()
            .map_err(|e| {
                ServerError::TlsConfig(format!("failed to build client verifier: {}", e))
            })?;

        rustls::ServerConfig::builder()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(certs, key)
            .map_err(|e| ServerError::TlsConfig(format!("invalid server cert/key: {}", e)))?
    } else {
        // Standard TLS: no client cert required
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| ServerError::TlsConfig(format!("invalid server cert/key: {}", e)))?
    };

    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, ServerError> {
    let file = File::open(path)
        .map_err(|e| ServerError::TlsConfig(format!("cannot open cert file {:?}: {}", path, e)))?;
    let mut reader = BufReader::new(file);

    CertificateDer::pem_reader_iter(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ServerError::TlsConfig(format!("invalid cert file {:?}: {}", path, e)))
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, ServerError> {
    let file = File::open(path)
        .map_err(|e| ServerError::TlsConfig(format!("cannot open key file {:?}: {}", path, e)))?;
    let mut reader = BufReader::new(file);

    PrivateKeyDer::from_pem_reader(&mut reader).map_err(|e| match e {
        pem::Error::NoItemsFound => {
            ServerError::TlsConfig(format!("no private key found in {:?}", path))
        }
        e => ServerError::TlsConfig(format!("invalid key file {:?}: {}", path, e)),
    })
}

/// Creates a TLS connector for a replica to connect to its primary.
/// Returns `(connector, server_name)` where `server_name` is used for SNI.
pub fn create_replication_tls_connector(
    config: &ReplicationConfig,
    server_host: &str,
) -> Result<(TlsConnector, ServerName<'static>), ServerError> {
    let client_config = if config.tls_insecure {
        build_insecure_client_config()
    } else {
        build_verifying_client_config(config.tls_ca_path.as_deref())?
    };

    let connector = TlsConnector::from(Arc::new(client_config));
    let server_name = ServerName::try_from(server_host.to_string())
        .map_err(|_| ServerError::TlsConfig(format!("invalid server name: {}", server_host)))?;

    Ok((connector, server_name))
}

fn build_verifying_client_config(
    ca_path: Option<&Path>,
) -> Result<rustls::ClientConfig, ServerError> {
    let root_store = if let Some(path) = ca_path {
        let certs = load_certs(path)?;
        let mut store = RootCertStore::empty();
        for cert in certs {
            store
                .add(cert)
                .map_err(|e| ServerError::TlsConfig(format!("invalid CA cert: {}", e)))?;
        }
        store
    } else {
        // Use system roots via webpki-roots
        let mut store = RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        store
    };

    Ok(rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth())
}

fn build_insecure_client_config() -> rustls::ClientConfig {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::UnixTime;
    use rustls::DigitallySignedStruct;

    #[derive(Debug)]
    struct InsecureVerifier;

    impl ServerCertVerifier for InsecureVerifier {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            vec![
                rustls::SignatureScheme::RSA_PKCS1_SHA256,
                rustls::SignatureScheme::RSA_PKCS1_SHA384,
                rustls::SignatureScheme::RSA_PKCS1_SHA512,
                rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
                rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
                rustls::SignatureScheme::RSA_PSS_SHA256,
                rustls::SignatureScheme::RSA_PSS_SHA384,
                rustls::SignatureScheme::RSA_PSS_SHA512,
                rustls::SignatureScheme::ED25519,
            ]
        }
    }

    rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(InsecureVerifier))
        .with_no_client_auth()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_load_invalid_cert_path() {
        let result = load_certs(Path::new("/nonexistent/cert.pem"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot open"));
    }

    #[test]
    fn test_load_invalid_key_path() {
        let result = load_private_key(Path::new("/nonexistent/key.pem"));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot open"));
    }

    #[test]
    fn test_load_empty_key_file() {
        let mut key_file = NamedTempFile::new().unwrap();
        key_file.write_all(b"not a valid key").unwrap();

        let result = load_private_key(key_file.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no private key"));
    }

    #[test]
    fn test_create_acceptor_missing_cert() {
        let config = TlsConfig {
            enabled: true,
            cert_path: None,
            key_path: Some("/some/key.pem".into()),
            require_client_cert: false,
            client_ca_path: None,
        };

        let result = create_tls_acceptor(&config);
        match result {
            Err(e) => assert!(e.to_string().contains("cert_path not set")),
            Ok(_) => panic!("expected error"),
        }
    }

    #[test]
    fn test_create_acceptor_missing_key() {
        let config = TlsConfig {
            enabled: true,
            cert_path: Some("/some/cert.pem".into()),
            key_path: None,
            require_client_cert: false,
            client_ca_path: None,
        };

        let result = create_tls_acceptor(&config);
        match result {
            Err(e) => assert!(e.to_string().contains("key_path not set")),
            Ok(_) => panic!("expected error"),
        }
    }

    #[test]
    fn test_create_acceptor_mtls_missing_ca() {
        // Note: With require_client_cert=true and cert/key paths set,
        // the function first checks for client_ca_path before loading certs.
        // But since cert_path doesn't exist, it will fail at loading first.
        // This test just verifies that an error is returned.
        let config = TlsConfig {
            enabled: true,
            cert_path: Some("/nonexistent/cert.pem".into()),
            key_path: Some("/nonexistent/key.pem".into()),
            require_client_cert: true,
            client_ca_path: None,
        };

        let result = create_tls_acceptor(&config);
        // Should fail at client_ca_path check (before trying to load certs)
        match result {
            Err(e) => assert!(e.to_string().contains("client_ca_path not set")),
            Ok(_) => panic!("expected error"),
        }
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../testdata/tls")
            .join(name)
    }

    #[test]
    fn test_load_certs_reads_every_certificate() {
        assert_eq!(load_certs(&fixture("cert.pem")).unwrap().len(), 1);
        assert_eq!(load_certs(&fixture("chain.pem")).unwrap().len(), 2);
        // Non-certificate PEM sections are skipped.
        assert_eq!(load_certs(&fixture("cert-and-key.pem")).unwrap().len(), 1);
    }

    #[test]
    fn test_load_private_key_formats() {
        assert!(matches!(
            load_private_key(&fixture("rsa-pkcs1.key")).unwrap(),
            PrivateKeyDer::Pkcs1(_)
        ));
        assert!(matches!(
            load_private_key(&fixture("rsa-pkcs8.key")).unwrap(),
            PrivateKeyDer::Pkcs8(_)
        ));
        assert!(matches!(
            load_private_key(&fixture("ec-sec1.key")).unwrap(),
            PrivateKeyDer::Sec1(_)
        ));
        // The first key is found after a certificate in the same file.
        assert!(matches!(
            load_private_key(&fixture("cert-and-key.pem")).unwrap(),
            PrivateKeyDer::Pkcs8(_)
        ));
    }

    #[test]
    fn test_load_private_key_without_key_section() {
        let err = load_private_key(&fixture("cert.pem")).unwrap_err();
        assert!(err.to_string().contains("no private key"), "{err}");
    }

    #[test]
    fn test_load_private_key_corrupt_pem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.key");
        std::fs::write(
            &path,
            "-----BEGIN PRIVATE KEY-----\n!!!not base64!!!\n-----END PRIVATE KEY-----\n",
        )
        .unwrap();
        let err = load_private_key(&path).unwrap_err();
        assert!(err.to_string().contains("invalid key file"), "{err}");
    }

    #[test]
    fn test_create_acceptor_with_real_cert_and_key() {
        for key in ["rsa-pkcs8.key", "rsa-pkcs1.key"] {
            let config = TlsConfig {
                enabled: true,
                cert_path: Some(fixture("cert.pem")),
                key_path: Some(fixture(key)),
                require_client_cert: true,
                client_ca_path: Some(fixture("chain.pem")),
            };
            assert!(create_tls_acceptor(&config).is_ok(), "key {key}");
        }
    }
}
