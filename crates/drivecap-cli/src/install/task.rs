//! The `\Drivecap\Snapshot` task at install and uninstall (ADR-0004).
//!
//! Any existing `\Drivecap` folder (a previous install, the dev script, or
//! a squatter's) is deleted with everything in it. The folder is then
//! created with its protected descriptor (`CreateFolder(name, sddl)`) and
//! the task registered with its own (`RegisterTask(…, sddl)` with
//! `TASK_DONT_ADD_PRINCIPAL_ACE`), so neither ever exists with the root
//! folder's inherited Authenticated Users write. Both descriptors, the
//! action, the principal and the settings are then read back and checked.

use std::path::Path;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    ACL, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    LookupAccountNameW, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SID_NAME_USE,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ITaskFolder, ITaskService, TASK_ACTION_EXEC, TASK_ACTION_TYPE, TASK_CREATE,
    TASK_DONT_ADD_PRINCIPAL_ACE, TASK_ENUM_HIDDEN, TASK_INSTANCES_IGNORE_NEW,
    TASK_INSTANCES_POLICY, TASK_LOGON_SERVICE_ACCOUNT, TASK_RUNLEVEL_HIGHEST, TASK_RUNLEVEL_TYPE,
    TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HSTRING, Interface as _, PWSTR};

use super::{
    ActionInfo, FOLDER_ALLOWED_MASK, SdInfo, TASK_ALLOWED_MASK, check_actions, check_task_sd,
    task_registration,
};
use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::{SID_SYSTEM, read_owner_and_aces, sid_string};
use crate::helper_task::{ComScope, TASK_FOLDER, TASK_NAME};

/// OWNER_ and DACL_SECURITY_INFORMATION.
const OWNER_AND_DACL: i32 = 0x5;

fn config(m: String) -> DrivecapError {
    DrivecapError::Config(m)
}

fn is_not_found(e: &windows::core::Error) -> bool {
    e.code() == ERROR_FILE_NOT_FOUND.to_hresult() || e.code() == ERROR_PATH_NOT_FOUND.to_hresult()
}

fn connect() -> DrivecapResult<ITaskService> {
    let none = VARIANT::default();
    // SAFETY: plain COM calls; every argument outlives its call.
    unsafe {
        let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        svc.Connect(&none, &none, &none, &none)?;
        Ok(svc)
    }
}

/// Register `\Drivecap\Snapshot` running `exe`, startable by `owner_sid`,
/// replacing any existing `\Drivecap` folder; then verify it. Fails
/// closed: after any error past the deletion of the old folder (a failed
/// registration, or a task that fails its read-back) the folder is
/// deleted again, so no task is left rather than a rejected one.
pub fn register(exe: &Path, owner_sid: &str) -> DrivecapResult<()> {
    let reg = task_registration(exe, owner_sid).map_err(config)?;
    let _com = ComScope::enter();
    let svc = connect()?;
    remove_folder(&svc, TASK_FOLDER)?;
    let result = create_and_verify(&svc, &reg, exe, owner_sid);
    if result.is_err() {
        match remove_folder(&svc, TASK_FOLDER) {
            Ok(()) => println!("install-task: registration failed; no task left behind"),
            Err(e) => println!("install-task: registration failed and cleanup failed too: {e}"),
        }
    }
    result
}

fn create_and_verify(
    svc: &ITaskService,
    reg: &super::TaskRegistration,
    exe: &Path,
    owner_sid: &str,
) -> DrivecapResult<()> {
    let name = TASK_FOLDER.trim_start_matches('\\');
    // SAFETY: COM calls on interfaces we own; arguments outlive the calls.
    unsafe {
        let root = svc.GetFolder(&BSTR::from("\\"))?;
        let folder =
            root.CreateFolder(&BSTR::from(name), &VARIANT::from(reg.folder_sddl.as_str()))?;
        folder.RegisterTask(
            &BSTR::from(TASK_NAME),
            &BSTR::from(reg.xml.as_str()),
            TASK_CREATE.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
            // No user: the definition's principal (S-1-5-18, a SID, so
            // no localised account name) is used.
            &VARIANT::default(),
            &VARIANT::default(),
            TASK_LOGON_SERVICE_ACCOUNT,
            &VARIANT::from(reg.task_sddl.as_str()),
        )?;
    }
    println!(r"install-task: registered {TASK_FOLDER}\{TASK_NAME}");
    verify(svc, exe, owner_sid)
}

/// Delete `\Drivecap\Snapshot` and the `\Drivecap` folder with
/// everything in it; absent is success. Confirms it is gone.
pub fn unregister() -> DrivecapResult<()> {
    let _com = ComScope::enter();
    let svc = connect()?;
    remove_folder(&svc, TASK_FOLDER)?;
    // SAFETY: a COM lookup; the argument outlives the call.
    match unsafe { svc.GetFolder(&BSTR::from(TASK_FOLDER)) } {
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(config(format!("{TASK_FOLDER} still exists after delete"))),
    }
}

/// Delete the folder at `path` (absolute, `\A\B`), its tasks (hidden ones
/// too) and its subfolders, depth first. Absent is success.
fn remove_folder(svc: &ITaskService, path: &str) -> DrivecapResult<()> {
    // SAFETY: COM calls on interfaces we own; arguments outlive the calls.
    unsafe {
        let folder: ITaskFolder = match svc.GetFolder(&BSTR::from(path)) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let tasks = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
        let mut names = Vec::new();
        for i in 1..=tasks.Count()? {
            names.push(tasks.get_Item(&VARIANT::from(i))?.Name()?);
        }
        for n in &names {
            // Stop a running instance first (best effort): a helper must
            // not keep running against a store being rebuilt.
            if let Ok(t) = folder.GetTask(n) {
                let _ = t.Stop(0);
            }
            folder.DeleteTask(n, 0)?;
            println!(r"install-task: deleted task {path}\{n}");
        }
        let subs = folder.GetFolders(0)?;
        let mut sub_names = Vec::new();
        for i in 1..=subs.Count()? {
            sub_names.push(subs.get_Item(&VARIANT::from(i))?.Name()?);
        }
        for n in sub_names {
            remove_folder(svc, &format!(r"{path}\{n}"))?;
        }
        let (parent, name) = path.rsplit_once('\\').unwrap_or(("", path));
        let parent = if parent.is_empty() { "\\" } else { parent };
        svc.GetFolder(&BSTR::from(parent))?
            .DeleteFolder(&BSTR::from(name), 0)?;
        println!("install-task: deleted task folder {path}");
    }
    Ok(())
}

/// Read back what Task Scheduler stored and check it.
fn verify(svc: &ITaskService, exe: &Path, owner_sid: &str) -> DrivecapResult<()> {
    // SAFETY: COM calls on interfaces we own; out-params are locals.
    unsafe {
        let folder = svc.GetFolder(&BSTR::from(TASK_FOLDER))?;
        let fsd = folder.GetSecurityDescriptor(OWNER_AND_DACL)?.to_string();
        check_task_sd(&parse_sddl(&fsd)?, owner_sid, FOLDER_ALLOWED_MASK)
            .map_err(|m| config(format!("folder security descriptor rejected: {m}; {fsd}")))?;
        println!("install-task: folder security descriptor OK: {fsd}");

        let task = folder.GetTask(&BSTR::from(TASK_NAME))?;
        let tsd = task.GetSecurityDescriptor(OWNER_AND_DACL)?.to_string();
        check_task_sd(&parse_sddl(&tsd)?, owner_sid, TASK_ALLOWED_MASK)
            .map_err(|m| config(format!("task security descriptor rejected: {m}; {tsd}")))?;
        println!("install-task: task security descriptor OK: {tsd}");

        let def = task.Definition()?;
        let actions = def.Actions()?;
        let mut count = 0i32;
        actions.Count(&mut count)?;
        let mut infos = Vec::new();
        for i in 1..=count {
            let a = actions.get_Item(i)?;
            let mut kind = TASK_ACTION_TYPE::default();
            a.Type(&mut kind)?;
            let mut info = ActionInfo {
                is_exec: kind == TASK_ACTION_EXEC,
                command: String::new(),
                arguments: String::new(),
                working_dir: String::new(),
            };
            if info.is_exec {
                let e: IExecAction = a.cast()?;
                let (mut p, mut args, mut wd) = (BSTR::new(), BSTR::new(), BSTR::new());
                e.Path(&mut p)?;
                e.Arguments(&mut args)?;
                e.WorkingDirectory(&mut wd)?;
                info.command = p.to_string();
                info.arguments = args.to_string();
                info.working_dir = wd.to_string();
            }
            infos.push(info);
        }
        check_actions(&infos, exe).map_err(|m| config(format!("task action rejected: {m}")))?;
        println!("install-task: action OK: \"{}\" helper", exe.display());

        let principal = def.Principal()?;
        let mut user = BSTR::new();
        principal.UserId(&mut user)?;
        let user = user.to_string();
        let mut level = TASK_RUNLEVEL_TYPE::default();
        principal.RunLevel(&mut level)?;
        let settings = def.Settings()?;
        let mut limit = BSTR::new();
        settings.ExecutionTimeLimit(&mut limit)?;
        let mut policy = TASK_INSTANCES_POLICY::default();
        settings.MultipleInstances(&mut policy)?;
        let limit = limit.to_string();
        if !is_system_account(&user)
            || level != TASK_RUNLEVEL_HIGHEST
            || limit != "PT5M"
            || policy != TASK_INSTANCES_IGNORE_NEW
        {
            return Err(config(format!(
                "task settings rejected: user {user:?}, run level {}, limit {limit}, instances {}",
                level.0, policy.0
            )));
        }
        println!("install-task: principal and settings OK (SYSTEM, highest, PT5M, IgnoreNew)");
    }
    Ok(())
}

/// Whether a task principal's user (a SID string or an account name,
/// possibly localised) is LocalSystem.
fn is_system_account(user: &str) -> bool {
    if user == SID_SYSTEM {
        return true;
    }
    let name = HSTRING::from(user);
    // u64 storage keeps the SID aligned; SECURITY_MAX_SID_SIZE is 68.
    let mut sid = [0u64; 12];
    let mut cb = (sid.len() * 8) as u32;
    let mut domain = [0u16; 256];
    let mut cch = domain.len() as u32;
    let mut used = SID_NAME_USE::default();
    // SAFETY: every buffer is writable for the size passed and outlives
    // the call; the SID is read while `sid` is alive.
    unsafe {
        LookupAccountNameW(
            None,
            &name,
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut cb,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut cch,
            &mut used,
        )
        .is_ok()
            && sid_string(PSID(sid.as_mut_ptr().cast())).is_ok_and(|s| s == SID_SYSTEM)
    }
}

/// Owner, protection and DACL of an SDDL string.
fn parse_sddl(sddl: &str) -> DrivecapResult<SdInfo> {
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `psd` receives a LocalAlloc'd descriptor, freed below; the
    // owner and DACL pointers point into it and are read before that.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut psd,
            None,
        )?;
        let result = (|| {
            let (mut control, mut revision) = (0u16, 0u32);
            GetSecurityDescriptorControl(psd, &mut control, &mut revision)?;
            let mut owner = PSID::default();
            let mut defaulted = windows_core::BOOL(0);
            GetSecurityDescriptorOwner(psd, &mut owner, &mut defaulted)?;
            if owner.is_invalid() {
                return Err(config(format!("no owner in {sddl}")));
            }
            let mut present = windows_core::BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            GetSecurityDescriptorDacl(psd, &mut present, &mut dacl, &mut defaulted)?;
            if !present.as_bool() {
                return Err(config(format!("no DACL in {sddl}")));
            }
            let (owner, aces) = read_owner_and_aces(owner, dacl)?;
            Ok(SdInfo {
                owner,
                protected: control & SE_DACL_PROTECTED.0 != 0,
                aces,
            })
        })();
        let _ = LocalFree(Some(HLOCAL(psd.0)));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_store::{SID_ADMINS, SID_SYSTEM};

    #[test]
    fn parse_sddl_reads_owner_protection_and_aces() {
        let owner = "S-1-5-21-1-2-3-1001";
        let sd = parse_sddl(&super::super::task_sddl(owner)).unwrap();
        assert_eq!(sd.owner, SID_ADMINS);
        assert!(sd.protected);
        let sids: Vec<_> = sd.aces.iter().map(|a| a.sid.as_str()).collect();
        assert_eq!(sids, [SID_SYSTEM, SID_ADMINS, owner]);
        check_task_sd(&sd, owner, TASK_ALLOWED_MASK).unwrap();
        let open = parse_sddl(&format!("O:BAD:(A;;GRGX;;;{owner})")).unwrap();
        assert!(!open.protected);
    }

    #[test]
    fn system_principal_is_recognised_by_sid_or_name() {
        assert!(is_system_account(SID_SYSTEM));
        assert!(is_system_account(r"NT AUTHORITY\SYSTEM"));
        assert!(!is_system_account("S-1-5-19"));
        assert!(!is_system_account(r"NT AUTHORITY\LOCAL SERVICE"));
        assert!(!is_system_account("no-such-account-drivecap"));
    }
}
