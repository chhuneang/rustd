use eframe::egui::{self, Color32, CornerRadius, Margin, Pos2, Rect, RichText, Stroke};

/// Deep dark slate mini-Excel workbench color palette (`AGENT_V2.MD`).
pub const BG_APP: Color32 = Color32::from_rgb(0x0D, 0x0F, 0x13);
pub const BG_SURFACE: Color32 = Color32::from_rgb(0x15, 0x18, 0x1F);
pub const BG_ELEVATED: Color32 = Color32::from_rgb(0x1E, 0x23, 0x2D);
pub const BG_ROW_STRIPE: Color32 = Color32::from_rgb(0x12, 0x15, 0x1C);
pub const BG_ROW_HOVER: Color32 = Color32::from_rgb(0x1A, 0x20, 0x2C);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x30, 0x3C);

pub const ACCENT: Color32 = Color32::from_rgb(0x4F, 0x7C, 0xFF);

pub const SUCCESS: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
pub const WARNING: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
pub const DANGER: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE6, 0xEA, 0xF2);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8B, 0x95, 0xA7);

/// Soft translucent wash for selected cells (reduced boldness per UX feedback).
pub fn accent_cell_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(0x4F, 0x7C, 0xFF, 26)
}

/// Slightly stronger soft wash for the active anchor cell.
pub fn accent_anchor_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(0x4F, 0x7C, 0xFF, 42)
}

/// Crisp soft-blue color for smooth dotted selection borders.
pub fn accent_dot_border() -> Color32 {
    Color32::from_rgba_unmultiplied(0x7A, 0xA2, 0xFF, 215)
}

/// Applies the deep dark slate theme globally to the `egui` context.
pub fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    let mut visuals = egui::Visuals::dark();

    visuals.window_fill = BG_APP;
    visuals.panel_fill = BG_APP;
    visuals.faint_bg_color = BG_ROW_STRIPE;
    visuals.extreme_bg_color = BG_SURFACE;
    visuals.code_bg_color = BG_ELEVATED;

    visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.window_corner_radius = CornerRadius::same(6);

    visuals.selection.bg_fill = accent_cell_bg();
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);

    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x27, 0x2E, 0x3C);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x27, 0x2E, 0x3C);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);

    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.weak_bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);

    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);

    let mut scroll = egui::style::ScrollStyle::solid();
    scroll.bar_width = 10.0_f32;
    scroll.bar_inner_margin = 4.0_f32;
    scroll.bar_outer_margin = 2.0_f32;
    scroll.handle_min_length = 24.0_f32;
    style.spacing.scroll = scroll;

    ctx.set_style(style);
}

/// Standard elevated surface card with crisp `1px` border.
pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
}

/// Compact pill badge used for status indicators and dataset pills.
pub fn pill_badge(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, fg.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(fg).size(11.5).strong());
        });
}

/// Primary accent button styled with `#4F7CFF`.
pub fn primary_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(Color32::WHITE).strong()).fill(ACCENT)
}

/// Compact KPI card for the top strip in Grid View.
pub fn kpi_card(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    egui::Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(label).color(TEXT_MUTED).size(11.0));
                ui.add_space(1.0);
                ui.label(
                    RichText::new(value)
                        .color(value_color)
                        .monospace()
                        .size(15.0)
                        .strong(),
                );
            });
        });
}

/// Actions emitted by a removable, click-to-copy manual total KPI card.
#[derive(Debug, Clone, Copy, Default)]
pub struct KpiCardAction {
    pub value_clicked: bool,
    pub remove_clicked: bool,
}

/// Removable, click-to-copy KPI card for manual column SUM and Net (A - B) cards.
pub fn removable_kpi_card(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    value_color: Color32,
    warning_tooltip: Option<&str>,
    value_tooltip: &str,
) -> KpiCardAction {
    let mut act = KpiCardAction::default();
    egui::Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(RichText::new(label).color(TEXT_MUTED).size(11.0));
                    if let Some(wt) = warning_tooltip {
                        ui.label(RichText::new("⚠").color(WARNING).size(11.0))
                            .on_hover_text(wt);
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("×").color(TEXT_MUTED).size(11.5))
                                .frame(false),
                        )
                        .on_hover_text("Remove total")
                        .clicked()
                    {
                        act.remove_clicked = true;
                    }
                });
                ui.add_space(1.0);
                let val_resp = ui.add(
                    egui::Button::new(
                        RichText::new(value)
                            .color(value_color)
                            .monospace()
                            .size(14.5)
                            .strong(),
                    )
                    .frame(false),
                );
                if val_resp.on_hover_text(value_tooltip).clicked() {
                    act.value_clicked = true;
                }
            });
        });
    act
}

/// Draws a crisp vector sort triangle (`▲` or `▼`) instead of a font glyph.
pub fn draw_sort_triangle(painter: &egui::Painter, center: Pos2, ascending: bool, color: Color32) {
    let hw = 3.5_f32;
    let hh = 2.5_f32;
    let pts = if ascending {
        vec![
            Pos2::new(center.x, center.y - hh),
            Pos2::new(center.x - hw, center.y + hh),
            Pos2::new(center.x + hw, center.y + hh),
        ]
    } else {
        vec![
            Pos2::new(center.x - hw, center.y - hh),
            Pos2::new(center.x + hw, center.y - hh),
            Pos2::new(center.x, center.y + hh),
        ]
    };
    painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Draws an Excel-style AutoFilter dropdown button (`[▾]`) inside `rect`.
pub fn draw_filter_chevron(painter: &egui::Painter, rect: Rect, active: bool, hovered: bool) {
    let bg = if active {
        ACCENT.gamma_multiply(0.28)
    } else if hovered {
        Color32::from_rgb(0x2B, 0x33, 0x44)
    } else {
        BG_SURFACE
    };
    let border_col = if active {
        ACCENT
    } else if hovered {
        TEXT_MUTED
    } else {
        BORDER
    };
    painter.rect_filled(rect, 3.0_f32, bg);
    painter.rect_stroke(
        rect,
        3.0_f32,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );

    let c = rect.center();
    let chev_col = if active { ACCENT } else { TEXT_MUTED };
    let pts = vec![
        Pos2::new(c.x - 3.5_f32, c.y - 1.5_f32),
        Pos2::new(c.x + 3.5_f32, c.y - 1.5_f32),
        Pos2::new(c.x, c.y + 2.5_f32),
    ];
    painter.add(egui::Shape::convex_polygon(pts, chev_col, Stroke::NONE));
}

/// Draws a smooth dotted/short-dashed rectangle border (`...`) around `rect`.
pub fn draw_dotted_rect(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    stroke_width: f32,
    phase: f32,
) {
    let stroke = Stroke::new(stroke_width, color);
    let dot_len = 2.5_f32;
    let gap_len = 3.0_f32;
    let period = dot_len + gap_len;
    let offset = phase.rem_euclid(period);

    draw_dotted_segment(
        painter,
        rect.left_top(),
        rect.right_top(),
        stroke,
        dot_len,
        gap_len,
        offset,
    );
    draw_dotted_segment(
        painter,
        rect.right_top(),
        rect.right_bottom(),
        stroke,
        dot_len,
        gap_len,
        offset,
    );
    draw_dotted_segment(
        painter,
        rect.right_bottom(),
        rect.left_bottom(),
        stroke,
        dot_len,
        gap_len,
        offset,
    );
    draw_dotted_segment(
        painter,
        rect.left_bottom(),
        rect.left_top(),
        stroke,
        dot_len,
        gap_len,
        offset,
    );
}

fn draw_dotted_segment(
    painter: &egui::Painter,
    start: Pos2,
    end: Pos2,
    stroke: Stroke,
    dot_len: f32,
    gap_len: f32,
    offset: f32,
) {
    let delta = end - start;
    let total = delta.length();
    if total <= 0.5_f32 {
        return;
    }
    let dir = delta / total;
    let period = dot_len + gap_len;
    let mut t = -offset;
    while t < total {
        let seg_start = t.max(0.0_f32);
        let seg_end = (t + dot_len).min(total);
        if seg_end > seg_start {
            painter.line_segment([start + dir * seg_start, start + dir * seg_end], stroke);
        }
        t += period;
    }
}

/// Renders a crisp PASS / WARNING / FAIL status pill badge.
pub fn validation_badge(ui: &mut egui::Ui, status: &str) {
    let (bg, fg) = match status {
        "PASS" | "COMPLETE" => (SUCCESS.gamma_multiply(0.18), SUCCESS),
        "WARNING" | "COMPLETE_WITH_WARNINGS" => (WARNING.gamma_multiply(0.20), WARNING),
        "FAIL" | "COMPLETE_WITH_ERRORS" => (DANGER.gamma_multiply(0.20), DANGER),
        _ => (BG_ELEVATED, TEXT_MUTED),
    };
    pill_badge(ui, status, bg, fg);
}

/// Animated indeterminate progress bar used when exact total worksheet row counts are unknown.
pub fn indeterminate_progress_bar(ui: &mut egui::Ui, height: f32, label: &str) {
    let desired = egui::vec2(ui.available_width().max(120.0), height);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 4.0, BG_ELEVATED);
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, BORDER),
        egui::StrokeKind::Inside,
    );

    let t = ui.input(|i| i.time) as f32;
    let inner_w = (rect.width() - 3.0).max(1.0);
    let bar_w = (inner_w * 0.28).clamp(24.0, inner_w);
    let travel = (inner_w - bar_w).max(0.0);
    let phase = (t * 0.65) % 2.0;
    let norm = if phase <= 1.0 { phase } else { 2.0 - phase };
    let x0 = rect.left() + 1.5 + norm * travel;
    let bar_rect = Rect::from_min_max(
        Pos2::new(x0, rect.top() + 1.5),
        Pos2::new((x0 + bar_w).min(rect.right() - 1.5), rect.bottom() - 1.5),
    );
    painter.rect_filled(bar_rect, 3.0, ACCENT);

    if !label.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(11.0),
            TEXT_PRIMARY,
        );
    }
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
}
