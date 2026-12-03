use dear_imgui_glow::GlVersion;
use glow::{Context, HasContext};

/// OpenGL context capabilities needed to capture and restore state without generating GL errors.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GlCapabilities {
    pub(crate) supports_sampler_objects: bool,
    pub(crate) supports_polygon_mode: bool,
    pub(crate) separate_polygon_modes: bool,
    pub(crate) supports_primitive_restart: bool,
    pub(crate) supports_framebuffer_srgb: bool,
}

impl GlCapabilities {
    /// Queries context version and extensions once for the active OpenGL context.
    pub(crate) fn detect(gl: &Context, version: GlVersion) -> Self {
        let supports_sampler_objects = version.supports_sampler_objects()
            || (!version.is_es && gl.supported_extensions().contains("GL_ARB_sampler_objects"));
        let supports_polygon_mode = version.supports_polygon_mode();
        let compat_profile = !version.is_es
            && (version.major > 3 || (version.major == 3 && version.minor >= 2))
            && (unsafe { gl.get_parameter_i32(glow::CONTEXT_PROFILE_MASK) }
                & glow::CONTEXT_COMPATIBILITY_PROFILE_BIT as i32)
                != 0;
        let separate_polygon_modes =
            supports_polygon_mode && ((version.major == 3 && version.minor <= 1) || compat_profile);

        Self {
            supports_sampler_objects,
            supports_polygon_mode,
            separate_polygon_modes,
            supports_primitive_restart: version.supports_primitive_restart(),
            supports_framebuffer_srgb: !version.is_es,
        }
    }
}

/// Snapshot of OpenGL 3.2+ Core Profile state saved before rendering and restored on drop.
#[derive(Debug, PartialEq)]
pub(crate) struct GlState {
    // Pipeline & bindings
    current_program: Option<glow::Program>,
    vertex_array_binding: Option<glow::VertexArray>,
    array_buffer_binding: Option<glow::Buffer>,
    element_array_buffer_binding: Option<glow::Buffer>,
    draw_framebuffer_binding: Option<glow::Framebuffer>,
    read_framebuffer_binding: Option<glow::Framebuffer>,

    // Textures & samplers
    active_texture: u32,
    texture_2d_active: Option<glow::Texture>,
    texture_2d_unit_0: Option<glow::Texture>,
    sampler_binding_unit_0: Option<glow::Sampler>,

    // Viewport & rasterizer
    viewport: [i32; 4],
    scissor_box: [i32; 4],
    polygon_mode: [i32; 2],
    color_write_mask: [bool; 4],

    // Capabilities & blend
    blend: bool,
    blend_src_rgb: u32,
    blend_dst_rgb: u32,
    blend_src_alpha: u32,
    blend_dst_alpha: u32,
    blend_equation_rgb: u32,
    blend_equation_alpha: u32,
    scissor_test: bool,
    depth_test: bool,
    cull_face: bool,
    stencil_test: bool,
    framebuffer_srgb: bool,
    primitive_restart: bool,

    // Pixel store
    pixel_unpack_buffer_binding: Option<glow::Buffer>,
    unpack_row_length: i32,
    unpack_alignment: i32,
    unpack_skip_pixels: i32,
    unpack_skip_rows: i32,
}

impl GlState {
    /// Reads the tracked OpenGL state non-destructively (preserving `ACTIVE_TEXTURE`).
    pub(crate) fn capture(gl: &Context, caps: GlCapabilities) -> Self {
        unsafe {
            let current_program = gl.get_parameter_program(glow::CURRENT_PROGRAM);
            let vertex_array_binding = gl.get_parameter_vertex_array(glow::VERTEX_ARRAY_BINDING);
            let array_buffer_binding = gl.get_parameter_buffer(glow::ARRAY_BUFFER_BINDING);
            let element_array_buffer_binding =
                gl.get_parameter_buffer(glow::ELEMENT_ARRAY_BUFFER_BINDING);
            let draw_framebuffer_binding =
                gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
            let read_framebuffer_binding =
                gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING);

            let active_texture = u32::try_from(gl.get_parameter_i32(glow::ACTIVE_TEXTURE))
                .ok()
                .unwrap_or(glow::TEXTURE0);
            let texture_2d_active = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let (texture_2d_unit_0, sampler_binding_unit_0) = if active_texture != glow::TEXTURE0 {
                gl.active_texture(glow::TEXTURE0);
                let tex0 = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
                let sampler0 = caps
                    .supports_sampler_objects
                    .then(|| gl.get_parameter_sampler(glow::SAMPLER_BINDING))
                    .flatten();
                gl.active_texture(active_texture);
                (tex0, sampler0)
            } else {
                let sampler0 = caps
                    .supports_sampler_objects
                    .then(|| gl.get_parameter_sampler(glow::SAMPLER_BINDING))
                    .flatten();
                (texture_2d_active, sampler0)
            };

            let mut viewport = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            let mut scissor_box = [0i32; 4];
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);

            let mut polygon_mode = [glow::FILL as i32; 2];
            if caps.supports_polygon_mode {
                gl.get_parameter_i32_slice(glow::POLYGON_MODE, &mut polygon_mode);
            }
            let color_write_mask = gl.get_parameter_bool_array(glow::COLOR_WRITEMASK);

            let blend = gl.is_enabled(glow::BLEND);
            let blend_src_rgb = gl.get_parameter_i32(glow::BLEND_SRC_RGB) as u32;
            let blend_dst_rgb = gl.get_parameter_i32(glow::BLEND_DST_RGB) as u32;
            let blend_src_alpha = gl.get_parameter_i32(glow::BLEND_SRC_ALPHA) as u32;
            let blend_dst_alpha = gl.get_parameter_i32(glow::BLEND_DST_ALPHA) as u32;
            let blend_equation_rgb = gl.get_parameter_i32(glow::BLEND_EQUATION_RGB) as u32;
            let blend_equation_alpha = gl.get_parameter_i32(glow::BLEND_EQUATION_ALPHA) as u32;

            let scissor_test = gl.is_enabled(glow::SCISSOR_TEST);
            let depth_test = gl.is_enabled(glow::DEPTH_TEST);
            let cull_face = gl.is_enabled(glow::CULL_FACE);
            let stencil_test = gl.is_enabled(glow::STENCIL_TEST);
            let framebuffer_srgb =
                caps.supports_framebuffer_srgb && gl.is_enabled(glow::FRAMEBUFFER_SRGB);
            let primitive_restart =
                caps.supports_primitive_restart && gl.is_enabled(glow::PRIMITIVE_RESTART);

            let pixel_unpack_buffer_binding =
                gl.get_parameter_buffer(glow::PIXEL_UNPACK_BUFFER_BINDING);
            let unpack_row_length = gl.get_parameter_i32(glow::UNPACK_ROW_LENGTH);
            let unpack_alignment = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
            let unpack_skip_pixels = gl.get_parameter_i32(glow::UNPACK_SKIP_PIXELS);
            let unpack_skip_rows = gl.get_parameter_i32(glow::UNPACK_SKIP_ROWS);

            Self {
                current_program,
                vertex_array_binding,
                array_buffer_binding,
                element_array_buffer_binding,
                draw_framebuffer_binding,
                read_framebuffer_binding,
                active_texture,
                texture_2d_active,
                texture_2d_unit_0,
                sampler_binding_unit_0,
                viewport,
                scissor_box,
                polygon_mode,
                color_write_mask,
                blend,
                blend_src_rgb,
                blend_dst_rgb,
                blend_src_alpha,
                blend_dst_alpha,
                blend_equation_rgb,
                blend_equation_alpha,
                scissor_test,
                depth_test,
                cull_face,
                stencil_test,
                framebuffer_srgb,
                primitive_restart,
                pixel_unpack_buffer_binding,
                unpack_row_length,
                unpack_alignment,
                unpack_skip_pixels,
                unpack_skip_rows,
            }
        }
    }

    /// Restores the captured OpenGL state in Core Profile-safe order.
    pub(crate) fn restore(&self, gl: &Context, caps: GlCapabilities) {
        unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.draw_framebuffer_binding);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, self.read_framebuffer_binding);

            if self
                .current_program
                .is_none_or(|program| gl.is_program(program))
            {
                gl.use_program(self.current_program);
            }

            // Restore VAO before ELEMENT_ARRAY_BUFFER; Core Profile rejects non-zero EBO binding on VAO 0.
            gl.bind_vertex_array(self.vertex_array_binding);
            if self.vertex_array_binding.is_some() || self.element_array_buffer_binding.is_some() {
                gl.bind_buffer(
                    glow::ELEMENT_ARRAY_BUFFER,
                    self.element_array_buffer_binding,
                );
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, self.array_buffer_binding);

            gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, self.pixel_unpack_buffer_binding);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, self.unpack_row_length);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, self.unpack_alignment);
            gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, self.unpack_skip_pixels);
            gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, self.unpack_skip_rows);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, self.texture_2d_unit_0);
            if caps.supports_sampler_objects {
                gl.bind_sampler(0, self.sampler_binding_unit_0);
            }
            if self.active_texture != glow::TEXTURE0 {
                gl.active_texture(self.active_texture);
                gl.bind_texture(glow::TEXTURE_2D, self.texture_2d_active);
            }

            gl.viewport(
                self.viewport[0],
                self.viewport[1],
                self.viewport[2],
                self.viewport[3],
            );
            gl.scissor(
                self.scissor_box[0],
                self.scissor_box[1],
                self.scissor_box[2],
                self.scissor_box[3],
            );
            gl.color_mask(
                self.color_write_mask[0],
                self.color_write_mask[1],
                self.color_write_mask[2],
                self.color_write_mask[3],
            );

            if caps.supports_polygon_mode {
                if caps.separate_polygon_modes {
                    gl.polygon_mode(glow::FRONT, self.polygon_mode[0] as u32);
                    gl.polygon_mode(glow::BACK, self.polygon_mode[1] as u32);
                } else {
                    gl.polygon_mode(glow::FRONT_AND_BACK, self.polygon_mode[0] as u32);
                }
            }

            set_cap(gl, glow::BLEND, self.blend);
            gl.blend_func_separate(
                self.blend_src_rgb,
                self.blend_dst_rgb,
                self.blend_src_alpha,
                self.blend_dst_alpha,
            );
            gl.blend_equation_separate(self.blend_equation_rgb, self.blend_equation_alpha);

            set_cap(gl, glow::SCISSOR_TEST, self.scissor_test);
            set_cap(gl, glow::DEPTH_TEST, self.depth_test);
            set_cap(gl, glow::CULL_FACE, self.cull_face);
            set_cap(gl, glow::STENCIL_TEST, self.stencil_test);
            if caps.supports_framebuffer_srgb {
                set_cap(gl, glow::FRAMEBUFFER_SRGB, self.framebuffer_srgb);
            }
            if caps.supports_primitive_restart {
                set_cap(gl, glow::PRIMITIVE_RESTART, self.primitive_restart);
            }
        }
    }
}

/// RAII guard that captures OpenGL state, applies minimal defaults for ImGui, and restores host state on drop.
pub(crate) struct GlStateGuard<'a> {
    gl: &'a Context,
    caps: GlCapabilities,
    saved: GlState,
}

impl<'a> GlStateGuard<'a> {
    /// Captures the current OpenGL state and establishes clean defaults for ImGui rendering.
    pub(crate) fn enter(gl: &'a Context, caps: GlCapabilities) -> Self {
        let saved = GlState::capture(gl, caps);
        unsafe {
            // Minimal known state for Dear ImGui (render to default framebuffer without sRGB/sampler interference).
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            if caps.supports_sampler_objects {
                gl.bind_sampler(0, None);
            }
            if caps.supports_framebuffer_srgb {
                gl.disable(glow::FRAMEBUFFER_SRGB);
            }
            gl.color_mask(true, true, true, true);
        }
        Self { gl, caps, saved }
    }
}

impl Drop for GlStateGuard<'_> {
    fn drop(&mut self) {
        self.saved.restore(self.gl, self.caps);
    }
}

unsafe fn set_cap(gl: &Context, cap: u32, enabled: bool) {
    unsafe {
        if enabled {
            gl.enable(cap);
        } else {
            gl.disable(cap);
        }
    }
}
