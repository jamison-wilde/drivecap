//! Elevation proof (ADR-0004). Starts `\Drivecap\Snapshot` through
//! `Win32TaskLauncher`, waits for the helper to rewrite
//! `%ProgramData%\Drivecap\proof.txt`, and checks it ran as SYSTEM,
//! elevated.
//!
//! Reproducing it today: `--proof` exists only with the `dev-helper`
//! cargo feature (it was in the release build used for the 2026-11-16
//! proof, before it was gated). So: `cargo build -p drivecap-cli
//! --features dev-helper`, copy `target\debug\drivecap.exe` to
//! an admin-only folder (e.g. `C:\Program Files\Drivecap-dev\`, elevated),
//! register it elevated with
//! `scripts/dev-register-helper-task.ps1 -Exe <that exe> -Arguments "helper --proof"`,
//! run `cargo run -p drivecap-cli --example run_helper_task` unelevated,
//! then `-Unregister` (elevated) immediately.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use drivecap_cli::helper_task::{HelperLauncher, Win32TaskLauncher};

/// Same location `helper_proof::proof_path` writes (that module is
/// `dev-helper`-only, and this example builds without it).
fn proof_path() -> PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    PathBuf::from(base).join("Drivecap").join("proof.txt")
}

fn modified(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn main() {
    let path = proof_path();
    let before = modified(&path);
    let started = Instant::now();
    let start = match Win32TaskLauncher.run_snapshot() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("FAIL: run_snapshot: {e}");
            std::process::exit(1);
        }
    };
    println!("run_snapshot returned {start:?} in {:?}", started.elapsed());
    while modified(&path) == before {
        if started.elapsed() > Duration::from_secs(15) {
            eprintln!("FAIL: {} not rewritten within 15 s", path.display());
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // The helper may still be writing; give it a moment.
    std::thread::sleep(Duration::from_millis(200));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("FAIL: read {}: {e}", path.display());
        std::process::exit(1);
    });
    println!(
        "{} ({:?} after start):\n{text}",
        path.display(),
        started.elapsed()
    );
    let ok = text.contains("is_system=true\n") && text.contains("elevated=true\n");
    if ok {
        println!("PASS: helper ran as SYSTEM, elevated");
    } else {
        eprintln!("FAIL: helper did not run as SYSTEM + elevated");
        std::process::exit(1);
    }
}
