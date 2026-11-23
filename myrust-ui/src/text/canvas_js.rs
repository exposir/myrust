//! Browser canvas text engine.
//!
//! Canvas has no glyph API: a grapheme cluster is the glyph, measured inside
//! its word so kerning survives, then drawn alone and read back into the
//! atlas. This is the browser counterpart of `internal/text/canvas_js.go`.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use unicode_segmentation::UnicodeSegmentation;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    FontFace, FontFaceSet, OffscreenCanvas, OffscreenCanvasRenderingContext2d, TextMetrics,
};

use super::engine::{
    style_hash, Affinity, CaretStop, DecorStroke, DecorationRequest, EngineId,
    FamilyScope, FontFamily, FontId, FontMetrics, GlyphMask, GlyphMaskFormat, GlyphRequest,
    LayoutGlyph, PositionGrid, ShapedLine, ShapedParagraph, ShapedRun, ShapeRequest,
    TextEngine, TextEngineError, TextParams, TextStyle,
};

const MAX_GLYPH: u32 = 2048;
const SHADE_GRAY: [u8; 5] = [0, 137, 188, 225, 255];

static FONT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_ENGINE: AtomicU64 = AtomicU64::new(0x43414e56);

#[derive(Debug, Clone)]
struct CanvasFont {
    style: TextStyle,
    metrics: FontMetrics,
}

/// The canvas engine's scratch surface, fonts and glyph-text table.
pub struct CanvasEngine {
    id: EngineId,
    generation: u64,
    canvas: OffscreenCanvas,
    context: OffscreenCanvasRenderingContext2d,
    width: u32,
    height: u32,
    current_font: String,
    current_fill: String,
    fonts: HashMap<FontId, CanvasFont>,
    font_cache: HashMap<u64, FontId>,
    glyph_texts: Vec<String>,
    glyph_ids: HashMap<String, u32>,
    app_families: Vec<String>,
    next_font: u64,
}

impl CanvasEngine {
    /// Creates an OffscreenCanvas-backed engine.
    pub fn new() -> Result<Self, JsValue> {
        let canvas = OffscreenCanvas::new(64, 64)?;
        let options = js_sys::Object::new();
        js_sys::Reflect::set(
            &options,
            &JsValue::from_str("willReadFrequently"),
            &JsValue::from_bool(true),
        )?;
        let context = canvas
            .get_context_with_context_options("2d", &options)?
            .ok_or_else(|| JsValue::from_str("OffscreenCanvas has no 2D context"))?
            .dyn_into::<OffscreenCanvasRenderingContext2d>()?;
        context.set_text_baseline("alphabetic");
        context.set_text_align("left");
        context.set_fill_style_str("#ffffff");
        Ok(Self {
            id: EngineId(NEXT_ENGINE.fetch_add(1, Ordering::Relaxed)),
            generation: FONT_GENERATION.load(Ordering::Relaxed),
            canvas,
            context,
            width: 64,
            height: 64,
            current_font: String::new(),
            current_fill: "#ffffff".to_owned(),
            fonts: HashMap::new(),
            font_cache: HashMap::new(),
            glyph_texts: vec![String::new()],
            glyph_ids: HashMap::from([(String::new(), 0)]),
            app_families: Vec::new(),
            next_font: 1,
        })
    }

    fn css_family(family: Option<&str>) -> String {
        match family.map(str::to_ascii_lowercase).as_deref() {
            Some("system-ui") | None => {
                "system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", Arial, \"Noto Sans\", sans-serif, \"Apple Color Emoji\", \"Segoe UI Emoji\"".to_owned()
            }
            Some("sans-serif") => "sans-serif".to_owned(),
            Some("serif") => "serif".to_owned(),
            Some("monospace") => {
                "ui-monospace, SFMono-Regular, Menlo, Consolas, \"Liberation Mono\", monospace".to_owned()
            }
            Some(_) => family
                .map(|name| format!("\"{}\"", name.replace('"', "\\\"")))
                .unwrap_or_else(|| "sans-serif".to_owned()),
        }
    }

    fn css_font(style: &TextStyle) -> String {
        Self::css_font_at(style, style.size.max(1.0))
    }

    fn css_font_at(style: &TextStyle, size: f32) -> String {
        format!(
            "{} {} {}px {}",
            if style.italic { "italic" } else { "normal" },
            style.weight.max(1),
            size.max(1.0),
            Self::css_family(style.family.as_deref())
        )
    }

    fn set_font(&mut self, css: &str) {
        if self.current_font != css {
            self.current_font.clear();
            self.current_font.push_str(css);
            self.context.set_font(css);
        }
    }

    fn metrics_of(&mut self, style: &TextStyle) -> FontMetrics {
        let css = Self::css_font(style);
        self.set_font(&css);
        let metrics = self
            .context
            .measure_text("Hg")
            .unwrap_or_else(|_| unreachable!("canvas measureText fails only on a detached context"));
        let size = style.size.max(1.0);
        let ascent = positive(TextMetrics::font_bounding_box_ascent(&metrics), size * 0.9);
        let descent = positive(TextMetrics::font_bounding_box_descent(&metrics), size * 0.25);
        let x_height = self
            .context
            .measure_text("x")
            .ok()
            .map(|metrics| positive(TextMetrics::actual_bounding_box_ascent(&metrics), size * 0.5))
            .unwrap_or(size * 0.5);
        let thick = (size / 14.0).max(1.0);
        FontMetrics {
            ascent,
            descent,
            line_gap: 0.0,
            line_height: size + 3.0,
            underline_top: -size / 10.0,
            underline_thickness: thick,
            strike_top: x_height / 2.0 + thick / 2.0,
            strike_thickness: thick,
            shaded: true,
            thin: false,
            thickens: true,
            color: false,
        }
    }

    fn font_for(&mut self, style: &TextStyle) -> FontId {
        let key = style_hash(style);
        if let Some(font) = self.font_cache.get(&key) {
            return *font;
        }
        let font = FontId(self.next_font.max(1));
        self.next_font = self.next_font.saturating_add(1);
        let metrics = self.metrics_of(style);
        self.fonts.insert(
            font,
            CanvasFont {
                style: style.clone(),
                metrics,
            },
        );
        self.font_cache.insert(key, font);
        font
    }

    fn measure(&mut self, css: &str, text: &str) -> f32 {
        self.set_font(css);
        self.context
            .measure_text(text)
            .map(|metrics| TextMetrics::width(&metrics) as f32)
            .unwrap_or(0.0)
            .max(0.0)
    }

    fn glyph_id(&mut self, text: &str) -> u32 {
        if let Some(id) = self.glyph_ids.get(text) {
            return *id;
        }
        let id = self.glyph_texts.len() as u32;
        self.glyph_texts.push(text.to_owned());
        self.glyph_ids.insert(text.to_owned(), id);
        id
    }

    fn cluster_chunks(
        &mut self,
        text: &str,
        style: &TextStyle,
    ) -> Vec<(usize, usize, String, f32)> {
        let css = Self::css_font(style);
        let mut chunks = Vec::new();
        let mut word_start = None;
        let mut word_end = 0;
        let flush = |start: usize,
                         end: usize,
                         engine: &mut Self,
                         chunks: &mut Vec<(usize, usize, String, f32)>| {
            if start >= end {
                return;
            }
            let word = &text[start..end];
            let mut bounds: Vec<usize> = word.grapheme_indices(true).map(|(at, _)| at).collect();
            bounds.push(word.len());
            if is_complex(word) {
                let width = engine.measure(&css, word);
                chunks.push((start, end, word.to_owned(), width));
                return;
            }
            let mut previous = 0.0;
            for pair in bounds.windows(2) {
                let (from, to) = (pair[0], pair[1]);
                let prefix = engine.measure(&css, &word[..to]);
                chunks.push((
                    start + from,
                    start + to,
                    word[from..to].to_owned(),
                    (prefix - previous).max(0.0),
                ));
                previous = prefix;
            }
        };
        for (offset, grapheme) in text.grapheme_indices(true) {
            let end = offset + grapheme.len();
            if grapheme.chars().all(char::is_whitespace) {
                if let Some(start) = word_start.take() {
                    flush(start, word_end, self, &mut chunks);
                }
                let width = self.measure(&css, grapheme);
                chunks.push((offset, end, grapheme.to_owned(), width));
            } else {
                if word_start.is_none() {
                    word_start = Some(offset);
                }
                word_end = end;
            }
        }
        if let Some(start) = word_start {
            flush(start, word_end, self, &mut chunks);
        }
        let mut pen = 0.0;
        let spacing = style.letter_spacing.max(0.0);
        for chunk in &mut chunks {
            if pen > 0.0 {
                chunk.3 += spacing;
            }
            pen += chunk.3;
        }
        chunks
    }
}

impl TextEngine for CanvasEngine {
    fn id(&self) -> EngineId {
        self.id
    }

    fn generation(&self) -> u64 {
        self.generation.max(FONT_GENERATION.load(Ordering::Relaxed))
    }

    fn reset_scratch(&mut self) {}

    fn font(&mut self, style: &TextStyle) -> Option<FontId> {
        Some(self.font_for(style))
    }

    fn metrics(&self, font: FontId) -> FontMetrics {
        self.fonts
            .get(&font)
            .map(|font| font.metrics)
            .unwrap_or_else(|| FontMetrics::approximate(14.0))
    }

    fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph> {
        let style = request
            .spans
            .first()
            .map(|span| &span.style)
            .unwrap_or(request.style);
        let font = self.font_for(style);
        let metrics = self.metrics(font);
        let layout = super::layout_text_shaped(
            request.text,
            style.size,
            request.width,
            crate::paint::TextAlignment::Start,
            style.mono,
        )?;
        let mut lines = Vec::with_capacity(layout.lines.len());
        for line in &layout.lines {
            let mut runs = Vec::with_capacity(line.runs.len());
            let mut x = line.x_offset;
            for run in &line.runs {
                let chunks = self.cluster_chunks(&run_text_owned(run), style);
                let rtl = run.level % 2 == 1;
                let mut ordered = chunks;
                if rtl {
                    ordered.reverse();
                }
                let mut glyphs = Vec::with_capacity(ordered.len());
                let run_width: f32 = ordered.iter().map(|chunk| chunk.3).sum();
                let mut pen = x;
                for (start, end, text, advance) in ordered {
                    let glyph_id = self.glyph_id(&text);
                    glyphs.push(LayoutGlyph {
                        glyph_id,
                        cluster: Some(
                            line.source_start + run.start + start
                                ..line.source_start + run.start + end,
                        ),
                        x: pen,
                        y: 0.0,
                        advance,
                        rtl,
                        font,
                    });
                    pen += advance;
                }
                let width = if rtl { run_width } else { pen - x };
                x += width;
                runs.push(ShapedRun {
                    font,
                    level: run.level,
                    range: run.start..run.end,
                    glyphs,
                });
            }
            let width = (x - line.x_offset).max(0.0);
            let mut carets = Vec::new();
            for run in &runs {
                for glyph in &run.glyphs {
                    if let Some(cluster) = glyph.cluster.clone() {
                        carets.push(CaretStop {
                            offset: cluster.start,
                            affinity: Affinity::Downstream,
                            x: glyph.x,
                        });
                        carets.push(CaretStop {
                            offset: cluster.end,
                            affinity: Affinity::Upstream,
                            x: glyph.x + glyph.advance,
                        });
                    }
                }
            }
            carets.sort_by(|left, right| left.x.total_cmp(&right.x));
            lines.push(ShapedLine {
                range: line.source_start..line.source_end,
                runs,
                width,
                x_offset: line.x_offset,
                carets,
            });
        }
        Some(ShapedParagraph {
            lines,
            width: layout.width,
            height: layout.height,
            ascent: metrics.ascent,
            line_height: metrics.line_height,
            unsupported_glyphs: layout.unsupported_glyphs,
        })
    }

    fn glyph(&mut self, request: GlyphRequest<'_>) -> GlyphMask {
        let Some(font) = self.fonts.get(&request.font).cloned() else {
            return GlyphMask::empty();
        };
        if request.text.trim().is_empty() || request.glyph_id == 0 {
            return GlyphMask::empty();
        }
        let size = request.size.max(1.0);
        let css = Self::css_font_at(&font.style, size);
        self.set_font(&css);
        let metrics = match self.context.measure_text(request.text) {
            Ok(metrics) => metrics,
            Err(_) => return GlyphMask::empty(),
        };
        let left_metric = TextMetrics::actual_bounding_box_left(&metrics) as f32;
        let right_metric = TextMetrics::actual_bounding_box_right(&metrics) as f32;
        let ascent = TextMetrics::actual_bounding_box_ascent(&metrics) as f32;
        let descent = TextMetrics::actual_bounding_box_descent(&metrics) as f32;
        let pad = 1.0_f32;
        let left = (-left_metric + request.dx).floor() as i32 - pad as i32;
        let right = (right_metric + request.dx).ceil() as i32 + pad as i32;
        let top = (-ascent).floor() as i32 - pad as i32;
        let bottom = descent.ceil() as i32 + pad as i32;
        let width = right.saturating_sub(left) as u32;
        let height = bottom.saturating_sub(top) as u32;
        if width <= 2 || height <= 2 || width > MAX_GLYPH || height > MAX_GLYPH {
            return GlyphMask::empty();
        }
        if width > self.width || height > self.height {
            self.width = self.width.max(width);
            self.height = self.height.max(height);
            self.canvas.set_width(self.width);
            self.canvas.set_height(self.height);
            self.current_font.clear();
            self.current_fill.clear();
            self.context.set_text_baseline("alphabetic");
            self.context.set_text_align("left");
            self.set_font(&css);
        }
        let gray = SHADE_GRAY[(request.shade as usize).min(SHADE_GRAY.len() - 1)];
        let fill = format!("rgb({gray},{gray},{gray})");
        if self.current_fill != fill {
            self.current_fill.clone_from(&fill);
            self.context.set_fill_style_str(&fill);
        }
        self.context.clear_rect(0.0, 0.0, width as f64, height as f64);
        let _ = self.context.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        let _ = self.context.fill_text(
            request.text,
            (request.dx - left as f32) as f64,
            (-top as f32) as f64,
        );
        let _ = self.context.reset_transform();
        let Ok(data) = self.context.get_image_data(0.0, 0.0, width as f64, height as f64) else {
            return GlyphMask::empty();
        };
        let rgba = data.data().0;
        let (x0, y0, x1, y1) = ink_bounds(&rgba, width, height);
        if x0 >= x1 || y0 >= y1 {
            return GlyphMask::empty();
        }
        let cw = x1 - x0;
        let ch = y1 - y0;
        let mut cropped = vec![0_u8; (cw * ch * 4) as usize];
        for row in 0..ch {
            let source = ((y0 + row) * width + x0) as usize * 4;
            let destination = row as usize * cw as usize * 4;
            cropped[destination..destination + cw as usize * 4]
                .copy_from_slice(&rgba[source..source + cw as usize * 4]);
        }
        let color = cropped
            .chunks_exact(4)
            .any(|pixel| pixel[3] > 32 && far_from_gray(pixel, gray));
        let mut pixels = if color {
            cropped
        } else {
            cropped.chunks_exact(4).map(|pixel| pixel[3]).collect()
        };
        if color {
            for pixel in pixels.chunks_exact_mut(4) {
                let alpha = u16::from(pixel[3]);
                pixel[0] = ((u16::from(pixel[0]) * alpha + 127) / 255) as u8;
                pixel[1] = ((u16::from(pixel[1]) * alpha + 127) / 255) as u8;
                pixel[2] = ((u16::from(pixel[2]) * alpha + 127) / 255) as u8;
            }
        }
        GlyphMask {
            left: left + x0 as i32,
            top: top + y0 as i32,
            width: cw,
            height: ch,
            format: if color {
                GlyphMaskFormat::Color
            } else {
                GlyphMaskFormat::Alpha
            },
            pixels,
        }
    }

    fn positions(&self, _font: FontId, _scale: f32, _subpixel: bool) -> PositionGrid {
        // Chrome's canvases place text on quarter-pixel positions, the
        // nearest to the pen: mygo's canvas engine (clusters.go) does the
        // same instead of snapping every cluster to a whole pixel.
        PositionGrid { count: 4, round: true }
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
        let family = family.ok_or(TextEngineError::FamilyRequired)?;
        let face = FontFace::new_with_u8_array(family, &data)
            .map_err(|error| TextEngineError::Rejected(format!("{error:?}")))?;
        let fonts = document_fonts().ok_or_else(|| {
            TextEngineError::Rejected("document.fonts is unavailable".to_owned())
        })?;
        fonts
            .add(&face)
            .map_err(|error| TextEngineError::Rejected(format!("{error:?}")))?;
        let loaded = face
            .load()
            .map_err(|error| TextEngineError::Rejected(format!("{error:?}")))?;
        wasm_bindgen_futures::spawn_local(async move {
            if wasm_bindgen_futures::JsFuture::from(loaded).await.is_ok() {
                FONT_GENERATION.fetch_add(1, Ordering::Relaxed);
            }
        });
        self.app_families.push(family.to_owned());
        self.font_cache.clear();
        self.current_font.clear();
        self.generation = FONT_GENERATION.load(Ordering::Relaxed);
        Ok(())
    }

    fn families(&mut self, scope: FamilyScope) -> Vec<FontFamily> {
        match scope {
            FamilyScope::Application => {
                let names = self.app_families.clone();
                names
                    .into_iter()
                    .map(|name| {
                        let css = format!("100px \"{}\"", name.replace('"', "\\\""));
                        self.set_font(&css);
                        let i = self.measure(&css, "i");
                        let w = self.measure(&css, "W");
                        FontFamily {
                            name,
                            monospaced: (i - w).abs() < 0.01,
                        }
                    })
                    .collect()
            }
            FamilyScope::System => Vec::new(),
        }
    }
}

fn positive(value: f64, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value as f32
    } else {
        fallback
    }
}

fn run_text_owned(run: &super::LayoutRun) -> String {
    run.text.clone()
}

fn is_complex(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(
            character as u32,
            0x0590..=0x08ff
                | 0x0900..=0x0dff
                | 0x0e00..=0x0eff
                | 0x1000..=0x109f
                | 0x1780..=0x17ff
                | 0xa980..=0xa9df
        )
    })
}

fn far_from_gray(pixel: &[u8], gray: u8) -> bool {
    let gray = i32::from(gray);
    [pixel[0], pixel[1], pixel[2]]
        .into_iter()
        .any(|channel| (i32::from(channel) - gray).abs() > 32)
}

fn ink_bounds(rgba: &[u8], width: u32, height: u32) -> (u32, u32, u32, u32) {
    let mut x0 = width;
    let mut y0 = height;
    let mut x1 = 0;
    let mut y1 = 0;
    for y in 0..height {
        for x in 0..width {
            let alpha = rgba[((y * width + x) * 4 + 3) as usize];
            if alpha != 0 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    (x0, y0, x1, y1)
}

fn document_fonts() -> Option<FontFaceSet> {
    web_sys::window()?
        .document()?
        .dyn_into::<web_sys::Document>()
        .ok()?
        .fonts()
        .dyn_into::<FontFaceSet>()
        .ok()
}

