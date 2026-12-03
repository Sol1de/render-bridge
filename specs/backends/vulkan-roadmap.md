# Roadmap — Vulkan Presenter (`REN-9`)

> **Status:** deferred / optional. Only start once a real target session (e.g. Minecraft 26.2+ / 26.4 running Vulkan) is available for hands-on testing.

## Planned Stack

- `dear-imgui-rs` (already used by the OpenGL backend — same `Context`, same `DrawData`, same client callback).
- `dear-imgui-ash` (same release train as `dear-imgui-rs`), configured for **Vulkan 1.2 Dynamic Rendering** (`VK_KHR_dynamic_rendering` / core 1.3), matching Minecraft's announced Vulkan requirements.
- `ash` for low-level Vulkan bindings.

## Specific Constraints to Address Before Implementation

Unlike OpenGL, where `wglSwapBuffers` + `wglGetCurrentContext()` are enough to draw into an already-running process, Vulkan has no implicit per-thread context:

1. **Objects required by `dear-imgui-ash`**: `VkInstance`, `VkPhysicalDevice`, `VkDevice`, the graphics `VkQueue` + its `queueFamilyIndex`, `VkSwapchainKHR`, its `VkImage` / `VkImageView` handles, and its `VkFormat`.
2. **Impact on hooking**: hooking only `vkQueuePresentKHR` after game startup does not directly yield all of these handles. When `REN-9` begins, evaluate and choose between:
   - early loading / hooking creation entry points (`vkCreateDevice`, `vkCreateSwapchainKHR`, `vkGetDeviceQueue`);
   - or a dedicated mechanism compatible with late injection depending on how the target session exposes Vulkan.
3. **Resizing (`VK_ERROR_OUT_OF_DATE_KHR` / swapchain recreation)**: `VkImageView` handles and dynamic pipelines tied to extent/format must be recreated on subsequent `vkCreateSwapchainKHR` calls.
4. **Shutdown synchronization (`stop()`)**: wait for GPU idle (`vkDeviceWaitIdle` or dedicated fences) before freeing `dear-imgui-ash` buffers/pipelines and unloading the DLL.

These details will be refined in this document once `REN-9` is activated.
