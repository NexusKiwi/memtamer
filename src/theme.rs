//! Look and feel: one dark theme in the icon's indigo → teal colours, with
//! roomy, easy-to-hit controls. Sizes are in points, so the whole UI scales
//! with the zoom factor (View menu or Ctrl +/−) and the display's own scale.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};

pub const INDIGO: Color32 = Color32::from_rgb(76, 60, 200);
pub const TEAL: Color32 = Color32::from_rgb(24, 178, 170);
/// Lighter teal for icons on dark backgrounds.
pub const TEAL_LIGHT: Color32 = Color32::from_rgb(100, 210, 200);
pub const GOOD: Color32 = Color32::from_rgb(80, 200, 120);
pub const FROZEN: Color32 = Color32::from_rgb(130, 190, 255);
/// Background of the tip strip and the getting-started card.
pub const CARD: Color32 = Color32::from_rgb(34, 36, 46);

pub const ZOOM_MIN: f32 = 0.8;
pub const ZOOM_MAX: f32 = 2.0;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (
                TextStyle::Small,
                FontId::new(12.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(15.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(15.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Heading,
                FontId::new(21.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(14.0, FontFamily::Monospace),
            ),
        ]
        .into();

        let sp = &mut s.spacing;
        sp.item_spacing = egui::vec2(10.0, 8.0);
        sp.button_padding = egui::vec2(12.0, 6.0);
        sp.interact_size = egui::vec2(44.0, 30.0);
        sp.icon_width = 20.0;
        sp.icon_width_inner = 12.0;
        sp.icon_spacing = 8.0;
        sp.combo_height = 320.0;
        sp.menu_margin = egui::Margin::same(8);
        sp.window_margin = egui::Margin::same(14);
        sp.scroll.bar_width = 10.0;

        let v = &mut s.visuals;
        let r = CornerRadius::same(7);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.panel_fill = Color32::from_rgb(24, 25, 32);
        v.window_fill = Color32::from_rgb(30, 31, 40);
        v.extreme_bg_color = Color32::from_rgb(16, 17, 22);
        v.faint_bg_color = Color32::from_rgb(30, 31, 40);
        v.selection.bg_fill = INDIGO;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.hyperlink_color = TEAL;
        let w = &mut v.widgets;
        for st in [
            &mut w.noninteractive,
            &mut w.inactive,
            &mut w.hovered,
            &mut w.active,
            &mut w.open,
        ] {
            st.corner_radius = r;
        }
        w.inactive.weak_bg_fill = Color32::from_rgb(44, 46, 60);
        w.inactive.bg_fill = Color32::from_rgb(44, 46, 60);
        w.hovered.weak_bg_fill = Color32::from_rgb(58, 60, 82);
        w.hovered.bg_fill = Color32::from_rgb(58, 60, 82);
        w.hovered.bg_stroke = Stroke::new(1.0, TEAL);
        w.active.weak_bg_fill = INDIGO;
        w.active.bg_fill = INDIGO;
        w.open.weak_bg_fill = Color32::from_rgb(58, 60, 82);
    });
}

/// Big, accent-coloured button for the main action on a screen.
pub fn primary(text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.into())
            .strong()
            .color(Color32::WHITE),
    )
    .fill(INDIGO)
    .min_size(egui::vec2(0.0, 34.0))
}

/// A rounded card: tips, help and the getting-started steps sit in these.
pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 10))
}
