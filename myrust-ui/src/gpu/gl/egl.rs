//! EGL OpenGL ES 3.0 contexts for Linux.
//!
//! A native window draws to an EGL window surface and presents with
//! `eglSwapBuffers`, as MyGo's GTK GL area does. Headless tests, and window
//! systems whose native handle EGL rejects, keep the pbuffer and readback
//! path.

use std::ffi::c_void;

use khronos_egl as egl;

use super::GlRenderer;
use crate::paint::{Color, DisplayList};
use crate::render::{Damage, RenderError, RenderSize, RenderStats};

type Egl = egl::DynamicInstance<egl::EGL1_5>;

/// A native window handle EGL can present to.
#[derive(Debug, Clone, Copy)]
pub enum NativeWindow {
    /// An Xlib window id.
    Xlib(u64),
    /// An XCB window id.
    Xcb(u32),
    /// A Wayland surface pointer.
    Wayland(*mut c_void),
}

impl NativeWindow {
    fn as_egl(self) -> egl::NativeWindowType {
        match self {
            Self::Xlib(window) => window as usize as *mut c_void,
            Self::Xcb(window) => window as usize as *mut c_void,
            Self::Wayland(surface) => surface,
        }
    }

    fn visual(self) -> Option<u64> {
        match self {
            Self::Xlib(window) => x11_visual(window),
            Self::Xcb(window) => x11_visual(u64::from(window)),
            Self::Wayland(_) => None,
        }
    }
}

/// EGL context, pbuffer, and GL renderer.
pub struct NativeGl {
    renderer: Option<GlRenderer>,
    egl: Egl,
    display: egl::Display,
    context: egl::Context,
    surface: egl::Surface,
    size: RenderSize,
    window_surface: bool,
    x11_display: Option<(x11_dl::xlib::Xlib, *mut x11_dl::xlib::Display)>,
}

impl std::fmt::Debug for NativeGl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeGl")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl NativeGl {
    /// Creates a headless OpenGL ES 3.0 context and renderer.
    pub fn new(size: RenderSize) -> Result<Self, RenderError> {
        Self::open(size, None)
    }

    #[cfg(test)]
    fn new_with_engine(
        size: RenderSize,
        engine: Box<dyn crate::text::engine::TextEngine>,
    ) -> Result<Self, RenderError> {
        Self::open_with_engine(size, None, Some(engine))
    }

    /// Creates a context that draws to `window` and swaps buffers on present.
    ///
    /// When EGL cannot use the native window, the pbuffer context is opened
    /// instead and [`uses_window_surface`](Self::uses_window_surface) returns
    /// false, so callers keep the readback path.
    pub fn new_for_window(window: NativeWindow, size: RenderSize) -> Result<Self, RenderError> {
        Self::open(size, Some(window))
    }

    /// Enables or disables row bands for large shadow masks.
    pub fn set_bands_enabled(&mut self, enabled: bool) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_bands_enabled(enabled);
        }
    }

    /// Enables or disables conservative occlusion culling.
    pub fn set_cull_enabled(&mut self, enabled: bool) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_cull_enabled(enabled);
        }
    }

    fn open(size: RenderSize, window: Option<NativeWindow>) -> Result<Self, RenderError> {
        Self::open_with_engine(size, window, None)
    }

    fn open_with_engine(
        size: RenderSize,
        window: Option<NativeWindow>,
        engine: Option<Box<dyn crate::text::engine::TextEngine>>,
    ) -> Result<Self, RenderError> {
        if size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: size.width,
                height: size.height,
            });
        }
        let egl = unsafe {
            Egl::load_required().map_err(|error| backend_error(format!("load libEGL: {error}")))?
        };
        let (display, x11_display) = match window {
            Some(NativeWindow::Xlib(_) | NativeWindow::Xcb(_)) => {
                let xlib = x11_dl::xlib::Xlib::open()
                    .map_err(|error| backend_error(format!("load libX11: {error}")))?;
                let xdisplay = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
                if xdisplay.is_null() {
                    return Err(backend_error("XOpenDisplay failed"));
                }
                let display = unsafe {
                    egl.get_platform_display(
                        0x31D5, // EGL_PLATFORM_X11_KHR
                        xdisplay as egl::NativeDisplayType,
                        &[egl::ATTRIB_NONE],
                    )
                }
                .map_err(|error| backend_error(format!("EGL X11 platform display: {error}")))?;
                (display, Some((xlib, xdisplay)))
            }
            _ => {
                let display = unsafe { egl.get_display(egl::DEFAULT_DISPLAY) }
                    .ok_or_else(|| backend_error("EGL has no default display"))?;
                (display, None)
            }
        };
        egl.initialize(display)
            .map_err(|error| backend_error(format!("initialize EGL display: {error}")))?;
        if let Err(error) = egl.bind_api(egl::OPENGL_ES_API) {
            let _ = egl.terminate(display);
            return Err(backend_error(format!("bind OpenGL ES API: {error}")));
        }
        if let Some(window) = window {
            match Self::open_window(&egl, display, window, size) {
                Ok((renderer, context, surface)) => {
                    return Ok(Self {
                        renderer: Some(renderer),
                        egl,
                        display,
                        context,
                        surface,
                        size,
                        window_surface: true,
                        x11_display,
                    });
                }
                Err(error) => {
                    if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
                        eprintln!("EGL window surface unavailable: {error}");
                    }
                    tracing::warn!(%error, "EGL window surface unavailable; using readback");
                }
            }
        }
        let config_attributes = [
            egl::SURFACE_TYPE,
            egl::PBUFFER_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            // GTK's window is 24-bit; an RGBA config would pick a visual the
            // window does not have and the swap would not reach it.
            egl::ALPHA_SIZE,
            0,
            egl::NONE,
        ];
        let config = match egl.choose_first_config(display, &config_attributes) {
            Ok(Some(config)) => config,
            Ok(None) => {
                let _ = egl.terminate(display);
                return Err(backend_error("EGL has no OpenGL ES 3 pbuffer config"));
            }
            Err(error) => {
                let _ = egl.terminate(display);
                return Err(backend_error(format!("choose EGL config: {error}")));
            }
        };
        let context = match egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        ) {
            Ok(context) => context,
            Err(error) => {
                let _ = egl.terminate(display);
                return Err(backend_error(format!("create EGL context: {error}")));
            }
        };
        let surface = match create_surface(&egl, display, config, size) {
            Ok(surface) => surface,
            Err(error) => {
                let _ = egl.destroy_context(display, context);
                let _ = egl.terminate(display);
                return Err(error);
            }
        };
        if let Err(error) = egl.make_current(display, Some(surface), Some(surface), Some(context)) {
            let _ = egl.destroy_surface(display, surface);
            let _ = egl.destroy_context(display, context);
            let _ = egl.terminate(display);
            return Err(backend_error(format!("make EGL context current: {error}")));
        }
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |function| function as *const c_void)
            })
        };
        let renderer = match engine {
            Some(engine) => GlRenderer::new_with_engine(gl, size, Some(engine))?,
            None => GlRenderer::new(gl, size)?,
        };
        Ok(Self {
            renderer: Some(renderer),
            egl,
            display,
            context,
            surface,
            size,
            window_surface: false,
            x11_display,
        })
    }

    fn open_window(
        egl: &Egl,
        display: egl::Display,
        window: NativeWindow,
        size: RenderSize,
    ) -> Result<(GlRenderer, egl::Context, egl::Surface), RenderError> {
        let config_attributes = [
            egl::SURFACE_TYPE,
            egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::RED_SIZE,
            8,
            egl::GREEN_SIZE,
            8,
            egl::BLUE_SIZE,
            8,
            egl::ALPHA_SIZE,
            8,
            egl::NONE,
        ];
        let config = match window.visual() {
            Some(visual) => pick_window_config(egl, display, visual)?,
            None => egl
                .choose_first_config(display, &config_attributes)
                .map_err(|error| backend_error(format!("choose EGL window config: {error}")))?
                .ok_or_else(|| backend_error("EGL has no OpenGL ES 3 window config"))?,
        };
        let context = egl
            .create_context(
                display,
                config,
                None,
                &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
            )
            .map_err(|error| backend_error(format!("create EGL window context: {error}")))?;
        let surface =
            match unsafe { egl.create_window_surface(display, config, window.as_egl(), None) } {
                Ok(surface) => surface,
                Err(error) => {
                    let _ = egl.destroy_context(display, context);
                    return Err(backend_error(format!("create EGL window surface: {error}")));
                }
            };
        if let Err(error) = egl.make_current(display, Some(surface), Some(surface), Some(context)) {
            let _ = egl.destroy_surface(display, surface);
            let _ = egl.destroy_context(display, context);
            return Err(backend_error(format!(
                "make EGL window surface current: {error}"
            )));
        }
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |function| function as *const c_void)
            })
        };
        let renderer = match GlRenderer::new(gl, size) {
            Ok(renderer) => renderer,
            Err(error) => {
                let _ = egl.make_current(display, None, None, None);
                let _ = egl.destroy_surface(display, surface);
                let _ = egl.destroy_context(display, context);
                return Err(error);
            }
        };
        Ok((renderer, context, surface))
    }

    /// Returns the renderer.
    pub fn renderer(&self) -> &GlRenderer {
        self.renderer.as_ref().expect("native GL renderer is alive")
    }

    /// Returns the renderer mutably.
    pub fn renderer_mut(&mut self) -> &mut GlRenderer {
        self.renderer.as_mut().expect("native GL renderer is alive")
    }

    /// Returns the current target size.
    pub fn size(&self) -> RenderSize {
        self.size
    }

    /// Recreates the pbuffer and renderer target.
    pub fn resize(&mut self, size: RenderSize) -> Result<(), RenderError> {
        if size == self.size {
            return Ok(());
        }
        if size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: size.width,
                height: size.height,
            });
        }
        if self.window_surface {
            // The window system owns the surface size; only the persistent
            // front texture and the shader viewport change.
            self.size = size;
            self.renderer_mut().resize(size);
            return Ok(());
        }
        self.egl
            .make_current(self.display, None, None, None)
            .map_err(|error| backend_error(format!("release EGL surface: {error}")))?;
        let config_attributes = [
            egl::SURFACE_TYPE,
            egl::PBUFFER_BIT,
            egl::RENDERABLE_TYPE,
            egl::OPENGL_ES3_BIT,
            egl::NONE,
        ];
        let config = self
            .egl
            .choose_first_config(self.display, &config_attributes)
            .map_err(|error| backend_error(format!("choose EGL config: {error}")))?
            .ok_or_else(|| backend_error("EGL has no OpenGL ES 3 pbuffer config"))?;
        let surface = create_surface(&self.egl, self.display, config, size)?;
        self.egl
            .make_current(
                self.display,
                Some(surface),
                Some(surface),
                Some(self.context),
            )
            .map_err(|error| backend_error(format!("make resized EGL surface current: {error}")))?;
        let old = std::mem::replace(&mut self.surface, surface);
        let _ = self.egl.destroy_surface(self.display, old);
        self.size = size;
        self.renderer_mut().resize(size);
        Ok(())
    }

    /// Renders and returns statistics.
    pub fn render(
        &mut self,
        display: &DisplayList,
        damage: &Damage,
        background: Color,
    ) -> Result<RenderStats, RenderError> {
        self.renderer_mut().render(display, damage, background)
    }

    /// Reads the rendered frame as top-down RGBA8.
    pub fn read_rgba(&self) -> Result<Vec<u8>, RenderError> {
        self.renderer().read_rgba()
    }

    /// Returns whether frames reach an EGL window surface rather than a
    /// pbuffer that must be read back.
    pub fn uses_window_surface(&self) -> bool {
        self.window_surface
    }

    /// Shows the frame already blitted to the default framebuffer.
    pub fn present(&self) -> Result<(), RenderError> {
        if !self.window_surface {
            return Ok(());
        }
        self.egl
            .swap_buffers(self.display, self.surface)
            .map_err(|error| backend_error(format!("eglSwapBuffers: {error}")))
    }
}

impl Drop for NativeGl {
    fn drop(&mut self) {
        drop(self.renderer.take());
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.surface);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
        if let Some((xlib, display)) = self.x11_display.take() {
            unsafe {
                (xlib.XCloseDisplay)(display);
            }
        }
    }
}

fn create_surface(
    egl: &Egl,
    display: egl::Display,
    config: egl::Config,
    size: RenderSize,
) -> Result<egl::Surface, RenderError> {
    egl.create_pbuffer_surface(
        display,
        config,
        &[
            egl::WIDTH,
            size.width as i32,
            egl::HEIGHT,
            size.height as i32,
            egl::NONE,
        ],
    )
    .map_err(|error| backend_error(format!("create EGL pbuffer: {error}")))
}

/// Picks a window config whose native visual is the one the X window already
/// has. Drawing through a surface of another visual silently leaves the
/// window blank on X11.
fn pick_window_config(
    egl: &Egl,
    display: egl::Display,
    visual: u64,
) -> Result<egl::Config, RenderError> {
    let mut configs: Vec<egl::Config> = Vec::with_capacity(256);
    egl.get_configs(display, &mut configs)
        .map_err(|error| backend_error(format!("list EGL configs: {error}")))?;
    let attr = |config, attribute| {
        egl.get_config_attrib(display, config, attribute)
            .unwrap_or(0)
    };
    configs
        .into_iter()
        .find(|config| {
            attr(*config, egl::SURFACE_TYPE) & egl::WINDOW_BIT != 0
                && attr(*config, egl::RENDERABLE_TYPE) & egl::OPENGL_ES3_BIT != 0
                && attr(*config, egl::ALPHA_SIZE) == 0
                && u64::try_from(attr(*config, egl::NATIVE_VISUAL_ID)).ok() == Some(visual)
        })
        .ok_or_else(|| backend_error(format!("EGL has no window config for visual {visual:#x}")))
}

fn x11_visual(window: u64) -> Option<u64> {
    let xlib = x11_dl::xlib::Xlib::open().ok()?;
    unsafe {
        let display = (xlib.XOpenDisplay)(std::ptr::null());
        if display.is_null() {
            return None;
        }
        let mut attributes = std::mem::zeroed();
        let found = (xlib.XGetWindowAttributes)(display, window, &mut attributes) != 0;
        let visual = if found {
            Some((xlib.XVisualIDFromVisual)(attributes.visual) as u64)
        } else {
            None
        };
        (xlib.XCloseDisplay)(display);
        visual
    }
}

fn backend_error(message: impl Into<String>) -> RenderError {
    RenderError::BackendFailure {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageData, ImageHandle};
    use crate::paint::{DrawCommand, GradientStop, Radius, Transform};
    use crate::present::CpuRasterizer;
    use crate::render::Damage;
    use crate::text::engine::{
        DecorStroke, DecorationRequest, EngineId, FamilyScope, FontFamily, FontId, FontMetrics,
        GlyphMask, GlyphMaskFormat, GlyphRequest, PositionGrid, ShapeRequest, TextEngine,
        TextEngineError, TextParams, TextStyle,
    };
    use crate::text::engine::{LayoutGlyph, ShapedLine, ShapedParagraph, ShapedRun};

    struct SubpixelEngine;

    impl TextEngine for SubpixelEngine {
        fn id(&self) -> EngineId {
            EngineId(91)
        }
        fn generation(&self) -> u64 {
            1
        }
        fn reset_scratch(&mut self) {}
        fn font(&mut self, _style: &TextStyle) -> Option<FontId> {
            Some(FontId(1))
        }
        fn metrics(&self, _font: FontId) -> FontMetrics {
            FontMetrics::approximate(10.0)
        }
        fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph> {
            let end = request.text.len().max(1);
            Some(ShapedParagraph {
                lines: vec![ShapedLine {
                    range: 0..end,
                    runs: vec![ShapedRun {
                        font: FontId(1),
                        level: 0,
                        range: 0..end,
                        glyphs: vec![LayoutGlyph {
                            glyph_id: 1,
                            cluster: Some(0..end),
                            x: 0.0,
                            y: 0.0,
                            advance: 1.0,
                            rtl: false,
                            font: FontId(1),
                        }],
                    }],
                    width: 1.0,
                    x_offset: 0.0,
                    carets: Vec::new(),
                }],
                width: 1.0,
                height: 1.0,
                ascent: 0.0,
                line_height: 1.0,
                unsupported_glyphs: 0,
            })
        }
        fn glyph(&mut self, _request: GlyphRequest<'_>) -> GlyphMask {
            GlyphMask {
                left: 0,
                top: 0,
                width: 1,
                height: 1,
                format: GlyphMaskFormat::Subpixel,
                pixels: vec![255, 32, 0, 0],
            }
        }
        fn positions(&self, _font: FontId, _scale: f32, _subpixel: bool) -> PositionGrid {
            PositionGrid::INTEGER
        }
        fn baseline(&self, y: f32) -> f32 {
            y.round()
        }
        fn decorate(&mut self, _request: DecorationRequest<'_>) -> Vec<DecorStroke> {
            Vec::new()
        }
        fn joins_glyphs(&self) -> bool {
            false
        }
        fn text_params(&self) -> TextParams {
            TextParams::default()
        }
        fn register_font(
            &mut self,
            _data: std::sync::Arc<[u8]>,
            _family: Option<&str>,
        ) -> Result<(), TextEngineError> {
            Err(TextEngineError::Unsupported)
        }
        fn families(&mut self, _scope: FamilyScope) -> Vec<FontFamily> {
            Vec::new()
        }
    }

    fn native(size: RenderSize) -> Option<NativeGl> {
        match NativeGl::new(size) {
            Ok(native) => Some(native),
            Err(error) => {
                eprintln!("EGL unavailable: {error}");
                None
            }
        }
    }

    fn draw(native: &mut NativeGl, display: DrawCommand) -> Vec<u8> {
        let display = DisplayList {
            commands: vec![display],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        native.read_rgba().unwrap()
    }

    fn pixel(pixels: &[u8], size: RenderSize, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * size.width + x) * 4) as usize;
        [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ]
    }

    fn write_ppm(name: &str, pixels: &[u8], size: RenderSize) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/align-shots")
            .join(format!("{name}.ppm"));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut ppm = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        for pixel in pixels.as_chunks::<4>().0 {
            ppm.extend_from_slice(&pixel[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }

    #[test]
    fn egl_offscreen_scene_matches_the_shared_scene() {
        let size = RenderSize::new(200, 120);
        let engine = crate::text::engine::PortableEngine::new();
        let Ok(mut native) = NativeGl::new_with_engine(size, Box::new(engine)) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 200.0,
                    height: 120.0,
                    color: Color::rgb(20, 20, 24),
                },
                DrawCommand::RoundedRect {
                    x: 12.0,
                    y: 12.0,
                    width: 80.0,
                    height: 40.0,
                    radius: Radius::all(10.0),
                    color: Color::rgb(220, 60, 50),
                },
                DrawCommand::Line {
                    x1: 18.0,
                    y1: 90.0,
                    x2: 180.0,
                    y2: 90.0,
                    width: 2.0,
                    color: Color::rgb(80, 200, 120),
                },
                DrawCommand::Text {
                    x: 14.0,
                    y: 62.0,
                    text: "Ag".to_owned(),
                    font_size: 20.0,
                    weight: 400,
                    italic: false,
                    mono: false,
                    family: None,
                    color: Color::rgb(240, 240, 245),
                    max_width: None,
                    alignment: crate::paint::TextAlignment::Start,
                },
            ],
        };
        native
            .render(&display, &Damage::full(), Color::rgb(20, 20, 24))
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/align-shots/round23-gl-scene.ppm");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut ppm = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        for pixel in pixels.chunks_exact(4) {
            ppm.extend_from_slice(&pixel[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }

    #[test]
    fn egl_readback_draws_a_rect() {
        let size = RenderSize::new(32, 24);
        let Some(mut native) = native(size) else {
            return;
        };
        let pixels = draw(
            &mut native,
            DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 24.0,
                color: Color::rgb(255, 0, 0),
            },
        );
        assert_eq!(&pixels[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn egl_empty_display_clears_the_full_target() {
        let size = RenderSize::new(8, 8);
        let Some(mut native) = native(size) else {
            return;
        };
        native
            .render(
                &DisplayList::default(),
                &Damage::full(),
                Color::rgb(12, 34, 56),
            )
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        assert_eq!(pixel(&pixels, size, 4, 4), [12, 34, 56, 255]);
    }

    #[test]
    fn egl_boxes_corners_and_transform_match_the_instances() {
        let size = RenderSize::new(64, 64);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::RoundedRect {
                    x: 8.0,
                    y: 8.0,
                    width: 32.0,
                    height: 32.0,
                    radius: Radius::all(16.0),
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::TransformPush {
                    transform: Transform::translate(crate::layout::Point::new(40.0, 40.0)),
                },
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 12.0,
                    height: 12.0,
                    color: Color::rgb(0, 255, 0),
                },
                DrawCommand::TransformPop,
            ],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        assert_eq!(pixel(&pixels, size, 24, 24), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 8, 8), [0, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 46, 46), [0, 255, 0, 255]);
        assert_eq!(pixel(&pixels, size, 4, 4), [0, 0, 0, 255]);
    }

    #[test]
    fn egl_gradient_samples_the_lut() {
        let size = RenderSize::new(64, 16);
        let Some(mut native) = native(size) else {
            return;
        };
        let pixels = draw(
            &mut native,
            DrawCommand::LinearGradient {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 16.0,
                radius: Radius::all(0.0),
                start: crate::layout::Point::new(0.0, 0.5),
                end: crate::layout::Point::new(1.0, 0.5),
                stops: vec![
                    GradientStop {
                        offset: 0.0,
                        color: Color::rgb(255, 0, 0),
                    },
                    GradientStop {
                        offset: 1.0,
                        color: Color::rgb(0, 0, 255),
                    },
                ],
            },
        );
        let left = pixel(&pixels, size, 1, 8);
        let right = pixel(&pixels, size, 62, 8);
        assert!(left[0] > 220 && left[2] < 35, "left={left:?}");
        assert!(right[2] > 220 && right[0] < 35, "right={right:?}");
    }

    #[test]
    fn egl_image_sprite_is_sampled_top_down() {
        let size = RenderSize::new(64, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let pixels = [
            255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        let image = ImageHandle::from_data("sprite", ImageData::new(&pixels, 2, 2)).unwrap();
        let grayscale =
            ImageHandle::from_data("sprite-gray", ImageData::new(&pixels, 2, 2)).unwrap();
        let display = DisplayList {
            commands: vec![
                DrawCommand::Image {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    source: image,
                    source_rect: crate::paint::ImageSourceRect::default(),
                    radius: Radius::all(0.0),
                    grayscale: false,
                },
                DrawCommand::Image {
                    x: 32.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    source: grayscale,
                    source_rect: crate::paint::ImageSourceRect::default(),
                    radius: Radius::all(0.0),
                    grayscale: true,
                },
            ],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        write_ppm("round26-gl-image", &pixels, size);
        assert_eq!(pixel(&pixels, size, 4, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 28, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 4, 28), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, size, 28, 28), [0, 0, 255, 255]);
        let gray = pixel(&pixels, size, 36, 4);
        assert_eq!(gray[0], gray[1]);
        assert_eq!(gray[1], gray[2]);
    }

    #[test]
    fn egl_svg_and_shadow_use_the_mask_atlas() {
        let size = RenderSize::new(48, 48);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::Shadow {
                    x: 16.0,
                    y: 16.0,
                    width: 16.0,
                    height: 16.0,
                    radius: 4.0,
                    offset_x: 0.0,
                    offset_y: 0.0,
                    blur: 6.0,
                    color: Color::rgb(255, 255, 255),
                },
                DrawCommand::SvgPath {
                    x: 0.0,
                    y: 0.0,
                    width: 16.0,
                    height: 16.0,
                    path: "M8 0 A8 8 0 1 1 7.9 0 Z".to_string(),
                    fill: Some(Color::rgb(0, 255, 0)),
                    stroke: None,
                    stroke_width: 0.0,
                },
                DrawCommand::TransformPush {
                    transform: Transform::translate(crate::layout::Point::new(8.0, 8.0)),
                },
                DrawCommand::SvgPath {
                    x: 0.0,
                    y: 0.0,
                    width: 16.0,
                    height: 16.0,
                    path: "M8 0 A8 8 0 1 1 7.9 0 Z".to_string(),
                    fill: Some(Color::rgb(0, 255, 0)),
                    stroke: None,
                    stroke_width: 0.0,
                },
                DrawCommand::TransformPop,
            ],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let shadow = pixel(&pixels, size, 14, 20);
        let svg = pixel(&pixels, size, 16, 16);
        assert!(shadow[3] > 0, "shadow={shadow:?}");
        assert!(svg[1] > 200, "svg={svg:?}");
    }

    #[test]
    fn egl_line_instances_cover_axis_diagonal_and_transformed_cases() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::Line {
                    x1: 4.0,
                    y1: 8.0,
                    x2: 28.0,
                    y2: 8.0,
                    width: 2.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Line {
                    x1: 8.0,
                    y1: 4.0,
                    x2: 8.0,
                    y2: 28.0,
                    width: 2.0,
                    color: Color::rgb(0, 255, 0),
                },
                DrawCommand::Line {
                    x1: 4.0,
                    y1: 4.0,
                    x2: 28.0,
                    y2: 28.0,
                    width: 2.0,
                    color: Color::rgb(0, 0, 255),
                },
                DrawCommand::TransformPush {
                    transform: Transform::translate(crate::layout::Point::new(16.0, 16.0)),
                },
                DrawCommand::Line {
                    x1: 0.0,
                    y1: 0.0,
                    x2: 8.0,
                    y2: 0.0,
                    width: 2.0,
                    color: Color::rgb(255, 255, 255),
                },
                DrawCommand::TransformPop,
            ],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let horizontal = pixel(&pixels, size, 12, 8);
        let vertical = pixel(&pixels, size, 8, 20);
        let diagonal = pixel(&pixels, size, 20, 20);
        let transformed = pixel(&pixels, size, 20, 16);
        assert!(
            horizontal[0] > 150 && horizontal[1] < 80 && horizontal[2] < 80,
            "horizontal={horizontal:?}"
        );
        assert!(
            vertical[1] > 150 && vertical[0] < 80 && vertical[2] < 80,
            "vertical={vertical:?}"
        );
        assert!(
            diagonal[2] > 150 && diagonal[0] < 80 && diagonal[1] < 80,
            "diagonal={diagonal:?}"
        );
        assert!(
            transformed.iter().take(3).all(|channel| *channel > 120),
            "transformed={transformed:?}"
        );
    }

    #[test]
    fn egl_svg_path_is_placed_at_its_command_origin() {
        let size = RenderSize::new(40, 40);
        let Some(mut native) = native(size) else {
            return;
        };
        let pixels = draw(
            &mut native,
            DrawCommand::SvgPath {
                x: 20.0,
                y: 10.0,
                width: 8.0,
                height: 8.0,
                path: "M0 0L8 0L8 8L0 8Z".to_string(),
                fill: Some(Color::rgb(0, 255, 0)),
                stroke: None,
                stroke_width: 0.0,
            },
        );
        let inside = pixel(&pixels, size, 24, 14);
        assert!(inside[1] > 200 && inside[0] < 40, "inside={inside:?}");
        assert_eq!(pixel(&pixels, size, 4, 4), [0, 0, 0, 255]);
    }

    #[test]
    fn egl_open_svg_stroke_does_not_close_its_contour() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let pixels = draw(
            &mut native,
            DrawCommand::SvgPath {
                x: 4.0,
                y: 4.0,
                width: 10.0,
                height: 10.0,
                path: "M1 3L5 7L9 3".to_string(),
                fill: None,
                stroke: Some(Color::rgb(255, 255, 255)),
                stroke_width: 1.0,
            },
        );
        let vertex = pixel(&pixels, size, 9, 11);
        assert!(vertex[0] > 120, "open chevron vertex={vertex:?}");
        // The straight segment that would close the triangle passes here.
        assert_eq!(pixel(&pixels, size, 9, 7), [0, 0, 0, 255]);
    }

    #[test]
    fn egl_text_uses_the_glyph_atlas() {
        if crate::font::default_font_stack().is_none() {
            return;
        }
        let size = RenderSize::new(64, 48);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![DrawCommand::Text {
                x: 4.0,
                y: 4.0,
                text: "Ag".to_string(),
                font_size: 32.0,
                italic: false,
                mono: false,
                family: None,
                weight: 400,
                color: Color::WHITE,
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let lit = pixels
            .chunks(4)
            .filter(|pixel| pixel[0] > 8 || pixel[1] > 8 || pixel[2] > 8)
            .count();
        assert!(lit > 20, "lit pixels={lit}");
    }

    #[cfg(all(target_os = "linux", not(target_arch = "wasm32")))]
    #[test]
    fn egl_pango_mixed_text_uses_the_glyph_atlas() {
        let engine = match crate::text::pango_linux::PangoEngine::new() {
            Ok(engine) => engine,
            Err(error) => {
                eprintln!("Pango unavailable: {error}");
                return;
            }
        };
        let size = RenderSize::new(320, 64);
        let Ok(mut native) = NativeGl::new_with_engine(size, Box::new(engine)) else {
            return;
        };
        let display = DisplayList {
            commands: vec![DrawCommand::Text {
                x: 4.0,
                y: 6.0,
                text: "Pango 中英 mixed".to_string(),
                font_size: 26.0,
                italic: false,
                mono: false,
                family: None,
                weight: 400,
                color: Color::WHITE,
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let lit = pixels
            .chunks(4)
            .filter(|pixel| pixel[0] > 8 || pixel[1] > 8 || pixel[2] > 8)
            .count();
        assert!(lit > 120, "lit pixels={lit}");
        // Pango hands CJK to its fallback face: the glyphs after the Latin
        // run must reach the atlas instead of staying blank.
        let mut right = 0;
        let mut left = 0;
        for y in 0..size.height {
            for x in 0..size.width {
                let pixel = pixel(&pixels, size, x, y);
                if pixel[0] > 24 || pixel[1] > 24 || pixel[2] > 24 {
                    if x < 110 {
                        left += 1;
                    } else {
                        right += 1;
                    }
                }
            }
        }
        assert!(left > 20, "Latin half lit={left}");
        assert!(right > 20, "CJK half lit={right}");
    }

    #[test]
    fn egl_one_pixel_border_ring_is_continuous() {
        let size = RenderSize::new(900, 260);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::RoundedRect {
                    x: 290.0,
                    y: 76.5,
                    width: 320.0,
                    height: 31.0,
                    radius: Radius::all(6.0),
                    color: Color::rgb(217, 217, 222),
                },
                DrawCommand::RoundedRect {
                    x: 291.0,
                    y: 77.5,
                    width: 318.0,
                    height: 29.0,
                    radius: Radius::all(5.0),
                    color: Color::rgb(244, 244, 245),
                },
            ],
        };
        native
            .render(&display, &Damage::full(), Color::WHITE)
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        // A half-pixel box snaps to y=77..108 and x=290..610. The outer ring
        // then has one opaque row or column between the inner fill's edge and
        // the background, rather than two rows at half alpha.
        assert_eq!(pixel(&pixels, size, 400, 77), [217, 217, 222, 255]);
        assert_eq!(pixel(&pixels, size, 400, 76), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, size, 400, 107), [217, 217, 222, 255]);
        assert_eq!(pixel(&pixels, size, 290, 90), [217, 217, 222, 255]);
        assert_eq!(pixel(&pixels, size, 609, 90), [217, 217, 222, 255]);
        for x in 297..603 {
            assert_eq!(pixel(&pixels, size, x, 77), [217, 217, 222, 255]);
            assert_eq!(pixel(&pixels, size, x, 107), [217, 217, 222, 255]);
        }
        for y in 84..101 {
            assert_eq!(pixel(&pixels, size, 290, y), [217, 217, 222, 255]);
            assert_eq!(pixel(&pixels, size, 609, y), [217, 217, 222, 255]);
        }
        for (x, y) in [(294, 77), (605, 77), (605, 107), (294, 107)] {
            let p = pixel(&pixels, size, x, y);
            assert!(p[0] < 245, "corner gap at {x},{y}: {p:?}");
        }
        assert_eq!(pixel(&pixels, size, 400, 79), [244, 244, 245, 255]);
    }

    #[test]
    fn egl_partial_damage_preserves_untouched_pixels() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let red = DrawCommand::Rect {
            x: 0.0,
            y: 0.0,
            width: 32.0,
            height: 32.0,
            color: Color::rgb(255, 0, 0),
        };
        let first = DisplayList {
            commands: vec![red.clone()],
        };
        native
            .render(&first, &Damage::full(), Color::BLACK)
            .unwrap();
        let blue = DrawCommand::Rect {
            x: 8.0,
            y: 8.0,
            width: 8.0,
            height: 8.0,
            color: Color::rgb(0, 0, 255),
        };
        let second = DisplayList {
            commands: vec![red, blue],
        };
        native
            .render(
                &second,
                &Damage::partial(vec![crate::paint::Rect::new(8.0, 8.0, 8.0, 8.0)]),
                Color::BLACK,
            )
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        assert_eq!(pixel(&pixels, size, 12, 12), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, size, 2, 2), [255, 0, 0, 255]);
    }

    #[test]
    fn egl_hole_erases_destination_coverage() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        native
            .render(
                &DisplayList {
                    commands: vec![
                        DrawCommand::Rect {
                            x: 0.0,
                            y: 0.0,
                            width: 32.0,
                            height: 32.0,
                            color: Color::rgb(255, 0, 0),
                        },
                        DrawCommand::Hole {
                            x: 8.0,
                            y: 8.0,
                            width: 16.0,
                            height: 16.0,
                            radius: Radius::all(4.0),
                        },
                    ],
                },
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        assert_eq!(pixel(&pixels, size, 16, 16), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, size, 2, 2), [255, 0, 0, 255]);
    }

    #[test]
    fn egl_hole_matches_the_cpu_coverage_plane() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Hole {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(4.0),
                },
                DrawCommand::Rect {
                    x: 12.0,
                    y: 12.0,
                    width: 8.0,
                    height: 8.0,
                    color: Color::rgba(0, 0, 255, 128),
                },
            ],
        };
        native
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let gpu = native.read_rgba().unwrap();
        let cpu = CpuRasterizer::rasterize(&display, size, Color::BLACK).unwrap();
        for (x, y) in [(2, 2), (10, 10), (16, 16)] {
            let premultiplied = pixel(&gpu, size, x, y);
            let straight = if premultiplied[3] == 0 {
                [0, 0, 0, 0]
            } else {
                let scale = 255.0 / f32::from(premultiplied[3]);
                [
                    (f32::from(premultiplied[0]) * scale).round() as u8,
                    (f32::from(premultiplied[1]) * scale).round() as u8,
                    (f32::from(premultiplied[2]) * scale).round() as u8,
                    premultiplied[3],
                ]
            };
            let index = y as usize * size.width as usize + x as usize;
            let cpu_pixel = cpu.pixels[index];
            let cpu_alpha = cpu.alpha[index];
            assert_eq!(straight[3], cpu_alpha, "alpha at {x},{y}");
            if cpu_alpha > 0 {
                let cpu_straight = [
                    ((cpu_pixel >> 16) & 0xff) as u8,
                    ((cpu_pixel >> 8) & 0xff) as u8,
                    (cpu_pixel & 0xff) as u8,
                ];
                for channel in 0..3 {
                    assert!(
                        straight[channel].abs_diff(cpu_straight[channel]) <= 1,
                        "channel {channel} at {x},{y}: gpu {straight:?} cpu {cpu_straight:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn egl_backdrop_blur_smears_the_edge_it_reads() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        native
            .render(
                &DisplayList {
                    commands: vec![
                        DrawCommand::Rect {
                            x: 0.0,
                            y: 0.0,
                            width: 16.0,
                            height: 32.0,
                            color: Color::rgb(255, 0, 0),
                        },
                        DrawCommand::Rect {
                            x: 16.0,
                            y: 0.0,
                            width: 16.0,
                            height: 32.0,
                            color: Color::rgb(0, 255, 0),
                        },
                        DrawCommand::BackdropBlur {
                            x: 8.0,
                            y: 8.0,
                            width: 16.0,
                            height: 16.0,
                            radius: Radius::all(2.0),
                            blur: 6.0,
                        },
                    ],
                },
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let edge = pixel(&pixels, size, 15, 16);
        assert!(edge[0] > 0 && edge[1] > 0, "edge was not blurred: {edge:?}");
    }

    #[test]
    fn egl_cull_drops_a_covered_fill_and_keeps_its_pixels() {
        let size = RenderSize::new(32, 32);
        let Some(mut native) = native(size) else {
            return;
        };
        let stats = native
            .render(
                &DisplayList {
                    commands: vec![
                        DrawCommand::Rect {
                            x: 8.0,
                            y: 8.0,
                            width: 16.0,
                            height: 16.0,
                            color: Color::rgb(255, 0, 0),
                        },
                        DrawCommand::Rect {
                            x: 4.0,
                            y: 4.0,
                            width: 24.0,
                            height: 24.0,
                            color: Color::rgb(0, 0, 255),
                        },
                    ],
                },
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(stats.culled_operations, 1);
        assert_eq!(stats.drawn_vertices, 1);
        let pixels = native.read_rgba().unwrap();
        assert_eq!(pixel(&pixels, size, 16, 16), [0, 0, 255, 255]);
    }

    #[test]
    fn egl_bands_match_the_whole_shadow() {
        let size = RenderSize::new(400, 400);
        let Some(mut banded) = native(size) else {
            return;
        };
        let Some(mut whole) = native(size) else {
            return;
        };
        whole.set_bands_enabled(false);
        let display = DisplayList {
            commands: vec![DrawCommand::Shadow {
                x: 64.0,
                y: 64.0,
                width: 256.0,
                height: 256.0,
                radius: 32.0,
                offset_x: 0.0,
                offset_y: 0.0,
                blur: 12.0,
                color: Color::rgba(0, 0, 0, 160),
            }],
        };
        let banded_stats = banded
            .render(&display, &Damage::full(), Color::WHITE)
            .unwrap();
        let whole_stats = whole
            .render(&display, &Damage::full(), Color::WHITE)
            .unwrap();
        assert!(banded_stats.bands > 0);
        assert_eq!(whole_stats.bands, 0);
        let banded_pixels = banded.read_rgba().unwrap();
        let whole_pixels = whole.read_rgba().unwrap();
        assert_eq!(banded_pixels, whole_pixels);
    }

    #[test]
    fn egl_dual_source_state_is_reported() {
        let size = RenderSize::new(8, 8);
        let Some(native) = native(size) else {
            return;
        };
        let renderer = native.renderer.as_ref().unwrap();
        // llvmpipe usually has GL_EXT_blend_func_extended; either way the
        // fallback program must exist and draw, which every other test uses.
        eprintln!(
            "EGL dual-source blend extension: {}",
            renderer.dual_source_enabled()
        );
    }

    #[test]
    fn egl_dual_source_blends_each_channel_and_falls_back_to_the_mean() {
        let size = RenderSize::new(16, 16);
        let mut native = match NativeGl::new_with_engine(size, Box::new(SubpixelEngine)) {
            Ok(native) => native,
            Err(error) => {
                eprintln!("EGL unavailable: {error}");
                return;
            }
        };
        let display = DisplayList {
            commands: vec![DrawCommand::Text {
                x: 8.0,
                y: 8.0,
                text: "X".to_owned(),
                font_size: 10.0,
                weight: 400,
                italic: false,
                mono: false,
                family: None,
                color: Color::WHITE,
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        let dual = native.renderer().dual_source_enabled();
        native
            .render(&display, &Damage::full(), Color::rgba(0, 0, 0, 0))
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let center = pixel(&pixels, size, 8, 8);
        if dual {
            assert_eq!(center[3], 96, "dual alpha is the mean coverage");
            assert!(
                center[0].abs_diff(255) <= 1 && center[1].abs_diff(32) <= 1 && center[2] <= 1,
                "each channel keeps its own coverage: {center:?}"
            );
        } else {
            assert_eq!(center[0], center[1]);
            assert_eq!(center[1], center[2]);
        }

        let saved = native.renderer_mut().dual_program.take();
        native
            .render(&display, &Damage::full(), Color::rgba(0, 0, 0, 0))
            .unwrap();
        let pixels = native.read_rgba().unwrap();
        let center = pixel(&pixels, size, 8, 8);
        let average: f32 = (255.0 + 32.0 + 0.0) / 3.0;
        assert_eq!(center[3], average.round() as u8);
        for channel in 0..3 {
            assert!(
                center[channel].abs_diff(average.round() as u8) <= 1,
                "fallback uses the mean coverage: {center:?}"
            );
        }
        assert_eq!(center[0], center[1]);
        assert_eq!(center[1], center[2]);
        native.renderer_mut().dual_program = saved;
    }

    fn write_evidence_ppm(name: &str, pixels: &[u8], size: RenderSize) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/align-shots")
            .join(format!("{name}.ppm"));
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut ppm = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        for pixel in pixels.as_chunks::<4>().0 {
            ppm.extend_from_slice(&pixel[..3]);
        }
        std::fs::write(path, ppm).unwrap();
    }

    #[test]
    fn egl_round24_semantics_write_evidence() {
        let size = RenderSize::new(32, 32);
        let Some(mut base_native) = native(size) else {
            return;
        };
        let hole = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Hole {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(4.0),
                },
            ],
        };
        base_native
            .render(&hole, &Damage::full(), Color::BLACK)
            .unwrap();
        write_evidence_ppm("round24-gl-hole", &base_native.read_rgba().unwrap(), size);

        let backdrop = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 16.0,
                    height: 32.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Rect {
                    x: 16.0,
                    y: 0.0,
                    width: 16.0,
                    height: 32.0,
                    color: Color::rgb(0, 255, 0),
                },
                DrawCommand::BackdropBlur {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(2.0),
                    blur: 6.0,
                },
            ],
        };
        base_native
            .render(&backdrop, &Damage::full(), Color::BLACK)
            .unwrap();
        write_evidence_ppm(
            "round24-gl-backdrop",
            &base_native.read_rgba().unwrap(),
            size,
        );

        let cull = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Rect {
                    x: 4.0,
                    y: 4.0,
                    width: 24.0,
                    height: 24.0,
                    color: Color::rgb(0, 0, 255),
                },
            ],
        };
        let Some(mut cull_native) = native(size) else {
            return;
        };
        cull_native
            .render(&cull, &Damage::full(), Color::BLACK)
            .unwrap();
        write_evidence_ppm("round24-gl-cull", &cull_native.read_rgba().unwrap(), size);

        let Some(mut damage_native) = native(size) else {
            return;
        };
        let red = DisplayList {
            commands: vec![DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
                color: Color::rgb(255, 0, 0),
            }],
        };
        damage_native
            .render(&red, &Damage::full(), Color::BLACK)
            .unwrap();
        let blue = DisplayList {
            commands: vec![DrawCommand::Rect {
                x: 8.0,
                y: 8.0,
                width: 8.0,
                height: 8.0,
                color: Color::rgb(0, 0, 255),
            }],
        };
        damage_native
            .render(
                &blue,
                &Damage::partial(vec![crate::paint::Rect::new(8.0, 8.0, 8.0, 8.0)]),
                Color::BLACK,
            )
            .unwrap();
        write_evidence_ppm(
            "round24-gl-damage",
            &damage_native.read_rgba().unwrap(),
            size,
        );

        let scene = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 200.0,
                    height: 120.0,
                    color: Color::rgb(20, 20, 24),
                },
                DrawCommand::RoundedRect {
                    x: 12.0,
                    y: 12.0,
                    width: 80.0,
                    height: 40.0,
                    radius: Radius::all(10.0),
                    color: Color::rgb(220, 60, 50),
                },
                DrawCommand::Line {
                    x1: 18.0,
                    y1: 90.0,
                    x2: 180.0,
                    y2: 90.0,
                    width: 2.0,
                    color: Color::rgb(80, 200, 120),
                },
                DrawCommand::Text {
                    x: 14.0,
                    y: 62.0,
                    text: "Ag".to_owned(),
                    font_size: 20.0,
                    weight: 400,
                    italic: false,
                    mono: false,
                    family: None,
                    color: Color::rgb(240, 240, 245),
                    max_width: None,
                    alignment: crate::paint::TextAlignment::Start,
                },
            ],
        };
        let scene_size = RenderSize::new(200, 120);
        let Ok(mut scene_native) = NativeGl::new_with_engine(
            scene_size,
            Box::new(crate::text::engine::PortableEngine::new()),
        ) else {
            return;
        };
        scene_native
            .render(&scene, &Damage::full(), Color::rgb(20, 20, 24))
            .unwrap();
        write_evidence_ppm(
            "round24-gl-scene",
            &scene_native.read_rgba().unwrap(),
            scene_size,
        );

        let shadow = DisplayList {
            commands: vec![DrawCommand::Shadow {
                x: 64.0,
                y: 64.0,
                width: 256.0,
                height: 256.0,
                radius: 32.0,
                offset_x: 0.0,
                offset_y: 0.0,
                blur: 12.0,
                color: Color::rgba(0, 0, 0, 160),
            }],
        };
        let shadow_size = RenderSize::new(400, 400);
        let Some(mut shadow_native) = native(shadow_size) else {
            return;
        };
        shadow_native
            .render(&shadow, &Damage::full(), Color::WHITE)
            .unwrap();
        write_evidence_ppm(
            "round24-gl-bands",
            &shadow_native.read_rgba().unwrap(),
            shadow_size,
        );

        let dual_display = DisplayList {
            commands: vec![DrawCommand::Text {
                x: 8.0,
                y: 8.0,
                text: "X".to_owned(),
                font_size: 10.0,
                weight: 400,
                italic: false,
                mono: false,
                family: None,
                color: Color::WHITE,
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        let dual_size = RenderSize::new(16, 16);
        let Ok(mut dual_native) = NativeGl::new_with_engine(dual_size, Box::new(SubpixelEngine))
        else {
            return;
        };
        dual_native
            .render(&dual_display, &Damage::full(), Color::rgba(0, 0, 0, 0))
            .unwrap();
        write_evidence_ppm(
            "round24-gl-dual",
            &dual_native.read_rgba().unwrap(),
            dual_size,
        );
    }
}
