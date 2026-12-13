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
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{MethodKind, MethodSet};

use crate::prompt::Prompter;

pub type SharedPrompter = Arc<dyn Prompter>;

/// Event handler for the SSH connection. Its main job is checking the
/// server's host key against `~/.ssh/known_hosts`.
pub struct Client {
    host: String,
    port: u16,
    prompter: SharedPrompter,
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

/// Open the TCP connection and do the SSH key exchange.
pub async fn connect(host: &str, port: u16, prompter: SharedPrompter) -> Result<Handle<Client>> {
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
    };
    client::connect(config, (host, port), handler)
        .await
        .map_err(|e| match e.downcast_ref::<russh::Error>() {
            Some(russh::Error::UnknownKey) => anyhow!("the server's host key was not accepted"),
            _ => e,
        })
        .with_context(|| format!("could not connect to {host}:{port}"))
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
    let key = match keys::load_secret_key(path, None) {
        Ok(key) => key,
        Err(keys::Error::KeyIsEncrypted) => {
            let prompt = format!("Enter passphrase for key '{}':", path.display());
            let Some(passphrase) = ask(prompter, "Key passphrase", prompt, true).await? else {
                return Ok(Outcome::Failed(None));
            };
            match keys::load_secret_key(path, Some(&passphrase)) {
                Ok(key) => key,
                Err(e) if explicit => {
                    return Err(e)
                        .with_context(|| format!("could not decrypt key '{}'", path.display()));
                }
                Err(_) => return Ok(Outcome::Failed(None)),
            }
        }
        // A key the user named explicitly must load; default keys are optional.
        Err(e) if explicit => {
            return Err(e).with_context(|| format!("could not load key '{}'", path.display()));
        }
        Err(_) => return Ok(Outcome::Failed(None)),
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
