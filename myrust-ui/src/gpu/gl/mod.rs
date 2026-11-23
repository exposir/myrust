//! OpenGL/WebGL2 backend for the shared GPU instance stream.

use std::collections::HashMap;

use glow::HasContext;

use super::{
    BackdropPlan, Builder, Frame, GradientTable, MaskAtlas, ATLAS_SIZE, INSTANCE_FLOATS,
    LUT_ROWS,
};
use crate::paint::{Color, DisplayList};
use crate::render::{Damage, RenderError, RenderSize, RenderStats};

const SCENE_SHADER: &str = include_str!("scene.glsl");
const STRIDE: i32 = (INSTANCE_FLOATS * 4) as i32;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImageKey {
    id: String,
    version: u64,
    grayscale: bool,
}

struct ImageTexture {
    texture: glow::Texture,
}

struct PassProgram {
    program: glow::Program,
    source: Option<glow::UniformLocation>,
    origin: Option<glow::UniformLocation>,
    limit: Option<glow::UniformLocation>,
    shift: Option<glow::UniformLocation>,
    down: Option<glow::UniformLocation>,
    mode: Option<glow::UniformLocation>,
    dir: Option<glow::UniformLocation>,
    radius: Option<glow::UniformLocation>,
    sigma: Option<glow::UniformLocation>,
}

impl PassProgram {
    unsafe fn set_down(
        &self,
        gl: &glow::Context,
        origin: [i32; 2],
        limit: [i32; 2],
        shift: [i32; 2],
        down: i32,
        mode: i32,
    ) {
        gl.use_program(Some(self.program));
        gl.uniform_1_i32(self.source.as_ref(), 0);
        gl.uniform_2_i32(self.origin.as_ref(), origin[0], origin[1]);
        gl.uniform_2_i32(self.limit.as_ref(), limit[0], limit[1]);
        gl.uniform_2_i32(self.shift.as_ref(), shift[0], shift[1]);
        gl.uniform_1_i32(self.down.as_ref(), down);
        gl.uniform_1_i32(self.mode.as_ref(), mode);
    }

    unsafe fn set_blur(
        &self,
        gl: &glow::Context,
        limit: [i32; 2],
        dir: [i32; 2],
        radius: i32,
        sigma: f32,
    ) {
        gl.use_program(Some(self.program));
        gl.uniform_1_i32(self.source.as_ref(), 0);
        gl.uniform_2_i32(self.limit.as_ref(), limit[0], limit[1]);
        gl.uniform_2_i32(self.dir.as_ref(), dir[0], dir[1]);
        gl.uniform_1_i32(self.radius.as_ref(), radius);
        gl.uniform_1_f32(self.sigma.as_ref(), sigma);
    }
}

/// OpenGL ES 3.0 / WebGL2 renderer for a shared instance frame.
pub struct GlRenderer {
    gl: glow::Context,
    builder: Builder,
    program: glow::Program,
    dual_program: Option<glow::Program>,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    atlas: glow::Texture,
    color_atlas: glow::Texture,
    lut: glow::Texture,
    white: glow::Texture,
    backdrop: glow::Texture,
    backdrop_temp: glow::Texture,
    backdrop_framebuffer: glow::Framebuffer,
    backdrop_temp_framebuffer: glow::Framebuffer,
    backdrop_size: (u32, u32),
    grab: glow::Texture,
    grab_size: (u32, u32),
    pass_vao: glow::VertexArray,
    down_program: PassProgram,
    blur_program: PassProgram,
    front_texture: glow::Texture,
    front_framebuffer: glow::Framebuffer,
    front_size: RenderSize,
    atlas_revision: u64,
    lut_revision: u64,
    images: HashMap<ImageKey, ImageTexture>,
    size: RenderSize,
    uniform_size: Option<glow::UniformLocation>,
    uniform_lut_rows: Option<glow::UniformLocation>,
    dual_uniform_size: Option<glow::UniformLocation>,
    dual_uniform_lut_rows: Option<glow::UniformLocation>,
    dual: bool,
    last_stats: RenderStats,
    #[cfg(target_arch = "wasm32")]
    debug_instances: Vec<f32>,
}

impl std::fmt::Debug for GlRenderer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GlRenderer")
            .field("size", &self.size)
            .field("batches", &self.last_stats.draw_calls)
            .field("dual_source", &self.dual)
            .finish_non_exhaustive()
    }
}

impl GlRenderer {
    /// Creates shader, buffers, and textures over an already current context.
    ///
    /// The context may be native OpenGL ES through EGL or a browser WebGL2
    /// context wrapped by glow.
    pub fn new(gl: glow::Context, size: RenderSize) -> Result<Self, RenderError> {
        Self::new_with_engine(gl, size, crate::text::platform_text_engine_option())
    }

    /// Creates the shader and buffers with an optional platform text engine.
    pub fn new_with_engine(
        gl: glow::Context,
        size: RenderSize,
        text_engine: Option<Box<dyn crate::text::engine::TextEngine>>,
    ) -> Result<Self, RenderError> {
        unsafe {
            let dual = has_dual_source(&gl);
            let program = compile_program(&gl, false)?;
            let dual_program = if dual {
                compile_program(&gl, true).ok()
            } else {
                None
            };
            let dual = dual_program.is_some();
            let vao = gl
                .create_vertex_array()
                .map_err(|error| backend_error(format!("create VAO: {error}")))?;
            let vbo = gl
                .create_buffer()
                .map_err(|error| backend_error(format!("create VBO: {error}")))?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                &[0; INSTANCE_FLOATS * 4],
                glow::DYNAMIC_DRAW,
            );
            for location in 0..14 {
                gl.enable_vertex_attrib_array(location);
                gl.vertex_attrib_pointer_f32(
                    location,
                    4,
                    glow::FLOAT,
                    false,
                    STRIDE,
                    location as i32 * 16,
                );
                gl.vertex_attrib_divisor(location, 1);
            }
            gl.bind_vertex_array(None);

            let atlas = create_texture(&gl, glow::R8, ATLAS_SIZE, ATLAS_SIZE)?;
            let color_atlas = create_texture(&gl, glow::RGBA8, ATLAS_SIZE, ATLAS_SIZE)?;
            set_texture_nearest(&gl, atlas);
            set_texture_nearest(&gl, color_atlas);
            let lut = create_texture(&gl, glow::RGBA8, super::LUT_WIDTH, LUT_ROWS)?;
            let white = create_texture(&gl, glow::RGBA8, 1, 1)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(white));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                1,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&[255, 255, 255, 255])),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
            let (backdrop, backdrop_framebuffer) =
                create_target(&gl, 1, 1, "backdrop")?;
            let (backdrop_temp, backdrop_temp_framebuffer) =
                create_target(&gl, 1, 1, "backdrop temp")?;
            let grab = create_texture(&gl, glow::RGBA8, 1, 1)?;
            let pass_vao = gl
                .create_vertex_array()
                .map_err(|error| backend_error(format!("create pass VAO: {error}")))?;
            let down_program = compile_pass_program(&gl, "DOWN")?;
            let blur_program = compile_pass_program(&gl, "BLUR")?;

            let (front_texture, front_framebuffer) = create_front_target(&gl, size)?;

            gl.use_program(Some(program));
            let uniform_size = gl.get_uniform_location(program, "u_size");
            let uniform_lut_rows = gl.get_uniform_location(program, "u_lut_rows");
            bind_scene_samplers(&gl, program);
            let dual_uniform_size = dual_program
                .and_then(|program| gl.get_uniform_location(program, "u_size"));
            let dual_uniform_lut_rows = dual_program
                .and_then(|program| gl.get_uniform_location(program, "u_lut_rows"));
            if let Some(program) = dual_program {
                gl.use_program(Some(program));
                bind_scene_samplers(&gl, program);
            }
            gl.use_program(None);

            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);

            let mut builder = Builder::new();
            if let Some(engine) = text_engine {
                builder.set_engine(engine);
            }
            Ok(Self {
                gl,
                builder,
                program,
                dual_program,
                vao,
                vbo,
                atlas,
                color_atlas,
                lut,
                white,
                backdrop,
                backdrop_temp,
                backdrop_framebuffer,
                backdrop_temp_framebuffer,
                backdrop_size: (1, 1),
                grab,
                grab_size: (1, 1),
                pass_vao,
                down_program,
                blur_program,
                front_texture,
                front_framebuffer,
                front_size: size,
                atlas_revision: 0,
                lut_revision: 0,
                images: HashMap::new(),
                size,
                uniform_size,
                uniform_lut_rows,
                dual_uniform_size,
                dual_uniform_lut_rows,
                dual,
                last_stats: RenderStats::default(),
                #[cfg(target_arch = "wasm32")]
                debug_instances: Vec::new(),
            })
        }
    }

    /// Returns the target size.
    pub fn size(&self) -> RenderSize {
        self.size
    }

    /// Returns whether per-channel second-source blending is available.
    pub fn dual_source_enabled(&self) -> bool {
        self.dual
    }

    /// Enables or disables row bands for large shadow masks.
    pub fn set_bands_enabled(&mut self, enabled: bool) {
        self.builder.set_bands_enabled(enabled);
    }

    /// Enables or disables conservative occlusion culling.
    pub fn set_cull_enabled(&mut self, enabled: bool) {
        self.builder.set_cull_enabled(enabled);
    }

    /// Resizes the target without recreating GL objects.
    pub fn resize(&mut self, size: RenderSize) {
        self.size = size;
        self.atlas_revision = 0;
        self.lut_revision = 0;
    }

    /// Renders a display list and returns the instance statistics.
    pub fn render(
        &mut self,
        display: &DisplayList,
        damage: &Damage,
        background: Color,
    ) -> Result<RenderStats, RenderError> {
        if self.size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: self.size.width,
                height: self.size.height,
            });
        }
        let frame = self.builder.build(display, self.size, damage, background)?;
        #[cfg(target_arch = "wasm32")]
        {
            self.debug_instances.clone_from(&frame.instances);
        }
        if damage.is_empty() {
            self.last_stats = frame.stats.clone();
            return Ok(frame.stats);
        }
        unsafe {
            self.ensure_front_target()?;
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(self.front_framebuffer));
        }
        if damage.is_full() {
            unsafe {
                self.gl
                    .viewport(0, 0, self.size.width as i32, self.size.height as i32);
                self.gl.disable(glow::SCISSOR_TEST);
                self.gl.clear_color(
                    f32::from(background.r) / 255.0,
                    f32::from(background.g) / 255.0,
                    f32::from(background.b) / 255.0,
                    f32::from(background.a) / 255.0,
                );
                self.gl.clear(glow::COLOR_BUFFER_BIT);
            }
        }
        if frame.batches.is_empty() {
            // A partial frame may only repaint its background, with no
            // display-list instance inside the damaged rectangles. It still
            // has to reach the default framebuffer: the front target is an
            // offscreen FBO and the browser or window surface shows the blit.
            unsafe {
                self.present_front()?;
            }
            self.last_stats = frame.stats.clone();
            return Ok(frame.stats);
        }
        unsafe {
            self.upload_atlas()?;
            self.upload_gradients()?;
            self.upload_instances(&frame)?;
            self.upload_images(&frame)?;

            self.gl
                .viewport(0, 0, self.size.width as i32, self.size.height as i32);
            self.gl.enable(glow::SCISSOR_TEST);
            self.gl.use_program(Some(self.program));
            self.gl.bind_vertex_array(Some(self.vao));
            self.gl.uniform_2_f32(
                self.uniform_size.as_ref(),
                self.size.width as f32,
                self.size.height as f32,
            );
            self.gl
                .uniform_1_f32(self.uniform_lut_rows.as_ref(), LUT_ROWS as f32);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.lut));
            self.gl.active_texture(glow::TEXTURE3);
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.color_atlas));

            let mut dual = false;
            for batch in &frame.batches {
                let want_dual = batch.dual_source && self.dual_program.is_some();
                if want_dual != dual {
                    dual = want_dual;
                    let program = if dual {
                        self.dual_program.unwrap_or(self.program)
                    } else {
                        self.program
                    };
                    self.gl.use_program(Some(program));
                    let (size, rows) = if dual {
                        (&self.dual_uniform_size, &self.dual_uniform_lut_rows)
                    } else {
                        (&self.uniform_size, &self.uniform_lut_rows)
                    };
                    self.gl.uniform_2_f32(
                        size.as_ref(),
                        self.size.width as f32,
                        self.size.height as f32,
                    );
                    self.gl.uniform_1_f32(rows.as_ref(), LUT_ROWS as f32);
                }

                if let Some(plan) = batch.backdrop {
                    self.prepare_backdrop(plan)?;
                    dual = false;
                }
                self.gl.active_texture(glow::TEXTURE4);
                self.gl.bind_texture(
                    glow::TEXTURE_2D,
                    Some(if batch.backdrop.is_some() {
                        self.backdrop
                    } else {
                        self.white
                    }),
                );

                if batch.hole {
                    self.gl.enable(glow::BLEND);
                    self.gl.blend_func(glow::ZERO, glow::ONE_MINUS_SRC_ALPHA);
                } else {
                    self.gl.enable(glow::BLEND);
                    if dual {
                        self.gl.blend_func_separate(
                            glow::ONE,
                            glow::ONE_MINUS_SRC1_COLOR,
                            glow::ONE,
                            glow::ONE_MINUS_SRC1_ALPHA,
                        );
                    } else if batch.dual_source {
                        self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                    } else {
                        // Every kind writes premultiplied color, as mygo does.
                        self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                    }
                }

                // GL's scissor origin is bottom-left; batches are top-left.
                let y = self.size.height as i32 - batch.scissor.y as i32
                    - batch.scissor.height as i32;
                self.gl.scissor(
                    batch.scissor.x as i32,
                    y.max(0),
                    batch.scissor.width as i32,
                    batch.scissor.height as i32,
                );

                self.gl.active_texture(glow::TEXTURE2);
                let image = batch.image.as_ref().and_then(|source| {
                    self.images
                        .get(&ImageKey {
                            id: source.as_str().to_owned(),
                            version: source.version(),
                            grayscale: batch.grayscale,
                        })
                        .map(|entry| entry.texture)
                });
                self.gl
                    .bind_texture(glow::TEXTURE_2D, Some(image.unwrap_or(self.white)));

                // WebGL2 has no base-instance draw. Move each attribute's
                // fetch to the batch's first instance.
                self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
                for location in 0..14 {
                    self.gl.vertex_attrib_pointer_f32(
                        location,
                        4,
                        glow::FLOAT,
                        false,
                        STRIDE,
                        batch.first as i32 * STRIDE + location as i32 * 16,
                    );
                }
                self.gl
                    .draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, batch.count as i32);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
            self.gl.disable(glow::SCISSOR_TEST);
            self.present_front()?;
        }
        self.last_stats = frame.stats.clone();
        Ok(frame.stats)
    }

    /// Returns the instances of the last built frame.
    #[cfg(target_arch = "wasm32")]
    pub fn debug_instances(&self) -> &[f32] {
        &self.debug_instances
    }

    /// Reads the current framebuffer as top-down RGBA8.
    pub fn read_rgba(&self) -> Result<Vec<u8>, RenderError> {
        let width = self.size.width as usize;
        let height = self.size.height as usize;
        let mut pixels = vec![0_u8; width * height * 4];
        unsafe {
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(self.front_framebuffer));
            self.gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixels)),
            );
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        let row = width * 4;
        for y in 0..height / 2 {
            let top = y * row;
            let bottom = (height - 1 - y) * row;
            for x in 0..row {
                pixels.swap(top + x, bottom + x);
            }
        }
        Ok(pixels)
    }

    /// Copies the backdrop area from the front target, averages its squares
    /// and blurs it along rows and columns on the GPU, as mygo's down and
    /// blur passes do. The resulting texture is bound to unit 4 by the caller.
    unsafe fn prepare_backdrop(&mut self, plan: BackdropPlan) -> Result<(), RenderError> {
        let area_width = plan.width;
        let area_height = plan.height;
        let down_width = area_width.div_ceil(plan.down);
        let down_height = area_height.div_ceil(plan.down);
        if area_width == 0 || area_height == 0 || down_width == 0 || down_height == 0 {
            return Ok(());
        }
        self.bind_backdrop_targets(area_width, area_height, down_width, down_height);

        self.gl
            .bind_framebuffer(glow::FRAMEBUFFER, Some(self.front_framebuffer));
        self.gl.active_texture(glow::TEXTURE0);
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.grab));
        let gl_y = self.size.height as i32 - plan.y as i32 - plan.height as i32;
        self.gl.copy_tex_sub_image_2d(
            glow::TEXTURE_2D,
            0,
            0,
            0,
            plan.x as i32,
            gl_y,
            area_width as i32,
            area_height as i32,
        );

        self.gl.disable(glow::BLEND);
        self.gl.disable(glow::SCISSOR_TEST);
        self.gl.bind_vertex_array(Some(self.pass_vao));
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.grab));
        self.gl
            .bind_framebuffer(glow::FRAMEBUFFER, Some(self.backdrop_framebuffer));
        self.gl.viewport(0, 0, down_width as i32, down_height as i32);
        self.down_program.set_down(
            &self.gl,
            [0, 0],
            [area_width as i32 - 1, area_height as i32 - 1],
            [0, area_height as i32 - 1],
            plan.down as i32,
            0,
        );
        self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        if plan.radius > 0 {
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(self.backdrop_temp_framebuffer));
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.backdrop));
            self.blur_program.set_blur(
                &self.gl,
                [down_width as i32 - 1, down_height as i32 - 1],
                [1, 0],
                plan.radius as i32,
                plan.sigma,
            );
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(self.backdrop_framebuffer));
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.backdrop_temp));
            self.blur_program.set_blur(
                &self.gl,
                [down_width as i32 - 1, down_height as i32 - 1],
                [0, 1],
                plan.radius as i32,
                plan.sigma,
            );
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }

        self.gl
            .bind_framebuffer(glow::FRAMEBUFFER, Some(self.front_framebuffer));
        self.gl.viewport(0, 0, self.size.width as i32, self.size.height as i32);
        self.gl.enable(glow::SCISSOR_TEST);
        self.gl.use_program(Some(self.program));
        self.gl.bind_vertex_array(Some(self.vao));
        self.gl.uniform_2_f32(
            self.uniform_size.as_ref(),
            self.size.width as f32,
            self.size.height as f32,
        );
        self.gl
            .uniform_1_f32(self.uniform_lut_rows.as_ref(), LUT_ROWS as f32);
        self.gl.active_texture(glow::TEXTURE0);
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
        self.gl.active_texture(glow::TEXTURE1);
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.lut));
        self.gl.active_texture(glow::TEXTURE3);
        self.gl
            .bind_texture(glow::TEXTURE_2D, Some(self.color_atlas));
        Ok(())
    }

    unsafe fn bind_backdrop_targets(
        &mut self,
        area_width: u32,
        area_height: u32,
        down_width: u32,
        down_height: u32,
    ) {
        if self.grab_size != (area_width, area_height) {
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.grab));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                area_width as i32,
                area_height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            self.grab_size = (area_width, area_height);
        }
        if self.backdrop_size != (down_width, down_height) {
            for texture in [self.backdrop, self.backdrop_temp] {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    down_width as i32,
                    down_height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
            }
            self.backdrop_size = (down_width, down_height);
        }
        self.gl.bind_texture(glow::TEXTURE_2D, None);
    }

    unsafe fn upload_atlas(&mut self) -> Result<(), RenderError> {
        let atlas: &MaskAtlas = self.builder.atlas();
        if self.atlas_revision == atlas.revision() {
            return Ok(());
        }
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
        self.gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::R8 as i32,
            ATLAS_SIZE as i32,
            ATLAS_SIZE as i32,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(atlas.pixels())),
        );
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.color_atlas));
        self.gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            ATLAS_SIZE as i32,
            ATLAS_SIZE as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(atlas.color_pixels())),
        );
        self.atlas_revision = atlas.revision();
        Ok(())
    }

    unsafe fn ensure_front_target(&mut self) -> Result<(), RenderError> {
        if self.front_size == self.size {
            return Ok(());
        }
        self.gl.delete_texture(self.front_texture);
        self.gl.delete_framebuffer(self.front_framebuffer);
        let (texture, framebuffer) = create_front_target(&self.gl, self.size)?;
        self.front_texture = texture;
        self.front_framebuffer = framebuffer;
        self.front_size = self.size;
        Ok(())
    }

    unsafe fn present_front(&self) -> Result<(), RenderError> {
        self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.front_framebuffer));
        self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
        self.gl.blit_framebuffer(
            0,
            0,
            self.size.width as i32,
            self.size.height as i32,
            0,
            0,
            self.size.width as i32,
            self.size.height as i32,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );
        self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
        self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        Ok(())
    }

    unsafe fn upload_gradients(&mut self) -> Result<(), RenderError> {
        let gradients: &GradientTable = self.builder.gradients();
        if self.lut_revision == gradients.revision() {
            return Ok(());
        }
        self.gl.bind_texture(glow::TEXTURE_2D, Some(self.lut));
        self.gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            super::LUT_WIDTH as i32,
            LUT_ROWS as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(gradients.pixels())),
        );
        self.lut_revision = gradients.revision();
        Ok(())
    }

    unsafe fn upload_instances(&mut self, frame: &Frame) -> Result<(), RenderError> {
        let mut bytes = Vec::with_capacity(frame.instances.len() * 4);
        for value in &frame.instances {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
        self.gl
            .buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::DYNAMIC_DRAW);
        Ok(())
    }

    unsafe fn upload_images(&mut self, frame: &Frame) -> Result<(), RenderError> {
        for batch in &frame.batches {
            let Some(source) = &batch.image else {
                continue;
            };
            let key = ImageKey {
                id: source.as_str().to_owned(),
                version: source.version(),
                grayscale: batch.grayscale,
            };
            if self.images.contains_key(&key) {
                continue;
            }
            let Some(data) = source.data() else {
                continue;
            };
            let texture = create_texture(&self.gl, glow::RGBA8, data.width(), data.height())?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                data.width() as i32,
                data.height() as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data.pixels())),
            );
            self.images.insert(key, ImageTexture { texture });
        }
        Ok(())
    }
}

impl Drop for GlRenderer {
    fn drop(&mut self) {
        unsafe {
            for image in self.images.values() {
                self.gl.delete_texture(image.texture);
            }
            self.gl.delete_texture(self.atlas);
            self.gl.delete_texture(self.color_atlas);
            self.gl.delete_texture(self.lut);
            self.gl.delete_texture(self.white);
            self.gl.delete_texture(self.backdrop);
            self.gl.delete_texture(self.backdrop_temp);
            self.gl.delete_texture(self.grab);
            self.gl.delete_framebuffer(self.backdrop_framebuffer);
            self.gl.delete_framebuffer(self.backdrop_temp_framebuffer);
            self.gl.delete_vertex_array(self.pass_vao);
            self.gl.delete_program(self.down_program.program);
            self.gl.delete_program(self.blur_program.program);
            self.gl.delete_buffer(self.vbo);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_program(self.program);
            if let Some(program) = self.dual_program {
                self.gl.delete_program(program);
            }
        }
    }
}

unsafe fn has_dual_source(gl: &glow::Context) -> bool {
    let extensions = gl.get_parameter_string(glow::EXTENSIONS);
    extensions.split_whitespace().any(|extension| {
        matches!(
            extension,
            "GL_EXT_blend_func_extended"
                | "GL_ARB_blend_func_extended"
                | "WEBGL_blend_func_extended"
        )
    })
}

unsafe fn bind_scene_samplers(gl: &glow::Context, program: glow::Program) {
    gl.uniform_1_i32(gl.get_uniform_location(program, "u_atlas").as_ref(), 0);
    gl.uniform_1_i32(gl.get_uniform_location(program, "u_lut").as_ref(), 1);
    gl.uniform_1_i32(gl.get_uniform_location(program, "u_image").as_ref(), 2);
    gl.uniform_1_i32(
        gl.get_uniform_location(program, "u_color_atlas").as_ref(),
        3,
    );
    gl.uniform_1_i32(gl.get_uniform_location(program, "u_backdrop").as_ref(), 4);
}

unsafe fn set_texture_nearest(gl: &glow::Context, texture: glow::Texture) {
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::NEAREST as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::NEAREST as i32,
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
}

unsafe fn create_texture(
    gl: &glow::Context,
    internal_format: u32,
    width: u32,
    height: u32,
) -> Result<glow::Texture, RenderError> {
    let texture = gl
        .create_texture()
        .map_err(|error| backend_error(format!("create texture: {error}")))?;
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::LINEAR as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::LINEAR as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_S,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_WRAP_T,
        glow::CLAMP_TO_EDGE as i32,
    );
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        internal_format as i32,
        width as i32,
        height as i32,
        0,
        if internal_format == glow::R8 {
            glow::RED
        } else {
            glow::RGBA
        },
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(None),
    );
    gl.bind_texture(glow::TEXTURE_2D, None);
    Ok(texture)
}

unsafe fn create_front_target(
    gl: &glow::Context,
    size: RenderSize,
) -> Result<(glow::Texture, glow::Framebuffer), RenderError> {
    let texture = create_texture(gl, glow::RGBA8, size.width, size.height)?;
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::NEAREST as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::NEAREST as i32,
    );
    let framebuffer = gl
        .create_framebuffer()
        .map_err(|error| backend_error(format!("create front framebuffer: {error}")))?;
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
    gl.framebuffer_texture_2d(
        glow::FRAMEBUFFER,
        glow::COLOR_ATTACHMENT0,
        glow::TEXTURE_2D,
        Some(texture),
        0,
    );
    let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    gl.bind_texture(glow::TEXTURE_2D, None);
    if status != glow::FRAMEBUFFER_COMPLETE {
        gl.delete_framebuffer(framebuffer);
        gl.delete_texture(texture);
        return Err(backend_error(format!(
            "front framebuffer incomplete: 0x{status:04x}"
        )));
    }
    Ok((texture, framebuffer))
}

unsafe fn create_target(
    gl: &glow::Context,
    width: u32,
    height: u32,
    label: &str,
) -> Result<(glow::Texture, glow::Framebuffer), RenderError> {
    let texture = create_texture(gl, glow::RGBA8, width, height)?;
    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MIN_FILTER,
        glow::NEAREST as i32,
    );
    gl.tex_parameter_i32(
        glow::TEXTURE_2D,
        glow::TEXTURE_MAG_FILTER,
        glow::NEAREST as i32,
    );
    let framebuffer = gl
        .create_framebuffer()
        .map_err(|error| backend_error(format!("create {label} framebuffer: {error}")))?;
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
    gl.framebuffer_texture_2d(
        glow::FRAMEBUFFER,
        glow::COLOR_ATTACHMENT0,
        glow::TEXTURE_2D,
        Some(texture),
        0,
    );
    let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    gl.bind_texture(glow::TEXTURE_2D, None);
    if status != glow::FRAMEBUFFER_COMPLETE {
        gl.delete_framebuffer(framebuffer);
        gl.delete_texture(texture);
        return Err(backend_error(format!(
            "{label} framebuffer incomplete: 0x{status:04x}"
        )));
    }
    Ok((texture, framebuffer))
}

unsafe fn compile_pass_program(
    gl: &glow::Context,
    pass: &str,
) -> Result<PassProgram, RenderError> {
    let program = gl
        .create_program()
        .map_err(|error| backend_error(format!("create {pass} program: {error}")))?;
    let mut shaders = Vec::new();
    for (kind, define) in [
        (glow::VERTEX_SHADER, "PASS_VERTEX"),
        (glow::FRAGMENT_SHADER, pass),
    ] {
        let label = if kind == glow::VERTEX_SHADER {
            "pass vertex"
        } else {
            "pass fragment"
        };
        let shader = gl
            .create_shader(kind)
            .map_err(|error| backend_error(format!("create {label} shader: {error}")))?;
        let source = SCENE_SHADER.replacen(
            "#version 300 es",
            &format!("#version 300 es\n#define {define}"),
            1,
        );
        gl.shader_source(shader, &source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            for shader in shaders {
                gl.delete_shader(shader);
            }
            gl.delete_program(program);
            return Err(backend_error(format!(
                "{pass} {label} shader compile failed: {log}"
            )));
        }
        gl.attach_shader(program, shader);
        shaders.push(shader);
    }
    gl.link_program(program);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        for shader in shaders {
            gl.delete_shader(shader);
        }
        gl.delete_program(program);
        return Err(backend_error(format!("{pass} program link failed: {log}")));
    }
    for shader in shaders {
        gl.detach_shader(program, shader);
        gl.delete_shader(shader);
    }
    gl.use_program(Some(program));
    gl.uniform_1_i32(gl.get_uniform_location(program, "u_src").as_ref(), 0);
    gl.use_program(None);
    Ok(PassProgram {
        program,
        source: gl.get_uniform_location(program, "u_src"),
        origin: gl.get_uniform_location(program, "u_origin"),
        limit: gl.get_uniform_location(program, "u_limit"),
        shift: gl.get_uniform_location(program, "u_shift"),
        down: gl.get_uniform_location(program, "u_down"),
        mode: gl.get_uniform_location(program, "u_mode"),
        dir: gl.get_uniform_location(program, "u_dir"),
        radius: gl.get_uniform_location(program, "u_radius"),
        sigma: gl.get_uniform_location(program, "u_sigma"),
    })
}

unsafe fn compile_program(gl: &glow::Context, dual: bool) -> Result<glow::Program, RenderError> {
    let program = gl
        .create_program()
        .map_err(|error| backend_error(format!("create program: {error}")))?;
    let mut shaders = Vec::new();
    for (kind, label) in [
        (glow::VERTEX_SHADER, "vertex"),
        (glow::FRAGMENT_SHADER, "fragment"),
    ] {
        let shader = gl
            .create_shader(kind)
            .map_err(|error| backend_error(format!("create {label} shader: {error}")))?;
        let stage = if kind == glow::VERTEX_SHADER {
            "VERTEX_STAGE"
        } else {
            "FRAGMENT_STAGE"
        };
        let defines = if dual {
            format!(
                "#define {stage}\n#define DUAL\n#extension GL_EXT_blend_func_extended : require"
            )
        } else {
            format!("#define {stage}")
        };
        let source = SCENE_SHADER.replacen(
            "#version 300 es",
            &format!("#version 300 es\n{defines}"),
            1,
        );
        gl.shader_source(shader, &source);
        gl.compile_shader(shader);
        if !gl.get_shader_compile_status(shader) {
            let log = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            for shader in shaders {
                gl.delete_shader(shader);
            }
            gl.delete_program(program);
            return Err(backend_error(format!(
                "{label} shader compile failed: {log}"
            )));
        }
        gl.attach_shader(program, shader);
        shaders.push(shader);
    }
    gl.link_program(program);
    if !gl.get_program_link_status(program) {
        let log = gl.get_program_info_log(program);
        for shader in shaders {
            gl.delete_shader(shader);
        }
        gl.delete_program(program);
        return Err(backend_error(format!("scene program link failed: {log}")));
    }
    for shader in shaders {
        gl.detach_shader(program, shader);
        gl.delete_shader(shader);
    }
    Ok(program)
}

fn backend_error(message: impl Into<String>) -> RenderError {
    RenderError::BackendFailure {
        message: message.into(),
    }
}

#[cfg(all(not(target_arch = "wasm32"), target_os = "linux"))]
pub mod egl;
#[cfg(target_arch = "wasm32")]
pub mod web;
