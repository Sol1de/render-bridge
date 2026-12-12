use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use detour::{Threads, Transaction, TypedDetour};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{HDC, WindowFromDC};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows_sys::core::BOOL;

use super::OpenGlPresenter;
use crate::backend::{
    FrameSession, IMGUI_RETRY_EPOCH as RETRY_EPOCH, InFlightGuard, ShutdownGate, ShutdownGuard,
    drain_in_flight, lock_unpoison,
};
use crate::{Error, state};

type WglSwapBuffersFn = unsafe extern "system" fn(HDC) -> BOOL;
type WglGetCurrentContextFn = unsafe extern "system" fn() -> *mut c_void;
type WglGetCurrentDcFn = unsafe extern "system" fn() -> HDC;
type WglDeleteContextFn = unsafe extern "system" fn(*mut c_void) -> BOOL;

struct WglSymbols {
    swap_buffers: WglSwapBuffersFn,
    get_current_context: WglGetCurrentContextFn,
    get_current_dc: WglGetCurrentDcFn,
    delete_context: WglDeleteContextFn,
}

struct HookEntry {
    swap_detour: TypedDetour<WglSwapBuffersFn>,
    delete_detour: TypedDetour<WglDeleteContextFn>,
}

static ACTIVE_HOOK: Mutex<Option<HookEntry>> = Mutex::new(None);
static SHUTDOWN_GATE: ShutdownGate = ShutdownGate::new();
static ORIGINAL_SWAP_BUFFERS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_DELETE_CONTEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static WGL_GET_CURRENT_CONTEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static WGL_GET_CURRENT_DC: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static TRACKED_HGLRC: AtomicUsize = AtomicUsize::new(0);
// Bumped only when the live tracked HGLRC is deleted (before releasing ImGui's lease) to detect handle reuse.
static CONTEXT_EPOCH: AtomicU64 = AtomicU64::new(0);
// Bumped on every successful wglDeleteContext so FailedInit::ContextError retries if a failed handle is recycled.
static DELETE_EPOCH: AtomicU64 = AtomicU64::new(0);
static HOOK_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static NEXT_INIT_ID: AtomicU64 = AtomicU64::new(1);
#[cfg(test)]
static FORCE_INIT_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static ON_PRESENTER_INIT: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);

struct RenderState {
    #[cfg(test)]
    init_id: u64,
    generation: u64,
    ctx_epoch: u64,
    hglrc: usize,
    pending_input: crate::input::PendingInput,
    // Drop `session` before `_live_guard` so stop() wakes only after GL/ImGui teardown finishes.
    session: FrameSession<OpenGlPresenter>,
    _live_guard: ShutdownGuard,
}

struct TlsSlot(RefCell<Option<Box<RenderState>>>);

impl Drop for TlsSlot {
    fn drop(&mut self) {
        let state = self.0.get_mut().take();
        let had_session = if let Some(rs) = &state {
            clear_tracked_hglrc(rs.hglrc);
            true
        } else {
            false
        };
        // Never allow a panic during thread-exit TLS teardown to abort the host process.
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(state))) {
            std::mem::forget(payload);
        }
        if had_session {
            // Notify waiting threads only after drop(state) releases dear-imgui-rs's thread lease.
            RETRY_EPOCH.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy)]
enum FailedInit {
    LeaseConflict {
        generation: u64,
        retry_epoch: u64,
        hglrc: usize,
    },
    ContextError {
        generation: u64,
        delete_epoch: u64,
        hglrc: usize,
    },
}

impl FailedInit {
    fn hglrc(self) -> usize {
        match self {
            Self::LeaseConflict { hglrc, .. } | Self::ContextError { hglrc, .. } => hglrc,
        }
    }
}

thread_local! {
    // Copy-only cache of the last failed init so a failed first frame never touches
    // RENDER_STATE before dear-imgui-rs registers its own TLS.
    static FAILED_INIT: Cell<Option<FailedInit>> = const { Cell::new(None) };
    // Set only after FrameSession::new succeeds so dear-imgui-rs's FontAtlasStates TLS registers
    // first and outlives RENDER_STATE during LIFO thread-exit teardown.
    static RENDER_STATE_INIT: Cell<bool> = const { Cell::new(false) };
    static RENDER_STATE: TlsSlot = const { TlsSlot(RefCell::new(None)) };
}

fn build_hook_entry(symbols: &WglSymbols) -> Result<HookEntry, Error> {
    let swap_detour = unsafe {
        TypedDetour::<WglSwapBuffersFn>::new(
            symbols.swap_buffers,
            wgl_swap_buffers_detour as WglSwapBuffersFn,
        )
    }
    .map_err(|e| Error::HookInstallFailed(e.to_string()))?;
    let delete_detour = unsafe {
        TypedDetour::<WglDeleteContextFn>::new(
            symbols.delete_context,
            wgl_delete_context_detour as WglDeleteContextFn,
        )
    }
    .map_err(|e| Error::HookInstallFailed(e.to_string()))?;

    let swap_trampoline = unsafe { swap_detour.trampoline() } as usize as *mut c_void;
    let delete_trampoline = unsafe { delete_detour.trampoline() } as usize as *mut c_void;
    ORIGINAL_SWAP_BUFFERS.store(swap_trampoline, Ordering::Release);
    ORIGINAL_DELETE_CONTEXT.store(delete_trampoline, Ordering::Release);
    Ok(HookEntry {
        swap_detour,
        delete_detour,
    })
}

fn clear_hook_entry(slot: &mut Option<HookEntry>) {
    // SeqCst prevents StoreLoad reordering with drain_in_flight() so no late caller reads a freed stub.
    ORIGINAL_SWAP_BUFFERS.store(std::ptr::null_mut(), Ordering::SeqCst);
    ORIGINAL_DELETE_CONTEXT.store(std::ptr::null_mut(), Ordering::SeqCst);
    drain_in_flight(&HOOK_IN_FLIGHT);
    *slot = None;
    WGL_GET_CURRENT_CONTEXT.store(std::ptr::null_mut(), Ordering::Release);
    WGL_GET_CURRENT_DC.store(std::ptr::null_mut(), Ordering::Release);
}

fn install_hook_entry(slot: &mut Option<HookEntry>, symbols: &WglSymbols) -> Result<(), Error> {
    clear_hook_entry(slot);
    *slot = Some(build_hook_entry(symbols)?);

    WGL_GET_CURRENT_CONTEXT.store(
        symbols.get_current_context as usize as *mut c_void,
        Ordering::Release,
    );
    WGL_GET_CURRENT_DC.store(
        symbols.get_current_dc as usize as *mut c_void,
        Ordering::Release,
    );

    let entry = slot.as_ref().expect("hook entry initialized");
    let mut tx = Transaction::new();
    tx.enable(&entry.swap_detour).enable(&entry.delete_detour);
    if let Err(err) = unsafe { tx.commit(Threads::All) } {
        clear_hook_entry(slot);
        return Err(Error::HookInstallFailed(err.to_string()));
    }

    Ok(())
}

pub(crate) fn install() -> Result<(), Error> {
    let symbols = resolve_wgl_symbols()?;
    let mut slot = lock_unpoison(&ACTIVE_HOOK);
    install_hook_entry(&mut slot, &symbols)
}

fn has_live_session() -> bool {
    SHUTDOWN_GATE.has_live_session()
}

pub(crate) fn cleanup_idle_session() -> bool {
    cleanup_current_thread_session(false);
    has_live_session()
}

pub(crate) fn stop() -> Result<(), Error> {
    // If stop() is called on the render thread itself, free its GL/ImGui session now
    // rather than waiting on SHUTDOWN_GATE for our own thread.
    cleanup_current_thread_session(true);

    SHUTDOWN_GATE.wait();

    let mut slot = lock_unpoison(&ACTIVE_HOOK);

    if let Some(entry) = slot.as_ref() {
        let mut tx = Transaction::new();
        tx.disable(&entry.swap_detour).disable(&entry.delete_detour);
        if let Err(err) = unsafe { tx.commit(Threads::All) } {
            return Err(Error::HookRemoveFailed(err.to_string()));
        }

        drain_in_flight(&HOOK_IN_FLIGHT);
        // shortcut: wait 50ms (>1 Windows scheduler quantum even under timeBeginPeriod(1))
        // for any thread resumed in detour's relay/prologue window before HOOK_IN_FLIGHT++
        // to enter and finish while trampolines are still valid; user-mode inline unhooking
        // cannot rule out an OS preemption longer than 50ms without inspecting every thread's PC.
        std::thread::sleep(Duration::from_millis(50));
        clear_hook_entry(&mut slot);
    }

    if has_live_session() {
        log::warn!(
            "timed out waiting for render thread to release OpenGL/ImGui resources; hooks disabled"
        );
        return Err(Error::ShutdownTimeout);
    }

    Ok(())
}

fn resolve_wgl_symbols() -> Result<WglSymbols, Error> {
    let opengl32 = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
    if opengl32.is_null() {
        return Err(Error::UnsupportedBackend);
    }

    let swap_sym = unsafe { GetProcAddress(opengl32, c"wglSwapBuffers".as_ptr().cast()) }
        .ok_or(Error::UnsupportedBackend)?;
    let ctx_sym = unsafe { GetProcAddress(opengl32, c"wglGetCurrentContext".as_ptr().cast()) }
        .ok_or(Error::UnsupportedBackend)?;
    let dc_sym = unsafe { GetProcAddress(opengl32, c"wglGetCurrentDC".as_ptr().cast()) }
        .ok_or(Error::UnsupportedBackend)?;
    let delete_sym = unsafe { GetProcAddress(opengl32, c"wglDeleteContext".as_ptr().cast()) }
        .ok_or(Error::UnsupportedBackend)?;

    let swap_buffers: WglSwapBuffersFn = unsafe { std::mem::transmute(swap_sym) };
    let get_current_context: WglGetCurrentContextFn = unsafe { std::mem::transmute(ctx_sym) };
    let get_current_dc: WglGetCurrentDcFn = unsafe { std::mem::transmute(dc_sym) };
    let delete_context: WglDeleteContextFn = unsafe { std::mem::transmute(delete_sym) };
    Ok(WglSymbols {
        swap_buffers,
        get_current_context,
        get_current_dc,
        delete_context,
    })
}

fn current_hglrc() -> usize {
    let ptr = WGL_GET_CURRENT_CONTEXT.load(Ordering::Acquire);
    if ptr.is_null() {
        return 0;
    }
    let get_current_context: WglGetCurrentContextFn = unsafe { std::mem::transmute(ptr) };
    unsafe { get_current_context() as usize }
}

fn current_hdc() -> HDC {
    let ptr = WGL_GET_CURRENT_DC.load(Ordering::Acquire);
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    let get_current_dc: WglGetCurrentDcFn = unsafe { std::mem::transmute(ptr) };
    unsafe { get_current_dc() }
}

fn client_viewport(hwnd: HWND) -> Option<[f32; 2]> {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some([width as f32, height as f32])
}

fn clear_tracked_hglrc(hglrc: usize) {
    let _ = TRACKED_HGLRC.compare_exchange(hglrc, 0, Ordering::AcqRel, Ordering::Acquire);
}

fn cleanup_current_thread_session(allow_gl_destroy: bool) {
    let _ = FAILED_INIT.try_with(|f| f.set(None));
    if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(false) {
        return;
    }
    let _ = RENDER_STATE.try_with(|cell| {
        if let Ok(mut slot) = cell.0.try_borrow_mut()
            && let Some(mut rs) = slot.take()
        {
            clear_tracked_hglrc(rs.hglrc);
            if allow_gl_destroy {
                let generation = state::session_generation();
                let ctx_epoch = CONTEXT_EPOCH.load(Ordering::Acquire);
                let hglrc = current_hglrc();
                if hglrc != 0
                    && rs.hglrc == hglrc
                    && rs.ctx_epoch == ctx_epoch
                    && rs.generation == generation
                {
                    rs.session.destroy();
                }
            }
        }
    });
}

fn resolve_active_frame(hdc: HDC) -> Option<(usize, HWND, [f32; 2])> {
    let hglrc = current_hglrc();
    if hglrc == 0 {
        return None;
    }

    let hwnd = unsafe { WindowFromDC(hdc) };
    if hwnd.is_null() {
        return None;
    }

    let current_dc = current_hdc();
    if current_dc.is_null() || (current_dc != hdc && unsafe { WindowFromDC(current_dc) } != hwnd) {
        return None;
    }

    let viewport = client_viewport(hwnd)?;
    Some((hglrc, hwnd, viewport))
}

fn should_skip_failed_init(
    generation: u64,
    delete_epoch: u64,
    retry_epoch: u64,
    hglrc: usize,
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
                    hglrc: fc,
                } => (fg, fr, fc) == (generation, retry_epoch, hglrc),
                FailedInit::ContextError {
                    generation: fg,
                    delete_epoch: fd,
                    hglrc: fc,
                } => (fg, fd, fc) == (generation, delete_epoch, hglrc),
            };
            if matches {
                return true;
            }
            f.set(None);
            false
        })
        .unwrap_or(true)
}

fn on_swap_buffers(hdc: HDC) {
    if state::lifecycle_state() != state::LifecycleState::Active {
        return;
    }

    let Some((hglrc, hwnd, viewport)) = resolve_active_frame(hdc) else {
        return;
    };

    let generation = state::session_generation();
    let ctx_epoch = CONTEXT_EPOCH.load(Ordering::Acquire);
    let delete_epoch = DELETE_EPOCH.load(Ordering::Acquire);
    let retry_epoch = RETRY_EPOCH.load(Ordering::Acquire);

    if should_skip_failed_init(generation, delete_epoch, retry_epoch, hglrc) {
        return;
    }

    // On first initialization on this thread, build FrameSession *before* touching RENDER_STATE
    // so dear-imgui-rs's TLS registers first and outlives RENDER_STATE during LIFO thread exit.
    let mut initial = if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(true) {
        let Some(rs) = init_render_state(generation, retry_epoch, hglrc, false) else {
            return;
        };
        let _ = RENDER_STATE_INIT.try_with(|f| f.set(true));
        Some(rs)
    } else {
        None
    };

    let _ = RENDER_STATE.try_with(|cell| {
        let Ok(mut slot) = cell.0.try_borrow_mut() else {
            return;
        };

        let mut released_session = false;
        if let Some(rs) = initial.take() {
            *slot = Some(rs);
        } else if let Some(existing) = slot.as_ref()
            && (existing.hglrc != hglrc
                || existing.ctx_epoch != ctx_epoch
                || existing.generation != generation)
        {
            // Context changed, a context was deleted (handles may be reused), or a prior
            // stop() unhooked before this thread cleaned up: drop without GL calls.
            clear_tracked_hglrc(existing.hglrc);
            *slot = None;
            released_session = true;
        }

        if slot.is_none() {
            *slot = init_render_state(generation, retry_epoch, hglrc, released_session);
        }

        let Some(render_state) = slot.as_deref_mut() else {
            return;
        };

        crate::input::attach_window(hwnd);
        crate::input::take_pending(&mut render_state.pending_input);

        let result = state::with_callback(|callback| {
            render_state.session.render_frame_with_input(
                viewport,
                &render_state.pending_input.key_events,
                &render_state.pending_input.imgui_events,
                |ctx| callback(ctx),
            )
        });
        match result {
            Some(Ok(outcome)) => crate::input::update_frame_state(outcome),
            Some(Err(err)) => log::error!("OpenGL frame render failed: {err}"),
            None => {}
        }
    });
}

fn init_render_state(
    generation: u64,
    retry_epoch: u64,
    hglrc: usize,
    released_session: bool,
) -> Option<Box<RenderState>> {
    let mut acquired_lease = false;
    let init_res = FrameSession::new(|imgui| {
        acquired_lease = true;
        #[cfg(test)]
        if let Some(hook) = ON_PRESENTER_INIT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            hook();
        }
        #[cfg(test)]
        if FORCE_INIT_FAILURE.load(Ordering::Acquire) {
            return Err("forced init failure".to_string());
        }
        OpenGlPresenter::new(imgui)
    });

    match init_res {
        Ok(mut session) => {
            let live_guard = SHUTDOWN_GATE.acquire();
            // Ordered with SHUTDOWN_GATE.wait():
            // if stop() began before we registered, tear down immediately on this GL context.
            if state::lifecycle_state() != state::LifecycleState::Active {
                session.destroy();
                drop(session);
                drop(live_guard);
                return None;
            }
            TRACKED_HGLRC.store(hglrc, Ordering::Release);
            // Capture CONTEXT_EPOCH after FrameSession::new acquires ImGui's thread lease so any
            // bump from a prior owner's wglDeleteContext is already visible.
            let ctx_epoch = CONTEXT_EPOCH.load(Ordering::Acquire);
            Some(Box::new(RenderState {
                #[cfg(test)]
                init_id: NEXT_INIT_ID.fetch_add(1, Ordering::Relaxed),
                generation,
                ctx_epoch,
                hglrc,
                pending_input: crate::input::PendingInput::default(),
                session,
                _live_guard: live_guard,
            }))
        }
        Err(err) => {
            log::error!("failed to initialize OpenGL presenter: {err}");
            let failed = if acquired_lease {
                let delete_epoch = DELETE_EPOCH.load(Ordering::Acquire);
                // Wake LeaseConflict waiters now that dear-imgui-rs's thread lease is free;
                // ContextError ignores RETRY_EPOCH so two failing contexts never ping-pong.
                RETRY_EPOCH.fetch_add(1, Ordering::AcqRel);
                FailedInit::ContextError {
                    generation,
                    delete_epoch,
                    hglrc,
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
                    hglrc,
                }
            };
            let _ = FAILED_INIT.try_with(|f| f.set(Some(failed)));
            None
        }
    }
}

fn drop_deleted_context_session(deleted_hglrc: usize) -> bool {
    let _ = FAILED_INIT.try_with(|f| {
        if let Some(failed) = f.get()
            && failed.hglrc() == deleted_hglrc
        {
            f.set(None);
        }
    });
    if !RENDER_STATE_INIT.try_with(Cell::get).unwrap_or(false) {
        return false;
    }
    let mut dropped = false;
    let _ = RENDER_STATE.try_with(|cell| {
        let Ok(mut slot) = cell.0.try_borrow_mut() else {
            return;
        };
        if slot.as_ref().is_some_and(|rs| rs.hglrc == deleted_hglrc) {
            *slot = None;
            dropped = true;
        }
    });
    dropped
}

unsafe extern "system" fn wgl_delete_context_detour(hglrc: *mut c_void) -> BOOL {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let original_ptr = ORIGINAL_DELETE_CONTEXT.load(Ordering::SeqCst);
    if original_ptr.is_null() {
        return 0;
    }

    let deleted = hglrc as usize;
    // Claim TRACKED_HGLRC before original() frees the handle so a concurrent thread recycling
    // the same handle value cannot have its live TRACKED_HGLRC clobbered after original().
    let was_tracked = deleted != 0
        && TRACKED_HGLRC
            .compare_exchange(deleted, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();

    let original: WglDeleteContextFn = unsafe { std::mem::transmute(original_ptr) };
    let res = unsafe { original(hglrc) };
    if res != 0 && deleted != 0 {
        DELETE_EPOCH.fetch_add(1, Ordering::Release);
        if was_tracked {
            // Bump before releasing ImGui's lease so no new RenderState captures a stale CONTEXT_EPOCH.
            CONTEXT_EPOCH.fetch_add(1, Ordering::Release);
        }
        let mut dropped_session = false;
        state::catch_ffi_panic("wglDeleteContext hook", || {
            dropped_session = drop_deleted_context_session(deleted);
        });
        if was_tracked || dropped_session {
            RETRY_EPOCH.fetch_add(1, Ordering::Release);
        }
    } else if was_tracked {
        let _ = TRACKED_HGLRC.compare_exchange(0, deleted, Ordering::AcqRel, Ordering::Acquire);
    }
    res
}

unsafe extern "system" fn wgl_swap_buffers_detour(hdc: HDC) -> BOOL {
    let _in_flight = InFlightGuard::enter(&HOOK_IN_FLIGHT);
    let original_ptr = ORIGINAL_SWAP_BUFFERS.load(Ordering::SeqCst);

    state::catch_ffi_panic("wglSwapBuffers hook", || {
        on_swap_buffers(hdc);
    });
    if state::lifecycle_state() == state::LifecycleState::Stopping {
        state::catch_ffi_panic("wglSwapBuffers shutdown cleanup", || {
            cleanup_current_thread_session(true);
        });
    }

    if original_ptr.is_null() {
        return 0;
    }

    let original: WglSwapBuffersFn = unsafe { std::mem::transmute(original_ptr) };
    unsafe { original(hdc) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use dear_imgui_glow::GlVersion;
    use glow::HasContext;
    use windows_sys::Win32::Graphics::OpenGL::{
        SwapBuffers, wglCreateContext, wglDeleteContext, wglMakeCurrent,
    };

    use crate::Color;
    use crate::backend::opengl::gl_state::GlCapabilities;
    use crate::backend::opengl::load_gl_context;
    use crate::backend::opengl::tests::{
        TestGlContext, clear_default_framebuffer, has_non_background_pixels, read_screen_pixel,
        snapshot_gl,
    };

    type SpyHookFn = Box<dyn FnMut(HDC) + Send>;

    static SPY_ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static SPY_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SPY_ON_CALL: Mutex<Option<SpyHookFn>> = Mutex::new(None);

    unsafe extern "system" fn spy_swap_buffers(hdc: HDC) -> BOOL {
        SPY_CALLS.fetch_add(1, Ordering::AcqRel);
        if let Some(ref mut f) = *SPY_ON_CALL.lock().unwrap_or_else(|e| e.into_inner()) {
            f(hdc);
        }
        let orig_ptr = SPY_ORIGINAL.load(Ordering::Acquire);
        let orig: WglSwapBuffersFn = unsafe { std::mem::transmute(orig_ptr) };
        // Mesa (CI) returns FALSE for a swap with nothing drawn since the last one: the spy
        // stands for a host present that succeeds, so detour tests do not depend on the driver.
        unsafe { orig(hdc) };
        1
    }

    /// Chained inner detour installed *before* `render_bridge::install()` so it acts as
    /// the "original presentation" reached by `render-bridge`'s trampoline.
    struct SwapBuffersSpy {
        detour: TypedDetour<WglSwapBuffersFn>,
        target: WglSwapBuffersFn,
    }

    impl SwapBuffersSpy {
        fn install() -> Self {
            let target = resolve_wgl_symbols()
                .expect("opengl32.dll!wglSwapBuffers")
                .swap_buffers;
            SPY_CALLS.store(0, Ordering::Release);
            *SPY_ON_CALL.lock().unwrap_or_else(|e| e.into_inner()) = None;

            let detour = unsafe {
                TypedDetour::<WglSwapBuffersFn>::new(target, spy_swap_buffers as WglSwapBuffersFn)
            }
            .expect("create spy detour");
            SPY_ORIGINAL.store(
                unsafe { detour.trampoline() } as usize as *mut c_void,
                Ordering::Release,
            );
            let mut tx = Transaction::new();
            tx.enable(&detour);
            unsafe { tx.commit(Threads::All) }.expect("enable spy detour");
            Self { detour, target }
        }

        fn call_wgl_swap(&self, hdc: HDC) -> BOOL {
            unsafe { (self.target)(hdc) }
        }

        fn calls(&self) -> usize {
            SPY_CALLS.load(Ordering::Acquire)
        }

        fn set_on_call(&self, f: impl FnMut(HDC) + Send + 'static) {
            *SPY_ON_CALL.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
        }

        fn clear_on_call(&self) {
            *SPY_ON_CALL.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }

        fn watch_pixel(
            &self,
            fb_height: i32,
            x: i32,
            y: i32,
            pred: fn([u8; 4]) -> bool,
        ) -> Arc<AtomicBool> {
            let matched = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&matched);
            self.set_on_call(move |_hdc| {
                let gl = load_gl_context().expect("active GL in spy");
                flag.store(
                    pred(read_screen_pixel(&gl, fb_height, x, y)),
                    Ordering::Release,
                );
            });
            matched
        }
    }

    impl Drop for SwapBuffersSpy {
        fn drop(&mut self) {
            self.clear_on_call();
            let mut tx = Transaction::new();
            tx.disable(&self.detour);
            let _ = unsafe { tx.commit(Threads::All) };
            SPY_ORIGINAL.store(std::ptr::null_mut(), Ordering::Release);
        }
    }

    struct StopGuard;
    impl Drop for StopGuard {
        fn drop(&mut self) {
            FORCE_INIT_FAILURE.store(false, Ordering::Release);
            SHUTDOWN_GATE.clear_test_timeout();
            *ON_PRESENTER_INIT.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let _ = crate::stop();
        }
    }

    fn set_test_shutdown_timeout(ms: u64) {
        SHUTDOWN_GATE.set_test_timeout_ms(ms);
    }

    // Tuple fields drop in order: StopGuard runs while IMGUI_TEST_LOCK is still held.
    fn test_guard() -> (StopGuard, std::sync::MutexGuard<'static, ()>) {
        let lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (StopGuard, lock)
    }

    fn wgl_swap_buffers_fn() -> WglSwapBuffersFn {
        resolve_wgl_symbols()
            .expect("opengl32.dll!wglSwapBuffers")
            .swap_buffers
    }

    fn is_red(px: [u8; 4]) -> bool {
        px[0] > 200 && px[1] < 40 && px[2] < 40
    }

    fn is_green(px: [u8; 4]) -> bool {
        px[0] < 40 && px[1] > 200 && px[2] < 40
    }

    fn wait_until(pred: impl Fn() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !pred() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn explicit_install_order_and_state_restoration() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active WGL context");
        let caps = GlCapabilities::detect(&gl, GlVersion::read(&gl));
        let spy = SwapBuffersSpy::install();

        // 1) Before explicit install(), wglSwapBuffers calls original directly with no overlay.
        assert!(!crate::is_installed());
        clear_default_framebuffer(&gl, 320, 240);
        // Read the frame as presented: the back buffer is undefined after the swap (Mesa on CI).
        let clean = Arc::new(AtomicBool::new(false));
        let clean_bg = Arc::clone(&clean);
        spy.set_on_call(move |_hdc| {
            let gl = load_gl_context().expect("active GL in spy");
            clean_bg.store(
                !has_non_background_pixels(&gl, 0, 0, 320, 240),
                Ordering::Release,
            );
        });
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        spy.clear_on_call();
        assert_eq!(spy.calls(), 1);
        assert!(clean.load(Ordering::Acquire));

        // Clear backbuffer first, then configure distinctive host GL state before snapshotting.
        clear_default_framebuffer(&gl, 320, 240);
        unsafe {
            gl.viewport(5, 9, 111, 77);
            gl.scissor(2, 4, 50, 40);
            gl.color_mask(true, false, true, false);
            gl.enable(glow::DEPTH_TEST);
            gl.enable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            if caps.supports_framebuffer_srgb {
                gl.enable(glow::FRAMEBUFFER_SRGB);
            }
        }
        let host_state = snapshot_gl(&gl, caps);

        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let cb_events = Arc::clone(&events);
        crate::install(move |ctx| {
            cb_events.lock().unwrap().push("callback");
            assert_eq!(ctx.viewport(), [320.0, 240.0]);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
            ctx.menu(|ui| {
                ui.window("Hook Order")
                    .position([140.0, 20.0], dear_imgui_rs::Condition::Always)
                    .size([140.0, 100.0], dear_imgui_rs::Condition::Always)
                    .build(|| ui.text("ordered"));
            });
        })
        .expect("install OpenGL hook");

        // 2) Verify exact order: callback -> draw -> GL state restoration -> original present.
        let spy_events = Arc::clone(&events);
        let state_restored_before_present = Arc::new(AtomicBool::new(false));
        let pixels_drawn_before_present = Arc::new(AtomicBool::new(false));
        let state_flag = Arc::clone(&state_restored_before_present);
        let pixels_flag = Arc::clone(&pixels_drawn_before_present);
        spy.set_on_call(move |_hdc| {
            spy_events.lock().unwrap().push("original");
            let gl = load_gl_context().expect("active GL in spy");
            let caps = GlCapabilities::detect(&gl, GlVersion::read(&gl));
            let after = snapshot_gl(&gl, caps);
            state_flag.store(after == host_state, Ordering::Release);

            // Red canvas rect center at (60, 50) + menu pixels in [140..280, 20..120].
            let rect_px = read_screen_pixel(&gl, 240, 60, 50);
            let red_ok = rect_px[0] > 200 && rect_px[1] < 40 && rect_px[2] < 40;
            let menu_ok = has_non_background_pixels(&gl, 140, 240 - 120, 140, 100);
            pixels_flag.store(red_ok && menu_ok, Ordering::Release);
        });

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 2);
        assert_eq!(*events.lock().unwrap(), vec!["callback", "original"]);
        assert!(
            state_restored_before_present.load(Ordering::Acquire),
            "host GL state must be restored before original wglSwapBuffers"
        );
        assert!(
            pixels_drawn_before_present.load(Ordering::Acquire),
            "canvas and menu must be drawn before original wglSwapBuffers"
        );

        // 3) gdi32::SwapBuffers also routes through wglSwapBuffers once.
        spy.clear_on_call();
        events.lock().unwrap().clear();
        assert_ne!(unsafe { SwapBuffers(wnd.hdc) }, 0);
        assert_eq!(spy.calls(), 3);
        assert_eq!(*events.lock().unwrap(), vec!["callback"]);

        // 4) After stop(), callback no longer runs and original presentation still runs once.
        crate::stop().expect("stop OpenGL hook");
        events.lock().unwrap().clear();
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 4);
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn handles_resize_context_switch_skips_and_callback_panics() {
        let _guard = test_guard();
        let wnd1 = TestGlContext::new(320, 240);
        let gl1 = load_gl_context().expect("load GL context 1");
        let spy = SwapBuffersSpy::install();

        let last_viewport = Arc::new(Mutex::new([0.0f32; 2]));
        let cb_calls = Arc::new(AtomicUsize::new(0));
        let should_panic = Arc::new(AtomicBool::new(false));

        let vp_cb = Arc::clone(&last_viewport);
        let calls_cb = Arc::clone(&cb_calls);
        let panic_cb = Arc::clone(&should_panic);
        crate::install(move |ctx| {
            calls_cb.fetch_add(1, Ordering::AcqRel);
            *vp_cb.lock().unwrap() = ctx.viewport();
            if panic_cb.swap(false, Ordering::AcqRel) {
                panic!("simulated client callback panic across FFI");
            }
            let [w, h] = ctx.viewport();
            // Draw near the bottom-right quadrant so resize & context switch are visually verifiable.
            ctx.canvas().rect_filled(
                [w - 80.0, h - 80.0],
                [w - 20.0, h - 20.0],
                Color::rgba8(0, 255, 0, 255),
            );
        })
        .expect("install OpenGL hook");

        // 1) Initial 320x240 frame.
        clear_default_framebuffer(&gl1, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd1.hdc), 0);
        assert_eq!(spy.calls(), 1);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);
        assert_eq!(*last_viewport.lock().unwrap(), [320.0, 240.0]);

        // 2) Window resize to 640x480: callback receives new viewport and pixels render at new bottom-right.
        wnd1.resize(640, 480);
        assert_eq!(wnd1.client_size(), [640.0, 480.0]);
        let drawn_resized = spy.watch_pixel(480, 590, 430, is_green);
        clear_default_framebuffer(&gl1, 640, 480);
        assert_ne!(spy.call_wgl_swap(wnd1.hdc), 0);
        assert_eq!(spy.calls(), 2);
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);
        assert_eq!(*last_viewport.lock().unwrap(), [640.0, 480.0]);
        assert!(drawn_resized.load(Ordering::Acquire));
        spy.clear_on_call();

        // 3) Minimized (0x0) window: skip callback, still call original exactly once.
        wnd1.resize(0, 0);
        assert_eq!(wnd1.client_size(), [0.0, 0.0]);
        spy.call_wgl_swap(wnd1.hdc);
        assert_eq!(spy.calls(), 3);
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);

        // 4) Unavailable OpenGL context (wglMakeCurrent null): skip callback, still call original once.
        wnd1.resize(320, 240);
        unsafe {
            assert_ne!(
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut()),
                0
            );
        }
        spy.call_wgl_swap(wnd1.hdc);
        assert_eq!(spy.calls(), 4);
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);

        // 5) Null HDC (WindowFromDC returns null): skip callback, still call original once.
        unsafe {
            assert_ne!(wglMakeCurrent(wnd1.hdc, wnd1.hglrc), 0);
        }
        spy.call_wgl_swap(std::ptr::null_mut());
        assert_eq!(spy.calls(), 5);
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);

        // 6) Callback panic: caught before FFI boundary, original still called once, next frame recovers.
        should_panic.store(true, Ordering::Release);
        clear_default_framebuffer(&gl1, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd1.hdc), 0);
        assert_eq!(spy.calls(), 6);
        assert_eq!(cb_calls.load(Ordering::Acquire), 3);

        clear_default_framebuffer(&gl1, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd1.hdc), 0);
        assert_eq!(spy.calls(), 7);
        assert_eq!(cb_calls.load(Ordering::Acquire), 4);

        // 7) OpenGL context change (new HGLRC + HWND): presenter cleanly reinitializes and renders.
        let wnd2 = TestGlContext::new(400, 300);
        assert_ne!(wnd1.hglrc, wnd2.hglrc);
        let gl2 = load_gl_context().expect("load GL context 2");
        let caps2 = GlCapabilities::detect(&gl2, GlVersion::read(&gl2));
        let drawn_ctx2 = spy.watch_pixel(300, 350, 250, is_green);
        clear_default_framebuffer(&gl2, 400, 300);
        let before2 = snapshot_gl(&gl2, caps2);
        assert_ne!(spy.call_wgl_swap(wnd2.hdc), 0);
        assert_eq!(spy.calls(), 8);
        assert_eq!(cb_calls.load(Ordering::Acquire), 5);
        assert_eq!(*last_viewport.lock().unwrap(), [400.0, 300.0]);
        assert!(drawn_ctx2.load(Ordering::Acquire));
        assert_eq!(snapshot_gl(&gl2, caps2), before2);

        // 8) Destroy-then-recreate window & context (covers opengl32.dll reusing freed HGLRC handles).
        spy.clear_on_call();
        drop(gl2);
        drop(wnd2);
        drop(gl1);
        drop(wnd1);
        let wnd3 = TestGlContext::new(420, 310);
        let gl3 = load_gl_context().expect("load GL context 3");
        let caps3 = GlCapabilities::detect(&gl3, GlVersion::read(&gl3));
        let drawn_ctx3 = spy.watch_pixel(310, 370, 260, is_green);
        clear_default_framebuffer(&gl3, 420, 310);
        let before3 = snapshot_gl(&gl3, caps3);
        assert_ne!(spy.call_wgl_swap(wnd3.hdc), 0);
        assert_eq!(spy.calls(), 9);
        assert_eq!(cb_calls.load(Ordering::Acquire), 6);
        assert_eq!(*last_viewport.lock().unwrap(), [420.0, 310.0]);
        assert!(drawn_ctx3.load(Ordering::Acquire));
        assert_eq!(snapshot_gl(&gl3, caps3), before3);

        crate::stop().expect("stop hook");
        drop(wnd3);
    }

    #[test]
    fn recreates_context_on_same_window_and_reuses_presenter_across_windows() {
        let _guard = test_guard();
        let mut wnd_a = TestGlContext::new(320, 240);
        let wnd_b = TestGlContext::new(360, 260);
        unsafe {
            assert_ne!(wglMakeCurrent(wnd_a.hdc, wnd_a.hglrc), 0);
        }
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            let [w, h] = ctx.viewport();
            ctx.canvas().rect_filled(
                [w - 60.0, h - 60.0],
                [w - 10.0, h - 10.0],
                Color::rgba8(0, 255, 0, 255),
            );
        })
        .expect("install OpenGL hook");

        let tls_snapshot = || {
            RENDER_STATE.with(|cell| match cell.0.borrow().as_ref() {
                Some(rs) => (rs.init_id, rs.ctx_epoch),
                None => panic!("expected live RenderState"),
            })
        };

        // 1) Initial frame on wnd_a with shared HGLRC.
        let gl_a = load_gl_context().expect("load GL A");
        clear_default_framebuffer(&gl_a, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        let (init_id_a, epoch_a) = tls_snapshot();

        // 1b) Deleting an unrelated auxiliary context must not bump epoch or rebuild/leak presenter.
        unsafe {
            let aux_rc = wglCreateContext(wnd_b.hdc);
            assert!(!aux_rc.is_null(), "wglCreateContext(aux) failed");
            assert_ne!(wglDeleteContext(aux_rc), 0, "wglDeleteContext(aux) failed");
        }
        clear_default_framebuffer(&gl_a, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        let (init_id_after_aux, epoch_after_aux) = tls_snapshot();
        assert_eq!(
            init_id_after_aux, init_id_a,
            "unrelated wglDeleteContext must keep live presenter"
        );
        assert_eq!(epoch_after_aux, epoch_a);
        assert_eq!(unsafe { gl_a.get_error() }, glow::NO_ERROR);

        // 2) Switch to wnd_b using the SAME live HGLRC: presenter must be reused without leaking.
        unsafe {
            assert_ne!(wglMakeCurrent(wnd_b.hdc, wnd_a.hglrc), 0);
        }
        let drawn_b = spy.watch_pixel(260, 325, 225, is_green);
        clear_default_framebuffer(&gl_a, 360, 260);
        assert_ne!(spy.call_wgl_swap(wnd_b.hdc), 0);
        assert!(drawn_b.load(Ordering::Acquire));
        let (init_id_b, epoch_b) = tls_snapshot();
        assert_eq!(
            init_id_b, init_id_a,
            "presenter must be reused when only HWND changes on a live HGLRC"
        );
        assert_eq!(epoch_b, epoch_a);
        assert_eq!(unsafe { gl_a.get_error() }, glow::NO_ERROR);
        spy.clear_on_call();

        // 3) Delete and recreate HGLRC on the SAME HWND (wnd_a): CONTEXT_EPOCH must force reinit
        // even if opengl32.dll reuses the freed HGLRC handle.
        drop(gl_a);
        wnd_a.recreate_context();
        let gl_recreated = load_gl_context().expect("load recreated GL");
        let caps_recreated = GlCapabilities::detect(&gl_recreated, GlVersion::read(&gl_recreated));
        let drawn_recreated = spy.watch_pixel(240, 285, 205, is_green);
        clear_default_framebuffer(&gl_recreated, 320, 240);
        let before_recreated = snapshot_gl(&gl_recreated, caps_recreated);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        assert!(drawn_recreated.load(Ordering::Acquire));
        assert_eq!(snapshot_gl(&gl_recreated, caps_recreated), before_recreated);
        let (init_id_recreated, epoch_recreated) = tls_snapshot();
        assert_ne!(init_id_recreated, init_id_a);
        assert_ne!(epoch_recreated, epoch_a);

        crate::stop().expect("stop hook");
        drop(gl_recreated);
        drop(wnd_b);
        drop(wnd_a);
    }

    #[test]
    fn concurrent_install_stop_and_reinstall_from_other_thread() {
        let _guard = test_guard();

        let stop_render = Arc::new(AtomicBool::new(false));
        let swap_count = Arc::new(AtomicUsize::new(0));
        let stop_render_bg = Arc::clone(&stop_render);
        let swap_count_bg = Arc::clone(&swap_count);

        let render_thread = std::thread::spawn(move || {
            let wnd = TestGlContext::new(320, 240);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            while !stop_render_bg.load(Ordering::Acquire) {
                // Frame pump only: Mesa (CI) returns FALSE when nothing was drawn.
                unsafe { wgl_swap_buffers(wnd.hdc) };
                swap_count_bg.fetch_add(1, Ordering::AcqRel);
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        // Ensure render thread is actively calling wglSwapBuffers before install().
        wait_until(|| swap_count.load(Ordering::Acquire) >= 3, "initial swaps");

        let cb1_calls = Arc::new(AtomicUsize::new(0));
        let cb1_counter = Arc::clone(&cb1_calls);
        crate::install(move |ctx| {
            cb1_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("cross-thread install 1");

        wait_until(|| cb1_calls.load(Ordering::Acquire) >= 5, "cb1 frames");

        crate::stop().expect("cross-thread stop 1");
        let cb1_after_stop = cb1_calls.load(Ordering::Acquire);
        let swaps_after_stop = swap_count.load(Ordering::Acquire);
        wait_until(
            || swap_count.load(Ordering::Acquire) >= swaps_after_stop + 5,
            "swaps after stop 1",
        );
        assert_eq!(
            cb1_calls.load(Ordering::Acquire),
            cb1_after_stop,
            "callback must not run after stop()"
        );

        let cb2_calls = Arc::new(AtomicUsize::new(0));
        let cb2_counter = Arc::clone(&cb2_calls);
        crate::install(move |ctx| {
            cb2_counter.fetch_add(1, Ordering::AcqRel);
            ctx.menu(|ui| {
                ui.window("Reinstalled").build(|| ui.text("ok"));
            });
        })
        .expect("cross-thread reinstall");

        wait_until(|| cb2_calls.load(Ordering::Acquire) >= 5, "cb2 frames");
        crate::stop().expect("cross-thread stop 2");

        stop_render.store(true, Ordering::Release);
        render_thread.join().expect("join render thread");
    }

    #[test]
    fn failed_init_skips_until_context_or_session_changes() {
        let _guard = test_guard();
        let mut wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |_ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
        })
        .expect("install OpenGL hook");

        let seed_failed = |hglrc: usize| {
            FAILED_INIT.with(|f| {
                f.set(Some(FailedInit::ContextError {
                    generation: state::session_generation(),
                    delete_epoch: DELETE_EPOCH.load(Ordering::Acquire),
                    hglrc,
                }));
            });
        };

        // 1) Same (generation, delete_epoch, hglrc): skips callback while calling original once per swap.
        seed_failed(wnd.hglrc as usize);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 2);
        assert_eq!(cb_calls.load(Ordering::Acquire), 0);
        FAILED_INIT.with(|f| assert!(f.get().is_some()));

        // 2) Context recreation bumps delete_epoch -> clears Failed and resumes rendering.
        wnd.recreate_context();
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 3);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);
        FAILED_INIT.with(|f| assert!(f.get().is_none()));
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_some()));

        // 3) Reinstall bumps generation -> stale Failed from a prior generation clears and resumes.
        let stale_gen = state::session_generation();
        crate::stop().expect("stop hook");
        let cb_counter2 = Arc::clone(&cb_calls);
        crate::install(move |_ctx| {
            cb_counter2.fetch_add(1, Ordering::AcqRel);
        })
        .expect("reinstall hook");
        assert_ne!(state::session_generation(), stale_gen);
        FAILED_INIT.with(|f| {
            f.set(Some(FailedInit::ContextError {
                generation: stale_gen,
                delete_epoch: DELETE_EPOCH.load(Ordering::Acquire),
                hglrc: wnd.hglrc as usize,
            }));
        });
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 4);
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);
        FAILED_INIT.with(|f| assert!(f.get().is_none()));
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_some()));

        crate::stop().expect("final stop");
    }

    #[test]
    fn secondary_gl_thread_init_failure_preserves_primary_context_tracking() {
        let _guard = test_guard();
        let mut primary = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        // 1) Primary render thread initializes and owns the single process ImGui context.
        let gl1 = load_gl_context().expect("load primary GL");
        clear_default_framebuffer(&gl1, 320, 240);
        assert_ne!(spy.call_wgl_swap(primary.hdc), 0);
        let epoch_before = CONTEXT_EPOCH.load(Ordering::Acquire);
        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            primary.hglrc as usize
        );

        // 2) Secondary GL thread calls wglSwapBuffers: hits ContextAlreadyActive, calls original once,
        // and must NOT overwrite TRACKED_HGLRC.
        let secondary = std::thread::spawn(|| {
            let wnd = TestGlContext::new(160, 120);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_some()));
            assert!(
                !RENDER_STATE_INIT.with(Cell::get),
                "failed first init must not register RENDER_STATE before dear-imgui-rs TLS"
            );
        });
        secondary.join().expect("join secondary GL thread");
        assert_eq!(spy.calls(), 2);
        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            primary.hglrc as usize
        );

        // 3) Recreating the primary context (even with a reused HGLRC handle) must bump CONTEXT_EPOCH
        // and render cleanly on the new context.
        drop(gl1);
        primary.recreate_context();
        assert_ne!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            epoch_before,
            "primary context deletion must still bump CONTEXT_EPOCH"
        );

        let gl2 = load_gl_context().expect("load recreated primary GL");
        let drawn = spy.watch_pixel(240, 60, 50, is_red);
        clear_default_framebuffer(&gl2, 320, 240);
        assert_ne!(spy.call_wgl_swap(primary.hdc), 0);
        assert!(drawn.load(Ordering::Acquire));

        crate::stop().expect("stop hook");
        drop(gl2);
        drop(primary);
    }

    #[test]
    fn cleanup_skips_gl_destroy_for_stale_generation_on_recycled_context() {
        let _guard = test_guard();
        let mut wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install 1");
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);

        // Stop from another thread while the render thread is blocked in join() -> hits ShutdownTimeout,
        // disables hooks, and leaves the generation-1 session in render-thread TLS while unhooked.
        set_test_shutdown_timeout(30);
        let stop_res = std::thread::spawn(crate::stop)
            .join()
            .expect("join stop thread");
        assert!(
            matches!(stop_res, Err(Error::ShutdownTimeout)),
            "expected ShutdownTimeout while render thread is blocked, got {stop_res:?}"
        );
        SHUTDOWN_GATE.clear_test_timeout();

        // Recreate context while wglDeleteContext is unhooked (CONTEXT_EPOCH does not change),
        // then create live host GL objects whose numeric IDs overlap with the old presenter's objects.
        wnd.recreate_context();
        let gl = load_gl_context().expect("load recreated GL");
        let (host_buf1, host_buf2, host_tex) = unsafe {
            let b1 = gl.create_buffer().expect("host buf 1");
            let b2 = gl.create_buffer().expect("host buf 2");
            let tex = gl.create_texture().expect("host tex");
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(b1));
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(b2));
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            (b1, b2, tex)
        };

        // Deterministically simulate opengl32.dll recycling the exact prior HGLRC handle.
        RENDER_STATE.with(|cell| {
            let mut slot = cell.0.borrow_mut();
            let rs = slot
                .as_mut()
                .expect("expected stale RenderState from generation 1");
            rs.hglrc = wnd.hglrc as usize;
        });

        // Reinstall (generation 2) and stop on the render thread before any frame runs.
        crate::install(|_ctx| {}).expect("install 2");
        crate::stop().expect("stop 2");

        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none()));
        unsafe {
            assert!(
                gl.is_buffer(host_buf1),
                "host buffer 1 must not be deleted by stale teardown"
            );
            assert!(
                gl.is_buffer(host_buf2),
                "host buffer 2 must not be deleted by stale teardown"
            );
            assert!(
                gl.is_texture(host_tex),
                "host texture must not be deleted by stale teardown"
            );
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.delete_buffer(host_buf1);
            gl.delete_buffer(host_buf2);
            gl.delete_texture(host_tex);
            assert_eq!(gl.get_error(), glow::NO_ERROR);
        }
        drop(gl);
        drop(wnd);
    }

    #[test]
    fn stop_and_install_inside_callback_return_error_without_deadlock() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let entered_cb = Arc::new(AtomicBool::new(false));
        let stop_started = Arc::new(AtomicBool::new(false));
        let reentrant_stop_rejected = Arc::new(AtomicBool::new(false));
        let reentrant_install_rejected = Arc::new(AtomicBool::new(false));

        let entered_flag = Arc::clone(&entered_cb);
        let stop_started_cb = Arc::clone(&stop_started);
        let stop_flag = Arc::clone(&reentrant_stop_rejected);
        let install_flag = Arc::clone(&reentrant_install_rejected);
        crate::install(move |_ctx| {
            entered_flag.store(true, Ordering::Release);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !stop_started_cb.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            // Wait until the concurrent stop() enters STATE_STOPPING (holding CONTROL_LOCK).
            while state::lifecycle_state() != state::LifecycleState::Stopping
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }

            let install_res = crate::install(|_| {});
            install_flag.store(
                matches!(install_res, Err(Error::AlreadyInstalled)),
                Ordering::Release,
            );
            let stop_res = crate::stop();
            stop_flag.store(
                matches!(stop_res, Err(Error::Internal(_))),
                Ordering::Release,
            );
        })
        .expect("install OpenGL hook");

        let entered_wait = Arc::clone(&entered_cb);
        let stop_started_bg = Arc::clone(&stop_started);
        let stopper = std::thread::spawn(move || {
            while !entered_wait.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            stop_started_bg.store(true, Ordering::Release);
            crate::stop()
        });

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 1);
        stopper
            .join()
            .expect("join stopper thread")
            .expect("concurrent external stop should succeed once callback exits");
        assert!(
            reentrant_install_rejected.load(Ordering::Acquire),
            "install() from inside callback must fail cleanly instead of deadlocking with stop()"
        );
        assert!(
            reentrant_stop_rejected.load(Ordering::Acquire),
            "stop() from inside callback must fail cleanly instead of deadlocking"
        );
        assert!(!crate::is_installed());
    }

    #[test]
    fn deleted_context_on_parked_thread_releases_imgui_for_another_thread() {
        let _guard = test_guard();
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        let deleted_ctx = Arc::new(AtomicBool::new(false));
        let release_thread_a = Arc::new(AtomicBool::new(false));
        let deleted_flag = Arc::clone(&deleted_ctx);
        let release_flag = Arc::clone(&release_thread_a);

        // Thread A renders on a temporary context, deletes it, then stays alive (like a pooled thread).
        let thread_a = std::thread::spawn(move || {
            let wnd_a = TestGlContext::new(160, 120);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            assert_ne!(unsafe { wgl_swap_buffers(wnd_a.hdc) }, 0);
            drop(wnd_a);
            RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none()));
            deleted_flag.store(true, Ordering::Release);

            while !release_flag.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        wait_until(
            || deleted_ctx.load(Ordering::Acquire),
            "thread A to delete context",
        );

        // Thread B must now initialize and render cleanly even though Thread A has not exited.
        let wnd_b = TestGlContext::new(320, 240);
        let gl_b = load_gl_context().expect("load GL B");
        let drawn_b = spy.watch_pixel(240, 60, 50, is_red);
        clear_default_framebuffer(&gl_b, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_b.hdc), 0);
        assert!(drawn_b.load(Ordering::Acquire));
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);

        release_thread_a.store(true, Ordering::Release);
        thread_a.join().expect("join parked thread A");
        crate::stop().expect("stop hook");
        drop(gl_b);
        drop(wnd_b);
    }

    #[test]
    fn exiting_primary_thread_unblocks_waiting_failed_thread() {
        let _guard = test_guard();
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        let a_ready = Arc::new(AtomicBool::new(false));
        let a_exit = Arc::new(AtomicBool::new(false));
        let a_ready_bg = Arc::clone(&a_ready);
        let a_exit_bg = Arc::clone(&a_exit);

        // Thread A renders on a context, unbinds it, and exits BEFORE wglDeleteContext runs.
        let thread_a = std::thread::spawn(move || {
            let wnd_a = TestGlContext::new(160, 120);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            assert_ne!(unsafe { wgl_swap_buffers(wnd_a.hdc) }, 0);
            a_ready_bg.store(true, Ordering::Release);
            while !a_exit_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }
            unsafe {
                assert_ne!(
                    wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut()),
                    0
                );
                windows_sys::Win32::Graphics::Gdi::ReleaseDC(wnd_a.hwnd, wnd_a.hdc);
                windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(wnd_a.hwnd);
            }
            // Return HGLRC without calling wglDeleteContext on thread A so TlsSlot::drop runs first.
            let hglrc = wnd_a.hglrc as usize;
            std::mem::forget(wnd_a);
            hglrc
        });

        wait_until(|| a_ready.load(Ordering::Acquire), "thread A");

        // Thread B attempts its first frame while Thread A owns ImGui -> caches FAILED_INIT
        // without touching RENDER_STATE (preserving LIFO TLS registration order).
        let b_failed = Arc::new(AtomicBool::new(false));
        let b_retry = Arc::new(AtomicBool::new(false));
        let b_failed_bg = Arc::clone(&b_failed);
        let b_retry_bg = Arc::clone(&b_retry);

        let thread_b = std::thread::spawn(move || {
            let wnd_b = TestGlContext::new(320, 240);
            let gl_b = load_gl_context().expect("load GL B");
            let wgl_swap_buffers = wgl_swap_buffers_fn();

            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_some()));
            assert!(
                !RENDER_STATE_INIT.with(Cell::get),
                "failed first init must leave RENDER_STATE unregistered"
            );
            b_failed_bg.store(true, Ordering::Release);

            while !b_retry_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
            }

            clear_default_framebuffer(&gl_b, 320, 240);
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_none()));
            assert!(RENDER_STATE_INIT.with(Cell::get));
            drop(gl_b);
            drop(wnd_b);
        });

        wait_until(|| b_failed.load(Ordering::Acquire), "thread B fail");

        // Thread A exits (TlsSlot::drop releases ImGui + bumps CONTEXT_EPOCH), then main deletes H1.
        a_exit.store(true, Ordering::Release);
        let hglrc_a = thread_a.join().expect("join thread A");
        unsafe {
            assert_ne!(wglDeleteContext(hglrc_a as *mut c_void), 0);
        }

        // Thread B must recover automatically on its next swap and render cleanly.
        let b_drawn = spy.watch_pixel(240, 60, 50, is_red);
        b_retry.store(true, Ordering::Release);
        thread_b.join().expect("join thread B");

        assert!(
            b_drawn.load(Ordering::Acquire),
            "waiting thread B must recover and render after thread A exits"
        );
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);
        assert_eq!(spy.calls(), 3);
        crate::stop().expect("stop hook");
    }

    #[test]
    fn skips_drawing_when_current_dc_targets_different_window() {
        let _guard = test_guard();
        let wnd_a = TestGlContext::new(320, 240);
        let wnd_b = TestGlContext::new(400, 300);
        unsafe {
            assert_ne!(wglMakeCurrent(wnd_a.hdc, wnd_a.hglrc), 0);
        }
        let gl_a = load_gl_context().expect("load GL A");
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        // Swapping wnd_b while wnd_a's DC is current must skip drawing and leave wnd_a untouched.
        clear_default_framebuffer(&gl_a, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_b.hdc), 0);
        assert_eq!(spy.calls(), 1);
        assert_eq!(cb_calls.load(Ordering::Acquire), 0);
        assert!(!has_non_background_pixels(&gl_a, 0, 0, 320, 240));

        // Swapping the window that actually matches wglGetCurrentDC() renders normally.
        let drawn_a = spy.watch_pixel(240, 60, 50, is_red);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        assert_eq!(spy.calls(), 2);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);
        assert!(drawn_a.load(Ordering::Acquire));

        crate::stop().expect("stop hook");
        drop(gl_a);
        drop(wnd_b);
        drop(wnd_a);
    }

    #[test]
    fn cross_thread_delete_clears_tracked_hglrc_and_bumps_epoch() {
        let _guard = test_guard();
        let mut wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("install OpenGL hook");

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(TRACKED_HGLRC.load(Ordering::Acquire), wnd.hglrc as usize);
        let epoch_before = CONTEXT_EPOCH.load(Ordering::Acquire);

        // Unbind on the render thread and delete the tracked context from another thread.
        unsafe {
            assert_ne!(
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut()),
                0
            );
        }
        let old_hglrc = wnd.hglrc as usize;
        std::thread::spawn(move || unsafe {
            assert_ne!(wglDeleteContext(old_hglrc as *mut c_void), 0);
        })
        .join()
        .expect("join deleter thread");

        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            0,
            "cross-thread wglDeleteContext must clear TRACKED_HGLRC"
        );
        assert_ne!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            epoch_before,
            "cross-thread wglDeleteContext must bump CONTEXT_EPOCH"
        );

        // Recreate a fresh context on the same window (without deleting old_hglrc twice).
        let new_hglrc = unsafe {
            let rc = wglCreateContext(wnd.hdc);
            assert!(!rc.is_null());
            assert_ne!(wglMakeCurrent(wnd.hdc, rc), 0);
            rc
        };
        wnd.hglrc = new_hglrc;

        let gl = load_gl_context().expect("load recreated GL");
        let drawn = spy.watch_pixel(240, 60, 50, is_green);
        clear_default_framebuffer(&gl, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(drawn.load(Ordering::Acquire));
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);
        assert_eq!(TRACKED_HGLRC.load(Ordering::Acquire), wnd.hglrc as usize);

        crate::stop().expect("stop hook");
        drop(gl);
        drop(wnd);
    }

    #[test]
    fn stale_failed_init_does_not_clear_another_threads_live_tracked_hglrc() {
        let _guard = test_guard();
        let primary = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|_ctx| {}).expect("install OpenGL hook");
        assert_ne!(spy.call_wgl_swap(primary.hdc), 0);

        let live_hglrc = primary.hglrc as usize;
        let current_gen = state::session_generation();
        let current_delete_epoch = DELETE_EPOCH.load(Ordering::Acquire);
        let current_retry = RETRY_EPOCH.load(Ordering::Acquire);
        assert_eq!(TRACKED_HGLRC.load(Ordering::Acquire), live_hglrc);

        // Secondary thread holds a stale FAILED_INIT with the exact same recycled HGLRC handle
        // from a prior epoch/generation, then swaps and runs cleanup: live TRACKED_HGLRC must survive.
        std::thread::spawn(move || {
            let wnd = TestGlContext::new(160, 120);
            let wgl_swap_buffers = wgl_swap_buffers_fn();

            FAILED_INIT.with(|f| {
                f.set(Some(FailedInit::ContextError {
                    generation: current_gen,
                    delete_epoch: current_delete_epoch.wrapping_sub(1),
                    hglrc: live_hglrc,
                }));
            });
            assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
            assert_eq!(
                TRACKED_HGLRC.load(Ordering::Acquire),
                live_hglrc,
                "stale FAILED_INIT in on_swap_buffers must not clear live TRACKED_HGLRC"
            );

            FAILED_INIT.with(|f| {
                f.set(Some(FailedInit::ContextError {
                    generation: current_gen.wrapping_sub(1),
                    delete_epoch: current_delete_epoch,
                    hglrc: live_hglrc,
                }));
            });
            cleanup_current_thread_session(true);
            assert_eq!(
                TRACKED_HGLRC.load(Ordering::Acquire),
                live_hglrc,
                "stale FAILED_INIT in cleanup must not clear live TRACKED_HGLRC"
            );

            // A LeaseConflict (ContextThreadConflict) from the *current* generation/epoch
            // for a handed-off HGLRC must also never clear the new owner's live TRACKED_HGLRC.
            FAILED_INIT.with(|f| {
                f.set(Some(FailedInit::LeaseConflict {
                    generation: current_gen,
                    retry_epoch: current_retry,
                    hglrc: live_hglrc,
                }));
            });
            assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
            assert_eq!(
                TRACKED_HGLRC.load(Ordering::Acquire),
                live_hglrc,
                "LeaseConflict in on_swap_buffers must not clear live TRACKED_HGLRC"
            );

            FAILED_INIT.with(|f| {
                f.set(Some(FailedInit::LeaseConflict {
                    generation: current_gen,
                    retry_epoch: current_retry,
                    hglrc: live_hglrc,
                }));
            });
            cleanup_current_thread_session(true);
            assert_eq!(
                TRACKED_HGLRC.load(Ordering::Acquire),
                live_hglrc,
                "LeaseConflict in cleanup must not clear live TRACKED_HGLRC"
            );
        })
        .join()
        .expect("join secondary thread");

        crate::stop().expect("stop hook");
        drop(primary);
    }

    #[test]
    fn stopping_frame_destroys_session_restores_gl_and_calls_original_once() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active GL");
        let caps = GlCapabilities::detect(&gl, GlVersion::read(&gl));
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        clear_default_framebuffer(&gl, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);
        assert_eq!(spy.calls(), 1);
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_some()));

        unsafe {
            gl.viewport(3, 7, 99, 55);
            gl.enable(glow::DEPTH_TEST);
            gl.disable(glow::BLEND);
            gl.color_mask(true, false, true, false);
        }
        let host_state = snapshot_gl(&gl, caps);

        // Simulate a frame arriving on the render thread while stop() has transitioned to Stopping.
        state::set_stopping_for_test();
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);

        assert_eq!(
            cb_calls.load(Ordering::Acquire),
            1,
            "callback must not run during Stopping"
        );
        assert_eq!(
            spy.calls(),
            2,
            "original wglSwapBuffers must still run once"
        );
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none(), "session must be destroyed"));
        assert_eq!(
            snapshot_gl(&gl, caps),
            host_state,
            "host GL state must be preserved during Stopping teardown"
        );

        crate::stop().expect("finish stop");
        drop(gl);
        drop(wnd);
    }

    #[test]
    fn failed_context_switch_releases_imgui_and_wakes_waiting_thread() {
        let _guard = test_guard();

        let spy = SwapBuffersSpy::install();
        let wnd_a1 = TestGlContext::new(320, 240);
        let wnd_a2 = TestGlContext::new(320, 240);
        unsafe {
            assert_ne!(wglMakeCurrent(wnd_a1.hdc, wnd_a1.hglrc), 0);
        }

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("install OpenGL hook");

        // 1) Primary thread A initializes on wnd_a1 and owns ImGui's thread lease.
        assert_ne!(spy.call_wgl_swap(wnd_a1.hdc), 0);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);

        // 2) Secondary thread B tries to swap while A owns ImGui -> caches FAILED_INIT.
        let b_failed = Arc::new(AtomicBool::new(false));
        let b_retry = Arc::new(AtomicBool::new(false));
        let b_failed_bg = Arc::clone(&b_failed);
        let b_retry_bg = Arc::clone(&b_retry);

        let thread_b = std::thread::spawn(move || {
            let wnd_b = TestGlContext::new(320, 240);
            let gl_b = load_gl_context().expect("load GL B");
            let wgl_swap_buffers = wgl_swap_buffers_fn();

            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_some()));
            b_failed_bg.store(true, Ordering::Release);

            wait_until(|| b_retry_bg.load(Ordering::Acquire), "thread B retry");

            clear_default_framebuffer(&gl_b, 320, 240);
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_none()));
            drop(gl_b);
            drop(wnd_b);
        });

        wait_until(|| b_failed.load(Ordering::Acquire), "thread B initial fail");

        // 3) Thread A switches to wnd_a2 (without deleting wnd_a1) and fails to reinitialize.
        // Dropping A's old session frees ImGui and must bump RETRY_EPOCH (without bumping CONTEXT_EPOCH).
        unsafe {
            assert_ne!(wglMakeCurrent(wnd_a2.hdc, wnd_a2.hglrc), 0);
        }
        let ctx_before = CONTEXT_EPOCH.load(Ordering::Acquire);
        let retry_before = RETRY_EPOCH.load(Ordering::Acquire);
        FORCE_INIT_FAILURE.store(true, Ordering::Release);
        assert_ne!(spy.call_wgl_swap(wnd_a2.hdc), 0);
        FORCE_INIT_FAILURE.store(false, Ordering::Release);
        assert_eq!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            ctx_before,
            "failed context switch without wglDeleteContext must not bump CONTEXT_EPOCH"
        );
        assert_ne!(
            RETRY_EPOCH.load(Ordering::Acquire),
            retry_before,
            "failed context switch after releasing session must bump RETRY_EPOCH"
        );
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none()));

        // 4) Thread B retries and renders cleanly on its next frame.
        let b_drawn = spy.watch_pixel(240, 60, 50, is_green);
        b_retry.store(true, Ordering::Release);
        thread_b.join().expect("join thread B");

        assert!(
            b_drawn.load(Ordering::Acquire),
            "waiting thread B must recover once thread A releases ImGui on failed context switch"
        );
        assert_eq!(cb_calls.load(Ordering::Acquire), 2);

        crate::stop().expect("stop hook");
        drop(wnd_a2);
        drop(wnd_a1);
    }

    #[test]
    fn retry_epoch_bump_preserves_live_presenter() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        let init_id_before = RENDER_STATE.with(|cell| {
            cell.0
                .borrow()
                .as_ref()
                .expect("expected live RenderState")
                .init_id
        });

        // Simulate a concurrent lease-release wakeup (TlsSlot::drop / failed switch) after this
        // thread already acquired ImGui: live RenderState must NOT be rebuilt.
        RETRY_EPOCH.fetch_add(1, Ordering::Release);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        let init_id_after = RENDER_STATE.with(|cell| {
            cell.0
                .borrow()
                .as_ref()
                .expect("expected live RenderState")
                .init_id
        });
        assert_eq!(
            init_id_after, init_id_before,
            "RETRY_EPOCH bump must not invalidate or rebuild a live presenter"
        );

        crate::stop().expect("stop hook");
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none()));
        drop(wnd);
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    unsafe fn patch_first_byte(addr: *mut u8, byte: u8) -> u8 {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn VirtualProtect(
                address: *const c_void,
                size: usize,
                new_protect: u32,
                old_protect: *mut u32,
            ) -> BOOL;
        }
        const PAGE_EXECUTE_READWRITE: u32 = 0x40;

        let mut old_protect = 0u32;
        unsafe {
            assert_ne!(
                VirtualProtect(addr.cast(), 1, PAGE_EXECUTE_READWRITE, &mut old_protect),
                0
            );
            let prev = std::ptr::read_volatile(addr);
            std::ptr::write_volatile(addr, byte);
            let mut ignored = 0u32;
            assert_ne!(VirtualProtect(addr.cast(), 1, old_protect, &mut ignored), 0);
            prev
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    struct RestoreByte {
        addr: *mut u8,
        orig: u8,
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    impl Drop for RestoreByte {
        fn drop(&mut self) {
            unsafe {
                patch_first_byte(self.addr, self.orig);
            }
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[unsafe(naked)]
    unsafe extern "system" fn dummy_delete(_hglrc: *mut c_void) -> BOOL {
        #[cfg(target_arch = "x86")]
        std::arch::naked_asm!(
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "mov eax, 1",
            "ret 4",
        );
        #[cfg(target_arch = "x86_64")]
        std::arch::naked_asm!(
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "nop",
            "mov eax, 1",
            "ret",
        );
    }

    #[test]
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn install_rolls_back_and_clears_state_on_commit_or_build_failure() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        #[unsafe(naked)]
        unsafe extern "system" fn dummy_swap(_hdc: HDC) -> BOOL {
            #[cfg(target_arch = "x86")]
            std::arch::naked_asm!(
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "mov eax, 42",
                "ret 4",
            );
            #[cfg(target_arch = "x86_64")]
            std::arch::naked_asm!(
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "nop",
                "mov eax, 42",
                "ret",
            );
        }

        unsafe extern "system" fn dummy_ctx() -> *mut c_void {
            std::ptr::null_mut()
        }
        unsafe extern "system" fn dummy_dc() -> HDC {
            std::ptr::null_mut()
        }

        {
            let mut active = ACTIVE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
            clear_hook_entry(&mut active);
        }

        // 1) Overlapping prolog targets (offset 0 and offset +1): build succeeds for both, then
        // tx.commit() fails with TargetModified after patching the first and must roll back the
        // slot and all global function pointers.
        let overlapping_target_symbols = WglSymbols {
            swap_buffers: dummy_swap as WglSwapBuffersFn,
            get_current_context: dummy_ctx as WglGetCurrentContextFn,
            get_current_dc: dummy_dc as WglGetCurrentDcFn,
            delete_context: unsafe {
                std::mem::transmute::<usize, WglDeleteContextFn>(
                    (dummy_swap as *const () as usize) + 1,
                )
            },
        };
        let mut local_slot: Option<HookEntry> = None;
        let err = install_hook_entry(&mut local_slot, &overlapping_target_symbols)
            .expect_err("overlapping hook targets must fail tx.commit()");
        assert!(matches!(err, Error::HookInstallFailed(_)));
        assert!(local_slot.is_none(), "failed commit must drop HookEntry");
        assert!(ORIGINAL_SWAP_BUFFERS.load(Ordering::Acquire).is_null());
        assert!(ORIGINAL_DELETE_CONTEXT.load(Ordering::Acquire).is_null());
        assert!(WGL_GET_CURRENT_CONTEXT.load(Ordering::Acquire).is_null());
        assert!(WGL_GET_CURRENT_DC.load(Ordering::Acquire).is_null());
        assert_eq!(unsafe { dummy_swap(std::ptr::null_mut()) }, 42);

        // 2) Install cleanly, then verify clear_hook_entry drains HOOK_IN_FLIGHT after nulling
        // trampolines and that a failing build leaves no dangling pointers behind.
        let symbols = WglSymbols {
            swap_buffers: dummy_swap as WglSwapBuffersFn,
            get_current_context: dummy_ctx as WglGetCurrentContextFn,
            get_current_dc: dummy_dc as WglGetCurrentDcFn,
            delete_context: dummy_delete as WglDeleteContextFn,
        };
        install_hook_entry(&mut local_slot, &symbols).expect("valid dummy install");
        assert_eq!(unsafe { dummy_swap(std::ptr::null_mut()) }, 42);

        {
            let entry = local_slot.as_ref().unwrap();
            let mut tx = Transaction::new();
            tx.disable(&entry.swap_detour).disable(&entry.delete_detour);
            unsafe { tx.commit(Threads::All) }.expect("disable dummy detours");
        }

        let in_flight_entered = Arc::new(AtomicBool::new(false));
        let in_flight_released = Arc::new(AtomicBool::new(false));
        let entered_bg = Arc::clone(&in_flight_entered);
        let released_bg = Arc::clone(&in_flight_released);
        let late_caller = std::thread::spawn(move || {
            let _guard = InFlightGuard::enter(&HOOK_IN_FLIGHT);
            entered_bg.store(true, Ordering::Release);
            wait_until(
                || ORIGINAL_SWAP_BUFFERS.load(Ordering::Acquire).is_null(),
                "clear_hook_entry to null ORIGINAL_SWAP_BUFFERS",
            );
            released_bg.store(true, Ordering::Release);
        });
        wait_until(
            || in_flight_entered.load(Ordering::Acquire),
            "late caller to enter HOOK_IN_FLIGHT",
        );

        let non_exec = [0x90u8; 16];
        let bad_symbols = WglSymbols {
            swap_buffers: dummy_swap as WglSwapBuffersFn,
            get_current_context: dummy_ctx as WglGetCurrentContextFn,
            get_current_dc: dummy_dc as WglGetCurrentDcFn,
            delete_context: unsafe {
                std::mem::transmute::<*const u8, WglDeleteContextFn>(non_exec.as_ptr())
            },
        };
        let err = install_hook_entry(&mut local_slot, &bad_symbols)
            .expect_err("non-executable target must fail build");
        late_caller.join().expect("join late caller");
        assert!(in_flight_released.load(Ordering::Acquire));
        assert!(matches!(err, Error::HookInstallFailed(_)));
        assert!(local_slot.is_none());
        assert!(ORIGINAL_SWAP_BUFFERS.load(Ordering::Acquire).is_null());
        assert!(ORIGINAL_DELETE_CONTEXT.load(Ordering::Acquire).is_null());
        assert!(WGL_GET_CURRENT_CONTEXT.load(Ordering::Acquire).is_null());
        assert!(WGL_GET_CURRENT_DC.load(Ordering::Acquire).is_null());
    }

    #[test]
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn stop_drops_callback_and_cleans_up_session_on_hook_remove_failure() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_dropped = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let flag = DropFlag(Arc::clone(&cb_dropped));
        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);

        crate::install(move |ctx| {
            let _ = &flag;
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_some()));

        // Redirect delete_detour onto an isolated dummy function so we can trigger TargetModified
        // during tx.disable() without ever patching live opengl32.dll!wglDeleteContext.
        {
            let mut active = ACTIVE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
            let entry = active.as_mut().expect("active hook installed");
            let dummy_detour = unsafe {
                TypedDetour::<WglDeleteContextFn>::new(
                    dummy_delete as WglDeleteContextFn,
                    wgl_delete_context_detour as WglDeleteContextFn,
                )
            }
            .expect("create dummy delete detour");
            let mut tx = Transaction::new();
            tx.disable(&entry.delete_detour).enable(&dummy_detour);
            unsafe { tx.commit(Threads::All) }.expect("swap delete detour to dummy target");
            entry.delete_detour = dummy_detour;
        }

        let delete_addr = dummy_delete as *const () as *mut u8;
        let orig_byte = unsafe { patch_first_byte(delete_addr, 0x90) };
        let restore = RestoreByte {
            addr: delete_addr,
            orig: orig_byte,
        };
        assert_ne!(orig_byte, 0x90);

        let err =
            crate::stop().expect_err("stop must fail while external patch sits on hook target");
        assert!(matches!(err, Error::HookRemoveFailed(_)));
        assert!(
            cb_dropped.load(Ordering::Acquire),
            "client callback must be dropped even when hook removal fails"
        );
        RENDER_STATE.with(|cell| {
            assert!(
                cell.0.borrow().is_none(),
                "current-thread GL session must be cleaned up when hook removal fails"
            );
        });
        assert!(!crate::is_installed());
        assert!(state::lifecycle_state() == state::LifecycleState::Stopping);
        assert!(matches!(
            crate::install(|_| {}),
            Err(Error::AlreadyInstalled)
        ));

        // Frames passing through the still-active swap hook skip the dropped callback and present once.
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 2);
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);

        // Once the external patch is removed, retrying stop() completes and allows reinstalling.
        drop(restore);
        crate::stop().expect("retry stop after external patch is removed");
        assert!(state::lifecycle_state() == state::LifecycleState::Idle);
        crate::install(|_| {}).expect("reinstall after clean stop");
        crate::stop().expect("final stop");
        drop(wnd);
    }

    #[test]
    fn init_captures_context_epoch_after_acquiring_lease() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");

        // Simulate a concurrent wglDeleteContext bumping CONTEXT_EPOCH between on_swap_buffers's
        // initial load and FrameSession::new acquiring ImGui's thread lease.
        *ON_PRESENTER_INIT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(|| {
            CONTEXT_EPOCH.fetch_add(1, Ordering::Release);
        }));

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        let (init_id_1, captured_epoch) = RENDER_STATE.with(|cell| {
            let slot = cell.0.borrow();
            let rs = slot.as_ref().expect("expected live RenderState");
            (rs.init_id, rs.ctx_epoch)
        });
        assert_eq!(captured_epoch, CONTEXT_EPOCH.load(Ordering::Acquire));

        // Next frame must reuse the same presenter instead of dropping & leaking it.
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        let init_id_2 = RENDER_STATE.with(|cell| {
            cell.0
                .borrow()
                .as_ref()
                .expect("expected live RenderState")
                .init_id
        });
        assert_eq!(init_id_2, init_id_1);

        crate::stop().expect("stop hook");
        drop(wnd);
    }

    #[test]
    fn failed_presenter_init_wakes_conflicting_thread_without_hijacking_tracking() {
        let _guard = test_guard();
        let wnd_a = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("install OpenGL hook");

        let b_ready = Arc::new(AtomicBool::new(false));
        let b_go_conflict = Arc::new(AtomicBool::new(false));
        let b_conflicted = Arc::new(AtomicBool::new(false));
        let b_go_retry = Arc::new(AtomicBool::new(false));

        let b_ready_bg = Arc::clone(&b_ready);
        let b_go_conflict_bg = Arc::clone(&b_go_conflict);
        let b_conflicted_bg = Arc::clone(&b_conflicted);
        let b_go_retry_bg = Arc::clone(&b_go_retry);

        let thread_b = std::thread::spawn(move || {
            let wnd_b = TestGlContext::new(320, 240);
            let gl_b = load_gl_context().expect("load GL B");
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            b_ready_bg.store(true, Ordering::Release);

            // 1) Swap while Thread A holds ImGui's lease inside OpenGlPresenter::new.
            wait_until(
                || b_go_conflict_bg.load(Ordering::Acquire),
                "thread A to enter presenter init",
            );
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_some()));
            assert_eq!(
                TRACKED_HGLRC.load(Ordering::Acquire),
                0,
                "ContextThreadConflict must not claim TRACKED_HGLRC"
            );
            b_conflicted_bg.store(true, Ordering::Release);

            // 2) After Thread A's presenter init fails and releases ImGui, Thread B must recover.
            wait_until(|| b_go_retry_bg.load(Ordering::Acquire), "thread B retry");
            clear_default_framebuffer(&gl_b, 320, 240);
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            FAILED_INIT.with(|f| assert!(f.get().is_none()));
            drop(gl_b);
            drop(wnd_b);
        });

        wait_until(|| b_ready.load(Ordering::Acquire), "thread B ready");

        let go_conflict = Arc::clone(&b_go_conflict);
        let conflicted = Arc::clone(&b_conflicted);
        *ON_PRESENTER_INIT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            go_conflict.store(true, Ordering::Release);
            wait_until(
                || conflicted.load(Ordering::Acquire),
                "thread B conflict attempt",
            );
        }));

        // Thread A acquires ImGui's lease, lets Thread B conflict, then fails presenter init.
        FORCE_INIT_FAILURE.store(true, Ordering::Release);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        FORCE_INIT_FAILURE.store(false, Ordering::Release);
        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            0,
            "failed presenter init must not occupy the live TRACKED_HGLRC slot"
        );

        let b_drawn = spy.watch_pixel(240, 60, 50, is_green);
        b_go_retry.store(true, Ordering::Release);
        thread_b.join().expect("join thread B");

        assert!(
            b_drawn.load(Ordering::Acquire),
            "thread B must wake up and render after thread A's failed presenter init releases ImGui"
        );
        assert_eq!(cb_calls.load(Ordering::Acquire), 1);

        crate::stop().expect("stop hook");
        drop(wnd_a);
    }

    #[test]
    fn two_failing_contexts_do_not_ping_pong_retries() {
        let _guard = test_guard();
        let wnd_a = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|_ctx| {}).expect("install OpenGL hook");
        FORCE_INIT_FAILURE.store(true, Ordering::Release);

        let b_ready = Arc::new(AtomicBool::new(false));
        let b_turn = Arc::new(AtomicUsize::new(0));
        let b_done = Arc::new(AtomicUsize::new(0));
        let b_ready_bg = Arc::clone(&b_ready);
        let b_turn_bg = Arc::clone(&b_turn);
        let b_done_bg = Arc::clone(&b_done);

        let thread_b = std::thread::spawn(move || {
            let wnd_b = TestGlContext::new(160, 120);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            b_ready_bg.store(true, Ordering::Release);
            for step in 1..=3 {
                wait_until(
                    || b_turn_bg.load(Ordering::Acquire) >= step,
                    "thread B step",
                );
                assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
                b_done_bg.store(step, Ordering::Release);
            }
        });

        // Wait for TestGlContext::new's bootstrap wglDeleteContext(temp_rc) before starting the loop.
        wait_until(|| b_ready.load(Ordering::Acquire), "thread B ready");
        let retry_start = RETRY_EPOCH.load(Ordering::Acquire);

        for step in 1..=3 {
            assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
            b_turn.store(step, Ordering::Release);
            wait_until(|| b_done.load(Ordering::Acquire) >= step, "thread B done");
        }

        thread_b.join().expect("join thread B");
        FORCE_INIT_FAILURE.store(false, Ordering::Release);

        assert_eq!(
            RETRY_EPOCH.load(Ordering::Acquire),
            retry_start + 2,
            "each failing context must fail once without waking the other on subsequent frames"
        );
        assert_eq!(spy.calls(), 6);

        crate::stop().expect("stop hook");
        drop(wnd_a);
    }

    #[test]
    fn wgl_delete_context_preserves_tracking_on_failure_and_recycled_handle_race() {
        let _guard = test_guard();
        let primary = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        // Chained inner detour on wglDeleteContext to simulate another thread recycling the freed
        // handle and writing TRACKED_HGLRC right after real wglDeleteContext succeeds.
        static INNER_DELETE_ORIG: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
        static SIMULATE_RECYCLE_FOR: AtomicUsize = AtomicUsize::new(0);
        // Mesa (CI) deletes a context current on another thread instead of failing: force it.
        static SIMULATE_DELETE_FAILURE: AtomicBool = AtomicBool::new(false);
        unsafe extern "system" fn inner_delete_spy(hglrc: *mut c_void) -> BOOL {
            if SIMULATE_DELETE_FAILURE.load(Ordering::Acquire) {
                return 0;
            }
            let orig_ptr = INNER_DELETE_ORIG.load(Ordering::Acquire);
            let orig: WglDeleteContextFn = unsafe { std::mem::transmute(orig_ptr) };
            let res = unsafe { orig(hglrc) };
            let target = SIMULATE_RECYCLE_FOR.load(Ordering::Acquire);
            if res != 0 && target != 0 && hglrc as usize == target {
                TRACKED_HGLRC.store(target, Ordering::Release);
            }
            res
        }

        // Clear any cached hook entry so inner_delete_spy chains strictly underneath render-bridge.
        {
            let mut active = ACTIVE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
            clear_hook_entry(&mut active);
        }

        let delete_target = resolve_wgl_symbols()
            .expect("opengl32.dll!wglDeleteContext")
            .delete_context;
        let inner_detour = unsafe {
            TypedDetour::<WglDeleteContextFn>::new(
                delete_target,
                inner_delete_spy as WglDeleteContextFn,
            )
        }
        .expect("create inner delete spy");
        INNER_DELETE_ORIG.store(
            unsafe { inner_detour.trampoline() } as usize as *mut c_void,
            Ordering::Release,
        );
        {
            let mut tx = Transaction::new();
            tx.enable(&inner_detour);
            unsafe { tx.commit(Threads::All) }.expect("enable inner delete spy");
        }
        struct InnerDeleteGuard(TypedDetour<WglDeleteContextFn>);
        impl Drop for InnerDeleteGuard {
            fn drop(&mut self) {
                SIMULATE_RECYCLE_FOR.store(0, Ordering::Release);
                SIMULATE_DELETE_FAILURE.store(false, Ordering::Release);
                let _ = crate::stop();
                {
                    let mut active = ACTIVE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
                    clear_hook_entry(&mut active);
                }
                let mut tx = Transaction::new();
                tx.disable(&self.0);
                let _ = unsafe { tx.commit(Threads::All) };
                INNER_DELETE_ORIG.store(std::ptr::null_mut(), Ordering::Release);
            }
        }
        let _inner_guard = InnerDeleteGuard(inner_detour);

        crate::install(|_ctx| {}).expect("install OpenGL hook");
        assert_ne!(spy.call_wgl_swap(primary.hdc), 0);

        let live_hglrc = primary.hglrc as usize;
        assert_eq!(TRACKED_HGLRC.load(Ordering::Acquire), live_hglrc);
        let ctx_epoch_before = CONTEXT_EPOCH.load(Ordering::Acquire);

        // 1) Failed wglDeleteContext (context is still current on main thread) must restore TRACKED_HGLRC.
        SIMULATE_DELETE_FAILURE.store(true, Ordering::Release);
        std::thread::spawn(move || unsafe {
            assert_eq!(
                wglDeleteContext(live_hglrc as *mut c_void),
                0,
                "deleting a context current on another thread must fail"
            );
        })
        .join()
        .expect("join failing deleter");
        SIMULATE_DELETE_FAILURE.store(false, Ordering::Release);
        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            live_hglrc,
            "failed wglDeleteContext must restore TRACKED_HGLRC"
        );
        assert_eq!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            ctx_epoch_before,
            "failed wglDeleteContext must not bump CONTEXT_EPOCH"
        );

        // 2) ABA race: an untracked handle deleted after its prior owner exited must not clobber
        // a newly recycled TRACKED_HGLRC written right after original(hglrc) frees the handle.
        let aux_hglrc = unsafe {
            let rc = wglCreateContext(primary.hdc);
            assert!(!rc.is_null());
            rc
        };
        assert_ne!(aux_hglrc as usize, live_hglrc);
        let ctx_epoch_before_aba = CONTEXT_EPOCH.load(Ordering::Acquire);
        SIMULATE_RECYCLE_FOR.store(aux_hglrc as usize, Ordering::Release);
        assert_ne!(unsafe { wglDeleteContext(aux_hglrc) }, 0);
        SIMULATE_RECYCLE_FOR.store(0, Ordering::Release);

        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            aux_hglrc as usize,
            "wglDeleteContext must not clobber a recycled TRACKED_HGLRC acquired after original()"
        );
        assert_eq!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            ctx_epoch_before_aba,
            "untracked wglDeleteContext must not bump CONTEXT_EPOCH for a recycled handle"
        );

        // Restore live_hglrc before teardown.
        TRACKED_HGLRC.store(live_hglrc, Ordering::Release);
        crate::stop().expect("stop hook");
        drop(primary);
    }

    #[test]
    fn failed_context_recovers_after_cross_thread_delete_while_another_context_is_tracked() {
        let _guard = test_guard();
        let mut wnd_a = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("install OpenGL hook");

        // 1) Main thread fails presenter init on wnd_a -> caches FailedInit::ContextError.
        FORCE_INIT_FAILURE.store(true, Ordering::Release);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        FORCE_INIT_FAILURE.store(false, Ordering::Release);
        FAILED_INIT.with(|f| assert!(matches!(f.get(), Some(FailedInit::ContextError { .. }))));

        // 2) Thread B initializes cleanly on wnd_b and owns TRACKED_HGLRC.
        let b_ready = Arc::new(AtomicBool::new(false));
        let b_exit = Arc::new(AtomicBool::new(false));
        let b_ready_bg = Arc::clone(&b_ready);
        let b_exit_bg = Arc::clone(&b_exit);
        let thread_b = std::thread::spawn(move || {
            let wnd_b = TestGlContext::new(200, 150);
            let wgl_swap_buffers = wgl_swap_buffers_fn();
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            let tracked = wnd_b.hglrc as usize;
            assert_eq!(TRACKED_HGLRC.load(Ordering::Acquire), tracked);
            b_ready_bg.store(true, Ordering::Release);
            wait_until(|| b_exit_bg.load(Ordering::Acquire), "thread B exit");
            // Verify Thread B's presenter was never invalidated by deleting wnd_a.
            assert_ne!(unsafe { wgl_swap_buffers(wnd_b.hdc) }, 0);
            drop(wnd_b);
        });
        wait_until(|| b_ready.load(Ordering::Acquire), "thread B ready");

        let live_b = TRACKED_HGLRC.load(Ordering::Acquire);
        assert_ne!(live_b, 0);
        let ctx_epoch_before = CONTEXT_EPOCH.load(Ordering::Acquire);
        let delete_epoch_before = DELETE_EPOCH.load(Ordering::Acquire);

        // 3) Unbind wnd_a on main thread and delete its context from a third thread while Thread B is live.
        let old_hglrc_a = wnd_a.hglrc as usize;
        unsafe {
            assert_ne!(
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut()),
                0
            );
        }
        std::thread::spawn(move || unsafe {
            assert_ne!(wglDeleteContext(old_hglrc_a as *mut c_void), 0);
        })
        .join()
        .expect("join deleter of wnd_a");

        assert_eq!(
            TRACKED_HGLRC.load(Ordering::Acquire),
            live_b,
            "deleting failed wnd_a must not disturb Thread B's live TRACKED_HGLRC"
        );
        assert_eq!(
            CONTEXT_EPOCH.load(Ordering::Acquire),
            ctx_epoch_before,
            "deleting failed wnd_a must not bump CONTEXT_EPOCH"
        );
        assert_ne!(
            DELETE_EPOCH.load(Ordering::Acquire),
            delete_epoch_before,
            "deleting failed wnd_a must bump DELETE_EPOCH"
        );

        // 4) Thread B exits (releasing ImGui); main recreates wnd_a's context and forces FAILED_INIT
        // to carry the new handle value to deterministically test handle reuse recovery.
        b_exit.store(true, Ordering::Release);
        thread_b.join().expect("join thread B");

        let new_hglrc_a = unsafe {
            let rc = wglCreateContext(wnd_a.hdc);
            assert!(!rc.is_null());
            assert_ne!(wglMakeCurrent(wnd_a.hdc, rc), 0);
            rc
        };
        wnd_a.hglrc = new_hglrc_a;
        FAILED_INIT.with(|f| {
            if let Some(FailedInit::ContextError {
                generation,
                delete_epoch,
                ..
            }) = f.get()
            {
                f.set(Some(FailedInit::ContextError {
                    generation,
                    delete_epoch,
                    hglrc: new_hglrc_a as usize,
                }));
            }
        });

        let gl_a = load_gl_context().expect("load recreated GL A");
        let drawn_a = spy.watch_pixel(240, 60, 50, is_green);
        clear_default_framebuffer(&gl_a, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_a.hdc), 0);
        assert!(
            drawn_a.load(Ordering::Acquire),
            "main thread must recover after cross-thread delete bumped DELETE_EPOCH"
        );
        FAILED_INIT.with(|f| assert!(f.get().is_none()));
        assert_eq!(cb_calls.load(Ordering::Acquire), 3);

        crate::stop().expect("stop hook");
        drop(gl_a);
        drop(wnd_a);
    }

    struct ThreadStopGuard {
        flags: Vec<Arc<AtomicBool>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ThreadStopGuard {
        fn new(flags: Vec<Arc<AtomicBool>>, handle: std::thread::JoinHandle<()>) -> Self {
            Self {
                flags,
                handle: Some(handle),
            }
        }

        fn join(mut self) {
            for flag in &self.flags {
                flag.store(true, Ordering::Release);
            }
            if let Some(handle) = self.handle.take() {
                handle.join().expect("join test render thread");
            }
        }
    }

    impl Drop for ThreadStopGuard {
        fn drop(&mut self) {
            for flag in &self.flags {
                flag.store(true, Ordering::Release);
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn cross_thread_stop_frees_resources_on_render_thread_and_allows_handoff() {
        let _guard = test_guard();
        let spy = SwapBuffersSpy::install();

        let pause_render_a = Arc::new(AtomicBool::new(false));
        let pause_render_a_bg = Arc::clone(&pause_render_a);
        let a_paused = Arc::new(AtomicBool::new(false));
        let a_paused_bg = Arc::clone(&a_paused);
        let stop_render_a = Arc::new(AtomicBool::new(false));
        let stop_render_a_bg = Arc::clone(&stop_render_a);
        let a_swaps = Arc::new(AtomicUsize::new(0));
        let a_swaps_bg = Arc::clone(&a_swaps);
        let a_cleared_after_stop = Arc::new(AtomicBool::new(false));
        let a_cleared_bg = Arc::clone(&a_cleared_after_stop);
        let check_a_cleared = Arc::new(AtomicBool::new(false));
        let check_a_bg = Arc::clone(&check_a_cleared);

        let thread_a = ThreadStopGuard::new(
            vec![Arc::clone(&pause_render_a), Arc::clone(&stop_render_a)],
            std::thread::spawn(move || {
                let wnd = TestGlContext::new(320, 240);
                let gl = load_gl_context().expect("load GL A");
                let wgl_swap_buffers = wgl_swap_buffers_fn();
                while !pause_render_a_bg.load(Ordering::Acquire) {
                    clear_default_framebuffer(&gl, 320, 240);
                    assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
                    assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
                    a_swaps_bg.fetch_add(1, Ordering::AcqRel);
                    if check_a_bg.load(Ordering::Acquire) {
                        let is_none = RENDER_STATE.with(|cell| cell.0.borrow().is_none());
                        a_cleared_bg.store(is_none, Ordering::Release);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                a_paused_bg.store(true, Ordering::Release);
                wait_until(|| stop_render_a_bg.load(Ordering::Acquire), "thread A exit");
                drop(gl);
                drop(wnd);
            }),
        );

        wait_until(|| a_swaps.load(Ordering::Acquire) >= 2, "thread A swaps");

        let cb1_calls = Arc::new(AtomicUsize::new(0));
        let cb1_counter = Arc::clone(&cb1_calls);
        crate::install(move |ctx| {
            cb1_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install 1");

        wait_until(|| cb1_calls.load(Ordering::Acquire) >= 3, "cb1 frames");
        assert!(has_live_session());

        // Cross-thread stop must destroy GL/ImGui on thread A, disable hooks, and clear ACTIVE_HOOK.
        crate::stop().expect("cross-thread stop");
        assert!(!crate::is_installed());
        assert!(state::lifecycle_state() == state::LifecycleState::Idle);
        assert!(ACTIVE_HOOK.lock().unwrap().is_none());
        assert_eq!(HOOK_IN_FLIGHT.load(Ordering::Acquire), 0);
        assert!(!has_live_session());

        // Thread A continues presenting cleanly with RENDER_STATE already freed and callback stopped.
        let cb1_at_stop = cb1_calls.load(Ordering::Acquire);
        let swaps_at_stop = a_swaps.load(Ordering::Acquire);
        check_a_cleared.store(true, Ordering::Release);
        wait_until(
            || a_swaps.load(Ordering::Acquire) >= swaps_at_stop + 4,
            "post-stop swaps on thread A",
        );
        assert!(
            a_cleared_after_stop.load(Ordering::Acquire),
            "render thread A must have destroyed its RenderState during stop()"
        );
        assert_eq!(cb1_calls.load(Ordering::Acquire), cb1_at_stop);

        // Pause thread A's loop while keeping thread A ALIVE (and its GL context intact),
        // then reinstall and render on main thread to prove thread A released ImGui's thread lease during stop().
        pause_render_a.store(true, Ordering::Release);
        wait_until(|| a_paused.load(Ordering::Acquire), "thread A paused");

        let wnd_b = TestGlContext::new(320, 240);
        let gl_b = load_gl_context().expect("load GL B");
        let cb2_calls = Arc::new(AtomicUsize::new(0));
        let cb2_counter = Arc::clone(&cb2_calls);
        crate::install(move |ctx| {
            cb2_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("reinstall 2");

        let drawn_b = spy.watch_pixel(240, 60, 50, is_green);
        clear_default_framebuffer(&gl_b, 320, 240);
        assert_ne!(spy.call_wgl_swap(wnd_b.hdc), 0);
        assert!(drawn_b.load(Ordering::Acquire));
        assert_eq!(cb2_calls.load(Ordering::Acquire), 1);

        crate::stop().expect("stop 2");
        thread_a.join();
        drop(gl_b);
        drop(wnd_b);
    }

    #[test]
    fn shutdown_timeout_disables_hooks_drops_callback_and_recovers_on_reinstall() {
        let _guard = test_guard();
        let spy = SwapBuffersSpy::install();
        set_test_shutdown_timeout(40);

        let cb1_dropped = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let flag = DropFlag(Arc::clone(&cb1_dropped));
        let cb1_calls = Arc::new(AtomicUsize::new(0));
        let cb1_counter = Arc::clone(&cb1_calls);

        crate::install(move |ctx| {
            let _ = &flag;
            cb1_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install 1");

        let a_rendered = Arc::new(AtomicBool::new(false));
        let a_resume = Arc::new(AtomicBool::new(false));
        let a_resumed_done = Arc::new(AtomicBool::new(false));
        let a_exit = Arc::new(AtomicBool::new(false));
        let a_rendered_bg = Arc::clone(&a_rendered);
        let a_resume_bg = Arc::clone(&a_resume);
        let a_resumed_done_bg = Arc::clone(&a_resumed_done);
        let a_exit_bg = Arc::clone(&a_exit);

        let thread_a = std::thread::spawn(move || {
            let wnd = TestGlContext::new(320, 240);
            let gl = load_gl_context().expect("load GL A");
            let wgl_swap_buffers = wgl_swap_buffers_fn();

            clear_default_framebuffer(&gl, 320, 240);
            assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
            a_rendered_bg.store(true, Ordering::Release);

            // Pause without presenting frames (simulates minimized / stopped window).
            wait_until(|| a_resume_bg.load(Ordering::Acquire), "thread A resume");
            clear_default_framebuffer(&gl, 320, 240);
            assert_ne!(unsafe { wgl_swap_buffers(wnd.hdc) }, 0);
            a_resumed_done_bg.store(true, Ordering::Release);

            wait_until(|| a_exit_bg.load(Ordering::Acquire), "thread A exit");
            drop(gl);
            drop(wnd);
        });
        let thread_a_guard =
            ThreadStopGuard::new(vec![Arc::clone(&a_resume), Arc::clone(&a_exit)], thread_a);

        wait_until(
            || a_rendered.load(Ordering::Acquire),
            "thread A initial frame",
        );
        assert_eq!(cb1_calls.load(Ordering::Acquire), 1);

        // Stop must time out rather than deadlock, still unhook, drop callback, and return to Idle.
        let err =
            crate::stop().expect_err("stop must time out when render thread stops presenting");
        assert!(
            matches!(err, Error::ShutdownTimeout),
            "unexpected error: {err:?}"
        );
        assert!(
            cb1_dropped.load(Ordering::Acquire),
            "callback must be dropped on timeout"
        );
        assert!(!crate::is_installed());
        assert!(state::lifecycle_state() == state::LifecycleState::Idle);
        assert!(ACTIVE_HOOK.lock().unwrap().is_none());
        assert_eq!(HOOK_IN_FLIGHT.load(Ordering::Acquire), 0);

        // Repeated stop while thread A still holds unfreed resources must stay ShutdownTimeout
        // so callers never falsely treat it as safe for FreeLibrary.
        let repeat_err = crate::stop().expect_err("repeated stop while session still live");
        assert!(
            matches!(repeat_err, Error::ShutdownTimeout),
            "unexpected repeated stop error: {repeat_err:?}"
        );

        // Reinstall + stop while thread A is still paused must also report ShutdownTimeout.
        crate::install(|_ctx| {}).expect("reinstall 2");
        let reinstall_stop_err =
            crate::stop().expect_err("stop while prior-generation session still live");
        assert!(
            matches!(reinstall_stop_err, Error::ShutdownTimeout),
            "unexpected reinstall stop error: {reinstall_stop_err:?}"
        );

        // Reinstall again and let thread A resume: it must drop stale gen-1 state and render cleanly.
        let cb3_calls = Arc::new(AtomicUsize::new(0));
        let cb3_counter = Arc::clone(&cb3_calls);
        crate::install(move |ctx| {
            cb3_counter.fetch_add(1, Ordering::AcqRel);
            ctx.canvas()
                .rect_filled([20.0, 20.0], [100.0, 80.0], Color::rgba8(0, 255, 0, 255));
        })
        .expect("reinstall 3");

        let drawn = spy.watch_pixel(240, 60, 50, is_green);
        a_resume.store(true, Ordering::Release);
        wait_until(
            || a_resumed_done.load(Ordering::Acquire),
            "thread A resumed swap complete",
        );
        assert_eq!(cb3_calls.load(Ordering::Acquire), 1);
        assert!(drawn.load(Ordering::Acquire));

        // Time out while thread A is parked on its gen-3 session, then let thread A exit while Idle:
        // a repeated stop() must now return Ok(()) once the session is finally released.
        assert!(matches!(crate::stop(), Err(Error::ShutdownTimeout)));
        assert!(has_live_session());
        thread_a_guard.join();
        assert!(!has_live_session());
        crate::stop().expect("repeated stop must succeed once stalled render thread exits");
    }

    #[test]
    fn render_thread_stop_cleans_up_own_session_after_shutdown_timeout() {
        let _guard = test_guard();
        let mut wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        crate::install(|ctx| {
            ctx.canvas()
                .rect_filled([10.0, 10.0], [50.0, 50.0], Color::rgba8(255, 0, 0, 255));
        })
        .expect("install OpenGL hook");
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(has_live_session());

        // Cross-thread stop times out while main (render) thread is blocked in join().
        set_test_shutdown_timeout(30);
        let stop_res = std::thread::spawn(crate::stop)
            .join()
            .expect("join stop thread");
        assert!(matches!(stop_res, Err(Error::ShutdownTimeout)));
        assert!(state::lifecycle_state() == state::LifecycleState::Idle);
        assert!(has_live_session());

        // Recreate context while unhooked, allocate host GL objects, simulate recycled HGLRC,
        // and keep WGL_GET_CURRENT_CONTEXT populated so idle cleanup must skip GL teardown explicitly.
        wnd.recreate_context();
        let gl = load_gl_context().expect("load recreated GL");
        let (host_buf1, host_buf2, host_tex) = unsafe {
            let b1 = gl.create_buffer().expect("host buf 1");
            let b2 = gl.create_buffer().expect("host buf 2");
            let tex = gl.create_texture().expect("host tex");
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(b1));
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(b2));
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            (b1, b2, tex)
        };
        RENDER_STATE.with(|cell| {
            let mut slot = cell.0.borrow_mut();
            slot.as_mut().expect("expected stale RenderState").hglrc = wnd.hglrc as usize;
        });
        let wgl_ctx = resolve_wgl_symbols()
            .expect("resolve WGL symbols")
            .get_current_context as usize as *mut c_void;
        WGL_GET_CURRENT_CONTEXT.store(wgl_ctx, Ordering::Release);

        // Calling stop() on the render thread itself while Idle must drop its stale session
        // without touching the recycled context's GL objects, and return Ok(()).
        let idle_stop = crate::stop();
        WGL_GET_CURRENT_CONTEXT.store(std::ptr::null_mut(), Ordering::Release);
        idle_stop.expect("render-thread stop after ShutdownTimeout must clean up and succeed");
        RENDER_STATE.with(|cell| assert!(cell.0.borrow().is_none()));
        assert!(!has_live_session());

        unsafe {
            assert!(
                gl.is_buffer(host_buf1),
                "host buffer 1 must survive idle stop cleanup"
            );
            assert!(
                gl.is_buffer(host_buf2),
                "host buffer 2 must survive idle stop cleanup"
            );
            assert!(
                gl.is_texture(host_tex),
                "host texture must survive idle stop cleanup"
            );
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.delete_buffer(host_buf1);
            gl.delete_buffer(host_buf2);
            gl.delete_texture(host_tex);
            assert_eq!(gl.get_error(), glow::NO_ERROR);
        }
        drop(gl);
        drop(wnd);
    }

    #[test]
    fn concurrent_install_and_stop_calls_are_serialized_without_duplicates() {
        let _guard = test_guard();
        let stop_render = Arc::new(AtomicBool::new(false));
        let stop_render_bg = Arc::clone(&stop_render);
        let swaps = Arc::new(AtomicUsize::new(0));
        let swaps_bg = Arc::clone(&swaps);

        let render_thread = ThreadStopGuard::new(
            vec![Arc::clone(&stop_render)],
            std::thread::spawn(move || {
                let wnd = TestGlContext::new(320, 240);
                let wgl_swap_buffers = wgl_swap_buffers_fn();
                while !stop_render_bg.load(Ordering::Acquire) {
                    // Frame pump only: Mesa (CI) returns FALSE when nothing was drawn.
                    unsafe { wgl_swap_buffers(wnd.hdc) };
                    swaps_bg.fetch_add(1, Ordering::AcqRel);
                    std::thread::sleep(Duration::from_millis(1));
                }
            }),
        );

        wait_until(|| swaps.load(Ordering::Acquire) >= 2, "render thread swaps");

        let barrier = Arc::new(std::sync::Barrier::new(6));
        let total_cb_calls = Arc::new(AtomicUsize::new(0));
        let mut installers = Vec::new();
        for _ in 0..6 {
            let b = Arc::clone(&barrier);
            let calls = Arc::clone(&total_cb_calls);
            installers.push(std::thread::spawn(move || {
                b.wait();
                crate::install(move |_ctx| {
                    calls.fetch_add(1, Ordering::AcqRel);
                })
            }));
        }

        let results: Vec<_> = installers.into_iter().map(|h| h.join().unwrap()).collect();
        let ok_count = results.iter().filter(|r| r.is_ok()).count();
        let already_count = results
            .iter()
            .filter(|r| matches!(r, Err(Error::AlreadyInstalled)))
            .count();
        assert_eq!(ok_count, 1, "exactly one concurrent install must succeed");
        assert_eq!(
            already_count, 5,
            "all other concurrent installs must get AlreadyInstalled"
        );
        assert!(crate::is_installed());

        wait_until(
            || total_cb_calls.load(Ordering::Acquire) >= 3,
            "callback invocations",
        );

        let stop_barrier = Arc::new(std::sync::Barrier::new(6));
        let mut stoppers = Vec::new();
        for _ in 0..6 {
            let b = Arc::clone(&stop_barrier);
            stoppers.push(std::thread::spawn(move || {
                b.wait();
                crate::stop()
            }));
        }
        for h in stoppers {
            h.join().unwrap().expect("concurrent stop must succeed");
        }
        assert!(!crate::is_installed());
        assert!(ACTIVE_HOOK.lock().unwrap().is_none());
        assert_eq!(HOOK_IN_FLIGHT.load(Ordering::Acquire), 0);

        render_thread.join();
    }

    #[test]
    fn stop_racing_presenter_init_destroys_session_before_returning() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let cb_calls = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&cb_calls);
        crate::install(move |_ctx| {
            cb_counter.fetch_add(1, Ordering::AcqRel);
        })
        .expect("install OpenGL hook");

        let in_init = Arc::new(AtomicBool::new(false));
        let in_init_hook = Arc::clone(&in_init);
        *ON_PRESENTER_INIT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            in_init_hook.store(true, Ordering::Release);
            // Wait until the external stop() transitions STATE to Stopping before finishing init.
            wait_until(
                || state::lifecycle_state() == state::LifecycleState::Stopping,
                "stop() to enter Stopping during presenter init",
            );
        }));

        let in_init_bg = Arc::clone(&in_init);
        let stopper = std::thread::spawn(move || {
            wait_until(
                || in_init_bg.load(Ordering::Acquire),
                "render thread inside init",
            );
            crate::stop()
        });

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        stopper
            .join()
            .expect("join stopper")
            .expect("stop racing presenter init must succeed cleanly");

        assert_eq!(
            cb_calls.load(Ordering::Acquire),
            0,
            "callback must not run once Stopping"
        );
        RENDER_STATE.with(|cell| {
            assert!(
                cell.0.borrow().is_none(),
                "mid-init RenderState must be destroyed on the render thread"
            );
        });
        assert!(!has_live_session());
        assert!(ACTIVE_HOOK.lock().unwrap().is_none());
        drop(wnd);
    }

    #[test]
    fn callback_panic_during_stop_still_destroys_session_and_wakes_stopper() {
        let _guard = test_guard();
        let wnd = TestGlContext::new(320, 240);
        let spy = SwapBuffersSpy::install();

        let in_cb = Arc::new(AtomicBool::new(false));
        let in_cb_flag = Arc::clone(&in_cb);
        crate::install(move |_ctx| {
            in_cb_flag.store(true, Ordering::Release);
            wait_until(
                || state::lifecycle_state() == state::LifecycleState::Stopping,
                "stop() to enter Stopping during callback",
            );
            panic!("simulated callback panic while Stopping");
        })
        .expect("install OpenGL hook");

        let in_cb_bg = Arc::clone(&in_cb);
        let stopper = std::thread::spawn(move || {
            wait_until(
                || in_cb_bg.load(Ordering::Acquire),
                "render thread inside callback",
            );
            crate::stop()
        });

        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(spy.calls(), 1);
        stopper
            .join()
            .expect("join stopper")
            .expect("stop must wake and succeed even when in-flight callback panics");

        RENDER_STATE.with(|cell| {
            assert!(
                cell.0.borrow().is_none(),
                "session must be destroyed on render thread after callback panic during Stopping"
            );
        });
        assert!(!has_live_session());
        assert!(ACTIVE_HOOK.lock().unwrap().is_none());
        drop(wnd);
    }

    #[test]
    fn menu_input_capture_key_toggle_cursor_and_wndproc_restore() {
        use std::sync::atomic::AtomicIsize;
        use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_INSERT, VK_SHIFT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, GWLP_WNDPROC, GetCursor, GetWindowLongPtrW, HTCAPTION, HTCLIENT,
            IDC_IBEAM, LoadCursorW, SendMessageW, SetCursor, SetWindowLongPtrW, WM_CHAR, WM_INPUT,
            WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
            WM_MOUSEWHEEL, WM_SETCURSOR,
        };

        #[derive(Default)]
        struct HostCounts {
            wm_input: AtomicUsize,
            mouse: AtomicUsize,
            key: AtomicUsize,
            chars: AtomicUsize,
            set_cursor: AtomicUsize,
        }

        static HOST_COUNTS: HostCounts = HostCounts {
            wm_input: AtomicUsize::new(0),
            mouse: AtomicUsize::new(0),
            key: AtomicUsize::new(0),
            chars: AtomicUsize::new(0),
            set_cursor: AtomicUsize::new(0),
        };
        static HOST_NEXT_PROC: AtomicIsize = AtomicIsize::new(0);

        unsafe extern "system" fn counting_host_wndproc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_INPUT => {
                    HOST_COUNTS.wm_input.fetch_add(1, Ordering::AcqRel);
                    return 0;
                }
                WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    HOST_COUNTS.mouse.fetch_add(1, Ordering::AcqRel);
                }
                WM_KEYDOWN | WM_KEYUP => {
                    HOST_COUNTS.key.fetch_add(1, Ordering::AcqRel);
                }
                WM_CHAR => {
                    HOST_COUNTS.chars.fetch_add(1, Ordering::AcqRel);
                }
                WM_SETCURSOR => {
                    HOST_COUNTS.set_cursor.fetch_add(1, Ordering::AcqRel);
                    // Simulate a game hiding the cursor on WM_SETCURSOR.
                    unsafe { SetCursor(std::ptr::null_mut()) };
                    return 1;
                }
                _ => {}
            }
            let _ = HOST_NEXT_PROC.load(Ordering::Acquire);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let _guard = test_guard();
        HOST_COUNTS.wm_input.store(0, Ordering::Release);
        HOST_COUNTS.mouse.store(0, Ordering::Release);
        HOST_COUNTS.key.store(0, Ordering::Release);
        HOST_COUNTS.chars.store(0, Ordering::Release);
        HOST_COUNTS.set_cursor.store(0, Ordering::Release);

        let wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active WGL context");
        let host_proc_addr = counting_host_wndproc as *const () as usize as isize;
        let prev = unsafe { SetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC, host_proc_addr) };
        HOST_NEXT_PROC.store(prev, Ordering::Release);

        let spy = SwapBuffersSpy::install();

        let button_clicks = Arc::new(AtomicUsize::new(0));
        let button_clicks_cb = Arc::clone(&button_clicks);
        let button_center = Arc::new(Mutex::new([0.0f32; 2]));
        let button_center_cb = Arc::clone(&button_center);
        let input_center = Arc::new(Mutex::new([0.0f32; 2]));
        let input_center_cb = Arc::clone(&input_center);
        let typed_text = Arc::new(Mutex::new(String::new()));
        let typed_text_cb = Arc::clone(&typed_text);
        let seen_keys = Arc::new(Mutex::new(Vec::<crate::KeyEvent>::new()));
        let seen_keys_cb = Arc::clone(&seen_keys);
        let menu_open_flag = Arc::new(AtomicBool::new(false));
        let menu_open_cb = Arc::clone(&menu_open_flag);
        let last_wheel_h = Arc::new(Mutex::new(0.0f32));
        let last_wheel_h_cb = Arc::clone(&last_wheel_h);
        let left_mouse_down = Arc::new(AtomicBool::new(false));
        let left_mouse_down_cb = Arc::clone(&left_mouse_down);

        let mut menu_open = false;
        crate::install(move |ctx| {
            let mut keys = seen_keys_cb.lock().unwrap();
            for &ev in ctx.key_events() {
                keys.push(ev);
                if ev.key == crate::KeyCode::INSERT && ev.pressed && !ev.repeat {
                    menu_open = !menu_open;
                }
            }
            drop(keys);
            menu_open_cb.store(menu_open, Ordering::Release);

            // Always draw a bright blue canvas background rectangle.
            ctx.canvas()
                .rect_filled([10.0, 10.0], [260.0, 200.0], Color::rgba8(0, 0, 255, 255));

            if menu_open {
                let mut text = typed_text_cb.lock().unwrap();
                ctx.menu(|ui| {
                    let wheel_h = ui.io().mouse_wheel_h();
                    if wheel_h != 0.0 {
                        *last_wheel_h_cb.lock().unwrap() = wheel_h;
                    }
                    left_mouse_down_cb.store(
                        ui.is_mouse_down(dear_imgui_rs::MouseButton::Left),
                        Ordering::Release,
                    );
                    ui.window("REN-6 Menu")
                        .position([20.0, 20.0], dear_imgui_rs::Condition::Always)
                        .size([220.0, 160.0], dear_imgui_rs::Condition::Always)
                        .build(|| {
                            if ui.button("Click Me") {
                                button_clicks_cb.fetch_add(1, Ordering::AcqRel);
                            }
                            let bmin = ui.item_rect_min();
                            let bmax = ui.item_rect_max();
                            *button_center_cb.lock().unwrap() =
                                [(bmin[0] + bmax[0]) * 0.5, (bmin[1] + bmax[1]) * 0.5];

                            ui.input_text("Name", &mut text).build();
                            let imin = ui.item_rect_min();
                            let imax = ui.item_rect_max();
                            *input_center_cb.lock().unwrap() =
                                [(imin[0] + imax[0]) * 0.5, (imin[1] + imax[1]) * 0.5];
                        });
                });
            }
        })
        .expect("install OpenGL hook");

        let make_lparam = |x: i16, y: i16| -> LPARAM {
            ((u32::from(x as u16)) | (u32::from(y as u16) << 16)) as LPARAM
        };

        // Frame 1 (menu closed): subclasses host HWND once.
        let [w, h] = wnd.client_size();
        clear_default_framebuffer(&gl, w as i32, h as i32);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC) },
            crate::input::detour_addr_for_test()
        );
        assert_eq!(crate::input::tracked_hwnd_for_test(), wnd.hwnd as usize);

        // Menu closed: all messages pass straight through to host WndProc.
        unsafe {
            SendMessageW(wnd.hwnd, WM_INPUT, 0, 0);
            SendMessageW(wnd.hwnd, WM_MOUSEMOVE, 0, make_lparam(40, 40));
            SendMessageW(wnd.hwnd, WM_LBUTTONDOWN, 1, make_lparam(40, 40));
            SendMessageW(wnd.hwnd, WM_LBUTTONUP, 0, make_lparam(40, 40));
            SendMessageW(wnd.hwnd, WM_MOUSEWHEEL, (120i16 as u16 as usize) << 16, 0);
            SendMessageW(wnd.hwnd, WM_MOUSEHWHEEL, (120i16 as u16 as usize) << 16, 0);
            SendMessageW(wnd.hwnd, WM_KEYDOWN, b'A' as usize, 0);
            SendMessageW(wnd.hwnd, WM_CHAR, b'a' as usize, 0);
            SendMessageW(wnd.hwnd, WM_KEYUP, b'A' as usize, 0);
            SendMessageW(wnd.hwnd, WM_SETCURSOR, wnd.hwnd as usize, HTCLIENT as isize);
        }
        assert_eq!(HOST_COUNTS.wm_input.load(Ordering::Acquire), 1);
        assert_eq!(HOST_COUNTS.mouse.load(Ordering::Acquire), 5);
        assert_eq!(HOST_COUNTS.key.load(Ordering::Acquire), 2);
        assert_eq!(HOST_COUNTS.chars.load(Ordering::Acquire), 1);
        assert_eq!(HOST_COUNTS.set_cursor.load(Ordering::Acquire), 1);

        // Send Right Shift (scancode 0x36) + INSERT press and repeat -> delivered via key_events().
        unsafe {
            SendMessageW(
                wnd.hwnd,
                WM_KEYDOWN,
                usize::from(VK_SHIFT),
                (0x36 << 16) as isize,
            );
            SendMessageW(wnd.hwnd, WM_KEYDOWN, usize::from(VK_INSERT), 0);
            SendMessageW(wnd.hwnd, WM_KEYDOWN, usize::from(VK_INSERT), 1isize << 30);
        }

        // Frame 2: client sees key_events, opens menu, and renders menu above blue canvas rect.
        let menu_covered_blue = spy.watch_pixel(h as i32, 120, 100, |px| px[2] < 120);
        clear_default_framebuffer(&gl, w as i32, h as i32);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        spy.clear_on_call();
        assert!(menu_open_flag.load(Ordering::Acquire));
        assert!(crate::input::is_menu_open());
        assert!(
            menu_covered_blue.load(Ordering::Acquire),
            "menu window should draw above blue canvas rect"
        );

        {
            let keys = seen_keys.lock().unwrap();
            assert!(keys.contains(&crate::KeyEvent {
                key: crate::KeyCode::RSHIFT,
                pressed: true,
                repeat: false,
            }));
            assert!(keys.contains(&crate::KeyEvent {
                key: crate::KeyCode::INSERT,
                pressed: true,
                repeat: false,
            }));
            assert!(keys.contains(&crate::KeyEvent {
                key: crate::KeyCode::INSERT,
                pressed: true,
                repeat: true,
            }));
        }

        // Snapshot host counters now that menu is open.
        let before_input = HOST_COUNTS.wm_input.load(Ordering::Acquire);
        let before_mouse = HOST_COUNTS.mouse.load(Ordering::Acquire);
        let before_set_cursor = HOST_COUNTS.set_cursor.load(Ordering::Acquire);

        // Menu open: WM_INPUT, mouse, and WM_SETCURSOR(HTCLIENT) are blocked from host.
        let [bx, by] = *button_center.lock().unwrap();
        let btn_lp = make_lparam(bx as i16, by as i16);
        unsafe {
            SendMessageW(wnd.hwnd, WM_INPUT, 0, 0);
            SendMessageW(wnd.hwnd, WM_MOUSEMOVE, 0, btn_lp);
            SendMessageW(wnd.hwnd, WM_MOUSEWHEEL, (120i16 as u16 as usize) << 16, 0);
            // Positive Win32 WM_MOUSEHWHEEL (tilt right) must map to negative ImGui horizontal wheel.
            SendMessageW(wnd.hwnd, WM_MOUSEHWHEEL, (120i16 as u16 as usize) << 16, 0);
            let cur_res =
                SendMessageW(wnd.hwnd, WM_SETCURSOR, wnd.hwnd as usize, HTCLIENT as isize);
            assert_eq!(cur_res, 1);
            assert!(
                !GetCursor().is_null(),
                "WM_SETCURSOR must set a visible OS cursor"
            );
        }
        // Hover frame updates MousePos; ImGui trickles the subsequent wheel events to the next frame.
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(
            (*last_wheel_h.lock().unwrap() - -1.0).abs() < 1e-4,
            "WM_MOUSEHWHEEL +WHEEL_DELTA must invert sign for Dear ImGui"
        );
        unsafe {
            SendMessageW(wnd.hwnd, WM_LBUTTONDOWN, 1, btn_lp);
            SendMessageW(wnd.hwnd, WM_LBUTTONUP, 0, btn_lp);
        }
        assert_eq!(HOST_COUNTS.wm_input.load(Ordering::Acquire), before_input);
        assert_eq!(HOST_COUNTS.mouse.load(Ordering::Acquire), before_mouse);
        assert_eq!(
            HOST_COUNTS.set_cursor.load(Ordering::Acquire),
            before_set_cursor
        );

        // Non-client WM_SETCURSOR still passes through to host.
        unsafe {
            SendMessageW(
                wnd.hwnd,
                WM_SETCURSOR,
                wnd.hwnd as usize,
                HTCAPTION as isize,
            );
        }
        assert_eq!(
            HOST_COUNTS.set_cursor.load(Ordering::Acquire),
            before_set_cursor + 1
        );

        // Run frames so ImGui processes button down+up trickle events and fires the button.
        for _ in 0..3 {
            assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        }
        assert_eq!(button_clicks.load(Ordering::Acquire), 1);

        // Simulate releasing LMB outside the window (no WM_LBUTTONUP, next WM_MOUSEMOVE lacks MK_LBUTTON).
        let neutral_lp = make_lparam(5, 5);
        unsafe {
            SendMessageW(wnd.hwnd, WM_LBUTTONDOWN, 1, neutral_lp);
        }
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(left_mouse_down.load(Ordering::Acquire));
        unsafe {
            SendMessageW(wnd.hwnd, WM_MOUSEMOVE, 0, neutral_lp);
        }
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(
            !left_mouse_down.load(Ordering::Acquire),
            "WM_MOUSEMOVE without MK_LBUTTON must release stuck mouse button"
        );

        // Hover and click the InputText so ImGui captures keyboard and requests I-beam cursor.
        let [ix, iy] = *input_center.lock().unwrap();
        let inp_lp = make_lparam(ix as i16, iy as i16);
        unsafe {
            SendMessageW(wnd.hwnd, WM_MOUSEMOVE, 0, inp_lp);
        }
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        unsafe {
            SendMessageW(wnd.hwnd, WM_LBUTTONDOWN, 1, inp_lp);
            SendMessageW(wnd.hwnd, WM_LBUTTONUP, 0, inp_lp);
        }
        for _ in 0..3 {
            assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        }
        assert!(crate::input::want_capture_keyboard());

        // Hovering InputText maps WM_SETCURSOR(HTCLIENT) to IDC_IBEAM.
        unsafe {
            let cur_res =
                SendMessageW(wnd.hwnd, WM_SETCURSOR, wnd.hwnd as usize, HTCLIENT as isize);
            assert_eq!(cur_res, 1);
            assert_eq!(GetCursor(), LoadCursorW(std::ptr::null_mut(), IDC_IBEAM));
        }

        // Type "Hi" into InputText: host must not receive WM_KEYDOWN/UP/WM_CHAR.
        let before_key = HOST_COUNTS.key.load(Ordering::Acquire);
        let before_chars = HOST_COUNTS.chars.load(Ordering::Acquire);
        unsafe {
            SendMessageW(wnd.hwnd, WM_KEYDOWN, b'H' as usize, 0);
            SendMessageW(wnd.hwnd, WM_CHAR, b'H' as usize, 0);
            SendMessageW(wnd.hwnd, WM_KEYUP, b'H' as usize, 0);
            SendMessageW(wnd.hwnd, WM_KEYDOWN, b'I' as usize, 0);
            SendMessageW(wnd.hwnd, WM_CHAR, b'i' as usize, 0);
            SendMessageW(wnd.hwnd, WM_KEYUP, b'I' as usize, 0);
        }
        assert_eq!(HOST_COUNTS.key.load(Ordering::Acquire), before_key);
        assert_eq!(HOST_COUNTS.chars.load(Ordering::Acquire), before_chars);
        for _ in 0..3 {
            assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        }
        assert_eq!(*typed_text.lock().unwrap(), "Hi");

        // Pressing INSERT even while ImGui captures keyboard still reaches key_events() to close the menu.
        unsafe {
            SendMessageW(wnd.hwnd, WM_KEYDOWN, usize::from(VK_INSERT), 0);
        }
        assert_eq!(HOST_COUNTS.key.load(Ordering::Acquire), before_key);
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert!(!menu_open_flag.load(Ordering::Acquire));
        assert!(!crate::input::is_menu_open());

        // Menu closed again: WM_INPUT, mouse, key, WM_SETCURSOR immediately pass through to host.
        let after_close_input = HOST_COUNTS.wm_input.load(Ordering::Acquire);
        let after_close_mouse = HOST_COUNTS.mouse.load(Ordering::Acquire);
        let after_close_key = HOST_COUNTS.key.load(Ordering::Acquire);
        let after_close_cursor = HOST_COUNTS.set_cursor.load(Ordering::Acquire);
        unsafe {
            SendMessageW(wnd.hwnd, WM_INPUT, 0, 0);
            SendMessageW(wnd.hwnd, WM_LBUTTONDOWN, 1, btn_lp);
            SendMessageW(wnd.hwnd, WM_KEYDOWN, b'W' as usize, 0);
            SendMessageW(wnd.hwnd, WM_SETCURSOR, wnd.hwnd as usize, HTCLIENT as isize);
        }
        assert_eq!(
            HOST_COUNTS.wm_input.load(Ordering::Acquire),
            after_close_input + 1
        );
        assert_eq!(
            HOST_COUNTS.mouse.load(Ordering::Acquire),
            after_close_mouse + 1
        );
        assert_eq!(HOST_COUNTS.key.load(Ordering::Acquire), after_close_key + 1);
        assert_eq!(
            HOST_COUNTS.set_cursor.load(Ordering::Acquire),
            after_close_cursor + 1
        );

        // stop() restores the original host WndProc cleanly.
        crate::stop().expect("stop should restore WndProc cleanly");
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC) },
            host_proc_addr
        );
        assert_eq!(crate::input::tracked_hwnd_for_test(), 0);
        drop(spy);
        drop(wnd);
    }

    #[test]
    fn wndproc_switches_across_windows_and_handles_destroy() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_WNDPROC, GetWindowLongPtrW};

        let _guard = test_guard();
        let wnd1 = TestGlContext::new(320, 240);
        let wnd2 = TestGlContext::new(320, 240);
        let orig1 = unsafe { GetWindowLongPtrW(wnd1.hwnd, GWLP_WNDPROC) };
        let orig2 = unsafe { GetWindowLongPtrW(wnd2.hwnd, GWLP_WNDPROC) };

        let spy = SwapBuffersSpy::install();
        crate::install(|_ctx| {}).expect("install OpenGL hook");

        // Frame on wnd1 subclasses wnd1.
        unsafe {
            assert_ne!(wglMakeCurrent(wnd1.hdc, wnd1.hglrc), 0);
        }
        assert_ne!(spy.call_wgl_swap(wnd1.hdc), 0);
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd1.hwnd, GWLP_WNDPROC) },
            crate::input::detour_addr_for_test()
        );
        assert_eq!(unsafe { GetWindowLongPtrW(wnd2.hwnd, GWLP_WNDPROC) }, orig2);

        // Switching to wnd2 restores wnd1 first, then subclasses wnd2.
        unsafe {
            assert_ne!(wglMakeCurrent(wnd2.hdc, wnd2.hglrc), 0);
        }
        assert_ne!(spy.call_wgl_swap(wnd2.hdc), 0);
        assert_eq!(unsafe { GetWindowLongPtrW(wnd1.hwnd, GWLP_WNDPROC) }, orig1);
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd2.hwnd, GWLP_WNDPROC) },
            crate::input::detour_addr_for_test()
        );

        // Destroying wnd2 triggers WM_NCDESTROY, clearing tracking so stop() succeeds cleanly.
        drop(wnd2);
        assert_eq!(crate::input::tracked_hwnd_for_test(), 0);

        crate::stop().expect("stop after tracked HWND destruction should succeed");
        drop(spy);
        drop(wnd1);
    }

    #[test]
    fn wndproc_panic_safety_and_chained_hook_retry_stop() {
        use std::sync::atomic::AtomicIsize;
        use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetWindowLongPtrW, SendMessageW,
            SetWindowLongPtrW, WM_USER, WNDPROC,
        };

        static HOST_USER_MSG: AtomicUsize = AtomicUsize::new(0);
        static OUTER_PREV: AtomicIsize = AtomicIsize::new(0);

        unsafe extern "system" fn host_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_USER + 1 {
                HOST_USER_MSG.fetch_add(1, Ordering::AcqRel);
                return 42;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        unsafe extern "system" fn outer_hook_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            let prev = OUTER_PREV.load(Ordering::Acquire);
            let proc: WNDPROC = unsafe { std::mem::transmute(prev as usize) };
            unsafe { CallWindowProcW(proc, hwnd, msg, wparam, lparam) }
        }

        let _guard = test_guard();
        HOST_USER_MSG.store(0, Ordering::Release);

        let wnd = TestGlContext::new(320, 240);
        let host_addr = host_proc as *const () as usize as isize;
        unsafe { SetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC, host_addr) };

        let spy = SwapBuffersSpy::install();
        crate::install(|_ctx| {}).expect("install OpenGL hook");
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);

        // Panic inside WndProc must be caught without unwinding across FFI and still forward to host.
        crate::input::set_force_panic_for_test(true);
        let res = unsafe { SendMessageW(wnd.hwnd, WM_USER + 1, 0, 0) };
        crate::input::set_force_panic_for_test(false);
        assert_eq!(res, 42);
        assert_eq!(HOST_USER_MSG.load(Ordering::Acquire), 1);

        // Chain an outer WndProc on top of ours: stop() must report HookRemoveFailed and keep pass-through working.
        let prev = unsafe {
            SetWindowLongPtrW(
                wnd.hwnd,
                GWLP_WNDPROC,
                outer_hook_proc as *const () as usize as isize,
            )
        };
        assert_eq!(prev, crate::input::detour_addr_for_test());
        OUTER_PREV.store(prev, Ordering::Release);

        let err = crate::stop().expect_err("stop must fail when outer WndProc hook is chained");
        assert!(matches!(err, Error::HookRemoveFailed(_)));

        // Messages through the outer hook still forward cleanly to the host WndProc.
        assert_eq!(unsafe { SendMessageW(wnd.hwnd, WM_USER + 1, 0, 0) }, 42);
        assert_eq!(HOST_USER_MSG.load(Ordering::Acquire), 2);

        // Once the outer hook unhooks (restoring our detour), retrying stop() restores host_proc.
        unsafe { SetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC, prev) };
        crate::stop().expect("retry stop must restore original host WndProc");
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC) },
            host_addr
        );
        assert_eq!(crate::input::tracked_hwnd_for_test(), 0);

        drop(spy);
        drop(wnd);
    }

    #[test]
    fn stop_called_from_host_wndproc_does_not_deadlock() {
        use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, GWLP_WNDPROC, GetWindowLongPtrW, SendMessageW, SetWindowLongPtrW,
            WM_USER,
        };

        const WM_TEST_STOP: u32 = WM_USER + 2;
        static STOP_RESULT: Mutex<Option<Result<(), Error>>> = Mutex::new(None);

        unsafe extern "system" fn stop_on_msg_wndproc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_TEST_STOP {
                *STOP_RESULT.lock().unwrap() = Some(crate::stop());
                return 99;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let _guard = test_guard();
        *STOP_RESULT.lock().unwrap() = None;

        let wnd = TestGlContext::new(320, 240);
        let host_addr = stop_on_msg_wndproc as *const () as usize as isize;
        unsafe { SetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC, host_addr) };

        let spy = SwapBuffersSpy::install();
        crate::install(|_ctx| {}).expect("install OpenGL hook");
        assert_ne!(spy.call_wgl_swap(wnd.hdc), 0);
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC) },
            crate::input::detour_addr_for_test()
        );

        let res = unsafe { SendMessageW(wnd.hwnd, WM_TEST_STOP, 0, 0) };
        assert_eq!(res, 99);
        STOP_RESULT
            .lock()
            .unwrap()
            .take()
            .expect("host WndProc must run stop()")
            .expect("stop() inside host WndProc must succeed without deadlocking");

        assert!(!crate::is_installed());
        assert_eq!(
            unsafe { GetWindowLongPtrW(wnd.hwnd, GWLP_WNDPROC) },
            host_addr
        );
        assert_eq!(crate::input::tracked_hwnd_for_test(), 0);

        drop(spy);
        drop(wnd);
    }
}
