//! The on-disk snapshot format.
//!
//! One [`Snapshot`] per volume per trigger, stored as compact JSON
//! (camelCase field names, like drivecap's config). At the default
//! [`crate::tree::BuildOpts`] a snapshot stays under 2 MB.

use serde::{Deserialize, Serialize};

use crate::tree::VolumeTree;

/// The only snapshot format version this build reads and writes.
pub const SNAPSHOT_VERSION: u32 = 1;

/// Why a snapshot was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    /// The once-a-day snapshot.
    Daily,
    /// Taken when the volume crossed a warning level.
    Warning,
    /// Taken on the user's Refresh.
    Request,
}

impl Reason {
    /// The lowercase name used in file names (`daily`, `warning`,
    /// `request`).
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Daily => "daily",
            Reason::Warning => "warning",
            Reason::Request => "request",
        }
    }

    /// Inverse of [`Reason::as_str`].
    pub fn parse(s: &str) -> Option<Reason> {
        [Reason::Daily, Reason::Warning, Reason::Request]
            .into_iter()
            .find(|r| r.as_str() == s)
    }
}

/// One volume's aggregated tree at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// Format version, [`SNAPSHOT_VERSION`].
    pub version: u32,
    /// The volume GUID path, `\\?\Volume{…}\`.
    pub volume_id: String,
    /// Where the volume is mounted (`C:\`, `C:\dev\`).
    pub mount: String,
    /// When the snapshot was taken, Unix seconds.
    pub taken_unix: i64,
    /// What triggered it.
    pub reason: Reason,
    /// Volume capacity, bytes.
    pub volume_total: u64,
    /// Free bytes when the snapshot was taken.
    pub volume_free: u64,
    /// The aggregated tree.
    pub tree: VolumeTree,
}

/// A stored snapshot's identity and file size, without its tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapMeta {
    /// The volume GUID path (as in [`Snapshot::volume_id`]).
    pub volume_id: String,
    /// When it was taken, Unix seconds.
    pub taken_unix: i64,
    /// What triggered it.
    pub reason: Reason,
    /// Stored size in bytes (counts toward the store's size cap).
    pub bytes: u64,
}

/// Why a snapshot could not be stored or read.
#[derive(Debug, thiserror::Error)]
pub enum SnapError {
    /// Filesystem failure.
    #[error("snapshot I/O: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a valid snapshot.
    #[error("snapshot JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The file's format version is not [`SNAPSHOT_VERSION`].
    #[error("unsupported snapshot version {0}")]
    UnsupportedVersion(u32),
    /// The volume id is not a `\\?\Volume{GUID}\` path.
    #[error("not a volume GUID path: {0}")]
    BadVolumeId(String),
    /// No such snapshot in the store.
    #[error("snapshot not found")]
    NotFound,
}

impl Snapshot {
    /// Compact JSON bytes.
    pub fn to_json(&self) -> Result<Vec<u8>, SnapError> {
        Ok(serde_json::to_vec(self)?)
    }

    /// Parse JSON bytes, rejecting other format versions.
    pub fn from_json(bytes: &[u8]) -> Result<Snapshot, SnapError> {
        let s: Snapshot = serde_json::from_slice(bytes)?;
        if s.version != SNAPSHOT_VERSION {
            return Err(SnapError::UnsupportedVersion(s.version));
        }
        Ok(s)
    }

    /// This snapshot's [`SnapMeta`], `bytes` given by the caller.
    pub fn meta(&self, bytes: u64) -> SnapMeta {
        SnapMeta {
            volume_id: self.volume_id.clone(),
            taken_unix: self.taken_unix,
            reason: self.reason,
            bytes,
        }
    }
}

#[cfg(test)]
pub(crate) mod testdata {
    use super::*;
    use crate::tree::{DirEntry, DirFlags, FileEntry};

    pub(crate) const VOL: &str = r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\";

    /// A snapshot of `dirs` given as `(name, parent, allocated)`.
    pub(crate) fn snap(
        taken_unix: i64,
        reason: Reason,
        free: u64,
        dirs: &[(&str, Option<u32>, u64)],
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
                top_files: vec![FileEntry {
                    path: r"C:\a\big.bin".into(),
                    allocated: 10,
                    modified_unix: 1_700_000_000,
                }],
                metadata_bytes: 5,
                other_users_bytes: 0,
                unresolved_bytes: 0,
                total_allocated: 0,
                bad_cluster_bytes: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testdata::*;
    use super::*;
    use crate::tree::{DirEntry, DirFlags, FileEntry};

    #[test]
    fn roundtrip_json() {
        let s = snap(
            1_700_000_000,
            Reason::Warning,
            123,
            &[(r"C:\", None, 100), ("a", Some(0), 60)],
        );
        let bytes = s.to_json().expect("ser");
        let text = String::from_utf8(bytes.clone()).expect("utf8");
        for key in [
            "\"volumeId\"",
            "\"takenUnix\"",
            "\"topFiles\"",
            "\"warning\"",
        ] {
            assert!(text.contains(key), "{key} in {text}");
        }
        assert_eq!(Snapshot::from_json(&bytes).expect("de"), s);
    }

    #[test]
    fn other_version_is_rejected() {
        let mut s = snap(1, Reason::Daily, 0, &[]);
        s.version = 2;
        let bytes = s.to_json().expect("ser");
        assert!(matches!(
            Snapshot::from_json(&bytes),
            Err(SnapError::UnsupportedVersion(2))
        ));
    }

    #[test]
    fn corrupt_tree_is_rejected() {
        // Folder 1 names itself as parent: would collide with the root key
        // and loop a tree walk.
        let s = snap(1, Reason::Daily, 0, &[(r"C:\", None, 2), ("a", Some(1), 1)]);
        let bytes = s.to_json().expect("ser");
        assert!(matches!(
            Snapshot::from_json(&bytes),
            Err(SnapError::Json(_))
        ));
    }

    #[test]
    fn reason_names_roundtrip() {
        for r in [Reason::Daily, Reason::Warning, Reason::Request] {
            assert_eq!(Reason::parse(r.as_str()), Some(r));
        }
        assert_eq!(Reason::parse("Daily"), None);
    }

    #[test]
    fn size_budget_20k_entries_under_2mb() {
        let mut s = snap(1_700_000_000, Reason::Daily, 1 << 38, &[]);
        s.tree.dirs = (0..20_000u32)
            .map(|i| DirEntry {
                id: i,
                parent: (i > 0).then_some(i / 8),
                name: format!("project-folder-{i:05}"),
                allocated: 67_108_864 + u64::from(i) * 7_919_191,
                files: 10_000 + u64::from(i),
                flags: DirFlags {
                    has_git_dir: i % 50 == 0,
                    ..DirFlags::default()
                },
            })
            .collect();
        s.tree.top_files = (0..500)
            .map(|i| FileEntry {
                path: format!(
                    r"C:\Users\someone\AppData\Local\Packages\Some.Package_8wekyb3d8bbwe\LocalCache\file-{i:04}.bin"
                ),
                allocated: 1_234_567_890,
                modified_unix: 1_700_000_000,
            })
            .collect();
        let len = s.to_json().expect("ser").len();
        assert!(len < 2_000_000, "{len} bytes");
    }
}
