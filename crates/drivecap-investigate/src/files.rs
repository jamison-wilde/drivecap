//! The Files view's pure model (spec §5.3, view 3): the largest files
//! with their modified age and category/safety tag, optionally grouped by
//! file type or category. Drawn by `ui::files`.

use drivecap_snap::classify::{Category, Safety, TreeTags, classify_file_in_tree};
use drivecap_snap::tree::VolumeTree;

use crate::tags::{Chip, category_name, chip};

const DAY: i64 = 86_400;
/// 1980-01-02: earlier modified times are the DOS/zip zero date that
/// unpackers write, not real ones, and read as unknown.
pub const KNOWN_TIME_FLOOR: i64 = 315_619_200;

/// How the table is grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    /// One flat list.
    None,
    /// By extension.
    Type,
    /// By cleanup category.
    Category,
}

/// One file row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    /// Full path.
    pub path: String,
    /// Allocated bytes.
    pub size: u64,
    /// Last modified, Unix seconds (0 unknown).
    pub modified_unix: i64,
    /// Category and safety (`classify_file_in_tree`).
    pub tag: (Category, Option<Safety>),
    /// Its chip.
    pub chip: Option<Chip>,
}

/// A group: header text, total, and its rows (indices, largest first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// `".vhdx"`, `"VM disk"`; empty for [`GroupBy::None`].
    pub title: String,
    /// Σ sizes.
    pub total: u64,
    /// Indices into the rows.
    pub rows: Vec<usize>,
}

/// A file's modified age: `"today"` (under a day, or in the future),
/// `"2 d"`, `"3 wk"` (from 14 days), `"3 mo"` (from 60 days), `"2 yr"`
/// (from 365 days); `"—"` when unknown (before [`KNOWN_TIME_FLOOR`]).
pub fn age(modified_unix: i64, now_unix: i64) -> String {
    if modified_unix < KNOWN_TIME_FLOOR {
        return "—".into();
    }
    match (now_unix - modified_unix).div_euclid(DAY) {
        d if d < 1 => "today".into(),
        d if d < 14 => format!("{d} d"),
        d if d < 60 => format!("{} wk", d / 7),
        d if d < 365 => format!("{} mo", d / 30),
        d => format!("{} yr", d / 365),
    }
}

/// The rows for `tree`'s largest files, tagged with `tags` at `now_unix`.
pub fn file_rows(tree: &VolumeTree, tags: &TreeTags, now_unix: i64) -> Vec<FileRow> {
    tree.top_files
        .iter()
        .map(|f| {
            let tag = classify_file_in_tree(tags, &f.path, f.modified_unix, now_unix);
            FileRow {
                path: f.path.clone(),
                size: f.allocated,
                modified_unix: f.modified_unix,
                tag,
                chip: chip(tag),
            }
        })
        .collect()
}

/// A file's type: its lowercase extension (`".vhdx"`), or
/// `"(no extension)"`.
pub fn file_type(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            format!(".{}", ext.to_lowercase())
        }
        _ => "(no extension)".into(),
    }
}

/// Group `rows`: groups largest total first, rows keep their order.
pub fn group(rows: &[FileRow], by: GroupBy) -> Vec<Group> {
    let key = |r: &FileRow| match by {
        GroupBy::None => String::new(),
        GroupBy::Type => file_type(&r.path),
        GroupBy::Category => match r.tag.0 {
            Category::System => "system".into(),
            Category::Other => "other".into(),
            c => category_name(c).unwrap_or("other").into(),
        },
    };
    let mut groups: Vec<Group> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let title = key(r);
        match groups.iter_mut().find(|g| g.title == title) {
            Some(g) => {
                g.total += r.size;
                g.rows.push(i);
            }
            None => groups.push(Group {
                title,
                total: r.size,
                rows: vec![i],
            }),
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.total));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::testdata::snap;
    use drivecap_snap::classify::classify_tree;
    use drivecap_snap::snapshot::Reason;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn age_text() {
        assert_eq!(age(NOW - 3_600, NOW), "today");
        assert_eq!(age(NOW + 3_600, NOW), "today", "future clock skew");
        assert_eq!(age(NOW - 2 * DAY, NOW), "2 d");
        assert_eq!(age(NOW - 13 * DAY, NOW), "13 d");
        assert_eq!(age(NOW - 21 * DAY, NOW), "3 wk");
        assert_eq!(age(NOW - 95 * DAY, NOW), "3 mo");
        assert_eq!(age(NOW - 800 * DAY, NOW), "2 yr");
        assert_eq!(age(0, NOW), "\u{2014}", "unknown");
        assert_eq!(age(315_532_800 - 1, NOW), "\u{2014}", "before 1980");
        assert_eq!(age(315_532_800, NOW), "\u{2014}", "DOS zero date, UTC");
        assert_eq!(
            age(315_532_800 + 18_000, NOW),
            "\u{2014}",
            "DOS zero date at local midnight west of UTC"
        );
        assert_eq!(age(315_619_200, NOW), "47 yr", "1980-01-02 is real");
    }

    fn rows() -> Vec<FileRow> {
        let s = snap(
            NOW,
            Reason::Daily,
            0,
            &[("C:\\", None, 100), ("Users", Some(0), 90)],
            &[
                (r"C:\Users\me\wsl\ext4.vhdx", 40, NOW),
                (r"C:\hiberfil.sys", 14, NOW),
                (r"C:\Users\me\vm\rootfs.VHDX", 8, NOW - DAY),
                (r"C:\Users\me\Downloads\ubuntu.iso", 6, NOW - 40 * DAY),
                (r"C:\Users\me\Downloads\notes", 2, NOW - DAY),
            ],
        );
        let tags = classify_tree(&s.tree, &s.mount);
        file_rows(&s.tree, &tags, NOW)
    }

    #[test]
    fn group_by_type_totals() {
        let r = rows();
        assert_eq!(file_type(r"C:\a\b.VHDX"), ".vhdx");
        assert_eq!(file_type(r"C:\a.b\notes"), "(no extension)");
        let g = group(&r, GroupBy::Type);
        let summary: Vec<(&str, u64, usize)> = g
            .iter()
            .map(|g| (g.title.as_str(), g.total, g.rows.len()))
            .collect();
        assert_eq!(
            summary,
            [
                (".vhdx", 48, 2),
                (".sys", 14, 1),
                (".iso", 6, 1),
                ("(no extension)", 2, 1)
            ]
        );
        let flat = group(&r, GroupBy::None);
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].rows, [0, 1, 2, 3, 4]);
        assert_eq!(flat[0].total, 70);
    }

    #[test]
    fn group_by_category_uses_classify() {
        let r = rows();
        assert_eq!(r[0].tag, (Category::VmDisk, Some(Safety::System)));
        assert_eq!(r[3].tag, (Category::Installer, Some(Safety::LikelySafe)));
        assert_eq!(
            r[3].chip.as_ref().map(|c| c.text.as_str()),
            Some("likely safe \u{b7} installer")
        );
        let g = group(&r, GroupBy::Category);
        let titles: Vec<(&str, u64)> = g.iter().map(|g| (g.title.as_str(), g.total)).collect();
        assert_eq!(
            titles,
            [
                ("VM disk", 48),
                ("system", 14),
                ("installer", 6),
                ("downloads", 2)
            ]
        );
    }
}
