//! Minimal Vulkan 1.3 dynamic-rendering host for REN-9: a plain Win32 + Vulkan app that knows
//! nothing about `render-bridge`. It clears and presents frames (`vkQueuePresentKHR`) until its
//! window is closed. `injector` can launch it and inject `inject_payload.dll` into it.

use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};

use ash::vk;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryA};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage,
    RegisterClassExW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

static SHOULD_CLOSE: AtomicBool = AtomicBool::new(false);

// Same clear color as `opengl_test` and Dear ImGui's examples; `inject_payload` checks it after stop().
const CLEAR_COLOR: [f32; 4] = [0.45, 0.55, 0.60, 1.0];

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            SHOULD_CLOSE.store(true, Ordering::Release);
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct SwapchainState {
    handle: vk::SwapchainKHR,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Vec<vk::Image>,
    views: Vec<vk::ImageView>,
    render_finished: Vec<vk::Semaphore>,
}

impl SwapchainState {
    unsafe fn create(
        device: &ash::Device,
        surface_loader: &ash::khr::surface::Instance,
        swapchain_loader: &ash::khr::swapchain::Device,
        pd: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        desired_extent: vk::Extent2D,
        old_swapchain: vk::SwapchainKHR,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let caps = unsafe { surface_loader.get_physical_device_surface_capabilities(pd, surface)? };
        let formats = unsafe { surface_loader.get_physical_device_surface_formats(pd, surface)? };
        let surface_format = formats
            .iter()
            .copied()
            .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
            .or_else(|| {
                formats
                    .iter()
                    .copied()
                    .find(|f| f.format == vk::Format::R8G8B8A8_UNORM)
            })
            .or_else(|| formats.first().copied())
            .ok_or("no surface formats available")?;

        let extent = if caps.current_extent.width != u32::MAX {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: desired_extent
                    .width
                    .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                height: desired_extent
                    .height
                    .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
            }
        };

        let mut image_count = caps.min_image_count.saturating_add(1);
        if caps.max_image_count > 0 {
            image_count = image_count.min(caps.max_image_count);
        }

        let create_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(image_count)
            .image_format(surface_format.format)
            .image_color_space(surface_format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(vk::PresentModeKHR::FIFO)
            .clipped(true)
            .old_swapchain(old_swapchain);

        let handle = unsafe { swapchain_loader.create_swapchain(&create_info, None)? };
        let images = unsafe { swapchain_loader.get_swapchain_images(handle)? };

        let mut views = Vec::with_capacity(images.len());
        let mut render_finished = Vec::with_capacity(images.len());
        for &image in &images {
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(surface_format.format)
                .subresource_range(color_range());
            views.push(unsafe { device.create_image_view(&view_info, None)? });
            render_finished
                .push(unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? });
        }

        Ok(Self {
            handle,
            format: surface_format.format,
            extent,
            images,
            views,
            render_finished,
        })
    }

    unsafe fn destroy(
        self,
        device: &ash::Device,
        swapchain_loader: &ash::khr::swapchain::Device,
    ) {
        unsafe {
            for sem in self.render_finished {
                device.destroy_semaphore(sem, None);
            }
            for view in self.views {
                device.destroy_image_view(view, None);
            }
            swapchain_loader.destroy_swapchain(self.handle, None);
        }
    }

    unsafe fn recreate(
        &mut self,
        device: &ash::Device,
        surface_loader: &ash::khr::surface::Instance,
        swapchain_loader: &ash::khr::swapchain::Device,
        pd: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        desired_extent: vk::Extent2D,
    ) -> Result<(), Box<dyn std::error::Error>> {
        unsafe {
            device.device_wait_idle()?;
            let new_sc = Self::create(
                device,
                surface_loader,
                swapchain_loader,
                pd,
                surface,
                desired_extent,
                self.handle,
            )?;
            let old = std::mem::replace(self, new_sc);
            old.destroy(device, swapchain_loader);
        }
        Ok(())
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

fn load_vulkan() -> Result<ash::Entry, Box<dyn std::error::Error>> {
    unsafe {
        let dll = LoadLibraryA(c"vulkan-1.dll".as_ptr().cast());
        if dll.is_null() {
            return Err("LoadLibraryA(vulkan-1.dll) failed".into());
        }
        let sym = GetProcAddress(dll, c"vkGetInstanceProcAddr".as_ptr().cast())
            .ok_or("vkGetInstanceProcAddr missing")?;
        let get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr = std::mem::transmute(sym);
        Ok(ash::Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr,
        }))
    }
}

fn clear_color_for_format(format: vk::Format) -> [f32; 4] {
    let is_srgb = matches!(
        format,
        vk::Format::B8G8R8A8_SRGB | vk::Format::R8G8B8A8_SRGB | vk::Format::A8B8G8R8_SRGB_PACK32
    );
    if is_srgb {
        [
            CLEAR_COLOR[0].powf(2.2),
            CLEAR_COLOR[1].powf(2.2),
            CLEAR_COLOR[2].powf(2.2),
            1.0,
        ]
    } else {
        CLEAR_COLOR
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name: Vec<u16> = "RenderBridgeVulkanTest\0".encode_utf16().collect();
        let title: Vec<u16> = "render-bridge Vulkan test host\0".encode_utf16().collect();

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_OWNDC,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err("RegisterClassExW failed".into());
        }

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            800,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW failed".into());
        }

        let entry = load_vulkan()?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"render-bridge-vulkan-test")
            .api_version(vk::API_VERSION_1_3);
        let inst_exts = [
            ash::khr::surface::NAME.as_ptr(),
            ash::khr::win32_surface::NAME.as_ptr(),
        ];
        let inst_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&inst_exts);
        let instance = entry.create_instance(&inst_info, None)?;

        let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
        let win32_surface_loader = ash::khr::win32_surface::Instance::new(&entry, &instance);
        let surface_info = vk::Win32SurfaceCreateInfoKHR::default()
            .hinstance(hinstance as vk::HINSTANCE)
            .hwnd(hwnd as vk::HWND);
        let surface = win32_surface_loader.create_win32_surface(&surface_info, None)?;

        let pds = instance.enumerate_physical_devices()?;
        let (pd, queue_family) = pds
            .into_iter()
            .find_map(|pd| {
                let exts = instance.enumerate_device_extension_properties(pd).ok()?;
                let has_swapchain = exts.iter().any(|e| {
                    CStr::from_ptr(e.extension_name.as_ptr()) == ash::khr::swapchain::NAME
                });
                if !has_swapchain {
                    return None;
                }
                let qfs = instance.get_physical_device_queue_family_properties(pd);
                qfs.iter().enumerate().find_map(|(idx, qf)| {
                    let supports_gfx = qf.queue_flags.contains(vk::QueueFlags::GRAPHICS);
                    let supports_present = surface_loader
                        .get_physical_device_surface_support(pd, idx as u32, surface)
                        .unwrap_or(false);
                    (supports_gfx && supports_present).then_some((pd, idx as u32))
                })
            })
            .ok_or("no graphics+present Vulkan physical device found")?;

        let prio = [1.0f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&prio);
        let dev_exts = [ash::khr::swapchain::NAME.as_ptr()];
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&queue_info))
            .enabled_extension_names(&dev_exts)
            .push_next(&mut features13);
        let device = instance.create_device(pd, &dev_info, None)?;
        let queue = device.get_device_queue(queue_family, 0);
        let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_family);
        let command_pool = device.create_command_pool(&pool_info, None)?;

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(2);
        let cmd_bufs = device.allocate_command_buffers(&alloc_info)?;
        let mut image_available = Vec::new();
        let mut in_flight = Vec::new();
        for _ in 0..2 {
            image_available.push(device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?);
            in_flight.push(device.create_fence(
                &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                None,
            )?);
        }

        let client_extent = |hwnd: HWND| -> (u32, u32) {
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect);
            (
                (rect.right - rect.left).max(0) as u32,
                (rect.bottom - rect.top).max(0) as u32,
            )
        };

        let (w, h) = client_extent(hwnd);
        let mut swapchain = SwapchainState::create(
            &device,
            &surface_loader,
            &swapchain_loader,
            pd,
            surface,
            vk::Extent2D {
                width: w.max(1),
                height: h.max(1),
            },
            vk::SwapchainKHR::null(),
        )?;

        let mut frame_idx = 0usize;
        let mut msg: MSG = std::mem::zeroed();
        while !SHOULD_CLOSE.load(Ordering::Acquire) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    SHOULD_CLOSE.store(true, Ordering::Release);
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if SHOULD_CLOSE.load(Ordering::Acquire) {
                break;
            }

            let (cw, ch) = client_extent(hwnd);
            if cw == 0 || ch == 0 {
                std::thread::sleep(std::time::Duration::from_millis(16));
                continue;
            }

            if cw != swapchain.extent.width || ch != swapchain.extent.height {
                swapchain.recreate(
                    &device,
                    &surface_loader,
                    &swapchain_loader,
                    pd,
                    surface,
                    vk::Extent2D {
                        width: cw,
                        height: ch,
                    },
                )?;
                continue;
            }

            let fence = in_flight[frame_idx];
            let avail_sem = image_available[frame_idx];
            let cmd = cmd_bufs[frame_idx];

            device.wait_for_fences(&[fence], true, u64::MAX)?;

            let acquired = match swapchain_loader.acquire_next_image(
                swapchain.handle,
                u64::MAX,
                avail_sem,
                vk::Fence::null(),
            ) {
                Ok((idx, _suboptimal)) => idx as usize,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    swapchain.recreate(
                        &device,
                        &surface_loader,
                        &swapchain_loader,
                        pd,
                        surface,
                        vk::Extent2D {
                            width: cw,
                            height: ch,
                        },
                    )?;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };

            device.reset_fences(&[fence])?;
            device.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let to_color = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(swapchain.images[acquired])
                .subresource_range(color_range());
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_color],
            );

            let clear_val = vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: clear_color_for_format(swapchain.format),
                },
            };
            let color_att = vk::RenderingAttachmentInfo::default()
                .image_view(swapchain.views[acquired])
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(clear_val);
            let rendering_info = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: swapchain.extent,
                })
                .layer_count(1)
                .color_attachments(std::slice::from_ref(&color_att));
            device.cmd_begin_rendering(cmd, &rendering_info);
            device.cmd_end_rendering(cmd);

            let to_present = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::empty())
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(swapchain.images[acquired])
                .subresource_range(color_range());
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_present],
            );

            device.end_command_buffer(cmd)?;

            let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let finished_sem = swapchain.render_finished[acquired];
            let submit_info = vk::SubmitInfo::default()
                .wait_semaphores(std::slice::from_ref(&avail_sem))
                .wait_dst_stage_mask(&wait_stages)
                .command_buffers(std::slice::from_ref(&cmd))
                .signal_semaphores(std::slice::from_ref(&finished_sem));
            device.queue_submit(queue, std::slice::from_ref(&submit_info), fence)?;

            let image_index = acquired as u32;
            let present_info = vk::PresentInfoKHR::default()
                .wait_semaphores(std::slice::from_ref(&finished_sem))
                .swapchains(std::slice::from_ref(&swapchain.handle))
                .image_indices(std::slice::from_ref(&image_index));
            let present_res = swapchain_loader.queue_present(queue, &present_info);
            frame_idx = (frame_idx + 1) % 2;

            if matches!(
                present_res,
                Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR)
            ) {
                let (nw, nh) = client_extent(hwnd);
                if nw > 0 && nh > 0 {
                    swapchain.recreate(
                        &device,
                        &surface_loader,
                        &swapchain_loader,
                        pd,
                        surface,
                        vk::Extent2D {
                            width: nw,
                            height: nh,
                        },
                    )?;
                }
            } else if let Err(err) = present_res {
                return Err(err.into());
            }
        }

        device.device_wait_idle()?;
        swapchain.destroy(&device, &swapchain_loader);
        for sem in image_available {
            device.destroy_semaphore(sem, None);
        }
        for fence in in_flight {
            device.destroy_fence(fence, None);
        }
        device.destroy_command_pool(command_pool, None);
        device.destroy_device(None);
        surface_loader.destroy_surface(surface, None);
        instance.destroy_instance(None);
        DestroyWindow(hwnd);
    }

    Ok(())
}
