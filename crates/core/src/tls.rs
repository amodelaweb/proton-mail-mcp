//! Bridge presents a self-signed certificate made for localhost, so a connection to 127.0.0.1, localhost or ::1
//! skips verification unless a certificate is pinned. A Bridge reached by another name needs the user to say so:
//! either trust specific host names, or pin Bridge's exported certificate.
//!
//! `client_config_for` builds the rustls `ClientConfig` IMAP and SMTP connect with. Handshake signatures are checked
//! in every mode, so even an unverified connection is bound to the key the server presented.

use std::fmt;
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use serde::{Deserialize, Serialize};

use crate::types::ProtonRuntimeConfig;

pub fn is_local_bridge_host(host: &str) -> bool {
    let normalized = host.trim().to_lowercase();
    matches!(normalized.as_str(), "127.0.0.1" | "localhost" | "::1")
}

/// A comma-separated list of host names, trimmed and lowercased, without empty entries.
pub fn parse_host_list(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(',')
        .map(|entry| entry.trim().to_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    VerifiedPinned,
    UnverifiedLoopback,
    UnverifiedListed,
    System,
}

impl TlsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedPinned => "verified-pinned",
            Self::UnverifiedLoopback => "unverified-loopback",
            Self::UnverifiedListed => "unverified-listed",
            Self::System => "system",
        }
    }
}

impl fmt::Display for TlsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn is_listed(host: &str, runtime: Option<&ProtonRuntimeConfig>) -> bool {
    let normalized = host.trim().to_lowercase();
    runtime
        .and_then(|r| r.tls_insecure_hosts.as_ref())
        .is_some_and(|hosts| hosts.contains(&normalized))
}

fn ca_file(runtime: Option<&ProtonRuntimeConfig>) -> Option<&str> {
    runtime
        .and_then(|r| r.tls_ca_file.as_deref())
        .filter(|path| !path.is_empty())
}

/// How the certificate of `host` is checked, for status output. Same order as `client_config_for`: a listed host,
/// then the pin (on loopback too, so another program on Bridge's port cannot get the password), then loopback.
pub fn tls_mode_for(host: &str, runtime: Option<&ProtonRuntimeConfig>) -> TlsMode {
    if is_listed(host, runtime) {
        TlsMode::UnverifiedListed
    } else if ca_file(runtime).is_some() {
        TlsMode::VerifiedPinned
    } else if is_local_bridge_host(host) {
        TlsMode::UnverifiedLoopback
    } else {
        TlsMode::System
    }
}

pub const CERTIFICATE_HINT: &str = "Bridge's certificate is not trusted. Bridge presents a self-signed certificate made for localhost, which is accepted without verification for 127.0.0.1, localhost and ::1 only while PROTONMAIL_TLS_CA_FILE is unset. With it set, every host has to present exactly that certificate: export Bridge's certificate again if it changed, and check that no other program listens on Bridge's port. For another host name (another container, another machine) set PROTONMAIL_TLS_CA_FILE to Bridge's exported certificate, or list the host in PROTONMAIL_TLS_INSECURE_HOSTS.";

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("{source}, open '{path}'")]
    ReadCaFile {
        path: String,
        source: std::io::Error,
    },
    #[error("PROTONMAIL_TLS_CA_FILE ({path}) holds no PEM certificate")]
    NoCertificate { path: String },
    #[error("TLS setup failed: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("TLS setup failed: {0}")]
    Verifier(#[from] rustls::client::VerifierBuilderError),
}

#[derive(Debug)]
enum Check {
    AcceptAny,
    /// The end-entity certificate must equal one of these byte for byte; the name is not checked, because the pinned
    /// certificate is the identity (Bridge's is made for localhost and is a CA certificate, which webpki refuses as
    /// an end entity).
    Pinned(Vec<CertificateDer<'static>>),
}

#[derive(Debug)]
struct BridgeVerifier {
    check: Check,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for BridgeVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match &self.check {
            Check::AcceptAny => Ok(ServerCertVerified::assertion()),
            Check::Pinned(pins) if pins.iter().any(|pin| pin.as_ref() == end_entity.as_ref()) => {
                Ok(ServerCertVerified::assertion())
            }
            Check::Pinned(_) => Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer,
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn read_pins(path: &str) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let bytes = std::fs::read(path).map_err(|source| TlsError::ReadCaFile {
        path: path.to_owned(),
        source,
    })?;
    let pins: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&bytes)
        .filter_map(Result::ok)
        .collect();
    if pins.is_empty() {
        return Err(TlsError::NoCertificate {
            path: path.to_owned(),
        });
    }
    Ok(pins)
}

/// The crypto provider every TLS connection uses.
// ring is the workspace's provider (research/mail-mime-smtp.md); rustls deprecated it for lacking post-quantum key
// exchange, which a Bridge on this machine or the local network does not need.
#[allow(deprecated)]
pub fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Makes ring the process-wide default provider, for TLS clients that take the default (reqwest's HTTPS). Safe to
/// call more than once: a provider already installed stays.
pub fn install_default_provider() {
    let _ = ring_provider().install_default();
}

/// The rustls client configuration for a connection to `host`, checking its certificate as `tls_mode_for` says.
pub fn client_config_for(
    host: &str,
    runtime: Option<&ProtonRuntimeConfig>,
) -> Result<Arc<ClientConfig>, TlsError> {
    let provider = Arc::new(ring_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let check = match tls_mode_for(host, runtime) {
        TlsMode::UnverifiedListed | TlsMode::UnverifiedLoopback => Check::AcceptAny,
        TlsMode::VerifiedPinned => Check::Pinned(read_pins(ca_file(runtime).unwrap_or_default())?),
        TlsMode::System => {
            let roots = RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let verifier =
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
            return Ok(Arc::new(
                builder.with_webpki_verifier(verifier).with_no_client_auth(),
            ));
        }
    };
    let verifier = Arc::new(BridgeVerifier { check, provider });
    Ok(Arc::new(
        builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth(),
    ))
}

/// Whether an error from a TLS connection means the certificate was refused (show `CERTIFICATE_HINT`).
pub fn is_certificate_error(error: &rustls::Error) -> bool {
    matches!(error, rustls::Error::InvalidCertificate(_))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rustls::{ClientConnection, ServerConfig, ServerConnection};

    use super::*;

    fn runtime(ca: Option<&str>, insecure: &[&str]) -> ProtonRuntimeConfig {
        ProtonRuntimeConfig {
            tls_ca_file: ca.map(str::to_owned),
            tls_insecure_hosts: Some(insecure.iter().map(|h| (*h).to_owned()).collect()),
            ..ProtonRuntimeConfig::default()
        }
    }

    #[test]
    fn tls_mode_for_names_the_check() {
        let pinned = runtime(Some("/nonexistent/bridge.pem"), &[]);
        let none = runtime(None, &[]);
        for host in ["127.0.0.1", "localhost", "::1"] {
            assert_eq!(tls_mode_for(host, Some(&none)), TlsMode::UnverifiedLoopback);
            assert_eq!(tls_mode_for(host, None), TlsMode::UnverifiedLoopback);
            assert_eq!(tls_mode_for(host, Some(&pinned)), TlsMode::VerifiedPinned);
        }
        assert_eq!(tls_mode_for("bridge.lan", Some(&none)), TlsMode::System);
        assert_eq!(
            tls_mode_for("bridge.lan", Some(&pinned)),
            TlsMode::VerifiedPinned
        );
        let listed = runtime(Some("/nonexistent/bridge.pem"), &["bridge.lan"]);
        assert_eq!(
            tls_mode_for(" Bridge.LAN ", Some(&listed)),
            TlsMode::UnverifiedListed
        );
        assert_eq!(parse_host_list(Some(" A.lan, ,b ")), ["a.lan", "b"]);
        assert_eq!(
            serde_json::to_string(&TlsMode::UnverifiedListed)
                .ok()
                .as_deref(),
            Some("\"unverified-listed\"")
        );
    }

    struct Cert {
        pem: String,
        der: CertificateDer<'static>,
        key: rustls::pki_types::PrivateKeyDer<'static>,
    }

    fn make_cert() -> Cert {
        let certified =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("test certificate");
        Cert {
            pem: certified.cert.pem(),
            der: certified.cert.der().clone(),
            key: rustls::pki_types::PrivateKeyDer::Pkcs8(
                certified.signing_key.serialize_der().into(),
            ),
        }
    }

    // Runs a handshake in memory; Ok when the client accepted the server's certificate.
    fn handshake(
        client: Arc<ClientConfig>,
        host: &str,
        server_cert: &Cert,
    ) -> Result<(), rustls::Error> {
        let provider = Arc::new(ring_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![server_cert.der.clone()], server_cert.key.clone_key())?;
        let name = ServerName::try_from(host.to_owned())
            .map_err(|_| rustls::Error::General("name".into()))?;
        let mut client = ClientConnection::new(client, name)?;
        let mut server = ServerConnection::new(Arc::new(server_config))?;
        for _ in 0..10 {
            let mut buffer = Vec::new();
            client
                .write_tls(&mut buffer)
                .map_err(|e| rustls::Error::General(e.to_string()))?;
            server
                .read_tls(&mut buffer.as_slice())
                .map_err(|e| rustls::Error::General(e.to_string()))?;
            server.process_new_packets()?;
            let mut back = Vec::new();
            server
                .write_tls(&mut back)
                .map_err(|e| rustls::Error::General(e.to_string()))?;
            client
                .read_tls(&mut back.as_slice())
                .map_err(|e| rustls::Error::General(e.to_string()))?;
            client.process_new_packets()?;
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
        }
        Err(rustls::Error::General("handshake did not finish".into()))
    }

    #[test]
    fn pinned_certificate_must_match_byte_for_byte_on_every_host() {
        let bridge = make_cert();
        let other = make_cert();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("bridge.pem");
        std::fs::File::create(&path)
            .and_then(|mut f| f.write_all(bridge.pem.as_bytes()))
            .expect("write pem");
        let pinned = runtime(path.to_str(), &[]);
        for host in ["127.0.0.1", "localhost", "bridge.lan"] {
            let config = client_config_for(host, Some(&pinned)).expect("config");
            assert!(handshake(config.clone(), host, &bridge).is_ok(), "{host}");
            let refused = handshake(config, host, &other).expect_err("other certificate");
            assert!(is_certificate_error(&refused), "{refused:?}");
        }
        // A listed host stays unverified: the user asked for that.
        let listed = runtime(path.to_str(), &["127.0.0.1"]);
        assert!(
            handshake(
                client_config_for("127.0.0.1", Some(&listed)).expect("config"),
                "127.0.0.1",
                &other
            )
            .is_ok()
        );
    }

    #[test]
    fn loopback_is_unverified_without_a_pin_and_other_hosts_use_system_roots() {
        let cert = make_cert();
        assert!(
            handshake(
                client_config_for("localhost", None).expect("config"),
                "localhost",
                &cert
            )
            .is_ok()
        );
        let system = client_config_for("bridge.lan", None).expect("config");
        assert!(handshake(system, "bridge.lan", &cert).is_err());
    }

    #[test]
    fn a_missing_or_empty_ca_file_is_an_error() {
        let missing = runtime(Some("/nonexistent/bridge.pem"), &[]);
        assert!(matches!(
            client_config_for("localhost", Some(&missing)),
            Err(TlsError::ReadCaFile { .. })
        ));
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("bridge.pem");
        std::fs::write(&path, "PEM").expect("write");
        let empty = runtime(path.to_str(), &[]);
        assert!(matches!(
            client_config_for("localhost", Some(&empty)),
            Err(TlsError::NoCertificate { .. })
        ));
    }
}
