//! Linux GPU presentation through the shared GL renderer.
//!
//! The renderer draws into the window's EGL surface and presents with
//! `eglSwapBuffers`, as MyGo does. If the window system rejects the native
//! handle, the same renderer falls back to a pbuffer whose RGBA readback is
//! packed into the window's softbuffer surface.

use std::{num::NonZeroU32, sync::Arc};

use anyhow::{anyhow, Result};
use tao::{
    rwh_06::{HasWindowHandle, RawWindowHandle},
    window::Window,
};

use super::presenter_frame::PresenterFrameState;
use crate::ui::{Color, DisplayList, NativeGl, NativeWindow, RenderSize, RenderStats};

/// GPU presenter for one native UI window.
pub(crate) struct GpuPresenter {
    gl: NativeGl,
    window: Arc<Window>,
    frames: PresenterFrameState,
    last_pixels: Option<Vec<u8>>,
}

impl GpuPresenter {
    /// Creates the EGL context and renderer.
    pub(crate) fn new(window: Arc<Window>, size: RenderSize) -> Result<Self> {
        let native = if window_surface_requested() {
            native_window(&window)
        } else {
            None
        };
        let gl = match native {
            Some(native) => NativeGl::new_for_window(native, size)
                .map_err(|error| anyhow!(error.to_string()))?,
            None => NativeGl::new(size).map_err(|error| anyhow!(error.to_string()))?,
        };
        if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
            eprintln!(
                "native GL presenter: window_surface={} size={}x{}",
                gl.uses_window_surface(),
                size.width,
                size.height
            );
        }
        Ok(Self {
            gl,
            window,
            frames: PresenterFrameState::new(size),
            last_pixels: None,
        })
    }

    /// Renders and presents one frame.
    pub(crate) fn render(
        &mut self,
        display: &DisplayList,
        size: RenderSize,
        background: Color,
    ) -> Result<RenderStats> {
        if size != self.gl.size() {
            self.gl
                .resize(size)
                .map_err(|error| anyhow!(error.to_string()))?;
            self.frames.resize(size);
        }
        let damage = self.frames.damage(display, size);
        if damage.is_empty() {
            if !self.gl.uses_window_surface() {
                if let Some(pixels) = self.last_pixels.as_deref() {
                    present_rgba(&self.window, size, pixels)?;
                }
            }
            return Ok(self.frames.stats().clone());
        }
        let stats = self
            .gl
            .render(display, &damage, background)
            .map_err(|error| anyhow!(error.to_string()))?;
        if self.gl.uses_window_surface() {
            self.gl
                .present()
                .map_err(|error| anyhow!(error.to_string()))?;
        } else {
            let rgba = self
                .gl
                .read_rgba()
                .map_err(|error| anyhow!(error.to_string()))?;
            present_rgba(&self.window, size, &rgba)?;
            self.last_pixels = Some(rgba);
        }
        self.frames.commit(display, stats.clone());
        Ok(stats)
    }

    /// Returns whether EGL presents directly into the window.
    pub(crate) fn uses_window_surface(&self) -> bool {
        self.gl.uses_window_surface()
    }

    /// Resizes the EGL pbuffer.
    pub(crate) fn resize(&mut self, size: RenderSize) -> Result<()> {
        self.gl
            .resize(size)
            .map_err(|error| anyhow!(error.to_string()))?;
        self.frames.resize(size);
        self.last_pixels = None;
        Ok(())
    }
}

/// Returns whether `MYRUST_GL_WINDOW_SURFACE` asks for an EGL window surface.
///
/// Xvfb accepts the surface and `eglSwapBuffers` succeeds, but its contents
/// never reach the framebuffer here, so the pbuffer + softbuffer path remains
/// the default until a desktop GPU verifies the swap path.
pub(crate) fn window_surface_requested() -> bool {
    std::env::var_os("MYRUST_GL_WINDOW_SURFACE").is_some_and(|value| value != "0")
}

fn native_window(window: &Window) -> Option<NativeWindow> {
    #[cfg(target_os = "linux")]
    {
        use gtk::glib::{Cast as _, ObjectExt as _};
        use gtk::prelude::WidgetExt;
        use tao::platform::unix::WindowExtUnix;

        let gtk_window = window.gtk_window();
        let gdk_window = gtk_window.window();
        if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
            eprintln!(
                "native GL GDK window present={} realized={}",
                gdk_window.is_some(),
                gtk_window.is_realized()
            );
        }
        let gdk_window = gdk_window?;
        if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
            eprintln!("native GL GDK window type: {}", gdk_window.type_().name());
        }
        if let Ok(x11_window) = gdk_window.downcast::<gdkx11::X11Window>() {
            return Some(NativeWindow::Xlib(x11_window.xid()));
        }
    }
    let handle = match window.window_handle() {
        Ok(handle) => handle,
        Err(error) => {
            if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
                eprintln!("native GL window handle unavailable: {error}");
            }
            return None;
        }
    };
    let native = match handle.as_raw() {
        RawWindowHandle::Xlib(handle) => Some(NativeWindow::Xlib(handle.window)),
        RawWindowHandle::Xcb(handle) => Some(NativeWindow::Xcb(handle.window.get())),
        RawWindowHandle::Wayland(handle) => Some(NativeWindow::Wayland(handle.surface.as_ptr())),
        _ => None,
    };
    if std::env::var_os("MYRUST_GL_DEBUG").is_some() {
        eprintln!(
            "native GL raw window handle: {:?} -> {native:?}",
            handle.as_raw()
        );
    }
    native
}

fn present_rgba(window: &Window, size: RenderSize, rgba: &[u8]) -> Result<()> {
    let width =
        NonZeroU32::new(size.width).ok_or_else(|| anyhow!("native UI frame has zero width"))?;
    let height =
        NonZeroU32::new(size.height).ok_or_else(|| anyhow!("native UI frame has zero height"))?;
    let expected = (width.get() as usize)
        .checked_mul(height.get() as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| anyhow!("native UI frame dimensions overflow"))?;
    if rgba.len() < expected {
        return Err(anyhow!(
            "native GL readback has {} bytes, need {expected}",
            rgba.len()
        ));
    }
    let context = softbuffer::Context::new(window)
        .map_err(|error| anyhow!("failed to create native software display context: {error:?}"))?;
    let mut surface = softbuffer::Surface::new(&context, window)
        .map_err(|error| anyhow!("failed to create native software window surface: {error:?}"))?;
    surface
        .resize(width, height)
        .map_err(|error| anyhow!("failed to resize native software surface: {error:?}"))?;
    let mut buffer = surface
        .buffer_mut()
        .map_err(|error| anyhow!("failed to acquire native software buffer: {error:?}"))?;
    for (index, destination) in buffer.iter_mut().enumerate() {
        let offset = index * 4;
        *destination = u32::from_be_bytes([0, rgba[offset], rgba[offset + 1], rgba[offset + 2]]);
    }
    buffer
        .present()
        .map_err(|error| anyhow!("failed to present native GL frame: {error:?}"))
}
