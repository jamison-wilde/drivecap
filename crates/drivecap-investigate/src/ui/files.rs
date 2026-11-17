//! Draws the Files view (spec §5.3, view 3) from [`crate::files`].

use egui::{Align, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};

use crate::data::ViewData;
use crate::files::{Group, GroupBy, group};
use crate::format;
use crate::theme::Theme;
use crate::ui::widgets::{chip, item_actions, path_label};

/// A table line: a group header or a file.
enum Line {
    Header(usize),
    File(usize),
}

/// Draw the view; `by` is the group-by toggle, changed in place.
pub fn show(ui: &mut Ui, theme: &Theme, v: &ViewData, by: &mut GroupBy, now: i64) {
    toolbar(ui, theme, &v.snap.mount, by);
    ui.add_space(6.0);
    let groups = group(&v.files, *by);
    table(ui, theme, v, &groups, *by != GroupBy::None, now);
}

/// Title, the group-by toggle (changed in place) and the actions hint.
fn toolbar(ui: &mut Ui, theme: &Theme, mount: &str, by: &mut GroupBy) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("Largest files on {}", format::mount_name(mount)))
                .size(20.0)
                .strong(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for (g, name) in [
                (GroupBy::Category, "by category"),
                (GroupBy::Type, "by type"),
                (GroupBy::None, "none"),
            ] {
                ui.selectable_value(by, g, name);
            }
            ui.label(RichText::new("group:").color(theme.muted));
        });
    });
    ui.label(
        RichText::new("Right-click: Open in Explorer \u{b7} Copy path. Nothing here deletes.")
            .size(11.5)
            .color(theme.muted),
    );
}

/// The file table: `groups` of `v.files`, each under a header row (with
/// its count and total) when `headers`; rows open in Explorer.
fn table(ui: &mut Ui, theme: &Theme, v: &ViewData, groups: &[Group], headers: bool, now: i64) {
    let mut lines = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        if headers {
            lines.push(Line::Header(gi));
        }
        lines.extend(g.rows.iter().map(|&r| Line::File(r)));
    }
    let path_w = (ui.available_width() - 440.0).max(240.0);
    TableBuilder::new(ui)
        .striped(true)
        .sense(Sense::click())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(path_w))
        .column(Column::exact(80.0))
        .column(Column::exact(80.0))
        .column(Column::remainder().at_least(200.0))
        .header(18.0, |mut h| {
            for t in ["file", "size", "modified", ""] {
                h.col(|ui| {
                    ui.label(RichText::new(t).size(11.0).color(theme.muted));
                });
            }
        })
        .body(|body| {
            body.rows(22.0, lines.len(), |mut row| match lines[row.index()] {
                Line::Header(gi) => {
                    let g = &groups[gi];
                    row.col(|ui| {
                        ui.label(RichText::new(&g.title).strong());
                        ui.label(
                            RichText::new(format!("{} files", g.rows.len())).color(theme.muted),
                        );
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(format::size(g.total)).strong());
                        });
                    });
                    row.col(|_| {});
                    row.col(|_| {});
                }
                Line::File(ri) => {
                    let f = &v.files[ri];
                    row.col(|ui| {
                        path_label(ui, &f.path, path_w);
                    });
                    row.col(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(format::size(f.size));
                        });
                    });
                    row.col(|ui| {
                        ui.label(crate::files::age(f.modified_unix, now));
                    });
                    row.col(|ui| {
                        if let Some(c) = &f.chip {
                            chip(ui, theme, c);
                        }
                    });
                    item_actions(&row.response(), &f.path);
                }
            });
        });
}
