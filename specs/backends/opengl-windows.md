# OpenGL Backend — Windows

## Hook Target

- **Module**: `opengl32.dll`
- **Symbol**: `wglSwapBuffers(hdc: HDC) -> BOOL`
- **Library**: `detour` (`darfink/detour-rs`)

**Why `wglSwapBuffers`:** on Windows, LWJGL/GLFW (Minecraft) and most modern OpenGL applications call `wglSwapBuffers` on the render thread with an already-active OpenGL context (`wglGetCurrentContext()` non-null). `gdi32.dll!SwapBuffers` is an indirect GDI entry point that may be bypassed depending on ICD drivers.

---

## Per-Frame Hook Execution Flow

On each call to `wglSwapBuffers(hdc)`:

1. Increment `PRESENT_IN_FLIGHT` (RAII guard).
2. If state is `Stopping` → destroy GL/ImGui resources on this context, signal `stop()`, call original, and return.
3. Verify a valid OpenGL context is current (`wglGetCurrentContext() != null`) and resolve `HWND` (`WindowFromDC(hdc)`). If unavailable or client area size is zero (`0x0`, minimized window), skip drawing and call original.
4. Detect **`HGLRC` or `HWND` changes** (e.g. fullscreen toggle / context recreation): if the context changed, cleanly reinitialize the OpenGL presenter (and `WndProc` subclassing if `HWND` changed).
5. **Lazy initialization** on the first valid frame:
   - create `glow::Context` via `wglGetProcAddress` + `GetProcAddress(opengl32.dll)`;
   - create `dear_imgui_rs::Context` and `dear_imgui_glow::AutoRenderer` (or `Renderer`);
   - install `WndProc` subclassing on `HWND` (once).
6. Update `ImGuiIO`:
   - `DisplaySize` from `GetClientRect(hwnd)` (natively handles **window resizing** every frame);
   - `DeltaTime` from `std::time::Instant` (clamped, e.g. `[1e-5, 0.25]`).
7. Inside `catch_unwind` + RAII OpenGL state guard:
   1. execute the client callback (`FrameContext` → `Canvas` primitives + optional `menu`);
   2. generate ImGui `DrawData` and render it via `dear-imgui-glow`;
   3. restore OpenGL state (guaranteed by RAII `Drop`, even on error or panic).
8. Call the original `wglSwapBuffers` **exactly once** and return its result.

---

## OpenGL State Save & Restore (Core Profile)

Modern Minecraft (1.21+) and many engines run on **OpenGL 3.2+ Core Profile**, where `glPushAttrib` / `glPopAttrib` do not exist and produce GL errors.  
Additionally, ImGui renderers do not always preserve every state critical to a game engine (notably sRGB framebuffer mode or OpenGL 3.3 sampler bindings).

An RAII guard (`GlStateGuard`) captures state before rendering and restores it in `Drop`:

- **Pipeline & bindings**: `CURRENT_PROGRAM`, `VERTEX_ARRAY_BINDING`, `ARRAY_BUFFER_BINDING`, `ELEMENT_ARRAY_BUFFER_BINDING`, `DRAW_FRAMEBUFFER_BINDING` / `READ_FRAMEBUFFER_BINDING`.
- **Textures & samplers**: `ACTIVE_TEXTURE`, `TEXTURE_BINDING_2D` (unit 0 and active unit), `SAMPLER_BINDING` (OpenGL 3.3+: bind `0` during ImGui draw, then restore).
- **Viewport & rasterizer**: `VIEWPORT`, `SCISSOR_BOX`, `POLYGON_MODE` (where supported), `COLOR_WRITEMASK`.
- **Capabilities (`glIsEnabled` / `glEnable` / `glDisable`)**:
  - `GL_BLEND` (+ `BLEND_SRC_RGB`, `BLEND_DST_RGB`, `BLEND_SRC_ALPHA`, `BLEND_DST_ALPHA`, `BLEND_EQUATION_RGB`, `BLEND_EQUATION_ALPHA`);
  - `GL_SCISSOR_TEST`, `GL_DEPTH_TEST`, `GL_CULL_FACE`, `GL_STENCIL_TEST`;
  - **`GL_FRAMEBUFFER_SRGB`** (disable during ImGui rendering if enabled, then restore, to prevent washed-out colors);
  - `GL_PRIMITIVE_RESTART` (if applicable).
- **Pixel store** (during initial font atlas upload): `GL_PIXEL_UNPACK_BUFFER_BINDING`, `GL_UNPACK_ROW_LENGTH`, `GL_UNPACK_ALIGNMENT`.

Before invoking ImGui, a minimal known state is bound (default framebuffer `0`, sampler `0`, `GL_FRAMEBUFFER_SRGB` disabled, `COLOR_WRITEMASK` all `true`), and `Drop` restores the exact host state.
