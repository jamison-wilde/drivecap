# ADR-0005: The snapshot helper's trust boundary

**Status:** Accepted (since 2026-11-17). Companion to ADR-0004.
**Context tag:** privilege, filesystem

## Context

The helper runs as SYSTEM (ADR-0004) and reads and writes under `%ProgramData%\Drivecap\`. `%ProgramData%` lets standard users create folders, so any user can try to:
- squat the tree before install, or after an uninstall
- plant files or links in it
- race the helper

Everything the helper finds there is treated as hostile until it is checked on an open handle.

## Decision

- **Store tree (`Drivecap\`, `snapshots\`, `requests\`).**
  - The helper creates `Drivecap\` only as `O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` (`helper_store::STORE_DIR_SDDL`).
  - At every start it refuses a store directory that is a reparse point, not owned by SY or BA, or holding any write-like right for another SID, including inherit-only ACEs, which would hand children to that SID (`verify_store_dir`, `STORE_POLICY`).
  - **`%ProgramData%` is verified too** (`PARENT_POLICY`): it must not be a junction, and no non-admin may delete-child, delete, change the DACL or take ownership. Users may add folders there; that is the squatting case covered above.
  - This makes opening store files by path safe: nobody but an admin can swap the checked directory. Handle-relative opens (`NtCreateFile` + `RootDirectory`) would remove the dependency, but would add an NT-native FFI surface the check makes unnecessary; revisit if the parent check ever has to loosen.
- **Store files** (the log, `owner.json`, snapshots; everything except request files) open no-follow (`FILE_FLAG_OPEN_REPARSE_POINT`). On that handle they must be a plain file with link count 1, owned by SY or BA, with no write-like right for anyone else (`open_store_append`).
  - A squatter's pre-planted file keeps its own owner and explicit ACEs under a reset parent, so the per-file check is required.
  - `helper.log` is appended and truncated in place, `owner.json` only read: neither is ever renamed (a SYSTEM rename is a move primitive).
  - Files the helper writes whole (snapshots, `attempts.json`) go to a fresh temp file that is then renamed by handle, only inside the verified admin-only tree (`Drivecap\`, `snapshots\`), where no other account can plant, swap or link a name; that is the same reason path opens there are safe.
- **Single instance: the run lock `Drivecap\helper.lock`** (`helper_store::take_run_lock`). `IgnoreNew` does not bind `RunEx(TASK_RUN_IGNORE_CONSTRAINTS)`, so the task alone cannot keep two helpers apart.
  - After the store root passes its check, the helper opens `helper.lock` (created if absent) for reading with **no sharing**, no-follow, and holds the handle for the whole run. On that handle it must be a plain file with one link, owned by SY or BA, and grant nobody else anything at all (`LOCK_POLICY`): a read right would be enough to hold the file unshared and stop every run.
  - The root's DACL is admin-only and inherited, so only SYSTEM or an administrator can open the lock. A sharing violation therefore means another helper: exit 0 (that run's re-scan takes the requests). Any other failure (a link, a directory or an untrusted file under the name, a refused root) exits `HELPER_EXIT_STORE_LOCK_UNAVAILABLE` = `0x44430002`: persistent, so the tray and the window say "repair the install", as for a refused store.
  - This replaces a `Global\Drivecap-Helper-v1` mutex (review I-1). Any local account may create objects in `Global\`, so holding that name silently stopped every run (exit 0), and repair could not clear it. Nothing outside the admin-only store takes part in exclusion now.
- **Installer (`drivecap install-task`; `install/store.rs`, `install/keep.rs`).** Install, repair, reinstall and upgrade all do this:
  - **Observe** any existing `%ProgramData%\Drivecap\` tree without following links: every entry opened no-follow, read-only and without delete sharing, reparse points recorded and never entered, down to the snapshot files.
  - **Keep it** (snapshot history survives) only when every entry is what the helper creates:
    - the root and `snapshots\`: real directories, owner SY or BA, protected DACL; the root grants nobody else anything, `snapshots\` at most read (any owner's, old or new);
    - `snapshots\<volume>\` (32 hex digits), the snapshot files in it (`<unix>-<reason>.json` or its `.tmp`), `owner.json` and `attempts.json` (or their `.tmp`): owner SY or BA, no write-like right for anyone else, and any other ACE inherited (so resetting `snapshots\` controls it); files are plain files with one link, directories not junctions.
    - `requests\`, `helper.log` and `helper.lock` are not judged: they are always deleted (no-follow) and recreated (`requests\` by the installer, the log and the lock by the next helper run).
    - and only for the same owner: the trusted `owner.json` (read only after the tree passes) must name the installing account. Kept snapshots name their owner's own files, so a store recorded for anyone else is dropped ("owner changed").
  - Then delete `requests\`, `helper.log` and `helper.lock`, reset `snapshots\`'s DACL for the current owner (re-propagating to the kept snapshots), recreate `requests\`, rewrite `owner.json`, and verify every directory as the helper does.
  - **Anything else** (an unknown name, a reparse point, a deeper folder, a user owner, an explicit or write ACE, an unreadable entry, a failed setup of the kept tree) means the tree is not the helper's: delete it without following links (no traversal into junctions; links are deleted as links; a hard link loses only its name) and recreate it with the SDDLs above. The history is lost; the install log says why.
  - This is how a repair fixes a squatted store.
- **Requests:**
  - Read and delete by one handle: open with `FILE_FLAG_OPEN_REPARSE_POINT` and no write or delete share.
  - Reject a reparse point, a directory, link count ≠ 1, or > 4 KB.
  - Discard (delete unread) a request created more than 6 h ago: acting on it would label a later snapshot with a stale reason. The creation time is the user's to set, so this only ever drops the user's own request.
  - After a pass, re-scan the queue for requests written meanwhile (the tray cannot start a second instance), up to 4 passes. The per-run limits hold across passes: at most 256 request files read in all, and each volume snapshotted at most once per run, whatever the clock says.
  - Read and validate from that handle (known NTFS volume GUIDs, ≤ 32 volumes, no unknown fields), then delete through it (`FileDispositionInfo`). File names are only an ordering hint.
  - The user owns the files it creates, so validate-then-reopen would be a time-of-check/time-of-use race.
- **`requests\` SDDL:** `O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x100002;;;<owner>)`. The owner gets add-file and synchronize, with no inheritance. `requests\` needs its own check with an explicit allowed mask per SID (as in the script's `Assert-Sd`): `STORE_POLICY` would reject the owner's expected add-file right.
- **Invariant:** the helper deletes only request files it has validated by handle, and its own `snapshots\` entries (by handle, reparse-checked). Drivecap never deletes user files.
- **Read access:** `snapshots\` adds the owner's `FR` (inheritable). The root, `owner.json`, `helper.log` and `helper.lock` stay admin-only. Logs never name other users' paths.
- **Logging:** never `%TEMP%` (as SYSTEM that is the user-writable `C:\Windows\Temp`). Only `helper.log` via `open_store_append` (`log::LogMode::Helper`).
- **Refusal:** if a check fails, the helper writes nothing and exits `HELPER_EXIT_STORE_REFUSED` = `0x44430001` (`HELPER_EXIT_STORE_LOCK_UNAVAILABLE` = `0x44430002` for the run lock, above). The tray reads the task's `LastTaskResult` (`snapshot_sched::classify_last_result`). It logs "snapshot store is insecure: repair the install" (or "snapshot store lock unavailable: repair the install") at most once an hour, and appends " · snapshots: repair the install" to its tooltip until a run succeeds (" · snapshot helper not installed" when the task or `requests\` is missing). The window shows "store insecure — repair the install" (or "store lock unavailable — repair the install") and offers no Refresh.

## Notes for Task 6

- Single instance: first a `Global\` mutex, now the admin-only run lock `helper.lock` (Decision; review I-1).
- Per-volume minimum interval.
- Atomic writes: temp name, then rename by handle.
- Tolerate `Stop` or a kill; never rely on task conditions.

## Task 11 live checks (unelevated, as the owner)

- `-VerifyOnly` passes.
- Updating the task (`RegisterTaskDefinition` with `TASK_UPDATE`, or `SetSecurityDescriptor`) fails with access denied.
- In `requests\`, the owner can create a file and write to it. This relies on NTFS granting the creator its requested access despite the SY/BA-only inherited DACL, and is unverified.
- In `requests\`, the owner cannot list, delete, or create subfolders.
- A pre-squatted `Drivecap\` with a user-owned `helper.log` is gone after install.

## Consequences

- A user can deny service by squatting `Drivecap\` while it is absent. The helper refuses, the tray says "repair", and a repair reinstall fixes it. This is acceptable under the single-user model.
- No other account can stop runs through the single-instance guard: the lock lives in the admin-only root, and every install deletes it.

## References

- `crates/drivecap-cli/src/helper_store.rs`, `log.rs`, `paths.rs`.
