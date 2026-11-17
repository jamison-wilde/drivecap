//! The controller's snapshot side (spec §5.2, §5.5): which volumes get
//! snapshots and when, helper results, and the investigate entry point.
//!
//! Only watched volumes that are local, fixed (non-removable) and, once
//! the trigger worker's survey is in, NTFS are eligible; the adapter
//! filters again by the helper's own rule. Snapshot triggers are silent
//! background work, so quiet while presenting and snooze-all never
//! suppress them; but a daily snapshot does not start while the user is
//! presenting (not a quiet moment).

use super::{Controller, Effect};
use crate::alerts::AlertEvent;
use crate::config::VolumeId;
use crate::polling::VolState;
use crate::snapshot_sched::{FailureKind, HelperOutcome, HelperStatus, LastRun};
use crate::tray::TIP_MAX;
use crate::volumes::VolumeKind;
use drivecap_snap::snapshot::Reason;

impl Controller {
    /// The last helper problem worth showing, if any (cleared by the next
    /// successful start).
    pub fn helper_status(&self) -> Option<&HelperStatus> {
        self.helper_status.as_ref()
    }

    /// `tooltip` with the helper problem's note (`HelperStatus::tray_note`)
    /// appended. The note always fits: the text before it is shortened
    /// (ending in "…") so the whole stays within [`TIP_MAX`] UTF-16 units.
    pub(super) fn with_helper_note(&self, tooltip: String) -> String {
        match &self.helper_status {
            Some(s) => append_within(tooltip, s.tray_note(), TIP_MAX),
            None => tooltip,
        }
    }

    /// "Where did the space go?" without a row has a volume to open (the
    /// menu entry is disabled otherwise).
    pub fn can_investigate_worst(&self) -> bool {
        self.worst_snapshottable().is_some()
    }

    fn eligible(&self, v: &VolState) -> bool {
        v.info.kind == VolumeKind::Local
            && !v.info.removable
            && self
                .ntfs
                .as_ref()
                .is_none_or(|n| n.iter().any(|id| id.0.eq_ignore_ascii_case(&v.info.id.0)))
    }

    /// The watched volumes a snapshot may cover.
    pub(super) fn snapshot_volumes(&self) -> Vec<VolumeId> {
        self.vols
            .iter()
            .filter(|v| self.eligible(v))
            .map(|v| v.info.id.clone())
            .collect()
    }

    /// The worst eligible volume: severity, then least free.
    fn worst_snapshottable(&self) -> Option<&VolState> {
        self.vols
            .iter()
            .filter(|v| self.eligible(v))
            .min_by_key(|v| {
                let rank = v.alert.zone.severity_rank();
                (rank, v.alert.free.unwrap_or(u64::MAX))
            })
    }

    /// The trigger worker's survey: which volumes are NTFS, and the
    /// newest snapshot of each in the store (seeds the daily schedule).
    pub(super) fn survey(
        &mut self,
        ntfs: Option<Vec<VolumeId>>,
        newest: &[(VolumeId, u64)],
        now: u64,
    ) {
        if ntfs.is_some() {
            self.ntfs = ntfs;
        }
        self.snap.set_volumes(self.snapshot_volumes());
        self.snap.seed_last_snapshots(newest, now);
    }

    /// A warning-level crossing (or dire entry) queues that volume's
    /// warning snapshot, whatever silences the card.
    pub(super) fn snapshot_on_event(&mut self, id: &VolumeId, ev: AlertEvent, now: u64) {
        let crossing = matches!(ev, AlertEvent::Crossing | AlertEvent::EnteredDire);
        if crossing {
            self.crossed_at.insert(id.clone(), now);
        }
        if crossing
            && self.snapshot_volumes().contains(id)
            && !self.snap_crossed.contains(id)
            && self.snap.on_crossing(id, now)
        {
            self.snap_crossed.push(id.clone());
        }
    }

    /// One request for every crossing this input produced.
    pub(super) fn flush_crossing_snapshots(&mut self, fx: &mut Vec<Effect>) {
        if !self.snap_crossed.is_empty() {
            fx.push(Effect::RequestSnapshot {
                volumes: std::mem::take(&mut self.snap_crossed),
                reason: Reason::Warning,
            });
        }
    }

    /// Quiet-moment check for the daily snapshot; presenting is never one.
    pub(super) fn activity(
        &mut self,
        idle_ms: u64,
        battery_saver: bool,
        presenting: bool,
        now: u64,
        fx: &mut Vec<Effect>,
    ) {
        if presenting {
            return;
        }
        if let Some(volumes) = self.snap.on_tick(now, idle_ms, battery_saver) {
            fx.push(Effect::RequestSnapshot {
                volumes,
                reason: Reason::Daily,
            });
        }
    }

    /// Records how a trigger went; each kind of failure is logged at most
    /// once an hour.
    pub(super) fn helper_result(&mut self, outcome: HelperOutcome, now: u64) {
        let (status, problem) = match outcome {
            HelperOutcome::Started { last_run } => match last_run {
                LastRun::Ok | LastRun::Running => (None, None),
                LastRun::StoreInsecure => {
                    let s = HelperStatus::StoreInsecure;
                    let msg = s.message();
                    (Some(s), Some((FailureKind::StoreInsecure, msg)))
                }
                LastRun::StoreLockUnavailable => {
                    let s = HelperStatus::StoreLockUnavailable;
                    let msg = s.message();
                    (Some(s), Some((FailureKind::StoreLockUnavailable, msg)))
                }
                LastRun::Other(code) => {
                    let msg = format!("previous helper run exited {:#010x}", code as u32);
                    (None, Some((FailureKind::LastRunFailed, msg)))
                }
            },
            HelperOutcome::Unavailable(why) => {
                let s = HelperStatus::Unavailable(why);
                let msg = s.message();
                (Some(s), Some((FailureKind::Unavailable, msg)))
            }
            HelperOutcome::Failed(e) => {
                (self.helper_status.clone(), Some((FailureKind::Failed, e)))
            }
        };
        self.helper_status = status;
        if let Some((kind, msg)) = problem
            && self.snap.on_failure(kind, now)
        {
            log::warn!("snapshot: {msg} (logged at most once an hour)");
        }
    }

    /// "Where did the space go?": the named volume if still watched, else
    /// (`None`) the worst eligible one; `from_warning` (its latest
    /// crossing, unix seconds) when it is at risk.
    pub(super) fn investigate(&self, target: Option<VolumeId>, fx: &mut Vec<Effect>) {
        let vol = match &target {
            Some(id) => self.vols.get(id),
            None => self.worst_snapshottable(),
        };
        if let Some(v) = vol {
            fx.push(Effect::OpenInvestigate {
                volume: v.info.id.clone(),
                from_warning: v
                    .alert
                    .is_at_risk()
                    .then(|| self.crossed_at.get(&v.info.id).map(|t| t / 1000))
                    .flatten(),
            });
        }
    }
}

/// `base` + `note` in at most `max` UTF-16 units: `base` is cut (on a
/// char boundary) and ends in "…" when both do not fit.
fn append_within(base: String, note: &str, max: usize) -> String {
    let units = |t: &str| t.encode_utf16().count();
    if units(&base) + units(note) <= max {
        return base + note;
    }
    let room = max.saturating_sub(units(note) + 1);
    let mut cut = String::new();
    for c in base.chars() {
        if units(&cut) + c.len_utf16() > room {
            break;
        }
        cut.push(c);
    }
    cut + "…" + note
}
