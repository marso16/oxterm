//! The network side of a GUI session.
//!
//! An SSH session runs as a task on the tokio runtime and talks to the UI
//! thread through two channels: [`ToServer`] carries keystrokes and resizes
//! up, [`FromServer`] carries terminal output, status changes and questions
//! for the user down. Every message sent to the UI also requests a repaint.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;

use anyhow::Result;
use oxterm::config::Protocol;
use oxterm::forward::{self, Forward, RemoteTable};
use oxterm::jump::Jump;
use oxterm::prompt::Prompter;
use oxterm::serial::{self, SerialConfig};
use oxterm::ssh::{self, SharedPrompter};
use oxterm::telnet::Telnet;
use russh::ChannelMsg;
use russh::client::Handle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::files;

/// Where to connect and how to log in.
#[derive(Clone, Debug)]
pub struct ConnectParams {
    pub protocol: Protocol,
    /// The host, or for serial sessions the serial line ("COM3").
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity: Option<PathBuf>,
    /// Go through this SSH server first. SSH only.
    pub jump: Option<Jump>,
    /// Port forwards to start once logged in.
    pub forwards: Vec<Forward>,
    /// Serial settings, for serial sessions.
    pub serial: Option<SerialConfig>,
    /// Typed into the shell once it's open.
    pub on_login: String,
    /// The saved session's name, if it came from one.
    pub name: Option<String>,
}

impl ConnectParams {
    /// For titles and messages: the saved name, else `user@host`.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None if self.user.is_empty() => self.host.clone(),
            None => format!("{}@{}", self.user, self.host),
        }
    }
}

/// UI -> network.
pub enum ToServer {
    Input(Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Start a file transfer (SFTP) session on the same connection; the
    /// answer is `FromServer::Files`. SSH only.
    OpenFiles,
}

/// Network -> UI.
pub enum FromServer {
    Status(String),
    Connected,
    Output(Vec<u8>),
    Prompt(PromptRequest),
    /// Logged in as this user (asked for if none was given), so a reconnect
    /// doesn't ask again.
    LoggedIn(String),
    /// The file transfer session asked for with `ToServer::OpenFiles`.
    Files(files::Remote),
    Closed(CloseReason),
}

/// Why a session ended; decides whether reconnecting automatically makes sense.
#[derive(Debug)]
pub enum CloseReason {
    /// The remote shell ended, i.e. the user logged out. Carries the exit
    /// status if the server sent one.
    Exited(Option<u32>),
    /// An established connection dropped.
    Lost(String),
    /// The server couldn't be reached, or went away while logging in.
    Unreachable(String),
    /// Something retrying won't fix: a rejected host key, a failed or
    /// cancelled login, a refused shell.
    Failed(String),
}

/// A question the UI must show; the answer goes back through `reply`.
pub struct PromptRequest {
    pub kind: PromptKind,
    pub title: String,
    pub message: String,
    pub reply: oneshot::Sender<Option<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// Yes/No. Reply `Some(_)` means yes.
    Confirm,
    /// Message with an OK button.
    Alert,
    /// Text entry; `secret` hides the input.
    Ask { secret: bool },
}

/// The UI's handle on a running session. Dropping it ends the session.
pub struct Session {
    pub params: ConnectParams,
    to_server: mpsc::UnboundedSender<ToServer>,
    from_server: std_mpsc::Receiver<FromServer>,
}

impl Session {
    pub fn start(params: ConnectParams, rt: &tokio::runtime::Handle, ctx: egui::Context) -> Self {
        let (to_server, server_rx) = mpsc::unbounded_channel();
        let (ui_tx, from_server) = std_mpsc::channel();
        let ui = UiSender { tx: ui_tx, ctx };
        let task_params = params.clone();
        rt.spawn(async move {
            let reason = run(task_params, ui.clone(), server_rx).await;
            ui.send(FromServer::Closed(reason));
        });
        Self {
            params,
            to_server,
            from_server,
        }
    }

    pub fn send(&self, msg: ToServer) {
        // If the task has ended, the UI already got (or will get) `Closed`.
        let _ = self.to_server.send(msg);
    }

    /// Messages that arrived since the last call. Never blocks.
    pub fn poll(&self) -> Vec<FromServer> {
        self.from_server.try_iter().collect()
    }
}

/// Sends to the UI thread and wakes it up.
#[derive(Clone)]
struct UiSender {
    tx: std_mpsc::Sender<FromServer>,
    ctx: egui::Context,
}

impl UiSender {
    fn send(&self, msg: FromServer) {
        if self.tx.send(msg).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

/// Shows the SSH layer's questions as dialogs and waits for the answer.
struct GuiPrompter {
    ui: UiSender,
}

impl GuiPrompter {
    fn request(&self, kind: PromptKind, title: &str, message: &str) -> Option<String> {
        let (reply, answer) = oneshot::channel();
        self.ui.send(FromServer::Prompt(PromptRequest {
            kind,
            title: title.to_string(),
            message: message.to_string(),
            reply,
        }));
        // Called from a blocking thread, so waiting here is fine. If the
        // window closes, the sender is dropped and this counts as "cancel".
        answer.blocking_recv().ok().flatten()
    }
}

impl Prompter for GuiPrompter {
    fn confirm(&self, title: &str, message: &str) -> bool {
        self.request(PromptKind::Confirm, title, message).is_some()
    }

    fn alert(&self, title: &str, message: &str) {
        self.request(PromptKind::Alert, title, message);
    }

    fn ask(&self, title: &str, prompt: &str, secret: bool) -> Option<String> {
        self.request(PromptKind::Ask { secret }, title, prompt)
    }
}

async fn run(
    params: ConnectParams,
    ui: UiSender,
    from_ui: mpsc::UnboundedReceiver<ToServer>,
) -> CloseReason {
    match params.protocol {
        Protocol::Ssh => run_ssh(params, ui, from_ui).await,
        Protocol::Telnet => run_telnet(&params, &ui, from_ui).await,
        Protocol::Serial => run_serial(&params, &ui, from_ui).await,
    }
}

async fn run_ssh(
    params: ConnectParams,
    ui: UiSender,
    from_ui: mpsc::UnboundedReceiver<ToServer>,
) -> CloseReason {
    let remote = RemoteTable::default();
    let session = match login(&params, &ui, remote.clone()).await {
        Ok(session) => Arc::new(session),
        Err(e) if ssh::is_network_error(&e) => return CloseReason::Unreachable(format!("{e:#}")),
        Err(e) => return CloseReason::Failed(format!("{e:#}")),
    };
    if !params.forwards.is_empty() {
        ui.send(FromServer::Status("Starting port forwards…".into()));
    }
    // Kept until the shell ends: dropping it closes the local ports.
    let (_forwards, reports) = forward::start(&session, &params.forwards, &remote).await;
    shell(session, &ui, from_ui, reports, &params.on_login).await
}

/// Connect, check the host key and log in.
async fn login(
    params: &ConnectParams,
    ui: &UiSender,
    remote: RemoteTable,
) -> Result<Handle<ssh::Client>> {
    let prompter: SharedPrompter = Arc::new(GuiPrompter { ui: ui.clone() });

    let mut session = match &params.jump {
        None => {
            ui.send(FromServer::Status(format!(
                "Connecting to {}:{}…",
                params.host, params.port
            )));
            ssh::connect(&params.host, params.port, prompter.clone(), remote).await?
        }
        Some(jump) => {
            ui.send(FromServer::Status(format!(
                "Connecting to the jump host {}…",
                jump.label()
            )));
            let via =
                ssh::login_jump(jump, &params.user, params.identity.as_deref(), &prompter).await?;
            ui.send(FromServer::Status(format!(
                "Connecting to {}:{} through {}…",
                params.host, params.port, jump.host
            )));
            ssh::connect_via(via, &params.host, params.port, prompter.clone(), remote).await?
        }
    };

    let user = if params.user.is_empty() {
        ssh::ask_login_name(&prompter, &params.host).await?
    } else {
        params.user.clone()
    };
    ui.send(FromServer::Status(format!("Authenticating as {user}…")));
    ssh::authenticate(
        &mut session,
        &user,
        &params.host,
        params.identity.as_deref(),
        &prompter,
    )
    .await?;
    ui.send(FromServer::LoggedIn(user));
    Ok(session)
}

/// Open the shell and pass data both ways until it ends. `reports` says how
/// starting the port forwards went; it's printed above the shell's output.
async fn shell(
    session: Arc<Handle<ssh::Client>>,
    ui: &UiSender,
    mut from_ui: mpsc::UnboundedReceiver<ToServer>,
    reports: Vec<forward::Report>,
    on_login: &str,
) -> CloseReason {
    // Errors here mean the connection broke, unless they clearly didn't
    // (e.g. the server refused a terminal).
    let broke = |e: anyhow::Error| {
        let msg = format!("{e:#}");
        if ssh::is_network_error(&e) {
            CloseReason::Lost(msg)
        } else {
            CloseReason::Failed(msg)
        }
    };

    let (cols, rows) = latest_size(&mut from_ui);

    let opened = async {
        let channel = session.channel_open_session().await?;
        channel
            .request_pty(false, "xterm-256color", cols.into(), rows.into(), 0, 0, &[])
            .await?;
        channel.request_shell(true).await?;
        anyhow::Ok(channel)
    };
    let mut channel = match opened.await {
        Ok(channel) => channel,
        Err(e) => return broke(e),
    };
    ui.send(FromServer::Connected);
    for report in reports {
        // Dim when it worked, yellow when it didn't.
        let style = if report.ok { "2" } else { "33" };
        let line = format!("\x1b[{style}m{}\x1b[0m\r\n", report.text);
        ui.send(FromServer::Output(line.into_bytes()));
    }
    if let Some(keys) = login_keystrokes(on_login)
        && let Err(e) = channel.data_bytes(keys).await
    {
        return broke(e.into());
    }

    let mut exit_status = None;
    let mut exited = false;
    let reason = loop {
        tokio::select! {
            msg = from_ui.recv() => {
                let sent = match msg {
                    Some(ToServer::Input(bytes)) => channel.data_bytes(bytes).await,
                    Some(ToServer::Resize { cols, rows }) => {
                        channel.window_change(cols.into(), rows.into(), 0, 0).await
                    }
                    Some(ToServer::OpenFiles) => {
                        ui.send(FromServer::Files(files::start(session.clone(), ui.ctx.clone())));
                        Ok(())
                    }
                    // The UI dropped its handle: the tab or window was closed.
                    None => break CloseReason::Exited(None),
                };
                if let Err(e) = sent {
                    break broke(e.into());
                }
            }
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Data { data }) => ui.send(FromServer::Output(data.to_vec())),
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    ui.send(FromServer::Output(data.to_vec()));
                }
                Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                    exit_status = Some(code);
                    exited = true;
                }
                Some(ChannelMsg::ExitSignal { .. }) => exited = true,
                // The server closed the shell's channel on purpose.
                Some(ChannelMsg::Close) => break CloseReason::Exited(exit_status),
                // The connection itself went away.
                None if exited => break CloseReason::Exited(exit_status),
                None => break CloseReason::Lost("the network connection closed unexpectedly".into()),
                Some(_) => {}
            },
        }
    };

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    reason
}

/// The UI reports its size as soon as it lays out; use the latest one.
/// Keystrokes typed before the session is open are dropped.
fn latest_size(from_ui: &mut mpsc::UnboundedReceiver<ToServer>) -> (u16, u16) {
    let (mut cols, mut rows) = (80u16, 24u16);
    while let Ok(msg) = from_ui.try_recv() {
        if let ToServer::Resize { cols: c, rows: r } = msg {
            (cols, rows) = (c, r);
        }
    }
    (cols, rows)
}

/// The session's "after login" commands as keystrokes: one line each,
/// every line ending with Enter.
fn login_keystrokes(on_login: &str) -> Option<Vec<u8>> {
    if on_login.trim().is_empty() {
        return None;
    }
    let mut text = on_login
        .trim_end()
        .replace("\r\n", "\n")
        .replace('\n', "\r");
    text.push('\r');
    Some(text.into_bytes())
}

/// How long to wait for a Telnet server to accept the connection.
const TELNET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A Telnet session: no login dialogs, the server asks in the terminal.
async fn run_telnet(
    params: &ConnectParams,
    ui: &UiSender,
    mut from_ui: mpsc::UnboundedReceiver<ToServer>,
) -> CloseReason {
    let (host, port) = (params.host.as_str(), params.port);
    ui.send(FromServer::Status(format!("Connecting to {host}:{port}…")));
    let connect = tokio::net::TcpStream::connect((host, port));
    let stream = match tokio::time::timeout(TELNET_CONNECT_TIMEOUT, connect).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            return CloseReason::Unreachable(format!("could not connect to {host}:{port}: {e}"));
        }
        Err(_) => {
            return CloseReason::Unreachable(format!(
                "could not connect to {host}:{port}: connection timed out"
            ));
        }
    };
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();

    let mut telnet = Telnet::new();
    let (cols, rows) = latest_size(&mut from_ui);
    let _ = telnet.resize(cols, rows);
    let lost = |e: std::io::Error| CloseReason::Lost(e.to_string());
    if let Err(e) = writer.write_all(&telnet.greeting()).await {
        return lost(e);
    }
    ui.send(FromServer::Connected);
    if let Some(keys) = login_keystrokes(&params.on_login)
        && let Err(e) = writer.write_all(&telnet.send(&keys)).await
    {
        return lost(e);
    }

    let mut buf = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            msg = from_ui.recv() => {
                let bytes = match msg {
                    Some(ToServer::Input(keys)) => telnet.send(&keys),
                    Some(ToServer::Resize { cols, rows }) => telnet.resize(cols, rows),
                    Some(ToServer::OpenFiles) => Vec::new(),
                    None => return CloseReason::Exited(None),
                };
                if !bytes.is_empty()
                    && let Err(e) = writer.write_all(&bytes).await
                {
                    return lost(e);
                }
            }
            read = reader.read(&mut buf) => match read {
                // The server hung up, e.g. after "logout".
                Ok(0) => return CloseReason::Exited(None),
                Ok(n) => {
                    let (text, replies) = telnet.receive(&buf[..n]);
                    if !text.is_empty() {
                        ui.send(FromServer::Output(text));
                    }
                    if !replies.is_empty()
                        && let Err(e) = writer.write_all(&replies).await
                    {
                        return lost(e);
                    }
                }
                Err(e) => return lost(e),
            },
        }
    }
}

/// A serial session. The port is read on its own thread, since serial
/// ports can't be read asynchronously with the standard library.
async fn run_serial(
    params: &ConnectParams,
    ui: &UiSender,
    mut from_ui: mpsc::UnboundedReceiver<ToServer>,
) -> CloseReason {
    let config = params.serial.unwrap_or_default();
    let line = params.host.trim().to_string();
    ui.send(FromServer::Status(format!("Opening {line} ({config})…")));
    let opening = {
        let line = line.clone();
        tokio::task::spawn_blocking(move || serial::open(&line, &config)).await
    };
    let port = match opening {
        Ok(Ok(port)) => port,
        Ok(Err(e)) => return CloseReason::Failed(format!("{e:#}")),
        Err(e) => return CloseReason::Failed(e.to_string()),
    };
    let writer = match port.try_clone() {
        Ok(w) => Arc::new(Mutex::new(w)),
        Err(e) => return CloseReason::Failed(format!("could not use {line}: {e}")),
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (data_tx, mut data_rx) = mpsc::unbounded_channel::<std::io::Result<Vec<u8>>>();
    {
        let stop = stop.clone();
        let mut port = port;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            // Reads time out every 100 ms (see `serial::open`), so `stop`
            // is noticed soon after the session ends.
            while !stop.load(Ordering::Relaxed) {
                match port.read(&mut buf) {
                    Ok(0) => {}
                    Ok(n) => {
                        if data_tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = data_tx.send(Err(e));
                        break;
                    }
                }
            }
        });
    }

    let write = |bytes: Vec<u8>| {
        let writer = writer.clone();
        tokio::task::spawn_blocking(move || {
            let mut port = writer.lock().unwrap_or_else(|e| e.into_inner());
            port.write_all(&bytes).and_then(|()| port.flush())
        })
    };

    ui.send(FromServer::Connected);
    let failed = |e: std::io::Error| CloseReason::Failed(format!("{line}: {e}"));
    let mut reason = None;
    if let Some(keys) = login_keystrokes(&params.on_login)
        && let Ok(Err(e)) = write(keys).await
    {
        reason = Some(failed(e));
    }
    let reason = match reason {
        Some(r) => r,
        None => loop {
            tokio::select! {
                msg = from_ui.recv() => match msg {
                    Some(ToServer::Input(bytes)) => {
                        if let Ok(Err(e)) = write(bytes).await {
                            break failed(e);
                        }
                    }
                    Some(ToServer::Resize { .. } | ToServer::OpenFiles) => {}
                    None => break CloseReason::Exited(None),
                },
                data = data_rx.recv() => match data {
                    Some(Ok(bytes)) => ui.send(FromServer::Output(bytes)),
                    // E.g. the USB adapter was unplugged.
                    Some(Err(e)) => break failed(e),
                    None => break CloseReason::Failed(format!("{line} stopped responding")),
                },
            }
        },
    };
    stop.store(true, Ordering::Relaxed);
    reason
}
