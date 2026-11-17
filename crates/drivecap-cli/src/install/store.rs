//! The store tree at install (ADR-0005). An existing
//! `%ProgramData%\Drivecap\` is observed without following links
//! ([`observe`]) and kept, with its snapshot history, only when every
//! entry is what the helper creates ([`super::keep::decide`]); then only
//! `requests\`, `helper.log` and `helper.lock` are deleted. Otherwise the whole tree is
//! deleted without following links and recreated with its protected
//! DACLs. Either way `owner.json` is rewritten and every directory is
//! checked as the helper checks it.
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

use super::keep::{ALWAYS_RECREATED, Decision, Kind, Observed, decide_for_owner};
use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::{
    AceInfo, OwnedHandle, delete_on_close, ensure_store_dir, ensure_store_subdir,
    read_owner_and_aces, read_store_file, requests_dir_sddl, reset_dir_dacl, snapshots_dir_sddl,
    verify_parent_dir, verify_requests_dir, verify_store_dir, write_store_file,
};

const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const READ_CONTROL: u32 = 0x0002_0000;
/// Entries observed before giving up on keeping (the helper's own store
/// holds a few hundred).
const MAX_OBSERVED: usize = 10_000;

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

/// Set up the store at `store` for `owner_sid`: keep a trusted existing
/// tree (history survives upgrade and repair), else delete whatever is
/// there and recreate it. Ends with the store root, `snapshots\` (owner
/// may read; DACL reset for this owner), `requests\` (owner may add
/// files) and `owner.json`, each verified as the helper verifies it. The
/// parent (`%ProgramData%`) must pass the helper's parent check first.
pub fn prepare(store: &Path, owner_sid: &str, profile: Option<&str>) -> DrivecapResult<()> {
    let parent = store
        .parent()
        .ok_or_else(|| DrivecapError::Config(format!("{} has no parent", store.display())))?;
    verify_parent_dir(parent)?;
    let lost = "recreating it; snapshot history is lost";
    match observe(store) {
        Ok(None) => println!("install-task: no existing store"),
        Ok(Some(entries)) => match decide_for_owner(&entries, owner_sid, &|| stored_owner(store)) {
            Decision::Keep => {
                let files = entries.iter().filter(|e| e.path.len() == 3).count();
                println!("install-task: keeping the existing store ({files} snapshot files)");
                match keep(store, owner_sid, profile) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        println!("install-task: the kept store failed its setup ({e}); {lost}");
                    }
                }
            }
            Decision::Recreate(why) => {
                println!("install-task: the existing store is not kept ({why}); {lost}");
            }
        },
        Err(e) => println!("install-task: cannot inspect the existing store ({e}); {lost}"),
    }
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

/// The SID in a trusted store's `owner.json` (read through the helper's
/// own no-follow trust check); `None` when missing, unreadable or invalid.
fn stored_owner(store: &Path) -> Option<String> {
    let raw = read_store_file(&store.join(OWNER_JSON), MAX_OWNER_JSON_BYTES).ok()??;
    crate::helper::parse_owner_json(&raw).ok().map(|f| f.sid)
}

/// Keep a trusted store: delete the entries that are always recreated,
/// then [`create`] over what remains.
fn keep(store: &Path, owner_sid: &str, profile: Option<&str>) -> DrivecapResult<()> {
    for name in ALWAYS_RECREATED {
        remove_tree(&store.join(name))?;
    }
    create(store, owner_sid, profile)
}

/// Create whatever is missing and verify everything. `snapshots\`'s DACL
/// is reset for this owner, re-propagating to the kept snapshots, so a
/// previous owner's read does not survive.
fn create(store: &Path, owner_sid: &str, profile: Option<&str>) -> DrivecapResult<()> {
    ensure_store_dir(store)?;
    let sddl = snapshots_dir_sddl(Some(owner_sid));
    ensure_store_subdir(&store.join("snapshots"), &sddl, &|d| {
        reset_dir_dacl(d, &sddl)?;
        verify_store_dir(d)
    })?;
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

/// The existing store as [`Observed`] entries, root first; `None` when
/// absent. Every entry is opened no-follow, read-only, without delete
/// sharing (each directory stays pinned until the walk ends); reparse
/// points are recorded, never entered. Walks down to the snapshot files
/// (depth 3) and does not enter [`ALWAYS_RECREATED`].
pub fn observe(store: &Path) -> DrivecapResult<Option<Vec<Observed>>> {
    let root = long_path(store);
    let Some(h) = open_read(&root)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    let mut pins = Vec::new();
    walk(h, &root, Vec::new(), &mut out, &mut pins)?;
    Ok(Some(out))
}

fn walk(
    h: OwnedHandle,
    path: &Path,
    rel: Vec<String>,
    out: &mut Vec<Observed>,
    pins: &mut Vec<OwnedHandle>,
) -> DrivecapResult<()> {
    let info = h.info()?;
    let attrs = info.dwFileAttributes;
    let kind = if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        Kind::Reparse
    } else if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        Kind::Dir
    } else {
        Kind::File
    };
    let (owner, protected, aces) = security_of(&h)?;
    let descend = kind == Kind::Dir
        && rel.len() < 3
        && !(rel.len() == 1 && ALWAYS_RECREATED.contains(&rel[0].as_str()));
    out.push(Observed {
        path: rel.clone(),
        kind,
        owner,
        protected,
        aces,
        links: info.nNumberOfLinks,
    });
    if out.len() > MAX_OBSERVED {
        return Err(DrivecapError::Config("too many entries".into()));
    }
    if descend {
        for name in list_children(&h, path)? {
            let child = path.join(&name);
            let shown = name.into_string().unwrap_or_else(|n| format!("{n:?}"));
            if let Some(ch) = open_read(&child)? {
                let mut r = rel.clone();
                r.push(shown);
                walk(ch, &child, r, out, pins)?;
            }
        }
        pins.push(h);
    }
    Ok(())
}

/// Open an entry no-follow to read its attributes, security and (for a
/// directory) children, without delete sharing. `None` when absent.
fn open_read(path: &Path) -> DrivecapResult<Option<OwnedHandle>> {
    open_no_follow(
        path,
        READ_CONTROL | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
    )
}

/// Owner, `SE_DACL_PROTECTED` and DACL of an open handle.
fn security_of(h: &OwnedHandle) -> DrivecapResult<(String, bool, Vec<AceInfo>)> {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    };
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: out-params are locals; `owner` and `dacl` point into `psd`,
    // read before it is freed below.
    unsafe {
        let rc = GetSecurityInfo(
            h.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut psd),
        );
        if rc != ERROR_SUCCESS {
            return Err(windows::core::Error::from(rc.to_hresult()).into());
        }
        let (mut control, mut revision) = (0u16, 0u32);
        let result = GetSecurityDescriptorControl(psd, &mut control, &mut revision)
            .map_err(DrivecapError::from)
            .and_then(|()| read_owner_and_aces(owner, dacl))
            .map(|(o, a)| (o, control & SE_DACL_PROTECTED.0 != 0, a));
        let _ = LocalFree(Some(HLOCAL(psd.0)));
        result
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
    open_no_follow(
        path,
        DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
    )
}

/// `CreateFileW` no-follow with backup semantics and read/write (never
/// delete) sharing; `None` when absent.
fn open_no_follow(path: &Path, access: u32) -> DrivecapResult<Option<OwnedHandle>> {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    match OwnedHandle::open(
        path,
        access,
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
    fn observe_records_the_tree_without_entering_links_or_requests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Drivecap");
        let vol = "0123456789abcdef0123456789abcdef";
        std::fs::create_dir_all(root.join("snapshots").join(vol)).unwrap();
        std::fs::create_dir_all(root.join("requests").join("sub")).unwrap();
        std::fs::write(
            root.join("snapshots")
                .join(vol)
                .join("1800000000-daily.json"),
            b"{}",
        )
        .unwrap();
        std::fs::write(root.join("owner.json"), b"{}").unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("secret.txt"), b"x").unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("snapshots").join("j"))
            .arg(&target)
            .output()
            .unwrap();
        assert!(status.status.success(), "mklink /J failed: {status:?}");

        let entries = observe(&root).unwrap().expect("present");
        let mut paths: Vec<String> = entries.iter().map(|e| e.path.join("/")).collect();
        paths.sort();
        let want = [
            "",
            "owner.json",
            "requests",
            "snapshots",
            "snapshots/0123456789abcdef0123456789abcdef",
            "snapshots/0123456789abcdef0123456789abcdef/1800000000-daily.json",
            "snapshots/j",
        ];
        assert_eq!(paths, want);
        let j = entries
            .iter()
            .find(|e| e.path.last().is_some_and(|n| n == "j"))
            .unwrap();
        assert_eq!(j.kind, Kind::Reparse);
        let file = entries.iter().find(|e| e.path.len() == 3).unwrap();
        assert_eq!((file.kind, file.links), (Kind::File, 1));
        // Owned by the (unelevated) test user, with a junction: not kept.
        assert!(matches!(
            super::super::keep::decide(&entries),
            Decision::Recreate(_)
        ));
        assert!(observe(&dir.path().join("absent")).unwrap().is_none());
    }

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
