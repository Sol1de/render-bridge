pub(crate) mod hook;

use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use ash::vk;
use dear_imgui_ash::{
    AshRenderer, AshRendererConfig, DynamicRendering, Options, TextureRetirementBatch,
};

use super::{Presenter, lock_unpoison};

const IN_FLIGHT_FRAMES: usize = 3;

#[derive(Clone, Copy)]
struct DynamicRenderingFns {
    cmd_begin_rendering: vk::PFN_vkCmdBeginRendering,
    cmd_end_rendering: vk::PFN_vkCmdEndRendering,
}

impl DynamicRenderingFns {
    unsafe fn load(
        device: vk::Device,
        get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr,
    ) -> Result<Self, String> {
        let load_pair = |begin: &CStr, end: &CStr| -> Option<Self> {
            let b = unsafe { get_device_proc_addr(device, begin.as_ptr()) }?;
            let e = unsafe { get_device_proc_addr(device, end.as_ptr()) }?;
            Some(Self {
                cmd_begin_rendering: unsafe {
                    std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCmdBeginRendering>(
                        b,
                    )
                },
                cmd_end_rendering: unsafe {
                    std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCmdEndRendering>(e)
                },
            })
        };

        load_pair(c"vkCmdBeginRendering", c"vkCmdEndRendering")
            .or_else(|| load_pair(c"vkCmdBeginRenderingKHR", c"vkCmdEndRenderingKHR"))
            .ok_or_else(|| {
                "Vulkan device does not expose dynamic rendering (vkCmdBeginRendering / vkCmdBeginRenderingKHR)"
                    .to_string()
            })
    }

    unsafe fn begin(&self, cmd: vk::CommandBuffer, info: &vk::RenderingInfo<'_>) {
        unsafe { (self.cmd_begin_rendering)(cmd, info) };
    }

    unsafe fn end(&self, cmd: vk::CommandBuffer) {
        unsafe { (self.cmd_end_rendering)(cmd) };
    }
}

pub(crate) struct SwapchainInit {
    pub(crate) id: u64,
    pub(crate) swapchain: vk::SwapchainKHR,
    pub(crate) format: vk::Format,
    pub(crate) extent: vk::Extent2D,
    pub(crate) images: Arc<[vk::Image]>,
}

pub(crate) struct VulkanInit {
    pub(crate) instance: ash::Instance,
    pub(crate) physical_device: vk::PhysicalDevice,
    pub(crate) device: ash::Device,
    pub(crate) get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr,
    pub(crate) queue: vk::Queue,
    pub(crate) queue_family_index: u32,
    pub(crate) swapchain: SwapchainInit,
}

struct FrameSlot {
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    fence_in_flight: bool,
    pending_retirement: Option<TextureRetirementBatch>,
}

struct SwapchainImage {
    image: vk::Image,
    image_view: vk::ImageView,
    render_finished: vk::Semaphore,
}

/// Swapchain-bound Vulkan resources (`VkImageView` + `render_finished` semaphores) shared behind a
/// mutex so `vkDestroySwapchainKHR` can destroy them before the host swapchain from any thread.
pub(crate) struct SharedSwapchainResources {
    device: ash::Device,
    queue: vk::Queue,
    swapchain_id: u64,
    swapchain: vk::SwapchainKHR,
    extent: vk::Extent2D,
    images: Vec<SwapchainImage>,
    // Track submitted overlay fences so cross-thread `vkDestroySwapchainKHR` can wait on them
    // via thread-safe `vkWaitForFences` without touching `self.queue`.
    in_flight_fences: [Option<vk::Fence>; IN_FLIGHT_FRAMES],
}

// Vulkan device/queue/swapchain/image-view/semaphore/fence handles are externally synchronized via
// the owning `Mutex<SharedSwapchainResources>`.
unsafe impl Send for SharedSwapchainResources {}

impl SharedSwapchainResources {
    fn wait_in_flight_fences(&mut self) {
        let mut fences = [vk::Fence::null(); IN_FLIGHT_FRAMES];
        let mut count = 0;
        for fence in self.in_flight_fences.iter_mut().filter_map(Option::take) {
            fences[count] = fence;
            count += 1;
        }
        if count > 0 {
            let _ = unsafe {
                self.device
                    .wait_for_fences(&fences[..count], true, u64::MAX)
            };
        }
    }

    fn clear(&mut self, wait_queue: bool) {
        if !self.images.is_empty() {
            if wait_queue {
                // Render-thread path only: wait for the present queue so `render_finished`
                // semaphores are idle before destruction.
                let _ = unsafe { self.device.queue_wait_idle(self.queue) };
            }
            let old = std::mem::take(&mut self.images);
            destroy_swapchain_images(&self.device, old);
        }
        self.in_flight_fences = [None; IN_FLIGHT_FRAMES];
        self.swapchain_id = 0;
        self.swapchain = vk::SwapchainKHR::null();
        self.extent = vk::Extent2D::default();
    }

    pub(crate) fn clear_if_matches(&mut self, device: vk::Device, swapchain: vk::SwapchainKHR) {
        if self.device.handle() != device || self.swapchain != swapchain {
            return;
        }
        // Cross-thread path: never call `vkQueueWaitIdle` on `self.queue` (external sync violation
        // if the render thread is submitting concurrently). Wait on our overlay fences instead;
        // Vulkan already requires the host to finish present uses before `vkDestroySwapchainKHR`.
        self.wait_in_flight_fences();
        self.clear(false);
    }

    #[cfg(test)]
    pub(crate) fn has_live_views(&self) -> bool {
        !self.images.is_empty()
    }
}

/// Vulkan presenter backed by `dear-imgui-ash` using dynamic rendering (`VK_KHR_dynamic_rendering` / core 1.3).
pub(crate) struct VulkanPresenter {
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    dynamic_rendering: DynamicRenderingFns,
    format: vk::Format,
    swapchain_res: Arc<Mutex<SharedSwapchainResources>>,
    frames: Vec<FrameSlot>,
    frame_index: usize,
    renderer: AshRenderer,
    pending_image_index: Option<usize>,
    pending_wait_semaphores: Vec<vk::Semaphore>,
    wait_stages: Vec<vk::PipelineStageFlags>,
    signal_semaphore: Option<vk::Semaphore>,
    destroyed: bool,
}

impl VulkanPresenter {
    pub(crate) fn new(
        init: VulkanInit,
        imgui_ctx: &mut dear_imgui_rs::Context,
    ) -> Result<Self, String> {
        let dynamic_rendering =
            unsafe { DynamicRenderingFns::load(init.device.handle(), init.get_device_proc_addr)? };

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(init.queue_family_index);
        let command_pool = unsafe { init.device.create_command_pool(&pool_info, None) }
            .map_err(|e| format!("vkCreateCommandPool failed: {e}"))?;

        let swapchain_images = match create_swapchain_images(
            &init.device,
            init.swapchain.format,
            &init.swapchain.images,
        ) {
            Ok(imgs) => imgs,
            Err(err) => {
                unsafe { init.device.destroy_command_pool(command_pool, None) };
                return Err(err);
            }
        };

        let frames = match create_frame_slots(&init.device, command_pool, IN_FLIGHT_FRAMES) {
            Ok(slots) => slots,
            Err(err) => {
                destroy_swapchain_images(&init.device, swapchain_images);
                unsafe { init.device.destroy_command_pool(command_pool, None) };
                return Err(err);
            }
        };

        let config = AshRendererConfig::with_dynamic_rendering(
            init.device.clone(),
            init.queue,
            command_pool,
            DynamicRendering {
                color_attachment_format: init.swapchain.format,
                depth_attachment_format: None,
            },
        )
        .with_options(Options {
            in_flight_frames: frames.len(),
            framebuffer_srgb: is_srgb_format(init.swapchain.format),
            ..Options::default()
        });

        let renderer = match unsafe {
            AshRenderer::with_default_allocator(
                &init.instance,
                init.physical_device,
                config,
                imgui_ctx,
            )
        } {
            Ok(r) => r,
            Err(err) => {
                destroy_frame_slots(&init.device, frames);
                destroy_swapchain_images(&init.device, swapchain_images);
                unsafe { init.device.destroy_command_pool(command_pool, None) };
                return Err(err.to_string());
            }
        };

        let swapchain_res = Arc::new(Mutex::new(SharedSwapchainResources {
            device: init.device.clone(),
            queue: init.queue,
            swapchain_id: init.swapchain.id,
            swapchain: init.swapchain.swapchain,
            extent: init.swapchain.extent,
            images: swapchain_images,
            in_flight_fences: [None; IN_FLIGHT_FRAMES],
        }));

        Ok(Self {
            device: init.device,
            queue: init.queue,
            command_pool,
            dynamic_rendering,
            format: init.swapchain.format,
            swapchain_res,
            frames,
            frame_index: 0,
            renderer,
            pending_image_index: None,
            pending_wait_semaphores: Vec::new(),
            wait_stages: Vec::new(),
            signal_semaphore: None,
            destroyed: false,
        })
    }

    pub(crate) fn device_handle(&self) -> vk::Device {
        self.device.handle()
    }

    pub(crate) fn swapchain_id(&self) -> u64 {
        lock_unpoison(&self.swapchain_res).swapchain_id
    }

    pub(crate) fn swapchain_handle(&self) -> vk::SwapchainKHR {
        lock_unpoison(&self.swapchain_res).swapchain
    }

    pub(crate) fn swapchain_resources(&self) -> Arc<Mutex<SharedSwapchainResources>> {
        Arc::clone(&self.swapchain_res)
    }

    pub(crate) fn queue_handle(&self) -> vk::Queue {
        self.queue
    }

    pub(crate) fn format(&self) -> vk::Format {
        self.format
    }

    pub(crate) fn set_present_target(
        &mut self,
        image_index: usize,
        wait_semaphores: &[vk::Semaphore],
    ) {
        self.pending_image_index = Some(image_index);
        self.pending_wait_semaphores.clear();
        self.pending_wait_semaphores
            .extend_from_slice(wait_semaphores);
        self.signal_semaphore = None;
    }

    pub(crate) fn take_signal_semaphore(&mut self) -> Option<vk::Semaphore> {
        self.pending_image_index = None;
        self.pending_wait_semaphores.clear();
        self.signal_semaphore.take()
    }

    /// Waits for in-flight overlay submissions and destroys swapchain-bound image views and
    /// present semaphores while keeping `AshRenderer` and `ImGui::Context` alive.
    pub(crate) fn clear_swapchain(&mut self) {
        if self.destroyed {
            return;
        }
        self.wait_all_in_flight_fences();
        lock_unpoison(&self.swapchain_res).clear(true);
    }

    /// Rebinds swapchain views and semaphores after a resize with the same format.
    pub(crate) fn update_swapchain(&mut self, target: SwapchainInit) -> Result<(), String> {
        if self.destroyed {
            return Err("Vulkan presenter already destroyed".into());
        }
        if target.format != self.format {
            return Err(format!(
                "swapchain format changed from {:?} to {:?}",
                self.format, target.format
            ));
        }
        self.clear_swapchain();
        let new_images = create_swapchain_images(&self.device, target.format, &target.images)?;
        let mut res = lock_unpoison(&self.swapchain_res);
        res.swapchain_id = target.id;
        res.swapchain = target.swapchain;
        res.extent = target.extent;
        res.images = new_images;
        Ok(())
    }

    fn wait_all_in_flight_fences(&mut self) {
        let mut fences = [vk::Fence::null(); IN_FLIGHT_FRAMES];
        let mut count = 0;
        for slot in &self.frames {
            if slot.fence_in_flight {
                fences[count] = slot.fence;
                count += 1;
            }
        }
        if count > 0 {
            let _ = unsafe {
                self.device
                    .wait_for_fences(&fences[..count], true, u64::MAX)
            };
        }
        for slot in &mut self.frames {
            if slot.fence_in_flight {
                if let Some(batch) = slot.pending_retirement.take() {
                    let _ = unsafe {
                        self.renderer
                            .complete_texture_retirements_with_fences(batch, &[slot.fence])
                    };
                }
                slot.fence_in_flight = false;
            }
        }
    }
}

impl Presenter for VulkanPresenter {
    fn render(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) -> Result<(), String> {
        if self.destroyed {
            return Err("Vulkan presenter already destroyed".into());
        }
        if crate::state::lifecycle_state() == crate::state::LifecycleState::Stopping {
            return Ok(());
        }
        let image_index = self
            .pending_image_index
            .ok_or_else(|| "missing Vulkan present target".to_string())?;

        let slot_idx = self.frame_index;
        let slot = &mut self.frames[slot_idx];
        if slot.fence_in_flight {
            unsafe { self.device.wait_for_fences(&[slot.fence], true, u64::MAX) }
                .map_err(|e| format!("vkWaitForFences failed: {e}"))?;
            if let Some(batch) = slot.pending_retirement.take() {
                let _ = unsafe {
                    self.renderer
                        .complete_texture_retirements_with_fences(batch, &[slot.fence])
                };
            }
            slot.fence_in_flight = false;
        }

        let consumer = self
            .renderer
            .renderer_consumer()
            .map_err(|e| e.to_string())?;
        let pending = imgui_ctx.try_render(consumer).map_err(|e| e.to_string())?;
        let (reconciled, retirement_batch) = self
            .renderer
            .prepare_frame(pending)
            .map_err(|e| e.to_string())?;

        let cmd = slot.command_buffer;
        let fence = slot.fence;

        // Hold `swapchain_res` across recording + submit so a cross-thread `vkDestroySwapchainKHR`
        // cannot destroy the target image view or present semaphore while they are being recorded.
        let render_finished = {
            let mut swap_res = lock_unpoison(&self.swapchain_res);
            let target_image = swap_res
                .images
                .get(image_index)
                .ok_or_else(|| format!("swapchain image index {image_index} out of bounds"))?;
            let swap_image = target_image.image;
            let swap_view = target_image.image_view;
            let render_finished = target_image.render_finished;
            let extent = swap_res.extent;

            unsafe {
                self.device
                    .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                    .map_err(|e| format!("vkResetCommandBuffer failed: {e}"))?;
                let begin_info = vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
                self.device
                    .begin_command_buffer(cmd, &begin_info)
                    .map_err(|e| format!("vkBeginCommandBuffer failed: {e}"))?;

                // Transition swapchain image from PRESENT_SRC_KHR -> COLOR_ATTACHMENT_OPTIMAL.
                // When the host passed no wait semaphores, wait for prior stages and flush memory
                // writes explicitly so LOAD_OP_LOAD sees host render/blit output on the same queue.
                let (src_stage, src_access) = if self.pending_wait_semaphores.is_empty() {
                    (
                        vk::PipelineStageFlags::ALL_COMMANDS,
                        vk::AccessFlags::MEMORY_WRITE,
                    )
                } else {
                    (
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::AccessFlags::empty(),
                    )
                };
                let to_color = vk::ImageMemoryBarrier::default()
                    .src_access_mask(src_access)
                    .dst_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    )
                    .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(swap_image)
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    cmd,
                    src_stage,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_color],
                );

                let color_attachment = vk::RenderingAttachmentInfo::default()
                    .image_view(swap_view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::LOAD)
                    .store_op(vk::AttachmentStoreOp::STORE);
                let rendering_info = vk::RenderingInfo::default()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent,
                    })
                    .layer_count(1)
                    .color_attachments(std::slice::from_ref(&color_attachment));

                self.dynamic_rendering.begin(cmd, &rendering_info);
                let draw_res = self.renderer.cmd_draw(cmd, reconciled);
                self.dynamic_rendering.end(cmd);

                // `AshRenderer::cmd_draw` advances its internal frame-mesh ring on entry; advance
                // `frame_index` here so both rings stay aligned even if draw or submit returns Err.
                self.frame_index = (slot_idx + 1) % self.frames.len();

                if let Err(err) = draw_res {
                    let _ = self.device.end_command_buffer(cmd);
                    return Err(err.to_string());
                }

                // Transition swapchain image back to PRESENT_SRC_KHR for the host presentation call.
                let to_present = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(swap_image)
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_present],
                );

                self.device
                    .end_command_buffer(cmd)
                    .map_err(|e| format!("vkEndCommandBuffer failed: {e}"))?;

                swap_res.in_flight_fences[slot_idx] = None;
                self.device
                    .reset_fences(&[fence])
                    .map_err(|e| format!("vkResetFences failed: {e}"))?;

                self.wait_stages.clear();
                self.wait_stages.resize(
                    self.pending_wait_semaphores.len(),
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                );

                let submit_info = vk::SubmitInfo::default()
                    .wait_semaphores(&self.pending_wait_semaphores)
                    .wait_dst_stage_mask(&self.wait_stages)
                    .command_buffers(std::slice::from_ref(&cmd))
                    .signal_semaphores(std::slice::from_ref(&render_finished));

                self.device
                    .queue_submit(self.queue, std::slice::from_ref(&submit_info), fence)
                    .map_err(|e| format!("vkQueueSubmit failed: {e}"))?;
                swap_res.in_flight_fences[slot_idx] = Some(fence);
            }
            render_finished
        };

        let slot = &mut self.frames[slot_idx];
        slot.fence_in_flight = true;
        slot.pending_retirement = retirement_batch;
        self.signal_semaphore = Some(render_finished);
        Ok(())
    }

    fn destroy(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        // Wait for all GPU work before releasing renderer resources, command pool, and swapchain views.
        let _ = unsafe { self.device.device_wait_idle() };
        if let Err(err) = self.renderer.shutdown(imgui_ctx) {
            log::warn!("failed to shut down Vulkan ImGui renderer: {err}");
        }
        // Clear shared swapchain state (including `in_flight_fences`) before destroying fences so
        // no cross-thread `vkDestroySwapchainKHR` can wait on a destroyed fence handle.
        lock_unpoison(&self.swapchain_res).clear(false);
        let frames = std::mem::take(&mut self.frames);
        destroy_frame_slots(&self.device, frames);
        if self.command_pool != vk::CommandPool::null() {
            unsafe { self.device.destroy_command_pool(self.command_pool, None) };
            self.command_pool = vk::CommandPool::null();
        }
    }
}

impl Drop for VulkanPresenter {
    fn drop(&mut self) {
        if !self.destroyed {
            self.destroyed = true;
            log::warn!(
                "VulkanPresenter dropped without explicit destroy(); skipping Vulkan teardown"
            );
        }
    }
}

fn is_srgb_format(format: vk::Format) -> bool {
    matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    )
}

fn color_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

fn create_swapchain_images(
    device: &ash::Device,
    format: vk::Format,
    images: &[vk::Image],
) -> Result<Vec<SwapchainImage>, String> {
    let mut out = Vec::with_capacity(images.len());
    for &image in images {
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(color_subresource_range());
        let image_view = match unsafe { device.create_image_view(&view_info, None) } {
            Ok(v) => v,
            Err(e) => {
                destroy_swapchain_images(device, out);
                return Err(format!("vkCreateImageView failed: {e}"));
            }
        };
        let sem_info = vk::SemaphoreCreateInfo::default();
        let render_finished = match unsafe { device.create_semaphore(&sem_info, None) } {
            Ok(s) => s,
            Err(e) => {
                unsafe { device.destroy_image_view(image_view, None) };
                destroy_swapchain_images(device, out);
                return Err(format!("vkCreateSemaphore failed: {e}"));
            }
        };
        out.push(SwapchainImage {
            image,
            image_view,
            render_finished,
        });
    }
    Ok(out)
}

fn destroy_swapchain_images(device: &ash::Device, images: Vec<SwapchainImage>) {
    for img in images {
        unsafe {
            device.destroy_semaphore(img.render_finished, None);
            device.destroy_image_view(img.image_view, None);
        }
    }
}

fn create_frame_slots(
    device: &ash::Device,
    command_pool: vk::CommandPool,
    count: usize,
) -> Result<Vec<FrameSlot>, String> {
    let alloc_info = vk::CommandBufferAllocateInfo::default()
        .command_pool(command_pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(count as u32);
    let cmd_bufs = unsafe { device.allocate_command_buffers(&alloc_info) }
        .map_err(|e| format!("vkAllocateCommandBuffers failed: {e}"))?;

    let mut slots = Vec::with_capacity(count);
    for command_buffer in cmd_bufs {
        let fence_info = vk::FenceCreateInfo::default();
        let fence = match unsafe { device.create_fence(&fence_info, None) } {
            Ok(f) => f,
            Err(e) => {
                destroy_frame_slots(device, slots);
                return Err(format!("vkCreateFence failed: {e}"));
            }
        };
        slots.push(FrameSlot {
            command_buffer,
            fence,
            fence_in_flight: false,
            pending_retirement: None,
        });
    }
    Ok(slots)
}

fn destroy_frame_slots(device: &ash::Device, slots: Vec<FrameSlot>) {
    for slot in slots {
        unsafe {
            device.destroy_fence(slot.fence, None);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::Color;
    use crate::backend::FrameSession;
    use ash::vk::Handle;
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryA,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CS_OWNDC, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        RegisterClassExW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos, WNDCLASSEXW,
        WS_POPUP,
    };

    pub(super) struct TestVkContext {
        pub(super) hwnd: HWND,
        pub(super) get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr,
        pub(super) instance: ash::Instance,
        pub(super) physical_device: vk::PhysicalDevice,
        pub(super) surface_loader: ash::khr::surface::Instance,
        win32_surface: ash::khr::win32_surface::Instance,
        pub(super) surface: vk::SurfaceKHR,
        pub(super) device: ash::Device,
        pub(super) queue: vk::Queue,
        pub(super) queue_family: u32,
        pub(super) swapchain_loader: ash::khr::swapchain::Device,
        pub(super) swapchain: vk::SwapchainKHR,
        pub(super) format: vk::Format,
        pub(super) extent: vk::Extent2D,
        pub(super) images: Vec<vk::Image>,
        pub(super) views: Vec<vk::ImageView>,
        command_pool: vk::CommandPool,
        cmd_buf: vk::CommandBuffer,
        image_avail: vk::Semaphore,
        host_done: vk::Semaphore,
        fence: vk::Fence,
    }

    fn create_test_window(width: i32, height: i32) -> HWND {
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name: Vec<u16> = "RenderBridgeTestVkWnd\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly once the class is already registered.
            RegisterClassExW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            assert!(!hwnd.is_null(), "CreateWindowExW failed");
            hwnd
        }
    }

    fn create_test_surface(
        win32_surface: &ash::khr::win32_surface::Instance,
        hwnd: HWND,
    ) -> vk::SurfaceKHR {
        let surface_info = vk::Win32SurfaceCreateInfoKHR::default()
            .hinstance(unsafe { GetModuleHandleW(std::ptr::null()) } as vk::HINSTANCE)
            .hwnd(hwnd as vk::HWND);
        unsafe { win32_surface.create_win32_surface(&surface_info, None) }
            .expect("vkCreateWin32SurfaceKHR")
    }

    /// A second window + swapchain on the same device; `swap_window` makes it the present target.
    pub(super) struct TestWindow {
        hwnd: HWND,
        surface: vk::SurfaceKHR,
        swapchain: vk::SwapchainKHR,
        format: vk::Format,
        extent: vk::Extent2D,
        images: Vec<vk::Image>,
        views: Vec<vk::ImageView>,
    }

    impl TestVkContext {
        pub(super) fn add_window(&mut self, width: i32, height: i32) -> TestWindow {
            let hwnd = create_test_window(width, height);
            let mut window = TestWindow {
                hwnd,
                surface: create_test_surface(&self.win32_surface, hwnd),
                swapchain: vk::SwapchainKHR::null(),
                format: vk::Format::UNDEFINED,
                extent: vk::Extent2D::default(),
                images: Vec::new(),
                views: Vec::new(),
            };
            self.swap_window(&mut window);
            self.recreate_swapchain(); // current swapchain is null here, so nothing is destroyed
            self.swap_window(&mut window);
            window
        }

        pub(super) fn swap_window(&mut self, w: &mut TestWindow) {
            std::mem::swap(&mut self.hwnd, &mut w.hwnd);
            std::mem::swap(&mut self.surface, &mut w.surface);
            std::mem::swap(&mut self.swapchain, &mut w.swapchain);
            std::mem::swap(&mut self.format, &mut w.format);
            std::mem::swap(&mut self.extent, &mut w.extent);
            std::mem::swap(&mut self.images, &mut w.images);
            std::mem::swap(&mut self.views, &mut w.views);
        }

        pub(super) fn destroy_window(&mut self, mut w: TestWindow) {
            unsafe {
                let _ = self.device.device_wait_idle();
                for view in w.views.drain(..) {
                    self.device.destroy_image_view(view, None);
                }
                self.swapchain_loader.destroy_swapchain(w.swapchain, None);
                self.surface_loader.destroy_surface(w.surface, None);
                DestroyWindow(w.hwnd);
            }
        }

        pub(super) fn new(width: i32, height: i32) -> Self {
            unsafe {
                let dll = LoadLibraryA(c"vulkan-1.dll".as_ptr().cast());
                assert!(!dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");
                let get_inst_sym = GetProcAddress(dll, c"vkGetInstanceProcAddr".as_ptr().cast())
                    .expect("vkGetInstanceProcAddr");
                let get_dev_sym = GetProcAddress(dll, c"vkGetDeviceProcAddr".as_ptr().cast())
                    .expect("vkGetDeviceProcAddr");
                let get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr =
                    std::mem::transmute(get_inst_sym);
                let get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr =
                    std::mem::transmute(get_dev_sym);

                let hwnd = create_test_window(width, height);

                let entry = ash::Entry::from_static_fn(ash::StaticFn {
                    get_instance_proc_addr,
                });
                let app_info = vk::ApplicationInfo::default()
                    .application_name(c"render-bridge-test")
                    .api_version(vk::API_VERSION_1_3);
                let inst_exts = [
                    ash::khr::surface::NAME.as_ptr(),
                    ash::khr::win32_surface::NAME.as_ptr(),
                ];
                let inst_info = vk::InstanceCreateInfo::default()
                    .application_info(&app_info)
                    .enabled_extension_names(&inst_exts);
                let instance = entry
                    .create_instance(&inst_info, None)
                    .expect("vkCreateInstance");

                let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
                let win32_surface = ash::khr::win32_surface::Instance::new(&entry, &instance);
                let surface = create_test_surface(&win32_surface, hwnd);

                let pds = instance
                    .enumerate_physical_devices()
                    .expect("enumerate_physical_devices");
                let (physical_device, queue_family) = pds
                    .into_iter()
                    .find_map(|pd| {
                        let exts = instance.enumerate_device_extension_properties(pd).ok()?;
                        let has_sc = exts.iter().any(|e| {
                            CStr::from_ptr(e.extension_name.as_ptr()) == ash::khr::swapchain::NAME
                        });
                        if !has_sc {
                            return None;
                        }
                        let qfs = instance.get_physical_device_queue_family_properties(pd);
                        qfs.iter().enumerate().find_map(|(i, qf)| {
                            let gfx = qf.queue_flags.contains(vk::QueueFlags::GRAPHICS);
                            let present = surface_loader
                                .get_physical_device_surface_support(pd, i as u32, surface)
                                .unwrap_or(false);
                            (gfx && present).then_some((pd, i as u32))
                        })
                    })
                    .expect("graphics+present physical device");

                let prio = [1.0f32];
                let q_info = vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(queue_family)
                    .queue_priorities(&prio);
                let dev_exts = [ash::khr::swapchain::NAME.as_ptr()];
                let mut f13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
                let dev_info = vk::DeviceCreateInfo::default()
                    .queue_create_infos(std::slice::from_ref(&q_info))
                    .enabled_extension_names(&dev_exts)
                    .push_next(&mut f13);
                let device = instance
                    .create_device(physical_device, &dev_info, None)
                    .expect("vkCreateDevice");
                let queue = device.get_device_queue(queue_family, 0);
                let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);

                let pool_info = vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                    .queue_family_index(queue_family);
                let command_pool = device
                    .create_command_pool(&pool_info, None)
                    .expect("create_command_pool");
                let alloc = vk::CommandBufferAllocateInfo::default()
                    .command_pool(command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1);
                let cmd_buf = device
                    .allocate_command_buffers(&alloc)
                    .expect("allocate_command_buffers")[0];
                let image_avail = device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                    .expect("semaphore");
                let host_done = device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                    .expect("semaphore");
                let fence = device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .expect("fence");

                let mut ctx = Self {
                    hwnd,
                    get_device_proc_addr,
                    instance,
                    physical_device,
                    surface_loader,
                    win32_surface,
                    surface,
                    device,
                    queue,
                    queue_family,
                    swapchain_loader,
                    swapchain: vk::SwapchainKHR::null(),
                    format: vk::Format::UNDEFINED,
                    extent: vk::Extent2D::default(),
                    images: Vec::new(),
                    views: Vec::new(),
                    command_pool,
                    cmd_buf,
                    image_avail,
                    host_done,
                    fence,
                };
                ctx.recreate_swapchain();
                ctx
            }
        }

        pub(super) fn client_size(&self) -> [f32; 2] {
            let mut rect = RECT::default();
            unsafe {
                assert!(GetClientRect(self.hwnd, &mut rect) != 0);
            }
            [
                (rect.right - rect.left) as f32,
                (rect.bottom - rect.top) as f32,
            ]
        }

        pub(super) fn resize(&mut self, width: i32, height: i32) {
            unsafe {
                assert!(
                    SetWindowPos(
                        self.hwnd,
                        std::ptr::null_mut(),
                        0,
                        0,
                        width,
                        height,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    ) != 0
                );
            }
            self.recreate_swapchain();
        }

        pub(super) fn recreate_swapchain(&mut self) {
            self.recreate_swapchain_with_format(vk::Format::B8G8R8A8_UNORM);
        }

        pub(super) fn recreate_swapchain_with_format(&mut self, preferred: vk::Format) {
            unsafe {
                let _ = self.device.device_wait_idle();
                for view in self.views.drain(..) {
                    self.device.destroy_image_view(view, None);
                }
                let old = self.swapchain;
                if old != vk::SwapchainKHR::null() {
                    self.swapchain_loader.destroy_swapchain(old, None);
                    self.swapchain = vk::SwapchainKHR::null();
                }

                let [w, h] = self.client_size();
                let caps = self
                    .surface_loader
                    .get_physical_device_surface_capabilities(self.physical_device, self.surface)
                    .expect("surface caps");
                let formats = self
                    .surface_loader
                    .get_physical_device_surface_formats(self.physical_device, self.surface)
                    .expect("surface formats");
                let fmt = formats
                    .iter()
                    .copied()
                    .find(|f| f.format == preferred)
                    .or_else(|| formats.first().copied())
                    .expect("surface format");
                let extent = if caps.current_extent.width != u32::MAX {
                    caps.current_extent
                } else {
                    vk::Extent2D {
                        width: (w as u32)
                            .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                        height: (h as u32)
                            .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
                    }
                };
                let mut usage = vk::ImageUsageFlags::COLOR_ATTACHMENT;
                if caps
                    .supported_usage_flags
                    .contains(vk::ImageUsageFlags::TRANSFER_SRC)
                {
                    usage |= vk::ImageUsageFlags::TRANSFER_SRC;
                }
                let mut image_count = caps.min_image_count.saturating_add(1);
                if caps.max_image_count > 0 {
                    image_count = image_count.min(caps.max_image_count);
                }
                let sc_info = vk::SwapchainCreateInfoKHR::default()
                    .surface(self.surface)
                    .min_image_count(image_count)
                    .image_format(fmt.format)
                    .image_color_space(fmt.color_space)
                    .image_extent(extent)
                    .image_array_layers(1)
                    .image_usage(usage)
                    .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .pre_transform(caps.current_transform)
                    .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                    .present_mode(vk::PresentModeKHR::FIFO)
                    .clipped(true);

                self.swapchain = self
                    .swapchain_loader
                    .create_swapchain(&sc_info, None)
                    .expect("create_swapchain");
                self.format = fmt.format;
                self.extent = extent;
                self.images = self
                    .swapchain_loader
                    .get_swapchain_images(self.swapchain)
                    .expect("get_swapchain_images");
                self.views = self
                    .images
                    .iter()
                    .map(|&img| {
                        let vi = vk::ImageViewCreateInfo::default()
                            .image(img)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(self.format)
                            .subresource_range(color_subresource_range());
                        self.device
                            .create_image_view(&vi, None)
                            .expect("create_image_view")
                    })
                    .collect();
            }
        }

        pub(super) fn swapchain_init(&self) -> SwapchainInit {
            SwapchainInit {
                id: self.swapchain.as_raw(),
                swapchain: self.swapchain,
                format: self.format,
                extent: self.extent,
                images: Arc::from(self.images.as_slice()),
            }
        }

        pub(super) fn vulkan_init(&self) -> VulkanInit {
            VulkanInit {
                instance: self.instance.clone(),
                physical_device: self.physical_device,
                device: self.device.clone(),
                get_device_proc_addr: self.get_device_proc_addr,
                queue: self.queue,
                queue_family_index: self.queue_family,
                swapchain: self.swapchain_init(),
            }
        }

        /// Acquires a swapchain image, clears it to (0.1, 0.1, 0.1, 1.0) in PRESENT_SRC_KHR,
        /// and returns `(image_index, host_done_semaphore)`.
        pub(super) fn acquire_and_clear(&self) -> (usize, vk::Semaphore) {
            (
                self.acquire_and_clear_impl(Some(self.host_done)),
                self.host_done,
            )
        }

        /// Acquires a swapchain image and clears it without signaling a host semaphore
        /// (simulating a host that synchronizes via fence/barrier and presents with 0 wait semaphores).
        pub(super) fn acquire_and_clear_no_semaphore(&self) -> usize {
            self.acquire_and_clear_impl(None)
        }

        fn acquire_and_clear_impl(&self, signal_sem: Option<vk::Semaphore>) -> usize {
            unsafe {
                let (idx, _) = self
                    .swapchain_loader
                    .acquire_next_image(
                        self.swapchain,
                        u64::MAX,
                        self.image_avail,
                        vk::Fence::null(),
                    )
                    .expect("acquire_next_image");
                let idx = idx as usize;

                self.device.reset_fences(&[self.fence]).unwrap();
                self.device
                    .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                    .unwrap();
                self.device
                    .begin_command_buffer(
                        self.cmd_buf,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .unwrap();

                let to_color = vk::ImageMemoryBarrier::default()
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[idx])
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_color],
                );

                let clear = vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.1, 0.1, 0.1, 1.0],
                    },
                };
                let att = vk::RenderingAttachmentInfo::default()
                    .image_view(self.views[idx])
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(clear);
                let ri = vk::RenderingInfo::default()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: self.extent,
                    })
                    .layer_count(1)
                    .color_attachments(std::slice::from_ref(&att));
                self.device.cmd_begin_rendering(self.cmd_buf, &ri);
                self.device.cmd_end_rendering(self.cmd_buf);

                let to_present = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[idx])
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_present],
                );

                self.device.end_command_buffer(self.cmd_buf).unwrap();

                let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
                let mut submit = vk::SubmitInfo::default()
                    .wait_semaphores(std::slice::from_ref(&self.image_avail))
                    .wait_dst_stage_mask(&wait_stages)
                    .command_buffers(std::slice::from_ref(&self.cmd_buf));
                if let Some(ref sem) = signal_sem {
                    submit = submit.signal_semaphores(std::slice::from_ref(sem));
                }
                self.device
                    .queue_submit(self.queue, std::slice::from_ref(&submit), self.fence)
                    .unwrap();
                self.device
                    .wait_for_fences(&[self.fence], true, u64::MAX)
                    .unwrap();

                idx
            }
        }

        pub(super) fn present(
            &self,
            image_index: usize,
            wait_sem: vk::Semaphore,
        ) -> Result<bool, vk::Result> {
            let idx = image_index as u32;
            let info = vk::PresentInfoKHR::default()
                .wait_semaphores(std::slice::from_ref(&wait_sem))
                .swapchains(std::slice::from_ref(&self.swapchain))
                .image_indices(std::slice::from_ref(&idx));
            unsafe { self.swapchain_loader.queue_present(self.queue, &info) }
        }

        /// Reads RGBA pixels from a swapchain image currently in PRESENT_SRC_KHR.
        pub(super) fn read_pixels_rgba(
            &self,
            image_index: usize,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
        ) -> Vec<u8> {
            unsafe {
                self.device.device_wait_idle().unwrap();
                let size = (w as u64) * (h as u64) * 4;
                let buf_info = vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let buffer = self.device.create_buffer(&buf_info, None).unwrap();
                let req = self.device.get_buffer_memory_requirements(buffer);
                let mem_props = self
                    .instance
                    .get_physical_device_memory_properties(self.physical_device);
                let needed =
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
                let mem_type = (0..mem_props.memory_type_count)
                    .find(|&i| {
                        (req.memory_type_bits & (1 << i)) != 0
                            && mem_props.memory_types[i as usize]
                                .property_flags
                                .contains(needed)
                    })
                    .expect("host-visible memory type");
                let alloc_info = vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_type);
                let memory = self.device.allocate_memory(&alloc_info, None).unwrap();
                self.device.bind_buffer_memory(buffer, memory, 0).unwrap();

                self.device.reset_fences(&[self.fence]).unwrap();
                self.device
                    .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                    .unwrap();
                self.device
                    .begin_command_buffer(
                        self.cmd_buf,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .unwrap();

                let to_src = vk::ImageMemoryBarrier::default()
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[image_index])
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_src],
                );

                let copy = vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_offset(vk::Offset3D { x, y, z: 0 })
                    .image_extent(vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    });
                self.device.cmd_copy_image_to_buffer(
                    self.cmd_buf,
                    self.images[image_index],
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buffer,
                    &[copy],
                );

                let to_present = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(self.images[image_index])
                    .subresource_range(color_subresource_range());
                self.device.cmd_pipeline_barrier(
                    self.cmd_buf,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_present],
                );

                self.device.end_command_buffer(self.cmd_buf).unwrap();
                let submit =
                    vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&self.cmd_buf));
                self.device
                    .queue_submit(self.queue, std::slice::from_ref(&submit), self.fence)
                    .unwrap();
                self.device
                    .wait_for_fences(&[self.fence], true, u64::MAX)
                    .unwrap();

                let mapped = self
                    .device
                    .map_memory(memory, 0, size, vk::MemoryMapFlags::empty())
                    .unwrap() as *const u8;
                let mut pixels = std::slice::from_raw_parts(mapped, size as usize).to_vec();
                self.device.unmap_memory(memory);
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);

                let is_bgra = matches!(
                    self.format,
                    vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
                );
                if is_bgra {
                    for px in pixels.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                }
                pixels
            }
        }

        pub(super) fn read_pixel(&self, image_index: usize, x: i32, y: i32) -> [u8; 4] {
            self.read_pixels_rgba(image_index, x, y, 1, 1)
                .try_into()
                .unwrap()
        }
    }

    impl Drop for TestVkContext {
        fn drop(&mut self) {
            unsafe {
                let _ = self.device.device_wait_idle();
                for view in self.views.drain(..) {
                    self.device.destroy_image_view(view, None);
                }
                if self.swapchain != vk::SwapchainKHR::null() {
                    self.swapchain_loader
                        .destroy_swapchain(self.swapchain, None);
                }
                self.device.destroy_semaphore(self.image_avail, None);
                self.device.destroy_semaphore(self.host_done, None);
                self.device.destroy_fence(self.fence, None);
                self.device.destroy_command_pool(self.command_pool, None);
                self.device.destroy_device(None);
                self.surface_loader.destroy_surface(self.surface, None);
                self.instance.destroy_instance(None);
                DestroyWindow(self.hwnd);
            }
        }
    }

    #[test]
    fn renders_canvas_menu_and_supports_resize() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);
        let init = vk_ctx.vulkan_init();
        let mut session = FrameSession::new(|imgui| VulkanPresenter::new(init, imgui))
            .expect("init Vulkan presenter");

        let size1 = [vk_ctx.extent.width as f32, vk_ctx.extent.height as f32];
        let red = Color::rgba8(255, 0, 0, 255);
        let green = Color::rgba8(0, 255, 0, 255);
        let blue = Color::rgba8(0, 0, 255, 255);
        let yellow = Color::rgba8(255, 255, 0, 255);

        // Frame 1: canvas primitives + menu overlapping right half of blue rect.
        let (img_idx, host_done) = vk_ctx.acquire_and_clear();
        session
            .presenter_mut()
            .set_present_target(img_idx, &[host_done]);
        let opened = session
            .render_frame(size1, &[], |ctx| {
                assert_eq!(ctx.viewport(), size1);
                let canvas = ctx.canvas();
                canvas.line([20.0, 20.0], [120.0, 20.0], red, 4.0);
                canvas.rect([20.0, 50.0], [100.0, 110.0], green, 4.0);
                canvas.rect_filled([140.0, 50.0], [220.0, 110.0], blue);
                canvas.text([20.0, 140.0], yellow, "HELLO");
                ctx.menu(|ui| {
                    ui.window("Vk Menu")
                        .position([180.0, 40.0], dear_imgui_rs::Condition::Always)
                        .size([100.0, 90.0], dear_imgui_rs::Condition::Always)
                        .build(|| ui.text("Vulkan OK"));
                });
            })
            .expect("Vulkan frame 1");
        assert!(opened);
        let sig = session
            .presenter_mut()
            .take_signal_semaphore()
            .expect("render_finished semaphore");

        // Verify pixels before presenting.
        let line_px = vk_ctx.read_pixel(img_idx, 70, 20);
        assert!(
            line_px[0] > 200 && line_px[1] < 40 && line_px[2] < 40,
            "line_px={line_px:?}"
        );

        let rect_edge_px = vk_ctx.read_pixel(img_idx, 60, 51);
        assert!(
            rect_edge_px[0] < 40 && rect_edge_px[1] > 200 && rect_edge_px[2] < 40,
            "rect_edge_px={rect_edge_px:?}"
        );
        let rect_inside_px = vk_ctx.read_pixel(img_idx, 60, 80);
        assert!(
            rect_inside_px[0] < 40 && rect_inside_px[1] < 40 && rect_inside_px[2] < 40,
            "rect_inside_px={rect_inside_px:?}"
        );

        let blue_px = vk_ctx.read_pixel(img_idx, 160, 80);
        assert!(
            blue_px[0] < 40 && blue_px[1] < 40 && blue_px[2] > 200,
            "blue_px={blue_px:?}"
        );

        let covered_px = vk_ctx.read_pixel(img_idx, 200, 80);
        assert!(
            covered_px[2] < 100,
            "menu should cover right half of blue rect: {covered_px:?}"
        );

        let text_px = vk_ctx.read_pixels_rgba(img_idx, 20, 138, 80, 22);
        assert!(
            text_px
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] > 180 && px[1] > 180 && px[2] < 40),
            "expected yellow text pixels"
        );

        vk_ctx.present(img_idx, sig).expect("present frame 1");

        // Render enough consecutive frames to wrap past IN_FLIGHT_FRAMES (3), exercising
        // in-flight fence waiting, fence reset, and AshRenderer's mesh-ring reuse.
        let cyan = Color::rgba8(0, 255, 255, 255);
        for frame_num in 2..=(IN_FLIGHT_FRAMES + 1) {
            let (idx, done) = vk_ctx.acquire_and_clear();
            session.presenter_mut().set_present_target(idx, &[done]);
            session
                .render_frame(size1, &[], |ctx| {
                    ctx.canvas().rect_filled([10.0, 10.0], [90.0, 90.0], cyan);
                })
                .unwrap_or_else(|e| panic!("Vulkan frame {frame_num}: {e}"));
            let sig = session
                .presenter_mut()
                .take_signal_semaphore()
                .expect("render_finished semaphore");
            if frame_num == IN_FLIGHT_FRAMES + 1 {
                let px = vk_ctx.read_pixel(idx, 50, 50);
                assert!(
                    px[0] < 40 && px[1] > 200 && px[2] > 200,
                    "expected cyan rect after frame-ring wrap, got {px:?}"
                );
            }
            vk_ctx
                .present(idx, sig)
                .unwrap_or_else(|e| panic!("present frame {frame_num}: {e:?}"));
        }

        // Resize swapchain and verify rendering outside the old 320x240 region.
        session.presenter_mut().clear_swapchain();
        vk_ctx.resize(640, 480);
        let size2 = [vk_ctx.extent.width as f32, vk_ctx.extent.height as f32];
        assert_eq!(size2, [640.0, 480.0]);
        session
            .presenter_mut()
            .update_swapchain(vk_ctx.swapchain_init())
            .expect("update_swapchain");

        let (img_idx2, host_done2) = vk_ctx.acquire_and_clear();
        session
            .presenter_mut()
            .set_present_target(img_idx2, &[host_done2]);
        session
            .render_frame(size2, &[], |ctx| {
                assert_eq!(ctx.viewport(), size2);
                ctx.canvas().rect_filled(
                    [400.0, 300.0],
                    [520.0, 400.0],
                    Color::rgba8(255, 0, 255, 255),
                );
            })
            .expect("Vulkan resized frame");
        let sig2 = session
            .presenter_mut()
            .take_signal_semaphore()
            .expect("render_finished semaphore 2");

        let mag_px = vk_ctx.read_pixel(img_idx2, 460, 350);
        assert!(
            mag_px[0] > 200 && mag_px[1] < 40 && mag_px[2] > 200,
            "expected magenta rect after resize, got {mag_px:?}"
        );
        vk_ctx.present(img_idx2, sig2).expect("present frame 2");

        // Present with zero host wait semaphores (uses full-stage/memory-write barrier before LOAD_OP_LOAD).
        let img_idx3 = vk_ctx.acquire_and_clear_no_semaphore();
        session.presenter_mut().set_present_target(img_idx3, &[]);
        session
            .render_frame(size2, &[], |ctx| {
                ctx.canvas().rect_filled([10.0, 10.0], [90.0, 90.0], yellow);
            })
            .expect("Vulkan zero-wait-semaphore frame");
        let sig3 = session
            .presenter_mut()
            .take_signal_semaphore()
            .expect("render_finished semaphore 3");
        let overlay_px = vk_ctx.read_pixel(img_idx3, 50, 50);
        assert!(
            overlay_px[0] > 200 && overlay_px[1] > 200 && overlay_px[2] < 40,
            "expected yellow rect without host wait semaphores, got {overlay_px:?}"
        );
        let bg_px = vk_ctx.read_pixel(img_idx3, 200, 200);
        assert!(
            bg_px[0] < 40 && bg_px[1] < 40 && bg_px[2] < 40,
            "expected preserved host clear background, got {bg_px:?}"
        );
        vk_ctx.present(img_idx3, sig3).expect("present frame 3");

        // Zero-size viewport skips without invoking callback.
        let skipped = session
            .render_frame([0.0, 0.0], &[], |_| panic!("must not run on 0x0"))
            .expect("zero viewport skips");
        assert!(!skipped);

        session.destroy();
    }
}
