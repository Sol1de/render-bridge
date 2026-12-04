#[cfg(feature = "opengl")]
pub(crate) mod opengl;

use std::time::Instant;

use dear_imgui_rs::BackendFlags;

use crate::input::{FrameOutcome, ImGuiInputEvent, apply_imgui_events, read_ui_cursor};
use crate::{FrameContext, KeyEvent};

const MIN_DELTA_TIME: f32 = 1e-5;
const MAX_DELTA_TIME: f32 = 0.25;
const INITIAL_DELTA_TIME: f32 = 1.0 / 60.0;

/// Internal contract implemented by each graphics API presenter.
#[allow(dead_code)]
pub(crate) trait Presenter {
    /// Renders the active frame from `imgui_ctx` to the host graphics target
    /// while guaranteeing restoration of the host graphics state.
    fn render(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) -> Result<(), String>;

    /// Explicitly releases backend GPU resources on the valid graphics thread.
    fn destroy(&mut self, imgui_ctx: &mut dear_imgui_rs::Context);
}

/// Shared ImGui context + per-frame lifecycle shared by every backend presenter.
#[allow(dead_code)]
pub(crate) struct FrameSession<P: Presenter> {
    // Drop presenter before imgui_ctx so renderer shutdown/drop sees a live ImGui context.
    presenter: P,
    imgui: dear_imgui_rs::Context,
    last_frame: Option<Instant>,
    was_menu_open: bool,
    destroyed: bool,
}

#[allow(dead_code)]
impl<P: Presenter> FrameSession<P> {
    pub(crate) fn new(
        init_presenter: impl FnOnce(&mut dear_imgui_rs::Context) -> Result<P, String>,
    ) -> Result<Self, String> {
        let mut imgui = dear_imgui_rs::Context::try_create().map_err(|e| e.to_string())?;
        let _ = imgui.set_ini_filename(None::<&str>);
        let _ = imgui.set_log_filename(None::<&str>);
        let presenter = init_presenter(&mut imgui)?;
        {
            let io = imgui.io_mut();
            let flags = io.backend_flags() | BackendFlags::HAS_MOUSE_CURSORS;
            io.set_backend_flags(flags);
        }
        Ok(Self {
            presenter,
            imgui,
            last_frame: None,
            was_menu_open: false,
            destroyed: false,
        })
    }

    /// Runs one frame (DisplaySize + DeltaTime update, client callback, ImGui render).
    /// Returns `Ok(false)` when skipped (e.g. minimized `0x0` viewport), `Ok(menu_opened)` otherwise.
    pub(crate) fn render_frame<F>(
        &mut self,
        viewport: [f32; 2],
        key_events: &[KeyEvent],
        build: F,
    ) -> Result<bool, String>
    where
        F: FnOnce(&mut FrameContext<'_>),
    {
        self.render_frame_with_input(viewport, key_events, &[], build)
            .map(|outcome| outcome.menu_opened)
    }

    pub(crate) fn render_frame_with_input<F>(
        &mut self,
        viewport: [f32; 2],
        key_events: &[KeyEvent],
        imgui_events: &[ImGuiInputEvent],
        build: F,
    ) -> Result<FrameOutcome, String>
    where
        F: FnOnce(&mut FrameContext<'_>),
    {
        if self.destroyed {
            return Err("frame session already destroyed".into());
        }
        if !viewport[0].is_finite()
            || !viewport[1].is_finite()
            || viewport[0] <= 0.0
            || viewport[1] <= 0.0
        {
            return Ok(FrameOutcome::default());
        }

        let dt = compute_delta_time(&mut self.last_frame, Instant::now());
        {
            let io = self.imgui.io_mut();
            io.set_display_size(viewport);
            io.set_display_framebuffer_scale([1.0, 1.0]);
            io.set_delta_time(dt);
            apply_imgui_events(io, imgui_events);
        }

        let outcome = {
            struct FrameGuard<'a>(&'a mut dear_imgui_rs::Context);
            impl Drop for FrameGuard<'_> {
                fn drop(&mut self) {
                    self.0.end_frame();
                }
            }

            let guard = FrameGuard(&mut self.imgui);
            let (menu_opened, cursor) = {
                let ui = guard.0.frame();
                let mut frame = FrameContext::new(viewport, dt, key_events, ui);
                build(&mut frame);
                let opened = frame.menu_opened();
                let cursor = read_ui_cursor(frame.canvas().ui);
                (opened, cursor)
            };
            self.presenter.render(guard.0)?;
            let want_capture_keyboard = menu_opened && guard.0.io().want_capture_keyboard();
            FrameOutcome {
                menu_opened,
                want_capture_keyboard,
                cursor,
            }
        };

        if self.was_menu_open && !outcome.menu_opened {
            let io = self.imgui.io_mut();
            io.clear_events_queue();
            io.clear_input_keys();
            io.clear_input_mouse();
        }
        self.was_menu_open = outcome.menu_opened;

        Ok(outcome)
    }

    pub(crate) fn destroy(&mut self) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        self.imgui.end_frame();
        self.presenter.destroy(&mut self.imgui);
    }

    #[cfg(test)]
    pub(crate) fn parts_mut(&mut self) -> (&mut P, &mut dear_imgui_rs::Context) {
        (&mut self.presenter, &mut self.imgui)
    }
}

pub(crate) fn compute_delta_time(last_frame: &mut Option<Instant>, now: Instant) -> f32 {
    let dt = match *last_frame {
        Some(prev) => now.saturating_duration_since(prev).as_secs_f32(),
        None => INITIAL_DELTA_TIME,
    };
    *last_frame = Some(now);
    dt.clamp(MIN_DELTA_TIME, MAX_DELTA_TIME)
}

pub(crate) fn install() -> Result<(), crate::Error> {
    #[cfg(feature = "opengl")]
    {
        opengl::hook::install()
    }
    #[cfg(not(feature = "opengl"))]
    {
        Err(crate::Error::UnsupportedBackend)
    }
}

pub(crate) fn stop() -> Result<(), crate::Error> {
    #[cfg(feature = "opengl")]
    {
        opengl::hook::stop()
    }
    #[cfg(not(feature = "opengl"))]
    {
        Ok(())
    }
}

pub(crate) fn cleanup_idle_session() -> bool {
    #[cfg(feature = "opengl")]
    {
        opengl::hook::cleanup_idle_session()
    }
    #[cfg(not(feature = "opengl"))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delta_time_initial_and_clamped() {
        let t0 = Instant::now();
        let mut last = None;

        let first = compute_delta_time(&mut last, t0);
        assert!((first - INITIAL_DELTA_TIME).abs() < 1e-6);

        let too_small = compute_delta_time(&mut last, t0);
        assert_eq!(too_small, MIN_DELTA_TIME);

        let normal = compute_delta_time(&mut last, t0 + Duration::from_millis(16));
        assert!((normal - 0.016).abs() < 1e-4);

        let too_large = compute_delta_time(&mut last, t0 + Duration::from_secs(5));
        assert_eq!(too_large, MAX_DELTA_TIME);
    }

    #[test]
    fn frame_session_recovers_after_callback_and_render_panics() {
        struct DummyPresenter {
            panic_on_render: bool,
        }

        impl Presenter for DummyPresenter {
            fn render(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) -> Result<(), String> {
                if self.panic_on_render {
                    self.panic_on_render = false;
                    panic!("simulated presenter panic");
                }
                imgui_ctx.end_frame();
                Ok(())
            }

            fn destroy(&mut self, _imgui_ctx: &mut dear_imgui_rs::Context) {}
        }

        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut session = FrameSession::new(|imgui| {
            imgui
                .font_atlas()
                .try_claim_legacy_renderer()
                .expect("claim legacy font atlas")
                .build();
            Ok(DummyPresenter {
                panic_on_render: false,
            })
        })
        .expect("init dummy session");

        let cb_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = session.render_frame([800.0, 600.0], &[], |_ctx| {
                panic!("simulated callback panic");
            });
        }));
        assert!(cb_panic.is_err());

        let recovered_after_cb = session
            .render_frame([800.0, 600.0], &[], |ctx| {
                ctx.menu(|ui| ui.text("recovered"));
            })
            .expect("frame after callback panic");
        assert!(recovered_after_cb);

        session.parts_mut().0.panic_on_render = true;
        let render_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = session.render_frame([800.0, 600.0], &[], |ctx| {
                ctx.menu(|ui| ui.text("before render panic"));
            });
        }));
        assert!(render_panic.is_err());

        let recovered_after_render = session
            .render_frame([800.0, 600.0], &[], |ctx| {
                ctx.menu(|ui| ui.text("recovered again"));
            })
            .expect("frame after presenter panic");
        assert!(recovered_after_render);

        session.destroy();
    }
}
