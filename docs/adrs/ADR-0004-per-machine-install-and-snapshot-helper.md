# ADR-0004: Per-machine install + on-demand elevated snapshot helper

**Status:** Accepted (since 2026-11-16). Supersedes ADR-0003.
**Context tag:** packaging, privilege

## Context

"Investigate" reads each NTFS volume's MFT, which needs admin rights. The tray app and the window stay unelevated, and Windows does not elevate silently at login. Constraint: one admin prompt at install, none at use. The helper runs as SYSTEM and sees every account's files, so every input it accepts from the user is attacker-controlled.

## Decision

- **Per-machine MSI** (`Scope="perMachine"`), one UAC prompt at install. 0.1.0 was never released, so there is no cross-scope upgrade: the notes say "uninstall 0.1.0 first", and the app removes a stale HKCU `Run\Drivecap` entry that points at `%LOCALAPPDATA%\Drivecap\`.
- **Owner model:** single user. The owner is the MSI `LogonUser`, recorded in `%ProgramData%\Drivecap\owner.json` (`sid`, `profile`). With "Run as different user", or an admin installing on someone's behalf, the owner is the *installing* account. That fits the model; state it in the release notes.
- **Elevation: scheduled task `\Drivecap\Snapshot`.**
  - Settings: principal `S-1-5-18`, highest, no triggers, `IgnoreNew`, `PT5M`, on-demand, runs on battery.
  - The tray app starts it with `ITaskService` → `GetFolder` → `GetTask` → `Run` (`helper_task::Win32TaskLauncher`).
  - Errors: not-found at lookup → `Config("helper task not installed")`; a `Run` failure stays `Win32` ("start failed").
  - `run_snapshot` makes a blocking COM round trip, so it is called off the UI thread (Task 7 worker).
- **Task and folder security descriptors:**
  - Task: `O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;<owner>)`, set with `TASK_DONT_ADD_PRINCIPAL_ACE` (0x10).
  - Folder: `O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GR;;;<owner>)`.
  - Owner is BA, never the user: an object's owner implicitly holds `WRITE_DAC` and could grant itself write, then change the action. BA rather than SY because an elevated admin may stamp BA without `SeRestorePrivilege`, and BA is deny-only in an unelevated split token.
  - `P` (protected) is required. Observed 2026-11-16 without it: the folder inherited `(A;CIID;FW;;;AU)` (Authenticated Users get generic write) from the root task folder, and the task gained `(A;;FR;;;SY)` plus inherited ACEs.
  - The installer and the dev script read back the *effective* SD and fail unless the owner is SY or BA, the DACL is protected, and non-admin SIDs hold nothing beyond GR, or GR GX on the task (`dev-register-helper-task.ps1 -VerifyOnly`).

## Hard rules

1. **The exe location must be admin-only writable: the exe, its folder (a SYSTEM process loads DLLs from there) and every ancestor (rename-away).**
   - Task 11 pins `INSTALLDIR` to `[ProgramFiles64Folder]Drivecap`: a private property, reset by a type-51 action, so `msiexec INSTALLDIR=C:\Tools\…` cannot move it. Its custom action also walks the ACLs (owner + DACL) before registering, and fails the install on any non-admin writer.
   - The dev script does the same walk and refuses without `-AllowUserWritable`. A dev registration is a live user→SYSTEM hole: `-Unregister` as soon as testing ends.
2. **The action is the literal `"<INSTALLDIR>drivecap.exe" helper`: never `$(Arg0…)` placeholders.**
   - `Run(params)` substitutes them, so callers could inject argv into SYSTEM.
   - `helper` rejects any extra argument (test `helper_rejects_any_extra_argument`), and the dev script rejects placeholders.
   - If Task 11 generates the task XML in Rust, a unit test asserts it contains no `$(Arg`.
3. **The helper never logs to `%TEMP%`** (as SYSTEM that is a user-writable `C:\Windows\Temp`).
   - It writes only `%ProgramData%\Drivecap\helper.log` through a no-follow, single-link-checked handle (`helper_store::open_helper_log`), and truncates in place, never renaming.
   - If the store is refused, it runs without a log and exits 3.

## Trust boundary (`%ProgramData%\Drivecap\`)

- **(a) Squatting.** `%ProgramData%` lets users create folders.
  - The installer creates or takes ownership of `Drivecap\`, `requests\` and `snapshots\`, resetting each to owner SY with a protected DACL.
  - The helper creates `Drivecap\` only as `O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` (`helper_store::STORE_DIR_SDDL`).
  - At every start it refuses a store directory that is a reparse point, not owned by SY or BA, or writable by any other SID (`verify_store_dir`; Task 6 extends this to `requests\` and `snapshots\`).
- **(b) Requests are read and deleted by handle.**
  - Open each request once with `FILE_FLAG_OPEN_REPARSE_POINT` and no write or delete share.
  - Reject a reparse point, a directory, link count ≠ 1, or > 4 KB, checked on that handle. Read from it, validate (known NTFS volume GUIDs only, ≤ 32 volumes, no unknown fields), then delete through the same handle (`FileDispositionInfo`), never by re-resolving the path.
  - Use the file name only as an ordering hint.
- **(c) CREATOR OWNER.** The user owns the files it creates, so validate-then-reopen is a time-of-check/time-of-use race; (b)'s single handle closes it.
- **(d) `requests\` SDDL:** `O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x100002;;;<owner>)`. The owner gets `FILE_ADD_FILE | SYNCHRONIZE` with no inheritance: it can create files, but cannot list, read other files, delete, add subfolders or change the DACL.
- **(e) Invariant:** the helper deletes only request files it has validated by handle, and its own `snapshots\` entries (reparse-checked, by handle). Drivecap never deletes user files.
- **Store:** `snapshots\` grants the owner `FR` (inheritable) on top of SY/BA full. The root and `helper.log` stay admin-only. Logs must not name other users' paths.

## Notes for Task 6 (helper)

- Single instance via a `Global\` named mutex (`IgnoreNew` alone does not cover `RunEx(TASK_RUN_IGNORE_CONSTRAINTS)`).
- Per-volume minimum interval (a caller can call `Run` in a loop).
- Atomic writes (temp name in `snapshots\`, then rename by handle); tolerate being killed (`IRunningTask::Stop`, `PT5M`).
- Never rely on task conditions for safety.

## Task 11 live checks (unelevated, as the owner)

- `-VerifyOnly` passes.
- Updating the task (`RegisterTaskDefinition` with `TASK_UPDATE`, or `SetSecurityDescriptor`) fails with access denied.
- `requests\` allows creating a file, and refuses listing, deleting and creating a subfolder.

## Proof (2026-11-16)

- Setup: the dev script registered the task, elevated, against the then-release `target\release\drivecap.exe` with action `helper --proof`. That build predates gating `--proof` to debug, and the location was user-writable, so the registration is a hole until `-Unregister` is run.
- Run unelevated, `cargo run --example run_helper_task` → `Run` returned Ok in 5 ms.
- `proof.txt` 0.3 s later: `user_sid=S-1-5-18`, `is_system=true`, `elevated=true`. No UAC prompt.
- The fallbacks (an SD on the task file; a manual-start service) were not needed.
- Reproduce with a debug build in an admin-only folder (see the example's docs).

## Alternatives considered

- **Manual-start service with `SERVICE_START` for the owner**: works, but it is heavier and adds a service contract for a run-and-exit job.
- **UAC prompt per snapshot**: violates "none at use".
- **Resident service**: violates "never resident".

## Consequences

- The unelevated side controls only *which enumerated volumes* get snapshotted, *when*, and *how often* (rate-limited).
- UAC at install; SmartScreen warns on the unsigned MSI; uninstall removes the task and the store.

## References

- Code: `crates/drivecap-cli/src/helper_task.rs`, `helper_store.rs`, `log.rs`, `scripts/dev-register-helper-task.ps1`, `crates/drivecap-cli/examples/run_helper_task.rs`.
- Spec: `docs/superpowers/specs/2026-11-16-drivecap-investigate-design.md` §5.6.
