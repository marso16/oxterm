//! The "Import sessions" dialog: find sessions in PuTTY (registry on
//! Windows, or a `.reg` file) or in OpenSSH's `~/.ssh/config`, let the user
//! pick which to import, and save them.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Align2, RichText};
use oxterm::config::{Config, ConfigStore, Protocol, SavedSession};
use oxterm::putty::{self, PuttySession};
use oxterm::ssh_config::{self, ConfigHost};

use crate::theme::{self, AMBER as WARN, RED as ERROR};

/// Where sessions are imported from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Putty,
    OpenSsh,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::Putty => "PuTTY",
            Source::OpenSsh => "OpenSSH config",
        }
    }

    /// The folder imported sessions go into by default.
    fn folder(self) -> &'static str {
        match self {
            Source::Putty => "PuTTY",
            Source::OpenSsh => "OpenSSH",
        }
    }
}

struct Row {
    /// Ready to save; the name may still change to avoid a clash.
    session: SavedSession,
    selected: bool,
    /// Why it can't be imported (a protocol Oxterm doesn't have, no host).
    problem: Option<String>,
    notes: Vec<String>,
}

pub struct ImportDialog {
    source: Source,
    /// Where the listed sessions came from, for the heading.
    origin: Option<String>,
    rows: Vec<Row>,
    /// The `.reg` file or OpenSSH config file typed or picked.
    path: String,
    folder: String,
    error: Option<String>,
}

pub enum ImportOutcome {
    /// Still open.
    Open,
    /// Closed without importing.
    Cancelled,
    /// Imported; the message says how many.
    Imported(String),
}

impl ImportDialog {
    pub fn new(store: &ConfigStore) -> Self {
        let mut dialog = Self {
            source: Source::Putty,
            origin: None,
            rows: Vec::new(),
            path: String::new(),
            folder: Source::Putty.folder().into(),
            error: None,
        };
        dialog.scan(store);
        dialog
    }

    fn switch(&mut self, source: Source, store: &ConfigStore) {
        if self.source == source {
            return;
        }
        // Keep a folder the user typed; follow the source otherwise.
        if self.folder == self.source.folder() {
            self.folder = source.folder().into();
        }
        self.source = source;
        self.origin = None;
        self.rows.clear();
        self.path.clear();
        self.error = None;
        self.scan(store);
    }

    /// Look in the usual place: PuTTY's registry on Windows, `~/.ssh/config`.
    fn scan(&mut self, store: &ConfigStore) {
        match self.source {
            Source::Putty if cfg!(windows) => match putty::read_registry() {
                Ok(sessions) => self.set_putty("PuTTY on this PC".into(), sessions, store),
                Err(e) => self.error = Some(format!("{e:#}")),
            },
            Source::Putty => {}
            Source::OpenSsh => {
                if let Some(path) = ssh_config::default_path()
                    && path.is_file()
                {
                    self.load_openssh(&path, store);
                }
            }
        }
    }

    fn load_file(&mut self, store: &ConfigStore) {
        let path = PathBuf::from(self.path.trim().trim_matches('"'));
        match self.source {
            Source::Putty => {
                let result = std::fs::read(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| putty::parse_reg_file(&bytes));
                match result {
                    Ok(sessions) => self.set_putty(path.display().to_string(), sessions, store),
                    Err(e) => self.error = Some(format!("{}: {e:#}", path.display())),
                }
            }
            Source::OpenSsh => self.load_openssh(&path, store),
        }
    }

    fn load_openssh(&mut self, path: &Path, store: &ConfigStore) {
        match ssh_config::load(path) {
            Ok(hosts) => self.set_openssh(path.display().to_string(), hosts, store),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn set_putty(&mut self, origin: String, sessions: Vec<PuttySession>, store: &ConfigStore) {
        let empty = Config::default();
        let rows = sessions
            .into_iter()
            .map(|s| (s.to_saved("", &empty, &[]), s.problem(), Vec::new()))
            .collect();
        self.set_rows(origin, rows, store);
    }

    fn set_openssh(&mut self, origin: String, hosts: Vec<ConfigHost>, store: &ConfigStore) {
        let rows = hosts
            .into_iter()
            .map(|h| (h.session, None, h.notes))
            .collect();
        self.set_rows(origin, rows, store);
    }

    fn set_rows(
        &mut self,
        origin: String,
        rows: Vec<(SavedSession, Option<String>, Vec<String>)>,
        store: &ConfigStore,
    ) {
        self.error = None;
        self.origin = Some(origin);
        self.rows = rows
            .into_iter()
            .map(|(session, problem, mut notes)| {
                // Already imported once: off by default so re-importing
                // doesn't create duplicates.
                let exists = store.config().find(&session.name).is_some();
                if exists {
                    notes.insert(
                        0,
                        "already saved in Oxterm; would be added as a copy".into(),
                    );
                }
                let ssh = session.protocol == Protocol::Ssh;
                if ssh && session.user.is_empty() && problem.is_none() {
                    notes.push("no user name: asked when connecting".into());
                }
                if let Some(key) = &session.identity
                    && !key.is_file()
                {
                    notes.push(format!("key file not found: {}", key.display()));
                }
                Row {
                    selected: problem.is_none() && !exists,
                    session,
                    problem,
                    notes,
                }
            })
            .collect();
    }

    fn import(&mut self, store: &mut ConfigStore) -> ImportOutcome {
        let folder = self.folder.trim().trim_matches('/').to_string();
        let chosen: Vec<&SavedSession> = self
            .rows
            .iter()
            .filter(|r| r.selected && r.problem.is_none())
            .map(|r| &r.session)
            .collect();
        let count = chosen.len();
        let result = store.update(|config| {
            let mut taken: Vec<String> = Vec::new();
            for s in chosen {
                let mut saved = s.clone();
                saved.folder = folder.clone();
                saved.name = free_name(config, &s.name, &taken);
                taken.push(saved.name.clone());
                config.upsert(None, saved)?;
            }
            Ok(())
        });
        match result {
            Ok(()) => {
                let place = if folder.is_empty() {
                    String::new()
                } else {
                    format!(" into folder '{folder}'")
                };
                let plural = if count == 1 { "" } else { "s" };
                ImportOutcome::Imported(format!("Imported {count} session{plural}{place}."))
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                ImportOutcome::Open
            }
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, store: &mut ConfigStore) -> ImportOutcome {
        let mut outcome = ImportOutcome::Open;
        let mut open = true;
        egui::Window::new("Import sessions")
            .open(&mut open)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(true)
            .default_width(620.0)
            .show(ctx, |ui| {
                outcome = self.contents(ui, store);
            });
        if !open {
            return ImportOutcome::Cancelled;
        }
        outcome
    }

    fn contents(&mut self, ui: &mut egui::Ui, store: &mut ConfigStore) -> ImportOutcome {
        // Which program to import from.
        ui.horizontal(|ui| {
            ui.label("From");
            for source in [Source::Putty, Source::OpenSsh] {
                if ui
                    .add(egui::Button::selectable(
                        self.source == source,
                        source.label(),
                    ))
                    .clicked()
                {
                    self.switch(source, store);
                }
            }
        });
        ui.add_space(4.0);
        match self.source {
            Source::Putty => self.putty_source(ui, store),
            Source::OpenSsh => self.openssh_source(ui, store),
        }
        if let Some(e) = &self.error {
            ui.colored_label(ERROR, e);
        }
        ui.separator();

        let Some(origin) = &self.origin else {
            ui.label("Choose where to import from.");
            return ImportOutcome::Open;
        };
        if self.rows.is_empty() {
            ui.label(format!("No sessions found in {origin}."));
            return ImportOutcome::Open;
        }
        ui.label(RichText::new(format!("Sessions in {origin}")).strong());
        ui.horizontal(|ui| {
            if ui.small_button("Select all").clicked() {
                self.rows
                    .iter_mut()
                    .for_each(|r| r.selected = r.problem.is_none());
            }
            if ui.small_button("Select none").clicked() {
                self.rows.iter_mut().for_each(|r| r.selected = false);
            }
        });

        egui::ScrollArea::vertical()
            .max_height(300.0)
            .show(ui, |ui| {
                for (i, row) in self.rows.iter_mut().enumerate() {
                    let s = &row.session;
                    ui.add_enabled_ui(row.problem.is_none(), |ui| {
                        ui.checkbox(&mut row.selected, RichText::new(&s.name).strong());
                    });
                    ui.indent(("row", i), |ui| {
                        ui.label(RichText::new(target(s)).monospace().color(theme::TEXT_DIM));
                        if let Some(key) = &s.identity {
                            ui.weak(format!("key: {}", key.display()));
                        }
                        if let Some(jump) = &s.jump {
                            ui.weak(format!("through jump host {jump}"));
                        }
                        if !s.forwards.is_empty() {
                            let list: Vec<String> =
                                s.forwards.iter().map(|f| f.to_string()).collect();
                            ui.weak(format!("forwards: {}", list.join(", ")));
                        }
                        if let Some(p) = &row.problem {
                            ui.colored_label(ERROR, format!("can't import: {p}"));
                        }
                        for n in &row.notes {
                            ui.colored_label(WARN, n);
                        }
                    });
                }
            });

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Save into folder");
            ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(160.0));
        });
        let count = self
            .rows
            .iter()
            .filter(|r| r.selected && r.problem.is_none())
            .count();
        let plural = if count == 1 { "" } else { "s" };
        let mut outcome = ImportOutcome::Open;
        ui.horizontal(|ui| {
            let import = ui.add_enabled(
                count > 0,
                theme::primary_button(&format!("Import {count} session{plural}")),
            );
            if import.clicked() {
                outcome = self.import(store);
            }
            if ui.add(theme::secondary_button("Cancel")).clicked() {
                outcome = ImportOutcome::Cancelled;
            }
        });
        outcome
    }

    fn putty_source(&mut self, ui: &mut egui::Ui, store: &ConfigStore) {
        if cfg!(windows)
            && ui
                .add(theme::secondary_button("Scan PuTTY on this PC"))
                .clicked()
        {
            self.scan(store);
        }
        self.file_row(ui, store, ".reg file", "exported with regedit", &["reg"]);
        ui.label(
            RichText::new(format!(
                r"To move sessions from another PC: in regedit there, export HKEY_CURRENT_USER\{}",
                putty::SESSIONS_KEY
            ))
            .size(11.5)
            .color(theme::TEXT_FAINT),
        );
    }

    fn openssh_source(&mut self, ui: &mut egui::Ui, store: &ConfigStore) {
        if let Some(path) = ssh_config::default_path() {
            let found = path.is_file();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(found, theme::secondary_button("Read ~/.ssh/config"))
                    .clicked()
                {
                    self.load_openssh(&path, store);
                }
                if !found {
                    ui.weak(format!("{} doesn't exist", path.display()));
                }
            });
        }
        self.file_row(ui, store, "Config file", "another OpenSSH config file", &[]);
        ui.label(
            RichText::new(
                "Each Host without wildcards becomes a session. Passwords are never imported.",
            )
            .size(11.5)
            .color(theme::TEXT_FAINT),
        );
    }

    /// A path field with Browse… and Load, for the current source.
    fn file_row(
        &mut self,
        ui: &mut egui::Ui,
        store: &ConfigStore,
        label: &str,
        hint: &str,
        extensions: &[&str],
    ) {
        ui.horizontal(|ui| {
            ui.label(label);
            ui.add(
                egui::TextEdit::singleline(&mut self.path)
                    .hint_text(hint)
                    .margin(egui::Margin::symmetric(9, 6))
                    .desired_width(300.0),
            );
            if ui.add(theme::secondary_button("Browse…")).clicked() {
                let mut dialog = rfd::FileDialog::new();
                if !extensions.is_empty() {
                    dialog = dialog.add_filter(label, extensions);
                }
                if let Some(path) = dialog.add_filter("All files", &["*"]).pick_file() {
                    self.path = path.display().to_string();
                    self.load_file(store);
                }
            }
            if ui.add(theme::secondary_button("Load")).clicked() {
                self.load_file(store);
            }
        });
    }
}

/// Where a session connects to, for the list.
fn target(s: &SavedSession) -> String {
    match s.protocol {
        Protocol::Serial => format!("{} · {}", s.host, s.serial.unwrap_or_default()),
        _ if s.user.is_empty() => format!("{}:{}", s.host, s.port),
        _ => format!("{}@{}:{}", s.user, s.host, s.port),
    }
}

/// `name`, or `name (2)`, `name (3)`… if it's already saved or `taken`.
fn free_name(config: &Config, name: &str, taken: &[String]) -> String {
    let free =
        |n: &str| config.find(n).is_none() && !taken.iter().any(|t| t.eq_ignore_ascii_case(n));
    let mut candidate = name.to_string();
    let mut n = 2;
    while !free(&candidate) {
        candidate = format!("{name} ({n})");
        n += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_never_clash() {
        let mut config = Config::default();
        let mut s = putty::PuttySession {
            name: "Web".into(),
            host: "h".into(),
            port: 22,
            user: String::new(),
            protocol: "ssh".into(),
            key_file: None,
            forwards: Vec::new(),
            serial: None,
            jump: None,
        }
        .to_saved("", &config, &[]);
        assert_eq!(free_name(&config, "Web", &[]), "Web");
        s.name = free_name(&config, "Web", &[]);
        config.upsert(None, s).unwrap();
        assert_eq!(free_name(&config, "web", &[]), "web (2)");
        assert_eq!(free_name(&config, "Web", &["WEB (2)".into()]), "Web (3)");
    }
}
