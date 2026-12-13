//! oxterm-cli: Oxterm's console client.
//!
//! Connects, verifies the host key, authenticates, and runs an interactive
//! shell in the current terminal, like OpenSSH's `ssh`.

mod shell;

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use oxterm::config::ConfigStore;
use oxterm::prompt::Prompter;
use oxterm::ssh::{self, SharedPrompter};

/// Connect to an SSH server and open an interactive shell.
#[derive(Parser, Debug)]
#[command(name = "oxterm-cli", version, about)]
pub struct Cli {
    /// Destination: `host` or `user@host`. Not needed with `--session`.
    #[arg(required_unless_present = "session")]
    destination: Option<String>,

    /// Use a saved session (from the Oxterm session manager) by name
    #[arg(short, long)]
    session: Option<String>,

    /// Port to connect to
    #[arg(short, long, default_value_t = 22)]
    port: u16,

    /// User name to log in as (overrides `user@` in the destination)
    #[arg(short = 'l', long = "login")]
    user: Option<String>,

    /// Private key file for public-key authentication
    #[arg(short = 'i', long = "identity")]
    identity: Option<PathBuf>,

    /// Command to run instead of an interactive shell
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,
}

/// Where to connect, resolved from the command line or a saved session.
struct Target {
    user: String,
    host: String,
    port: u16,
    identity: Option<PathBuf>,
    command: Vec<String>,
}

impl Cli {
    fn target(self) -> Result<Target> {
        if let Some(name) = &self.session {
            let store = ConfigStore::load_default();
            if let Some(e) = store.load_error() {
                bail!("{e}");
            }
            let saved = store
                .config()
                .find(name)
                .with_context(|| format!("no saved session named '{name}'"))?;
            // With --session there is no destination, so a first positional
            // word belongs to the command.
            let command = self.destination.into_iter().chain(self.command).collect();
            return Ok(Target {
                user: self.user.unwrap_or_else(|| saved.user.clone()),
                host: saved.host.clone(),
                port: saved.port,
                identity: self.identity.or_else(|| saved.identity.clone()),
                command,
            });
        }

        let dest = self.destination.unwrap_or_default();
        let (user_part, host) = match dest.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_string()), h.to_string()),
            None => (None, dest.clone()),
        };
        if host.is_empty() {
            bail!("no host given in destination '{dest}'");
        }
        let user = match self.user.or(user_part) {
            Some(u) => u,
            None => local_user().context("no user name given; use user@host or -l <user>")?,
        };
        Ok(Target {
            user,
            host,
            port: self.port,
            identity: self.identity,
            command: self.command,
        })
    }
}

/// Use the local user name when none was given, like OpenSSH does.
fn local_user() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty())
}

/// Answers the SSH layer's questions on the console.
struct ConsolePrompter;

impl Prompter for ConsolePrompter {
    fn confirm(&self, _title: &str, message: &str) -> bool {
        eprintln!("{message}");
        loop {
            eprint!("Type 'yes' or 'no': ");
            let _ = io::stderr().flush();
            let mut answer = String::new();
            match io::stdin().lock().read_line(&mut answer) {
                Ok(0) | Err(_) => return false, // stdin closed
                Ok(_) => {}
            }
            match answer.trim().to_ascii_lowercase().as_str() {
                "yes" => return true,
                "no" | "n" => return false,
                _ => {}
            }
        }
    }

    fn alert(&self, _title: &str, message: &str) {
        eprintln!("{message}");
    }

    fn ask(&self, _title: &str, prompt: &str, secret: bool) -> Option<String> {
        let prompt = format!("{prompt} ");
        if secret {
            return rpassword::prompt_password(prompt).ok();
        }
        eprint!("{prompt}");
        let _ = io::stderr().flush();
        let mut line = String::new();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => ExitCode::from(code.min(255) as u8),
        Err(e) => {
            eprintln!("oxterm: {e:#}");
            ExitCode::from(255)
        }
    }
}

async fn run() -> Result<u32> {
    let t = Cli::parse().target()?;
    let prompter: SharedPrompter = Arc::new(ConsolePrompter);

    let mut session = ssh::connect(&t.host, t.port, prompter.clone()).await?;
    let user = if t.user.is_empty() {
        ssh::ask_login_name(&prompter, &t.host).await?
    } else {
        t.user
    };
    ssh::authenticate(
        &mut session,
        &user,
        &t.host,
        t.identity.as_deref(),
        &prompter,
    )
    .await?;

    let command = (!t.command.is_empty()).then(|| t.command.join(" "));
    let code = shell::run(&session, command.as_deref()).await?;

    // The server may already have closed the connection; that's fine.
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    Ok(code)
}
