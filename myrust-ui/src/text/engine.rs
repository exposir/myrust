//! Platform text-engine contract shared by layout and every renderer.
//!
//! The engine owns font discovery, shaping, line breaking and glyph
//! rasterization. Layout keeps UTF-8 byte ranges, caret stops and cache keys
//! here, independent of a platform pointer, so a native engine added in stage
//! two replaces only the implementation behind this trait.

use std::{
    collections::HashMap,
    fmt,
    ops::Range,
    sync::{Arc, OnceLock},
};

use crate::font::{default_font_stack, FontFace, FontRegistry, FontStack};

use super::TextLayout;

/// Stable engine identity used in every layout and glyph cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EngineId(pub u64);

/// Engine-local font handle. The layout never stores a platform pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontId(pub u64);

/// Direction requested for a paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BaseDirection {
    /// Let the engine inspect the first strong character.
    #[default]
    Auto,
    /// Left to right.
    LeftToRight,
    /// Right to left.
    RightToLeft,
}

/// Caret affinity at a line-wrap or bidi boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Affinity {
    /// The caret stays before the boundary.
    #[default]
    Upstream,
    /// The caret continues after the boundary.
    Downstream,
}

/// One caret position in visual order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaretStop {
    /// UTF-8 byte offset in the laid-out paragraph.
    pub offset: usize,
    /// Which side of a wrap a zero-width caret belongs to.
    pub affinity: Affinity,
    /// Horizontal position in layout-local pixels.
    pub x: f32,
}

/// A styled text run.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// Requested family, or the platform UI face.
    pub family: Option<String>,
    /// Em size in CSS pixels.
    pub size: f32,
    /// Numeric CSS weight.
    pub weight: u16,
    /// Whether the italic face is requested.
    pub italic: bool,
    /// Whether the monospace stack is requested.
    pub mono: bool,
    /// Extra advance between clusters.
    pub letter_spacing: f32,
    /// BCP-47 language used for shaping and font fallback.
    pub language: Option<String>,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            family: None,
            size: 14.0,
            weight: 400,
            italic: false,
            mono: false,
            letter_spacing: 0.0,
            language: None,
        }
    }
}

impl TextStyle {
    /// Builds the style a [`DrawCommand::Text`](crate::paint::DrawCommand::Text)
    /// carries.
    pub fn from_text_command(
        family: Option<&str>,
        size: f32,
        weight: u16,
        italic: bool,
        mono: bool,
    ) -> Self {
        Self {
            family: family.map(str::to_owned),
            size: if size.is_finite() && size > 0.0 {
                size
            } else {
                1.0
            },
            weight,
            italic,
            mono,
            ..Self::default()
        }
    }
}

/// One style span inside a paragraph, with UTF-8 byte bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct TextSpan {
    /// Start byte in the paragraph.
    pub start: usize,
    /// End byte in the paragraph.
    pub end: usize,
    /// Style for the span.
    pub style: TextStyle,
    /// Replaces the measured advance for an inline object.
    pub object_width: Option<f32>,
}

/// Vertical and decoration metrics for one font.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    /// Ascent above the baseline.
    pub ascent: f32,
    /// Descent below the baseline.
    pub descent: f32,
    /// Extra gap between lines.
    pub line_gap: f32,
    /// Default line height.
    pub line_height: f32,
    /// Underline top above the baseline.
    pub underline_top: f32,
    /// Underline thickness.
    pub underline_thickness: f32,
    /// Strikethrough top above the baseline.
    pub strike_top: f32,
    /// Strikethrough thickness.
    pub strike_thickness: f32,
    /// Glyph coverage depends on the text shade.
    pub shaded: bool,
    /// Thin text has no antialiasing on the native engine.
    pub thin: bool,
    /// Thick text draws thicker glyphs.
    pub thickens: bool,
    /// The font carries color glyphs, such as emoji.
    pub color: bool,
}

impl FontMetrics {
    /// Metric defaults for a font that only exposes size.
    pub fn approximate(size: f32) -> Self {
        let size = size.max(1.0);
        Self {
            ascent: size * 0.9,
            descent: size * 0.25,
            line_gap: 0.0,
            line_height: size + 3.0,
            underline_top: -size / 10.0,
            underline_thickness: (size / 14.0).max(1.0),
            strike_top: size * 0.3,
            strike_thickness: (size / 14.0).max(1.0),
            shaded: false,
            thin: false,
            thickens: false,
            color: false,
        }
    }
}

/// One shaped cluster in visual order.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutGlyph {
    /// Engine glyph identity; canvas engines use a cluster-text id.
    pub glyph_id: u32,
    /// UTF-8 byte range in the paragraph, or `None` for synthesized glyphs.
    pub cluster: Option<Range<usize>>,
    /// Horizontal position from the line origin.
    pub x: f32,
    /// Vertical position from the baseline, positive down.
    pub y: f32,
    /// Advance to the next cluster.
    pub advance: f32,
    /// Whether this glyph belongs to a right-to-left run.
    pub rtl: bool,
    /// Face used for this glyph.
    pub font: FontId,
}

/// One styled run of a shaped line.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapedRun {
    /// Face used by the run.
    pub font: FontId,
    /// Bidi level.
    pub level: u8,
    /// UTF-8 byte range of the run in the paragraph.
    pub range: Range<usize>,
    /// Visual-order glyphs.
    pub glyphs: Vec<LayoutGlyph>,
}

/// One visual line.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapedLine {
    /// UTF-8 byte range in the paragraph, newline excluded.
    pub range: Range<usize>,
    /// Runs from left to right.
    pub runs: Vec<ShapedRun>,
    /// Advance width, excluding surrounding whitespace.
    pub width: f32,
    /// Horizontal offset selected by alignment.
    pub x_offset: f32,
    /// Caret positions on this line, sorted by x.
    pub carets: Vec<CaretStop>,
}

/// A shaped paragraph, not including newline splitting.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapedParagraph {
    /// Visual lines.
    pub lines: Vec<ShapedLine>,
    /// Widest line.
    pub width: f32,
    /// Total height.
    pub height: f32,
    /// Baseline of the first line.
    pub ascent: f32,
    /// Distance between baselines.
    pub line_height: f32,
    /// Characters no face in the stack covered.
    pub unsupported_glyphs: usize,
}

impl ShapedParagraph {
    /// Returns the baseline for a zero-based line.
    pub fn baseline(&self, line: usize) -> f32 {
        line as f32 * self.line_height + self.ascent
    }
}

/// A request to shape one paragraph without newlines.
pub struct ShapeRequest<'a> {
    /// Paragraph text.
    pub text: &'a str,
    /// Paragraph style.
    pub style: &'a TextStyle,
    /// Styled byte spans.
    pub spans: &'a [TextSpan],
    /// Wrap width, or `None` for a single line.
    pub width: Option<f32>,
    /// Base paragraph direction.
    pub base_direction: BaseDirection,
    /// Let an overlong word overflow instead of splitting it.
    pub whole_words: bool,
    /// Tab stop in pixels, or zero for canvas-defined tabs.
    pub tab_stop: f32,
}

/// Text shade used for grayscale glyph masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Shade {
    /// Luminance 0.
    #[default]
    Flat = 0,
    /// Luminance 1/4.
    Quarter = 1,
    /// Luminance 1/2.
    Half = 2,
    /// Luminance 3/4.
    ThreeQuarters = 3,
    /// White, the boldest antialiasing.
    Thick = 4,
}

/// Storage layout of a glyph mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlyphMaskFormat {
    /// One coverage byte per pixel.
    Alpha,
    /// Four premultiplied RGBA bytes per pixel.
    Color,
    /// Four bytes per pixel: red, green, blue coverage and a fourth byte.
    Subpixel,
}

/// A rasterized glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlyphMask {
    /// Left edge relative to the glyph origin.
    pub left: i32,
    /// Top edge relative to the baseline, positive down.
    pub top: i32,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Pixel storage.
    pub format: GlyphMaskFormat,
    /// Row-major pixels.
    pub pixels: Vec<u8>,
}

/// A glyph mask placed at a run-local pixel position.
pub struct JoinedGlyph<'a> {
    /// Rasterized glyph.
    pub mask: &'a GlyphMask,
    /// Left edge relative to the run's first pen, in device pixels.
    pub x: i32,
    /// Top edge relative to the run's baseline, in device pixels.
    pub y: i32,
}

/// Joins alpha glyph masks as cairo, and therefore Pango, composites a run.
///
/// Overlapping coverage is added before compositing and clamped to 255. Color
/// and subpixel masks are returned separately by their renderer: their
/// per-channel rules are not the gray coverage rule of `join.go`.
pub fn join_alpha_glyphs(glyphs: &[JoinedGlyph<'_>]) -> Option<GlyphMask> {
    let first = glyphs.first()?;
    if first.mask.format != GlyphMaskFormat::Alpha {
        return None;
    }
    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for glyph in glyphs {
        if glyph.mask.format != GlyphMaskFormat::Alpha || glyph.mask.is_empty() {
            continue;
        }
        left = left.min(glyph.x);
        top = top.min(glyph.y);
        right = right.max(glyph.x + glyph.mask.width as i32);
        bottom = bottom.max(glyph.y + glyph.mask.height as i32);
    }
    if left >= right || top >= bottom {
        return Some(GlyphMask::empty());
    }
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;
    let mut coverage = vec![0_u8; (width * height) as usize];
    for glyph in glyphs {
        if glyph.mask.format != GlyphMaskFormat::Alpha || glyph.mask.is_empty() {
            continue;
        }
        for row in 0..glyph.mask.height as i32 {
            for column in 0..glyph.mask.width as i32 {
                let source = (row * glyph.mask.width as i32 + column) as usize;
                let x = glyph.x - left + column;
                let y = glyph.y - top + row;
                let destination = (y * width as i32 + x) as usize;
                coverage[destination] = coverage[destination]
                    .saturating_add(glyph.mask.pixels[source]);
            }
        }
    }
    Some(GlyphMask {
        left,
        top,
        width,
        height,
        format: GlyphMaskFormat::Alpha,
        pixels: coverage,
    })
}

impl GlyphMask {
    /// An empty glyph.
    pub const fn empty() -> Self {
        Self {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            format: GlyphMaskFormat::Alpha,
            pixels: Vec::new(),
        }
    }

    /// Returns whether the mask has no pixels.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0 || self.pixels.is_empty()
    }
}

/// A glyph rasterization request.
pub struct GlyphRequest<'a> {
    /// Face that shaped the glyph.
    pub font: FontId,
    /// Engine glyph identity.
    pub glyph_id: u32,
    /// Device font size in pixels: the CSS font size times the device
    /// pixel ratio, in whole or quarter pixels. Not the DPR itself.
    pub size: f32,
    /// Subpixel pen offset in the range `0..1`.
    pub dx: f32,
    /// Gray shade of the text.
    pub shade: Shade,
    /// Ask for subpixel antialiasing.
    pub subpixel: bool,
    /// Cluster text, for engines whose glyphs are text drawn by a canvas.
    pub text: &'a str,
}

/// Discrete subpixel positions available to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionGrid {
    /// Number of horizontal positions within one pixel.
    pub count: u8,
    /// Whether a pen rounds to the nearest position.
    pub round: bool,
}

impl PositionGrid {
    /// One quantized position, used by canvas engines.
    pub const INTEGER: Self = Self {
        count: 1,
        round: true,
    };

    /// Snaps a subpixel offset to this grid.
    pub fn snap(self, dx: f32) -> f32 {
        let count = self.count.max(1) as f32;
        let value = dx.rem_euclid(1.0) * count;
        let snapped = if self.round {
            value.round()
        } else {
            value.floor()
        };
        snapped / count
    }

    /// Places a device-space pen on the grid, returning the whole-pixel
    /// origin and the subpixel offset to rasterize the glyph with. A grid
    /// of one whole pixel can round up past the pixel; the origin then
    /// moves with it, as mygo's text.System.place does.
    pub fn place(self, pen: f32) -> (f32, f32) {
        let origin = pen.floor();
        let dx = self.snap(pen - origin);
        if dx >= 1.0 {
            (origin + 1.0, 0.0)
        } else {
            (origin, dx)
        }
    }
}

/// One underline or strikethrough stroke.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecorStroke {
    /// Horizontal start, line-local.
    pub x: f32,
    /// Vertical center, baseline-relative.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Thickness.
    pub thickness: f32,
}

/// Request for a decoration's strokes.
pub struct DecorationRequest<'a> {
    /// Font whose metrics decorate the text.
    pub font: FontId,
    /// Baseline-relative start x.
    pub x: f32,
    /// Width covered by the decoration.
    pub width: f32,
    /// Whether the run is underlined.
    pub underline: bool,
    /// Whether the run is struck through.
    pub strike: bool,
    /// Run text, for engines with platform decoration APIs.
    pub text: &'a str,
}

/// Coverage correction shared by CPU and GPU compositors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextParams {
    /// Gamma ratios for the red, green and blue channels.
    pub gamma_ratios: [f32; 3],
    /// Coverage contrast.
    pub contrast: f32,
    /// Subpixel contrast.
    pub subpixel_contrast: f32,
}

impl Default for TextParams {
    fn default() -> Self {
        Self {
            gamma_ratios: [1.0; 3],
            contrast: 1.0,
            subpixel_contrast: 1.0,
        }
    }
}

/// Where a family list comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyScope {
    /// Families registered by the application.
    Application,
    /// Families installed on the system.
    System,
}

/// One font family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFamily {
    /// Family name.
    pub name: String,
    /// Whether every glyph has the same advance.
    pub monospaced: bool,
}

/// Font registration failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextEngineError {
    /// The browser requires a family name for an added face.
    #[error("a browser font requires a family name")]
    FamilyRequired,
    /// The platform rejected the font data or face.
    #[error("font registration failed: {0}")]
    Rejected(String),
    /// This engine cannot register fonts.
    #[error("font registration is unsupported by this engine")]
    Unsupported,
}

/// Platform text stack used by layout and glyph rasterization.
pub trait TextEngine {
    /// Returns this engine's stable identity.
    fn id(&self) -> EngineId;
    /// Returns a revision that changes with font registration and font loads.
    fn generation(&self) -> u64;
    /// Drops shape scratch space between layouts.
    fn reset_scratch(&mut self);

    /// Resolves a style to an engine font.
    fn font(&mut self, style: &TextStyle) -> Option<FontId>;
    /// Returns the metrics of a resolved font.
    fn metrics(&self, font: FontId) -> FontMetrics;

    /// Shapes and wraps one paragraph.
    fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph>;
    /// Rasterizes one glyph.
    fn glyph(&mut self, request: GlyphRequest<'_>) -> GlyphMask;
    /// Returns the available subpixel positions for a font.
    fn positions(&self, font: FontId, scale: f32, subpixel: bool) -> PositionGrid;
    /// Snaps a baseline to a device pixel.
    fn baseline(&self, y: f32) -> f32;
    /// Builds decoration strokes from the platform's metrics.
    fn decorate(&mut self, request: DecorationRequest<'_>) -> Vec<DecorStroke>;

    /// Whether the engine adds glyph coverage per run before compositing.
    fn joins_glyphs(&self) -> bool;
    /// Whether glyphs carry per-channel coverage for subpixel antialiasing.
    fn subpixel(&self) -> bool {
        false
    }
    /// Returns coverage-correction parameters.
    fn text_params(&self) -> TextParams;

    /// Registers an application font.
    fn register_font(
        &mut self,
        data: Arc<[u8]>,
        family: Option<&str>,
    ) -> Result<(), TextEngineError>;
    /// Lists font families.
    fn families(&mut self, scope: FamilyScope) -> Vec<FontFamily>;
}

/// Cache key for a shaped paragraph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShapeCacheKey {
    /// Engine that shaped it.
    pub engine: EngineId,
    /// Engine font-registry generation.
    pub generation: u64,
    /// Paragraph text.
    pub text: String,
    /// Style bits.
    pub style: u64,
    /// Span style bits.
    pub spans: Vec<(usize, usize, u64, u32)>,
    /// Wrap width bits.
    pub width: Option<u32>,
    /// Base direction.
    pub direction: BaseDirection,
    /// Whole-word wrapping.
    pub whole_words: bool,
    /// Tab-stop bits.
    pub tab_stop: u32,
}

/// Stable hash of a style for cache keys.
pub fn style_hash(style: &TextStyle) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    style.family.hash(&mut hasher);
    style.size.to_bits().hash(&mut hasher);
    style.weight.hash(&mut hasher);
    style.italic.hash(&mut hasher);
    style.mono.hash(&mut hasher);
    style.letter_spacing.to_bits().hash(&mut hasher);
    style.language.hash(&mut hasher);
    hasher.finish()
}

/// Portable engine built from the embedded rustybuzz/ab_glyph stack.
///
/// It is used by headless tests, deterministic goldens and Windows's existing
/// compatibility path until stage two lands the native engines.
pub struct PortableEngine {
    id: EngineId,
    generation: u64,
    stack: Option<Arc<FontStack>>,
    fonts: HashMap<FontId, ResolvedFont>,
    font_cache: HashMap<u64, FontId>,
    next_font: u64,
    registered: Vec<FontFamily>,
    scratch: usize,
}

struct ResolvedFont {
    face: Arc<FontFace>,
    size: f32,
}

impl Default for PortableEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PortableEngine {
    /// Builds an engine over the process-wide font stack.
    pub fn new() -> Self {
        static NEXT: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
        let next = NEXT.get_or_init(|| std::sync::atomic::AtomicU64::new(0x504f5254));
        let id = EngineId(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        Self {
            id,
            generation: 0,
            stack: default_font_stack(),
            fonts: HashMap::new(),
            font_cache: HashMap::new(),
            next_font: 1,
            registered: Vec::new(),
            scratch: 0,
        }
    }

    fn stack(&self) -> Option<&FontStack> {
        self.stack.as_deref()
    }

    fn font_for(&mut self, style: &TextStyle) -> Option<FontId> {
        let stack = self.stack()?;
        let face = stack.face_for('M', style.mono).unwrap_or_else(|| {
            stack.metrics_face(style.mono).clone()
        });
        let key = style_hash(style).rotate_left(17) ^ face.id();
        if let Some(font) = self.font_cache.get(&key) {
            return Some(*font);
        }
        let font = FontId(self.next_font.max(1));
        self.next_font = self.next_font.saturating_add(1);
        self.fonts.insert(
            font,
            ResolvedFont {
                face,
                size: style.size,
            },
        );
        self.font_cache.insert(key, font);
        Some(font)
    }

    fn layout_of(&self, text: &str, style: &TextStyle, width: Option<f32>) -> Option<Arc<TextLayout>> {
        let stack = self.stack()?;
        super::layout_text_with_stack(
            stack,
            text,
            style.size,
            width,
            crate::paint::TextAlignment::Start,
            style.mono,
        )
    }

    fn convert_layout(&mut self, layout: &TextLayout) -> ShapedParagraph {
        let mut lines = Vec::with_capacity(layout.lines.len());
        for (line_index, line) in layout.lines.iter().enumerate() {
            let mut runs = Vec::with_capacity(line.runs.len());
            let mut x = line.x_offset;
            for run in &line.runs {
                let font = FontId(run.font.id());
                let mut glyphs = Vec::with_capacity(run.glyphs.len());
                for glyph in &run.glyphs {
                    let start = run.start + glyph.cluster.min(run.text.len());
                    let end = next_cluster_boundary(&run.text, glyph.cluster, run.end - run.start)
                        .map(|relative| run.start + relative)
                        .unwrap_or(run.end);
                    glyphs.push(LayoutGlyph {
                        glyph_id: u32::from(glyph.glyph_id),
                        cluster: Some(start..end),
                        x: x + glyph.offset_x,
                        y: -glyph.offset_y,
                        advance: glyph.advance,
                        rtl: run.level % 2 == 1,
                        font,
                    });
                    x += glyph.advance;
                }
                runs.push(ShapedRun {
                    font,
                    level: run.level,
                    range: run.start..run.end,
                    glyphs,
                });
            }
            lines.push(ShapedLine {
                range: line.source_start..line.source_end,
                runs,
                width: line.width,
                x_offset: line.x_offset,
                carets: caret_stops_for_line(line),
            });
            let _ = line_index;
        }
        ShapedParagraph {
            lines,
            width: layout.width,
            height: layout.height,
            ascent: layout.ascent,
            line_height: layout.line_height,
            unsupported_glyphs: layout.unsupported_glyphs,
        }
    }
}

impl TextEngine for PortableEngine {
    fn id(&self) -> EngineId {
        self.id
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn reset_scratch(&mut self) {
        self.scratch = 0;
    }

    fn font(&mut self, style: &TextStyle) -> Option<FontId> {
        self.font_for(style)
    }

    fn metrics(&self, font: FontId) -> FontMetrics {
        let Some(resolved) = self.fonts.get(&font) else {
            return FontMetrics::approximate(14.0);
        };
        let face = &resolved.face;
        let size = resolved.size;
        FontMetrics {
            ascent: face.ascent(size),
            descent: face.descent(size),
            line_gap: 0.0,
            line_height: face.line_height(size),
            ..FontMetrics::approximate(size)
        }
    }

    fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph> {
        let layout = self.layout_of(request.text, request.style, request.width)?;
        Some(self.convert_layout(&layout))
    }

    fn glyph(&mut self, request: GlyphRequest<'_>) -> GlyphMask {
        let mut mask = GlyphMask::empty();
        if request.glyph_id == 0 {
            return mask;
        }
        let Some(resolved) = self.fonts.get(&request.font) else {
            return mask;
        };
        let bitmap = resolved
            .face
            .rasterize_glyph_id(request.glyph_id as u16, request.size);
        mask.left = bitmap.bearing_x;
        mask.top = bitmap.bearing_y;
        mask.width = bitmap.width;
        mask.height = bitmap.height;
        mask.format = GlyphMaskFormat::Alpha;
        mask.pixels = bitmap.coverage;
        mask
    }

    fn positions(&self, _font: FontId, _scale: f32, _subpixel: bool) -> PositionGrid {
        PositionGrid::INTEGER
    }

    fn baseline(&self, y: f32) -> f32 {
        y.round()
    }

    fn decorate(&mut self, request: DecorationRequest<'_>) -> Vec<DecorStroke> {
        let metrics = self.metrics(request.font);
        let mut strokes = Vec::new();
        if request.underline {
            strokes.push(DecorStroke {
                x: request.x,
                y: metrics.underline_top,
                width: request.width,
                thickness: metrics.underline_thickness,
            });
        }
        if request.strike {
            strokes.push(DecorStroke {
                x: request.x,
                y: metrics.strike_top,
                width: request.width,
                thickness: metrics.strike_thickness,
            });
        }
        strokes
    }

    fn joins_glyphs(&self) -> bool {
        false
    }

    fn text_params(&self) -> TextParams {
        TextParams::default()
    }

    fn register_font(
        &mut self,
        data: Arc<[u8]>,
        family: Option<&str>,
    ) -> Result<(), TextEngineError> {
        let face = FontRegistry::load_bytes(data.to_vec())
            .map_err(|error| TextEngineError::Rejected(error.to_string()))?;
        let font = FontId(self.next_font.max(1));
        self.next_font = self.next_font.saturating_add(1);
        self.fonts.insert(
            font,
            ResolvedFont {
                face: Arc::new(face),
                size: 14.0,
            },
        );
        if let Some(family) = family {
            self.registered.push(FontFamily {
                name: family.to_owned(),
                monospaced: false,
            });
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        Ok(())
    }

    fn families(&mut self, scope: FamilyScope) -> Vec<FontFamily> {
        match scope {
            FamilyScope::Application => self.registered.clone(),
            FamilyScope::System => Vec::new(),
        }
    }
}

fn next_cluster_boundary(text: &str, start: usize, limit: usize) -> Option<usize> {
    if start >= limit {
        return None;
    }
    let mut boundaries = Vec::new();
    use unicode_segmentation::UnicodeSegmentation;
    boundaries.extend(text[..limit].grapheme_indices(true).map(|(offset, _)| offset));
    boundaries.push(limit);
    boundaries.into_iter().find(|offset| *offset > start)
}

fn caret_stops_for_line(line: &super::LayoutLine) -> Vec<CaretStop> {
    let mut stops = Vec::new();
    for (left, right, start, end) in line.visual_glyph_intervals() {
        stops.push(CaretStop {
            offset: start,
            affinity: Affinity::Downstream,
            x: left,
        });
        stops.push(CaretStop {
            offset: end,
            affinity: Affinity::Upstream,
            x: right,
        });
    }
    stops.push(CaretStop {
        offset: line.source_end,
        affinity: Affinity::Upstream,
        x: line.x_offset + line.width,
    });
    stops
}

impl fmt::Debug for dyn TextEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextEngine")
            .field("id", &self.id())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(left: i32, top: i32, width: u32, height: u32, pixels: Vec<u8>) -> GlyphMask {
        GlyphMask {
            left,
            top,
            width,
            height,
            format: GlyphMaskFormat::Alpha,
            pixels,
        }
    }

    #[test]
    fn joined_glyphs_add_overlapping_coverage_and_clamp() {
        let first = alpha(0, 0, 2, 1, vec![200, 10]);
        let second = alpha(0, 0, 2, 1, vec![100, 50]);
        let joined = join_alpha_glyphs(&[
            JoinedGlyph { mask: &first, x: 0, y: 0 },
            JoinedGlyph { mask: &second, x: 1, y: 0 },
        ])
        .expect("alpha join");
        assert_eq!((joined.left, joined.top), (0, 0));
        assert_eq!((joined.width, joined.height), (3, 1));
        assert_eq!(joined.pixels, vec![200, 110, 50]);
    }

    #[test]
    fn joined_glyphs_clamp_coverage_at_255() {
        let first = alpha(0, 0, 1, 1, vec![200]);
        let second = alpha(0, 0, 1, 1, vec![100]);
        let joined = join_alpha_glyphs(&[
            JoinedGlyph { mask: &first, x: 10, y: 4 },
            JoinedGlyph { mask: &second, x: 10, y: 4 },
        ])
        .expect("alpha join");
        assert_eq!((joined.left, joined.top), (10, 4));
        assert_eq!(joined.pixels, vec![255]);
    }

    #[test]
    fn joined_color_glyphs_keep_the_per_glyph_path() {
        let color = GlyphMask {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            format: GlyphMaskFormat::Color,
            pixels: vec![1, 2, 3, 255],
        };
        assert!(join_alpha_glyphs(&[JoinedGlyph { mask: &color, x: 0, y: 0 }]).is_none());
    }

    #[test]
    fn glyph_placement_rounds_whole_pixel_grids_with_carry() {
        assert_eq!(PositionGrid::INTEGER.place(10.4), (10.0, 0.0));
        assert_eq!(PositionGrid::INTEGER.place(10.5), (11.0, 0.0));
        let quarter = PositionGrid {
            count: 4,
            round: false,
        };
        assert_eq!(quarter.place(10.24), (10.0, 0.0));
        assert_eq!(quarter.place(10.26), (10.0, 0.25));
        assert_eq!(quarter.place(10.99), (10.0, 0.75));
    }
}

