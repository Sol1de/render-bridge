# 2D Canvas & ImGui Menu

## Immediate Per-Frame Model

On every frame, the canvas starts empty. Any primitive omitted on the next frame automatically disappears. `render-bridge` retains no scene state and provides no built-in animation engine: the client computes its own per-frame positions and colors (using `delta_time()` if needed).

---

## Coordinate System & Colors

- **Origin `(0.0, 0.0)`**: **top-left** corner of the window client area (Dear ImGui convention and standard 2D screen space).
- **Axes**: `+X` right, `+Y` down.
- **Units**: client-area pixels matching `FrameContext::viewport()`.
- **Colors**: dedicated `Color` type (RGBA, constructible via `Color::rgba8(r, g, b, a)` / `Color::rgba_f32(r, g, b, a)`), internally converted to the format expected by Dear ImGui.

```rust
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}
```

---

## Canvas Primitives (`Canvas`)

Each canvas command maps directly onto Dear ImGui's `BackgroundDrawList`:

| Method | Essential parameters | Typical usage |
| --- | --- | --- |
| `line(from, to, color, thickness)` | `[f32; 2]`, `[f32; 2]`, `Color`, `f32` | Tracers, skeletons, dividers |
| `rect(min, max, color, thickness)` | `[f32; 2]`, `[f32; 2]`, `Color`, `f32` | ESP boxes (outline) |
| `rect_filled(min, max, color)` | `[f32; 2]`, `[f32; 2]`, `Color` | HUD backgrounds, health bars |
| `text(pos, color, text)` | `[f32; 2]`, `Color`, `&str` | Name tags above boxes, HUD counters |

Simple extensions acceptable upfront or as minor additions:
- Optional corner rounding (`rounding: f32`, default `0.0`) on rectangles, or `rect_rounded` / `rect_filled_rounded`.
- Text uses the ImGui font atlas loaded by `render-bridge` (UTF-8 / Latin characters by default; standard ImGui font size initially).

---

## ImGui Menu (`FrameContext::menu`)

- The client calls `ctx.menu(|ui| { ... })` **only** when it wants to display a menu on the current frame.
- `ui` is directly `&mut dear_imgui_rs::Ui`: no custom widget facade layer.
- One or multiple ImGui windows may be built inside the `menu` closure within the same frame.
- **Menu-open detection**:
  - If `ctx.menu(...)` is called during the frame → `menu_open = true` for input routing.
  - If `ctx.menu(...)` is **not** called during the frame → `menu_open = false` at the end of that frame, and inputs immediately pass through to the host application.

---

## Draw Order (Z-Order)

Within the same frame, both layers share a single ImGui `DrawData`:
1. **Canvas primitives** (modules / HUD / ESP): emitted on the **`BackgroundDrawList`** (in client call order).
2. **Menu windows** (`ctx.menu(|ui| ...)`): rendered on top of primitives by Dear ImGui.

This guarantees the menu remains readable and clickable even when visual overlays cover the screen.
