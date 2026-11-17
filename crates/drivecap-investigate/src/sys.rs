//! Win32 adapters: the production [`Env`], free space, and the local UTC
//! offset for dates.

use std::path::PathBuf;

use drivecap_cli::config::VolumeId;
use drivecap_cli::helper::ntfs_volumes;
use drivecap_cli::helper_task::{HelperLauncher, RunStart, Win32TaskLauncher};
use drivecap_cli::paths;
use drivecap_cli::snapshot_requests::write_request_file;
use drivecap_cli::volumes::mount_paths;
use drivecap_snap::snapshot::Reason;
use drivecap_snap::store::{FsStore, SnapStore};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
};
use windows::core::HSTRING;

use crate::session::{Env, VolumeChoice};
use crate::viewmodel::HelperState;

/// The production [`Env`].
pub struct Win32Env {
    store: FsStore,
    launcher: Win32TaskLauncher,
    /// A developer store (`--store-root`): never ask the real helper,
    /// whose snapshots would land elsewhere.
    dev_store: bool,
}

impl Win32Env {
    /// Reading the store at `root`; `dev_store` = not the helper's own
    /// store (dev builds only), so Refresh is refused.
    pub fn new(root: PathBuf, dev_store: bool) -> Self {
        Win32Env {
            store: FsStore::new(root),
            launcher: Win32TaskLauncher,
            dev_store,
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Env for Win32Env {
    fn store(&self) -> &dyn SnapStore {
        &self.store
    }

    fn helper_state(&self) -> HelperState {
        HelperState::from_last_result(&self.launcher.last_result())
    }

    fn start_helper(&self, volume: &str) -> Result<RunStart, String> {
        if self.dev_store {
            return Err("refresh is off for a --store-root store".into());
        }
        let vols = [VolumeId(volume.to_string())];
        write_request_file(&paths::requests_dir(), &vols, Reason::Request, now_ms()).map_err(
            |e| match e.kind() {
                std::io::ErrorKind::NotFound => "the helper's requests folder is missing".into(),
                _ => format!("cannot write the request ({e})"),
            },
        )?;
        self.launcher.run_snapshot().map_err(|e| e.to_string())
    }

    fn rerun_helper(&self) -> Result<RunStart, String> {
        if self.dev_store {
            return Err("refresh is off for a --store-root store".into());
        }
        self.launcher.run_snapshot().map_err(|e| e.to_string())
    }

    fn supported(&self) -> Vec<VolumeChoice> {
        ntfs_volumes()
            .into_iter()
            .map(|v| VolumeChoice {
                id: v.id.0,
                mount: v.mount,
            })
            .collect()
    }

    fn mount_of(&self, volume: &str) -> String {
        mount_paths(volume)
            .into_iter()
            .next()
            .unwrap_or_else(|| volume.to_string())
    }

    fn live_free(&self, volume: &str) -> Option<u64> {
        free_bytes(volume)
    }

    fn now_unix(&self) -> i64 {
        i64::try_from(now_ms() / 1_000).unwrap_or(i64::MAX)
    }

    fn helper_log(&self) -> String {
        paths::helper_log().display().to_string()
    }
}

/// All free bytes on the volume (not the caller's quota), as the helper
/// records them in a snapshot.
pub fn free_bytes(root: &str) -> Option<u64> {
    let mut free = 0u64;
    // SAFETY: the root string outlives the call; `free` is a local.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root), None, None, Some(&mut free)) }.ok()?;
    Some(free)
}

/// 100 ns intervals between 1601-01-01 and 1970-01-01.
const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;

fn to_filetime(unix: i64) -> FILETIME {
    let t = unix
        .saturating_mul(10_000_000)
        .saturating_add(EPOCH_DIFF_100NS) as u64;
    FILETIME {
        dwLowDateTime: t as u32,
        dwHighDateTime: (t >> 32) as u32,
    }
}

fn from_filetime(f: FILETIME) -> i64 {
    let t = (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    (t as i64 - EPOCH_DIFF_100NS) / 10_000_000
}

/// The local UTC offset in seconds at `unix` (DST of that date); 0 when
/// the conversion fails.
pub fn local_offset(unix: i64) -> i64 {
    let ft = to_filetime(unix);
    let (mut utc, mut local, mut back) = (
        SYSTEMTIME::default(),
        SYSTEMTIME::default(),
        FILETIME::default(),
    );
    // SAFETY: every pointer is to a local that outlives the call.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc).is_ok()
            && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok()
            && SystemTimeToFileTime(&local, &mut back).is_ok()
    };
    if ok { from_filetime(back) - unix } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_round_trips() {
        assert_eq!(from_filetime(to_filetime(1_800_000_000)), 1_800_000_000);
    }

    #[test]
    fn local_offset_is_within_a_day() {
        assert!(local_offset(1_800_000_000).abs() <= 14 * 3_600);
    }
}
