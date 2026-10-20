//! One palette for the whole UI, with a dark and a light variant.
//!
//! Colours are picked by the current egui theme (which follows the system theme), so
//! status colours stay readable on both backgrounds. `install` sets this once at
//! startup and `track` keeps `palette()` in step with the theme every frame.

use eframe::egui::{self, Color32};
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Palette {
    pub green: Color32,
    pub red: Color32,
    pub yellow: Color32,
    pub blue: Color32,
    pub magenta: Color32,
    pub priority_low: Color32,
    pub priority_high: Color32,
    /// Lane colours for the commit graph.
    pub graph: [Color32; 6],
}

pub const DARK: Palette = Palette {
    green: Color32::from_rgb(0x3f, 0xb9, 0x50),
    red: Color32::from_rgb(0xe0, 0x55, 0x55),
    yellow: Color32::from_rgb(0xd8, 0xa6, 0x2a),
    blue: Color32::from_rgb(0x4e, 0x9a, 0xf1),
    magenta: Color32::from_rgb(0xc0, 0x5a, 0xd8),
    priority_low: Color32::from_rgb(0x5a, 0x9b, 0xe6),
    priority_high: Color32::from_rgb(0xe6, 0x82, 0x3c),
    graph: [
        Color32::from_rgb(0x4e, 0x9a, 0xf1),
        Color32::from_rgb(0xe5, 0x7a, 0x2e),
        Color32::from_rgb(0x3f, 0xb9, 0x50),
        Color32::from_rgb(0xc0, 0x5a, 0xd8),
        Color32::from_rgb(0xd9, 0x4f, 0x4f),
        Color32::from_rgb(0x2a, 0xb3, 0xb3),
    ],
};

/// Darker variants of the same hues, readable on a white background.
pub const LIGHT: Palette = Palette {
    green: Color32::from_rgb(0x1a, 0x7f, 0x37),
    red: Color32::from_rgb(0xcf, 0x22, 0x2e),
    yellow: Color32::from_rgb(0x9a, 0x67, 0x00),
    blue: Color32::from_rgb(0x09, 0x69, 0xda),
    magenta: Color32::from_rgb(0x82, 0x50, 0xdf),
    priority_low: Color32::from_rgb(0x2f, 0x6f, 0xbf),
    priority_high: Color32::from_rgb(0xbc, 0x4c, 0x00),
    graph: [
        Color32::from_rgb(0x09, 0x69, 0xda),
        Color32::from_rgb(0xbc, 0x4c, 0x00),
        Color32::from_rgb(0x1a, 0x7f, 0x37),
        Color32::from_rgb(0x82, 0x50, 0xdf),
        Color32::from_rgb(0xcf, 0x22, 0x2e),
        Color32::from_rgb(0x1b, 0x7c, 0x83),
    ],
};

static DARK_MODE: AtomicBool = AtomicBool::new(true);

/// The palette for the theme of the frame being drawn.
pub fn palette() -> &'static Palette {
    if DARK_MODE.load(Ordering::Relaxed) {
        &DARK
    } else {
        &LIGHT
    }
}

/// Sets up fonts and the light and dark styles. Call once at startup.
pub fn install(ctx: &egui::Context) {
    // Arrows, dots and other symbols used across the UI are only in the bundled monospace
    // font, so fall back to it for proportional text instead of drawing empty boxes.
    let mut fonts = egui::FontDefinitions::default();
    fonts.families.entry(egui::FontFamily::Proportional).or_default().push("Hack".to_owned());
    ctx.set_fonts(fonts);
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.style_mut_of(theme, |style| {
            style.spacing.button_padding = egui::vec2(6.0, 3.0);
            style.spacing.item_spacing = egui::vec2(8.0, 4.0);
            style.visuals.selection.bg_fill = palette_for(theme).blue.gamma_multiply(0.45);
            style.visuals.hyperlink_color = palette_for(theme).blue;
        });
    }
    track(ctx);
}

/// Keeps `palette()` in step with the current theme. Call at the start of every frame.
pub fn track(ctx: &egui::Context) {
    DARK_MODE.store(ctx.style().visuals.dark_mode, Ordering::Relaxed);
}

fn palette_for(theme: egui::Theme) -> &'static Palette {
    match theme {
        egui::Theme::Dark => &DARK,
        egui::Theme::Light => &LIGHT,
    }
}
