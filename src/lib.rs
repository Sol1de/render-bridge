#[cfg(not(target_os = "windows"))]
compile_error!("render-bridge only supports Windows");

mod backend;
mod canvas;
mod frame;
mod input;
mod state;

pub use dear_imgui_rs as imgui;

pub use canvas::{Canvas, Color};
pub use frame::{FrameContext, KeyCode, KeyEvent};

/// Errors returned by `render-bridge` lifecycle operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("render-bridge is already installed")]
    AlreadyInstalled,
    #[error("no supported graphics backend found in process")]
    UnsupportedBackend,
    #[error("failed to install hook: {0}")]
    HookInstallFailed(String),
    #[error("failed to remove hook: {0}")]
    HookRemoveFailed(String),
    #[error("timed out waiting for render thread shutdown")]
    ShutdownTimeout,
    #[error("internal error: {0}")]
    Internal(String),
}

/// Installs the presentation hook and registers the render callback.
/// Must never be called from `DllMain`.
pub fn install<F>(callback: F) -> Result<(), Error>
where
    F: FnMut(&mut FrameContext<'_>) + Send + 'static,
{
    state::install(callback)
}

/// Requests shutdown, frees GPU resources on the graphics thread,
/// removes all hooks (presentation + WndProc), and waits for in-flight
/// calls to finish.
///
/// Only unload the DLL (`FreeLibrary`) when this returns `Ok(())`:
/// on [`Error::HookRemoveFailed`] hooks remain active and unloading will crash the host,
/// and on [`Error::ShutdownTimeout`] hooks are disabled but GPU/ImGui resources remain
/// unfreed on the stalled render thread. After [`Error::ShutdownTimeout`], retrying `stop()`
/// from another thread stays [`Error::ShutdownTimeout`] until the render thread exits,
/// calls `stop()` itself, or a fresh `install(|_| {})` + `stop()` catches a resumed frame.
/// Must not be called from inside the render callback.
pub fn stop() -> Result<(), Error> {
    state::stop()
}

/// Returns whether the bridge is currently installed and active.
pub fn is_installed() -> bool {
    state::is_installed()
}

// shortcut: temporary harness until REN-7 updates opengl_test to use install()/stop(), remove in REN-7
#[cfg(feature = "test-harness")]
#[doc(hidden)]
pub mod test_harness {
    use crate::FrameContext;
    use crate::backend::FrameSession;
    use crate::backend::opengl::OpenGlPresenter;

    /// Temporary OpenGL host harness for validating `render-bridge` rendering before `wglSwapBuffers` hooking.
    pub struct TestHost {
        session: FrameSession<OpenGlPresenter>,
    }

    impl TestHost {
        pub fn new() -> Result<Self, String> {
            Ok(Self {
                session: FrameSession::new(OpenGlPresenter::new)?,
            })
        }

        pub fn render_frame<F>(&mut self, viewport: [f32; 2], build: F) -> Result<bool, String>
        where
            F: FnOnce(&mut FrameContext<'_>),
        {
            self.session.render_frame(viewport, &[], build)
        }

        pub fn destroy(&mut self) {
            self.session.destroy();
        }
    }
}

#[cfg(test)]
pub(crate) static IMGUI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_transitions_and_idempotency() {
        let _lock = IMGUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        stop().expect("idle stop should be a no-op");
        assert!(!is_installed());

        #[cfg(feature = "opengl")]
        {
            install(|_ctx| {}).expect("initial install should succeed");
            assert!(is_installed());

            assert!(matches!(install(|_ctx| {}), Err(Error::AlreadyInstalled)));
            assert!(is_installed());

            stop().expect("stop should succeed");
            assert!(!is_installed());

            stop().expect("repeated stop should be a no-op");
            assert!(!is_installed());

            install(|_ctx| {}).expect("reinstall after stop should succeed");
            assert!(is_installed());

            stop().expect("cleanup stop should succeed");
            assert!(!is_installed());

            struct PanicOnDrop;
            impl Drop for PanicOnDrop {
                fn drop(&mut self) {
                    panic!("simulated callback drop panic");
                }
            }

            let guard = PanicOnDrop;
            install(move |_ctx| {
                let _ = &guard;
            })
            .expect("install with panicking drop should succeed");
            assert!(is_installed());

            let stop_res = std::panic::catch_unwind(stop);
            assert!(stop_res.is_err());
            assert!(!is_installed());

            // Concurrent stop() must wait until an in-progress callback Drop finishes.
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            let drop_entered = Arc::new(AtomicBool::new(false));
            let drop_release = Arc::new(AtomicBool::new(false));
            let drop_finished = Arc::new(AtomicBool::new(false));

            struct BlockingDrop {
                entered: Arc<AtomicBool>,
                release: Arc<AtomicBool>,
                finished: Arc<AtomicBool>,
            }
            impl Drop for BlockingDrop {
                fn drop(&mut self) {
                    self.entered.store(true, Ordering::Release);
                    while !self.release.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    self.finished.store(true, Ordering::Release);
                }
            }

            let blocking = BlockingDrop {
                entered: Arc::clone(&drop_entered),
                release: Arc::clone(&drop_release),
                finished: Arc::clone(&drop_finished),
            };
            install(move |_ctx| {
                let _ = &blocking;
            })
            .expect("install with blocking drop should succeed");

            let t1 = std::thread::spawn(stop);
            while !drop_entered.load(Ordering::Acquire) {
                std::thread::yield_now();
            }

            let t2_done = Arc::new(AtomicBool::new(false));
            let t2_done_flag = Arc::clone(&t2_done);
            let t2 = std::thread::spawn(move || {
                let res = stop();
                t2_done_flag.store(true, Ordering::Release);
                res
            });

            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(!t2_done.load(Ordering::Acquire));
            assert!(!drop_finished.load(Ordering::Acquire));

            drop_release.store(true, Ordering::Release);
            t1.join().unwrap().expect("first stop should succeed");
            t2.join().unwrap().expect("concurrent stop should succeed");
            assert!(drop_finished.load(Ordering::Acquire));
            assert!(!is_installed());

            install(|_ctx| {}).expect("reinstall after concurrent stop should succeed");
            assert!(is_installed());
            stop().expect("final cleanup stop should succeed");
            assert!(!is_installed());
        }

        #[cfg(not(feature = "opengl"))]
        {
            assert!(matches!(install(|_ctx| {}), Err(Error::UnsupportedBackend)));
            assert!(!is_installed());
        }
    }

    #[test]
    fn color_constructors() {
        assert_eq!(
            Color::rgba_f32(0.5, 0.25, 0.75, 1.0),
            Color { r: 0.5, g: 0.25, b: 0.75, a: 1.0 }
        );
        let white = Color::rgba8(255, 0, 255, 255);
        assert_eq!(white, Color::rgba_f32(1.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn frame_context_canvas_and_menu() {
        let _lock = IMGUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut imgui_ctx = imgui::Context::create();
        imgui_ctx.set_ini_filename(None::<&str>).expect("disable ini file");
        imgui_ctx.io_mut().set_display_size([800.0, 600.0]);
        imgui_ctx.io_mut().set_delta_time(1.0 / 60.0);
        imgui_ctx
            .font_atlas()
            .try_claim_legacy_renderer()
            .expect("claim legacy font atlas")
            .build();

        let events = [KeyEvent {
            key: KeyCode::INSERT,
            pressed: true,
            repeat: false,
        }];
        let ui = imgui_ctx.frame();
        let mut frame = FrameContext::new([800.0, 600.0], 1.0 / 60.0, &events, ui);

        assert_eq!(frame.viewport(), [800.0, 600.0]);
        assert_eq!(frame.delta_time(), 1.0 / 60.0);
        assert_eq!(frame.key_events(), &events);
        assert!(!frame.menu_opened());

        let red = Color::rgba8(255, 0, 0, 255);
        let green = Color::rgba8(0, 255, 0, 255);
        let blue = Color::rgba8(0, 0, 255, 128);
        let white = Color::rgba_f32(1.0, 1.0, 1.0, 1.0);

        let canvas = frame.canvas();
        canvas.line([0.0, 0.0], [100.0, 100.0], red, 2.0);
        canvas.rect([10.0, 20.0], [50.0, 60.0], green, 1.5);
        canvas.rect_filled([15.0, 25.0], [45.0, 55.0], blue);
        canvas.text([10.0, 5.0], white, "Player");

        let answer = frame.menu(|ui| {
            ui.window("Test").build(|| ui.text("ok"));
            42
        });
        assert_eq!(answer, 42);
        assert!(frame.menu_opened());

        imgui_ctx.end_frame();
    }
}
