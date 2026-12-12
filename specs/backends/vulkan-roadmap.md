# Vulkan Presenter (`REN-9`)

> **Status:** implemented behind the optional `vulkan` Cargo feature (`--features vulkan`).

## Stack

- `dear-imgui-rs` (shared `Context`, `DrawData`, `Canvas`, and client callback with the OpenGL backend).
- `dear-imgui-ash` with `default-features = false, features = ["dynamic-rendering"]` targeting **Vulkan 1.2 Dynamic Rendering** (`VK_KHR_dynamic_rendering`) and **Vulkan 1.3+ core dynamic rendering** (`vkCmdBeginRendering` / `vkCmdEndRendering`).
- `ash` (`default-features = false, features = ["debug", "std"]`), resolved dynamically via `GetModuleHandleA("vulkan-1.dll")` + `GetProcAddress` so `render-bridge` never statically links or forcibly loads `vulkan-1.dll`.

## Implemented Design

1. **Dynamic entry-point probing (`src/backend/vulkan/hook.rs`)**:
   - On `install()`, if `vulkan-1.dll` is loaded in the process, a lightweight helper `VkInstance` (kept alive until `stop()` to pin the ICD/implicit layer DLLs and provide `VkPhysicalDeviceMemoryProperties`) and a short-lived temporary `VkDevice` resolve the active device/layer addresses for `vkQueuePresentKHR`, `vkCreateSwapchainKHR`, `vkDestroySwapchainKHR`, `vkDestroyDevice`, and `vkGetDeviceQueue`, plus instance-level `vkCreateDevice`, `vkCreateWin32SurfaceKHR`, and `vkDestroySurfaceKHR`.
   - When both `opengl` and `vulkan` features are enabled, `backend::install()` installs hooks for every loaded graphics runtime; whichever API actually presents frames drives the session.
2. **Early and late injection**:
   - **Early load**: creation hooks (`vkCreateWin32SurfaceKHR`, `vkCreateDevice`, `vkGetDeviceQueue`, `vkCreateSwapchainKHR`) track the host `HWND`, `VkDevice`, graphics queue family, swapchain format/extent, and `VkImage` handles directly.
   - **Late injection**: when `vkQueuePresentKHR` observes a swapchain created before `install()`, it first calls the original `vkQueuePresentKHR` (so host wait semaphores are consumed cleanly) and returns `VK_ERROR_OUT_OF_DATE_KHR` once for that swapchain handle. The host's normal swapchain recreation path invokes `vkCreateSwapchainKHR`, capturing the host `VkDevice`, format, extent, and images without restarting the host process.
3. **Rendering & resizing (`src/backend/vulkan/mod.rs`)**:
   - `VulkanPresenter` implements the internal `Presenter` trait behind the shared `FrameSession<VulkanPresenter>`.
   - Each frame waits on its in-flight fence slot, transitions the target swapchain image `PRESENT_SRC_KHR → COLOR_ATTACHMENT_OPTIMAL`, renders ImGui via dynamic rendering with `VK_ATTACHMENT_LOAD_OP_LOAD`, transitions back to `PRESENT_SRC_KHR`, submits waiting on the host's `pWaitSemaphores`, and forwards a per-image `render_finished` semaphore to the original `vkQueuePresentKHR`.
   - On `vkDestroySwapchainKHR` / resize, swapchain-bound `VkImageView`s and semaphores are released before host swapchain destruction and recreated on the next present while keeping `AshRenderer` and `dear_imgui_rs::Context` alive (recreating the full presenter only if the device, queue, or format changes).
4. **Shutdown synchronization (`stop()`)**:
   - Transitions state to `Stopping`, restores `WndProc`, waits on `SHUTDOWN_CVAR` (with a 2s timeout) for the render thread to run `VulkanPresenter::destroy()` (`vkDeviceWaitIdle`, `AshRenderer::shutdown`, destroying fences/semaphores/command pool/image views), disables all detours atomically, drains in-flight hook counters, and destroys the helper `VkInstance`.

## Verification

- Unit and hook tests: `cargo test --no-default-features --features vulkan` and `cargo test --all-features`.
- End-to-end DLL injection against the standalone Vulkan 1.3 host:
  ```text
  cargo build --examples --all-features
  target\debug\examples\injector.exe target\debug\examples\vulkan_test.exe
  ```
