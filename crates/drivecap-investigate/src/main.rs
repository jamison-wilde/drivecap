//! `drivecap-investigate.exe` — the "Where did the space go?" window.
//!
//! Started by the tray app as its own short-lived, unelevated process:
//!
//! ```text
//! drivecap-investigate.exe --volume <\\?\Volume{…}\> [--from-warning <unix-seconds>]
//! ```
//!
//! It reads the helper's snapshot store (never writes to it), can ask the
//! helper for a new snapshot (a request file + the scheduled task), and
//! shows three views of one drive: Changes, Map, Files. Nothing in it
//! deletes, moves or modifies files.
//!
//! Layout: pure models (`viewmodel`, `changes`, `format`, `tags`, `data`)
//! with no egui types; the `session` worker behind an `Env` seam; Win32
//! adapters (`sys`, `explorer`); egui drawing (`app`, `ui`, `theme`).

// Release builds have no console (the tray app launches this directly).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod changes;
mod data;
#[cfg(feature = "dev")]
mod demo;
mod explorer;
mod files;
mod format;
mod map;
mod session;
mod sys;
mod tags;
mod theme;
mod treemap;
mod ui;
mod viewmodel;

use std::path::PathBuf;
use std::sync::mpsc::channel;

use clap::Parser;
use drivecap_cli::log::{self as drivecap_log, LogLevel};
use drivecap_cli::paths;

/// Command line.
#[derive(Parser, Debug)]
#[command(
    name = "drivecap-investigate",
    version,
    about = "Where did the space go?"
)]
struct Args {
    /// The volume's GUID path, `\\?\Volume{…}\` (default: the first
    /// supported volume).
    #[arg(long)]
    volume: Option<String>,
    /// Opened from a warning: the crossing's time, Unix seconds.
    #[arg(long)]
    from_warning: Option<i64>,
    /// Log verbosity for %TEMP%\drivecap.log.
    #[arg(long, value_enum, default_value_t = LogLevel::Info)]
    log_level: LogLevel,
    /// Developer builds only: read snapshots from this store instead of
    /// %ProgramData%\Drivecap\snapshots.
    #[cfg(feature = "dev")]
    #[arg(long)]
    store_root: Option<PathBuf>,
    /// Developer builds only: show a fictional drive with five weeks of
    /// snapshots (README screenshots); reads no real store or volume.
    #[cfg(feature = "dev")]
    #[arg(long, conflicts_with = "store_root")]
    demo: bool,
    /// Developer builds only: open on this tab (changes, map, files), for
    /// screenshots.
    #[cfg(feature = "dev")]
    #[arg(long)]
    tab: Option<String>,
    /// Developer builds only: force the theme (light, dark), for
    /// screenshots.
    #[cfg(feature = "dev")]
    #[arg(long)]
    theme: Option<String>,
}

impl Args {
    /// A forced theme: `Some(dark)`.
    fn forced_dark(&self) -> Option<bool> {
        #[cfg(feature = "dev")]
        if let Some(t) = &self.theme {
            return Some(t == "dark");
        }
        None
    }

    /// The tab to open on: Changes when opened from a warning (spec
    /// §5.3), else Map.
    fn tab(&self) -> app::Tab {
        #[cfg(feature = "dev")]
        match self.tab.as_deref() {
            Some("map") => return app::Tab::Map,
            Some("files") => return app::Tab::Files,
            Some("changes") => return app::Tab::Changes,
            _ => {}
        }
        if self.from_warning.is_some() {
            app::Tab::Changes
        } else {
            app::Tab::Map
        }
    }

    /// The store to read, and whether it is a developer's own.
    fn store_root(&self) -> (PathBuf, bool) {
        #[cfg(feature = "dev")]
        if let Some(r) = &self.store_root {
            return (r.clone(), true);
        }
        (paths::snapshot_root(), false)
    }
}

/// Segoe UI from the system, so the window reads as Windows text; egui's
/// own font stays as the fallback for anything Segoe lacks.
fn install_fonts(ctx: &egui::Context) {
    let windir =
        std::env::var_os("WINDIR").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let Ok(bytes) = std::fs::read(windir.join("Fonts").join("segoeui.ttf")) else {
        log::info!("investigate: Segoe UI not found; using egui's font");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "segoe".into(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            list.insert(0, "segoe".into());
        }
    }
    ctx.set_fonts(fonts);
}

/// The app icon (the tray app's), for the title bar and taskbar.
const ICO: &[u8] = include_bytes!("../../drivecap-cli/assets/drivecap.ico");

/// The PNG image of the entry `size` px wide in a PNG-compressed `.ico`.
fn ico_png(ico: &[u8], size: u8) -> Option<&[u8]> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(ico.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(ico.get(o..o + 4)?.try_into().ok()?) as usize);
    let count = usize::from(u16_at(4)?);
    (0..count).find_map(|i| {
        let e = 6 + 16 * i;
        if *ico.get(e)? != size {
            return None;
        }
        let (len, off) = (u32_at(e + 8)?, u32_at(e + 12)?);
        ico.get(off..off.checked_add(len)?)
    })
}

/// Builds the worker's [`session::Env`] on the worker thread.
type MakeEnv = Box<dyn FnOnce() -> Box<dyn session::Env> + Send>;

impl Args {
    /// The worker's environment: the real store and volumes, or (dev
    /// builds, `--demo`) the fictional drive.
    fn make_env(&self) -> MakeEnv {
        #[cfg(feature = "dev")]
        if self.demo {
            return Box::new(|| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                // The demo's clock moves in 10-minute steps, so screenshots
                // taken in one run show the same times.
                Box::new(demo::DemoEnv::new(now - now.rem_euclid(600)))
            });
        }
        let (root, dev_store) = self.store_root();
        Box::new(move || Box::new(sys::Win32Env::new(root, dev_store)))
    }
}

/// Start the [`session`] worker on the environment `make_env` builds. It
/// sends to `msgs` and wakes `ctx`; if it panics or cannot start, the
/// window shows the Failed screen instead of spinning forever.
fn spawn_session(
    ctx: egui::Context,
    make_env: MakeEnv,
    cmds: std::sync::mpsc::Receiver<session::Cmd>,
    msgs: std::sync::mpsc::Sender<session::Msg>,
) {
    let fail = {
        let (ctx, msgs) = (ctx.clone(), msgs.clone());
        move |message: String| {
            let _ = msgs.send(session::Msg::Screen(viewmodel::Screen::Failed {
                message,
                log: drivecap_log::log_path().display().to_string(),
            }));
            ctx.request_repaint();
        }
    };
    let fail_spawn = fail.clone();
    let spawned = std::thread::Builder::new()
        .name("session".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let env = make_env();
                let out = |m| {
                    let _ = msgs.send(m);
                    ctx.request_repaint();
                };
                session::run(env.as_ref(), &cmds, &out);
            }));
            if r.is_err() {
                log::error!("investigate: the session worker panicked");
                fail("the window's worker stopped unexpectedly".into());
            }
        });
    if let Err(e) = spawned {
        log::error!("investigate: cannot start the worker: {e}");
        fail_spawn(format!("cannot start the window's worker ({e})"));
    }
}

fn main() {
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            drivecap_log::init(LogLevel::Info);
            log::warn!("investigate: bad arguments: {e}");
            // A release build has no console; this reaches a dev's terminal.
            let _ = e.print();
            std::process::exit(2);
        }
    };
    drivecap_log::init(args.log_level);
    log::info!(
        "investigate: start volume={:?} from_warning={:?}",
        args.volume,
        args.from_warning
    );
    let (cmd_tx, cmd_rx) = channel();
    let (msg_tx, msg_rx) = channel();
    let make_env = args.make_env();
    let from_warning = args.from_warning;
    let first = args.volume.clone();
    let tab = args.tab();
    let forced_dark = args.forced_dark();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Where did the space go? \u{2014} Drivecap")
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([640.0, 420.0])
            .with_icon(
                ico_png(ICO, 64)
                    .and_then(|png| eframe::icon_data::from_png_bytes(png).ok())
                    .unwrap_or_default(),
            ),
        ..Default::default()
    };
    let result = eframe::run_native(
        "drivecap-investigate",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            let worker_cmds = cmd_tx.clone();
            spawn_session(cc.egui_ctx.clone(), make_env, cmd_rx, msg_tx);
            let app = app::App::new(cc, cmd_tx, msg_rx, from_warning.is_some(), tab, forced_dark);
            // Open the asked-for volume, or the first supported one once
            // the list arrives (the worker handles an unknown id).
            let volume = first.unwrap_or_default();
            let _ = worker_cmds.send(session::Cmd::Open {
                volume,
                from_warning,
            });
            Ok(Box::new(app))
        }),
    );
    if let Err(e) = result {
        log::error!("investigate: window failed: {e}");
    }
    log::info!("investigate: exit");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_on_map_unless_from_a_warning() {
        let plain = Args::parse_from(["drivecap-investigate"]);
        assert_eq!(plain.tab(), app::Tab::Map);
        let warned = Args::parse_from(["drivecap-investigate", "--from-warning", "1800000000"]);
        assert_eq!(warned.tab(), app::Tab::Changes);
    }

    #[test]
    fn the_icon_has_a_64px_png() {
        let png = ico_png(ICO, 64).expect("64 px entry");
        assert_eq!(&png[..4], b"\x89PNG");
        assert_eq!(ico_png(&ICO[..10], 64), None, "truncated");
    }
}
