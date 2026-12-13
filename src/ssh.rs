//! Connecting, host-key verification and authentication.
//!
//! Every question for the user goes through a [`Prompter`], so the same code
//! drives both the console client and the GUI.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::known_hosts::learn_known_hosts;
use russh::keys::{
    self, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh::{MethodKind, MethodSet};
use tokio::net::TcpStream;

use crate::forward::RemoteTable;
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
    let config = Arc::new(client::Config {
        // Send keep-alives so idle sessions survive NAT and firewalls.
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        ..Default::default()
    });
    let handler = Client {
        host: host.to_string(),
        port,
        prompter,
        remote_forwards,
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
    client::connect_stream(config, socket, handler)
        .await
        .map_err(|e| match e.downcast_ref::<russh::Error>() {
            Some(russh::Error::UnknownKey) => anyhow!("the server's host key was not accepted"),
            _ => e,
        })
        .with_context(context)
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

/// Try the authentication methods in the same order as OpenSSH:
/// public key, then keyboard-interactive, then password.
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
