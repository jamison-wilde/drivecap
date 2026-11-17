//! Snapshot request files: the only input the unelevated tray app gives
//! the SYSTEM helper (ADR-0005).
//!
//! The tray app writes `%ProgramData%\Drivecap\requests\<unix-ms>.json`:
//!
//! ```json
//! {"volumes": ["\\\\?\\Volume{…}\\"], "reason": "warning"}
//! ```
//!
//! `reason` is `warning`, `daily` or `request`. The file's owner is the
//! user, so everything in it is hostile until [`validate_request`] says
//! otherwise: at most [`MAX_REQUEST_BYTES`] bytes, no unknown fields, at
//! most [`MAX_REQUEST_VOLUMES`] volumes, each one an NTFS volume the helper
//! enumerated itself. File names are only an ordering hint
//! ([`request_order_key`]).

use drivecap_snap::snapshot::Reason;
use serde::{Deserialize, Serialize};

use crate::config::VolumeId;

/// Largest request file the helper reads.
pub const MAX_REQUEST_BYTES: usize = 4096;
/// Most volumes one request may name.
pub const MAX_REQUEST_VOLUMES: usize = 32;
/// Longest piece of a rejected value quoted in an error (and so the log).
const QUOTE_MAX: usize = 64;

/// A validated request: known NTFS volumes (canonical ids, no duplicates)
/// and why they are wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRequest {
    /// Volumes to snapshot, as the helper's own enumeration spells them.
    pub volumes: Vec<VolumeId>,
    /// What triggered the request.
    pub reason: Reason,
}

/// Why a request file was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    /// Larger than [`MAX_REQUEST_BYTES`].
    #[error("request is {0} bytes (limit {MAX_REQUEST_BYTES})")]
    TooLarge(usize),
    /// Not the request JSON shape (bad JSON, unknown or missing fields,
    /// unknown reason).
    #[error("malformed request: {0}")]
    Malformed(String),
    /// Names no volume.
    #[error("request names no volume")]
    Empty,
    /// Names more than [`MAX_REQUEST_VOLUMES`] volumes.
    #[error("request names {0} volumes (limit {MAX_REQUEST_VOLUMES})")]
    TooManyVolumes(usize),
    /// Names a volume the helper does not snapshot: not supported (unknown
    /// GUID, another file system, a removable or USB disk, or not a volume
    /// GUID path at all). Carries the value, escaped and shortened for the
    /// log.
    #[error("volume not supported (fixed NTFS disks only): {0}")]
    UnknownVolume(String),
}

/// The file's JSON shape.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawRequest {
    volumes: Vec<String>,
    reason: Reason,
}

/// Parse and check a request file's text against the volumes the helper
/// snapshots (`known_ntfs`: fixed NTFS disks it enumerated itself). GUIDs
/// match case-insensitively; the result carries the `known_ntfs`
/// spelling, each volume once.
pub fn validate_request(
    raw: &str,
    known_ntfs: &[VolumeId],
) -> Result<SnapshotRequest, RequestError> {
    if raw.len() > MAX_REQUEST_BYTES {
        return Err(RequestError::TooLarge(raw.len()));
    }
    let parsed: RawRequest =
        serde_json::from_str(raw).map_err(|e| RequestError::Malformed(quote(&e.to_string())))?;
    if parsed.volumes.is_empty() {
        return Err(RequestError::Empty);
    }
    if parsed.volumes.len() > MAX_REQUEST_VOLUMES {
        return Err(RequestError::TooManyVolumes(parsed.volumes.len()));
    }
    let mut volumes: Vec<VolumeId> = Vec::new();
    for v in &parsed.volumes {
        let known = known_ntfs
            .iter()
            .find(|k| k.0.eq_ignore_ascii_case(v))
            .ok_or_else(|| RequestError::UnknownVolume(quote(v)))?;
        if !volumes.contains(known) {
            volumes.push(known.clone());
        }
    }
    Ok(SnapshotRequest {
        volumes,
        reason: parsed.reason,
    })
}

/// The JSON the tray app writes for `volumes` and `reason`.
pub fn request_json(volumes: &[VolumeId], reason: Reason) -> String {
    let raw = RawRequest {
        volumes: volumes.iter().map(|v| v.0.clone()).collect(),
        reason,
    };
    // A struct of strings and a unit enum always serializes.
    serde_json::to_string(&raw).unwrap_or_default()
}

/// `<unix-ms>.json`: a request file's name.
pub fn request_file_name(unix_ms: u64) -> String {
    format!("{unix_ms}.json")
}

/// Which reason wins when requests for one volume are merged: a warning
/// snapshot is what "open from a warning" shows; a daily feeds the
/// day-over-day series; a plain request only needs a fresh snapshot.
pub fn reason_rank(r: Reason) -> u8 {
    match r {
        Reason::Warning => 2,
        Reason::Daily => 1,
        Reason::Request => 0,
    }
}

/// Name attempts [`write_request_file`] makes before giving up.
const WRITE_ATTEMPTS: u64 = 16;

/// Writes a request into `dir` (`requests\`) as a new file: create-new
/// only (an existing name, a planted link included, is never opened or
/// followed; the next millisecond's name is tried instead), not shared,
/// never read back. The tray app never reads, lists or deletes anything
/// in `requests\` (its ACL lets the owner only add files, ADR-0005).
/// Returns the file's path. A missing `dir` is `NotFound`: no helper
/// store to ask.
pub fn write_request_file(
    dir: &std::path::Path,
    volumes: &[VolumeId],
    reason: Reason,
    unix_ms: u64,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    let body = request_json(volumes, reason);
    let mut last = std::io::Error::other("no attempt");
    for ms in unix_ms..unix_ms + WRITE_ATTEMPTS {
        let path = dir.join(request_file_name(ms));
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path);
        match opened {
            Ok(mut f) => {
                f.write_all(body.as_bytes())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// The ordering key of a request file name: its milliseconds, for names
/// [`request_file_name`] writes (canonical digits); `None` for anything
/// else, which the helper leaves alone.
pub fn request_order_key(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: u64 = digits.parse().ok()?;
    (request_file_name(ms) == name).then_some(ms)
}

/// `s` escaped (no control characters reach the log) and shortened.
fn quote(s: &str) -> String {
    let escaped: String = s.escape_debug().collect();
    match escaped.char_indices().nth(QUOTE_MAX) {
        Some((i, _)) => format!("{}…", &escaped[..i]),
        None => escaped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: &str = r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\";
    const DEV: &str = r"\\?\Volume{029a6e9c-dc40-4ace-9515-5d9caeb7f755}\";

    fn known() -> Vec<VolumeId> {
        vec![VolumeId(C.into()), VolumeId(DEV.into())]
    }

    fn json(vols: &[&str], reason: &str) -> String {
        serde_json::json!({ "volumes": vols, "reason": reason }).to_string()
    }

    #[test]
    fn valid_request_is_accepted() {
        let r = validate_request(&json(&[C, DEV], "warning"), &known()).unwrap();
        assert_eq!(r.volumes, known());
        assert_eq!(r.reason, Reason::Warning);
    }

    #[test]
    fn every_reason_parses() {
        for (s, r) in [
            ("daily", Reason::Daily),
            ("warning", Reason::Warning),
            ("request", Reason::Request),
        ] {
            assert_eq!(
                validate_request(&json(&[C], s), &known()).unwrap().reason,
                r
            );
        }
    }

    #[test]
    fn guid_case_is_ignored_and_duplicates_collapse() {
        let upper = C.to_ascii_uppercase();
        let r = validate_request(&json(&[&upper, C], "request"), &known()).unwrap();
        assert_eq!(r.volumes, vec![VolumeId(C.into())]);
    }

    #[test]
    fn unknown_guid_is_rejected() {
        let other = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\";
        let e = validate_request(&json(&[C, other], "request"), &known()).unwrap_err();
        assert!(matches!(e, RequestError::UnknownVolume(_)), "{e:?}");
    }

    #[test]
    fn non_ntfs_volume_is_rejected() {
        // An exFAT stick is a real, enumerated volume, but the helper only
        // passes its NTFS volumes as `known_ntfs`.
        let exfat = r"\\?\Volume{e0e0e0e0-0000-0000-0000-000000000001}\";
        let e = validate_request(&json(&[exfat], "warning"), &known()).unwrap_err();
        assert!(matches!(e, RequestError::UnknownVolume(_)), "{e:?}");
    }

    #[test]
    fn paths_that_are_not_volume_ids_are_rejected() {
        for bad in [r"C:\", r"C:\Windows", r"\\.\PhysicalDrive0", r"..\..\x", ""] {
            let e = validate_request(&json(&[bad], "request"), &known()).unwrap_err();
            assert!(matches!(e, RequestError::UnknownVolume(_)), "{bad}: {e:?}");
        }
    }

    #[test]
    fn oversized_request_is_rejected_before_parsing() {
        let big = format!("{}{}", json(&[C], "request"), " ".repeat(MAX_REQUEST_BYTES));
        assert_eq!(
            validate_request(&big, &known()),
            Err(RequestError::TooLarge(big.len()))
        );
    }

    #[test]
    fn too_many_volumes_is_rejected() {
        let vols = vec![C; MAX_REQUEST_VOLUMES + 1];
        let e = validate_request(&json(&vols, "request"), &known()).unwrap_err();
        assert_eq!(e, RequestError::TooManyVolumes(MAX_REQUEST_VOLUMES + 1));
        let vols = vec![C; MAX_REQUEST_VOLUMES];
        assert!(validate_request(&json(&vols, "request"), &known()).is_ok());
    }

    #[test]
    fn malformed_requests_are_rejected() {
        let cases = [
            "",
            "not json",
            "[]",
            r#"{"volumes": []}"#,
            r#"{"reason": "daily"}"#,
            r#"{"volumes": "C:", "reason": "daily"}"#,
            r#"{"volumes": [1], "reason": "daily"}"#,
            &json(&[C], "Daily"),
            &json(&[C], "proof"),
        ];
        for raw in cases {
            let e = validate_request(raw, &known()).unwrap_err();
            assert!(matches!(e, RequestError::Malformed(_)), "{raw}: {e:?}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let raw = format!(
            r#"{{"volumes": [{}], "reason": "daily", "exe": "C:\\x.exe"}}"#,
            serde_json::to_string(C).unwrap()
        );
        let e = validate_request(&raw, &known()).unwrap_err();
        assert!(matches!(e, RequestError::Malformed(_)), "{e:?}");
    }

    #[test]
    fn empty_volume_list_is_rejected() {
        let e = validate_request(&json(&[], "daily"), &known()).unwrap_err();
        assert_eq!(e, RequestError::Empty);
    }

    #[test]
    fn rejected_values_are_escaped_and_shortened_for_the_log() {
        let evil = format!("x\n12:00:00.000 [INFO] forged{}", "y".repeat(200));
        let e = validate_request(&json(&[&evil], "daily"), &known()).unwrap_err();
        let msg = e.to_string();
        assert!(!msg.contains('\n'), "{msg}");
        assert!(msg.chars().count() < 120, "{msg}");
    }

    #[test]
    fn request_json_round_trips_through_validation() {
        let raw = request_json(&known(), Reason::Daily);
        let r = validate_request(&raw, &known()).unwrap();
        assert_eq!(r.volumes, known());
        assert_eq!(r.reason, Reason::Daily);
    }

    #[test]
    fn request_files_are_new_uniquely_named_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_request_file(dir.path(), &known(), Reason::Warning, 1_000).unwrap();
        let b = write_request_file(dir.path(), &known(), Reason::Daily, 1_000).unwrap();
        assert_eq!(a.file_name().unwrap(), "1000.json");
        assert_eq!(b.file_name().unwrap(), "1001.json", "same ms: next name");
        let r = validate_request(&std::fs::read_to_string(&b).unwrap(), &known()).unwrap();
        assert_eq!(r.reason, Reason::Daily);
    }

    #[test]
    fn writing_a_request_never_touches_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("7.json"), "planted").unwrap();
        let p = write_request_file(dir.path(), &known(), Reason::Request, 7).unwrap();
        assert_eq!(p.file_name().unwrap(), "8.json");
        let planted = std::fs::read_to_string(dir.path().join("7.json")).unwrap();
        assert_eq!(planted, "planted");
    }

    #[test]
    fn writing_into_a_missing_requests_folder_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("requests");
        let e = write_request_file(&gone, &known(), Reason::Daily, 1).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert!(!gone.exists(), "the folder is never created");
    }

    #[test]
    fn only_canonical_request_names_have_an_order_key() {
        assert_eq!(
            request_order_key(&request_file_name(1_793_000_000_123)),
            Some(1_793_000_000_123)
        );
        for bad in [
            "",
            ".json",
            "01.json",
            "1.JSON",
            "1.json.tmp",
            "a1.json",
            "1 .json",
            "99999999999999999999999.json",
        ] {
            assert_eq!(request_order_key(bad), None, "{bad}");
        }
    }
}
