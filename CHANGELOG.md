# Changelog

## Unreleased

### Platform renderers

- Linux native windows present through the shared GL renderer on an EGL
  surface. macOS uses the Metal renderer and `CAMetalLayer`. The browser demo
  uses the same GL renderer through WebGL2, with a Rust CPU fallback. Windows
  keeps the wgpu compatibility backend.
- Non-Windows builds no longer export `WgpuRenderer`, `GpuInfo` or `GpuScene`.
  `create_renderer(RendererKind::Auto)` on Linux, macOS and wasm returns the
  software renderer without probing wgpu; `RendererKind::Wgpu` returns
  `RenderError::BackendUnavailable` with a reason that names the platform
  backend. `capture_gpu` keeps its signature but returns `Ok(None)` off
  Windows.
- `RendererKind`, `RendererBackend`, `create_renderer` and
  `App::native_ui_backend` keep their public shapes. Native windows still
  select the platform GPU presenter automatically and fall back to CPU
  rasterization plus softbuffer when it is unavailable.

### Text

- Native text uses Pango/Cairo on Linux and CoreText on macOS. The wasm demo
  uses a CanvasEngine built on `OffscreenCanvas`, and the portable
  rustybuzz/ab_glyph engine remains the deterministic test and Windows
  fallback. Layout, caret and selection all use the injected engine.
