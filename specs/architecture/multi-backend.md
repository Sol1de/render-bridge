# Internal Multi-Backend Abstraction

## Goal

Isolate everything specific to a graphics API (OpenGL today, Vulkan later) behind a clean internal boundary while sharing:
- the public API (`install`, `stop`, `FrameContext`, `Canvas`);
- `dear_imgui_rs::Context` lifecycle and `DrawData` generation;
- Windows window input handling (`WndProc`);
- lifecycle state machine and `catch_unwind` FFI protection.

---

## Module Layout

```text
src/
├── lib.rs                 # Public API, `imgui` re-export, install/stop orchestration
├── canvas.rs              # Canvas, Color, command -> BackgroundDrawList translation
├── frame.rs               # FrameContext, viewport, delta_time, KeyEvent
├── state.rs               # Global state machine, synchronization, stop() drain
├── input/
│   ├── mod.rs             # KeyEvent buffer, menu_open state, ImGui input routing
│   └── win32_wndproc.rs   # Single SetWindowLongPtrW subclassing, WM_INPUT, WM_SETCURSOR
└── backend/
    ├── mod.rs             # Presenter trait + active backend detection/selection
    ├── opengl/
    │   ├── mod.rs         # OpenGL presenter lifecycle
    │   ├── hook.rs        # Detour on opengl32.dll!wglSwapBuffers
    │   └── gl_state.rs    # RAII OpenGL state save/restore guard
    └── vulkan/            # (Future — REN-9, gated behind `vulkan` feature)
```

---

## Internal `Presenter` Trait

Each backend implements a minimal internal contract (not exposed in the public API):

```rust
pub(crate) trait Presenter {
    /// Submits Dear ImGui DrawData to the active graphics target
    /// while guaranteeing restoration of the host graphics state.
    fn render(&mut self, draw_data: &dear_imgui_rs::DrawData) -> Result<(), String>;

    /// Explicitly releases backend GPU resources.
    /// Must be called on the valid graphics thread / context.
    fn destroy(&mut self);
}
```

### Shared Core Pipeline (OpenGL & Vulkan)
1. Update `ImGuiIO` (`DisplaySize`, `DeltaTime`, buffered inputs).
2. `imgui_ctx.new_frame()`.
3. Invoke the client callback (populate `Canvas` + optional `menu(&mut ui)`).
4. Update `menu_open` and `WantCaptureMouse` / `WantCaptureKeyboard` flags for `WndProc`.
5. `imgui_ctx.render()` → obtain `&DrawData`.
6. Delegate GPU submission to `presenter.render(draw_data)`.

### Backend Detection on Install
- In phase 1 (`feature = "opengl"` only): `install()` resolves `opengl32.dll!wglSwapBuffers`. If absent from the process, `install()` returns `Err(Error::UnsupportedBackend)`.
- When Vulkan is added, `backend::select()` selects the active presenter based on the graphics modules/APIs present in the process without changing the public signature.
