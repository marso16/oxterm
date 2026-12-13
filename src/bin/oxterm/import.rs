//! The "Import from PuTTY" dialog: find PuTTY sessions (registry on Windows,
//! or a `.reg` file), let the user pick which to import, and save them.

use std::path::PathBuf;

use eframe::egui::{self, Align2, RichText};
use oxterm::config::ConfigStore;
use oxterm::putty::{self, PuttySession};

use crate::theme::{self, AMBER as WARN, RED as ERROR};

struct Row {
    session: PuttySession,
    selected: bool,
    /// Why it can't be imported (non-SSH, no host).
    problem: Option<String>,
    notes: Vec<String>,
}

pub struct ImportDialog {
    /// Where the listed sessions came from, for the heading.
    source: Option<String>,
    rows: Vec<Row>,
    reg_path: String,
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
            source: None,
            rows: Vec::new(),
            reg_path: String::new(),
            folder: "PuTTY".into(),
            error: None,
        };
        // On Windows, look in this PC's PuTTY right away.
        if cfg!(windows) {
            dialog.load_registry(store);
        }
        dialog
    }

    fn load_registry(&mut self, store: &ConfigStore) {
        match putty::read_registry() {
            Ok(sessions) => self.set_sessions("PuTTY on this PC".into(), sessions, store),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn load_reg_file(&mut self, store: &ConfigStore) {
        let path = PathBuf::from(self.reg_path.trim().trim_matches('"'));
        let result = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| putty::parse_reg_file(&bytes));
        match result {
            Ok(sessions) => self.set_sessions(path.display().to_string(), sessions, store),
            Err(e) => self.error = Some(format!("{}: {e:#}", path.display())),
        }
    }

    fn set_sessions(&mut self, source: String, sessions: Vec<PuttySession>, store: &ConfigStore) {
        self.error = None;
        self.source = Some(source);
        self.rows = sessions
            .into_iter()
            .map(|session| {
                let problem = session.problem();
                let mut notes = Vec::new();
                // Already imported once: off by default so re-importing
                // doesn't create duplicates.
                let exists = store.config().find(&session.name).is_some();
                if exists {
                    notes.push("already saved in Oxterm; would be added as a copy".into());
                }
                if session.user.is_empty() && problem.is_none() {
                    notes.push("no user name: asked when connecting".into());
                }
                if let Some(key) = &session.key_file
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
        let chosen: Vec<&PuttySession> = self
            .rows
            .iter()
            .filter(|r| r.selected && r.problem.is_none())
            .map(|r| &r.session)
            .collect();
        let count = chosen.len();
        let result = store.update(|config| {
            let mut taken = Vec::new();
            for s in chosen {
                let saved = s.to_saved(&folder, config, &taken);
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
        egui::Window::new("Import from PuTTY")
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
        // Sources.
        if cfg!(windows)
            && ui
                .add(theme::secondary_button("Scan PuTTY on this PC"))
                .clicked()
        {
            self.load_registry(store);
        }
        ui.horizontal(|ui| {
            ui.label(".reg file");
            ui.add(
                egui::TextEdit::singleline(&mut self.reg_path)
                    .hint_text("exported with regedit")
                    .margin(egui::Margin::symmetric(9, 6))
                    .desired_width(300.0),
            );
            if ui.add(theme::secondary_button("Browse…")).clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Registry export", &["reg"])
                    .pick_file()
            {
                self.reg_path = path.display().to_string();
                self.load_reg_file(store);
            }
            if ui.add(theme::secondary_button("Load")).clicked() {
                self.load_reg_file(store);
            }
        });
        ui.label(
            RichText::new(format!(
                r"To move sessions from another PC: in regedit there, export HKEY_CURRENT_USER\{}",
                putty::SESSIONS_KEY
            ))
            .size(11.5)
            .color(theme::TEXT_FAINT),
        );
        if let Some(e) = &self.error {
            ui.colored_label(ERROR, e);
        }
        ui.separator();

        let Some(source) = &self.source else {
            ui.label("Choose where to import from.");
            return ImportOutcome::Open;
        };
        if self.rows.is_empty() {
            ui.label(format!("No saved PuTTY sessions found in {source}."));
            return ImportOutcome::Open;
        }
        ui.label(RichText::new(format!("Sessions in {source}")).strong());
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
                for row in &mut self.rows {
                    let s = &row.session;
                    let target = match s.user.as_str() {
                        "" => format!("{}:{}", s.host, s.port),
                        user => format!("{user}@{}:{}", s.host, s.port),
                    };
                    ui.add_enabled_ui(row.problem.is_none(), |ui| {
                        ui.checkbox(&mut row.selected, RichText::new(&s.name).strong());
                    });
                    ui.indent(("row", &s.name), |ui| {
                        ui.label(RichText::new(target).monospace().color(theme::TEXT_DIM));
                        if let Some(key) = &s.key_file {
                            ui.weak(format!("key: {}", key.display()));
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
        let count = self.rows.iter().filter(|r| r.selected).count();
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
}
