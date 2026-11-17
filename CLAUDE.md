# CLAUDE.md

Orientation for AI coding tools working in this repo.

## Project

**Drivecap** — a Rust Windows tray app that watches volume free space and shows a small, always-on-top, never-focus-stealing card with escalating, debounced, snoozable warnings, plus a "Where did the space go?" window built from snapshots that an on-demand SYSTEM helper takes. Split out of exbar; plumbing (DPI, dark mode, logging, error type) is copied, not shared. See `README.md` for user-facing details, `docs/superpowers/specs/2026-11-15-drivecap-design.md` for the design and `docs/superpowers/specs/2026-11-16-drivecap-investigate-design.md` for the investigate feature.

## Layout

```
drivecap/
├── Cargo.toml                          # workspace
├── crates/
│   ├── drivecap-cli/                   # lib + bin: drivecap.exe (tray app, helper, MSI subcommands)
│       ├── Cargo.toml                  # [lints.rust]/[clippy]/[rustdoc] gates; feature `dev-helper` (never shipped)
│       ├── build.rs                    # winres version metadata + PerMonitorV2 DPI manifest, linked into the drivecap bin only
│       ├── src/
│       │   ├── lib.rs                  # Crate-level rustdoc + pub mod declarations
│       │   ├── bin/
│       │   │   └── drivecap.rs         # CLI entry: `run` (default), `status`, `helper` (elevated snapshot helper); hidden MSI-only `install-task`, `uninstall-task`, `remove-autostart`
│       │   ├── theme.rs                # DPI scale, uncached dark-mode read
│       │   ├── log.rs                  # LogLevel + FileLogger (log crate) → %TEMP%\drivecap.log
│       │   ├── error.rs                # DrivecapError + DrivecapResult
│       │   ├── clock.rs                # Clock trait + SystemClock + MockClock (time-source seam)
│       │   ├── paths.rs                # Filesystem layout (~/.drivecap/)
│       │   ├── config.rs               # Config schema, defaults, load/save — ~/.drivecap/config.json
│       │   ├── alerts.rs               # Pure alert engine: zones, levels, debounce, snooze, schedule
│       │   ├── palette.rs              # Light/dark colour tokens
│       │   ├── model.rs                # Pure surface view model (rows, bar fill, value text)
│       │   ├── visibility.rs           # Pure fade / hold / linger / click-through state machine
│       │   ├── layout.rs               # Pure card layout + hit testing
│       │   ├── position.rs             # Position store + work-area clamping — ~/.drivecap/position.json
│       │   ├── volumes.rs              # Volume enumeration + local free-space query (FFI)
│       │   ├── net_probe.rs            # Network free-space probe worker (3 s budget)
│       │   ├── presence.rs             # "Presenting?" seam over SHQueryUserNotificationState (quiet while presenting)
│       │   ├── controller.rs           # Pure app controller: events in, Effects out
│       │   ├── polling.rs              # Pure per-volume collection: scan reconcile, poll schedule, snooze
│       │   ├── raster.rs               # Pure raster helpers (premultiplied alpha, halo)
│       │   ├── paint.rs                # GDI painter → UpdateLayeredWindow (+ paint/fonts.rs, gdi.rs, glyphs.rs)
│       │   ├── card_wnd/               # Card window: mod (wndproc, pump, state), effects (apply_effects), input (mouse/drag), placement (monitors, position.json), render (GDI resources, paint, show/hide), popups (popup open/place/input/dismissal), shell (tray, right-click menus, font dialog)
│       │   ├── single_instance.rs      # Named-mutex guard + Drivecap.Show relaunch signal
│       │   ├── tray.rs                 # Shell_NotifyIconW tray icon: runtime-drawn severity glyph, tooltip, v4 callbacks
│       │   ├── menu.rs                 # Pure menu model: card/tray menus, id → Command
│       │   ├── contextmenu.rs          # TrackPopupMenu wrapper (submenus, checks)
│       │   ├── popup_wnd.rs            # Opacity / settings popups: geometry, slider, dismissal, window class (+ popup_wnd/render.rs)
│       │   ├── font.rs                 # ChooseFontW picker
│       │   ├── helper_task.rs          # Starts the \Drivecap\Snapshot scheduled task (ADR-0004)
│       │   ├── helper_store.rs         # Protected %ProgramData%\Drivecap store: ACL checks, no-follow opens (ADR-0005) (+ helper_store/files.rs: request take, atomic writes, HelperFsStore)
│       │   ├── helper.rs               # `drivecap helper` core: drain requests, snapshot, prune (+ helper/win32.rs glue, helper/tests.rs)
│       │   ├── mft_source.rs           # MftSource seam + Win32MftSource raw $MFT reader (4 MiB streaming)
│       │   ├── snapshot_requests.rs    # Pure request-file format + validation
│       │   ├── snapshot_sched.rs       # Pure snapshot triggers: daily quiet moment, warning crossings, helper status
│       │   ├── snapshot_trigger.rs     # Worker thread: write a request file, start the helper task
│       │   ├── install.rs              # `install-task`/`uninstall-task` pure core: task XML + SDDLs, read-back checks, exe-location policy, owner.json (+ install/task.rs COM registration, install/keep.rs pure keep-or-recreate decision, install/store.rs no-follow observe / tree delete / store setup, install/win32.rs orchestration)
│       │   ├── autostart.rs            # Owner's HKCU Run value: written by the app on first run, stale 0.1.0 value replaced
│       │   └── helper_proof.rs         # `dev-helper` feature only: ADR-0004 elevation proof
│       └── wix/
│           └── main.wxs                # WiX v4-schema installer definition (built with WiX v7)
│   ├── drivecap-snap/                  # Pure snapshot core: mft (record parser), tree (+ tree/nodes.rs), privacy, snapshot, store, compare, classify
│   └── drivecap-investigate/           # bin: drivecap-investigate.exe, the egui "Where did the space go?" window (Changes / Map / Files); own build.rs resource; feature `dev` (never shipped)
├── scripts/
│   ├── build-msi.sh                    # builds both exes (release, no dev features), checks `helper --once` is rejected, invokes `wix build`
│   ├── dev-register-helper-task.ps1    # dev-only: register / verify (-VerifyOnly) / unregister the helper task for a local build
│   ├── doc-check.sh                    # RUSTDOCFLAGS="-D warnings" cargo doc gate
│   └── extract-changelog.sh            # release-notes extraction from CHANGELOG.md
├── docs/adrs/                          # architectural decision records
└── .github/
    └── workflows/
        └── ci.yml                      # GitHub Actions: lint, test, doc-check, build-msi
```

## Commands

All commands assume `cargo` is on PATH (`export PATH="$HOME/.cargo/bin:$PATH"` in git-bash).

- **Build:** `cargo build --release --workspace` (`drivecap.exe` + `drivecap-investigate.exe`)
- **Run unit tests:** `cargo test` (one module: `cargo test -p drivecap-cli <module>::`)
- **Run:** `./target/release/drivecap.exe [run|status] [--log-level error|warn|info|debug|trace]` — `run` is the default when no subcommand is given
- **Build MSI:** `./scripts/build-msi.sh` → `target/wix/drivecap-<version>-x64.msi` (requires WiX v7 — see "MSI installer")
- **Doc gate:** `./scripts/doc-check.sh` — runs `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace`
- **Pre-push gate:** `cargo fmt && cargo clippy --all-targets && cargo test && ./scripts/doc-check.sh` — all four must pass (also `cargo clippy --all-targets -p drivecap-cli --features dev-helper` and `cargo clippy --all-targets -p drivecap-investigate --features dev`; helper work: `cargo test -p drivecap-cli --features dev-helper`)
- **Helper live checks (elevated):** `cargo build --profile devopt -p drivecap-cli --features dev-helper`, then `target\devopt\drivecap.exe helper --once C:\ --store-root <repo>\tmp\helper-store-live`. The `dev-helper` feature (`--proof`, `--once`, `--store-root`) is never in a shipped build.

## Architecture

### Pure controller + Win32 adapters (ADR-0001)

Every decision lives in a pure, unit-tested core with no Win32: `config`, `alerts`, `model`, `visibility`, `layout`, `raster`, `controller`, `menu`. The controller takes events (timer ticks, samples, pointer input, menu picks) and returns `Effect`s. Thin Win32 adapters — `volumes`, `net_probe`, `paint`, `card_wnd`, `tray`, `popup_wnd`, `contextmenu`, `font` — translate `WM_*` messages into events and execute the returned effects. New interaction logic follows the same split.

### Trait seams (ADR-0002)

Win32 surfaces that tests need to control sit behind traits held as `Box<dyn Trait>`, with a `Win32*` production impl and a mock in the trait file's `test_mocks` sub-module. First seam: `clock::Clock` (`SystemClock` / `MockClock`); volume queries and the network probe follow.

### Error handling and logging

`crate::error::DrivecapError` is the unified error type (`Win32`, `Io`, `Json`, `Config`); `DrivecapResult<T> = Result<T, DrivecapError>`. The `warn_on_err!` macro logs-and-continues on `Result`s where failing isn't appropriate (most Win32 one-shot calls).

Logging goes through the `log` crate. `FileLogger` in `log.rs` is the sink; verbosity comes from `--log-level` (default `info`).

### Packaging and the helper (ADR-0004, ADR-0005; ADR-0003 superseded)

Per-machine MSI (one UAC prompt) installs both exes to `C:\Program Files\Drivecap\` and, through `drivecap.exe install-task` run as SYSTEM, keeps a trusted existing `%ProgramData%\Drivecap\` store (no-follow trust check, `install/keep.rs`; snapshot history survives upgrade and repair) or deletes and recreates it and registers the `\Drivecap\Snapshot` task (SYSTEM, highest, no triggers, action exactly `"<exe>" helper`). The unelevated tray app writes a request file to `requests\` and starts the task (`helper_task`); the helper snapshots, prunes and exits. The app writes its own `HKCU\…\Run\Drivecap` value for the owner on first run (`autostart`); the MSI writes no per-user registry.

## Gotchas

- **`windows` crate v0.61 quirks**:
  - `BOOL` is `windows_core::BOOL`, NOT `windows::Win32::Foundation::BOOL`
  - `GetSysColor` / `SYS_COLOR_INDEX` are in `Win32::Graphics::Gdi`, not `Win32::UI::WindowsAndMessaging`
  - Many APIs take `Option<HWND>` / `Option<HMENU>` / `Option<HINSTANCE>`
  - `DeleteObject` expects `HGDIOBJ`; convert with `.into()` from `HBRUSH` / `HPEN` / `HFONT`
- **`hCursor` on every window class**: `WNDCLASSEXW.hCursor` MUST be set (`IDC_ARROW`). Without it `DefWindowProc::WM_SETCURSOR` falls back to a null class cursor and the cursor "disappears" over our windows — hover events still fire, only the visible cursor is missing.
- **`run` must not show a console**: `drivecap.exe run` calls `FreeConsole()` first to detach from any inherited console (the MSI's post-install action otherwise opens a visible terminal). Don't add `println!` after `FreeConsole` — it silently no-ops. Release builds are also `windows_subsystem = "windows"`.
- **Catch panics at FFI boundaries**: every `extern "system"` callback body (wndproc, timer proc, enum callbacks) is wrapped in `std::panic::catch_unwind`; log the panic and return the default value. Unwinding across FFI is undefined behaviour.
- **Never take focus**: the card is `WS_POPUP` with `WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST` (+ `WS_EX_TRANSPARENT` while click-through). Only call `SetForegroundWindow`/`SetFocus` before `TrackPopupMenu` (required for menu dismissal) and for `ChooseFontW`.
- **DPI**: the PerMonitorV2 manifest in `build.rs` is applied before any user code runs. All UI pixel values pass through `theme::scale(px, dpi)` (× `config.scale_pct / 100`) — no hardcoded pixels.
- **Dark mode**: all colours come from the light/dark palette, chosen by `theme::read_dark_mode()` — never assume dark. The read is uncached so a theme switch repaints correctly; read it once per repaint, not per element.
- **State directory**: persisted user state lives under `~/.drivecap/` (`config.json`, `position.json`); the log is `%TEMP%\drivecap.log`. Don't add state files elsewhere. Machine state (snapshots, requests, `owner.json`, `helper.log`, the run lock `helper.lock`) lives in `%ProgramData%\Drivecap\`, created only by the installer and the helper.
- **`WM_CLOSE` is the shutdown path**: the MSI's `util:CloseApplication` sends `WM_CLOSE` to the card, waits up to `Timeout` (unset → the 5 s default) for it to exit, then terminates it — `TerminateProcess="500"` is the exit code given to `TerminateProcess`, not a wait in ms. `WM_CLOSE` and `Effect::Quit` share one handler (save `position.json`, `DestroyWindow`, `WM_DESTROY` → `PostQuitMessage(0)`) — keep it fast and never prompt or block in it.
- **Card state re-entrancy**: `card_wnd`'s `AppState` is a `RefCell` in `GWLP_USERDATA`, reached only via `with_state`. Calls that re-enter the wndproc with handled messages (`ShowWindow`, `SetCapture`/`ReleaseCapture`, `DestroyWindow`, `ShellExecuteW`, `TrackPopupMenu`, `ChooseFontW`) go through a deferred `WinOp`, never inline while the state is borrowed.
- **The helper runs as SYSTEM: treat its inputs as hostile** (ADR-0005). Everything under `%ProgramData%\Drivecap\` is opened no-follow and checked on the handle (owner SY/BA, DACL, link count, reparse point). The helper takes no arguments in a shipped build (`helper_rejects_any_extra_argument`); never add a task-action argument or a `$(ArgN)` placeholder. As SYSTEM, `%TEMP%` is the user-writable `C:\Windows\Temp`: the helper logs only to `helper.log` in the store, and `install-task` / `uninstall-task` only to stdout (the MSI log).
- **Task and store security descriptors are set at creation, never after**: `install-task` creates the `\Drivecap` folder with `CreateFolder(name, sddl)` and registers the task with its SDDL and `TASK_DONT_ADD_PRINCIPAL_ACE` (owner BA, protected `P` DACL, the owner gets GR / GR GX), then reads both back. Without `P` the folder inherits Authenticated Users write from the root folder.
- **Dev features never ship**: `drivecap-cli`'s `dev-helper` (`helper --proof/--once/--store-root`) and `drivecap-investigate`'s `dev` (`--store-root`, `--demo`: a fictional drive for the README screenshots, `--theme`, `--tab`). `build-msi.sh` builds with no features and refuses to package unless `drivecap.exe helper --once C:\` exits 2. A dev task registration (`scripts/dev-register-helper-task.ps1`) against a user-writable exe is a user→SYSTEM hole: `-Unregister` right after testing.
- **Install folder is pinned**: `InstallDir` is a private MSI property reset by a SetDirectory action, and `install-task` refuses any exe that is not `<Program Files>\Drivecap\drivecap.exe` or whose file, folder or any ancestor is writable by a non-admin.
- **Resources per exe**: each exe carries its own winres resource. `drivecap-cli/build.rs` compiles its resource in a child run and links it with `rustc-link-arg-bin=drivecap`, because winres's own `rustc-link-lib` would carry it through the lib into `drivecap-investigate.exe` and collide with that exe's VERSION resource (CVT1100).
- **Never reuse exbar's UpgradeCode**: drivecap's MSI UpgradeCode is `F04B1403-DE21-41D0-9AB5-3C30AA482CAD`, fixed forever. Reusing exbar's would make one product's installer uninstall the other.

## Logging

All logs go to `%TEMP%\drivecap.log` with format `HH:MM:SS.mmm [LEVEL] pid=N message` (UTC). At startup a log over 5 MB is renamed to `drivecap.log.1` (replacing the old one). Each poll is one info line with its timing (`poll C:\ 42us: 120 GB`, network results tagged `(network)`). First diagnostic tool when something misbehaves:

```bash
cat "$TEMP/drivecap.log"
```

## MSI installer (WiX)

Defined in `crates/drivecap-cli/wix/main.wxs` (WiX v4 schema), built by `./scripts/build-msi.sh`, which invokes `wix build` directly (`cargo-wix` generates WiX v3 templates and can't drive WiX v7).

The MSI:
- **Per-machine install** (`Scope="perMachine"`, one UAC prompt) of `drivecap.exe` and `drivecap-investigate.exe` to `[ProgramFiles64Folder]Drivecap` (private `InstallDir`, pinned). 0.1.0 was per-user: users uninstall it first (no cross-scope upgrade)
- **Owner** = MSI `UserSID` (the installing account), passed as `install-task --owner-sid [UserSID]`
- **Custom actions** (`WixQuietExec`, stdout → MSI log): `DrivecapInstallTask` (deferred, SYSTEM, `Return="check"`; install, repair, upgrade) with `DrivecapRollbackTask` (rollback of a first install only → `uninstall-task`); `DrivecapUninstallTask` (deferred, SYSTEM, uninstall only, not during an upgrade's removal); `DrivecapRemoveAutostart` (deferred, impersonated = as the user, before `RemoveFiles`, uninstall only). Debug with `msiexec /i <msi> /l*v tmp\install.log` and search for `install-task:`
- **No HKCU writes**: the app writes its own Run value on first run (`autostart`); the shortcut's KeyPath is HKLM
- **Start Menu shortcut** (all users) so users can re-launch it
- **Post-install launch** via the "Launch Drivecap now" checkbox (WixShellExec from the UI process, no args → `run` default). The UI process is unelevated when the MSI is double-clicked; an MSI started from an elevated prompt launches the tray elevated
- **Repair** stays enabled (no `ARPNOREPAIR`): it re-registers the task and keeps a store that passes the no-follow trust check for the same owner, recreating an untrusted one (or one recorded for another owner) — the fix for "snapshot store is insecure"
- **`util:CloseApplication`** shuts down a running `drivecap.exe` (tray or helper) and `drivecap-investigate.exe` before file replacement on upgrade/uninstall

WiX v7 install (one-time per machine):
```
dotnet tool install --global wix --version 7.0.0
wix eula accept wix7
wix extension add --global WixToolset.Util.wixext/7.0.0
wix extension add --global WixToolset.UI.wixext/7.0.0
```

## Adding a new feature

1. Prefer inline `#[cfg(test)] mod tests`. Pure modules are fully unit-testable; Win32-touching code is tested through trait seams + mocks. Only Win32-API-heavy code (paint, wndproc dispatch) stays manual-smoke.
2. New state-machine logic: pure core + thin adapter (ADR-0001).
3. New Win32 surface needing tests: trait + `Win32*` impl + mock (ADR-0002).
4. Size caps: 1,500-line file / 150-line function, production and test lines counted separately; flag growth past 900 / 90.
5. Before pushing, run the pre-push gate above.
