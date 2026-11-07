//! The client TLS configuration for the signaling server (https:// and wss://): rustls with the
//! ring provider and Mozilla's root certificates (webpki-roots), which include ISRG Root X1, the
//! root of Let's Encrypt certificates, IP address ones included. The same config serves reqwest
//! and the WebSocket, so both trust exactly the same roots.

use rustls::{ClientConfig, RootCertStore, crypto::ring, pki_types::CertificateDer};
use std::sync::Arc;

/// The config, trusting the public roots plus `extra_roots` (only tests pass any).
pub fn client_config(extra_roots: &[CertificateDer<'static>]) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in extra_roots {
        roots
            .add(cert.clone())
            .map_err(|e| format!("TLS root certificate: {e}"))?;
    }
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS configuration: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
