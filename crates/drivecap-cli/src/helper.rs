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
//! verifies the store, takes the run lock (`helper.lock`), reads
//! `owner.json` and wires the production seams.
//!
//! Limits on what an unelevated caller can make SYSTEM do: at most one
//! snapshot per volume per run (whatever the clock says, across every
//! re-scan pass), none within [`MIN_SNAPSHOT_INTERVAL_SECS`] of the
//! volume's last one, at most [`MAX_REQUESTS_PER_RUN`] request files read
//! per run (all passes together), at most [`MAX_REQUEST_PASSES`] passes.
//!
//! Cost, measured 2026-11-17 (optimised build, final live check): C:
//! (550 GB, 3.72 M MFT records, 0 torn) in 5.9 s at a 169.9 MB peak
//! working set, tree 520.88 of 520.91 GB used (99.99 %); `C:dev` in
//! 2.5 s at 66.3 MB, 183.02 of 183.03 GB (100.00 %). The ceiling accepted
//! for C: is 250 MB.

use std::collections::HashSet;
use std::time::Instant;

use drivecap_snap::mft::{apply_fixups, parse_record};
use drivecap_snap::snapshot::{Reason, SNAPSHOT_VERSION, Snapshot};
use drivecap_snap::store::{BUILD_FLOOR_UNIX, SnapStore};
use drivecap_snap::tree::{BuildOpts, TreeBuilder};
use serde::Deserialize;

use crate::clock::Clock;
use crate::config::VolumeId;
use crate::error::{DrivecapError, DrivecapResult};
use crate::helper_store::is_sid_string;
use crate::mft_source::MftSource;
use crate::snapshot_requests::{reason_rank, validate_request};
use crate::volumes::DRIVE_FIXED;
use drivecap_snap::privacy::is_other_user_profile;

mod win32;
#[cfg(feature = "dev-helper")]
pub use win32::DevOnce;
pub use win32::{main, ntfs_volumes, profile_list_path};

/// A volume's newest snapshot must be at least this old before the
/// helper takes another (any reason).
pub const MIN_SNAPSHOT_INTERVAL_SECS: i64 = 120;
/// Request files read per run; any beyond wait for the next run.
pub const MAX_REQUESTS_PER_RUN: usize = 256;
/// Times one run re-scans `requests\` for files written while it ran.
pub const MAX_REQUEST_PASSES: usize = 4;
/// Per-volume budget (review I-2): an MFT with more record slots than
/// this (16 Mi, about 4× a 550 GB system drive's 3.7 Mi) is "not
/// supported" and fails only that volume, so a hostile or huge volume
/// cannot exhaust the SYSTEM helper's memory.
pub const MAX_VOLUME_RECORDS: u64 = 16 << 20;
/// Name bytes the tree may hold for one volume (folders and large files).
const NAME_BUDGET_BYTES: usize = 256 << 20;
/// Extension-record bytes the tree may hold for one volume.
const EXT_BUDGET_BYTES: usize = 64 << 20;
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
    /// Take up to `max` request files, oldest first, as `(file name, text
    /// or why it was refused)`. Each one read is gone from the queue.
    fn take(&self, max: usize) -> Vec<(String, Result<String, String>)>;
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
    /// When each volume was last attempted (failed attempts included).
    pub attempts: &'a dyn AttemptLog,
}

/// Seam over the per-volume "last attempt" record (ADR-0002), so a volume
/// whose snapshot fails is rate-limited like one that succeeds.
pub trait AttemptLog {
    /// When the volume was last attempted, Unix seconds.
    fn last(&self, volume_id: &str) -> Option<i64>;
    /// Record an attempt at `at_unix`.
    fn record(&self, volume_id: &str, at_unix: i64);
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
///
/// Requests written while a pass runs (the tray app cannot start a second
/// instance meanwhile) are taken by a re-scan of the queue: up to
/// [`MAX_REQUEST_PASSES`] passes, stopping at the first empty one or once
/// [`MAX_REQUESTS_PER_RUN`] files were read. A volume already tried this
/// run is skipped in later passes, even when a bad clock turns the
/// interval limit off.
pub fn run(
    store: &dyn SnapStore,
    src_for: &dyn Fn(&str) -> DrivecapResult<Box<dyn MftSource>>,
    env: &HelperEnv<'_>,
) -> HelperOutcome {
    let mut out = HelperOutcome::default();
    let mut tried: HashSet<VolumeId> = HashSet::new();
    for _ in 0..MAX_REQUEST_PASSES {
        let seen = out.requests_accepted + out.requests_rejected;
        let budget = MAX_REQUESTS_PER_RUN.saturating_sub(seen);
        if budget == 0 {
            break;
        }
        let wanted = wanted_volumes(env, &mut out, budget);
        if out.requests_accepted + out.requests_rejected == seen {
            break;
        }
        snapshot_pass(store, src_for, env, wanted, &mut tried, &mut out);
    }
    let now = (env.clock.now_unix_ms() / 1000) as i64;
    let pruned = store.prune(now);
    for w in &pruned.clock {
        log::warn!("helper: retention held back, the clock looks wrong: {w:?}");
    }
    out.pruned = pruned.deleted;
    out
}

/// One pass of [`run`]: snapshot each of `wanted` unless already
/// `tried` this run or rate-limited.
fn snapshot_pass(
    store: &dyn SnapStore,
    src_for: &dyn Fn(&str) -> DrivecapResult<Box<dyn MftSource>>,
    env: &HelperEnv<'_>,
    wanted: Vec<(&NtfsVolume, Reason)>,
    tried: &mut HashSet<VolumeId>,
    out: &mut HelperOutcome,
) {
    let now = (env.clock.now_unix_ms() / 1000) as i64;
    for (vol, reason) in wanted {
        if !tried.insert(vol.id.clone()) {
            log::info!("helper: {} was already tried this run; skipped", vol.id.0);
            out.rate_limited.push(vol.id.clone());
            continue;
        }
        if recently_tried(store, env.attempts, &vol.id, now, env.min_interval_secs) {
            log::info!(
                "helper: {} was tried under {} s ago; skipped",
                vol.id.0,
                env.min_interval_secs
            );
            out.rate_limited.push(vol.id.clone());
            continue;
        }
        // Recorded first, so a run that dies mid-volume still counts.
        env.attempts.record(&vol.id.0, now);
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
                // The GUID, never the mount: a folder mount can name another
                // user's profile (ADR-0005: logs never name other users' paths).
                log::error!("helper: snapshot of {} failed: {e}", vol.id.0);
                out.failed.push((vol.id.clone(), e.to_string()));
            }
            Err(_) => {
                log::error!("helper: snapshot of {} panicked", vol.id.0);
                out.failed.push((vol.id.clone(), "panicked".into()));
            }
        }
    }
}

/// Validated, deduplicated `(volume, reason)` pairs from the queue, in
/// first-requested order; a volume asked for twice keeps the stronger
/// reason ([`reason_rank`]).
fn wanted_volumes<'v>(
    env: &HelperEnv<'v>,
    out: &mut HelperOutcome,
    max: usize,
) -> Vec<(&'v NtfsVolume, Reason)> {
    let known: Vec<VolumeId> = env.volumes.iter().map(|v| v.id.clone()).collect();
    let mut wanted: Vec<(&NtfsVolume, Reason)> = Vec::new();
    for (name, body) in env.requests.take(max) {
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

/// The volume's newest snapshot or last attempt is under `min_secs` old.
///
/// A time slightly ahead of `now` (up to `min_secs`) counts as recent, so
/// clock jitter cannot unlock a burst; one further ahead is a clock that
/// jumped and came back, and is ignored (this run's attempt then replaces
/// it), or the volume would be skipped until the clock caught up (review
/// N-1). Before [`BUILD_FLOOR_UNIX`] `now` itself is wrong, so no interval
/// is judged at all, as retention does.
fn recently_tried(
    store: &dyn SnapStore,
    attempts: &dyn AttemptLog,
    id: &VolumeId,
    now: i64,
    min_secs: i64,
) -> bool {
    if now < BUILD_FLOOR_UNIX {
        return false;
    }
    let snapped = store.list(&id.0).last().map(|m| m.taken_unix);
    [snapped, attempts.last(&id.0)]
        .into_iter()
        .flatten()
        .filter(|&t| t <= now.saturating_add(min_secs))
        .any(|t| now.saturating_sub(t) < min_secs)
}

/// `mount`, unless it lies inside another account's profile
/// (`C:\Users\bob\…` or a `Windows.old` profile): then the volume
/// GUID path, so the snapshot never names another user (review M-6).
pub fn safe_mount_label(mount: &str, volume_id: &str, owner_profile: Option<&str>) -> String {
    let trimmed = mount.trim_end_matches('\\');
    let mut prefix = String::new();
    for part in trimmed.split('\\') {
        if !prefix.is_empty() {
            prefix.push('\\');
        }
        prefix.push_str(part);
        if is_other_user_profile(&prefix, owner_profile) {
            return volume_id.to_string();
        }
    }
    mount.to_string()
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
    let mount = safe_mount_label(&vol.mount, &vol.id.0, env.owner.profile.as_deref());
    let mut src = src_for(&vol.id.0)?;
    let opts = BuildOpts {
        owner_profile: env.owner.profile.clone(),
        owner_sid: env.owner.sid.clone(),
        ..BuildOpts::default()
    };
    let (tree, stats) = read_tree(src.as_mut(), &mount, &opts)?;
    let (total, free) = (env.space)(vol)
        .ok_or_else(|| DrivecapError::Config(format!("free space of {} unavailable", vol.id.0)))?;
    let report = VolumeReport {
        id: vol.id.clone(),
        mount: mount.clone(),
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
        mount,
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
    let unsupported = |why: String| DrivecapError::Config(format!("volume not supported: {why}"));
    let slots = src.record_count().unwrap_or(MAX_VOLUME_RECORDS);
    if slots > MAX_VOLUME_RECORDS {
        return Err(unsupported(format!(
            "{slots} MFT records (limit {MAX_VOLUME_RECORDS})"
        )));
    }
    let mut builder = TreeBuilder::new(mount);
    builder.set_file_name_floor(TOP_FILE_FLOOR_BYTES);
    builder.set_budget(NAME_BUDGET_BYTES, EXT_BUDGET_BYTES);
    if src.record_count().is_some() {
        builder
            .try_reserve(slots as usize)
            .map_err(|e| unsupported(format!("cannot reserve {slots} records: {e}")))?;
    }
    let mut stats = ReadStats::default();
    let mut past_end = false;
    src.read_records(&mut |index, rec| {
        if index >= slots {
            past_end = true;
            return;
        }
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
    if past_end {
        return Err(unsupported(format!("records beyond the {slots} announced")));
    }
    if builder.over_budget() {
        return Err(unsupported("over the per-volume memory budget".into()));
    }
    Ok((builder.finish(opts), stats))
}

/// A connected local volume, as enumerated, before [`ntfs_only`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Its GUID path.
    pub id: VolumeId,
    /// Its mount path.
    pub mount: String,
    /// `GetVolumeInformationW` file system name.
    pub fs: Option<String>,
    /// `GetDriveTypeW` result.
    pub drive_type: u32,
    /// On a USB bus.
    pub usb: bool,
}

/// The snapshottable volumes: NTFS on a fixed, non-USB disk. A removable
/// or USB volume's MFT is whatever its owner wrote, so SYSTEM never parses
/// it (review I-2); requests naming one are refused like any unknown
/// volume, and the window shows it as "not supported".
pub fn ntfs_only(candidates: Vec<Candidate>) -> Vec<NtfsVolume> {
    candidates
        .into_iter()
        .filter(|c| c.fs.as_deref() == Some("NTFS") && c.drive_type == DRIVE_FIXED && !c.usb)
        .map(|c| NtfsVolume {
            id: c.id,
            mount: c.mount,
        })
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
