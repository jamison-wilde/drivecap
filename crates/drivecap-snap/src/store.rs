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
/// Snapshots dated further than this into the future are deleted (when
/// they are a minority; see [`retention_victims`]).
pub const FUTURE_SLACK_SECS: i64 = 86_400;
/// No real snapshot predates this build (2026-11-01T00:00:00Z): a clock
/// earlier than it is wrong, and no time rule runs.
pub const BUILD_FLOOR_UNIX: i64 = 1_793_491_200;

/// Where snapshots live.
pub trait SnapStore {
    /// This volume's snapshots, oldest first; empty when none or unreadable.
    fn list(&self, volume_id: &str) -> Vec<SnapMeta>;
    /// Read one snapshot.
    fn load(&self, meta: &SnapMeta) -> Result<Snapshot, SnapError>;
    /// Store a snapshot, replacing one with the same volume, time and
    /// reason. Never leaves a partial file behind.
    fn save(&self, s: &Snapshot) -> Result<(), SnapError>;
    /// Apply retention at `now_unix`: what was deleted, and any clock
    /// problem that made retention hold back (log it).
    fn prune(&self, now_unix: i64) -> PruneOutcome;
}

/// Which of `metas` (any mix of volumes) retention deletes at `now_unix`.
///
/// The time rules distrust the clock before acting on it, because one bad
/// boot must not erase eight weeks of history:
/// - with `now_unix` before [`BUILD_FLOOR_UNIX`] neither time rule runs;
/// - per volume, snapshots dated more than [`FUTURE_SLACK_SECS`] after
///   `now_unix` are deleted only when they are a strict minority of that
///   volume's snapshots (else the clock is probably behind);
/// - per volume, snapshots at least [`RETENTION_SECS`] old are deleted
///   unless more than half of that volume's would go at once (the clock
///   probably jumped forward).
///
/// Each skipped rule is reported in [`Retention::clock`]. Then, while the
/// rest exceeds [`STORE_CAP_BYTES`], the oldest dailies go, then the
/// oldest of the other snapshots; each volume's newest snapshot survives
/// the cap.
pub fn retention_victims(metas: &[SnapMeta], now_unix: i64) -> Retention {
    let mut r = Retention::default();
    let mut rest: Vec<SnapMeta> = Vec::new();
    if now_unix < BUILD_FLOOR_UNIX {
        r.clock.push(ClockWarning::BeforeBuildFloor);
        rest = metas.to_vec();
    } else {
        let mut vols: Vec<&str> = metas.iter().map(|m| m.volume_id.as_str()).collect();
        vols.sort_unstable();
        vols.dedup();
        for vol in vols {
            let mine: Vec<&SnapMeta> = metas.iter().filter(|m| m.volume_id == vol).collect();
            let (victims, kept) = apply_time_rules(&mine, now_unix, &mut r.clock);
            r.victims.extend(victims);
            rest.extend(kept);
        }
    }
    r.victims.extend(cap_victims(rest));
    r
}

/// One volume's age and future rules (see [`retention_victims`]):
/// `(victims, kept)`.
fn apply_time_rules(
    mine: &[&SnapMeta],
    now_unix: i64,
    clock: &mut Vec<ClockWarning>,
) -> (Vec<SnapMeta>, Vec<SnapMeta>) {
    let cutoff = now_unix.saturating_sub(RETENTION_SECS);
    let future = now_unix.saturating_add(FUTURE_SLACK_SECS);
    let n = mine.len();
    let n_future = mine.iter().filter(|m| m.taken_unix > future).count();
    let n_aged = mine.iter().filter(|m| m.taken_unix <= cutoff).count();
    let drop_future = n_future * 2 < n;
    let drop_aged = n_aged * 2 <= n;
    let volume_id = || mine.first().map_or(String::new(), |m| m.volume_id.clone());
    if n_future > 0 && !drop_future {
        clock.push(ClockWarning::MostlyFuture {
            volume_id: volume_id(),
        });
    }
    if n_aged > 0 && !drop_aged {
        clock.push(ClockWarning::MostlyAged {
            volume_id: volume_id(),
        });
    }
    mine.iter().map(|m| (*m).clone()).partition(|m| {
        (drop_future && m.taken_unix > future) || (drop_aged && m.taken_unix <= cutoff)
    })
}

/// What retention decided at one `now`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Retention {
    /// Snapshots to delete.
    pub victims: Vec<SnapMeta>,
    /// Time rules skipped because the clock looks wrong (log these).
    pub clock: Vec<ClockWarning>,
}

/// Why retention distrusted the clock and skipped a time rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockWarning {
    /// `now` is before [`BUILD_FLOOR_UNIX`]: no age or future deletion.
    BeforeBuildFloor,
    /// Future-dated snapshots are not a strict minority of this volume's:
    /// the clock is probably behind, so none were deleted as future.
    MostlyFuture {
        /// The volume (as listed; the store directory name for [`FsStore`]).
        volume_id: String,
    },
    /// More than half of this volume's snapshots would age out at once:
    /// the clock probably jumped forward, so none were deleted by age.
    MostlyAged {
        /// The volume, as for [`ClockWarning::MostlyFuture`].
        volume_id: String,
    },
}

/// What [`SnapStore::prune`] did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PruneOutcome {
    /// Snapshots deleted.
    pub deleted: usize,
    /// Clock problems that made retention skip a time rule (log these).
    pub clock: Vec<ClockWarning>,
}

/// The size cap over `rest`: oldest dailies first, then the oldest others,
/// never a volume's newest snapshot.
fn cap_victims(mut rest: Vec<SnapMeta>) -> Vec<SnapMeta> {
    let mut total: u64 = rest.iter().map(|m| m.bytes).sum();
    let mut victims = Vec::new();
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

/// `<taken_unix>-<reason>.json` → its time and reason; only names this
/// store writes (canonical digits, lowercase reason) are accepted.
fn parse_file_name(name: &str) -> Option<(i64, Reason)> {
    let stem = name.strip_suffix(".json")?;
    let (taken, reason) = stem.split_once('-')?;
    if taken.is_empty() || !taken.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed = (taken.parse().ok()?, Reason::parse(reason)?);
    (file_name(parsed.0, parsed.1) == name).then_some(parsed)
}

/// `<taken_unix>-<reason>.json.tmp`: a temp file this store writes.
fn is_own_temp_name(name: &str) -> bool {
    name.strip_suffix(TEMP_SUFFIX)
        .is_some_and(|n| parse_file_name(n).is_some())
}

/// A name this store writes inside a volume directory: a snapshot
/// (`<taken_unix>-<reason>.json`) or its save's temp file.
pub fn is_store_file_name(name: &str) -> bool {
    parse_file_name(name).is_some() || is_own_temp_name(name)
}

/// A volume directory's name as [`volume_dir_name`] writes it: 32
/// lowercase hex digits.
pub fn is_volume_dir_name(name: &str) -> bool {
    name.len() == 32
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A real directory entry, not a symlink or junction (no-follow).
fn is_real_dir(e: &fs::DirEntry) -> bool {
    e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())
}

/// A real file entry, not a symlink (no-follow).
fn is_real_file(e: &fs::DirEntry) -> bool {
    e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink())
}

fn file_name(taken_unix: i64, reason: Reason) -> String {
    format!("{taken_unix}-{}.json", reason.as_str())
}

/// A snapshot's file name in its volume directory,
/// `<taken_unix>-<reason>.json` (for stores that write files their own
/// way, such as the helper's by-handle writer).
pub fn snapshot_file_name(taken_unix: i64, reason: Reason) -> String {
    file_name(taken_unix, reason)
}

/// Suffix of a save's temp file (`<name>.json.tmp`); [`FsStore::prune`]
/// sweeps leftovers with this suffix.
pub const TEMP_SUFFIX: &str = ".tmp";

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
                if !is_real_file(&e) {
                    return None;
                }
                let md = e.metadata().ok()?;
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

    /// Delete this store's own temp files left by an interrupted save
    /// (nothing else, and never through a link).
    fn sweep_temps(dir: &Path, delete: &dyn Fn(&Path) -> bool) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            if is_real_file(&e) && e.file_name().to_str().is_some_and(is_own_temp_name) {
                delete(&e.path());
            }
        }
    }

    /// [`SnapStore::prune`] with every deletion (stale temps and retention
    /// victims) done by `delete`, which returns whether the file went. The
    /// helper passes a no-follow, by-handle delete (ADR-0005).
    pub fn prune_with(&self, now_unix: i64, delete: &dyn Fn(&Path) -> bool) -> PruneOutcome {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return PruneOutcome::default();
        };
        let mut files = Vec::new();
        for e in entries.flatten() {
            let ours = e.file_name().to_str().is_some_and(|n| {
                n.len() == 32 && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
            if !ours || !is_real_dir(&e) {
                continue;
            }
            let dir = e.path();
            Self::sweep_temps(&dir, delete);
            // The directory name stands in for the volume id: it only
            // groups snapshots per volume here.
            let vol = e.file_name().to_string_lossy().into_owned();
            files.extend(Self::scan(&dir, &vol));
        }
        let metas: Vec<SnapMeta> = files.iter().map(|(_, m)| m.clone()).collect();
        let r = retention_victims(&metas, now_unix);
        let deleted = r
            .victims
            .iter()
            .filter_map(|v| files.iter().find(|(_, m)| m == v))
            .filter(|(p, _)| delete(p))
            .count();
        PruneOutcome {
            deleted,
            clock: r.clock,
        }
    }
}

/// Write `bytes` to `tmp`, flush to disk, then rename over `target`.
///
/// A stale temp left by a crash is removed first (`remove_file` deletes a
/// link itself, never its target), and the temp is opened `create_new`, so
/// nothing pre-planted at the temp name is ever followed or written into.
fn write_atomic(tmp: &Path, target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // Absent is fine; anything unremovable (a directory) makes create_new fail.
    let _ = fs::remove_file(tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)?;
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
        // Never write through a symlink or junction planted in the store.
        let t = fs::symlink_metadata(&dir)?.file_type();
        if !t.is_dir() || t.is_symlink() {
            return Err(SnapError::Io(std::io::Error::other(
                "volume directory is not a plain directory",
            )));
        }
        let name = file_name(s.taken_unix, s.reason);
        let tmp = dir.join(format!("{name}{TEMP_SUFFIX}"));
        write_atomic(&tmp, &dir.join(&name), &bytes).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            SnapError::Io(e)
        })
    }

    fn prune(&self, now_unix: i64) -> PruneOutcome {
        self.prune_with(now_unix, &|p| fs::remove_file(p).is_ok())
    }
}

/// In-memory [`SnapStore`] for tests (here and in `drivecap-cli`).
pub mod test_mocks {
    use std::cell::RefCell;

    use super::{PruneOutcome, SnapStore, retention_victims};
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

        fn prune(&self, now_unix: i64) -> PruneOutcome {
            let metas: Vec<SnapMeta> = self.snaps.borrow().iter().map(meta).collect();
            let r = retention_victims(&metas, now_unix);
            self.snaps
                .borrow_mut()
                .retain(|s| !r.victims.iter().any(|v| same(v, s)));
            PruneOutcome {
                deleted: r.victims.len(),
                clock: r.clock,
            }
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
            .join("..")
            .join("..")
            .join("tmp")
            .join("snap-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn store_names_are_only_what_the_store_writes() {
        assert!(is_store_file_name("1800000000-daily.json"));
        assert!(is_store_file_name("1800000000-warning.json.tmp"));
        for bad in [
            "x.json",
            "01800000000-daily.json",
            "1800000000-daily.json.bak",
            "helper.log",
            "",
        ] {
            assert!(!is_store_file_name(bad), "{bad}");
        }
        assert!(is_volume_dir_name("0123456789abcdef0123456789abcdef"));
        for bad in [
            "0123456789ABCDEF0123456789ABCDEF",
            "0123",
            "0123456789abcdef0123456789abcdeg",
            "",
        ] {
            assert!(!is_volume_dir_name(bad), "{bad}");
        }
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
        let vol_dir = root.join(volume_dir_name(VOL).expect("guid"));
        fs::write(vol_dir.join(format!("{NOW}-daily.json.tmp")), b"partial").expect("stray");
        fs::write(vol_dir.join("notes.tmp"), b"not ours").expect("foreign");
        assert_eq!(store.prune(NOW).deleted, 2);
        let ages: Vec<i64> = store
            .list(VOL)
            .iter()
            .map(|m| (NOW - m.taken_unix) / DAY)
            .collect();
        assert_eq!(ages, [55, 0]);
        let mut names: Vec<String> = fs::read_dir(&vol_dir)
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                format!("{}-warning.json", NOW - 55 * DAY),
                format!("{NOW}-warning.json"),
                "notes.tmp".into()
            ],
            "our stray temp swept; a foreign .tmp left alone"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prune_drops_future_dated() {
        let metas = vec![
            SnapMeta {
                taken_unix: NOW + 2 * DAY,
                ..m("C", 0, Reason::Daily, 1)
            },
            SnapMeta {
                taken_unix: NOW + 3_600,
                ..m("C", 0, Reason::Request, 1)
            },
            m("C", 1, Reason::Daily, 1),
        ];
        assert_eq!(
            retention_victims(&metas, NOW).victims,
            vec![metas[0].clone()],
            "a lone snapshot more than a day ahead goes; an hour ahead is kept"
        );
        assert!(retention_victims(&metas, NOW).clock.is_empty());
    }

    /// 2009-01-01: a CMOS reset or a boot before NTP sync.
    const CLOCK_2009: i64 = 1_230_768_000;
    /// 2030-01-01: a clock jumped forward.
    const CLOCK_2030: i64 = 1_893_456_000;

    fn dailies(n: i64) -> Vec<SnapMeta> {
        (0..n).map(|d| m("C", d, Reason::Daily, 1)).collect()
    }

    #[test]
    fn prune_keeps_everything_when_clock_is_before_build_floor() {
        let r = retention_victims(&dailies(30), CLOCK_2009);
        assert!(r.victims.is_empty(), "every snapshot looks future-dated");
        assert_eq!(r.clock, vec![ClockWarning::BeforeBuildFloor]);
    }

    #[test]
    fn prune_keeps_aged_snapshots_when_clock_jumped_forward() {
        let mut metas = dailies(30);
        metas.push(m("D", 1, Reason::Daily, 1));
        let r = retention_victims(&metas, CLOCK_2030);
        assert!(r.victims.is_empty(), "everything looks 3 years old");
        assert_eq!(
            r.clock,
            vec![
                ClockWarning::MostlyAged {
                    volume_id: "C".into()
                },
                ClockWarning::MostlyAged {
                    volume_id: "D".into()
                },
            ]
        );
    }

    #[test]
    fn prune_keeps_future_snapshots_when_they_are_not_a_minority() {
        // Clock behind but past the floor: two of four look future-dated.
        let now = NOW - 30 * DAY;
        let mut metas = dailies(2); // NOW, NOW-1d: both > now + 1 day
        metas.extend([m("C", 40, Reason::Daily, 1), m("C", 41, Reason::Daily, 1)]);
        let r = retention_victims(&metas, now);
        assert!(r.victims.is_empty());
        assert_eq!(
            r.clock,
            vec![ClockWarning::MostlyFuture {
                volume_id: "C".into()
            }]
        );
    }

    #[test]
    fn prune_reports_clock_warnings() {
        let store = test_mocks::MemStore::new();
        store.save(&snap(NOW, Reason::Daily, 1, &[])).expect("save");
        let out = store.prune(CLOCK_2009);
        assert_eq!(out.deleted, 0);
        assert_eq!(out.clock, vec![ClockWarning::BeforeBuildFloor]);
    }

    #[test]
    fn prune_with_routes_every_delete_through_the_deleter() {
        let root = scratch("prune-with");
        let store = FsStore { root: root.clone() };
        store
            .save(&snap(NOW - 60 * DAY, Reason::Daily, 1, &[]))
            .expect("old");
        for d in [3, 2, 1] {
            store
                .save(&snap(NOW - d * DAY, Reason::Daily, 1, &[]))
                .expect("save");
        }
        let vol_dir = root.join(volume_dir_name(VOL).expect("guid"));
        let tmp = vol_dir.join(format!("{NOW}-daily.json.tmp"));
        fs::write(&tmp, b"left by a crash").expect("tmp");
        let asked = std::cell::RefCell::new(Vec::new());
        let out = store.prune_with(NOW, &|p: &Path| {
            asked
                .borrow_mut()
                .push(p.file_name().unwrap().to_string_lossy().into_owned());
            fs::remove_file(p).is_ok()
        });
        assert_eq!(out.deleted, 1);
        let mut asked = asked.into_inner();
        asked.sort();
        assert_eq!(
            asked,
            vec![
                format!("{}-daily.json", NOW - 60 * DAY),
                format!("{NOW}-daily.json.tmp")
            ]
        );
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn save_replaces_a_stale_temp_file() {
        let root = scratch("stale-temp");
        let store = FsStore { root: root.clone() };
        let vol_dir = root.join(volume_dir_name(VOL).expect("guid"));
        fs::create_dir_all(&vol_dir).expect("dir");
        let tmp = vol_dir.join(format!("{NOW}-daily.json.tmp"));
        fs::write(&tmp, b"stale").expect("stale");
        store.save(&snap(NOW, Reason::Daily, 1, &[])).expect("save");
        assert!(!tmp.exists());
        assert_eq!(store.list(VOL).len(), 1);
        // A directory squatting on the temp name is not written through.
        fs::create_dir_all(
            vol_dir
                .join(format!("{}-daily.json.tmp", NOW + 1))
                .join("x"),
        )
        .expect("squat");
        assert!(store.save(&snap(NOW + 1, Reason::Daily, 1, &[])).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn only_strict_snapshot_names_are_listed() {
        let root = scratch("strict");
        let store = FsStore { root: root.clone() };
        store.save(&snap(NOW, Reason::Daily, 1, &[])).expect("save");
        let vol_dir = root.join(volume_dir_name(VOL).expect("guid"));
        for odd in [
            "0123-daily.json",
            "+5-daily.json",
            "5-Daily.json",
            "x.json",
            "-5-daily.json",
        ] {
            fs::write(vol_dir.join(odd), b"{}").expect("odd");
        }
        let metas = store.list(VOL);
        assert_eq!(metas.len(), 1, "{metas:?}");
        assert_eq!(metas[0].taken_unix, NOW);
        let _ = fs::remove_dir_all(root);
    }

    /// A junction planted in the store must not turn the elevated prune
    /// into a deleter elsewhere, nor let save write through it.
    #[cfg(windows)]
    #[test]
    fn prune_and_save_never_follow_junctions() {
        let root = scratch("junction");
        let victim = scratch("junction-victim");
        let store = FsStore {
            root: root.join("store"),
        };
        fs::create_dir_all(&store.root).expect("store root");
        let old = format!("{}-daily.json", NOW - 90 * DAY);
        let tmp = format!("{NOW}-daily.json.tmp");
        fs::write(victim.join(&old), b"{}").expect("victim file");
        fs::write(victim.join(&tmp), b"x").expect("victim temp");
        let link = store.root.join(volume_dir_name(VOL).expect("guid"));
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&victim)
            .output()
            .is_ok_and(|o| o.status.success());
        if !made {
            eprintln!("mklink /J unavailable; skipping");
            return;
        }
        assert_eq!(store.prune(NOW).deleted, 0);
        assert!(
            victim.join(&old).is_file(),
            "nothing deleted through the junction"
        );
        assert!(victim.join(&tmp).is_file());
        assert!(
            store.save(&snap(NOW, Reason::Daily, 1, &[])).is_err(),
            "no write through it"
        );
        assert_eq!(fs::read_dir(&victim).expect("dir").count(), 2);
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(victim);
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
        let victims = retention_victims(&metas, NOW).victims;
        assert_eq!(victims, vec![metas[1].clone(), metas[2].clone()]);

        let heavy = vec![
            m("C", 3, Reason::Warning, 200 * mb),
            m("C", 2, Reason::Warning, 200 * mb),
            m("C", 1, Reason::Daily, 10 * mb),
        ];
        assert_eq!(
            retention_victims(&heavy, NOW).victims,
            vec![heavy[0].clone()],
            "daily is newest (kept); then oldest warning"
        );
        let lone = vec![m("C", 1, Reason::Daily, 300 * mb)];
        assert!(
            retention_victims(&lone, NOW).victims.is_empty(),
            "newest survives"
        );
    }

    #[test]
    fn mem_store_prune_matches_retention() {
        let store = test_mocks::MemStore::new();
        store
            .save(&snap(NOW - 60 * DAY, Reason::Daily, 1, &[]))
            .expect("save");
        store.save(&snap(NOW, Reason::Daily, 1, &[])).expect("save");
        assert_eq!(store.prune(NOW).deleted, 1);
        assert_eq!(store.list(VOL).len(), 1);
    }
}
