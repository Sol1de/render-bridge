# Technical Specifications — `render-bridge`

`render-bridge` is a Windows Rust crate that renders an interactive menu and 2D visuals (lines, rectangles, text) inside the frames of a host application already presenting through a graphics API (OpenGL today, Vulkan later).  
Designed to be called from a DLL already loaded in the target process (first use case: a Minecraft client that separately wires `mc-bridge` and `render-bridge`), it intercepts frame presentation, draws via Dear ImGui, restores the host graphics state, and cleanly tears itself down on stop.

## Guiding Principles

1. **Zero game / business coupling**: `render-bridge` must **never** depend on `mc-bridge`, Minecraft, JNI, or GLFW. It must work in any Windows application presenting OpenGL (and eventually Vulkan) frames.
2. **Graphics-API-agnostic public API**: no OpenGL or Vulkan types appear in the public API. Moving from OpenGL to Vulkan does not break the client callback.
3. **Single drawing pipeline (Dear ImGui)**: `dear-imgui-rs` produces both menu widgets and 2D primitives (lines, rectangles, text) within the same frame.
4. **DLL injection and unload safety**: explicit installation (never inside `DllMain`), panic isolation across FFI boundaries, strict graphics state restoration, and synchronized teardown of all hooks before DLL unload.

## Table of Contents

### Public API
- [`api/public-api.md`](./api/public-api.md) — Lifecycle (`install` / `stop`), `FrameContext` (viewport, `delta_time`, key events), error types, and concurrency contract.
- [`api/canvas-and-menu.md`](./api/canvas-and-menu.md) — Canvas primitives (coordinates, colors, line, rectangle, text, z-order) and direct menu exposure via `&mut Ui`.

### Architecture & Safety
- [`architecture/dependencies.md`](./architecture/dependencies.md) — Justified dependency choices (`dear-imgui-rs`, `dear-imgui-glow`, `detour`, `windows-sys`, `glow`, future `dear-imgui-ash`) and Cargo feature flags.
- [`architecture/multi-backend.md`](./architecture/multi-backend.md) — Internal `Presenter` abstraction and separation between OpenGL and Vulkan backends.
- [`architecture/lifecycle-and-safety.md`](./architecture/lifecycle-and-safety.md) — State machine, GPU resource cleanup on the render thread, hook drain before `FreeLibrary`, and `catch_unwind` FFI safety.

### Graphics Backends
- [`backends/opengl-windows.md`](./backends/opengl-windows.md) — `opengl32.dll!wglSwapBuffers` hook, resizing/DPI, context switches, and RAII OpenGL Core Profile state guard.
- [`backends/vulkan-roadmap.md`](./backends/vulkan-roadmap.md) — Architecture notes and constraints for the future Vulkan presenter (`dear-imgui-ash`, dynamic rendering, hooking).

### Window & Input
- [`input/window-and-input.md`](./input/window-and-input.md) — Single `WndProc` subclassing, ImGui routing, `WM_INPUT`/mouse/keyboard blocking, key event forwarding to the client, cursor handling, and clean removal.
