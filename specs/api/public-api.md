# Public API & Lifecycle

## Entry Points

The crate exposes a minimal, graphics-API-agnostic API along with a re-export of `dear_imgui_rs` (ensuring version alignment on `&mut Ui` on the client side).

```rust
pub use dear_imgui_rs as imgui;

/// Installs the presentation hook and registers the render callback.
/// Must never be called from `DllMain`.
pub fn install<F>(callback: F) -> Result<(), Error>
where
    F: FnMut(&mut FrameContext<'_>) + Send + 'static;

/// Requests shutdown, frees GPU resources on the graphics thread,
/// removes all hooks (presentation + WndProc), and waits for in-flight
/// calls to finish so the DLL can safely be unloaded.
pub fn stop() -> Result<(), Error>;

/// Returns whether the bridge is currently installed and active.
pub fn is_installed() -> bool;
```

### Idempotency and Reinstallation
- Calling `install()` while the bridge is already installed returns `Err(Error::AlreadyInstalled)` without adding a second hook or duplicating the callback.
- Calling `stop()` when nothing is installed is a safe no-op (`Ok(())`).
- After a successful `stop()`, calling `install()` again must work cleanly.

---

## `FrameContext`

The client callback runs on every usable frame on the host application's graphics thread. It receives an ephemeral `FrameContext<'_>` carrying only what the client needs to draw the current frame:

```rust
pub struct FrameContext<'a> { /* internal */ }

impl<'a> FrameContext<'a> {
    /// Current client area / framebuffer size in pixels `(width, height)`.
    /// Required on the client side to project 3D world coordinates to 2D screen coordinates.
    pub fn viewport(&self) -> [f32; 2];

    /// Elapsed time since the previous frame in seconds (clamped to avoid
    /// zero or extreme values after a pause).
    pub fn delta_time(&self) -> f32;

    /// Keyboard transitions captured since the previous frame.
    /// Allows the client to handle its own menu toggle shortcut.
    pub fn key_events(&self) -> &[KeyEvent];

    /// Access to the 2D frame canvas (primitives: lines, rectangles, text).
    pub fn canvas(&mut self) -> &mut Canvas<'_>;

    /// Opens the ImGui menu block for this frame and directly exposes `&mut imgui::Ui`.
    /// If not called during the frame, no menu is considered open and mouse/keyboard
    /// input is not captured.
    pub fn menu<R>(&mut self, build: impl FnOnce(&mut imgui::Ui) -> R) -> R;
}
```

### Key Events (`KeyEvent`)
`render-bridge` does not own the menu shortcut. It buffers keyboard transitions received in `WndProc` between frames, delivers them to the client via `key_events()`, and clears the buffer at the end of the frame:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// Windows virtual-key code (e.g. VK_INSERT, VK_RSHIFT) or a decoupled enum mapped from it.
    pub key: KeyCode,
    pub pressed: bool,
    pub repeat: bool,
}
```

---

## Public Errors

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    AlreadyInstalled,
    UnsupportedBackend,
    HookInstallFailed(String),
    HookRemoveFailed(String),
    ShutdownTimeout,
    Internal(String),
}
```

- In phase 1 (OpenGL only), if `opengl32.dll` or `wglSwapBuffers` cannot be found in the process, `install()` returns `Err(Error::UnsupportedBackend)`.
- Per-frame internal rendering failures do not propagate through `install()`: they are logged via the `log` facade and the frame is skipped without blocking original presentation.

---

## Concurrency Contract

- `install()` and `stop()` may be called from any client thread (outside `DllMain`).
- The client callback requires `Send + 'static` (`Sync` is not needed: it executes exclusively and sequentially on the render thread under internal synchronization).
- If the client shares domain data between its own threads (e.g. game state readers) and the callback, it synchronizes its own structures (`Arc`, `RwLock`, channels, atomic snapshots).
- Any panic inside the callback is caught by `render-bridge` (see [`architecture/lifecycle-and-safety.md`](../architecture/lifecycle-and-safety.md)).
