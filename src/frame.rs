use crate::canvas::Canvas;

/// Windows virtual-key code wrapper (`VK_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCode(pub u16);

impl KeyCode {
    pub const ESCAPE: Self = Self(0x1B);
    pub const END: Self = Self(0x23);
    pub const HOME: Self = Self(0x24);
    pub const INSERT: Self = Self(0x2D);
    pub const DELETE: Self = Self(0x2E);
    pub const F1: Self = Self(0x70);
    pub const F2: Self = Self(0x71);
    pub const F3: Self = Self(0x72);
    pub const F4: Self = Self(0x73);
    pub const F5: Self = Self(0x74);
    pub const F6: Self = Self(0x75);
    pub const F7: Self = Self(0x76);
    pub const F8: Self = Self(0x77);
    pub const F9: Self = Self(0x78);
    pub const F10: Self = Self(0x79);
    pub const F11: Self = Self(0x7A);
    pub const F12: Self = Self(0x7B);
    pub const LSHIFT: Self = Self(0xA0);
    pub const RSHIFT: Self = Self(0xA1);
    pub const LCONTROL: Self = Self(0xA2);
    pub const RCONTROL: Self = Self(0xA3);
    pub const LALT: Self = Self(0xA4);
    pub const RALT: Self = Self(0xA5);

    /// Returns the underlying Windows virtual-key code.
    pub const fn raw(self) -> u16 {
        self.0
    }
}

/// Keyboard transition captured between frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: KeyCode,
    pub pressed: bool,
    pub repeat: bool,
}

/// Ephemeral per-frame context passed to the client render callback.
pub struct FrameContext<'a> {
    viewport: [f32; 2],
    delta_time: f32,
    key_events: &'a [KeyEvent],
    canvas: Canvas<'a>,
    menu_opened: bool,
}

impl<'a> FrameContext<'a> {
    #[allow(dead_code)]
    pub(crate) fn new(
        viewport: [f32; 2],
        delta_time: f32,
        key_events: &'a [KeyEvent],
        ui: &'a mut dear_imgui_rs::Ui,
    ) -> Self {
        Self {
            viewport,
            delta_time,
            key_events,
            canvas: Canvas::new(ui),
            menu_opened: false,
        }
    }

    /// Current client area / framebuffer size in pixels `[width, height]`.
    pub fn viewport(&self) -> [f32; 2] {
        self.viewport
    }

    /// Elapsed time since the previous frame in seconds.
    pub fn delta_time(&self) -> f32 {
        self.delta_time
    }

    /// Keyboard transitions captured since the previous frame.
    pub fn key_events(&self) -> &[KeyEvent] {
        self.key_events
    }

    /// Access to the 2D frame canvas (lines, rectangles, text).
    pub fn canvas(&mut self) -> &mut Canvas<'a> {
        &mut self.canvas
    }

    /// Opens the ImGui menu block for this frame and directly exposes `&mut imgui::Ui`.
    pub fn menu<R>(&mut self, build: impl FnOnce(&mut dear_imgui_rs::Ui) -> R) -> R {
        self.menu_opened = true;
        build(self.canvas.ui)
    }

    #[allow(dead_code)]
    pub(crate) fn menu_opened(&self) -> bool {
        self.menu_opened
    }
}
