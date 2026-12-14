//! The file browser beside an SSH terminal: the server's files over SFTP,
//! on the same connection as the shell.
//!
//! The SFTP session runs as a task on the tokio runtime ([`start`]) and does
//! one thing at a time; the panel ([`FilesPanel`]) sends it commands and
//! shows what comes back. Files can be uploaded with the Upload button or by
//! dropping them onto the window, and downloaded with Download or a
//! double-click.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc as std_mpsc;

use eframe::egui::{self, Key, RichText};
use oxterm::sftp::{self, Entry, Progress};
use oxterm::ssh;
use russh::client::Handle;
use tokio::sync::mpsc;

use crate::theme;

enum Command {
    List(String),
    Upload { local: PathBuf, remote: String },
    Download { remote: String, local: PathBuf },
    Mkdir(String),
    Remove { path: String, dir: bool },
    Rename { from: String, to: String },
}

enum Event {
    Ready {
        home: String,
    },
    Failed(String),
    Listed {
        path: String,
        result: Result<Vec<Entry>, String>,
    },
    Started {
        name: String,
        progress: Arc<Progress>,
    },
    /// A command other than a listing finished.
    Done {
        what: String,
        result: Result<(), String>,
    },
}

/// The interface's handle on a running SFTP session.
pub struct Remote {
    commands: mpsc::UnboundedSender<Command>,
    events: std_mpsc::Receiver<Event>,
}

/// Start an SFTP session on `session`. Must be called on the tokio runtime.
pub fn start(session: Arc<Handle<ssh::Client>>, ctx: egui::Context) -> Remote {
    let (commands, mut queue) = mpsc::unbounded_channel();
    let (events_tx, events) = std_mpsc::channel();
    let send = move |event: Event| {
        if events_tx.send(event).is_ok() {
            ctx.request_repaint();
        }
    };
    tokio::spawn(async move {
        let mut sftp = match sftp::open(&session).await {
            Ok(sftp) => sftp,
            Err(e) => return send(Event::Failed(format!("{e:#}"))),
        };
        let home = sftp.realpath(".").await.unwrap_or_else(|_| "/".to_string());
        send(Event::Ready { home });
        let text = |r: anyhow::Result<()>| r.map_err(|e| format!("{e:#}"));
        // Ends when the panel drops its `Remote`.
        while let Some(command) = queue.recv().await {
            match command {
                Command::List(path) => {
                    let result = sftp.list(&path).await.map_err(|e| format!("{e:#}"));
                    send(Event::Listed { path, result });
                }
                Command::Upload { local, remote } => {
                    let name = local_name(&local);
                    let progress = Arc::new(Progress::default());
                    send(Event::Started {
                        name: name.clone(),
                        progress: progress.clone(),
                    });
                    let result = sftp.upload(&local, &remote, &progress).await;
                    send(Event::Done {
                        what: format!("Uploaded {name}."),
                        result: text(result),
                    });
                }
                Command::Download { remote, local } => {
                    let name = remote_name(&remote).to_string();
                    let progress = Arc::new(Progress::default());
                    send(Event::Started {
                        name: name.clone(),
                        progress: progress.clone(),
                    });
                    let result = sftp.download(&remote, &local, &progress).await;
                    send(Event::Done {
                        what: format!("Downloaded {name} to {}.", local.display()),
                        result: text(result),
                    });
                }
                Command::Mkdir(path) => {
                    let result = sftp.mkdir(&path).await;
                    send(Event::Done {
                        what: format!("Created {}.", remote_name(&path)),
                        result: text(result),
                    });
                }
                Command::Remove { path, dir } => {
                    let result = if dir {
                        sftp.rmdir(&path).await
                    } else {
                        sftp.remove(&path).await
                    };
                    send(Event::Done {
                        what: format!("Deleted {}.", remote_name(&path)),
                        result: text(result),
                    });
                }
                Command::Rename { from, to } => {
                    let result = sftp.rename(&from, &to).await;
                    send(Event::Done {
                        what: format!("Renamed to {}.", remote_name(&to)),
                        result: text(result),
                    });
                }
            }
        }
    });
    Remote { commands, events }
}

fn local_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn remote_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

/// "1.4 MB" and friends.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

enum State {
    Connecting,
    Ready,
    Failed(String),
}

/// A question the panel is asking.
enum Dialog {
    NewFolder(String),
    Rename {
        from: String,
        to: String,
    },
    Delete(Entry),
    /// Files to upload, some of which already exist on the server.
    Replace(Vec<PathBuf>),
}

pub struct FilesPanel {
    remote: Option<Remote>,
    state: State,
    /// The folder shown; empty until the server said where home is.
    path: String,
    /// The path field, while typing.
    path_text: String,
    entries: Vec<Entry>,
    loading: bool,
    selected: Option<String>,
    /// The copy in progress.
    transfer: Option<(String, Arc<Progress>)>,
    /// Commands sent and not finished yet (copies, deletes, ...).
    busy: usize,
    message: Option<(bool, String)>,
    dialog: Option<Dialog>,
    /// Files dropped before the session was ready.
    waiting_uploads: Vec<PathBuf>,
}

impl Default for FilesPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl FilesPanel {
    pub fn new() -> Self {
        Self {
            remote: None,
            state: State::Connecting,
            path: String::new(),
            path_text: String::new(),
            entries: Vec::new(),
            loading: false,
            selected: None,
            transfer: None,
            busy: 0,
            message: None,
            dialog: None,
            waiting_uploads: Vec::new(),
        }
    }

    /// A new SFTP session arrived (first open, or after a reconnect).
    pub fn attach(&mut self, remote: Remote) {
        self.remote = Some(remote);
        self.state = State::Connecting;
        self.transfer = None;
        self.busy = 0;
    }

    /// The connection ended.
    pub fn detach(&mut self) {
        self.remote = None;
        self.transfer = None;
        self.busy = 0;
        self.loading = false;
        self.state = State::Failed("Not connected.".into());
    }

    fn send(&mut self, command: Command) {
        let sent = self
            .remote
            .as_ref()
            .is_some_and(|r| r.commands.send(command).is_ok());
        if !sent {
            self.message = Some((true, "Not connected.".into()));
        }
    }

    fn navigate(&mut self, path: String) {
        self.loading = true;
        self.send(Command::List(path));
    }

    fn refresh(&mut self) {
        if !self.path.is_empty() {
            self.navigate(self.path.clone());
        }
    }

    /// Read what the SFTP session sent. Call every frame.
    pub fn poll(&mut self) {
        let events: Vec<Event> = match &self.remote {
            Some(remote) => remote.events.try_iter().collect(),
            None => return,
        };
        for event in events {
            match event {
                Event::Ready { home } => {
                    self.state = State::Ready;
                    if self.path.is_empty() {
                        self.path = home.clone();
                        self.path_text = home;
                    }
                    self.refresh();
                    let waiting = std::mem::take(&mut self.waiting_uploads);
                    if !waiting.is_empty() {
                        self.upload(waiting);
                    }
                }
                Event::Failed(e) => {
                    self.remote = None;
                    self.state = State::Failed(e);
                }
                Event::Listed { path, result } => {
                    self.loading = false;
                    match result {
                        Ok(mut entries) => {
                            entries.sort_by_key(|e| (!e.attrs.is_dir(), e.name.to_lowercase()));
                            if path != self.path {
                                self.selected = None;
                            }
                            self.entries = entries;
                            self.path_text = path.clone();
                            self.path = path;
                        }
                        Err(e) => {
                            self.path_text = self.path.clone();
                            self.message = Some((true, format!("Could not open {path}: {e}")));
                        }
                    }
                }
                Event::Started { name, progress } => self.transfer = Some((name, progress)),
                Event::Done { what, result } => {
                    self.busy = self.busy.saturating_sub(1);
                    self.transfer = None;
                    self.message = Some(match result {
                        Ok(()) => (false, what),
                        Err(e) => (true, e),
                    });
                    self.refresh();
                }
            }
        }
    }

    /// Upload local files into the folder shown. Asks first if any of
    /// them would replace a file on the server.
    pub fn upload(&mut self, paths: Vec<PathBuf>) {
        let (files, folders): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| !p.is_dir());
        if !folders.is_empty() {
            self.message = Some((
                true,
                "Folders can't be uploaded yet; upload the files inside them.".into(),
            ));
        }
        if files.is_empty() {
            return;
        }
        if !matches!(self.state, State::Ready) || self.path.is_empty() {
            self.waiting_uploads.extend(files);
            return;
        }
        let exists = files.iter().any(|f| {
            let name = local_name(f);
            self.entries.iter().any(|e| e.name == name)
        });
        if exists {
            self.dialog = Some(Dialog::Replace(files));
        } else {
            self.start_uploads(files);
        }
    }

    fn start_uploads(&mut self, files: Vec<PathBuf>) {
        for local in files {
            let remote = sftp::join(&self.path, &local_name(&local));
            self.busy += 1;
            self.send(Command::Upload { local, remote });
        }
    }

    fn download(&mut self, entry: &Entry) {
        let Some(local) = rfd::FileDialog::new()
            .set_title("Save the file as")
            .set_file_name(&entry.name)
            .save_file()
        else {
            return;
        };
        self.busy += 1;
        self.send(Command::Download {
            remote: sftp::join(&self.path, &entry.name),
            local,
        });
    }

    fn open(&mut self, entry: &Entry) {
        if entry.attrs.is_dir() || entry.attrs.is_symlink() {
            // A link may point to a file; then the listing fails with a
            // message and the folder stays as it was.
            self.navigate(sftp::join(&self.path, &entry.name));
        } else {
            self.download(entry);
        }
    }

    fn selected_entry(&self) -> Option<Entry> {
        let name = self.selected.as_ref()?;
        self.entries.iter().find(|e| &e.name == name).cloned()
    }

    /// Draw the panel. Returns `true` when the user closed it.
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        self.poll();
        let mut close = false;

        ui.horizontal(|ui| {
            theme::caption(ui, "Files on the server");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(theme::ghost_button(RichText::new("×").size(16.0)))
                    .on_hover_text("Close the file browser (Ctrl+Shift+E)")
                    .clicked()
                {
                    close = true;
                }
            });
        });

        match &self.state {
            State::Connecting => {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0).color(theme::AMBER));
                    ui.label(
                        RichText::new("Opening a file transfer session…").color(theme::TEXT_DIM),
                    );
                });
                return close;
            }
            State::Failed(e) => {
                ui.add_space(8.0);
                theme::notice(ui, true, e);
                return close;
            }
            State::Ready => {}
        }

        // Path, editable: Enter goes there.
        ui.horizontal(|ui| {
            let up = sftp::parent(&self.path);
            if ui
                .add_enabled(
                    up.is_some(),
                    theme::secondary_button("Up").min_size(egui::vec2(44.0, 28.0)),
                )
                .on_hover_text("The folder above")
                .clicked()
                && let Some(up) = up
            {
                self.navigate(up);
            }
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.path_text)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY),
            );
            if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let target = self.path_text.trim().to_string();
                if !target.is_empty() {
                    self.navigate(target);
                }
            }
        });

        let selected = self.selected_entry();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
            if ui.add(theme::secondary_button("Upload…")).clicked()
                && let Some(files) = rfd::FileDialog::new()
                    .set_title("Upload files to the server")
                    .pick_files()
            {
                self.upload(files);
            }
            let file_selected = selected.as_ref().is_some_and(|e| !e.attrs.is_dir());
            if ui
                .add_enabled(file_selected, theme::secondary_button("Download…"))
                .clicked()
                && let Some(entry) = &selected
            {
                self.download(entry);
            }
            if ui.add(theme::ghost_button("New folder")).clicked() {
                self.dialog = Some(Dialog::NewFolder(String::new()));
            }
            if ui
                .add_enabled(selected.is_some(), theme::ghost_button("Rename"))
                .clicked()
                && let Some(entry) = &selected
            {
                self.dialog = Some(Dialog::Rename {
                    from: entry.name.clone(),
                    to: entry.name.clone(),
                });
            }
            if ui
                .add_enabled(
                    selected.is_some(),
                    theme::ghost_button(RichText::new("Delete").color(theme::RED)),
                )
                .clicked()
                && let Some(entry) = &selected
            {
                self.dialog = Some(Dialog::Delete(entry.clone()));
            }
            if ui
                .add(theme::ghost_button("Refresh"))
                .on_hover_text("Read the folder again")
                .clicked()
            {
                self.refresh();
            }
        });
        ui.add_space(4.0);

        // The progress of the copy in progress, and the last result.
        if let Some((name, progress)) = &self.transfer {
            let done = progress.done.load(Ordering::Relaxed);
            let total = progress.total.load(Ordering::Relaxed);
            let fraction = if total > 0 {
                (done as f32 / total as f32).min(1.0)
            } else {
                0.0
            };
            let waiting = self.busy.saturating_sub(1);
            let more = if waiting > 0 {
                format!(" · {waiting} more waiting")
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!("{name} — {}{more}", human_size(done)))
                    .size(12.0)
                    .color(theme::TEXT_DIM),
            );
            ui.horizontal(|ui| {
                let bar = egui::ProgressBar::new(fraction)
                    .fill(theme::ACCENT)
                    .desired_height(6.0)
                    .desired_width((ui.available_width() - 70.0).max(60.0));
                ui.add(if total > 0 { bar } else { bar.animate(true) });
                if ui.add(theme::ghost_button("Cancel")).clicked() {
                    progress.cancel.store(true, Ordering::Relaxed);
                }
            });
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(200));
        }
        if let Some((is_error, text)) = &self.message {
            theme::notice(ui, *is_error, text);
        }
        ui.add_space(4.0);

        // The folder's contents.
        let mut open = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if self.loading && self.entries.is_empty() {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                for entry in &self.entries {
                    let is_selected = self.selected.as_deref() == Some(entry.name.as_str());
                    let row = entry_row(ui, entry, is_selected);
                    if row.double_clicked() {
                        open = Some(entry.clone());
                    } else if row.clicked() {
                        self.selected = Some(entry.name.clone());
                    }
                }
                if self.entries.is_empty() && !self.loading {
                    ui.label(RichText::new("This folder is empty.").color(theme::TEXT_FAINT));
                }
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Drop files onto the window to upload them here.")
                        .size(11.5)
                        .color(theme::TEXT_FAINT),
                );
            });
        if let Some(entry) = open {
            self.open(&entry);
        }

        self.show_dialog(ui.ctx());
        close
    }

    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        // Some(true): go ahead; Some(false): cancel.
        let answer = match dialog {
            Dialog::NewFolder(name) => {
                theme::modal(ctx, "files-new-folder", "New folder", theme::ACCENT, |ui| {
                    ui.label("Name of the new folder:");
                    ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY))
                        .request_focus();
                    ui.add_space(12.0);
                    buttons(ui, "Create", enter, escape)
                })
            }
            Dialog::Rename { from, to } => {
                let title = format!("Rename {from}");
                theme::modal(ctx, "files-rename", &title, theme::ACCENT, |ui| {
                    ui.label("New name:");
                    ui.add(egui::TextEdit::singleline(to).desired_width(f32::INFINITY))
                        .request_focus();
                    ui.add_space(12.0);
                    buttons(ui, "Rename", enter, escape)
                })
            }
            Dialog::Delete(entry) => {
                let what = if entry.attrs.is_dir() {
                    "folder"
                } else {
                    "file"
                };
                theme::modal(ctx, "files-delete", "Delete", theme::AMBER, |ui| {
                    ui.label(format!(
                        "Delete the {what} '{}' on the server? This can't be undone.",
                        entry.name
                    ));
                    if entry.attrs.is_dir() {
                        ui.label(
                            RichText::new("Only empty folders can be deleted.")
                                .size(12.0)
                                .color(theme::TEXT_DIM),
                        );
                    }
                    ui.add_space(12.0);
                    buttons(ui, "Delete", enter, escape)
                })
            }
            Dialog::Replace(files) => {
                let count = files.len();
                theme::modal(ctx, "files-replace", "Replace files?", theme::AMBER, |ui| {
                    ui.label(if count == 1 {
                        "A file with this name already exists in this folder. Replace it?"
                            .to_string()
                    } else {
                        "Some of these files already exist in this folder. Replace them?"
                            .to_string()
                    });
                    ui.add_space(12.0);
                    buttons(ui, "Replace", enter, escape)
                })
            }
        };
        match answer {
            None => {}
            Some(false) => self.dialog = None,
            Some(true) => match self.dialog.take() {
                Some(Dialog::NewFolder(name)) => {
                    if let Some(name) = valid_name(&name, &mut self.message) {
                        self.busy += 1;
                        self.send(Command::Mkdir(sftp::join(&self.path, &name)));
                    }
                }
                Some(Dialog::Rename { from, to }) => {
                    if let Some(to) = valid_name(&to, &mut self.message)
                        && to != from
                    {
                        self.busy += 1;
                        self.selected = Some(to.clone());
                        self.send(Command::Rename {
                            from: sftp::join(&self.path, &from),
                            to: sftp::join(&self.path, &to),
                        });
                    }
                }
                Some(Dialog::Delete(entry)) => {
                    self.busy += 1;
                    self.selected = None;
                    self.send(Command::Remove {
                        path: sftp::join(&self.path, &entry.name),
                        dir: entry.attrs.is_dir(),
                    });
                }
                Some(Dialog::Replace(files)) => self.start_uploads(files),
                None => {}
            },
        }
    }
}

/// A name for a new or renamed item: not empty, no slashes.
fn valid_name(name: &str, message: &mut Option<(bool, String)>) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        *message = Some((true, format!("'{name}' is not a valid name.")));
        return None;
    }
    Some(name.to_string())
}

/// OK / Cancel for the panel's dialogs. `Some(true)` to go ahead.
fn buttons(ui: &mut egui::Ui, ok: &str, enter: bool, escape: bool) -> Option<bool> {
    let mut answer = None;
    ui.horizontal(|ui| {
        if ui.add(theme::primary_button(ok)).clicked() || enter {
            answer = Some(true);
        }
        if ui.add(theme::secondary_button("Cancel")).clicked() || escape {
            answer = Some(false);
        }
    });
    answer
}

/// One file or folder: a small icon, its name, and its size on the right.
fn entry_row(ui: &mut egui::Ui, entry: &Entry, selected: bool) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 24.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter_at(rect);
    if selected {
        painter.rect_filled(rect, 4.0, theme::ACCENT_SOFT);
    } else if response.hovered() {
        painter.rect_filled(rect, 4.0, theme::RAISED);
    }
    // Folder: a filled accent square; link: hollow; file: a dim square.
    let icon = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        egui::vec2(9.0, 9.0),
    );
    if entry.attrs.is_dir() {
        painter.rect_filled(icon, 2.0, theme::ACCENT);
    } else if entry.attrs.is_symlink() {
        painter.rect_stroke(
            icon,
            2.0,
            egui::Stroke::new(1.5, theme::BLUE),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.rect_filled(icon, 2.0, theme::TEXT_FAINT);
    }
    let name_color = if entry.attrs.is_dir() {
        theme::TEXT_STRONG
    } else {
        theme::TEXT
    };
    let size_text = match entry.attrs.size {
        Some(bytes) if !entry.attrs.is_dir() => human_size(bytes),
        _ => String::new(),
    };
    let size_width = 70.0;
    painter.text(
        egui::pos2(rect.right() - 6.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        size_text,
        egui::FontId::proportional(11.5),
        theme::TEXT_DIM,
    );
    let name_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 24.0, rect.top()),
        egui::pos2(rect.right() - size_width, rect.bottom()),
    );
    ui.painter_at(name_rect).text(
        egui::pos2(name_rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        &entry.name,
        egui::FontId::proportional(13.0),
        name_color,
    );
    let hint = if entry.attrs.is_dir() {
        "Double-click to open"
    } else {
        "Double-click to download"
    };
    response.on_hover_text(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_names() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1_400_000), "1.4 MB");
        assert_eq!(remote_name("/home/ann/notes.txt"), "notes.txt");
        assert_eq!(remote_name("/home/ann/"), "ann");
        let mut message = None;
        assert_eq!(valid_name(" logs ", &mut message).as_deref(), Some("logs"));
        assert!(valid_name("a/b", &mut message).is_none());
        assert!(message.is_some());
    }
}
