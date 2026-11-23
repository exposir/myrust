//! Browser presentation owned by Rust.
//!
//! The page decides only which backend is allowed. Every drawing instruction
//! goes through the same `DisplayList` as the native GL presenter: WebGL2 via
//! `GlRenderer`, or `CpuRasterizer` followed by `putImageData` when the browser
//! has no usable WebGL2 context.

use std::cell::RefCell;

use myrust_ui::{
    diff, Color, CpuFrame, CpuRasterizer, Damage, DisplayList, DrawCommand, Point, Rect,
    RenderSize, Transform, WebGlSurface,
};
use myrust_ui::gpu::INSTANCE_FLOATS;
use myrust_ui::text::canvas_js::CanvasEngine;
use wasm_bindgen::prelude::*;
use wasm_bindgen::Clamped;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, ImageData};

thread_local! {
    static SURFACE: RefCell<Option<Surface>> = const { RefCell::new(None) };
    static STATS: RefCell<WebStats> = const { RefCell::new(WebStats::new()) };
}

#[derive(Debug, Clone)]
struct WebStats {
    frames: u32,
    damage_frames: u32,
    empty_damage_frames: u32,
    last_draw_calls: u32,
    total_draw_calls: u64,
    total_damage_rects: u64,
    total_damage_pixels: u64,
    last_rects: u32,
    last_pixels: u64,
    last_rect: [u32; 4],
    peak_pixels: u64,
}

impl WebStats {
    const fn new() -> Self {
        Self {
            frames: 0,
            damage_frames: 0,
            empty_damage_frames: 0,
            last_draw_calls: 0,
            total_draw_calls: 0,
            total_damage_rects: 0,
            total_damage_pixels: 0,
            last_rects: 0,
            last_pixels: 0,
            last_rect: [0; 4],
            peak_pixels: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    /// Records one presented frame. The `last_*` fields describe the most
    /// recent frame with non-empty damage, so an idle frame cannot erase the
    /// evidence of the hover that preceded it.
    fn record(&mut self, damage: &Damage, draw_calls: u32) {
        self.frames = self.frames.saturating_add(1);
        self.last_draw_calls = draw_calls;
        self.total_draw_calls = self.total_draw_calls.saturating_add(u64::from(draw_calls));
        if damage.is_empty() {
            self.empty_damage_frames = self.empty_damage_frames.saturating_add(1);
            return;
        }
        let rects = damage.rects();
        let mut pixels = 0_u64;
        for rect in rects {
            pixels = pixels.saturating_add(
                (rect.width.max(0.0).ceil() as u64)
                    .saturating_mul(rect.height.max(0.0).ceil() as u64),
            );
        }
        let first = rects.first().copied().unwrap_or_default();
        self.damage_frames = self.damage_frames.saturating_add(1);
        self.total_damage_rects = self
            .total_damage_rects
            .saturating_add(rects.len() as u64);
        self.total_damage_pixels = self.total_damage_pixels.saturating_add(pixels);
        self.last_rects = rects.len() as u32;
        self.last_pixels = pixels;
        self.last_rect = [
            first.x.max(0.0).floor() as u32,
            first.y.max(0.0).floor() as u32,
            first.width.max(0.0).ceil() as u32,
            first.height.max(0.0).ceil() as u32,
        ];
        self.peak_pixels = self.peak_pixels.max(pixels);
    }
}

enum Surface {
    Gl {
        surface: WebGlSurface,
        dpr: f32,
        last_display: Option<DisplayList>,
    },
    Cpu {
        canvas: HtmlCanvasElement,
        context: CanvasRenderingContext2d,
        size: RenderSize,
        dpr: f32,
        frame: Option<CpuFrame>,
        last_display: Option<DisplayList>,
        engine: Option<CanvasEngine>,
    },
}

/// Attaches a canvas, preferring WebGL2 unless `force_cpu` is true.
///
/// Returns 1 for WebGL2, 2 for the CPU fallback, and 0 when neither backend
/// could be initialized.
#[wasm_bindgen]
pub fn demo_web_init(
    canvas: HtmlCanvasElement,
    force_cpu: bool,
    pixel_width: u32,
    pixel_height: u32,
    dpr: f32,
) -> u32 {
    let size = RenderSize::new(pixel_width, pixel_height);
    if size.is_empty() {
        return 0;
    }
    let dpr = if dpr.is_finite() {
        dpr.clamp(1.0, 3.0)
    } else {
        1.0
    };
    SURFACE.with(|slot| {
        *slot.borrow_mut() = None;
    });
    STATS.with(|stats| stats.borrow_mut().reset());

    if !force_cpu {
        if let Ok(surface) = WebGlSurface::new(canvas.clone(), size) {
            SURFACE.with(|slot| {
                *slot.borrow_mut() = Some(Surface::Gl {
                    surface,
                    dpr,
                    last_display: None,
                })
            });
            return 1;
        }
    }

    let Some(context) = canvas
        .get_context("2d")
        .ok()
        .flatten()
        .and_then(|context| context.dyn_into::<CanvasRenderingContext2d>().ok())
    else {
        return 0;
    };
    canvas.set_width(size.width);
    canvas.set_height(size.height);
    SURFACE.with(|slot| {
        *slot.borrow_mut() = Some(Surface::Cpu {
            canvas,
            context,
            size,
            dpr,
            frame: None,
            last_display: None,
        engine: CanvasEngine::new().ok(),
        });
    });
    2
}

/// Resizes the active browser surface. Returns the active backend kind.
#[wasm_bindgen]
pub fn demo_web_resize(pixel_width: u32, pixel_height: u32, dpr: f32) -> u32 {
    let size = RenderSize::new(pixel_width, pixel_height);
    if size.is_empty() {
        return 0;
    }
    let dpr = if dpr.is_finite() {
        dpr.clamp(1.0, 3.0)
    } else {
        1.0
    };
    SURFACE.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            Some(Surface::Gl {
                surface,
                dpr: current,
                last_display,
            }) => {
                *current = dpr;
                match surface.resize(size) {
                    Ok(()) => {
                        *last_display = None;
                        1
                    }
                    Err(_) => 0,
                }
            }
            Some(Surface::Cpu {
                canvas,
                size: current,
                dpr: current_dpr,
                frame,
                last_display,
                engine: _,
                ..
            }) => {
                canvas.set_width(size.width);
                canvas.set_height(size.height);
                *current = size;
                *current_dpr = dpr;
                *frame = None;
                *last_display = None;
                2
            }
            None => 0,
        }
    })
}

/// Returns the RGBA of one front-target pixel (debug hook for tests).
#[wasm_bindgen]
pub fn demo_web_debug_pixel(x: u32, y: u32) -> u32 {
    SURFACE.with(|slot| match slot.borrow().as_ref() {
        Some(Surface::Gl { surface, .. }) => surface
            .read_rgba()
            .ok()
            .and_then(|pixels| {
                let size = surface.size();
                if x >= size.width || y >= size.height {
                    return None;
                }
                let offset = ((y * size.width + x) * 4) as usize;
                Some(u32::from_be_bytes([
                    pixels[offset],
                    pixels[offset + 1],
                    pixels[offset + 2],
                    pixels[offset + 3],
                ]))
            })
            .unwrap_or(0),
        _ => 0,
    })
}

/// Returns the last frame's instance floats (debug hook for tests).
#[wasm_bindgen]
pub fn demo_web_debug_instances_ptr() -> *const f32 {
    SURFACE.with(|slot| match slot.borrow().as_ref() {
        Some(Surface::Gl { surface, .. }) => surface.debug_instances().as_ptr(),
        _ => std::ptr::null(),
    })
}

/// Returns the last frame's instance float count (debug hook for tests).
#[wasm_bindgen]
pub fn demo_web_debug_instances_len() -> usize {
    SURFACE.with(|slot| match slot.borrow().as_ref() {
        Some(Surface::Gl { surface, .. }) => surface.debug_instances().len(),
        _ => 0,
    })
}

/// Returns 1 for WebGL2, 2 for the CPU fallback, and 0 when detached.
#[wasm_bindgen]
pub fn demo_web_backend() -> u32 {
    SURFACE.with(|slot| match slot.borrow().as_ref() {
        Some(Surface::Gl { .. }) => 1,
        Some(Surface::Cpu { .. }) => 2,
        None => 0,
    })
}

/// WebGL draw calls submitted by the most recent Rust frame.
#[wasm_bindgen]
pub fn demo_web_draw_calls() -> u32 {
    STATS.with(|stats| stats.borrow().last_draw_calls)
}

/// Number of damage rectangles in the most recent non-empty damage set.
#[wasm_bindgen]
pub fn demo_web_damage_rects() -> u32 {
    STATS.with(|stats| stats.borrow().last_rects)
}

/// Pixel area covered by the most recent non-empty damage set.
#[wasm_bindgen]
pub fn demo_web_damage_pixels() -> u32 {
    STATS.with(|stats| stats.borrow().last_pixels.min(u32::MAX as u64) as u32)
}

/// First damage rectangle as `[x, y, width, height]` in device pixels.
#[wasm_bindgen]
pub fn demo_web_damage_x() -> u32 {
    STATS.with(|stats| stats.borrow().last_rect[0])
}

/// First damage rectangle's top edge.
#[wasm_bindgen]
pub fn demo_web_damage_y() -> u32 {
    STATS.with(|stats| stats.borrow().last_rect[1])
}

/// First damage rectangle's width.
#[wasm_bindgen]
pub fn demo_web_damage_width() -> u32 {
    STATS.with(|stats| stats.borrow().last_rect[2])
}

/// First damage rectangle's height.
#[wasm_bindgen]
pub fn demo_web_damage_height() -> u32 {
    STATS.with(|stats| stats.borrow().last_rect[3])
}

/// Number of atlas recycles since the wasm module loaded.
#[wasm_bindgen]
pub fn demo_web_atlas_resets() -> u32 {
    myrust_ui::gpu::atlas_resets().min(u32::MAX as u64) as u32
}

/// Atlas allocation counters by kind (debug hook).
#[wasm_bindgen]
pub fn demo_web_atlas_debug(index: u32) -> f64 {
    myrust_ui::gpu::atlas_alloc_stats()
        .get(index as usize)
        .copied()
        .unwrap_or(0) as f64
}

/// Presented Rust frames since the surface was last attached.
#[wasm_bindgen]
pub fn demo_web_frames() -> u32 {
    STATS.with(|stats| stats.borrow().frames)
}

/// Frames that carried at least one damage rectangle.
#[wasm_bindgen]
pub fn demo_web_damage_frames() -> u32 {
    STATS.with(|stats| stats.borrow().damage_frames)
}

/// Frames whose display list was identical to the previous one.
#[wasm_bindgen]
pub fn demo_web_empty_damage_frames() -> u32 {
    STATS.with(|stats| stats.borrow().empty_damage_frames)
}

/// Sum of every frame's draw calls, saturating at `u32::MAX` at the JS edge.
#[wasm_bindgen]
pub fn demo_web_total_draw_calls() -> u32 {
    STATS.with(|stats| stats.borrow().total_draw_calls.min(u32::MAX as u64) as u32)
}

/// Sum of every frame's damage rectangles, saturating at `u32::MAX`.
#[wasm_bindgen]
pub fn demo_web_total_damage_rects() -> u32 {
    STATS.with(|stats| stats.borrow().total_damage_rects.min(u32::MAX as u64) as u32)
}

/// Sum of every frame's damage area in physical pixels, saturating at `u32::MAX`.
#[wasm_bindgen]
pub fn demo_web_total_damage_pixels() -> u32 {
    STATS.with(|stats| stats.borrow().total_damage_pixels.min(u32::MAX as u64) as u32)
}

/// Largest single-frame damage area observed, saturating at `u32::MAX`.
#[wasm_bindgen]
pub fn demo_web_peak_damage_pixels() -> u32 {
    STATS.with(|stats| stats.borrow().peak_pixels.min(u32::MAX as u64) as u32)
}

/// One presented frame's facts for the flagship demo's performance overlay.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PresentInfo {
    /// GPU draw calls issued by this frame; zero on the CPU path.
    pub draw_calls: u32,
    /// Physical pixels covered by the damaged regions.
    pub damage_pixels: u64,
    /// Physical pixels in the whole surface.
    pub surface_pixels: u64,
    /// GPU instances built for this frame; zero on the CPU path.
    pub instances: usize,
}

fn damage_area(damage: &Damage) -> u64 {
    damage.rects().iter().fold(0_u64, |total, rect| {
        total.saturating_add(
            (rect.width.max(0.0).ceil() as u64)
                .saturating_mul(rect.height.max(0.0).ceil() as u64),
        )
    })
}

pub(crate) fn present(display: &DisplayList) -> PresentInfo {
    SURFACE.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            Some(Surface::Gl {
                surface,
                dpr,
                last_display,
            }) => {
                let size = surface.size();
                let surface_pixels = u64::from(size.width) * u64::from(size.height);
                let display = device_display(display, *dpr);
                let damage = last_display
                    .as_ref()
                    .map_or_else(Damage::full, |previous| {
                        diff(previous, &display, size)
                    });
                if damage.is_empty() {
                    STATS.with(|stats| stats.borrow_mut().record(&damage, 0));
                    return PresentInfo {
                        draw_calls: 0,
                        damage_pixels: 0,
                        surface_pixels,
                        instances: surface.debug_instances().len() / INSTANCE_FLOATS,
                    };
                }
                match surface.render(&display, &damage, Color::WHITE) {
                    Ok(stats) => {
                        STATS.with(|slot| {
                            slot.borrow_mut().record(&damage, stats.draw_calls as u32)
                        });
                        *last_display = Some(display);
                        PresentInfo {
                            draw_calls: stats.draw_calls as u32,
                            damage_pixels: damage_area(&damage),
                            surface_pixels,
                            instances: stats.gpu_instances,
                        }
                    }
                    Err(_) => {
                        STATS.with(|slot| slot.borrow_mut().record(&damage, 0));
                        PresentInfo {
                            draw_calls: 0,
                            damage_pixels: damage_area(&damage),
                            surface_pixels,
                            instances: surface.debug_instances().len() / INSTANCE_FLOATS,
                        }
                    }
                }
            }
            Some(Surface::Cpu {
                context,
                size,
                dpr,
                frame,
                last_display,
                engine,
                ..
            }) => {
                let surface_pixels = u64::from(size.width) * u64::from(size.height);
                let display = device_display(display, *dpr);
                let damage = last_display
                    .as_ref()
                    .map_or_else(Damage::full, |previous| diff(previous, &display, *size));
                if damage.is_empty() {
                    STATS.with(|stats| stats.borrow_mut().record(&damage, 0));
                    return PresentInfo {
                        draw_calls: 0,
                        damage_pixels: 0,
                        surface_pixels,
                        instances: 0,
                    };
                }
                let rendered = match (frame.as_ref(), engine.as_mut()) {
                    (Some(previous), Some(engine)) => CpuRasterizer::rasterize_damaged_with_engine(
                        previous,
                        &display,
                        *size,
                        Color::WHITE,
                        &damage,
                        engine,
                    ),
                    (None, Some(engine)) => CpuRasterizer::rasterize_with_engine(
                        &display,
                        *size,
                        Color::WHITE,
                        engine,
                    ),
                    (Some(previous), None) => {
                        CpuRasterizer::rasterize_damaged(previous, &display, *size, Color::WHITE, &damage)
                    }
                    (None, None) => CpuRasterizer::rasterize(&display, *size, Color::WHITE),
                };
                match rendered {
                    Ok(next) => {
                        put_cpu_frame(context, size, &next, &damage);
                        STATS.with(|stats| stats.borrow_mut().record(&damage, 0));
                        *frame = Some(next);
                        *last_display = Some(display);
                        PresentInfo {
                            draw_calls: 0,
                            damage_pixels: damage_area(&damage),
                            surface_pixels,
                            instances: 0,
                        }
                    }
                    Err(_) => {
                        STATS.with(|stats| stats.borrow_mut().record(&damage, 0));
                        PresentInfo {
                            draw_calls: 0,
                            damage_pixels: damage_area(&damage),
                            surface_pixels,
                            instances: 0,
                        }
                    }
                }
            }
            None => PresentInfo::default(),
        }
    })
}

fn put_cpu_frame(
    context: &CanvasRenderingContext2d,
    size: &RenderSize,
    frame: &CpuFrame,
    damage: &Damage,
) {
    if damage.is_full() {
        let mut rgba = Vec::with_capacity(frame.pixels.len() * 4);
        for (index, pixel) in frame.pixels.iter().enumerate() {
            rgba.extend_from_slice(&[
                ((pixel >> 16) & 0xff) as u8,
                ((pixel >> 8) & 0xff) as u8,
                (pixel & 0xff) as u8,
                frame.alpha.get(index).copied().unwrap_or(0xff),
            ]);
        }
        if let Ok(image) = ImageData::new_with_u8_clamped_array_and_sh(
            Clamped(&rgba),
            size.width,
            size.height,
        ) {
            let _ = context.put_image_data(&image, 0.0, 0.0);
        }
        return;
    }
    for rect in damage.rects() {
        let Some((x, y, width, height)) = pixel_rect(*rect, *size) else {
            continue;
        };
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height {
            let start = ((y + row) * size.width + x) as usize;
            let end = start + width as usize;
            for (offset, pixel) in frame.pixels[start..end].iter().enumerate() {
                rgba.extend_from_slice(&[
                    ((pixel >> 16) & 0xff) as u8,
                    ((pixel >> 8) & 0xff) as u8,
                    (pixel & 0xff) as u8,
                    frame
                        .alpha
                        .get(start + offset)
                        .copied()
                        .unwrap_or(0xff),
                ]);
            }
        }
        if let Ok(image) =
            ImageData::new_with_u8_clamped_array_and_sh(Clamped(&rgba), width, height)
        {
            let _ = context.put_image_data(&image, x as f64, y as f64);
        }
    }
}

fn pixel_rect(rect: Rect, size: RenderSize) -> Option<(u32, u32, u32, u32)> {
    if !rect.is_valid() || rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let left = rect.x.max(0.0).floor().min(size.width as f32) as u32;
    let top = rect.y.max(0.0).floor().min(size.height as f32) as u32;
    let right = rect.right().max(0.0).ceil().min(size.width as f32) as u32;
    let bottom = rect.bottom().max(0.0).ceil().min(size.height as f32) as u32;
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    (width > 0 && height > 0).then_some((left, top, width, height))
}

fn device_display(display: &DisplayList, dpr: f32) -> DisplayList {
    if (dpr - 1.0).abs() < f32::EPSILON {
        return display.clone();
    }
    let mut commands = Vec::with_capacity(display.commands.len() + 2);
    commands.push(DrawCommand::TransformPush {
        transform: Transform::scale(Point::new(dpr, dpr)),
    });
    commands.extend(display.commands.iter().cloned());
    commands.push(DrawCommand::TransformPop);
    DisplayList::from_commands(commands)
}
