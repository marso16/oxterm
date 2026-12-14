//! Connecting, host-key verification and authentication.
//!
//! Every question for the user goes through a [`Prompter`], so the same code
//! drives both the console client and the GUI.
//!
//! Logging in tries, like OpenSSH: keys held by an SSH agent (Pageant or
//! Windows' OpenSSH agent on Windows, `SSH_AUTH_SOCK` elsewhere), key files,
//! keyboard-interactive, then a password. A server behind a jump host is
//! reached through a channel of the jump host's connection
//! ([`connect_via`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::known_hosts::learn_known_hosts;
use russh::keys::{
    self, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh::{MethodKind, MethodSet};
use tokio::net::TcpStream;

use crate::forward::RemoteTable;
use crate::jump::Jump;
use crate::prompt::Prompter;

pub type SharedPrompter = Arc<dyn Prompter>;

/// Event handler for the SSH connection. It checks the server's host key
/// against `~/.ssh/known_hosts`, and serves connections the server passes
/// on for remote port forwards.
pub struct Client {
    host: String,
    port: u16,
    prompter: SharedPrompter,
    remote_forwards: RemoteTable,
    /// The jump host's connection this one runs through, if any. Kept here
    /// so it lives exactly as long as this connection.
    _jump: Option<Handle<Client>>,
}

impl client::Handler for Client {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_key.public_key();
        let (host, port, prompter) = (self.host.clone(), self.port, self.prompter.clone());
        // Prompting blocks until the user answers, so keep it off the async workers.
        tokio::task::spawn_blocking(move || verify_host_key(&host, port, &key, &*prompter)).await?
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.remote_forwards.serve(channel, connected_port, reply);
        Ok(())
    }
}

/// Trust on first use, like PuTTY and OpenSSH: a known matching key is
/// accepted, an unknown key needs the user's approval, a changed key is refused.
fn verify_host_key(
    host: &str,
    port: u16,
    key: &PublicKey,
    prompter: &dyn Prompter,
) -> Result<bool> {
    let fingerprint = key.fingerprint(HashAlg::Sha256);
    match keys::check_known_hosts(host, port, key) {
        Ok(true) => Ok(true),
        Ok(false) => {
            let message = format!(
                "The authenticity of host '{host}' (port {port}) can't be established.\n\
                 {} key fingerprint is:\n{fingerprint}\n\n\
                 If you trust this host, it will be added to ~/.ssh/known_hosts.\n\
                 Continue connecting?",
                key.algorithm()
            );
            if !prompter.confirm("Unknown host key", &message) {
                return Ok(false);
            }
            learn_known_hosts(host, port, key)
                .context("could not save the host key to ~/.ssh/known_hosts")?;
            Ok(true)
        }
        Err(keys::Error::KeyChanged { line }) => {
            let message = format!(
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\n\n\
                 Someone could be intercepting this connection (man-in-the-middle),\n\
                 or the server's host key was legitimately replaced.\n\n\
                 The server now offers {} key:\n{fingerprint}\n\n\
                 The saved key is on line {line} of ~/.ssh/known_hosts.\n\
                 Remove that line only if you have confirmed the change\n\
                 with the server's administrator. The connection was refused.",
                key.algorithm()
            );
            prompter.alert("Host key changed", &message);
            Ok(false)
        }
        Err(e) => Err(e).context("could not read ~/.ssh/known_hosts"),
    }
}

/// Open the TCP connection and do the SSH key exchange. `remote_forwards`
/// is filled in later by [`crate::forward::start`]; pass an empty one when
/// not forwarding.
pub async fn connect(
    host: &str,
    port: u16,
    prompter: SharedPrompter,
    remote_forwards: RemoteTable,
) -> Result<Handle<Client>> {
    let handler = Client {
        host: host.to_string(),
        port,
        prompter,
        remote_forwards,
        _jump: None,
    };
    let context = || format!("could not connect to {host}:{port}");
    // Give up on unreachable hosts after a while rather than waiting for the
    // operating system's much longer timeout. Only the TCP connection is
    // timed: the host-key question that follows waits for the user.
    let socket = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await
    {
        Ok(result) => result.with_context(context)?,
        Err(_) => {
            let timed_out =
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out");
            return Err(anyhow::Error::new(timed_out).context(context()));
        }
    };
    let _ = socket.set_nodelay(true);
    client::connect_stream(client_config(), socket, handler)
        .await
        .map_err(host_key_error)
        .with_context(context)
}

/// Like [`connect`], but through `jump`, a logged-in connection to a jump
/// host (see [`login_jump`]): the jump host opens the TCP connection to
/// `host`, and the SSH session to `host` runs inside it, end to end
/// encrypted. `host` is checked against `known_hosts` as usual.
pub async fn connect_via(
    jump: Handle<Client>,
    host: &str,
    port: u16,
    prompter: SharedPrompter,
    remote_forwards: RemoteTable,
) -> Result<Handle<Client>> {
    let context = || format!("could not connect to {host}:{port} through the jump host");
    let channel = tokio::time::timeout(
        CONNECT_TIMEOUT,
        jump.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0),
    )
    .await
    .map_err(|_| {
        anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "connection timed out",
        ))
    })
    .with_context(context)?
    .map_err(|e| match e {
        russh::Error::ChannelOpenFailure(reason) => {
            anyhow!("the jump host refused to connect to it ({reason:?})")
        }
        e => e.into(),
    })
    .with_context(context)?;
    let handler = Client {
        host: host.to_string(),
        port,
        prompter,
        remote_forwards,
        _jump: Some(jump),
    };
    client::connect_stream(client_config(), channel.into_stream(), handler)
        .await
        .map_err(host_key_error)
        .with_context(|| format!("could not connect to {host}:{port}"))
}

/// Connect to a jump host and log in to it. The user name comes from the
/// jump host, else `user` (the target's), else is asked for. The target's
/// key file, if any, is tried here too, after the agent's keys.
pub async fn login_jump(
    jump: &Jump,
    user: &str,
    identity: Option<&Path>,
    prompter: &SharedPrompter,
) -> Result<Handle<Client>> {
    let context = || format!("jump host {}", jump.label());
    let mut session = connect(
        &jump.host,
        jump.port,
        prompter.clone(),
        RemoteTable::default(),
    )
    .await
    .with_context(context)?;
    let user = if !jump.user.is_empty() {
        jump.user.clone()
    } else if !user.is_empty() {
        user.to_string()
    } else {
        ask_login_name(prompter, &jump.host).await?
    };
    authenticate(&mut session, &user, &jump.host, identity, prompter)
        .await
        .with_context(context)?;
    Ok(session)
}

/// Connection settings shared by direct and jump-host connections.
fn client_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        // Send keep-alives so idle sessions survive NAT and firewalls.
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    })
}

fn host_key_error(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<russh::Error>() {
        Some(russh::Error::UnknownKey) => anyhow!("the server's host key was not accepted"),
        _ => e,
    }
}

/// How long to wait for the server to accept the TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Whether an error means the network or the server went away, so trying
/// again later may work; as opposed to e.g. a rejected host key or a failed
/// login, which retrying won't fix.
pub fn is_network_error(error: &anyhow::Error) -> bool {
    use russh::Error as E;
    error.chain().any(|cause| {
        cause.is::<std::io::Error>()
            || matches!(
                cause.downcast_ref::<E>(),
                Some(
                    E::IO(_)
                        | E::Disconnect
                        | E::HUP
                        | E::ConnectionTimeout
                        | E::KeepaliveTimeout
                        | E::InactivityTimeout
                        | E::SendError
                        | E::RecvError
                        | E::Elapsed(_)
                )
            )
    })
}

/// Ask the user something from async code without blocking the runtime.
async fn ask(
    prompter: &SharedPrompter,
    title: &str,
    prompt: String,
    secret: bool,
) -> Result<Option<String>> {
    let (p, title) = (prompter.clone(), title.to_string());
    Ok(tokio::task::spawn_blocking(move || p.ask(&title, &prompt, secret)).await?)
}

/// Ask for the user name when none was saved, like PuTTY's "login as:".
pub async fn ask_login_name(prompter: &SharedPrompter, host: &str) -> Result<String> {
    loop {
        let prompt = format!("login as (on {host}):");
        let Some(user) = ask(prompter, "Login", prompt, false).await? else {
            bail!("login cancelled");
        };
        let user = user.trim();
        if !user.is_empty() {
            return Ok(user.to_string());
        }
    }
}

/// Try the authentication methods in the same order as OpenSSH: keys in an
/// SSH agent, key files, keyboard-interactive, then password. With a key
/// file named (`identity`), the agent is only used for that same key, which
/// saves typing its passphrase when Pageant already has it.
pub async fn authenticate(
    session: &mut Handle<Client>,
    user: &str,
    host: &str,
    identity: Option<&Path>,
    prompter: &SharedPrompter,
) -> Result<()> {
    // Ask the server which methods it accepts.
    let mut methods = match session.authenticate_none(user).await? {
        AuthResult::Success => return Ok(()),
        AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };

    if methods.contains(&MethodKind::PublicKey) {
        let wanted = identity.and_then(public_key_of);
        if identity.is_none() || wanted.is_some() {
            match try_agent(session, user, wanted.as_ref()).await? {
                Outcome::Success => return Ok(()),
                Outcome::Failed(Some(remaining)) => methods = remaining,
                Outcome::Failed(None) => {}
            }
        }
    }

    if methods.contains(&MethodKind::PublicKey) {
        let candidates = match identity {
            Some(path) => vec![path.to_path_buf()],
            None => default_identities(),
        };
        for path in candidates {
            match try_public_key(session, user, &path, identity.is_some(), prompter).await? {
                Outcome::Success => return Ok(()),
                Outcome::Failed(Some(remaining)) => methods = remaining,
                Outcome::Failed(None) => {}
            }
        }
    }

    if methods.contains(&MethodKind::KeyboardInteractive)
        && try_keyboard_interactive(session, user, prompter).await?
    {
        return Ok(());
    }

    if methods.contains(&MethodKind::Password) {
        for attempt in 0..3 {
            let prompt = if attempt == 0 {
                format!("{user}@{host}'s password:")
            } else {
                format!("Access denied. {user}@{host}'s password:")
            };
            let Some(password) = ask(prompter, "Password", prompt, true).await? else {
                bail!("authentication cancelled");
            };
            if session
                .authenticate_password(user, password)
                .await?
                .success()
            {
                return Ok(());
            }
        }
    }

    bail!("authentication failed for {user}@{host}")
}

enum Outcome {
    Success,
    /// Failed; carries the server's updated method list when it sent one.
    Failed(Option<MethodSet>),
}

/// An SSH agent connection, whichever kind it is.
type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// How long to wait for an agent before carrying on without it.
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);

/// The first running SSH agent that holds keys, with its keys. On Windows,
/// Pageant first (PuTTY's agent), then Windows' own OpenSSH agent.
async fn agent_with_keys() -> Option<(Agent, Vec<AgentIdentity>)> {
    use tokio::time::timeout;
    let mut agents: Vec<Agent> = Vec::new();
    #[cfg(windows)]
    {
        if let Ok(Ok(agent)) = timeout(AGENT_TIMEOUT, AgentClient::connect_pageant()).await {
            agents.push(agent.dynamic());
        }
        if let Ok(Ok(agent)) = timeout(
            AGENT_TIMEOUT,
            AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent"),
        )
        .await
        {
            agents.push(agent.dynamic());
        }
    }
    #[cfg(unix)]
    if let Ok(Ok(agent)) = timeout(AGENT_TIMEOUT, AgentClient::connect_env()).await {
        agents.push(agent.dynamic());
    }
    for mut agent in agents {
        if let Ok(Ok(identities)) = timeout(AGENT_TIMEOUT, agent.request_identities()).await
            && !identities.is_empty()
        {
            return Some((agent, identities));
        }
    }
    None
}

/// Log in with the agent's keys, or only with `only` when given. No agent,
/// or no matching key, is simply a failure without a new method list.
async fn try_agent(
    session: &mut Handle<Client>,
    user: &str,
    only: Option<&PublicKey>,
) -> Result<Outcome> {
    let Some((mut agent, identities)) = agent_with_keys().await else {
        return Ok(Outcome::Failed(None));
    };
    let mut outcome = Outcome::Failed(None);
    for key in identities {
        let public = key.public_key().into_owned();
        if only.is_some_and(|wanted| wanted.key_data() != public.key_data()) {
            continue;
        }
        // For RSA keys, use the strongest signature hash the server supports.
        let hash = match public.algorithm() {
            keys::Algorithm::Rsa { .. } => session.best_supported_rsa_hash().await?.flatten(),
            _ => None,
        };
        let result = match key {
            AgentIdentity::PublicKey { key, .. } => {
                session
                    .authenticate_publickey_with(user, key, hash, &mut agent)
                    .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                session
                    .authenticate_certificate_with(user, certificate, hash, &mut agent)
                    .await
            }
        };
        match result {
            Ok(AuthResult::Success) => return Ok(Outcome::Success),
            Ok(AuthResult::Failure {
                remaining_methods, ..
            }) => {
                let more = remaining_methods.contains(&MethodKind::PublicKey);
                outcome = Outcome::Failed(Some(remaining_methods));
                if !more {
                    break;
                }
            }
            // The agent wouldn't sign (a locked agent, or the user said no
            // to a confirmation): try the next key.
            Err(russh::AgentAuthError::Key(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(outcome)
}

/// The public half of a key file, readable without its passphrase: from
/// `<file>.pub`, from the unencrypted header of an OpenSSH key, or from a
/// PuTTY key's `Public-Lines`.
fn public_key_of(path: &Path) -> Option<PublicKey> {
    let mut pub_path = path.as_os_str().to_owned();
    pub_path.push(".pub");
    if let Ok(text) = std::fs::read_to_string(&pub_path)
        && let Ok(key) = PublicKey::from_openssh(text.trim())
    {
        return Some(key);
    }
    let text = std::fs::read_to_string(path).ok()?;
    if text.starts_with("PuTTY-User-Key-File-") {
        return ppk_public_key(&text);
    }
    keys::ssh_key::PrivateKey::from_openssh(&text)
        .ok()
        .map(|k| k.public_key().clone())
}

/// A PuTTY key's public key: the algorithm from the first line and the
/// base64 blob in the `Public-Lines`, which are never encrypted.
fn ppk_public_key(text: &str) -> Option<PublicKey> {
    let mut lines = text.lines();
    let algorithm = lines.next()?.split_once(':')?.1.trim().to_string();
    let count: usize = lines
        .by_ref()
        .find_map(|l| l.strip_prefix("Public-Lines:"))?
        .trim()
        .parse()
        .ok()?;
    let blob: String = lines.take(count).map(str::trim).collect();
    PublicKey::from_openssh(&format!("{algorithm} {blob}")).ok()
}

/// The keys OpenSSH tries by default, in its order, that exist on disk.
fn default_identities() -> Vec<PathBuf> {
    let Some(home) = std::env::home_dir() else {
        return vec![];
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| home.join(".ssh").join(name))
        .filter(|p| p.is_file())
        .collect()
}

async fn try_public_key(
    session: &mut Handle<Client>,
    user: &str,
    path: &Path,
    explicit: bool,
    prompter: &SharedPrompter,
) -> Result<Outcome> {
    // A key the user named explicitly must load; default keys are optional.
    let failed = |e: anyhow::Error| -> Result<Outcome> {
        if explicit {
            Err(e.context(format!("could not load key '{}'", path.display())))
        } else {
            Ok(Outcome::Failed(None))
        }
    };

    let mut key = load_key_blocking(path, None).await?;
    let mut attempt = 0;
    while let Err(KeyError::NeedsPassphrase | KeyError::WrongPassphrase) = key {
        if attempt == 3 {
            return failed(anyhow!("wrong passphrase"));
        }
        let prompt = if attempt == 0 {
            format!("Enter passphrase for key '{}':", path.display())
        } else {
            format!(
                "Wrong passphrase. Enter passphrase for key '{}':",
                path.display()
            )
        };
        let Some(passphrase) = ask(prompter, "Key passphrase", prompt, true).await? else {
            return Ok(Outcome::Failed(None));
        };
        key = load_key_blocking(path, Some(passphrase)).await?;
        attempt += 1;
    }
    let key = match key {
        Ok(key) => key,
        Err(KeyError::Other(e)) => return failed(e),
        Err(_) => unreachable!("passphrase errors are handled above"),
    };

    // For RSA keys, use the strongest signature hash the server supports.
    let hash = session.best_supported_rsa_hash().await?.flatten();
    let result = session
        .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
        .await?;
    Ok(match result {
        AuthResult::Success => Outcome::Success,
        AuthResult::Failure {
            remaining_methods, ..
        } => Outcome::Failed(Some(remaining_methods)),
    })
}

/// Answer the server's prompts (passwords, one-time codes, etc.).
async fn try_keyboard_interactive(
    session: &mut Handle<Client>,
    user: &str,
    prompter: &SharedPrompter,
) -> Result<bool> {
    let mut response = session
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await?;
    loop {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                let title = if name.is_empty() {
                    "Authentication"
                } else {
                    &name
                };
                let mut answers = Vec::with_capacity(prompts.len());
                for p in prompts {
                    let prompt = if instructions.is_empty() {
                        p.prompt
                    } else {
                        format!("{instructions}\n{}", p.prompt)
                    };
                    let Some(answer) = ask(prompter, title, prompt, !p.echo).await? else {
                        bail!("authentication cancelled");
                    };
                    answers.push(answer);
                }
                response = session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await?;
            }
        }
    }
}

/// [`load_key`] on a blocking thread: decrypting a key runs a deliberately
/// slow key-derivation function (bcrypt or Argon2), which must not stall the
/// async runtime.
async fn load_key_blocking(
    path: &Path,
    passphrase: Option<String>,
) -> Result<Result<PrivateKey, KeyError>> {
    let path = path.to_path_buf();
    Ok(tokio::task::spawn_blocking(move || load_key(&path, passphrase.as_deref())).await?)
}

/// Why a private key couldn't be loaded.
#[derive(Debug)]
pub enum KeyError {
    NeedsPassphrase,
    WrongPassphrase,
    Other(anyhow::Error),
}

/// Load a private key in OpenSSH/PEM format or PuTTY's `.ppk` format
/// (versions 2 and 3, encrypted or not).
pub fn load_key(path: &Path, passphrase: Option<&str>) -> Result<PrivateKey, KeyError> {
    let text = std::fs::read_to_string(path).map_err(|e| KeyError::Other(e.into()))?;
    if text.starts_with("PuTTY-User-Key-File-") {
        // The header says whether the file is encrypted: "Encryption: none"
        // or e.g. "Encryption: aes256-cbc".
        let encrypted = text
            .lines()
            .find_map(|l| l.strip_prefix("Encryption:"))
            .is_some_and(|v| v.trim() != "none");
        if encrypted && passphrase.is_none() {
            return Err(KeyError::NeedsPassphrase);
        }
        return PrivateKey::from_ppk(&text, passphrase.map(str::to_owned)).map_err(|e| {
            if encrypted {
                // With a passphrase, a failure is almost always a wrong one
                // (the file's MAC doesn't match).
                KeyError::WrongPassphrase
            } else {
                KeyError::Other(anyhow!("invalid PuTTY key file: {e}"))
            }
        });
    }
    match keys::decode_secret_key(&text, passphrase) {
        Ok(key) => Ok(key),
        Err(keys::Error::KeyIsEncrypted) if passphrase.is_none() => Err(KeyError::NeedsPassphrase),
        Err(_) if passphrase.is_some() => Err(KeyError::WrongPassphrase),
        Err(e) => Err(KeyError::Other(e.into())),
    }
}
