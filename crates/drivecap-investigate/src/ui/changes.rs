//! Draws the Changes view (spec §5.3, view 1) from [`crate::changes`].

use drivecap_snap::compare::CompareTo;
use egui::{Align, Layout, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::changes::{COMPARE_CHOICES, SegKind, Segment, compare_name, headline};
use crate::data::{Comparison, ViewData};
use crate::format;
use crate::sys::local_offset;
use crate::theme::Theme;
use crate::ui::widgets::{boxed_text, chip, item_actions, path_label, sparkline};

/// `now` in Unix seconds; `to` is the selector, changed in place.
pub fn show(ui: &mut Ui, theme: &Theme, v: &ViewData, to: &mut CompareTo, now: i64) {
    let Some(cmp) = v.comparison(*to).or_else(|| v.comparisons.first()) else {
        ui.add_space(24.0);
        ui.label(
            RichText::new(format!(
                "Only one snapshot of {} so far \u{2014} changes appear once there is an older one to compare with. Map and Files work now.",
                format::mount_name(&v.snap.mount)
            ))
            .color(theme.secondary),
        );
        return;
    };
    *to = cmp.to;
    header(ui, theme, v, cmp, to, now);
    ui.add_space(6.0);
    bar(ui, theme, &cmp.segments);
    ui.label(
        RichText::new(format!(
            "grew \u{2190} | \u{2192} shrank   (net {} free; unattributed includes the {} since the snapshot)",
            format::signed(cmp.changes.free_delta),
            format::ago(v.meta.taken_unix, now).trim_end_matches(" ago"),
        ))
        .size(11.5)
        .color(theme.muted),
    );
    ui.add_space(8.0);
    table(ui, theme, v, cmp);
}

fn header(
    ui: &mut Ui,
    theme: &Theme,
    v: &ViewData,
    cmp: &Comparison,
    to: &mut CompareTo,
    now: i64,
) {
    let base = cmp.changes.baseline_taken_unix;
    let when = format::when(base, local_offset(base), now, local_offset(now));
    let h = headline(
        &v.snap.mount,
        &cmp.changes,
        cmp.to,
        &when,
        v.live_free,
        v.snap.volume_free,
    );
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(h.big).size(20.0).strong());
        ui.label(RichText::new(h.detail).color(theme.secondary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for choice in COMPARE_CHOICES.iter().rev() {
                let available = v.comparison(*choice).is_some();
                let text = RichText::new(compare_name(*choice));
                let r = ui.add_enabled(available, egui::SelectableLabel::new(*to == *choice, text));
                if r.clicked() {
                    *to = *choice;
                }
            }
            ui.label(RichText::new("since:").color(theme.muted));
        });
    });
}

/// The breakdown bar: widths proportional to |bytes|.
fn bar(ui: &mut Ui, theme: &Theme, segs: &[Segment]) {
    let total: f64 = segs.iter().map(|s| s.bytes.unsigned_abs() as f64).sum();
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::hover());
    if total <= 0.0 {
        ui.painter().rect_filled(rect, 4.0, theme.raised);
        return;
    }
    let mut x = rect.left();
    let mut grow_i = 0;
    for s in segs {
        let sw = (s.bytes.unsigned_abs() as f64 / total * f64::from(w)) as f32;
        let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), Vec2::new(sw, rect.height()));
        let fill = match s.kind {
            SegKind::Grow => {
                let c = theme.grow_ramp[grow_i.min(theme.grow_ramp.len() - 1)];
                grow_i += 1;
                c
            }
            SegKind::Shrink => theme.shrink_fill,
            SegKind::Unattributed => theme.grey,
        };
        ui.painter()
            .rect_filled(r.shrink2(Vec2::new(0.5, 0.0)), 2.0, fill);
        let text = format!("{} {}", s.label, format::signed(s.bytes));
        if sw > 40.0 {
            boxed_text(ui, r.shrink(3.0), &text, theme.on_colour, 11.0);
        }
        ui.interact(r, ui.id().with(("seg", &s.label)), Sense::hover())
            .on_hover_text(text);
        x += sw;
    }
}

fn table(ui: &mut Ui, theme: &Theme, v: &ViewData, cmp: &Comparison) {
    let row_h = 22.0;
    let path_w = (ui.available_width() - 480.0).max(220.0);
    TableBuilder::new(ui)
        .striped(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(path_w))
        .column(Column::exact(80.0))
        .column(Column::exact(80.0))
        .column(Column::exact(96.0))
        .column(Column::remainder().at_least(160.0))
        .header(18.0, |mut h| {
            for t in ["folder", "size", "change", "30 days", ""] {
                h.col(|ui| {
                    ui.label(RichText::new(t).size(11.0).color(theme.muted));
                });
            }
        })
        .body(|body| {
            body.rows(row_h, cmp.rows.len(), |mut row| {
                let r = &cmp.rows[row.index()];
                let c = &r.change;
                row.col(|ui| {
                    path_label(ui, &c.path, path_w * 0.62);
                    if let Some(hint) = c.kind.hint() {
                        ui.label(RichText::new(hint).size(11.0).color(theme.muted))
                            .on_hover_text(hint);
                    }
                });
                row.col(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(format::size(c.size));
                    });
                });
                row.col(|ui| {
                    let colour = if c.delta > 0 {
                        theme.grow
                    } else {
                        theme.shrink
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format::signed(c.delta)).color(colour));
                    });
                });
                row.col(|ui| {
                    let colour = if c.delta > 0 {
                        theme.grow
                    } else {
                        theme.shrink
                    };
                    let pts = v.series.get(&c.key).map_or(&[][..], Vec::as_slice);
                    sparkline(ui, pts, 80.0, 18.0, colour);
                });
                row.col(|ui| {
                    if let Some(ch) = &r.chip {
                        chip(ui, theme, ch);
                    }
                });
                item_actions(&row.response(), &c.path);
            });
        });
}
