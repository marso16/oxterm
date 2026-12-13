//! The application: a connection form, then a terminal window with login
//! dialogs and a status bar.

use std::collections::VecDeque;
use std::path::PathBuf;

use eframe::egui::{self, Align2, Color32, Key, RichText, ViewportCommand};

use crate::session::{ConnectParams, FromServer, PromptKind, PromptRequest, Session, ToServer};
use crate::terminal::{Action, TerminalView};

const APP_NAME: &str = "Oxterm";

pub struct OxtermApp {
    rt: tokio::runtime::Handle,
    screen: Screen,
    /// Last title sent to the window, to avoid re-sending it every frame.
    shown_title: String,
}

enum Screen {
    Connect(ConnectForm),
    Terminal(Box<TerminalScreen>),
}

impl OxtermApp {
    /// Start with a session if the command line named a destination,
    /// otherwise with the connection form (showing `error`, if any).
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        rt: tokio::runtime::Handle,
        start: Result<Option<ConnectParams>, String>,
    ) -> Self {
        let screen = match start {
            Ok(Some(params)) => {
                Screen::Terminal(Box::new(TerminalScreen::start(params, &rt, &cc.egui_ctx)))
            }
            Ok(None) => Screen::Connect(ConnectForm::default()),
            Err(error) => Screen::Connect(ConnectForm {
                error: Some(error),
                ..Default::default()
            }),
        };
        Self {
            rt,
            screen,
            shown_title: String::new(),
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
        let mut next = None;
        let title = match &mut self.screen {
            Screen::Connect(form) => {
                enable_paste_in_text_fields(&ctx);
                if let Some(params) = form.show(ui) {
                    next = Some(Screen::Terminal(Box::new(TerminalScreen::start(
                        params, &self.rt, &ctx,
                    ))));
                }
                APP_NAME.to_string()
            }
            Screen::Terminal(term) => {
                match term.show(ui, &self.rt) {
                    Some(TerminalExit::NewConnection) => {
                        next = Some(Screen::Connect(ConnectForm::from_params(
                            &term.session.params,
                        )));
                    }
                    None => {}
                }
                term.title()
            }
        };
        if let Some(screen) = next {
            self.screen = screen;
        }
        self.set_title(&ctx, title);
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

// ------------------------------------------------------------ connect form

#[derive(Default)]
struct ConnectForm {
    host: String,
    port: String,
    user: String,
    identity: String,
    error: Option<String>,
    focused_once: bool,
}

impl ConnectForm {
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
            ..Default::default()
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) -> Option<ConnectParams> {
        let mut submit = false;
        egui::CentralPanel::default().show(ui, |ui| {
            // Everything stacks in one centred column.
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.heading(RichText::new(APP_NAME).size(28.0).strong());
                ui.label("SSH client");
                ui.add_space(16.0);

                // Centre the fixed-width box (vertical_centered only centres simple widgets).
                const FORM_WIDTH: f32 = 400.0;
                let pad = ((ui.available_width() - FORM_WIDTH) / 2.0).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(FORM_WIDTH);
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            egui::Grid::new("connect")
                                .num_columns(2)
                                .spacing([12.0, 8.0])
                                .show(ui, |ui| {
                                    ui.label("Host");
                                    let host = ui.add(
                                        egui::TextEdit::singleline(&mut self.host)
                                            .hint_text("example.com or 192.0.2.10")
                                            .desired_width(280.0),
                                    );
                                    if !self.focused_once {
                                        host.request_focus();
                                        self.focused_once = true;
                                    }
                                    ui.end_row();

                                    ui.label("Port");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.port)
                                            .hint_text("22")
                                            .desired_width(80.0),
                                    );
                                    ui.end_row();

                                    ui.label("User");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.user)
                                            .hint_text("ubuntu")
                                            .desired_width(280.0),
                                    );
                                    ui.end_row();

                                    ui.label("Private key");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.identity)
                                            .hint_text("optional; default: ~/.ssh/id_*")
                                            .desired_width(280.0),
                                    );
                                    ui.end_row();
                                });
                        });
                    });
                });

                ui.add_space(12.0);
                submit |= ui
                    .add(egui::Button::new("Connect").min_size(egui::vec2(120.0, 28.0)))
                    .clicked();
                if let Some(error) = &self.error {
                    ui.add_space(8.0);
                    ui.colored_label(Color32::from_rgb(0xff, 0x6b, 0x5e), error);
                }
            });
        });

        submit |= ui.input(|i| i.key_pressed(Key::Enter));
        if !submit {
            return None;
        }
        match self.params() {
            Ok(p) => Some(p),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    fn params(&self) -> Result<ConnectParams, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err("Enter a host name.".into());
        }
        let port = match self.port.trim() {
            "" => 22,
            p => p
                .parse()
                .map_err(|_| format!("'{p}' is not a valid port."))?,
        };
        let user = self.user.trim();
        if user.is_empty() {
            return Err("Enter a user name.".into());
        }
        let identity = self.identity.trim().trim_matches('"');
        Ok(ConnectParams {
            host: host.to_string(),
            port,
            user: user.to_string(),
            identity: (!identity.is_empty()).then(|| PathBuf::from(identity)),
        })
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
    fn start(params: ConnectParams, rt: &tokio::runtime::Handle, ctx: &egui::Context) -> Self {
        let mut view = TerminalView::new();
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

    fn show(&mut self, ui: &mut egui::Ui, rt: &tokio::runtime::Handle) -> Option<TerminalExit> {
        let ctx = ui.ctx().clone();
        self.poll_session();

        let mut exit = None;
        let mut reconnect = false;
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
            }
        }

        if !self.prompts.is_empty() {
            enable_paste_in_text_fields(&ctx);
            self.show_prompt(&ctx);
        }
        if reconnect {
            self.restart(rt, &ctx);
        }
        exit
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
