//! The window's pure state machine: which snapshot to show on open, when
//! to ask the helper for a new one, how a refresh is watched, and what
//! screen the window shows meanwhile.
//!
//! Freshness rule (spec §5.3): opened from a warning, the window shows the
//! newest snapshot taken at or after the crossing, whatever its reason
//! (if none exists it waits for a helper that is running, else shows the
//! newest and says so). Opened any other way it reuses the newest snapshot
//! when under [`FRESH_SECS`] old, else asks the helper for a new one and
//! shows a progress screen until a newer snapshot file appears in the
//! store (polled every [`POLL_MS`], given up after [`REFRESH_TIMEOUT_MS`]).

use drivecap_cli::error::{DrivecapError, DrivecapResult};
use drivecap_cli::helper::MIN_SNAPSHOT_INTERVAL_SECS;
use drivecap_cli::snapshot_sched::{LastRun, classify_last_result};
use drivecap_snap::snapshot::SnapMeta;

use crate::format;

/// A snapshot younger than this is reused on open.
pub const FRESH_SECS: i64 = 3_600;
/// How often the store is polled while a refresh runs.
pub const POLL_MS: u64 = 500;
/// A refresh with no new snapshot after this long has failed.
pub const REFRESH_TIMEOUT_MS: u64 = 60_000;

/// What the helper can do for the window, from its task's last result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperState {
    /// Installed; its previous run succeeded (or it never ran).
    Ready,
    /// A run is in progress now.
    Running,
    /// Installed and can be asked; its previous run ended with this code.
    LastFailed(i32),
    /// Not installed, or its task cannot be read; the reason.
    Unavailable(String),
    /// Its previous run refused the store: the install needs repairing.
    StoreInsecure,
    /// Its previous run could not take its run lock in the store (not
    /// another helper: that one exits 0). Persistent, like
    /// [`Self::StoreInsecure`]: the install needs repairing.
    StoreLockUnavailable,
}

impl HelperState {
    /// From `HelperLauncher::last_result`.
    pub fn from_last_result(r: &DrivecapResult<i32>) -> HelperState {
        match r {
            Err(DrivecapError::Config(why)) => HelperState::Unavailable(why.clone()),
            Err(e) => HelperState::Unavailable(e.to_string()),
            Ok(code) => match classify_last_result(*code) {
                LastRun::Ok => HelperState::Ready,
                LastRun::Running => HelperState::Running,
                LastRun::StoreInsecure => HelperState::StoreInsecure,
                LastRun::StoreLockUnavailable => HelperState::StoreLockUnavailable,
                LastRun::Other(c) => HelperState::LastFailed(c),
            },
        }
    }

    /// Whether a refresh can be asked for (or is already under way).
    pub fn can_refresh(&self) -> bool {
        !matches!(
            self,
            HelperState::Unavailable(_)
                | HelperState::StoreInsecure
                | HelperState::StoreLockUnavailable
        )
    }

    /// The problem to show the user, if any.
    pub fn problem(&self) -> Option<String> {
        match self {
            HelperState::Unavailable(why) => Some(format!("helper not available ({why})")),
            HelperState::StoreInsecure => Some("store insecure — repair the install".into()),
            HelperState::StoreLockUnavailable => {
                Some("store lock unavailable — repair the install".into())
            }
            _ => None,
        }
    }
}

/// Why the shown snapshot is not the one a reader would assume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// Opened from a warning, but no snapshot was taken at or after it:
    /// showing the newest one, taken then.
    NoWarningSnapshot {
        /// The newest snapshot's time.
        taken_unix: i64,
    },
    /// The snapshot is old and the helper cannot be asked for a new one.
    Stale {
        /// The helper's problem.
        problem: String,
    },
    /// The newest snapshot could not be read; showing an older one.
    Unreadable {
        /// The unreadable snapshot's time.
        taken_unix: i64,
    },
    /// A refresh was asked for and did not finish; showing the old one.
    RefreshFailed {
        /// What went wrong.
        message: String,
    },
}

impl Note {
    /// The banner text, ages relative to `now_unix`.
    pub fn text(&self, now_unix: i64) -> String {
        match self {
            Note::NoWarningSnapshot { taken_unix } => format!(
                "no snapshot was taken for that warning — showing the newest, from {}",
                format::ago(*taken_unix, now_unix)
            ),
            Note::Stale { problem } => {
                format!("{problem} \u{2014} showing the newest snapshot")
            }
            Note::Unreadable { taken_unix } => format!(
                "the newest snapshot (from {}) could not be read — showing an older one",
                format::ago(*taken_unix, now_unix)
            ),
            Note::RefreshFailed { message } => {
                format!("refresh failed ({message}); showing the newest snapshot")
            }
        }
    }
}

/// What to do when the window opens a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Not a volume the helper snapshots (non-NTFS, removable, USB).
    Unsupported,
    /// Show this snapshot.
    Show {
        /// The snapshot.
        meta: SnapMeta,
        /// Its honest label, if any.
        note: Option<Note>,
    },
    /// Wait for a new snapshot; `start` = ask the helper (else one is
    /// already running). `fallback` is shown if the refresh fails.
    Refresh {
        /// Ask the helper to run.
        start: bool,
        /// The newest snapshot so far.
        fallback: Option<SnapMeta>,
    },
    /// Nothing stored and no helper to ask.
    HelperUnavailable(String),
}

/// How the window was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Open<'a> {
    /// This volume's stored snapshots.
    pub metas: &'a [SnapMeta],
    /// Now, Unix seconds.
    pub now_unix: i64,
    /// `--from-warning`: the crossing's time.
    pub from_warning: Option<i64>,
    /// The helper snapshots this volume.
    pub supported: bool,
}

/// Decide what to show on open (see the module docs).
pub fn plan_open(o: Open<'_>, helper: &HelperState) -> Plan {
    if !o.supported {
        return Plan::Unsupported;
    }
    let newest = newest(o.metas);
    if let Some(crossing) = o.from_warning {
        let at_or_after = o
            .metas
            .iter()
            .filter(|m| m.taken_unix >= crossing)
            .max_by_key(|m| m.taken_unix);
        match (at_or_after, newest) {
            (Some(m), _) => return show(m.clone(), None),
            (None, _) if *helper == HelperState::Running => {
                return Plan::Refresh {
                    start: false,
                    fallback: newest.cloned(),
                };
            }
            (None, Some(n)) => {
                let note = Note::NoWarningSnapshot {
                    taken_unix: n.taken_unix,
                };
                return show(n.clone(), Some(note));
            }
            (None, None) => {}
        }
    }
    match newest {
        Some(n) if o.now_unix - n.taken_unix < FRESH_SECS => show(n.clone(), None),
        _ => refresh_or_fallback(newest, helper),
    }
}

fn newest(metas: &[SnapMeta]) -> Option<&SnapMeta> {
    metas.iter().max_by_key(|m| m.taken_unix)
}

fn show(meta: SnapMeta, note: Option<Note>) -> Plan {
    Plan::Show { meta, note }
}

/// Ask for (or wait for) a new snapshot when the helper allows it; else
/// show the newest, labelled, or say nothing can be shown.
fn refresh_or_fallback(newest: Option<&SnapMeta>, helper: &HelperState) -> Plan {
    if helper.can_refresh() {
        // Always queue this volume's request: a helper already running
        // (for another volume) re-scans `requests\` before it exits.
        return Plan::Refresh {
            start: true,
            fallback: newest.cloned(),
        };
    }
    let problem = helper.problem().unwrap_or_default();
    match newest {
        Some(n) => show(n.clone(), Some(Note::Stale { problem })),
        None => Plan::HelperUnavailable(problem),
    }
}

/// Decide what Refresh does: wait for a new snapshot, or — when the newest
/// is too young for the helper to take another — show that one.
///
/// Only the newest snapshot is judged, not the helper's per-volume
/// attempt record (`attempts.json`, admin-only: the owner cannot read
/// it). A volume whose snapshot just failed is therefore asked for again,
/// the helper rate-limits it, and the refresh times out with
/// [`timeout_message`] (review M-5, left as is).
pub fn plan_refresh(metas: &[SnapMeta], now_unix: i64, helper: &HelperState) -> Plan {
    match newest(metas) {
        Some(n) if now_unix - n.taken_unix <= MIN_SNAPSHOT_INTERVAL_SECS => show(n.clone(), None),
        newest => refresh_or_fallback(newest, helper),
    }
}

/// A refresh being watched: done when a snapshot newer than the newest at
/// its start appears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshWatch {
    /// The newest snapshot's time when the refresh began.
    pub newest_before: Option<i64>,
}

/// One poll of a [`RefreshWatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll {
    /// Keep waiting.
    Waiting,
    /// The new snapshot.
    Arrived(SnapMeta),
    /// [`REFRESH_TIMEOUT_MS`] passed.
    TimedOut,
}

impl RefreshWatch {
    /// Watch for a snapshot newer than any in `metas`.
    pub fn new(metas: &[SnapMeta]) -> Self {
        RefreshWatch {
            newest_before: newest(metas).map(|m| m.taken_unix),
        }
    }

    /// Check the store's list after `elapsed_ms`.
    pub fn poll(&self, metas: &[SnapMeta], elapsed_ms: u64) -> Poll {
        let fresh = newest(metas).filter(|m| self.newest_before.is_none_or(|b| m.taken_unix > b));
        match fresh {
            Some(m) => Poll::Arrived(m.clone()),
            None if elapsed_ms >= REFRESH_TIMEOUT_MS => Poll::TimedOut,
            None => Poll::Waiting,
        }
    }
}

/// What fills the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    /// Reading the store.
    Loading,
    /// Waiting for the helper; `first` = no snapshot stored yet.
    Refreshing {
        /// The store is empty.
        first: bool,
    },
    /// No snapshot, and none can be taken.
    HelperUnavailable(String),
    /// The volume is not supported.
    Unsupported(String),
    /// A refresh failed with nothing to fall back to.
    Failed {
        /// What went wrong.
        message: String,
        /// The helper log to look at.
        log: String,
    },
    /// A snapshot is loaded.
    Ready,
}

/// The screen a plan shows before any snapshot is loaded.
pub fn screen_for(plan: &Plan, mount: &str) -> Screen {
    match plan {
        Plan::Unsupported => Screen::Unsupported(format!(
            "{} is not supported: snapshots cover NTFS volumes on fixed, non-USB disks",
            format::mount_name(mount)
        )),
        Plan::Show { .. } => Screen::Loading,
        Plan::Refresh { fallback, .. } => Screen::Refreshing {
            first: fallback.is_none(),
        },
        Plan::HelperUnavailable(why) => Screen::HelperUnavailable(why.clone()),
    }
}

/// The text of a refresh that timed out, with how the helper's last run
/// ended (its task's last result, [`HelperState::from_last_result`]). Exit
/// 0 also covers a volume the helper refused (too many records, over its
/// memory budget) or rate-limited: the helper records no per-volume
/// result the owner can read, and its log is for administrators only.
pub fn timeout_message(helper: &HelperState) -> String {
    let base = format!("no new snapshot after {} s", REFRESH_TIMEOUT_MS / 1_000);
    let why = match helper {
        HelperState::Ready => "the helper's last run finished without one for this drive".into(),
        HelperState::Running => "the helper is still running".into(),
        HelperState::LastFailed(code) => {
            format!("the helper's last run exited {:#010x}", *code as u32)
        }
        other => other.problem().unwrap_or_default(),
    };
    format!("{base}; {why}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivecap_cli::helper_store::{
        HELPER_EXIT_STORE_LOCK_UNAVAILABLE, HELPER_EXIT_STORE_REFUSED,
    };
    use drivecap_snap::snapshot::Reason;

    const VOL: &str = r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\";
    const NOW: i64 = 1_800_000_000;
    const H: i64 = 3_600;

    fn m(ago: i64, reason: Reason) -> SnapMeta {
        SnapMeta {
            volume_id: VOL.into(),
            taken_unix: NOW - ago,
            reason,
            bytes: 1,
        }
    }

    fn open(metas: &[SnapMeta], from_warning: Option<i64>) -> Open<'_> {
        Open {
            metas,
            now_unix: NOW,
            from_warning,
            supported: true,
        }
    }

    #[test]
    fn empty_store_shows_refresh_state() {
        let plan = plan_open(open(&[], None), &HelperState::Ready);
        assert_eq!(
            plan,
            Plan::Refresh {
                start: true,
                fallback: None
            }
        );
        assert_eq!(
            screen_for(&plan, r"C:\"),
            Screen::Refreshing { first: true }
        );
    }

    #[test]
    fn helper_unavailable_state() {
        let not_installed: DrivecapResult<i32> =
            Err(DrivecapError::Config("helper task not installed".into()));
        let h = HelperState::from_last_result(&not_installed);
        assert!(!h.can_refresh());
        assert_eq!(
            h.problem().as_deref(),
            Some("helper not available (helper task not installed)")
        );
        let plan = plan_open(open(&[], None), &h);
        assert!(
            matches!(&plan, Plan::HelperUnavailable(m) if m.starts_with("helper not available"))
        );
        assert!(matches!(
            screen_for(&plan, r"C:\"),
            Screen::HelperUnavailable(_)
        ));

        let insecure = HelperState::from_last_result(&Ok(HELPER_EXIT_STORE_REFUSED));
        assert_eq!(insecure, HelperState::StoreInsecure);
        assert_eq!(
            insecure.problem().as_deref(),
            Some("store insecure \u{2014} repair the install")
        );
        // A stale snapshot is still shown, labelled.
        let old = [m(5 * H, Reason::Daily)];
        assert_eq!(
            plan_open(open(&old, None), &insecure),
            Plan::Show {
                meta: old[0].clone(),
                note: Some(Note::Stale {
                    problem: "store insecure \u{2014} repair the install".into()
                })
            }
        );
        // The run lock could not be taken: persistent, shown like an
        // insecure store, never retried as if transient.
        let lock = HelperState::from_last_result(&Ok(HELPER_EXIT_STORE_LOCK_UNAVAILABLE));
        assert_eq!(lock, HelperState::StoreLockUnavailable);
        assert!(!lock.can_refresh());
        assert_eq!(
            lock.problem().as_deref(),
            Some("store lock unavailable \u{2014} repair the install")
        );
        assert!(matches!(
            plan_open(open(&old, None), &lock),
            Plan::Show {
                note: Some(Note::Stale { .. }),
                ..
            }
        ));
        assert_eq!(HelperState::from_last_result(&Ok(0)), HelperState::Ready);
        assert_eq!(
            HelperState::from_last_result(&Ok(1)),
            HelperState::LastFailed(1)
        );
    }

    #[test]
    fn unsupported_volume_state() {
        let o = Open {
            supported: false,
            ..open(&[], None)
        };
        let plan = plan_open(o, &HelperState::Ready);
        assert_eq!(plan, Plan::Unsupported);
        assert!(matches!(
            screen_for(&plan, r"E:\"),
            Screen::Unsupported(m) if m.contains("E:") && m.contains("not supported")
        ));
    }

    #[test]
    fn from_warning_uses_warning_snapshot() {
        let crossing = NOW - 3 * H;
        let metas = [
            m(4 * H, Reason::Daily),
            m(3 * H - 20, Reason::Warning),
            m(2 * H, Reason::Daily),
        ];
        // The newest at or after the crossing, whatever its reason, even
        // though it is over an hour old: no refresh.
        assert_eq!(
            plan_open(open(&metas, Some(crossing)), &HelperState::Ready),
            Plan::Show {
                meta: metas[2].clone(),
                note: None
            }
        );
        let before = &metas[..1];
        assert_eq!(
            plan_open(open(before, Some(crossing)), &HelperState::Ready),
            Plan::Show {
                meta: metas[0].clone(),
                note: Some(Note::NoWarningSnapshot {
                    taken_unix: NOW - 4 * H
                })
            },
            "none taken for that warning: newest, labelled"
        );
        let note = Note::NoWarningSnapshot {
            taken_unix: NOW - 4 * H,
        };
        assert_eq!(
            note.text(NOW),
            "no snapshot was taken for that warning \u{2014} showing the newest, from 4 h ago"
        );
        assert_eq!(
            plan_open(open(before, Some(crossing)), &HelperState::Running),
            Plan::Refresh {
                start: false,
                fallback: Some(metas[0].clone())
            },
            "the warning's snapshot is being taken: wait for it"
        );
    }

    #[test]
    fn stale_over_1h_requests_refresh() {
        let fresh = [m(H - 60, Reason::Daily)];
        assert_eq!(
            plan_open(open(&fresh, None), &HelperState::Ready),
            Plan::Show {
                meta: fresh[0].clone(),
                note: None
            }
        );
        let stale = [m(H + 60, Reason::Daily)];
        let plan = plan_open(open(&stale, None), &HelperState::Ready);
        assert_eq!(
            plan,
            Plan::Refresh {
                start: true,
                fallback: Some(stale[0].clone())
            }
        );
        assert_eq!(
            screen_for(&plan, r"C:\"),
            Screen::Refreshing { first: false }
        );
        assert_eq!(
            plan_open(open(&stale, None), &HelperState::Running),
            Plan::Refresh {
                start: true,
                fallback: Some(stale[0].clone())
            },
            "running for another volume: still queue this one's request"
        );
    }

    #[test]
    fn refresh_of_a_too_young_snapshot_reuses_it() {
        let young = [m(30, Reason::Request)];
        assert_eq!(
            plan_refresh(&young, NOW, &HelperState::Ready),
            Plan::Show {
                meta: young[0].clone(),
                note: None
            },
            "the helper would rate-limit it"
        );
        let older = [m(MIN_SNAPSHOT_INTERVAL_SECS + 1, Reason::Request)];
        assert_eq!(
            plan_refresh(&older, NOW, &HelperState::Ready),
            Plan::Refresh {
                start: true,
                fallback: Some(older[0].clone())
            }
        );
    }

    #[test]
    fn refresh_watch_waits_for_a_newer_file_then_times_out() {
        let before = [m(2 * H, Reason::Daily)];
        let w = RefreshWatch::new(&before);
        assert_eq!(w.poll(&before, POLL_MS), Poll::Waiting);
        let after = [before[0].clone(), m(1, Reason::Request)];
        assert_eq!(w.poll(&after, 3_000), Poll::Arrived(after[1].clone()));
        assert_eq!(w.poll(&before, REFRESH_TIMEOUT_MS), Poll::TimedOut);
        let first = RefreshWatch::new(&[]);
        assert_eq!(first.poll(&before, 10), Poll::Arrived(before[0].clone()));
    }

    #[test]
    fn a_timed_out_refresh_says_how_the_helpers_last_run_ended() {
        let t = |h: HelperState| timeout_message(&h);
        assert_eq!(
            t(HelperState::Ready),
            "no new snapshot after 60 s; the helper's last run finished without one for this drive"
        );
        assert_eq!(
            t(HelperState::Running),
            "no new snapshot after 60 s; the helper is still running"
        );
        assert_eq!(
            t(HelperState::LastFailed(0xC000_0005_u32 as i32)),
            "no new snapshot after 60 s; the helper's last run exited 0xc0000005"
        );
        assert_eq!(
            t(HelperState::StoreLockUnavailable),
            "no new snapshot after 60 s; store lock unavailable \u{2014} repair the install"
        );
        assert_eq!(
            t(HelperState::Unavailable("helper task not installed".into())),
            "no new snapshot after 60 s; helper not available (helper task not installed)"
        );
    }
}
