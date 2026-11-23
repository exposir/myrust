//! AETHER: the flagship docs demo.
//!
//! One page built only from `myrust-ui` primitives: a live mission-control
//! layout with gradient cards, backdrop-blurred drawer, virtualized
//! observation queue, three chart forms and real form controls. The host
//! remains a dumb bridge; every pixel comes from the DisplayList.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use myrust_ui::{
    area_path, column, container, filled_path, icon, line_path, pie, row, sector_path,
    select, slider, spacer, stroked_path, switch, text, text_field_placeholder, toasts,
    AlignItems, Animation, Color, Context, Curve, DrawCommand, Easing, FrameStats, GradientStop,
    Instant, JustifyContent, Point, Radius, Rect, TextAlignment, Theme, ToastQueue,
};

const FONT_SMALL: f32 = 11.0;
const FONT_BODY: f32 = 13.0;
const FONT_TITLE: f32 = 24.0;
const FONT_DISPLAY: f32 = 34.0;
const CARD_RADIUS: f32 = 14.0;
const ROW_HEIGHT: f32 = 32.0;
const TABLE_VIEWPORT: f32 = 224.0;
const ROW_COUNT: usize = 1_024;

/// Public snapshot the host renderer updates after each presented frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct FlagshipStats {
    /// Previous frame's production timing.
    pub frame: FrameStats,
    /// DisplayList command count.
    pub commands: usize,
    /// GPU instances where the backend has a scene; zero for CPU.
    pub instances: usize,
    /// Damaged physical pixels as a fraction of the surface.
    pub damage_ratio: f32,
}

pub struct FlagshipState {
    pub(crate) dark: bool,
    pub(crate) live: bool,
    pub(crate) perf: bool,
    pub(crate) drawer: bool,
    pub(crate) target: String,
    pub(crate) band: usize,
    pub(crate) auto_calibrate: bool,
    pub(crate) gain: f32,
    pub(crate) table_scroll: f32,
    pub(crate) selected_row: usize,
    pub(crate) nav: usize,
    pub(crate) span: usize,
    pub(crate) stats: FlagshipStats,
    pub(crate) fps: f32,
    last_instant: Option<Instant>,
    tick: u64,
    spectrum: Vec<f32>,
    bands: [f32; 4],
    storage: [f64; 4],
    rows: Vec<ObservationRow>,
    toasts: ToastQueue,
    event_scroll: usize,
}

struct ObservationRow {
    id: String,
    target: String,
    band: &'static str,
    snr: f32,
    status: &'static str,
    progress: f32,
}

/// One sample of the synthetic radio spectrum: a noise floor plus six
/// Gaussian peaks. The peaks drift a few percent of their width per frame,
/// so the chart reads as live data rather than a single sine wave.
fn spectrum_sample(x: f32, phase: f32) -> f32 {
    let noise = 0.045
        + 0.018 * ((x * 61.0 + phase * 13.0).sin() * 0.5 + 0.5)
        + 0.012 * ((x * 143.0 - phase * 9.0).cos() * 0.5 + 0.5);
    let peaks = [
        (0.14, 0.38, 0.020, 0.9),
        (0.27, 0.66, 0.016, 1.3),
        (0.41, 0.22, 0.028, 0.7),
        (0.56, 0.82, 0.012, 1.1),
        (0.71, 0.44, 0.023, 0.5),
        (0.86, 0.30, 0.018, 1.7),
    ];
    let mut value = noise;
    for (center, amplitude, sigma, speed) in peaks {
        let shifted = center + (phase * speed + center * 9.0).sin() * 0.012;
        let distance = (x - shifted) / sigma;
        let pulse = 0.85 + 0.15 * (phase * 1.7 + center * 11.0).sin();
        value += amplitude * (-0.5 * distance * distance).exp() * pulse;
    }
    value.clamp(0.04, 0.98)
}

impl FlagshipState {
    pub fn new() -> Self {
        let mut rows = Vec::with_capacity(ROW_COUNT);
        let targets = [
            "Sgr A*", "M87 core", "Cygnus X-1", "Proxima b", "TRAPPIST-1e", "Europa plume",
            "Enceladus", "PSR B1919", "FRB 2026", "Vela Jr.", "Crab nebula", "Orion KL",
        ];
        let bands = ["L", "S", "X", "Ka"];
        let statuses = ["LOCKED", "TRACKING", "QUEUED", "REVIEW"];
        for index in 0..ROW_COUNT {
            rows.push(ObservationRow {
                id: format!("DF-{:04}", 2_600 + index),
                target: format!("{} · #{:02}", targets[index % targets.len()], index % 97),
                band: bands[index % bands.len()],
                snr: 4.0 + (index as f32 * 0.37).sin().abs() * 42.0,
                status: statuses[index % statuses.len()],
                progress: ((index * 37) % 101) as f32 / 100.0,
            });
        }
        Self {
            dark: true,
            live: true,
            perf: false,
            drawer: false,
            target: "Sgr A*".to_string(),
            band: 1,
            auto_calibrate: true,
            gain: 72.0,
            table_scroll: 0.0,
            selected_row: 0,
            nav: 0,
            span: 1,
            stats: FlagshipStats::default(),
            fps: 60.0,
            last_instant: None,
            tick: 0,
            spectrum: (0..96)
                .map(|index| spectrum_sample(index as f32 / 95.0, 0.0))
                .collect(),
            bands: [0.28, 0.46, 0.61, 0.34],
            storage: [0.38, 0.27, 0.19, 0.16],
            rows,
            toasts: ToastQueue::new(),
            event_scroll: 0,
        }
    }

    fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        let phase = self.tick as f32 * 0.07;
        let last = (self.spectrum.len() - 1) as f32;
        for (index, sample) in self.spectrum.iter_mut().enumerate() {
            *sample = spectrum_sample(index as f32 / last, phase);
        }
        for (index, band) in self.bands.iter_mut().enumerate() {
            let drift = (phase + index as f32 * 1.7).sin() * 0.035;
            *band = (*band + drift).clamp(0.18, 0.86);
        }
        // Storage grows hourly, not per frame. Keeping it fixed also keeps
        // the donut's SVG sector masks cacheable instead of re-rasterizing
        // four arcs into the shared atlas on every animation frame.
        self.event_scroll = self.event_scroll.wrapping_add(1);
    }

    fn sample_fps(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.last_instant {
            let seconds = now.saturating_duration_since(last).as_secs_f32();
            if seconds > 0.0 && seconds < 2.0 {
                let sample = 1.0 / seconds;
                self.fps = self.fps * 0.90 + sample * 0.10;
            }
        }
        self.last_instant = Some(now);
    }
}

/// Theme shared by the page and the framework's own widgets.
pub fn theme(dark: bool) -> Theme {
    let mut theme = if dark { Theme::dark() } else { Theme::light() };
    theme.font_sizes.small = FONT_SMALL;
    theme.font_sizes.body = FONT_BODY;
    theme.font_sizes.title = FONT_TITLE;
    theme.spacing.base = 4.0;
    theme.spacing.xs = 4.0;
    theme.spacing.sm = 8.0;
    theme.spacing.md = 12.0;
    theme.spacing.lg = 20.0;
    theme.spacing.xl = 28.0;
    if dark {
        theme.background = rgb(7, 11, 20);
        theme.surface = rgb(12, 19, 33);
        theme.foreground = rgb(232, 237, 247);
        theme.muted = rgb(139, 152, 172);
        theme.accent = rgb(56, 189, 248);
        theme.on_accent = rgb(4, 16, 24);
        theme.border = rgb(31, 43, 63);
        theme.surface_hover = rgb(22, 33, 52);
        theme.surface_pressed = rgb(27, 41, 64);
        theme.accent_hover = rgb(103, 232, 249);
        theme.accent_pressed = rgb(14, 165, 233);
    } else {
        theme.background = rgb(244, 246, 249);
        theme.surface = Color::WHITE;
        theme.foreground = rgb(16, 24, 38);
        theme.muted = rgb(102, 115, 134);
        theme.accent = rgb(2, 132, 199);
        theme.on_accent = Color::WHITE;
        theme.border = rgb(220, 227, 237);
        theme.surface_hover = rgb(246, 249, 252);
        theme.surface_pressed = rgb(238, 243, 249);
        theme.accent_hover = rgb(3, 105, 161);
        theme.accent_pressed = rgb(2, 95, 145);
    }
    theme
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::rgb(r, g, b)
}

struct Palette {
    dark: bool,
    bg_a: Color,
    bg_b: Color,
    panel: Color,
    raised: Color,
    line: Color,
    text: Color,
    muted: Color,
    faint: Color,
    cyan: Color,
    mint: Color,
    amber: Color,
    violet: Color,
    coral: Color,
    field: Color,
    shadow: Color,
    veil: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                bg_a: rgb(7, 11, 20),
                bg_b: rgb(11, 22, 38),
                panel: rgb(12, 19, 33),
                raised: rgb(17, 26, 43),
                line: rgb(31, 43, 63),
                text: rgb(232, 237, 247),
                muted: rgb(139, 152, 172),
                faint: rgb(99, 114, 136),
                cyan: rgb(56, 189, 248),
                mint: rgb(52, 211, 153),
                amber: rgb(251, 191, 36),
                violet: rgb(167, 139, 250),
                coral: rgb(251, 113, 133),
                field: rgb(10, 16, 28),
                shadow: Color::rgba(0, 0, 0, 96),
                veil: Color::rgba(3, 7, 15, 140),
            }
        } else {
            Self {
                dark,
                bg_a: rgb(247, 249, 252),
                bg_b: rgb(238, 243, 249),
                panel: Color::WHITE,
                raised: rgb(251, 252, 254),
                line: rgb(220, 227, 237),
                text: rgb(16, 24, 38),
                muted: rgb(102, 115, 134),
                faint: rgb(137, 148, 166),
                cyan: rgb(2, 132, 199),
                mint: rgb(15, 159, 118),
                amber: rgb(180, 83, 9),
                violet: rgb(124, 58, 237),
                coral: rgb(225, 29, 72),
                field: rgb(247, 249, 252),
                shadow: Color::rgba(15, 23, 42, 30),
                veil: Color::rgba(226, 232, 240, 150),
            }
        }
    }

    fn card_fill(&self) -> (Color, Color) {
        if self.dark {
            (Color::rgba(17, 26, 43, 255), Color::rgba(10, 17, 30, 255))
        } else {
            (Color::WHITE, Color::rgba(251, 252, 254, 255))
        }
    }
}

fn mix(from: Color, to: Color, amount: f32) -> Color {
    let t = amount.clamp(0.0, 1.0);
    let c = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Color::rgba(c(from.r, to.r), c(from.g, to.g), c(from.b, to.b), c(from.a, to.a))
}

fn with_alpha(color: Color, alpha: u8) -> Color {
    Color::rgba(color.r, color.g, color.b, alpha)
}

fn grid(_context: &mut Context, width: f32, height: f32, color: Color) -> Vec<DrawCommand> {
    let mut commands = Vec::new();
    for index in 1..4 {
        let y = height * index as f32 / 4.0;
        commands.push(DrawCommand::Line {
            x1: 0.0,
            y1: y,
            x2: width,
            y2: y,
            width: 1.0,
            color,
        });
    }
    for index in 1..6 {
        let x = width * index as f32 / 6.0;
        commands.push(DrawCommand::Line {
            x1: x,
            y1: 0.0,
            x2: x,
            y2: height,
            width: 1.0,
            color,
        });
    }
    commands
}

fn shadow_rect(width: f32, height: f32, radius: f32, offset_y: f32, blur: f32, color: Color) -> DrawCommand {
    DrawCommand::Shadow {
        x: 0.0,
        y: 0.0,
        width,
        height,
        radius,
        offset_x: 0.0,
        offset_y,
        blur,
        color,
    }
}

fn card(
    context: &mut Context,
    p: &Palette,
    width: f32,
    height: f32,
    radius: f32,
    body: impl FnOnce(&mut Context),
) {
    container(context)
        .size(width, height)
        .draw([shadow_rect(width, height, radius, 10.0, 28.0, p.shadow)])
        .children(|context| {
            container(context)
                .size(width, height)
                .background(p.panel, radius)
                .border(p.line, radius)
                .children(|context| {
                    let (top, bottom) = p.card_fill();
                    container(context)
                        .absolute(1.0, 1.0)
                        .size(width - 2.0, height - 2.0)
                        .draw([DrawCommand::LinearGradient {
                            x: 0.0,
                            y: 0.0,
                            width: width - 2.0,
                            height: height - 2.0,
                            radius: Radius::all((radius - 1.0).max(0.0)),
                            start: Point::new(0.0, 0.0),
                            end: Point::new(0.2, 1.0),
                            stops: vec![
                                GradientStop { offset: 0.0, color: top },
                                GradientStop { offset: 1.0, color: bottom },
                            ],
                        }]);
                    body(context);
                });
        });
}

fn chip(
    context: &mut Context,
    id: &str,
    p: &Palette,
    width: f32,
    height: f32,
    label: &str,
    active: bool,
) -> bool {
    let fill = if active {
        with_alpha(p.cyan, if p.dark { 34 } else { 28 })
    } else {
        p.raised
    };
    let text_color = if active { p.cyan } else { p.muted };
    let response = context
        .clickable(id)
        .size(width, height)
        .background(fill, height / 2.0)
        .border(if active { with_alpha(p.cyan, 110) } else { p.line }, height / 2.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .children(|context| {
            text(context, label)
                .font_size(FONT_SMALL)
                .weight(600)
                .color(text_color);
        });
    let hovered = response.hovered;
    let clicked = response.clicked;
    drop(response);
    context.animate(&format!("{id}:hover"), if hovered { 1.0 } else { 0.0 });
    clicked
}

fn ghost_button(
    context: &mut Context,
    id: &str,
    p: &Palette,
    width: f32,
    label: &str,
) -> bool {
    let hovered = context.hover(id);
    let hover = context.animate(&format!("{id}:hover"), if hovered { 1.0 } else { 0.0 });
    let response = context
        .clickable(id)
        .size(width, 32.0)
        .background(mix(p.raised, p.raised, hover), 8.0)
        .border(p.line, 8.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .children(|context| {
            text(context, label)
                .font_size(FONT_BODY)
                .weight(500)
                .color(p.text);
        });
    response.clicked
}

fn primary_button(context: &mut Context, id: &str, p: &Palette, width: f32, label: &str) -> bool {
    let hovered = context.hover(id);
    let hover = context.animate(&format!("{id}:hover"), if hovered { 1.0 } else { 0.0 });
    let response = context
        .clickable(id)
        .size(width, 32.0)
        .background(mix(p.cyan, if p.dark { rgb(103, 232, 249) } else { rgb(3, 105, 161) }, hover), 8.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .children(|context| {
            text(context, label)
                .font_size(FONT_BODY)
                .weight(600)
                .color(if p.dark { rgb(3, 15, 24) } else { Color::WHITE });
        });
    response.clicked
}

/// Builds one frame of the flagship application.
pub fn demo(
    context: &mut Context,
    state_ref: &Rc<RefCell<FlagshipState>>,
    probe: &Rc<Cell<i32>>,
) {
    let mut state = state_ref.borrow_mut();
    state.sample_fps();
    if state.live {
        state.tick();
        context.request_animation_frame();
    }
    let p = Palette::new(state.dark);
    let canvas = context.available_size();
    let width = canvas.width.max(1.0);
    let height = canvas.height.max(1.0);
    let narrow = width < 980.0;

    context.set_theme(theme(state.dark));
    container(context)
        .size(width, height)
        .column()
        .clip()
        .draw([
            DrawCommand::LinearGradient {
                x: 0.0,
                y: 0.0,
                width,
                height,
                radius: Radius::all(0.0),
                start: Point::new(0.0, 0.0),
                end: Point::new(1.0, 1.0),
                stops: vec![
                    GradientStop { offset: 0.0, color: p.bg_a },
                    GradientStop { offset: 0.55, color: p.bg_b },
                    GradientStop { offset: 1.0, color: p.bg_a },
                ],
            },
            // A single diagonal wash adds depth without a hard edge.
            DrawCommand::LinearGradient {
                x: 0.0,
                y: 0.0,
                width,
                height: height * 0.9,
                radius: Radius::all(0.0),
                start: Point::new(1.0, 0.0),
                end: Point::new(0.25, 1.0),
                stops: vec![
                    GradientStop { offset: 0.0, color: with_alpha(p.cyan, if p.dark { 10 } else { 5 }) },
                    GradientStop { offset: 0.55, color: with_alpha(p.violet, if p.dark { 4 } else { 2 }) },
                    GradientStop { offset: 1.0, color: Color::TRANSPARENT },
                ],
            },
        ])
        .children(|context| {
            top_bar(context, &p, &mut state, probe, width, narrow);
            if narrow {
                main_column(context, &p, &mut state, probe, width, height - 56.0);
            } else {
                row(context)
                    .size(width, height - 56.0)
                    .align(AlignItems::Stretch)
                    .children(|context| {
                        sidebar(context, &p, &mut state, probe);
                        main_column(
                            context,
                            &p,
                            &mut state,
                            probe,
                            width - 208.0,
                            height - 56.0,
                        );
                    });
            }
            if state.drawer || drawer_progress(context, state.drawer) > 0.001 {
                drawer_layer(context, &p, &mut state, probe, width, height);
            }
            if state.perf {
                performance_overlay(context, &p, &state, width);
            }
        });

    let mut queue = std::mem::take(&mut state.toasts);
    let _ = toasts(context, "flagship-toasts", &mut queue);
    state.toasts = queue;
}

fn drawer_progress(context: &mut Context, open: bool) -> f32 {
    context.animate_with(
        "flagship-drawer-progress",
        if open { 1.0 } else { 0.0 },
        Animation::new(myrust_ui::Duration::from_millis(260), Easing::EaseOutCubic),
    )
}

fn top_bar(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    width: f32,
    narrow: bool,
) {
    container(context)
        .size(width, 56.0)
        .draw([
            DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width,
                height: 56.0,
                color: if p.dark { Color::rgba(8, 14, 25, 255) } else { Color::rgba(255, 255, 255, 255) },
            },
            DrawCommand::Line {
                x1: 0.0,
                y1: 55.5,
                x2: width,
                y2: 55.5,
                width: 1.0,
                color: p.line,
            },
        ])
        .children(|context| {
            row(context)
                .size(width, 56.0)
                .padding_xy(20.0, 0.0)
                .align(AlignItems::Center)
                .children(|context| {
                    container(context)
                        .size(28.0, 28.0)
                        .draw([
                            DrawCommand::Circle {
                                x: 14.0,
                                y: 14.0,
                                radius: 13.0,
                                color: with_alpha(p.cyan, 180),
                            },
                            DrawCommand::Circle {
                                x: 14.0,
                                y: 14.0,
                                radius: 7.0,
                                color: p.bg_a,
                            },
                            DrawCommand::Circle {
                                x: 14.0,
                                y: 14.0,
                                radius: 3.0,
                                color: p.cyan,
                            },
                        ]);
                    column(context).gap(1.0).children(|context| {
                        text(context, "AETHER").font_size(14.0).weight(700).color(p.text);
                        text(context, "深空阵列 / Deep Field")
                            .font_size(10.0)
                            .color(p.muted);
                    });
                    if !narrow {
                        spacer(context);
                        let response = context
                            .clickable("flagship-search")
                            .size(300.0, 30.0)
                            .gap(8.0)
                            .background(p.field, 8.0)
                            .border(p.line, 8.0)
                            .padding_x(10.0)
                            .align(AlignItems::Center)
                            .children(|context| {
                                icon(context, "flagship-search-icon", "search", 14.0, p.faint);
                                text(context, "搜索目标、指令或事件…")
                                    .font_size(FONT_BODY)
                                    .color(p.faint);
                            });
                        let _ = response.hovered;
                    }
                    spacer(context);
                    row(context)
                        .gap(8.0)
                        .align(AlignItems::Center)
                        .children(|context| {
                            let live_label = if state.live { "● LIVE" } else { "○ PAUSED" };
                            if chip(
                                context,
                                "flagship-live",
                                p,
                                82.0,
                                28.0,
                                live_label,
                                state.live,
                            ) {
                                state.live = !state.live;
                                probe.set(if state.live { 104 } else { 110 });
                                if state.live {
                                    context.request_animation_frame();
                                }
                            }
                            if chip(context, "flagship-theme", p, 34.0, 28.0, "◐", false) {
                                state.dark = !state.dark;
                                probe.set(if state.dark { 101 } else { 102 });
                            }
                            if chip(
                                context,
                                "flagship-perf",
                                p,
                                34.0,
                                28.0,
                                "Σ",
                                state.perf,
                            ) {
                                state.perf = !state.perf;
                                probe.set(if state.perf { 120 } else { 121 });
                            }
                            container(context)
                                .size(28.0, 28.0)
                                .background(
                                    with_alpha(p.violet, if p.dark { 200 } else { 255 }),
                                    14.0,
                                )
                                .align(AlignItems::Center)
                                .justify(JustifyContent::Center)
                                .children(|context| {
                                    text(context, "LX")
                                        .font_size(10.0)
                                        .weight(700)
                                        .color(Color::WHITE);
                                });
                        });
                });
        });
}

fn sidebar(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
) {
    container(context)
        .fill_parent()
        .width(208.0)
        .background(if p.dark { Color::rgba(9, 15, 27, 255) } else { rgb(250, 252, 255) }, 0.0)
        .draw([DrawCommand::Line {
            x1: 207.5,
            y1: 0.0,
            x2: 207.5,
            y2: 800.0,
            width: 1.0,
            color: p.line,
        }])
        .children(|context| {
            column(context).padding_each(16.0, 12.0, 16.0, 12.0).gap(6.0).children(|context| {
                text(context, "OBSERVE / 观测")
                    .font_size(10.0)
                    .weight(600)
                    .color(p.faint);
                for (index, (label, icon_name, badge)) in [
                    ("总览 Overview", "home", ""),
                    ("观测队列 Queue", "list", "1.0k"),
                    ("信号谱 Spectrum", "audio", "LIVE"),
                    ("数据产品 Data", "grid", ""),
                ]
                .iter()
                .enumerate()
                {
                    let active = state.nav == index;
                    let response = context
                        .clickable(&format!("flagship-nav-{index}"))
                        .size(184.0, 34.0)
                        .gap(8.0)
                        .padding_x(10.0)
                        .background(
                            if active { with_alpha(p.cyan, if p.dark { 26 } else { 20 }) } else { Color::TRANSPARENT },
                            8.0,
                        )
                        .align(AlignItems::Center)
                        .children(|context| {
                            icon(context, &format!("flagship-nav-{index}-icon"), icon_name, 15.0, if active { p.cyan } else { p.muted });
                            text(context, label)
                                .font_size(FONT_BODY)
                                .weight(if active { 600 } else { 500 })
                                .color(if active { p.text } else { p.muted });
                            if !badge.is_empty() {
                                spacer(context);
                                text(context, badge)
                                    .font_size(9.0)
                                    .weight(600)
                                    .color(if active { p.cyan } else { p.faint });
                            }
                        });
                    let hovered = response.hovered;
                    let clicked = response.clicked;
                    drop(response);
                    context.animate(&format!("flagship-nav-{index}:hover"), if hovered { 1.0 } else { 0.0 });
                    if clicked {
                        state.nav = index;
                        probe.set(180 + index as i32);
                    }
                }
                container(context).height(1.0).width(184.0).background(p.line, 0.0);
                text(context, "OPERATE / 操作")
                    .font_size(10.0)
                    .weight(600)
                    .color(p.faint);
                for (index, (label, icon_name)) in [
                    ("调度 Scheduler", "settings"),
                    ("事件流 Events", "terminal"),
                ]
                .iter()
                .enumerate()
                {
                    let active = state.nav == index + 4;
                    let response = context
                        .clickable(&format!("flagship-nav-{}", index + 4))
                        .size(184.0, 34.0)
                        .gap(8.0)
                        .padding_x(10.0)
                        .background(
                            if active { with_alpha(p.violet, if p.dark { 24 } else { 18 }) } else { Color::TRANSPARENT },
                            8.0,
                        )
                        .align(AlignItems::Center)
                        .children(|context| {
                            icon(context, &format!("flagship-nav-{}-icon", index + 4), icon_name, 15.0, if active { p.violet } else { p.muted });
                            text(context, label)
                                .font_size(FONT_BODY)
                                .weight(if active { 600 } else { 500 })
                                .color(if active { p.text } else { p.muted });
                        });
                    let hovered = response.hovered;
                    let clicked = response.clicked;
                    drop(response);
                    context.animate(&format!("flagship-nav-{}:hover", index + 4), if hovered { 1.0 } else { 0.0 });
                    if clicked {
                        state.nav = index + 4;
                        probe.set(180 + index as i32 + 4);
                    }
                }
                spacer(context);
                // The bottom mission chip: one gradient, one progress line.
                // It is a single box: a nested absolute fill used to shift by
                // the parent's padding and left a second offset edge behind it.
                container(context)
                    .size(184.0, 118.0)
                    .draw([DrawCommand::LinearGradient {
                        x: 0.0,
                        y: 0.0,
                        width: 184.0,
                        height: 118.0,
                        radius: Radius::all(12.0),
                        start: Point::new(0.0, 0.0),
                        end: Point::new(1.0, 1.0),
                        stops: vec![
                            GradientStop { offset: 0.0, color: with_alpha(p.violet, if p.dark { 30 } else { 18 }) },
                            GradientStop { offset: 1.0, color: with_alpha(p.cyan, if p.dark { 18 } else { 10 }) },
                        ],
                    }])
                    .border(with_alpha(p.violet, 90), 12.0)
                    .padding(12.0)
                    .children(|context| {
                        column(context).gap(7.0).children(|context| {
                            text(context, "DEEP FIELD 7").font_size(9.0).weight(700).color(p.violet);
                            text(context, "连续观测 128 h").font_size(12.0).weight(600).color(p.text);
                            text(context, "信号锁定 / LOCKED").font_size(10.0).color(p.muted);
                            container(context).size(160.0, 3.0).draw([DrawCommand::RoundedRect {
                                x: 0.0,
                                y: 0.0,
                                width: 160.0,
                                height: 3.0,
                                radius: Radius::all(2.0),
                                color: with_alpha(p.mint, 55),
                            }, DrawCommand::RoundedRect {
                                x: 0.0,
                                y: 0.0,
                                width: 116.0,
                                height: 3.0,
                                radius: Radius::all(2.0),
                                color: p.mint,
                            }]);
                        });
                    });
            });
        });
}

fn main_column(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    content_width: f32,
    body_height: f32,
) {
    // The root layout drops the sidebar below 980 px.  Once that happens the
    // main column owns the whole canvas, and the two-column console no longer
    // has room for its fixed-width controls: stack it instead.  Keep this
    // threshold in sync with the root `narrow` decision in `demo`.
    let narrow = content_width < 1000.0;
    let padding = if narrow { 16.0 } else { 24.0 };
    let inner_width = (content_width - padding * 2.0).max(1.0);
    let stack = narrow;
    column(context)
        .width(content_width)
        .height(body_height)
        .padding(padding)
        .gap(12.0)
        .children(|context| {
            header_block(context, p, state, probe, inner_width, narrow);
            kpi_row(context, p, state, inner_width, narrow);
            if stack {
                spectrum_card(context, p, state, inner_width, 180.0);
                row(context).width(inner_width).gap(12.0).children(|context| {
                    storage_card(context, p, state, inner_width * 0.46 - 6.0, 170.0);
                    bands_card(context, p, state, inner_width - inner_width * 0.46 - 6.0, 170.0);
                });
                queue_card(context, p, state, probe, inner_width, 270.0);
                console_card(context, p, state, probe, inner_width, 340.0);
            } else {
                let chart_h = 270.0;
                let side_w = inner_width * 0.31 - 6.0;
                row(context).width(inner_width).gap(12.0).children(|context| {
                    spectrum_card(context, p, state, inner_width - side_w - 12.0, chart_h);
                    column(context).width(side_w).gap(12.0).children(|context| {
                        storage_card(context, p, state, side_w, chart_h * 0.52 - 6.0);
                        bands_card(context, p, state, side_w, chart_h * 0.48 - 6.0);
                    });
                });
                let table_w = inner_width * 0.66 - 6.0;
                let console_w = inner_width - table_w - 12.0;
                row(context).width(inner_width).gap(12.0).align(AlignItems::Stretch).children(|context| {
                    queue_card(context, p, state, probe, table_w, 340.0);
                    console_card(context, p, state, probe, console_w, 340.0);
                });
            }
        });
}

fn header_block(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    width: f32,
    narrow: bool,
) {
    row(context)
        .width(width)
        .height(if narrow { 58.0 } else { 54.0 })
        .align(AlignItems::Center)
        .children(|context| {
            column(context).gap(3.0).children(|context| {
                row(context).gap(10.0).align(AlignItems::Center).children(|context| {
                    text(context, "阵列总览").font_size(FONT_DISPLAY).weight(700).color(p.text);
                    if !narrow {
                        chip(context, "flagship-status", p, 76.0, 22.0, "NOMINAL", true);
                    }
                });
                text(context, "ARRAY OVERVIEW · DEEP FIELD 7 · 18 dishes online")
                    .font_size(10.0)
                    .weight(500)
                    .color(p.muted);
            });
            spacer(context);
            if narrow {
                if chip(context, "flagship-new-narrow", p, 140.0, 32.0, "新建观测 New", false) {
                    open_drawer(context, state, probe);
                }
            } else {
                if ghost_button(context, "flagship-export", p, 78.0, "Export") {
                    state.toasts.push_message(context, "导出任务已创建 / Export queued");
                    probe.set(171);
                }
                if primary_button(context, "flagship-new", p, 138.0, "新建观测 New") {
                    open_drawer(context, state, probe);
                }
            }
        });
}

fn open_drawer(context: &Context, state: &mut FlagshipState, probe: &Rc<Cell<i32>>) {
    state.drawer = true;
    probe.set(130);
    let _ = context;
}

fn kpi_row(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    width: f32,
    narrow: bool,
) {
    let values = [
        ("信号完整度", "SIGNAL INTEGRITY", "99.982%", "+0.014", p.cyan, 0.62),
        ("吞吐", "THROUGHPUT", "4.72 GB/s", "+8.2%", p.mint, 0.78),
        ("指向误差", "POINTING ERROR", "0.71″", "−0.06", p.amber, 0.41),
        ("活跃观测", "ACTIVE OBSERVATIONS", "14 / 18", "+3", p.violet, 0.55),
    ];
    if narrow {
        row(context).width(width).gap(12.0).children(|context| {
            for (index, value) in values.iter().enumerate().take(2) {
                kpi_card(context, p, state, width / 2.0 - 6.0, 96.0, index, *value);
            }
        });
        row(context).width(width).gap(12.0).children(|context| {
            for (index, value) in values.iter().enumerate().skip(2) {
                kpi_card(context, p, state, width / 2.0 - 6.0, 96.0, index, *value);
            }
        });
    } else {
        row(context).width(width).gap(12.0).children(|context| {
            for (index, value) in values.iter().enumerate() {
                kpi_card(context, p, state, width / 4.0 - 9.0, 96.0, index, *value);
            }
        });
    }
}

fn kpi_card(
    context: &mut Context,
    p: &Palette,
    _state: &mut FlagshipState,
    width: f32,
    height: f32,
    index: usize,
    value: (&str, &str, &str, &str, Color, f32),
) {
    let (label, english, amount, delta, accent, level) = value;
    let animated = context.animate(&format!("flagship-kpi-{index}"), level);
    card(context, p, width, height, 12.0, |context| {
        column(context).padding_xy(14.0, 12.0).gap(3.0).children(|context| {
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                text(context, label).font_size(11.0).weight(600).color(p.muted);
                spacer(context);
                text(context, english).font_size(8.0).weight(600).color(p.faint);
            });
            text(context, amount)
                .font_size(if height > 90.0 { 28.0 } else { 24.0 })
                .weight(700)
                .color(p.text);
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                text(context, delta).font_size(10.0).weight(600).color(accent);
                spacer(context);
                // A four-point sparkline: enough to read the pulse, not a chart.
                let mut xs = Vec::new();
                let mut ys = Vec::new();
                let points = [
                    level - 0.14, level - 0.06, level + 0.03, level + 0.16, level + 0.08,
                    level + 0.22, level + 0.13, level + 0.27, animated,
                ];
                for (point_index, point) in points.iter().enumerate() {
                    xs.push(point_index as f32 / (points.len() - 1) as f32);
                    ys.push(0.1 + point.clamp(0.0, 1.0) * 0.8);
                }
                let area = Rect::new(0.0, 0.0, 72.0, 20.0);
                let area_cmd = filled_path(
                    area_path(area, &xs, None, &ys, Curve::Linear),
                    with_alpha(accent, if p.dark { 34 } else { 48 }),
                );
                let line_cmd = stroked_path(line_path(area, &xs, &ys, Curve::Linear), 1.4, accent);
                container(context).size(72.0, 20.0).draw([area_cmd, line_cmd]);
            });
        });
    });
}

fn spectrum_card(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    width: f32,
    height: f32,
) {
    card(context, p, width, height, CARD_RADIUS, |context| {
        column(context).padding_xy(16.0, 14.0).gap(8.0).children(|context| {
            row(context).width(width - 32.0).align(AlignItems::Center).children(|context| {
                column(context).gap(2.0).children(|context| {
                    text(context, "信号谱").font_size(16.0).weight(700).color(p.text);
                    text(context, "SIGNAL SPECTRUM / 4.7 GB s⁻¹")
                        .font_size(9.0)
                        .weight(500)
                        .color(p.muted);
                });
                spacer(context);
                for (index, label) in ["1H", "6H", "24H"].iter().enumerate() {
                    if chip(&mut *context, &format!("flagship-span-{index}"), p, 34.0, 22.0, label, state.span == index) {
                        state.span = index;
                    }
                    if index < 2 {
                        container(context).width(5.0);
                    }
                }
            });
            let plot_w = width - 32.0;
            let plot_h = (height - 80.0).max(40.0);
            let xs: Vec<f32> = (0..state.spectrum.len())
                .map(|index| index as f32 / (state.spectrum.len() - 1) as f32)
                .collect();
            let mut ys = state.spectrum.clone();
            for y in &mut ys {
                *y = 0.12 + *y * 0.78;
            }
            let mut commands = grid(context, plot_w, plot_h, with_alpha(p.line, 150));
            // The live spectrum must not rasterize a fresh SVG mask every
            // frame: at DPR2 those paths alone fill the 4096 atlas. Rects and
            // lines are analytic quads, so the chart stays cheap while every
            // sample still moves.
            let columns = (plot_w.round() as usize).max(2);
            let column_w = plot_w / columns as f32;
            for column in 0..columns {
                let t = column as f32 / (columns - 1) as f32 * (ys.len() - 1) as f32;
                let index = (t.floor() as usize).min(ys.len() - 1);
                let next = (index + 1).min(ys.len() - 1);
                let fraction = t - index as f32;
                let y = ys[index] * (1.0 - fraction) + ys[next] * fraction;
                let top = (1.0 - y) * plot_h;
                commands.push(DrawCommand::Rect {
                    x: column as f32 * column_w,
                    y: top,
                    width: column_w,
                    height: plot_h - top,
                    color: with_alpha(p.cyan, if p.dark { 24 } else { 30 }),
                });
            }
            // A smoothed trace reads as the instrument's reference channel
            // behind the live acquisition.
            let mut reference = Vec::with_capacity(ys.len());
            for index in 0..ys.len() {
                let start = index.saturating_sub(4);
                let end = (index + 4).min(ys.len() - 1);
                let average: f32 =
                    ys[start..=end].iter().sum::<f32>() / (end - start + 1) as f32;
                reference.push(average);
            }
            for index in 0..ys.len() - 1 {
                commands.push(DrawCommand::Line {
                    x1: xs[index] * plot_w,
                    y1: (1.0 - reference[index]) * plot_h,
                    x2: xs[index + 1] * plot_w,
                    y2: (1.0 - reference[index + 1]) * plot_h,
                    width: 1.0,
                    color: with_alpha(p.violet, if p.dark { 150 } else { 130 }),
                });
                commands.push(DrawCommand::Line {
                    x1: xs[index] * plot_w,
                    y1: (1.0 - ys[index]) * plot_h,
                    x2: xs[index + 1] * plot_w,
                    y2: (1.0 - ys[index + 1]) * plot_h,
                    width: 1.6,
                    color: p.cyan,
                });
            }
            // A soft reference line where the last acquisition sits.
            let marker = (0.78 * (ys.len() - 1) as f32) as usize;
            commands.push(DrawCommand::Line {
                x1: plot_w * 0.78,
                y1: 0.0,
                x2: plot_w * 0.78,
                y2: plot_h,
                width: 1.0,
                color: with_alpha(p.mint, 140),
            });
            commands.push(DrawCommand::Circle {
                x: plot_w * 0.78,
                y: (1.0 - ys[marker]) * plot_h,
                radius: 3.0,
                color: p.mint,
            });
            container(context).size(plot_w, plot_h).draw(commands);
            row(context).width(plot_w).children(|context| {
                text(context, "−12 dB").font_size(9.0).color(p.faint);
                spacer(context);
                text(context, "117.4 MHz · baseline 0.52")
                    .font_size(9.0)
                    .color(p.faint);
            });
        });
    });
}

fn storage_card(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    width: f32,
    height: f32,
) {
    card(context, p, width, height, CARD_RADIUS, |context| {
        column(context).padding_xy(14.0, 12.0).gap(5.0).children(|context| {
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                column(context).gap(2.0).children(|context| {
                    text(context, "存储配额").font_size(14.0).weight(700).color(p.text);
                    text(context, "STORAGE / 72.4% USED").font_size(9.0).color(p.muted);
                });
                spacer(context);
                chip(context, "flagship-storage-used", p, 78.0, 20.0, "72.4% USED", true);
            });
            // Header (title + caption + chip), the 5 px gap and both 12 px
            // paddings take slightly more than the old 52 px estimate. Leave
            // the row 8 px shorter so it cannot push past the card's bottom
            // padding on the wide layout's 134 px card.
            let content_h = (height - 60.0).max(60.0);
            let donut = content_h.min(92.0).min(width - 120.0).max(52.0);
            let legend_w = (width - 28.0 - donut - 12.0).max(74.0);
            row(context)
                .width(width - 28.0)
                .height(content_h)
                .gap(12.0)
                .align(AlignItems::Center)
                .children(|context| {
                    let center_x = donut / 2.0;
                    let center_y = content_h / 2.0;
                    let outer = (donut / 2.0 - 3.0).max(20.0);
                    let inner = (outer * 0.70).max(16.0);
                    let slices = pie(&state.storage, 0.045);
                    let colors = [p.cyan, p.mint, p.violet, p.amber];
                    let mut commands = Vec::new();
                    for (index, slice) in slices.iter().enumerate() {
                        commands.push(DrawCommand::SvgPath {
                            x: 0.0,
                            y: 0.0,
                            width: 0.0,
                            height: 0.0,
                            path: sector_path(center_x, center_y, inner, outer, *slice),
                            fill: Some(colors[index]),
                            stroke: None,
                            stroke_width: 0.0,
                        });
                    }
                    commands.push(DrawCommand::Text {
                        x: center_x - 20.0,
                        y: center_y - 7.0,
                        text: "72.4%".to_string(),
                        font_size: 12.0,
                        weight: 700,
                        italic: false,
                        mono: false,
                        family: None,
                        color: p.text,
                        max_width: Some(40.0),
                        alignment: TextAlignment::Center,
                    });
                    container(context).size(donut, content_h).draw(commands);
                    let total: f64 = state.storage.iter().sum();
                    column(context).width(legend_w).gap(6.0).children(|context| {
                        for (index, label) in
                            ["Raw 原始", "Cal 校准", "Products 产品", "Archive 冷存"].iter().enumerate()
                        {
                            row(context).width(legend_w).align(AlignItems::Center).children(|context| {
                                container(context).size(7.0, 7.0).draw([DrawCommand::Circle {
                                    x: 3.5,
                                    y: 3.5,
                                    radius: 3.5,
                                    color: colors[index],
                                }]);
                                text(context, label).font_size(9.0).color(p.muted);
                                spacer(context);
                                let percent = state.storage[index] / total * 100.0;
                                text(context, &format!("{percent:.0}%"))
                                    .font_size(9.0)
                                    .weight(600)
                                    .color(p.text);
                            });
                        }
                    });
                });
        });
    });
}

fn bands_card(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    width: f32,
    height: f32,
) {
    card(context, p, width, height, CARD_RADIUS, |context| {
        column(context).padding_xy(14.0, 12.0).gap(6.0).children(|context| {
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                column(context).gap(2.0).children(|context| {
                    text(context, "波段负载").font_size(14.0).weight(700).color(p.text);
                    text(context, "BAND UTILIZATION").font_size(9.0).color(p.muted);
                });
                spacer(context);
                chip(context, "flagship-band-live", p, 48.0, 20.0, "LIVE", true);
            });
            let plot_w = width - 28.0;
            // 12 px top/bottom padding + 30 px header + 6 px gap + 16 px
            // label strip. The old -58 estimate ignored the header and left
            // L/S/X/Ka straddling the card border.
            let plot_h = (height - 76.0).max(44.0);
            let labels = ["L", "S", "X", "Ka"];
            let colors = [p.cyan, p.mint, p.violet, p.amber];
            let bar_w = (plot_w - 42.0) / 4.0;
            let mut commands = vec![DrawCommand::Line {
                x1: 0.0,
                y1: plot_h - 1.0,
                x2: plot_w,
                y2: plot_h - 1.0,
                width: 1.0,
                color: p.line,
            }];
            for (index, band) in state.bands.iter().enumerate() {
                let x = index as f32 * (bar_w + 10.0) + 4.0;
                let bar_h = (*band * (plot_h - 16.0)).max(7.0);
                commands.push(DrawCommand::RoundedRect {
                    x,
                    y: 5.0,
                    width: bar_w,
                    height: plot_h - 6.0,
                    radius: Radius::all(4.0),
                    color: with_alpha(p.line, if p.dark { 70 } else { 55 }),
                });
                commands.push(DrawCommand::RoundedRect {
                    x,
                    y: plot_h - bar_h - 1.0,
                    width: bar_w,
                    height: bar_h,
                    radius: Radius::all(4.0),
                    color: with_alpha(colors[index], if p.dark { 34 } else { 36 }),
                });
                commands.push(DrawCommand::RoundedRect {
                    x,
                    y: plot_h - bar_h * 0.76 - 1.0,
                    width: bar_w,
                    height: bar_h * 0.76,
                    radius: Radius::all(4.0),
                    color: colors[index],
                });
                commands.push(DrawCommand::Text {
                    x: x + bar_w / 2.0 - 11.0,
                    y: (plot_h - bar_h - 13.0).max(0.0),
                    text: format!("{:.0}%", *band * 100.0),
                    font_size: 8.0,
                    weight: 600,
                    italic: false,
                    mono: false,
                    family: None,
                    color: p.muted,
                    max_width: Some(24.0),
                    alignment: TextAlignment::Center,
                });
                commands.push(DrawCommand::Text {
                    x: x + bar_w / 2.0 - 7.0,
                    y: plot_h + 3.0,
                    text: labels[index].to_string(),
                    font_size: 9.0,
                    weight: 600,
                    italic: false,
                    mono: false,
                    family: None,
                    color: p.muted,
                    max_width: Some(20.0),
                    alignment: TextAlignment::Center,
                });
            }
            container(context).size(plot_w, plot_h + 16.0).draw(commands);
        });
    });
}

fn queue_card(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    width: f32,
    height: f32,
) {
    let row_hovered = context.hover("flagship-table");
    let wheel = context.wheel_delta().1;
    let max_scroll = (state.rows.len() as f32 * ROW_HEIGHT - TABLE_VIEWPORT).max(0.0);
    if row_hovered && wheel.abs() > 0.0 {
        state.table_scroll = (state.table_scroll + wheel).clamp(0.0, max_scroll);
        probe.set(300 + (state.table_scroll / ROW_HEIGHT).floor() as i32);
    }
    card(context, p, width, height, CARD_RADIUS, |context| {
        column(context).padding_xy(14.0, 12.0).gap(7.0).children(|context| {
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                column(context).gap(2.0).children(|context| {
                    text(context, "观测队列").font_size(14.0).weight(700).color(p.text);
                    text(context, "OBSERVATION QUEUE / 1,024 TARGETS")
                        .font_size(9.0)
                        .color(p.muted);
                });
                spacer(context);
                text(context, "▽ 最新优先").font_size(9.0).color(p.faint);
            });
            let table_w = width - 28.0;
            let id_w = 68.0;
            let band_w = 42.0;
            let snr_w = 48.0;
            let status_w = 74.0;
            let progress_w = 74.0;
            let target_w = (table_w - id_w - band_w - snr_w - status_w - progress_w).max(80.0);
            row(context).width(table_w).height(24.0).padding_x(8.0).children(|context| {
                text(context, "ID").font_size(9.0).weight(600).color(p.faint).width(id_w);
                text(context, "目标 TARGET").font_size(9.0).weight(600).color(p.faint).width(target_w);
                text(context, "BAND").font_size(9.0).weight(600).color(p.faint).width(band_w);
                text(context, "SNR").font_size(9.0).weight(600).color(p.faint).width(snr_w);
                text(context, "STATUS").font_size(9.0).weight(600).color(p.faint).width(status_w);
                text(context, "PROGRESS").font_size(9.0).weight(600).color(p.faint).width(progress_w);
            });
            container(context)
                .size(table_w, TABLE_VIEWPORT)
                .interactive("flagship-table")
                .clip()
                .children(|context| {
                    let first = (state.table_scroll / ROW_HEIGHT).floor() as usize;
                    let offset = state.table_scroll - first as f32 * ROW_HEIGHT;
                    let visible = (TABLE_VIEWPORT / ROW_HEIGHT).ceil() as usize + 1;
                    for visible_index in 0..visible {
                        let index = first + visible_index;
                        if index >= state.rows.len() {
                            break;
                        }
                        let entry = &state.rows[index];
                        let y = visible_index as f32 * ROW_HEIGHT - offset;
                        let row_id = format!("flagship-row-{index}");
                        let hovered = context.hover(&row_id);
                        if hovered && context.pointer_down() {
                            state.selected_row = index;
                        }
                        let selected = state.selected_row == index;
                        container(context)
                            .absolute(0.0, y)
                            .size(table_w, ROW_HEIGHT)
                            .interactive(&row_id)
                            .background(
                                if selected {
                                    with_alpha(p.cyan, if p.dark { 22 } else { 18 })
                                } else if hovered {
                                    with_alpha(p.raised, if p.dark { 255 } else { 255 })
                                } else {
                                    Color::TRANSPARENT
                                },
                                6.0,
                            )
                            .children(|context| {
                                row(context)
                                    .size(table_w, ROW_HEIGHT)
                                    .padding_x(8.0)
                                    .align(AlignItems::Center)
                                    .children(|context| {
                                        text(context, &entry.id).font_size(10.0).mono().color(p.muted).width(id_w);
                                        text(context, &entry.target).font_size(10.0).color(p.text).width(target_w);
                                        text(context, entry.band).font_size(10.0).weight(600).color(p.cyan).width(band_w);
                                        text(context, &format!("{:.1}σ", entry.snr))
                                            .font_size(10.0)
                                            .color(if entry.snr > 24.0 { p.mint } else { p.muted })
                                            .width(snr_w);
                                        text(context, status_label(entry.status))
                                            .font_size(9.0)
                                            .weight(600)
                                            .color(status_color(entry.status, p))
                                            .width(status_w);
                                        let progress_w_inner = progress_w - 6.0;
                                        container(context).size(progress_w_inner, 3.0).draw([
                                            DrawCommand::RoundedRect {
                                                x: 0.0,
                                                y: 0.0,
                                                width: progress_w_inner,
                                                height: 3.0,
                                                radius: Radius::all(2.0),
                                                color: with_alpha(p.line, 180),
                                            },
                                            DrawCommand::RoundedRect {
                                                x: 0.0,
                                                y: 0.0,
                                                width: progress_w_inner * entry.progress,
                                                height: 3.0,
                                                radius: Radius::all(2.0),
                                                color: status_color(entry.status, p),
                                            },
                                        ]);
                                    });
                            });
                    }
                });
            row(context).width(table_w).align(AlignItems::Center).children(|context| {
                text(context, &format!("第 {} / 1024 行 · 滚动以虚拟加载", (state.table_scroll / ROW_HEIGHT).floor() as usize + 1))
                    .font_size(9.0)
                    .color(p.faint);
                spacer(context);
                text(context, "⌘ 搜索队列").font_size(9.0).color(p.faint);
            });
        });
    });
}

fn status_label(status: &str) -> &'static str {
    match status {
        "LOCKED" => "锁定",
        "TRACKING" => "跟踪",
        "QUEUED" => "排队",
        _ => "复核",
    }
}

fn status_color(status: &str, p: &Palette) -> Color {
    match status {
        "LOCKED" => p.mint,
        "TRACKING" => p.cyan,
        "QUEUED" => p.amber,
        _ => p.violet,
    }
}

fn console_card(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    width: f32,
    height: f32,
) {
    card(context, p, width, height, CARD_RADIUS, |context| {
        // 5 px gaps accumulated ~6 px past the 340 px card; 4 px keeps the
        // last event row inside the bottom padding.
        column(context).padding_xy(14.0, 10.0).gap(4.0).children(|context| {
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                column(context).gap(2.0).children(|context| {
                    text(context, "指令控制台").font_size(14.0).weight(700).color(p.text);
                    text(context, "COMMAND CONSOLE / BAND 7").font_size(9.0).color(p.muted);
                });
                spacer(context);
                text(context, "● ARM").font_size(9.0).weight(600).color(p.coral);
            });
            text(context, "目标编号 / TARGET").font_size(10.0).weight(600).color(p.muted);
            let response = text_field_placeholder(
                context,
                "flagship-target",
                &mut state.target,
                "Sgr A* / 源名称",
            );
            if response.changed {
                probe.set(175);
            }
            row(context).width(width - 28.0).gap(10.0).children(|context| {
                column(context).width((width - 38.0) / 2.0).gap(4.0).children(|context| {
                    text(context, "波段 / BAND").font_size(10.0).weight(600).color(p.muted);
                    let selected = select(
                        context,
                        "flagship-band",
                        &mut state.band,
                        &["L-band", "S-band", "X-band", "Ka-band"],
                    );
                    if selected.changed {
                        probe.set(140 + selected.selected as i32);
                    }
                });
                column(context).width((width - 38.0) / 2.0).gap(4.0).children(|context| {
                    text(context, "积分 / INTEGRATION").font_size(10.0).weight(600).color(p.muted);
                    container(context)
                        .size((width - 38.0) / 2.0, 28.0)
                        .background(p.field, 6.0)
                        .border(p.line, 6.0)
                        .align(AlignItems::Center)
                        .padding_x(8.0)
                        .children(|context| {
                            text(context, "6.2 s · coherent")
                                .font_size(11.0)
                                .color(p.text);
                        });
                });
            });
            row(context).width(width - 28.0).height(26.0).align(AlignItems::Center).children(|context| {
                let label = context
                    .clickable("flagship-auto-label")
                    .size(150.0, 24.0)
                    .align(AlignItems::Center)
                    .children(|context| {
                        text(context, "自动校准 / Auto-calibrate")
                            .font_size(10.0)
                            .color(p.muted);
                    });
                if label.clicked {
                    state.auto_calibrate = !state.auto_calibrate;
                    probe.set(if state.auto_calibrate { 151 } else { 150 });
                }
                let mut checked = state.auto_calibrate;
                let switched = switch(context, "flagship-auto-calibrate", &mut checked);
                if switched.changed {
                    state.auto_calibrate = checked;
                    probe.set(if checked { 151 } else { 150 });
                }
                spacer(context);
                text(context, if state.auto_calibrate { "ON" } else { "OFF" })
                    .font_size(9.0)
                    .weight(600)
                    .color(if state.auto_calibrate { p.mint } else { p.faint });
            });
            row(context).width(width - 28.0).align(AlignItems::Center).children(|context| {
                text(context, "增益 / GAIN").font_size(10.0).weight(600).color(p.muted);
                spacer(context);
                text(context, &format!("{:.0} dB", state.gain))
                    .font_size(10.0)
                    .color(p.text);
            });
            if slider(context, "flagship-gain", &mut state.gain, 0.0, 100.0).changed {
                probe.set(160 + state.gain as i32);
            }
            row(context).width(width - 28.0).gap(8.0).align(AlignItems::Center).children(|context| {
                if primary_button(context, "flagship-transmit", p, 146.0, "发射 Transmit") {
                    state.toasts.push_message(context, "指令已发送 / Command transmitted · ACK 42 ms");
                    probe.set(170);
                }
                if ghost_button(context, "flagship-reset", p, 76.0, "Reset") {
                    state.gain = 72.0;
                    state.target = "Sgr A*".to_string();
                    probe.set(172);
                }
            });
            container(context).height(1.0).width(width - 28.0).background(p.line, 0.0);
            text(context, "EVENTS / 事件流").font_size(9.0).weight(600).color(p.faint);
            let events = [
                ("12:04:22", "Array lock acquired · 阵列锁定", p.mint),
                ("12:04:19", "Calibration drift 0.3σ · 校准漂移", p.amber),
                ("12:03:58", "Buffer flushed to cold store · 已落盘", p.cyan),
            ];
            for (time, message, color) in events {
                row(context).width(width - 28.0).gap(8.0).align(AlignItems::Center).children(|context| {
                    container(context).size(5.0, 5.0).draw([DrawCommand::Circle {
                        x: 2.5,
                        y: 2.5,
                        radius: 2.5,
                        color,
                    }]);
                    text(context, time).font_size(9.0).mono().color(p.faint);
                    text(context, message).font_size(9.0).color(p.muted);
                });
            }
            let _ = height;
        });
    });
}

fn drawer_layer(
    context: &mut Context,
    p: &Palette,
    state: &mut FlagshipState,
    probe: &Rc<Cell<i32>>,
    width: f32,
    height: f32,
) {
    let progress = drawer_progress(context, state.drawer);
    let panel_w = width.min(380.0);
    let left = width - panel_w * progress;
    container(context)
        .absolute(0.0, 0.0)
        .size(width, height)
        .draw([DrawCommand::BackdropBlur {
            x: 0.0,
            y: 0.0,
            width,
            height,
            radius: Radius::all(0.0),
            blur: 8.0,
        }, DrawCommand::Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
            color: with_alpha(p.veil, (progress * 180.0) as u8),
        }]);
    if progress <= 0.001 {
        return;
    }
    container(context)
        .absolute(left, 0.0)
        .size(panel_w, height)
        .draw([
            DrawCommand::Shadow {
                x: 0.0,
                y: 0.0,
                width: panel_w,
                height,
                radius: 0.0,
                offset_x: -12.0,
                offset_y: 0.0,
                blur: 36.0,
                color: p.shadow,
            },
            DrawCommand::LinearGradient {
                x: 0.0,
                y: 0.0,
                width: panel_w,
                height,
                radius: Radius::all(0.0),
                start: Point::new(0.0, 0.0),
                end: Point::new(1.0, 1.0),
                stops: vec![
                    GradientStop { offset: 0.0, color: p.panel },
                    GradientStop { offset: 1.0, color: p.bg_b },
                ],
            },
            DrawCommand::Rect {
                x: 0.0,
                y: 0.0,
                width: panel_w,
                height,
                color: Color::TRANSPARENT,
            },
        ])
        .children(|context| {
            column(context).padding(20.0).gap(12.0).children(|context| {
                row(context).width(panel_w - 40.0).align(AlignItems::Center).children(|context| {
                    column(context).gap(2.0).children(|context| {
                        text(context, "新建观测").font_size(20.0).weight(700).color(p.text);
                        text(context, "SCHEDULE OBSERVATION / 队列写入").font_size(9.0).color(p.muted);
                    });
                    spacer(context);
                    if chip(context, "flagship-drawer-close", p, 28.0, 28.0, "×", false) {
                        state.drawer = false;
                        probe.set(131);
                    }
                });
                container(context).height(1.0).width(panel_w - 40.0).background(p.line, 0.0);
                text(context, "目标 / TARGET").font_size(10.0).weight(600).color(p.muted);
                text_field_placeholder(context, "flagship-drawer-target", &mut state.target, "Sgr A* / 源名称");
                row(context).width(panel_w - 40.0).gap(10.0).children(|context| {
                    column(context).width((panel_w - 50.0) / 2.0).gap(4.0).children(|context| {
                        text(context, "波段 / BAND").font_size(10.0).weight(600).color(p.muted);
                        let mut band = state.band;
                        let selected = select(context, "flagship-drawer-band", &mut band, &["L-band", "S-band", "X-band", "Ka-band"]);
                        if selected.changed {
                            state.band = band;
                            probe.set(140 + selected.selected as i32);
                        }
                    });
                    column(context).width((panel_w - 50.0) / 2.0).gap(4.0).children(|context| {
                        text(context, "优先级 / PRIORITY").font_size(10.0).weight(600).color(p.muted);
                        container(context)
                            .size((panel_w - 50.0) / 2.0, 28.0)
                            .background(p.field, 6.0)
                            .border(p.line, 6.0)
                            .align(AlignItems::Center)
                            .padding_x(8.0)
                            .children(|context| {
                                text(context, "P1 · 高").font_size(11.0).color(p.text);
                            });
                    });
                });
                text(context, "备注 / NOTES").font_size(10.0).weight(600).color(p.muted);
                container(context).size(panel_w - 40.0, 88.0).background(p.field, 8.0).border(p.line, 8.0).padding(10.0).children(|context| {
                    text(context, "保持 6.2 s 相干积分；目标在 12:16 UTC 进入最佳基线。")
                        .font_size(11.0)
                        .color(p.muted);
                });
                row(context).width(panel_w - 40.0).children(|context| {
                    text(context, "预计窗口 42 min · 18 dishes").font_size(9.0).color(p.faint);
                });
                spacer(context);
                if primary_button(context, "flagship-drawer-submit", p, panel_w - 40.0, "写入队列 Queue observation") {
                    state.drawer = false;
                    state.toasts.push_message(context, "观测已排队 / Observation queued · P1");
                    probe.set(132);
                }
                if ghost_button(context, "flagship-drawer-cancel", p, panel_w - 40.0, "取消 Cancel") {
                    state.drawer = false;
                    probe.set(133);
                }
            });
        });
}

fn performance_overlay(context: &mut Context, p: &Palette, state: &FlagshipState, width: f32) {
    let panel_w = 232.0;
    let left = width - panel_w - 20.0;
    let stats = state.stats;
    container(context)
        .absolute(left, 68.0)
        .size(panel_w, 176.0)
        .draw([shadow_rect(panel_w, 176.0, 12.0, 8.0, 24.0, p.shadow)])
        .children(|context| {
            container(context)
                .size(panel_w, 176.0)
                .background(with_alpha(p.panel, if p.dark { 245 } else { 252 }), 12.0)
                .border(p.line, 12.0)
                .padding_xy(14.0, 12.0)
                .children(|context| {
                    column(context).gap(7.0).children(|context| {
                        row(context).width(panel_w - 28.0).align(AlignItems::Center).children(|context| {
                            text(context, "PERFORMANCE").font_size(9.0).weight(700).color(p.cyan);
                            spacer(context);
                            text(context, if state.dark { "DARK" } else { "LIGHT" })
                                .font_size(8.0)
                                .color(p.faint);
                        });
                        row(context).width(panel_w - 28.0).children(|context| {
                            text(context, &format!("{:.1}", state.fps)).font_size(24.0).weight(700).color(p.text);
                            column(context).gap(1.0).children(|context| {
                                text(context, "FPS").font_size(9.0).weight(600).color(p.muted);
                                text(context, "frame clock").font_size(8.0).color(p.faint);
                            });
                            spacer(context);
                            text(context, &format!("{:.2} ms", stats.frame.total_ms))
                                .font_size(12.0)
                                .weight(600)
                                .color(p.mint);
                        });
                        let rows = [
                            ("damage".to_string(), format!("{:.1}%", stats.damage_ratio * 100.0), p.amber),
                            ("commands".to_string(), stats.commands.to_string(), p.violet),
                            ("instances".to_string(), if stats.instances == 0 { "—".to_string() } else { stats.instances.to_string() }, p.cyan),
                        ];
                        for (label, value, color) in rows {
                            row(context).width(panel_w - 28.0).align(AlignItems::Center).children(|context| {
                                text(context, &label).font_size(10.0).color(p.muted);
                                spacer(context);
                                text(context, &value).font_size(10.0).weight(600).color(color);
                            });
                        }
                        let bars = [
                            (stats.damage_ratio.clamp(0.0, 1.0), p.amber),
                            ((stats.commands.min(1_200) as f32 / 1_200.0), p.violet),
                            ((stats.instances.min(8_000) as f32 / 8_000.0), p.cyan),
                        ];
                        row(context).width(panel_w - 28.0).gap(5.0).children(|context| {
                            for (fraction, color) in bars {
                                container(context).size((panel_w - 38.0) / 3.0, 3.0).draw([
                                    DrawCommand::RoundedRect {
                                        x: 0.0,
                                        y: 0.0,
                                        width: (panel_w - 38.0) / 3.0,
                                        height: 3.0,
                                        radius: Radius::all(2.0),
                                        color: with_alpha(color, 45),
                                    },
                                    DrawCommand::RoundedRect {
                                        x: 0.0,
                                        y: 0.0,
                                        width: (panel_w - 38.0) / 3.0 * fraction,
                                        height: 3.0,
                                        radius: Radius::all(2.0),
                                        color,
                                    },
                                ]);
                            }
                        });
                        text(context, "Σ 关闭：点击顶栏 Σ").font_size(8.0).color(p.faint);
                    });
                });
        });
}

/// Updates the host-owned stats snapshot after presentation.
pub fn store_stats(
    state: &Rc<RefCell<FlagshipState>>,
    stats: FlagshipStats,
) {
    let mut state = state.borrow_mut();
    state.stats = stats;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flagship_state_has_a_thousand_rows_and_live_data() {
        let state = FlagshipState::new();
        assert!(state.rows.len() >= 1_000);
        assert_eq!(state.spectrum.len(), 64);
        assert!(state.bands.iter().all(|value| *value > 0.0));
    }

    #[test]
    fn palette_keeps_dark_and_light_distinct() {
        let dark = Palette::new(true);
        let light = Palette::new(false);
        assert_ne!(dark.bg_a, light.bg_a);
        assert_ne!(dark.text, light.text);
        assert_ne!(dark.panel, light.panel);
    }
}
