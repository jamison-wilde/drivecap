//! Handle-based file operations inside the helper's store (ADR-0005):
//! taking request files (read and delete through one no-follow handle),
//! reading admin-only store files, and atomic snapshot writes (temp file,
//! then rename by handle).

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::FromRawHandle as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use drivecap_snap::snapshot::{SnapError, SnapMeta, Snapshot};
use drivecap_snap::store::{
    FsStore, PruneOutcome, SnapStore, TEMP_SUFFIX, snapshot_file_name, volume_dir_name,
};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, FILETIME, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_RENAME_INFO, FILE_SHARE_MODE, FileDispositionInfo,
    FileRenameInfo, OPEN_EXISTING, SetFileInformationByHandle,
};
use windows::core::HSTRING;

use super::{
    AclPolicy, FILE_READ_ATTRIBUTES, OwnedHandle, READ_CONTROL, STORE_POLICY, SYNCHRONIZE,
    check_acl, check_file_identity, dir_owner_and_dacl, owner_and_dacl,
};
use crate::error::{DrivecapError, DrivecapResult};
use crate::snapshot_requests::MAX_REQUEST_BYTES;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const DELETE: u32 = 0x0001_0000;

/// Take one request file: open it without following a reparse point and
/// with no sharing (a file still being written is skipped this run), check
/// on that handle that it is a plain file with one link, read it, and
/// delete it through the same handle.
///
/// `Ok(text)` when read and deleted. `Err(why)` otherwise: a link, a
/// directory or an unopenable entry is left in place; a plain file over
/// [`MAX_REQUEST_BYTES`], not UTF-8, or created more than
/// [`REQUEST_MAX_AGE_SECS`] before `now` (stale: acting on it would label
/// a later snapshot with an old reason) is deleted unread.
pub fn take_request(path: &Path, now: SystemTime) -> Result<String, String> {
    let h = OwnedHandle::open(
        path,
        GENERIC_READ | DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_MODE(0),
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .map_err(|e| format!("not opened ({e}); left in place"))?;
    let info = h.info().map_err(|e| format!("{e}; left in place"))?;
    check_file_identity(info.dwFileAttributes, info.nNumberOfLinks)
        .map_err(|m| format!("{m}; left in place"))?;
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    let created = filetime_to_system(info.ftCreationTime);
    let body = if is_stale(created, now) {
        Err(format!(
            "stale (created over {} h ago); deleted unread",
            REQUEST_MAX_AGE_SECS / 3600
        ))
    } else if size > MAX_REQUEST_BYTES as u64 {
        Err(format!(
            "{size} bytes (limit {MAX_REQUEST_BYTES}); deleted unread"
        ))
    } else {
        read_capped(&h, MAX_REQUEST_BYTES)
            .and_then(|b| String::from_utf8(b).map_err(|_| "not UTF-8; deleted".to_string()))
    };
    delete_on_close(h.0).map_err(|e| format!("delete failed ({e})"))?;
    body
}

/// Request files older than this are discarded unread.
pub const REQUEST_MAX_AGE_SECS: u64 = 6 * 3600;

/// Created more than [`REQUEST_MAX_AGE_SECS`] before `now`. A creation
/// time after `now` (clock moved back) is not stale. The time is the
/// user's to set, so this only ever drops the user's own request.
fn is_stale(created: SystemTime, now: SystemTime) -> bool {
    now.duration_since(created)
        .is_ok_and(|age| age.as_secs() > REQUEST_MAX_AGE_SECS)
}

/// A `FILETIME` (100 ns ticks since 1601) as a `SystemTime`.
fn filetime_to_system(ft: FILETIME) -> SystemTime {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    let since_1601 = std::time::Duration::from_nanos(ticks.saturating_mul(100));
    let unix = since_1601.saturating_sub(std::time::Duration::from_secs(EPOCH_DIFF_SECS));
    SystemTime::UNIX_EPOCH + unix
}

/// Read at most `max + 1` bytes from `h` (one more than allowed, so a file
/// that grew past `max` since its size was read is caught).
fn read_capped(h: &OwnedHandle, max: usize) -> Result<Vec<u8>, String> {
    // SAFETY: borrows the valid handle for these reads; ManuallyDrop keeps
    // the File from closing it (OwnedHandle does).
    let mut f = ManuallyDrop::new(unsafe { File::from_raw_handle(h.0.0) });
    let mut buf = Vec::new();
    (&mut *f)
        .take(max as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read failed ({e}); deleted"))?;
    if buf.len() > max {
        return Err(format!("over {max} bytes; deleted"));
    }
    Ok(buf)
}

/// Mark the file behind `h` for deletion when its last handle closes.
pub(crate) fn delete_on_close(h: HANDLE) -> DrivecapResult<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: `info` is a valid FILE_DISPOSITION_INFO of the size passed.
    unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )?;
    }
    Ok(())
}

/// Read an admin-only store file (`owner.json`): opened no-follow, it must
/// pass [`check_file_identity`] and [`STORE_POLICY`] on that handle and be
/// at most `max_bytes`. `Ok(None)` when it does not exist.
pub fn read_store_file(path: &Path, max_bytes: usize) -> DrivecapResult<Option<Vec<u8>>> {
    read_file(path, max_bytes, Some(&STORE_POLICY))
}

/// [`read_store_file`]'s mechanics; `policy: None` skips only the owner
/// and DACL check (tests on user-owned temp files).
fn read_file(
    path: &Path,
    max_bytes: usize,
    policy: Option<&AclPolicy>,
) -> DrivecapResult<Option<Vec<u8>>> {
    let refuse = |m: String| DrivecapError::Config(format!("{}: {m}", path.display()));
    let h = match OwnedHandle::open(
        path,
        GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
        super::FILE_SHARE_READ,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
    ) {
        Ok(h) => h,
        Err(DrivecapError::Win32(e)) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let info = h.info()?;
    check_file_identity(info.dwFileAttributes, info.nNumberOfLinks).map_err(refuse)?;
    if let Some(policy) = policy {
        let (owner, aces) = owner_and_dacl(h.0)?;
        check_acl(&owner, &aces, policy).map_err(refuse)?;
    }
    read_capped(&h, max_bytes).map(Some).map_err(refuse)
}

fn is_not_found(e: &windows::core::Error) -> bool {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    e.code() == ERROR_FILE_NOT_FOUND.to_hresult() || e.code() == ERROR_PATH_NOT_FOUND.to_hresult()
}

/// Write `bytes` to `dir\name` atomically: a fresh `<name>.tmp` (any stale
/// one deleted through a no-follow handle first), flushed, checked to be a
/// plain single-link file, then renamed over `name` through its own
/// handle. On failure the temp is deleted and `name` is untouched.
pub fn write_store_file(dir: &Path, name: &str, bytes: &[u8]) -> DrivecapResult<()> {
    let tmp = dir.join(format!("{name}{TEMP_SUFFIX}"));
    remove_stale(&tmp)?;
    let h = OwnedHandle::open(
        &tmp,
        GENERIC_WRITE | DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_MODE(0),
        CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let written = write_and_rename(&h, &tmp, &dir.join(name), bytes);
    if written.is_err() {
        // Best effort: the handle closes below either way.
        let _ = delete_on_close(h.0);
    }
    written
}

fn write_and_rename(
    h: &OwnedHandle,
    tmp: &Path,
    target: &Path,
    bytes: &[u8],
) -> DrivecapResult<()> {
    let info = h.info()?;
    check_file_identity(info.dwFileAttributes, info.nNumberOfLinks)
        .map_err(|m| DrivecapError::Config(format!("{}: {m}", tmp.display())))?;
    // SAFETY: borrows the valid handle; ManuallyDrop leaves closing to `h`.
    let mut f = ManuallyDrop::new(unsafe { File::from_raw_handle(h.0.0) });
    f.write_all(bytes).map_err(|e| DrivecapError::io(tmp, e))?;
    f.sync_all().map_err(|e| DrivecapError::io(tmp, e))?;
    rename_by_handle(h.0, target)
}

/// Rename the open file `h` to `target` (full path), replacing it.
fn rename_by_handle(h: HANDLE, target: &Path) -> DrivecapResult<()> {
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let base = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let size = base + (name.len() + 1) * 2;
    // u64 storage keeps the struct's pointer alignment.
    let mut buf = vec![0u64; size.div_ceil(8)];
    let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: `buf` is zeroed, aligned and `size` bytes long, enough for
    // the header plus the name and a NUL; it outlives the call.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = true;
        (*info).FileNameLength = (name.len() * 2) as u32;
        let dst = buf.as_mut_ptr().cast::<u8>().add(base).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
        SetFileInformationByHandle(h, FileRenameInfo, info.cast_const().cast(), size as u32)?;
    }
    Ok(())
}

/// Delete `path` if present, through a no-follow handle (a planted link is
/// deleted as a link, its target untouched).
fn remove_stale(path: &Path) -> DrivecapResult<()> {
    match OwnedHandle::open(
        path,
        DELETE | FILE_READ_ATTRIBUTES,
        FILE_SHARE_MODE(0),
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
    ) {
        Ok(h) => delete_on_close(h.0),
        Err(DrivecapError::Win32(e)) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The helper's run lock in the store root (`helper.lock`).
pub const RUN_LOCK_FILE: &str = "helper.lock";

/// `helper.lock`: owned by SYSTEM or Administrators, and nobody else may
/// hold any right on it. Unlike other store files a read ACE is refused
/// too: whoever can open the file for reading can hold it unshared and
/// stop every run (review I-1). Files the helper creates in the store root
/// inherit its admin-only DACL, so this holds for every lock it creates.
pub const LOCK_POLICY: AclPolicy = AclPolicy {
    trusted: STORE_POLICY.trusted,
    forbidden: u32::MAX,
    inherit_only_counts: true,
};

/// Outcome of [`take_run_lock`].
#[derive(Debug)]
pub enum RunLock {
    /// This process holds the lock; keep the handle open for the run.
    Held(std::os::windows::io::OwnedHandle),
    /// Another handle has the file open (another helper running: only
    /// SYSTEM and Administrators can open it).
    Busy,
    /// The lock could not be taken for any other reason (a missing or
    /// refused store root, a link or directory under the name, an
    /// untrusted owner or DACL): persistent until a repair recreates it.
    Unavailable(DrivecapError),
}

/// Take the helper's run lock at `path` (`%ProgramData%\Drivecap\helper.lock`,
/// in a store root the caller has verified): opened (created if absent)
/// for reading with **no sharing**, without following a reparse point,
/// then checked on that handle to be a plain single-link file passing
/// [`LOCK_POLICY`]. Exclusion comes from an object only administrators
/// can create or open, unlike a `Global\` name any account can squat.
pub fn take_run_lock(path: &Path) -> RunLock {
    take_lock(path, Some(&LOCK_POLICY))
}

/// `dev-helper` builds only (`helper --once --store-root`): [`take_run_lock`]
/// without the owner and DACL check, for a developer folder.
#[cfg(feature = "dev-helper")]
pub fn take_dev_lock(path: &Path) -> RunLock {
    take_lock(path, None)
}

/// [`take_run_lock`]'s mechanics; `policy: None` skips only the owner and
/// DACL check (`--store-root` dev stores, tests on user-owned temp files).
pub(crate) fn take_lock(path: &Path, policy: Option<&AclPolicy>) -> RunLock {
    use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows::Win32::Storage::FileSystem::OPEN_ALWAYS;
    let refuse = |m: String| DrivecapError::Config(format!("{}: {m}", path.display()));
    let h = match OwnedHandle::open(
        path,
        GENERIC_READ | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
        FILE_SHARE_MODE(0),
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
    ) {
        Ok(h) => h,
        Err(DrivecapError::Win32(e)) if e.code() == ERROR_SHARING_VIOLATION.to_hresult() => {
            return RunLock::Busy;
        }
        Err(e) => return RunLock::Unavailable(e),
    };
    let checked = h.info().and_then(|info| {
        check_file_identity(info.dwFileAttributes, info.nNumberOfLinks).map_err(refuse)?;
        if let Some(policy) = policy {
            let (owner, aces) = owner_and_dacl(h.0)?;
            check_acl(&owner, &aces, policy).map_err(refuse)?;
        }
        Ok(())
    });
    match checked {
        // SAFETY: ownership of the valid handle moves into the std
        // OwnedHandle, which closes it; `into_raw` stops ours closing it.
        Ok(()) => RunLock::Held(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(h.into_raw().0)
        }),
        Err(e) => RunLock::Unavailable(e),
    }
}

/// The helper's [`SnapStore`]: [`FsStore`] for listing, loading and
/// retention, with saves through [`write_store_file`] into a volume
/// directory checked on a no-follow handle.
pub struct HelperFsStore {
    fs: FsStore,
    verify_acl: bool,
}

impl HelperFsStore {
    /// The store at `root` (`%ProgramData%\Drivecap\snapshots`), already
    /// verified by the caller; each volume directory must also pass
    /// [`STORE_POLICY`].
    pub fn new(root: impl Into<PathBuf>) -> Self {
        HelperFsStore {
            fs: FsStore::new(root),
            verify_acl: true,
        }
    }

    /// `dev-helper` builds only: a store under a developer folder (`helper --once
    /// --store-root`): volume directories are still checked to be real
    /// directories, but not for their owner and DACL.
    #[cfg(feature = "dev-helper")]
    pub fn unverified(root: impl Into<PathBuf>) -> Self {
        HelperFsStore {
            fs: FsStore::new(root),
            verify_acl: false,
        }
    }

    /// The volume's directory, created (inheriting the store's DACL) if
    /// absent, then checked.
    fn volume_dir(&self, volume_id: &str) -> DrivecapResult<PathBuf> {
        let name = volume_dir_name(volume_id).map_err(|e| DrivecapError::Config(e.to_string()))?;
        let dir = self.fs.root.join(name);
        // SAFETY: the path string outlives the call; default security
        // inherits the store directory's ACEs.
        if let Err(e) = unsafe { CreateDirectoryW(&HSTRING::from(dir.as_path()), None) }
            && e.code() != ERROR_ALREADY_EXISTS.to_hresult()
        {
            return Err(e.into());
        }
        let (owner, aces) = dir_owner_and_dacl(&dir)?;
        if self.verify_acl {
            check_acl(&owner, &aces, &STORE_POLICY)
                .map_err(|m| DrivecapError::Config(format!("store {}: {m}", dir.display())))?;
        }
        Ok(dir)
    }
}

impl SnapStore for HelperFsStore {
    fn list(&self, volume_id: &str) -> Vec<SnapMeta> {
        self.fs.list(volume_id)
    }

    fn load(&self, meta: &SnapMeta) -> Result<Snapshot, SnapError> {
        self.fs.load(meta)
    }

    fn save(&self, s: &Snapshot) -> Result<(), SnapError> {
        let as_io = |e: DrivecapError| SnapError::Io(std::io::Error::other(e.to_string()));
        let bytes = s.to_json()?;
        let dir = self.volume_dir(&s.volume_id).map_err(as_io)?;
        write_store_file(&dir, &snapshot_file_name(s.taken_unix, s.reason), &bytes).map_err(as_io)
    }

    /// Retention through [`FsStore::prune_with`], deleting each file through
    /// a no-follow handle (`FileDispositionInfo`), never by path (ADR-0005).
    fn prune(&self, now_unix: i64) -> PruneOutcome {
        self.fs.prune_with(now_unix, &|p| match remove_stale(p) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("helper: prune could not delete {}: {e}", p.display());
                false
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_is_read_and_deleted_by_handle() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("1.json");
        std::fs::write(&p, br#"{"volumes":[],"reason":"daily"}"#).unwrap();
        assert_eq!(
            take_request(&p, SystemTime::now()).unwrap(),
            r#"{"volumes":[],"reason":"daily"}"#
        );
        assert!(!p.exists());
    }

    #[test]
    fn stale_request_is_deleted_unread() {
        use std::os::windows::fs::FileTimesExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("1.json");
        std::fs::write(&p, br#"{"volumes":[],"reason":"warning"}"#).unwrap();
        let now = SystemTime::now();
        let old = now - std::time::Duration::from_secs(REQUEST_MAX_AGE_SECS + 60);
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_times(std::fs::FileTimes::new().set_created(old))
            .unwrap();
        drop(f);
        let why = take_request(&p, now).unwrap_err();
        assert!(why.contains("stale"), "{why}");
        assert!(!p.exists());
    }

    #[test]
    fn request_age_comes_from_its_creation_time() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let max = REQUEST_MAX_AGE_SECS;
        assert!(!is_stale(t(1_000), t(1_000 + max)));
        assert!(is_stale(t(1_000), t(1_000 + max + 1)));
        // Created "in the future" (clock moved back): not stale.
        assert!(!is_stale(t(9_000), t(1_000)));
    }

    #[test]
    fn hardlinked_request_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let p = dir.path().join("1.json");
        std::fs::hard_link(&victim, &p).unwrap();
        let why = take_request(&p, SystemTime::now()).unwrap_err();
        assert!(why.contains("hard links"), "{why}");
        assert!(p.exists());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn oversized_request_is_deleted_unread() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("1.json");
        std::fs::write(&p, vec![b' '; MAX_REQUEST_BYTES + 1]).unwrap();
        let why = take_request(&p, SystemTime::now()).unwrap_err();
        assert!(why.contains("deleted unread"), "{why}");
        assert!(!p.exists());
    }

    #[test]
    fn directory_request_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("1.json");
        std::fs::create_dir(&p).unwrap();
        assert!(take_request(&p, SystemTime::now()).is_err());
        assert!(p.is_dir());
    }

    #[test]
    fn request_still_open_elsewhere_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("1.json");
        std::fs::write(&p, b"{}").unwrap();
        let _writer = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        assert!(take_request(&p, SystemTime::now()).is_err());
        assert!(p.exists());
    }

    #[test]
    fn store_file_read_refuses_a_user_owned_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("owner.json");
        std::fs::write(&p, b"{}").unwrap();
        let e = read_store_file(&p, 4096).unwrap_err().to_string();
        assert!(e.contains("is not SYSTEM or Administrators"), "{e}");
        assert_eq!(read_file(&p, 4096, None).unwrap().unwrap(), b"{}");
        assert!(read_file(&p, 1, None).is_err(), "over the cap");
        assert_eq!(
            read_store_file(&dir.path().join("absent.json"), 10).unwrap(),
            None
        );
    }

    #[test]
    fn atomic_write_creates_then_replaces_without_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        write_store_file(dir.path(), "a.json", b"one").unwrap();
        write_store_file(dir.path(), "a.json", b"two").unwrap();
        assert_eq!(std::fs::read(dir.path().join("a.json")).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.json")]);
    }

    #[test]
    fn atomic_write_deletes_a_stale_temp_without_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        // A hard link planted at the temp name: removed as a link only.
        std::fs::hard_link(&victim, dir.path().join(format!("a.json{TEMP_SUFFIX}"))).unwrap();
        write_store_file(dir.path(), "a.json", b"new").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert_eq!(std::fs::read(dir.path().join("a.json")).unwrap(), b"new");
    }

    #[test]
    fn run_lock_is_exclusive_while_held() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(RUN_LOCK_FILE);
        let first = take_lock(&p, None);
        assert!(matches!(first, RunLock::Held(_)), "{first:?}");
        assert!(matches!(take_lock(&p, None), RunLock::Busy));
        drop(first);
        assert!(matches!(take_lock(&p, None), RunLock::Held(_)));
    }

    #[test]
    fn run_lock_held_by_any_other_handle_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(RUN_LOCK_FILE);
        std::fs::write(&p, b"").unwrap();
        let other = std::fs::File::open(&p).unwrap();
        assert!(matches!(take_lock(&p, None), RunLock::Busy));
        drop(other);
        assert!(matches!(take_lock(&p, None), RunLock::Held(_)));
    }

    #[test]
    fn run_lock_that_cannot_be_trusted_is_unavailable_not_busy() {
        let dir = tempfile::tempdir().unwrap();
        // A directory squatting the name.
        let p = dir.path().join(RUN_LOCK_FILE);
        std::fs::create_dir(&p).unwrap();
        assert!(matches!(take_lock(&p, None), RunLock::Unavailable(_)));
        // A hard-linked lock file.
        let q = dir.path().join("other.lock");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"").unwrap();
        std::fs::hard_link(&victim, &q).unwrap();
        assert!(matches!(take_lock(&q, None), RunLock::Unavailable(_)));
        // A plain file whose owner the policy does not trust (a user's
        // temp file under the production policy, whatever the token).
        let r = dir.path().join("user.lock");
        let nobody = AclPolicy {
            trusted: &[],
            forbidden: u32::MAX,
            inherit_only_counts: true,
        };
        assert!(matches!(
            take_lock(&r, Some(&nobody)),
            RunLock::Unavailable(_)
        ));
        // A missing folder.
        let s = dir.path().join("gone").join(RUN_LOCK_FILE);
        assert!(matches!(take_lock(&s, None), RunLock::Unavailable(_)));
    }

    #[test]
    fn run_lock_policy_lets_nobody_else_open_it() {
        use super::super::{AceInfo, SID_ADMINS, SID_SYSTEM};
        let ace = |mask: u32, sid: &str| AceInfo {
            ace_type: 0,
            flags: 0x10,
            mask,
            sid: sid.into(),
        };
        let admin_only = [ace(0x001F_01FF, SID_SYSTEM), ace(0x001F_01FF, SID_ADMINS)];
        assert_eq!(check_acl(SID_SYSTEM, &admin_only, &LOCK_POLICY), Ok(()));
        // A read ACE would let its holder open the lock unshared and stop
        // every run: refused, unlike under STORE_POLICY.
        let read = [
            ace(0x001F_01FF, SID_SYSTEM),
            ace(0x0012_0089, "S-1-5-21-1-2-3-1001"),
        ];
        assert!(check_acl(SID_SYSTEM, &read, &LOCK_POLICY).is_err());
        assert_eq!(check_acl(SID_SYSTEM, &read, &STORE_POLICY), Ok(()));
    }

    #[cfg(feature = "dev-helper")]
    #[test]
    fn unverified_store_saves_where_fs_store_lists() {
        use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION};
        let dir = tempfile::tempdir().unwrap();
        let store = HelperFsStore::unverified(dir.path());
        let s = Snapshot {
            version: SNAPSHOT_VERSION,
            volume_id: r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\".into(),
            mount: r"C:\".into(),
            taken_unix: 1_800_000_000,
            reason: Reason::Request,
            volume_total: 10,
            volume_free: 5,
            tree: Default::default(),
        };
        store.save(&s).unwrap();
        let listed = FsStore::new(dir.path()).list(&s.volume_id);
        assert_eq!(listed.len(), 1);
        assert_eq!(store.load(&listed[0]).unwrap(), s);
    }

    #[cfg(feature = "dev-helper")]
    #[test]
    fn helper_store_prunes_through_handles() {
        use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION};
        const NOW: i64 = 1_800_000_000;
        let dir = tempfile::tempdir().unwrap();
        let store = HelperFsStore::unverified(dir.path());
        for days in [60, 3, 2, 1] {
            store
                .save(&Snapshot {
                    version: SNAPSHOT_VERSION,
                    volume_id: r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\".into(),
                    mount: r"C:\".into(),
                    taken_unix: NOW - days * 86_400,
                    reason: Reason::Daily,
                    volume_total: 10,
                    volume_free: 5,
                    tree: Default::default(),
                })
                .unwrap();
        }
        assert_eq!(store.prune(NOW).deleted, 1);
        let left =
            FsStore::new(dir.path()).list(r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\");
        assert_eq!(left.len(), 3);
    }
}
