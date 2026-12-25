# Changelog

All notable changes to Drivecap are documented here. Format based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); this project uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Always-on-top, never-focus-stealing stack card (layered window, per-pixel alpha) that warns when a watched volume drops below its threshold (default 20 GB), again at every step below it (default 5 GB), and stays pinned with a slow halo once a drive is dire (default 2 GB).
- Debounced level crossings: a level re-arms only after free space rises a full step above it.
- Periodic reminders that speed up from every 60 s at the threshold to every 10 s near dire.
- Per-row and snooze-all (10 min / 1 h / next threshold). Snooze-all hides the card immediately.
- Severity-coloured tray icon with tooltip; left-click shows the card, right-click opens Snooze, Volumes, Font…, Edit config.json and Quit.
- Opacity popup with live preview and settings popup (snooze length, font picker, config, quit).
- Watches internal fixed drives by default, excluding USB sticks and USB hard drives; opt volumes in or out from the Volumes menu. Rules follow a volume's GUID across drive letters.
- Extra mount points and network folders via `extraPaths`; network free space is probed off the UI thread with a 3 s budget, unreachable shares show `?`.
- Click-through while idle, interactive after the cursor rests on the card; drag to move, position remembered per monitor; DPI- and dark-mode-aware.
- `~/.drivecap/config.json` with defaults written on first run and live reload on edit; malformed files are never overwritten.
- Header pin button: keeps the card on screen (still see-through and click-through at rest) until unpinned; remembered as `pinned` in `config.json`.
- Volumes mounted in a folder (no drive letter, e.g. `C:\dev`) are listed in Volumes ▸ under their path and watched by default like any internal drive.
- Quiet while presenting (`quietWhenPresenting`, on by default): while a full-screen app, full-screen Direct3D app, presentation mode or full-screen Store app runs (each change is logged with the raw notification state), the card never fades in and a visible (even pinned) card fades out; tray click still shows it, and one catch-up show follows for anything that still applies.
- `direBreaksSnooze` option (off by default): a drive entering dire wakes its manual snooze, except while presenting.
- Header countdown to the next free-space check (`42s`, `3m`), shown while the card is visible; click it to check every watched drive at once.
- `drivecap status` command, single-instance guard (relaunching shows the card), login autostart.
- "Where did the space go?" (double-click a drive on the card, or card and tray right-click): a window with three views of a drive built from snapshots. **Changes** shows what grew or shrank since the last warning, yesterday or last week, with the unexplained remainder as "unattributed"; **Map** (the default tab) is a treemap with a size tree: click a box to select it in the tree, double-click to zoom in; **Files** lists the largest files, groupable by type or category. Rows are tagged likely safe, check first, or system / won't shrink by itself; every row opens in Explorer or copies its path. Nothing deletes.
- Snapshots: taken once a day at a quiet moment, when a drive crosses a warning level, and on Refresh, by an on-demand helper (`\Drivecap\Snapshot` scheduled task, SYSTEM) that reads each fixed NTFS drive's file table and exits. Kept eight weeks in `%ProgramData%\Drivecap\snapshots\`, readable only by the owner (the installing account), administrators and SYSTEM; other accounts' profiles appear only as one "Other users" total.
- Per-machine MSI to `C:\Program Files\Drivecap\`: one admin prompt at install, none at use. It registers the helper task with a security descriptor that lets only the owner start it and nobody but administrators change it, sets up the protected snapshot store, and removes both at uninstall. Upgrade and repair keep the snapshot history when the existing store passes a no-follow trust check; anything else (a squatted or tampered store) is deleted and recreated. Repair rebuilds the task and store. The app adds its own login Run entry for the owner on first run. **Uninstall 0.1.0 first**: the per-user 0.1.0 install is not upgraded; its leftover Run entry is replaced automatically.

### Fixed

- A junction or symlink in `extraPaths` now reports the free space of the volume it points to (and shares that volume's row) instead of the volume the link itself sits on. A link to a network share is treated as a network folder and checked in the background, so a dead share never freezes the card.

### Changed

- A timed snooze (10 min / 1 h) now holds through new crossings and dire entry; a held alert that still applies shows once when the snooze ends. "Until next threshold" still ends at the next crossing. Snooze-all is a quiet window for its duration: every alert, including a crossing on a drive that was healthy when Zz was pressed and unreachable shares, is held and shown once at the end if it still applies.
- The all-snoozed header title is now just "Snoozed" (rows keep their own snooze text).

- The "next level" snooze choice is now called "Next threshold" everywhere it is shown (settings popup, Snooze menus, row and title text). The `config.json` value stays `"nextLevel"`.
