MyRust ships fixed internal shaders and exposes no shading language, shader compiler, GPU pipeline object or custom per-pixel effect. Drawing stays in `DisplayList`; the CPU rasterizer paints the same geometry, and the GPU scene renderers (GL/EGL, Metal and the Windows wgpu compatibility path) consume a fixed command subset through one shared instance layout.

The closest alternatives are `DrawCommand` gradients, rounded rects, circles, lines, SVG paths and text, plus caller-composed `Color` blends. A per-pixel effect needs a caller-side image buffer and a renderer outside `myrust-ui`.

## Text, paths and icons

Text, SVG paths and icon glyphs do not have caller-controllable shaders. `text` is shaped and rasterized by the platform text engine (Pango, CoreText, Canvas or Portable), uploaded to a glyph atlas, and sampled by the fixed scene shader; `DrawCommand::SvgPath` and `icon` are rasterized into coverage masks before reaching the GPU. Colors are baked into commands.

## Effects on elements

There is no public element-effect shader: no glow, refraction, distortion, noise or custom mask. The one built-in effect is backdrop blur, implemented as a GPU pass that copies the backdrop region, downsamples it by channel-wise box averaging, blurs rows then columns at 8 bits per channel, and composites the result for the effect batch. Drop shadows remain `DrawCommand` shadow instances rather than a shader surface.

## The backdrop

Backdrop blur is a `DisplayList::BackdropBlur` batch scoped to a rectangle. It samples the persistent front texture, not the desktop: window vibrancy requested through `WindowConfig::vibrancy` is still a platform window effect, and UI content cannot shade the area behind the native window. The Windows wgpu compatibility path reports backdrop batches as unsupported instead of drawing a wrong approximation.

## The language

MyRust has no shader authoring language, function library, include resolver or hot reload. The internal shader sources are GLSL for GL/WebGL2, MSL for Metal and WGSL for the Windows wgpu path; they are implementation details, not a public shader surface.

## Uniforms

There are no uniforms, uniform buffers, bindings, textures or per-draw parameters beyond the fixed fields on `DrawCommand`. A caller animating a value must rebuild colors/geometry per frame.

## Images

`ImageData`/`image` carries decoded RGBA8 into one image command. The CPU presenter samples it bilinearly; the GPU presenters upload content-versioned `RGBA8` or opaque-grayscale `R8` textures and sample them through the shared scene shader (NEAREST for glyph atlases, filtering for images). That sampler is fixed and not a public custom-shader surface.

## Errors and cost

There is no public shader compiler, reflection, pipeline cache, compile error type or GPU timing API. The backends embed their sources and compile them when they initialize (GLSL for GL/WebGL2, MSL for Metal, WGSL for wgpu); a compile failure becomes a backend initialization error. Cost is CPU rasterization plus the internal GPU work; failures surface as `RasterError`/`RenderError`, not shader diagnostics.

A real shader API would need a public pipeline/effect abstraction, GPU resource ownership, shader error reporting, cross-backend bindings and wasm/WebGL parity. None of that is present.
