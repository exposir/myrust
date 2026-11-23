//! Backend-neutral GPU scene construction.
//!
//! The builder turns a display list into the same instanced-quad stream for
//! every renderer. One instance carries mygo's fourteen `vec4` fields: the
//! rect, corner radii, inner radii, two colors, border, gradient, texture
//! rect, clip, clip radii, parameters, and three affine transform rows. The
//! backends share one shader model and differ only in API calls.

use std::collections::HashMap;

use crate::font::FontFace;
use crate::image::ImageHandle;
use crate::layout::Point;
use crate::paint::{Color, DisplayList, DrawCommand, GradientStop, Radius, Rect, TextAlignment};
use crate::render::{
    intersect_rects, snap_axis_aligned_rect, Damage, RenderError, RenderSize, RenderStats,
    TransformMatrix,
};
use crate::svg::parse_svg_path;
use crate::text::engine::{
    join_alpha_glyphs, BaseDirection, EngineId, GlyphMaskFormat, JoinedGlyph, Shade,
    ShapeCacheKey, ShapeRequest, TextEngine, TextStyle,
};
use crate::text::layout_text_shaped;

pub mod gl;
#[cfg(not(target_arch = "wasm32"))]
pub mod sum;

/// Floats per instance: fourteen four-float vectors.
pub const INSTANCE_FLOATS: usize = 14 * 4;
/// Width and height of the R8 coverage atlas.
pub const ATLAS_SIZE: u32 = 4096;

static ATLAS_RESETS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ATLAS_ALLOC: [std::sync::atomic::AtomicU64; 5] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Number of times the mask atlas was recycled (debug hook).
pub fn atlas_resets() -> u64 {
    ATLAS_RESETS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Mask pixels allocated by kind since the module loaded (debug hook).
///
/// Returns `(glyph, shadow, svg, other, count)`.
pub fn atlas_alloc_stats() -> [u64; 5] {
    [
        ATLAS_ALLOC[0].load(std::sync::atomic::Ordering::Relaxed),
        ATLAS_ALLOC[1].load(std::sync::atomic::Ordering::Relaxed),
        ATLAS_ALLOC[2].load(std::sync::atomic::Ordering::Relaxed),
        ATLAS_ALLOC[3].load(std::sync::atomic::Ordering::Relaxed),
        ATLAS_ALLOC[4].load(std::sync::atomic::Ordering::Relaxed),
    ]
}
/// Width of a gradient LUT row.
pub const LUT_WIDTH: u32 = 1024;
/// Maximum number of gradient LUT rows.
pub const LUT_ROWS: u32 = 256;

/// Integer scissor rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scissor {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Scissor {
    fn empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    fn right(self) -> u32 {
        self.x + self.width
    }

    fn bottom(self) -> u32 {
        self.y + self.height
    }

    fn intersect(self, other: Self) -> Self {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Self {
            x: left,
            y: top,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
        }
    }

    fn contains(self, other: Self) -> bool {
        !other.empty()
            && self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }
}

struct CullPlan {
    visible: Option<Scissor>,
    occluder: Option<Scissor>,
    barrier: bool,
}

/// Which paths of the shader a batch needs, as mygo's `gpu.Class`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum BatchClass {
    /// The whole shader.
    #[default]
    General = 0,
    /// Solid, unrounded, untransformed fills at opacity one.
    Plain = 1,
    /// Other fills: gradients, borders, dashes.
    Fill = 2,
    /// Shadows.
    Shadow = 3,
    /// Mask glyphs.
    Glyph = 4,
    /// Subpixel glyphs.
    Subpixel = 5,
    /// Images and color glyphs.
    Image = 6,
}

/// A run of instances sharing a scissor, image, class, and blend state.
#[derive(Debug, Clone)]
pub struct Batch {
    /// Scissor rectangle.
    pub scissor: Scissor,
    /// First instance index.
    pub first: u32,
    /// Instance count.
    pub count: u32,
    /// Decoded image sampled by the batch, if any.
    pub image: Option<ImageHandle>,
    /// Whether the image is converted to luminance.
    pub grayscale: bool,
    /// Shader class shared by every instance.
    pub class: BatchClass,
    /// The batch erases destination coverage instead of painting it.
    pub hole: bool,
    /// Every fill instance has an opaque color. The grown quad still carries
    /// a transparent antialiasing fringe, so renderers must blend coverage.
    pub opaque: bool,
    /// The batch reads the frame drawn so far (a backdrop effect).
    pub backdrop: Option<BackdropPlan>,
    /// The batch uses a per-channel second color for blending.
    pub dual_source: bool,
}

/// The frame area a backdrop effect reads, and its blur radius in device
/// pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropPlan {
    /// Left edge in device pixels.
    pub x: u32,
    /// Top edge in device pixels.
    pub y: u32,
    /// Width in device pixels.
    pub width: u32,
    /// Height in device pixels.
    pub height: u32,
    /// Blur radius in device pixels.
    pub blur: u32,
    /// The squares the area is averaged over, in device pixels.
    pub down: u32,
    /// The Gaussian's standard deviation, in down texels.
    pub sigma: f32,
    /// The blur's radius, in down texels.
    pub radius: u32,
}

#[derive(Clone)]
struct InstanceDesc {
    transform: TransformMatrix,
    rect: [f32; 4],
    radii: [f32; 4],
    inner: [f32; 4],
    color: Color,
    color2: [f32; 4],
    border: [f32; 4],
    grad: [f32; 4],
    uv: [f32; 4],
    params: [f32; 4],
    class: BatchClass,
    hole: bool,
    opaque: bool,
    dual: bool,
    backdrop: Option<BackdropPlan>,
    image: Option<ImageHandle>,
    grayscale: bool,
}

impl Default for InstanceDesc {
    fn default() -> Self {
        Self {
            transform: TransformMatrix::IDENTITY,
            rect: [0.0; 4],
            radii: [0.0; 4],
            inner: [0.0; 4],
            color: Color::WHITE,
            color2: [0.0; 4],
            border: [0.0; 4],
            grad: [0.0; 4],
            uv: [0.0; 4],
            params: [0.0; 4],
            class: BatchClass::General,
            hole: false,
            opaque: false,
            dual: false,
            backdrop: None,
            image: None,
            grayscale: false,
        }
    }
}

/// One built frame, ready for a backend to upload and draw.
#[derive(Debug, Default)]
pub struct Frame {
    /// `INSTANCE_FLOATS` floats per instance.
    pub instances: Vec<f32>,
    /// Batches in draw order.
    pub batches: Vec<Batch>,
    /// GPU submission statistics.
    pub stats: RenderStats,
}

impl Frame {
    /// Returns mygo's `Builder.Summary` line for the built frame.
    pub fn summary(&self) -> String {
        let mut classes = [0usize; 7];
        let mut opaque = 0usize;
        for batch in &self.batches {
            classes[batch.class as usize] += 1;
            opaque += usize::from(batch.opaque);
        }
        format!(
            "{} instances in {} batches ({} opaque; by class general {}, plain {}, fill {}, shadow {}, glyph {}, subpixel {}, image {}), {} ops culled, {} opaque cores, {} bands",
            self.instances.len() / INSTANCE_FLOATS,
            self.batches.len(),
            opaque,
            classes[0],
            classes[1],
            classes[2],
            classes[3],
            classes[4],
            classes[5],
            classes[6],
            self.stats.culled_operations,
            self.stats.opaque_cores,
            self.stats.bands,
        )
    }
}

/// One mask rasterized by the CPU and placed in the atlas.
#[derive(Debug, Clone)]
pub struct Mask {
    /// Bitmap width.
    pub width: u32,
    /// Bitmap height.
    pub height: u32,
    /// Row-major coverage.
    pub coverage: Vec<u8>,
    /// Row-major premultiplied RGBA for color glyphs, empty for coverage masks.
    pub color: Vec<u8>,
    /// Whether `color` holds per-channel subpixel coverage.
    pub subpixel: bool,
    /// Horizontal offset from the pen.
    pub bearing_x: i32,
    /// Vertical offset from the baseline.
    pub bearing_y: i32,
}

/// A mask's position and bearings in the atlas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskEntry {
    /// Normalized atlas rectangle.
    pub uv: [f32; 4],
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Horizontal offset from the pen.
    pub bearing_x: i32,
    /// Vertical offset from the baseline.
    pub bearing_y: i32,
    /// Whether the entry samples the RGBA atlas instead of coverage.
    pub color: bool,
    /// Whether the RGBA atlas holds subpixel coverage.
    pub subpixel: bool,
}

/// Keys the masks in the atlas by content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MaskKey {
    /// A rasterized glyph.
    Glyph {
        /// Text engine that produced the glyph.
        engine: u64,
        /// Engine font-registry generation.
        generation: u64,
        /// Font identity.
        font_id: u64,
        /// Glyph identity.
        glyph_id: u32,
        /// Font size in quarter pixels.
        size_quarters: u32,
        /// Synthetic weight.
        weight: u16,
        /// Text shade.
        shade: u8,
        /// Subpixel offset bits, so each rasterized pen phase is distinct.
        dx_bits: u32,
        /// Whether the mask holds per-channel coverage.
        subpixel: bool,
    },
    /// Glyphs of one run whose coverage was joined, as cairo composites them.
    GlyphRun {
        /// Text engine that produced the run.
        engine: u64,
        /// Engine font-registry generation.
        generation: u64,
        /// Font identity.
        font_id: u64,
        /// Font size in quarter pixels.
        size_quarters: u32,
        /// Synthetic weight.
        weight: u16,
        /// Text shade.
        shade: u8,
        /// Glyph identities and their pen positions in device pixels,
        /// relative to the run's first pen.
        glyphs: Vec<(u32, i32, i32, u32)>,
    },
    /// A filled SVG viewport.
    SvgFill {
        /// Path data.
        path: String,
        /// Raster width.
        width: u32,
        /// Raster height.
        height: u32,
        /// Scale in quarter pixels.
        scale_quarters: u32,
    },
    /// A stroked SVG viewport.
    SvgStroke {
        /// Path data.
        path: String,
        /// Raster width.
        width: u32,
        /// Raster height.
        height: u32,
        /// Scale in quarter pixels.
        scale_quarters: u32,
        /// Stroke width in quarter pixels.
        stroke_quarters: u32,
    },
    /// A blurred rounded-box shadow.
    Shadow {
        /// Raster width.
        width: u32,
        /// Raster height.
        height: u32,
        /// Radius in quarter pixels.
        radius_quarters: u32,
        /// Blur in quarter pixels.
        blur_quarters: u32,
    },
}

/// CPU-owned shelf-packed R8 coverage atlas with an RGBA color plane.
#[derive(Debug)]
pub struct MaskAtlas {
    pixels: Vec<u8>,
    color_pixels: Vec<u8>,
    revision: u64,
    shelves: Vec<Shelf>,
    next_y: u32,
    entries: HashMap<MaskKey, MaskEntry>,
}

/// One packed row of the mask atlas; later small masks can reuse its tail.
#[derive(Debug, Clone, Copy)]
struct Shelf {
    y: u32,
    height: u32,
    x: u32,
}

impl MaskAtlas {
    fn new() -> Self {
        Self {
            pixels: vec![0; (ATLAS_SIZE * ATLAS_SIZE) as usize],
            color_pixels: vec![0; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize],
            revision: 1,
            shelves: Vec::new(),
            next_y: 0,
            entries: HashMap::new(),
        }
    }

    /// Returns the full R8 atlas.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the full RGBA color atlas.
    pub fn color_pixels(&self) -> &[u8] {
        &self.color_pixels
    }

    /// Returns a revision that changes whenever the atlas changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Returns a cached entry.
    pub fn get(&self, key: &MaskKey) -> Option<MaskEntry> {
        self.entries.get(key).copied()
    }

    /// Allocates and copies a mask, recycling the atlas if it is full.
    pub fn entry(&mut self, key: MaskKey, mask: Mask) -> Option<MaskEntry> {
        if let Some(entry) = self.entries.get(&key) {
            return Some(*entry);
        }
        let (x, y) = match self.allocate(mask.width, mask.height) {
            Some(position) => position,
            None => {
                self.reset();
                self.allocate(mask.width, mask.height)?
            }
        };
        let kind = match &key {
            MaskKey::Glyph { .. } | MaskKey::GlyphRun { .. } => 0,
            MaskKey::Shadow { .. } => 1,
            MaskKey::SvgFill { .. } | MaskKey::SvgStroke { .. } => 2,
            _ => 3,
        };
        ATLAS_ALLOC[kind].fetch_add(
            u64::from(mask.width) * u64::from(mask.height),
            std::sync::atomic::Ordering::Relaxed,
        );
        ATLAS_ALLOC[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for row in 0..mask.height as usize {
            let source = row * mask.width as usize;
            let destination = (y as usize + row) * ATLAS_SIZE as usize + x as usize;
            self.pixels[destination..destination + mask.width as usize]
                .copy_from_slice(&mask.coverage[source..source + mask.width as usize]);
            if !mask.color.is_empty() {
                let color_destination = (y as usize + row) * ATLAS_SIZE as usize * 4 + x as usize * 4;
                self.color_pixels[color_destination..color_destination + mask.width as usize * 4]
                    .copy_from_slice(&mask.color[source * 4..(source + mask.width as usize) * 4]);
            }
        }
        let size = ATLAS_SIZE as f32;
        let entry = MaskEntry {
            uv: [
                (x as f32 + 0.5) / size,
                (y as f32 + 0.5) / size,
                (x + mask.width) as f32 / size - 0.5 / size,
                (y + mask.height) as f32 / size - 0.5 / size,
            ],
            width: mask.width,
            height: mask.height,
            bearing_x: mask.bearing_x,
            bearing_y: mask.bearing_y,
            color: !mask.color.is_empty(),
            subpixel: mask.subpixel,
        };
        self.entries.insert(key, entry);
        self.revision = self.revision.wrapping_add(1).max(1);
        Some(entry)
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width == 0 || height == 0 || width > ATLAS_SIZE || height > ATLAS_SIZE {
            return None;
        }
        // Best-fit among existing shelves, so glyph rows keep taking the
        // tails left by large shadow and SVG masks instead of stranding
        // them. A new shelf starts only when no earlier row has room.
        let mut best: Option<(usize, u32)> = None;
        for (index, shelf) in self.shelves.iter().enumerate() {
            if shelf.height < height || ATLAS_SIZE.saturating_sub(shelf.x) < width {
                continue;
            }
            let waste = shelf.height - height;
            if best.map_or(true, |(_, current)| waste < current) {
                best = Some((index, waste));
            }
        }
        if let Some((index, _)) = best {
            let shelf = &mut self.shelves[index];
            let position = (shelf.x, shelf.y);
            shelf.x += width + 1;
            return Some(position);
        }
        if self.next_y.saturating_add(height) > ATLAS_SIZE {
            return None;
        }
        let position = (0, self.next_y);
        self.shelves.push(Shelf {
            y: self.next_y,
            height,
            x: width + 1,
        });
        self.next_y = self.next_y.saturating_add(height + 1);
        Some(position)
    }

    fn reset(&mut self) {
        ATLAS_RESETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pixels.fill(0);
        self.color_pixels.fill(0);
        self.shelves.clear();
        self.next_y = 0;
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1).max(1);
    }
}

/// CPU-owned RGBA gradient LUT.
#[derive(Debug)]
pub struct GradientTable {
    pixels: Vec<u8>,
    revision: u64,
    rows: u32,
    next_row: u32,
    keys: HashMap<Vec<u32>, u32>,
}

impl GradientTable {
    fn new() -> Self {
        Self {
            pixels: vec![0; (LUT_WIDTH * LUT_ROWS * 4) as usize],
            revision: 1,
            rows: 0,
            next_row: 0,
            keys: HashMap::new(),
        }
    }

    /// Returns the RGBA LUT.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the number of rows that contain data.
    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Returns a revision that changes whenever a row is added.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn row(&mut self, stops: &[GradientStop]) -> u32 {
        let key: Vec<u32> = stops
            .iter()
            .flat_map(|stop| {
                [
                    stop.offset.to_bits(),
                    u32::from(stop.color.r),
                    u32::from(stop.color.g),
                    u32::from(stop.color.b),
                    u32::from(stop.color.a),
                ]
            })
            .collect();
        if let Some(row) = self.keys.get(&key) {
            return *row;
        }
        if self.next_row >= LUT_ROWS {
            self.pixels.fill(0);
            self.rows = 0;
            self.next_row = 0;
            self.keys.clear();
            self.revision = self.revision.wrapping_add(1).max(1);
        }
        let row = self.next_row;
        self.next_row += 1;
        self.rows = self.rows.max(self.next_row);
        for index in 0..LUT_WIDTH {
            let t = index as f32 / (LUT_WIDTH - 1) as f32;
            let color = sample_stops(stops, t);
            let base = ((row * LUT_WIDTH + index) * 4) as usize;
            self.pixels[base..base + 4].copy_from_slice(&[color.r, color.g, color.b, color.a]);
        }
        self.keys.insert(key, row);
        self.revision = self.revision.wrapping_add(1).max(1);
        row
    }
}

/// Builds backend-neutral frames while retaining the glyph, gradient, and
/// image caches between frames.
#[derive(Debug)]
pub struct Builder {
    atlas: MaskAtlas,
    gradients: GradientTable,
    instances: Vec<f32>,
    batches: Vec<Batch>,
    active_scissor: Option<Scissor>,
    active_image: Option<(String, u64, bool)>,
    text_engine: Option<Box<dyn TextEngine>>,
    engine_generation: u64,
    shape_cache: HashMap<ShapeCacheKey, crate::text::engine::ShapedParagraph>,
    bands_enabled: bool,
    cull_enabled: bool,
    opaque_cores: usize,
    bands: usize,
    frame_size: RenderSize,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self {
            atlas: MaskAtlas::new(),
            gradients: GradientTable::new(),
            instances: Vec::new(),
            batches: Vec::new(),
            active_scissor: None,
            active_image: None,
            text_engine: None,
            engine_generation: 0,
            shape_cache: HashMap::new(),
            bands_enabled: true,
            cull_enabled: true,
            opaque_cores: 0,
            bands: 0,
            frame_size: RenderSize::default(),
        }
    }

    /// Enables or disables row bands for large shadow masks.
    pub fn set_bands_enabled(&mut self, enabled: bool) {
        self.bands_enabled = enabled;
    }

    /// Enables or disables conservative occlusion culling.
    pub fn set_cull_enabled(&mut self, enabled: bool) {
        self.cull_enabled = enabled;
    }

    /// Creates a builder whose text is shaped and rasterized by `engine`.
    pub fn with_engine(engine: Box<dyn TextEngine>) -> Self {
        let mut builder = Self::new();
        builder.text_engine = Some(engine);
        builder
    }

    /// Replaces the text engine and drops caches built against the old one.
    pub fn set_engine(&mut self, engine: Box<dyn TextEngine>) {
        self.text_engine = Some(engine);
        self.engine_generation = 0;
        self.atlas.reset();
        self.shape_cache.clear();
    }

    /// Returns the text engine's current generation, if any.
    pub fn engine_generation(&self) -> Option<u64> {
        self.text_engine.as_ref().map(|engine| engine.generation())
    }

    /// Returns the mask atlas for upload.
    pub fn atlas(&self) -> &MaskAtlas {
        &self.atlas
    }

    /// Returns the gradient LUT for upload.
    pub fn gradients(&self) -> &GradientTable {
        &self.gradients
    }

    /// Builds the instances and batches for `damage`.
    pub fn build(
        &mut self,
        display: &DisplayList,
        size: RenderSize,
        damage: &Damage,
        background: Color,
    ) -> Result<Frame, RenderError> {
        let mut stats = crate::render::analyze_display_list(display).unwrap_or_default();
        if let Some(engine) = self.text_engine.as_mut() {
            let generation = engine.generation();
            if generation != self.engine_generation {
                self.engine_generation = generation;
                self.atlas.reset();
                self.shape_cache.clear();
            }
            engine.reset_scratch();
        }
        self.instances.clear();
        self.batches.clear();
        self.opaque_cores = 0;
        self.bands = 0;
        self.active_scissor = None;
        self.active_image = None;
        if size.is_empty() {
            return Ok(Frame::default());
        }
        self.frame_size = size;
        if damage.is_empty() {
            stats.draw_calls = 0;
            stats.drawn_vertices = 0;
            return Ok(Frame {
                stats,
                ..Frame::default()
            });
        }

        let culled = self.plan_cull(display, size);
        let full = damage.is_full();
        if full {
            self.emit(display, size, None, background, &culled);
        } else {
            for rect in damage.rects() {
                self.emit(display, size, Some(*rect), background, &culled);
            }
        }
        self.merge_batches();
        stats.culled_operations = culled.iter().filter(|culled| **culled).count();
        stats.opaque_cores = self.opaque_cores;
        stats.bands = self.bands;
        stats.gpu_instances = self.instances.len() / INSTANCE_FLOATS;
        stats.gpu_batches = self.batches.len();
        stats.opaque_batches = self.batches.iter().filter(|batch| batch.opaque).count();
        for batch in &self.batches {
            stats.class_batches[batch.class as usize] += 1;
        }
        stats.draw_calls = self.batches.len();
        stats.drawn_vertices = self.instances.len() / INSTANCE_FLOATS;
        Ok(Frame {
            instances: std::mem::take(&mut self.instances),
            batches: std::mem::take(&mut self.batches),
            stats,
        })
    }

    fn plan_cull(&self, display: &DisplayList, size: RenderSize) -> Vec<bool> {
        let mut culled = vec![false; display.commands.len()];
        if !self.cull_enabled || display.commands.len() < 2 {
            return culled;
        }
        let mut transform = TransformMatrix::IDENTITY;
        let mut transform_stack = Vec::new();
        let mut clip: Option<Rect> = None;
        let mut clip_stack = Vec::new();
        let mut plans: Vec<CullPlan> = Vec::with_capacity(display.commands.len());
        let mut have_occluder = false;

        for command in &display.commands {
            match command {
                DrawCommand::TransformPush { transform: local, .. } => {
                    transform_stack.push(transform);
                    transform = transform.then(TransformMatrix::from_transform(*local));
                    plans.push(CullPlan { visible: None, occluder: None, barrier: false });
                }
                DrawCommand::TransformPop => {
                    if let Some(previous) = transform_stack.pop() {
                        transform = previous;
                    }
                    plans.push(CullPlan { visible: None, occluder: None, barrier: false });
                }
                DrawCommand::ScissorPush { rect } => {
                    clip_stack.push(clip);
                    let transformed = transform.transform_rect(*rect);
                    clip = Some(match clip {
                        Some(current) => intersect_rects(current, transformed),
                        None => transformed,
                    });
                    plans.push(CullPlan { visible: None, occluder: None, barrier: false });
                }
                DrawCommand::ScissorPop => {
                    if let Some(previous) = clip_stack.pop() {
                        clip = previous;
                    }
                    plans.push(CullPlan { visible: None, occluder: None, barrier: false });
                }
                DrawCommand::BackdropBlur { .. } => {
                    plans.push(CullPlan { visible: None, occluder: None, barrier: true });
                }
                _ => {
                    // A shadow may draw outside its caster: its support is
                    // the caster grown by 2*blur+1, as mygo's shadowSupport.
                    let bounds = if let DrawCommand::Shadow {
                        x, y, width, height, blur, ..
                    } = command
                    {
                        let grow = 2.0 * blur.max(0.0) + 1.0;
                        transform.transform_rect(Rect::new(
                            *x - grow,
                            *y - grow,
                            *width + 2.0 * grow,
                            *height + 2.0 * grow,
                        ))
                    } else if let Some(bounds) = crate::render::command_device_bounds(command, transform)
                    {
                        bounds
                    } else {
                        plans.push(CullPlan { visible: None, occluder: None, barrier: false });
                        continue;
                    };
                    let margin = cull_margin(transform);
                    let visible = visible_of(bounds, clip, margin, size);
                    let occluder = occluder_of(command, transform, clip, size);
                    have_occluder |= occluder.is_some();
                    plans.push(CullPlan { visible, occluder, barrier: false });
                }
            }
        }
        if !have_occluder {
            return culled;
        }

        const MAX_OCCLUDERS: usize = 8;
        let mut occluders: Vec<Scissor> = Vec::new();
        for index in (0..display.commands.len()).rev() {
            let plan = &plans[index];
            if plan.barrier {
                occluders.clear();
                continue;
            }
            if let Some(visible) = plan.visible {
                if occluders.iter().any(|occluder| occluder.contains(visible)) {
                    culled[index] = true;
                }
            }
            if let Some(occluder) = plan.occluder {
                if occluders.len() < MAX_OCCLUDERS {
                    occluders.push(occluder);
                } else if let Some((smallest, area)) = occluders
                    .iter()
                    .enumerate()
                    .map(|(index, scissor)| (index, scissor.area()))
                    .min_by_key(|(_, area)| *area)
                {
                    if occluder.area() > area {
                        occluders[smallest] = occluder;
                    }
                }
            }
        }
        culled
    }

    fn emit(
        &mut self,
        display: &DisplayList,
        size: RenderSize,
        damage: Option<Rect>,
        background: Color,
        culled: &[bool],
    ) {
        let frame = Rect::new(0.0, 0.0, size.width as f32, size.height as f32);
        if let Some(rect) = damage {
            if let Some(scissor) = pixel_scissor(rect, size) {
                self.begin_batch(scissor, None);
                let aligned = Rect::new(
                    scissor.x as f32,
                    scissor.y as f32,
                    scissor.width as f32,
                    scissor.height as f32,
                );
                self.push_box(
                    TransformMatrix::IDENTITY,
                    aligned,
                    Radius::all(0.0),
                    background,
                );
            }
        }
        let mut transform = TransformMatrix::IDENTITY;
        let mut transforms = Vec::new();
        let mut clip: Option<Rect> = None;
        let mut clips = Vec::new();

        for (index, command) in display.commands.iter().enumerate() {
            if culled.get(index).copied().unwrap_or(false) {
                continue;
            }
            match command {
                DrawCommand::TransformPush {
                    transform: local, ..
                } => {
                    transforms.push(transform);
                    transform = transform.then(TransformMatrix::from_transform(*local));
                }
                DrawCommand::TransformPop => {
                    if let Some(previous) = transforms.pop() {
                        transform = previous;
                    }
                }
                DrawCommand::ScissorPush { rect } => {
                    clips.push(clip);
                    let transformed = transform.transform_rect(*rect);
                    clip = Some(match clip {
                        Some(current) => intersect_rects(current, transformed),
                        None => transformed,
                    });
                }
                DrawCommand::ScissorPop => {
                    if let Some(previous) = clips.pop() {
                        clip = previous;
                    }
                }
                DrawCommand::Image {
                    x,
                    y,
                    width,
                    height,
                    source,
                    source_rect,
                    radius,
                    grayscale,
                } => {
                    if !source.is_resolved() {
                        continue;
                    }
                    let Some(bounds) = crate::render::command_device_bounds(command, transform)
                    else {
                        continue;
                    };
                    let limiter = damage.unwrap_or(frame);
                    if bounds.intersection(limiter).is_none() {
                        continue;
                    }
                    let scissor_rect = match clip {
                        Some(clip) => match limiter.intersection(clip) {
                            Some(rect) => rect,
                            None => continue,
                        },
                        None => limiter,
                    };
                    let Some(scissor) = pixel_scissor(scissor_rect, size) else {
                        continue;
                    };
                    self.begin_batch_image(scissor, source.clone(), *grayscale);
                    self.push_image(
                        transform,
                        Rect::new(*x, *y, *width, *height),
                        *source_rect,
                        *radius,
                        *grayscale,
                        source,
                    );
                }
                _ => {
                    let Some(bounds) = crate::render::command_device_bounds(command, transform)
                    else {
                        continue;
                    };
                    let limiter = damage.unwrap_or(frame);
                    if bounds.intersection(limiter).is_none() {
                        continue;
                    }
                    let scissor_rect = match clip {
                        Some(clip) => match limiter.intersection(clip) {
                            Some(rect) => rect,
                            None => continue,
                        },
                        None => limiter,
                    };
                    let Some(scissor) = pixel_scissor(scissor_rect, size) else {
                        continue;
                    };
                    self.begin_batch(scissor, None);
                    self.emit_command(command, transform);
                }
            }
        }
    }

    fn begin_batch(&mut self, scissor: Scissor, image: Option<ImageHandle>) {
        let key = image.as_ref().map(|image| {
            (
                image.as_str().to_owned(),
                image.version(),
                self.batches.last().is_some_and(|batch| batch.grayscale),
            )
        });
        if self.active_scissor == Some(scissor) && self.active_image == key {
            if let Some(batch) = self.batches.last_mut() {
                if batch.image.as_ref().map(|image| image.as_str())
                    == image.as_ref().map(|image| image.as_str())
                {
                    return;
                }
            }
        }
        self.active_scissor = Some(scissor);
        self.active_image = key;
        self.batches.push(Batch {
            scissor,
            first: (self.instances.len() / INSTANCE_FLOATS) as u32,
            count: 0,
            image,
            grayscale: false,
            class: BatchClass::General,
            hole: false,
            opaque: false,
            backdrop: None,
            dual_source: false,
        });
    }

    fn begin_batch_image(&mut self, scissor: Scissor, image: ImageHandle, grayscale: bool) {
        let key = (image.as_str().to_owned(), image.version(), grayscale);
        let same = self.active_scissor == Some(scissor)
            && self.active_image.as_ref() == Some(&key)
            && self.batches.last().is_some_and(|batch| {
                batch.image.as_ref() == Some(&image) && batch.grayscale == grayscale
            });
        if same {
            return;
        }
        self.active_scissor = Some(scissor);
        self.active_image = Some(key);
        self.batches.push(Batch {
            scissor,
            first: (self.instances.len() / INSTANCE_FLOATS) as u32,
            count: 0,
            image: Some(image),
            grayscale,
            class: BatchClass::General,
            hole: false,
            opaque: false,
            backdrop: None,
            dual_source: false,
        });
    }

    fn merge_batches(&mut self) {
        let mut batches = std::mem::take(&mut self.batches);
        batches.retain(|batch| batch.count > 0);
        let mut merged: Vec<Batch> = Vec::with_capacity(batches.len());
        for batch in batches {
            if let Some(last) = merged.last_mut() {
                if last.scissor == batch.scissor
                    && last.image.as_ref().map(|image| (image.as_str(), image.version()))
                        == batch.image.as_ref().map(|image| (image.as_str(), image.version()))
                    && last.grayscale == batch.grayscale
                    && last.class == batch.class
                    && last.hole == batch.hole
                    && last.opaque == batch.opaque
                    && last.backdrop == batch.backdrop
                    && last.dual_source == batch.dual_source
                    && last.first + last.count == batch.first
                {
                    last.count += batch.count;
                    continue;
                }
            }
            merged.push(batch);
        }
        self.batches = merged;
    }

    fn instance_desc(
        &self,
        transform: TransformMatrix,
        rect: Rect,
        radii: [f32; 4],
        color: Color,
        params: [f32; 4],
        class: BatchClass,
    ) -> InstanceDesc {
        let batch = self.batches.last();
        InstanceDesc {
            transform,
            rect: [rect.x, rect.y, rect.width, rect.height],
            radii,
            color,
            params,
            class,
            image: batch.and_then(|batch| batch.image.clone()),
            grayscale: batch.is_some_and(|batch| batch.grayscale),
            ..InstanceDesc::default()
        }
    }

    fn push_instance(&mut self, desc: InstanceDesc) {
        let batch_matches = self.batches.last().is_some_and(|batch| {
            batch.image.as_ref().map(|image| (image.as_str(), image.version()))
                == desc.image.as_ref().map(|image| (image.as_str(), image.version()))
                && batch.grayscale == desc.grayscale
                && batch.class == desc.class
                && batch.hole == desc.hole
                && batch.opaque == desc.opaque
                && batch.dual_source == desc.dual
                && batch.backdrop == desc.backdrop
        });
        if !batch_matches {
            let scissor = self.batches.last().map_or(
                Scissor {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                |batch| batch.scissor,
            );
            if let Some(batch) = self.batches.last_mut() {
                if batch.count == 0 {
                    batch.scissor = scissor;
                    batch.image = desc.image.clone();
                    batch.grayscale = desc.grayscale;
                    batch.class = desc.class;
                    batch.hole = desc.hole;
                    batch.opaque = desc.opaque;
                    batch.backdrop = desc.backdrop;
                    batch.dual_source = desc.dual;
                } else {
                    self.batches.push(Batch {
                        scissor,
                        first: (self.instances.len() / INSTANCE_FLOATS) as u32,
                        count: 0,
                        image: desc.image.clone(),
                        grayscale: desc.grayscale,
                        class: desc.class,
                        hole: desc.hole,
                        opaque: desc.opaque,
                        backdrop: desc.backdrop,
                        dual_source: desc.dual,
                    });
                }
            }
        }
        let color = [
            f32::from(desc.color.r) / 255.0,
            f32::from(desc.color.g) / 255.0,
            f32::from(desc.color.b) / 255.0,
            f32::from(desc.color.a) / 255.0,
        ];
        let matrix = desc.transform.to_array();
        let transformed = if desc.transform.is_identity() { 0.0 } else { 1.0 };
        let (clip, clip_radii) = self.batches.last().map_or(
            ([0.0; 4], [0.0; 4]),
            |batch| {
                (
                    [
                        batch.scissor.x as f32,
                        batch.scissor.y as f32,
                        batch.scissor.width as f32,
                        batch.scissor.height as f32,
                    ],
                    [0.0; 4],
                )
            },
        );
        self.instances.extend_from_slice(&[
            desc.rect[0], desc.rect[1], desc.rect[2], desc.rect[3],
            desc.radii[0], desc.radii[1], desc.radii[2], desc.radii[3],
            desc.inner[0], desc.inner[1], desc.inner[2], desc.inner[3],
            color[0], color[1], color[2], color[3],
            desc.color2[0], desc.color2[1], desc.color2[2], desc.color2[3],
            desc.border[0], desc.border[1], desc.border[2], desc.border[3],
            desc.grad[0], desc.grad[1], desc.grad[2], desc.grad[3],
            desc.uv[0], desc.uv[1], desc.uv[2], desc.uv[3],
            clip[0], clip[1], clip[2], clip[3],
            clip_radii[0], clip_radii[1], clip_radii[2], clip_radii[3],
            desc.params[0], desc.params[1], desc.params[2], desc.params[3],
            matrix[0], matrix[1], matrix[4], transformed,
            matrix[2], matrix[3], matrix[5], 3.0,
            0.0, 0.0, 0.0, 0.0,
        ]);
        if let Some(batch) = self.batches.last_mut() {
            batch.count += 1;
        }
        if desc.opaque {
            self.opaque_cores += 1;
        }
    }

    fn push_box(&mut self, transform: TransformMatrix, rect: Rect, radius: Radius, color: Color) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        // The browser renderer this replaces put axis-aligned box edges on
        // whole device pixels. Without it a 1px ring at y=76.5 is blended
        // across two rows, so its top and corners wash out to half alpha.
        let rect = snap_axis_aligned_rect(transform, rect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let maximum = rect.width.min(rect.height) / 2.0;
        let radii = [
            radius.top_left.clamp(0.0, maximum),
            radius.top_right.clamp(0.0, maximum),
            radius.bottom_right.clamp(0.0, maximum),
            radius.bottom_left.clamp(0.0, maximum),
        ];
        let class = if transform.is_identity() && color.a == 255 && radii == [0.0; 4] {
            BatchClass::Plain
        } else {
            BatchClass::Fill
        };
        let mut desc = self.instance_desc(transform, rect, radii, color, [0.0; 4], class);
        desc.opaque = class == BatchClass::Plain;
        self.push_instance(desc);
    }

    fn push_hole(&mut self, transform: TransformMatrix, rect: Rect, radius: Radius) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let maximum = rect.width.min(rect.height) / 2.0;
        let radii = [
            radius.top_left.clamp(0.0, maximum),
            radius.top_right.clamp(0.0, maximum),
            radius.bottom_right.clamp(0.0, maximum),
            radius.bottom_left.clamp(0.0, maximum),
        ];
        let mut desc = self.instance_desc(
            transform,
            rect,
            radii,
            Color::WHITE,
            [0.0, 0.0, 0.0, 1.0],
            BatchClass::General,
        );
        desc.hole = true;
        self.push_instance(desc);
    }

    fn push_backdrop_blur(
        &mut self,
        transform: TransformMatrix,
        rect: Rect,
        radius: Radius,
        blur: f32,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let device = transform.transform_rect(rect);
        let blur = (blur.max(0.0) * transform.scale_factor()).max(0.0);
        let mut down = 1_u32;
        while down < 8 && blur / (2.0 * down as f32) >= 2.0 {
            down *= 2;
        }
        let sigma = if blur == 0.0 {
            0.0
        } else {
            (blur * blur - (down * down) as f32 / 12.0).max(0.0).sqrt() / down as f32
        };
        let blur_radius = (3.0 * sigma).ceil() as u32;
        let reach = (blur_radius * down + down) as f32;
        let frame = Rect::new(
            0.0,
            0.0,
            self.frame_size.width as f32,
            self.frame_size.height as f32,
        );
        let area = intersect_rects(
            Rect::new(
                device.x - reach,
                device.y - reach,
                device.width + 2.0 * reach,
                device.height + 2.0 * reach,
            ),
            frame,
        );
        if area.width <= 0.0 || area.height <= 0.0 {
            return;
        }
        let x = area.x.floor() as u32;
        let y = area.y.floor() as u32;
        let right = (area.x + area.width).ceil().min(frame.width) as u32;
        let bottom = (area.y + area.height).ceil().min(frame.height) as u32;
        let width = right.saturating_sub(x);
        let height = bottom.saturating_sub(y);
        if width == 0 || height == 0 {
            return;
        }
        let down_width = width.div_ceil(down);
        let down_height = height.div_ceil(down);
        let plan = BackdropPlan {
            x,
            y,
            width,
            height,
            blur: blur.round() as u32,
            down,
            sigma,
            radius: blur_radius,
        };
        let maximum = rect.width.min(rect.height) / 2.0;
        let radii = [
            radius.top_left.clamp(0.0, maximum),
            radius.top_right.clamp(0.0, maximum),
            radius.bottom_right.clamp(0.0, maximum),
            radius.bottom_left.clamp(0.0, maximum),
        ];
        let mut desc = self.instance_desc(
            transform,
            rect,
            radii,
            Color::WHITE,
            [6.0, 0.0, 0.0, 1.0],
            BatchClass::General,
        );
        desc.uv = [
            x as f32,
            y as f32,
            down_width as f32,
            down_height as f32,
        ];
        desc.params[2] = down as f32;
        desc.backdrop = Some(plan);
        self.push_instance(desc);
    }

    fn emit_command(&mut self, command: &DrawCommand, transform: TransformMatrix) {
        match command {
            DrawCommand::Rect {
                x,
                y,
                width,
                height,
                color,
            } => self.push_box(
                transform,
                Rect::new(*x, *y, *width, *height),
                Radius::all(0.0),
                *color,
            ),
            DrawCommand::RoundedRect {
                x,
                y,
                width,
                height,
                radius,
                color,
            } => self.push_box(
                transform,
                Rect::new(*x, *y, *width, *height),
                *radius,
                *color,
            ),
            DrawCommand::Circle {
                x,
                y,
                radius,
                color,
            } => self.push_box(
                transform,
                Rect::new(*x - *radius, *y - *radius, *radius * 2.0, *radius * 2.0),
                Radius::all(*radius),
                *color,
            ),
            DrawCommand::Line {
                x1,
                y1,
                x2,
                y2,
                width,
                color,
            } => {
                self.push_line(
                    transform,
                    Point::new(*x1, *y1),
                    Point::new(*x2, *y2),
                    width / 2.0,
                    *color,
                );
            }
            DrawCommand::LinearGradient {
                x,
                y,
                width,
                height,
                radius,
                start,
                end,
                stops,
            } => {
                if stops.is_empty() {
                    return;
                }
                let mut ordered = stops.clone();
                ordered.sort_by(|left, right| left.offset.total_cmp(&right.offset));
                let row = self.gradients.row(&ordered);
                self.push_gradient(
                    transform,
                    Rect::new(*x, *y, *width, *height),
                    *radius,
                    *start,
                    *end,
                    row,
                );
            }
            DrawCommand::Text {
                x,
                y,
                text,
                font_size,
                weight,
                italic,
                mono,
                family,
                color,
                max_width,
                alignment,
            } => self.push_text(
                transform, *x, *y, text, *font_size, *weight, *italic, *mono, family.as_deref(),
                *color, *max_width, *alignment,
            ),
            DrawCommand::SvgPath {
                x,
                y,
                width,
                height,
                path,
                fill,
                stroke,
                stroke_width,
            } => {
                if let Some(fill) = fill {
                    self.push_svg(
                        transform,
                        Rect::new(*x, *y, *width, *height),
                        path,
                        None,
                        *fill,
                    );
                }
                if let Some(stroke) = stroke {
                    self.push_svg(
                        transform,
                        Rect::new(*x, *y, *width, *height),
                        path,
                        Some(*stroke_width),
                        *stroke,
                    );
                }
            }
            DrawCommand::Shadow {
                x,
                y,
                width,
                height,
                radius,
                offset_x,
                offset_y,
                blur,
                color,
            } => self.push_shadow(
                transform,
                Rect::new(*x, *y, *width, *height),
                *radius,
                Point::new(*offset_x, *offset_y),
                *blur,
                *color,
            ),
            DrawCommand::Hole {
                x,
                y,
                width,
                height,
                radius,
            } => self.push_hole(
                transform,
                Rect::new(*x, *y, *width, *height),
                *radius,
            ),
            DrawCommand::BackdropBlur {
                x,
                y,
                width,
                height,
                radius,
                blur,
            } => self.push_backdrop_blur(
                transform,
                Rect::new(*x, *y, *width, *height),
                *radius,
                *blur,
            ),
            DrawCommand::Image { .. }
            | DrawCommand::ScissorPush { .. }
            | DrawCommand::ScissorPop
            | DrawCommand::TransformPush { .. }
            | DrawCommand::TransformPop => {}
        }
    }

    fn push_image(
        &mut self,
        transform: TransformMatrix,
        rect: Rect,
        source_rect: crate::paint::ImageSourceRect,
        radius: Radius,
        grayscale: bool,
        _source: &ImageHandle,
    ) {
        if rect.width <= 0.0
            || rect.height <= 0.0
            || source_rect.width <= 0.0
            || source_rect.height <= 0.0
        {
            return;
        }
        let maximum = rect.width.min(rect.height) / 2.0;
        let radii = [
            radius.top_left.clamp(0.0, maximum),
            radius.top_right.clamp(0.0, maximum),
            radius.bottom_right.clamp(0.0, maximum),
            radius.bottom_left.clamp(0.0, maximum),
        ];
        let param = if grayscale { 1.0 } else { 0.0 };
        let mut desc = self.instance_desc(
            transform,
            rect,
            radii,
            Color::WHITE,
            [4.0, param, 0.0, 1.0],
            BatchClass::Image,
        );
        desc.uv = [
            source_rect.x,
            source_rect.y,
            source_rect.x + source_rect.width,
            source_rect.y + source_rect.height,
        ];
        self.push_instance(desc);
    }

    fn push_line(
        &mut self,
        transform: TransformMatrix,
        start: Point,
        end: Point,
        half_width: f32,
        color: Color,
    ) {
        if half_width <= 0.0 {
            return;
        }
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let length = (dx * dx + dy * dy).sqrt();
        if length <= f32::EPSILON {
            return;
        }
        let mut desc = self.instance_desc(
            transform,
            Rect::new(0.0, 0.0, 0.0, 0.0),
            [0.0; 4],
            color,
            [7.0, half_width, 0.0, 1.0],
            BatchClass::General,
        );
        desc.grad = [start.x, start.y, end.x, end.y];
        self.push_instance(desc);
    }

    fn push_gradient(
        &mut self,
        transform: TransformMatrix,
        rect: Rect,
        radius: Radius,
        start: Point,
        end: Point,
        row: u32,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let maximum = rect.width.min(rect.height) / 2.0;
        let radii = [
            radius.top_left.clamp(0.0, maximum),
            radius.top_right.clamp(0.0, maximum),
            radius.bottom_right.clamp(0.0, maximum),
            radius.bottom_left.clamp(0.0, maximum),
        ];
        let start_px = [
            rect.x + start.x * rect.width,
            rect.y + start.y * rect.height,
        ];
        let end_px = [rect.x + end.x * rect.width, rect.y + end.y * rect.height];
        let mut desc = self.instance_desc(
            transform,
            rect,
            radii,
            Color::WHITE,
            [0.0, 0.0, 2.0, 1.0],
            BatchClass::Fill,
        );
        desc.grad = [start_px[0], start_px[1], end_px[0], end_px[1]];
        desc.color2 = [row as f32, 0.0, 0.0, 0.0];
        self.push_instance(desc);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_text(
        &mut self,
        transform: TransformMatrix,
        x: f32,
        y: f32,
        text: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
        mono: bool,
        family: Option<&str>,
        color: Color,
        max_width: Option<f32>,
        alignment: TextAlignment,
    ) {
        if self.text_engine.is_some() {
            self.push_text_engine(
                transform, x, y, text, font_size, weight, italic, mono, family, color, max_width,
                alignment,
            );
            return;
        }
        let Some(layout) = layout_text_shaped(text, font_size, max_width, alignment, mono) else {
            return;
        };
        let scale = transform.scale_factor().max(0.01);
        for (line_index, line) in layout.lines.iter().enumerate() {
            let baseline = y + layout.baseline(line_index);
            let mut pen = x + line.x_offset;
            for run in &line.runs {
                for glyph in &run.glyphs {
                    let size_quarters = ((layout.font_size * scale * 4.0).round() as u32).max(4);
                    let key = MaskKey::Glyph {
                        engine: 0,
                        generation: 0,
                        font_id: run.font.id(),
                        glyph_id: u32::from(glyph.glyph_id),
                        size_quarters,
                        weight,
                        shade: 0,
                        dx_bits: 0.0_f32.to_bits(),
                        subpixel: false,
                    };
                    let entry = match self.atlas.get(&key) {
                        Some(entry) => Some(entry),
                        None => glyph_mask(
                            &run.font,
                            glyph.glyph_id,
                            size_quarters as f32 / 4.0,
                            weight,
                        )
                        .and_then(|mask| self.atlas.entry(key, mask)),
                    };
                    let Some(entry) = entry else {
                        pen += glyph.advance;
                        continue;
                    };
                    let local_x = pen + glyph.offset_x + entry.bearing_x as f32 / scale;
                    let local_y = baseline - glyph.offset_y + entry.bearing_y as f32 / scale;
                    if entry.width > 0 && entry.height > 0 {
                        let width = entry.width as f32 / scale;
                        let height = entry.height as f32 / scale;
                        let mut desc = self.instance_desc(
                            transform,
                            Rect::new(local_x, local_y, width, height),
                            [0.0; 4],
                            color,
                            [2.0, 0.0, 0.0, 1.0],
                            BatchClass::Glyph,
                        );
                        desc.uv = entry.uv;
                        self.push_instance(desc);
                    }
                    pen += glyph.advance;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_text_engine(
        &mut self,
        transform: TransformMatrix,
        x: f32,
        y: f32,
        text: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
        mono: bool,
        family: Option<&str>,
        color: Color,
        max_width: Option<f32>,
        alignment: TextAlignment,
    ) {
        let Some(mut engine) = self.text_engine.take() else {
            return;
        };
        self.push_text_engine_body(
            &mut *engine,
            transform,
            x,
            y,
            text,
            font_size,
            weight,
            italic,
            mono,
            family,
            color,
            max_width,
            alignment,
        );
        self.text_engine = Some(engine);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_text_engine_body(
        &mut self,
        engine: &mut dyn TextEngine,
        transform: TransformMatrix,
        x: f32,
        y: f32,
        text: &str,
        font_size: f32,
        weight: u16,
        italic: bool,
        mono: bool,
        family: Option<&str>,
        color: Color,
        max_width: Option<f32>,
        alignment: TextAlignment,
    ) {
        let style = TextStyle::from_text_command(family, font_size, weight, italic, mono);
        let key = ShapeCacheKey {
            engine: EngineId(engine.id().0),
            generation: engine.generation(),
            text: text.to_owned(),
            style: crate::text::engine::style_hash(&style),
            spans: Vec::new(),
            width: max_width.map(f32::to_bits),
            direction: BaseDirection::Auto,
            whole_words: false,
            tab_stop: 0,
        };
        let paragraph = if let Some(paragraph) = self.shape_cache.get(&key) {
            paragraph.clone()
        } else {
            let Some(paragraph) = engine.shape(ShapeRequest {
                text,
                style: &style,
                spans: &[],
                width: max_width,
                base_direction: BaseDirection::Auto,
                whole_words: false,
                tab_stop: 0.0,
            }) else {
                return;
            };
            if self.shape_cache.len() < 2048 {
                self.shape_cache.insert(key, paragraph.clone());
            }
            paragraph
        };
        let scale = transform.scale_factor().max(0.01);
        let size_quarters = ((font_size.max(1.0) * scale * 4.0).round() as u32).max(4);
        let shade = text_shade(color);
        let subpixel = engine.subpixel();
        let inverse = transform.inverse();
        let to_local = |point: Point| inverse.map_or(point, |inverse| inverse.apply(point));
        for (line_index, line) in paragraph.lines.iter().enumerate() {
            let baseline = y + paragraph.baseline(line_index);
            let alignment_offset = match alignment {
                TextAlignment::Start => 0.0,
                TextAlignment::Center => {
                    (max_width.unwrap_or(paragraph.width) - line.width).max(0.0) / 2.0
                }
                TextAlignment::End => {
                    (max_width.unwrap_or(paragraph.width) - line.width).max(0.0)
                }
            };
            for run in &line.runs {
                let mut glyphs = Vec::with_capacity(run.glyphs.len());
                for glyph in &run.glyphs {
                    let cluster = glyph
                        .cluster
                        .as_ref()
                        .and_then(|range| text.get(range.clone()))
                        .unwrap_or("");
                    if cluster.trim().is_empty() || glyph.glyph_id == 0 {
                        continue;
                    }
                    let pen = Point::new(
                        x + line.x_offset + alignment_offset + glyph.x,
                        baseline + glyph.y,
                    );
                    let device = transform.apply(pen);
                    let (origin_x, dx) = engine
                        .positions(glyph.font, scale, subpixel)
                        .place(device.x);
                    let origin_y = engine.baseline(device.y);
                    glyphs.push((glyph, cluster, origin_x, origin_y, dx));
                }
                let Some(first_x) = glyphs.first().map(|glyph| glyph.2) else {
                    continue;
                };
                let first_y = glyphs[0].3;
                if engine.joins_glyphs() && !subpixel {
                    let glyph_key = glyphs
                        .iter()
                        .map(|(glyph, _, origin_x, origin_y, dx)| {
                            (
                                glyph.glyph_id,
                                (origin_x - first_x) as i32,
                                (origin_y - first_y) as i32,
                                dx.to_bits(),
                            )
                        })
                        .collect::<Vec<_>>();
                    let key = MaskKey::GlyphRun {
                        engine: engine.id().0,
                        generation: engine.generation(),
                        font_id: run.font.0,
                        size_quarters,
                        weight,
                        shade: shade as u8,
                        glyphs: glyph_key.clone(),
                    };
                    let entry = match self.atlas.get(&key) {
                        Some(entry) => Some(entry),
                        None => {
                            let mut masks = Vec::with_capacity(glyphs.len());
                            for (glyph, cluster, _, _, dx) in &glyphs {
                                masks.push(engine.glyph(crate::text::engine::GlyphRequest {
                                    font: glyph.font,
                                    glyph_id: glyph.glyph_id,
                                    size: size_quarters as f32 / 4.0,
                                    dx: *dx,
                                    shade,
                                    subpixel: false,
                                    text: cluster,
                                }));
                            }
                            let joined = masks
                                .iter()
                                .zip(&glyph_key)
                                .map(|(mask, (_, pen_x, pen_y, _))| JoinedGlyph {
                                    mask,
                                    x: *pen_x + mask.left,
                                    y: *pen_y + mask.top,
                                })
                                .collect::<Vec<_>>();
                            join_alpha_glyphs(&joined).and_then(|mask| {
                                if mask.is_empty() {
                                    return None;
                                }
                                let coverage = mask.pixels.clone();
                                self.atlas.entry(
                                    key,
                                    Mask {
                                        width: mask.width,
                                        height: mask.height,
                                        coverage,
                                        color: Vec::new(),
                                        subpixel: false,
                                        bearing_x: mask.left,
                                        bearing_y: mask.top,
                                    },
                                )
                            })
                        }
                    };
                    if let Some(entry) = entry {
                        if entry.width > 0 && entry.height > 0 {
                            let width = entry.width as f32 / scale;
                            let height = entry.height as f32 / scale;
                            let local = to_local(Point::new(
                                first_x + entry.bearing_x as f32,
                                first_y + entry.bearing_y as f32,
                            ));
                            let mut desc = self.instance_desc(
                                transform,
                                Rect::new(local.x, local.y, width, height),
                                [0.0; 4],
                                color,
                                [2.0, 0.0, 0.0, 1.0],
                                BatchClass::Glyph,
                            );
                            desc.uv = entry.uv;
                            self.push_instance(desc);
                        }
                        continue;
                    }
                }
                for (glyph, cluster, origin_x, origin_y, dx) in glyphs {
                    let key = MaskKey::Glyph {
                        engine: engine.id().0,
                        generation: engine.generation(),
                        font_id: glyph.font.0,
                        glyph_id: glyph.glyph_id,
                        size_quarters,
                        weight,
                        shade: shade as u8,
                        dx_bits: dx.to_bits(),
                        subpixel,
                    };
                    let entry = match self.atlas.get(&key) {
                        Some(entry) => Some(entry),
                        None => {
                            let mask = engine.glyph(crate::text::engine::GlyphRequest {
                                font: glyph.font,
                                glyph_id: glyph.glyph_id,
                                size: size_quarters as f32 / 4.0,
                                dx,
                                shade,
                                subpixel,
                                text: cluster,
                            });
                            let coverage = match mask.format {
                                GlyphMaskFormat::Alpha => mask.pixels.clone(),
                                GlyphMaskFormat::Color | GlyphMaskFormat::Subpixel => {
                                    vec![0; (mask.width * mask.height) as usize]
                                }
                            };
                            let color_pixels = if matches!(
                                mask.format,
                                GlyphMaskFormat::Color | GlyphMaskFormat::Subpixel
                            ) {
                                mask.pixels.clone()
                            } else {
                                Vec::new()
                            };
                            self.atlas.entry(
                                key,
                                Mask {
                                    width: mask.width,
                                    height: mask.height,
                                    coverage,
                                    color: color_pixels,
                                    subpixel: mask.format == GlyphMaskFormat::Subpixel,
                                    bearing_x: mask.left,
                                    bearing_y: mask.top,
                                },
                            )
                        }
                    };
                    let Some(entry) = entry else {
                        continue;
                    };
                    if entry.width > 0 && entry.height > 0 {
                        let width = entry.width as f32 / scale;
                        let height = entry.height as f32 / scale;
                        let local = to_local(Point::new(
                            origin_x + entry.bearing_x as f32,
                            origin_y + entry.bearing_y as f32,
                        ));
                        let (kind, class) = if entry.subpixel {
                            (5.0, BatchClass::Subpixel)
                        } else if entry.color {
                            (3.0, BatchClass::Image)
                        } else {
                            (2.0, BatchClass::Glyph)
                        };
                        let mut desc = self.instance_desc(
                            transform,
                            Rect::new(local.x, local.y, width, height),
                            [0.0; 4],
                            color,
                            [kind, 0.0, 0.0, 1.0],
                            class,
                        );
                        desc.uv = entry.uv;
                        desc.dual = entry.subpixel;
                        self.push_instance(desc);
                    }
                }
            }
        }
    }

    fn push_svg(
        &mut self,
        transform: TransformMatrix,
        rect: Rect,
        path: &str,
        stroke: Option<f32>,
        color: Color,
    ) {
        let outline = parse_svg_path(path);
        let mut minimum = Point::new(f32::INFINITY, f32::INFINITY);
        let mut maximum = Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for contour in &outline.contours {
            for point in &contour.points {
                if !point.x.is_finite() || !point.y.is_finite() {
                    continue;
                }
                minimum.x = minimum.x.min(point.x);
                minimum.y = minimum.y.min(point.y);
                maximum.x = maximum.x.max(point.x);
                maximum.y = maximum.y.max(point.y);
            }
        }
        if minimum.x > maximum.x || minimum.y > maximum.y {
            return;
        }
        let scale = transform.scale_factor().clamp(0.25, 4.0);
        let scale_quarters = (scale * 4.0).round().max(1.0) as u32;
        let padding = stroke.map_or(0.0, |width| width.max(0.0) / 2.0) + 1.0 / scale;
        let bounds = Rect::new(
            minimum.x - padding,
            minimum.y - padding,
            maximum.x - minimum.x + padding * 2.0,
            maximum.y - minimum.y + padding * 2.0,
        );
        let width = (bounds.width * scale).ceil().max(1.0) as u32;
        let height = (bounds.height * scale).ceil().max(1.0) as u32;
        if width > 2048 || height > 2048 {
            return;
        }
        let key = match stroke {
            Some(stroke_width) => MaskKey::SvgStroke {
                path: path.to_string(),
                width,
                height,
                scale_quarters,
                stroke_quarters: (stroke_width.max(0.0) * 4.0).round() as u32,
            },
            None => MaskKey::SvgFill {
                path: path.to_string(),
                width,
                height,
                scale_quarters,
            },
        };
        let entry = match self.atlas.get(&key) {
            Some(entry) => Some(entry),
            None => svg_mask(path, bounds, scale_quarters as f32 / 4.0, stroke)
                .and_then(|mask| self.atlas.entry(key, mask)),
        };
        let Some(entry) = entry else {
            return;
        };
        // `rect.xy` is the path's origin in the command's local space. Icons
        // use (0, 0) and carry their placement in a transform; framework
        // paths such as select chevrons keep their origin in x/y.
        let placed = Rect::new(
            rect.x + bounds.x,
            rect.y + bounds.y,
            bounds.width,
            bounds.height,
        );
        let mut desc = self.instance_desc(
            transform,
            placed,
            [0.0; 4],
            color,
            [2.0, 0.0, 0.0, 1.0],
            BatchClass::General,
        );
        desc.uv = entry.uv;
        self.push_instance(desc);
    }

    fn push_shadow(
        &mut self,
        transform: TransformMatrix,
        rect: Rect,
        radius: f32,
        offset: Point,
        blur: f32,
        color: Color,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let scale = transform.scale_factor().max(0.01);
        let reach = blur.max(0.0) * 2.5 + 2.0;
        let local = Rect::new(
            rect.x + offset.x - reach,
            rect.y + offset.y - reach,
            rect.width + reach * 2.0,
            rect.height + reach * 2.0,
        );
        let width = (local.width * scale).ceil().max(1.0) as u32;
        let height = (local.height * scale).ceil().max(1.0) as u32;
        if width > 2048 || height > 2048 {
            return;
        }
        let key = MaskKey::Shadow {
            width,
            height,
            radius_quarters: (radius * scale * 4.0).round().max(0.0) as u32,
            blur_quarters: (blur * scale * 4.0).round().max(0.0) as u32,
        };
        let entry = match self.atlas.get(&key) {
            Some(entry) => Some(entry),
            None => shadow_mask(
                width,
                height,
                radius * scale,
                blur * scale,
                reach * scale,
                rect.width * scale,
                rect.height * scale,
            )
            .and_then(|mask| self.atlas.entry(key, mask)),
        };
        let Some(entry) = entry else {
            return;
        };
        let mut desc = self.instance_desc(
            transform,
            local,
            [0.0; 4],
            color,
            [2.0, 0.0, 0.0, 1.0],
            BatchClass::Shadow,
        );
        desc.uv = entry.uv;
        if self.bands_enabled && transform.is_identity() {
            let mut whole = match pixel_scissor(local, self.frame_size) {
                Some(whole) => whole,
                None => {
                    self.push_instance(desc);
                    return;
                }
            };
            if let Some(base) = self.batches.last().map(|batch| batch.scissor) {
                whole = intersect_scissors(whole, base);
            }
            let cast = BandShape {
                rect: Rect::new(
                    rect.x + offset.x,
                    rect.y + offset.y,
                    rect.width,
                    rect.height,
                ),
                radii: [radius.min(rect.width.min(rect.height) / 2.0).max(0.0); 4],
            };
            if let Some(bands) = plan_bands(whole, None, &[cast]) {
                for band in bands {
                    for strip in band.strips().into_iter().flatten() {
                        if strip.empty() {
                            continue;
                        }
                        self.begin_batch(strip, None);
                        self.push_instance(desc.clone());
                        self.bands += 1;
                    }
                }
                return;
            }
        }
        self.push_instance(desc);
    }
}

fn cull_margin(transform: TransformMatrix) -> f32 {
    if transform.is_identity() { 1.0 } else { 3.0 }
}

fn scissor_for_clip(clip: Option<Rect>, size: RenderSize) -> Option<Scissor> {
    match clip {
        Some(clip) => pixel_scissor(clip, size),
        None => Some(Scissor {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        }),
    }
}

fn visible_of(
    bounds: Rect,
    clip: Option<Rect>,
    margin: f32,
    size: RenderSize,
) -> Option<Scissor> {
    let whole = scissor_for_clip(clip, size)?;
    let x0 = (bounds.x - margin).floor().max(whole.x as f32);
    let y0 = (bounds.y - margin).floor().max(whole.y as f32);
    let x1 = (bounds.x + bounds.width + margin)
        .ceil()
        .min(whole.right() as f32);
    let y1 = (bounds.y + bounds.height + margin)
        .ceil()
        .min(whole.bottom() as f32);
    if !(x1 > x0 && y1 > y0) {
        return None;
    }
    Some(Scissor {
        x: x0 as u32,
        y: y0 as u32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

/// The pixels an opaque fill certainly paints with its own color: mygo's
/// `occluderOf`. Only an untransformed solid fill can hide what precedes it;
/// its rounded corners and antialiased edge are cut away, and a plain clip
/// keeps only the pixels it covers whole.
fn occluder_of(
    command: &DrawCommand,
    transform: TransformMatrix,
    clip: Option<Rect>,
    size: RenderSize,
) -> Option<Scissor> {
    let (rect, radius, color) = match command {
        DrawCommand::Rect {
            x,
            y,
            width,
            height,
            color,
        } => (Rect::new(*x, *y, *width, *height), Radius::all(0.0), *color),
        DrawCommand::RoundedRect {
            x,
            y,
            width,
            height,
            radius,
            color,
        } => (Rect::new(*x, *y, *width, *height), *radius, *color),
        _ => return None,
    };
    if color.a != 255 || !transform.is_identity() {
        return None;
    }
    let rect = snap_axis_aligned_rect(transform, rect);
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let maximum = rect.width.min(rect.height) / 2.0;
    let corner = radius
        .top_left
        .clamp(0.0, maximum)
        .max(radius.top_right.clamp(0.0, maximum))
        .max(radius.bottom_right.clamp(0.0, maximum))
        .max(radius.bottom_left.clamp(0.0, maximum));
    let margin = corner + 2.0;
    let mut left = (rect.x + margin).ceil().max(0.0) as u32;
    let mut top = (rect.y + margin).ceil().max(0.0) as u32;
    let mut right = (rect.x + rect.width - margin).floor().max(0.0) as u32;
    let mut bottom = (rect.y + rect.height - margin).floor().max(0.0) as u32;
    let mut core = Scissor {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    };
    if core.empty() {
        return None;
    }
    let whole = scissor_for_clip(clip, size)?;
    if corner == 0.0 {
        // A square-cornered rectangle whose side lies beyond the clip has
        // no antialiased edge there: every clipped pixel is covered by 1.
        if rect.x <= whole.x as f32 {
            left = whole.x;
        }
        if rect.y <= whole.y as f32 {
            top = whole.y;
        }
        if rect.right() >= whole.right() as f32 {
            right = whole.right();
        }
        if rect.bottom() >= whole.bottom() as f32 {
            bottom = whole.bottom();
        }
        core = Scissor {
            x: left,
            y: top,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
        };
    }
    if let Some(clip) = clip {
        let inner_left = clip.x.max(0.0).ceil() as u32;
        let inner_top = clip.y.max(0.0).ceil() as u32;
        let inner_right = clip.right().min(size.width as f32).floor().max(0.0) as u32;
        let inner_bottom = clip.bottom().min(size.height as f32).floor().max(0.0) as u32;
        core = core.intersect(Scissor {
            x: inner_left,
            y: inner_top,
            width: inner_right.saturating_sub(inner_left),
            height: inner_bottom.saturating_sub(inner_top),
        });
    }
    core = core.intersect(whole);
    (!core.empty()).then_some(core)
}

const BAND_COST: u64 = 4096;
const BAND_MARGIN: f32 = 2.0;
const MIN_BAND_ROWS: u32 = 8;

#[derive(Debug, Clone, Copy)]
struct BandShape {
    rect: Rect,
    radii: [f32; 4],
}

impl BandShape {
    fn span(self, y: f32, grow: f32) -> Option<(f32, f32)> {
        let x0 = self.rect.x - grow;
        let y0 = self.rect.y - grow;
        let x1 = self.rect.right() + grow;
        let y1 = self.rect.bottom() + grow;
        if y < y0 || y > y1 || x1 <= x0 {
            return None;
        }
        let top = y < self.rect.y + self.rect.height / 2.0;
        let (left, right) = if top {
            (self.radii[0], self.radii[1])
        } else {
            (self.radii[3], self.radii[2])
        };
        let mut dy = y - y0;
        if !top {
            dy = y1 - y;
        }
        let inset = |radius: f32| {
            let rho = (radius + grow).max(0.0);
            if dy >= rho {
                return 0.0;
            }
            let d = rho - dy;
            rho - (rho * rho - d * d).max(0.0).sqrt()
        };
        let left = x0 + inset(left);
        let right = x1 - inset(right);
        (left < right).then_some((left, right))
    }

    fn widest(self, y0: f32, y1: f32, grow: f32) -> Option<(f32, f32)> {
        let y = (self.rect.y + self.rect.height / 2.0).clamp(y0, y1);
        self.span(y, grow)
    }

    fn narrowest(self, y0: f32, y1: f32, shrink: f32) -> Option<(f32, f32)> {
        let (l0, r0) = self.span(y0, -shrink)?;
        let (l1, r1) = self.span(y1, -shrink)?;
        let left = l0.max(l1);
        let right = r0.min(r1);
        (left < right).then_some((left, right))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Band {
    top: u32,
    bottom: u32,
    left: u32,
    right: u32,
    hole_left: u32,
    hole_right: u32,
}

impl Band {
    fn strips(self) -> [Option<Scissor>; 2] {
        if self.hole_left >= self.hole_right {
            return [
                (self.left < self.right).then_some(Scissor {
                    x: self.left,
                    y: self.top,
                    width: self.right.saturating_sub(self.left),
                    height: self.bottom.saturating_sub(self.top),
                }),
                None,
            ];
        }
        [
            Some(Scissor {
                x: self.left,
                y: self.top,
                width: self.hole_left.saturating_sub(self.left),
                height: self.bottom.saturating_sub(self.top),
            }),
            Some(Scissor {
                x: self.hole_right,
                y: self.top,
                width: self.right.saturating_sub(self.hole_right),
                height: self.bottom.saturating_sub(self.top),
            }),
        ]
    }
}

fn bands_cost(bands: &[Band]) -> u64 {
    let mut cost: u64 = 0;
    for band in bands {
        for strip in band.strips().into_iter().flatten() {
            if !strip.empty() {
                cost = cost.saturating_add(strip.area() + BAND_COST);
            }
        }
    }
    cost
}

/// Cuts a shape into row bands that leave out the hole where it writes
/// nothing, as mygo's `planBands`. `whole` is already clipped to the frame.
fn plan_bands(whole: Scissor, outer: Option<BandShape>, holes: &[BandShape]) -> Option<Vec<Band>> {
    if whole.area() <= BAND_COST || holes.is_empty() || whole.empty() {
        return None;
    }
    let mut top = whole.y;
    let mut bottom = whole.bottom();
    if let Some(outer) = outer {
        top = top.max((outer.rect.y - BAND_MARGIN).floor().max(0.0) as u32);
        bottom = bottom.min(
            (outer.rect.bottom() + BAND_MARGIN)
                .ceil()
                .clamp(0.0, whole.bottom() as f32) as u32,
        );
    }
    let mut h_top = 0_u32;
    let mut h_bottom = whole.bottom();
    let mut radius_top = 0_f32;
    let mut radius_bottom = 0_f32;
    for hole in holes {
        h_top = h_top.max((hole.rect.y + BAND_MARGIN).ceil().max(0.0) as u32);
        h_bottom = h_bottom.min(
            (hole.rect.bottom() - BAND_MARGIN)
                .floor()
                .clamp(0.0, whole.bottom() as f32) as u32,
        );
        radius_top = radius_top.max(hole.radii[0]).max(hole.radii[1]);
        radius_bottom = radius_bottom.max(hole.radii[2]).max(hole.radii[3]);
    }
    if top >= bottom {
        return Some(Vec::new());
    }
    let mut saved_hole = whole;
    for hole in holes {
        let rect = hole.rect;
        saved_hole = saved_hole.intersect(Scissor {
            x: (rect.x + BAND_MARGIN).ceil().max(0.0) as u32,
            y: (rect.y + BAND_MARGIN).ceil().max(0.0) as u32,
            width: ((rect.right() - BAND_MARGIN)
                .floor()
                .max(0.0) as u32)
                .saturating_sub((rect.x + BAND_MARGIN).ceil().max(0.0) as u32),
            height: ((rect.bottom() - BAND_MARGIN)
                .floor()
                .max(0.0) as u32)
                .saturating_sub((rect.y + BAND_MARGIN).ceil().max(0.0) as u32),
        });
    }
    let mut saved = saved_hole.area();
    if let Some(outer) = outer {
        let rect = outer.rect;
        let inside = whole.intersect(Scissor {
            x: (rect.x - BAND_MARGIN).floor().max(0.0) as u32,
            y: (rect.y - BAND_MARGIN).floor().max(0.0) as u32,
            width: ((rect.right() + BAND_MARGIN).ceil().max(0.0) as u32)
                .saturating_sub((rect.x - BAND_MARGIN).floor().max(0.0) as u32),
            height: ((rect.bottom() + BAND_MARGIN).ceil().max(0.0) as u32)
                .saturating_sub((rect.y - BAND_MARGIN).floor().max(0.0) as u32),
        });
        saved = saved.saturating_add(whole.area().saturating_sub(inside.area()));
        for radius in outer.radii {
            let grown = (radius + BAND_MARGIN).max(0.0) as u64;
            saved = saved.saturating_add(grown * grown);
        }
    }
    if saved <= 2 * BAND_COST {
        return None;
    }
    let mut middle_top = h_top.saturating_add(radius_top.ceil().max(0.0) as u32);
    let mut middle_bottom = h_bottom.saturating_sub(radius_bottom.ceil().max(0.0) as u32);
    if middle_top > middle_bottom {
        let middle = (middle_top as i64 + middle_bottom as i64) / 2;
        middle_top = middle.max(0) as u32;
        middle_bottom = middle_top;
    }
    let clamp = |y: u32| y.max(top).min(bottom);
    h_top = clamp(h_top);
    h_bottom = clamp(h_bottom);
    middle_top = clamp(middle_top);
    middle_bottom = clamp(middle_bottom);

    let plan = |k: u32| -> Vec<Band> {
        let mut out = Vec::new();
        let mut add = |y0: u32, y1: u32| {
            if y0 >= y1 {
                return;
            }
            let mut left = whole.x;
            let mut right = whole.right();
            if let Some(outer) = outer {
                let Some((l, r)) = outer.widest(y0 as f32, y1 as f32, BAND_MARGIN) else {
                    return;
                };
                left = left.max(l.floor().max(0.0) as u32);
                right = right.min(r.ceil().clamp(0.0, whole.right() as f32) as u32);
            }
            let mut band = Band {
                top: y0,
                bottom: y1,
                left,
                right,
                hole_left: 0,
                hole_right: 0,
            };
            if y0 >= h_top && y1 <= h_bottom {
                let mut hole_left = 0_f32;
                let mut hole_right = whole.right() as f32;
                let mut ok = true;
                for hole in holes {
                    let Some((l, r)) = hole.narrowest(y0 as f32, y1 as f32, BAND_MARGIN) else {
                        ok = false;
                        break;
                    };
                    hole_left = hole_left.max(l);
                    hole_right = hole_right.min(r);
                }
                if ok {
                    band.hole_left = (hole_left.ceil().max(0.0) as u32).max(band.left);
                    band.hole_right = (hole_right.floor().max(0.0) as u32).min(band.right);
                }
            }
            if band.left < band.right {
                out.push(band);
            }
        };
        if h_top >= h_bottom {
            add(top, bottom);
            return out;
        }
        add(top, h_top);
        for index in 0..k {
            let a = h_top + (middle_top - h_top) * index / k;
            let b = h_top + (middle_top - h_top) * (index + 1) / k;
            add(a, b);
        }
        add(middle_top, middle_bottom);
        for index in 0..k {
            let a = middle_bottom + (h_bottom - middle_bottom) * index / k;
            let b = middle_bottom + (h_bottom - middle_bottom) * (index + 1) / k;
            add(a, b);
        }
        add(h_bottom, bottom);
        out
    };

    let mut best = whole.area().saturating_add(BAND_COST);
    let mut found = None;
    let mut last = u64::MAX;
    let rows = middle_top.saturating_sub(h_top).max(h_bottom.saturating_sub(middle_bottom));
    let mut k = 1_u32;
    while k <= 32 && (k == 1 || rows / k >= MIN_BAND_ROWS) {
        let bands = plan(k);
        let cost = bands_cost(&bands);
        if cost < best {
            best = cost;
            found = Some(bands);
        }
        if cost >= last {
            break;
        }
        last = cost;
        k *= 2;
    }
    found
}

fn pixel_scissor(rect: Rect, size: RenderSize) -> Option<Scissor> {
    if !rect.is_valid() || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let left = rect.x.max(0.0).floor() as u32;
    let top = rect.y.max(0.0).floor() as u32;
    let right = rect
        .right()
        .min(size.width as f32)
        .ceil()
        .clamp(0.0, size.width as f32) as u32;
    let bottom = rect
        .bottom()
        .min(size.height as f32)
        .ceil()
        .clamp(0.0, size.height as f32) as u32;
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    (width > 0 && height > 0).then_some(Scissor {
        x: left,
        y: top,
        width,
        height,
    })
}

fn intersect_scissors(left: Scissor, right: Scissor) -> Scissor {
    let x0 = left.x.max(right.x);
    let y0 = left.y.max(right.y);
    let x1 = (left.x + left.width).min(right.x + right.width);
    let y1 = (left.y + left.height).min(right.y + right.height);
    Scissor {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

fn glyph_mask(font: &FontFace, glyph_id: u16, size: f32, weight: u16) -> Option<Mask> {
    let bitmap = font.rasterize_glyph_id(glyph_id, size);
    if bitmap.width == 0 || bitmap.height == 0 {
        return None;
    }
    if weight < 600 {
        return Some(Mask {
            width: bitmap.width,
            height: bitmap.height,
            coverage: bitmap.coverage,
            color: Vec::new(),
            subpixel: false,
            bearing_x: bitmap.bearing_x,
            bearing_y: bitmap.bearing_y,
        });
    }
    let offset = (size * 0.035).clamp(0.35, 1.0).round() as u32;
    let width = bitmap.width + offset;
    let mut coverage = vec![0_u8; width as usize * bitmap.height as usize];
    for y in 0..bitmap.height {
        for x in 0..bitmap.width {
            let value = bitmap.coverage[(y * bitmap.width + x) as usize];
            let index = y as usize * width as usize + x as usize;
            coverage[index] = coverage[index].max(value);
            coverage[index + offset as usize] = coverage[index + offset as usize].max(value);
        }
    }
    Some(Mask {
        width,
        height: bitmap.height,
        coverage,
        color: Vec::new(),
        subpixel: false,
        bearing_x: bitmap.bearing_x,
        bearing_y: bitmap.bearing_y,
    })
}

fn text_shade(color: Color) -> Shade {
    let linear = |value: u8| {
        let value = f32::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b);
    match (luminance * 4.0 + 0.5) as u8 {
        0 => Shade::Flat,
        1 => Shade::Quarter,
        2 => Shade::Half,
        _ => Shade::ThreeQuarters,
    }
}

fn svg_mask(path: &str, viewport: Rect, scale: f32, stroke: Option<f32>) -> Option<Mask> {
    let width = (viewport.width * scale).ceil().max(1.0) as u32;
    let height = (viewport.height * scale).ceil().max(1.0) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    let outline = parse_svg_path(path);
    if outline.contours.is_empty() {
        return None;
    }
    let mut coverage = vec![0_u8; width as usize * height as usize];
    let half_stroke = stroke.map(|width| width.max(0.0) / 2.0);
    for y in 0..height {
        for x in 0..width {
            let mut covered = 0_u32;
            for sy in 0..2 {
                for sx in 0..2 {
                    let px = viewport.x + (x as f32 + (sx as f32 + 0.5) / 2.0) / scale;
                    let py = viewport.y + (y as f32 + (sy as f32 + 0.5) / 2.0) / scale;
                    if let Some(half_stroke) = half_stroke {
                        if distance_to_contours(px, py, &outline.contours) <= half_stroke {
                            covered += 1;
                        }
                    } else if inside_contours(px, py, &outline.contours) {
                        covered += 1;
                    }
                }
            }
            coverage[(y * width + x) as usize] = (covered * 255 / 4) as u8;
        }
    }
    Some(Mask {
        width,
        height,
        coverage,
        color: Vec::new(),
        subpixel: false,
        bearing_x: 0,
        bearing_y: 0,
    })
}

fn inside_contours(x: f32, y: f32, contours: &[crate::svg::SvgContour]) -> bool {
    let mut inside = false;
    for contour in contours {
        let count = contour.points.len();
        if count < 2 {
            continue;
        }
        for index in 0..count {
            let first = contour.points[index];
            let second = contour.points[(index + 1) % count];
            if (first.y > y) != (second.y > y) {
                let crossing =
                    (second.x - first.x) * (y - first.y) / (second.y - first.y) + first.x;
                if x < crossing {
                    inside = !inside;
                }
            }
        }
    }
    inside
}

fn distance_to_contours(x: f32, y: f32, contours: &[crate::svg::SvgContour]) -> f32 {
    let mut best = f32::INFINITY;
    for contour in contours {
        let count = contour.points.len();
        if count < 2 {
            continue;
        }
        // Open subpaths have one fewer edge: connecting their last point back
        // to the first turns a chevron into a triangle.
        let edges = if contour.closed { count } else { count - 1 };
        for index in 0..edges {
            let first = contour.points[index];
            let second = contour.points[(index + 1) % count];
            let dx = second.x - first.x;
            let dy = second.y - first.y;
            let length_squared = dx * dx + dy * dy;
            let amount = if length_squared <= f32::EPSILON {
                0.0
            } else {
                (((x - first.x) * dx + (y - first.y) * dy) / length_squared).clamp(0.0, 1.0)
            };
            let px = first.x + dx * amount;
            let py = first.y + dy * amount;
            best = best.min(((x - px) * (x - px) + (y - py) * (y - py)).sqrt());
        }
    }
    best
}

fn shadow_mask(
    width: u32,
    height: u32,
    radius: f32,
    blur: f32,
    reach: f32,
    shape_width: f32,
    shape_height: f32,
) -> Option<Mask> {
    if width == 0 || height == 0 {
        return None;
    }
    let rect = Rect::new(reach, reach, shape_width, shape_height);
    let maximum = shape_width.min(shape_height) / 2.0;
    let radii = [radius.clamp(0.0, maximum); 4];
    let mut mask = vec![0.0_f32; width as usize * height as usize];
    for y in 0..height {
        for x in 0..width {
            let mut covered = 0.0;
            for sy in 0..2 {
                for sx in 0..2 {
                    let px = x as f32 + (sx as f32 + 0.5) / 2.0;
                    let py = y as f32 + (sy as f32 + 0.5) / 2.0;
                    if crate::present::inside_rounded_rect(rect, radii, px, py) {
                        covered += 0.25;
                    }
                }
            }
            mask[(y * width + x) as usize] = covered;
        }
    }
    let pass = (blur * 0.5).round() as usize;
    let cast = mask.clone();
    if pass > 0 {
        for _ in 0..3 {
            crate::present::box_blur(&mut mask, width as usize, height as usize, pass);
        }
    }
    // A shadow shows only outside the box casting it: the shaders multiply
    // it by what the caster leaves, as mygo's addShadow.
    for (shadow, cast) in mask.iter_mut().zip(&cast) {
        *shadow *= 1.0 - cast.clamp(0.0, 1.0);
    }
    let mut coverage = vec![0_u8; mask.len()];
    for (index, value) in mask.iter().enumerate() {
        coverage[index] = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    Some(Mask {
        width,
        height,
        coverage,
        color: Vec::new(),
        subpixel: false,
        bearing_x: 0,
        bearing_y: 0,
    })
}

fn sample_stops(stops: &[GradientStop], offset: f32) -> Color {
    let offset = offset.clamp(0.0, 1.0);
    let first = stops[0];
    if offset <= first.offset {
        return first.color;
    }
    for pair in stops.windows(2) {
        let left = pair[0];
        let right = pair[1];
        if offset <= right.offset {
            let span = (right.offset - left.offset).max(f32::EPSILON);
            return mix_color(left.color, right.color, (offset - left.offset) / span);
        }
    }
    stops[stops.len() - 1].color
}

fn mix_color(left: Color, right: Color, amount: f32) -> Color {
    let mix = |a: u8, b: u8| {
        (f32::from(a) + (f32::from(b) - f32::from(a)) * amount)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::rgba(
        mix(left.r, right.r),
        mix(left.g, right.g),
        mix(left.b, right.b),
        mix(left.a, right.a),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::{DisplayList, DrawCommand};

    fn red_box() -> DisplayList {
        DisplayList {
            commands: vec![DrawCommand::Rect {
                x: 2.0,
                y: 3.0,
                width: 10.0,
                height: 8.0,
                color: Color::rgb(255, 0, 0),
            }],
        }
    }

    #[test]
    fn builds_one_instance_per_quad() {
        let mut builder = Builder::new();
        let frame = builder
            .build(
                &red_box(),
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(frame.instances.len(), INSTANCE_FLOATS);
        assert_eq!(frame.stats.drawn_vertices, 1);
        assert_eq!(frame.batches.len(), 1);
    }

    #[test]
    fn instances_match_the_mygo_vec4_layout_and_summary_counts() {
        let mut builder = Builder::new();
        let display = DisplayList {
            commands: vec![
                DrawCommand::TransformPush {
                    transform: crate::paint::Transform {
                        translation: Point::new(10.0, 20.0),
                        scale: Point::new(2.0, 3.0),
                        rotation: 0.0,
                    },
                },
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 5.0,
                    height: 5.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::TransformPop,
                DrawCommand::Hole {
                    x: 12.0,
                    y: 12.0,
                    width: 4.0,
                    height: 4.0,
                    radius: Radius::all(2.0),
                },
                DrawCommand::BackdropBlur {
                    x: 14.0,
                    y: 14.0,
                    width: 10.0,
                    height: 10.0,
                    radius: Radius::all(2.0),
                    blur: 4.0,
                },
            ],
        };
        let frame = builder
            .build(
                &display,
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(frame.instances.len(), 3 * INSTANCE_FLOATS);
        assert_eq!(frame.stats.gpu_instances, 3);
        assert_eq!(frame.stats.gpu_batches, 3);
        assert_eq!(frame.stats.class_batches.iter().sum::<usize>(), 3);
        assert!(frame.summary().starts_with("3 instances in 3 batches"));

        let first = &frame.instances[..INSTANCE_FLOATS];
        assert_eq!(&first[0..4], &[0.0, 0.0, 5.0, 5.0]);
        assert_eq!(&first[44..48], &[2.0, 0.0, 10.0, 1.0]);
        assert_eq!(&first[48..52], &[0.0, 3.0, 20.0, 3.0]);
        assert_eq!(&first[52..56], &[0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn axis_aligned_boxes_snap_to_device_pixels() {
        let mut builder = Builder::new();
        let display = DisplayList {
            commands: vec![DrawCommand::RoundedRect {
                x: 0.0,
                y: 0.5,
                width: 20.0,
                height: 10.0,
                radius: crate::paint::Radius::all(2.0),
                color: Color::rgb(217, 217, 222),
            }],
        };
        let frame = builder
            .build(
                &display,
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::WHITE,
            )
            .unwrap();
        let instance = &frame.instances[..INSTANCE_FLOATS];
        assert_eq!(&instance[0..4], &[0.0, 1.0, 20.0, 10.0]);
    }

    #[test]
    fn partial_damage_scissors_and_clears() {
        let mut builder = Builder::new();
        let frame = builder
            .build(
                &red_box(),
                RenderSize::new(32, 32),
                &Damage::partial(vec![Rect::new(0.0, 0.0, 16.0, 16.0)]),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(
            frame.batches[0].scissor,
            Scissor {
                x: 0,
                y: 0,
                width: 16,
                height: 16
            }
        );
        assert_eq!(frame.stats.drawn_vertices, 2);
    }

    #[test]
    fn gradient_lut_is_reused_by_content() {
        let mut builder = Builder::new();
        let stops = vec![
            GradientStop {
                offset: 0.0,
                color: Color::BLACK,
            },
            GradientStop {
                offset: 1.0,
                color: Color::WHITE,
            },
        ];
        let first = builder.gradients.row(&stops);
        let second = builder.gradients.row(&stops);
        assert_eq!(first, second);
        assert_eq!(builder.gradients.rows(), 1);
        assert_eq!(builder.gradients.row(&stops[..1]), 1);
        assert_eq!(builder.gradients.rows(), 2);
    }

    #[test]
    fn atlas_recycles_only_when_full() {
        let mut atlas = MaskAtlas::new();
        let mask = Mask {
            width: 2,
            height: 2,
            coverage: vec![255; 4],
            color: Vec::new(),
            subpixel: false,
            bearing_x: 0,
            bearing_y: 0,
        };
        let key = MaskKey::Glyph {
            engine: 1,
            generation: 0,
            font_id: 1,
            glyph_id: 1,
            size_quarters: 14 * 4,
            weight: 400,
            shade: 0,
            dx_bits: 0.0_f32.to_bits(),
            subpixel: false,
        };
        let entry = atlas.entry(key.clone(), mask.clone()).unwrap();
        assert_eq!(entry.width, 2);
        let revision = atlas.revision();
        assert_eq!(atlas.entry(key, mask).unwrap(), entry);
        assert_eq!(atlas.revision(), revision);
    }

    #[test]
    fn mask_atlas_matches_mygo_size_and_reuses_short_shelves() {
        // MyGo's MaxAtlasSize is 4096. The flagship demo alone publishes more
        // than 2048 px of glyphs plus shadows and SVG masks within the first
        // frames, so the old 2048 atlas recycled and invalidated live UVs.
        assert_eq!(ATLAS_SIZE, 4096);
        let mut atlas = MaskAtlas::new();
        assert_eq!(atlas.allocate(4095, 64), Some((0, 0)));
        assert_eq!(atlas.allocate(32, 16), Some((0, 65)));
        assert_eq!(atlas.allocate(16, 16), Some((33, 65)));
        assert_eq!(atlas.allocate(16, 16), Some((50, 65)));
        assert_eq!(atlas.allocate(64, 64), Some((0, 82)));
        atlas.reset();
        assert_eq!(atlas.allocate(16, 16), Some((0, 0)));
    }

    #[test]
    fn plan_bands_leaves_out_the_caster_core() {
        let whole = Scissor { x: 0, y: 0, width: 400, height: 400 };
        let cast = BandShape {
            rect: Rect::new(64.0, 64.0, 256.0, 256.0),
            radii: [32.0; 4],
        };
        let bands = plan_bands(whole, None, &[cast]).expect("bands should pay");
        assert!(!bands.is_empty());
        assert!(bands.iter().any(|band| band.hole_left < band.hole_right));
    }

    #[test]
    fn cull_keeps_rounded_edges_and_uses_their_core() {
        let mut builder = Builder::new();
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 15.0,
                    y: 15.0,
                    width: 1.0,
                    height: 1.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::RoundedRect {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(4.0),
                    color: Color::rgb(0, 0, 255),
                },
            ],
        };
        let frame = builder
            .build(
                &display,
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(frame.stats.culled_operations, 1);

        let mut builder = Builder::new();
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 13.0,
                    y: 15.0,
                    width: 1.0,
                    height: 1.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::RoundedRect {
                    x: 8.0,
                    y: 8.0,
                    width: 16.0,
                    height: 16.0,
                    radius: Radius::all(4.0),
                    color: Color::rgb(0, 0, 255),
                },
            ],
        };
        let frame = builder
            .build(
                &display,
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(frame.stats.culled_operations, 0);
    }

    #[test]
    fn cull_stops_at_a_backdrop_barrier() {
        let mut builder = Builder::new();
        let display = DisplayList {
            commands: vec![
                DrawCommand::Rect {
                    x: 15.0,
                    y: 15.0,
                    width: 1.0,
                    height: 1.0,
                    color: Color::rgb(255, 0, 0),
                },
                DrawCommand::BackdropBlur {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    radius: Radius::all(0.0),
                    blur: 1.0,
                },
                DrawCommand::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 32.0,
                    height: 32.0,
                    color: Color::rgb(0, 0, 255),
                },
            ],
        };
        let frame = builder
            .build(
                &display,
                RenderSize::new(32, 32),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(frame.stats.culled_operations, 0);
    }

    #[test]
    fn cull_extends_square_corners_beyond_the_scissor() {
        let full = Scissor {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
        };
        let occluder = DrawCommand::Rect {
            x: -8.0,
            y: -8.0,
            width: 48.0,
            height: 48.0,
            color: Color::rgb(0, 0, 255),
        };
        let core = occluder_of(
            &occluder,
            TransformMatrix::IDENTITY,
            None,
            RenderSize::new(32, 32),
        )
        .expect("the clipped page is covered whole");
        assert_eq!(core, full);

        let translated = occluder_of(
            &occluder,
            TransformMatrix::from_transform(crate::paint::Transform::translate(Point::new(
                1.0, 0.0,
            ))),
            None,
            RenderSize::new(32, 32),
        );
        assert!(translated.is_none(), "translated fills are no occluders");
    }

    #[cfg(all(target_os = "linux", not(target_arch = "wasm32")))]
    #[test]
    fn pango_text_run_becomes_one_joined_atlas_instance() {
        let Ok(engine) = crate::text::pango_linux::PangoEngine::new() else {
            return;
        };
        let mut builder = Builder::with_engine(Box::new(engine));
        let frame = builder
            .build(
                &DisplayList {
                    commands: vec![DrawCommand::Text {
                        x: 2.0,
                        y: 3.0,
                        text: "abc".to_string(),
                        font_size: 24.0,
                        weight: 400,
                        italic: false,
                        mono: false,
                        family: None,
                        color: Color::WHITE,
                        max_width: None,
                        alignment: TextAlignment::Start,
                    }],
                },
                RenderSize::new(80, 40),
                &Damage::full(),
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(
            frame.instances.len(),
            INSTANCE_FLOATS,
            "one Pango run should join into one glyph atlas instance"
        );
    }
}

#[cfg(target_os = "macos")]
pub mod metal;
