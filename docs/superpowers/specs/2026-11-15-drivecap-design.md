# Drivecap — design

**Date:** 2026-11-15 · **Status:** approved 2026-11-15 (tray icon chosen for §7); plan: `docs/superpowers/plans/2026-11-15-drivecap-v1.md`
**Origin:** brainstormed inside the exbar repo as an exbar feature, then split into its own project (see §3).

## 1. Intent

Rust builds (`target/` trees, worktrees, cargo registry) silently fill drives until a build fails. Drivecap gives **early, escalating awareness** of an approaching full volume — knowledge only, no cleanup tooling in v1. Success: the user always knows a drive is getting tight before it bites, without the warning becoming a nag or wallpaper.

## 2. Goals / non-goals / anti-goals

- **Goals:** watch volumes; warn at a threshold and every step below it; escalate as free space falls; debounce re-crossings; small, draggable, always-on-top surface visible over any app.
- **Non-goals (v1):** finding/deleting what used the space (a later direction — leave room); toasts; modal dialogs; a full settings window; % thresholds.
- **Anti-goals:** kitchen-sink scope (the reason exbar was split out — see §3); stealing focus; eating clicks over the user's work; a surface so constant it becomes invisible; nagging about a re-crossed level.

## 3. Approaches considered

| | Approach | Verdict |
|---|---|---|
| A | Separate subsystem inside exbar's process, own window + modules | Viable, but still grows exbar's scope |
| B | Hang off exbar's `ToolbarState` like Recent Folders | Rejected: `toolbar.rs` (1,484) / `wndproc.rs` (1,137) would blow their caps; surface wouldn't exist until Explorer first foregrounds |
| C | Separate process, same installer | Rejected: two-process IPC for little gain |
| **D** | **Separate project `drivecap`** | **Chosen by user.** Little real overlap with exbar (only plumbing: DPI, dark mode, logging, error type, layered-window paint). Avoids the QTTabBar kitchen-sink trap. Plumbing is **copied, not shared** — a shared crate would couple release cycles for ~300 lines. |

## 4. Behaviour (decided)

### Zones (per volume; defaults threshold 20 GB, step 5 GB, dire 2 GB)

| Zone | Surface behaviour |
|---|---|
| Healthy (free > threshold) | Never shown on its account. |
| Level crossing (threshold, then each step: 20/15/10/5) | Fade in immediately (200 ms), hold 6 s, fade out 600 ms. |
| Warning (threshold ≥ free > dire) | Periodic reminder: fade in, hold 4 s, fade out. Interval scales **linearly with free space from 60 s (at threshold) to 10 s (at dire)**. |
| Dire (free ≤ dire) | Stays visible at full opacity. |

- **Debounce:** per volume, remember the last level warned. Free space rising above a level and falling back to it does not re-warn that level. (Builder: define the reset rule — e.g. a level re-arms only after free rises a full step above it. Mark as your call.)
- **Unreachable network folder:** transition reachable → unreachable fades the surface in once and shows the row as `?`, including in minimized mode; after **5 min** (config) the row drops out of minimized mode (stays in expanded). Re-arms if it recovers and drops again.

### Polling (decided)

- Base interval **60 s** (config, floor 1 s) for healthy volumes.
- Warning-zone volumes poll on the same 60 → 10 s scale as reminders; dire volumes every 10 s. No change-based backoff (an idle drive can suddenly start filling).
- Measured cost: `GetDiskFreeSpaceExW`-equivalent 20–50 µs per local volume — UI-thread timer is fine for local volumes.
- **Network folders** probe on a worker thread (pattern: exbar `reachability_probe.rs`, 3 s budget), never the UI thread — dead SMB shares block ~30 s.
- **Verify during build:** the query should not spin up a parked HDD (NTFS answers from in-memory free-cluster count). Test with a parked spinning drive; if it does wake drives, add backoff for healthy HDDs only.
- Log per-poll timing to the log file so dogfooding can tune the default.
- **Countdown + check now:** while the card shows, the header counts down to the soonest scheduled check of any watched volume (`42s`, `3m`); clicking it polls every volume (local and network) at once. (User, 2026-11-16.)

### Volumes (decided)

- **Default set:** internal fixed volumes. USB sticks **and USB HDDs** excluded (USB HDDs report `DRIVE_FIXED`; detect bus type via `IOCTL_STORAGE_QUERY_PROPERTY` → `BusTypeUsb`).
- **Extra:** mount points (e.g. `C:\dev`) and network folders. A configured path that is not actually a separate volume collapses into its parent volume's row (no double counting). A junction or symlink resolves to its target's volume by reading its reparse data, never by opening the target; a link to a share or mapped network drive becomes a network folder keyed by the link path and is probed on the worker.
- **Folder mounts:** a volume mounted only in a folder (no drive letter, e.g. `C:\dev`) is enumerated like a lettered one, labelled by its path, and follows the same default rules (internal fixed → watched). It is polled by its GUID path, so a removed mount reads as unreachable rather than as the host drive; mounts appear and disappear with the 5-min rescan. (User, 2026-11-16.)
- **Per-volume rules:** threshold / step / dire in GB, or `enabled: false`. GB only — % fails on both 4 TB and 128 GB drives.
- **Keying:** by **volume GUID** (`\\?\Volume{…}\`, `GetVolumeNameForVolumeMountPointW`) so a rule follows a USB device across letters. GUID is per-machine (fine). Config stores the GUID plus a human label (`"E: SanDisk 64GB"`) for readability; match on GUID only. Network folders have no GUID → keyed by path. A UI/menu path to add a rule from a list of connected volumes (no GUID typing).

### Snooze (decided)

- Per-row and snooze-all; duration choice 10 min / 1 h / Next threshold (default 10 min; UI name for "until the next level").
- **Snooze holds** (replaces the v1 break-through rule): a timed snooze (10 min / 1 h) is not cleared by a new crossing or by entering dire; it ends only when its time runs out or the user wakes it. A crossing or dire entry during it is held and, if it still applies when the snooze ends, shows the card once (as a crossing). "Next threshold" still ends at the next crossing — that is its meaning. Snooze-all opens a quiet window for its duration (timed: until it runs out; "until next threshold": until any volume's next crossing, which ends it and shows — even while presenting, when it is caught up afterwards; started with nothing at risk it is capped at 1 h) or until the user wakes all: every alert is muted — crossings on drives that were healthy when Zz was pressed, dire entries (no dire pin either), reminders, unreachable drops — and recorded; when the window ends the card shows once if any of them still applies (a crossing only while the drive is still at or below the level it crossed). The header Zz and the plain "Snoozed" title reflect the window. (User, 2026-11-16.)
- **`direBreaksSnooze`** (default false): a volume entering dire wakes its manual snooze (per-volume or snooze-all, ending a snooze-all window), but never while presenting; a snoozed volume that entered dire while presenting breaks through when presenting ends. A drive the user snoozed while it was already dire is never woken. (User, 2026-11-16.)
- **Quiet while presenting** (`quietWhenPresenting`, default true): `SHQueryUserNotificationState` reporting busy (full-screen app), D3D full screen, presentation mode, or a Store app (`QUNS_APP`) whose foreground window is truly full-screen (not maximized, DWM frame exactly the monitor), counts as presenting; each change of the bit is logged with the raw state, and presence is re-read at startup and before acting on a poll or probe result. While presenting the card never fades in, a visible card (pinned or dire included) fades out, and `direBreaksSnooze` does not apply; tray click / relaunch still shows it, and the tray tooltip notes the quiet state. When presenting ends, pins are restored and one catch-up show covers any crossing (still at or below the level crossed), dire entry or unreachable drop that still applies and is not snoozed. Windows 11 Do Not Disturb has no documented query and is not detected. (User, 2026-11-16.)
- A dire volume **can** be snoozed, but **only for a timed duration — never "Next threshold"** (caps silence on a dire drive).
- Snoozed surface does not fade in for periodic reminders.
- Snooze-all (header Zz, or right-click/tray Snooze ▸ applied to all) hides the card immediately (fade out starts at once, no linger). Waking all does not hide. (User, 2026-11-15.)

### Pin (decided)

- Header **Pin** button, leftmost: Pin, Zz, opacity, settings, chevron. Drawn inverted (the Zz "active" look) while pinned.
- Pinned = the card never fades out on its own: no hold, linger or fade-out expiry. It stays until unpinned.
- A pin does not change opacity or click-through: at rest the card sits at idle opacity and is click-through; resting the cursor on it makes it interactive at full opacity as usual, and leaving lingers back to rest. (Separate from the dire pin, which forces full opacity and interactivity; with both, dire wins.)
- Unpinning lingers (`linger_ms`), then fades out as normal unless something else holds the card (hover, dire, hold time left).
- Pin wins over hide requests: snooze-all's immediate hide leaves a pinned card up; a tray left-click on a visible pinned card shows it as a tray click on a hidden card would (expanded, full opacity for the hold) instead of hiding it. Both end with that showing: once the hold is over and the cursor has left (and its linger run out), the card returns to the configured mode at idle opacity — never relayouting under the cursor.
- A pinned card at rest (idle, cursor elsewhere) polls the cursor every 100 ms instead of 50 ms; with the cursor on it the 50 ms rate resumes for the hover rest.
- Persisted as `"pinned"` in `config.json` (default `false`), saved on toggle, honoured at startup (the card fades in and stays) and on live reload.
- (User, 2026-11-16.)

## 5. Surface (decided — see `docs/design/`)

Visual spec = **option 2a, stack card** in `docs/design/handoff/README.md` (tokens, sizes, states, timings, halo, popups, click-through rules). Screenshots in `docs/design/screenshots/`. That handoff was written assuming drivecap lived inside exbar; **these overrides apply:**

| Handoff says | Drivecap does |
|---|---|
| Width 270 | Width 294: the header gained a fifth button (Pin, §4); the titles ("Disk space", "Snoozed") and the check countdown (§4 Polling) fit at 100 % |
| "sibling of the exbar toolbar", toolbar font/grip | Standalone app; keep the look (it's a family resemblance), default font `DEFAULT_GUI_FONT` |
| Enabled toggle in exbar's `+` menu; off by default | Installing drivecap is the opt-in. "Disable disk warnings" in settings popup/right-click becomes **Quit drivecap** (or pause — builder's call, mark it) |
| `~/.exbar/config.json` | `~/.drivecap/config.json` |
| Decisions to confirm (minimized drops unreachable; dire snoozable; default bottom-right) | Resolved: unreachable shown for 5 min then dropped (§4); dire snoozable for timed durations only; default bottom-right of primary work area, 12 px inset |

## 6. Constraints

- Rust 2024 edition, `windows` 0.61, GDI, layered top-level window (`WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, topmost). Never takes focus.
- All px through DPI scale; all colours branch on dark mode; work-area clamping; per-monitor position persistence.
- Same engineering conventions as exbar: pure-controller + Win32-adapter split, trait seams with mocks, `catch_unwind` at FFI boundaries, size caps (1,500-line file / 150-line function, prod and test counted separately).
- Per-user MSI (WiX v7), Run-key autostart, no UAC.

## 7. Entry point while nothing is at risk (decided: tray icon)

User chose **tray icon** (2026-11-15).

- `Shell_NotifyIconW` icon, always present while drivecap runs. Glyph is drawn at runtime (small disk shape) coloured by the worst non-snoozed severity: `muted` healthy, `warning`, `dire-accent`; snoozed-all uses `muted` with a "Zz" mark. Tooltip: worst volume + free space (e.g. `Drivecap — C: 14.8 GB free`), or `Drivecap — all drives healthy`.
- **Left-click:** shows the card in **expanded** mode (for that showing only) at full opacity: fade in 200 ms, hold 6 s, then normal hover/linger rules; stays while dire. Left-click again while shown hides it.
- **Right-click:** the card's right-click menu minus row items (Snooze ▸ · Volumes ▸ · Font… · Edit config.json · Quit drivecap). Volumes ▸ includes folder-mounted volumes, listed by path. (User, 2026-11-16.)
- Re-add the icon on the `TaskbarCreated` broadcast (Explorer restart).
- Start Menu re-launch of a running instance signals the running one (single-instance guard) to behave like a tray left-click, then exits.

## 8. Left to the builder (mark each as "builder's call" in the plan)

Debounce re-arm rule; module names; exact config schema shape; glyphs for header icons; halo vs. pulsing-border fallback; CLI subcommand names; single-instance mechanism.
