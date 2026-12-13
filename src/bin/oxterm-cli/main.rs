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
use oxterm::prompt::Prompter;
use oxterm::ssh::{self, SharedPrompter};

/// Connect to an SSH server and open an interactive shell.
#[derive(Parser, Debug)]
#[command(name = "oxterm-cli", version, about)]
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
            None => local_user().context("no user name given; use user@host or -l <user>")?,
        };
        Ok((user, host))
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
    let cli = Cli::parse();
    let (user, host) = cli.user_and_host()?;
    let prompter: SharedPrompter = Arc::new(ConsolePrompter);

    let mut session = ssh::connect(&host, cli.port, prompter.clone()).await?;
    ssh::authenticate(
        &mut session,
        &user,
        &host,
        cli.identity.as_deref(),
        &prompter,
    )
    .await?;

    let command = (!cli.command.is_empty()).then(|| cli.command.join(" "));
    let code = shell::run(&session, command.as_deref()).await?;

    // The server may already have closed the connection; that's fine.
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    Ok(code)
}
