//! `install-task` / `uninstall-task` orchestration (Win32).

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::HSTRING;

use super::{
    INSTALL_DIR_NAME, check_install_location, check_owner_account, location_chain, store, task,
};
use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::{OwnedHandle, check_acl, owner_and_dacl, token_identity};
use crate::paths;

const READ_CONTROL: u32 = 0x0002_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;

/// `<Program Files>` (the 64-bit known folder; never an MSI property).
pub fn program_files() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramFilesX64, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    // SAFETY: the returned string is freed with CoTaskMemFree as documented.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFilesX64, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        s.map(PathBuf::from)
    }
}

/// `<Program Files>\Drivecap`.
pub fn installed_dir() -> Option<PathBuf> {
    program_files().map(|p| p.join(INSTALL_DIR_NAME))
}

/// `drivecap install-task --owner-sid <SID>`: see the module docs of
/// [`crate::install`]. Run elevated (the MSI runs it as SYSTEM).
pub fn install(owner_sid: &str) -> DrivecapResult<()> {
    println!("install-task: drivecap {}", env!("CARGO_PKG_VERSION"));
    // Before anything changes: a system-context deployment must not
    // re-home the store to SYSTEM or delete the task first.
    check_owner_account(owner_sid).map_err(DrivecapError::Config)?;
    let (me, elevated) = token_identity()?;
    println!("install-task: running as {me}, elevated={elevated}; owner {owner_sid}");
    if !elevated {
        return Err(DrivecapError::Config("must run elevated".into()));
    }
    enable_privileges();
    let exe = std::env::current_exe().map_err(|e| DrivecapError::io("current exe", e))?;
    let pf = program_files()
        .ok_or_else(|| DrivecapError::Config("Program Files folder unknown".into()))?;
    check_install_location(&exe, &pf).map_err(DrivecapError::Config)?;
    verify_location(&exe)?;
    println!("install-task: {} is admin-only writable", exe.display());

    let profile = crate::helper::profile_list_path(owner_sid);
    println!("install-task: owner profile {profile:?}");
    // The old task goes first, so it cannot start the helper against a
    // store being rebuilt; register() creates it afresh afterwards.
    task::unregister()?;
    println!("install-task: old task (if any) stopped and removed");
    store::prepare(&paths::program_data_dir(), owner_sid, profile.as_deref())?;
    println!(
        "install-task: store {} ready",
        paths::program_data_dir().display()
    );
    task::register(&exe, owner_sid)?;
    println!("install-task: done");
    Ok(())
}

/// `drivecap uninstall-task`: delete the task, its folder and the store.
/// Both are attempted; the first failure is returned.
pub fn uninstall() -> DrivecapResult<()> {
    println!("uninstall-task: drivecap {}", env!("CARGO_PKG_VERSION"));
    enable_privileges();
    let task = task::unregister();
    match &task {
        Ok(()) => println!("uninstall-task: task removed"),
        Err(e) => println!("uninstall-task: task removal failed: {e}"),
    }
    let store_dir = paths::program_data_dir();
    let store = store_dir
        .parent()
        .map_or(Ok(()), crate::helper_store::verify_parent_dir)
        .and_then(|()| store::remove_tree(&store_dir));
    match &store {
        Ok(()) => println!("uninstall-task: store {} removed", store_dir.display()),
        Err(e) => println!("uninstall-task: store removal failed: {e}"),
    }
    task.and(store)
}

/// Refuse unless the exe, its folder and every ancestor pass their
/// [`location_chain`] policy and none is a reparse point.
fn verify_location(exe: &Path) -> DrivecapResult<()> {
    for (path, policy) in location_chain(exe) {
        let refuse = |m: String| DrivecapError::Config(format!("{}: {m}", path.display()));
        let h = OwnedHandle::open(
            &path,
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        if h.info()?.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(refuse("is a reparse point".into()));
        }
        let (owner, aces) = owner_and_dacl(h.0)?;
        check_acl(&owner, &aces, policy).map_err(refuse)?;
    }
    Ok(())
}

/// Enable backup, restore and take-ownership, so a squatter's DACL on the
/// old store cannot stop its deletion. Best effort: each failure is
/// printed (the deletion then reports what it could not do).
fn enable_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: out-param is a valid local; the handle is closed below.
    if let Err(e) = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    } {
        println!("install-task: cannot open own token: {e}");
        return;
    }
    for name in [
        "SeBackupPrivilege",
        "SeRestorePrivilege",
        "SeTakeOwnershipPrivilege",
    ] {
        let mut luid = LUID::default();
        // SAFETY: the name outlives the call; `luid` is a writable local.
        let r = unsafe { LookupPrivilegeValueW(None, &HSTRING::from(name), &mut luid) }.and_then(
            |()| {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                // SAFETY: `tp` is a valid one-entry TOKEN_PRIVILEGES.
                unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }
            },
        );
        if let Err(e) = r {
            println!("install-task: cannot enable {name}: {e}");
        }
    }
    // SAFETY: closes the token opened above, exactly once.
    let _ = unsafe { CloseHandle(token) };
}

/// A `log` sink on stdout, which `WixQuietExec` copies into the MSI log.
/// Never a file: as SYSTEM `%TEMP%` is user-writable.
struct StdoutLog;

impl log::Log for StdoutLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            println!("[{}] {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

/// Route `log` macros (the store checks log) to stdout.
pub fn init_stdout_log() {
    static LOG: StdoutLog = StdoutLog;
    if log::set_logger(&LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}
