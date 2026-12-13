//! The session manager: saved sessions on the left (grouped by folder and
//! searchable), the connection form on the right, settings below it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use eframe::egui::{self, Color32, Key, RichText};
use oxterm::config::{ConfigStore, SavedSession, Settings};

use crate::import::{ImportDialog, ImportOutcome};
use crate::session::ConnectParams;

const ERROR: Color32 = Color32::from_rgb(0xff, 0x6b, 0x5e);
const OK: Color32 = Color32::from_rgb(0x8a, 0xd8, 0x6f);

/// Form fields, kept as text so half-typed values (like a port) are allowed.
#[derive(Default, Clone)]
struct Form {
    host: String,
    port: String,
    user: String,
    identity: String,
    name: String,
    folder: String,
}

impl Form {
    fn from_session(s: &SavedSession) -> Self {
        Self {
            host: s.host.clone(),
            port: s.port.to_string(),
            user: s.user.clone(),
            identity: s
                .identity
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            name: s.name.clone(),
            folder: s.folder.clone(),
        }
    }

    fn from_params(p: &ConnectParams) -> Self {
        Self {
            host: p.host.clone(),
            port: p.port.to_string(),
            user: p.user.clone(),
            identity: p
                .identity
                .as_ref()
                .map(|i| i.display().to_string())
                .unwrap_or_default(),
            name: p.name.clone().unwrap_or_default(),
            folder: String::new(),
        }
    }

    fn port(&self) -> Result<u16, String> {
        match self.port.trim() {
            "" => Ok(22),
            p => match p.parse::<u16>() {
                Ok(0) | Err(_) => Err(format!("'{p}' is not a valid port.")),
                Ok(n) => Ok(n),
            },
        }
    }

    fn identity(&self) -> Option<PathBuf> {
        // Windows' "Copy as path" wraps paths in quotes.
        let id = self.identity.trim().trim_matches('"');
        (!id.is_empty()).then(|| PathBuf::from(id))
    }

    /// What's needed to connect. The name is optional: quick connections
    /// don't have to be saved.
    fn params(&self) -> Result<ConnectParams, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err("Enter a host name.".into());
        }
        // An empty user is asked for when connecting ("login as:").
        let user = self.user.trim();
        let name = self.name.trim();
        Ok(ConnectParams {
            host: host.to_string(),
            port: self.port()?,
            user: user.to_string(),
            identity: self.identity(),
            name: (!name.is_empty()).then(|| name.to_string()),
        })
    }

    fn session(&self) -> Result<SavedSession, String> {
        let s = SavedSession {
            name: self.name.trim().to_string(),
            folder: self.folder.trim().trim_matches('/').to_string(),
            host: self.host.trim().to_string(),
            port: self.port()?,
            user: self.user.trim().to_string(),
            identity: self.identity(),
        };
        s.validate()?;
        Ok(s)
    }
}

pub struct Launcher {
    form: Form,
    /// Name of the saved session being edited; `None` for a new one.
    editing: Option<String>,
    filter: String,
    /// `(is_error, text)` shown under the buttons.
    message: Option<(bool, String)>,
    confirm_delete: bool,
    focus_host: bool,
    import: Option<ImportDialog>,
}

impl Launcher {
    pub fn new(error: Option<String>) -> Self {
        Self {
            form: Form::default(),
            editing: None,
            filter: String::new(),
            message: error.map(|e| (true, e)),
            confirm_delete: false,
            focus_host: true,
            import: None,
        }
    }

    /// Back from a closed session: show what was used, selected if saved.
    pub fn from_params(p: &ConnectParams, store: &ConfigStore) -> Self {
        let mut launcher = Self::new(None);
        match p.name.as_deref().and_then(|n| store.config().find(n)) {
            Some(saved) => launcher.select(saved),
            None => launcher.form = Form::from_params(p),
        }
        launcher
    }

    fn select(&mut self, s: &SavedSession) {
        self.form = Form::from_session(s);
        self.editing = Some(s.name.clone());
        self.message = None;
        self.confirm_delete = false;
    }

    fn new_session(&mut self) {
        self.form = Form::default();
        self.editing = None;
        self.message = None;
        self.confirm_delete = false;
        self.focus_host = true;
    }

    fn report<T>(&mut self, result: anyhow::Result<T>, ok: String) {
        self.message = Some(match result {
            Ok(_) => (false, ok),
            Err(e) => (true, format!("{e:#}")),
        });
    }

    /// Draw the manager. Returns parameters when the user wants to connect.
    /// `settings` is the live copy; returns `true` in the second field when
    /// the user changed it.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        store: &mut ConfigStore,
        settings: &mut Settings,
    ) -> (Option<ConnectParams>, bool) {
        let mut connect: Option<ConnectParams> = None;
        let mut settings_changed = false;

        egui::Panel::left("sessions")
            .resizable(true)
            .default_size(230.0)
            .min_size(160.0)
            .show(ui, |ui| {
                if let Some(saved) = self.session_list(ui, store) {
                    match saved {
                        ListAction::Select(s) => self.select(&s),
                        ListAction::Connect(s) => {
                            self.select(&s);
                            connect = Some(ConnectParams::from(&s));
                        }
                    }
                }
            });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if let Some(err) = store.load_error() {
                    ui.colored_label(ERROR, err);
                    ui.add_space(8.0);
                }
                if let Some(p) = self.form_ui(ui, store) {
                    connect = Some(p);
                }
                ui.add_space(16.0);
                settings_changed = settings_ui(ui, store, settings);
            });
        });

        if let Some(dialog) = self.import.as_mut() {
            match dialog.show(ui.ctx(), store) {
                ImportOutcome::Open => {}
                ImportOutcome::Cancelled => self.import = None,
                ImportOutcome::Imported(msg) => {
                    self.import = None;
                    self.message = Some((false, msg));
                }
            }
        }

        (connect, settings_changed)
    }

    fn session_list(&mut self, ui: &mut egui::Ui, store: &ConfigStore) -> Option<ListAction> {
        let mut action = None;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.heading("Sessions");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("New")
                    .on_hover_text("Start a new session")
                    .clicked()
                {
                    self.new_session();
                }
                if ui
                    .button("Import")
                    .on_hover_text("Import sessions from PuTTY")
                    .clicked()
                {
                    self.import = Some(ImportDialog::new(store));
                }
            });
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Search")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);

        let sessions = &store.config().sessions;
        if sessions.is_empty() {
            ui.weak("No saved sessions yet.\nFill in the form and click Save.");
            return None;
        }

        // Group by folder; both folders and names sorted case-insensitively.
        let needle = self.filter.trim().to_lowercase();
        let mut groups: BTreeMap<String, Vec<&SavedSession>> = BTreeMap::new();
        for s in sessions.iter().filter(|s| matches_filter(s, &needle)) {
            groups.entry(s.folder.to_lowercase()).or_default().push(s);
        }
        if groups.is_empty() {
            ui.weak("No matches.");
            return None;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            for (key, mut list) in groups {
                list.sort_by_key(|s| s.name.to_lowercase());
                let mut rows = |ui: &mut egui::Ui| {
                    for s in list.iter() {
                        let selected = self
                            .editing
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&s.name));
                        let row = ui
                            .selectable_label(selected, &s.name)
                            .on_hover_text(format!("{}@{}:{}", s.user, s.host, s.port));
                        if row.double_clicked() {
                            action = Some(ListAction::Connect((*s).clone()));
                        } else if row.clicked() {
                            action = Some(ListAction::Select((*s).clone()));
                        }
                    }
                };
                if key.is_empty() {
                    rows(ui);
                } else {
                    // Show the folder as first written, keyed case-insensitively.
                    let label = list[0].folder.clone();
                    egui::CollapsingHeader::new(RichText::new(label).strong())
                        .id_salt(("folder", key))
                        .default_open(true)
                        .show(ui, rows);
                }
            }
        });
        action
    }

    fn form_ui(&mut self, ui: &mut egui::Ui, store: &mut ConfigStore) -> Option<ConnectParams> {
        let title = match &self.editing {
            Some(name) => name.clone(),
            None => "New session".to_string(),
        };
        ui.heading(title);
        ui.add_space(8.0);

        let field = |ui: &mut egui::Ui, value: &mut String, hint: &str, width: f32| {
            ui.add(
                egui::TextEdit::singleline(value)
                    .hint_text(hint)
                    .desired_width(width),
            )
        };
        egui::Grid::new("form")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Host");
                let host = field(ui, &mut self.form.host, "example.com or 192.0.2.10", 300.0);
                if self.focus_host {
                    host.request_focus();
                    self.focus_host = false;
                }
                ui.end_row();
                ui.label("Port");
                field(ui, &mut self.form.port, "22", 80.0);
                ui.end_row();
                ui.label("User");
                field(
                    ui,
                    &mut self.form.user,
                    "optional; asked when connecting",
                    300.0,
                );
                ui.end_row();
                ui.label("Private key");
                ui.horizontal(|ui| {
                    field(
                        ui,
                        &mut self.form.identity,
                        "optional; default: ~/.ssh/id_*",
                        300.0,
                    );
                    if ui.button("Browse…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title("Choose a private key")
                            .add_filter("Private keys", &["ppk", "pem", "key"])
                            .add_filter("All files", &["*"])
                            .pick_file()
                    {
                        self.form.identity = path.display().to_string();
                    }
                });
                ui.end_row();

                ui.label("");
                ui.separator();
                ui.end_row();
                ui.label("Session name");
                field(
                    ui,
                    &mut self.form.name,
                    "needed to save, e.g. Web server",
                    300.0,
                );
                ui.end_row();
                ui.label("Folder");
                field(
                    ui,
                    &mut self.form.folder,
                    "optional, e.g. Work/Production",
                    300.0,
                );
                ui.end_row();
            });

        ui.add_space(12.0);
        let mut connect = false;
        let mut save = false;
        ui.horizontal(|ui| {
            connect = ui
                .add(
                    egui::Button::new(RichText::new("Connect").strong())
                        .min_size(egui::vec2(100.0, 26.0)),
                )
                .on_hover_text("Enter")
                .clicked();
            save = ui
                .add(egui::Button::new("Save").min_size(egui::vec2(70.0, 26.0)))
                .on_hover_text("Ctrl+S")
                .clicked();
            if self.editing.is_some()
                && ui
                    .add(egui::Button::new("Delete").min_size(egui::vec2(70.0, 26.0)))
                    .clicked()
            {
                self.confirm_delete = true;
                self.message = None;
            }
        });

        if self.confirm_delete
            && let Some(name) = self.editing.clone()
        {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.colored_label(ERROR, format!("Delete '{name}'?"));
                if ui.button("Delete").clicked() {
                    let result = store.update(|c| {
                        c.remove(&name);
                        Ok(())
                    });
                    let ok = result.is_ok();
                    self.report(result, format!("Deleted '{name}'."));
                    if ok {
                        let message = self.message.take();
                        self.new_session();
                        self.message = message;
                    }
                    self.confirm_delete = false;
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_delete = false;
                }
            });
        }

        if let Some((is_error, text)) = &self.message {
            ui.add_space(8.0);
            ui.colored_label(if *is_error { ERROR } else { OK }, text);
        }

        // Read modifiers from each key event, not the state at the end of the
        // frame: a quick Ctrl+S can press and release Ctrl within one frame.
        let pressed = |want: Key, check: fn(&egui::Modifiers) -> bool| {
            ui.input(|i| {
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. }
                        if *key == want && check(modifiers))
                })
            })
        };
        let enter = pressed(Key::Enter, |m| !m.any());
        let ctrl_s = pressed(Key::S, |m| m.command_only());
        if save || ctrl_s {
            self.save(store);
        }
        if connect || enter {
            match self.form.params() {
                Ok(p) => return Some(p),
                Err(e) => self.message = Some((true, e)),
            }
        }
        None
    }

    fn save(&mut self, store: &mut ConfigStore) {
        let session = match self.form.session() {
            Ok(s) => s,
            Err(e) => {
                self.message = Some((true, e));
                return;
            }
        };
        let original = self.editing.clone();
        let name = session.name.clone();
        let result = store.update(|c| c.upsert(original.as_deref(), session));
        let ok = result.is_ok();
        self.report(result, format!("Saved '{name}'."));
        if ok {
            self.editing = Some(name);
        }
    }
}

enum ListAction {
    Select(SavedSession),
    Connect(SavedSession),
}

fn matches_filter(s: &SavedSession, needle: &str) -> bool {
    needle.is_empty()
        || [&s.name, &s.folder, &s.host, &s.user]
            .iter()
            .any(|f| f.to_lowercase().contains(needle))
}

/// The settings section. Returns `true` if a value changed.
fn settings_ui(ui: &mut egui::Ui, store: &ConfigStore, settings: &mut Settings) -> bool {
    let mut changed = false;
    egui::CollapsingHeader::new("Settings")
        .default_open(false)
        .show(ui, |ui| {
            egui::Grid::new("settings")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Font size");
                    changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut settings.font_size,
                                Settings::MIN_FONT_SIZE..=Settings::MAX_FONT_SIZE,
                            )
                            .step_by(1.0),
                        )
                        .on_hover_text("In a terminal: Ctrl+= bigger, Ctrl+- smaller, Ctrl+0 reset")
                        .changed();
                    ui.end_row();

                    ui.label("Scrollback lines");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut settings.scrollback_lines)
                                .range(0..=Settings::MAX_SCROLLBACK)
                                .speed(100),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("Connection");
                    changed |= ui
                        .checkbox(
                            &mut settings.auto_reconnect,
                            "Reconnect when the connection drops",
                        )
                        .on_hover_text(
                            "Retries after 2, 4, 8 … up to 30 seconds. Not after you log out \
                             or a login fails.",
                        )
                        .changed();
                    ui.end_row();
                });
            ui.add_space(6.0);
            let mode = if store.is_portable() {
                " (portable)"
            } else {
                ""
            };
            ui.weak(format!("Settings file{mode}: {}", store.path().display()));
            ui.weak("Passwords are never saved.");
        });
    changed
}

impl From<&SavedSession> for ConnectParams {
    fn from(s: &SavedSession) -> Self {
        Self {
            host: s.host.clone(),
            port: s.port,
            user: s.user.clone(),
            identity: s.identity.clone(),
            name: Some(s.name.clone()),
        }
    }
}
