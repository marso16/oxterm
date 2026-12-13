//! Oxterm: an SSH client and terminal written in Rust.
//!
//! Phase 1 is a command-line client: connect, verify the host key,
//! authenticate, and run an interactive shell in the current terminal.

mod input;
mod shell;
mod ssh;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;

/// Connect to an SSH server and open an interactive shell.
#[derive(Parser, Debug)]
#[command(name = "oxterm", version, about)]
pub struct Cli {
    /// Destination: `host` or `user@host`
    destination: String,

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

impl Cli {
    /// Split the destination into (user, host).
    fn user_and_host(&self) -> Result<(String, String)> {
        let (user_part, host) = match self.destination.rsplit_once('@') {
            Some((u, h)) => (Some(u.to_string()), h.to_string()),
            None => (None, self.destination.clone()),
        };
        if host.is_empty() {
            bail!("no host given in destination '{}'", self.destination);
        }
        let user = match self.user.clone().or(user_part) {
            Some(u) => u,
            None => whoami_fallback().context("no user name given; use user@host or -l <user>")?,
        };
        Ok((user, host))
    }
}

/// Use the local user name when none was given, like OpenSSH does.
fn whoami_fallback() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty())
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
    let cli = Cli::parse();
    let (user, host) = cli.user_and_host()?;

    let mut session = ssh::connect(&host, cli.port).await?;
    ssh::authenticate(&mut session, &user, &host, cli.identity.as_deref()).await?;

    let command = (!cli.command.is_empty()).then(|| cli.command.join(" "));
    let code = shell::run(&session, command.as_deref()).await?;

    // The server may already have closed the connection; that's fine.
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    Ok(code)
}
