//! The application: a row of tabs, each holding either the session manager
//! or a terminal with its login dialogs and status bar.
//!
//! Sessions in background tabs keep running. Their tabs show a dot when new
//! output arrives and a "!" when a dialog (passphrase, host key, ...) waits.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Key, RichText, ViewportCommand};
use oxterm::config::{ConfigStore, Settings};

use crate::files::FilesPanel;
use crate::launcher::Launcher;
use crate::session::{
    CloseReason, ConnectParams, FromServer, PromptKind, PromptRequest, Session, ToServer,
};
use crate::snippets::{Picked, Picker};
use crate::terminal::{Action, TerminalView};
use crate::theme;
use crate::update::{self, Updater};
use oxterm::config::Protocol;

const APP_NAME: &str = "Oxterm";
/// Settings are saved this long after the last change (zoom, resize, ...),
/// so dragging a slider or a window edge doesn't rewrite the file constantly.
const SAVE_DELAY: Duration = Duration::from_secs(1);
/// Longer tab labels are shortened with "…".
const MAX_TAB_LABEL: usize = 24;

pub struct OxtermApp {
    rt: tokio::runtime::Handle,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_id: u64,
    store: ConfigStore,
    /// Live settings; written to the store after `SAVE_DELAY`.
    settings: Settings,
    settings_changed_at: Option<Instant>,
    /// Last title sent to the window, to avoid re-sending it every frame.
    shown_title: String,
    /// Tab shortcuts taken out of the input before egui saw them.
    shortcuts: Vec<Shortcut>,
    /// A "really close?" question being shown.
    confirm: Option<Confirm>,
    /// Set once the user agreed to close the window with live sessions.
    closing: bool,
    /// Looks for new releases; shown in the session manager.
    updater: Updater,
    /// The snippet list, while open over the current terminal.
    picker: Option<Picker>,
    /// The terminal font currently installed, to notice changes.
    applied_font: String,
}

struct Tab {
    /// Stable identity, so a confirmation still finds its tab after others
    /// were opened or closed.
    id: u64,
    content: TabContent,
}

enum TabContent {
    Launcher(Box<Launcher>),
    Terminal(Box<TerminalScreen>),
}

impl Tab {
    fn is_live(&self) -> bool {
        matches!(&self.content, TabContent::Terminal(t) if t.is_live())
    }

    fn terminal(&mut self) -> Option<&mut TerminalScreen> {
        match &mut self.content {
            TabContent::Terminal(t) => Some(t),
            TabContent::Launcher(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    New,
    Close,
    Next,
    Previous,
    Files,
    Snippets,
    Find,
}

impl Shortcut {
    /// Ctrl+Shift+T, Ctrl+Shift+W, Ctrl+Tab and Ctrl+Shift+Tab; Ctrl+Shift+E
    /// for the file browser, Ctrl+Shift+P for snippets and Ctrl+Shift+F to
    /// search the terminal's output. Without Shift
    /// these keys still go to the shell (Ctrl+W deletes a word).
    fn from_event(event: &egui::Event) -> Option<Self> {
        let egui::Event::Key {
            key,
            pressed: true,
            modifiers: m,
            ..
        } = event
        else {
            return None;
        };
        if !m.ctrl || m.alt {
            return None;
        }
        match key {
            Key::T if m.shift => Some(Self::New),
            Key::W if m.shift => Some(Self::Close),
            Key::E if m.shift => Some(Self::Files),
            Key::P if m.shift => Some(Self::Snippets),
            Key::F if m.shift => Some(Self::Find),
            Key::Tab if m.shift => Some(Self::Previous),
            Key::Tab => Some(Self::Next),
            _ => None,
        }
    }
}

/// Something done to the tabs, collected while drawing and applied after.
enum TabAction {
    Select(usize),
    New,
    Close(usize),
    Duplicate(usize),
    Reconnect(usize),
    /// Show or hide the current terminal's file browser.
    Files,
    /// Open the snippet list over the current terminal.
    Snippets,
}

enum Confirm {
    CloseTab(u64),
    Quit,
    /// Close everything to install this update.
    InstallUpdate(PathBuf),
}

impl OxtermApp {
    /// Start with a session if the command line named one, otherwise with
    /// the session manager (showing `error`, if any).
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        rt: tokio::runtime::Handle,
        store: ConfigStore,
        start: Result<Option<ConnectParams>, String>,
    ) -> Self {
        // Ctrl+= / Ctrl+- zoom the terminal font, not the whole interface.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let settings = store.config().settings.clone();
        crate::theme::apply(&cc.egui_ctx, &settings.font);
        let applied_font = settings.font.clone();
        let first = match start {
            Ok(Some(params)) => TabContent::Terminal(Box::new(TerminalScreen::start(
                params,
                &rt,
                &cc.egui_ctx,
                &settings,
            ))),
            Ok(None) => TabContent::Launcher(Box::new(Launcher::new(None))),
            Err(error) => TabContent::Launcher(Box::new(Launcher::new(Some(error)))),
        };
        let updater = Updater::new(cc.egui_ctx.clone(), settings.check_updates);
        Self {
            rt,
            tabs: vec![Tab {
                id: 0,
                content: first,
            }],
            active: 0,
            next_tab_id: 1,
            store,
            settings,
            settings_changed_at: None,
            shown_title: String::new(),
            shortcuts: Vec::new(),
            confirm: None,
            closing: false,
            updater,
            picker: None,
            applied_font,
        }
    }

    fn settings_changed(&mut self) {
        self.settings_changed_at = Some(Instant::now());
    }

    /// Write changed settings once they've been stable for `SAVE_DELAY`.
    fn save_settings_if_due(&mut self, ctx: &egui::Context, force: bool) {
        let Some(changed_at) = self.settings_changed_at else {
            return;
        };
        let dragging = ctx.input(|i| i.pointer.any_down());
        if !force && (changed_at.elapsed() < SAVE_DELAY || dragging) {
            ctx.request_repaint_after(SAVE_DELAY);
            return;
        }
        let settings = self.settings.clone();
        // If saving fails (e.g. the file is broken), keep the live values;
        // the session manager shows the file's error.
        let _ = self.store.update(|c| {
            c.settings = settings;
            Ok(())
        });
        self.settings_changed_at = None;
    }

    /// Remember the window size for next time.
    fn track_window_size(&mut self, ctx: &egui::Context) {
        let size = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size()));
        if let Some(size) = size
            && ((size.x - self.settings.window_width).abs() > 1.0
                || (size.y - self.settings.window_height).abs() > 1.0)
        {
            self.settings.window_width = size.x;
            self.settings.window_height = size.y;
            self.settings_changed();
        }
    }

    fn set_title(&mut self, ctx: &egui::Context, title: String) {
        if title != self.shown_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.shown_title = title;
        }
    }

    // ------------------------------------------------------------- tabs

    fn new_tab_id(&mut self) -> u64 {
        self.next_tab_id += 1;
        self.next_tab_id
    }

    /// Insert a tab after the active one and switch to it.
    fn open_tab(&mut self, content: TabContent) {
        let id = self.new_tab_id();
        let at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(at, Tab { id, content });
        self.select(at);
    }

    fn select(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
            if let Some(term) = self.tabs[index].terminal() {
                term.activated();
            }
        }
    }

    fn cycle(&mut self, forward: bool) {
        let n = self.tabs.len();
        if n > 1 {
            self.select(if forward {
                (self.active + 1) % n
            } else {
                (self.active + n - 1) % n
            });
        }
    }

    /// Close a tab, asking first if its session is still running.
    fn request_close(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.is_live() {
            let id = tab.id;
            self.select(index);
            self.confirm = Some(Confirm::CloseTab(id));
        } else {
            self.close(index);
        }
    }

    /// Close a tab. Dropping a terminal ends its session. The window always
    /// keeps one tab: the last one becomes an empty session manager.
    fn close(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            if matches!(self.tabs[0].content, TabContent::Terminal(_)) {
                self.tabs[0].content = TabContent::Launcher(Box::new(Launcher::new(None)));
            }
            return;
        }
        self.tabs.remove(index);
        if self.active > index || self.active == self.tabs.len() {
            self.active -= 1;
        }
        self.select(self.active);
    }

    fn apply(&mut self, action: TabAction, ctx: &egui::Context) {
        match action {
            TabAction::Select(i) => self.select(i),
            TabAction::New => self.open_tab(TabContent::Launcher(Box::new(Launcher::new(None)))),
            TabAction::Close(i) => self.request_close(i),
            TabAction::Duplicate(i) => {
                if let Some(term) = self.tabs.get_mut(i).and_then(Tab::terminal) {
                    let params = term.session.params.clone();
                    self.active = i;
                    let screen = TerminalScreen::start(params, &self.rt, ctx, &self.settings);
                    self.open_tab(TabContent::Terminal(Box::new(screen)));
                }
            }
            TabAction::Reconnect(i) => {
                if let Some(term) = self.tabs.get_mut(i).and_then(Tab::terminal) {
                    term.restart(&self.rt, ctx);
                    self.select(i);
                }
            }
            TabAction::Files => {
                if let Some(term) = self.tabs[self.active].terminal() {
                    term.toggle_files();
                }
            }
            TabAction::Snippets => {
                if self.tabs[self.active].terminal().is_some() {
                    self.picker = Some(Picker::default());
                }
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let shortcuts = std::mem::take(&mut self.shortcuts);
        if self.confirm.is_some() {
            return;
        }
        for shortcut in shortcuts {
            match shortcut {
                Shortcut::New => self.apply(TabAction::New, ctx),
                Shortcut::Close => {
                    // A lone, empty session manager has nothing to close.
                    let lone_launcher = self.tabs.len() == 1
                        && matches!(self.tabs[0].content, TabContent::Launcher(_));
                    if !lone_launcher {
                        self.request_close(self.active);
                    }
                }
                Shortcut::Next => self.cycle(true),
                Shortcut::Previous => self.cycle(false),
                Shortcut::Files => self.apply(TabAction::Files, ctx),
                Shortcut::Snippets => self.apply(TabAction::Snippets, ctx),
                Shortcut::Find => {
                    if let Some(term) = self.tabs[self.active].terminal() {
                        term.view.open_search();
                    }
                }
            }
        }
    }

    /// The tab strip: rounded tabs with a status dot and a close button,
    /// and "+" at the end. The active tab shares the terminal's background.
    fn tab_bar(&mut self, ui: &mut egui::Ui) -> Option<TabAction> {
        let mut action = None;
        let closable =
            !(self.tabs.len() == 1 && matches!(self.tabs[0].content, TabContent::Launcher(_)));
        let strip = egui::Frame::new()
            .fill(theme::CHROME)
            .inner_margin(egui::Margin {
                left: 8,
                right: 8,
                top: 6,
                bottom: 0,
            });
        // Tools for the current terminal, at the right end of the strip:
        // (has a file browser, the file browser is open).
        let tools = match &self.tabs[self.active].content {
            TabContent::Terminal(term) => Some((
                term.session.params.protocol == Protocol::Ssh,
                term.files.is_some(),
            )),
            TabContent::Launcher(_) => None,
        };
        egui::Panel::top("tabs")
            .frame(strip)
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let tools_width = if tools.is_some() { 150.0 } else { 0.0 };
                    let tabs_width = (ui.available_width() - tools_width).max(120.0);
                    ui.allocate_ui(egui::vec2(tabs_width, TAB_HEIGHT), |ui| {
                        egui::ScrollArea::horizontal()
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for (i, tab) in self.tabs.iter().enumerate() {
                                        if let Some(a) =
                                            tab_widget(ui, tab, i, i == self.active, closable)
                                        {
                                            action = Some(a);
                                        }
                                    }
                                    ui.add_space(4.0);
                                    if new_tab_button(ui) {
                                        action = Some(TabAction::New);
                                    }
                                });
                            });
                    });
                    if let Some((has_files, files_open)) = tools {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().button_padding = egui::vec2(9.0, 3.0);
                            let snippets = ui
                                .add(theme::ghost_button(RichText::new("Snippets").size(12.5)))
                                .on_hover_text("Send a saved command (Ctrl+Shift+P)");
                            snippets.surrender_focus();
                            if snippets.clicked() {
                                action = Some(TabAction::Snippets);
                            }
                            if has_files {
                                let files = ui
                                    .add(egui::Button::selectable(
                                        files_open,
                                        RichText::new("Files").size(12.5),
                                    ))
                                    .on_hover_text(
                                        "Browse, upload and download files on the server (Ctrl+Shift+E)",
                                    );
                                files.surrender_focus();
                                if files.clicked() {
                                    action = Some(TabAction::Files);
                                }
                            }
                        });
                    }
                });
            });
        action
    }

    /// Ask before closing a tab or the window while sessions are running.
    fn show_confirm(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else {
            return;
        };
        let (title, message, button) = match confirm {
            Confirm::CloseTab(id) => {
                let Some(tab) = self.tabs.iter().find(|t| t.id == *id) else {
                    self.confirm = None;
                    return;
                };
                (
                    "Close tab",
                    format!(
                        "Close '{}'? Its session will be disconnected.",
                        tab_look(tab).text
                    ),
                    "Close tab",
                )
            }
            Confirm::Quit => (
                "Close Oxterm",
                format!(
                    "{} still connected. Close them all and quit?",
                    self.live_sessions()
                ),
                "Close all",
            ),
            Confirm::InstallUpdate(_) => (
                "Install update",
                format!(
                    "{} still connected. Oxterm must close to update. Close them all and update?",
                    self.live_sessions()
                ),
                "Close and update",
            ),
        };

        let answer = theme::modal(ctx, "confirm", title, theme::AMBER, |ui| {
            ui.label(message);
            ui.add_space(14.0);
            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            let escape = ui.input(|i| i.key_pressed(Key::Escape));
            let mut answer = None;
            ui.horizontal(|ui| {
                if ui.add(theme::danger_button(button)).clicked() || enter {
                    answer = Some(true);
                }
                if ui.add(theme::secondary_button("Cancel")).clicked() || escape {
                    answer = Some(false);
                }
            });
            answer
        });

        match (answer, self.confirm.take()) {
            (Some(true), Some(Confirm::CloseTab(id))) => {
                if let Some(index) = self.tabs.iter().position(|t| t.id == id) {
                    self.close(index);
                }
            }
            (Some(true), Some(Confirm::Quit)) => {
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            (Some(true), Some(Confirm::InstallUpdate(msi))) => self.install_update(ctx, msi),
            (Some(false), _) | (Some(true), None) => {}
            (None, confirm) => self.confirm = confirm,
        }
    }

    /// The snippet list over the current terminal; the chosen snippet is
    /// typed into it.
    fn show_picker(&mut self, ctx: &egui::Context) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        enable_paste_in_text_fields(ctx);
        let snippets = &self.store.config().snippets;
        match picker.show(ctx, snippets) {
            Picked::Open => {}
            Picked::Closed => self.picker = None,
            Picked::Send(bytes) => {
                self.picker = None;
                if let Some(term) = self.tabs[self.active].terminal()
                    && matches!(term.state, State::Connected)
                {
                    term.session.send(ToServer::Input(bytes));
                }
            }
        }
    }

    /// "1 session is" / "3 sessions are", for the confirmations.
    fn live_sessions(&self) -> String {
        match self.tabs.iter().filter(|t| t.is_live()).count() {
            1 => "1 session is".to_string(),
            n => format!("{n} sessions are"),
        }
    }

    /// Start the installer (it waits until Oxterm has closed) and close.
    fn install_update(&mut self, ctx: &egui::Context, msi: PathBuf) {
        match update::launch_installer(&msi) {
            Ok(()) => {
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Err(e) => self
                .updater
                .install_failed(format!("could not start the installer: {e}")),
        }
    }

    /// Closing the window with sessions still connected asks first.
    fn check_window_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.closing
            && self.tabs.iter().any(Tab::is_live)
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Quit);
        }
    }
}

const TAB_HEIGHT: f32 = 32.0;
const TAB_MIN_WIDTH: f32 = 120.0;
const TAB_MAX_WIDTH: f32 = 220.0;

/// How a tab presents itself.
struct TabLook {
    text: String,
    tooltip: String,
    marker: Marker,
}

enum Marker {
    /// The session manager: the Oxterm mark.
    Logo,
    Dot {
        color: Color32,
        hollow: bool,
    },
}

fn tab_look(tab: &Tab) -> TabLook {
    let TabContent::Terminal(term) = &tab.content else {
        return TabLook {
            text: "Sessions".into(),
            tooltip: "Session manager".into(),
            marker: Marker::Logo,
        };
    };
    // A saved session's name tells tabs apart better than the title the
    // server sets, which is often the same everywhere ("user@host: ~").
    let full = term
        .session
        .params
        .name
        .clone()
        .unwrap_or_else(|| term.short_title());
    let mut text: String = full.chars().take(MAX_TAB_LABEL).collect();
    if text.chars().count() < full.chars().count() {
        text.push('…');
    }
    let waiting_for_user = !term.prompts.is_empty();
    let (color, hollow, status) = match &term.state {
        _ if waiting_for_user => (theme::AMBER, false, "Waiting for your answer".to_string()),
        State::Connected if term.unseen_output => (theme::BLUE, false, "New output".into()),
        State::Connected => (theme::GREEN, false, "Connected".into()),
        State::Connecting(status) => (theme::AMBER, true, status.clone()),
        State::Waiting { reason, .. } => {
            (theme::AMBER, true, format!("{reason} Reconnecting soon."))
        }
        State::Closed(reason) => (theme::TEXT_FAINT, true, reason.clone()),
    };
    let remote = term.short_title();
    let heading = if remote == full {
        full
    } else {
        format!("{full}\n{remote}")
    };
    TabLook {
        text,
        tooltip: format!("{heading}\n{status}"),
        marker: Marker::Dot { color, hollow },
    }
}

/// One tab. Returns what the user did with it, if anything.
fn tab_widget(
    ui: &mut egui::Ui,
    tab: &Tab,
    index: usize,
    active: bool,
    closable: bool,
) -> Option<TabAction> {
    let look = tab_look(tab);
    let font = egui::FontId::proportional(13.0);
    let text_color = if active {
        theme::TEXT_STRONG
    } else {
        theme::TEXT_DIM
    };
    let galley = ui
        .painter()
        .layout_no_wrap(look.text.clone(), font, text_color);
    let width = (galley.size().x + 64.0).clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, TAB_HEIGHT), egui::Sense::click());
    let response = response.on_hover_text(&look.tooltip);
    // Clicking a tab must not leave keyboard focus on it, or Space/Enter
    // typed into the terminal would "click" it again.
    response.surrender_focus();

    let painter = ui.painter_at(rect);
    let top = egui::CornerRadius {
        nw: 8,
        ne: 8,
        sw: 0,
        se: 0,
    };
    if active {
        painter.rect_filled(rect, top, theme::BG);
        // A thin accent line along the top marks the current tab.
        let line = egui::Rect::from_min_size(
            rect.min + egui::vec2(10.0, 0.0),
            egui::vec2(rect.width() - 20.0, 2.0),
        );
        painter.rect_filled(line, 1.0, theme::ACCENT);
    } else if response.hovered() {
        painter.rect_filled(
            rect.shrink2(egui::vec2(0.0, 2.0))
                .translate(egui::vec2(0.0, 2.0)),
            top,
            theme::SURFACE,
        );
    }

    let mid = rect.center().y + 1.0;
    let marker_center = egui::pos2(rect.left() + 18.0, mid);
    match look.marker {
        Marker::Logo => {
            let r = egui::Rect::from_center_size(marker_center, egui::vec2(14.0, 14.0));
            theme::logo(&painter, r);
        }
        Marker::Dot { color, hollow } => theme::dot(&painter, marker_center, color, hollow),
    }

    // Text, faded out before the close button if it's too long.
    let text_left = rect.left() + 32.0;
    let text_right = rect.right() - if closable { 30.0 } else { 12.0 };
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(text_left, rect.top()),
        egui::pos2(text_right, rect.bottom()),
    );
    ui.painter_at(text_rect).galley(
        egui::pos2(text_left, mid - galley.size().y / 2.0),
        galley,
        text_color,
    );

    let mut action = None;
    if closable {
        let close_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - 16.0, mid),
            egui::vec2(18.0, 18.0),
        );
        let close = ui
            .interact(close_rect, response.id.with("close"), egui::Sense::click())
            .on_hover_text("Close tab (Ctrl+Shift+W)");
        close.surrender_focus();
        if active || response.hovered() || close.hovered() {
            if close.hovered() {
                painter.rect_filled(close_rect, 4.0, theme::HOVER);
            }
            let color = if close.hovered() {
                theme::TEXT_STRONG
            } else {
                theme::TEXT_DIM
            };
            theme::cross(&painter, close_rect.center(), 7.0, color);
        }
        if close.clicked() {
            action = Some(TabAction::Close(index));
        }
    }

    if action.is_none() && response.clicked() {
        action = Some(TabAction::Select(index));
    }
    if response.middle_clicked() && closable {
        action = Some(TabAction::Close(index));
    }
    response.context_menu(|ui| {
        if let TabContent::Terminal(term) = &tab.content {
            if ui.button("Duplicate").clicked() {
                action = Some(TabAction::Duplicate(index));
            }
            let closed = !term.is_live();
            if ui
                .add_enabled(closed, egui::Button::new("Reconnect"))
                .clicked()
            {
                action = Some(TabAction::Reconnect(index));
            }
            ui.separator();
        }
        if ui
            .add_enabled(closable, egui::Button::new("Close"))
            .clicked()
        {
            action = Some(TabAction::Close(index));
        }
    });
    action
}

/// The "+" at the end of the tab strip.
fn new_tab_button(ui: &mut egui::Ui) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(28.0, TAB_HEIGHT), egui::Sense::click());
    let response = response.on_hover_text("New tab (Ctrl+Shift+T)");
    response.surrender_focus();
    let center = rect.center() + egui::vec2(0.0, 1.0);
    let color = if response.hovered() {
        ui.painter().rect_filled(
            egui::Rect::from_center_size(center, egui::vec2(24.0, 24.0)),
            6.0,
            theme::SURFACE,
        );
        theme::TEXT_STRONG
    } else {
        theme::TEXT_DIM
    };
    theme::plus(ui.painter(), center, 10.0, color);
    response.clicked()
}

impl eframe::App for OxtermApp {
    /// Take tab shortcuts out of the input before egui sees them, so they
    /// neither reach the shell nor move keyboard focus between fields.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        raw_input
            .events
            .retain(|event| match Shortcut::from_event(event) {
                Some(shortcut) => {
                    self.shortcuts.push(shortcut);
                    false
                }
                None => true,
            });
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.track_window_size(&ctx);
        self.check_window_close(&ctx);
        self.handle_shortcuts(&ctx);

        // Every session keeps running and is read even when its tab is hidden.
        let active_id = self.tabs[self.active].id;
        for tab in &mut self.tabs {
            let is_active = tab.id == active_id;
            if let Some(term) = tab.terminal() {
                term.poll_session(is_active, self.settings.auto_reconnect, &self.rt, &ctx);
            }
        }

        if let Some(action) = self.tab_bar(ui) {
            self.apply(action, &ctx);
        }

        self.updater.poll();

        // A terminal font chosen in the settings takes effect right away.
        if self.settings.font != self.applied_font {
            theme::set_terminal_font(&ctx, &self.settings.font);
            self.applied_font = self.settings.font.clone();
        }

        let keyboard = self.confirm.is_none() && self.picker.is_none();
        let mut replace = None;
        let mut changed = false;
        let tab = &mut self.tabs[self.active];
        let title = match &mut tab.content {
            TabContent::Launcher(launcher) => {
                enable_paste_in_text_fields(&ctx);
                let (connect, settings_changed) =
                    launcher.show(ui, &mut self.store, &mut self.settings, &mut self.updater);
                changed = settings_changed;
                if let Some(params) = connect {
                    replace = Some(TabContent::Terminal(Box::new(TerminalScreen::start(
                        params,
                        &self.rt,
                        &ctx,
                        &self.settings,
                    ))));
                }
                APP_NAME.to_string()
            }
            TabContent::Terminal(term) => {
                let (exit, font_size) = term.show(
                    ui,
                    &self.rt,
                    self.settings.font_size,
                    &self.settings.color_scheme,
                    keyboard,
                );
                if let Some(size) = font_size {
                    self.settings.font_size = size;
                    changed = true;
                }
                if let Some(TerminalExit::NewConnection) = exit {
                    replace = Some(TabContent::Launcher(Box::new(Launcher::from_params(
                        &term.session.params,
                        &self.store,
                    ))));
                }
                term.title()
            }
        };
        if let Some(content) = replace {
            tab.content = content;
        }
        if let Some(msi) = self.updater.take_install() {
            if self.tabs.iter().any(Tab::is_live) {
                self.confirm = Some(Confirm::InstallUpdate(msi));
            } else {
                self.install_update(&ctx, msi);
            }
        }
        if changed {
            self.settings_changed();
        }
        self.show_picker(&ctx);
        self.show_confirm(&ctx);
        self.set_title(&ctx, title);
        self.save_settings_if_due(&ctx, false);
    }

    fn on_exit(&mut self) {
        if self.settings_changed_at.is_some() {
            let settings = self.settings.clone();
            let _ = self.store.update(|c| {
                c.settings = settings;
                Ok(())
            });
        }
    }
}

/// Text fields need Ctrl+V. Oxterm turns off egui's clipboard shortcuts so
/// the terminal receives Ctrl+C/V/X as control characters, so outside the
/// terminal we turn Ctrl+V back into a paste ourselves.
fn enable_paste_in_text_fields(ctx: &egui::Context) {
    let wants_paste = ctx.input(|i| {
        i.events.iter().any(|e| {
            matches!(e, egui::Event::Key { key: Key::V, pressed: true, modifiers, .. }
                if modifiers.command_only())
        })
    });
    if wants_paste
        && let Some(text) = arboard::Clipboard::new()
            .ok()
            .and_then(|mut c| c.get_text().ok())
    {
        ctx.input_mut(|i| i.events.push(egui::Event::Paste(text)));
    }
}

// --------------------------------------------------------- terminal screen

/// Automatic reconnects wait 2, 4, 8, 16, then 30 seconds between tries.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// A connection that lasted this long counts as stable: if it drops, the
/// waiting starts again from 2 seconds.
const STABLE_CONNECTION: Duration = Duration::from_secs(60);

fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.min(5)).min(MAX_RETRY_DELAY)
}

enum State {
    Connecting(String),
    Connected,
    /// The connection dropped; reconnecting automatically at `at`.
    Waiting {
        reason: String,
        at: Instant,
    },
    Closed(String),
}

enum TerminalExit {
    NewConnection,
}

struct TerminalScreen {
    view: TerminalView,
    session: Session,
    state: State,
    prompts: VecDeque<ActivePrompt>,
    remote_title: Option<String>,
    /// Output arrived while the tab was in the background.
    unseen_output: bool,
    /// Automatic reconnects tried in a row; 0 when none is in progress.
    attempt: u32,
    connected_at: Option<Instant>,
    /// The file browser, while open (SSH sessions only).
    files: Option<FilesPanel>,
}

struct ActivePrompt {
    request: PromptRequest,
    input: String,
    focused_once: bool,
}

impl TerminalScreen {
    fn start(
        params: ConnectParams,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        settings: &Settings,
    ) -> Self {
        let mut view = TerminalView::new(settings);
        view.print_local(&format!("Connecting to {}…", params.label()));
        Self {
            view,
            session: Session::start(params, rt, ctx.clone()),
            state: State::Connecting("Connecting…".into()),
            prompts: VecDeque::new(),
            remote_title: None,
            unseen_output: false,
            attempt: 0,
            connected_at: None,
            files: None,
        }
    }

    /// Show or hide the file browser. It opens its own SFTP session on the
    /// connection, now or as soon as the connection is up.
    fn toggle_files(&mut self) {
        if self.files.take().is_some() {
            return;
        }
        if self.session.params.protocol != Protocol::Ssh {
            return;
        }
        self.files = Some(FilesPanel::new());
        if matches!(self.state, State::Connected) {
            self.session.send(ToServer::OpenFiles);
        }
    }

    /// The user asked to connect again: start the automatic retry count afresh.
    fn restart(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        self.attempt = 0;
        self.reconnect(rt, ctx);
    }

    fn reconnect(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        let params = self.session.params.clone();
        let attempt = match self.attempt {
            0 => String::new(),
            n => format!(" (attempt {n})"),
        };
        self.view
            .print_local(&format!("Reconnecting to {}{attempt}…", params.label()));
        self.session = Session::start(params, rt, ctx.clone());
        // Tell the new session the current size before it opens the shell.
        let (cols, rows) = self.view.size();
        self.session.send(ToServer::Resize { cols, rows });
        self.state = State::Connecting(format!("Reconnecting{attempt}…"));
        self.prompts.clear();
    }

    /// Connected or on the way there: closing would cut something off.
    fn is_live(&self) -> bool {
        matches!(self.state, State::Connecting(_) | State::Connected)
    }

    /// The tab became the visible one.
    fn activated(&mut self) {
        self.unseen_output = false;
        // Put the cursor back in a waiting dialog's text field.
        if let Some(prompt) = self.prompts.front_mut() {
            prompt.focused_once = false;
        }
    }

    /// For the tab: the title the remote program set, else the session's name.
    fn short_title(&self) -> String {
        match &self.remote_title {
            Some(t) if !t.trim().is_empty() => t.clone(),
            _ => self.session.params.label(),
        }
    }

    fn title(&self) -> String {
        let label = self.session.params.label();
        match &self.state {
            State::Closed(_) => format!("{label} (closed) — {APP_NAME}"),
            State::Waiting { .. } => format!("{label} (reconnecting) — {APP_NAME}"),
            _ => format!("{} — {APP_NAME}", self.short_title()),
        }
    }

    /// Returns how the user left the screen (if they did) and a new font size
    /// if they zoomed. `keyboard` is false while another dialog has the keys.
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        rt: &tokio::runtime::Handle,
        font_size: f32,
        scheme: &str,
        keyboard: bool,
    ) -> (Option<TerminalExit>, Option<f32>) {
        let ctx = ui.ctx().clone();
        self.unseen_output = false;
        self.view.set_font_size(font_size);
        self.view.set_scheme(scheme);

        let mut exit = None;
        let mut reconnect = false;
        let mut stop = false;
        let mut new_font_size = None;
        if !matches!(self.state, State::Connected) {
            let bar = egui::Frame::new()
                .fill(theme::SURFACE)
                .stroke(egui::Stroke::new(1.0, theme::BORDER))
                .inner_margin(egui::Margin::symmetric(14, 7));
            egui::Panel::bottom("status")
                .frame(bar)
                .show_separator_line(false)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (color, hollow) = match &self.state {
                            State::Closed(_) => (theme::TEXT_FAINT, true),
                            _ => (theme::AMBER, false),
                        };
                        match &self.state {
                            State::Connecting(_) => {
                                ui.add(egui::Spinner::new().size(14.0).color(theme::AMBER));
                            }
                            _ => {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(14.0, 14.0),
                                    egui::Sense::hover(),
                                );
                                theme::dot(ui.painter(), rect.center(), color, hollow);
                            }
                        }
                        let text = match &self.state {
                            State::Connecting(status) => status.clone(),
                            State::Waiting { reason, at } => {
                                let secs =
                                    at.saturating_duration_since(Instant::now()).as_secs_f32();
                                format!("{reason} Reconnecting in {:.0} s…", secs.ceil())
                            }
                            State::Closed(reason) => reason.clone(),
                            State::Connected => String::new(),
                        };
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            match &self.state {
                                State::Waiting { .. } => {
                                    stop = ui.add(theme::secondary_button("Stop")).clicked();
                                    reconnect =
                                        ui.add(theme::primary_button("Reconnect now")).clicked();
                                }
                                State::Closed(_) => {
                                    if ui.add(theme::secondary_button("New connection")).clicked() {
                                        exit = Some(TerminalExit::NewConnection);
                                    }
                                    reconnect =
                                        ui.add(theme::primary_button("Reconnect")).clicked();
                                }
                                _ => {}
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(text).color(theme::TEXT))
                                            .truncate(),
                                    );
                                },
                            );
                        });
                    });
                });
        }

        // Files dropped onto the window are uploaded to the folder the file
        // browser shows, opening it if needed.
        let ssh = self.session.params.protocol == Protocol::Ssh;
        let dropped: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if ssh && !dropped.is_empty() {
            if self.files.is_none() {
                self.toggle_files();
            }
            if let Some(panel) = &mut self.files {
                panel.upload(dropped);
            }
        }

        // A text field (e.g. the file browser's path) has the keyboard.
        let text_field = ctx.text_edit_focused();
        if keyboard && text_field && self.prompts.is_empty() {
            enable_paste_in_text_fields(&ctx);
        }

        if let Some(panel) = &mut self.files {
            let frame = egui::Frame::new()
                .fill(theme::SURFACE)
                .inner_margin(egui::Margin::symmetric(12, 10));
            let mut close = false;
            egui::Panel::right("files")
                .frame(frame)
                .resizable(true)
                .default_size(330.0)
                .min_size(240.0)
                .show(ui, |ui| close = panel.show(ui));
            if close {
                self.files = None;
            }
        }

        let window_focused = ui.input(|i| i.viewport().focused.unwrap_or(true));
        let typing = keyboard
            && !text_field
            && self.prompts.is_empty()
            && matches!(self.state, State::Connected);
        let panel = egui::CentralPanel::no_frame()
            .show(ui, |ui| self.view.show(ui, typing && window_focused));
        let actions = panel.inner;
        // Clicking the terminal takes the keyboard back from text fields.
        let clicked_terminal = ui.input(|i| {
            i.pointer.primary_pressed()
                && i.pointer.interact_pos().is_some_and(|p| {
                    panel.response.rect.contains(p) && !self.view.over_search_bar(p)
                })
        });
        if clicked_terminal && text_field {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        // While files are dragged over the window, say what dropping does.
        let hovering_files = ui.input(|i| !i.raw.hovered_files.is_empty());
        if ssh && hovering_files {
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drop-hint"),
            ));
            let rect = panel.response.rect;
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(150));
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to upload to the server",
                egui::FontId::proportional(20.0),
                theme::TEXT_STRONG,
            );
        }

        for action in actions {
            match action {
                Action::Send(bytes) if typing => self.session.send(ToServer::Input(bytes)),
                Action::Send(_) => {}
                Action::Resize { cols, rows } => self.session.send(ToServer::Resize { cols, rows }),
                Action::Title(title) => self.remote_title = title,
                Action::FontSize(size) => new_font_size = Some(size),
            }
        }

        if keyboard && !self.prompts.is_empty() {
            enable_paste_in_text_fields(&ctx);
            self.show_prompt(&ctx);
        }
        if stop && let State::Waiting { reason, .. } = &self.state {
            let reason = reason.clone();
            self.view.print_local("Stopped reconnecting.");
            self.state = State::Closed(reason);
            self.attempt = 0;
        }
        if reconnect {
            self.restart(rt, &ctx);
        }
        (exit, new_font_size)
    }

    /// Read what the session sent and reconnect when it's time. Called every
    /// frame for every tab, visible or not.
    fn poll_session(
        &mut self,
        active: bool,
        auto_reconnect: bool,
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
    ) {
        for msg in self.session.poll() {
            match msg {
                FromServer::Status(status) => self.state = State::Connecting(status),
                FromServer::Connected => {
                    self.state = State::Connected;
                    self.connected_at = Some(Instant::now());
                    // Reopen the file browser's session after a reconnect.
                    if self.files.is_some() {
                        self.session.send(ToServer::OpenFiles);
                    }
                }
                FromServer::Files(remote) => {
                    if let Some(panel) = &mut self.files {
                        panel.attach(remote);
                    }
                }
                FromServer::Output(bytes) => {
                    self.view.feed(&bytes);
                    if !active {
                        self.unseen_output = true;
                    }
                }
                FromServer::Prompt(request) => self.prompts.push_back(ActivePrompt {
                    request,
                    input: String::new(),
                    focused_once: false,
                }),
                FromServer::LoggedIn(user) => {
                    // Asked for at "login as:"; don't ask again on reconnect.
                    if self.session.params.user.is_empty() {
                        self.session.params.user = user;
                    }
                }
                FromServer::Closed(reason) => {
                    self.prompts.clear();
                    if let Some(panel) = &mut self.files {
                        panel.detach();
                    }
                    self.closed(reason, auto_reconnect);
                }
            }
        }

        if let State::Waiting { reason, at } = &self.state {
            if !auto_reconnect {
                // Turned off in the settings while waiting.
                self.state = State::Closed(reason.clone());
                self.attempt = 0;
            } else if Instant::now() >= *at {
                self.reconnect(rt, ctx);
            } else {
                // Keep the countdown moving.
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
    }

    fn closed(&mut self, reason: CloseReason, auto_reconnect: bool) {
        let retrying = self.attempt > 0;
        let (message, retry) = match reason {
            CloseReason::Exited(Some(code)) => {
                (format!("Session ended (exit status {code})."), false)
            }
            CloseReason::Exited(None) => ("Session ended.".to_string(), false),
            CloseReason::Failed(e) => (format!("Connection failed: {e}"), false),
            CloseReason::Lost(e) => {
                let stable = self
                    .connected_at
                    .is_some_and(|t| t.elapsed() >= STABLE_CONNECTION);
                if stable {
                    self.attempt = 0;
                }
                (format!("Connection lost: {e}."), auto_reconnect)
            }
            // Only keep trying an unreachable server if it was reachable
            // before, i.e. while reconnecting, not on the first connect.
            CloseReason::Unreachable(e) => (
                format!("Connection failed: {e}."),
                auto_reconnect && retrying,
            ),
        };
        self.view.print_local(&message);
        if retry {
            self.attempt += 1;
            let delay = retry_delay(self.attempt);
            self.state = State::Waiting {
                reason: message,
                at: Instant::now() + delay,
            };
        } else {
            self.state = State::Closed(message);
            self.attempt = 0;
        }
    }

    /// Show the oldest pending question as a centred dialog.
    fn show_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self.prompts.front_mut() else {
            return;
        };
        let kind = prompt.request.kind;
        let mut answer: Option<Option<String>> = None;

        let tone = if kind == PromptKind::Alert {
            theme::AMBER
        } else {
            theme::ACCENT
        };
        let title = prompt.request.title.clone();
        theme::modal(ctx, "prompt", &title, tone, |ui| {
            // The server's or SSH layer's text, shown like terminal output:
            // fingerprints and host names line up.
            let text = RichText::new(&prompt.request.message).monospace().color(
                if kind == PromptKind::Alert {
                    theme::AMBER
                } else {
                    theme::TEXT
                },
            );
            egui::Frame::new()
                .fill(theme::BG)
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(text);
                });
            ui.add_space(12.0);

            if let PromptKind::Ask { secret } = kind {
                let field = ui.add(
                    egui::TextEdit::singleline(&mut prompt.input)
                        .password(secret)
                        .margin(egui::Margin::symmetric(10, 7))
                        .desired_width(f32::INFINITY),
                );
                if !prompt.focused_once {
                    field.request_focus();
                    prompt.focused_once = true;
                }
                ui.add_space(12.0);
            }

            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            let escape = ui.input(|i| i.key_pressed(Key::Escape));
            ui.horizontal(|ui| match kind {
                PromptKind::Confirm => {
                    if ui
                        .add(theme::primary_button("Accept and connect"))
                        .clicked()
                    {
                        answer = Some(Some(String::new()));
                    }
                    if ui.add(theme::secondary_button("Cancel")).clicked() || escape {
                        answer = Some(None);
                    }
                }
                PromptKind::Alert => {
                    if ui.add(theme::primary_button("OK")).clicked() || enter || escape {
                        answer = Some(None);
                    }
                }
                PromptKind::Ask { .. } => {
                    if ui.add(theme::primary_button("OK")).clicked() || enter {
                        answer = Some(Some(std::mem::take(&mut prompt.input)));
                    }
                    if ui.add(theme::secondary_button("Cancel")).clicked() || escape {
                        answer = Some(None);
                    }
                }
            });
        });

        if let Some(answer) = answer
            && let Some(prompt) = self.prompts.pop_front()
        {
            let _ = prompt.request.reply.send(answer);
        }
    }
}
