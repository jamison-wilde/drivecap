//! Snapshot storage and retention.
//!
//! [`SnapStore`] is the seam (ADR-0002): [`FsStore`] keeps one JSON file per
//! snapshot under `<root>\<volume-guid-hex>\<taken_unix>-<reason>.json`
//! (std I/O only; the helper owns the directory and its ACL), and
//! [`test_mocks::MemStore`] keeps them in memory for tests here and
//! downstream.
//!
//! Retention ([`retention_victims`]): everything younger than 56 days is
//! kept, subject to a 250 MB cap on the whole store enforced by deleting the
//! oldest dailies first.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::snapshot::{Reason, SnapError, SnapMeta, Snapshot};

/// Snapshots this old or older are deleted.
pub const RETENTION_SECS: i64 = 56 * 86_400;
/// Cap on the summed size of all stored snapshots.
pub const STORE_CAP_BYTES: u64 = 250 * 1024 * 1024;

/// Where snapshots live.
pub trait SnapStore {
    /// This volume's snapshots, oldest first; empty when none or unreadable.
    fn list(&self, volume_id: &str) -> Vec<SnapMeta>;
    /// Read one snapshot.
    fn load(&self, meta: &SnapMeta) -> Result<Snapshot, SnapError>;
    /// Store a snapshot, replacing one with the same volume, time and
    /// reason. Never leaves a partial file behind.
    fn save(&self, s: &Snapshot) -> Result<(), SnapError>;
    /// Apply retention at `now_unix`; returns how many snapshots were
    /// deleted.
    fn prune(&self, now_unix: i64) -> usize;
}

/// Which of `metas` (any mix of volumes) retention deletes at `now_unix`.
///
/// Drops everything at least [`RETENTION_SECS`] old; then, while the rest
/// exceeds [`STORE_CAP_BYTES`], the oldest dailies, then the oldest of the
/// other snapshots. Each volume's newest snapshot survives the cap.
pub fn retention_victims(metas: &[SnapMeta], now_unix: i64) -> Vec<SnapMeta> {
    let cutoff = now_unix.saturating_sub(RETENTION_SECS);
    let (mut victims, mut rest): (Vec<SnapMeta>, Vec<SnapMeta>) =
        metas.iter().cloned().partition(|m| m.taken_unix <= cutoff);
    let mut total: u64 = rest.iter().map(|m| m.bytes).sum();
    if total <= STORE_CAP_BYTES {
        return victims;
    }
    let newest = |m: &SnapMeta, all: &[SnapMeta]| {
        all.iter()
            .filter(|o| o.volume_id == m.volume_id)
            .all(|o| o.taken_unix <= m.taken_unix)
    };
    // Dailies first, each group oldest first.
    rest.sort_by_key(|m| (m.reason != Reason::Daily, m.taken_unix));
    let all = rest.clone();
    for m in rest {
        if total > STORE_CAP_BYTES && !newest(&m, &all) {
            total = total.saturating_sub(m.bytes);
            victims.push(m);
        }
    }
    victims
}

/// `\\?\Volume{4C1B…}\` → `4c1b…` (32 lowercase hex digits).
pub fn volume_dir_name(volume_id: &str) -> Result<String, SnapError> {
    let bad = || SnapError::BadVolumeId(volume_id.to_string());
    let open = volume_id.find('{').ok_or_else(bad)?;
    let close = volume_id.find('}').ok_or_else(bad)?;
    let guid = volume_id.get(open + 1..close).ok_or_else(bad)?;
    let hex: String = guid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad());
    }
    Ok(hex.to_ascii_lowercase())
}

/// `<taken_unix>-<reason>.json` → its time and reason.
fn parse_file_name(name: &str) -> Option<(i64, Reason)> {
    let stem = name.strip_suffix(".json")?;
    let (taken, reason) = stem.split_once('-')?;
    Some((taken.parse().ok()?, Reason::parse(reason)?))
}

fn file_name(taken_unix: i64, reason: Reason) -> String {
    format!("{taken_unix}-{}.json", reason.as_str())
}

const TEMP_SUFFIX: &str = ".tmp";

impl FsStore {
    /// A store rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        FsStore { root: root.into() }
    }

    fn volume_dir(&self, volume_id: &str) -> Result<PathBuf, SnapError> {
        Ok(self.root.join(volume_dir_name(volume_id)?))
    }

    /// Snapshot files in `dir` as `(path, meta)`, `meta.volume_id` set
    /// to `volume_id`, oldest first.
    fn scan(dir: &Path, volume_id: &str) -> Vec<(PathBuf, SnapMeta)> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out: Vec<(PathBuf, SnapMeta)> = entries
            .flatten()
            .filter_map(|e| {
                let (taken_unix, reason) = parse_file_name(e.file_name().to_str()?)?;
                let md = e.metadata().ok().filter(fs::Metadata::is_file)?;
                Some((
                    e.path(),
                    SnapMeta {
                        volume_id: volume_id.to_string(),
                        taken_unix,
                        reason,
                        bytes: md.len(),
                    },
                ))
            })
            .collect();
        out.sort_by_key(|(_, m)| m.taken_unix);
        out
    }

    /// Delete temp files left by an interrupted save.
    fn sweep_temps(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().ends_with(TEMP_SUFFIX) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// Write `bytes` to `tmp`, flush to disk, then rename over `target`.
fn write_atomic(tmp: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = fs::File::create(tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, target)
}

/// Snapshots as files under `root` (see the module docs).
#[derive(Debug, Clone)]
pub struct FsStore {
    /// The store directory (`%ProgramData%\Drivecap\snapshots`).
    pub root: PathBuf,
}

impl SnapStore for FsStore {
    fn list(&self, volume_id: &str) -> Vec<SnapMeta> {
        let Ok(dir) = self.volume_dir(volume_id) else {
            return Vec::new();
        };
        Self::scan(&dir, volume_id)
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }

    fn load(&self, meta: &SnapMeta) -> Result<Snapshot, SnapError> {
        let path = self
            .volume_dir(&meta.volume_id)?
            .join(file_name(meta.taken_unix, meta.reason));
        match fs::read(&path) {
            Ok(bytes) => Snapshot::from_json(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(SnapError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, s: &Snapshot) -> Result<(), SnapError> {
        let dir = self.volume_dir(&s.volume_id)?;
        let bytes = s.to_json()?;
        fs::create_dir_all(&dir)?;
        let name = file_name(s.taken_unix, s.reason);
        let tmp = dir.join(format!("{name}{TEMP_SUFFIX}"));
        write_atomic(&tmp, &dir.join(&name), &bytes).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            SnapError::Io(e)
        })
    }

    fn prune(&self, now_unix: i64) -> usize {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        let mut files = Vec::new();
        for e in entries.flatten() {
            let dir = e.path();
            if !dir.is_dir() {
                continue;
            }
            Self::sweep_temps(&dir);
            // The directory name stands in for the volume id: it only
            // groups snapshots per volume here.
            let vol = e.file_name().to_string_lossy().into_owned();
            files.extend(Self::scan(&dir, &vol));
        }
        let metas: Vec<SnapMeta> = files.iter().map(|(_, m)| m.clone()).collect();
        retention_victims(&metas, now_unix)
            .iter()
            .filter_map(|v| files.iter().find(|(_, m)| m == v))
            .filter(|(p, _)| fs::remove_file(p).is_ok())
            .count()
    }
}

/// In-memory [`SnapStore`] for tests (here and in `drivecap-cli`).
pub mod test_mocks {
    use std::cell::RefCell;

    use super::{SnapStore, retention_victims};
    use crate::snapshot::{SnapError, SnapMeta, Snapshot};

    /// Snapshots held in memory; `bytes` is the JSON size.
    #[derive(Debug, Default)]
    pub struct MemStore {
        snaps: RefCell<Vec<Snapshot>>,
    }

    impl MemStore {
        /// An empty store.
        pub fn new() -> Self {
            Self::default()
        }
    }

    fn same(a: &SnapMeta, s: &Snapshot) -> bool {
        a.volume_id == s.volume_id && a.taken_unix == s.taken_unix && a.reason == s.reason
    }

    fn meta(s: &Snapshot) -> SnapMeta {
        s.meta(s.to_json().map_or(0, |b| b.len() as u64))
    }

    impl SnapStore for MemStore {
        fn list(&self, volume_id: &str) -> Vec<SnapMeta> {
            let mut v: Vec<SnapMeta> = self
                .snaps
                .borrow()
                .iter()
                .filter(|s| s.volume_id == volume_id)
                .map(meta)
                .collect();
            v.sort_by_key(|m| m.taken_unix);
            v
        }

        fn load(&self, m: &SnapMeta) -> Result<Snapshot, SnapError> {
            self.snaps
                .borrow()
                .iter()
                .find(|s| same(m, s))
                .cloned()
                .ok_or(SnapError::NotFound)
        }

        fn save(&self, s: &Snapshot) -> Result<(), SnapError> {
            let mut snaps = self.snaps.borrow_mut();
            snaps.retain(|x| !same(&meta(s), x));
            snaps.push(s.clone());
            Ok(())
        }

        fn prune(&self, now_unix: i64) -> usize {
            let metas: Vec<SnapMeta> = self.snaps.borrow().iter().map(meta).collect();
            let victims = retention_victims(&metas, now_unix);
            self.snaps
                .borrow_mut()
                .retain(|s| !victims.iter().any(|v| same(v, s)));
            victims.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::testdata::{VOL, snap};

    const DAY: i64 = 86_400;
    const NOW: i64 = 1_800_000_000;

    fn m(vol: &str, age_days: i64, reason: Reason, bytes: u64) -> SnapMeta {
        SnapMeta {
            volume_id: vol.into(),
            taken_unix: NOW - age_days * DAY,
            reason,
            bytes,
        }
    }

    /// A fresh directory under the repo's `tmp/`.
    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tmp/snap-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn volume_dir_name_is_guid_hex() {
        assert_eq!(
            volume_dir_name(r"\\?\Volume{4C1B2A3D-1111-2222-3333-444455556666}\").expect("ok"),
            "4c1b2a3d111122223333444455556666"
        );
        assert!(volume_dir_name(r"C:\").is_err());
        assert!(volume_dir_name(r"\\?\Volume{..\..\x}\").is_err());
    }

    #[test]
    fn fs_store_save_list_load() {
        let root = scratch("roundtrip");
        let store = FsStore { root: root.clone() };
        let a = snap(NOW - DAY, Reason::Daily, 50, &[(r"C:\", None, 100)]);
        let b = snap(NOW, Reason::Warning, 40, &[(r"C:\", None, 110)]);
        store.save(&b).expect("save b");
        store.save(&a).expect("save a");
        let metas = store.list(VOL);
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].taken_unix, NOW - DAY, "oldest first");
        assert_eq!(metas[1].reason, Reason::Warning);
        assert!(metas[0].bytes > 0);
        assert_eq!(store.load(&metas[1]).expect("load"), b);
        assert!(
            root.join("4c1b2a3d111122223333444455556666")
                .join(format!("{NOW}-warning.json"))
                .is_file()
        );
        assert!(
            store
                .list(r"\\?\Volume{00000000-0000-0000-0000-000000000000}\")
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn save_is_atomic_no_partial_file_on_error() {
        let root = scratch("atomic");
        let store = FsStore { root: root.clone() };
        let s = snap(NOW, Reason::Daily, 1, &[(r"C:\", None, 1)]);
        // A directory squatting on the target name makes the final rename
        // fail after the temp file was fully written.
        let vol_dir = root.join(volume_dir_name(VOL).expect("guid"));
        let target = vol_dir.join(format!("{NOW}-daily.json"));
        fs::create_dir_all(target.join("blocker")).expect("squat");
        assert!(store.save(&s).is_err());
        let left: Vec<String> = fs::read_dir(&vol_dir)
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, [format!("{NOW}-daily.json")], "no temp file left");
        assert!(target.is_dir(), "squatter untouched");
        assert!(store.list(VOL).is_empty(), "nothing half-written is listed");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prune_drops_older_than_56_days() {
        let root = scratch("prune56");
        let store = FsStore { root: root.clone() };
        for age in [0, 55, 56, 90] {
            store
                .save(&snap(NOW - age * DAY, Reason::Warning, 1, &[]))
                .expect("save");
        }
        fs::write(
            root.join(volume_dir_name(VOL).expect("guid"))
                .join("stray.json.tmp"),
            b"partial",
        )
        .expect("stray");
        assert_eq!(store.prune(NOW), 2);
        let ages: Vec<i64> = store
            .list(VOL)
            .iter()
            .map(|m| (NOW - m.taken_unix) / DAY)
            .collect();
        assert_eq!(ages, [55, 0]);
        let names = fs::read_dir(root.join(volume_dir_name(VOL).expect("guid")))
            .expect("dir")
            .count();
        assert_eq!(names, 2, "stray temp file swept");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prune_enforces_250mb_oldest_daily_first() {
        let mb = 1024 * 1024;
        let metas = vec![
            m("C", 10, Reason::Warning, 110 * mb),
            m("C", 9, Reason::Daily, 70 * mb),
            m("C", 8, Reason::Daily, 70 * mb),
            m("C", 1, Reason::Daily, 60 * mb),
            m("D", 2, Reason::Daily, 20 * mb),
        ];
        // 330 MB total: one daily gone leaves 260, two leave 190.
        let victims = retention_victims(&metas, NOW);
        assert_eq!(victims, vec![metas[1].clone(), metas[2].clone()]);

        let heavy = vec![
            m("C", 3, Reason::Warning, 200 * mb),
            m("C", 2, Reason::Warning, 200 * mb),
            m("C", 1, Reason::Daily, 10 * mb),
        ];
        assert_eq!(
            retention_victims(&heavy, NOW),
            vec![heavy[0].clone()],
            "daily is newest (kept); then oldest warning"
        );
        let lone = vec![m("C", 1, Reason::Daily, 300 * mb)];
        assert!(retention_victims(&lone, NOW).is_empty(), "newest survives");
    }

    #[test]
    fn mem_store_prune_matches_retention() {
        let store = test_mocks::MemStore::new();
        store
            .save(&snap(NOW - 60 * DAY, Reason::Daily, 1, &[]))
            .expect("save");
        store.save(&snap(NOW, Reason::Daily, 1, &[])).expect("save");
        assert_eq!(store.prune(NOW), 1);
        assert_eq!(store.list(VOL).len(), 1);
    }
}
