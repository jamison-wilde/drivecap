//! Draws the Map view (spec §5.3, view 2) from [`crate::map`]: the
//! treemap with its breadcrumb, then the expandable size tree.

use std::collections::HashSet;

use egui::{Align, Color32, FontId, Layout, Pos2, RichText, Sense, Stroke, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::data::ViewData;
use crate::format;
use crate::map::{BoxKind, MapBox, Zoom, level, tree_rows, unchanged_30_days, volume_used};
use crate::tags::{self, Chip};
use crate::theme::Theme;
use crate::treemap::{Rect, squarify};
use crate::ui::widgets::{chip, disclosure, item_actions};
use drivecap_snap::classify::Safety;

/// How long a single click on a box waits to see whether it becomes a
/// double-click (which opens Explorer instead of zooming).
const CLICK_WAIT_SECS: f64 = 0.3;

/// The Map view's state for one loaded snapshot.
#[derive(Debug, Default)]
pub struct MapState {
    zoom: Zoom,
    expanded: HashSet<u32>,
    /// A box clicked once: `(id, time)`, zoomed into unless a
    /// double-click follows.
    pending: Option<(u32, f64)>,
}

impl MapState {
    /// Fresh state: the root, expanded in the size tree.
    pub fn new() -> Self {
        MapState {
            expanded: HashSet::from([0]),
            ..Default::default()
        }
    }
}

/// The volume's used bytes when the snapshot was taken (as Windows
/// reports it: total − free).
fn snapshot_used(v: &ViewData) -> u64 {
    volume_used(v.snap.volume_total, v.snap.volume_free)
}

/// Draw the view.
pub fn show(ui: &mut Ui, theme: &Theme, v: &ViewData, st: &mut MapState) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!(
                "{} {} used",
                format::mount_name(&v.snap.mount),
                format::size(snapshot_used(v))
            ))
            .size(20.0)
            .strong(),
        );
        ui.label(
            RichText::new("click a box to zoom \u{b7} double-click to open in Explorer")
                .color(theme.secondary),
        );
    });
    crumbs(ui, theme, v, st);
    let h = (ui.available_height() * 0.5).max(200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
    treemap(ui, theme, v, st, rect);
    ui.add_space(8.0);
    size_tree(ui, theme, v, st);
}

fn crumbs(ui: &mut Ui, theme: &Theme, v: &ViewData, st: &mut MapState) {
    ui.horizontal(|ui| {
        let names = st.zoom.crumbs(&v.snap.tree);
        let last = names.len().saturating_sub(1);
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new("\u{203a}").color(theme.muted));
            }
            let text = format::mount_name(name).to_string();
            if i == last {
                ui.label(RichText::new(text).strong());
            } else if ui.link(text).clicked() {
                st.zoom.back_to(i);
            }
        }
    });
}

/// The path a box opens: its folder, or the shown folder for the
/// remainder; `None` outside the tree.
fn box_path<'a>(v: &'a ViewData, current: u32, b: &MapBox) -> Option<&'a str> {
    match b.kind {
        BoxKind::Folder { .. } => v.paths.get(b.id as usize),
        BoxKind::Remainder => v.paths.get(current as usize),
        BoxKind::Outside => None,
    }
    .map(String::as_str)
}

fn lighten(c: Color32, t: f32) -> Color32 {
    let mix = |x: u8| (f32::from(x) + (255.0 - f32::from(x)) * t) as u8;
    Color32::from_rgb(mix(c.r()), mix(c.g()), mix(c.b()))
}

fn treemap(ui: &mut Ui, theme: &Theme, v: &ViewData, st: &mut MapState, area: egui::Rect) {
    let current = st.zoom.current();
    let boxes = level(&v.snap.tree, &v.kids, current, snapshot_used(v));
    let items: Vec<(u32, u64)> = boxes.iter().map(|b| (b.id, b.size)).collect();
    let laid = squarify(
        &items,
        Rect::new(area.left(), area.top(), area.width(), area.height()),
    );
    let now = ui.input(|i| i.time);
    let mut zoom_to: Option<u32> = None;
    for (rank, (id, r)) in laid.iter().enumerate() {
        let Some(b) = boxes.iter().find(|b| b.id == *id) else {
            continue;
        };
        let rect = egui::Rect::from_min_size(Pos2::new(r.x, r.y), Vec2::new(r.w, r.h)).shrink(1.0);
        let fill = match b.kind {
            BoxKind::Folder { .. } => {
                let hue = theme.hues[rank % theme.hues.len()];
                lighten(hue, (rank / theme.hues.len()) as f32 * 0.25)
            }
            BoxKind::Remainder => lighten(theme.grey, 0.35),
            BoxKind::Outside => theme.grey,
        };
        let resp = ui.interact(rect, ui.id().with(("box", current, *id)), Sense::click());
        let fill = if resp.hovered() {
            lighten(fill, 0.2)
        } else {
            fill
        };
        ui.painter().rect_filled(rect, 3.0, fill);
        label_box(ui, theme, v, b, rect);
        let tip = format!("{} \u{b7} {}", b.label, format::size(b.size));
        let resp = resp.on_hover_text(tip);
        let zoomable = matches!(b.kind, BoxKind::Folder { zoomable: true });
        if let Some(path) = box_path(v, current, b) {
            item_actions(&resp, path);
            if resp.double_clicked() {
                st.pending = None;
            } else if resp.clicked() && zoomable {
                st.pending = Some((*id, now));
            }
        }
    }
    if let Some((id, at)) = st.pending
        && now - at >= CLICK_WAIT_SECS
    {
        st.pending = None;
        zoom_to = Some(id);
    }
    if let Some(id) = zoom_to {
        st.zoom.zoom_into(&v.kids, id);
    }
    if st.pending.is_some() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
}

/// `name size` and, when there is room, the largest children.
fn label_box(ui: &Ui, theme: &Theme, v: &ViewData, b: &MapBox, rect: egui::Rect) {
    if rect.width() < 28.0 || rect.height() < 16.0 {
        return;
    }
    let p = ui.painter().with_clip_rect(rect.shrink(3.0));
    let max_w = rect.width() - 10.0;
    let fits = |font: &FontId| {
        let font = font.clone();
        move |s: &str| {
            let g = ui
                .painter()
                .layout_no_wrap(s.to_string(), font.clone(), theme.on_colour);
            g.size().x <= max_w
        }
    };
    let name = format::mount_name(&b.label);
    let title_font = FontId::proportional(12.5);
    let title = [format!("{name} {}", format::size(b.size)), name.to_string()];
    if let Some(t) = format::fit_label(&title, fits(&title_font)) {
        p.text(
            rect.left_top() + Vec2::new(5.0, 3.0),
            egui::Align2::LEFT_TOP,
            t,
            title_font,
            theme.on_colour,
        );
    }
    if !matches!(b.kind, BoxKind::Folder { .. }) || rect.height() < 36.0 {
        return;
    }
    let kids = v.kids.get(b.id as usize).map_or(&[][..], Vec::as_slice);
    let preview: Vec<String> = kids
        .iter()
        .take(4)
        .filter_map(|&k| v.snap.tree.dirs.get(k as usize))
        .map(|d| format!("{} {}", d.name, format::size(d.allocated)))
        .collect();
    // Fewer children first, then an elided single one.
    let options: Vec<String> = (1..=preview.len())
        .rev()
        .map(|n| preview[..n].join(" \u{b7} "))
        .collect();
    let font = FontId::proportional(11.0);
    if let Some(t) = format::fit_label(&options, fits(&font)) {
        p.text(
            rect.left_top() + Vec2::new(5.0, 20.0),
            egui::Align2::LEFT_TOP,
            t,
            font,
            theme.on_colour.gamma_multiply(0.8),
        );
    }
}

fn size_tree(ui: &mut Ui, theme: &Theme, v: &ViewData, st: &mut MapState) {
    let rows = tree_rows(&v.kids, &st.expanded);
    let total = v.snap.volume_total.max(1);
    let unchanged = Chip {
        text: "unchanged 30 days".into(),
        safety: Safety::CheckFirst,
    };
    let mut toggle: Option<u32> = None;
    TableBuilder::new(ui)
        .striped(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::remainder().at_least(240.0).clip(true))
        .column(Column::exact(80.0))
        .column(Column::exact(420.0))
        .header(18.0, |mut h| {
            for t in ["folder", "size", "% of drive"] {
                h.col(|ui| {
                    ui.label(RichText::new(t).size(11.0).color(theme.muted));
                });
            }
        })
        .body(|body| {
            body.rows(22.0, rows.len(), |mut row| {
                let r = rows[row.index()];
                let d = &v.snap.tree.dirs[r.id as usize];
                let path = v.paths.get(r.id as usize).map_or("", String::as_str);
                row.col(|ui| {
                    ui.add_space(r.depth as f32 * 16.0);
                    if r.expandable {
                        let open = st.expanded.contains(&r.id);
                        if disclosure(ui, open, theme.secondary).clicked() {
                            toggle = Some(r.id);
                        }
                    } else {
                        ui.add_space(14.0);
                    }
                    let name = if r.depth == 0 { path } else { d.name.as_str() };
                    ui.add(egui::Label::new(name).selectable(false).truncate())
                        .on_hover_text(path);
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(format::size(d.allocated));
                    });
                });
                row.col(|ui| {
                    let pct = d.allocated as f64 / total as f64;
                    let (bar, _) = ui.allocate_exact_size(Vec2::new(90.0, 8.0), Sense::hover());
                    ui.painter().rect_filled(bar, 3.0, theme.raised);
                    let mut fill = bar;
                    fill.set_width(bar.width() * pct.clamp(0.0, 1.0) as f32);
                    ui.painter().rect_filled(fill, 3.0, theme.accent);
                    ui.painter().rect_stroke(
                        bar,
                        3.0,
                        Stroke::new(0.5, theme.muted),
                        egui::StrokeKind::Inside,
                    );
                    ui.label(format!("{:.0}%", pct * 100.0));
                    let key = v.keys.get(r.id as usize);
                    let series = key.and_then(|k| v.series.get(k));
                    if series.is_some_and(|s| unchanged_30_days(s)) {
                        chip(ui, theme, &unchanged);
                    }
                    if let Some(c) = tags::chip(v.tags.dir(r.id)) {
                        chip(ui, theme, &c);
                    }
                });
                item_actions(&row.response(), path);
            });
        });
    if let Some(id) = toggle
        && !st.expanded.remove(&id)
    {
        st.expanded.insert(id);
    }
}
