//! Snippets: saved commands sent to a terminal as if typed.
//!
//! - In a terminal, Ctrl+Shift+P (or "Snippets" in the tab strip) opens a
//!   searchable list; Enter or a click sends the chosen one.
//! - In the session manager's settings they are added, changed and removed.

use eframe::egui::{self, Key, RichText};
use oxterm::config::{ConfigStore, Snippet};

use crate::theme;

/// What happened in the snippet list this frame.
pub enum Picked {
    Open,
    Closed,
    Send(Vec<u8>),
}

/// The searchable list shown over a terminal.
#[derive(Default)]
pub struct Picker {
    filter: String,
    selected: usize,
}

impl Picker {
    pub fn show(&mut self, ctx: &egui::Context, snippets: &[Snippet]) -> Picked {
        let needle = self.filter.trim().to_lowercase();
        let matches: Vec<&Snippet> = snippets
            .iter()
            .filter(|s| {
                needle.is_empty()
                    || s.name.to_lowercase().contains(&needle)
                    || s.command.to_lowercase().contains(&needle)
            })
            .collect();
        let (up, down, enter, escape) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Escape),
            )
        });
        if down {
            self.selected = (self.selected + 1).min(matches.len().saturating_sub(1));
        }
        if up {
            self.selected = self.selected.saturating_sub(1);
        }
        self.selected = self.selected.min(matches.len().saturating_sub(1));

        let mut outcome = Picked::Open;
        theme::modal(ctx, "snippets", "Snippets", theme::ACCENT, |ui| {
            ui.set_min_width(420.0);
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.filter)
                    .hint_text("Search snippets…")
                    .margin(egui::Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
            search.request_focus();
            ui.add_space(8.0);
            if snippets.is_empty() {
                ui.label(
                    RichText::new(
                        "No snippets yet. Add them in the session manager, under Settings → Snippets.",
                    )
                    .color(theme::TEXT_DIM),
                );
            } else if matches.is_empty() {
                ui.label(RichText::new("No matches.").color(theme::TEXT_DIM));
            }
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (i, snippet) in matches.iter().enumerate() {
                        let row = snippet_row(ui, snippet, i == self.selected);
                        if row.clicked() {
                            outcome = Picked::Send(snippet.bytes());
                        }
                        if row.hovered() {
                            self.selected = i;
                        }
                    }
                });
            ui.add_space(8.0);
            ui.label(
                RichText::new("↑↓ choose   ·   Enter send   ·   Esc close")
                    .size(11.5)
                    .color(theme::TEXT_FAINT),
            );
        });
        if enter && let Some(snippet) = matches.get(self.selected) {
            outcome = Picked::Send(snippet.bytes());
        }
        if escape {
            outcome = Picked::Closed;
        }
        outcome
    }
}

/// A snippet in a list: its name, and its command in monospace below.
fn snippet_row(ui: &mut egui::Ui, snippet: &Snippet, selected: bool) -> egui::Response {
    let size = egui::vec2(ui.available_width(), 40.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter_at(rect);
    if selected {
        painter.rect_filled(rect, theme::RADIUS, theme::ACCENT_SOFT);
    }
    painter.text(
        rect.min + egui::vec2(10.0, 5.0),
        egui::Align2::LEFT_TOP,
        &snippet.name,
        egui::FontId::proportional(13.5),
        theme::TEXT_STRONG,
    );
    painter.text(
        rect.min + egui::vec2(10.0, 22.0),
        egui::Align2::LEFT_TOP,
        one_line(&snippet.command),
        egui::FontId::monospace(11.5),
        theme::TEXT_DIM,
    );
    response
}

/// A multi-line command shown on one line: `cd /srv; ls`.
fn one_line(command: &str) -> String {
    let joined = command.lines().collect::<Vec<_>>().join("; ");
    if joined.chars().count() > 70 {
        let mut short: String = joined.chars().take(69).collect();
        short.push('…');
        short
    } else {
        joined
    }
}

/// Adding or changing a snippet.
pub struct Editor {
    /// The snippet being changed; `None` for a new one.
    original: Option<Snippet>,
    name: String,
    command: String,
    enter: bool,
    error: Option<String>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub fn new() -> Self {
        Self {
            original: None,
            name: String::new(),
            command: String::new(),
            enter: true,
            error: None,
        }
    }

    pub fn edit(snippet: &Snippet) -> Self {
        Self {
            original: Some(snippet.clone()),
            name: snippet.name.clone(),
            command: snippet.command.clone(),
            enter: snippet.enter,
            error: None,
        }
    }

    /// Show the dialog. Returns `true` once it's closed (saved or not).
    pub fn show(&mut self, ctx: &egui::Context, store: &mut ConfigStore) -> bool {
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        let title = if self.original.is_some() {
            "Edit snippet"
        } else {
            "New snippet"
        };
        let mut save = false;
        let mut cancel = escape;
        theme::modal(ctx, "snippet-editor", title, theme::ACCENT, |ui| {
            ui.set_min_width(420.0);
            ui.label(RichText::new("Name").color(theme::TEXT_DIM));
            ui.add(
                egui::TextEdit::singleline(&mut self.name)
                    .hint_text("e.g. Disk space")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(6.0);
            ui.label(RichText::new("Command").color(theme::TEXT_DIM));
            ui.add(
                egui::TextEdit::multiline(&mut self.command)
                    .hint_text("e.g. df -h\nSeveral lines are sent one after the other.")
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            ui.checkbox(&mut self.enter, "Press Enter after the command");
            ui.label(
                RichText::new("Snippets are stored in the settings file as plain text: don't put passwords in them.")
                    .size(11.5)
                    .color(theme::TEXT_FAINT),
            );
            if let Some(e) = &self.error {
                ui.add_space(6.0);
                theme::notice(ui, true, e);
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                save = ui.add(theme::primary_button("Save")).clicked();
                cancel |= ui.add(theme::secondary_button("Cancel")).clicked();
            });
        });
        if cancel {
            return true;
        }
        if !save {
            return false;
        }
        let snippet = Snippet {
            name: self.name.trim().to_string(),
            command: self.command.trim_end().to_string(),
            enter: self.enter,
        };
        if snippet.name.is_empty() {
            self.error = Some("Enter a name.".into());
            return false;
        }
        if snippet.command.trim().is_empty() {
            self.error = Some("Enter the command.".into());
            return false;
        }
        let original = self.original.clone();
        let result = store.update(|c| {
            let existing = original
                .as_ref()
                .and_then(|o| c.snippets.iter_mut().find(|s| *s == o));
            match existing {
                Some(slot) => *slot = snippet,
                None => c.snippets.push(snippet),
            }
            Ok(())
        });
        match result {
            Ok(()) => true,
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                false
            }
        }
    }
}

/// The list in the session manager's settings, with Add / Edit / Delete.
/// Returns an editor to open, if the user asked for one.
pub fn manager_ui(ui: &mut egui::Ui, store: &mut ConfigStore) -> Option<Editor> {
    let mut open = None;
    let mut remove = None;
    let snippets = store.config().snippets.clone();
    if snippets.is_empty() {
        ui.label(
            RichText::new("Saved commands you can send to a terminal with Ctrl+Shift+P.")
                .size(12.0)
                .color(theme::TEXT_FAINT),
        );
    }
    for snippet in &snippets {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(&snippet.name).color(theme::TEXT));
                ui.label(
                    RichText::new(one_line(&snippet.command))
                        .monospace()
                        .size(11.5)
                        .color(theme::TEXT_DIM),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(theme::ghost_button(
                        RichText::new("Delete").color(theme::RED),
                    ))
                    .clicked()
                {
                    remove = Some(snippet.clone());
                }
                if ui.add(theme::ghost_button("Edit")).clicked() {
                    open = Some(Editor::edit(snippet));
                }
            });
        });
    }
    ui.add_space(4.0);
    if ui.add(theme::secondary_button("Add snippet")).clicked() {
        open = Some(Editor::new());
    }
    if let Some(gone) = remove {
        let _ = store.update(|c| {
            if let Some(i) = c.snippets.iter().position(|s| *s == gone) {
                c.snippets.remove(i);
            }
            Ok(())
        });
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_commands_fit_on_one_line() {
        assert_eq!(one_line("cd /srv\nls"), "cd /srv; ls");
        let long = "x".repeat(100);
        assert_eq!(one_line(&long).chars().count(), 70);
    }
}
