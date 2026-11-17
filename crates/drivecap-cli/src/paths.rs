//! Filesystem layout for drivecap's persisted state.
//!
//! All state lives under `~/.drivecap/`:
//! - `config.json` — volume rules and runtime options.
//! - `position.json` — saved card position (per monitor).
//!
//! Drivecap has no legacy layout, so there is no migration step. Don't
//! add state files outside `~/.drivecap/` — keep the layout one folder.
//! The log is the one exception: it lives at `%TEMP%\drivecap.log`
//! (see [`crate::log`]). The elevated helper's store,
//! `%ProgramData%\Drivecap\` ([`program_data_dir`]), is machine state
//! owned by SYSTEM (ADR-0004, ADR-0005), not user state.

use std::path::PathBuf;

/// `~/.drivecap/` — the directory that holds all of drivecap's persisted state.
pub fn drivecap_dir() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| String::from("C:\\Users\\Default"));
    let mut p = PathBuf::from(home);
    p.push(".drivecap");
    p
}

/// `~/.drivecap/config.json` — volume rules + runtime options.
pub fn config_path() -> PathBuf {
    let mut p = drivecap_dir();
    p.push("config.json");
    p
}

/// `%ProgramData%` (falls back to `C:\ProgramData`).
pub fn program_data_root() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

/// `%ProgramData%\Drivecap\` — the elevated helper's protected store
/// (ADR-0005). Only the helper and the installer create it.
pub fn program_data_dir() -> PathBuf {
    program_data_root().join("Drivecap")
}

/// `%ProgramData%\Drivecap\helper.log` — the helper's log.
pub fn helper_log() -> PathBuf {
    crate::log::log_path_for(
        crate::log::LogMode::Helper,
        &std::env::temp_dir(),
        &program_data_root(),
    )
}

/// `%ProgramData%\Drivecap\helper.lock` — the helper's run lock
/// (ADR-0005): held, unshared, while a helper runs.
pub fn helper_lock() -> PathBuf {
    program_data_dir().join(crate::helper_store::RUN_LOCK_FILE)
}

/// `%ProgramData%\Drivecap\snapshots\` — snapshot files, one folder per
/// volume.
pub fn snapshot_root() -> PathBuf {
    program_data_dir().join("snapshots")
}

/// `%ProgramData%\Drivecap\requests\` — the tray app's snapshot
/// requests ([`crate::snapshot_requests`]).
pub fn requests_dir() -> PathBuf {
    program_data_dir().join("requests")
}

/// `%ProgramData%\Drivecap\owner.json` — the owner's SID and profile.
pub fn owner_json() -> PathBuf {
    program_data_dir().join("owner.json")
}

/// `~/.drivecap/position.json` — saved card position.
pub fn position_path() -> PathBuf {
    let mut p = drivecap_dir();
    p.push("position.json");
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivecap_dir_ends_with_dot_drivecap() {
        let p = drivecap_dir();
        assert!(p.ends_with(".drivecap"), "expected .drivecap suffix: {p:?}");
    }

    #[test]
    fn config_path_under_drivecap_dir() {
        let p = config_path();
        assert_eq!(p.file_name().unwrap().to_str(), Some("config.json"));
        assert!(p.parent().unwrap().ends_with(".drivecap"));
    }

    #[test]
    fn helper_log_lives_in_the_program_data_store() {
        let p = helper_log();
        assert_eq!(p.parent().unwrap(), program_data_dir().as_path());
        assert_eq!(p.file_name().unwrap().to_str(), Some("helper.log"));
    }

    #[test]
    fn helper_store_entries_live_in_the_program_data_store() {
        for p in [snapshot_root(), requests_dir(), owner_json()] {
            assert_eq!(p.parent().unwrap(), program_data_dir().as_path());
        }
        assert!(requests_dir().ends_with("requests"));
    }

    #[test]
    fn position_path_under_drivecap_dir() {
        let p = position_path();
        assert_eq!(p.file_name().unwrap().to_str(), Some("position.json"));
        assert!(p.parent().unwrap().ends_with(".drivecap"));
    }
}
