//! Metal backend translated from `internal/gpu/metal` and the shared GL
//! scene shader.
//!
//! It consumes the same fourteen-`vec4` instances, batches, atlas, LUT, and
//! damage plan as the GL backend. The front texture persists across frames;
//! full damage clears it, partial damage only replays its scissored batches.
//! Effects copy the damaged backdrop into a grab texture, downsample, blur in
//! two passes, and bind the result while drawing the effect batch.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{kCGColorSpaceSRGB, CGColorSpace};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder,
    MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLDrawable, MTLLibrary,
    MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLResourceOptions, MTLScissorRect,
    MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CALayer, CAMetalDrawable, CAMetalLayer, CATransaction};

use super::{
    BackdropPlan, Builder, Frame, RenderSize, RenderStats, ATLAS_SIZE, LUT_ROWS, LUT_WIDTH,
};
use crate::render::RenderError;

const SCENE_MSL: &str = include_str!("scene.msl");

#[link(name = "System")]
extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, priority: i32) -> i32;
}

// QOS_CLASS_USER_INTERACTIVE, the main thread's class, as MyGo gives its
// drawable thread.
const QOS_USER_INTERACTIVE: u32 = 0x21;

/// Fetches the layer's next drawable on a thread of its own, as MyGo's
/// `metal/present.go` does: `nextDrawable` blocks while the display holds
/// every drawable, so the main thread must not be the one waiting. The
/// retained drawable crosses the channel as a raw pointer; the thread and
/// the renderer share its lifetime, and the renderer takes ownership back
/// on the main thread.
struct DrawableFetcher {
    requests: mpsc::Sender<()>,
    drawables: mpsc::Receiver<usize>,
    thread: Option<JoinHandle<()>>,
    fetching: bool,
}

impl DrawableFetcher {
    fn new(layer: &Retained<CAMetalLayer>) -> Option<Self> {
        let layer = Retained::as_ptr(layer) as usize;
        let (requests, request_rx) = mpsc::channel::<()>();
        let (drawable_tx, drawables) = mpsc::channel::<usize>();
        let thread = std::thread::Builder::new()
            .name("myrust-metal-drawable".into())
            .spawn(move || {
                unsafe {
                    pthread_set_qos_class_self_np(QOS_USER_INTERACTIVE, 0);
                }
                while request_rx.recv().is_ok() {
                    let drawable = autoreleasepool(|_| {
                        let layer = unsafe { &*(layer as *const CAMetalLayer) };
                        layer
                            .nextDrawable()
                            .map_or(0, |drawable| Retained::into_raw(drawable) as usize)
                    });
                    if drawable_tx.send(drawable).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            requests,
            drawables,
            thread: Some(thread),
            fetching: false,
        })
    }

    fn start(&mut self) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        if self.requests.send(()).is_err() {
            self.fetching = false;
        }
    }

    fn take(&mut self) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
        if !self.fetching {
            return None;
        }
        let raw = self.drawables.recv().ok()?;
        self.fetching = false;
        if raw == 0 {
            return None;
        }
        unsafe { Retained::from_raw(raw as *mut ProtocolObject<dyn CAMetalDrawable>) }
    }

    fn take_sized(
        &mut self,
        size: RenderSize,
    ) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
        let drawable = self.take()?;
        let texture = drawable.texture();
        if texture.width() != size.width as usize || texture.height() != size.height as usize {
            return None;
        }
        Some(drawable)
    }

    fn drain(&mut self) {
        drop(self.take());
    }

    fn stop(mut self) {
        self.drain();
        drop(self.requests);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ImageKey {
    id: String,
    version: u64,
    grayscale: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DownParams {
    origin: [i32; 2],
    limit: [i32; 2],
    shift: [i32; 2],
    down: i32,
    mode: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BlurParams {
    limit: [i32; 2],
    dir: [i32; 2],
    radius: i32,
    sigma: f32,
}

/// A Mac-only Metal renderer for the shared scene stream.
pub struct MetalRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    hole_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    dual_pipeline: Option<Retained<ProtocolObject<dyn MTLRenderPipelineState>>>,
    dual_fallback_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    down_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    blur_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    atlas: Retained<ProtocolObject<dyn MTLTexture>>,
    color_atlas: Retained<ProtocolObject<dyn MTLTexture>>,
    lut: Retained<ProtocolObject<dyn MTLTexture>>,
    white: Retained<ProtocolObject<dyn MTLTexture>>,
    target: Retained<ProtocolObject<dyn MTLTexture>>,
    layer: Option<Retained<CAMetalLayer>>,
    superlayer: Option<Retained<CALayer>>,
    contents_scale: f64,
    images: HashMap<ImageKey, Retained<ProtocolObject<dyn MTLTexture>>>,
    grab: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    backdrop: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    backdrop_temp: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    size: RenderSize,
    atlas_revision: u64,
    gradient_revision: u64,
    builder: Builder,
    last_stats: RenderStats,
    unsupported: usize,
    dual_enabled: bool,
    debug: bool,
    debug_frames: u64,
    debug_next_total_ms: f64,
    debug_next_max_ms: f64,
    debug_present_total_ms: f64,
    debug_present_max_ms: f64,
    debug_interval_total_ms: f64,
    debug_interval_max_ms: f64,
    last_present: Option<Instant>,
    drawable_fetcher: Option<DrawableFetcher>,
    uncapped: bool,
    synced: bool,
    sync_frame: bool,
    holes: bool,
}

impl Drop for MetalRenderer {
    fn drop(&mut self) {
        if let Some(fetcher) = self.drawable_fetcher.take() {
            fetcher.stop();
        }
    }
}

impl std::fmt::Debug for MetalRenderer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MetalRenderer")
            .field("size", &self.size)
            .field("dual_enabled", &self.dual_enabled)
            .finish_non_exhaustive()
    }
}

impl MetalRenderer {
    /// Creates the device, pipelines, textures, and an empty builder.
    pub fn new(size: RenderSize) -> Result<Self, RenderError> {
        Self::new_with_engine(size, crate::text::platform_text_engine_option())
    }

    /// Creates a renderer whose text is shaped and rasterized by `engine`.
    pub fn new_with_engine(
        size: RenderSize,
        engine: Option<Box<dyn crate::text::engine::TextEngine>>,
    ) -> Result<Self, RenderError> {
        if size.is_empty() {
            return Err(RenderError::InvalidSize {
                width: size.width,
                height: size.height,
            });
        }
        let device = MTLCreateSystemDefaultDevice()
            .ok_or_else(|| backend_error("Metal has no system default device"))?;
        let queue = device
            .newCommandQueue()
            .ok_or_else(|| backend_error("Metal has no command queue"))?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SCENE_MSL), None)
            .map_err(|error| backend_error(format!("compile scene.msl: {error:?}")))?;
        let pipeline =
            create_scene_pipeline(&device, &library, "scene_vertex", "scene_fragment", false)?;
        let hole_pipeline =
            create_scene_pipeline(&device, &library, "scene_vertex", "scene_fragment", true)?;
        let dual_pipeline = create_dual_pipeline(&device, &library).ok();
        let dual_fallback_pipeline = create_dual_fallback_pipeline(&device, &library)?;
        let down_pipeline = create_pass_pipeline(&device, &library, "down_fragment")?;
        let blur_pipeline = create_pass_pipeline(&device, &library, "blur_fragment")?;
        let atlas = create_texture(
            &device,
            MTLPixelFormat::R8Unorm,
            ATLAS_SIZE,
            ATLAS_SIZE,
            MTLTextureUsage::ShaderRead,
        )?;
        let color_atlas = create_texture(
            &device,
            MTLPixelFormat::RGBA8Unorm,
            ATLAS_SIZE,
            ATLAS_SIZE,
            MTLTextureUsage::ShaderRead,
        )?;
        let lut = create_texture(
            &device,
            MTLPixelFormat::RGBA8Unorm,
            LUT_WIDTH,
            LUT_ROWS,
            MTLTextureUsage::ShaderRead,
        )?;
        let white = create_texture(
            &device,
            MTLPixelFormat::RGBA8Unorm,
            1,
            1,
            MTLTextureUsage::ShaderRead,
        )?;
        write_texture(&white, &[255, 255, 255, 255], 1, 1);
        let target = create_texture(
            &device,
            MTLPixelFormat::BGRA8Unorm,
            size.width,
            size.height,
            MTLTextureUsage::RenderTarget,
        )?;
        let mut builder = Builder::new();
        if let Some(engine) = engine {
            builder.set_engine(engine);
        }
        Ok(Self {
            device,
            queue,
            pipeline,
            hole_pipeline,
            dual_pipeline: dual_pipeline.clone(),
            dual_fallback_pipeline,
            down_pipeline,
            blur_pipeline,
            atlas,
            color_atlas,
            lut,
            white,
            target,
            layer: None,
            superlayer: None,
            contents_scale: 1.0,
            images: HashMap::new(),
            grab: None,
            backdrop: None,
            backdrop_temp: None,
            size,
            atlas_revision: 0,
            gradient_revision: 0,
            builder,
            last_stats: RenderStats::default(),
            unsupported: 0,
            dual_enabled: dual_pipeline.is_some(),
            debug: std::env::var_os("MYRUST_METAL_DEBUG").is_some(),
            debug_frames: 0,
            debug_next_total_ms: 0.0,
            debug_next_max_ms: 0.0,
            debug_present_total_ms: 0.0,
            debug_present_max_ms: 0.0,
            debug_interval_total_ms: 0.0,
            debug_interval_max_ms: 0.0,
            last_present: None,
            drawable_fetcher: None,
            uncapped: static_uncapped(),
            synced: false,
            sync_frame: false,
            holes: false,
        })
    }

    /// Creates a renderer and attaches a `CAMetalLayer` below `view`'s layer.
    pub fn new_for_view(
        view: *mut c_void,
        size: RenderSize,
        scale: f64,
    ) -> Result<Self, RenderError> {
        let mut renderer = Self::new(size)?;
        renderer.attach_view(view, scale)?;
        Ok(renderer)
    }

    /// Adds and sizes the layer of a native view without replacing the
    /// renderer's persistent front texture.
    pub fn attach_view(&mut self, view: *mut c_void, scale: f64) -> Result<(), RenderError> {
        if view.is_null() {
            return Err(backend_error("Metal view pointer is null"));
        }
        let view = view.cast::<AnyObject>();
        let superlayer: Option<Retained<CALayer>> = unsafe { objc2::msg_send![view, layer] };
        let Some(superlayer) = superlayer else {
            return Err(backend_error("native view has no Core Animation layer"));
        };
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&self.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        // Effects read the drawable's backdrop in mygo; keep the same
        // allowance although our front texture owns the scene.
        layer.setFramebufferOnly(false);
        layer.setMaximumDrawableCount(metal_drawable_count());
        layer.setPresentsWithTransaction(true);
        if self.uncapped {
            layer.setDisplaySyncEnabled(false);
        }
        layer.setOpaque(false);
        if let Some(colorspace) = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) } {
            layer.setColorspace(Some(&colorspace));
        }
        let bounds = superlayer.bounds();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        layer.setFrame(bounds);
        layer.setContentsScale(scale);
        layer.setDrawableSize(CGSize::new(
            f64::from(self.size.width),
            f64::from(self.size.height),
        ));
        superlayer.addSublayer(&layer);
        CATransaction::commit();
        if let Some(old) = self.drawable_fetcher.take() {
            old.stop();
        }
        self.drawable_fetcher = DrawableFetcher::new(&layer);
        self.synced = true;
        self.sync_frame = true;
        self.layer = Some(layer);
        self.superlayer = Some(superlayer);
        self.contents_scale = scale;
        Ok(())
    }

    /// Blits the persistent front texture into the layer's next drawable
    /// and presents it. Frames changing the layer or showing holes present
    /// with the Core Animation transaction; the others take the drawable a
    /// background thread fetched and present as soon as the GPU draws
    /// them. Uncapped frames also disable display sync on the layer.
    pub fn present(&mut self) -> Result<(), RenderError> {
        let sync = std::mem::take(&mut self.sync_frame);
        let next_start = Instant::now();
        let layer = self
            .layer
            .as_ref()
            .ok_or_else(|| backend_error("Metal renderer has no CAMetalLayer"))?;
        if sync != self.synced {
            layer.setPresentsWithTransaction(sync);
            self.synced = sync;
        }
        let drawable = if sync {
            if let Some(fetcher) = self.drawable_fetcher.as_mut() {
                fetcher.drain();
            }
            layer.nextDrawable()
        } else {
            let size = self.size;
            self.drawable_fetcher
                .as_mut()
                .and_then(|fetcher| fetcher.take_sized(size))
                .or_else(|| layer.nextDrawable())
        }
        .ok_or_else(|| backend_error("CAMetalLayer produced no drawable"))?;
        let next_wait = next_start.elapsed();
        let texture = drawable.texture();
        let command = self
            .queue
            .commandBuffer()
            .ok_or_else(|| backend_error("Metal has no present command buffer"))?;
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| backend_error("Metal has no present blit encoder"))?;
        let origin = objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 };
        let size = objc2_metal::MTLSize {
            width: self.size.width as usize,
            height: self.size.height as usize,
            depth: 1,
        };
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &self.target,
                0,
                0,
                origin,
                size,
                &texture,
                0,
                0,
                origin,
            );
        }
        blit.endEncoding();
        let present_start = Instant::now();
        if sync {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            command.commit();
            command.waitUntilScheduled();
            drawable.present();
            CATransaction::commit();
        } else {
            let drawable: Retained<ProtocolObject<dyn MTLDrawable>> =
                unsafe { Retained::cast_unchecked(drawable) };
            command.presentDrawable(&drawable);
            command.commit();
            if let Some(fetcher) = self.drawable_fetcher.as_mut() {
                fetcher.start();
            }
        }
        let present_wait = present_start.elapsed();
        if self.debug {
            let now = Instant::now();
            let interval = self
                .last_present
                .map(|last| now.duration_since(last))
                .unwrap_or_default();
            self.last_present = Some(now);
            self.debug_frames += 1;
            self.debug_next_total_ms += next_wait.as_secs_f64() * 1000.0;
            self.debug_next_max_ms = self.debug_next_max_ms.max(next_wait.as_secs_f64() * 1000.0);
            self.debug_present_total_ms += present_wait.as_secs_f64() * 1000.0;
            self.debug_present_max_ms = self
                .debug_present_max_ms
                .max(present_wait.as_secs_f64() * 1000.0);
            self.debug_interval_total_ms += interval.as_secs_f64() * 1000.0;
            self.debug_interval_max_ms = self
                .debug_interval_max_ms
                .max(interval.as_secs_f64() * 1000.0);
            if self.debug_frames.is_multiple_of(30) {
                let count = self.debug_frames as f64;
                eprintln!(
                    "metal timing: frames={} next_avg={:.3}ms next_max={:.3}ms present_avg={:.3}ms present_max={:.3}ms interval_avg={:.3}ms interval_max={:.3}ms",
                    self.debug_frames,
                    self.debug_next_total_ms / count,
                    self.debug_next_max_ms,
                    self.debug_present_total_ms / count,
                    self.debug_present_max_ms,
                    self.debug_interval_total_ms / count,
                    self.debug_interval_max_ms,
                );
            }
        }
        Ok(())
    }

    /// Resizes the persistent front texture and the layer drawable.
    pub fn resize(&mut self, size: RenderSize, scale: f64) -> Result<(), RenderError> {
        if size == self.size && scale == self.contents_scale {
            return Ok(());
        }
        let target = create_texture(
            &self.device,
            MTLPixelFormat::BGRA8Unorm,
            size.width,
            size.height,
            MTLTextureUsage::RenderTarget,
        )?;
        self.target = target;
        self.size = size;
        self.contents_scale = scale;
        if let Some(fetcher) = self.drawable_fetcher.as_mut() {
            fetcher.drain();
        }
        self.sync_frame = true;
        if let (Some(layer), Some(superlayer)) = (&self.layer, &self.superlayer) {
            let bounds = superlayer.bounds();
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            layer.setFrame(bounds);
            layer.setContentsScale(scale);
            layer.setDrawableSize(CGSize::new(f64::from(size.width), f64::from(size.height)));
            CATransaction::commit();
        }
        Ok(())
    }

    /// Builds and draws one display list into the persistent front texture.
    pub fn render(
        &mut self,
        display: &crate::paint::DisplayList,
        damage: &crate::render::Damage,
        background: crate::paint::Color,
    ) -> Result<RenderStats, RenderError> {
        let holes = display
            .commands
            .iter()
            .any(|command| matches!(command, crate::paint::DrawCommand::Hole { .. }));
        let hole_commands = display
            .commands
            .iter()
            .filter(|command| matches!(command, crate::paint::DrawCommand::Hole { .. }))
            .count();
        if holes || self.holes {
            self.sync_frame = true;
        }
        self.holes = holes;
        if self.debug {
            eprintln!(
                "metal scene: holes={hole_commands} sync_frame={}",
                self.sync_frame
            );
        }
        let frame = self.builder.build(display, self.size, damage, background)?;
        if damage.is_empty() {
            self.last_stats = frame.stats.clone();
            return Ok(frame.stats);
        }
        self.render_frame(&frame, background, damage.is_full())
    }

    /// Draws an already built frame. `clear` erases the whole front texture
    /// first; partial damage continues from the previous frame.
    pub fn render_frame(
        &mut self,
        frame: &Frame,
        background: crate::paint::Color,
        clear: bool,
    ) -> Result<RenderStats, RenderError> {
        let atlas_revision = self.builder.atlas().revision();
        if self.atlas_revision != atlas_revision {
            let atlas = self.builder.atlas();
            write_texture(&self.atlas, atlas.pixels(), ATLAS_SIZE, ATLAS_SIZE);
            write_texture(
                &self.color_atlas,
                atlas.color_pixels(),
                ATLAS_SIZE,
                ATLAS_SIZE,
            );
            self.atlas_revision = atlas_revision;
        }
        let gradient_revision = self.builder.gradients().revision();
        if self.gradient_revision != gradient_revision {
            let gradients = self.builder.gradients();
            write_texture(&self.lut, gradients.pixels(), LUT_WIDTH, LUT_ROWS);
            self.gradient_revision = gradient_revision;
        }
        self.ensure_images(frame)?;
        let buffer = if frame.instances.is_empty() {
            None
        } else {
            let mut bytes = Vec::with_capacity(frame.instances.len() * 4);
            for value in &frame.instances {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            unsafe {
                self.device.newBufferWithBytes_length_options(
                    NonNull::new(bytes.as_ptr() as *mut c_void).unwrap(),
                    bytes.len(),
                    MTLResourceOptions::StorageModeShared,
                )
            }
        };
        let command = self
            .queue
            .commandBuffer()
            .ok_or_else(|| backend_error("Metal has no command buffer"))?;
        let mut encoder = self.begin_scene_encoder(&command, clear, background, buffer.as_ref())?;
        self.unsupported = 0;
        let mut drawn = 0usize;
        for batch in &frame.batches {
            if batch.count == 0 {
                continue;
            }
            if let Some(plan) = batch.backdrop {
                encoder.endEncoding();
                self.prepare_backdrop(&command, plan)?;
                encoder = self.begin_scene_encoder(&command, false, background, buffer.as_ref())?;
            }
            let pipeline = if batch.hole {
                &self.hole_pipeline
            } else if batch.dual_source {
                self.dual_pipeline
                    .as_ref()
                    .unwrap_or(&self.dual_fallback_pipeline)
            } else {
                &self.pipeline
            };
            encoder.setRenderPipelineState(pipeline);
            let backdrop = if batch.backdrop.is_some() {
                self.backdrop.as_ref().unwrap_or(&self.white)
            } else {
                &self.white
            };
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(backdrop), 4);
            }
            let image = batch.image.as_ref().and_then(|source| {
                self.images
                    .get(&ImageKey {
                        id: source.as_str().to_owned(),
                        version: source.version(),
                        grayscale: batch.grayscale,
                    })
                    .map(|texture| &**texture)
            });
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(image.unwrap_or(&self.white)), 2);
            }
            let scissor = batch.scissor;
            if scissor.width == 0 || scissor.height == 0 {
                continue;
            }
            encoder.setScissorRect(MTLScissorRect {
                x: scissor.x as usize,
                y: scissor.y as usize,
                width: scissor.width as usize,
                height: scissor.height as usize,
            });
            unsafe {
                encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                    batch.count as usize,
                    batch.first as usize,
                );
            }
            drawn += 1;
        }
        encoder.endEncoding();
        command.commit();
        command.waitUntilCompleted();
        let mut stats = frame.stats.clone();
        stats.draw_calls = drawn;
        self.last_stats = stats.clone();
        Ok(stats)
    }

    fn ensure_images(&mut self, frame: &Frame) -> Result<(), RenderError> {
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
            let texture = create_texture(
                &self.device,
                MTLPixelFormat::RGBA8Unorm,
                data.width(),
                data.height(),
                MTLTextureUsage::ShaderRead,
            )?;
            write_texture(&texture, data.pixels(), data.width(), data.height());
            self.images.insert(key, texture);
        }
        Ok(())
    }

    fn begin_scene_encoder(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        clear: bool,
        background: crate::paint::Color,
        buffer: Option<&Retained<ProtocolObject<dyn MTLBuffer>>>,
    ) -> Result<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>, RenderError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&self.target));
        attachment.setLoadAction(if clear {
            objc2_metal::MTLLoadAction::Clear
        } else {
            objc2_metal::MTLLoadAction::Load
        });
        attachment.setStoreAction(MTLStoreAction::Store);
        attachment.setClearColor(MTLClearColor {
            red: f64::from(background.r) / 255.0,
            green: f64::from(background.g) / 255.0,
            blue: f64::from(background.b) / 255.0,
            alpha: f64::from(background.a) / 255.0,
        });
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| backend_error("Metal has no render encoder"))?;
        encoder.setRenderPipelineState(&self.pipeline);
        encoder.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(self.size.width),
            height: f64::from(self.size.height),
            znear: 0.0,
            zfar: 1.0,
        });
        let size = [self.size.width as f32, self.size.height as f32];
        let lut_rows = LUT_ROWS as f32;
        unsafe {
            encoder.setVertexBytes_length_atIndex(
                NonNull::new(size.as_ptr() as *mut c_void).unwrap(),
                std::mem::size_of_val(&size),
                1,
            );
            if let Some(buffer) = buffer {
                encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, 0);
            }
            encoder.setFragmentBytes_length_atIndex(
                NonNull::new(&lut_rows as *const f32 as *mut c_void).unwrap(),
                std::mem::size_of_val(&lut_rows),
                0,
            );
            encoder.setFragmentTexture_atIndex(Some(&self.atlas), 0);
            encoder.setFragmentTexture_atIndex(Some(&self.lut), 1);
            encoder.setFragmentTexture_atIndex(Some(&self.white), 2);
            encoder.setFragmentTexture_atIndex(Some(&self.color_atlas), 3);
            encoder.setFragmentTexture_atIndex(Some(&self.white), 4);
        }
        Ok(encoder)
    }

    fn prepare_backdrop(
        &mut self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        plan: BackdropPlan,
    ) -> Result<(), RenderError> {
        let width = plan.width;
        let height = plan.height;
        let down_width = width.div_ceil(plan.down);
        let down_height = height.div_ceil(plan.down);
        if width == 0 || height == 0 || down_width == 0 || down_height == 0 {
            return Ok(());
        }
        let grab = create_texture(
            &self.device,
            MTLPixelFormat::BGRA8Unorm,
            width,
            height,
            MTLTextureUsage::ShaderRead,
        )?;
        let backdrop = create_texture(
            &self.device,
            MTLPixelFormat::RGBA8Unorm,
            down_width,
            down_height,
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
        )?;
        let temp = create_texture(
            &self.device,
            MTLPixelFormat::RGBA8Unorm,
            down_width,
            down_height,
            MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead,
        )?;
        let blit = command
            .blitCommandEncoder()
            .ok_or_else(|| backend_error("Metal has no blit encoder"))?;
        unsafe {
            blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
                &self.target,
                0,
                0,
                objc2_metal::MTLOrigin { x: plan.x as usize, y: plan.y as usize, z: 0 },
                objc2_metal::MTLSize { width: width as usize, height: height as usize, depth: 1 },
                &grab,
                0,
                0,
                objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            );
        }
        blit.endEncoding();
        let down = DownParams {
            origin: [0, 0],
            limit: [width as i32 - 1, height as i32 - 1],
            shift: [0, 0],
            down: plan.down as i32,
            // Metal's target rows run top-down, unlike GL's bottom-up FBO.
            mode: 2,
        };
        self.run_pass(
            command,
            &backdrop,
            &self.down_pipeline,
            &grab,
            &down,
            RenderSize::new(down_width, down_height),
        )?;
        if plan.radius > 0 {
            let horizontal = BlurParams {
                limit: [down_width as i32 - 1, down_height as i32 - 1],
                dir: [1, 0],
                radius: plan.radius as i32,
                sigma: plan.sigma,
            };
            self.run_pass(
                command,
                &temp,
                &self.blur_pipeline,
                &backdrop,
                &horizontal,
                RenderSize::new(down_width, down_height),
            )?;
            let vertical = BlurParams {
                dir: [0, 1],
                ..horizontal
            };
            self.run_pass(
                command,
                &backdrop,
                &self.blur_pipeline,
                &temp,
                &vertical,
                RenderSize::new(down_width, down_height),
            )?;
        }
        self.grab = Some(grab);
        self.backdrop = Some(backdrop);
        self.backdrop_temp = Some(temp);
        Ok(())
    }

    fn run_pass<T: Copy>(
        &self,
        command: &ProtocolObject<dyn MTLCommandBuffer>,
        target: &ProtocolObject<dyn MTLTexture>,
        pipeline: &ProtocolObject<dyn MTLRenderPipelineState>,
        source: &ProtocolObject<dyn MTLTexture>,
        params: &T,
        size: RenderSize,
    ) -> Result<(), RenderError> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(objc2_metal::MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::Store);
        attachment.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 0.0,
        });
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or_else(|| backend_error("Metal has no effect encoder"))?;
        encoder.setRenderPipelineState(pipeline);
        encoder.setViewport(MTLViewport {
            originX: 0.0,
            originY: 0.0,
            width: f64::from(size.width),
            height: f64::from(size.height),
            znear: 0.0,
            zfar: 1.0,
        });
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(source), 0);
            encoder.setFragmentBytes_length_atIndex(
                NonNull::new(params as *const T as *mut c_void).unwrap(),
                std::mem::size_of::<T>(),
                0,
            );
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                1,
            );
        }
        encoder.endEncoding();
        Ok(())
    }

    /// Reads the persistent front texture as top-down RGBA8.
    pub fn read_rgba(&self) -> Result<Vec<u8>, RenderError> {
        let width = self.size.width as usize;
        let height = self.size.height as usize;
        let mut pixels = vec![0_u8; width * height * 4];
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: objc2_metal::MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        unsafe {
            self.target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(pixels.as_mut_ptr() as *mut c_void).unwrap(),
                width * 4,
                region,
                0,
            );
        }
        // The front texture is BGRA8 so it can be blitted straight into the
        // CAMetalLayer drawable. Public readback has always been RGBA.
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        Ok(pixels)
    }

    /// Number of batches skipped because their data path is not ported yet.
    pub fn unsupported_batches(&self) -> usize {
        self.unsupported
    }

    /// Whether the dual-source pipeline compiled on this GPU.
    pub fn dual_source_enabled(&self) -> bool {
        self.dual_enabled
    }

    /// Returns the statistics from the last frame.
    pub fn last_stats(&self) -> &RenderStats {
        &self.last_stats
    }
}

fn create_scene_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    vertex_name: &str,
    fragment_name: &str,
    hole: bool,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, RenderError> {
    let vertex = library
        .newFunctionWithName(&NSString::from_str(vertex_name))
        .ok_or_else(|| backend_error("scene.msl has no vertex function"))?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str(fragment_name))
        .ok_or_else(|| backend_error("scene.msl has no fragment function"))?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    attachment.setBlendingEnabled(true);
    if hole {
        attachment.setSourceRGBBlendFactor(objc2_metal::MTLBlendFactor::Zero);
        attachment.setDestinationRGBBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
        attachment.setSourceAlphaBlendFactor(objc2_metal::MTLBlendFactor::Zero);
        attachment.setDestinationAlphaBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
    } else {
        attachment.setSourceRGBBlendFactor(objc2_metal::MTLBlendFactor::One);
        attachment.setDestinationRGBBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
        attachment.setSourceAlphaBlendFactor(objc2_metal::MTLBlendFactor::One);
        attachment.setDestinationAlphaBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
    }
    attachment.setRgbBlendOperation(objc2_metal::MTLBlendOperation::Add);
    attachment.setAlphaBlendOperation(objc2_metal::MTLBlendOperation::Add);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| backend_error(format!("create scene pipeline: {error:?}")))
}

fn create_dual_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, RenderError> {
    let vertex = library
        .newFunctionWithName(&NSString::from_str("scene_vertex"))
        .ok_or_else(|| backend_error("scene.msl has no scene_vertex"))?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str("scene_fragment_dual"))
        .ok_or_else(|| backend_error("scene.msl has no scene_fragment_dual"))?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    attachment.setBlendingEnabled(true);
    attachment.setSourceRGBBlendFactor(objc2_metal::MTLBlendFactor::One);
    attachment.setDestinationRGBBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSource1Color);
    attachment.setSourceAlphaBlendFactor(objc2_metal::MTLBlendFactor::One);
    attachment.setDestinationAlphaBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSource1Alpha);
    attachment.setRgbBlendOperation(objc2_metal::MTLBlendOperation::Add);
    attachment.setAlphaBlendOperation(objc2_metal::MTLBlendOperation::Add);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| backend_error(format!("create dual-source pipeline: {error:?}")))
}

fn create_dual_fallback_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, RenderError> {
    let vertex = library
        .newFunctionWithName(&NSString::from_str("scene_vertex"))
        .ok_or_else(|| backend_error("scene.msl has no scene_vertex"))?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str("scene_fragment"))
        .ok_or_else(|| backend_error("scene.msl has no scene_fragment"))?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    attachment.setBlendingEnabled(true);
    attachment.setSourceRGBBlendFactor(objc2_metal::MTLBlendFactor::One);
    attachment.setDestinationRGBBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
    attachment.setSourceAlphaBlendFactor(objc2_metal::MTLBlendFactor::One);
    attachment.setDestinationAlphaBlendFactor(objc2_metal::MTLBlendFactor::OneMinusSourceAlpha);
    attachment.setRgbBlendOperation(objc2_metal::MTLBlendOperation::Add);
    attachment.setAlphaBlendOperation(objc2_metal::MTLBlendOperation::Add);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| backend_error(format!("create dual-source fallback pipeline: {error:?}")))
}

fn create_pass_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    fragment_name: &str,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, RenderError> {
    let vertex = library
        .newFunctionWithName(&NSString::from_str("pass_vertex"))
        .ok_or_else(|| backend_error("scene.msl has no pass_vertex"))?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str(fragment_name))
        .ok_or_else(|| backend_error("scene.msl has no effect fragment"))?;
    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| backend_error(format!("create effect pipeline: {error:?}")))
}

fn create_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    format: MTLPixelFormat,
    width: u32,
    height: u32,
    usage: MTLTextureUsage,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, RenderError> {
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            format,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(usage);
    descriptor.setStorageMode(objc2_metal::MTLStorageMode::Shared);
    device
        .newTextureWithDescriptor(&descriptor)
        .ok_or_else(|| backend_error("Metal could not create a scene texture"))
}

fn write_texture(texture: &ProtocolObject<dyn MTLTexture>, bytes: &[u8], width: u32, height: u32) {
    let region = objc2_metal::MTLRegion {
        origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
        size: objc2_metal::MTLSize {
            width: width as usize,
            height: height as usize,
            depth: 1,
        },
    };
    let bpp = if bytes.len() == width as usize * height as usize * 4 {
        4
    } else {
        1
    };
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            region,
            0,
            NonNull::new(bytes.as_ptr() as *mut c_void).unwrap(),
            width as usize * bpp,
        );
    }
}

fn backend_error(message: impl Into<String>) -> RenderError {
    RenderError::BackendFailure {
        message: message.into(),
    }
}

/// Reads MYRUST_UNCAPPED once, with the semantics of MyGo's
/// `pacing.Setting`: only 1/true/on/yes asks for uncapped presentation.
fn static_uncapped() -> bool {
    match std::env::var("MYRUST_UNCAPPED") {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "off" | "no" => false,
            "1" | "true" | "on" | "yes" => true,
            _ => {
                eprintln!(
                    "myrust: MYRUST_UNCAPPED={value:?} is neither 1 nor 0: frames stay paced by the display"
                );
                false
            }
        },
        Err(_) => false,
    }
}

/// Three drawables, as MyGo chooses; a test may lower the count to put
/// pressure on the fetch thread.
fn metal_drawable_count() -> usize {
    std::env::var("MYRUST_METAL_MAX_DRAWABLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|count| count.clamp(1, 3))
        .unwrap_or(3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{ImageData, ImageHandle};
    use crate::paint::{Color, DisplayList, DrawCommand, Radius};
    use crate::present::CpuRasterizer;
    use crate::render::Damage;
    use crate::text::engine::{
        DecorStroke, DecorationRequest, EngineId, FamilyScope, FontFamily, FontId, FontMetrics,
        GlyphMask, GlyphMaskFormat, GlyphRequest, LayoutGlyph, PositionGrid, ShapeRequest,
        ShapedLine, ShapedParagraph, ShapedRun, TextEngine, TextEngineError, TextParams, TextStyle,
    };

    struct SubpixelEngine;

    impl TextEngine for SubpixelEngine {
        fn id(&self) -> EngineId {
            EngineId(92)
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

    fn render_scene(renderer: &mut MetalRenderer) -> Vec<u8> {
        let size = renderer.size;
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
        renderer
            .render(&display, &Damage::full(), Color::rgb(20, 20, 24))
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-scene", &pixels, size);
        pixels
    }

    #[test]
    fn metal_offscreen_scene_draws_shared_instances() {
        let size = RenderSize::new(200, 120);
        let mut renderer = MetalRenderer::new_with_engine(
            size,
            Some(Box::new(crate::text::engine::PortableEngine::new())),
        )
        .expect("Metal renderer");
        let pixels = render_scene(&mut renderer);
        assert_eq!(renderer.unsupported_batches(), 0);
        assert_eq!(
            &pixels[(24 * 200 + 24) * 4..(24 * 200 + 24) * 4 + 4],
            &[220, 60, 50, 255]
        );
        let changed = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[..3] != [20, 20, 24])
            .count();
        assert!(changed > 2000, "only {changed} scene pixels changed");
    }

    #[test]
    fn metal_readback_has_top_left_orientation() {
        let size = RenderSize::new(8, 8);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let display = DisplayList {
            commands: vec![DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
                color: Color::rgb(255, 0, 0),
            }],
        };
        renderer
            .render(&display, &Damage::full(), Color::rgb(0, 0, 255))
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        assert_eq!(&pixels[0..4], &[255, 0, 0, 255]);
        let bottom = (7 * 8 + 7) * 4;
        assert_eq!(&pixels[bottom..bottom + 4], &[0, 0, 255, 255]);
    }

    #[test]
    fn metal_image_sprite_is_sampled_top_down() {
        let size = RenderSize::new(64, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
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
        renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round26-metal-image", &pixels, size);
        assert_eq!(pixel(&pixels, size, 4, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 28, 4), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, size, 4, 28), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, size, 28, 28), [0, 0, 255, 255]);
        let gray = pixel(&pixels, size, 36, 4);
        assert_eq!(gray[0], gray[1]);
        assert_eq!(gray[1], gray[2]);
        assert_eq!(renderer.unsupported_batches(), 0);
    }

    #[test]
    fn metal_hole_erases_destination_coverage() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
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
            ],
        };
        renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-hole", &pixels, size);
        assert_eq!(pixel(&pixels, size, 16, 16), [0, 0, 0, 0]);
        assert_eq!(pixel(&pixels, size, 2, 2), [255, 0, 0, 255]);
    }

    #[test]
    fn metal_hole_matches_the_cpu_coverage_plane() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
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
        renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let gpu = renderer.read_rgba().unwrap();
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
            assert_eq!(straight[3], cpu.alpha[index], "alpha at {x},{y}");
            if cpu.alpha[index] > 0 {
                let cpu_straight = [
                    ((cpu.pixels[index] >> 16) & 0xff) as u8,
                    ((cpu.pixels[index] >> 8) & 0xff) as u8,
                    (cpu.pixels[index] & 0xff) as u8,
                ];
                for channel in 0..3 {
                    assert!(straight[channel].abs_diff(cpu_straight[channel]) <= 1);
                }
            }
        }
    }

    #[test]
    fn metal_backdrop_blur_smears_the_edge_it_reads() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let display = DisplayList {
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
        renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-backdrop", &pixels, size);
        let edge = pixel(&pixels, size, 15, 16);
        assert!(edge[0] > 0 && edge[1] > 0, "edge was not blurred: {edge:?}");
    }

    #[test]
    fn metal_backdrop_keeps_the_frame_y_orientation() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 16.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::Rect {
                    x: 0.0,
                    y: 16.0,
                    width: 32.0,
                    height: 16.0,
                    color: Color::rgb(0, 0, 255),
                },
                DrawCommand::BackdropBlur {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(0.0),
                    blur: 6.0,
                },
            ],
        };
        renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        let top = pixel(&pixels, size, 16, 10);
        let bottom = pixel(&pixels, size, 16, 21);
        assert!(top[0] > top[2], "top of the effect must stay red: {top:?}");
        assert!(
            bottom[2] > bottom[0],
            "bottom of the effect must stay blue: {bottom:?}"
        );
    }

    #[test]
    fn metal_cull_drops_a_covered_fill_and_keeps_its_pixels() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let display = DisplayList {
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
        let stats = renderer
            .render(&display, &Damage::full(), Color::BLACK)
            .unwrap();
        assert_eq!(stats.culled_operations, 1);
        assert_eq!(stats.drawn_vertices, 1);
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-cull", &pixels, size);
        assert_eq!(pixel(&pixels, size, 16, 16), [0, 0, 255, 255]);
    }

    #[test]
    fn metal_bands_match_the_whole_shadow() {
        let size = RenderSize::new(400, 400);
        let mut banded_renderer =
            MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let mut whole_renderer =
            MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        whole_renderer.builder.set_bands_enabled(false);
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
        let banded_stats = banded_renderer
            .render(&display, &Damage::full(), Color::WHITE)
            .unwrap();
        let whole_stats = whole_renderer
            .render(&display, &Damage::full(), Color::WHITE)
            .unwrap();
        assert!(banded_stats.bands > 0);
        assert_eq!(whole_stats.bands, 0);
        let banded = banded_renderer.read_rgba().unwrap();
        let whole = whole_renderer.read_rgba().unwrap();
        write_ppm("round24-metal-bands", &banded, size);
        assert_eq!(banded, whole);
    }

    #[test]
    fn metal_partial_damage_keeps_the_previous_front() {
        let size = RenderSize::new(32, 32);
        let mut renderer = MetalRenderer::new_with_engine(size, None).expect("Metal renderer");
        let red = DisplayList {
            commands: vec![DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
                color: Color::rgb(255, 0, 0),
            }],
        };
        renderer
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
        renderer
            .render(
                &blue,
                &Damage::partial(vec![crate::paint::Rect::new(8.0, 8.0, 8.0, 8.0)]),
                Color::BLACK,
            )
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-damage", &pixels, size);
        assert_eq!(pixel(&pixels, size, 12, 12), [0, 0, 255, 255]);
        assert_eq!(pixel(&pixels, size, 2, 2), [255, 0, 0, 255]);
    }

    #[test]
    fn metal_dual_source_blends_each_channel_and_falls_back_to_the_mean() {
        let size = RenderSize::new(16, 16);
        let mut renderer = MetalRenderer::new_with_engine(size, Some(Box::new(SubpixelEngine)))
            .expect("Metal renderer");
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
        let dual = renderer.dual_source_enabled();
        renderer
            .render(&display, &Damage::full(), Color::rgba(0, 0, 0, 0))
            .unwrap();
        let pixels = renderer.read_rgba().unwrap();
        write_ppm("round24-metal-dual", &pixels, size);
        let center = pixel(&pixels, size, 8, 8);
        if dual {
            assert_eq!(center[3], 96, "dual alpha is the mean coverage");
            assert!(
                center[0].abs_diff(255) <= 1 && center[1].abs_diff(32) <= 1 && center[2] <= 1,
                "each channel keeps its own coverage: {center:?}"
            );
            let saved = renderer.dual_pipeline.take();
            renderer
                .render(&display, &Damage::full(), Color::rgba(0, 0, 0, 0))
                .unwrap();
            let fallback = pixel(&renderer.read_rgba().unwrap(), size, 8, 8);
            assert_eq!(fallback[3], 96, "fallback alpha is the mean coverage");
            assert!(
                fallback[0].abs_diff(96) <= 1
                    && fallback[1].abs_diff(96) <= 1
                    && fallback[2].abs_diff(96) <= 1,
                "fallback uses the mean for every channel: {fallback:?}"
            );
            renderer.dual_pipeline = saved;
        } else {
            assert_eq!(center[0], center[1]);
            assert_eq!(center[1], center[2]);
        }
    }
}
