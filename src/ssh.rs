//! Connecting, host-key verification and authentication.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use russh::client::{self, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::known_hosts::learn_known_hosts;
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{MethodKind, MethodSet};

/// Event handler for the SSH connection. Its main job is checking the
/// server's host key against `~/.ssh/known_hosts`.
pub struct Client {
    host: String,
    port: u16,
}

impl client::Handler for Client {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_key.public_key();
        let (host, port) = (self.host.clone(), self.port);
        // Prompting reads stdin, which blocks, so keep it off the async workers.
        tokio::task::spawn_blocking(move || verify_host_key(&host, port, &key)).await?
    }
}

/// Trust on first use, like PuTTY and OpenSSH: a known matching key is
/// accepted, an unknown key needs the user's approval, a changed key is refused.
fn verify_host_key(host: &str, port: u16, key: &PublicKey) -> Result<bool> {
    let fingerprint = key.fingerprint(HashAlg::Sha256);
    match keys::check_known_hosts(host, port, key) {
        Ok(true) => Ok(true),
        Ok(false) => {
            eprintln!("The authenticity of host '{host}' (port {port}) can't be established.");
            eprintln!("{} key fingerprint is {fingerprint}.", key.algorithm());
            if !confirm("Are you sure you want to continue connecting (yes/no)? ")? {
                return Ok(false);
            }
            learn_known_hosts(host, port, key)
                .context("could not save the host key to ~/.ssh/known_hosts")?;
            eprintln!("Permanently added '{host}' to the list of known hosts.");
            Ok(true)
        }
        Err(keys::Error::KeyChanged { line }) => {
            eprintln!("@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@");
            eprintln!("@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @");
            eprintln!("@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@");
            eprintln!("Someone could be intercepting this connection (man-in-the-middle),");
            eprintln!("or the server's host key was legitimately replaced.");
            eprintln!("The server now offers {} key {fingerprint}.", key.algorithm());
            eprintln!("The saved key is on line {line} of ~/.ssh/known_hosts.");
            eprintln!("Remove that line only if you have confirmed the change with the server's admin.");
            Ok(false)
        }
        Err(e) => Err(e).context("could not read ~/.ssh/known_hosts"),
    }
}

/// Ask a yes/no question on the terminal. Only an explicit "yes" counts.
fn confirm(question: &str) -> Result<bool> {
    let mut stderr = io::stderr();
    loop {
        write!(stderr, "{question}")?;
        stderr.flush()?;
        let mut answer = String::new();
        if io::stdin().lock().read_line(&mut answer)? == 0 {
            return Ok(false); // stdin closed
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "yes" => return Ok(true),
            "no" | "n" => return Ok(false),
            _ => eprintln!("Please type 'yes' or 'no'."),
        }
    }
}

/// Open the TCP connection and do the SSH key exchange.
pub async fn connect(host: &str, port: u16) -> Result<Handle<Client>> {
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
    };
    client::connect(config, (host, port), handler)
        .await
        .with_context(|| format!("could not connect to {host}:{port}"))
}

/// Try the authentication methods in the same order as OpenSSH:
/// public key, then keyboard-interactive, then password.
pub async fn authenticate(
    session: &mut Handle<Client>,
    user: &str,
    host: &str,
    identity: Option<&Path>,
) -> Result<()> {
    // Ask the server which methods it accepts.
    let mut methods = match session.authenticate_none(user).await? {
        russh::client::AuthResult::Success => return Ok(()),
        russh::client::AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };

    if methods.contains(&MethodKind::PublicKey) {
        let candidates = match identity {
            Some(path) => vec![path.to_path_buf()],
            None => default_identities(),
        };
        for path in candidates {
            match try_public_key(session, user, &path, identity.is_some()).await? {
                Outcome::Success => return Ok(()),
                Outcome::Failed(Some(remaining)) => methods = remaining,
                Outcome::Failed(None) => {}
            }
        }
    }

    if methods.contains(&MethodKind::KeyboardInteractive)
        && try_keyboard_interactive(session, user).await?
    {
        return Ok(());
    }

    if methods.contains(&MethodKind::Password) {
        for _ in 0..3 {
            let password = rpassword::prompt_password(format!("{user}@{host}'s password: "))?;
            if session.authenticate_password(user, password).await?.success() {
                return Ok(());
            }
            eprintln!("Access denied");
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
) -> Result<Outcome> {
    let key = match keys::load_secret_key(path, None) {
        Ok(key) => key,
        Err(keys::Error::KeyIsEncrypted) => {
            let passphrase =
                rpassword::prompt_password(format!("Enter passphrase for key '{}': ", path.display()))?;
            match keys::load_secret_key(path, Some(&passphrase)) {
                Ok(key) => key,
                Err(e) => {
                    eprintln!("Could not decrypt key '{}': {e}", path.display());
                    return Ok(Outcome::Failed(None));
                }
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
        russh::client::AuthResult::Success => Outcome::Success,
        russh::client::AuthResult::Failure {
            remaining_methods, ..
        } => Outcome::Failed(Some(remaining_methods)),
    })
}

/// Answer the server's prompts (passwords, one-time codes, etc.).
async fn try_keyboard_interactive(session: &mut Handle<Client>, user: &str) -> Result<bool> {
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
                if !name.is_empty() {
                    eprintln!("{name}");
                }
                if !instructions.is_empty() {
                    eprintln!("{instructions}");
                }
                let mut answers = Vec::with_capacity(prompts.len());
                for p in prompts {
                    let answer = if p.echo {
                        eprint!("{}", p.prompt);
                        io::stderr().flush()?;
                        let mut line = String::new();
                        io::stdin().lock().read_line(&mut line)?;
                        line.trim_end_matches(['\r', '\n']).to_string()
                    } else {
                        rpassword::prompt_password(&p.prompt)?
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
