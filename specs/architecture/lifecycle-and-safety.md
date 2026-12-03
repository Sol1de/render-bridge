# Lifecycle, Concurrency & DLL Unload Safety

`render-bridge` executes inside a host process (e.g. JVM/Minecraft) from an injected DLL that the client must be able to **stop and unload (`FreeLibrary`)** without crashing the host application.

---

## Global State Machine

Global state is governed by an atomic state machine (`AtomicU8`):

```text
Idle ──install()──► Active ──stop()──► Stopping ──(cleanup + drain)──► Idle
```

- **`Idle`**: no active hooks, no GPU resources allocated.
- **`Active`**: presentation hook installed, callback registered. Lazy initialization of the ImGui context, OpenGL presenter, and `WndProc` subclassing occurs on the first usable frame inside the hook (on the render thread).
- **`Stopping`**: new hook entries no longer run the client callback; the first available pass on the render thread destroys GPU/ImGui resources and signals completion.

State transitions are serialized by a control mutex (`CONTROL_LOCK`) to protect against concurrent `install()` / `stop()` calls.

---

## Freeing OpenGL Resources on the Right Thread

**Critical constraint:** OpenGL objects (VAOs, VBOs, shaders, font atlas texture) **cannot** be destroyed from the client thread calling `stop()` because the OpenGL context belongs to the host's render thread.

### Shutdown Protocol (`stop()`)
1. `stop()` transitions state from `Active` → `Stopping`.
2. **Restore `WndProc` hook**: the original `WndProc` is restored on the tracked `HWND`, then `stop()` waits until the atomic `WNDPROC_IN_FLIGHT` counter reaches `0`.
3. **GPU destruction on the render thread**:
   - If the OpenGL presenter was initialized, `stop()` waits on a `Condvar` (with a **timeout**, e.g. `2s`) for the next `wglSwapBuffers` call to observe `Stopping`, run `presenter.destroy()` + drop the ImGui context on the active GL context, and notify the `Condvar`.
   - If the timeout expires (minimized window or host no longer presenting frames), `stop()` logs a warning, still disables the hooks, and returns `Err(Error::ShutdownTimeout)` (releasing CPU-side state without calling GL functions on the wrong thread) so shutdown never deadlocks.
4. **Disable `wglSwapBuffers` detour**: `detour.disable()`, then wait until `PRESENT_IN_FLIGHT == 0`.
5. **Drop client callback** and transition back to `Idle`.

> **Important:** the client must only call `FreeLibrary` after `stop()` returns. Draining all `*_IN_FLIGHT` counters guarantees no thread remains executing inside `render-bridge` code.

---

## FFI Panic Safety (`catch_unwind`)

Both `wglSwapBuffers` (detour) and `WndProc` are `extern "system"` FFI boundaries invoked by Windows / the host application. A Rust `panic!` unwinding across an FFI boundary is **Undefined Behavior** and immediately terminates the host process.

Strict rules:
- The entire Rust body of both hooks (`wglSwapBuffers` and `WndProc`) is wrapped in `std::panic::catch_unwind(AssertUnwindSafe(...))`.
- If the client callback or renderer panics:
  - the RAII OpenGL state guard **still restores the OpenGL state** during stack unwinding (`Drop`);
  - the panic is logged via `log::error!`;
  - the hook continues by invoking the original function (`wglSwapBuffers` / `CallWindowProcW`) so the host does not freeze or break.
- An RAII atomic counter guard (`InFlightGuard`) always decrements `*_IN_FLIGHT` on `Drop`, even when unwinding.
