//! Elevation proof (ADR-0004), run unelevated after
//! `scripts/dev-register-helper-task.ps1 -Arguments "helper --proof"`:
//! starts `\Drivecap\Snapshot` through `Win32TaskLauncher`, waits for the
//! helper to rewrite `%ProgramData%\Drivecap\proof.txt`, and checks it ran
//! as SYSTEM, elevated. The task must point at a DEBUG build of
//! `drivecap.exe`: `--proof` is compiled out of release builds.
//!
//! `cargo run -p drivecap-cli --example run_helper_task`

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use drivecap_cli::helper_task::{HelperLauncher, Win32TaskLauncher};

/// Same location `helper_proof::proof_path` writes (that module is
/// debug-only, and this example also builds in release).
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
    if let Err(e) = Win32TaskLauncher.run_snapshot() {
        eprintln!("FAIL: run_snapshot: {e}");
        std::process::exit(1);
    }
    println!("run_snapshot returned Ok in {:?}", started.elapsed());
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
