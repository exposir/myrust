MyRust renders on demand: a frame is built, laid out, painted into a `DisplayList`, then presented by the host. There is no retained render graph.

## Native presentation

Native windows present through one shared GPU scene layer with three backends: GL through EGL on Linux, Metal on macOS, and wgpu (DX12) on Windows. Every backend draws the same `DisplayList` instances: one instanced quad per command, with a fixed shader resolving rounded rectangles, 1px borders, gradients, stripes, shadows, holes and atlas/image coverage. Batches are split by scissor and image; effect batches run the backdrop down/blur pipeline. Glyphs are rasterized by the platform text engine and cached in a mask atlas, while images live in a content-versioned texture cache. On Linux the default EGL path renders into an offscreen pbuffer and copies the frame to a softbuffer window; `MYRUST_GL_WINDOW_SURFACE=1` requests a real EGL window surface with `eglSwapBuffers` instead (verified under Xvfb, desktop verification pending). When a backend cannot initialize, a surface is lost, or `NO_GPU=1` is set, the window falls back to CPU rasterization plus softbuffer. The `gpu` feature is on by default in `myrust-core`; disabling it, or `myrust-ui`'s `gpu` feature, builds only the CPU path. Windows keeps wgpu as its compatibility backend and counts `DisplayList` commands it cannot draw as unsupported instead of failing the frame.

Text is shaped once into a shared `TextLayout` by the platform text engine: Pango/Cairo on Linux, CoreText on macOS, the browser's OffscreenCanvas on wasm, and a portable rustybuzz/ab_glyph engine as the deterministic test/Windows fallback. OpenType kerning/ligatures, bidi runs, cluster-to-UTF-8-byte mapping and per-glyph fallback produce positioned glyph ids that both the CPU rasterizer and GPU mask atlas draw. Wrapping, alignment, caret placement and selection geometry use the same layout, and the damage differ uses its visual content width and line count rather than a parallel character approximation. Glyphs from one shaped run may be joined into a single coverage mask before compositing, matching the native engines. The layout cache is bounded and keyed by engine generation, font stack and style; loading a new face invalidates it and repaints.

The offscreen renderer exports follow the same platform split. On Windows, `WgpuRenderer`, `GpuInfo` and `GpuScene` are available and `RendererKind::Auto`/`Wgpu` use wgpu. On Linux, macOS and wasm those types are not exported; `create_renderer(RendererKind::Auto)` returns the software renderer without probing a GPU, and `RendererKind::Wgpu` returns `RenderError::BackendUnavailable` naming the platform backend. `capture_gpu` keeps its signature and returns `Ok(None)` outside Windows. Native windows do not go through `create_renderer`: they select the GL or Metal presenter directly, so `App::native_ui_backend` still reports `gl` or `metal` and falls back to `software` only when presentation initialization fails.

The CPU fallback remains usable on its own:

```rust
let frame = ui.render(Size::new(960.0, 540.0))?;
let pixels = myrust_core::ui::CpuRasterizer::rasterize(
    &frame.display,
    myrust_core::ui::RenderSize::new(960, 540),
    myrust_core::ui::Theme::dark().background,
)?;
```

## Damage

GPU presentation keeps a persistent front texture in a framebuffer. It compares adjacent `DisplayList`s (commands, transforms and scissors must all match), merges changed regions into at most eight disjoint rectangles, redraws only those rectangles with a scissor, and blits the front texture to the window. Changes covering more than half the window, or a resize, redraw the whole frame. An unchanged display list performs zero draw calls and performs no blit on the native presenter; the browser presenter follows the same rule inside a `requestAnimationFrame` tick. Recycling the mask atlas, gradient LUT or byte-bounded image cache within a frame re-emits the whole frame once; a frame that still exceeds the caches falls back to CPU presentation. Image cache keys include the source id and content version, so changed pixels are damaged even if the id is stable. `MYRUST_GPU_DEBUG=1` prints the selected backend and each frame's damage; the wasm build exposes damage counters as debug hooks for the functional suite.

## Frame pacing

Frames are driven by host input and `needs_animation_frame`. `NativeUi::render` may run up to two build passes when input is consumed, so a click can update state and be painted in one host frame. It does not start a timer or own a vsync loop.

`FrameStats` reports `layout_ms`, `paint_ms` and `total_ms` for the last production; it does not include softbuffer/GPU presentation or the host compositor. `needs_animation_frame` is best-effort: the native window loop decides when to wake, and a hidden window may stop. The web host requests frames through `requestAnimationFrame` only when input arrives or an animation frame is due; it does not poll on a fixed timer. `MYRUST_UNCAPPED=1` makes the native host wake immediately while an animation is active instead of waiting for the animation deadline.

The CPU rasterizer is deterministic for a command list and font. It reuses a bounded glyph bitmap cache exposed through `glyph_cache_stats` and `set_glyph_cache_enabled`, and `CpuFrame::rasterize_damaged` redraws only damage rectangles over a previous frame; a resize or full-damage frame falls back to `CpuRasterizer::rasterize`. It draws the same shaped glyph runs and the same joined-run coverage as the GPU path, while the GPU atlas keys each glyph by face id, glyph id, device size and synthetic weight. Decoded images use bilinear sampling and alpha blending on CPU, and a content-versioned texture cache on GPU; PNG/JPEG/WebP decoding is opt-in through `image-decode`. The offscreen GPU renderers are for tests and tools, not a public render graph.

There is no public FPS counter, vsync control, triple buffering policy or frame-deadline API. Use `FrameStats` plus host measurements; animation timing must not assume a fixed refresh rate.

## Debug switches

- `NO_GPU=1` forces CPU rasterization plus softbuffer.
- `MYRUST_GL_DEBUG=1` prints GL/EGL presenter diagnostics; `MYRUST_GL_WINDOW_SURFACE=1` opts into the EGL window surface instead of pbuffer readback.
- `MYRUST_GPU_DEBUG=1` prints the selected backend and each frame's damage.
- `MYRUST_METAL_DEBUG=1` prints Metal presenter startup, scene hole counts, transaction selection and frame timing to stderr. `MYRUST_METAL_DUMP=/path/front.ppm` writes the persistent front texture after each rendered frame; a `.pam` extension writes RGBA with alpha (holes are `(0,0,0,0)`). `MYRUST_METAL_MAX_DRAWABLES=1..3` lowers the drawable count for pressure tests.
- `MYRUST_UNCAPPED=1` lets an animating native window request the next frame immediately instead of waiting for the animation deadline.
- `MYRUST_FRAME_STATS` reports desktop frame and glyph-cache timings. `MYRUST_REDUCE_MOTION` is the reduce-motion policy consumed by `Context`.
