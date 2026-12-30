//! Whose a connection from this PC is. TCP does not say, so the client's end is looked up in the
//! kernel's tables (`/proc/net/tcp` and `tcp6`), which have the user each socket belongs to.

use axum::{
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};

/// The kernel's name for a user it cannot tell here (one of outside a user namespace).
const UNKNOWN_USER: u32 = 65534;
const ESTABLISHED: &str = "01";
/// The tables are not read at one instant: a line can be missed while others come and go.
const TRIES: usize = 3;
const BETWEEN_TRIES: Duration = Duration::from_millis(10);

/// `0100007F:2253`: each group of 32 bits as this CPU reads it, the port as it is.
fn parse_address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    if !ip.is_ascii() {
        return None;
    }
    let group = |at: usize| -> Option<[u8; 4]> {
        let digits = ip.get(at..at + 8)?;
        Some(u32::from_str_radix(digits, 16).ok()?.to_ne_bytes())
    };
    let ip = match ip.len() {
        8 => IpAddr::V4(Ipv4Addr::from(group(0)?)),
        32 => {
            let mut bytes = [0; 16];
            for (index, bytes) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *bytes = group(index * 8)?;
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    let port = u16::from_str_radix(port, 16).ok()?;
    Some(SocketAddr::new(ip, port))
}

/// The same address however it was written: an IPv6 socket reaches an IPv4 one as `::ffff:a.b.c.d`.
fn plain(address: SocketAddr) -> (IpAddr, u16) {
    (address.ip().to_canonical(), address.port())
}

/// The user of the open socket at `client` that is connected to `server`. A socket its program
/// already closed has nobody any more, and the kernel may say 0, root: it does not count.
fn owner_in(table: &str, client: SocketAddr, server: SocketAddr) -> Option<u32> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let &[_, local, remote, state, _, _, _, uid, _, inode, ..] = fields.as_slice() else {
            return None;
        };
        let is = |text, address| parse_address(text).is_some_and(|a| plain(a) == plain(address));
        if state != ESTABLISHED || inode == "0" || !is(local, client) || !is(remote, server) {
            return None;
        }
        uid.parse().ok().filter(|&uid| uid != UNKNOWN_USER)
    })
}

/// Whose the other end of `stream` is, or `None` if that cannot be told. Reads files: about half a
/// millisecond.
fn owner(client: SocketAddr, server: SocketAddr) -> Option<u32> {
    (0..TRIES).find_map(|attempt| {
        if attempt > 0 {
            std::thread::sleep(BETWEEN_TRIES);
        }
        // An IPv4 client can have an IPv6 socket
        ["/proc/thread-self/net/tcp", "/proc/thread-self/net/tcp6"]
            .into_iter()
            .filter_map(|table| std::fs::read_to_string(table).ok())
            .find_map(|table| owner_in(&table, client, server))
    })
}

fn this_user() -> u32 {
    // SAFETY: only returns a number, and cannot fail
    unsafe { libc::geteuid() }
}

/// Lets in the connections of the user that runs this program, and closes any other before
/// anything of it is read: another user's, root's too, and one whose user cannot be told.
pub struct OnlyThisUser {
    listener: TcpListener,
    user: u32,
    told: bool,
}

impl OnlyThisUser {
    pub fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            user: this_user(),
            told: false,
        }
    }

    async fn is_ours(&self, stream: &TcpStream, client: SocketAddr) -> bool {
        let Ok(server) = stream.local_addr() else {
            return false;
        };
        let owner = tokio::task::spawn_blocking(move || owner(client, server)).await;
        owner.is_ok_and(|owner| owner == Some(self.user))
    }
}

impl Listener for OnlyThisUser {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            // Axum's: an error waits a moment and tries again
            let (stream, client) = Listener::accept(&mut self.listener).await;
            if self.is_ours(&stream, client).await {
                return (stream, client);
            }
            // Once: whoever is refused could fill the terminal
            if !std::mem::replace(&mut self.told, true) {
                eprintln!(
                    "panel: refused a connection that is not from your user on this PC (this is \
                     only said once)"
                );
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// The address of a connection [`OnlyThisUser`] let in.
#[derive(Debug, Clone, Copy)]
pub struct Peer(pub SocketAddr);

impl Connected<IncomingStream<'_, OnlyThisUser>> for Peer {
    fn connect_info(stream: IncomingStream<'_, OnlyThisUser>) -> Self {
        Self(*stream.remote_addr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    /// As the kernel writes it here.
    fn hex(address: SocketAddr) -> String {
        let bytes = match address.ip() {
            IpAddr::V4(ip) => ip.octets().to_vec(),
            IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        let group = |g: &[u8; 4]| format!("{:08X}", u32::from_ne_bytes(*g));
        let ip: String = bytes.as_chunks().0.iter().map(group).collect();
        format!("{ip}:{:04X}", address.port())
    }

    fn line(local: &str, remote: &str, state: &str, uid: u32, inode: u32) -> String {
        let (local, remote) = (hex(at(local)), hex(at(remote)));
        format!(
            "   7: {local} {remote} {state} 00000000:00000000 00:00000000 00000000 {uid:>5}        \
             0 {inode} 1 0000000000000000 20 4 30 10 -1\n"
        )
    }

    const CLIENT: &str = "127.0.0.1:50000";
    const PANEL: &str = "127.0.0.1:8787";

    fn found(lines: &[String]) -> Option<u32> {
        let table = format!("  sl  local_address rem_address   st\n{}", lines.concat());
        owner_in(&table, at(CLIENT), at(PANEL))
    }

    #[test]
    fn test_the_owner_is_the_clients_end_of_this_connection_only() {
        let ours = line(CLIENT, PANEL, "01", 1001, 9);
        // The panel's own end, other connections, and the listener
        let others = [
            line(PANEL, CLIENT, "01", 1000, 8),
            line("127.0.0.1:50001", PANEL, "01", 1000, 7),
            line(CLIENT, "127.0.0.1:8788", "01", 1000, 6),
            line("127.0.0.2:50000", PANEL, "01", 1000, 5),
            line(PANEL, "0.0.0.0:0", "0A", 1000, 4),
        ];
        assert_eq!(found(&others), None);
        assert_eq!(found(&[&others[..], &[ours]].concat()), Some(1001));
    }

    #[test]
    fn test_a_socket_without_a_known_owner_has_none() {
        for (state, uid, inode) in [
            // Closed by its program: TIME_WAIT, FIN_WAIT, or an orphan, which the kernel gives root
            ("06", 0, 0),
            ("04", 1000, 9),
            ("01", 0, 0),
            ("01", UNKNOWN_USER, 9),
        ] {
            let line = line(CLIENT, PANEL, state, uid, inode);
            assert_eq!(found(&[line]), None, "{state} {uid} {inode}");
        }
        for broken in [
            "",
            "7: x",
            "7: 0100007F:C350 0100007F:2253 01",
            "é: é é é é é é é é é",
        ] {
            assert_eq!(found(&[broken.to_owned()]), None, "{broken}");
        }
        for address in [
            "",
            ":",
            "0100007F",
            "0100007F:",
            "0100007:2253",
            "é100007:2253",
        ] {
            assert_eq!(parse_address(address), None, "{address}");
        }
    }

    #[test]
    fn test_an_ipv4_connection_of_an_ipv6_socket_and_an_ipv6_one() {
        let mapped = line(
            "[::ffff:127.0.0.1]:50000",
            "[::ffff:127.0.0.1]:8787",
            "01",
            1001,
            9,
        );
        assert_eq!(found(&[mapped]), Some(1001));
        let table = format!("\n{}", line("[::1]:50000", "[::1]:8787", "01", 1001, 9));
        let six = owner_in(&table, at("[::1]:50000"), at("[::1]:8787"));
        assert_eq!(six, Some(1001));
        assert_eq!(owner_in(&table, at(CLIENT), at(PANEL)), None);
    }

    /// The kernel's real tables, in IPv4, IPv6, and one in the other.
    #[tokio::test]
    async fn test_our_own_connections_are_let_in() {
        for (listen, connect) in [
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.1", "::ffff:127.0.0.1"),
            ("::1", "::1"),
        ] {
            let ip: IpAddr = listen.parse().unwrap();
            let listener = TcpListener::bind((ip, 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut listener = OnlyThisUser::new(listener);
            let to = SocketAddr::new(connect.parse().unwrap(), port);
            let client = TcpStream::connect(to).await.unwrap();
            let accepted = tokio::time::timeout(Duration::from_secs(5), listener.accept());
            let (_stream, from) = accepted.await.expect("let in");
            assert_eq!(plain(from), plain(client.local_addr().unwrap()));
        }
    }

    #[tokio::test]
    async fn test_anothers_connection_is_closed_and_the_next_of_ours_is_let_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = listener.local_addr().unwrap();
        // As if this program were another user's
        let mut others = OnlyThisUser::new(listener);
        others.user += 1;
        let mut client = TcpStream::connect(to).await.unwrap();
        let mut said = Vec::new();
        tokio::select! {
            _ = others.accept() => panic!("let in"),
            read = client.read_to_end(&mut said) => assert!(read.is_err() || said.is_empty()),
        }
        others.user -= 1;
        let _client = TcpStream::connect(to).await.unwrap();
        let accepted = tokio::time::timeout(Duration::from_secs(5), others.accept());
        accepted.await.expect("let in");
    }

    #[tokio::test]
    async fn test_a_client_that_is_gone_is_nobody() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut panel = OnlyThisUser::new(listener);
        drop(
            TcpStream::connect(panel.local_addr().unwrap())
                .await
                .unwrap(),
        );
        let accepted = tokio::time::timeout(Duration::from_millis(300), panel.accept());
        assert!(accepted.await.is_err(), "not let in");
    }
}
