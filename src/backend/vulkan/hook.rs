use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_void};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ash::vk::{self, Handle};
use detour::{Threads, Transaction, TypedDetour};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, HWND, LPARAM, RECT};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleExA, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowThreadProcessId, IsWindowVisible,
};
use windows_sys::core::BOOL;

use super::{SharedSwapchainResources, SwapchainInit, VulkanInit, VulkanPresenter};
use crate::backend::{
    FrameSession, IMGUI_RETRY_EPOCH as RETRY_EPOCH, InFlightGuard, ShutdownGate, ShutdownGuard,
    drain_in_flight, lock_unpoison,
};
use crate::{Error, state};

type VkCreateDeviceFn = unsafe extern "system" fn(
    vk::PhysicalDevice,
    *const vk::DeviceCreateInfo<'static>,
    *const vk::AllocationCallbacks<'static>,
    *mut vk::Device,
) -> vk::Result;
type VkDestroyDeviceFn =
    unsafe extern "system" fn(vk::Device, *const vk::AllocationCallbacks<'static>);
type VkGetDeviceQueueFn = unsafe extern "system" fn(vk::Device, u32, u32, *mut vk::Queue);
type VkGetDeviceQueue2Fn = unsafe extern "system" fn(
    vk::Device,
    *const vk::DeviceQueueInfo2<'static>,
    *mut vk::Queue,
);
type VkCreateWin32SurfaceKhrFn = unsafe extern "system" fn(
    vk::Instance,
    *const vk::Win32SurfaceCreateInfoKHR<'static>,
    *const vk::AllocationCallbacks<'static>,
    *mut vk::SurfaceKHR,
) -> vk::Result;
type VkDestroySurfaceKhrFn =
    unsafe extern "system" fn(vk::Instance, vk::SurfaceKHR, *const vk::AllocationCallbacks<'static>);
type VkCreateSwapchainKhrFn = unsafe extern "system" fn(
    vk::Device,
    *const vk::SwapchainCreateInfoKHR<'static>,
    *const vk::AllocationCallbacks<'static>,
    *mut vk::SwapchainKHR,
) -> vk::Result;
type VkDestroySwapchainKhrFn = unsafe extern "system" fn(
    vk::Device,
    vk::SwapchainKHR,
    *const vk::AllocationCallbacks<'static>,
);
type VkQueuePresentKhrFn =
    unsafe extern "system" fn(vk::Queue, *const vk::PresentInfoKHR<'static>) -> vk::Result;
type VkGetSwapchainImagesKhrFn =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *mut u32, *mut vk::Image) -> vk::Result;
type VkGetPhysicalDevicePropertiesFn =
    unsafe extern "system" fn(vk::PhysicalDevice, *mut vk::PhysicalDeviceProperties);
type VkGetPhysicalDeviceQueueFamilyPropertiesFn = unsafe extern "system" fn(
    vk::PhysicalDevice,
    *mut u32,
    *mut vk::QueueFamilyProperties,
);

const HWND_PROBE_INTERVAL: Duration = Duration::from_millis(250);

struct HelperPhysicalDevice {
    physical_device: vk::PhysicalDevice,
    vendor_id: u32,
    device_id: u32,
    graphics_family: u32,
}

struct PinnedModule(HMODULE);

// `HMODULE` is a process-wide DLL base handle released once on Drop via `FreeLibrary`.
unsafe impl Send for PinnedModule {}

impl Drop for PinnedModule {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { FreeLibrary(self.0) };
        }
    }
}

struct HelperContext {
    instance: ash::Instance,
    physical_devices: Vec<HelperPhysicalDevice>,
    get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr,
    get_pd_properties: Option<VkGetPhysicalDevicePropertiesFn>,
    get_pd_queue_families: Option<VkGetPhysicalDeviceQueueFamilyPropertiesFn>,
    // Keep `vulkan-1.dll` mapped until detours are disabled and `instance` is destroyed.
    _vulkan_module: PinnedModule,
}

impl Drop for HelperContext {
    fn drop(&mut self) {
        unsafe { self.instance.destroy_instance(None) };
    }
}

// `ash::Instance` holds function pointers + a raw `VkInstance` handle; synchronized via `HELPER_CTX`.
unsafe impl Send for HelperContext {}

struct HookEntry {
    queue_present: TypedDetour<VkQueuePresentKhrFn>,
    create_swapchain: TypedDetour<VkCreateSwapchainKhrFn>,
    destroy_swapchain: TypedDetour<VkDestroySwapchainKhrFn>,
    destroy_device: TypedDetour<VkDestroyDeviceFn>,
    get_device_queue: Option<TypedDetour<VkGetDeviceQueueFn>>,
    get_device_queue2: Option<TypedDetour<VkGetDeviceQueue2Fn>>,
    create_device: Option<TypedDetour<VkCreateDeviceFn>>,
    create_win32_surface: Option<TypedDetour<VkCreateWin32SurfaceKhrFn>>,
    destroy_surface: Option<TypedDetour<VkDestroySurfaceKhrFn>>,
}

impl HookEntry {
    unsafe fn set_enabled(&self, enable: bool) -> Result<(), detour::Error> {
        let mut tx = Transaction::new();
        macro_rules! apply {
            ($detour:expr) => {
                if enable {
                    tx.enable($detour);
                } else {
                    tx.disable($detour);
                }
            };
        }
        apply!(&self.queue_present);
        apply!(&self.create_swapchain);
        apply!(&self.destroy_swapchain);
        apply!(&self.destroy_device);
        if let Some(d) = &self.get_device_queue {
            apply!(d);
        }
        if let Some(d) = &self.get_device_queue2 {
            apply!(d);
        }
        if let Some(d) = &self.create_device {
            apply!(d);
        }
        if let Some(d) = &self.create_win32_surface {
            apply!(d);
        }
        if let Some(d) = &self.destroy_surface {
            apply!(d);
        }
        unsafe { tx.commit(Threads::All) }
    }
}

#[derive(Clone)]
struct DeviceInfo {
    helper_pd_index: usize,
    graphics_family: u32,
    dynamic_rendering_enabled: bool,
}

#[derive(Clone, Copy)]
struct QueueInfo {
    device: vk::Device,
    family_index: u32,
}

#[derive(Clone)]
struct SwapchainInfo {
    id: u64,
    device: vk::Device,
    // The swapchain this one replaces (resize/recreate); lets the overlay follow it.
    old_swapchain: vk::SwapchainKHR,
    hwnd: Option<usize>,
    last_hwnd_probe: Option<Instant>,
    format: vk::Format,
    extent: vk::Extent2D,
    images: Arc<[vk::Image]>,
}

#[derive(Default)]
struct VulkanRegistry {
    surfaces: HashMap<u64, usize>,
    devices: HashMap<usize, DeviceInfo>,
    queues: HashMap<usize, QueueInfo>,
    swapchains: HashMap<u64, SwapchainInfo>,
    recreation_requested: HashSet<u64>,
    active_swapchain_res: Option<Weak<Mutex<SharedSwapchainResources>>>,
}

impl VulkanRegistry {
    fn clear(&mut self) {
        self.surfaces.clear();
        self.devices.clear();
        self.queues.clear();
        self.swapchains.clear();
        self.recreation_requested.clear();
        self.active_swapchain_res = None;
    }
}

static ACTIVE_HOOK: Mutex<Option<HookEntry>> = Mutex::new(None);
static HELPER_CTX: Mutex<Option<HelperContext>> = Mutex::new(None);
static REGISTRY: Mutex<Option<VulkanRegistry>> = Mutex::new(None);
// Serializes destroying an active VkDevice's presenter against a concurrent vkDestroyDevice.
static DEVICE_TEARDOWN_LOCK: Mutex<()> = Mutex::new(());
static SHUTDOWN_GATE: ShutdownGate = ShutdownGate::new();

static ORIGINAL_QUEUE_PRESENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_CREATE_SWAPCHAIN: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_DESTROY_SWAPCHAIN: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_DESTROY_DEVICE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_GET_DEVICE_QUEUE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_GET_DEVICE_QUEUE2: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_CREATE_DEVICE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_CREATE_WIN32_SURFACE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_DESTROY_SURFACE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

static HOOK_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_DEVICE: AtomicUsize = AtomicUsize::new(0);
// Bumped only when the live active VkDevice is destroyed to detect device teardown/handle reuse.
static DEVICE_EPOCH: AtomicU64 = AtomicU64::new(0);
// Bumped on every vkDestroyDevice so FailedInit::PresenterError retries if a failed handle is recycled.
static DEVICE_DESTROY_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_SWAPCHAIN_ID: AtomicU64 = AtomicU64::new(1);

fn with_registry<R>(f: impl FnOnce(&mut VulkanRegistry) -> R) -> R {
    let mut guard = lock_unpoison(&REGISTRY);
    let reg = guard.get_or_insert_with(VulkanRegistry::default);
    f(reg)
}

fn with_helper<R>(f: impl FnOnce(&HelperContext) -> R) -> Option<R> {
    let guard = lock_unpoison(&HELPER_CTX);
    guard.as_ref().map(f)
}

fn clear_active_device(device_raw: usize) {
    let _ = ACTIVE_DEVICE.compare_exchange(device_raw, 0, Ordering::AcqRel, Ordering::Acquire);
}

struct LiveSessionGuard {
    device_raw: usize,
    // Drop `_gate` after clearing `ACTIVE_DEVICE` so stop() wakes only after device bookkeeping clears.
    _gate: ShutdownGuard,
}

impl LiveSessionGuard {
    fn acquire(device: vk::Device) -> Self {
        let device_raw = device.as_raw() as usize;
        let gate = SHUTDOWN_GATE.acquire();
        ACTIVE_DEVICE.store(device_raw, Ordering::Release);
        Self {
            device_raw,
            _gate: gate,
        }
    }
}

impl Drop for LiveSessionGuard {
    fn drop(&mut self) {
        clear_active_device(self.device_raw);
    }
}

struct RenderState {
    generation: u64,
    device_epoch: u64,
    pending_input: crate::input::PendingInput,
    // Drop `session` before `_live_guard` so stop() wakes only after Vulkan/ImGui teardown finishes.
    session: FrameSession<VulkanPresenter>,
    _live_guard: LiveSessionGuard,
}

struct TlsSlot(RefCell<Option<Box<RenderState>>>);

impl Drop for TlsSlot {
    fn drop(&mut self) {
        let state = self.0.get_mut().take();
        let had_session = state.is_some();
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(state))) {
            std::mem::forget(payload);
        }
        if had_session {
            RETRY_EPOCH.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy)]
enum FailedInit {
    LeaseConflict {
        generation: u64,
        retry_epoch: u64,
        swapchain_id: u64,
    },
    PresenterError {
        generation: u64,
        destroy_epoch: u64,
        swapchain_id: u64,
    },
}

thread_local! {
    static FAILED_INIT: Cell<Option<FailedInit>> = const { Cell::new(None) };
    // Set only after FrameSession::new succeeds so dear-imgui-rs's TLS registers first
    // and outlives RENDER_STATE during LIFO thread-exit teardown.
    static RENDER_STATE_INIT: Cell<bool> = const { Cell::new(false) };
    static RENDER_STATE: TlsSlot = const { TlsSlot(RefCell::new(None)) };
}

struct VulkanTargets {
    helper: HelperContext,
    queue_present: VkQueuePresentKhrFn,
    create_swapchain: VkCreateSwapchainKhrFn,
    destroy_swapchain: VkDestroySwapchainKhrFn,
    destroy_device: VkDestroyDeviceFn,
    get_device_queue: Option<VkGetDeviceQueueFn>,
    get_device_queue2: Option<VkGetDeviceQueue2Fn>,
    create_device: Option<VkCreateDeviceFn>,
    create_win32_surface: Option<VkCreateWin32SurfaceKhrFn>,
    destroy_surface: Option<VkDestroySurfaceKhrFn>,
}

struct LoadedVulkan {
    module: PinnedModule,
    entry: ash::Entry,
    get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr,
    get_pd_properties: Option<VkGetPhysicalDevicePropertiesFn>,
    get_pd_queue_families: Option<VkGetPhysicalDeviceQueueFamilyPropertiesFn>,
}

fn load_vulkan_entry() -> Result<LoadedVulkan, Error> {
    let mut vulkan_dll: HMODULE = std::ptr::null_mut();
    let ok =
        unsafe { GetModuleHandleExA(0, c"vulkan-1.dll".as_ptr().cast(), &mut vulkan_dll) } != 0;
    if !ok || vulkan_dll.is_null() {
        return Err(Error::UnsupportedBackend);
    }
    let module = PinnedModule(vulkan_dll);

    let get_inst_sym =
        unsafe { GetProcAddress(vulkan_dll, c"vkGetInstanceProcAddr".as_ptr().cast()) }
            .ok_or(Error::UnsupportedBackend)?;
    let get_dev_sym =
        unsafe { GetProcAddress(vulkan_dll, c"vkGetDeviceProcAddr".as_ptr().cast()) }
            .ok_or(Error::UnsupportedBackend)?;

    let get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr =
        unsafe { std::mem::transmute(get_inst_sym) };
    let get_device_proc_addr: vk::PFN_vkGetDeviceProcAddr =
        unsafe { std::mem::transmute(get_dev_sym) };

    let get_pd_properties =
        unsafe { GetProcAddress(vulkan_dll, c"vkGetPhysicalDeviceProperties".as_ptr().cast()) }
            .map(|f| unsafe { std::mem::transmute(f) });
    let get_pd_queue_families = unsafe {
        GetProcAddress(
            vulkan_dll,
            c"vkGetPhysicalDeviceQueueFamilyProperties".as_ptr().cast(),
        )
    }
    .map(|f| unsafe { std::mem::transmute(f) });

    let entry = unsafe {
        ash::Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr,
        })
    };
    Ok(LoadedVulkan {
        module,
        entry,
        get_device_proc_addr,
        get_pd_properties,
        get_pd_queue_families,
    })
}

fn device_type_rank(ty: vk::PhysicalDeviceType) -> u8 {
    match ty {
        vk::PhysicalDeviceType::DISCRETE_GPU => 0,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
        vk::PhysicalDeviceType::CPU => 3,
        _ => 4,
    }
}

fn probe_vulkan_targets() -> Result<VulkanTargets, Error> {
    let loaded = load_vulkan_entry()?;

    let api_version = match unsafe { loaded.entry.try_enumerate_instance_version() } {
        Ok(Some(v)) if v >= vk::API_VERSION_1_3 => vk::API_VERSION_1_3,
        _ => vk::API_VERSION_1_2,
    };

    let app_info = vk::ApplicationInfo::default()
        .application_name(c"render-bridge")
        .api_version(api_version);

    let available_exts = unsafe { loaded.entry.enumerate_instance_extension_properties(None) }
        .unwrap_or_default();
    let has_ext = |name: &CStr| {
        available_exts
            .iter()
            .any(|p| unsafe { CStr::from_ptr(p.extension_name.as_ptr()) == name })
    };
    let mut inst_exts = Vec::new();
    for ext in [c"VK_KHR_surface", c"VK_KHR_win32_surface"] {
        if has_ext(ext) {
            inst_exts.push(ext.as_ptr());
        }
    }

    let inst_info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .enabled_extension_names(&inst_exts);
    let instance = unsafe { loaded.entry.create_instance(&inst_info, None) }
        .map_err(|_| Error::UnsupportedBackend)?;

    match probe_with_instance(loaded, &instance) {
        Ok(targets) => Ok(targets),
        Err((module, err)) => {
            unsafe { instance.destroy_instance(None) };
            drop(module);
            Err(err)
        }
    }
}

fn probe_with_instance(
    loaded: LoadedVulkan,
    instance: &ash::Instance,
) -> Result<VulkanTargets, (PinnedModule, Error)> {
    let LoadedVulkan {
        module,
        entry,
        get_device_proc_addr,
        get_pd_properties,
        get_pd_queue_families,
    } = loaded;
    let raw_pds = match unsafe { instance.enumerate_physical_devices() } {
        Ok(pds) if !pds.is_empty() => pds,
        _ => return Err((module, Error::UnsupportedBackend)),
    };

    let mut ranked = Vec::new();
    for pd in raw_pds {
        let props = unsafe { instance.get_physical_device_properties(pd) };
        let qf_props = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let Some(graphics_family) = qf_props
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map(|i| i as u32)
        else {
            continue;
        };
        let exts = unsafe { instance.enumerate_device_extension_properties(pd) }
            .unwrap_or_default();
        let has_swapchain = exts
            .iter()
            .any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == c"VK_KHR_swapchain" });
        if !has_swapchain {
            continue;
        }
        ranked.push((
            device_type_rank(props.device_type),
            HelperPhysicalDevice {
                physical_device: pd,
                vendor_id: props.vendor_id,
                device_id: props.device_id,
                graphics_family,
            },
        ));
    }
    if ranked.is_empty() {
        return Err((module, Error::UnsupportedBackend));
    }
    ranked.sort_by_key(|(rank, _)| *rank);
    let physical_devices: Vec<HelperPhysicalDevice> = ranked.into_iter().map(|(_, pd)| pd).collect();
    let default_pd = &physical_devices[0];

    // Create a short-lived dummy device to resolve ICD/layer device-level entry points.
    // shortcut: hooks the first distinct ICD/layer address per entry point (discrete GPU preferred);
    // extend to per-ICD trampolines if multi-ICD hosts present on a second GPU.
    let queue_prio = [1.0f32];
    let queue_info = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(default_pd.graphics_family)
        .queue_priorities(&queue_prio);
    let swapchain_ext = [c"VK_KHR_swapchain".as_ptr()];
    let dev_info = vk::DeviceCreateInfo::default()
        .queue_create_infos(std::slice::from_ref(&queue_info))
        .enabled_extension_names(&swapchain_ext);

    let Ok(dummy_device) =
        (unsafe { instance.create_device(default_pd.physical_device, &dev_info, None) })
    else {
        return Err((module, Error::UnsupportedBackend));
    };

    let resolve_dev = |name: &CStr| -> vk::PFN_vkVoidFunction {
        unsafe { get_device_proc_addr(dummy_device.handle(), name.as_ptr()) }
    };
    let resolve_inst = |name: &CStr| -> vk::PFN_vkVoidFunction {
        unsafe { (entry.static_fn().get_instance_proc_addr)(instance.handle(), name.as_ptr()) }
    };

    let queue_present = resolve_dev(c"vkQueuePresentKHR");
    let create_swapchain = resolve_dev(c"vkCreateSwapchainKHR");
    let destroy_swapchain = resolve_dev(c"vkDestroySwapchainKHR");
    let destroy_device = resolve_dev(c"vkDestroyDevice");
    let get_device_queue = resolve_dev(c"vkGetDeviceQueue");
    let get_device_queue2 = resolve_dev(c"vkGetDeviceQueue2");
    let create_device = resolve_inst(c"vkCreateDevice");
    let create_win32_surface = resolve_inst(c"vkCreateWin32SurfaceKHR");
    let destroy_surface = resolve_inst(c"vkDestroySurfaceKHR");

    // Destroy the temporary device before installing any detours.
    unsafe { dummy_device.destroy_device(None) };

    let (Some(qp), Some(cs), Some(ds), Some(dd)) = (
        queue_present,
        create_swapchain,
        destroy_swapchain,
        destroy_device,
    ) else {
        return Err((module, Error::UnsupportedBackend));
    };
    let queue_present: VkQueuePresentKhrFn = unsafe { std::mem::transmute(qp) };
    let create_swapchain: VkCreateSwapchainKhrFn = unsafe { std::mem::transmute(cs) };
    let destroy_swapchain: VkDestroySwapchainKhrFn = unsafe { std::mem::transmute(ds) };
    let destroy_device: VkDestroyDeviceFn = unsafe { std::mem::transmute(dd) };

    Ok(VulkanTargets {
        helper: HelperContext {
            instance: instance.clone(),
            physical_devices,
            get_device_proc_addr,
            get_pd_properties,
            get_pd_queue_families,
            _vulkan_module: module,
        },
        queue_present,
        create_swapchain,
        destroy_swapchain,
        destroy_device,
        get_device_queue: get_device_queue.map(|f| unsafe { std::mem::transmute(f) }),
        get_device_queue2: get_device_queue2.map(|f| unsafe { std::mem::transmute(f) }),
        create_device: create_device.map(|f| unsafe { std::mem::transmute(f) }),
        create_win32_surface: create_win32_surface.map(|f| unsafe { std::mem::transmute(f) }),
        destroy_surface: destroy_surface.map(|f| unsafe { std::mem::transmute(f) }),
    })
}

fn make_detour<F: detour::Function>(
    seen_addrs: &mut HashSet<usize>,
    target: F,
    detour: F,
) -> Result<TypedDetour<F>, Error> {
    let created = unsafe { TypedDetour::<F>::new(target, detour) }
        .map_err(|e| Error::HookInstallFailed(e.to_string()))?;
    seen_addrs.insert(target.to_ptr() as usize);
    Ok(created)
}

fn make_opt_detour<F: detour::Function>(
    seen_addrs: &mut HashSet<usize>,
    name: &str,
    target: Option<F>,
    detour: F,
) -> Option<TypedDetour<F>> {
    let t = target?;
    if !seen_addrs.insert(t.to_ptr() as usize) {
        return None;
    }
    match unsafe { TypedDetour::<F>::new(t, detour) } {
        Ok(d) => Some(d),
        Err(e) => {
            log::warn!("failed to hook optional Vulkan function {name}: {e}");
            None
        }
    }
}

fn store_trampoline<F: detour::Function>(slot: &AtomicPtr<c_void>, detour: &TypedDetour<F>) {
    let f = unsafe { detour.trampoline() };
    slot.store(f.to_ptr() as *mut c_void, Ordering::Release);
}

fn store_opt_trampoline<F: detour::Function>(
    slot: &AtomicPtr<c_void>,
    detour: Option<&TypedDetour<F>>,
) {
    let ptr = detour.map_or(std::ptr::null_mut(), |d| {
        unsafe { d.trampoline() }.to_ptr() as *mut c_void
    });
    slot.store(ptr, Ordering::Release);
}

fn build_hook_entry(targets: &VulkanTargets) -> Result<HookEntry, Error> {
    let mut seen_addrs = HashSet::new();

    let queue_present = make_detour(
        &mut seen_addrs,
        targets.queue_present,
        vk_queue_present_detour as VkQueuePresentKhrFn,
    )?;
    let create_swapchain = make_detour(
        &mut seen_addrs,
        targets.create_swapchain,
        vk_create_swapchain_detour as VkCreateSwapchainKhrFn,
    )?;
    let destroy_swapchain = make_detour(
        &mut seen_addrs,
        targets.destroy_swapchain,
        vk_destroy_swapchain_detour as VkDestroySwapchainKhrFn,
    )?;
    let destroy_device = make_detour(
        &mut seen_addrs,
        targets.destroy_device,
        vk_destroy_device_detour as VkDestroyDeviceFn,
    )?;
    let get_device_queue = make_opt_detour(
        &mut seen_addrs,
        "vkGetDeviceQueue",
        targets.get_device_queue,
        vk_get_device_queue_detour as VkGetDeviceQueueFn,
    );
    let get_device_queue2 = make_opt_detour(
        &mut seen_addrs,
        "vkGetDeviceQueue2",
        targets.get_device_queue2,
        vk_get_device_queue2_detour as VkGetDeviceQueue2Fn,
    );
    let create_device = make_opt_detour(
        &mut seen_addrs,
        "vkCreateDevice",
        targets.create_device,
        vk_create_device_detour as VkCreateDeviceFn,
    );
    let mut create_win32_surface = make_opt_detour(
        &mut seen_addrs,
        "vkCreateWin32SurfaceKHR",
        targets.create_win32_surface,
        vk_create_win32_surface_detour as VkCreateWin32SurfaceKhrFn,
    );
    let destroy_surface = make_opt_detour(
        &mut seen_addrs,
        "vkDestroySurfaceKHR",
        targets.destroy_surface,
        vk_destroy_surface_detour as VkDestroySurfaceKhrFn,
    );
    if destroy_surface.is_none() {
        create_win32_surface = None;
    }

    store_trampoline(&ORIGINAL_QUEUE_PRESENT, &queue_present);
    store_trampoline(&ORIGINAL_CREATE_SWAPCHAIN, &create_swapchain);
    store_trampoline(&ORIGINAL_DESTROY_SWAPCHAIN, &destroy_swapchain);
    store_trampoline(&ORIGINAL_DESTROY_DEVICE, &destroy_device);
    store_opt_trampoline(&ORIGINAL_GET_DEVICE_QUEUE, get_device_queue.as_ref());
    store_opt_trampoline(&ORIGINAL_GET_DEVICE_QUEUE2, get_device_queue2.as_ref());
    store_opt_trampoline(&ORIGINAL_CREATE_DEVICE, create_device.as_ref());
    store_opt_trampoline(&ORIGINAL_CREATE_WIN32_SURFACE, create_win32_surface.as_ref());
    store_opt_trampoline(&ORIGINAL_DESTROY_SURFACE, destroy_surface.as_ref());

    Ok(HookEntry {
        queue_present,
        create_swapchain,
        destroy_swapchain,
        destroy_device,
        get_device_queue,
        get_device_queue2,
        create_device,
        create_win32_surface,
        destroy_surface,
    })
}

fn clear_hook_entry(slot: &mut Option<HookEntry>) {
    ORIGINAL_QUEUE_PRESENT.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_CREATE_SWAPCHAIN.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_DESTROY_SWAPCHAIN.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_DESTROY_DEVICE.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_GET_DEVICE_QUEUE.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_GET_DEVICE_QUEUE2.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_CREATE_DEVICE.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_CREATE_WIN32_SURFACE.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_DESTROY_SURFACE.store(std::ptr::null_mut(), Ordering::SeqCst);
    drain_in_flight(&HOOK_IN_FLIGHT);
    *slot = None;
}

fn destroy_helper_ctx() {
    drop(lock_unpoison(&HELPER_CTX).take());
}

pub(crate) fn install() -> Result<(), Error> {
    let targets = probe_vulkan_targets()?;
    let mut slot = lock_unpoison(&ACTIVE_HOOK);

    clear_hook_entry(&mut slot);
    destroy_helper_ctx();
    with_registry(VulkanRegistry::clear);

    let entry = build_hook_entry(&targets)?;

    *lock_unpoison(&HELPER_CTX) = Some(targets.helper);

    *slot = Some(entry);
    let entry = slot.as_ref().expect("hook entry initialized");
    if let Err(err) = unsafe { entry.set_enabled(true) } {
        clear_hook_entry(&mut slot);
        destroy_helper_ctx();
        return Err(Error::HookInstallFailed(err.to_string()));
    }

    Ok(())
}

fn has_live_session() -> bool {
    SHUTDOWN_GATE.has_live_session()
}

pub(crate) fn cleanup_idle_session() -> bool {
    cleanup_current_thread_session(false);
    has_live_session()
}

pub(crate) fn stop() -> Result<(), Error> {
    cleanup_current_thread_session(true);
    SHUTDOWN_GATE.wait();

    let mut slot = lock_unpoison(&ACTIVE_HOOK);

    if let Some(entry) = slot.as_ref() {
        if let Err(err) = unsafe { entry.set_enabled(false) } {
            return Err(Error::HookRemoveFailed(err.to_string()));
        }

        drain_in_flight(&HOOK_IN_FLIGHT);
        // shortcut: wait 50ms (>1 Windows scheduler quantum) for any thread resumed in detour's
        // relay/prologue window before HOOK_IN_FLIGHT++ to finish while trampolines are still valid.
        std::thread::sleep(Duration::from_millis(50));
        clear_hook_entry(&mut slot);
    }

    with_registry(VulkanRegistry::clear);
    destroy_helper_ctx();

    if has_live_session() {
        log::warn!(
            "timed out waiting for render thread to release Vulkan/ImGui resources; hooks disabled"
        );
        return Err(Error::ShutdownTimeout);
    }

    Ok(())
}

fn cleanup_current_thread_session(allow_vk_destroy: bool) {
    let _ = FAILED_INIT.try_with(|f| f.set(None));
    if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let _ = RENDER_STATE.try_with(|cell| {
        if let Ok(mut slot) = cell.0.try_borrow_mut()
            && let Some(mut rs) = slot.take()
            && allow_vk_destroy
        {
            let _teardown = lock_unpoison(&DEVICE_TEARDOWN_LOCK);
            let generation = state::session_generation();
            let device_epoch = DEVICE_EPOCH.load(Ordering::Acquire);
            if rs.generation == generation && rs.device_epoch == device_epoch {
                rs.session.destroy();
            }
        }
    });
}

fn cleanup_swapchain_on_current_thread(device: vk::Device, swapchain: vk::SwapchainKHR) {
    if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let generation = state::session_generation();
    let device_epoch = DEVICE_EPOCH.load(Ordering::Acquire);
    let _ = RENDER_STATE.try_with(|cell| {
        if let Ok(mut slot) = cell.0.try_borrow_mut()
            && let Some(rs) = slot.as_deref_mut()
            && rs.generation == generation
            && rs.device_epoch == device_epoch
            && rs.session.presenter_mut().device_handle() == device
            && rs.session.presenter_mut().swapchain_handle() == swapchain
        {
            rs.session.presenter_mut().clear_swapchain();
        }
    });
}

fn cleanup_device_on_current_thread(device: vk::Device, live_epoch: Option<u64>) {
    let _ = FAILED_INIT.try_with(|f| f.set(None));
    if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let mut dropped = false;
    let _ = RENDER_STATE.try_with(|cell| {
        if let Ok(mut slot) = cell.0.try_borrow_mut()
            && slot
                .as_mut()
                .is_some_and(|rs| rs.session.presenter_mut().device_handle() == device)
            && let Some(mut rs) = slot.take()
        {
            if rs.generation == state::session_generation() && live_epoch == Some(rs.device_epoch) {
                rs.session.destroy();
            }
            dropped = true;
        }
    });
    if dropped {
        RETRY_EPOCH.fetch_add(1, Ordering::Release);
    }
}

fn find_process_window(extent: vk::Extent2D) -> Option<HWND> {
    struct Search {
        pid: u32,
        target_w: i32,
        target_h: i32,
        exact: HWND,
        fallback: HWND,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        let search = unsafe { &mut *(data as *mut Search) };
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if owner != search.pid || unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return 1;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 0 || h <= 0 {
            return 1;
        }
        if w == search.target_w && h == search.target_h {
            search.exact = hwnd;
            return 0;
        }
        if search.fallback.is_null() {
            search.fallback = hwnd;
        }
        1
    }

    let pid = std::process::id();
    let mut search = Search {
        pid,
        target_w: extent.width as i32,
        target_h: extent.height as i32,
        exact: std::ptr::null_mut(),
        fallback: std::ptr::null_mut(),
    };
    unsafe { EnumWindows(Some(visit), &mut search as *mut Search as LPARAM) };
    if !search.exact.is_null() {
        Some(search.exact)
    } else if !search.fallback.is_null() {
        Some(search.fallback)
    } else {
        None
    }
}

fn query_swapchain_images(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
) -> Option<Arc<[vk::Image]>> {
    let get_device_proc_addr = with_helper(|h| h.get_device_proc_addr)?;
    let sym = unsafe { get_device_proc_addr(device, c"vkGetSwapchainImagesKHR".as_ptr()) }?;
    let get_images: VkGetSwapchainImagesKhrFn = unsafe { std::mem::transmute(sym) };

    let mut count = 0u32;
    let res = unsafe { get_images(device, swapchain, &mut count, std::ptr::null_mut()) };
    if res != vk::Result::SUCCESS || count == 0 {
        return None;
    }
    let mut images = vec![vk::Image::null(); count as usize];
    let res = unsafe { get_images(device, swapchain, &mut count, images.as_mut_ptr()) };
    if res != vk::Result::SUCCESS {
        return None;
    }
    images.truncate(count as usize);
    Some(Arc::from(images))
}

fn build_vulkan_init(
    swapchain: vk::SwapchainKHR,
    swap_info: &SwapchainInfo,
    queue: vk::Queue,
) -> Result<VulkanInit, String> {
    let (device_info, queue_info) = with_registry(|reg| {
        (
            reg.devices.get(&(swap_info.device.as_raw() as usize)).cloned(),
            reg.queues.get(&(queue.as_raw() as usize)).copied(),
        )
    });

    if device_info
        .as_ref()
        .is_some_and(|d| !d.dynamic_rendering_enabled)
    {
        return Err("Vulkan device was created without dynamicRendering enabled".to_string());
    }
    if device_info.is_none() {
        // shortcut: late injection never sees the host's vkCreateDevice, so enabled features are
        // unknowable; we assume dynamicRendering is on (Minecraft's Vulkan backend requires it) and
        // guess the queue family if vkGetDeviceQueue was missed too. Add a render-pass fallback
        // before targeting hosts that draw with classic render passes.
        log::warn!(
            "Vulkan device was created before install(); assuming dynamicRendering is enabled \
             (a host without it may lose the device)"
        );
    }

    let (instance, physical_device, get_device_proc_addr, default_graphics_family) =
        with_helper(|helper| {
            let pd_idx = device_info.as_ref().map_or(0, |d| d.helper_pd_index);
            let pd = &helper.physical_devices[pd_idx.min(helper.physical_devices.len() - 1)];
            (
                helper.instance.clone(),
                pd.physical_device,
                helper.get_device_proc_addr,
                pd.graphics_family,
            )
        })
        .ok_or_else(|| "Vulkan helper instance is not initialized".to_string())?;

    let queue_family_index = queue_info
        .filter(|q| q.device == swap_info.device)
        .map(|q| q.family_index)
        .or_else(|| device_info.as_ref().map(|d| d.graphics_family))
        .unwrap_or(default_graphics_family);

    let qf_props = unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
    let supports_graphics = qf_props
        .get(queue_family_index as usize)
        .is_some_and(|qf| qf.queue_flags.contains(vk::QueueFlags::GRAPHICS));
    if !supports_graphics {
        return Err(format!(
            "Vulkan present queue family {queue_family_index} does not support graphics"
        ));
    }

    let ash_device = unsafe {
        ash::Device::load_with(
            |name| {
                get_device_proc_addr(swap_info.device, name.as_ptr())
                    .map_or(std::ptr::null(), |f| f as usize as *const c_void)
            },
            swap_info.device,
        )
    };

    Ok(VulkanInit {
        instance,
        physical_device,
        device: ash_device,
        get_device_proc_addr,
        queue,
        queue_family_index,
        swapchain: SwapchainInit {
            id: swap_info.id,
            swapchain,
            format: swap_info.format,
            extent: swap_info.extent,
            images: Arc::clone(&swap_info.images),
        },
    })
}

fn init_render_state(
    generation: u64,
    retry_epoch: u64,
    swapchain: vk::SwapchainKHR,
    swap_info: &SwapchainInfo,
    queue: vk::Queue,
    released_session: bool,
) -> Option<Box<RenderState>> {
    let init = match build_vulkan_init(swapchain, swap_info, queue) {
        Ok(init) => init,
        Err(err) => {
            log::error!("failed to prepare Vulkan presenter: {err}");
            if released_session {
                RETRY_EPOCH.fetch_add(1, Ordering::AcqRel);
            }
            let destroy_epoch = DEVICE_DESTROY_EPOCH.load(Ordering::Acquire);
            let _ = FAILED_INIT.try_with(|f| {
                f.set(Some(FailedInit::PresenterError {
                    generation,
                    destroy_epoch,
                    swapchain_id: swap_info.id,
                }))
            });
            return None;
        }
    };

    let mut acquired_lease = false;
    let init_res = FrameSession::new(|imgui| {
        acquired_lease = true;
        VulkanPresenter::new(init, imgui)
    });
    match init_res {
        Ok(mut session) => {
            let live_guard = LiveSessionGuard::acquire(swap_info.device);
            if state::lifecycle_state() != state::LifecycleState::Active {
                session.destroy();
                drop(session);
                drop(live_guard);
                return None;
            }
            let weak_swap = Arc::downgrade(&session.presenter_mut().swapchain_resources());
            with_registry(|reg| {
                reg.active_swapchain_res = Some(weak_swap);
            });
            // Capture DEVICE_EPOCH after acquiring ImGui's thread lease so any bump from a prior
            // owner's vkDestroyDevice is already visible.
            let device_epoch = DEVICE_EPOCH.load(Ordering::Acquire);
            Some(Box::new(RenderState {
                generation,
                device_epoch,
                pending_input: crate::input::PendingInput::default(),
                session,
                _live_guard: live_guard,
            }))
        }
        Err(err) => {
            log::error!("failed to initialize Vulkan presenter: {err}");
            let failed = if acquired_lease {
                let destroy_epoch = DEVICE_DESTROY_EPOCH.load(Ordering::Acquire);
                // Wake LeaseConflict waiters now that dear-imgui-rs's thread lease is free;
                // PresenterError ignores RETRY_EPOCH so two failing devices never ping-pong.
                RETRY_EPOCH.fetch_add(1, Ordering::AcqRel);
                FailedInit::PresenterError {
                    generation,
                    destroy_epoch,
                    swapchain_id: swap_info.id,
                }
            } else {
                let mut failed_retry_epoch = retry_epoch;
                if released_session {
                    // Wake LeaseConflict waiters after releasing our old session; suppress our own
                    // retry only if no other thread released the lease concurrently.
                    let prev_retry = RETRY_EPOCH.fetch_add(1, Ordering::AcqRel);
                    if prev_retry == retry_epoch {
                        failed_retry_epoch = prev_retry + 1;
                    }
                }
                FailedInit::LeaseConflict {
                    generation,
                    retry_epoch: failed_retry_epoch,
                    swapchain_id: swap_info.id,
                }
            };
            let _ = FAILED_INIT.try_with(|f| f.set(Some(failed)));
            None
        }
    }
}

fn should_skip_failed_init(
    generation: u64,
    destroy_epoch: u64,
    retry_epoch: u64,
    swapchain_id: u64,
) -> bool {
    FAILED_INIT
        .try_with(|f| {
            let Some(failed) = f.get() else {
                return false;
            };
            let matches = match failed {
                FailedInit::LeaseConflict {
                    generation: fg,
                    retry_epoch: fr,
                    swapchain_id: fs,
                } => (fg, fr, fs) == (generation, retry_epoch, swapchain_id),
                FailedInit::PresenterError {
                    generation: fg,
                    destroy_epoch: fd,
                    swapchain_id: fs,
                } => (fg, fd, fs) == (generation, destroy_epoch, swapchain_id),
            };
            if matches {
                return true;
            }
            f.set(None);
            false
        })
        .unwrap_or(true)
}

enum PresentOutcome {
    Passthrough,
    RequestRecreate,
    Signal(vk::Semaphore),
}

fn on_queue_present(queue: vk::Queue, present_info: &vk::PresentInfoKHR<'_>) -> PresentOutcome {
    if state::lifecycle_state() != state::LifecycleState::Active {
        return PresentOutcome::Passthrough;
    }
    if present_info.swapchain_count == 0
        || present_info.p_swapchains.is_null()
        || present_info.p_image_indices.is_null()
    {
        return PresentOutcome::Passthrough;
    }

    let swapchain = unsafe { *present_info.p_swapchains };
    let image_index = unsafe { *present_info.p_image_indices } as usize;
    let wait_semaphores: &[vk::Semaphore] = if present_info.wait_semaphore_count > 0
        && !present_info.p_wait_semaphores.is_null()
    {
        unsafe {
            std::slice::from_raw_parts(
                present_info.p_wait_semaphores,
                present_info.wait_semaphore_count as usize,
            )
        }
    } else {
        &[]
    };

    let swap_info = with_registry(|reg| {
        if let Some(info) = reg.swapchains.get(&swapchain.as_raw()).cloned() {
            Ok(info)
        } else {
            let first_time = reg.recreation_requested.insert(swapchain.as_raw());
            Err(first_time)
        }
    });
    let swap_info = match swap_info {
        Ok(info) => info,
        Err(true) => return PresentOutcome::RequestRecreate,
        Err(false) => return PresentOutcome::Passthrough,
    };

    if swap_info.extent.width == 0 || swap_info.extent.height == 0 {
        return PresentOutcome::Passthrough;
    }
    let viewport = [swap_info.extent.width as f32, swap_info.extent.height as f32];

    let generation = state::session_generation();
    let device_epoch = DEVICE_EPOCH.load(Ordering::Acquire);
    let destroy_epoch = DEVICE_DESTROY_EPOCH.load(Ordering::Acquire);
    let retry_epoch = RETRY_EPOCH.load(Ordering::Acquire);

    if should_skip_failed_init(generation, destroy_epoch, retry_epoch, swap_info.id) {
        return PresentOutcome::Passthrough;
    }

    // Build FrameSession before touching RENDER_STATE so dear-imgui-rs's TLS registers first.
    let mut initial = if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(true) {
        let Some(rs) =
            init_render_state(generation, retry_epoch, swapchain, &swap_info, queue, false)
        else {
            return PresentOutcome::Passthrough;
        };
        let _ = RENDER_STATE_INIT.try_with(|f| f.set(true));
        Some(rs)
    } else {
        None
    };

    let mut signal = None;
    let _ = RENDER_STATE.try_with(|cell| {
        let Ok(mut slot) = cell.0.try_borrow_mut() else {
            return;
        };

        let mut released_session = false;
        if let Some(rs) = initial.take() {
            *slot = Some(rs);
        } else if let Some(existing) = slot.as_mut() {
            // Follow another swapchain on the same device only once it replaces the bound one
            // (bound destroyed, or created with oldSwapchain = bound). Otherwise a second window
            // would rebuild views (and wait for the queue) on every present.
            let presenter = existing.session.presenter_mut();
            let bound = presenter.swapchain_handle();
            if existing.generation == generation
                && existing.device_epoch == device_epoch
                && presenter.device_handle() == swap_info.device
                && presenter.swapchain_id() != swap_info.id
                && bound != vk::SwapchainKHR::null()
                && swap_info.old_swapchain != bound
            {
                return;
            }
            let needs_recreate = existing.generation != generation
                || existing.device_epoch != device_epoch
                || existing.session.presenter_mut().device_handle() != swap_info.device
                || existing.session.presenter_mut().queue_handle() != queue
                || existing.session.presenter_mut().format() != swap_info.format;
            if needs_recreate {
                if existing.generation == generation && existing.device_epoch == device_epoch {
                    let _teardown = lock_unpoison(&DEVICE_TEARDOWN_LOCK);
                    if DEVICE_EPOCH.load(Ordering::Acquire) == existing.device_epoch {
                        existing.session.destroy();
                    }
                }
                *slot = None;
                released_session = true;
            } else if existing.session.presenter_mut().swapchain_id() != swap_info.id {
                let target = SwapchainInit {
                    id: swap_info.id,
                    swapchain,
                    format: swap_info.format,
                    extent: swap_info.extent,
                    images: Arc::clone(&swap_info.images),
                };
                if let Err(err) = existing.session.presenter_mut().update_swapchain(target) {
                    log::error!("failed to update Vulkan swapchain: {err}");
                    return;
                }
            }
        }

        if slot.is_none() {
            *slot = init_render_state(
                generation,
                retry_epoch,
                swapchain,
                &swap_info,
                queue,
                released_session,
            );
        }

        let Some(render_state) = slot.as_deref_mut() else {
            return;
        };

        let hwnd = swap_info.hwnd.or_else(|| {
            if swap_info
                .last_hwnd_probe
                .is_some_and(|last| last.elapsed() < HWND_PROBE_INTERVAL)
            {
                return None;
            }
            let now = Instant::now();
            let found = find_process_window(swap_info.extent).map(|h| h as usize);
            with_registry(|reg| {
                if let Some(entry) = reg.swapchains.get_mut(&swapchain.as_raw())
                    && entry.id == swap_info.id
                {
                    entry.last_hwnd_probe = Some(now);
                    if let Some(h) = found {
                        entry.hwnd = Some(h);
                    }
                }
            });
            found
        });
        if let Some(hwnd) = hwnd {
            crate::input::attach_window(hwnd as HWND);
        }
        crate::input::take_pending(&mut render_state.pending_input);

        render_state
            .session
            .presenter_mut()
            .set_present_target(image_index, wait_semaphores);

        let result = state::with_callback(|callback| {
            render_state.session.render_frame_with_input(
                viewport,
                &render_state.pending_input.key_events,
                &render_state.pending_input.imgui_events,
                |ctx| callback(ctx),
            )
        });

        signal = render_state.session.presenter_mut().take_signal_semaphore();
        match result {
            Some(Ok(outcome)) => crate::input::update_frame_state(outcome),
            Some(Err(err)) => log::error!("Vulkan frame render failed: {err}"),
            None => {}
        }
    });

    signal.map_or(PresentOutcome::Passthrough, PresentOutcome::Signal)
}

unsafe extern "system" fn vk_create_win32_surface_detour(
    instance: vk::Instance,
    p_create_info: *const vk::Win32SurfaceCreateInfoKHR<'static>,
    p_allocator: *const vk::AllocationCallbacks<'static>,
    p_surface: *mut vk::SurfaceKHR,
) -> vk::Result {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_CREATE_WIN32_SURFACE.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    let original: VkCreateWin32SurfaceKhrFn = unsafe { std::mem::transmute(orig_ptr) };
    let res = unsafe { original(instance, p_create_info, p_allocator, p_surface) };
    if res == vk::Result::SUCCESS && !p_create_info.is_null() && !p_surface.is_null() {
        state::catch_ffi_panic("vkCreateWin32SurfaceKHR hook", || {
            let hwnd = unsafe { (*p_create_info).hwnd } as usize;
            let surface = unsafe { *p_surface }.as_raw();
            if hwnd != 0 && surface != 0 {
                with_registry(|reg| {
                    reg.surfaces.insert(surface, hwnd);
                });
            }
        });
    }
    res
}

unsafe extern "system" fn vk_destroy_surface_detour(
    instance: vk::Instance,
    surface: vk::SurfaceKHR,
    p_allocator: *const vk::AllocationCallbacks<'static>,
) {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_DESTROY_SURFACE.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return;
    }
    state::catch_ffi_panic("vkDestroySurfaceKHR hook", || {
        with_registry(|reg| {
            reg.surfaces.remove(&surface.as_raw());
        });
    });
    let original: VkDestroySurfaceKhrFn = unsafe { std::mem::transmute(orig_ptr) };
    unsafe { original(instance, surface, p_allocator) };
}

unsafe extern "system" fn vk_create_device_detour(
    physical_device: vk::PhysicalDevice,
    p_create_info: *const vk::DeviceCreateInfo<'static>,
    p_allocator: *const vk::AllocationCallbacks<'static>,
    p_device: *mut vk::Device,
) -> vk::Result {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_CREATE_DEVICE.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    let original: VkCreateDeviceFn = unsafe { std::mem::transmute(orig_ptr) };
    let res = unsafe { original(physical_device, p_create_info, p_allocator, p_device) };
    if res == vk::Result::SUCCESS && !p_create_info.is_null() && !p_device.is_null() {
        state::catch_ffi_panic("vkCreateDevice hook", || {
            let device = unsafe { *p_device };
            let create_info = unsafe { &*p_create_info };
            if let Some(info) = resolve_device_info(physical_device, create_info) {
                with_registry(|reg| {
                    reg.devices.insert(device.as_raw() as usize, info);
                });
            }
        });
    }
    res
}

fn has_dynamic_rendering_feature(create_info: &vk::DeviceCreateInfo<'_>) -> bool {
    let mut ptr = create_info.p_next as *const vk::BaseInStructure<'_>;
    while !ptr.is_null() {
        let base = unsafe { &*ptr };
        match base.s_type {
            vk::StructureType::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES => {
                let f13 = unsafe { &*(ptr as *const vk::PhysicalDeviceVulkan13Features<'_>) };
                if f13.dynamic_rendering != vk::FALSE {
                    return true;
                }
            }
            vk::StructureType::PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES => {
                let dr = unsafe { &*(ptr as *const vk::PhysicalDeviceDynamicRenderingFeatures<'_>) };
                if dr.dynamic_rendering != vk::FALSE {
                    return true;
                }
            }
            _ => {}
        }
        ptr = base.p_next;
    }
    false
}

fn resolve_device_info(
    host_pd: vk::PhysicalDevice,
    create_info: &vk::DeviceCreateInfo<'_>,
) -> Option<DeviceInfo> {
    let dynamic_rendering_enabled = has_dynamic_rendering_feature(create_info);
    with_helper(|helper| {
        let mut helper_pd_index = 0;
        if let Some(get_props) = helper.get_pd_properties {
            let mut props = vk::PhysicalDeviceProperties::default();
            unsafe { get_props(host_pd, &mut props) };
            if let Some(idx) = helper
                .physical_devices
                .iter()
                .position(|pd| pd.vendor_id == props.vendor_id && pd.device_id == props.device_id)
            {
                helper_pd_index = idx;
            }
        }

        let mut graphics_family = helper.physical_devices[helper_pd_index].graphics_family;
        if let Some(get_qfs) = helper.get_pd_queue_families
            && create_info.queue_create_info_count > 0
            && !create_info.p_queue_create_infos.is_null()
        {
            let mut count = 0u32;
            unsafe { get_qfs(host_pd, &mut count, std::ptr::null_mut()) };
            if count > 0 {
                let mut qfs = vec![vk::QueueFamilyProperties::default(); count as usize];
                unsafe { get_qfs(host_pd, &mut count, qfs.as_mut_ptr()) };
                let reqs = unsafe {
                    std::slice::from_raw_parts(
                        create_info.p_queue_create_infos,
                        create_info.queue_create_info_count as usize,
                    )
                };
                for req in reqs {
                    if let Some(qf) = qfs.get(req.queue_family_index as usize)
                        && qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    {
                        graphics_family = req.queue_family_index;
                        break;
                    }
                }
            }
        }

        DeviceInfo {
            helper_pd_index,
            graphics_family,
            dynamic_rendering_enabled,
        }
    })
}

unsafe extern "system" fn vk_destroy_device_detour(
    device: vk::Device,
    p_allocator: *const vk::AllocationCallbacks<'static>,
) {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_DESTROY_DEVICE.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return;
    }
    state::catch_ffi_panic("vkDestroyDevice hook", || {
        DEVICE_DESTROY_EPOCH.fetch_add(1, Ordering::Release);
        let dev_raw = device.as_raw() as usize;
        let live_epoch = if dev_raw != 0 {
            let _teardown = lock_unpoison(&DEVICE_TEARDOWN_LOCK);
            ACTIVE_DEVICE
                .compare_exchange(dev_raw, 0, Ordering::AcqRel, Ordering::Acquire)
                .ok()
                .map(|_| DEVICE_EPOCH.fetch_add(1, Ordering::Release))
        } else {
            None
        };
        cleanup_device_on_current_thread(device, live_epoch);
        with_registry(|reg| {
            reg.devices.remove(&dev_raw);
            reg.queues.retain(|_, q| q.device != device);
            reg.swapchains.retain(|_, s| s.device != device);
        });
    });
    let original: VkDestroyDeviceFn = unsafe { std::mem::transmute(orig_ptr) };
    unsafe { original(device, p_allocator) };
}

fn record_device_queue(device: vk::Device, queue_family_index: u32, p_queue: *mut vk::Queue) {
    let queue = unsafe { *p_queue };
    if queue != vk::Queue::null() {
        with_registry(|reg| {
            reg.queues.insert(
                queue.as_raw() as usize,
                QueueInfo {
                    device,
                    family_index: queue_family_index,
                },
            );
        });
    }
}

unsafe extern "system" fn vk_get_device_queue_detour(
    device: vk::Device,
    queue_family_index: u32,
    queue_index: u32,
    p_queue: *mut vk::Queue,
) {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_GET_DEVICE_QUEUE.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return;
    }
    let original: VkGetDeviceQueueFn = unsafe { std::mem::transmute(orig_ptr) };
    unsafe { original(device, queue_family_index, queue_index, p_queue) };
    if !p_queue.is_null() {
        state::catch_ffi_panic("vkGetDeviceQueue hook", || {
            record_device_queue(device, queue_family_index, p_queue);
        });
    }
}

unsafe extern "system" fn vk_get_device_queue2_detour(
    device: vk::Device,
    p_queue_info: *const vk::DeviceQueueInfo2<'static>,
    p_queue: *mut vk::Queue,
) {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_GET_DEVICE_QUEUE2.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return;
    }
    let original: VkGetDeviceQueue2Fn = unsafe { std::mem::transmute(orig_ptr) };
    unsafe { original(device, p_queue_info, p_queue) };
    if !p_queue_info.is_null() && !p_queue.is_null() {
        state::catch_ffi_panic("vkGetDeviceQueue2 hook", || {
            let family_index = unsafe { (*p_queue_info).queue_family_index };
            record_device_queue(device, family_index, p_queue);
        });
    }
}

unsafe extern "system" fn vk_create_swapchain_detour(
    device: vk::Device,
    p_create_info: *const vk::SwapchainCreateInfoKHR<'static>,
    p_allocator: *const vk::AllocationCallbacks<'static>,
    p_swapchain: *mut vk::SwapchainKHR,
) -> vk::Result {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_CREATE_SWAPCHAIN.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    let original: VkCreateSwapchainKhrFn = unsafe { std::mem::transmute(orig_ptr) };
    let mut effective_usage = vk::ImageUsageFlags::empty();
    let res = if !p_create_info.is_null() {
        let orig_info = unsafe { *p_create_info };
        if orig_info
            .image_usage
            .contains(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        {
            effective_usage = orig_info.image_usage;
            unsafe { original(device, p_create_info, p_allocator, p_swapchain) }
        } else {
            // Vulkan WSI guarantees COLOR_ATTACHMENT support on every swapchain; adding it lets
            // offscreen/blit-only hosts display the overlay without altering host transfer usage.
            let mut modified = orig_info;
            modified.image_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
            let mod_res = unsafe { original(device, &modified, p_allocator, p_swapchain) };
            if mod_res == vk::Result::SUCCESS {
                effective_usage = modified.image_usage;
                mod_res
            } else if orig_info.old_swapchain == vk::SwapchainKHR::null() {
                effective_usage = orig_info.image_usage;
                unsafe { original(device, p_create_info, p_allocator, p_swapchain) }
            } else {
                // `oldSwapchain` is retired (not destroyed) on failure; retrying with null would
                // fail with ERROR_NATIVE_WINDOW_IN_USE_KHR and mask the original Vulkan error.
                mod_res
            }
        }
    } else {
        unsafe { original(device, p_create_info, p_allocator, p_swapchain) }
    };
    if res == vk::Result::SUCCESS && !p_create_info.is_null() && !p_swapchain.is_null() {
        state::catch_ffi_panic("vkCreateSwapchainKHR hook", || {
            let info = unsafe { &*p_create_info };
            let swapchain = unsafe { *p_swapchain };
            if !effective_usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT) {
                log::warn!(
                    "skipping Vulkan swapchain without VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT"
                );
                with_registry(|reg| {
                    reg.recreation_requested.insert(swapchain.as_raw());
                });
                return;
            }
            let Some(images) = query_swapchain_images(device, swapchain) else {
                log::warn!("failed to query Vulkan swapchain images");
                with_registry(|reg| {
                    reg.recreation_requested.insert(swapchain.as_raw());
                });
                return;
            };
            let surface_hwnd =
                with_registry(|reg| reg.surfaces.get(&info.surface.as_raw()).copied());
            let hwnd = surface_hwnd
                .or_else(|| find_process_window(info.image_extent).map(|h| h as usize));
            let last_hwnd_probe = hwnd.is_none().then(Instant::now);
            let id = NEXT_SWAPCHAIN_ID.fetch_add(1, Ordering::Relaxed);
            with_registry(|reg| {
                reg.recreation_requested.remove(&swapchain.as_raw());
                reg.swapchains.insert(
                    swapchain.as_raw(),
                    SwapchainInfo {
                        id,
                        device,
                        old_swapchain: info.old_swapchain,
                        hwnd,
                        last_hwnd_probe,
                        format: info.image_format,
                        extent: info.image_extent,
                        images,
                    },
                );
            });
        });
    }
    res
}

unsafe extern "system" fn vk_destroy_swapchain_detour(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    p_allocator: *const vk::AllocationCallbacks<'static>,
) {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_DESTROY_SWAPCHAIN.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return;
    }
    state::catch_ffi_panic("vkDestroySwapchainKHR hook", || {
        cleanup_swapchain_on_current_thread(device, swapchain);
        let shared = with_registry(|reg| {
            reg.swapchains.remove(&swapchain.as_raw());
            reg.recreation_requested.remove(&swapchain.as_raw());
            reg.active_swapchain_res.as_ref().and_then(Weak::upgrade)
        });
        // Destroy swapchain-bound views and semaphores even when vkDestroySwapchainKHR is called
        // from a different thread than the render thread.
        if let Some(shared) = shared {
            lock_unpoison(&shared).clear_if_matches(device, swapchain);
        }
    });
    let original: VkDestroySwapchainKhrFn = unsafe { std::mem::transmute(orig_ptr) };
    unsafe { original(device, swapchain, p_allocator) };
}

unsafe extern "system" fn vk_queue_present_detour(
    queue: vk::Queue,
    p_present_info: *const vk::PresentInfoKHR<'static>,
) -> vk::Result {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let orig_ptr = ORIGINAL_QUEUE_PRESENT.load(Ordering::SeqCst);
    if orig_ptr.is_null() {
        return vk::Result::ERROR_DEVICE_LOST;
    }

    let mut outcome = PresentOutcome::Passthrough;
    if !p_present_info.is_null() {
        state::catch_ffi_panic("vkQueuePresentKHR hook", || {
            let present_info = unsafe { &*p_present_info };
            outcome = on_queue_present(queue, present_info);
        });
    }

    let original: VkQueuePresentKhrFn = unsafe { std::mem::transmute(orig_ptr) };
    let res = match outcome {
        PresentOutcome::Signal(sem) => {
            let mut modified = unsafe { *p_present_info };
            modified.wait_semaphore_count = 1;
            modified.p_wait_semaphores = &sem;
            unsafe { original(queue, &modified) }
        }
        PresentOutcome::Passthrough | PresentOutcome::RequestRecreate => {
            unsafe { original(queue, p_present_info) }
        }
    };

    if state::lifecycle_state() == state::LifecycleState::Stopping {
        state::catch_ffi_panic("vkQueuePresentKHR shutdown cleanup", || {
            cleanup_current_thread_session(true);
        });
    }

    if matches!(outcome, PresentOutcome::RequestRecreate)
        && (res == vk::Result::SUCCESS || res == vk::Result::SUBOPTIMAL_KHR)
    {
        if !p_present_info.is_null() {
            let info = unsafe { &*p_present_info };
            if !info.p_results.is_null() && info.swapchain_count > 0 {
                unsafe { *info.p_results = vk::Result::ERROR_OUT_OF_DATE_KHR };
            }
        }
        return vk::Result::ERROR_OUT_OF_DATE_KHR;
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use crate::Color;
    use crate::backend::vulkan::tests::TestVkContext;

    #[test]
    fn late_install_recreates_swapchain_renders_resizes_and_stops() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        let last_viewport = Arc::new(Mutex::new([0.0f32; 2]));
        let vp_cb = Arc::clone(&last_viewport);

        // Snapshot the driver entry points we detour, to prove stop() restores them byte-for-byte.
        let targets = probe_vulkan_targets().expect("probe Vulkan targets");
        let orig_prologues = hooked_prologues(&targets);

        // Late install: host swapchain already exists before install().
        crate::install(move |ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
            *vp_cb.lock().unwrap() = ctx.viewport();
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [110.0, 110.0],
                Color::rgba8(255, 0, 255, 255),
            );
            ctx.menu(|ui| {
                ui.window("Hooked Vk")
                    .position([140.0, 10.0], dear_imgui_rs::Condition::Always)
                    .size([150.0, 100.0], dear_imgui_rs::Condition::Always)
                    .build(|| ui.text("hello vulkan"));
            });
        })
        .expect("install on Vulkan process");
        assert_ne!(
            hooked_prologues(&targets)[0],
            orig_prologues[0],
            "vkQueuePresentKHR must be detoured after install()"
        );

        // First present on an unknown swapchain requests recreation via ERROR_OUT_OF_DATE_KHR
        // and propagates it into pResults when provided.
        let (idx0, sem0) = vk_ctx.acquire_and_clear();
        let idx0_u32 = idx0 as u32;
        let mut results0 = [vk::Result::SUCCESS];
        let info0 = vk::PresentInfoKHR::default()
            .wait_semaphores(std::slice::from_ref(&sem0))
            .swapchains(std::slice::from_ref(&vk_ctx.swapchain))
            .image_indices(std::slice::from_ref(&idx0_u32))
            .results(&mut results0);
        let res0 = unsafe { vk_ctx.swapchain_loader.queue_present(vk_ctx.queue, &info0) };
        assert_eq!(res0, Err(vk::Result::ERROR_OUT_OF_DATE_KHR));
        assert_eq!(results0[0], vk::Result::ERROR_OUT_OF_DATE_KHR);
        assert_eq!(frames.load(Ordering::Acquire), 0);

        // Host handles ERROR_OUT_OF_DATE_KHR by recreating the swapchain.
        vk_ctx.recreate_swapchain();

        // Next present attaches and renders the callback.
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx1, sem1).expect("hooked present 1");
        assert_eq!(frames.load(Ordering::Acquire), 1);
        assert_eq!(*last_viewport.lock().unwrap(), [320.0, 240.0]);

        let px = vk_ctx.read_pixel(idx1, 60, 60);
        assert!(
            px[0] > 200 && px[1] < 40 && px[2] > 200,
            "expected hooked magenta rect, got {px:?}"
        );

        // Resize recreates swapchain and updates viewport seamlessly.
        vk_ctx.resize(500, 360);
        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx2, sem2).expect("hooked present after resize");
        assert_eq!(frames.load(Ordering::Acquire), 2);
        assert_eq!(*last_viewport.lock().unwrap(), [500.0, 360.0]);

        // Stop cleans up GPU/ImGui resources and disables detours.
        crate::stop().expect("stop Vulkan hook");
        assert!(!crate::is_installed());
        assert_eq!(
            hooked_prologues(&targets),
            orig_prologues,
            "stop() must restore every detoured Vulkan entry point"
        );
        drop(targets);

        // Host keeps presenting cleanly without invoking callback.
        let (idx3, sem3) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx3, sem3).expect("post-stop present");
        assert_eq!(frames.load(Ordering::Acquire), 2);
    }

    fn hooked_prologues(targets: &VulkanTargets) -> [[u8; 16]; 4] {
        [
            targets.queue_present as usize,
            targets.create_swapchain as usize,
            targets.destroy_swapchain as usize,
            targets.destroy_device as usize,
        ]
        .map(|addr| unsafe { std::ptr::read_unaligned(addr as *const [u8; 16]) })
    }

    #[test]
    fn second_window_does_not_steal_overlay_until_bound_swapchain_is_replaced() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vk_dll = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryA(
                c"vulkan-1.dll".as_ptr().cast(),
            )
        };
        assert!(!vk_dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        crate::install(move |_ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
        })
        .expect("early install");

        let mut vk_ctx = TestVkContext::new(320, 240);
        let mut second = vk_ctx.add_window(200, 150);

        // First window binds the overlay.
        let (idx, sem) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx, sem).expect("present window 1");
        assert_eq!(frames.load(Ordering::Acquire), 1);

        // Second window's swapchain is a different, live swapchain: pass it through untouched.
        vk_ctx.swap_window(&mut second);
        let (idx, sem) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx, sem).expect("present window 2");
        assert_eq!(frames.load(Ordering::Acquire), 1, "window 2 must not take the overlay");
        vk_ctx.swap_window(&mut second);

        let (idx, sem) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx, sem).expect("present window 1 again");
        assert_eq!(frames.load(Ordering::Acquire), 2);

        // Recreating the bound swapchain (destroy + create) still moves the overlay along.
        vk_ctx.resize(400, 300);
        let (idx, sem) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx, sem).expect("present window 1 after resize");
        assert_eq!(frames.load(Ordering::Acquire), 3);

        crate::stop().expect("stop");
        vk_ctx.destroy_window(second);
    }

    #[test]
    fn callback_panic_is_contained_and_recovers() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);

        let should_panic = Arc::new(AtomicBool::new(true));
        let panic_flag = Arc::clone(&should_panic);
        let ok_frames = Arc::new(AtomicUsize::new(0));
        let ok_cb = Arc::clone(&ok_frames);

        crate::install(move |ctx| {
            if panic_flag.swap(false, Ordering::AcqRel) {
                panic!("simulated Vulkan callback panic");
            }
            ok_cb.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([10.0, 10.0], [90.0, 90.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("install");

        vk_ctx.recreate_swapchain();

        // Frame 1 panics inside callback -> contained, host present still succeeds.
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx1, sem1).expect("present after callback panic");
        assert_eq!(ok_frames.load(Ordering::Acquire), 0);

        // Frame 2 recovers and renders normally.
        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx2, sem2).expect("recovered present");
        assert_eq!(ok_frames.load(Ordering::Acquire), 1);

        crate::stop().expect("stop after panic test");
    }

    #[test]
    fn stop_from_other_thread_waits_for_render_thread_and_times_out_if_stalled() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        SHUTDOWN_GATE.set_test_timeout_ms(150);

        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let render_thread = std::thread::spawn(move || {
            let mut vk_ctx = TestVkContext::new(240, 180);
            crate::install(|_ctx| {}).expect("install");
            vk_ctx.recreate_swapchain();
            let (idx, sem) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx, sem).expect("initial present");
            tx.send(()).unwrap();
            // Stall without presenting while main thread calls stop().
            done_rx.recv().unwrap();
            // Clean up TLS session before vk_ctx drops.
            cleanup_current_thread_session(true);
        });

        rx.recv().unwrap();
        let res = crate::stop();
        assert!(matches!(res, Err(Error::ShutdownTimeout)), "got {res:?}");
        assert!(!crate::is_installed());

        done_tx.send(()).unwrap();
        render_thread.join().unwrap();
        SHUTDOWN_GATE.clear_test_timeout();
        crate::stop().expect("idle stop after render thread cleanup");
    }

    #[test]
    fn early_install_tracks_surface_device_aux_device_and_teardown() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vk_dll = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryA(
                c"vulkan-1.dll".as_ptr().cast(),
            )
        };
        assert!(!vk_dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);

        // Early install: hooks are active before surface/device/queue/swapchain creation.
        crate::install(move |ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [90.0, 90.0],
                Color::rgba8(0, 255, 255, 255),
            );
        })
        .expect("early install");

        let mut vk_ctx = TestVkContext::new(320, 240);

        // First present succeeds directly (no ERROR_OUT_OF_DATE_KHR recreation needed).
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx1, sem1).expect("early hooked present 1");
        assert_eq!(frames.load(Ordering::Acquire), 1);

        let px = vk_ctx.read_pixel(idx1, 50, 50);
        assert!(
            px[0] < 40 && px[1] > 200 && px[2] > 200,
            "expected cyan overlay rect on first present, got {px:?}"
        );

        // Surface HWND captured from vkCreateWin32SurfaceKHR is subclassed even on a hidden window.
        let cur_wndproc = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                vk_ctx.hwnd,
                windows_sys::Win32::UI::WindowsAndMessaging::GWLP_WNDPROC,
            )
        };
        let def_wndproc = windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW
            as *const () as usize as isize;
        assert_ne!(cur_wndproc, def_wndproc, "WndProc should be subclassed via surface hook");

        // Destroying an unrelated auxiliary VkDevice must not bump DEVICE_EPOCH or drop the live session.
        let epoch_before = DEVICE_EPOCH.load(Ordering::Acquire);
        let prio = [1.0f32];
        let q_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(vk_ctx.queue_family)
            .queue_priorities(&prio);
        let aux_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&q_info));
        let aux_device = unsafe {
            vk_ctx
                .instance
                .create_device(vk_ctx.physical_device, &aux_info, None)
        }
        .expect("create auxiliary VkDevice");
        unsafe { aux_device.destroy_device(None) };
        assert_eq!(
            DEVICE_EPOCH.load(Ordering::Acquire),
            epoch_before,
            "unrelated vkDestroyDevice must not invalidate active device epoch"
        );

        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx
            .present(idx2, sem2)
            .expect("present after aux device destroy");
        assert_eq!(frames.load(Ordering::Acquire), 2);

        // vkGetDeviceQueue2 (Vulkan 1.1+) must also populate queue family tracking.
        with_registry(|reg| {
            reg.queues.remove(&(vk_ctx.queue.as_raw() as usize));
        });
        let q_info2 = vk::DeviceQueueInfo2::default()
            .queue_family_index(vk_ctx.queue_family)
            .queue_index(0);
        let q2 = unsafe { vk_ctx.device.get_device_queue2(&q_info2) };
        let recorded = with_registry(|reg| reg.queues.get(&(q2.as_raw() as usize)).copied());
        assert_eq!(
            recorded.map(|q| (q.device, q.family_index)),
            Some((vk_ctx.device.handle(), vk_ctx.queue_family)),
            "vkGetDeviceQueue2 hook should record queue device and family index"
        );

        // A blit-only swapchain (TRANSFER_DST without COLOR_ATTACHMENT) receives COLOR_ATTACHMENT
        // transparently from vk_create_swapchain_detour and is tracked for overlay rendering.
        let caps = unsafe {
            vk_ctx
                .surface_loader
                .get_physical_device_surface_capabilities(vk_ctx.physical_device, vk_ctx.surface)
        }
        .expect("surface caps");
        if caps
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::TRANSFER_DST)
        {
            unsafe {
                let _ = vk_ctx.device.device_wait_idle();
                for view in vk_ctx.views.drain(..) {
                    vk_ctx.device.destroy_image_view(view, None);
                }
                vk_ctx.swapchain_loader.destroy_swapchain(vk_ctx.swapchain, None);
                vk_ctx.swapchain = vk::SwapchainKHR::null();
            }
            let blit_info = vk::SwapchainCreateInfoKHR::default()
                .surface(vk_ctx.surface)
                .min_image_count(caps.min_image_count.max(2))
                .image_format(vk_ctx.format)
                .image_color_space(vk::ColorSpaceKHR::SRGB_NONLINEAR)
                .image_extent(vk_ctx.extent)
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
                .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                .pre_transform(caps.current_transform)
                .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                .present_mode(vk::PresentModeKHR::FIFO)
                .clipped(true);
            let blit_sc = unsafe {
                vk_ctx
                    .swapchain_loader
                    .create_swapchain(&blit_info, None)
            }
            .expect("create TRANSFER_DST-only swapchain");
            let tracked = with_registry(|reg| reg.swapchains.contains_key(&blit_sc.as_raw()));
            assert!(
                tracked,
                "TRANSFER_DST-only swapchain should gain COLOR_ATTACHMENT and be tracked"
            );
            unsafe { vk_ctx.swapchain_loader.destroy_swapchain(blit_sc, None) };
        }

        // Dropping the host context while installed exercises vkDestroySwapchainKHR, vkDestroyDevice,
        // and vkDestroySurfaceKHR hooks and releases the live session cleanly.
        drop(vk_ctx);
        assert!(
            !has_live_session(),
            "vkDestroyDevice should clean up active presenter session"
        );

        crate::stop().expect("stop after early-load teardown");
        assert!(!crate::is_installed());
    }

    #[test]
    fn stop_from_other_thread_wakes_and_succeeds_while_presenting() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        let keep_running = Arc::new(AtomicBool::new(true));
        let keep_running_rt = Arc::clone(&keep_running);
        let (first_frame_tx, first_frame_rx) = std::sync::mpsc::channel();

        let render_thread = std::thread::spawn(move || {
            let mut vk_ctx = TestVkContext::new(240, 180);
            crate::install(move |ctx| {
                frames_cb.fetch_add(1, Ordering::AcqRel);
                ctx.canvas().rect_filled(
                    [10.0, 10.0],
                    [60.0, 60.0],
                    Color::rgba8(255, 128, 0, 255),
                );
            })
            .expect("install");
            vk_ctx.recreate_swapchain();

            let mut signaled = false;
            while keep_running_rt.load(Ordering::Acquire) {
                let (idx, sem) = vk_ctx.acquire_and_clear();
                vk_ctx.present(idx, sem).expect("active present");
                if !signaled {
                    signaled = true;
                    let _ = first_frame_tx.send(());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            // Verify host keeps presenting cleanly after stop().
            let (idx, sem) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx, sem).expect("post-stop present");
        });

        first_frame_rx.recv().unwrap();
        assert!(frames.load(Ordering::Acquire) >= 1);

        crate::stop().expect("cross-thread stop should wake render thread and return Ok");
        assert!(!crate::is_installed());
        assert!(!has_live_session());

        let count_after_stop = frames.load(Ordering::Acquire);
        keep_running.store(false, Ordering::Release);
        render_thread.join().unwrap();
        assert_eq!(
            frames.load(Ordering::Acquire),
            count_after_stop,
            "callback must not run after stop()"
        );
    }

    #[test]
    fn reinstall_after_shutdown_timeout_and_device_destroy_recovers_without_crash() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        SHUTDOWN_GATE.set_test_timeout_ms(150);

        let (stalled_tx, stalled_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();

        let render_thread = std::thread::spawn(move || {
            let mut vk_ctx1 = TestVkContext::new(240, 180);
            crate::install(|_ctx| {}).expect("gen 1 install");
            vk_ctx1.recreate_swapchain();
            let (idx, sem) = vk_ctx1.acquire_and_clear();
            vk_ctx1.present(idx, sem).expect("gen 1 present");

            // Stall so main thread hits ShutdownTimeout and disables hooks while RENDER_STATE holds D1.
            stalled_tx.send(()).unwrap();
            resume_rx.recv().unwrap();

            // Destroy D1 while hooks are disabled (DEVICE_EPOCH does not advance), then create D2.
            drop(vk_ctx1);
            let mut vk_ctx2 = TestVkContext::new(240, 180);

            let gen2_frames = Arc::new(AtomicUsize::new(0));
            let gen2_cb = Arc::clone(&gen2_frames);
            crate::install(move |ctx| {
                gen2_cb.fetch_add(1, Ordering::AcqRel);
                ctx.canvas().rect_filled(
                    [10.0, 10.0],
                    [90.0, 90.0],
                    Color::rgba8(255, 255, 0, 255),
                );
            })
            .expect("gen 2 install");
            vk_ctx2.recreate_swapchain();

            // Must drop stale gen-1 RenderState without touching freed D1, then render on D2.
            let (idx2, sem2) = vk_ctx2.acquire_and_clear();
            vk_ctx2.present(idx2, sem2).expect("gen 2 present");
            assert_eq!(gen2_frames.load(Ordering::Acquire), 1);
            let px = vk_ctx2.read_pixel(idx2, 50, 50);
            assert!(
                px[0] > 200 && px[1] > 200 && px[2] < 40,
                "expected yellow rect on gen 2 device, got {px:?}"
            );

            crate::stop().expect("gen 2 stop");
            assert!(!crate::is_installed());
            assert!(!has_live_session());
        });

        stalled_rx.recv().unwrap();
        let res = crate::stop();
        assert!(matches!(res, Err(Error::ShutdownTimeout)), "got {res:?}");
        SHUTDOWN_GATE.clear_test_timeout();

        resume_tx.send(()).unwrap();
        render_thread.join().unwrap();
    }

    #[test]
    fn srgb_swapchain_and_format_change_rebuilds_presenter() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        crate::install(move |ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [100.0, 100.0],
                Color::rgba8(255, 0, 255, 255),
            );
        })
        .expect("install");

        // Start on sRGB format (exercises `framebuffer_srgb: true` when supported by surface).
        vk_ctx.recreate_swapchain_with_format(vk::Format::B8G8R8A8_SRGB);
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx1, sem1).expect("sRGB present");
        assert_eq!(frames.load(Ordering::Acquire), 1);
        let px1 = vk_ctx.read_pixel(idx1, 50, 50);
        assert!(
            px1[0] > 200 && px1[1] < 40 && px1[2] > 200,
            "expected magenta rect on sRGB swapchain, got {px1:?}"
        );

        // Switch swapchain format to UNORM -> forces full presenter rebuild in on_queue_present.
        vk_ctx.recreate_swapchain_with_format(vk::Format::B8G8R8A8_UNORM);
        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx2, sem2).expect("UNORM present after format switch");
        assert_eq!(frames.load(Ordering::Acquire), 2);
        let px2 = vk_ctx.read_pixel(idx2, 50, 50);
        assert!(
            px2[0] > 200 && px2[1] < 40 && px2[2] > 200,
            "expected magenta rect after format switch, got {px2:?}"
        );

        crate::stop().expect("stop");
    }

    #[test]
    fn cross_thread_destroy_swapchain_clears_views_before_host_destroy() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);

        struct SendDestroy {
            device: ash::Device,
            swapchain_loader: ash::khr::swapchain::Device,
            swapchain: vk::SwapchainKHR,
        }
        unsafe impl Send for SendDestroy {}

        let (destroy_tx, destroy_rx) = std::sync::mpsc::channel();
        let (recreated_tx, recreated_rx) = std::sync::mpsc::channel();

        let render_thread = std::thread::spawn(move || {
            let mut vk_ctx = TestVkContext::new(320, 240);
            crate::install(move |ctx| {
                frames_cb.fetch_add(1, Ordering::AcqRel);
                ctx.canvas().rect_filled(
                    [10.0, 10.0],
                    [100.0, 100.0],
                    Color::rgba8(0, 255, 0, 255),
                );
            })
            .expect("install");
            vk_ctx.recreate_swapchain();

            let (idx1, sem1) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx1, sem1).expect("render thread present 1");
            unsafe { vk_ctx.device.device_wait_idle().unwrap() };
            for view in vk_ctx.views.drain(..) {
                unsafe { vk_ctx.device.destroy_image_view(view, None) };
            }
            let old_sc = std::mem::replace(&mut vk_ctx.swapchain, vk::SwapchainKHR::null());
            destroy_tx
                .send(SendDestroy {
                    device: vk_ctx.device.clone(),
                    swapchain_loader: vk_ctx.swapchain_loader.clone(),
                    swapchain: old_sc,
                })
                .unwrap();

            // Wait until the main thread destroys the old swapchain via vkDestroySwapchainKHR.
            recreated_rx.recv().unwrap();

            vk_ctx.recreate_swapchain();
            let (idx2, sem2) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx2, sem2).expect("render thread present 2");
            let px = vk_ctx.read_pixel(idx2, 50, 50);
            assert!(
                px[0] < 40 && px[1] > 200 && px[2] < 40,
                "expected green rect after cross-thread swapchain destroy, got {px:?}"
            );
            crate::stop().expect("stop on render thread");
        });

        let to_destroy = destroy_rx.recv().unwrap();
        let shared = with_registry(|reg| reg.active_swapchain_res.as_ref().and_then(Weak::upgrade))
            .expect("active shared swapchain resources");
        assert!(lock_unpoison(&shared).has_live_views());

        // Destroy the old swapchain from the main thread (NOT the render thread).
        unsafe {
            to_destroy.device.device_wait_idle().unwrap();
            to_destroy
                .swapchain_loader
                .destroy_swapchain(to_destroy.swapchain, None);
        }
        assert!(
            !lock_unpoison(&shared).has_live_views(),
            "cross-thread vkDestroySwapchainKHR must destroy overlay VkImageViews before returning"
        );

        recreated_tx.send(()).unwrap();
        render_thread.join().unwrap();
        assert_eq!(frames.load(Ordering::Acquire), 2);
    }

    #[test]
    fn lease_conflict_recovers_after_shared_retry_epoch_bump() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        crate::install(move |ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [80.0, 80.0],
                Color::rgba8(0, 128, 255, 255),
            );
        })
        .expect("install");
        vk_ctx.recreate_swapchain();

        // Simulate another backend/thread holding dear-imgui-rs's single-context lease.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let ctx = dear_imgui_rs::Context::try_create().expect("hold ImGui lease");
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(ctx);
            crate::backend::IMGUI_RETRY_EPOCH.fetch_add(1, Ordering::Release);
        });
        held_rx.recv().unwrap();

        // First present hits lease conflict and caches FailedInit::LeaseConflict.
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx1, sem1).expect("present during lease conflict");
        assert_eq!(frames.load(Ordering::Acquire), 0);

        // Release lease and bump shared IMGUI_RETRY_EPOCH -> next present must recover and render.
        release_tx.send(()).unwrap();
        holder.join().unwrap();

        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx.present(idx2, sem2).expect("present after lease release");
        assert_eq!(frames.load(Ordering::Acquire), 1);

        crate::stop().expect("stop");
    }

    #[test]
    fn non_graphics_present_queue_is_rejected_without_crashing() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut vk_ctx = TestVkContext::new(320, 240);

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        crate::install(move |_ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
        })
        .expect("install");
        vk_ctx.recreate_swapchain();

        // Pick a real non-graphics queue family on this GPU (e.g. transfer/compute), or an
        // out-of-range index if every exposed family supports GRAPHICS.
        let qfs = unsafe {
            vk_ctx
                .instance
                .get_physical_device_queue_family_properties(vk_ctx.physical_device)
        };
        let non_gfx_family = qfs
            .iter()
            .position(|qf| !qf.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map_or(qfs.len() as u32, |i| i as u32);

        with_registry(|reg| {
            reg.queues.insert(
                vk_ctx.queue.as_raw() as usize,
                QueueInfo {
                    device: vk_ctx.device.handle(),
                    family_index: non_gfx_family,
                },
            );
        });

        let swap_info = with_registry(|reg| {
            reg.swapchains
                .get(&vk_ctx.swapchain.as_raw())
                .cloned()
                .expect("tracked swapchain")
        });
        let err = build_vulkan_init(vk_ctx.swapchain, &swap_info, vk_ctx.queue)
            .err()
            .expect("non-graphics present queue must be rejected");
        assert!(
            err.contains("does not support graphics"),
            "unexpected error: {err}"
        );

        // Presenting on that queue passes through cleanly without invoking callback or crashing.
        let (idx, sem) = vk_ctx.acquire_and_clear();
        vk_ctx
            .present(idx, sem)
            .expect("passthrough present on non-graphics queue");
        assert_eq!(frames.load(Ordering::Acquire), 0);

        crate::stop().expect("stop");
    }

    #[test]
    fn cross_thread_destroy_device_recovers_and_ignores_recycled_handle() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        struct SendCtx(TestVkContext);
        unsafe impl Send for SendCtx {}

        let (destroy1_tx, destroy1_rx) = std::sync::mpsc::channel::<SendCtx>();
        let (destroyed1_tx, destroyed1_rx) = std::sync::mpsc::channel::<()>();
        let (destroy2_tx, destroy2_rx) = std::sync::mpsc::channel::<SendCtx>();
        let (destroyed2_tx, destroyed2_rx) = std::sync::mpsc::channel::<()>();

        let render_thread = std::thread::spawn(move || {
            let vk_ctx1 = TestVkContext::new(240, 180);
            let old_device1 = vk_ctx1.device.handle();
            crate::install(|ctx| {
                ctx.canvas().rect_filled(
                    [10.0, 10.0],
                    [90.0, 90.0],
                    Color::rgba8(0, 255, 128, 255),
                );
            })
            .expect("install");

            let mut vk_ctx1 = vk_ctx1;
            vk_ctx1.recreate_swapchain();
            let (idx1, sem1) = vk_ctx1.acquire_and_clear();
            vk_ctx1.present(idx1, sem1).expect("present on D1");

            // Destroy D1 from the main thread while render thread still owns RenderState.
            destroy1_tx.send(SendCtx(vk_ctx1)).unwrap();
            destroyed1_rx.recv().unwrap();

            // Simulate a recycled VkDevice handle (same numeric handle as freed D1) being
            // destroyed on the render thread: live_epoch is None, so stale RenderState must drop
            // without touching freed D1 handles.
            cleanup_device_on_current_thread(old_device1, None);
            assert!(!has_live_session());

            // Create D2 and render on it.
            let vk_ctx2 = TestVkContext::new(240, 180);
            let (idx2, sem2) = vk_ctx2.acquire_and_clear();
            vk_ctx2.present(idx2, sem2).expect("present on D2");
            let px2 = vk_ctx2.read_pixel(idx2, 50, 50);
            assert!(px2[1] > 200, "expected green overlay on D2, got {px2:?}");

            // Destroy D2 from the main thread, then directly switch to D3 on the render thread
            // without calling cleanup_device_on_current_thread first.
            destroy2_tx.send(SendCtx(vk_ctx2)).unwrap();
            destroyed2_rx.recv().unwrap();

            let vk_ctx3 = TestVkContext::new(240, 180);
            let (idx3, sem3) = vk_ctx3.acquire_and_clear();
            vk_ctx3.present(idx3, sem3).expect("present on D3");
            let px3 = vk_ctx3.read_pixel(idx3, 50, 50);
            assert!(px3[1] > 200, "expected green overlay on D3, got {px3:?}");

            crate::stop().expect("stop on render thread");
        });

        let ctx1 = destroy1_rx.recv().unwrap();
        let epoch_before = DEVICE_EPOCH.load(Ordering::Acquire);
        drop(ctx1.0);
        assert_eq!(
            DEVICE_EPOCH.load(Ordering::Acquire),
            epoch_before + 1,
            "cross-thread vkDestroyDevice must advance DEVICE_EPOCH"
        );
        destroyed1_tx.send(()).unwrap();

        let ctx2 = destroy2_rx.recv().unwrap();
        let epoch_before2 = DEVICE_EPOCH.load(Ordering::Acquire);
        drop(ctx2.0);
        assert_eq!(DEVICE_EPOCH.load(Ordering::Acquire), epoch_before2 + 1);
        destroyed2_tx.send(()).unwrap();

        render_thread.join().unwrap();
        assert!(!crate::is_installed());
        assert!(!has_live_session());
    }

    #[test]
    fn mid_frame_stop_skips_overlay_submission_and_cleans_up() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let (in_cb_tx, in_cb_rx) = std::sync::mpsc::channel();
        let frame_count = Arc::new(AtomicUsize::new(0));
        let frame_count_cb = Arc::clone(&frame_count);

        let render_thread = std::thread::spawn(move || {
            let mut vk_ctx = TestVkContext::new(240, 180);
            crate::install(move |ctx| {
                let n = frame_count_cb.fetch_add(1, Ordering::AcqRel);
                ctx.canvas().rect_filled(
                    [10.0, 10.0],
                    [110.0, 110.0],
                    Color::rgba8(255, 0, 0, 255),
                );
                if n == 1 {
                    in_cb_tx.send(()).unwrap();
                    // Wait until main thread transitions lifecycle to Stopping inside stop().
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while state::lifecycle_state() != state::LifecycleState::Stopping
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            })
            .expect("install");
            vk_ctx.recreate_swapchain();

            // Frame 0 draws red overlay normally.
            let (idx0, sem0) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx0, sem0).expect("frame 0 present");
            let px0 = vk_ctx.read_pixel(idx0, 50, 50);
            assert!(px0[0] > 200, "frame 0 should draw red overlay, got {px0:?}");

            // Frame 1 observes Stopping mid-callback: presenter skips GPU submit & semaphore wait,
            // leaving clear background (~26,26,26) and cleaning up cleanly before stop() returns.
            let (idx1, sem1) = vk_ctx.acquire_and_clear();
            vk_ctx.present(idx1, sem1).expect("frame 1 present during stop");
            let px1 = vk_ctx.read_pixel(idx1, 50, 50);
            assert!(
                px1[0] < 60 && px1[1] < 60 && px1[2] < 60,
                "mid-frame stop must skip overlay submission, got {px1:?}"
            );
        });

        in_cb_rx.recv().unwrap();
        crate::stop().expect("mid-frame stop should succeed");
        render_thread.join().unwrap();
        assert!(!crate::is_installed());
        assert!(!has_live_session());
    }

    #[test]
    fn switching_between_two_live_devices_destroys_old_device_resources() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vk_dll = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryA(
                c"vulkan-1.dll".as_ptr().cast(),
            )
        };
        assert!(!vk_dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");

        crate::install(|ctx| {
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [90.0, 90.0],
                Color::rgba8(0, 255, 0, 255),
            );
        })
        .expect("install");

        let vk_ctx1 = TestVkContext::new(240, 180);
        let (idx1, sem1) = vk_ctx1.acquire_and_clear();
        vk_ctx1.present(idx1, sem1).expect("present on live D1");

        let d1_swap_res =
            with_registry(|reg| reg.active_swapchain_res.as_ref().and_then(Weak::upgrade))
                .expect("D1 shared swapchain resources");
        assert!(lock_unpoison(&d1_swap_res).has_live_views());

        // Present on a second live device D2 while D1 is still alive.
        let vk_ctx2 = TestVkContext::new(240, 180);
        let (idx2, sem2) = vk_ctx2.acquire_and_clear();
        vk_ctx2.present(idx2, sem2).expect("present on live D2");
        let px2 = vk_ctx2.read_pixel(idx2, 50, 50);
        assert!(px2[1] > 200, "expected green overlay on D2, got {px2:?}");

        assert!(
            !lock_unpoison(&d1_swap_res).has_live_views(),
            "switching to live D2 must destroy D1's presenter and swapchain views"
        );

        drop(vk_ctx1);
        drop(vk_ctx2);
        crate::stop().expect("stop");
        assert!(!crate::is_installed());
        assert!(!has_live_session());
    }

    #[test]
    fn device_without_dynamic_rendering_is_rejected_and_recycled_swapchain_recovers() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vk_dll = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryA(
                c"vulkan-1.dll".as_ptr().cast(),
            )
        };
        assert!(!vk_dll.is_null(), "LoadLibraryA(vulkan-1.dll) failed");

        // Verify p_next feature detection directly for all three forms.
        let bare = vk::DeviceCreateInfo::default();
        assert!(!has_dynamic_rendering_feature(&bare));
        let mut f13_off = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(false);
        let with_f13_off = vk::DeviceCreateInfo::default().push_next(&mut f13_off);
        assert!(!has_dynamic_rendering_feature(&with_f13_off));
        let mut f13_on = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        let with_f13_on = vk::DeviceCreateInfo::default().push_next(&mut f13_on);
        assert!(has_dynamic_rendering_feature(&with_f13_on));
        let mut dr_on =
            vk::PhysicalDeviceDynamicRenderingFeatures::default().dynamic_rendering(true);
        let with_dr_on = vk::DeviceCreateInfo::default().push_next(&mut dr_on);
        assert!(has_dynamic_rendering_feature(&with_dr_on));

        let frames = Arc::new(AtomicUsize::new(0));
        let frames_cb = Arc::clone(&frames);
        crate::install(move |ctx| {
            frames_cb.fetch_add(1, Ordering::AcqRel);
            ctx.canvas().rect_filled(
                [10.0, 10.0],
                [80.0, 80.0],
                Color::rgba8(0, 255, 0, 255),
            );
        })
        .expect("early install");

        let vk_ctx = TestVkContext::new(240, 180);

        // 1. An early-hooked Vulkan 1.3 device created without dynamicRendering must be recorded
        //    with `dynamic_rendering_enabled = false` and rejected by `build_vulkan_init`.
        let prio = [1.0f32];
        let q_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(vk_ctx.queue_family)
            .queue_priorities(&prio);
        let no_dr_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&q_info));
        let no_dr_device = unsafe {
            vk_ctx
                .instance
                .create_device(vk_ctx.physical_device, &no_dr_info, None)
        }
        .expect("create VkDevice without dynamicRendering");
        let no_dr_queue = unsafe { no_dr_device.get_device_queue(vk_ctx.queue_family, 0) };
        let recorded = with_registry(|reg| {
            reg.devices
                .get(&(no_dr_device.handle().as_raw() as usize))
                .cloned()
        })
        .expect("vkCreateDevice hook should track device");
        assert!(!recorded.dynamic_rendering_enabled);

        let fake_swap = SwapchainInfo {
            id: NEXT_SWAPCHAIN_ID.fetch_add(1, Ordering::Relaxed),
            device: no_dr_device.handle(),
            old_swapchain: vk::SwapchainKHR::null(),
            hwnd: None,
            last_hwnd_probe: None,
            format: vk_ctx.format,
            extent: vk_ctx.extent,
            images: Arc::from(vk_ctx.images.as_slice()),
        };
        let err = build_vulkan_init(vk::SwapchainKHR::null(), &fake_swap, no_dr_queue)
            .err()
            .expect("device without dynamicRendering must be rejected");
        assert!(err.contains("dynamicRendering"), "unexpected error: {err}");
        unsafe { no_dr_device.destroy_device(None) };

        // 2. Simulate a PresenterError cached on swapchain `id1`, followed by a cross-thread
        //    swapchain recreate that reuses the exact same raw handle with a new `swap_info.id`.
        with_registry(|reg| {
            let dev_info = reg
                .devices
                .get_mut(&(vk_ctx.device.handle().as_raw() as usize))
                .expect("tracked TestVkContext device");
            assert!(dev_info.dynamic_rendering_enabled);
            dev_info.dynamic_rendering_enabled = false;
        });
        let (idx1, sem1) = vk_ctx.acquire_and_clear();
        vk_ctx
            .present(idx1, sem1)
            .expect("present passes through when dynamicRendering is disabled");
        assert_eq!(frames.load(Ordering::Acquire), 0);

        // Re-enable dynamicRendering and bump only `swap_info.id` (same raw handle, without
        // clearing render-thread FAILED_INIT as if vkDestroySwapchainKHR ran on another thread).
        with_registry(|reg| {
            reg.devices
                .get_mut(&(vk_ctx.device.handle().as_raw() as usize))
                .unwrap()
                .dynamic_rendering_enabled = true;
            reg.swapchains
                .get_mut(&vk_ctx.swapchain.as_raw())
                .unwrap()
                .id = NEXT_SWAPCHAIN_ID.fetch_add(1, Ordering::Relaxed);
        });
        let (idx2, sem2) = vk_ctx.acquire_and_clear();
        vk_ctx
            .present(idx2, sem2)
            .expect("present recovers on new swapchain id with recycled handle");
        assert_eq!(frames.load(Ordering::Acquire), 1);

        drop(vk_ctx);
        crate::stop().expect("stop");
        assert!(!crate::is_installed());
        assert!(!has_live_session());
    }
}
