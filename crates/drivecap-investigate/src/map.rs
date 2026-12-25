//! The Map view's pure model (spec §5.3, view 2): the boxes at a zoom
//! level, the zoom stack and its breadcrumb, the size-tree rows, and the
//! "unchanged 30 days" rule. Drawn by `ui::map`.
//!
//! At the top level the drive's used space is the root folder's boxes
//! plus three grey boxes outside the root — other users, NTFS metadata,
//! unresolved — which together reach the tree's `total_allocated`.

use std::collections::HashSet;

use drivecap_snap::tree::VolumeTree;

/// Box id of a folder's own files and pruned subfolders.
pub const REMAINDER_ID: u32 = u32::MAX;
/// Box id of other users' profiles.
pub const OTHER_USERS_ID: u32 = u32::MAX - 1;
/// Box id of NTFS metadata.
pub const METADATA_ID: u32 = u32::MAX - 2;
/// Box id of records that could not be placed.
pub const UNRESOLVED_ID: u32 = u32::MAX - 3;
/// Box id of used space no file record accounts for.
pub const NOT_IN_SNAPSHOT_ID: u32 = u32::MAX - 4;

/// Series span (days) needed before a folder can be called unchanged.
pub const UNCHANGED_DAYS: i64 = 29;
/// Largest relative change still "unchanged".
pub const UNCHANGED_FRACTION: f64 = 0.01;

/// What a box stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxKind {
    /// A kept folder; `zoomable` = it has kept subfolders.
    Folder {
        /// Clicking zooms in.
        zoomable: bool,
    },
    /// The level folder's own files and small subfolders.
    Remainder,
    /// Outside the root (grey, no path).
    Outside,
}

/// One treemap box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapBox {
    /// Folder id, or one of the `*_ID` constants.
    pub id: u32,
    /// Label.
    pub label: String,
    /// Allocated bytes.
    pub size: u64,
    /// What it is.
    pub kind: BoxKind,
}

/// Each folder's kept subfolders, largest first, indexed by id.
pub fn children(tree: &VolumeTree) -> Vec<Vec<u32>> {
    let mut out: Vec<Vec<u32>> = vec![Vec::new(); tree.dirs.len()];
    for (i, d) in tree.dirs.iter().enumerate() {
        if let Some(p) = d.parent.and_then(|p| out.get_mut(p as usize)) {
            p.push(i as u32);
        }
    }
    for list in &mut out {
        list.sort_by_key(|&id| std::cmp::Reverse(tree.dirs[id as usize].allocated));
    }
    out
}

/// The boxes of folder `dir` (with `kids = children(tree)`): its kept
/// subfolders, its remainder, and at the root the three outside boxes plus,
/// when the volume's `used` bytes exceed the tree's total by more than
/// 1 %, a "not in snapshot" box for the difference (space no file record
/// accounts for, or written after the snapshot's MFT read).
pub fn level(tree: &VolumeTree, kids: &[Vec<u32>], dir: u32, used: u64) -> Vec<MapBox> {
    let Some(d) = tree.dirs.get(dir as usize) else {
        return Vec::new();
    };
    let none = Vec::new();
    let my_kids = kids.get(dir as usize).unwrap_or(&none);
    let mut out: Vec<MapBox> = my_kids
        .iter()
        .map(|&id| {
            let c = &tree.dirs[id as usize];
            MapBox {
                id,
                label: c.name.clone(),
                size: c.allocated,
                kind: BoxKind::Folder {
                    zoomable: kids.get(id as usize).is_some_and(|k| !k.is_empty()),
                },
            }
        })
        .collect();
    let in_kids: u64 = out.iter().map(|b| b.size).sum();
    out.push(MapBox {
        id: REMAINDER_ID,
        label: "files and small folders".into(),
        size: d.allocated.saturating_sub(in_kids),
        kind: BoxKind::Remainder,
    });
    if dir == 0 {
        for (id, label, size) in [
            (OTHER_USERS_ID, "Other users", tree.other_users_bytes),
            (METADATA_ID, "NTFS metadata", tree.metadata_bytes),
            (UNRESOLVED_ID, "unresolved", tree.unresolved_bytes),
        ] {
            out.push(MapBox {
                id,
                label: label.into(),
                size,
                kind: BoxKind::Outside,
            });
        }
        let gap = used.saturating_sub(tree.total_allocated);
        if u128::from(gap) * 100 > u128::from(used) {
            out.push(MapBox {
                id: NOT_IN_SNAPSHOT_ID,
                label: "not in snapshot".into(),
                size: gap,
                kind: BoxKind::Outside,
            });
        }
    }
    out
}

/// A volume's used bytes: total − free.
pub fn volume_used(total: u64, free: u64) -> u64 {
    total.saturating_sub(free)
}

/// The zoom stack: folder ids from the root to the shown folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zoom {
    stack: Vec<u32>,
}

impl Default for Zoom {
    fn default() -> Self {
        Zoom { stack: vec![0] }
    }
}

impl Zoom {
    /// The shown folder.
    pub fn current(&self) -> u32 {
        self.stack.last().copied().unwrap_or(0)
    }

    /// Zoom into `id` when it is a child with kept subfolders; whether it
    /// did.
    pub fn zoom_into(&mut self, kids: &[Vec<u32>], id: u32) -> bool {
        let here = kids.get(self.current() as usize);
        let child = here.is_some_and(|k| k.contains(&id));
        let deeper = kids.get(id as usize).is_some_and(|k| !k.is_empty());
        if child && deeper {
            self.stack.push(id);
        }
        child && deeper
    }

    /// Go back up to breadcrumb `depth` (0 = the root); the folder just
    /// below it that was left, if any.
    pub fn back_to(&mut self, depth: usize) -> Option<u32> {
        let left = self.stack.get(depth + 1).copied();
        self.stack.truncate(depth + 1);
        left
    }

    /// Breadcrumb names, root first.
    pub fn crumbs(&self, tree: &VolumeTree) -> Vec<String> {
        self.stack
            .iter()
            .filter_map(|&id| tree.dirs.get(id as usize).map(|d| d.name.clone()))
            .collect()
    }
}

/// The Map view's navigation: the zoom stack (whose top is the root of
/// both the treemap and the size tree), the size tree's open folders, the
/// selected folder, and a one-shot request to scroll the size tree.
///
/// A single click on a box selects it ([`MapNav::select`]); a double
/// click drills in ([`MapNav::drill`]). Neither waits for the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapNav {
    zoom: Zoom,
    expanded: HashSet<u32>,
    selected: Option<u32>,
    scroll_to: Option<u32>,
}

impl Default for MapNav {
    fn default() -> Self {
        MapNav {
            zoom: Zoom::default(),
            expanded: HashSet::from([0]),
            selected: None,
            scroll_to: None,
        }
    }
}

impl MapNav {
    /// The shown folder: the treemap's and the size tree's root.
    pub fn root(&self) -> u32 {
        self.zoom.current()
    }

    /// The selected folder.
    pub fn selected(&self) -> Option<u32> {
        self.selected
    }

    /// Whether `id` is open in the size tree.
    pub fn is_expanded(&self, id: u32) -> bool {
        self.expanded.contains(&id)
    }

    /// Open or close `id` in the size tree.
    pub fn toggle(&mut self, id: u32) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
    }

    /// Select `id` (a box at the root) and scroll the size tree to its row,
    /// opening the root so the row is shown.
    pub fn select(&mut self, id: u32) {
        self.expanded.insert(self.root());
        self.selected = Some(id);
        self.scroll_to = Some(id);
    }

    /// Drill into `id` (with `kids = children(tree)`): it becomes the root,
    /// open, scrolled to; whether it did (see [`Zoom::zoom_into`]).
    pub fn drill(&mut self, kids: &[Vec<u32>], id: u32) -> bool {
        let did = self.zoom.zoom_into(kids, id);
        if did {
            self.expanded.insert(id);
            self.selected = None;
            self.scroll_to = Some(id);
        }
        did
    }

    /// Go back up to breadcrumb `depth`, selecting the folder left there.
    pub fn back_to(&mut self, depth: usize) {
        if let Some(left) = self.zoom.back_to(depth) {
            self.select(left);
        }
    }

    /// Breadcrumb names, root first.
    pub fn crumbs(&self, tree: &VolumeTree) -> Vec<String> {
        self.zoom.crumbs(tree)
    }

    /// The size tree's visible rows.
    pub fn rows(&self, kids: &[Vec<u32>]) -> Vec<TreeRow> {
        tree_rows(kids, self.root(), &self.expanded)
    }

    /// The pending scroll target, once.
    pub fn take_scroll(&mut self) -> Option<u32> {
        self.scroll_to.take()
    }
}

/// One size-tree row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRow {
    /// Folder id.
    pub id: u32,
    /// Indent level (root = 0).
    pub depth: usize,
    /// It has kept subfolders (shows ▸ / ▾).
    pub expandable: bool,
}

/// The visible size-tree rows under `root`: `root`, and the children
/// (largest first) of every expanded folder.
pub fn tree_rows(kids: &[Vec<u32>], root: u32, expanded: &HashSet<u32>) -> Vec<TreeRow> {
    let mut out = Vec::new();
    if kids.get(root as usize).is_none() {
        return out;
    }
    // Depth-first, children pushed in reverse so the largest comes first.
    let mut stack = vec![(root, 0usize)];
    while let Some((id, depth)) = stack.pop() {
        let mine = kids.get(id as usize).map_or(&[][..], Vec::as_slice);
        out.push(TreeRow {
            id,
            depth,
            expandable: !mine.is_empty(),
        });
        if expanded.contains(&id) {
            stack.extend(mine.iter().rev().map(|&c| (c, depth + 1)));
        }
    }
    out
}

/// Whether a folder's `series` (`(taken_unix, bytes)`, oldest first)
/// covers at least [`UNCHANGED_DAYS`] and never moved more than
/// [`UNCHANGED_FRACTION`] of its largest size.
pub fn unchanged_30_days(series: &[(i64, u64)]) -> bool {
    let (Some(first), Some(last)) = (series.first(), series.last()) else {
        return false;
    };
    if last.0 - first.0 < UNCHANGED_DAYS * 86_400 {
        return false;
    }
    let lo = series.iter().map(|p| p.1).min().unwrap_or(0);
    let hi = series.iter().map(|p| p.1).max().unwrap_or(0);
    hi > 0 && ((hi - lo) as f64) < hi as f64 * UNCHANGED_FRACTION
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::testdata::snap;
    use drivecap_snap::snapshot::Reason;

    const DAY: i64 = 86_400;

    /// root 100: a 60 (a1 40, a2 10), b 25.
    fn tree() -> VolumeTree {
        snap(
            0,
            Reason::Daily,
            0,
            &[
                ("C:\\", None, 100),
                ("a", Some(0), 60),
                ("b", Some(0), 25),
                ("a2", Some(1), 10),
                ("a1", Some(1), 40),
            ],
            &[],
        )
        .tree
    }

    #[test]
    fn root_level_has_remainder_and_outside_boxes() {
        let t = tree();
        let k = children(&t);
        assert_eq!(k[1], vec![4, 3], "largest first");
        let boxes = level(&t, &k, 0, t.total_allocated + 1);
        let ids: Vec<u32> = boxes.iter().map(|b| b.id).collect();
        assert_eq!(
            ids,
            [
                1,
                2,
                REMAINDER_ID,
                OTHER_USERS_ID,
                METADATA_ID,
                UNRESOLVED_ID
            ]
        );
        assert_eq!(boxes[2].size, 15);
        assert_eq!(boxes[0].kind, BoxKind::Folder { zoomable: true });
        assert_eq!(boxes[1].kind, BoxKind::Folder { zoomable: false });
        let sum: u64 = boxes.iter().map(|b| b.size).sum();
        assert_eq!(sum, t.total_allocated, "within 1 %: no gap box");
        let inner = level(&t, &k, 1, 1_000);
        assert!(inner.iter().all(|b| b.kind != BoxKind::Outside));
        assert_eq!(inner.iter().map(|b| b.size).sum::<u64>(), 60);
    }

    #[test]
    fn root_level_shows_used_space_missing_from_the_snapshot() {
        let t = tree();
        let k = children(&t);
        let used = t.total_allocated + 65;
        let boxes = level(&t, &k, 0, used);
        let gap = boxes.last().unwrap();
        assert_eq!(gap.id, NOT_IN_SNAPSHOT_ID);
        assert_eq!(gap.kind, BoxKind::Outside);
        assert_eq!(gap.size, 65);
        assert_eq!(
            boxes.iter().map(|b| b.size).sum::<u64>(),
            used,
            "reaches used"
        );
        let under = level(&t, &k, 0, t.total_allocated / 2);
        assert!(
            under.iter().all(|b| b.id != NOT_IN_SNAPSHOT_ID),
            "snapshot over used"
        );
        assert!(
            boxes[..boxes.len() - 1]
                .iter()
                .all(|b| b.id != NOT_IN_SNAPSHOT_ID)
        );
    }

    #[test]
    fn map_used_is_volume_total_minus_free() {
        assert_eq!(volume_used(1_000, 240), 760);
        assert_eq!(volume_used(100, 200), 0, "never negative");
    }

    #[test]
    fn zoom_stack_and_crumbs() {
        let t = tree();
        let k = children(&t);
        let mut z = Zoom::default();
        assert!(!z.zoom_into(&k, 2), "b has no kept subfolders");
        assert!(!z.zoom_into(&k, 4), "not a child of the shown folder");
        assert!(z.zoom_into(&k, 1));
        assert_eq!(z.current(), 1);
        assert_eq!(z.crumbs(&t), ["C:\\", "a"]);
        z.back_to(0);
        assert_eq!(z.current(), 0);
    }

    #[test]
    fn tree_rows_follow_expansion() {
        let k = children(&tree());
        let rows = tree_rows(&k, 0, &HashSet::from([0]));
        let ids: Vec<(u32, usize)> = rows.iter().map(|r| (r.id, r.depth)).collect();
        assert_eq!(ids, [(0, 0), (1, 1), (2, 1)]);
        let rows = tree_rows(&k, 0, &HashSet::from([0, 1]));
        let ids: Vec<u32> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids, [0, 1, 4, 3, 2]);
        assert!(rows[1].expandable && !rows[2].expandable);
        let rows = tree_rows(&k, 1, &HashSet::from([0, 1]));
        let ids: Vec<(u32, usize)> = rows.iter().map(|r| (r.id, r.depth)).collect();
        assert_eq!(ids, [(1, 0), (4, 1), (3, 1)], "rooted at a");
        assert!(tree_rows(&k, 99, &HashSet::new()).is_empty());
    }

    #[test]
    fn single_click_selects_and_scrolls_without_zooming() {
        let mut n = MapNav::default();
        n.toggle(0);
        assert!(!n.is_expanded(0), "the user closed the root");
        n.select(2);
        assert_eq!(n.root(), 0, "no zoom");
        assert_eq!(n.selected(), Some(2));
        assert!(n.is_expanded(0), "the root reopens so the row shows");
        assert_eq!(n.take_scroll(), Some(2));
        assert_eq!(n.take_scroll(), None, "one-shot");
    }

    #[test]
    fn double_click_drills_in_and_roots_the_size_tree() {
        let t = tree();
        let k = children(&t);
        let mut n = MapNav::default();
        n.select(1);
        assert!(n.drill(&k, 1));
        assert_eq!(n.root(), 1);
        assert_eq!(n.selected(), None);
        assert_eq!(n.crumbs(&t), ["C:\\", "a"]);
        let ids: Vec<(u32, usize)> = n.rows(&k).iter().map(|r| (r.id, r.depth)).collect();
        assert_eq!(ids, [(1, 0), (4, 1), (3, 1)], "tree rooted at a, open");
        assert_eq!(n.take_scroll(), Some(1), "back to the top");
        assert!(!n.drill(&k, 2), "b is not a child of a");
        assert!(!n.drill(&k, 4), "a1 has no kept subfolders");
        assert_eq!(n.root(), 1);
    }

    #[test]
    fn breadcrumb_back_selects_the_folder_left() {
        let t = tree();
        let k = children(&t);
        let mut n = MapNav::default();
        assert!(n.drill(&k, 1));
        n.take_scroll();
        n.back_to(0);
        assert_eq!(n.root(), 0);
        assert_eq!(n.selected(), Some(1));
        assert_eq!(n.take_scroll(), Some(1));
        assert_eq!(n.crumbs(&t), ["C:\\"]);
        n.back_to(0);
        assert_eq!(n.selected(), Some(1), "already at the root: unchanged");
    }

    #[test]
    fn unchanged_30_days_tag() {
        let flat: Vec<(i64, u64)> = (0..30).map(|d| (d * DAY, 1_000 + (d as u64 % 3))).collect();
        assert!(unchanged_30_days(&flat));
        assert!(!unchanged_30_days(&flat[..10]), "history too short");
        let mut grew = flat.clone();
        grew[20].1 = 1_050;
        assert!(!unchanged_30_days(&grew), "5 % change");
        assert!(!unchanged_30_days(&[]));
    }
}
