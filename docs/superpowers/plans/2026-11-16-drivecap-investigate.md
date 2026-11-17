# Drivecap Investigate ("Where did the space go?") Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An on-demand admin helper snapshots each watched NTFS volume's per-folder sizes from the raw MFT in seconds, the tray app triggers snapshots (daily, at warnings, on request), and a separate egui window shows Changes / Map / Files with Open in Explorer.

**Architecture:** New pure crate `drivecap-snap` (MFT record parsing, tree aggregation, privacy filter, categories, snapshot format, diff) shared by the existing `drivecap-cli` (tray app + `drivecap helper` elevated subcommand + raw-volume reader adapter) and a new `drivecap-investigate` egui binary. Elevation without per-use UAC via a SYSTEM scheduled task registered by a per-machine MSI whose security descriptor lets the owner run it; requests pass through a validated request file.

**Tech Stack:** Rust 2024, `windows` 0.61 (+ `Win32_System_TaskScheduler`, `Win32_System_Power`, `Win32_UI_Shell_Common`), `serde`/`serde_json`, `eframe`/`egui` (latest 0.3x release ≥ 2 weeks old, pinned exact), WiX v7.

**Spec:** `docs/superpowers/specs/2026-11-16-drivecap-investigate-design.md` (approved 2026-11-16). v1 spec: `docs/superpowers/specs/2026-11-15-drivecap-design.md`.

## Execution policy

- Mode: Economy SDD, Opus implementers and reviewers (user's standing choice). Local merges allowed; never push.
- Branch: `feat/investigate` off `main` **after** `feat/v1-fixes` is merged.
- `review: gate` (solo implementer + immediate review, blocks later tasks): Tasks 1, 2, 6, 11 (elevation, raw parsing of volume bytes, elevated FFI, installer/security).
- `review: batch`: Batch A = Tasks 3–5; Batch B = Task 7; Batch C = Tasks 8–10.
- Task 1 needs the user to run one elevated command (registering a test task); the controller asks the user at that point.

## Touched files (existing)

| File | Lines now (prod/test) | Largest fn now | Expected delta |
|---|---|---|---|
| `crates/drivecap-cli/src/controller.rs` | 656 / ~866 | `command` < 90 | +40 prod (snapshot triggers delegate to new `snapshot_sched.rs`); tests go in the split test file (feat/v1-fixes splits them) |
| `crates/drivecap-cli/src/menu.rs` | 175 / 241 | < 60 | +15 |
| `crates/drivecap-cli/src/bin/drivecap.rs` | 139 / 17 | `run` < 60 | +20 (`helper` subcommand) |
| `crates/drivecap-cli/src/card_wnd/shell.rs` | 186 / 47 | < 60 | +25 (launch window) |
| `crates/drivecap-cli/src/card_wnd/effects.rs` | 271 / 17 | `apply_effects` ~ 80 | +15 — watch the 90-line warning; add effects via a helper fn per effect group if it would cross |
| `crates/drivecap-cli/src/paths.rs` | 38 / 23 | small | +20 |
| `crates/drivecap-cli/wix/main.wxs` | 160 | — | rewrite to perMachine (+60) |

No over-cap file is grown. `controller.rs` total exceeds 1,500 only because tests are inline today; feat/v1-fixes moves them out (precondition — verify before Task 7).

## Global Constraints

- Drivecap never deletes, moves or modifies user files; the helper never creates/modifies/deletes a USN journal and writes only to its own store.
- Helper is never resident: runs, snapshots, exits. One admin prompt at install, none at use.
- Single-user model: owner = account that ran the installer (MSI `LogonUser`). Other accounts' profile trees appear only as one "Other users" total. Store readable by owner + SYSTEM + Administrators only.
- Allocated bytes, counted once per file record (hard links once). `$BadClus` and other NTFS metafiles go to one "NTFS metadata" entry, never summed as folder data.
- Snapshot triggers: daily at a quiet moment; at a warning-level crossing (≤ 1 per volume per crossing); on Refresh. Retention 8 weeks (dailies + warning snapshots). Opening from a warning uses that warning's snapshot; otherwise reuse if < 1 h old, else take a new one with a progress state.
- Changes compare-to: last warning · yesterday · last week. Unattributed = drive free-space change − Σ folder changes (snapshot-to-live free gap included, with snapshot age shown).
- Safety tags exactly three: **likely safe**, **check first**, **system / won't shrink by itself**; unknown → no tag; never "safe" by default. Lists in spec §5.4 (installers in Downloads older than 30 days are likely safe).
- Every file/folder row and treemap box: Open in Explorer (double-click + context menu; `SHOpenFolderAndSelectItems`, item selected) and Copy path.
- NTFS only; non-NTFS and network volumes are "not supported" in the window and never sent to the helper.
- v1 conventions: pure core + adapters (ADR-0001), trait seams with mocks (ADR-0002), `catch_unwind` at every FFI callback, no `&mut AppState` across re-entrant calls, all px DPI-scaled, colours from palette (light/dark), size caps 1,500 file / 150 fn (prod/test separate; flag past 900/90), `[lints]` gate copied to new crates.
- Gate per task: `cargo fmt && cargo clippy --all-targets && cargo test && ./scripts/doc-check.sh` (workspace), checking the `test result:` lines.
- Shell rules for agents: no Windows paths with bash `ls`; node not python; temp in `./tmp/`; no full-disk `find`; `git add` explicit paths; never push; don't launch the tray app (user live-checks); `taskkill //im drivecap.exe` (no /f) allowed.

## Review Focus

1. **Volume written to during the MFT read** (records change between chunks) → no panic; a record that fails fixup or points at a bad parent is counted under "unresolved" and the snapshot still completes. → Task 2 `corrupt_and_truncated_records_never_panic`, Task 3 `orphan_parent_goes_to_unresolved`.
2. **Window opened before any snapshot exists, or after the "last warning" snapshot was pruned** → empty state with Refresh / compare-to falls back to the nearest older snapshot with an honest label, never blank or a crash. → Task 4 `compare_falls_back_when_target_missing`, Task 8 `empty_store_shows_refresh_state` (pure view-model test).
3. **Helper not installed / task missing / run refused** (dev build, user uninstalled task, policy) → window shows "helper not available" with the reason; tray logs once per hour at most; never loops on UAC. → Task 7 `trigger_failure_is_rate_limited`, Task 8 `helper_unavailable_state`.
4. **Non-NTFS or folder-mounted volume** (USB exFAT opted in; `C:\dev` mount) → exFAT shown "not supported"; folder-mounted NTFS snapshots correctly via its GUID path and paths render under its mount path (`C:\dev\…`). → Task 6 `volume_device_path_for_folder_mount`, Task 8 `unsupported_volume_state`.
5. **Owner profile on another volume or renamed account** → privacy filter keys on the owner's SID-resolved profile path read at install/first run, not a hard-coded `C:\Users\<name>`; any other `\Users\*` profile dir on any volume is aggregated. → Task 3 `other_profiles_aggregated_on_any_volume`.

---

### Task 1: Elevation proof + ADR-0004 (review: gate)

**Files:**
- Create: `docs/adrs/ADR-0004-per-machine-install-and-snapshot-helper.md`
- Create: `scripts/dev-register-helper-task.ps1` (dev-only: registers/unregisters the task for a given exe path; used by the user once now and by developers later)
- Create: `crates/drivecap-cli/src/helper_task.rs` (trait `HelperLauncher { fn run_snapshot(&self) -> DrivecapResult<()> }` + `Win32TaskLauncher` using `ITaskService` → `GetFolder("\\Drivecap")` → `GetTask("Snapshot")` → `Run`), mock in `test_mocks`.

**Interfaces:**
- Produces: task path `\Drivecap\Snapshot`; principal `S-1-5-18` (SYSTEM), RunLevel highest; action `"<INSTALLDIR>drivecap.exe" helper`; task security descriptor grants the owner SID `GR GX` (read + execute) — SDDL `D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;<owner SID>)`; `HelperLauncher` trait.

- [ ] **Step 1:** Write `dev-register-helper-task.ps1 -Exe <path> [-Unregister]`: builds task XML (principal SYSTEM, highest, no triggers, `MultipleInstancesPolicy=IgnoreNew`, `ExecutionTimeLimit=PT5M`, `AllowStartOnDemand=true`, `DisallowStartIfOnBatteries=false`) and the SDDL above with the current user's SID; registers via `Register-ScheduledTask -Xml`, then sets the SD (`Schedule.Service` COM `SetSecurityDescriptor`).
- [ ] **Step 2:** Implement `Win32TaskLauncher::run_snapshot` (COM STA already initialised on the UI thread; on other threads init MTA). Map "task not found" to `DrivecapError::Config("helper task not installed")`.
- [ ] **Step 3:** Proof: temporary `drivecap helper --proof` writes `%ProgramData%\Drivecap\proof.txt` containing `whoami`-equivalent (token user SID + elevation). Controller asks the user to run, from an elevated PowerShell: `scripts/dev-register-helper-task.ps1 -Exe <repo>\target\release\drivecap.exe`. Then the implementer (unelevated) runs a tiny `cargo run --example run_helper_task` that calls `Win32TaskLauncher::run_snapshot` and checks `proof.txt` says SYSTEM, elevated, and that no UAC prompt appeared.
- [ ] **Step 4:** If the unelevated Run is refused, try in order and record results: SD on the task file; manual-start service with `SERVICE_START` granted to owner (`sc sdset`). Stop at the first that works.
- [ ] **Step 5:** Write ADR-0004: per-machine install (supersedes ADR-0003), owner model, chosen elevation mechanism with the proof result, request-file protocol (Task 6), store location/ACL. Remove the `--proof` code path or keep it behind `#[cfg(debug_assertions)]`.
- [ ] **Step 6:** Gate; commit `feat: on-demand elevated helper launch via scheduled task (ADR-0004)`.

### Task 2: `drivecap-snap` crate + MFT record parser (review: gate)

**Files:**
- Modify: `Cargo.toml` (workspace members)
- Create: `crates/drivecap-snap/Cargo.toml` (lib, deps: `serde`, `serde_json`, `thiserror`; copy `[lints]` from drivecap-cli), `crates/drivecap-snap/src/lib.rs`, `crates/drivecap-snap/src/mft.rs`, `crates/drivecap-snap/src/mft/testgen.rs` (`#[cfg(test)]` record builder)

**Interfaces:**
- Produces:
  - `pub struct VolumeGeometry { pub bytes_per_cluster: u32, pub record_size: u32 }`
  - `pub fn apply_fixups(record: &mut [u8], bytes_per_sector: u32) -> Result<(), MftError>`
  - `pub struct FileRecord { pub ref_no: u64 /* 48-bit index */, pub seq: u16, pub in_use: bool, pub is_dir: bool, pub base_ref: Option<u64>, pub names: Vec<FileName>, pub data: Option<DataSize>, pub has_attribute_list: bool, pub flags: AttrFlags }`
  - `pub struct FileName { pub parent_ref: u64, pub name: String, pub namespace: Namespace }` (`Namespace::{Posix, Win32, Dos, Win32AndDos}`)
  - `pub struct DataSize { pub allocated: u64, pub real: u64, pub resident: bool, pub sparse: bool, pub compressed: bool }`
  - `pub fn parse_record(buf: &[u8], index: u64, geo: &VolumeGeometry) -> Result<Option<FileRecord>, MftError>` (`None` = not in use / not `FILE`)
  - `pub fn parse_runlist(attr_value: &[u8]) -> Result<Vec<(i64 /*lcn*/, u64 /*clusters*/)>, MftError>` (to locate `$MFT`'s own extents from record 0)
- Allocated size: non-resident unnamed `$DATA` → `allocated_length` (or `compressed/total_allocated` when compressed/sparse); resident → 0 allocated (lives in the record). Only the unnamed `$DATA` stream counts (named streams ignored — builder's call to add later).

- [ ] **Step 1: Tests** (synthetic records from `testgen`): `fixups_restore_sector_tails`, `fixup_mismatch_is_error`, `parses_dir_and_file_names_prefers_win32`, `dos_only_name_skipped_when_win32_present`, `nonresident_data_sizes`, `resident_data_counts_zero_allocated`, `extension_record_reports_base_ref`, `attribute_list_flagged`, `runlist_decodes_signed_offsets`, `corrupt_and_truncated_records_never_panic` (iterate truncations 0..len and random byte flips with a fixed-seed xorshift; every call returns `Ok/Err`, never panics).
- [ ] **Step 2:** Run `cargo test -p drivecap-snap` → FAIL (missing).
- [ ] **Step 3:** Implement. All slice access via checked `get(..)`; no `unsafe`; no `unwrap` on input-derived values.
- [ ] **Step 4:** Tests pass; workspace gate.
- [ ] **Step 5:** Commit `feat: drivecap-snap crate with NTFS MFT record parser`.

### Task 3: Tree aggregation + privacy filter + pruning (review: batch A)

**Files:** Create `crates/drivecap-snap/src/tree.rs`, `crates/drivecap-snap/src/privacy.rs`

**Interfaces:**
- Consumes: Task 2 `FileRecord`.
- Produces:
  - `pub struct TreeBuilder` with `new(volume_root_label: &str /* "C:\\" or "C:\\dev\\" */) -> Self`, `add(&mut self, rec: FileRecord)`, `finish(self, opts: &BuildOpts) -> VolumeTree`. Extension records merge into their base (sizes from extension `$DATA` attributes summed into the base).
  - `pub struct BuildOpts { pub owner_profile: Option<String> /* full path, e.g. "C:\\Users\\slain" */, pub floor_bytes: u64 /* default 64 MiB */, pub always_depth: u8 /* default 2 */, pub max_entries: usize /* default 20_000 */, pub top_files: usize /* default 500 */ }`
  - `pub struct VolumeTree { pub dirs: Vec<DirEntry>, pub top_files: Vec<FileEntry>, pub metadata_bytes: u64, pub other_users_bytes: u64, pub unresolved_bytes: u64, pub total_allocated: u64 }`
  - `pub struct DirEntry { pub id: u32, pub parent: Option<u32>, pub name: String, pub allocated: u64 /* subtree */, pub files: u64, pub flags: DirFlags /* has_git_file, has_git_dir, under_worktrees_dir, … */ }` — pruned: keep a dir if depth ≤ `always_depth` or subtree ≥ `floor_bytes`, capped at `max_entries` by size; removed children's bytes stay in the parent (an implicit "other" remainder = parent − Σ kept children).
  - `pub struct FileEntry { pub path: String, pub allocated: u64, pub modified_unix: i64 }` (`modified` from `$STANDARD_INFORMATION` — add to Task 2's record if missing, as a follow-up commit within this task).
  - `pub fn is_other_user_profile(path: &str, owner_profile: Option<&str>) -> bool` — any `<root>\Users\<name>` (case-insensitive) other than the owner's, excluding `Public`/`Default`/`All Users`.
- Records 0–23 and root-level `$`-prefixed names → `metadata_bytes`. A file's bytes count once regardless of number of `$FILE_NAME`s (first Win32 name's parent wins).

- [ ] **Step 1: Tests:** `sums_subtree_allocated`, `hard_link_counted_once`, `badclus_goes_to_metadata`, `orphan_parent_goes_to_unresolved`, `other_profiles_aggregated_on_any_volume` (owner `D:\Users\me` on D:; `C:\Users\bob` aggregated, names absent from `dirs` and `top_files`), `owner_profile_kept`, `prune_keeps_depth_and_floor_and_cap`, `pruned_bytes_stay_in_parent`, `top_files_excludes_other_users`, `git_file_flag_marks_worktree`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: snapshot tree aggregation with privacy filter`.

### Task 4: Snapshot format, store, retention, compare (review: batch A)

**Files:** Create `crates/drivecap-snap/src/snapshot.rs`, `crates/drivecap-snap/src/store.rs`, `crates/drivecap-snap/src/compare.rs`

**Interfaces:**
- Produces:
  - `pub struct Snapshot { pub version: u32 /* 1 */, pub volume_id: String /* \\?\Volume{…}\ */, pub mount: String, pub taken_unix: i64, pub reason: Reason /* Daily|Warning|Request */, pub volume_total: u64, pub volume_free: u64, pub tree: VolumeTree }` — serde JSON, written atomically (temp + rename). Budget: ≤ 2 MB per file at defaults (test with a 20k-entry tree).
  - `pub trait SnapStore { fn list(&self, volume_id: &str) -> Vec<SnapMeta>; fn load(&self, meta: &SnapMeta) -> Result<Snapshot, SnapError>; fn save(&self, s: &Snapshot) -> Result<(), SnapError>; fn prune(&self, now_unix: i64) -> usize; }` + `FsStore { root: PathBuf }` (files `<root>\<volume-guid-hex>\<taken_unix>-<reason>.json`) + `MemStore` mock.
  - Retention: keep everything < 56 days; additionally cap the store at 250 MB by deleting oldest dailies first.
  - `pub enum CompareTo { LastWarning, Yesterday, LastWeek }`; `pub fn pick_baseline(metas: &[SnapMeta], latest: &SnapMeta, to: CompareTo) -> Option<(SnapMeta, bool /* exact */)>` — LastWarning = newest `Warning` older than `latest`; Yesterday/LastWeek = newest snapshot ≤ latest − 24 h / − 7 d; else nearest older (`exact=false`).
  - `pub struct Changes { pub free_delta: i64, pub rows: Vec<ChangeRow>, pub unattributed: i64, pub baseline_exact: bool }`, `pub struct ChangeRow { pub path: String, pub size: u64, pub delta: i64 }`; `pub fn compare(base: &Snapshot, latest: &Snapshot, live_free: Option<u64>) -> Changes` — rows at the deepest kept level where both snapshots have the dir (match by path), sorted by |delta|, top 50; `unattributed = −free_delta − Σ row deltas` (sign: space consumed positive), including the latest-snapshot-to-live gap when `live_free` given.
  - `pub fn series(store: &dyn SnapStore, volume_id: &str, path: &str, days: u32) -> Vec<(i64, u64)>` for sparklines (one point per day, latest per day).

- [ ] **Step 1: Tests:** `roundtrip_json`, `save_is_atomic_no_partial_file_on_error`, `size_budget_20k_entries_under_2mb`, `prune_drops_older_than_56_days`, `prune_enforces_250mb_oldest_daily_first`, `pick_last_warning`, `compare_falls_back_when_target_missing`, `compare_rows_and_unattributed_add_up`, `live_free_gap_goes_to_unattributed`, `series_one_point_per_day`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: snapshot store, retention and compare`.

### Task 5: Categories and safety tags (review: batch A)

**Files:** Create `crates/drivecap-snap/src/classify.rs`

**Interfaces:**
- Produces: `pub enum Safety { LikelySafe, CheckFirst, System }`; `pub enum Category { BuildOutput, PackageCache, Temp, CrashDumps, Installer, Downloads, Worktree, OrphanedWorktree, Emulator, VmDisk, VmSnapshot, System, Other }`; `pub fn classify_dir(path: &str, flags: DirFlags) -> (Category, Option<Safety>)`; `pub fn classify_file(path: &str, modified_unix: i64, now_unix: i64) -> (Category, Option<Safety>)`; `pub fn label(s: Safety) -> &'static str` → `"likely safe"`, `"check first"`, `"system · won't shrink by itself"`.
- Rules (spec §5.4): build output = `target` dir beside a `Cargo.toml`-bearing parent is not knowable from the pruned tree → use name rules: `\target`, `\node_modules`, `\build` under a dir that is not a drive root → LikelySafe; package caches (`npm-cache`, `pnpm-cache`, `pip\cache`, `NuGet`, `.nuget\packages`, `.gradle\caches`, `.cargo\registry`, `.cargo\git`) → LikelySafe; `AppData\Local\Temp`, `CrashDumps` → LikelySafe; Downloads `*.iso|*.msi|*.exe|*.zip` older than 30 days → LikelySafe, other Downloads → CheckFirst; dir with `.git` *file* → Worktree/CheckFirst; dir under `.worktrees`/`worktrees` without any `.git` → OrphanedWorktree/CheckFirst ("looks orphaned — no git link"); `.android\avd` → Emulator/CheckFirst; `*.vhdx|*.vhd|*.qcow2|*.vmdk|*.vdi` → VmDisk/System; VirtualBox `Snapshots\*.sav` → VmSnapshot/CheckFirst; `hiberfil.sys`, `pagefile.sys`, `swapfile.sys`, `System Volume Information`, `Windows`, `Program Files*` → System. A worktree flag wins over a nested LikelySafe only for the worktree dir itself; its `target` child stays LikelySafe.

- [ ] **Step 1: Tests:** one per rule above plus `unknown_has_no_tag`, `downloads_iso_29_days_check_first_31_days_safe`, `worktree_target_child_still_safe`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: cleanup categories and safety tags`.

### Task 6: Raw volume reader + `drivecap helper` (review: gate)

**Files:**
- Create: `crates/drivecap-cli/src/mft_source.rs` (trait `MftSource { fn geometry(&self) -> DrivecapResult<(VolumeGeometry, u32 /*bytes per sector*/)>; fn read_records(&mut self, f: &mut dyn FnMut(u64, &mut [u8])) -> DrivecapResult<()>; }` + `Win32MftSource::open(volume_device: &str)`), `crates/drivecap-cli/src/helper.rs` (request processing), `crates/drivecap-cli/src/snapshot_requests.rs` (pure request file format + validation)
- Modify: `crates/drivecap-cli/Cargo.toml` (dep `drivecap-snap = { path = "../drivecap-snap" }`), `src/bin/drivecap.rs` (`Helper` subcommand), `src/paths.rs` (`program_data_dir() -> PathBuf` = `%ProgramData%\Drivecap`, `snapshot_root()`, `requests_dir()`, `helper_log()`), `src/lib.rs`

**Interfaces:**
- Consumes: Tasks 2–4; `volumes::Win32Volumes` (incl. folder-mounted volumes from feat/v1-fixes).
- Produces:
  - `pub fn volume_device_path(volume_guid: &str) -> String` (`\\?\Volume{…}\` → `\\?\Volume{…}` without trailing slash).
  - Request file: `%ProgramData%\Drivecap\requests\<unix-ms>.json` = `{"volumes": ["\\\\?\\Volume{…}\\"], "reason": "warning"|"daily"|"request"}`. `requests\` ACL: owner may create files; only SYSTEM/Admins may read others' — builder sets via installer (Task 11) and dev script.
  - `pub fn validate_request(raw: &str, known_ntfs: &[VolumeId]) -> Result<SnapshotRequest, RequestError>` — rejects unknown GUIDs, non-NTFS, > 32 volumes, > 4 KB files, unknown fields.
  - `helper::run(store: &dyn SnapStore, src_for: &dyn Fn(&str) -> DrivecapResult<Box<dyn MftSource>>, ...) -> HelperOutcome` — drains requests (oldest first, deletes each after processing), dedups volumes, snapshots each, prunes the store, exits. A single helper run takes ≤ 1 snapshot per volume.
  - Owner profile: read from `%ProgramData%\Drivecap\owner.json` (`{"sid": "...", "profile": "C:\\Users\\slain"}`, written by the installer/first run — Task 11); helper resolves profile via SID → `ProfileList` registry if `profile` is stale.
- Streaming: read `$MFT` extents in 4 MiB chunks, parse records as they arrive (never hold the whole MFT); target peak working set < 150 MB for C:.
- Every `extern "system"` boundary `catch_unwind`; the helper logs to `%ProgramData%\Drivecap\helper.log` (5 MB rotate).

- [ ] **Step 1: Tests:** `validate_request` (unknown GUID, non-NTFS, oversized, malformed → Err; valid → Ok), `volume_device_path_for_folder_mount`, `helper_drains_requests_and_dedups` (mock `MftSource` from Task 2 `testgen` records + `MemStore`), `helper_continues_after_one_volume_fails`.
- [ ] **Step 2–4:** fail → implement → pass.
- [ ] **Step 5: Live check (implementer, elevated not available)** → controller asks user to run, elevated: `target\release\drivecap.exe helper --once C:` and `… --once C:\dev` (dev flag that bypasses the request file, debug builds only) and report time, peak memory, totals vs spike (C: ≈ 516.8 GB used, C:\dev ≈ 178.5 GB). Accept: ≤ 10 s C:, coverage 98–101 %.
- [ ] **Step 6:** Commit `feat: elevated MFT snapshot helper`.

### Task 7: Tray integration — triggers, launch, menu (review: batch B)

**Files:**
- Create: `crates/drivecap-cli/src/snapshot_sched.rs` (pure)
- Modify: `controller.rs` (feed events; emit `Effect::RequestSnapshot { volumes: Vec<VolumeId>, reason }`, `Effect::OpenInvestigate { volume: VolumeId, from_warning: bool }`), `menu.rs` (item "Where did the space go?" in card + tray menus; card uses the right-clicked row's volume, tray the worst volume), `card_wnd/effects.rs`, `card_wnd/shell.rs` (write request file, `HelperLauncher::run_snapshot`, spawn `drivecap-investigate.exe --volume <guid> [--from-warning]` next to the current exe)

**Interfaces:**
- Produces: `pub struct SnapshotScheduler` with `on_crossing(&mut self, v: &VolumeId, now) -> bool`, `on_tick(&mut self, now, idle_ms: u64, on_battery_saver: bool) -> Option<Vec<VolumeId>>` (daily: due when ≥ 24 h since last daily, user idle ≥ 10 min, not battery saver; also due at first tick after 36 h regardless of idle), `on_failure(&mut self, now) -> bool /* log? */` (log at most once per hour).
- Quiet-moment inputs: `GetLastInputInfo`, `GetSystemPowerStatus().SystemStatusFlag` (battery saver). Only NTFS watched volumes are requested.

- [ ] **Step 1: Tests:** `crossing_requests_once_per_crossing`, `daily_waits_for_idle`, `daily_forced_after_36h`, `battery_saver_defers_daily`, `trigger_failure_is_rate_limited`, `menu_has_where_did_space_go_on_card_and_tray`, `card_menu_targets_row_volume`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: snapshot triggers and investigate entry points`.

### Task 8: `drivecap-investigate` window shell + Changes view (review: batch C)

**Files:** Create `crates/drivecap-investigate/` (`Cargo.toml` bin `drivecap-investigate`, `[lints]` copied, `windows_subsystem = "windows"` in release), `src/main.rs`, `src/app.rs` (eframe App), `src/viewmodel.rs` (pure: state machine Loading/Empty/HelperUnavailable/Unsupported/Ready, freshness rule), `src/changes.rs`, `src/explorer.rs` (`open_in_explorer(path)` via `SHParseDisplayName` + `SHOpenFolderAndSelectItems`; `copy_path` via egui clipboard), `src/theme.rs` (palette light/dark from `drivecap-cli`'s palette tokens — copy values, follow system dark mode)

**Interfaces:**
- Consumes: Task 4 store/compare, Task 5 classify, Task 1 `HelperLauncher` (move trait + Win32 impl into `drivecap-snap`? No — `drivecap-snap` stays Win32-free; the window depends on `drivecap-cli` lib for `helper_task` + `paths`).
- Args: `--volume <guid> [--from-warning]`. Freshness: from-warning → use newest Warning snapshot; else reuse if < 1 h, else write request + run helper, show progress until a newer snapshot file appears (poll store every 500 ms, timeout 60 s → error state with log path).
- Changes view per spec §5.3: headline "<mount> lost/gained X since <baseline> · free now Y", compare-to selector, breakdown bar (growth segments, shrink segments, unattributed grey), table: folder, size, change, 30-day sparkline (`series`), safety tag. Row context menu: Open in Explorer, Copy path; double-click = Open in Explorer.

- [ ] **Step 1: Tests (pure viewmodel):** `empty_store_shows_refresh_state`, `helper_unavailable_state`, `unsupported_volume_state`, `from_warning_uses_warning_snapshot`, `stale_over_1h_requests_refresh`, `headline_text_lost_and_gained`, `breakdown_segments_sum_to_free_delta`.
- [ ] **Steps 2–4:** fail → implement → pass. Manual: run against the store produced in Task 6's live check (user).
- [ ] **Step 5:** Commit `feat: investigate window with Changes view`.

### Task 9: Map view — treemap + size tree (review: batch C)

**Files:** Create `crates/drivecap-investigate/src/treemap.rs` (pure squarified layout), `src/map.rs`

**Interfaces:** `pub fn squarify(items: &[(u32 /*id*/, u64 /*size*/)], rect: Rect) -> Vec<(u32, Rect)>`; zoom stack of dir ids with breadcrumb; size-tree table (expand/collapse, size, % of drive bar, "unchanged 30 days" tag when `series` shows < 1 % change over 30 days); context menu + double-click as Task 8 on boxes and rows; "NTFS metadata", "Other users", "unresolved" shown as grey boxes.

- [ ] **Step 1: Tests:** `squarify_areas_proportional`, `squarify_fills_rect_no_overlap`, `zero_size_items_skipped`, `unchanged_30_days_tag`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: Map view with treemap and size tree`.

### Task 10: Files view (review: batch C)

**Files:** Create `crates/drivecap-investigate/src/files.rs`

**Interfaces:** table of `top_files`: path, size, modified age ("today", "2 d", "3 wk", "3 mo"), category/safety tag; group-by toggle none · file type · category (group headers with totals); context menu + double-click as Task 8.

- [ ] **Step 1: Tests:** `age_text`, `group_by_type_totals`, `group_by_category_uses_classify`.
- [ ] **Steps 2–5:** fail → implement → pass → commit `feat: Files view`.

### Task 11: Per-machine MSI, owner, autostart, docs (review: gate)

**Files:**
- Modify: `crates/drivecap-cli/wix/main.wxs` (`Scope="perMachine"`, `INSTALLDIR` = `ProgramFiles64Folder\Drivecap`, add `drivecap-investigate.exe`, remove HKCU Run component, register the task via a deferred elevated custom action invoking `drivecap.exe install-task --owner-sid [LogonUser SID]` (new hidden subcommand that writes task XML + SD and `owner.json`), uninstall removes task + `%ProgramData%\Drivecap` store; create `%ProgramData%\Drivecap\requests` with ACL from Task 6), `scripts/build-msi.sh` (build both binaries), `.github/workflows/ci.yml` (build workspace)
- Modify: `src/bin/drivecap.rs` (`install-task`, `uninstall-task` hidden subcommands), first-run: write own HKCU Run entry for the owner (`"<exe>" run`), delete a stale HKCU `Drivecap` Run value pointing under `%LOCALAPPDATA%\Drivecap\`
- Modify: `README.md` (install: admin prompt once; "uninstall 0.1.0 first"; new "Where did the space go?" section with screenshots later), `CHANGELOG.md`, `CLAUDE.md` (layout: new crates, helper, store, gotchas), `docs/adrs/README.md` (index ADR-0004, mark ADR-0003 superseded)

- [ ] **Step 1: Tests:** `stale_run_entry_detected` (pure path check), `task_xml_contains_owner_sid_and_system_principal`, `owner_json_roundtrip`.
- [ ] **Step 2–3:** fail → implement → pass; `./scripts/build-msi.sh` succeeds.
- [ ] **Step 4: User live check** (controller asks): uninstall 0.1.0, install MSI (one UAC prompt), confirm tray starts at login, "Where did the space go?" opens the window, Refresh runs the helper with no UAC, Apps list shows one Drivecap entry, uninstall removes task and store.
- [ ] **Step 5:** Commit `feat: per-machine installer with snapshot helper task`.

---

## Builder's calls (record as rulings)

Snapshot pruning defaults (64 MiB floor, depth 2, 20k entries, 500 files); request-file protocol details; egui layout specifics; colours mapping; quiet-moment thresholds (10 min idle, 36 h force); named-stream handling; progress UI; crate split (`drivecap-snap` pure, `drivecap-investigate` separate binary — spec's `drivecap investigate` becomes `drivecap-investigate.exe` to keep egui out of the resident exe).
