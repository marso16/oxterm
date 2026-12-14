//! The terminal widget: emulation via `alacritty_terminal`, drawing and
//! input handling via egui.

use std::sync::mpsc as std_mpsc;

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{self, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use eframe::egui::{
    self, Align2, Color32, CursorIcon, Event, FontId, Modifiers, PointerButton, Pos2, Rect, Sense,
    Stroke, StrokeKind, Vec2,
};
use oxterm::config::Settings;
use oxterm::input::{self, Key, Mods};
use oxterm::links;

use crate::theme;

/// Space between the window edge and the character grid.
const PADDING: f32 = 10.0;
/// Longest wrapped line searched for a link, in rows.
const MAX_LINK_ROWS: i32 = 100;
/// Longest OSC 8 link followed across cells.
const MAX_LINK_CELLS: usize = 8192;

/// A link on screen: the grid cells from `start` to `end` (inclusive, in
/// reading order, possibly over several rows) and where it leads.
#[derive(Clone, Debug)]
struct Link {
    start: Point,
    end: Point,
    url: String,
}

impl Link {
    fn contains(&self, point: Point) -> bool {
        self.start <= point && point <= self.end
    }
}

/// Things the terminal wants the app to do.
pub enum Action {
    /// Bytes for the server: keystrokes, pastes, replies to terminal queries.
    Send(Vec<u8>),
    /// The grid size changed.
    Resize { cols: u16, rows: u16 },
    /// The remote program set the window title.
    Title(Option<String>),
    /// The user zoomed with Ctrl+= / Ctrl+- / Ctrl+0; the app saves it.
    FontSize(f32),
}

/// Forwards emulator events (title changes, query replies, ...) to the view.
struct Listener(std_mpsc::Sender<TermEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        let _ = self.0.send(event);
    }
}

pub struct TerminalView {
    term: Term<Listener>,
    parser: Processor,
    events: std_mpsc::Receiver<TermEvent>,
    cols: usize,
    rows: usize,
    cell: Vec2,
    font_size: f32,
    /// Fractional wheel movement carried over between frames.
    scroll_accum: f32,
    /// The link under the mouse while Ctrl is held.
    hovered_link: Option<Link>,
    scheme: &'static palette::Scheme,
    /// The search bar, while open (Ctrl+Shift+F).
    search: Option<Search>,
    /// Where the search bar was drawn last.
    search_rect: Option<Rect>,
}

/// Searching the output, scrollback included, for plain text. Lowercase
/// text matches either case; text with a capital letter matches exactly.
struct Search {
    query: String,
    /// Built from `query`; `None` while it's empty.
    regex: Option<RegexSearch>,
    /// The match last jumped to.
    current: Option<Match>,
    /// The text appears nowhere in the output.
    not_found: bool,
    /// Give the text field the keyboard on the next frame.
    focus: bool,
}

/// At most this many matches are highlighted on screen at once.
const MAX_HIGHLIGHTS: usize = 400;

/// Text on a highlighted match: dark, readable on amber and orange.
const MATCH_TEXT: Color32 = Color32::from_rgb(0x14, 0x12, 0x10);

/// A mouse-wheel event for a program that turned on mouse reporting: button
/// 64 (up) or 65 (down) at the 0-based cell `col`, `row`. SGR format
/// (`ESC [ < 64 ; col ; row M`) when the program asked for it, else the
/// original X10 format, where positions are single bytes (UTF-8 encoded in
/// UTF-8 mouse mode) and too-far cells are sent at the furthest position.
fn wheel_report(up: bool, col: usize, row: usize, mode: TermMode) -> Vec<u8> {
    let button = if up { 64 } else { 65 };
    let (x, y) = (col + 1, row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        return format!("\x1b[<{button};{x};{y}M").into_bytes();
    }
    let mut out = b"\x1b[M".to_vec();
    out.push(32 + button as u8);
    for n in [x, y] {
        if mode.contains(TermMode::UTF8_MOUSE) {
            let c = char::from_u32((32 + n.min(2015)) as u32).unwrap_or(' ');
            out.extend(c.to_string().as_bytes());
        } else {
            out.push((32 + n.min(223)) as u8);
        }
    }
    out
}

/// Search for `text` literally: escape what regular expressions treat
/// specially.
fn escape_regex(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl TerminalView {
    pub fn new(settings: &Settings) -> Self {
        let (tx, events) = std_mpsc::channel();
        let (cols, rows) = (80, 24);
        let config = term::Config {
            scrolling_history: settings.scrollback_lines,
            ..Default::default()
        };
        let term = Term::new(config, &TermSize::new(cols, rows), Listener(tx));
        Self {
            term,
            parser: Processor::new(),
            events,
            cols,
            rows,
            cell: Vec2::new(8.0, 16.0),
            font_size: settings.font_size,
            scroll_accum: 0.0,
            hovered_link: None,
            scheme: palette::named(&settings.color_scheme),
            search: None,
            search_rect: None,
        }
    }

    /// Whether `pos` is on the search bar (clicks there aren't the
    /// terminal's).
    pub fn over_search_bar(&self, pos: Pos2) -> bool {
        self.search.is_some() && self.search_rect.is_some_and(|r| r.contains(pos))
    }

    /// Open the search bar, or give it the keyboard if it's open.
    pub fn open_search(&mut self) {
        match &mut self.search {
            Some(search) => search.focus = true,
            None => {
                self.search = Some(Search {
                    query: String::new(),
                    regex: None,
                    current: None,
                    not_found: false,
                    focus: true,
                })
            }
        }
    }

    /// All tabs share one colour scheme, chosen in the settings.
    pub fn set_scheme(&mut self, name: &str) {
        self.scheme = palette::named(name);
    }

    /// Feed output from the server into the emulator.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    /// Print a local message (not from the server), e.g. "connection closed".
    pub fn print_local(&mut self, text: &str) {
        let text = text.replace('\n', "\r\n");
        self.feed(format!("\r\n\x1b[1;33m{text}\x1b[0m\r\n").as_bytes());
    }

    /// All tabs share one font size; zooming in one tab changes them all.
    pub fn set_font_size(&mut self, size: f32) {
        self.font_size = size;
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols as u16, self.rows as u16)
    }

    /// Lay out, handle input (when `focused`) and draw. Returns what the app
    /// should do next.
    pub fn show(&mut self, ui: &mut egui::Ui, focused: bool) -> Vec<Action> {
        let mut actions = Vec::new();
        let font = FontId::monospace(self.font_size);
        self.cell = ui.fonts_mut(|f| Vec2::new(f.glyph_width(&font, 'M'), f.row_height(&font)));

        let rect = ui.available_rect_before_wrap();
        let response = ui.interact(
            rect,
            ui.make_persistent_id("terminal"),
            Sense::click_and_drag(),
        );
        let grid_origin = rect.min + Vec2::splat(PADDING);

        // Fit the grid to the window.
        let inner = rect.size() - Vec2::splat(2.0 * PADDING);
        let cols = ((inner.x / self.cell.x).floor() as usize).max(term::MIN_COLUMNS);
        let rows = ((inner.y / self.cell.y).floor() as usize).max(term::MIN_SCREEN_LINES);
        if (cols, rows) != (self.cols, self.rows) {
            (self.cols, self.rows) = (cols, rows);
            self.term.resize(TermSize::new(cols, rows));
            actions.push(Action::Resize {
                cols: cols as u16,
                rows: rows as u16,
            });
        }

        if focused {
            self.handle_keyboard(ui, &mut actions);
        }
        self.handle_mouse(ui, &response, grid_origin, &mut actions);
        self.drain_events(&mut actions);

        if let Some(link) = &self.hovered_link {
            ui.set_cursor_icon(CursorIcon::PointingHand);
            // Show where it leads: an OSC 8 link's text can say anything.
            response
                .clone()
                .on_hover_text_at_pointer(format!("{}\nCtrl+click to open", link.url));
        } else if response.hovered() {
            ui.set_cursor_icon(CursorIcon::Text);
        }
        let matches = self.visible_matches();
        self.paint(ui, rect, grid_origin, &font, focused, &matches);
        self.search_bar(ui, rect);
        actions
    }

    // --------------------------------------------------------------- search

    /// The search text changed: start over from the bottom of the screen.
    fn search_changed(&mut self) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.current = None;
        search.not_found = false;
        search.regex = match search.query.is_empty() {
            true => None,
            false => RegexSearch::new(&escape_regex(&search.query)).ok(),
        };
        if search.regex.is_some() {
            self.search_step(Direction::Left);
        }
    }

    /// Jump to the next match: `Left` is older (up), `Right` newer (down).
    /// Wraps around at either end of the scrollback.
    fn search_step(&mut self, direction: Direction) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let Some(regex) = search.regex.as_mut() else {
            return;
        };
        let origin = match (&search.current, direction) {
            (Some(m), Direction::Left) => m.start().sub(&self.term, Boundary::None, 1),
            (Some(m), Direction::Right) => m.end().add(&self.term, Boundary::None, 1),
            // The first search starts at the bottom of what's on screen.
            (None, _) => {
                let offset = self.term.grid().display_offset() as i32;
                Point::new(
                    Line(self.rows as i32 - 1 - offset),
                    Column(self.cols.saturating_sub(1)),
                )
            }
        };
        let side = match direction {
            Direction::Left => Side::Right,
            Direction::Right => Side::Left,
        };
        let found = self.term.search_next(regex, origin, direction, side, None);
        search.not_found = found.is_none();
        if let Some(m) = &found {
            self.term.scroll_to_point(*m.start());
        }
        search.current = found;
    }

    /// The matches on screen, to highlight.
    fn visible_matches(&mut self) -> Vec<Match> {
        let Some(regex) = self.search.as_mut().and_then(|s| s.regex.as_mut()) else {
            return Vec::new();
        };
        let offset = self.term.grid().display_offset() as i32;
        let start = Point::new(Line(-offset), Column(0));
        let end = Point::new(
            Line(self.rows as i32 - 1 - offset),
            Column(self.cols.saturating_sub(1)),
        );
        RegexIter::new(start, end, Direction::Right, &self.term, regex)
            .take(MAX_HIGHLIGHTS)
            .collect()
    }

    /// The search bar in the top right corner of the terminal: Enter finds
    /// older matches, Shift+Enter newer ones, Esc closes it.
    fn search_bar(&mut self, ui: &egui::Ui, rect: Rect) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let (mut changed, mut step, mut close) = (false, None, false);
        let area = egui::Area::new(ui.scope_id().with("terminal-search"))
            .order(egui::Order::Foreground)
            .pivot(Align2::RIGHT_TOP)
            .fixed_pos(rect.right_top() + Vec2::new(-14.0, 8.0))
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut search.query)
                                .hint_text("Find in output")
                                .desired_width(190.0),
                        );
                        if search.focus {
                            edit.request_focus();
                            search.focus = false;
                        }
                        changed = edit.changed();
                        // A single-line field gives up the keyboard on Enter
                        // and Esc; take it back for Enter.
                        if edit.lost_focus() {
                            let (enter, escape, shift) = ui.input(|i| {
                                (
                                    i.key_pressed(egui::Key::Enter),
                                    i.key_pressed(egui::Key::Escape),
                                    i.modifiers.shift,
                                )
                            });
                            if enter {
                                step = Some(if shift {
                                    Direction::Right
                                } else {
                                    Direction::Left
                                });
                                edit.request_focus();
                            } else if escape {
                                close = true;
                            }
                        }
                        if search.not_found && !search.query.is_empty() {
                            ui.colored_label(theme::RED, "No matches");
                        }
                        let found = search.regex.is_some();
                        if ui
                            .add_enabled(found, egui::Button::new("Previous").small())
                            .on_hover_text("Older match (Enter)")
                            .clicked()
                        {
                            step = Some(Direction::Left);
                        }
                        if ui
                            .add_enabled(found, egui::Button::new("Next").small())
                            .on_hover_text("Newer match (Shift+Enter)")
                            .clicked()
                        {
                            step = Some(Direction::Right);
                        }
                        if ui
                            .add(egui::Button::new("Close").small())
                            .on_hover_text("Esc")
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            });
        self.search_rect = Some(area.response.rect);
        if close {
            self.search = None;
        } else if changed {
            self.search_changed();
        } else if let Some(direction) = step {
            self.search_step(direction);
        }
    }

    // ---------------------------------------------------------------- input

    fn handle_keyboard(&mut self, ui: &egui::Ui, actions: &mut Vec<Action>) {
        let (events, current) = ui.input(|i| (i.events.clone(), i.modifiers));
        let app_cursor = self.term.mode().contains(TermMode::APP_CURSOR);
        for event in events {
            let bytes = match event {
                // Font zoom: Ctrl+= / Ctrl++ bigger, Ctrl+- smaller, Ctrl+0 reset.
                Event::Key {
                    key:
                        key @ (egui::Key::Equals | egui::Key::Plus | egui::Key::Minus | egui::Key::Num0),
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && !modifiers.alt => {
                    let size = match key {
                        egui::Key::Minus => self.font_size - 1.0,
                        egui::Key::Num0 => Settings::DEFAULT_FONT_SIZE,
                        _ => self.font_size + 1.0,
                    };
                    self.font_size = size.clamp(Settings::MIN_FONT_SIZE, Settings::MAX_FONT_SIZE);
                    actions.push(Action::FontSize(self.font_size));
                    continue;
                }
                // Terminal shortcuts, checked before normal key handling.
                Event::Key {
                    key: egui::Key::C,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && modifiers.shift => {
                    self.copy_selection(ui);
                    None
                }
                Event::Key {
                    key: egui::Key::V,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && modifiers.shift => self.clipboard_paste(),
                Event::Key {
                    key: egui::Key::Insert,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.shift && !modifiers.ctrl => self.clipboard_paste(),
                Event::Key {
                    key: key @ (egui::Key::PageUp | egui::Key::PageDown),
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.shift && !self.term.mode().contains(TermMode::ALT_SCREEN) => {
                    // Shift+PageUp/Down scroll back through history, like PuTTY.
                    let page = if key == egui::Key::PageUp {
                        Scroll::PageUp
                    } else {
                        Scroll::PageDown
                    };
                    self.term.scroll_display(page);
                    continue;
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => key_event_bytes(key, modifiers, app_cursor),
                // Typed text. While Alt (but not AltGr = Ctrl+Alt) is held,
                // the key event above already sent ESC + key.
                Event::Text(text) if !(current.alt && !current.ctrl) => Some(text.into_bytes()),
                Event::Paste(text) => Some(self.paste_bytes(&text)),
                _ => None,
            };
            if let Some(bytes) = bytes {
                self.term.scroll_display(Scroll::Bottom);
                actions.push(Action::Send(bytes));
            }
        }
    }

    fn handle_mouse(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        origin: Pos2,
        actions: &mut Vec<Action>,
    ) {
        // Wheel: programs that asked for mouse events (vim with mouse=a,
        // htop, tmux, Claude Code...) get wheel events at the pointer. Other
        // full-screen programs (less, man...) get arrow keys, like in other
        // terminals; otherwise it scrolls the history.
        if response.hovered() {
            let lines = ui.input(|i| {
                i.events
                    .iter()
                    .filter_map(|e| match e {
                        Event::MouseWheel { unit, delta, .. } => Some(match unit {
                            egui::MouseWheelUnit::Line => delta.y,
                            egui::MouseWheelUnit::Page => delta.y * self.rows as f32,
                            egui::MouseWheelUnit::Point => delta.y / self.cell.y,
                        }),
                        _ => None,
                    })
                    .sum::<f32>()
            });
            self.scroll_accum += lines;
            let whole = self.scroll_accum.trunc() as i32;
            self.scroll_accum -= whole as f32;
            if whole != 0 {
                let mode = *self.term.mode();
                let cell = response.hover_pos().map(|pos| {
                    let rel = pos - origin;
                    let col = ((rel.x / self.cell.x).max(0.0) as usize).min(self.cols - 1);
                    let row = ((rel.y / self.cell.y).max(0.0) as usize).min(self.rows - 1);
                    (col, row)
                });
                if mode.intersects(TermMode::MOUSE_MODE)
                    && let Some((col, row)) = cell
                {
                    let one = wheel_report(whole > 0, col, row, mode);
                    actions.push(Action::Send(one.repeat(whole.unsigned_abs() as usize)));
                } else if mode.contains(TermMode::ALT_SCREEN)
                    && mode.contains(TermMode::ALTERNATE_SCROLL)
                {
                    let key = if whole > 0 { Key::Up } else { Key::Down };
                    let app_cursor = mode.contains(TermMode::APP_CURSOR);
                    let one = input::encode(key, Mods::NONE, app_cursor).unwrap_or_default();
                    actions.push(Action::Send(one.repeat(whole.unsigned_abs() as usize)));
                } else if !mode.contains(TermMode::ALT_SCREEN) {
                    self.term.scroll_display(Scroll::Delta(whole));
                }
            }
        }

        // Links: Ctrl+hover underlines them, Ctrl+click opens them in the browser.
        let ctrl = ui.input(|i| i.modifiers.ctrl);
        self.hovered_link = match response.hover_pos() {
            Some(pos) if ctrl => self.link_at(self.grid_point(pos, origin).0),
            _ => None,
        };
        if ctrl
            && response.clicked_by(PointerButton::Primary)
            && let Some(link) = &self.hovered_link
        {
            ui.ctx().open_url(egui::OpenUrl::new_tab(&link.url));
            return;
        }

        // Selection: drag to select, double-click for a word, triple-click
        // for a line. Like PuTTY, selecting copies to the clipboard.
        if let Some(pos) = response.interact_pointer_pos() {
            let (point, side) = self.grid_point(pos, origin);
            if response.triple_clicked() {
                self.term.selection = Some(Selection::new(SelectionType::Lines, point, side));
                self.copy_selection(ui);
            } else if response.double_clicked() {
                self.term.selection = Some(Selection::new(SelectionType::Semantic, point, side));
                self.copy_selection(ui);
            } else if response.drag_started_by(PointerButton::Primary) {
                self.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
            } else if response.dragged_by(PointerButton::Primary) {
                if let Some(sel) = self.term.selection.as_mut() {
                    sel.update(point, side);
                }
            } else if response.drag_stopped_by(PointerButton::Primary) {
                self.copy_selection(ui);
            } else if response.clicked_by(PointerButton::Primary) {
                self.term.selection = None;
            }
        }

        // Right-click pastes, like PuTTY.
        if response.clicked_by(PointerButton::Secondary)
            && let Some(bytes) = self.clipboard_paste()
        {
            self.term.scroll_display(Scroll::Bottom);
            actions.push(Action::Send(bytes));
        }
    }

    /// Map a screen position to a grid cell, accounting for scrollback.
    fn grid_point(&self, pos: Pos2, origin: Pos2) -> (Point, Side) {
        let rel = pos - origin;
        let col_f = (rel.x / self.cell.x).max(0.0);
        let col = (col_f as usize).min(self.cols - 1);
        let row = ((rel.y / self.cell.y).max(0.0) as usize).min(self.rows - 1);
        let side = if col_f.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        let offset = self.term.grid().display_offset() as i32;
        (Point::new(Line(row as i32 - offset), Column(col)), side)
    }

    /// The web link at a grid cell: one a program marked with OSC 8, or an
    /// address in the text, which may wrap onto following rows.
    fn link_at(&self, point: Point) -> Option<Link> {
        let grid = self.term.grid();
        let (top, bottom) = (grid.topmost_line(), grid.bottommost_line());
        let last_col = grid.columns() - 1;
        if point.line < top || point.line > bottom {
            return None;
        }

        if let Some(target) = grid[point.line][point.column].hyperlink() {
            if !links::is_openable(target.uri()) {
                return None;
            }
            let same = |p: Point| grid[p.line][p.column].hyperlink().as_ref() == Some(&target);
            let step = |p: Point, forward: bool| -> Option<Point> {
                match (forward, p.column.0) {
                    (true, c) if c < last_col => Some(Point::new(p.line, Column(c + 1))),
                    (true, _) if p.line < bottom => Some(Point::new(p.line + 1, Column(0))),
                    (false, c) if c > 0 => Some(Point::new(p.line, Column(c - 1))),
                    (false, _) if p.line > top => Some(Point::new(p.line - 1, Column(last_col))),
                    _ => None,
                }
            };
            let (mut start, mut end) = (point, point);
            for _ in 0..MAX_LINK_CELLS {
                match step(start, false) {
                    Some(p) if same(p) => start = p,
                    _ => break,
                }
            }
            for _ in 0..MAX_LINK_CELLS {
                match step(end, true) {
                    Some(p) if same(p) => end = p,
                    _ => break,
                }
            }
            return Some(Link {
                start,
                end,
                url: target.uri().to_string(),
            });
        }

        // The whole logical line: rows joined where the text wrapped.
        let wraps = |line: Line| grid[line][Column(last_col)].flags.contains(Flags::WRAPLINE);
        let mut first = point.line;
        while first > top && point.line.0 - first.0 < MAX_LINK_ROWS && wraps(first - 1) {
            first -= 1;
        }
        let mut last = point.line;
        while last < bottom && last.0 - point.line.0 < MAX_LINK_ROWS && wraps(last) {
            last += 1;
        }
        let mut chars = Vec::new();
        let mut points = Vec::new();
        for line in first.0..=last.0 {
            for col in 0..=last_col {
                let cell = &grid[Line(line)][Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                chars.push(cell.c);
                points.push(Point::new(Line(line), Column(col)));
            }
        }
        links::find_urls(&chars).into_iter().find_map(|range| {
            let mut end = points[range.end - 1];
            // A wide last character also covers the cell after it.
            if grid[end.line][end.column].flags.contains(Flags::WIDE_CHAR) {
                end.column += 1;
            }
            let link = Link {
                start: points[range.start],
                end,
                url: chars[range].iter().collect(),
            };
            link.contains(point).then_some(link)
        })
    }

    fn copy_selection(&self, ui: &egui::Ui) {
        if let Some(text) = self.term.selection_to_string().filter(|t| !t.is_empty()) {
            ui.ctx().copy_text(text);
        }
    }

    fn clipboard_paste(&self) -> Option<Vec<u8>> {
        let text = arboard::Clipboard::new().ok()?.get_text().ok()?;
        (!text.is_empty()).then(|| self.paste_bytes(&text))
    }

    /// Prepare pasted text: newlines become Enter (CR), and when the remote
    /// program asked for bracketed paste, wrap it so the program knows the
    /// text was pasted rather than typed.
    fn paste_bytes(&self, text: &str) -> Vec<u8> {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            // Strip ESC so pasted text can't end the bracket early.
            let clean: String = text.chars().filter(|&c| c != '\x1b').collect();
            format!("\x1b[200~{clean}\x1b[201~").into_bytes()
        } else {
            text.into_bytes()
        }
    }

    /// Handle requests the emulator made while processing output.
    fn drain_events(&mut self, actions: &mut Vec<Action>) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                TermEvent::PtyWrite(text) => actions.push(Action::Send(text.into_bytes())),
                TermEvent::Title(title) => actions.push(Action::Title(Some(title))),
                TermEvent::ResetTitle => actions.push(Action::Title(None)),
                TermEvent::ColorRequest(index, format) => {
                    let rgb = self.resolve_rgb(index);
                    actions.push(Action::Send(format(rgb).into_bytes()));
                }
                TermEvent::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.rows as u16,
                        num_cols: self.cols as u16,
                        cell_width: self.cell.x as u16,
                        cell_height: self.cell.y as u16,
                    };
                    actions.push(Action::Send(format(size).into_bytes()));
                }
                // OSC 52 copy: allowed by default (alacritty's `OnlyCopy`);
                // reading the clipboard from the server is never allowed.
                TermEvent::ClipboardStore(_, _) | TermEvent::ClipboardLoad(_, _) => {}
                _ => {}
            }
        }
    }

    // -------------------------------------------------------------- drawing

    fn paint(
        &self,
        ui: &egui::Ui,
        rect: Rect,
        origin: Pos2,
        font: &FontId,
        focused: bool,
        matches: &[Match],
    ) {
        let current = self.search.as_ref().and_then(|s| s.current.as_ref());
        let painter = ui.painter_at(rect);
        let default_bg = self.resolve(Color::Named(NamedColor::Background));
        painter.rect_filled(rect, 0.0, default_bg);

        let content = self.term.renderable_content();
        let offset = content.display_offset as i32;
        let cursor = content.cursor;
        let cursor_line = cursor.point.line.0 + offset;
        let selection = content.selection;
        let link = self.hovered_link.as_ref();

        for indexed in content.display_iter {
            let cell = indexed.cell;
            let flags = cell.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let line = indexed.point.line.0 + offset;
            let col = indexed.point.column.0;
            let pos = origin + Vec2::new(col as f32 * self.cell.x, line as f32 * self.cell.y);
            let width = if flags.contains(Flags::WIDE_CHAR) {
                2.0
            } else {
                1.0
            };
            let cell_rect = Rect::from_min_size(pos, Vec2::new(self.cell.x * width, self.cell.y));

            let mut fg = self.resolve_fg(cell.fg, flags);
            let mut bg = self.resolve(cell.bg);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                bg = palette::color32(self.scheme.selection);
            }
            if let Some(m) = matches.iter().find(|m| m.contains(&indexed.point)) {
                // The match jumped to in the accent colour, others in amber.
                bg = if current == Some(m) {
                    theme::ACCENT
                } else {
                    theme::AMBER
                };
                fg = MATCH_TEXT;
            }
            let is_cursor = focused
                && cursor.shape == CursorShape::Block
                && line == cursor_line
                && col == cursor.point.column.0;
            if is_cursor {
                (fg, bg) = (default_bg, self.resolve(Color::Named(NamedColor::Cursor)));
            }

            if bg != default_bg {
                painter.rect_filled(cell_rect, 0.0, bg);
            }
            if flags.contains(Flags::HIDDEN) {
                continue;
            }
            if cell.c != ' ' && cell.c != '\t' {
                let mut text = cell.c.to_string();
                if let Some(extra) = cell.zerowidth() {
                    text.extend(extra);
                }
                painter.text(pos, Align2::LEFT_TOP, text, font.clone(), fg);
            }
            if flags.intersects(Flags::ALL_UNDERLINES)
                || link.is_some_and(|l| l.contains(indexed.point))
            {
                let y = cell_rect.bottom() - 1.0;
                painter.line_segment(
                    [
                        Pos2::new(cell_rect.left(), y),
                        Pos2::new(cell_rect.right(), y),
                    ],
                    Stroke::new(1.0, fg),
                );
            }
            if flags.contains(Flags::STRIKEOUT) {
                let y = cell_rect.center().y;
                painter.line_segment(
                    [
                        Pos2::new(cell_rect.left(), y),
                        Pos2::new(cell_rect.right(), y),
                    ],
                    Stroke::new(1.0, fg),
                );
            }
        }

        // Non-block cursors, and a hollow block when the window is unfocused.
        if cursor.shape != CursorShape::Hidden && (0..self.rows as i32).contains(&cursor_line) {
            let pos = origin
                + Vec2::new(
                    cursor.point.column.0 as f32 * self.cell.x,
                    cursor_line as f32 * self.cell.y,
                );
            let r = Rect::from_min_size(pos, self.cell);
            let color = self.resolve(Color::Named(NamedColor::Cursor));
            match cursor.shape {
                CursorShape::Block if focused => {} // drawn with the cell
                CursorShape::Underline => {
                    painter.rect_filled(
                        Rect::from_min_max(Pos2::new(r.left(), r.bottom() - 2.0), r.max),
                        0.0,
                        color,
                    );
                }
                CursorShape::Beam => {
                    painter.rect_filled(
                        Rect::from_min_max(r.min, Pos2::new(r.left() + 2.0, r.bottom())),
                        0.0,
                        color,
                    );
                }
                _ => {
                    painter.rect_stroke(r, 0.0, Stroke::new(1.0, color), StrokeKind::Inside);
                }
            }
        }
    }

    /// Foreground colour, with bold brightening the 8 basic colours and dim
    /// darkening, as xterm and PuTTY do.
    fn resolve_fg(&self, color: Color, flags: Flags) -> Color32 {
        let color = match color {
            Color::Named(n) if flags.contains(Flags::BOLD) && (n as usize) < 8 => {
                Color::Indexed(n as u8 + 8)
            }
            Color::Indexed(i) if flags.contains(Flags::BOLD) && i < 8 => Color::Indexed(i + 8),
            other => other,
        };
        let c = self.resolve(color);
        if flags.contains(Flags::DIM) {
            c.gamma_multiply(0.66)
        } else {
            c
        }
    }

    fn resolve(&self, color: Color) -> Color32 {
        let rgb = match color {
            Color::Spec(rgb) => rgb,
            Color::Named(n) => self.resolve_rgb(n as usize),
            Color::Indexed(i) => self.resolve_rgb(i as usize),
        };
        Color32::from_rgb(rgb.r, rgb.g, rgb.b)
    }

    /// A palette entry, honouring colours the remote program changed (OSC 4/10/11).
    fn resolve_rgb(&self, index: usize) -> Rgb {
        self.term.colors()[index].unwrap_or_else(|| palette::color(self.scheme, index))
    }
}

/// Convert an egui key press into terminal bytes. Plain printable keys are
/// left to `Event::Text`, which knows the keyboard layout.
fn key_event_bytes(key: egui::Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    use egui::Key as K;
    // On Windows, AltGr arrives as Ctrl+Alt; its characters come as text.
    let altgr = m.ctrl && m.alt;
    let mods = Mods {
        shift: m.shift,
        ctrl: m.ctrl,
        alt: m.alt,
    };
    let special = match key {
        K::Enter => Some(Key::Enter),
        K::Tab => Some(Key::Tab),
        K::Backspace => Some(Key::Backspace),
        K::Escape => Some(Key::Escape),
        K::ArrowUp => Some(Key::Up),
        K::ArrowDown => Some(Key::Down),
        K::ArrowLeft => Some(Key::Left),
        K::ArrowRight => Some(Key::Right),
        K::Home => Some(Key::Home),
        K::End => Some(Key::End),
        K::Insert => Some(Key::Insert),
        K::Delete => Some(Key::Delete),
        K::PageUp => Some(Key::PageUp),
        K::PageDown => Some(Key::PageDown),
        K::F1 => Some(Key::F(1)),
        K::F2 => Some(Key::F(2)),
        K::F3 => Some(Key::F(3)),
        K::F4 => Some(Key::F(4)),
        K::F5 => Some(Key::F(5)),
        K::F6 => Some(Key::F(6)),
        K::F7 => Some(Key::F(7)),
        K::F8 => Some(Key::F(8)),
        K::F9 => Some(Key::F(9)),
        K::F10 => Some(Key::F(10)),
        K::F11 => Some(Key::F(11)),
        K::F12 => Some(Key::F(12)),
        _ => None,
    };
    if let Some(k) = special {
        return input::encode(k, mods, app_cursor);
    }

    // Ctrl+key and Alt+key produce no text event, so encode them here.
    if !(m.ctrl || m.alt) || altgr {
        return None;
    }
    let c = key_char(key)?;
    let c = if m.shift && !m.ctrl {
        c.to_ascii_uppercase()
    } else {
        c
    };
    input::encode(Key::Char(c), mods, app_cursor)
}

/// The character on a key, for Ctrl/Alt combinations.
fn key_char(key: egui::Key) -> Option<char> {
    let name = key.symbol_or_name();
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c.to_ascii_lowercase()),
        _ if key == egui::Key::Space => Some(' '),
        _ => None,
    }
}

/// Colour schemes: xterm's layout (16 colours, the 6x6x6 cube, greys) with
/// each scheme's own basic colours, background, cursor and selection.
pub mod palette {
    use alacritty_terminal::vte::ansi::{NamedColor, Rgb};
    use eframe::egui::Color32;

    const fn rgb(hex: u32) -> Rgb {
        Rgb {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
        }
    }

    const fn ansi(hex: [u32; 16]) -> [Rgb; 16] {
        let mut out = [rgb(0); 16];
        let mut i = 0;
        while i < 16 {
            out[i] = rgb(hex[i]);
            i += 1;
        }
        out
    }

    pub struct Scheme {
        pub name: &'static str,
        /// Black, red, green, yellow, blue, magenta, cyan, white, then the
        /// bright versions.
        pub ansi: [Rgb; 16],
        pub foreground: Rgb,
        pub background: Rgb,
        pub cursor: Rgb,
        pub selection: Rgb,
    }

    /// The first is the default.
    pub static SCHEMES: [Scheme; 7] = [
        // Oxterm's own: softened colours of even brightness on the
        // interface's background, with the accent as the cursor.
        Scheme {
            name: "Oxide",
            ansi: ansi([
                0x1f242c, 0xf0716b, 0x8fd17a, 0xf2c46d, 0x6aa7f5, 0xc98af0, 0x5cc8d6, 0xc9ced6,
                0x555e6e, 0xff8f87, 0xa9e891, 0xffd88a, 0x8fc0ff, 0xdcaaff, 0x7fe0ea, 0xf3f5f8,
            ]),
            foreground: rgb(0xd8dce2),
            background: rgb(0x0f1115),
            cursor: rgb(0xff8a4c),
            selection: rgb(0x2c3a55),
        },
        // The plain colours of classic terminals: black background, VGA palette.
        Scheme {
            name: "Classic",
            ansi: ansi([
                0x000000, 0xbb0000, 0x00bb00, 0xbbbb00, 0x0000bb, 0xbb00bb, 0x00bbbb, 0xbbbbbb,
                0x555555, 0xff5555, 0x55ff55, 0xffff55, 0x5555ff, 0xff55ff, 0x55ffff, 0xffffff,
            ]),
            foreground: rgb(0xbbbbbb),
            background: rgb(0x000000),
            cursor: rgb(0x00ff00),
            selection: rgb(0x3a3a5a),
        },
        Scheme {
            name: "Dracula",
            ansi: ansi([
                0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
                0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
            ]),
            foreground: rgb(0xf8f8f2),
            background: rgb(0x282a36),
            cursor: rgb(0xf8f8f2),
            selection: rgb(0x44475a),
        },
        Scheme {
            name: "Gruvbox Dark",
            ansi: ansi([
                0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
                0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
            ]),
            foreground: rgb(0xebdbb2),
            background: rgb(0x282828),
            cursor: rgb(0xebdbb2),
            selection: rgb(0x504945),
        },
        Scheme {
            name: "Nord",
            ansi: ansi([
                0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
                0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
            ]),
            foreground: rgb(0xd8dee9),
            background: rgb(0x2e3440),
            cursor: rgb(0xd8dee9),
            selection: rgb(0x434c5e),
        },
        Scheme {
            name: "Solarized Dark",
            ansi: SOLARIZED,
            foreground: rgb(0x839496),
            background: rgb(0x002b36),
            cursor: rgb(0x93a1a1),
            selection: rgb(0x073642),
        },
        Scheme {
            name: "Solarized Light",
            ansi: SOLARIZED,
            foreground: rgb(0x657b83),
            background: rgb(0xfdf6e3),
            cursor: rgb(0x586e75),
            selection: rgb(0xeee8d5),
        },
    ];

    const SOLARIZED: [Rgb; 16] = ansi([
        0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5, 0x002b36,
        0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
    ]);

    /// The scheme called `name`; the default for an empty or unknown name.
    pub fn named(name: &str) -> &'static Scheme {
        SCHEMES
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name.trim()))
            .unwrap_or(&SCHEMES[0])
    }

    pub fn color32(c: Rgb) -> Color32 {
        Color32::from_rgb(c.r, c.g, c.b)
    }

    /// Colour for a palette index: 0-15 ANSI, 16-231 the 6x6x6 colour
    /// cube, 232-255 greys, then the named special colours.
    pub fn color(scheme: &Scheme, index: usize) -> Rgb {
        match index {
            0..16 => scheme.ansi[index],
            16..232 => {
                let i = index - 16;
                let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
                Rgb {
                    r: level(i / 36),
                    g: level((i / 6) % 6),
                    b: level(i % 6),
                }
            }
            232..256 => {
                let v = (8 + (index - 232) * 10) as u8;
                Rgb { r: v, g: v, b: v }
            }
            i if i == NamedColor::Foreground as usize => scheme.foreground,
            i if i == NamedColor::Background as usize => scheme.background,
            i if i == NamedColor::Cursor as usize => scheme.cursor,
            i if i == NamedColor::BrightForeground as usize => scheme.ansi[15],
            i if i == NamedColor::DimForeground as usize => dim(scheme.foreground),
            // DimBlack..DimWhite follow Cursor in order.
            i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
                dim(scheme.ansi[i - NamedColor::DimBlack as usize])
            }
            _ => scheme.foreground,
        }
    }

    fn dim(c: Rgb) -> Rgb {
        Rgb {
            r: (c.r as u16 * 2 / 3) as u8,
            g: (c.g as u16 * 2 / 3) as u8,
            b: (c.b as u16 * 2 / 3) as u8,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cube_and_greys_match_xterm() {
            let default = |i| color(&SCHEMES[0], i);
            assert_eq!(default(16), Rgb { r: 0, g: 0, b: 0 });
            assert_eq!(default(196), Rgb { r: 255, g: 0, b: 0 });
            assert_eq!(
                default(231),
                Rgb {
                    r: 255,
                    g: 255,
                    b: 255
                }
            );
            assert_eq!(default(232), Rgb { r: 8, g: 8, b: 8 });
            assert_eq!(
                default(255),
                Rgb {
                    r: 238,
                    g: 238,
                    b: 238
                }
            );
        }

        #[test]
        fn schemes_are_found_by_name() {
            assert_eq!(named("dracula").name, "Dracula");
            assert_eq!(named("").name, "Oxide");
            assert_eq!(named("no such scheme").name, "Oxide");
            let names: Vec<_> = SCHEMES.iter().map(|s| s.name.to_lowercase()).collect();
            let mut unique = names.clone();
            unique.dedup();
            assert_eq!(names, unique);
        }
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn view_with(text: &str) -> TerminalView {
        let mut view = TerminalView::new(&Settings::default());
        view.feed(text.as_bytes());
        view
    }

    fn find(view: &mut TerminalView, query: &str) -> Option<Match> {
        view.open_search();
        view.search.as_mut().unwrap().query = query.into();
        view.search_changed();
        view.search.as_ref().unwrap().current.clone()
    }

    #[test]
    fn finds_plain_text_in_the_scrollback() {
        let mut text = String::from("needle (1) a.b here\r\n");
        for i in 0..100 {
            text += &format!("line {i}\r\n");
        }
        let mut view = view_with(&text);

        // Regex characters are taken literally.
        let m = find(&mut view, "needle (1)").expect("found in the scrollback");
        assert_eq!(m.start().column, Column(0));
        assert!(m.start().line < Line(0), "above the screen");
        assert!(view.term.grid().display_offset() > 0, "scrolled to it");
        assert!(find(&mut view, "a.b").is_some());
        assert!(find(&mut view, "a+b").is_none());
        assert!(view.search.as_ref().unwrap().not_found);

        // Lowercase matches any case; a capital letter makes it exact.
        assert!(find(&mut view, "NEEDLE").is_none());
        assert!(find(&mut view, "Needle").is_none());
        assert!(find(&mut view, "needle").is_some());
    }

    #[test]
    fn steps_through_matches_and_wraps() {
        let mut view = view_with("x one\r\nx two\r\nx three\r\n");
        let newest = find(&mut view, "x ").unwrap();
        view.search_step(Direction::Left);
        let middle = view.search.as_ref().unwrap().current.clone().unwrap();
        assert!(middle.start().line < newest.start().line, "Enter goes up");
        view.search_step(Direction::Left);
        view.search_step(Direction::Left);
        let wrapped = view.search.as_ref().unwrap().current.clone().unwrap();
        assert_eq!(wrapped, newest, "past the oldest, back to the newest");
        view.search_step(Direction::Right);
        let oldest = view.search.as_ref().unwrap().current.clone().unwrap();
        assert!(
            oldest.start().line < middle.start().line,
            "and down wraps too"
        );
    }

    #[test]
    fn escapes_regex_characters() {
        assert_eq!(escape_regex("a.b"), r"a\.b");
        assert_eq!(escape_regex("(x)|[y]"), r"\(x\)\|\[y\]");
        assert_eq!(escape_regex("plain words"), "plain words");
        assert!(RegexSearch::new(&escape_regex(r"\d+ $HOME ~/x #1 a-b & {}")).is_ok());
    }
}

#[cfg(test)]
mod mouse_tests {
    use super::*;

    #[test]
    fn wheel_reports() {
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(wheel_report(true, 0, 0, sgr), b"\x1b[<64;1;1M");
        assert_eq!(wheel_report(false, 9, 4, sgr), b"\x1b[<65;10;5M");
        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(wheel_report(true, 9, 4, x10), b"\x1b[M`*%");
        // Beyond column 223 X10 can't say where; the last position is sent.
        assert_eq!(wheel_report(false, 400, 0, x10), b"\x1b[Ma\xff!");
        let utf8 = x10 | TermMode::UTF8_MOUSE;
        assert_eq!(
            wheel_report(true, 299, 0, utf8),
            [b"\x1b[M`".as_slice(), "\u{14c}".as_bytes(), b"!"].concat()
        );
    }

    #[test]
    fn programs_asking_for_the_mouse_get_wheel_events() {
        let mut view = TerminalView::new(&Settings::default());
        // Full screen with alternate scroll (as most programs start), then
        // SGR mouse reporting turned on.
        view.feed(b"\x1b[?1049h\x1b[?1007h\x1b[?1000h\x1b[?1006h");
        let mode = *view.term.mode();
        assert!(mode.intersects(TermMode::MOUSE_MODE));
        assert!(mode.contains(TermMode::SGR_MOUSE));
        // Turned off again: back to arrow keys.
        view.feed(b"\x1b[?1000l");
        assert!(!view.term.mode().intersects(TermMode::MOUSE_MODE));
    }
}
