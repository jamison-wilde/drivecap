//! When the tray app asks the elevated helper for snapshots (spec §5.2):
//! pure scheduling, no Win32 (ADR-0001).
//!
//! - **Warning crossing:** [`SnapshotScheduler::on_crossing`] says yes at
//!   most once per volume per crossing. The alert engine already debounces
//!   crossings; a volume that recovers and falls past the same level again
//!   within [`CROSSING_MIN_INTERVAL_MS`] gets no second snapshot, and no
//!   volume gets more than [`CROSSING_BUDGET_PER_DAY`] warning snapshots in
//!   any 24 h (a workload that frees and refills a level every cycle).
//! - **Daily, at a quiet moment, per volume:** [`SnapshotScheduler::on_tick`]
//!   returns the volumes whose last snapshot is at least
//!   [`DAILY_INTERVAL_MS`] old, once the user has been idle for
//!   [`QUIET_IDLE_MS`] and battery saver is off; after [`DAILY_FORCE_MS`] it
//!   no longer waits for idle (battery saver still defers it). A snapshot
//!   of any reason counts as that volume's daily: the stamps come from
//!   the store ([`SnapshotScheduler::seed_last_snapshots`], at start and on
//!   every survey), so a restart or a warning snapshot does not cost an
//!   extra full read. Nothing is due before the first seed arrives. A
//!   volume with no stored snapshot (or an unreadable store) is due at the
//!   first quiet moment and forced 36 h after start.
//! - **Failures:** [`SnapshotScheduler::on_failure`] lets each
//!   [`FailureKind`] be logged at most once per [`FAILURE_LOG_INTERVAL_MS`].
//!
//! Times are wall-clock unix ms. A clock that jumps backwards rebases the
//! stored stamps to `now`, so a jump can delay a trigger by at most one
//! interval and never blocks it indefinitely.
//!
//! [`classify_last_result`] and [`HelperStatus`] map the helper task's
//! last exit code to what the tray logs and the window shows.

use std::collections::HashMap;

use crate::config::VolumeId;
use crate::helper_store::{HELPER_EXIT_STORE_LOCK_UNAVAILABLE, HELPER_EXIT_STORE_REFUSED};
use crate::helper_task::SCHED_S_TASK_RUNNING;

const HOUR_MS: u64 = 3_600_000;
/// A daily snapshot is due this long after the last one.
pub const DAILY_INTERVAL_MS: u64 = 24 * HOUR_MS;
/// After this long without a daily, it no longer waits for idle.
pub const DAILY_FORCE_MS: u64 = 36 * HOUR_MS;
/// User idle (no keyboard / mouse input) this long counts as quiet.
pub const QUIET_IDLE_MS: u64 = 10 * 60_000;
/// One volume's warning snapshots are at least this far apart.
pub const CROSSING_MIN_INTERVAL_MS: u64 = 10 * 60_000;
/// Most warning snapshots one volume gets in any 24 h.
pub const CROSSING_BUDGET_PER_DAY: u64 = 4;
/// Each kind of trigger failure is logged at most this often.
pub const FAILURE_LOG_INTERVAL_MS: u64 = HOUR_MS;

/// Task Scheduler's `SCHED_S_TASK_HAS_NOT_RUN`: never run since it was
/// registered.
const SCHED_S_TASK_HAS_NOT_RUN: i32 = 0x0004_1303;

/// Which failure is being logged (each has its own rate limit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailureKind {
    Unavailable,
    StoreInsecure,
    /// The helper could not take its run lock.
    StoreLockUnavailable,
    Failed,
    /// The previous run ended with an unexpected code.
    LastRunFailed,
}

/// Decides when snapshots are requested. Holds only stamps; the caller
/// says which volumes are eligible ([`Self::set_volumes`]).
#[derive(Debug, Clone)]
pub struct SnapshotScheduler {
    /// When the scheduler started (the 36 h force before any daily).
    started: u64,
    /// The store has been surveyed once ([`Self::seed_last_snapshots`]).
    seeded: bool,
    /// Per volume, its last snapshot (stored, or requested as a daily).
    last_daily: HashMap<VolumeId, u64>,
    /// Per volume, when its recent warning snapshots were requested.
    crossings: HashMap<VolumeId, Vec<u64>>,
    last_failure_log: HashMap<FailureKind, u64>,
    /// Volumes a daily snapshot covers.
    volumes: Vec<VolumeId>,
}

/// `now - *stamp`, first rebasing a stamp in the future (clock went back)
/// to `now`.
fn elapsed(stamp: &mut u64, now: u64) -> u64 {
    if *stamp > now {
        *stamp = now;
    }
    now - *stamp
}

impl SnapshotScheduler {
    /// A scheduler with no daily taken yet, waiting for its seed.
    pub fn new(now: u64) -> Self {
        Self {
            started: now,
            seeded: false,
            last_daily: HashMap::new(),
            crossings: HashMap::new(),
            last_failure_log: HashMap::new(),
            volumes: Vec::new(),
        }
    }

    /// The volumes a daily snapshot covers (snapshottable watched ones).
    pub fn set_volumes(&mut self, volumes: Vec<VolumeId>) {
        self.crossings.retain(|v, _| volumes.contains(v));
        self.volumes = volumes;
    }

    /// Each volume's newest stored snapshot, any reason (none listed: no
    /// snapshot, or the store could not be read), capped at `now`. Never
    /// moves a volume's last daily back.
    pub fn seed_last_snapshots(&mut self, newest: &[(VolumeId, u64)], now: u64) {
        self.seeded = true;
        for (v, t) in newest {
            let t = (*t).min(now);
            let last = self.last_daily.entry(v.clone()).or_insert(t);
            *last = (*last).max(t);
        }
    }

    /// Volume `v` crossed a warning level: `true` to request its warning
    /// snapshot now (at most once per [`CROSSING_MIN_INTERVAL_MS`], and
    /// [`CROSSING_BUDGET_PER_DAY`] per 24 h).
    pub fn on_crossing(&mut self, v: &VolumeId, now: u64) -> bool {
        let times = self.crossings.entry(v.clone()).or_default();
        for t in times.iter_mut() {
            if *t > now {
                *t = now;
            }
        }
        times.retain(|t| now - t < DAILY_INTERVAL_MS);
        if times
            .last()
            .is_some_and(|t| now - t < CROSSING_MIN_INTERVAL_MS)
        {
            return false;
        }
        if times.len() as u64 >= CROSSING_BUDGET_PER_DAY {
            log::info!(
                "snapshot: {} crossed again; {CROSSING_BUDGET_PER_DAY} warning snapshots \
                 in 24 h already, none taken",
                v.0
            );
            return false;
        }
        times.push(now);
        true
    }

    /// The periodic check: `Some(volumes)` with the volumes whose daily
    /// is due (see module docs). `idle_ms` is the time since the user's
    /// last input. Nothing is due before the first seed.
    pub fn on_tick(
        &mut self,
        now: u64,
        idle_ms: u64,
        on_battery_saver: bool,
    ) -> Option<Vec<VolumeId>> {
        if on_battery_saver || !self.seeded {
            return None;
        }
        let started = elapsed(&mut self.started, now);
        let quiet = idle_ms >= QUIET_IDLE_MS;
        let mut due = Vec::new();
        for v in &self.volumes {
            let is_due = match self.last_daily.get_mut(v) {
                Some(t) => {
                    let since = elapsed(t, now);
                    (quiet && since >= DAILY_INTERVAL_MS) || since >= DAILY_FORCE_MS
                }
                // Never snapshotted: due at once, forced from start.
                None => quiet || started >= DAILY_FORCE_MS,
            };
            if is_due {
                due.push(v.clone());
            }
        }
        if due.is_empty() {
            return None;
        }
        for v in &due {
            self.last_daily.insert(v.clone(), now);
        }
        Some(due)
    }

    /// A trigger failed: `true` if it should be logged (each kind at most
    /// once per [`FAILURE_LOG_INTERVAL_MS`]).
    pub fn on_failure(&mut self, kind: FailureKind, now: u64) -> bool {
        if let Some(last) = self.last_failure_log.get_mut(&kind)
            && elapsed(last, now) < FAILURE_LOG_INTERVAL_MS
        {
            return false;
        }
        self.last_failure_log.insert(kind, now);
        true
    }
}

/// The helper task's previous run, from its `LastTaskResult`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastRun {
    /// Succeeded, or never ran.
    Ok,
    /// `SCHED_S_TASK_RUNNING`: an instance is running now.
    Running,
    /// Exit [`HELPER_EXIT_STORE_REFUSED`]: the store failed its trust
    /// checks (ADR-0005).
    StoreInsecure,
    /// Exit [`HELPER_EXIT_STORE_LOCK_UNAVAILABLE`]: the helper could not
    /// take `helper.lock` for a reason other than another helper holding
    /// it. Persistent, like [`Self::StoreInsecure`]: repair the install.
    StoreLockUnavailable,
    /// Any other code (a crash, a kill by the time limit).
    Other(i32),
}

/// Maps a `LastTaskResult` code.
pub fn classify_last_result(code: i32) -> LastRun {
    match code {
        0 | SCHED_S_TASK_HAS_NOT_RUN => LastRun::Ok,
        SCHED_S_TASK_RUNNING => LastRun::Running,
        HELPER_EXIT_STORE_REFUSED => LastRun::StoreInsecure,
        HELPER_EXIT_STORE_LOCK_UNAVAILABLE => LastRun::StoreLockUnavailable,
        other => LastRun::Other(other),
    }
}

/// What one trigger attempt came to (the worker's report).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperOutcome {
    /// The request was written and the task started; `last_run` is how
    /// the run before it ended.
    Started { last_run: LastRun },
    /// No helper to ask: the task or the `requests\` folder is missing
    /// (dev build, uninstalled task). Carries the reason.
    Unavailable(String),
    /// Writing the request or starting the task failed otherwise.
    Failed(String),
}

/// A helper problem worth showing the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperStatus {
    /// No helper to ask, with the reason.
    Unavailable(String),
    /// The store failed the helper's trust checks.
    StoreInsecure,
    /// The helper could not take its run lock in the store.
    StoreLockUnavailable,
}

impl HelperStatus {
    /// The text the window shows.
    pub fn message(&self) -> String {
        match self {
            HelperStatus::Unavailable(why) => format!("helper not available ({why})"),
            HelperStatus::StoreInsecure => {
                "snapshot store is insecure: repair the install".to_owned()
            }
            HelperStatus::StoreLockUnavailable => {
                "snapshot store lock unavailable: repair the install".to_owned()
            }
        }
    }

    /// The short note the tray tooltip appends (`" · …"`).
    pub fn tray_note(&self) -> &'static str {
        match self {
            HelperStatus::Unavailable(_) => " · snapshot helper not installed",
            HelperStatus::StoreInsecure | HelperStatus::StoreLockUnavailable => {
                " · snapshots: repair the install"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000_000;
    const MIN: u64 = 60_000;

    fn vol(s: &str) -> VolumeId {
        VolumeId(s.into())
    }

    fn sched() -> SnapshotScheduler {
        let mut s = SnapshotScheduler::new(T0);
        s.set_volumes(vec![vol("c"), vol("d")]);
        s.seed_last_snapshots(&[], T0);
        s
    }

    #[test]
    fn no_daily_before_the_store_was_read() {
        let mut s = SnapshotScheduler::new(T0);
        s.set_volumes(vec![vol("c")]);
        assert_eq!(s.on_tick(T0 + DAILY_FORCE_MS, QUIET_IDLE_MS, false), None);
        s.seed_last_snapshots(&[], T0 + DAILY_FORCE_MS);
        assert!(
            s.on_tick(T0 + DAILY_FORCE_MS, QUIET_IDLE_MS, false)
                .is_some()
        );
    }

    #[test]
    fn daily_after_restart_waits_for_the_stored_daily() {
        let mut s = SnapshotScheduler::new(T0);
        s.set_volumes(vec![vol("c")]);
        let seed = T0 - 2 * HOUR_MS;
        s.seed_last_snapshots(&[(vol("c"), seed)], T0);
        assert_eq!(s.on_tick(T0 + MIN, QUIET_IDLE_MS, false), None);
        let due = seed + DAILY_INTERVAL_MS;
        assert_eq!(s.on_tick(due - 1, QUIET_IDLE_MS, false), None);
        assert!(s.on_tick(due, QUIET_IDLE_MS, false).is_some());
    }

    #[test]
    fn a_stored_daily_in_the_future_is_capped_at_now() {
        let mut s = SnapshotScheduler::new(T0);
        s.set_volumes(vec![vol("c")]);
        s.seed_last_snapshots(&[(vol("c"), T0 + 400 * DAILY_INTERVAL_MS)], T0);
        assert!(
            s.on_tick(T0 + DAILY_INTERVAL_MS, QUIET_IDLE_MS, false)
                .is_some()
        );
    }

    #[test]
    fn a_later_seed_never_moves_the_last_daily_back() {
        let mut s = sched();
        assert!(s.on_tick(T0, QUIET_IDLE_MS, false).is_some());
        s.seed_last_snapshots(&[(vol("c"), T0 - 20 * HOUR_MS)], T0 + MIN);
        assert_eq!(s.on_tick(T0 + 2 * MIN, QUIET_IDLE_MS, false), None);
    }

    #[test]
    fn a_recent_snapshot_covers_only_its_own_volume() {
        let mut s = sched();
        let recent = T0 - HOUR_MS;
        s.seed_last_snapshots(&[(vol("c"), recent)], T0);
        assert_eq!(s.on_tick(T0, QUIET_IDLE_MS, false), Some(vec![vol("d")]));
        let due = recent + DAILY_INTERVAL_MS;
        assert_eq!(s.on_tick(due - 1, QUIET_IDLE_MS, false), None);
        assert_eq!(s.on_tick(due, QUIET_IDLE_MS, false), Some(vec![vol("c")]));
    }

    #[test]
    fn a_new_snapshot_in_the_store_counts_as_the_daily() {
        let mut s = sched();
        assert!(s.on_tick(T0, QUIET_IDLE_MS, false).is_some());
        // A warning snapshot of c 20 h later (seen by a later survey).
        let warn = T0 + 20 * HOUR_MS;
        s.seed_last_snapshots(&[(vol("c"), warn)], warn + MIN);
        let day = T0 + DAILY_INTERVAL_MS;
        assert_eq!(s.on_tick(day, QUIET_IDLE_MS, false), Some(vec![vol("d")]));
        assert_eq!(
            s.on_tick(warn + DAILY_INTERVAL_MS, QUIET_IDLE_MS, false),
            Some(vec![vol("c")])
        );
    }

    #[test]
    fn crossings_are_budgeted_per_volume_per_day() {
        let mut s = sched();
        let step = CROSSING_MIN_INTERVAL_MS;
        for i in 0..CROSSING_BUDGET_PER_DAY {
            assert!(s.on_crossing(&vol("c"), T0 + i * step), "crossing {i}");
        }
        let next = T0 + CROSSING_BUDGET_PER_DAY * step;
        assert!(!s.on_crossing(&vol("c"), next), "over budget");
        assert!(s.on_crossing(&vol("d"), next), "per volume");
        assert!(s.on_crossing(&vol("c"), T0 + DAILY_INTERVAL_MS), "a day on");
    }

    /// A scheduler whose first daily ran at `T0`.
    fn after_first_daily() -> SnapshotScheduler {
        let mut s = sched();
        assert!(s.on_tick(T0, QUIET_IDLE_MS, false).is_some());
        s
    }

    #[test]
    fn crossing_requests_once_per_crossing() {
        let mut s = sched();
        assert!(s.on_crossing(&vol("c"), T0));
        assert!(!s.on_crossing(&vol("c"), T0 + MIN), "same crossing again");
        assert!(
            s.on_crossing(&vol("d"), T0 + MIN),
            "other volumes are separate"
        );
        assert!(s.on_crossing(&vol("c"), T0 + CROSSING_MIN_INTERVAL_MS));
    }

    #[test]
    fn crossing_after_clock_went_back_is_not_blocked_for_long() {
        let mut s = sched();
        assert!(s.on_crossing(&vol("c"), T0));
        let back = T0 - 24 * HOUR_MS;
        assert!(!s.on_crossing(&vol("c"), back));
        assert!(s.on_crossing(&vol("c"), back + CROSSING_MIN_INTERVAL_MS));
    }

    #[test]
    fn daily_waits_for_idle() {
        let mut s = after_first_daily();
        let due = T0 + DAILY_INTERVAL_MS;
        assert_eq!(s.on_tick(due - 1, QUIET_IDLE_MS, false), None, "too soon");
        assert_eq!(
            s.on_tick(due, QUIET_IDLE_MS - 1, false),
            None,
            "user active"
        );
        assert_eq!(
            s.on_tick(due + MIN, QUIET_IDLE_MS, false),
            Some(vec![vol("c"), vol("d")])
        );
        assert_eq!(s.on_tick(due + 2 * MIN, QUIET_IDLE_MS, false), None, "once");
    }

    #[test]
    fn first_daily_runs_at_the_first_quiet_moment() {
        let mut s = sched();
        assert_eq!(s.on_tick(T0, 0, false), None);
        assert!(s.on_tick(T0 + MIN, QUIET_IDLE_MS, false).is_some());
    }

    #[test]
    fn daily_forced_after_36h() {
        let mut s = after_first_daily();
        let forced = T0 + DAILY_FORCE_MS;
        assert_eq!(s.on_tick(forced - 1, 0, false), None);
        assert!(
            s.on_tick(forced, 0, false).is_some(),
            "busy user, still due"
        );
        // Never quiet since start: forced 36 h after start too.
        let mut s = sched();
        assert_eq!(s.on_tick(forced - 1, 0, false), None);
        assert!(s.on_tick(forced, 0, false).is_some());
    }

    #[test]
    fn battery_saver_defers_daily() {
        let mut s = after_first_daily();
        let due = T0 + DAILY_FORCE_MS;
        assert_eq!(s.on_tick(due, QUIET_IDLE_MS, true), None);
        assert!(s.on_tick(due + MIN, QUIET_IDLE_MS, false).is_some());
    }

    #[test]
    fn no_daily_without_eligible_volumes() {
        let mut s = SnapshotScheduler::new(T0);
        s.seed_last_snapshots(&[], T0);
        assert_eq!(s.on_tick(T0 + MIN, QUIET_IDLE_MS, false), None);
        s.set_volumes(vec![vol("c")]);
        assert_eq!(
            s.on_tick(T0 + 2 * MIN, QUIET_IDLE_MS, false),
            Some(vec![vol("c")])
        );
    }

    #[test]
    fn daily_after_clock_went_back_is_due_within_a_day() {
        let mut s = after_first_daily();
        let back = T0 - 30 * 24 * HOUR_MS;
        assert_eq!(s.on_tick(back, QUIET_IDLE_MS, false), None);
        assert!(
            s.on_tick(back + DAILY_INTERVAL_MS, QUIET_IDLE_MS, false)
                .is_some()
        );
    }

    #[test]
    fn trigger_failure_is_rate_limited() {
        use FailureKind::{Failed, StoreInsecure, Unavailable};
        let mut s = sched();
        assert!(s.on_failure(Failed, T0));
        assert!(!s.on_failure(Failed, T0 + MIN));
        assert!(!s.on_failure(Failed, T0 + FAILURE_LOG_INTERVAL_MS - 1));
        assert!(s.on_failure(Failed, T0 + FAILURE_LOG_INTERVAL_MS));
        assert!(!s.on_failure(Failed, T0 + FAILURE_LOG_INTERVAL_MS + MIN));
        // Each kind has its own hour.
        assert!(s.on_failure(StoreInsecure, T0 + MIN));
        assert!(s.on_failure(Unavailable, T0 + MIN));
        assert!(!s.on_failure(StoreInsecure, T0 + 2 * MIN));
    }

    #[test]
    fn last_task_result_codes_map() {
        assert_eq!(classify_last_result(0), LastRun::Ok);
        assert_eq!(classify_last_result(0x0004_1303), LastRun::Ok);
        assert_eq!(classify_last_result(0x0004_1301), LastRun::Running);
        assert_eq!(classify_last_result(0x4443_0001), LastRun::StoreInsecure);
        assert_eq!(
            classify_last_result(0x4443_0002),
            LastRun::StoreLockUnavailable
        );
        assert_eq!(classify_last_result(1), LastRun::Other(1));
    }

    #[test]
    fn status_messages() {
        assert_eq!(
            HelperStatus::StoreInsecure.message(),
            "snapshot store is insecure: repair the install"
        );
        assert_eq!(
            HelperStatus::Unavailable("helper task not installed".into()).message(),
            "helper not available (helper task not installed)"
        );
        assert_eq!(
            HelperStatus::StoreLockUnavailable.message(),
            "snapshot store lock unavailable: repair the install"
        );
    }

    #[test]
    fn tray_notes_say_what_to_do() {
        let repair = " · snapshots: repair the install";
        assert_eq!(HelperStatus::StoreInsecure.tray_note(), repair);
        assert_eq!(HelperStatus::StoreLockUnavailable.tray_note(), repair);
        assert_eq!(
            HelperStatus::Unavailable("requests folder missing".into()).tray_note(),
            " · snapshot helper not installed"
        );
    }
}
