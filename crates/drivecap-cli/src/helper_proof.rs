//! Temporary elevation proof for ADR-0004: `drivecap helper --proof`
//! writes the running token's identity to `%ProgramData%\Drivecap\proof.txt`
//! so an unelevated caller can confirm the scheduled task ran as SYSTEM,
//! elevated, with no UAC prompt.

use std::path::PathBuf;

use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::{ensure_store_dir, open_store_append, token_identity};
use crate::paths;

/// Well-known SID of the LocalSystem account.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// `proof.txt` body: one `key=value` per line.
pub fn proof_text(user_sid: &str, elevated: bool) -> String {
    format!(
        "user_sid={user_sid}\nis_system={}\nelevated={elevated}\n",
        user_sid == SYSTEM_SID
    )
}

/// `%ProgramData%\Drivecap\proof.txt`.
pub fn proof_path() -> PathBuf {
    paths::program_data_dir().join("proof.txt")
}

/// Write the current process token's identity to [`proof_path`], under
/// the same trust boundary as the helper log: verified store directory,
/// no-follow open, truncated (limit 0 bytes) before writing.
pub fn write_proof() -> DrivecapResult<PathBuf> {
    use std::io::Write as _;
    let (sid, elevated) = token_identity()?;
    let path = proof_path();
    ensure_store_dir(&paths::program_data_dir())?;
    let mut f = open_store_append(&path, 0)?;
    f.write_all(proof_text(&sid, elevated).as_bytes())
        .map_err(|e| DrivecapError::io(&path, e))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_for_system_says_system_and_elevated() {
        let t = proof_text(SYSTEM_SID, true);
        assert_eq!(t, "user_sid=S-1-5-18\nis_system=true\nelevated=true\n");
    }

    #[test]
    fn proof_for_a_user_is_not_system() {
        let t = proof_text("S-1-5-21-1-2-3-1001", false);
        assert!(t.contains("is_system=false\n"), "got: {t}");
        assert!(t.contains("elevated=false\n"), "got: {t}");
    }

    #[test]
    fn proof_path_is_under_programdata_drivecap() {
        let p = proof_path();
        assert!(p.ends_with(r"Drivecap\proof.txt"), "got: {}", p.display());
    }
}
