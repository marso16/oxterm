//! Port forwarding through an SSH connection, like OpenSSH's `-L`, `-R` and
//! `-D` options and PuTTY's "Tunnels" panel.
//!
//! - **Local** (`L 8080:localhost:80`): Oxterm listens on port 8080 of this
//!   PC; each connection is carried to the server, which connects to
//!   `localhost:80` as seen from the server.
//! - **Remote** (`R 9000:localhost:3000`): the server listens on its port
//!   9000; each connection is carried back here, and Oxterm connects to
//!   `localhost:3000` as seen from this PC.
//! - **Dynamic** (`D 1080`): Oxterm runs a SOCKS 4/5 proxy on port 1080 of
//!   this PC; programs using it reach any host the server can reach.
//!
//! Forwards are written as text in the same form as OpenSSH's options, with
//! the letter first: `L [bind:]port:host:hostport`, `R [bind:]port:host:hostport`
//! or `D [bind:]port`. IPv6 addresses go in brackets: `L [::1]:8080:db:5432`.
//! Without a bind address only this PC (or, for remote forwards, only the
//! server itself) can use the forwarded port; `*` opens it to the network.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, Handle};
use russh::{Channel, ChannelOpenFailure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

use crate::ssh::Client;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Local,
    Remote,
    Dynamic,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Local, Kind::Remote, Kind::Dynamic];

    /// The letter used in the text form, as in OpenSSH's `-L`, `-R`, `-D`.
    pub fn letter(self) -> char {
        match self {
            Kind::Local => 'L',
            Kind::Remote => 'R',
            Kind::Dynamic => 'D',
        }
    }

    pub fn from_letter(c: char) -> Option<Self> {
        match c.to_ascii_uppercase() {
            'L' => Some(Kind::Local),
            'R' => Some(Kind::Remote),
            'D' => Some(Kind::Dynamic),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Local => "Local",
            Kind::Remote => "Remote",
            Kind::Dynamic => "Dynamic",
        }
    }

    /// One line explaining what this kind does, for tooltips.
    pub fn help(self) -> &'static str {
        match self {
            Kind::Local => {
                "A port on this PC leads to a host the server can reach.\n\
                 Source: port on this PC, e.g. 8080.  Destination: host:port as seen from the server, e.g. localhost:80."
            }
            Kind::Remote => {
                "A port on the server leads to a host this PC can reach.\n\
                 Source: port on the server, e.g. 9000.  Destination: host:port as seen from this PC, e.g. localhost:3000."
            }
            Kind::Dynamic => {
                "A SOCKS proxy on this PC: programs set to use it reach any host the server can reach.\n\
                 Source: port on this PC, e.g. 1080.  No destination."
            }
        }
    }
}

/// One port forward. Saved in the config file as its text form (see the
/// module docs), e.g. `"L 8080:localhost:80"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Forward {
    pub kind: Kind,
    /// Address to listen on. `None` means loopback only; `Some("*")` means
    /// every interface.
    pub bind: Option<String>,
    /// Port to listen on: on this PC for local and dynamic forwards, on the
    /// server for remote ones.
    pub port: u16,
    /// Where connections go. Empty for dynamic forwards.
    pub host: String,
    pub host_port: u16,
}

impl Forward {
    /// Build from the two halves the session form shows: the source
    /// (`[bind:]port`) and the destination (`host:port`, empty for dynamic).
    pub fn from_parts(kind: Kind, source: &str, destination: &str) -> Result<Self, String> {
        let source = split_fields(source.trim())?;
        let destination = if destination.trim().is_empty() {
            Vec::new()
        } else {
            split_fields(destination.trim())?
        };
        Self::from_fields(kind, &source, &destination)
    }

    fn from_fields(kind: Kind, source: &[String], destination: &[String]) -> Result<Self, String> {
        let (bind, port) = match source {
            [port] => (None, port),
            [bind, port] => (Some(bind), port),
            [] => return Err("Enter the source port.".into()),
            _ => {
                return Err(
                    "Write the source as a port (8080) or address:port (0.0.0.0:8080).".into(),
                );
            }
        };
        let port = parse_port(port, "source")?;
        // An empty address (":8080") means every interface, as in OpenSSH.
        let bind = bind.map(|b| {
            if b.is_empty() {
                "*".to_string()
            } else {
                b.clone()
            }
        });

        let (host, host_port) = match (kind, destination) {
            (Kind::Dynamic, []) => (String::new(), 0),
            (Kind::Dynamic, _) => {
                return Err(
                    "A dynamic forward has no destination: each program using the proxy says where it wants to go."
                        .into(),
                );
            }
            (_, [host, port]) => {
                if host.is_empty() {
                    return Err("Enter the destination host.".into());
                }
                (host.clone(), parse_port(port, "destination")?)
            }
            (_, []) => return Err("Enter the destination as host:port, e.g. localhost:80.".into()),
            (_, _) => return Err("Write the destination as host:port, e.g. localhost:80.".into()),
        };
        Ok(Self {
            kind,
            bind,
            port,
            host,
            host_port,
        })
    }

    /// `[bind:]port`, as typed in the form's source field.
    pub fn source(&self) -> String {
        match &self.bind {
            Some(bind) => format!("{}:{}", bracket(bind), self.port),
            None => self.port.to_string(),
        }
    }

    /// `host:port`, or empty for a dynamic forward.
    pub fn destination(&self) -> String {
        match self.kind {
            Kind::Dynamic => String::new(),
            _ => format!("{}:{}", bracket(&self.host), self.host_port),
        }
    }

    /// The same forward as an OpenSSH option, e.g. `-L 8080:localhost:80`.
    pub fn ssh_option(&self) -> String {
        let spec = self.to_string();
        format!("-{}{}", self.kind.letter(), &spec[1..])
    }

    /// Where Oxterm listens for a local or dynamic forward.
    fn local_address(&self) -> &str {
        match self.bind.as_deref() {
            None => "127.0.0.1",
            Some("*") => "0.0.0.0",
            Some(addr) => addr,
        }
    }

    /// The address asked of the server for a remote forward, as OpenSSH
    /// sends it: "localhost" for loopback only, "" for every interface.
    fn remote_address(&self) -> &str {
        match self.bind.as_deref() {
            None => "localhost",
            Some("*") => "",
            Some(addr) => addr,
        }
    }

    /// A sentence for the terminal when the forward starts.
    pub fn describe(&self) -> String {
        match self.kind {
            Kind::Local => format!(
                "Forwarding local port {} to {} (through the server)",
                self.source(),
                self.destination()
            ),
            Kind::Remote => format!(
                "Forwarding server port {} to {} (through this PC)",
                self.source(),
                self.destination()
            ),
            Kind::Dynamic => format!("SOCKS proxy on local port {}", self.source()),
        }
    }
}

impl fmt::Display for Forward {
    /// `L 8080:localhost:80`, `R 9000:localhost:3000`, `D 1080`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind.letter(), self.source())?;
        if self.kind != Kind::Dynamic {
            write!(f, ":{}", self.destination())?;
        }
        Ok(())
    }
}

impl FromStr for Forward {
    type Err = String;

    /// Parse the text form. The letter may be followed by a space or not
    /// (`L8080:localhost:80` works too).
    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let mut chars = text.chars();
        let kind = chars.next().and_then(Kind::from_letter).ok_or_else(|| {
            format!("'{text}' should start with L (local), R (remote) or D (dynamic).")
        })?;
        let fields = split_fields(chars.as_str().trim())?;
        let (source, destination) = match kind {
            Kind::Dynamic => (&fields[..], &[][..]),
            _ if fields.len() >= 2 => fields.split_at(fields.len() - 2),
            _ => (&fields[..], &[][..]),
        };
        Self::from_fields(kind, source, destination).map_err(|e| format!("'{text}': {e}"))
    }
}

impl TryFrom<String> for Forward {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Forward> for String {
    fn from(f: Forward) -> Self {
        f.to_string()
    }
}

/// Check a session's forwards together: two forwards can't listen on the
/// same port at the same address.
pub fn check_list(forwards: &[Forward]) -> Result<(), String> {
    for (i, a) in forwards.iter().enumerate() {
        for b in &forwards[..i] {
            // Local and dynamic forwards both listen on this PC.
            let same_side = (a.kind == Kind::Remote) == (b.kind == Kind::Remote);
            if same_side && a.port == b.port && a.bind == b.bind {
                let side = if a.kind == Kind::Remote {
                    "server"
                } else {
                    "local"
                };
                return Err(format!(
                    "Two port forwards use the same {side} port {}.",
                    a.source()
                ));
            }
        }
    }
    Ok(())
}

/// Split `a:b:c` on colons, keeping `[...]` (IPv6 addresses) whole and
/// dropping the brackets.
fn split_fields(text: &str) -> Result<Vec<String>, String> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if text.chars().any(char::is_whitespace) {
        return Err(format!("'{text}' can't contain spaces."));
    }
    let mut fields = Vec::new();
    let mut rest = text;
    loop {
        let (field, after) = if let Some(inner) = rest.strip_prefix('[') {
            let end = inner
                .find(']')
                .ok_or_else(|| format!("'{text}' is missing a closing ']'."))?;
            let after = &inner[end + 1..];
            if !(after.is_empty() || after.starts_with(':')) {
                return Err(format!("'{text}': expected ':' after ']'."));
            }
            (&inner[..end], after)
        } else {
            match rest.find(':') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            }
        };
        fields.push(field.to_string());
        match after.strip_prefix(':') {
            Some(next) => rest = next,
            None => break,
        }
    }
    if fields.len() > 4 {
        return Err(format!(
            "'{text}' has too many ':'. Put IPv6 addresses in brackets, e.g. [::1]."
        ));
    }
    Ok(fields)
}

fn parse_port(text: &str, which: &str) -> Result<u16, String> {
    match text.parse::<u16>() {
        Ok(0) | Err(_) if text.is_empty() => Err(format!("Enter the {which} port.")),
        Ok(0) | Err(_) => Err(format!("'{text}' is not a valid {which} port.")),
        Ok(port) => Ok(port),
    }
}

/// Put an IPv6 address back in brackets.
fn bracket(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

// ------------------------------------------------------------------ running

/// The remote forwards of one connection, so the SSH handler knows where to
/// connect when the server passes on a connection: port on the server ->
/// destination host and port.
#[derive(Clone, Default)]
pub struct RemoteTable(Arc<Mutex<Vec<(u32, String, u16)>>>);

impl RemoteTable {
    fn add(&self, port: u32, host: &str, host_port: u16) {
        self.lock().push((port, host.to_string(), host_port));
    }

    fn remove(&self, port: u32) {
        self.lock().retain(|(p, ..)| *p != port);
    }

    fn target(&self, port: u32) -> Option<(String, u16)> {
        self.lock()
            .iter()
            .find(|(p, ..)| *p == port)
            .map(|(_, h, hp)| (h.clone(), *hp))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(u32, String, u16)>> {
        // A panic while holding the lock can't leave the list half-changed.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called by the SSH handler when the server opens a channel for a
    /// remote forward. Connects to the destination on a separate task, so
    /// a slow connect doesn't hold up the whole SSH connection.
    pub(crate) fn serve(
        &self,
        channel: Channel<client::Msg>,
        port: u32,
        reply: client::ChannelOpenHandle,
    ) {
        let Some((host, host_port)) = self.target(port) else {
            // Not a port we asked for; dropping `reply` refuses it.
            return;
        };
        tokio::spawn(async move {
            match connect_timeout(&host, host_port).await {
                Ok(socket) => {
                    reply.accept().await;
                    bridge(socket, channel).await;
                }
                Err(_) => reply.reject(ChannelOpenFailure::ConnectFailed).await,
            }
        });
    }
}

/// The running forwards of a connection. Dropping it closes the local
/// listening ports, so a reconnect can open them again. Remote forwards end
/// with the connection.
#[derive(Default)]
pub struct Running {
    tasks: Vec<AbortHandle>,
}

impl Drop for Running {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// How starting one forward went, for showing to the user.
pub struct Report {
    pub ok: bool,
    pub text: String,
}

/// Start `forwards` on a logged-in connection. A forward that can't start
/// (say, its port is taken) is reported and the others still run, as in
/// OpenSSH and PuTTY.
pub async fn start(
    session: &Arc<Handle<Client>>,
    forwards: &[Forward],
    remote: &RemoteTable,
) -> (Running, Vec<Report>) {
    let mut running = Running::default();
    let mut reports = Vec::new();
    for f in forwards {
        let result = match f.kind {
            Kind::Local | Kind::Dynamic => match listen(f.local_address(), f.port).await {
                Ok(listener) => {
                    let task = tokio::spawn(accept_loop(listener, session.clone(), f.clone()));
                    running.tasks.push(task.abort_handle());
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Kind::Remote => {
                // Register first: the server may pass on a connection as
                // soon as it agrees, before the reply below is read.
                let port = u32::from(f.port);
                remote.add(port, &f.host, f.host_port);
                match session.tcpip_forward(f.remote_address(), port).await {
                    Ok(_) => Ok(()),
                    Err(e) => {
                        remote.remove(port);
                        Err(match e {
                            russh::Error::RequestDenied => {
                                "the server refused (the port may be in use, or forwarding is turned off on the server)"
                                    .to_string()
                            }
                            e => e.to_string(),
                        })
                    }
                }
            }
        };
        reports.push(match result {
            Ok(()) => Report {
                ok: true,
                text: f.describe(),
            },
            Err(e) => Report {
                ok: false,
                text: format!("Port forward {f} failed: {e}"),
            },
        });
    }
    (running, reports)
}

async fn listen(address: &str, port: u16) -> Result<TcpListener, String> {
    TcpListener::bind((address, port))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => format!("port {port} is already in use on this PC"),
            std::io::ErrorKind::PermissionDenied => {
                format!("not allowed to listen on port {port} on this PC")
            }
            _ => format!("could not listen on {address}:{port}: {e}"),
        })
}

/// Accept connections on a local or dynamic forward's port until stopped.
async fn accept_loop(listener: TcpListener, session: Arc<Handle<Client>>, forward: Forward) {
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // E.g. out of file handles: wait a little rather than spin.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let _ = socket.set_nodelay(true);
        let session = session.clone();
        let forward = forward.clone();
        tokio::spawn(async move {
            match forward.kind {
                Kind::Dynamic => socks(socket, peer, &session).await,
                _ => {
                    if let Ok(channel) =
                        open(&session, &forward.host, forward.host_port, peer).await
                    {
                        bridge(socket, channel).await;
                    }
                    // On failure, dropping the socket tells the program.
                }
            }
        });
    }
}

/// Ask the server to connect to `host:port` for a connection from `peer`.
async fn open(
    session: &Handle<Client>,
    host: &str,
    port: u16,
    peer: SocketAddr,
) -> Result<Channel<client::Msg>, russh::Error> {
    session
        .channel_open_direct_tcpip(
            host,
            u32::from(port),
            peer.ip().to_string(),
            u32::from(peer.port()),
        )
        .await
}

/// Copy data both ways until either side closes.
async fn bridge(mut socket: TcpStream, channel: Channel<client::Msg>) {
    let mut stream = channel.into_stream();
    let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
}

async fn connect_timeout(host: &str, port: u16) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await {
        Ok(result) => {
            let socket = result?;
            let _ = socket.set_nodelay(true);
            Ok(socket)
        }
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

// -------------------------------------------------------------------- SOCKS

/// The SOCKS version a client spoke, so the reply uses the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Socks {
    V4,
    V5,
}

/// Serve one SOCKS client: read where it wants to go, ask the server to
/// connect there, then pass data both ways.
async fn socks(mut socket: TcpStream, peer: SocketAddr, session: &Handle<Client>) {
    // A client that doesn't finish the handshake soon is dropped.
    let request = tokio::time::timeout(SOCKS_HANDSHAKE_TIMEOUT, socks_request(&mut socket)).await;
    let Ok(Ok((version, host, port))) = request else {
        return;
    };
    match open(session, &host, port, peer).await {
        Ok(channel) => {
            if socket.write_all(&socks_reply(version, true)).await.is_ok() {
                bridge(socket, channel).await;
            }
        }
        Err(_) => {
            let _ = socket.write_all(&socks_reply(version, false)).await;
        }
    }
}

const SOCKS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Read a SOCKS 4, 4a or 5 CONNECT request (no authentication). Returns the
/// version and the requested host and port. Anything else is refused with
/// the proper reply.
async fn socks_request<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
) -> std::io::Result<(Socks, String, u16)> {
    let invalid = |msg: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_string());
    match s.read_u8().await? {
        5 => {
            let count = s.read_u8().await?;
            let mut methods = vec![0; usize::from(count)];
            s.read_exact(&mut methods).await?;
            // 0 = no authentication, the only method offered.
            if !methods.contains(&0) {
                s.write_all(&[5, 0xff]).await?;
                return Err(invalid("SOCKS client wants authentication"));
            }
            s.write_all(&[5, 0]).await?;

            let mut head = [0u8; 4]; // version, command, reserved, address type
            s.read_exact(&mut head).await?;
            if head[0] != 5 {
                return Err(invalid("bad SOCKS 5 request"));
            }
            let host = match head[3] {
                1 => {
                    let mut ip = [0u8; 4];
                    s.read_exact(&mut ip).await?;
                    Ipv4Addr::from(ip).to_string()
                }
                3 => {
                    let len = s.read_u8().await?;
                    let mut name = vec![0; usize::from(len)];
                    s.read_exact(&mut name).await?;
                    String::from_utf8(name).map_err(|_| invalid("bad host name"))?
                }
                4 => {
                    let mut ip = [0u8; 16];
                    s.read_exact(&mut ip).await?;
                    Ipv6Addr::from(ip).to_string()
                }
                _ => {
                    // 8 = address type not supported.
                    s.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                    return Err(invalid("unknown SOCKS address type"));
                }
            };
            let port = s.read_u16().await?;
            // Only CONNECT (1) makes sense through SSH.
            if head[1] != 1 {
                // 7 = command not supported.
                s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                return Err(invalid("unsupported SOCKS command"));
            }
            Ok((Socks::V5, host, port))
        }
        4 => {
            let command = s.read_u8().await?;
            let port = s.read_u16().await?;
            let mut ip = [0u8; 4];
            s.read_exact(&mut ip).await?;
            read_nul_terminated(s).await?; // user id, ignored
            // SOCKS 4a: an address of 0.0.0.x (x != 0) means a host name follows.
            let host = if ip[..3] == [0, 0, 0] && ip[3] != 0 {
                read_nul_terminated(s).await?
            } else {
                Ipv4Addr::from(ip).to_string()
            };
            if command != 1 {
                s.write_all(&socks_reply(Socks::V4, false)).await?;
                return Err(invalid("unsupported SOCKS command"));
            }
            Ok((Socks::V4, host, port))
        }
        _ => Err(invalid("not a SOCKS client")),
    }
}

async fn read_nul_terminated<S: AsyncRead + Unpin>(s: &mut S) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    loop {
        match s.read_u8().await? {
            0 => break,
            b if bytes.len() < 255 => bytes.push(b),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "SOCKS field too long",
                ));
            }
        }
    }
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad SOCKS field"))
}

fn socks_reply(version: Socks, ok: bool) -> Vec<u8> {
    match (version, ok) {
        (Socks::V5, true) => vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
        // 5 = connection refused.
        (Socks::V5, false) => vec![5, 5, 0, 1, 0, 0, 0, 0, 0, 0],
        (Socks::V4, true) => vec![0, 0x5a, 0, 0, 0, 0, 0, 0],
        (Socks::V4, false) => vec![0, 0x5b, 0, 0, 0, 0, 0, 0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Forward {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn text_form_round_trips() {
        for text in [
            "L 8080:localhost:80",
            "L 0.0.0.0:8080:db.internal:5432",
            "L [::1]:8080:[fe80::1]:22",
            "L *:8080:localhost:80",
            "R 9000:localhost:3000",
            "R *:9000:127.0.0.1:3000",
            "D 1080",
            "D 0.0.0.0:1080",
        ] {
            assert_eq!(parse(text).to_string(), text);
        }
        // No space after the letter, lower case, extra spaces.
        assert_eq!(
            parse("  l8080:localhost:80 ").to_string(),
            "L 8080:localhost:80"
        );
        assert_eq!(parse("d1080").to_string(), "D 1080");
    }

    #[test]
    fn fields_are_read_like_openssh() {
        let f = parse("L 127.0.0.2:8080:example.com:443");
        assert_eq!(f.kind, Kind::Local);
        assert_eq!(f.bind.as_deref(), Some("127.0.0.2"));
        assert_eq!(
            (f.port, f.host.as_str(), f.host_port),
            (8080, "example.com", 443)
        );
        assert_eq!(f.local_address(), "127.0.0.2");

        let f = parse("L 8080:[2001:db8::5]:80");
        assert_eq!(f.bind, None);
        assert_eq!(f.host, "2001:db8::5");
        assert_eq!(f.local_address(), "127.0.0.1");

        // An empty bind address means every interface.
        let f = parse("R :9000:localhost:3000");
        assert_eq!(f.bind.as_deref(), Some("*"));
        assert_eq!(f.remote_address(), "");
        assert_eq!(parse("R 9000:localhost:3000").remote_address(), "localhost");
        assert_eq!(parse("D *:1080").local_address(), "0.0.0.0");
    }

    #[test]
    fn bad_forwards_are_explained() {
        for text in [
            "",
            "X 80:h:80",
            "L 8080",
            "L 8080:localhost",
            "L 0:localhost:80",
            "L 8080:localhost:0",
            "L 70000:localhost:80",
            "L 8080::80",
            "L a:b:c:d:e",
            "L ::1:8080:h:80",
            "L [::1:8080:h:80",
            "D 1080:localhost:80",
            "D",
            "L 80 80:h:80",
        ] {
            assert!(text.parse::<Forward>().is_err(), "accepted '{text}'");
        }
    }

    #[test]
    fn form_parts_build_the_same_forwards() {
        let f = Forward::from_parts(Kind::Local, " 8080 ", "localhost:80").unwrap();
        assert_eq!(f, parse("L 8080:localhost:80"));
        assert_eq!(f.source(), "8080");
        assert_eq!(f.destination(), "localhost:80");

        let f = Forward::from_parts(Kind::Dynamic, "0.0.0.0:1080", "").unwrap();
        assert_eq!(f.to_string(), "D 0.0.0.0:1080");
        assert_eq!(f.ssh_option(), "-D 0.0.0.0:1080");

        assert!(Forward::from_parts(Kind::Remote, "9000", "").is_err());
        assert!(Forward::from_parts(Kind::Dynamic, "1080", "h:1").is_err());
        assert!(Forward::from_parts(Kind::Local, "", "h:80").is_err());
    }

    #[test]
    fn saved_as_strings_in_toml() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct S {
            forwards: Vec<Forward>,
        }
        let s = S {
            forwards: vec![parse("L 8080:localhost:80"), parse("D 1080")],
        };
        let text = toml::to_string(&s).unwrap();
        assert!(text.contains("\"L 8080:localhost:80\""), "{text}");
        assert_eq!(toml::from_str::<S>(&text).unwrap(), s);
        assert!(toml::from_str::<S>("forwards = [\"L 8080\"]").is_err());
    }

    #[test]
    fn clashing_ports_are_rejected() {
        let ok = [
            parse("L 8080:a:80"),
            parse("R 8080:a:80"), // the server's port 8080, not ours
            parse("L 127.0.0.2:8080:a:80"),
            parse("D 1080"),
        ];
        assert!(check_list(&ok).is_ok());
        assert!(check_list(&[parse("L 8080:a:80"), parse("D 8080")]).is_err());
        assert!(check_list(&[parse("R 9000:a:1"), parse("R 9000:b:2")]).is_err());
    }

    /// Run a SOCKS handshake against `socks_request`; returns what it read
    /// and every byte it answered.
    async fn handshake(client_bytes: &[u8]) -> (std::io::Result<(Socks, String, u16)>, Vec<u8>) {
        let (mut client, mut server) = tokio::io::duplex(1024);
        client.write_all(client_bytes).await.unwrap();
        let result = socks_request(&mut server).await;
        drop(server);
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).await.unwrap();
        (result, answer)
    }

    #[tokio::test]
    async fn socks5_requests() {
        // Greeting (no auth), then CONNECT example.com:443 by name.
        let mut bytes = vec![5, 1, 0, 5, 1, 0, 3, 11];
        bytes.extend_from_slice(b"example.com");
        bytes.extend_from_slice(&443u16.to_be_bytes());
        let (result, answer) = handshake(&bytes).await;
        assert_eq!(result.unwrap(), (Socks::V5, "example.com".into(), 443));
        assert_eq!(answer, [5, 0]);

        // CONNECT to an IPv4 address.
        let (result, _) = handshake(&[5, 1, 0, 5, 1, 0, 1, 10, 0, 0, 7, 0, 22]).await;
        assert_eq!(result.unwrap(), (Socks::V5, "10.0.0.7".into(), 22));

        // Only username/password offered: refused.
        let (result, answer) = handshake(&[5, 1, 2]).await;
        assert!(result.is_err());
        assert_eq!(answer, [5, 0xff]);

        // BIND (2) is not supported.
        let (result, answer) = handshake(&[5, 1, 0, 5, 2, 0, 1, 1, 2, 3, 4, 0, 80]).await;
        assert!(result.is_err());
        assert_eq!(answer[2..4], [5, 7]);
    }

    #[tokio::test]
    async fn socks4_and_4a_requests() {
        let (result, _) = handshake(&[4, 1, 0, 80, 192, 168, 1, 9, b'm', b'e', 0]).await;
        assert_eq!(result.unwrap(), (Socks::V4, "192.168.1.9".into(), 80));

        let mut bytes = vec![4, 1, 0x1f, 0x90, 0, 0, 0, 1, 0];
        bytes.extend_from_slice(b"intranet\0");
        let (result, _) = handshake(&bytes).await;
        assert_eq!(result.unwrap(), (Socks::V4, "intranet".into(), 8080));
    }
}
