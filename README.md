<p align="center"><img src="docs/images/icon.png" width="96" alt=""></p>

# Drivecap

**Know a drive is filling up *before* your build fails.**

[![CI](https://github.com/jamison-wilde/drivecap/actions/workflows/ci.yml/badge.svg)](https://github.com/jamison-wilde/drivecap/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: Windows 10/11](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078D6)
![Rust 2024](https://img.shields.io/badge/rust-2024-orange)

Drivecap is a small Windows tray app that watches your drives and shows a
compact, always-on-top card when free space gets low. Build trees,
worktrees and package caches quietly eat tens of gigabytes until
something breaks. Drivecap warns you early, escalates as space gets
tight, and stays out of your way the rest of the time.

![Drivecap card with a dire drive, a warning drive and the settings popup](docs/images/hero.png)

## Features

- **Escalating warnings.** The card appears when free space drops below
  a threshold (default 20 GB) and again at every step below it (every
  5 GB). Between crossings it reminds you more and more often, from
  every 60 s at the threshold to every 10 s near the end.
- **Dire mode.** At 2 GB free the drive's row turns red and the card
  stays on screen with a slow halo until you deal with it.
- **No nagging.** A level you were already warned about stays quiet if
  free space wobbles around it. Snooze one drive or all of them for
  10 minutes, an hour, or until the next threshold. A timed snooze holds
  until it runs out, even through a new crossing or a dire drive; anything
  that happened meanwhile and still applies shows when it ends.
- **Quiet while presenting.** While a full-screen app or presentation mode
  is running, the card stays hidden (even a pinned one) and catches up
  once you're done. The tray icon still shows the state.
- **Never in the way.** The card never takes focus, and clicks pass
  through it while it's idle. Rest the cursor on it for a moment to
  interact, and drag it wherever you like. It remembers the spot on each
  monitor. Pin it from the header to keep it on screen.
- **Runway bars.** Each row shows how much space is left before the
  threshold, with a notch at every warning level.
- **Sensible defaults.** Internal drives are watched out of the box. USB
  sticks and USB hard drives are left out unless you opt them in, and a
  rule follows a drive across drive letters.
- **Folder mounts, junctions and network folders.** A drive mounted in a
  folder (like `C:\dev`) is listed and watched like any other. Add other
  paths in `extraPaths`: a junction or symlink counts against the drive it
  points to. Shares are checked on a background thread, so a dead share
  shows `?` instead of freezing anything.
- **Tray icon.** Its colour shows the worst drive at a glance. Click it
  to see every drive.
- **Where did the space go?** Double-click a drive on the card, or
  right-click the card or the tray icon, to see
  what grew since the last warning, yesterday or last week, a map of the
  whole drive, and its largest files. See [below](#where-did-the-space-go).
- Light and dark mode, high-DPI and multi-monitor aware. Asks for admin
  rights once, at install; never again while you use it. Starts at login.

## Screenshots

<table>
  <tr>
    <td align="center">
      <picture>
        <source media="(prefers-color-scheme: light)" srcset="docs/images/card-light.png">
        <img src="docs/images/card-dark.png" alt="Expanded card: dire, warning, snoozed, healthy and unreachable drives" width="449">
      </picture>
      <br><sub>Expanded: every watched drive, worst first</sub>
    </td>
    <td align="center">
      <picture>
        <source media="(prefers-color-scheme: light)" srcset="docs/images/card-minimized-light.png">
        <img src="docs/images/card-minimized-dark.png" alt="Minimized card with one warning drive" width="441">
      </picture>
      <br><sub>Minimized: only drives that need attention</sub>
    </td>
  </tr>
  <tr>
    <td align="center">
      <picture>
        <source media="(prefers-color-scheme: light)" srcset="docs/images/popup-settings-light.png">
        <img src="docs/images/popup-settings-dark.png" alt="Settings popup" width="345">
      </picture>
      <br><sub>Settings: snooze length, font, config, quit</sub>
    </td>
    <td align="center">
      <picture>
        <source media="(prefers-color-scheme: light)" srcset="docs/images/popup-opacity-light.png">
        <img src="docs/images/popup-opacity-dark.png" alt="Idle opacity popup" width="300">
      </picture>
      <br><sub>Idle opacity, previewed live on the card</sub>
      <br><br>
      <img src="docs/images/tray-icons.png" alt="Tray icons: healthy, warning, dire, snoozed" width="300">
      <br><sub>Tray icon: healthy, warning, dire, snoozed</sub>
    </td>
  </tr>
</table>

## Install

1. **Upgrading from 0.1.0?** Uninstall it first (**Settings → Apps →
   Drivecap → Uninstall**). 0.1.0 was installed for your account only;
   this version installs for the machine and does not replace it. Your
   settings in `~/.drivecap/` are kept. If you forget, Settings → Apps
   shows two Drivecap entries; uninstalling 0.1.0 afterwards also removes
   the login entry and closes the running tray, so start Drivecap once from
   the Start Menu after that.
2. Download `drivecap-<version>-x64.msi` from the
   [latest release](https://github.com/jamison-wilde/drivecap/releases/latest).
3. Run it and accept the one admin (UAC) prompt. Drivecap installs to
   `C:\Program Files\Drivecap\`, adds a Start Menu shortcut, and offers to
   launch right away. On its first run it adds itself to your account's
   startup programs.

The account that runs the installer is Drivecap's **owner**: the only
account that can ask for snapshots and read them. If you install with
"Run as different user", or type another account's admin password into
the UAC prompt, that other account becomes the owner. Run the installer
interactively, signed in as the person who will use Drivecap: an install
pushed as SYSTEM (Intune, SCCM, `psexec -s`) is refused, because SYSTEM
cannot own the snapshots.

Snapshot history belongs to one owner. An upgrade or repair run by the
owner keeps it; one run by a different account makes that account the
owner and starts with no history, so nobody reads snapshots taken for
someone else. Uninstall from **Settings → Apps**.
It removes the snapshot helper and its snapshots; your settings in `~/.drivecap/` are kept. If the window ever
says the snapshot store is insecure, **repair** the install (Control
Panel → Programs and Features → Drivecap → Repair, or run the MSI again).

> The MSI isn't code-signed yet, so Windows SmartScreen may ask you to
> confirm before it runs.

## Where did the space go?

Double-click a drive's row on the card, or right-click the card (on a
drive's row, for that drive) or the tray icon and pick **Where did the
space go?**. A window opens with three views of
the drive, built from *snapshots*: a record of how much space each folder
takes, taken once a day at a quiet moment, whenever a drive crosses a
warning level, and when you press **Refresh**.

- **Map** (the default): the whole drive as a treemap with an expandable
  size tree underneath. Click a box to select it in the size tree;
  double-click it to zoom in (the breadcrumb goes back up).
- **Changes** (where a warning opens it): how much free space the drive
  lost since the last warning, yesterday or last week, and which folders
  grew or shrank. Space the folders don't account for is shown as
  *unattributed*, so the numbers always add up.
- **Files**: the largest files, optionally grouped by type or category.

Rows are tagged **likely safe** (build output, caches, temp files, old
installers in Downloads), **check first** (things that may hold work, such
as worktrees, Downloads, emulator and VM images) or **system / won't
shrink by itself**. Untagged means unknown, never "safe". Right-click a
row or box to open it in Explorer or copy its path; double-clicking a row
also opens it.
**Nothing in Drivecap deletes anything**: you decide what to remove.

<table>
  <tr>
    <td align="center"><img src="docs/images/investigate-changes.png" alt="Changes view: what grew on C: since yesterday" width="400"><br><sub>Changes</sub></td>
    <td align="center"><img src="docs/images/investigate-map.png" alt="Map view: treemap and size tree of C:" width="400"><br><sub>Map</sub></td>
    <td align="center"><img src="docs/images/investigate-files.png" alt="Files view: the largest files on C:" width="400"><br><sub>Files</sub></td>
  </tr>
</table>

**How snapshots are taken.** Measuring every folder quickly means reading
the drive's NTFS file table (the MFT) directly, which needs admin rights.
The installer registers a scheduled task, `\Drivecap\Snapshot`, that runs
`drivecap.exe helper` as SYSTEM. It has no schedule of its own: Drivecap (the
tray app, or Refresh in the window) starts it, only your account may
start it, and nobody else may change it. The helper reads file names, sizes and dates from the file
table of your fixed internal NTFS drives (never file contents), writes a
snapshot, and exits within seconds. It never changes, moves or deletes
your files.

**Where snapshots live, and privacy.** Snapshots are kept for eight weeks
in `C:\ProgramData\Drivecap\snapshots\`, readable only by you (the owner),
administrators and SYSTEM. The helper sees every account's files, but
other accounts' profile folders are recorded only as one "Other users"
total, never by name. Requests from the tray app go through
`C:\ProgramData\Drivecap\requests\`, where you can add files but not read,
list or delete them. The helper's log is `C:\ProgramData\Drivecap\helper.log`
(administrators only).

## Using it

| Where | What |
|---|---|
| Tray icon, left-click | Show the card with every drive, even while presenting. Click again to hide it (a pinned card stays). |
| Tray icon, right-click | Where did the space go? (the worst drive), Snooze ▸, Volumes ▸ (pick which drives to watch, including drives mounted in a folder such as `C:\dev`), Font…, Edit config.json, Quit drivecap |
| Card header countdown (`42s`) | Time until the next free-space check. Click it to check every drive now. |
| Card header pin | Keep the card on screen until you unpin it. It still rests see-through and click-through. |
| Card header **Zz** | Snooze every drive that needs attention and hide the card (the title reads "Snoozed"; nothing else shows until the snooze ends, then anything that still applies shows once; "until next threshold" ends at the next crossing, or after 1 h if nothing was at risk). Click again to wake them. |
| Card header ◐ | Idle opacity (how see-through the card is when you're not pointing at it) |
| Card header ⚙ | Snooze length, font, edit config, quit |
| Card header chevron | Switch between all drives and warned drives only |
| Row **Zz** | Snooze just that drive |
| Double-click a row | Where did the space go? for that drive |
| Right-click a row | Where did the space go? (that drive), Snooze ▸, Hide this volume, Volumes ▸, Font…, Edit config.json, Quit |
| Drag the header | Move the card. The position is remembered per monitor. |

When something needs attention, the card fades in, holds for a few
seconds, and fades out. It doesn't wait for a click, and it doesn't
steal focus. A dire card is the exception: it stays on screen and
clickable until the drive recovers or you snooze it. A dire drive can
only be snoozed for a set time, never "until next threshold".

`drivecap status` prints the watched drives, their free space and zone.
Run `drivecap --help` for the other options.

## Configuration

Settings live in `~/.drivecap/config.json` (`%USERPROFILE%\.drivecap\`).
The file is written with defaults on first run and reloaded within two
seconds whenever you save it. A file that doesn't parse is left untouched;
drivecap keeps running on its previous settings and logs a warning.

```jsonc
{
  "defaults": { "thresholdGb": 20, "stepGb": 5, "direGb": 2 },
  "volumes": [
    // Per-drive overrides, matched by volume ID; "label" is just for you.
    { "id": "\\\\?\\Volume{…}\\", "label": "E: SanDisk 64GB", "thresholdGb": 8, "enabled": true }
  ],
  "extraPaths": ["C:\\work", "\\\\nas\\builds"],  // junctions, mount points, network folders
  "includeUsb": false,
  "pollIntervalSecs": 60,
  "idleOpacityPct": 50,
  "snooze": "10min",                // "10min" | "1h" | "nextLevel" (next threshold)
  "mode": "expanded",               // "expanded" | "minimized"
  "pinned": false,                  // true = the card stays on screen (header pin)
  "quietWhenPresenting": true,      // hide while a full-screen app / presentation runs
  "direBreaksSnooze": false,        // true = a drive going dire wakes its snooze (not while presenting)
  "font": { "face": "Segoe UI", "pointSize": 9, "weight": 400 },
  "colors": { "light": { "warning": "#C77800" }, "dark": {} },
  "scalePct": 100,
  "direHalo": true,                 // false = pulsing border instead of a halo
  "levelGaps": true
}
```

- Sizes are in GB as Explorer shows them (1 GB = 1024³ bytes).
- Picking drives in **Volumes ▸** writes their IDs for you; you never need
  to type a volume GUID. To bring back a network folder or mount point
  you hid, set its `enabled` entry to `true` or delete it.
- A path in `extraPaths` that lives on a drive already being watched
  doesn't get its own row.
- Fade, hold and reminder timings live under `timings`.
- The card position is saved in `~/.drivecap/position.json`. Logs go to
  `%TEMP%\drivecap.log`, which rolls over to `drivecap.log.1` at 5 MB.

## Build from source

Requires Windows, the [Rust toolchain](https://rustup.rs/) and, for the
installer, [WiX v7](https://wixtoolset.org/) with the Util and UI
extensions.

```bash
cargo build --release --workspace              # target/release/drivecap.exe + drivecap-investigate.exe
cargo test
./scripts/build-msi.sh                         # target/wix/drivecap-<version>-x64.msi
```

Before pushing, run the full check:

```bash
cargo fmt && cargo clippy --all-targets && cargo test && ./scripts/doc-check.sh
```

The README images are rendered by the real drawing code:
`cargo test -p drivecap-cli --lib -- --ignored dump_readme_images && node scripts/readme-images.mjs`.
The "Where did the space go?" screenshots show a fictional drive, never a
real store: `cargo run -p drivecap-investigate --features dev -- --demo --theme dark --tab changes`
(or `map`, `files`).

## How it's built

The tray app and the snapshot helper are one Rust binary, `drivecap.exe`,
that uses the Win32 API directly (`windows` crate, GDI and layered
windows), with no UI framework and no web view. The "Where did the space
go?" window is a separate, short-lived `drivecap-investigate.exe` (egui),
so the resident tray app stays small. Every decision about when to warn, when to fade and what to
draw lives in plain, unit-tested modules. Thin Win32 layers only carry
those decisions out. See [`CLAUDE.md`](CLAUDE.md) for the module map and
[`docs/adrs/`](docs/adrs/) for the design decisions.

## License

MIT. See [`LICENSE`](LICENSE).
