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
use oxterm::config::{ConfigStore, Protocol};
use oxterm::forward::{self, Forward, Kind, RemoteTable};
use oxterm::jump::Jump;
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

    /// Connect through this jump host first: [user@]host[:port]
    #[arg(short = 'J', value_name = "JUMP")]
    jump: Option<String>,

    /// Forward a local port to a host reached from the server:
    /// [bind_address:]port:host:hostport (repeatable)
    #[arg(short = 'L', value_name = "SPEC")]
    local: Vec<String>,

    /// Forward a port on the server to a host reached from here:
    /// [bind_address:]port:host:hostport (repeatable)
    #[arg(short = 'R', value_name = "SPEC")]
    remote: Vec<String>,

    /// Run a SOCKS proxy on a local port: [bind_address:]port (repeatable)
    #[arg(short = 'D', value_name = "SPEC")]
    dynamic: Vec<String>,

    /// Don't open a shell; only forward ports until Ctrl+C
    #[arg(short = 'N', conflicts_with = "command")]
    no_shell: bool,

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
    jump: Option<Jump>,
    forwards: Vec<Forward>,
    command: Vec<String>,
}

impl Cli {
    /// The forwards given with -L, -R and -D, in that order.
    fn forwards(&self) -> Result<Vec<Forward>> {
        let given = [
            (Kind::Local, &self.local),
            (Kind::Remote, &self.remote),
            (Kind::Dynamic, &self.dynamic),
        ];
        let mut forwards = Vec::new();
        for (kind, specs) in given {
            for spec in specs {
                let forward = format!("{} {spec}", kind.letter())
                    .parse::<Forward>()
                    .map_err(|e| anyhow::anyhow!("-{}: {e}", kind.letter()))?;
                forwards.push(forward);
            }
        }
        Ok(forwards)
    }

    fn target(self) -> Result<Target> {
        let extra_forwards = self.forwards()?;
        let jump = match &self.jump {
            Some(text) => Some(
                text.parse::<Jump>()
                    .map_err(|e| anyhow::anyhow!("-J: {e}"))?,
            ),
            None => None,
        };
        if let Some(name) = &self.session {
            let store = ConfigStore::load_default();
            if let Some(e) = store.load_error() {
                bail!("{e}");
            }
            let saved = store
                .config()
                .find(name)
                .with_context(|| format!("no saved session named '{name}'"))?;
            if saved.protocol != Protocol::Ssh {
                bail!(
                    "'{name}' is a {} session; open it in the Oxterm window",
                    saved.protocol.label()
                );
            }
            // With --session there is no destination, so a first positional
            // word belongs to the command.
            let command: Vec<String> = self.destination.into_iter().chain(self.command).collect();
            if self.no_shell && !command.is_empty() {
                bail!("-N can't be combined with a command");
            }
            // The saved forwards, plus any given on the command line.
            let mut forwards = saved.forwards.clone();
            forwards.extend(extra_forwards);
            forward::check_list(&forwards).map_err(|e| anyhow::anyhow!(e))?;
            return Ok(Target {
                user: self.user.unwrap_or_else(|| saved.user.clone()),
                host: saved.host.clone(),
                port: saved.port,
                identity: self.identity.or_else(|| saved.identity.clone()),
                jump: jump.or_else(|| saved.jump.clone()),
                forwards,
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
        forward::check_list(&extra_forwards).map_err(|e| anyhow::anyhow!(e))?;
        Ok(Target {
            user,
            host,
            port: self.port,
            identity: self.identity,
            jump,
            forwards: extra_forwards,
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
    let cli = Cli::parse();
    let no_shell = cli.no_shell;
    let t = cli.target()?;
    if no_shell && t.forwards.is_empty() {
        bail!(
            "-N only makes sense with port forwards (-L, -R, -D or a saved session that has some)"
        );
    }
    let prompter: SharedPrompter = Arc::new(ConsolePrompter);

    let remote = RemoteTable::default();
    let mut session = match &t.jump {
        None => ssh::connect(&t.host, t.port, prompter.clone(), remote.clone()).await?,
        Some(jump) => {
            let via = ssh::login_jump(jump, &t.user, t.identity.as_deref(), &prompter).await?;
            ssh::connect_via(via, &t.host, t.port, prompter.clone(), remote.clone()).await?
        }
    };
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

    let session = Arc::new(session);
    // Kept until the end: dropping it closes the local ports.
    let (_forwards, reports) = forward::start(&session, &t.forwards, &remote).await;
    for report in &reports {
        let mark = if report.ok { "" } else { "warning: " };
        eprintln!("oxterm: {mark}{}", report.text);
    }

    let code = if no_shell {
        if reports.iter().all(|r| !r.ok) {
            bail!("no port forward could be started");
        }
        eprintln!("oxterm: forwarding ports; press Ctrl+C to stop.");
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = &mut ctrl_c => break 0,
                _ = tick.tick() => {
                    if session.is_closed() {
                        bail!("the connection to {} closed", t.host);
                    }
                }
            }
        }
    } else {
        let command = (!t.command.is_empty()).then(|| t.command.join(" "));
        shell::run(&session, command.as_deref()).await?
    };

    // The server may already have closed the connection; that's fine.
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    Ok(code)
}
