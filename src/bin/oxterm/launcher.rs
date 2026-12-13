//! The session manager: saved sessions on the left (grouped by folder and
//! searchable), the connection form on the right, settings below it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use eframe::egui::{self, Key, RichText};
use oxterm::config::{ConfigStore, SavedSession, Settings};

use crate::import::{ImportDialog, ImportOutcome};
use crate::session::ConnectParams;
use crate::theme;

/// The form column doesn't grow past this on wide windows.
const MAX_FORM_WIDTH: f32 = 600.0;
/// Left column of the forms, so the fields of both groups line up.
const FORM_LABEL_WIDTH: f32 = 84.0;
/// Room kept free for the scroll bar on the right.
const SCROLL_GUTTER: f32 = 18.0;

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

    /// The same connection as a command line, for the preview above the
    /// form. PuTTY keys only work with Oxterm's own console client, which
    /// takes the same options as OpenSSH's `ssh`.
    fn command(&self) -> Option<String> {
        let host = self.host.trim();
        if host.is_empty() {
            return None;
        }
        let identity = self.identity();
        let ppk = identity
            .as_ref()
            .and_then(|p| p.extension())
            .is_some_and(|e| e.eq_ignore_ascii_case("ppk"));
        let mut parts = vec![if ppk { "oxterm-cli" } else { "ssh" }.to_string()];
        if let Ok(port) = self.port()
            && port != 22
        {
            parts.push(format!("-p {port}"));
        }
        if let Some(id) = identity {
            parts.push(format!("-i {}", quote(&id.display().to_string())));
        }
        let user = self.user.trim();
        parts.push(if user.is_empty() {
            quote(host)
        } else {
            quote(&format!("{user}@{host}"))
        });
        Some(parts.join(" "))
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

        let sidebar = egui::Frame::new()
            .fill(theme::SURFACE)
            .inner_margin(egui::Margin {
                left: 12,
                right: 10,
                top: 14,
                bottom: 10,
            });
        egui::Panel::left("sessions")
            .frame(sidebar)
            .resizable(true)
            .default_size(250.0)
            .min_size(190.0)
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

        let main = egui::Frame::new()
            .fill(theme::BG)
            .inner_margin(egui::Margin::symmetric(24, 20));
        egui::CentralPanel::default().frame(main).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    // A centred column that doesn't stretch on wide windows.
                    let room = ui.available_width() - SCROLL_GUTTER;
                    let width = room.min(MAX_FORM_WIDTH);
                    let pad = ((room - width) / 2.0).max(0.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(pad);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.set_width(width);
                            if let Some(err) = store.load_error() {
                                theme::notice(ui, true, err);
                                ui.add_space(10.0);
                            }
                            if let Some(p) = self.form_ui(ui, store) {
                                connect = Some(p);
                            }
                            ui.add_space(18.0);
                            settings_changed = settings_ui(ui, store, settings);
                        });
                    });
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

        // Brand.
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::hover());
            theme::logo(ui.painter(), rect);
            ui.add_space(2.0);
            ui.label(
                RichText::new("Oxterm")
                    .size(17.0)
                    .strong()
                    .color(theme::TEXT_STRONG),
            );
            ui.label(
                RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                    .size(11.0)
                    .color(theme::TEXT_FAINT),
            );
        });
        ui.add_space(12.0);

        ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Search sessions…")
                .margin(egui::Margin::symmetric(10, 6))
                .desired_width(f32::INFINITY),
        );
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            theme::caption(ui, "Saved sessions");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .add(theme::ghost_button(RichText::new("New").size(12.5)))
                    .on_hover_text("Start a new session")
                    .clicked()
                {
                    self.new_session();
                }
                if ui
                    .add(theme::ghost_button(RichText::new("Import").size(12.5)))
                    .on_hover_text("Import sessions from PuTTY")
                    .clicked()
                {
                    self.import = Some(ImportDialog::new(store));
                }
            });
        });
        ui.add_space(4.0);

        let sessions = &store.config().sessions;
        if sessions.is_empty() {
            ui.add_space(8.0);
            ui.label(
                RichText::new("No saved sessions yet.\nFill in the form, name it and click Save — or import them from PuTTY.")
                    .color(theme::TEXT_DIM),
            );
            return None;
        }

        // Group by folder; both folders and names sorted case-insensitively.
        let needle = self.filter.trim().to_lowercase();
        let mut groups: BTreeMap<String, Vec<&SavedSession>> = BTreeMap::new();
        for s in sessions.iter().filter(|s| matches_filter(s, &needle)) {
            groups.entry(s.folder.to_lowercase()).or_default().push(s);
        }
        if groups.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new("No matches.").color(theme::TEXT_DIM));
            return None;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (key, mut list) in groups {
                list.sort_by_key(|s| s.name.to_lowercase());
                let mut rows = |ui: &mut egui::Ui| {
                    for s in list.iter() {
                        let selected = self
                            .editing
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(&s.name));
                        let row =
                            session_row(ui, s, selected).on_hover_text("Double-click to connect");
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
                    ui.add_space(6.0);
                    egui::CollapsingHeader::new(
                        RichText::new(label)
                            .size(12.5)
                            .strong()
                            .color(theme::TEXT_DIM),
                    )
                    .id_salt(("folder", key))
                    .default_open(true)
                    .show(ui, rows);
                }
            }
        });
        action
    }

    fn form_ui(&mut self, ui: &mut egui::Ui, store: &mut ConfigStore) -> Option<ConnectParams> {
        let (title, subtitle) = match &self.editing {
            Some(name) => (name.clone(), "Saved session".to_string()),
            None => (
                "New connection".to_string(),
                "Connect to any SSH server, and save it for next time.".to_string(),
            ),
        };
        ui.label(
            RichText::new(title)
                .size(22.0)
                .strong()
                .color(theme::TEXT_STRONG),
        );
        ui.label(RichText::new(subtitle).color(theme::TEXT_DIM));
        ui.add_space(12.0);

        if command_preview(ui, &self.form) {
            self.message = Some((false, "Command copied to the clipboard.".into()));
        }
        ui.add_space(12.0);

        let field_width = (ui.available_width() - 150.0).clamp(160.0, 380.0);
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("form")
                .num_columns(2)
                .spacing([14.0, 10.0])
                .min_col_width(FORM_LABEL_WIDTH)
                .show(ui, |ui| {
                    form_label(ui, "Host");
                    ui.horizontal(|ui| {
                        let host = text_field(
                            ui,
                            &mut self.form.host,
                            "example.com or 192.0.2.10",
                            (field_width - 110.0).max(120.0),
                        );
                        if self.focus_host {
                            host.request_focus();
                            self.focus_host = false;
                        }
                        ui.label(RichText::new("Port").color(theme::TEXT_DIM));
                        text_field(ui, &mut self.form.port, "22", 56.0);
                    });
                    ui.end_row();

                    form_label(ui, "User");
                    text_field(
                        ui,
                        &mut self.form.user,
                        "optional; asked when connecting",
                        field_width,
                    );
                    ui.end_row();

                    form_label(ui, "Private key");
                    ui.horizontal(|ui| {
                        text_field(
                            ui,
                            &mut self.form.identity,
                            "optional; default: ~/.ssh/id_*",
                            (field_width - 86.0).max(120.0),
                        );
                        if ui.add(theme::secondary_button("Browse…")).clicked()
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
                });

            ui.add_space(14.0);
            theme::caption(ui, "Save as");
            ui.add_space(6.0);
            egui::Grid::new("save-as")
                .num_columns(2)
                .spacing([14.0, 10.0])
                .min_col_width(FORM_LABEL_WIDTH)
                .show(ui, |ui| {
                    form_label(ui, "Name");
                    text_field(
                        ui,
                        &mut self.form.name,
                        "needed to save, e.g. Web server",
                        field_width,
                    );
                    ui.end_row();
                    form_label(ui, "Folder");
                    text_field(
                        ui,
                        &mut self.form.folder,
                        "optional, e.g. Work/Production",
                        field_width,
                    );
                    ui.end_row();
                });
        });

        ui.add_space(14.0);
        let mut connect = false;
        let mut save = false;
        ui.horizontal(|ui| {
            connect = ui
                .add(theme::primary_button("Connect").min_size(egui::vec2(110.0, 32.0)))
                .on_hover_text("Enter")
                .clicked();
            save = ui
                .add(theme::secondary_button("Save").min_size(egui::vec2(80.0, 32.0)))
                .on_hover_text("Ctrl+S")
                .clicked();
            if self.editing.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(theme::ghost_button(
                            RichText::new("Delete").color(theme::RED),
                        ))
                        .clicked()
                    {
                        self.confirm_delete = true;
                        self.message = None;
                    }
                });
            }
        });

        if self.confirm_delete
            && let Some(name) = self.editing.clone()
        {
            ui.add_space(10.0);
            egui::Frame::new()
                .fill(theme::RED.gamma_multiply(0.10))
                .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Delete '{name}'? This can't be undone."))
                                .color(theme::RED),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::secondary_button("Cancel")).clicked() {
                                self.confirm_delete = false;
                            }
                            if ui.add(theme::danger_button("Delete")).clicked() {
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
                        });
                    });
                });
        }

        if let Some((is_error, text)) = &self.message {
            ui.add_space(10.0);
            theme::notice(ui, *is_error, text);
        }

        ui.add_space(10.0);
        ui.label(
            RichText::new("Enter  connect   ·   Ctrl+S  save   ·   Ctrl+Shift+T  new tab")
                .size(11.5)
                .color(theme::TEXT_FAINT),
        );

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

/// Quote a command-line word if it needs it.
fn quote(word: &str) -> String {
    if word.is_empty()
        || word.contains(|c: char| c.is_whitespace() || "\"'$`\\&|;<>()*?".contains(c))
    {
        format!("\"{}\"", word.replace('"', "\\\""))
    } else {
        word.to_string()
    }
}

/// A label in the left column of a form.
fn form_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(theme::TEXT_DIM));
}

fn text_field(ui: &mut egui::Ui, value: &mut String, hint: &str, width: f32) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .margin(egui::Margin::symmetric(9, 6))
            .desired_width(width),
    )
}

/// A saved session in the list: its name, and where it connects to in
/// monospace below. The selected one is tinted with the accent.
fn session_row(ui: &mut egui::Ui, s: &SavedSession, selected: bool) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 40.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter_at(rect);
    if selected {
        painter.rect_filled(rect, theme::RADIUS, theme::ACCENT_SOFT);
        let bar = egui::Rect::from_min_size(
            rect.min + egui::vec2(0.0, 9.0),
            egui::vec2(3.0, rect.height() - 18.0),
        );
        painter.rect_filled(bar, 2.0, theme::ACCENT);
    } else if response.hovered() {
        painter.rect_filled(rect, theme::RADIUS, theme::RAISED);
    }
    let name_color = if selected {
        theme::TEXT_STRONG
    } else {
        theme::TEXT
    };
    painter.text(
        rect.min + egui::vec2(14.0, 6.0),
        egui::Align2::LEFT_TOP,
        &s.name,
        egui::FontId::proportional(13.5),
        name_color,
    );
    let mut address = if s.user.is_empty() {
        s.host.clone()
    } else {
        format!("{}@{}", s.user, s.host)
    };
    if s.port != 22 {
        address.push_str(&format!(":{}", s.port));
    }
    painter.text(
        rect.min + egui::vec2(14.0, 23.0),
        egui::Align2::LEFT_TOP,
        address,
        egui::FontId::monospace(11.0),
        theme::TEXT_DIM,
    );
    response
}

/// The form as a terminal line: `❯ ssh -p 2222 user@host`. Click to copy;
/// returns `true` when copied.
fn command_preview(ui: &mut egui::Ui, form: &Form) -> bool {
    let command = form.command();
    let frame = egui::Frame::new()
        .fill(theme::CHROME)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 9));
    let inner = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
            let c = rect.center();
            ui.painter().line(
                vec![
                    c + egui::vec2(-3.0, -4.5),
                    c + egui::vec2(2.0, 0.0),
                    c + egui::vec2(-3.0, 4.5),
                ],
                egui::Stroke::new(2.0, theme::ACCENT),
            );
            let (text, color) = match &command {
                Some(c) => (c.as_str(), theme::TEXT),
                None => ("ssh user@host", theme::TEXT_FAINT),
            };
            ui.add(
                egui::Label::new(RichText::new(text).monospace().size(13.0).color(color))
                    .truncate(),
            );
        });
    });
    if let Some(command) = command {
        let response = ui
            .interact(
                inner.response.rect,
                ui.scope_id().with("command"),
                egui::Sense::click(),
            )
            .on_hover_text("The same connection as a command line. Click to copy.");
        if response.hovered() {
            ui.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            ui.ctx().copy_text(command);
            return true;
        }
    }
    false
}

/// The settings section. Returns `true` if a value changed.
fn settings_ui(ui: &mut egui::Ui, store: &ConfigStore, settings: &mut Settings) -> bool {
    let mut changed = false;
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::CollapsingHeader::new(RichText::new("Settings").strong().color(theme::TEXT))
            .default_open(false)
            .show(ui, |ui| {
                ui.add_space(6.0);
                egui::Grid::new("settings")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        form_label(ui, "Font size");
                        changed |= ui
                            .add(
                                egui::Slider::new(
                                    &mut settings.font_size,
                                    Settings::MIN_FONT_SIZE..=Settings::MAX_FONT_SIZE,
                                )
                                .step_by(1.0),
                            )
                            .on_hover_text(
                                "In a terminal: Ctrl+= bigger, Ctrl+- smaller, Ctrl+0 reset",
                            )
                            .changed();
                        ui.end_row();

                        form_label(ui, "Scrollback");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut settings.scrollback_lines)
                                    .range(0..=Settings::MAX_SCROLLBACK)
                                    .speed(100),
                            )
                            .changed();
                        ui.end_row();

                        form_label(ui, "Connection");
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
                ui.label(
                    RichText::new(format!("Settings file{mode}: {}", store.path().display()))
                        .size(11.5)
                        .color(theme::TEXT_FAINT),
                );
                ui.label(
                    RichText::new("Passwords are never saved.")
                        .size(11.5)
                        .color(theme::TEXT_FAINT),
                );
            });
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

#[cfg(test)]
mod tests {
    use super::*;

    fn form(host: &str, port: &str, user: &str, identity: &str) -> Form {
        Form {
            host: host.into(),
            port: port.into(),
            user: user.into(),
            identity: identity.into(),
            ..Form::default()
        }
    }

    #[test]
    fn command_preview_matches_the_form() {
        assert_eq!(form("", "", "", "").command(), None);
        assert_eq!(
            form("example.com", "", "", "").command().unwrap(),
            "ssh example.com"
        );
        assert_eq!(
            form("example.com", "2222", "ann", "").command().unwrap(),
            "ssh -p 2222 ann@example.com"
        );
        assert_eq!(
            form("h", "22", "ann", r"C:\Users\Ann Lee\key.pem")
                .command()
                .unwrap(),
            r#"ssh -i "C:\Users\Ann Lee\key.pem" ann@h"#
        );
        // OpenSSH can't read PuTTY keys; Oxterm's console client can.
        assert_eq!(
            form("h", "", "", "/keys/lab.PPK").command().unwrap(),
            "oxterm-cli -i /keys/lab.PPK h"
        );
    }

    #[test]
    fn quoting_keeps_odd_words_intact() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote("say \"hi\""), "\"say \\\"hi\\\"\"");
    }
}
