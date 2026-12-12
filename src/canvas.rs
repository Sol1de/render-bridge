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

    pub(crate) fn to_imgui_u32(self) -> u32 {
        let to_u8 = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
        let (r, g, b, a) = (to_u8(self.r), to_u8(self.g), to_u8(self.b), to_u8(self.a));
        u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16) | (u32::from(a) << 24)
    }
}

fn is_finite_point(p: [f32; 2]) -> bool {
    p[0].is_finite() && p[1].is_finite()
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
    pub fn line(&mut self, from: [f32; 2], to: [f32; 2], color: Color, thickness: f32) {
        if !is_finite_point(from)
            || !is_finite_point(to)
            || !thickness.is_finite()
            || thickness <= 0.0
        {
            return;
        }
        self.ui
            .get_background_draw_list()
            .add_line(from, to, color.to_imgui_u32())
            .thickness(thickness)
            .build();
    }

    /// Draws an unfilled rectangle outline from `min` (top-left) to `max` (bottom-right).
    pub fn rect(&mut self, min: [f32; 2], max: [f32; 2], color: Color, thickness: f32) {
        if !is_finite_point(min)
            || !is_finite_point(max)
            || !thickness.is_finite()
            || thickness <= 0.0
        {
            return;
        }
        self.ui
            .get_background_draw_list()
            .add_rect(min, max, color.to_imgui_u32())
            .thickness(thickness)
            .build();
    }

    /// Draws a filled rectangle from `min` (top-left) to `max` (bottom-right).
    pub fn rect_filled(&mut self, min: [f32; 2], max: [f32; 2], color: Color) {
        if !is_finite_point(min) || !is_finite_point(max) {
            return;
        }
        self.ui
            .get_background_draw_list()
            .add_rect(min, max, color.to_imgui_u32())
            .filled(true)
            .build();
    }

    /// Draws UTF-8 text at `pos` (top-left origin).
    pub fn text(&mut self, pos: [f32; 2], color: Color, text: &str) {
        if !is_finite_point(pos) || text.is_empty() {
            return;
        }
        self.ui
            .get_background_draw_list()
            .add_text(pos, color.to_imgui_u32(), text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrameContext;

    fn new_headless_imgui() -> dear_imgui_rs::Context {
        let mut ctx = dear_imgui_rs::Context::create();
        ctx.set_ini_filename(None::<&str>)
            .expect("disable ini file");
        ctx.io_mut().set_display_size([320.0, 240.0]);
        ctx.io_mut().set_delta_time(1.0 / 60.0);
        ctx.font_atlas()
            .try_claim_legacy_renderer()
            .expect("claim legacy font atlas")
            .build();
        ctx
    }

    #[test]
    fn color_conversion_round_trips_and_clamps() {
        for v in 0..=255u8 {
            let g = 255 - v;
            let expected = u32::from(v) | (u32::from(g) << 8) | (u32::from(v) << 16) | (0xFF << 24);
            assert_eq!(Color::rgba8(v, g, v, 255).to_imgui_u32(), expected);
        }
        assert_eq!(
            Color::rgba_f32(-1.0, 2.0, f32::NAN, 0.5).to_imgui_u32(),
            (255 << 8) | (128 << 24)
        );
    }

    #[test]
    fn canvas_emits_primitives_ignores_invalid_inputs_and_resets_per_frame() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut imgui_ctx = new_headless_imgui();

        let red = Color::rgba8(255, 0, 0, 255);
        let green = Color::rgba8(0, 255, 0, 255);
        let blue = Color::rgba8(0, 0, 255, 255);
        let white = Color::rgba8(255, 255, 255, 255);

        // Frame 1: emit all primitive types + a menu window and verify colors + background Z-order.
        {
            let ui = imgui_ctx.frame();
            let mut frame = FrameContext::new([320.0, 240.0], 1.0 / 60.0, &[], ui);
            let canvas = frame.canvas();
            canvas.line([10.0, 20.0], [110.0, 20.0], red, 2.0);
            canvas.rect([20.0, 40.0], [80.0, 90.0], green, 2.0);
            canvas.rect_filled([100.0, 40.0], [160.0, 90.0], blue);
            canvas.text([20.0, 110.0], white, "HUD");
            frame.menu(|ui| {
                ui.window("Overlay Menu")
                    .position([10.0, 10.0], dear_imgui_rs::Condition::Always)
                    .size([120.0, 60.0], dear_imgui_rs::Condition::Always)
                    .build(|| ui.text("top"));
            });
        }
        {
            let rendered = imgui_ctx.render_legacy();
            let draw_lists: Vec<_> = rendered.draw_data().draw_lists().collect();
            assert!(
                draw_lists.len() >= 2,
                "expected background + menu draw lists"
            );
            let bg_colors: Vec<u32> = draw_lists[0].vtx_buffer().iter().map(|v| v.col).collect();
            assert!(bg_colors.contains(&red.to_imgui_u32()));
            assert!(bg_colors.contains(&green.to_imgui_u32()));
            assert!(bg_colors.contains(&blue.to_imgui_u32()));
            assert!(bg_colors.contains(&white.to_imgui_u32()));
        }

        // Frame 2: omit all primitives (only invalid/no-op calls) -> canvas resets to empty.
        {
            let ui = imgui_ctx.frame();
            let mut frame = FrameContext::new([320.0, 240.0], 1.0 / 60.0, &[], ui);
            let canvas = frame.canvas();
            canvas.line([f32::NAN, 0.0], [10.0, 10.0], red, 1.0);
            canvas.line([0.0, 0.0], [10.0, 10.0], red, 0.0);
            canvas.rect([0.0, 0.0], [f32::INFINITY, 10.0], green, 1.0);
            canvas.rect([0.0, 0.0], [10.0, 10.0], green, -2.0);
            canvas.rect_filled([f32::NEG_INFINITY, 0.0], [10.0, 10.0], blue);
            canvas.text([f32::NAN, 0.0], white, "skip");
            canvas.text([10.0, 10.0], white, "");
        }
        {
            let rendered = imgui_ctx.render_legacy();
            let total_vtx: usize = rendered
                .draw_data()
                .draw_lists()
                .map(|dl| dl.vtx_buffer().len())
                .sum();
            assert_eq!(total_vtx, 0);
        }
    }
}
