//! Talks to the signaling server: creates the room and builds the host WebSocket request.

use common::{CreateRoomResponse, secret::Secret};
use reqwest::{
    Client, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, handshake::client::Request};

pub fn validate_addr(addr: &str) -> Result<(), &'static str> {
    if addr.contains("localhost") {
        return Err("Use 127.0.0.1 instead of localhost");
    }
    Ok(())
}

pub fn build_ws_request(addr: &str, room: &CreateRoomResponse) -> Result<Request, String> {
    let ws_url = format!("ws://{addr}/ws/host/{}", room.room_id);
    let mut request = ws_url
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

/// Creates a room, authenticated with the room secret (reqwest marks the header sensitive).
pub async fn create_room(
    client: &Client,
    url: &str,
    room_secret: &Secret,
) -> Result<CreateRoomResponse, String> {
    let response = match client
        .post(url)
        .bearer_auth(room_secret.expose())
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) => return Err(format!("Server is not responding. Error: {e}")),
    };

    match response.status() {
        StatusCode::OK => response
            .json::<CreateRoomResponse>()
            .await
            .map_err(|e| format!("Error: {e}")),
        StatusCode::SERVICE_UNAVAILABLE => Err("all rooms are full, try again later".to_string()),
        StatusCode::UNAUTHORIZED => Err(
            "the server refused the room secret (401): check SCREENSHARING_ROOM_SECRET or \
             SCREENSHARING_ROOM_SECRET_FILE"
                .to_string(),
        ),
        other_status => Err(format!("Error: unexpected status: {other_status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_validate_addr_rejects_localhost() {
        assert_eq!(
            validate_addr("localhost:3000"),
            Err("Use 127.0.0.1 instead of localhost")
        );
        assert_eq!(
            validate_addr("http://localhost/rooms"),
            Err("Use 127.0.0.1 instead of localhost")
        );
    }

    #[test]
    fn test_validate_addr_accepts_valid_addresses() {
        assert!(validate_addr("127.0.0.1:3000").is_ok());
        assert!(validate_addr("192.168.1.100:8080").is_ok());
        assert!(validate_addr("screensharing.example.com:443").is_ok());
    }

    #[test]
    fn test_build_ws_request_success() {
        let room = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "token-xyz-456".to_string(),
        };

        let req = build_ws_request("127.0.0.1:3000", &room).expect("should build ws request");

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
        let req = build_ws_request("127.0.0.1:3000", &room).expect("should build ws request");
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

        let result = build_ws_request("127.0.0.1:3000", &room);
        assert_eq!(
            result.err(),
            Some("Invalid Authorization: Bearer <token>".to_string())
        );
    }

    #[test]
    fn test_build_ws_request_invalid_addr() {
        let room = CreateRoomResponse {
            room_id: "room-1".to_string(),
            host_token: "token-1".to_string(),
        };

        let result = build_ws_request("invalid uri with spaces:80", &room);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("Failed to create WebSocket request")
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
        assert!(create_room(&client, &url, &secret()).await.is_ok());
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
        let e = create_room(&client, &url, &secret()).await.unwrap_err();
        assert!(e.contains("refused the room secret"), "{e}");
        assert!(!e.contains(SECRET));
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
        let result = create_room(&client, &url, &secret()).await;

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
        let result = create_room(&client, &url, &secret()).await;

        assert_eq!(result.unwrap_err(), "all rooms are full, try again later");
    }

    #[tokio::test]
    async fn test_create_room_unexpected_status_404() {
        let (url, _handle) = spawn_mock_http_server("404 Not Found", "text/plain", "").await;

        let client = Client::new();
        let result = create_room(&client, &url, &secret()).await;

        assert_eq!(
            result.unwrap_err(),
            "Error: unexpected status: 404 Not Found"
        );
    }

    #[tokio::test]
    async fn test_create_room_invalid_json_body() {
        let (url, _handle) =
            spawn_mock_http_server("200 OK", "application/json", "not-valid-json").await;

        let client = Client::new();
        let result = create_room(&client, &url, &secret()).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().starts_with("Error: "));
    }

    #[tokio::test]
    async fn test_create_room_connection_failure() {
        let client = Client::new();
        // Connect to a port that nothing is listening on
        let result = create_room(&client, "http://127.0.0.1:1/rooms", &secret()).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .starts_with("Server is not responding. Error: ")
        );
    }
}
