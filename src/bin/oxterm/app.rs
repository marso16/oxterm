//! The application: the session manager, then a terminal window with login
//! dialogs and a status bar.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, Key, RichText, ViewportCommand};
use oxterm::config::{ConfigStore, Settings};

use crate::launcher::Launcher;
use crate::session::{ConnectParams, FromServer, PromptKind, PromptRequest, Session, ToServer};
use crate::terminal::{Action, TerminalView};

const APP_NAME: &str = "Oxterm";
/// Settings are saved this long after the last change (zoom, resize, ...),
/// so dragging a slider or a window edge doesn't rewrite the file constantly.
const SAVE_DELAY: Duration = Duration::from_secs(1);

pub struct OxtermApp {
    rt: tokio::runtime::Handle,
    screen: Screen,
    store: ConfigStore,
    /// Live settings; written to the store after `SAVE_DELAY`.
    settings: Settings,
    settings_changed_at: Option<Instant>,
    /// Last title sent to the window, to avoid re-sending it every frame.
    shown_title: String,
}

enum Screen {
    Launcher(Box<Launcher>),
    Terminal(Box<TerminalScreen>),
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
        let screen = match start {
            Ok(Some(params)) => Screen::Terminal(Box::new(TerminalScreen::start(
                params,
                &rt,
                &cc.egui_ctx,
                &settings,
            ))),
            Ok(None) => Screen::Launcher(Box::new(Launcher::new(None))),
            Err(error) => Screen::Launcher(Box::new(Launcher::new(Some(error)))),
        };
        Self {
            rt,
            screen,
            store,
            settings,
            settings_changed_at: None,
            shown_title: String::new(),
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
}

impl eframe::App for OxtermApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.track_window_size(&ctx);

        let mut next = None;
        let mut changed = false;
        let title = match &mut self.screen {
            Screen::Launcher(launcher) => {
                enable_paste_in_text_fields(&ctx);
                let (connect, settings_changed) =
                    launcher.show(ui, &mut self.store, &mut self.settings);
                changed = settings_changed;
                if let Some(params) = connect {
                    next = Some(Screen::Terminal(Box::new(TerminalScreen::start(
                        params,
                        &self.rt,
                        &ctx,
                        &self.settings,
                    ))));
                }
                APP_NAME.to_string()
            }
            Screen::Terminal(term) => {
                let (exit, font_size) = term.show(ui, &self.rt);
                if let Some(size) = font_size {
                    self.settings.font_size = size;
                    changed = true;
                }
                if let Some(TerminalExit::NewConnection) = exit {
                    next = Some(Screen::Launcher(Box::new(Launcher::from_params(
                        &term.session.params,
                        &self.store,
                    ))));
                }
                term.title()
            }
        };
        if changed {
            self.settings_changed();
        }
        if let Some(screen) = next {
            self.screen = screen;
        }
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

enum State {
    Connecting(String),
    Connected,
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
        }
    }

    fn restart(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        let params = self.session.params.clone();
        self.view
            .print_local(&format!("Reconnecting to {}…", params.label()));
        self.session = Session::start(params, rt, ctx.clone());
        // Tell the new session the current size before it opens the shell.
        let (cols, rows) = self.view.size();
        self.session.send(ToServer::Resize { cols, rows });
        self.state = State::Connecting("Reconnecting…".into());
        self.prompts.clear();
    }

    fn title(&self) -> String {
        let label = self.session.params.label();
        match (&self.state, &self.remote_title) {
            (State::Closed(_), _) => format!("{label} (closed) — {APP_NAME}"),
            (_, Some(t)) if !t.is_empty() => format!("{t} — {APP_NAME}"),
            _ => format!("{label} — {APP_NAME}"),
        }
    }

    /// Returns how the user left the screen (if they did) and a new font size
    /// if they zoomed.
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        rt: &tokio::runtime::Handle,
    ) -> (Option<TerminalExit>, Option<f32>) {
        let ctx = ui.ctx().clone();
        self.poll_session();

        let mut exit = None;
        let mut reconnect = false;
        let mut font_size = None;
        if !matches!(self.state, State::Connected) {
            egui::Panel::bottom("status").show(ui, |ui| {
                ui.horizontal(|ui| match &self.state {
                    State::Connecting(status) => {
                        ui.spinner();
                        ui.label(status);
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
        let typing = self.prompts.is_empty() && matches!(self.state, State::Connected);
        let actions = egui::CentralPanel::no_frame()
            .show(ui, |ui| self.view.show(ui, typing && window_focused))
            .inner;

        for action in actions {
            match action {
                Action::Send(bytes) if typing => self.session.send(ToServer::Input(bytes)),
                Action::Send(_) => {}
                Action::Resize { cols, rows } => self.session.send(ToServer::Resize { cols, rows }),
                Action::Title(title) => self.remote_title = title,
                Action::FontSize(size) => font_size = Some(size),
            }
        }

        if !self.prompts.is_empty() {
            enable_paste_in_text_fields(&ctx);
            self.show_prompt(&ctx);
        }
        if reconnect {
            self.restart(rt, &ctx);
        }
        (exit, font_size)
    }

    fn poll_session(&mut self) {
        for msg in self.session.poll() {
            match msg {
                FromServer::Status(status) => self.state = State::Connecting(status),
                FromServer::Connected => self.state = State::Connected,
                FromServer::Output(bytes) => self.view.feed(&bytes),
                FromServer::Prompt(request) => self.prompts.push_back(ActivePrompt {
                    request,
                    input: String::new(),
                    focused_once: false,
                }),
                FromServer::Closed(result) => {
                    let reason = match result {
                        Ok(Some(code)) => format!("Session ended (exit status {code})."),
                        Ok(None) => "Session ended.".to_string(),
                        Err(e) => format!("Connection failed: {e}"),
                    };
                    self.view.print_local(&reason);
                    self.state = State::Closed(reason);
                    self.prompts.clear();
                }
            }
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
