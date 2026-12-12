//! Minimal OpenGL host for REN-7: a plain Win32 + WGL 3.2 core app that knows nothing about
//! `render-bridge`. It clears and presents frames (`SwapBuffers`, like GLFW/LWJGL) until its
//! window is closed. `injector` launches it by default and injects `inject_payload.dll` into it.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
use windows_sys::Win32::Graphics::OpenGL::{
    ChoosePixelFormat, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL,
    PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat, SwapBuffers, wglCreateContext,
    wglDeleteContext, wglGetProcAddress, wglMakeCurrent,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_OWNDC, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage,
    RegisterClassExW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

static SHOULD_CLOSE: AtomicBool = AtomicBool::new(false);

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

type WglCreateContextAttribsArb =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *const i32) -> *mut c_void;
type WglSwapIntervalExt = unsafe extern "system" fn(i32) -> i32;
type GlViewportFn = unsafe extern "system" fn(i32, i32, i32, i32);
type GlClearColorFn = unsafe extern "system" fn(f32, f32, f32, f32);
type GlClearFn = unsafe extern "system" fn(u32);
type GlGetStringFn = unsafe extern "system" fn(u32) -> *const std::ffi::c_char;

const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
// Same clear color as Dear ImGui's examples; `inject_payload` checks it after stop().
const CLEAR_COLOR: [f32; 3] = [0.45, 0.55, 0.60];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name: Vec<u16> = "RenderBridgeOpenGlTest\0".encode_utf16().collect();
        let title: Vec<u16> = "render-bridge OpenGL test host\0".encode_utf16().collect();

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

        let hdc = GetDC(hwnd);
        let pfd = PIXELFORMATDESCRIPTOR {
            nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            cDepthBits: 24,
            cStencilBits: 8,
            iLayerType: PFD_MAIN_PLANE as u8,
            ..std::mem::zeroed()
        };
        let pf = ChoosePixelFormat(hdc, &pfd);
        if pf == 0 || SetPixelFormat(hdc, pf, &pfd) == 0 {
            ReleaseDC(hwnd, hdc);
            DestroyWindow(hwnd);
            return Err("ChoosePixelFormat/SetPixelFormat failed".into());
        }

        let temp_rc = wglCreateContext(hdc);
        if temp_rc.is_null() || wglMakeCurrent(hdc, temp_rc) == 0 {
            ReleaseDC(hwnd, hdc);
            DestroyWindow(hwnd);
            return Err("wglCreateContext/wglMakeCurrent failed".into());
        }

        // OpenGL 3.2 core profile, like Minecraft 1.17+; falls back to the legacy context.
        let hglrc = if let Some(create_attribs) =
            wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr().cast())
            && (create_attribs as usize) > 3
            && (create_attribs as usize) != usize::MAX
        {
            let create_attribs: WglCreateContextAttribsArb = std::mem::transmute(create_attribs);
            let attribs = [0x2091, 3, 0x2092, 2, 0x9126, 0x0001, 0];
            let core_rc = create_attribs(hdc, std::ptr::null_mut(), attribs.as_ptr());
            if !core_rc.is_null() {
                if wglMakeCurrent(hdc, core_rc) != 0 {
                    wglDeleteContext(temp_rc);
                    core_rc
                } else {
                    wglDeleteContext(core_rc);
                    temp_rc
                }
            } else {
                temp_rc
            }
        } else {
            temp_rc
        };
        if hglrc == temp_rc {
            eprintln!("opengl_test: OpenGL 3.2 core context unavailable, using legacy context");
        }

        // Vsync keeps the host from spinning a core; optional extension.
        if let Some(swap_interval) = wglGetProcAddress(c"wglSwapIntervalEXT".as_ptr().cast())
            && (swap_interval as usize) > 3
            && (swap_interval as usize) != usize::MAX
        {
            let swap_interval: WglSwapIntervalExt = std::mem::transmute(swap_interval);
            swap_interval(1);
        }

        let opengl32 = GetModuleHandleA(c"opengl32.dll".as_ptr().cast());
        let gl_viewport: GlViewportFn = std::mem::transmute(
            GetProcAddress(opengl32, c"glViewport".as_ptr().cast()).ok_or("glViewport missing")?,
        );
        let gl_clear_color: GlClearColorFn = std::mem::transmute(
            GetProcAddress(opengl32, c"glClearColor".as_ptr().cast())
                .ok_or("glClearColor missing")?,
        );
        let gl_clear: GlClearFn = std::mem::transmute(
            GetProcAddress(opengl32, c"glClear".as_ptr().cast()).ok_or("glClear missing")?,
        );
        // CI runs on Mesa llvmpipe: log what the driver actually exposes.
        let gl_get_string: GlGetStringFn = std::mem::transmute(
            GetProcAddress(opengl32, c"glGetString".as_ptr().cast())
                .ok_or("glGetString missing")?,
        );
        for (name, id) in [("GL_RENDERER", GL_RENDERER), ("GL_VERSION", GL_VERSION)] {
            let s = gl_get_string(id);
            if !s.is_null() {
                println!(
                    "opengl_test: {name} = {}",
                    std::ffi::CStr::from_ptr(s).to_string_lossy()
                );
            }
        }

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

            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect);
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if width > 0 && height > 0 {
                let [r, g, b] = CLEAR_COLOR;
                gl_viewport(0, 0, width, height);
                gl_clear_color(r, g, b, 1.0);
                gl_clear(GL_COLOR_BUFFER_BIT);
                SwapBuffers(hdc);
            } else {
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
        }

        wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
        wglDeleteContext(hglrc);
        ReleaseDC(hwnd, hdc);
        DestroyWindow(hwnd);
    }

    Ok(())
}
