//! Safety-tag chips: the text and colour class every view shows beside a
//! folder or file (spec §5.4). Pure; the classification itself is
//! `drivecap_snap::classify`.

use drivecap_snap::classify::{Category, Safety, label};

/// A chip: what it says and which of the three colours it gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// `"check first · worktree"`, `"VM disk · won't shrink by itself"`.
    pub text: String,
    /// Colour class.
    pub safety: Safety,
}

/// A category's short name, `None` where the safety label says it all.
pub fn category_name(c: Category) -> Option<&'static str> {
    Some(match c {
        Category::BuildOutput => "build output",
        Category::PackageCache => "package cache",
        Category::Temp => "temp",
        Category::CrashDumps => "crash dumps",
        Category::Installer => "installer",
        Category::Downloads => "downloads",
        Category::RecycleBin => "recycle bin",
        Category::Worktree => "worktree",
        Category::OrphanedWorktree => "looks orphaned \u{2014} no git link",
        Category::Emulator => "emulator",
        Category::VmDisk => "VM disk",
        Category::VmSnapshot => "VM snapshot",
        Category::System | Category::Other => return None,
    })
}

/// The chip for a classified item; `None` when untagged (never "safe" by
/// default).
pub fn chip(tag: (Category, Option<Safety>)) -> Option<Chip> {
    let (cat, safety) = tag;
    let safety = safety?;
    let text = match (category_name(cat), safety) {
        (None, s) => label(s).to_string(),
        (Some(name), Safety::System) => format!("{name} \u{b7} won't shrink by itself"),
        (Some(name), s) => format!("{} \u{b7} {name}", label(s)),
    };
    Some(Chip { text, safety })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chips_name_the_category_and_safety() {
        assert_eq!(
            chip((Category::Worktree, Some(Safety::CheckFirst))).map(|c| c.text),
            Some("check first \u{b7} worktree".into())
        );
        assert_eq!(
            chip((Category::VmDisk, Some(Safety::System))).map(|c| c.text),
            Some("VM disk \u{b7} won't shrink by itself".into())
        );
        assert_eq!(
            chip((Category::System, Some(Safety::System))).map(|c| c.text),
            Some(label(Safety::System).into())
        );
        assert_eq!(chip((Category::Other, None)), None, "unknown: no tag");
    }
}
