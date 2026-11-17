# ADR-0004: Per-machine install + on-demand elevated snapshot helper

**Status:** Accepted (since 2026-11-16). Supersedes ADR-0003. The helper's trust boundary is in ADR-0005.
**Context tag:** packaging, privilege

## Context

"Investigate" reads each NTFS volume's MFT, which needs admin rights. The tray app and the window stay unelevated, and Windows does not elevate silently at login. Constraint: one admin prompt at install, none at use.

## Decision

- **Per-machine MSI** (`Scope="perMachine"`), one UAC prompt at install. 0.1.0 was never released: the notes say "uninstall 0.1.0 first", and the app removes a stale HKCU `Run\Drivecap` entry that points at `%LOCALAPPDATA%\Drivecap\`.
- **Owner model:** single user. The owner is the MSI `LogonUser`, recorded in `%ProgramData%\Drivecap\owner.json`. With "Run as different user", or an admin installing for someone else, the owner is the installing account. State this in the release notes.
- **Elevation: scheduled task `\Drivecap\Snapshot`.**
  - Settings: principal `S-1-5-18`, highest, no triggers, `IgnoreNew`, `PT5M`, on demand, runs on battery.
  - The tray app starts it with `ITaskService` → `GetFolder` → `GetTask` → `Run` (`helper_task::Win32TaskLauncher`). It does so off the UI thread, because this is a blocking COM round trip (Task 7 worker).
  - Errors: not-found at lookup → `Config("helper task not installed")`; a `Run` failure stays `Win32`.
- **Security descriptors:**
  - Task: `O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;<owner>)`, set with `TASK_DONT_ADD_PRINCIPAL_ACE`.
  - Folder: `O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;<owner>)`.
  - Owner is BA, never the user: an owner implicitly holds `WRITE_DAC`. BA rather than SY because an elevated admin can stamp BA without `SeRestorePrivilege`, and BA is deny-only in an unelevated token.
  - `P` is required. Observed without it: the folder inherited `(A;CIID;FW;;;AU)` from the root task folder.
  - The effective SD is read back and asserted (owner SY or BA, protected DACL, nothing beyond GR, or GR GX on the task, for anyone else): `dev-register-helper-task.ps1 -VerifyOnly`, and `drivecap install-task` (`install/task.rs`), which also checks the action, principal and settings.
  - `install-task` deletes any existing `Drivecap` folder (tasks and subfolders too), creates it with its SDDL (`CreateFolder(name, sddl)`) and registers with the `sddl` argument of `RegisterTask` and `TASK_CREATE | TASK_DONT_ADD_PRINCIPAL_ACE`, so neither exists unprotected. The dev script still has a brief window after `Register-ScheduledTask`, harmless because that ACE is container-inherit only.

## Hard rules

1. **The exe location is admin-only writable: the exe, its folder (DLL planting) and every ancestor.**
   - The MSI pins the folder to `[ProgramFiles64Folder]Drivecap`: `InstallDir` is a private property (not settable from the command line), reset by a type-35 SetDirectory action. `install-task` independently refuses an exe that is not `<Program Files>\Drivecap\drivecap.exe` (64-bit known folder).
   - `install-task` walks the owner and DACL of each of those (and refuses a reparse point among them) before touching the store or the task, and fails the install otherwise.
   - The dev script walks them too and refuses without `-AllowUserWritable`. A dev registration is a user→SYSTEM hole: `-Unregister` right after testing.
2. **The action is exactly `"<INSTALLDIR>drivecap.exe" helper`.**
   - No `$(ArgN)` placeholders in Command, Arguments or WorkingDirectory: `Run(params)` substitutes them into a SYSTEM process.
   - `helper` rejects extra argv (test `helper_rejects_any_extra_argument`).
   - `-VerifyOnly` requires exactly one Exec action with Arguments exactly `helper`.
   - The XML is generated in Rust (`install::task_registration`); `task_xml_contains_owner_sid_and_system_principal` asserts it contains no `$(Arg`.

## Proof (2026-11-16)

- The dev script registered the task, elevated, against the then-release `target\release\drivecap.exe` with `helper --proof`. That build predates gating `--proof` (now behind the `dev-helper` cargo feature, never shipped), and the location was user-writable: a hole until `-Unregister`.
- Unelevated, `cargo run --example run_helper_task` → `Run` returned Ok in 5 ms.
- `proof.txt` 0.3 s later: `user_sid=S-1-5-18`, `is_system=true`, `elevated=true`. No UAC prompt.
- The fallbacks (task-file SD, a manual-start service) were not needed.
- Reproduce with a `dev-helper` build in an admin-only folder (see the example's docs).

## Alternatives considered

- **Manual-start service with `SERVICE_START` for the owner**: heavier, and adds a service contract for a run-and-exit job.
- **UAC prompt per snapshot**: violates "none at use".
- **Resident service**: violates "never resident".

## Consequences

- The unelevated side chooses only which enumerated volumes get snapshotted, when and how often (rate-limited, ADR-0005).
- UAC at install; SmartScreen warns on the unsigned MSI; uninstall removes the task and the store.
- Upgrade and repair keep the snapshot history when the store passes the installer's trust check (ADR-0005).
- `install-task` stops and removes the old task before it touches the store, and registration fails closed (any error after that, a failed read-back included, deletes the `\Drivecap` folder again). So a failed upgrade or repair leaves **no task**: the rollback action runs only for a first install, and the restored version's tray shows "helper task not installed" until a repair, which re-registers it. A store left half-rebuilt is likewise refused by the helper until a repair.
- The owner SID must be a user account (`S-1-5-21-…` local or domain, `S-1-12-1-…` Entra ID); SYSTEM, services and groups are refused before anything changes. A store recorded for a different owner is not kept (ADR-0005).

## References

- `crates/drivecap-cli/src/helper_task.rs`, `scripts/dev-register-helper-task.ps1`, `crates/drivecap-cli/examples/run_helper_task.rs`.
- Spec §5.6.
