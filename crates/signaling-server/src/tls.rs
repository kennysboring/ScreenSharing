//! HTTPS: the certificate and key from PEM files (as certbot writes them, fullchain.pem and
//! privkey.pem), reloaded on SIGHUP, and the plain HTTP server that answers Let's Encrypt's
//! http-01 challenge from a webroot (certbot --webroot), nothing else.
//!
//! rustls with the ring provider, built here: axum-server's own helpers would pick the
//! process default provider. ALPN offers only http/1.1, which the WebSockets use.

use crate::limits::IpLimit;
use axum::{
    Router,
    extract::{Path as UrlPath, State},
    http::{StatusCode, header::CONTENT_TYPE},
    response::IntoResponse,
    routing::get,
};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use rustls::{
    ServerConfig,
    crypto::ring,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Environment variables: certificate chain and private key (PEM), and the ACME webroot.
pub const TLS_CERT_ENV: &str = "SCREENSHARING_TLS_CERT";
pub const TLS_KEY_ENV: &str = "SCREENSHARING_TLS_KEY";
pub const ACME_WEBROOT_ENV: &str = "SCREENSHARING_ACME_WEBROOT";
/// Time for a client to complete the TLS handshake.
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where the certificate and key live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsPaths {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// The TLS paths from the variables' values: both or neither (`None`: plain HTTP).
pub fn tls_paths(cert: Option<&OsStr>, key: Option<&OsStr>) -> Result<Option<TlsPaths>, String> {
    match (cert, key) {
        (None, None) => Ok(None),
        (Some(cert), Some(key)) => Ok(Some(TlsPaths {
            cert: PathBuf::from(cert),
            key: PathBuf::from(key),
        })),
        _ => Err(format!(
            "set both {TLS_CERT_ENV} and {TLS_KEY_ENV}, or neither"
        )),
    }
}

/// A rustls server config from the PEM files.
pub fn load_server_config(paths: &TlsPaths) -> Result<Arc<ServerConfig>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&paths.cert)
        .and_then(|certs| certs.collect())
        .map_err(|e| format!("certificate {}: {e}", paths.cert.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "certificate {}: no certificate",
            paths.cert.display()
        ));
    }
    // The error never quotes the key
    let key = PrivateKeyDer::from_pem_file(&paths.key).map_err(|_| {
        format!(
            "private key {}: could not read a PEM key",
            paths.key.display()
        )
    })?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS configuration: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("certificate and key: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Loads the files again into the running config. On failure the current certificate stays.
pub fn reload(config: &RustlsConfig, paths: &TlsPaths) -> Result<(), String> {
    let new = load_server_config(paths)?;
    config.reload_from_config(new);
    Ok(())
}

/// Reloads the certificate on every SIGHUP (certbot's deploy hook sends one), forever.
pub async fn reload_on_sighup(config: RustlsConfig, paths: TlsPaths) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangups = match signal(SignalKind::hangup()) {
        Ok(hangups) => hangups,
        Err(e) => {
            eprintln!("tls: cannot listen for SIGHUP, the certificate will not reload: {e}");
            return;
        }
    };
    while hangups.recv().await.is_some() {
        match reload(&config, &paths) {
            Ok(()) => eprintln!("tls: certificate reloaded"),
            Err(e) => eprintln!("tls: reload failed, keeping the current certificate: {e}"),
        }
    }
}

/// The HTTPS server on `listener`: TLS handshake within [`TLS_HANDSHAKE_TIMEOUT`], then the
/// same per-IP limit and header timeout as plain HTTP.
pub fn https_server(
    listener: std::net::TcpListener,
    config: RustlsConfig,
    limit: IpLimit,
    header_read_timeout: Duration,
) -> io::Result<axum_server::Server<std::net::SocketAddr, RustlsAcceptor<IpLimit>>> {
    let acceptor = RustlsAcceptor::new(config)
        .handshake_timeout(TLS_HANDSHAKE_TIMEOUT)
        .acceptor(limit);
    let mut server = axum_server::from_tcp(listener)?.acceptor(acceptor);
    server
        .http_builder()
        .http1()
        .header_read_timeout(header_read_timeout);
    Ok(server)
}

/// Only the http-01 challenge, from `webroot`/.well-known/acme-challenge/ (where certbot
/// --webroot writes it). Everything else is 404.
pub fn acme_router(webroot: PathBuf) -> Router {
    Router::new()
        .route("/.well-known/acme-challenge/{token}", get(acme_challenge))
        .with_state(Arc::new(webroot))
}

/// ACME tokens are base64url: no dot or slash can reach outside the directory.
fn valid_token(token: &str) -> bool {
    (1..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn acme_challenge(
    State(webroot): State<Arc<PathBuf>>,
    UrlPath(token): UrlPath<String>,
) -> Result<impl IntoResponse, StatusCode> {
    if !valid_token(&token) {
        return Err(StatusCode::NOT_FOUND);
    }
    let path: PathBuf = [
        webroot.as_path(),
        Path::new(".well-known/acme-challenge"),
        Path::new(&token),
    ]
    .iter()
    .collect();
    match tokio::fs::read(&path).await {
        Ok(body) => Ok(([(CONTENT_TYPE, "text/plain")], body)),
        Err(_) => Err(StatusCode::NOT_FOUND),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A new empty directory for one test.
    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("signaling-tls-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Ca {
        der: CertificateDer<'static>,
        issuer: Issuer<'static, KeyPair>,
    }

    fn ca() -> Ca {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let der = params.self_signed(&key).unwrap().der().clone();
        Ca {
            der,
            issuer: Issuer::new(params, key),
        }
    }

    /// Writes a certificate for `name` signed by `ca`, and its key, as PEM files in `dir`.
    fn write_cert(dir: &Path, ca: &Ca, name: &str) -> TlsPaths {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec![name.to_owned()])
            .unwrap()
            .signed_by(&key, &ca.issuer)
            .unwrap();
        let paths = TlsPaths {
            cert: dir.join("fullchain.pem"),
            key: dir.join("privkey.pem"),
        };
        fs::write(&paths.cert, cert.pem()).unwrap();
        fs::write(&paths.key, key.serialize_pem()).unwrap();
        paths
    }

    #[test]
    fn test_tls_paths_both_or_neither() {
        assert_eq!(tls_paths(None, None), Ok(None));
        assert!(tls_paths(Some(OsStr::new("/c")), None).is_err());
        assert!(tls_paths(None, Some(OsStr::new("/k"))).is_err());
        assert_eq!(
            tls_paths(Some(OsStr::new("/c")), Some(OsStr::new("/k"))),
            Ok(Some(TlsPaths {
                cert: "/c".into(),
                key: "/k".into()
            }))
        );
    }

    #[test]
    fn test_load_server_config_errors() {
        let dir = temp_dir("load");
        let ca = ca();
        let paths = write_cert(&dir, &ca, "127.0.0.1");
        let config = load_server_config(&paths).unwrap();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let missing = TlsPaths {
            cert: dir.join("missing.pem"),
            key: paths.key.clone(),
        };
        assert!(load_server_config(&missing).is_err());
        // A key that does not match the certificate
        let other = TlsPaths {
            cert: paths.cert.clone(),
            key: write_cert(&temp_dir("load-other"), &ca, "127.0.0.1").key,
        };
        assert!(load_server_config(&other).is_err());
        let garbage = dir.join("garbage.pem");
        fs::write(&garbage, "not a key").unwrap();
        let e = load_server_config(&TlsPaths {
            cert: paths.cert.clone(),
            key: garbage,
        })
        .unwrap_err();
        assert!(!e.contains("not a key"), "{e}");
    }

    /// A TLS client trusting `ca` that GETs /health from 127.0.0.1:`port`; the response or the
    /// error.
    async fn get_health(ca: &CertificateDer<'static>, port: u16) -> Result<String, String> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.clone()).unwrap();
        let config =
            rustls::ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| e.to_string())?;
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let mut tls = connector
            .connect(name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        tls.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .map_err(|e| e.to_string())?;
        let mut response = String::new();
        let _ = tls.read_to_string(&mut response).await;
        Ok(response)
    }

    #[tokio::test]
    async fn test_https_serves_and_reloads_the_certificate() {
        let dir = temp_dir("reload");
        let ca = ca();
        // First a certificate for another IP: clients connecting to 127.0.0.1 refuse it
        let paths = write_cert(&dir, &ca, "127.0.0.2");
        let config = RustlsConfig::from_config(load_server_config(&paths).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route("/health", get(|| async { "alive" }));
        let server = https_server(
            listener,
            config.clone(),
            IpLimit::only(10),
            Duration::from_secs(5),
        )
        .unwrap();
        tokio::spawn(server.serve(app.into_make_service()));

        let e = get_health(&ca.der, port).await.unwrap_err();
        assert!(e.contains("not valid for name"), "{e}");

        // certbot renews into the same files, then the deploy hook sends SIGHUP: same reload
        write_cert(&dir, &ca, "127.0.0.1");
        reload(&config, &paths).unwrap();
        let response = get_health(&ca.der, port).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("alive"), "{response}");

        // A broken renewal keeps the working certificate
        fs::write(&paths.key, "broken").unwrap();
        assert!(reload(&config, &paths).is_err());
        let response = get_health(&ca.der, port).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[test]
    fn test_valid_token() {
        assert!(valid_token("abcDEF012_-"));
        for bad in ["", "..", "../etc", "a/b", "a.b", "a%2Fb", &"a".repeat(129)] {
            assert!(!valid_token(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn test_acme_route_serves_only_challenges() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let webroot = temp_dir("acme");
        fs::create_dir_all(webroot.join(".well-known/acme-challenge")).unwrap();
        fs::write(
            webroot.join(".well-known/acme-challenge/tok_EN-1"),
            "tok_EN-1.thumbprint",
        )
        .unwrap();
        fs::write(webroot.join("secret.txt"), "do not serve").unwrap();
        let app = acme_router(webroot);
        let get = |uri: &str| {
            let app = app.clone();
            let request = Request::get(uri).body(Body::empty()).unwrap();
            async move { app.oneshot(request).await.unwrap() }
        };

        let ok = get("/.well-known/acme-challenge/tok_EN-1").await;
        assert_eq!(ok.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ok.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"tok_EN-1.thumbprint");

        for uri in [
            "/.well-known/acme-challenge/missing",
            "/.well-known/acme-challenge/..%2Fsecret.txt",
            "/.well-known/acme-challenge/../../secret.txt",
            "/secret.txt",
            "/",
            "/rooms",
        ] {
            assert_eq!(get(uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }
}
