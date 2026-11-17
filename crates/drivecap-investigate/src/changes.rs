//! The Changes view's pure model (spec §5.3, view 1): headline, the
//! breakdown bar's segments, and the growth table's rows with their
//! safety chips and sparklines. Drawn by `ui::changes`.

use std::collections::HashMap;

use drivecap_snap::classify::TreeTags;
use drivecap_snap::compare::{ChangeRow, Changes, CompareTo};
use drivecap_snap::tree::VolumeTree;

use crate::format;
use crate::tags::{Chip, chip};

/// Breakdown segments named individually; smaller folder changes share
/// one "other folders" segment.
pub const NAMED_SEGMENTS: usize = 6;

/// The compare-to choices in selector order.
pub const COMPARE_CHOICES: [CompareTo; 3] = [
    CompareTo::LastWarning,
    CompareTo::Yesterday,
    CompareTo::LastWeek,
];

/// The selector's text for a choice.
pub fn compare_name(to: CompareTo) -> &'static str {
    match to {
        CompareTo::LastWarning => "last warning",
        CompareTo::Yesterday => "yesterday",
        CompareTo::LastWeek => "last week",
    }
}

/// The headline: `big` ("C: lost 11.4 GB") and `detail` ("since last
/// warning (Tue 18:46) · free now 21.3 GB").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headline {
    /// The large part.
    pub big: String,
    /// The muted part.
    pub detail: String,
}

/// The headline for `changes`. `base_when` is the baseline's local time
/// ([`format::when`]); `live_free` the volume's free space now (`None`:
/// the query failed, the snapshot's figure is shown and said to be so).
pub fn headline(
    mount: &str,
    changes: &Changes,
    to: CompareTo,
    base_when: &str,
    live_free: Option<u64>,
    snapshot_free: u64,
) -> Headline {
    let name = format::mount_name(mount);
    let d = changes.free_delta;
    let big = match d.signum() {
        -1 => format!("{name} lost {}", format::size(d.unsigned_abs())),
        1 => format!("{name} gained {}", format::size(d.unsigned_abs())),
        _ => format!("{name} unchanged"),
    };
    let since = if changes.baseline_exact {
        format!("since {} ({base_when})", compare_name(to))
    } else {
        format!("since {base_when} (nearest to {})", compare_name(to))
    };
    let free = match live_free {
        Some(f) => format!("free now {}", format::size(f)),
        None => format!("free at snapshot {}", format::size(snapshot_free)),
    };
    Headline {
        big,
        detail: format!("{since} \u{b7} {free}"),
    }
}

/// What a segment stands for (its colour).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegKind {
    /// Space consumed.
    Grow,
    /// Space freed.
    Shrink,
    /// What no folder explains (grey).
    Unattributed,
}

/// One piece of the breakdown bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Short label (`"novault\.worktrees"`, `"unattributed"`).
    pub label: String,
    /// Bytes consumed (negative: freed).
    pub bytes: i64,
    /// Colour class.
    pub kind: SegKind,
}

/// The breakdown bar: growth first (largest first), shrinkage after, the
/// unattributed remainder between them. Zero segments are dropped; the
/// rest sum to `−changes.free_delta`.
pub fn breakdown(changes: &Changes) -> Vec<Segment> {
    let mut by_size: Vec<&ChangeRow> = changes.rows.iter().collect();
    by_size.sort_by_key(|r| std::cmp::Reverse(r.delta.unsigned_abs()));
    let (named, rest) = by_size.split_at(by_size.len().min(NAMED_SEGMENTS));
    let other = rest
        .iter()
        .fold(changes.smaller_changes, |s, r| s.saturating_add(r.delta));
    let mut items: Vec<(String, i64)> = named
        .iter()
        .map(|r| (short_label(&r.path), r.delta))
        .collect();
    items.extend([
        ("other folders".to_string(), other),
        ("NTFS metadata".to_string(), changes.metadata_delta),
        ("other users".to_string(), changes.other_users_delta),
        ("unresolved".to_string(), changes.unresolved_delta),
    ]);
    let (mut grow, mut shrink): (Vec<Segment>, Vec<Segment>) = items
        .into_iter()
        .filter(|(_, b)| *b != 0)
        .map(|(label, bytes)| Segment {
            kind: if bytes > 0 {
                SegKind::Grow
            } else {
                SegKind::Shrink
            },
            label,
            bytes,
        })
        .partition(|s| s.bytes > 0);
    // Stable sorts: "other folders" and the buckets stay after a named
    // folder of the same size.
    grow.sort_by_key(|s| std::cmp::Reverse(s.bytes));
    shrink.sort_by_key(|s| s.bytes);
    if changes.unattributed != 0 {
        grow.push(Segment {
            label: "unattributed".into(),
            bytes: changes.unattributed,
            kind: SegKind::Unattributed,
        });
    }
    grow.extend(shrink);
    grow
}

/// A folder path's last two components (`novault\.worktrees`), or just
/// the last when the one before is the drive.
fn short_label(path: &str) -> String {
    let parts: Vec<&str> = path.trim_end_matches('\\').split('\\').collect();
    match parts.as_slice() {
        [.., a, b] if !a.ends_with(':') => format!("{a}\\{b}"),
        [.., b] => (*b).to_string(),
        [] => path.to_string(),
    }
}

/// One growth-table row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The compared row.
    pub change: ChangeRow,
    /// The folder's id in the latest tree, when found.
    pub dir: Option<u32>,
    /// Its safety chip.
    pub chip: Option<Chip>,
}

/// The table rows for `changes` over the latest `tree` and its `tags`.
pub fn rows(changes: &Changes, tree: &VolumeTree, tags: &TreeTags) -> Vec<Row> {
    let index = path_index(tree);
    changes
        .rows
        .iter()
        .map(|r| {
            let dir = index.get(&r.path.to_lowercase()).copied();
            Row {
                change: r.clone(),
                dir,
                chip: dir.and_then(|id| chip(tags.dir(id))),
            }
        })
        .collect()
}

/// A lowercase full path → folder id index of `tree`.
pub fn path_index(tree: &VolumeTree) -> HashMap<String, u32> {
    tree.paths()
        .into_iter()
        .enumerate()
        .map(|(i, p)| (p.to_lowercase(), i as u32))
        .collect()
}

/// A sparkline's points in a `w`×`h` box (y down): time along x, size
/// along y scaled between the series' min and max (a flat series sits in
/// the middle). Fewer than two points: none.
pub fn spark(points: &[(i64, u64)], w: f32, h: f32) -> Vec<(f32, f32)> {
    if points.len() < 2 {
        return Vec::new();
    }
    let (t0, t1) = (points[0].0, points[points.len() - 1].0);
    let lo = points.iter().map(|p| p.1).min().unwrap_or(0);
    let hi = points.iter().map(|p| p.1).max().unwrap_or(0);
    let span_t = (t1 - t0).max(1) as f32;
    points
        .iter()
        .map(|&(t, v)| {
            let x = (t - t0) as f32 / span_t * w;
            let y = if hi == lo {
                h / 2.0
            } else {
                h - (v - lo) as f32 / (hi - lo) as f32 * h
            };
            (x, y)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivecap_snap::classify::classify_tree;
    use drivecap_snap::compare::RowKind;
    use drivecap_snap::tree::{DirEntry, DirFlags};

    const GIB: i64 = 1 << 30;

    fn row(path: &str, delta: i64) -> ChangeRow {
        ChangeRow {
            path: path.into(),
            key: path.trim_start_matches(r"C:\").to_lowercase(),
            kind: RowKind::Folder,
            size: 40 * GIB as u64,
            delta,
        }
    }

    fn changes() -> Changes {
        let rows = vec![
            row(r"C:\dev2\novault\.worktrees", 8 * GIB),
            row(r"C:\Users\slain\AppData\Local\Temp", -2 * GIB),
            row(r"C:\Users\slain\Downloads", 3 * GIB),
        ];
        // −free_delta = 8 − 2 + 3 + 1 (smaller) + 0 + 0 + 0 + unattributed 1
        Changes {
            free_delta: -11 * GIB,
            rows,
            smaller_changes: GIB,
            metadata_delta: 0,
            other_users_delta: 0,
            unresolved_delta: 0,
            unattributed: GIB,
            baseline_exact: true,
            baseline_taken_unix: 1_800_000_000,
        }
    }

    #[test]
    fn headline_text_lost_and_gained() {
        let c = changes();
        let h = headline(
            r"C:\",
            &c,
            CompareTo::LastWarning,
            "Tue 18:46",
            Some(21 * GIB as u64),
            22 * GIB as u64,
        );
        assert_eq!(h.big, "C: lost 11.0 GB");
        assert_eq!(
            h.detail,
            "since last warning (Tue 18:46) \u{b7} free now 21.0 GB"
        );

        let gained = Changes {
            free_delta: 2 * GIB,
            baseline_exact: false,
            ..c.clone()
        };
        let h = headline(
            r"C:\dev\",
            &gained,
            CompareTo::LastWeek,
            "6 Nov 09:12",
            None,
            5 * GIB as u64,
        );
        assert_eq!(h.big, r"C:\dev gained 2.0 GB");
        assert_eq!(
            h.detail,
            "since 6 Nov 09:12 (nearest to last week) \u{b7} free at snapshot 5.0 GB"
        );
        let same = Changes { free_delta: 0, ..c };
        let h = headline(
            r"C:\",
            &same,
            CompareTo::Yesterday,
            "Mon 10:00",
            Some(1 << 30),
            0,
        );
        assert_eq!(h.big, "C: unchanged");
    }

    #[test]
    fn breakdown_segments_sum_to_free_delta() {
        let c = changes();
        let segs = breakdown(&c);
        let sum: i64 = segs.iter().map(|s| s.bytes).sum();
        assert_eq!(sum, -c.free_delta);
        let labels: Vec<&str> = segs.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                r"novault\.worktrees",
                r"slain\Downloads",
                "other folders",
                "unattributed",
                r"Local\Temp"
            ]
        );
        assert_eq!(segs[3].kind, SegKind::Unattributed);
        assert_eq!(segs[4].kind, SegKind::Shrink);
        assert!(segs.iter().all(|s| s.bytes != 0));

        // Many rows: the tail folds into "other folders", still summing.
        let mut many = changes();
        many.rows = (0..20)
            .map(|i| row(&format!(r"C:\d{i}"), (i + 1) * GIB))
            .collect();
        let total: i64 = many.rows.iter().map(|r| r.delta).sum();
        many.free_delta = -(total + many.smaller_changes + many.unattributed);
        let segs = breakdown(&many);
        assert_eq!(segs.iter().map(|s| s.bytes).sum::<i64>(), -many.free_delta);
        assert!(segs.len() <= NAMED_SEGMENTS + 2);
    }

    #[test]
    fn rows_carry_the_folder_tag() {
        let tree = VolumeTree {
            dirs: vec![
                DirEntry {
                    id: 0,
                    parent: None,
                    name: r"C:\".into(),
                    allocated: 100,
                    files: 1,
                    flags: DirFlags::default(),
                },
                DirEntry {
                    id: 1,
                    parent: Some(0),
                    name: "Windows".into(),
                    allocated: 60,
                    files: 1,
                    flags: DirFlags::default(),
                },
            ],
            ..VolumeTree::default()
        };
        let tags = classify_tree(&tree, r"C:\");
        let c = Changes {
            rows: vec![row(r"C:\Windows", 5)],
            ..changes()
        };
        let r = rows(&c, &tree, &tags);
        assert_eq!(r[0].dir, Some(1));
        assert_eq!(
            r[0].chip.as_ref().map(|c| c.text.as_str()),
            Some("system \u{b7} won't shrink by itself")
        );
    }

    #[test]
    fn spark_scales_into_the_box() {
        assert!(spark(&[(0, 5)], 80.0, 18.0).is_empty());
        let p = spark(&[(0, 10), (50, 20), (100, 15)], 80.0, 18.0);
        assert_eq!(p, vec![(0.0, 18.0), (40.0, 0.0), (80.0, 9.0)]);
        let flat = spark(&[(0, 7), (10, 7)], 80.0, 18.0);
        assert_eq!(flat, vec![(0.0, 9.0), (80.0, 9.0)]);
    }
}
