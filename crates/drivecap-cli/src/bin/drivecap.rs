//! Binary entry point for drivecap.
//!
//! Three subcommands:
//!
//! - `drivecap run` — production (and the default when no subcommand is
//!   given). Started by the owner's `HKCU\…\Run\Drivecap` value at login
//!   (written by the app itself on its first run, [`autostart`]) and by
//!   the Start Menu shortcut. Calls `FreeConsole()` immediately so
//!   launches never flash a console window.
//! - `drivecap status` — diagnostic. Prints the volumes table to the
//!   console and exits.
//! - `drivecap helper` — the elevated snapshot helper, started on demand
//!   by the `\Drivecap\Snapshot` scheduled task (ADR-0004); never run by
//!   hand in production.
//!
//! Hidden, for the per-machine MSI only: `install-task --owner-sid <SID>`
//! and `uninstall-task` (as SYSTEM: the store, `owner.json`, the task;
//! see [`install`]), and `remove-autostart` (as the user, at uninstall).
//!
//! The runtime modules live in the `drivecap_cli` library crate; this
//! binary only orchestrates them.

// In release builds, mark this binary as Windows-subsystem so no console
// is allocated at launch. A console-subsystem binary, when launched via
// the MSI post-install action, the Run key, or a Start Menu shortcut,
// causes Windows Terminal (if set as default terminal) to briefly claim
// the console as a new tab — which then vanishes when `FreeConsole()`
// runs inside `run()`. Debug builds remain console-subsystem so
// `cargo run -- status` prints to the terminal during development, and
// so do `dev-helper` builds (`helper --once` prints its report).
#![cfg_attr(
    all(not(debug_assertions), not(feature = "dev-helper")),
    windows_subsystem = "windows"
)]

use clap::{Parser, Subcommand};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole};

use drivecap_cli::alerts::{Zone, zone_for};
use drivecap_cli::autostart;
use drivecap_cli::card_wnd;
use drivecap_cli::config::Config;
use drivecap_cli::helper;
#[cfg(feature = "dev-helper")]
use drivecap_cli::helper_proof;
#[cfg(feature = "dev-helper")]
use drivecap_cli::helper_store;
use drivecap_cli::install;
use drivecap_cli::log::{self as drivecap_log, LogLevel};
use drivecap_cli::model::format_free;
use drivecap_cli::paths;
use drivecap_cli::single_instance::{self, Instance};
use drivecap_cli::volumes::{self, VolumeSource, Win32Volumes};

/// Named mutex guarding the single running instance.
const SINGLE_INSTANCE_MUTEX: &str = r"Local\Drivecap-SingleInstance-v1";

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "drivecap",
    version,
    about = "Always-on-top disk-space warner for Windows"
)]
struct Cli {
    /// Log verbosity for %TEMP%\drivecap.log
    #[arg(long, value_enum, default_value = "info")]
    log_level: LogLevel,

    /// No subcommand = `run` (this is how the MSI's WixShellExec
    /// launches us post-install).
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the tray app and warning card (default; started by the Run key)
    Run,
    /// Print the watched volumes and their free space
    Status,
    /// Elevated snapshot helper (started by the scheduled task)
    Helper {
        /// `dev-helper` builds only (ADR-0004 elevation proof): write the token
        /// identity to %ProgramData%\Drivecap\proof.txt and exit
        #[cfg(feature = "dev-helper")]
        #[arg(long)]
        proof: bool,
        /// `dev-helper` builds only (live checks): snapshot this mount (C:\,
        /// C:\dev\) without a request file; print timing and coverage
        #[cfg(feature = "dev-helper")]
        #[arg(long, value_name = "MOUNT")]
        once: Option<String>,
        /// `dev-helper` builds only, with --once: use this folder as the store
        /// instead of %ProgramData%\Drivecap (no ACL checks)
        #[cfg(feature = "dev-helper")]
        #[arg(long, value_name = "DIR", requires = "once")]
        store_root: Option<std::path::PathBuf>,
    },
    /// MSI only (deferred, as SYSTEM): recreate the protected store and
    /// owner.json, register the helper task (ADR-0004, ADR-0005)
    #[command(hide = true)]
    InstallTask {
        /// The owner: the installing account (MSI UserSID)
        #[arg(long, value_name = "SID")]
        owner_sid: String,
    },
    /// MSI only (uninstall, rollback; as SYSTEM): remove the task and store
    #[command(hide = true)]
    UninstallTask,
    /// MSI only (uninstall, as the user): remove our login Run value
    #[command(hide = true)]
    RemoveAutostart,
}

fn main() {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Run) {
        Cmd::Run => run(cli.log_level),
        Cmd::Status => status(),
        Cmd::InstallTask { owner_sid } => {
            install::init_stdout_log();
            std::process::exit(report("install-task", install::install(&owner_sid)));
        }
        Cmd::UninstallTask => {
            install::init_stdout_log();
            std::process::exit(report("uninstall-task", install::uninstall()));
        }
        Cmd::RemoveAutostart => {
            // Never fails the uninstall: a leftover Run value is harmless.
            report("remove-autostart", autostart::remove());
        }
        #[cfg(feature = "dev-helper")]
        Cmd::Helper {
            proof,
            once,
            store_root,
        } => {
            if proof {
                helper_proof_main(cli.log_level);
                return;
            }
            let dev = once.map(|mount| helper::DevOnce { mount, store_root });
            std::process::exit(helper::main(cli.log_level, dev));
        }
        #[cfg(not(feature = "dev-helper"))]
        Cmd::Helper {} => std::process::exit(helper::main(cli.log_level)),
    }
}

/// Production entry. Detaches from any inherited console first — no
/// `println!` after this point (it would silently no-op). A second
/// instance signals the first to show its card and exits 0.
fn run(level: LogLevel) {
    // Intentionally ignored: fails only when there is no console to free.
    let _ = unsafe { FreeConsole() };
    drivecap_log::init(level);
    volumes::suppress_critical_error_dialogs();
    log::info!("drivecap {} starting", env!("CARGO_PKG_VERSION"));
    let _guard = match single_instance::acquire(SINGLE_INSTANCE_MUTEX) {
        Instance::Primary(handle) => handle,
        Instance::Secondary => {
            log::info!("another instance is running; signalling it and exiting");
            single_instance::signal_primary();
            return;
        }
    };
    autostart::on_start();
    match card_wnd::run() {
        Ok(()) => log::info!("drivecap exiting"),
        Err(e) => {
            log::error!("drivecap stopped: {e}");
            std::process::exit(1);
        }
    }
}

/// Print the outcome of an MSI subcommand to stdout (`WixQuietExec`
/// copies it into the install log) and return its exit code.
fn report(what: &str, r: drivecap_cli::error::DrivecapResult<()>) -> i32 {
    match r {
        Ok(()) => 0,
        Err(e) => {
            println!("{what}: FAILED: {e}");
            1
        }
    }
}

/// `dev-helper` builds only (ADR-0004 elevation proof): write the token identity
/// to `%ProgramData%\Drivecap\proof.txt` under the helper's store checks.
/// The real helper is [`helper::main`]: it runs as SYSTEM, logs only to
/// the verified `helper.log` (never `%TEMP%`), and takes no arguments in
/// release builds (clap rejects any extra argv).
#[cfg(feature = "dev-helper")]
fn helper_proof_main(level: LogLevel) {
    let log_file = helper_store::open_helper_log();
    let store_ok = log_file.is_ok();
    drivecap_log::init_helper(level, log_file.ok());
    if !store_ok {
        std::process::exit(helper_store::HELPER_EXIT_STORE_REFUSED);
    }
    match helper_proof::write_proof() {
        Ok(path) => log::info!("helper: wrote {}", path.display()),
        Err(e) => {
            log::error!("helper: proof failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Diagnostic table: watched volumes (`letter  label  free  zone  id`),
/// then connected volumes that are not watched. Network extras are
/// queried inline — a one-shot CLI may block on a dead share.
fn status() {
    // Release builds are Windows-subsystem; borrow the launching
    // terminal's console so `println!` lands there. Ignored: fails when
    // already attached or launched without a console.
    // SAFETY: no pointers; only changes this process's console attachment.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    volumes::suppress_critical_error_dialogs();
    let cfg = Config::load(&paths::config_path()).config;
    let source = Win32Volumes;
    let connected = source.connected();
    let extras: Vec<_> = cfg
        .extra_paths
        .iter()
        .filter_map(|p| source.resolve_path(p))
        .collect();
    let watched = volumes::select(&connected, &extras, &cfg);
    for v in &watched {
        let (free, zone) = match volumes::query_free(&v.root) {
            Some(bytes) => (format_free(bytes), zone_for(bytes, &cfg.rule_for(&v.id))),
            None => ("?".to_string(), Zone::Unreachable),
        };
        print_row(&v.letter, &v.label, &free, &format!("{zone:?}"), &v.id.0);
    }
    for r in connected
        .iter()
        .filter(|r| !watched.iter().any(|w| w.id == r.id))
    {
        let free = volumes::query_free(&r.root).map_or_else(|| "?".to_string(), format_free);
        print_row(&r.letter, &r.label, &free, "(not watched)", &r.id.0);
    }
}

fn print_row(letter: &str, label: &str, free: &str, zone: &str, id: &str) {
    println!("{letter:<3} {label:<20} {free:>9}  {zone:<13} {id}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_subcommand_parses_as_default_run() {
        let cli = Cli::try_parse_from(["drivecap"]).expect("parses");
        assert!(cli.cmd.is_none());
    }

    #[test]
    fn log_level_and_status_subcommand_parse() {
        let cli =
            Cli::try_parse_from(["drivecap", "--log-level", "debug", "status"]).expect("parses");
        assert!(matches!(cli.cmd, Some(Cmd::Status)));
        assert!(matches!(cli.log_level, LogLevel::Debug));
    }

    #[cfg(feature = "dev-helper")]
    #[test]
    fn helper_subcommand_parses_proof_flag() {
        let cli = Cli::try_parse_from(["drivecap", "helper", "--proof"]).expect("parses");
        assert!(matches!(cli.cmd, Some(Cmd::Helper { proof: true, .. })));
        let cli = Cli::try_parse_from(["drivecap", "helper"]).expect("parses");
        assert!(matches!(
            cli.cmd,
            Some(Cmd::Helper {
                proof: false,
                once: None,
                store_root: None
            })
        ));
    }

    #[cfg(feature = "dev-helper")]
    #[test]
    fn helper_once_takes_a_mount_and_store_root_needs_once() {
        let args = [
            "drivecap",
            "helper",
            "--once",
            r"C:\dev",
            "--store-root",
            r"C:\x",
        ];
        let Some(Cmd::Helper {
            once, store_root, ..
        }) = Cli::try_parse_from(args).expect("parses").cmd
        else {
            panic!("not the helper subcommand");
        };
        assert_eq!(once.as_deref(), Some(r"C:\dev"));
        assert_eq!(store_root, Some(std::path::PathBuf::from(r"C:\x")));
        assert!(Cli::try_parse_from(["drivecap", "helper", "--store-root", r"C:\x"]).is_err());
    }

    #[test]
    fn install_task_needs_an_owner_sid_and_takes_nothing_else() {
        let args = ["drivecap", "install-task", "--owner-sid", "S-1-5-21-1"];
        let cli = Cli::try_parse_from(args).expect("parses");
        assert!(
            matches!(cli.cmd, Some(Cmd::InstallTask { owner_sid }) if owner_sid == "S-1-5-21-1")
        );
        assert!(Cli::try_parse_from(["drivecap", "install-task"]).is_err());
        assert!(Cli::try_parse_from(["drivecap", "uninstall-task", "x"]).is_err());
        let cli = Cli::try_parse_from(["drivecap", "remove-autostart"]).expect("parses");
        assert!(matches!(cli.cmd, Some(Cmd::RemoveAutostart)));
    }

    #[test]
    fn helper_rejects_any_extra_argument() {
        // The task action is the literal `helper`; nothing a caller passes
        // to Run may reach the SYSTEM process (ADR-0004).
        for extra in ["C:", "--volume", r"\\?\Volume{x}\", "--once"] {
            assert!(
                Cli::try_parse_from(["drivecap", "helper", extra]).is_err(),
                "accepted {extra}"
            );
        }
    }

    #[cfg(not(feature = "dev-helper"))]
    #[test]
    fn default_build_rejects_the_dev_helper_flags() {
        // Without the `dev-helper` feature (every shipped build, debug or
        // release) the developer switches do not exist.
        for args in [
            &["drivecap", "helper", "--proof"][..],
            &["drivecap", "helper", "--once", r"C:\"],
            &[
                "drivecap",
                "helper",
                "--once",
                r"C:\",
                "--store-root",
                r"C:\x",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "accepted {args:?}");
        }
    }
}
