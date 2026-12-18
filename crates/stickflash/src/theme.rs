//! Visual tokens for StickFlash's quiet, single-column interface.

use gpui::{Div, FontWeight, SharedString, div, prelude::*, px, rgb};

pub const BG: u32 = 0xF6F5F2;
pub const SURFACE: u32 = 0xFFFFFF;
pub const SURFACE_2: u32 = 0xFAF9F6;
pub const HOVER: u32 = 0xF0EEE9;
pub const BORDER: u32 = 0xE5E2DB;
pub const BORDER_STRONG: u32 = 0xCECAC1;
pub const TEXT: u32 = 0x181A1D;
pub const TEXT_DIM: u32 = 0x5E646C;
pub const TEXT_FAINT: u32 = 0x8E9399;
pub const ACCENT: u32 = 0x2563EB;
pub const ACCENT_SOFT: u32 = 0xEDF3FF;
pub const INK: u32 = 0x181A1D;
pub const INK_HOVER: u32 = 0x2C2F34;
pub const INK_DISABLED: u32 = 0xE8E5DF;
pub const ON_INK: u32 = 0xFFFFFF;
pub const ON_INK_DISABLED: u32 = 0x9A9EA4;
pub const SUCCESS: u32 = 0x187D4C;
pub const SUCCESS_SOFT: u32 = 0xE8F4EE;
pub const WARNING: u32 = 0xA3610A;
pub const WARNING_SOFT: u32 = 0xFBF2E3;
pub const DANGER: u32 = 0xC9403F;
pub const DANGER_HOVER: u32 = 0xB23434;
pub const DANGER_SOFT: u32 = 0xFAECEB;
pub const BACKDROP: u32 = 0x181A1D99;

pub const MONO_FONT: &str = if cfg!(target_os = "windows") {
    "Consolas"
} else if cfg!(target_os = "macos") {
    "Menlo"
} else {
    "DejaVu Sans Mono"
};

/// A white panel with a hairline border.
pub fn panel() -> Div {
    div()
        .flex()
        .flex_col()
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(14.0))
}

pub fn divider() -> Div {
    div().h(px(1.0)).w_full().bg(rgb(BORDER)).flex_none()
}

/// Small quiet label above values.
pub fn label(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(10.0))
        .line_height(px(13.0))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(TEXT_FAINT))
        .child(text.into())
}

pub fn label_with_color(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .text_size(px(10.0))
        .line_height(px(13.0))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(color))
        .child(text.into())
}

/// The StickFlash mark: a USB plug in a rounded ink tile.
pub fn logo(size: f32) -> Div {
    let ink = rgb(INK);
    let light = rgb(BG);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(size * 0.27))
        .bg(ink)
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(size * 0.06))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(size * 0.10))
                        .w(px(size * 0.50))
                        .h(px(size * 0.27))
                        .rounded(px(size * 0.06))
                        .bg(light)
                        .child(div().size(px(size * 0.07)).rounded(px(1.0)).bg(ink))
                        .child(div().size(px(size * 0.07)).rounded(px(1.0)).bg(ink)),
                )
                .child(
                    div()
                        .w(px(size * 0.15))
                        .h(px(size * 0.23))
                        .rounded_b(px(size * 0.04))
                        .bg(light),
                ),
        )
}

/// Small status dot.
pub fn dot(color: u32, size: f32) -> Div {
    div()
        .size(px(size))
        .rounded_full()
        .bg(rgb(color))
        .flex_none()
}

/// A filled circular icon badge.
pub fn badge_circle(glyph: &'static str, fg: u32, bg: u32, size: f32, glyph_size: f32) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_size(px(glyph_size))
        .line_height(px(glyph_size))
        .font_weight(FontWeight::BOLD)
        .child(glyph)
}
