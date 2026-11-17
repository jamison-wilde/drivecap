//! The store tree at install: delete whatever is at
//! `%ProgramData%\Drivecap\` without following links, then recreate it
//! with its protected DACLs and `owner.json` (ADR-0005).
//!
//! Deletion walks by handle. Every directory is opened no-follow and
//! without `FILE_SHARE_DELETE`, so while it is being emptied nobody can
//! rename it or swap it for a junction; children are listed through that
//! handle and opened by `<dir path>\<name>`, which can only resolve
//! through the pinned directory. A reparse point (junction, symlink,
//! mount point) is deleted as itself and never entered; a hard link loses
//! only its own name. Backup semantics, with the backup and restore
//! privileges the caller enables, get through a squatter's DACL.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::ERROR_NO_MORE_FILES;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileDispositionInfoEx, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
    GetFileInformationByHandleEx, OPEN_EXISTING, SetFileInformationByHandle,
};

use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::{
    OwnedHandle, delete_on_close, ensure_store_dir, ensure_store_subdir, read_store_file,
    requests_dir_sddl, snapshots_dir_sddl, verify_parent_dir, verify_requests_dir,
    verify_store_dir, write_store_file,
};

const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Deeper than any store the helper writes (`snapshots\<volume>\<file>`);
/// a squatter's deeper tree fails the install rather than the stack.
const MAX_DEPTH: usize = 32;
/// Entries per directory, likewise.
const MAX_ENTRIES: usize = 100_000;
/// Re-list a directory this many times when entries keep appearing.
const MAX_PASSES: usize = 4;
/// Delete-and-recreate attempts, in case the name is squatted again
/// between the two.
const ATTEMPTS: usize = 3;
const OWNER_JSON: &str = "owner.json";
const MAX_OWNER_JSON_BYTES: usize = 4096;

/// Delete the tree at `store` (if any) and recreate it for `owner_sid`:
/// the store root, `snapshots\` (owner may read), `requests\` (owner may
/// add files) and `owner.json`, each verified as the helper verifies it.
/// The parent (`%ProgramData%`) must pass the helper's parent check first.
pub fn recreate(store: &Path, owner_sid: &str, profile: Option<&str>) -> DrivecapResult<()> {
    let parent = store
        .parent()
        .ok_or_else(|| DrivecapError::Config(format!("{} has no parent", store.display())))?;
    verify_parent_dir(parent)?;
    let mut last = None;
    for attempt in 1..=ATTEMPTS {
        remove_tree(store)?;
        match create(store, owner_sid, profile) {
            Ok(()) => return Ok(()),
            Err(e) => {
                println!("install-task: store attempt {attempt} failed: {e}");
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| DrivecapError::Config("store not created".into())))
}

fn create(store: &Path, owner_sid: &str, profile: Option<&str>) -> DrivecapResult<()> {
    ensure_store_dir(store)?;
    ensure_store_subdir(
        &store.join("snapshots"),
        &snapshots_dir_sddl(Some(owner_sid)),
        &verify_store_dir,
    )?;
    ensure_store_subdir(
        &store.join("requests"),
        &requests_dir_sddl(owner_sid),
        &|d| verify_requests_dir(d, owner_sid),
    )?;
    let bytes = super::owner_json(owner_sid, profile).map_err(DrivecapError::Config)?;
    write_store_file(store, OWNER_JSON, &bytes)?;
    // Read back through the helper's own trust check.
    match read_store_file(&store.join(OWNER_JSON), MAX_OWNER_JSON_BYTES)? {
        Some(back) if back == bytes => Ok(()),
        _ => Err(DrivecapError::Config(
            "owner.json did not read back as written".into(),
        )),
    }
}

/// `\\?\` form of an absolute drive path, so a squatter's deep tree
/// cannot exceed `MAX_PATH`.
fn long_path(p: &Path) -> PathBuf {
    let s = p.as_os_str().to_string_lossy();
    if s.starts_with(r"\\") {
        p.to_path_buf()
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}

/// Delete `path` and everything under it without following links. Absent
/// is success.
pub fn remove_tree(path: &Path) -> DrivecapResult<()> {
    let path = long_path(path);
    match open_entry(&path)? {
        Some(h) => remove_open(&h, &path, 0),
        None => Ok(()),
    }
}

/// Open an entry no-follow for listing and deletion, without delete
/// sharing (pinning its name while held). `None` when absent.
fn open_entry(path: &Path) -> DrivecapResult<Option<OwnedHandle>> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    match OwnedHandle::open(
        path,
        DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    ) {
        Ok(h) => Ok(Some(h)),
        Err(DrivecapError::Win32(e))
            if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn remove_open(h: &OwnedHandle, path: &Path, depth: usize) -> DrivecapResult<()> {
    let attrs = h.info()?.dwFileAttributes;
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let is_link = attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    if is_dir && !is_link {
        if depth >= MAX_DEPTH {
            return Err(DrivecapError::Config(format!(
                "{} is nested too deep",
                path.display()
            )));
        }
        for _ in 0..MAX_PASSES {
            let names = list_children(h, path)?;
            if names.is_empty() {
                break;
            }
            for name in names {
                let child = path.join(name);
                if let Some(ch) = open_entry(&child)? {
                    remove_open(&ch, &child, depth + 1)?;
                }
            }
        }
    }
    delete_now(h).map_err(|e| DrivecapError::Config(format!("delete {}: {e}", path.display())))
}

/// Delete through the handle, removing the name at once (POSIX
/// semantics) and ignoring a read-only attribute; falls back to
/// delete-on-close where the extended call is unsupported.
fn delete_now(h: &OwnedHandle) -> DrivecapResult<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
        ),
    };
    // SAFETY: `info` is a valid FILE_DISPOSITION_INFO_EX of the size passed.
    let ex = unsafe {
        SetFileInformationByHandle(
            h.0,
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    match ex {
        Ok(()) => Ok(()),
        Err(_) => delete_on_close(h.0),
    }
}

/// Names in the directory behind `h`, without `.` and `..`, listed
/// through the handle.
fn list_children(h: &OwnedHandle, path: &Path) -> DrivecapResult<Vec<OsString>> {
    const NAME_OFFSET: usize = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
    // u64 storage keeps the records' 8-byte alignment.
    let mut buf = vec![0u64; 8192];
    let mut names = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is writable for the byte length passed.
        let got = unsafe {
            GetFileInformationByHandleEx(
                h.0,
                class,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
            )
        };
        match got {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
            Err(e) => return Err(e.into()),
        }
        class = FileFullDirectoryInfo;
        let bytes = buf.len() * 8;
        let base = buf.as_ptr().cast::<u8>();
        let mut off = 0usize;
        loop {
            if off + NAME_OFFSET > bytes {
                break;
            }
            // SAFETY: the kernel filled `buf` with a chain of
            // FILE_FULL_DIR_INFO records; `off` follows NextEntryOffset and
            // is bounds-checked against the buffer, as is each name.
            let (next, name) = unsafe {
                let rec = &*base.add(off).cast::<FILE_FULL_DIR_INFO>();
                let len = rec.FileNameLength as usize / 2;
                if off + NAME_OFFSET + len * 2 > bytes {
                    break;
                }
                let p = base.add(off + NAME_OFFSET).cast::<u16>();
                (
                    rec.NextEntryOffset as usize,
                    OsString::from_wide(std::slice::from_raw_parts(p, len)),
                )
            };
            if name != "." && name != ".." {
                names.push(name);
            }
            if next == 0 {
                break;
            }
            off += next;
        }
        if names.len() > MAX_ENTRIES {
            return Err(DrivecapError::Config(format!(
                "{} holds too many entries",
                path.display()
            )));
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_tree_deletes_a_nested_tree_and_absent_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Drivecap");
        std::fs::create_dir_all(root.join(r"snapshots\vol")).unwrap();
        std::fs::write(root.join("helper.log"), b"x").unwrap();
        std::fs::write(root.join(r"snapshots\vol\a.snap"), b"y").unwrap();
        let ro = root.join("readonly.txt");
        std::fs::write(&ro, b"z").unwrap();
        let mut perms = std::fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro, perms).unwrap();
        remove_tree(&root).unwrap();
        assert!(!root.exists());
        remove_tree(&root).unwrap();
    }

    #[test]
    fn remove_tree_deletes_a_link_but_not_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();
        let root = dir.path().join("Drivecap");
        std::fs::create_dir(&root).unwrap();
        // A junction needs no privilege (unlike a symlink).
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("j"))
            .arg(&target)
            .output()
            .unwrap();
        assert!(status.status.success(), "mklink /J failed: {status:?}");
        std::fs::hard_link(target.join("keep.txt"), root.join("hard.txt")).unwrap();
        remove_tree(&root).unwrap();
        assert!(!root.exists());
        assert_eq!(std::fs::read(target.join("keep.txt")).unwrap(), b"keep");
    }

    #[test]
    fn remove_tree_on_a_junction_root_deletes_only_the_junction() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();
        let root = dir.path().join("Drivecap");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&root)
            .arg(&target)
            .output()
            .unwrap();
        assert!(status.status.success(), "mklink /J failed: {status:?}");
        remove_tree(&root).unwrap();
        assert!(std::fs::symlink_metadata(&root).is_err());
        assert!(target.join("keep.txt").exists());
    }
}
