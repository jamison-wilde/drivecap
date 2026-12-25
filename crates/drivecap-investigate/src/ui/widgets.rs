//! Small shared egui pieces: safety chips, sparklines, the per-item
//! context menu (Open in Explorer · Copy path).

use egui::{Align2, Color32, FontId, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2};

use crate::changes::spark;
use crate::explorer::{copy_path, open_in_explorer};
use crate::tags::Chip;
use crate::theme::Theme;

/// A rounded safety chip.
pub fn chip(ui: &mut Ui, theme: &Theme, chip: &Chip) {
    let (bg, fg) = theme.chip(chip.safety);
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(chip.text.clone(), font, fg);
    let size = galley.size() + Vec2::new(12.0, 2.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, 8.0, bg);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, fg);
}

/// A sparkline of `points` in a `w`×`h` box.
pub fn sparkline(ui: &mut Ui, points: &[(i64, u64)], w: f32, h: f32, colour: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let pts: Vec<Pos2> = spark(points, w, h - 4.0)
        .into_iter()
        .map(|(x, y)| rect.min + Vec2::new(x, y + 2.0))
        .collect();
    if pts.len() >= 2 {
        ui.painter()
            .add(egui::Shape::line(pts, Stroke::new(1.5_f32, colour)));
    }
    resp
}

/// Text centred in `rect`, clipped to it.
pub fn boxed_text(ui: &Ui, rect: Rect, text: &str, colour: Color32, size: f32) {
    ui.painter().with_clip_rect(rect).text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(size),
        colour,
    );
}

/// Double-click opens `path` in Explorer; right-click offers Open in
/// Explorer and Copy path ([`context_actions`]). Nothing deletes.
pub fn item_actions(resp: &Response, path: &str) {
    if resp.double_clicked() {
        open_in_explorer(&resp.ctx, path);
    }
    context_actions(resp, path);
}

/// Right-click offers Open in Explorer and Copy path, for items whose
/// double-click does something else (treemap boxes drill in).
pub fn context_actions(resp: &Response, path: &str) {
    let ui_ctx = &resp.ctx;
    resp.context_menu(|ui| {
        if ui.button("Open in Explorer").clicked() {
            open_in_explorer(ui_ctx, path);
            ui.close_menu();
        }
        if ui.button("Copy path").clicked() {
            copy_path(ui.ctx(), path);
            ui.close_menu();
        }
    });
}

/// A label that shows `path` from the end (`…\wsl\ext4.vhdx`) to fit
/// `width`, with the full path on hover.
pub fn path_label(ui: &mut Ui, path: &str, width: f32) -> Response {
    let max = ((width / 6.6) as usize).max(8);
    let shown = crate::format::elide_start(path, max);
    let r = ui.add(egui::Label::new(shown).selectable(false));
    if shown_differs(path, max) {
        r.on_hover_text(path)
    } else {
        r
    }
}

fn shown_differs(path: &str, max: usize) -> bool {
    path.chars().count() > max
}

/// A painted disclosure triangle (▸ closed, ▾ open; drawn, as the
/// window's fonts lack the glyphs). Clicking it toggles.
pub fn disclosure(ui: &mut Ui, open: bool, colour: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::click());
    let c = rect.center();
    let s = 4.0;
    let pts = if open {
        vec![
            c + Vec2::new(-s, -s / 2.0),
            c + Vec2::new(s, -s / 2.0),
            c + Vec2::new(0.0, s),
        ]
    } else {
        vec![
            c + Vec2::new(-s / 2.0, -s),
            c + Vec2::new(s, 0.0),
            c + Vec2::new(-s / 2.0, s),
        ]
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(pts, colour, Stroke::NONE));
    resp
}
