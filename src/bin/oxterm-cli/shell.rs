//! The interactive session: put the local terminal in raw mode, request a
//! PTY and shell on the server, then pump keys up and output down.

use std::io::{IsTerminal, Read, Write};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use russh::ChannelMsg;
use russh::client::Handle;
use tokio::sync::mpsc;

use oxterm::input::{self, Key, Mods};
use oxterm::ssh::Client;

/// Local terminal events, forwarded from a blocking reader thread.
enum Local {
    Bytes(Vec<u8>),
    Resize(u16, u16),
    /// Piped input reached its end.
    Eof,
}

/// Restores the terminal when dropped, even on error or panic.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

/// Run an interactive shell (or `command`) and return its exit status.
pub async fn run(session: &Handle<Client>, command: Option<&str>) -> Result<u32> {
    // Windows consoles only interpret escape codes once VT processing is on.
    #[cfg(windows)]
    crossterm::ansi_support::supports_ansi();

    // With a real terminal on both ends, run a full-screen session (PTY +
    // raw mode). Otherwise, e.g. `echo ls | oxterm host`, just pipe bytes.
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    let mut channel = session.channel_open_session().await?;
    if interactive {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into());
        channel
            .request_pty(false, &term, cols as u32, rows as u32, 0, 0, &[])
            .await?;
    }
    match command {
        Some(cmd) => channel.exec(true, cmd).await?,
        None => channel.request_shell(true).await?,
    }

    let (_raw, mut local) = if interactive {
        (Some(RawModeGuard::enable()?), spawn_key_reader())
    } else {
        (None, spawn_pipe_reader())
    };
    let mut stdout = std::io::stdout();
    let mut exit_status = None;

    loop {
        tokio::select! {
            Some(ev) = local.recv() => match ev {
                Local::Bytes(bytes) => channel.data_bytes(bytes).await?,
                Local::Resize(cols, rows) => {
                    channel.window_change(cols as u32, rows as u32, 0, 0).await?;
                }
                Local::Eof => channel.eof().await?,
            },
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    stdout.write_all(&data)?;
                    stdout.flush()?;
                }
                // stderr from the remote side (mostly seen with `exec`).
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    let mut stderr = std::io::stderr();
                    stderr.write_all(&data)?;
                    stderr.flush()?;
                }
                Some(ChannelMsg::ExitStatus { exit_status: code }) => exit_status = Some(code),
                Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                    eprint!("\r\nRemote process killed by signal {signal_name:?}\r\n");
                    exit_status.get_or_insert(255);
                }
                Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
        }
    }

    Ok(exit_status.unwrap_or(0))
}

/// crossterm's event reading blocks, so it runs on its own thread and
/// forwards translated events. The thread stops when the receiver is dropped.
fn spawn_key_reader() -> mpsc::Receiver<Local> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        loop {
            // Poll with a timeout so the thread notices when the session ends.
            match event::poll(Duration::from_millis(100)) {
                Ok(false) => {
                    if tx.is_closed() {
                        return;
                    }
                    continue;
                }
                Ok(true) => {}
                Err(_) => return,
            }
            let msg = match event::read() {
                // Windows reports key releases too; only presses and repeats type.
                Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match key_to_bytes(k) {
                    Some(bytes) => Local::Bytes(bytes),
                    None => continue,
                },
                Ok(Event::Paste(text)) => Local::Bytes(text.into_bytes()),
                Ok(Event::Resize(cols, rows)) => Local::Resize(cols, rows),
                Ok(_) => continue,
                Err(_) => return,
            };
            if tx.blocking_send(msg).is_err() {
                return;
            }
        }
    });
    rx
}

/// Non-interactive mode: forward stdin as raw bytes, then signal EOF.
fn spawn_pipe_reader() -> mpsc::Receiver<Local> {
    let (tx, rx) = mpsc::channel(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let msg = match stdin.read(&mut buf) {
                Ok(0) | Err(_) => Local::Eof,
                Ok(n) => Local::Bytes(buf[..n].to_vec()),
            };
            let done = matches!(msg, Local::Eof);
            if tx.blocking_send(msg).is_err() || done {
                return;
            }
        }
    });
    rx
}

/// Convert a crossterm key event and encode it. Application cursor mode
/// isn't tracked here: the local terminal interprets the remote's escape
/// codes, so normal-mode arrows are sent, as most programs accept both.
fn key_to_bytes(k: KeyEvent) -> Option<Vec<u8>> {
    let mut mods = Mods {
        shift: k.modifiers.contains(KeyModifiers::SHIFT),
        ctrl: k.modifiers.contains(KeyModifiers::CONTROL),
        alt: k.modifiers.contains(KeyModifiers::ALT),
    };
    let key = match k.code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => {
            mods.shift = true;
            Key::Tab
        }
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Esc => Key::Escape,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Insert => Key::Insert,
        KeyCode::Delete => Key::Delete,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(n) => Key::F(n),
        _ => return None,
    };
    input::encode(key, mods, false)
}
