//! WebGL2 surface for the shared OpenGL renderer.
//!
//! `glow` maps the same calls used by the native EGL backend onto WebGL2, so
//! the browser executes the identical instance stream and shader as Linux.

use wasm_bindgen::JsCast;
use web_sys::{HtmlCanvasElement, WebGl2RenderingContext, WebGlContextAttributes};

use super::GlRenderer;
use crate::paint::{Color, DisplayList};
use crate::render::{Damage, RenderError, RenderSize, RenderStats};

/// A canvas and its WebGL2 context, owned by the Rust renderer.
#[derive(Debug)]
pub struct WebGlSurface {
    canvas: HtmlCanvasElement,
    context: WebGl2RenderingContext,
    renderer: GlRenderer,
    size: RenderSize,
}

impl WebGlSurface {
    /// Gets a WebGL2 context from `canvas` and builds the shared renderer.
    pub fn new(canvas: HtmlCanvasElement, size: RenderSize) -> Result<Self, RenderError> {
        if size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: size.width,
                height: size.height,
            });
        }
        let attributes = WebGlContextAttributes::new();
        attributes.set_antialias(false);
        attributes.set_preserve_drawing_buffer(true);
        let context = canvas
            .get_context_with_context_options("webgl2", &attributes)
            .map_err(|error| backend_error(format!("get WebGL2 context: {error:?}")))?
            .ok_or_else(|| backend_error("WebGL2 is unavailable"))?
            .dyn_into::<WebGl2RenderingContext>()
            .map_err(|_| backend_error("canvas did not return a WebGL2 context"))?;
        canvas.set_width(size.width);
        canvas.set_height(size.height);
        let glow = glow::Context::from_webgl2_context(context.clone());
        let engine = crate::text::canvas_js::CanvasEngine::new()
            .ok()
            .map(|engine| Box::new(engine) as Box<dyn crate::text::engine::TextEngine>);
        let renderer = GlRenderer::new_with_engine(glow, size, engine)?;
        Ok(Self {
            canvas,
            context,
            renderer,
            size,
        })
    }

    /// Returns the current physical target size.
    pub fn size(&self) -> RenderSize {
        self.size
    }

    /// Returns true while the browser has not lost the context.
    pub fn is_context_lost(&self) -> bool {
        self.context.is_context_lost()
    }

    /// Resizes the drawing buffer and renderer target.
    pub fn resize(&mut self, size: RenderSize) -> Result<(), RenderError> {
        if size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: size.width,
                height: size.height,
            });
        }
        if size == self.size {
            return Ok(());
        }
        self.canvas.set_width(size.width);
        self.canvas.set_height(size.height);
        self.renderer.resize(size);
        self.size = size;
        Ok(())
    }

    /// Reads the presentation target as top-down RGBA8 (debug hook).
    pub fn read_rgba(&self) -> Result<Vec<u8>, RenderError> {
        self.renderer.read_rgba()
    }

    /// Returns the last built frame's instance floats (debug hook).
    pub fn debug_instances(&self) -> &[f32] {
        self.renderer.debug_instances()
    }

    /// Renders a display list and returns one-frame statistics.
    pub fn render(
        &mut self,
        display: &DisplayList,
        damage: &Damage,
        background: Color,
    ) -> Result<RenderStats, RenderError> {
        if self.context.is_context_lost() {
            return Err(backend_error("WebGL2 context is lost"));
        }
        self.renderer.render(display, damage, background)
    }
}

fn backend_error(message: impl Into<String>) -> RenderError {
    RenderError::BackendFailure {
        message: message.into(),
    }
}
