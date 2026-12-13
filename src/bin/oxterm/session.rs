//! The network side of a GUI session.
//!
//! An SSH session runs as a task on the tokio runtime and talks to the UI
//! thread through two channels: [`ToServer`] carries keystrokes and resizes
//! up, [`FromServer`] carries terminal output, status changes and questions
//! for the user down. Every message sent to the UI also requests a repaint.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;

use eframe::egui;

use anyhow::Result;
use oxterm::forward::{self, Forward, RemoteTable};
use oxterm::prompt::Prompter;
use oxterm::ssh::{self, SharedPrompter};
use russh::ChannelMsg;
use russh::client::Handle;
use tokio::sync::{mpsc, oneshot};

/// Where to connect and how to log in.
#[derive(Clone, Debug)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity: Option<PathBuf>,
    /// Port forwards to start once logged in.
    pub forwards: Vec<Forward>,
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
    Resize { cols: u16, rows: u16 },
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
    shell(session, &ui, from_ui, reports).await
}

/// Connect, check the host key and log in.
async fn login(
    params: &ConnectParams,
    ui: &UiSender,
    remote: RemoteTable,
) -> Result<Handle<ssh::Client>> {
    let prompter: SharedPrompter = Arc::new(GuiPrompter { ui: ui.clone() });

    ui.send(FromServer::Status(format!(
        "Connecting to {}:{}…",
        params.host, params.port
    )));
    let mut session = ssh::connect(&params.host, params.port, prompter.clone(), remote).await?;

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

    // The UI reports its size as soon as it lays out; use the latest one.
    // Keystrokes typed before the shell exists are dropped.
    let (mut cols, mut rows) = (80u16, 24u16);
    while let Ok(msg) = from_ui.try_recv() {
        if let ToServer::Resize { cols: c, rows: r } = msg {
            (cols, rows) = (c, r);
        }
    }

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
