//! The helper's protected directory, `%ProgramData%\Drivecap\` (ADR-0005)
//! and no-follow file opens inside it.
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
use windows::Win32::Security as sec;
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
use windows::Win32::System::Threading as threading;
use windows::core::{HSTRING, PWSTR};

use crate::error::{DrivecapError, DrivecapResult};

mod files;
pub use files::*;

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

/// NT SERVICE\TrustedInstaller (owns system folders).
pub const SID_TRUSTED_INSTALLER: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Exit code of `drivecap helper` when the store (or `%ProgramData%`) fails
/// its trust check: "DC" + 0001, above 0xFFFF so Task Scheduler's
/// `LastTaskResult` is not mistaken for a Win32 error. The tray (Task 7)
/// maps it to "snapshot store is insecure: repair the install".
pub const HELPER_EXIT_STORE_REFUSED: i32 = 0x4443_0001;
const _: () = assert!(HELPER_EXIT_STORE_REFUSED > 0xFFFF);

/// Exit code of `drivecap helper` when it cannot take its run lock,
/// `helper.lock` in the verified store root, for any reason but another
/// helper holding it (that one exits 0): "DC" + 0002, "store lock
/// unavailable". The lock is a link, a directory, untrusted, or cannot be
/// created; it persists until a repair recreates the file, so the tray and
/// the window treat it like [`HELPER_EXIT_STORE_REFUSED`] ("repair the
/// install"), never as transient. The run is refused rather than unguarded.
pub const HELPER_EXIT_STORE_LOCK_UNAVAILABLE: i32 = 0x4443_0002;

/// Rights that let a holder replace or re-permission a directory's
/// children without being able to write the directory's own data:
/// checked on `%ProgramData%`, where users may legitimately add folders.
pub const REPLACE_RIGHTS: u32 = 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x0200_0000 // MAXIMUM_ALLOWED
    | 0x1000_0000; // GENERIC_ALL

/// Which owners and rights an object's security descriptor may carry.
#[derive(Debug)]
pub struct AclPolicy {
    /// SIDs that may own the object and hold any right.
    pub trusted: &'static [&'static str],
    /// Rights no other SID may hold.
    pub forbidden: u32,
    /// Whether inherit-only allow ACEs count (they grant rights on
    /// children created later, not on the object itself).
    pub inherit_only_counts: bool,
}

/// Store directories and files: SYSTEM/Administrators-owned, nobody else
/// may write, including through ACEs that children will inherit.
/// `requests\` needs its own policy (Task 6): the owner's add-file right
/// there is expected.
pub const STORE_POLICY: AclPolicy = AclPolicy {
    trusted: &[SID_SYSTEM, SID_ADMINS],
    forbidden: WRITE_LIKE_RIGHTS,
    inherit_only_counts: true,
};

/// `%ProgramData%` itself: users may add folders (that is how squatting
/// happens, handled by [`STORE_POLICY`]), but nobody else may delete,
/// rename or re-permission what is in it.
pub const PARENT_POLICY: AclPolicy = AclPolicy {
    trusted: &[SID_SYSTEM, SID_ADMINS, SID_TRUSTED_INSTALLER],
    forbidden: REPLACE_RIGHTS,
    inherit_only_counts: false,
};

/// Accept an object only when its owner is in `policy.trusted` and no
/// other SID holds a `policy.forbidden` right. Deny ACEs are skipped; any
/// allow-type ACE other than the plain one (object or callback ACEs) is
/// rejected rather than parsed.
pub fn check_acl(owner: &str, aces: &[AceInfo], policy: &AclPolicy) -> Result<(), String> {
    let trusted = |sid: &str| policy.trusted.contains(&sid);
    if !trusted(owner) {
        return Err(format!("owner {owner} is not SYSTEM or Administrators"));
    }
    for a in aces {
        if a.ace_type == ACCESS_DENIED_ACE_TYPE
            || (a.flags & INHERIT_ONLY_ACE != 0 && !policy.inherit_only_counts)
        {
            continue;
        }
        if a.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            return Err(format!("unexpected ACE type {}", a.ace_type));
        }
        if !trusted(&a.sid) && a.mask & policy.forbidden != 0 {
            return Err(format!("{} may write (mask {:#x})", a.sid, a.mask));
        }
    }
    Ok(())
}

/// Rights the owner holds on `requests\` (add-file and synchronize, with
/// no inheritance): create a request, never list, read or delete others.
pub const REQUESTS_OWNER_MASK: u32 = 0x0010_0002;
/// OBJECT_, CONTAINER_, NO_PROPAGATE_ and INHERIT_ONLY_ACE.
const INHERIT_FLAGS: u8 = 0x0F;

/// `requests\`: owned by SYSTEM or Administrators; `owner_sid` may hold at
/// most [`REQUESTS_OWNER_MASK`], through a non-inheritable ACE; every other
/// SID nothing at all (ADR-0005).
pub fn check_requests_acl(owner: &str, aces: &[AceInfo], owner_sid: &str) -> Result<(), String> {
    let trusted = |sid: &str| STORE_POLICY.trusted.contains(&sid);
    if !trusted(owner) {
        return Err(format!("owner {owner} is not SYSTEM or Administrators"));
    }
    for a in aces {
        if a.ace_type == ACCESS_DENIED_ACE_TYPE || trusted(&a.sid) {
            continue;
        }
        if a.ace_type != ACCESS_ALLOWED_ACE_TYPE {
            return Err(format!("unexpected ACE type {}", a.ace_type));
        }
        let owners = a.sid == owner_sid && a.flags & INHERIT_FLAGS == 0;
        let allowed = if owners { REQUESTS_OWNER_MASK } else { 0 };
        if a.mask & !allowed != 0 {
            return Err(format!(
                "{} holds {:#x} (flags {:#x})",
                a.sid, a.mask, a.flags
            ));
        }
    }
    Ok(())
}

/// `S-1-<digits>(-<digits>)+`: safe to splice into an SDDL string or a
/// registry key path.
pub fn is_sid_string(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-1-") else {
        return false;
    };
    s.len() <= 184
        && rest
            .split('-')
            .all(|p| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// SDDL for `snapshots\`: [`STORE_DIR_SDDL`] plus the owner's inheritable
/// read when the owner is known. Pass only [`is_sid_string`] SIDs.
pub fn snapshots_dir_sddl(owner_sid: Option<&str>) -> String {
    match owner_sid {
        Some(sid) => format!("{STORE_DIR_SDDL}(A;OICI;FR;;;{sid})"),
        None => STORE_DIR_SDDL.to_string(),
    }
}

/// SDDL for `requests\`: [`STORE_DIR_SDDL`] plus the owner's
/// non-inheritable add-file ([`REQUESTS_OWNER_MASK`]). Pass only
/// [`is_sid_string`] SIDs.
pub fn requests_dir_sddl(owner_sid: &str) -> String {
    format!("{STORE_DIR_SDDL}(A;;{REQUESTS_OWNER_MASK:#x};;;{owner_sid})")
}

/// Refuse `requests\` unless it is a real directory whose owner and DACL
/// pass [`check_requests_acl`] for `owner_sid`.
pub fn verify_requests_dir(dir: &Path, owner_sid: &str) -> DrivecapResult<()> {
    let (owner, aces) = dir_owner_and_dacl(dir)?;
    check_requests_acl(&owner, &aces, owner_sid)
        .map_err(|m| DrivecapError::Config(format!("store {}: {m}", dir.display())))
}

/// [`check_acl`] with [`STORE_POLICY`].
pub fn check_store_acl(owner: &str, aces: &[AceInfo]) -> Result<(), String> {
    check_acl(owner, aces, &STORE_POLICY)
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
/// `%ProgramData%` is checked first ([`verify_parent_dir`]), so a refusal
/// creates nothing. Run as SYSTEM: an unelevated caller cannot set the
/// SYSTEM owner.
pub fn ensure_store_dir(dir: &Path) -> DrivecapResult<()> {
    create_verified(
        dir,
        STORE_DIR_SDDL,
        &|d| d.parent().map_or(Ok(()), verify_parent_dir),
        &verify_store_dir,
    )
}

/// Create a store subdirectory (`snapshots\`, `requests\`) of an already
/// verified store with `sddl` if absent, then run `check` on it.
pub fn ensure_store_subdir(
    dir: &Path,
    sddl: &str,
    check: &dyn Fn(&Path) -> DrivecapResult<()>,
) -> DrivecapResult<()> {
    create_verified(dir, sddl, &|_| Ok(()), check)
}

/// Reset `dir`'s DACL to the (protected) DACL of `sddl`, re-propagating
/// its inheritable ACEs to everything below, so a stale ACE (a previous
/// owner's read, or none) does not survive (review M-5). `dir` must be a
/// real directory, not a junction. Owner and group are left alone (the
/// caller verifies the owner afterwards).
pub fn reset_dir_dacl(dir: &Path, sddl: &str) -> DrivecapResult<()> {
    use windows::Win32::Security::Authorization::SetNamedSecurityInfoW;
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    };
    dir_owner_and_dacl(dir)?;
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `psd` receives a LocalAlloc'd descriptor, freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut psd,
            None,
        )?;
    }
    let mut present = windows_core::BOOL(0);
    let mut defaulted = windows_core::BOOL(0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `psd` is a valid descriptor; out-params are locals; `dacl`
    // points into `psd`, which outlives its use below.
    let got = unsafe { GetSecurityDescriptorDacl(psd, &mut present, &mut dacl, &mut defaulted) };
    let result = match got {
        Err(e) => Err(e.into()),
        Ok(()) if !present.as_bool() || dacl.is_null() => {
            Err(DrivecapError::Config(format!("SDDL has no DACL: {sddl}")))
        }
        Ok(()) => {
            // SAFETY: the path string and `dacl` outlive the call.
            let rc = unsafe {
                SetNamedSecurityInfoW(
                    &HSTRING::from(dir),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl),
                    None,
                )
            };
            if rc == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(windows::core::Error::from(rc.to_hresult()).into())
            }
        }
    };
    // SAFETY: frees the descriptor allocated above, exactly once.
    let _ = unsafe { LocalFree(Some(HLOCAL(psd.0))) };
    result
}

/// `parent_check(dir)`, then create `dir` with `sddl` unless it exists,
/// then `check(dir)`.
fn create_verified(
    dir: &Path,
    sddl: &str,
    parent_check: &dyn Fn(&Path) -> DrivecapResult<()>,
    check: &dyn Fn(&Path) -> DrivecapResult<()>,
) -> DrivecapResult<()> {
    parent_check(dir)?;
    create_dir_with_sddl(dir, sddl)?;
    check(dir)
}

/// `CreateDirectoryW(dir, sddl)`; an existing entry is left for the
/// caller's check to judge.
fn create_dir_with_sddl(dir: &Path, sddl: &str) -> DrivecapResult<()> {
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `psd` receives a LocalAlloc'd descriptor, freed below after
    // CreateDirectoryW has consumed it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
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
    Ok(())
}

/// Refuse `dir` unless its parent passes [`verify_parent_dir`] and `dir`
/// is a real directory (not a junction) whose owner and DACL pass
/// [`check_store_acl`].
///
/// Store files are then opened by path (not relative to this handle):
/// that is safe only while nobody but SYSTEM/Administrators can delete,
/// rename or re-permission `dir` (checked here) or its entry in the
/// parent (checked by [`verify_parent_dir`]), so the checked directory is
/// the one the path resolves to.
pub fn verify_store_dir(dir: &Path) -> DrivecapResult<()> {
    if let Some(parent) = dir.parent() {
        verify_parent_dir(parent)?;
    }
    verify_dir(dir, &STORE_POLICY)
}

/// Refuse the store's parent (`%ProgramData%`) when it is a junction or
/// lets a non-admin delete, rename or re-permission its children
/// ([`PARENT_POLICY`]).
pub fn verify_parent_dir(dir: &Path) -> DrivecapResult<()> {
    verify_dir(dir, &PARENT_POLICY)
}

fn verify_dir(dir: &Path, policy: &AclPolicy) -> DrivecapResult<()> {
    let (owner, aces) = dir_owner_and_dacl(dir)?;
    check_acl(&owner, &aces, policy)
        .map_err(|m| DrivecapError::Config(format!("store {}: {m}", dir.display())))
}

/// Owner and DACL of `dir`, opened without following a reparse point;
/// refused when it is a junction or not a directory.
pub(crate) fn dir_owner_and_dacl(dir: &Path) -> DrivecapResult<(String, Vec<AceInfo>)> {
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
    owner_and_dacl(h.0)
}

/// Open (creating if absent) a store file for appending without following
/// a reparse point, and refuse it unless, on the opened handle,
/// [`check_file_identity`] passes and its owner and DACL pass
/// [`check_store_acl`] (a squatter's pre-planted file keeps its own owner
/// and explicit ACEs even under a reset parent). A file over `max_bytes`
/// is truncated in place (never renamed: a rename as SYSTEM is a move
/// primitive). Not for request files, which the owner creates (Task 6).
pub fn open_store_append(path: &Path, max_bytes: u64) -> DrivecapResult<File> {
    open_append(path, max_bytes, Some(&STORE_POLICY))
}

/// [`open_store_append`]'s mechanics; `policy: None` skips only the
/// owner/DACL check (tests on user-owned temp files).
fn open_append(path: &Path, max_bytes: u64, policy: Option<&AclPolicy>) -> DrivecapResult<File> {
    use std::io::{Seek as _, SeekFrom};
    let refuse = |m: String| DrivecapError::Config(format!("{}: {m}", path.display()));
    let h = OwnedHandle::open(
        path,
        FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
        FILE_SHARE_READ,
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let info = h.info()?;
    check_file_identity(info.dwFileAttributes, info.nNumberOfLinks).map_err(refuse)?;
    if let Some(policy) = policy {
        let (owner, aces) = owner_and_dacl(h.0)?;
        check_acl(&owner, &aces, policy).map_err(refuse)?;
    }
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
    open_store_append(&crate::paths::helper_log(), crate::log::MAX_LOG_BYTES)
}

/// `dev-helper` builds only (`helper --once --store-root`): [`open_store_append`]
/// without the owner and DACL check, for a developer folder.
#[cfg(feature = "dev-helper")]
pub fn open_dev_append(path: &Path) -> DrivecapResult<File> {
    open_append(path, crate::log::MAX_LOG_BYTES, None)
}

/// (user SID string, token elevated?) for this process.
pub fn token_identity() -> DrivecapResult<(String, bool)> {
    let mut token = HANDLE::default();
    // SAFETY: out-param is a valid local; the handle is closed below.
    unsafe {
        threading::OpenProcessToken(threading::GetCurrentProcess(), sec::TOKEN_QUERY, &mut token)?
    };
    let result = query_token(token);
    // SAFETY: closes the handle opened above, exactly once.
    let _ = unsafe { CloseHandle(token) };
    result
}

fn query_token(token: HANDLE) -> DrivecapResult<(String, bool)> {
    // TOKEN_USER plus its trailing SID; u64 storage keeps pointer alignment.
    let mut buf = vec![0u64; 64];
    let mut len = 0u32;
    // SAFETY: buffer is writable for the byte length passed; the SID
    // pointer inside it is read while `buf` is alive.
    let sid = unsafe {
        sec::GetTokenInformation(
            token,
            sec::TokenUser,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 8) as u32,
            &mut len,
        )?;
        let user = &*(buf.as_ptr() as *const sec::TOKEN_USER);
        sid_string(user.User.Sid)?
    };
    let mut elev = sec::TOKEN_ELEVATION::default();
    // SAFETY: `elev` is a writable TOKEN_ELEVATION of the size passed.
    unsafe {
        sec::GetTokenInformation(
            token,
            sec::TokenElevation,
            Some((&mut elev as *mut sec::TOKEN_ELEVATION).cast()),
            size_of::<sec::TOKEN_ELEVATION>() as u32,
            &mut len,
        )?;
    }
    Ok((sid, elev.TokenIsElevated != 0))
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
pub(crate) fn owner_and_dacl(h: HANDLE) -> DrivecapResult<(String, Vec<AceInfo>)> {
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
pub(crate) unsafe fn read_owner_and_aces(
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
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl OwnedHandle {
    pub(crate) fn open(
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

    pub(crate) fn info(&self) -> DrivecapResult<BY_HANDLE_FILE_INFORMATION> {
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

    fn open_unchecked(path: &Path, max_bytes: u64) -> DrivecapResult<File> {
        open_append(path, max_bytes, None)
    }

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
    fn deny_aces_and_inherit_only_reads_are_skipped() {
        let aces = [
            ace(0, 0, FA, SID_SYSTEM),
            ace(0, INHERIT_ONLY_ACE | 0x3, FR, USER),
            ace(1, 0, FA, "S-1-1-0"),
        ];
        assert_eq!(check_store_acl(SID_SYSTEM, &aces), Ok(()));
    }

    #[test]
    fn inherit_only_write_for_another_sid_fails_the_store_check() {
        // (A;OICIIO;FA;;;AU) grants users every child created later.
        let aces = [
            ace(0, 0, FA, SID_SYSTEM),
            ace(0, INHERIT_ONLY_ACE | 0x3, FA, "S-1-5-11"),
        ];
        assert!(check_store_acl(SID_SYSTEM, &aces).is_err());
    }

    #[test]
    fn parent_policy_allows_users_to_add_but_not_replace() {
        // %ProgramData%: BU may add files/folders and write EA/attributes
        // (0x116); CREATOR OWNER's inherit-only GA applies to children.
        let ok = [
            ace(0, 0x3, FA, SID_SYSTEM),
            ace(0, 0x2, 0x116, "S-1-5-32-545"),
            ace(0, 0x3 | INHERIT_ONLY_ACE, 0x1000_0000, "S-1-3-0"),
        ];
        assert_eq!(check_acl(SID_SYSTEM, &ok, &PARENT_POLICY), Ok(()));
        for bit in [0x40, 0x1_0000, 0x4_0000, 0x8_0000, 0x1000_0000] {
            let bad = [ace(0, 0x3, FA, SID_SYSTEM), ace(0, 0, bit, "S-1-5-32-545")];
            assert!(
                check_acl(SID_SYSTEM, &bad, &PARENT_POLICY).is_err(),
                "bit {bit:#x}"
            );
        }
    }

    #[test]
    fn live_program_data_passes_the_parent_check() {
        verify_parent_dir(&crate::paths::program_data_root()).unwrap();
    }

    #[test]
    fn user_owned_file_is_refused_as_a_store_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.log");
        std::fs::write(&p, b"planted").unwrap();
        let err = open_store_append(&p, 1024).unwrap_err().to_string();
        assert!(
            err.contains("is not SYSTEM or Administrators"),
            "got: {err}"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"planted");
    }

    #[test]
    fn store_refused_exit_code_is_distinctive() {
        // Above 0xFFFF so Task Scheduler cannot render it as a Win32 error
        // (also enforced at compile time next to the constant).
        assert_eq!(HELPER_EXIT_STORE_REFUSED, 0x4443_0001);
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
    fn requests_dir_allows_only_the_owners_add_file() {
        let ok = [
            ace(0, 0x3, FA, SID_SYSTEM),
            ace(0, 0x3, FA, SID_ADMINS),
            ace(0, 0, REQUESTS_OWNER_MASK, USER),
        ];
        assert_eq!(check_requests_acl(SID_SYSTEM, &ok, USER), Ok(()));
        let bad_owner_aces = [
            ace(0, 0, REQUESTS_OWNER_MASK | 0x1, USER), // list directory
            ace(0, 0, REQUESTS_OWNER_MASK | 0x40, USER), // delete child
            ace(0, 0x3, REQUESTS_OWNER_MASK, USER),     // inheritable
            ace(0, INHERIT_ONLY_ACE | 0x1, 0x2, USER),  // write on children
            ace(0, 0, 0x1, "S-1-5-11"),                 // anyone else, even read
            ace(0, 0, REQUESTS_OWNER_MASK, "S-1-5-21-9-9-9-1002"),
            ace(5, 0, 0x1, ""),
        ];
        for bad in bad_owner_aces {
            let aces = [ace(0, 0x3, FA, SID_SYSTEM), bad.clone()];
            assert!(
                check_requests_acl(SID_SYSTEM, &aces, USER).is_err(),
                "{bad:?}"
            );
        }
        assert!(check_requests_acl(USER, &ok, USER).is_err(), "user-owned");
    }

    #[test]
    fn only_sid_strings_pass_the_sid_check() {
        for ok in ["S-1-5-18", USER, "S-1-12-1-1234567890-1-2-3"] {
            assert!(is_sid_string(ok), "{ok}");
        }
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "s-1-5-18",
            "S-1-5-18)(A;;FA;;;WD",
            r"S-1-5\..",
            "S-1-5-99999999999",
        ] {
            assert!(!is_sid_string(bad), "{bad}");
        }
    }

    #[test]
    fn subdir_sddls_carry_the_owner_rights() {
        assert_eq!(
            snapshots_dir_sddl(Some(USER)),
            format!("{STORE_DIR_SDDL}(A;OICI;FR;;;{USER})")
        );
        assert_eq!(snapshots_dir_sddl(None), STORE_DIR_SDDL);
        assert_eq!(
            requests_dir_sddl(USER),
            format!("{STORE_DIR_SDDL}(A;;0x100002;;;{USER})")
        );
    }

    #[test]
    fn reset_dir_dacl_replaces_a_stale_dacl_down_the_tree() {
        // A user-settable SDDL: full control for us, and an inheritable
        // read for Everyone standing in for "the current owner's FR".
        let (me, _) = token_identity().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let snaps = dir.path().join("snapshots");
        std::fs::create_dir_all(snaps.join("vol")).unwrap();
        std::fs::write(snaps.join("vol").join("1-daily.json"), b"{}").unwrap();
        let sddl = format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;WD)");
        reset_dir_dacl(&snaps, &sddl).unwrap();
        let (_, aces) = dir_owner_and_dacl(&snaps).unwrap();
        assert!(
            aces.iter().any(|a| a.sid == "S-1-1-0" && a.mask == FR),
            "{aces:?}"
        );
        let h = OwnedHandle::open(
            &snaps.join("vol").join("1-daily.json"),
            READ_CONTROL,
            FILE_SHARE_READ,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .unwrap();
        let (_, file_aces) = owner_and_dacl(h.0).unwrap();
        assert!(
            file_aces
                .iter()
                .any(|a| a.sid == "S-1-1-0" && a.flags & 0x10 != 0),
            "inherited by children: {file_aces:?}"
        );
        // A missing directory is refused (as is a junction: no-follow check).
        assert!(reset_dir_dacl(&dir.path().join("absent"), &sddl).is_err());
    }

    #[test]
    fn refused_parent_leaves_the_disk_unchanged() {
        // R2-a: the parent check runs before CreateDirectoryW, so a refusal
        // (here: a user-owned parent) creates nothing.
        let parent = tempfile::tempdir().unwrap();
        let store = parent.path().join("Drivecap");
        assert!(ensure_store_dir(&store).is_err());
        assert!(!store.exists(), "store dir was created before the refusal");
        // The same mechanics with an SDDL a user may set: a failing parent
        // check creates nothing, a passing one creates the directory.
        let refuse = |_: &Path| Err(DrivecapError::Config("parent refused".into()));
        let accept = |_: &Path| Ok(());
        let user_sddl = "D:P(A;OICI;FA;;;OW)";
        assert!(create_verified(&store, user_sddl, &refuse, &accept).is_err());
        assert!(!store.exists(), "created before the parent check");
        create_verified(&store, user_sddl, &accept, &accept).unwrap();
        assert!(store.is_dir());
    }

    #[test]
    fn plain_file_opens_and_appends() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.log");
        std::fs::write(&p, b"a").unwrap();
        let mut f = open_unchecked(&p, 1024).unwrap();
        f.write_all(b"b").unwrap();
        drop(f);
        assert_eq!(std::fs::read(&p).unwrap(), b"ab");
    }

    #[test]
    fn oversized_file_is_truncated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("helper.log");
        std::fs::write(&p, vec![b'x'; 11]).unwrap();
        drop(open_unchecked(&p, 10).unwrap());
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
        assert!(open_unchecked(&link, 1).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }

    #[test]
    fn directory_is_refused_as_a_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_unchecked(dir.path(), 1024).is_err());
    }
}
