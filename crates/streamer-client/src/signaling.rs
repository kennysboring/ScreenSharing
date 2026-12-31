//! Talks to the signaling server: creates and closes the room and opens the host WebSocket, over TLS
//! (https and wss) unless the server is on this machine or the local network.

use crate::trouble::{Kind, Trouble};
use common::{CreateRoomResponse, Refusal, Refused, VERSION_HEADER, secret::Secret};
use reqwest::{
    Client, StatusCode, Url,
    header::{AUTHORIZATION, HeaderValue},
};
use rustls::ClientConfig;
use std::{net::IpAddr, sync::Arc};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{self, client::IntoClientRequest, handshake::client::Request},
};

/// Where the signaling server is. `https://host[:port]` uses TLS for everything (https and
/// wss). `host:port` or `http://host:port` uses none, and is only accepted for a loopback or
/// private IP address: the room secret and the host token travel in the clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAddr {
    pub tls: bool,
    /// `host` or `host:port`, IPv6 in brackets
    pub authority: String,
}

impl ServerAddr {
    /// Its name, without the port.
    pub fn host(&self) -> &str {
        match self.authority.rsplit_once(':') {
            Some((host, port)) if port.parse::<u16>().is_ok() => host,
            _ => &self.authority,
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let with_scheme = if text.contains("://") {
            text.to_owned()
        } else {
            format!("http://{text}")
        };
        let url = Url::parse(&with_scheme).map_err(|e| format!("server address {text:?}: {e}"))?;
        let tls = match url.scheme() {
            "https" => true,
            "http" => false,
            other => {
                return Err(format!(
                    "server address {text:?}: use https:// (not {other}://)"
                ));
            }
        };
        if !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(format!(
                "server address {text:?}: give only the host and port"
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| format!("server address {text:?} has no host"))?;
        if host == "localhost" {
            return Err("Use 127.0.0.1 instead of localhost".to_owned());
        }
        if !tls && !is_local(host) {
            return Err(format!(
                "server address {text:?}: without TLS only a loopback or private IP is accepted \
                 (the room secret would travel in the clear); use https://"
            ));
        }
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        Ok(Self { tls, authority })
    }

    fn http_scheme(&self) -> &'static str {
        if self.tls { "https" } else { "http" }
    }

    pub fn rooms_url(&self) -> String {
        format!("{}://{}/rooms", self.http_scheme(), self.authority)
    }

    /// The page viewers open.
    pub fn room_link(&self, room_id: &str) -> String {
        format!("{}://{}/room/{room_id}", self.http_scheme(), self.authority)
    }

    fn ws_host_url(&self, room_id: &str) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        format!("{scheme}://{}/ws/host/{room_id}", self.authority)
    }
}

/// A loopback, private or link-local IP address (IPv6 in brackets).
fn is_local(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
        Err(_) => false,
    }
}

/// The HTTP client: with the TLS config for an https server.
pub fn http_client(tls: Option<&Arc<ClientConfig>>) -> Result<Client, String> {
    let builder = Client::builder();
    let builder = match tls {
        Some(config) => builder.use_preconfigured_tls(ClientConfig::clone(config)),
        None => builder,
    };
    builder.build().map_err(|e| format!("HTTP client: {e}"))
}

/// Opens the host WebSocket, over TLS with `tls` for a wss:// request.
pub async fn connect_host(
    request: Request,
    tls: Option<&Arc<ClientConfig>>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, tungstenite::Error> {
    let connector = tls.map(|config| Connector::Rustls(Arc::clone(config)));
    connect_async_tls_with_config(request, None, false, connector)
        .await
        .map(|(stream, _)| stream)
}

/// A failed host WebSocket connection, for the terminal. tungstenite's "unable to connect"
/// carries the whole URL, which holds the room id: that case gets a fixed message.
pub fn connect_error(e: &tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Url(_) => "could not connect to the signaling server".to_owned(),
        tungstenite::Error::Http(response) => format!(
            "Server rejected the WebSocket handshake. HTTP status: {}",
            response.status()
        ),
        other => format!("WebSocket connection failed: {other}"),
    }
}

pub fn build_ws_request(server: &ServerAddr, room: &CreateRoomResponse) -> Result<Request, String> {
    let mut request = server
        .ws_host_url(&room.room_id)
        .into_client_request()
        .map_err(|e| format!("Failed to create WebSocket request: {e}"))?;

    let mut authorization_value = HeaderValue::from_str(&format!("Bearer {}", room.host_token))
        .map_err(|_| "Invalid Authorization: Bearer <token>".to_string())?;
    // Debug of the request then shows the header as "Sensitive", not the token
    authorization_value.set_sensitive(true);

    request
        .headers_mut()
        .insert(AUTHORIZATION, authorization_value);

    Ok(request)
}

/// Of this program, as the server is told.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Creates a room, authenticated with the room secret if there is one (reqwest marks the header
/// sensitive). The future holds all it needs: it can be a task of its own.
pub fn create_room(
    client: &Client,
    url: &str,
    room_secret: Option<&Secret>,
) -> impl Future<Output = Result<CreateRoomResponse, Trouble>> + Send + use<> {
    let request = client.post(url).header(VERSION_HEADER, VERSION);
    let request = match room_secret {
        Some(secret) => request.bearer_auth(secret.expose()),
        None => request,
    };
    let with_secret = room_secret.is_some();
    async move { created(request.send().await, with_secret).await }
}

async fn created(
    answer: reqwest::Result<reqwest::Response>,
    with_secret: bool,
) -> Result<CreateRoomResponse, Trouble> {
    let silent = |why| Trouble::new(Kind::ServerSilent, why);
    let response = match answer {
        Ok(response) => response,
        Err(e) => return Err(silent(format!("Server is not responding. Error: {e}"))),
    };

    let status = response.status();
    if status == StatusCode::OK {
        let room = response.json::<CreateRoomResponse>().await;
        return room.map_err(|e| silent(format!("Error: {e}")));
    }
    let said = response.json::<Refused>().await.ok();
    let why = said.map(|said| said.refused).or(match status {
        // Servers of before say no more than this
        StatusCode::SERVICE_UNAVAILABLE => Some(Refusal::Full),
        StatusCode::UNAUTHORIZED if with_secret => Some(Refusal::PasswordWrong),
        StatusCode::UNAUTHORIZED => Some(Refusal::PasswordNeeded),
        StatusCode::FORBIDDEN => Some(Refusal::Blocked),
        // Too many requests of any kind
        StatusCode::TOO_MANY_REQUESTS => Some(Refusal::TooManyRooms),
        StatusCode::UPGRADE_REQUIRED => Some(Refusal::OldVersion),
        _ => None,
    });
    Err(match why {
        Some(why) => refused(why),
        None => silent(format!("Error: unexpected status: {status}")),
    })
}

fn refused(why: Refusal) -> Trouble {
    match why {
        Refusal::Full => Trouble::new(Kind::ServerFull, "all rooms are full, try again later"),
        Refusal::TooManyRooms => Trouble::new(
            Kind::TooManyRooms,
            "this address made too many rooms in a short time, or has too many open: try again in \
             some minutes",
        ),
        Refusal::Blocked => Trouble::new(Kind::Blocked, "the server blocked this address"),
        Refusal::OldVersion => Trouble::new(
            Kind::OldVersion,
            format!("this program is version {VERSION}, and the server takes only newer ones"),
        ),
        Refusal::PasswordNeeded => Trouble::new(
            Kind::PasswordNeeded,
            "the server wants the room secret, and none was given (401)",
        ),
        Refusal::PasswordWrong => Trouble::new(
            Kind::ServerRefused,
            "the server refused the room secret (401): check SCREENSHARING_ROOM_SECRET or \
             SCREENSHARING_ROOM_SECRET_FILE",
        ),
    }
}

/// The host's WebSocket.
pub type Line = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Where rooms are made.
#[derive(Clone)]
pub struct Access {
    client: Client,
    server: ServerAddr,
    tls: Option<Arc<ClientConfig>>,
}

impl Access {
    pub fn new(server: &ServerAddr) -> Result<Self, String> {
        // https and wss share one TLS config (public roots only)
        let tls = if server.tls {
            Some(crate::tls::client_config(&[])?)
        } else {
            None
        };
        Ok(Self {
            client: http_client(tls.as_ref())?,
            server: server.clone(),
            tls,
        })
    }

    /// Makes a room. The future holds all it needs, as [`create_room`]'s.
    pub fn new_room(
        &self,
        room_secret: Option<&Secret>,
    ) -> impl Future<Output = Result<OpenRoom, Trouble>> + Send + use<> {
        let creating = create_room(&self.client, &self.server.rooms_url(), room_secret);
        let access = self.clone();
        async move {
            let room = creating.await?;
            Ok(OpenRoom { access, room })
        }
    }
}

/// Why the host has no WebSocket on its room.
#[derive(Debug, PartialEq, Eq)]
pub enum NoLine {
    /// The server does not know the room, or not as ours: it started again, or the room's time ran
    /// out
    Gone,
    /// It is over: the administrator closed the room, or blocked this address
    Over(Kind),
    /// Anything else, for the terminal: it may work later
    Failed(String),
}

/// A room on the server, for its host to go to and to close.
#[derive(Clone)]
pub struct OpenRoom {
    access: Access,
    room: CreateRoomResponse,
}

impl OpenRoom {
    /// The page viewers open.
    pub fn link(&self) -> String {
        self.access.server.room_link(&self.room.room_id)
    }

    /// Opens the host's WebSocket.
    pub async fn connect(&self) -> Result<Line, NoLine> {
        let request = build_ws_request(&self.access.server, &self.room).map_err(NoLine::Failed)?;
        connect_host(request, self.access.tls.as_ref())
            .await
            .map_err(|e| {
                let status = match &e {
                    tungstenite::Error::Http(answer) => Some(answer.status()),
                    _ => None,
                };
                match status {
                    Some(StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED) => NoLine::Gone,
                    Some(StatusCode::GONE) => NoLine::Over(Kind::RoomEnded),
                    Some(StatusCode::FORBIDDEN) => NoLine::Over(Kind::Blocked),
                    _ => NoLine::Failed(connect_error(&e)),
                }
            })
    }

    /// Asks the server to close the room, and says whether the room is known to be gone. A server
    /// from before this answers 404 too: it closes the room some minutes after the host leaves.
    pub async fn close(&self) -> bool {
        let url = format!("{}/{}", self.access.server.rooms_url(), self.room.room_id);
        let request = self
            .access
            .client
            .delete(url)
            .bearer_auth(&self.room.host_token);
        // Never printed: an error carries the URL, with the room id
        request.send().await.is_ok_and(|answer| {
            answer.status().is_success() || answer.status() == StatusCode::NOT_FOUND
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn addr(text: &str) -> ServerAddr {
        ServerAddr::parse(text).expect("valid address")
    }

    #[test]
    fn test_connect_error_never_shows_the_url() {
        use tungstenite::error::UrlError;
        let e = tungstenite::Error::Url(UrlError::UnableToConnect(
            "wss://203.0.113.7/ws/host/room-abc-123".to_owned(),
        ));
        assert!(e.to_string().contains("room-abc-123"), "the raw error does");
        let text = connect_error(&e);
        assert!(!text.contains("room-abc-123"), "{text}");
    }

    #[test]
    fn test_server_addr_rejects_localhost() {
        for text in ["localhost:3000", "http://localhost", "https://localhost"] {
            assert_eq!(
                ServerAddr::parse(text),
                Err("Use 127.0.0.1 instead of localhost".to_owned())
            );
        }
    }

    #[test]
    fn test_server_addr_plain_only_for_local_ips() {
        for (text, authority) in [
            ("127.0.0.1:3000", "127.0.0.1:3000"),
            ("http://192.168.1.100:8080", "192.168.1.100:8080"),
            ("10.1.2.3:3000", "10.1.2.3:3000"),
            ("172.20.0.5", "172.20.0.5"),
            ("[::1]:3000", "[::1]:3000"),
            ("http://[fd00::1]:3000/", "[fd00::1]:3000"),
        ] {
            assert_eq!(
                addr(text),
                ServerAddr {
                    tls: false,
                    authority: authority.to_owned()
                },
                "{text}"
            );
        }
        for text in [
            "203.0.113.7:3000",
            "http://203.0.113.7",
            "screensharing.example.com:443",
            "http://[2001:db8::1]:3000",
            "100.64.0.1:3000",
        ] {
            let e = ServerAddr::parse(text).unwrap_err();
            assert!(e.contains("use https://"), "{text}: {e}");
        }
    }

    #[test]
    fn test_server_addr_https() {
        let a = addr("https://203.0.113.7");
        assert_eq!(
            a,
            ServerAddr {
                tls: true,
                authority: "203.0.113.7".to_owned()
            }
        );
        assert_eq!(a.rooms_url(), "https://203.0.113.7/rooms");
        assert_eq!(a.room_link("r1"), "https://203.0.113.7/room/r1");
        assert_eq!(a.ws_host_url("r1"), "wss://203.0.113.7/ws/host/r1");
        assert_eq!(
            addr("https://example.com:8443").ws_host_url("r1"),
            "wss://example.com:8443/ws/host/r1"
        );
        let plain = addr("127.0.0.1:3000");
        assert_eq!(plain.rooms_url(), "http://127.0.0.1:3000/rooms");
        assert_eq!(plain.ws_host_url("r1"), "ws://127.0.0.1:3000/ws/host/r1");
    }

    #[test]
    fn test_server_addr_rejects_anything_but_host_and_port() {
        for text in [
            "ftp://127.0.0.1",
            "https://user:pw@203.0.113.7",
            "https://203.0.113.7/rooms",
            "https://203.0.113.7/?x=1",
            "https://203.0.113.7/#x",
            "invalid uri with spaces:80",
            "",
        ] {
            assert!(ServerAddr::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn test_build_ws_request_success() {
        let room = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "token-xyz-456".to_string(),
        };

        let req =
            build_ws_request(&addr("127.0.0.1:3000"), &room).expect("should build ws request");

        assert_eq!(
            req.uri().to_string(),
            "ws://127.0.0.1:3000/ws/host/room-abc-123"
        );
        assert_eq!(
            req.headers().get(AUTHORIZATION),
            Some(&HeaderValue::from_static("Bearer token-xyz-456"))
        );
    }

    #[test]
    fn test_build_ws_request_debug_hides_the_token() {
        let room = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "token-xyz-456".to_string(),
        };
        let req =
            build_ws_request(&addr("127.0.0.1:3000"), &room).expect("should build ws request");
        assert!(req.headers()[AUTHORIZATION].is_sensitive());
        let text = format!("{req:?}");
        assert!(!text.contains("token-xyz-456"), "{text}");
    }

    #[test]
    fn test_build_ws_request_invalid_token() {
        let room = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "invalid\ntoken\r\n".to_string(),
        };

        let result = build_ws_request(&addr("127.0.0.1:3000"), &room);
        assert_eq!(
            result.err(),
            Some("Invalid Authorization: Bearer <token>".to_string())
        );
    }

    async fn spawn_mock_http_server(
        status_line: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("should bind mock server");
        let addr = listener.local_addr().expect("should get local address");
        let url = format!("http://{addr}/rooms");

        // Returns the request it received (its head is enough for the tests)
        let handle = tokio::spawn(async move {
            let mut request = String::new();
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            request
        });

        (url, handle)
    }

    const SECRET: &str = "test-room-secret-0123456789abcdefghij";

    fn secret() -> Secret {
        Secret::new(SECRET.to_owned()).unwrap()
    }

    #[tokio::test]
    async fn test_create_room_sends_the_secret_as_bearer() {
        let (url, handle) = spawn_mock_http_server(
            "200 OK",
            "application/json",
            r#"{"roomId":"room-123","hostToken":"token-456"}"#,
        )
        .await;
        let client = Client::new();
        assert!(create_room(&client, &url, Some(&secret())).await.is_ok());
        let request = handle.await.unwrap().to_ascii_lowercase();
        assert!(request.starts_with("post /rooms "), "{request}");
        assert!(
            request.contains(&format!("authorization: bearer {SECRET}")),
            "{request}"
        );
    }

    #[tokio::test]
    async fn test_create_room_refused_secret_401() {
        let (url, _handle) = spawn_mock_http_server("401 Unauthorized", "text/plain", "").await;
        let client = Client::new();
        let e = create_room(&client, &url, Some(&secret()))
            .await
            .unwrap_err();
        assert_eq!(e.kind, Kind::ServerRefused);
        let e = e.detail;
        assert!(e.contains("refused the room secret"), "{e}");
        assert!(!e.contains(SECRET));
    }

    /// What each server says, today's and the ones of before, which say nothing but the status.
    #[tokio::test]
    async fn test_each_refusal_has_its_reason() {
        use Kind::*;
        for (status, body, with, without) in [
            ("503 X", r#"{"refused":"full"}"#, ServerFull, ServerFull),
            ("503 X", "", ServerFull, ServerFull),
            (
                "429 X",
                r#"{"refused":"tooManyRooms"}"#,
                TooManyRooms,
                TooManyRooms,
            ),
            ("429 X", "", TooManyRooms, TooManyRooms),
            ("403 X", r#"{"refused":"blocked"}"#, Blocked, Blocked),
            ("403 X", "", Blocked, Blocked),
            (
                "426 X",
                r#"{"refused":"oldVersion"}"#,
                OldVersion,
                OldVersion,
            ),
            (
                "401 X",
                r#"{"refused":"passwordWrong"}"#,
                ServerRefused,
                ServerRefused,
            ),
            (
                "401 X",
                r#"{"refused":"passwordNeeded"}"#,
                PasswordNeeded,
                PasswordNeeded,
            ),
            ("401 X", "", ServerRefused, PasswordNeeded),
            // One that this program does not know
            ("503 X", r#"{"refused":"tomorrow"}"#, ServerFull, ServerFull),
            (
                "418 X",
                r#"{"refused":"tomorrow"}"#,
                ServerSilent,
                ServerSilent,
            ),
        ] {
            for (secret, kind) in [(Some(secret()), with), (None, without)] {
                let (url, handle) = spawn_mock_http_server(status, "application/json", body).await;
                let made = create_room(&Client::new(), &url, secret.as_ref()).await;
                assert_eq!(made.unwrap_err().kind, kind, "{status} {body}");
                let request = handle.await.unwrap().to_ascii_lowercase();
                assert!(request.contains(&format!("screensharing-version: {VERSION}")));
                assert_eq!(request.contains("authorization"), secret.is_some());
            }
        }
        assert!(common::Version::parse(VERSION) >= Some(common::Version(0, 2, 0)));
    }

    #[tokio::test]
    async fn test_create_room_success_200_ok() {
        let (url, _handle) = spawn_mock_http_server(
            "200 OK",
            "application/json",
            r#"{"roomId":"room-123","hostToken":"token-456"}"#,
        )
        .await;

        let client = Client::new();
        let result = create_room(&client, &url, Some(&secret())).await;

        assert_eq!(
            result.unwrap(),
            CreateRoomResponse {
                room_id: "room-123".to_string(),
                host_token: "token-456".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn test_create_room_service_unavailable_503() {
        let (url, _handle) =
            spawn_mock_http_server("503 Service Unavailable", "text/plain", "").await;

        let client = Client::new();
        let result = create_room(&client, &url, Some(&secret())).await;

        let full = Trouble::new(Kind::ServerFull, "all rooms are full, try again later");
        assert_eq!(result.unwrap_err(), full);
    }

    #[tokio::test]
    async fn test_create_room_unexpected_status_404() {
        let (url, _handle) = spawn_mock_http_server("404 Not Found", "text/plain", "").await;

        let client = Client::new();
        let result = create_room(&client, &url, Some(&secret())).await;

        assert_eq!(
            result.unwrap_err().detail,
            "Error: unexpected status: 404 Not Found"
        );
    }

    #[tokio::test]
    async fn test_create_room_invalid_json_body() {
        let (url, _handle) =
            spawn_mock_http_server("200 OK", "application/json", "not-valid-json").await;

        let client = Client::new();
        let result = create_room(&client, &url, Some(&secret())).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().detail.starts_with("Error: "));
    }

    #[tokio::test]
    async fn test_create_room_connection_failure() {
        let client = Client::new();
        // Connect to a port that nothing is listening on
        let result = create_room(&client, "http://127.0.0.1:1/rooms", Some(&secret())).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .detail
                .starts_with("Server is not responding. Error: ")
        );
    }

    /// A test CA, a server certificate signed by it, and local TLS servers.
    mod tls_server {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        pub struct Pki {
            pub ca: CertificateDer<'static>,
            cert: CertificateDer<'static>,
            key: PrivateKeyDer<'static>,
        }

        /// A new CA and a server certificate for `names` (IP addresses become IP SANs).
        pub fn pki(names: &[&str]) -> Pki {
            let ca_key = KeyPair::generate().unwrap();
            let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca = ca_params.self_signed(&ca_key).unwrap();
            let issuer = Issuer::new(ca_params, ca_key);
            let key = KeyPair::generate().unwrap();
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let cert = CertificateParams::new(names)
                .unwrap()
                .signed_by(&key, &issuer)
                .unwrap();
            Pki {
                ca: ca.der().clone(),
                cert: cert.der().clone(),
                key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            }
        }

        fn acceptor(pki: &Pki) -> tokio_rustls::TlsAcceptor {
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.cert.clone()], pki.key.clone_key())
            .unwrap();
            tokio_rustls::TlsAcceptor::from(Arc::new(config))
        }

        /// An HTTPS server on 127.0.0.1 answering one request with a room. Returns its port
        /// and the request it got (empty if the TLS handshake failed).
        pub async fn https(pki: &Pki) -> (u16, tokio::task::JoinHandle<String>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = acceptor(pki);
            let handle = tokio::spawn(async move {
                let Ok((socket, _)) = listener.accept().await else {
                    return String::new();
                };
                let Ok(mut tls) = acceptor.accept(socket).await else {
                    return String::new();
                };
                let mut buf = [0u8; 4096];
                let n = tls.read(&mut buf).await.unwrap_or(0);
                let body = r#"{"roomId":"room-1","hostToken":"token-1"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(response.as_bytes()).await;
                let _ = tls.shutdown().await;
                String::from_utf8_lossy(&buf[..n]).into_owned()
            });
            (port, handle)
        }

        /// A WSS server on 127.0.0.1 that sends "hello" to the first client.
        pub async fn wss(pki: &Pki) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = acceptor(pki);
            tokio::spawn(async move {
                use futures_util::SinkExt;
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let Ok(tls) = acceptor.accept(socket).await else {
                    return;
                };
                if let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await {
                    let _ = ws
                        .send(tokio_tungstenite::tungstenite::Message::text("hello"))
                        .await;
                }
            });
            port
        }
    }

    /// The error and all its sources, to see why a connection failed.
    fn error_chain(e: &dyn std::error::Error) -> String {
        let mut text = e.to_string();
        let mut source = e.source();
        while let Some(s) = source {
            text.push_str(" / ");
            text.push_str(&s.to_string());
            source = s.source();
        }
        text
    }

    #[tokio::test]
    async fn test_https_create_room_with_an_ip_certificate() {
        let pki = tls_server::pki(&["127.0.0.1"]);
        let (port, server) = tls_server::https(&pki).await;
        let config = crate::tls::client_config(std::slice::from_ref(&pki.ca)).unwrap();
        let client = http_client(Some(&config)).unwrap();
        let url = addr(&format!("https://127.0.0.1:{port}")).rooms_url();
        let room = create_room(&client, &url, Some(&secret())).await.unwrap();
        assert_eq!(room.room_id, "room-1");
        let request = server.await.unwrap().to_ascii_lowercase();
        assert!(
            request.contains(&format!("authorization: bearer {SECRET}")),
            "{request}"
        );
    }

    /// Connects to an HTTPS server with `server_names` in its certificate, trusting its CA
    /// when `trust_ca`; returns the failure.
    async fn https_failure(server_names: &[&str], trust_ca: bool) -> String {
        let pki = tls_server::pki(server_names);
        let (port, _server) = tls_server::https(&pki).await;
        let roots = if trust_ca {
            vec![pki.ca.clone()]
        } else {
            vec![]
        };
        let config = crate::tls::client_config(&roots).unwrap();
        let client = http_client(Some(&config)).unwrap();
        let e = client
            .post(format!("https://127.0.0.1:{port}/rooms"))
            .send()
            .await
            .expect_err("the certificate should be refused");
        error_chain(&e)
    }

    #[tokio::test]
    async fn test_https_refuses_a_certificate_for_another_ip() {
        let e = https_failure(&["127.0.0.2"], true).await;
        assert!(e.contains("invalid peer certificate"), "{e}");
        assert!(e.contains("not valid for name"), "{e}");
    }

    #[tokio::test]
    async fn test_https_refuses_a_dns_only_certificate_for_an_ip() {
        let e = https_failure(&["signaling.test"], true).await;
        assert!(e.contains("not valid for name"), "{e}");
    }

    #[tokio::test]
    async fn test_https_refuses_an_untrusted_ca() {
        let e = https_failure(&["127.0.0.1"], false).await;
        assert!(e.contains("UnknownIssuer"), "{e}");
    }

    async fn wss_connect(
        server_names: &[&str],
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, tungstenite::Error> {
        let pki = tls_server::pki(server_names);
        let port = tls_server::wss(&pki).await;
        let config = crate::tls::client_config(std::slice::from_ref(&pki.ca)).unwrap();
        let room = CreateRoomResponse {
            room_id: "room-1".to_string(),
            host_token: "token-1".to_string(),
        };
        let request = build_ws_request(&addr(&format!("https://127.0.0.1:{port}")), &room).unwrap();
        assert_eq!(request.uri().scheme_str(), Some("wss"));
        connect_host(request, Some(&config)).await
    }

    #[tokio::test]
    async fn test_wss_connects_with_an_ip_certificate() {
        use futures_util::StreamExt;
        let mut ws = wss_connect(&["127.0.0.1"]).await.unwrap();
        let message = ws.next().await.unwrap().unwrap();
        assert_eq!(message, tungstenite::Message::text("hello"));
    }

    #[tokio::test]
    async fn test_wss_refuses_a_certificate_for_another_ip() {
        let e = wss_connect(&["127.0.0.2"]).await.unwrap_err();
        let text = error_chain(&e);
        assert!(text.contains("not valid for name"), "{text}");
    }
}
