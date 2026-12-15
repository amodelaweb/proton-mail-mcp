//! Fake Bridge servers for tests: IMAP (`fake_bridge`) and SMTP (`fake_smtp`). Never a real mail server.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;

pub mod fake_bridge;
pub mod fake_smtp;

/// A throwaway self-signed certificate for 127.0.0.1 (made at test time; nothing secret is committed).
#[derive(Clone)]
pub struct TestCertificate {
    pub cert_pem: String,
    pub cert_der: CertificateDer<'static>,
    pub key_der: Vec<u8>,
}

pub fn make_certificate() -> TestCertificate {
    let certified =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])
            .expect("test certificate");
    TestCertificate {
        cert_pem: certified.cert.pem(),
        cert_der: certified.cert.der().clone(),
        key_der: certified.signing_key.serialize_der(),
    }
}

impl TestCertificate {
    pub fn acceptor(&self) -> TlsAcceptor {
        let provider = Arc::new(pmb_core::tls::ring_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![self.cert_der.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone())),
            )
            .expect("server certificate");
        TlsAcceptor::from(Arc::new(config))
    }
}

/// Reads Bridge's bytes without the lenient stream (`simple_imap::lenient`), as a timing baseline. Process-wide.
pub fn set_lenient_bypass(on: bool) {
    crate::simple_imap::lenient::BYPASS.store(on, std::sync::atomic::Ordering::Relaxed);
}
