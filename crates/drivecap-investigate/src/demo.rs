//! `--demo` (`dev` builds only): a fictional 250 GB `C:` with five weeks
//! of daily snapshots and one warning snapshot, for the README
//! screenshots. Nothing here reads the real store or the real volumes.
//!
//! The story: a Rust project's `target\` and a Docker disk have been
//! growing for ten days, a Linux ISO landed in Downloads five days ago,
//! and the drive crossed its 20 GB warning yesterday. The emulator images
//! and videos have not changed for weeks.

use drivecap_cli::helper_task::RunStart;
use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION, Snapshot};
use drivecap_snap::store::SnapStore;
use drivecap_snap::store::test_mocks::MemStore;
use drivecap_snap::tree::{DirEntry, DirFlags, FileEntry, VolumeTree};

use crate::session::{Env, VolumeChoice};
use crate::viewmodel::HelperState;

/// The demo volume's GUID path.
pub const DEMO_VOLUME: &str = r"\\?\Volume{5d1e0c2a-7b3f-4e8a-9c41-2f6d8a0b7e13}\";
const MOUNT: &str = r"C:\";
const GIB: f64 = 1_073_741_824.0;
const DAY: i64 = 86_400;
/// Daily snapshots: days 0 (oldest) ..= DAYS (latest).
const DAYS: i64 = 35;
/// The latest daily snapshot's age: under an hour, so opening the window
/// reuses it instead of asking the (absent) helper.
const LATEST_AGE: i64 = 38 * 60;
/// When the warning snapshot was taken, in days (fractional).
const WARNING_DAY: f64 = 34.2;
/// 250 GB disk.
const TOTAL: u64 = 250_059_350_016;

const PROJECT: DirFlags = DirFlags {
    has_git_file: false,
    has_git_dir: true,
    under_worktrees_dir: false,
    has_project_marker: true,
};
const WORKTREE: DirFlags = DirFlags {
    has_git_file: true,
    has_git_dir: false,
    under_worktrees_dir: true,
    has_project_marker: true,
};
const NONE: DirFlags = DirFlags {
    has_git_file: false,
    has_git_dir: false,
    under_worktrees_dir: false,
    has_project_marker: false,
};

/// A folder's own bytes (files directly in it and its smaller
/// subfolders): `base` GiB, plus `rate` GiB a day from day `from`, plus
/// `step` GiB from day `step_day`.
struct Spec {
    path: &'static str,
    base: f64,
    rate: f64,
    from: f64,
    step: (f64, f64),
    flags: DirFlags,
}

const fn s(path: &'static str, base: f64) -> Spec {
    Spec {
        path,
        base,
        rate: 0.0,
        from: 0.0,
        step: (0.0, 0.0),
        flags: NONE,
    }
}

const fn grow(path: &'static str, base: f64, rate: f64, from: f64) -> Spec {
    Spec {
        path,
        base,
        rate,
        from,
        step: (0.0, 0.0),
        flags: NONE,
    }
}

const fn flagged(mut spec: Spec, flags: DirFlags) -> Spec {
    spec.flags = flags;
    spec
}

const fn stepped(mut spec: Spec, day: f64, gib: f64) -> Spec {
    spec.step = (day, gib);
    spec
}

/// The folders, parents before children (missing parents are added).
const SPECS: &[Spec] = &[
    s("", 21.4), // hiberfil.sys, pagefile.sys, swapfile.sys
    s("$Recycle.Bin", 0.0),
    s(r"$Recycle.Bin\S-1-5-21-4021-3317-1290-1001", 1.3),
    s("Program Files", 4.2),
    s(r"Program Files\JetBrains", 5.3),
    s(r"Program Files\Docker", 3.1),
    s(r"Program Files\Microsoft Office", 4.6),
    s("Program Files (x86)", 6.4),
    grow("ProgramData", 2.6, 0.01, 0.0),
    s(r"ProgramData\Package Cache", 2.2),
    grow("System Volume Information", 5.8, 0.06, 20.0),
    s("Windows", 9.6),
    grow(r"Windows\WinSxS", 9.9, 0.02, 0.0),
    s(r"Windows\System32", 6.2),
    stepped(s(r"Windows\SoftwareDistribution", 0.9), 23.0, 1.4),
    s("Users", 0.0),
    s(r"Users\Public", 0.1),
    s(r"Users\alex", 0.6),
    stepped(s(r"Users\alex\Downloads", 7.6), 30.0, 5.9),
    s(r"Users\alex\Videos", 9.1),
    s(r"Users\alex\OneDrive", 10.8),
    s(r"Users\alex\.android\avd", 0.2),
    s(r"Users\alex\.android\avd\Pixel_7_API_34.avd", 10.6),
    s(r"Users\alex\.android\avd\Tablet_API_33.avd", 7.9),
    grow(r"Users\alex\.gradle\caches", 5.1, 0.21, 22.0),
    grow(r"Users\alex\.cargo\registry", 3.4, 0.04, 0.0),
    s(r"Users\alex\AppData\Local", 1.9),
    grow(r"Users\alex\AppData\Local\Temp", 1.2, 0.33, 29.0),
    grow(r"Users\alex\AppData\Local\npm-cache", 2.1, 0.03, 0.0),
    grow(
        r"Users\alex\AppData\Local\Docker\wsl\disk",
        12.4,
        0.58,
        25.0,
    ),
    s(r"Users\alex\AppData\Local\Packages", 2.3),
    s(r"Users\alex\AppData\Roaming", 1.7),
    s(r"Users\alex\projects", 0.3),
    flagged(s(r"Users\alex\projects\atlas-web", 0.4), PROJECT),
    s(r"Users\alex\projects\atlas-web\node_modules", 1.6),
    flagged(s(r"Users\alex\projects\telemetry-rs", 0.7), PROJECT),
    grow(r"Users\alex\projects\telemetry-rs\target", 6.2, 1.05, 25.0),
    s(r"Users\alex\projects\.worktrees", 0.0),
    flagged(
        s(r"Users\alex\projects\.worktrees\telemetry-rs-perf", 0.6),
        WORKTREE,
    ),
    s(
        r"Users\alex\projects\.worktrees\telemetry-rs-perf\target",
        7.3,
    ),
];

impl Spec {
    fn own(&self, day: f64) -> u64 {
        let mut gib = self.base + self.rate * (day - self.from).max(0.0);
        if day >= self.step.0 && self.step.1 > 0.0 {
            gib += self.step.1;
        }
        (gib * GIB) as u64
    }
}

/// The largest files: (path below `C:\`, GiB, age in days at the latest
/// snapshot); a file whose folder grows grows with it.
const FILES: &[(&str, f64, i64)] = &[
    (
        r"Users\alex\AppData\Local\Docker\wsl\disk\docker_data.vhdx",
        12.1,
        0,
    ),
    ("hiberfil.sys", 12.7, 0),
    ("pagefile.sys", 8.0, 0),
    (
        r"Users\alex\.android\avd\Pixel_7_API_34.avd\userdata-qemu.img.qcow2",
        6.4,
        41,
    ),
    (
        r"Users\alex\Downloads\ubuntu-24.04.2-desktop-amd64.iso",
        5.9,
        5,
    ),
    (r"Users\alex\Downloads\Win11_24H2_English_x64.iso", 5.4, 74),
    (
        r"Users\alex\.android\avd\Tablet_API_33.avd\userdata-qemu.img.qcow2",
        4.8,
        52,
    ),
    (
        r"Users\alex\.android\avd\Pixel_7_API_34.avd\snapshots\default_boot\ram.img",
        4.0,
        41,
    ),
    (r"Users\alex\Videos\2026-10-02 conference talk.mp4", 3.1, 46),
    (r"Users\alex\OneDrive\Photos\2025 archive.zip", 2.6, 210),
    (
        r"Users\alex\projects\telemetry-rs\target\debug\telemetry_rs.pdb",
        1.4,
        0,
    ),
    (
        r"Users\alex\projects\.worktrees\telemetry-rs-perf\target\release\telemetry_rs.pdb",
        1.2,
        33,
    ),
    (
        r"Windows\SoftwareDistribution\Download\windows11.0-kb5046617-x64.msu",
        1.1,
        12,
    ),
    (
        r"Users\alex\AppData\Local\Temp\chrome_dl_3311\model-weights.bin",
        0.9,
        2,
    ),
    (
        r"Users\alex\Downloads\JetBrains.RustRover-2025.3.exe",
        0.8,
        38,
    ),
    (
        r"Program Files\JetBrains\RustRover 2025.3\lib\app.jar",
        0.6,
        38,
    ),
];

/// The tree at `day` (0 = oldest).
fn tree(day: f64) -> VolumeTree {
    // Every spec path and its ancestors, parents first.
    let mut paths: Vec<String> = vec![String::new()];
    for spec in SPECS {
        let mut prefix = String::new();
        for part in spec.path.split('\\').filter(|p| !p.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('\\');
            }
            prefix.push_str(part);
            if !paths.contains(&prefix) {
                paths.push(prefix.clone());
            }
        }
    }
    let own = |p: &str| SPECS.iter().find(|s| s.path == p).map_or(0, |s| s.own(day));
    let flags = |p: &str| SPECS.iter().find(|s| s.path == p).map_or(NONE, |s| s.flags);
    let parent_of = |p: &str| -> Option<u32> {
        if p.is_empty() {
            return None;
        }
        let parent = p.rsplit_once('\\').map_or("", |(a, _)| a);
        paths.iter().position(|x| x == parent).map(|i| i as u32)
    };
    let mut dirs: Vec<DirEntry> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| DirEntry {
            id: i as u32,
            parent: parent_of(p),
            name: if p.is_empty() {
                MOUNT.to_string()
            } else {
                p.rsplit('\\').next().unwrap_or(p).to_string()
            },
            allocated: own(p),
            files: own(p) / 350_000 + 3,
            flags: flags(p),
        })
        .collect();
    // Children after parents: add each subtree into its parent, last first.
    for i in (1..dirs.len()).rev() {
        let (a, f) = (dirs[i].allocated, dirs[i].files);
        let p = dirs[i].parent.expect("non-root") as usize;
        dirs[p].allocated += a;
        dirs[p].files += f;
    }
    let latest = DAYS as f64;
    let mut top_files: Vec<FileEntry> = FILES
        .iter()
        .map(|(path, gib, age)| {
            // Files in a growing folder grow with it (sized at the latest).
            let folder = path.rsplit_once('\\').map_or("", |(a, _)| a);
            let spec = SPECS
                .iter()
                .filter(|s| folder.starts_with(s.path))
                .max_by_key(|s| s.path.len());
            let delta = spec.map_or(0.0, |s| {
                (s.own(latest) as f64 - s.own(day) as f64) / GIB * 0.9
            });
            FileEntry {
                path: format!("{MOUNT}{path}"),
                allocated: ((gib - delta.max(0.0)).max(0.1) * GIB) as u64,
                modified_unix: -(age * DAY),
            }
        })
        .collect();
    top_files.sort_by_key(|f| std::cmp::Reverse(f.allocated));
    let metadata_bytes = (1.1 * GIB) as u64;
    let other_users_bytes = (3.4 * GIB) as u64;
    VolumeTree {
        total_allocated: dirs[0].allocated + metadata_bytes + other_users_bytes,
        dirs,
        top_files,
        metadata_bytes,
        other_users_bytes,
        unresolved_bytes: 0,
        bad_cluster_bytes: 0,
    }
}

/// The snapshot at `day`, taken at `taken_unix`.
fn snapshot(day: f64, taken_unix: i64, reason: Reason) -> Snapshot {
    let mut tree = tree(day);
    for f in &mut tree.top_files {
        // Ages are relative to the latest snapshot; make them absolute.
        let latest_taken = taken_unix + ((DAYS as f64 - day) * DAY as f64) as i64;
        f.modified_unix += latest_taken - 3 * 3_600;
    }
    // A little churn the folders do not explain (restore points, logs).
    let untracked = ((day * 7.3).sin().abs() * 0.15 * GIB) as u64;
    Snapshot {
        version: SNAPSHOT_VERSION,
        volume_id: DEMO_VOLUME.to_string(),
        mount: MOUNT.to_string(),
        taken_unix,
        reason,
        volume_total: TOTAL,
        volume_free: TOTAL.saturating_sub(tree.total_allocated + untracked),
        tree,
    }
}

/// Every demo snapshot for a window opened at `now_unix`, oldest first.
pub fn snapshots(now_unix: i64) -> Vec<Snapshot> {
    let latest = now_unix - LATEST_AGE;
    let mut out: Vec<Snapshot> = (0..=DAYS)
        .map(|k| snapshot(k as f64, latest - (DAYS - k) * DAY, Reason::Daily))
        .collect();
    let warning_taken = latest - ((DAYS as f64 - WARNING_DAY) * DAY as f64) as i64;
    out.push(snapshot(WARNING_DAY, warning_taken, Reason::Warning));
    out.sort_by_key(|s| s.taken_unix);
    out
}

/// The demo [`Env`]: an in-memory store, one volume, a helper that is
/// ready but never runs.
pub struct DemoEnv {
    store: MemStore,
    now: i64,
}

impl DemoEnv {
    /// The demo as of `now_unix`.
    pub fn new(now_unix: i64) -> Self {
        let store = MemStore::new();
        for snap in snapshots(now_unix) {
            if let Err(e) = store.save(&snap) {
                log::warn!("investigate: demo snapshot not saved: {e}");
            }
        }
        DemoEnv {
            store,
            now: now_unix,
        }
    }
}

impl Env for DemoEnv {
    fn store(&self) -> &dyn SnapStore {
        &self.store
    }
    fn helper_state(&self) -> HelperState {
        HelperState::Ready
    }
    fn start_helper(&self, _volume: &str) -> Result<RunStart, String> {
        Err("the demo has no helper".into())
    }
    fn rerun_helper(&self) -> Result<RunStart, String> {
        Err("the demo has no helper".into())
    }
    fn supported(&self) -> Vec<VolumeChoice> {
        vec![VolumeChoice {
            id: DEMO_VOLUME.to_string(),
            mount: MOUNT.to_string(),
        }]
    }
    fn mount_of(&self, _volume: &str) -> String {
        MOUNT.to_string()
    }
    fn live_free(&self, _volume: &str) -> Option<u64> {
        let latest = snapshots(self.now)
            .into_iter()
            .max_by_key(|s| s.taken_unix)?;
        Some(latest.volume_free.saturating_sub((0.3 * GIB) as u64))
    }
    fn now_unix(&self) -> i64 {
        self.now
    }
    fn helper_log(&self) -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn five_weeks_of_dailies_and_a_warning_round_trip() {
        let snaps = snapshots(NOW);
        let dailies = snaps.iter().filter(|s| s.reason == Reason::Daily).count();
        assert_eq!(dailies, DAYS as usize + 1);
        assert_eq!(
            snaps.iter().filter(|s| s.reason == Reason::Warning).count(),
            1
        );
        let latest = snaps.last().unwrap();
        assert!(NOW - latest.taken_unix < 3_600, "reused, not refreshed");
        for snap in &snaps {
            let back = Snapshot::from_json(&snap.to_json().unwrap()).unwrap();
            assert_eq!(&back, snap);
        }
    }

    #[test]
    fn folder_totals_add_up_and_the_drive_fills() {
        let snaps = snapshots(NOW);
        for snap in &snaps {
            let dirs = &snap.tree.dirs;
            for d in dirs {
                let kids: u64 = dirs
                    .iter()
                    .filter(|c| c.parent == Some(d.id))
                    .map(|c| c.allocated)
                    .sum();
                assert!(d.allocated >= kids, "{}", d.name);
            }
            assert!(snap.volume_free < snap.volume_total);
        }
        let gib = |b: u64| b as f64 / GIB;
        let (first, last) = (&snaps[0], snaps.last().unwrap());
        assert!(gib(first.volume_free) > 30.0, "{}", gib(first.volume_free));
        assert!(gib(last.volume_free) < 20.0, "{}", gib(last.volume_free));
        let warning = snaps.iter().find(|s| s.reason == Reason::Warning).unwrap();
        assert!(
            gib(warning.volume_free) < 20.5,
            "{}",
            gib(warning.volume_free)
        );
    }

    #[test]
    fn the_largest_files_are_ordered_and_dated_in_the_past() {
        let snaps = snapshots(NOW);
        let top = &snaps.last().unwrap().tree.top_files;
        assert!(top.windows(2).all(|w| w[0].allocated >= w[1].allocated));
        assert!(
            top.iter()
                .all(|f| f.modified_unix < NOW && f.modified_unix > NOW - 400 * DAY)
        );
        assert!(top.iter().all(|f| f.path.starts_with(r"C:\")));
    }
}
