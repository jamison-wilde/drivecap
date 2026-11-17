//! When the tray app asks the elevated helper for snapshots (spec §5.2):
//! pure scheduling, no Win32 (ADR-0001).
//!
//! - **Warning crossing:** [`SnapshotScheduler::on_crossing`] says yes at
//!   most once per volume per crossing. The alert engine already debounces
//!   crossings; a volume that recovers and falls past the same level again
//!   within [`CROSSING_MIN_INTERVAL_MS`] gets no second snapshot.
//! - **Daily, at a quiet moment:** [`SnapshotScheduler::on_tick`] is due
//!   once [`DAILY_INTERVAL_MS`] has passed since the last daily, the user
//!   has been idle for [`QUIET_IDLE_MS`], and battery saver is off; after
//!   [`DAILY_FORCE_MS`] it no longer waits for idle (battery saver still
//!   defers it). Builder's call: the first daily after the app starts is
//!   due at the first quiet moment (the app does not know when the last
//!   one ran; the helper's own minimum interval covers a quick restart),
//!   and it is forced 36 h after start.
//! - **Failures:** [`SnapshotScheduler::on_failure`] lets a failure be
//!   logged at most once per [`FAILURE_LOG_INTERVAL_MS`].
//!
//! Times are wall-clock unix ms. A clock that jumps backwards rebases the
//! stored stamps to `now`, so a jump can delay a trigger by at most one
//! interval and never blocks it indefinitely.
//!
//! [`classify_last_result`] and [`HelperStatus`] map the helper task's
//! last exit code to what the tray logs and the window shows.

use std::collections::HashMap;

use crate::config::VolumeId;
use crate::helper_store::{HELPER_EXIT_INSTANCE_REFUSED, HELPER_EXIT_STORE_REFUSED};

const HOUR_MS: u64 = 3_600_000;
/// A daily snapshot is due this long after the last one.
pub const DAILY_INTERVAL_MS: u64 = 24 * HOUR_MS;
/// After this long without a daily, it no longer waits for idle.
pub const DAILY_FORCE_MS: u64 = 36 * HOUR_MS;
/// User idle (no keyboard / mouse input) this long counts as quiet.
pub const QUIET_IDLE_MS: u64 = 10 * 60_000;
/// One volume's warning snapshots are at least this far apart.
pub const CROSSING_MIN_INTERVAL_MS: u64 = 10 * 60_000;
/// Trigger failures are logged at most this often.
pub const FAILURE_LOG_INTERVAL_MS: u64 = HOUR_MS;

/// Task Scheduler's `SCHED_S_TASK_RUNNING`: the task is running now.
const SCHED_S_TASK_RUNNING: i32 = 0x0004_1301;
/// Task Scheduler's `SCHED_S_TASK_HAS_NOT_RUN`: never run since it was
/// registered.
const SCHED_S_TASK_HAS_NOT_RUN: i32 = 0x0004_1303;

/// Decides when snapshots are requested. Holds only stamps; the caller
/// says which volumes are eligible ([`Self::set_volumes`]).
#[derive(Debug, Clone)]
pub struct SnapshotScheduler {
    /// When the scheduler started (the 36 h force before any daily).
    started: u64,
    last_daily: Option<u64>,
    last_crossing: HashMap<VolumeId, u64>,
    last_failure_log: Option<u64>,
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
    /// A scheduler with no daily taken yet.
    pub fn new(now: u64) -> Self {
        Self {
            started: now,
            last_daily: None,
            last_crossing: HashMap::new(),
            last_failure_log: None,
            volumes: Vec::new(),
        }
    }

    /// The volumes a daily snapshot covers (snapshottable watched ones).
    pub fn set_volumes(&mut self, volumes: Vec<VolumeId>) {
        self.last_crossing.retain(|v, _| volumes.contains(v));
        self.volumes = volumes;
    }

    /// Volume `v` crossed a warning level: `true` to request its warning
    /// snapshot now (at most once per [`CROSSING_MIN_INTERVAL_MS`]).
    pub fn on_crossing(&mut self, v: &VolumeId, now: u64) -> bool {
        if let Some(last) = self.last_crossing.get_mut(v)
            && elapsed(last, now) < CROSSING_MIN_INTERVAL_MS
        {
            return false;
        }
        self.last_crossing.insert(v.clone(), now);
        true
    }

    /// The periodic check: `Some(volumes)` when the daily snapshot is due
    /// (see module docs). `idle_ms` is the time since the user's last
    /// input. Nothing is due while no volume is eligible.
    pub fn on_tick(
        &mut self,
        now: u64,
        idle_ms: u64,
        on_battery_saver: bool,
    ) -> Option<Vec<VolumeId>> {
        if on_battery_saver || self.volumes.is_empty() {
            return None;
        }
        let since = match self.last_daily.as_mut() {
            Some(t) => elapsed(t, now),
            None => {
                let started = elapsed(&mut self.started, now);
                // Before the first daily: due at once, forced from start.
                if idle_ms < QUIET_IDLE_MS && started < DAILY_FORCE_MS {
                    return None;
                }
                DAILY_FORCE_MS
            }
        };
        let quiet = idle_ms >= QUIET_IDLE_MS && since >= DAILY_INTERVAL_MS;
        if !quiet && since < DAILY_FORCE_MS {
            return None;
        }
        self.last_daily = Some(now);
        Some(self.volumes.clone())
    }

    /// A trigger failed: `true` if it should be logged (at most once per
    /// [`FAILURE_LOG_INTERVAL_MS`]).
    pub fn on_failure(&mut self, now: u64) -> bool {
        if let Some(last) = self.last_failure_log.as_mut()
            && elapsed(last, now) < FAILURE_LOG_INTERVAL_MS
        {
            return false;
        }
        self.last_failure_log = Some(now);
        true
    }
}

/// The helper task's previous run, from its `LastTaskResult`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastRun {
    /// Succeeded, never ran, or is running now.
    Ok,
    /// Exit [`HELPER_EXIT_STORE_REFUSED`]: the store failed its trust
    /// checks (ADR-0005).
    StoreInsecure,
    /// Exit [`HELPER_EXIT_INSTANCE_REFUSED`]: another helper instance held
    /// the lock. Transient; the next run will do.
    InstanceBusy,
    /// Any other code (a crash, a kill by the time limit).
    Other(i32),
}

/// Maps a `LastTaskResult` code.
pub fn classify_last_result(code: i32) -> LastRun {
    match code {
        0 | SCHED_S_TASK_RUNNING | SCHED_S_TASK_HAS_NOT_RUN => LastRun::Ok,
        HELPER_EXIT_STORE_REFUSED => LastRun::StoreInsecure,
        HELPER_EXIT_INSTANCE_REFUSED => LastRun::InstanceBusy,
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
}

impl HelperStatus {
    /// The text the window shows.
    pub fn message(&self) -> String {
        match self {
            HelperStatus::Unavailable(why) => format!("helper not available ({why})"),
            HelperStatus::StoreInsecure => {
                "snapshot store is insecure: repair the install".to_owned()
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
        s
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
        let mut s = sched();
        assert!(s.on_failure(T0));
        assert!(!s.on_failure(T0 + MIN));
        assert!(!s.on_failure(T0 + FAILURE_LOG_INTERVAL_MS - 1));
        assert!(s.on_failure(T0 + FAILURE_LOG_INTERVAL_MS));
        assert!(!s.on_failure(T0 + FAILURE_LOG_INTERVAL_MS + MIN));
    }

    #[test]
    fn last_task_result_codes_map() {
        assert_eq!(classify_last_result(0), LastRun::Ok);
        assert_eq!(classify_last_result(0x0004_1303), LastRun::Ok);
        assert_eq!(classify_last_result(0x0004_1301), LastRun::Ok);
        assert_eq!(classify_last_result(0x4443_0001), LastRun::StoreInsecure);
        assert_eq!(classify_last_result(0x4443_0002), LastRun::InstanceBusy);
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
    }
}
