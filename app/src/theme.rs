//! The app's look: its font (Inter, under the SIL Open Font License; see
//! fonts/LICENSE-Inter.txt), sizes, spacing and colours, in light and dark
//! (following the system's setting).

use crate::view::Health;
use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId, TextStyle, Theme};
use std::sync::Arc;

const INTER_REGULAR: &[u8] = include_bytes!("../fonts/Inter-Regular.otf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../fonts/Inter-SemiBold.otf");

/// The family for headings and titles.
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

/// Installs the fonts and the style. egui has no font of its own here (its
/// default fonts are left out), so this must run before the first frame.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::empty();
    fonts.font_data.insert("Inter".into(), Arc::new(FontData::from_static(INTER_REGULAR)));
    fonts.font_data.insert("Inter SemiBold".into(), Arc::new(FontData::from_static(INTER_SEMIBOLD)));
    fonts.families.insert(FontFamily::Proportional, vec!["Inter".into()]);
    // Nothing here is meant to be monospaced, but egui needs the family.
    fonts.families.insert(FontFamily::Monospace, vec!["Inter".into()]);
    fonts.families.insert(semibold(), vec!["Inter SemiBold".into(), "Inter".into()]);
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(22.0, semibold())),
            (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 5.0);
        style.spacing.interact_size.y = 28.0;
        style.spacing.slider_width = 280.0;
    });
    for theme in [Theme::Light, Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            let v = &mut style.visuals;
            let accent = accent(theme);
            v.selection.bg_fill = accent;
            v.selection.stroke.color =
                if theme == Theme::Dark { Color32::from_rgb(10, 20, 40) } else { Color32::WHITE };
            v.hyperlink_color = accent;
            if theme == Theme::Light {
                v.panel_fill = Color32::from_rgb(246, 247, 249);
                v.window_fill = Color32::WHITE;
                v.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(28, 31, 36);
            } else {
                v.panel_fill = Color32::from_rgb(24, 26, 30);
                v.window_fill = Color32::from_rgb(32, 35, 40);
                v.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(232, 234, 238);
            }
        });
    }
}

/// The accent colour: primary buttons, bars, selection.
pub fn accent(theme: Theme) -> Color32 {
    match theme {
        Theme::Light => Color32::from_rgb(37, 99, 235),
        Theme::Dark => Color32::from_rgb(96, 165, 250),
    }
}

/// A card's background and border.
pub fn card(theme: Theme) -> (Color32, Color32) {
    match theme {
        Theme::Light => (Color32::WHITE, Color32::from_rgb(222, 226, 232)),
        Theme::Dark => (Color32::from_rgb(34, 37, 43), Color32::from_rgb(52, 56, 64)),
    }
}

/// A text field's background and border.
pub fn field(theme: Theme) -> (Color32, Color32) {
    match theme {
        Theme::Light => (Color32::WHITE, Color32::from_rgb(196, 202, 210)),
        Theme::Dark => (Color32::from_rgb(24, 26, 30), Color32::from_rgb(72, 78, 88)),
    }
}

/// The track a bar fills.
pub fn track(theme: Theme) -> Color32 {
    match theme {
        Theme::Light => Color32::from_rgb(229, 232, 237),
        Theme::Dark => Color32::from_rgb(55, 60, 69),
    }
}

/// Text that matters less.
pub fn weak(theme: Theme) -> Color32 {
    match theme {
        Theme::Light => Color32::from_rgb(96, 103, 114),
        Theme::Dark => Color32::from_rgb(160, 166, 176),
    }
}

/// A drive's health as a colour.
pub fn health(theme: Theme, h: Health) -> Color32 {
    let dark = theme == Theme::Dark;
    match h {
        Health::Good if dark => Color32::from_rgb(74, 222, 128),
        Health::Good => Color32::from_rgb(22, 128, 61),
        Health::Waiting if dark => Color32::from_rgb(251, 191, 36),
        Health::Waiting => Color32::from_rgb(180, 83, 9),
        Health::Busy => accent(theme),
        Health::Problem if dark => Color32::from_rgb(248, 113, 113),
        Health::Problem => Color32::from_rgb(200, 30, 30),
        Health::Off => weak(theme),
    }
}

/// Red, for warnings that something will be erased.
pub fn danger(theme: Theme) -> Color32 {
    health(theme, Health::Problem)
}
