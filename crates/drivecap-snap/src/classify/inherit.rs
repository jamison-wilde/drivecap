//! Tag inheritance over a snapshot tree.
//!
//! [`classify_tree`] tags every kept folder: its own rule when one applies,
//! else its parent's tag (so `target\debug` is build output and a
//! worktree's `src` is check first). A folder under a Downloads, worktree
//! or Recycle Bin ancestor is never tagged safer than that ancestor by its
//! own rule, except build output beside a project marker (a worktree's
//! `target` stays likely safe, spec §5.4).
//!
//! [`classify_file_in_tree`] tags a file: the file-specific rules (system
//! files, VM disks and snapshots, old installers in Downloads) win;
//! otherwise the stricter of its own location rule and its nearest kept
//! folder's tag, so inheritance only ever adds caution.

use std::collections::HashMap;

use super::{
    Category, DirInput, Safety, classify_dir, classify_location, components, file_specific,
};
use crate::tree::VolumeTree;

/// A tag: category plus optional safety.
type Tag = (Category, Option<Safety>);

/// Every kept folder's tag, plus a path index for file lookups.
#[derive(Debug, Clone)]
pub struct TreeTags {
    root: String,
    tags: Vec<Tag>,
    /// Lowercase full path without a trailing `\` → folder id.
    index: HashMap<String, usize>,
}

impl TreeTags {
    /// The tag of folder `id` (`Other`, no tag, when out of range).
    pub fn dir(&self, id: u32) -> Tag {
        self.tags
            .get(id as usize)
            .copied()
            .unwrap_or((Category::Other, None))
    }
}

/// Tag every folder of `tree`, mounted at `root`.
pub fn classify_tree(tree: &VolumeTree, root: &str) -> TreeTags {
    let paths = tree.paths();
    let mut tags: Vec<Tag> = Vec::with_capacity(tree.dirs.len());
    for (d, path) in tree.dirs.iter().zip(&paths) {
        let parent = d
            .parent
            .and_then(|p| Some((tags.get(p as usize)?, tree.dirs.get(p as usize)?)));
        let own = classify_dir(&DirInput {
            root,
            path,
            flags: d.flags,
            parent_flags: parent.map(|(_, pd)| pd.flags).unwrap_or_default(),
        });
        tags.push(match parent {
            Some((&inherited, _)) => combine_dir(own, inherited),
            None => own,
        });
    }
    let index = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (path_key(p), i))
        .collect();
    TreeTags {
        root: root.to_string(),
        tags,
        index,
    }
}

/// Tag a file of the tree by its full path and modified time.
pub fn classify_file_in_tree(
    tags: &TreeTags,
    path: &str,
    modified_unix: i64,
    now_unix: i64,
) -> Tag {
    let c = components(&tags.root, path);
    let Some((_, parent)) = c.split_last() else {
        return (Category::Other, None);
    };
    if let Some(t) = file_specific(&c, modified_unix, now_unix) {
        return t;
    }
    let own = classify_location(parent);
    match nearest_kept(tags, path) {
        Some(inherited) => stricter(own, inherited),
        None => own,
    }
}

/// Ancestors whose contents are never tagged safer than themselves.
fn is_guarding(c: Category) -> bool {
    matches!(
        c,
        Category::Downloads
            | Category::Worktree
            | Category::OrphanedWorktree
            | Category::RecycleBin
    )
}

fn rank(s: Option<Safety>) -> u8 {
    match s {
        None => 0,
        Some(Safety::LikelySafe) => 1,
        Some(Safety::CheckFirst) => 2,
        Some(Safety::System) => 3,
    }
}

/// A folder's tag from its own rule and its parent's tag.
fn combine_dir(own: Tag, parent: Tag) -> Tag {
    if own.0 == Category::Other {
        return parent;
    }
    let safer = rank(own.1) < rank(parent.1);
    if safer && is_guarding(parent.0) && own.0 != Category::BuildOutput {
        return parent;
    }
    own
}

/// The more cautious of two tags (a tag beats none; ties keep `own`).
fn stricter(own: Tag, inherited: Tag) -> Tag {
    match (own.1, inherited.1) {
        (None, _) => inherited,
        (_, None) => own,
        _ if rank(inherited.1) > rank(own.1) => inherited,
        _ => own,
    }
}

/// Index key: lowercase, no trailing separator (`C:\` → `c:`).
fn path_key(p: &str) -> String {
    p.trim_end_matches(['\\', '/']).to_lowercase()
}

/// The tag of the deepest kept folder containing `path`.
fn nearest_kept(tags: &TreeTags, path: &str) -> Option<Tag> {
    let mut key = path_key(path);
    while let Some((up, _)) = key.rsplit_once(['\\', '/']) {
        key.truncate(up.len());
        if let Some(&i) = tags.index.get(&key) {
            return tags.tags.get(i).copied();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{DirEntry, DirFlags};

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;
    const SAFE: Option<Safety> = Some(Safety::LikelySafe);
    const CHECK: Option<Safety> = Some(Safety::CheckFirst);
    const SYS: Option<Safety> = Some(Safety::System);
    const MARKER: DirFlags = DirFlags {
        has_git_file: false,
        has_git_dir: false,
        under_worktrees_dir: false,
        has_project_marker: true,
    };
    const WORKTREE: DirFlags = DirFlags {
        has_git_file: true,
        has_git_dir: false,
        under_worktrees_dir: true,
        has_project_marker: true,
    };

    /// `(name, parent, flags)`, parents first; the root is the mount.
    fn tree(dirs: &[(&str, Option<u32>, DirFlags)]) -> VolumeTree {
        VolumeTree {
            dirs: dirs
                .iter()
                .enumerate()
                .map(|(i, &(name, parent, flags))| DirEntry {
                    id: i as u32,
                    parent,
                    name: name.into(),
                    allocated: 0,
                    files: 0,
                    flags,
                })
                .collect(),
            ..VolumeTree::default()
        }
    }

    fn sample() -> VolumeTree {
        let none = DirFlags::default();
        tree(&[
            (r"C:\", None, none),             // 0
            ("dev", Some(0), none),           // 1
            ("proj", Some(1), MARKER),        // 2
            ("target", Some(2), none),        // 3
            ("debug", Some(3), none),         // 4
            (".worktrees", Some(2), none),    // 5
            ("feat", Some(5), WORKTREE),      // 6
            ("target", Some(6), none),        // 7
            ("src", Some(6), none),           // 8
            ("AppData", Some(6), none),       // 9
            ("Local", Some(9), none),         // 10
            ("Temp", Some(10), none),         // 11
            ("Users", Some(0), none),         // 12
            ("me", Some(12), none),           // 13
            ("Downloads", Some(13), none),    // 14
            ("app", Some(14), MARKER),        // 15
            ("node_modules", Some(15), none), // 16
            ("AppData", Some(13), none),      // 17
            ("Local", Some(17), none),        // 18
            ("$Recycle.Bin", Some(0), none),  // 19
            ("$R1", Some(19), MARKER),        // 20
            ("target", Some(20), none),       // 21
        ])
    }

    fn tags() -> TreeTags {
        classify_tree(&sample(), r"C:\")
    }

    fn file(path: &str) -> Tag {
        classify_file_in_tree(&tags(), path, NOW - DAY, NOW)
    }

    #[test]
    fn folders_without_their_own_rule_inherit_the_nearest_tag() {
        let t = tags();
        assert_eq!(t.dir(3), (Category::BuildOutput, SAFE), "proj\\target");
        assert_eq!(
            t.dir(4),
            (Category::BuildOutput, SAFE),
            "target\\debug inherits"
        );
        assert_eq!(t.dir(6), (Category::Worktree, CHECK));
        assert_eq!(
            t.dir(8),
            (Category::Worktree, CHECK),
            "worktree\\src inherits"
        );
        assert_eq!(
            t.dir(7),
            (Category::BuildOutput, SAFE),
            "a worktree's target stays safe"
        );
        assert_eq!(t.dir(1), (Category::Other, None));
        assert_eq!(t.dir(99), (Category::Other, None));
    }

    #[test]
    fn file_inherits_its_nearest_kept_folder() {
        assert_eq!(
            file(r"C:\dev\proj\target\debug\app.pdb"),
            (Category::BuildOutput, SAFE)
        );
        assert_eq!(
            file(r"C:\dev\proj\target\debug\deps\untracked\x.rlib"),
            (Category::BuildOutput, SAFE),
            "pruned folders resolve to the deepest kept one"
        );
        assert_eq!(
            file(r"C:\dev\proj\.worktrees\feat\src\main.rs"),
            (Category::Worktree, CHECK)
        );
        assert_eq!(file(r"C:\dev\notes.txt"), (Category::Other, None));
        assert_eq!(file(r"C:\top.bin"), (Category::Other, None));
    }

    #[test]
    fn own_location_applies_when_the_kept_ancestor_is_untagged() {
        assert_eq!(
            file(r"C:\Users\me\AppData\Local\Temp\x\big.tmp"),
            (Category::Temp, SAFE),
            "Temp itself was pruned"
        );
    }

    #[test]
    fn file_specific_rules_win_over_the_folder_tag() {
        assert_eq!(
            file(r"C:\dev\proj\target\disk.vhdx"),
            (Category::VmDisk, SYS)
        );
        assert_eq!(
            file(r"C:\dev\proj\.worktrees\feat\vm.avhdx"),
            (Category::VmSnapshot, CHECK)
        );
        assert_eq!(file(r"C:\pagefile.sys"), (Category::System, SYS));
        let iso = r"C:\Users\me\Downloads\ubuntu.iso";
        assert_eq!(
            classify_file_in_tree(&tags(), iso, NOW - 31 * DAY, NOW),
            (Category::Installer, SAFE)
        );
        assert_eq!(
            classify_file_in_tree(&tags(), iso, NOW - 29 * DAY, NOW),
            (Category::Downloads, CHECK)
        );
    }

    #[test]
    fn inheritance_never_makes_downloads_worktree_or_bin_contents_safer() {
        let t = tags();
        assert_eq!(
            t.dir(11),
            (Category::Worktree, CHECK),
            "Temp inside a worktree"
        );
        assert_eq!(
            file(r"C:\dev\proj\.worktrees\feat\AppData\Local\Temp\x.tmp"),
            (Category::Worktree, CHECK)
        );
        assert_eq!(
            t.dir(16),
            (Category::Downloads, CHECK),
            "node_modules in Downloads"
        );
        assert_eq!(
            file(r"C:\Users\me\Downloads\app\node_modules\x\index.js"),
            (Category::Downloads, CHECK)
        );
        assert_eq!(t.dir(21), (Category::RecycleBin, CHECK));
        assert_eq!(
            file(r"C:\$Recycle.Bin\$R1\target\debug\app.exe"),
            (Category::RecycleBin, CHECK)
        );
    }

    #[test]
    fn folder_mounted_volume() {
        let t = tree(&[
            (r"C:\dev\", None, DirFlags::default()),
            ("proj", Some(0), MARKER),
            ("target", Some(1), DirFlags::default()),
        ]);
        let tags = classify_tree(&t, r"C:\dev\");
        assert_eq!(tags.dir(2), (Category::BuildOutput, SAFE));
        assert_eq!(
            classify_file_in_tree(&tags, r"C:\dev\proj\target\a.o", NOW, NOW),
            (Category::BuildOutput, SAFE)
        );
    }
}
