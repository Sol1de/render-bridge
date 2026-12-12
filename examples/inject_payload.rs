//! REN-7 payload DLL, injected into a real OpenGL host by `injector` (see `examples/injector.rs`).
//!
//! `DllMain` only spawns a worker thread (install() must never run under the loader lock).
//! The worker drives the full lifecycle against the host window — display, resize, menu
//! open/close, `stop()` with a frame in flight, reinstall — then calls `stop()` and unloads
//! itself with `FreeLibraryAndExitThread`, exactly like a real client DLL.
//! Results go to `inject_payload.log` and BMP captures to `inject_shots/`, next to the DLL.

mod common;

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{find_window, wait_for};
use render_bridge::imgui::{Condition, StyleColor};
use render_bridge::{Color, FrameContext, KeyCode, install, stop};
use windows_sys::Win32::Foundation::{CloseHandle, HMODULE, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::LibraryLoader::{
    FreeLibraryAndExitThread, GetModuleFileNameW, GetModuleHandleA, GetProcAddress,
};
use windows_sys::Win32::System::Threading::{CreateThread, GetCurrentProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_INSERT;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWLP_WNDPROC, GetClientRect, GetWindowLongPtrW, GetWindowRect, PostMessageW, SMTO_ABORTIFHUNG,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageTimeoutW, SetWindowPos, WM_KEYDOWN,
    WM_KEYUP, WM_NULL,
};
use windows_sys::core::BOOL;

const DLL_PROCESS_ATTACH: u32 = 1;
// PW_CLIENTONLY | PW_RENDERFULLCONTENT: capture the DWM-composed client area (works for GL windows).
const PRINT_FLAGS: u32 = 1 | 2;

const MAGENTA: [u8; 3] = [255, 0, 255];
const CYAN: [u8; 3] = [0, 255, 255];
// Host clear color (0.45, 0.55, 0.60): `opengl_test` and Dear ImGui's examples.
const HOST_CLEAR: [u8; 3] = [115, 140, 153];
const MENU_SIZE: [f32; 2] = [260.0, 120.0];

static MODULE: AtomicUsize = AtomicUsize::new(0);
static LOG: Mutex<Option<File>> = Mutex::new(None);
static FAILURES: AtomicU32 = AtomicU32::new(0);

static FRAMES: AtomicU64 = AtomicU64::new(0);
static MENU_OPEN: AtomicBool = AtomicBool::new(false);
static LAST_VIEWPORT: AtomicU64 = AtomicU64::new(0);
static SLOW_FRAME: AtomicBool = AtomicBool::new(false);
static IN_FRAME: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------- entry points

#[unsafe(no_mangle)]
extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(module as usize, Ordering::Release);
        let thread = unsafe {
            CreateThread(
                std::ptr::null(),
                0,
                Some(worker),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            )
        };
        if !thread.is_null() {
            unsafe { CloseHandle(thread) };
        }
    }
    1
}

unsafe extern "system" fn worker(_: *mut c_void) -> u32 {
    let unload = std::panic::catch_unwind(run).unwrap_or_else(|_| {
        log_line("FATAL: scenario panicked");
        // Ok only once hooks are gone and no render-thread session still runs DLL code.
        stop().is_ok()
    });
    if unload {
        log_line("unloading DLL (FreeLibraryAndExitThread)");
        drop(LOG.lock().unwrap_or_else(|e| e.into_inner()).take());
        unsafe { FreeLibraryAndExitThread(MODULE.load(Ordering::Acquire) as HMODULE, 0) };
    }
    log_line("DLL kept loaded: stop() did not succeed, unloading would crash the host");
    0
}

// ---------------------------------------------------------------- render callback

fn prim_probe(w: f32, h: f32) -> [f32; 2] {
    [w - 80.0, h - 40.0]
}

fn menu_pos(h: f32) -> [f32; 2] {
    [10.0, h - MENU_SIZE[1] - 10.0]
}

fn menu_probe(h: f32) -> [f32; 2] {
    // Bottom half of the menu window: plain WindowBg, below the text lines.
    let [x, y] = menu_pos(h);
    [x + MENU_SIZE[0] / 2.0, y + MENU_SIZE[1] - 20.0]
}

fn frame(ctx: &mut FrameContext<'_>, menu_open: &mut bool) {
    IN_FRAME.store(true, Ordering::Release);
    for event in ctx.key_events() {
        if event.key == KeyCode::INSERT && event.pressed && !event.repeat {
            *menu_open = !*menu_open;
        }
    }

    let [w, h] = ctx.viewport();
    LAST_VIEWPORT.store(((w as u64) << 32) | h as u64, Ordering::Release);
    let dt = ctx.delta_time();
    let n = FRAMES.fetch_add(1, Ordering::AcqRel) + 1;

    let canvas = ctx.canvas();
    canvas.line([0.0, 0.0], [w, h], Color::rgba8(255, 60, 60, 255), 2.0);
    canvas.rect(
        [w - 164.0, h - 84.0],
        [w - 6.0, h - 6.0],
        Color::rgba8(255, 255, 255, 255),
        2.0,
    );
    canvas.rect_filled(
        [w - 160.0, h - 80.0],
        [w - 10.0, h - 10.0],
        Color::rgba8(255, 0, 255, 255),
    );
    canvas.text(
        [w - 160.0, h - 104.0],
        Color::rgba8(255, 255, 255, 255),
        &format!("frame {n}"),
    );

    if *menu_open {
        ctx.menu(|ui| {
            let _bg = ui.push_style_color(StyleColor::WindowBg, [0.0, 1.0, 1.0, 1.0]);
            let _text = ui.push_style_color(StyleColor::Text, [0.0, 0.0, 0.0, 1.0]);
            ui.window("render-bridge REN-7")
                .position(menu_pos(h), Condition::Always)
                .size(MENU_SIZE, Condition::Always)
                .build(|| {
                    ui.text(format!("viewport {w:.0}x{h:.0}"));
                    ui.text(format!("dt {dt:.4}s"));
                });
        });
    }
    MENU_OPEN.store(*menu_open, Ordering::Release);

    if SLOW_FRAME.swap(false, Ordering::AcqRel) {
        std::thread::sleep(Duration::from_millis(300));
    }
    IN_FRAME.store(false, Ordering::Release);
}

fn install_scenario_callback() -> Result<(), render_bridge::Error> {
    let mut menu_open = false;
    install(move |ctx| frame(ctx, &mut menu_open))
}

// ---------------------------------------------------------------- scenario

fn run() -> bool {
    let dir = module_dir();
    let log_path = dir.join("inject_payload.log");
    let previous = std::fs::read_to_string(&log_path).unwrap_or_default();
    let run_id = previous.matches("=== injection").count() + 1;
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();
    let _ = log::set_logger(&FILE_LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info));
    let shots = dir.join("inject_shots");
    let _ = std::fs::create_dir_all(&shots);

    log_line(&format!("=== injection {run_id} (pid {})", unsafe {
        GetCurrentProcessId()
    }));

    let Some((hwnd, is_vulkan)) = wait_for(Duration::from_secs(10), || {
        let vulkan = unsafe { GetModuleHandleA(c"vulkan-1.dll".as_ptr().cast()) };
        let opengl = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
        let has_gfx = !vulkan.is_null() || !opengl.is_null();
        has_gfx
            .then(|| find_window(unsafe { GetCurrentProcessId() }))
            .flatten()
            .map(|hwnd| (hwnd, !vulkan.is_null()))
    }) else {
        log_line("FAIL: no visible window / graphics DLL (vulkan-1.dll or opengl32.dll) in host");
        log_line("RESULT FAIL");
        return true;
    };
    log_line(&format!(
        "detected host graphics backend: {}",
        if is_vulkan { "vulkan" } else { "opengl" }
    ));

    let orig_wndproc = wndproc(hwnd);
    // Check wglSwapBuffers whenever OpenGL is hooked, even in a host that also loaded vulkan-1.dll.
    let opengl_hooked = cfg!(feature = "opengl")
        && !unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) }.is_null();
    let orig_prologue = opengl_hooked.then(swap_prologue);
    let shot = |name: &str| capture(hwnd, &shots.join(format!("r{run_id}_{name}.bmp")));

    // 1. Display.
    check(install_scenario_callback().is_ok(), "install() succeeds");
    if let Some(orig) = orig_prologue {
        check(
            swap_prologue() != orig,
            "wglSwapBuffers is detoured after install()",
        );
    }
    check(wait_frames(30), "callback runs on host frames");
    check(
        wndproc(hwnd) != orig_wndproc,
        "host WndProc is subclassed after first frame",
    );
    check_viewport(hwnd, "initial size");
    if let Some(s) = shot("1_installed") {
        check_pixel(
            &s,
            prim_probe(s.wf(), s.hf()),
            MAGENTA,
            true,
            "primitives displayed",
        );
        check_pixel(
            &s,
            menu_probe(s.hf()),
            CYAN,
            false,
            "menu hidden by default",
        );
    }

    // 2. Menu open via the client's INSERT shortcut (real WM_KEYDOWN through the host WndProc).
    press_insert(hwnd);
    check(
        wait_until(|| MENU_OPEN.load(Ordering::Acquire)),
        "INSERT opens the menu",
    );
    wait_frames(5);
    if let Some(s) = shot("2_menu_open") {
        check_pixel(&s, menu_probe(s.hf()), CYAN, true, "menu displayed");
    }

    // 3. Resize with menu open: shrink, then grow (the host starts at 1280x800).
    for (step, [w, h]) in [
        ("3_resize_640x480", [640, 480]),
        ("4_resize_1024x700", [1024, 700]),
    ] {
        resize(hwnd, w, h);
        wait_frames(20);
        check_viewport(hwnd, step);
        if let Some(s) = shot(step) {
            check_pixel(
                &s,
                prim_probe(s.wf(), s.hf()),
                MAGENTA,
                true,
                &format!("{step}: primitives follow the viewport"),
            );
            check_pixel(
                &s,
                menu_probe(s.hf()),
                CYAN,
                true,
                &format!("{step}: menu displayed"),
            );
        }
    }

    // 4. Menu close.
    press_insert(hwnd);
    check(
        wait_until(|| !MENU_OPEN.load(Ordering::Acquire)),
        "INSERT closes the menu",
    );
    wait_frames(5);
    if let Some(s) = shot("5_menu_closed") {
        check_pixel(
            &s,
            menu_probe(s.hf()),
            CYAN,
            false,
            "menu hidden after close",
        );
        check_pixel(
            &s,
            prim_probe(s.wf(), s.hf()),
            MAGENTA,
            true,
            "primitives still displayed",
        );
    }

    // 5. stop() while a frame is in flight on the render thread.
    SLOW_FRAME.store(true, Ordering::Release);
    check(
        // The render thread clears SLOW_FRAME right before its 300ms sleep.
        wait_until(|| !SLOW_FRAME.load(Ordering::Acquire)),
        "slow frame entered",
    );
    check(
        IN_FRAME.load(Ordering::Acquire),
        "a frame is in flight when stop() is called",
    );
    let t0 = Instant::now();
    let res = stop();
    log_line(&format!(
        "stop() during frame -> {res:?} in {:?}",
        t0.elapsed()
    ));
    check(res.is_ok(), "stop() with a frame in flight returns Ok");
    check(
        !IN_FRAME.load(Ordering::Acquire),
        "in-flight frame finished before stop() returned",
    );
    check_stopped(hwnd, orig_wndproc, orig_prologue, &shot, "6_after_stop");

    // 6. Reinstall in the same DLL instance.
    check(
        install_scenario_callback().is_ok(),
        "reinstall: install() succeeds",
    );
    check(wait_frames(30), "reinstall: callback runs again");
    check_viewport(hwnd, "reinstall");
    press_insert(hwnd);
    check(
        wait_until(|| MENU_OPEN.load(Ordering::Acquire)),
        "reinstall: INSERT opens the menu",
    );
    wait_frames(5);
    if let Some(s) = shot("7_reinstalled") {
        check_pixel(
            &s,
            prim_probe(s.wf(), s.hf()),
            MAGENTA,
            true,
            "reinstall: primitives displayed",
        );
        check_pixel(
            &s,
            menu_probe(s.hf()),
            CYAN,
            true,
            "reinstall: menu displayed",
        );
    }

    // 7. Final stop before unload (menu left open on purpose: stop must release input capture).
    let res = stop();
    log_line(&format!("final stop() -> {res:?}"));
    check(res.is_ok(), "final stop() returns Ok");
    check_stopped(hwnd, orig_wndproc, orig_prologue, &shot, "8_final_stop");

    let failures = FAILURES.load(Ordering::Acquire);
    log_line(&if failures == 0 {
        "RESULT PASS".to_string()
    } else {
        format!("RESULT FAIL ({failures} checks)")
    });
    res.is_ok()
}

/// After stop(): callback silent, hooks restored, host still presenting frames by itself.
fn check_stopped(
    hwnd: HWND,
    orig_wndproc: isize,
    orig_prologue: Option<[u8; 16]>,
    shot: &dyn Fn(&str) -> Option<Shot>,
    step: &str,
) {
    let frames = FRAMES.load(Ordering::Acquire);
    std::thread::sleep(Duration::from_secs(1));
    check(
        FRAMES.load(Ordering::Acquire) == frames,
        &format!("{step}: callback no longer runs"),
    );
    check(
        wndproc(hwnd) == orig_wndproc,
        &format!("{step}: host WndProc restored"),
    );
    if let Some(orig) = orig_prologue {
        check(
            swap_prologue() == orig,
            &format!("{step}: wglSwapBuffers prologue restored"),
        );
    }
    let mut reply = 0usize;
    let alive =
        unsafe { SendMessageTimeoutW(hwnd, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 1000, &mut reply) };
    check(alive != 0, &format!("{step}: host window responsive"));

    // Growing the window exposes area only a newly presented host frame can fill.
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) };
    resize(
        hwnd,
        rect.right - rect.left + 128,
        rect.bottom - rect.top + 60,
    );
    std::thread::sleep(Duration::from_millis(500));
    if let Some(s) = shot(step) {
        check_pixel(
            &s,
            [20.0, s.hf() - 20.0],
            HOST_CLEAR,
            true,
            &format!("{step}: host presents frames at new size"),
        );
    }
}

// ---------------------------------------------------------------- checks & waits

fn check(ok: bool, what: &str) -> bool {
    if !ok {
        FAILURES.fetch_add(1, Ordering::AcqRel);
    }
    log_line(&format!("{} {what}", if ok { "PASS" } else { "FAIL" }));
    ok
}

fn check_viewport(hwnd: HWND, step: &str) {
    let [cw, ch] = client_size(hwnd);
    let packed = LAST_VIEWPORT.load(Ordering::Acquire);
    let (vw, vh) = ((packed >> 32) as i32, (packed & 0xFFFF_FFFF) as i32);
    check(
        (vw, vh) == (cw, ch),
        &format!("{step}: ctx.viewport() {vw}x{vh} == client rect {cw}x{ch}"),
    );
}

fn check_pixel(shot: &Shot, [x, y]: [f32; 2], rgb: [u8; 3], expect: bool, what: &str) {
    let px = shot.pixel(x as i32, y as i32);
    let matches = px.is_some_and(|p| p.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 8));
    check(
        matches == expect,
        &format!("{what} (pixel {x:.0},{y:.0} = {px:?})"),
    );
}

fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    wait_for(Duration::from_secs(5), || cond().then_some(())).is_some()
}

fn wait_frames(n: u64) -> bool {
    let target = FRAMES.load(Ordering::Acquire) + n;
    wait_until(|| FRAMES.load(Ordering::Acquire) >= target)
}

// ---------------------------------------------------------------- host window helpers

fn client_size(hwnd: HWND) -> [i32; 2] {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    [rect.right - rect.left, rect.bottom - rect.top]
}

fn resize(hwnd: HWND, w: i32, h: i32) {
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            w,
            h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    log_line(&format!(
        "resized window to {w}x{h} (client {:?})",
        client_size(hwnd)
    ));
}

fn press_insert(hwnd: HWND) {
    // Scancode 0x52 + extended bit, as a real Insert key; keyup sets previous-state/transition bits.
    let down: LPARAM = 1 | (0x52 << 16) | (1 << 24);
    let up: LPARAM = down | (1 << 30) | (1 << 31);
    unsafe {
        PostMessageW(hwnd, WM_KEYDOWN, VK_INSERT as usize, down);
        PostMessageW(hwnd, WM_KEYUP, VK_INSERT as usize, up);
    }
}

fn wndproc(hwnd: HWND) -> isize {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) }
}

fn swap_prologue() -> [u8; 16] {
    let opengl = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
    let Some(sym) = (unsafe { GetProcAddress(opengl, c"wglSwapBuffers".as_ptr().cast()) }) else {
        return [0; 16];
    };
    unsafe { std::ptr::read_unaligned(sym as usize as *const [u8; 16]) }
}

// ---------------------------------------------------------------- capture

struct Shot {
    w: i32,
    h: i32,
    bgra: Vec<u8>,
}

impl Shot {
    fn wf(&self) -> f32 {
        self.w as f32
    }

    fn hf(&self) -> f32 {
        self.h as f32
    }

    fn pixel(&self, x: i32, y: i32) -> Option<[u8; 3]> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return None;
        }
        let i = ((y * self.w + x) * 4) as usize;
        Some([self.bgra[i + 2], self.bgra[i + 1], self.bgra[i]])
    }
}

fn capture(hwnd: HWND, path: &std::path::Path) -> Option<Shot> {
    let [w, h] = client_size(hwnd);
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down rows
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let ok = unsafe {
        let screen_dc = GetDC(hwnd);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(mem_dc, bitmap);
        let printed = PrintWindow(hwnd, mem_dc, PRINT_FLAGS) != 0;
        SelectObject(mem_dc, old);
        let rows = GetDIBits(
            mem_dc,
            bitmap,
            0,
            h as u32,
            bgra.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        DeleteObject(bitmap);
        DeleteDC(mem_dc);
        ReleaseDC(hwnd, screen_dc);
        printed && rows == h
    };
    if !check(ok, &format!("capture {}", path.display())) {
        return None;
    }

    let mut file = Vec::with_capacity(54 + bgra.len());
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&(54 + bgra.len() as u32).to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&54u32.to_le_bytes());
    for v in [40u32, w as u32, (-h) as u32] {
        file.extend_from_slice(&v.to_le_bytes());
    }
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&32u16.to_le_bytes());
    file.extend_from_slice(&[0u8; 24]);
    file.extend_from_slice(&bgra);
    let _ = std::fs::write(path, file);
    Some(Shot { w, h, bgra })
}

// ---------------------------------------------------------------- logging

fn module_dir() -> PathBuf {
    let mut buf = [0u16; 1024];
    let len = unsafe {
        GetModuleFileNameW(
            MODULE.load(Ordering::Acquire) as HMODULE,
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    let path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
    path.parent().map(PathBuf::from).unwrap_or_default()
}

fn log_line(msg: &str) {
    if let Some(file) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(file, "{msg}");
        let _ = file.flush();
    }
}

struct FileLogger;
static FILE_LOGGER: FileLogger = FileLogger;

impl log::Log for FileLogger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        log_line(&format!(
            "[render-bridge {}] {}",
            record.level(),
            record.args()
        ));
    }

    fn flush(&self) {}
}
