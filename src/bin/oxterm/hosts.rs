//! The known hosts dialog: the server keys Oxterm trusts, from
//! `~/.ssh/known_hosts`, with a way to remove them, e.g. after a server was
//! reinstalled and Oxterm refuses its new key.

use std::path::PathBuf;

use eframe::egui::{self, Key, RichText};
use oxterm::known_hosts::{self, Entry};

use crate::theme;

pub struct HostsDialog {
    path: Option<PathBuf>,
    entries: Vec<Entry>,
    filter: String,
    /// Asking before removing this one.
    confirm: Option<Entry>,
    message: Option<(bool, String)>,
}

impl Default for HostsDialog {
    fn default() -> Self {
        Self::new()
    }
}

impl HostsDialog {
    pub fn new() -> Self {
        let mut dialog = Self {
            path: known_hosts::default_path(),
            entries: Vec::new(),
            filter: String::new(),
            confirm: None,
            message: None,
        };
        dialog.reload();
        dialog
    }

    fn reload(&mut self) {
        let Some(path) = &self.path else {
            self.message = Some((true, "No home folder found.".into()));
            return;
        };
        match known_hosts::load(path) {
            Ok(entries) => self.entries = entries,
            Err(e) => self.message = Some((true, format!("{e:#}"))),
        }
    }

    /// Show the dialog. Returns `true` when it's closed.
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        if self.confirm.is_some() {
            self.show_confirm(ctx, escape);
            return false;
        }
        let mut close = escape;
        let mut remove = None;
        theme::modal(ctx, "known-hosts", "Known hosts", theme::ACCENT, |ui| {
            ui.set_min_width(560.0);
            ui.label(
                RichText::new(
                    "Servers whose keys Oxterm trusts. Remove one only if you know its key changed \
                     legitimately; Oxterm then asks again on the next connection.",
                )
                .color(theme::TEXT_DIM),
            );
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("Search by host, key type or fingerprint…")
                    .margin(egui::Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(8.0);

            let shown: Vec<&Entry> = self
                .entries
                .iter()
                .filter(|e| e.matches(&self.filter))
                .collect();
            if self.entries.is_empty() {
                ui.label(RichText::new("No known hosts yet.").color(theme::TEXT_FAINT));
            } else if shown.is_empty() {
                ui.label(RichText::new("No matches.").color(theme::TEXT_FAINT));
            }
            egui::ScrollArea::vertical()
                .max_height(340.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for entry in shown {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                let mut heading = entry.hosts.clone();
                                if let Some(marker) = &entry.marker {
                                    heading = format!("{marker} {heading}");
                                }
                                ui.label(RichText::new(heading).color(theme::TEXT_STRONG));
                                let detail = if entry.fingerprint.is_empty() {
                                    entry.key_type.clone()
                                } else {
                                    format!("{}  {}", entry.key_type, entry.fingerprint)
                                };
                                ui.label(
                                    RichText::new(detail)
                                        .monospace()
                                        .size(11.0)
                                        .color(theme::TEXT_DIM),
                                );
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(theme::ghost_button(
                                            RichText::new("Remove").color(theme::RED),
                                        ))
                                        .clicked()
                                    {
                                        remove = Some(entry.clone());
                                    }
                                },
                            );
                        });
                        ui.separator();
                    }
                });

            if let Some((is_error, text)) = &self.message {
                ui.add_space(6.0);
                theme::notice(ui, *is_error, text);
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add(theme::secondary_button("Close")).clicked() {
                    close = true;
                }
                if let Some(path) = &self.path {
                    ui.label(
                        RichText::new(path.display().to_string())
                            .size(11.5)
                            .color(theme::TEXT_FAINT),
                    );
                }
            });
        });
        if remove.is_some() {
            self.confirm = remove;
            return false;
        }
        close
    }

    fn show_confirm(&mut self, ctx: &egui::Context, escape: bool) {
        let Some(entry) = self.confirm.clone() else {
            return;
        };
        let enter = ctx.input(|i| i.key_pressed(Key::Enter));
        let mut answer = None;
        theme::modal(
            ctx,
            "known-hosts-confirm",
            "Remove host key",
            theme::AMBER,
            |ui| {
                ui.label(format!(
                "Stop trusting the {} key of {}? The next connection will ask whether to trust the key the server offers.",
                entry.key_type, entry.hosts
            ));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::danger_button("Remove")).clicked() || enter {
                        answer = Some(true);
                    }
                    if ui.add(theme::secondary_button("Cancel")).clicked() || escape {
                        answer = Some(false);
                    }
                });
            },
        );
        match answer {
            Some(true) => {
                self.confirm = None;
                if let Some(path) = &self.path {
                    self.message = Some(
                        match known_hosts::remove(path, std::slice::from_ref(&entry)) {
                            Ok(_) => (false, format!("Removed the key of {}.", entry.hosts)),
                            Err(e) => (true, format!("{e:#}")),
                        },
                    );
                }
                self.reload();
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }
}
