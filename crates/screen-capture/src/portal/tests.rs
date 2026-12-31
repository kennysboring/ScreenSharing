//! Against a portal made up here, on a D-Bus daemon of its own that can start nothing: never this
//! PC's session bus, where the real portal is.

use super::*;
use ashpd::zbus::{
    Message, MessageStream, OwnedVariant, Variant, connection,
    fdo::DBusProxy,
    message::Type,
    names::BusName,
    wire::{Fd, OwnedObjectPath},
};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Instant,
};

const NAME: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const NEW_TOKEN: &str = "token-the-portal-gave";

/// What goes wrong, and at which method.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Does {
    AllWell,
    /// Gets the call and never answers
    Hangs(&'static str),
    /// Refuses the call
    Fails(&'static str),
    /// The user closes the dialog
    Cancelled,
    /// The dialog ends with nothing chosen
    NoStream,
}

/// A D-Bus daemon with the portal on it.
struct Bus {
    daemon: Child,
    dir: PathBuf,
    address: String,
    portal: Connection,
    calls: Arc<Mutex<Vec<String>>>,
    /// The options of the last SelectSources: the persist mode, and whether it had a token
    asked: Asked,
}

type Asked = Arc<Mutex<Option<(u32, bool)>>>;

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Bus {
    async fn new(does: Does) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "portal-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("bus.conf");
        // No service directories: nothing is started by name
        let text = format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen>\
             <auth>EXTERNAL</auth><policy context=\"default\"><allow send_destination=\"*\"/>\
             <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        );
        std::fs::write(&config, text).unwrap();
        let mut daemon = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon is installed");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_owned();
        let portal = connect(&address).await;
        let calls = Arc::default();
        let stream = MessageStream::from(&portal);
        portal.request_name(NAME).await.unwrap();
        let asked = Arc::default();
        let noted = (Arc::clone(&calls), Arc::clone(&asked));
        tokio::spawn(serve(portal.clone(), stream, does, noted));
        Self {
            daemon,
            dir,
            address,
            portal,
            calls,
            asked,
        }
    }

    fn store(&self) -> TokenStore {
        TokenStore::at(self.dir.join("state/token"))
    }

    fn called(&self, method: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|call| call == method)
    }

    async fn wait_for(&self, method: &str) {
        let start = Instant::now();
        while !self.called(method) {
            assert!(start.elapsed() < Duration::from_secs(5), "no {method}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Whether the client left the bus: then the real portal ends its sessions and dialogs.
    async fn assert_gone(&self, client: &str) {
        let bus = DBusProxy::new(&self.portal).await.unwrap();
        let start = Instant::now();
        while bus
            .name_has_owner(BusName::try_from(client).unwrap())
            .await
            .unwrap()
        {
            assert!(start.elapsed() < Duration::from_secs(2), "still connected");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Opens on a new connection, until told to stop; with it the connection's name.
    async fn opening(
        &self,
    ) -> (
        String,
        Opening,
        oneshot::Receiver<Result<PortalSession, Error>>,
    ) {
        self.opening_with(Some(self.store())).await
    }

    async fn opening_with(
        &self,
        store: Option<TokenStore>,
    ) -> (
        String,
        Opening,
        oneshot::Receiver<Result<PortalSession, Error>>,
    ) {
        let client = connect(&self.address).await;
        let name = client.unique_name().unwrap().to_string();
        let (opening, session) =
            opening(|cancelled| async move { open_on(client, store.as_ref(), cancelled).await });
        (name, opening, session)
    }
}

async fn connect(address: &str) -> Connection {
    connection::Builder::address(address).build().await.unwrap()
}

async fn serve(
    portal: Connection,
    mut messages: MessageStream,
    does: Does,
    (calls, asked): (Arc<Mutex<Vec<String>>>, Asked),
) {
    while let Some(Ok(message)) = messages.next().await {
        if message.message_type() != Type::MethodCall {
            continue;
        }
        let header = message.header();
        let interface = header.interface().map(|i| i.to_string());
        let mut method = header.member().unwrap().to_string();
        if method == "Close" {
            let interface = interface.unwrap_or_default();
            method = format!("{}.Close", interface.rsplit('.').next().unwrap());
        }
        calls.lock().unwrap().push(method.clone());
        if does == Does::Hangs(leaked(&method)) {
            continue;
        }
        if does == Does::Fails(leaked(&method)) {
            let error = "org.freedesktop.DBus.Error.Failed";
            let _ = portal.reply_error(&header, error, &"no").await;
            continue;
        }
        if method == "SelectSources" {
            type Body = (OwnedObjectPath, HashMap<String, OwnedVariant>);
            let options = message.body().deserialize::<Body>().unwrap().1;
            let persist = options.get("persist_mode").map(|mode| mode.try_clone());
            let persist = persist.map_or(0, |mode| u32::try_from(mode.unwrap()).unwrap());
            let has_token = options.contains_key("restore_token");
            *asked.lock().unwrap() = Some((persist, has_token));
        }
        answer(&portal, &message, &method, does).await;
    }
}

/// The names compared are few and only of tests.
fn leaked(method: &str) -> &'static str {
    method.to_owned().leak()
}

type Dict<'a> = HashMap<&'a str, Variant<'a>>;

async fn answer(portal: &Connection, message: &Message, method: &str, does: Does) {
    let header = message.header();
    let sender = header.sender().unwrap().to_string();
    let sender_path = sender.trim_start_matches(':').replace('.', "_");
    let of = |kind: &str, token: &str| -> OwnedObjectPath {
        OwnedObjectPath::try_from(format!("{PATH}/{kind}/{sender_path}/{token}")).unwrap()
    };
    let body = message.body();
    let token = |options: &HashMap<String, OwnedVariant>, key: &str| -> String {
        String::try_from(options[key].try_clone().unwrap()).unwrap()
    };
    // The options, and what the answer's signal says
    let mut results = Dict::new();
    let (options, code) = match method {
        "Get" => {
            let _ = portal.reply(&header, &Variant::from(5u32)).await;
            return;
        }
        "GetAll" => {
            let all = Dict::from([("version", Variant::from(5u32))]);
            let _ = portal.reply(&header, &all).await;
            return;
        }
        "CreateSession" => {
            let options: HashMap<String, OwnedVariant> = body.deserialize().unwrap();
            let session = of("session", &token(&options, "session_handle_token"));
            results.insert("session_handle", session.to_string().into());
            (options, 0u32)
        }
        "SelectSources" => {
            type Body = (OwnedObjectPath, HashMap<String, OwnedVariant>);
            (body.deserialize::<Body>().unwrap().1, 0)
        }
        "Start" => {
            type Body = (OwnedObjectPath, String, HashMap<String, OwnedVariant>);
            let options = body.deserialize::<Body>().unwrap().2;
            let streams: Vec<(u32, Dict)> = match does {
                Does::NoStream => vec![],
                _ => vec![(42, Dict::new())],
            };
            results.insert("streams", streams.into());
            results.insert("restore_token", NEW_TOKEN.into());
            (options, u32::from(does == Does::Cancelled))
        }
        "OpenPipeWireRemote" => {
            let null = std::fs::File::open("/dev/null").unwrap();
            let _ = portal.reply(&header, &Fd::from(&null)).await;
            return;
        }
        "Session.Close" => {
            let _ = portal.reply(&header, &()).await;
            return;
        }
        other => panic!("{other} is not expected"),
    };
    let request = of("request", &token(&options, "handle_token"));
    portal.reply(&header, &request).await.unwrap();
    if code != 0 {
        results.clear();
    }
    portal
        .emit_signal(
            Some(sender.as_str()),
            &request,
            "org.freedesktop.portal.Request",
            "Response",
            &(code, results),
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_session_opens_and_closes() {
    let bus = Bus::new(Does::AllWell).await;
    let (client, opening, session) = bus.opening().await;
    let session = session.await.unwrap().unwrap();
    assert_eq!(session.node_id, 42);
    assert!(session.fd.is_some());
    // The transmission's end does not wait for what is long over, nor end the session
    opening.stop().await;
    assert!(!bus.called("Session.Close"));
    let saved = bus.store().load().unwrap().expect("kept");
    assert_eq!(saved.as_str(), NEW_TOKEN);
    session.close().await.unwrap();
    assert!(bus.called("Session.Close"));
    bus.assert_gone(&client).await;
}

/// The panel's way: the dialog every time, whatever the terminal remembers, which stays.
#[tokio::test(flavor = "multi_thread")]
async fn test_without_a_store_it_asks_and_the_remembered_screen_stays() {
    let bus = Bus::new(Does::AllWell).await;
    let kept = RestoreToken::new("token-of-the-terminal".to_owned()).unwrap();
    bus.store().save(&kept).unwrap();
    let (client, _opening, session) = bus.opening_with(None).await;
    let session = session.await.unwrap().unwrap();
    assert_eq!(*bus.asked.lock().unwrap(), Some((0, false)));
    session.close().await.unwrap();
    bus.assert_gone(&client).await;
    let there = bus.store().load().unwrap().unwrap();
    assert_eq!(there.as_str(), "token-of-the-terminal");
    // The terminal's uses it, and keeps the new one
    let (_, _opening, session) = bus.opening().await;
    session.await.unwrap().unwrap().close().await.unwrap();
    assert_eq!(*bus.asked.lock().unwrap(), Some((2, true)));
    assert_eq!(bus.store().load().unwrap().unwrap().as_str(), NEW_TOKEN);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_stop_at_any_step_ends_the_session() {
    for step in [
        "GetAll",
        "CreateSession",
        "SelectSources",
        // The dialog is open
        "Start",
        "OpenPipeWireRemote",
    ] {
        let bus = Bus::new(Does::Hangs(step)).await;
        let (client, opening, mut session) = bus.opening().await;
        bus.wait_for(step).await;
        assert!(session.try_recv().is_err(), "{step}: still waiting");
        let start = Instant::now();
        opening.stop().await;
        assert!(start.elapsed() < Duration::from_secs(1), "{step}");
        assert!(session.await.unwrap().is_err(), "{step}");
        let begun = !matches!(step, "GetAll" | "CreateSession");
        assert_eq!(bus.called("Session.Close"), begun, "{step}");
        bus.assert_gone(&client).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_an_error_at_any_step_ends_the_session() {
    for does in [
        Does::Fails("CreateSession"),
        Does::Fails("SelectSources"),
        Does::Fails("Start"),
        Does::Fails("OpenPipeWireRemote"),
        Does::Cancelled,
        Does::NoStream,
    ] {
        let bus = Bus::new(does).await;
        let (client, _opening, session) = bus.opening().await;
        let error = session.await.unwrap().map(|_| ()).unwrap_err();
        let by_the_user = matches!(does, Does::Cancelled | Does::NoStream);
        assert_eq!(was_cancelled(&error), by_the_user, "{does:?}: {error}");
        let begun = does != Does::Fails("CreateSession");
        assert_eq!(bus.called("Session.Close"), begun, "{does:?}");
        bus.assert_gone(&client).await;
    }
}

#[tokio::test]
async fn test_a_portal_that_does_not_answer_is_given_up() {
    let never = std::future::pending::<Result<(), ashpd::Error>>();
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let error = in_time(never).await.unwrap_err().to_string();
    assert!(error.contains("no answer in 30 s"), "{error}");
    assert_eq!(start.elapsed().as_secs(), STEP_LIMIT.as_secs());
}

/// It keeps the program for a moment, and the connection closes all the same.
#[tokio::test(flavor = "multi_thread")]
async fn test_a_portal_that_does_not_answer_the_end_is_left() {
    let bus = Bus::new(Does::Hangs("Session.Close")).await;
    let (client, _opening, session) = bus.opening().await;
    let session = session.await.unwrap().unwrap();
    let start = Instant::now();
    assert!(session.close().await.is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    bus.assert_gone(&client).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_a_session_nobody_takes_or_closes_ends_too() {
    // Whoever waited for it left
    let bus = Bus::new(Does::AllWell).await;
    let (client, _opening, session) = bus.opening().await;
    drop(session);
    bus.assert_gone(&client).await;
    // It was there, and dropped
    let (client, _opening, session) = bus.opening().await;
    drop(session.await.unwrap().unwrap());
    bus.assert_gone(&client).await;
    // The one that opens it was not waited for
    let bus = Bus::new(Does::Hangs("Start")).await;
    let (client, opening, _session) = bus.opening().await;
    bus.wait_for("Start").await;
    drop(tokio::time::timeout(Duration::ZERO, opening.stop()).await);
    bus.assert_gone(&client).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_20_sessions_leave_no_task() {
    let bus = Bus::new(Does::AllWell).await;
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for cycle in 0..20 {
        let (client, opening, session) = bus.opening().await;
        if cycle % 2 == 0 {
            session.await.unwrap().unwrap().close().await.unwrap();
        }
        opening.stop().await;
        bus.assert_gone(&client).await;
    }
    let start = Instant::now();
    while tasks() > before {
        assert!(start.elapsed() < Duration::from_secs(2), "{}", tasks());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
