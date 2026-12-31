use serde::{Deserialize, Serialize};

pub mod secret;
pub mod stop;

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SignalMessage {
    Offer {
        sdp: String,
    },
    Answer {
        sdp: String,
    },
    Ice {
        candidate: String,

        #[serde(skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,

        #[serde(rename = "sdpMLineIndex", skip_serializing_if = "Option::is_none")]
        sdp_mline_index: Option<u16>,

        #[serde(skip_serializing_if = "Option::is_none")]
        username_fragment: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub struct ViewerId(pub u32);

/// The call a viewer's page had when its WebSocket was lost, as it tells it when it comes back: the
/// host then knows who it is, whatever its new [`ViewerId`].
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct Call {
    /// The ICE username fragment of the host's offer: random, and known to both sides
    pub id: String,
    /// Its video still comes: no new offer is needed
    pub live: bool,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerToHost {
    ViewerJoined {
        viewer_id: ViewerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<Call>,
    },
    ViewerLeft {
        viewer_id: ViewerId,
        /// Its WebSocket ended without the page closing it: the video may still get there
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        lost: bool,
    },
    SignalFromViewer {
        from: ViewerId,
        message: SignalMessage,
    },
    /// Who is in the room when the host connects
    ViewerList {
        viewers: Vec<ViewerId>,
        /// The calls that those of them who came back said they had. `None`: a server from before
        /// this, whose pages drop the video as soon as the host is away
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calls: Option<Vec<(ViewerId, Call)>>,
    },
    /// The room reached its maximum lifetime. Never sent as JSON: the server closes the
    /// WebSocket with code [`CLOSE_ROOM_EXPIRED`] instead.
    RoomExpired,
    /// TURN servers with fresh temporary credentials, for the next peer connections. The server
    /// no longer sends it: the relay is the viewer's alone
    IceServers { servers: Vec<IceServer> },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum HostToServer {
    SignalToViewer {
        to: ViewerId,
        message: SignalMessage,
    },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ViewerToServer {
    SignalToHost { message: SignalMessage },
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerToViewer {
    SignalFromHost {
        message: SignalMessage,
    },
    HostUnavailable,
    /// The room reached its maximum lifetime. Never sent as JSON: the server closes the
    /// WebSocket with code [`CLOSE_ROOM_EXPIRED`] instead.
    RoomExpired,
    /// The host closed the room. Never sent as JSON: the server closes the WebSocket with code
    /// [`CLOSE_ROOM_CLOSED`] instead.
    RoomClosed,
    /// TURN servers with fresh temporary credentials, sent before each offer
    IceServers {
        servers: Vec<IceServer>,
        /// There is a relay, but its quota is over
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relay_over: bool,
    },
    /// The relay's quota is over: who watches through it cannot go on
    RelayOver,
}

/// A STUN or TURN server for a peer connection, as RTCIceServer takes it. The credential is a
/// secret (a temporary TURN password): Debug shows it as `<redacted>`.
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl std::fmt::Debug for IceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServer")
            .field("urls", &self.urls)
            .field("username", &self.username)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// WebSocket close code and reason when a room expires (4000-4999 are for applications).
pub const CLOSE_ROOM_EXPIRED: (u16, &str) = (4000, "room expired");
/// WebSocket close code and reason for a viewer refused because the room has no host.
pub const CLOSE_HOST_UNAVAILABLE: (u16, &str) = (4001, "host unavailable");
/// WebSocket close code and reason for a viewer whose room the host closed: the transmission ended.
pub const CLOSE_ROOM_CLOSED: (u16, &str) = (4002, "room closed");
/// The same code, with another reason, for a viewer that comes to a room that does not exist, or no
/// longer does. There is nothing to try again, but a video it still gets may go on: a server that
/// started again knows none of its rooms.
pub const CLOSE_NO_ROOM: (u16, &str) = (4002, "no such room");
/// The same code again: the server's administrator closed the room, or put this one out. The viewer
/// page ends at once, whatever it was showing; the streamer gets it too.
pub const CLOSE_ENDED: (u16, &str) = (4002, "ended by the administrator");
/// The same for a streamer whose address the administrator blocked.
pub const CLOSE_BLOCKED: (u16, &str) = (4002, "this address is blocked");
/// WebSocket close code and reason when the signaling server stops (1001 "going away"): the
/// viewer page and the streamer reconnect with their backoff.
pub const CLOSE_SERVER_SHUTTING_DOWN: (u16, &str) = (1001, "server shutting down");

/// What a program says its version is in, when it asks for a room. Those before 0.2.0 say nothing.
pub const VERSION_HEADER: &str = "screensharing-version";

/// A program's version. It tells an old program from a new one, and nothing about who sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u16, pub u16, pub u16);

impl Version {
    /// `1.2.3`, and nothing more.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            part.parse::<u16>().ok().filter(|_| digits)
        });
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Why the server made no room, for a program that says its version. The others know only the status,
/// and of them only 401 and 503.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Refusal {
    /// Every room of the server is taken
    Full,
    /// This address made too many in a short time, or has too many open
    TooManyRooms,
    /// This address is blocked
    Blocked,
    /// The program is older than the server takes
    OldVersion,
    /// No password came, and one is needed
    PasswordNeeded,
    PasswordWrong,
}

/// The body of a refusal: `{"refused":"full"}`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub refused: Refusal,
}

/// `host_token` is a secret: Debug shows it as `<redacted>`.
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoomResponse {
    pub room_id: String,
    pub host_token: String,
}

impl std::fmt::Debug for CreateRoomResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateRoomResponse")
            .field("room_id", &self.room_id)
            .field("host_token", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_versions_are_numbers_in_order() {
        assert_eq!(Version::parse("0.2.10"), Some(Version(0, 2, 10)));
        assert!(Version(0, 2, 10) > Version(0, 2, 9) && Version(1, 0, 0) > Version(0, 9, 9));
        assert_eq!(Version(0, 2, 10).to_string(), "0.2.10");
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "+1.2.3",
            "1..3",
            " 1.2.3",
            "1.2.70000",
            "v1.2.3",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_a_refusal_on_the_wire() {
        let refused = Refused {
            refused: Refusal::TooManyRooms,
        };
        let text = r#"{"refused":"tooManyRooms"}"#;
        assert_eq!(serde_json::to_string(&refused).unwrap(), text);
        assert_eq!(serde_json::from_str::<Refused>(text).unwrap(), refused);
    }

    #[test]
    fn test_offer_serialization_and_deserialization() {
        let msg = SignalMessage::Offer {
            sdp: "test".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"offer","sdp":"test"}"#);

        let deserialized: SignalMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_answer_serialization_and_deserialization() {
        let msg = SignalMessage::Answer {
            sdp: "test".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"answer","sdp":"test"}"#);

        let deserialized: SignalMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_ice_all_fields_present_including_username_fragment() {
        let msg = SignalMessage::Ice {
            candidate: "candidate:1".to_string(),
            sdp_mid: Some("0".to_string()),
            sdp_mline_index: Some(0),
            username_fragment: Some("ufrag123".to_string()),
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"ice","candidate":"candidate:1","sdpMid":"0","sdpMLineIndex":0,"usernameFragment":"ufrag123"}"#
        );

        let deserialized: SignalMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_ice_optional_fields_as_explicit_null() {
        // Web browsers often send "sdpMid": null or "usernameFragment": null
        let json = r#"{
            "type": "ice",
            "candidate": "candidate:1",
            "sdpMid": null,
            "sdpMLineIndex": null,
            "usernameFragment": null
        }"#;

        let deserialized: SignalMessage = serde_json::from_str(json).unwrap();
        let expected = SignalMessage::Ice {
            candidate: "candidate:1".to_string(),
            sdp_mid: None,
            sdp_mline_index: None,
            username_fragment: None,
        };

        // Option deserializes JSON `null` as `None`
        assert_eq!(deserialized, expected);
    }

    #[test]
    fn test_ice_optional_fields_omitted() {
        // Fields missing from the JSON are also deserialized as `None`
        let json = r#"{
            "type": "ice",
            "candidate": "candidate:1"
        }"#;

        let deserialized: SignalMessage = serde_json::from_str(json).unwrap();
        let expected = SignalMessage::Ice {
            candidate: "candidate:1".to_string(),
            sdp_mid: None,
            sdp_mline_index: None,
            username_fragment: None,
        };

        assert_eq!(deserialized, expected);
    }

    #[test]
    fn test_ice_serialization_skips_none_fields() {
        // When fields are None, skip_serializing_if keeps them out of the generated JSON
        let msg = SignalMessage::Ice {
            candidate: "candidate:1".to_string(),
            sdp_mid: None,
            sdp_mline_index: None,
            username_fragment: None,
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"ice","candidate":"candidate:1"}"#);
    }

    #[test]
    fn test_deserialize_invalid_type() {
        let json = r#"{"type":"Unknown","sdp":"..."}"#;
        let result = serde_json::from_str::<SignalMessage>(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_deserialize_missing_required_field() {
        // Required field `sdp` missing from offer
        let json_offer_no_sdp = r#"{"type":"offer"}"#;
        let result_offer = serde_json::from_str::<SignalMessage>(json_offer_no_sdp);
        assert!(result_offer.is_err());

        // Required field `candidate` missing from ice
        let json_ice_no_candidate = r#"{"type":"ice"}"#;
        let result_ice = serde_json::from_str::<SignalMessage>(json_ice_no_candidate);
        assert!(result_ice.is_err());
    }

    #[test]
    fn test_deserialize_ignores_unknown_fields() {
        // Serde ignores unmapped fields by default (a protocol choice that tolerates evolution)
        let json = r#"{"type":"offer","sdp":"test","new":1,"extra":{"nested":true}}"#;
        let deserialized = serde_json::from_str::<SignalMessage>(json);
        assert_eq!(
            deserialized.unwrap(),
            SignalMessage::Offer {
                sdp: "test".to_string()
            }
        );
    }

    #[test]
    fn test_viewer_id_transparent_serialization_and_deserialization() {
        let viewer_id = ViewerId(42);
        // A newtype struct serializes directly as the number `42`
        let json = serde_json::to_string(&viewer_id).unwrap();
        assert_eq!(json, "42");

        let deserialized: ViewerId = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, viewer_id);
    }

    #[test]
    fn test_viewer_id_boundaries_and_invalid_deserialization() {
        // Valid values at the u32 bounds
        assert_eq!(serde_json::from_str::<ViewerId>("0").unwrap(), ViewerId(0));
        assert_eq!(
            serde_json::from_str::<ViewerId>("4294967295").unwrap(),
            ViewerId(u32::MAX)
        );

        // A string instead of an integer must fail
        assert!(serde_json::from_str::<ViewerId>(r#""42""#).is_err());
        // u32 overflow (> 4_294_967_295) must fail
        assert!(serde_json::from_str::<ViewerId>("4294967296").is_err());
        // A negative number must fail for an unsigned type
        assert!(serde_json::from_str::<ViewerId>("-1").is_err());
    }

    #[test]
    fn test_server_to_host_viewer_joined_serialization_and_deserialization() {
        let msg = ServerToHost::ViewerJoined {
            viewer_id: ViewerId(7),
            call: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"viewerJoined","viewerId":7}"#);

        let deserialized: ServerToHost = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_server_to_host_viewer_left_serialization_and_deserialization() {
        let msg = ServerToHost::ViewerLeft {
            viewer_id: ViewerId(7),
            lost: false,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"viewerLeft","viewerId":7}"#);

        let deserialized: ServerToHost = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_server_to_host_signal_from_viewer_serialization_and_deserialization() {
        let msg = ServerToHost::SignalFromViewer {
            from: ViewerId(42),
            message: SignalMessage::Offer {
                sdp: "offer_sdp".to_string(),
            },
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"signalFromViewer","from":42,"message":{"type":"offer","sdp":"offer_sdp"}}"#
        );

        let deserialized: ServerToHost = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_server_to_host_viewer_list_serialization_and_deserialization() {
        // List with elements
        let msg = ServerToHost::ViewerList {
            viewers: vec![ViewerId(1), ViewerId(2), ViewerId(3)],
            calls: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"viewerList","viewers":[1,2,3]}"#);

        let deserialized: ServerToHost = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);

        // Empty list
        let empty_msg = ServerToHost::ViewerList {
            viewers: vec![],
            calls: None,
        };
        let empty_json = serde_json::to_string(&empty_msg).unwrap();
        assert_eq!(empty_json, r#"{"type":"viewerList","viewers":[]}"#);

        let deserialized_empty: ServerToHost = serde_json::from_str(&empty_json).unwrap();
        assert_eq!(deserialized_empty, empty_msg);
    }

    #[test]
    fn test_server_to_host_deserialize_invalid_type() {
        let json = r#"{"type":"unknownType","viewerId":1}"#;
        assert!(serde_json::from_str::<ServerToHost>(json).is_err());
    }

    #[test]
    fn test_server_to_host_deserialize_missing_fields() {
        // No viewerId in ViewerJoined
        let json_no_viewer_id = r#"{"type":"viewerJoined"}"#;
        assert!(serde_json::from_str::<ServerToHost>(json_no_viewer_id).is_err());

        // No message in SignalFromViewer
        let json_no_message = r#"{"type":"signalFromViewer","from":1}"#;
        assert!(serde_json::from_str::<ServerToHost>(json_no_message).is_err());

        // No viewers in ViewerList
        let json_no_viewers = r#"{"type":"viewerList"}"#;
        assert!(serde_json::from_str::<ServerToHost>(json_no_viewers).is_err());

        // No type tag
        let json_no_type = r#"{"viewerId":1}"#;
        assert!(serde_json::from_str::<ServerToHost>(json_no_type).is_err());
    }

    #[test]
    fn test_server_to_host_deserialize_ignores_unknown_fields() {
        let json = r#"{"type":"viewerJoined","viewerId":10,"metadata":"extra"}"#;
        let deserialized: ServerToHost = serde_json::from_str(json).unwrap();
        assert_eq!(
            deserialized,
            ServerToHost::ViewerJoined {
                viewer_id: ViewerId(10),
                call: None
            }
        );
    }

    #[test]
    fn test_host_to_server_signal_to_viewer_serialization_and_deserialization() {
        let msg = HostToServer::SignalToViewer {
            to: ViewerId(99),
            message: SignalMessage::Answer {
                sdp: "answer_sdp".to_string(),
            },
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"signalToViewer","to":99,"message":{"type":"answer","sdp":"answer_sdp"}}"#
        );

        let deserialized: HostToServer = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);

        // Testing with an ICE candidate that has optional fields
        let ice_msg = HostToServer::SignalToViewer {
            to: ViewerId(99),
            message: SignalMessage::Ice {
                candidate: "candidate:1".to_string(),
                sdp_mid: Some("0".to_string()),
                sdp_mline_index: None,
                username_fragment: None,
            },
        };
        let ice_json = serde_json::to_string(&ice_msg).unwrap();
        assert_eq!(
            ice_json,
            r#"{"type":"signalToViewer","to":99,"message":{"type":"ice","candidate":"candidate:1","sdpMid":"0"}}"#
        );

        let deserialized_ice: HostToServer = serde_json::from_str(&ice_json).unwrap();
        assert_eq!(deserialized_ice, ice_msg);
    }

    #[test]
    fn test_host_to_server_deserialize_invalid_type() {
        let json = r#"{"type":"unknownHostMsg","to":1}"#;
        assert!(serde_json::from_str::<HostToServer>(json).is_err());
    }

    #[test]
    fn test_host_to_server_deserialize_missing_fields() {
        // No message
        let json_no_message = r#"{"type":"signalToViewer","to":99}"#;
        assert!(serde_json::from_str::<HostToServer>(json_no_message).is_err());

        // No to
        let json_no_to = r#"{"type":"signalToViewer","message":{"type":"offer","sdp":"test"}}"#;
        assert!(serde_json::from_str::<HostToServer>(json_no_to).is_err());

        // No type tag
        let json_no_type = r#"{"to":99,"message":{"type":"offer","sdp":"test"}}"#;
        assert!(serde_json::from_str::<HostToServer>(json_no_type).is_err());
    }

    #[test]
    fn test_host_to_server_deserialize_ignores_unknown_fields() {
        let json = r#"{"type":"signalToViewer","to":99,"message":{"type":"offer","sdp":"test"},"extra":42}"#;
        let deserialized: HostToServer = serde_json::from_str(json).unwrap();
        assert_eq!(
            deserialized,
            HostToServer::SignalToViewer {
                to: ViewerId(99),
                message: SignalMessage::Offer {
                    sdp: "test".to_string()
                }
            }
        );
    }

    #[test]
    fn test_viewer_to_server_signal_to_host_serialization_and_deserialization() {
        let msg = ViewerToServer::SignalToHost {
            message: SignalMessage::Offer {
                sdp: "viewer_offer_sdp".to_string(),
            },
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"signalToHost","message":{"type":"offer","sdp":"viewer_offer_sdp"}}"#
        );

        let deserialized: ViewerToServer = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_viewer_to_server_deserialize_invalid_type() {
        let json = r#"{"type":"unknownViewerMsg","message":{"type":"offer","sdp":"test"}}"#;
        assert!(serde_json::from_str::<ViewerToServer>(json).is_err());
    }

    #[test]
    fn test_viewer_to_server_deserialize_missing_fields() {
        // No message
        let json_no_message = r#"{"type":"signalToHost"}"#;
        assert!(serde_json::from_str::<ViewerToServer>(json_no_message).is_err());

        // No type tag
        let json_no_type = r#"{"message":{"type":"offer","sdp":"test"}}"#;
        assert!(serde_json::from_str::<ViewerToServer>(json_no_type).is_err());
    }

    #[test]
    fn test_viewer_to_server_deserialize_ignores_unknown_fields() {
        let json = r#"{"type":"signalToHost","message":{"type":"offer","sdp":"test"},"extra":123}"#;
        let deserialized: ViewerToServer = serde_json::from_str(json).unwrap();
        assert_eq!(
            deserialized,
            ViewerToServer::SignalToHost {
                message: SignalMessage::Offer {
                    sdp: "test".to_string()
                }
            }
        );
    }

    #[test]
    fn test_server_to_viewer_signal_from_host_serialization_and_deserialization() {
        let msg = ServerToViewer::SignalFromHost {
            message: SignalMessage::Answer {
                sdp: "host_answer_sdp".to_string(),
            },
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"signalFromHost","message":{"type":"answer","sdp":"host_answer_sdp"}}"#
        );

        let deserialized: ServerToViewer = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_server_to_viewer_host_unavailable_serialization_and_deserialization() {
        let msg = ServerToViewer::HostUnavailable;
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"hostUnavailable"}"#);

        let deserialized: ServerToViewer = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, msg);
    }

    #[test]
    fn test_server_to_viewer_deserialize_invalid_type() {
        let json = r#"{"type":"unknownServerMsg"}"#;
        assert!(serde_json::from_str::<ServerToViewer>(json).is_err());
    }

    #[test]
    fn test_server_to_viewer_deserialize_missing_fields() {
        // SignalFromHost without message
        let json_no_message = r#"{"type":"signalFromHost"}"#;
        assert!(serde_json::from_str::<ServerToViewer>(json_no_message).is_err());

        // No type tag
        let json_no_type = r#"{"message":{"type":"answer","sdp":"test"}}"#;
        assert!(serde_json::from_str::<ServerToViewer>(json_no_type).is_err());
    }

    #[test]
    fn test_server_to_viewer_deserialize_ignores_unknown_fields() {
        let json = r#"{"type":"hostUnavailable","reason":"host disconnected"}"#;
        let deserialized: ServerToViewer = serde_json::from_str(json).unwrap();
        assert_eq!(deserialized, ServerToViewer::HostUnavailable);
    }

    #[test]
    fn test_ice_servers_message_and_debug() {
        let message = ServerToViewer::IceServers {
            servers: vec![IceServer {
                urls: vec!["turn:203.0.113.7:3478?transport=udp".to_string()],
                username: Some("1700000000:abc".to_string()),
                credential: Some("c2VjcmV0LXBhc3N3b3Jk".to_string()),
            }],
            relay_over: false,
        };
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            json,
            r#"{"type":"iceServers","servers":[{"urls":["turn:203.0.113.7:3478?transport=udp"],"username":"1700000000:abc","credential":"c2VjcmV0LXBhc3N3b3Jk"}]}"#
        );
        assert_eq!(
            serde_json::from_str::<ServerToViewer>(&json).unwrap(),
            message
        );
        let debug = format!("{message:?}");
        assert!(!debug.contains("c2VjcmV0LXBhc3N3b3Jk"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        // A STUN entry has neither field
        let stun = IceServer {
            urls: vec!["stun:203.0.113.7:3478".to_string()],
            username: None,
            credential: None,
        };
        assert_eq!(
            serde_json::to_string(&stun).unwrap(),
            r#"{"urls":["stun:203.0.113.7:3478"]}"#
        );
    }

    #[test]
    fn test_create_room_response_debug_hides_the_token() {
        let response = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "secret-token-456".to_string(),
        };
        for text in [format!("{response:?}"), format!("{response:#?}")] {
            assert!(!text.contains("secret-token-456"), "{text}");
            assert!(
                text.contains("<redacted>") && text.contains("room-abc-123"),
                "{text}"
            );
        }
    }

    #[test]
    fn test_create_room_response_roundtrip() {
        let response = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "secret-token-456".to_string(),
        };

        let json =
            serde_json::to_string(&response).expect("failed to serialize CreateRoomResponse");
        let deserialized: CreateRoomResponse =
            serde_json::from_str(&json).expect("failed to deserialize CreateRoomResponse");

        assert_eq!(deserialized, response);
    }

    #[test]
    fn test_create_room_response_exact_json() {
        let response = CreateRoomResponse {
            room_id: "room-abc-123".to_string(),
            host_token: "secret-token-456".to_string(),
        };

        let json =
            serde_json::to_string(&response).expect("failed to serialize CreateRoomResponse");
        // Check the exact JSON with roomId and hostToken in field declaration order
        assert_eq!(
            json,
            r#"{"roomId":"room-abc-123","hostToken":"secret-token-456"}"#
        );

        let deserialized: CreateRoomResponse =
            serde_json::from_str(r#"{"roomId":"room-abc-123","hostToken":"secret-token-456"}"#)
                .expect("failed to deserialize exact JSON");
        assert_eq!(deserialized, response);
    }

    #[test]
    fn test_create_room_response_missing_host_token_fails() {
        // Missing required hostToken must fail deserialization
        let json_without_host_token = r#"{"roomId":"room-abc-123"}"#;
        let result = serde_json::from_str::<CreateRoomResponse>(json_without_host_token);

        assert!(result.is_err());
    }

    /// Each side may be older than the other: what is new is left out when there is nothing to say,
    /// and missed by nobody.
    #[test]
    fn test_what_a_returning_viewer_adds_is_optional_both_ways() {
        let id = ViewerId(7);
        let call = Call {
            id: "AbCd".to_owned(),
            live: true,
        };
        let joined = ServerToHost::ViewerJoined {
            viewer_id: id,
            call: Some(call.clone()),
        };
        let list = ServerToHost::ViewerList {
            viewers: vec![id],
            calls: Some(vec![(id, call)]),
        };
        let left = ServerToHost::ViewerLeft {
            viewer_id: id,
            lost: true,
        };
        for (message, json) in [
            (
                joined,
                r#"{"type":"viewerJoined","viewerId":7,"call":{"id":"AbCd","live":true}}"#,
            ),
            (
                list,
                r#"{"type":"viewerList","viewers":[7],"calls":[[7,{"id":"AbCd","live":true}]]}"#,
            ),
            (left, r#"{"type":"viewerLeft","viewerId":7,"lost":true}"#),
        ] {
            assert_eq!(serde_json::to_string(&message).unwrap(), json);
            assert_eq!(serde_json::from_str::<ServerToHost>(json).unwrap(), message);
        }
        let old = serde_json::from_str(r#"{"type":"viewerList","viewers":[]}"#).unwrap();
        assert!(matches!(old, ServerToHost::ViewerList { calls: None, .. }));
    }
}
