//! Cleanup categories and the three safety tags (spec §5.4).
//!
//! Conservative by design: a tag is only given when a rule says what a
//! folder or file is; anything unrecognised is [`Category::Other`] with no
//! tag, never "safe" by default. Rules work on the path below the volume's
//! mount (case-insensitive) plus the [`DirFlags`] the snapshot recorded
//! for the folder and its parent — `target` / `build` / `node_modules` are
//! build output only beside a project marker file.

mod inherit;

pub use inherit::{TreeTags, classify_file_in_tree, classify_tree};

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
    /// `target`, `node_modules`, `build` beside a project marker file.
    BuildOutput,
    /// npm / pnpm / pip / NuGet / gradle / cargo caches.
    PackageCache,
    /// The user's Temp folder.
    Temp,
    /// Crash dumps.
    CrashDumps,
    /// An old installer in Downloads.
    Installer,
    /// Anything else in Downloads.
    Downloads,
    /// The Recycle Bin (emptying it is the user's call).
    RecycleBin,
    /// A git worktree (a folder with a `.git` file).
    Worktree,
    /// A folder in a worktrees folder with no git link at all.
    OrphanedWorktree,
    /// Android emulator images.
    Emulator,
    /// A virtual machine disk (WSL, Docker, Hyper-V, VirtualBox, …).
    VmDisk,
    /// A VM checkpoint or saved state.
    VmSnapshot,
    /// Windows, Program Files, upgrade leftovers, hibernation / page /
    /// swap files, VSS.
    System,
    /// Not recognised.
    Other,
}

/// What [`classify_dir`] needs to know about a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirInput<'a> {
    /// The volume's mount (`C:\`, or `C:\dev\` for a folder mount).
    pub root: &'a str,
    /// The folder's full path under `root`.
    pub path: &'a str,
    /// The folder's own flags.
    pub flags: DirFlags,
    /// The parent folder's flags (default for the root).
    pub parent_flags: DirFlags,
}

/// Downloads installers older than this are likely safe.
pub const INSTALLER_AGE_SECS: i64 = 30 * 86_400;

/// Package-cache folders, as lowercase component sequences; the folder and
/// everything under it match.
const PACKAGE_CACHES: [&[&str]; 8] = [
    &["npm-cache"],
    &["pnpm-cache"],
    &["pip", "cache"],
    &["appdata", "local", "nuget"],
    &[".nuget", "packages"],
    &[".gradle", "caches"],
    &[".cargo", "registry"],
    &[".cargo", "git"],
];
const USER_TEMP: &[&str] = &["appdata", "local", "temp"];
const CRASH_DUMPS: &[&str] = &["appdata", "local", "crashdumps"];
const ANDROID_AVD: &[&str] = &[".android", "avd"];
/// Build output folder names, tagged only beside a project marker.
const BUILD_DIRS: [&str; 3] = ["target", "build", "node_modules"];
/// Volume-root folders that belong to Windows (prefix match for
/// `Program Files*`).
const SYSTEM_ROOTS: [&str; 5] = [
    "windows",
    "system volume information",
    "$windows.~bt",
    "$windows.~ws",
    "$winreagent",
];
const RECYCLE_BIN: &str = "$recycle.bin";
const SYSTEM_FILES: [&str; 3] = ["hiberfil.sys", "pagefile.sys", "swapfile.sys"];
const VM_DISK_EXTS: [&str; 5] = ["vhdx", "vhd", "qcow2", "vmdk", "vdi"];
/// Hyper-V checkpoints and VMware snapshot state / memory.
const VM_SNAPSHOT_EXTS: [&str; 3] = ["avhdx", "vmsn", "vmem"];
const INSTALLER_EXTS: [&str; 3] = ["iso", "msi", "exe"];

/// Lowercase path components below `root` (the mount). A path outside
/// `root` falls back to stripping its own drive or volume-GUID root.
fn components(root: &str, path: &str) -> Vec<String> {
    let lower = path.to_lowercase();
    let r = root.trim_end_matches(['\\', '/']).to_lowercase();
    let rest = match lower.strip_prefix(&r) {
        Some(rest) if rest.is_empty() || rest.starts_with(['\\', '/']) => rest.to_string(),
        _ => {
            let s = lower.strip_prefix(r"\\?\").unwrap_or(&lower);
            s.split_once(['\\', '/'])
                .map_or(String::new(), |(_, r)| r.to_string())
        }
    };
    rest.split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .map(String::from)
        .collect()
}

fn contains_seq(c: &[String], seq: &[&str]) -> bool {
    c.windows(seq.len())
        .any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
}

/// Under a Windows-owned folder at the volume root.
fn under_system_root(c: &[String]) -> bool {
    c.first()
        .is_some_and(|top| SYSTEM_ROOTS.contains(&top.as_str()) || top.starts_with("program files"))
}

/// `<root>\Users\<name>\Downloads\…`.
fn in_downloads(c: &[String]) -> bool {
    c.len() >= 3 && c[0] == "users" && c[2] == "downloads"
}

/// Location rules shared by folders and (via their parent) files.
fn classify_location(c: &[String]) -> (Category, Option<Safety>) {
    use Category as C;
    use Safety::{CheckFirst, LikelySafe};
    if under_system_root(c) {
        (C::System, Some(Safety::System))
    } else if c.first().is_some_and(|t| t == RECYCLE_BIN) {
        (C::RecycleBin, Some(CheckFirst))
    } else if contains_seq(c, ANDROID_AVD) {
        (C::Emulator, Some(CheckFirst))
    } else if contains_seq(c, USER_TEMP) {
        (C::Temp, Some(LikelySafe))
    } else if contains_seq(c, CRASH_DUMPS) {
        (C::CrashDumps, Some(LikelySafe))
    } else if PACKAGE_CACHES.iter().any(|seq| contains_seq(c, seq)) {
        (C::PackageCache, Some(LikelySafe))
    } else if in_downloads(c) {
        (C::Downloads, Some(CheckFirst))
    } else {
        (C::Other, None)
    }
}

/// The tag's display text.
pub fn label(s: Safety) -> &'static str {
    match s {
        Safety::LikelySafe => "likely safe",
        Safety::CheckFirst => "check first",
        Safety::System => "system · won't shrink by itself",
    }
}

/// A folder's category and tag.
///
/// The worktree flags apply to the folder itself only: a worktree's
/// `target` child is still build output.
pub fn classify_dir(d: &DirInput<'_>) -> (Category, Option<Safety>) {
    let c = components(d.root, d.path);
    if under_system_root(&c) {
        return (Category::System, Some(Safety::System));
    }
    if d.flags.has_git_file {
        return (Category::Worktree, Some(Safety::CheckFirst));
    }
    if d.flags.under_worktrees_dir && !d.flags.has_git_dir {
        return (Category::OrphanedWorktree, Some(Safety::CheckFirst));
    }
    let located = classify_location(&c);
    if located.0 != Category::Other {
        return located;
    }
    let is_build_name = c.last().is_some_and(|n| BUILD_DIRS.contains(&n.as_str()));
    if is_build_name && d.parent_flags.has_project_marker {
        return (Category::BuildOutput, Some(Safety::LikelySafe));
    }
    located
}

/// A file's category and tag from its full path under `root` and its
/// last-modified time.
///
/// An installer in Downloads is likely safe only when its modified time is
/// known and more than 30 days before `now_unix`. For a file in a snapshot
/// tree, [`classify_file_in_tree`] also inherits its folder's tag.
pub fn classify_file(
    root: &str,
    path: &str,
    modified_unix: i64,
    now_unix: i64,
) -> (Category, Option<Safety>) {
    let c = components(root, path);
    let Some((_, parent)) = c.split_last() else {
        return (Category::Other, None);
    };
    file_specific(&c, modified_unix, now_unix).unwrap_or_else(|| classify_location(parent))
}

/// The rules about the file itself, which win over any folder tag:
/// system files, VM disks and snapshots, old installers in Downloads.
fn file_specific(
    c: &[String],
    modified_unix: i64,
    now_unix: i64,
) -> Option<(Category, Option<Safety>)> {
    let (name, parent) = c.split_last()?;
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if SYSTEM_FILES.contains(&name.as_str()) || under_system_root(c) {
        return Some((Category::System, Some(Safety::System)));
    }
    if VM_DISK_EXTS.contains(&ext) {
        return Some((Category::VmDisk, Some(Safety::System)));
    }
    let vbox_saved = ext == "sav" && parent.last().is_some_and(|p| p == "snapshots");
    if vbox_saved || VM_SNAPSHOT_EXTS.contains(&ext) {
        return Some((Category::VmSnapshot, Some(Safety::CheckFirst)));
    }
    let old_installer = classify_location(parent).0 == Category::Downloads
        && INSTALLER_EXTS.contains(&ext)
        && modified_unix > 0
        && now_unix.saturating_sub(modified_unix) > INSTALLER_AGE_SECS;
    old_installer.then_some((Category::Installer, Some(Safety::LikelySafe)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;
    const C: &str = r"C:\";
    const SAFE: Option<Safety> = Some(Safety::LikelySafe);
    const CHECK: Option<Safety> = Some(Safety::CheckFirst);
    const SYS: Option<Safety> = Some(Safety::System);
    const PROJECT: DirFlags = DirFlags {
        has_git_file: false,
        has_git_dir: false,
        under_worktrees_dir: false,
        has_project_marker: true,
    };

    fn dir_with(path: &str, flags: DirFlags, parent_flags: DirFlags) -> (Category, Option<Safety>) {
        classify_dir(&DirInput {
            root: C,
            path,
            flags,
            parent_flags,
        })
    }

    fn d(path: &str) -> (Category, Option<Safety>) {
        dir_with(path, DirFlags::default(), DirFlags::default())
    }

    fn f(path: &str) -> (Category, Option<Safety>) {
        classify_file(C, path, NOW - DAY, NOW)
    }

    #[test]
    fn labels_are_the_three_tags() {
        assert_eq!(label(Safety::LikelySafe), "likely safe");
        assert_eq!(label(Safety::CheckFirst), "check first");
        assert_eq!(label(Safety::System), "system · won't shrink by itself");
    }

    #[test]
    fn build_output_beside_a_project_marker_is_likely_safe() {
        for p in [
            r"C:\dev\proj\target",
            r"c:\dev\app\NODE_MODULES",
            r"C:\dev\app\build",
        ] {
            assert_eq!(
                dir_with(p, DirFlags::default(), PROJECT),
                (Category::BuildOutput, SAFE),
                "{p}"
            );
        }
    }

    #[test]
    fn build_names_without_project_marker_are_untagged() {
        for p in [
            r"C:\Users\me\Documents\Target",
            r"C:\dev\build",
            r"C:\dev\proj\target\debug",
            r"C:\node_modules",
        ] {
            assert_eq!(d(p), (Category::Other, None), "{p}");
        }
        assert_eq!(
            dir_with(r"C:\dev\proj\src", DirFlags::default(), PROJECT),
            (Category::Other, None),
            "only the three names"
        );
        assert_eq!(
            f(r"C:\dev\proj\target\debug\app.exe"),
            (Category::Other, None)
        );
    }

    #[test]
    fn package_caches_are_likely_safe() {
        for p in [
            r"C:\Users\me\AppData\Local\npm-cache",
            r"C:\Users\me\AppData\Local\pnpm-cache\v3",
            r"C:\Users\me\AppData\Local\pip\cache",
            r"C:\Users\me\AppData\Local\NuGet",
            r"C:\Users\me\AppData\Local\NuGet\v3-cache",
            r"C:\Users\me\.nuget\packages",
            r"C:\Users\me\.gradle\caches",
            r"C:\Users\me\.cargo\registry",
            r"C:\Users\me\.cargo\git\checkouts",
        ] {
            assert_eq!(d(p), (Category::PackageCache, SAFE), "{p}");
        }
        for p in [
            r"C:\Users\me\.cargo",
            r"C:\Users\me\AppData\Local\pip",
            r"C:\Users\me\AppData\Roaming\NuGet",
            r"C:\dev\proj\NuGet",
        ] {
            assert_eq!(d(p), (Category::Other, None), "{p}");
        }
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
    fn crash_dumps_under_appdata_are_likely_safe() {
        assert_eq!(
            d(r"C:\Users\me\AppData\Local\CrashDumps"),
            (Category::CrashDumps, SAFE)
        );
        assert_eq!(
            f(r"C:\Users\me\AppData\Local\CrashDumps\app.exe.1234.dmp"),
            (Category::CrashDumps, SAFE)
        );
        assert_eq!(
            d(r"C:\dev\proj\tests\CrashDumps"),
            (Category::Other, None),
            "fixtures"
        );
    }

    #[test]
    fn downloads_installer_29_days_check_first_31_days_safe() {
        let iso = r"C:\Users\me\Downloads\ubuntu.iso";
        assert_eq!(
            classify_file(C, iso, NOW - 29 * DAY, NOW),
            (Category::Downloads, CHECK)
        );
        assert_eq!(
            classify_file(C, iso, NOW - 31 * DAY, NOW),
            (Category::Installer, SAFE)
        );
        for ext in ["msi", "EXE"] {
            let p = format!(r"C:\Users\me\Downloads\setup.{ext}");
            assert_eq!(
                classify_file(C, &p, NOW - 31 * DAY, NOW),
                (Category::Installer, SAFE),
                "{p}"
            );
        }
        assert_eq!(
            classify_file(
                C,
                r"C:\Users\me\Downloads\takeout.zip",
                NOW - 400 * DAY,
                NOW
            ),
            (Category::Downloads, CHECK),
            "archives may be the only copy"
        );
        assert_eq!(
            classify_file(C, iso, 0, NOW),
            (Category::Downloads, CHECK),
            "unknown age"
        );
    }

    #[test]
    fn downloads_is_the_profile_folder_only() {
        assert_eq!(d(r"C:\Users\me\Downloads"), (Category::Downloads, CHECK));
        assert_eq!(
            d(r"C:\Users\me\Downloads\photos"),
            (Category::Downloads, CHECK)
        );
        assert_eq!(
            classify_file(C, r"C:\Users\me\Downloads\thesis.pdf", NOW - 400 * DAY, NOW),
            (Category::Downloads, CHECK)
        );
        assert_eq!(d(r"C:\dev\site\public\downloads"), (Category::Other, None));
        assert_eq!(
            classify_file(
                C,
                r"C:\dev\site\public\downloads\setup.exe",
                NOW - 400 * DAY,
                NOW
            ),
            (Category::Other, None),
            "a project's shipped artifact"
        );
    }

    #[test]
    fn git_file_marks_worktree_check_first() {
        let wt = DirFlags {
            has_git_file: true,
            ..DirFlags::default()
        };
        assert_eq!(
            dir_with(r"C:\dev\proj-feat", wt, DirFlags::default()),
            (Category::Worktree, CHECK)
        );
        let in_dir = DirFlags {
            under_worktrees_dir: true,
            ..wt
        };
        assert_eq!(
            dir_with(r"C:\dev\p\.worktrees\build", in_dir, PROJECT),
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
        for p in [r"C:\dev\p\.worktrees\old", r"C:\dev\p\worktrees\old"] {
            assert_eq!(
                dir_with(p, orphan, DirFlags::default()),
                (Category::OrphanedWorktree, CHECK)
            );
        }
        let clone = DirFlags {
            has_git_dir: true,
            ..orphan
        };
        assert_eq!(
            dir_with(r"C:\dev\p\worktrees\clone", clone, DirFlags::default()),
            (Category::Other, None),
            "a full clone has its git"
        );
    }

    #[test]
    fn worktree_target_child_still_safe() {
        assert_eq!(
            dir_with(
                r"C:\dev\p\.worktrees\feat\target",
                DirFlags::default(),
                PROJECT
            ),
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
    fn vm_snapshots_check_first() {
        for p in [
            r"C:\Users\me\VirtualBox VMs\win\Snapshots\2024-01-01T00-00-00-000000000Z.sav",
            r"C:\ProgramData\Hyper-V\vm\disk_8F3C.avhdx",
            r"D:\vms\win\win-Snapshot1.vmsn",
            r"D:\vms\win\win-Snapshot1.vmem",
        ] {
            assert_eq!(f(p), (Category::VmSnapshot, CHECK), "{p}");
        }
        assert_eq!(f(r"C:\games\save\slot1.sav"), (Category::Other, None));
    }

    #[test]
    fn system_files_and_folders() {
        for p in [
            r"C:\hiberfil.sys",
            r"C:\pagefile.sys",
            r"C:\swapfile.sys",
            r"C:\Windows\System32\big.dll",
            r"C:\$Windows.~BT\Sources\install.esd",
        ] {
            assert_eq!(f(p), (Category::System, SYS), "{p}");
        }
        for p in [
            r"C:\Windows",
            r"C:\Windows\Temp",
            r"C:\Program Files",
            r"C:\Program Files (x86)\app\node_modules",
            r"C:\System Volume Information",
            r"C:\$Windows.~BT",
            r"C:\$WINDOWS.~WS",
            r"C:\$WinREAgent",
        ] {
            assert_eq!(d(p), (Category::System, SYS), "{p}");
        }
        assert_eq!(d(r"C:\ProgramFiles-not\x"), (Category::Other, None));
        assert_eq!(
            d(r"C:\dev\proj\Windows"),
            (Category::Other, None),
            "not at the root"
        );
    }

    #[test]
    fn recycle_bin_check_first() {
        assert_eq!(d(r"C:\$Recycle.Bin"), (Category::RecycleBin, CHECK));
        assert_eq!(
            d(r"C:\$Recycle.Bin\S-1-5-21-1-2-3-1000"),
            (Category::RecycleBin, CHECK)
        );
        assert_eq!(
            f(r"C:\$Recycle.Bin\S-1-5-21-1-2-3-1000\$R1A2B3C.iso"),
            (Category::RecycleBin, CHECK)
        );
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
    fn rules_are_relative_to_the_mount() {
        let dev = r"C:\dev\";
        let at = |path: &str| {
            classify_dir(&DirInput {
                root: dev,
                path,
                flags: DirFlags::default(),
                parent_flags: DirFlags::default(),
            })
        };
        assert_eq!(
            at(r"C:\dev\Windows"),
            (Category::System, SYS),
            "that volume's root"
        );
        assert_eq!(
            at(r"C:\dev\Users\me\Downloads"),
            (Category::Downloads, CHECK)
        );
        let g = r"\\?\Volume{0b1c2d3e-0000-0000-0000-000000000000}\";
        assert_eq!(
            classify_dir(&DirInput {
                root: g,
                path: &format!(r"{g}Windows"),
                flags: DirFlags::default(),
                parent_flags: DirFlags::default(),
            }),
            (Category::System, SYS)
        );
        assert_eq!(
            classify_file(g, &format!(r"{g}pagefile.sys"), 0, NOW),
            (Category::System, SYS)
        );
    }
}
