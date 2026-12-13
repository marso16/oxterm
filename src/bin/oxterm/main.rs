//! Oxterm: an SSH client with its own terminal window.
//!
//! `oxterm` opens a connection form; `oxterm [-p port] [-i key] user@host`
//! connects straight away.

// Don't open a console window next to the GUI on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod session;
mod terminal;

use std::path::PathBuf;

use clap::Parser;
use eframe::egui;

use session::ConnectParams;

#[derive(Parser, Debug)]
#[command(
    name = "oxterm",
    version,
    about = "SSH client with its own terminal window"
)]
struct Cli {
    /// Destination: `host` or `user@host`. Without it, a connection form opens.
    destination: Option<String>,

    /// Port to connect to
    #[arg(short, long, default_value_t = 22)]
    port: u16,

    /// User name to log in as (overrides `user@` in the destination)
    #[arg(short = 'l', long = "login")]
    user: Option<String>,

    /// Private key file for public-key authentication
    #[arg(short = 'i', long = "identity")]
    identity: Option<PathBuf>,
}

/// Turn the command line into connection parameters. A GUI program has no
/// console to print errors to, so they're shown in the connection form.
fn start_params() -> Result<Option<ConnectParams>, String> {
    let cli = Cli::try_parse().map_err(|e| e.to_string())?;
    let Some(dest) = cli.destination else {
        return Ok(None);
    };
    let (user, host) = match dest.rsplit_once('@') {
        Some((u, h)) => (Some(u.to_string()), h.to_string()),
        None => (None, dest.clone()),
    };
    let user = cli
        .user
        .or(user)
        .or_else(|| std::env::var("USERNAME").ok())
        .or_else(|| std::env::var("USER").ok())
        .filter(|u| !u.is_empty())
        .ok_or("No user name given; use user@host.")?;
    if host.is_empty() {
        return Err(format!("No host given in '{dest}'."));
    }
    Ok(Some(ConnectParams {
        host,
        port: cli.port,
        user,
        identity: cli.identity,
    }))
}

fn main() -> eframe::Result {
    let runtime = tokio::runtime::Runtime::new().expect("failed to start the async runtime");
    let start = start_params();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Oxterm")
            .with_inner_size([760.0, 470.0])
            .with_min_inner_size([320.0, 200.0]),
        // Let Ctrl+C/V/X reach the terminal as control characters instead of
        // being turned into copy/paste/cut. See terminal.rs for shortcuts.
        clipboard_shortcuts: false,
        ..Default::default()
    };
    let handle = runtime.handle().clone();
    eframe::run_native(
        "Oxterm",
        options,
        Box::new(move |cc| Ok(Box::new(app::OxtermApp::new(cc, handle, start)))),
    )
}
