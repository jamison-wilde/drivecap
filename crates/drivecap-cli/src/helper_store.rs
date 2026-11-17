//! The helper's protected directory, `%ProgramData%\Drivecap\` (ADR-0004
//! "Trust boundary"), and no-follow file opens inside it.
//!
//! `%ProgramData%` lets standard users create subfolders, so a user could
//! squat `Drivecap\` before install, or plant links in it. The SYSTEM
//! helper therefore creates the directory with an explicit protected DACL
//! and refuses to use it unless its owner is SYSTEM or Administrators and
//! no other account can write to it. Files are opened without following
//! reparse points and rejected when hard-linked.
//!
//! The pure checks ([`check_store_acl`], [`check_file_identity`]) take
//! plain values; the Win32 adapter below gathers them from handles.

use std::fs::File;
use std::os::windows::io::FromRawHandle as _;
use std::path::Path;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_ALWAYS, OPEN_EXISTING,
};
use windows::core::{HSTRING, PWSTR};

use crate::error::{DrivecapError, DrivecapResult};

/// LocalSystem.
pub const SID_SYSTEM: &str = "S-1-5-18";
/// BUILTIN\Administrators.
pub const SID_ADMINS: &str = "S-1-5-32-544";

/// DACL the helper gives `%ProgramData%\Drivecap\` when it creates it:
/// owner SYSTEM, protected (no inheritance from `%ProgramData%`), full
/// access for SYSTEM and Administrators only. The installer (Task 11) adds
/// the owner's read ACE; the helper never widens access itself.
pub const STORE_DIR_SDDL: &str = "O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Rights that let a holder change, replace or re-permission an object.
pub const WRITE_LIKE_RIGHTS: u32 = 0x0000_0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0000_0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x0200_0000 // MAXIMUM_ALLOWED
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const INHERIT_ONLY_ACE: u8 = 0x08;

/// One DACL entry, as plain values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AceInfo {
    pub ace_type: u8,
    pub flags: u8,
    pub mask: u32,
    /// SID string; empty for ACE types whose SID is not parsed.
    pub sid: String,
}

/// Accept the store directory only when its owner is SYSTEM or
/// Administrators and no other SID holds a write-like right on it.
/// Deny and inherit-only ACEs do not grant access to the directory itself
/// and are skipped; any other allow-type ACE (object or callback ACEs) is
/// rejected rather than parsed.
pub fn check_store_acl(owner: &str, aces: &[AceInfo]) -> Result<(), String> {
    let trusted = |sid: &str| sid == SID_SYSTEM || sid == SID_ADMINS;
    if !trusted(owner) {
        return Err(format!("owner {owner} is not SYSTEM or Administrators"));
    }
    for a in aces {
        if a.flags & INHERIT_ONLY_ACE != 0 || a.ace_type == ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        if a.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            return Err(format!("unexpected ACE type {}", a.ace_type));
        }
        if !trusted(&a.sid) && a.mask & WRITE_LIKE_RIGHTS != 0 {
            return Err(format!("{} may write (mask {:#x})", a.sid, a.mask));
        }
    }
    Ok(())
}

/// Accept a file handle only when it is a plain file: not a reparse point,
/// not a directory, exactly one hard link.
pub fn check_file_identity(attributes: u32, links: u32) -> Result<(), String> {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err("is a reparse point".into());
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        return Err("is a directory".into());
    }
    if links != 1 {
        return Err(format!("has {links} hard links"));
    }
    Ok(())
}

/// Create `dir` with [`STORE_DIR_SDDL`] if absent, then [`verify_store_dir`].
/// Run as SYSTEM: an unelevated caller cannot set the SYSTEM owner.
pub fn ensure_store_dir(dir: &Path) -> DrivecapResult<()> {
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `psd` receives a LocalAlloc'd descriptor, freed below after
    // CreateDirectoryW has consumed it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(STORE_DIR_SDDL),
            SDDL_REVISION_1,
            &mut psd,
            None,
        )?;
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: psd.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `sa` and the descriptor it points at outlive the call.
    let created = unsafe { CreateDirectoryW(&HSTRING::from(dir), Some(&sa)) };
    // SAFETY: frees the descriptor allocated above, exactly once.
    let _ = unsafe { LocalFree(Some(HLOCAL(psd.0))) };
    if let Err(e) = created
        && e.code() != ERROR_ALREADY_EXISTS.to_hresult()
    {
        return Err(e.into());
    }
    verify_store_dir(dir)
}

/// Refuse `dir` unless it is a real directory (not a junction) whose
/// owner and DACL pass [`check_store_acl`].
pub fn verify_store_dir(dir: &Path) -> DrivecapResult<()> {
    let refuse = |m: String| DrivecapError::Config(format!("store {}: {m}", dir.display()));
    let h = OwnedHandle::open(
        dir,
        READ_CONTROL | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let info = h.info()?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(refuse("is a reparse point".into()));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(refuse("is not a directory".into()));
    }
    let (owner, aces) = owner_and_dacl(h.0)?;
    check_store_acl(&owner, &aces).map_err(refuse)
}

/// Open (creating if absent) `path` for appending without following a
/// reparse point, and refuse it unless [`check_file_identity`] passes on
/// the opened handle. A file over `max_bytes` is truncated in place
/// (never renamed: a rename as SYSTEM is a move primitive).
pub fn open_no_follow_append(path: &Path, max_bytes: u64) -> DrivecapResult<File> {
    use std::io::{Seek as _, SeekFrom};
    let h = OwnedHandle::open(
        path,
        FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_SHARE_READ,
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let info = h.info()?;
    check_file_identity(info.dwFileAttributes, info.nNumberOfLinks)
        .map_err(|m| DrivecapError::Config(format!("{}: {m}", path.display())))?;
    // SAFETY: ownership of the valid handle moves into the File, which
    // closes it; `into_raw` stops OwnedHandle from closing it too.
    let mut f = unsafe { File::from_raw_handle(h.into_raw().0) };
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if size > max_bytes {
        f.set_len(0).map_err(|e| DrivecapError::io(path, e))?;
    }
    f.seek(SeekFrom::End(0))
        .map_err(|e| DrivecapError::io(path, e))?;
    Ok(f)
}

/// The helper's log handle: ensures and verifies the store directory, then
/// opens `helper.log` no-follow. Any refusal is returned, never worked
/// around (the caller then runs without a log).
pub fn open_helper_log() -> DrivecapResult<File> {
    ensure_store_dir(&crate::paths::program_data_dir())?;
    open_no_follow_append(&crate::paths::helper_log_path(), crate::log::MAX_LOG_BYTES)
}

/// `S-1-…` string for a SID.
pub fn sid_string(sid: PSID) -> DrivecapResult<String> {
    let mut s = PWSTR::null();
    // SAFETY: `sid` is valid for the call; the returned string is freed
    // with LocalFree as documented.
    unsafe {
        ConvertSidToStringSidW(sid, &mut s)?;
        let out = s.to_string();
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out.map_err(|e| DrivecapError::Config(format!("SID string: {e}")))
    }
}

const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const READ_CONTROL: u32 = 0x0002_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;

/// Owner SID and DACL entries of an open handle. A NULL DACL (everyone
/// has full access) is reported as an allow-everything ACE so the check
/// rejects it.
fn owner_and_dacl(h: HANDLE) -> DrivecapResult<(String, Vec<AceInfo>)> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: out-params are valid locals; `owner` and `dacl` point into
    // `psd`, which is read before being freed at the end.
    unsafe {
        let rc = GetSecurityInfo(
            h,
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
        let result = read_owner_and_aces(owner, dacl);
        let _ = LocalFree(Some(HLOCAL(psd.0)));
        result
    }
}

/// # Safety
/// `owner` and `dacl` (if non-null) must point at a live descriptor.
unsafe fn read_owner_and_aces(
    owner: PSID,
    dacl: *mut ACL,
) -> DrivecapResult<(String, Vec<AceInfo>)> {
    let owner = sid_string(owner)?;
    if dacl.is_null() {
        let everyone = AceInfo {
            ace_type: ACCESS_ALLOWED_ACE_TYPE,
            flags: 0,
            mask: u32::MAX,
            sid: "S-1-1-0".into(),
        };
        return Ok((owner, vec![everyone]));
    }
    let mut aces = Vec::new();
    // SAFETY: caller guarantees `dacl` is live; GetAce bounds-checks the index.
    for i in 0..u32::from(unsafe { (*dacl).AceCount }) {
        let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
        unsafe { GetAce(dacl, i, &mut p)? };
        let header = unsafe { &*(p as *const ACE_HEADER) };
        let (mask, sid) = if header.AceType == ACCESS_ALLOWED_ACE_TYPE
            || header.AceType == ACCESS_DENIED_ACE_TYPE
        {
            // Allow and deny ACEs share the ACCESS_ALLOWED_ACE layout.
            let a = unsafe { &*(p as *const ACCESS_ALLOWED_ACE) };
            let sid = PSID(std::ptr::addr_of!(a.SidStart) as *mut core::ffi::c_void);
            (a.Mask, sid_string(sid)?)
        } else {
            (0, String::new())
        };
        aces.push(AceInfo {
            ace_type: header.AceType,
            flags: header.AceFlags,
            mask,
            sid,
        });
    }
    Ok((owner, aces))
}

/// A file handle closed on drop.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn open(
        path: &Path,
        access: u32,
        share: windows::Win32::Storage::FileSystem::FILE_SHARE_MODE,
        disposition: windows::Win32::Storage::FileSystem::FILE_CREATION_DISPOSITION,
        flags: windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
    ) -> DrivecapResult<Self> {
        // SAFETY: path string outlives the call; the handle is owned here.
        let h = unsafe {
            CreateFileW(
                &HSTRING::from(path),
                access,
                share,
                None,
                disposition,
                flags,
                None,
            )?
        };
        Ok(Self(h))
    }

    fn info(&self) -> DrivecapResult<BY_HANDLE_FILE_INFORMATION> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: valid handle; `info` is a writable out-param.
        unsafe { GetFileInformationByHandle(self.0, &mut info)? };
        Ok(info)
    }

    fn into_raw(self) -> HANDLE {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: closes the handle this value owns, exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ace(ty: u8, flags: u8, mask: u32, sid: &str) -> AceInfo {
        AceInfo {
            ace_type: ty,
            flags,
            mask,
            sid: sid.into(),
        }
    }
    const FA: u32 = 0x001F_01FF;
    const FR: u32 = 0x0012_0089;
    const USER: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn system_owned_admin_only_dir_is_trusted() {
        let aces = [ace(0, 0x3, FA, SID_SYSTEM), ace(0, 0x3, FA, SID_ADMINS)];
        assert_eq!(check_store_acl(SID_SYSTEM, &aces), Ok(()));
        assert_eq!(check_store_acl(SID_ADMINS, &aces), Ok(()));
    }

    #[test]
    fn user_owned_dir_is_rejected_even_with_a_clean_dacl() {
        let aces = [ace(0, 0, FA, SID_SYSTEM)];
        assert!(check_store_acl(USER, &aces).is_err());
    }

    #[test]
    fn owner_read_ace_is_allowed() {
        let aces = [ace(0, 0, FA, SID_SYSTEM), ace(0, 0x3, FR, USER)];
        assert_eq!(check_store_acl(SID_SYSTEM, &aces), Ok(()));
    }

    #[test]
    fn any_write_like_right_for_another_sid_is_rejected() {
        for bit in [
            0x2,
            0x4,
            0x10,
            0x40,
            0x100,
            0x1_0000,
            0x4_0000,
            0x8_0000,
            0x4000_0000,
        ] {
            let aces = [
                ace(0, 0, FA, SID_SYSTEM),
                ace(0, 0, FR | bit, "S-1-5-32-545"),
            ];
            assert!(check_store_acl(SID_SYSTEM, &aces).is_err(), "bit {bit:#x}");
        }
    }

    #[test]
    fn inherit_only_and_deny_aces_are_skipped() {
        let aces = [
            ace(0, 0, FA, SID_SYSTEM),
            ace(0, INHERIT_ONLY_ACE | 0x3, FA, "S-1-3-0"),
            ace(1, 0, FA, "S-1-1-0"),
        ];
        assert_eq!(check_store_acl(SID_SYSTEM, &aces), Ok(()));
    }

    #[test]
    fn unparsed_allow_ace_types_are_rejected() {
        let aces = [ace(0, 0, FA, SID_SYSTEM), ace(5, 0, FR, "")];
        assert!(check_store_acl(SID_SYSTEM, &aces).is_err());
    }

    #[test]
    fn plain_single_link_file_passes_identity() {
        assert_eq!(check_file_identity(0x20, 1), Ok(()));
    }

    #[test]
    fn reparse_directory_or_hardlinked_file_fails_identity() {
        assert!(check_file_identity(0x20 | 0x400, 1).is_err());
        assert!(check_file_identity(0x10, 1).is_err());
        assert!(check_file_identity(0x20, 2).is_err());
        assert!(check_file_identity(0x20, 0).is_err());
    }

    #[test]
    fn user_owned_temp_dir_fails_store_verification() {
        let dir = tempfile::tempdir().unwrap();
        let err = verify_store_dir(dir.path()).unwrap_err().to_string();
        // Reaching the owner check proves the handle, GetSecurityInfo and
        // SID conversion all worked.
        assert!(
            err.contains("is not SYSTEM or Administrators"),
            "got: {err}"
        );
    }

    #[test]
    fn plain_file_opens_and_appends() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.log");
        std::fs::write(&p, b"a").unwrap();
        let mut f = open_no_follow_append(&p, 1024).unwrap();
        f.write_all(b"b").unwrap();
        drop(f);
        assert_eq!(std::fs::read(&p).unwrap(), b"ab");
    }

    #[test]
    fn oversized_file_is_truncated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.log");
        std::fs::write(&p, vec![b'x'; 11]).unwrap();
        drop(open_no_follow_append(&p, 10).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        assert!(!dir.path().join("helper.log.1").exists());
    }

    #[test]
    fn hardlinked_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim.txt");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.path().join("helper.log");
        std::fs::hard_link(&target, &link).unwrap();
        assert!(open_no_follow_append(&link, 1).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn directory_is_refused_as_a_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_no_follow_append(dir.path(), 1024).is_err());
    }
}
