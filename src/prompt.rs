//! Questions the SSH layer needs to ask the user while connecting.
//!
//! The console client answers them on stdin; the GUI shows dialogs.
//! Methods block until the user answers, so async code must call them
//! through `tokio::task::spawn_blocking`.

pub trait Prompter: Send + Sync + 'static {
    /// Ask a yes/no question. Returns `true` only if the user explicitly agrees.
    fn confirm(&self, title: &str, message: &str) -> bool;

    /// Show a warning or error the user must acknowledge.
    fn alert(&self, title: &str, message: &str);

    /// Ask for a line of text; `secret` hides what is typed.
    /// Returns `None` if the user cancels.
    fn ask(&self, title: &str, prompt: &str, secret: bool) -> Option<String>;
}
