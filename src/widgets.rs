//! Small custom UI pieces: OLED theme, painted icons, logo, title bar, colour picker
//! and the drag-and-drop overlay.

use eframe::egui::{
    self, Color32, CornerRadius, Id, Mesh, Pos2, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, ViewportCommand, Widget, ecolor::Hsva, epaint::Shadow,
};

pub const ACCENT: Color32 = Color32::from_rgb(70, 225, 150);
const TEXT: Color32 = Color32::from_rgb(214, 214, 214);
const TEXT_WEAK: Color32 = Color32::from_rgb(130, 130, 130);
const BORDER: Color32 = Color32::from_rgb(38, 38, 38);
pub const DANGER: Color32 = Color32::from_rgb(240, 90, 90);
pub const TITLE_BAR_HEIGHT: f32 = 34.0;

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

/// How the window itself looks (app settings in the title bar).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Frosted glass: the blurred desktop shows through the panels.
    pub glass: bool,
    /// How dark the glass is, 0 = clear, 1 = solid black.
    pub tint: f32,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            glass: false,
            tint: 0.55,
        }
    }
}

impl Appearance {
    /// Fill for panels and the title bar.
    pub fn panel_fill(self) -> Color32 {
        if self.glass {
            Color32::from_black_alpha((self.tint.clamp(0.0, 1.0) * 255.0) as u8)
        } else {
            Color32::BLACK
        }
    }
}

pub fn apply_theme(ctx: &egui::Context, look: Appearance) {
    let mut v = egui::Visuals::dark();
    let grey = |n: u8| Color32::from_rgb(n, n, n);
    v.panel_fill = look.panel_fill();
    v.window_fill = grey(10);
    v.extreme_bg_color = grey(8);
    v.faint_bg_color = grey(13);
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.window_shadow = Shadow::NONE;
    v.popup_shadow = Shadow::NONE;
    v.override_text_color = None;
    v.slider_trailing_fill = true;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.hyperlink_color = ACCENT;

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = look.panel_fill();
    w.noninteractive.weak_bg_fill = look.panel_fill();
    w.noninteractive.bg_stroke = Stroke::new(1.0, grey(28));
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    for (state, fill) in [
        (&mut w.inactive, grey(20)),
        (&mut w.hovered, grey(31)),
        (&mut w.active, grey(40)),
        (&mut w.open, grey(26)),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, BORDER);
        state.fg_stroke = Stroke::new(1.0, TEXT);
        state.corner_radius = CornerRadius::same(4);
    }
    w.hovered.bg_stroke = Stroke::new(1.0, grey(60));
    w.active.bg_stroke = Stroke::new(1.0, ACCENT);
    w.inactive.bg_stroke = Stroke::NONE;
    ctx.set_visuals(v);
}

// ---------------------------------------------------------------------------
// Logo
// ---------------------------------------------------------------------------

/// Intensity of logo cell (i, j): a diagonal ramp, like an ASCII density ramp.
fn logo_cell(i: usize, j: usize) -> f32 {
    0.2 + 0.8 * (i + j) as f32 / 4.0
}

pub fn paint_logo(painter: &egui::Painter, rect: Rect) {
    let s = rect.width().min(rect.height());
    let r = Rect::from_center_size(rect.center(), Vec2::splat(s));
    painter.rect(
        r,
        CornerRadius::same((s * 0.22) as u8),
        Color32::from_rgb(12, 12, 12),
        Stroke::new(1.0, ACCENT),
        StrokeKind::Inside,
    );
    let pad = s * 0.2;
    let gap = s * 0.06;
    let cell = (s - 2.0 * pad - 2.0 * gap) / 3.0;
    for j in 0..3 {
        for i in 0..3 {
            let min =
                r.min + Vec2::new(pad + i as f32 * (cell + gap), pad + j as f32 * (cell + gap));
            painter.rect_filled(
                Rect::from_min_size(min, Vec2::splat(cell)),
                CornerRadius::same(1),
                ACCENT.gamma_multiply(logo_cell(i, j)),
            );
        }
    }
}

/// The same logo rasterised for the window/taskbar icon.
pub fn app_icon(size: u32) -> egui::IconData {
    let s = size as f32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let radius = s * 0.22;
    let border = (s / 24.0).max(1.0);
    let pad = s * 0.2;
    let gap = s * 0.06;
    let cell = (s - 2.0 * pad - 2.0 * gap) / 3.0;
    let [ar, ag, ab, _] = ACCENT.to_array();
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Signed distance to the rounded square.
            let qx = (fx - s / 2.0).abs() - (s / 2.0 - radius);
            let qy = (fy - s / 2.0).abs() - (s / 2.0 - radius);
            let d = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
            if d > 0.0 {
                continue;
            }
            let mut c = [12u8, 12, 12];
            if d > -border {
                c = [ar, ag, ab];
            }
            for j in 0..3 {
                for i in 0..3 {
                    let x0 = pad + i as f32 * (cell + gap);
                    let y0 = pad + j as f32 * (cell + gap);
                    if fx >= x0 && fx < x0 + cell && fy >= y0 && fy < y0 + cell {
                        let k = logo_cell(i, j);
                        c = [ar, ag, ab].map(|v| (v as f32 * k) as u8);
                    }
                }
            }
            let o = ((y * size + x) * 4) as usize;
            rgba[o..o + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}

// ---------------------------------------------------------------------------
// Icons
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Open,
    Export,
    Image,
    Copy,
    Play,
    Pause,
    SkipBack,
    SkipForward,
    StepBack,
    StepForward,
    Reset,
    Download,
    Minimize,
    Maximize,
    Restore,
    Close,
    Settings,
    Update,
}

pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height()) / 2.0;
    let st = Stroke::new(1.4, color);
    let p = |x: f32, y: f32| Pos2::new(c.x + x * s, c.y + y * s);
    match icon {
        Icon::Play => {
            painter.add(Shape::convex_polygon(
                vec![p(-0.55, -0.75), p(0.75, 0.0), p(-0.55, 0.75)],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Pause => {
            for x in [-0.55, 0.2] {
                painter.rect_filled(Rect::from_min_max(p(x, -0.7), p(x + 0.35, 0.7)), 1.0, color);
            }
        }
        Icon::SkipBack | Icon::SkipForward => {
            let d = if icon == Icon::SkipForward { 1.0 } else { -1.0 };
            for off in [-0.45, 0.35] {
                let o = off * d;
                painter.add(Shape::convex_polygon(
                    vec![
                        p(o - 0.4 * d, -0.6),
                        p(o + 0.4 * d, 0.0),
                        p(o - 0.4 * d, 0.6),
                    ],
                    color,
                    Stroke::NONE,
                ));
            }
        }
        Icon::StepBack | Icon::StepForward => {
            let d = if icon == Icon::StepForward { 1.0 } else { -1.0 };
            painter.add(Shape::convex_polygon(
                vec![p(-0.5 * d, -0.6), p(0.3 * d, 0.0), p(-0.5 * d, 0.6)],
                color,
                Stroke::NONE,
            ));
            painter.rect_filled(
                Rect::from_center_size(p(0.5 * d, 0.0), Vec2::new(s * 0.22, s * 1.2)),
                0.5,
                color,
            );
        }
        Icon::Reset => {
            // Circular arrow, counter-clockwise.
            let pts: Vec<Pos2> = (0..=20)
                .map(|i| {
                    let a = (-40.0 + i as f32 * 14.0f32).to_radians();
                    p(0.65 * a.cos(), 0.65 * a.sin())
                })
                .collect();
            let start = pts[0];
            painter.add(Shape::line(pts, st));
            painter.add(Shape::convex_polygon(
                vec![
                    start + Vec2::new(-0.35 * s, -0.05 * s),
                    start + Vec2::new(0.25 * s, -0.2 * s),
                    start + Vec2::new(0.05 * s, 0.35 * s),
                ],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Download => {
            painter.line_segment([p(0.0, -0.8), p(0.0, 0.35)], st);
            painter.line_segment([p(-0.4, -0.05), p(0.0, 0.35)], st);
            painter.line_segment([p(0.4, -0.05), p(0.0, 0.35)], st);
            painter.line_segment([p(-0.8, 0.75), p(0.8, 0.75)], st);
        }
        Icon::Open => {
            painter.add(Shape::closed_line(
                vec![
                    p(-0.85, -0.6),
                    p(-0.3, -0.6),
                    p(-0.15, -0.4),
                    p(0.85, -0.4),
                    p(0.85, 0.65),
                    p(-0.85, 0.65),
                ],
                st,
            ));
            painter.line_segment([p(-0.85, -0.15), p(0.85, -0.15)], st);
        }
        Icon::Export => {
            painter.line_segment([p(0.0, 0.35), p(0.0, -0.8)], st);
            painter.line_segment([p(-0.4, -0.4), p(0.0, -0.8)], st);
            painter.line_segment([p(0.4, -0.4), p(0.0, -0.8)], st);
            painter.add(Shape::line(
                vec![p(-0.8, 0.05), p(-0.8, 0.75), p(0.8, 0.75), p(0.8, 0.05)],
                st,
            ));
        }
        Icon::Image => {
            painter.rect_stroke(
                Rect::from_min_max(p(-0.85, -0.65), p(0.85, 0.65)),
                2.0,
                st,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![
                    p(-0.85, 0.45),
                    p(-0.25, -0.1),
                    p(0.15, 0.3),
                    p(0.4, 0.05),
                    p(0.85, 0.45),
                ],
                st,
            ));
            painter.circle_filled(p(0.4, -0.3), s * 0.14, color);
        }
        Icon::Copy => {
            painter.rect_stroke(
                Rect::from_min_max(p(-0.35, -0.8), p(0.8, 0.35)),
                2.0,
                st,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![
                    p(-0.35, -0.35),
                    p(-0.8, -0.35),
                    p(-0.8, 0.8),
                    p(0.35, 0.8),
                    p(0.35, 0.35),
                ],
                st,
            ));
        }
        Icon::Minimize => {
            painter.line_segment([p(-0.6, 0.0), p(0.6, 0.0)], Stroke::new(1.0, color));
        }
        Icon::Maximize => {
            painter.rect_stroke(
                Rect::from_min_max(p(-0.55, -0.55), p(0.55, 0.55)),
                0.0,
                Stroke::new(1.0, color),
                StrokeKind::Middle,
            );
        }
        Icon::Restore => {
            let st = Stroke::new(1.0, color);
            painter.rect_stroke(
                Rect::from_min_max(p(-0.6, -0.35), p(0.35, 0.6)),
                0.0,
                st,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![
                    p(-0.35, -0.35),
                    p(-0.35, -0.6),
                    p(0.6, -0.6),
                    p(0.6, 0.35),
                    p(0.35, 0.35),
                ],
                st,
            ));
        }
        Icon::Close => {
            let st = Stroke::new(1.0, color);
            painter.line_segment([p(-0.55, -0.55), p(0.55, 0.55)], st);
            painter.line_segment([p(0.55, -0.55), p(-0.55, 0.55)], st);
        }
        Icon::Settings => {
            // Gear: eight teeth around a ring.
            let st = Stroke::new(1.6, color);
            for k in 0..8 {
                let a = k as f32 * std::f32::consts::TAU / 8.0;
                let (sn, cs) = a.sin_cos();
                painter.line_segment([p(cs * 0.5, sn * 0.5), p(cs * 0.85, sn * 0.85)], st);
            }
            painter.circle_stroke(c, s * 0.52, st);
            painter.circle_stroke(c, s * 0.2, Stroke::new(1.2, color));
        }
        Icon::Update => {
            // Arrow down into a tray.
            let st = Stroke::new(1.6, color);
            painter.line_segment([p(0.0, -0.85), p(0.0, 0.3)], st);
            painter.add(Shape::line(
                vec![p(-0.45, -0.15), p(0.0, 0.3), p(0.45, -0.15)],
                st,
            ));
            painter.add(Shape::line(
                vec![p(-0.8, 0.35), p(-0.8, 0.8), p(0.8, 0.8), p(0.8, 0.35)],
                st,
            ));
        }
    }
}

/// A button with a painted icon and optional text.
pub struct IconButton<'a> {
    icon: Icon,
    text: Option<&'a str>,
    accent: bool,
    danger: bool,
    size: f32,
}

impl<'a> IconButton<'a> {
    pub fn new(icon: Icon) -> Self {
        Self {
            icon,
            text: None,
            accent: false,
            danger: false,
            size: 26.0,
        }
    }
    pub fn text(mut self, text: &'a str) -> Self {
        self.text = Some(text);
        self
    }
    /// Highlighted primary action.
    pub fn accent(mut self) -> Self {
        self.accent = true;
        self
    }
    /// Destructive action: red text and outline.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
    /// Larger button (e.g. the main transport controls).
    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }
}

impl Widget for IconButton<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        let icon_px = (self.size * 0.5).round();
        let pad = (self.size - icon_px) / 2.0;
        let galley = self.text.map(|t| {
            ui.painter().layout_no_wrap(
                t.to_string(),
                egui::TextStyle::Button.resolve(ui.style()),
                TEXT,
            )
        });
        let text_w = galley
            .as_ref()
            .map_or(0.0, |g| g.size().x + pad * 0.6 + 4.0);
        let size = Vec2::new(self.size + text_w, self.size);
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        if ui.is_rect_visible(rect) {
            let vis = ui.style().interact(&resp);
            let enabled = ui.is_enabled();
            let mut fill = vis.weak_bg_fill;
            let mut fg = if enabled { TEXT } else { TEXT_WEAK };
            if self.accent && enabled {
                fill = if resp.hovered() {
                    ACCENT
                } else {
                    ACCENT.gamma_multiply(0.85)
                };
                fg = Color32::BLACK;
            }
            let mut stroke = vis.bg_stroke;
            if self.danger && enabled {
                fg = DANGER;
                stroke = Stroke::new(
                    1.0,
                    DANGER.gamma_multiply(if resp.hovered() { 1.0 } else { 0.6 }),
                );
                fill = if resp.hovered() {
                    DANGER.gamma_multiply(0.15)
                } else {
                    Color32::TRANSPARENT
                };
            }
            ui.painter().rect(
                rect,
                CornerRadius::same(5),
                fill,
                stroke,
                StrokeKind::Inside,
            );
            let icon_rect = Rect::from_min_size(rect.min + Vec2::splat(pad), Vec2::splat(icon_px));
            paint_icon(ui.painter(), icon_rect, self.icon, fg);
            if let Some(g) = galley {
                let pos = Pos2::new(
                    icon_rect.max.x + pad * 0.6,
                    rect.center().y - g.size().y / 2.0,
                );
                ui.painter().galley_with_override_text_color(pos, g, fg);
            }
        }
        resp
    }
}

// ---------------------------------------------------------------------------
// Title bar
// ---------------------------------------------------------------------------

/// Custom window title bar: logo + name on the left, window controls on the right.
/// Paints the title bar and returns the x where the window buttons start, so the app can
/// put its own buttons to their left.
pub fn title_bar(ui: &mut Ui) -> f32 {
    let ctx = ui.ctx().clone();
    let rect = ui.max_rect();
    let painter = ui.painter().clone();

    // Drag / double-click anywhere on the bar that isn't a button.
    let bar = ui.interact(rect, Id::unique("title_bar"), Sense::click_and_drag());
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    if bar.double_clicked() {
        ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
    } else if bar.drag_started_by(egui::PointerButton::Primary) && !on_resize_edge(&ctx) {
        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
    }

    let logo = Rect::from_min_size(
        Pos2::new(rect.min.x + 12.0, rect.center().y - 9.0),
        Vec2::splat(18.0),
    );
    paint_logo(&painter, logo);
    painter.text(
        Pos2::new(logo.max.x + 9.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "Ascii2Video",
        egui::FontId::proportional(14.0),
        TEXT,
    );

    // Window controls, right to left.
    let w = 46.0;
    let mut x = rect.max.x;
    let buttons = [
        (Icon::Close, "close"),
        (
            if maximized {
                Icon::Restore
            } else {
                Icon::Maximize
            },
            "max",
        ),
        (Icon::Minimize, "min"),
    ];
    for (icon, id) in buttons {
        let r = Rect::from_min_max(Pos2::new(x - w, rect.min.y), Pos2::new(x, rect.max.y));
        x -= w;
        let resp = ui.interact(r, Id::unique(("title_btn", id)), Sense::click());
        if resp.hovered() {
            let fill = if icon == Icon::Close {
                Color32::from_rgb(196, 43, 28)
            } else {
                Color32::from_rgb(28, 28, 28)
            };
            painter.rect_filled(r, 0.0, fill);
        }
        let color = if resp.hovered() && icon == Icon::Close {
            Color32::WHITE
        } else {
            TEXT
        };
        paint_icon(
            &painter,
            Rect::from_center_size(r.center(), Vec2::splat(11.0)),
            icon,
            color,
        );
        if resp.clicked() {
            match icon {
                Icon::Close => ctx.send_viewport_cmd(ViewportCommand::Close),
                Icon::Minimize => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                _ => ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized)),
            }
        }
    }
    x
}

/// A title-bar button with just an icon, like the window buttons.
pub fn title_icon_button(ui: &mut Ui, rect: Rect, icon: Icon, active: bool, id: &str) -> Response {
    let resp = ui.interact(rect, Id::unique(("title_icon", id)), Sense::click());
    if resp.hovered() || active {
        ui.painter()
            .rect_filled(rect, 0.0, Color32::from_rgb(28, 28, 28));
    }
    let color = if resp.hovered() || active {
        Color32::WHITE
    } else {
        TEXT
    };
    paint_icon(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
        icon,
        color,
    );
    resp
}

/// The "Update" pill in the title bar: bright green so it stands out, with the download
/// progress filling it while the new version comes in. `progress` = None before the click.
pub fn update_pill(ui: &mut Ui, right: f32, label: &str, progress: Option<f32>) -> (Response, f32) {
    let font = egui::FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::BLACK);
    let bar = ui.max_rect();
    let size = Vec2::new(galley.size().x + 44.0, 24.0);
    let rect = Rect::from_min_size(
        Pos2::new(right - 10.0 - size.x, bar.center().y - size.y / 2.0),
        size,
    );
    let resp = ui.interact(rect, Id::unique("update_pill"), Sense::click());
    let painter = ui.painter();
    let radius = CornerRadius::same(12);
    let bright = Color32::from_rgb(120, 255, 180);
    // Soft glow around it.
    for (grow, a) in [(5.0, 18), (3.0, 34), (1.5, 60)] {
        painter.rect_filled(
            rect.expand(grow),
            CornerRadius::same(12 + grow as u8),
            Color32::from_rgba_unmultiplied(70, 225, 150, a),
        );
    }
    match progress {
        None => {
            painter.rect_filled(rect, radius, if resp.hovered() { bright } else { ACCENT });
        }
        Some(f) => {
            painter.rect_filled(rect, radius, Color32::from_rgb(20, 60, 42));
            let mut done = rect;
            done.set_width((rect.width() * f.clamp(0.0, 1.0)).max(24.0));
            painter.rect_filled(done, radius, ACCENT);
        }
    }
    let text_color = Color32::from_rgb(4, 24, 14);
    paint_icon(
        painter,
        Rect::from_center_size(
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Vec2::splat(12.0),
        ),
        Icon::Update,
        text_color,
    );
    painter.galley(
        Pos2::new(rect.left() + 28.0, rect.center().y - galley.size().y / 2.0),
        galley,
        text_color,
    );
    if progress.is_none() && resp.hovered() {
        resp.ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    (resp, rect.left() - 10.0)
}

/// Lets the borderless window be resized from its edges and corners.
pub fn resize_edges(ctx: &egui::Context) {
    use egui::{CursorIcon, ResizeDirection as D};
    if ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
        return;
    }
    let screen = ctx.content_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let m = 5.0;
    let (l, r) = (pos.x - screen.min.x < m, screen.max.x - pos.x < m);
    let (t, b) = (pos.y - screen.min.y < m, screen.max.y - pos.y < m);
    let dir = match (l, r, t, b) {
        (true, _, true, _) => Some((D::NorthWest, CursorIcon::ResizeNwSe)),
        (_, true, _, true) => Some((D::SouthEast, CursorIcon::ResizeNwSe)),
        (_, true, true, _) => Some((D::NorthEast, CursorIcon::ResizeNeSw)),
        (true, _, _, true) => Some((D::SouthWest, CursorIcon::ResizeNeSw)),
        (true, ..) => Some((D::West, CursorIcon::ResizeHorizontal)),
        (_, true, ..) => Some((D::East, CursorIcon::ResizeHorizontal)),
        (_, _, true, _) => Some((D::North, CursorIcon::ResizeVertical)),
        (.., true) => Some((D::South, CursorIcon::ResizeVertical)),
        _ => None,
    };
    if let Some((dir, cursor)) = dir {
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
        }
    }
}

/// True if the pointer is on a resize edge (so other widgets shouldn't react to it).
pub fn on_resize_edge(ctx: &egui::Context) -> bool {
    let screen = ctx.content_rect();
    ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| {
        !ctx.input(|i| i.viewport().maximized.unwrap_or(false))
            && (p.x - screen.min.x < 5.0
                || screen.max.x - p.x < 5.0
                || p.y - screen.min.y < 5.0
                || screen.max.y - p.y < 5.0)
    })
}

// ---------------------------------------------------------------------------
// Colour picker
// ---------------------------------------------------------------------------

pub fn to_hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    let h: String = if h.len() == 3 {
        h.chars().flat_map(|c| [c, c]).collect()
    } else {
        h.to_string()
    };
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let v = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([v(0)?, v(2)?, v(4)?])
}

#[derive(Clone)]
struct PickerState {
    hsv: [f32; 3],
    /// The colour `hsv` was last synced to; if the colour changes elsewhere we resync.
    synced: [u8; 3],
    hex: String,
}

/// A small swatch that opens a compact HSV picker with a hex field. Returns true if changed.
pub fn color_button(ui: &mut Ui, color: &mut [u8; 3]) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(34.0, 18.0), Sense::click());
    ui.painter().rect(
        rect,
        CornerRadius::same(3),
        Color32::from_rgb(color[0], color[1], color[2]),
        Stroke::new(
            1.0,
            if resp.hovered() {
                ACCENT
            } else {
                Color32::from_rgb(70, 70, 70)
            },
        ),
        StrokeKind::Inside,
    );
    let before = *color;
    egui::Popup::from_toggle_button_response(&resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| picker(ui, resp.id, color));
    *color != before
}

fn picker(ui: &mut Ui, id: Id, color: &mut [u8; 3]) {
    let state_id = id.with("picker");
    let mut st = ui
        .data(|d| d.get_temp::<PickerState>(state_id))
        .unwrap_or_else(|| {
            let h = Hsva::from_srgb(*color);
            PickerState {
                hsv: [h.h, h.s, h.v],
                synced: *color,
                hex: to_hex(*color),
            }
        });
    if st.synced != *color {
        let h = Hsva::from_srgb(*color);
        st.hsv = [h.h, if h.v > 0.0 { h.s } else { st.hsv[1] }, h.v];
        st.synced = *color;
        st.hex = to_hex(*color);
    }

    let width = 200.0;
    // Hex field.
    ui.horizontal(|ui| {
        ui.label("Hex");
        let r = ui.add(
            egui::TextEdit::singleline(&mut st.hex)
                .desired_width(width - 40.0)
                .char_limit(7)
                .font(egui::TextStyle::Monospace),
        );
        if r.changed()
            && let Some(c) = parse_hex(&st.hex)
        {
            *color = c;
            let h = Hsva::from_srgb(c);
            st.hsv = [h.h, h.s, h.v];
            st.synced = c;
        }
        if r.lost_focus() {
            st.hex = to_hex(*color);
        }
    });
    ui.add_space(4.0);

    // Saturation / value square.
    let (sv_rect, sv) = ui.allocate_exact_size(Vec2::new(width, 140.0), Sense::click_and_drag());
    let n = 24;
    let mut mesh = Mesh::default();
    for yi in 0..=n {
        for xi in 0..=n {
            let (s, v) = (xi as f32 / n as f32, 1.0 - yi as f32 / n as f32);
            let c = Hsva::new(st.hsv[0], s, v, 1.0).to_srgb();
            mesh.colored_vertex(
                sv_rect.lerp_inside(Vec2::new(xi as f32 / n as f32, yi as f32 / n as f32)),
                Color32::from_rgb(c[0], c[1], c[2]),
            );
        }
    }
    let row = n as u32 + 1;
    for yi in 0..n as u32 {
        for xi in 0..n as u32 {
            let i = yi * row + xi;
            mesh.add_triangle(i, i + 1, i + row);
            mesh.add_triangle(i + 1, i + row + 1, i + row);
        }
    }
    ui.painter().add(Shape::mesh(mesh));
    if let Some(p) = sv.interact_pointer_pos() {
        let t = ((p - sv_rect.min) / sv_rect.size()).clamp(Vec2::ZERO, Vec2::splat(1.0));
        st.hsv[1] = t.x;
        st.hsv[2] = 1.0 - t.y;
    }
    let marker = sv_rect.lerp_inside(Vec2::new(st.hsv[1], 1.0 - st.hsv[2]));
    ui.painter()
        .circle_stroke(marker, 5.0, Stroke::new(2.0, Color32::BLACK));
    ui.painter()
        .circle_stroke(marker, 5.0, Stroke::new(1.0, Color32::WHITE));

    ui.add_space(6.0);
    // Hue bar.
    let (hue_rect, hue) = ui.allocate_exact_size(Vec2::new(width, 12.0), Sense::click_and_drag());
    let mut mesh = Mesh::default();
    let steps = 36;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let c = Hsva::new(t, 1.0, 1.0, 1.0).to_srgb();
        let c = Color32::from_rgb(c[0], c[1], c[2]);
        let x = hue_rect.left() + t * hue_rect.width();
        mesh.colored_vertex(Pos2::new(x, hue_rect.top()), c);
        mesh.colored_vertex(Pos2::new(x, hue_rect.bottom()), c);
        if i > 0 {
            let k = (i * 2) as u32;
            mesh.add_triangle(k - 2, k - 1, k);
            mesh.add_triangle(k - 1, k + 1, k);
        }
    }
    ui.painter().add(Shape::mesh(mesh));
    if let Some(p) = hue.interact_pointer_pos() {
        st.hsv[0] = ((p.x - hue_rect.left()) / hue_rect.width()).clamp(0.0, 0.9999);
    }
    let hx = hue_rect.left() + st.hsv[0] * hue_rect.width();
    ui.painter().rect_stroke(
        Rect::from_center_size(Pos2::new(hx, hue_rect.center().y), Vec2::new(5.0, 16.0)),
        1.0,
        Stroke::new(1.5, Color32::WHITE),
        StrokeKind::Middle,
    );

    if sv.dragged() || sv.clicked() || hue.dragged() || hue.clicked() {
        let c = Hsva::new(st.hsv[0], st.hsv[1], st.hsv[2], 1.0).to_srgb();
        *color = c;
        st.synced = c;
        st.hex = to_hex(c);
    }
    ui.data_mut(|d| d.insert_temp(state_id, st));
}

// ---------------------------------------------------------------------------
// Drag & drop overlay
// ---------------------------------------------------------------------------

pub fn drop_overlay(ctx: &egui::Context) {
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let screen = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        Id::unique("drop"),
    ));
    painter.rect_filled(screen, 0.0, Color32::from_black_alpha(155));
    let r = screen.shrink(10.0);
    let path = vec![
        r.left_top(),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
        r.left_top(),
    ];
    painter.extend(Shape::dashed_line(
        &path,
        Stroke::new(2.0, ACCENT),
        12.0,
        8.0,
    ));
    painter.text(
        screen.center() - Vec2::new(0.0, 14.0),
        egui::Align2::CENTER_CENTER,
        "Drop to open",
        egui::FontId::proportional(32.0),
        Color32::WHITE,
    );
    painter.text(
        screen.center() + Vec2::new(0.0, 20.0),
        egui::Align2::CENTER_CENTER,
        "Video or image",
        egui::FontId::proportional(15.0),
        TEXT_WEAK,
    );
}

/// Dims `rect` and shows a progress message with a bar (used while pre-rendering).
pub fn progress_overlay(ui: &Ui, rect: Rect, text: &str, fraction: f32) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, Color32::from_black_alpha(140));
    painter.text(
        rect.center() - Vec2::new(0.0, 16.0),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(18.0),
        Color32::WHITE,
    );
    let bar = Rect::from_center_size(rect.center() + Vec2::new(0.0, 12.0), Vec2::new(280.0, 6.0));
    painter.rect_filled(bar, 3.0, Color32::from_rgb(40, 40, 40));
    let mut fill = bar;
    fill.set_width(bar.width() * fraction.clamp(0.0, 1.0));
    render_gradient(painter, fill, bar.width());
}

/// Render progress colours: red when it starts, through orange and yellow, green when done.
const PROGRESS_STOPS: [Color32; 4] = [
    Color32::from_rgb(235, 60, 60),
    Color32::from_rgb(245, 145, 45),
    Color32::from_rgb(240, 215, 60),
    Color32::from_rgb(70, 215, 110),
];

/// The colour of a render that is `fraction` (0..1) done.
pub fn progress_color(fraction: f32) -> Color32 {
    let f = fraction.clamp(0.0, 1.0) * (PROGRESS_STOPS.len() - 1) as f32;
    let i = (f.floor() as usize).min(PROGRESS_STOPS.len() - 2);
    lerp_color(PROGRESS_STOPS[i], PROGRESS_STOPS[i + 1], f - i as f32)
}

/// Fills `rect` (the done part of a bar `full_width` wide) in one colour that says how far
/// along the whole render is.
pub fn render_gradient(painter: &egui::Painter, rect: Rect, full_width: f32) {
    if rect.width() <= 0.0 {
        return;
    }
    let color = progress_color(rect.width() / full_width.max(1.0));
    painter.rect_filled(rect, rect.height() / 2.0, color);
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// True on the first frame a button is pressed and then repeatedly while it is held,
/// after a short delay, every `interval` seconds.
pub fn hold_repeat(ui: &Ui, resp: &Response, interval: f64) -> bool {
    let id = resp.id.with("hold");
    if !resp.is_pointer_button_down_on() {
        let was_held = ui.data_mut(|d| d.remove_temp::<f64>(id)).is_some();
        // Activation without a pointer press (keyboard, accessibility) still counts once.
        return resp.clicked() && !was_held;
    }
    let now = ui.input(|i| i.time);
    let next = ui.data(|d| d.get_temp::<f64>(id));
    let fire = match next {
        None => {
            ui.data_mut(|d| d.insert_temp(id, now + 0.35));
            true
        }
        Some(t) if now >= t => {
            ui.data_mut(|d| d.insert_temp(id, t.max(now - interval) + interval));
            true
        }
        Some(_) => false,
    };
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs_f64(interval.min(0.05)));
    fire
}

pub struct TimelineResponse {
    /// Time the user dragged or clicked to.
    pub seek: Option<f64>,
    pub dragging: bool,
    pub released: bool,
}

/// A tall seek bar: played part in the accent colour, pre-rendered part lighter grey
/// (red to green by progress while the render is still running), export range marked underneath,
/// and a hover tooltip with the time.
pub fn timeline(
    ui: &mut Ui,
    time: f64,
    duration: f64,
    rendered: f32,
    rendering: bool,
    range: (f64, f64),
    fmt: impl Fn(f64) -> String,
) -> TimelineResponse {
    let height = 26.0;
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height),
        Sense::click_and_drag(),
    );
    let d = duration.max(1e-6);
    let x_of = |t: f64| rect.left() + (t / d).clamp(0.0, 1.0) as f32 * rect.width();
    let t_of = |x: f32| ((x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64 * d;

    let hovered = resp.hovered() || resp.dragged();
    let track_h = if hovered { 10.0 } else { 8.0 };
    let track = Rect::from_center_size(rect.center(), Vec2::new(rect.width(), track_h));
    let painter = ui.painter();
    painter.rect_filled(track, 4.0, Color32::from_gray(38));
    if rendered > 0.0 {
        let mut r = track;
        r.set_right(track.left() + track.width() * rendered.clamp(0.0, 1.0));
        if rendering {
            render_gradient(painter, r, track.width());
        } else {
            painter.rect_filled(r, 4.0, Color32::from_gray(70));
        }
    }
    let mut played = track;
    played.set_right(x_of(time));
    painter.rect_filled(played, 4.0, ACCENT);
    // Export range.
    if range.0 > 0.0 || range.1 < duration - 1e-3 {
        let y = track.bottom() + 4.0;
        painter.line_segment(
            [Pos2::new(x_of(range.0), y), Pos2::new(x_of(range.1), y)],
            Stroke::new(2.0, ACCENT.gamma_multiply(0.5)),
        );
    }
    let handle = Pos2::new(x_of(time), rect.center().y);
    painter.circle_filled(handle, if hovered { 9.0 } else { 7.5 }, Color32::WHITE);
    painter.circle_filled(handle, 3.0, ACCENT);

    if let Some(pos) = resp.hover_pos() {
        let t = t_of(pos.x);
        painter.line_segment(
            [
                Pos2::new(pos.x, track.top() - 3.0),
                Pos2::new(pos.x, track.bottom() + 3.0),
            ],
            Stroke::new(1.0, Color32::from_white_alpha(120)),
        );
        egui::Tooltip::always_open(
            ui.ctx().clone(),
            ui.layer_id(),
            resp.id.with("tip"),
            egui::PopupAnchor::Position(Pos2::new(pos.x, rect.top() - 28.0)),
        )
        .gap(0.0)
        .show(|ui| ui.label(fmt(t)));
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let seek = if resp.dragged() || resp.clicked() || resp.drag_started() {
        resp.interact_pointer_pos().map(|p| t_of(p.x))
    } else {
        None
    };
    TimelineResponse {
        seek,
        dragging: resp.dragged(),
        released: resp.drag_stopped(),
    }
}

/// The empty-state box: dashed outline, clickable to open a file.
pub fn drop_zone(ui: &mut Ui) -> Response {
    let area = ui.available_rect_before_wrap();
    let rect = Rect::from_center_size(
        area.center(),
        Vec2::new(
            area.width().min(560.0) - 40.0,
            area.height().min(320.0) - 40.0,
        ),
    );
    let resp = ui.interact(rect, ui.scope_id().with("drop_zone"), Sense::click());
    let hovered = resp.hovered();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, 12.0, ACCENT.gamma_multiply(0.06));
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let col = if hovered {
        ACCENT
    } else {
        Color32::from_gray(80)
    };
    let path = vec![
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    painter.extend(Shape::dashed_line(&path, Stroke::new(1.5, col), 10.0, 7.0));
    let c = rect.center();
    paint_icon(
        painter,
        Rect::from_center_size(c - Vec2::new(0.0, 46.0), Vec2::splat(40.0)),
        Icon::Open,
        if hovered { ACCENT } else { TEXT_WEAK },
    );
    painter.text(
        c + Vec2::new(0.0, 4.0),
        egui::Align2::CENTER_CENTER,
        "Drop a video or image here",
        egui::FontId::proportional(22.0),
        TEXT,
    );
    painter.text(
        c + Vec2::new(0.0, 34.0),
        egui::Align2::CENTER_CENTER,
        "or click to browse",
        egui::FontId::proportional(14.0),
        if hovered { ACCENT } else { TEXT_WEAK },
    );
    ui.advance_cursor_after_rect(area);
    resp
}

#[derive(PartialEq, Eq)]
pub enum StaleAction {
    None,
    Rerender,
    Revert,
}

/// Greys out `rect` and shows the "settings changed" card with Re-render / Revert.
pub fn stale_card(ui: &mut Ui, rect: Rect, note: Option<&str>) -> StaleAction {
    ui.painter()
        .rect_filled(rect, 0.0, Color32::from_black_alpha(185));
    let card = Rect::from_center_size(
        rect.center(),
        Vec2::new(320.0, if note.is_some() { 200.0 } else { 176.0 }),
    );
    let mut action = StaleAction::None;
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(card)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    egui::Frame::new()
        .fill(Color32::from_gray(14))
        .stroke(Stroke::new(1.0, Color32::from_gray(50)))
        .corner_radius(10.0)
        .inner_margin(20.0)
        .show(&mut child, |ui| {
            ui.set_width(card.width() - 40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("You changed some settings")
                        .size(17.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(2.0);
                ui.label(RichText::new("The video below still shows the old render.").weak());
                if let Some(n) = note {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(n)
                            .small()
                            .color(Color32::from_rgb(230, 190, 90)),
                    );
                }
                ui.add_space(14.0);
                if ui
                    .add(
                        IconButton::new(Icon::Reset)
                            .text("Re-render")
                            .accent()
                            .size(36.0),
                    )
                    .clicked()
                {
                    action = StaleAction::Rerender;
                }
                ui.add_space(8.0);
                let revert = ui.add(
                    egui::Label::new(
                        RichText::new("Revert settings")
                            .color(TEXT_WEAK)
                            .underline(),
                    )
                    .sense(Sense::click()),
                );
                if revert.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if revert.clicked() {
                    action = StaleAction::Revert;
                }
            });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("#ff8800"), Some([255, 136, 0]));
        assert_eq!(parse_hex("FF8800"), Some([255, 136, 0]));
        assert_eq!(parse_hex("  #f80 "), Some([255, 136, 0]));
        assert_eq!(parse_hex("#ff880"), None);
        assert_eq!(parse_hex("#gg8800"), None);
        assert_eq!(to_hex([255, 136, 0]), "#FF8800");
    }
}
