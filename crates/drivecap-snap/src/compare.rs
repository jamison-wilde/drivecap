//! Comparing two snapshots: baseline choice, per-folder changes,
//! unattributed remainder, and sparkline series.
//!
//! Sign convention: a positive delta is space consumed (a folder grew, or
//! free space shrank).

use std::collections::HashMap;

use crate::snapshot::{Reason, SnapMeta, Snapshot};
use crate::store::SnapStore;
use crate::tree::VolumeTree;

/// Most rows [`compare`] returns.
pub const MAX_ROWS: usize = 50;
const DAY: i64 = 86_400;

/// What the Changes view compares the latest snapshot to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompareTo {
    /// The newest warning snapshot before the latest.
    LastWarning,
    /// The newest snapshot at least 24 h before the latest.
    Yesterday,
    /// The newest snapshot at least 7 days before the latest.
    LastWeek,
}

/// One folder's change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    /// Full path in the latest snapshot.
    pub path: String,
    /// Size in the latest snapshot: the whole subtree for a folder with no
    /// compared subfolder, else the folder's remainder (its own files and
    /// subfolders too small to keep).
    pub size: u64,
    /// Growth in bytes (negative: shrank).
    pub delta: i64,
}

/// The result of [`compare`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    /// Free-space change, base → latest (or → live when given). Negative:
    /// free space shrank.
    pub free_delta: i64,
    /// Largest changes first, at most [`MAX_ROWS`].
    pub rows: Vec<ChangeRow>,
    /// Consumed space not explained by `rows`:
    /// `−free_delta − Σ rows.delta`.
    pub unattributed: i64,
    /// Whether the baseline was the snapshot asked for; [`compare`] sets
    /// `true` and the caller copies [`pick_baseline`]'s flag in.
    pub baseline_exact: bool,
}

/// Choose the snapshot to compare `latest` to; `bool` = it is exactly the
/// one asked for. Only `latest`'s volume's snapshots older than `latest`
/// count.
///
/// When the target does not exist (pruned, never taken, history too short)
/// the fallback is labelled inexact: for [`CompareTo::LastWarning`] the
/// newest older snapshot, for a time target the oldest older snapshot (the
/// one nearest the target time). `None` when nothing is older.
pub fn pick_baseline(
    metas: &[SnapMeta],
    latest: &SnapMeta,
    to: CompareTo,
) -> Option<(SnapMeta, bool)> {
    let older: Vec<&SnapMeta> = metas
        .iter()
        .filter(|m| m.volume_id == latest.volume_id && m.taken_unix < latest.taken_unix)
        .collect();
    let newest_older = older.iter().max_by_key(|m| m.taken_unix);
    let exact = match to {
        CompareTo::LastWarning => older
            .iter()
            .filter(|m| m.reason == Reason::Warning)
            .max_by_key(|m| m.taken_unix),
        CompareTo::Yesterday | CompareTo::LastWeek => {
            let back = if to == CompareTo::Yesterday {
                DAY
            } else {
                7 * DAY
            };
            let target = latest.taken_unix.saturating_sub(back);
            older
                .iter()
                .filter(|m| m.taken_unix <= target)
                .max_by_key(|m| m.taken_unix)
        }
    };
    if let Some(m) = exact {
        return Some(((*m).clone(), true));
    }
    let fallback = match to {
        CompareTo::LastWarning => newest_older,
        CompareTo::Yesterday | CompareTo::LastWeek => older.iter().min_by_key(|m| m.taken_unix),
    };
    fallback.map(|m| ((*m).clone(), false))
}

/// `a − b` as a signed byte count, saturating.
fn diff(a: u64, b: u64) -> i64 {
    let d = i128::from(a) - i128::from(b);
    i64::try_from(d).unwrap_or(if d < 0 { i64::MIN } else { i64::MAX })
}

/// Each folder's path below the root, lowercased (`""` for the root).
fn relative_keys(t: &VolumeTree) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(t.dirs.len());
    for d in &t.dirs {
        let key = match d.parent.and_then(|p| out.get(p as usize)) {
            Some(p) if p.is_empty() => d.name.to_lowercase(),
            Some(p) => format!("{p}\\{}", d.name.to_lowercase()),
            None => String::new(),
        };
        out.push(key);
    }
    out
}

/// One row per matched folder (see [`compare`]): `(latest id, size,
/// delta)`. `matched[i]` is latest folder `i`'s base index.
fn change_rows(
    base: &VolumeTree,
    latest: &VolumeTree,
    matched: &[Option<usize>],
) -> Vec<(usize, u64, i64)> {
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); latest.dirs.len()];
    for (i, d) in latest.dirs.iter().enumerate() {
        if let Some(p) = d.parent.map(|p| p as usize)
            && matched[i].is_some()
            && matched.get(p).copied().flatten().is_some()
        {
            kids[p].push(i);
        }
    }
    let mut rows = Vec::new();
    let mut stack = match matched.first() {
        Some(Some(_)) => vec![0usize],
        _ => Vec::new(),
    };
    while let Some(i) = stack.pop() {
        let Some(bi) = matched[i] else { continue };
        let (mut l, mut b) = (latest.dirs[i].allocated, base.dirs[bi].allocated);
        for &k in &kids[i] {
            l = l.saturating_sub(latest.dirs[k].allocated);
            b = b.saturating_sub(matched[k].map_or(0, |bk| base.dirs[bk].allocated));
            stack.push(k);
        }
        rows.push((i, l, diff(l, b)));
    }
    rows
}

/// Changes from `base` to `latest`, with `live_free` (current free bytes)
/// folding the latest-snapshot-to-now gap into `unattributed`.
///
/// Folders are matched by path below the root (so a changed drive letter
/// still matches). Rows sit at the deepest level both snapshots kept: each
/// matched folder with no matched subfolder is a row; a matched folder
/// with matched subfolders contributes its remainder. Together they
/// partition the root, so with every row shown `unattributed` is exactly
/// the change outside the tree (metadata, unresolved, live gap). Rows with
/// no change are dropped; rows past [`MAX_ROWS`] fall into `unattributed`.
pub fn compare(base: &Snapshot, latest: &Snapshot, live_free: Option<u64>) -> Changes {
    let base_keys: HashMap<String, usize> = relative_keys(&base.tree)
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let matched: Vec<Option<usize>> = relative_keys(&latest.tree)
        .iter()
        .map(|k| base_keys.get(k).copied())
        .collect();
    let paths = latest.tree.paths();
    let mut rows: Vec<ChangeRow> = change_rows(&base.tree, &latest.tree, &matched)
        .into_iter()
        .filter(|&(_, _, delta)| delta != 0)
        .map(|(i, size, delta)| ChangeRow {
            path: paths[i].clone(),
            size,
            delta,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.delta
            .unsigned_abs()
            .cmp(&a.delta.unsigned_abs())
            .then_with(|| a.path.cmp(&b.path))
    });
    rows.truncate(MAX_ROWS);
    let free_delta = diff(live_free.unwrap_or(latest.volume_free), base.volume_free);
    let explained = rows.iter().fold(0i64, |s, r| s.saturating_add(r.delta));
    Changes {
        free_delta,
        unattributed: free_delta.saturating_neg().saturating_sub(explained),
        rows,
        baseline_exact: true,
    }
}

/// `(taken_unix, subtree bytes)` of the folder at `path` (case-insensitive
/// full path) for the last `days` UTC days ending on the newest
/// snapshot's day: the latest snapshot of each day, oldest first. Days
/// whose snapshot did not keep the folder are skipped.
pub fn series(store: &dyn SnapStore, volume_id: &str, path: &str, days: u32) -> Vec<(i64, u64)> {
    let metas = store.list(volume_id);
    let Some(last_day) = metas.iter().map(|m| m.taken_unix.div_euclid(DAY)).max() else {
        return Vec::new();
    };
    let first_day = last_day - i64::from(days) + 1;
    let mut per_day: HashMap<i64, &SnapMeta> = HashMap::new();
    for m in &metas {
        let day = m.taken_unix.div_euclid(DAY);
        if day < first_day {
            continue;
        }
        let e = per_day.entry(day).or_insert(m);
        if m.taken_unix > e.taken_unix {
            *e = m;
        }
    }
    let mut picked: Vec<&SnapMeta> = per_day.into_values().collect();
    picked.sort_by_key(|m| m.taken_unix);
    let want = path.trim_end_matches('\\').to_lowercase();
    picked
        .into_iter()
        .filter_map(|m| {
            let s = store.load(m).ok()?;
            let i = s
                .tree
                .paths()
                .iter()
                .position(|p| p.trim_end_matches('\\').to_lowercase() == want)?;
            Some((m.taken_unix, s.tree.dirs[i].allocated))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::testdata::{VOL, snap};
    use crate::store::test_mocks::MemStore;

    const NOW: i64 = 1_800_000_000;
    const H: i64 = 3_600;

    fn m(vol: &str, ago: i64, reason: Reason) -> SnapMeta {
        SnapMeta {
            volume_id: vol.into(),
            taken_unix: NOW - ago,
            reason,
            bytes: 1,
        }
    }

    #[test]
    fn pick_last_warning() {
        let metas = vec![
            m(VOL, 10 * DAY, Reason::Warning),
            m(VOL, 5 * DAY, Reason::Daily),
            m(VOL, 3 * DAY, Reason::Warning),
            m("other", DAY, Reason::Warning),
            m(VOL, DAY, Reason::Daily),
            m(VOL, 0, Reason::Warning),
        ];
        let latest = metas[5].clone();
        assert_eq!(
            pick_baseline(&metas, &latest, CompareTo::LastWarning),
            Some((metas[2].clone(), true)),
            "newest warning before latest, this volume only"
        );
        assert_eq!(
            pick_baseline(&metas, &latest, CompareTo::Yesterday),
            Some((metas[4].clone(), true))
        );
        assert_eq!(
            pick_baseline(&metas, &latest, CompareTo::LastWeek),
            Some((metas[0].clone(), true))
        );
    }

    #[test]
    fn compare_falls_back_when_target_missing() {
        let short = vec![
            m(VOL, 3 * DAY, Reason::Daily),
            m(VOL, DAY, Reason::Daily),
            m(VOL, 0, Reason::Request),
        ];
        let latest = short[2].clone();
        assert_eq!(
            pick_baseline(&short, &latest, CompareTo::LastWeek),
            Some((short[0].clone(), false)),
            "nearest the target"
        );
        assert_eq!(
            pick_baseline(&short, &latest, CompareTo::LastWarning),
            Some((short[1].clone(), false)),
            "warning pruned: newest older"
        );
        let hours = vec![m(VOL, 2 * H, Reason::Daily), m(VOL, 0, Reason::Request)];
        assert_eq!(
            pick_baseline(&hours, &hours[1], CompareTo::Yesterday),
            Some((hours[0].clone(), false))
        );
        let alone = vec![m(VOL, 0, Reason::Request)];
        assert_eq!(pick_baseline(&alone, &alone[0], CompareTo::Yesterday), None);
        assert_eq!(pick_baseline(&[], &alone[0], CompareTo::LastWarning), None);
    }

    fn pair() -> (Snapshot, Snapshot) {
        let base = snap(
            NOW - DAY,
            Reason::Daily,
            5000,
            &[
                (r"C:\", None, 1000),
                ("a", Some(0), 600),
                ("b", Some(0), 300),
                ("x", Some(1), 200),
            ],
        );
        let latest = snap(
            NOW,
            Reason::Request,
            4400,
            &[
                (r"C:\", None, 1500),
                ("a", Some(0), 900),
                ("b", Some(0), 250),
                ("c", Some(0), 100), // new: not in base
                ("x", Some(1), 500),
            ],
        );
        (base, latest)
    }

    fn row(path: &str, size: u64, delta: i64) -> ChangeRow {
        ChangeRow {
            path: path.into(),
            size,
            delta,
        }
    }

    #[test]
    fn compare_rows_and_unattributed_add_up() {
        let (base, latest) = pair();
        let c = compare(&base, &latest, None);
        assert_eq!(c.free_delta, -600);
        assert_eq!(
            c.rows,
            vec![
                row(r"C:\a\x", 500, 300),
                row(r"C:\", 350, 250), // root files + new, unmatched c
                row(r"C:\b", 250, -50),
            ],
            "C:\\a's remainder did not change, so no row"
        );
        assert_eq!(c.unattributed, 100);
        let rows: i64 = c.rows.iter().map(|r| r.delta).sum();
        assert_eq!(rows + c.unattributed, -c.free_delta);
        assert!(c.baseline_exact);
    }

    #[test]
    fn live_free_gap_goes_to_unattributed() {
        let (base, latest) = pair();
        let c = compare(&base, &latest, Some(4300));
        assert_eq!(c.free_delta, -700);
        assert_eq!(
            c.unattributed, 200,
            "100 more consumed since the latest snapshot"
        );
    }

    #[test]
    fn drive_letter_change_still_matches() {
        let (base, mut latest) = pair();
        latest.tree.dirs[0].name = r"E:\".into();
        let c = compare(&base, &latest, None);
        assert_eq!(c.rows[0], row(r"E:\a\x", 500, 300));
    }

    #[test]
    fn rows_capped_and_sorted_by_magnitude() {
        let mut b = vec![(r"C:\", None, 0u64)];
        let mut l = vec![(r"C:\", None, 0u64)];
        let names: Vec<String> = (0..60).map(|i| format!("d{i}")).collect();
        for (i, n) in names.iter().enumerate() {
            b.push((n.as_str(), Some(0), 1000));
            let grown = if i % 2 == 0 {
                1000 + i as u64
            } else {
                1000 - i as u64
            };
            l.push((n.as_str(), Some(0), grown));
        }
        let (bs, ls) = (
            b.iter().map(|x| x.2).sum::<u64>(),
            l.iter().map(|x| x.2).sum::<u64>(),
        );
        b[0].2 = bs;
        l[0].2 = ls;
        let c = compare(
            &snap(NOW - DAY, Reason::Daily, 0, &b),
            &snap(NOW, Reason::Daily, 0, &l),
            None,
        );
        assert_eq!(c.rows.len(), MAX_ROWS);
        assert_eq!(c.rows[0].delta, -59);
        assert!(
            c.rows
                .windows(2)
                .all(|w| w[0].delta.abs() >= w[1].delta.abs())
        );
    }

    #[test]
    fn series_one_point_per_day() {
        let store = MemStore::new();
        let day0 = (NOW / DAY) * DAY;
        let tree = |a: u64| [(r"C:\", None, a + 1), ("a", Some(0), a)];
        for (t, a) in [
            (day0 - 40 * DAY, 1), // outside the window
            (day0 + 8 * H, 10),   // day 0, superseded
            (day0 + 20 * H, 20),  // day 0, latest
            (day0 + DAY + 10 * H, 30),
            (day0 + 3 * DAY + 9 * H, 40),
        ] {
            store
                .save(&snap(t, Reason::Daily, 0, &tree(a)))
                .expect("save");
        }
        // Day 2: the folder was pruned from this snapshot.
        store
            .save(&snap(
                day0 + 2 * DAY,
                Reason::Daily,
                0,
                &[(r"C:\", None, 1)],
            ))
            .expect("save");
        assert_eq!(
            series(&store, VOL, r"c:\A", 30),
            vec![
                (day0 + 20 * H, 20),
                (day0 + DAY + 10 * H, 30),
                (day0 + 3 * DAY + 9 * H, 40)
            ]
        );
        assert!(series(&store, VOL, r"C:\a", 0).is_empty());
        assert!(series(&store, "none", r"C:\a", 30).is_empty());
    }

    #[test]
    fn empty_trees_compare_to_pure_unattributed() {
        let c = compare(
            &snap(NOW - DAY, Reason::Daily, 100, &[]),
            &snap(NOW, Reason::Daily, 40, &[]),
            None,
        );
        assert!(c.rows.is_empty());
        assert_eq!(c.unattributed, 60);
    }
}
