//! Oxterm's look: a dark, quiet interface that lets the terminal lead, with
//! an "oxide" orange accent taken from the name.
//!
//! Nothing here adds to the program's size: fonts come from the operating
//! system when it has good ones (Segoe UI and Cascadia Mono on Windows), the
//! icon and logo are drawn in code, and everything else is egui styling.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, IconData, Margin,
    Pos2, Rect, RichText, Shadow, Stroke, TextStyle, Vec2, epaint::PathStroke,
};

// ------------------------------------------------------------------ palette

/// The terminal's background; also the active tab, so the two read as one.
pub const BG: Color32 = Color32::from_rgb(0x0f, 0x11, 0x15);
/// Behind the tabs: the darkest part of the window.
pub const CHROME: Color32 = Color32::from_rgb(0x0a, 0x0c, 0x0f);
/// Sidebar, status bar and dialogs.
pub const SURFACE: Color32 = Color32::from_rgb(0x15, 0x18, 0x1e);
/// Cards and inactive buttons on a surface.
pub const RAISED: Color32 = Color32::from_rgb(0x1c, 0x20, 0x28);
pub const HOVER: Color32 = Color32::from_rgb(0x25, 0x2a, 0x34);
pub const BORDER: Color32 = Color32::from_rgb(0x2a, 0x30, 0x3b);

pub const TEXT: Color32 = Color32::from_rgb(0xd8, 0xdc, 0xe2);
pub const TEXT_STRONG: Color32 = Color32::from_rgb(0xf3, 0xf5, 0xf8);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x8b, 0x94, 0xa3);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(0x5d, 0x66, 0x74);

pub const ACCENT: Color32 = Color32::from_rgb(0xff, 0x8a, 0x4c);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0xff, 0xa0, 0x6c);
/// The accent, quietly: selected rows, focus rings.
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0x3a, 0x26, 0x1d);

pub const GREEN: Color32 = Color32::from_rgb(0x7f, 0xd8, 0x8f);
pub const AMBER: Color32 = Color32::from_rgb(0xf2, 0xc4, 0x6d);
pub const RED: Color32 = Color32::from_rgb(0xff, 0x6b, 0x6b);
pub const BLUE: Color32 = Color32::from_rgb(0x6f, 0xb8, 0xff);

pub const RADIUS: u8 = 6;

// ---------------------------------------------------------------- applying

/// Install the theme and fonts. Call once at start-up.
/// `font` is the terminal font's name from the settings (empty: automatic).
pub fn apply(ctx: &egui::Context, font: &str) {
    install_fonts(ctx, font);
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, style);
}

fn style(style: &mut egui::Style) {
    use TextStyle::*;
    style.text_styles = [
        (Heading, FontId::proportional(21.0)),
        (Body, FontId::proportional(14.0)),
        (Button, FontId::proportional(14.0)),
        (Small, FontId::proportional(11.5)),
        (Monospace, FontId::monospace(13.0)),
    ]
    .into();

    let s = &mut style.spacing;
    s.item_spacing = Vec2::new(8.0, 7.0);
    s.button_padding = Vec2::new(12.0, 5.0);
    s.interact_size.y = 28.0;
    s.window_margin = Margin::same(18);
    s.menu_margin = Margin::same(6);
    s.indent = 14.0;
    s.text_edit_width = 260.0;

    let v = &mut style.visuals;
    v.dark_mode = true;
    v.panel_fill = SURFACE;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = Shadow {
        offset: [0, 10],
        blur: 32,
        spread: 0,
        color: Color32::from_black_alpha(140),
    };
    v.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    v.extreme_bg_color = BG; // text fields
    v.faint_bg_color = RAISED;
    v.hyperlink_color = BLUE;
    v.warn_fg_color = AMBER;
    v.error_fg_color = RED;
    v.selection.bg_fill = ACCENT_SOFT;
    v.selection.stroke = Stroke::new(1.0, ACCENT_HOVER);
    v.text_cursor.stroke = Stroke::new(2.0, ACCENT);
    v.indent_has_left_vline = false;
    v.slider_trailing_fill = true;
    v.collapsing_header_frame = false;

    let radius = CornerRadius::same(RADIUS);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = RAISED;
    w.inactive.weak_bg_fill = RAISED;
    w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    w.inactive.corner_radius = radius;

    w.hovered.bg_fill = HOVER;
    w.hovered.weak_bg_fill = HOVER;
    w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3a, 0x42, 0x50));
    w.hovered.fg_stroke = Stroke::new(1.5, TEXT_STRONG);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = Color32::from_rgb(0x2e, 0x35, 0x41);
    w.active.weak_bg_fill = Color32::from_rgb(0x2e, 0x35, 0x41);
    w.active.bg_stroke = Stroke::new(1.0, ACCENT);
    w.active.fg_stroke = Stroke::new(1.5, TEXT_STRONG);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;

    w.open = w.active;
}

/// Monospace fonts that may be installed, by name and file. Fonts are read
/// from the system at start-up, never bundled, so the exe stays small.
const MONO_FONTS: [(&str, &[&str]); 10] = [
    ("Cascadia Mono", &["CascadiaMono.ttf"]),
    ("Cascadia Code", &["CascadiaCode.ttf"]),
    ("Consolas", &["consola.ttf"]),
    ("Lucida Console", &["lucon.ttf"]),
    ("Courier New", &["cour.ttf"]),
    (
        "JetBrains Mono",
        &["JetBrainsMono-Regular.ttf", "JetBrainsMono[wght].ttf"],
    ),
    ("Fira Code", &["FiraCode-Regular.ttf", "FiraCode[wght].ttf"]),
    ("Source Code Pro", &["SourceCodePro-Regular.ttf"]),
    ("Hack", &["Hack-Regular.ttf"]),
    ("DejaVu Sans Mono", &["DejaVuSansMono.ttf"]),
];

/// Used when no font is chosen, in this order.
const AUTO_FONTS: [&str; 2] = ["Cascadia Mono", "Consolas"];

/// The installed monospace fonts, for the font list in the settings.
/// Looked up once; fonts installed while Oxterm runs show after a restart.
pub fn available_fonts() -> &'static [&'static str] {
    static FONTS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| {
        MONO_FONTS
            .iter()
            .filter(|(_, files)| font_file(files).is_some())
            .map(|(name, _)| *name)
            .collect()
    })
}

/// The first of `files` found in the system or per-user font folder.
fn font_file(files: &[&str]) -> Option<std::path::PathBuf> {
    font_dirs()
        .iter()
        .flat_map(|d| files.iter().map(move |f| d.join(f)))
        .find(|p| p.is_file())
}

/// Switch the terminal font, e.g. after it was changed in the settings.
pub fn set_terminal_font(ctx: &egui::Context, font: &str) {
    install_fonts(ctx, font);
}

/// Prefer the system's own fonts when they're installed; egui's built-in
/// fonts stay behind them for anything they lack (symbols, other scripts).
fn install_fonts(ctx: &egui::Context, mono: &str) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, family: FontFamily, candidates: &[std::path::PathBuf]| {
        if let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) {
            fonts
                .font_data
                .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.into());
        }
    };
    let ui_font: Vec<_> = font_file(&["segoeui.ttf"]).into_iter().collect();
    add("ui", FontFamily::Proportional, &ui_font);
    // The chosen font if it's installed, else the automatic choice.
    let wanted = MONO_FONTS
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(mono.trim()))
        .chain(
            MONO_FONTS
                .iter()
                .filter(|(name, _)| AUTO_FONTS.contains(name)),
        );
    let mono_font: Vec<_> = wanted
        .filter_map(|(_, files)| font_file(files))
        .take(1)
        .collect();
    add("mono", FontFamily::Monospace, &mono_font);
    ctx.set_fonts(fonts);
}

/// Where fonts are installed: for everyone, and (since Windows 10 1809) for
/// the current user only.
fn font_dirs() -> Vec<std::path::PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    dirs.push(std::path::PathBuf::from(windir).join("Fonts"));
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(
            std::path::PathBuf::from(local)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts"),
        );
    }
    dirs
}

// ----------------------------------------------------------------- widgets

/// The main action on a screen: filled with the accent.
pub fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(CHROME).strong())
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(96.0, 30.0))
}

/// A destructive action, e.g. deleting or disconnecting.
pub fn danger_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(TEXT_STRONG).strong())
        .fill(Color32::from_rgb(0xb8, 0x3f, 0x3f))
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(80.0, 30.0))
}

pub fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(text).min_size(Vec2::new(72.0, 30.0))
}

/// A frameless button for toolbars and the tab strip.
pub fn ghost_button(text: impl Into<egui::WidgetText>) -> egui::Button<'static> {
    egui::Button::new(text).frame_when_inactive(false)
}

/// A rounded block that groups related controls.
pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
}

/// A small, spaced-out caption above a group: "SAVED SESSIONS".
pub fn caption(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .size(10.5)
            .color(TEXT_FAINT)
            .strong(),
    );
}

/// A coloured line of feedback ("Saved", an error) with a dot in front.
pub fn notice(ui: &mut egui::Ui, is_error: bool, text: &str) {
    let color = if is_error { RED } else { GREEN };
    egui::Frame::new()
        .fill(color.gamma_multiply(0.10))
        .corner_radius(CornerRadius::same(RADIUS))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 3.5, color);
                ui.label(RichText::new(text).color(color));
            });
        });
}

/// A status dot; `hollow` for something that isn't running.
pub fn dot(painter: &egui::Painter, center: Pos2, color: Color32, hollow: bool) {
    if hollow {
        painter.circle_stroke(center, 3.5, Stroke::new(1.2, color));
    } else {
        painter.circle_filled(center, 3.5, color);
        painter.circle_filled(center, 6.0, color.gamma_multiply(0.18));
    }
}

/// The Oxterm mark: a prompt chevron and cursor, `❯_`, in a rounded square.
pub fn logo(painter: &egui::Painter, rect: Rect) {
    let r = (rect.width() * 0.24) as u8;
    painter.rect_filled(rect, CornerRadius::same(r), ACCENT);
    let s = rect.width();
    let at = |x: f32, y: f32| rect.min + Vec2::new(x * s, y * s);
    let stroke = PathStroke::new(s * 0.11, CHROME);
    painter.line(vec![at(0.26, 0.30), at(0.46, 0.50), at(0.26, 0.70)], stroke);
    painter.line_segment(
        [at(0.54, 0.70), at(0.76, 0.70)],
        Stroke::new(s * 0.11, CHROME),
    );
}

/// A "×" drawn with lines, crisp at any size and in any font.
pub fn cross(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let d = size / 2.0;
    let stroke = Stroke::new(1.4, color);
    painter.line_segment(
        [center + Vec2::new(-d, -d), center + Vec2::new(d, d)],
        stroke,
    );
    painter.line_segment(
        [center + Vec2::new(-d, d), center + Vec2::new(d, -d)],
        stroke,
    );
}

/// A "+" drawn with lines.
pub fn plus(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let d = size / 2.0;
    let stroke = Stroke::new(1.5, color);
    painter.line_segment(
        [center - Vec2::new(d, 0.0), center + Vec2::new(d, 0.0)],
        stroke,
    );
    painter.line_segment(
        [center - Vec2::new(0.0, d), center + Vec2::new(0.0, d)],
        stroke,
    );
}

/// A dialog centred over the dimmed window, with a coloured dot before its
/// title (`tone`: accent for questions, amber for warnings). Clicking outside
/// doesn't close it: an accidental click mustn't cancel a login.
pub fn modal<R>(
    ctx: &egui::Context,
    id: &str,
    title: &str,
    tone: Color32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let frame = egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(20))
        .shadow(Shadow {
            offset: [0, 12],
            blur: 40,
            spread: 0,
            color: Color32::from_black_alpha(160),
        });
    egui::Modal::new(egui::Id::unique(id))
        .backdrop_color(Color32::from_black_alpha(120))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
                dot(ui.painter(), rect.center(), tone, false);
                ui.label(RichText::new(title).size(16.0).strong().color(TEXT_STRONG));
            });
            ui.add_space(10.0);
            add_contents(ui)
        })
        .inner
}

// -------------------------------------------------------------------- icon

/// The window and taskbar icon: the logo, rasterised at start-up.
pub fn icon() -> IconData {
    const SIZE: usize = 64;
    IconData {
        rgba: oxterm::icon::rgba(SIZE),
        width: SIZE as u32,
        height: SIZE as u32,
    }
}
