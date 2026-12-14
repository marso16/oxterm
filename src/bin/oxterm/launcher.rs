//! The session manager: saved sessions on the left (grouped by folder and
//! searchable), the connection form on the right, settings below it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use eframe::egui::{self, Key, RichText};
use oxterm::config::{ConfigStore, Protocol, SavedSession, Settings};
use oxterm::forward::{self, Forward, Kind};
use oxterm::jump::Jump;
use oxterm::serial::{Flow, Parity, SerialConfig, StopBits};

use crate::hosts::HostsDialog;
use crate::import::{ImportDialog, ImportOutcome};
use crate::session::ConnectParams;
use crate::snippets;
use crate::terminal::palette;
use crate::theme;
use crate::update::{self, Updater};

/// The form column doesn't grow past this on wide windows.
const MAX_FORM_WIDTH: f32 = 600.0;
/// Left column of the forms, so the fields of both groups line up.
const FORM_LABEL_WIDTH: f32 = 84.0;
/// Room kept free for the scroll bar on the right.
const SCROLL_GUTTER: f32 = 18.0;

/// Form fields, kept as text so half-typed values (like a port) are allowed.
#[derive(Default, Clone)]
struct Form {
    protocol: Protocol,
    /// The host, or for serial sessions the serial line.
    host: String,
    port: String,
    user: String,
    identity: String,
    /// `[user@]host[:port]`, as typed; empty for none.
    jump: String,
    name: String,
    folder: String,
    forwards: Vec<ForwardRow>,
    /// Serial speed as typed; the other serial settings are in `serial`.
    speed: String,
    serial: SerialConfig,
    on_login: String,
}

/// One port forward in the form, as typed.
#[derive(Default, Clone)]
struct ForwardRow {
    kind: Kind,
    /// `[address:]port`
    source: String,
    /// `host:port`; unused for dynamic forwards.
    destination: String,
}

impl ForwardRow {
    fn from_forward(f: &Forward) -> Self {
        Self {
            kind: f.kind,
            source: f.source(),
            destination: f.destination(),
        }
    }

    fn is_blank(&self) -> bool {
        self.source.trim().is_empty()
            && (self.kind == Kind::Dynamic || self.destination.trim().is_empty())
    }
}

impl Form {
    fn from_session(s: &SavedSession) -> Self {
        let serial = s.serial.unwrap_or_default();
        Self {
            protocol: s.protocol,
            host: s.host.clone(),
            port: if s.protocol == Protocol::Serial {
                String::new()
            } else {
                s.port.to_string()
            },
            user: s.user.clone(),
            identity: s
                .identity
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            jump: s.jump.as_ref().map(|j| j.to_string()).unwrap_or_default(),
            name: s.name.clone(),
            folder: s.folder.clone(),
            forwards: s.forwards.iter().map(ForwardRow::from_forward).collect(),
            speed: serial.speed.to_string(),
            serial,
            on_login: s.on_login.clone(),
        }
    }

    fn from_params(p: &ConnectParams) -> Self {
        let serial = p.serial.unwrap_or_default();
        Self {
            protocol: p.protocol,
            host: p.host.clone(),
            port: if p.protocol == Protocol::Serial {
                String::new()
            } else {
                p.port.to_string()
            },
            user: p.user.clone(),
            identity: p
                .identity
                .as_ref()
                .map(|i| i.display().to_string())
                .unwrap_or_default(),
            jump: p.jump.as_ref().map(|j| j.to_string()).unwrap_or_default(),
            name: p.name.clone().unwrap_or_default(),
            folder: String::new(),
            forwards: p.forwards.iter().map(ForwardRow::from_forward).collect(),
            speed: serial.speed.to_string(),
            serial,
            on_login: p.on_login.clone(),
        }
    }

    /// Switch the connection type. A port left at the old type's default
    /// follows the new one (22 for SSH, 23 for Telnet).
    fn set_protocol(&mut self, protocol: Protocol) {
        if self.port.trim() == self.protocol.default_port().to_string() {
            self.port.clear();
        }
        self.protocol = protocol;
    }

    fn port(&self) -> Result<u16, String> {
        match self.port.trim() {
            "" => Ok(self.protocol.default_port()),
            p => match p.parse::<u16>() {
                Ok(0) | Err(_) => Err(format!("'{p}' is not a valid port.")),
                Ok(n) => Ok(n),
            },
        }
    }

    fn serial_config(&self) -> Result<SerialConfig, String> {
        let speed = match self.speed.trim() {
            "" => SerialConfig::default().speed,
            s => match s.parse::<u32>() {
                Ok(n) if n > 0 => n,
                _ => return Err(format!("'{s}' is not a valid serial speed.")),
            },
        };
        let config = SerialConfig {
            speed,
            ..self.serial
        };
        config.validate()?;
        Ok(config)
    }

    /// The port forwards. Rows left empty are ignored, so clicking "Add"
    /// by mistake doesn't block saving.
    fn forwards(&self) -> Result<Vec<Forward>, String> {
        if self.protocol != Protocol::Ssh {
            return Ok(Vec::new());
        }
        let mut forwards = Vec::new();
        for (i, row) in self.forwards.iter().enumerate() {
            if row.is_blank() {
                continue;
            }
            let destination = match row.kind {
                Kind::Dynamic => "",
                _ => row.destination.as_str(),
            };
            let f = Forward::from_parts(row.kind, &row.source, destination)
                .map_err(|e| format!("Port forward {}: {e}", i + 1))?;
            forwards.push(f);
        }
        forward::check_list(&forwards)?;
        Ok(forwards)
    }

    fn identity(&self) -> Option<PathBuf> {
        if self.protocol != Protocol::Ssh {
            return None;
        }
        // Windows' "Copy as path" wraps paths in quotes.
        let id = self.identity.trim().trim_matches('"');
        (!id.is_empty()).then(|| PathBuf::from(id))
    }

    /// The jump host, if one is filled in. SSH only.
    fn jump(&self) -> Result<Option<Jump>, String> {
        let text = self.jump.trim();
        if self.protocol != Protocol::Ssh || text.is_empty() {
            return Ok(None);
        }
        text.parse().map(Some)
    }

    /// The user name; only SSH asks for one up front.
    fn user(&self) -> String {
        match self.protocol {
            Protocol::Ssh => self.user.trim().to_string(),
            _ => String::new(),
        }
    }

    fn missing_host(&self) -> String {
        match self.protocol {
            Protocol::Serial => "Enter the serial line, e.g. COM3.".into(),
            _ => "Enter a host name.".into(),
        }
    }

    /// What's needed to connect. The name is optional: quick connections
    /// don't have to be saved.
    fn params(&self) -> Result<ConnectParams, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err(self.missing_host());
        }
        let serial = self.protocol == Protocol::Serial;
        let name = self.name.trim();
        Ok(ConnectParams {
            protocol: self.protocol,
            host: host.to_string(),
            port: if serial { 22 } else { self.port()? },
            // An empty user is asked for when connecting ("login as:").
            user: self.user(),
            identity: self.identity(),
            jump: self.jump()?,
            forwards: self.forwards()?,
            serial: if serial {
                Some(self.serial_config()?)
            } else {
                None
            },
            on_login: self.on_login.trim_end().to_string(),
            name: (!name.is_empty()).then(|| name.to_string()),
        })
    }

    /// The same connection as a command line, for the preview above the
    /// form. PuTTY keys only work with Oxterm's own console client, which
    /// takes the same options as OpenSSH's `ssh`. Serial lines are shown as
    /// a `plink` command, PuTTY's command-line tool.
    fn command(&self) -> Option<String> {
        let host = self.host.trim();
        if host.is_empty() {
            return None;
        }
        match self.protocol {
            Protocol::Telnet => {
                return Some(match self.port() {
                    Ok(port) if port != 23 => format!("telnet {} {port}", quote(host)),
                    _ => format!("telnet {}", quote(host)),
                });
            }
            Protocol::Serial => {
                let c = self.serial_config().unwrap_or(self.serial);
                let parity = match c.parity {
                    Parity::None => 'n',
                    Parity::Odd => 'o',
                    Parity::Even => 'e',
                    Parity::Mark => 'm',
                    Parity::Space => 's',
                };
                let flow = match c.flow {
                    Flow::None => 'N',
                    Flow::XonXoff => 'X',
                    Flow::RtsCts => 'R',
                    Flow::DsrDtr => 'D',
                };
                return Some(format!(
                    "plink -serial {} -sercfg {},{},{parity},{},{flow}",
                    quote(host),
                    c.speed,
                    c.data_bits,
                    c.stop_bits.label()
                ));
            }
            Protocol::Ssh => {}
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
        if let Ok(Some(jump)) = self.jump() {
            parts.push(format!("-J {}", quote(&jump.to_string())));
        }
        if let Ok(forwards) = self.forwards() {
            // `-L 8080:localhost:80`: the spec after the letter.
            parts.extend(
                forwards
                    .iter()
                    .map(|f| format!("-{} {}", f.kind.letter(), quote(&f.to_string()[2..]))),
            );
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
        let serial = self.protocol == Protocol::Serial;
        let s = SavedSession {
            name: self.name.trim().to_string(),
            folder: self.folder.trim().trim_matches('/').to_string(),
            protocol: self.protocol,
            host: self.host.trim().to_string(),
            port: if serial { 22 } else { self.port()? },
            user: self.user(),
            identity: self.identity(),
            jump: self.jump()?,
            forwards: self.forwards()?,
            serial: if serial {
                Some(self.serial_config()?)
            } else {
                None
            },
            on_login: self.on_login.trim_end().to_string(),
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
    hosts: Option<HostsDialog>,
    snippet_editor: Option<snippets::Editor>,
    /// What the main area shows, picked in the sidebar menu.
    page: Page,
}

/// The pages of the sidebar menu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    /// The connection form (new or saved session).
    Connect,
    Snippets,
    Settings,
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
            hosts: None,
            snippet_editor: None,
            page: Page::Connect,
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
        self.page = Page::Connect;
        self.form = Form::from_session(s);
        self.editing = Some(s.name.clone());
        self.message = None;
        self.confirm_delete = false;
    }

    fn new_session(&mut self) {
        self.page = Page::Connect;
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
        updater: &mut Updater,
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
                            updater.banner(ui);
                            match self.page {
                                Page::Connect => {
                                    if let Some(p) = self.form_ui(ui, store) {
                                        connect = Some(p);
                                    }
                                }
                                Page::Snippets => {
                                    page_heading(
                                        ui,
                                        "Snippets",
                                        "Saved commands. In a terminal, Ctrl+Shift+P types one.",
                                    );
                                    if let Some(editor) = snippets_card(ui, store) {
                                        self.snippet_editor = Some(editor);
                                    }
                                }
                                Page::Settings => {
                                    page_heading(
                                        ui,
                                        "Settings",
                                        "Changes are saved and take effect right away.",
                                    );
                                    let outcome = settings_ui(ui, store, settings, updater);
                                    settings_changed = outcome.changed;
                                    if outcome.open_hosts {
                                        self.hosts = Some(HostsDialog::new());
                                    }
                                }
                            }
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
        if let Some(dialog) = self.hosts.as_mut()
            && dialog.show(ui.ctx())
        {
            self.hosts = None;
        }
        if let Some(editor) = self.snippet_editor.as_mut()
            && editor.show(ui.ctx(), store)
        {
            self.snippet_editor = None;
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

        // The menu: the connection form, snippets and settings.
        let spacing = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = 2.0;
        if nav_row(ui, "Connect", "", self.page == Page::Connect).clicked() {
            self.page = Page::Connect;
        }
        let count = store.config().snippets.len();
        let count = if count == 0 {
            String::new()
        } else {
            count.to_string()
        };
        if nav_row(ui, "Snippets", &count, self.page == Page::Snippets).clicked() {
            self.page = Page::Snippets;
        }
        if nav_row(ui, "Settings", "", self.page == Page::Settings).clicked() {
            self.page = Page::Settings;
        }
        ui.spacing_mut().item_spacing.y = spacing;
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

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
                    .on_hover_text("Import sessions from PuTTY or ~/.ssh/config")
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
                RichText::new("No saved sessions yet.\nFill in the form, name it and click Save — or import them from PuTTY or OpenSSH.")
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
                        let selected = self.page == Page::Connect
                            && self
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
            // Connection type: SSH, Telnet or Serial.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for protocol in Protocol::ALL {
                    let on = self.form.protocol == protocol;
                    let text = RichText::new(protocol.label()).color(if on {
                        theme::TEXT_STRONG
                    } else {
                        theme::TEXT_DIM
                    });
                    if ui
                        .add(egui::Button::selectable(on, text).min_size(egui::vec2(70.0, 26.0)))
                        .clicked()
                        && !on
                    {
                        self.form.set_protocol(protocol);
                        self.focus_host = true;
                    }
                }
            });
            ui.add_space(10.0);
            let protocol = self.form.protocol;
            egui::Grid::new("form")
                .num_columns(2)
                .spacing([14.0, 10.0])
                .min_col_width(FORM_LABEL_WIDTH)
                .show(ui, |ui| {
                    if protocol == Protocol::Serial {
                        self.serial_rows(ui, field_width);
                    } else {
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
                            let default_port = protocol.default_port().to_string();
                            text_field(ui, &mut self.form.port, &default_port, 56.0);
                        });
                        ui.end_row();
                    }

                    if protocol == Protocol::Ssh {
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

                        form_label(ui, "Jump host");
                        text_field(
                            ui,
                            &mut self.form.jump,
                            "optional; e.g. ann@bastion.example.com",
                            field_width,
                        )
                        .on_hover_text(
                            "Reach the server through this SSH server first, like ssh -J. \
                             Written [user@]host[:port]; without a user, the one above is used.",
                        );
                        ui.end_row();
                    }

                    form_label(ui, "After login");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.form.on_login)
                            .hint_text("optional; commands typed once connected, one per line")
                            .font(egui::TextStyle::Monospace)
                            .desired_rows(2)
                            .margin(egui::Margin::symmetric(9, 6))
                            .desired_width(field_width),
                    )
                    .on_hover_text("Typed into the session as soon as it opens, e.g. cd /var/www. Don't put passwords here: the settings file isn't encrypted.");
                    ui.end_row();
                });

            if protocol == Protocol::Ssh {
                ui.add_space(14.0);
                self.forwards_ui(ui);
            }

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

    /// The serial line and its settings, as rows of the form's grid.
    fn serial_rows(&mut self, ui: &mut egui::Ui, field_width: f32) {
        form_label(ui, "Serial line");
        let line = text_field(
            ui,
            &mut self.form.host,
            if cfg!(windows) {
                "e.g. COM3"
            } else {
                "e.g. /dev/ttyUSB0"
            },
            field_width.min(200.0),
        )
        .on_hover_text(
            "On Windows, Device Manager lists the COM ports under \"Ports (COM & LPT)\".",
        );
        if self.focus_host {
            line.request_focus();
            self.focus_host = false;
        }
        ui.end_row();

        form_label(ui, "Speed");
        ui.horizontal(|ui| {
            text_field(ui, &mut self.form.speed, "9600", 90.0)
                .on_hover_text("Baud rate; must match the device");
            egui::ComboBox::from_id_salt("serial-speeds")
                .selected_text("Common")
                .width(80.0)
                .show_ui(ui, |ui| {
                    for speed in SerialConfig::SPEEDS {
                        if ui.selectable_label(false, speed.to_string()).clicked() {
                            self.form.speed = speed.to_string();
                        }
                    }
                });
        });
        ui.end_row();

        form_label(ui, "Settings");
        ui.horizontal(|ui| {
            let serial = &mut self.form.serial;
            egui::ComboBox::from_id_salt("serial-data-bits")
                .selected_text(format!("{} data", serial.data_bits))
                .width(70.0)
                .show_ui(ui, |ui| {
                    for bits in [5u8, 6, 7, 8] {
                        ui.selectable_value(&mut serial.data_bits, bits, bits.to_string());
                    }
                })
                .response
                .on_hover_text("Data bits");
            egui::ComboBox::from_id_salt("serial-parity")
                .selected_text(serial.parity.label())
                .width(70.0)
                .show_ui(ui, |ui| {
                    for parity in Parity::ALL {
                        ui.selectable_value(&mut serial.parity, parity, parity.label());
                    }
                })
                .response
                .on_hover_text("Parity");
            egui::ComboBox::from_id_salt("serial-stop-bits")
                .selected_text(format!("{} stop", serial.stop_bits.label()))
                .width(70.0)
                .show_ui(ui, |ui| {
                    for stop in StopBits::ALL {
                        ui.selectable_value(&mut serial.stop_bits, stop, stop.label());
                    }
                })
                .response
                .on_hover_text("Stop bits");
            egui::ComboBox::from_id_salt("serial-flow")
                .selected_text(serial.flow.label())
                .width(84.0)
                .show_ui(ui, |ui| {
                    for flow in Flow::ALL {
                        ui.selectable_value(&mut serial.flow, flow, flow.label());
                    }
                })
                .response
                .on_hover_text("Flow control");
        });
        ui.end_row();
    }

    /// The "Port forwarding" part of the form: one row per forward.
    fn forwards_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            theme::caption(ui, "Port forwarding");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .add(theme::ghost_button(RichText::new("Add").size(12.5)))
                    .on_hover_text("Add a port forward")
                    .clicked()
                {
                    self.form.forwards.push(ForwardRow::default());
                }
            });
        });
        ui.add_space(4.0);
        if self.form.forwards.is_empty() {
            ui.label(
                RichText::new(
                    "None. Add one to reach a port through this server, e.g. a database or a web page that only the server can see.",
                )
                .size(12.0)
                .color(theme::TEXT_FAINT),
            );
            return;
        }

        let mut remove = None;
        for (i, row) in self.form.forwards.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt(("forward-kind", i))
                    .selected_text(row.kind.label())
                    .width(FORM_LABEL_WIDTH)
                    .show_ui(ui, |ui| {
                        for kind in Kind::ALL {
                            ui.selectable_value(&mut row.kind, kind, kind.label())
                                .on_hover_text(kind.help());
                        }
                    })
                    .response
                    .on_hover_text(row.kind.help());

                let source_hint = match row.kind {
                    Kind::Local => "8080",
                    Kind::Remote => "9000",
                    Kind::Dynamic => "1080",
                };
                let source_help = match row.kind {
                    Kind::Remote => "Port to open on the server; or address:port, e.g. *:9000 to let other machines use it",
                    _ => "Port to open on this PC; or address:port, e.g. *:8080 to let other machines use it",
                };
                text_field(ui, &mut row.source, source_hint, 92.0).on_hover_text(source_help);
                ui.label(RichText::new("→").color(theme::TEXT_FAINT));

                // Leave room for the remove button.
                let width = (ui.available_width() - 34.0).max(110.0);
                if row.kind == Kind::Dynamic {
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(width, ui.spacing().interact_size.y),
                        egui::Sense::hover(),
                    );
                    ui.painter().text(
                        rect.left_center() + egui::vec2(9.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        "SOCKS proxy: any host the server can reach",
                        egui::FontId::proportional(12.5),
                        theme::TEXT_DIM,
                    );
                } else {
                    let hint = match row.kind {
                        Kind::Remote => "host:port from this PC, e.g. localhost:3000",
                        _ => "host:port from the server, e.g. localhost:80",
                    };
                    text_field(ui, &mut row.destination, hint, width);
                }

                if ui
                    .add(theme::ghost_button(
                        RichText::new("×").size(16.0).color(theme::TEXT_DIM),
                    ))
                    .on_hover_text("Remove this forward")
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            self.form.forwards.remove(i);
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new("Forwards start with every connection. Hover over the type for help.")
                .size(11.5)
                .color(theme::TEXT_FAINT),
        );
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
    let mut address = match s.protocol {
        Protocol::Serial => format!("{} · {}", s.host, s.serial.unwrap_or_default()),
        Protocol::Telnet if s.port != 23 => format!("telnet {}:{}", s.host, s.port),
        Protocol::Telnet => format!("telnet {}", s.host),
        Protocol::Ssh if s.user.is_empty() => s.host.clone(),
        Protocol::Ssh => format!("{}@{}", s.user, s.host),
    };
    if s.protocol == Protocol::Ssh && s.port != 22 {
        address.push_str(&format!(":{}", s.port));
    }
    if let Some(jump) = &s.jump
        && s.protocol == Protocol::Ssh
    {
        address.push_str(&format!("  · via {}", jump.host));
    }
    match s.forwards.len() {
        0 => {}
        1 => address.push_str("  · 1 forward"),
        n => address.push_str(&format!("  · {n} forwards")),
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

/// What the user did on the settings page.
struct SettingsOutcome {
    changed: bool,
    open_hosts: bool,
}

fn settings_ui(
    ui: &mut egui::Ui,
    store: &ConfigStore,
    settings: &mut Settings,
    updater: &mut Updater,
) -> SettingsOutcome {
    let mut changed = false;
    let mut open_hosts = false;
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        {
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
                        .on_hover_text("In a terminal: Ctrl+= bigger, Ctrl+- smaller, Ctrl+0 reset")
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

                    form_label(ui, "Colours");
                    changed |= scheme_picker(ui, &mut settings.color_scheme);
                    ui.end_row();

                    form_label(ui, "Font");
                    changed |= font_picker(ui, &mut settings.font);
                    ui.end_row();

                    form_label(ui, "Known hosts");
                    if ui
                        .add(theme::secondary_button("Manage…"))
                        .on_hover_text("See and remove the server keys Oxterm trusts")
                        .clicked()
                    {
                        open_hosts = true;
                    }
                    ui.end_row();

                    if update::supported() {
                        form_label(ui, "Updates");
                        changed |= updater.settings_row(ui, &mut settings.check_updates);
                        ui.end_row();
                    }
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
        }
    });
    SettingsOutcome {
        changed,
        open_hosts,
    }
}

/// The colour scheme list, each with a strip of its colours.
fn scheme_picker(ui: &mut egui::Ui, current: &mut String) -> bool {
    let mut changed = false;
    let selected = palette::named(current);
    egui::ComboBox::from_id_salt("color-scheme")
        .selected_text(selected.name)
        .width(180.0)
        .show_ui(ui, |ui| {
            for scheme in palette::SCHEMES.iter() {
                ui.horizontal(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(64.0, 14.0), egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(rect, 3.0, palette::color32(scheme.background));
                    for (i, c) in scheme.ansi[1..7].iter().enumerate() {
                        let swatch = egui::Rect::from_min_size(
                            rect.min + egui::vec2(4.0 + i as f32 * 10.0, 3.0),
                            egui::vec2(8.0, 8.0),
                        );
                        painter.rect_filled(swatch, 2.0, palette::color32(*c));
                    }
                    if ui
                        .selectable_label(std::ptr::eq(scheme, selected), scheme.name)
                        .clicked()
                    {
                        *current = scheme.name.to_string();
                        changed = true;
                    }
                });
            }
        });
    changed
}

/// The terminal font list: "Automatic" and the monospace fonts installed.
fn font_picker(ui: &mut egui::Ui, current: &mut String) -> bool {
    let mut changed = false;
    let fonts = theme::available_fonts();
    let shown = if current.is_empty() {
        "Automatic".to_string()
    } else {
        current.clone()
    };
    egui::ComboBox::from_id_salt("terminal-font")
        .selected_text(shown)
        .width(180.0)
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(current.is_empty(), "Automatic")
                .clicked()
            {
                current.clear();
                changed = true;
            }
            for &font in fonts {
                if ui
                    .selectable_label(current.eq_ignore_ascii_case(font), font)
                    .clicked()
                {
                    *current = font.to_string();
                    changed = true;
                }
            }
        })
        .response
        .on_hover_text(
            "Monospace fonts installed on this PC. Automatic picks Cascadia Mono or Consolas.",
        );
    changed
}

/// The snippets page. Returns an editor to open.
fn snippets_card(ui: &mut egui::Ui, store: &mut ConfigStore) -> Option<snippets::Editor> {
    let mut open = None;
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        open = snippets::manager_ui(ui, store);
    });
    open
}

/// The title of a page in the main area, with a line under it.
fn page_heading(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(
        RichText::new(title)
            .size(20.0)
            .strong()
            .color(theme::TEXT_STRONG),
    );
    ui.label(RichText::new(subtitle).color(theme::TEXT_DIM));
    ui.add_space(14.0);
}

/// One entry of the menu at the top of the sidebar.
fn nav_row(ui: &mut egui::Ui, label: &str, hint: &str, selected: bool) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 32.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter_at(rect);
    if selected {
        painter.rect_filled(rect, theme::RADIUS, theme::ACCENT_SOFT);
        let bar = egui::Rect::from_min_size(
            rect.min + egui::vec2(0.0, 8.0),
            egui::vec2(3.0, rect.height() - 16.0),
        );
        painter.rect_filled(bar, 2.0, theme::ACCENT);
    } else if response.hovered() {
        painter.rect_filled(rect, theme::RADIUS, theme::RAISED);
    }
    painter.text(
        rect.left_center() + egui::vec2(14.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.5),
        if selected {
            theme::TEXT_STRONG
        } else {
            theme::TEXT
        },
    );
    if !hint.is_empty() {
        painter.text(
            rect.right_center() - egui::vec2(10.0, 0.0),
            egui::Align2::RIGHT_CENTER,
            hint,
            egui::FontId::proportional(11.5),
            theme::TEXT_FAINT,
        );
    }
    response
}

impl From<&SavedSession> for ConnectParams {
    fn from(s: &SavedSession) -> Self {
        let serial = s.protocol == Protocol::Serial;
        Self {
            protocol: s.protocol,
            host: s.host.clone(),
            port: s.port,
            user: s.user.clone(),
            identity: s.identity.clone(),
            jump: if s.protocol == Protocol::Ssh {
                s.jump.clone()
            } else {
                None
            },
            forwards: s.forwards.clone(),
            serial: if serial {
                Some(s.serial.unwrap_or_default())
            } else {
                None
            },
            on_login: s.on_login.clone(),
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
    fn jump_host_in_the_form() {
        let mut f = form("db.internal", "", "ann", "");
        f.jump = " ops@bastion:2222 ".into();
        assert_eq!(
            f.command().unwrap(),
            "ssh -J ops@bastion:2222 ann@db.internal"
        );
        let p = f.params().unwrap();
        assert_eq!(p.jump.unwrap().to_string(), "ops@bastion:2222");

        f.jump = "a,b".into();
        assert_eq!(f.params().unwrap_err(), "Only one jump host is supported.");

        // Not used by other protocols.
        f.set_protocol(Protocol::Telnet);
        assert!(f.params().unwrap().jump.is_none());
    }

    #[test]
    fn telnet_in_the_form() {
        let mut f = form("switch.lan", "", "ann", "/keys/id");
        f.set_protocol(Protocol::Telnet);
        assert_eq!(f.command().unwrap(), "telnet switch.lan");
        f.port = "2323".into();
        assert_eq!(f.command().unwrap(), "telnet switch.lan 2323");

        let p = f.params().unwrap();
        assert_eq!(p.protocol, Protocol::Telnet);
        assert_eq!(p.port, 2323);
        // Telnet logs in on the server's own prompt: no user or key.
        assert_eq!(p.user, "");
        assert_eq!(p.identity, None);
        assert!(p.serial.is_none());

        // A port left at SSH's default follows the protocol.
        let mut f = form("h", "22", "", "");
        f.set_protocol(Protocol::Telnet);
        assert_eq!(f.params().unwrap().port, 23);
    }

    #[test]
    fn serial_in_the_form() {
        let mut f = form("", "", "", "");
        f.set_protocol(Protocol::Serial);
        assert_eq!(f.params().unwrap_err(), "Enter the serial line, e.g. COM3.");

        f.host = "COM4".into();
        f.speed = "115200".into();
        f.serial.parity = Parity::Even;
        f.serial.stop_bits = StopBits::Two;
        f.serial.flow = Flow::None;
        assert_eq!(
            f.command().unwrap(),
            "plink -serial COM4 -sercfg 115200,8,e,2,N"
        );
        let p = f.params().unwrap();
        assert_eq!(p.protocol, Protocol::Serial);
        assert_eq!(p.host, "COM4");
        assert_eq!(p.serial.unwrap().to_string(), "115200 8E2");

        f.speed = "fast".into();
        assert_eq!(
            f.params().unwrap_err(),
            "'fast' is not a valid serial speed."
        );
    }

    #[test]
    fn forwards_in_the_form() {
        let mut f = form("h", "", "ann", "");
        f.forwards = vec![
            ForwardRow {
                kind: Kind::Local,
                source: "8080".into(),
                destination: "localhost:80".into(),
            },
            // Left empty: ignored.
            ForwardRow::default(),
            ForwardRow {
                kind: Kind::Dynamic,
                source: "1080".into(),
                // Kept from before the type was changed: ignored.
                destination: "old:1".into(),
            },
        ];
        assert_eq!(
            f.command().unwrap(),
            "ssh -L 8080:localhost:80 -D 1080 ann@h"
        );
        let saved: Vec<String> = f
            .params()
            .unwrap()
            .forwards
            .iter()
            .map(|x| x.to_string())
            .collect();
        assert_eq!(saved, ["L 8080:localhost:80", "D 1080"]);

        f.forwards[1] = ForwardRow {
            kind: Kind::Remote,
            source: "9000".into(),
            destination: "nowhere".into(),
        };
        let error = f.params().unwrap_err();
        assert!(error.starts_with("Port forward 2:"), "{error}");
    }

    #[test]
    fn quoting_keeps_odd_words_intact() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote("say \"hi\""), "\"say \\\"hi\\\"\"");
    }
}
