//! `drivecap install-task` / `uninstall-task`: what the per-machine MSI
//! runs, as SYSTEM, to set up and tear down the snapshot helper
//! (ADR-0004, ADR-0005).
//!
//! Install, repair, reinstall and upgrade all do the same:
//! 1. refuse unless this exe is `<Program Files>\Drivecap\drivecap.exe`
//!    and the exe, its folder and every ancestor are admin-only writable;
//! 2. stop and remove the old task, then keep an existing
//!    `%ProgramData%\Drivecap\` tree only when it passes the no-follow trust
//!    check and was recorded for the same owner (`install/keep.rs`: the
//!    snapshot history survives; `requests\`, `helper.log` and
//!    `helper.lock` are deleted); otherwise delete it without following
//!    links (a squatter's tree, or another owner's) and recreate it with
//!    its protected DACLs. Either way, write `owner.json`;
//! 3. create the `\Drivecap` task folder with its protected security
//!    descriptor, register `\Drivecap\Snapshot` with its own (neither ever
//!    exists unprotected), then read both back and check them and the
//!    task's action and settings.
//!
//! Any failure exits non-zero, which fails (and rolls back) the install.
//! Registration fails closed: a failure after the old task is gone
//! deletes the `\Drivecap` folder again, so a failed repair or upgrade
//! leaves no task (ADR-0004 Consequences).
//!
//! Output goes to stdout only, which the MSI's `WixQuietExec` copies into
//! the install log: never `%TEMP%` (as SYSTEM that is the user-writable
//! `C:\Windows\Temp`).
//!
//! This file holds the pure parts: the task XML and security
//! descriptors, and the checks applied to what Windows stored. The Win32
//! side is in `install/`.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::helper_store::{
    AceInfo, AclPolicy, SID_ADMINS, SID_SYSTEM, SID_TRUSTED_INSTALLER, is_sid_string,
};

mod keep;
mod store;
mod task;
mod win32;

pub use win32::{init_stdout_log, install, installed_dir, program_files, uninstall};

/// The task action's arguments: exactly this, nothing a caller of `Run`
/// can extend (ADR-0004 hard rule 2).
pub const HELPER_ACTION_ARGS: &str = "helper";

/// File name of the tray / helper exe.
pub const EXE_NAME: &str = "drivecap.exe";

/// Name of the install folder under Program Files.
pub const INSTALL_DIR_NAME: &str = "Drivecap";

/// `\Drivecap` folder: SYSTEM and Administrators full, the owner read
/// (enough to open the folder and reach the task). Owner BA: an owner
/// implicitly holds `WRITE_DAC`, so never the user. `P`: nothing is
/// inherited from the root folder, whose inheritable ACEs grant
/// Authenticated Users write (ADR-0004).
pub fn folder_sddl(owner_sid: &str) -> String {
    format!("O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;{owner_sid})")
}

/// `\Drivecap\Snapshot`: as [`folder_sddl`], with read + execute (run)
/// for the owner.
pub fn task_sddl(owner_sid: &str) -> String {
    format!("O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;{owner_sid})")
}

/// Rights the owner may hold on the folder. Task Scheduler stores generic
/// rights mapped to file-style rights, so both spellings are accepted:
/// GR | FILE_GENERIC_READ.
pub const FOLDER_ALLOWED_MASK: u32 = 0x8012_0089;
/// Rights the owner may hold on the task: GR | GX | FILE_GENERIC_READ |
/// FILE_GENERIC_EXECUTE.
pub const TASK_ALLOWED_MASK: u32 = 0xA012_00A9;

/// What `RegisterTask` gets: the definition plus both descriptors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRegistration {
    /// Task XML (SYSTEM, highest, on demand, one `"<exe>" helper` action).
    pub xml: String,
    /// The task's descriptor ([`task_sddl`]).
    pub task_sddl: String,
    /// The folder's descriptor ([`folder_sddl`]).
    pub folder_sddl: String,
}

/// The registration for `exe` and `owner_sid`. Refuses a SID that is not
/// [`is_sid_string`] (it is spliced into SDDL) and an exe path that could
/// break out of the quoted command (`"`) or carry a `$(` placeholder.
pub fn task_registration(exe: &Path, owner_sid: &str) -> Result<TaskRegistration, String> {
    if !is_sid_string(owner_sid) {
        return Err(format!("owner SID {owner_sid:?} is not a SID"));
    }
    let exe_text = exe
        .to_str()
        .ok_or_else(|| format!("exe path {} is not UTF-8", exe.display()))?;
    if !exe.is_absolute() || exe_text.contains('"') || exe_text.contains("$(") {
        return Err(format!(
            "exe path {exe_text:?} is not a plain absolute path"
        ));
    }
    Ok(TaskRegistration {
        xml: task_xml(exe_text),
        task_sddl: task_sddl(owner_sid),
        folder_sddl: folder_sddl(owner_sid),
    })
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

/// The task definition: SYSTEM, highest privileges, no triggers, on
/// demand only, `IgnoreNew`, a 5-minute limit, runs on battery; one Exec
/// action, `"<exe>" helper`.
fn task_xml(exe: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Drivecap</Author>
    <Description>Drivecap snapshot helper: reads volume metadata to explain disk usage. Started on demand by the Drivecap tray app.</Description>
  </RegistrationInfo>
  <Triggers />
  <Principals>
    <Principal id="Author">
      <UserId>{SID_SYSTEM}</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>{HELPER_ACTION_ARGS}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        exe = xml_escape(exe)
    )
}

/// A security descriptor as plain values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdInfo {
    /// Owner SID string.
    pub owner: String,
    /// `SE_DACL_PROTECTED`: nothing inherited.
    pub protected: bool,
    /// DACL entries.
    pub aces: Vec<AceInfo>,
}

/// Accept a stored folder or task descriptor only when its owner is SY or
/// BA, its DACL is protected, `owner_sid` has an allow entry, and no SID
/// other than SY and BA holds a right outside `allowed`.
pub fn check_task_sd(sd: &SdInfo, owner_sid: &str, allowed: u32) -> Result<(), String> {
    const ALLOWED_ACE: u8 = 0;
    const DENIED_ACE: u8 = 1;
    let trusted = |sid: &str| sid == SID_SYSTEM || sid == SID_ADMINS;
    if !trusted(&sd.owner) {
        return Err(format!("owner is {} (must be SY or BA)", sd.owner));
    }
    if !sd.protected {
        return Err("DACL is not protected (inherits ACEs)".into());
    }
    let mut owner_listed = false;
    for a in &sd.aces {
        if a.ace_type == DENIED_ACE {
            continue;
        }
        if a.ace_type != ALLOWED_ACE {
            return Err(format!("unexpected ACE type {}", a.ace_type));
        }
        if trusted(&a.sid) {
            continue;
        }
        if a.mask & !allowed != 0 {
            return Err(format!("grants {} {:#010x}", a.sid, a.mask));
        }
        owner_listed |= a.sid == owner_sid;
    }
    if !owner_listed {
        return Err(format!("grants the owner {owner_sid} nothing"));
    }
    Ok(())
}

/// One action of a registered task, as read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionInfo {
    /// `true` for an Exec action.
    pub is_exec: bool,
    /// Command (`Path`), as stored.
    pub command: String,
    /// Arguments.
    pub arguments: String,
    /// Working directory.
    pub working_dir: String,
}

/// Accept the stored actions only when there is exactly one, an Exec
/// action running `exe` (quoted or not, any case) with arguments exactly
/// [`HELPER_ACTION_ARGS`], and no `$(` placeholder anywhere in it.
pub fn check_actions(actions: &[ActionInfo], exe: &Path) -> Result<(), String> {
    let [a] = actions else {
        return Err(format!("expected one action, found {}", actions.len()));
    };
    if !a.is_exec {
        return Err("the action is not an Exec action".into());
    }
    for (field, v) in [
        ("command", &a.command),
        ("arguments", &a.arguments),
        ("working directory", &a.working_dir),
    ] {
        if v.contains("$(") {
            return Err(format!("{field} {v:?} holds a $( placeholder"));
        }
    }
    let command = a.command.trim().trim_matches('"');
    if !same_path(Path::new(command), exe) {
        return Err(format!("command {:?} is not {}", a.command, exe.display()));
    }
    if a.arguments != HELPER_ACTION_ARGS {
        return Err(format!(
            "arguments are {:?}; expected exactly {HELPER_ACTION_ARGS:?}",
            a.arguments
        ));
    }
    Ok(())
}

/// Case-insensitive path equality (NTFS names), ignoring `/` vs `\`.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

/// Refuse to register unless `exe` is `<program_files>\Drivecap\drivecap.exe`:
/// the MSI pins the folder; this is the check that does not depend on it.
pub fn check_install_location(exe: &Path, program_files: &Path) -> Result<(), String> {
    let expected = program_files.join(INSTALL_DIR_NAME).join(EXE_NAME);
    if same_path(exe, &expected) {
        Ok(())
    } else {
        Err(format!(
            "{} is not the installed {}",
            exe.display(),
            expected.display()
        ))
    }
}

const TRUSTED_FS_SIDS: &[&str] = &[SID_SYSTEM, SID_ADMINS, SID_TRUSTED_INSTALLER];
const GENERIC_WRITE_BITS: u32 = 0x1000_0000 | 0x4000_0000; // GENERIC_ALL | GENERIC_WRITE
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const DELETE_CHILD: u32 = 0x0000_0040;

/// The exe: nobody else may write, append, delete or re-permission it.
pub static EXE_FILE_POLICY: AclPolicy = AclPolicy {
    trusted: TRUSTED_FS_SIDS,
    forbidden: 0x2 | 0x4 | DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_WRITE_BITS,
    inherit_only_counts: false,
};
/// The exe's folder: nobody else may add files (DLL planting), delete
/// children, or delete or re-permission the folder.
pub static EXE_DIR_POLICY: AclPolicy = AclPolicy {
    trusted: TRUSTED_FS_SIDS,
    forbidden: 0x2 | DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_WRITE_BITS,
    inherit_only_counts: false,
};
/// Every ancestor: nobody else may delete or rename children (swap the
/// exe's folder away), or delete or re-permission the folder. Adding
/// folders (as users may at `C:\`) is fine.
pub static ANCESTOR_POLICY: AclPolicy = AclPolicy {
    trusted: TRUSTED_FS_SIDS,
    forbidden: DELETE_CHILD | DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_WRITE_BITS,
    inherit_only_counts: false,
};

/// What to check for the exe at `exe`: the exe, its folder, then every
/// ancestor up to the root (ADR-0004 hard rule 1).
pub fn location_chain(exe: &Path) -> Vec<(PathBuf, &'static AclPolicy)> {
    let mut out = vec![(exe.to_path_buf(), &EXE_FILE_POLICY)];
    let Some(dir) = exe.parent() else {
        return out;
    };
    out.push((dir.to_path_buf(), &EXE_DIR_POLICY));
    out.extend(
        dir.ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| (p.to_path_buf(), &ANCESTOR_POLICY)),
    );
    out
}

/// `owner.json` as the installer writes it (read back by
/// [`crate::helper::parse_owner_json`]).
#[derive(Serialize)]
struct OwnerJson<'a> {
    sid: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
}

/// `owner.json` bytes for `sid` (must be [`is_sid_string`]) and its
/// profile folder.
pub fn owner_json(sid: &str, profile: Option<&str>) -> Result<Vec<u8>, String> {
    if !is_sid_string(sid) {
        return Err(format!("owner SID {sid:?} is not a SID"));
    }
    serde_json::to_vec_pretty(&OwnerJson { sid, profile }).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;

/// Refuse an owner that is not a user account: a local or domain account
/// (`S-1-5-21-<3 domain parts>-<RID>`) or an Entra ID account
/// (`S-1-12-1-<4 parts>`). A system-context deployment (Intune, SCCM,
/// `psexec -s`) passes SYSTEM or a service SID, which must not own the
/// store; checked before anything changes.
pub fn check_owner_account(sid: &str) -> Result<(), String> {
    let account = is_sid_string(sid)
        && [("S-1-5-21-", 4), ("S-1-12-1-", 4)]
            .iter()
            .any(|(prefix, parts)| {
                sid.strip_prefix(prefix)
                    .is_some_and(|rest| rest.split('-').count() == *parts)
            });
    if account {
        Ok(())
    } else {
        Err(format!(
            "owner SID {sid:?} is not a user account (SYSTEM, a service or a group?): \
             run the installer interactively, signed in as the person who will use Drivecap"
        ))
    }
}
