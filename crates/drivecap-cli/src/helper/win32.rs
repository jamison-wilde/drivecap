//! Win32 side of `drivecap helper`: store checks, the run lock
//! (`helper.lock`), `owner.json`, volume enumeration and the production seams.

use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::HSTRING;

use super::{
    AttemptLog, Candidate, HelperEnv, HelperOutcome, MAX_OWNER_JSON_BYTES,
    MIN_SNAPSHOT_INTERVAL_SECS, NtfsVolume, Owner, RequestQueue, ntfs_only, parse_owner_json,
    resolve_owner, run,
};
use crate::clock::SystemClock;
use crate::error::DrivecapResult;
use crate::helper_store::{
    self, HELPER_EXIT_STORE_LOCK_UNAVAILABLE, HELPER_EXIT_STORE_REFUSED, HelperFsStore, RunLock,
    ensure_store_subdir, is_sid_string, read_store_file, requests_dir_sddl, reset_dir_dacl,
    snapshots_dir_sddl, take_request, verify_requests_dir, verify_store_dir,
};
use crate::log::{self as drivecap_log, LogLevel};
use crate::mft_source::{MftSource, Win32MftSource, volume_device_path};
use crate::paths;
use crate::snapshot_requests::request_order_key;
use crate::volumes::{self, VolumeSource as _, Win32Volumes};

/// `dev-helper` builds only: `helper --once <mount> [--store-root <dir>]`
/// snapshots one volume without a request file (live checks).
#[cfg(feature = "dev-helper")]
#[derive(Debug, Clone)]
pub struct DevOnce {
    /// `C:\` or `C:\dev\` (trailing `\` optional).
    pub mount: String,
    /// A developer folder used instead of `%ProgramData%\Drivecap` (no
    /// ACL checks); `None` uses the verified store.
    pub store_root: Option<PathBuf>,
}

/// `drivecap helper`: returns the process exit code — 0 (another helper
/// running included), [`HELPER_EXIT_STORE_REFUSED`] when the store fails
/// its trust checks (nothing is written then, the log included), or
/// [`HELPER_EXIT_STORE_LOCK_UNAVAILABLE`] when the run lock cannot be taken.
pub fn main(level: LogLevel, #[cfg(feature = "dev-helper")] dev: Option<DevOnce>) -> i32 {
    volumes::suppress_critical_error_dialogs();
    #[cfg(feature = "dev-helper")]
    if let Some(dev) = dev {
        return dev_once(level, dev);
    }
    production(level)
}

fn production(level: LogLevel) -> i32 {
    // Verifies %ProgramData% before creating Drivecap\ (R2-a), then the
    // store itself, then opens helper.log no-follow. The run lock lives in
    // that verified root.
    let Ok(log_file) = helper_store::open_helper_log() else {
        // No safe place to log: the exit code (the task's Last Run
        // Result) is the only signal.
        return HELPER_EXIT_STORE_REFUSED;
    };
    drivecap_log::init_helper(level, Some(log_file));
    log::info!("helper {} starting", env!("CARGO_PKG_VERSION"));
    let _lock = match guard(helper_store::take_run_lock(&paths::helper_lock())) {
        Ok(h) => h,
        Err(code) => return code,
    };
    let owner = match load_owner(&paths::owner_json()) {
        Ok(o) => o,
        Err(e) => return refuse(&e),
    };
    let sid = owner.sid.as_deref();
    let snapshots = paths::snapshot_root();
    if let Err(e) = ensure_snapshots_dir(&snapshots, sid) {
        return refuse(&e);
    }
    let queue: Box<dyn RequestQueue> = match sid {
        Some(sid) => {
            let dir = paths::requests_dir();
            let check = |d: &Path| verify_requests_dir(d, sid);
            if let Err(e) = ensure_store_subdir(&dir, &requests_dir_sddl(sid), &check) {
                return refuse(&e);
            }
            Box::new(Win32RequestQueue { dir })
        }
        None => {
            log::warn!("helper: no owner recorded (owner.json); requests are not read");
            Box::new(NoRequests)
        }
    };
    let store = HelperFsStore::new(snapshots);
    let attempts = AttemptFile {
        dir: paths::program_data_dir(),
    };
    let out = run_with(
        &store,
        queue.as_ref(),
        &owner,
        MIN_SNAPSHOT_INTERVAL_SECS,
        &attempts,
    );
    log_outcome(&out);
    0
}

/// The helper's run guard, failing closed (ADR-0005): `Err(exit code)`
/// unless this process holds `helper.lock`. `IgnoreNew` does not bind
/// `RunEx(TASK_RUN_IGNORE_CONSTRAINTS)`, so the task alone cannot keep two
/// helpers apart. The lock file sits in the admin-only store root and is
/// opened unshared, so only SYSTEM or an administrator can hold it: busy
/// means another helper, and this one exits 0 (that run's re-scan takes
/// the requests). Any other failure exits
/// [`HELPER_EXIT_STORE_LOCK_UNAVAILABLE`], never "run anyway".
fn guard(lock: RunLock) -> Result<std::os::windows::io::OwnedHandle, i32> {
    match lock {
        RunLock::Held(h) => Ok(h),
        RunLock::Busy => {
            log::info!("helper: another helper holds helper.lock; exiting");
            Err(0)
        }
        RunLock::Unavailable(e) => {
            log::error!("helper: cannot take helper.lock ({e}); refusing to run");
            Err(HELPER_EXIT_STORE_LOCK_UNAVAILABLE)
        }
    }
}

/// Create `snapshots\` if absent, reset its DACL (and its children's
/// inherited ACEs) to the expected one for the current owner, then verify
/// it: a previous owner's read ACE, or a missing one, never survives a run
/// (review M-5). Any failure refuses the run.
fn ensure_snapshots_dir(dir: &Path, owner_sid: Option<&str>) -> DrivecapResult<()> {
    let sddl = snapshots_dir_sddl(owner_sid);
    ensure_store_subdir(dir, &sddl, &|d| {
        reset_dir_dacl(d, &sddl)?;
        verify_store_dir(d)
    })
}

fn refuse(e: &crate::error::DrivecapError) -> i32 {
    log::error!("helper: store refused: {e}");
    HELPER_EXIT_STORE_REFUSED
}

/// [`run`] with the production volume list, reader, free-space query and
/// clock.
fn run_with(
    store: &HelperFsStore,
    queue: &dyn RequestQueue,
    owner: &Owner,
    min_interval_secs: i64,
    attempts: &dyn AttemptLog,
) -> HelperOutcome {
    let volumes = ntfs_volumes();
    let clock = SystemClock;
    let env = HelperEnv {
        volumes: &volumes,
        requests: queue,
        space: &volume_space,
        clock: &clock,
        owner,
        min_interval_secs,
        attempts,
    };
    run(store, &open_mft, &env)
}

fn log_outcome(out: &HelperOutcome) {
    log::info!(
        "helper: done: {} requests ({} refused), {} snapshots, {} failed, {} rate-limited, {} pruned",
        out.requests_accepted + out.requests_rejected,
        out.requests_rejected,
        out.taken.len(),
        out.failed.len(),
        out.rate_limited.len(),
        out.pruned
    );
}

fn open_mft(guid: &str) -> DrivecapResult<Box<dyn MftSource>> {
    Ok(Box::new(Win32MftSource::open(&volume_device_path(guid))?))
}

/// The owner from `owner.json` (checked as a store file), its profile
/// resolved through `ProfileList` when stale. Absent or unparsable → no
/// owner (logged); a file that fails its trust check → `Err`.
fn load_owner(path: &Path) -> DrivecapResult<Owner> {
    let Some(raw) = read_store_file(path, MAX_OWNER_JSON_BYTES)? else {
        return Ok(Owner::default());
    };
    match parse_owner_json(&raw) {
        Ok(file) => Ok(resolve_owner(file, &profile_list_path, &|p| {
            Path::new(p).is_dir()
        })),
        Err(why) => {
            log::warn!("helper: {why}");
            Ok(Owner::default())
        }
    }
}

/// `ProfileImagePath` of `sid` under `HKLM\…\ProfileList`, expanded.
pub fn profile_list_path(sid: &str) -> Option<String> {
    if !is_sid_string(sid) {
        return None;
    }
    let key = HSTRING::from(format!(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}"
    ));
    let value = HSTRING::from("ProfileImagePath");
    let mut buf = vec![0u16; 520];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `bytes` bytes; the strings outlive the call.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if rc.is_err() {
        log::debug!("helper: ProfileList has no path for {sid}: {rc:?}");
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]);
    let s = s.trim_end_matches('\0');
    (!s.is_empty()).then(|| s.to_string())
}

/// The volumes the helper snapshots ([`super::ntfs_only`]: NTFS on a
/// fixed, non-USB disk), lettered and folder-mounted (keyed by GUID). The
/// tray app requests only these.
pub fn ntfs_volumes() -> Vec<NtfsVolume> {
    let candidates = Win32Volumes
        .connected()
        .into_iter()
        .map(|r| {
            let mount = if r.letter.is_empty() {
                volumes::mount_paths(&r.id.0)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| r.id.0.clone())
            } else {
                r.root.clone()
            };
            let fs = file_system_name(&r.id.0);
            Candidate {
                id: r.id,
                mount,
                fs,
                drive_type: r.drive_type,
                usb: r.bus == volumes::Bus::Usb,
            }
        })
        .collect();
    ntfs_only(candidates)
}

/// `GetVolumeInformationW`'s file system name (`NTFS`, `exFAT`, …).
fn file_system_name(root: &str) -> Option<String> {
    let mut name = [0u16; 64];
    // SAFETY: the root string outlives the call; `name` is writable.
    unsafe {
        GetVolumeInformationW(
            &HSTRING::from(root),
            None,
            None,
            None,
            None,
            Some(&mut name),
        )
    }
    .ok()?;
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..end]))
}

/// `(total, free)` bytes of the volume (all free bytes, not the caller's quota).
fn volume_space(v: &NtfsVolume) -> Option<(u64, u64)> {
    let (mut total, mut free) = (0u64, 0u64);
    // SAFETY: the root string outlives the call; out-params are locals.
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(v.id.0.as_str()),
            None,
            Some(&mut total),
            Some(&mut free),
        )
    }
    .ok()?;
    Some((total, free))
}

/// `requests\`, verified at startup: canonical names only, oldest first,
/// each taken through [`take_request`].
struct Win32RequestQueue {
    dir: PathBuf,
}

impl RequestQueue for Win32RequestQueue {
    fn take(&self, max: usize) -> Vec<(String, Result<String, String>)> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) => {
                log::warn!("helper: cannot list {}: {e}", self.dir.display());
                return Vec::new();
            }
        };
        let mut names: Vec<(u64, String)> = Vec::new();
        let mut ignored = 0usize;
        for e in entries.flatten() {
            match e
                .file_name()
                .to_str()
                .and_then(|n| Some((request_order_key(n)?, n.to_string())))
            {
                Some(k) => names.push(k),
                None => ignored += 1,
            }
        }
        if ignored > 0 {
            log::warn!("helper: {ignored} entries in requests are not request files; left alone");
        }
        names.sort();
        let now = std::time::SystemTime::now();
        take_in_order(names, max, &mut |n: &str| {
            take_request(&self.dir.join(n), now)
        })
    }
}

/// Request files tried per run, taken or not: a file that cannot be taken
/// (a link left in place, a file held open) is skipped, never waited on,
/// and the newer ones behind it are still read (review M-2).
const MAX_REQUEST_ATTEMPTS: usize = 1024;

/// Try `names` (sorted oldest first) with `take` until
/// `max` are taken or [`MAX_REQUEST_ATTEMPTS`] tried.
fn take_in_order(
    names: Vec<(u64, String)>,
    max: usize,
    take: &mut dyn FnMut(&str) -> Result<String, String>,
) -> Vec<(String, Result<String, String>)> {
    let pending = names.len();
    let mut out = Vec::new();
    let mut taken = 0usize;
    for (_, n) in names.into_iter().take(MAX_REQUEST_ATTEMPTS) {
        if taken == max {
            break;
        }
        let body = take(&n);
        taken += usize::from(body.is_ok());
        out.push((n, body));
    }
    if out.len() < pending {
        log::warn!(
            "helper: {pending} requests pending; tried {} this run",
            out.len()
        );
    }
    out
}

/// `attempts.json` in the verified store root: `{volume id: Unix
/// seconds}`, read and written as an admin-only store file.
struct AttemptFile {
    dir: PathBuf,
}

/// Largest `attempts.json` read; entries are kept to [`MAX_ATTEMPT_ENTRIES`].
const MAX_ATTEMPTS_BYTES: usize = 64 * 1024;
const MAX_ATTEMPT_ENTRIES: usize = 64;
const ATTEMPTS_FILE: &str = "attempts.json";

impl AttemptFile {
    /// Lenient on purpose, unlike `owner.json` (whose failed trust check
    /// refuses the run): an `attempts.json` that is missing, unparsable or
    /// fails its store-file check is treated as empty and replaced by the
    /// next `record` (written by handle into the verified root). Only an
    /// admin can plant a file there, and the worst outcome is one run
    /// without the attempt-based limit; the snapshot-based one still holds
    /// (review N-3).
    fn load(&self) -> std::collections::BTreeMap<String, i64> {
        match read_store_file(&self.dir.join(ATTEMPTS_FILE), MAX_ATTEMPTS_BYTES) {
            Ok(Some(raw)) => serde_json::from_slice(&raw).unwrap_or_default(),
            Ok(None) => Default::default(),
            Err(e) => {
                log::warn!("helper: {ATTEMPTS_FILE} unreadable ({e}); treating as empty");
                Default::default()
            }
        }
    }
}

impl AttemptLog for AttemptFile {
    fn last(&self, volume_id: &str) -> Option<i64> {
        self.load().get(volume_id).copied()
    }

    fn record(&self, volume_id: &str, at_unix: i64) {
        let mut map = self.load();
        map.insert(volume_id.to_string(), at_unix);
        while map.len() > MAX_ATTEMPT_ENTRIES {
            let oldest = map.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => map.remove(&k),
                None => break,
            };
        }
        let bytes = serde_json::to_vec(&map).unwrap_or_default();
        if let Err(e) = helper_store::write_store_file(&self.dir, ATTEMPTS_FILE, &bytes) {
            log::warn!("helper: cannot record the attempt in {ATTEMPTS_FILE}: {e}");
        }
    }
}

/// No attempt record (`--once`, which has no rate limit).
#[cfg(feature = "dev-helper")]
struct NoAttempts;

#[cfg(feature = "dev-helper")]
impl AttemptLog for NoAttempts {
    fn last(&self, _: &str) -> Option<i64> {
        None
    }
    fn record(&self, _: &str, _: i64) {}
}

struct NoRequests;

impl RequestQueue for NoRequests {
    fn take(&self, _max: usize) -> Vec<(String, Result<String, String>)> {
        Vec::new()
    }
}

/// `--once`: one synthetic request, never a file.
#[cfg(feature = "dev-helper")]
struct OnceQueue(String);

#[cfg(feature = "dev-helper")]
impl RequestQueue for OnceQueue {
    fn take(&self, _max: usize) -> Vec<(String, Result<String, String>)> {
        vec![("--once".into(), Ok(self.0.clone()))]
    }
}

/// `helper --once`: snapshot one mount through the normal [`run`] (no
/// rate limit), into the verified store or a developer `--store-root`,
/// and print a timing and coverage summary to the console.
#[cfg(feature = "dev-helper")]
fn dev_once(level: LogLevel, dev: DevOnce) -> i32 {
    use drivecap_snap::snapshot::Reason;

    use crate::snapshot_requests::request_json;

    let started = std::time::Instant::now();
    let prepared = match &dev.store_root {
        None => prepare_verified_store(),
        Some(root) => prepare_dev_store(root),
    };
    let (store, owner, log_file, lock) = match prepared {
        Ok(p) => p,
        Err(e) => {
            println!("store refused: {e}");
            return HELPER_EXIT_STORE_REFUSED;
        }
    };
    drivecap_log::init_helper(level, Some(log_file));
    let _lock = match guard(lock) {
        Ok(h) => h,
        Err(code) => {
            println!("helper.lock not taken (exit {code:#x}); see helper.log");
            return code.max(1);
        }
    };
    let want = normalize_mount(&dev.mount);
    let volumes = ntfs_volumes();
    let Some(vol) = volumes.iter().find(|v| v.mount.eq_ignore_ascii_case(&want)) else {
        let have: Vec<&str> = volumes.iter().map(|v| v.mount.as_str()).collect();
        println!("{want} is not a connected NTFS volume (have: {have:?})");
        return 2;
    };
    println!("owner: sid {:?}, profile {:?}", owner.sid, owner.profile);
    let queue = OnceQueue(request_json(std::slice::from_ref(&vol.id), Reason::Request));
    let out = run_with(&store, &queue, &owner, 0, &NoAttempts);
    log_outcome(&out);
    print_once_report(&out, started.elapsed());
    i32::from(!out.failed.is_empty())
}

#[cfg(feature = "dev-helper")]
type Prepared = (HelperFsStore, Owner, std::fs::File, RunLock);

/// The production store checks, as [`production`] runs them.
#[cfg(feature = "dev-helper")]
fn prepare_verified_store() -> DrivecapResult<Prepared> {
    let log_file = helper_store::open_helper_log()?;
    let lock = helper_store::take_run_lock(&paths::helper_lock());
    let owner = load_owner(&paths::owner_json())?;
    let owner = if owner.sid.is_some() {
        owner
    } else {
        token_owner()?
    };
    let snapshots = paths::snapshot_root();
    ensure_snapshots_dir(&snapshots, owner.sid.as_deref())?;
    Ok((HelperFsStore::new(snapshots), owner, log_file, lock))
}

/// A developer folder: created as needed, no ACL checks (files are still
/// opened no-follow and identity-checked).
#[cfg(feature = "dev-helper")]
fn prepare_dev_store(root: &Path) -> DrivecapResult<Prepared> {
    let snapshots = root.join("snapshots");
    std::fs::create_dir_all(&snapshots)
        .map_err(|e| crate::error::DrivecapError::io(&snapshots, e))?;
    let log_file = helper_store::open_dev_append(&root.join("helper.log"))?;
    let lock = helper_store::take_dev_lock(&root.join(helper_store::RUN_LOCK_FILE));
    Ok((
        HelperFsStore::unverified(snapshots),
        token_owner()?,
        log_file,
        lock,
    ))
}

/// With no `owner.json`: the account running `--once`.
#[cfg(feature = "dev-helper")]
fn token_owner() -> DrivecapResult<Owner> {
    let (sid, _) = crate::helper_store::token_identity()?;
    let file = super::OwnerFile { sid, profile: None };
    Ok(resolve_owner(file, &profile_list_path, &|p| {
        Path::new(p).is_dir()
    }))
}

#[cfg(feature = "dev-helper")]
fn normalize_mount(m: &str) -> String {
    let mut m = m.trim().to_string();
    if !m.ends_with('\\') {
        m.push('\\');
    }
    m
}

#[cfg(feature = "dev-helper")]
fn print_once_report(out: &HelperOutcome, elapsed: std::time::Duration) {
    const GB: f64 = 1e9;
    for r in &out.taken {
        println!(
            "{}: {} ms, {} records ({} torn, {} unparsed); tree {:.1} GB vs used {:.1} GB = {:.2} % coverage",
            r.mount,
            r.millis,
            r.records,
            r.torn,
            r.unparsed,
            r.total_allocated as f64 / GB,
            r.used as f64 / GB,
            100.0 * r.total_allocated as f64 / (r.used.max(1)) as f64
        );
    }
    for (id, why) in &out.failed {
        println!("FAILED {}: {why}", id.0);
    }
    println!(
        "elapsed {:.2} s, peak working set {:.1} MB",
        elapsed.as_secs_f64(),
        peak_working_set() as f64 / 1e6
    );
}

/// This process's peak working set, bytes.
#[cfg(feature = "dev-helper")]
fn peak_working_set() -> usize {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `pmc` is a writable PROCESS_MEMORY_COUNTERS of the size passed.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    if ok.as_bool() {
        pmc.PeakWorkingSetSize
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::MAX_REQUESTS_PER_RUN;

    #[test]
    fn profile_list_finds_the_current_users_profile() {
        let (sid, _) = crate::helper_store::token_identity().unwrap();
        let listed = profile_list_path(&sid).expect("ProfileList entry");
        let home = std::env::var("USERPROFILE").unwrap();
        assert!(listed.eq_ignore_ascii_case(&home), "{listed} vs {home}");
        assert!(!listed.contains('%'), "expanded: {listed}");
    }

    #[test]
    fn helper_guard_fails_closed() {
        let e = crate::error::DrivecapError::Config("helper.lock: is a directory".into());
        assert_eq!(
            guard(RunLock::Unavailable(e)).unwrap_err(),
            HELPER_EXIT_STORE_LOCK_UNAVAILABLE
        );
        assert_eq!(guard(RunLock::Busy).unwrap_err(), 0, "another helper");
    }

    #[test]
    fn helper_guard_refuses_while_another_handle_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(helper_store::RUN_LOCK_FILE);
        let held = guard(helper_store::take_lock(&p, None)).expect("first run");
        assert_eq!(guard(helper_store::take_lock(&p, None)).unwrap_err(), 0);
        drop(held);
        assert!(guard(helper_store::take_lock(&p, None)).is_ok());
        // The production lock refuses a file it cannot trust (a user-owned
        // temp file): never "already running".
        assert_eq!(
            guard(helper_store::take_run_lock(&p)).unwrap_err(),
            HELPER_EXIT_STORE_LOCK_UNAVAILABLE
        );
    }

    #[test]
    fn stuck_request_files_do_not_starve_newer_ones() {
        // 300 oldest entries that can never be taken (links left in
        // place, files held open), then 5 real requests.
        let names: Vec<(u64, String)> = (0..305).map(|i| (i, format!("{i}.json"))).collect();
        let taken = take_in_order(names, MAX_REQUESTS_PER_RUN, &mut |n: &str| {
            let i: u64 = n.trim_end_matches(".json").parse().unwrap();
            if i < 300 {
                Err("left in place".into())
            } else {
                Ok(n.to_string())
            }
        });
        let ok: Vec<&str> = taken
            .iter()
            .filter(|(_, b)| b.is_ok())
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(
            ok,
            vec!["300.json", "301.json", "302.json", "303.json", "304.json"]
        );
        // Attempts are capped, successes too.
        let many: Vec<(u64, String)> = (0..5000).map(|i| (i, format!("{i}.json"))).collect();
        let mut tries = 0;
        let taken = take_in_order(many.clone(), MAX_REQUESTS_PER_RUN, &mut |_| {
            tries += 1;
            Err("stuck".into())
        });
        assert_eq!(
            (tries, taken.len()),
            (MAX_REQUEST_ATTEMPTS, MAX_REQUEST_ATTEMPTS)
        );
        let taken = take_in_order(many, MAX_REQUESTS_PER_RUN, &mut |n: &str| Ok(n.to_string()));
        assert_eq!(taken.len(), MAX_REQUESTS_PER_RUN);
    }

    #[test]
    fn profile_list_refuses_non_sids() {
        assert_eq!(profile_list_path(r"S-1-5-18\..\..\x"), None);
        assert_eq!(profile_list_path(""), None);
    }

    #[test]
    fn connected_system_volume_is_ntfs() {
        let vols = ntfs_volumes();
        assert!(
            vols.iter().any(|v| v.mount.eq_ignore_ascii_case(r"C:\")),
            "{vols:?}"
        );
        assert!(vols.iter().all(|v| v.id.0.starts_with(r"\\?\Volume{")));
    }

    #[cfg(feature = "dev-helper")]
    #[test]
    fn once_mounts_normalize() {
        assert_eq!(normalize_mount(r"C:"), r"C:\");
        assert_eq!(normalize_mount(r"C:\dev"), r"C:\dev\");
        assert_eq!(normalize_mount(r"C:\dev\"), r"C:\dev\");
    }
}
