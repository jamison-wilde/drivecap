# ADR-0004: Per-machine install + on-demand elevated snapshot helper

**Status:** Accepted (since 2026-11-16). Supersedes ADR-0003.
**Context tag:** packaging, privilege

## Context

"Investigate" explains where disk space went by reading each NTFS volume's
MFT, which needs admin rights. The tray app and the window stay unelevated,
and Windows will not elevate silently at login. Constraint: one admin prompt
at install, none at use. The helper sees every account's files, so its
output must not leak other users' names.

## Decision

- **Per-machine MSI** (`Scope="perMachine"`, `ProgramFiles64Folder\Drivecap`), one UAC prompt at install. 0.1.0 was never released: no cross-scope upgrade, the notes say "uninstall 0.1.0 first", and the app removes a stale HKCU `Run\Drivecap` entry that points at `%LOCALAPPDATA%\Drivecap\`.
- **Owner model:** single user. The owner is the account that ran the installer (MSI `LogonUser`), recorded in `%ProgramData%\Drivecap\owner.json` (`sid`, `profile`). Only the owner can start the helper; other profiles are aggregated as "Other users".
- **Elevation: scheduled task `\Drivecap\Snapshot`.** Principal `S-1-5-18` (SYSTEM), RunLevel highest, no triggers, `IgnoreNew`, `ExecutionTimeLimit=PT5M`, `AllowStartOnDemand`, runs on battery. Action `"<INSTALLDIR>drivecap.exe" helper`. Task SD `D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;<owner SID>)`; the `\Drivecap` folder SD grants the owner `GR`. The tray app starts it via `ITaskService` → `GetFolder` → `GetTask` → `Run` (`helper_task::Win32TaskLauncher`); a missing task maps to `Config("helper task not installed")`.
- **HARD RULE: the task's exe must be admin-only writable** (Program Files via the MSI). If the user can write the exe or its folder, anything running as the user can swap it and run code as SYSTEM. Never point the task at `target\`, `%LOCALAPPDATA%`, Downloads or any user-writable path in an install. `scripts/dev-register-helper-task.ps1` warns loudly when it is pointed at one; developers `-Unregister` as soon as testing ends.
- **Request-file protocol** (Task 6): the helper takes no arguments from callers. The tray app writes `%ProgramData%\Drivecap\requests\<unix-ms>.json` = `{"volumes": ["\\?\Volume{…}\"], "reason": "warning"|"daily"|"request"}`, then runs the task. The helper validates each file (known NTFS volume GUIDs only, ≤ 32 volumes, ≤ 4 KB, no unknown fields), drains oldest first, deletes each, snapshots at most once per volume, prunes, exits. `requests\` ACL: the owner may create files; only SYSTEM/Administrators may read or delete others'.
- **Store:** `%ProgramData%\Drivecap\snapshots\`, ACL SYSTEM + Administrators full, owner read-only. Helper log `%ProgramData%\Drivecap\helper.log`.

## Proof (2026-11-16)

Task registered (dev script, elevated, once) against a local build with action `helper --proof`. Unelevated, `cargo run --example run_helper_task` called `Win32TaskLauncher::run_snapshot`. `Run` returned Ok in 5 ms. The helper wrote `proof.txt` 0.3 s after the start, reporting `user_sid=S-1-5-18`, `is_system=true` and `elevated=true`. No UAC prompt. The fallbacks (an SD on the task file; a manual-start service with `SERVICE_START` for the owner) were not needed. `--proof` survives in debug builds only.

## Alternatives considered

- **Manual-start service with `SERVICE_START` granted to the owner**: works, but is a heavier install footprint and a service binary contract for a run-and-exit job.
- **UAC prompt per snapshot**: violates "none at use"; breaks unattended daily/warning snapshots.
- **Resident elevated service**: violates "never resident".

## Consequences

- Positive: no prompt at use; the helper is never resident; the unelevated side controls only *which enumerated volumes* get snapshotted.
- Negative: UAC at install; SmartScreen still warns on the unsigned MSI; uninstall must remove the task and the store.
- Constraint: the installer (Task 11) registers the task via a deferred elevated custom action and must keep the hard rule above.

## References

- Code: `crates/drivecap-cli/src/helper_task.rs`, `scripts/dev-register-helper-task.ps1`, `crates/drivecap-cli/examples/run_helper_task.rs`.
- Spec: `docs/superpowers/specs/2026-11-16-drivecap-investigate-design.md` §5.6.
