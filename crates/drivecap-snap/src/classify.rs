//! Cleanup categories and the three safety tags (spec §5.4).
//!
//! Conservative by design: a tag is only given when a name rule says what
//! a folder or file is; anything unrecognised is [`Category::Other`] with
//! no tag, never "safe" by default. Rules work on full paths
//! (case-insensitive) plus the [`DirFlags`] a snapshot records, because a
//! pruned tree cannot answer "is there a `Cargo.toml` beside this
//! `target`?".

use crate::tree::DirFlags;

/// How safe a cleanup is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Safety {
    /// Rebuildable output or a cache.
    LikelySafe,
    /// Might hold work or be costly to recreate.
    CheckFirst,
    /// Belongs to the system; does not shrink by deleting inside it.
    System,
}

/// What a folder or file is, as far as cleanup is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    /// `target`, `node_modules`, `build` under a project.
    BuildOutput,
    /// npm / pnpm / pip / NuGet / gradle / cargo caches.
    PackageCache,
    /// The user's Temp folder.
    Temp,
    /// Crash dumps.
    CrashDumps,
    /// An old installer or archive in Downloads.
    Installer,
    /// Anything else in Downloads.
    Downloads,
    /// A git worktree (a folder with a `.git` file).
    Worktree,
    /// A folder in a worktrees folder with no git link at all.
    OrphanedWorktree,
    /// Android emulator images.
    Emulator,
    /// A virtual machine disk (WSL, Docker, Hyper-V, VirtualBox, …).
    VmDisk,
    /// A VirtualBox saved state.
    VmSnapshot,
    /// Windows, Program Files, hibernation / page / swap files, VSS.
    System,
    /// Not recognised.
    Other,
}

/// Downloads installers older than this are likely safe.
pub const INSTALLER_AGE_SECS: i64 = 30 * 86_400;

/// Package-cache folders, as lowercase component sequences; the folder and
/// everything under it match.
const PACKAGE_CACHES: [&[&str]; 8] = [
    &["npm-cache"],
    &["pnpm-cache"],
    &["pip", "cache"],
    &["nuget"],
    &[".nuget", "packages"],
    &[".gradle", "caches"],
    &[".cargo", "registry"],
    &[".cargo", "git"],
];
const USER_TEMP: &[&str] = &["appdata", "local", "temp"];
const ANDROID_AVD: &[&str] = &[".android", "avd"];
/// Build output whose whole subtree is rebuildable.
const BUILD_TREES: [&str; 2] = ["target", "node_modules"];
const SYSTEM_FILES: [&str; 3] = ["hiberfil.sys", "pagefile.sys", "swapfile.sys"];
const VM_DISK_EXTS: [&str; 5] = ["vhdx", "vhd", "qcow2", "vmdk", "vdi"];
const INSTALLER_EXTS: [&str; 4] = ["iso", "msi", "exe", "zip"];

/// The tag's display text.
pub fn label(s: Safety) -> &'static str {
    match s {
        Safety::LikelySafe => "likely safe",
        Safety::CheckFirst => "check first",
        Safety::System => "system · won't shrink by itself",
    }
}

/// Lowercase path components below the volume root (`X:` or
/// `\\?\Volume{…}`).
fn components(path: &str) -> Vec<String> {
    let rest = path.strip_prefix(r"\\?\").unwrap_or(path);
    rest.split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .skip(1)
        .map(str::to_lowercase)
        .collect()
}

fn contains_seq(c: &[String], seq: &[&str]) -> bool {
    c.windows(seq.len())
        .any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
}

/// Windows, Program Files* and System Volume Information at the volume
/// root, and everything under them.
fn under_system_root(c: &[String]) -> bool {
    c.first().is_some_and(|top| {
        top == "windows" || top == "system volume information" || top.starts_with("program files")
    })
}

/// Name rules shared by folders and (via their parent) files.
fn classify_components(c: &[String]) -> (Category, Option<Safety>) {
    use Category as C;
    use Safety::{CheckFirst, LikelySafe};
    if under_system_root(c) {
        return (C::System, Some(Safety::System));
    }
    if contains_seq(c, ANDROID_AVD) {
        return (C::Emulator, Some(CheckFirst));
    }
    if contains_seq(c, USER_TEMP) {
        return (C::Temp, Some(LikelySafe));
    }
    if c.iter().any(|x| x == "crashdumps") {
        return (C::CrashDumps, Some(LikelySafe));
    }
    if PACKAGE_CACHES.iter().any(|seq| contains_seq(c, seq)) {
        return (C::PackageCache, Some(LikelySafe));
    }
    // Not directly under the volume root: index ≥ 1. `build` is a common
    // human-chosen folder name, so only the folder itself matches.
    let in_build_tree = c.iter().skip(1).any(|x| BUILD_TREES.contains(&x.as_str()));
    if in_build_tree || (c.len() >= 2 && c.last().is_some_and(|x| x == "build")) {
        return (C::BuildOutput, Some(LikelySafe));
    }
    if c.iter().any(|x| x == "downloads") {
        return (C::Downloads, Some(CheckFirst));
    }
    (C::Other, None)
}

/// A folder's category and tag from its full path and recorded flags.
///
/// The worktree flags apply to the folder itself only: a worktree's
/// `target` child is still build output.
pub fn classify_dir(path: &str, flags: DirFlags) -> (Category, Option<Safety>) {
    let c = components(path);
    if under_system_root(&c) {
        return (Category::System, Some(Safety::System));
    }
    if flags.has_git_file {
        return (Category::Worktree, Some(Safety::CheckFirst));
    }
    if flags.under_worktrees_dir && !flags.has_git_dir {
        return (Category::OrphanedWorktree, Some(Safety::CheckFirst));
    }
    classify_components(&c)
}

/// A file's category and tag from its full path and last-modified time.
///
/// An installer or archive in Downloads is likely safe only when its
/// modified time is known and more than 30 days before `now_unix`.
pub fn classify_file(path: &str, modified_unix: i64, now_unix: i64) -> (Category, Option<Safety>) {
    let c = components(path);
    let Some((name, parent)) = c.split_last() else {
        return (Category::Other, None);
    };
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if SYSTEM_FILES.contains(&name.as_str()) || under_system_root(&c) {
        return (Category::System, Some(Safety::System));
    }
    if VM_DISK_EXTS.contains(&ext) {
        return (Category::VmDisk, Some(Safety::System));
    }
    if ext == "sav" && parent.last().is_some_and(|p| p == "snapshots") {
        return (Category::VmSnapshot, Some(Safety::CheckFirst));
    }
    let class = classify_components(parent);
    if class.0 == Category::Downloads
        && INSTALLER_EXTS.contains(&ext)
        && modified_unix > 0
        && now_unix.saturating_sub(modified_unix) > INSTALLER_AGE_SECS
    {
        return (Category::Installer, Some(Safety::LikelySafe));
    }
    class
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;
    const SAFE: Option<Safety> = Some(Safety::LikelySafe);
    const CHECK: Option<Safety> = Some(Safety::CheckFirst);
    const SYS: Option<Safety> = Some(Safety::System);

    fn d(path: &str) -> (Category, Option<Safety>) {
        classify_dir(path, DirFlags::default())
    }

    fn f(path: &str) -> (Category, Option<Safety>) {
        classify_file(path, NOW - DAY, NOW)
    }

    #[test]
    fn labels_are_the_three_tags() {
        assert_eq!(label(Safety::LikelySafe), "likely safe");
        assert_eq!(label(Safety::CheckFirst), "check first");
        assert_eq!(label(Safety::System), "system · won't shrink by itself");
    }

    #[test]
    fn build_output_under_a_project_is_likely_safe() {
        for p in [
            r"C:\dev\proj\target",
            r"C:\dev\proj\target\debug",
            r"c:\dev\app\NODE_MODULES",
            r"C:\dev\app\node_modules\left-pad",
            r"C:\dev\app\build",
        ] {
            assert_eq!(d(p), (Category::BuildOutput, SAFE), "{p}");
        }
        assert_eq!(
            f(r"C:\dev\proj\target\debug\app.exe"),
            (Category::BuildOutput, SAFE)
        );
    }

    #[test]
    fn build_names_at_drive_root_or_as_project_parent_are_untagged() {
        for p in [
            r"C:\target",
            r"D:\build",
            r"C:\node_modules",
            r"C:\dev\build\my-project",
        ] {
            assert_eq!(d(p), (Category::Other, None), "{p}");
        }
    }

    #[test]
    fn package_caches_are_likely_safe() {
        for p in [
            r"C:\Users\me\AppData\Local\npm-cache",
            r"C:\Users\me\AppData\Local\pnpm-cache\v3",
            r"C:\Users\me\AppData\Local\pip\cache",
            r"C:\Users\me\AppData\Local\NuGet",
            r"C:\Users\me\.nuget\packages",
            r"C:\Users\me\.gradle\caches",
            r"C:\Users\me\.cargo\registry",
            r"C:\Users\me\.cargo\git\checkouts",
        ] {
            assert_eq!(d(p), (Category::PackageCache, SAFE), "{p}");
        }
        assert_eq!(
            d(r"C:\Users\me\.cargo"),
            (Category::Other, None),
            "bin lives here"
        );
        assert_eq!(d(r"C:\Users\me\AppData\Local\pip"), (Category::Other, None));
    }

    #[test]
    fn user_temp_is_likely_safe() {
        assert_eq!(d(r"C:\Users\me\AppData\Local\Temp"), (Category::Temp, SAFE));
        assert_eq!(
            f(r"C:\Users\me\AppData\Local\Temp\x\big.tmp"),
            (Category::Temp, SAFE)
        );
    }

    #[test]
    fn crash_dumps_are_likely_safe() {
        assert_eq!(
            d(r"C:\Users\me\AppData\Local\CrashDumps"),
            (Category::CrashDumps, SAFE)
        );
        assert_eq!(
            f(r"C:\Users\me\AppData\Local\CrashDumps\app.exe.1234.dmp"),
            (Category::CrashDumps, SAFE)
        );
    }

    #[test]
    fn downloads_iso_29_days_check_first_31_days_safe() {
        let iso = r"C:\Users\me\Downloads\ubuntu.iso";
        assert_eq!(
            classify_file(iso, NOW - 29 * DAY, NOW),
            (Category::Downloads, CHECK)
        );
        assert_eq!(
            classify_file(iso, NOW - 31 * DAY, NOW),
            (Category::Installer, SAFE)
        );
        for ext in ["msi", "EXE", "zip"] {
            let p = format!(r"C:\Users\me\Downloads\setup.{ext}");
            assert_eq!(
                classify_file(&p, NOW - 31 * DAY, NOW),
                (Category::Installer, SAFE),
                "{p}"
            );
        }
        assert_eq!(
            classify_file(iso, 0, NOW),
            (Category::Downloads, CHECK),
            "unknown age"
        );
    }

    #[test]
    fn downloads_in_general_check_first() {
        assert_eq!(d(r"C:\Users\me\Downloads"), (Category::Downloads, CHECK));
        assert_eq!(
            d(r"C:\Users\me\Downloads\photos"),
            (Category::Downloads, CHECK)
        );
        assert_eq!(
            classify_file(r"C:\Users\me\Downloads\thesis.pdf", NOW - 400 * DAY, NOW),
            (Category::Downloads, CHECK)
        );
    }

    #[test]
    fn git_file_marks_worktree_check_first() {
        let wt = DirFlags {
            has_git_file: true,
            ..DirFlags::default()
        };
        assert_eq!(
            classify_dir(r"C:\dev\proj-feat", wt),
            (Category::Worktree, CHECK)
        );
        let in_dir = DirFlags {
            under_worktrees_dir: true,
            ..wt
        };
        assert_eq!(
            classify_dir(r"C:\dev\p\.worktrees\build", in_dir),
            (Category::Worktree, CHECK),
            "flag beats the build name"
        );
    }

    #[test]
    fn worktrees_dir_without_git_is_orphaned() {
        let orphan = DirFlags {
            under_worktrees_dir: true,
            ..DirFlags::default()
        };
        assert_eq!(
            classify_dir(r"C:\dev\p\.worktrees\old", orphan),
            (Category::OrphanedWorktree, CHECK)
        );
        assert_eq!(
            classify_dir(r"C:\dev\p\worktrees\old", orphan),
            (Category::OrphanedWorktree, CHECK)
        );
        let clone = DirFlags {
            has_git_dir: true,
            ..orphan
        };
        assert_eq!(
            classify_dir(r"C:\dev\p\worktrees\clone", clone),
            (Category::Other, None),
            "a full clone has its git"
        );
    }

    #[test]
    fn worktree_target_child_still_safe() {
        assert_eq!(
            d(r"C:\dev\p\.worktrees\feat\target"),
            (Category::BuildOutput, SAFE)
        );
    }

    #[test]
    fn android_avd_is_emulator_check_first() {
        assert_eq!(d(r"C:\Users\me\.android\avd"), (Category::Emulator, CHECK));
        assert_eq!(
            d(r"C:\Users\me\.android\avd\Pixel_7.avd"),
            (Category::Emulator, CHECK)
        );
        assert_eq!(
            f(r"C:\Users\me\.android\avd\Pixel_7.avd\userdata-qemu.img"),
            (Category::Emulator, CHECK)
        );
        assert_eq!(d(r"C:\Users\me\.android"), (Category::Other, None));
    }

    #[test]
    fn vm_disks_are_system() {
        for p in [
            r"C:\Users\me\AppData\Local\Packages\Ubuntu\LocalState\ext4.vhdx",
            r"C:\Users\me\AppData\Local\Docker\wsl\disk\docker_data.VHDX",
            r"D:\vms\old.vhd",
            r"D:\vms\linux.qcow2",
            r"D:\vms\win.vmdk",
            r"C:\Users\me\VirtualBox VMs\win\win.vdi",
            r"C:\Users\me\Downloads\appliance.vmdk",
        ] {
            assert_eq!(f(p), (Category::VmDisk, SYS), "{p}");
        }
    }

    #[test]
    fn virtualbox_saved_state_is_vm_snapshot_check_first() {
        assert_eq!(
            f(r"C:\Users\me\VirtualBox VMs\win\Snapshots\2024-01-01T00-00-00-000000000Z.sav"),
            (Category::VmSnapshot, CHECK)
        );
        assert_eq!(f(r"C:\games\save\slot1.sav"), (Category::Other, None));
    }

    #[test]
    fn system_files_and_folders() {
        for p in [
            r"C:\hiberfil.sys",
            r"C:\pagefile.sys",
            r"C:\swapfile.sys",
            r"C:\Windows\System32\big.dll",
        ] {
            assert_eq!(f(p), (Category::System, SYS), "{p}");
        }
        for p in [
            r"C:\Windows",
            r"C:\Windows\Temp",
            r"C:\Program Files",
            r"C:\Program Files (x86)\app\node_modules",
            r"C:\ProgramFiles-not\x",
            r"C:\System Volume Information",
        ] {
            let want = if p.contains("not") {
                (Category::Other, None)
            } else {
                (Category::System, SYS)
            };
            assert_eq!(d(p), want, "{p}");
        }
    }

    #[test]
    fn unknown_has_no_tag() {
        assert_eq!(d(r"C:\dev2"), (Category::Other, None));
        assert_eq!(d(r"C:\Users\me\Documents"), (Category::Other, None));
        assert_eq!(
            f(r"C:\Users\me\Videos\holiday.mp4"),
            (Category::Other, None)
        );
        assert_eq!(d(r"C:\"), (Category::Other, None));
        assert_eq!(f(""), (Category::Other, None));
    }

    #[test]
    fn volume_guid_paths_classify_like_drive_paths() {
        let g = r"\\?\Volume{0b1c2d3e-0000-0000-0000-000000000000}";
        assert_eq!(d(&format!(r"{g}\Windows")), (Category::System, SYS));
        assert_eq!(d(&format!(r"{g}\target")), (Category::Other, None));
        assert_eq!(
            d(&format!(r"{g}\proj\target")),
            (Category::BuildOutput, SAFE)
        );
    }
}
