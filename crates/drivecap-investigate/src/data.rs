//! Everything a loaded snapshot shows, computed once off the UI thread:
//! the three comparisons (rows tagged by the tree), and every sparkline series
//! (one `series_many` call: each day's snapshot is loaded once).

use std::collections::HashMap;

use drivecap_snap::classify::{TreeTags, classify_tree};
use drivecap_snap::compare::{Changes, CompareTo, compare, pick_baseline, series_many};
use drivecap_snap::snapshot::{SnapError, SnapMeta, Snapshot};
use drivecap_snap::store::SnapStore;

use crate::changes::{self, COMPARE_CHOICES, Row, Segment};
use crate::viewmodel::Note;
use crate::{files, map};

/// Sparkline length in days.
pub const SERIES_DAYS: u32 = 30;

/// One compare-to choice's result.
#[derive(Debug, Clone)]
pub struct Comparison {
    /// Which choice.
    pub to: CompareTo,
    /// The comparison.
    pub changes: Changes,
    /// Its table rows.
    pub rows: Vec<Row>,
    /// Its breakdown bar.
    pub segments: Vec<Segment>,
}

/// A loaded snapshot and everything derived from it.
#[derive(Debug)]
pub struct ViewData {
    /// The shown snapshot's identity.
    pub meta: SnapMeta,
    /// The shown snapshot.
    pub snap: Snapshot,
    /// One entry per [`COMPARE_CHOICES`] that has an older snapshot to
    /// compare with.
    pub comparisons: Vec<Comparison>,
    /// `(taken_unix, bytes)` per folder key (root-relative, lowercase).
    pub series: HashMap<String, Vec<(i64, u64)>>,
    /// The shown tree's folder tags.
    pub tags: TreeTags,
    /// Each folder's full path, by id.
    pub paths: Vec<String>,
    /// Each folder's series key, by id.
    pub keys: Vec<String>,
    /// Each folder's kept subfolders, largest first ([`map::children`]).
    pub kids: Vec<Vec<u32>>,
    /// The largest files, tagged ([`files::file_rows`]).
    pub files: Vec<files::FileRow>,
    /// Free bytes now (`None`: the query failed).
    pub live_free: Option<u64>,
    /// The honest label for this snapshot, if any.
    pub note: Option<Note>,
}

impl ViewData {
    /// The comparison for `to`, if there is one.
    pub fn comparison(&self, to: CompareTo) -> Option<&Comparison> {
        self.comparisons.iter().find(|c| c.to == to)
    }
}

/// A full path's key below `mount` (lowercase, no surrounding `\`), as
/// `ChangeRow::key` spells it.
pub fn relative_key(mount: &str, path: &str) -> String {
    let lower = path.to_lowercase();
    let m = mount.trim_end_matches('\\').to_lowercase();
    lower
        .strip_prefix(&m)
        .unwrap_or(&lower)
        .trim_matches('\\')
        .to_string()
}

/// Load `meta` from `store` and derive the view; `now_unix` dates the
/// files' tags (installer age).
pub fn load_view(
    store: &dyn SnapStore,
    meta: &SnapMeta,
    live_free: Option<u64>,
    note: Option<Note>,
    now_unix: i64,
) -> Result<ViewData, SnapError> {
    let snap = store.load(meta)?;
    let tags = classify_tree(&snap.tree, &snap.mount);
    let metas = store.list(&meta.volume_id);
    let mut comparisons = Vec::new();
    for to in COMPARE_CHOICES {
        let Some((base_meta, exact)) = pick_baseline(&metas, meta, to) else {
            continue;
        };
        let base = match store.load(&base_meta) {
            Ok(b) => b,
            Err(e) => {
                log::warn!(
                    "investigate: baseline {} unreadable: {e}",
                    base_meta.taken_unix
                );
                continue;
            }
        };
        let c = compare(&base, &snap, live_free, exact);
        comparisons.push(Comparison {
            to,
            rows: changes::rows(&c, &snap.tree, &tags),
            segments: changes::breakdown(&c),
            changes: c,
        });
    }
    let paths = snap.tree.paths();
    let keys: Vec<String> = paths.iter().map(|p| relative_key(&snap.mount, p)).collect();
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let series = series_many(store, &meta.volume_id, &key_refs, SERIES_DAYS);
    let kids = map::children(&snap.tree);
    let files = files::file_rows(&snap.tree, &tags, now_unix);
    Ok(ViewData {
        meta: meta.clone(),
        snap,
        tags,
        paths,
        keys,
        kids,
        files,
        comparisons,
        series,
        live_free,
        note,
    })
}

#[cfg(test)]
pub(crate) mod testdata {
    use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION, Snapshot};
    use drivecap_snap::tree::{DirEntry, DirFlags, FileEntry, VolumeTree};

    pub(crate) const VOL: &str = r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\";

    /// A snapshot of `dirs` (`name, parent, allocated`) and `files`
    /// (`path, allocated, modified`).
    pub(crate) fn snap(
        taken_unix: i64,
        reason: Reason,
        free: u64,
        dirs: &[(&str, Option<u32>, u64)],
        files: &[(&str, u64, i64)],
    ) -> Snapshot {
        Snapshot {
            version: SNAPSHOT_VERSION,
            volume_id: VOL.into(),
            mount: r"C:\".into(),
            taken_unix,
            reason,
            volume_total: 1 << 40,
            volume_free: free,
            tree: VolumeTree {
                dirs: dirs
                    .iter()
                    .enumerate()
                    .map(|(i, &(name, parent, allocated))| DirEntry {
                        id: i as u32,
                        parent,
                        name: name.into(),
                        allocated,
                        files: 1,
                        flags: DirFlags::default(),
                    })
                    .collect(),
                top_files: files
                    .iter()
                    .map(|&(path, allocated, modified_unix)| FileEntry {
                        path: path.into(),
                        allocated,
                        modified_unix,
                    })
                    .collect(),
                metadata_bytes: 10,
                other_users_bytes: 20,
                unresolved_bytes: 5,
                total_allocated: dirs.first().map_or(0, |d| d.2) + 35,
                bad_cluster_bytes: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testdata::{VOL, snap};
    use super::*;
    use drivecap_snap::snapshot::Reason;
    use drivecap_snap::store::test_mocks::MemStore;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    #[test]
    fn relative_keys_match_compare() {
        assert_eq!(relative_key(r"C:\", r"C:\"), "");
        assert_eq!(relative_key(r"C:\", r"C:\Users\Slain"), r"users\slain");
        assert_eq!(relative_key(r"C:\dev\", r"C:\dev\Rust"), "rust");
    }

    #[test]
    fn load_view_compares_each_choice_and_loads_series() {
        let store = MemStore::new();
        let tree = |users: u64| [("C:\\", None, 100 + users), ("Users", Some(0), users)];
        store
            .save(&snap(NOW - 2 * DAY, Reason::Daily, 900, &tree(10), &[]))
            .unwrap();
        store
            .save(&snap(NOW - DAY / 2, Reason::Warning, 880, &tree(30), &[]))
            .unwrap();
        store
            .save(&snap(NOW, Reason::Request, 850, &tree(60), &[]))
            .unwrap();
        let latest = store.list(VOL).pop().unwrap();
        let v = load_view(&store, &latest, Some(840), None, NOW).unwrap();
        let w = v.comparison(CompareTo::LastWarning).unwrap();
        assert!(w.changes.baseline_exact);
        assert_eq!(w.changes.baseline_taken_unix, NOW - DAY / 2);
        assert_eq!(w.changes.free_delta, 840 - 880, "live free is used");
        assert_eq!(w.rows[0].change.path, r"C:\Users");
        let y = v.comparison(CompareTo::Yesterday).unwrap();
        assert_eq!(y.changes.baseline_taken_unix, NOW - 2 * DAY);
        assert!(
            !v.comparison(CompareTo::LastWeek)
                .unwrap()
                .changes
                .baseline_exact
        );
        assert_eq!(v.series["users"].len(), 3, "one point per day");
        assert_eq!(v.series[""].last(), Some(&(NOW, 160)));
    }

    #[test]
    fn a_single_snapshot_has_no_comparison() {
        let store = MemStore::new();
        store
            .save(&snap(
                NOW,
                Reason::Request,
                850,
                &[("C:\\", None, 100)],
                &[],
            ))
            .unwrap();
        let latest = store.list(VOL).pop().unwrap();
        let v = load_view(&store, &latest, None, None, NOW).unwrap();
        assert!(v.comparisons.is_empty());
    }
}
