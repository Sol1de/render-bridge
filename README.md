# render-bridge

A Rust library that draws a Dear ImGui menu and 2D visuals (lines, rectangles,
text) **inside the frames of an application already running in the current
process**, on Windows x64. It hooks the host's frame presentation
(`wglSwapBuffers` for OpenGL, Vulkan behind the `vulkan` feature), renders on
the host's render thread, restores the host graphics state, and tears itself
down cleanly on stop.

It is meant to be called from a DLL already loaded in the target process. The
public API exposes no OpenGL or Vulkan types and does not depend on any game or
engine. The crate is published on crates.io under the [MIT licence](LICENSE).

## Quick start

Add the dependency to your `Cargo.toml`:

```toml
[dependencies]
render-bridge = "0.1"
```

Run from a DLL loaded in a host that presents OpenGL frames. Never call
`install` or `stop` from `DllMain`:

```rust,no_run
use render_bridge::{Color, Error, FrameContext, install, stop};

fn start() -> Result<(), Error> {
    install(|ctx: &mut FrameContext<'_>| {
        let [w, h] = ctx.viewport();
        ctx.canvas()
            .line([0.0, 0.0], [w, h], Color::rgba8(255, 80, 80, 255), 1.5);
        ctx.menu(|ui| {
            ui.window("render-bridge").build(|| ui.text("Hello from Rust"));
        });
    })
}

fn shutdown() -> Result<(), Error> {
    // Unload the DLL only after stop() returns Ok(()).
    stop()
}
```

`install` returns `Error::UnsupportedBackend` when no supported graphics DLL is
loaded in the process. The callback runs once per host frame and receives the
viewport size, the frame delta time and the keyboard events of the frame. The
menu is the raw Dear ImGui `Ui`, re-exported as `render_bridge::imgui`.

`stop` frees GPU resources on the render thread, removes every hook and waits
for in-flight frames. On `Error::HookRemoveFailed` or `Error::ShutdownTimeout`
the DLL must stay loaded: see the `stop` documentation for the retry rules.

## Documentation

- [Technical specifications](specs/README.md): public API, architecture,
  lifecycle and safety, graphics backends, window and input handling.
- [Rust API documentation](https://docs.rs/render-bridge): signatures, types
  and errors.
- [Examples](examples/): `lifecycle` (install and stop), `opengl_test` (a
  minimal OpenGL host) and `injector` with `inject_payload` (the end-to-end
  injection scenario).

## Checks

Run Cargo from the project root on Windows x64:

```text
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --examples --locked
target\debug\examples\injector.exe
```

`injector` launches the in-repo `opengl_test` host, injects
`inject_payload.dll` into it twice and exits with code 0 when every check
passes; the per-check log is written to
`target\debug\examples\inject_payload.log`. CI runs the same checks in debug
and release on a GPU-less runner, using the Mesa llvmpipe software OpenGL
driver.
