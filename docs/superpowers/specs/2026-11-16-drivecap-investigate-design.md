# Drivecap — "Where did the space go?" (investigate) — design

**Date:** 2026-11-16 · **Status:** for user approval (builder check done)
**Builds on:** `docs/superpowers/specs/2026-11-15-drivecap-design.md` (v1). v1 §1 reserved this: "finding/deleting what used the space (a later direction — leave room)".

## 1. Intent

When the card warns that a drive is filling, the user's next question is *where did the space go, and what can I do about it?* Today they have to open a separate disk analyser that re-walks the whole drive. Drivecap is already resident, so it can keep cheap history and answer **what changed since I was last warned** as well as **what is big**, and send the user straight to it in Explorer.

The pace that matters is **daily to weekly**. Minute-level timelines are not wanted: someone doing something heavy already knows where the space is going. (User.)

## 2. Goals / non-goals / anti-goals

- **Goals:** a whole-drive per-folder inventory in seconds; snapshots kept over weeks so growth can be attributed per folder; an investigation window with three views (Changes, Map, Files); Open in Explorer on every file/folder; safety labels that keep the user from deleting valuable work.
- **Non-goals:** deleting or cleaning anything (drivecap never deletes); live/continuous indexing; minute-level timelines; non-NTFS volumes and network shares (they keep v1 behaviour only); replacing WizTree for every use.
- **Anti-goals:**
  - **Excessive disk reading** (user: "I am not interested in excessive reading"): no repeated full-tree walks, no background crawling.
  - A heavy always-on process: nothing elevated or large stays resident.
  - Leaking other users' file names to the person looking at the window.
  - Labelling something "safe to delete" that can hold the user's work (git worktrees, Downloads, VM disks).
  - Kitchen-sink scope (why drivecap was split from exbar).

## 3. Evidence (spikes, 2026-11-16, this machine)

Throwaway spikes under `tmp/spike-scan/` and `tmp/spike-ntfs/` (gitignored; numbers copied here).

| Method | C: (2.64M entries, 517 GB used) | C:\dev volume (1.49M entries, 178 GB used) |
|---|--:|--:|
| Non-admin full walk (`GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)`, 1 thread) | 92 s, 95.2 % coverage, 129 dirs denied | 25–47 s, 98.7 % |
| Admin `FSCTL_ENUM_USN_DATA` + per-file size queries | ≈ 225 s | ≈ 125 s |
| **Admin raw `$MFT` read + parse + aggregate** | **≈ 4.3 s** (2.0 read of 3.8 GB + 2.1 parse + 0.2 aggregate) | **≈ 1.6 s** (1.9 GB) |
| Non-admin USN journal (`FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` via a root-dir handle) | works, ~1 ms/poll, but only ~2.6 min retained under churn and no names | no journal on this volume |

- Raw MFT totals match directory enumeration within 0.1–1 % (`.android`, Downloads, cargo registry, gradle, novault target, exbar target). Coverage ≈ 100 % once `$BadClus` is excluded (its recorded size equals the volume; the spike wrongly counted it).
- Peak memory 336 MB for C: in the spike (whole tree in memory; reducible).
- Hard links are rare (0.4 % overcount); compression, sparse files and cluster slack matter more → count **allocated** bytes, once per file record.
- Real finds the feature must surface: `C:\dev2` 151.7 GB (a stale pre-mount copy of C:\dev, static for weeks); WSL `ext4.vhdx` 39.3 GB; `.android` emulator images 53.7 GB; `hiberfil.sys` 13.6 GB; a VSS snapshot file 3.7 GB; an orphaned worktree dir `novault\.worktrees\lock-close` (711 MB target, no `.git` link).

## 4. Approaches considered

### Data source

| | Approach | Verdict |
|---|---|---|
| A | Non-admin only: background directory walks + snapshots | Rejected by user: 1–1.5 min of disk walking per answer is "excessive reading"; misses protected areas. |
| **B** | **Admin helper reads the raw MFT on demand** | **Chosen.** Seconds per drive, ~100 % coverage. |
| C | Both: non-admin default, admin optional | Rejected: two scanners to build and maintain for no user benefit. |

### Helper lifetime

| | Approach | Verdict |
|---|---|---|
| Always-on service tailing the USN journal (Everything-style) | Rejected: benefit is minute-level timelines and transient files, which the user doesn't need (daily–weekly pacing); costs a resident elevated process and enabling a journal on C:\dev. Can be layered on later over the same snapshots. |
| **On-demand helper** | **Chosen.** Runs, snapshots, exits. A few full MFT reads per day is negligible I/O. |

### Window toolkit

| | Approach | Verdict |
|---|---|---|
| Hand-drawn Win32/GDI (like the card) | Rejected: most work by far (virtualised tables, tree, treemap hit-testing), slowest to iterate. |
| WebView2 | Rejected by user in favour of a native Rust toolkit. |
| HTML report in the browser | Rejected: a browser page cannot open Explorer on a file. |
| Slint / Iced / Makepad | Considered. Slint: polished but treemap is more work and needs a "Made with Slint" attribution. Iced: no mature table/context menu. Makepad: too immature. |
| **egui (eframe)** | **Chosen (user).** Built-in virtualised tables and context menus, trivial custom painting for treemap/sparklines, MIT/Apache. Looks like a tool rather than native Windows — accepted. |

## 5. Decided

### 5.1 Components

1. **`drivecap` tray app (existing, unelevated).** Unchanged role. Gains: entry points (§5.5), snapshot triggers, launching the window, and asking the helper to run.
2. **Elevated helper (new, admin, on demand).** Reads a volume's raw `$MFT`, builds per-folder allocated totals, writes a snapshot, exits. Never resident. Never writes to any volume except its own snapshot store. Never deletes, moves or modifies user files, and never creates/modifies/deletes a USN journal.
3. **Investigation window `drivecap investigate` (new, unelevated, egui).** A separate short-lived process launched by the tray app: no memory when closed, its own event loop (never shares the card's message pump), a crash cannot take the warning card down. Reads snapshots; can ask for a fresh one.

### 5.2 Snapshots

- **Triggers:**
  - once a day, at a quiet moment (builder's call how "quiet" is detected; must not run on battery saver / metered conditions it can detect cheaply);
  - when a watched volume crosses a warning level (the existing crossing event; at most one snapshot per volume per crossing, debounced like alerts);
  - when the user asks (Refresh in the window).
- **Content:** per-folder allocated totals plus a top-N largest-files list, for each NTFS volume drivecap watches. Allocated bytes, counted once per file record (hard links once), `$BadClus` and other NTFS metafiles shown as one "NTFS metadata" entry, never summed as data.
- **Bad clusters:** `$BadClus` (MFT record 8) is excluded from folder totals and largest files; its real bad-cluster bytes are recorded separately (`badClusterBytes`) and, when > 0, the window shows a drive-health note ("N KB marked bad — check the drive with chkdsk"), never a cleanup item. (User's reviewer, 2026-11-17.)
- **Retention:** a few weeks (my call: 8 weeks of dailies, plus the snapshot taken at each warning for 8 weeks). Must stay small on disk (builder sets a size budget; storing every one of ~470k folders per day is not required — a size floor or depth cap is fine as long as growth attribution stays useful).
- **Unattributed:** each comparison reports `drive free-space change − sum of folder changes` as "unattributed" so numbers always add up.

### 5.3 Investigation window — three views per drive (user approved all three, mockups 2026-11-16)

A drive selector (watched NTFS volumes), and a "snapshot age" line with Refresh.

**Freshness on open (my call):** a warning already takes a snapshot at the crossing, so opening from that warning uses it — no extra read. Opening any other way reuses the latest snapshot if it is under 1 hour old; otherwise the window asks for a new one and shows a progress state (≈ 2–4 s) as its first screen. Refresh always takes a new one. "Free now" in the headline is the live figure; the comparison is between two snapshots, and the difference between the latest snapshot's free space and live free space is shown as part of "unattributed" (with the snapshot age beside it).

1. **Changes.** Headline: "C: lost 11.4 GB since last warning · free now 21.3 GB". Compare-to selector: **last warning · yesterday · last week**. A breakdown bar of where the change went (growth segments, shrink segments, unattributed). A growth table: folder, size, change, 30-day sparkline, safety tag. When opened from a warning it lands here for that drive.
2. **Map (default tab, first; User, 2026-12-25).** Treemap of the whole drive (area = allocated size; click a box to select it and scroll the size tree to it; double-click to zoom in, and the treemap and size tree take that folder as root; breadcrumb to go back up, selecting the folder left), with an expandable size-tree table underneath (folder, size, % of drive bar). Folders that haven't changed in 30 days carry an "unchanged 30 days" tag (that is how `C:\dev2` gets noticed).
3. **Files.** Largest files: path, size, modified age, category/safety tag; group-by toggle (none · file type · category).

**"Since last warning" (user ruling, 2026-11-17):** the comparison is between the snapshot taken at this warning (the one shown) and the previous warning's snapshot, so the folder rows say what changed between the two warnings. The headline names the previous warning's time ("since last warning (Tue 18:46)"). The gap from the shown snapshot to live free space is not attributed to folders: it is part of "unattributed", with the snapshot's age beside it ("unattributed includes the 2 h since the snapshot"). This is `compare::pick_baseline`'s `LastWarning` rule; the UI text already says this, so no code change.

Also allowed later, not in this version: sunburst, stacked area over time, category bar.

**On every file and folder row and treemap box (user):**
- **Open in Explorer** — context menu everywhere, and double-click on rows (treemap boxes use double-click to zoom); opens Explorer with the item **selected** (`SHOpenFolderAndSelectItems`), not just its parent.
- **Copy path** — context menu.
- Nothing deletes.

### 5.4 Safety labels

Three tags, conservative by default (reviewer + user):
- **likely safe** — rebuildable output and caches: cargo `target/`, `node_modules`, `build/` under a project, package caches (npm, pnpm, pip, NuGet, gradle, cargo registry), user Temp, crash dumps, installers (`.iso`, `.msi`, `.exe` in Downloads older than N days — my call: 30).
- **check first** — anything that can hold work or is costly to recreate: git worktrees (directory with a `.git` *file*), Downloads in general, emulator images, VM snapshots, orphaned worktree dirs (flag them: "looks orphaned — no git link").
- **system / won't shrink by itself** — hiberfil, pagefile, VSS snapshots, WSL/Docker `.vhdx` (note: deleting inside the VM doesn't shrink the file), Windows, Program Files.
- Unknown → no tag. Never "safe" by default.

### 5.5 Entry points

- Card right-click menu and tray right-click menu: **"Where did the space go?"** (opens the window for the right-clicked drive / the worst drive). Double-clicking a drive's row on the card opens it for that drive (User, 2026-12-25).
- The card stays the small warning surface; no hot-folder UI on the card.

### 5.6 Privilege, install and privacy

- The helper needs admin (raw volume read). The tray app and the window stay unelevated. Windows will not silently elevate at login, so the helper must be startable on demand by the unelevated tray app **without a UAC prompt each time** — e.g. a scheduled task registered at install time with "run with highest privileges" and an ACL letting the installing user run it, or a manual-start service whose ACL grants the user start rights. **Builder's call which, after a small proof**; the constraint is: one admin prompt at install, none at use.
- **Single-user model (user, 2026-11-16: "A is fine for now").** Drivecap serves one person per machine: the **owner** = the account that ran the installer (MSI `LogonUser`). Autostart stays per-user (HKCU Run key for the owner, written by the app on first run rather than by the per-machine MSI if that is simpler — builder's call). Only the owner can trigger the helper; one snapshot store. Over-the-shoulder installs (a standard user elevating with someone else's admin credentials) are out of scope for now. Multi-user ("each account sees its own names") is a possible later change.
- **Install becomes per-machine** (`Scope="perMachine"`, one UAC prompt at install). This supersedes ADR-0003 → write a new ADR. **Migration from 0.1.0 (my call):** 0.1.0 was never released (only the author's machine has it), so no bootstrapper or cross-scope upgrade machinery: the README/installer notes say "uninstall 0.1.0 first", and the new app removes a stale per-user `Drivecap` Run entry pointing at the old `%LOCALAPPDATA%\Drivecap\` path if it finds one. Settings in `~/.drivecap/` are kept.
- **Privacy:** the helper sees every user's files. Snapshots and the window must not reveal other users' file or folder names: other accounts' profile trees are aggregated into one "Other users" entry with a total size only; the helper filters when it writes the snapshot. Snapshot store is readable by the owner only (plus SYSTEM/admins).
- The helper's interface takes no paths or commands from unelevated callers beyond "snapshot volume X" for an NTFS volume drivecap enumerated itself; it writes only to its own store.

### 5.7 Constraints (carried from v1)

Rust 2024, `windows` 0.61, pure-core + adapter split (ADR-0001), trait seams with mocks (ADR-0002), `catch_unwind` at FFI boundaries, size caps (1,500-line file / 150-line function, prod and test counted separately; flag past 900/90), logging to `%TEMP%\drivecap.log` (helper: its own log next to the snapshot store or the Windows temp, builder's call), MIT licence.

## 6. Left to the builder (mark each "builder's call" in the plan)

- Scheduled task vs on-demand service for elevation (after a proof); IPC/trigger mechanism.
- Snapshot file format, store location (e.g. `%ProgramData%\Drivecap\snapshots\`), size floor/depth cap, size budget.
- MFT parser details: `$ATTRIBUTE_LIST` handling, resident data, fixups, memory reduction from the spike's 336 MB.
- egui details: theme matching drivecap's palette (light/dark), DPI, window placement, how the window asks for a refresh and shows progress.
- "Quiet moment" detection for the daily snapshot.
- Crate layout (new crates vs modules) within the size caps.
- Category rules beyond the lists in §5.4.

## 7. Open — already decided elsewhere, not in this feature

The three small v1 fixes discussed on 2026-11-16 (header countdown with click-to-check-now; folder-mounted volumes in Volumes ▸; "Next level" → "Next threshold" in the UI) are a separate change.
