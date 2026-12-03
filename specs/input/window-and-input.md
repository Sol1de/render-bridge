# Window, `WndProc` & Input Capture

## Single Window Subclassing

During initialization on the host application's `HWND`, `render-bridge` subclasses the window **once** via `SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ...)` and stores the original procedure pointer (`ORIG_WNDPROC`).

- If `HWND` changes (window recreation), the previous `HWND` is restored before subclassing the new one.
- On `stop()`, `ORIG_WNDPROC` is restored and `WNDPROC_IN_FLIGHT` is drained before any DLL unload (see [`architecture/lifecycle-and-safety.md`](../architecture/lifecycle-and-safety.md)).
- `WndProc` is wrapped in `std::panic::catch_unwind` and always delegates unblocked messages to `CallWindowProcW(ORIG_WNDPROC, ...)`.

---

## Menu Toggle Shortcut: Client Responsibility

`render-bridge` does not hardcode a key to open or close the menu.

- Inside `WndProc`, each keyboard transition (`WM_KEYDOWN`, `WM_KEYUP`, `WM_SYSKEYDOWN`, `WM_SYSKEYUP`) is converted into a `KeyEvent` and pushed into a bounded, synchronized queue.
- On the next frame, the client reads `ctx.key_events()`, checks its own shortcut, and decides whether to call `ctx.menu(|ui| ...)`.

---

## Input Routing by Menu State

The atomic `menu_open` flag tracks whether the client called `ctx.menu(...)` on the latest frame.

### Menu Closed (`menu_open == false`)
- **No messages are blocked**: all mouse, keyboard, and `WM_INPUT` messages pass straight through to `ORIG_WNDPROC`.
- Keyboard transitions are still copied non-blockingly into `ctx.key_events()`.

### Menu Open (`menu_open == true`)
1. Mouse, wheel, keyboard, and text messages (`WM_MOUSEMOVE`, `WM_LBUTTONDOWN`/`UP`, `WM_RBUTTONDOWN`/`UP`, `WM_MBUTTONDOWN`/`UP`, `WM_MOUSEWHEEL`, `WM_KEYDOWN`/`UP`, `WM_CHAR`, etc.) are forwarded to `ImGuiIO`.
2. **Raw Input (`WM_INPUT`)**: **not forwarded** to the host application while the menu is open (stops camera rotation without ever unregistering the host's Raw Input devices).
3. **Mouse messages**: **not forwarded** to the host application while the menu is open.
4. **Keyboard messages (`WM_KEYDOWN`/`UP`/`WM_CHAR`)**: blocked whenever ImGui requests them (`io.want_capture_keyboard()`), allowing typing in menu text fields without triggering host keybinds.
   - *Exception:* keyboard transitions are still recorded in `key_events()` so the client can always close the menu with its shortcut even while ImGui captures the keyboard.

---

## Cursor Management: Separation of Responsibilities

To keep `render-bridge` **100% independent of Minecraft and GLFW**:

- **Handled by `render-bridge` (generic Win32)**:
  - blocks `WM_INPUT` and mouse messages in `WndProc` while `menu_open == true`;
  - handles `WM_SETCURSOR` (when in `HTCLIENT`) while `menu_open == true` to display the Windows cursor matching ImGui's active cursor (`IDC_ARROW`, `IDC_IBEAM`, etc.) without letting the host hide it on that message.
- **Handled by the consuming client (e.g. Minecraft client in `REN-8`)**:
  - when the host application actively locks/re-captures the mouse every frame (as Minecraft does via GLFW `GLFW_CURSOR_DISABLED` + `ClipCursor`), the **client** — when toggling `menu_open` — asks the host/game to release and later re-acquire the cursor (normal cursor mode via the game / `mc-bridge`).

This keeps `render-bridge` completely free of GLFW coupling while preventing Minecraft from recapturing the cursor on the next frame.
