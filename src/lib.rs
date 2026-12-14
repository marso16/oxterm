//! Oxterm's shared core, used by both the GUI (`oxterm`) and the
//! console client (`oxterm-cli`).

pub mod config;
pub mod forward;
pub mod icon;
pub mod input;
pub mod jump;
pub mod known_hosts;
pub mod links;
pub mod prompt;
pub mod putty;
pub mod serial;
pub mod sftp;
pub mod ssh;
pub mod ssh_config;
pub mod telnet;
