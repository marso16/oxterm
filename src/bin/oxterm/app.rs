//! The application: a row of tabs, each holding either the session manager
//! or a terminal with its login dialogs and status bar.
//!
//! Sessions in background tabs keep running. Their tabs show a dot when new
//! output arrives and a "!" when a dialog (passphrase, host key, ...) waits.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, Key, RichText, ViewportCommand};
use oxterm::config::{ConfigStore, Settings};

use crate::launcher::Launcher;
use crate::session::{
    CloseReason, ConnectParams, FromServer, PromptKind, PromptRequest, Session, ToServer,
};
use crate::terminal::{Action, TerminalView};

const APP_NAME: &str = "Oxterm";
/// Settings are saved this long after the last change (zoom, resize, ...),
/// so dragging a slider or a window edge doesn't rewrite the file constantly.
const SAVE_DELAY: Duration = Duration::from_secs(1);
/// Longer tab labels are shortened with "…".
const MAX_TAB_LABEL: usize = 24;

const ACTIVITY: Color32 = Color32::from_rgb(0x6f, 0xb8, 0xff);
const WARNING: Color32 = Color32::from_rgb(0xff, 0xd8, 0x66);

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
}

impl Shortcut {
    /// Ctrl+Shift+T, Ctrl+Shift+W, Ctrl+Tab and Ctrl+Shift+Tab. Ctrl+T and
    /// Ctrl+W without Shift still go to the shell (Ctrl+W deletes a word).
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
}

enum Confirm {
    CloseTab(u64),
    Quit,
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
            }
        }
    }

    /// The row of tabs with a close button on each and "+" at the end.
    fn tab_bar(&mut self, ui: &mut egui::Ui) -> Option<TabAction> {
        let mut action = None;
        let closable =
            !(self.tabs.len() == 1 && matches!(self.tabs[0].content, TabContent::Launcher(_)));
        egui::Panel::top("tabs").show(ui, |ui| {
            egui::ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for (i, tab) in self.tabs.iter().enumerate() {
                            let (text, tooltip) = tab_label(tab);
                            let selected = i == self.active;
                            let response =
                                ui.selectable_label(selected, text).on_hover_text(tooltip);
                            // Clicking a tab must not leave keyboard focus on it,
                            // or Space/Enter typed into the terminal would "click"
                            // it again.
                            response.surrender_focus();
                            if response.clicked() {
                                action = Some(TabAction::Select(i));
                            }
                            if response.middle_clicked() && closable {
                                action = Some(TabAction::Close(i));
                            }
                            response.context_menu(|ui| {
                                if let TabContent::Terminal(term) = &tab.content {
                                    if ui.button("Duplicate").clicked() {
                                        action = Some(TabAction::Duplicate(i));
                                    }
                                    let closed = !term.is_live();
                                    if ui
                                        .add_enabled(closed, egui::Button::new("Reconnect"))
                                        .clicked()
                                    {
                                        action = Some(TabAction::Reconnect(i));
                                    }
                                    ui.separator();
                                }
                                if ui
                                    .add_enabled(closable, egui::Button::new("Close"))
                                    .clicked()
                                {
                                    action = Some(TabAction::Close(i));
                                }
                            });
                            if closable {
                                let close = ui
                                    .add(egui::Button::new("×").frame(false).small())
                                    .on_hover_text("Close tab (Ctrl+Shift+W)");
                                close.surrender_focus();
                                if close.clicked() {
                                    action = Some(TabAction::Close(i));
                                }
                            }
                            ui.add_space(6.0);
                        }
                        let new = ui
                            .add(egui::Button::new("+").frame(false))
                            .on_hover_text("New tab (Ctrl+Shift+T)");
                        new.surrender_focus();
                        if new.clicked() {
                            action = Some(TabAction::New);
                        }
                    });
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
                let (label, _) = tab_label(tab);
                (
                    "Close tab",
                    format!(
                        "Close '{}'? Its session will be disconnected.",
                        label.text()
                    ),
                    "Close tab",
                )
            }
            Confirm::Quit => {
                let live = self.tabs.iter().filter(|t| t.is_live()).count();
                let sessions = if live == 1 {
                    "1 session is".to_string()
                } else {
                    format!("{live} sessions are")
                };
                (
                    "Close Oxterm",
                    format!("{sessions} still connected. Close them all and quit?"),
                    "Close all",
                )
            }
        };

        let mut answer = None;
        egui::Window::new(title)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(message);
                ui.add_space(8.0);
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                let escape = ui.input(|i| i.key_pressed(Key::Escape));
                ui.horizontal(|ui| {
                    if ui.button(button).clicked() || enter {
                        answer = Some(true);
                    }
                    if ui.button("Cancel").clicked() || escape {
                        answer = Some(false);
                    }
                });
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
            (Some(false), _) | (Some(true), None) => {}
            (None, confirm) => self.confirm = confirm,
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

/// The tab's text (with activity markers) and its hover text.
fn tab_label(tab: &Tab) -> (RichText, String) {
    match &tab.content {
        TabContent::Launcher(_) => (RichText::new("Sessions"), "Session manager".into()),
        TabContent::Terminal(term) => {
            let full = term.short_title();
            let mut text: String = full.chars().take(MAX_TAB_LABEL).collect();
            if text.len() < full.len() {
                text.push('…');
            }
            let rich = if !term.prompts.is_empty() {
                RichText::new(format!("! {text}")).color(WARNING)
            } else if term.unseen_output {
                RichText::new(format!("● {text}")).color(ACTIVITY)
            } else if !term.is_live() {
                RichText::new(text).weak()
            } else {
                RichText::new(text)
            };
            let tooltip = match &term.state {
                State::Closed(reason) => format!("{full}\n{reason}"),
                State::Waiting { reason, .. } => format!("{full}\n{reason} Reconnecting soon."),
                _ if !term.prompts.is_empty() => format!("{full}\nWaiting for your answer"),
                _ => full,
            };
            (rich, tooltip)
        }
    }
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

        let keyboard = self.confirm.is_none();
        let mut replace = None;
        let mut changed = false;
        let tab = &mut self.tabs[self.active];
        let title = match &mut tab.content {
            TabContent::Launcher(launcher) => {
                enable_paste_in_text_fields(&ctx);
                let (connect, settings_changed) =
                    launcher.show(ui, &mut self.store, &mut self.settings);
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
                let (exit, font_size) = term.show(ui, &self.rt, self.settings.font_size, keyboard);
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
        if changed {
            self.settings_changed();
        }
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
        keyboard: bool,
    ) -> (Option<TerminalExit>, Option<f32>) {
        let ctx = ui.ctx().clone();
        self.unseen_output = false;
        self.view.set_font_size(font_size);

        let mut exit = None;
        let mut reconnect = false;
        let mut stop = false;
        let mut new_font_size = None;
        if !matches!(self.state, State::Connected) {
            egui::Panel::bottom("status").show(ui, |ui| {
                ui.horizontal(|ui| match &self.state {
                    State::Connecting(status) => {
                        ui.spinner();
                        ui.label(status);
                    }
                    State::Waiting { reason, at } => {
                        let secs = at.saturating_duration_since(Instant::now()).as_secs_f32();
                        ui.label(format!("{reason} Reconnecting in {:.0} s…", secs.ceil()));
                        reconnect = ui.button("Reconnect now").clicked();
                        stop = ui.button("Stop").clicked();
                    }
                    State::Closed(reason) => {
                        ui.label(reason);
                        reconnect = ui.button("Reconnect").clicked();
                        if ui.button("New connection").clicked() {
                            exit = Some(TerminalExit::NewConnection);
                        }
                    }
                    State::Connected => {}
                });
            });
        }

        let window_focused = ui.input(|i| i.viewport().focused.unwrap_or(true));
        let typing = keyboard && self.prompts.is_empty() && matches!(self.state, State::Connected);
        let actions = egui::CentralPanel::no_frame()
            .show(ui, |ui| self.view.show(ui, typing && window_focused))
            .inner;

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

        egui::Window::new(&prompt.request.title)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                let warning = kind == PromptKind::Alert;
                let text = RichText::new(&prompt.request.message).monospace();
                if warning {
                    ui.label(text.color(Color32::from_rgb(0xff, 0xd8, 0x66)));
                } else {
                    ui.label(text);
                }
                ui.add_space(8.0);

                if let PromptKind::Ask { secret } = kind {
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut prompt.input)
                            .password(secret)
                            .desired_width(f32::INFINITY),
                    );
                    if !prompt.focused_once {
                        field.request_focus();
                        prompt.focused_once = true;
                    }
                    ui.add_space(8.0);
                }

                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                let escape = ui.input(|i| i.key_pressed(Key::Escape));
                ui.horizontal(|ui| match kind {
                    PromptKind::Confirm => {
                        if ui.button("Accept and connect").clicked() {
                            answer = Some(Some(String::new()));
                        }
                        if ui.button("Cancel").clicked() || escape {
                            answer = Some(None);
                        }
                    }
                    PromptKind::Alert => {
                        if ui.button("OK").clicked() || enter || escape {
                            answer = Some(None);
                        }
                    }
                    PromptKind::Ask { .. } => {
                        if ui.button("OK").clicked() || enter {
                            answer = Some(Some(std::mem::take(&mut prompt.input)));
                        }
                        if ui.button("Cancel").clicked() || escape {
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
