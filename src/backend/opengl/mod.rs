pub(crate) mod gl_state;
pub(crate) mod hook;

use std::ffi::c_void;
use std::rc::Rc;

use dear_imgui_glow::{GlVersion, GlowClipOrigin, GlowRenderer};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

use self::gl_state::{GlCapabilities, GlStateGuard};
use super::Presenter;

/// OpenGL presenter backed by `dear-imgui-glow`, borrowing the host's active WGL context.
pub(crate) struct OpenGlPresenter {
    gl: Rc<glow::Context>,
    caps: GlCapabilities,
    renderer: GlowRenderer,
    destroyed: bool,
}

impl OpenGlPresenter {
    /// Initializes `GlowRenderer` on the currently active OpenGL context while preserving host GL state.
    pub(crate) fn new(imgui_ctx: &mut dear_imgui_rs::Context) -> Result<Self, String> {
        let gl = load_gl_context()?;
        let version = GlVersion::read(&gl);
        if !version.is_supported() {
            return Err(format!(
                "unsupported OpenGL version {}.{}",
                version.major, version.minor
            ));
        }
        let caps = GlCapabilities::detect(&gl, version);
        let mut renderer = {
            let _guard = GlStateGuard::enter(&gl, caps);
            GlowRenderer::with_shared_context(Rc::clone(&gl), imgui_ctx)
                .map_err(|e| e.to_string())?
        };
        if renderer.supports_clip_origin() {
            renderer.set_clip_origin(GlowClipOrigin::Auto);
        }

        Ok(Self {
            gl,
            caps,
            renderer,
            destroyed: false,
        })
    }
}

impl Presenter for OpenGlPresenter {
    fn render(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) -> Result<(), String> {
        if self.destroyed {
            return Err("OpenGL presenter already destroyed".into());
        }
        let _guard = GlStateGuard::enter(&self.gl, self.caps);
        let consumer = self
            .renderer
            .renderer_consumer()
            .map_err(|e| e.to_string())?;
        let pending = imgui_ctx.try_render(consumer).map_err(|e| e.to_string())?;
        self.renderer.render(pending).map_err(|e| e.to_string())
    }

    fn destroy(&mut self, imgui_ctx: &mut dear_imgui_rs::Context) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        let _guard = GlStateGuard::enter(&self.gl, self.caps);
        if let Err(err) = self.renderer.shutdown(imgui_ctx) {
            log::warn!("failed to shut down OpenGL ImGui renderer: {err}");
        }
    }
}

impl Drop for OpenGlPresenter {
    fn drop(&mut self) {
        if !self.destroyed {
            self.destroyed = true;
            log::warn!("OpenGlPresenter dropped without explicit destroy(); skipping GL teardown");
        }
    }
}

/// Resolves OpenGL functions dynamically from `opengl32.dll` without statically linking it,
/// so `render-bridge` never forces `opengl32.dll` into non-OpenGL host processes.
fn load_gl_context() -> Result<Rc<glow::Context>, String> {
    let opengl32 = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr().cast()) };
    if opengl32.is_null() {
        return Err("opengl32.dll is not loaded in the current process".into());
    }

    let wgl_get_current_context_sym =
        unsafe { GetProcAddress(opengl32, c"wglGetCurrentContext".as_ptr().cast()) }
            .ok_or_else(|| "wglGetCurrentContext not found in opengl32.dll".to_string())?;
    let wgl_get_current_context: unsafe extern "system" fn() -> *mut c_void =
        unsafe { std::mem::transmute(wgl_get_current_context_sym) };
    if unsafe { wgl_get_current_context() }.is_null() {
        return Err("no active OpenGL context on current thread".into());
    }

    let wgl_get_proc_address_sym =
        unsafe { GetProcAddress(opengl32, c"wglGetProcAddress".as_ptr().cast()) }
            .ok_or_else(|| "wglGetProcAddress not found in opengl32.dll".to_string())?;
    let wgl_get_proc_address: unsafe extern "system" fn(*const u8) -> *const c_void =
        unsafe { std::mem::transmute(wgl_get_proc_address_sym) };

    let gl = unsafe {
        glow::Context::from_loader_function_cstr(|name| {
            let ptr = wgl_get_proc_address(name.as_ptr().cast());
            let addr = ptr as usize;
            if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
                return ptr;
            }
            GetProcAddress(opengl32, name.as_ptr().cast())
                .map_or(std::ptr::null(), |func| func as *const c_void)
        })
    };

    Ok(Rc::new(gl))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backend::FrameSession;
    use glow::HasContext;
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
    use windows_sys::Win32::Graphics::OpenGL::{
        ChoosePixelFormat, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE,
        PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat, SwapBuffers,
        wglCreateContext, wglDeleteContext, wglGetProcAddress, wglMakeCurrent,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CS_OWNDC, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        RegisterClassExW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos, WNDCLASSEXW,
        WS_POPUP,
    };

    type WglCreateContextAttribsArb =
        unsafe extern "system" fn(HDC, *mut c_void, *const i32) -> *mut c_void;

    pub(super) struct TestGlContext {
        pub(super) hwnd: HWND,
        pub(super) hdc: HDC,
        pub(super) hglrc: *mut c_void,
    }

    impl TestGlContext {
        pub(super) fn new(width: i32, height: i32) -> Self {
            unsafe {
                let hinstance = GetModuleHandleW(std::ptr::null());
                let class_name: Vec<u16> = "RenderBridgeTestGlWnd\0".encode_utf16().collect();
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_OWNDC,
                    lpfnWndProc: Some(DefWindowProcW),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..std::mem::zeroed()
                };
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

                let hdc = GetDC(hwnd);
                assert!(!hdc.is_null(), "GetDC failed");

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
                assert!(pf != 0, "ChoosePixelFormat failed");
                assert!(SetPixelFormat(hdc, pf, &pfd) != 0, "SetPixelFormat failed");

                let hglrc = Self::create_gl_context(hdc);

                Self { hwnd, hdc, hglrc }
            }
        }

        unsafe fn create_gl_context(hdc: HDC) -> *mut c_void {
            unsafe {
                let temp_rc = wglCreateContext(hdc);
                assert!(!temp_rc.is_null(), "wglCreateContext failed");
                assert!(wglMakeCurrent(hdc, temp_rc) != 0, "wglMakeCurrent failed");

                if let Some(create_attribs) =
                    wglGetProcAddress(c"wglCreateContextAttribsARB".as_ptr().cast())
                    && (create_attribs as usize) > 3
                    && (create_attribs as usize) != usize::MAX
                {
                    let create_attribs: WglCreateContextAttribsArb =
                        std::mem::transmute(create_attribs);
                    const WGL_CONTEXT_MAJOR_VERSION_ARB: i32 = 0x2091;
                    const WGL_CONTEXT_MINOR_VERSION_ARB: i32 = 0x2092;
                    const WGL_CONTEXT_PROFILE_MASK_ARB: i32 = 0x9126;
                    const WGL_CONTEXT_CORE_PROFILE_BIT_ARB: i32 = 0x0001;
                    let attribs = [
                        WGL_CONTEXT_MAJOR_VERSION_ARB,
                        3,
                        WGL_CONTEXT_MINOR_VERSION_ARB,
                        2,
                        WGL_CONTEXT_PROFILE_MASK_ARB,
                        WGL_CONTEXT_CORE_PROFILE_BIT_ARB,
                        0,
                    ];
                    let core_rc = create_attribs(hdc, std::ptr::null_mut(), attribs.as_ptr());
                    if !core_rc.is_null() {
                        assert!(wglMakeCurrent(hdc, core_rc) != 0);
                        wglDeleteContext(temp_rc);
                        return core_rc;
                    }
                }

                temp_rc
            }
        }

        pub(super) fn recreate_context(&mut self) {
            unsafe {
                assert!(wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut()) != 0);
                assert!(wglDeleteContext(self.hglrc) != 0);
                self.hglrc = Self::create_gl_context(self.hdc);
            }
        }

        pub(super) fn resize(&self, width: i32, height: i32) {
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
    }

    impl Drop for TestGlContext {
        fn drop(&mut self) {
            unsafe {
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                wglDeleteContext(self.hglrc);
                ReleaseDC(self.hwnd, self.hdc);
                DestroyWindow(self.hwnd);
            }
        }
    }

    pub(super) fn snapshot_gl(gl: &glow::Context, caps: GlCapabilities) -> gl_state::GlState {
        let state = gl_state::GlState::capture(gl, caps);
        assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
        state
    }

    pub(super) fn clear_default_framebuffer(gl: &glow::Context, width: i32, height: i32) {
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.viewport(0, 0, width, height);
            gl.disable(glow::SCISSOR_TEST);
            gl.color_mask(true, true, true, true);
            gl.clear_color(0.1, 0.1, 0.1, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
    }

    fn read_pixels_rgba(gl: &glow::Context, x: i32, y: i32, width: i32, height: i32) -> Vec<u8> {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        unsafe {
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            gl.read_pixels(
                x,
                y,
                width,
                height,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            assert_eq!(gl.get_error(), glow::NO_ERROR);
        }
        pixels
    }

    pub(super) fn has_non_background_pixels(
        gl: &glow::Context,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> bool {
        // Clear color (0.1, 0.1, 0.1, 1.0) -> ~(26, 26, 26, 255)
        read_pixels_rgba(gl, x, y, width, height)
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[0] > 40 || px[1] > 40 || px[2] > 40)
    }

    pub(super) fn read_screen_pixel(gl: &glow::Context, fb_height: i32, x: i32, y: i32) -> [u8; 4] {
        read_pixels_rgba(gl, x, fb_height - 1 - y, 1, 1)
            .try_into()
            .unwrap()
    }

    #[test]
    fn renders_imgui_list_and_supports_resizing() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active WGL context");
        let mut session = FrameSession::new(OpenGlPresenter::new).expect("init OpenGL presenter");

        let size1 = wnd.client_size();
        clear_default_framebuffer(&gl, size1[0] as i32, size1[1] as i32);
        let opened = session
            .render_frame(size1, &[], |ctx| {
                assert_eq!(ctx.viewport(), size1);
                ctx.menu(|ui| {
                    ui.window("Test List")
                        .position([10.0, 10.0], dear_imgui_rs::Condition::Always)
                        .size([220.0, 160.0], dear_imgui_rs::Condition::Always)
                        .build(|| {
                            for item in ["Alpha", "Beta", "Gamma", "Delta"] {
                                ui.selectable(item);
                            }
                        });
                });
            })
            .expect("frame 1 render");
        assert!(opened);
        assert_eq!(session.parts_mut().1.io().display_size(), size1);
        assert!(has_non_background_pixels(
            &gl,
            0,
            0,
            size1[0] as i32,
            size1[1] as i32
        ));

        wnd.resize(640, 480);
        // Mesa (CI) resizes the window framebuffer on the next swap, like a real host frame.
        unsafe { SwapBuffers(wnd.hdc) };
        let size2 = wnd.client_size();
        assert_eq!(size2, [640.0, 480.0]);
        for frame_idx in 0..2 {
            clear_default_framebuffer(&gl, size2[0] as i32, size2[1] as i32);
            session
                .render_frame(size2, &[], |ctx| {
                    assert_eq!(ctx.viewport(), size2);
                    assert!((1e-5..=0.25).contains(&ctx.delta_time()));
                    ctx.menu(|ui| {
                        // Place completely outside the initial 320x240 region so a stale viewport/projection fails.
                        ui.window("Test List")
                            .position([360.0, 260.0], dear_imgui_rs::Condition::Always)
                            .size([220.0, 160.0], dear_imgui_rs::Condition::Always)
                            .build(|| {
                                for item in ["Alpha", "Beta", "Gamma", "Delta"] {
                                    ui.selectable(format!("{item} #{frame_idx}"));
                                }
                            });
                    });
                })
                .expect("resized frame render");
        }
        assert_eq!(session.parts_mut().1.io().display_size(), size2);
        // GL read_pixels origin is bottom-left: y = 480 - (260 + 160) = 60.
        assert!(has_non_background_pixels(&gl, 360, 60, 220, 160));

        // Zero-size viewport (minimized window) must skip without error.
        let skipped = session
            .render_frame([0.0, 0.0], &[], |_ctx| panic!("must not run on 0x0"))
            .expect("zero viewport should skip");
        assert!(!skipped);

        session.destroy();
        assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
    }

    #[test]
    fn gl_state_restored_after_render_and_on_error() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active WGL context");
        let caps = GlCapabilities::detect(&gl, GlVersion::read(&gl));
        let mut session = FrameSession::new(OpenGlPresenter::new).expect("init OpenGL presenter");

        unsafe {
            let draw_tex = gl.create_texture().unwrap();
            let read_tex = gl.create_texture().unwrap();
            for tex in [draw_tex, read_tex] {
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    16,
                    16,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
            }

            let draw_fbo = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw_fbo));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(draw_tex),
                0,
            );

            let read_fbo = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read_fbo));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(read_tex),
                0,
            );

            let vao = gl.create_vertex_array().unwrap();
            gl.bind_vertex_array(Some(vao));
            let vbo = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            let ebo = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
            let pbo = gl.create_buffer().unwrap();
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, Some(pbo));

            let vs = gl.create_shader(glow::VERTEX_SHADER).unwrap();
            gl.shader_source(
                vs,
                "#version 150 core\nvoid main() { gl_Position = vec4(0.0); }\n",
            );
            gl.compile_shader(vs);
            assert!(gl.get_shader_compile_status(vs));
            let fs = gl.create_shader(glow::FRAGMENT_SHADER).unwrap();
            gl.shader_source(
                fs,
                "#version 150 core\nout vec4 outColor;\nvoid main() { outColor = vec4(1.0); }\n",
            );
            gl.compile_shader(fs);
            assert!(gl.get_shader_compile_status(fs));
            let program = gl.create_program().unwrap();
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.link_program(program);
            assert!(gl.get_program_link_status(program));
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            gl.use_program(Some(program));

            let tex0 = gl.create_texture().unwrap();
            let tex1 = gl.create_texture().unwrap();
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex0));
            let sampler = if caps.supports_sampler_objects {
                let s = gl.create_sampler().unwrap();
                gl.bind_sampler(0, Some(s));
                Some(s)
            } else {
                None
            };
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(tex1));

            gl.viewport(7, 13, 123, 89);
            gl.scissor(3, 5, 77, 55);
            if caps.supports_polygon_mode {
                gl.polygon_mode(glow::FRONT_AND_BACK, glow::LINE);
            }
            gl.color_mask(true, false, true, false);
            gl.disable(glow::BLEND);
            gl.blend_func_separate(
                glow::ONE,
                glow::ONE_MINUS_SRC_COLOR,
                glow::SRC_ALPHA,
                glow::ONE,
            );
            gl.blend_equation_separate(glow::FUNC_SUBTRACT, glow::FUNC_REVERSE_SUBTRACT);
            gl.enable(glow::SCISSOR_TEST);
            gl.enable(glow::DEPTH_TEST);
            gl.enable(glow::CULL_FACE);
            gl.enable(glow::STENCIL_TEST);
            if caps.supports_framebuffer_srgb {
                gl.enable(glow::FRAMEBUFFER_SRGB);
            }
            if caps.supports_primitive_restart {
                gl.enable(glow::PRIMITIVE_RESTART);
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 17);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 2);
            gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 3);
            gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 5);

            assert_eq!(gl.get_error(), glow::NO_ERROR);
            let before = snapshot_gl(&gl, caps);

            // 1) Normal render restores every tracked state.
            session
                .render_frame([320.0, 240.0], &[], |ctx| {
                    ctx.menu(|ui| {
                        ui.window("State Check").build(|| {
                            ui.selectable("Item 1");
                            ui.selectable("Item 2");
                        });
                    });
                })
                .expect("render with custom host state");
            assert_eq!(snapshot_gl(&gl, caps), before);

            // 2) End-to-end non-panic Err from GlowRenderer (FramebufferDimensionOutOfRange) restores state and allows recovery.
            let render_err = session.render_frame([f32::MAX, 100.0], &[], |ctx| {
                ctx.menu(|ui| {
                    ui.window("OutOfRange").build(|| ui.text("err"));
                });
            });
            assert!(render_err.is_err());
            assert_eq!(snapshot_gl(&gl, caps), before);

            session
                .render_frame([320.0, 240.0], &[], |ctx| {
                    ctx.menu(|ui| {
                        ui.window("Recovered").build(|| ui.text("ok"));
                    });
                })
                .expect("recovery after renderer Err");
            assert_eq!(snapshot_gl(&gl, caps), before);

            // 3) Failing presenter.render() (no open ImGui frame -> try_render panics after GlStateGuard::enter) still restores state.
            let render_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let (presenter, imgui) = session.parts_mut();
                presenter.render(imgui)
            }));
            assert!(render_panic.is_err());
            assert_eq!(snapshot_gl(&gl, caps), before);

            // 4) Failing block inside GlStateGuard restores mutated state.
            let sim_err: Result<(), &str> = {
                let _guard = GlStateGuard::enter(&gl, caps);
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                gl.use_program(None);
                gl.bind_vertex_array(None);
                gl.viewport(0, 0, 10, 10);
                gl.color_mask(false, false, false, false);
                gl.disable(glow::DEPTH_TEST);
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 8);
                Err("simulated draw error")
            };
            assert!(sim_err.is_err());
            assert_eq!(snapshot_gl(&gl, caps), before);

            // 4) Panic unwinding inside GlStateGuard restores mutated state.
            let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = GlStateGuard::enter(&gl, caps);
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.enable(glow::BLEND);
                if caps.supports_polygon_mode {
                    gl.polygon_mode(glow::FRONT_AND_BACK, glow::FILL);
                }
                panic!("simulated panic during draw");
            }));
            assert!(panic_res.is_err());
            assert_eq!(snapshot_gl(&gl, caps), before);

            // 5) destroy() while host GL state is live restores state.
            session.destroy();
            assert_eq!(snapshot_gl(&gl, caps), before);

            // Clean up host test GL objects.
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.use_program(None);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            if let Some(s) = sampler {
                gl.bind_sampler(0, None);
                gl.delete_sampler(s);
            }
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.delete_framebuffer(draw_fbo);
            gl.delete_framebuffer(read_fbo);
            gl.delete_texture(draw_tex);
            gl.delete_texture(read_tex);
            gl.delete_texture(tex0);
            gl.delete_texture(tex1);
            gl.delete_buffer(vbo);
            gl.delete_buffer(ebo);
            gl.delete_buffer(pbo);
            gl.delete_vertex_array(vao);
            gl.delete_program(program);
        }

        assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
    }

    #[test]
    fn renders_canvas_primitives_and_resets_each_frame() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wnd = TestGlContext::new(320, 240);
        let gl = load_gl_context().expect("load active WGL context");
        let mut session = FrameSession::new(OpenGlPresenter::new).expect("init OpenGL presenter");

        let size = wnd.client_size();
        let (w, h) = (size[0] as i32, size[1] as i32);
        let red = crate::Color::rgba8(255, 0, 0, 255);
        let green = crate::Color::rgba8(0, 255, 0, 255);
        let blue = crate::Color::rgba8(0, 0, 255, 255);
        let yellow = crate::Color::rgba8(255, 255, 0, 255);

        // Frame 1: draw line, outline rect, filled rect, and text together.
        clear_default_framebuffer(&gl, w, h);
        let menu_opened = session
            .render_frame(size, &[], |ctx| {
                let canvas = ctx.canvas();
                canvas.line([20.0, 20.0], [120.0, 20.0], red, 4.0);
                canvas.rect([20.0, 50.0], [100.0, 110.0], green, 4.0);
                canvas.rect_filled([140.0, 50.0], [220.0, 110.0], blue);
                canvas.text([20.0, 140.0], yellow, "HELLO");
            })
            .expect("canvas frame 1");
        assert!(!menu_opened);

        // Red line at (70, 20).
        let line_px = read_screen_pixel(&gl, h, 70, 20);
        assert!(
            line_px[0] > 200 && line_px[1] < 40 && line_px[2] < 40,
            "line_px={line_px:?}"
        );

        // Green outline rect border at (60, 51), hollow center at (60, 80).
        let rect_edge_px = read_screen_pixel(&gl, h, 60, 51);
        assert!(
            rect_edge_px[0] < 40 && rect_edge_px[1] > 200 && rect_edge_px[2] < 40,
            "rect_edge_px={rect_edge_px:?}"
        );
        let rect_inside_px = read_screen_pixel(&gl, h, 60, 80);
        assert!(
            rect_inside_px[0] < 40 && rect_inside_px[1] < 40 && rect_inside_px[2] < 40,
            "rect_inside_px={rect_inside_px:?}"
        );

        // Blue filled rect center at (180, 80).
        let filled_px = read_screen_pixel(&gl, h, 180, 80);
        assert!(
            filled_px[0] < 40 && filled_px[1] < 40 && filled_px[2] > 200,
            "filled_px={filled_px:?}"
        );

        // Yellow text region around (20..100, 138..160) has yellow pixels (R & G bright, B dark).
        let text_pixels = read_pixels_rgba(&gl, 20, h - 160, 80, 22);
        assert!(
            text_pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] > 180 && px[1] > 180 && px[2] < 40),
            "expected yellow text pixels in text bounding box"
        );

        // Frame 2: omit line, outline rect, and text; keep filled rect and overlap its right half with a menu window.
        clear_default_framebuffer(&gl, w, h);
        let menu_opened = session
            .render_frame(size, &[], |ctx| {
                ctx.canvas()
                    .rect_filled([140.0, 50.0], [220.0, 110.0], blue);
                ctx.menu(|ui| {
                    ui.window("Z-Order Check")
                        .position([180.0, 40.0], dear_imgui_rs::Condition::Always)
                        .size([100.0, 90.0], dear_imgui_rs::Condition::Always)
                        .build(|| ui.text("Menu on top"));
                });
            })
            .expect("canvas frame 2");
        assert!(menu_opened);

        // Omitted primitives must be gone (back to clear background ~(26, 26, 26)).
        assert!(!has_non_background_pixels(&gl, 15, h - 25, 110, 10));
        assert!(!has_non_background_pixels(&gl, 15, h - 115, 90, 70));
        assert!(!has_non_background_pixels(&gl, 20, h - 160, 80, 22));
        // Uncovered left half of the kept filled rect stays bright blue; overlapped right half is covered by menu.
        let kept_px = read_screen_pixel(&gl, h, 160, 80);
        assert!(
            kept_px[0] < 40 && kept_px[1] < 40 && kept_px[2] > 200,
            "kept_px={kept_px:?}"
        );
        let covered_px = read_screen_pixel(&gl, h, 200, 80);
        assert!(
            covered_px[2] < 100,
            "expected menu window to cover blue canvas rect, covered_px={covered_px:?}"
        );

        session.destroy();
        assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
    }

    #[test]
    fn presenter_init_fails_without_current_context() {
        let _lock = crate::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unsafe {
            wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
        }
        assert!(FrameSession::new(OpenGlPresenter::new).is_err());
    }
}
