//! macOS GPU presentation through the shared Metal renderer.
//!
//! The renderer keeps a persistent RGBA8 front texture. A frame diffs the
//! display list against the previous one, redraws only the damaged region,
//! blits the front texture into a CAMetalLayer drawable, and presents it with
//! the Core Animation transaction, as MyGo's Metal presenter does. Creation
//! or presentation failure makes the window fall back to CPU + softbuffer.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use tao::platform::macos::WindowExtMacOS;
use tao::window::Window;

use super::presenter_frame::PresenterFrameState;
use crate::ui::{Color, DisplayList, MetalRenderer, RenderSize, RenderStats};

/// Metal presenter for one native UI window.
pub(crate) struct GpuPresenter {
    metal: MetalRenderer,
    window: Arc<Window>,
    frames: PresenterFrameState,
    debug: bool,
}

impl GpuPresenter {
    /// Creates the Metal device, pipelines, front texture, and CAMetalLayer.
    pub(crate) fn new(window: Arc<Window>, size: RenderSize) -> Result<Self> {
        let view = window.ns_view();
        if view.is_null() {
            return Err(anyhow!("native Metal view is unavailable"));
        }
        let metal = MetalRenderer::new_for_view(view, size, window.scale_factor())
            .map_err(|error| anyhow!(error.to_string()))?;
        if std::env::var_os("MYRUST_METAL_DEBUG").is_some() {
            eprintln!(
                "native Metal presenter: backend=metal size={}x{} scale={}",
                size.width,
                size.height,
                window.scale_factor()
            );
        }
        Ok(Self {
            metal,
            window,
            frames: PresenterFrameState::new(size),
            debug: std::env::var_os("MYRUST_METAL_DEBUG").is_some(),
        })
    }

    /// Renders the changed region into the front texture and presents it.
    pub(crate) fn render(
        &mut self,
        display: &DisplayList,
        size: RenderSize,
        background: Color,
    ) -> Result<RenderStats> {
        if size != self.frames.size() {
            self.metal
                .resize(size, self.window.scale_factor())
                .map_err(|error| anyhow!(error.to_string()))?;
            self.frames.resize(size);
        }
        let damage = self.frames.damage(display, size);
        if damage.is_empty() {
            return Ok(self.frames.stats().clone());
        }
        let stats = self
            .metal
            .render(display, &damage, background)
            .map_err(|error| anyhow!(error.to_string()))?;
        if let Some(path) = std::env::var_os("MYRUST_METAL_DUMP") {
            let pixels = self
                .metal
                .read_rgba()
                .map_err(|error| anyhow!(error.to_string()))?;
            let path = std::path::Path::new(&path);
            let pam = path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("pam"));
            let mut image = if pam {
                // PAM carries alpha so tests can tell a hole from an opaque
                // black rectangle. The historical PPM dump stays RGB.
                format!(
                    "P7\nWIDTH {}\nHEIGHT {}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n",
                    size.width, size.height
                )
                .into_bytes()
            } else {
                format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes()
            };
            if pam {
                image.extend_from_slice(&pixels);
            } else {
                for pixel in pixels.as_chunks::<4>().0 {
                    image.extend_from_slice(&pixel[..3]);
                }
            }
            std::fs::write(path, image)?;
        }
        self.metal
            .present()
            .map_err(|error| anyhow!(error.to_string()))?;
        if self.debug {
            let rects = damage
                .rects()
                .iter()
                .map(|rect| (rect.x, rect.y, rect.width, rect.height))
                .collect::<Vec<_>>();
            eprintln!(
                "native Metal frame: backend=metal full={} rects={rects:?} draws={} holes={}",
                damage.is_full(),
                stats.draw_calls,
                stats.command_counts.hole
            );
        }
        self.frames.commit(display, stats.clone());
        Ok(stats)
    }

    /// Reconfigures the front texture and the layer's drawable size.
    pub(crate) fn resize(&mut self, size: RenderSize) -> Result<()> {
        self.metal
            .resize(size, self.window.scale_factor())
            .map_err(|error| anyhow!(error.to_string()))?;
        self.frames.resize(size);
        Ok(())
    }
}
