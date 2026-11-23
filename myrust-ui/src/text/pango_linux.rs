//! Pango/Cairo text engine for Linux.
//!
//! Pango owns fontconfig matching, fallback, HarfBuzz shaping and line
//! breaking; Cairo rasterizes glyphs through the font's scaled font. The
//! engine keeps the layout and glyph contracts in `engine.rs` so Context,
//! the CPU rasterizer and the GL glyph atlas all consume the same shape.

use std::{
    collections::HashMap,
    ffi::{c_char, c_int, c_void},
    fs,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use pango::prelude::*;
use sha2::Digest;

use super::engine::{
    style_hash, Affinity, BaseDirection, CaretStop, DecorStroke, DecorationRequest, EngineId,
    FamilyScope, FontFamily, FontId, FontMetrics, GlyphMask, GlyphMaskFormat, GlyphRequest,
    LayoutGlyph, PositionGrid, ShapedLine, ShapedParagraph, ShapedRun, ShapeRequest, TextEngine,
    TextEngineError, TextParams, TextStyle,
};

const PANGO_SCALE: f32 = 1024.0;
const MAX_SCALED_FONTS: usize = 256;
const MAX_GLYPH: i32 = 2048;

static NEXT_ENGINE: AtomicU64 = AtomicU64::new(0x50414e47);

#[link(name = "pangocairo-1.0")]
unsafe extern "C" {
    fn pango_cairo_font_map_new() -> *mut pango::ffi::PangoFontMap;
    fn pango_cairo_font_get_scaled_font(
        font: *mut pango::ffi::PangoFont,
    ) -> *mut cairo::ffi::cairo_scaled_font_t;
    fn pango_cairo_context_set_font_options(
        context: *mut pango::ffi::PangoContext,
        options: *const cairo::ffi::cairo_font_options_t,
    );
    fn pango_font_get_hb_font(font: *mut pango::ffi::PangoFont) -> *mut c_void;
}

#[link(name = "harfbuzz")]
unsafe extern "C" {
    fn hb_font_get_nominal_glyph(
        font: *mut c_void,
        unicode: u32,
        glyph: *mut u32,
    ) -> c_int;
    fn hb_font_get_glyph_h_advance(font: *mut c_void, glyph: u32) -> i32;
}

#[repr(C)]
struct FcFontSet {
    nfont: c_int,
    sfont: c_int,
    fonts: *mut *mut c_void,
}

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcConfigGetCurrent() -> *mut c_void;
    fn FcConfigAppFontAddFile(config: *mut c_void, file: *const c_char) -> c_int;
    fn FcConfigGetFonts(config: *mut c_void, set: c_int) -> *mut FcFontSet;
    fn FcPatternDuplicate(pattern: *mut c_void) -> *mut c_void;
    fn FcPatternDel(pattern: *mut c_void, object: *const c_char) -> c_int;
    fn FcPatternAddString(
        pattern: *mut c_void,
        object: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn FcPatternGetString(
        pattern: *mut c_void,
        object: *const c_char,
        index: c_int,
        value: *mut *mut c_char,
    ) -> c_int;
    fn FcPatternDestroy(pattern: *mut c_void);
    fn FcFontSetAdd(set: *mut FcFontSet, font: *mut c_void) -> c_int;
}

const FC_SET_APPLICATION: c_int = 1;
const FC_RESULT_MATCH: c_int = 0;
const GIVEN_FAMILY: &[u8] = b"mygogivenfamily";

/// Fontconfig's application font set is process-wide, as in mygo's
/// fcAppFonts: registration from one engine is visible to the others.
static FONTCONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone)]
struct PangoFontRecord {
    font: pango::Font,
    size: f32,
    metrics: FontMetrics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScaledKey {
    font: FontId,
    scale_bits: u32,
    subpixel: bool,
}

struct ScaledFont(*mut cairo::ffi::cairo_scaled_font_t);

impl Drop for ScaledFont {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { cairo::ffi::cairo_scaled_font_destroy(self.0) };
        }
    }
}

struct XSettingsShared {
    desktop: Mutex<DesktopFonts>,
    dirty: AtomicBool,
    reads: AtomicUsize,
}

/// Watches the XSETTINGS manager on one dedicated Xlib connection. The
/// X server delivers property changes and manager replacement as events;
/// the thread parses the new settings and publishes them atomically, so
/// shaping only checks a dirty bit and never opens or touches X.
struct XSettingsWatcher {
    shared: Arc<XSettingsShared>,
    wake: Option<UnixStream>,
    thread: Option<thread::JoinHandle<()>>,
}

impl XSettingsWatcher {
    fn start() -> Self {
        let shared = Arc::new(XSettingsShared {
            desktop: Mutex::new(DesktopFonts::from_ini()),
            dirty: AtomicBool::new(false),
            reads: AtomicUsize::new(0),
        });
        if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
            return Self {
                shared,
                wake: None,
                thread: None,
            };
        }
        init_xlib_threads();
        let Ok((wake, wake_read)) = UnixStream::pair() else {
            return Self {
                shared,
                wake: None,
                thread: None,
            };
        };
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("myrust-xsettings".to_owned())
            .spawn(move || watch_xsettings(thread_shared, wake_read, ready_tx))
            .ok();
        if handle.is_none() {
            return Self {
                shared,
                wake: None,
                thread: None,
            };
        }
        let _ = ready_rx.recv_timeout(Duration::from_secs(2));
        Self {
            shared,
            wake: Some(wake),
            thread: handle,
        }
    }

    fn desktop(&self) -> DesktopFonts {
        self.shared
            .desktop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn take_dirty(&self) -> bool {
        self.shared.dirty.swap(false, Ordering::Acquire)
    }

    #[cfg(test)]
    fn reads(&self) -> usize {
        self.shared.reads.load(Ordering::Relaxed)
    }
}

impl Drop for XSettingsWatcher {
    fn drop(&mut self) {
        if let Some(wake) = self.wake.as_mut() {
            let _ = wake.write_all(&[0]);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn init_xlib_threads() {
    use std::sync::Once;

    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Ok(xlib) = x11_dl::xlib::Xlib::open() {
            unsafe {
                (xlib.XInitThreads)();
            }
        }
    });
}

fn publish_xsettings(shared: &Arc<XSettingsShared>, desktop: DesktopFonts) {
    let mut current = shared
        .desktop
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if *current != desktop {
        *current = desktop;
        shared.dirty.store(true, Ordering::Release);
    }
}

fn read_xsettings_from_owner(
    shared: &Arc<XSettingsShared>,
    xlib: &x11_dl::xlib::Xlib,
    display: *mut x11_dl::xlib::Display,
    owner: x11_dl::xlib::Window,
    property: x11_dl::xlib::Atom,
) {
    if owner == 0 {
        publish_xsettings(shared, DesktopFonts::from_ini());
        return;
    }
    shared.reads.fetch_add(1, Ordering::Relaxed);
    let settings = read_xsettings_property_from(xlib, display, owner, property)
        .and_then(|data| parse_xsettings(&data));
    publish_xsettings(shared, DesktopFonts::with_xsettings(settings));
}

fn watch_xsettings(
    shared: Arc<XSettingsShared>,
    mut wake: UnixStream,
    ready: mpsc::SyncSender<()>,
) {
    use std::os::fd::AsRawFd;
    use x11_dl::xlib::{PropertyChangeMask, StructureNotifyMask, XEvent, Xlib};

    const PROPERTY_NOTIFY: c_int = x11_dl::xlib::PropertyNotify;
    const DESTROY_NOTIFY: c_int = x11_dl::xlib::DestroyNotify;
    const CLIENT_MESSAGE: c_int = x11_dl::xlib::ClientMessage;

    let Ok(xlib) = Xlib::open() else {
        publish_xsettings(&shared, DesktopFonts::from_ini());
        let _ = ready.send(());
        return;
    };
    let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
    if display.is_null() {
        publish_xsettings(&shared, DesktopFonts::from_ini());
        let _ = ready.send(());
        return;
    }
    let screen = unsafe { (xlib.XDefaultScreen)(display) };
    let root = unsafe { (xlib.XDefaultRootWindow)(display) };
    let Ok(selection_name) = std::ffi::CString::new(format!("_XSETTINGS_S{screen}")) else {
        unsafe { (xlib.XCloseDisplay)(display) };
        publish_xsettings(&shared, DesktopFonts::from_ini());
        let _ = ready.send(());
        return;
    };
    let Ok(property_name) = std::ffi::CString::new("_XSETTINGS_SETTINGS") else {
        unsafe { (xlib.XCloseDisplay)(display) };
        publish_xsettings(&shared, DesktopFonts::from_ini());
        let _ = ready.send(());
        return;
    };
    let Ok(manager_name) = std::ffi::CString::new("MANAGER") else {
        unsafe { (xlib.XCloseDisplay)(display) };
        publish_xsettings(&shared, DesktopFonts::from_ini());
        let _ = ready.send(());
        return;
    };
    let selection = unsafe { (xlib.XInternAtom)(display, selection_name.as_ptr(), 0) };
    let property = unsafe { (xlib.XInternAtom)(display, property_name.as_ptr(), 0) };
    let manager = unsafe { (xlib.XInternAtom)(display, manager_name.as_ptr(), 0) };
    unsafe {
        (xlib.XSelectInput)(display, root, StructureNotifyMask);
    }
    let mut owner = unsafe { (xlib.XGetSelectionOwner)(display, selection) };
    if owner != 0 {
        unsafe {
            (xlib.XSelectInput)(
                display,
                owner,
                PropertyChangeMask | StructureNotifyMask,
            );
        }
    }
    read_xsettings_from_owner(&shared, &xlib, display, owner, property);
    unsafe {
        (xlib.XSync)(display, 0);
    }
    let _ = ready.send(());
    let x_fd = unsafe { (xlib.XConnectionNumber)(display) };
    let wake_fd = wake.as_raw_fd();
    let mut wake_buf = [0_u8; 1];
    loop {
        while unsafe { (xlib.XPending)(display) } > 0 {
            let mut event: XEvent = unsafe { std::mem::zeroed() };
            unsafe {
                (xlib.XNextEvent)(display, &mut event);
            }
            match unsafe { event.type_ } {
                PROPERTY_NOTIFY => {
                    let event = unsafe { event.property };
                    if event.window == owner && event.atom == property {
                        read_xsettings_from_owner(&shared, &xlib, display, owner, property);
                    }
                }
                DESTROY_NOTIFY => {
                    let event = unsafe { event.destroy_window };
                    if event.window == owner {
                        owner = unsafe { (xlib.XGetSelectionOwner)(display, selection) };
                        if owner != 0 {
                            unsafe {
                                (xlib.XSelectInput)(
                                    display,
                                    owner,
                                    PropertyChangeMask | StructureNotifyMask,
                                );
                            }
                        }
                        read_xsettings_from_owner(&shared, &xlib, display, owner, property);
                    }
                }
                CLIENT_MESSAGE => {
                    let event = unsafe { event.client_message };
                    if event.message_type == manager
                        && event.format == 32
                        && event.data.get_long(0) as x11_dl::xlib::Atom == selection
                    {
                        owner = unsafe { (xlib.XGetSelectionOwner)(display, selection) };
                        if owner != 0 {
                            unsafe {
                                (xlib.XSelectInput)(
                                    display,
                                    owner,
                                    PropertyChangeMask | StructureNotifyMask,
                                );
                            }
                        }
                        read_xsettings_from_owner(&shared, &xlib, display, owner, property);
                    }
                }
                _ => {}
            }
        }
        let mut fds = [
            libc::pollfd {
                fd: x_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let status = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if status < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let _ = wake.read(&mut wake_buf);
            break;
        }
    }
    unsafe {
        (xlib.XCloseDisplay)(display);
    }
}

/// Pango text stack: fontconfig, HarfBuzz, line breaking and Cairo masks.
pub struct PangoEngine {
    id: EngineId,
    generation: u64,
    font_map: pango::FontMap,
    context: pango::Context,
    fonts: HashMap<FontId, PangoFontRecord>,
    native_fonts: HashMap<usize, FontId>,
    font_cache: HashMap<u64, FontId>,
    scaled: HashMap<ScaledKey, ScaledFont>,
    next_font: u64,
    registered: Vec<FontFamily>,
    ui_family: String,
    antialias: i32,
    hint_style: i32,
    subpixel_order: i32,
    desktop: DesktopFonts,
    xsettings: XSettingsWatcher,
}

impl std::fmt::Debug for PangoEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PangoEngine")
            .field("id", &self.id)
            .field("fonts", &self.fonts.len())
            .finish_non_exhaustive()
    }
}

impl PangoEngine {
    /// Creates a Pango context on an engine-owned font map.
    pub fn new() -> Result<Self, TextEngineError> {
        let map_ptr = unsafe { pango_cairo_font_map_new() };
        if map_ptr.is_null() {
            return Err(TextEngineError::Rejected(
                "pango_cairo_font_map_new returned null".to_owned(),
            ));
        }
        let font_map: pango::FontMap = unsafe {
            pango::glib::translate::from_glib_full(map_ptr)
        };
        let context = font_map.create_context();
        let xsettings = XSettingsWatcher::start();
        let desktop = xsettings.desktop();
        let engine = Self {
            id: EngineId(NEXT_ENGINE.fetch_add(1, Ordering::Relaxed)),
            generation: 0,
            font_map,
            context,
            fonts: HashMap::new(),
            native_fonts: HashMap::new(),
            font_cache: HashMap::new(),
            scaled: HashMap::new(),
            next_font: 1,
            registered: Vec::new(),
            ui_family: desktop.ui_family.clone(),
            antialias: desktop.antialias,
            hint_style: desktop.hint_style,
            subpixel_order: desktop.subpixel_order,
            desktop,
            xsettings,
        };
        engine.apply_font_options();
        Ok(engine)
    }

    fn apply_font_options(&self) {
        // MyGo rounds glyph positions to whole device pixels
        // (`pango_context_set_round_glyph_positions`): cairo then rasterizes
        // each glyph on the same grid the layout reports, instead of at
        // fractional pens with paler, wider antialiasing.
        self.context.set_round_glyph_positions(true);
        unsafe {
            let options = cairo::ffi::cairo_font_options_create();
            cairo::ffi::cairo_font_options_set_antialias(options, self.antialias);
            cairo::ffi::cairo_font_options_set_hint_style(options, self.hint_style);
            cairo::ffi::cairo_font_options_set_hint_metrics(
                options,
                cairo::ffi::HINT_METRICS_ON,
            );
            cairo::ffi::cairo_font_options_set_subpixel_order(options, self.subpixel_order);
            let context = self.context.as_ptr();
            pango_cairo_context_set_font_options(context, options);
            cairo::ffi::cairo_font_options_destroy(options);
        }
    }

    fn refresh_desktop_settings(&mut self) {
        if !self.xsettings.take_dirty() {
            return;
        }
        let desktop = self.xsettings.desktop();
        if desktop == self.desktop {
            return;
        }
        self.ui_family = desktop.ui_family.clone();
        self.antialias = desktop.antialias;
        self.hint_style = desktop.hint_style;
        self.subpixel_order = desktop.subpixel_order;
        self.desktop = desktop;
        self.scaled.clear();
        self.font_cache.clear();
        self.descs_changed();
        self.apply_font_options();
        self.context.changed();
        self.font_map.changed();
        self.generation = self.generation.saturating_add(1);
    }

    fn description(&self, style: &TextStyle) -> pango::FontDescription {
        let mut description = pango::FontDescription::new();
        description.set_family(&self.family_list(style));
        description.set_weight(pango::Weight::__Unknown(i32::from(style.weight)));
        description.set_style(if style.italic {
            pango::Style::Italic
        } else {
            pango::Style::Normal
        });
        description.set_absolute_size(f64::from(style.size.max(1.0)) * f64::from(PANGO_SCALE));
        description
    }

    fn family_list(&self, style: &TextStyle) -> String {
        if let Some(family) = style.family.as_deref().filter(|name| !name.is_empty()) {
            return match family.to_ascii_lowercase().as_str() {
                "system-ui" => self.system_ui_list(),
                "sans-serif" | "serif" | "monospace" | "cursive" | "fantasy" => {
                    family.to_owned()
                }
                _ => family.to_owned(),
            };
        }
        if style.mono {
            "monospace".to_owned()
        } else {
            self.system_ui_list()
        }
    }

    fn system_ui_list(&self) -> String {
        if self.ui_family.is_empty() {
            "sans-serif".to_owned()
        } else {
            format!("{},sans-serif", self.ui_family)
        }
    }

    fn font_for(&mut self, style: &TextStyle) -> Option<FontId> {
        let key = style_hash(style);
        if let Some(font) = self.font_cache.get(&key) {
            return Some(*font);
        }
        let description = self.description(style);
        let font = self.font_map.load_font(&self.context, &description)?;
        let id = self.intern_font(font, style.size);
        self.font_cache.insert(key, id);
        Some(id)
    }

    fn intern_font(&mut self, font: pango::Font, fallback_size: f32) -> FontId {
        let native = font.as_ptr() as usize;
        if let Some(id) = self.native_fonts.get(&native) {
            return *id;
        }
        let size = font
            .describe_with_absolute_size()
            .size()
            .max(1) as f32
            / PANGO_SCALE;
        let metrics = pango_metrics(&font, size.max(1.0));
        let id = FontId(self.next_font);
        self.next_font = self.next_font.saturating_add(1);
        self.native_fonts.insert(native, id);
        self.fonts.insert(
            id,
            PangoFontRecord {
                font,
                size: if size > 0.0 { size } else { fallback_size.max(1.0) },
                metrics,
            },
        );
        id
    }

    fn attributes<'a>(&self, request: &ShapeRequest<'a>) -> Option<pango::AttrList> {
        let mut list = None;
        let mut push = |attribute: pango::Attribute| {
            let list = list.get_or_insert_with(pango::AttrList::new);
            list.insert(attribute);
        };
        if request.style.letter_spacing.abs() > f32::EPSILON {
            let mut attribute: pango::Attribute =
                pango::AttrInt::new_letter_spacing(
                    (request.style.letter_spacing * PANGO_SCALE).round() as i32,
                )
                .into();
            attribute.set_start_index(0);
            attribute.set_end_index(request.text.len() as u32);
            push(attribute);
        }
        for span in request.spans {
            let start = span.start.min(request.text.len()) as u32;
            let end = span.end.min(request.text.len()) as u32;
            if start >= end {
                continue;
            }
            let style = &span.style;
            let mut family: pango::Attribute =
                pango::AttrString::new_family(&self.family_list(style)).into();
            family.set_start_index(start);
            family.set_end_index(end);
            push(family);

            let mut size: pango::Attribute = pango::AttrSize::new_size_absolute(
                (style.size.max(1.0) * PANGO_SCALE).round() as i32,
            )
            .into();
            size.set_start_index(start);
            size.set_end_index(end);
            push(size);

            let mut weight: pango::Attribute =
                pango::AttrInt::new_weight(pango::Weight::__Unknown(i32::from(style.weight)))
                    .into();
            weight.set_start_index(start);
            weight.set_end_index(end);
            push(weight);

            let mut slant: pango::Attribute = pango::AttrInt::new_style(if style.italic {
                pango::Style::Italic
            } else {
                pango::Style::Normal
            })
            .into();
            slant.set_start_index(start);
            slant.set_end_index(end);
            push(slant);

            if style.letter_spacing.abs() > f32::EPSILON {
                let mut spacing: pango::Attribute = pango::AttrInt::new_letter_spacing(
                    (style.letter_spacing * PANGO_SCALE).round() as i32,
                )
                .into();
                spacing.set_start_index(start);
                spacing.set_end_index(end);
                push(spacing);
            }
            if let Some(width) = span.object_width.filter(|width| *width > 0.0) {
                let rect = pango::Rectangle::new(0, 0, (width * PANGO_SCALE) as i32, 0);
                let mut shape: pango::Attribute = pango::AttrShape::new(&rect, &rect).into();
                shape.set_start_index(start);
                shape.set_end_index(end);
                push(shape);
            }
        }
        list
    }

    fn shape_line(
        &mut self,
        text: &str,
        line: &pango::LayoutLine,
    ) -> (ShapedLine, f32, f32) {
        let start = byte_at(line.start_index(), text.len());
        let end = byte_at(line.start_index() + line.length(), text.len());
        let mut runs = Vec::new();
        let mut x = 0.0_f32;
        let mut line_rtl = false;
        let mut ascent = 0.0_f32;
        let mut descent = 0.0_f32;
        let mut line_height = 0.0_f32;
        for run in line.runs() {
            let item = run.item();
            let raw_item: *mut pango::ffi::PangoItem = item.as_ptr();
            let raw_font = unsafe { (*raw_item).analysis.font };
            if raw_font.is_null() {
                continue;
            }
            let font = unsafe {
                pango::glib::translate::from_glib_none::<
                    *mut pango::ffi::PangoFont,
                    pango::Font,
                >(raw_font)
            };
            let font_id = self.intern_font(font, 14.0);
            let record = self.fonts.get(&font_id).expect("interned font");
            ascent = ascent.max(record.metrics.ascent);
            descent = descent.max(record.metrics.descent);
            line_height = line_height.max(record.metrics.line_height);
            let level = unsafe { (*raw_item).analysis.level };
            line_rtl |= level % 2 == 1;
            let item_start = byte_at(item.offset(), text.len());
            let item_end = byte_at(item.offset() + item.length(), text.len());
            let range = item_start.min(item_end)..item_start.max(item_end);
            let glyphs = run.glyph_string();
            let infos = glyphs.glyph_info();
            let clusters = glyphs.log_clusters();
            let native = record.font.as_ptr();
            let mut out = Vec::with_capacity(infos.len());
            let mut cluster_offsets = Vec::with_capacity(infos.len());
            for (index, _info) in infos.iter().enumerate() {
                let cluster = byte_at(item.offset() + clusters[index], text.len());
                cluster_offsets.push(cluster);
            }
            for (index, info) in infos.iter().enumerate() {
                let mut glyph = info.glyph();
                let mut width = info.geometry().width();
                let cluster = cluster_offsets[index];
                if glyph == pango::ffi::PANGO_GLYPH_EMPTY {
                    if let Some(character) = text[cluster.min(text.len())..].chars().next() {
                        if character.is_whitespace() {
                            if let Some((space, advance)) = space_glyph(native, character) {
                                glyph = space;
                                width = advance;
                            }
                        }
                    }
                }
                if glyph == pango::ffi::PANGO_GLYPH_EMPTY {
                    if text[cluster.min(text.len())..].chars().next().is_some_and(char::is_whitespace) {
                        // Whitespace remains measurable even when the font
                        // exposes no nominal space glyph to HarfBuzz.
                        let advance = width.max(0) as f32 / PANGO_SCALE;
                        x += advance;
                    }
                    continue;
                }
                let glyph_x = x + info.geometry().x_offset() as f32 / PANGO_SCALE;
                let glyph_y = -(info.geometry().y_offset() as f32) / PANGO_SCALE;
                let advance = width as f32 / PANGO_SCALE;
                let cluster_end = cluster_offsets
                    .iter()
                    .copied()
                    .filter(|offset| *offset > cluster)
                    .min()
                    .unwrap_or(item_end)
                    .min(item_end);
                let cluster_range = cluster..cluster_end.max(cluster);
                out.push(LayoutGlyph {
                    glyph_id: glyph,
                    cluster: Some(cluster_range),
                    x: glyph_x,
                    y: glyph_y,
                    advance,
                    rtl: level % 2 == 1,
                    font: font_id,
                });
                x += advance;
            }
            if !out.is_empty() {
                runs.push(ShapedRun {
                    font: font_id,
                    level,
                    range,
                    glyphs: out,
                });
            }
        }
        let (logical, _) = line.extents();
        let width = logical.width() as f32 / PANGO_SCALE;
        let mut carets = Vec::new();
        for run in &runs {
            for glyph in &run.glyphs {
                let Some(cluster) = glyph.cluster.clone() else {
                    continue;
                };
                if glyph.rtl {
                    carets.push(CaretStop {
                        offset: cluster.end,
                        affinity: Affinity::Downstream,
                        x: glyph.x,
                    });
                    carets.push(CaretStop {
                        offset: cluster.start,
                        affinity: Affinity::Upstream,
                        x: glyph.x + glyph.advance,
                    });
                } else {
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
        let width = width.abs().max(0.0);
        carets.push(CaretStop {
            offset: if line_rtl { start } else { end },
            affinity: Affinity::Upstream,
            x: if line_rtl { width } else { 0.0 },
        });
        carets.push(CaretStop {
            offset: if line_rtl { end } else { start },
            affinity: Affinity::Upstream,
            x: if line_rtl { 0.0 } else { width },
        });
        carets.sort_by(|left, right| left.x.total_cmp(&right.x));
        carets.dedup_by(|left, right| {
            left.x == right.x && left.offset == right.offset && left.affinity == right.affinity
        });
        (
            ShapedLine {
                range: start..end,
                runs,
                width,
                x_offset: 0.0,
                carets,
            },
            ascent,
            descent,
        )
    }

    fn scaled_font(&mut self, font: FontId, scale: f32, subpixel: bool) -> *mut cairo::ffi::cairo_scaled_font_t {
        let key = ScaledKey {
            font,
            scale_bits: scale.max(1.0).to_bits(),
            subpixel,
        };
        if let Some(scaled) = self.scaled.get(&key) {
            return scaled.0;
        }
        if self.scaled.len() >= MAX_SCALED_FONTS {
            self.scaled.clear();
        }
        let Some(record) = self.fonts.get(&font) else {
            return std::ptr::null_mut();
        };
        let native = record.font.as_ptr();
        let base = unsafe { pango_cairo_font_get_scaled_font(native) };
        if base.is_null() {
            return std::ptr::null_mut();
        }
        let mut matrix = cairo::ffi::cairo_matrix_t {
            xx: 1.0,
            yx: 0.0,
            xy: 0.0,
            yy: 1.0,
            x0: 0.0,
            y0: 0.0,
        };
        unsafe { cairo::ffi::cairo_scaled_font_get_font_matrix(base, &mut matrix) };
        let multiplier = scale.max(0.01) / record.size.max(0.01);
        matrix.xx *= f64::from(multiplier);
        matrix.yx *= f64::from(multiplier);
        matrix.xy *= f64::from(multiplier);
        matrix.yy *= f64::from(multiplier);
        let ctm = cairo::ffi::cairo_matrix_t {
            xx: 1.0,
            yx: 0.0,
            xy: 0.0,
            yy: 1.0,
            x0: 0.0,
            y0: 0.0,
        };
        let options = unsafe { cairo::ffi::cairo_font_options_create() };
        unsafe { cairo::ffi::cairo_scaled_font_get_font_options(base, options) };
        unsafe {
            cairo::ffi::cairo_font_options_set_antialias(
                options,
                if subpixel {
                    self.antialias
                } else {
                    cairo::ffi::ANTIALIAS_GRAY
                },
            );
            cairo::ffi::cairo_font_options_set_subpixel_order(
                options,
                self.subpixel_order,
            );
        }
        let face = unsafe { cairo::ffi::cairo_scaled_font_get_font_face(base) };
        let scaled = unsafe {
            cairo::ffi::cairo_scaled_font_create(face, &matrix, &ctm, options)
        };
        unsafe { cairo::ffi::cairo_font_options_destroy(options) };
        if scaled.is_null() {
            return std::ptr::null_mut();
        }
        let status = unsafe { cairo::ffi::cairo_scaled_font_status(scaled) };
        if status != cairo::ffi::STATUS_SUCCESS {
            unsafe { cairo::ffi::cairo_scaled_font_destroy(scaled) };
            return std::ptr::null_mut();
        }
        self.scaled.insert(key, ScaledFont(scaled));
        scaled
    }

    fn draw_glyph(&mut self, font: FontId, glyph: u32, scale: f32, dx: f32, subpixel: bool) -> GlyphMask {
        if glyph == 0 || glyph == pango::ffi::PANGO_GLYPH_EMPTY || glyph & pango::GLYPH_UNKNOWN_FLAG != 0 {
            return GlyphMask::empty();
        }
        let scaled = self.scaled_font(font, scale, subpixel);
        if scaled.is_null() {
            return GlyphMask::empty();
        }
        let cairo_glyph = cairo::ffi::cairo_glyph_t {
            index: u64::from(glyph),
            x: 0.0,
            y: 0.0,
        };
        let mut extents = cairo::ffi::cairo_text_extents_t {
            x_bearing: 0.0,
            y_bearing: 0.0,
            width: 0.0,
            height: 0.0,
            x_advance: 0.0,
            y_advance: 0.0,
        };
        unsafe {
            cairo::ffi::cairo_scaled_font_glyph_extents(
                scaled,
                &cairo_glyph,
                1,
                &mut extents,
            )
        };
        if extents.width <= 0.0 || extents.height <= 0.0 {
            return GlyphMask::empty();
        }
        let pad = if subpixel { 2 } else { 1 };
        let left = (extents.x_bearing + f64::from(dx)).floor() as i32 - pad;
        let top = extents.y_bearing.floor() as i32 - pad;
        let right = (extents.x_bearing + extents.width + f64::from(dx)).ceil() as i32 + pad;
        let bottom = (extents.y_bearing + extents.height).ceil() as i32 + pad;
        let width = right - left;
        let height = bottom - top;
        if width <= 0 || height <= 0 || width > MAX_GLYPH || height > MAX_GLYPH {
            return GlyphMask::empty();
        }
        let surface = unsafe {
            cairo::ffi::cairo_image_surface_create(
                cairo::ffi::FORMAT_A_RGB32,
                width,
                height,
            )
        };
        if surface.is_null() {
            return GlyphMask::empty();
        }
        let context = unsafe { cairo::ffi::cairo_create(surface) };
        let glyph = cairo::ffi::cairo_glyph_t {
            index: u64::from(glyph),
            x: f64::from(dx) - f64::from(left),
            y: -f64::from(top),
        };
        unsafe {
            cairo::ffi::cairo_set_scaled_font(context, scaled);
            cairo::ffi::cairo_set_source_rgba(context, 1.0, 1.0, 1.0, 1.0);
            cairo::ffi::cairo_show_glyphs(context, &glyph, 1);
            cairo::ffi::cairo_destroy(context);
            cairo::ffi::cairo_surface_flush(surface);
        }
        let data = unsafe { cairo::ffi::cairo_image_surface_get_data(surface) };
        let stride = unsafe { cairo::ffi::cairo_image_surface_get_stride(surface) } as usize;
        if data.is_null() {
            unsafe { cairo::ffi::cairo_surface_destroy(surface) };
            return GlyphMask::empty();
        }
        let row_len = width as usize * 4;
        let (pixels, format) = if subpixel {
            let mut out = vec![0_u8; width as usize * height as usize * 4];
            for row in 0..height as usize {
                let source = unsafe { std::slice::from_raw_parts(data.add(row * stride), row_len) };
                for column in 0..width as usize {
                    let source = &source[column * 4..column * 4 + 4];
                    let destination = &mut out[(row * width as usize + column) * 4..][..4];
                    destination[0] = source[2];
                    destination[1] = source[1];
                    destination[2] = source[0];
                    destination[3] = ((u16::from(source[0])
                        + u16::from(source[1])
                        + u16::from(source[2])
                        + 1)
                        / 3) as u8;
                }
            }
            (out, GlyphMaskFormat::Subpixel)
        } else {
            let mut color = false;
            'rows: for row in 0..height as usize {
                let source = unsafe { std::slice::from_raw_parts(data.add(row * stride), row_len) };
                for pixel in source.as_chunks::<4>().0 {
                    if pixel[0] != pixel[3] || pixel[1] != pixel[3] || pixel[2] != pixel[3] {
                        color = true;
                        break 'rows;
                    }
                }
            }
            if color {
                let mut out = vec![0_u8; width as usize * height as usize * 4];
                for row in 0..height as usize {
                    let source = unsafe { std::slice::from_raw_parts(data.add(row * stride), row_len) };
                    for column in 0..width as usize {
                        let source = &source[column * 4..column * 4 + 4];
                        let destination = &mut out[(row * width as usize + column) * 4..][..4];
                        destination[0] = source[2];
                        destination[1] = source[1];
                        destination[2] = source[0];
                        destination[3] = source[3];
                    }
                }
                (out, GlyphMaskFormat::Color)
            } else {
                let mut out = vec![0_u8; width as usize * height as usize];
                for row in 0..height as usize {
                    let source = unsafe { std::slice::from_raw_parts(data.add(row * stride), row_len) };
                    for column in 0..width as usize {
                        out[row * width as usize + column] = source[column * 4 + 3];
                    }
                }
                (out, GlyphMaskFormat::Alpha)
            }
        };
        unsafe { cairo::ffi::cairo_surface_destroy(surface) };
        GlyphMask {
            left,
            top,
            width: width as u32,
            height: height as u32,
            format,
            pixels,
        }
    }

    fn cache_file(&self, data: &[u8]) -> Result<PathBuf, TextEngineError> {
        let digest = sha2::Sha256::digest(data);
        let root = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let directory = root.join("myrust").join("fonts");
        fs::create_dir_all(&directory).map_err(|error| {
            TextEngineError::Rejected(format!("cannot create font cache directory: {error}"))
        })?;
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = directory.join(format!("{name}.ttf"));
        if !path.exists() {
            fs::write(&path, data).map_err(|error| {
                TextEngineError::Rejected(format!("cannot write cached font: {error}"))
            })?;
        }
        Ok(path)
    }
}

impl TextEngine for PangoEngine {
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
            .map(|record| record.metrics)
            .unwrap_or_else(|| FontMetrics::approximate(14.0))
    }

    fn shape(&mut self, request: ShapeRequest<'_>) -> Option<ShapedParagraph> {
        self.refresh_desktop_settings();
        if request.text.is_empty() {
            return None;
        }
        match request.base_direction {
            BaseDirection::Auto => {}
            BaseDirection::LeftToRight => {
                self.context.set_base_dir(pango::Direction::Ltr);
            }
            BaseDirection::RightToLeft => {
                self.context.set_base_dir(pango::Direction::Rtl);
            }
        }
        let description = self.description(request.style);
        let layout = pango::Layout::new(&self.context);
        layout.set_auto_dir(matches!(request.base_direction, BaseDirection::Auto));
        layout.set_font_description(Some(&description));
        layout.set_text(request.text);
        if let Some(attributes) = self.attributes(&request) {
            layout.set_attributes(Some(&attributes));
        }
        if request.tab_stop > 0.0 {
            let mut tabs = pango::TabArray::new(1, false);
            tabs.set_tab(
                0,
                pango::TabAlign::Left,
                (request.tab_stop * PANGO_SCALE).round() as i32,
            );
            layout.set_tabs(Some(&tabs));
        }
        if let Some(width) = request.width.filter(|width| *width > 0.0 && width.is_finite()) {
            let mut width = (width * PANGO_SCALE).ceil() as i64;
            if request.style.letter_spacing > 0.0 {
                width += (request.style.letter_spacing * PANGO_SCALE).round() as i64;
            }
            layout.set_width(width.clamp(1, i64::from(i32::MAX)) as i32);
            layout.set_wrap(if request.whole_words {
                pango::WrapMode::Word
            } else {
                pango::WrapMode::WordChar
            });
        }
        let mut lines = Vec::new();
        let mut width = 0.0_f32;
        let mut ascent = 0.0_f32;
        let mut descent = 0.0_f32;
        let mut line_height = 0.0_f32;
        let mut unsupported = 0usize;
        for index in 0..layout.line_count() {
            let Some(line) = layout.line_readonly(index) else {
                continue;
            };
            let (shaped, line_ascent, line_descent) = self.shape_line(request.text, &line);
            width = width.max(shaped.width);
            ascent = ascent.max(line_ascent);
            descent = descent.max(line_descent);
            let font = shaped
                .runs
                .first()
                .and_then(|run| self.fonts.get(&run.font))
                .map(|record| record.metrics.line_height)
                .unwrap_or(request.style.size.max(1.0));
            line_height = line_height.max(font);
            unsupported += shaped
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter())
                .filter(|glyph| glyph.glyph_id & pango::GLYPH_UNKNOWN_FLAG != 0)
                .count();
            lines.push(shaped);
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
        Some(ShapedParagraph {
            lines,
            width,
            height: line_height * layout.line_count() as f32,
            ascent,
            line_height,
            unsupported_glyphs: unsupported,
        })
    }

    fn glyph(&mut self, request: GlyphRequest<'_>) -> GlyphMask {
        self.draw_glyph(
            request.font,
            request.glyph_id,
            request.size,
            request.dx,
            request.subpixel,
        )
    }

    fn positions(&self, _font: FontId, _scale: f32, _subpixel: bool) -> PositionGrid {
        PositionGrid::INTEGER
    }

    fn baseline(&self, y: f32) -> f32 {
        (y + 1e-3).floor()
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
        true
    }

    fn subpixel(&self) -> bool {
        self.antialias == cairo::ffi::ANTIALIAS_SUBPIXEL
    }

    fn text_params(&self) -> TextParams {
        TextParams::default()
    }

    fn register_font(
        &mut self,
        data: Arc<[u8]>,
        family: Option<&str>,
    ) -> Result<(), TextEngineError> {
        let path = self.cache_file(&data)?;
        let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| TextEngineError::Rejected("font path has a NUL byte".to_owned()))?;
        let _fontconfig = FONTCONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let config = unsafe { FcConfigGetCurrent() };
        let added = unsafe {
            !config.is_null() && FcConfigAppFontAddFile(config, c_path.as_ptr()) != 0
        };
        if !added {
            return Err(TextEngineError::Rejected(
                "fontconfig rejected the cached font".to_owned(),
            ));
        }
        if let Some(family) = family.map(str::trim).filter(|family| !family.is_empty()) {
            let aliased = unsafe {
                add_font_family(config, path.to_string_lossy().as_ref(), family)
            };
            if !aliased {
                return Err(TextEngineError::Rejected(
                    "fontconfig rejected the family alias".to_owned(),
                ));
            }
        }
        drop(_fontconfig);
        self.font_map.changed();
        self.context.changed();
        self.descs_changed();
        let family = family
            .map(str::trim)
            .filter(|family| !family.is_empty())
            .unwrap_or("application font");
        self.registered.push(FontFamily {
            name: family.to_owned(),
            monospaced: false,
        });
        self.generation = self.generation.saturating_add(1);
        Ok(())
    }

    fn families(&mut self, scope: FamilyScope) -> Vec<FontFamily> {
        match scope {
            FamilyScope::Application => self.registered.clone(),
            FamilyScope::System => self
                .font_map
                .list_families()
                .into_iter()
                .filter(|family| {
                    let name = family.name();
                    !matches!(
                        name.as_str(),
                        "Sans" | "Serif" | "Monospace" | "System-ui"
                            | "sans-serif" | "serif" | "monospace" | "system-ui"
                    )
                })
                .map(|family| FontFamily {
                    name: family.name().to_string(),
                    monospaced: family.is_monospace(),
                })
                .collect(),
        }
    }
}

impl PangoEngine {
    fn descs_changed(&mut self) {
        self.font_cache.clear();
    }
}

fn byte_at(index: i32, length: usize) -> usize {
    (index.max(0) as usize).min(length)
}

fn pango_metrics(font: &pango::Font, size: f32) -> FontMetrics {
    let metrics = font.metrics(None);
    let ascent = metrics.ascent() as f32 / PANGO_SCALE;
    let descent = metrics.descent() as f32 / PANGO_SCALE;
    let height = metrics.height() as f32 / PANGO_SCALE;
    FontMetrics {
        ascent,
        descent,
        line_gap: (height - ascent - descent).max(0.0),
        line_height: if height > 0.0 {
            height
        } else {
            (ascent + descent + 3.0).max(size + 3.0)
        },
        underline_top: metrics.underline_position() as f32 / PANGO_SCALE,
        underline_thickness: metrics.underline_thickness() as f32 / PANGO_SCALE,
        strike_top: metrics.strikethrough_position() as f32 / PANGO_SCALE,
        strike_thickness: metrics.strikethrough_thickness() as f32 / PANGO_SCALE,
        shaded: false,
        thin: false,
        thickens: false,
        color: true,
    }
}

fn space_glyph(font: *mut pango::ffi::PangoFont, character: char) -> Option<(u32, i32)> {
    if font.is_null() {
        return None;
    }
    let hb = unsafe { pango_font_get_hb_font(font) };
    if hb.is_null() {
        return None;
    }
    let mut glyph = 0_u32;
    let found = unsafe { hb_font_get_nominal_glyph(hb, character as u32, &mut glyph) };
    if found == 0 || glyph == 0 {
        return None;
    }
    Some((glyph, unsafe { hb_font_get_glyph_h_advance(hb, glyph) }))
}

/// Adds the faces of an application font again under a family the app gives
/// them alone, mirroring mygo's addFamily: the family holds only files
/// registered under it, matched by weight and style among them.
unsafe fn add_font_family(config: *mut c_void, path: &str, family: &str) -> bool {
    let set = unsafe { FcConfigGetFonts(config, FC_SET_APPLICATION) };
    if set.is_null() || unsafe { (*set).nfont } <= 0 {
        return false;
    }
    let given = std::ffi::CString::new(GIVEN_FAMILY).unwrap();
    let file_name = std::ffi::CString::new("file").unwrap();
    let family_name = std::ffi::CString::new("family").unwrap();
    let family_lang_name = std::ffi::CString::new("familylang").unwrap();
    let alias = std::ffi::CString::new(family).unwrap();
    let mut faces = Vec::new();
    let mut own_family = None;
    for index in 0..unsafe { (*set).nfont } as usize {
        let pattern = unsafe { *(*set).fonts.add(index) };
        let mut file = std::ptr::null_mut();
        if unsafe { FcPatternGetString(pattern, file_name.as_ptr(), 0, &mut file) } != FC_RESULT_MATCH
            || file.is_null()
        {
            continue;
        }
        let file = unsafe { std::ffi::CStr::from_ptr(file) };
        if file.to_string_lossy() != path {
            continue;
        }
        let mut face_family = std::ptr::null_mut();
        if own_family.is_none()
            && unsafe { FcPatternGetString(pattern, family_name.as_ptr(), 0, &mut face_family) }
                == FC_RESULT_MATCH
            && !face_family.is_null()
        {
            own_family = Some(unsafe { std::ffi::CStr::from_ptr(face_family) }.to_string_lossy().into_owned());
        }
        let mut face_given = std::ptr::null_mut();
        if unsafe { FcPatternGetString(pattern, given.as_ptr(), 0, &mut face_given) } != FC_RESULT_MATCH
            || face_given.is_null()
        {
            faces.push(pattern);
        } else if unsafe { std::ffi::CStr::from_ptr(face_given) }
            .to_string_lossy()
            .eq_ignore_ascii_case(family)
        {
            return true;
        }
    }
    if own_family
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(family))
    {
        return true;
    }
    if faces.is_empty() {
        return false;
    }
    for pattern in faces {
        let alias_pattern = unsafe { FcPatternDuplicate(pattern) };
        if alias_pattern.is_null() {
            return false;
        }
        unsafe {
            FcPatternDel(alias_pattern, family_name.as_ptr());
            FcPatternDel(alias_pattern, family_lang_name.as_ptr());
        }
        let added = unsafe {
            FcPatternAddString(alias_pattern, family_name.as_ptr(), alias.as_ptr()) != 0
                && FcPatternAddString(alias_pattern, family_lang_name.as_ptr(), c"en".as_ptr()) != 0
                && FcPatternAddString(alias_pattern, given.as_ptr(), alias.as_ptr()) != 0
                && FcFontSetAdd(set, alias_pattern) != 0
        };
        if !added {
            unsafe { FcPatternDestroy(alias_pattern) };
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DesktopFonts {
    ui_family: String,
    antialias: i32,
    hint_style: i32,
    subpixel_order: i32,
}

impl DesktopFonts {
    fn with_xsettings(settings: Option<HashMap<String, XSettingValue>>) -> Self {
        let mut desktop = Self::from_ini();
        if let Some(settings) = settings {
            desktop.apply_xsettings(&settings);
        }
        desktop
    }

    #[cfg(test)]
    fn read() -> Self {
        Self::with_xsettings(read_xsettings())
    }

    fn from_ini() -> Self {
        let mut desktop = Self {
            ui_family: String::new(),
            antialias: cairo::ffi::ANTIALIAS_GRAY,
            hint_style: cairo::ffi::HINT_STYLE_MEDIUM,
            subpixel_order: cairo::ffi::SUBPIXEL_ORDER_DEFAULT,
        };
        for path in gtk_settings_paths() {
            let Ok(contents) = fs::read_to_string(path) else {
                continue;
            };
            for line in contents.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                let value = value.trim().trim_matches('"');
                match key {
                    "gtk-font-name" => {
                        if let Some(family) = family_from_font_name(value) {
                            desktop.ui_family = family;
                        }
                    }
                    "gtk-xft-antialias" => {
                        if value.parse::<i32>().unwrap_or(1) == 0 {
                            desktop.antialias = cairo::ffi::ANTIALIAS_NONE;
                        }
                    }
                    "gtk-xft-hinting" => {
                        let hinting = value.parse::<i32>().unwrap_or(1);
                        if hinting == 0 {
                            desktop.hint_style = cairo::ffi::HINT_STYLE_NONE;
                        }
                    }
                    "gtk-xft-hintstyle" => {
                        let style = value.to_ascii_lowercase();
                        let style = style.strip_prefix("hint").unwrap_or(&style);
                        desktop.hint_style = match style {
                            "none" => cairo::ffi::HINT_STYLE_NONE,
                            "slight" => cairo::ffi::HINT_STYLE_SLIGHT,
                            "medium" => cairo::ffi::HINT_STYLE_MEDIUM,
                            "full" => cairo::ffi::HINT_STYLE_FULL,
                            _ => desktop.hint_style,
                        };
                    }
                    "gtk-xft-rgba" => {
                        desktop.subpixel_order = match value.to_ascii_lowercase().as_str() {
                            "rgb" => cairo::ffi::SUBPIXEL_ORDER_RGB,
                            "bgr" => cairo::ffi::SUBPIXEL_ORDER_BGR,
                            "vrgb" => cairo::ffi::SUBPIXEL_ORDER_VRGB,
                            "vbgr" => cairo::ffi::SUBPIXEL_ORDER_VBGR,
                            _ => cairo::ffi::SUBPIXEL_ORDER_DEFAULT,
                        };
                        if desktop.antialias != cairo::ffi::ANTIALIAS_NONE {
                            desktop.antialias = if desktop.subpixel_order
                                != cairo::ffi::SUBPIXEL_ORDER_DEFAULT
                            {
                                cairo::ffi::ANTIALIAS_SUBPIXEL
                            } else {
                                cairo::ffi::ANTIALIAS_GRAY
                            };
                        }
                    }
                    _ => {}
                }
            }
        }
        desktop
    }

    fn apply_xsettings(&mut self, settings: &HashMap<String, XSettingValue>) {
        if let Some(XSettingValue::String(name)) = settings.get("Gtk/FontName") {
            if let Some(family) = family_from_font_name(name) {
                self.ui_family = family;
            }
        }
        if let Some(XSettingValue::String(style)) = settings.get("Xft/HintStyle") {
            if let Some(style) = hint_style_from_name(style) {
                self.hint_style = style;
            }
        }
        if let Some(XSettingValue::String(rgba)) = settings.get("Xft/RGBA") {
            self.subpixel_order = subpixel_order_from_name(rgba);
        }
        if let Some(XSettingValue::Integer(antialias)) = settings.get("Xft/Antialias") {
            self.antialias = match antialias {
                0 => cairo::ffi::ANTIALIAS_NONE,
                1 if self.subpixel_order != cairo::ffi::SUBPIXEL_ORDER_DEFAULT => {
                    cairo::ffi::ANTIALIAS_SUBPIXEL
                }
                1 => cairo::ffi::ANTIALIAS_GRAY,
                _ => self.antialias,
            };
        }
        if let Some(XSettingValue::Integer(hinting)) = settings.get("Xft/Hinting") {
            if *hinting == 0 {
                self.hint_style = cairo::ffi::HINT_STYLE_NONE;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum XSettingValue {
    Integer(i32),
    String(String),
    Color([u16; 4]),
}

fn parse_xsettings(data: &[u8]) -> Option<HashMap<String, XSettingValue>> {
    if data.len() < 12 {
        return None;
    }
    let little_endian = match data[0] {
        0 => true,
        1 => false,
        _ => return None,
    };
    let count = read_u32(data, 8, little_endian)? as usize;
    let mut offset = 12;
    let mut settings = HashMap::with_capacity(count);
    for _ in 0..count {
        if offset + 4 > data.len() {
            return None;
        }
        let kind = data[offset];
        let name_len = read_u16(data, offset + 2, little_endian)? as usize;
        offset += 4;
        if offset + name_len > data.len() {
            return None;
        }
        let name = String::from_utf8(data[offset..offset + name_len].to_vec()).ok()?;
        offset = align4(offset + name_len);
        offset = offset.checked_add(4)?;
        if offset > data.len() {
            return None;
        }
        let value = match kind {
            0 => {
                let value = read_u32(data, offset, little_endian)? as i32;
                offset += 4;
                XSettingValue::Integer(value)
            }
            1 => {
                let length = read_u32(data, offset, little_endian)? as usize;
                offset += 4;
                if offset + length > data.len() {
                    return None;
                }
                let value = String::from_utf8(data[offset..offset + length].to_vec()).ok()?;
                offset = align4(offset + length);
                XSettingValue::String(value)
            }
            2 => {
                if offset + 8 > data.len() {
                    return None;
                }
                let mut channels = [0_u16; 4];
                for channel in &mut channels {
                    *channel = read_u16(data, offset, little_endian)?;
                    offset += 2;
                }
                XSettingValue::Color(channels)
            }
            _ => return None,
        };
        settings.insert(name, value);
    }
    Some(settings)
}

fn read_u16(data: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let bytes = data.get(offset..offset + 2)?;
    Some(if little_endian {
        u16::from_le_bytes([bytes[0], bytes[1]])
    } else {
        u16::from_be_bytes([bytes[0], bytes[1]])
    })
}

fn read_u32(data: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(if little_endian {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else {
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    })
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

#[cfg(test)]
fn read_xsettings() -> Option<HashMap<String, XSettingValue>> {
    let data = read_xsettings_property()?;
    parse_xsettings(&data)
}

#[cfg(test)]
fn read_xsettings_property() -> Option<Vec<u8>> {
    use x11_dl::xlib::Xlib;

    init_xlib_threads();
    let xlib = Xlib::open().ok()?;
    let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
    if display.is_null() {
        return None;
    }
    let screen = unsafe { (xlib.XDefaultScreen)(display) };
    let selection_name = std::ffi::CString::new(format!("_XSETTINGS_S{screen}")).ok()?;
    let property_name = std::ffi::CString::new("_XSETTINGS_SETTINGS").ok()?;
    let selection = unsafe { (xlib.XInternAtom)(display, selection_name.as_ptr(), 0) };
    let owner = unsafe { (xlib.XGetSelectionOwner)(display, selection) };
    if owner == 0 {
        unsafe { (xlib.XCloseDisplay)(display) };
        return None;
    }
    let property = unsafe { (xlib.XInternAtom)(display, property_name.as_ptr(), 0) };
    let result = read_xsettings_property_from(&xlib, display, owner, property);
    unsafe { (xlib.XCloseDisplay)(display) };
    result
}

fn read_xsettings_property_from(
    xlib: &x11_dl::xlib::Xlib,
    display: *mut x11_dl::xlib::Display,
    owner: x11_dl::xlib::Window,
    property: x11_dl::xlib::Atom,
) -> Option<Vec<u8>> {
    use x11_dl::xlib::AnyPropertyType;

    let mut actual_type = 0;
    let mut actual_format = 0;
    let mut count = 0_u64;
    let mut remaining = 0_u64;
    let mut bytes = std::ptr::null_mut();
    let status = unsafe {
        (xlib.XGetWindowProperty)(
            display,
            owner,
            property,
            0,
            1 << 14,
            0,
            AnyPropertyType as u64,
            &mut actual_type,
            &mut actual_format,
            &mut count,
            &mut remaining,
            &mut bytes,
        )
    };
    let result = if status == 0
        && actual_type == property
        && actual_format == 8
        && !bytes.is_null()
        && count > 0
    {
        Some(unsafe { std::slice::from_raw_parts(bytes, count as usize).to_vec() })
    } else {
        None
    };
    if !bytes.is_null() {
        unsafe { (xlib.XFree)(bytes.cast()) };
    }
    result
}

fn family_from_font_name(name: &str) -> Option<String> {
    let description = pango::FontDescription::from_string(name);
    let family = description.family()?;
    (!family.is_empty()).then(|| family.to_string())
}

fn hint_style_from_name(name: &str) -> Option<i32> {
    let style = name.to_ascii_lowercase();
    let style = style.strip_prefix("hint").unwrap_or(&style);
    Some(match style {
        "none" => cairo::ffi::HINT_STYLE_NONE,
        "slight" => cairo::ffi::HINT_STYLE_SLIGHT,
        "medium" => cairo::ffi::HINT_STYLE_MEDIUM,
        "full" => cairo::ffi::HINT_STYLE_FULL,
        _ => return None,
    })
}

fn subpixel_order_from_name(name: &str) -> i32 {
    match name.to_ascii_lowercase().as_str() {
        "rgb" => cairo::ffi::SUBPIXEL_ORDER_RGB,
        "bgr" => cairo::ffi::SUBPIXEL_ORDER_BGR,
        "vrgb" => cairo::ffi::SUBPIXEL_ORDER_VRGB,
        "vbgr" => cairo::ffi::SUBPIXEL_ORDER_VBGR,
        _ => cairo::ffi::SUBPIXEL_ORDER_DEFAULT,
    }
}

fn gtk_settings_paths() -> Vec<PathBuf> {
    let root = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    let Some(root) = root else {
        return Vec::new();
    };
    vec![
        root.join("gtk-4.0").join("settings.ini"),
        root.join("gtk-3.0").join("settings.ini"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::engine::Shade;
    use std::time::{Duration, Instant};

    fn engine() -> PangoEngine {
        PangoEngine::new().expect("pango/cairo unavailable")
    }

    fn default_style(size: f32) -> TextStyle {
        TextStyle {
            size,
            ..TextStyle::default()
        }
    }

    fn shape(engine: &mut PangoEngine, text: &str) -> ShapedParagraph {
        let style = default_style(16.0);
        engine
            .shape(ShapeRequest {
                text,
                style: &style,
                spans: &[],
                width: None,
                base_direction: BaseDirection::Auto,
                whole_words: false,
                tab_stop: 0.0,
            })
            .expect("Pango shaped an empty paragraph")
    }

    #[test]
    fn pango_metrics_match_pango_font_units() {
        let mut engine = engine();
        let font = engine.font(&default_style(16.0)).expect("default Pango font");
        let metrics = engine.metrics(font);
        assert!(metrics.ascent > 0.0, "{metrics:?}");
        assert!(metrics.descent > 0.0, "{metrics:?}");
        assert!(metrics.line_height >= metrics.ascent + metrics.descent, "{metrics:?}");
        assert!((metrics.line_height - metrics.ascent - metrics.descent - metrics.line_gap).abs() < 0.01);
        assert!(metrics.underline_thickness > 0.0);
        assert!(metrics.strike_thickness > 0.0);
    }

    #[test]
    fn pango_clusters_are_utf8_byte_ranges() {
        let mut engine = engine();
        let text = "Ae\u{301}你";
        let paragraph = shape(&mut engine, text);
        let mut glyphs = 0;
        for line in &paragraph.lines {
            for run in &line.runs {
                assert!(text.is_char_boundary(run.range.start));
                assert!(text.is_char_boundary(run.range.end));
                for glyph in &run.glyphs {
                    let cluster = glyph.cluster.clone().expect("Pango cluster");
                    assert!(cluster.start <= cluster.end);
                    assert!(cluster.end <= text.len());
                    assert!(text.is_char_boundary(cluster.start));
                    assert!(text.is_char_boundary(cluster.end));
                    glyphs += 1;
                }
            }
        }
        assert!(glyphs > 0, "no glyphs for {text:?}");
        assert_eq!(paragraph.unsupported_glyphs, 0);
    }

    #[test]
    fn pango_falls_back_for_cjk() {
        let mut engine = engine();
        let paragraph = shape(&mut engine, "你好，世界");
        assert_eq!(paragraph.unsupported_glyphs, 0, "no CJK fallback font");
        assert!(paragraph.width > 0.0);
        let fonts: Vec<FontId> = paragraph
            .lines
            .iter()
            .flat_map(|line| line.runs.iter().map(|run| run.font))
            .collect();
        assert!(!fonts.is_empty());
    }

    #[test]
    fn pango_rasterizes_a_glyph_with_cairo() {
        let mut engine = engine();
        let paragraph = shape(&mut engine, "Ag");
        let glyph = paragraph
            .lines
            .iter()
            .flat_map(|line| line.runs.iter())
            .flat_map(|run| run.glyphs.iter())
            .find(|glyph| glyph.advance > 0.0)
            .expect("shaped glyph");
        let mask = engine.glyph(GlyphRequest {
            font: glyph.font,
            glyph_id: glyph.glyph_id,
            size: 32.0,
            dx: 0.0,
            shade: super::super::engine::Shade::Half,
            subpixel: false,
            text: "A",
        });
        assert_eq!(mask.format, GlyphMaskFormat::Alpha);
        assert!(mask.width > 0 && mask.height > 0, "{mask:?}");
        assert!(mask.pixels.iter().any(|coverage| *coverage > 0));
        assert!(mask.top <= 0, "bitmap top is positive down: {mask:?}");
    }

    #[test]
    fn pango_cpu_rasterizer_draws_mixed_text() {
        let mut engine = engine();
        let size = crate::render::RenderSize::new(240, 48);
        let display = crate::paint::DisplayList {
            commands: vec![crate::paint::DrawCommand::Text {
                x: 4.0,
                y: 4.0,
                text: "Pango 中英 mixed".to_string(),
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
        let mut right = 0;
        let mut left = 0;
        for (index, pixel) in frame.pixels.iter().enumerate() {
            if *pixel == 0 {
                continue;
            }
            if index as u32 % frame.width < 80 {
                left += 1;
            } else {
                right += 1;
            }
        }
        assert!(left > 20, "Latin half lit={left}");
        assert!(right > 20, "CJK half lit={right}");
    }

    #[test]
    fn pango_reports_run_joining() {
        let engine = engine();
        assert!(engine.joins_glyphs());
        assert_eq!(engine.positions(FontId(1), 18.0, false), PositionGrid::INTEGER);
    }

    #[test]
    fn pango_register_font_refreshes_the_font_map() {
        let path = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let mut engine = engine();
        let before = engine.generation;
        engine
            .register_font(Arc::from(data), Some("MyRust Test Font"))
            .expect("fontconfig accepted DejaVu Sans");
        assert!(engine.generation > before, "generation did not advance");
        assert!(
            engine
                .families(FamilyScope::Application)
                .iter()
                .any(|family| family.name == "MyRust Test Font"),
            "registered family missing"
        );
    }

    #[test]
    fn pango_register_font_adds_the_family_alias() {
        let path = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let mut engine = engine();
        engine
            .register_font(Arc::from(data), Some("MyRust Alias Font"))
            .expect("fontconfig accepted the alias");
        let style = TextStyle {
            family: Some("MyRust Alias Font".to_owned()),
            size: 16.0,
            ..TextStyle::default()
        };
        let font = engine.font(&style).expect("aliased Pango font");
        let record = engine.fonts.get(&font).expect("font record");
        let family = record.font.describe().family().unwrap_or_default();
        assert!(
            family.eq_ignore_ascii_case("MyRust Alias Font"),
            "matched family is {family:?}, not the alias"
        );
        let paragraph = engine
            .shape(ShapeRequest {
                text: "Alias Aa",
                style: &style,
                spans: &[],
                width: None,
                base_direction: BaseDirection::Auto,
                whole_words: false,
                tab_stop: 0.0,
            })
            .expect("aliased text shaped");
        assert_eq!(paragraph.unsupported_glyphs, 0);
        assert!(
            paragraph
                .lines
                .iter()
                .flat_map(|line| line.runs.iter())
                .any(|run| run.glyphs.iter().any(|glyph| glyph.glyph_id != 0)),
            "no glyphs from the aliased font: {paragraph:?}"
        );
    }

    #[test]
    fn pango_subpixel_mask_carries_per_channel_coverage() {
        let mut engine = engine();
        engine.antialias = cairo::ffi::ANTIALIAS_SUBPIXEL;
        assert!(engine.subpixel());
        let shaped = shape(&mut engine, "A");
        let glyph = shaped.lines[0].runs[0].glyphs[0].clone();
        let mask = engine.glyph(GlyphRequest {
            font: glyph.font,
            glyph_id: glyph.glyph_id,
            size: 24.0,
            dx: 0.0,
            shade: Shade::Flat,
            subpixel: true,
            text: "A",
        });
        assert_eq!(mask.format, GlyphMaskFormat::Subpixel);
        assert!(
            mask.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] != pixel[1] || pixel[1] != pixel[2]),
            "subpixel mask channels are identical: {mask:?}"
        );
    }
    fn push_u16(buffer: &mut Vec<u8>, value: u16, little_endian: bool) {
        if little_endian {
            buffer.extend_from_slice(&value.to_le_bytes());
        } else {
            buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn push_u32(buffer: &mut Vec<u8>, value: u32, little_endian: bool) {
        if little_endian {
            buffer.extend_from_slice(&value.to_le_bytes());
        } else {
            buffer.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn start_setting(buffer: &mut Vec<u8>, kind: u8, name: &str, serial: u32, little_endian: bool) {
        buffer.push(kind);
        buffer.push(0);
        push_u16(buffer, name.len() as u16, little_endian);
        buffer.extend_from_slice(name.as_bytes());
        while !buffer.len().is_multiple_of(4) {
            buffer.push(0);
        }
        push_u32(buffer, serial, little_endian);
    }

    fn encoded_xsettings(little_endian: bool) -> Vec<u8> {
        encoded_xsettings_values(little_endian, "DejaVu Sans 10", "hintfull", "rgb")
    }

    fn encoded_xsettings_values(
        little_endian: bool,
        font: &str,
        hint: &str,
        rgba: &str,
    ) -> Vec<u8> {
        let mut buffer = vec![if little_endian { 0 } else { 1 }, 0, 0, 0];
        push_u32(&mut buffer, 1, little_endian);
        push_u32(&mut buffer, 5, little_endian);
        start_setting(&mut buffer, 0, "Xft/Hinting", 2, little_endian);
        push_u32(&mut buffer, 1, little_endian);
        start_setting(&mut buffer, 1, "Xft/RGBA", 3, little_endian);
        let value = rgba.as_bytes();
        push_u32(&mut buffer, value.len() as u32, little_endian);
        buffer.extend_from_slice(value);
        while !buffer.len().is_multiple_of(4) {
            buffer.push(0);
        }
        start_setting(&mut buffer, 1, "Xft/HintStyle", 4, little_endian);
        let value = hint.as_bytes();
        push_u32(&mut buffer, value.len() as u32, little_endian);
        buffer.extend_from_slice(value);
        while !buffer.len().is_multiple_of(4) {
            buffer.push(0);
        }
        start_setting(&mut buffer, 1, "Gtk/FontName", 5, little_endian);
        let value = font.as_bytes();
        push_u32(&mut buffer, value.len() as u32, little_endian);
        buffer.extend_from_slice(value);
        while !buffer.len().is_multiple_of(4) {
            buffer.push(0);
        }
        start_setting(&mut buffer, 2, "Test/Color", 6, little_endian);
        for channel in [1_u16, 2, 3, 4] {
            push_u16(&mut buffer, channel, little_endian);
        }
        buffer
    }

    #[test]
    fn pango_parses_xsettings_both_byte_orders() {
        for little_endian in [true, false] {
            let settings = parse_xsettings(&encoded_xsettings(little_endian))
                .expect("valid XSETTINGS payload");
            assert_eq!(settings.len(), 5);
            assert_eq!(settings.get("Xft/Hinting"), Some(&XSettingValue::Integer(1)));
            assert_eq!(
                settings.get("Xft/RGBA"),
                Some(&XSettingValue::String("rgb".to_owned()))
            );
            assert_eq!(
                settings.get("Xft/HintStyle"),
                Some(&XSettingValue::String("hintfull".to_owned()))
            );
            assert_eq!(
                settings.get("Gtk/FontName"),
                Some(&XSettingValue::String("DejaVu Sans 10".to_owned()))
            );
            assert_eq!(
                settings.get("Test/Color"),
                Some(&XSettingValue::Color([1, 2, 3, 4]))
            );
        }
    }

    #[test]
    fn pango_rejects_truncated_or_unknown_xsettings() {
        let mut payload = encoded_xsettings(true);
        payload.pop();
        assert!(parse_xsettings(&payload).is_none());
        let mut payload = encoded_xsettings(true);
        payload[12] = 9;
        assert!(parse_xsettings(&payload).is_none());
        assert!(parse_xsettings(&[0, 0, 0, 0]).is_none());
    }

    #[test]
    fn pango_xsettings_drive_desktop_font_options() {
        let mut settings = HashMap::new();
        settings.insert(
            "Gtk/FontName".to_owned(),
            XSettingValue::String("DejaVu Sans Bold 10".to_owned()),
        );
        settings.insert(
            "Xft/HintStyle".to_owned(),
            XSettingValue::String("hintfull".to_owned()),
        );
        settings.insert(
            "Xft/RGBA".to_owned(),
            XSettingValue::String("bgr".to_owned()),
        );
        settings.insert("Xft/Antialias".to_owned(), XSettingValue::Integer(1));
        settings.insert("Xft/Hinting".to_owned(), XSettingValue::Integer(1));
        let mut desktop = DesktopFonts::from_ini();
        desktop.apply_xsettings(&settings);
        assert_eq!(desktop.ui_family, "DejaVu Sans");
        assert_eq!(desktop.hint_style, cairo::ffi::HINT_STYLE_FULL);
        assert_eq!(desktop.subpixel_order, cairo::ffi::SUBPIXEL_ORDER_BGR);
        assert_eq!(desktop.antialias, cairo::ffi::ANTIALIAS_SUBPIXEL);

        settings.insert("Xft/Antialias".to_owned(), XSettingValue::Integer(0));
        settings.insert("Xft/RGBA".to_owned(), XSettingValue::String("none".to_owned()));
        desktop.apply_xsettings(&settings);
        assert_eq!(desktop.antialias, cairo::ffi::ANTIALIAS_NONE);
        assert_eq!(desktop.subpixel_order, cairo::ffi::SUBPIXEL_ORDER_DEFAULT);
    }

    #[test]
    fn pango_reads_xsettings_from_the_selection_owner() {
        use x11_dl::xlib::{PropModeReplace, Xlib};

        let Ok(xlib) = Xlib::open() else {
            eprintln!("XSETTINGS e2e skipped: libX11 unavailable");
            return;
        };
        let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if display.is_null() {
            eprintln!("XSETTINGS e2e skipped: no X display");
            return;
        }
        let screen = unsafe { (xlib.XDefaultScreen)(display) };
        let root = unsafe { (xlib.XDefaultRootWindow)(display) };
        let window = unsafe {
            (xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0)
        };
        let selection = std::ffi::CString::new(format!("_XSETTINGS_S{screen}")).unwrap();
        let property = std::ffi::CString::new("_XSETTINGS_SETTINGS").unwrap();
        let selection = unsafe { (xlib.XInternAtom)(display, selection.as_ptr(), 0) };
        let property = unsafe { (xlib.XInternAtom)(display, property.as_ptr(), 0) };
        let payload = encoded_xsettings(true);
        unsafe {
            (xlib.XSetSelectionOwner)(display, selection, window, 0);
            (xlib.XChangeProperty)(
                display,
                window,
                property,
                property,
                8,
                PropModeReplace,
                payload.as_ptr(),
                payload.len() as i32,
            );
            (xlib.XFlush)(display);
        }
        let settings = read_xsettings().expect("XSETTINGS property from selection owner");
        assert_eq!(settings.get("Xft/RGBA"), Some(&XSettingValue::String("rgb".to_owned())));
        let desktop = DesktopFonts::read();
        assert_eq!(desktop.ui_family, "DejaVu Sans");
        assert_eq!(desktop.hint_style, cairo::ffi::HINT_STYLE_FULL);
        assert_eq!(desktop.subpixel_order, cairo::ffi::SUBPIXEL_ORDER_RGB);
        unsafe {
            (xlib.XDestroyWindow)(display, window);
            (xlib.XCloseDisplay)(display);
        }
    }

    fn set_xsettings_property(
        xlib: &x11_dl::xlib::Xlib,
        display: *mut x11_dl::xlib::Display,
        window: x11_dl::xlib::Window,
        property: x11_dl::xlib::Atom,
        payload: &[u8],
    ) {
        unsafe {
            (xlib.XChangeProperty)(
                display,
                window,
                property,
                property,
                8,
                x11_dl::xlib::PropModeReplace,
                payload.as_ptr(),
                payload.len() as c_int,
            );
        }
    }

    fn send_manager_message(
        xlib: &x11_dl::xlib::Xlib,
        display: *mut x11_dl::xlib::Display,
        root: x11_dl::xlib::Window,
        manager: x11_dl::xlib::Atom,
        selection: x11_dl::xlib::Atom,
        owner: x11_dl::xlib::Window,
    ) {
        use x11_dl::xlib::{ClientMessage, StructureNotifyMask, XClientMessageEvent, XEvent};

        let mut event = XEvent::from(XClientMessageEvent {
            type_: ClientMessage,
            serial: 0,
            send_event: 1,
            display,
            window: root,
            message_type: manager,
            format: 32,
            data: [
                selection as std::ffi::c_long,
                0,
                owner as std::ffi::c_long,
                0,
                0,
            ]
            .into(),
        });
        unsafe {
            (xlib.XSendEvent)(display, root, 0, StructureNotifyMask, &mut event);
            (xlib.XFlush)(display);
        }
    }

    fn wait_for_xsettings_event(
        engine: &mut PangoEngine,
        reads_before: usize,
        generation_before: u64,
    ) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            engine.refresh_desktop_settings();
            if engine.generation > generation_before
                && engine.xsettings.reads() > reads_before
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "XSETTINGS change not delivered: reads {} -> {}, generation {} -> {}",
                reads_before,
                engine.xsettings.reads(),
                generation_before,
                engine.generation
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn pango_xsettings_events_invalidate_engine_caches() {
        use x11_dl::xlib::Xlib;

        init_xlib_threads();
        let Ok(xlib) = Xlib::open() else {
            eprintln!("XSETTINGS event test skipped: libX11 unavailable");
            return;
        };
        let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if display.is_null() {
            eprintln!("XSETTINGS event test skipped: no X display");
            return;
        }
        let screen = unsafe { (xlib.XDefaultScreen)(display) };
        let root = unsafe { (xlib.XDefaultRootWindow)(display) };
        let selection_name = std::ffi::CString::new(format!("_XSETTINGS_S{screen}")).unwrap();
        let property_name = std::ffi::CString::new("_XSETTINGS_SETTINGS").unwrap();
        let manager_name = std::ffi::CString::new("MANAGER").unwrap();
        let selection = unsafe { (xlib.XInternAtom)(display, selection_name.as_ptr(), 0) };
        let property = unsafe { (xlib.XInternAtom)(display, property_name.as_ptr(), 0) };
        let manager = unsafe { (xlib.XInternAtom)(display, manager_name.as_ptr(), 0) };
        let first = unsafe { (xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0) };
        let second = unsafe { (xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0) };
        set_xsettings_property(
            &xlib,
            display,
            first,
            property,
            &encoded_xsettings_values(true, "DejaVu Sans 10", "hintfull", "rgb"),
        );
        unsafe {
            (xlib.XSetSelectionOwner)(display, selection, first, 0);
            (xlib.XSync)(display, 0);
        }

        let mut engine = engine();
        engine.refresh_desktop_settings();
        assert_eq!(engine.desktop.hint_style, cairo::ffi::HINT_STYLE_FULL);
        let paragraph = shape(&mut engine, "Ag");
        let glyph = paragraph.lines[0].runs[0].glyphs[0].clone();
        let _ = engine.glyph(GlyphRequest {
            font: glyph.font,
            glyph_id: glyph.glyph_id,
            size: 24.0,
            dx: 0.0,
            shade: Shade::Half,
            subpixel: false,
            text: "A",
        });
        assert!(!engine.font_cache.is_empty(), "font cache not warmed");
        assert!(!engine.scaled.is_empty(), "scaled cache not warmed");

        let reads_before = engine.xsettings.reads();
        let generation_before = engine.generation;
        set_xsettings_property(
            &xlib,
            display,
            first,
            property,
            &encoded_xsettings_values(true, "DejaVu Sans 10", "hintnone", "rgb"),
        );
        unsafe {
            (xlib.XSync)(display, 0);
        }
        wait_for_xsettings_event(&mut engine, reads_before, generation_before);
        assert_eq!(engine.desktop.hint_style, cairo::ffi::HINT_STYLE_NONE);
        assert!(engine.scaled.is_empty(), "scaled glyph cache survived a settings change");
        assert!(engine.font_cache.is_empty(), "font cache survived a settings change");

        let steady_reads = engine.xsettings.reads();
        let steady_generation = engine.generation;
        for _ in 0..10 {
            engine.refresh_desktop_settings();
        }
        assert_eq!(
            engine.xsettings.reads(),
            steady_reads,
            "shaping reread XSETTINGS without a change"
        );
        assert_eq!(
            engine.generation, steady_generation,
            "shaping advanced generation without a settings change"
        );

        set_xsettings_property(
            &xlib,
            display,
            second,
            property,
            &encoded_xsettings_values(true, "DejaVu Sans 10", "hintmedium", "rgb"),
        );
        unsafe {
            (xlib.XSetSelectionOwner)(display, selection, second, 0);
        }
        send_manager_message(&xlib, display, root, manager, selection, second);
        let reads_before = engine.xsettings.reads();
        let generation_before = engine.generation;
        wait_for_xsettings_event(&mut engine, reads_before, generation_before);
        assert_eq!(
            engine.desktop.hint_style,
            cairo::ffi::HINT_STYLE_MEDIUM,
            "manager replacement did not reach the engine"
        );

        drop(engine);
        unsafe {
            (xlib.XDestroyWindow)(display, first);
            (xlib.XDestroyWindow)(display, second);
            (xlib.XCloseDisplay)(display);
        }
    }

}
