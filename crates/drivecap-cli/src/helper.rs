//! `drivecap helper`: the elevated snapshot helper (ADR-0004, ADR-0005).
//!
//! Started as SYSTEM by the `\Drivecap\Snapshot` task, it takes the tray
//! app's request files (oldest first, each deleted once read), validates
//! them against the NTFS volumes it enumerated itself, snapshots each
//! wanted volume once, prunes the store, and exits. It is never resident.
//!
//! [`run`] is the testable core: the store, the per-volume [`MftSource`]
//! factory, the request queue, the free-space query and the clock all come
//! in through seams. The Win32 side ([`main`], in `helper/win32.rs`)
//! verifies the store, takes the single-instance mutex, reads
//! `owner.json` and wires the production seams.
//!
//! Limits on what an unelevated caller can make SYSTEM do: at most one
//! snapshot per volume per run, none within [`MIN_SNAPSHOT_INTERVAL_SECS`]
//! of the volume's last one, at most [`MAX_REQUESTS_PER_RUN`] request
//! files read per run.
//!
//! Cost, measured 2026-11-17 (optimised build, final live check): C:
//! (550 GB, 3.72 M MFT records, 0 torn) in 5.9 s at a 169.9 MB peak
//! working set, tree 520.88 of 520.91 GB used (99.99 %); `C:dev` in
//! 2.5 s at 66.3 MB, 183.02 of 183.03 GB (100.00 %). The ceiling accepted
//! for C: is 250 MB.

use std::time::Instant;

use drivecap_snap::mft::{apply_fixups, parse_record};
use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION, Snapshot};
use drivecap_snap::store::SnapStore;
use drivecap_snap::tree::{BuildOpts, TreeBuilder};
use serde::Deserialize;

use crate::clock::Clock;
use crate::config::VolumeId;
use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::is_sid_string;
use crate::mft_source::MftSource;
use crate::snapshot_requests::validate_request;

mod win32;
#[cfg(feature = "dev-helper")]
pub use win32::DevOnce;
pub use win32::main;

/// A volume's newest snapshot must be at least this old before the
/// helper takes another (any reason).
pub const MIN_SNAPSHOT_INTERVAL_SECS: i64 = 120;
/// Request files read per run; any beyond wait for the next run.
pub const MAX_REQUESTS_PER_RUN: usize = 256;
/// Most record slots reserved up front (64 Mi; a 500 GB system drive has
/// about 4 Mi); a larger MFT still works, growing as it is read.
const MAX_RESERVED_RECORDS: u64 = 1 << 26;
/// Files smaller than this keep no name in memory and are never listed
/// as top files (keeps C: well under the memory budget).
const TOP_FILE_FLOOR_BYTES: u64 = 1 << 20;
/// Largest `owner.json` the helper reads.
pub const MAX_OWNER_JSON_BYTES: usize = 4096;

/// A connected NTFS volume, as the helper enumerated it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsVolume {
    /// Its GUID path, `\\?\Volume{…}\`.
    pub id: VolumeId,
    /// Where it is mounted: `C:\`, or `C:\dev\` for a folder mount.
    pub mount: String,
}

/// Seam over `requests\` (ADR-0002).
pub trait RequestQueue {
    /// Take up to [`MAX_REQUESTS_PER_RUN`] request files, oldest first, as
    /// `(file name, text or why it was refused)`. Each one read is gone
    /// from the queue.
    fn take(&self) -> Vec<(String, Result<String, String>)>;
}

/// The store's owner (`owner.json`): whose profile and recycle bin stay
/// visible in snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    /// Account SID, `S-1-5-21-…`.
    pub sid: Option<String>,
    /// Profile folder, `C:\Users\slain`.
    pub profile: Option<String>,
}

/// Everything [`run`] needs besides the store and the volume reader.
pub struct HelperEnv<'a> {
    /// Connected NTFS volumes ([`ntfs_only`]).
    pub volumes: &'a [NtfsVolume],
    /// Pending requests.
    pub requests: &'a dyn RequestQueue,
    /// `(total, free)` bytes of a volume.
    pub space: &'a dyn Fn(&NtfsVolume) -> Option<(u64, u64)>,
    /// Wall clock.
    pub clock: &'a dyn Clock,
    /// The store's owner.
    pub owner: &'a Owner,
    /// Normally [`MIN_SNAPSHOT_INTERVAL_SECS`].
    pub min_interval_secs: i64,
}

/// One volume snapshotted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeReport {
    /// The volume.
    pub id: VolumeId,
    /// Its mount path.
    pub mount: String,
    /// Why it was taken.
    pub reason: Reason,
    /// Read, parse and aggregation time.
    pub millis: u128,
    /// Record slots read.
    pub records: u64,
    /// Records that failed their fixups (torn by a concurrent write).
    pub torn: u64,
    /// Records that failed to parse.
    pub unparsed: u64,
    /// Allocated bytes the tree accounts for.
    pub total_allocated: u64,
    /// Used bytes on the volume (total − free).
    pub used: u64,
}

/// What one [`run`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelperOutcome {
    /// Request files that validated.
    pub requests_accepted: usize,
    /// Request files refused (unreadable or invalid).
    pub requests_rejected: usize,
    /// Snapshots stored.
    pub taken: Vec<VolumeReport>,
    /// Volumes whose snapshot failed, with why.
    pub failed: Vec<(VolumeId, String)>,
    /// Volumes skipped because their last snapshot is too recent.
    pub rate_limited: Vec<VolumeId>,
    /// Snapshots retention deleted.
    pub pruned: usize,
}

/// Drain the requests, snapshot each wanted volume once, prune, report.
/// `src_for` opens a volume's MFT by GUID path. One volume failing (or
/// panicking) never stops the others.
pub fn run(
    store: &dyn SnapStore,
    src_for: &dyn Fn(&str) -> DrivecapResult<Box<dyn MftSource>>,
    env: &HelperEnv<'_>,
) -> HelperOutcome {
    let mut out = HelperOutcome::default();
    let wanted = wanted_volumes(env, &mut out);
    let now = (env.clock.now_unix_ms() / 1000) as i64;
    for (vol, reason) in wanted {
        if recently_snapshotted(store, &vol.id, now, env.min_interval_secs) {
            log::info!(
                "helper: {} was snapshotted under {} s ago; skipped",
                vol.mount,
                env.min_interval_secs
            );
            out.rate_limited.push(vol.id.clone());
            continue;
        }
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            take_snapshot(store, src_for, env, vol, reason, now)
        }));
        match attempt {
            Ok(Ok(report)) => {
                log::info!(
                    "helper: snapshot {} ({}) {}: {} records ({} torn, {} unparsed), {} of {} used bytes, {} ms",
                    report.mount,
                    report.id.0,
                    reason.as_str(),
                    report.records,
                    report.torn,
                    report.unparsed,
                    report.total_allocated,
                    report.used,
                    report.millis
                );
                out.taken.push(report);
            }
            Ok(Err(e)) => {
                log::error!("helper: snapshot of {} failed: {e}", vol.mount);
                out.failed.push((vol.id.clone(), e.to_string()));
            }
            Err(_) => {
                log::error!("helper: snapshot of {} panicked", vol.mount);
                out.failed.push((vol.id.clone(), "panicked".into()));
            }
        }
    }
    let pruned = store.prune(now);
    for w in &pruned.clock {
        log::warn!("helper: retention held back, the clock looks wrong: {w:?}");
    }
    out.pruned = pruned.deleted;
    out
}

/// Validated, deduplicated `(volume, reason)` pairs from the queue, in
/// first-requested order; a volume asked for twice keeps the stronger
/// reason ([`reason_rank`]).
fn wanted_volumes<'v>(
    env: &HelperEnv<'v>,
    out: &mut HelperOutcome,
) -> Vec<(&'v NtfsVolume, Reason)> {
    let known: Vec<VolumeId> = env.volumes.iter().map(|v| v.id.clone()).collect();
    let mut wanted: Vec<(&NtfsVolume, Reason)> = Vec::new();
    for (name, body) in env.requests.take() {
        let req = body.and_then(|raw| validate_request(&raw, &known).map_err(|e| e.to_string()));
        let req = match req {
            Ok(r) => r,
            Err(why) => {
                log::warn!("helper: request {name:?} refused: {why}");
                out.requests_rejected += 1;
                continue;
            }
        };
        out.requests_accepted += 1;
        for id in req.volumes {
            let Some(vol) = env.volumes.iter().find(|v| v.id == id) else {
                continue;
            };
            match wanted.iter_mut().find(|(v, _)| v.id == id) {
                Some((_, r)) if reason_rank(req.reason) > reason_rank(*r) => *r = req.reason,
                Some(_) => {}
                None => wanted.push((vol, req.reason)),
            }
        }
    }
    wanted
}

/// Which reason a deduplicated volume keeps: a warning snapshot is what
/// "open from a warning" shows; a daily feeds the day-over-day series;
/// a plain request only needs a fresh snapshot.
fn reason_rank(r: Reason) -> u8 {
    match r {
        Reason::Warning => 2,
        Reason::Daily => 1,
        Reason::Request => 0,
    }
}

/// The volume's newest snapshot is under `min_secs` old (one dated in the
/// future counts as recent: a clock problem must not unlock a burst).
fn recently_snapshotted(store: &dyn SnapStore, id: &VolumeId, now: i64, min_secs: i64) -> bool {
    store
        .list(&id.0)
        .last()
        .is_some_and(|m| now.saturating_sub(m.taken_unix) < min_secs)
}

fn take_snapshot(
    store: &dyn SnapStore,
    src_for: &dyn Fn(&str) -> DrivecapResult<Box<dyn MftSource>>,
    env: &HelperEnv<'_>,
    vol: &NtfsVolume,
    reason: Reason,
    now: i64,
) -> DrivecapResult<VolumeReport> {
    let started = Instant::now();
    let mut src = src_for(&vol.id.0)?;
    let opts = BuildOpts {
        owner_profile: env.owner.profile.clone(),
        owner_sid: env.owner.sid.clone(),
        ..BuildOpts::default()
    };
    let (tree, stats) = read_tree(src.as_mut(), &vol.mount, &opts)?;
    let (total, free) = (env.space)(vol)
        .ok_or_else(|| DrivecapError::Config(format!("free space of {} unavailable", vol.mount)))?;
    let report = VolumeReport {
        id: vol.id.clone(),
        mount: vol.mount.clone(),
        reason,
        millis: started.elapsed().as_millis(),
        records: stats.records,
        torn: stats.torn,
        unparsed: stats.unparsed,
        total_allocated: tree.total_allocated,
        used: total.saturating_sub(free),
    };
    let snap = Snapshot {
        version: SNAPSHOT_VERSION,
        volume_id: vol.id.0.clone(),
        mount: vol.mount.clone(),
        taken_unix: now,
        reason,
        volume_total: total,
        volume_free: free,
        tree,
    };
    store
        .save(&snap)
        .map_err(|e| DrivecapError::Config(format!("saving the snapshot: {e}")))?;
    Ok(report)
}

/// Record counts from one MFT read.
#[derive(Debug, Default, Clone, Copy)]
struct ReadStats {
    records: u64,
    torn: u64,
    unparsed: u64,
}

/// Stream `src` through fixups and the parser into a [`TreeBuilder`]
/// rooted at `mount`. Torn and unparsable records are counted, not fatal.
fn read_tree(
    src: &mut dyn MftSource,
    mount: &str,
    opts: &BuildOpts,
) -> DrivecapResult<(drivecap_snap::tree::VolumeTree, ReadStats)> {
    let (geo, bytes_per_sector) = src.geometry()?;
    let mut builder = TreeBuilder::new(mount);
    builder.set_file_name_floor(TOP_FILE_FLOOR_BYTES);
    if let Some(n) = src.record_count() {
        builder.reserve(n.min(MAX_RESERVED_RECORDS) as usize);
    }
    let mut stats = ReadStats::default();
    src.read_records(&mut |index, rec| {
        stats.records += 1;
        if apply_fixups(rec, bytes_per_sector).is_err() {
            stats.torn += 1;
            return;
        }
        match parse_record(rec, index, &geo) {
            Ok(Some(r)) => builder.add(r),
            Ok(None) => {}
            Err(_) => stats.unparsed += 1,
        }
    })?;
    Ok((builder.finish(opts), stats))
}

/// `(id, mount, file system name)` of each connected local volume → the
/// NTFS ones (any other file system is never snapshotted).
pub fn ntfs_only(candidates: Vec<(VolumeId, String, Option<String>)>) -> Vec<NtfsVolume> {
    candidates
        .into_iter()
        .filter(|(_, _, fs)| fs.as_deref() == Some("NTFS"))
        .map(|(id, mount, _)| NtfsVolume { id, mount })
        .collect()
}

/// `owner.json`, as the installer writes it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerFile {
    /// The owner's account SID.
    pub sid: String,
    /// The owner's profile folder when the file was written.
    #[serde(default)]
    pub profile: Option<String>,
}

/// Parse `owner.json`; the SID must be [`is_sid_string`].
pub fn parse_owner_json(raw: &[u8]) -> Result<OwnerFile, String> {
    let f: OwnerFile = serde_json::from_slice(raw).map_err(|e| format!("owner.json: {e}"))?;
    if !is_sid_string(&f.sid) {
        return Err("owner.json: sid is not a SID".into());
    }
    Ok(f)
}

/// The owner, with the profile taken from `owner.json` while that folder
/// exists, else from the SID's `ProfileList` entry (`profile_list`), as
/// after an account rename; `None` when neither is a folder.
pub fn resolve_owner(
    file: OwnerFile,
    profile_list: &dyn Fn(&str) -> Option<String>,
    is_dir: &dyn Fn(&str) -> bool,
) -> Owner {
    let profile = match file.profile {
        Some(p) if is_dir(&p) => Some(p),
        stale => {
            let listed = profile_list(&file.sid).filter(|p| is_dir(p));
            if listed.is_none() {
                log::warn!("helper: owner profile {stale:?} is gone and ProfileList has none");
            }
            listed
        }
    };
    Owner {
        sid: Some(file.sid),
        profile,
    }
}

#[cfg(test)]
mod tests;
