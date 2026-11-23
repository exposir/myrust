//! CoreText text engine for macOS.
//!
//! Core Text owns descriptor matching, fallback, bidi and line breaking;
//! Core Graphics rasterizes glyphs into the alpha or premultiplied RGBA
//! masks consumed by the CPU rasterizer and every GPU backend. The shared
//! layout contract stays in `engine.rs`, exactly as it does for Pango and
//! the canvas engine.

use std::{
    collections::HashMap,
    ptr::NonNull,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use objc2_app_kit::NSFont;
use objc2_core_foundation::{
    CFArray, CFAttributedString, CFDictionary, CFIndex, CFMutableAttributedString, CFNumber,
    CFRetained, CFString, CFType, CGFloat, CGPoint, CGSize, Type, CFRange,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    CGGlyph,
};
use objc2_core_text::{
    kCTFontAttributeName, kCTFontCascadeListAttribute, kCTFontFamilyNameAttribute,
    kCTFontSymbolicTrait, kCTFontTraitsAttribute, kCTFontWeightTrait, kCTKernAttributeName,
    kCTLanguageAttributeName, kCTParagraphStyleAttributeName, CTFont, CTFontDescriptor,
    CTFontManagerCopyAvailableFontFamilyNames, CTFontManagerCreateFontDescriptorsFromData,
    CTFontOrientation, CTFontSymbolicTraits, CTLine, CTParagraphStyle,
    CTParagraphStyleSetting, CTParagraphStyleSpecifier, CTRun, CTRunStatus, CTTypesetter,
    CTWritingDirection,
};

use super::engine::{
    style_hash, Affinity, BaseDirection, CaretStop, DecorStroke, DecorationRequest, EngineId,
    FamilyScope, FontFamily, FontId, FontMetrics, GlyphMask, GlyphMaskFormat, GlyphRequest,
    LayoutGlyph, PositionGrid, ShapedLine, ShapedParagraph, ShapedRun, ShapeRequest, TextEngine,
    TextEngineError, TextParams, TextStyle,
};

const MAX_GLYPH: i32 = 2048;

static NEXT_ENGINE: AtomicU64 = AtomicU64::new(0x4354_4558_5400_0001);

/// Core Text engine used by the native macOS renderers.
pub struct CoreTextEngine {
    id: EngineId,
    generation: u64,
    fonts: HashMap<FontId, CoreFont>,
    native_fonts: HashMap<usize, FontId>,
    font_cache: HashMap<u64, FontId>,
    next_font: u64,
    registered: HashMap<String, Vec<RegisteredFace>>,
    registered_families: Vec<FontFamily>,
}

struct CoreFont {
    font: CFRetained<CTFont>,
    size: f32,
    metrics: FontMetrics,
}

#[derive(Clone)]
struct RegisteredFace {
    descriptor: CFRetained<CTFontDescriptor>,
    weight: f64,
    italic: bool,
}

impl Default for CoreTextEngine {
    fn default() -> Self {
        Self::new().expect("CoreText is available on macOS")
    }
}

impl CoreTextEngine {
    /// Creates an engine over the process-wide Core Text font system.
    pub fn new() -> Result<Self, TextEngineError> {
        Ok(Self {
            id: EngineId(NEXT_ENGINE.fetch_add(1, Ordering::Relaxed)),
            generation: 0,
            fonts: HashMap::new(),
            native_fonts: HashMap::new(),
            font_cache: HashMap::new(),
            next_font: 1,
            registered: HashMap::new(),
            registered_families: Vec::new(),
        })
    }

    fn font_for(&mut self, style: &TextStyle) -> Option<FontId> {
        let key = style_hash(style);
        if let Some(font) = self.font_cache.get(&key) {
            return Some(*font);
        }
        let font = self.create_font(style)?;
        let id = self.intern_font(font, style.size);
        self.font_cache.insert(key, id);
        Some(id)
    }

    fn intern_font(&mut self, font: CFRetained<CTFont>, size: f32) -> FontId {
        let native = CFRetained::as_ptr(&font).as_ptr() as usize;
        if let Some(id) = self.native_fonts.get(&native) {
            return *id;
        }
        if self.fonts.len() >= 256 {
            self.fonts.clear();
            self.native_fonts.clear();
        }
        let metrics = coretext_metrics(&font, size);
        let id = FontId(self.next_font.max(1));
        self.next_font = self.next_font.saturating_add(1);
        self.native_fonts.insert(native, id);
        self.fonts.insert(id, CoreFont { font, size, metrics });
        id
    }

    fn create_font(&mut self, style: &TextStyle) -> Option<CFRetained<CTFont>> {
        let size = style.size.max(1.0);
        let families = family_list(style);
        let mut chosen = None;
        let mut chosen_index = 0usize;
        for (index, family) in families.iter().enumerate() {
            let font = match generic_family(family) {
                Some(GenericFamily::SystemUi) | Some(GenericFamily::SansSerif) => {
                    system_font(size, style.weight, style.italic, false)
                }
                Some(GenericFamily::Monospace) => {
                    system_font(size, style.weight, style.italic, true)
                }
                Some(GenericFamily::Serif) => ["Times New Roman", "Times", "Georgia"]
                    .into_iter()
                    .find_map(|name| named_font(name, size, style.weight, style.italic)),
                None => self
                    .registered_font(family, size, style.weight, style.italic)
                    .or_else(|| named_font(family, size, style.weight, style.italic)),
            };
            if let Some(font) = font {
                chosen = Some(font);
                chosen_index = index;
                break;
            }
        }
        let mut font = chosen
            .or_else(|| system_font(size, style.weight, style.italic, false))?;
        let remaining = &families[chosen_index.saturating_add(1)..];
        if !remaining.is_empty() {
            if let Some(cascade) = self.cascade_descriptors(remaining, style) {
                let key = unsafe { kCTFontCascadeListAttribute };
                let values = [cascade.as_ref() as &CFType];
                let attributes = CFDictionary::<CFString, CFType>::from_slices(&[key], &values);
                let descriptor = unsafe {
                    font.font_descriptor().copy_with_attributes(attributes.as_opaque())
                };
                let with_cascade = unsafe {
                    CTFont::with_font_descriptor(&descriptor, size.into(), std::ptr::null())
                };
                font = with_cascade;
            }
        }
        Some(font)
    }

    fn registered_font(
        &self,
        family: &str,
        size: f32,
        weight: u16,
        italic: bool,
    ) -> Option<CFRetained<CTFont>> {
        let key = family.to_lowercase();
        let faces = self.registered.get(&key)?;
        let requested = ns_weight(weight);
        let face = faces
            .iter()
            .filter(|face| face.italic == italic)
            .min_by(|left, right| {
                (left.weight - requested)
                    .abs()
                    .total_cmp(&(right.weight - requested).abs())
            })
            .or_else(|| faces.first())?;
        let font = unsafe {
            CTFont::with_font_descriptor(&face.descriptor, size.into(), std::ptr::null())
        };
        if italic && !face.italic {
            let italicised = unsafe {
                font.copy_with_symbolic_traits(
                    0.0,
                    std::ptr::null(),
                    CTFontSymbolicTraits::TraitItalic,
                    CTFontSymbolicTraits::TraitItalic,
                )
            };
            if let Some(italicised) = italicised {
                return Some(italicised);
            }
        }
        Some(font)
    }

    fn cascade_descriptors(
        &self,
        families: &[String],
        style: &TextStyle,
    ) -> Option<CFRetained<CFArray<CTFontDescriptor>>> {
        let descriptors: Vec<CFRetained<CTFontDescriptor>> = families
            .iter()
            .filter(|family| generic_family(family).is_none())
            .filter_map(|family| {
                self.registered
                    .get(&family.to_lowercase())
                    .and_then(|faces| faces.first().map(|face| face.descriptor.clone()))
                    .or_else(|| descriptor_for_family(family, style.weight, style.italic))
            })
            .collect();
        if descriptors.is_empty() {
            None
        } else {
            Some(CFArray::from_retained_objects(&descriptors))
        }
    }

    fn paragraph_style(&self, request: &ShapeRequest<'_>) -> CFRetained<CTParagraphStyle> {
        let direction = match request.base_direction {
            BaseDirection::Auto => CTWritingDirection::Natural,
            BaseDirection::LeftToRight => CTWritingDirection::LeftToRight,
            BaseDirection::RightToLeft => CTWritingDirection::RightToLeft,
        };
        let direction = direction.0;
        let mut settings = Vec::with_capacity(2);
        settings.push(CTParagraphStyleSetting {
            spec: CTParagraphStyleSpecifier::BaseWritingDirection,
            valueSize: std::mem::size_of_val(&direction),
            value: NonNull::from(&direction).cast(),
        });
        let tab = request.tab_stop.max(0.0) as CGFloat;
        if tab > 0.0 {
            settings.push(CTParagraphStyleSetting {
                spec: CTParagraphStyleSpecifier::DefaultTabInterval,
                valueSize: std::mem::size_of_val(&tab),
                value: NonNull::from(&tab).cast(),
            });
        }
        unsafe { CTParagraphStyle::new(settings.as_ptr(), settings.len()) }
    }

    fn attributed_string(&mut self, request: &ShapeRequest<'_>) -> Option<CFRetained<CFAttributedString>> {
        let text = CFString::from_str(request.text);
        let string = CFMutableAttributedString::new(None, 0)?;
        unsafe {
            CFMutableAttributedString::replace_string(
                Some(&string),
                CFRange { location: 0, length: 0 },
                Some(&text),
            );
        }
        let paragraph = self.paragraph_style(request);
        let base_font = self.create_font(request.style)?;
        let base_font_id = self.intern_font(base_font.clone(), request.style.size);
        let full = CFRange {
            location: 0,
            length: request.text.encode_utf16().count() as CFIndex,
        };
        unsafe {
            set_font_attribute(&string, full, &base_font);
            set_paragraph_attribute(&string, full, paragraph.as_ref());
            set_style_attributes(&string, full, request.style);
        }
        for span in request.spans {
            let start = byte_to_utf16(request.text, span.start) as CFIndex;
            let end = byte_to_utf16(request.text, span.end) as CFIndex;
            if start >= end {
                continue;
            }
            let font = self.create_font(&span.style)?;
            let _ = self.intern_font(font.clone(), span.style.size);
            let range = CFRange {
                location: start,
                length: end - start,
            };
            unsafe {
                set_font_attribute(&string, range, &font);
                set_style_attributes(&string, range, &span.style);
            }
        }
        let _ = base_font_id;
        unsafe { CFRetained::cast_unchecked::<CFAttributedString>(string) }.into()
    }
}

impl TextEngine for CoreTextEngine {
    fn id(&self) -> EngineId {
        self.id
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn reset_scratch(&mut self) {}

    fn font(&mut self, style: &TextStyle) -> Option<FontId> {
        self.font_for(style)
    }

    fn metrics(&self, font: FontId) -> FontMetrics {
        self.fonts
            .get(&font)
            .map(|font| font.metrics)
            .unwrap_or_else(|| FontMetrics::approximate(14.0))
    }

    fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph> {
        if request.text.is_empty() {
            return None;
        }
        let attributed = self.attributed_string(&request)?;
        let typesetter = unsafe { CTTypesetter::with_attributed_string(&attributed) };
        let utf16 = request.text.encode_utf16().count() as CFIndex;
        let mut lines = Vec::new();
        let mut width = 0.0_f32;
        let mut ascent = 0.0_f32;
        let mut descent = 0.0_f32;
        let mut line_height = 0.0_f32;
        let mut unsupported = 0usize;
        let mut start = 0 as CFIndex;
        while start < utf16 {
            let count = if let Some(wrap) = request.width.filter(|width| *width > 0.0) {
                unsafe {
                    typesetter
                        .suggest_line_break(start, f64::from(wrap) + 1.0 / 1024.0)
                        .max(1)
                }
            } else {
                utf16 - start
            };
            let count = count.min(utf16 - start);
            let line = unsafe {
                typesetter.line(CFRange {
                    location: start,
                    length: count,
                })
            };
            let shaped = self.shape_line(request.text, &line, request.style);
            width = width.max(shaped.0.width);
            ascent = ascent.max(shaped.1);
            descent = descent.max(shaped.2);
            unsupported += shaped
                .0
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter())
                .filter(|glyph| glyph.glyph_id == 0)
                .count();
            let primary_height = shaped
                .0
                .runs
                .first()
                .and_then(|run| self.fonts.get(&run.font))
                .map(|font| font.metrics.line_height)
                .unwrap_or(request.style.size.max(1.0));
            line_height = line_height.max(primary_height);
            lines.push(shaped.0);
            start += count;
        }
        if lines.is_empty() {
            return None;
        }
        let primary = self.font_for(request.style)?;
        let primary_metrics = self.metrics(primary);
        ascent = ascent.max(primary_metrics.ascent);
        descent = descent.max(primary_metrics.descent);
        line_height = line_height
            .max(primary_metrics.line_height)
            .max(ascent + descent);
        let line_count = lines.len() as f32;
        Some(ShapedParagraph {
            lines,
            width,
            height: line_height * line_count,
            ascent,
            line_height,
            unsupported_glyphs: unsupported,
        })
    }

    fn glyph(&mut self, request: GlyphRequest<'_>) -> GlyphMask {
        if request.glyph_id == 0 {
            return GlyphMask::empty();
        }
        let Some(font) = self.fonts.get(&request.font) else {
            return GlyphMask::empty();
        };
        rasterize_glyph(
            &font.font,
            font.size,
            font.metrics,
            request.glyph_id,
            request.size,
            request.dx,
            request.shade,
        )
    }

    fn positions(&self, font: FontId, scale: f32, _subpixel: bool) -> PositionGrid {
        let px = self
            .fonts
            .get(&font)
            .map(|font| f64::from(font.size.max(1.0)) * f64::from(scale))
            .unwrap_or(0.0);
        if px <= 0.0 {
            return PositionGrid::INTEGER;
        }
        let count = (100.0 / (3.0 * px) - 1e-9).ceil().clamp(1.0, 5.0) as u8;
        PositionGrid { count, round: false }
    }

    fn baseline(&self, y: f32) -> f32 {
        (f64::from(y) - 1e-3).ceil() as f32
    }

    fn decorate(&mut self, request: DecorationRequest<'_>) -> Vec<DecorStroke> {
        let metrics = self.metrics(request.font);
        let mut strokes = Vec::new();
        if request.underline {
            strokes.push(DecorStroke {
                x: request.x,
                y: -metrics.underline_top,
                width: request.width,
                thickness: metrics.underline_thickness,
            });
        }
        if request.strike {
            strokes.push(DecorStroke {
                x: request.x,
                y: -metrics.strike_top,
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
        if data.is_empty() {
            return Err(TextEngineError::Rejected("no font data".to_owned()));
        }
        let data = objc2_core_foundation::CFData::from_bytes(&data);
        let descriptors = unsafe { CTFontManagerCreateFontDescriptorsFromData(&data) };
        if descriptors.is_empty() {
            return Err(TextEngineError::Rejected(
                "Core Text did not read the font data".to_owned(),
            ));
        }
        let descriptors = unsafe {
            CFRetained::cast_unchecked::<CFArray<CTFontDescriptor>>(descriptors)
        };
        let given = family.map(str::trim).filter(|family| !family.is_empty());
        let mut names = Vec::new();
        for descriptor in descriptors.iter() {
            let own = descriptor_family(&descriptor);
            let name = given.map(str::to_owned).or_else(|| own.clone());
            let Some(name) = name else {
                continue;
            };
            let font = unsafe {
                CTFont::with_font_descriptor(&descriptor, 12.0, std::ptr::null())
            };
            let symbolic = unsafe { font.symbolic_traits() };
            let face = RegisteredFace {
                weight: font_weight(&font).unwrap_or(400.0),
                italic: symbolic.contains(CTFontSymbolicTraits::TraitItalic),
                descriptor: if let Some(given) = given {
                    let alias = CFString::from_str(given);
                    unsafe { descriptor.copy_with_family(&alias).unwrap_or(descriptor.clone()) }
                } else {
                    descriptor.clone()
                },
            };
            names.push(name.clone());
            self.registered
                .entry(name.to_lowercase())
                .or_default()
                .push(face.clone());
            if let Some(own) = own {
                if own.to_lowercase() != name.to_lowercase() {
                    self.registered
                        .entry(own.to_lowercase())
                        .or_default()
                        .push(face);
                }
            }
        }
        if names.is_empty() {
            return Err(TextEngineError::Rejected(
                "Core Text returned no font family".to_owned(),
            ));
        }
        for name in names {
            if !self.registered_families.iter().any(|family| family.name == name) {
                self.registered_families.push(FontFamily {
                    name,
                    monospaced: false,
                });
            }
        }
        self.fonts.clear();
        self.native_fonts.clear();
        self.font_cache.clear();
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }

    fn families(&mut self, scope: FamilyScope) -> Vec<FontFamily> {
        match scope {
            FamilyScope::Application => self.registered_families.clone(),
            FamilyScope::System => {
                let names = unsafe { CTFontManagerCopyAvailableFontFamilyNames() };
                let names = unsafe { CFRetained::cast_unchecked::<CFArray<CFString>>(names) };
                names
                    .iter()
                    .map(|name| FontFamily {
                        name: name.to_string(),
                        monospaced: false,
                    })
                    .collect()
            }
        }
    }
}

impl CoreTextEngine {
    fn shape_line(&mut self, text: &str, line: &CTLine, style: &TextStyle) -> (ShapedLine, f32, f32) {
        let utf16 = text.encode_utf16().count() as CFIndex;
        let range = unsafe { line.string_range() };
        let start = utf16_to_byte(text, range.location.max(0) as usize);
        let end = utf16_to_byte(text, (range.location + range.length).max(0) as usize).min(text.len());
        let mut ascent = 0.0 as CGFloat;
        let mut descent = 0.0 as CGFloat;
        let mut leading = 0.0 as CGFloat;
        let width;
        unsafe {
            width = line.typographic_bounds(
                &mut ascent,
                &mut descent,
                &mut leading,
            ) as f32;
        }
        let runs = unsafe { line.glyph_runs() };
        let runs = unsafe { CFRetained::cast_unchecked::<CFArray<CTRun>>(runs) };
        let mut shaped_runs = Vec::new();
        for run in runs.iter() {
            let run_range = unsafe { run.string_range() };
            let run_start = utf16_to_byte(text, run_range.location.max(0) as usize);
            let run_end = utf16_to_byte(
                text,
                (run_range.location + run_range.length).max(0) as usize,
            )
            .min(text.len());
            let count = unsafe { run.glyph_count() }.max(0) as usize;
            if count == 0 {
                continue;
            }
            let attributes = unsafe { run.attributes() };
            let attributes = unsafe {
                CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(attributes)
            };
            let native = attributes
                .get(unsafe { kCTFontAttributeName })
                .and_then(|value| value.downcast_ref::<CTFont>().map(CTFont::retain));
            let font = if let Some(font) = native {
                let font = font;
                self.intern_font(font, style.size)
            } else {
                let Some(font) = self.font_for(style) else {
                    continue;
                };
                font
            };
            let mut glyphs = vec![0_u16; count];
            let mut positions = vec![CGPoint::ZERO; count];
            let mut advances = vec![CGSize::ZERO; count];
            let mut indices = vec![0 as CFIndex; count];
            let whole = CFRange { location: 0, length: count as CFIndex };
            unsafe {
                run.glyphs(whole, NonNull::from(glyphs.as_mut_slice()).cast());
                run.positions(whole, NonNull::from(positions.as_mut_slice()).cast());
                run.advances(whole, NonNull::from(advances.as_mut_slice()).cast());
                run.string_indices(whole, NonNull::from(indices.as_mut_slice()).cast());
            }
            let rtl = unsafe { run.status() }.contains(CTRunStatus::RightToLeft);
            let mut boundaries: Vec<usize> = indices
                .iter()
                .map(|index| utf16_to_byte(text, (*index).max(0) as usize))
                .collect();
            boundaries.sort_unstable();
            boundaries.dedup();
            let mut clusters = Vec::with_capacity(count);
            for index in &indices {
                let start = utf16_to_byte(text, (*index).max(0) as usize);
                let end = boundaries
                    .iter()
                    .find(|boundary| **boundary > start)
                    .copied()
                    .unwrap_or(run_end)
                    .max(start);
                clusters.push(start..end);
            }
            let mut out = Vec::with_capacity(count);
            for index in 0..count {
                out.push(LayoutGlyph {
                    glyph_id: u32::from(glyphs[index]),
                    cluster: Some(clusters[index].clone()),
                    x: positions[index].x as f32,
                    y: -(positions[index].y as f32),
                    advance: advances[index].width as f32,
                    rtl,
                    font,
                });
            }
            pen_advances(&mut out);
            shaped_runs.push(ShapedRun {
                font,
                level: u8::from(rtl),
                range: run_start..run_end,
                glyphs: out,
            });
        }
        let mut carets = Vec::new();
        for run in &shaped_runs {
            for glyph in &run.glyphs {
                let Some(cluster) = glyph.cluster.clone() else {
                    continue;
                };
                if glyph.rtl {
                    carets.push(CaretStop {
                        offset: clamp_offset(cluster.end, text.len()),
                        affinity: Affinity::Downstream,
                        x: glyph.x,
                    });
                    carets.push(CaretStop {
                        offset: clamp_offset(cluster.start, text.len()),
                        affinity: Affinity::Upstream,
                        x: glyph.x + glyph.advance,
                    });
                } else {
                    carets.push(CaretStop {
                        offset: clamp_offset(cluster.start, text.len()),
                        affinity: Affinity::Downstream,
                        x: glyph.x,
                    });
                    carets.push(CaretStop {
                        offset: clamp_offset(cluster.end, text.len()),
                        affinity: Affinity::Upstream,
                        x: glyph.x + glyph.advance,
                    });
                }
            }
        }
        let rtl = shaped_runs.first().is_some_and(|run| run.level % 2 == 1);
        carets.push(CaretStop {
            offset: if rtl { start } else { end },
            affinity: Affinity::Upstream,
            x: if rtl { width } else { 0.0 },
        });
        carets.push(CaretStop {
            offset: if rtl { end } else { start },
            affinity: Affinity::Upstream,
            x: if rtl { 0.0 } else { width },
        });
        carets.sort_by(|left, right| left.x.total_cmp(&right.x));
        carets.dedup_by(|left, right| {
            left.x == right.x && left.offset == right.offset && left.affinity == right.affinity
        });
        let _ = utf16;
        (
            ShapedLine {
                range: start..end,
                runs: shaped_runs,
                width: width.abs().max(0.0),
                x_offset: 0.0,
                carets,
            },
            ascent as f32,
            (descent + leading) as f32,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GenericFamily {
    SystemUi,
    SansSerif,
    Serif,
    Monospace,
}

fn generic_family(family: &str) -> Option<GenericFamily> {
    match family.trim().trim_matches(['"', '\'']).to_lowercase().as_str() {
        "" | "system-ui" | "ui-sans-serif" | "-apple-system" | "blinkmacsystemfont" => {
            Some(GenericFamily::SystemUi)
        }
        "sans-serif" => Some(GenericFamily::SansSerif),
        "serif" | "ui-serif" => Some(GenericFamily::Serif),
        "monospace" | "ui-monospace" => Some(GenericFamily::Monospace),
        _ => None,
    }
}

fn family_list(style: &TextStyle) -> Vec<String> {
    if let Some(family) = style.family.as_deref().filter(|family| !family.is_empty()) {
        let families: Vec<String> = family
            .split(',')
            .map(|family| family.trim().trim_matches(['"', '\'']).to_owned())
            .filter(|family| !family.is_empty())
            .collect();
        if !families.is_empty() {
            return families;
        }
    }
    vec![if style.mono { "monospace" } else { "system-ui" }.to_owned()]
}

fn ns_weight(weight: u16) -> f64 {
    const STEPS: [f64; 9] = [-0.8, -0.6, -0.4, 0.0, 0.23, 0.3, 0.4, 0.56, 0.62];
    let f = (f64::from(weight.clamp(100, 900)) - 100.0) / 100.0;
    let index = (f as usize).min(STEPS.len() - 2);
    STEPS[index] + (STEPS[index + 1] - STEPS[index]) * (f - index as f64)
}

fn system_font(size: f32, weight: u16, italic: bool, mono: bool) -> Option<CFRetained<CTFont>> {
    let size = CGFloat::from(size);
    let weight = ns_weight(weight);
    let nsfont = if mono {
        NSFont::monospacedSystemFontOfSize_weight(size, weight)
    } else {
        NSFont::systemFontOfSize_weight(size, weight)
    };
    let font: CFRetained<CTFont> = Type::retain(<NSFont as AsRef<CTFont>>::as_ref(&nsfont));
    if italic {
        if let Some(italic_font) = unsafe {
            font.copy_with_symbolic_traits(
                0.0,
                std::ptr::null(),
                CTFontSymbolicTraits::TraitItalic,
                CTFontSymbolicTraits::TraitItalic,
            )
        } {
            return Some(italic_font);
        }
    }
    Some(font)
}

fn named_font(family: &str, size: f32, weight: u16, italic: bool) -> Option<CFRetained<CTFont>> {
    let descriptor = descriptor_for_family(family, weight, italic)?;
    Some(unsafe { CTFont::with_font_descriptor(&descriptor, size.into(), std::ptr::null()) })
}

fn descriptor_for_family(
    family: &str,
    weight: u16,
    italic: bool,
) -> Option<CFRetained<CTFontDescriptor>> {
    let family = CFString::from_str(family);
    let weight = CFNumber::new_f64(ns_weight(weight));
    let symbolic = CFNumber::new_i32(if italic {
        CTFontSymbolicTraits::TraitItalic.0 as i32
    } else {
        0
    });
    let weight_key = unsafe { kCTFontWeightTrait };
    let symbolic_key = unsafe { kCTFontSymbolicTrait };
    let traits = CFDictionary::<CFString, CFType>::from_slices(
        &[weight_key, symbolic_key],
        &[
            weight.as_ref() as &CFType,
            symbolic.as_ref() as &CFType,
        ],
    );
    let traits_value: &CFType = traits.as_ref();
    let family_key = unsafe { kCTFontFamilyNameAttribute };
    let traits_key = unsafe { kCTFontTraitsAttribute };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(
        &[family_key, traits_key],
        &[family.as_ref(), traits_value],
    );
    Some(unsafe { CTFontDescriptor::with_attributes(attributes.as_opaque()) })
}

fn descriptor_family(descriptor: &CTFontDescriptor) -> Option<String> {
    let family = unsafe { descriptor.attribute(kCTFontFamilyNameAttribute)? };
    family.downcast_ref::<CFString>().map(ToString::to_string)
}

fn font_weight(font: &CTFont) -> Option<f64> {
    let traits = unsafe { font.traits() };
    let traits = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(traits) };
    number_in_dictionary(&traits, unsafe { kCTFontWeightTrait })
}

fn number_in_dictionary(dictionary: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<f64> {
    dictionary
        .get(key)?
        .downcast_ref::<CFNumber>()?
        .as_f64()
}

fn coretext_metrics(font: &CTFont, size: f32) -> FontMetrics {
    let ascent = unsafe { font.ascent() } as f32;
    let descent = unsafe { font.descent() } as f32;
    let leading = unsafe { font.leading() } as f32;
    let underline = unsafe { font.underline_position() } as f32;
    let underline_thickness = unsafe { font.underline_thickness() } as f32;
    let symbolic = unsafe { font.symbolic_traits() };
    let color = symbolic.contains(CTFontSymbolicTraits::TraitColorGlyphs);
    FontMetrics {
        ascent,
        descent,
        line_gap: leading.max(0.0),
        line_height: (ascent + descent + leading.max(0.0)).max(size + 3.0),
        underline_top: underline,
        underline_thickness: underline_thickness.max(1.0),
        strike_top: -(size / 3.0),
        strike_thickness: underline_thickness.max(1.0),
        shaded: !color,
        thin: false,
        thickens: !color,
        color,
    }
}

#[allow(clippy::too_many_arguments)]
fn rasterize_glyph(
    font: &CTFont,
    font_size: f32,
    metrics: FontMetrics,
    glyph_id: u32,
    scale: f32,
    dx: f32,
    shade: super::engine::Shade,
) -> GlyphMask {
    let glyph = glyph_id as CGGlyph;
    let bounds = unsafe {
        font.bounding_rects_for_glyphs(
            CTFontOrientation::Default,
            NonNull::from(&glyph),
            std::ptr::null_mut(),
            1,
        )
    };
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        return GlyphMask::empty();
    }
    let smooth = metrics.shaded && shade != super::engine::Shade::Flat
        || shade == super::engine::Shade::Thick;
    let pad = if smooth { 2 } else { 1 };
    // GlyphRequest.size is the absolute device size in pixels, while the
    // CTFont is already built at font_size. Core Text's bounding rectangles
    // carry the point size, so only the device multiplier is left here.
    let s = f64::from(scale.max(0.01) / font_size.max(0.01));
    let x = f64::from(dx);
    let left = ((bounds.origin.x * s + x).floor() as i32) - pad;
    let right = (((bounds.origin.x + bounds.size.width) * s + x).ceil() as i32) + pad;
    let top = ((-(bounds.origin.y + bounds.size.height) * s).floor() as i32) - pad;
    let bottom = ((-bounds.origin.y * s).ceil() as i32) + pad;
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 || width > MAX_GLYPH || height > MAX_GLYPH {
        return GlyphMask::empty();
    }
    let color = metrics.color;
    let mut pixels = if color {
        vec![0_u8; width as usize * height as usize * 4]
    } else {
        vec![0_u8; width as usize * height as usize]
    };
    let bitmap_info = if color {
        CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0
    } else {
        CGImageAlphaInfo::Only.0
    };
    let color_space = if color {
        CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceSRGB }))
    } else {
        None
    };
    let bytes_per_row = if color { width as usize * 4 } else { width as usize };
    let Some(context) = (unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            bytes_per_row,
            color_space.as_deref(),
            bitmap_info,
        )
    }) else {
        return GlyphMask::empty();
    };
    CGContext::set_should_antialias(Some(&context), true);
    CGContext::set_allows_font_smoothing(Some(&context), smooth);
    CGContext::set_should_smooth_fonts(Some(&context), smooth);
    CGContext::set_allows_font_subpixel_positioning(Some(&context), true);
    CGContext::set_should_subpixel_position_fonts(Some(&context), true);
    CGContext::set_should_subpixel_quantize_fonts(Some(&context), false);
    CGContext::set_allows_font_subpixel_quantization(Some(&context), false);
    let fill = if shade == super::engine::Shade::Thick {
        1.0
    } else if smooth {
        shade_gray(shade)
    } else {
        0.0
    };
    CGContext::set_rgb_fill_color(Some(&context), fill, fill, fill, 1.0);
    CGContext::scale_ctm(Some(&context), s, s);
    let position = CGPoint::new((x - f64::from(left)) / s, f64::from(bottom) / s);
    unsafe {
        font.draw_glyphs(
            NonNull::from(&glyph),
            NonNull::from(&position),
            1,
            &context,
        );
    }
    drop(context);
    GlyphMask {
        left,
        top,
        width: width as u32,
        height: height as u32,
        format: if color {
            GlyphMaskFormat::Color
        } else {
            GlyphMaskFormat::Alpha
        },
        pixels,
    }
}

fn shade_gray(shade: super::engine::Shade) -> f64 {
    let linear = match shade {
        super::engine::Shade::Flat => 0.0,
        super::engine::Shade::Quarter => 0.25,
        super::engine::Shade::Half => 0.5,
        super::engine::Shade::ThreeQuarters => 0.75,
        super::engine::Shade::Thick => 1.0,
    };
    // Core Text's smoothing strength is read from an sRGB gray, not from
    // the linear shade itself; mygo's shadeGray (coretext_darwin.go)
    // applies the same transfer before setting the fill.
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

unsafe fn set_font_attribute(string: &CFMutableAttributedString, range: CFRange, font: &CTFont) {
    let value: &CFType = font.as_ref();
    unsafe {
        CFMutableAttributedString::set_attribute(
            Some(string),
            range,
            Some(kCTFontAttributeName),
            Some(value),
        )
    };
}

unsafe fn set_paragraph_attribute(
    string: &CFMutableAttributedString,
    range: CFRange,
    paragraph: &CTParagraphStyle,
) {
    let value: &CFType = paragraph.as_ref();
    unsafe {
        CFMutableAttributedString::set_attribute(
            Some(string),
            range,
            Some(kCTParagraphStyleAttributeName),
            Some(value),
        )
    };
}

unsafe fn set_style_attributes(
    string: &CFMutableAttributedString,
    range: CFRange,
    style: &TextStyle,
) {
    if style.letter_spacing.abs() > f32::EPSILON {
        let kern = CFNumber::new_f64(f64::from(style.letter_spacing));
        let value: &CFType = kern.as_ref();
        unsafe {
            CFMutableAttributedString::set_attribute(
                Some(string),
                range,
                Some(kCTKernAttributeName),
                Some(value),
            )
        };
    }
    if let Some(language) = style.language.as_deref().filter(|language| !language.is_empty()) {
        let language = CFString::from_str(language);
        let value: &CFType = language.as_ref();
        unsafe {
            CFMutableAttributedString::set_attribute(
                Some(string),
                range,
                Some(kCTLanguageAttributeName),
                Some(value),
            )
        };
    }
}

fn pen_advances(glyphs: &mut [LayoutGlyph]) {
    let mut pen = 0.0_f32;
    let mut previous: Option<usize> = None;
    for index in 0..glyphs.len() {
        let rtl = glyphs[index].rtl;
        if let Some(previous) = previous {
            if !rtl && !glyphs[previous].rtl {
                let gap = glyphs[index].x - pen;
                if gap > 1e-3 {
                    glyphs[previous].advance += gap;
                    pen += gap;
                }
            } else {
                pen = glyphs[index].x;
            }
        } else {
            pen = glyphs[index].x;
        }
        pen += glyphs[index].advance;
        previous = Some(index);
    }
}

fn utf16_to_byte(text: &str, index: usize) -> usize {
    let mut utf16 = 0usize;
    for (byte, ch) in text.char_indices() {
        if utf16 >= index {
            return byte;
        }
        utf16 += ch.len_utf16();
    }
    text.len()
}

fn byte_to_utf16(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].encode_utf16().count()
}

fn clamp_offset(offset: usize, length: usize) -> usize {
    offset.min(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::engine::{Shade, TextSpan};

    fn engine() -> CoreTextEngine {
        CoreTextEngine::new().expect("CoreText engine")
    }

    fn shape(engine: &mut CoreTextEngine, text: &str, size: f32) -> ShapedParagraph {
        engine
            .shape(ShapeRequest {
                text,
                style: &TextStyle {
                    size,
                    ..TextStyle::default()
                },
                spans: &[],
                width: Some(200.0),
                base_direction: BaseDirection::Auto,
                whole_words: false,
                tab_stop: 0.0,
            })
            .expect("shaped paragraph")
    }

    #[test]
    fn metrics_are_positive_for_the_system_font() {
        let mut engine = engine();
        let font = engine.font(&TextStyle::default()).expect("font");
        let metrics = engine.metrics(font);
        assert!(metrics.ascent > 0.0);
        assert!(metrics.descent >= 0.0);
        assert!(metrics.line_height >= metrics.ascent + metrics.descent);
        assert!(metrics.underline_thickness > 0.0);
    }

    #[test]
    fn clusters_map_to_utf8_bytes_and_include_cjk_fallback() {
        let mut engine = engine();
        let shaped = shape(&mut engine, "a😀汉", 14.0);
        let glyphs: Vec<_> = shaped
            .lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .flat_map(|run| run.glyphs.iter())
            .collect();
        assert!(glyphs.iter().any(|glyph| glyph.glyph_id != 0));
        for glyph in &glyphs {
            let cluster = glyph.cluster.as_ref().expect("cluster");
            assert!(cluster.start <= "a😀汉".len());
            assert!(cluster.end <= "a😀汉".len());
            assert!(cluster.start <= cluster.end);
        }
        assert!(glyphs.iter().any(|glyph| glyph.cluster.as_ref().is_some_and(|cluster| cluster.start == 1)));

        let shaped = shape(&mut engine, "CoreText 中英 mixed", 24.0);
        let clusters: Vec<_> = shaped
            .lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .flat_map(|run| run.glyphs.iter())
            .filter_map(|glyph| glyph.cluster.clone())
            .collect();
        assert!(clusters.contains(&(8..9)), "space before CJK: {clusters:?}");
        assert!(clusters.contains(&(9..12)), "first Han: {clusters:?}");
        assert!(clusters.contains(&(12..15)), "second Han: {clusters:?}");
        assert!(clusters.contains(&(15..16)), "space after CJK: {clusters:?}");
        assert_eq!(shaped.unsupported_glyphs, 0);
    }

    #[test]
    fn glyph_rasterizes_alpha_and_color_glyphs() {
        let mut engine = engine();
        let shaped = shape(&mut engine, "A", 14.0);
        let run = &shaped.lines[0].runs[0];
        let font = run.font;
        let glyph = run.glyphs[0].glyph_id;
        let mask = engine.glyph(GlyphRequest {
            font,
            glyph_id: glyph,
            size: 14.0,
            dx: 0.0,
            shade: Shade::Flat,
            subpixel: false,
            text: "A",
        });
        assert!(!mask.is_empty());
        assert_eq!(mask.format, GlyphMaskFormat::Alpha);
        assert!(
            mask.width <= 24 && mask.height <= 24,
            "A at 14px rasterized {}x{}, scale applied twice",
            mask.width,
            mask.height
        );
        assert!(mask.pixels.iter().any(|value| *value > 0));

        let shaped = shape(&mut engine, "😀", 32.0);
        let glyph = shaped
            .lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .flat_map(|run| run.glyphs.iter())
            .find(|glyph| glyph.glyph_id != 0)
            .expect("emoji glyph");
        assert!(engine.metrics(glyph.font).color, "emoji fallback is a color font");
        let mask = engine.glyph(GlyphRequest {
            font: glyph.font,
            glyph_id: glyph.glyph_id,
            size: 32.0,
            dx: 0.0,
            shade: Shade::Flat,
            subpixel: false,
            text: "😀",
        });
        assert!(!mask.is_empty());
        assert_eq!(mask.format, GlyphMaskFormat::Color);
        assert!(
            mask.width <= 64 && mask.height <= 64,
            "emoji at 32px rasterized {}x{}, scale applied twice",
            mask.width,
            mask.height
        );
        assert!(mask.pixels.iter().any(|value| *value > 0));
    }

    #[test]
    fn smoothed_white_glyph_keeps_full_coverage() {
        let mut engine = engine();
        let style = TextStyle {
            size: 22.0,
            weight: 700,
            ..TextStyle::default()
        };
        let shaped = engine
            .shape(ShapeRequest {
                text: "A",
                style: &style,
                spans: &[],
                width: Some(200.0),
                base_direction: BaseDirection::Auto,
                whole_words: false,
                tab_stop: 0.0,
            })
            .expect("shaped paragraph");
        let glyph = shaped.lines[0].runs[0].glyphs[0].clone();
        let mask = engine.glyph(GlyphRequest {
            font: glyph.font,
            glyph_id: glyph.glyph_id,
            size: 44.0,
            dx: 0.0,
            shade: Shade::ThreeQuarters,
            subpixel: false,
            text: "A",
        });
        assert_eq!(mask.format, GlyphMaskFormat::Alpha);
        let peak = mask.pixels.iter().copied().max().unwrap_or(0);
        assert!(
            peak >= 250,
            "font smoothing must leave full coverage in stems, peak {peak}"
        );
        let gray = shade_gray(Shade::ThreeQuarters);
        assert!(
            (gray - 0.881_4).abs() < 0.001,
            "shade gray is sRGB encoded, got {gray}"
        );
    }

    #[test]
    fn coretext_cpu_rasterizer_draws_mixed_text() {
        let mut engine = engine();
        let size = crate::render::RenderSize::new(240, 48);
        let display = crate::paint::DisplayList {
            commands: vec![crate::paint::DrawCommand::Text {
                x: 4.0,
                y: 4.0,
                text: "CoreText 中英 mixed".to_string(),
                font_size: 24.0,
                italic: false,
                mono: false,
                family: None,
                weight: 400,
                color: crate::paint::Color::WHITE,
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        let frame = crate::present::CpuRasterizer::rasterize_with_engine(
            &display,
            size,
            crate::paint::Color::BLACK,
            &mut engine,
        )
        .expect("CPU rasterizer");
        let lit = frame.pixels.iter().filter(|pixel| **pixel != 0).count();
        assert!(lit > 80, "lit pixels={lit}");
        assert_eq!(frame.unsupported_glyphs, 0);
        let mut left = 0;
        let mut right = 0;
        for (index, pixel) in frame.pixels.iter().enumerate() {
            if *pixel == 0 {
                continue;
            }
            if index as u32 % frame.width < 100 {
                left += 1;
            } else {
                right += 1;
            }
        }
        assert!(left > 20, "Latin half lit={left}");
        assert!(right > 20, "CJK half lit={right}");
    }

    #[test]
    fn cpu_rasterizer_white_bold_text_reaches_foreground() {
        let mut engine = engine();
        let size = crate::render::RenderSize::new(400, 60);
        let display = crate::paint::DisplayList {
            commands: vec![crate::paint::DrawCommand::Text {
                x: 4.0,
                y: 4.0,
                text: "Application-owned".to_string(),
                font_size: 22.0,
                italic: false,
                mono: false,
                family: None,
                weight: 700,
                color: crate::paint::Color::rgb(244, 244, 245),
                max_width: None,
                alignment: crate::paint::TextAlignment::Start,
            }],
        };
        let frame = crate::present::CpuRasterizer::rasterize_with_engine(
            &display,
            size,
            crate::paint::Color::rgb(24, 24, 27),
            &mut engine,
        )
        .expect("CPU rasterizer");
        let peak = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0].max(pixel[1]).max(pixel[2]))
            .max()
            .unwrap_or(0);
        assert!(
            peak >= 240,
            "white bold text must reach the foreground color, peak {peak}"
        );

        let scaled = crate::paint::DisplayList {
            commands: vec![
                crate::paint::DrawCommand::TransformPush {
                    transform: crate::Transform::scale(crate::Point::new(2.0, 2.0)),
                },
                crate::paint::DrawCommand::Text {
                    x: 4.0,
                    y: 4.0,
                    text: "Application-owned".to_string(),
                    font_size: 22.0,
                    italic: false,
                    mono: false,
                    family: None,
                    weight: 700,
                    color: crate::paint::Color::rgb(244, 244, 245),
                    max_width: None,
                    alignment: crate::paint::TextAlignment::Start,
                },
                crate::paint::DrawCommand::TransformPop,
            ],
        };
        let frame = crate::present::CpuRasterizer::rasterize_with_engine(
            &scaled,
            crate::render::RenderSize::new(800, 120),
            crate::paint::Color::rgb(24, 24, 27),
            &mut engine,
        )
        .expect("CPU rasterizer");
        let peak = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0].max(pixel[1]).max(pixel[2]))
            .max()
            .unwrap_or(0);
        assert!(
            peak >= 240,
            "2x white bold text must reach the foreground color, peak {peak}"
        );
    }

    #[test]
    fn positions_follow_core_graphics_quantization() {
        let mut engine = engine();
        let font = engine.font(&TextStyle {
            size: 8.0,
            ..TextStyle::default()
        }).expect("font");
        assert_eq!(engine.positions(font, 2.0, false).count, 3);
        assert!(!engine.positions(font, 2.0, false).round);
        let font = engine.font(&TextStyle {
            size: 40.0,
            ..TextStyle::default()
        }).expect("font");
        assert_eq!(engine.positions(font, 1.0, false).count, 1);
    }

    #[test]
    fn baseline_rounds_up_to_a_device_pixel() {
        let engine = engine();
        assert_eq!(engine.baseline(10.2), 11.0);
        assert_eq!(engine.baseline(10.0), 10.0);
    }

    #[test]
    fn registered_family_shapes_with_its_alias() {
        let data: Arc<[u8]> = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../demo-wasm/assets/geist.ttf"
        ))
        .expect("test font")
        .into();
        let mut engine = engine();
        engine.register_font(data, Some("MyRust Geist")).expect("register");
        let families = engine.families(FamilyScope::Application);
        assert!(families.iter().any(|family| family.name == "MyRust Geist"));
        let shaped = engine.shape(ShapeRequest {
            text: "Hello",
            style: &TextStyle {
                family: Some("MyRust Geist".to_owned()),
                size: 18.0,
                ..TextStyle::default()
            },
            spans: &[TextSpan {
                start: 0,
                end: 2,
                style: TextStyle {
                    family: Some("MyRust Geist".to_owned()),
                    size: 18.0,
                    weight: 700,
                    ..TextStyle::default()
                },
                object_width: None,
            }],
            width: None,
            base_direction: BaseDirection::LeftToRight,
            whole_words: false,
            tab_stop: 0.0,
        }).expect("registered font shapes");
        assert!(shaped.lines.iter().flat_map(|line| line.runs.iter()).flat_map(|run| run.glyphs.iter()).any(|glyph| glyph.glyph_id != 0));
    }
}
