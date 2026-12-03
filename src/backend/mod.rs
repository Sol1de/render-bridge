/// Internal contract implemented by each graphics API presenter.
#[allow(dead_code)]
pub(crate) trait Presenter {
    /// Renders the active frame from `imgui_ctx` to the host graphics target
    /// while guaranteeing restoration of the host graphics state.
    fn render(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) -> Result<(), String>;

    /// Explicitly releases backend GPU resources on the valid graphics thread.
    fn destroy(&mut self, imgui_ctx: &mut dear_imgui_rs::Context);
}

pub(crate) fn select() -> Result<(), crate::Error> {
    #[cfg(feature = "opengl")]
    {
        // shortcut: skips opengl32.dll detection until REN-4 installs the wglSwapBuffers hook
        Ok(())
    }
    #[cfg(not(feature = "opengl"))]
    {
        Err(crate::Error::UnsupportedBackend)
    }
}
