//! Comparing two snapshots: baseline choice, per-folder changes, the
//! named buckets outside the tree, the unattributed remainder, and
//! sparkline series.
//!
//! Sign convention: a positive delta is space consumed (a folder grew, or
//! free space shrank).
//!
//! Folders are identified across snapshots by their root-relative key
//! ([`ChangeRow::key`]: the path below the mount, lowercase, `""` for the
//! root), so a changed drive letter or mount still matches.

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

/// What a [`ChangeRow`] measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowKind {
    /// A folder kept in both snapshots with no compared subfolder: its
    /// whole subtree.
    Folder,
    /// A folder kept in both snapshots that has compared subfolders: only
    /// its remainder (files directly in it and subfolders too small to
    /// keep). The UI labels it as such; its sparkline is the full subtree.
    Remainder,
    /// A folder kept now but not in the baseline: its whole subtree, delta
    /// = size. It may be genuinely new, or it existed but was not tracked
    /// then (below the size floor, or dropped by the entry cap); in that
    /// case the delta overstates its growth and the parent's remainder row
    /// is understated by the same amount, so totals still add up.
    New,
}

impl RowKind {
    /// Short qualifier the UI shows beside the row, if any.
    pub fn hint(self) -> Option<&'static str> {
        match self {
            RowKind::Folder => None,
            RowKind::Remainder => Some("files directly in this folder and smaller subfolders"),
            RowKind::New => Some("new or not tracked then"),
        }
    }
}

/// One folder's change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    /// Full path in the latest snapshot.
    pub path: String,
    /// Root-relative key, for [`series`] / [`series_many`].
    pub key: String,
    /// What `size` and `delta` cover.
    pub kind: RowKind,
    /// Size in the latest snapshot (see [`RowKind`]).
    pub size: u64,
    /// Growth in bytes (negative: shrank).
    pub delta: i64,
}

/// The result of [`compare`]. Always adds up:
/// `Σ rows.delta + smaller_changes + metadata_delta + other_users_delta +
/// unresolved_delta + unattributed == −free_delta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    /// Free-space change, base → latest (or → live when given). Negative:
    /// free space shrank.
    pub free_delta: i64,
    /// Largest changes first, at most [`MAX_ROWS`].
    pub rows: Vec<ChangeRow>,
    /// Σ deltas of the folder changes past the first [`MAX_ROWS`].
    pub smaller_changes: i64,
    /// Change in NTFS metadata.
    pub metadata_delta: i64,
    /// Change in other users' profiles and bins.
    pub other_users_delta: i64,
    /// Change in records that could not be placed.
    pub unresolved_delta: i64,
    /// Consumed space nothing above explains (includes the latest
    /// snapshot → live gap when live free space was given).
    pub unattributed: i64,
    /// Whether the baseline is the snapshot asked for (from
    /// [`pick_baseline`]).
    pub baseline_exact: bool,
    /// When the baseline was taken; the UI shows it so an exact but old
    /// baseline is still read honestly.
    pub baseline_taken_unix: i64,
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

/// Each folder's root-relative key (see the module docs), indexed by id.
/// Relies on a loaded tree's `parent < id` (checked on deserialize).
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

/// A caller's key or relative path in [`relative_keys`] form.
fn normalize_key(k: &str) -> String {
    k.trim_matches('\\').to_lowercase()
}

/// Changes from `base` to `latest`. `live_free` (current free bytes) folds
/// the latest-snapshot-to-now gap into `unattributed`; `baseline_exact` is
/// [`pick_baseline`]'s flag, carried into the result.
///
/// Rows (see [`RowKind`]) partition the latest root: matched folders with
/// no matched subfolder, remainders of matched folders that have some, and
/// new folders directly under a matched one. Rows with no change are
/// dropped; past [`MAX_ROWS`] they are summed into `smaller_changes`.
pub fn compare(
    base: &Snapshot,
    latest: &Snapshot,
    live_free: Option<u64>,
    baseline_exact: bool,
) -> Changes {
    let base_keys: HashMap<String, usize> = relative_keys(&base.tree)
        .into_iter()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let keys = relative_keys(&latest.tree);
    let matched: Vec<Option<usize>> = keys.iter().map(|k| base_keys.get(k).copied()).collect();
    let paths = latest.tree.paths();
    let mut rows: Vec<ChangeRow> = change_rows(&base.tree, &latest.tree, &matched)
        .into_iter()
        .filter(|&(_, _, _, delta)| delta != 0)
        .map(|(i, kind, size, delta)| ChangeRow {
            path: paths[i].clone(),
            key: keys[i].clone(),
            kind,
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
    let sum = |rs: &[ChangeRow]| rs.iter().fold(0i64, |s, r| s.saturating_add(r.delta));
    let smaller_changes = sum(rows.get(MAX_ROWS..).unwrap_or_default());
    rows.truncate(MAX_ROWS);
    let (b, l) = (&base.tree, &latest.tree);
    let metadata_delta = diff(l.metadata_bytes, b.metadata_bytes);
    let other_users_delta = diff(l.other_users_bytes, b.other_users_bytes);
    let unresolved_delta = diff(l.unresolved_bytes, b.unresolved_bytes);
    let free_delta = diff(live_free.unwrap_or(latest.volume_free), base.volume_free);
    let unattributed = [
        sum(&rows),
        smaller_changes,
        metadata_delta,
        other_users_delta,
        unresolved_delta,
    ]
    .iter()
    .fold(free_delta.saturating_neg(), |u, x| u.saturating_sub(*x));
    Changes {
        free_delta,
        rows,
        smaller_changes,
        metadata_delta,
        other_users_delta,
        unresolved_delta,
        unattributed,
        baseline_exact,
        baseline_taken_unix: base.taken_unix,
    }
}

/// Rows partitioning the latest root (see [`compare`]): `(latest id,
/// kind, size, delta)`. `matched[i]` is latest folder `i`'s base index.
fn change_rows(
    base: &VolumeTree,
    latest: &VolumeTree,
    matched: &[Option<usize>],
) -> Vec<(usize, RowKind, u64, i64)> {
    let mut rows = Vec::new();
    if !matches!(matched.first(), Some(Some(_))) {
        return rows;
    }
    // Children (matched or new) of each matched folder.
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); latest.dirs.len()];
    for (i, d) in latest.dirs.iter().enumerate() {
        if let Some(p) = d.parent.map(|p| p as usize)
            && p < i
            && matched[p].is_some()
        {
            kids[p].push(i);
        }
    }
    let mut stack = vec![0usize];
    while let Some(i) = stack.pop() {
        let Some(bi) = matched[i] else { continue };
        let (mut l, mut b) = (latest.dirs[i].allocated, base.dirs[bi].allocated);
        for &k in &kids[i] {
            let size = latest.dirs[k].allocated;
            l = l.saturating_sub(size);
            match matched[k] {
                Some(bk) => {
                    b = b.saturating_sub(base.dirs[bk].allocated);
                    stack.push(k);
                }
                None => rows.push((k, RowKind::New, size, diff(size, 0))),
            }
        }
        let kind = if kids[i].is_empty() {
            RowKind::Folder
        } else {
            RowKind::Remainder
        };
        rows.push((i, kind, l, diff(l, b)));
    }
    rows
}

/// [`series_many`] for one key.
pub fn series(store: &dyn SnapStore, volume_id: &str, key: &str, days: u32) -> Vec<(i64, u64)> {
    series_many(store, volume_id, &[key], days)
        .remove(key)
        .unwrap_or_default()
}

/// `(taken_unix, subtree bytes)` for each folder key (root-relative, as in
/// [`ChangeRow::key`]; case-insensitive, surrounding `\` ignored) over the
/// last `days` UTC days ending on the newest snapshot's day: the latest
/// readable snapshot of each day (an unreadable one falls back to that
/// day's next-latest), oldest first, one load per day. A day whose
/// snapshot did not keep a folder has no point for it. The map holds every
/// requested key, as given.
pub fn series_many(
    store: &dyn SnapStore,
    volume_id: &str,
    keys: &[&str],
    days: u32,
) -> HashMap<String, Vec<(i64, u64)>> {
    let mut out: HashMap<String, Vec<(i64, u64)>> =
        keys.iter().map(|k| (k.to_string(), Vec::new())).collect();
    let metas = store.list(volume_id);
    let Some(last_day) = metas.iter().map(|m| m.taken_unix.div_euclid(DAY)).max() else {
        return out;
    };
    let first_day = last_day - i64::from(days) + 1;
    // Each day's snapshots, newest first: the first that loads stands for
    // the day.
    let mut per_day: HashMap<i64, Vec<&SnapMeta>> = HashMap::new();
    for m in &metas {
        let day = m.taken_unix.div_euclid(DAY);
        if day >= first_day {
            per_day.entry(day).or_default().push(m);
        }
    }
    let mut days_in: Vec<(i64, Vec<&SnapMeta>)> = per_day.into_iter().collect();
    days_in.sort_by_key(|(day, _)| *day);
    let wanted: Vec<(&str, String)> = keys.iter().map(|k| (*k, normalize_key(k))).collect();
    for (_, mut candidates) in days_in {
        candidates.sort_by_key(|m| std::cmp::Reverse(m.taken_unix));
        let Some((m, s)) = candidates
            .into_iter()
            .find_map(|m| store.load(m).ok().map(|s| (m, s)))
        else {
            continue;
        };
        let ks = relative_keys(&s.tree);
        let index: HashMap<&str, usize> = ks
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        for (orig, norm) in &wanted {
            if let (Some(&i), Some(points)) = (index.get(norm.as_str()), out.get_mut(*orig)) {
                points.push((m.taken_unix, s.tree.dirs[i].allocated));
            }
        }
    }
    out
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
                ("d", Some(3), 40), // inside the new folder
            ],
        );
        (base, latest)
    }

    fn row(path: &str, key: &str, kind: RowKind, size: u64, delta: i64) -> ChangeRow {
        ChangeRow {
            path: path.into(),
            key: key.into(),
            kind,
            size,
            delta,
        }
    }

    fn total(c: &Changes) -> i64 {
        c.rows.iter().map(|r| r.delta).sum::<i64>()
            + c.smaller_changes
            + c.metadata_delta
            + c.other_users_delta
            + c.unresolved_delta
            + c.unattributed
    }

    #[test]
    fn compare_rows_and_unattributed_add_up() {
        let (base, latest) = pair();
        let c = compare(&base, &latest, None, true);
        assert_eq!(c.free_delta, -600);
        assert_eq!(
            c.rows,
            vec![
                row(r"C:\a\x", r"a\x", RowKind::Folder, 500, 300),
                row(r"C:\", "", RowKind::Remainder, 250, 150),
                row(r"C:\c", "c", RowKind::New, 100, 100),
                row(r"C:\b", "b", RowKind::Folder, 250, -50),
            ],
            "C:\\a's remainder did not change; C:\\c\\d is inside the new row"
        );
        assert_eq!(c.smaller_changes, 0);
        assert_eq!(c.unattributed, 100);
        assert_eq!(total(&c), -c.free_delta);
        assert!(c.baseline_exact);
        assert_eq!(c.baseline_taken_unix, NOW - DAY);
    }

    #[test]
    fn baseline_exact_is_carried_in() {
        let (base, latest) = pair();
        assert!(!compare(&base, &latest, None, false).baseline_exact);
    }

    #[test]
    fn buckets_outside_the_tree_are_not_unattributed() {
        let (base, mut latest) = pair();
        latest.tree.metadata_bytes = 25; // base: 5
        latest.tree.other_users_bytes = 40;
        latest.tree.unresolved_bytes = 3;
        let c = compare(&base, &latest, None, true);
        assert_eq!(c.metadata_delta, 20);
        assert_eq!(c.other_users_delta, 40);
        assert_eq!(c.unresolved_delta, 3);
        assert_eq!(c.unattributed, 37);
        assert_eq!(total(&c), -c.free_delta);
    }

    #[test]
    fn live_free_gap_goes_to_unattributed() {
        let (base, latest) = pair();
        let c = compare(&base, &latest, Some(4300), true);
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
        let c = compare(&base, &latest, None, true);
        assert_eq!(c.rows[0], row(r"E:\a\x", r"a\x", RowKind::Folder, 500, 300));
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
            true,
        );
        assert_eq!(c.rows.len(), MAX_ROWS);
        assert_eq!(c.rows[0].delta, -59);
        assert!(
            c.rows
                .windows(2)
                .all(|w| w[0].delta.abs() >= w[1].delta.abs())
        );
        let shown: i64 = c.rows.iter().map(|r| r.delta).sum();
        assert_eq!(shown + c.smaller_changes, -30, "every change is somewhere");
        assert_eq!(c.unattributed, 30, "free space unchanged");
        assert_eq!(total(&c), -c.free_delta);
    }

    fn sparkline_store() -> (MemStore, i64) {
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
        (store, day0)
    }

    #[test]
    fn series_one_point_per_day() {
        let (store, day0) = sparkline_store();
        assert_eq!(
            series(&store, VOL, r"A", 30),
            vec![
                (day0 + 20 * H, 20),
                (day0 + DAY + 10 * H, 30),
                (day0 + 3 * DAY + 9 * H, 40)
            ]
        );
        assert!(series(&store, VOL, "a", 0).is_empty());
        assert!(series(&store, "none", "a", 30).is_empty());
    }

    #[test]
    fn series_many_loads_each_day_once_and_keys_match_rows() {
        let (store, day0) = sparkline_store();
        let s = series_many(&store, VOL, &[r"\A\", "", "missing"], 30);
        assert_eq!(s.len(), 3);
        assert_eq!(s[r"\A\"].len(), 3);
        assert_eq!(
            s[""],
            vec![
                (day0 + 20 * H, 21),
                (day0 + DAY + 10 * H, 31),
                (day0 + 2 * DAY, 1),
                (day0 + 3 * DAY + 9 * H, 41)
            ]
        );
        assert!(s["missing"].is_empty());
        let (base, latest) = pair();
        let key = &compare(&base, &latest, None, true).rows[0].key;
        assert_eq!(normalize_key(key), r"a\x", "row keys are series keys");
    }

    /// A store whose load fails for one snapshot (a corrupt file).
    struct FailingLoad {
        inner: MemStore,
        fail_at: i64,
    }

    impl SnapStore for FailingLoad {
        fn list(&self, v: &str) -> Vec<SnapMeta> {
            self.inner.list(v)
        }
        fn load(&self, m: &SnapMeta) -> Result<Snapshot, crate::snapshot::SnapError> {
            if m.taken_unix == self.fail_at {
                return Err(crate::snapshot::SnapError::NotFound);
            }
            self.inner.load(m)
        }
        fn save(&self, s: &Snapshot) -> Result<(), crate::snapshot::SnapError> {
            self.inner.save(s)
        }
        fn prune(&self, now: i64) -> crate::store::PruneOutcome {
            self.inner.prune(now)
        }
    }

    #[test]
    fn series_falls_back_to_the_days_earlier_snapshot() {
        let (inner, day0) = sparkline_store();
        let store = FailingLoad {
            inner,
            fail_at: day0 + 20 * H,
        };
        assert_eq!(
            series(&store, VOL, "a", 30)[0],
            (day0 + 8 * H, 10),
            "day 0's latest is unreadable: its earlier snapshot stands in"
        );
    }

    #[test]
    fn row_kind_hints_for_the_ui() {
        assert_eq!(RowKind::New.hint(), Some("new or not tracked then"));
        assert_eq!(
            RowKind::Remainder.hint(),
            Some("files directly in this folder and smaller subfolders")
        );
        assert_eq!(RowKind::Folder.hint(), None);
    }

    #[test]
    fn empty_trees_compare_to_pure_unattributed() {
        let c = compare(
            &snap(NOW - DAY, Reason::Daily, 100, &[]),
            &snap(NOW, Reason::Daily, 40, &[]),
            None,
            true,
        );
        assert!(c.rows.is_empty());
        assert_eq!(c.unattributed, 60);
    }
}
