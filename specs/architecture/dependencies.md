# Dependencies & Cargo Layout

## Chosen Dependencies

| Crate | Role | Rationale |
| --- | --- | --- |
| `dear-imgui-rs` | Dear ImGui context, `Ui`, `DrawList`, `DrawData` | Modern, actively maintained Rust bindings for Dear ImGui. Re-exported to expose `&mut imgui::Ui` to clients without version mismatches. |
| `dear-imgui-glow` | OpenGL renderer backend for `dear-imgui-rs` | Same release train and `DrawData` types as `dear-imgui-rs` and future `dear-imgui-ash`. Avoids the incompatibility of legacy `imgui-glow-renderer` (`imgui-rs`). |
| `glow` | OpenGL function pointer loader | Used by `dear-imgui-glow` and by the RAII OpenGL state save/restore guard. |
| `detour` (`darfink/detour-rs`) | Native function inline hooking | Actively maintained (stable Rust, 2024 edition), type-safe API, supports chained detours (coexists cleanly with overlays such as Discord/OBS). |
| `windows-sys` | Win32 FFI bindings | Lightweight, fast compile times, granular feature flags (`Win32_Foundation`, `Win32_Graphics_Gdi`, `Win32_Graphics_OpenGL`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Input_KeyboardAndMouse`, `Win32_System_LibraryLoader`). |
| `thiserror` | Public `Error` type definitions | Ergonomic, zero runtime overhead. |
| `log` | Internal error/warning logging | Standard logging facade: does not force a logger implementation on the consuming client. |

### Future Dependency (Vulkan — Post Phase 1)
- `dear-imgui-ash` + `ash`: added only when implementing the Vulkan presenter (see [`backends/vulkan-roadmap.md`](../backends/vulkan-roadmap.md)).

### Explicitly Excluded Dependencies
- **`mc-bridge`, JNI, GLFW, Minecraft**: strictly forbidden in `render-bridge` (clean separation of responsibilities).
- **`wgpu`**: creates its own device/swapchain, unsuitable for drawing into a host-owned GPU context.
- **`imgui` / `imgui-glow-renderer` (`imgui-rs`)**: incompatible with `dear-imgui-ash`; replaced by the unified `dear-imgui-rs` ecosystem.

---

## Cargo Feature Flags

To prepare OpenGL + Vulkan coexistence without bloating builds:

```toml
[features]
default = ["opengl"]
opengl = ["dep:dear-imgui-glow", "dep:glow"]
# Planned for the Vulkan phase:
# vulkan = ["dep:dear-imgui-ash", "dep:ash"]
```

## Platform Target

- The crate targets Windows x86_64 (`#[cfg(target_os = "windows")]`).
- The OpenGL validation test application (`REN-7`) lives under `examples/` (with its own `dev-dependencies` such as `glutin`/`winit` or raw Win32 so regular crate dependencies stay clean).
