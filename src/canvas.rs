/// RGBA color with normalized floating-point components in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    /// Creates a color from floating-point RGBA channels.
    pub const fn rgba_f32(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Creates a color from 8-bit RGBA channels (`0..=255`).
    pub fn rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: f32::from(a) / 255.0,
        }
    }
}

/// Per-frame 2D primitive canvas in top-left screen coordinates.
pub struct Canvas<'a> {
    pub(crate) ui: &'a mut dear_imgui_rs::Ui,
}

impl<'a> Canvas<'a> {
    #[allow(dead_code)]
    pub(crate) fn new(ui: &'a mut dear_imgui_rs::Ui) -> Self {
        Self { ui }
    }

    /// Draws a line segment between `from` and `to` in screen pixels.
    pub fn line(&mut self, _from: [f32; 2], _to: [f32; 2], _color: Color, _thickness: f32) {
        // shortcut: BackgroundDrawList emission is wired in REN-3
    }

    /// Draws an unfilled rectangle outline from `min` (top-left) to `max` (bottom-right).
    pub fn rect(&mut self, _min: [f32; 2], _max: [f32; 2], _color: Color, _thickness: f32) {
        // shortcut: BackgroundDrawList emission is wired in REN-3
    }

    /// Draws a filled rectangle from `min` (top-left) to `max` (bottom-right).
    pub fn rect_filled(&mut self, _min: [f32; 2], _max: [f32; 2], _color: Color) {
        // shortcut: BackgroundDrawList emission is wired in REN-3
    }

    /// Draws UTF-8 text at `pos` (top-left baseline origin).
    pub fn text(&mut self, _pos: [f32; 2], _color: Color, _text: &str) {
        // shortcut: BackgroundDrawList emission is wired in REN-3
    }
}
